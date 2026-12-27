//! KYVELIX-W411A: scraping-mode lazy CSS gate + CSS-consumer diagnostics.
//!
//! Scraping/extraction needs selectors (DOM-only), inline-style visibility
//! (DOM-only) and stub geometry (layout) — never full stylesheet parsing.
//! Under [`StyleMode::Lazy`] (`KYVELIX_SCRAPE_LAZY_CSS=1`) a parsed
//! [`crate::StyleSheet`] is a deferred shell holding the raw CSS source; it
//! tokenizes/builds rules only when a real CSS consumer asks for them
//! (cascade / computed style / `rules()` / `ensure_materialized()`).
//! `full_compat` (the default, gate off) keeps the eager parse path unchanged.
//!
//! [`CssDiagnostics`] counts whether any CSS consumer was touched at all, so
//! cdp (later wave) can tell whether a page needed CSS.

use smallvec::SmallVec;
use std::sync::atomic::{AtomicU64, Ordering};

/// Stylesheet materialization mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StyleMode {
    /// full_compat default: parse immediately (pre-W411A behaviour).
    #[default]
    Eager,
    /// scraping: return a deferred shell; parse on first real CSS query.
    Lazy,
}

/// Environment variable that selects [`StyleMode::Lazy`].
pub const LAZY_CSS_ENV: &str = "KYVELIX_SCRAPE_LAZY_CSS";

impl StyleMode {
    /// Parse a flag value (`1`, `true`, `yes`, `on` → `Lazy`; else `Eager`).
    pub fn from_flag(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => StyleMode::Lazy,
            _ => StyleMode::Eager,
        }
    }

    /// Read `KYVELIX_SCRAPE_LAZY_CSS` (unset → `Eager`).
    pub fn from_env() -> Self {
        match std::env::var(LAZY_CSS_ENV) {
            Ok(v) => Self::from_flag(&v),
            Err(_) => StyleMode::Eager,
        }
    }

    #[inline]
    pub fn is_lazy(self) -> bool {
        matches!(self, StyleMode::Lazy)
    }

    /// True when the scraping lazy-CSS gate is active in the environment.
    pub fn lazy_active() -> bool {
        Self::from_env().is_lazy()
    }
}

static CONSUMER_TOUCHES: AtomicU64 = AtomicU64::new(0);
static DEFERRED_SHEETS_CREATED: AtomicU64 = AtomicU64::new(0);
static SHEETS_MATERIALIZED: AtomicU64 = AtomicU64::new(0);
static CASCADE_QUERIES: AtomicU64 = AtomicU64::new(0);
static EAGER_SHEET_PARSES: AtomicU64 = AtomicU64::new(0);

/// Record that some CSS consumer (cascade / computed style / materialization)
/// touched the CSS engine.
#[inline]
pub fn mark_css_consumer_touched() {
    CONSUMER_TOUCHES.fetch_add(1, Ordering::Relaxed);
}

#[inline]
pub(crate) fn note_deferred_created() {
    DEFERRED_SHEETS_CREATED.fetch_add(1, Ordering::Relaxed);
}

#[inline]
pub(crate) fn note_materialized() {
    SHEETS_MATERIALIZED.fetch_add(1, Ordering::Relaxed);
    mark_css_consumer_touched();
}

#[inline]
pub(crate) fn note_cascade_query() {
    CASCADE_QUERIES.fetch_add(1, Ordering::Relaxed);
}

#[inline]
pub(crate) fn note_eager_parse() {
    EAGER_SHEET_PARSES.fetch_add(1, Ordering::Relaxed);
    mark_css_consumer_touched();
}

/// True if any CSS consumer has touched the CSS engine since the last
/// [`reset_css_diagnostics`]. In scraping mode a page that never calls
/// `getComputedStyle`/cascade and has no deferred stylesheet materialized
/// leaves this false.
#[inline]
pub fn css_consumer_touched() -> bool {
    CONSUMER_TOUCHES.load(Ordering::Relaxed) > 0
}

/// Number of CSS-consumer touches since the last reset.
#[inline]
pub fn css_consumer_touch_count() -> u64 {
    CONSUMER_TOUCHES.load(Ordering::Relaxed)
}

/// Snapshot of the W411A CSS diagnostics counters.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CssDiagnostics {
    /// Total CSS-consumer touches (cascade, computed style, eager parse,
    /// materialization).
    pub consumer_touches: u64,
    /// Deferred (lazy) stylesheet shells created.
    pub deferred_sheets_created: u64,
    /// Deferred sheets that actually tokenized/built rules.
    pub sheets_materialized: u64,
    /// `compute_document_styles` (cascade) invocations.
    pub cascade_queries: u64,
    /// Stylesheets parsed eagerly (full_compat path).
    pub eager_sheet_parses: u64,
}

/// Read the diagnostics counters.
pub fn css_diagnostics() -> CssDiagnostics {
    CssDiagnostics {
        consumer_touches: CONSUMER_TOUCHES.load(Ordering::Relaxed),
        deferred_sheets_created: DEFERRED_SHEETS_CREATED.load(Ordering::Relaxed),
        sheets_materialized: SHEETS_MATERIALIZED.load(Ordering::Relaxed),
        cascade_queries: CASCADE_QUERIES.load(Ordering::Relaxed),
        eager_sheet_parses: EAGER_SHEET_PARSES.load(Ordering::Relaxed),
    }
}

/// Reset every diagnostics counter (per-page scoping for cdp, tests).
pub fn reset_css_diagnostics() {
    CONSUMER_TOUCHES.store(0, Ordering::Relaxed);
    DEFERRED_SHEETS_CREATED.store(0, Ordering::Relaxed);
    SHEETS_MATERIALIZED.store(0, Ordering::Relaxed);
    CASCADE_QUERIES.store(0, Ordering::Relaxed);
    EAGER_SHEET_PARSES.store(0, Ordering::Relaxed);
}

// ---------------------------------------------------------------------------
// KYVELIX-W437A: fast visibility-only scan
// ---------------------------------------------------------------------------
//
// Scraping-mode visibility escalation (cdp W423A vis_index) only needs rules
// that carry a `display` or `visibility` declaration. Building full
// `StyleRule`/`Selector` values for an entire 1MB sheet just to find those
// ~200 rules is unnecessary: this byte-level scan extracts the declarations
// and the rightmost-compound key of each selector without constructing any
// rule, selector, or owned string. The returned slices borrow `css`.

/// Attribute operator in a visibility-scan subject key (mirrors `AttrOp`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VisAttrOp {
    Equals,
    Includes,
    DashMatch,
    Prefix,
    Suffix,
    Substring,
}

