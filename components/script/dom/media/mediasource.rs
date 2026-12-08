/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! NeoSymbian (WB7b): <https://w3c.github.io/media-source/#mediasource>
//!
//! Attached to an HTMLMediaElement through `URL.createObjectURL(mediaSource)` or `srcObject`. The
//! element's player parses the bytes (`Player::mse_*`); the SourceBuffers keep the state machines.

use std::cell::Cell;

use dom_struct::dom_struct;
use js::context::JSContext;
use js::rust::HandleObject;
use script_bindings::reflector::reflect_dom_object_with_proto;
use servo_media::{ServoMedia, SupportsMediaType};
use stylo_atoms::Atom;

use crate::dom::bindings::codegen::Bindings::MediaSourceBinding::{
    EndOfStreamError, MediaSourceMethods, ReadyState,
};
use crate::dom::bindings::error::{Error, ErrorResult, Fallible};
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::num::Finite;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::{Dom, DomRoot, MutNullableDom};
use crate::dom::bindings::str::DOMString;
use crate::dom::eventtarget::EventTarget;
use crate::dom::html::htmlmediaelement::HTMLMediaElement;
use crate::dom::sourcebuffer::SourceBuffer;
use crate::dom::sourcebufferlist::SourceBufferList;
use crate::dom::timeranges::TimeRangesContainer;
use crate::dom::window::Window;

#[dom_struct]
pub(crate) struct MediaSource {
    eventtarget: EventTarget,
    source_buffers: Dom<SourceBufferList>,
    active_source_buffers: Dom<SourceBufferList>,
    ready_state: Cell<ReadyState>,
    duration: Cell<f64>,
    live_seekable_range: Cell<Option<(f64, f64)>>,
    /// The element this MediaSource is attached to.
    media_element: MutNullableDom<HTMLMediaElement>,
    /// The next SourceBuffer id for the backend (unique per MediaSource, so per player).
    next_id: Cell<u32>,
}

impl MediaSource {
    fn new_with_proto(
        cx: &mut JSContext,
        window: &Window,
        proto: Option<HandleObject>,
    ) -> DomRoot<MediaSource> {
        let source_buffers = SourceBufferList::new(cx, window);
        let active_source_buffers = SourceBufferList::new(cx, window);
        reflect_dom_object_with_proto(
            cx,
            Box::new(MediaSource {
                eventtarget: EventTarget::new_inherited(),
                source_buffers: Dom::from_ref(&*source_buffers),
                active_source_buffers: Dom::from_ref(&*active_source_buffers),
                ready_state: Cell::new(ReadyState::Closed),
                duration: Cell::new(f64::NAN),
                live_seekable_range: Cell::new(None),
                media_element: Default::default(),
                next_id: Cell::new(1),
            }),
            window,
            proto,
        )
    }

    pub(crate) fn ready_state(&self) -> ReadyState {
        self.ready_state.get()
    }

    pub(crate) fn duration(&self) -> f64 {
        self.duration.get()
    }

    pub(crate) fn media_element(&self) -> Option<DomRoot<HTMLMediaElement>> {
        self.media_element.get()
    }

    pub(crate) fn source_buffers(&self) -> Vec<DomRoot<SourceBuffer>> {
        self.source_buffers.to_vec()
    }

    pub(crate) fn source_buffer_by_id(&self, id: u32) -> Option<DomRoot<SourceBuffer>> {
        self.source_buffers
            .to_vec()
            .into_iter()
            .find(|buffer| buffer.id() == id)
    }

    fn queue_event(&self, name: &str) {
        self.global()
            .task_manager()
            .media_element_task_source()
            .queue_simple_event(self.upcast(), Atom::from(name));
    }

    /// <https://w3c.github.io/media-source/#mediasource-attach>: the element's player exists.
    pub(crate) fn attach(&self, element: &HTMLMediaElement) {
        self.media_element.set(Some(element));
        self.ready_state.set(ReadyState::Open);
        self.queue_event("sourceopen");
    }

