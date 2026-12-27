//! HTTP/1.1 client: request builder, incremental response parser, keep-alive pool.
//!
//! The parser half is pure (byte buffers in, results out) so it is unit-testable
//! without sockets; [`H1Conn`] wraps any `Read + Write` transport.

use std::collections::HashMap;
use std::io::{Read, Write};
// KYVELIX-W339A: transport-level TTFB recording only.
use std::time::{Duration, Instant};

use url::Url;

use crate::cookies::CredentialsMode;
use crate::client::BodyChunkSink;
use crate::content_encoding::{parse_content_encoding, ContentCoding, StreamingDecoder};
use crate::early_hints::{EarlyHint, MAX_EARLY_HINTS_PER_CONN};
use crate::error::NetError;
use crate::fetch_metadata::{self, FetchMetadata};
use crate::h2::fingerprint::RequestPriority;
use crate::headers::Headers;
use crate::preload::markup_scannable;
use crate::referrer::{self, ReferrerPolicy};
use crate::url as urlh;

/// An outgoing request.
#[derive(Debug, Clone)]
pub struct Request {
    pub method: String,
    pub url: Url,
    pub headers: Headers,
    pub body: Vec<u8>,
    /// HTTP/2 stream priority (Chromium's `net::RequestPriority`).
    ///
    /// `None` lets the transport apply Chrome's per-connection heuristic: the
    /// first stream on a connection is the navigation (`Highest` → wire weight
    /// 255), later streams are subresources (`Medium` → wire weight 219).
    /// Set it explicitly to override. Ignored by HTTP/1.1 and HTTP/3.
    pub priority: Option<RequestPriority>,
    /// KYVELIX-W155A: emit the request line in **absolute-form**
    /// (`GET http://host/path HTTP/1.1`, RFC 9110 §7.1) instead of the default
    /// origin-form (`GET /path HTTP/1.1`).
    ///
    /// Set by the client for exactly one hop: a PLAINTEXT origin reached
    /// through an HTTP proxy, where the proxy itself must resolve the origin
    /// (there is nothing to CONNECT — no TLS to tunnel). Everything else
    /// (direct connections, CONNECT tunnels, SOCKS) keeps origin-form.
    ///
    /// `Host` is unaffected: it stays the ORIGIN's authority in both forms,
    /// which is what makes absolute-form unambiguous for the proxy.
    pub absolute_form: bool,
    /// KYVELIX-W150A: Fetch Metadata (`Sec-Fetch-*`), computed and injected at
    /// serialisation time by every wire path (h1/h2/h3).
    ///
    /// `None` — the default — means "no metadata", so nothing is injected and
    /// the request is byte-identical to what it was before this field existed.
    /// Callers that know the initiator/destination/mode (the CDP `Fetch`/`Network`
    /// transport does) opt in with [`Request::with_fetch_metadata`].
    pub fetch_metadata: Option<FetchMetadata>,
    /// KYVELIX-W205A: the request's referrer URL — Fetch's `request`'s
    /// referrer, i.e. the URL of the document that initiated the request.
    ///
    /// `None` — the default — means "no referrer": the `Referer` header is
    /// omitted entirely rather than sent empty. The value does NOT move across
    /// a redirect chain (Fetch keeps it fixed at the initiator URL; only the
    /// POLICY is updated per hop, §8.2), so a chain `a.com → b.com → c.com`
    /// reports `a.com` on the `c.com` request.
    ///
    /// The header itself is computed at serialisation time from this field and
    /// [`Request::referrer_policy`] (see [`crate::referrer`]), because the
    /// value depends on the URL actually being sent.
    pub referrer: Option<Url>,
    /// KYVELIX-W205A: the request's referrer policy.
    ///
    /// Defaults to [`ReferrerPolicy::default`] — the spec's default referrer
    /// policy, `strict-origin-when-cross-origin` — so a caller that never
    /// touches it still emits exactly what Chrome emits. A redirect response
    /// carrying a `Referrer-Policy` header replaces it for every later hop
    /// (§8.2, applied in [`crate::client::redirect_request`]).
    pub referrer_policy: ReferrerPolicy,
    /// KYVELIX-W188A: skip the Local Network Access preflight for this request.
    ///
    /// `false` — the default — means the client applies the LNA rule
    /// ([`crate::lna::preflight_required`]) before the hop, exactly as Chrome
    /// does. Two callers set it:
    ///
    /// * the LNA preflight request itself, which must never recurse;
    /// * a CDP-driven fetch (`Fetch.enable` request interception, a raw
    ///   `Network` request), where the embedding has already made the policy
    ///   decision and a second one inside `net` would contradict it.
    ///
    /// The flag is carried across redirect hops, like [`Request::priority`]:
    /// the caller's intent covers the whole request, not just its first hop.
    pub skip_lna: bool,
    /// KYVELIX-W252A: the **top-frame site** this request belongs to — the
    /// network partition key the connection is pooled under (Fetch's
    /// "network partition key", Chrome's `NetworkIsolationKey`).
    ///
    /// `None` — the default — means "derive it": the client falls back to the
    /// Fetch Metadata initiator's site (correct whenever the initiator IS the
    /// top frame) and then to the request URL's own site (a browser-initiated
    /// navigation, whose destination becomes the top frame). An embedding that
    /// knows the real top frame of an iframe or worker chain sets it with
    /// [`Request::with_top_frame_site`], because the initiator only ever names
    /// the immediate parent.
    ///
    /// The value is Chrome's `SchemableSite` — `scheme://eTLD+1` — as computed
    /// by [`crate::partition::site_of`]. It is carried across redirect hops
    /// like the other request properties: the partition belongs to the frame
    /// that started the request, not to the URL being fetched.
    pub top_frame_site: Option<String>,
    /// KYVELIX-W261A: Fetch's **credentials mode** (Fetch §2.2.2) — the gate
    /// that decides whether the cookie jar may attach anything at all.
    ///
    /// Defaults to [`CredentialsMode::SameOrigin`], Fetch's own default, which
    /// for a browser-initiated request (no initiator) still attaches: such a
    /// request is its own client, so it is same-origin with itself. A caller
    /// that knows the mode — the CDP `Fetch`/`Network` transport, an embedding
    /// driving `fetch(url, {credentials})` — sets it with
    /// [`Request::with_credentials`].
    ///
    /// The mode is a property of the REQUEST, not of one hop, so it carries
    /// across a redirect chain unchanged (Fetch §4.4 "HTTP fetch" step 8).
    pub credentials: CredentialsMode,
}

impl Request {
    pub fn get(url: Url) -> Self {
        Self {
            method: "GET".into(),
            url,
            headers: Headers::new(),
            body: Vec::new(),
            priority: None,
            absolute_form: false,
            fetch_metadata: None,
            referrer: None,
            referrer_policy: ReferrerPolicy::default(),
            skip_lna: false,
            top_frame_site: None,
            credentials: CredentialsMode::default(),
        }
    }

    /// Attach Fetch Metadata (builder-style). See [`Request::fetch_metadata`].
    pub fn with_fetch_metadata(mut self, meta: FetchMetadata) -> Self {
        self.fetch_metadata = Some(meta);
        self
    }

    /// Set the referrer URL (builder-style). See [`Request::referrer`].
    pub fn with_referrer(mut self, referrer: Url) -> Self {
        self.referrer = Some(referrer);
        self
    }

    /// Set the referrer policy (builder-style). See [`Request::referrer_policy`].
    pub fn with_referrer_policy(mut self, policy: ReferrerPolicy) -> Self {
        self.referrer_policy = policy;
        self
    }

    /// Skip the Local Network Access preflight (builder-style).
    /// See [`Request::skip_lna`].
    pub fn with_skip_lna(mut self) -> Self {
        self.skip_lna = true;
        self
    }

    /// Set the top-frame site (builder-style).
    /// See [`Request::top_frame_site`].
    pub fn with_top_frame_site(mut self, site: String) -> Self {
        self.top_frame_site = Some(site);
        self
    }

    /// Set the credentials mode (builder-style).
    /// See [`Request::credentials`].
    pub fn with_credentials(mut self, mode: CredentialsMode) -> Self {
        self.credentials = mode;
        self
    }

    /// This request in absolute-form (see [`Request::absolute_form`]).
    ///
    /// Returns a clone with the flag set; the original is untouched, so a
    /// caller that routes one request through both a proxy hop and a direct
    /// hop (the 407 retry re-opens the connection) never leaks the flag.
    pub fn as_absolute_form(&self) -> Self {
        let mut r = self.clone();
        r.absolute_form = true;
        r
    }