/// Necessary condition on the rightmost compound of a selector, with the
/// W423A priority `id > class > tag > attr > universal` (universal and
/// pseudo-only compounds become `Any`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VisSubject<'a> {
    Id(&'a str),
    Class(&'a str),
    Tag(&'a str),
    Attr {
        name: &'a str,
        op: Option<VisAttrOp>,
        value: &'a str,
        case_insensitive: bool,
    },
    Any,
}

/// One selector of a visibility-carrying rule: the full selector slice (parse
/// it with [`crate::parse_selector`] only for candidates that reach a bucket),
/// its rightmost compound slice, and the pre-extracted subject key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VisSelector<'a> {
    pub selector: &'a str,
    pub compound: &'a str,
    pub subject: VisSubject<'a>,
}

/// A `display` / `visibility` declaration value found in a rule body.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VisDecl<'a> {
    pub value: &'a str,
    pub important: bool,
}

/// A top-level style rule carrying `display`, `visibility` and/or
/// `content-visibility`. Each field holds the winning declaration of that
/// property in the block (`!important` first, then declaration order).
///
/// KYVELIX-WKA16: `content-visibility: hidden` skips the element's *contents*
/// in Chrome (its text is not rendered, and `innerText` does not include it),
/// so a sheet carrying only that declaration used to look inert to the scan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VisRule<'a> {
    pub selectors: SmallVec<[VisSelector<'a>; 1]>,
    pub display: Option<VisDecl<'a>>,
    pub visibility: Option<VisDecl<'a>>,
    pub content_visibility: Option<VisDecl<'a>>,
}

impl VisRule<'_> {
    /// True when this rule removes the element's **subtree** from rendering
    /// (`display: none` / `content-visibility: hidden`); `visibility: hidden`
    /// only hides the element's own text and is excluded here because a
    /// descendant may set `visibility: visible`.
    pub fn hides_subtree(&self) -> bool {
        self.display.as_ref().is_some_and(|d| d.value.eq_ignore_ascii_case("none"))
            || self
                .content_visibility
                .as_ref()
                .is_some_and(|d| d.value.eq_ignore_ascii_case("hidden"))
    }

    /// True when any declaration in this rule can hide text.
    pub fn hides_text(&self) -> bool {
        self.hides_subtree()
            || self.visibility.as_ref().is_some_and(|d| {
                d.value.eq_ignore_ascii_case("hidden") || d.value.eq_ignore_ascii_case("collapse")
            })
    }
}

/// Extract top-level style rules that declare `display` or `visibility`
/// without building full CSS rules or selectors. At-rules (`@media`,
/// `@font-face`, `@keyframes`, `@import`, …) are skipped by brace matching,
/// comments and strings are honored, nested rule blocks are skipped while
/// sibling declarations in the enclosing block are kept.
/// Compile-time 256-entry special-byte table (mirrors the css crate helper).
const fn vis_special_table(chars: &[u8]) -> [bool; 256] {
    let mut t = [false; 256];
    let mut i = 0;
    while i < chars.len() {
        t[chars[i] as usize] = true;
        i += 1;
    }
    t
}

static VIS_PRELUDE: [bool; 256] = vis_special_table(b"\"'\\()[]{;/");
static VIS_BODY: [bool; 256] = vis_special_table(b"\"'\\()[]{};/");
static VIS_BLOCK: [bool; 256] = vis_special_table(b"\"'{}/");

/// Media type used by [`VisScanOptions`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VisMediaType {
    #[default]
    Screen,
    Print,
    Speech,
}

/// Preferred color scheme used by [`VisScanOptions`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VisColorScheme {
    #[default]
    Light,
    Dark,
}

/// Policy for media features the lightweight evaluator does not know.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VisUnknownMedia {
    /// Conservative include: a rule that *could* apply is kept (safe for
    /// hidden-content detection; may over-include).
    #[default]
    Include,
    /// Exclude unknown features (only positively-known conditions match).
    Exclude,
}

/// Options for [`scan_visibility_rules_with`].
#[derive(Debug, Clone, PartialEq)]
pub struct VisScanOptions<'a> {
    pub viewport_w: f32,
    pub viewport_h: f32,
    pub media_type: VisMediaType,
    pub prefers_color_scheme: VisColorScheme,
    pub prefers_reduced_motion: bool,
    pub device_pixel_ratio: f32,
    pub color_depth: u8,
    /// Base URL used to resolve `@import` URLs (None → raw URL kept).
    pub base_url: Option<&'a str>,
    /// Unknown media feature policy (default conservative include).
    pub unknown_media: VisUnknownMedia,
}

impl Default for VisScanOptions<'_> {
    fn default() -> Self {
        Self {
            viewport_w: 1280.0,
            viewport_h: 720.0,
            media_type: VisMediaType::Screen,
            prefers_color_scheme: VisColorScheme::Light,
            prefers_reduced_motion: false,
            device_pixel_ratio: 1.0,
            color_depth: 8,
            base_url: None,
            unknown_media: VisUnknownMedia::Include,
        }
    }
}

/// One `@import` rule found by the visibility scan. `resolved` is `url`
/// resolved against [`VisScanOptions::base_url`]; `media_matches` is the
/// import's media query list evaluated with the same options (the imported
/// sheet only applies when it is true). `layer`/`supports` are the raw
/// condition texts (`Some("")` for an anonymous `layer`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VisImport<'a> {
    pub url: &'a str,
    pub resolved: String,
    pub media: &'a str,
    pub layer: Option<&'a str>,
    pub supports: Option<&'a str>,
    pub media_matches: bool,
}

/// Result of [`scan_visibility_rules_with`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VisScanResult<'a> {
    /// Style rules carrying `display`/`visibility` that may apply under the
    /// options (top-level plus matching `@media`, `@supports`, `@layer`).
    pub rules: Vec<VisRule<'a>>,
    /// `@import` rules in source order (never fetched here).
    pub imports: Vec<VisImport<'a>>,
    /// True when the scan skipped something it could not resolve: a nested
    /// style rule inside a style rule (CSS nesting) or an unknown at-rule
    /// block that may contain style rules. Callers may fall back to the full
    /// parser/materialize path.
    pub nested_unresolved: bool,
}

/// Extract style rules that declare `display` or `visibility` without
/// building full CSS rules or selectors. Equivalent to
/// [`scan_visibility_rules_with`] with [`VisScanOptions::default`]
/// (screen 1280×720, light, unknown media features included).
pub fn scan_visibility_rules(css: &str) -> Vec<VisRule<'_>> {
    scan_visibility_rules_with(css, &VisScanOptions::default()).rules
}

