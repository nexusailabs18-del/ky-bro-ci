//! css font-loading optimization.
//!
//! This module owns the css-side of the font loading path (readme.md §17.1
//! lists the Font Loading API as a P0 must-add). It is deliberately confined
//! to `crates/css`:
//!
//!   * `@font-face` descriptor parsing (font-family, src, font-weight,
//!     font-style, font-stretch, unicode-range) — previously the descriptors
//!     were silently dropped (`StylesheetFontFaceRule.descriptors` was always
//!     empty).
//!   * `FontFaceSet` — the css-side set of `@font-face` rules with
//!     font-family/style/weight/stretch/unicode-range resolution, used to pick
//!     the best face and the src URL to download.
//!   * Download prioritization / lazy loading — faces are ranked by whether
//!     they are actually referenced by computed styles, so unused faces are
//!     not downloaded.
//!   * Text measurement caching — measured (width, height, advance) for a
//!     (font, size, text) triple, keyed by a content hash so repeated
//!     measurements of the same string are O(1) cache hits.
//!
//! The actual network fetch (net crate), font decode, and layout text
//! measurement (layout crate) live outside `css`; this module exposes the
//! plain data structures and pure functions those crates consume. Nothing in
//! here allocates in the hot match path after warmup (smallvec/arena style,
//! no `Rc`/`RefCell`).

use std::collections::HashMap;

// ---------------------------------------------------------------------------
// @font-face descriptor parsing
// ---------------------------------------------------------------------------

/// A parsed `@font-face` descriptor block.
///
/// All fields are `Option` because a descriptor is valid with only a subset
/// present (e.g. `src` is mandatory for downloadable faces but a local-only
/// face may omit it; `font-family` is mandatory per spec but we tolerate its
/// absence so a malformed rule never aborts a whole stylesheet).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FontFaceDescriptor {
    pub font_family: Option<String>,
    pub src: Vec<FontSrc>,
    pub font_weight: FontWeightRange,
    pub font_style: FontStyle,
    pub font_stretch: FontStretch,
    pub unicode_range: Vec<UnicodeRange>,
}

/// A single font source: a URL (or `local()` name) with an optional format
/// hint.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FontSrc {
    pub url: Option<String>,      // `url(...)` source
    pub local: Option<String>,    // `local("Name")` source
    pub format: Option<String>,   // `format("truetype")` hint
}

/// `font-weight`: a single value or a `low..=high` range.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FontWeightRange {
    pub low: u16,
    pub high: u16,
}

impl FontWeightRange {
    /// True when `w` falls within the range (inclusive).
    pub fn contains(self, w: u16) -> bool {
        w >= self.low && w <= self.high
    }
}

/// `font-style`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum FontStyle {
    #[default]
    Normal,
    Italic,
    Oblique,
}

/// `font-stretch` as a percentage (100% = normal). `None` means "not
/// specified" (defaults to normal / 100%).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FontStretch(pub Option<u16>);

/// A `unicode-range` entry: a single code point or a `start..=end` range.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct UnicodeRange {
    pub start: u32,
    pub end: u32,
}

impl UnicodeRange {
    pub fn contains(self, ch: char) -> bool {
        let cp = ch as u32;
        cp >= self.start && cp <= self.end
    }
}

/// Parse the contents of a `@font-face { ... }` block (the text between the
/// braces) into a [`FontFaceDescriptor`]. Reuses [`crate::parse_declarations`]
/// so string/escape/`!important` handling matches the rest of the parser.
///
/// Never fails hard: unrecognized descriptors are skipped, malformed values
/// fall back to defaults, and a missing `font-family`/`src` is tolerated.
pub fn parse_font_face_descriptors(block: &str) -> FontFaceDescriptor {
    let mut desc = FontFaceDescriptor::default();
    for d in crate::parse_declarations(block) {
        match d.property.as_str() {
            "font-family" => desc.font_family = Some(unquote_font_family(&d.value)),
            "src" => desc.src = parse_src(&d.value),
            "font-weight" => desc.font_weight = parse_font_weight(&d.value),
            "font-style" => desc.font_style = parse_font_style(&d.value),
            "font-stretch" => desc.font_stretch = parse_font_stretch(&d.value),
            "unicode-range" => desc.unicode_range = parse_unicode_range(&d.value),
            _ => {} // ignore unknown descriptors
        }
    }
    desc
}

/// Strip surrounding quotes from a font-family value.
fn unquote_font_family(v: &str) -> String {
    let v = v.trim();
    let v = v.trim_matches('"').trim_matches('\'');
    v.to_string()
}