    /// Serialize the request head + body. Caller is responsible for having set
    /// `Host`; we fill in `Content-Length` when a body exists and none is set.
    ///
    /// KYVELIX-W119A: the headers THIS serializer generates (`Host`, and
    /// `Content-Length` when the caller left it out) are written FIRST, in that
    /// order, before the caller's headers. Chrome's captured wire order starts
    /// `Host, Connection, Content-Length, ...` for a form POST and
    /// `Host, Connection, ...` for a bodyless GET
    /// (`tests/fixtures/request-will-be-sent/wire-order.json`), so generating
    /// them at the END of the head — as this did before — diverged from Chrome
    /// on every single request. `Connection`, `Accept`, `sec-fetch-*` and
    /// `Accept-Encoding` are NOT generated here: they belong to the wire builder
    /// that owns the persona header order (see the fixture's notes).
    ///
    /// KYVELIX-W150A: `Sec-Fetch-*` is the one exception. When the request
    /// carries [`Request::fetch_metadata`] the group is spliced in here, right
    /// after `accept` — Chrome's own wire position
    /// (`tests/fixtures/request-will-be-sent/wire-order.json`). Doing it in the
    /// serializer rather than in the caller keeps all three transports (h1/h2/h3)
    /// consistent and lets the values be computed against the URL actually being
    /// sent, which is what a redirect chain needs.
    ///
    /// KYVELIX-W205A: the same pattern applies to `Referer`, spliced in right
    /// after the `sec-fetch-*` group (Chrome's wire position) from
    /// [`Request::referrer`] + [`Request::referrer_policy`]. A `Referer` the
    /// caller already set is never duplicated or overridden, so every existing
    /// caller that hand-writes the header stays byte-identical.
    pub fn to_bytes(&self) -> Result<Vec<u8>, NetError> {
        let meta_headers = match &self.fetch_metadata {
            Some(meta) => fetch_metadata::inject(&self.headers, meta),
            None => self.headers.clone(),
        };
        let mut headers = referrer::inject(
            &meta_headers,
            self.referrer.as_ref(),
            self.referrer_policy,
            &self.url,
        );
        // KYVELIX-W119A: Chrome writes `Host` first on the wire.
        let host = if headers.contains("Host") {
            None
        } else {
            Some(urlh::host_header(&self.url)?)
        };
        // KYVELIX-W119A: Chrome sends no `Content-Length` at all on a bodyless
        // GET/HEAD (verified on every captured request). Emitting
        // `Content-Length: 0` was a wire-level fingerprint divergence.
        let bodyless = matches!(self.method.as_str(), "GET" | "HEAD" | "OPTIONS" | "TRACE");
        let generated_cl = if headers.contains("Transfer-Encoding") {
            headers.remove("Content-Length");
            false
        } else if !headers.contains("Content-Length") && !(bodyless && self.body.is_empty()) {
            true
        } else {
            false
        };
        let mut raw = String::new();
        if let Some(h) = &host {
            raw.push_str("Host: ");
            raw.push_str(h);
            raw.push_str("\r\n");
        }
        // KYVELIX-WKA29: Chrome 131 writes `Connection: keep-alive` as the
        // SECOND header of every direct HTTP/1.1 request — on a fresh socket
        // and on a pooled one, over both `http://` and `https://`. Captured on
        // the wire from Chrome-for-Testing 131.0.6778.204 against the WKA29
        // TLS fixture (`crates/net/tests/identity/reference/chrome131-identity.json`,
        // `h1.header_order`) and already recorded positionally in
        // `tests/fixtures/request-will-be-sent/wire-order.json`
        // (`Host, Connection, ...`). Omitting it made our head diverge at the
        // second header of every H1 request. A caller that sets its own
        // `Connection` (e.g. `close`, or the WebSocket upgrade — which builds
        // its head separately) is left untouched, and proxied absolute-form
        // requests keep Chrome's `Proxy-Connection` shape instead.
        if !self.absolute_form && !headers.contains("Connection") {
            raw.push_str("Connection: keep-alive\r\n");
        }
        if generated_cl {
            raw.push_str("Content-Length: ");
            raw.push_str(&self.body.len().to_string());
            raw.push_str("\r\n");
        }
        raw.push_str(&headers.to_raw());
        // KYVELIX-W155A: absolute-form for a plaintext hop through an HTTP
        // proxy; origin-form everywhere else. The two forms differ ONLY in the
        // request target — `Host` above is the origin's authority either way.
        let target = if self.absolute_form {
            urlh::absolute_form(&self.url)
        } else {
            urlh::request_target(&self.url)
        };
        let head = format!("{} {} HTTP/1.1\r\n{}\r\n", self.method, target, raw);
        let mut out = head.into_bytes();
        out.extend_from_slice(&self.body);
        Ok(out)
    }
}

/// A parsed response (body fully buffered — M4 simplicity; streaming comes with fan-out).
#[derive(Debug, Clone)]
pub struct Response {
    pub status: u16,
    pub reason: String,
    pub http_minor: u8,
    pub headers: Headers,
    pub body: Vec<u8>,
    /// Peer allows connection reuse and no framing is body-delimited-by-close.
    pub keep_alive: bool,
}

impl Response {
    pub fn ok(&self) -> bool {
        (200..300).contains(&self.status)
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name)
    }

    pub fn is_redirect(&self) -> bool {
        matches!(self.status, 301 | 302 | 303 | 307 | 308)
    }
}

/// Parsed status line + headers ("the head").
#[derive(Debug, Clone)]
pub struct Head {
    pub status: u16,
    pub reason: String,
    pub http_minor: u8,
    pub headers: Headers,
}

/// Try to parse a response head from `buf`.
/// `Ok(None)` = need more bytes; `Ok(Some((head, consumed)))` when the blank line arrived.
///
/// KYVELIX-W165A: the status line and every header line may end in `CRLF` or a
/// single `LF` (RFC 9112 §2.2 — "a recipient MAY recognize a single LF as a
/// line terminator and ignore any preceding CR"); a bare `CR` is invalid and
/// errors. A `NUL` anywhere in the status line or in a header name/value is
/// rejected (RFC 9110 §5.5) on this — the shared — response path.
pub fn parse_head(buf: &[u8]) -> Result<Option<(Head, usize)>, NetError> {
    let Some((line_len, line_used)) = crate::headers::find_line_end(buf)? else {
        return Ok(None);
    };
    let (status, reason, http_minor) = parse_status_line(&buf[..line_len])?;
    let Some((headers, hl_consumed)) = Headers::parse_block(&buf[line_used..])? else {
        return Ok(None);
    };
    Ok(Some((
        Head {
            status,
            reason,
            http_minor,
            headers,
        },
        line_used + hl_consumed,
    )))
}

/// Parse `HTTP-version SP status-code SP [ reason-phrase ]` from one complete
/// status line (no terminator).
///
/// KYVELIX-W165A: the version is `HTTP/` DIGIT "." DIGIT (RFC 9112 §2.3 ABNF,
/// any version — not just 1.x); the status code is **1–3 ASCII digits** with
/// leading zeros allowed (`077` → 77), matching the WHATWG fetch status-line
/// parse exercised by WPT `fetch/h1-parsing/status-code.window.js` (`0 OK`,
/// `099 HELLO` and `200` are valid; `1000 BOO`, `0200 BOO`, `-200 TEST`, `0xA`
/// and `C8` are network errors). Exactly one SP separates version from code
/// (the WPT `h1-parsing` table rejects SP/HTAB there); the reason phrase is
/// whatever follows the next SP and may be empty.
fn parse_status_line(line: &[u8]) -> Result<(u16, String, u8), NetError> {
    // RFC 9110 §5.5: NUL in the status line (incl. the reason phrase) is invalid.
    if line.contains(&b'\0') {
        return Err(NetError::MalformedHttp("NUL in status line".into()));
    }
    let line = std::str::from_utf8(line)
        .map_err(|_| NetError::MalformedHttp("non-utf8 status line".into()))?;
    let Some((version, rest)) = line.split_once(' ') else {
        return Err(NetError::MalformedHttp(format!("bad status line {line:?}")));
    };
    let vb = version.as_bytes();
    if vb.len() != 8
        || &vb[..5] != b"HTTP/"
        || !vb[5].is_ascii_digit()
        || vb[6] != b'.'
        || !vb[7].is_ascii_digit()
    {
        return Err(NetError::MalformedHttp(format!("bad status line {line:?}")));
    }
    let http_minor = vb[7] - b'0';
    let (code, reason) = match rest.split_once(' ') {
        Some((c, r)) => (c, r),
        None => (rest, ""),
    };
    if code.is_empty() || code.len() > 3 || !code.bytes().all(|b| b.is_ascii_digit()) {
        return Err(NetError::MalformedHttp(format!("bad status code {code:?}")));
    }
    let status: u16 = code
        .parse()
        .map_err(|_| NetError::MalformedHttp(format!("bad status code {code:?}")))?;
    Ok((status, reason.to_string(), http_minor))
}

/// Parse a head from a buffer the peer terminated by **closing the
/// connection** — no blank line ever arrived (WPT
/// `fetch/h1-parsing/status-code.py` sends `HTTP/1.1 <code> <reason>\n<headers>\n`
/// and hangs up; browsers resolve that response instead of erroring).
///
/// Requires at least one *complete* status line; every complete header line
/// that arrived is kept and a trailing partial line is dropped. Anything less
/// (an empty or half-arrived status line) is still `EOF before response head`.
/// Returns `(head, consumed)` so the caller can drop those bytes from its
/// buffer — otherwise the raw head text would be fed to the body decoder.
fn parse_head_at_eof(buf: &[u8]) -> Result<(Head, usize), NetError> {
    let Some((line_len, mut pos)) = crate::headers::find_line_end(buf)? else {
        return Err(NetError::MalformedHttp("EOF before response head".into()));
    };
    let (status, reason, http_minor) = parse_status_line(&buf[..line_len])?;
    let mut headers = Headers::new();
    // Consume the complete header lines that arrived; stop at the first
    // incomplete one (or a blank line, which `parse_head` would have caught).
    while let Some((line_len, used)) = crate::headers::find_line_end(&buf[pos..])? {
        let line = &buf[pos..pos + line_len];
        pos += used;
        if line.is_empty() {
            break;
        }
        let (name, value) = crate::headers::parse_header_line(line)?;
        headers.append(name, value);
    }
    Ok((
        Head {
            status,
            reason,
            http_minor,
            headers,
        },
        pos,
    ))
}

/// Body framing implied by head + request method.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BodyMode {
    /// HEAD / 1xx / 204 / 304.
    NoBody,
    ContentLength(u64),
    Chunked,
    /// Read until EOF (connection close is the delimiter).
    UntilClose,
}

/// Every `Content-Length` value on the head, reconciled per RFC 9110 §8.6.
///
/// A field-value may itself be a comma-separated list, and a message may carry
/// several `Content-Length` header fields; the recipient MUST accept the
/// message only when **all** of the values are the same decimal number
/// (`Content-Length: 42, 42` or two `Content-Length: 42` fields) and MUST
/// otherwise reject it as invalid — differing values are the classic
/// request-smuggling shape, and a garbage value is a network error too (the
/// WHATWG fetch content-length parse; WPT `fetch/content-length/parsing.window.js`).
/// Returns `Ok(None)` when the head carries no `Content-Length` at all.
fn content_length(head: &Head) -> Result<Option<u64>, NetError> {
    let values = head.headers.get_all("Content-Length");
    if values.is_empty() {
        return Ok(None);
    }
    let mut found: Option<u64> = None;
    for raw in values {
        for part in raw.split(',') {
            let t = part.trim_matches(|c| c == ' ' || c == '\t');
            if t.is_empty() || !t.bytes().all(|b| b.is_ascii_digit()) {
                return Err(NetError::MalformedHttp(format!(
                    "bad content-length {raw:?}"
                )));
            }
            let n: u64 = t
                .parse()
                .map_err(|_| NetError::MalformedHttp(format!("bad content-length {raw:?}")))?;
            match found {
                None => found = Some(n),
                Some(prev) if prev != n => {
                    return Err(NetError::MalformedHttp(format!(
                        "conflicting content-length {prev} vs {n}"
                    )));
                }
                _ => {}
            }
        }
    }
    Ok(found)
}