/// Extended visibility scan: evaluates `@media` (width/height/orientation/
/// prefers-color-scheme/print vs screen/…), conservatively includes
/// `@supports`/`@container`, flattens `@layer`, collects `@import` URLs
/// (resolved against `base_url`, never fetched), and skips
/// `@font-face`/`@keyframes`/`@page`/… blocks.
pub fn scan_visibility_rules_with<'a>(
    css: &'a str,
    opts: &VisScanOptions<'_>,
) -> VisScanResult<'a> {
    let mut res = VisScanResult {
        rules: Vec::new(),
        imports: Vec::new(),
        nested_unresolved: false,
    };
    scan_vis_block(css, opts, 0, &mut res);
    // KYVELIX-W473A: release Vec growth over-reserve (1 MB fixture: 728
    // rules in a 1024-slot Vec = 40 KB unused VisRule slots).
    res.rules.shrink_to_fit();
    res.imports.shrink_to_fit();
    res
}

const VIS_MAX_AT_DEPTH: usize = 32;

fn scan_vis_block<'a>(
    css: &'a str,
    opts: &VisScanOptions<'_>,
    depth: usize,
    res: &mut VisScanResult<'a>,
) {
    if depth > VIS_MAX_AT_DEPTH {
        res.nested_unresolved = true;
        return;
    }
    let b = css.as_bytes();
    let n = b.len();
    let mut i = 0usize;
    while i < n {
        i = skip_ws_comments(b, i);
        if i >= n {
            break;
        }
        let start = i;
        let mut kind = 0u8;
        let mut delim = n;
        let mut quote = 0u8;
        let mut pdepth = 0usize;
        let mut j = i;
        while j < n {
            while j < n && !VIS_PRELUDE[b[j] as usize] {
                j += 1;
            }
            if j >= n {
                break;
            }
            let c = b[j];
            if quote != 0 {
                if c == b'\\' {
                    j += 2;
                } else {
                    if c == quote {
                        quote = 0;
                    }
                    j += 1;
                }
                continue;
            }
            match c {
                b'/' if j + 1 < n && b[j + 1] == b'*' => {
                    j += 2;
                    while j + 1 < n && !(b[j] == b'*' && b[j + 1] == b'/') {
                        j += 1;
                    }
                    j = (j + 2).min(n);
                }
                b'"' | b'\'' => {
                    quote = c;
                    j += 1;
                }
                b'\\' => j += 2,
                b'(' | b'[' => {
                    pdepth += 1;
                    j += 1;
                }
                b')' | b']' => {
                    pdepth = pdepth.saturating_sub(1);
                    j += 1;
                }
                b'{' if pdepth == 0 => {
                    kind = 2;
                    delim = j;
                    break;
                }
                b';' if pdepth == 0 => {
                    kind = 1;
                    delim = j;
                    break;
                }
                _ => j += 1,
            }
        }
        if kind == 0 {
            break;
        }
        let prelude = css[start..delim.min(n)].trim();
        if kind == 1 {
            if depth == 0 && prelude.starts_with('@') {
                if let Some(imp) = crate::vis_import::parse_vis_import(prelude, opts) {
                    res.imports.push(imp);
                }
            }
            i = delim + 1;
            continue;
        }
        let body_start = delim + 1;
        if prelude.starts_with('@') {
            let Some(body_end) = find_block_close(b, body_start) else {
                break;
            };
            let (name, rest) = split_at_name(prelude);
            let body = &css[body_start..body_end];
            if name.eq_ignore_ascii_case("media") {
                if crate::vis_media::media_list_matches(rest.trim(), opts) {
                    scan_vis_block(body, opts, depth + 1, res);
                }
            } else if name.eq_ignore_ascii_case("supports")
                || name.eq_ignore_ascii_case("layer")
                || name.eq_ignore_ascii_case("container")
                || name.eq_ignore_ascii_case("starting-style")
                || name.eq_ignore_ascii_case("scope")
            {
                scan_vis_block(body, opts, depth + 1, res);
            } else if is_skipped_at_rule(name) {
                // @font-face / @keyframes / @page / …: no style rules.
            } else {
                res.nested_unresolved = true;
            }
            i = body_end + 1;
            continue;
        }
        let Some((body_end, display, visibility, content_visibility, nested)) =
            scan_vis_rule_body(css, body_start)
        else {
            break;
        };
        if nested {
            res.nested_unresolved = true;
        }
        i = body_end + 1;
        if prelude.is_empty()
            || (display.is_none() && visibility.is_none() && content_visibility.is_none())
        {
            continue;
        }
        let mut selectors: SmallVec<[VisSelector<'_>; 1]> = SmallVec::new();
        let mut from = 0usize;
        loop {
            let end = find_top_level_comma(prelude, from);
            let sel = prelude[from..end].trim();
            if !sel.is_empty() {
                let (compound, subject) = vis_subject(sel);
                selectors.push(VisSelector {
                    selector: sel,
                    compound,
                    subject,
                });
            }
            if end >= prelude.len() {
                break;
            }
            from = end + 1;
        }
        if selectors.is_empty() {
            continue;
        }
        res.rules.push(VisRule {
            selectors,
            display,
            visibility,
            content_visibility,
        });
    }
}

/// Split an at-rule prelude (`@name rest`) into `(name, rest)`.
fn split_at_name(prelude: &str) -> (&str, &str) {
    let b = prelude.as_bytes();
    let mut i = 1usize;
    while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'-' || b[i] == b'_') {
        i += 1;
    }
    (&prelude[1..i], &prelude[i..])
}

fn is_skipped_at_rule(name: &str) -> bool {
    const SKIP: &[&str] = &[
        "font-face",
        "keyframes",
        "-webkit-keyframes",
        "-moz-keyframes",
        "-o-keyframes",
        "page",
        "property",
        "counter-style",
        "font-feature-values",
        "viewport",
        "-ms-viewport",
        "document",
        "-moz-document",
        "charset",
        "namespace",
    ];
    SKIP.iter().any(|s| name.eq_ignore_ascii_case(s))
}

/// KYVELIX-W441A: byte table for [`has_nested_rules`] — like `VIS_BLOCK`
/// but also treats `\\` as special so an escaped quote inside a string cannot
/// desynchronise the scan.
static VIS_NEST: [bool; 256] = vis_special_table(b"\"'\\{}/");

