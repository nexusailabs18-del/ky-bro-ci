//! KYVELIX-WKA17: the Font Loading API (css-fonts-4 §3) — engine-side half.
//!
//! readme.md §17.1 lists the Font Loading API as a P0 must-add. Before this
//! module the only implementation was the JS one in `crates/cdp`'s prelude:
//! `document.fonts` existed and `check()`/iteration were Chrome-shaped after
//! W770A, but **no `@font-face` rule ever became a `FontFace` object**, so a
//! page that awaited `document.fonts.ready` or called `document.fonts.load()`
//! never caused a font fetch and never observed a face (WKA15: "fonts are
//! never fetched by this engine"). `FontFace` also carried only
//! `family`/`status` — no `weight`/`style`/`stretch`/`unicodeRange`/
//! `featureSettings`/`display`, and no `loaded` promise.
//!
//! This module is the same split as [`crate::element`]: plain Rust values and
//! state machines that the CDP layer drives and serializes, with the numbers
//! and strings the spec fixes. Nothing here touches the network, the DOM or a
//! JS engine — the caller performs the fetch a plan asks for and reports the
//! outcome back with [`FontFaceSet::settle`].
//!
//! ## No-render / extraction policy (W434 binding)
//!
//! Extraction mode must not fetch visual subresources, and a font is a visual
//! subresource. [`FontPolicy::extraction`] therefore has
//! `implicit_load == false`: registering an `@font-face` rule
//! ([`FontFaceSet::register_stylesheet_faces`]), adding a face, and finishing
//! the document all produce **zero** fetches. Only an explicit page request
//! does:
//!
//! * `FontFace.load()` → [`FontFace::load`] returns a [`FontFetch`],
//! * `document.fonts.load(font, text)` → [`FontFaceSet::load`] returns a plan,
//! * `document.fonts.ready` awaited → [`FontFaceSet::request_ready`].
//!
//! Those three are bounded (face count per batch, per-source bytes, batch
//! bytes, set size) and only ever use the page's own `@font-face` sources.
//! [`FontPolicy::render`] (`full_compat`) keeps the eager arm available, but it
//! is **not** the default: [`FontFaceSet::new`] starts in extraction policy,
//! exactly like the engine's default lifecycle.
//!
//! ## Persona coherence (W770A)
//!
//! `check()` never consults an OS font list — that is Chrome's real behaviour
//! (an unknown family has nothing to load, so it answers `true`) and it is
//! what W770A measured on Chrome-for-Testing 131. [`FontFaceSet::check`]
//! implements exactly that, with the persona/system family list only deciding
//! which families are *trivially* available (so a family the persona claims is
//! never made "unavailable" by this module). Canvas `measureText` is untouched
//! by this crate; a page that never loads a font never changes a metric.

use std::collections::BTreeMap;
use std::fmt;

/// Maximum number of `FontFace` objects one set may hold. A page that adds
/// faces in a loop cannot grow the set without bound.
pub const MAX_FONT_FACES: usize = 256;
/// Maximum faces a single `load()` / `ready` batch may start.
pub const MAX_FONT_FACES_PER_BATCH: usize = 16;
/// Maximum bytes accepted for one font source (a woff2 over this is refused).
pub const MAX_FONT_SOURCE_BYTES: usize = 8 << 20;
/// Maximum bytes accepted for one batch of font sources.
pub const MAX_FONT_BATCH_BYTES: usize = 24 << 20;
/// Maximum accepted length of a `font-family` name.
pub const MAX_FONT_FAMILY_LEN: usize = 256;
/// Maximum accepted length of a `src: url(...)` value.
pub const MAX_FONT_URL_LEN: usize = 4096;
/// Maximum ranges parsed from one `unicode-range` descriptor.
pub const MAX_FONT_UNICODE_RANGES: usize = 64;
/// Maximum owner-scoped `FontFaceSet`s the registry holds.
pub const MAX_FONT_SETS: usize = 64;

/// `FontFace.status` — the spec's four values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FontFaceStatus {
    /// The face's source is not being loaded and has not been loaded.
    Unloaded,
    /// The face's source is being fetched.
    Loading,
    /// The face's source loaded (or the face is a `local()`/binary face).
    Loaded,
    /// The face's source failed to load.
    Error,
}

impl FontFaceStatus {
    /// The IDL string the `status` attribute reflects.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unloaded => "unloaded",
            Self::Loading => "loading",
            Self::Loaded => "loaded",
            Self::Error => "error",
        }
    }
}

impl fmt::Display for FontFaceStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The state of a `FontFace.loaded` promise, as far as the engine can tell.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LoadedState {
    /// The promise is still pending.
    Pending,
    /// The promise fulfilled (status `loaded`).
    Fulfilled,
    /// The promise rejected (status `error`).
    Rejected,
}

/// `font-display` descriptor — css-fonts-4 §4.7.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum FontDisplay {
    /// `auto` (the default; UA chooses).
    #[default]
    Auto,
    /// `block` — short block period, no swap.
    Block,
    /// `swap` — no block period, infinite swap.
    Swap,
    /// `fallback` — very short block period, short swap.
    Fallback,
    /// `optional` — very short block period, no swap.
    Optional,
}

impl FontDisplay {
    /// The CSS keyword.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Block => "block",
            Self::Swap => "swap",
            Self::Fallback => "fallback",
            Self::Optional => "optional",
        }
    }

    /// Parse a `font-display` keyword (case-insensitive); `None` if unknown.
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "block" => Some(Self::Block),
            "swap" => Some(Self::Swap),
            "fallback" => Some(Self::Fallback),
            "optional" => Some(Self::Optional),
            _ => None,
        }
    }
}

impl fmt::Display for FontDisplay {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One `unicode-range` entry: a single code point or an inclusive range.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct UnicodeRange {
    /// First covered code point.
    pub start: u32,
    /// Last covered code point (inclusive).
    pub end: u32,
}

/// The full Unicode code space — `unicode-range`'s initial value.
pub const FULL_UNICODE_RANGE: UnicodeRange = UnicodeRange {
    start: 0,
    end: 0x0010_FFFF,
};

impl UnicodeRange {
    /// A range covering exactly `cp`.
    pub fn single(cp: u32) -> Self {
        Self { start: cp, end: cp }
    }

    /// True when `ch` is inside the range.
    pub fn contains(self, ch: char) -> bool {
        let cp = ch as u32;
        cp >= self.start && cp <= self.end
    }

    /// True when `text` has at least one character in the range.
    pub fn covers_any(self, text: &str) -> bool {
        text.chars().any(|c| self.contains(c))
    }
}

impl fmt::Display for UnicodeRange {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.start == self.end {
            write!(f, "U+{:X}", self.start)
        } else {
            write!(f, "U+{:X}-{:X}", self.start, self.end)
        }
    }
}

/// One source in a `src` descriptor: `url(...)` or `local(...)`, with an
/// optional `format(...)` hint.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FontSrc {
    /// The `url(...)` value, already unquoted.
    pub url: Option<String>,
    /// The `local(...)` value, already unquoted.
    pub local: Option<String>,
    /// The `format(...)` hint, lowercased.
    pub format: Option<String>,
}

impl FontSrc {
    /// True when this source names a downloadable file we can request.
    pub fn is_downloadable(&self) -> bool {
        self.url.as_deref().map(str::is_empty) == Some(false)
    }

    /// True when the source is a `local()` face (never a network request).
    pub fn is_local(&self) -> bool {
        self.local.as_deref().map(str::is_empty) == Some(false)
    }
}

/// The formats a modern browser accepts from `format()`. A source with an
/// unsupported format is skipped, exactly like Chrome skips it.
pub fn font_format_supported(format: &str) -> bool {
    matches!(
        format.trim().to_ascii_lowercase().as_str(),
        "" | "woff2"
            | "woff"
            | "truetype"
            | "opentype"
            | "ttf"
            | "otf"
            | "collection"
            | "woff-variations"
            | "truetype-variations"
            | "opentype-variations"
    )
}

/// Split a comma-separated CSS value on TOP-LEVEL commas only (a quoted
/// string or a `(...)` group may contain a comma).
fn split_top_level_commas(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut depth = 0i32;
    for c in s.chars() {
        if let Some(q) = quote {
            cur.push(c);
            if c == q {
                quote = None;
            }
            continue;
        }
        match c {
            '"' | '\'' => {
                quote = Some(c);
                cur.push(c);
            }
            '(' => {
                depth += 1;
                cur.push(c);
            }
            ')' => {
                depth -= 1;
                cur.push(c);
            }
            ',' if depth <= 0 => out.push(std::mem::take(&mut cur)),
            _ => cur.push(c),
        }
    }
    out.push(cur);
    out
}

/// Strip surrounding quotes and whitespace from a CSS string token.
fn unquote(s: &str) -> String {
    let t = s.trim();
    let b = t.as_bytes();
    if b.len() >= 2
        && ((b[0] == b'"' && b[b.len() - 1] == b'"') || (b[0] == b'\'' && b[b.len() - 1] == b'\''))
    {
        return t[1..t.len() - 1].trim().to_string();
    }
    t.to_string()
}

/// The payload of the first `name(...)` function in `entry`, unquoted.
///
/// The scan is over the ORIGINAL string so a URL keeps its case; only the
/// function name is matched case-insensitively.
fn fn_arg(entry: &str, name: &str) -> Option<String> {
    let bytes = entry.as_bytes();
    let mut i = 0usize;
    while i + name.len() < bytes.len() {
        let boundary = i == 0 || matches!(bytes[i - 1], b' ' | b'\t' | b'\n' | b'\r' | b',' | b'(');
        if boundary && entry[i..].to_ascii_lowercase().starts_with(name) {
            if bytes[i + name.len()] == b'(' {
                let mut depth = 0i32;
                let mut quote: Option<char> = None;
                let mut out = String::new();
                for c in entry[i + name.len()..].chars() {
                    if let Some(q) = quote {
                        out.push(c);
                        if c == q {
                            quote = None;
                        }
                        continue;
                    }
                    match c {
                        '"' | '\'' => {
                            quote = Some(c);
                            out.push(c);
                        }
                        '(' => {
                            depth += 1;
                            if depth > 1 {
                                out.push(c);
                            }
                        }
                        ')' => {
                            depth -= 1;
                            if depth == 0 {
                                return Some(unquote(&out));
                            }
                            out.push(c);
                        }
                        _ => out.push(c),
                    }
                }
                return None;
            }
        }
        i += 1;
        while i < bytes.len() && !entry.is_char_boundary(i) {
            i += 1;
        }
    }
    None
}

