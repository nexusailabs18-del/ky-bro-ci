//! CSSOM View offset geometry (W122A).
//!
//! Answers the CSSOM View geometry members from a laid-out M2 box tree:
//!
//! * [`offset_geometry`] — `offsetLeft`/`offsetTop` (relative to the
//!   offsetParent's padding edge), `offsetWidth`/`offsetHeight` (border box),
//!   `clientLeft`/`clientTop` (border width), `clientWidth`/`clientHeight`
//!   (padding box), `scrollWidth`/`scrollHeight` (scrolling area) and the
//!   resolved `offsetParent`.
//! * [`bounding_client_rect`] — `getBoundingClientRect`, i.e. the border-box
//!   rect relative to the initial containing block.
//!
//! ## Box geometry model
//!
//! The M2 pass stores, per box, the **padding box** in `rect`: the origin is
//! the padding-box origin and the size is `content + padding` (the M2 pass
//! does not reserve space for the border — children start at
//! `rect.x + padding.left`). The border/padding edges live in
//! [`crate::LayoutBox::meta`]. All CSSOM View math is derived here so the M2
//! `rect` semantics — and every existing golden — stay untouched:
//!
//! ```text
//! offsetWidth  = rect.width  + border.left + border.right
//! offsetHeight = rect.height + border.top  + border.bottom
//! clientWidth  = rect.width          (padding box)
//! clientHeight = rect.height         (padding box)
//! clientLeft   = border.left         clientTop = border.top
//! padding box  = origin (rect.x, rect.y), size (rect.width, rect.height)
//! border box   = origin (rect.x - border.left, rect.y - border.top),
//!               size (offsetWidth, offsetHeight)
//! ```
//!
//! Note that the border box therefore extends *before* `rect.x/y`: the M2
//! pass paints the border outside the padding box instead of reserving space
//! for it. With `border-width: 0` (the common case, and every existing
//! golden) the two boxes coincide.
//!
//! ## Known limitations (M2 pass)
//!
//! * Transforms are not modelled, so `getBoundingClientRect` returns the
//!   untransformed border box (the spec's "ignoring any transforms" clause for
//!   `offsetLeft`/`offsetTop` is honoured for free).
//! * `position: absolute`/`fixed` boxes are taken out of flow and positioned
//!   against their containing block by the layout pass (W126A), so their
//!   geometry here is the real positioned geometry. `relative`/`sticky` boxes
//!   stay in flow and are offset from their static position. Out-of-flow
//!   children keep the geometry they were laid out with before the parent's
//!   automatic size was resolved (M2 does not re-layout).
//! * No scroll offset is modelled: document coordinates and viewport
//!   coordinates coincide (scroll position is always 0), so a `sticky` box is
//!   reported at its scroll-0 offset.
//! * `client*` is zero for inline-level boxes, per spec. W162A gave
//!   `inline-block` its own [`crate::Display::InlineBlock`] variant, so only a
//!   plain `inline` box is under-reported now.
//! * No scrollbars are modelled, so `client*` does not subtract scrollbar
//!   gutters and `clientLeft`/`clientTop` are the bare border widths.
//! * The initial containing block height falls back to the document height
//!   when the caller does not supply a viewport height
//!   ([`crate::layout`] vs [`crate::layout_with_viewport`]).

use dom::node::NodeId;

use crate::{BoxTree, Display, LayoutBox, Position, Rect};

/// CSSOM View offset geometry for one laid-out box.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OffsetGeom {
    /// Box index of the offsetParent, or `None` when the offsetParent is null
    /// (root element, body element, or a fixed-positioned box with no
    /// fixed-position containing block ancestor).
    pub offset_parent: Option<u32>,
    /// DOM node of the offsetParent — mirrors `offset_parent` for callers that
    /// compare elements rather than boxes. `None` when `offset_parent` is
    /// `None` or the offsetParent is the synthetic root box.
    pub offset_parent_node: Option<NodeId>,
    /// `offsetLeft` — border-box left minus the offsetParent's padding-box
    /// left (or the initial-containing-block origin when the offsetParent is
    /// null). Zero for the body element, per spec.
    pub offset_left: f32,
    /// `offsetTop` — see `offset_left`.
    pub offset_top: f32,
    /// `offsetWidth` — border-box width.
    pub offset_width: f32,
    /// `offsetHeight` — border-box height.
    pub offset_height: f32,
    /// `clientLeft` — border-left width (zero for inline boxes).
    pub client_left: f32,
    /// `clientTop` — border-top width (zero for inline boxes).
    pub client_top: f32,
    /// `clientWidth` — padding-box width (zero for inline boxes).
    pub client_width: f32,
    /// `clientHeight` — padding-box height (zero for inline boxes).
    pub client_height: f32,
    /// `scrollWidth` — width of the scrolling area.
    pub scroll_width: f32,
    /// `scrollHeight` — height of the scrolling area.
    pub scroll_height: f32,
}

// ---------------------------------------------------------------------------
// Box edge helpers
// ---------------------------------------------------------------------------

/// Border-box origin of a box: the padding-box origin inset by the border
/// widths (the M2 pass paints the border outside the padding box).
#[inline]
fn border_box_origin(b: &LayoutBox) -> (f32, f32) {
    (b.rect.x - b.meta.border.left, b.rect.y - b.meta.border.top)
}

/// Border-box size: the padding-box size plus the border widths.
#[inline]
fn border_box_size(b: &LayoutBox) -> (f32, f32) {
    (b.rect.width + b.meta.border.horizontal(), b.rect.height + b.meta.border.vertical())
}

/// Padding-box origin (identical to `rect.x/y`).
#[inline]
fn padding_box_origin(b: &LayoutBox) -> (f32, f32) {
    (b.rect.x, b.rect.y)
}

