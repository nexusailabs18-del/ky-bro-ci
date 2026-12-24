//! KYVELIX-W409A: scrape-mode stub geometry (no CSS cascade, no layout pass).
//!
//! The scraping/extraction path must not run paint or CSS layout. JS geometry
//! probes (`offsetWidth`, `offsetHeight`, `getBoundingClientRect`, …) are still
//! answered with lightweight, deterministic, persona-consistent numbers:
//!
//! * viewport defaults to 1024×768 (configurable per call / via env);
//! * visible element boxes get plausible non-zero inline/block/replaced sizes
//!   in DOM order (node id is the flow-order proxy);
//! * `display: none` (from the inline `style` attribute / `hidden` attribute /
//!   `<input type=hidden>` only — **no stylesheet parsing**) yields a zero box
//!   with a null offsetParent;
//! * `visibility: hidden` keeps its box (it still occupies layout).
//!
//! Every value is a pure function of `(Document snapshot, NodeId, viewport,
//! persona seed)` — no clock, no randomness, no JS-engine state — so repeated
//! calls and QuickJS/JSC hosts observe identical rects. The provider is O(1)
//! per node for the direct API ([`stub_geometry_for_node`]); the tree adapter
//! ([`stub_box_tree_with_config`]) exists so the legacy `layout_with_viewport`
//! / `offset_geometry_for_node` caller chain keeps working when the mode gate
//! is on.
//!
//! Gate: `KYVELIX_SCRAPE_STUB_GEOMETRY=1` (or [`LayoutMode::StubGeometry`]).
//! Default is [`LayoutMode::FullCompat`] — the exact W403A layout path is
//! untouched.
//!
//! W415A: per-node results are cached in [`StubGeometryCache`] (thread-local
//! for the free functions) keyed by document/config/attribute/structural
//! stamps, so the hot path is O(1) per node and worst case O(depth) for
//! ancestor visibility/offsetParent only. The cdp hook should call
//! [`stub_geometry_for_node_fast`] / [`stub_geometry_batch`] with the active
//! persona's viewport + seed: when fp is not linkable (it dev-depends on
//! layout here), read them via `fp::scrape::active_scrape_viewport()` or
//! `fp::registry::global_registry().lock().sync_scrape_env()` and pass
//! `ScrapeViewport::layout_values()` (inner_width, inner_height, seed); fp
//! also publishes the same values into the `KYVELIX_SCRAPE_*` env vars
//! consumed by [`StubGeometryConfig::from_env`]. The legacy tree adapter is
//! cached behind a compact document-state fingerprint.

use dom::document::Document;
use dom::node::{Node, NodeId};
use dom::soa::NodeType;
use dom::ElementData;
use smallvec::SmallVec;
use std::cell::RefCell;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, OnceLock};

use crate::{BoxMeta, BoxTree, Display, LayoutBox, OffsetGeom, Position, Rect, WritingMode};

/// Env gate for stub geometry. `1`/`true`/`yes`/`on` enables scrape mode.
pub const ENV_STUB_GEOMETRY: &str = "KYVELIX_SCRAPE_STUB_GEOMETRY";
/// Optional viewport width override (px) for the stub provider.
pub const ENV_VIEWPORT_WIDTH: &str = "KYVELIX_SCRAPE_VIEWPORT_WIDTH";
/// Optional viewport height override (px) for the stub provider.
pub const ENV_VIEWPORT_HEIGHT: &str = "KYVELIX_SCRAPE_VIEWPORT_HEIGHT";
/// Optional persona seed (decimal or `0x` hex) mixed into deterministic sizes.
pub const ENV_PERSONA_SEED: &str = "KYVELIX_SCRAPE_PERSONA_SEED";
/// W542A: single packed `(width,height,seed)` snapshot (`"w,h,0xseed"`).
///
/// Preferred over the three legacy vars so a layout reader takes one atomic env
/// snapshot and can never observe a torn width/height/seed triple while a
/// concurrent fp publication updates the legacy vars.
pub const ENV_VIEWPORT_SPEC: &str = "KYVELIX_SCRAPE_VIEWPORT_SPEC";

/// Default scrape viewport width (CSS px).
pub const DEFAULT_VIEWPORT_WIDTH: f32 = 1024.0;
/// Default scrape viewport height (CSS px).
pub const DEFAULT_VIEWPORT_HEIGHT: f32 = 768.0;
/// Default browser body margin used by the stub flow model.
pub const BODY_MARGIN: f32 = 8.0;
/// Default line box height for inline boxes.
const INLINE_HEIGHT: f32 = 18.0;
/// Default font advance used for the inline-size heuristic.
const CHAR_WIDTH: f32 = 8.0;

const GOLDEN_RATIO: u64 = 0x9e37_79b9_7f4a_7c15;

/// Geometry mode for the layout crate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LayoutMode {
    /// Exact CSS cascade + layout (W403A flex/grid dispatch included).
    #[default]
    FullCompat,
    /// Scrape mode: deterministic stub rects, no cascade, no layout pass.
    StubGeometry,
}

const MODE_FOLLOW_ENV: u8 = 0;
const MODE_FORCE_FULL: u8 = 1;
const MODE_FORCE_STUB: u8 = 2;
static MODE_OVERRIDE: AtomicU8 = AtomicU8::new(MODE_FOLLOW_ENV);

/// W561A: set an explicit process-level layout-mode override (atomic, never
/// touches process env). `None` restores the cold env snapshot.
///
/// Default is `None` (cold env read once via `OnceLock`); tests and embedded
/// callers that need to switch modes without mutating process env use this.
pub fn set_stub_mode_override(mode: Option<LayoutMode>) {
    let v = match mode {
        None => MODE_FOLLOW_ENV,
        Some(LayoutMode::FullCompat) => MODE_FORCE_FULL,
        Some(LayoutMode::StubGeometry) => MODE_FORCE_STUB,
    };
    MODE_OVERRIDE.store(v, Ordering::Release);
}

/// Current explicit layout-mode override, if any.
pub fn stub_mode_override() -> Option<LayoutMode> {
    match MODE_OVERRIDE.load(Ordering::Acquire) {
        MODE_FORCE_FULL => Some(LayoutMode::FullCompat),
        MODE_FORCE_STUB => Some(LayoutMode::StubGeometry),
        _ => None,
    }
}

impl LayoutMode {
    /// Read the layout mode: explicit atomic override if set, else the cold
    /// `KYVELIX_SCRAPE_STUB_GEOMETRY` snapshot read ONCE via `OnceLock`.
    ///
    /// W561A: no per-call `getenv` on the hot path; process env is cold config.
    pub fn from_env() -> Self {
        match MODE_OVERRIDE.load(Ordering::Acquire) {
            MODE_FORCE_FULL => Self::FullCompat,
            MODE_FORCE_STUB => Self::StubGeometry,
            _ => cold_env().mode,
        }
    }

    /// Raw env parse (uncached) for tests / explicit cold-config reloads.
    pub fn from_env_uncached() -> Self {
        parse_mode_env()
    }

    /// True when this mode answers geometry with stubs.
    #[inline]
    pub const fn is_stub(self) -> bool {
        matches!(self, Self::StubGeometry)
    }
}

/// True when stub geometry mode is active (override or cold env snapshot).
#[inline]
pub fn stub_mode_active() -> bool {
    LayoutMode::from_env().is_stub()
}

/// Configuration for the deterministic stub-geometry provider.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StubGeometryConfig {
    pub viewport_width: f32,
    pub viewport_height: f32,
    pub persona_seed: u64,
}

impl Default for StubGeometry {
    fn default() -> Self {
        Self {
            rect: Rect::default(),
            geom: OffsetGeom {
                offset_parent: None,
                offset_parent_node: None,
                offset_left: 0.0,
                offset_top: 0.0,
                offset_width: 0.0,
                offset_height: 0.0,
                client_left: 0.0,
                client_top: 0.0,
                client_width: 0.0,
                client_height: 0.0,
                scroll_width: 0.0,
                scroll_height: 0.0,
            },
            display_none: false,
            visibility_hidden: false,
            display: Display::default(),
            viewport_width: 0.0,
            viewport_height: 0.0,
            persona_seed: 0,
        }
    }
}

impl Default for StubGeometryConfig {
    fn default() -> Self {
        Self {
            viewport_width: DEFAULT_VIEWPORT_WIDTH,
            viewport_height: DEFAULT_VIEWPORT_HEIGHT,
            persona_seed: 0,
        }
    }
}

impl StubGeometryConfig {
    /// Cold viewport/persona snapshot from env, read ONCE via `OnceLock`
    /// (W561A: no per-call `getenv` on the hot path and no concurrent env
    /// mutation from fp publication).
    ///
    /// W542A packed-spec contract for cold config: prefers the single
    /// `KYVELIX_SCRAPE_VIEWPORT_SPEC` snapshot (`"width,height,0xseed"`) when
    /// present, falling back to the three legacy individual env vars when
    /// absent/malformed, then defaults (1024×768 / seed 0).
    pub fn from_env() -> Self {
        cold_env().config
    }

    /// Raw env parse (uncached) preserving W542A packed-spec precedence.
    /// For tests and explicit cold-config reloads; hot callers should pass a
    /// `StubGeometryConfig` explicitly.
    pub fn from_env_uncached() -> Self {
        parse_viewport_env()
    }

    /// Set the viewport; non-positive/non-finite values fall back to defaults.
    pub fn with_viewport(mut self, width: f32, height: f32) -> Self {
        let (w, h) = effective_viewport(width, height);
        self.viewport_width = w;
        self.viewport_height = h;
        self
    }

    /// Effective viewport (always finite and positive).
    #[inline]
    pub fn effective_viewport(&self) -> (f32, f32) {
        effective_viewport(self.viewport_width, self.viewport_height)
    }
}

/// Resolve a caller viewport to finite, positive dimensions (defaults 1024×768).
pub fn effective_viewport(width: f32, height: f32) -> (f32, f32) {
    let w = if width.is_finite() && width > 0.0 { width } else { DEFAULT_VIEWPORT_WIDTH };
    let h = if height.is_finite() && height > 0.0 { height } else { DEFAULT_VIEWPORT_HEIGHT };
    (w, h)
}

/// Lens up to 1e6 and finite; invalid falls back.
fn nice_dimension(v: f32, fallback: f32) -> f32 {
    if v.is_finite() && v > 0.0 {
        v.min(1_000_000.0)
    } else {
        fallback
    }
}

/// One stub answer for a DOM element.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StubGeometry {
    /// `getBoundingClientRect` border box (zero for `display: none`).
    pub rect: Rect,
    /// CSSOM View offset/client/scroll geometry. `offset_parent_node` is the
    /// authoritative offsetParent mirror; `offset_parent` (a box index in the
    /// exact engine) is `None` on the direct path.
    pub geom: OffsetGeom,
    /// True when the inline style/UA tag says `display: none`.
    pub display_none: bool,
    /// True when inline style says `visibility: hidden|collapse`.
    pub visibility_hidden: bool,
    /// Layout display kind used for this element.
    pub display: Display,
    pub viewport_width: f32,
    pub viewport_height: f32,
    pub persona_seed: u64,
}