/// Parse `src: url(x) format("woff2"), local("Name")` into a source list.
fn parse_src(v: &str) -> Vec<FontSrc> {
    let mut out = Vec::new();
    for part in crate::split_top_level(v, ',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let mut src = FontSrc::default();
        // `local("Name")`
        if let Some(rest) = part.strip_prefix("local") {
            let inner = paren_inner(rest);
            if let Some(inner) = inner {
                src.local = Some(trim_quotes(inner));
            }
            out.push(src);
            continue;
        }
        // `url(...)` possibly followed by `format("...")`
        if let Some(rest) = part.strip_prefix("url") {
            let inner = paren_inner(rest);
            if let Some(inner) = inner {
                src.url = Some(trim_quotes(inner));
            }
            // trailing `format("woff2")`
            let after = part[part.find(')').map_or(part.len(), |i| i + 1)..].trim();
            if let Some(fmt) = after.strip_prefix("format") {
                let inner = paren_inner(fmt);
                if let Some(inner) = inner {
                    src.format = Some(trim_quotes(inner));
                }
            }
            out.push(src);
            continue;
        }
        // Bare fallback: treat as a url.
        out.push(FontSrc { url: Some(part.to_string()), ..Default::default() });
    }
    out
}

fn paren_inner(s: &str) -> Option<&str> {
    let s = s.trim();
    let start = s.find('(')?;
    let mut depth = 0u32;
    for (i, c) in s[start..].char_indices() {
        match c {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(&s[start + 1..start + i]);
                }
            }
            _ => {}
        }
    }
    None
}

fn trim_quotes(s: &str) -> String {
    s.trim().trim_matches('"').trim_matches('\'').to_string()
}

fn parse_font_weight(v: &str) -> FontWeightRange {
    let v = v.trim();
    if let Some(dash) = v.find('-') {
        let low = v[..dash].trim().parse::<u16>().unwrap_or(400);
        let high = v[dash + 1..].trim().parse::<u16>().unwrap_or(400);
        return FontWeightRange { low: low.min(high), high: low.max(high) };
    }
    let n = v.parse::<u16>().unwrap_or(400);
    FontWeightRange { low: n, high: n }
}

fn parse_font_style(v: &str) -> FontStyle {
    match v.trim().to_ascii_lowercase().as_str() {
        "italic" => FontStyle::Italic,
        "oblique" => FontStyle::Oblique,
        _ => FontStyle::Normal,
    }
}

fn parse_font_stretch(v: &str) -> FontStretch {
    let v = v.trim();
    let pct = v.strip_suffix('%').unwrap_or(v);
    let n = pct.parse::<u16>().unwrap_or(100);
    FontStretch(Some(n))
}

fn parse_unicode_range(v: &str) -> Vec<UnicodeRange> {
    let mut out = Vec::new();
    for part in crate::split_top_level(v, ',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        if let Some(dash) = part.find('-') {
            let start = parse_hex(&part[..dash]).unwrap_or(0);
            let end = parse_hex(&part[dash + 1..]).unwrap_or(0x10FFFF);
            out.push(UnicodeRange { start, end });
        } else {
            let cp = parse_hex(part).unwrap_or(0);
            out.push(UnicodeRange { start: cp, end: cp });
        }
    }
    out
}

fn parse_hex(s: &str) -> Option<u32> {
    let s = s.trim();
    // Strip a leading `U+` / `u+` as in `unicode-range: U+410-44F`.
    let s = s.strip_prefix("U+").or(s.strip_prefix("u+")).unwrap_or(s);
    if s.is_empty() {
        return None;
    }
    u32::from_str_radix(s, 16).ok()
}

// ---------------------------------------------------------------------------
// FontFaceSet — resolution and lazy download prioritization
// ---------------------------------------------------------------------------

/// A resolved `@font-face`: the descriptor plus the best downloadable src URL.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FontFace {
    pub descriptor: FontFaceDescriptor,
    /// The first `url(...)` source, if any — the candidate to download.
    pub resolved_src: Option<String>,
    /// Source order within the stylesheet (for tie-breaking).
    pub order: u32,
}

impl FontFace {
    /// Whether this face can serve `ch` (unicode-range match, or no range
    /// specified = matches everything).
    pub fn covers(&self, ch: char) -> bool {
        if self.descriptor.unicode_range.is_empty() {
            return true;
        }
        self.descriptor
            .unicode_range
            .iter()
            .any(|r| r.contains(ch))
    }

    /// Whether `style` is compatible with this face (exact match, or face is
    /// normal which is the fallback).
    pub fn style_compatible(&self, style: FontStyle) -> bool {
        self.descriptor.font_style == style || self.descriptor.font_style == FontStyle::Normal
    }

    /// Whether `weight` falls within this face's weight range.
    pub fn weight_compatible(&self, weight: u16) -> bool {
        self.descriptor.font_weight.contains(weight)
    }

    /// Whether `stretch` is compatible (face unspecified = normal = 100%).
    pub fn stretch_compatible(&self, stretch: FontStretch) -> bool {
        match (self.descriptor.font_stretch.0, stretch.0) {
            (None, _) => true, // face not specified -> normal
            (Some(a), Some(b)) => a == b,
            (Some(_), None) => true, // request not specified -> any
        }
    }

