//! HTTP/3 session and stream handling (RFC 9114).
//!
//! Implements H3 frame types, control streams, request streams, and SETTINGS.

use std::collections::HashMap;

use bytes::Bytes;

use crate::error::NetError;
use crate::h3::qpack::{QpackDecoder, QpackEncoder};
use crate::h3::quic::{QuicConnection, QuicRecvStream, QuicSendStream};

/// H3 stream types (RFC 9114 §3.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum H3StreamType {
    Control = 0x00,
    Push = 0x01,
    Request = 0x02, // Client-initiated bidirectional
    Reserved = 0x03,
}

/// H3 frame types (RFC 9114 §7.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u64)]
pub enum H3FrameType {
    Data = 0x0,
    Headers = 0x1,
    CancelPush = 0x3,
    Settings = 0x4,
    PushPromise = 0x5,
    GoAway = 0x7,
    MaxPushId = 0xD,
    // Reserved for grease: 0x1a, 0x2a, etc.
}

/// H3 SETTINGS identifiers (RFC 9114 §7.2.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u64)]
pub enum SettingId {
    QpackMaxTableCapacity = 0x1,
    MaxFieldSectionSize = 0x6,
    // QPACK blocked streams = 0x7 (not sent by client)
    // Reserved for grease: 0x2a, 0x3a, etc.
}

impl SettingId {
    pub fn from_u64(v: u64) -> Option<Self> {
        match v {
            0x1 => Some(Self::QpackMaxTableCapacity),
            0x6 => Some(Self::MaxFieldSectionSize),
            _ => None,
        }
    }
}

/// A single SETTINGS parameter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Setting {
    pub id: SettingId,
    pub value: u64,
}

impl Setting {
    pub fn encode(&self, buf: &mut Vec<u8>) {
        encode_varint(self.id as u64, buf);
        encode_varint(self.value, buf);
    }

    pub fn decode(data: &[u8], pos: &mut usize) -> Result<Self, NetError> {
        let id = decode_varint(data, pos)?;
        let value = decode_varint(data, pos)?;
        Ok(Self {
            id: SettingId::from_u64(id)
                .ok_or_else(|| NetError::MalformedHttp(format!("unknown setting id {}", id)))?,
            value,
        })
    }
}

/// H3 SETTINGS frame (client sends, server acknowledges).
#[derive(Debug, Clone, Default)]
pub struct Settings {
    pub qpack_max_table_capacity: Option<u64>,
    pub max_field_section_size: Option<u64>,
}

impl Settings {
    pub fn chrome_defaults() -> Self {
        Self {
            qpack_max_table_capacity: Some(0), // Chrome disables dynamic table
            max_field_section_size: Some(16 * 1024 * 1024), // 16MB
        }
    }

    pub fn to_settings_vec(&self) -> Vec<Setting> {
        let mut settings = Vec::new();
        if let Some(v) = self.qpack_max_table_capacity {
            settings.push(Setting {
                id: SettingId::QpackMaxTableCapacity,
                value: v,
            });
        }
        if let Some(v) = self.max_field_section_size {
            settings.push(Setting {
                id: SettingId::MaxFieldSectionSize,
                value: v,
            });
        }
        settings
    }

    pub fn encode(&self, buf: &mut Vec<u8>) {
        for s in self.to_settings_vec() {
            s.encode(buf);
        }
    }

    pub fn decode(data: &[u8]) -> Result<Self, NetError> {
        let mut pos = 0;
        let mut settings = Self::default();
        while pos < data.len() {
            let s = Setting::decode(data, &mut pos)?;
            match s.id {
                SettingId::QpackMaxTableCapacity => {
                    settings.qpack_max_table_capacity = Some(s.value)
                }
                SettingId::MaxFieldSectionSize => settings.max_field_section_size = Some(s.value),
            }
        }
        Ok(settings)
    }
}

/// H3 error codes (RFC 9114 §8.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u64)]
pub enum H3ErrorCode {
    NoError = 0x100,
    GeneralProtocolError = 0x101,
    InternalError = 0x102,
    StreamCreationError = 0x103,
    ClosedCriticalStream = 0x104,
    FrameUnexpected = 0x105,
    FrameError = 0x106,
    ExcessiveLoad = 0x107,
    IdError = 0x108,
    SettingsError = 0x109,
    MissingSettings = 0x10A,
    RequestRejected = 0x10B,
    RequestCancelled = 0x10C,
    RequestIncomplete = 0x10D,
    MessageError = 0x10E,
    ConnectError = 0x10F,
    VersionFallback = 0x110,
}