// ---------------------------------------------------------------------------
// Hashes / env parsing
// ---------------------------------------------------------------------------

#[inline]
fn mix64(mut x: u64) -> u64 {
    x ^= x >> 30;
    x = x.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x ^= x >> 27;
    x = x.wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

#[inline]
fn node_hash(seed: u64, id: u64) -> u64 {
    mix64(seed ^ id.wrapping_mul(GOLDEN_RATIO))
}

fn parse_f32_value(raw: &str) -> Option<f32> {
    let v = raw.trim().parse::<f32>().ok()?;
    if v.is_finite() && v > 0.0 {
        Some(v)
    } else {
        None
    }
}

fn env_f32(name: &str) -> Option<f32> {
    parse_f32_value(&std::env::var(name).ok()?)
}

/// W561A: cold process-env snapshot (read once via `OnceLock`).
#[derive(Clone, Copy)]
struct ColdEnv {
    mode: LayoutMode,
    config: StubGeometryConfig,
}

static COLD_ENV: OnceLock<ColdEnv> = OnceLock::new();

fn cold_env() -> &'static ColdEnv {
    COLD_ENV.get_or_init(|| ColdEnv {
        mode: parse_mode_env(),
        config: parse_viewport_env(),
    })
}

fn parse_mode_env() -> LayoutMode {
    match std::env::var(ENV_STUB_GEOMETRY) {
        Ok(v) => {
            let v = v.trim();
            if v == "1"
                || v.eq_ignore_ascii_case("true")
                || v.eq_ignore_ascii_case("yes")
                || v.eq_ignore_ascii_case("on")
            {
                LayoutMode::StubGeometry
            } else {
                LayoutMode::FullCompat
            }
        }
        Err(_) => LayoutMode::FullCompat,
    }
}

fn parse_viewport_env() -> StubGeometryConfig {
    let mut cfg = StubGeometryConfig::default();
    if let Ok(raw) = std::env::var(ENV_VIEWPORT_SPEC) {
        if let Some((w, h, seed)) = parse_viewport_spec(&raw) {
            cfg.viewport_width = w;
            cfg.viewport_height = h;
            cfg.persona_seed = seed;
            return cfg;
        }
    }
    if let Some(v) = env_f32(ENV_VIEWPORT_WIDTH) {
        cfg.viewport_width = v;
    }
    if let Some(v) = env_f32(ENV_VIEWPORT_HEIGHT) {
        cfg.viewport_height = v;
    }
    if let Some(seed) = std::env::var(ENV_PERSONA_SEED).ok().and_then(|s| parse_seed(&s)) {
        cfg.persona_seed = seed;
    }
    cfg
}

/// Parse the W542A packed snapshot `"width,height,seed"` (width/height finite
/// positive f32, seed decimal or `0x` hex). Exactly three comma-separated
/// fields; anything else returns `None` (caller falls back to legacy vars).
fn parse_viewport_spec(raw: &str) -> Option<(f32, f32, u64)> {
    let mut parts = raw.split(',');
    let w = parse_f32_value(parts.next()?)?;
    let h = parse_f32_value(parts.next()?)?;
    let seed = parse_seed(parts.next()?)?;
    if parts.next().is_some() {
        return None;
    }
    Some((w, h, seed))
}

fn parse_seed(raw: &str) -> Option<u64> {
    let s = raw.trim();
    if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        u64::from_str_radix(hex, 16).ok()
    } else {
        s.parse::<u64>().ok()
    }
}

// ---------------------------------------------------------------------------
// Inline style (the ONLY CSS the stub provider reads)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, Default)]
struct InlineDecls<'a> {
    display: Option<&'a str>,
    visibility: Option<&'a str>,
    position: Option<&'a str>,
    width: Option<&'a str>,
    height: Option<&'a str>,
    left: Option<&'a str>,
    top: Option<&'a str>,
    right: Option<&'a str>,
    bottom: Option<&'a str>,
}

fn parse_inline_style(text: &str) -> InlineDecls<'_> {
    let mut d = InlineDecls::default();
    if text.is_empty() {
        return d;
    }
    for decl in text.split(';') {
        let Some((name, value)) = decl.split_once(':') else { continue };
        let name = name.trim();
        let value = value.trim();
        if value.is_empty() {
            continue;
        }
        let value = value.split("!important").next().unwrap_or(value).trim();
        if name.eq_ignore_ascii_case("display") {
            d.display = Some(value);
        } else if name.eq_ignore_ascii_case("visibility") {
            d.visibility = Some(value);
        } else if name.eq_ignore_ascii_case("position") {
            d.position = Some(value);
        } else if name.eq_ignore_ascii_case("width") {
            d.width = Some(value);
        } else if name.eq_ignore_ascii_case("height") {
            d.height = Some(value);
        } else if name.eq_ignore_ascii_case("left") {
            d.left = Some(value);
        } else if name.eq_ignore_ascii_case("top") {
            d.top = Some(value);
        } else if name.eq_ignore_ascii_case("right") {
            d.right = Some(value);
        } else if name.eq_ignore_ascii_case("bottom") {
            d.bottom = Some(value);
        }
    }
    d
}

/// Parse a CSS length for the stub model, preserving sign. Returns `None`
/// for `auto`/invalid. W436A: negative `left`/`top`/`right`/`bottom` offsets
/// (off-screen honeypots) must survive; box dimensions use [`parse_len`]
/// which clamps negatives to zero.
fn parse_css_len(raw: &str, basis: f32, vw: f32, vh: f32) -> Option<f32> {
    let s = raw.trim();
    if s.is_empty() || s.eq_ignore_ascii_case("auto") || s.eq_ignore_ascii_case("none") {
        return None;
    }
    // Longest suffixes first.
    let lower = s.to_ascii_lowercase();
    let (num, unit) = if let Some(p) = lower.strip_suffix("vmin") {
        (p, "vmin")
    } else if let Some(p) = lower.strip_suffix("vmax") {
        (p, "vmax")
    } else if let Some(p) = lower.strip_suffix("rem") {
        (p, "rem")
    } else if let Some(p) = lower.strip_suffix("px") {
        (p, "px")
    } else if let Some(p) = lower.strip_suffix("vw") {
        (p, "vw")
    } else if let Some(p) = lower.strip_suffix("vh") {
        (p, "vh")
    } else if let Some(p) = lower.strip_suffix('v') {
        // `vi`/`vb` rarely appear inline; treat as viewport axis.
        (p, if lower.ends_with("vi") { "vw" } else { "vh" })
    } else if let Some(p) = lower.strip_suffix("em") {
        (p, "em")
    } else if let Some(p) = lower.strip_suffix('%') {
        (p, "%")
    } else if let Some(p) = lower.strip_suffix("pt") {
        (p, "pt")
    } else {
        (lower.as_str(), "px")
    };
    let n = num.trim().parse::<f32>().ok()?;
    if !n.is_finite() {
        return None;
    }
    let value = match unit {
        "px" => n,
        "%" => n / 100.0 * basis,
        "em" | "rem" => n * 16.0,
        "pt" => n * 4.0 / 3.0,
        "vw" => n / 100.0 * vw,
        "vh" => n / 100.0 * vh,
        "vmin" => n / 100.0 * vw.min(vh),
        "vmax" => n / 100.0 * vw.max(vh),
        _ => n,
    };
    if value.is_finite() {
        Some(value)
    } else {
        None
    }
}

/// Parse a CSS length clamped to non-negative (width/height/percent bases).
#[inline]
fn parse_len(raw: &str, basis: f32, vw: f32, vh: f32) -> Option<f32> {
    parse_css_len(raw, basis, vw, vh).map(|v| v.max(0.0))
}

// ---------------------------------------------------------------------------
// UA defaults (no stylesheet parsing)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BoxKind {
    None,
    Block,
    Inline,
    InlineBlock,
    Replaced,
}

fn tag_is(tag: &str, names: &[&str]) -> bool {
    names.iter().any(|n| tag.eq_ignore_ascii_case(n))
}

fn ua_kind(tag: &str) -> BoxKind {
    if tag_is(
        tag,
        &["head", "title", "meta", "link", "style", "script", "template", "base", "noscript"],
    ) {
        return BoxKind::None;
    }
    if tag_is(
        tag,
        &[
            "img", "input", "textarea", "select", "button", "canvas", "video", "audio", "iframe",
            "embed", "object", "svg", "math", "br", "meter", "progress",
        ],
    ) {
        return BoxKind::Replaced;
    }
    if tag_is(
        tag,
        &[
            "a", "abbr", "b", "bdi", "bdo", "cite", "code", "data", "dfn", "em", "i", "kbd",
            "mark", "q", "rp", "rt", "ruby", "s", "samp", "small", "span", "strong", "sub", "sup",
            "time", "u", "var", "wbr", "label", "legend", "output",
        ],
    ) {
        return BoxKind::Inline;
    }
    if tag_is(
        tag,
        &[
            "html", "body", "address", "article", "aside", "blockquote", "body", "center", "dd",
            "details", "dialog", "dir", "div", "dl", "dt", "fieldset", "figcaption", "figure",
            "footer", "form", "h1", "h2", "h3", "h4", "h5", "h6", "header", "hgroup", "hr", "li",
            "main", "menu", "nav", "ol", "p", "pre", "section", "summary", "table", "tbody",
            "td", "tfoot", "th", "thead", "tr", "ul",
        ],
    ) {
        return BoxKind::Block;
    }
    // Custom/unknown elements are inline by default in HTML.
    BoxKind::Inline
}

fn classify(node: &Node, tag: &str, decls: &InlineDecls<'_>) -> BoxKind {
    if node.has_attr("hidden") {
        return BoxKind::None;
    }
    if tag.eq_ignore_ascii_case("input")
        && node.get_attr("type").is_some_and(|t| t.trim().eq_ignore_ascii_case("hidden"))
    {
        return BoxKind::None;
    }
    if let Some(v) = decls.display {
        let v = v.trim();
        if v.eq_ignore_ascii_case("none") {
            return BoxKind::None;
        }
        if v.eq_ignore_ascii_case("inline") {
            return BoxKind::Inline;
        }
        if v.eq_ignore_ascii_case("inline-block")
            || v.eq_ignore_ascii_case("inline-flex")
            || v.eq_ignore_ascii_case("inline-grid")
            || v.eq_ignore_ascii_case("inline-table")
        {
            return BoxKind::InlineBlock;
        }
        if v.eq_ignore_ascii_case("contents") {
            return BoxKind::Inline;
        }
        // block/flex/grid/table/table-cell/table-row/list-item/flow-root…
        return if tag_is(
            tag,
            &[
                "img", "input", "textarea", "select", "button", "canvas", "video", "audio", "iframe",
                "embed", "object", "svg", "math", "br", "meter", "progress",
            ],
        ) {
            BoxKind::Replaced
        } else {
            BoxKind::Block
        };
    }
    ua_kind(tag)
}