/// Padding-box size (identical to `rect.width/height`).
#[inline]
fn padding_box_size(b: &LayoutBox) -> (f32, f32) {
    (b.rect.width, b.rect.height)
}

/// Border-box rect of a box, in the coordinate space it was laid out in.
fn border_box_rect(b: &LayoutBox) -> Rect {
    let (x, y) = border_box_origin(b);
    let (w, h) = border_box_size(b);
    Rect { x, y, width: w, height: h }
}

/// True when the box is inline-level (spec: `client*` members are zero).
#[inline]
fn is_inline(b: &LayoutBox) -> bool {
    b.display == Display::Inline
}

// ---------------------------------------------------------------------------
// offsetParent
// ---------------------------------------------------------------------------

/// Resolve the offsetParent of `box_id` (CSSOM View §1 "offsetParent").
///
/// Returns `None` when the offsetParent is null: the element is the root
/// element, the body element, or a fixed-positioned box with no ancestor that
/// establishes a fixed-position containing block (M2 models none, so
/// `position: fixed` always yields null).
///
/// Otherwise the nearest ancestor box that is positioned
/// (`position` != `static`), a table cell (`td`/`th`), or the body element.
pub fn offset_parent(box_id: u32, tree: &BoxTree) -> Option<u32> {
    let b = tree.boxes.get(box_id as usize)?;
    offset_parent_of(b, tree)
}

fn offset_parent_of(b: &LayoutBox, tree: &BoxTree) -> Option<u32> {
    // No associated box (synthetic root), the root element, or the body
    // element → null offsetParent.
    if b.node.is_none() || b.meta.is_body() {
        return None;
    }
    // Fixed positioning with no fixed-position containing block ancestor.
    // M2 models no fixed containing blocks (no transform/filter/contain/
    // will-change), so a fixed box always has a null offsetParent.
    if b.meta.position == Position::Fixed {
        return None;
    }
    let mut cursor = b.parent;
    while let Some(p) = cursor {
        let ancestor = &tree.boxes[p as usize];
        if ancestor.meta.position.is_positioned() || ancestor.meta.is_table_cell() || ancestor.meta.is_body() {
            return Some(p);
        }
        cursor = ancestor.parent;
    }
    None
}

// ---------------------------------------------------------------------------
// Scrolling area
// ---------------------------------------------------------------------------

/// Width/height of the scrolling area: the union of the box's padding box and
/// the border boxes of all its descendants, expressed relative to the
/// padding-box origin.
///
/// This is the M2 approximation of the spec's "scrolling area" — margins of
/// overflowing children and scrollable-overflow subtleties are not modelled.
/// The walk is recursive (same depth profile as `layout_node`) and allocates
/// nothing.
///
/// W169A: the union stops at the first box that clips its own overflow on
/// every branch. A scroll container's own content contributes to **its**
/// scrollable overflow, but only its border box contributes to an ancestor's
/// (css-overflow-3 §3.3: a descendant's scrollable overflow rectangle is
/// folded in "clipped to their overflow clip edge if overflow is not
/// visible"). Without the stop, a nested `overflow: auto` child inflates every
/// ancestor's `scrollHeight` — and the `scrollTop` clamp derived from it —
/// past what the element can actually scroll to.
fn scroll_extent(b: &LayoutBox, tree: &BoxTree) -> (f32, f32) {
    let (px, py) = padding_box_origin(b);
    let (pw, ph) = padding_box_size(b);
    let mut right = pw;
    let mut bottom = ph;
    accumulate_extent(b, tree, px, py, &mut right, &mut bottom);
    (right, bottom)
}

fn accumulate_extent(b: &LayoutBox, tree: &BoxTree, px: f32, py: f32, right: &mut f32, bottom: &mut f32) {
    for &c in &b.children {
        let child = &tree.boxes[c as usize];
        let (bx, by) = border_box_origin(child);
        let (bw, bh) = border_box_size(child);
        *right = (*right).max(bx + bw - px);
        *bottom = (*bottom).max(by + bh - py);
        // W169A: the child's border box counts, but nothing past its overflow
        // clip edge does. See `scroll_extent`.
        if !child.meta.clips_overflow() {
            accumulate_extent(child, tree, px, py, right, bottom);
        }
    }
}

/// The extent of a box's descendants relative to its padding-box origin,
/// *excluding* the box's own padding box (W126A).
///
/// This is the shrink-to-fit input for out-of-flow boxes with an automatic
/// size: M2 has no real intrinsic sizing, so the laid-out extent of the
/// children stands in for both the min-content and the max-content size.
///
/// W169A: shares the scroll-extent walk, so a box that clips its own overflow
/// contributes its border box but not its inner (clipped, separately
/// scrollable) overflow — the same rule `scrollWidth`/`scrollHeight` follow.
pub(crate) fn descendant_extent(b: &LayoutBox, tree: &BoxTree) -> (f32, f32) {
    let (px, py) = padding_box_origin(b);
    let (mut right, mut bottom) = (0.0, 0.0);
    accumulate_extent(b, tree, px, py, &mut right, &mut bottom);
    (right, bottom)
}

/// The furthest scroll offset a box can be scrolled to on each axis: the
/// scrolling area minus the padding box, floored at zero — i.e.
/// `scrollWidth - clientWidth` and `scrollHeight - clientHeight`
/// (css-overflow-3 §2.2; the CSSOM View `scrollTop`/`scrollLeft` clamps).
///
/// This is the single source of truth for the clamp, so the setter's clamp and
/// the getter's lazy clamp cannot disagree: both are computed from the same
/// `scroll_extent` walk that answers `scrollWidth`/`scrollHeight`. W169A fixed
/// the disagreement from the other side — the getter's scrolling area used to
/// include a nested scroller's inner overflow while the clamp did not, so
/// `scrollTop` could be set past the reported maximum.
///
/// Returns `None` only when `box_id` is not a valid box index. Inline-level
/// boxes report `(0, 0)`, matching their zeroed `client*` members.
///
/// Note for callers answering the **root element**: CSSOM View makes
/// `clientWidth`/`clientHeight` of `documentElement` the viewport dimensions,
/// not the laid-out padding box, so the viewport's maximum scroll offset is
/// `scrollWidth/Height - viewport` rather than what this returns. The
/// `crates/cdp` bridge special-cases that (see `__kyRootViewportSize`).
pub fn max_scroll_offset(box_id: u32, tree: &BoxTree) -> Option<(f32, f32)> {
    let b = tree.boxes.get(box_id as usize)?;
    Some(max_scroll_offset_of(b, tree))
}

