//! QPACK header compression (RFC 9204).
//!
//! Implements static table, dynamic table with eviction, and encoder/decoder.
//! Chrome uses dynamic table OFF by default (readme.md §6.3).

use std::collections::VecDeque;

use crate::error::NetError;

/// QPACK static table entries (RFC 9204 Appendix A).
/// Index 0-98 (99 entries).
const QPACK_STATIC_TABLE: &[(&str, &str)] = &[
    (":authority", ""),
    (":path", "/"),
    ("age", "0"),
    ("content-disposition", ""),
    ("content-length", "0"),
    ("cookie", ""),
    ("date", ""),
    ("etag", ""),
    ("if-modified-since", ""),
    ("if-none-match", ""),
    ("last-modified", ""),
    ("link", ""),
    ("location", ""),
    ("referer", ""),
    ("set-cookie", ""),
    (":method", "CONNECT"),
    (":method", "DELETE"),
    (":method", "GET"),
    (":method", "HEAD"),
    (":method", "OPTIONS"),
    (":method", "POST"),
    (":method", "PUT"),
    (":scheme", "http"),
    (":scheme", "https"),
    (":status", "103"),
    (":status", "200"),
    (":status", "304"),
    (":status", "404"),
    (":status", "503"),
    ("accept", "*/*"),
    ("accept", "application/dns-message"),
    ("accept-encoding", "gzip, deflate, br"),
    ("accept-ranges", "bytes"),
    ("access-control-allow-headers", "cache-control"),
    ("access-control-allow-headers", "content-type"),
    ("access-control-allow-origin", "*"),
    ("cache-control", "max-age=0"),
    ("cache-control", "max-age=2592000"),
    ("cache-control", "max-age=604800"),
    ("cache-control", "no-cache"),
    ("cache-control", "no-store"),
    ("cache-control", "public, max-age=31536000"),
    ("content-encoding", "br"),
    ("content-encoding", "gzip"),
    ("content-type", "application/dns-message"),
    ("content-type", "application/javascript"),
    ("content-type", "application/json"),
    ("content-type", "application/x-www-form-urlencoded"),
    ("content-type", "image/gif"),
    ("content-type", "image/jpeg"),
    ("content-type", "image/png"),
    ("content-type", "text/css"),
    ("content-type", "text/html; charset=utf-8"),
    ("content-type", "text/plain"),
    ("content-type", "text/plain;charset=utf-8"),
    ("range", "bytes=0-"),
    ("strict-transport-security", "max-age=31536000"),
    (
        "strict-transport-security",
        "max-age=31536000; includesubdomains",
    ),
    (
        "strict-transport-security",
        "max-age=31536000; includesubdomains; preload",
    ),
    ("vary", "accept-encoding"),
    ("vary", "origin"),
    ("x-content-type-options", "nosniff"),
    ("x-xss-protection", "1; mode=block"),
    (":status", "100"),
    (":status", "204"),
    (":status", "206"),
    (":status", "302"),
    (":status", "400"),
    (":status", "403"),
    (":status", "421"),
    (":status", "425"),
    (":status", "500"),
    ("accept-language", ""),
    ("access-control-allow-credentials", "FALSE"),
    ("access-control-allow-credentials", "TRUE"),
    ("access-control-allow-headers", "*"),
    ("access-control-allow-methods", "get"),
    ("access-control-allow-methods", "get, post, options"),
    ("access-control-allow-methods", "options"),
    ("access-control-expose-headers", "content-length"),
    ("access-control-request-headers", "content-type"),
    ("access-control-request-method", "get"),
    ("access-control-request-method", "post"),
    ("alt-svc", "clear"),
    ("authorization", ""),
    (
        "content-security-policy",
        "script-src 'none'; object-src 'none'; base-uri 'none'",
    ),
    ("early-data", "1"),
    ("expect-ct", ""),
    ("forwarded", ""),
    ("if-range", ""),
    ("origin", ""),
    ("purpose", "prefetch"),
    ("server", ""),
    ("timing-allow-origin", "*"),
    ("upgrade-insecure-requests", "1"),
    ("user-agent", ""),
    ("x-forwarded-for", ""),
    ("x-frame-options", "deny"),
    ("x-frame-options", "sameorigin"),
];

/// Dynamic table entry.
#[derive(Debug, Clone)]
struct DynamicEntry {
    name: String,
    value: String,
    size: usize, // name.len() + value.len() + 32 (per RFC 9204 §3.2.1)
}

impl DynamicEntry {
    fn new(name: String, value: String) -> Self {
        let size = name.len() + value.len() + 32;
        Self { name, value, size }
    }
}

/// QPACK dynamic header table with size limit and eviction.
#[derive(Debug, Default)]
pub struct QpackHeaderTable {
    entries: VecDeque<DynamicEntry>,
    max_size: usize,
    current_size: usize,
    // Insert count for absolute indexing
    insert_count: u64,
}

impl QpackHeaderTable {
    pub fn new(max_size: usize) -> Self {
        Self {
            entries: VecDeque::new(),
            max_size,
            current_size: 0,
            insert_count: 0,
        }
    }

    pub fn set_max_size(&mut self, max_size: usize) {
        self.max_size = max_size;
        self.evict();
    }

    fn evict(&mut self) {
        while self.current_size > self.max_size && !self.entries.is_empty() {
            if let Some(entry) = self.entries.pop_back() {
                self.current_size -= entry.size;
            }
        }
    }

    pub fn add(&mut self, name: String, value: String) {
        let entry = DynamicEntry::new(name, value);
        if entry.size > self.max_size {
            return;
        }
        self.entries.push_front(entry);
        self.current_size += self.entries.front().unwrap().size;
        self.insert_count += 1;
        self.evict();
    }

    /// Get entry by absolute index (0 = most recent).
    pub fn get_absolute(&self, index: u64) -> Option<(&str, &str)> {
        if index >= self.insert_count {
            return None;
        }
        let relative = (self.insert_count - 1 - index) as usize;
        self.entries
            .get(relative)
            .map(|e| (e.name.as_str(), e.value.as_str()))
    }

