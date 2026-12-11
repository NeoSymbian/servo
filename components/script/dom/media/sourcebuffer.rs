/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! NeoSymbian (WB7b): <https://w3c.github.io/media-source/#sourcebuffer>
//!
//! The backend parses the byte streams (`Player::mse_*`, docs apps/browser/wb7-media.md, "The MSE
//! contract"); this object keeps the state machine: `updating`, the events, the append window, and
//! the buffered ranges the backend reports with each answer.

use std::cell::Cell;
use std::ops::Range;
use std::sync::{Arc, Mutex};

use dom_struct::dom_struct;
use js::context::JSContext;
use script_bindings::cell::DomRefCell;
use script_bindings::reflector::reflect_dom_object;
use servo_media::player::{MseTracks, Player, PlayerError};
use stylo_atoms::Atom;

use crate::dom::bindings::buffer_source::get_buffer_source_copy;
use crate::dom::bindings::codegen::Bindings::MediaSourceBinding::{
    EndOfStreamError, ReadyState as MediaSourceReadyState,
};
use crate::dom::bindings::codegen::Bindings::SourceBufferBinding::{
    AppendMode, SourceBufferMethods,
};
use crate::dom::bindings::codegen::UnionTypes::ArrayBufferViewOrArrayBuffer;
use crate::dom::bindings::error::{Error, ErrorResult, Fallible};
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::num::Finite;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::{DomRoot, MutNullableDom};
use crate::dom::bindings::str::DOMString;
use crate::dom::eventtarget::EventTarget;
use crate::dom::mediasource::MediaSource;
use crate::dom::timeranges::{TimeRanges, TimeRangesContainer};
use crate::dom::window::Window;

#[dom_struct]
pub(crate) struct SourceBuffer {
    eventtarget: EventTarget,
    /// The id the backend knows this buffer by (`Player::mse_*`).
    id: u32,
    /// The MediaSource this buffer belongs to; `None` once removed from it.
    parent: MutNullableDom<MediaSource>,
    updating: Cell<bool>,
    /// An `updating` caused by `remove()`, not by `appendBuffer()`.
    removing: Cell<bool>,
    mode: Cell<AppendMode>,
    timestamp_offset: Cell<f64>,
    append_window_start: Cell<f64>,
    append_window_end: Cell<f64>,
    buffered: DomRefCell<TimeRangesContainer>,
    /// (audio, video) track counts of the first initialization segment; `Some` is the spec's
    /// "first initialization segment received flag".
    init_tracks: Cell<Option<(u32, u32)>>,
    /// Answers of appends cut short by `abort()`: the backend still answers them, in order.
    stale_answers: Cell<u32>,
}

impl SourceBuffer {
    pub(crate) fn new(
        cx: &mut JSContext,
        window: &Window,
        parent: &MediaSource,
        id: u32,
    ) -> DomRoot<SourceBuffer> {
        reflect_dom_object(
            cx,
            Box::new(SourceBuffer {
                eventtarget: EventTarget::new_inherited(),
                id,
                parent: MutNullableDom::new(Some(parent)),
                updating: Cell::new(false),
                removing: Cell::new(false),
                mode: Cell::new(AppendMode::Segments),
                timestamp_offset: Cell::new(0.),
                append_window_start: Cell::new(0.),
                append_window_end: Cell::new(f64::INFINITY),
                buffered: Default::default(),
                init_tracks: Cell::new(None),
                stale_answers: Cell::new(0),
            }),
            window,
        )
    }

    pub(crate) fn id(&self) -> u32 {
        self.id
    }

    pub(crate) fn updating(&self) -> bool {
        self.updating.get()
    }

    pub(crate) fn init_tracks(&self) -> Option<(u32, u32)> {
        self.init_tracks.get()
    }

    pub(crate) fn buffered_ranges(&self) -> TimeRangesContainer {
        self.buffered.borrow().clone()
    }