impl H3ErrorCode {
    pub fn from_u64(v: u64) -> Self {
        match v {
            0x100 => Self::NoError,
            0x101 => Self::GeneralProtocolError,
            0x102 => Self::InternalError,
            0x103 => Self::StreamCreationError,
            0x104 => Self::ClosedCriticalStream,
            0x105 => Self::FrameUnexpected,
            0x106 => Self::FrameError,
            0x107 => Self::ExcessiveLoad,
            0x108 => Self::IdError,
            0x109 => Self::SettingsError,
            0x10A => Self::MissingSettings,
            0x10B => Self::RequestRejected,
            0x10C => Self::RequestCancelled,
            0x10D => Self::RequestIncomplete,
            0x10E => Self::MessageError,
            0x10F => Self::ConnectError,
            0x110 => Self::VersionFallback,
            _ => Self::GeneralProtocolError,
        }
    }
}

/// H3 error type.
#[derive(Debug, thiserror::Error)]
pub enum H3Error {
    #[error("QUIC error: {0}")]
    Quic(String),
    #[error("Malformed HTTP: {0}")]
    MalformedHttp(String),
    #[error("QPACK error: {0}")]
    Qpack(String),
    #[error("Stream error: {0}")]
    Stream(String),
    #[error("Protocol error: {0}")]
    Protocol(String),
    #[error("Connection closed: {0:?}")]
    ConnectionClosed(Option<H3ErrorCode>),
}

impl From<NetError> for H3Error {
    fn from(e: NetError) -> Self {
        match e {
            NetError::Quic(s) => H3Error::Quic(s),
            NetError::MalformedHttp(s) => H3Error::MalformedHttp(s),
            _ => H3Error::Protocol(e.to_string()),
        }
    }
}

/// H3 frame.
#[derive(Debug, Clone)]
pub enum H3Frame {
    Data { data: Bytes, fin: bool },
    Headers { header_block: Vec<u8>, fin: bool },
    CancelPush { push_id: u64 },
    Settings { settings: Vec<Setting> },
    PushPromise { push_id: u64, header_block: Vec<u8> },
    GoAway { stream_id: u64 },
    MaxPushId { push_id: u64 },
    Unknown { frame_type: u64, payload: Vec<u8> },
}

impl H3Frame {
    pub fn encode(&self, buf: &mut Vec<u8>) {
        match self {
            Self::Data { data, fin: _ } => {
                // KYVELIX-W519A: write the frame header + body directly (was
                // copying the body into an intermediate payload Vec and then
                // again into `buf`).
                encode_varint(H3FrameType::Data as u64, buf);
                encode_varint(data.len() as u64, buf);
                buf.extend_from_slice(data);
            }
            Self::Headers {
                header_block,
                fin: _,
            } => {
                encode_varint(H3FrameType::Headers as u64, buf);
                encode_varint(header_block.len() as u64, buf);
                buf.extend_from_slice(header_block);
            }
            Self::CancelPush { push_id } => {
                let mut payload = Vec::new();
                encode_varint(*push_id, &mut payload);
                encode_varint(H3FrameType::CancelPush as u64, buf);
                encode_varint(payload.len() as u64, buf);
                buf.extend_from_slice(&payload);
            }
            Self::Settings { settings } => {
                let mut payload = Vec::new();
                for s in settings {
                    s.encode(&mut payload);
                }
                encode_varint(H3FrameType::Settings as u64, buf);
                encode_varint(payload.len() as u64, buf);
                buf.extend_from_slice(&payload);
            }
            Self::PushPromise {
                push_id,
                header_block,
            } => {
                let mut payload = Vec::new();
                encode_varint(*push_id, &mut payload);
                payload.extend_from_slice(header_block);
                encode_varint(H3FrameType::PushPromise as u64, buf);
                encode_varint(payload.len() as u64, buf);
                buf.extend_from_slice(&payload);
            }
            Self::GoAway { stream_id } => {
                let mut payload = Vec::new();
                encode_varint(*stream_id, &mut payload);
                encode_varint(H3FrameType::GoAway as u64, buf);
                encode_varint(payload.len() as u64, buf);
                buf.extend_from_slice(&payload);
            }
            Self::MaxPushId { push_id } => {
                let mut payload = Vec::new();
                encode_varint(*push_id, &mut payload);
                encode_varint(H3FrameType::MaxPushId as u64, buf);
                encode_varint(payload.len() as u64, buf);
                buf.extend_from_slice(&payload);
            }
            Self::Unknown {
                frame_type,
                payload,
            } => {
                encode_varint(*frame_type, buf);
                encode_varint(payload.len() as u64, buf);
                buf.extend_from_slice(payload);
            }
        }
    }

