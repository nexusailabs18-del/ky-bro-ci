//! HTTP/2 flow control (RFC 7540 §5.2).
//!
//! Connection-level and stream-level flow control windows.
//! WINDOW_UPDATE thresholds copied from Chromium net stack.

use crate::error::NetError;
use crate::h2::frames::{flags, ErrorCode, Frame, FrameHeader, FramePayload, FrameType};
use crate::h2::streams::{Stream, StreamId, StreamManager};

/// Default initial window size (65535 per RFC 7540).
pub const DEFAULT_INITIAL_WINDOW: u32 = 65535;

/// Chrome connection-level window target after the initial WINDOW_UPDATE
/// (measured capture `h2-netlog.json`: delta=15663105, window_size=15728640).
/// Chrome sends WINDOW_UPDATE(stream=0, delta=15728640 - 65535 = 15663105).
pub const CHROME_CONNECTION_WINDOW: u32 = 15_728_640;

/// Connection-level flow control.
#[derive(Debug)]
pub struct ConnectionFlowControl {
    /// Connection send window (how much we can send).
    pub send_window: i64,
    /// Connection receive window (how much we advertise).
    pub recv_window: i64,
    /// Maximum frame size we can receive.
    pub max_frame_size: u32,
    /// Whether we've sent the initial WINDOW_UPDATE to reach Chrome's window.
    pub chrome_window_update_sent: bool,
    /// Current SETTINGS_INITIAL_WINDOW_SIZE value (for computing deltas on change).
    pub initial_window_size: u32,
    /// Pending connection-level WINDOW_UPDATE increment to send.
    pub pending_window_update: Option<u32>,
}

impl ConnectionFlowControl {
    pub fn new(initial_window: u32) -> Self {
        Self {
            send_window: initial_window as i64,
            recv_window: initial_window as i64,
            max_frame_size: 16384,
            chrome_window_update_sent: false,
            initial_window_size: initial_window,
            pending_window_update: None,
        }
    }

    /// Apply SETTINGS frame to update flow control.
    /// Returns the change in initial window size (new - old) if it changed.
    pub fn apply_settings(
        &mut self,
        max_frame_size: Option<u32>,
        initial_window_size: Option<u32>,
    ) -> Result<Option<i32>, NetError> {
        if let Some(mfs) = max_frame_size {
            if mfs < 16384 || mfs > 16_777_215 {
                return Err(NetError::MalformedHttp("invalid MAX_FRAME_SIZE".into()));
            }
            self.max_frame_size = mfs;
        }
        let mut window_delta = None;
        if let Some(iws) = initial_window_size {
            if iws > 2_147_483_647 {
                return Err(NetError::MalformedHttp(
                    "initial window size too large".into(),
                ));
            }
            // Per RFC 7540 §6.5.2: change in SETTINGS_INITIAL_WINDOW_SIZE
            // adjusts all stream send windows by the difference (new - old).
            let delta = iws as i32 - self.initial_window_size as i32;
            if delta != 0 {
                window_delta = Some(delta);
                self.initial_window_size = iws;
            }
        }
        Ok(window_delta)
    }

    /// Consume send window for outgoing DATA frame.
    pub fn consume_send(&mut self, len: usize) -> Result<(), NetError> {
        if self.send_window < len as i64 {
            return Err(NetError::FlowControlError);
        }
        self.send_window -= len as i64;
        Ok(())
    }

    /// Receive WINDOW_UPDATE for connection.
    pub fn receive_window_update(&mut self, increment: u32) -> Result<(), NetError> {
        if increment == 0 {
            return Err(NetError::MalformedHttp(
                "WINDOW_UPDATE with zero increment".into(),
            ));
        }
        if increment & 0x8000_0000 != 0 {
            return Err(NetError::MalformedHttp(
                "WINDOW_UPDATE reserved bit set".into(),
            ));
        }
        self.send_window = self.send_window.saturating_add(increment as i64);
        if self.send_window > 2_147_483_647 {
            return Err(NetError::MalformedHttp(
                "connection flow control window overflow".into(),
            ));
        }
        Ok(())
    }

