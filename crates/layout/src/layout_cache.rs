//! W395A: layout epoch cache + geometry-free query fast path.
//!
//! The layout pass is stateless: every call rebuilds the whole box tree from
//! `(Document, styles, viewport)`. Callers that re-query the same document
//! (CSSOM View geometry loops, DCL layout flush followed by a probe) need a
//! way to tell whether the cached box tree is still valid, and extraction-only
//! queries that only need DOM existence / text / attributes must be able to
//! avoid running layout at all.
//!
//! [`QueryKind`] classifies what a query needs; [`query_requires_layout`] is
//! the cheap check a caller (e.g. the CDP/prelude bridge) uses to skip layout
//! for geometry-free reads. [`LayoutCache`] stores one box tree keyed by a
//! caller-supplied content epoch (payload hash / mutation version) plus the
//! viewport size, and exposes `layout_epoch()` / `is_clean()` so callers can
//! invalidate lazily per the SCRAPE-1 lazy-layout direction. The box tree
//! itself (BFC/IFC/flex/grid) is unchanged.

use crate::BoxTree;
use std::sync::Arc;
use css::ComputedStyle;
use dom::document::Document;

/// What a caller's query needs from layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueryKind {
    /// Element existence / count (`querySelector`, `contains`, collection
    /// length) — geometry-free.
    Existence,
    /// DOM / text / attribute read — geometry-free.
    Data,
    /// Computed style (declared values; no used geometry) — geometry-free.
    ComputedStyle,
    /// Box geometry (`getBoundingClientRect`, `offset*`, `client*`, `scroll*`,
    /// hit-testing, Range rects) — requires layout.
    Geometry,
}

impl QueryKind {
    /// Whether answering this query needs a laid-out box tree.
    #[inline]
    pub const fn requires_layout(self) -> bool {
        matches!(self, QueryKind::Geometry)
    }

    /// True when an extraction-only run can answer without layout.
    #[inline]
    pub const fn extraction_skippable(self, extraction_mode: bool) -> bool {
        extraction_mode && !self.requires_layout()
    }
}

/// Free-function form of [`QueryKind::requires_layout`] for callers that do
/// not want to import the enum's inherent method.
#[inline]
pub const fn query_requires_layout(kind: QueryKind) -> bool {
    kind.requires_layout()
}

/// One cached box tree with epoch-based invalidation.
///
/// `input_epoch` is opaque to layout: the caller bumps it whenever the DOM,
/// styles, or stylesheets change (e.g. a payload hash or a document mutation
/// counter). A matching epoch and viewport returns the cached tree without
/// re-laying out; `epoch` advances on every invalidation or recomputation so
/// consumers can detect a new layout generation.
#[derive(Debug, Default)]
pub struct LayoutCache {
    // W531A: shared tree handle — stub-mode recompute is an O(1) Arc clone
    // (no BoxTree clone); full-compat wraps the fresh tree in an Arc.
    tree: Option<Arc<BoxTree>>,
    epoch: u64,
    input_epoch: Option<u64>,
    viewport: (f32, f32),
    clean: bool,
}