/// [`max_scroll_offset`] for the box generated by `node`.
pub fn max_scroll_offset_for_node(node: NodeId, tree: &BoxTree) -> Option<(f32, f32)> {
    let idx = tree.box_index_for_node(node)?;
    max_scroll_offset(idx, tree)
}

fn max_scroll_offset_of(b: &LayoutBox, tree: &BoxTree) -> (f32, f32) {
    if is_inline(b) {
        return (0.0, 0.0);
    }
    let (sw, sh) = scroll_extent(b, tree);
    let (cw, ch) = padding_box_size(b);
    ((sw - cw).max(0.0), (sh - ch).max(0.0))
}

// ---------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------

/// CSSOM View offset geometry for the box at `box_id`.
///
/// Returns `None` only when `box_id` is not a valid box index.
pub fn offset_geometry(box_id: u32, tree: &BoxTree) -> Option<OffsetGeom> {
    let b = tree.boxes.get(box_id as usize)?;
    Some(offset_geometry_of(b, tree))
}

/// CSSOM View offset geometry for the box generated by `node`.
///
/// Returns `None` when the node generated no box (`display: none`, a
/// non-element node, or an out-of-range node id).
pub fn offset_geometry_for_node(node: NodeId, tree: &BoxTree) -> Option<OffsetGeom> {
    let idx = tree.box_index_for_node(node)?;
    offset_geometry(idx, tree)
}

fn offset_geometry_of(b: &LayoutBox, tree: &BoxTree) -> OffsetGeom {
    let (bx, by) = border_box_origin(b);
    let (bw, bh) = border_box_size(b);

    let parent = offset_parent_of(b, tree);
    let (offset_left, offset_top) = match parent {
        // Border-box origin relative to the initial containing block, which is
        // the M2 root box origin (0, 0).
        None => {
            if b.meta.is_body() {
                // Spec: the body element reports zero for offsetLeft/offsetTop.
                (0.0, 0.0)
            } else {
                (bx, by)
            }
        }
        Some(p) => {
            let pb = &tree.boxes[p as usize];
            let (px, py) = padding_box_origin(pb);
            (bx - px, by - py)
        }
    };

    let inline = is_inline(b);
    let (client_left, client_top) = if inline { (0.0, 0.0) } else { (b.meta.border.left, b.meta.border.top) };
    let (client_width, client_height) = if inline { (0.0, 0.0) } else { (b.rect.width, b.rect.height) };
    let (scroll_width, scroll_height) = scroll_extent(b, tree);

    OffsetGeom {
        offset_parent: parent,
        offset_parent_node: parent.and_then(|p| tree.boxes[p as usize].node),
        offset_left,
        offset_top,
        offset_width: bw,
        offset_height: bh,
        client_left,
        client_top,
        client_width,
        client_height,
        scroll_width,
        scroll_height,
    }
}

/// `getBoundingClientRect` for the box at `box_id`: the border-box rect
/// relative to the initial containing block (M2 has no scroll offset or
/// transforms, so document coordinates are viewport coordinates).
pub fn bounding_client_rect(box_id: u32, tree: &BoxTree) -> Option<Rect> {
    let b = tree.boxes.get(box_id as usize)?;
    Some(border_box_rect(b))
}

