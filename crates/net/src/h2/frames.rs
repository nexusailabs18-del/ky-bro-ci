//! HTTP/2 frame codec (RFC 7540).
//!
//! All 10 frame types: DATA, HEADERS, PRIORITY, RST_STREAM, SETTINGS,
//! PUSH_PROMISE, PING, GOAWAY, WINDOW_UPDATE, CONTINUATION.

use std::io::{Read, Write};

use crate::error::NetError;

/// HTTP/2 frame type codes.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameType {
    Data = 0x0,
    Headers = 0x1,
    Priority = 0x2,
    RstStream = 0x3,
    Settings = 0x4,
    PushPromise = 0x5,
    Ping = 0x6,
    GoAway = 0x7,
    WindowUpdate = 0x8,
    Continuation = 0x9,
}

impl FrameType {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0x0 => Some(Self::Data),
            0x1 => Some(Self::Headers),
            0x2 => Some(Self::Priority),
            0x3 => Some(Self::RstStream),
            0x4 => Some(Self::Settings),
            0x5 => Some(Self::PushPromise),
            0x6 => Some(Self::Ping),
            0x7 => Some(Self::GoAway),
            0x8 => Some(Self::WindowUpdate),
            0x9 => Some(Self::Continuation),
            _ => None,
        }
    }
}

/// Frame flags (per frame type).
pub mod flags {
    // DATA flags
    pub const DATA_END_STREAM: u8 = 0x1;
    pub const DATA_PADDED: u8 = 0x8;

    // HEADERS flags
    pub const HEADERS_END_STREAM: u8 = 0x1;
    pub const HEADERS_END_HEADERS: u8 = 0x4;
    pub const HEADERS_PADDED: u8 = 0x8;
    pub const HEADERS_PRIORITY: u8 = 0x20;

    // SETTINGS flags
    pub const SETTINGS_ACK: u8 = 0x1;

    // PING flags
    pub const PING_ACK: u8 = 0x1;

    // PUSH_PROMISE flags
    pub const PUSH_PROMISE_END_HEADERS: u8 = 0x4;
    pub const PUSH_PROMISE_PADDED: u8 = 0x8;
}

/// HTTP/2 frame header (9 bytes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameHeader {
    pub length: u32, // 24-bit
    pub frame_type: FrameType,
    pub flags: u8,
    pub stream_id: u32, // 31-bit (bit 31 reserved)
}

impl FrameHeader {
    pub const SIZE: usize = 9;

    pub fn encode(&self, buf: &mut [u8]) {
        // Length (24-bit big-endian)
        buf[0] = (self.length >> 16) as u8;
        buf[1] = (self.length >> 8) as u8;
        buf[2] = self.length as u8;
        // Type
        buf[3] = self.frame_type as u8;
        // Flags
        buf[4] = self.flags;
        // Stream ID (31-bit, big-endian)
        buf[5] = (self.stream_id >> 24) as u8;
        buf[6] = (self.stream_id >> 16) as u8;
        buf[7] = (self.stream_id >> 8) as u8;
        buf[8] = self.stream_id as u8;
    }

    pub fn decode(buf: &[u8]) -> Result<Self, NetError> {
        if buf.len() < Self::SIZE {
            return Err(NetError::MalformedHttp("frame header too short".into()));
        }
        let length = ((buf[0] as u32) << 16) | ((buf[1] as u32) << 8) | (buf[2] as u32);
        let frame_type = FrameType::from_u8(buf[3])
            .ok_or_else(|| NetError::MalformedHttp(format!("unknown frame type {}", buf[3])))?;
        let flags = buf[4];
        let stream_id = ((buf[5] as u32) << 24)
            | ((buf[6] as u32) << 16)
            | ((buf[7] as u32) << 8)
            | (buf[8] as u32);
        if stream_id & 0x8000_0000 != 0 {
            return Err(NetError::MalformedHttp(
                "stream ID has reserved bit set".into(),
            ));
        }
        Ok(Self {
            length,
            frame_type,
            flags,
            stream_id,
        })
    }
}

