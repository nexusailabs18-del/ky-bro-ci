//! KYVELIX-W758A — `innerText` (html "rendered text collection") for the
//! DOM-only / extraction realm.
//!
//! Before this module the extraction (native-DOM) realm answered
//! `element.innerText` from [`Document::collect_text_into_cached`], i.e. it
//! returned a *textContent-like* concatenation of every text node in the
//! subtree: `<script>`/`<style>` source was included and no line break was
//! ever emitted between blocks. Measured with the W748A fixture corpus
//! (`/tmp/opencode/w748a/fx`, Chrome 131 on the same httpd):
//!
//! * `c1_textcontent_clear.html` — Chrome 65 chars
//!   `"HYDRATED-HEADING\n\nHYDRATED-PARA\n\nc1-textContent-clear-then-append"`,
//!   engine 307 chars (`"HYDRATED-HEADINGHYDRATED-PARA"` + the inline script);
//! * `c7_deep_ssr.html` — Chrome 2589 (`"DEEP-0\nDEEP-1\n…"`), engine 2414
//!   (every line glued together);
//! * every page whose visible text is 0 (YouTube/BBC SSR shells) reported tens
//!   of KB of *script* text instead of visible text.
//!
//! The implementation follows the html spec's innerText steps closely enough to
//! be byte-identical with Chrome for block layout:
//!
//! 1. *not being rendered* (the element itself, or `display:none`, `hidden`,
//!    `<script>`/`<style>`/`<head>`/…, a closed `<dialog>`, `<noscript>` with
//!    scripting on, a detached element) → `textContent` (spec step 1), or
//!    nothing when met inside a subtree;
//!    A *rendered* replaced box (`canvas`, `video`, `audio[controls]`,
//!    `iframe`) is the opposite case: the element generates a box, but its
//!    children are fallback content that never renders, so they contribute no
//!    text (the element's own `innerText` is then `""`, not its textContent);
//! 2. each block-level box contributes a *required line break count* of 2 for
//!    `<p>` and 1 for any other block-level box, emitted both before and after
//!    its children; a run of adjacent counts collapses to the maximum (so
//!    `<h1>x</h1><p>y</p>` is `"x\n\ny"` and `<div>a</div><div>b</div>` is
//!    `"a\nb"`);
//! 3. `<br>` is one LF, a table-cell box ends with a TAB unless it is the last
//!    cell of its row, a table-row box ends with an LF unless it is the last
//!    row of its table;
//! 4. collapsible whitespace is collapsed to one space and removed at line
//!    edges, except inside `white-space: pre*` (the UA default for
//!    `<pre>`/`<listing>`/`<xmp>`/`<plaintext>`/`<textarea>`).
//!
//! No CSS engine and no stylesheet is consulted (extraction mode never parses
//! stylesheets): only the element's own inline `display`/`white-space`
//! declarations plus the UA default display table, exactly like the inline
//! visibility model of `visibility.rs`.

use crate::arena::{ElementData, NodeData};
use crate::node::NodeId;
use crate::soa::NodeType;
use crate::Document;
use smallvec::SmallVec;

/// UA-default box kind for a tag (html rendering §15).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Kind {
    /// Inline box (or nothing block-specific applies).
    Inline,
    /// Block-level box; the value is the required line break count (1, or 2
    /// for `<p>`).
    Block(u8),
    /// `display: none` — the subtree contributes no rendered text.
    NoBox,
    /// A rendered replaced box (`canvas`/`video`/`audio`/`iframe`) whose
    /// children are fallback content and therefore generate no boxes.
    NoChildren,
    /// `table-cell`: a TAB separator after every cell but the last in its row.
    Cell,
    /// `table-row`: an LF separator after every row but the last in its table.
    Row,
}

