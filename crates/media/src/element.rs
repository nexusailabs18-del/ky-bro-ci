//! Minimal media-element support helpers — KYVELIX-W236A.
//!
//! The DOM-facing `<video>`/`<audio>` element lives in `crates/cdp` (the
//! JS prelude). This module is the **engine-side half** of that wiring:
//! the readyState / networkState / MediaError model and the event queue
//! the element fires, as plain Rust values the CDP layer can drive and
//! serialize. It exists so the CDP layer never has to invent its own
//! constants or event names — the numbers and strings here are the ones
//! the HTML spec fixes, and the ones WPT media tests assert on.
//!
//! Scope is deliberately minimal: no decoding, no fetching, no timers.
//! The element state machine below tracks exactly what the spec's
//! `HTMLMediaElement` attribute set exposes before playback starts and
//! the events a media pipeline fires on the way there:
//!
//! ```text
//!   new() ──load_start()──▶ NETWORK_LOADING + loadstart
//!        ──metadata_loaded(d)──▶ HAVE_METADATA + durationchange? + loadedmetadata
//!        ──data_loaded()──▶ HAVE_CURRENT_DATA + loadeddata
//!        ──can_play()──▶ HAVE_FUTURE_DATA + canplay
//!        ──can_play_through()──▶ HAVE_ENOUGH_DATA + canplaythrough
//!        ──fail(code)──▶ error set, HAVE_NOTHING + error
//! ```
//!
//! Events accumulate in an internal queue; the CDP layer drains them with
//! [`MediaElementState::drain_events`] after each pipeline step and
//! dispatches them as DOM events on the element.

use std::fmt;

/// `HTMLMediaElement.readyState` — the spec's five constants.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u8)]
pub enum ReadyState {
    /// `HAVE_NOTHING` (0) — no data yet.
    HaveNothing = 0,
    /// `HAVE_METADATA` (1) — duration and dimensions known.
    HaveMetadata = 1,
    /// `HAVE_CURRENT_DATA` (2) — data for the current playback position.
    HaveCurrentData = 2,
    /// `HAVE_FUTURE_DATA` (3) — data for the current position and at
    /// least a little beyond it.
    HaveFutureData = 3,
    /// `HAVE_ENOUGH_DATA` (4) — enough data to play through.
    HaveEnoughData = 4,
}

impl ReadyState {
    /// The numeric value the `readyState` IDL attribute reflects.
    pub fn as_u8(self) -> u8 {
        self as u8
    }

    /// Inverse of [`as_u8`](Self::as_u8); `None` for out-of-range values.
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::HaveNothing),
            1 => Some(Self::HaveMetadata),
            2 => Some(Self::HaveCurrentData),
            3 => Some(Self::HaveFutureData),
            4 => Some(Self::HaveEnoughData),
            _ => None,
        }
    }
}

impl fmt::Display for ReadyState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::HaveNothing => "HAVE_NOTHING",
            Self::HaveMetadata => "HAVE_METADATA",
            Self::HaveCurrentData => "HAVE_CURRENT_DATA",
            Self::HaveFutureData => "HAVE_FUTURE_DATA",
            Self::HaveEnoughData => "HAVE_ENOUGH_DATA",
        })
    }
}

/// `HTMLMediaElement.networkState` — the spec's four constants.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum NetworkState {
    /// `NETWORK_EMPTY` (0) — element not initialised / load aborted.
    Empty = 0,
    /// `NETWORK_IDLE` (1) — resource selected, no fetch in flight.
    Idle = 1,
    /// `NETWORK_LOADING` (2) — fetching data.
    Loading = 2,
    /// `NETWORK_NO_SOURCE` (3) — no source could be selected.
    NoSource = 3,
}

impl NetworkState {
    /// The numeric value the `networkState` IDL attribute reflects.
    pub fn as_u8(self) -> u8 {
        self as u8
    }

    /// Inverse of [`as_u8`](Self::as_u8); `None` for out-of-range values.
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Empty),
            1 => Some(Self::Idle),
            2 => Some(Self::Loading),
            3 => Some(Self::NoSource),
            _ => None,
        }
    }
}

