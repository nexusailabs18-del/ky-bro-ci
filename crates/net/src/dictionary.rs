//! KYVELIX-W247A: Compression Dictionary Transport
//! (draft-ietf-httpbis-compression-dictionary) — the dictionary store, the
//! `Available-Dictionary` request header and the `dcb`/`dcz` payload framing.
//!
//! Before this module the engine had no compression-dictionary support at all:
//! a `Use-As-Dictionary` response header was ignored, no `Available-Dictionary`
//! request header was ever emitted, and a `Content-Encoding: dcb`/`dcz`
//! response reached the page as raw bytes. The WPT
//! `fetch/compression-dictionary` suite scored 3/31 for exactly that reason.
//!
//! # What lives here
//!
//! * [`Dictionary`] / [`DictionaryStore`] — the store, keyed by the SHA-256 of
//!   the dictionary content (the same hash the `Available-Dictionary` header
//!   and the `dcb`/`dcz` payloads carry).
//! * [`parse_use_as_dictionary`] — the RFC 8941 structured-field dictionary
//!   parser for the `Use-As-Dictionary` response header.
//! * [`DictionaryStore::available_dictionary`] — the `Available-Dictionary`
//!   request-header value for one request, i.e. the origin + URL-pattern +
//!   destination match.
//! * [`dcb_payload`] / [`dcz_payload`] — the `dcb` (brotli-with-dictionary,
//!   RFC 7932 + the CDT draft) and `dcz` (zstd-with-dictionary, RFC 8878 + the
//!   CDT draft) framing: magic, the 32-byte dictionary hash, then the
//!   compressed bytes. The codings themselves are undone in
//!   [`crate::content_encoding`].
//!
//! # Deliberate non-goals
//!
//! No `type=sbrotli` (serialized brotli shared dictionary) support — the
//! vendored `brotli-decompressor` exposes only the raw LZ77 prefix dictionary
//! API, so an `sbrotli` dictionary is stored but cannot be decoded yet. No
//! persistence: the store lives in the [`crate::client::Client`] that learned
//! the dictionary, matching Chrome's per-profile in-memory store.

use std::collections::HashMap;

use sha2::{Digest, Sha256};

use crate::error::NetError;
use crate::fetch_metadata::FetchDest;
use crate::headers::Headers;

/// The `Use-As-Dictionary` response header that registers a dictionary.
pub const USE_AS_DICTIONARY: &str = "Use-As-Dictionary";

/// The `Available-Dictionary` request header that offers one.
pub const AVAILABLE_DICTIONARY: &str = "Available-Dictionary";

/// The `Dictionary-ID` request header naming the dictionary being offered.
pub const DICTIONARY_ID: &str = "Dictionary-ID";

/// How many dictionaries one store keeps. A page that registers more than
/// this has lost the plot; the oldest entries are evicted so a hostile origin
/// cannot grow the store without bound.
pub const MAX_DICTIONARIES: usize = 256;

/// How large one dictionary may be (16 MiB). Chrome caps dictionary content
/// far lower; this only exists so a hostile origin cannot OOM the process.
pub const MAX_DICTIONARY_BYTES: usize = 16 << 20;

/// `dcb` magic — `0xFF` then `DCB` (RFC 7932 brotli, dictionary coding).
pub const DCB_MAGIC: [u8; 4] = [0xff, b'D', b'C', b'B'];

/// `dcb` framing: magic (4) + SHA-256 of the dictionary (32).
pub const DCB_HEADER_LEN: usize = 4 + 32;

/// `dcz` magic — the zstd frame magic (RFC 8878) plus the CDT draft's
/// 4-byte dictionary-hash length prefix (`0x20 0x00 0x00 0x00` = 32).
pub const DCZ_MAGIC: [u8; 8] = [0x5e, 0x2a, 0x4d, 0x18, 0x20, 0x00, 0x00, 0x00];

/// `dcz` framing: magic (8) + SHA-256 of the dictionary (32).
pub const DCZ_HEADER_LEN: usize = 8 + 32;

/// SHA-256 of `data` — the key a dictionary is stored under and the value the
/// `Available-Dictionary` header and the `dcb`/`dcz` payloads carry.
pub fn sha256(data: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(data);
    h.finalize().into()
}

/// The `Available-Dictionary` field value for `hash`: an RFC 8941 Byte
/// Sequence, i.e. the base64 SHA-256 wrapped in colons.
pub fn available_dictionary_value(hash: &[u8; 32]) -> String {
    format!(":{}:", base64_hash(hash))
}

/// Standard-base64 (no padding variants, no line breaks) of a 32-byte hash.
pub fn base64_hash(hash: &[u8; 32]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(hash)
}

/// Parse a `:base64:` byte sequence back into the 32-byte hash it names.
pub fn parse_available_dictionary(value: &str) -> Option<[u8; 32]> {
    let inner = value.trim().strip_prefix(':')?.strip_suffix(':')?;
    use base64::Engine;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(inner)
        .ok()?;
    bytes.try_into().ok()
}

// ---------------------------------------------------------------------------
// `dcb` / `dcz` framing.
// ---------------------------------------------------------------------------

