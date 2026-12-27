//! KYVELIX-W410A — DOM-only inline visibility (no CSS engine).
//!
//! Scraping/extraction mode must not run CSS layout or parse stylesheets.
//! The only visibility signal it needs for anti-bot honeypots comes from the
//! element's own inline `style` attribute plus the HTML `hidden` attribute:
//!
//! * `display: none` (any case / whitespace / `!important` / duplicates),
//! * `visibility: hidden | collapse`,
//! * `hidden` attribute (HTML UA rule, `display:none`; always wins),
//! * `aria-hidden` is deliberately NOT visibility.
//!
//! Class- or stylesheet-driven hiding is invisible to this fast path by
//! design: that is the lazy-CSS handoff (a Blueprint honeypot flag or a
//! `getComputedStyle()` call triggers the full CSS path).
//!
//! Cost: O(number of attributes + style attribute length), allocation-free.
//! The parsed flags are cached on the `ElementData` payload keyed by its
//! attribute epoch (bumped by `set_attr`/`remove_attr`) and invalidated by
//! `bump_style_version`, so repeated checks are O(1).

use crate::arena::{ElementData, NodeData};
use crate::node::NodeId;
use crate::soa::{DomStore, NodeType};
use smallvec::SmallVec;
use std::sync::atomic::Ordering;

const FLAG_VISIBLE: u8 = 1 << 0;
const FLAG_DISPLAY_NONE: u8 = 1 << 1;
const FLAG_VISIBILITY_HIDDEN: u8 = 1 << 2;
/// An explicit `visibility: visible|hidden|collapse` declaration exists on
/// this element (used by `is_inline_hidden_subtree` so a descendant's
/// `visibility: visible` can override an ancestor's `visibility: hidden`).
const FLAG_VISIBILITY_EXPLICIT: u8 = 1 << 3;

/// The inline-visibility state of one element (no ancestor inheritance, no
/// stylesheet rules). `visible` is `!(display_none || visibility_hidden)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InlineVisibility {
    pub visible: bool,
    pub display_none: bool,
    pub visibility_hidden: bool,
}

impl InlineVisibility {
    pub const VISIBLE: Self = Self {
        visible: true,
        display_none: false,
        visibility_hidden: false,
    };

    #[inline]
    pub(crate) fn from_flags(flags: u8) -> Self {
        Self {
            visible: flags & FLAG_VISIBLE != 0,
            display_none: flags & FLAG_DISPLAY_NONE != 0,
            visibility_hidden: flags & FLAG_VISIBILITY_HIDDEN != 0,
        }
    }
}

impl Default for InlineVisibility {
    fn default() -> Self {
        Self::VISIBLE
    }
}

#[cfg(test)]
pub(crate) static INLINE_STYLE_PARSE_CALLS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

impl DomStore {
    /// Fast inline-only visibility for `node`.
    ///
    /// Reads ONLY the node's own `style` / `hidden` attributes (no
    /// stylesheets, no ancestor inheritance, no allocation). Non-elements and
    /// vacant ids report visible. Stylesheet/class hiding is intentionally
    /// not consulted — callers that need it must take the lazy CSS path.
    pub fn inline_visibility(&self, id: NodeId) -> InlineVisibility {
        InlineVisibility::from_flags(self.inline_visibility_flags(id))
    }

    /// Internal flag form; low bits follow `FLAG_*`.
    pub fn inline_visibility_flags(&self, id: NodeId) -> u8 {
        let slot = id.0 as usize;
        if self.node_type_array.get(slot).copied() != Some(NodeType::Element) {
            return FLAG_VISIBLE;
        }
        let Some(node) = self.node(id) else {
            return FLAG_VISIBLE;
        };
        let Some(elem) = node.data.as_element() else {
            return FLAG_VISIBLE;
        };
        let cached = elem.inline_vis_cache.load(Ordering::Relaxed);
        if cached & crate::element::INLINE_VIS_CACHE_VALID != 0 {
            return (cached & 0xFF) as u8;
        }
        let flags = parse_element_inline_flags(elem);
        elem.inline_vis_cache
            .store(crate::element::INLINE_VIS_CACHE_VALID | flags as u64, Ordering::Relaxed);
        flags
    }

    /// KYVELIX-W421A: O(1)-per-node visibility state for bulk walks.
    ///
    /// Returns `(display_none, explicit_visibility_hidden)` for an element's
    /// own inline declarations; non-elements return `(false, None)`. Used by
    /// the DFS extractors so they can propagate effective visibility down the
    /// traversal instead of re-walking ancestors per node (identical results
    /// to `is_inline_hidden_subtree`).
    pub fn inline_visibility_own_state(&self, id: NodeId) -> (bool, Option<bool>) {
        if self.node_type_array.get(id.0 as usize).copied() != Some(NodeType::Element) {
            return (false, None);
        }
        let flags = self.inline_visibility_flags(id);
        let display_none = flags & FLAG_DISPLAY_NONE != 0;
        let own_vis = if flags & FLAG_VISIBILITY_EXPLICIT != 0 {
            Some(flags & FLAG_VISIBILITY_HIDDEN != 0)
        } else {
            None
        };
        (display_none, own_vis)
    }