fn body_mode(method: &str, head: &Head) -> Result<BodyMode, NetError> {
    if method.eq_ignore_ascii_case("HEAD")
        || (100..200).contains(&head.status)
        || head.status == 204
        || head.status == 304
    {
        return Ok(BodyMode::NoBody);
    }
    // RFC 9112 §6.1: chunked as any transfer coding on the head means the body
    // is chunk-framed (Transfer-Encoding overrides Content-Length, §6.1 step 3).
    let chunked = head.headers.get_all("Transfer-Encoding").iter().any(|te| {
        te.to_ascii_lowercase()
            .split(',')
            .any(|t| t.trim() == "chunked")
    });
    if chunked {
        return Ok(BodyMode::Chunked);
    }
    if let Some(n) = content_length(head)? {
        return Ok(BodyMode::ContentLength(n));
    }
    Ok(BodyMode::UntilClose)
}

/// KYVELIX-W354A: whether this response's body is markup the preload scanner
/// can read as it arrives.
///
fn peer_keep_alive(head: &Head, mode: BodyMode) -> bool {
    let conn = head
        .headers
        .get("Connection")
        .unwrap_or_default()
        .to_ascii_lowercase();
    let keep = if conn.contains("close") {
        false
    } else if conn.contains("keep-alive") {
        true
    } else {
        head.http_minor >= 1
    };
    keep && mode != BodyMode::UntilClose
}

/// Chunked-decoder state (RFC 9112 §7.1: `chunked-body = *chunk last-chunk trailer-section`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChunkState {
    /// Expecting a `chunk-size [ chunk-ext ]` line.
    SizeLine,
    /// Reading `chunk_left` more bytes of chunk data.
    Data,
    /// Expecting the CRLF (or lone LF) that terminates the chunk data.
    PostData,
    /// Terminal chunk seen; consuming trailer lines up to the blank line.
    Trailer,
}

/// Incremental body decoder. Feed bytes; polls return consumed count and done flag.
pub struct BodyDecoder {
    mode: BodyMode,
    out: Vec<u8>,
    remaining: u64,  // ContentLength bytes left
    chunk_left: u64, // Data: bytes left in the current chunk
    chunk_state: ChunkState,
    saw_eof: bool,
}

impl BodyDecoder {
    fn new(mode: BodyMode) -> Self {
        let remaining = match mode {
            BodyMode::ContentLength(n) => n,
            _ => 0,
        };
        Self {
            mode,
            out: Vec::new(),
            remaining,
            chunk_left: 0,
            chunk_state: ChunkState::SizeLine,
            saw_eof: false,
        }
    }

    /// Feed a slice; returns bytes consumed. Check `done()` after each feed.
    fn feed(&mut self, buf: &[u8]) -> Result<usize, NetError> {
        match self.mode {
            BodyMode::NoBody => Ok(0),
            BodyMode::ContentLength(_) => {
                let take = (self.remaining as usize).min(buf.len());
                self.out.extend_from_slice(&buf[..take]);
                self.remaining -= take as u64;
                Ok(take)
            }
            BodyMode::UntilClose => {
                self.out.extend_from_slice(buf);
                Ok(buf.len())
            }
            BodyMode::Chunked => self.feed_chunked(buf),
        }
    }

    /// KYVELIX-W165A: explicit state machine (the old `u64::MAX - 1` sentinel
    /// for "awaiting the post-chunk CRLF" conflated a real chunk size with a
    /// parser state and mis-consumed on split feeds). Chunk-size lines, the
    /// post-chunk terminator and trailer lines all accept `CRLF` or a lone
    /// `LF` and reject a bare `CR` (RFC 9112 §2.2); chunk extensions after
    /// `;` are ignored (RFC 9112 §7.1.1); trailers are ordinary header fields,
    /// so a NUL in one is rejected like any other header value.
    fn feed_chunked(&mut self, buf: &[u8]) -> Result<usize, NetError> {
        let mut pos = 0usize;
        while pos < buf.len() {
            match self.chunk_state {
                ChunkState::Data => {
                    let take = (self.chunk_left as usize).min(buf.len() - pos);
                    self.out.extend_from_slice(&buf[pos..pos + take]);
                    pos += take;
                    self.chunk_left -= take as u64;
                    if self.chunk_left == 0 {
                        self.chunk_state = ChunkState::PostData;
                    }
                }
                ChunkState::PostData => {
                    // The CRLF after the chunk data; a lone LF is accepted too.
                    match buf[pos] {
                        b'\n' => {
                            pos += 1;
                            self.chunk_state = ChunkState::SizeLine;
                        }
                        b'\r' => {
                            if pos + 1 >= buf.len() {
                                break; // need one more byte to decide CRLF vs bare CR
                            }
                            if buf[pos + 1] != b'\n' {
                                return Err(NetError::MalformedHttp(
                                    "missing CRLF after chunk".into(),
                                ));
                            }
                            pos += 2;
                            self.chunk_state = ChunkState::SizeLine;
                        }
                        _ => {
                            return Err(NetError::MalformedHttp("missing CRLF after chunk".into()));
                        }
                    }
                }
                ChunkState::SizeLine => {
                    let Some((line_len, used)) = crate::headers::find_line_end(&buf[pos..])? else {
                        break; // chunk-size line not fully arrived
                    };
                    let size = parse_chunk_size(&buf[pos..pos + line_len])?;
                    pos += used;
                    if size == 0 {
                        self.chunk_state = ChunkState::Trailer;
                    } else {
                        self.chunk_left = size;
                        self.chunk_state = ChunkState::Data;
                    }
                }
                ChunkState::Trailer => {
                    // Trailer lines up to (and including) the blank line.
                    let Some((_, used)) = Headers::parse_block(&buf[pos..])? else {
                        break; // trailer section not fully arrived
                    };
                    pos += used;
                    self.saw_eof = true; // reuse flag as "done"
                    break;
                }
            }
        }
        Ok(pos)
    }

    fn done(&self) -> bool {
        match self.mode {
            BodyMode::NoBody => true,
            BodyMode::ContentLength(_) => self.remaining == 0,
            BodyMode::Chunked => self.saw_eof,
            BodyMode::UntilClose => self.saw_eof,
        }
    }

    fn mark_eof(&mut self) -> Result<(), NetError> {
        match self.mode {
            BodyMode::UntilClose => {
                self.saw_eof = true;
                Ok(())
            }
            BodyMode::NoBody => Ok(()),
            // KYVELIX-W165A: a premature EOF inside a framed body is an error,
            // never a clean end — a Content-Length body that stops short (WPT
            // `fetch/content-length/too-long.window.js`) and a chunked body
            // whose terminal chunk or trailers never arrive both fail here.
            _ => Err(NetError::MalformedHttp("unexpected EOF inside body".into())),
        }
    }
}

/// Parse one `chunk-size [ chunk-ext ]` line (no terminator) per RFC 9112 §7.1.1.
/// Everything from the first `;` on is a chunk extension and is ignored; the
/// size itself must be 1+ ASCII hex digits (a leading `+`, `0x` prefix,
/// whitespace inside, or an empty size are all invalid).
fn parse_chunk_size(line: &[u8]) -> Result<u64, NetError> {
    let line = std::str::from_utf8(line)
        .map_err(|_| NetError::MalformedHttp("non-utf8 chunk size".into()))?;
    let size_hex = line
        .split(';')
        .next()
        .unwrap_or("")
        .trim_matches(|c| c == ' ' || c == '\t');
    if size_hex.is_empty() || !size_hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(NetError::MalformedHttp(format!("bad chunk size {line:?}")));
    }
    u64::from_str_radix(size_hex, 16)
        .map_err(|_| NetError::MalformedHttp(format!("bad chunk size {line:?}")))
}

/// A bidirectional transport: plain TCP, TLS-over-TCP, or proxy tunnel.
pub trait Io: Read + Write + Send {}
impl<T: Read + Write + Send> Io for T {}

/// One keep-alive H1 connection over a boxed transport.
pub struct H1Conn {
    io: Box<dyn Io>,
    /// Bytes read past the current parse frontier.
    stash: Vec<u8>,
    /// KYVELIX-W181A: interim (1xx) responses the peer sent before the final
    /// one on this connection, in arrival order — Early Hints (RFC 8297).
    /// Cleared at the start of every [`H1Conn::roundtrip`], because a pooled
    /// keep-alive connection serves many requests and each response's interim
    /// blocks belong to that response alone.
    early_hints: Vec<EarlyHint>,
    /// KYVELIX-W339A: elapsed time from this round-trip's first socket read
    /// to the first response byte, i.e. the transport-level TTFB. `None` until
    /// a response head starts arriving; drained by
    /// [`H1Conn::take_first_byte_latency`] so the client can record it.
    first_byte: Option<Duration>,
    /// KYVELIX-W378A: when the current response head (status + headers)
    /// finished parsing. Drained by [`H1Conn::take_headers_at`] so the client
    /// can split `t_headers` from `t_transfer`.
    headers_done: Option<Instant>,
    /// KYVELIX-W351A: when the current request's response was first asked
    /// for. `send_request` clears it; `read_response` stamps it once, so the
    /// TTFB of a member of a concurrent group is measured from the read that
    /// collected it rather than from the write (which, in a group, happened
    /// while earlier members were still in flight).
    read_start: Option<Instant>,
}

/// Pool key: `(scheme, host, port, proxy?, partition?)`.
///
/// KYVELIX-W252A: the fifth element is the network partition key (Fetch's
/// "network partition key", Chrome's `NetworkIsolationKey`'s top-frame site)
/// — a socket opened under one partition is never handed to a request
/// carrying another, even to the same origin. `None` means "unpartitioned",
/// which is only correct for a caller that has no frame context at all; the
/// client always fills it in from [`crate::partition::key_for_request`].
pub type PoolKey = (String, String, u16, Option<String>, Option<String>);

#[derive(Default)]
pub struct Pool {
    idle: HashMap<PoolKey, Vec<H1Conn>>,
}

impl Pool {
    pub fn take(&mut self, key: &PoolKey) -> Option<H1Conn> {
        self.idle.get_mut(key).and_then(Vec::pop)
    }

    pub fn put(&mut self, key: PoolKey, conn: H1Conn) {
        // Chrome idles up to 6 H1 conns per origin.
        const MAX_IDLE: usize = 6;
        let v = self.idle.entry(key).or_default();
        if v.len() < MAX_IDLE {
            v.push(conn);
        }
    }
}

