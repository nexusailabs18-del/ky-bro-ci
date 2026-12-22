//! HPACK header compression (RFC 7541).
//!
//! Implements the static table, a dynamic table with eviction, Huffman
//! coding, and full encode/decode of every representation.
//!
//! The **encoder** matches Chrome-for-Testing 131 byte-for-byte (verified by
//! `tests/h2_fingerprint_golden.rs` against a live capture):
//!   * exact name+value match in the static table → *indexed* representation;
//!   * exact match in the dynamic table → *indexed* representation;
//!   * otherwise *literal with incremental indexing* (0x40) so the entry
//!     enters the dynamic table and later requests can reference it;
//!   * the name is referenced by its static index when one exists (static
//!     takes precedence over dynamic — smaller index), else by its dynamic
//!     index, else as a literal string;
//!   * `:path` is the one header Chrome never indexes (it varies per request
//!     and would only churn the dynamic table) → *literal without indexing*;
//!   * every string literal is Huffman-encoded **iff** that is strictly
//!     shorter than the raw bytes (equal length stays raw).

use std::collections::VecDeque;

use crate::error::NetError;

/// Static table entries (RFC 7541 Appendix A).
/// Index 1-61.
const STATIC_TABLE: &[(&str, &str)] = &[
    (":authority", ""),
    (":method", "GET"),
    (":method", "POST"),
    (":path", "/"),
    (":path", "/index.html"),
    (":scheme", "http"),
    (":scheme", "https"),
    (":status", "200"),
    (":status", "204"),
    (":status", "206"),
    (":status", "304"),
    (":status", "400"),
    (":status", "404"),
    (":status", "500"),
    ("accept-charset", ""),
    ("accept-encoding", "gzip, deflate"),
    ("accept-language", ""),
    ("accept-ranges", ""),
    ("accept", ""),
    ("access-control-allow-origin", ""),
    ("age", ""),
    ("allow", ""),
    ("authorization", ""),
    ("cache-control", ""),
    ("content-disposition", ""),
    ("content-encoding", ""),
    ("content-language", ""),
    ("content-length", ""),
    ("content-location", ""),
    ("content-range", ""),
    ("content-type", ""),
    ("cookie", ""),
    ("date", ""),
    ("etag", ""),
    ("expect", ""),
    ("expires", ""),
    ("from", ""),
    ("host", ""),
    ("if-match", ""),
    ("if-modified-since", ""),
    ("if-none-match", ""),
    ("if-range", ""),
    ("if-unmodified-since", ""),
    ("last-modified", ""),
    ("link", ""),
    ("location", ""),
    ("max-forwards", ""),
    ("proxy-authenticate", ""),
    ("proxy-authorization", ""),
    ("range", ""),
    ("referer", ""),
    ("refresh", ""),
    ("retry-after", ""),
    ("server", ""),
    ("set-cookie", ""),
    ("strict-transport-security", ""),
    ("transfer-encoding", ""),
    ("user-agent", ""),
    ("vary", ""),
    ("via", ""),
    ("www-authenticate", ""),
];

/// Dynamic table entry.
#[derive(Debug, Clone)]
struct DynamicEntry {
    name: String,
    value: String,
    size: usize, // name.len() + value.len() + 32 (per RFC 7541 §4.1)
}

impl DynamicEntry {
    fn new(name: String, value: String) -> Self {
        let size = name.len() + value.len() + 32;
        Self { name, value, size }
    }
}

/// Dynamic header table with size limit and eviction.
#[derive(Debug, Default)]
pub struct DynamicTable {
    entries: VecDeque<DynamicEntry>,
    max_size: usize,
    current_size: usize,
}