/// Parse a `src` descriptor value into its sources.
///
/// Never fails: an unparsable entry is dropped, matching the CSS parser's
/// "invalid descriptor value is ignored" rule.
pub fn parse_src_list(value: &str) -> Vec<FontSrc> {
    let mut out = Vec::new();
    for entry in split_top_level_commas(value) {
        let entry = entry.trim();
        if entry.is_empty() {
            continue;
        }
        let url = fn_arg(entry, "url");
        let local = fn_arg(entry, "local");
        if url.is_none() && local.is_none() {
            continue;
        }
        let format = fn_arg(entry, "format").map(|f| f.to_ascii_lowercase());
        out.push(FontSrc { url, local, format });
    }
    out
}

/// Parse a `unicode-range` descriptor (`U+0-10FFFF, U+26, U+4??`).
///
/// An empty or entirely invalid value yields the full range (the descriptor's
/// initial value).
pub fn parse_unicode_range(value: &str) -> Vec<UnicodeRange> {
    let mut out = Vec::new();
    for raw in split_top_level_commas(value) {
        if out.len() >= MAX_FONT_UNICODE_RANGES {
            break;
        }
        let t = raw.trim();
        let Some(hex) = t
            .strip_prefix("U+")
            .or_else(|| t.strip_prefix("u+"))
            .or_else(|| t.strip_prefix("U-"))
        else {
            continue;
        };
        if hex.is_empty() {
            continue;
        }
        let (lo_s, hi_s) = match hex.split_once('-') {
            Some((a, b)) => (a.trim(), Some(b.trim())),
            None => (hex.trim(), None),
        };
        // Wildcards: `U+4??` means U+400-U+4FF.
        let wildcards = lo_s.chars().rev().take_while(|c| *c == '?').count();
        let digits: String = lo_s.chars().filter(|c| *c != '?').collect();
        let Ok(base) = u32::from_str_radix(&digits, 16) else {
            continue;
        };
        let (start, end) = if wildcards > 0 {
            let low = base << (4 * wildcards);
            let high = low | ((1u32 << (4 * wildcards)) - 1);
            (low, high)
        } else if let Some(hi_s) = hi_s {
            let Ok(high) = u32::from_str_radix(hi_s, 16) else {
                continue;
            };
            (base, high)
        } else {
            (base, base)
        };
        if start > end || start > 0x0010_FFFF {
            continue;
        }
        out.push(UnicodeRange {
            start,
            end: end.min(0x0010_FFFF),
        });
    }
    if out.is_empty() {
        out.push(FULL_UNICODE_RANGE);
    }
    out
}

/// Serialize a range list the way Chrome's `FontFace.unicodeRange` does:
/// `U+0-10FFFF` for the initial value, comma-separated otherwise.
pub fn format_unicode_range(ranges: &[UnicodeRange]) -> String {
    ranges
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

/// True when `tok` is a CSS `<length>` the font shorthand accepts as a size.
fn is_length_token(tok: &str) -> bool {
    const UNITS: &[&str] = &[
        "px", "pt", "pc", "em", "rem", "ex", "ch", "vw", "vh", "vmin", "vmax", "%", "cap", "ic",
        "lh", "rlh", "q", "cm", "mm", "in",
    ];
    if tok == "0" {
        return true;
    }
    let lower = tok.to_ascii_lowercase();
    for u in UNITS {
        if let Some(num) = lower.strip_suffix(u) {
            if !num.is_empty() && num.parse::<f64>().is_ok() {
                return true;
            }
        }
    }
    false
}

/// The families a font shorthand names, or `None` when `font` is not a valid
/// shorthand (css-fonts-4 §2.2: `<font-size>` is mandatory, so a value without
/// one is a SyntaxError for `check()`/`load()`).
///
/// Mirrors the fp/cdp prelude's `__kyFontShorthandFamilies`, which W770A
/// measured against Chrome: `check('Arial')`, `check('14px')` and `check('')`
/// throw; `check('14px Arial')` does not.
pub fn parse_font_shorthand(font: &str) -> Option<Vec<String>> {
    const SIZE_KEYWORDS: &[&str] = &[
        "xx-small",
        "x-small",
        "small",
        "medium",
        "large",
        "x-large",
        "xx-large",
        "xxx-large",
        "larger",
        "smaller",
    ];
    let s = font.trim();
    if s.is_empty() {
        return None;
    }
    let entries = split_top_level_commas(s);
    let first = entries.first()?.trim();
    if first.is_empty() {
        return None;
    }
    // Walk whitespace-separated tokens of the first entry, remembering the
    // byte offset just past the <font-size> token (a size may carry a
    // `/line-height` suffix inside the same token).
    let mut offset = 0usize;
    let mut family_start: Option<usize> = None;
    for tok in first.split_whitespace() {
        let head = tok.split('/').next().unwrap_or(tok);
        let is_size =
            SIZE_KEYWORDS.contains(&head.to_ascii_lowercase().as_str()) || is_length_token(head);
        let tok_start = first[offset..].find(tok).map_or(offset, |p| offset + p);
        let tok_end = tok_start + tok.len();
        if is_size {
            family_start = Some(tok_end);
            break;
        }
        offset = tok_end;
    }
    let family_start = family_start?;
    let rest = first[family_start..].trim();
    if rest.is_empty() {
        return None;
    }
    let mut families = vec![unquote(rest)];
    for e in entries.iter().skip(1) {
        let t = unquote(e);
        if t.is_empty() {
            return None;
        }
        families.push(t);
    }
    families.retain(|f| !f.is_empty());
    if families.is_empty() {
        None
    } else {
        Some(families)
    }
}

/// The descriptors a `FontFace` carries (both the JS constructor's
/// `FontFaceDescriptors` dictionary and the `@font-face` descriptor block).
///
/// Every value is kept as the CSSOMString the IDL attribute reflects, because
/// Chrome round-trips exactly what it was given (`face.weight` is `"normal"`
/// by default, `"700"` when constructed with `{weight: '700'}`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FontFaceDescriptor {
    /// `font-weight`.
    pub weight: String,
    /// `font-style`.
    pub style: String,
    /// `font-stretch`.
    pub stretch: String,
    /// `unicode-range`, raw descriptor text.
    pub unicode_range: String,
    /// `font-feature-settings`.
    pub feature_settings: String,
    /// `font-display`.
    pub display: FontDisplay,
}

impl Default for FontFaceDescriptor {
    fn default() -> Self {
        Self {
            weight: "normal".to_string(),
            style: "normal".to_string(),
            stretch: "normal".to_string(),
            unicode_range: FULL_UNICODE_RANGE.to_string(),
            feature_settings: "normal".to_string(),
            display: FontDisplay::Auto,
        }
    }
}

/// A constructed `FontFace` (css-fonts-4 §3.1).
///
/// Lifecycle: `unloaded` → [`load`](Self::load) → `loading` →
/// [`settle_loaded`](Self::settle_loaded) (`loaded`) or
/// [`settle_error`](Self::settle_error) (`error`). A binary or `local()`
/// source is `loaded` from construction, so it never issues a request.
#[derive(Debug, Clone)]
pub struct FontFace {
    id: u64,
    family: String,
    srcs: Vec<FontSrc>,
    binary_bytes: Option<usize>,
    descriptors: FontFaceDescriptor,
    unicode_ranges: Vec<UnicodeRange>,
    status: FontFaceStatus,
    error: Option<String>,
    loaded_bytes: usize,
    fetched_url: Option<String>,
    css_connected: bool,
}

impl FontFace {
    /// `new FontFace(family, source)` with the default descriptors.
    ///
    /// A `source` that parses as no `url()`/`local()` (an empty string, say)
    /// leaves the face `unloaded` with no downloadable source — `load()`
    /// resolves it immediately, which is what Chrome does for a face with an
    /// empty src list.
    pub fn new(family: impl Into<String>, source: &str) -> Self {
        Self::with_descriptors(family, source, FontFaceDescriptor::default())
    }

    /// `new FontFace(family, source, descriptors)`.
    pub fn with_descriptors(
        family: impl Into<String>,
        source: &str,
        descriptors: FontFaceDescriptor,
    ) -> Self {
        let ranges = parse_unicode_range(&descriptors.unicode_range);
        Self {
            id: 0,
            family: sanitize_family(family.into()),
            srcs: parse_src_list(source),
            binary_bytes: None,
            descriptors,
            unicode_ranges: ranges,
            status: FontFaceStatus::Unloaded,
            error: None,
            loaded_bytes: 0,
            fetched_url: None,
            css_connected: false,
        }
    }

    /// An `@font-face` rule's face: CSS-connected, so it lives in the set for
    /// the document's lifetime and `document.fonts.clear()` does not remove it.
    pub fn from_stylesheet(
        family: impl Into<String>,
        src: &str,
        descriptors: FontFaceDescriptor,
    ) -> Self {
        let mut f = Self::with_descriptors(family, src, descriptors);
        f.css_connected = true;
        f
    }

    /// `new FontFace(family, ArrayBuffer)` — binary data. Chrome reports such
    /// a face as `loaded` immediately (the bytes are in memory already).
    pub fn from_bytes(family: impl Into<String>, bytes: usize) -> Self {
        Self {
            id: 0,
            family: sanitize_family(family.into()),
            srcs: Vec::new(),
            binary_bytes: Some(bytes.min(MAX_FONT_SOURCE_BYTES)),
            descriptors: FontFaceDescriptor::default(),
            unicode_ranges: vec![FULL_UNICODE_RANGE],
            status: FontFaceStatus::Loaded,
            error: None,
            loaded_bytes: bytes,
            fetched_url: None,
            css_connected: false,
        }
    }

    /// The engine-assigned id (stable while the face is in a set).
    pub fn id(&self) -> u64 {
        self.id
    }

    /// `family`.
    pub fn family(&self) -> &str {
        &self.family
    }

