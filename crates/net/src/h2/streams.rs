//! HTTP/2 stream state machines (RFC 7540 §5).
//!
//! Stream states: idle, reserved (local/remote), open, half-closed (local/remote), closed.

use std::collections::HashMap;

use crate::error::NetError;
use crate::h2::frames::{flags, ErrorCode, Frame, FramePayload, FrameType};

/// Stream states per RFC 7540 §5.1.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamState {
    Idle,
    ReservedLocal,
    ReservedRemote,
    Open,
    HalfClosedLocal,
    HalfClosedRemote,
    Closed,
}

impl StreamState {
    /// Check if stream can send frames of given type.
    pub fn can_send(&self, frame_type: FrameType, end_stream: bool) -> bool {
        match (self, frame_type) {
            (StreamState::Idle, FrameType::Headers) => true,
            (StreamState::Idle, FrameType::Priority) => true,
            (StreamState::ReservedLocal, FrameType::Headers) => true,
            (StreamState::ReservedLocal, FrameType::Priority) => true,
            (StreamState::ReservedLocal, FrameType::RstStream) => true,
            (StreamState::ReservedRemote, FrameType::Priority) => true,
            (StreamState::ReservedRemote, FrameType::RstStream) => true,
            (StreamState::Open, FrameType::Data) => true,
            (StreamState::Open, FrameType::Headers) => true,
            (StreamState::Open, FrameType::Priority) => true,
            (StreamState::Open, FrameType::RstStream) => true,
            (StreamState::Open, FrameType::WindowUpdate) => true,
            (StreamState::HalfClosedLocal, FrameType::WindowUpdate) => true,
            (StreamState::HalfClosedLocal, FrameType::Priority) => true,
            (StreamState::HalfClosedLocal, FrameType::RstStream) => true,
            (StreamState::HalfClosedRemote, FrameType::Data) => end_stream, // only if END_STREAM
            (StreamState::HalfClosedRemote, FrameType::Headers) => true,
            (StreamState::HalfClosedRemote, FrameType::Priority) => true,
            (StreamState::HalfClosedRemote, FrameType::RstStream) => true,
            (StreamState::HalfClosedRemote, FrameType::WindowUpdate) => true,
            _ => false,
        }
    }

    /// Check if stream can receive frames of given type.
    pub fn can_receive(&self, frame_type: FrameType, end_stream: bool) -> bool {
        match (self, frame_type) {
            (StreamState::Idle, FrameType::Headers) => true,
            (StreamState::Idle, FrameType::Priority) => true,
            (StreamState::Idle, FrameType::PushPromise) => true,
            (StreamState::ReservedLocal, FrameType::RstStream) => true,
            (StreamState::ReservedLocal, FrameType::Priority) => true,
            (StreamState::ReservedRemote, FrameType::Headers) => true,
            (StreamState::ReservedRemote, FrameType::Priority) => true,
            (StreamState::ReservedRemote, FrameType::RstStream) => true,
            (StreamState::Open, FrameType::Data) => true,
            (StreamState::Open, FrameType::Headers) => true,
            (StreamState::Open, FrameType::Priority) => true,
            (StreamState::Open, FrameType::RstStream) => true,
            (StreamState::Open, FrameType::WindowUpdate) => true,
            (StreamState::Open, FrameType::PushPromise) => true,
            (StreamState::HalfClosedLocal, FrameType::Data) => end_stream,
            (StreamState::HalfClosedLocal, FrameType::Headers) => true,
            (StreamState::HalfClosedLocal, FrameType::Priority) => true,
            (StreamState::HalfClosedLocal, FrameType::RstStream) => true,
            (StreamState::HalfClosedLocal, FrameType::WindowUpdate) => true,
            (StreamState::HalfClosedRemote, FrameType::Priority) => true,
            (StreamState::HalfClosedRemote, FrameType::RstStream) => true,
            (StreamState::HalfClosedRemote, FrameType::WindowUpdate) => true,
            (StreamState::HalfClosedRemote, FrameType::PushPromise) => true,
            _ => false,
        }
    }