fn is_table_cell_tag(tag: &str) -> bool {
    tag_is(tag, &["td", "th"])
}

fn position_from_decls(decls: &InlineDecls<'_>) -> Position {
    match decls.position {
        Some(p) => Position::from_computed(p.trim()),
        None => Position::Static,
    }
}

// ---------------------------------------------------------------------------
// Box-size heuristics (deterministic; persona seed perturbs inline widths)
// ---------------------------------------------------------------------------

fn base_block_height(tag: &str, h: u64) -> f32 {
    if tag_is(tag, &["p"]) {
        19.0
    } else if tag_is(tag, &["h1"]) {
        32.0
    } else if tag_is(tag, &["h2"]) {
        26.0
    } else if tag_is(tag, &["h3"]) {
        21.0
    } else if tag_is(tag, &["h4", "h5", "h6"]) {
        19.0
    } else if tag_is(tag, &["li", "dd", "dt"]) {
        18.0
    } else if tag_is(tag, &["tr"]) {
        20.0
    } else if tag_is(tag, &["td", "th"]) {
        20.0
    } else if tag_is(tag, &["hr"]) {
        2.0
    } else if tag_is(tag, &["br"]) {
        0.0
    } else if tag_is(tag, &["html", "body"]) {
        0.0
    } else {
        // div/section/article/line box with a small deterministic variation.
        24.0 + ((h % 5) as f32) * 8.0
    }
}

fn base_inline_width(tag: &str, h: u64) -> f32 {
    if tag_is(tag, &["a"]) {
        48.0 + (h % 14) as f32 * CHAR_WIDTH
    } else if tag_is(tag, &["code", "kbd", "samp", "pre"]) {
        40.0 + (h % 10) as f32 * CHAR_WIDTH
    } else if tag_is(tag, &["strong", "b", "em", "i", "small", "mark", "sub", "sup", "u", "s"]) {
        16.0 + (h % 6) as f32 * CHAR_WIDTH
    } else if tag_is(tag, &["label", "button"]) {
        40.0 + (h % 10) as f32 * CHAR_WIDTH
    } else {
        24.0 + (h % 12) as f32 * CHAR_WIDTH
    }
}

// W436A: text-length + approximate font-metrics sizing for inline boxes.
//
// The stub provider has no layout engine, but an inline box must still look
// plausible: its width follows the collapsed text length times a persona-
// consistent average glyph advance (16px font, ~7.2–8.0px advance), with a
// small per-character width table for narrow/wide/upper/digit glyphs. The
// height stays the 18px line box and grows only when the text wraps past the
// body content width.
const TEXT_ADVANCE_BASE: f32 = 7.2;
const TEXT_ADVANCE_SPAN: f32 = 0.8;
const TEXT_WALK_MAX_NODES: usize = 128;
const TEXT_WALK_MAX_CHARS: usize = 4096;

/// Persona-consistent average glyph advance (CSS px) for a 16px system font.
#[inline]
fn inline_advance(persona_seed: u64) -> f32 {
    let jitter = (mix64(persona_seed ^ 0x494e_4c49_4e45_4d54) % 101) as f32 / 100.0;
    TEXT_ADVANCE_BASE + jitter * TEXT_ADVANCE_SPAN
}

/// Relative glyph width in hundredths of the average advance.
#[inline]
fn glyph_units(c: char) -> u32 {
    match c {
        'i' | 'l' | 'j' | 't' | 'f' | 'r' | '.' | ',' | ';' | ':' | '\'' | '!' | '|' => 55,
        'm' | 'w' | 'M' | 'W' => 130,
        _ if c.is_uppercase() => 115,
        _ if c.is_ascii_digit() => 105,
        _ => 100,
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct TextMetrics {
    /// Collapsed text length (whitespace runs -> one space, trimmed).
    chars: u32,
    /// Sum of glyph widths in hundredths of the average advance.
    units: u32,
    /// Content hash (text mutations invalidate the per-node cache).
    hash: u64,
}

const TEXT_HASH_BASE: u64 = 0xcbf2_9ce4_8422_2325;

/// Fold raw bytes into the text hash in 8-byte chunks (length included).
#[inline]
fn fold_text_bytes(mut h: u64, b: &[u8]) -> u64 {
    h = (h ^ b.len() as u64).wrapping_mul(0x100_0000_01b3);
    let mut i = 0usize;
    while i + 8 <= b.len() {
        let v = u64::from_le_bytes([
            b[i], b[i + 1], b[i + 2], b[i + 3], b[i + 4], b[i + 5], b[i + 6], b[i + 7],
        ]);
        h = (h ^ v).wrapping_mul(0x100_0000_01b3);
        i += 8;
    }
    if i < b.len() {
        let mut v = 0u64;
        let mut shift = 0u32;
        while i < b.len() {
            v |= (b[i] as u64) << shift;
            shift += 8;
            i += 1;
        }
        h = (h ^ v).wrapping_mul(0x100_0000_01b3);
    }
    h
}

/// Fast bounded byte hash of an element's subtree text (used for cache
/// stamps; avoids per-char glyph decoding on every probe).
fn inline_text_hash(doc: &Document, node: NodeId) -> u64 {
    let Some(children) = doc.children(node) else {
        return TEXT_HASH_BASE;
    };
    if children.is_empty() {
        return TEXT_HASH_BASE;
    }
    let mut h = TEXT_HASH_BASE;
    let mut bytes = 0usize;
    // Fast path: the common `<span>text</span>` shape (one text child).
    if children.len() == 1 {
        if let Some(n) = doc.node(children[0]) {
            if let Some(t) = n.data.as_text() {
                let b = t.as_bytes();
                let take = b.len().min(8192);
                return fold_text_bytes(h, &b[..take]);
            }
        }
    }
    let mut stack: SmallVec<[NodeId; 16]> = SmallVec::new();
    for &c in children.iter().rev() {
        stack.push(c);
    }
    let mut visited = 0usize;
    while let Some(cur) = stack.pop() {
        visited += 1;
        if visited > TEXT_WALK_MAX_NODES || bytes >= 8192 {
            break;
        }
        if let Some(n) = doc.node(cur) {
            if let Some(t) = n.data.as_text() {
                let b = t.as_bytes();
                let take = b.len().min(8192 - bytes);
                h = fold_text_bytes(h, &b[..take]);
                bytes += take;
            }
        }
        if let Some(ch) = doc.children(cur) {
            for &c in ch.iter().rev() {
                stack.push(c);
            }
        }
    }
    h
}

/// Bounded O(subtree) walk: collapsed text metrics for an inline element.
fn inline_text_metrics(doc: &Document, node: NodeId) -> TextMetrics {
    let mut m = TextMetrics { hash: 0xcbf2_9ce4_8422_2325, ..Default::default() };
    let mut stack: SmallVec<[NodeId; 16]> = SmallVec::new();
    if let Some(children) = doc.children(node) {
        for &c in children.iter().rev() {
            stack.push(c);
        }
    }
    let mut visited = 0usize;
    let mut started = false;
    let mut pending_space = false;
    while let Some(cur) = stack.pop() {
        visited += 1;
        if visited > TEXT_WALK_MAX_NODES || m.chars as usize >= TEXT_WALK_MAX_CHARS {
            break;
        }
        if let Some(n) = doc.node(cur) {
            if let Some(text) = n.data.as_text() {
                for c in text.chars() {
                    if m.chars as usize >= TEXT_WALK_MAX_CHARS {
                        break;
                    }
                    if c.is_whitespace() {
                        if started {
                            pending_space = true;
                        }
                        continue;
                    }
                    if pending_space {
                        pending_space = false;
                        m.chars += 1;
                        m.units += 55;
                        m.hash = (m.hash ^ 0x20).wrapping_mul(0x100_0000_01b3);
                    }
                    started = true;
                    m.chars += 1;
                    m.units += glyph_units(c);
                    m.hash = (m.hash ^ c as u64).wrapping_mul(0x100_0000_01b3);
                }
            }
        }
        if let Some(children) = doc.children(cur) {
            for &c in children.iter().rev() {
                stack.push(c);
            }
        }
    }
    m
}

/// Fast first-byte dispatch for "inline-ish or unknown tag" (the tags whose
/// stub box may be text-sized). Known block/replaced/none tags return false.
fn is_inline_like_tag(tag: &str) -> bool {
    // Fast paths for the dominant tags (one compare each).
    if tag.eq_ignore_ascii_case("span") || tag.eq_ignore_ascii_case("a") {
        return true;
    }
    if tag.eq_ignore_ascii_case("div")
        || tag.eq_ignore_ascii_case("td")
        || tag.eq_ignore_ascii_case("tr")
        || tag.eq_ignore_ascii_case("body")
        || tag.eq_ignore_ascii_case("html")
    {
        return false;
    }
    match tag.as_bytes().first().map(|b| b.to_ascii_lowercase()) {
        Some(b'a') => !tag_is(tag, &["address", "article", "aside", "audio"]),
        Some(b'b') => !tag_is(tag, &["base", "blockquote", "body", "br", "button"]),
        Some(b'c') => !tag_is(tag, &["canvas", "center"]),
        Some(b'd') => !tag_is(tag, &["dd", "details", "dialog", "dir", "div", "dl", "dt"]),
        Some(b'e') => !tag_is(tag, &["embed"]),
        Some(b'f') => !tag_is(tag, &["fieldset", "figcaption", "figure", "footer", "form"]),
        Some(b'h') => !tag_is(
            tag,
            &["head", "header", "hgroup", "hr", "html", "h1", "h2", "h3", "h4", "h5", "h6"],
        ),
        Some(b'i') => !tag_is(tag, &["iframe", "img", "input"]),
        Some(b'l') => !tag_is(tag, &["li", "link"]),
        Some(b'm') => !tag_is(tag, &["main", "math", "menu", "meta", "meter"]),
        Some(b'n') => !tag_is(tag, &["nav", "noscript"]),
        Some(b'o') => !tag_is(tag, &["object", "ol"]),
        Some(b'p') => !tag_is(tag, &["p", "pre", "progress"]),
        Some(b's') => !tag_is(
            tag,
            &["script", "section", "select", "style", "summary", "svg", "textarea"],
        ),
        Some(b't') => !tag_is(
            tag,
            &["table", "tbody", "td", "template", "tfoot", "th", "thead", "title", "tr"],
        ),
        Some(b'u') => !tag_is(tag, &["ul"]),
        Some(b'v') => !tag_is(tag, &["video"]),
        _ => true,
    }
}

#[inline]
fn style_has_inline_hint(style: &str) -> bool {
    let b = style.as_bytes();
    b.windows(6).any(|w| w.eq_ignore_ascii_case(b"inline"))
}

/// True for elements whose stub box width may depend on text content.
fn text_sized_candidate(elem: &ElementData) -> bool {
    if is_inline_like_tag(&elem.tag_name) {
        return true;
    }
    elem.attrs.iter().any(|a| {
        a.name.as_str().eq_ignore_ascii_case("style") && style_has_inline_hint(&a.value)
    })
}

/// Inline box `(width, height)` from collapsed text and persona font metrics.
/// Returns `None` when the element has no text (caller uses the tag default).
fn text_inline_size(
    m: TextMetrics,
    persona_seed: u64,
    content_basis: f32,
) -> Option<(f32, f32)> {
    if m.chars == 0 || m.units == 0 {
        return None;
    }
    let natural = (m.units as f32 / 100.0) * inline_advance(persona_seed);
    if !natural.is_finite() || natural <= 0.0 {
        return None;
    }
    let basis = content_basis.max(1.0);
    let lines = (natural / basis).ceil().max(1.0);
    let lines = lines.min(4096.0);
    let width = nice_dimension(natural.min(basis), 1.0);
    let height = nice_dimension(INLINE_HEIGHT * lines, INLINE_HEIGHT);
    Some((width, height))
}

fn attr_dim(node: &Node, name: &str) -> Option<f32> {
    let raw = node.get_attr(name)?.trim();
    let raw = raw.strip_suffix("px").unwrap_or(raw);
    let v = raw.parse::<f32>().ok()?;
    if v.is_finite() && v >= 0.0 {
        Some(v)
    } else {
        None
    }
}

fn replaced_size(node: &Node, tag: &str, h: u64) -> (f32, f32) {
    if tag_is(tag, &["img"]) {
        let w = attr_dim(node, "width").unwrap_or(300.0);
        let ht = attr_dim(node, "height").unwrap_or(150.0);
        return (w, ht);
    }
    if tag_is(tag, &["input"]) {
        let ty = node.get_attr("type").unwrap_or("text");
        let ty = ty.trim();
        if ty.eq_ignore_ascii_case("checkbox") || ty.eq_ignore_ascii_case("radio") {
            return (13.0, 13.0);
        }
        if ty.eq_ignore_ascii_case("submit")
            || ty.eq_ignore_ascii_case("button")
            || ty.eq_ignore_ascii_case("reset")
        {
            return (85.0, 21.0);
        }
        if ty.eq_ignore_ascii_case("range") {
            return (129.0, 21.0);
        }
        if ty.eq_ignore_ascii_case("file") {
            return (300.0, 21.0);
        }
        return (169.0, 21.0);
    }
    if tag_is(tag, &["textarea"]) {
        return (180.0, 40.0);
    }
    if tag_is(tag, &["select"]) {
        return (120.0, 21.0);
    }
    if tag_is(tag, &["button"]) {
        return (80.0, 24.0);
    }
    if tag_is(tag, &["audio"]) {
        return (300.0, 54.0);
    }
    if tag_is(tag, &["meter", "progress"]) {
        return (120.0, 16.0);
    }
    if tag_is(tag, &["br"]) {
        return (0.0, INLINE_HEIGHT);
    }
    if tag_is(tag, &["canvas", "video", "iframe", "embed", "object", "svg", "math"]) {
        let w = attr_dim(node, "width").unwrap_or(300.0);
        let ht = attr_dim(node, "height").unwrap_or(150.0);
        return (w, ht);
    }
    let _ = h;
    (300.0, 150.0)
}

fn estimate_document_height(doc: &Document, vh: f32) -> f32 {
    let nodes = doc.arena.len();
    let est = 200.0 + nodes as f32 * 4.0;
    est.max(vh).max(1.0)
}

// ---------------------------------------------------------------------------
// Pure box computation
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, Default)]
struct BoxStub {
    rect: Rect,
    display: Display,
    position: Position,
    /// W472A: packed flags — bit0 display_none, bit1 visibility_hidden,
    /// bit2 fixed. Keeps `BoxStub` at 20 B (was 24 B).
    flags: u8,
}

