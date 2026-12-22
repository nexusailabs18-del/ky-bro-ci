//! KYVELIX-W166A: CORB (Cross-Origin Read Blocking) and ORB (Opaque Response
//! Blocking) — decision tables plus the response-path enforcement that calls
//! them.
//!
//! # Why this exists
//!
//! `crates/net/src/csp.rs` has carried a `CorbPolicy`/`check_corb` pair since
//! M10, but nothing in the fetch path ever called it, so every cross-origin
//! `no-cors` response reached the page unfiltered. This module is the missing
//! half: spec-shaped decision functions the response path can actually call.
//!
//! # The two algorithms
//!
//! **CORB** is Chromium's original protection (`services/network/
//! cross_origin_read_blocking.cc`, shipped Chrome 67, removed in favour of ORB
//! around Chrome 104). It blocks a cross-origin `no-cors` response whose
//! declared MIME type is *protected* — HTML, XML, JSON, or one of the
//! "never sniffable" document/archive types — and injects an **empty body**.
//! The page observes a normal 200 with no bytes: `<script>` fires `load`,
//! `fetch()` resolves with `text() === ""`.
//!
//! **ORB** ("CORB++", <https://github.com/annevk/orb>) is its successor and is
//! what Chromium ships today. It keeps the same goal — block as many opaque
//! responses as possible while staying web-compatible — but decides from the
//! whole response: a MIME-type safelist/blocklist first, then byte-signature
//! sniffing, and finally "does the body parse as JavaScript?". A block is a
//! **network error**: `<script>` fires `error`, `fetch()` rejects.
//!
//! The two are not interchangeable — see [`ResponseEnforcement`] for how the
//! response path orders them and what each block looks like on the page.
//!
//! # What is NOT here
//!
//! A JavaScript parser. ORB's final step asks "does this body parse as
//! JavaScript?", and the net crate cannot host a JS engine (the seam: no
//! engine types in `net`). [`parses_as_javascript`] is a hand-rolled lexical
//! scanner that answers the same question for the inputs that matter — it
//! strips comments, strings, templates and regex literals, then requires that
//! what survives is a **terminated, correctly nested token stream** that
//! starts and ends where a JavaScript statement can. The position and
//! adjacency rules are what keep prose (`hello, world!`) out; see
//! [`scan_javascript`]. It is deliberately conservative and documented as such.
//!
//! # Sources
//!
//! * Fetch Standard, "should response to request be blocked due to nosniff?"
//! * MIME Sniffing Standard §4.4 (parsing a MIME type), §4.6 (MIME type
//!   groups), §6.1 (image type pattern matching), §6.2 (audio or video type
//!   pattern matching), §8.5/§8.6 (sniffing in a style/script context)
//! * ORB explainer, "ORB's algorithm"
//! * `web-platform-tests/fetch/corb/` — the executable contract
//!
//! # Known gaps (WPT `fetch/corb/`, 2 failures at W268A)
//!
//! 1. **CORB and ORB disagree about `text/csv`, and the suite tests both.**
//!    `script-resource-with-nonsniffable-types.tentative.sub.html` requires a
//!    cross-origin `text/csv` script to be an **empty body** (`onload` fires,
//!    no `error` event); `response_block.tentative.https.html` requires the
//!    same response to be a **network error**. Both are `.tentative.` and
//!    mutually exclusive — Chromium resolved the contradiction by deleting
//!    CORB, so today's Chrome passes the latter and fails the former.
//!    KYVELIX-W217A moved this module to the ORB verdict (network error) by
//!    running [`orb_mime_shortcircuit`] ahead of [`corb_decision`] in
//!    [`enforce_corb_orb`], so `script-resource-with-nonsniffable-types` is
//!    the one that fails. That ordering is load-bearing for three tests that
//!    currently pass — `response_block.tentative.https.html` (both its
//!    `<script>` and `fetch()` probes) and
//!    `fetch/orb/tentative/nosniff.sub.any.js` — and is pinned by
//!    `enforce_orb_mime_shortcircuit_beats_corb`. Reversing it to win the
//!    former would regress all three, so the trade-off stands as documented.
//! 2. **`img-mime-types-coverage.tentative.sub.html`'s first case is not a
//!    blocking question at all.** `image.py` with no `?type=` sends *no*
//!    `Content-Type`; CORB and ORB both allow it, and the failure
//!    ("Unexpected error event") is the `<img>` decode path rejecting a
//!    response with no declared type — a jsrt/cdp gap.
//!
//! Resolved since an earlier wave: `script-html-via-cross-origin-blob-url.sub.html`
//! (a blob-URL header-combining bug, `text/html; charset=utf-8, text/html`)
//! now passes, so it is no longer listed as a gap.
//!
//! Beyond the suite: media range requests are not modelled (kyvelix does not
//! yet issue the follow-up range fetches a media element makes). KYVELIX-W234A
//! models the *initial* media request instead: a request whose destination is
//! `audio`/`video` is treated as the media element's initial fetch, so an
//! HLS playlist (`application/vnd.apple.mpegurl` / `audio/mpegurl`, or an
//! `#EXTM3U` body served as `application/octet-stream`) and an MPEG-TS
//! segment are allowed through ORB, while the same bytes fetched with any
//! other destination stay blocked. KYVELIX-W217A restored the
//! status-conditional steps — the `206` partial-response validation and a
//! narrowed "status is not an ok status" — because the WPT
//! `fetch/orb/tentative/` suite exercises all three; see
//! [`orb_decision_with_status`].

use crate::fetch_metadata::{FetchDest, FetchMode};
use crate::h1::{Request, Response};
use crate::headers::Headers;

// ---------------------------------------------------------------------------
// Outcome
// ---------------------------------------------------------------------------

/// What a CORB/ORB decision concluded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CorbAction {
    /// Let the response through untouched.
    Allow,
    /// Block it. What a block *looks like* on the page depends on which
    /// algorithm produced it — see [`ResponseEnforcement`].
    Block,
    /// Block, but only report. Reserved for a future report-only mode
    /// (`Content-Security-Policy-Report-Only`-style); no current rule emits
    /// it, so callers may treat it as [`CorbAction::Allow`] for now.
    Warn,
}

impl CorbAction {
    pub fn is_block(self) -> bool {
        matches!(self, CorbAction::Block)
    }
}

// ---------------------------------------------------------------------------
// Request context
// ---------------------------------------------------------------------------

/// The request-side facts a CORB/ORB decision needs.
///
/// CORB and ORB both apply **only** to cross-origin `no-cors` requests: a
/// same-origin response is the page's own data, and a `cors` response has
/// already been vetted by the CORS check. Everything else (`navigate`,
/// `websocket`, `same-origin`) passes straight through.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CorbRequest {
    /// Fetch's request destination (`Sec-Fetch-Dest`).
    pub dest: FetchDest,
    /// Fetch's request mode (`Sec-Fetch-Mode`).
    pub mode: FetchMode,
    /// Initiator origin differs from the request URL's origin. `false` when
    /// the request carries no initiator at all (a browser-initiated request
    /// reports `Sec-Fetch-Site: none` and is never CORB/ORB eligible).
    pub cross_origin: bool,
}

impl CorbRequest {
    /// Derive the context from a request's Fetch Metadata.
    ///
    /// A request with **no** metadata (the `Request` default) is reported as
    /// same-origin, which makes every decision [`CorbAction::Allow`]: without
    /// an initiator there is no cross-origin relationship to protect, and
    /// guessing would break the same-origin callers that never opted in.
    pub fn from_request(req: &Request) -> Self {
        let Some(meta) = &req.fetch_metadata else {
            return CorbRequest {
                dest: FetchDest::Empty,
                mode: FetchMode::SameOrigin,
                cross_origin: false,
            };
        };
        let cross_origin = match (&meta.initiator, meta.current_url()) {
            (Some(initiator), Some(url)) => match crate::fetch_metadata::Origin::from_url(url) {
                Some(target) => !target.same_origin(initiator),
                // A URL with no origin (`data:`, `about:blank`) has no
                // cross-origin relationship either.
                None => false,
            },
            _ => false,
        };
        CorbRequest {
            dest: meta.dest,
            mode: meta.mode,
            cross_origin,
        }
    }

    /// True when CORB/ORB have anything to say about this request.
    pub fn applies(&self) -> bool {
        self.cross_origin && self.mode == FetchMode::NoCors
    }
}

// ---------------------------------------------------------------------------
// MIME types
// ---------------------------------------------------------------------------

/// A parsed MIME type: the lowercased `type/subtype` essence plus parameters.
///
/// Only the essence is needed for CORB/ORB, but the parameters are parsed so
/// that `text/json;does=it;matter` and `text/HTML;NO=it;does=NOT` reduce to
/// the essences `text/json` and `text/html` the way MIME Sniffing §4.4 says
/// they must.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MimeType {
    essence: String,
}

impl MimeType {
    /// MIME Sniffing §4.4, "parsing a MIME type". Returns `None` on failure.
    pub fn parse(input: &str) -> Option<Self> {
        let input = input.trim_matches(is_http_whitespace);
        let (type_, rest) = split_at(input, b'/')?;
        if type_.is_empty() || !is_http_token(type_) {
            return None;
        }
        let rest = rest.strip_prefix('/')?;
        // No `;` means no parameters: the whole remainder is the subtype.
        let subtype = match split_at(rest, b';') {
            Some((head, _)) => head,
            None => rest,
        };
        let subtype = subtype.trim_matches(is_http_whitespace);
        if subtype.is_empty() || !is_http_token(subtype) {
            return None;
        }
        Some(MimeType {
            essence: format!(
                "{}/{}",
                type_.to_ascii_lowercase(),
                subtype.to_ascii_lowercase()
            ),
        })
    }

    /// `type/subtype`, ASCII-lowercased.
    pub fn essence(&self) -> &str {
        &self.essence
    }

    /// The subtype alone (after the `/`).
    pub fn subtype(&self) -> &str {
        self.essence.split_once('/').map(|(_, s)| s).unwrap_or("")
    }
}

/// Fetch's "extract a MIME type" over a response header list.
///
/// The header list is split on commas first (a header block that accidentally
/// concatenates two values — `text/html; charset=utf-8, text/html` — yields
/// both), and only the **first** piece is parsed, which is what the spec's
/// `values[0]` step does.
pub fn extract_mime_type(headers: &Headers) -> Option<MimeType> {
    let raw = headers.get("Content-Type")?;
    let first = raw.split(',').next()?.trim();
    MimeType::parse(first)
}

/// Fetch's "determine nosniff": `X-Content-Type-Options: nosniff` is set.
///
/// The spec's algorithm is "get, decode, and split", and every step of it
/// matters:
///
/// 1. **Get** combines every `X-Content-Type-Options` value with `", "`, so
///    two headers are one comma-separated list — `no` followed by `nosniff`
///    is `no, nosniff`, whose *first* field is `no`, and that is what the
///    comparison looks at. Testing each header on its own (an `any` over
///    `get_all`) would answer `true` for exactly the case the spec answers
///    `false`.
/// 2. **Decode** removes every HTTP-whitespace byte — TAB (0x09) and SP
///    (0x20) — and *only* those. Rust's `str::trim` is Unicode whitespace,
///    which also eats `\x0B`, `\x0C`, `\x1C`–`\x1F`, NBSP and friends, so
///    `nosniff\x0C` trimmed to `nosniff` and was reported as nosniff. The
///    Encoding Standard's definition of HTTP whitespace is the four bytes
///    `\t`, `\n`, `\r` and ` `, and of those only TAB and SP survive to be
///    stripped here (CR and LF terminate a header line, so a value carrying
///    one is a decode failure). WPT `fetch/nosniff/parsing-nosniff.window.js`
///    pins this: `nosniff\u000C`, `nosniff\u000B` and
///    `nosniff\u000B,nosniff` must all be **not** nosniff.
/// 3. **Split** on `,` and compare only `values[0]`, byte-case-insensitively,
///    against `nosniff` — which is why a leading `,` (`",nosniff"`) is not
///    nosniff and a trailing one (`"nosniff,,@#$…"`) is.
pub fn determine_nosniff(headers: &Headers) -> bool {
    let values = headers.get_all("X-Content-Type-Options");
    if values.is_empty() {
        return false;
    }
    // "getting": the values are joined with ", " (0x2C 0x20).
    let combined = values.join(", ");
    // "decoding": drop every TAB and SP; CR or LF is a decode failure, which
    // leaves no value to compare.
    let mut decoded: Vec<u8> = Vec::with_capacity(combined.len());
    for &b in combined.as_bytes() {
        match b {
            b'\t' | b' ' => {}
            b'\r' | b'\n' => return false,
            _ => decoded.push(b),
        }
    }
    // "splitting": only the first comma-separated field is compared.
    let first = match decoded.iter().position(|&b| b == b',') {
        Some(i) => &decoded[..i],
        None => &decoded[..],
    };
    first.eq_ignore_ascii_case(b"nosniff")
}

fn split_at(input: &str, sep: u8) -> Option<(&str, &str)> {
    let idx = input.as_bytes().iter().position(|&b| b == sep)?;
    Some((&input[..idx], &input[idx..]))
}

fn is_http_whitespace(c: char) -> bool {
    matches!(c, '\t' | '\n' | '\r' | ' ')
}

/// HTTP token code points (RFC 9110 §5.6.2): any visible ASCII except
/// delimiters and `(),/:;<=>?@[\]{}`.
fn is_http_token(s: &str) -> bool {
    !s.is_empty()
        && s.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'!' | b'#'
                        | b'$'
                        | b'%'
                        | b'&'
                        | b'\''
                        | b'*'
                        | b'+'
                        | b'-'
                        | b'.'
                        | b'^'
                        | b'_'
                        | b'`'
                        | b'|'
                        | b'~'
                )
        })
}

// ---------------------------------------------------------------------------
// MIME type groups (MIME Sniffing §4.6 and the definitions it references)
// ---------------------------------------------------------------------------

/// MIME Sniffing's **JavaScript MIME type** essence list.
const JAVASCRIPT_MIME_TYPES: &[&str] = &[
    "application/javascript",
    "application/ecmascript",
    "application/x-ecmascript",
    "application/x-javascript",
    "text/javascript",
    "text/ecmascript",
    "text/javascript1.0",
    "text/javascript1.1",
    "text/javascript1.2",
    "text/javascript1.3",
    "text/javascript1.4",
    "text/javascript1.5",
    "text/jscript",
    "text/livescript",
    "text/x-ecmascript",
    "text/x-javascript",
];

/// True for a JavaScript MIME type.
pub fn is_javascript_mime_type(mime: &MimeType) -> bool {
    JAVASCRIPT_MIME_TYPES.contains(&mime.essence())
}

/// True for an HTML MIME type: essence is exactly `text/html`.
pub fn is_html_mime_type(mime: &MimeType) -> bool {
    mime.essence() == "text/html"
}

/// True for an XML MIME type: essence `text/xml`/`application/xml`, or a
/// subtype ending in `+xml`.
pub fn is_xml_mime_type(mime: &MimeType) -> bool {
    matches!(mime.essence(), "text/xml" | "application/xml") || mime.subtype().ends_with("+xml")
}

/// True for a JSON MIME type: essence `application/json`/`text/json`, or a
/// subtype ending in `+json`.
pub fn is_json_mime_type(mime: &MimeType) -> bool {
    matches!(mime.essence(), "application/json" | "text/json") || mime.subtype().ends_with("+json")
}

/// The MIME types CORB protects **without** looking at the body at all.
///
/// This is Chromium's `kNeverSniffableMimeTypes` (the list the WPT
/// `script-resource-with-nonsniffable-types.tentative.sub.html` test encodes),
/// kept verbatim: CORB is the legacy algorithm and its list is the legacy
/// list. It is deliberately the *CORB-era* list and NOT the longer
/// `opaque-blocklisted-never-sniffed` list from the ORB explainer — ORB
/// consults that one separately, through [`is_orb_never_sniffed`], because the
/// two algorithms produce different observable outcomes for the same response
/// (a CORB block is an empty body `fetch()` resolves with; an ORB block is a
/// network error) and the WPT suite grades them separately.
const NEVER_SNIFFABLE_PROTECTED: &[&str] = &[
    "application/gzip",
    "application/pdf",
    "application/x-gzip",
    "application/x-protobuf",
    "application/zip",
    "multipart/byteranges",
    "multipart/signed",
    "text/csv",
    "text/event-stream",
];

/// True for a MIME type CORB blocks outright, body or no body.
pub fn is_never_sniffable_protected(mime: &MimeType) -> bool {
    NEVER_SNIFFABLE_PROTECTED.contains(&mime.essence())
}

/// The font MIME types ORB blocks outright, body or no body.
///
/// This is **ORB-only** and deliberately NOT folded into
/// [`NEVER_SNIFFABLE_PROTECTED`], which is CORB's list and Chromium's
/// `kNeverSniffableMimeTypes` verbatim. The two algorithms produce different
/// observable outcomes for the same response — a CORB block is an empty body
/// that `fetch()` resolves with, an ORB block is a network error — and the
/// executable contract wants the ORB one for fonts:
/// `fetch/orb/tentative/known-mime-type.sub.any.js` asserts
/// `expected_block(font.ttf, contentType("font/ttf"))`, i.e. the fetch must
/// **reject**. Putting fonts on the shared list would let CORB claim them
/// first and turn that into a resolved empty response.
///
/// The set is the IANA `font/*` registrations plus the two legacy
/// `application/` spellings that predate them and are still served in the
/// wild. Fonts appear on no spec list — not the ORB explainer's
/// `opaque-blocklisted-never-sniffed`, not Fetch's nosniff rules, not
/// Firefox's `OpaqueResponseUtils.cpp` — so the grounding is purely the WPT
/// contract plus determinism: a font whose bytes happen to survive the
/// "parses as JavaScript?" sniff (a font with a text table full of
/// identifier-looking bytes, say) would otherwise be allowed, and the verdict
/// would depend on the font's contents rather than its label.
const NEVER_SNIFFABLE_FONTS: &[&str] = &[
    "font/collection",
    "font/otf",
    "font/sfnt",
    "font/ttf",
    "font/woff",
    "font/woff2",
    "application/font-sfnt",
    "application/font-woff",
    "application/font-woff2",
    "application/vnd.ms-fontobject",
    "application/x-font-ttf",
    "application/x-font-otf",
];

/// True for a font MIME type ORB blocks outright. See
/// [`NEVER_SNIFFABLE_FONTS`] for why this is not part of
/// [`is_never_sniffable_protected`].
pub fn is_never_sniffable_font(mime: &MimeType) -> bool {
    NEVER_SNIFFABLE_FONTS.contains(&mime.essence())
}