/// HTTP/2 SETTINGS parameter identifiers.
///
/// `Unknown(u16)` carries any id outside the RFC 7540 set — Chrome 131 emits a
/// per-connection GREASE-style setting drawn from the `0x?A?A` family
/// (`0x0a0a + 0x1000*rand + 0x0010*rand`) that must round-trip on the wire
/// (readme §6.2 H2 fingerprint). Use [`SettingId::to_u16`] for the wire id (the
/// data variant makes `as u16` illegal).
#[repr(u16)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingId {
    HeaderTableSize = 0x1,
    EnablePush = 0x2,
    MaxConcurrentStreams = 0x3,
    InitialWindowSize = 0x4,
    MaxFrameSize = 0x5,
    MaxHeaderListSize = 0x6,
    EnableConnectProtocol = 0x8,
    /// Unknown / GREASE-style setting id (Chrome draws one per connection from
    /// the `0x?A?A` family; see [`crate::h2::fingerprint::random_grease_setting_id`]).
    Unknown(u16),
}

impl SettingId {
    pub fn from_u16(v: u16) -> Option<Self> {
        match v {
            0x1 => Some(Self::HeaderTableSize),
            0x2 => Some(Self::EnablePush),
            0x3 => Some(Self::MaxConcurrentStreams),
            0x4 => Some(Self::InitialWindowSize),
            0x5 => Some(Self::MaxFrameSize),
            0x6 => Some(Self::MaxHeaderListSize),
            0x8 => Some(Self::EnableConnectProtocol),
            _ => None,
        }
    }

    /// Wire identifier (16-bit). `Unknown(v)` maps to its carried id.
    pub fn to_u16(self) -> u16 {
        match self {
            Self::HeaderTableSize => 0x1,
            Self::EnablePush => 0x2,
            Self::MaxConcurrentStreams => 0x3,
            Self::InitialWindowSize => 0x4,
            Self::MaxFrameSize => 0x5,
            Self::MaxHeaderListSize => 0x6,
            Self::EnableConnectProtocol => 0x8,
            Self::Unknown(v) => v,
        }
    }
}

/// A single SETTINGS parameter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Setting {
    pub id: SettingId,
    pub value: u32,
}

impl Setting {
    pub fn encode(&self, buf: &mut [u8]) {
        let id = self.id.to_u16();
        buf[0] = (id >> 8) as u8;
        buf[1] = id as u8;
        buf[2] = (self.value >> 24) as u8;
        buf[3] = (self.value >> 16) as u8;
        buf[4] = (self.value >> 8) as u8;
        buf[5] = self.value as u8;
    }

    pub fn decode(buf: &[u8]) -> Result<Self, NetError> {
        if buf.len() < 6 {
            return Err(NetError::MalformedHttp("setting too short".into()));
        }
        let id_val = ((buf[0] as u16) << 8) | (buf[1] as u16);
        // Unknown ids (incl. Chrome's GREASE 0x?A?A family) decode into `Unknown`, not an error.
        let id = SettingId::from_u16(id_val).unwrap_or(SettingId::Unknown(id_val));
        let value = ((buf[2] as u32) << 24)
            | ((buf[3] as u32) << 16)
            | ((buf[4] as u32) << 8)
            | (buf[5] as u32);
        Ok(Self { id, value })
    }
}

/// HTTP/2 error codes (RFC 7540 §7).
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorCode {
    NoError = 0x0,
    ProtocolError = 0x1,
    InternalError = 0x2,
    FlowControlError = 0x3,
    SettingsTimeout = 0x4,
    StreamClosed = 0x5,
    FrameSizeError = 0x6,
    RefusedStream = 0x7,
    Cancel = 0x8,
    CompressionError = 0x9,
    ConnectError = 0xA,
    EnhanceYourCalm = 0xB,
    InadequateSecurity = 0xC,
    Http11Required = 0xD,
}