impl fmt::Display for NetworkState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Empty => "NETWORK_EMPTY",
            Self::Idle => "NETWORK_IDLE",
            Self::Loading => "NETWORK_LOADING",
            Self::NoSource => "NETWORK_NO_SOURCE",
        })
    }
}

/// `MediaError.code` — the spec's four constants.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum MediaErrorCode {
    /// `MEDIA_ERR_ABORTED` (1) — fetch aborted by the user agent.
    Aborted = 1,
    /// `MEDIA_ERR_NETWORK` (2) — network error while fetching.
    Network = 2,
    /// `MEDIA_ERR_DECODE` (3) — decoding failed.
    Decode = 3,
    /// `MEDIA_ERR_SRC_NOT_SUPPORTED` (4) — no supported source.
    SrcNotSupported = 4,
}

impl MediaErrorCode {
    /// The numeric value the `MediaError.code` IDL attribute reflects.
    pub fn as_u8(self) -> u8 {
        self as u8
    }

    /// Inverse of [`as_u8`](Self::as_u8); `None` for out-of-range values.
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            1 => Some(Self::Aborted),
            2 => Some(Self::Network),
            3 => Some(Self::Decode),
            4 => Some(Self::SrcNotSupported),
            _ => None,
        }
    }

    /// The spec's default message for this code.
    pub fn message(self) -> &'static str {
        match self {
            Self::Aborted => "MEDIA_ERR_ABORTED",
            Self::Network => "MEDIA_ERR_NETWORK",
            Self::Decode => "MEDIA_ERR_DECODE",
            Self::SrcNotSupported => "MEDIA_ERR_SRC_NOT_SUPPORTED",
        }
    }
}

impl fmt::Display for MediaErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.message())
    }
}

/// The `error` IDL attribute value — a `MediaError` object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaError {
    /// `MediaError.code`.
    pub code: MediaErrorCode,
    /// `MediaError.message`. Defaults to [`MediaErrorCode::message`].
    pub message: String,
}

impl MediaError {
    /// A `MediaError` with the spec's default message for `code`.
    pub fn new(code: MediaErrorCode) -> Self {
        Self {
            code,
            message: code.message().to_string(),
        }
    }

    /// A `MediaError` with a caller-supplied message.
    pub fn with_message(code: MediaErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl fmt::Display for MediaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for MediaError {}

/// Events a media element can fire. [`MediaEvent::as_str`] returns the
/// exact DOM event name the CDP layer dispatches.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MediaEvent {
    /// `loadstart` — the load algorithm began.
    LoadStart,
    /// `progress` — the user agent is fetching data.
    Progress,
    /// `suspend` — fetching is intentionally suspended.
    Suspend,
    /// `abort` — fetch aborted, not an error.
    Abort,
    /// `error` — the element failed (see [`MediaElementState::error`]).
    Error,
    /// `emptied` — the element was reset to its initial state.
    Emptied,
    /// `stalled` — fetching is in progress but no data is arriving.
    Stalled,
    /// `loadedmetadata` — duration and dimensions are known.
    LoadedMetadata,
    /// `loadeddata` — data for the current position is available.
    LoadedData,
    /// `canplay` — playback could start (readyState ≥ HAVE_FUTURE_DATA).
    CanPlay,
    /// `canplaythrough` — playback could start and finish without buffering.
    CanPlayThrough,
    /// `playing` — playback is actually running.
    Playing,
    /// `waiting` — playback stopped waiting for data.
    Waiting,
    /// `seeking` — a seek operation began.
    Seeking,
    /// `seeked` — a seek operation completed.
    Seeked,
    /// `ended` — playback reached the end.
    Ended,
    /// `durationchange` — `duration` changed.
    DurationChange,
    /// `volumechange` — `volume` or `muted` changed.
    VolumeChange,
    /// `ratechange` — `playbackRate` or `defaultPlaybackRate` changed.
    RateChange,
    /// `timeupdate` — `currentTime` changed.
    TimeUpdate,
    /// `play` — `play()` was called (or autoplay began).
    Play,
    /// `pause` — playback was paused.
    Pause,
    /// `resize` — the video's intrinsic dimensions changed (`<video>` only).
    Resize,
}

impl MediaEvent {
    /// The DOM event name, exactly as the CDP layer dispatches it.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::LoadStart => "loadstart",
            Self::Progress => "progress",
            Self::Suspend => "suspend",
            Self::Abort => "abort",
            Self::Error => "error",
            Self::Emptied => "emptied",
            Self::Stalled => "stalled",
            Self::LoadedMetadata => "loadedmetadata",
            Self::LoadedData => "loadeddata",
            Self::CanPlay => "canplay",
            Self::CanPlayThrough => "canplaythrough",
            Self::Playing => "playing",
            Self::Waiting => "waiting",
            Self::Seeking => "seeking",
            Self::Seeked => "seeked",
            Self::Ended => "ended",
            Self::DurationChange => "durationchange",
            Self::VolumeChange => "volumechange",
            Self::RateChange => "ratechange",
            Self::TimeUpdate => "timeupdate",
            Self::Play => "play",
            Self::Pause => "pause",
            Self::Resize => "resize",
        }
    }
}

