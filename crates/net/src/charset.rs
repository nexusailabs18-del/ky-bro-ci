//! Character-set decoding for HTTP bodies — the Encoding Standard's
//! "decode", plus the label lookups Fetch and HTML layer on top of it.
//!
//! ## Why this module exists
//!
//! `net` had no charset-decoding module at all: every consumer that needed
//! text reached for `String::from_utf8_lossy`, which is only correct when the
//! body *is* UTF-8. A `<script charset="utf-16">` whose body is UTF-16LE
//! without a BOM (WPT `fetch/orb/tentative/script-utf16-without-bom-hint-charset.sub.html`)
//! decodes to NUL-interleaved mojibake under `from_utf8_lossy` and throws a
//! `SyntaxError` before it runs. The same gap sits inside ORB: Chromium's
//! `orb_impl.cc` hands the *decoded* text to its JavaScript validator, so a
//! UTF-16 script labelled `application/json; charset=utf-16` is recognised
//! as code (WPT `fetch/orb/tentative/known-mime-type.sub.any.js`, "Test
//! javascript validation can correctly decode the content with the http
//! charset hint").
//!
//! ## What it implements
//!
//! * [`bom_sniff`] — the three byte-order marks (UTF-8, UTF-16BE, UTF-16LE).
//! * [`get_encoding`] — the Encoding Standard's "get an encoding": trim HTTP
//!   whitespace, ASCII-lowercase, then look the label up. `utf-16` really
//!   means UTF-16LE here.
//! * [`get_output_encoding`] — "get an output encoding", which is what Fetch
//!   uses for a `Content-Type` charset *parameter*: the UTF-16 encodings and
//!   `replacement` are not output encodings, so those labels become UTF-8.
//! * [`decode`] — "decode": the BOM wins, otherwise the fallback encoding.
//! * [`decode_body`] — HTML's "fetch a classic script" steps 3–5, i.e. the
//!   full priority chain BOM > `Content-Type` charset parameter > the
//!   element's `charset` attribute > UTF-8.
//! * [`decode_for_validation`] — the looser lookup ORB's sniffer wants, where
//!   a `charset=utf-16` label must stay UTF-16.
//!
//! ## What it deliberately does not implement
//!
//! The CJK multi-byte encodings (GBK, Big5, Shift_JIS, EUC-JP, EUC-KR,
//! ISO-2022-JP) and the IBM/Windows code pages beyond 1252. Their index
//! tables are tens of thousands of entries and this crate's dependency policy
//! forbids pulling in an `encoding` crate, so an unsupported label makes
//! [`get_encoding`] return `None` — which is exactly the spec's "failure",
//! and every caller then falls back to the next encoding in its chain. A
//! Shift_JIS script therefore decodes as UTF-8 (lossy) rather than as
//! Shift_JIS; the bytes survive as U+FFFD, which is inert to every scanner in
//! this crate, so no decision flips.

use crate::error::NetError;

/// The encodings this module decodes.
///
/// The set is closed on purpose: UTF-8, the two UTF-16 orders, the
/// windows-1252 single-byte page (which the Encoding Standard also uses for
/// `ascii`, `us-ascii`, `iso-8859-1` and `latin1`), and `replacement`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Encoding {
    /// UTF-8, decoded with the "replacement" error mode.
    Utf8,
    /// UTF-16, little-endian first.
    Utf16Le,
    /// UTF-16, big-endian first.
    Utf16Be,
    /// windows-1252 — bytes 0x80–0x9F per the WHATWG table, the five
    /// unassigned positions becoming U+FFFD.
    Windows1252,
    /// The `replacement` encoding: one U+FFFD for a non-empty body.
    Replacement,
}