    /// Transition state on sending a frame.
    pub fn on_send(&self, frame_type: FrameType, end_stream: bool) -> Option<StreamState> {
        match (self, frame_type, end_stream) {
            (StreamState::Idle, FrameType::Headers, true) => Some(StreamState::HalfClosedLocal),
            (StreamState::Idle, FrameType::Headers, false) => Some(StreamState::Open),
            (StreamState::Idle, FrameType::Priority, _) => Some(StreamState::Idle), // no state change
            (StreamState::ReservedLocal, FrameType::Headers, true) => {
                Some(StreamState::HalfClosedLocal)
            }
            (StreamState::ReservedLocal, FrameType::Headers, false) => Some(StreamState::Open),
            (StreamState::ReservedLocal, FrameType::RstStream, _) => Some(StreamState::Closed),
            (StreamState::Open, FrameType::Data, true) => Some(StreamState::HalfClosedLocal),
            (StreamState::Open, FrameType::Data, false) => Some(StreamState::Open),
            (StreamState::Open, FrameType::Headers, true) => Some(StreamState::HalfClosedLocal),
            (StreamState::Open, FrameType::Headers, false) => Some(StreamState::Open),
            (StreamState::Open, FrameType::RstStream, _) => Some(StreamState::Closed),
            (StreamState::HalfClosedRemote, FrameType::Data, true) => Some(StreamState::Closed),
            (StreamState::HalfClosedRemote, FrameType::Data, false) => {
                Some(StreamState::HalfClosedRemote)
            }
            (StreamState::HalfClosedRemote, FrameType::Headers, _) => {
                Some(StreamState::HalfClosedRemote)
            }
            (StreamState::HalfClosedRemote, FrameType::RstStream, _) => Some(StreamState::Closed),
            (s, FrameType::Priority, _) => Some(*s), // priority never changes state
            (s, FrameType::WindowUpdate, _) => Some(*s),
            _ => None,
        }
    }

    /// Transition state on receiving a frame.
    pub fn on_receive(&self, frame_type: FrameType, end_stream: bool) -> Option<StreamState> {
        match (self, frame_type, end_stream) {
            (StreamState::Idle, FrameType::Headers, true) => Some(StreamState::HalfClosedRemote),
            (StreamState::Idle, FrameType::Headers, false) => Some(StreamState::Open),
            (StreamState::Idle, FrameType::PushPromise, _) => Some(StreamState::Idle), // PUSH_PROMISE doesn't change stream state; promised stream is separate
            (StreamState::Idle, FrameType::Priority, _) => Some(StreamState::Idle),
            (StreamState::ReservedLocal, FrameType::RstStream, _) => Some(StreamState::Closed),
            (StreamState::ReservedRemote, FrameType::Headers, true) => {
                Some(StreamState::HalfClosedRemote)
            }
            (StreamState::ReservedRemote, FrameType::Headers, false) => Some(StreamState::Open),
            (StreamState::ReservedRemote, FrameType::RstStream, _) => Some(StreamState::Closed),
            (StreamState::Open, FrameType::Data, true) => Some(StreamState::HalfClosedRemote),
            (StreamState::Open, FrameType::Data, false) => Some(StreamState::Open),
            (StreamState::Open, FrameType::Headers, true) => Some(StreamState::HalfClosedRemote),
            (StreamState::Open, FrameType::Headers, false) => Some(StreamState::Open),
            (StreamState::Open, FrameType::RstStream, _) => Some(StreamState::Closed),
            (StreamState::HalfClosedLocal, FrameType::Data, true) => Some(StreamState::Closed),
            (StreamState::HalfClosedLocal, FrameType::Data, false) => {
                Some(StreamState::HalfClosedLocal)
            }
            (StreamState::HalfClosedLocal, FrameType::Headers, _) => {
                Some(StreamState::HalfClosedLocal)
            }
            (StreamState::HalfClosedLocal, FrameType::RstStream, _) => Some(StreamState::Closed),
            (StreamState::HalfClosedRemote, FrameType::Priority, _) => {
                Some(StreamState::HalfClosedRemote)
            }
            (StreamState::HalfClosedRemote, FrameType::RstStream, _) => Some(StreamState::Closed),
            (StreamState::HalfClosedRemote, FrameType::WindowUpdate, _) => {
                Some(StreamState::HalfClosedRemote)
            }
            (s, FrameType::Priority, _) => Some(*s),
            (s, FrameType::WindowUpdate, _) => Some(*s),
            _ => None,
        }
    }
}