/// UA default display of `tag` (tag names are already lowercase).
fn ua_kind(tag: &str) -> Kind {
    match tag {
        // The one block-level box the html spec gives two line breaks.
        "p" => Kind::Block(2),
        // `display: none` in the UA sheet, or "not being rendered".
        "script" | "style" | "template" | "noscript" | "head" | "title" | "meta" | "link" | "base"
        | "noframes" | "noembed" | "param" | "datalist" | "area" | "track" | "source" | "col"
        | "colgroup" | "rp" => Kind::NoBox,
        "table" | "caption" => Kind::Block(1),
        // Replaced boxes: the element itself is rendered, its children are
        // fallback content and never generate a box (`audio` is only one of
        // these when it has `controls`, handled in `kind_and_pre`;
        // `object`/`embed` fallback is conditional on the resource, so it is
        // deliberately not modelled here).
        "canvas" | "video" | "audio" | "iframe" => Kind::NoChildren,
        "td" | "th" => Kind::Cell,
        "tr" => Kind::Row,
        // Block-level boxes (css-display: block / list-item / flow-root …).
        "html" | "body" | "address" | "article" | "aside" | "blockquote" | "center" | "details"
        | "dialog" | "dir" | "div" | "dl" | "dd" | "dt" | "fieldset" | "figcaption" | "figure"
        | "footer" | "form" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6" | "header" | "hgroup"
        | "hr" | "legend" | "li" | "listing" | "main" | "marquee" | "menu" | "nav" | "ol"
        | "plaintext" | "pre" | "search" | "section" | "summary" | "ul" | "xmp" | "optgroup" => {
            Kind::Block(1)
        }
        _ => Kind::Inline,
    }
}

/// `white-space: pre*` UA defaults (`pre`, `listing`, `xmp`, `plaintext`, and
/// `textarea`'s `pre-wrap`).
fn ua_ws_pre(tag: &str) -> bool {
    matches!(tag, "pre" | "listing" | "xmp" | "plaintext" | "textarea")
}

/// `true` for a `white-space` value that preserves whitespace runs.
fn ws_is_pre(value: &str) -> bool {
    let v = value.trim();
    v.eq_ignore_ascii_case("pre")
        || v.eq_ignore_ascii_case("pre-wrap")
        || v.eq_ignore_ascii_case("break-spaces")
}

/// A CSS-collapsible whitespace character (under `white-space: normal`).
#[inline]
fn is_collapsible(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\r' | '\u{0C}')
}

/// Inline-`style` display tags (`inline_style_display`).
const D_INLINE: u8 = 0;
const D_BLOCK: u8 = 1;
const D_NONE: u8 = 2;
const D_CELL: u8 = 3;
const D_ROW: u8 = 4;

/// Read `display` / `white-space` out of the element's own inline `style`
/// attribute (no stylesheet). `display` is returned as a small tag; the last
/// declaration wins, like the CSS cascade inside one declaration block.
fn inline_style_display(elem: &ElementData) -> (Option<u8>, Option<&str>) {
    let Some(style) = elem.get_attr("style") else {
        return (None, None);
    };
    if style.is_empty() {
        return (None, None);
    }
    let mut display: Option<u8> = None;
    let mut ws: Option<&str> = None;
    for decl in style.split(';') {
        let Some((name, value)) = decl.split_once(':') else {
            continue;
        };
        let name = name.trim();
        let value = value.trim();
        if value.is_empty() {
            continue;
        }
        if name.eq_ignore_ascii_case("display") {
            let v = value.split_whitespace().next().unwrap_or("");
            display = Some(if v.eq_ignore_ascii_case("none") {
                D_NONE
            } else if v.eq_ignore_ascii_case("table-cell") {
                D_CELL
            } else if v.eq_ignore_ascii_case("table-row") {
                D_ROW
            } else if v.eq_ignore_ascii_case("block")
                || v.eq_ignore_ascii_case("list-item")
                || v.eq_ignore_ascii_case("flex")
                || v.eq_ignore_ascii_case("grid")
                || v.eq_ignore_ascii_case("flow-root")
                || v.eq_ignore_ascii_case("table")
                || v.eq_ignore_ascii_case("table-caption")
            {
                D_BLOCK
            } else {
                D_INLINE
            });
        } else if name.eq_ignore_ascii_case("white-space") {
            ws = Some(value);
        }
    }
    (display, ws)
}

/// One collected item (the html spec's innerText "items" list). `Text` holds a
/// byte range into the pass-local text buffer so a page-sized subtree costs one
/// allocation instead of one per text node.
#[derive(Clone, Copy)]
pub(crate) enum Item {
    Text(u32, u32, bool),
    /// Required line break count.
    Rlc(u8),
    /// `<br>`.
    Br,
    /// Table-cell separator.
    Tab,
    /// Table-row separator.
    Lf,
}