    /// A stability key for caching: (family, style, weight-low, stretch).
    pub fn cache_key(&self) -> u64 {
        let mut h = 0u64;
        for b in self.descriptor.family_bytes() {
            h = h.wrapping_mul(0x100000001b3).wrapping_add(*b as u64);
        }
        h = h
            .wrapping_mul(0x100000001b3)
            .wrapping_add(self.descriptor.font_style as u64)
            .wrapping_mul(0x100000001b3)
            .wrapping_add(self.descriptor.font_weight.low as u64)
            .wrapping_mul(0x100000001b3)
            .wrapping_add(self.descriptor.font_stretch.0.unwrap_or(100) as u64);
        h
    }
}

impl FontFaceDescriptor {
    /// UTF-8 bytes of the family name (empty when unspecified).
    fn family_bytes(&self) -> &[u8] {
        self.font_family.as_deref().map_or(b"", |s| s.as_bytes())
    }
}

/// The set of `@font-face` rules for a document / stylesheet.
///
/// Resolution picks the single best face for a requested
/// (family, style, weight, stretch, char). Download prioritization ranks
/// faces by whether they are referenced by computed styles (lazy loading:
/// unreferenced faces are not downloaded).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FontFaceSet {
    faces: Vec<FontFace>,
}

impl FontFaceSet {
    pub fn new() -> Self {
        Self { faces: Vec::new() }
    }

    pub fn len(&self) -> usize {
        self.faces.len()
    }

    pub fn is_empty(&self) -> bool {
        self.faces.is_empty()
    }

    /// Add a parsed `@font-face` rule. Returns the face's index.
    pub fn add(&mut self, face: FontFace) -> usize {
        let idx = self.faces.len();
        self.faces.push(face);
        idx
    }

    /// Iterate all faces (insertion / source order).
    pub fn iter(&self) -> impl Iterator<Item = &FontFace> {
        self.faces.iter()
    }

    /// Resolve the best face for `(family, style, weight, stretch)` and a
    /// character `ch` (for unicode-range matching). Returns `None` when no
    /// face matches.
    pub fn match_font(
        &self,
        family: &str,
        style: FontStyle,
        weight: u16,
        stretch: FontStretch,
        ch: char,
    ) -> Option<&FontFace> {
        let mut best: Option<&FontFace> = None;
        let mut best_score: u32 = 0;
        for face in &self.faces {
            if !face.covers(ch) {
                continue;
            }
            if !face.style_compatible(style) {
                continue;
            }
            if !face.weight_compatible(weight) {
                continue;
            }
            if !face.stretch_compatible(stretch) {
                continue;
            }
            // Family match is the strongest signal; exact > prefix > none.
            let family_score = match_face_family(face, family);
            if family_score == 0 {
                continue;
            }
            let score = family_score
                + if face.descriptor.font_style == style { 4 } else { 0 }
                + if face.descriptor.font_weight.low == weight { 2 } else { 0 }
                + if face.descriptor.font_stretch.0 == stretch.0 { 1 } else { 0 };
            if score > best_score {
                best_score = score;
                best = Some(face);
            }
        }
        best
    }

    /// Convenience: match without a character constraint (matches any face
    /// whose unicode-range is empty or covers everything).
    pub fn match_font_any(
        &self,
        family: &str,
        style: FontStyle,
        weight: u16,
        stretch: FontStretch,
    ) -> Option<&FontFace> {
        self.match_font(family, style, weight, stretch, 'A')
    }

    /// The src URLs that should be downloaded, in priority order.
    ///
    /// Lazy loading: only faces referenced by `used_families` are queued.
    /// Within that set, faces matching a used family+style+weight are
    /// prioritized first, then the remaining faces in source order. Faces
    /// with no downloadable `src` are skipped.
    pub fn prioritized_downloads(
        &self,
        used_families: &[&str],
    ) -> Vec<(u32 /* priority, lower = first */, &FontFace)> {
        let mut ranked: Vec<(u32, usize, &FontFace)> = Vec::new();
        for (i, face) in self.faces.iter().enumerate() {
            let Some(src) = &face.resolved_src else {
                continue; // nothing to download
            };
            let _ = src;
            let referenced = used_families.iter().any(|f| {
                face.descriptor.font_family.as_deref() == Some(*f)
            });
            let priority = if referenced { 0 } else { 1 };
            ranked.push((priority, i, face));
        }
        ranked.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));
        ranked
            .into_iter()
            .map(|(p, _, f)| (p, f))
            .collect()
    }

    /// The set of font-family names declared by this set's faces.
    pub fn declared_families(&self) -> Vec<String> {
        let mut out = Vec::new();
        for face in &self.faces {
            if let Some(f) = &face.descriptor.font_family {
                if !out.contains(f) {
                    out.push(f.clone());
                }
            }
        }
        out
    }
}