    /// <https://w3c.github.io/media-source/#mediasource-detach>
    pub(crate) fn detach(&self) {
        self.ready_state.set(ReadyState::Closed);
        self.duration.set(f64::NAN);
        self.live_seekable_range.set(None);
        for buffer in self.source_buffers.to_vec() {
            buffer.detach();
        }
        self.active_source_buffers.clear();
        self.source_buffers.clear();
        self.media_element.set(None);
        self.queue_event("sourceclose");
    }

    /// An append or remove on an "ended" MediaSource opens it again.
    pub(crate) fn reopen(&self) {
        self.ready_state.set(ReadyState::Open);
        self.queue_event("sourceopen");
    }

    /// A SourceBuffer received its first initialization segment.
    // shortcut: every buffer with an init segment is active (no track selection); fine for one
    // audio and one video buffer, as YouTube, dash.js and shaka use.
    pub(crate) fn activate(&self, buffer: &SourceBuffer) {
        if !self.active_source_buffers.contains(buffer) {
            self.active_source_buffers.push(buffer);
        }
    }

    /// The intersection of the active buffers' ranges, as the element's `buffered`
    /// (<https://w3c.github.io/media-source/#dom-htmlmediaelement-buffered>).
    pub(crate) fn buffered(&self) -> TimeRangesContainer {
        let buffers = self.active_source_buffers.to_vec();
        let ended = self.ready_state.get() == ReadyState::Ended;
        let lists: Vec<Vec<(f64, f64)>> = buffers
            .iter()
            .map(|buffer| ranges_of(&buffer.buffered_ranges()))
            .collect();
        let mut result = TimeRangesContainer::default();
        for (start, end) in intersect(&lists, ended) {
            let _ = result.add(start, end);
        }
        result
    }

    /// The element's `seekable`: <https://w3c.github.io/media-source/#htmlmediaelement-extensions>
    pub(crate) fn seekable(&self) -> TimeRangesContainer {
        let mut seekable = TimeRangesContainer::default();
        let duration = self.duration.get();
        if duration.is_nan() {
            return seekable;
        }
        if duration.is_finite() {
            let _ = seekable.add(0., duration);
            return seekable;
        }
        let buffered = ranges_of(&self.buffered());
        let (mut start, mut end) = (buffered.first().map(|r| r.0), buffered.last().map(|r| r.1));
        if let Some((live_start, live_end)) = self.live_seekable_range.get() {
            start = Some(start.map_or(live_start, |s| s.min(live_start)));
            end = Some(end.map_or(live_end, |e| e.max(live_end)));
        }
        if let (Some(start), Some(end)) = (start, end) {
            let _ = seekable.add(start, end);
        }
        seekable
    }

    /// <https://w3c.github.io/media-source/#duration-change-algorithm>
    pub(crate) fn duration_change(&self, new_duration: f64) {
        if self.duration.get() == new_duration {
            return;
        }
        // shortcut: no InvalidStateError for a duration below the highest buffered timestamp
        // (sites set the manifest's duration, which can be a frame short); the backend clamps.
        self.duration.set(new_duration);
        if let Some(element) = self.media_element.get() {
            element.mse_duration_changed(new_duration);
        }
    }

    /// <https://w3c.github.io/media-source/#end-of-stream-algorithm>
    pub(crate) fn end_of_stream_algorithm(
        &self,
        cx: &mut JSContext,
        error: Option<EndOfStreamError>,
    ) {
        self.ready_state.set(ReadyState::Ended);
        self.queue_event("sourceended");
        let Some(element) = self.media_element.get() else {
            return;
        };
        match error {
            None => {
                let end = self
                    .source_buffers
                    .to_vec()
                    .iter()
                    .flat_map(|buffer| ranges_of(&buffer.buffered_ranges()).last().map(|r| r.1))
                    .fold(f64::NAN, f64::max);
                if !end.is_nan() {
                    self.duration_change(end);
                }
                element.mse_end_of_stream(cx);
            },
            Some(error) => element.mse_error(cx, error == EndOfStreamError::Decode),
        }
    }

    fn check_open_and_idle(&self) -> ErrorResult {
        if self.ready_state.get() != ReadyState::Open {
            return Err(Error::InvalidState(Some("MediaSource is not open".into())));
        }
        if self.source_buffers.to_vec().iter().any(|b| b.updating()) {
            return Err(Error::InvalidState(Some(
                "A SourceBuffer is updating".into(),
            )));
        }
        Ok(())
    }
}