/// The non-text half of [`Item`], as emitted by a caller-owned walk (the
/// extraction walk in `extract.rs` shares this so both text paths render with
/// exactly the same block/table rules).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Sep {
    Rlc(u8),
    Br,
    Tab,
    Lf,
}

impl Sep {
    #[inline]
    fn item(self) -> Item {
        match self {
            Sep::Rlc(n) => Item::Rlc(n),
            Sep::Br => Item::Br,
            Sep::Tab => Item::Tab,
            Sep::Lf => Item::Lf,
        }
    }
}

/// Box kind + `white-space: pre*` state for `elem`, given the inherited
/// `pre` state of its parent. The inline `style` declaration wins over the UA
/// default (exactly like the visibility model of `visibility.rs`).
pub(crate) fn kind_and_pre(elem: &ElementData, inherited_pre: bool) -> (Kind, bool) {
    let tag = elem.tag_name.as_str();
    let (disp, ws) = inline_style_display(elem);
    let kind = match disp {
        Some(D_NONE) => Kind::NoBox,
        Some(D_CELL) => Kind::Cell,
        Some(D_ROW) => Kind::Row,
        Some(D_BLOCK) => {
            if tag == "p" {
                Kind::Block(2)
            } else {
                Kind::Block(1)
            }
        }
        Some(_) => Kind::Inline,
        None => {
            // `audio:not([controls])` is `display: none` in the UA sheet.
            if tag == "audio" && elem.get_attr("controls").is_none() {
                Kind::NoBox
            } else {
                ua_kind(tag)
            }
        }
    };
    let pre = match ws {
        Some(w) => ws_is_pre(w),
        None => ua_ws_pre(tag) || inherited_pre,
    };
    (kind, pre)
}

/// Rendered-text accumulator shared by [`Document::inner_text_into`] and the
/// extraction walk (`extract::walk_extract`).
///
/// `buf` holds the raw text-node bytes, `items` the spec item list, so the
/// final string is produced once by [`flatten_into`] (no per-text-node
/// allocation). `normalize` collapses the *rendered* result to single spaces
/// and trims it (`normalize_whitespace` option / `JS norm()` parity), `max`
/// truncates on a char boundary.
pub(crate) struct RenderedAccum {
    buf: String,
    items: Vec<Item>,
    count: usize,
    normalize: bool,
    max: Option<usize>,
}

impl RenderedAccum {
    pub(crate) fn new(buf: String, normalize: bool, max: Option<usize>) -> Self {
        Self {
            buf,
            items: Vec::new(),
            count: 0,
            normalize,
            max,
        }
    }

    /// Append one text node's bytes (empty text contributes no item).
    pub(crate) fn push_text(&mut self, s: &str, pre: bool) {
        if s.is_empty() {
            return;
        }
        let start = self.buf.len() as u32;
        self.buf.push_str(s);
        let end = self.buf.len() as u32;
        self.items.push(Item::Text(start, end, pre));
        self.count += 1;
    }

    /// Append a block/`<br>`/table separator.
    pub(crate) fn push_sep(&mut self, sep: Sep) {
        self.items.push(sep.item());
    }

    /// Flatten directly into `out` (no intermediate String). Used by
    /// `innerText`, where the caller already owns the destination and neither
    /// normalization nor truncation applies. Returns the contributing count.
    pub(crate) fn finish_into(self, out: &mut String) -> usize {
        out.clear();
        flatten_into(&self.items, &self.buf, out);
        self.count
    }

    /// Flatten into the rendered string. Returns `(text, truncated)`.
    ///
    /// The result inherits the donor buffer's capacity (`text_out` is the
    /// caller's reusable buffer in `extract_document_into`), so repeated
    /// extractions keep their allocation-reuse contract even when a smaller
    /// document follows a bigger one.
    pub(crate) fn finish(self) -> (String, bool) {
        let cap = self.buf.capacity();
        let mut out = String::with_capacity(cap);
        flatten_into(&self.items, &self.buf, &mut out);
        let mut truncated = false;
        if self.normalize {
            out = collapse_to_spaces(&out, cap);
        }
        if let Some(max) = self.max {
            if out.len() > max {
                let mut end = max;
                while end > 0 && !out.is_char_boundary(end) {
                    end -= 1;
                }
                out.truncate(end);
                truncated = true;
            }
        }
        (out, truncated)
    }
}