impl LayoutCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// Monotonic layout generation: increments on invalidation and on every
    /// recomputation.
    #[inline]
    pub fn layout_epoch(&self) -> u64 {
        self.epoch
    }

    /// True when the cached tree matches the last `ensure`/`query` inputs.
    #[inline]
    pub fn is_clean(&self) -> bool {
        self.clean
    }

    /// The cached tree, or `None` if the cache has not been populated or was
    /// invalidated.
    #[inline]
    pub fn tree(&self) -> Option<&BoxTree> {
        if self.clean {
            self.tree.as_deref()
        } else {
            None
        }
    }

    /// Mark the cached tree stale. The next geometry query recomputes it.
    pub fn invalidate(&mut self) {
        if self.clean || self.tree.is_some() {
            self.clean = false;
            self.epoch = self.epoch.wrapping_add(1);
        }
    }

    /// Geometry-free fast path: returns `None` for [`QueryKind::Existence`],
    /// [`QueryKind::Data`] and [`QueryKind::ComputedStyle`] without touching
    /// layout or the cache. Geometry queries delegate to [`Self::ensure`].
    pub fn query(
        &mut self,
        kind: QueryKind,
        doc: &Document,
        styles: &[ComputedStyle],
        viewport_width: f32,
        viewport_height: f32,
        input_epoch: u64,
    ) -> Option<&BoxTree> {
        if !kind.requires_layout() {
            return None;
        }
        Some(self.ensure(
            doc,
            styles,
            viewport_width,
            viewport_height,
            input_epoch,
        ))
    }

    /// Return the cached tree if `input_epoch` and the viewport are unchanged;
    /// otherwise run a full layout pass and bump `layout_epoch()`.
    pub fn ensure(
        &mut self,
        doc: &Document,
        styles: &[ComputedStyle],
        viewport_width: f32,
        viewport_height: f32,
        input_epoch: u64,
    ) -> &BoxTree {
        let same_viewport = self.viewport == (viewport_width, viewport_height);
        let hit = self.clean
            && self.tree.is_some()
            && self.input_epoch == Some(input_epoch)
            && same_viewport;
        if !hit {
            self.tree = Some(crate::layout_with_viewport_arc(
                doc,
                styles,
                viewport_width,
                viewport_height,
            ));
            self.input_epoch = Some(input_epoch);
            self.viewport = (viewport_width, viewport_height);
            self.clean = true;
            self.epoch = self.epoch.wrapping_add(1);
        }
        self.tree.as_deref().expect("populated above")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use css::StyleSheet;

    fn fixture() -> (Document, Vec<ComputedStyle>) {
        let doc = dom::parse_html(
            "<html><body><div id='a' style='width:100px;height:20px'>hi</div></body></html>",
        );
        let sheet = StyleSheet::parse("div { margin: 4px; }").unwrap();
        let styles = css::compute_document_styles(&doc, &[sheet]);
        (doc, styles)
    }

    #[test]
    fn w395a_geometry_free_queries_never_layout() {
        let (doc, styles) = fixture();
        let mut cache = LayoutCache::new();
        for kind in [
            QueryKind::Existence,
            QueryKind::Data,
            QueryKind::ComputedStyle,
        ] {
            assert!(!query_requires_layout(kind));
            assert!(kind.extraction_skippable(true));
            assert!(!kind.extraction_skippable(false));
            assert!(cache
                .query(kind, &doc, &styles, 1280.0, 720.0, 1)
                .is_none());
            assert_eq!(cache.layout_epoch(), 0);
            assert!(!cache.is_clean());
            assert!(cache.tree().is_none());
        }
        assert!(query_requires_layout(QueryKind::Geometry));
        assert!(!QueryKind::Geometry.extraction_skippable(true));
    }

    #[test]
    fn w395a_geometry_query_caches_until_epoch_or_viewport_changes() {
        let (doc, styles) = fixture();
        let mut cache = LayoutCache::new();
        let t1 = cache
            .query(QueryKind::Geometry, &doc, &styles, 1280.0, 720.0, 7)
            .expect("geometry runs layout")
            .boxes
            .len();
        assert_eq!(cache.layout_epoch(), 1);
        assert!(cache.is_clean());
        // Same epoch + viewport: cache hit, epoch unchanged, identical tree.
        let e = cache.layout_epoch();
        let t2 = cache
            .query(QueryKind::Geometry, &doc, &styles, 1280.0, 720.0, 7)
            .unwrap()
            .boxes
            .len();
        assert_eq!(cache.layout_epoch(), e);
        assert_eq!(t1, t2);
        // Epoch change forces a fresh pass and bumps the layout epoch.
        let _ = cache.ensure(&doc, &styles, 1280.0, 720.0, 8);
        assert_eq!(cache.layout_epoch(), 2);
        // Viewport change forces a fresh pass too.
        let _ = cache.ensure(&doc, &styles, 1024.0, 720.0, 8);
        assert_eq!(cache.layout_epoch(), 3);
        // Explicit invalidation makes the cache dirty until the next ensure.
        cache.invalidate();
        assert!(!cache.is_clean());
        assert!(cache.tree().is_none());
        let e_before = cache.layout_epoch();
        let _ = cache.ensure(&doc, &styles, 1024.0, 720.0, 8);
        assert_eq!(cache.layout_epoch(), e_before + 1);
    }
}