/// The ORB explainer's `opaque-blocklisted-never-sniffed` entries that are
/// **not** already in [`NEVER_SNIFFABLE_PROTECTED`].
///
/// KYVELIX-W234A: the two RFC 8216 HLS playlist types
/// (`application/vnd.apple.mpegurl`, `audio/mpegurl`) stay on this list —
/// that is what the `img-mime-types-coverage` contract demands for an
/// `<img>` — but a **media** destination (`audio`/`video`) fetching one is
/// allowed through [`orb_mime_shortcircuit`] before this list is consulted:
/// a media element fetching a playlist is fetching the thing it was asked to
/// play, not a document. See [`is_hls_playlist_mime_type`].
///
/// The explainer's list is CORB's nine plus thirty more: the DASH manifest
/// type, the MS Office family (both the legacy `application/msword` spellings
/// and the OOXML `application/vnd.openxmlformats-officedocument.*` ones), the
/// HLS/DASH playlist types, `text/vtt`, and `application/x-protobuffer`
/// (alongside CORB's `application/x-protobuf` spelling of the same type).
///
/// These are ORB-only. They are consulted through [`is_orb_never_sniffed`],
/// which is what [`orb_mime_shortcircuit`] and the status step of
/// [`orb_decision_with_status`] ask; CORB's own algorithm keeps the nine-entry
/// list above, because Chromium's CORB never grew the longer one and the two
/// suites grade the outcomes separately.
///
/// The grounding is the executable contract:
/// `fetch/orb/tentative/img-mime-types-coverage.tentative.sub.html` lists all
/// thirty in its `fails` array — a cross-origin `no-cors` `application/msword`
/// served with a real PNG body and `X-Content-Type-Options: nosniff` has to
/// produce an error event, not a load event. Before KYVELIX-W223A they fell
/// through to ORB's image-signature sniff and loaded.
const ORB_NEVER_SNIFFED_BLOCKLIST: &[&str] = &[
    "application/dash+xml",
    "application/msexcel",
    "application/mspowerpoint",
    "application/msword",
    "application/msword-template",
    "application/vnd.apple.mpegurl",
    "application/vnd.ces-quickpoint",
    "application/vnd.ces-quicksheet",
    "application/vnd.ces-quickword",
    "application/vnd.ms-excel",
    "application/vnd.ms-excel.sheet.macroenabled.12",
    "application/vnd.ms-powerpoint",
    "application/vnd.ms-powerpoint.presentation.macroenabled.12",
    "application/vnd.ms-word",
    "application/vnd.ms-word.document.12",
    "application/vnd.ms-word.document.macroenabled.12",
    "application/vnd.msword",
    "application/vnd.openxmlformats-officedocument.presentationml.presentation",
    "application/vnd.openxmlformats-officedocument.presentationml.template",
    "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
    "application/vnd.openxmlformats-officedocument.spreadsheetml.template",
    "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
    "application/vnd.openxmlformats-officedocument.wordprocessingml.template",
    "application/vnd.presentation-openxml",
    "application/vnd.presentation-openxmlm",
    "application/vnd.spreadsheet-openxml",
    "application/vnd.wordprocessing-openxml",
    "application/x-protobuffer",
    "audio/mpegurl",
    "text/vtt",
];

/// True for a MIME type ORB blocks outright, body or no body: CORB's
/// [`NEVER_SNIFFABLE_PROTECTED`] plus the explainer's extra
/// [`ORB_NEVER_SNIFFED_BLOCKLIST`] entries.
///
/// ORB-only. CORB's algorithm asks [`is_never_sniffable_protected`] instead,
/// so a cross-origin `application/msword` script still gets CORB's gentler
/// empty-body verdict rather than a network error.
pub fn is_orb_never_sniffed(mime: &MimeType) -> bool {
    is_never_sniffable_protected(mime) || ORB_NEVER_SNIFFED_BLOCKLIST.contains(&mime.essence())
}

/// True for a MIME type CORB protects **after** sniffing the body: HTML, XML
/// and JSON. These are the types that carry credentials, so a cross-origin
/// response that merely claims one of them is not enough — the bytes have to
/// agree.
///
/// The XML essence in [`XML_EXEMPT_FROM_PROTECTION`] is excluded; see
/// the note there.
pub fn is_sniffable_protected(mime: &MimeType) -> bool {
    if XML_EXEMPT_FROM_PROTECTION.contains(&mime.essence()) {
        return false;
    }
    is_html_mime_type(mime) || is_xml_mime_type(mime) || is_json_mime_type(mime)
}

/// ORB's **opaque-safelisted** set: a JavaScript MIME type, or the essence
/// `text/css` or `image/svg+xml`. These are the types a page is allowed to
/// consume cross-origin without CORS, so ORB lets them through immediately.
pub fn is_opaque_safelisted(mime: &MimeType) -> bool {
    is_javascript_mime_type(mime) || matches!(mime.essence(), "text/css" | "image/svg+xml")
}

/// ORB's **opaque-blocklisted** set: HTML, JSON or XML.
///
/// The XML essence in [`XML_EXEMPT_FROM_PROTECTION`] is excluded; see
/// the note there.
pub fn is_opaque_blocklisted(mime: &MimeType) -> bool {
    if XML_EXEMPT_FROM_PROTECTION.contains(&mime.essence()) {
        return false;
    }
    is_html_mime_type(mime) || is_json_mime_type(mime) || is_xml_mime_type(mime)
}

/// XML MIME types that CORB and ORB must **not** treat as protected
/// documents, even though MIME Sniffing's XML MIME type definition covers
/// both (their subtypes end in `+xml`).
///
/// * `image/svg+xml` — the spec itself carves SVG out ("SVG is worth
///   distinguishing from other XML MIME types", MIME Sniffing §4.2) and ORB
///   safelists it outright.
///
/// KYVELIX-W223A: `application/dash+xml` used to be exempt too, on the theory
/// that `fetch/corb/img-mime-types-coverage.tentative.sub.html` requires a
/// cross-origin `application/dash+xml` **image** to load. That reading was
/// wrong about which suite is authoritative: the ORB explainer lists
/// `application/dash+xml` as `opaque-blocklisted-never-sniffed`, and
/// `fetch/orb/tentative/img-mime-types-coverage.tentative.sub.html` requires
/// the same response — same URL, same `image.py` fixture, same nosniff PNG
/// body — to be **blocked**. The two subtests are mutually exclusive on the
/// identical request, so the exemption cannot satisfy both; the ORB suite is
/// the one that matches the explainer, and the corb subtest now flips to Fail.
/// The neighbouring `fetch/corb/img-svg-labeled-as-dash.sub.html` (an SVG body
/// under a `application/dash+xml` label, expected to be blocked) still blocks,
/// because it carries no `nosniff` and falls through to the final "parses as
/// JavaScript?" step, which an SVG body fails.
const XML_EXEMPT_FROM_PROTECTION: &[&str] = &["image/svg+xml"];

// ---------------------------------------------------------------------------
// Body sniffing
// ---------------------------------------------------------------------------

/// MIME Sniffing's "tag-terminating byte" (0xTT): SPACE or `>`.
///
/// Note this is *narrower* than the whitespace set — TAB, LF, FF and CR are
/// **not** tag-terminating, so `<html\t...` does not match the `<HTML` row.
fn is_tag_terminating(b: u8) -> bool {
    matches!(b, 0x20 | 0x3E)
}

/// The HTML tag sniffing table (MIME Sniffing §8.1, the table whose rows are
/// annotated "The case-insensitive string … followed by a tag-terminating
/// byte"). Each entry is a byte prefix that must appear at the start of the
/// resource — after any leading whitespace bytes, which the table lists as
/// "Leading Bytes to Be Ignored" — with the following byte matched against
/// [`is_tag_terminating`].
///
/// Note there is **no `<!--` entry**: an HTML comment is a legal JavaScript
/// line comment (Annex B), which is exactly why the polyglot fixtures in
/// `fetch/corb/resources/html-js-polyglot*.js` — both of which open with
/// `<!--` — must NOT be sniffed as HTML.
const HTML_SIGNATURES: &[&[u8]] = &[
    b"<!DOCTYPE HTML",
    b"<HTML",
    b"<HEAD",
    b"<SCRIPT",
    b"<IFRAME",
    b"<H1",
    b"<DIV",
    b"<FONT",
    b"<TABLE",
    b"<A",
    b"<STYLE",
    b"<TITLE",
    b"<B",
    b"<BODY",
    b"<BR",
    b"<P",
];

/// True when the body starts with one of the HTML tag signatures.
pub fn sniffs_as_html(body: &[u8]) -> bool {
    // The table's "Leading Bytes to Be Ignored" column is whitespace bytes.
    let body = skip_whitespace_bytes(body);
    HTML_SIGNATURES.iter().any(|sig| {
        body.len() > sig.len()
            && body[..sig.len()].eq_ignore_ascii_case(*sig)
            && is_tag_terminating(body[sig.len()])
    })
}

/// MIME Sniffing's whitespace bytes (0xWS): HT, LF, FF, CR, SP.
fn skip_whitespace_bytes(body: &[u8]) -> &[u8] {
    let mut i = 0;
    while i < body.len() && matches!(body[i], 0x09 | 0x0A | 0x0C | 0x0D | 0x20) {
        i += 1;
    }
    &body[i..]
}

/// True when the body starts with an XML declaration or an XML processing
/// instruction. (MIME Sniffing has no dedicated XML signature table; ORB
/// implementations treat a leading `<?xml` as XML.)
pub fn sniffs_as_xml(body: &[u8]) -> bool {
    let head = &body[..body.len().min(64)];
    head.starts_with(b"<?xml") || head.starts_with(b"<?XML")
}

/// True when the body starts with a JSON parser breaker — the XSSI prefixes
/// `)}'`, `{}&&` and `{} &&` that a JSON endpoint prepends to keep its payload
/// out of `<script>` tags. CORB treats any of them as "this is JSON" even
/// when the declared MIME type says otherwise.
pub fn sniffs_as_json(body: &[u8]) -> bool {
    let head = &body[..body.len().min(16)];
    head.starts_with(b")]}'") || head.starts_with(b"{}&&") || head.starts_with(b"{} &&")
}

/// True when the body opens with a byte sequence only HTML/XML/JSON would
/// produce. This is CORB's "confirmation sniffing": a response that *claims*
/// a protected MIME type is only blocked once its bytes agree.
pub fn sniffs_as_protected(body: &[u8]) -> bool {
    sniffs_as_html(body) || sniffs_as_xml(body) || sniffs_as_json(body)
}

/// MIME Sniffing §6.1, the image type pattern matching algorithm, in table
/// order. Each row is `(pattern, mask, ignored_leading_bytes, essence)`; the
/// mask's `0x00` bytes are the "four bytes" of the RIFF chunk size, which the
/// spec deliberately does not compare.
///
/// Returns the matched image essence, or `None`.
pub fn image_type_match(body: &[u8]) -> Option<&'static str> {
    // A Windows cursor signature.
    if body.starts_with(b"\x00\x00\x02\x00") {
        return Some("image/x-icon");
    }
    // A Windows icon signature.
    if body.starts_with(b"\x00\x00\x01\x00") {
        return Some("image/x-icon");
    }
    // The string "BM", a BMP signature.
    if body.starts_with(b"BM") {
        return Some("image/bmp");
    }
    if body.starts_with(b"GIF87a") {
        return Some("image/gif");
    }
    if body.starts_with(b"GIF89a") {
        return Some("image/gif");
    }
    // "RIFF" + 4 uncompared bytes + "WEBPVP" (the spec's 14-byte pattern).
    if body.len() >= 14 && &body[0..4] == b"RIFF" && &body[8..14] == b"WEBPVP" {
        return Some("image/webp");
    }
    // An error-checking byte followed by "PNG" followed by CR LF SUB LF.
    if body.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some("image/png");
    }
    // The JPEG Start of Image marker followed by the indicator byte of
    // another marker.
    if body.len() >= 3 && body[0] == 0xFF && body[1] == 0xD8 && body[2] == 0xFF {
        return Some("image/jpeg");
    }
    None
}

/// MIME Sniffing §6.2, the audio or video type pattern matching algorithm, in
/// table order, followed by the three standalone signatures (MP4, WebM, MP3
/// without ID3) the spec defines after the table.
pub fn audio_video_type_match(body: &[u8]) -> Option<&'static str> {
    // "FORM" + 4 uncompared bytes + "AIFF".
    if body.len() >= 12 && &body[0..4] == b"FORM" && &body[8..12] == b"AIFF" {
        return Some("audio/aiff");
    }
    // The string "ID3", the ID3v2-tagged MP3 signature.
    if body.starts_with(b"ID3") {
        return Some("audio/mpeg");
    }
    // "OggS" followed by NUL — the mask compares all five bytes, but the
    // fifth is the version byte, which the spec does not constrain beyond
    // "NUL" in the note. Match the four-byte container signature.
    if body.len() >= 4 && &body[0..4] == b"OggS" {
        return Some("application/ogg");
    }
    // "MThd" followed by the four bytes of the MIDI header length (6).
    if body.starts_with(b"MThd\x00\x00\x00\x06") {
        return Some("audio/midi");
    }
    // "RIFF" + 4 uncompared bytes + "AVI ".
    if body.len() >= 12 && &body[0..4] == b"RIFF" && &body[8..12] == b"AVI " {
        return Some("video/avi");
    }
    // "RIFF" + 4 uncompared bytes + "WAVE".
    if body.len() >= 12 && &body[0..4] == b"RIFF" && &body[8..12] == b"WAVE" {
        return Some("audio/wave");
    }
    if matches_mp4_signature(body) {
        return Some("video/mp4");
    }
    if matches_webm_signature(body) {
        return Some("video/webm");
    }
    if matches_mp3_without_id3(body) {
        return Some("audio/mpeg");
    }
    // MPEG-TS (ITU-T H.222.0 / ISO/IEC 13818-1): 188-byte packets, each
    // starting with the 0x47 sync byte. Not in the MIME Sniffing spec's
    // audio/video table (it predates HLS); kyvelix adds it so HLS segments
    // served as `application/octet-stream` — the common misconfiguration
    // RFC 8216 §4 warns about — are recognized as media. Two sync bytes 188
    // apart are required so a lone 0x47 ('G') does not false-positive.
    if body.len() >= 189 && body[0] == 0x47 && body[188] == 0x47 {
        return Some("video/mp2t");
    }
    // HLS playlist (RFC 8216 §4): every playlist starts with "#EXTM3U".
    // Also not in the MIME Sniffing table; recognized so a playlist served
    // as `application/octet-stream` is treated as media, not as a document.
    if body.starts_with(b"#EXTM3U") {
        return Some("application/vnd.apple.mpegurl");
    }
    None
}

/// MIME Sniffing §6.2.1, the signature for MP4.
fn matches_mp4_signature(b: &[u8]) -> bool {
    let length = b.len();
    if length < 12 {
        return false;
    }
    let box_size = u32::from_be_bytes([b[0], b[1], b[2], b[3]]) as usize;
    if length < box_size || box_size % 4 != 0 {
        return false;
    }
    if &b[4..8] != b"ftyp" {
        return false;
    }
    if &b[8..11] == b"mp4" {
        return true;
    }
    // Scan the compatible brands, starting past the major brand.
    let mut read = 16;
    while read < box_size {
        if read + 3 > length {
            return false;
        }
        if &b[read..read + 3] == b"mp4" {
            return true;
        }
        read += 4;
    }
    false
}

/// MIME Sniffing §6.2.2, the signature for WebM.
fn matches_webm_signature(b: &[u8]) -> bool {
    let length = b.len();
    if length < 4 {
        return false;
    }
    if b[0] != 0x1A || b[1] != 0x45 || b[2] != 0xDF || b[3] != 0xA3 {
        return false;
    }
    let mut iter = 4;
    while iter < length && iter < 38 {
        if b[iter] == 0x42 && b.get(iter + 1) == Some(&0x82) {
            iter += 2;
            if iter >= length {
                return false;
            }
            let (_, size) = parse_vint(b, iter);
            iter += size;
            if iter >= length - 4 {
                return false;
            }
            if b[iter..].starts_with(b"webm") {
                return true;
            }
        }
        iter += 1;
    }
    false
}

/// MIME Sniffing's vint parser, as used by the WebM signature. Returns the
/// parsed value and the number of bytes it occupied.
fn parse_vint(b: &[u8], start: usize) -> (u64, usize) {
    let mut mask = 0x80u8;
    let mut size = 1usize;
    let mut index = start;
    while size < 8 && index < b.len() {
        if b[index] & mask != 0 {
            break;
        }
        mask >>= 1;
        size += 1;
    }
    let mut parsed = (b[index] & !mask) as u64;
    index += 1;
    let mut remaining = size - 1;
    while remaining != 0 && index < b.len() {
        parsed = (parsed << 8) | b[index] as u64;
        index += 1;
        remaining -= 1;
    }
    (parsed, size)
}

/// MIME Sniffing §6.2.3, the signature for MP3 without ID3: two consecutive
/// valid MP3 frames, separated by a plausible frame size.
fn matches_mp3_without_id3(b: &[u8]) -> bool {
    let length = b.len();
    let mut s = 0;
    if !match_mp3_header(b, s) {
        return false;
    }
    let skipped = mp3_framesize(b, s);
    if skipped < 4 || skipped > length - s {
        return false;
    }
    s += skipped;
    match_mp3_header(b, s)
}

/// The MP3 bit-rate and sample-rate tables §6.2.3 references.
const MP3_RATES: [u32; 16] = [
    0, 32000, 40000, 48000, 56000, 64000, 80000, 96000, 112000, 128000, 160000, 192000, 224000,
    256000, 32000, 0,
];
const MP2_5_RATES: [u32; 16] = [
    0, 8000, 16000, 24000, 32000, 40000, 48000, 56000, 64000, 80000, 96000, 112000, 128000, 144000,
    160000, 0,
];
const SAMPLE_RATES: [u32; 4] = [44100, 48000, 32000, 0];

fn match_mp3_header(b: &[u8], s: usize) -> bool {
    let length = b.len();
    if length < s + 4 {
        return false;
    }
    if b[s] != 0xFF || (b[s + 1] & 0xE0) != 0xE0 {
        return false;
    }
    let layer = (b[s + 1] & 0x06) >> 1;
    if layer == 0 {
        return false;
    }
    let bitrate_index = (b[s + 2] & 0xF0) >> 4;
    if bitrate_index == 15 {
        return false;
    }
    let sample_rate_index = (b[s + 2] & 0x0C) >> 2;
    if sample_rate_index == 3 {
        return false;
    }
    // Layer bits 01→Layer III, 10→Layer II, 11→Layer I; the spec only
    // accepts Layer III (`final_layer == 3`).
    4 - layer == 3
}