/// Collapse every collapsible whitespace run (including the rendered line
/// breaks and table tabs) to one space and trim — the `normalize_whitespace`
/// contract. `&nbsp;` is *not* whitespace (css-text), so it survives.
fn collapse_to_spaces(s: &str, cap: usize) -> String {
    let mut out = String::with_capacity(cap.max(s.len()));
    let mut pending = false;
    for ch in s.chars() {
        if is_collapsible(ch) {
            pending = !out.is_empty();
        } else {
            if pending {
                out.push(' ');
                pending = false;
            }
            out.push(ch);
        }
    }
    out
}


/// DFS step: visit a node, or emit a trailing item once its subtree is done
/// (the "before and after the children" half of the spec's block rule).
#[derive(Clone, Copy)]
enum Step {
    Node(NodeId, bool, bool),
    Emit(Sep),
}

impl Document {
    /// Render `id`'s subtree the way Chrome's `innerText` getter does and
    /// append it to `out` (cleared first). Returns the number of text nodes
    /// that contributed.
    pub fn inner_text_into(&self, id: NodeId, out: &mut String) -> usize {
        out.clear();
        if !self.arena.is_live(id) {
            return 0;
        }
        let Some(node) = self.node(id) else {
            return 0;
        };
        // Spec step 1: an element that is not being rendered answers its
        // textContent. `noscript` answers "" (its content is raw text and
        // scripting is enabled).
        if let Some(elem) = node.data.as_element() {
            let tag = elem.tag_name.as_str();
            if tag == "noscript" {
                return 0;
            }
            let closed_dialog = tag == "dialog" && elem.get_attr("open").is_none();
            if kind_and_pre(elem, false).0 == Kind::NoBox
                || self.arena.inline_visibility(id).display_none
                || closed_dialog
                || !self.is_connected_to_document(id)
            {
                // Spec step 1 returns the element's textContent verbatim.
                let mut s = String::new();
                self.text_content_into(id, &mut s);
                out.push_str(&s);
                return 0;
            }
        }
        let (anc_dn, anc_vh) = self.arena.ancestor_inline_state(id);
        if anc_dn {
            let mut s = String::new();
            self.text_content_into(id, &mut s);
            out.push_str(&s);
            return 0;
        }
        let mut acc = RenderedAccum::new(String::new(), false, None);
        let mut stack: SmallVec<[Step; 128]> = SmallVec::new();
        stack.push(Step::Node(id, false, anc_vh));
        while let Some(step) = stack.pop() {
            let (cur, pre, hidden) = match step {
                Step::Emit(sep) => {
                    acc.push_sep(sep);
                    continue;
                }
                Step::Node(n, pre, hidden) => (n, pre, hidden),
            };
            let Some(node) = self.node(cur) else { continue };
            match &node.data {
                NodeData::Text(text) => {
                    if hidden {
                        continue;
                    }
                    acc.push_text(text, pre);
                }
                NodeData::Element(elem) => {
                    let (dn, own_vis) = self.arena.inline_visibility_own_state(cur);
                    if dn {
                        continue;
                    }
                    let hidden = own_vis.unwrap_or(hidden);
                    let tag = elem.tag_name.as_str();
                    let (kind, pre) = kind_and_pre(elem, pre);
                    // A replaced box's children are fallback content: they
                    // generate no box, so they contribute no rendered text
                    // (the box itself is still rendered).
                    if kind == Kind::NoBox || kind == Kind::NoChildren {
                        continue;
                    }
                    if tag == "dialog" && elem.get_attr("open").is_none() {
                        continue;
                    }
                    if tag == "br" {
                        acc.push_sep(Sep::Br);
                        continue;
                    }
                    if let Kind::Block(n) = kind {
                        acc.push_sep(Sep::Rlc(n));
                        stack.push(Step::Emit(Sep::Rlc(n)));
                    } else if kind == Kind::Cell {
                        if self.cell_has_next(cur) {
                            stack.push(Step::Emit(Sep::Tab));
                        }
                    } else if kind == Kind::Row {
                        if self.row_has_next(cur) {
                            stack.push(Step::Emit(Sep::Lf));
                        }
                    }
                    if let Some(children) = self.children(cur) {
                        for &c in children.iter().rev() {
                            stack.push(Step::Node(c, pre, hidden));
                        }
                    }
                }
                NodeData::DocumentFragment => {
                    if let Some(children) = self.children(cur) {
                        for &c in children.iter().rev() {
                            stack.push(Step::Node(c, pre, hidden));
                        }
                    }
                }
                _ => {}
            }
        }
        acc.finish_into(out)
    }

