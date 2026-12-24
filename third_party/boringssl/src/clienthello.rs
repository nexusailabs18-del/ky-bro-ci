//! Minimal ClientHello parser — enough structure to compute JA3/JA4 and to
//! diff a molded hello against a captured reference.

use crate::is_grease;

/// A parsed ClientHello handshake message.
#[derive(Debug, Clone, Default)]
pub struct ClientHello {
    /// `client_version` (the legacy version field).
    pub client_version: u16,
    /// 32-byte client random.
    pub random: [u8; 32],
    /// Session id as sent (Chrome sends 32 random bytes).
    pub session_id: Vec<u8>,
    /// Cipher suites in wire order (GREASE included).
    pub cipher_suites: Vec<u16>,
    /// Compression methods in wire order.
    pub compression_methods: Vec<u8>,
    /// Extensions in wire order (GREASE included).
    pub extensions: Vec<Extension>,
}

/// One ClientHello extension.
#[derive(Debug, Clone)]
pub struct Extension {
    /// Extension type (GREASE values included).
    pub ext_type: u16,
    /// Raw extension body.
    pub data: Vec<u8>,
}

impl Extension {
    /// Extension name from the IANA registry (the subset a browser hello uses).
    pub fn name(&self) -> &'static str {
        match self.ext_type {
            0 => "server_name",
            1 => "max_fragment_length",
            5 => "status_request",
            10 => "supported_groups",
            11 => "ec_point_formats",
            13 => "signature_algorithms",
            16 => "application_layer_protocol_negotiation",
            18 => "signed_certificate_timestamp",
            21 => "padding",
            23 => "extended_master_secret",
            27 => "compress_certificate",
            35 => "session_ticket",
            41 => "pre_shared_key",
            42 => "early_data",
            43 => "supported_versions",
            44 => "cookie",
            45 => "psk_key_exchange_modes",
            47 => "certificate_authorities",
            49 => "post_handshake_auth",
            50 => "signature_algorithms_cert",
            51 => "key_share",
            57 => "quic_transport_parameters",
            65281 => "renegotiation_info",
            // Chrome 131 sends ALPS on 17513. BoringSSL's *symbol* names are
            // inverted (its "old" #define is 17513), so both are labelled by
            // what is on the wire, not by BoringSSL's naming (W769A).
            17513 => "application_settings (Chrome 131)",
            17613 => "application_settings (BoringSSL \"new\")",
            30032 => "channel_id",
            65037 => "encrypted_client_hello",
            _ if is_grease(self.ext_type) => "GREASE",
            _ => "unknown",
        }
    }
}

impl ClientHello {
    /// Parses a handshake message (`type || u24 length || body`).
    pub fn parse(message: &[u8]) -> Result<Self, String> {
        Self::parse_inner(message)
    }

    /// Parses a TLS record (`0x16 || version || u16 length || handshake`).
    ///
    /// This is what a server-side sniffer sees; `SSL_CTX_set_msg_callback`
    /// hands back the bare handshake message instead.
    pub fn parse_record(record: &[u8]) -> Result<Self, String> {
        if record.len() < 5 {
            return Err("TLS record too short".to_string());
        }
        if record[0] != 22 {
            return Err(format!("not a handshake record (type {})", record[0]));
        }
        Self::parse_inner(&record[5..])
    }