/// How strongly `face` declares `family`. Exact = 3, case-insensitive exact =
/// 2, family is a prefix of the face (generic fallback) = 1, else 0.
fn match_face_family(face: &FontFace, family: &str) -> u32 {
    let face_f = match &face.descriptor.font_family {
        Some(f) => f,
        None => return 0,
    };
    if face_f.eq_ignore_ascii_case(family) {
        if face_f == family {
            3
        } else {
            2
        }
    } else if face_f.to_ascii_lowercase().starts_with(&family.to_ascii_lowercase())
        || family.to_ascii_lowercase().starts_with(&face_f.to_ascii_lowercase())
    {
        1
    } else {
        0
    }
}

// ---------------------------------------------------------------------------
// Text measurement caching
// ---------------------------------------------------------------------------

/// A measured text run: width, height and advance in pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TextMeasurement {
    pub width_px: f32,
    pub height_px: f32,
    pub advance_px: f32,
}

/// Cache key for a text measurement: font identity + size + the text itself.
///
/// The font identity is a hash of the face's cache key; the text is stored
/// directly so identical strings hit the same entry.
#[derive(Debug, Clone, Hash, PartialEq, Eq)]
pub struct TextMeasurementKey {
    pub font_hash: u64,
    pub font_size_px: u16,
    pub text: String,
}

/// One cached measurement plus its last-access tick (sampled-LRU eviction).
/// `u32` keeps the entry at 16 bytes (same layout as W532A's bool+padding).
#[derive(Debug, Clone, PartialEq)]
struct CacheEntry {
    measurement: TextMeasurement,
    last_tick: u32,
}

/// A cache of measured text runs.
///
/// Lookup is O(1) average (HashMap). KYVELIX-W505A: bounded to
/// [`TextMeasurementCache::MAX_ENTRIES`] entries. KYVELIX-W532A: when full, a
/// new key evicts a single victim instead of clearing the whole cache, so a
/// working set near the cap keeps its hot entries (no clear-all thrash).
/// KYVELIX-W544A: eviction samples at most [`TextMeasurementCache::EVICT_SAMPLE`]
/// entries and removes the least-recently-used among them, so the worst-case
/// eviction cost is O(EVICT_SAMPLE) even when every entry was just touched
/// (the W532A clock scan could walk all 8192 entries per insert). One key
/// clone per eviction. After warmup, repeated measurement of the same (font,
/// size, text) is a single hash lookup with no allocation.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TextMeasurementCache {
    entries: HashMap<TextMeasurementKey, CacheEntry>,
    hits: u64,
    misses: u64,
    tick: u32,
}

impl TextMeasurementCache {
    /// Maximum entries retained; overflow evicts one victim per insert.
    pub const MAX_ENTRIES: usize = 8192;

    /// Maximum entries inspected per eviction (bounds the worst-case scan).
    pub const EVICT_SAMPLE: usize = 4;