    /// KYVELIX-W421A: effective inline state inherited from `id`'s ancestors:
    /// `(display_none_ancestor, visibility_hidden)`. The nearest explicit
    /// `visibility` declaration wins; `display:none` on any ancestor hides
    /// everything. O(depth), called once per extraction root.
    pub fn ancestor_inline_state(&self, id: NodeId) -> (bool, bool) {
        let mut cur = self.parent(id);
        let mut vis_hidden = false;
        let mut resolved = false;
        while let Some(n) = cur {
            if self.node_type_array.get(n.0 as usize).copied() == Some(NodeType::Element) {
                let flags = self.inline_visibility_flags(n);
                if flags & FLAG_DISPLAY_NONE != 0 {
                    return (true, true);
                }
                if !resolved && flags & FLAG_VISIBILITY_EXPLICIT != 0 {
                    vis_hidden = flags & FLAG_VISIBILITY_HIDDEN != 0;
                    resolved = true;
                }
            }
            cur = self.parent(n);
        }
        (false, vis_hidden)
    }

    /// True when this node's subtree cannot contribute visible content under
    /// the inline-only model: any ancestor (or the node itself) has
    /// `display:none` / `hidden`, or the effective inline `visibility`
    /// (nearest explicit declaration walking up) is `hidden`/`collapse`.
    ///
    /// O(depth), allocation-free. Class/stylesheet rules are not consulted;
    /// the full CSS path handles those once it is lazily enabled.
    pub fn is_inline_hidden_subtree(&self, id: NodeId) -> bool {
        let mut cur = Some(id);
        let mut visibility_resolved = false;
        while let Some(n) = cur {
            if self.node_type_array.get(n.0 as usize).copied() == Some(NodeType::Element) {
                let flags = self.inline_visibility_flags(n);
                // display:none / hidden on any ancestor hides the whole subtree.
                if flags & FLAG_DISPLAY_NONE != 0 {
                    return true;
                }
                if !visibility_resolved && flags & FLAG_VISIBILITY_EXPLICIT != 0 {
                    visibility_resolved = true;
                    if flags & FLAG_VISIBILITY_HIDDEN != 0 {
                        return true;
                    }
                    // Explicit visibility:visible overrides hidden ancestors;
                    // keep walking only for a display:none ancestor.
                }
            }
            cur = self.parent(n);
        }
        false
    }
}

impl DomStore {
    /// KYVELIX-WKA16: **extraction-only** hidden-subtree test for signals that
    /// need no CSS parse and that `InlineVisibility` deliberately ignores
    /// (W410A: honeypot probes must keep answering `aria-hidden` as visible).
    ///
    /// * `aria-hidden="true"` on the element — the standard marker for
    ///   decorative duplicates (icons, mobile menu copies, off-canvas nav)
    ///   that a visible-text payload must not repeat;
    /// * the children of a **closed** `<details>` other than its first
    ///   `<summary>` — the HTML user-agent rule, which pruning by inline
    ///   declarations cannot see.
    ///
    /// O(attrs + first child) per element, allocation-free, no stylesheet or
    /// computed-style consultation. Callers that need Chrome `innerText`
    /// parity (which keeps both) must not use this.
    pub fn extract_ua_hidden(&self, id: NodeId) -> bool {
        let Some(node) = self.node(id) else { return false };
        let Some(el) = node.data.as_element() else { return false };
        for attr in el.attrs.iter() {
            if attr.name.eq_ignore_ascii_case("aria-hidden") {
                let v = attr.value.trim();
                if v.eq_ignore_ascii_case("true") || v == "1" {
                    return true;
                }
            }
        }
        let Some(parent) = self.parent(id) else { return false };
        let Some(pnode) = self.node(parent) else { return false };
        let Some(pel) = pnode.data.as_element() else { return false };
        if !pel.tag_name.eq_ignore_ascii_case("details") {
            return false;
        }
        if pel.attrs.iter().any(|a| a.name.eq_ignore_ascii_case("open")) {
            return false;
        }
        // Only the first element child of a closed `<details>` may be the
        // visible `<summary>`; every other child generates no box.
        let mut first: Option<NodeId> = None;
        if let Some(kids) = self.children(parent) {
            for &c in kids {
                if let Some(cn) = self.node(c) {
                    if cn.is_element() {
                        first = Some(c);
                        break;
                    }
                }
            }
        }
        if first != Some(id) {
            return true;
        }
        !el.tag_name.eq_ignore_ascii_case("summary")
    }
}