/// Stream identifier (31-bit).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct StreamId(pub u32);

impl StreamId {
    pub fn new(id: u32) -> Result<Self, NetError> {
        if id == 0 || id & 0x8000_0000 != 0 {
            return Err(NetError::MalformedHttp("invalid stream ID".into()));
        }
        Ok(Self(id))
    }

    pub fn is_client_initiated(&self) -> bool {
        self.0 & 1 == 1
    }

    pub fn is_server_initiated(&self) -> bool {
        self.0 & 1 == 0
    }
}

/// Per-stream state.
#[derive(Debug)]
pub struct Stream {
    pub id: StreamId,
    pub state: StreamState,
    pub send_window: i32,
    pub recv_window: i32,
    pub priority: Option<Priority>,
    /// Buffered header blocks for CONTINUATION frames.
    pub header_buffer: Vec<u8>,
    /// Whether we're in the middle of a header block.
    pub headers_in_progress: bool,
    /// Error code if stream was reset.
    pub error_code: Option<ErrorCode>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Priority {
    pub stream_dependency: u32,
    pub weight: u8,
    pub exclusive: bool,
}

impl Stream {
    pub fn new(id: StreamId, initial_window: u32) -> Self {
        Self {
            id,
            state: StreamState::Idle,
            send_window: initial_window as i32,
            recv_window: initial_window as i32,
            priority: None,
            header_buffer: Vec::new(),
            headers_in_progress: false,
            error_code: None,
        }
    }

    /// Process an incoming frame, updating state.
    pub fn receive_frame(&mut self, frame: &Frame) -> Result<(), NetError> {
        let end_stream = match &frame.payload {
            FramePayload::Data { .. } => frame.header.flags & flags::DATA_END_STREAM != 0,
            FramePayload::Headers { end_stream, .. } => *end_stream,
            _ => false,
        };

        // CONTINUATION frames are special: they're only valid when headers_in_progress is true,
        // regardless of stream state (per RFC 7540).
        if matches!(frame.payload, FramePayload::Continuation { .. }) {
            if !self.headers_in_progress {
                return Err(NetError::MalformedHttp(
                    "CONTINUATION without HEADERS".into(),
                ));
            }
        } else if !self.state.can_receive(frame.header.frame_type, end_stream) {
            return Err(NetError::MalformedHttp(format!(
                "stream {} in state {:?} cannot receive {:?}",
                self.id.0, self.state, frame.header.frame_type
            )));
        }

        // Handle frame-specific logic
        match &frame.payload {
            FramePayload::Headers {
                header_block,
                end_headers,
                ..
            } => {
                if *end_headers {
                    self.header_buffer.extend_from_slice(header_block);
                    self.headers_in_progress = false;
                    // Header block complete - would decode with HPACK here
                    self.header_buffer.clear();
                } else {
                    self.header_buffer.extend_from_slice(header_block);
                    self.headers_in_progress = true;
                }
            }
            FramePayload::Continuation {
                header_block,
                end_headers,
            } => {
                if !self.headers_in_progress {
                    return Err(NetError::MalformedHttp(
                        "CONTINUATION without HEADERS".into(),
                    ));
                }
                self.header_buffer.extend_from_slice(header_block);
                if *end_headers {
                    self.headers_in_progress = false;
                    self.header_buffer.clear();
                }
            }
            FramePayload::RstStream { error_code } => {
                self.error_code = Some(*error_code);
            }
            FramePayload::Priority {
                stream_dependency,
                weight,
                exclusive,
            } => {
                self.priority = Some(Priority {
                    stream_dependency: *stream_dependency,
                    weight: *weight,
                    exclusive: *exclusive,
                });
            }
            FramePayload::WindowUpdate {
                window_size_increment,
            } => {
                let new_window =
                    (self.send_window as i64).saturating_add(*window_size_increment as i64);
                if new_window > 2_147_483_647 {
                    return Err(NetError::MalformedHttp(
                        "flow control window overflow".into(),
                    ));
                }
                self.send_window = new_window as i32;
            }
            _ => {}
        }

        // Update state
        if let Some(new_state) = self.state.on_receive(frame.header.frame_type, end_stream) {
            self.state = new_state;
        }
        Ok(())
    }

