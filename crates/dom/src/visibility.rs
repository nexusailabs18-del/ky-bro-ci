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

use crate::arena::ElementData;
use crate::node::NodeId;
use crate::soa::{DomStore, NodeType};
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

impl crate::Document {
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