// ---------------------------------------------------------------------------
// KYVELIX-WKA47 — extraction-only collapsed-menu heuristic (no CSS fetch)
// ---------------------------------------------------------------------------
//
// WKA30's fidelity audit measured the residual precision defect: extraction
// resolves only *inline* styles plus the UA rules above, so every menu whose
// closed state lives in a **stylesheet** rule (`.dropdown-content{display:none}`,
// `.usagov-mobile-menu{display:none}`, `.invisible{visibility:hidden}`) stays in
// the emitted text. wiki precision 0.635, github 0.475 (WKA30 §M1).
//
// The style-fetch half of the fix is `css::visplan`/cdp (WKA36), which cannot
// help pages whose sheets are cross-origin (github `githubassets.com`, bbc
// `bbci.co.uk`) or when the fetch is off by default. This is the **no-fetch
// complement**: drop subtrees that are *DOM-only identifiable* as collapsed
// overlay panes — a class/id name fragment naming a menu pane **and** the
// link-list shape such a pane always has.
//
// Measured on 11 live pages (Chrome 131 `getComputedStyle` ground truth, every
// text node attributed to its nearest matching ancestor, WKA47 report):
//
// * token set below + shape gate ⇒ **5,536 hidden chars dropped, 0 visible
//   chars dropped** (wiki 3,454, github 1,304, usa.gov 356, vercel 352,
//   kernel 70).
// * rejected by measurement (each costs Chrome-visible text, so NOT shipped):
//   `submenu` (+239 visible), `drawer` (+58 visible), `noprint` (+262),
//   `sr-only`/`visually-hidden` (+322: clip/1px text IS in Chrome's text),
//   `hide` (+9,133), `overlay`/`modal`/`consent`, inline `opacity:0`
//   (+61 visible chars on github), and closed-disclosure (`aria-expanded=false`
//   + `aria-controls`) linkage (+1,598 visible chars on mdn).
//
// Deliberately **extraction-only**: `Document::innerText`, the W410A honeypot
// probes and selector matching keep their exact semantics (a honeypot probe
// must still see `.dropdown` content as present).

/// Class/id **name fragments** that name a collapsed menu/overlay pane in
/// server-rendered markup (see the module comment for the measurement).
pub(crate) const EXTRACT_COLLAPSED_TOKENS: &[&str] = &[
    "dropdown",
    "mobile-menu",
    "mobile-nav",
    "mobile-banner",
    "nav-panel",
];

/// Corroboration: a collapsed pane is a *link list* — at least this many
/// anchors, and at most 25 % of the subtree's words outside them.
const EXTRACT_SHAPE_MIN_LINKS: u32 = 2;
/// Subtree cost ceilings; a bigger subtree just declines the heuristic.
const EXTRACT_SHAPE_MAX_NODES: u32 = 20_000;
const EXTRACT_SHAPE_MAX_WORDS: u32 = 4_000;
/// How many descendant pane candidates the innermost-pane clause inspects.
const EXTRACT_SHAPE_MAX_PANES: usize = 8;

/// Allocation-free ASCII-case-insensitive substring test.
fn contains_ascii_ci(hay: &str, needle: &str) -> bool {
    let h = hay.as_bytes();
    let n = needle.as_bytes();
    if n.is_empty() || h.len() < n.len() {
        return false;
    }
    h.windows(n.len()).any(|w| w.eq_ignore_ascii_case(n))
}

/// Word count with the same definition the browser-side audit used
/// (whitespace-separated runs, NBSP included).
fn count_words(s: &str) -> u32 {
    let mut n = 0u32;
    let mut in_word = false;
    for c in s.chars() {
        if c.is_whitespace() {
            in_word = false;
        } else if !in_word {
            in_word = true;
            n = n.saturating_add(1);
        }
    }
    n
}

impl DomStore {
    /// Cheap half of the WKA47 heuristic: does the element's own `class`/`id`
    /// value contain one of [`EXTRACT_COLLAPSED_TOKENS`]?
    ///
    /// O(attrs × name length), allocation-free, no stylesheet consulted.
    pub fn extract_collapsed_menu_token(&self, id: NodeId) -> bool {
        let Some(node) = self.node(id) else { return false };
        let Some(el) = node.data.as_element() else { return false };
        for attr in el.attrs.iter() {
            let name = attr.name.as_str();
            if name.eq_ignore_ascii_case("class") || name.eq_ignore_ascii_case("id") {
                let value = attr.value.as_str();
                if EXTRACT_COLLAPSED_TOKENS
                    .iter()
                    .any(|tok| contains_ascii_ci(value, tok))
                {
                    return true;
                }
            }
        }
        false
    }

    /// Expensive half (O(subtree), capped): the subtree under `id` is a link
    /// list — `>= 2` anchors and `outside_words * 3 <= inside_words` (i.e. at
    /// most 25 % of the words sit outside a link). `script`/`style`/`template`/
    /// `noscript`/… text does not count as words, matching the extraction
    /// walk's non-rendered rules.
    pub fn extract_collapsed_menu_shape(&self, id: NodeId) -> bool {
        let mut links = 0u32;
        let mut words_in = 0u32;
        let mut words_out = 0u32;
        let mut visited = 0u32;
        let mut stack: SmallVec<[(NodeId, bool); 64]> = SmallVec::new();
        if let Some(children) = self.children(id) {
            for &c in children.iter().rev() {
                stack.push((c, false));
            }
        }
        while let Some((cur, inside_link)) = stack.pop() {
            visited = visited.saturating_add(1);
            if visited > EXTRACT_SHAPE_MAX_NODES {
                return false;
            }
            let Some(node) = self.node(cur) else { continue };
            match &node.data {
                NodeData::Text(text) => {
                    let words = count_words(text.as_str());
                    if words == 0 {
                        continue;
                    }
                    if inside_link {
                        words_in = words_in.saturating_add(words);
                    } else {
                        words_out = words_out.saturating_add(words);
                    }
                    if words_in.saturating_add(words_out) > EXTRACT_SHAPE_MAX_WORDS {
                        return false;
                    }
                }
                NodeData::Element(elem) => {
                    if crate::inner_text::is_non_rendered_tag(elem.tag_name.as_str()) {
                        continue;
                    }
                    let is_anchor = elem.tag_name.eq_ignore_ascii_case("a");
                    if is_anchor {
                        links = links.saturating_add(1);
                    }
                    let next_inside = inside_link || is_anchor;
                    if let Some(children) = self.children(cur) {
                        for &c in children.iter().rev() {
                            stack.push((c, next_inside));
                        }
                    }
                }
                _ => {
                    if let Some(children) = self.children(cur) {
                        for &c in children.iter().rev() {
                            stack.push((c, inside_link));
                        }
                    }
                }
            }
        }
        links >= EXTRACT_SHAPE_MIN_LINKS
            && words_in > 0
            && words_out.saturating_mul(3) <= words_in
    }