/// Does `css` contain a nested style rule (a `{}` block inside a style rule's
/// declaration block)?
///
/// [`scan_visibility_rules`] intentionally skips nested blocks (a nested rule
/// has no `/` display/visibility`/ declaration of its own), so a sheet that
/// nests must still go through the full materialize + cascade path. This
/// check is a single allocation-free byte pass, so the cdp visibility index
/// can keep scanning every flat sheet and only pay materialize for the (rare)
/// sheets that actually nest — instead of materializing a whole 1 MB sheet
/// because it contains one nested rule.
///
/// At-rule blocks (`@media`, `@supports`, …) are not "nested" for this
/// purpose: the scanner and the css parser both skip them wholesale, so the
/// answer stays parity-correct.
pub fn has_nested_rules(css: &str) -> bool {
    let b = css.as_bytes();
    let n = b.len();
    let mut i = 0usize;
    let mut depth = 0usize;
    let mut at_rule = false;
    let mut prelude_start = 0usize;
    let mut quote = 0u8;
    while i < n {
        while i < n && !VIS_NEST[b[i] as usize] {
            i += 1;
        }
        if i >= n {
            break;
        }
        let c = b[i];
        if quote != 0 {
            if c == b'\\' {
                i += 2;
            } else {
                if c == quote {
                    quote = 0;
                }
                i += 1;
            }
            continue;
        }
        match c {
            b'/' if i + 1 < n && b[i + 1] == b'*' => {
                i += 2;
                while i + 1 < n && !(b[i] == b'*' && b[i + 1] == b'/') {
                    i += 1;
                }
                i = (i + 2).min(n);
            }
            b'"' | b'\'' => {
                quote = c;
                i += 1;
            }
            b'\\' => i += 2,
            b'{' => {
                if depth == 0 {
                    at_rule = css[prelude_start..i].trim_start().starts_with('@');
                } else if depth == 1 && !at_rule {
                    return true;
                }
                depth += 1;
                i += 1;
            }
            b'}' => {
                depth = depth.saturating_sub(1);
                i += 1;
                if depth == 0 {
                    prelude_start = i;
                }
            }
            b';' => {
                i += 1;
                if depth == 0 {
                    prelude_start = i;
                }
            }
            _ => i += 1,
        }
    }
    false
}

/// One pass over a rule body: finds the matching close brace AND the winning
/// `display` / `visibility` / `content-visibility` declarations (skipping
/// nested rule blocks).
#[allow(clippy::type_complexity)]
fn scan_vis_rule_body<'a>(
    css: &'a str,
    body_start: usize,
) -> Option<(
    usize,
    Option<VisDecl<'a>>,
    Option<VisDecl<'a>>,
    Option<VisDecl<'a>>,
    bool,
)> {
    let b = css.as_bytes();
    let n = b.len();
    let mut depth = 1usize;
    let mut paren = 0usize;
    let mut quote = 0u8;
    let mut seg_start = body_start;
    let mut display = None;
    let mut visibility = None;
    let mut content_visibility = None;
    let mut nested = false;
    let mut i = body_start;
    while i < n {
        while i < n && !VIS_BODY[b[i] as usize] {
            i += 1;
        }
        if i >= n {
            break;
        }
        let c = b[i];
        if quote != 0 {
            if c == b'\\' {
                i += 2;
            } else {
                if c == quote {
                    quote = 0;
                }
                i += 1;
            }
            continue;
        }
        match c {
            b'/' if i + 1 < n && b[i + 1] == b'*' => {
                i += 2;
                while i + 1 < n && !(b[i] == b'*' && b[i + 1] == b'/') {
                    i += 1;
                }
                i = (i + 2).min(n);
            }
            b'"' | b'\'' => {
                quote = c;
                i += 1;
            }
            b'\\' => i += 2,
            b'(' | b'[' => {
                paren += 1;
                i += 1;
            }
            b')' | b']' => {
                paren = paren.saturating_sub(1);
                i += 1;
            }
            b'{' => {
                if depth == 1 && paren == 0 {
                    // Nested rule block: discard the pending selector text.
                    nested = true;
                    seg_start = i + 1;
                }
                depth += 1;
                i += 1;
            }
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    if seg_start < i {
                        parse_vis_decl(
                            &css[seg_start..i],
                            &mut display,
                            &mut visibility,
                            &mut content_visibility,
                        );
                    }
                    return Some((i, display, visibility, content_visibility, nested));
                }
                if depth == 1 {
                    seg_start = i + 1;
                }
                i += 1;
            }
            b';' if depth == 1 && paren == 0 => {
                parse_vis_decl(
                    &css[seg_start..i],
                    &mut display,
                    &mut visibility,
                    &mut content_visibility,
                );
                seg_start = i + 1;
                i += 1;
            }
            _ => i += 1,
        }
    }
    None
}

fn skip_ws_comments(b: &[u8], mut i: usize) -> usize {
    let n = b.len();
    loop {
        while i < n && b[i].is_ascii_whitespace() {
            i += 1;
        }
        if i + 1 < n && b[i] == b'/' && b[i + 1] == b'*' {
            i += 2;
            while i + 1 < n && !(b[i] == b'*' && b[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(n);
        } else {
            return i;
        }
    }
}

/// Byte index of the '}' closing a block whose body starts at `j`.
fn find_block_close(b: &[u8], mut j: usize) -> Option<usize> {
    let n = b.len();
    let mut depth = 1usize;
    let mut quote = 0u8;
    while j < n {
        while j < n && !VIS_BLOCK[b[j] as usize] {
            j += 1;
        }
        if j >= n {
            break;
        }
        let c = b[j];
        if quote != 0 {
            if c == b'\\' {
                j += 2;
            } else {
                if c == quote {
                    quote = 0;
                }
                j += 1;
            }
            continue;
        }
        match c {
            b'/' if j + 1 < n && b[j + 1] == b'*' => {
                j += 2;
                while j + 1 < n && !(b[j] == b'*' && b[j + 1] == b'/') {
                    j += 1;
                }
                j = (j + 2).min(n);
            }
            b'"' | b'\'' => {
                quote = c;
                j += 1;
            }
            b'{' => {
                depth += 1;
                j += 1;
            }
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(j);
                }
                j += 1;
            }
            _ => j += 1,
        }
    }
    None
}
fn parse_vis_decl<'a>(
    seg: &'a str,
    display: &mut Option<VisDecl<'a>>,
    visibility: &mut Option<VisDecl<'a>>,
    content_visibility: &mut Option<VisDecl<'a>>,
) {
    // W467A: fast reject — only `display`/`visibility`/`content-visibility`
    // start with d/D/v/V/c/C (WKA16 added content-visibility).
    let sb = seg.as_bytes();
    let mut k = 0usize;
    while k < sb.len() && sb[k].is_ascii_whitespace() {
        k += 1;
    }
    if k >= sb.len() {
        return;
    }
    let first = sb[k];
    if !matches!(first, b'd' | b'D' | b'v' | b'V' | b'c' | b'C') {
        return;
    }
    let Some(colon) = find_vis_colon(seg) else {
        return;
    };
    let prop = seg[..colon].trim();
    let is_display = prop.eq_ignore_ascii_case("display");
    let is_visibility = !is_display && prop.eq_ignore_ascii_case("visibility");
    let is_content_visibility =
        !is_display && !is_visibility && prop.eq_ignore_ascii_case("content-visibility");
    if !is_display && !is_visibility && !is_content_visibility {
        return;
    }
    let mut value = seg[colon + 1..].trim();
    let mut important = false;
    if value.as_bytes().contains(&b'!') {
        if let Some(bang) = find_last_top_level_bang(value) {
            let rest = value[bang + 1..].trim();
            if rest.eq_ignore_ascii_case("important") {
                value = value[..bang].trim_end();
                important = true;
            }
        }
    }
    if value.is_empty() {
        return;
    }
    let decl = VisDecl { value, important };
    let slot = if is_display {
        display
    } else if is_visibility {
        visibility
    } else {
        content_visibility
    };
    // Declaration-block winner: later wins unless an earlier `!important`
    // already won against a normal declaration.
    if let Some(prev) = slot {
        if prev.important && !decl.important {
            return;
        }
    }
    *slot = Some(decl);
}