    /// Prepare to send a frame, checking state and flow control.
    pub fn prepare_send(
        &mut self,
        frame_type: FrameType,
        end_stream: bool,
        data_len: usize,
    ) -> Result<(), NetError> {
        if !self.state.can_send(frame_type, end_stream) {
            return Err(NetError::MalformedHttp(format!(
                "stream {} in state {:?} cannot send {:?}",
                self.id.0, self.state, frame_type
            )));
        }
        if frame_type == FrameType::Data {
            if self.send_window < data_len as i32 {
                return Err(NetError::FlowControlError);
            }
            self.send_window -= data_len as i32;
        }
        if let Some(new_state) = self.state.on_send(frame_type, end_stream) {
            self.state = new_state;
        }
        Ok(())
    }

    pub fn is_closed(&self) -> bool {
        self.state == StreamState::Closed
    }

    pub fn is_half_closed_local(&self) -> bool {
        self.state == StreamState::HalfClosedLocal
    }

    pub fn is_half_closed_remote(&self) -> bool {
        self.state == StreamState::HalfClosedRemote
    }

    /// Adjust send window for SETTINGS_INITIAL_WINDOW_SIZE change (RFC 7540 §6.5.2).
    /// The delta is (new_initial_window_size - old_initial_window_size).
    pub fn adjust_send_window_for_settings_change(&mut self, delta: i32) {
        self.send_window = self.send_window.saturating_add(delta);
    }
}

/// Stream manager for a connection.
pub struct StreamManager {
    streams: HashMap<u32, Stream>,
    next_stream_id: u32, // client-initiated: 1, 3, 5...
    max_concurrent_streams: usize,
    initial_window_size: u32,
    /// Count of RST_STREAM sent in last 10 seconds (for reset storm protection).
    rst_count: u32,
    rst_window_start: std::time::Instant,
}

impl StreamManager {
    pub fn new(initial_window_size: u32, max_concurrent_streams: usize) -> Self {
        Self {
            streams: HashMap::new(),
            next_stream_id: 1,
            max_concurrent_streams,
            initial_window_size,
            rst_count: 0,
            rst_window_start: std::time::Instant::now(),
        }
    }

    /// Open a new client-initiated stream.
    pub fn open_stream(&mut self) -> Result<StreamId, NetError> {
        if self.streams.len() >= self.max_concurrent_streams {
            return Err(NetError::MalformedHttp(
                "max concurrent streams reached".into(),
            ));
        }
        let id = StreamId::new(self.next_stream_id)?;
        self.next_stream_id += 2;
        let stream = Stream::new(id, self.initial_window_size);
        self.streams.insert(id.0, stream);
        Ok(id)
    }

    /// Get mutable stream by ID.
    pub fn get_mut(&mut self, id: u32) -> Option<&mut Stream> {
        self.streams.get_mut(&id)
    }

    /// Get stream by ID.
    pub fn get(&self, id: u32) -> Option<&Stream> {
        self.streams.get(&id)
    }

    /// Remove and return closed stream.
    pub fn remove_closed(&mut self, id: u32) -> Option<Stream> {
        self.streams.remove(&id).filter(|s| s.is_closed())
    }