    /// `weight`.
    pub fn weight(&self) -> &str {
        &self.descriptors.weight
    }

    /// `style`.
    pub fn style(&self) -> &str {
        &self.descriptors.style
    }

    /// `stretch`.
    pub fn stretch(&self) -> &str {
        &self.descriptors.stretch
    }

    /// `unicodeRange` — normalized to the parsed ranges' serialization.
    pub fn unicode_range(&self) -> String {
        format_unicode_range(&self.unicode_ranges)
    }

    /// The parsed `unicode-range` entries.
    pub fn unicode_ranges(&self) -> &[UnicodeRange] {
        &self.unicode_ranges
    }

    /// `featureSettings`.
    pub fn feature_settings(&self) -> &str {
        &self.descriptors.feature_settings
    }

    /// `display`.
    pub fn display(&self) -> FontDisplay {
        self.descriptors.display
    }

    /// `status`.
    pub fn status(&self) -> FontFaceStatus {
        self.status
    }

    /// The state of the `loaded` promise after the last settle.
    pub fn loaded_state(&self) -> LoadedState {
        match self.status {
            FontFaceStatus::Loaded => LoadedState::Fulfilled,
            FontFaceStatus::Error => LoadedState::Rejected,
            FontFaceStatus::Unloaded | FontFaceStatus::Loading => LoadedState::Pending,
        }
    }

    /// The failure message when `status` is `error`.
    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    /// Bytes of the source that was accepted (0 while unloaded).
    pub fn loaded_bytes(&self) -> usize {
        self.loaded_bytes
    }

    /// The URL `load()` asked for, once it has.
    pub fn fetched_url(&self) -> Option<&str> {
        self.fetched_url.as_deref()
    }

    /// True for a face registered from an `@font-face` rule.
    pub fn is_css_connected(&self) -> bool {
        self.css_connected
    }

    /// True when the face was constructed from binary data.
    pub fn is_binary(&self) -> bool {
        self.binary_bytes.is_some()
    }

    /// The sources, in `src` order.
    pub fn sources(&self) -> &[FontSrc] {
        &self.srcs
    }

    /// Setters for the writable IDL attributes. `unicodeRange` re-parses.
    pub fn set_family(&mut self, family: impl Into<String>) {
        self.family = sanitize_family(family.into());
    }

    /// `weight = ...`.
    pub fn set_weight(&mut self, weight: impl Into<String>) {
        self.descriptors.weight = weight.into();
    }

    /// `style = ...`.
    pub fn set_style(&mut self, style: impl Into<String>) {
        self.descriptors.style = style.into();
    }

    /// `stretch = ...`.
    pub fn set_stretch(&mut self, stretch: impl Into<String>) {
        self.descriptors.stretch = stretch.into();
    }

    /// `unicodeRange = ...`.
    pub fn set_unicode_range(&mut self, value: impl Into<String>) {
        let value = value.into();
        self.unicode_ranges = parse_unicode_range(&value);
        self.descriptors.unicode_range = format_unicode_range(&self.unicode_ranges);
    }

    /// `featureSettings = ...`.
    pub fn set_feature_settings(&mut self, value: impl Into<String>) {
        self.descriptors.feature_settings = value.into();
    }

    /// `display = ...`; an unknown keyword keeps the current value.
    pub fn set_display(&mut self, value: &str) {
        if let Some(d) = FontDisplay::parse(value) {
            self.descriptors.display = d;
        }
    }

    /// The URL this face would request, honouring `src` order and `format()`.
    pub fn download_url(&self) -> Option<&str> {
        for s in &self.srcs {
            let Some(url) = s.url.as_deref() else {
                continue;
            };
            if url.is_empty() || url.len() > MAX_FONT_URL_LEN {
                continue;
            }
            if let Some(fmt) = s.format.as_deref() {
                if !font_format_supported(fmt) {
                    continue;
                }
            }
            return Some(url);
        }
        None
    }

    /// True when the face's `unicode-range` covers at least one character of
    /// `text` (an empty `text` is "no restriction" — every face matches).
    pub fn covers_text(&self, text: &str) -> bool {
        if text.is_empty() {
            return true;
        }
        self.unicode_ranges.iter().any(|r| r.covers_any(text))
    }

    /// A JSON view of the face, keyed like the IDL attributes.
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "id": self.id,
            "family": self.family,
            "status": self.status.as_str(),
            "weight": self.descriptors.weight,
            "style": self.descriptors.style,
            "stretch": self.descriptors.stretch,
            "unicode_range": format_unicode_range(&self.unicode_ranges),
            "feature_settings": self.descriptors.feature_settings,
            "display": self.descriptors.display.as_str(),
            "css_connected": self.css_connected,
            "error": self.error,
            "loaded_bytes": self.loaded_bytes,
        })
    }

    /// True when `src` names a `local()` face before any `url()` source: the
    /// spec resolves that from the system, never the network.
    fn resolves_locally(&self) -> bool {
        self.srcs.iter().any(FontSrc::is_local)
    }

    /// `FontFace.load()` (css-fonts-4 §3.1) — start loading the face.
    ///
    /// Returns the request to perform, or `None` when no network is involved:
    /// the face is already `loaded`, is binary, is `local()` (resolved from the
    /// system, so marked `loaded` here), or has no downloadable source (an
    /// empty `src` list is a successful load of nothing, as in Chrome).
    pub fn load(&mut self) -> Result<Option<FontFetch>, FontLoadError> {
        if self.family.is_empty() {
            return Err(FontLoadError::InvalidFamily);
        }
        match self.status {
            FontFaceStatus::Loaded | FontFaceStatus::Loading => return Ok(None),
            FontFaceStatus::Unloaded | FontFaceStatus::Error => {}
        }
        if self.binary_bytes.is_some() {
            self.status = FontFaceStatus::Loaded;
            return Ok(None);
        }
        if self.resolves_locally() && self.download_url().is_none() {
            // `local()` only: the system either has it or not; the UA cannot
            // tell without a real font match, and the engine never fails a
            // page for it.
            self.status = FontFaceStatus::Loaded;
            return Ok(None);
        }
        let Some(url) = self.download_url().map(str::to_string) else {
            self.status = FontFaceStatus::Loaded;
            return Ok(None);
        };
        self.status = FontFaceStatus::Loading;
        self.error = None;
        self.fetched_url = Some(url.clone());
        Ok(Some(FontFetch {
            face_id: self.id,
            family: self.family.clone(),
            url,
            max_bytes: MAX_FONT_SOURCE_BYTES,
        }))
    }

    /// Report the successful completion of [`load`](Self::load).
    pub fn settle_loaded(&mut self, bytes: usize) {
        if self.status != FontFaceStatus::Loading {
            return;
        }
        self.status = FontFaceStatus::Loaded;
        self.loaded_bytes = bytes.min(MAX_FONT_SOURCE_BYTES);
        self.error = None;
    }

    /// Report a failed [`load`](Self::load).
    pub fn settle_error(&mut self, message: impl Into<String>) {
        if self.status != FontFaceStatus::Loading {
            return;
        }
        self.status = FontFaceStatus::Error;
        self.error = Some(message.into());
    }
}

/// One font request a plan asks the caller to perform.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FontFetch {
    /// The face the request belongs to (`FontFace::id`).
    pub face_id: u64,
    /// The face's family (for logging/attribution).
    pub family: String,
    /// The absolute-or-relative URL from the page's own `@font-face` source.
    pub url: String,
    /// The largest body that may be accepted for this source.
    pub max_bytes: usize,
}

impl FontFetch {
    /// A JSON object the CDP layer can hand to the JS side.
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "face_id": self.face_id,
            "family": self.family,
            "url": self.url,
            "max_bytes": self.max_bytes,
        })
    }
}

/// Why a `FontFace.load()` never produced a request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FontLoadError {
    /// The family name was empty or over [`MAX_FONT_FAMILY_LEN`].
    InvalidFamily,
    /// The face was deleted from its set between the plan and the settle.
    NotInSet,
}

impl fmt::Display for FontLoadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidFamily => f.write_str("invalid font family"),
            Self::NotInSet => f.write_str("font face is not in the set"),
        }
    }
}

impl std::error::Error for FontLoadError {}

/// Clamp and trim a `font-family` name. CSS family names are compared ASCII
/// case-insensitively, so the set stores the original and matches lowercased.
fn sanitize_family(family: String) -> String {
    let t = family.trim().trim_matches(|c| c == '"' || c == '\'').trim();
    if t.chars().count() > MAX_FONT_FAMILY_LEN {
        t.chars().take(MAX_FONT_FAMILY_LEN).collect()
    } else {
        t.to_string()
    }
}

/// The lifecycle the engine is running (see `cdp::scrape_wire`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum FontMode {
    /// `KYVELIX_EXTRACTION_MODE=1`: no paint, no visual subresources.
    #[default]
    Extraction,
    /// Full compatibility / normal browsing: layout and paint run.
    Render,
}

impl FontMode {
    /// The name used in logs/JSON.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Extraction => "extraction",
            Self::Render => "render",
        }
    }
}

impl fmt::Display for FontMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// When the set is allowed to fetch, and how much.
///
/// [`extraction`](Self::extraction) is the engine default: `implicit_load` is
/// false, so `@font-face` registration, `add()`, and document completion never
/// fetch — only an explicit `load()`/`ready` request does (W434: the clean and
/// visual extraction arms stay at 0 font requests). [`render`](Self::render)
/// may load CSS-connected faces eagerly, but this module never starts a fetch
/// on its own: the caller always performs the requests in a plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FontPolicy {
    /// The lifecycle this policy belongs to.
    pub mode: FontMode,
    /// Whether CSS-connected faces are loaded without an explicit request.
    pub implicit_load: bool,
    /// Maximum faces one batch may start.
    pub max_faces_per_batch: usize,
    /// Maximum bytes accepted for one source.
    pub max_source_bytes: usize,
    /// Maximum bytes accepted for one batch.
    pub max_batch_bytes: usize,
}

impl Default for FontPolicy {
    fn default() -> Self {
        Self::extraction()
    }
}