    /// Get entry by relative index (0 = most recent).
    pub fn get_relative(&self, index: usize) -> Option<(&str, &str)> {
        self.entries
            .get(index)
            .map(|e| (e.name.as_str(), e.value.as_str()))
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn insert_count(&self) -> u64 {
        self.insert_count
    }
}

/// QPACK static table accessor.
pub struct QpackStaticTable;

impl QpackStaticTable {
    pub fn get(index: usize) -> Option<(&'static str, &'static str)> {
        if index < QPACK_STATIC_TABLE.len() {
            Some(QPACK_STATIC_TABLE[index])
        } else {
            None
        }
    }

    pub fn len() -> usize {
        QPACK_STATIC_TABLE.len()
    }

    /// Find static table index for exact name+value match.
    pub fn find_exact(name: &str, value: &str) -> Option<usize> {
        QPACK_STATIC_TABLE
            .iter()
            .position(|(n, v)| n.eq_ignore_ascii_case(name) && v.eq_ignore_ascii_case(value))
    }

    /// Find static table index for name match (value ignored).
    pub fn find_name(name: &str) -> Option<usize> {
        QPACK_STATIC_TABLE
            .iter()
            .position(|(n, _)| n.eq_ignore_ascii_case(name))
    }
}

/// QPACK decoder.
///
/// Wire-format notes that differ from HPACK (RFC 9204 §4.5) and that the
/// previous implementation got wrong:
///
/// * every field section starts with a **prefix** (Required Insert Count,
///   8-bit prefix integer + Base, sign bit + 7-bit prefix integer);
/// * static-table references are **0-based** (not 1-based like HPACK);
/// * the `T` bit is inverted relative to HPACK: `T=1` means *static* table,
///   `T=0` means dynamic table with an index **relative to Base**
///   (`abs = Base - index - 1`);
/// * post-base references (`0001`/`0000` patterns) resolve as
///   `abs = Base + index`;
/// * the Required Insert Count is wrapped as
///   `EncInsertCount = (RIC mod (2 * MaxEntries)) + 1` and must be
///   reconstructed on decode (§4.5.1.1).
pub struct QpackDecoder {
    dynamic_table: QpackHeaderTable,
    /// The dynamic table capacity we advertised to the peer
    /// (`SETTINGS_QPACK_MAX_TABLE_CAPACITY`). Bounds the peer's insertions
    /// and feeds the Required Insert Count reconstruction.
    max_dynamic_table_size: usize,
    /// Streams blocked on dynamic table entries: stream_id -> required insert count.
    blocked_streams: std::collections::HashMap<u64, u64>,
}

impl QpackDecoder {
    pub fn new(max_dynamic_table_size: usize) -> Self {
        Self {
            dynamic_table: QpackHeaderTable::new(max_dynamic_table_size),
            max_dynamic_table_size,
            blocked_streams: std::collections::HashMap::new(),
        }
    }

    pub fn set_max_dynamic_table_size(&mut self, size: usize) {
        self.max_dynamic_table_size = size;
        self.dynamic_table.set_max_size(size);
    }

    /// Decode a header block (the payload of a HEADERS frame) into
    /// (name, value) pairs.
    ///
    /// Returns the headers plus `Some(required_insert_count)` when the block
    /// is *blocked*: the peer references dynamic table entries it has not yet
    /// told us about. The caller must drain the encoder stream
    /// ([`QpackDecoder::process_encoder_stream`]) and call again.
    pub fn decode_header_block(
        &mut self,
        data: &[u8],
        stream_id: u64,
    ) -> Result<(Vec<(String, String)>, Option<u64>), NetError> {
        let mut headers = Vec::new();
        let mut pos = 0usize;

        // --- Field section prefix (RFC 9204 §4.5.1) -----------------------
        let first = *data
            .get(pos)
            .ok_or_else(|| NetError::MalformedHttp("QPACK: empty field section".into()))?;
        pos += 1;
        let (encoded_ric, used) = self.decode_integer(first, 8, &data[pos..])?;
        pos += used;
        let ric = self.reconstruct_required_insert_count(encoded_ric)?;

        let base_first = *data
            .get(pos)
            .ok_or_else(|| NetError::MalformedHttp("QPACK: field section has no Base".into()))?;
        pos += 1;
        let negative_base = base_first & 0x80 != 0;
        let (delta_base, used) = self.decode_integer(base_first & 0x7f, 7, &data[pos..])?;
        pos += used;
        let base = if negative_base {
            ric.checked_sub(delta_base)
                .and_then(|v| v.checked_sub(1))
                .ok_or_else(|| NetError::MalformedHttp("QPACK: Base underflow".into()))?
        } else {
            ric + delta_base
        };

        // Blocked: the peer references entries we have not received yet.
        if ric > self.dynamic_table.insert_count() {
            self.blocked_streams.insert(stream_id, ric);
            return Ok((headers, Some(ric)));
        }

        while pos < data.len() {
            let byte = data[pos];
            pos += 1;

            // Indexed field line: `1T Index(6+)`.
            // T=1 -> static table (0-based); T=0 -> dynamic, abs = Base - Index - 1.
            if byte & 0x80 != 0 {
                let (index, used) = self.decode_integer(byte & 0x3f, 6, &data[pos..])?;
                pos += used;
                let entry = if byte & 0x40 != 0 {
                    self.lookup_static(index)?
                } else {
                    let abs = base
                        .checked_sub(index)
                        .and_then(|v| v.checked_sub(1))
                        .ok_or_else(|| {
                            NetError::MalformedHttp("QPACK: relative index underflow".into())
                        })?;
                    self.lookup_dynamic(abs)?
                };
                headers.push((entry.0.to_string(), entry.1.to_string()));
                continue;
            }

            // Literal field line with name reference: `01NT NameIdx(4+)`.
            if byte & 0xc0 == 0x40 {
                let (name_index, used) = self.decode_integer(byte & 0x0f, 4, &data[pos..])?;
                pos += used;
                let name = if byte & 0x10 != 0 {
                    self.lookup_static(name_index)?.0.to_string()
                } else {
                    let abs = base
                        .checked_sub(name_index)
                        .and_then(|v| v.checked_sub(1))
                        .ok_or_else(|| {
                            NetError::MalformedHttp("QPACK: name relative index underflow".into())
                        })?;
                    self.lookup_dynamic(abs)?.0.to_string()
                };
                let value = self.decode_string(data, &mut pos)?;
                headers.push((name, value));
                continue;
            }

            // Literal field line with literal name: `001NH NameLen(3+)`.
            if byte & 0xe0 == 0x20 {
                let name = self.decode_string_prefixed(byte, data, &mut pos, 3)?;
                let value = self.decode_string(data, &mut pos)?;
                headers.push((name, value));
                continue;
            }

            // Indexed field line with post-base index: `0001 Index(4+)`,
            // abs = Base + Index.
            if byte & 0xf0 == 0x10 {
                let (index, used) = self.decode_integer(byte & 0x0f, 4, &data[pos..])?;
                pos += used;
                let entry = self.lookup_dynamic(base + index)?;
                headers.push((entry.0.to_string(), entry.1.to_string()));
                continue;
            }

            // Literal field line with post-base name reference:
            // `0000N NameIdx(3+)`, abs = Base + NameIdx.
            if byte & 0xf0 == 0x00 {
                let (index, used) = self.decode_integer(byte & 0x07, 3, &data[pos..])?;
                pos += used;
                let name = self.lookup_dynamic(base + index)?.0.to_string();
                let value = self.decode_string(data, &mut pos)?;
                headers.push((name, value));
                continue;
            }

            return Err(NetError::MalformedHttp(format!(
                "QPACK: unrecognized field-line pattern {:#04x}",
                byte
            )));
        }

        Ok((headers, None))
    }