    fn parse_inner(message: &[u8]) -> Result<Self, String> {
        if message.len() < 4 {
            return Err("handshake message too short".to_string());
        }
        if message[0] != 1 {
            return Err(format!("not a ClientHello (type {})", message[0]));
        }
        let body_len = u24(message, 1) as usize;
        if message.len() < 4 + body_len {
            return Err("truncated ClientHello body".to_string());
        }
        let mut p = Parser {
            buf: &message[4..4 + body_len],
            pos: 0,
        };
        let hello = Self {
            client_version: p.u16()?,
            random: {
                let mut r = [0u8; 32];
                r.copy_from_slice(p.take(32)?);
                r
            },
            session_id: p.u8_vector()?.to_vec(),
            cipher_suites: {
                let ciphers = p.u16_vector()?;
                (0..ciphers.len() / 2)
                    .map(|i| u16::from_be_bytes([ciphers[2 * i], ciphers[2 * i + 1]]))
                    .collect()
            },
            compression_methods: p.u8_vector()?.to_vec(),
            extensions: {
                let exts = p.u16_vector()?;
                let mut q = Parser {
                    buf: exts,
                    pos: 0,
                };
                let mut out = Vec::new();
                while q.remaining() >= 4 {
                    let ext_type = q.u16()?;
                    let data = q.u16_vector()?.to_vec();
                    out.push(Extension { ext_type, data });
                }
                out
            },
        };
        Ok(hello)
    }

    /// First extension of `ext_type`, if present.
    pub fn extension(&self, ext_type: u16) -> Option<&Extension> {
        self.extensions.iter().find(|e| e.ext_type == ext_type)
    }

    /// `supported_groups` values in wire order (GREASE included).
    pub fn supported_groups(&self) -> Vec<u16> {
        self.extension(10)
            .and_then(|e| u16_list(&e.data))
            .unwrap_or_default()
    }

    /// `ec_point_formats` values in wire order.
    pub fn ec_point_formats(&self) -> Vec<u8> {
        self.extension(11)
            .and_then(|e| u8_list(&e.data))
            .unwrap_or_default()
    }

    /// `signature_algorithms` values in wire order (GREASE included).
    pub fn signature_algorithms(&self) -> Vec<u16> {
        self.extension(13)
            .and_then(|e| u16_list(&e.data))
            .unwrap_or_default()
    }

    /// ALPN protocol list in wire order.
    pub fn alpn(&self) -> Vec<String> {
        self.extension(16)
            .and_then(|e| u8_prefixed_strings(&e.data))
            .unwrap_or_default()
    }

    /// `supported_versions` values in wire order (GREASE included).
    pub fn supported_versions(&self) -> Vec<u16> {
        // The list length is one byte in a ClientHello.
        self.extension(43)
            .and_then(|e| {
                if e.data.is_empty() {
                    return None;
                }
                let n = e.data[0] as usize;
                let mut out = Vec::with_capacity(n / 2);
                let mut i = 1usize;
                while i + 2 <= e.data.len() && out.len() < n / 2 {
                    out.push(u16::from_be_bytes([e.data[i], e.data[i + 1]]));
                    i += 2;
                }
                Some(out)
            })
            .unwrap_or_default()
    }

    /// `key_share` group ids in wire order (GREASE included).
    pub fn key_share_groups(&self) -> Vec<u16> {
        self.extension(51)
            .and_then(|e| {
                let data = &e.data;
                if data.len() < 2 {
                    return None;
                }
                let total = u16::from_be_bytes([data[0], data[1]]) as usize;
                let mut out = Vec::new();
                let mut i = 2usize;
                while i + 4 <= 2 + total && i + 4 <= data.len() {
                    let group = u16::from_be_bytes([data[i], data[i + 1]]);
                    let key_len = u16::from_be_bytes([data[i + 2], data[i + 3]]) as usize;
                    out.push(group);
                    i += 4 + key_len;
                }
                Some(out)
            })
            .unwrap_or_default()
    }

    /// `psk_key_exchange_modes` values in wire order.
    pub fn psk_key_exchange_modes(&self) -> Vec<u8> {
        self.extension(45)
            .and_then(|e| u8_list(&e.data))
            .unwrap_or_default()
    }

    /// `compress_certificate` algorithm ids in wire order.
    pub fn cert_compression_algorithms(&self) -> Vec<u8> {
        self.extension(27)
            .and_then(|e| u8_list(&e.data))
            .unwrap_or_default()
    }