impl H1Conn {
    pub fn new(io: Box<dyn Io>) -> Self {
        Self {
            io,
            stash: Vec::new(),
            early_hints: Vec::new(),
            first_byte: None,
            headers_done: None,
            read_start: None,
        }
    }

    /// KYVELIX-W181A: the interim (1xx) responses recorded during the last
    /// [`H1Conn::roundtrip`], in arrival order — `HTTP/1.1 103 Early Hints`
    /// blocks with their `Link: rel=preload` hints (RFC 8297). Empty when the
    /// server sent none.
    pub fn early_hints(&self) -> &[EarlyHint] {
        &self.early_hints
    }

    /// KYVELIX-W181A: drain the interim responses recorded during the last
    /// [`H1Conn::roundtrip`]. The CDP hook for `Network` Early Hints events.
    pub fn take_early_hints(&mut self) -> Vec<EarlyHint> {
        std::mem::take(&mut self.early_hints)
    }

    /// KYVELIX-W339A: take this connection's transport-level TTFB for the last
    /// round-trip (time from the round-trip's first socket read to the first
    /// response byte). `None` if the response was already buffered or the hop
    /// never got to a read. Draining lets a pooled connection report one TTFB
    /// per request it serves.
    pub fn take_first_byte_latency(&mut self) -> Option<Duration> {
        self.first_byte.take()
    }

    /// KYVELIX-W378A: take the instant the last response's head finished
    /// parsing (first byte → head complete is `t_headers`).
    pub fn take_headers_at(&mut self) -> Option<Instant> {
        self.headers_done.take()
    }

    /// Record one interim (1xx) head. Capped so a peer that streams interim
    /// blocks forever cannot grow the queue without bound; the blocks are
    /// still skipped either way.
    fn record_early_hint(&mut self, head: Head) {
        if self.early_hints.len() >= MAX_EARLY_HINTS_PER_CONN {
            return;
        }
        self.early_hints
            .push(EarlyHint::from_headers(head.status, head.headers));
    }

    fn fill(&mut self) -> Result<usize, NetError> {
        let mut chunk = [0u8; 16 * 1024];
        // KYVELIX-W682A: an interrupted read is NOT an I/O failure.
        //
        // The JSC backend's API lock suspends every *peer* thread with
        // `pthread_kill(SIGUSR1)` whenever one thread is inside the engine
        // (measured on pin 19c8b8d8: 1,556 SIGUSR1 deliveries in a 20-tab
        // pool). A document fetch runs on a tokio blocking-pool thread, so
        // its `recvfrom` — this call, in 16 KiB chunks — is interrupted at
        // an arbitrary moment and returns EINTR. std's contract for
        // `ErrorKind::Interrupted` is "retry the call"; propagating it turned
        // one signal into one fatal `NetError::Io`, which the dispatcher
        // reported as `net::ERR_CONNECTION_FAILED`, and because the W468A
        // non-blocking `Page.navigate` has already answered the request the
        // navigation was dropped without an `errorText` — the tab stayed at
        // about:blank. Measured before this fix on the frozen artifact:
        // 50-tab JSC pools lost exactly as many tabs as they took EINTRs
        // (5/5 and 6/6 across two strace runs) while QuickJS saw 0 EINTR and
        // lost 0/50 tabs.
        //
        // KYVELIX-W690A: the retry is bounded (see the arm below).
        const MAX_EINTR_RETRIES: u32 = 64;
        let mut interrupts = 0u32;
        let n = loop {
            match self.io.read(&mut chunk) {
                Ok(n) => break n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {
                    // KYVELIX-W690A: bound the in-place retry. A continuous
                    // signal storm (a peer thread suspended inside the JSC
                    // engine re-delivering SIGUSR1 faster than this read
                    // returns) must not spin here forever. Past the cap the
                    // interrupt surfaces as an I/O error; the pooled
                    // stale-retry will not replay it (no response byte was
                    // produced — `stale_retry_allowed`), so the failure is
                    // reported to the caller instead of silently spinning.
                    interrupts += 1;
                    if interrupts >= MAX_EINTR_RETRIES {
                        return Err(NetError::Io(e));
                    }
                    // Yield briefly once the storm is clearly sustained, so a
                    // livelock cannot keep the CPU from the thread that is
                    // expected to release us.
                    if interrupts >= 16 {
                        std::thread::sleep(std::time::Duration::from_micros(200));
                    }
                    continue;
                }
                Err(e) => return Err(NetError::Io(e)),
            }
        };
        self.stash.extend_from_slice(&chunk[..n]);
        Ok(n)
    }

    /// Send `req` and read the full response — the single-request form, which
    /// is the composition of the two halves ([`H1Conn::send_request`] +
    /// [`H1Conn::read_response`]) a concurrent group uses separately.
    ///
    /// KYVELIX-W181A: interim (1xx) responses — `HTTP/1.1 103 Early Hints`
    /// blocks with their `Link: rel=preload` hints (RFC 8297) — are parsed the
    /// same way as on HTTP/2: recorded via [`H1Conn::record_early_hint`] and
    /// skipped, and the read continues to the final response (RFC 9110 §15.2).
    /// Drain them with [`H1Conn::take_early_hints`] once the roundtrip returns.
    pub fn roundtrip(&mut self, req: &Request) -> Result<Response, NetError> {
        self.send_request(req)?;
        self.read_response(&req.method)
    }

    /// KYVELIX-W351A + W354A: send `req` and read its response with the body
    /// streamed to `sink` — the streaming composition of
    /// [`H1Conn::send_request`] and [`H1Conn::read_response_with_sink`] the
    /// preload scanner's document download uses.
    pub fn roundtrip_with_sink(
        &mut self,
        req: &Request,
        sink: BodyChunkSink<'_>,
    ) -> Result<Response, NetError> {
        self.send_request(req)?;
        self.read_response_with_sink(&req.method, sink)
    }

    /// KYVELIX-W351A: write `req` to the connection WITHOUT waiting for its
    /// response — the send half of [`H1Conn::roundtrip`], split out so a
    /// concurrent group can write every request on its own connection before
    /// reading any response (Chrome's per-origin connection fan-out).
    ///
    /// A pooled keep-alive carrying an unread response from an earlier
    /// request would corrupt the wire: the caller must only send on a
    /// connection whose previous `read_response` has returned.
    pub fn send_request(&mut self, req: &Request) -> Result<(), NetError> {
        // KYVELIX-W339A: one TTFB per round-trip on this (possibly pooled)
        // connection, measured from the instant this connection's response is
        // asked for (see [`H1Conn::read_response`]).
        self.first_byte = None;
        self.headers_done = None;
        self.read_start = None;
        self.io.write_all(&req.to_bytes()?)?;
        self.io.flush()?;
        Ok(())
    }

    /// KYVELIX-W351A: read the full response of the request last written by
    /// [`H1Conn::send_request`] — the read half of
    /// [`H1Conn::roundtrip`], callable once the whole concurrent group has
    /// been written.
    ///
    /// KYVELIX-W181A: interim (1xx) responses — `HTTP/1.1 103 Early Hints`
    /// blocks with their `Link: rel=preload` hints (RFC 8297) — are parsed the
    /// same way as on HTTP/2: recorded via [`H1Conn::record_early_hint`] and
    /// skipped, and the read continues to the final response (RFC 9110 §15.2).
    /// Drain them with [`H1Conn::take_early_hints`] once the read returns.
    ///
    /// `method` is the request's method (the peer's body framing depends on
    /// it) and is all the response needs from it.
    pub fn read_response(&mut self, method: &str) -> Result<Response, NetError> {
        self.read_response_common(method, None)
    }

    /// KYVELIX-W354A: [`H1Conn::read_response`] with the body streamed to
    /// `sink` as it arrives — the read half of the preload scanner's document
    /// download (`net::preload::PreloadScanner`).
    ///
    /// `sink` sees exactly the bytes `read_response` would buffer, in wire
    /// order, one call per feed that produced complete body bytes; the returned
    /// [`Response`] is byte-identical to the non-streaming read. A body the
    /// scanner cannot read (content-ENCODED, or a content type that is not
    /// markup) is simply not fed — the buffered response is unchanged either
    /// way, so the only thing such a document loses is the speculative overlap.
    pub fn read_response_with_sink(
        &mut self,
        method: &str,
        sink: BodyChunkSink<'_>,
    ) -> Result<Response, NetError> {
        self.read_response_common(method, Some(sink))
    }