    pub fn decode(data: &[u8]) -> Result<(Self, usize), NetError> {
        let mut pos = 0;
        let frame_type = decode_varint(data, &mut pos)?;
        let length = decode_varint(data, &mut pos)? as usize;
        if pos + length > data.len() {
            return Err(NetError::MalformedHttp("frame payload too short".into()));
        }
        let payload = &data[pos..pos + length];
        pos += length;

        let frame = match frame_type {
            0x0 => {
                // DATA frame - FIN is indicated by stream FIN flag, not frame
                Self::Data {
                    data: Bytes::copy_from_slice(payload),
                    fin: false,
                }
            }
            0x1 => Self::Headers {
                header_block: payload.to_vec(),
                fin: false,
            },
            0x3 => {
                let mut p = 0;
                let push_id = decode_varint(payload, &mut p)?;
                Self::CancelPush { push_id }
            }
            0x4 => {
                let mut settings = Vec::new();
                let mut p = 0;
                while p < payload.len() {
                    settings.push(Setting::decode(payload, &mut p)?);
                }
                Self::Settings { settings }
            }
            0x5 => {
                let mut p = 0;
                let push_id = decode_varint(payload, &mut p)?;
                let header_block = payload[p..].to_vec();
                Self::PushPromise {
                    push_id,
                    header_block,
                }
            }
            0x7 => {
                let mut p = 0;
                let stream_id = decode_varint(payload, &mut p)?;
                Self::GoAway { stream_id }
            }
            0xD => {
                let mut p = 0;
                let push_id = decode_varint(payload, &mut p)?;
                Self::MaxPushId { push_id }
            }
            _ => Self::Unknown {
                frame_type,
                payload: payload.to_vec(),
            },
        };
        Ok((frame, pos))
    }
}

/// KYVELIX-W519A: encode just a DATA frame header (type + length) so callers
/// can write the body slice directly to the stream without copying it into an
/// intermediate frame buffer.
pub fn encode_data_header(len: usize, buf: &mut Vec<u8>) {
    encode_varint(H3FrameType::Data as u64, buf);
    encode_varint(len as u64, buf);
}

/// Variable-length integer encoding (RFC 9000).
pub fn encode_varint(value: u64, buf: &mut Vec<u8>) {
    if value < 64 {
        buf.push(value as u8);
    } else if value < 16384 {
        buf.push(((value >> 8) | 0x40) as u8);
        buf.push(value as u8);
    } else if value < 1073741824 {
        buf.push(((value >> 24) | 0x80) as u8);
        buf.push((value >> 16) as u8);
        buf.push((value >> 8) as u8);
        buf.push(value as u8);
    } else {
        buf.push(((value >> 56) | 0xC0) as u8);
        buf.push((value >> 48) as u8);
        buf.push((value >> 40) as u8);
        buf.push((value >> 32) as u8);
        buf.push((value >> 24) as u8);
        buf.push((value >> 16) as u8);
        buf.push((value >> 8) as u8);
        buf.push(value as u8);
    }
}

pub fn decode_varint(data: &[u8], pos: &mut usize) -> Result<u64, NetError> {
    if *pos >= data.len() {
        return Err(NetError::MalformedHttp("varint: unexpected EOF".into()));
    }
    let first = data[*pos];
    *pos += 1;
    let prefix = first >> 6;
    let len = 1usize << prefix;
    if *pos + len - 1 > data.len() {
        return Err(NetError::MalformedHttp("varint: incomplete".into()));
    }
    let mut value = (first & 0x3F) as u64;
    for _ in 1..len {
        value = (value << 8) | (data[*pos] as u64);
        *pos += 1;
    }
    Ok(value)
}