impl BoxStub {
    const DISPLAY_NONE: u8 = 1 << 0;
    const VISIBILITY_HIDDEN: u8 = 1 << 1;
    const FIXED: u8 = 1 << 2;
    #[inline]
    fn display_none(&self) -> bool { self.flags & Self::DISPLAY_NONE != 0 }
    #[inline]
    fn visibility_hidden(&self) -> bool { self.flags & Self::VISIBILITY_HIDDEN != 0 }
    #[inline]
    fn fixed(&self) -> bool { self.flags & Self::FIXED != 0 }
}

/// W415A: per-node own-box state (independent of ancestor visibility /
/// offsetParent). Cached per node and keyed by [`compute_own_stamp`].
/// W472A: packed flags + `stamp == 0` invalid sentinel → 32 B (was 40 B).
#[derive(Debug, Clone, Copy, Default)]
struct OwnBox {
    stamp: u64,
    bs: BoxStub,
    /// bit0 positioned, bit1 table_cell, bit2 is_body, bit3 is_root,
    /// bit4 text_sized.
    flags: u8,
}

impl OwnBox {
    const POSITIONED: u8 = 1 << 0;
    const TABLE_CELL: u8 = 1 << 1;
    const IS_BODY: u8 = 1 << 2;
    const IS_ROOT: u8 = 1 << 3;
    const TEXT_SIZED: u8 = 1 << 4;
    #[inline]
    fn positioned(&self) -> bool { self.flags & Self::POSITIONED != 0 }
    #[inline]
    fn table_cell(&self) -> bool { self.flags & Self::TABLE_CELL != 0 }
    #[inline]
    fn is_body(&self) -> bool { self.flags & Self::IS_BODY != 0 }
    #[inline]
    fn is_root(&self) -> bool { self.flags & Self::IS_ROOT != 0 }
    #[inline]
    fn text_sized(&self) -> bool { self.flags & Self::TEXT_SIZED != 0 }
    #[inline]
    fn set_text_sized(&mut self, v: bool) {
        if v { self.flags |= Self::TEXT_SIZED; } else { self.flags &= !Self::TEXT_SIZED; }
    }
}

/// W415A: compute a node's own stub box from its tag, inline style and
/// attributes only. Ancestor `display:none` pruning and offsetParent
/// resolution are layered on in [`StubGeometryCache::geometry_for_node`]
/// (O(depth), using the per-node cache for ancestors too).
///
/// Uses the W410A DOM inline-visibility cache (`Document::inline_visibility`)
/// for `display:none` / `visibility:hidden` so attribute writes invalidate
/// through `attr_epoch`/`style_version` without reparsing stylesheets.
fn compute_own_box(
    doc: &Document,
    node: NodeId,
    n: &Node,
    cfg: &StubGeometryConfig,
    doc_h: f32,
    root: Option<NodeId>,
    body: Option<NodeId>,
) -> OwnBox {
    let (vw, vh) = cfg.effective_viewport();
    let style_attr = n.get_attr("style").unwrap_or("");
    let decls = parse_inline_style(style_attr);
    let tag = n.tag_name().unwrap_or("");
    let vis = doc.inline_visibility(node);
    let mut kind = classify(n, tag, &decls);
    if vis.display_none {
        kind = BoxKind::None;
    }
    // Detached elements and descendants of inline `display: none` boxes have
    // no layout box (offsetWidth === 0, offsetParent === null). The document
    // element itself is document-level (its CONNECTED flag is not set by the
    // parser's document_children path), so exempt it.
    let detached = !doc.is_connected(node) && root != Some(node);
    if detached {
        kind = BoxKind::None;
    }
    let visibility_hidden = vis.visibility_hidden;
    let position = position_from_decls(&decls);
    let fixed = position == Position::Fixed;
    let positioned = position.is_positioned();
    let table_cell = is_table_cell_tag(tag);
    let is_body = body == Some(node);
    let is_root = root == Some(node);

    if kind == BoxKind::None {
        let mut flags = 0u8;
        if positioned { flags |= OwnBox::POSITIONED; }
        if table_cell { flags |= OwnBox::TABLE_CELL; }
        if is_body { flags |= OwnBox::IS_BODY; }
        if is_root { flags |= OwnBox::IS_ROOT; }
        let mut bs_flags = BoxStub::DISPLAY_NONE;
        if visibility_hidden { bs_flags |= BoxStub::VISIBILITY_HIDDEN; }
        if fixed { bs_flags |= BoxStub::FIXED; }
        return OwnBox {
            stamp: 0,
            bs: BoxStub {
                rect: Rect::default(),
                display: Display::None,
                position,
                flags: bs_flags,
            },
            flags,
        };
    }

    let len = doc.arena.len().max(1) as f64;
    let id = node.as_u32() as u64;
    let h = node_hash(cfg.persona_seed, id);
    let span = (doc_h - 2.0 * BODY_MARGIN).max(1.0);
    let flow_y = BODY_MARGIN + ((id as f64 / len) as f32 * span).min(span - 1.0);

    let display = match kind {
        BoxKind::None => Display::None,
        BoxKind::Block => Display::Block,
        BoxKind::Inline => Display::Inline,
        BoxKind::InlineBlock | BoxKind::Replaced => Display::InlineBlock,
    };

    let mut rect = if is_root {
        Rect { x: 0.0, y: 0.0, width: vw, height: doc_h }
    } else if is_body {
        Rect {
            x: BODY_MARGIN,
            y: BODY_MARGIN,
            width: nice_dimension(vw - 2.0 * BODY_MARGIN, 1.0),
            height: nice_dimension(doc_h - 2.0 * BODY_MARGIN, 1.0),
        }
    } else {
        match kind {
            BoxKind::Block => {
                let content_basis = (vw - 2.0 * BODY_MARGIN).max(1.0);
                let width_decl = decls.width.and_then(|w| parse_len(w, content_basis, vw, vh));
                let height_decl = decls.height.and_then(|ht| parse_len(ht, doc_h, vw, vh));
                let width = nice_dimension(width_decl.unwrap_or(content_basis), content_basis);
                let height = nice_dimension(height_decl.unwrap_or_else(|| base_block_height(tag, h)), 1.0);
                let y = flow_y.min((doc_h - height - BODY_MARGIN).max(BODY_MARGIN));
                Rect { x: BODY_MARGIN, y, width, height }
            }
            BoxKind::Inline => {
                let content_basis = (vw - 2.0 * BODY_MARGIN).max(1.0);
                let metrics = inline_text_metrics(doc, node);
                let (width, height) = text_inline_size(metrics, cfg.persona_seed, content_basis)
                    .unwrap_or((nice_dimension(base_inline_width(tag, h), 1.0), INLINE_HEIGHT));
                let x = BODY_MARGIN
                    + (h % (content_basis as u64).max(1)) as f32;
                let x = x.min((vw - width).max(BODY_MARGIN));
                let y = flow_y.min((doc_h - height - BODY_MARGIN).max(BODY_MARGIN));
                Rect { x, y, width, height }
            }
            BoxKind::InlineBlock => {
                let content_basis = (vw - 2.0 * BODY_MARGIN).max(1.0);
                let width_decl = decls.width.and_then(|w| parse_len(w, vw, vw, vh));
                let height_decl = decls.height.and_then(|ht| parse_len(ht, vh, vw, vh));
                let metrics = inline_text_metrics(doc, node);
                let text_size = text_inline_size(metrics, cfg.persona_seed, content_basis);
                let width = nice_dimension(
                    width_decl.unwrap_or_else(|| {
                        text_size
                            .map(|(w, _)| w)
                            .unwrap_or(96.0 + (h % 8) as f32 * 12.0)
                    }),
                    1.0,
                );
                let height = nice_dimension(
                    height_decl
                        .or_else(|| text_size.map(|(_, ht)| ht))
                        .unwrap_or(24.0),
                    1.0,
                );
                let x = BODY_MARGIN
                    + (h % (content_basis as u64).max(1)) as f32;
                let x = x.min((vw - width).max(BODY_MARGIN));
                let y = flow_y.min((doc_h - height - BODY_MARGIN).max(BODY_MARGIN));
                Rect { x, y, width, height }
            }
            BoxKind::Replaced => {
                let (base_w, base_h) = replaced_size(n, tag, h);
                let width_decl = decls.width.and_then(|w| parse_len(w, vw, vw, vh));
                let height_decl = decls.height.and_then(|ht| parse_len(ht, vh, vw, vh));
                let width = nice_dimension(width_decl.unwrap_or(base_w), 1.0);
                let height = nice_dimension(height_decl.unwrap_or(base_h), 1.0);
                let x = BODY_MARGIN
                    + (h % ((vw - 2.0 * BODY_MARGIN).max(1.0) as u64).max(1)) as f32;
                let x = x.min((vw - width).max(BODY_MARGIN));
                let y = flow_y.min((doc_h - height - BODY_MARGIN).max(BODY_MARGIN));
                Rect { x, y, width, height }
            }
            BoxKind::None => Rect::default(),
        }
    };

    // Absolute/fixed inline left/top/right/bottom override the flow position.
    // W436A: offsets are signed — `left:-9999px; top:-9999px` off-screen
    // honeypots must land at x/y = -9999 (not clamped to 0). `right`/`bottom`
    // resolve against the viewport (initial containing block) when the
    // opposite edge is `auto`; negative values push the box past the edge.
    if position.is_positioned() {
        let left = decls.left.and_then(|v| parse_css_len(v, vw, vw, vh));
        let right = decls.right.and_then(|v| parse_css_len(v, vw, vw, vh));
        if let Some(left) = left.filter(|v| v.is_finite()) {
            rect.x = left;
        } else if let Some(right) = right.filter(|v| v.is_finite()) {
            rect.x = vw - rect.width - right;
        }
        let top = decls.top.and_then(|v| parse_css_len(v, vh, vw, vh));
        let bottom = decls.bottom.and_then(|v| parse_css_len(v, vh, vw, vh));
        if let Some(top) = top.filter(|v| v.is_finite()) {
            rect.y = top;
        } else if let Some(bottom) = bottom.filter(|v| v.is_finite()) {
            rect.y = vh - rect.height - bottom;
        }
    }

    // Non-zero invariant for visible boxes (explicit zero clamps to 1px).
    if rect.width < 1.0 && !tag_is(tag, &["br"]) {
        rect.width = 1.0;
    }
    if rect.height < 1.0 && !tag_is(tag, &["br"]) {
        rect.height = 1.0;
    }

    let mut flags = 0u8;
    if positioned { flags |= OwnBox::POSITIONED; }
    if table_cell { flags |= OwnBox::TABLE_CELL; }
    if is_body { flags |= OwnBox::IS_BODY; }
    if is_root { flags |= OwnBox::IS_ROOT; }
    let mut bs_flags = 0u8;
    if visibility_hidden { bs_flags |= BoxStub::VISIBILITY_HIDDEN; }
    if fixed { bs_flags |= BoxStub::FIXED; }
    OwnBox {
        stamp: 0,
        bs: BoxStub { rect, display, position, flags: bs_flags },
        flags,
    }
}

