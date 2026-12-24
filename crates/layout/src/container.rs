//! KYVELIX-W768A: query-container geometry for `@container` (css-contain-3).
//!
//! The css crate owns the *DOM* semantics of a container query — nearest
//! eligible ancestor, `container-name` matching, "no self-matching" — and asks
//! this module only for a measured box, through the engine-agnostic
//! [`css::ContainerSizeProvider`] trait. css therefore never sees a
//! `LayoutBox`, and layout never parses a stylesheet (readme.md §5.0 seam).
//!
//! ## Size containment (css-contain-3 §3.1)
//!
//! A query container must not size itself from its contents, otherwise a
//! container query could feed back into the container's own size. The layout
//! pass applies that containment for `container-type`:
//!
//! * `size` — the **block** size is the *pre-content* size: the declared
//!   `height`/`block-size` when present, else `0` (an auto-height size
//!   container is sized as if it had no contents, so its children overflow —
//!   exactly what Chrome does). The inline size of a block-level box already
//!   comes from its containing block, never from content.
//! * `inline-size` — the inline axis is contained; the block axis is *not*
//!   queryable at all (`ContainerSize::block_axis == false`), so
//!   `height`/`block-size`/`orientation`/`aspect-ratio` queries against such a
//!   container are unknown and never match.
//!
//! A shrink-to-fit box (`inline-block`/`inline-flex`/float) that is a query
//! container is forced to a `0` inline size unless it declares one — the
//! inline-size containment rule for a content-sized box.
//!
//! Known limitation: `contain: size|inline-size` declared *directly* (without
//! `container-type`) is not honoured by the box pass; only `container-type`
//! drives containment here.

use css::{ComputedStyle, ContainerSize, ContainerSizeProvider, ContainerType};
use dom::node::NodeId;

use crate::BoxTree;

/// Content-box geometry of query containers in a laid-out document.
///
/// Borrows the styles and the box tree that produced them, so it can only be
/// built *after* a layout pass — that is exactly the two-pass contract
/// ([`crate::layout_with_container_queries`]).
pub struct ContainerGeometry<'a> {
    styles: &'a [ComputedStyle],
    tree: &'a BoxTree,
}

impl<'a> ContainerGeometry<'a> {
    pub fn new(styles: &'a [ComputedStyle], tree: &'a BoxTree) -> Self {
        Self { styles, tree }
    }

    /// Content-box size of `node` as a query container, or `None` when the node
    /// is not a query container or generated no box.
    pub fn content_size(&self, node: NodeId) -> Option<ContainerSize> {
        static EMPTY: ComputedStyle = ComputedStyle::empty();
        let style = self
            .styles
            .get(node.as_u32() as usize)
            .unwrap_or(&EMPTY);
        let kind = css::container_type(style);
        if !kind.is_container() {
            return None;
        }
        let idx = self.tree.box_index_for_node(node)?;
        let b = &self.tree.boxes[idx as usize];
        if b.display == crate::Display::None {
            return None;
        }
        let wm = b.meta.writing_mode;
        // `rect` is the padding box; the content box is what a container query
        // measures (css-contain-3 §3.1: "the content box of the container").
        let inline = (b.rect.inline_size(wm) - b.meta.padding.inline_sum(wm)).max(0.0);
        let block = (b.rect.block_size(wm) - b.meta.padding.block_sum(wm)).max(0.0);
        let (width, height) = if wm.inline_axis().is_horizontal() {
            (inline, block)
        } else {
            (block, inline)
        };
        Some(ContainerSize {
            width,
            height,
            // Only a `size` container answers block-axis queries.
            block_axis: kind == ContainerType::Size,
        })
    }
}

impl ContainerSizeProvider for ContainerGeometry<'_> {
    fn container_size(&self, node: NodeId) -> Option<ContainerSize> {
        self.content_size(node)
    }
}

/// Free-function form of [`ContainerGeometry::content_size`] for callers that
/// do not want to build the wrapper (CDP probes, tests).
pub fn container_content_size(
    styles: &[ComputedStyle],
    tree: &BoxTree,
    node: NodeId,
) -> Option<ContainerSize> {
    ContainerGeometry::new(styles, tree).content_size(node)
}