impl FontPolicy {
    /// Extraction-scraper policy: explicit requests only (W434 binding).
    pub fn extraction() -> Self {
        Self {
            mode: FontMode::Extraction,
            implicit_load: false,
            max_faces_per_batch: MAX_FONT_FACES_PER_BATCH,
            max_source_bytes: MAX_FONT_SOURCE_BYTES,
            max_batch_bytes: MAX_FONT_BATCH_BYTES,
        }
    }

    /// Full-compatibility policy: CSS-connected faces may load eagerly.
    pub fn render() -> Self {
        Self {
            mode: FontMode::Render,
            implicit_load: true,
            max_faces_per_batch: MAX_FONT_FACES_PER_BATCH,
            max_source_bytes: MAX_FONT_SOURCE_BYTES,
            max_batch_bytes: MAX_FONT_BATCH_BYTES,
        }
    }

    /// True when a face registered from CSS may start loading without a page
    /// request. Extraction mode always answers false.
    pub fn allows_implicit_load(&self) -> bool {
        self.implicit_load
    }
}

/// The SyntaxError `check()`/`load()` throw for a value that is not a font
/// shorthand.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckError {
    /// css-fonts-4: the value is not a valid font shorthand.
    SyntaxError,
}

impl fmt::Display for CheckError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("The provided value is not a valid font shorthand.")
    }
}

impl std::error::Error for CheckError {}

/// Events a `FontFaceSet` fires (css-fonts-4 §3.2). [`FontEvent::as_str`] is
/// the exact DOM event name the CDP layer dispatches.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FontEvent {
    /// `loading` — a batch started.
    Loading,
    /// `loadingdone` — the batch finished without error.
    LoadingDone,
    /// `loadingerror` — the batch finished with at least one failure.
    LoadingError,
}

impl FontEvent {
    /// The DOM event name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Loading => "loading",
            Self::LoadingDone => "loadingdone",
            Self::LoadingError => "loadingerror",
        }
    }
}

impl fmt::Display for FontEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The faces one `load()` / `ready` batch will load, plus what was skipped.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FontLoadPlan {
    /// The faces that entered `loading`, in set order.
    pub face_ids: Vec<u64>,
    /// The requests to perform, in the same order.
    pub fetches: Vec<FontFetch>,
    /// Faces of the requested family skipped because `unicode-range` does not
    /// cover the requested text.
    pub skipped_by_range: usize,
    /// Faces skipped by the batch face cap.
    pub skipped_by_cap: usize,
    /// Faces of the requested family that were already `loaded`.
    pub already_loaded: usize,
}

impl FontLoadPlan {
    /// True when nothing was started (the caller's promise resolves at once).
    pub fn is_empty(&self) -> bool {
        self.face_ids.is_empty()
    }

    /// A JSON object for the CDP bridge.
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "face_ids": self.face_ids,
            "fetches": self.fetches.iter().map(FontFetch::to_json).collect::<Vec<_>>(),
            "skipped_by_range": self.skipped_by_range,
            "skipped_by_cap": self.skipped_by_cap,
            "already_loaded": self.already_loaded,
        })
    }
}

/// The result a caller reports for one started face.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettleOutcome {
    /// The source loaded (the body size is passed to
    /// [`FontFaceSet::settle`]).
    Loaded,
    /// The source failed.
    Error,
}

/// `document.fonts` — the ordered set of `FontFace` objects (css-fonts-4
/// §3.2), with the no-render policy built in.
///
/// The set owns its faces (`id` assigned on `add`/registration). A caller
/// drives it:
///
/// ```text
/// register_stylesheet_faces(rules)       // no fetch in extraction mode
/// load("14px Foo", "Hello") -> plan      // explicit page request -> fetch
/// settle(face_id, Loaded, bytes)         // loadingdone when the batch drains
/// drain_events()                         // dispatch as DOM events
/// document_finished_loading()            // `ready` may settle
/// ```
#[derive(Debug, Clone)]
pub struct FontFaceSet {
    faces: Vec<FontFace>,
    next_id: u64,
    policy: FontPolicy,
    doc_loading: bool,
    loading: usize,
    batch_bytes: usize,
    batch_errored: bool,
    ready_generation: u64,
    ready_settled: bool,
    events: Vec<FontEvent>,
    pending: Vec<FontFetch>,
    system_families: Vec<String>,
    overflow: u64,
}

impl Default for FontFaceSet {
    fn default() -> Self {
        Self::new()
    }
}

impl FontFaceSet {
    /// A new set in the engine's default (extraction) policy, waiting for the
    /// document to finish loading.
    pub fn new() -> Self {
        Self::with_policy(FontPolicy::extraction())
    }

    /// A new set with an explicit policy.
    pub fn with_policy(policy: FontPolicy) -> Self {
        Self {
            faces: Vec::new(),
            next_id: 1,
            policy,
            doc_loading: true,
            loading: 0,
            batch_bytes: 0,
            batch_errored: false,
            ready_generation: 0,
            ready_settled: false,
            events: Vec::new(),
            pending: Vec::new(),
            system_families: Vec::new(),
            overflow: 0,
        }
    }

    /// The active policy.
    pub fn policy(&self) -> &FontPolicy {
        &self.policy
    }

    /// Swap the policy (e.g. on a lifecycle change).
    pub fn set_policy(&mut self, policy: FontPolicy) {
        self.policy = policy;
    }

    /// Publish the persona/system family list. `check()` uses it only to
    /// confirm a family is trivially available; it never denies one.
    pub fn set_system_families(&mut self, families: Vec<String>) {
        self.system_families = families;
    }

    /// The persona/system family list.
    pub fn system_families(&self) -> &[String] {
        &self.system_families
    }

    /// `size`.
    pub fn size(&self) -> usize {
        self.faces.len()
    }

    /// True when the set holds no faces.
    pub fn is_empty(&self) -> bool {
        self.faces.is_empty()
    }