    /// Feed bytes received on the peer's **encoder stream** (the unidirectional
    /// stream carrying QPACK encoder instructions, RFC 9204 §4.3).
    ///
    /// This is the only way dynamic-table entries ever reach the decoder;
    /// field lines merely reference them.
    pub fn process_encoder_stream(&mut self, data: &[u8]) -> Result<(), NetError> {
        let mut pos = 0usize;
        while pos < data.len() {
            let byte = data[pos];
            pos += 1;

            // Insert with name reference: `1T NameIdx(6+)`.
            // T=1 -> static (0-based); T=0 -> dynamic relative to the newest entry.
            if byte & 0x80 != 0 {
                let (name_index, used) = self.decode_integer(byte & 0x3f, 6, &data[pos..])?;
                pos += used;
                let name = if byte & 0x40 != 0 {
                    self.lookup_static(name_index)?.0.to_string()
                } else {
                    let abs = self
                        .dynamic_table
                        .insert_count()
                        .checked_sub(name_index)
                        .and_then(|v| v.checked_sub(1))
                        .ok_or_else(|| {
                            NetError::MalformedHttp("QPACK: insert name index underflow".into())
                        })?;
                    self.lookup_dynamic(abs)?.0.to_string()
                };
                let value = self.decode_string(data, &mut pos)?;
                self.dynamic_table.add(name, value);
                continue;
            }

            // Insert with literal name: `01H NameLen(5+)`.
            if byte & 0xc0 == 0x40 {
                let name = self.decode_string_prefixed(byte, data, &mut pos, 5)?;
                let value = self.decode_string(data, &mut pos)?;
                self.dynamic_table.add(name, value);
                continue;
            }

            // Set dynamic table capacity: `001 Capacity(5+)`.
            if byte & 0xe0 == 0x20 {
                let (capacity, used) = self.decode_integer(byte & 0x1f, 5, &data[pos..])?;
                pos += used;
                if capacity as usize > self.max_dynamic_table_size {
                    return Err(NetError::MalformedHttp(format!(
                        "QPACK: encoder set table capacity {} above our advertised {}",
                        capacity, self.max_dynamic_table_size
                    )));
                }
                self.dynamic_table.set_max_size(capacity as usize);
                continue;
            }

            // Duplicate: `000 Index(5+)`, relative to the newest entry.
            if byte & 0xe0 == 0x00 {
                let (index, used) = self.decode_integer(byte & 0x1f, 5, &data[pos..])?;
                pos += used;
                let abs = self
                    .dynamic_table
                    .insert_count()
                    .checked_sub(index)
                    .and_then(|v| v.checked_sub(1))
                    .ok_or_else(|| {
                        NetError::MalformedHttp("QPACK: duplicate index underflow".into())
                    })?;
                let (name, value) = {
                    let (n, v) = self.lookup_dynamic(abs)?;
                    (n.to_string(), v.to_string())
                };
                self.dynamic_table.add(name, value);
                continue;
            }

            return Err(NetError::MalformedHttp(format!(
                "QPACK: unrecognized encoder instruction {:#04x}",
                byte
            )));
        }
        Ok(())
    }

    /// Returns list of stream_ids that are now unblocked.
    pub fn dynamic_table_updated(&mut self) -> Vec<u64> {
        let current_count = self.dynamic_table.insert_count();
        let mut unblocked = Vec::new();
        self.blocked_streams.retain(|&stream_id, &mut required| {
            if current_count >= required {
                unblocked.push(stream_id);
                false
            } else {
                true
            }
        });
        unblocked
    }

    // --- decoder instructions (RFC 9204 §4.4) -----------------------------
    // The client must write these on its unidirectional QPACK *decoder*
    // stream whenever it processes a field section with a non-zero Required
    // Insert Count; without them the peer's encoder eventually stalls.

    /// Section Acknowledgment: `1 StreamID(7+)`.
    pub fn encode_section_ack(&self, stream_id: u64) -> Vec<u8> {
        let mut out = Vec::new();
        encode_integer_prefixed(0x80, stream_id, 7, &mut out);
        out
    }

    /// Stream Cancellation: `01 StreamID(6+)`.
    pub fn encode_stream_cancellation(&self, stream_id: u64) -> Vec<u8> {
        let mut out = Vec::new();
        encode_integer_prefixed(0x40, stream_id, 6, &mut out);
        out
    }

    /// Insert Count Increment: `00 Increment(6+)`.
    pub fn encode_insert_count_increment(&self, increment: u64) -> Vec<u8> {
        let mut out = Vec::new();
        encode_integer_prefixed(0x00, increment, 6, &mut out);
        out
    }