impl fmt::Display for MediaEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The engine-side state of one `<video>`/`<audio>` element.
///
/// Drive it from the media pipeline; drain the event queue with
/// [`drain_events`](Self::drain_events) and dispatch each event on the
/// DOM element. All state transitions that the HTML spec ties to an
/// event fire that event into the queue.
#[derive(Debug, Clone)]
pub struct MediaElementState {
    network_state: NetworkState,
    ready_state: ReadyState,
    error: Option<MediaError>,
    paused: bool,
    ended: bool,
    current_time: f64,
    duration: f64,
    events: Vec<MediaEvent>,
}

impl Default for MediaElementState {
    fn default() -> Self {
        Self::new()
    }
}

impl MediaElementState {
    /// A fresh element: `NETWORK_EMPTY`, `HAVE_NOTHING`, paused, no error,
    /// `duration` = NaN (the spec's "unknown" value).
    pub fn new() -> Self {
        Self {
            network_state: NetworkState::Empty,
            ready_state: ReadyState::HaveNothing,
            error: None,
            paused: true,
            ended: false,
            current_time: 0.0,
            duration: f64::NAN,
            events: Vec::new(),
        }
    }

    /// `networkState` IDL attribute.
    pub fn network_state(&self) -> NetworkState {
        self.network_state
    }

    /// `readyState` IDL attribute.
    pub fn ready_state(&self) -> ReadyState {
        self.ready_state
    }

    /// `error` IDL attribute — `None` until [`fail`](Self::fail) is called.
    pub fn error(&self) -> Option<&MediaError> {
        self.error.as_ref()
    }

    /// `paused` IDL attribute.
    pub fn paused(&self) -> bool {
        self.paused
    }

    /// `ended` IDL attribute.
    pub fn ended(&self) -> bool {
        self.ended
    }

    /// `currentTime` IDL attribute, in seconds.
    pub fn current_time(&self) -> f64 {
        self.current_time
    }

    /// `duration` IDL attribute, in seconds. NaN when unknown.
    pub fn duration(&self) -> f64 {
        self.duration
    }

    /// Drain the pending event queue. The CDP layer calls this after each
    /// pipeline step and dispatches the events, in order, on the element.
    pub fn drain_events(&mut self) -> Vec<MediaEvent> {
        std::mem::take(&mut self.events)
    }

    /// True when the element has an error set.
    pub fn has_error(&self) -> bool {
        self.error.is_some()
    }

    /// The load algorithm started: `NETWORK_LOADING` + `loadstart`.
    pub fn load_start(&mut self) {
        self.network_state = NetworkState::Loading;
        self.error = None;
        self.push(MediaEvent::LoadStart);
    }