    /// The buffer was removed from its MediaSource (removeSourceBuffer, detach).
    pub(crate) fn detach(&self) {
        if self.updating.get() {
            // The backend answers the running append or remove; nobody listens anymore.
            self.updating.set(false);
            self.removing.set(false);
        }
        self.parent.set(None);
    }

    /// removeSourceBuffer step 3: abort a running append or remove.
    pub(crate) fn abort_for_removal(&self) {
        if self.updating.get() {
            self.updating.set(false);
            self.removing.set(false);
            self.queue_event("abort");
            self.queue_event("updateend");
        }
    }

    fn player(&self) -> Option<Arc<Mutex<dyn Player>>> {
        self.parent
            .get()
            .and_then(|parent| parent.media_element())
            .and_then(|element| element.mse_player())
    }

    fn call_player(
        &self,
        f: impl FnOnce(&dyn Player) -> Result<(), PlayerError>,
    ) -> Result<(), PlayerError> {
        match self.player() {
            Some(player) => f(&*player.lock().unwrap()),
            None => Err(PlayerError::Backend("MediaSource is not attached".into())),
        }
    }

    fn set_buffered(&self, ranges: &[Range<f64>]) {
        let mut buffered = TimeRangesContainer::default();
        for range in ranges {
            let _ = buffered.add(range.start, range.end);
        }
        *self.buffered.borrow_mut() = buffered;
    }

    fn fire(&self, cx: &mut JSContext, name: &str) {
        self.upcast::<EventTarget>()
            .fire_event(cx, Atom::from(name));
    }

    fn queue_event(&self, name: &str) {
        self.global()
            .task_manager()
            .media_element_task_source()
            .queue_simple_event(self.upcast(), Atom::from(name));
    }

    /// The checks every mutating attribute setter and method starts with; returns the parent.
    fn check_not_removed_or_updating(&self) -> Fallible<DomRoot<MediaSource>> {
        let Some(parent) = self.parent.get() else {
            return Err(Error::InvalidState(Some(
                "SourceBuffer was removed from its MediaSource".into(),
            )));
        };
        if self.updating.get() {
            return Err(Error::InvalidState(Some("SourceBuffer is updating".into())));
        }
        Ok(parent)
    }

    /// The checks of mode and timestampOffset setters: also reopen an ended MediaSource.
    fn check_and_reopen(&self) -> ErrorResult {
        let parent = self.check_not_removed_or_updating()?;
        if parent.ready_state() == MediaSourceReadyState::Ended {
            parent.reopen();
        }
        Ok(())
    }

    /// The MseAppendDone answer: the end of the buffer append algorithm, or the append error
    /// algorithm.
    pub(crate) fn append_done(&self, cx: &mut JSContext, result: Result<Vec<Range<f64>>, String>) {
        if self.stale_answers.get() > 0 {
            self.stale_answers.set(self.stale_answers.get() - 1);
            if let Ok(ranges) = result {
                self.set_buffered(&ranges);
            }
            return;
        }
        if !self.updating.get() || self.removing.get() {
            return;
        }
        match result {
            Ok(ranges) => {
                self.set_buffered(&ranges);
                self.updating.set(false);
                self.buffered_changed(cx);
                self.fire(cx, "update");
                self.fire(cx, "updateend");
            },
            Err(error) => {
                // <https://w3c.github.io/media-source/#sourcebuffer-append-error>
                warn!("MSE append error on buffer {}: {error}", self.id);
                if let Err(error) = self.call_player(|p| p.mse_reset_parser(self.id)) {
                    warn!("mse_reset_parser: {error:?}");
                }
                self.updating.set(false);
                self.fire(cx, "error");
                self.fire(cx, "updateend");
                if let Some(parent) = self.parent.get() {
                    parent.end_of_stream_algorithm(cx, Some(EndOfStreamError::Decode));
                }
            },
        }
    }