    /// Full WKA47 test: token + shape + "innermost pane", i.e. "this element is
    /// a collapsed menu pane" under the DOM-only model. Callers must still gate
    /// on their own extraction-only / stylesheet-present flags.
    ///
    /// The innermost-pane clause is what keeps a *wrapper* intact: a page like
    /// bbc wraps the disclosure trigger (`<button>BBC in other languages</button>`,
    /// Chrome-visible) and the pane in one `…DropdownWrapperStyled` element, so
    /// pruning the wrapper would drop the trigger. When a *descendant* is itself
    /// a matching pane, the wrapper is kept and that pane is pruned on its own
    /// visit instead (measured: bbc 23 visible chars restored, no hidden text
    /// regained — WKA47).
    pub fn extract_collapsed_menu(&self, id: NodeId) -> bool {
        self.extract_collapsed_menu_token(id)
            && self.extract_collapsed_menu_shape(id)
            && !self.has_matching_collapsed_descendant(id)
    }

    /// `true` when a descendant element is itself a collapsed-menu pane
    /// (token + shape); bounded by [`EXTRACT_SHAPE_MAX_NODES`] and
    /// [`EXTRACT_SHAPE_MAX_PANES`].
    fn has_matching_collapsed_descendant(&self, id: NodeId) -> bool {
        let mut candidates: SmallVec<[NodeId; EXTRACT_SHAPE_MAX_PANES]> = SmallVec::new();
        let mut stack: SmallVec<[NodeId; 64]> = SmallVec::new();
        let mut visited = 0u32;
        if let Some(children) = self.children(id) {
            for &c in children.iter().rev() {
                stack.push(c);
            }
        }
        while let Some(cur) = stack.pop() {
            visited = visited.saturating_add(1);
            if visited > EXTRACT_SHAPE_MAX_NODES {
                return false;
            }
            let Some(node) = self.node(cur) else { continue };
            if let Some(elem) = node.data.as_element() {
                if crate::inner_text::is_non_rendered_tag(elem.tag_name.as_str()) {
                    continue;
                }
                if candidates.len() < EXTRACT_SHAPE_MAX_PANES
                    && self.extract_collapsed_menu_token(cur)
                {
                    candidates.push(cur);
                }
            }
            if let Some(children) = self.children(cur) {
                for &c in children.iter().rev() {
                    stack.push(c);
                }
            }
        }
        candidates
            .iter()
            .any(|&c| self.extract_collapsed_menu_shape(c))
    }
}

impl crate::Document {
    /// Mirror of [`DomStore::extract_collapsed_menu_token`].
    pub fn extract_collapsed_menu_token(&self, id: NodeId) -> bool {
        self.arena.extract_collapsed_menu_token(id)
    }

    /// Mirror of [`DomStore::extract_collapsed_menu_shape`].
    pub fn extract_collapsed_menu_shape(&self, id: NodeId) -> bool {
        self.arena.extract_collapsed_menu_shape(id)
    }

    /// Mirror of [`DomStore::extract_collapsed_menu`].
    pub fn extract_collapsed_menu(&self, id: NodeId) -> bool {
        self.arena.extract_collapsed_menu(id)
    }

    /// Mirror of [`DomStore::inline_visibility`] for document-level callers.
    pub fn inline_visibility(&self, id: NodeId) -> InlineVisibility {
        self.arena.inline_visibility(id)
    }

    /// Mirror of [`DomStore::extract_ua_hidden`] (WKA16 extraction-only UA
    /// visibility).
    pub fn extract_ua_hidden(&self, id: NodeId) -> bool {
        self.arena.extract_ua_hidden(id)
    }

    /// Mirror of [`DomStore::is_inline_hidden_subtree`].
    pub fn is_inline_hidden_subtree(&self, id: NodeId) -> bool {
        self.arena.is_inline_hidden_subtree(id)
    }
}