impl Encoding {
    /// The Encoding Standard's name for this encoding.
    pub fn name(&self) -> &'static str {
        match self {
            Encoding::Utf8 => "UTF-8",
            Encoding::Utf16Le => "UTF-16LE",
            Encoding::Utf16Be => "UTF-16BE",
            Encoding::Windows1252 => "windows-1252",
            Encoding::Replacement => "replacement",
        }
    }

    /// True for the two UTF-16 orders, whose decoders consume two bytes per
    /// code unit.
    pub fn is_utf16(&self) -> bool {
        matches!(self, Encoding::Utf16Le | Encoding::Utf16Be)
    }

    /// Decode `bytes` with this encoding, in the "replacement" error mode:
    /// every malformed subpart becomes U+FFFD and decoding never fails.
    pub fn decode(&self, bytes: &[u8]) -> String {
        match self {
            Encoding::Utf8 => String::from_utf8_lossy(bytes).into_owned(),
            Encoding::Utf16Le => decode_utf16(bytes, true),
            Encoding::Utf16Be => decode_utf16(bytes, false),
            Encoding::Windows1252 => decode_windows_1252(bytes),
            Encoding::Replacement => {
                if bytes.is_empty() {
                    String::new()
                } else {
                    "\u{FFFD}".to_string()
                }
            }
        }
    }
}

impl std::fmt::Display for Encoding {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

// ---------------------------------------------------------------------------
// BOM sniffing
// ---------------------------------------------------------------------------

/// BOM-sniff `bytes` (Encoding Standard "BOM sniff").
///
/// A byte-order mark outranks every other signal — the `charset` parameter,
/// the `charset` attribute, the default — so it is checked first and the
/// three bytes (two for UTF-16) are consumed by the caller.
pub fn bom_sniff(bytes: &[u8]) -> Option<Encoding> {
    if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
        Some(Encoding::Utf8)
    } else if bytes.starts_with(&[0xFE, 0xFF]) {
        Some(Encoding::Utf16Be)
    } else if bytes.starts_with(&[0xFF, 0xFE]) {
        Some(Encoding::Utf16Le)
    } else {
        None
    }
}

/// How many bytes the BOM at the front of `bytes` occupies, if any.
pub fn bom_len(bytes: &[u8]) -> usize {
    match bom_sniff(bytes) {
        Some(Encoding::Utf8) => 3,
        Some(_) => 2,
        None => 0,
    }
}

// ---------------------------------------------------------------------------
// Label lookups
// ---------------------------------------------------------------------------

/// The Encoding Standard's "get an encoding": trim HTTP whitespace, then
/// ASCII-lowercase and look the label up. `None` is the spec's "failure".
///
/// Note that this is *not* the lookup Fetch uses for a `Content-Type`
/// charset parameter — that one is [`get_output_encoding`], which refuses to
/// return a UTF-16 encoding. HTML's `charset` attribute and the Encoding
/// Standard's own decode both use this one.
pub fn get_encoding(label: &str) -> Option<Encoding> {
    let label = trim_http_whitespace(label);
    // The spec lowercases ASCII-only; a non-ASCII label can never match.
    if !label.is_ascii() {
        return None;
    }
    let lowered = label.to_ascii_lowercase();
    match lowered.as_str() {
        // -- UTF-8 ---------------------------------------------------------
        "unicode-1-1-utf-8" | "unicode11utf8" | "unicode20utf8" | "utf-8" | "utf8"
        | "x-unicode20utf8" => Some(Encoding::Utf8),
        // -- UTF-16LE ------------------------------------------------------
        // "unicode" and "csunicode" are UTF-16LE in the Encoding Standard,
        // not UTF-16BE: the table's BE labels are the ones ending in "fffe".
        "csunicode" | "iso-10646-ucs-2" | "ucs-2" | "unicode" | "unicodefeff" | "utf-16"
        | "utf-16le" => Some(Encoding::Utf16Le),
        // -- UTF-16BE ------------------------------------------------------
        "unicodefffe" | "utf-16be" => Some(Encoding::Utf16Be),
        // -- windows-1252 (also the spec's home for ascii/latin1) ----------
        "ansi_x3.4-1968" | "ascii" | "cp819" | "csisolatin1" | "ibm819" | "iso-8859-1"
        | "iso8859-1" | "iso88591" | "iso_8859-1" | "iso_8859-1:1987" | "l1" | "latin1"
        | "us-ascii" | "windows-1252" | "cp1252" | "x-cp1252" => Some(Encoding::Windows1252),
        // -- replacement ---------------------------------------------------
        // The Encoding Standard maps the ISO-2022 and HZ labels it does not
        // implement to `replacement`.
        "csiso2022kr" | "hz-gb-2312" | "iso-2022-cn" | "iso-2022-cn-ext" | "iso-2022-kr"
        | "replacement" => Some(Encoding::Replacement),
        _ => None,
    }
}