    /// Unconditionally drop a finished stream (client driver bookkeeping: keeps a
    /// long-lived multiplexed connection from accumulating idle stream state).
    pub fn forget(&mut self, id: u32) {
        self.streams.remove(&id);
    }

    /// Process incoming frame for a stream.
    pub fn receive_frame(&mut self, frame: &Frame) -> Result<(), NetError> {
        let stream_id = frame.header.stream_id;
        if stream_id == 0 {
            // Connection-level frame
            return Ok(());
        }
        let stream = self
            .streams
            .get_mut(&stream_id)
            .ok_or_else(|| NetError::MalformedHttp(format!("stream {} not found", stream_id)))?;
        stream.receive_frame(frame)
    }

    /// Check reset storm protection (100 RST/10s per RFC 7540).
    pub fn check_rst_storm(&mut self) -> Result<(), NetError> {
        let now = std::time::Instant::now();
        if now.duration_since(self.rst_window_start).as_secs() >= 10 {
            self.rst_count = 0;
            self.rst_window_start = now;
        }
        self.rst_count += 1;
        if self.rst_count > 100 {
            return Err(NetError::MalformedHttp("RST_STREAM storm detected".into()));
        }
        Ok(())
    }

    /// Iterate over all streams.
    pub fn iter(&self) -> impl Iterator<Item = (&u32, &Stream)> {
        self.streams.iter()
    }