/// The ranges of a TimeRangesContainer as pairs.
fn ranges_of(ranges: &TimeRangesContainer) -> Vec<(f64, f64)> {
    (0..ranges.len())
        .filter_map(|i| Some((ranges.start(i).ok()?, ranges.end(i).ok()?)))
        .collect()
}

/// The intersection of sorted range lists. When `ended`, the last range of each list stretches to
/// the highest end of all lists, so the shorter track doesn't cut the end off
/// (<https://w3c.github.io/media-source/#dom-htmlmediaelement-buffered>, step 5).
fn intersect(lists: &[Vec<(f64, f64)>], ended: bool) -> Vec<(f64, f64)> {
    let Some(highest_end) = lists
        .iter()
        .filter_map(|list| list.last().map(|r| r.1))
        .reduce(f64::max)
    else {
        return vec![];
    };
    let mut result: Vec<(f64, f64)> = vec![(0., highest_end)];
    for list in lists {
        let mut list = list.clone();
        if ended && let Some(last) = list.last_mut() {
            last.1 = highest_end;
        }
        let mut next = vec![];
        for &(a_start, a_end) in &result {
            for &(b_start, b_end) in &list {
                let (start, end) = (a_start.max(b_start), a_end.min(b_end));
                if start < end {
                    next.push((start, end));
                }
            }
        }
        result = next;
    }
    result
}

impl MediaSourceMethods<crate::DomTypeHolder> for MediaSource {
    /// <https://w3c.github.io/media-source/#dom-mediasource-constructor>
    fn Constructor(
        cx: &mut JSContext,
        window: &Window,
        proto: Option<HandleObject>,
    ) -> DomRoot<MediaSource> {
        MediaSource::new_with_proto(cx, window, proto)
    }

    /// <https://w3c.github.io/media-source/#dom-mediasource-sourcebuffers>
    fn SourceBuffers(&self) -> DomRoot<SourceBufferList> {
        DomRoot::from_ref(&*self.source_buffers)
    }

    /// <https://w3c.github.io/media-source/#dom-mediasource-activesourcebuffers>
    fn ActiveSourceBuffers(&self) -> DomRoot<SourceBufferList> {
        DomRoot::from_ref(&*self.active_source_buffers)
    }

    /// <https://w3c.github.io/media-source/#dom-mediasource-readystate>
    fn ReadyState(&self) -> ReadyState {
        self.ready_state.get()
    }

    /// <https://w3c.github.io/media-source/#dom-mediasource-duration>
    fn Duration(&self) -> f64 {
        self.duration.get()
    }

    /// <https://w3c.github.io/media-source/#dom-mediasource-duration>
    fn SetDuration(&self, value: f64) -> ErrorResult {
        if value.is_nan() || value < 0. {
            return Err(Error::Type(
                c"duration must be a non-negative number".to_owned(),
            ));
        }
        self.check_open_and_idle()?;
        self.duration_change(value);
        Ok(())
    }

    /// <https://w3c.github.io/media-source/#dom-mediasource-addsourcebuffer>
    fn AddSourceBuffer(
        &self,
        cx: &mut JSContext,
        type_: DOMString,
    ) -> Fallible<DomRoot<SourceBuffer>> {
        let type_ = type_.str().to_string();
        if type_.is_empty() {
            return Err(Error::Type(c"type is empty".to_owned()));
        }
        if !is_type_supported(&type_) {
            return Err(Error::NotSupported(Some(format!(
                "{type_} is not supported"
            ))));
        }
        if self.ready_state.get() != ReadyState::Open {
            return Err(Error::InvalidState(Some("MediaSource is not open".into())));
        }
        let Some(player) = self.media_element.get().and_then(|e| e.mse_player()) else {
            return Err(Error::InvalidState(Some(
                "MediaSource is not attached".into(),
            )));
        };
        let id = self.next_id.get();
        self.next_id.set(id + 1);
        player
            .lock()
            .unwrap()
            .mse_add_source_buffer(id, &type_)
            .map_err(|e| Error::NotSupported(Some(format!("mse_add_source_buffer: {e:?}"))))?;
        let buffer = SourceBuffer::new(cx, self.global().as_window(), self, id);
        self.source_buffers.push(&buffer);
        Ok(buffer)
    }