/// H3 request (client side).
#[derive(Debug)]
pub struct H3Request {
    pub method: String,
    pub url: url::Url,
    pub headers: Vec<(String, String)>,
    /// KYVELIX-W519A: shared immutable body (`Bytes`), so the pool worker and
    /// frame encoder clone a refcount instead of the whole payload.
    pub body: Bytes,
    pub stream_id: u64,
}

impl H3Request {
    pub fn new(method: String, url: url::Url) -> Self {
        Self {
            method,
            url,
            headers: Vec::new(),
            body: Bytes::new(),
            stream_id: 0,
        }
    }

    pub fn get(url: url::Url) -> Self {
        Self::new("GET".into(), url)
    }

    pub fn post(url: url::Url, body: Vec<u8>) -> Self {
        let mut req = Self::new("POST".into(), url);
        req.body = Bytes::from(body);
        req
    }

    /// Build QPACK header block for this request.
    pub fn build_header_block(&self, encoder: &mut QpackEncoder) -> Result<Vec<u8>, NetError> {
        let mut headers = Vec::new();
        // Pseudo-headers first
        headers.push((":method".into(), self.method.clone()));
        headers.push((":scheme".into(), self.url.scheme().into()));
        let authority = self.url.host_str().unwrap_or("");
        let port = self
            .url
            .port()
            .map(|p| format!(":{}", p))
            .unwrap_or_default();
        headers.push((":authority".into(), format!("{}{}", authority, port)));
        headers.push((":path".into(), self.url.path().to_string()));
        // Regular headers
        headers.extend(self.headers.clone());
        encoder.encode_header_block(&headers)
    }
}

/// H3 response (client side).
#[derive(Debug)]
pub struct H3Response {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    pub trailers: Option<Vec<(String, String)>>,
}

/// H3 session managing control streams and request streams.
pub struct H3Session {
    conn: Box<dyn QuicConnection>,
    qpack_encoder: QpackEncoder,
    qpack_decoder: QpackDecoder,
    control_send: Option<Box<dyn QuicSendStream>>,
    control_recv: Option<Box<dyn QuicRecvStream>>,
    _push_recv: Option<Box<dyn QuicRecvStream>>,
    next_request_stream_id: u64,
    pending_requests: HashMap<u64, tokio::sync::oneshot::Sender<Result<H3Response, H3Error>>>,
    settings_acked: bool,
    peer_settings: Option<Settings>,
}

impl H3Session {
    pub async fn new(conn: Box<dyn QuicConnection>) -> Result<Self, H3Error> {
        let mut session = Self {
            conn,
            qpack_encoder: QpackEncoder::new(0), // Chrome disables dynamic table
            qpack_decoder: QpackDecoder::new(0),
            control_send: None,
            control_recv: None,
            _push_recv: None,
            next_request_stream_id: 0,
            pending_requests: HashMap::new(),
            settings_acked: false,
            peer_settings: None,
        };
        session.open_control_streams().await?;
        session.send_settings().await?;
        Ok(session)
    }

    async fn open_control_streams(&mut self) -> Result<(), H3Error> {
        // Open control stream (client-initiated, unidirectional)
        let control_send = self.conn.open_uni().await?;
        self.control_send = Some(control_send);

        // Accept server's control stream
        let control_recv = self.conn.accept_uni().await?;
        self.control_recv = Some(control_recv);

        // Accept server's push stream (if any)
        // For now, we don't handle push promises
        Ok(())
    }

    async fn send_settings(&mut self) -> Result<(), H3Error> {
        let settings = Settings::chrome_defaults();
        let mut frame_buf = Vec::new();
        let frame = H3Frame::Settings {
            settings: settings.to_settings_vec(),
        };
        frame.encode(&mut frame_buf);

        if let Some(send) = &mut self.control_send {
            send.write_all(&frame_buf).await?;
            send.finish().await?;
        }
        Ok(())
    }