impl ErrorCode {
    pub fn from_u32(v: u32) -> Self {
        match v {
            0x0 => Self::NoError,
            0x1 => Self::ProtocolError,
            0x2 => Self::InternalError,
            0x3 => Self::FlowControlError,
            0x4 => Self::SettingsTimeout,
            0x5 => Self::StreamClosed,
            0x6 => Self::FrameSizeError,
            0x7 => Self::RefusedStream,
            0x8 => Self::Cancel,
            0x9 => Self::CompressionError,
            0xA => Self::ConnectError,
            0xB => Self::EnhanceYourCalm,
            0xC => Self::InadequateSecurity,
            0xD => Self::Http11Required,
            _ => Self::ProtocolError,
        }
    }
}

/// Complete frame payloads.
#[derive(Debug, Clone)]
pub enum FramePayload {
    Data {
        data: Vec<u8>,
        padded: bool,
        end_stream: bool,
    },
    Headers {
        header_block: Vec<u8>,
        end_stream: bool,
        end_headers: bool,
        padded: bool,
        priority: Option<Priority>,
    },
    Priority {
        stream_dependency: u32,
        weight: u8,
        exclusive: bool,
    },
    RstStream {
        error_code: ErrorCode,
    },
    Settings {
        settings: Vec<Setting>,
        ack: bool,
    },
    PushPromise {
        promised_stream_id: u32,
        header_block: Vec<u8>,
        end_headers: bool,
        padded: bool,
    },
    Ping {
        opaque_data: [u8; 8],
        ack: bool,
    },
    GoAway {
        last_stream_id: u32,
        error_code: ErrorCode,
        debug_data: Vec<u8>,
    },
    WindowUpdate {
        window_size_increment: u32,
    },
    Continuation {
        header_block: Vec<u8>,
        end_headers: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Priority {
    pub stream_dependency: u32,
    pub weight: u8,
    pub exclusive: bool,
}

impl FramePayload {
    /// Encode payload into buffer. Returns bytes written.
    pub fn encode(&self, buf: &mut Vec<u8>) -> usize {
        let start = buf.len();
        match self {
            Self::Data {
                data,
                padded,
                end_stream: _,
            } => {
                if *padded {
                    buf.push(0); // pad length = 0
                }
                buf.extend_from_slice(data);
            }
            Self::Headers {
                header_block,
                end_stream: _,
                end_headers: _,
                padded,
                priority,
            } => {
                if *padded {
                    buf.push(0); // pad length = 0
                }
                if let Some(p) = priority {
                    // Exclusive is the high bit of the 31-bit stream dependency.
                    let dep = if p.exclusive {
                        p.stream_dependency | 0x8000_0000
                    } else {
                        p.stream_dependency
                    };
                    buf.push((dep >> 24) as u8);
                    buf.push((dep >> 16) as u8);
                    buf.push((dep >> 8) as u8);
                    buf.push(dep as u8);
                    buf.push(p.weight);
                }
                buf.extend_from_slice(header_block);
            }
            Self::Priority {
                stream_dependency,
                weight,
                exclusive,
            } => {
                let dep = if *exclusive {
                    *stream_dependency | 0x8000_0000
                } else {
                    *stream_dependency
                };
                buf.push((dep >> 24) as u8);
                buf.push((dep >> 16) as u8);
                buf.push((dep >> 8) as u8);
                buf.push(dep as u8);
                buf.push(*weight);
            }
            Self::RstStream { error_code } => {
                let code = *error_code as u32;
                buf.push((code >> 24) as u8);
                buf.push((code >> 16) as u8);
                buf.push((code >> 8) as u8);
                buf.push(code as u8);
            }
            Self::Settings { settings, ack } => {
                if *ack {
                    // ACK frame has no payload
                } else {
                    for s in settings {
                        let mut sbuf = [0u8; 6];
                        s.encode(&mut sbuf);
                        buf.extend_from_slice(&sbuf);
                    }
                }
            }
            Self::PushPromise {
                promised_stream_id,
                header_block,
                end_headers: _,
                padded,
            } => {
                if *padded {
                    buf.push(0);
                }
                buf.push(((*promised_stream_id) >> 24) as u8);
                buf.push(((*promised_stream_id) >> 16) as u8);
                buf.push(((*promised_stream_id) >> 8) as u8);
                buf.push(*promised_stream_id as u8);
                buf.extend_from_slice(header_block);
            }
            Self::Ping { opaque_data, ack } => {
                if !*ack {
                    buf.extend_from_slice(opaque_data);
                }
            }
            Self::GoAway {
                last_stream_id,
                error_code,
                debug_data,
            } => {
                buf.push(((*last_stream_id) >> 24) as u8);
                buf.push(((*last_stream_id) >> 16) as u8);
                buf.push(((*last_stream_id) >> 8) as u8);
                buf.push(*last_stream_id as u8);
                let code = *error_code as u32;
                buf.push((code >> 24) as u8);
                buf.push((code >> 16) as u8);
                buf.push((code >> 8) as u8);
                buf.push(code as u8);
                buf.extend_from_slice(debug_data);
            }
            Self::WindowUpdate {
                window_size_increment,
            } => {
                let inc = *window_size_increment;
                if inc & 0x8000_0000 != 0 {
                    // Reserved bit must be zero
                }
                buf.push((inc >> 24) as u8);
                buf.push((inc >> 16) as u8);
                buf.push((inc >> 8) as u8);
                buf.push(inc as u8);
            }
            Self::Continuation {
                header_block,
                end_headers: _,
            } => {
                buf.extend_from_slice(header_block);
            }
        }
        buf.len() - start
    }

    /// Returns the frame flags for this payload.
    pub fn flags(&self) -> u8 {
        use crate::h2::frames::flags::*;
        match self {
            Self::Data {
                padded, end_stream, ..
            } => {
                let mut f = 0;
                if *padded {
                    f |= DATA_PADDED;
                }
                if *end_stream {
                    f |= DATA_END_STREAM;
                }
                f
            }
            Self::Headers {
                end_stream,
                end_headers,
                padded,
                priority,
                ..
            } => {
                let mut f = 0;
                if *end_stream {
                    f |= HEADERS_END_STREAM;
                }
                if *end_headers {
                    f |= HEADERS_END_HEADERS;
                }
                if *padded {
                    f |= HEADERS_PADDED;
                }
                if priority.is_some() {
                    f |= HEADERS_PRIORITY;
                }
                f
            }
            Self::Priority { .. } => 0,
            Self::RstStream { .. } => 0,
            Self::Settings { ack, .. } => {
                if *ack {
                    SETTINGS_ACK
                } else {
                    0
                }
            }
            Self::PushPromise {
                end_headers,
                padded,
                ..
            } => {
                let mut f = 0;
                if *end_headers {
                    f |= PUSH_PROMISE_END_HEADERS;
                }
                if *padded {
                    f |= PUSH_PROMISE_PADDED;
                }
                f
            }
            Self::Ping { ack, .. } => {
                if *ack {
                    PING_ACK
                } else {
                    0
                }
            }
            Self::GoAway { .. } => 0,
            Self::WindowUpdate { .. } => 0,
            Self::Continuation { end_headers, .. } => {
                if *end_headers {
                    HEADERS_END_HEADERS
                } else {
                    0
                }
            }
        }
    }

    /// Decode payload from buffer given frame header.
    pub fn decode(header: &FrameHeader, buf: &[u8]) -> Result<Self, NetError> {
        if buf.len() < header.length as usize {
            return Err(NetError::MalformedHttp("frame payload too short".into()));
        }
        let payload_buf = &buf[..header.length as usize];
        Ok(match header.frame_type {
            FrameType::Data => {
                let padded = header.flags & flags::DATA_PADDED != 0;
                let end_stream = header.flags & flags::DATA_END_STREAM != 0;
                let data = if padded {
                    if payload_buf.is_empty() {
                        return Err(NetError::MalformedHttp(
                            "padded DATA missing pad length".into(),
                        ));
                    }
                    let pad_len = payload_buf[0] as usize;
                    if pad_len > payload_buf.len() - 1 {
                        return Err(NetError::MalformedHttp("pad length exceeds payload".into()));
                    }
                    &payload_buf[1..payload_buf.len() - pad_len]
                } else {
                    payload_buf
                };
                Self::Data {
                    data: data.to_vec(),
                    padded,
                    end_stream,
                }
            }
            FrameType::Headers => {
                let end_stream = header.flags & flags::HEADERS_END_STREAM != 0;
                let end_headers = header.flags & flags::HEADERS_END_HEADERS != 0;
                let padded = header.flags & flags::HEADERS_PADDED != 0;
                let has_priority = header.flags & flags::HEADERS_PRIORITY != 0;

                let mut pos = 0;
                let priority = if has_priority {
                    if payload_buf.len() < 5 {
                        return Err(NetError::MalformedHttp(
                            "HEADERS with priority too short".into(),
                        ));
                    }
                    let dep = ((payload_buf[0] as u32) << 24)
                        | ((payload_buf[1] as u32) << 16)
                        | ((payload_buf[2] as u32) << 8)
                        | (payload_buf[3] as u32);
                    let exclusive = dep & 0x8000_0000 != 0;
                    let stream_dependency = dep & 0x7FFF_FFFF;
                    let weight = payload_buf[4];
                    pos = 5;
                    Some(Priority {
                        stream_dependency,
                        weight,
                        exclusive,
                    })
                } else {
                    None
                };

                let header_block = if padded {
                    if pos >= payload_buf.len() {
                        return Err(NetError::MalformedHttp(
                            "padded HEADERS missing pad length".into(),
                        ));
                    }
                    let pad_len = payload_buf[pos] as usize;
                    pos += 1;
                    if pos + pad_len > payload_buf.len() {
                        return Err(NetError::MalformedHttp("pad length exceeds payload".into()));
                    }
                    &payload_buf[pos..payload_buf.len() - pad_len]
                } else {
                    &payload_buf[pos..]
                };
                Self::Headers {
                    header_block: header_block.to_vec(),
                    end_stream,
                    end_headers,
                    padded,
                    priority,
                }
            }
            FrameType::Priority => {
                if payload_buf.len() != 5 {
                    return Err(NetError::MalformedHttp(
                        "PRIORITY payload must be 5 bytes".into(),
                    ));
                }
                let dep = ((payload_buf[0] as u32) << 24)
                    | ((payload_buf[1] as u32) << 16)
                    | ((payload_buf[2] as u32) << 8)
                    | (payload_buf[3] as u32);
                let exclusive = dep & 0x8000_0000 != 0;
                let stream_dependency = dep & 0x7FFF_FFFF;
                let weight = payload_buf[4];
                Self::Priority {
                    stream_dependency,
                    weight,
                    exclusive,
                }
            }
            FrameType::RstStream => {
                if payload_buf.len() != 4 {
                    return Err(NetError::MalformedHttp(
                        "RST_STREAM payload must be 4 bytes".into(),
                    ));
                }
                let code = ((payload_buf[0] as u32) << 24)
                    | ((payload_buf[1] as u32) << 16)
                    | ((payload_buf[2] as u32) << 8)
                    | (payload_buf[3] as u32);
                Self::RstStream {
                    error_code: ErrorCode::from_u32(code),
                }
            }
            FrameType::Settings => {
                let ack = header.flags & flags::SETTINGS_ACK != 0;
                if ack {
                    if !payload_buf.is_empty() {
                        return Err(NetError::MalformedHttp(
                            "SETTINGS ACK must have empty payload".into(),
                        ));
                    }
                    Self::Settings {
                        settings: Vec::new(),
                        ack: true,
                    }
                } else {
                    if payload_buf.len() % 6 != 0 {
                        return Err(NetError::MalformedHttp(
                            "SETTINGS payload length not multiple of 6".into(),
                        ));
                    }
                    let mut settings = Vec::new();
                    for chunk in payload_buf.chunks(6) {
                        settings.push(Setting::decode(chunk)?);
                    }
                    Self::Settings {
                        settings,
                        ack: false,
                    }
                }
            }
            FrameType::PushPromise => {
                let end_headers = header.flags & flags::PUSH_PROMISE_END_HEADERS != 0;
                let padded = header.flags & flags::PUSH_PROMISE_PADDED != 0;
                if payload_buf.len() < 4 {
                    return Err(NetError::MalformedHttp("PUSH_PROMISE too short".into()));
                }
                let promised_stream_id = ((payload_buf[0] as u32) << 24)
                    | ((payload_buf[1] as u32) << 16)
                    | ((payload_buf[2] as u32) << 8)
                    | (payload_buf[3] as u32);
                let header_block = if padded {
                    if payload_buf.len() < 5 {
                        return Err(NetError::MalformedHttp(
                            "padded PUSH_PROMISE missing pad length".into(),
                        ));
                    }
                    let pad_len = payload_buf[4] as usize;
                    if 5 + pad_len > payload_buf.len() {
                        return Err(NetError::MalformedHttp("pad length exceeds payload".into()));
                    }
                    &payload_buf[5..payload_buf.len() - pad_len]
                } else {
                    &payload_buf[4..]
                };
                Self::PushPromise {
                    promised_stream_id,
                    header_block: header_block.to_vec(),
                    end_headers,
                    padded,
                }
            }
            FrameType::Ping => {
                let ack = header.flags & flags::PING_ACK != 0;
                if payload_buf.len() != 8 && !ack {
                    return Err(NetError::MalformedHttp(
                        "PING payload must be 8 bytes".into(),
                    ));
                }
                let mut opaque_data = [0u8; 8];
                if !ack {
                    opaque_data.copy_from_slice(payload_buf);
                }
                Self::Ping { opaque_data, ack }
            }
            FrameType::GoAway => {
                if payload_buf.len() < 8 {
                    return Err(NetError::MalformedHttp("GOAWAY payload too short".into()));
                }
                let last_stream_id = ((payload_buf[0] as u32) << 24)
                    | ((payload_buf[1] as u32) << 16)
                    | ((payload_buf[2] as u32) << 8)
                    | (payload_buf[3] as u32);
                let code = ((payload_buf[4] as u32) << 24)
                    | ((payload_buf[5] as u32) << 16)
                    | ((payload_buf[6] as u32) << 8)
                    | (payload_buf[7] as u32);
                let debug_data = payload_buf[8..].to_vec();
                Self::GoAway {
                    last_stream_id,
                    error_code: ErrorCode::from_u32(code),
                    debug_data,
                }
            }
            FrameType::WindowUpdate => {
                if payload_buf.len() != 4 {
                    return Err(NetError::MalformedHttp(
                        "WINDOW_UPDATE payload must be 4 bytes".into(),
                    ));
                }
                let inc = ((payload_buf[0] as u32) << 24)
                    | ((payload_buf[1] as u32) << 16)
                    | ((payload_buf[2] as u32) << 8)
                    | (payload_buf[3] as u32);
                if inc & 0x8000_0000 != 0 {
                    return Err(NetError::MalformedHttp(
                        "WINDOW_UPDATE has reserved bit set".into(),
                    ));
                }
                Self::WindowUpdate {
                    window_size_increment: inc,
                }
            }
            FrameType::Continuation => {
                let end_headers = header.flags & flags::HEADERS_END_HEADERS != 0;
                Self::Continuation {
                    header_block: payload_buf.to_vec(),
                    end_headers,
                }
            }
        })
    }
}

/// Complete HTTP/2 frame.
#[derive(Debug, Clone)]
pub struct Frame {
    pub header: FrameHeader,
    pub payload: FramePayload,
}

impl Frame {
    pub fn encode(&self, buf: &mut Vec<u8>) {
        let mut payload_buf = Vec::new();
        let payload_len = self.payload.encode(&mut payload_buf);
        let mut header = self.header;
        header.length = payload_len as u32;
        header.flags = self.payload.flags();
        buf.reserve(9 + payload_len);
        let mut header_buf = [0u8; 9];
        header.encode(&mut header_buf);
        buf.extend_from_slice(&header_buf);
        buf.extend_from_slice(&payload_buf);
    }

    pub fn decode<R: Read>(reader: &mut R) -> Result<Self, NetError> {
        let mut header_buf = [0u8; 9];
        reader.read_exact(&mut header_buf)?;
        let header = FrameHeader::decode(&header_buf)?;
        let mut payload_buf = vec![0u8; header.length as usize];
        if header.length > 0 {
            reader.read_exact(&mut payload_buf)?;
        }
        let payload = FramePayload::decode(&header, &payload_buf)?;
        Ok(Self { header, payload })
    }

    pub fn write_to<W: Write>(&self, writer: &mut W) -> Result<(), NetError> {
        let mut buf = Vec::new();
        self.encode(&mut buf);
        writer.write_all(&buf)?;
        Ok(())
    }
}

/// Connection preface: "PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n"
pub const CONNECTION_PREFACE: &[u8] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";

/// Default SETTINGS values per RFC 7540.
pub const DEFAULT_SETTINGS: &[Setting] = &[
    Setting {
        id: SettingId::HeaderTableSize,
        value: 4096,
    },
    Setting {
        id: SettingId::EnablePush,
        value: 1,
    },
    Setting {
        id: SettingId::MaxConcurrentStreams,
        value: 1000,
    },
    Setting {
        id: SettingId::InitialWindowSize,
        value: 65535,
    },
    Setting {
        id: SettingId::MaxFrameSize,
        value: 16384,
    },
    Setting {
        id: SettingId::MaxHeaderListSize,
        value: 16384,
    },
];

/// Chrome-parity SETTINGS (readme.md §6.2). Chrome 131 sends exactly these four
/// known parameters (in this wire order) plus a randomized unknown id — see
/// [`crate::h2::fingerprint::H2Profile`], which appends the unknown setting.
/// Chrome does NOT send MAX_CONCURRENT_STREAMS (3) or MAX_FRAME_SIZE (5).
pub const CHROME_SETTINGS: &[Setting] = &[
    Setting {
        id: SettingId::HeaderTableSize,
        value: 65536,
    },
    Setting {
        id: SettingId::EnablePush,
        value: 0,
    },
    Setting {
        id: SettingId::InitialWindowSize,
        value: 6291456,
    }, // 6MB
    Setting {
        id: SettingId::MaxHeaderListSize,
        value: 262144,
    },
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_header_roundtrip() {
        let h = FrameHeader {
            length: 0x123456,
            frame_type: FrameType::Headers,
            flags: flags::HEADERS_END_STREAM | flags::HEADERS_END_HEADERS,
            stream_id: 0x01020304,
        };
        let mut buf = [0u8; 9];
        h.encode(&mut buf);
        let decoded = FrameHeader::decode(&buf).unwrap();
        assert_eq!(h.length, decoded.length);
        assert_eq!(h.frame_type, decoded.frame_type);
        assert_eq!(h.flags, decoded.flags);
        assert_eq!(h.stream_id, decoded.stream_id);
    }

    #[test]
    fn settings_roundtrip() {
        let settings = vec![
            Setting {
                id: SettingId::HeaderTableSize,
                value: 65536,
            },
            Setting {
                id: SettingId::InitialWindowSize,
                value: 6291456,
            },
        ];
        let mut buf = Vec::new();
        for s in &settings {
            let mut sbuf = [0u8; 6];
            s.encode(&mut sbuf);
            buf.extend_from_slice(&sbuf);
        }
        let mut decoded = Vec::new();
        for chunk in buf.chunks(6) {
            decoded.push(Setting::decode(chunk).unwrap());
        }
        assert_eq!(settings, decoded);
    }

    #[test]
    fn data_frame_encode_decode() {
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
        let mut buf = Vec::new();
        frame.encode(&mut buf);
        let mut cursor = std::io::Cursor::new(buf);
        let decoded = Frame::decode(&mut cursor).unwrap();
        assert_eq!(frame.header.frame_type, decoded.header.frame_type);
        assert_eq!(frame.header.stream_id, decoded.header.stream_id);
        if let FramePayload::Data {
            data, end_stream, ..
        } = decoded.payload
        {
            assert!(end_stream);
            assert_eq!(data, b"hello");
        } else {
            panic!("wrong payload type");
        }
    }

    #[test]
    fn settings_ack_frame() {
        let frame = Frame {
            header: FrameHeader {
                length: 0,
                frame_type: FrameType::Settings,
                flags: flags::SETTINGS_ACK,
                stream_id: 0,
            },
            payload: FramePayload::Settings {
                settings: Vec::new(),
                ack: true,
            },
        };
        let mut buf = Vec::new();
        frame.encode(&mut buf);
        assert_eq!(buf.len(), 9); // header only
        let mut cursor = std::io::Cursor::new(buf);
        let decoded = Frame::decode(&mut cursor).unwrap();
        assert!(matches!(
            decoded.payload,
            FramePayload::Settings { ack: true, .. }
        ));
    }

    #[test]
    fn window_update_frame() {
        let frame = Frame {
            header: FrameHeader {
                length: 4,
                frame_type: FrameType::WindowUpdate,
                flags: 0,
                stream_id: 1,
            },
            payload: FramePayload::WindowUpdate {
                window_size_increment: 65535,
            },
        };
        let mut buf = Vec::new();
        frame.encode(&mut buf);
        let mut cursor = std::io::Cursor::new(buf);
        let decoded = Frame::decode(&mut cursor).unwrap();
        if let FramePayload::WindowUpdate {
            window_size_increment,
        } = decoded.payload
        {
            assert_eq!(window_size_increment, 65535);
        } else {
            panic!("wrong payload type");
        }
    }

    #[test]
    fn goaway_frame() {
        let frame = Frame {
            header: FrameHeader {
                length: 8 + 5,
                frame_type: FrameType::GoAway,
                flags: 0,
                stream_id: 0,
            },
            payload: FramePayload::GoAway {
                last_stream_id: 100,
                error_code: ErrorCode::NoError,
                debug_data: b"done".to_vec(),
            },
        };
        let mut buf = Vec::new();
        frame.encode(&mut buf);
        let mut cursor = std::io::Cursor::new(buf);
        let decoded = Frame::decode(&mut cursor).unwrap();
        if let FramePayload::GoAway {
            last_stream_id,
            error_code,
            debug_data,
        } = decoded.payload
        {
            assert_eq!(last_stream_id, 100);
            assert_eq!(error_code, ErrorCode::NoError);
            assert_eq!(debug_data, b"done");
        } else {
            panic!("wrong payload type");
        }
    }

    #[test]
    fn ping_frame() {
        let frame = Frame {
            header: FrameHeader {
                length: 8,
                frame_type: FrameType::Ping,
                flags: 0,
                stream_id: 0,
            },
            payload: FramePayload::Ping {
                opaque_data: [1, 2, 3, 4, 5, 6, 7, 8],
                ack: false,
            },
        };
        let mut buf = Vec::new();
        frame.encode(&mut buf);
        let mut cursor = std::io::Cursor::new(buf);
        let decoded = Frame::decode(&mut cursor).unwrap();
        if let FramePayload::Ping { opaque_data, ack } = decoded.payload {
            assert_eq!(opaque_data, [1, 2, 3, 4, 5, 6, 7, 8]);
            assert!(!ack);
        } else {
            panic!("wrong payload type");
        }
    }

    #[test]
    fn connection_preface() {
        assert_eq!(CONNECTION_PREFACE, b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n");
    }
}