/// §6.2.3's frame-size computation.
fn mp3_framesize(b: &[u8], s: usize) -> usize {
    let version = (b[s + 1] & 0x18) >> 3;
    let bitrate_index = ((b[s + 2] & 0xF0) >> 4) as usize;
    let samplerate_index = ((b[s + 2] & 0x0C) >> 2) as usize;
    // The padding bit is bit 1 of the third byte.
    let pad = ((b[s + 2] & 0x02) >> 1) as usize;
    let scale = if version & 0x01 != 0 { 72 } else { 144 };
    let bitrate = if version & 0x01 == 0 {
        MP2_5_RATES[bitrate_index]
    } else {
        MP3_RATES[bitrate_index]
    };
    let freq = SAMPLE_RATES[samplerate_index];
    if freq == 0 || bitrate == 0 {
        return 0;
    }
    let mut size = (bitrate * scale / freq) as usize;
    if pad != 0 {
        size += 1;
    }
    size
}

// ---------------------------------------------------------------------------
// "Does this parse as JavaScript?"
// ---------------------------------------------------------------------------

/// A conservative answer to ORB's last question: *does this body parse as
/// JavaScript (and not as JSON)?*
///
/// The net crate cannot host a JS engine, so this is a lexical scanner rather
/// than a parser. It walks the body the way a tokenizer would — skipping
/// line comments, block comments, HTML-like comments (`<!--` to end of line,
/// which is what makes the CORB polyglot fixtures valid JavaScript), string
/// and template literals, and regular-expression literals — and then requires
/// that what survives is a **balanced** bracket stream that starts somewhere a
/// JavaScript statement can start and ends somewhere one can end.
///
/// It is intentionally biased towards `true` for anything that looks like
/// code and `false` for anything that looks like markup or prose, which is the
/// safe direction: a false `true` only means ORB lets a response through that
/// a real parser would have rejected, while a false `false` would break
/// legitimate cross-origin scripts.
pub fn parses_as_javascript(body: &[u8]) -> bool {
    let body = strip_leading_whitespace(body);
    if body.is_empty() {
        return false;
    }
    // `<!--` is the one markup prefix that is also a JavaScript comment.
    if body.starts_with(b"<!--") {
        return scan_javascript(body);
    }
    // Anything else that opens with `<` is markup: a doctype, a tag, an XML
    // declaration. No JavaScript statement can start with `<`.
    if body.starts_with(b"<") {
        return false;
    }
    // A CSS id selector, or any other `#`-led token, is not a statement.
    if body.starts_with(b"#") {
        return false;
    }
    // A closer with no opener is a syntax error wherever it appears first.
    if matches!(body[0], b')' | b'}' | b']') {
        return false;
    }
    scan_javascript(body)
}

/// True when the body is a syntactically valid JSON document.
///
/// ORB's final step allows a body that "parses as JavaScript and does not
/// parse as JSON", so a JSON payload served with a lying MIME type still gets
/// blocked. A small hand-rolled JSON reader is enough — and unlike the
/// JavaScript case, JSON's grammar is tiny.
pub fn parses_as_json(body: &[u8]) -> bool {
    let body = strip_leading_whitespace(body);
    if body.is_empty() {
        return false;
    }
    let mut p = JsonParser { b: body, i: 0 };
    p.value() && p.ws() && p.i == p.b.len()
}

struct JsonParser<'a> {
    b: &'a [u8],
    i: usize,
}

impl<'a> JsonParser<'a> {
    fn ws(&mut self) -> bool {
        while self.i < self.b.len() && matches!(self.b[self.i], b' ' | b'\t' | b'\n' | b'\r') {
            self.i += 1;
        }
        true
    }

    fn lit(&mut self, s: &[u8]) -> bool {
        if self.b[self.i..].starts_with(s) {
            self.i += s.len();
            true
        } else {
            false
        }
    }

    fn value(&mut self) -> bool {
        self.ws();
        if self.i >= self.b.len() {
            return false;
        }
        match self.b[self.i] {
            b'{' => self.object(),
            b'[' => self.array(),
            b'"' => self.string(),
            b't' => self.lit(b"true"),
            b'f' => self.lit(b"false"),
            b'n' => self.lit(b"null"),
            b'-' | b'0'..=b'9' => self.number(),
            _ => false,
        }
    }

    fn object(&mut self) -> bool {
        if !self.lit(b"{") {
            return false;
        }
        self.ws();
        if self.i < self.b.len() && self.b[self.i] == b'}' {
            self.i += 1;
            return true;
        }
        loop {
            self.ws();
            if self.i >= self.b.len() || self.b[self.i] != b'"' {
                return false;
            }
            if !self.string() {
                return false;
            }
            self.ws();
            if self.i >= self.b.len() || self.b[self.i] != b':' {
                return false;
            }
            self.i += 1;
            if !self.value() {
                return false;
            }
            self.ws();
            match self.b.get(self.i) {
                Some(b',') => {
                    self.i += 1;
                }
                Some(b'}') => {
                    self.i += 1;
                    return true;
                }
                _ => return false,
            }
        }
    }

    fn array(&mut self) -> bool {
        if !self.lit(b"[") {
            return false;
        }
        self.ws();
        if self.i < self.b.len() && self.b[self.i] == b']' {
            self.i += 1;
            return true;
        }
        loop {
            if !self.value() {
                return false;
            }
            self.ws();
            match self.b.get(self.i) {
                Some(b',') => {
                    self.i += 1;
                }
                Some(b']') => {
                    self.i += 1;
                    return true;
                }
                _ => return false,
            }
        }
    }

    fn string(&mut self) -> bool {
        if !self.lit(b"\"") {
            return false;
        }
        while self.i < self.b.len() {
            match self.b[self.i] {
                b'"' => {
                    self.i += 1;
                    return true;
                }
                b'\\' => {
                    self.i += 2;
                }
                _ => {
                    self.i += 1;
                }
            }
        }
        false
    }

    fn number(&mut self) -> bool {
        let start = self.i;
        if self.b[self.i] == b'-' {
            self.i += 1;
        }
        while self.i < self.b.len() && self.b[self.i].is_ascii_digit() {
            self.i += 1;
        }
        if self.i < self.b.len() && self.b[self.i] == b'.' {
            self.i += 1;
            while self.i < self.b.len() && self.b[self.i].is_ascii_digit() {
                self.i += 1;
            }
        }
        if self.i < self.b.len() && matches!(self.b[self.i], b'e' | b'E') {
            self.i += 1;
            if self.i < self.b.len() && matches!(self.b[self.i], b'+' | b'-') {
                self.i += 1;
            }
            while self.i < self.b.len() && self.b[self.i].is_ascii_digit() {
                self.i += 1;
            }
        }
        self.i > start
    }
}

fn strip_leading_whitespace(body: &[u8]) -> &[u8] {
    skip_whitespace_bytes(body)
}

/// The JavaScript lexical scan.
///
/// A tokenizer-shaped pass, not a parser — the net crate cannot host a JS
/// engine — but it enforces the things a real tokenizer rejects outright
/// rather than merely checking that brackets balance:
///
/// * **Termination.** A string, template, regex or block comment that never
///   closes is a syntax error, not a body that happens to end.
/// * **Nesting.** A closer must match the innermost opener, so `([)]` fails
///   even though each bracket type individually balances.
/// * **Position.** A statement may not *start* on an infix operator or a
///   closer, and may not *end* on one either — `hello, world!` ends on `!`,
///   which has no operand, so it is not a statement.
/// * **Adjacency.** Two value tokens with nothing but horizontal whitespace
///   between them (`This is a test`) cannot be one expression.
///
/// The last two are what separate prose from code: ordinary English is a run
/// of adjacent identifiers and it almost always ends on punctuation that
/// cannot terminate a statement.
///
/// Bytes the scanner does not model (NUL, anything non-ASCII) are inert: they
/// neither start nor end a value run and never fail a position rule. That is
/// what lets a UTF-16 body — every other byte NUL — still scan as the script
/// it encodes, which `known-mime-type.sub.any.js` requires of
/// `script-utf16-bom.js`.
fn scan_javascript(body: &[u8]) -> bool {
    // The bracket stack: closers must match the innermost opener.
    let mut stack: Vec<u8> = Vec::new();
    let mut last: Option<Tok> = None;
    let mut prev_byte: Option<u8> = None;
    // A newline between two tokens makes them two statements rather than one
    // broken expression.
    let mut newline = true;
    // Any whitespace at all between two tokens, which is what tells a postfix
    // `++` from two unary pluses.
    let mut gap = false;
    let mut i = 0;
    while i < body.len() {
        let c = body[i];
        // -- comments -----------------------------------------------------
        if c == b'/' && body[i..].starts_with(b"//") {
            i += 2;
            while i < body.len() && !matches!(body[i], b'\n' | b'\r') {
                i += 1;
            }
            continue;
        }
        if c == b'/' && body[i..].starts_with(b"/*") {
            i += 2;
            let mut closed = false;
            while i + 1 < body.len() {
                if body[i] == b'*' && body[i + 1] == b'/' {
                    i += 2;
                    closed = true;
                    break;
                }
                i += 1;
            }
            if !closed {
                return false; // unterminated block comment
            }
            continue;
        }
        // HTML-like comments: `<!--` runs to end of line, and `-->` at the
        // start of a line (with only whitespace before it) is a comment
        // too. Both are Annex B, and both appear in the CORB polyglots.
        if c == b'<' && body[i..].starts_with(b"<!--") {
            i += 4;
            while i < body.len() && !matches!(body[i], b'\n' | b'\r') {
                i += 1;
            }
            continue;
        }
        if c == b'-' && body[i..].starts_with(b"-->") && at_line_start(body, i) {
            i += 3;
            while i < body.len() && !matches!(body[i], b'\n' | b'\r') {
                i += 1;
            }
            continue;
        }
        // -- whitespace ---------------------------------------------------
        if matches!(c, b' ' | b'\t' | 0x0B | 0x0C) {
            gap = true;
            i += 1;
            continue;
        }
        if matches!(c, b'\n' | b'\r') {
            newline = true;
            gap = true;
            i += 1;
            continue;
        }
        // -- string literals ----------------------------------------------
        if matches!(c, b'"' | b'\'') {
            i += 1;
            let mut closed = false;
            while i < body.len() {
                match body[i] {
                    b'\\' => i += 2,
                    b if b == c => {
                        i += 1;
                        closed = true;
                        break;
                    }
                    b'\n' | b'\r' => break,
                    _ => i += 1,
                }
            }
            if !closed {
                return false; // unterminated string literal
            }
            if !push_tok(Tok::Value, b'i', &mut last, &mut newline, &mut prev_byte) {
                return false;
            }
            continue;
        }
        // -- template literals --------------------------------------------
        if c == b'`' {
            i += 1;
            let mut closed = false;
            while i < body.len() {
                match body[i] {
                    b'\\' => i += 2,
                    b'`' => {
                        i += 1;
                        closed = true;
                        break;
                    }
                    _ => i += 1,
                }
            }
            if !closed {
                return false; // unterminated template literal
            }
            if !push_tok(Tok::Value, b'i', &mut last, &mut newline, &mut prev_byte) {
                return false;
            }
            continue;
        }
        // -- regular-expression literals ----------------------------------
        if c == b'/' && regex_allowed(prev_byte) {
            i += 1;
            let mut in_class = false;
            let mut closed = false;
            while i < body.len() {
                match body[i] {
                    b'\\' => i += 2,
                    b'[' => {
                        in_class = true;
                        i += 1;
                    }
                    b']' if in_class => {
                        in_class = false;
                        i += 1;
                    }
                    b'/' if !in_class => {
                        i += 1;
                        closed = true;
                        break;
                    }
                    b'\n' | b'\r' => break,
                    _ => i += 1,
                }
            }
            if !closed {
                return false;
            }
            // Skip the flags.
            while i < body.len() && body[i].is_ascii_alphabetic() {
                i += 1;
            }
            if !push_tok(Tok::Value, b'i', &mut last, &mut newline, &mut prev_byte) {
                return false;
            }
            continue;
        }
        // -- brackets ------------------------------------------------------
        if matches!(c, b'(' | b'[' | b'{') {
            stack.push(match c {
                b'(' => b')',
                b'[' => b']',
                _ => b'}',
            });
            if !push_tok(Tok::Open, c, &mut last, &mut newline, &mut prev_byte) {
                return false;
            }
            i += 1;
            continue;
        }
        if matches!(c, b')' | b']' | b'}') {
            if stack.pop() != Some(c) {
                return false; // mismatched or unmatched closer
            }
            if !push_tok(Tok::Close, b'i', &mut last, &mut newline, &mut prev_byte) {
                return false;
            }
            i += 1;
            continue;
        }
        // -- numbers -------------------------------------------------------
        if c.is_ascii_digit() || (c == b'.' && body.get(i + 1).is_some_and(u8::is_ascii_digit)) {
            i = scan_number(body, i);
            if !push_tok(
                Tok::Value,
                body[i - 1],
                &mut last,
                &mut newline,
                &mut prev_byte,
            ) {
                return false;
            }
            continue;
        }
        // -- identifiers and keywords --------------------------------------
        if c.is_ascii_alphabetic() || matches!(c, b'_' | b'$') {
            let start = i;
            i = scan_ident(body, i);
            let word = &body[start..i];
            // A reserved word that is followed by an operand behaves exactly
            // like a prefix operator: it may start a statement, it expects an
            // operand, and it may not end one.
            let tok = if is_operand_keyword(word) {
                Tok::Prefix
            } else {
                Tok::Value
            };
            if !push_tok(tok, body[i - 1], &mut last, &mut newline, &mut prev_byte) {
                return false;
            }
            continue;
        }
        // -- everything else: operators, and bytes we do not model ----------
        // `++` and `--` are the only operators that may end a statement
        // (postfix), so they get a value token — but only in postfix
        // position: glued to the value they follow. `a++ +b` is a postfix
        // increment of a unary plus, `a + +b` is two unary pluses, and only
        // the spacing tells them apart.
        if matches!(c, b'+' | b'-') && body.get(i + 1) == Some(&c) {
            let postfix = !gap
                && matches!(
                    last,
                    Some(Tok::Value) | Some(Tok::Close) | Some(Tok::Postfix)
                );
            if postfix {
                // `i` stands for "the previous token was a value": a `/`
                // after a postfix increment divides.
                if !push_tok(Tok::Postfix, b'i', &mut last, &mut newline, &mut prev_byte) {
                    return false;
                }
                i += 2;
                continue;
            }
        }
        if matches!(c, b'!' | b'~' | b'+' | b'-') {
            // A unary operator may start a statement but not end one.
            if !push_tok(Tok::Prefix, c, &mut last, &mut newline, &mut prev_byte) {
                return false;
            }
            i += 1;
            continue;
        }
        if c == b';' {
            if !push_tok(Tok::Semi, c, &mut last, &mut newline, &mut prev_byte) {
                return false;
            }
            i += 1;
            continue;
        }
        // Any other byte is an operator we do not need to distinguish, or a
        // byte we do not model at all. Only the ASCII punctuation JavaScript
        // actually uses as an operator counts as the former; everything else
        // — NUL, the other control bytes, anything non-ASCII — is inert,
        // which is what lets a UTF-16 body (every other byte NUL) still scan
        // as the script it encodes.
        let tok = if matches!(
            c,
            b'=' | b','
                | b':'
                | b'.'
                | b'?'
                | b'&'
                | b'|'
                | b'^'
                | b'%'
                | b'*'
                | b'<'
                | b'>'
                | b'@'
                | b'#'
                | b'\\'
        ) {
            Tok::Op
        } else {
            Tok::Other
        };
        if !push_tok(tok, c, &mut last, &mut newline, &mut prev_byte) {
            return false;
        }
        i += 1;
    }
    stack.is_empty() && last.is_some_and(Tok::ends_statement)
}

/// Consume a numeric literal starting at `i`, returning the index just past
/// it. Handles the decimal, hex, octal and binary forms, a fraction, an
/// exponent, numeric separators and the BigInt suffix.
fn scan_number(body: &[u8], mut i: usize) -> usize {
    if body[i] == b'0'
        && matches!(
            body.get(i + 1),
            Some(b'x' | b'X' | b'o' | b'O' | b'b' | b'B')
        )
    {
        i += 2;
        while i < body.len() && (body[i].is_ascii_alphanumeric() || body[i] == b'_') {
            i += 1;
        }
        return i;
    }
    while i < body.len() && (body[i].is_ascii_digit() || body[i] == b'_') {
        i += 1;
    }
    if i < body.len() && body[i] == b'.' {
        i += 1;
        while i < body.len() && (body[i].is_ascii_digit() || body[i] == b'_') {
            i += 1;
        }
    }
    if i < body.len() && matches!(body[i], b'e' | b'E') {
        let save = i;
        i += 1;
        if i < body.len() && matches!(body[i], b'+' | b'-') {
            i += 1;
        }
        if i < body.len() && body[i].is_ascii_digit() {
            while i < body.len() && body[i].is_ascii_digit() {
                i += 1;
            }
        } else {
            i = save; // not an exponent after all
        }
    }
    if i < body.len() && body[i] == b'n' {
        i += 1; // BigInt
    }
    i
}

/// Consume an identifier or keyword starting at `i`.
fn scan_ident(body: &[u8], mut i: usize) -> usize {
    while i < body.len() && (body[i].is_ascii_alphanumeric() || matches!(body[i], b'_' | b'$')) {
        i += 1;
    }
    i
}

/// True for the reserved words that are followed by an operand — a binding
/// name, an expression or a label — so the token after them *starts* a value
/// rather than continuing the previous one.
///
/// Every reserved word is here except the literal-like ones (`true`, `false`,
/// `null`, `this`, `super`) and `debugger`, which is a complete statement on
/// its own. Without this list, `var x`, `return 42`, `for (x of y)` and
/// `class A extends B` would all read as two adjacent value tokens.
fn is_operand_keyword(word: &[u8]) -> bool {
    matches!(
        word,
        b"as"
            | b"async"
            | b"await"
            | b"break"
            | b"case"
            | b"catch"
            | b"class"
            | b"const"
            | b"continue"
            | b"default"
            | b"delete"
            | b"do"
            | b"else"
            | b"enum"
            | b"export"
            | b"extends"
            | b"finally"
            | b"for"
            | b"from"
            | b"function"
            | b"get"
            | b"if"
            | b"import"
            | b"in"
            | b"instanceof"
            | b"let"
            | b"new"
            | b"of"
            | b"return"
            | b"set"
            | b"static"
            | b"switch"
            | b"throw"
            | b"try"
            | b"typeof"
            | b"var"
            | b"void"
            | b"while"
            | b"with"
            | b"yield"
    )
}