    /// Send a request and return the response.
    pub async fn send_request(&mut self, mut request: H3Request) -> Result<H3Response, H3Error> {
        let stream_id = self.next_request_stream_id;
        self.next_request_stream_id += 4; // Client-initiated bidirectional streams: 0, 4, 8, ...
        request.stream_id = stream_id;

        let (tx, rx) = tokio::sync::oneshot::channel();
        self.pending_requests.insert(stream_id, tx);

        // Open bidirectional request stream
        let (mut send, _recv) = self.conn.open_bidi().await?;

        // Build and send HEADERS frame
        let header_block = request.build_header_block(&mut self.qpack_encoder)?;
        let mut frame_buf = Vec::new();
        let has_body = !request.body.is_empty();
        let frame = H3Frame::Headers {
            header_block,
            fin: !has_body,
        };
        frame.encode(&mut frame_buf);
        send.write_all(&frame_buf).await?;

        // Send body if present (KYVELIX-W519A: header + body slice directly,
        // no intermediate frame copy).
        if has_body {
            let mut hdr = Vec::with_capacity(16);
            encode_data_header(request.body.len(), &mut hdr);
            send.write_all(&hdr).await?;
            send.write_all(&request.body).await?;
        }
        send.finish().await?;

        // Read response
        let response = rx
            .await
            .map_err(|_| H3Error::Stream("response channel closed".into()))??;
        Ok(response)
    }

    /// Process incoming frames on control stream.
    pub async fn process_control_stream(&mut self) -> Result<(), H3Error> {
        if let Some(recv) = &mut self.control_recv {
            let mut buf = Vec::new();
            recv.read_to_end(&mut buf).await?;
            let mut pos = 0;
            while pos < buf.len() {
                let (frame, consumed) = H3Frame::decode(&buf[pos..])?;
                pos += consumed;
                self.handle_control_frame(frame).await?;
            }
        }
        Ok(())
    }

    async fn handle_control_frame(&mut self, frame: H3Frame) -> Result<(), H3Error> {
        match frame {
            H3Frame::Settings { settings } => {
                let mut buf = Vec::new();
                for s in &settings {
                    s.encode(&mut buf);
                }
                let peer_settings = Settings::decode(&buf)?;
                self.peer_settings = Some(peer_settings);
                // Send SETTINGS ACK (empty SETTINGS frame)
                let mut ack_buf = Vec::new();
                H3Frame::Settings {
                    settings: Vec::new(),
                }
                .encode(&mut ack_buf);
                if let Some(send) = &mut self.control_send {
                    send.write_all(&ack_buf).await?;
                }
                self.settings_acked = true;
            }
            H3Frame::GoAway { stream_id } => {
                // Server is closing; cancel pending requests with stream_id >= this
                let to_cancel: Vec<u64> = self
                    .pending_requests
                    .keys()
                    .filter(|&&id| id >= stream_id)
                    .copied()
                    .collect();
                for id in to_cancel {
                    if let Some(tx) = self.pending_requests.remove(&id) {
                        let _ = tx.send(Err(H3Error::ConnectionClosed(Some(H3ErrorCode::NoError))));
                    }
                }
            }
            _ => {
                // Ignore unknown frames
            }
        }
        Ok(())
    }

    /// Process incoming frames on a request stream.
    pub async fn process_request_stream(
        &mut self,
        stream_id: u64,
        mut recv: Box<dyn QuicRecvStream>,
    ) -> Result<(), H3Error> {
        let mut buf = Vec::new();
        recv.read_to_end(&mut buf).await?;
        let mut pos = 0;
        let mut status = None;
        let mut headers = Vec::new();
        let mut body = Vec::new();
        let trailers = None;

        while pos < buf.len() {
            let (frame, consumed) = H3Frame::decode(&buf[pos..])?;
            pos += consumed;

            match frame {
                H3Frame::Headers { header_block, fin } => {
                    let (decoded_headers, _) = self
                        .qpack_decoder
                        .decode_header_block(&header_block, stream_id)?;
                    for (name, value) in decoded_headers {
                        if name == ":status" {
                            status = value.parse().ok();
                        } else {
                            headers.push((name, value));
                        }
                    }
                    if fin {
                        break;
                    }
                }
                H3Frame::Data { data, fin } => {
                    body.extend_from_slice(&data);
                    if fin {
                        break;
                    }
                }
                _ => {}
            }
        }

        let response = H3Response {
            status: status.unwrap_or(0),
            headers,
            body,
            trailers,
        };

        if let Some(tx) = self.pending_requests.remove(&stream_id) {
            let _ = tx.send(Ok(response));
        }
        Ok(())
    }