/// Split a `dcb` payload into `(dictionary hash, compressed bytes)`.
///
/// `None` when the payload is too short or does not start with
/// [`DCB_MAGIC`] — a body that claims `Content-Encoding: dcb` without the
/// framing is corrupt, and the caller must fail the decode rather than hand
/// the page the raw bytes.
pub fn dcb_payload(body: &[u8]) -> Option<([u8; 32], &[u8])> {
    split_payload(body, &DCB_MAGIC, DCB_HEADER_LEN)
}

/// Split a `dcz` payload into `(dictionary hash, compressed bytes)`.
pub fn dcz_payload(body: &[u8]) -> Option<([u8; 32], &[u8])> {
    split_payload(body, &DCZ_MAGIC, DCZ_HEADER_LEN)
}

fn split_payload<'a>(
    body: &'a [u8],
    magic: &[u8],
    header_len: usize,
) -> Option<([u8; 32], &'a [u8])> {
    if body.len() < header_len || &body[..magic.len()] != magic {
        return None;
    }
    let hash: [u8; 32] = body[magic.len()..header_len].try_into().ok()?;
    Some((hash, &body[header_len..]))
}

// ---------------------------------------------------------------------------
// `Use-As-Dictionary` — an RFC 8941 structured-field dictionary.
// ---------------------------------------------------------------------------

/// One parsed `Use-As-Dictionary` value.
///
/// The CDT draft's ABNF is a Structured Field Dictionary whose members are
/// `match` (sf-string, required), `match-dest` (sf-list of sf-strings),
/// `id` (sf-string), `type` (sf-token: `raw` or `sbrotli`) and
/// `last-modified`/`expires` (sf-string dates, parsed but not enforced).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UseAsDictionary {
    /// The URL patterns this dictionary may serve.
    pub matches: Vec<String>,
    /// The request destinations this dictionary may serve. Empty means "any
    /// destination" — both an absent `match-dest` and an empty inner list
    /// (`match-dest=()`) are wildcards per the CDT draft.
    pub match_dest: Vec<String>,
    /// The dictionary's `id`, used by tests and by `Clear-Site-Data`
    /// bookkeeping.
    pub id: Option<String>,
    /// The `type` tokens (`raw`, `sbrotli`).
    pub types: Vec<String>,
}

impl UseAsDictionary {
    /// Whether `dest` is one this dictionary serves.
    ///
    /// An empty [`UseAsDictionary::match_dest`] is a wildcard: an absent
    /// `match-dest` and an empty inner list (`match-dest=()`) both mean "any
    /// destination" per the CDT draft. Inside a non-empty list the empty
    /// string is a real token naming the empty destination — what a plain
    /// `fetch()` sends — so `match-dest=("")` serves a `fetch()` and
    /// `match-dest=("asdf" "")` serves it too, which is exactly what the WPT
    /// suite asserts.
    pub fn serves_dest(&self, dest: FetchDest) -> bool {
        if self.match_dest.is_empty() {
            return true;
        }
        self.match_dest.iter().any(|d| {
            d.eq_ignore_ascii_case(dest.as_str()) || (d.is_empty() && dest == FetchDest::Empty)
        })
    }

    /// Whether `url` is one this dictionary serves (any of its `match`
    /// patterns, see [`url_pattern_matches`]).
    pub fn serves_url(&self, url: &url::Url) -> bool {
        self.matches.iter().any(|p| url_pattern_matches(p, url))
    }

    /// The length of the longest `match` pattern that serves `url`.
    ///
    /// This is the CDT draft's specificity measure: when several dictionaries
    /// serve a request, the one with the longest matching pattern wins (the
    /// WPT suite's "Best match algorithm prioritizes dictionaries with longer
    /// match patterns" case).
    pub fn match_specificity(&self, url: &url::Url) -> usize {
        self.matches
            .iter()
            .filter(|p| url_pattern_matches(p, url))
            .map(|p| p.len())
            .max()
            .unwrap_or(0)
    }

    /// Whether the dictionary is a serialized brotli shared dictionary
    /// (`type=sbrotli`) rather than raw content.
    pub fn is_sbrotli(&self) -> bool {
        self.types.iter().any(|t| t.eq_ignore_ascii_case("sbrotli"))
    }
}

/// Parse one `Use-As-Dictionary` field value.
///
/// A value that is not a well-formed structured-field dictionary is an error:
/// silently ignoring it would register nothing (the same outcome), but the
/// typed error is what lets a caller log the malformed header instead of
/// wondering why no dictionary appeared.
pub fn parse_use_as_dictionary(value: &str) -> Result<UseAsDictionary, NetError> {
    let mut out = UseAsDictionary::default();
    for (key, item) in parse_sf_dictionary(value)? {
        match key.as_str() {
            "match" => {
                if let SfItem::Str(s) = item {
                    out.matches.push(s);
                }
            }
            "match-dest" => match item {
                SfItem::InnerList(items) => {
                    for i in items {
                        if let SfItem::Str(s) = i {
                            // The empty string is a REAL token, not noise: it
                            // names the empty fetch destination, which is what
                            // a plain `fetch()` sends. The WPT suite's
                            // `match-dest=("")` and `match-dest=("asdf" "")`
                            // cases both expect the dictionary to be offered
                            // to a `fetch()`, so it is kept verbatim.
                            out.match_dest.push(s);
                        }
                    }
                }
                SfItem::Str(s) => out.match_dest.push(s),
                _ => {}
            },
            "id" => {
                if let SfItem::Str(s) = item {
                    out.id = Some(s);
                }
            }
            "type" => match item {
                SfItem::Token(t) => out.types.push(t),
                SfItem::Str(s) => out.types.push(s),
                _ => {}
            },
            _ => {}
        }
    }
    Ok(out)
}