    /// Metadata (duration/dimensions) is known: `HAVE_METADATA` +
    /// `loadedmetadata`. Fires `durationchange` first when `duration`
    /// actually changed (NaN-aware).
    pub fn metadata_loaded(&mut self, duration: Option<f64>) {
        if let Some(d) = duration {
            self.set_duration(d);
        }
        if self.ready_state < ReadyState::HaveMetadata {
            self.ready_state = ReadyState::HaveMetadata;
        }
        self.push(MediaEvent::LoadedMetadata);
    }

    /// Data for the current position is available: `HAVE_CURRENT_DATA` +
    /// `loadeddata`.
    pub fn data_loaded(&mut self) {
        if self.ready_state < ReadyState::HaveCurrentData {
            self.ready_state = ReadyState::HaveCurrentData;
        }
        self.push(MediaEvent::LoadedData);
    }

    /// Enough data to start playback: `HAVE_FUTURE_DATA` + `canplay`.
    pub fn can_play(&mut self) {
        if self.ready_state < ReadyState::HaveFutureData {
            self.ready_state = ReadyState::HaveFutureData;
        }
        self.push(MediaEvent::CanPlay);
    }

    /// Enough data to play through: `HAVE_ENOUGH_DATA` + `canplaythrough`.
    pub fn can_play_through(&mut self) {
        self.ready_state = ReadyState::HaveEnoughData;
        self.network_state = NetworkState::Idle;
        self.push(MediaEvent::CanPlayThrough);
    }

    /// `play()` was called (or autoplay began). Fires `play`, and `playing`
    /// immediately when the element already has enough data; otherwise the
    /// pipeline fires `playing` later via [`playing`](Self::playing).
    pub fn play(&mut self) {
        if self.ended {
            self.current_time = 0.0;
            self.ended = false;
        }
        self.paused = false;
        self.push(MediaEvent::Play);
        if self.ready_state >= ReadyState::HaveFutureData {
            self.push(MediaEvent::Playing);
        }
    }

    /// `pause()` was called. Fires `pause` only on an actual transition.
    pub fn pause(&mut self) {
        if !self.paused {
            self.paused = true;
            self.push(MediaEvent::Pause);
        }
    }

    /// Playback actually started/resumed (data became available).
    pub fn playing(&mut self) {
        self.push(MediaEvent::Playing);
    }

    /// Playback stalled waiting for data.
    pub fn waiting(&mut self) {
        self.push(MediaEvent::Waiting);
    }

    /// A seek operation began.
    pub fn seeking(&mut self) {
        self.push(MediaEvent::Seeking);
    }

    /// A seek operation completed.
    pub fn seeked(&mut self) {
        self.push(MediaEvent::Seeked);
    }

    /// Playback reached the end: `ended` + `pause` semantics per spec.
    pub fn playback_ended(&mut self) {
        self.ended = true;
        self.paused = true;
        self.push(MediaEvent::Ended);
    }

    /// Set `currentTime` (clamped to ≥ 0) and fire `timeupdate`.
    pub fn set_current_time(&mut self, t: f64) {
        self.current_time = if t.is_finite() { t.max(0.0) } else { 0.0 };
        self.push(MediaEvent::TimeUpdate);
    }

    /// Set `duration` and fire `durationchange` when it changed
    /// (NaN-aware: NaN → NaN is not a change).
    pub fn set_duration(&mut self, d: f64) {
        let changed = match (self.duration.is_nan(), d.is_nan()) {
            (true, true) => false,
            (true, false) | (false, true) => true,
            (false, false) => self.duration != d,
        };
        if changed {
            self.duration = d;
            self.push(MediaEvent::DurationChange);
        }
    }

    /// `volume` or `muted` changed.
    pub fn volume_change(&mut self) {
        self.push(MediaEvent::VolumeChange);
    }

    /// `playbackRate` or `defaultPlaybackRate` changed.
    pub fn rate_change(&mut self) {
        self.push(MediaEvent::RateChange);
    }

    /// The element fetched more data.
    pub fn progress(&mut self) {
        self.push(MediaEvent::Progress);
    }