    /// `element.innerText` (owned result).
    pub fn inner_text(&self, id: NodeId) -> String {
        let mut out = String::new();
        self.inner_text_into(id, &mut out);
        out
    }

    /// `true` when `id`'s ancestor chain reaches the document element (a
    /// detached element is "not being rendered" ⇒ innerText = textContent).
    fn is_connected_to_document(&self, id: NodeId) -> bool {
        let Some(root) = self.document_element() else {
            return false;
        };
        let mut cur = Some(id);
        while let Some(n) = cur {
            if n == root {
                return true;
            }
            cur = self.parent(n);
        }
        false
    }

    /// KYVELIX-WKA3: position just past `id` within its parent's child slice,
    /// read from the O(1) `child_index` column instead of scanning the
    /// children from the start. `cell_has_next`/`row_has_next` used to rescan
    /// every preceding sibling for each row/cell, which is O(R²) in the number
    /// of rows of a table (measured: a 32 000-row table cost 386 ms of
    /// extraction, a same-size non-table tree only 37 ms). Starting the scan
    /// at the node's own index makes the common case (the next sibling is the
    /// next row/cell) O(1). Falls back to a linear scan — and then to the end,
    /// matching the old "scan until `id` is seen, then nothing" behaviour when
    /// `id` is absent — so the separator output stays byte-identical.
    fn after_child_index(&self, children: &[NodeId], id: NodeId) -> usize {
        let i = self.arena.child_index(id) as usize;
        if i < children.len() && children[i] == id {
            return i + 1;
        }
        match children.iter().position(|&c| c == id) {
            Some(i) => i + 1,
            None => children.len(),
        }
    }

    /// Is there another `table-cell` box after `id` in its row?
    pub(crate) fn cell_has_next(&self, id: NodeId) -> bool {
        let Some(parent) = self.parent(id) else {
            return false;
        };
        let Some(children) = self.children(parent) else {
            return false;
        };
        let start = self.after_child_index(children, id);
        for &c in &children[start..] {
            if self.is_table_box(c, Kind::Cell) {
                return true;
            }
        }
        false
    }

    /// Is there another `table-row` box after `id` in the same table? Walks
    /// following siblings and their following siblings up to the table box
    /// (a nested table's rows do not join the outer one).
    pub(crate) fn row_has_next(&self, id: NodeId) -> bool {
        let mut n = id;
        loop {
            let Some(parent) = self.parent(n) else {
                return false;
            };
            if let Some(children) = self.children(parent) {
                let start = self.after_child_index(children, n);
                for &c in &children[start..] {
                    if self.row_inside(c) {
                        return true;
                    }
                }
            }
            // Stop at the table box: rows of a nested table do not join it.
            if self.is_table_tag(parent) {
                return false;
            }
            n = parent;
        }
    }

    fn is_table_tag(&self, id: NodeId) -> bool {
        let tag = self.node(id).and_then(|n| n.tag_name()).unwrap_or("");
        tag == "table"
    }

    /// Effective box kind for the separator helpers (inline `display`, else UA).
    fn box_kind(&self, id: NodeId) -> Kind {
        let Some(node) = self.node(id) else {
            return Kind::Inline;
        };
        let Some(elem) = node.data.as_element() else {
            return Kind::Inline;
        };
        let (disp, _) = inline_style_display(elem);
        match disp {
            Some(D_NONE) => Kind::NoBox,
            Some(D_CELL) => Kind::Cell,
            Some(D_ROW) => Kind::Row,
            Some(D_BLOCK) => Kind::Block(1),
            Some(_) => Kind::Inline,
            None => ua_kind(elem.tag_name.as_str()),
        }
    }

