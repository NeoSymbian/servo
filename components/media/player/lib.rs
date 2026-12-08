/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::ops::Range;
use std::time::Duration;

extern crate servo_media_streams as streams;
extern crate servo_media_traits;

pub mod audio;
pub mod context;
pub mod metadata;
pub mod video;

use serde::{Deserialize, Serialize};
use servo_base::generic_channel::{self, GenericSender};
use servo_media_traits::MediaInstance;
use streams::registry::MediaStreamId;

#[derive(Clone, Debug, Deserialize, Serialize)]
pub enum PlaybackState {
    Stopped,
    Buffering,
    Paused,
    Playing,
}

#[derive(Debug, PartialEq)]
pub enum PlayerError {
    /// Backend specific error.
    Backend(String),
    /// Could not push buffer contents to the player.
    BufferPushFailed,
    /// The player cannot consume more data.
    EnoughData,
    /// Setting End Of Stream failed.
    EOSFailed,
    /// The media stream is not seekable.
    NonSeekableStream,
    /// Tried to seek out of range.
    SeekOutOfRange,
    /// Setting an audio or video stream failed.
    /// Possibly because the type of source is not PlayerSource::Stream.
    SetStreamFailed,
    // Setting an audio or video track failed.
    SetTrackFailed,
}

pub type SeekLockMsg = (bool, GenericSender<()>);

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct SeekLock {
    pub lock_channel: GenericSender<SeekLockMsg>,
}