    /// Send WINDOW_UPDATE for connection receive window.
    /// Returns the increment to send.
    pub fn maybe_send_window_update(&mut self, bytes_received: usize) -> Option<u32> {
        self.recv_window -= bytes_received as i64;
        // Chrome sends WINDOW_UPDATE when window drops below ~1/2 or at specific thresholds.
        // We use a threshold of 1/4 of initial window (16KB default).
        const THRESHOLD_RATIO: i64 = 4;
        let initial = self.initial_window_size as i64;
        if self.recv_window <= initial / THRESHOLD_RATIO {
            let increment = (initial - self.recv_window) as u32;
            self.recv_window += increment as i64;
            self.pending_window_update = Some(increment);
            return Some(increment);
        }
        None
    }

    /// Take any pending connection-level WINDOW_UPDATE frame.
    pub fn take_pending_window_update(&mut self) -> Option<u32> {
        self.pending_window_update.take()
    }

    /// Send Chrome-style initial WINDOW_UPDATE to bring connection window to ~15MB.
    pub fn chrome_initial_window_update(&mut self) -> Option<u32> {
        if self.chrome_window_update_sent {
            return None;
        }
        self.chrome_window_update_sent = true;
        // Chrome sends: 15,728,640 - 65,535 = 15,663,105
        let increment = CHROME_CONNECTION_WINDOW - DEFAULT_INITIAL_WINDOW;
        self.recv_window += increment as i64;
        self.pending_window_update = Some(increment);
        Some(increment)
    }
}

/// Stream-level flow control integrated with StreamManager.
pub struct FlowControl {
    conn: ConnectionFlowControl,
    streams: StreamManager,
}

impl FlowControl {
    pub fn new(initial_window: u32, max_concurrent_streams: usize) -> Self {
        Self {
            conn: ConnectionFlowControl::new(initial_window),
            streams: StreamManager::new(initial_window, max_concurrent_streams),
        }
    }

    pub fn connection(&mut self) -> &mut ConnectionFlowControl {
        &mut self.conn
    }

    pub fn streams(&mut self) -> &mut StreamManager {
        &mut self.streams
    }

    /// Process incoming frame for flow control.
    /// Returns a connection-level WINDOW_UPDATE frame if one should be sent.
    pub fn receive_frame(&mut self, frame: &Frame) -> Result<Option<Frame>, NetError> {
        let stream_id = frame.header.stream_id;

        match &frame.payload {
            FramePayload::Settings { settings, ack } => {
                if *ack {
                    return Ok(None);
                }
                let mut max_frame_size = None;
                let mut initial_window_size = None;
                for s in settings {
                    match s.id {
                        crate::h2::frames::SettingId::MaxFrameSize => {
                            max_frame_size = Some(s.value)
                        }
                        crate::h2::frames::SettingId::InitialWindowSize => {
                            initial_window_size = Some(s.value)
                        }
                        _ => {}
                    }
                }
                let window_delta = self
                    .conn
                    .apply_settings(max_frame_size, initial_window_size)?;

                // Adjust all stream send windows for INITIAL_WINDOW_SIZE change (RFC 7540 §6.5.2)
                if let Some(delta) = window_delta {
                    for (_, stream) in self.streams.iter_mut() {
                        stream.adjust_send_window_for_settings_change(delta);
                    }
                }
            }
            FramePayload::WindowUpdate {
                window_size_increment,
            } => {
                if stream_id == 0 {
                    self.conn.receive_window_update(*window_size_increment)?;
                } else if let Some(stream) = self.streams.get_mut(stream_id) {
                    stream.receive_frame(frame)?;
                }
            }
            FramePayload::Data { .. } => {
                if stream_id == 0 {
                    return Err(NetError::MalformedHttp("DATA on stream 0".into()));
                }
                // Consume connection receive window
                let data_len = match &frame.payload {
                    FramePayload::Data { data, .. } => data.len(),
                    _ => 0,
                };
                self.conn.maybe_send_window_update(data_len);
                // Stream flow control handled by Stream::receive_frame
                if let Some(stream) = self.streams.get_mut(stream_id) {
                    stream.receive_frame(frame)?;
                }
            }
            _ => {
                if stream_id != 0 {
                    if let Some(stream) = self.streams.get_mut(stream_id) {
                        stream.receive_frame(frame)?;
                    }
                }
            }
        }
        // Return any pending connection-level WINDOW_UPDATE
        Ok(self
            .conn
            .take_pending_window_update()
            .map(|inc| build_window_update(0, inc)))
    }