/// The Encoding Standard's "get an output encoding": [`get_encoding`], except
/// that `replacement`, UTF-16BE and UTF-16LE are not output encodings and
/// become UTF-8. This is what Fetch's "legacy extract an encoding" uses for a
/// `Content-Type` charset parameter, so `Content-Type: text/plain;
/// charset=utf-16le` decodes as UTF-8.
pub fn get_output_encoding(label: &str) -> Option<Encoding> {
    match get_encoding(label)? {
        enc @ (Encoding::Utf8 | Encoding::Windows1252) => Some(enc),
        // replacement, UTF-16BE, UTF-16LE → UTF-8.
        _ => Some(Encoding::Utf8),
    }
}

/// Trim HTTP whitespace — `\t`, `\n`, `\r` and ` ` — from both ends.
///
/// Deliberately *not* `str::trim`, whose Unicode whitespace set also eats
/// `\x0B`, `\x0C`, NBSP and the rest; the Encoding Standard's "remove any
/// leading and trailing HTTP whitespace" is those four bytes and nothing
/// else.
pub fn trim_http_whitespace(s: &str) -> &str {
    s.trim_matches(|c| matches!(c, '\t' | '\n' | '\r' | ' '))
}

// ---------------------------------------------------------------------------
// Content-Type parameters
// ---------------------------------------------------------------------------

/// The value of a `Content-Type` header's `charset` parameter, or `None` when
/// there is no such parameter.
///
/// Surrounding double quotes are stripped — the caller resolves the label
/// through [`get_encoding`], which does not remove them. Parameter splitting
/// is quote-aware, so a `;` inside a quoted value does not end the parameter.
pub fn charset_parameter(content_type: &str) -> Option<&str> {
    // Skip the essence (`type/subtype`) before the first `;`.
    let mut rest = match find_unquoted(content_type, b';') {
        Some(i) => &content_type[i + 1..],
        None => return None,
    };
    loop {
        let (param, tail) = match find_unquoted(rest, b';') {
            Some(i) => (&rest[..i], &rest[i + 1..]),
            None => (rest, ""),
        };
        if let Some((name, value)) = split_parameter(param) {
            if name.eq_ignore_ascii_case("charset") {
                return Some(value);
            }
        }
        if tail.is_empty() {
            return None;
        }
        rest = tail;
    }
}

/// Index of the first `needle` byte of `s` that is not inside a quoted string.
fn find_unquoted(s: &str, needle: u8) -> Option<usize> {
    let mut in_quotes = false;
    for (i, &b) in s.as_bytes().iter().enumerate() {
        if b == b'"' {
            in_quotes = !in_quotes;
        } else if b == needle && !in_quotes {
            return Some(i);
        }
    }
    None
}

/// Split one `name=value` parameter, honouring a quoted-string value.
fn split_parameter(param: &str) -> Option<(&str, &str)> {
    let eq = param.find('=')?;
    let name = trim_http_whitespace(&param[..eq]);
    if name.is_empty() {
        return None;
    }
    let value = trim_http_whitespace(&param[eq + 1..]);
    // A quoted-string value: drop the quotes, keep the contents verbatim.
    if value.len() >= 2 && value.starts_with('"') && value.ends_with('"') {
        Some((name, &value[1..value.len() - 1]))
    } else {
        Some((name, value))
    }
}

// ---------------------------------------------------------------------------
// Decoding
// ---------------------------------------------------------------------------

/// The Encoding Standard's "decode": BOM-sniff first, and only fall back to
/// `fallback` when there is no byte-order mark.
pub fn decode(bytes: &[u8], fallback: Encoding) -> String {
    match bom_sniff(bytes) {
        Some(enc) => enc.decode(&bytes[bom_len(bytes)..]),
        None => fallback.decode(bytes),
    }
}

/// Fetch's "legacy extract an encoding" given a `Content-Type` value and a
/// fallback: the `charset` parameter resolved through
/// [`get_output_encoding`], or the fallback when the parameter is absent or
/// its label is not one this module implements.
pub fn legacy_extract_an_encoding(content_type: Option<&str>, fallback: Encoding) -> Encoding {
    content_type
        .and_then(charset_parameter)
        .and_then(get_output_encoding)
        .unwrap_or(fallback)
}

