/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! NeoSymbian (browser WB10f): where one page load's time goes, for the whole (single) process. The embedder calls
//! [`reset`] at its navigation command and prints [`summary`] when the load completes. The time profiler's
//! measurements ([`crate::time::send_profile_data`]: parse, layout, script-thread events, first paint), the outermost
//! script runs ([`ScriptRun`]) and the net crate's fetches ([`Fetch`]), lookups and connections add to it, with or
//! without a time profiler.

use std::sync::{LazyLock, Mutex, MutexGuard};

use servo_base::cross_process_instant::CrossProcessInstant;

use crate::time::{ProfilerCategory, TimerMetadata, TimerMetadataFrameType};

/// A count and a total in microseconds.
#[derive(Clone, Copy, Default)]
struct Sum {
    n: u32,
    us: u64,
}

impl Sum {
    fn add(&mut self, from: CrossProcessInstant, to: CrossProcessInstant) {
        self.n += 1;
        self.us += us(from, to);
    }

    fn ms(&self) -> u64 {
        self.us / 1000
    }
}

fn us(from: CrossProcessInstant, to: CrossProcessInstant) -> u64 {
    (to - from).whole_microseconds().max(0) as u64
}

struct Stats {
    /// [`reset`]'s time: the navigation command.
    start: CrossProcessInstant,
    /// Bumped by [`reset`]: a fetch started before it doesn't count toward this load.
    generation: u32,
    parse: Sum,
    layout: Sum,
    script: Sum,
    /// Script-thread events (needs the ProfileScriptEvents diagnostic option).
    thread: Sum,
    first_paint: Option<u64>,
    first_contentful_paint: Option<u64>,
    dns: Sum,
    connect: Sum,
    h2: u32,
    fetch: Sum,
    bytes: u64,
    /// The top-level document's fetches (a redirect adds one): first byte of the first, end of the last.
    doc: u32,
    doc_first_byte: Option<u64>,
    doc_end: Option<u64>,
    /// Fetches in flight now, the most at once since [`reset`], and the time with at least one in flight.
    in_flight: u32,
    parallel: u32,
    busy_since: Option<CrossProcessInstant>,
    busy_us: u64,
}

impl Stats {
    fn new(start: CrossProcessInstant, generation: u32, in_flight: u32) -> Self {
        Stats {
            start,
            generation,
            parse: Sum::default(),
            layout: Sum::default(),
            script: Sum::default(),
            thread: Sum::default(),
            first_paint: None,
            first_contentful_paint: None,
            dns: Sum::default(),
            connect: Sum::default(),
            h2: 0,
            fetch: Sum::default(),
            bytes: 0,
            doc: 0,
            doc_first_byte: None,
            doc_end: None,
            in_flight,
            parallel: in_flight,
            busy_since: (in_flight > 0).then_some(start),
            busy_us: 0,
        }
    }
}

static STATS: LazyLock<Mutex<Stats>> =
    LazyLock::new(|| Mutex::new(Stats::new(CrossProcessInstant::now(), 0, 0)));

fn stats() -> MutexGuard<'static, Stats> {
    STATS.lock().unwrap_or_else(|e| e.into_inner())
}

/// Starts a new load's counts (the fetches in flight stay in flight).
pub fn reset() {
    let mut s = stats();
    *s = Stats::new(
        CrossProcessInstant::now(),
        s.generation.wrapping_add(1),
        s.in_flight,
    );
}

/// One line (under 240 bytes) of the counts since [`reset`], all times in ms: `phases T: doc N fb AT end AT; net N
/// KB par N busy MS sum MS; dns N MS; conn N MS h2 N; parse N MS; js N MS; layout N MS; thread MS; fp AT fcp AT`.
/// AT is from the reset ("-": none), N a count, MS a total; `busy` is the time with a fetch in flight, `sum` the
/// fetches' times added up, `conn` includes its lookup, KB is the bodies after decompression.
pub fn summary() -> String {
    let s = stats();
    let now = CrossProcessInstant::now();
    let busy = s.busy_us + s.busy_since.map_or(0, |t| us(t, now));
    let at = |v: Option<u64>| v.map_or("-".to_owned(), |v| (v / 1000).to_string());
    format!(
        "phases {}: doc {} fb {} end {}; net {} {}KB par {} busy {} sum {}; dns {} {}; conn {} {} h2 {}; \
         parse {} {}; js {} {}; layout {} {}; thread {}; fp {} fcp {}",
        us(s.start, now) / 1000,
        s.doc,
        at(s.doc_first_byte),
        at(s.doc_end),
        s.fetch.n,
        s.bytes / 1024,
        s.parallel,
        busy / 1000,
        s.fetch.ms(),
        s.dns.n,
        s.dns.ms(),
        s.connect.n,
        s.connect.ms(),
        s.h2,
        s.parse.n,
        s.parse.ms(),
        s.script.n,
        s.script.ms(),
        s.layout.n,
        s.layout.ms(),
        s.thread.ms(),
        at(s.first_paint),
        at(s.first_contentful_paint),
    )
}