fn find_vis_colon(s: &str) -> Option<usize> {
    let b = s.as_bytes();
    let mut quote = 0u8;
    let mut depth = 0usize;
    let mut i = 0usize;
    while i < b.len() {
        let c = b[i];
        if quote != 0 {
            if c == b'\\' {
                i += 2;
                continue;
            }
            if c == quote {
                quote = 0;
            }
            i += 1;
            continue;
        }
        match c {
            b'"' | b'\'' => {
                quote = c;
                i += 1;
            }
            b'\\' => i += 2,
            b'(' | b'[' => {
                depth += 1;
                i += 1;
            }
            b')' | b']' => {
                depth = depth.saturating_sub(1);
                i += 1;
            }
            b':' if depth == 0 => return Some(i),
            _ => i += 1,
        }
    }
    None
}

fn find_last_top_level_bang(s: &str) -> Option<usize> {
    let b = s.as_bytes();
    let mut quote = 0u8;
    let mut depth = 0usize;
    let mut last = None;
    let mut i = 0usize;
    while i < b.len() {
        let c = b[i];
        if quote != 0 {
            if c == b'\\' {
                i += 2;
                continue;
            }
            if c == quote {
                quote = 0;
            }
            i += 1;
            continue;
        }
        match c {
            b'"' | b'\'' => {
                quote = c;
                i += 1;
            }
            b'\\' => i += 2,
            b'(' | b'[' => {
                depth += 1;
                i += 1;
            }
            b')' | b']' => {
                depth = depth.saturating_sub(1);
                i += 1;
            }
            b'!' if depth == 0 => {
                last = Some(i);
                i += 1;
            }
            _ => i += 1,
        }
    }
    last
}

fn find_top_level_comma(s: &str, start: usize) -> usize {
    let b = s.as_bytes();
    let n = b.len();
    let mut quote = 0u8;
    let mut depth = 0usize;
    let mut i = start;
    while i < n {
        let c = b[i];
        if quote != 0 {
            if c == b'\\' {
                i += 2;
                continue;
            }
            if c == quote {
                quote = 0;
            }
            i += 1;
            continue;
        }
        match c {
            b'"' | b'\'' => {
                quote = c;
                i += 1;
            }
            b'\\' => i += 2,
            b'(' | b'[' => {
                depth += 1;
                i += 1;
            }
            b')' | b']' => {
                depth = depth.saturating_sub(1);
                i += 1;
            }
            b',' if depth == 0 => return i,
            _ => i += 1,
        }
    }
    n
}

fn is_vis_ident_byte(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'-' || c == b'_' || c >= 0x80
}

fn read_vis_ident(s: &str, mut i: usize) -> (&str, usize) {
    let b = s.as_bytes();
    let start = i;
    while i < b.len() {
        let c = b[i];
        if c == b'\\' {
            i += 2;
        } else if is_vis_ident_byte(c) {
            i += 1;
        } else {
            break;
        }
    }
    (&s[start..i.min(b.len())], i.min(b.len()))
}

/// Rightmost compound slice and its subject key for one selector.
fn vis_subject(sel: &str) -> (&str, VisSubject<'_>) {
    let b = sel.as_bytes();
    let n = b.len();
    // Find where the rightmost compound starts: after the last top-level
    // whitespace / `>` / `+` / `~` outside strings, parens and brackets.
    let mut quote = 0u8;
    let mut depth = 0usize;
    let mut start = 0usize;
    let mut i = 0usize;
    while i < n {
        let c = b[i];
        if quote != 0 {
            if c == b'\\' {
                i += 2;
                continue;
            }
            if c == quote {
                quote = 0;
            }
            i += 1;
            continue;
        }
        match c {
            b'"' | b'\'' => {
                quote = c;
                i += 1;
            }
            b'\\' => i += 2,
            b'(' | b'[' => {
                depth += 1;
                i += 1;
            }
            b')' | b']' => {
                depth = depth.saturating_sub(1);
                i += 1;
            }
            b' ' | b'\t' | b'\n' | b'\r' | b'\x0c' | b'>' | b'+' | b'~' if depth == 0 => {
                i += 1;
                while i < n && matches!(b[i], b' ' | b'\t' | b'\n' | b'\r' | b'\x0c' | b'>' | b'+' | b'~')
                {
                    i += 1;
                }
                start = i;
            }
            _ => i += 1,
        }
    }
    let compound = sel[start..].trim();
    let cb = compound.as_bytes();
    let mut id: Option<&str> = None;
    let mut class: Option<&str> = None;
    let mut tag: Option<&str> = None;
    let mut attr: Option<VisSubject<'_>> = None;
    let mut i = 0usize;
    while i < cb.len() {
        match cb[i] {
            b'*' => i += 1,
            b'#' => {
                i += 1;
                let (s, ni) = read_vis_ident(compound, i);
                if !s.is_empty() && id.is_none() {
                    id = Some(s);
                }
                i = ni;
            }
            b'.' => {
                i += 1;
                let (s, ni) = read_vis_ident(compound, i);
                if !s.is_empty() && class.is_none() {
                    class = Some(s);
                }
                i = ni;
            }
            b'[' => {
                let (a, ni) = parse_vis_attr(compound, i + 1);
                if let Some(a) = a {
                    if attr.is_none() {
                        attr = Some(a);
                    }
                }
                i = ni;
            }
            b':' => {
                i += 1;
                if i < cb.len() && cb[i] == b':' {
                    i += 1;
                }
                let (_name, ni) = read_vis_ident(compound, i);
                i = ni;
                if i < cb.len() && cb[i] == b'(' {
                    let mut d = 1usize;
                    i += 1;
                    while i < cb.len() && d > 0 {
                        match cb[i] {
                            b'\\' => i += 2,
                            b'(' => {
                                d += 1;
                                i += 1;
                            }
                            b')' => {
                                d -= 1;
                                i += 1;
                            }
                            _ => i += 1,
                        }
                    }
                }
            }
            b'\\' => i += 2,
            c if is_vis_ident_byte(c) => {
                let (s, ni) = read_vis_ident(compound, i);
                if !s.is_empty() && tag.is_none() {
                    tag = Some(s);
                }
                i = ni;
            }
            _ => i += 1,
        }
    }
    let subject = if let Some(v) = id {
        VisSubject::Id(v)
    } else if let Some(v) = class {
        VisSubject::Class(v)
    } else if let Some(v) = tag {
        VisSubject::Tag(v)
    } else if let Some(a) = attr {
        a
    } else {
        VisSubject::Any
    };
    (compound, subject)
}