/// What kind of token the scanner just saw, for the position rules.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Tok {
    /// A value: identifier, number, string, template or regex literal.
    Value,
    /// A closing bracket: `)`, `]` or `}`.
    Close,
    /// `;`.
    Semi,
    /// An opening bracket: `(`, `[` or `{`.
    Open,
    /// An infix operator or a separator (`=`, `,`, `:`, `.`, `?`, `&`, `|`,
    /// `^`, `%`, `*`, `<`, `>`, …). It has an operand on at least one side,
    /// so it can neither start nor end a statement.
    Op,
    /// A unary operator (`!`, `~`, `+`, `-`) or a reserved word that is
    /// followed by an operand (`if`, `var`, `return`, …): may start a
    /// statement, expects an operand, may not end one.
    Prefix,
    /// A postfix `++` or `--`: ends a statement, and is not a value in its
    /// own right, so it neither triggers nor is blocked by the adjacency
    /// rule.
    Postfix,
    /// A byte the scanner does not model (NUL, non-ASCII, …).
    Other,
}

impl Tok {
    /// May a statement legally *end* on this token?
    fn ends_statement(self) -> bool {
        matches!(
            self,
            Tok::Value | Tok::Close | Tok::Semi | Tok::Postfix | Tok::Other
        )
    }

    /// May a statement legally *start* on this token?
    fn starts_statement(self) -> bool {
        matches!(self, Tok::Value | Tok::Semi | Tok::Prefix | Tok::Other)
    }

    /// Does this token begin a new operand, so that a preceding value token
    /// with only horizontal whitespace in between is a syntax error?
    fn starts_value(self) -> bool {
        matches!(self, Tok::Value)
    }
}

/// Record one significant token and apply the two position rules: a statement
/// may not start on a token that cannot start one, and two value tokens may
/// not sit next to each other on the same line.
///
/// `byte` is the byte the "is this `/` a regex?" heuristic should see next,
/// which is the last byte of the token (or `i`, the scanner's stand-in for
/// "the previous token was a value").
fn push_tok(
    tok: Tok,
    byte: u8,
    last: &mut Option<Tok>,
    newline: &mut bool,
    prev_byte: &mut Option<u8>,
) -> bool {
    if last.is_none() && !tok.starts_statement() {
        return false;
    }
    if !*newline && *last == Some(Tok::Value) && tok.starts_value() {
        return false;
    }
    *last = Some(tok);
    *newline = false;
    *prev_byte = Some(byte);
    true
}

fn at_line_start(body: &[u8], i: usize) -> bool {
    body[..i]
        .iter()
        .rev()
        .all(|&b| matches!(b, b' ' | b'\t' | 0x0C | 0x0B))
        || body[..i].windows(2).any(|w| w == b"\r\n" || w == b"\n\r")
        || body[..i].ends_with(b"\n")
        || body[..i].ends_with(b"\r")
}

/// The standard "is this `/` a regex or a division?" heuristic: a regex may
/// only start where a value is expected, i.e. after nothing, an operator, an
/// opening bracket or a keyword — never after an identifier, a literal or a
/// closer.
fn regex_allowed(prev: Option<u8>) -> bool {
    match prev {
        None => true,
        Some(b'(') | Some(b'[') | Some(b'{') => true,
        Some(b',') | Some(b';') | Some(b':') | Some(b'=') | Some(b'!') | Some(b'&')
        | Some(b'|') | Some(b'?') | Some(b'+') | Some(b'-') | Some(b'*') | Some(b'%')
        | Some(b'~') | Some(b'^') | Some(b'<') | Some(b'>') => true,
        // `i` is our stand-in for "the previous token was a value".
        Some(b'i') => false,
        Some(_) => false,
    }
}

// ---------------------------------------------------------------------------
// Decisions
// ---------------------------------------------------------------------------

/// CORB's decision for one cross-origin `no-cors` response.
///
/// Chromium's `CrossOriginReadBlocking::ShouldBlock`, in the order the WPT
/// `fetch/corb/` suite encodes it:
///
/// 1. Not cross-origin, or not `no-cors` → allow. (CORB never touches a
///    same-origin response, and a `cors` response has already been vetted.)
/// 2. No parsable `Content-Type` → allow. There is nothing to classify, so
///    there is nothing to protect; ORB may still block on the bytes.
/// 3. A never-sniffable protected MIME type → block. No body inspection can
///    talk these out of it: a cross-origin `text/csv` or `application/pdf`
///    is not something a page is allowed to read.
/// 4. `X-Content-Type-Options: nosniff` plus a protected MIME type → block.
///    The server has promised the label is authoritative, so a label that
///    says "HTML" is an HTML response as far as the page is concerned.
/// 5. A protected MIME type whose body does not confirm it → allow. This is
///    the case that keeps the web working: a script mislabelled `text/html`
///    whose bytes are plainly JavaScript is allowed through, because
///    blocking it would break real pages.
/// 6. Otherwise → allow.
pub fn corb_decision(req: CorbRequest, headers: &Headers, body: &[u8]) -> CorbAction {
    if !req.applies() {
        return CorbAction::Allow;
    }
    let Some(mime) = extract_mime_type(headers) else {
        return CorbAction::Allow;
    };
    if is_never_sniffable_protected(&mime) {
        return CorbAction::Block;
    }
    if determine_nosniff(headers) && is_sniffable_protected(&mime) {
        return CorbAction::Block;
    }
    if is_sniffable_protected(&mime) && sniffs_as_protected(body) {
        return CorbAction::Block;
    }
    CorbAction::Allow
}

/// ORB's decision for one cross-origin `no-cors` response.
///
/// The status-agnostic form, for a plain `200`. The response path calls
/// [`orb_decision_with_status`], because three of the explainer's steps are
/// conditional on the status and the WPT `fetch/orb/tentative/` suite
/// exercises all three.
pub fn orb_decision(req: CorbRequest, headers: &Headers, body: &[u8]) -> CorbAction {
    orb_decision_with_status(req, headers, body, 200)
}

/// [`orb_decision`] with the response's status code.
///
/// The ORB explainer's algorithm, with four deliberate simplifications:
///
/// * The `opaque-blocklisted-never-sniffed` list is consulted through
///   [`is_orb_never_sniffed`] — CORB's [`NEVER_SNIFFABLE_PROTECTED`] plus the
///   explainer's extra [`ORB_NEVER_SNIFFED_BLOCKLIST`] entries. CORB's own
///   algorithm sees only the nine-entry list; see the comment there.
/// * Font MIME types are blocked from a separate, ORB-only list
///   ([`NEVER_SNIFFABLE_FONTS`]) rather than that one; see its comment for why
///   the two must not be merged.
/// * Media range requests (`no-cors media request state`) are modelled only
///   for the *initial* request, and only for the two HLS shapes: a request
///   whose destination is `audio`/`video` whose bytes sniff as an HLS
///   playlist (`#EXTM3U`) or an MPEG-TS segment, with a 200/206 status, is
///   allowed (the explainer's step 7, narrowed to what HLS needs). Every
///   other audio/video signature still blocks, and kyvelix does not issue
///   the follow-up range fetches yet.
/// * The "status is not an ok status" step is narrowed rather than applied
///   verbatim — see step 7.
///
/// Everything else follows the explainer step for step: safelist first,
/// never-sniffed blocklist second, the `206`-conditional rules third,
/// `nosniff` short-circuits fourth, then audio/video signature sniffing,
/// image signature sniffing, the `nosniff` rule, the status rule, the
/// "mimeType is failure → allow" rule, the `audio/`/`image/`/`video/` essence
/// rule, and finally the "parses as JavaScript and not as JSON" test.
///
/// KYVELIX-W217A: the status-conditional steps this module used to fold away,
/// restored:
///
/// * step 3c — "response's status is 206 and mimeType is an
///   opaque-response-blocklisted MIME type" → block
///   (`status.sub.any.js`: "ORB should block opaque-response-blocklisted MIME
///   type with status 206").
/// * step 5 — "response's status is 206 and validate a partial response given
///   0 and response returns invalid" → block (`content-range.sub.any.js`:
///   "ORB should block opaque range of image/png not starting at zero, that
///   isn't subsequent", while the `bytes 0-99/1010` range is allowed).
/// * step 11 — "response's status is not an ok status" → block, narrowed as
///   described at step 7.
pub fn orb_decision_with_status(
    req: CorbRequest,
    headers: &Headers,
    body: &[u8],
    status: u16,
) -> CorbAction {
    if !req.applies() {
        return CorbAction::Allow;
    }
    let mime = extract_mime_type(headers);
    let nosniff = determine_nosniff(headers);

    // 1. MIME-type short-circuits, shared with the response path's ordering
    //    (see `enforce_corb_orb`).
    if let Some(action) = orb_mime_shortcircuit(mime.as_ref(), nosniff, status, req.dest) {
        return action;
    }

    // 2. A 206 has to be the FIRST slice of the resource: "validate a partial
    //    response given 0 and response". `bytes 0-99/1010` is valid and falls
    //    through to the image sniff below; `bytes 10-99/1010` is a window into
    //    the middle and is blocked.
    if status == 206 && !partial_response_starts_at_zero(headers) {
        return CorbAction::Block;
    }

    // 3. Signature sniffing over the first 1024 bytes (ORB's "wait for 1024
    //    bytes or end-of-file"). The whole body is already buffered here.
    let sniff = &body[..body.len().min(1024)];

    // 3b. KYVELIX-W234A: an HLS playlist or MPEG-TS segment fetched by a
    //    media element (destination `audio`/`video`) is the media itself, not
    //    a document. The explainer's step 7 allows an initial media request
    //    whose bytes sniff as audio/video with a 200/206; kyvelix does not
    //    model the full audio/video signature table for media destinations
    //    (see step 4), so the two HLS shapes are recognized here instead.
    //    Everything else — MP4/WebM/MP3 segments included — keeps the
    //    previous behaviour until media range requests are modelled.
    if is_media_dest(req.dest)
        && (status == 200 || status == 206)
        && matches!(
            audio_video_type_match(sniff),
            Some("video/mp2t") | Some("application/vnd.apple.mpegurl")
        )
    {
        return CorbAction::Allow;
    }

    // 4. Audio/video signature. kyvelix never issues media range requests, so
    //    the "initial" state does not apply and this is a block. (The HLS
    //    carve-out above is the one exception.)
    if audio_video_type_match(sniff).is_some() {
        return CorbAction::Block;
    }

    // 5. Image signature.
    if image_type_match(sniff).is_some() {
        return CorbAction::Allow;
    }

    // 6. nosniff with no MIME type to trust: nothing left to allow.
    if nosniff {
        return CorbAction::Block;
    }

    // 7. A status that is not ok.
    //
    // The explainer's step 11 blocks outright. Chromium does not implement it
    // ("Skipping these steps minimizes the risk of shipping the initial ORB
    // implementation", `services/network/orb/orb_impl.cc`), and the executable
    // contract agrees with Chromium rather than the explainer:
    // `unknown-mime-type.sub.any.js` requires a 404 `text.ttf` — which the WPT
    // fixture server answers `text/plain` + "Not Found" — to be ALLOWED, while
    // `status.sub.any.js` requires a 302 `application/json` to be BLOCKED.
    //
    // kyvelix splits the difference along the only axis that separates those
    // two responses: whether the response CLAIMS a type ORB protects. An error
    // page carrying a benign label (`text/plain`, or none at all) is not a
    // protected document, so it is allowed through — the fail-open direction
    // Chromium takes. A response that claims HTML, XML, JSON, a font or a
    // never-sniffable archive is blocked whatever its status, because the
    // claim itself is the leak and the status does not change what the bytes
    // are.
    if !is_ok_status(status) {
        let claims_protected = mime.as_ref().is_some_and(|m| {
            is_orb_never_sniffed(m) || is_never_sniffable_font(m) || is_opaque_blocklisted(m)
        });
        return if claims_protected {
            CorbAction::Block
        } else {
            CorbAction::Allow
        };
    }

    // 8. No MIME type at all: the explainer's step 12, "If mimeType is
    //    failure, then return true". An unlabelled response is allowed —
    //    there is no label to protect, and the bytes did not match any
    //    signature above. This is what `unknown-mime-type.sub.any.js`
    //    asserts for `font.ttf`, `text.ttf` and `data.json` served with an
    //    empty Content-Type, and it matches Firefox, which sniffs an
    //    unlabelled response and never blocks it for lacking a label.
    //    It stays *after* the nosniff step above so that an unlabelled
    //    response carrying `nosniff` still blocks (explainer step 10,
    //    `nosniff.sub.any.js`'s "empty Content-Type and nosniff").
    if mime.is_none() {
        return CorbAction::Allow;
    }

    // 9. An audio/image/video essence whose bytes did not confirm it.
    if let Some(mime) = &mime {
        let essence = mime.essence();
        if essence.starts_with("audio/")
            || essence.starts_with("image/")
            || essence.starts_with("video/")
        {
            return CorbAction::Block;
        }
    }

    // 10. The last resort: is this JavaScript that merely is not JSON?
    if parses_as_javascript(body) && !parses_as_json(body) {
        return CorbAction::Allow;
    }
    CorbAction::Block
}

/// Fetch destinations that make a request a *media* request — the
/// `<audio>`/`<video>` element's fetches. These are the requests the ORB
/// explainer's "no-cors media request state" is about.
pub fn is_media_dest(dest: FetchDest) -> bool {
    matches!(dest, FetchDest::Audio | FetchDest::Video)
}

/// The RFC 8216 HLS playlist MIME types.
///
/// An HLS playlist is a media manifest, not a document: a media element
/// fetching one is fetching the thing it was asked to play. Chromium treats
/// these as audio/video (opaque-safelisted); kyvelix allows them for media
/// destinations only, so the `img-mime-types-coverage` contract (an `<img>`
/// labelled `application/vnd.apple.mpegurl` must error) is preserved.
const HLS_PLAYLIST_MIME_TYPES: &[&str] = &["application/vnd.apple.mpegurl", "audio/mpegurl"];

/// True for the RFC 8216 HLS playlist MIME types.
pub fn is_hls_playlist_mime_type(mime: &MimeType) -> bool {
    HLS_PLAYLIST_MIME_TYPES.contains(&mime.essence())
}

/// ORB's MIME-type short-circuits — explainer steps 3a–3d, decided from the
/// label alone, before a single body byte is looked at.
///
/// Returns `None` when the label is not decisive and the decision has to fall
/// through to the body. Split out of [`orb_decision_with_status`] so the
/// response path can ask the same question BEFORE it asks CORB — see
/// [`enforce_corb_orb`].
fn orb_mime_shortcircuit(
    mime: Option<&MimeType>,
    nosniff: bool,
    status: u16,
    dest: FetchDest,
) -> Option<CorbAction> {
    let mime = mime?;
    // Safelisted: JavaScript, text/css, image/svg+xml.
    if is_opaque_safelisted(mime) {
        return Some(CorbAction::Allow);
    }
    // KYVELIX-W234A: an HLS playlist fetched by a media element is the media
    // itself, not a document — allow it even though the type sits on the
    // never-sniffed list for every other destination (the
    // `img-mime-types-coverage` contract).
    if is_media_dest(dest) && is_hls_playlist_mime_type(mime) {
        return Some(CorbAction::Allow);
    }
    // Never-sniffed blocklist: ORB's list (CORB's plus the explainer's extra
    // entries), then ORB's fonts.
    if is_orb_never_sniffed(mime) || is_never_sniffable_font(mime) {
        return Some(CorbAction::Block);
    }
    // A 206 partial response of a blocklisted type.
    if status == 206 && is_opaque_blocklisted(mime) {
        return Some(CorbAction::Block);
    }
    // nosniff plus a blocklisted type (or text/plain).
    if nosniff && (is_opaque_blocklisted(mime) || mime.essence() == "text/plain") {
        return Some(CorbAction::Block);
    }
    None
}

/// Fetch's "validate a partial response given 0 and response", for the one
/// position ORB asks about.
///
/// A `206` is only a legitimate opaque resource read when it is the FIRST
/// slice of the resource: `Content-Range: bytes 0-99/1010` is valid, while
/// `bytes 10-99/1010` — a window into the middle — is not, because the bytes
/// the page would read are not the bytes the origin meant to publish. A
/// missing or unparseable `Content-Range` is invalid for the same reason.
///
/// Only meaningful for a `206`; callers gate on the status.
fn partial_response_starts_at_zero(headers: &Headers) -> bool {
    // `bytes <first>-<last>/<total>`; `<first>` is `*` for an unsatisfiable
    // range, which is not position 0 either.
    let Some(value) = headers.get("Content-Range") else {
        return false;
    };
    let Some(rest) = value.trim().strip_prefix("bytes ") else {
        return false;
    };
    let Some((first, _)) = rest.split_once('-') else {
        return false;
    };
    first.trim().parse::<u64>() == Ok(0)
}

/// Fetch's "ok status": 200 through 299.
fn is_ok_status(status: u16) -> bool {
    (200..300).contains(&status)
}

/// Fetch's **"should response to request be blocked due to nosniff?"**
/// (Fetch §3.6.1) — the destination-aware half of the nosniff rules.
///
/// This is the check CORB's flat "nosniff + protected type" rule approximates,
/// and it is the one place the request's **destination** changes the answer:
///
/// * `nosniff` is false → allowed. Nothing else in this algorithm runs.
/// * A **script-like** destination (`audioworklet`, `paintworklet`, `script`,
///   `serviceworker`, `sharedworker`, `worker`) requires a JavaScript MIME
///   type; a missing or non-JavaScript label blocks.
/// * A **style** destination requires the essence `text/css`.
/// * Everything else — including `image`, which the spec notes "was not
///   compatible with deployed content" — is allowed.
///
/// A block is a **network error** in Fetch ("set response and internalResponse
/// to a network error"), which is why [`ResponseEnforcement`] maps it onto the
/// same outcome as an ORB block.
///
/// Like CORB and ORB this is gated on [`CorbRequest::applies`]: the algorithm
/// is defined for every fetch, but applying it to same-origin and `cors`
/// responses would change behaviour for callers that never opted into
/// cross-origin opaque-response filtering.
pub fn nosniff_decision(req: CorbRequest, headers: &Headers) -> CorbAction {
    if !req.applies() {
        return CorbAction::Allow;
    }
    if !determine_nosniff(headers) {
        return CorbAction::Allow;
    }
    let mime = extract_mime_type(headers);
    if is_script_like(req.dest) {
        return match &mime {
            Some(m) if is_javascript_mime_type(m) => CorbAction::Allow,
            _ => CorbAction::Block,
        };
    }
    if req.dest == FetchDest::Style {
        return match &mime {
            Some(m) if m.essence() == "text/css" => CorbAction::Allow,
            _ => CorbAction::Block,
        };
    }
    CorbAction::Allow
}