impl SeekLock {
    pub fn unlock(&self, result: bool) {
        let (ack_sender, ack_recv) =
            generic_channel::channel::<()>().expect("Could not create IPC channel");
        self.lock_channel.send((result, ack_sender)).unwrap();
        ack_recv.recv().unwrap()
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub enum PlayerEvent {
    EndOfStream,
    /// The player has enough data. The client should stop pushing data into.
    EnoughData,
    Error(String),
    VideoFrameUpdated,
    MetadataUpdated(metadata::Metadata),
    // The `None` value means the duration is unknown, in which case this is likely a live stream.
    DurationChanged(Option<Duration>),
    /// The internal player queue is running out of data. The client should start
    /// pushing more data.
    NeedData,
    PositionChanged(f64),
    /// The player needs the data to perform a seek to the given offset in bytes.
    /// The next push_data should get the buffers from the new offset.
    /// The player will be blocked until the user unlocks it through
    /// the given SeekLock instance.
    /// This event is only received for seekable stream types.
    SeekData(u64, SeekLock),
    /// The player has performed a seek to the given time offset in seconds.
    SeekDone(f64),
    StateChanged(PlaybackState),
    /// NeoSymbian MSE: an `mse_append` finished. `Ok` carries the source buffer's buffered
    /// ranges in seconds; `Err` is a parse error (the append error algorithm runs).
    MseAppendDone(u32, Result<Vec<Range<f64>>, String>),
    /// NeoSymbian MSE: the first init segment of a source buffer was parsed.
    MseInitSegment(u32, MseTracks),
    /// NeoSymbian MSE: an `mse_remove` finished, with the new buffered ranges.
    MseRemoveDone(u32, Vec<Range<f64>>),
}

/// NeoSymbian MSE: the tracks an init segment declares.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct MseTracks {
    pub audio: u32,
    pub video: u32,
    /// The duration the init segment gives, if any.
    pub duration: Option<f64>,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
pub enum StreamType {
    /// No seeking is supported in the stream, such as a live stream.
    Stream,
    /// The stream is seekable.
    Seekable,
}

pub trait Player: Send + MediaInstance {
    fn play(&self) -> Result<(), PlayerError>;
    fn pause(&self) -> Result<(), PlayerError>;
    fn paused(&self) -> bool;
    fn can_resume(&self) -> bool;
    fn stop(&self) -> Result<(), PlayerError>;
    fn seek(&self, time: f64) -> Result<(), PlayerError>;
    fn seekable(&self) -> Vec<Range<f64>>;
    fn set_mute(&self, muted: bool) -> Result<(), PlayerError>;
    fn muted(&self) -> bool;
    fn set_volume(&self, volume: f64) -> Result<(), PlayerError>;
    fn volume(&self) -> f64;
    fn set_input_size(&self, size: u64) -> Result<(), PlayerError>;
    fn set_seekable(&self, seekable: bool) -> Result<(), PlayerError>;
    fn set_download_buffering_enabled(&self, enabled: bool) -> Result<(), PlayerError>;
    fn set_playback_rate(&self, playback_rate: f64) -> Result<(), PlayerError>;
    fn playback_rate(&self) -> f64;
    fn push_data(&self, data: Vec<u8>) -> Result<(), PlayerError>;
    fn end_of_stream(&self) -> Result<(), PlayerError>;
    /// Get the list of time ranges in seconds that have been buffered.
    fn buffered(&self) -> Vec<Range<f64>>;
    /// Set the stream to be played by the player.
    /// Only a single stream of the same type (audio or video) can be set.
    /// Subsequent calls with a stream of the same type will override the previously
    /// set stream.
    /// This method requires the player to be constructed with StreamType::Stream.
    /// It is important to give the correct value of `only_stream` indicating
    /// that the audio or video stream being set is the only one expected.
    /// Subsequent calls to `set_stream` after the `only_stream` flag has been
    /// set to true will fail.
    fn set_stream(&self, stream: &MediaStreamId, only_stream: bool) -> Result<(), PlayerError>;
    /// If player's rendering draws using GL textures
    fn render_use_gl(&self) -> bool;
    fn set_audio_track(&self, stream_index: i32, enabled: bool) -> Result<(), PlayerError>;
    fn set_video_track(&self, stream_index: i32, enabled: bool) -> Result<(), PlayerError>;

    // NeoSymbian MSE (docs apps/browser/wb7-media.md, "The MSE contract"). The backend parses
    // the byte streams; script keeps the MediaSource/SourceBuffer state machines. A player used
    // for MSE gets no `push_data`. Each call answers through a `PlayerEvent`.

    /// A SourceBuffer was added with this MIME type (already passed `can_play_type`).
    fn mse_add_source_buffer(&self, _id: u32, _mime: &str) -> Result<(), PlayerError> {
        Err(PlayerError::Backend("MSE not supported".into()))
    }
    /// The SourceBuffer was removed from its MediaSource.
    fn mse_remove_source_buffer(&self, _id: u32) -> Result<(), PlayerError> {
        Err(PlayerError::Backend("MSE not supported".into()))
    }
    /// appendBuffer: parse and buffer `data`; answers `MseAppendDone`.
    fn mse_append(
        &self,
        _id: u32,
        _data: Vec<u8>,
        _timestamp_offset: f64,
        _append_window: Range<f64>,
    ) -> Result<(), PlayerError> {
        Err(PlayerError::Backend("MSE not supported".into()))
    }
    /// abort(): drop a half-parsed segment and reset the parser of this buffer.
    fn mse_reset_parser(&self, _id: u32) -> Result<(), PlayerError> {
        Err(PlayerError::Backend("MSE not supported".into()))
    }
    /// remove(start, end): answers `MseRemoveDone`.
    fn mse_remove(&self, _id: u32, _range: Range<f64>) -> Result<(), PlayerError> {
        Err(PlayerError::Backend("MSE not supported".into()))
    }
    /// The MediaSource duration (`None` = +Infinity).
    fn mse_set_duration(&self, _duration: Option<f64>) -> Result<(), PlayerError> {
        Err(PlayerError::Backend("MSE not supported".into()))
    }
    /// endOfStream(): no more appends; play to the end of the buffered data.
    fn mse_end_of_stream(&self) -> Result<(), PlayerError> {
        Err(PlayerError::Backend("MSE not supported".into()))
    }
}