    fn read_response_common(
        &mut self,
        method: &str,
        mut sink: Option<BodyChunkSink<'_>>,
    ) -> Result<Response, NetError> {
        // The TTFB clock starts when this connection's response is asked for:
        // a concurrent group's members are read in issue order, so measuring
        // from the write would charge the earlier members' server think time
        // to the later ones.
        let rt_start = *self.read_start.get_or_insert_with(Instant::now);
        // Each roundtrip starts with an empty hint queue: a pooled keep-alive
        // connection serves many requests, and the interim blocks belong to the
        // response that carried them.
        self.early_hints.clear();

        // KYVELIX-W165A: `head_eof` records that the peer terminated the head
        // by closing the connection (no blank line ever arrived). Such a
        // connection is dead, so it must never re-enter the keep-alive pool.
        let (head, head_eof) = loop {
            // A head parse straight out of already-buffered bytes means the
            // peer's first byte arrived before this round-trip's first read
            // (a pipelined response): TTFB reads as ~0.
            if self.first_byte.is_none() && !self.stash.is_empty() {
                self.first_byte = Some(Duration::ZERO);
            }
            if let Some((head, used)) = parse_head(&self.stash)? {
                self.stash.drain(..used);
                // Skip 1xx informational (other than 101) per RFC 9110 §15.2.
                if (100..200).contains(&head.status) && head.status != 101 {
                    // KYVELIX-W181A: an interim response is never the answer —
                    // keep it as an early hint and keep reading for the final
                    // head. Its headers never reach the final `Response`.
                    self.record_early_hint(head);
                    continue;
                }
                break (head, false);
            }
            let n = self.fill()?;
            if self.first_byte.is_none() {
                self.first_byte = Some(rt_start.elapsed());
            }
            if n == 0 {
                // EOF mid-head: accept a head whose status line is complete
                // (a server that closes without the blank line — WPT
                // `fetch/h1-parsing/status-code.py`), reject anything less.
                let (head, used) = parse_head_at_eof(&self.stash)?;
                self.stash.drain(..used);
                break (head, true);
            }
            if self.stash.len() > 512 * 1024 {
                return Err(NetError::MalformedHttp("response head too large".into()));
            }
        };

        // KYVELIX-W378A: the head is fully parsed — the boundary between the
        // response-header wait and body transfer.
        self.headers_done = Some(Instant::now());

        let mode = body_mode(method, &head)?;
        let keep_alive = peer_keep_alive(&head, mode) && !head_eof;

        // KYVELIX-W362A/W378A: arm the preload scanner. Plaintext HTML feeds
        // the sink directly; a content-encoded HTML document (gzip/deflate/br/
        // zstd) gets a streaming decoder so DECODED markup reaches the scanner
        // mid-download. A non-HTML or dictionary-coded body leaves the sink
        // unarmed (the buffered response is unchanged either way).
        let content_type_html = head
            .headers
            .get("Content-Type")
            .map(|v| {
                let mime = v.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
                mime.is_empty() || mime == "text/html" || mime == "application/xhtml+xml"
            })
            .unwrap_or(true);
        let mut streaming_decoder: Option<StreamingDecoder> = None;
        let mut scanner_sink: Option<BodyChunkSink<'_>> = None;
        if sink.is_some() && content_type_html {
            let mut armed = false;
            if let Some(value) = head.headers.get("Content-Encoding") {
                let codings = parse_content_encoding(value).unwrap_or_default();
                let decodable = codings.iter().any(|c| {
                    matches!(
                        c,
                        ContentCoding::Gzip
                            | ContentCoding::Br
                            | ContentCoding::Zstd
                            | ContentCoding::Deflate
                    )
                });
                if decodable {
                    // KYVELIX-W387A: the buffered arm leaves the sink unarmed.
                    if crate::content_encoding::streaming_decode_enabled() {
                        if let Ok(Some(sd)) = StreamingDecoder::new(&codings) {
                            streaming_decoder = Some(sd);
                            scanner_sink = sink.take();
                        }
                    }
                    armed = true;
                }
            }
            if !armed && markup_scannable(&head.headers) {
                scanner_sink = sink.take();
            }
        }

        let mut dec = BodyDecoder::new(mode);
        // Feed what the head peek over-read.
        let mut mark = dec.out.len();
        let mut consumed = dec.feed(&self.stash)?;
        self.stash.drain(..consumed);
        if let Some(s) = scanner_sink.as_deref_mut() {
            if let Some(ref mut sd) = streaming_decoder {
                // Feed compressed data to streaming decoder, which calls the original sink with decoded data.
                // KYVELIX-W502A: propagate decode errors instead of swallowing them.
                let decoded = sd.feed(&dec.out[mark..])?;
                if !decoded.is_empty() {
                    s(&decoded);
                }
            } else {
                s(&dec.out[mark..]);
            }
        }
        mark = dec.out.len();
        while !dec.done() {
            // KYVELIX-W165A: refill whenever the decoder made no progress.
            // The old loop only refilled on an EMPTY stash, so a non-empty
            // stash holding a partial chunk-size line (feed consumed 0) spun
            // forever instead of reading the rest of the line.
            if consumed == 0 || self.stash.is_empty() {
                if self.fill()? == 0 {
                    dec.mark_eof()?;
                    break;
                }
            }
            consumed = dec.feed(&self.stash)?;
            self.stash.drain(..consumed);
            if let Some(s) = scanner_sink.as_deref_mut() {
                // KYVELIX-W354A: the bytes that just completed — the region
                // this feed added, in wire order.
                if let Some(ref mut sd) = streaming_decoder {
                    let decoded = sd.feed(&dec.out[mark..])?;
                    if !decoded.is_empty() {
                        s(&decoded);
                    }
                } else {
                    s(&dec.out[mark..]);
                }
            }
            mark = dec.out.len();
        }
        if !dec.done() {
            dec.mark_eof()?;
        }
        // Finish streaming decoder to flush any remaining decoded bytes.
        if let Some(ref mut sd) = streaming_decoder {
            let decoded = sd.finish()?;
            if let Some(s) = scanner_sink.as_deref_mut() {
                if !decoded.is_empty() {
                    s(&decoded);
                }
            }
        }

        // KYVELIX-W69: `stash` keeps its allocation capacity after
        // `drain(..)`, so a keep-alive connection that just served a large
        // body stayed resident in the pool with a body-sized buffer. Free
        // the capacity when nothing is left over (the common case — no
        // pipelining, so a complete response consumes the whole stash).
        if self.stash.is_empty() {
            self.stash.shrink_to_fit();
        }

        Ok(Response {
            status: head.status,
            reason: head.reason,
            http_minor: head.http_minor,
            headers: head.headers,
            body: dec.out,
            keep_alive,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    /// Fake socket: reads preloaded inbound bytes, captures (and ignores) writes.
    struct MockIo {
        inbound: Cursor<Vec<u8>>,
        written: Vec<u8>,
    }
    impl Read for MockIo {
        fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
            self.inbound.read(b)
        }
    }
    impl Write for MockIo {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.written.extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn conn_on(bytes: &[u8]) -> H1Conn {
        H1Conn::new(Box::new(MockIo {
            inbound: Cursor::new(bytes.to_vec()),
            written: Vec::new(),
        }))
    }

    fn get_req() -> Request {
        Request::get(Url::parse("http://example.com/").unwrap())
    }

    #[test]
    fn request_serialization() {
        let mut r = Request::get(Url::parse("http://example.com/x?y=1").unwrap());
        r.body = b"hi".to_vec();
        let bytes = r.to_bytes().unwrap();
        let s = String::from_utf8(bytes).unwrap();
        assert!(s.starts_with("GET /x?y=1 HTTP/1.1\r\n"));
        assert!(s.contains("Host: example.com\r\n"));
        assert!(s.contains("Content-Length: 2\r\n"));
        assert!(s.ends_with("\r\n\r\nhi"));
    }

    // KYVELIX-W119A: Chrome sends no Content-Length on a bodyless GET.
    #[test]
    fn bodyless_get_has_no_content_length() {
        let r = Request::get(Url::parse("http://example.com/x").unwrap());
        let s = String::from_utf8(r.to_bytes().unwrap()).unwrap();
        assert!(!s.contains("Content-Length"));
        assert!(s.contains("Host: example.com\r\n"));
    }

    #[test]
    fn empty_post_keeps_zero_content_length() {
        let mut r = Request::get(Url::parse("http://example.com/x").unwrap());
        r.method = "POST".into();
        let s = String::from_utf8(r.to_bytes().unwrap()).unwrap();
        assert!(s.contains("Content-Length: 0\r\n"));
    }

    #[test]
    fn content_length_response() {
        let wire = b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello";
        let mut c = conn_on(wire);
        let r = c.roundtrip(&get_req()).unwrap();
        assert_eq!(r.status, 200);
        assert_eq!(r.body, b"hello");
        assert!(!r.keep_alive);
    }

    /// Socket that fails the first `n` reads with EINTR, then serves `bytes`.
    /// KYVELIX-W682A: the JSC backend's API lock SIGUSR1-suspends peer threads,
    /// so a blocking document read is interrupted at an arbitrary moment.
    struct EintrIo {
        inbound: Cursor<Vec<u8>>,
        interrupts: usize,
    }
    impl Read for EintrIo {
        fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
            if self.interrupts > 0 {
                self.interrupts -= 1;
                return Err(std::io::Error::from(std::io::ErrorKind::Interrupted));
            }
            self.inbound.read(b)
        }
    }
    impl Write for EintrIo {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    // KYVELIX-W682A: an interrupted read must be RETRIED, not surfaced as a
    // transport failure. Before the fix the head read aborted with
    // `NetError::Io(Interrupted)` → `net::ERR_CONNECTION_FAILED`, which the
    // non-blocking `Page.navigate` had already answered: the navigation was
    // silently dropped and the tab stayed at about:blank.
    #[test]
    fn interrupted_read_is_retried() {
        let wire = b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello";
        let mut c = H1Conn::new(Box::new(EintrIo {
            inbound: Cursor::new(wire.to_vec()),
            interrupts: 2,
        }));
        let r = c.roundtrip(&get_req()).expect("EINTR must not be fatal");
        assert_eq!(r.status, 200);
        assert_eq!(r.body, b"hello");
    }

    // =====================================================================
    // KYVELIX-W690A: EINTR at every read boundary — before any byte, inside
    // the head, and inside the body — plus a bound on the in-place retry.
    // The invariant throughout: no byte is lost and no byte is duplicated.
    // =====================================================================

    /// One scripted transport action. `Data` is served as a single `read`
    /// (up to the caller's buffer), `Eintr` is one interrupted `read`.
    enum Act {
        Data(Vec<u8>),
        Eintr,
    }

    /// Socket that replays a script of data segments and EINTRs.
    struct ScriptIo {
        acts: std::collections::VecDeque<Act>,
        cur: Vec<u8>,
        pos: usize,
    }
    impl ScriptIo {
        fn new(acts: Vec<Act>) -> Self {
            Self {
                acts: acts.into(),
                cur: Vec::new(),
                pos: 0,
            }
        }
    }
    impl Read for ScriptIo {
        fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
            loop {
                if self.pos < self.cur.len() {
                    let n = (self.cur.len() - self.pos).min(b.len());
                    b[..n].copy_from_slice(&self.cur[self.pos..self.pos + n]);
                    self.pos += n;
                    return Ok(n);
                }
                match self.acts.pop_front() {
                    Some(Act::Data(d)) => {
                        self.cur = d;
                        self.pos = 0;
                    }
                    Some(Act::Eintr) => {
                        return Err(std::io::Error::from(std::io::ErrorKind::Interrupted))
                    }
                    None => return Ok(0),
                }
            }
        }
    }
    impl Write for ScriptIo {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    const W690_WIRE: &[u8] =
        b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello";

    /// An interrupt *inside* the response head (after 10 head bytes) is
    /// retried in place: the head still parses and the body is intact.
    #[test]
    fn interrupted_mid_headers_read_is_retried() {
        let mut c = H1Conn::new(Box::new(ScriptIo::new(vec![
            Act::Data(W690_WIRE[..10].to_vec()),
            Act::Eintr,
            Act::Data(W690_WIRE[10..].to_vec()),
        ])));
        let r = c.roundtrip(&get_req()).expect("EINTR mid-head must not be fatal");
        assert_eq!(r.status, 200);
        assert_eq!(r.body, b"hello");
    }

    /// An interrupt *inside* the body, after two partial feeds, is retried in
    /// place: the buffered body and the streamed bytes are both exactly
    /// `hello` — the prefix is neither lost nor duplicated.
    #[test]
    fn interrupted_mid_body_read_is_retried_without_duplication() {
        let head_end = W690_WIRE
            .windows(4)
            .position(|w| w == b"\r\n\r\n".as_slice())
            .expect("head terminator")
            + 4;
        let mut c = H1Conn::new(Box::new(ScriptIo::new(vec![
            Act::Data(W690_WIRE[..head_end].to_vec()),
            Act::Data(b"he".to_vec()),
            Act::Eintr,
            Act::Eintr,
            Act::Data(b"llo".to_vec()),
        ])));
        let mut streamed = Vec::new();
        let r = c
            .roundtrip_with_sink(&get_req(), &mut |chunk: &[u8]| streamed.extend_from_slice(chunk))
            .expect("EINTR mid-body must not be fatal");
        assert_eq!(r.body, b"hello");
        assert_eq!(streamed, b"hello", "sink must see the body exactly once");
    }

    /// A sustained interrupt storm cannot spin forever: the in-place retry is
    /// capped and then surfaces as `NetError::Io(Interrupted)`.
    #[test]
    fn eintr_retry_is_bounded() {
        let acts = std::iter::repeat_with(|| Act::Eintr).take(1_000).collect();
        let mut c = H1Conn::new(Box::new(ScriptIo::new(acts)));
        let err = c
            .roundtrip(&get_req())
            .expect_err("an unbounded EINTR storm must terminate with an error");
        match err {
            NetError::Io(e) => assert_eq!(e.kind(), std::io::ErrorKind::Interrupted),
            other => panic!("expected NetError::Io(Interrupted), got {other:?}"),
        }
    }

    #[test]
    fn chunked_response() {
        let wire = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n\
                      4\r\nWiki\r\n5;ext=yes\r\npedia\r\n0\r\nX-T: v\r\n\r\n";
        let mut c = conn_on(wire);
        let r = c.roundtrip(&get_req()).unwrap();
        assert_eq!(r.body, b"Wikipedia");
        assert!(r.keep_alive);
    }

    #[test]
    fn close_delimited_body() {
        let wire = b"HTTP/1.0 200 OK\r\n\r\nabc";
        let mut c = conn_on(wire);
        let r = c.roundtrip(&get_req()).unwrap();
        assert_eq!(r.body, b"abc");
        assert!(!r.keep_alive);
    }

    #[test]
    fn head_and_redirect() {
        let wire = b"HTTP/1.1 301 Moved\r\nLocation: /x\r\nContent-Length: 0\r\n\r\n";
        let mut req = get_req();
        req.method = "HEAD".into();
        let mut c = conn_on(wire);
        let r = c.roundtrip(&req).unwrap();
        assert_eq!(r.status, 301);
        assert_eq!(r.header("Location"), Some("/x"));
        assert!(r.body.is_empty());
        assert!(r.keep_alive);
    }

    #[test]
    fn informational_1xx_skipped() {
        let wire = b"HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 200 OK\r\nContent-Length: 1\r\n\r\nX";
        let mut c = conn_on(wire);
        let r = c.roundtrip(&get_req()).unwrap();
        assert_eq!(r.status, 200);
        assert_eq!(r.body, b"X");
    }

    // =====================================================================
    // KYVELIX-W181A: interim (1xx) responses — Early Hints (RFC 8297).
    // =====================================================================

    #[test]
    fn interim_103_early_hints_collected() {
        let wire = b"HTTP/1.1 103 Early Hints\r\nLink: </s.css>; rel=preload; as=style\r\n\r\n\
                    HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhello";
        let mut c = conn_on(wire);
        let r = c.roundtrip(&get_req()).unwrap();
        // The final response is intact — the 103 is not the answer.
        assert_eq!(r.status, 200);
        assert_eq!(r.body, b"hello");
        // ... and its headers never leak into it.
        assert_eq!(r.header("link"), None);
        // The interim response is queued for the caller (CDP emits it).
        let hints = c.take_early_hints();
        assert_eq!(hints.len(), 1);
        assert_eq!(hints[0].status, 103);
        assert_eq!(hints[0].links.len(), 1);
        let link = &hints[0].links[0];
        assert_eq!(link.target, "/s.css");
        assert!(link.is_preload());
        assert_eq!(link.as_dest.as_deref(), Some("style"));
        // Drained: a second take is empty.
        assert!(c.take_early_hints().is_empty());
    }

    #[test]
    fn multiple_interim_blocks_collected_in_order() {
        // 100 Continue, then two 103s, then the final response.
        let wire = b"HTTP/1.1 100 Continue\r\n\r\n\
                    HTTP/1.1 103 Early Hints\r\nLink: </a.css>; rel=preload; as=style\r\n\r\n\
                    HTTP/1.1 103 Early Hints\r\nLink: </b.js>; rel=preload; as=script, </c>; rel=preconnect\r\n\r\n\
                    HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nhi";
        let mut c = conn_on(wire);
        let r = c.roundtrip(&get_req()).unwrap();
        assert_eq!(r.status, 200);
        assert_eq!(r.body, b"hi");
        let hints = c.take_early_hints();
        assert_eq!(hints.len(), 3);
        assert_eq!(hints[0].status, 100);
        assert!(hints[0].links.is_empty());
        assert_eq!(hints[1].status, 103);
        assert_eq!(hints[1].links[0].target, "/a.css");
        assert_eq!(hints[2].status, 103);
        assert_eq!(hints[2].links.len(), 2);
        assert_eq!(hints[2].links[0].target, "/b.js");
        assert!(hints[2].links[1].is_preconnect());
    }

    #[test]
    fn interim_103_then_redirect() {
        // Early Hints on a redirect: the hints still belong to the hop that
        // carried them, and the redirect is the final response.
        let wire = b"HTTP/1.1 103 Early Hints\r\nLink: </next.css>; rel=preload; as=style\r\n\r\n\
                    HTTP/1.1 301 Moved Permanently\r\nLocation: /next\r\nContent-Length: 0\r\n\r\n";
        let mut c = conn_on(wire);
        let r = c.roundtrip(&get_req()).unwrap();
        assert_eq!(r.status, 301);
        assert!(r.is_redirect());
        assert_eq!(r.header("Location"), Some("/next"));
        let hints = c.take_early_hints();
        assert_eq!(hints.len(), 1);
        assert_eq!(hints[0].links[0].target, "/next.css");
    }

    #[test]
    fn interim_headers_not_leaked_into_final() {
        let wire = b"HTTP/1.1 103 Early Hints\r\nX-Interim: 1\r\nLink: </a>; rel=preload\r\n\r\n\
                    HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n";
        let mut c = conn_on(wire);
        let r = c.roundtrip(&get_req()).unwrap();
        assert_eq!(r.status, 200);
        assert_eq!(r.header("X-Interim"), None);
        assert_eq!(r.header("link"), None);
        let hints = c.take_early_hints();
        assert_eq!(hints[0].headers.get("x-interim"), Some("1"));
    }

    #[test]
    fn interim_hints_cleared_between_roundtrips() {
        // A pooled keep-alive connection serves many requests: the interim
        // blocks of response #1 must not resurface on response #2.
        let wire = b"HTTP/1.1 103 Early Hints\r\nLink: </a>; rel=preload\r\n\r\n\
                    HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nhi\
                    HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";
        let mut c = conn_on(wire);
        let r1 = c.roundtrip(&get_req()).unwrap();
        assert_eq!(r1.body, b"hi");
        assert_eq!(c.take_early_hints().len(), 1);
        let r2 = c.roundtrip(&get_req()).unwrap();
        assert_eq!(r2.body, b"ok");
        assert!(c.early_hints().is_empty(), "hints do not carry over");
    }

    #[test]
    fn interim_101_upgrade_is_not_a_hint() {
        // 101 Switching Protocols is the one 1xx the client acts on itself;
        // it is not an interim response and must not be queued as one.
        let wire = b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\n\r\n";
        let mut c = conn_on(wire);
        let r = c.roundtrip(&get_req()).unwrap();
        assert_eq!(r.status, 101);
        assert!(c.early_hints().is_empty());
    }

    #[test]
    fn loopback_103_early_hints() {
        // Over a real socket: the server writes the 103 block and the final
        // response in one segment, exactly as an Early Hints origin does.
        let wire: &'static [u8] = b"HTTP/1.1 103 Early Hints\r\n\
                                   Link: </app.js>; rel=preload; as=script\r\n\
                                   Link: </w.css>; rel=preload; as=style, </cdn>; rel=preconnect\r\n\r\n\
                                   HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello";
        let mut c = H1Conn::new(Box::new(loopback_serve(wire)));
        let r = c.roundtrip(&get_req()).unwrap();
        assert_eq!(r.status, 200);
        assert_eq!(r.body, b"hello");
        let hints = c.take_early_hints();
        assert_eq!(hints.len(), 1);
        assert_eq!(hints[0].status, 103);
        assert_eq!(hints[0].links.len(), 3);
        assert_eq!(hints[0].links[0].target, "/app.js");
        assert_eq!(hints[0].links[0].as_dest.as_deref(), Some("script"));
        assert_eq!(hints[0].links[1].target, "/w.css");
        assert_eq!(hints[0].links[2].target, "/cdn");
        assert!(hints[0].links[2].is_preconnect());
    }

    #[test]
    fn parse_head_incremental() {
        assert!(parse_head(b"HTTP/1.1 200").unwrap().is_none());
        let buf = b"HTTP/1.1 404 Not Found\r\nA: b\r\n\r\nbody";
        let (h, used) = parse_head(buf).unwrap().unwrap();
        assert_eq!(h.status, 404);
        assert_eq!(h.reason, "Not Found");
        assert_eq!(&buf[used..], b"body");
    }

    #[test]
    fn pool_round_trip() {
        let mut p = Pool::default();
        let key: PoolKey = ("http".into(), "example.com".into(), 80, None, None);
        assert!(p.take(&key).is_none());
        p.put(key.clone(), conn_on(b""));
        assert!(p.take(&key).is_some());
    }

    // =====================================================================
    // KYVELIX-W165A: HTTP/1.1 response-parsing edge cases (WPT h1-parsing).
    // =====================================================================

    /// Socket that hands out at most `n` bytes per `read` — simulates a
    /// stream that splits a response across TCP segments.
    struct PiecewiseIo {
        inbound: Cursor<Vec<u8>>,
        chunk: usize,
    }
    impl Read for PiecewiseIo {
        fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
            let room = b.len().min(self.chunk);
            self.inbound.read(&mut b[..room])
        }
    }
    impl Write for PiecewiseIo {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn conn_piecewise(bytes: &[u8], chunk: usize) -> H1Conn {
        H1Conn::new(Box::new(PiecewiseIo {
            inbound: Cursor::new(bytes.to_vec()),
            chunk,
        }))
    }

    // ---- status line ----------------------------------------------------

    #[test]
    fn status_line_lf_only_terminator() {
        // RFC 9112 §2.2: a single LF is a valid line terminator.
        let buf = b"HTTP/1.1 200 OK\nA: b\n\nbody";
        let (h, used) = parse_head(buf).unwrap().unwrap();
        assert_eq!(h.status, 200);
        assert_eq!(h.reason, "OK");
        assert_eq!(h.headers.get("A"), Some("b"));
        assert_eq!(&buf[used..], b"body");
    }

    #[test]
    fn status_line_mixed_terminators() {
        // CRLF status line, LF header lines, LF blank line.
        let buf = b"HTTP/1.1 204 No Content\r\nA: b\nB: c\n\n";
        let (h, used) = parse_head(buf).unwrap().unwrap();
        assert_eq!(h.status, 204);
        assert_eq!(h.headers.get("A"), Some("b"));
        assert_eq!(h.headers.get("B"), Some("c"));
        assert_eq!(used, buf.len());
    }

    #[test]
    fn status_line_bare_cr_rejected() {
        // A CR not followed by LF invalidates the element (RFC 9112 §2.2).
        let err = parse_head(b"HTTP/1.1 200 OK\rA: b\r\n\r\n").unwrap_err();
        assert!(matches!(err, NetError::MalformedHttp(m) if m.contains("bare CR")));
        // ... and mid-status-line too.
        let err = parse_head(b"HTTP/1.1 200 OK\r\nA: b\rX: y\r\n\r\n").unwrap_err();
        assert!(matches!(err, NetError::MalformedHttp(m) if m.contains("bare CR")));
    }

    #[test]
    fn status_line_trailing_cr_needs_more_bytes() {
        // A lone trailing CR is ambiguous (CRLF vs bare CR): wait for more.
        assert!(parse_head(b"HTTP/1.1 200 OK\r").unwrap().is_none());
        assert!(parse_head(b"HTTP/1.1 200 OK\r\nA: b\r").unwrap().is_none());
    }

    #[test]
    fn status_line_nul_rejected() {
        let err = parse_head(b"HTTP/1.1 200 O\x00K\r\nA: b\r\n\r\n").unwrap_err();
        assert!(matches!(err, NetError::MalformedHttp(m) if m.contains("NUL")));
    }

    #[test]
    fn status_code_one_to_three_digits() {
        // WPT status-code.window.js: 1-3 ASCII digits, leading zeros allowed.
        for (code, want) in [("0", 0u16), ("5", 5), ("99", 99), ("077", 77), ("200", 200)] {
            let wire = format!("HTTP/1.1 {code} R\r\nA: b\r\n\r\n");
            let (h, _) = parse_head(wire.as_bytes()).unwrap().unwrap();
            assert_eq!(h.status, want, "code {code:?}");
        }
    }

    #[test]
    fn status_code_invalid_shapes_rejected() {
        // WPT status-code.window.js network-error rows.
        for code in ["1000", "0200", "-200", "0xA", "C8", "", "65736"] {
            let wire = format!("HTTP/1.1 {code} R\r\nA: b\r\n\r\n");
            assert!(
                parse_head(wire.as_bytes()).is_err(),
                "code {code:?} must be a network error"
            );
        }
    }

    #[test]
    fn status_line_any_http_version() {
        // RFC 9112 §2.3 ABNF allows any DIGIT "." DIGIT version; the minor
        // digit is the one after the dot (HTTP/2.0's minor is 0).
        for (ver, minor) in [
            ("HTTP/1.0", 0u8),
            ("HTTP/1.1", 1),
            ("HTTP/2.0", 0),
            ("HTTP/0.9", 9),
        ] {
            let wire = format!("{ver} 200 OK\r\nA: b\r\n\r\n");
            let (h, _) = parse_head(wire.as_bytes()).unwrap().unwrap();
            assert_eq!(h.http_minor, minor, "version {ver}");
        }
        for ver in [
            "HTTP/1",
            "HTTP/11",
            "HTTP/1.",
            "HTTP/.1",
            "HTTP/x.1",
            "HTTP /1.1",
        ] {
            let wire = format!("{ver} 200 OK\r\nA: b\r\n\r\n");
            assert!(parse_head(wire.as_bytes()).is_err(), "version {ver:?}");
        }
    }

    #[test]
    fn status_line_no_reason_phrase() {
        let (h, _) = parse_head(b"HTTP/1.1 200\r\nA: b\r\n\r\n")
            .unwrap()
            .unwrap();
        assert_eq!(h.status, 200);
        assert_eq!(h.reason, "");
    }

    #[test]
    fn eof_terminated_head_accepted() {
        // WPT fetch/h1-parsing/status-code.py: server sends
        // `HTTP/1.1 <code> <reason>\n<headers>\n` and closes — no blank line.
        let wire = b"HTTP/1.1 200 OK\nheader-parsing: is sad\n";
        let mut c = conn_on(wire);
        let r = c.roundtrip(&get_req()).unwrap();
        assert_eq!(r.status, 200);
        assert_eq!(r.header("header-parsing"), Some("is sad"));
        assert!(r.body.is_empty());
        // The peer hung up: never reusable.
        assert!(!r.keep_alive);
    }

    #[test]
    fn eof_terminated_head_partial_last_line_dropped() {
        let wire = b"HTTP/1.1 500 Err\nA: b\nX: partial";
        let mut c = conn_on(wire);
        let r = c.roundtrip(&get_req()).unwrap();
        assert_eq!(r.status, 500);
        assert_eq!(r.header("A"), Some("b"));
        assert_eq!(r.header("X"), None);
    }

    #[test]
    fn eof_before_complete_status_line_rejected() {
        // Half-arrived status line is still an error.
        let mut c = conn_on(b"HTTP/1.1 20");
        assert!(c.roundtrip(&get_req()).is_err());
        // Empty response too.
        let mut c = conn_on(b"");
        assert!(c.roundtrip(&get_req()).is_err());
    }

    // ---- header field validation ---------------------------------------

    #[test]
    fn nul_in_header_value_rejected() {
        // WPT resources-with-0x00-in-header: NUL in a value is a network error.
        let err = parse_head(b"HTTP/1.1 200 OK\r\nA: b\x00c\r\n\r\n").unwrap_err();
        assert!(matches!(err, NetError::MalformedHttp(m) if m.contains("NUL")));
    }

    #[test]
    fn nul_in_header_name_rejected() {
        let err = parse_head(b"HTTP/1.1 200 OK\r\nA\x00B: c\r\n\r\n").unwrap_err();
        assert!(matches!(err, NetError::MalformedHttp(m) if m.contains("bad header name")));
    }

    #[test]
    fn header_value_ows_trimmed() {
        // RFC 9110 §5.3: OWS around the value is stripped; HTAB counts too.
        let (h, _) = parse_head(b"HTTP/1.1 200 OK\r\nA:\tb \t \r\n\r\n")
            .unwrap()
            .unwrap();
        assert_eq!(h.headers.get("A"), Some("b"));
    }

    #[test]
    fn header_leading_space_in_name_rejected() {
        // WPT h1-parsing `leading` / `in-name` / `before-colon` rows: whitespace
        // in a field name is a network error. (`.` is a valid token char, so
        // only whitespace is rejected here.)
        assert!(parse_head(b"HTTP/1.1 200 OK\r\n A: b\r\n\r\n").is_err());
        assert!(parse_head(b"HTTP/1.1 200 OK\r\nA : b\r\n\r\n").is_err());
        assert!(parse_head(b"HTTP/1.1 200 OK\r\nA\tB: c\r\n\r\n").is_err());
        assert!(parse_head(b"HTTP/1.1 200 OK\r\nA B: c\r\n\r\n").is_err());
    }

    #[test]
    fn header_line_without_colon_rejected() {
        assert!(parse_head(b"HTTP/1.1 200 OK\r\nnocolon\r\n\r\n").is_err());
    }

    // ---- Content-Length framing (RFC 9110 §8.6) -------------------------

    #[test]
    fn content_length_duplicate_identical_ok() {
        let wire = b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nContent-Length: 5\r\n\r\nhello";
        let mut c = conn_on(wire);
        let r = c.roundtrip(&get_req()).unwrap();
        assert_eq!(r.body, b"hello");
    }

    #[test]
    fn content_length_comma_list_identical_ok() {
        let wire = b"HTTP/1.1 200 OK\r\nContent-Length: 5, 5\r\n\r\nhello";
        let mut c = conn_on(wire);
        let r = c.roundtrip(&get_req()).unwrap();
        assert_eq!(r.body, b"hello");
    }

    #[test]
    fn content_length_conflict_rejected() {
        // Request-smuggling shape: differing values must fail the message.
        let wire = b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nContent-Length: 6\r\n\r\nhello!";
        let mut c = conn_on(wire);
        let err = c.roundtrip(&get_req()).unwrap_err();
        assert!(
            matches!(err, NetError::MalformedHttp(m) if m.contains("conflicting content-length"))
        );
    }

    #[test]
    fn content_length_comma_list_conflict_rejected() {
        let wire = b"HTTP/1.1 200 OK\r\nContent-Length: 5, 6\r\n\r\nhello!";
        let mut c = conn_on(wire);
        assert!(c.roundtrip(&get_req()).is_err());
    }

    #[test]
    fn content_length_garbage_rejected() {
        for cl in ["abc", "+5", "5.0", "0x10", "-1", " 5 6", ""] {
            let wire = format!("HTTP/1.1 200 OK\r\nContent-Length: {cl}\r\n\r\nhello");
            let mut c = conn_on(wire.as_bytes());
            assert!(
                c.roundtrip(&get_req()).is_err(),
                "content-length {cl:?} must be a network error"
            );
        }
    }

    #[test]
    fn content_length_leading_zeros_ok() {
        let wire = b"HTTP/1.1 200 OK\r\nContent-Length: 005\r\n\r\nhello";
        let mut c = conn_on(wire);
        let r = c.roundtrip(&get_req()).unwrap();
        assert_eq!(r.body, b"hello");
    }

    #[test]
    fn content_length_short_body_is_error() {
        // WPT fetch/content-length/too-long: a body that stops short of the
        // declared length fails — it is NOT a clean EOF.
        let wire = b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nhello";
        let mut c = conn_on(wire);
        let err = c.roundtrip(&get_req()).unwrap_err();
        assert!(
            matches!(err, NetError::MalformedHttp(m) if m.contains("unexpected EOF inside body"))
        );
    }

    #[test]
    fn content_length_overlong_body_kept_in_stash() {
        // Extra bytes beyond the declared length belong to the next response.
        let wire = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nhiNEXT";
        let mut c = conn_on(wire);
        let r = c.roundtrip(&get_req()).unwrap();
        assert_eq!(r.body, b"hi");
        assert_eq!(&c.stash, b"NEXT");
    }

    // ---- chunked framing (RFC 9112 §7.1) --------------------------------

    #[test]
    fn chunked_lf_only_terminators() {
        let wire = b"HTTP/1.1 200 OK\nTransfer-Encoding: chunked\n\n4\nWiki\n5\npedia\n0\n\n";
        let mut c = conn_on(wire);
        let r = c.roundtrip(&get_req()).unwrap();
        assert_eq!(r.body, b"Wikipedia");
    }

    #[test]
    fn chunked_extensions_ignored() {
        let wire = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n\
                     4;ext=1;name=\"a b\"\r\nWiki\r\n0;final\r\n\r\n";
        let mut c = conn_on(wire);
        let r = c.roundtrip(&get_req()).unwrap();
        assert_eq!(r.body, b"Wiki");
    }

    #[test]
    fn chunked_bare_cr_in_size_line_rejected() {
        let wire = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n4\rWiki\r\n0\r\n\r\n";
        let mut c = conn_on(wire);
        let err = c.roundtrip(&get_req()).unwrap_err();
        assert!(matches!(err, NetError::MalformedHttp(m) if m.contains("bare CR")));
    }

    #[test]
    fn chunked_bad_size_rejected() {
        for size in ["", "0x4", "+4", "4 4", "zz", "-4"] {
            let wire = format!(
                "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n{size}\r\nWiki\r\n0\r\n\r\n"
            );
            let mut c = conn_on(wire.as_bytes());
            assert!(c.roundtrip(&get_req()).is_err(), "chunk size {size:?}");
        }
    }

    #[test]
    fn chunked_missing_crlf_after_data_rejected() {
        let wire = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n4\r\nWikiX5\r\npedia\r\n0\r\n\r\n";
        let mut c = conn_on(wire);
        let err = c.roundtrip(&get_req()).unwrap_err();
        assert!(
            matches!(err, NetError::MalformedHttp(m) if m.contains("missing CRLF after chunk"))
        );
    }

    #[test]
    fn chunked_premature_eof_is_error() {
        // Terminal chunk / trailers never arrive.
        let wire = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n4\r\nWiki\r\n";
        let mut c = conn_on(wire);
        let err = c.roundtrip(&get_req()).unwrap_err();
        assert!(
            matches!(err, NetError::MalformedHttp(m) if m.contains("unexpected EOF inside body"))
        );
    }

    #[test]
    fn chunked_trailer_nul_rejected() {
        let wire = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n0\r\nX-T: a\x00b\r\n\r\n";
        let mut c = conn_on(wire);
        let err = c.roundtrip(&get_req()).unwrap_err();
        assert!(matches!(err, NetError::MalformedHttp(m) if m.contains("NUL")));
    }

    #[test]
    fn chunked_split_size_line_across_reads() {
        // Regression: a chunk-size line split across TCP segments used to make
        // the body loop spin forever (feed consumed 0, stash non-empty).
        let wire = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n\
                     10\r\n0123456789ABCDEF\r\n0\r\n\r\n";
        for chunk in [1usize, 2, 3, 7, 13] {
            let mut c = conn_piecewise(wire, chunk);
            let r = c.roundtrip(&get_req()).unwrap();
            assert_eq!(r.body, b"0123456789ABCDEF", "read size {chunk}");
        }
    }

    #[test]
    fn chunked_split_post_data_crlf_across_reads() {
        // The CR after chunk data split from its LF must not be mistaken for
        // a bare CR (the old u64::MAX-1 sentinel mis-consumed here).
        let wire = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n\
                     4\r\nWiki\r\n0\r\n\r\n";
        for chunk in [1usize, 2, 3, 5] {
            let mut c = conn_piecewise(wire, chunk);
            let r = c.roundtrip(&get_req()).unwrap();
            assert_eq!(r.body, b"Wiki", "read size {chunk}");
        }
    }

    #[test]
    fn chunked_split_head_across_reads() {
        let wire = b"HTTP/1.1 200 OK\r\nA: b\r\nContent-Length: 3\r\n\r\nabc";
        for chunk in [1usize, 2, 4, 9] {
            let mut c = conn_piecewise(wire, chunk);
            let r = c.roundtrip(&get_req()).unwrap();
            assert_eq!(r.status, 200);
            assert_eq!(r.body, b"abc", "read size {chunk}");
        }
    }

    #[test]
    fn transfer_encoding_overrides_content_length() {
        // RFC 9112 §6.1: chunked wins; the Content-Length is ignored.
        let wire = b"HTTP/1.1 200 OK\r\nContent-Length: 99\r\nTransfer-Encoding: chunked\r\n\r\n\
                     3\r\nabc\r\n0\r\n\r\n";
        let mut c = conn_on(wire);
        let r = c.roundtrip(&get_req()).unwrap();
        assert_eq!(r.body, b"abc");
    }

    #[test]
    fn transfer_encoding_case_and_ows_insensitive() {
        let wire = b"HTTP/1.1 200 OK\r\nTransfer-Encoding:  Chunked \r\n\r\n3\r\nabc\r\n0\r\n\r\n";
        let mut c = conn_on(wire);
        let r = c.roundtrip(&get_req()).unwrap();
        assert_eq!(r.body, b"abc");
    }

    // ---- loopback raw-socket tests --------------------------------------

    /// Serve `wire` on a loopback socket, closing immediately after.
    /// Returns the connected stream.
    fn loopback_serve(wire: &'static [u8]) -> std::net::TcpStream {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            if let Ok((mut s, _)) = listener.accept() {
                // Drain the request first: closing with unread request bytes
                // in the receive queue makes the kernel send RST, and the
                // client would see ECONNRESET instead of the response.
                let mut sink = [0u8; 1024];
                let _ = s.read(&mut sink);
                let _ = s.write_all(wire);
            }
        });
        let stream = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        drop(server);
        stream
    }