/// One structured-field item value.
#[derive(Debug, Clone, PartialEq, Eq)]
enum SfItem {
    Str(String),
    Token(String),
    Int(i64),
    Bool(bool),
    InnerList(Vec<SfItem>),
}

/// Parse an RFC 8941 dictionary (a bare list of `key=value` pairs).
///
/// Only the shapes `Use-As-Dictionary` actually uses are accepted: sf-string,
/// sf-token, sf-integer, sf-boolean and an inner list of those. Parameters
/// (`key=value;param=value`) are not part of a dictionary and are rejected.
fn parse_sf_dictionary(value: &str) -> Result<Vec<(String, SfItem)>, NetError> {
    let b = value.as_bytes();
    let mut i = 0usize;
    let mut out = Vec::new();
    loop {
        i = skip_ows(b, i);
        if i >= b.len() {
            break;
        }
        let key_start = i;
        while i < b.len() && is_token_char(b[i]) {
            i += 1;
        }
        if i == key_start {
            return Err(sf_err(value));
        }
        let key = value[key_start..i].to_ascii_lowercase();
        if i >= b.len() || b[i] != b'=' {
            return Err(sf_err(value));
        }
        i += 1;
        let item = parse_sf_item(value, &mut i)?;
        out.push((key, item));
        i = skip_ows(b, i);
        if i >= b.len() {
            break;
        }
        if b[i] != b',' {
            return Err(sf_err(value));
        }
        i += 1;
    }
    Ok(out)
}

/// Parse one item starting at byte index `i` in `whole`, advancing `i` past it.
fn parse_sf_item(whole: &str, i: &mut usize) -> Result<SfItem, NetError> {
    let b = whole.as_bytes();
    match b.get(*i) {
        Some(b'"') => {
            *i += 1;
            let s = parse_sf_string(whole, i)?;
            Ok(SfItem::Str(s))
        }
        Some(b'(') => {
            *i += 1;
            let mut items = Vec::new();
            loop {
                *i = skip_ows(b, *i);
                if *i >= b.len() {
                    return Err(sf_err(whole));
                }
                if b[*i] == b')' {
                    *i += 1;
                    return Ok(SfItem::InnerList(items));
                }
                items.push(parse_sf_item(whole, i)?);
                *i = skip_ows(b, *i);
                if *i < b.len() && b[*i] == b',' {
                    *i += 1;
                }
            }
        }
        Some(b'?') => {
            *i += 1;
            Ok(SfItem::Bool(true))
        }
        Some(&c) if c == b'-' || c.is_ascii_digit() => {
            let start = *i;
            if c == b'-' {
                *i += 1;
            }
            let digits_start = *i;
            while *i < b.len() && (b[*i].is_ascii_digit() || b[*i] == b'.') {
                *i += 1;
            }
            let text = &whole[start..*i];
            if *i == digits_start {
                return Err(sf_err(whole));
            }
            if text.contains('.') {
                Ok(SfItem::Token(text.to_string()))
            } else {
                match text.parse::<i64>() {
                    Ok(n) => Ok(SfItem::Int(n)),
                    Err(_) => Ok(SfItem::Token(text.to_string())),
                }
            }
        }
        _ => {
            let start = *i;
            while *i < b.len() && is_token_char(b[*i]) {
                *i += 1;
            }
            if *i == start {
                return Err(sf_err(whole));
            }
            Ok(SfItem::Token(whole[start..*i].to_string()))
        }
    }
}

/// Parse an sf-string body (the opening quote is already consumed).
///
/// Slices out of `whole` rather than pushing byte-by-byte, so a multi-byte
/// UTF-8 sequence inside the string survives intact.
fn parse_sf_string(whole: &str, i: &mut usize) -> Result<String, NetError> {
    let b = whole.as_bytes();
    let mut out = String::new();
    loop {
        let Some(&c) = b.get(*i) else {
            return Err(sf_err(whole));
        };
        *i += 1;
        match c {
            b'"' => return Ok(out),
            b'\\' => {
                let Some(&e) = b.get(*i) else {
                    return Err(sf_err(whole));
                };
                *i += 1;
                if e != b'"' && e != b'\\' {
                    return Err(sf_err(whole));
                }
                out.push(e as char);
            }
            0x00..=0x1f | 0x7f => return Err(sf_err(whole)),
            _ => {
                // Copy the whole UTF-8 sequence this byte starts, so a
                // non-ASCII `match` pattern is not mangled.
                let len = utf8_len(c);
                let end = (*i - 1 + len).min(b.len());
                out.push_str(&whole[*i - 1..end]);
                *i = end;
            }
        }
    }
}

/// Length of the UTF-8 sequence led by `first` (RFC 3629).
fn utf8_len(first: u8) -> usize {
    match first {
        0x00..=0x7f => 1,
        0xc0..=0xdf => 2,
        0xe0..=0xef => 3,
        _ => 4,
    }
}

fn skip_ows(b: &[u8], mut i: usize) -> usize {
    while i < b.len() && (b[i] == b' ' || b[i] == b'\t') {
        i += 1;
    }
    i
}