    /// `status` — `"loading"` while the document or a face is still loading.
    pub fn status(&self) -> &'static str {
        if self.loading > 0 || self.doc_loading {
            "loading"
        } else {
            "loaded"
        }
    }

    /// Number of faces currently `loading`.
    pub fn loading_count(&self) -> usize {
        self.loading
    }

    /// The faces, in insertion order (the set's iteration order).
    pub fn iter(&self) -> std::slice::Iter<'_, FontFace> {
        self.faces.iter()
    }

    /// A face by id.
    pub fn get(&self, id: u64) -> Option<&FontFace> {
        self.faces.iter().find(|f| f.id == id)
    }

    /// A mutable face by id.
    pub fn get_mut(&mut self, id: u64) -> Option<&mut FontFace> {
        self.faces.iter_mut().find(|f| f.id == id)
    }

    /// Distinct families in the set, lowercased and sorted (stable output for
    /// logs/JSON).
    pub fn families(&self) -> Vec<String> {
        let mut m: BTreeMap<String, ()> = BTreeMap::new();
        for f in &self.faces {
            m.insert(f.family.to_ascii_lowercase(), ());
        }
        m.into_keys().collect()
    }

    /// Faces registered from `@font-face` rules (`css_connected`).
    pub fn css_face_count(&self) -> usize {
        self.faces.iter().filter(|f| f.css_connected).count()
    }

    /// How many faces were refused by [`MAX_FONT_FACES`].
    pub fn overflow_count(&self) -> u64 {
        self.overflow
    }

    /// Requests started by this set and not yet taken by the caller.
    pub fn take_pending_fetches(&mut self) -> Vec<FontFetch> {
        std::mem::take(&mut self.pending)
    }

    /// `add(face)`.
    ///
    /// Returns true when the face entered the set. A face already in the set
    /// (same id) is a no-op — Chrome's set is a set of object identities, and
    /// re-adding must not restart a load. In render policy an added face
    /// starts loading immediately (its request is queued for
    /// [`take_pending_fetches`](Self::take_pending_fetches)); in extraction
    /// policy it stays `unloaded` until the page asks.
    pub fn add(&mut self, mut face: FontFace) -> bool {
        if face.id != 0 && self.has(face.id) {
            return false;
        }
        if self.faces.len() >= MAX_FONT_FACES {
            self.overflow = self.overflow.saturating_add(1);
            return false;
        }
        face.id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1).max(1);
        self.faces.push(face);
        if self.policy.allows_implicit_load() {
            // The eager arm: extraction policy makes this a no-op (W434).
            let _ = self.implicit_plan();
        }
        true
    }

    /// Register the faces of a stylesheet's `@font-face` rules.
    ///
    /// This is the implicit path: under the extraction policy it can never
    /// produce a fetch (W434). Returns the number of faces added.
    pub fn register_stylesheet_faces<I>(&mut self, faces: I) -> usize
    where
        I: IntoIterator<Item = FontFace>,
    {
        let mut added = 0usize;
        for mut face in faces {
            if self.faces.len() >= MAX_FONT_FACES {
                self.overflow = self.overflow.saturating_add(1);
                continue;
            }
            face.css_connected = true;
            face.id = self.next_id;
            self.next_id = self.next_id.wrapping_add(1).max(1);
            self.faces.push(face);
            added += 1;
        }
        if self.policy.allows_implicit_load() {
            let _ = self.implicit_plan();
        }
        added
    }

    /// `delete(face)` — removes by id (the CDP layer passes `FontFace.id`).
    pub fn delete(&mut self, id: u64) -> bool {
        let before = self.faces.len();
        self.faces.retain(|f| f.id != id);
        before != self.faces.len()
    }

    /// `has(face)`.
    pub fn has(&self, id: u64) -> bool {
        self.faces.iter().any(|f| f.id == id)
    }

    /// `clear()` — removes every non-CSS-connected face (spec: clearing the
    /// set does not remove the document's own `@font-face` faces).
    pub fn clear(&mut self) {
        self.faces.retain(|f| f.css_connected);
    }

    /// `check(font, text)` — css-fonts-4 §3.2.
    ///
    /// Chrome semantics (measured W770A): a family is available unless the
    /// set holds a face for it that is not `loaded`. A family with no face in
    /// the set (a system font, a `<generic-family>`, or an unknown name) has
    /// nothing to load, so it answers `true`. A value that is not a font
    /// shorthand throws a SyntaxError.
    pub fn check(&self, font: &str, text: Option<&str>) -> Result<bool, CheckError> {
        let families = parse_font_shorthand(font).ok_or(CheckError::SyntaxError)?;
        for family in families {
            let low = family.to_ascii_lowercase();
            let mut faces: Vec<&FontFace> = self
                .faces
                .iter()
                .filter(|f| f.family.eq_ignore_ascii_case(&low))
                .collect();
            if faces.is_empty() {
                // No face in this set for the family: nothing to load. This is
                // the branch that keeps check() coherent with the persona list
                // (and with every browser for an unknown family).
                continue;
            }
            if let Some(t) = text {
                faces.retain(|f| f.covers_text(t));
                if faces.is_empty() {
                    // No face of the family covers these characters, so no
                    // font is needed for them.
                    continue;
                }
            }
            if !faces.iter().any(|f| f.status() == FontFaceStatus::Loaded) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// `load(font, text)` — start loading every face of the named families
    /// whose `unicode-range` covers `text`.
    ///
    /// This is an EXPLICIT page request, so it fetches even under the
    /// extraction policy, bounded by [`FontPolicy::max_faces_per_batch`] and
    /// the batch/source byte caps. Faces already loading/loaded are not
    /// restarted.
    pub fn load(&mut self, font: &str, text: &str) -> Result<FontLoadPlan, CheckError> {
        let families = parse_font_shorthand(font).ok_or(CheckError::SyntaxError)?;
        let lows: Vec<String> = families.iter().map(|f| f.to_ascii_lowercase()).collect();
        let mut plan = FontLoadPlan::default();
        let mut ids: Vec<u64> = Vec::new();
        for f in &self.faces {
            if !lows.iter().any(|l| f.family.eq_ignore_ascii_case(l)) {
                continue;
            }
            match f.status() {
                FontFaceStatus::Loaded => plan.already_loaded += 1,
                FontFaceStatus::Loading => {}
                FontFaceStatus::Unloaded | FontFaceStatus::Error => {
                    if !f.covers_text(text) {
                        plan.skipped_by_range += 1;
                        continue;
                    }
                    if ids.len() >= self.policy.max_faces_per_batch {
                        plan.skipped_by_cap += 1;
                        continue;
                    }
                    ids.push(f.id);
                }
            }
        }
        self.start_faces(&ids, &mut plan);
        self.pending.extend(plan.fetches.iter().cloned());
        Ok(plan)
    }

    /// The eager arm: start every un-loaded face the set holds, without a
    /// page request.
    ///
    /// Returns an empty plan (and starts nothing) unless the policy allows
    /// implicit loads, so `full_compat` can call it while extraction cannot be
    /// affected by it — this is the function that keeps the W434 extraction
    /// arms at zero font requests even for a page full of `@font-face` rules.
    pub fn implicit_plan(&mut self) -> FontLoadPlan {
        let mut plan = FontLoadPlan::default();
        if !self.policy.allows_implicit_load() {
            return plan;
        }
        let mut ids: Vec<u64> = Vec::new();
        for f in &self.faces {
            match f.status() {
                FontFaceStatus::Loaded | FontFaceStatus::Loading => {}
                FontFaceStatus::Unloaded | FontFaceStatus::Error => {
                    if ids.len() >= self.policy.max_faces_per_batch {
                        plan.skipped_by_cap += 1;
                        continue;
                    }
                    ids.push(f.id);
                }
            }
        }
        self.start_faces(&ids, &mut plan);
        self.pending.extend(plan.fetches.iter().cloned());
        plan
    }

    /// The `document.fonts.ready` explicit trigger.
    ///
    /// In a no-render engine nothing tells the UA which faces layout would
    /// need, so a page awaiting `ready` is the one signal that it wants the
    /// document's `@font-face` faces. Under the extraction policy this is the
    /// only implicit-source path that may fetch, and it is bounded exactly
    /// like [`load`](Self::load). With no faces (the common page) the plan is
    /// empty and `ready` settles as soon as the document finishes loading.
    pub fn request_ready(&mut self) -> FontLoadPlan {
        let mut plan = FontLoadPlan::default();
        let mut ids: Vec<u64> = Vec::new();
        for f in &self.faces {
            if !f.css_connected {
                continue;
            }
            match f.status() {
                FontFaceStatus::Loaded => plan.already_loaded += 1,
                FontFaceStatus::Loading => {}
                FontFaceStatus::Unloaded | FontFaceStatus::Error => {
                    if ids.len() >= self.policy.max_faces_per_batch {
                        plan.skipped_by_cap += 1;
                        continue;
                    }
                    ids.push(f.id);
                }
            }
        }
        self.start_faces(&ids, &mut plan);
        self.pending.extend(plan.fetches.iter().cloned());
        plan
    }

    /// Start the faces named by `ids`, recording what was started in `plan`.
    fn start_faces(&mut self, ids: &[u64], plan: &mut FontLoadPlan) {
        for &id in ids {
            let Some(idx) = self.faces.iter().position(|f| f.id == id) else {
                plan.skipped_by_cap += 1;
                continue;
            };
            let fetch = match self.faces[idx].load() {
                Ok(f) => f,
                Err(_) => {
                    plan.skipped_by_cap += 1;
                    continue;
                }
            };
            match fetch {
                Some(f) => {
                    plan.face_ids.push(id);
                    plan.fetches.push(f);
                    self.begin_batch();
                    self.loading += 1;
                }
                // Resolved without a request (binary/local/empty src).
                None => {}
            }
        }
    }

    /// Arm the `loading`/`ready` transition when the first face of a batch
    /// starts.
    fn begin_batch(&mut self) {
        if self.loading == 0 {
            self.ready_generation = self.ready_generation.wrapping_add(1);
            self.ready_settled = false;
            self.batch_bytes = 0;
            self.batch_errored = false;
            self.events.push(FontEvent::Loading);
        }
    }

    /// Report the result of one started fetch.
    ///
    /// `bytes` is the accepted body size for [`SettleOutcome::Loaded`]. A body
    /// that would push the batch over [`FontPolicy::max_batch_bytes`] fails
    /// that face instead of being accepted (the bound is enforced where the
    /// real size is known). Fires `loadingdone` / `loadingerror` once when the
    /// batch drains, and settles `ready` when the document is done.
    pub fn settle(&mut self, id: u64, outcome: SettleOutcome, bytes: usize) -> bool {
        let Some(idx) = self.faces.iter().position(|f| f.id == id) else {
            return false;
        };
        if self.faces[idx].status() != FontFaceStatus::Loading {
            return false;
        }
        match outcome {
            SettleOutcome::Loaded => {
                let bytes = bytes.min(self.policy.max_source_bytes);
                if self.batch_bytes.saturating_add(bytes) > self.policy.max_batch_bytes {
                    self.faces[idx].settle_error("font batch byte budget exceeded");
                    self.batch_errored = true;
                } else {
                    self.batch_bytes += bytes;
                    self.faces[idx].settle_loaded(bytes);
                }
            }
            SettleOutcome::Error => {
                self.faces[idx].settle_error("The font could not be loaded");
                self.batch_errored = true;
            }
        }
        self.loading = self.loading.saturating_sub(1);
        if self.loading == 0 {
            let ev = if self.batch_errored {
                FontEvent::LoadingError
            } else {
                FontEvent::LoadingDone
            };
            self.events.push(ev);
            self.batch_errored = false;
            self.batch_bytes = 0;
            self.maybe_settle_ready();
        }
        true
    }

    /// Settle `ready` when both conditions hold: the document finished
    /// loading and no face is still loading.
    fn maybe_settle_ready(&mut self) {
        if !self.doc_loading && self.loading == 0 {
            self.ready_settled = true;
        }
    }

    /// The document finished loading (`load` on the document), which is one of
    /// the two conditions `ready` waits for.
    pub fn document_finished_loading(&mut self) {
        self.doc_loading = false;
        self.maybe_settle_ready();
    }

    /// True once `ready` has settled for the current generation.
    pub fn ready_settled(&self) -> bool {
        self.ready_settled
    }

    /// How many times `ready` has been re-armed (one per loading batch). The
    /// CDP layer hands out a fresh promise per generation.
    pub fn ready_generation(&self) -> u64 {
        self.ready_generation
    }

    /// Drain the queued `loading` / `loadingdone` / `loadingerror` events.
    pub fn drain_events(&mut self) -> Vec<FontEvent> {
        std::mem::take(&mut self.events)
    }

    /// True when `family` is one the active persona claims (CSS family names
    /// compare ASCII case-insensitively).
    pub fn has_system_family(&self, family: &str) -> bool {
        self.system_families
            .iter()
            .any(|s| s.eq_ignore_ascii_case(family))
    }

    /// A JSON snapshot of the whole set, for logs and the CDP bridge.
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "mode": self.policy.mode.as_str(),
            "implicit_load": self.policy.allows_implicit_load(),
            "size": self.size(),
            "status": self.status(),
            "loading": self.loading,
            "ready_settled": self.ready_settled,
            "ready_generation": self.ready_generation,
            "faces": self.faces.iter().map(FontFace::to_json).collect::<Vec<_>>(),
        })
    }
}

/// True for the css-fonts-4 `<generic-family>` keywords and the system-family
/// names of the `font` shorthand (`font: caption`).
pub fn is_generic_family(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "serif"
            | "sans-serif"
            | "monospace"
            | "cursive"
            | "fantasy"
            | "system-ui"
            | "math"
            | "ui-serif"
            | "ui-sans-serif"
            | "ui-monospace"
            | "ui-rounded"
            | "emoji"
            | "fangsong"
            | "caption"
            | "icon"
            | "menu"
            | "message-box"
            | "small-caption"
            | "status-bar"
    )
}

/// Owner-scoped registry of per-document [`FontFaceSet`]s.
///
/// Mirrors [`crate::MediaStateRegistry`]: a set is tagged with an owner (a
/// tab/context generation), [`free_owner`](Self::free_owner) drops every set of
/// a closing target so a frame/document teardown releases faces immediately,
/// creation is bounded by [`MAX_FONT_SETS`], and the oldest set is evicted at
/// the cap.
#[derive(Debug)]
pub struct FontSetRegistry {
    sets: std::collections::HashMap<u64, FontFaceSet>,
    owners: std::collections::HashMap<u64, u64>,
    order: std::collections::VecDeque<u64>,
    next_id: u64,
    cap: usize,
}