// ---------------------------------------------------------------------------
// W415A: lazy per-node cache (O(1) node lookup + O(depth) ancestor walk)
// ---------------------------------------------------------------------------

#[inline(always)]
fn fold(h: u64, v: u64) -> u64 {
    (h ^ v).wrapping_mul(0x0000_0100_0000_01b3)
}

#[inline]
fn hash_bytes(mut h: u64, bytes: &[u8]) -> u64 {
    for &b in bytes {
        h = fold(h, b as u64);
    }
    h
}

/// Stamp of the node-local inputs to a stub box: doc identity/length, config,
/// style version, DOM parent/child-index/connected state, root/body ids, tag
/// and the geometry-relevant attributes (`style`, `hidden`, `type`, `width`,
/// `height`). Any mutation of those changes the stamp, so the per-node cache
/// invalidates automatically (pushed epoch invalidation is also available via
/// [`StubGeometryCache::bump_epoch`]).
fn compute_own_stamp(
    doc: &Document,
    node: NodeId,
    elem: &ElementData,
    cfg: &StubGeometryConfig,
    root: Option<NodeId>,
    body: Option<NodeId>,
    epoch: u64,
) -> u64 {
    let (vw, vh) = cfg.effective_viewport();
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    h = fold(h, doc as *const Document as usize as u64);
    h = fold(h, doc.arena.len() as u64);
    h = fold(h, epoch);
    h = fold(h, vw.to_bits() as u64);
    h = fold(h, vh.to_bits() as u64);
    h = fold(h, cfg.persona_seed);
    h = fold(h, node.as_u32() as u64);
    h = fold(h, doc.style_version(node) as u64);
    let parent = doc.parent(node).map_or(u32::MAX, |p| p.as_u32());
    h = fold(h, parent as u64);
    h = fold(h, doc.arena.child_index(node) as u64);
    h = fold(h, doc.is_connected(node) as u64);
    h = fold(h, root.map_or(u32::MAX, |r| r.as_u32()) as u64);
    h = fold(h, body.map_or(u32::MAX, |b| b.as_u32()) as u64);
    h = hash_bytes(h, elem.tag_name.as_bytes());
    h = fold(h, elem.attrs.len() as u64);
    for a in elem.attrs.iter() {
        let n = a.name.as_str();
        // Length-first dispatch: class/id/etc. are rejected in one compare.
        let tag: u64 = match n.len() {
            4 if n == "type" => 1,
            5 if n == "style" => 2,
            5 if n == "width" => 3,
            6 if n == "hidden" => 4,
            6 if n == "height" => 5,
            _ => 0,
        };
        if tag != 0 {
            h = fold(h, tag);
            h = hash_bytes(h, a.value.as_bytes());
            h = fold(h, a.value.len() as u64);
        }
    }
    h
}

/// O(1) cache key for the materialized stub tree (W506A).
///
/// Replaces the W415A/W436A whole-document `doc_state_hash` walk: the DOM
/// already maintains O(1) mutation counters (`Document::mutation_epoch` for
/// every Document-routed structural/attribute/style/text edit, and
/// `DomStore::mutation_seq` for direct arena writes), so the tree only needs
/// to be rebuilt when one of those counters, the document identity/length,
/// the root/body ids, the config/viewport/seed, or the manual cache epoch
/// actually changes. A warm call is therefore O(1) (Arc clone / borrow)
/// instead of O(N) hash + O(N) clone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TreeKey {
    doc_ptr: usize,
    doc_len: usize,
    epoch: u64,
    mutation_epoch: u32,
    arena_seq: u64,
    root: u32,
    body: u32,
    vw_bits: u32,
    vh_bits: u32,
    seed: u64,
}

#[inline]
fn tree_key(
    doc: &Document,
    cfg: &StubGeometryConfig,
    root: Option<NodeId>,
    body: Option<NodeId>,
    epoch: u64,
) -> TreeKey {
    let (vw, vh) = cfg.effective_viewport();
    TreeKey {
        doc_ptr: doc as *const Document as usize,
        doc_len: doc.arena.len(),
        epoch,
        mutation_epoch: doc.mutation_epoch(),
        arena_seq: doc.arena.mutation_seq(),
        root: root.map_or(u32::MAX, |r| r.as_u32()),
        body: body.map_or(u32::MAX, |b| b.as_u32()),
        vw_bits: vw.to_bits(),
        vh_bits: vh.to_bits(),
        seed: cfg.persona_seed,
    }
}

/// Clone a stub tree without invoking `SmallVec`'s spill checks (stub trees
/// always leave `children` empty; the copy is a straight box-field copy).
fn clone_stub_tree(tree: &BoxTree) -> BoxTree {
    let mut out = BoxTree::default();
    out.node_to_box = tree.node_to_box.clone();
    let n = tree.boxes.len();
    out.boxes.reserve_exact(n);
    for b in &tree.boxes {
        out.boxes.push(LayoutBox {
            node: b.node,
            rect: b.rect,
            display: b.display,
            parent: b.parent,
            children: SmallVec::new(),
            meta: b.meta,
        });
    }
    out
}

#[derive(Debug)]
struct CachedTree {
    key: TreeKey,
    tree: Arc<BoxTree>,
}

#[derive(Debug, Clone, Copy, Default)]
struct NodeEntry {
    /// W472A: `own.stamp == 0` means no cached own box (sentinel instead of
    /// `Option<OwnBox>`); `geom_stamp == 0` means no cached geometry.
    own: OwnBox,
    geom_stamp: u64,
    geom: StubGeometry,
    /// W436A: cached inline-text hash (validated only for text-sized nodes so
    /// block nodes skip the text walk entirely on a cache hit).
    text_hash: u64,
}

#[derive(Clone, Copy)]
struct Chain {
    hidden_anc: bool,
    offset_parent: Option<NodeId>,
    origin: (f32, f32),
    hash: u64,
}

/// Per-document, per-node stub geometry cache (W415A).
///
/// Entries are validated per call against [`compute_own_stamp`] plus the
/// ancestor chain stamp, so DOM/style/attribute/structural mutations
/// invalidate the affected nodes automatically (the next call recomputes).
/// `bump_epoch` forces a full invalidation when a caller has its own signal.
///
/// The single-node entry point is [`Self::geometry_for_node`] (O(1) cached,
/// O(depth) worst case for ancestor `display:none`/offsetParent resolution and
/// never a whole-document walk); [`Self::geometry_batch`] amortizes the cache
/// borrow over a list of nodes.
#[derive(Debug, Default)]
pub struct StubGeometryCache {
    /// Slot -> dense entry index (`u32::MAX` = not cached). 4 bytes per DOM
    /// slot; entries are allocated only for nodes actually queried, so the
    /// first single-node call is O(1) in the number of touched nodes.
    index: Vec<u32>,
    entries: Vec<NodeEntry>,
    tree: Option<CachedTree>,
    doc_ptr: usize,
    doc_len: usize,
    epoch: u64,
}