    #[test]
    fn loopback_lf_only_response() {
        let wire: &'static [u8] = b"HTTP/1.1 200 OK\nContent-Length: 5\nConnection: close\n\nhello";
        let mut c = H1Conn::new(Box::new(loopback_serve(wire)));
        let r = c.roundtrip(&get_req()).unwrap();
        assert_eq!(r.status, 200);
        assert_eq!(r.body, b"hello");
    }

    #[test]
    fn loopback_bare_cr_response_rejected() {
        let wire: &'static [u8] = b"HTTP/1.1 200 OK\rContent-Length: 5\r\n\r\nhello";
        let mut c = H1Conn::new(Box::new(loopback_serve(wire)));
        assert!(c.roundtrip(&get_req()).is_err());
    }

    #[test]
    fn loopback_nul_header_response_rejected() {
        let wire: &'static [u8] = b"HTTP/1.1 200 OK\r\nX-Bad: a\x00b\r\nContent-Length: 0\r\n\r\n";
        let mut c = H1Conn::new(Box::new(loopback_serve(wire)));
        assert!(c.roundtrip(&get_req()).is_err());
    }

    #[test]
    fn loopback_eof_terminated_status_line() {
        // Exactly the WPT status-code.py shape over a real socket.
        let wire: &'static [u8] = b"HTTP/1.1 200 OK\nheader-parsing: is sad\n";
        let mut c = H1Conn::new(Box::new(loopback_serve(wire)));
        let r = c.roundtrip(&get_req()).unwrap();
        assert_eq!(r.status, 200);
        assert_eq!(r.header("header-parsing"), Some("is sad"));
    }