impl Default for FontSetRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl FontSetRegistry {
    /// A registry with the default cap.
    pub fn new() -> Self {
        Self::with_cap(MAX_FONT_SETS)
    }

    /// A registry with an explicit cap (at least 1).
    pub fn with_cap(cap: usize) -> Self {
        Self {
            sets: std::collections::HashMap::new(),
            owners: std::collections::HashMap::new(),
            order: std::collections::VecDeque::new(),
            next_id: 1,
            cap: cap.max(1),
        }
    }

    /// The set cap.
    pub fn cap(&self) -> usize {
        self.cap
    }

    /// Create a set for `owner` (0 = shared/unknown) and return its id.
    pub fn create(&mut self, owner: u64) -> u64 {
        while self.sets.len() >= self.cap {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            self.sets.remove(&oldest);
            self.owners.remove(&oldest);
        }
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1).max(1);
        self.sets.insert(id, FontFaceSet::new());
        self.owners.insert(id, owner);
        self.order.push_back(id);
        id
    }

    /// A set by id.
    pub fn get(&self, id: u64) -> Option<&FontFaceSet> {
        self.sets.get(&id)
    }

    /// A mutable set by id.
    pub fn get_mut(&mut self, id: u64) -> Option<&mut FontFaceSet> {
        self.sets.get_mut(&id)
    }

    /// Drop one set.
    pub fn free(&mut self, id: u64) -> bool {
        self.owners.remove(&id);
        self.order.retain(|v| *v != id);
        self.sets.remove(&id).is_some()
    }

    /// Drop every set owned by `owner` (target/frame close).
    pub fn free_owner(&mut self, owner: u64) -> usize {
        let ids: Vec<u64> = self
            .owners
            .iter()
            .filter_map(|(id, o)| (*o == owner).then_some(*id))
            .collect();
        for id in &ids {
            self.free(*id);
        }
        ids.len()
    }

    /// Drop every set; returns how many were dropped.
    pub fn clear(&mut self) -> usize {
        let n = self.sets.len();
        self.sets.clear();
        self.owners.clear();
        self.order.clear();
        n
    }

    /// Number of live sets.
    pub fn len(&self) -> usize {
        self.sets.len()
    }

    /// True when the registry holds no sets.
    pub fn is_empty(&self) -> bool {
        self.sets.is_empty()
    }

    /// Number of live sets owned by `owner`.
    pub fn owner_len(&self, owner: u64) -> usize {
        self.owners.values().filter(|o| **o == owner).count()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn css_face(family: &str, url: &str) -> FontFace {
        FontFace::from_stylesheet(
            family,
            &format!("url({url}) format('woff2')"),
            FontFaceDescriptor::default(),
        )
    }

    fn css_face_weight(family: &str, url: &str, weight: &str) -> FontFace {
        let d = FontFaceDescriptor {
            weight: weight.to_string(),
            ..FontFaceDescriptor::default()
        };
        FontFace::from_stylesheet(family, &format!("url({url}) format('woff2')"), d)
    }

    #[test]
    fn wka17_font_face_status_transitions() {
        let mut f = FontFace::new("Foo", "url(/foo.woff2)");
        assert_eq!(f.status(), FontFaceStatus::Unloaded);
        assert_eq!(f.loaded_state(), LoadedState::Pending);
        let req = f.load().unwrap().expect("a url source produces a request");
        assert_eq!(req.url, "/foo.woff2");
        assert_eq!(req.family, "Foo");
        assert_eq!(req.max_bytes, MAX_FONT_SOURCE_BYTES);
        assert_eq!(f.status(), FontFaceStatus::Loading);
        assert_eq!(f.loaded_state(), LoadedState::Pending);
        // Second load while in flight does not restart the request.
        assert!(f.load().unwrap().is_none());
        f.settle_loaded(1024);
        assert_eq!(f.status(), FontFaceStatus::Loaded);
        assert_eq!(f.loaded_state(), LoadedState::Fulfilled);
        assert_eq!(f.loaded_bytes(), 1024);
        assert!(f.error().is_none());
        // A loaded face never requests again.
        assert!(f.load().unwrap().is_none());
    }

    #[test]
    fn wka17_font_face_error_then_retry() {
        let mut f = FontFace::new("Foo", "url(/foo.woff2)");
        assert!(f.load().unwrap().is_some());
        f.settle_error("404");
        assert_eq!(f.status(), FontFaceStatus::Error);
        assert_eq!(f.loaded_state(), LoadedState::Rejected);
        assert_eq!(f.error(), Some("404"));
        // css-fonts-4: an explicit load() after an error retries.
        let retry = f.load().unwrap().expect("retry produces a request");
        assert_eq!(retry.url, "/foo.woff2");
        assert_eq!(f.status(), FontFaceStatus::Loading);
        assert!(f.error().is_none());
    }

    #[test]
    fn wka17_font_face_binary_and_local_sources() {
        let mut bin = FontFace::from_bytes("Bin", 4096);
        assert_eq!(bin.status(), FontFaceStatus::Loaded);
        assert_eq!(bin.loaded_bytes(), 4096);
        assert!(bin.load().unwrap().is_none());

        let mut local = FontFace::new("Loc", "local('Loc System Face')");
        assert_eq!(local.status(), FontFaceStatus::Unloaded);
        assert!(local.load().unwrap().is_none());
        assert_eq!(local.status(), FontFaceStatus::Loaded);

        // An empty src list is a successful load of nothing (Chrome).
        let mut empty = FontFace::new("Empty", "");
        assert!(empty.load().unwrap().is_none());
        assert_eq!(empty.status(), FontFaceStatus::Loaded);

        // An empty family is the one hard failure.
        let mut bad = FontFace::new("   ", "url(/x.woff2)");
        assert_eq!(bad.load().unwrap_err(), FontLoadError::InvalidFamily);
        assert_eq!(bad.status(), FontFaceStatus::Unloaded);
    }

    #[test]
    fn wka17_font_face_descriptors_serialize_like_chrome() {
        let f = FontFace::new("X", "url(/x.woff2)");
        assert_eq!(f.weight(), "normal");
        assert_eq!(f.style(), "normal");
        assert_eq!(f.stretch(), "normal");
        assert_eq!(f.unicode_range(), "U+0-10FFFF");
        assert_eq!(f.feature_settings(), "normal");
        assert_eq!(f.display(), FontDisplay::Auto);
        assert_eq!(f.display().as_str(), "auto");
        assert_eq!(f.status().as_str(), "unloaded");

        let d = FontFaceDescriptor {
            weight: "700".to_string(),
            style: "italic".to_string(),
            stretch: "condensed".to_string(),
            unicode_range: "U+0-FF, U+131".to_string(),
            feature_settings: "\"liga\" 0".to_string(),
            display: FontDisplay::Swap,
        };
        let g = FontFace::with_descriptors("X", "url(/x.woff2)", d);
        assert_eq!(g.weight(), "700");
        assert_eq!(g.style(), "italic");
        assert_eq!(g.stretch(), "condensed");
        assert_eq!(g.unicode_range(), "U+0-FF, U+131");
        assert_eq!(g.feature_settings(), "\"liga\" 0");
        assert_eq!(g.display().as_str(), "swap");
        assert_eq!(g.unicode_ranges().len(), 2);

        let mut h = FontFace::new("H", "url(/h.woff2)");
        h.set_weight("300");
        h.set_style("oblique");
        h.set_stretch("125%");
        h.set_unicode_range("U+41-5A");
        h.set_feature_settings("normal");
        h.set_display("optional");
        assert_eq!(h.weight(), "300");
        assert_eq!(h.style(), "oblique");
        assert_eq!(h.stretch(), "125%");
        assert_eq!(h.unicode_range(), "U+41-5A");
        assert_eq!(h.display(), FontDisplay::Optional);
        // An unknown display keyword keeps the current value.
        h.set_display("nonsense");
        assert_eq!(h.display(), FontDisplay::Optional);
    }

    #[test]
    fn wka17_unicode_range_parsing() {
        assert_eq!(parse_unicode_range("U+0-10FFFF"), vec![FULL_UNICODE_RANGE]);
        assert_eq!(
            parse_unicode_range("u+26"),
            vec![UnicodeRange::single(0x26)]
        );
        let r = parse_unicode_range("U+26, U+4??, U+100-1FF");
        assert_eq!(r.len(), 3);
        assert_eq!(r[0], UnicodeRange::single(0x26));
        assert_eq!(
            r[1],
            UnicodeRange {
                start: 0x400,
                end: 0x4FF
            }
        );
        assert_eq!(
            r[2],
            UnicodeRange {
                start: 0x100,
                end: 0x1FF
            }
        );
        // Garbage / empty falls back to the initial value.
        assert_eq!(parse_unicode_range("garbage"), vec![FULL_UNICODE_RANGE]);
        assert_eq!(parse_unicode_range(""), vec![FULL_UNICODE_RANGE]);
        // Out-of-order ranges are dropped.
        assert_eq!(parse_unicode_range("U+200-100"), vec![FULL_UNICODE_RANGE]);
        assert_eq!(UnicodeRange::single(0x41).to_string(), "U+41");
        assert_eq!(format_unicode_range(&[UnicodeRange::single(0x41)]), "U+41");
        assert!(UnicodeRange::single(0x41).contains('A'));
        assert!(!UnicodeRange::single(0x41).contains('B'));
    }

    #[test]
    fn wka17_src_list_parsing() {
        let s = parse_src_list(
            "local('My Font'), url(\"/a.woff2\") format(\"woff2\"), url(/b.ttf) format('truetype')",
        );
        assert_eq!(s.len(), 3);
        assert_eq!(s[0].local.as_deref(), Some("My Font"));
        assert_eq!(s[0].url, None);
        assert_eq!(s[1].url.as_deref(), Some("/a.woff2"));
        assert_eq!(s[1].format.as_deref(), Some("woff2"));
        assert_eq!(s[2].url.as_deref(), Some("/b.ttf"));
        assert_eq!(s[2].format.as_deref(), Some("truetype"));
        // An entry with neither url() nor local() is dropped.
        assert_eq!(parse_src_list("garbage, url(/c.woff2)").len(), 1);

        // The first supported source wins; an unsupported format is skipped.
        let f = FontFace::new(
            "X",
            "url(/a.eot) format('embedded-opentype'), url(/a.woff2) format('woff2')",
        );
        assert_eq!(f.download_url(), Some("/a.woff2"));
        let g = FontFace::new("Y", "url(relative/x.woff2)");
        assert_eq!(g.download_url(), Some("relative/x.woff2"));
        assert!(font_format_supported("woff2"));
        assert!(font_format_supported("truetype"));
        assert!(!font_format_supported("embedded-opentype"));
    }

    #[test]
    fn wka17_font_shorthand_parsing() {
        assert_eq!(
            parse_font_shorthand("14px Arial"),
            Some(vec!["Arial".to_string()])
        );
        assert_eq!(
            parse_font_shorthand("bold italic 12px/1.5 'My Font', serif").unwrap(),
            vec!["My Font".to_string(), "serif".to_string()]
        );
        assert_eq!(
            parse_font_shorthand("16px system-ui").unwrap(),
            vec!["system-ui".to_string()]
        );
        assert_eq!(
            parse_font_shorthand("1.5rem \"Helvetica Neue\", Arial, sans-serif")
                .unwrap()
                .len(),
            3
        );
        // Chrome throws for these (W770A).
        assert!(parse_font_shorthand("Arial").is_none());
        assert!(parse_font_shorthand("14px").is_none());
        assert!(parse_font_shorthand("").is_none());
        assert!(parse_font_shorthand("   ").is_none());
        assert!(parse_font_shorthand("normal").is_none());
    }

    #[test]
    fn wka17_check_matches_chrome_and_the_persona() {
        let mut set = FontFaceSet::new();
        // Nothing in the set: every family is available, known or not.
        assert!(set.check("14px Arial", None).unwrap());
        assert!(set.check("14px NoSuchFontXYZQ", None).unwrap());
        assert!(set.check("14px sans-serif", None).unwrap());
        assert!(set.check("14px serif, Arial", None).unwrap());
        assert_eq!(
            set.check("Arial", None).unwrap_err(),
            CheckError::SyntaxError
        );
        assert_eq!(set.check("", None).unwrap_err(), CheckError::SyntaxError);

        // The persona list never makes a family unavailable.
        set.set_system_families(vec!["Arial".to_string(), "Segoe UI".to_string()]);
        assert!(set.check("14px Arial", None).unwrap());
        assert!(set.has_system_family("segoe ui"));
        assert!(!set.has_system_family("NoSuchFontXYZQ"));
        assert!(is_generic_family("system-ui"));

        // A face in the set decides the answer.
        set.register_stylesheet_faces(vec![css_face("Foo", "/foo.woff2")]);
        assert!(!set.check("14px Foo", None).unwrap());
        let id = set.iter().next().unwrap().id();
        let p = set.load("14px Foo", "").unwrap();
        set.settle(p.face_ids[0], SettleOutcome::Loaded, 100);
        assert!(set.check("14px Foo", None).unwrap());
        assert!(set.has(id));
        // Text outside every unicode-range needs no font for those characters.
        let mut s2 = FontFaceSet::new();
        s2.register_stylesheet_faces(vec![FontFace::from_stylesheet(
            "Latin",
            "url(/latin.woff2)",
            FontFaceDescriptor {
                unicode_range: "U+0-FF".to_string(),
                ..FontFaceDescriptor::default()
            },
        )]);
        assert!(!s2.check("14px Latin", Some("abc")).unwrap());
        assert!(s2.check("14px Latin", Some("中文")).unwrap());
        assert!(!s2.check("14px Latin", None).unwrap());
    }

    #[test]
    fn wka17_duplicate_family_keeps_every_face() {
        let mut set = FontFaceSet::new();
        set.register_stylesheet_faces(vec![
            css_face_weight("Dup", "/a.woff2", "400"),
            css_face_weight("Dup", "/b.woff2", "700"),
        ]);
        assert_eq!(set.size(), 2);
        assert_eq!(set.families(), vec!["dup".to_string()]);
        let plan = set.load("14px Dup", "Hello").unwrap();
        assert_eq!(plan.face_ids.len(), 2);
        assert_eq!(plan.fetches.len(), 2);
        assert_ne!(plan.face_ids[0], plan.face_ids[1]);
        assert_eq!(plan.fetches[0].url, "/a.woff2");
        assert_eq!(plan.fetches[1].url, "/b.woff2");

        // Re-adding the same face (same id) is a no-op.
        let same = set.get(plan.face_ids[0]).unwrap().clone();
        assert!(!set.add(same));
        // A distinct object with the same descriptors is a distinct face.
        let mut fresh = set.get(plan.face_ids[0]).unwrap().clone();
        fresh.id = 0;
        assert!(set.add(fresh));
        assert_eq!(set.size(), 3);
    }

    #[test]
    fn wka17_unicode_range_filters_the_plan() {
        let mut set = FontFaceSet::new();
        set.register_stylesheet_faces(vec![FontFace::from_stylesheet(
            "Latin",
            "url(/latin.woff2)",
            FontFaceDescriptor {
                unicode_range: "U+0-FF".to_string(),
                ..FontFaceDescriptor::default()
            },
        )]);
        let p = set.load("14px Latin", "abc").unwrap();
        assert_eq!(p.fetches.len(), 1);
        assert_eq!(p.skipped_by_range, 0);
        set.settle(p.face_ids[0], SettleOutcome::Loaded, 10);

        // A fresh set shows the range skip, not an already-loaded face.
        let mut s2 = FontFaceSet::new();
        s2.register_stylesheet_faces(vec![FontFace::from_stylesheet(
            "Latin",
            "url(/latin.woff2)",
            FontFaceDescriptor {
                unicode_range: "U+0-FF".to_string(),
                ..FontFaceDescriptor::default()
            },
        )]);
        let p2 = s2.load("14px Latin", "中文").unwrap();
        assert!(p2.is_empty());
        assert_eq!(p2.skipped_by_range, 1);
        assert_eq!(s2.loading_count(), 0);
        // An empty text is "no restriction", so the face matches.
        let p3 = s2.load("14px Latin", "").unwrap();
        assert_eq!(p3.fetches.len(), 1);
    }

    #[test]
    fn wka17_extraction_policy_never_fetches_implicitly() {
        let mut set = FontFaceSet::new();
        assert_eq!(set.policy().mode, FontMode::Extraction);
        assert!(!set.policy().allows_implicit_load());
        assert_eq!(
            set.register_stylesheet_faces(vec![
                css_face("Foo", "/foo.woff2"),
                css_face("Bar", "/bar.woff2"),
            ]),
            2
        );
        assert!(set.take_pending_fetches().is_empty());
        assert_eq!(set.loading_count(), 0);
        assert_eq!(set.css_face_count(), 2);

        // add() is not an explicit request either.
        assert!(set.add(FontFace::new("Baz", "url(/baz.woff2)")));
        assert!(set.take_pending_fetches().is_empty());
        assert_eq!(set.loading_count(), 0);

        // Finishing the document must not fetch.
        set.document_finished_loading();
        assert!(set.ready_settled());
        assert!(set.take_pending_fetches().is_empty());
        assert!(set.drain_events().is_empty());
        assert_eq!(set.status(), "loaded");
        assert_eq!(set.take_pending_fetches().len(), 0);
    }

    #[test]
    fn wka17_explicit_load_fetches_under_extraction() {
        let mut set = FontFaceSet::new();
        set.register_stylesheet_faces(vec![css_face("Foo", "/foo.woff2")]);
        let plan = set.load("14px Foo", "Hi").unwrap();
        assert_eq!(plan.fetches.len(), 1);
        assert_eq!(plan.fetches[0].url, "/foo.woff2");
        assert_eq!(plan.fetches[0].max_bytes, MAX_FONT_SOURCE_BYTES);
        assert_eq!(set.loading_count(), 1);
        let pending = set.take_pending_fetches();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].url, "/foo.woff2");
        assert_eq!(
            set.get(plan.face_ids[0]).unwrap().status(),
            FontFaceStatus::Loading
        );
    }

    #[test]
    fn wka17_ready_awaited_is_the_explicit_css_trigger() {
        let mut set = FontFaceSet::new();
        set.document_finished_loading();
        let n = 2 * MAX_FONT_FACES_PER_BATCH;
        let faces: Vec<FontFace> = (0..n)
            .map(|i| css_face(&format!("F{i}"), &format!("/f{i}.woff2")))
            .collect();
        assert_eq!(set.register_stylesheet_faces(faces), n);
        assert!(set.take_pending_fetches().is_empty());

        let plan = set.request_ready();
        assert_eq!(plan.fetches.len(), MAX_FONT_FACES_PER_BATCH);
        assert_eq!(plan.skipped_by_cap, n - MAX_FONT_FACES_PER_BATCH);
        assert_eq!(set.loading_count(), MAX_FONT_FACES_PER_BATCH);
        assert_eq!(set.take_pending_fetches().len(), MAX_FONT_FACES_PER_BATCH);
        assert!(!set.ready_settled());
        // A second ready request only picks up what is not already loading.
        let again = set.request_ready();
        assert_eq!(again.fetches.len(), MAX_FONT_FACES_PER_BATCH);
        assert_eq!(again.skipped_by_cap, 0);
        assert_eq!(again.already_loaded, 0);
        assert_eq!(set.loading_count(), n);
        assert_eq!(set.take_pending_fetches().len(), MAX_FONT_FACES_PER_BATCH);
        // Once every face is in flight, another ready request starts nothing.
        let third = set.request_ready();
        assert!(third.is_empty());
        assert_eq!(third.skipped_by_cap, 0);
    }

    #[test]
    fn wka17_batch_byte_budget_is_enforced_where_the_size_is_known() {
        let mut set = FontFaceSet::new();
        set.register_stylesheet_faces(vec![
            css_face_weight("Dup", "/a.woff2", "100"),
            css_face_weight("Dup", "/b.woff2", "400"),
            css_face_weight("Dup", "/c.woff2", "700"),
            css_face_weight("Dup", "/d.woff2", "900"),
        ]);
        let plan = set.load("14px Dup", "").unwrap();
        assert_eq!(plan.fetches.len(), 4);
        // Three full-size sources fit the 24 MiB batch budget exactly.
        for id in &plan.face_ids[..3] {
            assert!(set.settle(*id, SettleOutcome::Loaded, MAX_FONT_SOURCE_BYTES));
        }
        // The fourth would push the batch over it: that face errors instead of
        // being accepted (the bound is enforced where the real size is known).
        assert!(set.settle(
            plan.face_ids[3],
            SettleOutcome::Loaded,
            MAX_FONT_SOURCE_BYTES
        ));
        assert_eq!(
            set.get(plan.face_ids[0]).unwrap().status(),
            FontFaceStatus::Loaded
        );
        assert_eq!(
            set.get(plan.face_ids[0]).unwrap().loaded_bytes(),
            MAX_FONT_SOURCE_BYTES
        );
        assert_eq!(
            set.get(plan.face_ids[3]).unwrap().status(),
            FontFaceStatus::Error
        );
        assert_eq!(
            set.drain_events(),
            vec![FontEvent::Loading, FontEvent::LoadingError]
        );
    }

    #[test]
    fn wka17_event_sequencing() {
        let mut set = FontFaceSet::new();
        set.register_stylesheet_faces(vec![css_face("Ok", "/ok.woff2")]);
        let p = set.load("14px Ok", "").unwrap();
        // `loading` fires once per batch, not once per face.
        assert_eq!(set.drain_events(), vec![FontEvent::Loading]);
        set.settle(p.face_ids[0], SettleOutcome::Loaded, 10);
        assert_eq!(set.drain_events(), vec![FontEvent::LoadingDone]);
        assert_eq!(FontEvent::LoadingDone.as_str(), "loadingdone");

        // A failing batch ends with loadingerror.
        set.register_stylesheet_faces(vec![css_face("Bad", "/bad.woff2")]);
        let p2 = set.load("14px Bad", "").unwrap();
        assert_eq!(set.drain_events(), vec![FontEvent::Loading]);
        set.settle(p2.face_ids[0], SettleOutcome::Error, 0);
        assert_eq!(set.drain_events(), vec![FontEvent::LoadingError]);
        assert_eq!(FontEvent::Loading.as_str(), "loading");
        assert_eq!(FontEvent::LoadingError.as_str(), "loadingerror");
        // Settling an unknown / non-loading face is a no-op.
        assert!(!set.settle(9999, SettleOutcome::Loaded, 0));
        assert!(!set.settle(p2.face_ids[0], SettleOutcome::Loaded, 0));
    }

    #[test]
    fn wka17_ready_resolution_state_machine() {
        let mut set = FontFaceSet::new();
        // Waiting on the document.
        assert_eq!(set.status(), "loading");
        assert!(!set.ready_settled());
        set.document_finished_loading();
        assert!(set.ready_settled());
        assert_eq!(set.status(), "loaded");
        let gen0 = set.ready_generation();

        // A batch re-arms ready for a new generation.
        set.register_stylesheet_faces(vec![css_face("R", "/r.woff2")]);
        let p = set.load("14px R", "").unwrap();
        assert!(!set.ready_settled());
        assert_eq!(set.ready_generation(), gen0 + 1);
        assert_eq!(set.status(), "loading");
        set.settle(p.face_ids[0], SettleOutcome::Loaded, 42);
        assert!(set.ready_settled());
        assert_eq!(set.status(), "loaded");
        assert_eq!(set.get(p.face_ids[0]).unwrap().loaded_bytes(), 42);

        // A document still loading keeps ready pending after the batch drains.
        let mut s2 = FontFaceSet::new();
        s2.register_stylesheet_faces(vec![css_face("Q", "/q.woff2")]);
        let p2 = s2.load("14px Q", "").unwrap();
        assert_eq!(s2.policy().mode, FontMode::Extraction);
        s2.settle(p2.face_ids[0], SettleOutcome::Loaded, 1);
        assert!(!s2.ready_settled());
        s2.document_finished_loading();
        assert!(s2.ready_settled());
        assert_eq!(
            s2.drain_events(),
            vec![FontEvent::Loading, FontEvent::LoadingDone]
        );
    }

    #[test]
    fn wka17_render_policy_is_the_only_eager_arm() {
        // Render policy: registration/add start the faces (the full_compat
        // behaviour), still bounded and still event-driven.
        let mut set = FontFaceSet::with_policy(FontPolicy::render());
        assert!(set.policy().allows_implicit_load());
        assert_eq!(set.policy().mode, FontMode::Render);
        assert_eq!(
            set.register_stylesheet_faces(vec![css_face("Eager", "/eager.woff2")]),
            1
        );
        let pending = set.take_pending_fetches();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].url, "/eager.woff2");
        assert_eq!(set.loading_count(), 1);
        assert_eq!(set.drain_events(), vec![FontEvent::Loading]);
        assert!(set.add(FontFace::new("Added", "url(/added.woff2)")));
        let pending = set.take_pending_fetches();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].url, "/added.woff2");
        assert_eq!(set.loading_count(), 2);
        // Drain the batch.
        let ids: Vec<u64> = set.iter().map(FontFace::id).collect();
        for id in ids {
            assert!(set.settle(id, SettleOutcome::Loaded, 64));
        }
        set.drain_events();
        assert_eq!(set.loading_count(), 0);
        assert!(!set.ready_settled());

        // Switching back to extraction stops the implicit arm dead.
        set.set_policy(FontPolicy::extraction());
        assert!(set.add(FontFace::new("Lazy", "url(/l.woff2)")));
        assert!(set.take_pending_fetches().is_empty());
        assert!(set.implicit_plan().is_empty());
        assert_eq!(set.loading_count(), 0);
    }

    #[test]
    fn wka17_set_size_clear_and_iteration() {
        let mut set = FontFaceSet::new();
        set.register_stylesheet_faces(vec![css_face("Css", "/c.woff2")]);
        set.add(FontFace::new("Js", "url(/j.woff2)"));
        assert_eq!(set.size(), 2);
        assert_eq!(set.css_face_count(), 1);
        let fams: Vec<&str> = set.iter().map(FontFace::family).collect();
        assert_eq!(fams, vec!["Css", "Js"]);
        let js_id = set.iter().nth(1).unwrap().id();
        assert!(set.has(js_id));
        // clear() keeps the document's own @font-face faces.
        set.clear();
        assert_eq!(set.size(), 1);
        assert_eq!(set.families(), vec!["css".to_string()]);
        let css_id = set.iter().next().unwrap().id();
        assert!(set.delete(css_id));
        assert!(set.is_empty());
        assert_eq!(set.size(), 0);
    }

    #[test]
    fn wka17_family_matching_is_ascii_case_insensitive() {
        let mut set = FontFaceSet::new();
        set.register_stylesheet_faces(vec![css_face("MyFont", "/m.woff2")]);
        assert_eq!(set.load("14px myfont", "").unwrap().fetches.len(), 1);
        let mut s2 = FontFaceSet::new();
        s2.register_stylesheet_faces(vec![css_face("MyFont", "/m.woff2")]);
        assert_eq!(s2.load("14px MYFONT", "").unwrap().fetches.len(), 1);
        assert_eq!(s2.load("14px Other", "").unwrap().fetches.len(), 0);
        assert_eq!(s2.families(), vec!["myfont".to_string()]);
    }

    #[test]
    fn wka17_json_snapshot_shape() {
        let mut set = FontFaceSet::new();
        set.add(FontFace::new("J", "url(/j.woff2)"));
        let j = set.to_json();
        assert_eq!(j["mode"], "extraction");
        assert_eq!(j["implicit_load"], false);
        assert_eq!(j["size"], 1);
        assert_eq!(j["status"], "loading");
        assert_eq!(j["faces"][0]["family"], "J");
        assert_eq!(j["faces"][0]["status"], "unloaded");
        assert_eq!(j["faces"][0]["unicode_range"], "U+0-10FFFF");
        let plan = FontLoadPlan::default();
        assert!(plan.to_json()["face_ids"].as_array().unwrap().is_empty());
        let fetch = FontFetch {
            face_id: 7,
            family: "F".to_string(),
            url: "/f.woff2".to_string(),
            max_bytes: 123,
        };
        assert_eq!(fetch.to_json()["max_bytes"], 123);
    }

    #[test]
    fn wka17_registry_owner_teardown_and_cap() {
        let mut reg = FontSetRegistry::new();
        assert_eq!(reg.cap(), MAX_FONT_SETS);
        for cycle in 0..200u64 {
            let owner = cycle + 1;
            let a = reg.create(owner);
            let b = reg.create(owner);
            reg.get_mut(a)
                .unwrap()
                .register_stylesheet_faces(vec![css_face("T", "/t.woff2")]);
            assert_eq!(reg.get(a).unwrap().size(), 1);
            assert_eq!(reg.owner_len(owner), 2);
            assert!(reg.free(a));
            assert!(!reg.free(a));
            assert_eq!(reg.free_owner(owner), 1);
            assert_eq!(reg.owner_len(owner), 0);
            assert!(reg.get(b).is_none());
        }
        assert!(reg.is_empty());
        assert_eq!(reg.len(), 0);

        let mut capped = FontSetRegistry::with_cap(4);
        let ids: Vec<u64> = (0..6u64).map(|i| capped.create(i)).collect();
        assert_eq!(capped.len(), 4);
        assert!(capped.get(ids[0]).is_none());
        assert!(capped.get(ids[1]).is_none());
        assert!(capped.get(ids[5]).is_some());
        assert_eq!(capped.clear(), 4);
        assert!(capped.is_empty());
        // A zero cap is clamped to one.
        assert_eq!(FontSetRegistry::with_cap(0).cap(), 1);
    }

    #[test]
    fn wka17_set_cap_bounds_add() {
        let mut set = FontFaceSet::new();
        let faces: Vec<FontFace> = (0..MAX_FONT_FACES + 3)
            .map(|i| css_face(&format!("C{i}"), &format!("/c{i}.woff2")))
            .collect();
        let added = set.register_stylesheet_faces(faces);
        assert_eq!(added, MAX_FONT_FACES);
        assert_eq!(set.size(), MAX_FONT_FACES);
        assert_eq!(set.overflow_count(), 3);
        assert!(!set.add(FontFace::new("Extra", "url(/x.woff2)")));
        assert_eq!(set.overflow_count(), 4);
    }
}