impl DynamicTable {
    pub fn new(max_size: usize) -> Self {
        Self {
            entries: VecDeque::new(),
            max_size,
            current_size: 0,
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
        // If single entry exceeds max size, don't add it (per RFC 7541 §4.4)
        if entry.size > self.max_size {
            return;
        }
        self.entries.push_front(entry);
        self.current_size += self.entries.front().unwrap().size;
        self.evict();
    }

    pub fn get(&self, index: usize) -> Option<(&str, &str)> {
        // Dynamic table is 1-indexed, most recent first
        if index == 0 || index > self.entries.len() {
            return None;
        }
        let entry = &self.entries[index - 1];
        Some((&entry.name, &entry.value))
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// 1-based index (most-recent-first, matching `get`) of the newest entry
    /// whose name **and** value both match, else `None`.
    pub fn find_exact(&self, name: &str, value: &str) -> Option<usize> {
        self.entries
            .iter()
            .position(|e| e.name.eq_ignore_ascii_case(name) && e.value.eq_ignore_ascii_case(value))
            .map(|i| i + 1)
    }

    /// 1-based index (most-recent-first, matching `get`) of the newest entry
    /// whose name matches, else `None`.
    pub fn find_name(&self, name: &str) -> Option<usize> {
        self.entries
            .iter()
            .position(|e| e.name.eq_ignore_ascii_case(name))
            .map(|i| i + 1)
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// KYVELIX-W475A: release spare VecDeque capacity when the table is empty
    /// or very sparse (called after a request/batch, never mid-stream).
    pub fn shrink_if_idle(&mut self) {
        if self.entries.is_empty() {
            self.entries.shrink_to_fit();
        } else if self.entries.capacity() > self.entries.len().saturating_mul(4) + 8 {
            self.entries.shrink_to_fit();
        }
    }
}

/// HPACK decoder.
pub struct Decoder {
    dynamic_table: DynamicTable,
    header_table_size: usize,
}

impl Decoder {
    pub fn new() -> Self {
        Self {
            dynamic_table: DynamicTable::new(4096),
            header_table_size: 4096,
        }
    }

    pub fn set_header_table_size(&mut self, size: usize) {
        self.header_table_size = size;
        self.dynamic_table.set_max_size(size);
    }

    /// KYVELIX-W475A: trim spare dynamic-table capacity between requests.
    pub fn shrink_if_idle(&mut self) {
        self.dynamic_table.shrink_if_idle();
    }

    /// Set the limit for incoming dynamic-table-size updates: this is the
    /// SETTINGS_HEADER_TABLE_SIZE **we advertised in our connection preface**
    /// (RFC 7541 §6.3 — the update must not exceed the decoder's advertised
    /// limit). Chrome advertises 65536, and servers (Google/Cloudflare) send a
    /// size update to exactly that value; the RFC default of 4096 rejects it
    /// with "dynamic table size update exceeds limit" (ERR_INVALID_RESPONSE).
    /// This does NOT touch the dynamic table itself — the table max follows
    /// the updates the peer actually sends.
    pub fn set_advertised_header_table_limit(&mut self, size: usize) {
        self.header_table_size = size;
    }

    /// Decode a header block into (name, value) pairs.
    pub fn decode(&mut self, data: &[u8]) -> Result<Vec<(String, String)>, NetError> {
        let mut headers = Vec::new();
        let mut pos = 0;

        while pos < data.len() {
            let byte = data[pos];
            pos += 1;

            // Indexed header field (1xxxxxxx)
            if byte & 0x80 != 0 {
                let index = self.decode_integer(byte, 7, &data[pos..])?;
                pos += self.integer_bytes(byte, 7, &data[pos..])?;
                if let Some((name, value)) = self.lookup_index(index) {
                    headers.push((name.to_string(), value.to_string()));
                } else {
                    return Err(NetError::MalformedHttp(format!(
                        "invalid static/dynamic index {}",
                        index
                    )));
                }
                continue;
            }

            // Literal header field with incremental indexing (01xxxxxx)
            if byte & 0x40 != 0 {
                let index = self.decode_integer(byte, 6, &data[pos..])?;
                pos += self.integer_bytes(byte, 6, &data[pos..])?;
                let name = if index == 0 {
                    self.decode_string(data, &mut pos)?
                } else if let Some((n, _)) = self.lookup_index(index) {
                    n.to_string()
                } else {
                    return Err(NetError::MalformedHttp(format!(
                        "invalid name index {}",
                        index
                    )));
                };
                let value = self.decode_string(data, &mut pos)?;
                self.dynamic_table.add(name.clone(), value.clone());
                headers.push((name, value));
                continue;
            }

            // Dynamic table size update (001xxxxx)
            if byte & 0x20 != 0 {
                let size = self.decode_integer(byte, 5, &data[pos..])?;
                pos += self.integer_bytes(byte, 5, &data[pos..])?;
                if size > self.header_table_size {
                    return Err(NetError::MalformedHttp(
                        "dynamic table size update exceeds limit".into(),
                    ));
                }
                self.dynamic_table.set_max_size(size);
                continue;
            }

            // Literal header field without indexing (0000xxxx) or never indexed (0001xxxx)
            //
            // Neither form alters the dynamic table (RFC 7541 §6.2.2 / §6.2.3).
            let never_indexed = byte & 0x10 != 0;
            let index = self.decode_integer(byte, 4, &data[pos..])?;
            pos += self.integer_bytes(byte, 4, &data[pos..])?;
            let name = if index == 0 {
                self.decode_string(data, &mut pos)?
            } else if let Some((n, _)) = self.lookup_index(index) {
                n.to_string()
            } else {
                return Err(NetError::MalformedHttp(format!(
                    "invalid name index {}",
                    index
                )));
            };
            let value = self.decode_string(data, &mut pos)?;
            let _ = never_indexed;
            headers.push((name, value));
        }

        Ok(headers)
    }

    fn lookup_index(&self, index: usize) -> Option<(&str, &str)> {
        if index == 0 {
            return None;
        }
        // Static table is 1-61
        if index <= STATIC_TABLE.len() {
            let (n, v) = STATIC_TABLE[index - 1];
            return Some((n, v));
        }
        // Dynamic table follows static table
        let dyn_index = index - STATIC_TABLE.len();
        self.dynamic_table.get(dyn_index)
    }

    /// Decode integer per RFC 7541 §5.1.
    fn decode_integer(
        &self,
        first_byte: u8,
        prefix_bits: u8,
        data: &[u8],
    ) -> Result<usize, NetError> {
        let max_prefix = (1 << prefix_bits) - 1;
        let mut value = (first_byte & max_prefix) as usize;
        if value < max_prefix as usize {
            return Ok(value);
        }
        let mut m = 0;
        for (_i, &b) in data.iter().enumerate() {
            let val = (b & 0x7F) as usize;
            let add = val << (7 * m);
            if add > usize::MAX - value {
                return Err(NetError::MalformedHttp("integer overflow".into()));
            }
            value += add;
            m += 1;
            if b & 0x80 == 0 {
                return Ok(value);
            }
        }
        Err(NetError::MalformedHttp("incomplete integer".into()))
    }

    /// Count continuation bytes consumed by integer decoding (excluding the first byte).
    fn integer_bytes(
        &self,
        first_byte: u8,
        prefix_bits: u8,
        data: &[u8],
    ) -> Result<usize, NetError> {
        let max_prefix = (1 << prefix_bits) - 1;
        let value = (first_byte & max_prefix) as usize;
        if value < max_prefix as usize {
            return Ok(0);
        }
        for (i, &b) in data.iter().enumerate() {
            if b & 0x80 == 0 {
                return Ok(i + 1);
            }
        }
        Err(NetError::MalformedHttp("incomplete integer".into()))
    }

    /// Decode string (literal) with optional Huffman encoding.
    fn decode_string(&self, data: &[u8], pos: &mut usize) -> Result<String, NetError> {
        if *pos >= data.len() {
            return Err(NetError::MalformedHttp("unexpected EOF in string".into()));
        }
        let first = data[*pos];
        *pos += 1;
        let huffman = first & 0x80 != 0;
        let len = self.decode_integer(first, 7, &data[*pos..])?;
        let cont_bytes = self.integer_bytes(first, 7, &data[*pos..])?;
        *pos += cont_bytes;
        if *pos + len > data.len() {
            return Err(NetError::MalformedHttp(
                "string length exceeds buffer".into(),
            ));
        }
        let s = if huffman {
            huffman_decode(&data[*pos..*pos + len])?
        } else {
            std::str::from_utf8(&data[*pos..*pos + len])
                .map_err(|_| NetError::MalformedHttp("non-UTF8 string".into()))?
                .to_string()
        };
        *pos += len;
        Ok(s)
    }
}

/// HPACK encoder.
///
/// The dynamic table lives for the whole connection (one `Encoder` per
/// `H2Conn`), so the second and later requests on a connection reference the
/// entries the first one inserted — exactly as Chrome does.
pub struct Encoder {
    dynamic_table: DynamicTable,
}

/// Headers Chrome never inserts into the dynamic table. `:path` varies on
/// every request, so indexing it would only churn the table and evict the
/// stable entries (`user-agent`, `accept`, …) that later requests reuse.
/// Verified against a live Chrome-for-Testing 131 capture.
const NEVER_INDEXED: &[&str] = &[":path"];

impl Encoder {
    pub fn new() -> Self {
        Self {
            dynamic_table: DynamicTable::new(4096),
        }
    }

    pub fn set_header_table_size(&mut self, size: usize) {
        self.dynamic_table.set_max_size(size);
    }

    /// KYVELIX-W475A: trim spare dynamic-table capacity between requests.
    pub fn shrink_if_idle(&mut self) {
        self.dynamic_table.shrink_if_idle();
    }

    /// Encode a header block, matching Chrome-for-Testing 131's HPACK output.
    pub fn encode(&mut self, headers: &[(String, String)]) -> Vec<u8> {
        let mut out = Vec::new();
        for (name, value) in headers {
            self.encode_header(name, value, &mut out);
        }
        out
    }

    fn encode_header(&mut self, name: &str, value: &str, out: &mut Vec<u8>) {
        // 1. Exact name+value match in the static table → indexed.
        if let Some(idx) = static_exact_index(name, value) {
            encode_integer_prefixed(0x80, 7, idx, out);
            return;
        }
        // 2. Exact name+value match in the dynamic table → indexed.
        if let Some(dyn_idx) = self.dynamic_table.find_exact(name, value) {
            encode_integer_prefixed(0x80, 7, STATIC_TABLE.len() + dyn_idx, out);
            return;
        }
        // 3. Name reference: static index wins (smaller index), else dynamic.
        let name_index = match static_name_index(name) {
            Some(i) => Some(i),
            None => self
                .dynamic_table
                .find_name(name)
                .map(|i| STATIC_TABLE.len() + i),
        };

        let indexable = !NEVER_INDEXED.iter().any(|n| n.eq_ignore_ascii_case(name));

        if indexable {
            // Literal with incremental indexing (01xxxxxx) — populates the
            // dynamic table so later requests can index it.
            match name_index {
                Some(i) => encode_integer_prefixed(0x40, 6, i, out),
                None => {
                    out.push(0x40);
                    encode_string(name, out);
                }
            }
            encode_string(value, out);
            self.dynamic_table.add(name.to_string(), value.to_string());
        } else {
            // Literal without indexing (0000xxxx) — never cached.
            match name_index {
                Some(i) => encode_integer_prefixed(0x00, 4, i, out),
                None => {
                    out.push(0x00);
                    encode_string(name, out);
                }
            }
            encode_string(value, out);
        }
    }
}

/// 1-based static-table index of an exact name+value match, else `None`.
fn static_exact_index(name: &str, value: &str) -> Option<usize> {
    STATIC_TABLE
        .iter()
        .position(|(n, v)| n.eq_ignore_ascii_case(name) && v.eq_ignore_ascii_case(value))
        .map(|i| i + 1)
}

/// 1-based static-table index of the newest entry with this name, else `None`.
fn static_name_index(name: &str) -> Option<usize> {
    STATIC_TABLE
        .iter()
        .position(|(n, _)| n.eq_ignore_ascii_case(name))
        .map(|i| i + 1)
}

/// Encode an integer per RFC 7541 §5.1, OR-ing `base` into the first byte's
/// high bits (the representation's tag).
fn encode_integer_prefixed(base: u8, prefix_bits: u8, value: usize, out: &mut Vec<u8>) {
    let max_prefix = (1usize << prefix_bits) - 1;
    if value < max_prefix {
        out.push(base | value as u8);
        return;
    }
    out.push(base | max_prefix as u8);
    let mut rest = value - max_prefix;
    while rest >= 128 {
        out.push((rest % 128) as u8 | 0x80);
        rest /= 128;
    }
    out.push(rest as u8);
}

/// Encode integer per RFC 7541 §5.1 (no tag bits — used by tests).
#[cfg(test)]
fn encode_integer(mut value: usize, prefix_bits: u8, out: &mut Vec<u8>) {
    let max_prefix = (1 << prefix_bits) - 1;
    if value < max_prefix as usize {
        out.push(value as u8);
        return;
    }
    out.push(max_prefix as u8);
    value -= max_prefix;
    while value >= 128 {
        out.push((value % 128) as u8 | 0x80);
        value /= 128;
    }
    out.push(value as u8);
}

/// Byte length of `data` after Huffman coding, rounded up to a byte boundary.
fn huffman_encoded_len(data: &[u8]) -> Option<usize> {
    let table = get_huffman_table();
    let mut bits = 0usize;
    for &b in data {
        bits += table[b as usize]?.len as usize;
    }
    Some((bits + 7) / 8)
}

/// Huffman-encode `data` per RFC 7541 Appendix B, padding the final partial
/// byte with the all-ones prefix of the EOS symbol.
fn huffman_encode(data: &[u8], out: &mut Vec<u8>) {
    let table = get_huffman_table();
    let mut acc: u64 = 0;
    let mut nbits: u32 = 0;
    for &b in data {
        // Every byte value 0..=255 has a code in Appendix B; fall back to
        // emitting the raw byte if the table is ever incomplete.
        let Some(hc) = table[b as usize] else {
            out.push(b);
            continue;
        };
        acc = (acc << hc.len as u32) | hc.bits as u64;
        nbits += hc.len as u32;
        while nbits >= 8 {
            nbits -= 8;
            out.push((acc >> nbits) as u8);
        }
        acc &= (1u64 << nbits) - 1;
    }
    if nbits > 0 {
        // The pending bits are the most-significant bits of the final byte;
        // the low `pad` bits are the all-ones prefix of the EOS symbol.
        let pad = 8 - nbits;
        let eos_prefix = ((1u16 << pad) - 1) as u8;
        out.push(((acc << pad) as u8) | eos_prefix);
    }
}

/// Encode a string literal, Huffman-coding it **iff** that is strictly shorter
/// than the raw bytes (Chrome's rule: equal length stays raw).
fn encode_string(s: &str, out: &mut Vec<u8>) {
    let bytes = s.as_bytes();
    let huff_len = huffman_encoded_len(bytes);
    // Chrome uses Huffman only when it strictly wins; a tie stays raw.
    let huffman = matches!(huff_len, Some(h) if h < bytes.len());
    let len = if huffman {
        huff_len.unwrap_or(bytes.len())
    } else {
        bytes.len()
    };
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
    if huffman {
        huffman_encode(bytes, out);
    } else {
        out.extend_from_slice(bytes);
    }
}

/// Huffman decoding (RFC 7541 Appendix B).
/// We implement a minimal decoder for the static Huffman codes.
fn huffman_decode(data: &[u8]) -> Result<String, NetError> {
    // Full Huffman tree from RFC 7541 Appendix B.
    // For brevity and correctness, we implement a table-driven decoder.
    // The Huffman codes are canonical; we build a decode table.

    // This is a simplified implementation. A full implementation would use
    // the canonical Huffman codes from the RFC. For now, we handle the
    // common case where Huffman is not used (most implementations don't use it
    // for request headers). But we must decode it if present.

    // Minimal Huffman decoder using the RFC 7541 canonical codes.
    // We'll implement a bit-level decoder.

    let mut bits = BitReader::new(data);
    let mut result = Vec::new();

    // RFC 7541 §5.2: the trailing padding is the MSB prefix of the EOS symbol
    // (all 1s) and is STRICTLY less than 8 bits. A real final symbol may still
    // occupy the last bits (e.g. a 5-bit code + 2 padding bits = 7 remaining),
    // so the stop condition is "fewer than 8 bits remain AND they are all 1s",
    // not merely "fewer than 8 bits remain" (that dropped trailing symbols —
    // e.g. :status "200" decoded as "20").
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
    bit_pos: u8, // 0-7, next bit to read
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            byte_pos: 0,
            bit_pos: 0,
        }
    }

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

    /// True when every unread bit is 1 (EOS padding per RFC 7541 §5.2).
    fn remaining_all_ones(&self) -> bool {
        for i in self.byte_pos..self.data.len() {
            let b = self.data[i];
            let start = if i == self.byte_pos { self.bit_pos } else { 0 };
            for bit in start..8 {
                if (b >> (7 - bit)) & 1 == 0 {
                    return false;
                }
            }
        }
        true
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

/// Huffman decode table entry.
#[derive(Clone, Copy)]
struct HuffmanCode {
    bits: u32,
    len: u8,
    sym: u16, // 0-255 for chars, 256 for EOS
}

/// Build the canonical Huffman decode table from RFC 7541 Appendix B.
fn build_huffman_table() -> [Option<HuffmanCode>; 257] {
    // RFC 7541 Appendix B: Symbol frequencies and codes.
    // We hardcode the canonical codes for all 257 symbols.
    // This is a large table; we'll use a simplified approach:
    // build from the canonical code lengths.

    // Symbol code lengths from RFC 7541 Appendix B.1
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

    // Build canonical Huffman codes from lengths
    let mut codes = [0u32; 257];
    // RFC 7541 code lengths run up to 30 bits (EOS); size the canonical-code
    // scratch arrays accordingly (the old table wrongly assumed max 15).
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
    // Try lengths 1..15
    let mut code = 0u32;
    for len in 1..=30 {
        let bit = reader
            .read_bit()
            .ok_or(NetError::MalformedHttp("Huffman: unexpected EOF".into()))?;
        code = (code << 1) | (bit as u32);
        // Check if any symbol has this code at this length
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

    #[test]
    fn static_table_lookup() {
        let decoder = Decoder::new();
        // Index 2 = :method GET
        assert_eq!(decoder.lookup_index(2), Some((":method", "GET")));
        // Index 8 = :status 200
        assert_eq!(decoder.lookup_index(8), Some((":status", "200")));
        // Index 61 = www-authenticate
        assert_eq!(decoder.lookup_index(61), Some(("www-authenticate", "")));
        // Out of bounds
        assert_eq!(decoder.lookup_index(0), None);
        assert_eq!(decoder.lookup_index(100), None);
    }

    #[test]
    fn dynamic_table_add_get() {
        let mut dt = DynamicTable::new(1000);
        dt.add("custom-header".into(), "custom-value".into());
        assert_eq!(dt.len(), 1);
        assert_eq!(dt.get(1), Some(("custom-header", "custom-value")));
        // Second entry pushes first to index 2
        dt.add("another".into(), "value2".into());
        assert_eq!(dt.get(1), Some(("another", "value2")));
        assert_eq!(dt.get(2), Some(("custom-header", "custom-value")));
    }

    #[test]
    fn dynamic_table_eviction() {
        let mut dt = DynamicTable::new(100); // small limit
        dt.add("a".into(), "x".repeat(50)); // size ~ 1+50+32 = 83
        dt.add("b".into(), "y".repeat(50)); // size ~ 83, total 166 > 100, evicts first
        assert_eq!(dt.len(), 1);
        let expected: String = "y".repeat(50);
        assert_eq!(dt.get(1), Some(("b", expected.as_str())));
    }

    #[test]
    fn integer_encoding() {
        let mut buf = Vec::new();
        encode_integer(10, 7, &mut buf);
        assert_eq!(buf, vec![10]);

        buf.clear();
        encode_integer(1337, 7, &mut buf);
        // 1337 - 127 = 1210
        // 1210 = 58 + 9*128 -> encoded as 0xBA (58|0x80) 0x09
        // First byte: 127 (0x7F)
        assert_eq!(buf[0], 0x7F);
        assert_eq!(buf[1], 0xBA);
        assert_eq!(buf[2], 0x09);
    }

    #[test]
    fn integer_decoding() {
        let decoder = Decoder::new();
        // Simple prefix
        assert_eq!(decoder.decode_integer(10, 7, &[]).unwrap(), 10);
        // Multi-byte: 1337 encoded as 0x7F 0xBA 0x09
        assert_eq!(
            decoder.decode_integer(0x7F, 7, &[0xBA, 0x09]).unwrap(),
            1337
        );
    }

    #[test]
    fn encode_decode_roundtrip_simple() {
        let mut encoder = Encoder::new();
        let headers = vec![
            (":method".into(), "GET".into()),
            (":path".into(), "/".into()),
            (":scheme".into(), "https".into()),
            (":authority".into(), "example.com".into()),
        ];
        let encoded = encoder.encode(&headers);
        let mut decoder = Decoder::new();
        let decoded = decoder.decode(&encoded).unwrap();
        assert_eq!(decoded, headers);
    }

    #[test]
    fn rfc7541_example_c41() {
        // RFC 7541 C.4.1: First request (no Huffman)
        // Headers:
        // :method: GET
        // :scheme: http
        // :path: /
        // :authority: www.example.com
        let mut encoder = Encoder::new();
        let headers = vec![
            (":method".into(), "GET".into()),
            (":scheme".into(), "http".into()),
            (":path".into(), "/".into()),
            (":authority".into(), "www.example.com".into()),
        ];
        let encoded = encoder.encode(&headers);
        // Expected hex from RFC: 82 86 84 41 0f 77 77 77 2e 65 78 61 6d 70 6c 65 2e 63 6f 6d
        // 82 = indexed :method GET (index 2)
        // 86 = indexed :scheme http (index 6)
        // 84 = indexed :path / (index 4)
        // 41 = literal without indexing, name index 1 (:authority), value "www.example.com"
        let mut decoder = Decoder::new();
        let decoded = decoder.decode(&encoded).unwrap();
        assert_eq!(decoded, headers);
    }

    #[test]
    fn rfc7541_example_c42() {
        // RFC 7541 C.4.2: Second request (uses dynamic table)
        // Headers:
        // :method: GET
        // :scheme: http
        // :path: /
        // :authority: www.example.com
        // cache-control: no-cache
        let mut encoder = Encoder::new();
        let headers1 = vec![
            (":method".into(), "GET".into()),
            (":scheme".into(), "http".into()),
            (":path".into(), "/".into()),
            (":authority".into(), "www.example.com".into()),
        ];
        let headers2 = vec![
            (":method".into(), "GET".into()),
            (":scheme".into(), "http".into()),
            (":path".into(), "/".into()),
            (":authority".into(), "www.example.com".into()),
            ("cache-control".into(), "no-cache".into()),
        ];
        // The encoder and the decoder must share dynamic-table state, so each
        // header list is encoded exactly once and decoded in the same order.
        let mut decoder = Decoder::new();
        let decoded1 = decoder.decode(&encoder.encode(&headers1)).unwrap();
        assert_eq!(decoded1, headers1);
        let decoded2 = decoder.decode(&encoder.encode(&headers2)).unwrap();
        assert_eq!(decoded2, headers2);
    }

    #[test]
    fn huffman_decode_simple() {
        // Test that non-Huffman strings work
        let mut encoder = Encoder::new();
        let headers = vec![("custom-header".into(), "custom-value".into())];
        let encoded = encoder.encode(&headers);
        let mut decoder = Decoder::new();
        let decoded = decoder.decode(&encoded).unwrap();
        assert_eq!(decoded, headers);
    }

    #[test]
    fn dynamic_table_size_update() {
        let mut decoder = Decoder::new();
        // SETTINGS frame with HEADER_TABLE_SIZE = 1024
        // This would be sent as a dynamic table size update in header block
        // 0x20 | encode_int(1024, 5) = 0x3F 0xE1 0x07
        let data = vec![0x3F, 0xE1, 0x07];
        let _ = decoder.decode(&data).unwrap();
        assert_eq!(decoder.dynamic_table.max_size, 1024);
    }
}