    #[test]
    fn loopback_chunked_lf_only() {
        let wire: &'static [u8] =
            b"HTTP/1.1 200 OK\nTransfer-Encoding: chunked\n\n4\nWiki\n5\npedia\n0\n\n";
        let mut c = H1Conn::new(Box::new(loopback_serve(wire)));
        let r = c.roundtrip(&get_req()).unwrap();
        assert_eq!(r.body, b"Wikipedia");
    }

    #[test]
    fn loopback_conflicting_content_length_rejected() {
        let wire: &'static [u8] =
            b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nContent-Length: 6\r\nConnection: close\r\n\r\nhello!";
        let mut c = H1Conn::new(Box::new(loopback_serve(wire)));
        assert!(c.roundtrip(&get_req()).is_err());
    }

    #[test]
    fn w502a_streaming_decode_error_propagates() {
        // Invalid gzip body on an HTML response with a sink armed: the
        // streaming decoder error must surface instead of being swallowed.
        let wire: &'static [u8] = b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Encoding: gzip\r\nContent-Length: 17\r\n\r\nnot a gzip stream";
        let mut c = conn_on(wire);
        let mut sink = |_: &[u8]| {};
        let res = c.roundtrip_with_sink(&get_req(), &mut sink);
        assert!(
            matches!(res, Err(NetError::ContentDecoding(_))),
            "expected ContentDecoding error, got {res:?}"
        );
    }

    #[test]
    fn loopback_chunk_size_split_across_segments() {
        // Server writes the response in two pieces with a delay between, so
        // the size line really does arrive in two reads.
        use std::io::Write;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            if let Ok((mut s, _)) = listener.accept() {
                let _ = s.write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n1");
                std::thread::sleep(std::time::Duration::from_millis(30));
                let _ = s.write_all(b"0\r\n0123456789abcdef\r\n0\r\n\r\n");
            }
        });
        let stream = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        let mut c = H1Conn::new(Box::new(stream));
        let r = c.roundtrip(&get_req()).unwrap();
        assert_eq!(r.body, b"0123456789abcdef");
        drop(server);
    }
}