/// `getBoundingClientRect` for the box generated by `node`.
pub fn bounding_client_rect_for_node(node: NodeId, tree: &BoxTree) -> Option<Rect> {
    let idx = tree.box_index_for_node(node)?;
    bounding_client_rect(idx, tree)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout;
    use css::StyleSheet;
    use dom::parse_html;

    fn tree_of(html: &str, css_text: &str, width: f32) -> (dom::document::Document, BoxTree) {
        let doc = parse_html(html);
        let sheet = StyleSheet::parse(css_text).unwrap();
        let styles = css::compute_document_styles(&doc, &[sheet]);
        let tree = layout(&doc, &styles, width);
        (doc, tree)
    }

    fn node_id(doc: &dom::document::Document, id: &str) -> NodeId {
        doc.get_element_by_id(id).expect("element present")
    }

    fn geom(doc: &dom::document::Document, tree: &BoxTree, id: &str) -> OffsetGeom {
        offset_geometry_for_node(node_id(doc, id), tree).expect("box for element")
    }

    // -- static nested divs -------------------------------------------------

    #[test]
    fn static_nested_divs_offset_parent_is_body() {
        let (doc, tree) = tree_of(
            "<body><div id=outer><div id=inner></div></div></body>",
            "body { margin: 0 } #outer { margin: 10px; padding: 5px; width: 100px; height: 40px } \
             #inner { margin: 3px; padding: 2px; width: 50px; height: 20px }",
            800.0,
        );
        let inner = geom(&doc, &tree, "inner");
        let outer_box = tree.box_index_for_node(node_id(&doc, "outer")).unwrap();
        // outer is static, so the walk continues to the body element.
        let body_box = tree.boxes[outer_box as usize].parent.unwrap();
        assert!(tree.boxes[body_box as usize].meta.is_body());
        assert_eq!(inner.offset_parent, Some(body_box));
        // The node mirror points at the same box.
        let body_node = inner.offset_parent_node.expect("body node");
        assert_eq!(tree.box_index_for_node(body_node), Some(body_box));
        // Body has no border/padding, so its padding-box origin is (0, 0) and
        // offsetLeft/Top are the inner box's padding-box origin:
        // outer margin 10 + outer padding 5 + inner margin 3.
        assert_eq!(inner.offset_left, 10.0 + 5.0 + 3.0);
        assert_eq!(inner.offset_top, 10.0 + 5.0 + 3.0);
    }

    #[test]
    fn border_box_vs_padding_box_math() {
        let (doc, tree) = tree_of(
            "<body><div id=a></div></body>",
            "body { margin: 0 } #a { width: 100px; height: 40px; padding: 5px 10px; border: 2px solid; margin: 0 }",
            800.0,
        );
        let g = geom(&doc, &tree, "a");
        // rect.width = content + padding = 100 + 20 = 120; + border 4 = 124.
        assert_eq!(g.offset_width, 124.0);
        assert_eq!(g.offset_height, 40.0 + 10.0 + 4.0);
        // Padding box.
        assert_eq!(g.client_width, 120.0);
        assert_eq!(g.client_height, 50.0);
        assert_eq!(g.client_left, 2.0);
        assert_eq!(g.client_top, 2.0);
        // No overflow: scrolling area == padding box.
        assert_eq!(g.scroll_width, 120.0);
        assert_eq!(g.scroll_height, 50.0);
    }

    #[test]
    fn asymmetric_borders_and_longhands() {
        let (doc, tree) = tree_of(
            "<body><div id=a></div></body>",
            "body { margin: 0 } #a { width: 60px; height: 30px; padding: 0; \
             border-width: 1px 2px 3px 4px; border-style: solid; margin: 0 }",
            800.0,
        );
        let g = geom(&doc, &tree, "a");
        assert_eq!(g.offset_width, 60.0 + 4.0 + 2.0);
        assert_eq!(g.offset_height, 30.0 + 1.0 + 3.0);
        assert_eq!(g.client_left, 4.0);
        assert_eq!(g.client_top, 1.0);
        assert_eq!(g.client_width, 60.0);
        assert_eq!(g.client_height, 30.0);
    }

    #[test]
    fn border_shorthand_width_token() {
        let (doc, tree) = tree_of(
            "<body><div id=a></div></body>",
            "body { margin: 0 } #a { width: 50px; height: 20px; border: 3px solid red; margin: 0 }",
            800.0,
        );
        let g = geom(&doc, &tree, "a");
        assert_eq!(g.offset_width, 50.0 + 6.0);
        assert_eq!(g.offset_height, 20.0 + 6.0);
        assert_eq!(g.client_left, 3.0);
    }

    // -- positioned offsetParent -------------------------------------------

    #[test]
    fn positioned_ancestor_is_offset_parent() {
        let (doc, tree) = tree_of(
            "<body><div id=rel><div id=mid><div id=leaf></div></div></div></body>",
            "body { margin: 0 } #rel { position: relative; margin: 0; padding: 7px; width: 200px; height: 100px } \
             #mid { margin: 4px; padding: 6px; width: 100px; height: 50px } \
             #leaf { margin: 2px; width: 40px; height: 10px }",
            800.0,
        );
        let leaf = geom(&doc, &tree, "leaf");
        let rel_box = tree.box_index_for_node(node_id(&doc, "rel")).unwrap();
        assert_eq!(leaf.offset_parent, Some(rel_box));
        assert_eq!(leaf.offset_parent_node, Some(node_id(&doc, "rel")));

        // leaf padding-box origin: rel content origin (7,7) + mid margin 4 +
        // mid padding 6 + leaf margin 2.
        let expected_x = 7.0 + 4.0 + 6.0 + 2.0;
        let expected_y = 7.0 + 4.0 + 6.0 + 2.0;
        // Relative to rel's padding edge, which is rel's own origin (7 is the
        // padding, so rel's padding-box origin is 0 and its content origin 7).
        assert_eq!(leaf.offset_left, expected_x);
        assert_eq!(leaf.offset_top, expected_y);

        // getBoundingClientRect is the border box in document coordinates.
        let r = bounding_client_rect_for_node(node_id(&doc, "leaf"), &tree).unwrap();
        assert_eq!(r.x, expected_x);
        assert_eq!(r.y, expected_y);
        assert_eq!(r.width, 40.0);
        assert_eq!(r.height, 10.0);
    }

    #[test]
    fn absolute_box_is_offset_parent_for_descendants() {
        let (doc, tree) = tree_of(
            "<body><div id=abs><div id=leaf></div></div></body>",
            "body { margin: 0 } #abs { position: absolute; left: 30px; top: 20px; \
             padding: 5px; border: 1px solid; width: 80px; height: 40px } \
             #leaf { width: 10px; height: 10px }",
            800.0,
        );
        let leaf = geom(&doc, &tree, "leaf");
        let abs_box = tree.box_index_for_node(node_id(&doc, "abs")).unwrap();
        assert_eq!(leaf.offset_parent, Some(abs_box));
        // abs is taken out of flow and positioned against the initial
        // containing block (no positioned ancestor): left/top 30/20 place its
        // margin box — here also its border box, margins being 0 — at (30,20),
        // so its padding box starts at (31,21) and leaf sits at the content
        // origin (31+5, 21+5) = (36,26). Offsets are relative to abs's padding
        // edge, which is abs's own origin (31,21).
        assert_eq!(leaf.offset_left, 5.0);
        assert_eq!(leaf.offset_top, 5.0);
        // abs's border box starts one pixel before its padding box.
        let r = bounding_client_rect_for_node(node_id(&doc, "abs"), &tree).unwrap();
        assert_eq!(r.x, 30.0);
        assert_eq!(r.y, 20.0);
        assert_eq!(r.width, 80.0 + 10.0 + 2.0);
        assert_eq!(r.height, 40.0 + 10.0 + 2.0);
    }

    #[test]
    fn fixed_box_has_null_offset_parent() {
        let (doc, tree) = tree_of(
            "<body><div id=rel><div id=fixed></div></div></body>",
            "body { margin: 0 } #rel { position: relative; width: 100px; height: 50px } \
             #fixed { position: fixed; left: 5px; top: 6px; width: 10px; height: 10px }",
            800.0,
        );
        let g = geom(&doc, &tree, "fixed");
        assert_eq!(g.offset_parent, None);
        assert_eq!(g.offset_parent_node, None);
        // Null offsetParent → coordinates relative to the initial containing
        // block. The fixed box is positioned against the viewport at its
        // declared insets, so its border box sits at (5,6).
        assert_eq!(g.offset_left, 5.0);
        assert_eq!(g.offset_top, 6.0);
    }

    #[test]
    fn body_and_root_have_null_offset_parent() {
        let (doc, tree) = tree_of(
            "<html><body><div id=a></div></body></html>",
            "body { margin: 0 } #a { width: 10px; height: 10px }",
            800.0,
        );
        let body = geom(&doc, &tree, "a").offset_parent.unwrap();
        assert!(tree.boxes[body as usize].meta.is_body());
        let body_geom = offset_geometry(body, &tree).unwrap();
        assert_eq!(body_geom.offset_parent, None);
        // body reports zero offsetLeft/offsetTop per spec.
        assert_eq!(body_geom.offset_left, 0.0);
        assert_eq!(body_geom.offset_top, 0.0);
    }

    // -- table cells --------------------------------------------------------

    #[test]
    fn table_cell_is_offset_parent() {
        let (doc, tree) = tree_of(
            "<body><table><tr><td id=cell><div id=leaf></div></td></tr></table></body>",
            "body { margin: 0 } td { padding: 4px; width: 100px; height: 40px } \
             #leaf { width: 20px; height: 10px }",
            800.0,
        );
        let leaf = geom(&doc, &tree, "leaf");
        let cell_box = tree.box_index_for_node(node_id(&doc, "cell")).unwrap();
        assert_eq!(leaf.offset_parent, Some(cell_box));
        assert_eq!(leaf.offset_parent_node, Some(node_id(&doc, "cell")));
        // Leaf sits at the cell's content origin (4,4); the cell's padding edge
        // is the cell's own origin (0,0), so offsetLeft/Top are 4.
        assert_eq!(leaf.offset_left, 4.0);
        assert_eq!(leaf.offset_top, 4.0);
    }

    #[test]
    fn table_cell_offset_parent_skips_static_ancestors() {
        // A positioned ancestor closer than the cell still wins.
        let (doc, tree) = tree_of(
            "<body><table><tr><td id=cell><div id=rel><div id=leaf></div></div></td></tr></table></body>",
            "body { margin: 0 } td { padding: 4px; width: 100px; height: 40px } \
             #rel { position: relative; width: 50px; height: 20px } \
             #leaf { width: 10px; height: 5px }",
            800.0,
        );
        let leaf = geom(&doc, &tree, "leaf");
        let rel_box = tree.box_index_for_node(node_id(&doc, "rel")).unwrap();
        assert_eq!(leaf.offset_parent, Some(rel_box));
    }

    // -- scrolling area -----------------------------------------------------

    #[test]
    fn scroll_size_accounts_for_overflowing_children() {
        let (doc, tree) = tree_of(
            "<body><div id=box><div id=big></div></div></body>",
            "body { margin: 0 } #box { width: 50px; height: 40px; padding: 5px; overflow: hidden } \
             #big { width: 90px; height: 70px }",
            800.0,
        );
        let g = geom(&doc, &tree, "box");
        // `width: 50px` is the content width, so the padding box is 60x50.
        assert_eq!(g.client_width, 60.0);
        assert_eq!(g.client_height, 50.0);
        // Child border box spans x 5..95, y 5..75 relative to the padding box.
        assert_eq!(g.scroll_width, 95.0);
        assert_eq!(g.scroll_height, 75.0);
    }

    #[test]
    fn scroll_size_is_at_least_client_size() {
        let (doc, tree) = tree_of(
            "<body><div id=box><div id=small></div></div></body>",
            "body { margin: 0 } #box { width: 50px; height: 40px; padding: 5px } \
             #small { width: 10px; height: 10px }",
            800.0,
        );
        let g = geom(&doc, &tree, "box");
        assert_eq!(g.scroll_width, 60.0);
        assert_eq!(g.scroll_height, 50.0);
    }

    // -- W169A: nested scroll containers -------------------------------------

    /// The WPT dom/events/scrolling/
    /// scrollend-event-fired-to-element-with-overscroll-behavior fixture
    /// shape: a 200×200 `overflow: scroll` box holding a 500×500 block and a
    /// 100×100 `overflow: scroll` box that itself holds a 500×500 block.
    fn nested_scroller_fixture(extra: &str) -> (dom::document::Document, BoxTree) {
        tree_of(
            "<body><div id=outer><div id=content></div>\
             <div id=inner><div id=innerbig></div></div></div></body>",
            &format!(
                "body {{ margin: 0 }} \
                 #outer {{ width: 200px; height: 200px; overflow: scroll; {extra} }} \
                 #content {{ width: 500px; height: 500px }} \
                 #inner {{ width: 100px; height: 100px; overflow: scroll }} \
                 #innerbig {{ width: 500px; height: 500px }}"
            ),
            800.0,
        )
    }

    #[test]
    fn nested_scroll_container_does_not_leak_into_ancestor_scroll_size() {
        let (doc, tree) = nested_scroller_fixture("");
        let outer = geom(&doc, &tree, "outer");
        let inner = geom(&doc, &tree, "inner");
        // The inner scroller still sees its own 500×500 content: the walk only
        // stops for *descendants* of a clipping box, never for the box itself.
        assert_eq!(inner.scroll_width, 500.0);
        assert_eq!(inner.scroll_height, 500.0);
        // The ancestor sees the sibling (500) plus the inner scroller's border
        // box (100) stacked below it — 600, not the 1000 the leaking walk
        // reported (500 + 500).
        assert_eq!(outer.scroll_height, 600.0);
        assert_eq!(outer.scroll_width, 500.0);
        // `overflow: scroll` on a box that does not overflow still clamps to
        // its padding box rather than going negative.
        let (max_x, max_y) = max_scroll_offset_for_node(node_id(&doc, "inner"), &tree).unwrap();
        assert_eq!((max_x, max_y), (400.0, 400.0));
    }

    #[test]
    fn overflow_clip_child_also_stops_the_walk() {
        // css-overflow-3 §3.3 folds a descendant's scrollable overflow
        // rectangle in "clipped to their overflow clip edge if overflow is not
        // visible" — `clip` clips without scrolling, so it stops the walk too.
        let (doc, tree) = tree_of(
            "<body><div id=outer><div id=content></div>\
             <div id=clipped><div id=clippedbig></div></div></div></body>",
            "body { margin: 0 } \
             #outer { width: 200px; height: 200px; overflow: auto } \
             #content { width: 500px; height: 500px } \
             #clipped { width: 100px; height: 100px; overflow: clip } \
             #clippedbig { width: 500px; height: 500px }",
            800.0,
        );
        let outer = geom(&doc, &tree, "outer");
        assert_eq!(outer.scroll_height, 600.0);
        assert_eq!(outer.scroll_width, 500.0);
    }

    #[test]
    fn visible_overflow_child_still_leaks() {
        // The control case: `overflow: visible` does not clip, so the inner
        // overflow keeps reaching the ancestor — the walk must not stop there.
        let (doc, tree) = tree_of(
            "<body><div id=outer><div id=content></div>\
             <div id=inner><div id=innerbig></div></div></div></body>",
            "body { margin: 0 } \
             #outer { width: 200px; height: 200px; overflow: auto } \
             #content { width: 500px; height: 500px } \
             #inner { width: 100px; height: 100px } \
             #innerbig { width: 500px; height: 500px }",
            800.0,
        );
        let outer = geom(&doc, &tree, "outer");
        // 500 (sibling) + 500 (inner content below the 100-tall inner box).
        assert_eq!(outer.scroll_height, 1000.0);
        assert_eq!(outer.scroll_width, 500.0);
    }

    #[test]
    fn scroll_clamp_max_is_scroll_size_minus_client_size() {
        let (doc, tree) = nested_scroller_fixture("");
        let outer = geom(&doc, &tree, "outer");
        let (max_x, max_y) = max_scroll_offset_for_node(node_id(&doc, "outer"), &tree).unwrap();
        // The clamp is derived from the very pair the getters report, so the
        // setter's clamp and the getter's lazy clamp cannot disagree.
        assert_eq!(max_x, outer.scroll_width - outer.client_width);
        assert_eq!(max_y, outer.scroll_height - outer.client_height);
        // 600 - 200, not the 800 the leaked `scrollHeight` produced.
        assert_eq!((max_x, max_y), (300.0, 400.0));
        // A box with nothing to scroll clamps to zero, never negative.
        let (doc2, tree2) = tree_of(
            "<body><div id=box><div id=small></div></div></body>",
            "body { margin: 0 } #box { width: 50px; height: 40px; overflow: auto } \
             #small { width: 10px; height: 10px }",
            800.0,
        );
        let (max_x, max_y) = max_scroll_offset_for_node(node_id(&doc2, "box"), &tree2).unwrap();
        assert_eq!((max_x, max_y), (0.0, 0.0));
        // Inline boxes have no scrolling area at all.
        let (doc3, tree3) = tree_of(
            "<body><span id=s>text</span></body>",
            "body { margin: 0 } #s { padding: 4px; border: 2px solid }",
            800.0,
        );
        assert_eq!(
            max_scroll_offset_for_node(node_id(&doc3, "s"), &tree3),
            Some((0.0, 0.0))
        );
        assert_eq!(max_scroll_offset(u32::MAX, &tree), None);
    }

    #[test]
    fn nested_scroll_container_in_rtl_parent_does_not_leak() {
        // `direction: rtl` reverses the inline flow, so both children hang off
        // the inline-start (left) edge and extend leftwards. The block axis is
        // untouched, and the leak rule must hold on it exactly as in ltr.
        let (doc, tree) = nested_scroller_fixture("direction: rtl");
        let outer = geom(&doc, &tree, "outer");
        assert_eq!(outer.scroll_height, 600.0);
        // The union only tracks the inline-end / block-end extents, so rtl
        // overflow past the inline-start edge is not reported (a pre-existing
        // M2 limitation, unchanged by W169A).
        assert_eq!(outer.scroll_width, 200.0);
        let (max_x, max_y) = max_scroll_offset_for_node(node_id(&doc, "outer"), &tree).unwrap();
        assert_eq!((max_x, max_y), (0.0, 400.0));
    }

    #[test]
    fn nested_scroll_container_in_vertical_writing_mode_does_not_leak() {
        // `vertical-rl` swaps the axes: `width` is the block size and `height`
        // the inline size, and block-level children stack right-to-left. The
        // inner scroller's inline-axis (vertical) overflow must still stop at
        // its border box.
        let (doc, tree) = tree_of(
            "<body><div id=outer><div id=content></div>\
             <div id=inner><div id=innerbig></div></div></div></body>",
            "body { margin: 0 } \
             #outer { writing-mode: vertical-rl; width: 200px; height: 200px; overflow: auto } \
             #content { width: 100px; height: 500px } \
             #inner { width: 100px; height: 100px; overflow: auto } \
             #innerbig { width: 50px; height: 500px }",
            800.0,
        );
        let outer = geom(&doc, &tree, "outer");
        let inner = geom(&doc, &tree, "inner");
        // The inner scroller's own inline overflow is still its own.
        assert_eq!(inner.scroll_height, 500.0);
        // The ancestor sees the sibling's 500-tall border box and the inner
        // scroller's 100-tall one — not the 500 the inner content reaches.
        assert_eq!(outer.scroll_height, 500.0);
        // Both children are 100 wide on the (reversed) block axis, so the
        // horizontal extent stays the padding box.
        assert_eq!(outer.scroll_width, 200.0);
        let (max_x, max_y) = max_scroll_offset_for_node(node_id(&doc, "outer"), &tree).unwrap();
        assert_eq!((max_x, max_y), (0.0, 300.0));
    }

    #[test]
    fn document_scroll_size_stops_at_a_scrolling_body() {
        // The root element's scrolling area is what `documentElement`'s
        // `scrollHeight` answers with: a `body` that scrolls its own overflow
        // keeps that overflow out of the document's scrolling area.
        let (doc, tree) = tree_of(
            "<body><div id=content></div></body>",
            "body { margin: 0; overflow: auto; width: 200px; height: 200px } \
             #content { width: 100px; height: 900px }",
            800.0,
        );
        let body_box = tree
            .boxes
            .iter()
            .position(|b| b.meta.is_body())
            .expect("body box") as u32;
        let root_box = tree.boxes[body_box as usize].parent.expect("html box");
        assert_eq!(tree.boxes[root_box as usize].node, doc.document_element());
        let g = offset_geometry(root_box, &tree).unwrap();
        // body's border box is 200 tall; its 900-tall content is scrolled
        // inside it, so the document has nothing to scroll.
        assert_eq!(g.scroll_height, 200.0);
        let (max_x, max_y) = max_scroll_offset(root_box, &tree).unwrap();
        assert_eq!((max_x, max_y), (0.0, 0.0));
    }

    // -- inline boxes -------------------------------------------------------

    #[test]
    fn inline_box_client_members_are_zero() {
        let (doc, tree) = tree_of(
            "<body><span id=s>text</span></body>",
            "body { margin: 0 } #s { padding: 4px; border: 2px solid }",
            800.0,
        );
        let g = geom(&doc, &tree, "s");
        assert_eq!(g.client_left, 0.0);
        assert_eq!(g.client_top, 0.0);
        assert_eq!(g.client_width, 0.0);
        assert_eq!(g.client_height, 0.0);
        // offsetWidth/offsetHeight still report the border box.
        assert!(g.offset_width > 0.0);
        assert_eq!(g.offset_height, 16.0 + 8.0 + 4.0);
    }

    // -- node-level wrappers ------------------------------------------------

    #[test]
    fn missing_boxes_return_none() {
        let (doc, tree) = tree_of(
            "<body><div id=a style='display:none'></div><div id=b></div></body>",
            "body { margin: 0 } #b { width: 10px; height: 10px }",
            800.0,
        );
        assert!(offset_geometry_for_node(node_id(&doc, "a"), &tree).is_none());
        assert!(bounding_client_rect_for_node(node_id(&doc, "a"), &tree).is_none());
        assert!(offset_geometry(u32::MAX, &tree).is_none());
        assert!(bounding_client_rect(9999, &tree).is_none());
        assert!(offset_geometry_for_node(node_id(&doc, "b"), &tree).is_some());
    }

    #[test]
    fn inset_cluster_math_matches_wpt_harness_shape() {
        // Mirrors the getComputedStyle-insets harness: a relative container
        // with border+padding, and an absolutely positioned child whose
        // `right` resolves against the container's padding box.
        let (doc, tree) = tree_of(
            "<body><div id=cb><div id=child></div></div></body>",
            "body { margin: 0 } #cb { position: relative; width: 200px; height: 100px; \
             padding: 1px 2px; border-width: 2px 4px; border-style: solid; margin: 0 } \
             #child { position: absolute; width: 30px; height: 10px }",
            800.0,
        );
        let cb = geom(&doc, &tree, "cb");
        let child = geom(&doc, &tree, "child");
        // clientWidth/clientHeight are the padding box: the harness declares
        // `width: 200px; height: 100px` (content) with `padding: 1px 2px`.
        assert_eq!(cb.client_width, 204.0);
        assert_eq!(cb.client_height, 102.0);
        // offsetLeft + offsetWidth must fit inside the containing block width,
        // which is the invariant the WPT inset tests assert.
        assert!(child.offset_left + child.offset_width <= cb.client_width);
        assert!(child.offset_top + child.offset_height <= cb.client_height);
        // The child's offsetParent is the relative container.
        assert_eq!(child.offset_parent, Some(tree.box_index_for_node(node_id(&doc, "cb")).unwrap()));
    }

    // -- writing modes (W158A) ----------------------------------------------

    #[test]
    fn offset_geometry_stays_physical_in_vertical_modes() {
        // CSSOM View is defined in physical terms, so a vertical writing mode
        // changes *which* physical edge a logical offset lands on but never
        // the meaning of `offsetLeft`/`offsetTop`/`getBoundingClientRect`.
        let (doc, tree) = tree_of(
            "<body><div id=v style='writing-mode: vertical-rl; width: 100px; \
             height: 200px; border: 3px solid; padding: 5px'>\
             <div id=a style='height: 30px; width: 20px; border: 1px solid'></div>\
             <div id=b style='height: 40px; width: 20px'></div></div></body>",
            "body { margin: 0 }",
            800.0,
        );
        let v = geom(&doc, &tree, "v");
        let a = geom(&doc, &tree, "a");
        let b = geom(&doc, &tree, "b");
        // The container's own members are its border/padding boxes, exactly as
        // in a horizontal mode: `width: 100px` is the physical width.
        assert_eq!(v.offset_width, 116.0); // 100 content + 10 padding + 6 border
        assert_eq!(v.offset_height, 216.0); // 200 + 10 + 6
        assert_eq!(v.client_width, 110.0); // padding box
        assert_eq!(v.client_height, 210.0);
        assert_eq!(v.client_left, 3.0);
        assert_eq!(v.client_top, 3.0);
        // The block flow runs right-to-left: `a` hugs the container's right
        // *content* edge (border 3 + padding 5 + content 100 = 108 from the
        // padding-box origin at 0, i.e. the content box spans 5..105), and
        // `b` stacks one block extent to its left. gBCR reports that
        // physically — border box included, so `a`'s 1px border puts its
        // right edge one pixel past the content edge.
        let ra = bounding_client_rect_for_node(node_id(&doc, "a"), &tree).unwrap();
        let rb = bounding_client_rect_for_node(node_id(&doc, "b"), &tree).unwrap();
        assert_eq!(ra.x + ra.width, 106.0); // content edge + a's right border
        assert_eq!(rb.x + rb.width, 85.0); // one 20px block extent to the left
        assert_eq!(rb.y, 5.0); // b's inline-start edge: the content top
        assert_eq!(ra.y, 4.0); // a's border box starts 1px above it
        // offsetLeft/Top are just gBCR minus the offsetParent's padding edge —
        // here the body's, at the viewport origin — which is what makes them
        // physical too.
        let op = a.offset_parent.expect("static box: offsetParent is the body");
        assert!(tree.boxes[op as usize].meta.is_body());
        assert_eq!(a.offset_left, ra.x);
        assert_eq!(a.offset_top, ra.y);
        assert_eq!(a.offset_width, 22.0); // 20 + 1px border each side
        assert_eq!(a.offset_height, 32.0); // 30 + 1px border each side
        assert_eq!(b.offset_width, 20.0);
        assert_eq!(b.offset_height, 40.0);
    }

    #[test]
    fn offset_geometry_for_abspos_in_vertical_inline_containing_block() {
        // The shape of WPT css/cssom/getComputedStyle-inset-inline-containing-
        // block-vertical: a `vertical-rl` container holding a `position:
        // relative` inline box, which is the containing block of an absolutely
        // positioned child. The offset bridge must report the child against
        // the inline box — negative offsetLeft and all — because the WPT
        // inset tests derive their expectation from `offsetLeft`/`offsetWidth`
        // and from the containing block's `getBoundingClientRect().width`.
        let (doc, tree) = tree_of(
            "<body><div id='container' style='writing-mode: vertical-rl; width: 200px; height: 200px; font: 20px/1 Ahem'>\
             <span id='inline-containing-block' style='position: relative'>xx\
             <div id='out-of-flow' style='position: absolute; width: 30px; height: 10px'></div></span></div></body>",
            "body { margin: 0 }",
            800.0,
        );
        let icb = geom(&doc, &tree, "inline-containing-block");
        let oof = geom(&doc, &tree, "out-of-flow");
        let icb_box = tree.box_index_for_node(node_id(&doc, "inline-containing-block")).unwrap();
        // The inline containing block shrink-wraps its text: two cells wide,
        // one line tall (engine cell metrics), hugging the right edge.
        assert_eq!(icb.offset_width, 16.0);
        assert_eq!(icb.offset_height, 16.0);
        // The abspos child's offsetParent is the positioned inline box — not
        // the body, not null.
        assert_eq!(oof.offset_parent, Some(icb_box));
        // offsetLeft is measured from the inline box's padding edge and is
        // legitimately negative: the abspos box sits one block extent to the
        // left of the inline box's left edge.
        assert_eq!(oof.offset_left, -30.0);
        assert_eq!(oof.offset_top, 0.0);
        assert_eq!(oof.offset_width, 30.0);
        assert_eq!(oof.offset_height, 10.0);
        // The containing block's bounding rect (what getBoundingClientRect
        // reports) is the shrink-to-fit inline box — NOT the 200px container.
        let r = bounding_client_rect_for_node(node_id(&doc, "inline-containing-block"), &tree).unwrap();
        assert_eq!((r.x, r.y, r.width, r.height), (184.0, 0.0, 16.0, 16.0));
        // The identity the WPT test asserts: resolved right == cb.width -
        // (offsetLeft + offsetWidth). With the bridge values above this is
        // 16 - (-30 + 30) = 16. The resolver must not clamp the negative
        // static position to zero (the cdp-side bug, KYVELIX-W237A).
        assert_eq!(r.width - (oof.offset_left + oof.offset_width), 16.0);
    }

    #[test]
    fn offset_geometry_of_a_divergent_vertical_box() {
        // A `vertical-rl` box inside a `horizontal-tb` parent: the parent's
        // flow still positions it, so its offsetParent is the body and its
        // offsetLeft/Top are the plain physical offsets.
        let (doc, tree) = tree_of(
            "<body><div id=p style='height: 60px; padding-left: 7px'>\
             <div id=c style='writing-mode: vertical-rl; height: 50px; width: 16px; \
              margin-top: 4px'>hi</div></div></body>",
            "body { margin: 0 }",
            800.0,
        );
        let p = geom(&doc, &tree, "p");
        let c = geom(&doc, &tree, "c");
        // The parent's inline axis is horizontal, so the box's left margin
        // (none here) offsets it horizontally and its top margin vertically.
        assert_eq!(c.offset_left, 7.0);
        assert_eq!(c.offset_top, 4.0);
        // offsetWidth/offsetHeight are the border box, unaffected by the mode.
        assert_eq!(c.offset_width, 16.0);
        assert_eq!(c.offset_height, 50.0);
        assert_eq!(p.offset_width, 800.0);
    }
}