/// HTML's "fetch a classic script" steps 3–5, as a single call.
///
/// 1. `potentialMIMETypeForEncoding` is the response's `Content-Type`.
/// 2. `character encoding` is "legacy extract an encoding" over that MIME
///    type and the `charset` attribute's encoding — so the header's
///    `charset` parameter outranks the attribute, and the attribute outranks
///    the UTF-8 default.
/// 3. The body is decoded with that encoding as the *fallback*, so a BOM
///    still wins over both.
///
/// `content_type` is the response's `Content-Type` header value and
/// `charset_attr` the `<script charset>` attribute's value; either may be
/// `None`.
pub fn decode_body(body: &[u8], content_type: Option<&str>, charset_attr: Option<&str>) -> String {
    let from_attr = charset_attr.and_then(get_encoding);
    let fallback = legacy_extract_an_encoding(content_type, from_attr.unwrap_or(Encoding::Utf8));
    decode(body, fallback)
}

/// Decode a body for a *sniffing* validator (ORB's JavaScript/JSON check).
///
/// This is [`decode_body`] with the attribute leg removed and the label
/// resolved through [`get_encoding`] instead of [`get_output_encoding`],
/// because ORB must recognise `Content-Type: application/json;
/// charset=utf-16` as UTF-16 — `known-mime-type.sub.any.js`'s "http charset
/// hint" case serves a BOM-less UTF-16LE script under exactly that label and
/// expects it to be allowed.
pub fn decode_for_validation(body: &[u8], content_type: Option<&str>) -> String {
    let fallback = content_type
        .and_then(charset_parameter)
        .and_then(get_encoding)
        .unwrap_or(Encoding::Utf8);
    decode(body, fallback)
}

/// Decode a whole response body: the BOM wins, then the response's
/// `charset` parameter, then the caller's `hint` (an element's `charset`
/// attribute, a document encoding label, …), then UTF-8.
pub fn decode_response_body(body: &[u8], content_type: Option<&str>, hint: Option<&str>) -> String {
    decode_body(body, content_type, hint)
}

// ---------------------------------------------------------------------------
// Decoders
// ---------------------------------------------------------------------------

/// UTF-16 → String, in the "replacement" error mode.
///
/// An unpaired surrogate becomes one U+FFFD and the next code unit is read
/// independently; a trailing odd byte is one more U+FFFD.
fn decode_utf16(bytes: &[u8], little_endian: bool) -> String {
    let unit = |i: usize| -> u16 {
        let pair = [bytes[i], bytes[i + 1]];
        if little_endian {
            u16::from_le_bytes(pair)
        } else {
            u16::from_be_bytes(pair)
        }
    };
    let mut out = String::with_capacity(bytes.len() / 2 + 1);
    let mut i = 0;
    while i + 1 < bytes.len() {
        let lead = unit(i);
        i += 2;
        match char::from_u32(u32::from(lead)) {
            Some(c) => out.push(c),
            None => {
                // A high surrogate pairs with the unit that follows it.
                if (0xD800..0xDC00).contains(&lead) && i + 1 < bytes.len() {
                    let trail = unit(i);
                    if (0xDC00..0xE000).contains(&trail) {
                        i += 2;
                        let cp = 0x1_0000
                            + ((u32::from(lead) - 0xD800) << 10)
                            + (u32::from(trail) - 0xDC00);
                        out.push(char::from_u32(cp).unwrap_or('\u{FFFD}'));
                        continue;
                    }
                }
                out.push('\u{FFFD}');
            }
        }
    }
    if i < bytes.len() {
        out.push('\u{FFFD}');
    }
    out
}