fn parse_vis_attr(compound: &str, mut i: usize) -> (Option<VisSubject<'_>>, usize) {
    let b = compound.as_bytes();
    let n = b.len();
    while i < n && b[i].is_ascii_whitespace() {
        i += 1;
    }
    let (name, ni) = read_vis_ident(compound, i);
    i = ni;
    if name.is_empty() {
        // Malformed: skip to ']'.
        while i < n && b[i] != b']' {
            i += 1;
        }
        return (None, (i + 1).min(n));
    }
    while i < n && b[i].is_ascii_whitespace() {
        i += 1;
    }
    if i < n && b[i] == b']' {
        return (
            Some(VisSubject::Attr {
                name,
                op: None,
                value: "",
                case_insensitive: false,
            }),
            i + 1,
        );
    }
    let op = if i < n {
        match b[i] {
            b'=' => {
                i += 1;
                Some(VisAttrOp::Equals)
            }
            b'~' if i + 1 < n && b[i + 1] == b'=' => {
                i += 2;
                Some(VisAttrOp::Includes)
            }
            b'|' if i + 1 < n && b[i + 1] == b'=' => {
                i += 2;
                Some(VisAttrOp::DashMatch)
            }
            b'^' if i + 1 < n && b[i + 1] == b'=' => {
                i += 2;
                Some(VisAttrOp::Prefix)
            }
            b'$' if i + 1 < n && b[i + 1] == b'=' => {
                i += 2;
                Some(VisAttrOp::Suffix)
            }
            b'*' if i + 1 < n && b[i + 1] == b'=' => {
                i += 2;
                Some(VisAttrOp::Substring)
            }
            _ => None,
        }
    } else {
        None
    };
    while i < n && b[i].is_ascii_whitespace() {
        i += 1;
    }
    let mut value = "";
    if i < n {
        if b[i] == b'"' || b[i] == b'\'' {
            let q = b[i];
            i += 1;
            let vs = i;
            while i < n && b[i] != q {
                if b[i] == b'\\' {
                    i += 2;
                } else {
                    i += 1;
                }
            }
            value = &compound[vs..i.min(n)];
            if i < n {
                i += 1;
            }
        } else {
            let vs = i;
            while i < n && !b[i].is_ascii_whitespace() && b[i] != b']' {
                if b[i] == b'\\' {
                    i += 2;
                } else {
                    i += 1;
                }
            }
            value = &compound[vs..i.min(n)];
        }
    }
    while i < n && b[i].is_ascii_whitespace() {
        i += 1;
    }
    let mut case_insensitive = false;
    if i < n && (b[i] == b'i' || b[i] == b'I') {
        case_insensitive = true;
        i += 1;
    } else if i < n && (b[i] == b's' || b[i] == b'S') {
        i += 1;
    }
    while i < n && b[i].is_ascii_whitespace() {
        i += 1;
    }
    if i < n && b[i] == b']' {
        i += 1;
    }
    (
        Some(VisSubject::Attr {
            name,
            op,
            value,
            case_insensitive,
        }),
        i,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn w437a_vis_scan_basic() {
        let css = ".a, .b { color: red; display: none } #x { visibility: hidden !important } \
                   div > span[data-x=y] { display: block } \
                   @media screen { .z { display: none } } \
                   /* .c { display: none } */";
        let rules = scan_visibility_rules(css);
        // W467A: `@media screen` now matches the default screen options, so
        // the `.z` rule is included (was skipped pre-W467A).
        assert_eq!(rules.len(), 4);
        assert_eq!(rules[0].selectors.len(), 2);
        assert_eq!(rules[0].selectors[0].subject, VisSubject::Class("a"));
        assert_eq!(rules[0].selectors[1].subject, VisSubject::Class("b"));
        assert_eq!(rules[0].display.unwrap().value, "none");
        assert!(rules[0].visibility.is_none());
        assert_eq!(rules[1].selectors[0].subject, VisSubject::Id("x"));
        assert_eq!(rules[1].visibility.unwrap().value, "hidden");
        assert!(rules[1].visibility.unwrap().important);
        assert_eq!(rules[2].selectors[0].subject, VisSubject::Tag("span"));
        assert_eq!(rules[2].selectors[0].compound, "span[data-x=y]");
        assert_eq!(rules[2].display.unwrap().value, "block");
        assert_eq!(rules[3].selectors[0].subject, VisSubject::Class("z"));
        assert_eq!(rules[3].display.unwrap().value, "none");
    }

    #[test]
    fn w437a_vis_scan_subject_priority_and_importance() {
        let css = "div.foo > #bar.baz:hover[data-x=\"a\"] { display: none } \
                   .x + .y { visibility: hidden } \
                   .imp { display: block !important; display: flex } \
                   .q { content: \"display:none\"; color: red }";
        let rules = scan_visibility_rules(css);
        assert_eq!(rules.len(), 3);
        assert_eq!(rules[0].selectors[0].subject, VisSubject::Id("bar"));
        assert_eq!(
            rules[0].selectors[0].compound,
            "#bar.baz:hover[data-x=\"a\"]"
        );
        assert_eq!(rules[1].selectors[0].subject, VisSubject::Class("y"));
        let imp = rules[2].display.unwrap();
        assert_eq!(imp.value, "block");
        assert!(imp.important);
    }

    /// KYVELIX-WKA16: `content-visibility: hidden` skips the element's
    /// contents in Chrome, so the scan must report it (it used to be dropped:
    /// the property matched neither `display` nor `visibility`).
    #[test]
    fn wka16_vis_scan_content_visibility() {
        let css = ".cv { content-visibility: hidden } \
                   .both { display: none; content-visibility: hidden } \
                   .x { color: red } \
                   .y { content-visibility: auto }";
        let rules = scan_visibility_rules(css);
        assert_eq!(rules.len(), 3, "{rules:?}");
        assert_eq!(rules[0].content_visibility.unwrap().value, "hidden");
        assert!(rules[0].display.is_none() && rules[0].visibility.is_none());
        assert!(rules[0].hides_subtree() && rules[0].hides_text());
        assert!(rules[1].hides_subtree());
        assert_eq!(rules[2].content_visibility.unwrap().value, "auto");
        assert!(!rules[2].hides_subtree() && !rules[2].hides_text());
        // `visibility: hidden` hides text but not the subtree.
        let vis = scan_visibility_rules(".v { visibility: hidden }");
        assert!(vis[0].hides_text() && !vis[0].hides_subtree());
    }

    #[test]
    fn w437a_vis_scan_nested_and_attr_subject() {
        let css = ".n { color: red; .inner { display: none } visibility: hidden } \
                   a[href^=\"https\"] { display: block } \
                   [data-only] { visibility: collapse } \
                   .invisible { visibility: hidden }";
        let rules = scan_visibility_rules(css);
        assert_eq!(rules.len(), 4);
        assert_eq!(rules[0].selectors[0].subject, VisSubject::Class("n"));
        assert_eq!(rules[0].selectors[0].selector, ".n");
        assert_eq!(rules[0].visibility.unwrap().value, "hidden");
        assert_eq!(
            rules[1].selectors[0].subject,
            VisSubject::Tag("a"),
            "rightmost compound tag wins over its attribute"
        );
        assert!(matches!(rules[2].selectors[0].subject, VisSubject::Attr { .. }));
        assert_eq!(rules[2].visibility.unwrap().value, "collapse");
        assert_eq!(rules[3].visibility.unwrap().value, "hidden");
    }
    #[test]
    fn w441a_has_nested_rules() {
        assert!(!has_nested_rules(""));
        assert!(!has_nested_rules("div { color: red } .x > * { display: none }"));
        assert!(!has_nested_rules("@media screen { .z { display: none } }"));
        assert!(!has_nested_rules("a { content: \"x{y}z\" }"));
        assert!(!has_nested_rules("a { content: 'a\\'b{ }' }"));
        assert!(has_nested_rules(".a { color: red; .b { display: none } }"));
        assert!(has_nested_rules(".a { &:hover { visibility: hidden } }"));
        // Nesting *inside* a top-level at-rule is invisible to both the
        // scanner and the css parser (at-rules are skipped wholesale), so it
        // must not force a materialize.
        assert!(!has_nested_rules("@media x { a { b { color: red } } }"));
        assert!(has_nested_rules("a { color: red } .c { .d { display: block } }"));
    }

    #[test]
    fn w467a_media_width_orientation_print() {
        let css = "@media (max-width: 9999px) { .honeypot { display: none } } \
                   @media (min-width: 2000px) { .wide { display: none } } \
                   @media (orientation: portrait) { .port { visibility: hidden } } \
                   @media print { .pr { display: none } } \
                   @media screen and (max-width: 600px) { .narrow { display: none } } \
                   @media (prefers-color-scheme: dark) { .dark { display: none } } \
                   @media not print { .notprint { display: none } } \
                   @media only screen { .only { display: none } } \
                   @media tv { .tv { display: none } } \
                   @media not tv { .nottv { display: none } }";
        let def = scan_visibility_rules_with(css, &VisScanOptions::default());
        let sels: Vec<&str> = def.rules.iter().map(|r| r.selectors[0].selector).collect();
        assert_eq!(sels, vec![".honeypot", ".notprint", ".only", ".nottv"]);
        assert!(!def.nested_unresolved);

        let opts = VisScanOptions {
            viewport_w: 2400.0,
            viewport_h: 800.0,
            media_type: VisMediaType::Print,
            prefers_color_scheme: VisColorScheme::Dark,
            ..VisScanOptions::default()
        };
        let r = scan_visibility_rules_with(css, &opts);
        let sels: Vec<&str> = r.rules.iter().map(|x| x.selectors[0].selector).collect();
        // 2400x800 landscape, print, dark: max-width yes, min-width 2000 yes,
        // portrait no, print yes, screen no, dark yes, not print no, only
        // screen no, tv no, not tv yes.
        assert_eq!(sels, vec![".honeypot", ".wide", ".pr", ".dark", ".nottv"]);

        let narrow = VisScanOptions {
            viewport_w: 500.0,
            viewport_h: 900.0,
            ..VisScanOptions::default()
        };
        let r = scan_visibility_rules_with(css, &narrow);
        let sels: Vec<&str> = r.rules.iter().map(|x| x.selectors[0].selector).collect();
        // 500x900 portrait screen light: max-width yes, min-width 2000 no,
        // portrait yes, print no, screen+max-width 600 yes, dark no, not print
        // yes, only screen yes, tv no, not tv yes.
        assert_eq!(
            sels,
            vec![".honeypot", ".port", ".narrow", ".notprint", ".only", ".nottv"]
        );
    }

    #[test]
    fn w467a_media_nested_supports_layer() {
        let css = "@media screen { @media (min-width: 100px) { .n1 { display: none } } \
                   @media (min-width: 5000px) { .n2 { display: none } } } \
                   @supports (display: grid) { .s1 { display: none } } \
                   @supports not (display: grid) { .s2 { visibility: hidden } } \
                   @layer base { .l1 { display: none } @layer inner { .l2 { display: none } } } \
                   @layer a, b; \
                   @media screen { @supports (display: flex) { .n3 { display: none } } }";
        let r = scan_visibility_rules_with(css, &VisScanOptions::default());
        let sels: Vec<&str> = r.rules.iter().map(|x| x.selectors[0].selector).collect();
        assert_eq!(sels, vec![".n1", ".s1", ".s2", ".l1", ".l2", ".n3"]);
        assert!(!r.nested_unresolved);
    }

    #[test]
    fn w467a_import_extraction() {
        let css = "@import \"a.css\"; \
                   @import url(b.css) screen and (min-width: 100px); \
                   @import url(\"c.css\") print; \
                   @import url(d.css) layer(base) supports(display: grid) screen; \
                   @import '../up.css' (max-width: 9999px); \
                   @import url(https://cdn.example/x.css); \
                   @import url(/root.css); \
                   @import url(//cdn.example/p.css); \
                   .after { display: none }";
        let opts = VisScanOptions {
            base_url: Some("https://example.com/css/main.css"),
            ..VisScanOptions::default()
        };
        let r = scan_visibility_rules_with(css, &opts);
        assert_eq!(r.imports.len(), 8);
        assert_eq!(r.imports[0].url, "a.css");
        assert_eq!(r.imports[0].resolved, "https://example.com/css/a.css");
        assert_eq!(r.imports[0].media, "");
        assert!(r.imports[0].media_matches);
        assert_eq!(r.imports[1].resolved, "https://example.com/css/b.css");
        assert_eq!(r.imports[1].media, "screen and (min-width: 100px)");
        assert!(r.imports[1].media_matches);
        assert_eq!(r.imports[2].media, "print");
        assert!(!r.imports[2].media_matches);
        assert_eq!(r.imports[3].layer, Some("base"));
        assert_eq!(r.imports[3].supports, Some("display: grid"));
        assert_eq!(r.imports[3].media, "screen");
        assert_eq!(r.imports[4].resolved, "https://example.com/up.css");
        assert_eq!(r.imports[5].resolved, "https://cdn.example/x.css");
        assert_eq!(r.imports[6].resolved, "https://example.com/root.css");
        assert_eq!(r.imports[7].resolved, "https://cdn.example/p.css");
        assert_eq!(r.rules.len(), 1);
        assert_eq!(r.rules[0].selectors[0].selector, ".after");
        // No base URL → raw URL kept.
        let r2 = scan_visibility_rules_with("@import \"a.css\";", &VisScanOptions::default());
        assert_eq!(r2.imports[0].resolved, "a.css");
    }

    #[test]
    fn w467a_skipped_at_rules_and_nested_flag() {
        let css = "@font-face { font-family: X; src: url(x.woff2) } \
                   @keyframes k { from { visibility: hidden } to { visibility: visible } } \
                   @-webkit-keyframes k2 { 0% { display: none } } \
                   @page { margin: 1cm } \
                   .ok { display: none }";
        let r = scan_visibility_rules_with(css, &VisScanOptions::default());
        assert_eq!(r.rules.len(), 1);
        assert_eq!(r.rules[0].selectors[0].selector, ".ok");
        assert!(!r.nested_unresolved);
        assert!(r.imports.is_empty());

        let nested = scan_visibility_rules_with(
            ".a { color: red; .b { display: none } }",
            &VisScanOptions::default(),
        );
        assert!(nested.nested_unresolved);
        let unknown = scan_visibility_rules_with(
            "@unknown { .u { display: none } }",
            &VisScanOptions::default(),
        );
        assert!(unknown.nested_unresolved);
        assert!(unknown.rules.is_empty());
        let media_nested = scan_visibility_rules_with(
            "@media screen { .a { .b { display: none } } }",
            &VisScanOptions::default(),
        );
        assert!(media_nested.nested_unresolved);
    }

    #[test]
    fn w467a_unknown_media_policy_and_ranges() {
        let css = "@media (hover: hover) { .h { display: none } } \
                   @media not (hover: hover) { .nh { display: none } } \
                   @media (width >= 600px) { .r1 { display: none } } \
                   @media (600px <= width <= 1000px) { .r2 { display: none } } \
                   @media (min-resolution: 2dppx) { .hi { display: none } } \
                   @media (prefers-reduced-motion: reduce) { .rm { display: none } }";
        let inc = scan_visibility_rules_with(css, &VisScanOptions::default());
        let sels: Vec<&str> = inc.rules.iter().map(|x| x.selectors[0].selector).collect();
        // 1280x720, dpr 1, no reduced motion: hover unknown→include (also
        // under `not`), r1 yes, r2 no, hi no, rm no.
        assert_eq!(sels, vec![".h", ".nh", ".r1"]);
        let exc = scan_visibility_rules_with(
            css,
            &VisScanOptions {
                unknown_media: VisUnknownMedia::Exclude,
                ..VisScanOptions::default()
            },
        );
        let sels: Vec<&str> = exc.rules.iter().map(|x| x.selectors[0].selector).collect();
        assert_eq!(sels, vec![".r1"]);
        let hi = scan_visibility_rules_with(
            css,
            &VisScanOptions {
                device_pixel_ratio: 2.0,
                prefers_reduced_motion: true,
                ..VisScanOptions::default()
            },
        );
        let sels: Vec<&str> = hi.rules.iter().map(|x| x.selectors[0].selector).collect();
        assert_eq!(sels, vec![".h", ".nh", ".r1", ".hi", ".rm"]);
        let mid = scan_visibility_rules_with(
            css,
            &VisScanOptions {
                viewport_w: 800.0,
                ..VisScanOptions::default()
            },
        );
        let sels: Vec<&str> = mid.rules.iter().map(|x| x.selectors[0].selector).collect();
        assert_eq!(sels, vec![".h", ".nh", ".r1", ".r2"]);
    }

    #[test]
    fn w467a_parity_with_full_parser() {
        let fixture = ".a, .b { color: red; display: none } \
                       #x { visibility: hidden !important } \
                       div > span[data-x=y] { display: block } \
                       .imp { display: block !important; display: flex } \
                       .q { content: \"display:none\"; color: red } \
                       @font-face { font-family: X; src: url(x.woff) } \
                       @keyframes k { from { visibility: hidden } } \
                       @media screen { .m { display: none } }";
        let sheet = crate::StyleSheet::parse_with_mode(fixture, StyleMode::Eager).unwrap();
        let full: Vec<&crate::StyleRule> = sheet
            .rules
            .iter()
            .filter(|r| {
                r.declarations.iter().any(|d| {
                    d.property.eq_ignore_ascii_case("display")
                        || d.property.eq_ignore_ascii_case("visibility")
                })
            })
            .collect();
        let scan = scan_visibility_rules_with(fixture, &VisScanOptions::default());
        // Full parser skips @media; scanner includes the matching @media rule
        // after the flat rules.
        assert_eq!(scan.rules.len(), full.len() + 1);
        for (sr, fr) in scan.rules.iter().zip(full.iter()) {
            assert_eq!(sr.selectors.len(), fr.selectors.len());
            for (ss, fs) in sr.selectors.iter().zip(fr.selectors.iter()) {
                let parsed = crate::parse_selector(ss.selector).unwrap();
                assert_eq!(&parsed, fs);
            }
            let mut fd: Option<(&str, bool)> = None;
            let mut fv: Option<(&str, bool)> = None;
            for d in &fr.declarations {
                if d.property.eq_ignore_ascii_case("display") {
                    if fd.map_or(true, |(_, imp)| !imp || d.important) {
                        fd = Some((d.value.as_str(), d.important));
                    }
                } else if d.property.eq_ignore_ascii_case("visibility") {
                    if fv.map_or(true, |(_, imp)| !imp || d.important) {
                        fv = Some((d.value.as_str(), d.important));
                    }
                }
            }
            assert_eq!(sr.display.map(|d| (d.value, d.important)), fd);
            assert_eq!(sr.visibility.map(|d| (d.value, d.important)), fv);
        }
        assert_eq!(scan.rules.last().unwrap().selectors[0].selector, ".m");
    }
}