impl StubGeometryCache {
    /// Fresh empty cache.
    pub fn new() -> Self {
        Self::default()
    }

    /// Current manual epoch (starts at 0).
    #[inline]
    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    /// Number of per-node cache entries currently populated (diagnostics /
    /// tests: a first single-node call populates only the node and its
    /// ancestors, never the whole document).
    #[inline]
    pub fn cached_node_count(&self) -> usize {
        self.entries.len()
    }

    /// True when a materialized tree snapshot is cached for the last document.
    #[inline]
    pub fn has_cached_tree(&self) -> bool {
        self.tree.is_some()
    }

    /// Approximate retained heap bytes for this cache (W583A: used by the
    /// thread-local multi-document LRU to keep memory bounded).
    fn footprint_bytes(&self) -> usize {
        let mut bytes = self.index.capacity() * std::mem::size_of::<u32>()
            + self.entries.capacity() * std::mem::size_of::<NodeEntry>();
        if let Some(ct) = &self.tree {
            bytes += ct.tree.node_to_box.capacity() * std::mem::size_of::<u32>()
                + ct.tree.boxes.capacity() * std::mem::size_of::<LayoutBox>();
        }
        bytes
    }

    /// Force-invalidate every cached node.
    pub fn bump_epoch(&mut self) {
        self.epoch = self.epoch.wrapping_add(1);
        self.clear();
    }

    /// Drop all cached entries (keeps the epoch).
    pub fn clear(&mut self) {
        self.index.clear();
        self.entries.clear();
        self.tree = None;
        self.doc_ptr = 0;
        self.doc_len = 0;
    }

    /// Invalidate one node slot.
    pub fn invalidate_node(&mut self, node: NodeId) {
        self.tree = None;
        let slot = node.as_u32() as usize;
        if let Some(&di) = self.index.get(slot) {
            if di != u32::MAX {
                if let Some(e) = self.entries.get_mut(di as usize) {
                    *e = NodeEntry::default();
                }
            }
        }
    }

    #[inline]
    fn entry(&self, node: NodeId) -> Option<&NodeEntry> {
        let di = *self.index.get(node.as_u32() as usize)?;
        if di == u32::MAX {
            None
        } else {
            self.entries.get(di as usize)
        }
    }

    #[inline]
    fn entry_mut(&mut self, node: NodeId) -> Option<&mut NodeEntry> {
        let di = *self.index.get(node.as_u32() as usize)?;
        if di == u32::MAX {
            None
        } else {
            self.entries.get_mut(di as usize)
        }
    }

    fn prepare(&mut self, doc: &Document) {
        let len = doc.arena.len();
        let ptr = doc as *const Document as usize;
        if self.doc_ptr != ptr {
            // W472A: different document (or address) -> release the previous
            // document's capacity instead of keeping the largest document's
            // index/entries alive in the thread-local cache.
            self.index = vec![u32::MAX; len];
            self.entries = Vec::new();
            self.tree = None;
            self.doc_ptr = ptr;
            self.doc_len = len;
        } else if self.doc_len != len {
            // W545A: same document whose arena length changed (node
            // append/removal). Keep the dense entries and their allocated
            // capacity: every entry is still validated against the fresh
            // `compute_own_stamp` (which folds `doc.arena.len()`), the
            // ancestor chain stamp and the epoch, so no stale entry can hit.
            // Only the slot->entry index is resized (amortized growth),
            // avoiding a full `index` alloc/fill + `entries` drop on every
            // append. The materialized tree is dropped because `TreeKey`
            // includes `doc_len` (W506A), so it could never validate.
            if len < self.doc_len {
                // Arena shrank (document reset/truncate): drop unreachable
                // dense entries and start the index fresh.
                self.index.clear();
                self.entries.clear();
            }
            self.index.resize(len, u32::MAX);
            self.tree = None;
            self.doc_len = len;
        }
    }

    fn own_for(
        &mut self,
        doc: &Document,
        node: NodeId,
        cfg: &StubGeometryConfig,
        root: Option<NodeId>,
        body: Option<NodeId>,
        epoch: u64,
    ) -> Option<OwnBox> {
        let n = doc.node(node)?;
        if !n.is_element() {
            return None;
        }
        let elem = n.data.as_element()?;
        let slot = node.as_u32() as usize;
        if slot >= self.index.len() {
            self.index.resize(slot + 1, u32::MAX);
        }
        // W472A: `stamp == 0` is the invalid sentinel, so force bit 0.
        let stamp = compute_own_stamp(doc, node, elem, cfg, root, body, epoch) | 1;
        let mut di = self.index[slot];
        if di != u32::MAX {
            let ent = &self.entries[di as usize];
            let own = ent.own;
            if own.stamp == stamp
                && (!own.text_sized() || inline_text_hash(doc, node) == ent.text_hash)
            {
                return Some(own);
            }
        }
        let (_, vh) = cfg.effective_viewport();
        let doc_h = estimate_document_height(doc, vh);
        let mut own = compute_own_box(doc, node, n, cfg, doc_h, root, body);
        own.stamp = stamp;
        let text_sized = text_sized_candidate(elem);
        own.set_text_sized(text_sized);
        let text_hash =
            if text_sized { inline_text_hash(doc, node) } else { TEXT_HASH_BASE };
        if di == u32::MAX {
            di = self.entries.len() as u32;
            self.entries.push(NodeEntry {
                own,
                geom_stamp: 0,
                geom: StubGeometry::default(),
                text_hash,
            });
            self.index[slot] = di;
        } else {
            let ent = &mut self.entries[di as usize];
            ent.own = own;
            ent.geom_stamp = 0;
            ent.text_hash = text_hash;
        }
        Some(own)
    }

    fn ancestor_chain(
        &mut self,
        doc: &Document,
        node: NodeId,
        cfg: &StubGeometryConfig,
        root: Option<NodeId>,
        body: Option<NodeId>,
        epoch: u64,
    ) -> Chain {
        let mut hash = 0u64;
        let mut hidden_anc = false;
        let mut op: Option<NodeId> = None;
        let mut origin = (0.0f32, 0.0f32);
        let mut cur = doc.parent(node);
        while let Some(p) = cur {
            if doc.arena.node_type(p) == Some(NodeType::Element) {
                if let Some(pown) = self.own_for(doc, p, cfg, root, body, epoch) {
                    hash = mix64(hash ^ pown.stamp ^ ((p.as_u32() as u64).wrapping_mul(GOLDEN_RATIO)));
                    if pown.bs.display_none() {
                        hidden_anc = true;
                    }
                    if op.is_none() && (pown.table_cell() || pown.positioned() || Some(p) == body) {
                        op = Some(p);
                        origin = if Some(p) == body {
                            (BODY_MARGIN, BODY_MARGIN)
                        } else {
                            (pown.bs.rect.x, pown.bs.rect.y)
                        };
                    }
                }
            }
            cur = doc.parent(p);
        }
        if op.is_none() {
            if body.is_some() {
                op = body;
                origin = (BODY_MARGIN, BODY_MARGIN);
            }
        }
        Chain { hidden_anc, offset_parent: op, origin, hash }
    }

    /// O(1)-cached, O(depth)-worst-case stub geometry for one node.
    ///
    /// Returns `None` for non-element / out-of-range nodes. Never walks the
    /// whole document; the only walk is the ancestor chain (inline
    /// `display:none` pruning + offsetParent), and ancestor boxes are cached
    /// per node too.
    pub fn geometry_for_node(
        &mut self,
        doc: &Document,
        node: NodeId,
        cfg: &StubGeometryConfig,
    ) -> Option<StubGeometry> {
        self.prepare(doc);
        let root = doc.document_element();
        let body = doc.body();
        let epoch = self.epoch;
        let own = self.own_for(doc, node, cfg, root, body, epoch)?;
        let chain = self.ancestor_chain(doc, node, cfg, root, body, epoch);
        let full_stamp = mix64(
            mix64(own.stamp ^ chain.hash)
                ^ chain.hidden_anc as u64
                ^ ((chain.offset_parent.map_or(u32::MAX, |p| p.as_u32()) as u64) << 1)
                ^ epoch,
        ) | 1;
        if let Some(ent) = self.entry(node) {
            if ent.geom_stamp == full_stamp {
                return Some(ent.geom);
            }
        }
        let geom = build_stub_geometry(
            doc,
            node,
            &own,
            chain.hidden_anc,
            chain.offset_parent,
            chain.origin,
            cfg,
        );
        if let Some(ent) = self.entry_mut(node) {
            ent.geom = geom;
            ent.geom_stamp = full_stamp;
        }
        Some(geom)
    }

    /// Batch form: resolves each node with the same cache/config.
    pub fn geometry_batch(
        &mut self,
        doc: &Document,
        nodes: &[NodeId],
        cfg: &StubGeometryConfig,
    ) -> Vec<Option<StubGeometry>> {
        self.prepare(doc);
        let root = doc.document_element();
        let body = doc.body();
        let epoch = self.epoch;
        // W472A: reserve exactly the uncached entries so the entries Vec does
        // not double past the element count (saves ~1.3 MB on 1MB/GitHub).
        let need = nodes
            .iter()
            .filter(|&&n| {
                self.index
                    .get(n.as_u32() as usize)
                    .copied()
                    .unwrap_or(u32::MAX)
                    == u32::MAX
            })
            .count();
        self.entries.reserve_exact(need);
        let mut out = Vec::with_capacity(nodes.len());
        for &node in nodes {
            let Some(own) = self.own_for(doc, node, cfg, root, body, epoch) else {
                out.push(None);
                continue;
            };
            let chain = self.ancestor_chain(doc, node, cfg, root, body, epoch);
            let full_stamp = mix64(
                mix64(own.stamp ^ chain.hash)
                    ^ chain.hidden_anc as u64
                    ^ ((chain.offset_parent.map_or(u32::MAX, |p| p.as_u32()) as u64) << 1)
                    ^ epoch,
            ) | 1;
            if let Some(ent) = self.entry(node) {
                if ent.geom_stamp == full_stamp {
                    out.push(Some(ent.geom));
                    continue;
                }
            }
            let geom = build_stub_geometry(
                doc,
                node,
                &own,
                chain.hidden_anc,
                chain.offset_parent,
                chain.origin,
                cfg,
            );
            if let Some(ent) = self.entry_mut(node) {
                ent.geom = geom;
                ent.geom_stamp = full_stamp;
            }
            out.push(Some(geom));
        }
        out
    }