    /// Fetching was intentionally suspended.
    pub fn suspend(&mut self) {
        self.push(MediaEvent::Suspend);
    }

    /// Fetching is in progress but no data is arriving.
    pub fn stalled(&mut self) {
        self.push(MediaEvent::Stalled);
    }

    /// The fetch was aborted (not an error).
    pub fn abort(&mut self) {
        self.push(MediaEvent::Abort);
    }

    /// The video's intrinsic dimensions changed.
    pub fn resize(&mut self) {
        self.push(MediaEvent::Resize);
    }

    /// Reset the element to its initial state and fire `emptied`.
    /// Any still-queued events are discarded — after `emptied` the
    /// element reports a fresh state.
    pub fn emptied(&mut self) {
        *self = Self::new();
        self.push(MediaEvent::Emptied);
    }

    /// The element failed. Sets the `error` attribute, drops
    /// `readyState` to `HAVE_NOTHING`, moves `networkState` to
    /// `NETWORK_NO_SOURCE` for [`MediaErrorCode::SrcNotSupported`] and
    /// `NETWORK_EMPTY` otherwise, and fires `error`.
    pub fn fail(&mut self, code: MediaErrorCode) {
        self.fail_with_message(code, code.message());
    }

    /// [`fail`](Self::fail) with a caller-supplied message.
    pub fn fail_with_message(&mut self, code: MediaErrorCode, message: impl Into<String>) {
        self.error = Some(MediaError::with_message(code, message));
        self.ready_state = ReadyState::HaveNothing;
        self.network_state = match code {
            MediaErrorCode::SrcNotSupported => NetworkState::NoSource,
            _ => NetworkState::Empty,
        };
        self.push(MediaEvent::Error);
    }

    fn push(&mut self, ev: MediaEvent) {
        self.events.push(ev);
    }
}

/// Default upper bound on live [`MediaElementState`] records in one
/// [`MediaStateRegistry`].
pub const MAX_MEDIA_STATES: usize = 1024;

/// KYVELIX-W553A: owner-scoped registry of per-element media states.
///
/// The CDP host functions (`__kyvelix_media_state_*`) used to keep every
/// state in a process-global map that was only pruned when JS happened to
/// call `__kyvelix_media_state_free`; closing a target/frame never freed
/// them. This registry makes the lifetime explicit:
///
/// * every state is tagged with an `owner` (a tab/context generation),
/// * [`free_owner`](Self::free_owner) drops every state for that owner so
///   target/frame teardown releases audio/video state immediately,
/// * [`clear`](Self::clear) drops everything (used on full engine reset),
/// * creation is bounded by a cap (default [`MAX_MEDIA_STATES`]); when the
///   cap is reached the oldest record is evicted first, so a page that
///   leaks elements without closing them cannot grow the map forever.
#[derive(Debug)]
pub struct MediaStateRegistry {
    states: std::collections::HashMap<u64, MediaElementState>,
    owners: std::collections::HashMap<u64, u64>,
    next_id: u64,
    cap: usize,
}

impl Default for MediaStateRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl MediaStateRegistry {
    pub fn new() -> Self {
        Self::with_cap(MAX_MEDIA_STATES)
    }

    pub fn with_cap(cap: usize) -> Self {
        Self {
            states: std::collections::HashMap::new(),
            owners: std::collections::HashMap::new(),
            next_id: 1,
            cap: cap.max(1),
        }
    }

    pub fn cap(&self) -> usize {
        self.cap
    }