    /// Reconstruct the true Required Insert Count from its wrapped encoding
    /// (RFC 9204 §4.5.1.1).
    fn reconstruct_required_insert_count(&self, encoded: u64) -> Result<u64, NetError> {
        if encoded == 0 {
            return Ok(0);
        }
        let max_entries = (self.max_dynamic_table_size / 32) as u64;
        if max_entries == 0 {
            return Err(NetError::MalformedHttp(
                "QPACK: non-zero Required Insert Count but we advertised table capacity 0".into(),
            ));
        }
        let full_range = 2 * max_entries;
        if encoded > full_range {
            return Err(NetError::MalformedHttp(
                "QPACK: Required Insert Count out of range".into(),
            ));
        }
        let total_inserts = self.dynamic_table.insert_count();
        let max_value = total_inserts + max_entries;
        let max_wrapped = (max_value / full_range) * full_range;
        let mut ric = max_wrapped + encoded - 1;
        if ric > max_value {
            if ric <= full_range {
                return Err(NetError::MalformedHttp(
                    "QPACK: Required Insert Count wrap error".into(),
                ));
            }
            ric -= full_range;
        }
        if ric == 0 {
            return Err(NetError::MalformedHttp(
                "QPACK: Required Insert Count 0 must be encoded as 0".into(),
            ));
        }
        Ok(ric)
    }

    /// Static table lookup (0-based, RFC 9204 Appendix A).
    fn lookup_static(&self, index: u64) -> Result<(&'static str, &'static str), NetError> {
        QPACK_STATIC_TABLE
            .get(index as usize)
            .copied()
            .ok_or_else(|| {
                NetError::MalformedHttp(format!("QPACK: static index {} out of range", index))
            })
    }

    /// Dynamic table lookup by absolute index (0 = first entry ever inserted).
    fn lookup_dynamic(&self, absolute: u64) -> Result<(&str, &str), NetError> {
        self.dynamic_table.get_absolute(absolute).ok_or_else(|| {
            NetError::MalformedHttp(format!(
                "QPACK: dynamic entry {} not in the table",
                absolute
            ))
        })
    }

    /// Decode integer per RFC 9204 §4.1.1 (same scheme as HPACK).
    fn decode_integer(
        &self,
        first_byte: u8,
        prefix_bits: u8,
        data: &[u8],
    ) -> Result<(u64, usize), NetError> {
        // prefix_bits may be 8 (the Required Insert Count uses the whole
        // first byte), so the mask must be computed in u64.
        let max_prefix: u64 = if prefix_bits >= 8 {
            0xff
        } else {
            (1u64 << prefix_bits) - 1
        };
        let mut value = (first_byte as u64) & max_prefix;
        if value < max_prefix {
            return Ok((value, 0));
        }
        let mut m = 0;
        for (i, &b) in data.iter().enumerate() {
            let val = (b & 0x7F) as u64;
            let add = val << (7 * m);
            if add > u64::MAX - value {
                return Err(NetError::MalformedHttp("integer overflow".into()));
            }
            value += add;
            m += 1;
            if b & 0x80 == 0 {
                return Ok((value, i + 1));
            }
        }
        Err(NetError::MalformedHttp("incomplete integer".into()))
    }

    /// Decode a string literal whose length uses a 7-bit prefix and whose
    /// Huffman flag is the MSB (RFC 9204 §4.1.2). `pos` must point **at** the
    /// string's first byte.
    fn decode_string(&self, data: &[u8], pos: &mut usize) -> Result<String, NetError> {
        if *pos >= data.len() {
            return Err(NetError::MalformedHttp("unexpected EOF in string".into()));
        }
        let first = data[*pos];
        *pos += 1;
        self.decode_string_prefixed(first, data, pos, 7)
    }

    /// Decode a string literal. `first` is the byte carrying the `prefix_bits`
    /// wide length prefix; the Huffman flag is the bit directly above those
    /// prefix bits (bit 7 for a 7-bit prefix, bit 5 for 5, bit 3 for 3).
    /// `pos` must point at the first byte *after* `first`.
    fn decode_string_prefixed(
        &self,
        first: u8,
        data: &[u8],
        pos: &mut usize,
        prefix_bits: u8,
    ) -> Result<String, NetError> {
        let huffman = first & (1u8 << prefix_bits) != 0;
        let (len, consumed) = self.decode_integer(first, prefix_bits, &data[*pos..])?;
        *pos += consumed;
        if *pos + len as usize > data.len() {
            return Err(NetError::MalformedHttp(
                "string length exceeds buffer".into(),
            ));
        }
        let s = if huffman {
            // QPACK uses the same Huffman codes as HPACK.
            huffman_decode(&data[*pos..*pos + len as usize])?
        } else {
            std::str::from_utf8(&data[*pos..*pos + len as usize])
                .map_err(|_| NetError::MalformedHttp("non-UTF8 string".into()))?
                .to_string()
        };
        *pos += len as usize;
        Ok(s)
    }
}

/// QPACK encoder.
///
/// Chrome 131 runs the QUIC path with the dynamic table **disabled**
/// (`SETTINGS_QPACK_MAX_TABLE_CAPACITY = 0`), so `new(0)` — what the H3 client
/// uses — emits a static-only field section: prefix `00 00` (Required Insert
/// Count 0, Base 0) plus indexed/literal field lines. With a non-zero capacity
/// the encoder inserts entries and carries the matching **encoder-stream
/// instructions**, which the caller must write on the QPACK encoder stream
/// (see [`QpackEncoder::take_encoder_stream`]).
pub struct QpackEncoder {
    dynamic_table: QpackHeaderTable,
    /// Our advertised capacity (`SETTINGS_QPACK_MAX_TABLE_CAPACITY`).
    max_dynamic_table_size: usize,
    /// The peer's advertised capacity, in *entries* (`capacity / 32`), learned
    /// from the peer's SETTINGS. Required for the Required Insert Count wrap
    /// transform (RFC 9204 §4.5.1.1) before any dynamic reference is emitted.
    peer_max_entries: u64,
    /// Encoder-stream instructions produced by `encode_header_block`, not yet
    /// drained by the caller.
    encoder_stream: Vec<u8>,
}

impl QpackEncoder {
    pub fn new(max_dynamic_table_size: usize) -> Self {
        Self {
            dynamic_table: QpackHeaderTable::new(max_dynamic_table_size),
            max_dynamic_table_size,
            peer_max_entries: 0,
            encoder_stream: Vec::new(),
        }
    }