fn parse_element_inline_flags(elem: &ElementData) -> u8 {
    #[cfg(test)]
    INLINE_STYLE_PARSE_CALLS.fetch_add(1, Ordering::Relaxed);

    let mut hidden_attr = false;
    let mut style: Option<&str> = None;
    for attr in elem.attrs.iter() {
        if attr.name.eq_ignore_ascii_case("style") {
            if style.is_none() {
                style = Some(attr.value.as_str());
            }
        } else if attr.name.eq_ignore_ascii_case("hidden") {
            hidden_attr = true;
        }
        // `aria-hidden` is an accessibility annotation, not rendering: ignore.
    }

    let mut st = DeclState::default();
    if let Some(s) = style {
        parse_style_declarations(s, &mut st);
    }

    // The HTML UA rule for `hidden` is `display: none !important`; it wins
    // over any inline author declaration (matches the prelude's
    // getComputedStyle hidden-attribute handling).
    let display_none = hidden_attr || st.display_none;
    let visibility_hidden = st.visibility_hidden;
    let visible = !display_none && !visibility_hidden;

    let mut flags = 0u8;
    if visible {
        flags |= FLAG_VISIBLE;
    }
    if display_none {
        flags |= FLAG_DISPLAY_NONE;
    }
    if visibility_hidden {
        flags |= FLAG_VISIBILITY_HIDDEN;
    }
    if st.visibility_set {
        flags |= FLAG_VISIBILITY_EXPLICIT;
    }
    flags
}

#[derive(Default)]
struct DeclState {
    display_none: bool,
    display_set: bool,
    display_important: bool,
    visibility_hidden: bool,
    visibility_set: bool,
    visibility_important: bool,
}

/// Parse an inline declaration list, applying CSS duplicate / `!important`
/// precedence for the only two properties this fast path cares about.
fn parse_style_declarations(style: &str, st: &mut DeclState) {
    let b = style.as_bytes();
    let n = b.len();
    let mut i = 0usize;
    while i < n {
        // Skip whitespace, stray semicolons and comments.
        loop {
            while i < n && (b[i].is_ascii_whitespace() || b[i] == b';') {
                i += 1;
            }
            if i + 1 < n && b[i] == b'/' && b[i + 1] == b'*' {
                i += 2;
                while i + 1 < n && !(b[i] == b'*' && b[i + 1] == b'/') {
                    i += 1;
                }
                i = if i + 1 < n { i + 2 } else { n };
                continue;
            }
            break;
        }
        if i >= n {
            break;
        }
        // Property name up to ':' (or skip to next ';' if malformed).
        let name_start = i;
        while i < n && b[i] != b':' && b[i] != b';' {
            if i + 1 < n && b[i] == b'/' && b[i + 1] == b'*' {
                i += 2;
                while i + 1 < n && !(b[i] == b'*' && b[i + 1] == b'/') {
                    i += 1;
                }
                i = if i + 1 < n { i + 2 } else { n };
            } else {
                i += 1;
            }
        }
        if i >= n {
            break;
        }
        let name_end = trim_ascii_end(b, name_start, i);
        if b[i] == b';' {
            i += 1;
            continue;
        }
        i += 1; // skip ':'
        let val_start = i;

        // Value up to the next top-level ';' (quotes, comments, parens and
        // brackets protect embedded semicolons such as data: URLs).
        let mut quote: u8 = 0;
        let mut paren: u32 = 0;
        let mut bracket: u32 = 0;
        while i < n {
            let c = b[i];
            if quote != 0 {
                if c == b'\\' && i + 1 < n {
                    i += 2;
                    continue;
                }
                if c == quote {
                    quote = 0;
                }
                i += 1;
                continue;
            }
            if c == b'/' && i + 1 < n && b[i + 1] == b'*' {
                i += 2;
                while i + 1 < n && !(b[i] == b'*' && b[i + 1] == b'/') {
                    i += 1;
                }
                i = if i + 1 < n { i + 2 } else { n };
                continue;
            }
            match c {
                b'"' | b'\'' => quote = c,
                b'(' => paren = paren.saturating_add(1),
                b')' => paren = paren.saturating_sub(1),
                b'[' => bracket = bracket.saturating_add(1),
                b']' => bracket = bracket.saturating_sub(1),
                b';' if paren == 0 && bracket == 0 => break,
                _ => {}
            }
            i += 1;
        }
        let val_end = i;
        if i < n && b[i] == b';' {
            i += 1;
        }

        let name = trim_ascii(&b[name_start..name_end]);
        if name.is_empty() {
            continue;
        }
        if eq_ascii_ci(name, b"display") {
            let Some(kw) = parse_keyword_value(&b[val_start..val_end]) else {
                continue;
            };
            let first = kw.first_token();
            let is_none = eq_ascii_ci(first, b"none");
            let valid = if is_none {
                kw.token_count == 1
            } else {
                is_display_keyword(first)
            };
            if !valid {
                continue;
            }
            // Later normal declarations lose to an earlier !important one;
            // later !important declarations override earlier ones.
            if st.display_set && st.display_important && !kw.important {
                continue;
            }
            st.display_set = true;
            st.display_none = is_none;
            st.display_important = kw.important;
        } else if eq_ascii_ci(name, b"visibility") {
            let Some(kw) = parse_keyword_value(&b[val_start..val_end]) else {
                continue;
            };
            if kw.token_count != 1 {
                continue;
            }
            let first = kw.first_token();
            let is_hidden = eq_ascii_ci(first, b"hidden") || eq_ascii_ci(first, b"collapse");
            let is_visible = eq_ascii_ci(first, b"visible");
            if !is_hidden && !is_visible {
                continue;
            }
            if st.visibility_set && st.visibility_important && !kw.important {
                continue;
            }
            st.visibility_set = true;
            st.visibility_hidden = is_hidden;
            st.visibility_important = kw.important;
        }
    }
}

