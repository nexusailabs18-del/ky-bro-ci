//! HTTP/2 client implementation (M5).
//!
//! Modules:
//! - frames: frame codec (all 10 types)
//! - hpack: HPACK encoder/decoder
//! - streams: stream state machines
//! - flow: connection/stream flow control
//! - fingerprint: Chrome-parity SETTINGS/priority/WINDOW_UPDATE
//! - client: connection driver (preface/SETTINGS/HEADERS/response assembly)

pub mod client;
pub mod fingerprint;
pub mod flow;
pub mod frames;
pub mod hpack;
pub mod streams;

pub use client::{BatchStreamTiming, H2Conn};
pub use fingerprint::{
    build_client_preface, chrome_h2_weight_byte, random_grease_setting_id,
    validate_server_settings, H2Profile, PriorityParam, PriorityUpdate, RequestPriority,
    WindowUpdatePattern,
};
pub use flow::{
    build_goaway, build_ping, build_settings, build_window_update, ConnectionFlowControl,
    FlowControl,
};
pub use frames::{
    flags, ErrorCode, Frame, FrameHeader, FramePayload, FrameType, Setting, SettingId,
    CHROME_SETTINGS, CONNECTION_PREFACE, DEFAULT_SETTINGS,
};
pub use hpack::{Decoder, DynamicTable, Encoder};
pub use streams::{Priority, Stream, StreamId, StreamManager, StreamState};