    pub fn iter_mut(&mut self) -> impl Iterator<Item = (&u32, &mut Stream)> {
        self.streams.iter_mut()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::h2::frames::{flags, Frame, FrameHeader, FramePayload, FrameType};

    #[test]
    fn stream_state_transitions_send() {
        let mut s = Stream::new(StreamId::new(1).unwrap(), 65535);
        assert_eq!(s.state, StreamState::Idle);

        // Send HEADERS with END_STREAM
        s.prepare_send(FrameType::Headers, true, 0).unwrap();
        assert_eq!(s.state, StreamState::HalfClosedLocal);

        // Send DATA with END_STREAM on half-closed local should fail
        assert!(s.prepare_send(FrameType::Data, true, 10).is_err());
    }

    #[test]
    fn stream_state_transitions_receive() {
        let mut s = Stream::new(StreamId::new(1).unwrap(), 65535);

        // Receive HEADERS without END_STREAM
        let frame = Frame {
            header: FrameHeader {
                length: 0,
                frame_type: FrameType::Headers,
                flags: 0,
                stream_id: 1,
            },
            payload: FramePayload::Headers {
                header_block: vec![],
                end_stream: false,
                end_headers: true,
                padded: false,
                priority: None,
            },
        };
        s.receive_frame(&frame).unwrap();
        assert_eq!(s.state, StreamState::Open);

        // Receive DATA with END_STREAM
        let frame = Frame {
            header: FrameHeader {
                length: 5,
                frame_type: FrameType::Data,
                flags: flags::DATA_END_STREAM,
                stream_id: 1,
            },
            payload: FramePayload::Data {
                data: b"hello".to_vec(),
                padded: false,
                end_stream: true,
            },
        };
        s.receive_frame(&frame).unwrap();
        assert_eq!(s.state, StreamState::HalfClosedRemote);
    }

    #[test]
    fn stream_manager_open() {
        let mut mgr = StreamManager::new(65535, 100);
        let id1 = mgr.open_stream().unwrap();
        let id2 = mgr.open_stream().unwrap();
        assert_eq!(id1.0, 1);
        assert_eq!(id2.0, 3);
        assert!(id1.is_client_initiated());
    }

    #[test]
    fn stream_flow_control() {
        let mut s = Stream::new(StreamId::new(1).unwrap(), 100);
        s.state = StreamState::Open;

        // Send 50 bytes
        s.prepare_send(FrameType::Data, false, 50).unwrap();
        assert_eq!(s.send_window, 50);

        // Send 60 bytes - should fail
        assert!(s.prepare_send(FrameType::Data, false, 60).is_err());

        // Receive WINDOW_UPDATE
        let frame = Frame {
            header: FrameHeader {
                length: 4,
                frame_type: FrameType::WindowUpdate,
                flags: 0,
                stream_id: 1,
            },
            payload: FramePayload::WindowUpdate {
                window_size_increment: 100,
            },
        };
        s.receive_frame(&frame).unwrap();
        assert_eq!(s.send_window, 150);
    }

    #[test]
    fn rst_stream_closes() {
        let mut s = Stream::new(StreamId::new(1).unwrap(), 65535);
        s.state = StreamState::Open;

        let frame = Frame {
            header: FrameHeader {
                length: 4,
                frame_type: FrameType::RstStream,
                flags: 0,
                stream_id: 1,
            },
            payload: FramePayload::RstStream {
                error_code: ErrorCode::Cancel,
            },
        };
        s.receive_frame(&frame).unwrap();
        assert_eq!(s.state, StreamState::Closed);
        assert_eq!(s.error_code, Some(ErrorCode::Cancel));
    }

    #[test]
    fn push_promise_creates_reserved() {
        let mut s = Stream::new(StreamId::new(1).unwrap(), 65535);
        // First open the stream with HEADERS (client-initiated)
        let headers_frame = Frame {
            header: FrameHeader {
                length: 0,
                frame_type: FrameType::Headers,
                flags: 0,
                stream_id: 1,
            },
            payload: FramePayload::Headers {
                header_block: vec![],
                end_stream: false,
                end_headers: true,
                padded: false,
                priority: None,
            },
        };
        s.receive_frame(&headers_frame).unwrap();
        assert_eq!(s.state, StreamState::Open);

        // Server sends PUSH_PROMISE on client-initiated stream
        let frame = Frame {
            header: FrameHeader {
                length: 4,
                frame_type: FrameType::PushPromise,
                flags: 0,
                stream_id: 1,
            },
            payload: FramePayload::PushPromise {
                promised_stream_id: 2,
                header_block: vec![],
                end_headers: true,
                padded: false,
            },
        };
        s.receive_frame(&frame).unwrap();
        // The receiving stream stays Open
        assert_eq!(s.state, StreamState::Open);
    }

    #[test]
    fn continuation_frames() {
        let mut s = Stream::new(StreamId::new(1).unwrap(), 65535);

        // HEADERS without END_HEADERS
        let frame = Frame {
            header: FrameHeader {
                length: 10,
                frame_type: FrameType::Headers,
                flags: 0,
                stream_id: 1,
            },
            payload: FramePayload::Headers {
                header_block: vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10],
                end_stream: false,
                end_headers: false,
                padded: false,
                priority: None,
            },
        };
        s.receive_frame(&frame).unwrap();
        assert!(s.headers_in_progress);
        assert_eq!(s.header_buffer.len(), 10);

        // CONTINUATION with END_HEADERS
        let frame = Frame {
            header: FrameHeader {
                length: 5,
                frame_type: FrameType::Continuation,
                flags: flags::HEADERS_END_HEADERS,
                stream_id: 1,
            },
            payload: FramePayload::Continuation {
                header_block: vec![11, 12, 13, 14, 15],
                end_headers: true,
            },
        };
        s.receive_frame(&frame).unwrap();
        assert!(!s.headers_in_progress);
        assert!(s.header_buffer.is_empty());
    }

    #[test]
    fn priority_frame() {
        let mut s = Stream::new(StreamId::new(1).unwrap(), 65535);
        let frame = Frame {
            header: FrameHeader {
                length: 5,
                frame_type: FrameType::Priority,
                flags: 0,
                stream_id: 1,
            },
            payload: FramePayload::Priority {
                stream_dependency: 0,
                weight: 16,
                exclusive: false,
            },
        };
        s.receive_frame(&frame).unwrap();
        assert_eq!(
            s.priority,
            Some(Priority {
                stream_dependency: 0,
                weight: 16,
                exclusive: false
            })
        );
    }
}
