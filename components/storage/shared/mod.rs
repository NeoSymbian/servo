/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::error::Error as StdError;
use std::path::Path;

use libc::ENOSPC;
use rusqlite::{Connection, Error as RusqliteError, ffi};

/// The path to hand SQLite for a database file at `path`.
///
/// NeoSymbian: the bundled SQLite is the Unix VFS over P.I.P.S., which takes a drive path "C:/x"
/// as relative to the working directory, so the drive letter goes. shortcut: P.I.P.S. resolves
/// '/...' against the current drive (C: for NEOWEBE, which makes its C: profile its working
/// directory; else the launch drive); a drive-letter-aware SQLite VFS would be the real fix.
pub(crate) fn sqlite_path(path: &Path) -> &Path {
    #[cfg(target_os = "symbian")]
    if let Some(s) = path.to_str() {
        let b = s.as_bytes();
        if b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'/' {
            return Path::new(&s[2..]);
        }
    }
    path
}

/// Opens the database file at `path` for a store that keeps a single connection to it.
///
/// NeoSymbian: P.I.P.S. has no read locks (F_SETLK with F_RDLCK fails) and no inode numbers
/// (st_ino is 0), so the default "unix" VFS fails on its first shared lock; "unix-none" takes no
/// locks and keeps no per-inode state. shortcut: safe only with one connection per file (client
/// and web storage; IndexedDB uses [`open_shared`]), a Symbian VFS or P.I.P.S. read locks + inode
/// numbers would be the real fix.
pub(crate) fn open_single(path: &Path) -> rusqlite::Result<Connection> {
    #[cfg(target_os = "symbian")]
    return truncate_journal(Connection::open_with_flags_and_vfs(
        sqlite_path(path),
        rusqlite::OpenFlags::default(),
        c"unix-none",
    )?);
    #[cfg(not(target_os = "symbian"))]
    Connection::open(path)
}

/// NeoSymbian: SQLite's default rollback journal is deleted after every transaction, and that
/// unlink fails now and then over P.I.P.S. (SQLITE_IOERR_DELETE, seen on the Pixel); a journal
/// truncated to zero instead is as safe and never deleted. Not persistent: set per connection.
#[cfg(target_os = "symbian")]
fn truncate_journal(connection: Connection) -> rusqlite::Result<Connection> {
    connection.pragma_update_and_check(None, "journal_mode", "TRUNCATE", |row| {
        row.get::<_, String>(0)
    })?;
    Ok(connection)
}

/// Opens the database file at `path` for a store that opens several connections to it (IndexedDB:
/// one per transaction, on a thread pool).
///
/// NeoSymbian: "unix-dotfile" locks by creating the directory `<file>.lock` (no fcntl locks, no
/// inode numbers), so the connections exclude each other; one that finds the lock taken waits.
/// shortcut: every lock is exclusive (readers queue too) and a lock left by a killed engine is
/// removed only when the database is next opened ([`clear_stale_lock`]); a Symbian VFS would be
/// the real fix.
pub(crate) fn open_shared(path: &Path) -> rusqlite::Result<Connection> {
    #[cfg(target_os = "symbian")]
    {
        let connection = Connection::open_with_flags_and_vfs(
            sqlite_path(path),
            rusqlite::OpenFlags::default(),
            c"unix-dotfile",
        )?;
        connection.busy_timeout(std::time::Duration::from_secs(10))?;
        return truncate_journal(connection);
    }
    #[cfg(not(target_os = "symbian"))]
    Connection::open(path)
}

/// NeoSymbian: removes the "unix-dotfile" lock a killed engine left on the database at `path`, so
/// it doesn't stay busy for good. Call only before the process's first connection to it.
pub(crate) fn clear_stale_lock(path: &Path) {
    #[cfg(target_os = "symbian")]
    {
        let mut lock = sqlite_path(path).as_os_str().to_owned();
        lock.push(".lock");
        let _ = std::fs::remove_dir(lock);
    }
    #[cfg(not(target_os = "symbian"))]
    let _ = path;
}

// These pragmas need to be set once
// NeoSymbian: no WAL (its -shm needs the "unix" VFS's shared memory and inode state); the
// openers already set TRUNCATE ([`truncate_journal`]).
#[cfg(target_os = "symbian")]
pub const DB_INIT_PRAGMAS: [&str; 2] =
    ["PRAGMA journal_mode = TRUNCATE;", "PRAGMA encoding = 'UTF-16';"];
#[cfg(not(target_os = "symbian"))]
pub const DB_INIT_PRAGMAS: [&str; 2] =
    ["PRAGMA journal_mode = WAL;", "PRAGMA encoding = 'UTF-16';"];

// These pragmas need to be set once for in memory databases
pub const DB_IN_MEMORY_INIT_PRAGMAS: [&str; 1] = ["PRAGMA encoding = 'UTF-16';"];

// These pragmas need to be run once per connection.
pub const DB_PRAGMAS: [&str; 4] = [
    "PRAGMA synchronous = NORMAL;",
    "PRAGMA journal_size_limit = 67108864 -- 64 megabytes;",
    // NeoSymbian: no memory-mapped reads of the database file over P.I.P.S.
    #[cfg(target_os = "symbian")]
    "PRAGMA mmap_size = 0;",
    #[cfg(not(target_os = "symbian"))]
    "PRAGMA mmap_size = 67108864 -- 64 megabytes;",
    "PRAGMA cache_size = 2000;",
];

// These pragmas need to be run once per connection for in memory databases.
pub const DB_IN_MEMORY_PRAGMAS: [&str; 1] = ["PRAGMA cache_size = 2000;"];

pub(crate) fn is_sqlite_disk_full_error(error: &RusqliteError) -> bool {
    fn has_enospc(mut source: Option<&(dyn StdError + 'static)>) -> bool {
        while let Some(err) = source {
            if let Some(io_err) = err.downcast_ref::<std::io::Error>() &&
                io_err.raw_os_error() == Some(ENOSPC)
            {
                return true;
            }
            source = err.source();
        }
        false
    }

    // Walk the full chain (including `error` itself).
    let saw_enospc = has_enospc(Some(error as &(dyn StdError + 'static)));

    match error {
        RusqliteError::SqliteFailure(sqlite_err, _) => {
            // High confidence "database or disk is full".
            if sqlite_err.code == ffi::ErrorCode::DiskFull ||
                sqlite_err.extended_code == ffi::SQLITE_FULL
            {
                return true;
            }

            // Only treat IO errors as quota-related if ENOSPC is present.
            if saw_enospc &&
                matches!(
                    sqlite_err.extended_code,
                    ffi::SQLITE_IOERR |
                        ffi::SQLITE_IOERR_WRITE |
                        ffi::SQLITE_IOERR_FSYNC |
                        ffi::SQLITE_IOERR_DIR_FSYNC |
                        ffi::SQLITE_IOERR_TRUNCATE |
                        ffi::SQLITE_IOERR_MMAP
                )
            {
                return true;
            }

            false
        },
        _ => saw_enospc,
    }
}