    /// <https://w3c.github.io/media-source/#dom-mediasource-removesourcebuffer>
    fn RemoveSourceBuffer(&self, buffer: &SourceBuffer) -> ErrorResult {
        if !self.source_buffers.contains(buffer) {
            return Err(Error::NotFound(None));
        }
        buffer.abort_for_removal();
        self.active_source_buffers.remove(buffer);
        self.source_buffers.remove(buffer);
        if let Some(player) = self.media_element.get().and_then(|e| e.mse_player()) &&
            let Err(error) = player.lock().unwrap().mse_remove_source_buffer(buffer.id())
        {
            warn!("mse_remove_source_buffer: {error:?}");
        }
        buffer.detach();
        Ok(())
    }

    /// <https://w3c.github.io/media-source/#dom-mediasource-endofstream>
    fn EndOfStream(&self, cx: &mut JSContext, error: Option<EndOfStreamError>) -> ErrorResult {
        self.check_open_and_idle()?;
        self.end_of_stream_algorithm(cx, error);
        Ok(())
    }

    /// <https://w3c.github.io/media-source/#dom-mediasource-setliveseekablerange>
    fn SetLiveSeekableRange(&self, start: Finite<f64>, end: Finite<f64>) -> ErrorResult {
        let (start, end) = (*start, *end);
        if self.ready_state.get() != ReadyState::Open {
            return Err(Error::InvalidState(None));
        }
        if start < 0. || start > end {
            return Err(Error::Type(c"invalid live seekable range".to_owned()));
        }
        self.live_seekable_range.set(Some((start, end)));
        Ok(())
    }

    /// <https://w3c.github.io/media-source/#dom-mediasource-clearliveseekablerange>
    fn ClearLiveSeekableRange(&self) -> ErrorResult {
        if self.ready_state.get() != ReadyState::Open {
            return Err(Error::InvalidState(None));
        }
        self.live_seekable_range.set(None);
        Ok(())
    }

    /// <https://w3c.github.io/media-source/#dom-mediasource-istypesupported>
    fn IsTypeSupported(_window: &Window, type_: DOMString) -> bool {
        is_type_supported(&type_.str())
    }

    // https://w3c.github.io/media-source/#dom-mediasource-onsourceopen
    event_handler!(sourceopen, GetOnsourceopen, SetOnsourceopen);

    // https://w3c.github.io/media-source/#dom-mediasource-onsourceended
    event_handler!(sourceended, GetOnsourceended, SetOnsourceended);

    // https://w3c.github.io/media-source/#dom-mediasource-onsourceclose
    event_handler!(sourceclose, GetOnsourceclose, SetOnsourceclose);
}

/// The backend's `can_play_type` answers for MSE too (docs apps/browser/wb7-media.md).
/// NeoSymbian: MSE refuses VP9 and AV1, so adaptive sites (YouTube) pick H.264, which decodes fast here; a `<video>`
/// WebM file still plays VP9. shortcut: a fixed list; drop VP9 from it once VP9 decodes in real time (Venus, VN5).
fn is_type_supported(type_: &str) -> bool {
    let lower = type_.to_ascii_lowercase();
    if ["vp09", "vp9", "av01"].iter().any(|c| lower.contains(c)) {
        return false;
    }
    !type_.is_empty() && ServoMedia::get().can_play_type(type_) != SupportsMediaType::No
}

#[cfg(test)]
mod tests {
    use super::intersect;

    #[test]
    fn intersection_of_audio_and_video() {
        let video = vec![(0., 4.), (6., 10.)];
        let audio = vec![(0.02, 9.)];
        assert_eq!(
            intersect(&[video.clone(), audio.clone()], false),
            vec![(0.02, 4.), (6., 9.)]
        );
        // Ended: the shorter last range stretches to the highest end.
        assert_eq!(
            intersect(&[video, audio], true),
            vec![(0.02, 4.), (6., 10.)]
        );
        assert_eq!(intersect(&[], false), vec![]);
        assert_eq!(intersect(&[vec![]], false), vec![]);
    }
}