/// windows-1252 → String. 0x00–0x7F are ASCII; 0xA0–0xFF are the
/// U+00A0–U+00FF block; 0x80–0x9F come from the WHATWG table, and the five
/// positions the table leaves unassigned (0x81, 0x8D, 0x8F, 0x90, 0x9D)
/// become U+FFFD.
fn decode_windows_1252(bytes: &[u8]) -> String {
    const HIGH: [u16; 32] = [
        0x20AC, // € 0x80
        0xFFFD, // 0x81 unassigned
        0x201A, // ‚ 0x82
        0x0192, // ƒ 0x83
        0x201E, // „ 0x84
        0x2026, // … 0x85
        0x2020, // † 0x86
        0x2021, // ‡ 0x87
        0x02C6, // ˆ 0x88
        0x2030, // ‰ 0x89
        0x0160, // Š 0x8A
        0x2039, // ‹ 0x8B
        0x0152, // Œ 0x8C
        0xFFFD, // 0x8D unassigned
        0x017D, // Ž 0x8E
        0xFFFD, // 0x8F unassigned
        0xFFFD, // 0x90 unassigned
        0x2018, // ‘ 0x91
        0x2019, // ’ 0x92
        0x201C, // “ 0x93
        0x201D, // ” 0x94
        0x2022, // • 0x95
        0x2013, // – 0x96
        0x2014, // — 0x97
        0x02DC, // ˜ 0x98
        0x2122, // ™ 0x99
        0x0161, // š 0x9A
        0x203A, // › 0x9B
        0x0153, // œ 0x9C
        0xFFFD, // 0x9D unassigned
        0x017E, // ž 0x9E
        0x0178, // Ÿ 0x9F
    ];
    let mut out = String::with_capacity(bytes.len());
    for &b in bytes {
        let cp = match b {
            0x00..=0x7F => u16::from(b),
            0x80..=0x9F => HIGH[(b - 0x80) as usize],
            _ => u16::from(b),
        };
        out.push(char::from_u32(u32::from(cp)).unwrap_or('\u{FFFD}'));
    }
    out
}