    fn is_table_box(&self, id: NodeId, want: Kind) -> bool {
        self.box_kind(id) == want
    }

    /// Does the box `id` contain a table-row box (i.e. is a row or a row
    /// group)? A nested table is its own table box.
    fn row_inside(&self, id: NodeId) -> bool {
        match self.box_kind(id) {
            Kind::Row => true,
            Kind::Block(_) if self.is_table_tag(id) => false,
            _ => {
                let Some(children) = self.children(id) else {
                    return false;
                };
                children.iter().any(|&c| {
                    self.arena.node_type(c) == Some(NodeType::Element) && self.row_inside(c)
                })
            }
        }
    }
}

/// html spec "get the text steps" flattening + css-text white-space
/// processing, written straight into `out`:
///
/// 1. drop empty text items;
/// 2. drop the leading and trailing runs of required line breaks;
/// 3. replace every remaining run with `max(count)` LFs;
/// 4. collapse collapsible whitespace to one space and remove it at line
///    edges (skipped for `white-space: pre*` runs).
fn flatten_into(items: &[Item], buf: &str, out: &mut String) {
    // Step 1 + 2: find the first/last item that survives.
    let keep = |it: &Item| -> bool { !matches!(it, Item::Text(s, e, _) if s == e) };
    let mut lo = 0usize;
    let mut hi = items.len();
    while lo < hi && (!keep(&items[lo]) || matches!(items[lo], Item::Rlc(_))) {
        lo += 1;
    }
    while hi > lo && (!keep(&items[hi - 1]) || matches!(items[hi - 1], Item::Rlc(_))) {
        hi -= 1;
    }
    let slice = &items[lo..hi];
    out.reserve(buf.len());
    let mut pending_space = false;
    let mut at_line_start = true;
    let mut i = 0usize;
    while i < slice.len() {
        match slice[i] {
            Item::Rlc(_) => {
                // Step 3: a run of counts becomes max(count) LFs.
                let mut max = 0u8;
                while i < slice.len() {
                    match slice[i] {
                        Item::Rlc(n) => {
                            if n > max {
                                max = n;
                            }
                            i += 1;
                        }
                        _ => break,
                    }
                }
                for _ in 0..max {
                    out.push('\n');
                }
                pending_space = false;
                at_line_start = true;
                continue;
            }
            Item::Text(start, end, pre) => {
                let text = &buf[start as usize..end as usize];
                if pre {
                    if pending_space {
                        out.push(' ');
                        pending_space = false;
                    }
                    out.push_str(text);
                    if !text.is_empty() {
                        at_line_start = text.ends_with('\n');
                    }
                } else {
                    for ch in text.chars() {
                        if is_collapsible(ch) {
                            if !at_line_start {
                                pending_space = true;
                            }
                        } else {
                            if pending_space {
                                out.push(' ');
                                pending_space = false;
                            }
                            out.push(ch);
                            at_line_start = false;
                        }
                    }
                }
                i += 1;
                continue;
            }
            Item::Br | Item::Lf => {
                out.push('\n');
                pending_space = false;
                at_line_start = true;
            }
            Item::Tab => {
                out.push('\t');
                pending_space = false;
                at_line_start = true;
            }
        }
        i += 1;
    }
    // A trailing collapsible run never survives (it is at a line edge).
}

/// `true` for an element that never generates a box (`display: none` in the UA
/// sheet) — its text content is never visible text.
pub(crate) fn is_non_rendered_tag(tag: &str) -> bool {
    matches!(ua_kind(tag), Kind::NoBox)
}

/// `true` for a rendered replaced box whose children are fallback content
/// (`canvas`/`video`/`iframe`, and `audio` with `controls`). The element
/// itself is visible; its subtree never renders.
pub(crate) fn renders_no_children(tag: &str) -> bool {
    matches!(ua_kind(tag), Kind::NoChildren)
}