    /// The MseRemoveDone answer: the end of the range removal algorithm.
    pub(crate) fn remove_done(&self, cx: &mut JSContext, ranges: Vec<Range<f64>>) {
        self.set_buffered(&ranges);
        if !self.updating.get() || !self.removing.get() {
            return;
        }
        self.updating.set(false);
        self.removing.set(false);
        self.buffered_changed(cx);
        self.fire(cx, "update");
        self.fire(cx, "updateend");
    }

    /// The MseInitSegment answer: <https://w3c.github.io/media-source/#sourcebuffer-init-segment-received>
    pub(crate) fn init_segment_received(&self, cx: &mut JSContext, tracks: MseTracks) {
        let Some(parent) = self.parent.get() else {
            return;
        };
        // Step 1. If the duration is NaN, use the segment's duration, else +Infinity. A fragmented
        // MP4 says 0 for "unknown".
        if parent.duration().is_nan() {
            let duration = tracks
                .duration
                .filter(|d| *d > 0. && d.is_finite())
                .unwrap_or(f64::INFINITY);
            parent.duration_change(duration);
        }
        // Steps 5.x: the first initialization segment of this buffer makes it active.
        if self.init_tracks.get().is_none() {
            self.init_tracks.set(Some((tracks.audio, tracks.video)));
            parent.activate(self);
        }
        // Step 6: HAVE_METADATA once every SourceBuffer has had its first initialization segment.
        if let Some(element) = parent.media_element() {
            element.mse_init_segment_received(cx, &parent);
        }
    }

    fn buffered_changed(&self, cx: &mut JSContext) {
        if let Some(element) = self.parent.get().and_then(|p| p.media_element()) {
            element.mse_buffered_changed(cx);
        }
    }
}