    /// Register a fresh state for `owner` (0 = shared/unknown owner) and
    /// return its id. Evicts the oldest record when the cap is reached.
    pub fn create(&mut self, owner: u64) -> u64 {
        while self.states.len() >= self.cap {
            let Some(oldest) = self.states.keys().min().copied() else {
                break;
            };
            self.states.remove(&oldest);
            self.owners.remove(&oldest);
        }
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1).max(1);
        self.states.insert(id, MediaElementState::new());
        self.owners.insert(id, owner);
        id
    }

    pub fn get(&self, id: u64) -> Option<&MediaElementState> {
        self.states.get(&id)
    }

    pub fn get_mut(&mut self, id: u64) -> Option<&mut MediaElementState> {
        self.states.get_mut(&id)
    }

    /// Drop one state (JS `__kyvelix_media_state_free`). Returns true if a
    /// record was actually removed.
    pub fn free(&mut self, id: u64) -> bool {
        self.owners.remove(&id);
        self.states.remove(&id).is_some()
    }

    /// Drop every state owned by `owner` (target/frame close). Returns the
    /// number of states freed.
    pub fn free_owner(&mut self, owner: u64) -> usize {
        let ids: Vec<u64> = self
            .owners
            .iter()
            .filter_map(|(id, o)| (*o == owner).then_some(*id))
            .collect();
        for id in &ids {
            self.states.remove(id);
            self.owners.remove(id);
        }
        ids.len()
    }

    /// Alias for [`free_owner`](Self::free_owner) for teardown callers.
    pub fn close_owner(&mut self, owner: u64) -> usize {
        self.free_owner(owner)
    }

    /// Drop every state and release the map capacity.
    pub fn clear(&mut self) -> usize {
        let n = self.states.len();
        self.states.clear();
        self.states.shrink_to_fit();
        self.owners.clear();
        self.owners.shrink_to_fit();
        n
    }

    pub fn len(&self) -> usize {
        self.states.len()
    }

    pub fn is_empty(&self) -> bool {
        self.states.is_empty()
    }

    pub fn owner_len(&self, owner: u64) -> usize {
        self.owners.values().filter(|o| **o == owner).count()
    }

    /// Heap bytes of the stored state records (excluding map slack).
    pub fn state_bytes(&self) -> usize {
        self.states.len() * std::mem::size_of::<MediaElementState>()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn drain_names(st: &mut MediaElementState) -> Vec<&'static str> {
        st.drain_events().iter().map(|e| e.as_str()).collect()
    }

    #[test]
    fn spec_constant_values() {
        assert_eq!(ReadyState::HaveNothing.as_u8(), 0);
        assert_eq!(ReadyState::HaveMetadata.as_u8(), 1);
        assert_eq!(ReadyState::HaveCurrentData.as_u8(), 2);
        assert_eq!(ReadyState::HaveFutureData.as_u8(), 3);
        assert_eq!(ReadyState::HaveEnoughData.as_u8(), 4);
        assert_eq!(NetworkState::Empty.as_u8(), 0);
        assert_eq!(NetworkState::Idle.as_u8(), 1);
        assert_eq!(NetworkState::Loading.as_u8(), 2);
        assert_eq!(NetworkState::NoSource.as_u8(), 3);
        assert_eq!(MediaErrorCode::Aborted.as_u8(), 1);
        assert_eq!(MediaErrorCode::Network.as_u8(), 2);
        assert_eq!(MediaErrorCode::Decode.as_u8(), 3);
        assert_eq!(MediaErrorCode::SrcNotSupported.as_u8(), 4);
        assert_eq!(ReadyState::from_u8(4), Some(ReadyState::HaveEnoughData));
        assert_eq!(ReadyState::from_u8(5), None);
        assert_eq!(NetworkState::from_u8(3), Some(NetworkState::NoSource));
        assert_eq!(NetworkState::from_u8(9), None);
        assert_eq!(MediaErrorCode::from_u8(4), Some(MediaErrorCode::SrcNotSupported));
        assert_eq!(MediaErrorCode::from_u8(0), None);
    }

    #[test]
    fn event_names_match_dom() {
        let names: Vec<&'static str> = [
            MediaEvent::LoadStart,
            MediaEvent::Progress,
            MediaEvent::Suspend,
            MediaEvent::Abort,
            MediaEvent::Error,
            MediaEvent::Emptied,
            MediaEvent::Stalled,
            MediaEvent::LoadedMetadata,
            MediaEvent::LoadedData,
            MediaEvent::CanPlay,
            MediaEvent::CanPlayThrough,
            MediaEvent::Playing,
            MediaEvent::Waiting,
            MediaEvent::Seeking,
            MediaEvent::Seeked,
            MediaEvent::Ended,
            MediaEvent::DurationChange,
            MediaEvent::VolumeChange,
            MediaEvent::RateChange,
            MediaEvent::TimeUpdate,
            MediaEvent::Play,
            MediaEvent::Pause,
            MediaEvent::Resize,
        ]
        .iter()
        .map(|e| e.as_str())
        .collect();
        assert_eq!(
            names,
            [
                "loadstart", "progress", "suspend", "abort", "error", "emptied", "stalled",
                "loadedmetadata", "loadeddata", "canplay", "canplaythrough", "playing",
                "waiting", "seeking", "seeked", "ended", "durationchange", "volumechange",
                "ratechange", "timeupdate", "play", "pause", "resize",
            ]
        );
    }

    #[test]
    fn fresh_element_is_empty_and_paused() {
        let st = MediaElementState::new();
        assert_eq!(st.network_state(), NetworkState::Empty);
        assert_eq!(st.ready_state(), ReadyState::HaveNothing);
        assert!(st.error().is_none());
        assert!(st.paused());
        assert!(!st.ended());
        assert_eq!(st.current_time(), 0.0);
        assert!(st.duration().is_nan());
    }

    #[test]
    fn happy_path_load_fires_events_in_order() {
        let mut st = MediaElementState::new();
        st.load_start();
        assert_eq!(st.network_state(), NetworkState::Loading);
        st.metadata_loaded(Some(6.5));
        assert_eq!(st.ready_state(), ReadyState::HaveMetadata);
        assert_eq!(st.duration(), 6.5);
        st.data_loaded();
        assert_eq!(st.ready_state(), ReadyState::HaveCurrentData);
        st.can_play();
        assert_eq!(st.ready_state(), ReadyState::HaveFutureData);
        st.can_play_through();
        assert_eq!(st.ready_state(), ReadyState::HaveEnoughData);
        assert_eq!(st.network_state(), NetworkState::Idle);
        assert_eq!(
            drain_names(&mut st),
            [
                "loadstart",
                "durationchange",
                "loadedmetadata",
                "loadeddata",
                "canplay",
                "canplaythrough",
            ]
        );
    }

    #[test]
    fn ready_state_never_regresses_on_load_events() {
        let mut st = MediaElementState::new();
        st.can_play_through();
        st.data_loaded();
        st.metadata_loaded(None);
        assert_eq!(st.ready_state(), ReadyState::HaveEnoughData);
    }

    #[test]
    fn play_fires_play_and_playing_when_ready() {
        let mut st = MediaElementState::new();
        st.metadata_loaded(Some(10.0));
        st.data_loaded();
        st.can_play();
        let _ = st.drain_events();
        st.play();
        assert!(!st.paused());
        assert_eq!(drain_names(&mut st), ["play", "playing"]);
    }

    #[test]
    fn play_before_data_fires_only_play() {
        let mut st = MediaElementState::new();
        st.load_start();
        let _ = st.drain_events();
        st.play();
        assert_eq!(drain_names(&mut st), ["play"]);
        // The pipeline fires `playing` later, when data arrives.
        st.playing();
        assert_eq!(drain_names(&mut st), ["playing"]);
    }

    #[test]
    fn pause_only_fires_on_transition() {
        let mut st = MediaElementState::new();
        st.pause(); // already paused: no event
        assert!(st.drain_events().is_empty());
        st.play();
        let _ = st.drain_events();
        st.pause();
        assert_eq!(drain_names(&mut st), ["pause"]);
        st.pause();
        assert!(st.drain_events().is_empty());
    }

    #[test]
    fn play_after_ended_rewinds() {
        let mut st = MediaElementState::new();
        st.set_current_time(42.0);
        let _ = st.drain_events();
        st.playback_ended();
        assert!(st.ended());
        assert!(st.paused());
        st.play();
        assert_eq!(st.current_time(), 0.0);
        assert!(!st.ended());
    }

    #[test]
    fn fail_sets_error_and_resets_ready_state() {
        let mut st = MediaElementState::new();
        st.metadata_loaded(Some(3.0));
        st.data_loaded();
        let _ = st.drain_events();
        st.fail(MediaErrorCode::SrcNotSupported);
        let err = st.error().expect("error set");
        assert_eq!(err.code, MediaErrorCode::SrcNotSupported);
        assert_eq!(err.code.as_u8(), 4);
        assert_eq!(err.message, "MEDIA_ERR_SRC_NOT_SUPPORTED");
        assert_eq!(st.ready_state(), ReadyState::HaveNothing);
        assert_eq!(st.network_state(), NetworkState::NoSource);
        assert_eq!(drain_names(&mut st), ["error"]);
    }

    #[test]
    fn fail_network_error_maps_to_network_empty() {
        let mut st = MediaElementState::new();
        st.load_start();
        st.fail(MediaErrorCode::Network);
        assert_eq!(st.network_state(), NetworkState::Empty);
        assert_eq!(st.error().unwrap().code, MediaErrorCode::Network);
    }

    #[test]
    fn fail_with_message_overrides_default() {
        let mut st = MediaElementState::new();
        st.fail_with_message(MediaErrorCode::Decode, "corrupt moov box");
        let err = st.error().unwrap();
        assert_eq!(err.message, "corrupt moov box");
        assert_eq!(err.code, MediaErrorCode::Decode);
    }

    #[test]
    fn emptied_resets_state_and_fires_event() {
        let mut st = MediaElementState::new();
        st.metadata_loaded(Some(12.0));
        st.fail(MediaErrorCode::Decode);
        let _ = st.drain_events();
        st.emptied();
        assert_eq!(st.ready_state(), ReadyState::HaveNothing);
        assert_eq!(st.network_state(), NetworkState::Empty);
        assert!(st.error().is_none());
        assert!(st.paused());
        assert!(st.duration().is_nan());
        assert_eq!(drain_names(&mut st), ["emptied"]);
    }

    #[test]
    fn duration_change_is_nan_aware() {
        let mut st = MediaElementState::new();
        st.set_duration(f64::NAN); // NaN -> NaN: no event
        assert!(st.drain_events().is_empty());
        st.set_duration(5.0);
        assert_eq!(drain_names(&mut st), ["durationchange"]);
        st.set_duration(5.0); // no change
        assert!(st.drain_events().is_empty());
        st.set_duration(f64::NAN);
        assert_eq!(drain_names(&mut st), ["durationchange"]);
    }

    #[test]
    fn set_current_time_clamps_and_fires() {
        let mut st = MediaElementState::new();
        st.set_current_time(-3.0);
        assert_eq!(st.current_time(), 0.0);
        st.set_current_time(f64::NAN);
        assert_eq!(st.current_time(), 0.0);
        st.set_current_time(12.5);
        assert_eq!(st.current_time(), 12.5);
        assert_eq!(
            drain_names(&mut st),
            ["timeupdate", "timeupdate", "timeupdate"]
        );
    }

    #[test]
    fn drain_events_empties_the_queue() {
        let mut st = MediaElementState::new();
        st.load_start();
        assert_eq!(st.drain_events().len(), 1);
        assert!(st.drain_events().is_empty());
    }

    #[test]
    fn media_error_display_and_std_error() {
        let err = MediaError::new(MediaErrorCode::Decode);
        assert_eq!(err.to_string(), "MEDIA_ERR_DECODE: MEDIA_ERR_DECODE");
        let _: &dyn std::error::Error = &err;
    }

    #[test]
    fn misc_events_fire() {
        let mut st = MediaElementState::new();
        st.progress();
        st.suspend();
        st.stalled();
        st.abort();
        st.seeking();
        st.seeked();
        st.waiting();
        st.volume_change();
        st.rate_change();
        st.resize();
        assert_eq!(
            drain_names(&mut st),
            [
                "progress", "suspend", "stalled", "abort", "seeking", "seeked", "waiting",
                "volumechange", "ratechange", "resize",
            ]
        );
    }
}
