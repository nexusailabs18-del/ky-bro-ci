//! Case-insensitive, insertion-ordered header map + raw block parser (custom, no deps).

use crate::error::NetError;

/// Header block preserving original name casing and insertion order.
/// Duplicate names are kept (e.g. multiple `Set-Cookie`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Headers {
    entries: Vec<(String, String)>,
}

impl Headers {
    pub fn new() -> Self {
        Self::default()
    }

    /// First value for `name` (case-insensitive).
    pub fn get(&self, name: &str) -> Option<&str> {
        self.entries
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    /// All values for `name`, in insertion order.
    pub fn get_all(&self, name: &str) -> Vec<&str> {
        self.entries
            .iter()
            .filter(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
            .collect()
    }

    /// Append without removing existing duplicates.
    pub fn append(&mut self, name: impl Into<String>, value: impl Into<String>) {
        self.entries.push((name.into(), value.into()));
    }

    /// Replace all existing values with a single one.
    pub fn set(&mut self, name: &str, value: impl Into<String>) {
        self.remove(name);
        self.entries.push((name.to_string(), value.into()));
    }

    pub fn remove(&mut self, name: &str) {
        self.entries.retain(|(n, _)| !n.eq_ignore_ascii_case(name));
    }

    pub fn contains(&self, name: &str) -> bool {
        self.get(name).is_some()
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.entries.iter().map(|(n, v)| (n.as_str(), v.as_str()))
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Serialize as `Name: value\r\n` lines (no trailing blank line).
    pub fn to_raw(&self) -> String {
        let mut s = String::new();
        for (n, v) in &self.entries {
            s.push_str(n);
            s.push_str(": ");
            s.push_str(v);
            s.push_str("\r\n");
        }
        s
    }

    /// Parse a raw header block terminated by an empty line.
    /// Returns `(headers, bytes_consumed_including_final_CRLF)`,
    /// or `None` if the terminator has not arrived yet (incremental use).
    ///
    /// KYVELIX-W165A: line terminators follow RFC 9112 §2.2 — `CRLF` is the
    /// norm, a single `LF` is accepted as a terminator (any immediately
    /// preceding `CR` is ignored), and a **bare CR** (a `CR` not followed by
    /// `LF`) makes the element invalid → error. A `NUL` byte in a field name
    /// or value is rejected here too (RFC 9110 §5.5), so EVERY response path
    /// that parses through this crate (h1 fetch, subresource loads, the
    /// WebSocket handshake, proxy CONNECT replies) rejects it — not just the
    /// `fetch()` path.
    pub fn parse_block(buf: &[u8]) -> Result<Option<(Self, usize)>, NetError> {
        let mut headers = Headers::new();
        let mut pos = 0usize;
        loop {
            let Some((line_len, used)) = find_line_end(&buf[pos..])? else {
                return Ok(None); // need more bytes
            };
            let line = &buf[pos..pos + line_len];
            pos += used;
            if line.is_empty() {
                return Ok(Some((headers, pos)));
            }
            let (name, value) = parse_header_line(line)?;
            headers.append(name, value);
        }
    }
}

/// Parse one `field-name ":" OWS field-value OWS` line (no terminator).
///
/// KYVELIX-W165A: the value is trimmed of OWS (SP/HTAB only — RFC 9110 §5.3),
/// and a `NUL` anywhere in the value is a hard error (RFC 9110 §5.5: "a
/// recipient of CR, LF, or NUL within a field value MUST either reject the
/// message or replace each of those characters with SP"; the engine rejects,
/// matching Chrome and the WPT `h1-parsing` expectations). `CR`/`LF` cannot
/// appear inside a value at all — they are line terminators (see
/// [`find_line_end`]), and a bare `CR` is rejected there.
pub(crate) fn parse_header_line(line: &[u8]) -> Result<(String, String), NetError> {
    let Some(colon) = line.iter().position(|&b| b == b':') else {
        return Err(NetError::MalformedHttp("header line without colon".into()));
    };
    let name = std::str::from_utf8(&line[..colon])
        .map_err(|_| NetError::MalformedHttp("non-utf8 header name".into()))?;
    let value = std::str::from_utf8(&line[colon + 1..])
        .map_err(|_| NetError::MalformedHttp("non-utf8 header value".into()))?;
    if name.is_empty() || name.bytes().any(|b| b <= b' ' || b == b':') {
        return Err(NetError::MalformedHttp(format!("bad header name {name:?}")));
    }
    if value.contains('\0') {
        return Err(NetError::MalformedHttp(format!(
            "NUL in header value {name:?}"
        )));
    }
    let value = value.trim_matches(|c| c == ' ' || c == '\t').to_string();
    Ok((name.to_string(), value))
}

/// KYVELIX-W165A: locate the end of one protocol line per RFC 9112 §2.2.
///
/// Returns `Ok(Some((content_len, consumed)))` where the line's content is
/// `buf[..content_len]` and parsing resumes at `buf[consumed..]`:
///
/// * `CRLF` — the normal terminator (2 bytes).
/// * `LF` — accepted as a terminator ("a recipient MAY recognize a single LF
///   as a line terminator and ignore any preceding CR"); an immediately
///   preceding `CR` belongs to the terminator, not the content.
/// * a **bare CR** (a `CR` whose next byte is not `LF`) — `Err`: the element
///   is invalid (RFC 9112 §2.2 "MUST consider that element to be invalid or
///   replace each bare CR with SP"; the engine rejects, matching the WPT
///   `h1-parsing` / `lone-cr` expectations).
///
/// `Ok(None)` means "need more bytes": no terminator yet, or the buffer ends
/// with a lone `CR` whose successor has not arrived.
pub(crate) fn find_line_end(buf: &[u8]) -> Result<Option<(usize, usize)>, NetError> {
    let mut i = 0usize;
    while i < buf.len() {
        match buf[i] {
            b'\n' => {
                let content = if i > 0 && buf[i - 1] == b'\r' {
                    i - 1
                } else {
                    i
                };
                return Ok(Some((content, i + 1)));
            }
            b'\r' => {
                if i + 1 < buf.len() {
                    if buf[i + 1] == b'\n' {
                        return Ok(Some((i, i + 2)));
                    }
                    return Err(NetError::MalformedHttp("bare CR in line".into()));
                }
                // A trailing lone CR: one more byte decides CRLF vs bare CR.
                return Ok(None);
            }
            _ => i += 1,
        }
    }
    Ok(None)
}

/// Parse an HTTP date (IMF-fixdate, e.g. `Wed, 21 Oct 2015 07:28:00 GMT`).
/// Returns seconds since Unix epoch. RFC 850 / asctime intentionally unsupported (M4 subset).
pub(crate) fn parse_http_date(s: &str) -> Option<i64> {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    // "Wed, 21 Oct 2015 07:28:00 GMT"
    let s = s.trim();
    let comma = s.find(',')?;
    let rest = s[comma + 1..].trim();
    let mut it = rest.split_whitespace();
    let day: i64 = it.next()?.parse().ok()?;
    let mon = it.next()?;
    let month = MONTHS.iter().position(|m| *m == mon)?.checked_add(1)? as i64;
    let year: i64 = it.next()?.parse().ok()?;
    let time = it.next()?;
    let mut tp = time.split(':');
    let h: i64 = tp.next()?.parse().ok()?;
    let mi: i64 = tp.next()?.parse().ok()?;
    let sec: i64 = tp.next()?.parse().ok()?;
    Some(days_from_civil(year, month, day) * 86_400 + h * 3600 + mi * 60 + sec)
}

/// Howard Hinnant's days-from-civil algorithm.
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_roundtrip_and_case() {
        let raw = b"Content-Type: text/html\r\nset-cookie: a=1\r\nSet-Cookie: b=2\r\n\r\nrest";
        let (h, used) = Headers::parse_block(raw).unwrap().unwrap();
        assert_eq!(h.get("content-type"), Some("text/html"));
        assert_eq!(h.get_all("SET-cookie"), vec!["a=1", "b=2"]);
        assert_eq!(&raw[used..], b"rest");
        let ser = h.to_raw();
        let (h2, _) = Headers::parse_block(format!("{ser}\r\n").as_bytes())
            .unwrap()
            .unwrap();
        assert_eq!(h, h2);
    }

    #[test]
    fn incremental_incomplete() {
        assert!(Headers::parse_block(b"A: 1\r\nB: ").unwrap().is_none());
        assert!(Headers::parse_block(b"B\r\n\r\n").is_err());
    }

    // =====================================================================
    // KYVELIX-W165A: line-terminator + NUL validation (RFC 9112 §2.2,
    // RFC 9110 §5.5). Every net response path parses through here.
    // =====================================================================

    #[test]
    fn parse_block_lf_only_terminators() {
        // "A: 1\n" (5) + "B: 2\n" (5) + "\n" (1) = 11 bytes consumed.
        let (h, used) = Headers::parse_block(b"A: 1\nB: 2\n\nrest")
            .unwrap()
            .unwrap();
        assert_eq!(h.get("A"), Some("1"));
        assert_eq!(h.get("B"), Some("2"));
        assert_eq!(used, 11);
        assert_eq!(&b"A: 1\nB: 2\n\nrest"[used..], b"rest");
    }

    #[test]
    fn parse_block_mixed_terminators() {
        // "A: 1\r\n" (6) + "B: 2\n" (5) + "C: 3\r\n" (6) + "\n" (1) = 18.
        let (h, used) = Headers::parse_block(b"A: 1\r\nB: 2\nC: 3\r\n\n")
            .unwrap()
            .unwrap();
        assert_eq!(h.get_all("A"), vec!["1"]);
        assert_eq!(h.get_all("B"), vec!["2"]);
        assert_eq!(h.get_all("C"), vec!["3"]);
        assert_eq!(used, 18);
    }

    #[test]
    fn parse_block_bare_cr_rejected() {
        // RFC 9112 §2.2: a CR not followed by LF invalidates the element.
        let err = Headers::parse_block(b"A: 1\rB: 2\r\n\r\n").unwrap_err();
        assert!(matches!(err, NetError::MalformedHttp(m) if m.contains("bare CR")));
        let err = Headers::parse_block(b"A: 1\r\nB: 2\rC: 3\r\n\r\n").unwrap_err();
        assert!(matches!(err, NetError::MalformedHttp(m) if m.contains("bare CR")));
    }

    #[test]
    fn parse_block_trailing_lone_cr_waits() {
        // Ambiguous until the next byte arrives: CRLF or bare CR?
        assert!(Headers::parse_block(b"A: 1\r").unwrap().is_none());
        assert!(Headers::parse_block(b"A: 1\r\nB: 2\r").unwrap().is_none());
    }

    #[test]
    fn parse_block_nul_in_value_rejected() {
        let err = Headers::parse_block(b"A: b\x00c\r\n\r\n").unwrap_err();
        assert!(matches!(err, NetError::MalformedHttp(m) if m.contains("NUL")));
        // NUL in the name is rejected by the name validator.
        let err = Headers::parse_block(b"A\x00B: c\r\n\r\n").unwrap_err();
        assert!(matches!(err, NetError::MalformedHttp(m) if m.contains("bad header name")));
    }

    #[test]
    fn parse_block_value_ows_trimmed() {
        let (h, _) = Headers::parse_block(b"A:\t v \t \r\n\r\n")
            .unwrap()
            .unwrap();
        assert_eq!(h.get("A"), Some("v"));
        // Interior whitespace is preserved.
        let (h, _) = Headers::parse_block(b"A: b  c\td\r\n\r\n")
            .unwrap()
            .unwrap();
        assert_eq!(h.get("A"), Some("b  c\td"));
    }

    #[test]
    fn find_line_end_direct() {
        // (content_len, consumed)
        assert_eq!(find_line_end(b"ab\r\ncd").unwrap(), Some((2, 4)));
        assert_eq!(find_line_end(b"ab\ncd").unwrap(), Some((2, 3)));
        assert_eq!(find_line_end(b"\r\n").unwrap(), Some((0, 2)));
        assert_eq!(find_line_end(b"\n").unwrap(), Some((0, 1)));
        assert_eq!(find_line_end(b"ab").unwrap(), None);
        assert_eq!(find_line_end(b"ab\r").unwrap(), None);
        assert!(find_line_end(b"a\rb").is_err());
        // An empty buffer needs more bytes, not an error.
        assert_eq!(find_line_end(b"").unwrap(), None);
    }

    #[test]
    fn parse_header_line_direct() {
        assert_eq!(
            parse_header_line(b"A: b").unwrap(),
            ("A".to_string(), "b".to_string())
        );
        assert_eq!(
            parse_header_line(b"A:").unwrap(),
            ("A".to_string(), String::new())
        );
        assert!(parse_header_line(b"nocolon").is_err());
        assert!(parse_header_line(b" A: b").is_err());
        assert!(parse_header_line(b"A : b").is_err());
        assert!(parse_header_line(b"A\x00: b").is_err());
        assert!(parse_header_line(b"A: b\x00").is_err());
    }

    #[test]
    fn http_date() {
        assert_eq!(
            parse_http_date("Wed, 21 Oct 2015 07:28:00 GMT"),
            Some(1_445_412_480)
        );
        assert_eq!(
            parse_http_date("Sun, 06 Nov 1994 08:49:37 GMT"),
            Some(784_111_777)
        );
        assert!(parse_http_date("garbage").is_none());
    }
}