/// Normalised keyword + trailing `!important` flag. The inline buffer keeps
/// the parser allocation-free; valid `display`/`visibility` values are far
/// shorter than 64 bytes (longer values are simply ignored as invalid).
struct ParsedKeyword {
    buf: [u8; 64],
    len: usize,
    token_count: usize,
    important: bool,
}

impl ParsedKeyword {
    fn first_token(&self) -> &[u8] {
        let s = &self.buf[..self.len];
        match s.iter().position(|&c| c == b' ') {
            Some(p) => &s[..p],
            None => s,
        }
    }
}

fn parse_keyword_value(val: &[u8]) -> Option<ParsedKeyword> {
    let mut buf = [0u8; 64];
    let mut len = 0usize;
    let mut in_token = false;
    let mut pending_space = false;
    let mut i = 0usize;
    while i < val.len() {
        let c = val[i];
        if c == b'/' && i + 1 < val.len() && val[i + 1] == b'*' {
            i += 2;
            while i + 1 < val.len() && !(val[i] == b'*' && val[i + 1] == b'/') {
                i += 1;
            }
            i = if i + 1 < val.len() { i + 2 } else { val.len() };
            if in_token {
                pending_space = true;
                in_token = false;
            }
            continue;
        }
        if c.is_ascii_whitespace() {
            if in_token {
                pending_space = true;
                in_token = false;
            }
            i += 1;
            continue;
        }
        // Quotes / brackets / braces never appear in a display/visibility
        // keyword value; reject the declaration rather than misparse it.
        if matches!(c, b'"' | b'\'' | b'(' | b')' | b'[' | b']' | b'{' | b'}' | b';') {
            return None;
        }
        if pending_space && len > 0 {
            if len >= buf.len() {
                return None;
            }
            buf[len] = b' ';
            len += 1;
            pending_space = false;
        }
        in_token = true;
        if len >= buf.len() {
            return None;
        }
        buf[len] = c.to_ascii_lowercase();
        len += 1;
        i += 1;
    }

    // Strip a trailing `!important` (whitespace allowed around `!` and
    // between `!` and `important`, case already normalised).
    let mut end = len;
    let mut important = false;
    while end > 0 && buf[end - 1] == b' ' {
        end -= 1;
    }
    if end >= 9 && &buf[end - 9..end] == b"important" {
        let mut p = end - 9;
        while p > 0 && buf[p - 1] == b' ' {
            p -= 1;
        }
        if p > 0 && buf[p - 1] == b'!' {
            important = true;
            p -= 1;
            while p > 0 && buf[p - 1] == b' ' {
                p -= 1;
            }
            end = p;
        }
    }
    while end > 0 && buf[end - 1] == b' ' {
        end -= 1;
    }
    if end == 0 {
        return None;
    }
    // Recount tokens after stripping `!important`.
    let mut token_count = 0usize;
    let mut in_tok = false;
    for &c in &buf[..end] {
        if c == b' ' {
            in_tok = false;
        } else if !in_tok {
            in_tok = true;
            token_count += 1;
        }
    }
    Some(ParsedKeyword {
        buf,
        len: end,
        token_count,
        important,
    })
}

fn is_display_keyword(tok: &[u8]) -> bool {
    let Ok(s) = std::str::from_utf8(tok) else {
        return false;
    };
    matches!(
        s,
        "block"
            | "inline"
            | "inline-block"
            | "flex"
            | "inline-flex"
            | "grid"
            | "inline-grid"
            | "table"
            | "inline-table"
            | "table-row"
            | "table-cell"
            | "table-row-group"
            | "table-header-group"
            | "table-footer-group"
            | "table-column"
            | "table-column-group"
            | "table-caption"
            | "list-item"
            | "contents"
            | "flow-root"
            | "flow"
            | "ruby"
            | "ruby-base"
            | "ruby-text"
            | "ruby-base-container"
            | "ruby-text-container"
            | "math"
            | "run-in"
    )
}

fn eq_ascii_ci(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(x, y)| x.eq_ignore_ascii_case(y))
}

fn trim_ascii(mut s: &[u8]) -> &[u8] {
    while let Some((&first, rest)) = s.split_first() {
        if first.is_ascii_whitespace() {
            s = rest;
        } else {
            break;
        }
    }
    while let Some((&last, rest)) = s.split_last() {
        if last.is_ascii_whitespace() {
            s = rest;
        } else {
            break;
        }
    }
    s
}