    /// Ensure the cached tree matches the current O(1) document key and
    /// return a shared handle (W506A). Rebuilds only on an actual change.
    fn ensure_tree(&mut self, doc: &Document, cfg: &StubGeometryConfig) -> Arc<BoxTree> {
        self.prepare(doc);
        let root = doc.document_element();
        let body = doc.body();
        let key = tree_key(doc, cfg, root, body, self.epoch);
        if let Some(ct) = &self.tree {
            if ct.key == key {
                return Arc::clone(&ct.tree);
            }
        }
        let tree = self.build_tree(doc, cfg, root, body);
        let arc = Arc::new(tree);
        self.tree = Some(CachedTree { key, tree: Arc::clone(&arc) });
        arc
    }

    /// Materialize a stub `BoxTree` from this cache (legacy adapter path).
    ///
    /// W506A: the cached tree is keyed by an O(1) document/config/mutation
    /// key (no whole-document hash walk). A warm call only clones the cached
    /// tree; callers that can hold a shared/borrowed view should use
    /// [`Self::box_tree_arc`] or [`Self::box_tree_ref`] to avoid the clone.
    ///
    /// W531A: this owned-return API is kept for compatibility and still
    /// clones on a warm hit (the return type is an owned `BoxTree`). New/hot
    /// callers must use [`Self::box_tree_arc`] (O(1) Arc clone) or
    /// [`Self::box_tree_ref`] (borrowed, zero clone).
    pub fn box_tree(&mut self, doc: &Document, cfg: &StubGeometryConfig) -> BoxTree {
        let arc = self.ensure_tree(doc, cfg);
        clone_stub_tree(&arc)
    }

    /// Shared view of the cached stub tree: O(1) on a warm hit (Arc clone),
    /// rebuilds only when the document/config/mutation key changes.
    pub fn box_tree_arc(&mut self, doc: &Document, cfg: &StubGeometryConfig) -> Arc<BoxTree> {
        self.ensure_tree(doc, cfg)
    }

    /// Borrowed view of the cached stub tree: O(1) on a warm hit, zero clone.
    pub fn box_tree_ref(&mut self, doc: &Document, cfg: &StubGeometryConfig) -> &BoxTree {
        let _ = self.ensure_tree(doc, cfg);
        &self.tree.as_ref().expect("tree cached by ensure_tree").tree
    }

    fn build_tree(
        &mut self,
        doc: &Document,
        cfg: &StubGeometryConfig,
        root: Option<NodeId>,
        body: Option<NodeId>,
    ) -> BoxTree {
        let (vw, vh) = cfg.effective_viewport();
        let doc_h = estimate_document_height(doc, vh);
        let epoch = self.epoch;
        let len = doc.arena.len();

        // W472A: one box per element (+ synthetic root) — reserve exactly
        // instead of the whole arena (saves ~1.5 MB on GitHub, ~0.9 MB 1MB).
        let elems = doc
            .arena
            .node_type_array
            .iter()
            .filter(|t| matches!(t, NodeType::Element))
            .count();
        let need = elems.saturating_sub(self.entries.len());
        self.entries.reserve_exact(need);
        let mut tree = BoxTree::default();
        tree.node_to_box = vec![u32::MAX; len];
        tree.boxes.reserve(elems + 1);
        tree.boxes.push(LayoutBox {
            node: None,
            rect: Rect { x: 0.0, y: 0.0, width: vw, height: doc_h },
            display: Display::Block,
            parent: None,
            children: SmallVec::new(),
            meta: BoxMeta::default(),
        });

        // Top-down inline visibility: parent slots are normally allocated
        // before children (parser order), so this is one O(1) step per node.
        // Programmatic out-of-order parents fall back to an ancestor walk.
        // W472A: one byte per slot — bit0 hidden_anc, bit1 own display:none.
        let mut vis_flags = vec![0u8; len];
        let mut pending: Vec<(u32, NodeId)> = Vec::new();

        for idx in 0..len {
            let node = NodeId::new(idx as u32);
            if doc.arena.node_type(node) != Some(NodeType::Element) {
                continue;
            }
            let Some(own) = self.own_for(doc, node, cfg, root, body, epoch) else {
                continue;
            };
            if own.bs.display_none() {
                vis_flags[idx] |= 2;
            }
            let mut hidden = false;
            if let Some(p) = doc.parent(node) {
                let pi = p.as_u32() as usize;
                if pi < idx && doc.arena.node_type(p) == Some(NodeType::Element) {
                    hidden = vis_flags[pi] & 3 != 0;
                } else {
                    let mut cur = Some(p);
                    while let Some(a) = cur {
                        if doc.arena.node_type(a) == Some(NodeType::Element) {
                            if let Some(aown) = self.own_for(doc, a, cfg, root, body, epoch) {
                                if aown.bs.display_none() {
                                    hidden = true;
                                    break;
                                }
                            }
                        }
                        cur = doc.parent(a);
                    }
                }
            }
            if hidden {
                vis_flags[idx] |= 1;
            }
            let visible = !own.bs.display_none() && !hidden;
            let (rect, display) = if visible {
                (own.bs.rect, own.bs.display)
            } else {
                (Rect::default(), Display::None)
            };
            let mut meta = BoxMeta {
                padding: crate::Edges::default(),
                border: crate::Edges::default(),
                position: own.bs.position,
                writing_mode: WritingMode::default(),
                flags: 0,
            };
            meta.set_table_cell(own.table_cell());
            meta.set_body(own.is_body());
            let box_idx = tree.boxes.len() as u32;
            tree.boxes.push(LayoutBox {
                node: Some(node),
                rect,
                display,
                parent: None,
                children: SmallVec::new(),
                meta,
            });
            tree.node_to_box[idx] = box_idx;
            if visible {
                // Parser order puts parents before children, so the parent
                // box index is already known; defer only out-of-order trees.
                if let Some(p) = doc.parent(node) {
                    let pi = p.as_u32() as usize;
                    if pi < idx {
                        let pb = tree.node_to_box[pi];
                        if pb != u32::MAX {
                            tree.boxes[box_idx as usize].parent = Some(pb);
                        } else {
                            pending.push((box_idx, node));
                        }
                    } else {
                        pending.push((box_idx, node));
                    }
                } else {
                    tree.boxes[box_idx as usize].parent = Some(0);
                }
            }
        }

        // Resolve deferred parent links (out-of-order/programmatic trees).
        for (box_idx, node) in pending {
            let mut cur = doc.parent(node);
            let mut parent_box: Option<u32> = None;
            while let Some(p) = cur {
                if let Some(pi) = tree.box_index_for_node(p) {
                    parent_box = Some(pi);
                    break;
                }
                cur = doc.parent(p);
            }
            tree.boxes[box_idx as usize].parent = Some(parent_box.unwrap_or(0));
        }

        // W415A: stub trees intentionally leave `children` empty so
        // scroll_extent() equals the box's own size (matching the direct API)
        // and no per-box child SmallVec can spill to the heap.
        tree
    }
}

/// W583A: maximum number of per-document stub caches retained per thread.
const FAST_CACHE_MAX_DOCS: usize = 16;
/// W583A: soft heap budget for all retained per-document caches per thread.
/// One document larger than this is still kept (bounded by its own size);
/// other documents are evicted LRU-first.
const FAST_CACHE_MAX_BYTES: usize = 16 * 1024 * 1024;

/// W583A: diagnostics for the thread-local multi-document stub cache.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FastCacheStats {
    /// Per-document cache slots currently retained on this thread.
    pub doc_slots: usize,
    /// Total cached per-node entries across retained slots.
    pub cached_nodes: usize,
    /// Approximate retained heap bytes across retained slots.
    pub cached_bytes: usize,
    /// Number of document caches evicted (LRU or budget) on this thread.
    pub resets: u64,
}

struct FastSlot {
    doc_ptr: usize,
    last_used: u64,
    cost: usize,
    cache: StubGeometryCache,
}

/// W583A: small bounded LRU of per-document `StubGeometryCache`s for the
/// free-function thread-local entry points. Previously a single slot meant
/// every alternation between two documents on a thread dropped entries/tree
/// and reallocated the slot index; now each document keeps its own cache
/// (bounded to `FAST_CACHE_MAX_DOCS` slots / `FAST_CACHE_MAX_BYTES`).
/// Same-document arena growth still goes through `prepare`'s W545A
/// incremental index resize; TreeKey (W506A) and stamp validation (W415A/
/// W436A) are untouched.
struct FastCaches {
    slots: Vec<FastSlot>,
    clock: u64,
    total_cost: usize,
    resets: u64,
}

impl FastCaches {
    fn new() -> Self {
        Self {
            slots: Vec::new(),
            clock: 0,
            total_cost: 0,
            resets: 0,
        }
    }

    fn evict_lru(&mut self, keep_ptr: Option<usize>) -> bool {
        let mut victim: Option<usize> = None;
        for (i, s) in self.slots.iter().enumerate() {
            if Some(s.doc_ptr) == keep_ptr {
                continue;
            }
            if victim.map_or(true, |v| s.last_used < self.slots[v].last_used) {
                victim = Some(i);
            }
        }
        if let Some(i) = victim {
            let slot = self.slots.remove(i);
            self.total_cost = self.total_cost.saturating_sub(slot.cost);
            self.resets = self.resets.wrapping_add(1);
            true
        } else {
            false
        }
    }

    fn slot_index(&mut self, doc: &Document) -> usize {
        let ptr = doc as *const Document as usize;
        self.clock = self.clock.wrapping_add(1);
        if let Some(i) = self.slots.iter().position(|s| s.doc_ptr == ptr) {
            self.slots[i].last_used = self.clock;
            return i;
        }
        while self.slots.len() >= FAST_CACHE_MAX_DOCS
            || (self.total_cost >= FAST_CACHE_MAX_BYTES && !self.slots.is_empty())
        {
            if !self.evict_lru(None) {
                break;
            }
        }
        self.slots.push(FastSlot {
            doc_ptr: ptr,
            last_used: self.clock,
            cost: 0,
            cache: StubGeometryCache::new(),
        });
        self.slots.len() - 1
    }

    fn access<R>(&mut self, doc: &Document, f: impl FnOnce(&mut StubGeometryCache) -> R) -> R {
        let ptr = doc as *const Document as usize;
        let idx = self.slot_index(doc);
        let before = self.slots[idx].cost;
        let out = f(&mut self.slots[idx].cache);
        let after = self.slots[idx].cache.footprint_bytes();
        self.slots[idx].cost = after;
        self.total_cost = self.total_cost.saturating_sub(before).saturating_add(after);
        while self.total_cost > FAST_CACHE_MAX_BYTES && self.slots.len() > 1 {
            if !self.evict_lru(Some(ptr)) {
                break;
            }
        }
        out
    }