impl SourceBufferMethods<crate::DomTypeHolder> for SourceBuffer {
    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-mode>
    fn Mode(&self) -> AppendMode {
        self.mode.get()
    }

    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-mode>
    // shortcut: "sequence" is stored but appends behave as "segments" (the backend doesn't report
    // the coded frame group end); upgrade if a site needs it (HLS-style TS/AAC in shaka).
    fn SetMode(&self, value: AppendMode) -> ErrorResult {
        self.check_and_reopen()?;
        self.mode.set(value);
        Ok(())
    }

    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-updating>
    fn Updating(&self) -> bool {
        self.updating.get()
    }

    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-buffered>
    fn GetBuffered(&self, cx: &mut JSContext) -> Fallible<DomRoot<TimeRanges>> {
        if self.parent.get().is_none() {
            return Err(Error::InvalidState(None));
        }
        Ok(TimeRanges::new(
            cx,
            self.global().as_window(),
            self.buffered_ranges(),
        ))
    }

    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-timestampoffset>
    fn TimestampOffset(&self) -> Finite<f64> {
        Finite::wrap(self.timestamp_offset.get())
    }

    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-timestampoffset>
    fn SetTimestampOffset(&self, value: Finite<f64>) -> ErrorResult {
        self.check_and_reopen()?;
        self.timestamp_offset.set(*value);
        Ok(())
    }

    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-appendwindowstart>
    fn AppendWindowStart(&self) -> Finite<f64> {
        Finite::wrap(self.append_window_start.get())
    }

    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-appendwindowstart>
    fn SetAppendWindowStart(&self, value: Finite<f64>) -> ErrorResult {
        self.check_not_removed_or_updating()?;
        if *value < 0. || *value >= self.append_window_end.get() {
            return Err(Error::Type(c"appendWindowStart out of range".to_owned()));
        }
        self.append_window_start.set(*value);
        Ok(())
    }

    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-appendwindowend>
    fn AppendWindowEnd(&self) -> f64 {
        self.append_window_end.get()
    }

    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-appendwindowend>
    fn SetAppendWindowEnd(&self, value: f64) -> ErrorResult {
        self.check_not_removed_or_updating()?;
        if value.is_nan() || value <= self.append_window_start.get() {
            return Err(Error::Type(c"appendWindowEnd out of range".to_owned()));
        }
        self.append_window_end.set(value);
        Ok(())
    }

    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-appendbuffer>
    fn AppendBuffer(&self, data: ArrayBufferViewOrArrayBuffer) -> ErrorResult {
        // The prepare append algorithm.
        let parent = self.check_not_removed_or_updating()?;
        if parent
            .media_element()
            .is_none_or(|element| element.mse_in_error_state())
        {
            return Err(Error::InvalidState(Some(
                "The media element has an error".into(),
            )));
        }
        if parent.ready_state() == MediaSourceReadyState::Ended {
            parent.reopen();
        }
        // shortcut: no buffer-full check (QuotaExceededError); sites evict with remove() anyway.

        let bytes = get_buffer_source_copy((&data).into());
        let window = self.append_window_start.get()..self.append_window_end.get();
        let offset = self.timestamp_offset.get();
        self.call_player(|p| p.mse_append(self.id, bytes, offset, window))
            .map_err(|e| Error::InvalidState(Some(format!("mse_append: {e:?}"))))?;
        self.updating.set(true);
        self.queue_event("updatestart");
        Ok(())
    }

    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-abort>
    fn Abort(&self, cx: &mut JSContext) -> ErrorResult {
        let Some(parent) = self.parent.get() else {
            return Err(Error::InvalidState(None));
        };
        if parent.ready_state() != MediaSourceReadyState::Open {
            return Err(Error::InvalidState(Some("MediaSource is not open".into())));
        }
        if self.removing.get() {
            return Err(Error::InvalidState(Some("A remove() is running".into())));
        }
        if self.updating.get() {
            self.stale_answers.set(self.stale_answers.get() + 1);
            self.updating.set(false);
            self.fire(cx, "abort");
            self.fire(cx, "updateend");
        }
        if let Err(error) = self.call_player(|p| p.mse_reset_parser(self.id)) {
            warn!("mse_reset_parser: {error:?}");
        }
        self.append_window_start.set(0.);
        self.append_window_end.set(f64::INFINITY);
        Ok(())
    }

    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-changetype>
    fn ChangeType(&self, _type: DOMString) -> ErrorResult {
        Err(Error::NotSupported(Some(
            "changeType is not supported".into(),
        )))
    }

    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-remove>
    fn Remove(&self, start: Finite<f64>, end: f64) -> ErrorResult {
        let parent = self.check_not_removed_or_updating()?;
        let duration = parent.duration();
        if duration.is_nan() {
            return Err(Error::Type(c"duration is NaN".to_owned()));
        }
        if *start < 0. || *start > duration {
            return Err(Error::Type(c"start out of range".to_owned()));
        }
        if end.is_nan() || end <= *start {
            return Err(Error::Type(c"end out of range".to_owned()));
        }
        if parent.ready_state() == MediaSourceReadyState::Ended {
            parent.reopen();
        }
        self.call_player(|p| p.mse_remove(self.id, *start..end))
            .map_err(|e| Error::InvalidState(Some(format!("mse_remove: {e:?}"))))?;
        self.updating.set(true);
        self.removing.set(true);
        self.queue_event("updatestart");
        Ok(())
    }

    // https://w3c.github.io/media-source/#dom-sourcebuffer-onupdatestart
    event_handler!(updatestart, GetOnupdatestart, SetOnupdatestart);

    // https://w3c.github.io/media-source/#dom-sourcebuffer-onupdate
    event_handler!(update, GetOnupdate, SetOnupdate);

    // https://w3c.github.io/media-source/#dom-sourcebuffer-onupdateend
    event_handler!(updateend, GetOnupdateend, SetOnupdateend);

    // https://w3c.github.io/media-source/#dom-sourcebuffer-onerror
    event_handler!(error, GetOnerror, SetOnerror);

    // https://w3c.github.io/media-source/#dom-sourcebuffer-onabort
    event_handler!(abort, GetOnabort, SetOnabort);
}