/// Convenience for callers that hold a whole [`crate::h1::Response`]: the
/// BOM wins, then the response's `charset` parameter, then `hint`, then UTF-8.
pub fn decode_response(resp: &crate::h1::Response, hint: Option<&str>) -> Result<String, NetError> {
    let content_type = resp.header("Content-Type");
    Ok(decode_response_body(&resp.body, content_type, hint))
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn utf16le(s: &str) -> Vec<u8> {
        let mut v = Vec::new();
        for unit in s.encode_utf16() {
            v.extend_from_slice(&unit.to_le_bytes());
        }
        v
    }

    fn utf16be(s: &str) -> Vec<u8> {
        let mut v = Vec::new();
        for unit in s.encode_utf16() {
            v.extend_from_slice(&unit.to_be_bytes());
        }
        v
    }

    fn with_bom(mut bom: Vec<u8>, body: Vec<u8>) -> Vec<u8> {
        bom.extend_from_slice(&body);
        bom
    }

    // -- label lookups -----------------------------------------------------

    #[test]
    fn labels_resolve_per_the_encoding_standard() {
        for label in ["utf-8", "UTF8", "unicode-1-1-utf-8", "  utf-8  "] {
            assert_eq!(get_encoding(label), Some(Encoding::Utf8), "{label}");
        }
        // "utf-16" is UTF-16LE, and so are "unicode"/"csunicode".
        for label in [
            "utf-16",
            "UTF-16LE",
            "ucs-2",
            "unicode",
            "csunicode",
            "unicodefeff",
        ] {
            assert_eq!(get_encoding(label), Some(Encoding::Utf16Le), "{label}");
        }
        for label in ["utf-16be", "unicodefffe"] {
            assert_eq!(get_encoding(label), Some(Encoding::Utf16Be), "{label}");
        }
        // ascii / us-ascii / iso-8859-1 / latin1 all live on windows-1252.
        for label in [
            "ascii",
            "us-ascii",
            "iso-8859-1",
            "iso88591",
            "latin1",
            "l1",
            "cp819",
            "windows-1252",
            "cp1252",
        ] {
            assert_eq!(get_encoding(label), Some(Encoding::Windows1252), "{label}");
        }
        for label in ["iso-2022-kr", "hz-gb-2312", "replacement"] {
            assert_eq!(get_encoding(label), Some(Encoding::Replacement), "{label}");
        }
        // Unknown / unimplemented labels are the spec's "failure".
        assert_eq!(get_encoding("shift_jis"), None);
        assert_eq!(get_encoding("gbk"), None);
        assert_eq!(get_encoding(""), None);
        assert_eq!(get_encoding("utf-8é"), None);
    }

    #[test]
    fn http_whitespace_is_trimmed_but_unicode_whitespace_is_not() {
        // The Encoding Standard trims exactly `\t`, `\n`, `\r`, ` `.
        assert_eq!(get_encoding("\tutf-8\n"), Some(Encoding::Utf8));
        assert_eq!(get_encoding(" utf-16 "), Some(Encoding::Utf16Le));
        // A form feed or NBSP is not HTTP whitespace, so the label does not
        // match — the same distinction `determine_nosniff` needs.
        assert_eq!(get_encoding("utf-8\u{0C}"), None);
        assert_eq!(get_encoding("\u{0B}utf-8"), None);
        assert_eq!(get_encoding("utf-8\u{A0}"), None);
    }

    #[test]
    fn output_encodings_refuse_utf16_and_replacement() {
        // Fetch's Content-Type path: these labels become UTF-8.
        assert_eq!(get_output_encoding("utf-16"), Some(Encoding::Utf8));
        assert_eq!(get_output_encoding("utf-16le"), Some(Encoding::Utf8));
        assert_eq!(get_output_encoding("utf-16be"), Some(Encoding::Utf8));
        assert_eq!(get_output_encoding("replacement"), Some(Encoding::Utf8));
        // ...while UTF-8 and windows-1252 pass through.
        assert_eq!(get_output_encoding("utf-8"), Some(Encoding::Utf8));
        assert_eq!(
            get_output_encoding("windows-1252"),
            Some(Encoding::Windows1252)
        );
        assert_eq!(get_output_encoding("shift_jis"), None);
    }

    // -- BOM sniffing ------------------------------------------------------

    #[test]
    fn bom_sniffing_orders_the_three_marks() {
        assert_eq!(bom_sniff(&[0xEF, 0xBB, 0xBF, b'x']), Some(Encoding::Utf8));
        assert_eq!(
            bom_sniff(&[0xFE, 0xFF, 0x00, b'x']),
            Some(Encoding::Utf16Be)
        );
        assert_eq!(
            bom_sniff(&[0xFF, 0xFE, b'x', 0x00]),
            Some(Encoding::Utf16Le)
        );
        assert_eq!(bom_sniff(b"x"), None);
        assert_eq!(bom_sniff(&[]), None);
        assert_eq!(bom_len(&[0xEF, 0xBB, 0xBF]), 3);
        assert_eq!(bom_len(&[0xFF, 0xFE]), 2);
        assert_eq!(bom_len(b"x"), 0);
    }

    // -- decoding ----------------------------------------------------------

    #[test]
    fn the_bom_outranks_the_fallback() {
        // A UTF-16LE BOM on a body that the fallback would read as UTF-8.
        let body = utf16le("window.x = 1;");
        assert_eq!(
            decode(&with_bom(vec![0xFF, 0xFE], body.clone()), Encoding::Utf8),
            "window.x = 1;"
        );
        assert_eq!(
            decode(
                &with_bom(vec![0xFE, 0xFF], utf16be("window.x = 1;")),
                Encoding::Utf8
            ),
            "window.x = 1;"
        );
        // No BOM: the fallback decides.
        assert_eq!(decode(&body, Encoding::Utf16Le), "window.x = 1;");
        assert_eq!(decode(b"window.x = 1;", Encoding::Utf8), "window.x = 1;");
    }

    #[test]
    fn utf16_decodes_surrogate_pairs_and_rejects_unpaired_ones() {
        // U+1F600 (😀) is a surrogate pair in UTF-16.
        let emoji = utf16le("\u{1F600}");
        assert_eq!(decode(&emoji, Encoding::Utf16Le), "\u{1F600}");
        assert_eq!(
            decode(&utf16be("\u{1F600}"), Encoding::Utf16Be),
            "\u{1F600}"
        );
        // A lone high surrogate is one U+FFFD, and the unit after it is read
        // on its own rather than swallowed.
        let mut lone = 0xD800u16.to_le_bytes().to_vec();
        lone.extend_from_slice(&u16::from(b'A').to_le_bytes());
        assert_eq!(decode(&lone, Encoding::Utf16Le), "\u{FFFD}A");
        // A lone low surrogate likewise.
        let mut low = 0xDC00u16.to_le_bytes().to_vec();
        low.extend_from_slice(&u16::from(b'B').to_le_bytes());
        assert_eq!(decode(&low, Encoding::Utf16Le), "\u{FFFD}B");
        // A high surrogate followed by another high surrogate: the first is
        // U+FFFD, the second is read independently.
        let mut two = 0xD800u16.to_le_bytes().to_vec();
        two.extend_from_slice(&0xD801u16.to_le_bytes());
        assert_eq!(decode(&two, Encoding::Utf16Le), "\u{FFFD}\u{FFFD}");
        // A trailing odd byte is one U+FFFD.
        let mut odd = utf16le("ab");
        odd.push(b'c');
        assert_eq!(decode(&odd, Encoding::Utf16Le), "ab\u{FFFD}");
    }

    #[test]
    fn utf8_decoding_replaces_malformed_sequences() {
        assert_eq!(decode(b"caf\xc3\xa9", Encoding::Utf8), "café");
        // A lone 0x80 is one maximal subpart → one U+FFFD.
        assert_eq!(decode(b"a\x80b", Encoding::Utf8), "a\u{FFFD}b");
        // An overlong / truncated sequence is likewise one U+FFFD.
        assert_eq!(decode(b"a\xe2\x82b", Encoding::Utf8), "a\u{FFFD}b");
    }

    #[test]
    fn windows_1252_maps_the_whatwg_table() {
        assert_eq!(decode(&[0x80], Encoding::Windows1252), "\u{20AC}");
        assert_eq!(decode(&[0x93], Encoding::Windows1252), "\u{201C}");
        assert_eq!(decode(&[0xE9], Encoding::Windows1252), "é");
        // The five unassigned positions.
        for b in [0x81u8, 0x8D, 0x8F, 0x90, 0x9D] {
            assert_eq!(decode(&[b], Encoding::Windows1252), "\u{FFFD}", "0x{b:02X}");
        }
        // ASCII is untouched.
        assert_eq!(decode(b"plain", Encoding::Windows1252), "plain");
    }

    #[test]
    fn replacement_encoding_is_one_fffd() {
        assert_eq!(decode(b"", Encoding::Replacement), "");
        assert_eq!(
            decode(b"anything at all", Encoding::Replacement),
            "\u{FFFD}"
        );
    }

    // -- Content-Type parameters -------------------------------------------

    #[test]
    fn charset_parameter_is_extracted_and_unquoted() {
        assert_eq!(
            charset_parameter("application/json; charset=utf-16"),
            Some("utf-16")
        );
        assert_eq!(
            charset_parameter("application/json;charset=UTF-8"),
            Some("UTF-8")
        );
        assert_eq!(
            charset_parameter("text/plain; charset=\"utf-16le\""),
            Some("utf-16le")
        );
        assert_eq!(
            charset_parameter("text/plain; foo=bar; charset=windows-1252; baz=qux"),
            Some("windows-1252")
        );
        // A `;` inside a quoted value does not end the parameter.
        assert_eq!(
            charset_parameter("text/plain; foo=\"a;b\"; charset=utf-8"),
            Some("utf-8")
        );
        // No parameter, or a different one.
        assert_eq!(charset_parameter("application/json"), None);
        assert_eq!(charset_parameter("text/plain; foo=bar"), None);
        assert_eq!(charset_parameter(""), None);
    }

    // -- the composed entry points -----------------------------------------

    #[test]
    fn legacy_extract_an_encoding_prefers_the_parameter() {
        // The header's charset parameter wins over the fallback.
        assert_eq!(
            legacy_extract_an_encoding(Some("application/json; charset=utf-16"), Encoding::Utf16Le),
            Encoding::Utf8
        );
        // Absent parameter → the fallback.
        assert_eq!(
            legacy_extract_an_encoding(Some("application/json"), Encoding::Utf16Le),
            Encoding::Utf16Le
        );
        assert_eq!(
            legacy_extract_an_encoding(None, Encoding::Windows1252),
            Encoding::Windows1252
        );
        // An unimplemented label is a failure → the fallback.
        assert_eq!(
            legacy_extract_an_encoding(Some("text/plain; charset=shift_jis"), Encoding::Utf8),
            Encoding::Utf8
        );
    }

    /// The exact fixture behind
    /// `fetch/orb/tentative/script-utf16-without-bom-hint-charset.sub.html`:
    /// UTF-16LE, no BOM, `Content-Type: application/json`, and a
    /// `<script charset="utf-16">` attribute.
    #[test]
    fn decode_body_handles_the_wpt_utf16_script_fixture() {
        let body = utf16le("window.has_executed_script = true;\n");
        // Raw bytes: NUL-interleaved, which is what `from_utf8_lossy` yields.
        assert_eq!(
            String::from_utf8_lossy(&body),
            "w\u{0}i\u{0}n\u{0}d\u{0}o\u{0}w\u{0}.\u{0}h\u{0}a\u{0}s\u{0}_\u{0}e\u{0}x\u{0}e\u{0}c\u{0}u\u{0}t\u{0}e\u{0}d\u{0}_\u{0}s\u{0}c\u{0}r\u{0}i\u{0}p\u{0}t\u{0} \u{0}=\u{0} \u{0}t\u{0}r\u{0}u\u{0}e\u{0};\u{0}\n\u{0}"
        );
        // With the charset attribute honoured, it is the script it encodes.
        assert_eq!(
            decode_body(&body, Some("application/json"), Some("utf-16")),
            "window.has_executed_script = true;\n"
        );
        // Without the attribute there is nothing to override UTF-8 with.
        assert_ne!(
            decode_body(&body, Some("application/json"), None),
            "window.has_executed_script = true;\n"
        );
        // A BOM beats both.
        assert_eq!(
            decode_body(
                &with_bom(vec![0xFF, 0xFE], body.clone()),
                Some("application/json"),
                None
            ),
            "window.has_executed_script = true;\n"
        );
        // A header charset parameter beats the attribute (HTML step 4) — and
        // Fetch's "legacy extract an encoding" then refuses UTF-16, because
        // UTF-16 is not an *output* encoding: `charset=utf-16le` in the
        // header decodes as UTF-8, not UTF-16.
        assert_eq!(
            decode_body(
                &body,
                Some("application/json; charset=utf-16le"),
                Some("windows-1252")
            ),
            String::from_utf8_lossy(&body).into_owned()
        );
        // The attribute only loses to a header parameter that names an output
        // encoding: here windows-1252 wins over `utf-16`, and the UTF-8 bytes
        // for "café" (0x63 0x61 0x66 0xC3 0xA9) come out as
        // "cafÃ©" — 0xC3 and 0xA9 read as two windows-1252
        // characters. Had `utf-16` won, the odd trailing byte would have made
        // it a U+FFFD instead.
        assert_eq!(
            decode_body(
                "caf\u{e9}".as_bytes(),
                Some("text/plain; charset=windows-1252"),
                Some("utf-16")
            ),
            "caf\u{C3}\u{A9}"
        );
    }

    #[test]
    fn decode_for_validation_keeps_utf16_for_the_orb_sniffer() {
        // `known-mime-type.sub.any.js`'s "http charset hint" case: a BOM-less
        // UTF-16LE script under `charset=utf-16` must decode as UTF-16, which
        // "get an output encoding" would have turned into UTF-8.
        let body = utf16le("window.has_executed_script = true;");
        assert_eq!(
            decode_for_validation(&body, Some("application/json; charset=utf-16")),
            "window.has_executed_script = true;"
        );
        // No charset parameter → UTF-8, and a BOM still wins over it.
        assert_eq!(
            decode_for_validation(&body, Some("application/json")),
            String::from_utf8_lossy(&body).into_owned()
        );
        let mut be = vec![0xFE, 0xFF];
        be.extend_from_slice(&utf16be("window.x = 1;"));
        assert_eq!(decode_for_validation(&be, None), "window.x = 1;");
    }

    #[test]
    fn decode_response_body_is_the_full_priority_chain() {
        let body = utf16le("hi");
        // BOM > header charset > hint > UTF-8.
        assert_eq!(
            decode_response_body(&with_bom(vec![0xFF, 0xFE], body.clone()), None, None),
            "hi"
        );
        // The header's charset parameter beats the hint. A single 0xE9 byte
        // read as windows-1252 is "é"; read as the hinted UTF-16LE it would
        // be a lone odd byte (U+FFFD), so this pins which one won.
        assert_eq!(
            decode_response_body(
                &[0xE9],
                Some("text/plain; charset=windows-1252"),
                Some("utf-16")
            ),
            "\u{e9}"
        );
        // No header parameter: the hint decides.
        assert_eq!(decode_response_body(&body, None, Some("utf-16")), "hi");
        assert_eq!(decode_response_body(b"hi", None, None), "hi");
    }
}