    /// Prepare to send a frame, checking flow control.
    pub fn prepare_send(
        &mut self,
        stream_id: u32,
        frame_type: FrameType,
        end_stream: bool,
        data_len: usize,
    ) -> Result<(), NetError> {
        if stream_id == 0 {
            // Connection-level frame
            if frame_type == FrameType::Data {
                return Err(NetError::MalformedHttp("DATA on stream 0".into()));
            }
            self.conn.consume_send(data_len)?;
            return Ok(());
        }

        let stream = self
            .streams
            .get_mut(stream_id)
            .ok_or_else(|| NetError::MalformedHttp(format!("stream {} not found", stream_id)))?;
        stream.prepare_send(frame_type, end_stream, data_len)?;

        // Also consume connection send window for DATA
        if frame_type == FrameType::Data {
            self.conn.consume_send(data_len)?;
        }
        Ok(())
    }

    /// Open a new stream.
    pub fn open_stream(&mut self) -> Result<StreamId, NetError> {
        self.streams.open_stream()
    }

    /// Get stream for HPACK decoding etc.
    pub fn get_stream(&self, id: u32) -> Option<&Stream> {
        self.streams.get(id)
    }

    pub fn get_stream_mut(&mut self, id: u32) -> Option<&mut Stream> {
        self.streams.get_mut(id)
    }

    /// Take any pending connection-level WINDOW_UPDATE frame (e.g., from chrome_initial_window_update).
    pub fn take_pending_connection_window_update(&mut self) -> Option<Frame> {
        self.conn
            .take_pending_window_update()
            .map(|inc| build_window_update(0, inc))
    }
}

/// Build a WINDOW_UPDATE frame.
pub fn build_window_update(stream_id: u32, increment: u32) -> Frame {
    Frame {
        header: FrameHeader {
            length: 4,
            frame_type: FrameType::WindowUpdate,
            flags: 0,
            stream_id,
        },
        payload: FramePayload::WindowUpdate {
            window_size_increment: increment,
        },
    }
}

/// Build a GOAWAY frame.
pub fn build_goaway(last_stream_id: u32, error_code: ErrorCode, debug_data: Vec<u8>) -> Frame {
    let payload_len = 8 + debug_data.len();
    Frame {
        header: FrameHeader {
            length: payload_len as u32,
            frame_type: FrameType::GoAway,
            flags: 0,
            stream_id: 0,
        },
        payload: FramePayload::GoAway {
            last_stream_id,
            error_code,
            debug_data,
        },
    }
}

/// Build a PING frame.
pub fn build_ping(opaque_data: [u8; 8], ack: bool) -> Frame {
    Frame {
        header: FrameHeader {
            length: if ack { 0 } else { 8 },
            frame_type: FrameType::Ping,
            flags: if ack { flags::PING_ACK } else { 0 },
            stream_id: 0,
        },
        payload: FramePayload::Ping { opaque_data, ack },
    }
}