/// Fetch's "script-like" destination set. `xslt` is deliberately absent — the
/// spec excludes it from the list and only asks algorithms to "also consider"
/// it, and kyvelix does not fetch XSLT.
pub fn is_script_like(dest: FetchDest) -> bool {
    matches!(
        dest,
        FetchDest::AudioWorklet
            | FetchDest::PaintWorklet
            | FetchDest::Script
            | FetchDest::ServiceWorker
            | FetchDest::SharedWorker
            | FetchDest::Worker
    )
}

// ---------------------------------------------------------------------------
// Enforcement
// ---------------------------------------------------------------------------

/// What the response path should do with a response, having asked CORB and
/// ORB about it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResponseEnforcement {
    /// Hand the response to the caller unchanged.
    Pass,
    /// CORB blocked it: replace the body with an empty body and keep a 200.
    /// The page sees a normal, empty response.
    CorbEmptyBody,
    /// ORB blocked it: fail the request. The page sees a network error.
    OrbError,
}

impl ResponseEnforcement {
    pub fn is_blocked(self) -> bool {
        !matches!(self, ResponseEnforcement::Pass)
    }
}

/// Ask CORB first, then ORB, about one response.
///
/// **CORB runs first** because it is the algorithm the WPT `fetch/corb/`
/// suite was written against, and its blocks are the gentler of the two: an
/// empty body still lets `<script>` fire `load` and `fetch()` resolve, which
/// is what `script-resource-with-nonsniffable-types.tentative.sub.html`
/// asserts. Fetch's destination-aware nosniff check and ORB then catch
/// everything CORB lets through and turn it into a network error, which is
/// what `response_block.tentative.https.html` wants for a cross-origin
/// `text/csv` script.
///
/// KYVELIX-W217A: ORB's **MIME-type short-circuits** are the one place that
/// ordering is inverted. They run BEFORE CORB, because they are the steps
/// both algorithms agree on and the two suites disagree about the outcome:
/// `nosniff.sub.any.js` requires `application/json` + `nosniff` to be a
/// network error ("ORB should block opaque-response-blocklisted MIME type
/// with nosniff"), while CORB alone would inject an empty body and leave the
/// `fetch()` resolved. A never-sniffable type (`text/csv`, `application/gzip`)
/// moves the same way, which is what `response_block.tentative.https.html`
/// asks for. Everything CORB decides from the BODY — a mislabelled HTML
/// response whose bytes are really CSS or JavaScript — still gets the gentler
/// verdict, because those are the cases `script-js-mislabeled-as-html` and
/// `style-css-mislabeled-as-html` (both of which accept either outcome) and
/// `script-resource-with-json-parser-breaker` cover.
///
/// The three are not fully composable — see the module docs and the W166A
/// report. Where they disagree the CORB verdict wins, because a CORB block
/// is observable as "the resource loaded but did nothing" and the other two
/// are observable as "the resource failed", and the corb/ suite mostly tests
/// the former.
pub fn enforce_corb_orb(req: &Request, resp: &Response) -> ResponseEnforcement {
    let ctx = CorbRequest::from_request(req);
    if !ctx.applies() {
        return ResponseEnforcement::Pass;
    }
    // A redirect the caller will follow is not a resource read: the page
    // never sees its body, only its `Location`. Blocking one would break the
    // redirect chain itself.
    //
    // A redirect WITHOUT a `Location` is not followable — the caller has to
    // hand the response back — so it is judged like any other final response.
    // That is `status.sub.any.js`'s "ORB should block opaque response with
    // non-ok status": `data.json` served `status(302)` with no `Location`,
    // where the fetch has to reject rather than resolve with the redirect's
    // body.
    if resp.is_redirect() && resp.header("Location").is_some() {
        return ResponseEnforcement::Pass;
    }
    // ORB's label-level short-circuits, before CORB — see the doc comment.
    if let Some(CorbAction::Block) = orb_mime_shortcircuit(
        extract_mime_type(&resp.headers).as_ref(),
        determine_nosniff(&resp.headers),
        resp.status,
        ctx.dest,
    ) {
        return ResponseEnforcement::OrbError;
    }
    if corb_decision(ctx, &resp.headers, &resp.body).is_block() {
        return ResponseEnforcement::CorbEmptyBody;
    }
    if nosniff_decision(ctx, &resp.headers).is_block() {
        return ResponseEnforcement::OrbError;
    }
    if orb_decision_with_status(ctx, &resp.headers, &resp.body, resp.status).is_block() {
        return ResponseEnforcement::OrbError;
    }
    ResponseEnforcement::Pass
}