    fn stats(&self) -> FastCacheStats {
        FastCacheStats {
            doc_slots: self.slots.len(),
            cached_nodes: self.slots.iter().map(|s| s.cache.cached_node_count()).sum(),
            cached_bytes: self.total_cost,
            resets: self.resets,
        }
    }
}

thread_local! {
    static FAST_CACHE: RefCell<FastCaches> = RefCell::new(FastCaches::new());
}

/// W583A: diagnostics for the thread-local multi-document stub cache.
pub fn fast_cache_stats() -> FastCacheStats {
    FAST_CACHE.with(|c| c.borrow().stats())
}

fn build_stub_geometry(
    doc: &Document,
    node: NodeId,
    own: &OwnBox,
    hidden_anc: bool,
    offset_parent: Option<NodeId>,
    origin: (f32, f32),
    cfg: &StubGeometryConfig,
) -> StubGeometry {
    let (vw, vh) = cfg.effective_viewport();
    let bs = own.bs;
    if bs.display_none() || hidden_anc {
        return StubGeometry {
            rect: Rect::default(),
            geom: OffsetGeom {
                offset_parent: None,
                offset_parent_node: None,
                offset_left: 0.0,
                offset_top: 0.0,
                offset_width: 0.0,
                offset_height: 0.0,
                client_left: 0.0,
                client_top: 0.0,
                client_width: 0.0,
                client_height: 0.0,
                scroll_width: 0.0,
                scroll_height: 0.0,
            },
            display_none: true,
            visibility_hidden: bs.visibility_hidden(),
            display: Display::None,
            viewport_width: vw,
            viewport_height: vh,
            persona_seed: cfg.persona_seed,
        };
    }

    let is_root = own.is_root();
    let is_body = own.is_body();
    let connected = doc.is_connected(node);
    let parent_node = if bs.fixed() || !connected || is_root || is_body {
        None
    } else {
        offset_parent
    };
    let (ox, oy) = if parent_node.is_some() { origin } else { (0.0, 0.0) };

    let inline = bs.display == Display::Inline;
    let (offset_left, offset_top) = if is_body {
        (0.0, 0.0)
    } else {
        (bs.rect.x - ox, bs.rect.y - oy)
    };
    let (client_width, client_height) = if inline {
        (0.0, 0.0)
    } else if is_root {
        (vw, vh)
    } else {
        (bs.rect.width, bs.rect.height)
    };
    let (scroll_width, scroll_height) = if is_root {
        (vw, bs.rect.height.max(vh))
    } else {
        (bs.rect.width, bs.rect.height)
    };

    StubGeometry {
        rect: bs.rect,
        geom: OffsetGeom {
            offset_parent: None,
            offset_parent_node: parent_node,
            offset_left,
            offset_top,
            offset_width: bs.rect.width,
            offset_height: bs.rect.height,
            client_left: 0.0,
            client_top: 0.0,
            client_width,
            client_height,
            scroll_width,
            scroll_height,
        },
        display_none: false,
        visibility_hidden: bs.visibility_hidden(),
        display: bs.display,
        viewport_width: vw,
        viewport_height: vh,
        persona_seed: cfg.persona_seed,
    }
}

// ---------------------------------------------------------------------------
// Public direct API (cached O(1) per node)
// ---------------------------------------------------------------------------

/// Deterministic stub geometry for one element (W409A API, backed by the
/// W415A per-node cache).
///
/// Returns `None` for non-element / out-of-range nodes. `display: none`
/// elements return `Some` with a zero rect and null offsetParent so bot probes
/// observe `offsetWidth === 0` / `offsetParent === null`.
pub fn stub_geometry_for_node(
    doc: &Document,
    node: NodeId,
    cfg: &StubGeometryConfig,
) -> Option<StubGeometry> {
    FAST_CACHE.with(|c| c.borrow_mut().access(doc, |cache| cache.geometry_for_node(doc, node, cfg)))
}

/// W415A single-node fast path for the cdp geometry hook.
///
/// `viewport` is `(innerWidth, innerHeight)` from the active persona (call
/// `fp::scrape::active_scrape_viewport()` / `Persona::scrape_viewport()` and
/// pass `ScrapeViewport::layout_values()`); `persona_seed` is the persona's
/// deterministic seed. If fp is not linked (it dev-depends on layout in this
/// workspace), `StubGeometryConfig::from_env()` also consumes the env vars
/// that `fp::scrape::sync_scrape_env()` publishes.
///
/// O(1) on a cache hit; worst case O(depth) for ancestor visibility/offsetParent.
pub fn stub_geometry_for_node_fast(
    doc: &Document,
    node: NodeId,
    viewport: (f32, f32),
    persona_seed: u64,
) -> Option<StubGeometry> {
    let cfg = StubGeometryConfig {
        viewport_width: viewport.0,
        viewport_height: viewport.1,
        persona_seed,
    };
    FAST_CACHE.with(|c| c.borrow_mut().access(doc, |cache| cache.geometry_for_node(doc, node, &cfg)))
}

/// W415A batch fast path: one cache borrow for a list of nodes.
pub fn stub_geometry_batch(
    doc: &Document,
    nodes: &[NodeId],
    viewport: (f32, f32),
    persona_seed: u64,
) -> Vec<Option<StubGeometry>> {
    let cfg = StubGeometryConfig {
        viewport_width: viewport.0,
        viewport_height: viewport.1,
        persona_seed,
    };
    FAST_CACHE.with(|c| c.borrow_mut().access(doc, |cache| cache.geometry_batch(doc, nodes, &cfg)))
}

/// Convenience: stub geometry with config read from env (`persona_seed`,
/// viewport overrides) and an explicit viewport fallback.
pub fn stub_geometry_for_node_env(
    doc: &Document,
    node: NodeId,
    viewport_width: f32,
    viewport_height: f32,
) -> Option<StubGeometry> {
    let cfg = StubGeometryConfig::from_env().with_viewport(viewport_width, viewport_height);
    stub_geometry_for_node(doc, node, &cfg)
}

// ---------------------------------------------------------------------------
// BoxTree adapter (so layout_with_viewport / offset_* keep working gated)
// ---------------------------------------------------------------------------

/// Build a stub `BoxTree` (no CSS cascade, no real layout).
///
/// W531A: legacy owned-return adapter — clones the cached tree on a warm hit.
/// Prefer [`stub_box_tree_arc`] or [`with_stub_box_tree`] for zero-clone hot
/// paths.
/// KYVELIX-W768A: publish this config's persona viewport as the extraction-lane
/// stub container proxy used by `@container` evaluation in `crates/css`.
///
/// The stub is what a container query sees when no layout geometry is
/// available (no-render extraction lane, and pass 1 of the full-compat
/// two-pass). It must follow the persona's viewport rather than a hard-coded
/// 1280×720, and it must be identical for every world — the css side stores it
/// once (idempotent atomic store), so repeated worlds cannot drift.
#[inline]
fn publish_container_stub_viewport(cfg: &StubGeometryConfig) {
    let (w, h) = cfg.effective_viewport();
    css::set_container_stub_viewport(w, h);
}

pub fn stub_box_tree(doc: &Document, viewport_width: f32, viewport_height: f32) -> BoxTree {
    let cfg = StubGeometryConfig::from_env().with_viewport(viewport_width, viewport_height);
    stub_box_tree_with_config(doc, &cfg)
}

/// Build a stub `BoxTree` with an explicit config.
///
/// W415A: built from the per-node cache (no ancestor-walk per node: inline
/// visibility is resolved top-down in one pass) so the legacy adapter stays
/// cheap for callers that still need a materialized `BoxTree`.
///
/// W531A: legacy owned-return adapter — clones the cached tree on a warm hit.
/// Prefer [`stub_box_tree_arc`] or [`with_stub_box_tree`] for zero-clone hot
/// paths.
pub fn stub_box_tree_with_config(doc: &Document, cfg: &StubGeometryConfig) -> BoxTree {
    publish_container_stub_viewport(cfg);
    FAST_CACHE.with(|c| c.borrow_mut().access(doc, |cache| cache.box_tree(doc, cfg)))
}

/// W506A: shared stub `BoxTree` (O(1) Arc clone on a warm hit; no full tree
/// clone, no whole-document hash walk).
pub fn stub_box_tree_arc(doc: &Document, cfg: &StubGeometryConfig) -> Arc<BoxTree> {
    publish_container_stub_viewport(cfg);
    FAST_CACHE.with(|c| c.borrow_mut().access(doc, |cache| cache.box_tree_arc(doc, cfg)))
}

/// W506A: borrowed stub `BoxTree` view (O(1) warm hit, zero clone).
pub fn with_stub_box_tree<R>(
    doc: &Document,
    cfg: &StubGeometryConfig,
    f: impl FnOnce(&BoxTree) -> R,
) -> R {
    publish_container_stub_viewport(cfg);
    FAST_CACHE.with(|c| {
        let mut caches = c.borrow_mut();
        caches.access(doc, |cache| {
            let tree = cache.box_tree_ref(doc, cfg);
            f(tree)
        })
    })
}

/// Stub geometry for a node using a stub `BoxTree` (same answers as
/// [`stub_geometry_for_node`] modulo `offset_parent` box index).
pub fn stub_geometry_from_tree(
    node: NodeId,
    tree: &BoxTree,
) -> Option<(OffsetGeom, Rect)> {
    let geom = crate::offset::offset_geometry_for_node(node, tree)?;
    let rect = crate::offset::bounding_client_rect_for_node(node, tree)?;
    Some((geom, rect))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn w409a_mix64_is_stable() {
        assert_eq!(mix64(0), 0);
        assert_eq!(mix64(1), 0x5692_161d_100b_05e5);
        assert_ne!(mix64(1), mix64(2));
    }

    #[test]
    fn w409a_parse_len_units() {
        assert_eq!(parse_len("100px", 1000.0, 1024.0, 768.0), Some(100.0));
        assert_eq!(parse_len("50%", 1000.0, 1024.0, 768.0), Some(500.0));
        assert_eq!(parse_len("2em", 1000.0, 1024.0, 768.0), Some(32.0));
        assert_eq!(parse_len("10vw", 1000.0, 1024.0, 768.0), Some(102.4));
        assert_eq!(parse_len("auto", 1000.0, 1024.0, 768.0), None);
        assert_eq!(parse_len("-5px", 1000.0, 1024.0, 768.0), Some(0.0));
    }

    #[test]
    fn w409a_seed_parser() {
        assert_eq!(parse_seed("42"), Some(42));
        assert_eq!(parse_seed("0x2a"), Some(42));
        assert_eq!(parse_seed("0X2A"), Some(42));
        assert_eq!(parse_seed("nope"), None);
    }

    #[test]
    fn w409a_layout_mode_env_parse() {
        // Explicit enum values cover the pure states; env parsing tested via
        // the helper logic without mutating the process environment here.
        assert!(!LayoutMode::FullCompat.is_stub());
        assert!(LayoutMode::StubGeometry.is_stub());
    }
}