    /// SNI host names (empty when no `server_name` extension was sent).
    ///
    /// RFC 6066 §3: `u16 list_len` followed by entries of
    /// `u8 name_type || u16 name_len || name`. Only `host_name` (type 0)
    /// entries are returned.
    pub fn server_names(&self) -> Vec<String> {
        self.extension(0).map(server_name_list).unwrap_or_default()
    }

    /// Highest offered version, ignoring GREASE (used by JA4).
    pub fn max_supported_version(&self) -> Option<u16> {
        self.supported_versions()
            .into_iter()
            .filter(|v| !is_grease(*v))
            .max()
    }
}

struct Parser<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Parser<'a> {
    fn remaining(&self) -> usize {
        self.buf.len() - self.pos
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], String> {
        if self.remaining() < n {
            return Err("unexpected end of ClientHello".to_string());
        }
        let out = &self.buf[self.pos..self.pos + n];
        self.pos += n;
        Ok(out)
    }

    fn u8(&mut self) -> Result<u8, String> {
        Ok(self.take(1)?[0])
    }

    fn u16(&mut self) -> Result<u16, String> {
        let b = self.take(2)?;
        Ok(u16::from_be_bytes([b[0], b[1]]))
    }

    /// A `u8`-length-prefixed vector.
    fn u8_vector(&mut self) -> Result<&'a [u8], String> {
        let len = self.u8()? as usize;
        self.take(len)
    }

    /// A `u16`-length-prefixed vector.
    fn u16_vector(&mut self) -> Result<&'a [u8], String> {
        let len = self.u16()? as usize;
        self.take(len)
    }
}

fn u24(buf: &[u8], at: usize) -> u32 {
    u32::from_be_bytes([0, buf[at], buf[at + 1], buf[at + 2]])
}

/// Parses a `u16`-length-prefixed list of `u16`s.
fn u16_list(data: &[u8]) -> Option<Vec<u16>> {
    if data.len() < 2 {
        return None;
    }
    let n = u16::from_be_bytes([data[0], data[1]]) as usize;
    let mut out = Vec::with_capacity(n / 2);
    let mut i = 2usize;
    while i + 2 <= data.len() && out.len() < n / 2 {
        out.push(u16::from_be_bytes([data[i], data[i + 1]]));
        i += 2;
    }
    Some(out)
}

/// Parses a `u8`-length-prefixed list of `u8`s.
fn u8_list(data: &[u8]) -> Option<Vec<u8>> {
    if data.is_empty() {
        return None;
    }
    let n = data[0] as usize;
    Some(data[1..1 + n.min(data.len() - 1)].to_vec())
}

/// Parses a `u16`-length-prefixed list of `u8`-length-prefixed strings.
/// Parse a `server_name` extension body into its host names.
fn server_name_list(ext: &Extension) -> Vec<String> {
    let data = &ext.data;
    if data.len() < 2 {
        return Vec::new();
    }
    let list_len = u16::from_be_bytes([data[0], data[1]]) as usize;
    let mut out = Vec::new();
    let mut i = 2usize;
    let end = (2 + list_len).min(data.len());
    while i + 3 <= end {
        let name_type = data[i];
        let name_len = u16::from_be_bytes([data[i + 1], data[i + 2]]) as usize;
        i += 3;
        if i + name_len > end {
            break;
        }
        // 0 = host_name; anything else is not a DNS name.
        if name_type == 0 {
            out.push(String::from_utf8_lossy(&data[i..i + name_len]).into_owned());
        }
        i += name_len;
    }
    out
}

fn u8_prefixed_strings(data: &[u8]) -> Option<Vec<String>> {
    if data.len() < 2 {
        return None;
    }
    let n = u16::from_be_bytes([data[0], data[1]]) as usize;
    let mut out = Vec::new();
    let mut i = 2usize;
    while i < 2 + n && i < data.len() {
        let len = data[i] as usize;
        i += 1;
        if i + len > data.len() {
            break;
        }
        out.push(String::from_utf8_lossy(&data[i..i + len]).into_owned());
        i += len;
    }
    Some(out)
}