/// Build a SETTINGS frame.
pub fn build_settings(settings: Vec<crate::h2::frames::Setting>, ack: bool) -> Frame {
    let payload_len = if ack { 0 } else { settings.len() * 6 };
    Frame {
        header: FrameHeader {
            length: payload_len as u32,
            frame_type: FrameType::Settings,
            flags: if ack { flags::SETTINGS_ACK } else { 0 },
            stream_id: 0,
        },
        payload: FramePayload::Settings { settings, ack },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::h2::streams::StreamState;

    #[test]
    fn connection_flow_control_basic() {
        let mut fc = ConnectionFlowControl::new(DEFAULT_INITIAL_WINDOW);
        assert_eq!(fc.send_window, 65535);
        assert_eq!(fc.recv_window, 65535);

        fc.consume_send(1000).unwrap();
        assert_eq!(fc.send_window, 64535);

        fc.receive_window_update(10000).unwrap();
        assert_eq!(fc.send_window, 74535);
    }

    #[test]
    fn connection_flow_control_zero_increment_error() {
        let mut fc = ConnectionFlowControl::new(DEFAULT_INITIAL_WINDOW);
        assert!(fc.receive_window_update(0).is_err());
    }

    #[test]
    fn connection_flow_control_overflow() {
        let mut fc = ConnectionFlowControl::new(DEFAULT_INITIAL_WINDOW);
        fc.send_window = 2_147_483_647;
        assert!(fc.receive_window_update(1).is_err());
    }

    #[test]
    fn chrome_initial_window_update() {
        let mut fc = ConnectionFlowControl::new(DEFAULT_INITIAL_WINDOW);
        let inc = fc.chrome_initial_window_update().unwrap();
        assert_eq!(inc, CHROME_CONNECTION_WINDOW - DEFAULT_INITIAL_WINDOW);
        assert_eq!(fc.recv_window, CHROME_CONNECTION_WINDOW as i64);
        // Second call returns None
        assert!(fc.chrome_initial_window_update().is_none());
    }

    #[test]
    fn window_update_threshold() {
        let mut fc = ConnectionFlowControl::new(DEFAULT_INITIAL_WINDOW);
        // Receive 50KB - should trigger WINDOW_UPDATE
        fc.recv_window = 65535;
        let inc = fc.maybe_send_window_update(50_000);
        assert!(inc.is_some());
        assert!(inc.unwrap() > 0);
    }

    #[test]
    fn flow_control_stream_and_connection() {
        let mut fc = FlowControl::new(DEFAULT_INITIAL_WINDOW, 100);
        let stream_id = fc.open_stream().unwrap();

        // First send HEADERS to open the stream (Idle -> Open)
        fc.prepare_send(stream_id.0, FrameType::Headers, false, 0)
            .unwrap();
        assert_eq!(
            fc.streams.get(stream_id.0).unwrap().state,
            StreamState::Open
        );

        // Prepare to send DATA on stream
        fc.prepare_send(stream_id.0, FrameType::Data, false, 1000)
            .unwrap();
        assert_eq!(fc.conn.send_window, 65535 - 1000);
        assert_eq!(
            fc.streams.get(stream_id.0).unwrap().send_window,
            65535 - 1000
        );
    }

    #[test]
    fn settings_max_frame_size() {
        let mut fc = FlowControl::new(DEFAULT_INITIAL_WINDOW, 100);
        let frame = build_settings(
            vec![crate::h2::frames::Setting {
                id: crate::h2::frames::SettingId::MaxFrameSize,
                value: 32768,
            }],
            false,
        );
        fc.receive_frame(&frame).unwrap();
        assert_eq!(fc.conn.max_frame_size, 32768);
    }

    #[test]
    fn settings_invalid_max_frame_size() {
        let mut fc = FlowControl::new(DEFAULT_INITIAL_WINDOW, 100);
        let frame = build_settings(
            vec![crate::h2::frames::Setting {
                id: crate::h2::frames::SettingId::MaxFrameSize,
                value: 1000,
            }],
            false,
        );
        assert!(fc.receive_frame(&frame).is_err());

        let frame = build_settings(
            vec![crate::h2::frames::Setting {
                id: crate::h2::frames::SettingId::MaxFrameSize,
                value: 20_000_000,
            }],
            false,
        );
        assert!(fc.receive_frame(&frame).is_err());
    }

    #[test]
    fn goaway_frame() {
        let frame = build_goaway(100, ErrorCode::NoError, b"graceful".to_vec());
        assert_eq!(frame.header.frame_type, FrameType::GoAway);
        assert_eq!(frame.header.stream_id, 0);
        if let FramePayload::GoAway {
            last_stream_id,
            error_code,
            debug_data,
        } = frame.payload
        {
            assert_eq!(last_stream_id, 100);
            assert_eq!(error_code, ErrorCode::NoError);
            assert_eq!(debug_data, b"graceful");
        } else {
            panic!("wrong payload");
        }
    }

    #[test]
    fn ping_frame() {
        let frame = build_ping([1, 2, 3, 4, 5, 6, 7, 8], false);
        assert_eq!(frame.header.length, 8);
        assert_eq!(frame.header.flags, 0);
        if let FramePayload::Ping { opaque_data, ack } = frame.payload {
            assert_eq!(opaque_data, [1, 2, 3, 4, 5, 6, 7, 8]);
            assert!(!ack);
        } else {
            panic!("wrong payload");
        }

        let frame = build_ping([0; 8], true);
        assert_eq!(frame.header.length, 0);
        assert_eq!(frame.header.flags, flags::PING_ACK);
    }

    #[test]
    fn settings_ack_frame() {
        let frame = build_settings(vec![], true);
        assert_eq!(frame.header.length, 0);
        assert_eq!(frame.header.flags, flags::SETTINGS_ACK);
    }
}