/// The response CORB injects in place of a blocked one: status 200, an empty
/// body, and a `Content-Length` that agrees with it.
///
/// The original headers are kept (a page that inspects them sees the same
/// `Content-Type` it would have seen anyway) except for the framing headers,
/// which would otherwise describe a body that is no longer there.
pub fn corb_empty_response(resp: &Response) -> Response {
    let mut headers = resp.headers.clone();
    headers.remove("Content-Length");
    headers.remove("Content-Encoding");
    headers.remove("Transfer-Encoding");
    headers.set("Content-Length", "0");
    Response {
        status: 200,
        reason: "OK".into(),
        http_minor: resp.http_minor,
        headers,
        body: Vec::new(),
        keep_alive: resp.keep_alive,
    }
}
// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fetch_metadata::{FetchMetadata, Origin};
    use url::Url;

    // -- helpers ----------------------------------------------------------

    fn headers(pairs: &[(&str, &str)]) -> Headers {
        let mut h = Headers::new();
        for (n, v) in pairs {
            h.append(*n, *v);
        }
        h
    }

    /// A cross-origin `no-cors` request with the given destination.
    fn xorigin(dest: FetchDest) -> CorbRequest {
        CorbRequest {
            dest,
            mode: FetchMode::NoCors,
            cross_origin: true,
        }
    }

    /// A same-origin `no-cors` request.
    fn same_origin(dest: FetchDest) -> CorbRequest {
        CorbRequest {
            dest,
            mode: FetchMode::NoCors,
            cross_origin: false,
        }
    }

    fn ct(value: &str) -> Headers {
        headers(&[("Content-Type", value)])
    }

    fn ct_nosniff(value: &str) -> Headers {
        headers(&[
            ("Content-Type", value),
            ("X-Content-Type-Options", "nosniff"),
        ])
    }

    const JS_BODY: &[u8] = b"window.has_executed_script = true;";
    const CSS_BODY: &[u8] = b"#header { color: red; }";
    const HTML_BODY: &[u8] = b"<!DOCTYPE html>\n<html><body><p>hi</p></body></html>";
    /// A real 1x1 PNG (the signature is all that matters to the sniffers).
    const PNG_BODY: &[u8] = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\x00\x00\x00\x01";
    const POLYGLOT: &[u8] =
        b"<!--/*--><html><body><script type=\"text/javascript\"><!--//*/\nwindow['p'] = true;\n//--></script></body></html>";

    // -- MIME parsing -----------------------------------------------------

    #[test]
    fn mime_parse_essence_and_case() {
        assert_eq!(MimeType::parse("text/html").unwrap().essence(), "text/html");
        assert_eq!(
            MimeType::parse("TEXT/HTML;NO=it;does=NOT")
                .unwrap()
                .essence(),
            "text/html"
        );
        assert_eq!(
            MimeType::parse("text/json;does=it;matter")
                .unwrap()
                .essence(),
            "text/json"
        );
        assert_eq!(
            MimeType::parse("  application/JSON ; charset=utf-8 ")
                .unwrap()
                .essence(),
            "application/json"
        );
        assert_eq!(MimeType::parse("image/png;blah").unwrap().subtype(), "png");
    }

    #[test]
    fn mime_parse_failures() {
        // No slash, empty type, empty subtype, non-token characters.
        assert!(MimeType::parse("").is_none());
        assert!(MimeType::parse("x").is_none());
        assert!(MimeType::parse("/json").is_none());
        assert!(MimeType::parse("text/").is_none());
        assert!(MimeType::parse("text html").is_none());
        assert!(MimeType::parse("text/(html)").is_none());
    }

    #[test]
    fn extract_mime_type_takes_the_first_comma_separated_value() {
        // A header block that accidentally concatenates two values still
        // parses to the FIRST one, per Fetch's `values[0]` step.
        let h = headers(&[("Content-Type", "text/html; charset=utf-8, text/html")]);
        assert_eq!(extract_mime_type(&h).unwrap().essence(), "text/html");
        assert!(extract_mime_type(&headers(&[])).is_none());
    }

    #[test]
    fn nosniff_detection() {
        assert!(determine_nosniff(&headers(&[(
            "X-Content-Type-Options",
            "nosniff"
        )])));
        assert!(determine_nosniff(&headers(&[(
            "X-Content-Type-Options",
            "NOSNIFF"
        )])));
        assert!(!determine_nosniff(&headers(&[(
            "X-Content-Type-Options",
            "sniff"
        )])));
        assert!(!determine_nosniff(&headers(&[])));
    }

    /// The whole `fetch/nosniff/resources/x-content-type-options.json` matrix,
    /// verbatim. Each row is `(header value, expected)`; the multi-header rows
    /// are spelled as repeated `X-Content-Type-Options` entries, which is what
    /// the fixture's embedded `\r\n` produces on the wire.
    #[test]
    fn determine_nosniff_follows_get_decode_and_split() {
        let cases: &[(&[&str], bool)] = &[
            (&["NOSNIFF"], true),
            (&["nosniff"], true),
            // The first field is the only one compared.
            (&["nosniff,,@#$#%%&^&^*()()11!"], true),
            (&["@#$#%%&^&^*()()11!,nosniff"], false),
            // Multiple headers are ONE comma-separated list, in order.
            (&["no", "nosniff"], false),
            (&["nosniff", "no"], true),
            (&["", "nosniff"], false),
            (&["nosniff", "nosniff"], true),
            // A leading comma yields an empty first field.
            (&[",nosniff"], false),
            // Unicode whitespace is NOT HTTP whitespace: `str::trim` ate these
            // and reported nosniff. The Encoding Standard's HTTP whitespace is
            // `\t`, `\n`, `\r` and ` `, so a form feed or vertical tab stays in
            // the value and the comparison fails.
            (&["nosniff\u{0C}"], false),
            (&["nosniff\u{0B}"], false),
            (&["nosniff\u{0B},nosniff"], false),
            // Quoting is not stripping.
            (&["'NosniFF'"], false),
            (&["\"nosniFF\""], false),
            // HTTP whitespace IS stripped, everywhere in the value.
            (&[" nosniff "], true),
            (&["no\tsniff"], true),
            (&["nosniff\t"], true),
        ];
        for (values, expected) in cases {
            let mut h = Headers::new();
            for v in *values {
                h.append("X-Content-Type-Options", *v);
            }
            assert_eq!(
                determine_nosniff(&h),
                *expected,
                "X-Content-Type-Options: {values:?}"
            );
        }
        // The header NAME is matched case-insensitively; a different name is
        // not the header at all.
        assert!(!determine_nosniff(&headers(&[(
            "Content-Type-Options",
            "nosniff"
        )])));
    }

    // -- MIME type groups -------------------------------------------------

    #[test]
    fn javascript_mime_types() {
        for good in [
            "application/javascript",
            "application/ecmascript",
            "application/x-javascript",
            "text/javascript",
            "text/javascript1.5",
            "text/jscript",
            "text/x-javascript",
        ] {
            assert!(
                is_javascript_mime_type(&MimeType::parse(good).unwrap()),
                "{good} should be a JavaScript MIME type"
            );
        }
        for bad in [
            "text/plain",
            "application/json",
            "text/html",
            "application/jsonp",
        ] {
            assert!(
                !is_javascript_mime_type(&MimeType::parse(bad).unwrap()),
                "{bad} should not be a JavaScript MIME type"
            );
        }
    }

    #[test]
    fn html_xml_json_mime_type_groups() {
        let html = MimeType::parse("text/html").unwrap();
        assert!(is_html_mime_type(&html));
        assert!(!is_xml_mime_type(&html) && !is_json_mime_type(&html));

        for xml in [
            "text/xml",
            "application/xml",
            "application/blah+xml",
            "text/blah+xml",
        ] {
            let m = MimeType::parse(xml).unwrap();
            assert!(is_xml_mime_type(&m), "{xml} should be XML");
        }
        // Types that merely look like XML/JSON.
        for not_xml in [
            "text/xml+blah",
            "application/xml+blah",
            "text/blahxml",
            "application/blahxml",
        ] {
            assert!(
                !is_xml_mime_type(&MimeType::parse(not_xml).unwrap()),
                "{not_xml}"
            );
        }

        for json in [
            "application/json",
            "text/json",
            "application/blah+json",
            "text/blah+json",
        ] {
            let m = MimeType::parse(json).unwrap();
            assert!(is_json_mime_type(&m), "{json} should be JSON");
        }
        for not_json in [
            "text/x-json",
            "text/json+blah",
            "application/json+blah",
            "application/blahjson",
        ] {
            assert!(
                !is_json_mime_type(&MimeType::parse(not_json).unwrap()),
                "{not_json}"
            );
        }
    }

    #[test]
    fn opaque_safelist_and_blocklist() {
        for safe in [
            "application/javascript",
            "text/javascript",
            "text/css",
            "image/svg+xml",
        ] {
            let m = MimeType::parse(safe).unwrap();
            assert!(is_opaque_safelisted(&m), "{safe} should be safelisted");
            assert!(
                !is_opaque_blocklisted(&m),
                "{safe} should not be blocklisted"
            );
        }
        for blocked in [
            "text/html",
            "application/json",
            "text/json",
            "text/xml",
            "application/xml",
            "application/blah+json",
        ] {
            let m = MimeType::parse(blocked).unwrap();
            assert!(is_opaque_blocklisted(&m), "{blocked} should be blocklisted");
            assert!(!is_opaque_safelisted(&m));
        }
        // `application/dash+xml` is an XML MIME type by the spec's definition
        // and is protected (KYVELIX-W223A removed the exemption that used to
        // keep it out); only `image/svg+xml` stays exempt.
        let dash = MimeType::parse("application/dash+xml").unwrap();
        assert!(is_xml_mime_type(&dash));
        assert!(is_opaque_blocklisted(&dash));
        assert!(is_sniffable_protected(&dash));
        let svg = MimeType::parse("image/svg+xml").unwrap();
        assert!(is_xml_mime_type(&svg));
        assert!(!is_opaque_blocklisted(&svg));
        assert!(!is_sniffable_protected(&svg));
    }

    #[test]
    fn never_sniffable_protected_list() {
        for t in [
            "application/gzip",
            "application/pdf",
            "application/x-gzip",
            "application/x-protobuf",
            "application/zip",
            "multipart/byteranges",
            "multipart/signed",
            "text/csv",
            "text/event-stream",
        ] {
            assert!(
                is_never_sniffable_protected(&MimeType::parse(t).unwrap()),
                "{t}"
            );
        }
        // `application/dash+xml` is on the ORB explainer's longer list, not
        // CORB's — see `is_orb_never_sniffed` and the test below.
        assert!(!is_never_sniffable_protected(
            &MimeType::parse("application/dash+xml").unwrap()
        ));
        assert!(!is_never_sniffable_protected(
            &MimeType::parse("text/vtt").unwrap()
        ));
    }

    #[test]
    fn orb_never_sniffed_blocklist() {
        // The explainer's `opaque-blocklisted-never-sniffed` extras, verbatim
        // from `fetch/orb/tentative/img-mime-types-coverage.tentative.sub.html`'s
        // `fails` array (the entries that are not CORB's nine).
        for t in [
            "application/dash+xml",
            "application/msexcel",
            "application/mspowerpoint",
            "application/msword",
            "application/msword-template",
            "application/vnd.apple.mpegurl",
            "application/vnd.ces-quickpoint",
            "application/vnd.ces-quicksheet",
            "application/vnd.ces-quickword",
            "application/vnd.ms-excel",
            "application/vnd.ms-excel.sheet.macroenabled.12",
            "application/vnd.ms-powerpoint",
            "application/vnd.ms-powerpoint.presentation.macroenabled.12",
            "application/vnd.ms-word",
            "application/vnd.ms-word.document.12",
            "application/vnd.ms-word.document.macroenabled.12",
            "application/vnd.msword",
            "application/vnd.openxmlformats-officedocument.presentationml.presentation",
            "application/vnd.openxmlformats-officedocument.presentationml.template",
            "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
            "application/vnd.openxmlformats-officedocument.spreadsheetml.template",
            "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
            "application/vnd.openxmlformats-officedocument.wordprocessingml.template",
            "application/vnd.presentation-openxml",
            "application/vnd.presentation-openxmlm",
            "application/vnd.spreadsheet-openxml",
            "application/vnd.wordprocessing-openxml",
            "application/x-protobuffer",
            "audio/mpegurl",
            "text/vtt",
        ] {
            let m = MimeType::parse(t).unwrap();
            assert!(is_orb_never_sniffed(&m), "{t} should be ORB never-sniffed");
            // ...but NOT on CORB's list: the two algorithms are graded
            // separately and CORB keeps Chromium's nine.
            assert!(
                !is_never_sniffable_protected(&m),
                "{t} must stay off CORB's list"
            );
        }
        // CORB's nine are a subset of ORB's list.
        for t in [
            "application/pdf",
            "text/csv",
            "application/zip",
            "text/event-stream",
        ] {
            assert!(is_orb_never_sniffed(&MimeType::parse(t).unwrap()), "{t}");
        }
        // Types the WPT `fails` array does NOT list must stay off both lists:
        // `fetch/orb/resources/utils.js` only probes `canPlayType` for the
        // other mpegurl spellings, and the img test's allow list has the rest.
        for t in [
            "application/mpegurl",
            "application/x-mpegurl",
            "audio/x-mpegurl",
            "application/vnd.apple.mpegurl.audio",
            "text/css",
            "image/svg+xml",
            "text/html",
            "application/json",
            "font/ttf",
        ] {
            assert!(!is_orb_never_sniffed(&MimeType::parse(t).unwrap()), "{t}");
        }
    }

    // -- body sniffing ----------------------------------------------------

    #[test]
    fn html_signatures() {
        assert!(sniffs_as_html(b"<!DOCTYPE html>"));
        assert!(sniffs_as_html(b"<html>"));
        assert!(sniffs_as_html(b"<HTML>\n"));
        assert!(sniffs_as_html(b"<body>"));
        assert!(sniffs_as_html(b"<p>text"));
        assert!(sniffs_as_html(b"<script>x"));
        // Leading whitespace is the table's "bytes to be ignored".
        assert!(sniffs_as_html(b"  \n\r\t<html>"));
        // Not at the start → no match.
        assert!(!sniffs_as_html(b"x<html>"));
        // A bare `<` with no tag-terminating byte is not a signature: TAB, LF,
        // FF and CR are NOT tag-terminating, only SPACE and `>` are.
        assert!(!sniffs_as_html(b"<htm"));
        assert!(!sniffs_as_html(b"<html\tclass=x>"));
        assert!(!sniffs_as_html(b"<html\nclass=x>"));
    }

    #[test]
    fn polyglots_do_not_sniff_as_html() {
        // Both CORB polyglot fixtures open with `<!--`, which is a JavaScript
        // line comment (Annex B) and is NOT in the HTML signature table.
        assert!(!sniffs_as_html(POLYGLOT));
        assert!(!sniffs_as_html(b"<!-- comment --> <script type='text/javascript'>\n//<![CDATA[\nwindow['p'] = true;\n//]]>--></script>"));
    }

    #[test]
    fn json_parser_breakers() {
        assert!(sniffs_as_json(b")]}'"));
        assert!(sniffs_as_json(b"{}&&"));
        assert!(sniffs_as_json(b"{} &&"));
        assert!(!sniffs_as_json(b"{}"));
        assert!(!sniffs_as_json(JS_BODY));
    }

    #[test]
    fn image_signatures() {
        assert_eq!(image_type_match(PNG_BODY), Some("image/png"));
        assert_eq!(image_type_match(b"\xff\xd8\xff\xe0"), Some("image/jpeg"));
        assert_eq!(image_type_match(b"GIF89a..."), Some("image/gif"));
        assert_eq!(image_type_match(b"GIF87a..."), Some("image/gif"));
        assert_eq!(image_type_match(b"BM...."), Some("image/bmp"));
        assert_eq!(
            image_type_match(b"\x00\x00\x01\x00..."),
            Some("image/x-icon")
        );
        assert_eq!(
            image_type_match(b"\x00\x00\x02\x00..."),
            Some("image/x-icon")
        );
        // "RIFF" + 4 uncompared bytes + "WEBPVP".
        assert_eq!(
            image_type_match(b"RIFF\x00\x01\x00\x00WEBPVP8 "),
            Some("image/webp")
        );
        // A RIFF container that is not WEBP is not an image.
        assert_eq!(image_type_match(b"RIFF\x00\x01\x00\x00WAVEfmt "), None);
        assert_eq!(image_type_match(b""), None);
        assert_eq!(image_type_match(HTML_BODY), None);
        assert_eq!(image_type_match(JS_BODY), None);
    }

    #[test]
    fn audio_video_signatures() {
        assert_eq!(
            audio_video_type_match(b"RIFF\x00\x01\x00\x00WAVEfmt "),
            Some("audio/wave")
        );
        assert_eq!(
            audio_video_type_match(b"FORM\x00\x00\x01\x00AIFFCOMM"),
            Some("audio/aiff")
        );
        assert_eq!(
            audio_video_type_match(b"RIFF\x00\x01\x00\x00AVI LIST"),
            Some("video/avi")
        );
        assert_eq!(audio_video_type_match(b"\x1a\x45\xdf\xa3\x01"), None); // EBML magic alone is not WebM
        assert_eq!(audio_video_type_match(b"ID3\x03\x00"), Some("audio/mpeg"));
        assert_eq!(
            audio_video_type_match(b"OggS\x00\x02"),
            Some("application/ogg")
        );
        assert_eq!(
            audio_video_type_match(b"MThd\x00\x00\x00\x06"),
            Some("audio/midi")
        );
        assert_eq!(audio_video_type_match(b"MThd\x00\x00\x00\x20"), None);
        // MP4: a 12-byte box whose size is a multiple of 4 and whose brand
        // list contains "mp4".
        assert_eq!(
            audio_video_type_match(b"\x00\x00\x00\x14ftypisom\x00\x00\x00\x00mp41"),
            Some("video/mp4")
        );
        // ...but a box size that is not a multiple of 4 is not MP4.
        assert_eq!(
            audio_video_type_match(b"\x00\x00\x00\x13ftypisom\x00\x00\x00\x00mp41"),
            None
        );
        assert_eq!(audio_video_type_match(PNG_BODY), None);
        assert_eq!(audio_video_type_match(JS_BODY), None);
    }

    #[test]
    fn webm_signature_needs_the_webm_doc_type() {
        // A real WebM file head: EBML magic, then a Segment element whose
        // DocType is "webm".
        let mut webm = b"\x1a\x45\xdf\xa3\x01\x00\x00\x00\x00\x00\x00\x00\x1f".to_vec();
        webm.extend_from_slice(b"\x42\x82\x84webm\x00\x00\x00\x00");
        assert_eq!(audio_video_type_match(&webm), Some("video/webm"));
        // The same head with a Matroska (not WebM) doc type does not match.
        let mut mkv = b"\x1a\x45\xdf\xa3\x01\x00\x00\x00\x00\x00\x00\x00\x1f".to_vec();
        mkv.extend_from_slice(b"\x42\x82\x84atros\x00\x00\x00\x00");
        assert_eq!(audio_video_type_match(&mkv), None);
    }

    // -- "parses as JavaScript?" ------------------------------------------

    #[test]
    fn parses_as_javascript_accepts_scripts() {
        assert!(parses_as_javascript(b"window.has_executed_script = true;"));
        assert!(parses_as_javascript(
            b"window['html-js-polyglot.js'] = true;"
        ));
        assert!(parses_as_javascript(b"alert(1);  // Arbitrary JavaScript."));
        assert!(parses_as_javascript(b"var x = {a: [1, 2], b: 'str'};"));
        assert!(parses_as_javascript(
            b"function f() { return /ab+c/gi.test(s); }"
        ));
        assert!(parses_as_javascript(b"let t = `a ${b} c`;"));
        assert!(parses_as_javascript(b"/* block */ x = 1;"));
        // Both CORB polyglot fixtures.
        assert!(parses_as_javascript(POLYGLOT));
        assert!(parses_as_javascript(
            b"<!-- comment --> <script type='text/javascript'>\n//<![CDATA[\nwindow['html-js-polyglot2.js'] = true;\n//]]>--></script>"
        ));
    }

    #[test]
    fn parses_as_javascript_rejects_non_scripts() {
        assert!(!parses_as_javascript(CSS_BODY));
        assert!(!parses_as_javascript(b")]}'"));
        assert!(!parses_as_javascript(HTML_BODY));
        assert!(!parses_as_javascript(b"<svg width=\"920\"></svg>"));
        assert!(!parses_as_javascript(b"<?xml version=\"1.0\"?><svg/>"));
        assert!(!parses_as_javascript(b""));
        // Unbalanced brackets.
        assert!(!parses_as_javascript(b"function f() {"));
        assert!(!parses_as_javascript(b"x = (1;"));
        assert!(!parses_as_javascript(b"x = 1)"));
    }

    #[test]
    fn json_document_parsing() {
        assert!(parses_as_json(b"{\"a\": 1, \"b\": [true, null, \"x\"]}"));
        assert!(parses_as_json(b"[]"));
        assert!(parses_as_json(b"  {\"n\": -1.5e+3}  "));
        assert!(!parses_as_json(b"{\"a\": 1,}"));
        assert!(!parses_as_json(b"{\"a\" 1}"));
        assert!(!parses_as_json(b"window.x = 1;"));
        assert!(!parses_as_json(b""));
    }

    // -- CORB decision table ----------------------------------------------

    #[test]
    fn corb_ignores_same_origin_and_cors() {
        // Same-origin: nothing to protect.
        assert_eq!(
            corb_decision(same_origin(FetchDest::Script), &ct("text/html"), HTML_BODY),
            CorbAction::Allow
        );
        // A `cors` request has already been vetted by the CORS check.
        let cors = CorbRequest {
            dest: FetchDest::Script,
            mode: FetchMode::Cors,
            cross_origin: true,
        };
        assert_eq!(
            corb_decision(cors, &ct("text/html"), HTML_BODY),
            CorbAction::Allow
        );
        // A navigation is not an opaque resource read.
        let nav = CorbRequest {
            dest: FetchDest::Document,
            mode: FetchMode::Navigate,
            cross_origin: true,
        };
        assert_eq!(
            corb_decision(nav, &ct("text/html"), HTML_BODY),
            CorbAction::Allow
        );
    }

    #[test]
    fn corb_blocks_never_sniffable_protected_types() {
        // `script-resource-with-nonsniffable-types.tentative.sub.html`.
        for t in [
            "application/gzip",
            "application/pdf",
            "application/x-gzip",
            "application/x-protobuf",
            "application/zip",
            "multipart/byteranges",
            "multipart/signed",
            "text/csv",
            "text/event-stream",
        ] {
            assert_eq!(
                corb_decision(xorigin(FetchDest::Script), &ct(t), JS_BODY),
                CorbAction::Block,
                "CORB should block {t}"
            );
        }
    }

    #[test]
    fn corb_allows_the_other_types_in_that_test() {
        // Same test's "other" list: these must NOT be blocked.
        for t in ["application/javascript", "text/html", "application/blah"] {
            assert_eq!(
                corb_decision(xorigin(FetchDest::Script), &ct(t), JS_BODY),
                CorbAction::Allow,
                "CORB should allow {t}"
            );
        }
    }

    #[test]
    fn corb_nosniff_plus_protected_type_blocks() {
        // `script-js-mislabeled-as-html-nosniff`, `style-css-mislabeled-as-html-nosniff`,
        // `img-png-mislabeled-as-html-nosniff`.
        for dest in [FetchDest::Script, FetchDest::Style, FetchDest::Image] {
            assert_eq!(
                corb_decision(xorigin(dest), &ct_nosniff("text/html"), JS_BODY),
                CorbAction::Block,
                "nosniff + text/html should block for {dest:?}"
            );
        }
        // ...and the same without nosniff does not, because the body is
        // plainly JavaScript: `script-js-mislabeled-as-html.sub.html`.
        assert_eq!(
            corb_decision(xorigin(FetchDest::Script), &ct("text/html"), JS_BODY),
            CorbAction::Allow
        );
    }

    #[test]
    fn corb_confirmation_sniffing() {
        // A protected label whose bytes agree → block.
        assert_eq!(
            corb_decision(xorigin(FetchDest::Script), &ct("text/html"), HTML_BODY),
            CorbAction::Block
        );
        // A protected label whose bytes disagree → allow.
        assert_eq!(
            corb_decision(xorigin(FetchDest::Script), &ct("text/html"), JS_BODY),
            CorbAction::Allow
        );
        // The polyglot is both, and CORB must not block it.
        assert_eq!(
            corb_decision(xorigin(FetchDest::Script), &ct("text/html"), POLYGLOT),
            CorbAction::Allow
        );
        // A JSON parser breaker confirms a protected label.
        assert_eq!(
            corb_decision(xorigin(FetchDest::Script), &ct("text/html"), b")]}'"),
            CorbAction::Block
        );
    }

    #[test]
    fn corb_img_mime_types_coverage_allow_list() {
        // `img-mime-types-coverage.tentative.sub.html`, "passes" — every one
        // of these is served with a real PNG body and `nosniff`.
        //
        // KYVELIX-W223A: `application/dash+xml` was in this list (the corb
        // fixture comments it "// video format") until the XML exemption was
        // removed. It is now blocked, by CORB's nosniff rule as well as ORB's
        // never-sniffed list, which is what the orb fixture's `fails` array
        // demands for the identical request.
        for t in [
            "image/gif",
            "image/png",
            "image/png;blah",
            "image/svg+xml",
            "application/javascript",
            "application/jsonp",
            "image/gif;HI=THERE",
            "application/octet-stream",
            "application/x-www-form-urlencoded",
            "text/x-json",
            "text/json+blah",
            "application/json+blah",
            "text/xml+blah",
            "application/xml+blah",
            "application/blahjson",
            "text/blahxml",
        ] {
            assert_eq!(
                corb_decision(xorigin(FetchDest::Image), &ct_nosniff(t), PNG_BODY),
                CorbAction::Allow,
                "CORB should allow image with {t}"
            );
        }
    }

    #[test]
    fn dash_xml_is_protected_now() {
        // `fetch/orb/tentative/img-mime-types-coverage.tentative.sub.html`:
        // a cross-origin `no-cors` `application/dash+xml` image served with a
        // real PNG body and `nosniff` has to error, not load.
        assert_eq!(
            orb_decision(
                xorigin(FetchDest::Image),
                &ct_nosniff("application/dash+xml"),
                PNG_BODY
            ),
            CorbAction::Block
        );
        // CORB agrees now that the exemption is gone: `nosniff` plus a
        // sniffable-protected label blocks whatever the body says.
        assert_eq!(
            corb_decision(
                xorigin(FetchDest::Image),
                &ct_nosniff("application/dash+xml"),
                PNG_BODY
            ),
            CorbAction::Block
        );
    }

    #[test]
    fn dash_xml_svg_bodies_still_block_and_svg_is_safelisted() {
        // `img-svg-labeled-as-dash.sub.html`: `application/dash+xml` with an
        // SVG body and no `nosniff` is blocked — it is not an image signature
        // and it does not parse as JavaScript, so ORB's last step rejects it.
        // (KYVELIX-W223A: this used to be exempted; it now reaches the same
        // verdict through the blocklist + the final step instead.)
        assert_eq!(
            orb_decision(
                xorigin(FetchDest::Image),
                &ct("application/dash+xml"),
                b"<svg width=\"920\" height=\"625\" xmlns=\"http://www.w3.org/2000/svg\">\n<rect/>\n</svg>"
            ),
            CorbAction::Block
        );
        // `image/svg+xml` is safelisted outright, body or no body.
        assert_eq!(
            orb_decision(
                xorigin(FetchDest::Image),
                &ct_nosniff("image/svg+xml"),
                b"<svg/>"
            ),
            CorbAction::Allow
        );
    }

    #[test]
    fn corb_img_mime_types_coverage_block_list() {
        // Same test, "fails" — the CORB-protected MIME types, including the
        // case variants and the parameterised ones.
        for t in [
            "text/html",
            "text/json",
            "application/json",
            "text/xml",
            "application/xml",
            "application/blah+json",
            "text/blah+json",
            "application/blah+xml",
            "text/blah+xml",
            "TEXT/HTML",
            "TEXT/JSON",
            "TEXT/BLAH+JSON",
            "APPLICATION/BLAH+XML",
            "text/json;does=it;matter",
            "text/HTML;NO=it;does=NOT",
        ] {
            assert_eq!(
                corb_decision(xorigin(FetchDest::Image), &ct_nosniff(t), PNG_BODY),
                CorbAction::Block,
                "CORB should block image with {t}"
            );
        }
    }

    #[test]
    fn corb_no_content_type_is_allowed() {
        // With nothing to classify there is nothing to protect; ORB may still
        // block on the bytes.
        assert_eq!(
            corb_decision(xorigin(FetchDest::Image), &headers(&[]), PNG_BODY),
            CorbAction::Allow
        );
        assert_eq!(
            corb_decision(xorigin(FetchDest::Script), &headers(&[]), JS_BODY),
            CorbAction::Allow
        );
    }

    // -- ORB decision table -----------------------------------------------

    #[test]
    fn orb_safelisted_types_pass() {
        for t in [
            "application/javascript",
            "text/javascript",
            "text/css",
            "image/svg+xml",
        ] {
            assert_eq!(
                orb_decision(xorigin(FetchDest::Style), &ct(t), CSS_BODY),
                CorbAction::Allow,
                "ORB should safelist {t}"
            );
        }
        // `style-css-with-json-parser-breaker.sub.html`: text/css with a JSON
        // parser breaker body must survive.
        assert_eq!(
            orb_decision(
                xorigin(FetchDest::Style),
                &ct("text/css"),
                b")]}'\n{}\n#header { color: red; }"
            ),
            CorbAction::Allow
        );
    }

    #[test]
    fn orb_blocks_never_sniffed_types_with_an_error() {
        // `response_block.tentative.https.html`: a cross-origin text/csv
        // script is an ORB-style network error.
        assert_eq!(
            orb_decision(xorigin(FetchDest::Script), &ct("text/csv"), b"alert(1);"),
            CorbAction::Block
        );
    }

    #[test]
    fn orb_nosniff_blocklist() {
        for t in [
            "text/html",
            "application/json",
            "text/json",
            "text/xml",
            "application/xml",
        ] {
            assert_eq!(
                orb_decision(xorigin(FetchDest::Image), &ct_nosniff(t), PNG_BODY),
                CorbAction::Block,
                "ORB should block nosniff {t}"
            );
        }
        // nosniff + text/plain is blocked too (the explainer says so
        // explicitly), even though text/plain is not blocklisted.
        assert_eq!(
            orb_decision(
                xorigin(FetchDest::Script),
                &ct_nosniff("text/plain"),
                JS_BODY
            ),
            CorbAction::Block
        );
    }

    #[test]
    fn orb_image_signature_allows_a_mislabelled_png() {
        // `img-png-mislabeled-as-html.sub.html`: text/html, no nosniff, real
        // PNG bytes → the image loads.
        assert_eq!(
            orb_decision(xorigin(FetchDest::Image), &ct("text/html"), PNG_BODY),
            CorbAction::Allow
        );
    }

    #[test]
    fn orb_blocks_a_mislabelled_stylesheet() {
        // `style-css-mislabeled-as-html.sub.html`: text/html, no nosniff, CSS
        // bytes. The bytes are neither an image nor JavaScript, so ORB blocks.
        assert_eq!(
            orb_decision(xorigin(FetchDest::Style), &ct("text/html"), CSS_BODY),
            CorbAction::Block
        );
    }

    #[test]
    fn orb_allows_the_polyglot_script() {
        // `script-html-js-polyglot.sub.html`: text/html, no nosniff, a body
        // that is both valid HTML and valid JavaScript. ORB's last step lets
        // it through.
        assert_eq!(
            orb_decision(xorigin(FetchDest::Script), &ct("text/html"), POLYGLOT),
            CorbAction::Allow
        );
    }

    #[test]
    fn orb_blocks_html_fed_to_a_script() {
        assert_eq!(
            orb_decision(xorigin(FetchDest::Script), &ct("text/html"), HTML_BODY),
            CorbAction::Block
        );
    }

    #[test]
    fn orb_blocks_an_image_essence_the_bytes_disagree_with() {
        assert_eq!(
            orb_decision(
                xorigin(FetchDest::Image),
                &ct("image/png"),
                b"not a png at all"
            ),
            CorbAction::Block
        );
        // ...but the real thing passes.
        assert_eq!(
            orb_decision(xorigin(FetchDest::Image), &ct("image/png"), PNG_BODY),
            CorbAction::Allow
        );
    }

    #[test]
    fn orb_blocks_a_json_body_served_as_something_else() {
        // JSON parses as JavaScript too, so the "and not as JSON" clause is
        // what keeps a lying `text/plain` JSON payload blocked.
        assert_eq!(
            orb_decision(
                xorigin(FetchDest::Script),
                &ct("text/plain"),
                b"{\"secret\": 1}"
            ),
            CorbAction::Block
        );
    }

    #[test]
    fn orb_ignores_same_origin_and_cors() {
        assert_eq!(
            orb_decision(same_origin(FetchDest::Script), &ct("text/html"), HTML_BODY),
            CorbAction::Allow
        );
        let cors = CorbRequest {
            dest: FetchDest::Script,
            mode: FetchMode::Cors,
            cross_origin: true,
        };
        assert_eq!(
            orb_decision(cors, &ct("text/csv"), b"alert(1);"),
            CorbAction::Allow
        );
    }

    // -- Fetch's nosniff decision -----------------------------------------

    #[test]
    fn nosniff_is_inert_without_the_header() {
        // No `X-Content-Type-Options` → the algorithm never runs, whatever
        // the destination or the label.
        for dest in [FetchDest::Script, FetchDest::Style, FetchDest::Image] {
            assert_eq!(
                nosniff_decision(xorigin(dest), &ct("text/html"),),
                CorbAction::Allow,
                "no nosniff header must allow {dest:?}"
            );
        }
    }

    #[test]
    fn nosniff_script_like_destinations_require_javascript() {
        for dest in [
            FetchDest::Script,
            FetchDest::Worker,
            FetchDest::SharedWorker,
            FetchDest::ServiceWorker,
            FetchDest::AudioWorklet,
            FetchDest::PaintWorklet,
        ] {
            assert!(is_script_like(dest), "{dest:?} should be script-like");
            // A JavaScript label is fine.
            assert_eq!(
                nosniff_decision(xorigin(dest), &ct_nosniff("application/javascript")),
                CorbAction::Allow,
                "{dest:?} + application/javascript + nosniff"
            );
            // Anything else — including a missing label — blocks.
            for bad in ["text/html", "text/css", "text/plain", "application/json"] {
                assert_eq!(
                    nosniff_decision(xorigin(dest), &ct_nosniff(bad)),
                    CorbAction::Block,
                    "{dest:?} + {bad} + nosniff"
                );
            }
            assert_eq!(
                nosniff_decision(
                    xorigin(dest),
                    &headers(&[("X-Content-Type-Options", "nosniff")])
                ),
                CorbAction::Block,
                "{dest:?} + no Content-Type + nosniff"
            );
        }
    }

    #[test]
    fn nosniff_style_destination_requires_text_css() {
        assert_eq!(
            nosniff_decision(xorigin(FetchDest::Style), &ct_nosniff("text/css")),
            CorbAction::Allow
        );
        assert_eq!(
            nosniff_decision(
                xorigin(FetchDest::Style),
                &ct_nosniff("text/css; charset=utf-8")
            ),
            CorbAction::Allow
        );
        for bad in ["text/html", "text/plain", "application/json", "image/png"] {
            assert_eq!(
                nosniff_decision(xorigin(FetchDest::Style), &ct_nosniff(bad)),
                CorbAction::Block,
                "style + {bad} + nosniff"
            );
        }
        assert_eq!(
            nosniff_decision(
                xorigin(FetchDest::Style),
                &headers(&[("X-Content-Type-Options", "nosniff")])
            ),
            CorbAction::Block,
            "style + no Content-Type + nosniff"
        );
    }

    #[test]
    fn nosniff_ignores_every_other_destination() {
        // The spec: "considering 'image' was not compatible with deployed
        // content", so images (and audio/video/font/...) are never blocked by
        // the nosniff algorithm — CORB and ORB still apply to them.
        for dest in [
            FetchDest::Image,
            FetchDest::Audio,
            FetchDest::Video,
            FetchDest::Font,
            FetchDest::Track,
            FetchDest::Embed,
            FetchDest::Object,
            FetchDest::Document,
            FetchDest::Empty,
        ] {
            assert!(!is_script_like(dest));
            for mime in ["text/html", "application/json", "text/plain", "image/png"] {
                assert_eq!(
                    nosniff_decision(xorigin(dest), &ct_nosniff(mime)),
                    CorbAction::Allow,
                    "{dest:?} + {mime} + nosniff"
                );
            }
        }
    }

    #[test]
    fn nosniff_ignores_same_origin_and_cors() {
        assert_eq!(
            nosniff_decision(same_origin(FetchDest::Script), &ct_nosniff("text/html")),
            CorbAction::Allow
        );
        let cors = CorbRequest {
            dest: FetchDest::Script,
            mode: FetchMode::Cors,
            cross_origin: true,
        };
        assert_eq!(
            nosniff_decision(cors, &ct_nosniff("text/html")),
            CorbAction::Allow
        );
    }

    #[test]
    fn enforce_runs_the_nosniff_check_after_corb() {
        // A script-like destination with nosniff and a non-JavaScript label is
        // a network error, not an empty body — unless CORB already claimed it.
        let req = request(
            FetchDest::Script,
            FetchMode::NoCors,
            "http://a.example/",
            "http://b.example/x.js",
        );
        // text/plain is not CORB-protected and not ORB-blocklisted, so the
        // nosniff check is what blocks it.
        let resp = response(
            &[
                ("Content-Type", "text/plain"),
                ("X-Content-Type-Options", "nosniff"),
            ],
            JS_BODY,
        );
        assert_eq!(enforce_corb_orb(&req, &resp), ResponseEnforcement::OrbError);

        // The same label for an image destination is not the nosniff check's
        // business — but ORB still blocks nosniff + text/plain, so pick a
        // label ORB is happy with to isolate the destination effect.
        let img_req = request(
            FetchDest::Image,
            FetchMode::NoCors,
            "http://a.example/",
            "http://b.example/x.png",
        );
        let img_resp = response(
            &[
                ("Content-Type", "image/png"),
                ("X-Content-Type-Options", "nosniff"),
            ],
            PNG_BODY,
        );
        assert_eq!(
            enforce_corb_orb(&img_req, &img_resp),
            ResponseEnforcement::Pass
        );

        // KYVELIX-W217A: nosniff plus a BLOCKLISTED label is ORB's step 3d,
        // which now runs BEFORE CORB — so it is a network error even for a
        // destination the destination-aware nosniff check ignores. This is
        // `nosniff.sub.any.js`'s "ORB should block opaque-response-blocklisted
        // MIME type with nosniff": CORB alone would inject an empty body and
        // leave the `fetch()` resolved.
        let html_img = response(
            &[
                ("Content-Type", "text/html"),
                ("X-Content-Type-Options", "nosniff"),
            ],
            PNG_BODY,
        );
        assert_eq!(
            enforce_corb_orb(&img_req, &html_img),
            ResponseEnforcement::OrbError
        );
    }

    // -- combined enforcement ---------------------------------------------

    fn request(dest: FetchDest, mode: FetchMode, page: &str, target: &str) -> Request {
        let mut r = Request::get(Url::parse(target).unwrap());
        let initiator = Origin::from_url(&Url::parse(page).unwrap());
        let meta =
            FetchMetadata::new(Url::parse(target).unwrap(), dest, mode).with_initiator(initiator);
        r.fetch_metadata = Some(meta);
        r
    }

    fn response(hdrs: &[(&str, &str)], body: &[u8]) -> Response {
        Response {
            status: 200,
            reason: "OK".into(),
            http_minor: 1,
            headers: headers(hdrs),
            body: body.to_vec(),
            keep_alive: false,
        }
    }

    #[test]
    fn enforce_passes_when_there_is_no_metadata() {
        // The `Request` default: no Fetch Metadata means same-origin as far
        // as CORB/ORB are concerned, so nothing changes.
        let req = Request::get(Url::parse("http://other.example/x.js").unwrap());
        let resp = response(&[("Content-Type", "text/html")], HTML_BODY);
        assert_eq!(enforce_corb_orb(&req, &resp), ResponseEnforcement::Pass);
    }

    #[test]
    fn enforce_passes_same_origin() {
        let req = request(
            FetchDest::Script,
            FetchMode::NoCors,
            "http://a.example/",
            "http://a.example/x.js",
        );
        let resp = response(&[("Content-Type", "text/html")], HTML_BODY);
        assert_eq!(enforce_corb_orb(&req, &resp), ResponseEnforcement::Pass);
    }

    #[test]
    fn enforce_passes_a_redirect() {
        let mut req = request(
            FetchDest::Script,
            FetchMode::NoCors,
            "http://a.example/",
            "http://b.example/x.js",
        );
        req.fetch_metadata
            .as_mut()
            .unwrap()
            .push_url(Url::parse("http://b.example/x.js").unwrap());
        let mut resp = response(
            &[("Content-Type", "text/html"), ("Location", "/y.js")],
            HTML_BODY,
        );
        resp.status = 302;
        assert_eq!(enforce_corb_orb(&req, &resp), ResponseEnforcement::Pass);
    }

    #[test]
    fn corb_empty_response_rewrites_the_body() {
        // KYVELIX-W217A: the composition no longer routes a never-sniffable
        // type through CORB (ORB's step 3b claims it first — see
        // `enforce_orb_mime_shortcircuit_beats_corb`), so the empty-body
        // rewriting is tested directly. It is still what the CDP layer's
        // MIME-failure compensation injects (`dispatch.rs`), and still what a
        // future body-only CORB rule would produce.
        let req = request(
            FetchDest::Script,
            FetchMode::NoCors,
            "http://a.example/",
            "http://b.example/x.js",
        );
        let resp = response(&[("Content-Type", "text/csv")], b"alert(1);");
        assert_eq!(enforce_corb_orb(&req, &resp), ResponseEnforcement::OrbError);

        let emptied = corb_empty_response(&resp);
        assert!(emptied.body.is_empty());
        assert_eq!(emptied.status, 200);
        assert_eq!(emptied.header("Content-Length"), Some("0"));
        // The declared type survives — the page sees the same headers it
        // would have seen, just with no bytes behind them.
        assert_eq!(emptied.header("Content-Type"), Some("text/csv"));
    }

    #[test]
    fn enforce_orb_mime_shortcircuit_beats_corb() {
        // KYVELIX-W217A: ORB's label-level short-circuits run BEFORE CORB, so
        // a never-sniffable type is a network error rather than an empty body.
        // `response_block.tentative.https.html` demands exactly that for a
        // cross-origin `text/csv` script, from both the `<script>` and the
        // `fetch()` probe.
        let req = request(
            FetchDest::Script,
            FetchMode::NoCors,
            "http://a.example/",
            "http://b.example/x.js",
        );
        let resp = response(&[("Content-Type", "text/csv")], b"alert(1);");
        assert_eq!(enforce_corb_orb(&req, &resp), ResponseEnforcement::OrbError);

        // ... and so is nosniff plus a blocklisted type.
        let json = response(
            &[
                ("Content-Type", "application/json"),
                ("X-Content-Type-Options", "nosniff"),
            ],
            b"{\"hello\": \"world\"}",
        );
        assert_eq!(enforce_corb_orb(&req, &json), ResponseEnforcement::OrbError);
    }

    #[test]
    fn enforce_orb_gives_an_error() {
        let req = request(
            FetchDest::Style,
            FetchMode::NoCors,
            "http://a.example/",
            "http://b.example/s.css",
        );
        let resp = response(&[("Content-Type", "text/html")], CSS_BODY);
        assert_eq!(enforce_corb_orb(&req, &resp), ResponseEnforcement::OrbError);
    }

    #[test]
    fn enforce_allows_a_legitimate_cross_origin_script() {
        let req = request(
            FetchDest::Script,
            FetchMode::NoCors,
            "http://a.example/",
            "http://b.example/x.js",
        );
        let resp = response(&[("Content-Type", "application/javascript")], JS_BODY);
        assert_eq!(enforce_corb_orb(&req, &resp), ResponseEnforcement::Pass);
    }

    #[test]
    fn enforce_allows_a_legitimate_cross_origin_image() {
        let req = request(
            FetchDest::Image,
            FetchMode::NoCors,
            "http://a.example/",
            "http://b.example/x.png",
        );
        let resp = response(&[("Content-Type", "image/png")], PNG_BODY);
        assert_eq!(enforce_corb_orb(&req, &resp), ResponseEnforcement::Pass);
    }

    #[test]
    fn enforce_blocks_never_sniffed_images_the_orb_suite_demands() {
        // KYVELIX-W223A: `fetch/orb/tentative/img-mime-types-coverage.
        // tentative.sub.html` serves these through `fetch/nosniff/resources/
        // image.py` — a real 96x96 PNG body, `X-Content-Type-Options:
        // nosniff`, cross-origin, destination `image` — and requires an error
        // event. The PNG signature would otherwise allow every one of them.
        let req = request(
            FetchDest::Image,
            FetchMode::NoCors,
            "http://a.example/",
            "http://b.example/x",
        );
        for t in [
            "application/dash+xml",
            "application/msword",
            "application/vnd.ms-excel",
            "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
            "application/vnd.apple.mpegurl",
            "audio/mpegurl",
            "text/vtt",
            "application/x-protobuffer",
        ] {
            let resp = response(
                &[("Content-Type", t), ("X-Content-Type-Options", "nosniff")],
                PNG_BODY,
            );
            assert_eq!(
                enforce_corb_orb(&req, &resp),
                ResponseEnforcement::OrbError,
                "ORB should block a cross-origin image labelled {t}"
            );
        }
    }

    #[test]
    fn corb_action_helpers() {
        assert!(CorbAction::Block.is_block());
        assert!(!CorbAction::Allow.is_block());
        assert!(!CorbAction::Warn.is_block());
        assert!(ResponseEnforcement::CorbEmptyBody.is_blocked());
        assert!(ResponseEnforcement::OrbError.is_blocked());
        assert!(!ResponseEnforcement::Pass.is_blocked());
    }

    // -- W215A: the tightened JavaScript scanner ---------------------------

    /// The `fetch/orb/resources/script-utf16-bom.js` fixture: UTF-16LE with a
    /// BOM, so every other byte is NUL.
    fn utf16le(s: &str) -> Vec<u8> {
        let mut v = vec![0xFF, 0xFE];
        for unit in s.encode_utf16() {
            v.extend_from_slice(&unit.to_le_bytes());
        }
        v
    }

    #[test]
    fn scanner_rejects_prose() {
        // `fetch/orb/resources/text.txt`, verbatim — the body
        // `known-mime-type.sub.any.js` expects ORB to block.
        assert!(!parses_as_javascript(b"hello, world!"));
        // Any run of adjacent words fails the same way.
        assert!(!parses_as_javascript(b"This is a test"));
        assert!(!parses_as_javascript(b"The quick brown fox jumps"));
        // A newline between two words makes them two statements, which is
        // perfectly good JavaScript.
        assert!(parses_as_javascript(b"hello\nworld"));
        // So does an operator: `a && b` is one expression, not two values.
        assert!(parses_as_javascript(b"a && b"));
    }

    #[test]
    fn scanner_rejects_unterminated_constructs() {
        assert!(!parses_as_javascript(b"x = \"abc"));
        assert!(!parses_as_javascript(b"x = 'abc"));
        assert!(!parses_as_javascript(b"x = `abc"));
        assert!(!parses_as_javascript(b"x = /abc"));
        assert!(!parses_as_javascript(b"/* abc"));
        // A line comment needs no terminator: it ends at the newline or EOF.
        assert!(parses_as_javascript(b"x = 1; // abc"));
        // ...and a block comment that closes is fine.
        assert!(parses_as_javascript(b"/* abc */ x = 1;"));
    }

    #[test]
    fn scanner_rejects_mismatched_brackets() {
        // Every bracket type balances individually; the nesting does not.
        assert!(!parses_as_javascript(b"([)]"));
        assert!(!parses_as_javascript(b"x = (1]"));
        assert!(!parses_as_javascript(b"{)"));
        // A statement may not start on a closer either.
        assert!(!parses_as_javascript(b") x = 1;"));
    }

    #[test]
    fn scanner_position_rules() {
        // `)` may be followed by an identifier on the same line: `if (x) foo`
        // is a statement.
        assert!(parses_as_javascript(b"if (x) foo"));
        // Postfix `++` ends a statement; a unary `+` does not.
        assert!(parses_as_javascript(b"x++"));
        assert!(parses_as_javascript(b"x++ +y"));
        assert!(parses_as_javascript(b"x + +y"));
        assert!(!parses_as_javascript(b"x +"));
        // A statement cannot start on an infix operator...
        assert!(!parses_as_javascript(b",x"));
        // ...nor end on one.
        assert!(!parses_as_javascript(b"x,"));
    }

    #[test]
    fn scanner_accepts_the_wpt_script_fixtures() {
        // Every `fetch/orb/resources/script-*.js` body that
        // `known-mime-type.sub.any.js` expects to load, byte for byte.
        assert!(parses_as_javascript(b"window.has_executed_script = true;"));
        assert!(parses_as_javascript(
            b"\"use strict\";\nfunction fn() {\n  return \"\xa7A\xf1\";\n}\n"
        ));
        assert!(parses_as_javascript(
            b"function f() {\n  \"use asm\";\n  return {};\n}\n"
        ));
        // `script-asm-js-invalid.js` is not valid asm.js, but it is valid
        // JavaScript, and JavaScript is all ORB asks about.
        assert!(parses_as_javascript(
            b"function f() {\n  \"use asm\";\n  return;\n}\n"
        ));
        assert!(parses_as_javascript(&utf16le(
            "\"use strict\";\nfunction fn() {\n  return 42;\n}\n"
        )));
        // The same body without the BOM: the NUL-interleaved bytes still read
        // as a script, so the remaining
        // `script-utf16-without-bom-hint-charset` failure is the script
        // loader's decode, not this scanner.
        let mut no_bom = utf16le("\"use strict\";\nfunction fn() {\n  return 42;\n}\n");
        no_bom.drain(..2);
        assert!(parses_as_javascript(&no_bom));
    }

    // -- W215A: ORB's font blocklist ---------------------------------------

    #[test]
    fn fonts_are_orb_never_sniffable_but_not_corb_protected() {
        for t in [
            "font/collection",
            "font/otf",
            "font/sfnt",
            "font/ttf",
            "font/woff",
            "font/woff2",
            "application/font-sfnt",
            "application/font-woff",
            "application/font-woff2",
            "application/vnd.ms-fontobject",
            "application/x-font-ttf",
            "application/x-font-otf",
        ] {
            let mime = MimeType::parse(t).unwrap();
            assert!(is_never_sniffable_font(&mime), "{t} should be an ORB font");
            // CORB must NOT claim them: a CORB block is an empty body that
            // `fetch()` resolves with, and `known-mime-type.sub.any.js` wants
            // a network error for font/ttf.
            assert!(
                !is_never_sniffable_protected(&mime),
                "{t} must stay off CORB's list"
            );
        }
        for t in [
            "text/plain",
            "image/png",
            "application/json",
            "text/html",
            "application/zip",
        ] {
            assert!(
                !is_never_sniffable_font(&MimeType::parse(t).unwrap()),
                "{t} is not a font"
            );
        }
    }

    #[test]
    fn orb_blocks_a_font_label_whatever_the_bytes() {
        // `known-mime-type.sub.any.js`: expected_block(font.ttf,
        // contentType("font/ttf")). A body that would otherwise sail through
        // the JavaScript check proves the block comes from the label.
        assert_eq!(
            orb_decision(
                xorigin(FetchDest::Script),
                &ct("font/ttf"),
                b"window.x = 1;"
            ),
            CorbAction::Block
        );
        // The real fixture's sfnt header, under the modern and legacy labels.
        let ttf: &[u8] = b"\x00\x01\x00\x00\x00\x0e\x00\x80\x00\x03\x00\x60BASE";
        for t in [
            "font/ttf",
            "font/otf",
            "font/sfnt",
            "font/woff2",
            "application/x-font-ttf",
        ] {
            assert_eq!(
                orb_decision(xorigin(FetchDest::Image), &ct(t), ttf),
                CorbAction::Block,
                "ORB should block {t}"
            );
        }
        // Labels are case-insensitive.
        assert_eq!(
            orb_decision(xorigin(FetchDest::Image), &ct("FONT/TTF"), ttf),
            CorbAction::Block
        );
        // And it is an ORB block — a network error — not CORB's empty body.
        let req = request(
            FetchDest::Script,
            FetchMode::NoCors,
            "http://a.example/",
            "http://b.example/f.ttf",
        );
        let resp = response(&[("Content-Type", "font/ttf")], ttf);
        assert_eq!(enforce_corb_orb(&req, &resp), ResponseEnforcement::OrbError);
    }

    #[test]
    fn orb_allows_a_response_with_no_mime_type() {
        // `unknown-mime-type.sub.any.js`: font.ttf, text.ttf and data.json
        // served with an empty Content-Type are all expected to load.
        let ttf: &[u8] = b"\x00\x01\x00\x00\x00\x0e\x00\x80\x00\x03\x00\x60BASE";
        for body in [
            ttf,
            b"{\"secret\": 1}".as_slice(),
            b"window.x = 1;".as_slice(),
        ] {
            assert_eq!(
                orb_decision(xorigin(FetchDest::Script), &headers(&[]), body),
                CorbAction::Allow,
                "ORB should allow an unlabelled response"
            );
            // An empty Content-Type header is the same as a missing one.
            assert_eq!(
                orb_decision(xorigin(FetchDest::Script), &ct(""), body),
                CorbAction::Allow
            );
        }
        // An unlabelled PNG still rides the image signature, which the
        // explainer runs before the mimeType-failure step.
        assert_eq!(
            orb_decision(xorigin(FetchDest::Image), &headers(&[]), PNG_BODY),
            CorbAction::Allow
        );
        // ...but `nosniff` with no label to trust still blocks — the
        // explainer's nosniff step comes first, and `nosniff.sub.any.js`
        // asserts exactly this for data.json.
        assert_eq!(
            orb_decision(
                xorigin(FetchDest::Script),
                &headers(&[("X-Content-Type-Options", "nosniff")]),
                b"{\"secret\": 1}"
            ),
            CorbAction::Block
        );
        let req = request(
            FetchDest::Script,
            FetchMode::NoCors,
            "http://a.example/",
            "http://b.example/x.json",
        );
        let resp = response(&[("X-Content-Type-Options", "nosniff")], b"{\"secret\": 1}");
        assert_eq!(enforce_corb_orb(&req, &resp), ResponseEnforcement::OrbError);
    }

    // -- W217A: the status-conditional ORB steps ---------------------------

    #[test]
    fn orb_blocks_a_206_of_a_blocklisted_type() {
        // `status.sub.any.js`: "ORB should block opaque-response-blocklisted
        // MIME type with status 206" — `data.json` served `status(206)` with
        // no `Content-Range`, which is not a valid partial response either.
        let json: &[u8] = b"{\n  \"hello\": \"world\"\n}\n";
        assert_eq!(
            orb_decision_with_status(
                xorigin(FetchDest::Script),
                &ct("application/json"),
                json,
                206
            ),
            CorbAction::Block
        );
        // The same response at 200 keeps its old verdict (blocked by the
        // JavaScript-and-not-JSON test, since the body IS JSON).
        assert_eq!(
            orb_decision_with_status(
                xorigin(FetchDest::Script),
                &ct("application/json"),
                json,
                200
            ),
            CorbAction::Block
        );
    }

    #[test]
    fn orb_validates_a_206_partial_response() {
        // `content-range.sub.any.js`: a range that starts at byte 0 is a
        // legitimate first slice and rides the image signature; a range that
        // starts in the middle is not.
        let first = headers(&[
            ("Content-Type", "image/png"),
            ("Content-Range", "bytes 0-99/1010"),
        ]);
        assert_eq!(
            orb_decision_with_status(xorigin(FetchDest::Image), &first, PNG_BODY, 206),
            CorbAction::Allow
        );
        let middle = headers(&[
            ("Content-Type", "image/png"),
            ("Content-Range", "bytes 10-99/1010"),
        ]);
        assert_eq!(
            orb_decision_with_status(xorigin(FetchDest::Image), &middle, PNG_BODY, 206),
            CorbAction::Block
        );
        // A 206 with no `Content-Range` at all is not a partial response.
        assert_eq!(
            orb_decision_with_status(xorigin(FetchDest::Image), &ct("image/png"), PNG_BODY, 206),
            CorbAction::Block
        );
        // An unsatisfiable range (`bytes */1010`) does not start at 0 either.
        let unsat = headers(&[
            ("Content-Type", "image/png"),
            ("Content-Range", "bytes */1010"),
        ]);
        assert_eq!(
            orb_decision_with_status(xorigin(FetchDest::Image), &unsat, PNG_BODY, 206),
            CorbAction::Block
        );
    }

    #[test]
    fn partial_response_starts_at_zero_parses_the_header() {
        assert!(partial_response_starts_at_zero(&headers(&[(
            "Content-Range",
            "bytes 0-99/1010"
        )])));
        assert!(partial_response_starts_at_zero(&headers(&[(
            "Content-Range",
            "bytes 0-0/1"
        )])));
        assert!(!partial_response_starts_at_zero(&headers(&[(
            "Content-Range",
            "bytes 10-99/1010"
        )])));
        assert!(!partial_response_starts_at_zero(&headers(&[(
            "Content-Range",
            "bytes */1010"
        )])));
        assert!(!partial_response_starts_at_zero(&headers(&[(
            "Content-Range",
            "none 0-99/1010"
        )])));
        // The complete length is not what ORB validates — only the first byte
        // position is — so a bare `bytes 0-99` still starts at zero.
        assert!(partial_response_starts_at_zero(&headers(&[(
            "Content-Range",
            "bytes 0-99"
        )])));
        assert!(!partial_response_starts_at_zero(&headers(&[])));
    }

    #[test]
    fn orb_fails_open_on_a_non_ok_status_with_a_benign_label() {
        // `unknown-mime-type.sub.any.js`: the fixture server answers a missing
        // `text.ttf` with 404 + `text/plain` + "Not Found", and the test
        // requires the fetch to RESOLVE. Chromium reaches the same verdict by
        // not implementing the explainer's "status is not an ok status" step
        // at all; kyvelix narrows it to responses that claim a protected type.
        let not_found: &[u8] = b"Not Found";
        for label in ["text/plain", "text/html", "application/octet-stream"] {
            // text/html is blocklisted, so only the benign labels fail open.
            let expected = if label == "text/html" {
                CorbAction::Block
            } else {
                CorbAction::Allow
            };
            assert_eq!(
                orb_decision_with_status(xorigin(FetchDest::Script), &ct(label), not_found, 404),
                expected,
                "ORB's verdict for a 404 labelled {label}"
            );
        }
        // No label at all, and a 500: both fail open.
        assert_eq!(
            orb_decision_with_status(xorigin(FetchDest::Script), &headers(&[]), not_found, 404),
            CorbAction::Allow
        );
        assert_eq!(
            orb_decision_with_status(
                xorigin(FetchDest::Script),
                &ct("text/plain"),
                not_found,
                500
            ),
            CorbAction::Allow
        );
    }

    #[test]
    fn orb_blocks_a_non_ok_status_that_claims_a_protected_type() {
        // `status.sub.any.js`: "ORB should block opaque response with non-ok
        // status" — `data.json` served `status(302)` with no `Location`, so
        // the caller cannot follow it and has to hand the response back.
        let json: &[u8] = b"{\n  \"hello\": \"world\"\n}\n";
        for status in [302u16, 301, 404, 500] {
            assert_eq!(
                orb_decision_with_status(
                    xorigin(FetchDest::Script),
                    &ct("application/json"),
                    json,
                    status
                ),
                CorbAction::Block,
                "ORB should block a {status} that claims application/json"
            );
        }
        // A font and an archive claim protected types too.
        let ttf: &[u8] = b"\x00\x01\x00\x00\x00\x0e\x00\x80\x00\x03\x00\x60BASE";
        assert_eq!(
            orb_decision_with_status(xorigin(FetchDest::Script), &ct("font/ttf"), ttf, 404),
            CorbAction::Block
        );
        assert_eq!(
            orb_decision_with_status(
                xorigin(FetchDest::Script),
                &ct("application/zip"),
                JS_BODY,
                404
            ),
            CorbAction::Block
        );
    }

    #[test]
    fn enforce_blocks_a_redirect_the_caller_cannot_follow() {
        // A 30x WITH a `Location` is a hop the caller follows, so the page
        // never sees its body and ORB has nothing to say.
        let mut req = request(
            FetchDest::Script,
            FetchMode::NoCors,
            "http://a.example/",
            "http://b.example/x.js",
        );
        req.fetch_metadata
            .as_mut()
            .unwrap()
            .push_url(Url::parse("http://b.example/x.js").unwrap());
        let mut followed = response(
            &[("Content-Type", "application/json"), ("Location", "/y.js")],
            b"{}",
        );
        followed.status = 302;
        assert_eq!(enforce_corb_orb(&req, &followed), ResponseEnforcement::Pass);

        // The same response with NO `Location` is not followable: it is the
        // final response, and ORB's non-ok-status step blocks it.
        let mut stranded = response(&[("Content-Type", "application/json")], b"{}");
        stranded.status = 302;
        assert_eq!(
            enforce_corb_orb(&req, &stranded),
            ResponseEnforcement::OrbError
        );
    }

    // -- KYVELIX-W234A: HLS playlist / segment handling --------------------

    /// A real MPEG-TS packet pair: two 188-byte packets, each opening with
    /// the 0x47 sync byte.
    const MPEG_TS_BODY: &[u8] = &[0x47; 376];
    /// The `#EXTM3U` magic every RFC 8216 playlist starts with.
    const HLS_PLAYLIST_BODY: &[u8] =
        b"#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:6\n#EXTINF:6.0,\nseg.ts\n#EXT-X-ENDLIST\n";
    const MP4_BODY: &[u8] = b"\x00\x00\x00\x14ftypisom\x00\x00\x00\x00mp41";
    const JSON_BODY: &[u8] = b"{\n  \"hello\": \"world\"\n}\n";

    #[test]
    fn audio_video_signatures_hls() {
        // MPEG-TS: two sync bytes 188 apart.
        assert_eq!(audio_video_type_match(MPEG_TS_BODY), Some("video/mp2t"));
        // A lone 0x47 ('G') is not a sync pair.
        assert_eq!(audio_video_type_match(b"G\x00\x00\x00"), None);
        // 0x47 at 0 but not at 188.
        let mut almost = [0u8; 189];
        almost[0] = 0x47;
        assert_eq!(audio_video_type_match(&almost), None);
        // HLS playlist magic.
        assert_eq!(
            audio_video_type_match(HLS_PLAYLIST_BODY),
            Some("application/vnd.apple.mpegurl")
        );
        // ...but not a bare `#` comment that is not the magic.
        assert_eq!(audio_video_type_match(b"#EXT-X-VERSION:3\n"), None);
    }

    #[test]
    fn orb_allows_hls_playlist_for_media_dest() {
        // A media element fetching a playlist labelled with the RFC 8216
        // types: allowed, even with nosniff (the label is the manifest).
        for mime in ["application/vnd.apple.mpegurl", "audio/mpegurl"] {
            assert_eq!(
                orb_decision(
                    xorigin(FetchDest::Video),
                    &ct_nosniff(mime),
                    HLS_PLAYLIST_BODY
                ),
                CorbAction::Allow,
                "media dest + {mime}"
            );
            assert_eq!(
                orb_decision(xorigin(FetchDest::Audio), &ct(mime), HLS_PLAYLIST_BODY),
                CorbAction::Allow,
                "audio dest + {mime}"
            );
        }
        // ...and the same types stay blocked for non-media destinations
        // (the `img-mime-types-coverage` contract).
        for dest in [FetchDest::Image, FetchDest::Empty, FetchDest::Script] {
            assert_eq!(
                orb_decision(
                    xorigin(dest),
                    &ct_nosniff("application/vnd.apple.mpegurl"),
                    PNG_BODY
                ),
                CorbAction::Block,
                "{dest:?} + mpegurl + nosniff"
            );
        }
    }

    #[test]
    fn orb_allows_octet_stream_hls_playlist_for_media_dest() {
        // The common misconfiguration: a playlist served as
        // application/octet-stream. The #EXTM3U magic is recognized as media.
        assert_eq!(
            orb_decision(
                xorigin(FetchDest::Video),
                &ct("application/octet-stream"),
                HLS_PLAYLIST_BODY
            ),
            CorbAction::Allow
        );
        // Same bytes, non-media destination: still blocked.
        assert_eq!(
            orb_decision(
                xorigin(FetchDest::Empty),
                &ct("application/octet-stream"),
                HLS_PLAYLIST_BODY
            ),
            CorbAction::Block
        );
    }

    #[test]
    fn orb_allows_mpegts_segment_for_media_dest() {
        // A .ts segment served as application/octet-stream: recognized as
        // MPEG-TS and allowed for a media destination with a 200.
        assert_eq!(
            orb_decision(
                xorigin(FetchDest::Video),
                &ct("application/octet-stream"),
                MPEG_TS_BODY
            ),
            CorbAction::Allow
        );
        // ...and as a 206 partial response (media range request) whose
        // Content-Range starts at 0.
        let range = headers(&[
            ("Content-Type", "application/octet-stream"),
            ("Content-Range", "bytes 0-375/376"),
        ]);
        assert_eq!(
            orb_decision_with_status(xorigin(FetchDest::Video), &range, MPEG_TS_BODY, 206),
            CorbAction::Allow
        );
        // A non-media destination is blocked, as before.
        assert_eq!(
            orb_decision(
                xorigin(FetchDest::Empty),
                &ct("application/octet-stream"),
                MPEG_TS_BODY
            ),
            CorbAction::Block
        );
    }

    #[test]
    fn orb_blocks_mp4_segment_for_media_dest_until_range_requests() {
        // kyvelix does not model the media "initial" request state yet, so an
        // MP4 segment fetched by a media element is still blocked at the
        // audio/video signature step. Only the two HLS shapes (#EXTM3U
        // playlist, MPEG-TS segment) and the mpegurl label are carved out.
        // Revisit when media range requests are modelled.
        assert_eq!(
            orb_decision(
                xorigin(FetchDest::Video),
                &ct("application/octet-stream"),
                MP4_BODY
            ),
            CorbAction::Block
        );
        // ...and the same bytes for a non-media destination are blocked too.
        assert_eq!(
            orb_decision(
                xorigin(FetchDest::Empty),
                &ct("application/octet-stream"),
                MP4_BODY
            ),
            CorbAction::Block
        );
    }

    #[test]
    fn orb_blocks_non_media_segment_for_media_dest() {
        // The `hls.html` "non-media segment" case: a cross-origin JSON
        // document fetched as a media segment is blocked (the page observes
        // an error, not the JSON).
        assert_eq!(
            orb_decision(
                xorigin(FetchDest::Video),
                &ct("application/json"),
                JSON_BODY
            ),
            CorbAction::Block
        );
    }

    #[test]
    fn enforce_allows_hls_playlist_for_media_dest() {
        let req = request(
            FetchDest::Video,
            FetchMode::NoCors,
            "http://a.example/",
            "http://b.example/x.m3u8",
        );
        let resp = response(
            &[
                ("Content-Type", "application/vnd.apple.mpegurl"),
                ("X-Content-Type-Options", "nosniff"),
            ],
            HLS_PLAYLIST_BODY,
        );
        assert_eq!(enforce_corb_orb(&req, &resp), ResponseEnforcement::Pass);
    }

    #[test]
    fn enforce_blocks_hls_playlist_for_image_dest() {
        // The `img-mime-types-coverage` contract: an <img> labelled mpegurl
        // with nosniff is still an error, even though a <video> may load it.
        let req = request(
            FetchDest::Image,
            FetchMode::NoCors,
            "http://a.example/",
            "http://b.example/x.m3u8",
        );
        let resp = response(
            &[
                ("Content-Type", "application/vnd.apple.mpegurl"),
                ("X-Content-Type-Options", "nosniff"),
            ],
            PNG_BODY,
        );
        assert_eq!(enforce_corb_orb(&req, &resp), ResponseEnforcement::OrbError);
    }
}