    pub async fn run(&mut self) -> Result<(), H3Error> {
        // Process control stream in background
        let control_recv = self.control_recv.take();
        let control_task = tokio::spawn(async move {
            if let Some(mut recv) = control_recv {
                let mut buf = Vec::new();
                let _ = recv.read_to_end(&mut buf).await;
            }
        });

        // In a real implementation, this would run an event loop
        // For now, we just provide the send_request API
        control_task.await.ok();
        Ok(())
    }

    pub fn close(&mut self, error_code: H3ErrorCode, reason: &[u8]) {
        self.conn.close(error_code as u64, reason);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn varint_encoding() {
        let mut buf = Vec::new();
        encode_varint(0, &mut buf);
        assert_eq!(buf, vec![0]);

        buf.clear();
        encode_varint(63, &mut buf);
        assert_eq!(buf, vec![63]);

        buf.clear();
        encode_varint(64, &mut buf);
        assert_eq!(buf, vec![0x40, 0x40]);

        buf.clear();
        encode_varint(16383, &mut buf);
        assert_eq!(buf, vec![0x7F, 0xFF]);

        buf.clear();
        encode_varint(16384, &mut buf);
        assert_eq!(buf, vec![0x80, 0x00, 0x40, 0x00]);
    }

    #[test]
    fn varint_decoding() {
        let data = vec![0];
        let mut pos = 0;
        assert_eq!(decode_varint(&data, &mut pos).unwrap(), 0);

        let data = vec![0x40, 0x40];
        let mut pos = 0;
        assert_eq!(decode_varint(&data, &mut pos).unwrap(), 64);

        let data = vec![0x80, 0x00, 0x40, 0x00];
        let mut pos = 0;
        assert_eq!(decode_varint(&data, &mut pos).unwrap(), 16384);
    }

    #[test]
    fn settings_encode_decode() {
        let settings = Settings::chrome_defaults();
        let mut buf = Vec::new();
        settings.encode(&mut buf);
        let decoded = Settings::decode(&buf).unwrap();
        assert_eq!(
            settings.qpack_max_table_capacity,
            decoded.qpack_max_table_capacity
        );
        assert_eq!(
            settings.max_field_section_size,
            decoded.max_field_section_size
        );
    }

    #[test]
    fn frame_encode_decode() {
        let frame = H3Frame::Settings {
            settings: vec![
                Setting {
                    id: SettingId::QpackMaxTableCapacity,
                    value: 0,
                },
                Setting {
                    id: SettingId::MaxFieldSectionSize,
                    value: 16384,
                },
            ],
        };
        let mut buf = Vec::new();
        frame.encode(&mut buf);
        let (decoded, consumed) = H3Frame::decode(&buf).unwrap();
        assert_eq!(consumed, buf.len());
        match decoded {
            H3Frame::Settings { settings } => {
                assert_eq!(settings.len(), 2);
            }
            _ => panic!("wrong frame type"),
        }
    }

    #[test]
    fn w519a_data_frame_roundtrip_shared_bytes() {
        let data = Bytes::from_static(b"hello-body");
        let frame = H3Frame::Data {
            data: data.clone(),
            fin: true,
        };
        let mut buf = Vec::new();
        frame.encode(&mut buf);
        let (decoded, used) = H3Frame::decode(&buf).unwrap();
        assert_eq!(used, buf.len());
        match decoded {
            H3Frame::Data { data: d, .. } => assert_eq!(&d[..], b"hello-body"),
            _ => panic!("wrong frame type"),
        }
    }

    #[test]
    fn h3_request_build() {
        let url = url::Url::parse("https://example.com/path?query=1").unwrap();
        let request = H3Request::get(url);
        assert_eq!(request.method, "GET");
        assert_eq!(request.url.host_str(), Some("example.com"));
    }
}