    pub fn set_max_dynamic_table_size(&mut self, size: usize) {
        self.max_dynamic_table_size = size;
        self.dynamic_table.set_max_size(size);
    }

    /// Record the peer's `SETTINGS_QPACK_MAX_TABLE_CAPACITY`. Must be called
    /// before the encoder may emit dynamic-table references.
    pub fn set_peer_max_table_capacity(&mut self, capacity: u64) {
        self.peer_max_entries = capacity / 32;
    }

    /// Drain the encoder-stream instructions accumulated so far (RFC 9204
    /// §4.3). The caller writes these on the client's unidirectional QPACK
    /// encoder stream; without them the peer cannot resolve any dynamic-table
    /// reference we emit.
    pub fn take_encoder_stream(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.encoder_stream)
    }

    /// Emit the encoder-stream instruction that inserts `(name, value)` and
    /// return the absolute index of the new entry.
    fn insert(&mut self, name: &str, value: &str) -> u64 {
        if let Some(name_idx) = QpackStaticTable::find_name(name) {
            // Insert With Name Reference: `1T=1 NameIdx(6+)` (static, 0-based).
            encode_integer_prefixed(0xC0, name_idx as u64, 6, &mut self.encoder_stream);
            encode_string(value, false, &mut self.encoder_stream);
        } else {
            // Insert With Literal Name: `01H=0 NameLen(5+)`.
            encode_integer_prefixed(0x40, name.len() as u64, 5, &mut self.encoder_stream);
            self.encoder_stream.extend_from_slice(name.as_bytes());
            encode_string(value, false, &mut self.encoder_stream);
        }
        self.dynamic_table.add(name.to_string(), value.to_string());
        self.dynamic_table.insert_count() - 1
    }

    /// Encode a header list into a QPACK field section (prefix + field lines).
    pub fn encode_header_block(
        &mut self,
        headers: &[(String, String)],
    ) -> Result<Vec<u8>, NetError> {
        let mut lines = Vec::new();

        for (name, value) in headers {
            // Exact match in the static table: indexed field line, T=1.
            if let Some(idx) = QpackStaticTable::find_exact(name, value) {
                encode_integer_prefixed(0xC0, idx as u64, 6, &mut lines);
                continue;
            }

            // Chrome parity: dynamic table disabled -> literal, never indexed,
            // no insertion (Required Insert Count stays 0).
            if self.max_dynamic_table_size == 0 {
                if let Some(name_idx) = QpackStaticTable::find_name(name) {
                    // `01 N=1 T=1 NameIdx(4+)`.
                    encode_integer_prefixed(0x70, name_idx as u64, 4, &mut lines);
                } else {
                    // `001 N=1 H=0 NameLen(3+)`.
                    encode_integer_prefixed(0x30, name.len() as u64, 3, &mut lines);
                    lines.extend_from_slice(name.as_bytes());
                }
                encode_string(value, false, &mut lines);
                continue;
            }

            // Dynamic table enabled: reuse an existing entry when we can.
            let mut found = false;
            for i in 0..self.dynamic_table.len() {
                if let Some((n, v)) = self.dynamic_table.get_relative(i) {
                    if n.eq_ignore_ascii_case(name) && v.eq_ignore_ascii_case(value) {
                        let abs = self.dynamic_table.insert_count() - 1 - i as u64;
                        // Indexed, T=0: relative = Base - abs - 1 with
                        // Base = insert count after this section's inserts.
                        let relative = self.dynamic_table.insert_count() - abs - 1;
                        encode_integer_prefixed(0x80, relative, 6, &mut lines);
                        found = true;
                        break;
                    }
                }
            }
            if found {
                continue;
            }

            // Otherwise insert and reference the fresh entry (relative 0).
            let absolute = self.insert(name, value);
            let relative = self.dynamic_table.insert_count() - absolute - 1;
            encode_integer_prefixed(0x80, relative, 6, &mut lines);
        }

        // --- Field section prefix (RFC 9204 §4.5.1) -----------------------
        // Required Insert Count (wrapped), then Base = RIC (Delta Base 0).
        let ric = self.dynamic_table.insert_count();
        let encoded_ric = if ric == 0 {
            0
        } else if self.peer_max_entries == 0 {
            return Err(NetError::MalformedHttp(
                "QPACK: peer advertised no table capacity; cannot reference the dynamic table"
                    .into(),
            ));
        } else {
            (ric % (2 * self.peer_max_entries)) + 1
        };
        let mut out = Vec::new();
        encode_integer_prefixed(0x00, encoded_ric, 8, &mut out);
        encode_integer_prefixed(0x00, 0, 7, &mut out);
        out.extend_from_slice(&lines);
        Ok(out)
    }

    /// Encode a dynamic table size update instruction (for encoder->decoder signaling).
    pub fn encode_max_table_size(&self, size: usize) -> Vec<u8> {
        let mut out = Vec::new();
        // Encoder instruction: Set dynamic table capacity (001xxxxx with 5-bit prefix)
        encode_integer_prefixed(0x20, size as u64, 5, &mut out);
        out
    }
}

/// Encode integer with prefix bits packed into instruction byte per RFC 9204.
/// `instruction_type` contains the high bits (e.g., 0x80 for indexed, 0x40 for literal with name ref).
/// `prefix_bits` is the number of prefix bits available in the instruction byte (8, 7, 6, 5, 4 or 3).
fn encode_integer_prefixed(
    instruction_type: u8,
    mut value: u64,
    prefix_bits: u8,
    out: &mut Vec<u8>,
) {
    // prefix_bits may be 8 (the Required Insert Count uses the whole first
    // byte), so the mask must be computed in u64 to avoid a u8 shift overflow.
    let max_prefix: u64 = if prefix_bits >= 8 {
        0xff
    } else {
        (1u64 << prefix_bits) - 1
    };
    if value < max_prefix {
        out.push(instruction_type | value as u8);
        return;
    }
    out.push(instruction_type | max_prefix as u8);
    value -= max_prefix;
    while value >= 128 {
        out.push((value % 128) as u8 | 0x80);
        value /= 128;
    }
    out.push(value as u8);
}