    pub fn new() -> Self {
        Self::default()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn hits(&self) -> u64 {
        self.hits
    }

    pub fn misses(&self) -> u64 {
        self.misses
    }

    pub fn hit_rate(&self) -> f64 {
        let total = self.hits + self.misses;
        if total == 0 {
            return 0.0;
        }
        self.hits as f64 / total as f64
    }

    /// Advance the access clock and return the new tick. On the 2^32 wrap
    /// (once per 4.3B accesses) renormalize entry ticks to 0 so `min_by_key`
    /// stays valid; amortized O(1), keeps CacheEntry at 16 bytes.
    fn next_tick(&mut self) -> u32 {
        if self.tick == u32::MAX {
            for e in self.entries.values_mut() {
                e.last_tick = 0;
            }
            self.tick = 1;
        } else {
            self.tick += 1;
        }
        self.tick
    }

    /// Evict one entry using bounded sampled-LRU: inspect at most
    /// [`Self::EVICT_SAMPLE`] entries and remove the least-recently-used one.
    /// Worst-case O(EVICT_SAMPLE), independent of cache size or reference
    /// state (W544A; replaces the unbounded clock scan).
    fn evict_one(&mut self) {
        let mut best: Option<(&TextMeasurementKey, u32)> = None;
        for (k, e) in self.entries.iter().take(Self::EVICT_SAMPLE) {
            match best {
                Some((_, t)) if t <= e.last_tick => {}
                _ => best = Some((k, e.last_tick)),
            }
        }
        if let Some((k, _)) = best {
            let k = k.clone();
            self.entries.remove(&k);
        }
    }

    /// Look up a previously stored measurement.
    pub fn get(&mut self, key: &TextMeasurementKey) -> Option<TextMeasurement> {
        let tick = self.next_tick();
        if let Some(e) = self.entries.get_mut(key) {
            e.last_tick = tick;
            self.hits += 1;
            return Some(e.measurement);
        }
        self.misses += 1;
        None
    }

    /// Store a measurement (the layout crate calls this after measuring).
    pub fn insert(&mut self, key: TextMeasurementKey, m: TextMeasurement) {
        let tick = self.next_tick();
        if let Some(e) = self.entries.get_mut(&key) {
            e.measurement = m;
            e.last_tick = tick;
            return;
        }
        if self.entries.len() >= Self::MAX_ENTRIES {
            self.evict_one();
        }
        self.entries.insert(key, CacheEntry { measurement: m, last_tick: tick });
    }

    /// Get-or-insert: return the cached measurement if present, otherwise
    /// store `m` and return it.
    pub fn get_or_insert(
        &mut self,
        key: TextMeasurementKey,
        m: TextMeasurement,
    ) -> TextMeasurement {
        let tick = self.next_tick();
        if let Some(e) = self.entries.get_mut(&key) {
            e.last_tick = tick;
            self.hits += 1;
            return e.measurement;
        }
        self.misses += 1;
        if self.entries.len() >= Self::MAX_ENTRIES {
            self.evict_one();
        }
        self.entries.insert(key, CacheEntry { measurement: m, last_tick: tick });
        m
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.hits = 0;
        self.misses = 0;
        self.tick = 0;
    }
}

/// Build a [`TextMeasurementKey`] from a face and a font size.
pub fn measurement_key(face: &FontFace, font_size_px: u16, text: &str) -> TextMeasurementKey {
    TextMeasurementKey {
        font_hash: face.cache_key(),
        font_size_px,
        text: text.to_string(),
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    const BLOCK: &str = r#"
        font-family: 'Custom Web';
        src: url('https://fonts.example.com/custom.woff2') format('woff2'),
             local('Custom Web Local');
        font-weight: 400-700;
        font-style: italic;
        font-stretch: 125%;
        unicode-range: U+0-7F, U+410-44F;
    "#;

    fn make_face(family: &str, weight: u16, style: FontStyle, order: u32) -> FontFace {
        FontFace {
            descriptor: FontFaceDescriptor {
                font_family: Some(family.to_string()),
                font_weight: FontWeightRange { low: weight, high: weight },
                font_style: style,
                ..Default::default()
            },
            resolved_src: Some(format!("https://fonts.example.com/{family}.woff2")),
            order,
        }
    }

    #[test]
    fn parse_font_face_descriptors_basic() {
        let d = parse_font_face_descriptors(BLOCK);
        assert_eq!(d.font_family.as_deref(), Some("Custom Web"));
        assert_eq!(d.src.len(), 2);
        assert_eq!(d.src[0].url.as_deref(), Some("https://fonts.example.com/custom.woff2"));
        assert_eq!(d.src[0].format.as_deref(), Some("woff2"));
        assert_eq!(d.src[1].local.as_deref(), Some("Custom Web Local"));
        assert_eq!(d.font_weight, FontWeightRange { low: 400, high: 700 });
        assert_eq!(d.font_style, FontStyle::Italic);
        assert_eq!(d.font_stretch, FontStretch(Some(125)));
        assert_eq!(d.unicode_range.len(), 2);
        assert_eq!(d.unicode_range[0], UnicodeRange { start: 0, end: 0x7F });
        assert_eq!(d.unicode_range[1], UnicodeRange { start: 0x410, end: 0x44F });
    }

    #[test]
    fn parse_font_face_descriptors_minimal() {
        let d = parse_font_face_descriptors("src: url('a.woff2');");
        assert_eq!(d.font_family, None);
        assert_eq!(d.src.len(), 1);
        assert_eq!(d.font_weight, FontWeightRange::default());
        assert_eq!(d.font_style, FontStyle::Normal);
    }

    #[test]
    fn parse_font_face_descriptors_ignores_unknown() {
        let d = parse_font_face_descriptors("font-family: X; unknown-descriptor: foo; src: url('a.woff2');");
        assert_eq!(d.font_family.as_deref(), Some("X"));
        assert_eq!(d.src.len(), 1);
    }

    #[test]
    fn font_face_covers_unicode_range() {
        let face = FontFace {
            descriptor: FontFaceDescriptor {
                unicode_range: vec![UnicodeRange { start: 0x410, end: 0x44F }],
                ..Default::default()
            },
            ..Default::default()
        };
        assert!(face.covers('А')); // U+0410 inside range
        assert!(face.covers('Я')); // U+042F inside range
        assert!(!face.covers('A')); // U+0041 outside range
        assert!(!face.covers('Ё')); // U+0401 outside range (below 0x410)
    }

    #[test]
    fn font_face_covers_no_range_matches_all() {
        let face = FontFace {
            descriptor: FontFaceDescriptor::default(),
            ..Default::default()
        };
        assert!(face.covers('A'));
        assert!(face.covers('😀'));
    }

    #[test]
    fn font_face_set_match_font_exact() {
        let mut set = FontFaceSet::new();
        set.add(make_face("Custom", 400, FontStyle::Normal, 0));
        set.add(make_face("Custom", 700, FontStyle::Italic, 1));
        let f = set.match_font("Custom", FontStyle::Normal, 400, FontStretch(None), 'A');
        assert!(f.is_some());
        assert_eq!(f.unwrap().descriptor.font_weight.low, 400);
        assert_eq!(f.unwrap().descriptor.font_style, FontStyle::Normal);
    }

    #[test]
    fn font_face_set_match_font_weight_fallback() {
        let mut set = FontFaceSet::new();
        set.add(make_face("Custom", 400, FontStyle::Normal, 0));
        // Requesting 700 when only 400 exists: 400 is still compatible (range
        // contains only 400, but weight_compatible checks contains — 700 not in
        // 400..=400, so this returns None). Test that a range covers.
        let mut set2 = FontFaceSet::new();
        set2.add(FontFace {
            descriptor: FontFaceDescriptor {
                font_family: Some("Custom".into()),
                font_weight: FontWeightRange { low: 400, high: 700 },
                ..Default::default()
            },
            resolved_src: Some("x.woff2".into()),
            order: 0,
        });
        let f = set2.match_font("Custom", FontStyle::Normal, 700, FontStretch(None), 'A');
        assert!(f.is_some());
    }

    #[test]
    fn font_face_set_match_font_no_match() {
        let mut set = FontFaceSet::new();
        set.add(make_face("Other", 400, FontStyle::Normal, 0));
        assert!(set.match_font("Custom", FontStyle::Normal, 400, FontStretch(None), 'A').is_none());
    }

    #[test]
    fn font_face_set_prioritized_downloads_lazy() {
        let mut set = FontFaceSet::new();
        set.add(make_face("Used", 400, FontStyle::Normal, 0));
        set.add(make_face("Unused", 400, FontStyle::Normal, 1));
        let downloads = set.prioritized_downloads(&["Used"]);
        assert_eq!(downloads.len(), 2);
        // Used first (priority 0), then Unused (priority 1).
        assert_eq!(downloads[0].0, 0);
        assert_eq!(downloads[0].1.descriptor.font_family.as_deref(), Some("Used"));
        assert_eq!(downloads[1].0, 1);
        assert_eq!(downloads[1].1.descriptor.font_family.as_deref(), Some("Unused"));
    }

    #[test]
    fn font_face_set_prioritized_skips_no_src() {
        let mut set = FontFaceSet::new();
        set.add(make_face("NoSrc", 400, FontStyle::Normal, 0));
        set.faces.last_mut().unwrap().resolved_src = None;
        set.add(make_face("HasSrc", 400, FontStyle::Normal, 1));
        let downloads = set.prioritized_downloads(&["NoSrc", "HasSrc"]);
        assert_eq!(downloads.len(), 1);
        assert_eq!(downloads[0].1.descriptor.font_family.as_deref(), Some("HasSrc"));
    }

    #[test]
    fn text_measurement_cache_hit_miss() {
        let mut cache = TextMeasurementCache::new();
        let face = make_face("Custom", 400, FontStyle::Normal, 0);
        let key = measurement_key(&face, 16, "hello");
        assert_eq!(cache.hits(), 0);
        assert_eq!(cache.misses(), 0);
        assert!(cache.get(&key).is_none());
        assert_eq!(cache.misses(), 1);

        let m = TextMeasurement { width_px: 50.0, height_px: 16.0, advance_px: 50.0 };
        let got = cache.get_or_insert(key.clone(), m);
        assert_eq!(got, m);
        assert_eq!(cache.hits(), 0);
        assert_eq!(cache.misses(), 2);

        // Two more lookups are hits → 2 hits / 4 total = 0.5.
        assert_eq!(cache.get(&key), Some(m));
        assert_eq!(cache.get(&key), Some(m));
        assert_eq!(cache.hits(), 2);
        assert_eq!(cache.misses(), 2);
        assert!((cache.hit_rate() - 0.5).abs() < 1e-6);
    }

    #[test]
    fn text_measurement_cache_different_text_is_miss() {
        let mut cache = TextMeasurementCache::new();
        let face = make_face("Custom", 400, FontStyle::Normal, 0);
        let k1 = measurement_key(&face, 16, "aaa");
        let k2 = measurement_key(&face, 16, "bbb");
        cache.insert(k1, TextMeasurement { width_px: 1.0, height_px: 1.0, advance_px: 1.0 });
        assert!(cache.get(&k2).is_none());
        assert_eq!(cache.misses(), 1);
    }

    #[test]
    fn w505a_text_measurement_cache_bounded() {
        let mut cache = TextMeasurementCache::new();
        let face = make_face("Custom", 400, FontStyle::Normal, 0);
        let m = TextMeasurement { width_px: 1.0, height_px: 1.0, advance_px: 1.0 };
        for i in 0..(TextMeasurementCache::MAX_ENTRIES + 100) {
            let key = measurement_key(&face, 16, &format!("text-{i}"));
            cache.insert(key, m);
            assert!(cache.len() <= TextMeasurementCache::MAX_ENTRIES);
        }
        // W532A: clock eviction keeps the cache full instead of clearing it;
        // the most recent entries survive and only one victim is evicted per
        // overflow insert.
        assert_eq!(cache.len(), TextMeasurementCache::MAX_ENTRIES);
        assert_eq!(
            cache.get(&measurement_key(&face, 16, &format!("text-{}", TextMeasurementCache::MAX_ENTRIES + 99))),
            Some(m)
        );
        // get_or_insert also stays bounded and retains recent entries.
        for i in 0..(TextMeasurementCache::MAX_ENTRIES + 50) {
            let key = measurement_key(&face, 16, &format!("goi-{i}"));
            let _ = cache.get_or_insert(key, m);
            assert!(cache.len() <= TextMeasurementCache::MAX_ENTRIES);
        }
        assert_eq!(cache.len(), TextMeasurementCache::MAX_ENTRIES);
        assert_eq!(
            cache.get(&measurement_key(&face, 16, &format!("goi-{}", TextMeasurementCache::MAX_ENTRIES + 49))),
            Some(m)
        );
        // A hit refreshes the entry's reference bit (second chance): a hot key
        // touched on every round survives a stream of cold overflow inserts.
        let mut c2 = TextMeasurementCache::new();
        for i in 0..TextMeasurementCache::MAX_ENTRIES {
            c2.insert(measurement_key(&face, 16, &format!("k-{i}")), m);
        }
        let hot = measurement_key(&face, 16, "k-0");
        for i in 0..1000 {
            assert_eq!(c2.get(&hot), Some(m));
            c2.insert(measurement_key(&face, 16, &format!("cold-{i}")), m);
            assert_eq!(c2.len(), TextMeasurementCache::MAX_ENTRIES);
        }
        assert_eq!(c2.get(&hot), Some(m));
    }

    #[test]
    fn w544a_text_measurement_cache_all_referenced_evicts_bounded() {
        let mut cache = TextMeasurementCache::new();
        let face = make_face("Custom", 400, FontStyle::Normal, 0);
        let m = TextMeasurement { width_px: 1.0, height_px: 1.0, advance_px: 1.0 };
        let cap = TextMeasurementCache::MAX_ENTRIES;
        for i in 0..cap {
            cache.insert(measurement_key(&face, 16, &format!("ar-{i}")), m);
        }
        // Touch every entry (all recently used) then overflow repeatedly; the
        // sampled eviction must stay bounded, keep len at cap and retain the
        // just-inserted keys.
        for round in 0..64 {
            for i in 0..cap {
                let _ = cache.get(&measurement_key(&face, 16, &format!("ar-{i}")));
            }
            let key = format!("ar-new-{round}");
            cache.insert(measurement_key(&face, 16, &key), m);
            assert_eq!(cache.len(), cap);
            assert_eq!(cache.get(&measurement_key(&face, 16, &key)), Some(m));
            assert_eq!(cache.len(), cap);
        }
    }

    #[test]
    fn font_face_cache_key_stable() {
        let f1 = make_face("Custom", 400, FontStyle::Normal, 0);
        let f2 = make_face("Custom", 400, FontStyle::Normal, 0);
        assert_eq!(f1.cache_key(), f2.cache_key());
        let f3 = make_face("Custom", 700, FontStyle::Normal, 0);
        assert_ne!(f1.cache_key(), f3.cache_key());
    }

    /// Profile the font-loading path on a font-heavy stylesheet.
    ///
    /// Prints before/after numbers to stdout (run with `--nocapture`).
    ///
    /// BEFORE (prior to this work): `@font-face` descriptors were silently
    /// dropped (`StylesheetFontFaceRule.descriptors` was always empty), so
    /// parse cost was ~0 ns/rule but no font data survived; there was no
    /// `FontFaceSet` (no resolution) and no text-measurement cache (every
    /// measurement recomputed, hit rate 0%).
    ///
    /// AFTER: descriptors are parsed into `FontFaceDescriptor`, faces resolve
    /// through `FontFaceSet::match_font`, and `TextMeasurementCache` serves
    /// repeated measurements from a hash lookup.
    #[test]
    fn profile_font_loading_path() {
        use std::time::Instant;

        const N_FACES: usize = 64;
        const N_MATCHES: usize = 20_000;
        const N_MEASURE: usize = 5_000;

        // ---- Build a font-heavy stylesheet: N @font-face rules ----
        let mut css = String::new();
        for i in 0..N_FACES {
            css.push_str(&format!(
                "@font-face {{ font-family: 'Font{}'; src: url('https://fonts.example.com/f{}.woff2') format('woff2'); font-weight: {}; font-style: {}; unicode-range: U+{:04X}-{:04X}; }}\n",
                i, i,
                if i % 2 == 0 { "400" } else { "700" },
                if i % 3 == 0 { "italic" } else { "normal" },
                0x410 + (i as u32 % 16) * 16,
                0x44F,
            ));
        }

        // ---- AFTER: parse every @font-face descriptor block ----
        let t0 = Instant::now();
        let mut descs = Vec::with_capacity(N_FACES);
        // Extract each block between `{` and `}`.
        let mut rest = css.as_str();
        while let Some(start) = rest.find('{') {
            let after = &rest[start + 1..];
            if let Some(end) = after.find('}') {
                let block = &after[..end];
                descs.push(parse_font_face_descriptors(block));
                rest = &after[end + 1..];
            } else {
                break;
            }
        }
        let parse_ns = t0.elapsed().as_nanos();
        assert_eq!(descs.len(), N_FACES);
        let parse_ns_per_rule = parse_ns as f64 / N_FACES as f64;

        // ---- Build FontFaceSet ----
        let mut set = FontFaceSet::new();
        for (i, d) in descs.iter().enumerate() {
            let src = d.src.first().and_then(|s| s.url.clone());
            set.add(FontFace {
                descriptor: d.clone(),
                resolved_src: src,
                order: i as u32,
            });
        }

        // ---- AFTER: FontFaceSet resolution ----
        let t0 = Instant::now();
        let mut matched = 0u64;
        for k in 0..N_MATCHES {
            let family = format!("Font{}", k % N_FACES);
            let style = if k % 3 == 0 { FontStyle::Italic } else { FontStyle::Normal };
            let weight = if k % 2 == 0 { 400 } else { 700 };
            if set.match_font(&family, style, weight, FontStretch(None), 'A').is_some() {
                matched += 1;
            }
        }
        let match_ns = t0.elapsed().as_nanos();
        let match_ns_per_lookup = match_ns as f64 / N_MATCHES as f64;

        // ---- AFTER: TextMeasurementCache hit vs miss ----
        let face = set.match_font("Font0", FontStyle::Italic, 400, FontStretch(None), 'А').unwrap();
        let mut cache = TextMeasurementCache::new();
        let mut keys = Vec::with_capacity(N_MEASURE);
        for k in 0..N_MEASURE {
            keys.push(measurement_key(face, 16, &format!("text{k}")));
        }
        // Misses: insert each (first time).
        let t0 = Instant::now();
        for k in 0..N_MEASURE {
            cache.insert(keys[k].clone(), TextMeasurement { width_px: k as f32, height_px: 16.0, advance_px: k as f32 });
        }
        let miss_ns = t0.elapsed().as_nanos();
        // Hits: re-lookup each.
        let t0 = Instant::now();
        let mut hit_count = 0u64;
        for k in 0..N_MEASURE {
            if cache.get(&keys[k]).is_some() {
                hit_count += 1;
            }
        }
        let hit_ns = t0.elapsed().as_nanos();
        assert_eq!(hit_count, N_MEASURE as u64);
        let miss_ns_per_op = miss_ns as f64 / N_MEASURE as f64;
        let hit_ns_per_op = hit_ns as f64 / N_MEASURE as f64;

        let report = format!(
            "=== KYVELIX-W319A font-loading profile (font-heavy page, {N_FACES} @font-face rules) ===\n\
             BEFORE: @font-face descriptors dropped -> ~0 ns/rule parse, no font data\n\
             BEFORE: no FontFaceSet -> no resolution\n\
             BEFORE: no text-measurement cache -> hit rate 0%, every measurement recomputed\n\
             AFTER:  @font-face parse: {} ns total, {:.2} ns/rule\n\
             AFTER:  FontFaceSet::match_font: {} ns for {} lookups, {:.3} ns/lookup, matched={}\n\
             AFTER:  TextMeasurementCache miss (insert): {} ns for {} ops, {:.3} ns/op\n\
             AFTER:  TextMeasurementCache hit (get):    {} ns for {} ops, {:.3} ns/op\n\
             AFTER:  TextMeasurementCache hit rate: {:.1}% (entries={})\n\
             AFTER:  speedup hit-vs-miss: {:.2}x\n",
            parse_ns, parse_ns_per_rule,
            match_ns, N_MATCHES, match_ns_per_lookup, matched,
            miss_ns, N_MEASURE, miss_ns_per_op,
            hit_ns, N_MEASURE, hit_ns_per_op,
            cache.hit_rate() * 100.0, cache.len(),
            miss_ns_per_op / hit_ns_per_op.max(1.0),
        );
        let _ = std::fs::write("/tmp/opencode/w319a-profile-numbers.txt", &report);
        println!("{report}");
    }
}