/// A time profiler measurement ([`crate::time::send_profile_data`]).
pub(crate) fn profiled(
    category: ProfilerCategory,
    meta: &Option<TimerMetadata>,
    from: CrossProcessInstant,
    to: CrossProcessInstant,
) {
    use ProfilerCategory::*;
    let mut s = stats();
    match category {
        ScriptParseHTML | ScriptParseXML => s.parse.add(from, to),
        Layout => s.layout.add(from, to),
        TimeToFirstPaint | TimeToFirstContentfulPaint => {
            // a metric is an instant (from == to); the page's own, not an iframe's or the last page's
            let root = meta
                .as_ref()
                .is_some_and(|m| m.iframe == TimerMetadataFrameType::RootWindow);
            if !root || to < s.start {
                return;
            }
            let at = Some(us(s.start, to));
            let slot = if category == TimeToFirstPaint {
                &mut s.first_paint
            } else {
                &mut s.first_contentful_paint
            };
            if slot.is_none() {
                *slot = at;
            }
        },
        // the script thread's events (script_thread.rs profile_event; ScriptEvaluate is tracing-only)
        _ if category.variant_name().starts_with("Script") => s.thread.add(from, to),
        _ => {},
    }
}

/// An outermost script run (run_a_script with an empty settings stack: classic and module scripts, callbacks, and
/// the microtask checkpoint after them), on any thread, until dropped.
pub struct ScriptRun(CrossProcessInstant);

impl ScriptRun {
    pub fn start() -> Self {
        Self(CrossProcessInstant::now())
    }
}

impl Drop for ScriptRun {
    fn drop(&mut self) {
        stats().script.add(self.0, CrossProcessInstant::now());
    }
}

/// A host name lookup that started at `from` has ended.
pub fn lookup(from: CrossProcessInstant) {
    stats().dns.add(from, CrossProcessInstant::now());
}

/// A new connection (lookup, TCP and TLS) that started at `from` is up; `h2` if ALPN chose HTTP/2.
pub fn connected(from: CrossProcessInstant, h2: bool) {
    let mut s = stats();
    s.connect.add(from, CrossProcessInstant::now());
    s.h2 += h2 as u32;
}

/// One HTTP network fetch (http_network_fetch, redirects each count), from the request to the body's end, until
/// dropped.
pub struct Fetch {
    start: CrossProcessInstant,
    generation: u32,
    doc: bool,
    first_byte: Option<CrossProcessInstant>,
    bytes: u64,
}

impl Fetch {
    /// `doc`: the top-level document.
    pub fn start(doc: bool) -> Self {
        let mut s = stats();
        let start = CrossProcessInstant::now();
        s.in_flight += 1;
        s.parallel = s.parallel.max(s.in_flight);
        if s.busy_since.is_none() {
            s.busy_since = Some(start);
        }
        Self {
            start,
            generation: s.generation,
            doc,
            first_byte: None,
            bytes: 0,
        }
    }

    /// The response's headers arrived.
    pub fn first_byte(&mut self) {
        self.first_byte = Some(CrossProcessInstant::now());
    }

    /// `n` bytes of the body arrived.
    pub fn body(&mut self, n: usize) {
        self.bytes += n as u64;
    }
}

impl Drop for Fetch {
    fn drop(&mut self) {
        let mut s = stats();
        let now = CrossProcessInstant::now();
        s.in_flight = s.in_flight.saturating_sub(1);
        if s.in_flight == 0 &&
            let Some(t) = s.busy_since.take()
        {
            s.busy_us += us(t, now);
        }
        if self.generation != s.generation {
            return;
        }
        s.fetch.add(self.start, now);
        s.bytes += self.bytes;
        if self.doc {
            s.doc += 1;
            let start = s.start;
            if s.doc_first_byte.is_none() {
                s.doc_first_byte = self.first_byte.map(|t| us(start, t));
            }
            s.doc_end = Some(us(start, now));
        }
    }
}