fn is_token_char(c: u8) -> bool {
    c.is_ascii_alphanumeric()
        || matches!(
            c,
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
}

fn sf_err(value: &str) -> NetError {
    NetError::MalformedHttp(format!("malformed Use-As-Dictionary value {value:?}"))
}

// ---------------------------------------------------------------------------
// URL pattern matching.
// ---------------------------------------------------------------------------

/// Whether `pattern` matches `url`.
///
/// The CDT draft's `match` is a URL pattern: a path pattern
/// (`/fetch/.../resources/*`) matches the request's path+query, and a pattern
/// that carries a scheme/authority matches the whole URL. `*` is a wildcard
/// that spans any sequence of characters (including `/`), which is what both
/// the WPT fixtures and Chrome's `url_matcher` do. A pattern with no `*` is an
/// exact match.
pub fn url_pattern_matches(pattern: &str, url: &url::Url) -> bool {
    let pattern = pattern.trim();
    if pattern.is_empty() {
        return false;
    }
    let candidates: [String; 2] = {
        let mut path = String::from(url.path());
        if let Some(q) = url.query() {
            path.push('?');
            path.push_str(q);
        }
        [path, url.as_str().to_string()]
    };
    candidates.iter().any(|c| glob_matches(pattern, c))
}

/// Glob match with `*` as the only metacharacter.
fn glob_matches(pattern: &str, text: &str) -> bool {
    if !pattern.contains('*') {
        return pattern == text;
    }
    let parts: Vec<&str> = pattern.split('*').collect();
    let mut at = 0usize;
    for (idx, part) in parts.iter().enumerate() {
        if part.is_empty() {
            continue;
        }
        if idx == 0 {
            if !text[at..].starts_with(part) {
                return false;
            }
            at += part.len();
        } else if idx == parts.len() - 1 {
            // The last segment must sit flush against the end.
            return match text.len().checked_sub(part.len()) {
                Some(start) if start >= at && &text[start..] == *part => true,
                _ => false,
            };
        } else {
            match text[at..].find(part) {
                Some(off) => at += off + part.len(),
                None => return false,
            }
        }
    }
    true
}

// ---------------------------------------------------------------------------
// The store.
// ---------------------------------------------------------------------------

/// One registered compression dictionary.
#[derive(Debug, Clone)]
pub struct Dictionary {
    /// SHA-256 of [`Dictionary::content`] — the store key.
    pub hash: [u8; 32],
    /// The raw dictionary bytes.
    pub content: Vec<u8>,
    /// The origin that served it. A dictionary is only offered back to the
    /// origin that registered it (the CDT draft scopes the store per origin,
    /// exactly like the HTTP cache).
    pub origin: String,
    /// The parsed `Use-As-Dictionary` this entry came from.
    pub directive: UseAsDictionary,
}

impl Dictionary {
    /// Whether this dictionary may be offered for a request to `url` with
    /// destination `dest`.
    pub fn serves(&self, url: &url::Url, dest: FetchDest) -> bool {
        self.origin == origin_of(url)
            && self.directive.serves_url(url)
            && self.directive.serves_dest(dest)
    }
}

/// The origin serialization a dictionary is scoped by.
fn origin_of(url: &url::Url) -> String {
    url.origin().ascii_serialization()
}

/// The compression-dictionary store.
///
/// Keyed by the SHA-256 of the dictionary content, with `order` preserving
/// registration order so the emitted `Available-Dictionary` header is
/// deterministic. Re-registering the same content replaces the entry in place
/// (a dictionary's bytes fully determine its hash, so the only thing that can
/// change is the directive that scopes it).
#[derive(Debug, Default)]
pub struct DictionaryStore {
    by_hash: HashMap<[u8; 32], Dictionary>,
    order: Vec<[u8; 32]>,
}

impl DictionaryStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// How many dictionaries are registered.
    pub fn len(&self) -> usize {
        self.order.len()
    }

    pub fn is_empty(&self) -> bool {
        self.order.is_empty()
    }

    /// Register the dictionary `resp` advertises, if any.
    ///
    /// `body` must already be content-decoded: the dictionary's content IS the
    /// response body, and a `Use-As-Dictionary` response may itself be
    /// `gzip`/`br`/`zstd`/`dcb`/`dcz` encoded (the CDT draft's
    /// "dictionary-compressed dictionary" case). Returns the hash the
    /// dictionary was stored under, or `None` when the response advertises no
    /// usable dictionary.
    ///
    /// A response with no `match` pattern registers nothing: the CDT draft
    /// makes `match` required, and a dictionary that matches nothing is the
    /// safe reading of a malformed one.
    pub fn register(&mut self, url: &url::Url, headers: &Headers, body: &[u8]) -> Option<[u8; 32]> {
        let values: Vec<&str> = headers.get_all(USE_AS_DICTIONARY);
        if values.is_empty() || body.is_empty() || body.len() > MAX_DICTIONARY_BYTES {
            return None;
        }
        let origin = origin_of(url);
        let hash = sha256(body);
        let mut directive = UseAsDictionary::default();
        let mut any = false;
        for value in values {
            match parse_use_as_dictionary(value) {
                Ok(parsed) => {
                    if parsed.matches.is_empty() {
                        continue;
                    }
                    directive.matches.extend(parsed.matches);
                    directive.match_dest.extend(parsed.match_dest);
                    directive.types.extend(parsed.types);
                    if directive.id.is_none() {
                        directive.id = parsed.id;
                    }
                    any = true;
                }
                Err(_) => continue,
            }
        }
        if !any {
            return None;
        }
        self.insert(Dictionary {
            hash,
            content: body.to_vec(),
            origin,
            directive,
        });
        Some(hash)
    }

    fn insert(&mut self, dict: Dictionary) {
        if self.by_hash.contains_key(&dict.hash) {
            self.by_hash.insert(dict.hash, dict);
            return;
        }
        while self.order.len() >= MAX_DICTIONARIES {
            if let Some(oldest) = self.order.first().copied() {
                self.order.remove(0);
                self.by_hash.remove(&oldest);
            } else {
                break;
            }
        }
        self.order.push(dict.hash);
        self.by_hash.insert(dict.hash, dict);
    }

    /// The dictionary stored under `hash`, if any.
    pub fn lookup(&self, hash: &[u8; 32]) -> Option<&[u8]> {
        self.by_hash.get(hash).map(|d| d.content.as_slice())
    }

    /// Every registered hash, in registration order.
    ///
    /// Lets a caller snapshot the store (the client does, to resolve a
    /// `dcb`/`dcz` payload without holding the store's lock across a decode).
    pub fn hashes(&self) -> Vec<[u8; 32]> {
        self.order.clone()
    }

    /// The dictionary that best serves a request to `url` with destination
    /// `dest`, or `None` when none does.
    ///
    /// "Best" is the CDT draft's ranking, and the WPT suite pins it exactly:
    ///
    /// 1. a dictionary that names `match-dest` beats one that does not (a
    ///    destination-scoped dictionary is the more specific claim);
    /// 2. among equals, the longest matching `match` pattern wins;
    /// 3. a full tie falls back to registration order, so the choice is
    ///    deterministic.
    pub fn best_match(&self, url: &url::Url, dest: FetchDest) -> Option<&Dictionary> {
        self.order
            .iter()
            .filter_map(|h| self.by_hash.get(h))
            .filter(|d| d.serves(url, dest))
            .max_by_key(|d| {
                (
                    !d.directive.match_dest.is_empty(),
                    d.directive.match_specificity(url),
                    // `max_by_key` returns the LAST maximum, so invert the
                    // registration order to make the FIRST registration win.
                    usize::MAX - self.order.iter().position(|h| *h == d.hash).unwrap_or(0),
                )
            })
    }

    /// The `Available-Dictionary` field value for a request to `url` with
    /// destination `dest`, or `None` when no registered dictionary serves it.
    ///
    /// Exactly one dictionary is offered — the best match (see
    /// [`DictionaryStore::best_match`]), as an RFC 8941 Byte Sequence holding
    /// the SHA-256 of its content. The WPT suite asserts the header EQUALS a
    /// single `:base64:` value even when three dictionaries match, so a
    /// comma-joined list would fail it.
    pub fn available_dictionary(&self, url: &url::Url, dest: FetchDest) -> Option<String> {
        self.best_match(url, dest)
            .map(|d| available_dictionary_value(&d.hash))
    }

    /// The `Dictionary-ID` field value for a request to `url` with destination
    /// `dest` — the `id` of the dictionary being offered, as a quoted
    /// sf-string, or `None` when the best match carries no `id`.
    ///
    /// Chrome sends this alongside `Available-Dictionary` so the origin can
    /// tell which of its dictionaries the client picked (the WPT suite waits
    /// on it to know a registration took effect).
    pub fn dictionary_id(&self, url: &url::Url, dest: FetchDest) -> Option<String> {
        self.best_match(url, dest)
            .and_then(|d| d.directive.id.clone())
            .map(|id| format!("\"{id}\""))
    }

    /// Drop every registered dictionary.
    ///
    /// Called for a `Clear-Site-Data: "cache"` / `"cookies"` response: the CDT
    /// draft ties dictionary lifetime to those two directives (a `"storage"`
    /// clear must NOT drop them, which is why this is the whole store rather
    /// than a per-origin filter).
    pub fn clear(&mut self) {
        self.by_hash.clear();
        self.order.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(s: &str) -> url::Url {
        url::Url::parse(s).expect("url")
    }

    fn headers(pairs: &[(&str, &str)]) -> Headers {
        let mut h = Headers::new();
        for (n, v) in pairs {
            h.append(*n, *v);
        }
        h
    }

    // -----------------------------------------------------------------------
    // Structured-field parsing.
    // -----------------------------------------------------------------------

    #[test]
    fn parse_use_as_dictionary_full_shape() {
        let d = parse_use_as_dictionary(
            "match=\"/fetch/compression-dictionary/resources/*\", match-dest=(\"fetch\", \"image\"), id=\"id1\", type=raw",
        )
        .expect("parse");
        assert_eq!(d.matches, vec!["/fetch/compression-dictionary/resources/*"]);
        assert_eq!(d.match_dest, vec!["fetch", "image"]);
        assert_eq!(d.id.as_deref(), Some("id1"));
        assert_eq!(d.types, vec!["raw"]);
        assert!(!d.is_sbrotli());
    }

    #[test]
    fn parse_use_as_dictionary_inner_lists_and_wildcards() {
        // The WPT fixtures reach the header as plain parens: the `\,` and
        // `\(` in `compression-dictionary-util.sub.js` are escapes for
        // wptserve's `pipe=header(...)` action, not part of the field value.
        let d = parse_use_as_dictionary("match=\"/a/*\", match-dest=(\"fetch\")").expect("parse");
        assert_eq!(d.match_dest, vec!["fetch"]);

        // An empty inner list is a wildcard.
        let d = parse_use_as_dictionary("match=\"/a/*\", match-dest=()").expect("parse");
        assert!(d.match_dest.is_empty());
        assert!(d.serves_dest(FetchDest::Script), "empty list = wildcard");

        // The empty string is a real token naming the empty destination, so
        // `match-dest=("")` serves a plain `fetch()` — the WPT suite's
        // "matching fetch destination" case. It is NOT a wildcard: it does
        // not serve a script.
        let d = parse_use_as_dictionary("match=\"/a/*\", match-dest=(\"\")").expect("parse");
        assert_eq!(d.match_dest, vec![""]);
        assert!(d.serves_dest(FetchDest::Empty));
        assert!(!d.serves_dest(FetchDest::Script));

        // ...and it still matches when an unknown token rides along, which is
        // the WPT suite's `match-dest=("asdf" "")` case.
        let d =
            parse_use_as_dictionary("match=\"/a/*\", match-dest=(\"asdf\" \"\")").expect("parse");
        assert_eq!(d.match_dest, vec!["asdf", ""]);
        assert!(d.serves_dest(FetchDest::Empty));
        assert!(!d.serves_dest(FetchDest::Script));

        // A non-empty unknown token alone is NOT a wildcard.
        let d = parse_use_as_dictionary("match=\"/a/*\", match-dest=(\"asdf\")").expect("parse");
        assert!(!d.serves_dest(FetchDest::Empty));
    }

    #[test]
    fn parse_use_as_dictionary_rejects_garbage() {
        assert!(parse_use_as_dictionary("match").is_err());
        assert!(parse_use_as_dictionary("match=\"a\" garbage").is_err());
        assert!(parse_use_as_dictionary("=1").is_err());
        // A bare string value is a valid token-less shape only when it has a key.
        assert!(parse_use_as_dictionary("").unwrap().matches.is_empty());
    }

    #[test]
    fn serves_dest_matches_the_fetch_destination_token() {
        let d = parse_use_as_dictionary("match=\"/a/*\", match-dest=(\"script\")").expect("parse");
        assert!(d.serves_dest(FetchDest::Script));
        assert!(!d.serves_dest(FetchDest::Empty));

        // The dictionary fetch's own destination is a real token.
        let d = parse_use_as_dictionary("match=\"/a/*\", match-dest=(\"compression-dictionary\")")
            .expect("parse");
        assert!(d.serves_dest(FetchDest::CompressionDictionary));
        assert!(!d.serves_dest(FetchDest::Empty));
    }

    // -----------------------------------------------------------------------
    // URL pattern matching.
    // -----------------------------------------------------------------------

    #[test]
    fn url_pattern_matches_paths_and_globs() {
        let u =
            url("https://example.com/fetch/compression-dictionary/resources/echo-headers.py?x=1");
        assert!(url_pattern_matches(
            "/fetch/compression-dictionary/resources/*",
            &u
        ));
        assert!(url_pattern_matches(
            "https://example.com/fetch/compression-dictionary/resources/*",
            &u
        ));
        assert!(!url_pattern_matches("/other/*", &u));
        assert!(!url_pattern_matches(
            "/fetch/compression-dictionary/resources",
            &u
        ));
        // A trailing `*` spans the query too.
        assert!(url_pattern_matches(
            "/fetch/compression-dictionary/resources/echo*",
            &u
        ));
        // ...and a mid-pattern `*` spans a path segment, which is the shape
        // the WPT suite's `match-dest` priority case uses.
        let plain =
            url("https://example.com/fetch/compression-dictionary/resources/echo-headers.py");
        assert!(url_pattern_matches("/fetch/*/echo-headers.py", &plain));
        assert!(url_pattern_matches(
            "/fetch/compression-dictionary/*/echo-headers.py",
            &plain
        ));
    }

    #[test]
    fn url_pattern_exact_match_includes_the_query() {
        // The WPT suite's exact patterns are always matched against
        // query-less URLs, and its query-carrying fetches always use a glob,
        // so an exact pattern is compared against path+query.
        let plain = url("https://example.com/fetch/cd/resources/echo-headers.py");
        assert!(url_pattern_matches(
            "/fetch/cd/resources/echo-headers.py",
            &plain
        ));

        let queried = url("https://example.com/fetch/cd/resources/echo-headers.py?callback=x");
        assert!(
            !url_pattern_matches("/fetch/cd/resources/echo-headers.py", &queried),
            "an exact pattern does not reach through a query string"
        );
        assert!(url_pattern_matches(
            "/fetch/cd/resources/echo-headers.py*",
            &queried
        ));
    }

    #[test]
    fn url_pattern_matches_exact_and_multi_star() {
        let u = url("https://a.test/x/y/z");
        assert!(url_pattern_matches("https://a.test/x/y/z", &u));
        assert!(url_pattern_matches("https://a.test/*/z", &u));
        assert!(url_pattern_matches("*/z", &u));
        assert!(!url_pattern_matches("*/w", &u));
        assert!(!url_pattern_matches("", &u));
    }

    // -----------------------------------------------------------------------
    // The store.
    // -----------------------------------------------------------------------

    #[test]
    fn register_and_offer_a_dictionary() {
        let mut store = DictionaryStore::new();
        let dict_url = url("https://example.com/fetch/cd/resources/register-dictionary.py");
        let resp_headers = headers(&[("Use-As-Dictionary", "match=\"/fetch/cd/resources/*\"")]);
        let hash = store
            .register(&dict_url, &resp_headers, b"This is a test dictionary.\n")
            .expect("registered");
        assert_eq!(hash, sha256(b"This is a test dictionary.\n"));
        assert_eq!(store.len(), 1);
        assert_eq!(
            store.lookup(&hash),
            Some(&b"This is a test dictionary.\n"[..])
        );

        // A matching request to the same origin gets the header.
        let target = url("https://example.com/fetch/cd/resources/echo-headers.py");
        assert_eq!(
            store
                .available_dictionary(&target, FetchDest::Empty)
                .as_deref(),
            Some(":U5abz16WDg7b8KS93msLPpOB4Vbef1uRzoORYkJw9BY=:")
        );
        // A non-matching path does not.
        let other = url("https://example.com/elsewhere/x");
        assert!(store
            .available_dictionary(&other, FetchDest::Empty)
            .is_none());
        // Nor does another origin.
        let cross = url("https://other.test/fetch/cd/resources/echo-headers.py");
        assert!(store
            .available_dictionary(&cross, FetchDest::Empty)
            .is_none());
    }

    #[test]
    fn register_requires_a_match_pattern() {
        let mut store = DictionaryStore::new();
        let u = url("https://example.com/d");
        assert!(store
            .register(&u, &headers(&[("Use-As-Dictionary", "id=\"x\"")]), b"abc")
            .is_none());
        assert!(store.is_empty());
    }

    #[test]
    fn register_ignores_malformed_and_empty_bodies() {
        let mut store = DictionaryStore::new();
        let u = url("https://example.com/d");
        assert!(store
            .register(&u, &headers(&[("Use-As-Dictionary", "garbage")]), b"abc")
            .is_none());
        assert!(store
            .register(
                &u,
                &headers(&[("Use-As-Dictionary", "match=\"/a/*\"")]),
                b""
            )
            .is_none());
        assert!(store.is_empty());
    }

    #[test]
    fn re_registration_replaces_in_place() {
        let mut store = DictionaryStore::new();
        let u = url("https://example.com/d");
        let h = headers(&[("Use-As-Dictionary", "match=\"/a/*\"")]);
        let hash = store.register(&u, &h, b"same bytes").expect("first");
        let h2 = headers(&[("Use-As-Dictionary", "match=\"/b/*\"")]);
        assert_eq!(store.register(&u, &h2, b"same bytes"), Some(hash));
        assert_eq!(store.len(), 1, "same content = same key, replaced in place");
        assert!(url_pattern_matches("/b/*", &url("https://example.com/b/x")));
        assert!(store
            .available_dictionary(&url("https://example.com/b/x"), FetchDest::Empty)
            .is_some());
        assert!(store
            .available_dictionary(&url("https://example.com/a/x"), FetchDest::Empty)
            .is_none());
    }

    #[test]
    fn best_match_prefers_a_longer_pattern() {
        // The WPT suite's "Best match algorithm prioritizes dictionaries with
        // longer match patterns" case, in miniature.
        let mut store = DictionaryStore::new();
        let u = url("https://example.com/d");
        let specific = b"specific".to_vec();
        let medium = b"medium".to_vec();
        let general = b"general".to_vec();
        store
            .register(
                &u,
                &headers(&[(
                    "Use-As-Dictionary",
                    "match=\"/fetch/cd/resources/echo-headers.py\"",
                )]),
                &specific,
            )
            .expect("specific");
        store
            .register(
                &u,
                &headers(&[("Use-As-Dictionary", "match=\"/fetch/cd/resources/*\"")]),
                &medium,
            )
            .expect("medium");
        store
            .register(
                &u,
                &headers(&[("Use-As-Dictionary", "match=\"/fetch/cd/*\"")]),
                &general,
            )
            .expect("general");

        let echo = url("https://example.com/fetch/cd/resources/echo-headers.py");
        assert_eq!(
            store
                .available_dictionary(&echo, FetchDest::Empty)
                .as_deref(),
            Some(available_dictionary_value(&sha256(&specific)).as_str()),
            "all three match; the longest pattern wins"
        );

        // A URL only the two shorter patterns reach: `medium` wins.
        let echo2 = url("https://example.com/fetch/cd/resources/echo-headers2.py");
        assert_eq!(
            store
                .available_dictionary(&echo2, FetchDest::Empty)
                .as_deref(),
            Some(available_dictionary_value(&sha256(&medium)).as_str())
        );
    }

    #[test]
    fn best_match_prefers_a_match_dest_over_a_longer_pattern() {
        // The WPT suite's "shorter-dest wins because it has match-dest" case.
        let mut store = DictionaryStore::new();
        let u = url("https://example.com/d");
        let longer = b"longer-nodest".to_vec();
        let shorter = b"shorter-dest".to_vec();
        store
            .register(
                &u,
                &headers(&[(
                    "Use-As-Dictionary",
                    "match=\"/fetch/cd/resources/echo-headers*.py\"",
                )]),
                &longer,
            )
            .expect("longer");
        store
            .register(
                &u,
                &headers(&[(
                    "Use-As-Dictionary",
                    "match=\"/fetch/cd/*\", match-dest=(\"\")",
                )]),
                &shorter,
            )
            .expect("shorter");

        let echo = url("https://example.com/fetch/cd/resources/echo-headers.py");
        assert_eq!(
            store
                .available_dictionary(&echo, FetchDest::Empty)
                .as_deref(),
            Some(available_dictionary_value(&sha256(&shorter)).as_str()),
            "the destination-scoped dictionary wins even though its pattern is shorter"
        );
    }

    #[test]
    fn dictionary_id_names_the_offered_dictionary() {
        let mut store = DictionaryStore::new();
        let u = url("https://example.com/d");
        store
            .register(
                &u,
                &headers(&[("Use-As-Dictionary", "match=\"/a/*\", id=\"test\"")]),
                b"content",
            )
            .expect("register");
        let target = url("https://example.com/a/x");
        assert_eq!(
            store.dictionary_id(&target, FetchDest::Empty).as_deref(),
            Some("\"test\""),
            "the id travels as a quoted sf-string"
        );
        // No id registered: no Dictionary-ID header.
        store
            .register(
                &u,
                &headers(&[("Use-As-Dictionary", "match=\"/b/*\"")]),
                b"other",
            )
            .expect("register");
        assert_eq!(
            store.dictionary_id(&url("https://example.com/b/x"), FetchDest::Empty),
            None
        );
    }

    #[test]
    fn clear_drops_everything() {
        let mut store = DictionaryStore::new();
        let u = url("https://example.com/d");
        store
            .register(
                &u,
                &headers(&[("Use-As-Dictionary", "match=\"/a/*\"")]),
                b"x",
            )
            .expect("1");
        store.clear();
        assert!(store.is_empty());
        assert!(store
            .available_dictionary(&url("https://example.com/a/x"), FetchDest::Empty)
            .is_none());
    }

    #[test]
    fn available_dictionary_value_roundtrips() {
        let hash = sha256(b"This is a test dictionary.\n");
        let v = available_dictionary_value(&hash);
        assert_eq!(v, ":U5abz16WDg7b8KS93msLPpOB4Vbef1uRzoORYkJw9BY=:");
        assert_eq!(parse_available_dictionary(&v), Some(hash));
        assert_eq!(parse_available_dictionary("nope"), None);
        assert_eq!(parse_available_dictionary(":not-base64!:"), None);
    }

    // -----------------------------------------------------------------------
    // dcb / dcz framing.
    // -----------------------------------------------------------------------

    #[test]
    fn dcb_payload_splits_magic_hash_and_bytes() {
        let dict = b"This is a test dictionary.\n";
        let mut body = DCB_MAGIC.to_vec();
        body.extend_from_slice(&sha256(dict));
        body.extend_from_slice(b"compressed-bytes");
        let (hash, rest) = dcb_payload(&body).expect("split");
        assert_eq!(hash, sha256(dict));
        assert_eq!(rest, b"compressed-bytes");
        // Too short, or wrong magic, is not a dcb payload.
        assert!(dcb_payload(&body[..20]).is_none());
        let mut bad = body.clone();
        bad[0] = 0x00;
        assert!(dcb_payload(&bad).is_none());
    }

    #[test]
    fn dcz_payload_splits_magic_hash_and_bytes() {
        let dict = b"This is a test dictionary.\n";
        let mut body = DCZ_MAGIC.to_vec();
        body.extend_from_slice(&sha256(dict));
        body.extend_from_slice(b"compressed-bytes");
        let (hash, rest) = dcz_payload(&body).expect("split");
        assert_eq!(hash, sha256(dict));
        assert_eq!(rest, b"compressed-bytes");
        assert!(dcz_payload(&body[..20]).is_none());
    }

    #[test]
    fn the_wpt_fixture_hashes_are_what_the_module_computes() {
        // Pinned against third_party/wpt/fetch/compression-dictionary/
        // resources/compressed-data.py's `kDefaultDictionaryHashBase64`.
        let dict = b"This is a test dictionary.\n";
        assert_eq!(
            available_dictionary_value(&sha256(dict)),
            ":U5abz16WDg7b8KS93msLPpOB4Vbef1uRzoORYkJw9BY=:"
        );
        // The fixture's pre-compressed dcb/dcz payloads name that same hash.
        let dcb = [
            0xff, b'D', b'C', b'B', 0x53, 0x96, 0x9b, 0xcf, 0x5e, 0x96, 0x0e, 0x0e, 0xdb, 0xf0,
            0xa4, 0xbd, 0xde, 0x6b, 0x0b, 0x3e, 0x93, 0x81, 0xe1, 0x56, 0xde, 0x7f, 0x5b, 0x91,
            0xce, 0x83, 0x91, 0x62, 0x42, 0x70, 0xf4, 0x16, 0xa1, 0xd0, 0x00, 0xc0, 0x2f, 0x01,
            0x10, 0xc4, 0x84, 0x0a, 0x05,
        ];
        let (hash, rest) = dcb_payload(&dcb).expect("dcb");
        assert_eq!(hash, sha256(dict));
        assert_eq!(rest.len(), 11);
    }
}