fn trim_ascii_end(b: &[u8], start: usize, end: usize) -> usize {
    let mut e = end;
    while e > start && b[e - 1].is_ascii_whitespace() {
        e -= 1;
    }
    e
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{parse_html, Document};
    use std::sync::atomic::Ordering;

    #[test]
    fn wka47_collapsed_menu_token_and_shape() {
        // KYVELIX-WKA47 — measured token set + link-list corroboration.
        let doc = parse_html(
            "<html><head><style>.dropdown-content{display:none}</style></head><body>\
             <div id=a class=\"Dropdown__mIjZVL\" data-x=1>\
               <ul><li><a href=/1>Platform</a></li><li><a href=/2>Docs</a></li></ul></div>\
             <nav id=b class=\"usa-nav usagov-mobile-menu\">\
               <ul><li><a href=/1>Home</a></li><li><a href=/2>Topics</a></li>\
               <li><a href=/3>Close</a></li></ul></nav>\
             <div id=c class=\"NavigationDrawer-submenuItem\">\
               <a href=/1>x</a><a href=/2>y</a></div>\
             <div id=d class=\"dropdown\">\
               <ul><li><a href=/1>x</a></li><li><a href=/2>y</a></li></ul>\
               <p>A long descriptive paragraph outside the links that dominates the pane text.</p></div>\
             <div id=e class=\"dropdown-content\"><a href=/1>only one anchor</a></div>\
             <div id=f class=\"contents max-[880px]:hidden\">\
               <a href=/1>a</a><a href=/2>b</a></div>\
             <div id=g class=\"vector-dropdown-content\">\
               <ul><li><a href=/1>Аԥсшәа</a></li><li><a href=/2>Deutsch</a></li></ul></div>\
             <header id=h class=\"body mobile-banner\">\
               <a href=/1>About</a><a href=/2>Contact</a></header>\
             <div id=w class=\"LanguageDropdown-styles__Wrapper\">\
               <button type=button>BBC in other languages</button>\
               <div id=wi class=\"LanguageDropdown-styles__DropdownContentWrapper\">\
                 <a href=/1>Alpha Beta Gamma Delta Epsilon Zeta</a>\
                 <a href=/2>Eta Theta Iota Kappa Lambda Mu</a></div></div>\
             </body></html>",
        );
        let g = |id: &str| doc.get_element_by_id(id).unwrap();
        // token half: class/id name fragments, ASCII-case-insensitive, no
        // camel-case splitting (`NavigationDrawer-submenuItem` is not a token)
        assert!(doc.extract_collapsed_menu_token(g("a")));
        assert!(doc.extract_collapsed_menu_token(g("b")));
        assert!(doc.extract_collapsed_menu_token(g("g")));
        assert!(doc.extract_collapsed_menu_token(g("h")));
        assert!(!doc.extract_collapsed_menu_token(g("c")), "submenu is not in the token set");
        assert!(!doc.extract_collapsed_menu_token(g("f")), "`hidden` utility is not a token");
        // shape half: >= 2 anchors and <= 25 % of words outside links
        assert!(doc.extract_collapsed_menu_shape(g("a")));
        assert!(doc.extract_collapsed_menu_shape(g("b")));
        assert!(doc.extract_collapsed_menu_shape(g("c")), "shape is independent of the token");
        assert!(!doc.extract_collapsed_menu_shape(g("d")), "prose outside links dominates");
        assert!(!doc.extract_collapsed_menu_shape(g("e")), "one anchor is not a link list");
        // innermost pane: a wrapper that holds the (visible) trigger plus a
        // matching pane keeps its own chrome; the pane is pruned on its visit.
        assert!(!doc.extract_collapsed_menu(g("w")), "wrapper with a matching pane is kept");
        assert!(doc.extract_collapsed_menu(g("wi")), "the inner pane is the pane");
        // combined
        assert!(doc.extract_collapsed_menu(g("a")));
        assert!(doc.extract_collapsed_menu(g("b")));
        assert!(!doc.extract_collapsed_menu(g("c")));
        assert!(!doc.extract_collapsed_menu(g("d")));
        assert!(!doc.extract_collapsed_menu(g("e")));
    }

    #[test]
    fn wka47_inline_and_inner_text_semantics_untouched() {
        // The heuristic is extraction-only: the W410A inline model and the
        // `innerText` walk must keep reporting these elements as visible.
        let doc = parse_html(
            "<html><head><style>.x{display:none}</style></head><body>\
             <div id=a class=\"dropdown-content\"><a href=/1>Alpha</a><a href=/2>Beta</a></div>\
             </body></html>",
        );
        let a = doc.get_element_by_id("a").unwrap();
        assert!(doc.inline_visibility(a).visible);
        assert!(!doc.is_inline_hidden_subtree(a));
        assert!(!doc.extract_ua_hidden(a));
        assert!(doc.inner_text(a).contains("Alpha"));
    }

    #[test]
    fn w410a_inline_parser_edges() {
        let doc = parse_html(
            "<html><body>\
             <div id=a style=\"display : none\"></div>\
             <div id=b style=\"DISPLAY:NONE\"></div>\
             <div id=c style=\"display:none!important\"></div>\
             <div id=d style=\"display:none ! important\"></div>\
             <div id=e style=\"visibility: hidden\"></div>\
             <div id=f style=\"VISIBILITY:COLLAPSE\"></div>\
             <div id=g hidden></div>\
             <div id=h aria-hidden=\"true\"></div>\
             <div id=i style=\"display:none; display:block\"></div>\
             <div id=j style=\"display:block; display:none\"></div>\
             <div id=k style=\"display:none!important; display:block\"></div>\
             <div id=l style=\"display:none; display:block!important\"></div>\
             <div id=m style=\"background:url('data:x;display:none'); display:block\"></div>\
             <div id=n style=\"/* display:none */ display:block\"></div>\
             <div id=o style=\"display:none; display:bogus\"></div>\
             </body></html>",
        );
        let g = |id: &str| doc.inline_visibility(doc.get_element_by_id(id).unwrap());
        assert!(!g("a").visible && g("a").display_none);
        assert!(!g("b").visible && g("b").display_none);
        assert!(!g("c").visible && g("c").display_none);
        assert!(!g("d").visible && g("d").display_none);
        assert!(!g("e").visible && g("e").visibility_hidden && !g("e").display_none);
        assert!(!g("f").visible && g("f").visibility_hidden);
        assert!(!g("g").visible && g("g").display_none);
        assert!(g("h").visible, "aria-hidden must not affect visibility");
        assert!(g("i").visible, "later duplicate display:block wins");
        assert!(!g("j").visible);
        assert!(!g("k").visible, "earlier !important wins over later normal");
        assert!(g("l").visible, "later !important override wins");
        assert!(g("m").visible, "semicolon inside url()/quotes is not a delimiter");
        assert!(g("n").visible, "commented-out declaration ignored");
        assert!(!g("o").visible, "invalid duplicate declaration is ignored");
    }

    #[test]
    fn w410a_cache_invalidates_on_style_hidden_and_style_version() {
        let mut doc = Document::new();
        let html = doc.create_element("html");
        let body = doc.create_element("body");
        let _ = doc.append_child(html, body);
        doc.document_children.push(html);
        let el = doc.create_element("div");
        doc.append_child(body, el).unwrap();
        doc.node_mut(el).unwrap().set_attr("style", "display:none");
        assert!(!doc.inline_visibility(el).visible);
        doc.node_mut(el).unwrap().set_attr("style", "display:block");
        assert!(doc.inline_visibility(el).visible);
        doc.node_mut(el).unwrap().remove_attr("style");
        assert!(doc.inline_visibility(el).visible);
        doc.node_mut(el).unwrap().set_attr("hidden", "");
        assert!(!doc.inline_visibility(el).visible);
        doc.node_mut(el).unwrap().remove_attr("hidden");
        assert!(doc.inline_visibility(el).visible);
        // Direct ElementData mutation also bumps the epoch.
        doc.node_mut(el).unwrap().data.as_element_mut().unwrap().set_attr("style", "visibility:hidden");
        assert!(doc.inline_visibility(el).visibility_hidden);
        let _ = doc.bump_style_version(el);
        assert!(doc.inline_visibility(el).visibility_hidden);
    }

    #[test]
    fn w410a_subtree_helper_inherits_and_allows_visibility_override() {
        let mut doc = Document::new();
        let html = doc.create_element("html");
        let body = doc.create_element("body");
        let _ = doc.append_child(html, body);
        doc.document_children.push(html);
        let outer = doc.create_element("div");
        doc.append_child(body, outer).unwrap();
        doc.node_mut(outer).unwrap().set_attr("style", "display:none");
        let inner = doc.create_element("span");
        doc.append_child(outer, inner).unwrap();
        assert!(doc.is_inline_hidden_subtree(inner), "display:none ancestor prunes");
        doc.node_mut(outer).unwrap().set_attr("style", "visibility:hidden");
        assert!(doc.is_inline_hidden_subtree(inner), "visibility inherited");
        doc.node_mut(inner).unwrap().set_attr("style", "visibility:visible");
        assert!(!doc.is_inline_hidden_subtree(inner), "child visibility:visible overrides");
        doc.node_mut(outer).unwrap().set_attr("style", "display:none; visibility:visible");
        assert!(doc.is_inline_hidden_subtree(inner), "display:none still prunes");
    }

    #[test]
    fn w410a_selector_matching_never_parses_inline_style_or_css() {
        let mut doc = parse_html(
            "<html><head><style>.secret{display:none}</style></head><body>\
             <div id=root class=secret><span class=x data-k=v></span>\
             <em style=\"display:none\" class=honeypot></em></div></body></html>",
        );
        let _ = &mut doc;
        INLINE_STYLE_PARSE_CALLS.store(0, Ordering::Relaxed);
        let a = doc.query_selector_all(".secret").unwrap();
        let b = doc.query_selector_all("#root > span.x").unwrap();
        let c = doc.query_selector_all(".honeypot").unwrap();
        let d = doc.query_selector_all("[style]").unwrap();
        let e = doc.query_selector_all("div > span:nth-child(1):not(.nope)").unwrap();
        assert_eq!(a.len(), 1);
        assert_eq!(b.len(), 1);
        assert_eq!(c.len(), 1, "selector matching ignores visibility/CSS");
        assert_eq!(d.len(), 1);
        assert_eq!(e.len(), 1);
        assert_eq!(
            INLINE_STYLE_PARSE_CALLS.load(Ordering::Relaxed),
            0,
            "querySelector/querySelectorAll must not touch the style parser"
        );
        // Instrumentation sanity check: the fast path does increment on use.
        let hp = doc.get_element_by_id("root").unwrap();
        let _ = doc.inline_visibility(hp);
        assert_eq!(INLINE_STYLE_PARSE_CALLS.load(Ordering::Relaxed), 1);
        let _ = doc.inline_visibility(hp);
        assert_eq!(
            INLINE_STYLE_PARSE_CALLS.load(Ordering::Relaxed),
            1,
            "second call is served from the ElementData cache"
        );
    }
}