/// Encode string literal (with optional Huffman - we use false for simplicity).
fn encode_string(s: &str, huffman: bool, out: &mut Vec<u8>) {
    let bytes = s.as_bytes();
    let len = bytes.len();
    let huffman_bit = if huffman { 0x80 } else { 0x00 };
    if len < 127 {
        out.push(huffman_bit | len as u8);
    } else {
        out.push(huffman_bit | 127);
        let mut remaining = len - 127;
        while remaining >= 128 {
            out.push((remaining % 128) as u8 | 0x80);
            remaining /= 128;
        }
        out.push(remaining as u8);
    }
    out.extend_from_slice(bytes);
}
/// Huffman decoding (RFC 9204 uses same codes as HPACK RFC 7541 Appendix B).
fn huffman_decode(data: &[u8]) -> Result<String, NetError> {
    let mut bits = BitReader::new(data);
    let mut result = Vec::new();

    // RFC 7541 §5.2: the trailing padding is the MSB prefix of the EOS symbol
    // (all 1s) and is STRICTLY less than 8 bits. A real final symbol may still
    // occupy the last bits (e.g. a 5-bit code + 2 padding bits = 7 remaining),
    // so the stop condition is "fewer than 8 bits remain AND they are all 1s",
    // not merely "fewer than 8 bits remain" (that drops trailing symbols).
    while bits.remaining() > 0 {
        if bits.remaining() < 8 && bits.remaining_all_ones() {
            break; // EOS padding
        }
        let sym = decode_huffman_symbol(&mut bits)?;
        if sym == 256 {
            // EOS
            break;
        }
        result.push(sym as u8);
    }

    String::from_utf8(result)
        .map_err(|_| NetError::MalformedHttp("Huffman decoded non-UTF8".into()))
}

struct BitReader<'a> {
    data: &'a [u8],
    byte_pos: usize,
    bit_pos: u8,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            byte_pos: 0,
            bit_pos: 0,
        }
    }

    /// True once every byte has been consumed. Kept as the readable companion
    /// of [`BitReader::remaining`]; `remaining() == 0` is what the decoder
    /// actually branches on.
    #[allow(dead_code)]
    fn is_empty(&self) -> bool {
        self.byte_pos >= self.data.len()
    }

    /// Bits left unread (including the current partial byte).
    fn remaining(&self) -> usize {
        if self.byte_pos >= self.data.len() {
            0
        } else {
            (self.data.len() - self.byte_pos - 1) * 8 + (8 - self.bit_pos as usize)
        }
    }

    /// True when every unread bit is 1 — i.e. the EOS padding prefix.
    fn remaining_all_ones(&self) -> bool {
        if self.byte_pos >= self.data.len() {
            return false;
        }
        let rest = &self.data[self.byte_pos..];
        let first = rest[0] & ((1u8 << (8 - self.bit_pos)) - 1);
        if first != (1u8 << (8 - self.bit_pos)) - 1 {
            return false;
        }
        rest[1..].iter().all(|b| *b == 0xFF)
    }

    fn read_bit(&mut self) -> Option<u8> {
        if self.byte_pos >= self.data.len() {
            return None;
        }
        let b = self.data[self.byte_pos];
        let bit = (b >> (7 - self.bit_pos)) & 1;
        self.bit_pos += 1;
        if self.bit_pos == 8 {
            self.bit_pos = 0;
            self.byte_pos += 1;
        }
        Some(bit)
    }
}

#[derive(Clone, Copy)]
struct HuffmanCode {
    bits: u32,
    len: u8,
    sym: u16,
}

fn build_huffman_table() -> [Option<HuffmanCode>; 257] {
    // RFC 7541 Appendix B / RFC 9204 §4.1.2: the canonical code lengths of all
    // 257 symbols (EOS is 30 bits). QPACK uses exactly the HPACK codes, so the
    // table is identical to the h2 one.
    const CODE_LENGTHS: [u8; 257] = [
        13, 23, 28, 28, 28, 28, 28, 28, 28, 24, 30, 28, 28, 30, 28, 28, 28, 28, 28, 28, 28, 28, 30,
        28, 28, 28, 28, 28, 28, 28, 28, 28, 6, 10, 10, 12, 13, 6, 8, 11, 10, 10, 8, 11, 8, 6, 6, 6,
        5, 5, 5, 6, 6, 6, 6, 6, 6, 6, 7, 8, 15, 6, 12, 10, 13, 6, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7,
        7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 8, 7, 8, 13, 19, 13, 14, 6, 15, 5, 6, 5, 6, 5, 6, 6, 6, 5,
        7, 7, 6, 6, 6, 5, 6, 7, 6, 5, 5, 6, 7, 7, 7, 7, 7, 15, 11, 14, 13, 28, 20, 22, 20, 20, 22,
        22, 22, 23, 22, 23, 23, 23, 23, 23, 24, 23, 24, 24, 22, 23, 24, 23, 23, 23, 23, 21, 22, 23,
        22, 23, 23, 24, 22, 21, 20, 22, 22, 23, 23, 21, 23, 22, 22, 24, 21, 22, 23, 23, 21, 21, 22,
        21, 23, 22, 23, 23, 20, 22, 22, 22, 23, 22, 22, 23, 26, 26, 20, 19, 22, 23, 22, 25, 26, 26,
        26, 27, 27, 26, 24, 25, 19, 21, 26, 27, 27, 26, 27, 24, 21, 21, 26, 26, 28, 27, 27, 27, 20,
        24, 20, 21, 22, 21, 21, 23, 22, 22, 25, 25, 24, 24, 26, 23, 26, 27, 26, 26, 27, 27, 27, 27,
        27, 28, 27, 27, 27, 27, 27, 26, 30,
    ];

    let mut codes = [0u32; 257];
    // Code lengths run up to 30 bits (EOS); size the canonical-code scratch
    // arrays accordingly.
    let mut bl_count = [0u32; 32];
    for &len in &CODE_LENGTHS {
        if len > 0 {
            bl_count[len as usize] += 1;
        }
    }
    let mut next_code = [0u32; 32];
    let mut code = 0u32;
    for bits in 1..=31 {
        code = (code + bl_count[bits - 1]) << 1;
        next_code[bits] = code;
    }
    for (sym, &len) in CODE_LENGTHS.iter().enumerate() {
        if len > 0 {
            codes[sym] = next_code[len as usize];
            next_code[len as usize] += 1;
        }
    }

    let mut table = [None; 257];
    for sym in 0..257 {
        let len = CODE_LENGTHS[sym];
        if len > 0 {
            table[sym] = Some(HuffmanCode {
                bits: codes[sym],
                len,
                sym: sym as u16,
            });
        }
    }
    table
}

static HUFFMAN_TABLE: std::sync::OnceLock<[Option<HuffmanCode>; 257]> = std::sync::OnceLock::new();

fn get_huffman_table() -> &'static [Option<HuffmanCode>; 257] {
    HUFFMAN_TABLE.get_or_init(build_huffman_table)
}

fn decode_huffman_symbol(reader: &mut BitReader) -> Result<u16, NetError> {
    let table = get_huffman_table();
    let mut code = 0u32;
    // Codes are up to 30 bits long (EOS), so the search must not stop at 15.
    for len in 1..=30 {
        let bit = reader
            .read_bit()
            .ok_or(NetError::MalformedHttp("Huffman: unexpected EOF".into()))?;
        code = (code << 1) | (bit as u32);
        for sym in 0..257 {
            if let Some(hc) = table[sym] {
                if hc.len == len && hc.bits == code {
                    return Ok(hc.sym);
                }
            }
        }
    }
    Err(NetError::MalformedHttp("Huffman: no matching code".into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    // RFC 7541 §5.2 / RFC 9204 §4.1.2: the Huffman code for `a` (sym 97) is
    // `00011`; padded with the EOS prefix (all 1s) to a byte boundary that is
    // `00011111` = 0x1f. These vectors pin the table itself — a corrupted
    // code-length table decodes garbage or fails outright, which is exactly
    // the bug that made every real H3 response undecodable.
    #[test]
    fn huffman_decodes_known_vectors() {
        assert_eq!(huffman_decode(&[0x1f]).unwrap(), "a");
        // `aa` = 00011 00011, padded to 16 bits.
        assert_eq!(huffman_decode(&[0x18, 0xff]).unwrap(), "aa");
        // `0` (sym 48) is `00000` -> 00000111 = 0x07.
        assert_eq!(huffman_decode(&[0x07]).unwrap(), "0");
        // `content` = c(00100) o(00111) n(101010) t(01001) e(00101)
        //             n(101010) t(01001) + 3 EOS padding bits.
        assert_eq!(
            huffman_decode(&[0x21, 0xea, 0x49, 0x6a, 0x4f]).unwrap(),
            "content"
        );
        // Truncated input errors instead of panicking or looping.
        assert!(huffman_decode(&[0x00, 0x00]).is_err());
    }

    #[test]
    fn static_table_lookup() {
        // Indices are RFC 9204 Appendix A (0-based).
        assert_eq!(QpackStaticTable::get(0), Some((":authority", "")));
        assert_eq!(QpackStaticTable::get(1), Some((":path", "/")));
        assert_eq!(QpackStaticTable::get(17), Some((":method", "GET")));
        assert_eq!(QpackStaticTable::get(23), Some((":scheme", "https")));
        assert_eq!(QpackStaticTable::get(25), Some((":status", "200")));
        assert_eq!(QpackStaticTable::get(95), Some(("user-agent", "")));
        assert_eq!(
            QpackStaticTable::get(98),
            Some(("x-frame-options", "sameorigin"))
        );
        assert_eq!(QpackStaticTable::get(99), None);
    }

    #[test]
    fn static_table_find_exact() {
        assert_eq!(QpackStaticTable::find_exact(":method", "GET"), Some(17));
        assert_eq!(QpackStaticTable::find_exact(":status", "200"), Some(25));
        assert_eq!(QpackStaticTable::find_exact("custom", "value"), None);
        assert_eq!(QpackStaticTable::find_name("user-agent"), Some(95));
    }

    #[test]
    fn dynamic_table_add_get() {
        let mut dt = QpackHeaderTable::new(1000);
        dt.add("custom-header".into(), "custom-value".into());
        assert_eq!(dt.len(), 1);
        assert_eq!(dt.get_relative(0), Some(("custom-header", "custom-value")));
        assert_eq!(dt.insert_count(), 1);

        dt.add("another".into(), "value2".into());
        assert_eq!(dt.get_relative(0), Some(("another", "value2")));
        assert_eq!(dt.get_relative(1), Some(("custom-header", "custom-value")));
        assert_eq!(dt.insert_count(), 2);
    }

    #[test]
    fn dynamic_table_eviction() {
        let mut dt = QpackHeaderTable::new(100);
        dt.add("a".into(), "x".repeat(50));
        dt.add("b".into(), "y".repeat(50));
        assert_eq!(dt.len(), 1);
        let expected: String = "y".repeat(50);
        assert_eq!(dt.get_relative(0), Some(("b", expected.as_str())));
    }

    #[test]
    fn integer_encoding() {
        let mut buf = Vec::new();
        encode_integer_prefixed(0, 10, 7, &mut buf);
        assert_eq!(buf, vec![10]);

        buf.clear();
        encode_integer_prefixed(0, 1337, 7, &mut buf);
        assert_eq!(buf[0], 0x7F);
        assert_eq!(buf[1], 0xBA);
        assert_eq!(buf[2], 0x09);
    }

    #[test]
    fn integer_decoding() {
        let decoder = QpackDecoder::new(4096);
        assert_eq!(decoder.decode_integer(10, 7, &[]).unwrap(), (10, 0));
        assert_eq!(
            decoder.decode_integer(0x7F, 7, &[0xBA, 0x09]).unwrap(),
            (1337, 2)
        );
    }

    #[test]
    fn encode_decode_roundtrip_simple() {
        let mut encoder = QpackEncoder::new(4096);
        encoder.set_peer_max_table_capacity(4096);
        let headers = vec![
            (":method".into(), "GET".into()),
            (":path".into(), "/".into()),
            (":scheme".into(), "https".into()),
            (":authority".into(), "example.com".into()),
        ];
        let encoded = encoder.encode_header_block(&headers).unwrap();
        let mut decoder = QpackDecoder::new(4096);
        // The encoder inserted into its dynamic table; the decoder only sees
        // those entries via the encoder stream.
        let instructions = encoder.take_encoder_stream();
        assert!(
            !instructions.is_empty(),
            "dynamic-table encoder must emit instructions"
        );
        decoder.process_encoder_stream(&instructions).unwrap();
        let (decoded, _) = decoder.decode_header_block(&encoded, 1).unwrap();
        assert_eq!(decoded, headers);
    }

    #[test]
    fn dynamic_table_indexing() {
        let mut encoder = QpackEncoder::new(4096);
        encoder.set_peer_max_table_capacity(4096);
        let headers1 = vec![
            (":method".into(), "GET".into()),
            (":path".into(), "/".into()),
            ("custom-header".into(), "custom-value".into()),
        ];
        let encoded_headers1 = encoder.encode_header_block(&headers1).unwrap();

        let headers2 = vec![
            (":method".into(), "GET".into()),
            ("custom-header".into(), "custom-value".into()),
        ];
        let encoded_headers2 = encoder.encode_header_block(&headers2).unwrap();

        let mut decoder = QpackDecoder::new(4096);
        decoder
            .process_encoder_stream(&encoder.take_encoder_stream())
            .unwrap();
        let _ = decoder.decode_header_block(&encoded_headers1, 1).unwrap();
        let (decoded, _) = decoder.decode_header_block(&encoded_headers2, 3).unwrap();
        assert_eq!(decoded, headers2);
    }

    #[test]
    fn static_only_encoder_matches_rfc9204_wire_format() {
        // Chrome-parity client: capacity 0 -> prefix `00 00` then field lines.
        let mut encoder = QpackEncoder::new(0);
        let headers = vec![
            (":method".into(), "GET".into()),
            (":path".into(), "/".into()),
            ("user-agent".into(), "chrome".into()),
        ];
        let encoded = encoder.encode_header_block(&headers).unwrap();
        assert_eq!(
            encoded,
            vec![
                0x00, 0x00, // Required Insert Count 0, Base 0
                0xD1, // indexed, T=1, static index 17 (:method GET)
                0xC1, // indexed, T=1, static index 1 (:path /)
                // literal, N=1, T=1, static name index 95 (user-agent):
                // 4-bit prefix 95 -> 0x7f 0x50 (95 - 15 = 80)
                0x7f, 0x50, 0x06, b'c', b'h', b'r', b'o', b'm', b'e',
            ]
        );
        // No dynamic-table instructions are ever produced.
        assert!(encoder.take_encoder_stream().is_empty());
    }

    #[test]
    fn decodes_rfc9204_appendix_b1_example() {
        // RFC 9204 Appendix B.1: `00 00` prefix + literal with static name
        // reference (index 1 = ":path"), value "/index.html".
        let block = [
            0x00, 0x00, 0x51, 0x0b, b'/', b'i', b'n', b'd', b'e', b'x', b'.', b'h', b't', b'm',
            b'l',
        ];
        let mut decoder = QpackDecoder::new(0);
        let (decoded, blocked) = decoder.decode_header_block(&block, 0).unwrap();
        assert!(blocked.is_none());
        assert_eq!(
            decoded,
            vec![(":path".to_string(), "/index.html".to_string())]
        );
    }

    #[test]
    fn decodes_rfc9204_appendix_b2_dynamic_example() {
        // RFC 9204 Appendix B.2: capacity 220, two inserts on the encoder
        // stream, then a field section with Required Insert Count 2 that
        // references both entries with post-base indices.
        let mut decoder = QpackDecoder::new(4096);
        decoder
            .process_encoder_stream(&[
                0x3f, 0xbd, 0x01, // Set Dynamic Table Capacity = 220
                0xc0, 0x0f, b'w', b'w', b'w', b'.', b'e', b'x', b'a', b'm', b'p', b'l', b'e', b'.',
                b'c', b'o', b'm', // insert (:authority, www.example.com)
                0xc1, 0x0c, b'/', b's', b'a', b'm', b'p', b'l', b'e', b'/', b'p', b'a', b't',
                b'h',
                // insert (:path, /sample/path)
            ])
            .unwrap();
        // `03 81` = Required Insert Count 2, Base 0; `10`/`11` = post-base 0/1.
        let (decoded, blocked) = decoder
            .decode_header_block(&[0x03, 0x81, 0x10, 0x11], 4)
            .unwrap();
        assert!(blocked.is_none());
        assert_eq!(
            decoded,
            vec![
                (":authority".to_string(), "www.example.com".to_string()),
                (":path".to_string(), "/sample/path".to_string()),
            ]
        );
    }

    #[test]
    fn blocked_field_section_reports_required_insert_count() {
        // A section that references a dynamic entry the decoder has not seen
        // yet must report the Required Insert Count instead of failing.
        let mut decoder = QpackDecoder::new(4096);
        // RIC 1 (encoded 2), Base 0, then indexed T=0 relative 0.
        let (decoded, blocked) = decoder.decode_header_block(&[0x02, 0x00, 0x80], 4).unwrap();
        assert!(decoded.is_empty());
        assert_eq!(blocked, Some(1));
        assert_eq!(decoder.dynamic_table_updated(), Vec::<u64>::new());
    }

    #[test]
    fn decoder_instructions_roundtrip() {
        let decoder = QpackDecoder::new(0);
        assert_eq!(decoder.encode_section_ack(4), vec![0x84]);
        assert_eq!(decoder.encode_stream_cancellation(4), vec![0x44]);
        assert_eq!(decoder.encode_insert_count_increment(1), vec![0x01]);
        assert_eq!(
            QpackEncoder::new(0).encode_max_table_size(220),
            vec![0x3f, 0xbd, 0x01]
        );
    }
}
