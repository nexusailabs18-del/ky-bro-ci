//! KYVELIX-W421A/W422A/W428A — Rust-side bulk reads, visible-only extraction
//! and the JS-shim-free native extraction fast path.
//!
//! All of these run in Rust against the SoA arena with **no JS wrappers**,
//! **no CSS engine** and **no layout**. Visibility filtering uses the W410A
//! inline-visibility fast path (`style`/`hidden` attributes only):
//!
//! * `display:none` / `hidden` prunes the whole subtree;
//! * `visibility:hidden|collapse` hides the element and its text but the
//!   subtree is still walked because a descendant `visibility:visible`
//!   overrides it (matching W410A `is_inline_hidden_subtree`).
//!
//! Selector matching (`select_all_with`, in document.rs) deliberately does
//! NOT consult visibility, keeping W410A semantics.
//!
//! ## KYVELIX-W422A escalation rule (JS-shim-free fast path)
//!
//! [`parse_and_extract`] / [`NativeExtractionStream`] parse HTML bytes into a
//! [`Document`] and produce title / visible text / links / attrs / optional
//! node list in one call, without the JS DOM shim. It is safe when the page
//! is server-rendered and does not need CSS-driven visibility:
//!
//! * `has_scripts`: a `<script>` exists, so page JS may mutate the DOM or
//!   build an SPA after load. The fast path sees the pre-script tree only;
//!   callers that need post-script content MUST use the existing JS path.
//! * `has_stylesheets` / `css_visibility_unresolved`: a `<style>` or
//!   `<link rel=stylesheet>` exists. Class/selector-driven `display:none`
//!   cannot be resolved without the CSS engine (no `css` dependency here),
//!   so elements hidden by stylesheet rules remain in `text`/`attrs`.
//!   Escalate to the full CSS cascade (existing path) when
//!   `only_visible && css_visibility_unresolved`; otherwise the caller can
//!   accept inline-only visibility explicitly.
//!
//! Inline `style="display:none"`, `visibility:hidden|collapse` and the
//! `hidden` attribute are always honored (same W410A semantics as the JS
//! shim's inline filter).
//!
//! ## KYVELIX-W760A rendered text (the extraction `text` contract)
//!
//! `text` is the **rendered** text of the extracted subtree, produced with the
//! same html "rendered text collection" rules as `Document::innerText`
//! (`crate::inner_text`): elements that generate no box (`script`, `style`,
//! `template`, `noscript`, `head`, `title`, `meta`, `link`, …, and a closed
//! `<dialog>`) contribute nothing; block-level boxes emit their required line
//! break count before and after their children (2 for `<p>`, 1 otherwise,
//! runs collapse to max), `<br>` is one LF, table cells end with a TAB / rows
//! with an LF (except the last), collapsible whitespace collapses to one space
//! and is removed at line edges, and `white-space: pre*` (`<pre>`, `listing`,
//! `xmp`, `plaintext`, `textarea`) is preserved. `normalize_whitespace` then
//! collapses the rendered result to single spaces (JS `norm()` parity);
//! `only_visible: false` keeps the raw textContent-parity concatenation
//! (no separators, no collapsing — non-rendered elements are still excluded).
//! This is what makes a script-heavy page (YouTube/BBC) report its visible
//! text instead of tens of KB of bundle source (W758A §5 / W760A).
//!
//! ## KYVELIX-W781A title text contract
//!
//! `title` is the html spec's `document.title` getter: the first HTML
//! `<title>` element's text content with ASCII whitespace **stripped and
//! collapsed** to single spaces (never the raw RCDATA formatting of a
//! multi-line `<head>`). An explicitly set `Document::title` field still wins
//! verbatim.
//!
//! ## KYVELIX-W428A allocation cleanup
//!
//! The owned [`NativeExtraction`] API keeps its exact shape (String fields)
//! but now pre-sizes its Vecs/Strings from document counts, normalizes
//! whitespace while appending (no intermediate String), and reuses the title
//! buffer. Three allocation-light variants share the same traversal:
//!
//! * [`extract_document_ref`] / [`Document::extraction_snapshot_ref`] —
//!   borrowed `&'a str` spans into the parsed [`Document`] (zero per-attr /
//!   per-href / per-tag allocations; link text borrows a single text child).
//! * [`extract_document_compact`] / [`parse_and_extract_compact`] — owned
//!   result with one shared string arena + [`StrSpan`] offsets (one arena
//!   allocation instead of 3 per attribute).
//! * [`NativeExtractionBuffers`] / [`extract_document_into`] /
//!   [`parse_and_extract_buffered`] — caller-owned reusable buffers; after
//!   warmup repeated extractions reuse every Vec/String capacity (near-zero
//!   extraction allocations).
//!
//! Streaming: `feed` is O(chunk) and never parses; `finish` parses once and
//! reuses the arena capacity from any prior `partial_extraction` /
//! `partial_if_ready` call. `partial_if_ready(min_new_bytes)` throttles
//! reparses and returns the cached partial result when not enough new bytes
//! arrived.

use crate::arena::NodeData;
use crate::node::NodeId;
use crate::Document;
use smallvec::SmallVec;
use std::borrow::Cow;
use std::fmt;

/// Options for [`Document::extraction_snapshot_with`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExtractionOptions {
    pub include_text: bool,
    pub include_attrs: bool,
    pub include_links: bool,
    /// Skip inline-hidden elements/text (`display:none`, `hidden`,
    /// `visibility:hidden|collapse`) using the W410A fast path. No CSS.
    ///
    /// KYVELIX-W760A: `true` also renders `text` with the html "rendered text
    /// collection" rules (shared with `Document::innerText`); `false` keeps the
    /// raw textContent-parity concatenation.
    pub only_visible: bool,
}

impl Default for ExtractionOptions {
    fn default() -> Self {
        Self {
            include_text: true,
            include_attrs: true,
            include_links: true,
            only_visible: true,
        }
    }
}

/// One visible element attribute captured in an extraction snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractedAttr {
    pub node: NodeId,
    pub tag: String,
    pub name: String,
    pub value: String,
}

/// One visible `<a href>` / `<area href>` link captured in a snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractedLink {
    pub node: NodeId,
    /// Raw `href` attribute value.
    pub href: String,
    /// `href` resolved against the document base URL / URL, when parseable.
    pub resolved: Option<String>,
    /// Visible text of the link subtree (inline-visibility filtered).
    pub text: String,
}

/// Wrapper-free extraction result. `text` is visible-only text in document
/// order; `attrs` are attributes of visible elements; `links` are visible
/// anchors with resolved URLs and visible link text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractionSnapshot {
    pub root: NodeId,
    pub text: String,
    pub attrs: Vec<ExtractedAttr>,
    pub links: Vec<ExtractedLink>,
    pub elements_visited: usize,
    pub text_nodes: usize,
    /// Display:none subtrees pruned + visibility-hidden elements/text skipped.
    pub hidden_nodes_skipped: usize,
}

impl Default for ExtractionSnapshot {
    fn default() -> Self {
        Self {
            root: NodeId(0),
            text: String::new(),
            attrs: Vec::new(),
            links: Vec::new(),
            elements_visited: 0,
            text_nodes: 0,
            hidden_nodes_skipped: 0,
        }
    }
}

/// KYVELIX-W422A: optional visible-element entry in the fast-path node list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractedNode {
    pub node: NodeId,
    pub tag: String,
    pub depth: u16,
}

/// KYVELIX-W422A: options for the one-call JS-shim-free extraction path.
///
/// `Default` extracts visible text + attributes + links from `body` with
/// inline visibility, no selector filtering and no text limit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeExtractOptions {
    pub include_text: bool,
    pub include_attrs: bool,
    pub include_links: bool,
    /// Inline-visibility filtering (`display:none`, `hidden`,
    /// `visibility:hidden|collapse`). Stylesheet (class) hiding is NOT
    /// resolved; see the module escalation rule.
    ///
    /// KYVELIX-W760A: this also selects the **text contract**. `true` (the
    /// default, and what every scraper uses) returns the *rendered* text — the
    /// html "rendered text collection" rules shared with `Document::innerText`
    /// (no `script`/`style`/`template`/`noscript`/`head` content, block line
    /// breaks, `<br>`, table tab/row separators, collapsed whitespace,
    /// `<pre>` preserved). `false` keeps the raw textContent-parity
    /// concatenation (no separators, no collapsing; non-rendered elements are
    /// still excluded).
    pub only_visible: bool,
    /// Truncate `text` to at most this many UTF-8 bytes (char-boundary safe).
    pub max_text_len: Option<usize>,
    /// If non-empty, only matching elements and their descendants are
    /// extracted (union, document order; no CSS).
    pub include_selectors: Vec<String>,
    /// Matching elements and their complete subtrees are skipped.
    pub exclude_selectors: Vec<String>,
    /// Capture the visible element list (`NativeExtraction::nodes`).
    pub collect_nodes: bool,
    /// Resolve relative links against this base URL (overrides document URL
    /// for this extraction; absolute hrefs still parse directly).
    pub base_url: Option<String>,
    /// Collapse whitespace runs to single spaces and trim `text`
    /// (JS `norm()` parity for scraper comparisons). Applied on top of the
    /// rendered text, so the block line breaks collapse to single spaces too.
    pub normalize_whitespace: bool,
}

impl Default for NativeExtractOptions {
    fn default() -> Self {
        Self {
            include_text: true,
            include_attrs: true,
            include_links: true,
            only_visible: true,
            max_text_len: None,
            include_selectors: Vec::new(),
            exclude_selectors: Vec::new(),
            collect_nodes: false,
            base_url: None,
            normalize_whitespace: false,
        }
    }
}

/// KYVELIX-W422A: one-call JS-shim-free extraction result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeExtraction {
    pub root: NodeId,
    pub title: String,
    pub text: String,
    pub attrs: Vec<ExtractedAttr>,
    pub links: Vec<ExtractedLink>,
    /// Visible elements in document order (empty unless `collect_nodes`).
    pub nodes: Vec<ExtractedNode>,
    pub elements_visited: usize,
    pub text_nodes: usize,
    pub hidden_nodes_skipped: usize,
    pub excluded_nodes_skipped: usize,
    pub truncated: bool,
    /// The parsed document contains `<script>` (page JS may mutate/build the
    /// DOM after load — use the existing JS path when that content matters).
    pub has_scripts: bool,
    /// `<style>` or `<link rel=stylesheet>` present.
    pub has_stylesheets: bool,
    /// `only_visible && has_stylesheets`: class/selector-driven visibility
    /// cannot be resolved natively, so the visible text may still contain
    /// stylesheet-hidden content (see the module escalation rule).
    pub css_visibility_unresolved: bool,
    pub metadata: crate::DocumentMetadata,
}

impl NativeExtraction {
    /// True when page JS can change the DOM after this (pre-script) snapshot;
    /// callers that need post-script content must use the existing JS path.
    pub fn requires_js_dom_fallback(&self) -> bool {
        self.has_scripts
    }

    /// True when stylesheet-driven visibility was requested but cannot be
    /// resolved by the native fast path.
    pub fn requires_css_visibility_fallback(&self) -> bool {
        self.css_visibility_unresolved
    }
}

/// One-call fast path result: the parsed document (for callers that also
/// want node handles/selector reads) plus the extraction payload.
#[derive(Debug)]
pub struct NativeExtractionResult {
    pub document: Document,
    pub extraction: NativeExtraction,
}

/// KYVELIX-W422A fast-path errors (byte decoding / selector compile).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NativeExtractError {
    InvalidUtf8(String),
    Selector(String),
}

impl fmt::Display for NativeExtractError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            NativeExtractError::InvalidUtf8(e) => write!(f, "invalid UTF-8 HTML input: {e}"),
            NativeExtractError::Selector(e) => write!(f, "invalid extraction selector: {e}"),
        }
    }
}

impl std::error::Error for NativeExtractError {}

// ---------------------------------------------------------------------------
// KYVELIX-W428A: allocation-light extraction variants
// ---------------------------------------------------------------------------

/// Byte span into a shared string arena (compact extraction results).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct StrSpan {
    pub off: u32,
    pub len: u32,
}

impl StrSpan {
    #[inline]
    pub fn get<'a>(&self, arena: &'a str) -> &'a str {
        let start = self.off as usize;
        let end = start + self.len as usize;
        arena.get(start..end).unwrap_or("")
    }
}

/// Compact attribute: tag/name/value are spans into
/// [`NativeExtractionCompact::strings`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompactAttr {
    pub node: NodeId,
    pub tag: StrSpan,
    pub name: StrSpan,
    pub value: StrSpan,
}

/// Compact link: `href`, `resolved` and `text` are spans into the shared
/// string arena.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompactLink {
    pub node: NodeId,
    pub href: StrSpan,
    pub resolved: Option<StrSpan>,
    pub text: StrSpan,
}

/// Compact visible-element entry: `tag` is a span into the shared arena.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompactNode {
    pub node: NodeId,
    pub tag: StrSpan,
    pub depth: u16,
}

/// KYVELIX-W428A: owned extraction result with all tag/name/value/href/link
/// text/title strings packed into one `strings` arena (one allocation instead
/// of 3 per attribute). Output is identical to [`NativeExtraction`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeExtractionCompact {
    pub root: NodeId,
    pub title: StrSpan,
    /// Shared string arena for title, attr tag/name/value, link href/text,
    /// node tags.
    pub strings: String,
    pub text: String,
    pub attrs: Vec<CompactAttr>,
    pub links: Vec<CompactLink>,
    pub nodes: Vec<CompactNode>,
    pub elements_visited: usize,
    pub text_nodes: usize,
    pub hidden_nodes_skipped: usize,
    pub excluded_nodes_skipped: usize,
    pub truncated: bool,
    pub has_scripts: bool,
    pub has_stylesheets: bool,
    pub css_visibility_unresolved: bool,
    pub metadata: crate::DocumentMetadata,
}

impl NativeExtractionCompact {
    #[inline]
    pub fn title(&self) -> &str {
        self.title.get(&self.strings)
    }
    #[inline]
    pub fn attr_tag(&self, a: &CompactAttr) -> &str {
        a.tag.get(&self.strings)
    }
    #[inline]
    pub fn attr_name(&self, a: &CompactAttr) -> &str {
        a.name.get(&self.strings)
    }
    #[inline]
    pub fn attr_value(&self, a: &CompactAttr) -> &str {
        a.value.get(&self.strings)
    }
    #[inline]
    pub fn link_href(&self, l: &CompactLink) -> &str {
        l.href.get(&self.strings)
    }
    #[inline]
    pub fn link_resolved(&self, l: &CompactLink) -> Option<&str> {
        l.resolved.map(|s| s.get(&self.strings))
    }
    #[inline]
    pub fn link_text(&self, l: &CompactLink) -> &str {
        l.text.get(&self.strings)
    }
    #[inline]
    pub fn node_tag(&self, n: &CompactNode) -> &str {
        n.tag.get(&self.strings)
    }

    /// Iterate `(node, tag, name, value)` over extracted attributes.
    pub fn attrs_iter(&self) -> impl Iterator<Item = (NodeId, &str, &str, &str)> + '_ {
        self.attrs.iter().map(move |a| {
            (
                a.node,
                a.tag.get(&self.strings),
                a.name.get(&self.strings),
                a.value.get(&self.strings),
            )
        })
    }

    /// Iterate `(node, href, resolved, text)` over extracted links.
    pub fn links_iter(&self) -> impl Iterator<Item = (NodeId, &str, Option<&str>, &str)> + '_ {
        self.links.iter().map(move |l| {
            (
                l.node,
                l.href.get(&self.strings),
                l.resolved.map(|s| s.get(&self.strings)),
                l.text.get(&self.strings),
            )
        })
    }

    /// Iterate `(node, tag, depth)` over extracted visible elements.
    pub fn nodes_iter(&self) -> impl Iterator<Item = (NodeId, &str, u16)> + '_ {
        self.nodes
            .iter()
            .map(move |n| (n.node, n.tag.get(&self.strings), n.depth))
    }

    /// Materialize the owned [`NativeExtraction`] shape (parity/testing).
    pub fn to_owned_extraction(&self) -> NativeExtraction {
        NativeExtraction {
            root: self.root,
            title: self.title().to_string(),
            text: self.text.clone(),
            attrs: self
                .attrs
                .iter()
                .map(|a| ExtractedAttr {
                    node: a.node,
                    tag: a.tag.get(&self.strings).to_string(),
                    name: a.name.get(&self.strings).to_string(),
                    value: a.value.get(&self.strings).to_string(),
                })
                .collect(),
            links: self
                .links
                .iter()
                .map(|l| ExtractedLink {
                    node: l.node,
                    href: l.href.get(&self.strings).to_string(),
                    resolved: l.resolved.map(|s| s.get(&self.strings).to_string()),
                    text: l.text.get(&self.strings).to_string(),
                })
                .collect(),
            nodes: self
                .nodes
                .iter()
                .map(|n| ExtractedNode {
                    node: n.node,
                    tag: n.tag.get(&self.strings).to_string(),
                    depth: n.depth,
                })
                .collect(),
            elements_visited: self.elements_visited,
            text_nodes: self.text_nodes,
            hidden_nodes_skipped: self.hidden_nodes_skipped,
            excluded_nodes_skipped: self.excluded_nodes_skipped,
            truncated: self.truncated,
            has_scripts: self.has_scripts,
            has_stylesheets: self.has_stylesheets,
            css_visibility_unresolved: self.css_visibility_unresolved,
            metadata: self.metadata.clone(),
        }
    }
}

/// One-call compact result: parsed document + compact extraction.
#[derive(Debug)]
pub struct NativeExtractionCompactResult {
    pub document: Document,
    pub extraction: NativeExtractionCompact,
}

/// Borrowed attribute (zero-copy slices into the parsed [`Document`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractedAttrRef<'a> {
    pub node: NodeId,
    pub tag: &'a str,
    pub name: &'a str,
    pub value: &'a str,
}

/// Borrowed link: `href` borrows the document; `resolved` borrows the href
/// when it is already canonical; `text` borrows a single text child when
/// possible, otherwise owns the collected string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractedLinkRef<'a> {
    pub node: NodeId,
    pub href: &'a str,
    pub resolved: Option<Cow<'a, str>>,
    pub text: Cow<'a, str>,
}

/// Borrowed visible-element entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractedNodeRef<'a> {
    pub node: NodeId,
    pub tag: &'a str,
    pub depth: u16,
}

/// Borrowed extraction snapshot (W421A shape, zero per-attr clones).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractionSnapshotRef<'a> {
    pub root: NodeId,
    pub text: String,
    pub attrs: Vec<ExtractedAttrRef<'a>>,
    pub links: Vec<ExtractedLinkRef<'a>>,
    pub elements_visited: usize,
    pub text_nodes: usize,
    pub hidden_nodes_skipped: usize,
}

/// Borrowed fast-path extraction result (lifetime tied to the [`Document`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeExtractionRef<'a> {
    pub root: NodeId,
    pub title: Cow<'a, str>,
    pub text: String,
    pub attrs: Vec<ExtractedAttrRef<'a>>,
    pub links: Vec<ExtractedLinkRef<'a>>,
    pub nodes: Vec<ExtractedNodeRef<'a>>,
    pub elements_visited: usize,
    pub text_nodes: usize,
    pub hidden_nodes_skipped: usize,
    pub excluded_nodes_skipped: usize,
    pub truncated: bool,
    pub has_scripts: bool,
    pub has_stylesheets: bool,
    pub css_visibility_unresolved: bool,
    pub metadata: crate::DocumentMetadata,
}

impl<'a> NativeExtractionRef<'a> {
    /// Materialize the owned [`NativeExtraction`] shape (parity/testing).
    pub fn to_owned_extraction(&self) -> NativeExtraction {
        NativeExtraction {
            root: self.root,
            title: self.title.as_ref().to_string(),
            text: self.text.clone(),
            attrs: self
                .attrs
                .iter()
                .map(|a| ExtractedAttr {
                    node: a.node,
                    tag: a.tag.to_string(),
                    name: a.name.to_string(),
                    value: a.value.to_string(),
                })
                .collect(),
            links: self
                .links
                .iter()
                .map(|l| ExtractedLink {
                    node: l.node,
                    href: l.href.to_string(),
                    resolved: l.resolved.as_ref().map(|r| r.as_ref().to_string()),
                    text: l.text.as_ref().to_string(),
                })
                .collect(),
            nodes: self
                .nodes
                .iter()
                .map(|n| ExtractedNode {
                    node: n.node,
                    tag: n.tag.to_string(),
                    depth: n.depth,
                })
                .collect(),
            elements_visited: self.elements_visited,
            text_nodes: self.text_nodes,
            hidden_nodes_skipped: self.hidden_nodes_skipped,
            excluded_nodes_skipped: self.excluded_nodes_skipped,
            truncated: self.truncated,
            has_scripts: self.has_scripts,
            has_stylesheets: self.has_stylesheets,
            css_visibility_unresolved: self.css_visibility_unresolved,
            metadata: self.metadata.clone(),
        }
    }
}

/// KYVELIX-W428A: caller-owned reusable extraction buffers. Repeated
/// [`extract_document_into`] / [`parse_and_extract_buffered`] calls reuse
/// every Vec/String capacity (including per-attribute tag/name/value
/// Strings), so after warmup extraction performs near-zero allocations.
#[derive(Debug, Clone)]
pub struct NativeExtractionBuffers {
    pub root: NodeId,
    pub title: String,
    pub text: String,
    pub attrs: Vec<ExtractedAttr>,
    pub links: Vec<ExtractedLink>,
    pub nodes: Vec<ExtractedNode>,
    pub elements_visited: usize,
    pub text_nodes: usize,
    pub hidden_nodes_skipped: usize,
    pub excluded_nodes_skipped: usize,
    pub truncated: bool,
    pub has_scripts: bool,
    pub has_stylesheets: bool,
    pub css_visibility_unresolved: bool,
    pub metadata: crate::DocumentMetadata,
    include_mask: Vec<bool>,
    exclude_mask: Vec<bool>,
}

impl Default for NativeExtractionBuffers {
    fn default() -> Self {
        Self {
            root: NodeId(0),
            title: String::new(),
            text: String::new(),
            attrs: Vec::new(),
            links: Vec::new(),
            nodes: Vec::new(),
            elements_visited: 0,
            text_nodes: 0,
            hidden_nodes_skipped: 0,
            excluded_nodes_skipped: 0,
            truncated: false,
            has_scripts: false,
            has_stylesheets: false,
            css_visibility_unresolved: false,
            metadata: crate::DocumentMetadata::default(),
            include_mask: Vec::new(),
            exclude_mask: Vec::new(),
        }
    }
}

impl NativeExtractionBuffers {
    pub fn new() -> Self {
        Self::default()
    }

    /// Clear logical contents while keeping all capacities.
    pub fn clear(&mut self) {
        self.root = NodeId(0);
        self.title.clear();
        self.text.clear();
        self.attrs.clear();
        self.links.clear();
        self.nodes.clear();
        self.elements_visited = 0;
        self.text_nodes = 0;
        self.hidden_nodes_skipped = 0;
        self.excluded_nodes_skipped = 0;
        self.truncated = false;
        self.has_scripts = false;
        self.has_stylesheets = false;
        self.css_visibility_unresolved = false;
        self.metadata = crate::DocumentMetadata::default();
    }

    /// Extract from `doc` into these buffers (reusing capacities).
    pub fn extract(
        &mut self,
        doc: &Document,
        opts: &NativeExtractOptions,
    ) -> Result<(), NativeExtractError> {
        extract_document_into(doc, opts, self)
    }

    /// Materialize the owned [`NativeExtraction`] shape (parity/testing).
    pub fn to_owned_extraction(&self) -> NativeExtraction {
        NativeExtraction {
            root: self.root,
            title: self.title.clone(),
            text: self.text.clone(),
            attrs: self.attrs.clone(),
            links: self.links.clone(),
            nodes: self.nodes.clone(),
            elements_visited: self.elements_visited,
            text_nodes: self.text_nodes,
            hidden_nodes_skipped: self.hidden_nodes_skipped,
            excluded_nodes_skipped: self.excluded_nodes_skipped,
            truncated: self.truncated,
            has_scripts: self.has_scripts,
            has_stylesheets: self.has_stylesheets,
            css_visibility_unresolved: self.css_visibility_unresolved,
            metadata: self.metadata.clone(),
        }
    }
}

// ---------------------------------------------------------------------------
// Internal traversal (shared by every extraction variant)
// ---------------------------------------------------------------------------

/// Internal traversal plan; `None` masks preserve the W421A snapshot
/// semantics exactly.
struct ExtractPlan<'p> {
    opts: ExtractionOptions,
    include: Option<&'p [bool]>,
    exclude: Option<&'p [bool]>,
    max_text_len: Option<usize>,
    collect_nodes: bool,
    normalize_whitespace: bool,
}

/// Result of the shared DFS walk (text + counters).
struct WalkResult {
    elements_visited: usize,
    text_nodes: usize,
    hidden_nodes_skipped: usize,
    excluded_nodes_skipped: usize,
    truncated: bool,
    text: String,
}

impl WalkResult {
    fn excluded_root(text: String) -> Self {
        Self {
            elements_visited: 0,
            text_nodes: 0,
            hidden_nodes_skipped: 1,
            excluded_nodes_skipped: 1,
            truncated: false,
            text,
        }
    }
}

/// Sink for per-element extraction payloads. Implementations decide whether
/// strings are cloned (owned), borrowed (`&'a str`), interned into a shared
/// arena (compact), or copied into reusable buffers.
pub(crate) trait ExtractSink<'a> {
    fn push_attr(&mut self, node: NodeId, tag: &'a str, name: &'a str, value: &'a str);
    /// The sink resolves the href and collects link text itself so reusable
    /// buffers can write directly into their per-link Strings (zero alloc).
    fn push_link(
        &mut self,
        doc: &'a Document,
        node: NodeId,
        href: &'a str,
        include_text: bool,
        normalize: bool,
    );
    fn push_node(&mut self, node: NodeId, tag: &'a str, depth: u16);
}

/// Text accumulator: applies `max_text_len` (char-boundary safe) and, when
/// `normalize` is set, collapses whitespace runs to one space and trims
/// **while appending** — identical to `normalize_ws(concat)` with no
/// intermediate String.
struct TextAccum {
    out: String,
    normalize: bool,
    max: Option<usize>,
    truncated: bool,
    pending_space: bool,
    limit_reached: bool,
}

impl TextAccum {
    fn new(out: String, normalize: bool, max: Option<usize>) -> Self {
        Self {
            out,
            normalize,
            max,
            truncated: false,
            pending_space: false,
            limit_reached: false,
        }
    }

    #[inline]
    fn push(&mut self, s: &str) {
        if s.is_empty() {
            return;
        }
        if self.limit_reached {
            self.truncated = true;
            return;
        }
        if !self.normalize {
            match self.max {
                None => self.out.push_str(s),
                Some(limit) => {
                    let remaining = limit.saturating_sub(self.out.len());
                    if remaining == 0 {
                        self.truncated = true;
                        return;
                    }
                    if s.len() <= remaining {
                        self.out.push_str(s);
                    } else {
                        let mut end = remaining;
                        while end > 0 && !s.is_char_boundary(end) {
                            end -= 1;
                        }
                        self.out.push_str(&s[..end]);
                        self.truncated = true;
                        self.limit_reached = true;
                    }
                }
            }
        } else {
            for ch in s.chars() {
                if ch.is_whitespace() || ch == '\u{FEFF}' || ch == '\u{00A0}' {
                    self.pending_space = !self.out.is_empty();
                } else {
                    if self.pending_space {
                        if !self.push_char(' ') {
                            return;
                        }
                        self.pending_space = false;
                    }
                    if !self.push_char(ch) {
                        return;
                    }
                }
            }
        }
    }

    #[inline]
    fn push_char(&mut self, ch: char) -> bool {
        if let Some(limit) = self.max {
            if self.out.len() + ch.len_utf8() > limit {
                self.truncated = true;
                self.limit_reached = true;
                return false;
            }
        }
        self.out.push(ch);
        true
    }
}

/// KYVELIX-W760A: the extraction-text accumulator. The default (`only_visible`)
/// path renders with the html innerText rules ([`crate::inner_text`]); the
/// `only_visible: false` path keeps the raw textContent-parity concatenation.
enum Acc {
    Rendered(crate::inner_text::RenderedAccum),
    Raw(TextAccum),
}

impl Acc {
    #[inline]
    fn text(&mut self, s: &str, pre: bool) {
        match self {
            Acc::Rendered(a) => a.push_text(s, pre),
            Acc::Raw(a) => a.push(s),
        }
    }

    #[inline]
    fn sep(&mut self, sep: crate::inner_text::Sep) {
        if let Acc::Rendered(a) = self {
            a.push_sep(sep);
        }
    }

    /// `(text, truncated)`.
    fn finish(self) -> (String, bool) {
        match self {
            Acc::Rendered(a) => a.finish(),
            Acc::Raw(a) => {
                let truncated = a.truncated;
                (a.out, truncated)
            }
        }
    }
}

/// DFS step for [`Document::walk_extract`]: visit a node, or emit a trailing
/// rendered separator once its subtree is done (the "after the children" half
/// of the html block rule, shared with `inner_text.rs`).
enum Step {
    Node(NodeId, bool, bool, u16, bool),
    Emit(crate::inner_text::Sep),
}

/// Collapse runs of JS-relevant whitespace to one space and trim.
#[cfg(test)]
fn normalize_ws(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut pending_space = false;
    for ch in s.chars() {
        if ch.is_whitespace() || ch == '\u{FEFF}' || ch == '\u{00A0}' {
            pending_space = !out.is_empty();
        } else {
            if pending_space {
                out.push(' ');
                pending_space = false;
            }
            out.push(ch);
        }
    }
    out
}

/// KYVELIX-W781A: the html spec's *strip and collapse ASCII whitespace* used by
/// the `document.title` getter (and `HTMLTitleElement.text`). `<title>` is
/// RCDATA, so the source formatting of a multi-line `<head>` is part of its
/// text content; a scraper must still get `"Foo Bar"`, never `"Foo\n    Bar"`.
/// Also trims (the strip step), so it replaces the former `trim_in_place`.
fn collapse_ascii_whitespace_in_place(s: &mut String) {
    #[inline]
    fn is_ws(b: u8) -> bool {
        matches!(b, b' ' | b'\t' | b'\n' | b'\x0C' | b'\r')
    }
    let b = s.as_bytes();
    let needs = match (b.first(), b.last()) {
        (Some(&f), Some(&l)) => {
            is_ws(f) || is_ws(l) || b.windows(2).any(|w| is_ws(w[0]) && is_ws(w[1]))
        }
        _ => false,
    };
    if !needs {
        return;
    }
    let mut out = String::with_capacity(s.len());
    for word in s.split_ascii_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
    }
    *s = out;
}

/// Cheap upper-bound counts from the dense archetype payload columns (no
/// tree walk, no visibility): used to pre-size result Vecs/Strings.
/// KYVELIX-W503A: merged the former `estimate_counts` + `estimate_string_bytes`
/// passes into one scan of the element/text columns.
fn estimate_counts(doc: &Document) -> (usize, usize, usize, usize, usize) {
    let mut attrs = 0usize;
    let mut links = 0usize;
    let mut string_bytes = 0usize;
    for n in &doc.arena.element_array {
        if let Some(e) = n.data.as_element() {
            attrs += e.attrs.len();
            if e.tag_name == "a" || e.tag_name == "area" {
                links += 1;
            }
            string_bytes += e.tag_name.len() * (1 + e.attrs.len());
            for a in e.attrs.iter() {
                string_bytes += a.name.len() + a.value.len();
            }
        }
    }
    let mut text_bytes = 0usize;
    for n in &doc.arena.text_content_array {
        if let Some(t) = n.data.as_text() {
            text_bytes += t.len();
        }
    }
    (attrs, links, doc.arena.element_array.len(), text_bytes, string_bytes)
}

impl Document {
    /// Copy the attribute `name` of `id` into `out` (buffer reused: cleared
    /// then filled). Returns `true` when present; `false` leaves `out`
    /// cleared. Zero allocation after the caller's buffer is warm.
    pub fn get_attr_into(&self, id: NodeId, name: &str, out: &mut String) -> bool {
        out.clear();
        if let Some(v) = self.node(id).and_then(|n| n.get_attr(name)) {
            out.push_str(v);
            true
        } else {
            false
        }
    }

    /// Append the inline-visible text of `id`'s subtree into `out`.
    /// Returns the number of text nodes appended. Skips `display:none` /
    /// `hidden` subtrees and `visibility:hidden|collapse` text, honoring
    /// descendant `visibility:visible` overrides. No CSS/layout.
    pub fn collect_text_into(&self, id: NodeId, out: &mut String) -> usize {
        self.collect_text_with(id, |s| out.push_str(s))
    }

    /// Shared inline-visible text walk with a caller-supplied push closure.
    fn collect_text_with<F: FnMut(&str)>(&self, id: NodeId, mut push: F) -> usize {
        if !self.arena.is_live(id) {
            return 0;
        }
        let (anc_dn, anc_vh) = self.arena.ancestor_inline_state(id);
        if anc_dn {
            return 0;
        }
        // Stack entry: (node, inherited effective visibility:hidden).
        let mut stack: SmallVec<[(NodeId, bool); 128]> = SmallVec::new();
        stack.push((id, anc_vh));
        let mut count = 0usize;
        while let Some((cur, inh_hidden)) = stack.pop() {
            let Some(node) = self.node(cur) else { continue };
            match &node.data {
                NodeData::Text(text) => {
                    if !inh_hidden {
                        push(text);
                        count += 1;
                    }
                }
                NodeData::Element(elem) => {
                    // KYVELIX-W758A: `script`/`style`/`template`/`noscript`/…
                    // never render, so their text is not visible text.
                    if crate::inner_text::is_non_rendered_tag(elem.tag_name.as_str()) {
                        continue;
                    }
                    let (dn, own_vis) = self.arena.inline_visibility_own_state(cur);
                    // display:none / hidden attr prunes the whole subtree.
                    if dn {
                        continue;
                    }
                    // visibility:hidden does not prune: a child may set
                    // visibility:visible, so keep descending with the state.
                    let eff_hidden = own_vis.unwrap_or(inh_hidden);
                    if let Some(children) = self.children(cur) {
                        stack.extend(children.iter().rev().map(|&c| (c, eff_hidden)));
                    }
                }
                NodeData::DocumentFragment => {
                    if let Some(children) = self.children(cur) {
                        stack.extend(children.iter().rev().map(|&c| (c, inh_hidden)));
                    }
                }
                _ => {}
            }
        }
        count
    }

    /// Collect inline-visible link text into a caller-owned buffer (cleared
    /// first, capacity reused). Applies whitespace normalization while
    /// appending when `normalize` is set.
    pub(crate) fn collect_link_text_into(&self, id: NodeId, normalize: bool, out: &mut String) {
        out.clear();
        let (anc_dn, anc_vh) = self.arena.ancestor_inline_state(id);
        let (own_dn, own_vis) = self.arena.inline_visibility_own_state(id);
        let eff_hidden = own_vis.unwrap_or(anc_vh);
        if anc_dn || own_dn || eff_hidden {
            return;
        }
        if !normalize {
            self.collect_text_with(id, |s| out.push_str(s));
        } else {
            let mut acc = TextAccum::new(std::mem::take(out), true, None);
            self.collect_text_with(id, |s| acc.push(s));
            *out = acc.out;
        }
    }

    /// Link text for a borrowed result: borrows a single visible text child
    /// when not normalizing (zero allocation), otherwise collects into
    /// `scratch` and returns an owned copy (one exact allocation).
    fn collect_link_text_cow<'a>(
        &'a self,
        id: NodeId,
        normalize: bool,
        scratch: &mut String,
    ) -> Cow<'a, str> {
        let (anc_dn, anc_vh) = self.arena.ancestor_inline_state(id);
        let (own_dn, own_vis) = self.arena.inline_visibility_own_state(id);
        let eff_hidden = own_vis.unwrap_or(anc_vh);
        if anc_dn || own_dn || eff_hidden {
            return Cow::Borrowed("");
        }
        if !normalize {
            if let Some(children) = self.children(id) {
                if children.is_empty() {
                    return Cow::Borrowed("");
                }
                if children.len() == 1 {
                    if let Some(t) = self.node(children[0]).and_then(|n| n.data.as_text()) {
                        return Cow::Borrowed(t);
                    }
                }
            } else {
                return Cow::Borrowed("");
            }
        }
        self.collect_link_text_into(id, normalize, scratch);
        Cow::Owned(scratch.clone())
    }

    /// Visible-only extraction snapshot over `root` with default options.
    pub fn extraction_snapshot(&self, root: NodeId) -> ExtractionSnapshot {
        self.extraction_snapshot_with(root, &ExtractionOptions::default())
    }

    /// Visible-only extraction snapshot (text / attrs / links) over `root`
    /// including `root` itself. Works on document roots and detached
    /// fragments/elements alike. No JS wrappers, no CSS, no layout.
    pub fn extraction_snapshot_with(
        &self,
        root: NodeId,
        opts: &ExtractionOptions,
    ) -> ExtractionSnapshot {
        let plan = ExtractPlan {
            opts: *opts,
            include: None,
            exclude: None,
            max_text_len: None,
            collect_nodes: false,
            normalize_whitespace: false,
        };
        let (attrs_est, links_est, _, text_est, _) = estimate_counts(self);
        let mut sink = OwnedSink {
            attrs: Vec::with_capacity(if opts.include_attrs { attrs_est } else { 0 }),
            links: Vec::with_capacity(if opts.include_links { links_est } else { 0 }),
            nodes: Vec::new(),
            link_scratch: String::new(),
        };
        let text_buf = if opts.include_text {
            String::with_capacity(text_est)
        } else {
            String::new()
        };
        let wr = self.walk_extract(root, true, &plan, &mut sink, text_buf);
        ExtractionSnapshot {
            root,
            text: wr.text,
            attrs: sink.attrs,
            links: sink.links,
            elements_visited: wr.elements_visited,
            text_nodes: wr.text_nodes,
            hidden_nodes_skipped: wr.hidden_nodes_skipped,
        }
    }

    /// KYVELIX-W428A: borrowed extraction snapshot — attrs/hrefs/tags are
    /// `&'a str` slices into this document (zero per-attribute allocations).
    pub fn extraction_snapshot_ref<'a>(
        &'a self,
        root: NodeId,
        opts: &ExtractionOptions,
    ) -> ExtractionSnapshotRef<'a> {
        let plan = ExtractPlan {
            opts: *opts,
            include: None,
            exclude: None,
            max_text_len: None,
            collect_nodes: false,
            normalize_whitespace: false,
        };
        let (attrs_est, links_est, _, text_est, _) = estimate_counts(self);
        let mut sink = RefSink {
            attrs: Vec::with_capacity(if opts.include_attrs { attrs_est } else { 0 }),
            links: Vec::with_capacity(if opts.include_links { links_est } else { 0 }),
            nodes: Vec::new(),
            link_scratch: String::new(),
        };
        let text_buf = if opts.include_text {
            String::with_capacity(text_est)
        } else {
            String::new()
        };
        let wr = self.walk_extract(root, true, &plan, &mut sink, text_buf);
        ExtractionSnapshotRef {
            root,
            text: wr.text,
            attrs: sink.attrs,
            links: sink.links,
            elements_visited: wr.elements_visited,
            text_nodes: wr.text_nodes,
            hidden_nodes_skipped: wr.hidden_nodes_skipped,
        }
    }

    /// Shared DFS extraction walk (identical semantics for every variant).
    fn walk_extract<'a, S: ExtractSink<'a>>(
        &'a self,
        root: NodeId,
        inside0: bool,
        plan: &ExtractPlan<'_>,
        sink: &mut S,
        text_out: String,
    ) -> WalkResult {
        let opts = plan.opts;
        // KYVELIX-W760A: the extraction `text` is the *rendered* text — the
        // SAME html "rendered text collection" rules as `Document::innerText`
        // (`inner_text.rs`, shared `kind_and_pre` / `RenderedAccum`): no
        // `script`/`style`/`template`/`noscript`/`head` content, block-level
        // line breaks, `<br>`, table tab/row separators, collapsed whitespace
        // and `<pre>` preserved. `only_visible: false` keeps the raw
        // textContent-parity concatenation (no separators, no collapsing) that
        // the W405A reference fixtures were captured with.
        let rendered = opts.only_visible;
        let mut acc = if rendered {
            Acc::Rendered(crate::inner_text::RenderedAccum::new(
                text_out,
                plan.normalize_whitespace,
                plan.max_text_len,
            ))
        } else {
            Acc::Raw(TextAccum::new(
                text_out,
                plan.normalize_whitespace,
                plan.max_text_len,
            ))
        };
        let mut res = WalkResult {
            elements_visited: 0,
            text_nodes: 0,
            hidden_nodes_skipped: 0,
            excluded_nodes_skipped: 0,
            truncated: false,
            text: String::new(),
        };
        // KYVELIX-WKA47: lazily resolved "the document has a stylesheet"
        // flag for the collapsed-menu heuristic (one document scan, only when
        // an element's class/id actually names a menu pane).
        let mut css_present: Option<bool> = None;
        if !self.arena.is_live(root) {
            let (text, truncated) = acc.finish();
            res.text = text;
            res.truncated = truncated;
            return res;
        }
        if plan
            .exclude
            .and_then(|m| m.get(root.0 as usize).copied())
            .unwrap_or(false)
        {
            res.excluded_nodes_skipped += 1;
            let (text, truncated) = acc.finish();
            res.text = text;
            res.truncated = truncated;
            return res;
        }
        let (anc_dn, anc_vh) = if opts.only_visible {
            self.arena.ancestor_inline_state(root)
        } else {
            (false, false)
        };
        if opts.only_visible && anc_dn {
            res.hidden_nodes_skipped += 1;
            let (text, truncated) = acc.finish();
            res.text = text;
            res.truncated = truncated;
            return res;
        }
        let has_include = plan.include.map(|m| m.iter().any(|&b| b)).unwrap_or(false);
        let root_included = plan
            .include
            .and_then(|m| m.get(root.0 as usize).copied())
            .unwrap_or(false);
        // Stack entry: (node, inherited visibility:hidden, inside include,
        // depth, inherited `white-space: pre*`).
        let mut stack: SmallVec<[Step; 128]> = SmallVec::new();
        stack.push(Step::Node(
            root,
            if opts.only_visible { anc_vh } else { false },
            !has_include || inside0 || root_included,
            0,
            false,
        ));
        while let Some(step) = stack.pop() {
            let (cur, inh_hidden, inside, depth, pre_in) = match step {
                Step::Emit(sep) => {
                    acc.sep(sep);
                    continue;
                }
                Step::Node(n, h, i, d, p) => (n, h, i, d, p),
            };
            let Some(node) = self.node(cur) else { continue };
            match &node.data {
                NodeData::Element(elem) => {
                    if plan
                        .exclude
                        .and_then(|m| m.get(cur.0 as usize).copied())
                        .unwrap_or(false)
                    {
                        res.excluded_nodes_skipped += 1;
                        continue;
                    }
                    // KYVELIX-W758A: an element that generates no box
                    // (`script`/`style`/`template`/`noscript`/`head`/`title`/
                    // `meta`/`link`/…) contributes NO visible text. This was
                    // the "61 KB of script text" half of the extraction text
                    // bug (YouTube/BBC reported their bundle source as page
                    // text, example.com reported its `<style>` block).
                    if crate::inner_text::is_non_rendered_tag(elem.tag_name.as_str()) {
                        res.hidden_nodes_skipped += 1;
                        continue;
                    }
                    let (dn, own_vis) = if opts.only_visible {
                        self.arena.inline_visibility_own_state(cur)
                    } else {
                        (false, None)
                    };
                    if opts.only_visible && dn {
                        res.hidden_nodes_skipped += 1;
                        continue;
                    }
                    let tag = elem.tag_name.as_str();
                    // KYVELIX-W760A: a closed `<dialog>` generates no box.
                    if opts.only_visible && tag == "dialog" && elem.get_attr("open").is_none() {
                        res.hidden_nodes_skipped += 1;
                        continue;
                    }
                    // KYVELIX-WKA16: extraction-only UA hiding that needs no
                    // CSS parse — `aria-hidden="true"` and the children of a
                    // closed `<details>` (UA rule). `inline_visibility` and
                    // `Document::innerText` keep their W410A/W758A semantics.
                    if opts.only_visible && self.arena.extract_ua_hidden(cur) {
                        res.hidden_nodes_skipped += 1;
                        continue;
                    }
                    // KYVELIX-WKA47: extraction-only collapsed-menu heuristic
                    // (no stylesheet fetch). A pane whose closed state is a
                    // *stylesheet* rule is invisible to the inline model; a
                    // class/id name fragment naming a menu pane plus the
                    // link-list shape catches it. Gated twice: only when the
                    // document has a stylesheet at all (nothing can be hidden
                    // by class otherwise) and only for the rendered/`only_visible`
                    // text contract — `innerText` and the W410A probe semantics
                    // are untouched.
                    if opts.only_visible && self.arena.extract_collapsed_menu_token(cur) {
                        let css_present =
                            *css_present.get_or_insert_with(|| self.has_stylesheet_hint());
                        if css_present && self.arena.extract_collapsed_menu(cur) {
                            res.hidden_nodes_skipped += 1;
                            continue;
                        }
                    }
                    let eff_hidden = if opts.only_visible {
                        own_vis.unwrap_or(inh_hidden)
                    } else {
                        false
                    };
                    let included_here = inside
                        || !has_include
                        || plan
                            .include
                            .and_then(|m| m.get(cur.0 as usize).copied())
                            .unwrap_or(false);
                    // Rendered separators: a block box emits its required line
                    // break count before AND after its children (the post half
                    // is staged as `Step::Emit` and pops after the subtree),
                    // `<br>` is one LF, a table cell a TAB (unless last in its
                    // row) and a row an LF (unless last in its table).
                    //
                    // `visibility:hidden` does NOT suppress the box (only
                    // `display:none`/`hidden`, already pruned above) — Chrome
                    // keeps a hidden block's line breaks, and so does
                    // `Document::innerText`; gating on the inherited hidden
                    // state here made the two text paths disagree (W760A).
                    let (kind, pre) = if rendered && opts.include_text {
                        crate::inner_text::kind_and_pre(elem, pre_in)
                    } else {
                        (crate::inner_text::Kind::Inline, pre_in)
                    };
                    if rendered && opts.include_text && included_here {
                        if tag == "br" {
                            acc.sep(crate::inner_text::Sep::Br);
                        } else if let crate::inner_text::Kind::Block(n) = kind {
                            acc.sep(crate::inner_text::Sep::Rlc(n));
                            stack.push(Step::Emit(crate::inner_text::Sep::Rlc(n)));
                        } else if kind == crate::inner_text::Kind::Cell {
                            if self.cell_has_next(cur) {
                                stack.push(Step::Emit(crate::inner_text::Sep::Tab));
                            }
                        } else if kind == crate::inner_text::Kind::Row {
                            if self.row_has_next(cur) {
                                stack.push(Step::Emit(crate::inner_text::Sep::Lf));
                            }
                        }
                    }
                    if eff_hidden {
                        res.hidden_nodes_skipped += 1;
                    } else if included_here {
                        res.elements_visited += 1;
                        if plan.collect_nodes {
                            sink.push_node(cur, tag, depth);
                        }
                        if opts.include_attrs {
                            for attr in elem.attrs.iter() {
                                sink.push_attr(cur, tag, &attr.name, &attr.value);
                            }
                        }
                        if opts.include_links && (tag == "a" || tag == "area") {
                            if let Some(href) = elem.get_attr("href") {
                                sink.push_link(
                                    self,
                                    cur,
                                    href,
                                    opts.include_text,
                                    plan.normalize_whitespace,
                                );
                            }
                        }
                    }
                    if let Some(children) = self.children(cur) {
                        let child_inside = included_here;
                        let next_depth = depth.saturating_add(1);
                        for &c in children.iter().rev() {
                            stack.push(Step::Node(c, eff_hidden, child_inside, next_depth, pre));
                        }
                    }
                }
                NodeData::Text(text) => {
                    if plan
                        .exclude
                        .and_then(|m| m.get(cur.0 as usize).copied())
                        .unwrap_or(false)
                    {
                        res.excluded_nodes_skipped += 1;
                        continue;
                    }
                    if opts.only_visible && inh_hidden {
                        res.hidden_nodes_skipped += 1;
                    } else if inside {
                        res.text_nodes += 1;
                        if opts.include_text {
                            acc.text(text, pre_in);
                        }
                    }
                }
                NodeData::DocumentFragment => {
                    if let Some(children) = self.children(cur) {
                        let next_depth = depth.saturating_add(1);
                        for &c in children.iter().rev() {
                            stack.push(Step::Node(c, inh_hidden, inside, next_depth, pre_in));
                        }
                    }
                }
                _ => {}
            }
        }
        let (text, truncated) = acc.finish();
        res.text = text;
        res.truncated = res.truncated || truncated;
        res
    }

    /// KYVELIX-W503A: single pre-order walk over the document tree (head
    /// included) that collects the first `<title>` text (when `want_title`
    /// and `self.title` is empty) and the script/stylesheet hazards.
    /// Returns `(title_found, has_scripts, has_stylesheets)`.
    fn scan_title_and_hazards(
        &self,
        want_title: bool,
        title_out: &mut String,
    ) -> (bool, bool, bool) {
        title_out.clear();
        let mut title_found = false;
        if want_title && !self.title.is_empty() {
            title_out.push_str(&self.title);
            title_found = true;
        }
        let mut has_scripts = false;
        let mut has_stylesheets = false;
        let Some(root) = self.document_element() else {
            return (title_found, false, false);
        };
        let mut stack: SmallVec<[NodeId; 128]> = SmallVec::new();
        stack.push(root);
        while let Some(cur) = stack.pop() {
            if let Some(node) = self.node(cur) {
                if let Some(elem) = node.data.as_element() {
                    match elem.tag_name.as_str() {
                        "script" => has_scripts = true,
                        "style" => has_stylesheets = true,
                        "link" => {
                            if elem
                                .get_attr("rel")
                                .map(|rel| {
                                    rel.split_whitespace()
                                        .any(|t| t.eq_ignore_ascii_case("stylesheet"))
                                })
                                .unwrap_or(false)
                            {
                                has_stylesheets = true;
                            }
                        }
                        "title" if want_title && !title_found => {
                            if elem
                                .namespace
                                .as_deref()
                                .map(|ns| ns == "http://www.w3.org/1999/xhtml")
                                .unwrap_or(true)
                            {
                                self.text_content_into(cur, title_out);
                                // KYVELIX-W781A: `document.title` getter parity
                                // (strip + collapse ASCII whitespace).
                                collapse_ascii_whitespace_in_place(title_out);
                                title_found = true;
                            }
                        }
                        _ => {}
                    }
                }
                if (title_found || !want_title) && has_scripts && has_stylesheets {
                    break;
                }
                if let Some(children) = self.children(cur) {
                    stack.extend(children.iter().rev().copied());
                }
            }
        }
        (title_found, has_scripts, has_stylesheets)
    }

    /// KYVELIX-W428A: write the document title into `out` (cleared first,
    /// capacity reused). Explicit `title` field when set, else the first
    /// `<title>` element's text content, with ASCII whitespace stripped and
    /// collapsed (KYVELIX-W781A, `document.title` getter parity).
    pub fn extraction_title_into(&self, out: &mut String) {
        out.clear();
        if !self.title.is_empty() {
            out.push_str(&self.title);
            return;
        }
        let _ = self.scan_title_and_hazards(true, out);
    }

    /// KYVELIX-W422A: document title text (`document.title` equivalent) —
    /// the explicit `title` field when set, else the first `<title>`
    /// element's text content, with ASCII whitespace stripped and collapsed
    /// (KYVELIX-W781A).
    pub fn extraction_title(&self) -> String {
        let mut out = String::new();
        self.extraction_title_into(&mut out);
        out
    }

    /// KYVELIX-W428A: borrowed title when `doc.title` is set, else owned
    /// `<title>` text (empty borrowed when absent).
    pub fn extraction_title_cow(&self) -> Cow<'_, str> {
        if !self.title.is_empty() {
            return Cow::Borrowed(&self.title);
        }
        let mut out = String::new();
        let (found, _, _) = self.scan_title_and_hazards(true, &mut out);
        if found {
            Cow::Owned(out)
        } else {
            Cow::Borrowed("")
        }
    }

    /// KYVELIX-WKA47: `true` when the document carries a `<style>` element or a
    /// `<link rel=stylesheet>` — i.e. class-driven hiding is *possible*.
    ///
    /// Only consulted by the collapsed-menu heuristic (a page with no
    /// stylesheet cannot hide anything by class name, so the heuristic must not
    /// drop anything there). One document scan, called at most once per
    /// extraction, and only when an element's class/id names a menu pane.
    pub(crate) fn has_stylesheet_hint(&self) -> bool {
        let mut scratch = String::new();
        let (_, _, has_stylesheets) = self.scan_title_and_hazards(false, &mut scratch);
        has_stylesheets
    }

    /// KYVELIX-W503A: combined title + hazards in one walk (used by the
    /// extraction entry points so title and hazard scans share a traversal).
    fn extraction_title_and_hazards_cow(&self) -> (Cow<'_, str>, bool, bool) {        if !self.title.is_empty() {
            let mut dummy = String::new();
            let (_, s, c) = self.scan_title_and_hazards(false, &mut dummy);
            return (Cow::Borrowed(&self.title), s, c);
        }
        let mut out = String::new();
        let (found, s, c) = self.scan_title_and_hazards(true, &mut out);
        if found {
            (Cow::Owned(out), s, c)
        } else {
            (Cow::Borrowed(""), s, c)
        }
    }

    /// KYVELIX-W430A: crate-internal extraction walk that streams attrs/links
    /// into a caller-provided [`ExtractSink`] and returns the counters plus
    /// the visible text. Used by `payload.rs` to encode a compact extraction
    /// snapshot directly into one reusable byte buffer (no intermediate
    /// `ExtractionSnapshot` Vecs). Same plan/options as
    /// [`Document::extraction_snapshot_with`].
    pub(crate) fn walk_extraction_into<'a, S: ExtractSink<'a>>(
        &'a self,
        root: NodeId,
        opts: &ExtractionOptions,
        sink: &mut S,
    ) -> (usize, usize, usize, String) {
        let plan = ExtractPlan {
            opts: *opts,
            include: None,
            exclude: None,
            max_text_len: None,
            collect_nodes: false,
            normalize_whitespace: false,
        };
        let wr = self.walk_extract(root, true, &plan, sink, String::new());
        (
            wr.elements_visited,
            wr.text_nodes,
            wr.hidden_nodes_skipped,
            wr.text,
        )
    }
}

// ---------------------------------------------------------------------------
// Sinks
// ---------------------------------------------------------------------------

struct OwnedSink {
    attrs: Vec<ExtractedAttr>,
    links: Vec<ExtractedLink>,
    nodes: Vec<ExtractedNode>,
    link_scratch: String,
}

impl<'a> ExtractSink<'a> for OwnedSink {
    fn push_attr(&mut self, node: NodeId, tag: &'a str, name: &'a str, value: &'a str) {
        self.attrs.push(ExtractedAttr {
            node,
            tag: tag.to_string(),
            name: name.to_string(),
            value: value.to_string(),
        });
    }
    fn push_link(
        &mut self,
        doc: &'a Document,
        node: NodeId,
        href: &'a str,
        include_text: bool,
        normalize: bool,
    ) {
        let resolved = doc.resolve_url(href);
        if include_text {
            doc.collect_link_text_into(node, normalize, &mut self.link_scratch);
        } else {
            self.link_scratch.clear();
        }
        let text = self.link_scratch.clone();
        self.links.push(ExtractedLink {
            node,
            href: href.to_string(),
            resolved,
            text,
        });
    }
    fn push_node(&mut self, node: NodeId, tag: &'a str, depth: u16) {
        self.nodes.push(ExtractedNode {
            node,
            tag: tag.to_string(),
            depth,
        });
    }
}

struct RefSink<'a> {
    attrs: Vec<ExtractedAttrRef<'a>>,
    links: Vec<ExtractedLinkRef<'a>>,
    nodes: Vec<ExtractedNodeRef<'a>>,
    link_scratch: String,
}

impl<'a> ExtractSink<'a> for RefSink<'a> {
    fn push_attr(&mut self, node: NodeId, tag: &'a str, name: &'a str, value: &'a str) {
        self.attrs.push(ExtractedAttrRef {
            node,
            tag,
            name,
            value,
        });
    }
    fn push_link(
        &mut self,
        doc: &'a Document,
        node: NodeId,
        href: &'a str,
        include_text: bool,
        normalize: bool,
    ) {
        let resolved = doc.resolve_url_cow(href);
        let text = if include_text {
            doc.collect_link_text_cow(node, normalize, &mut self.link_scratch)
        } else {
            Cow::Borrowed("")
        };
        self.links.push(ExtractedLinkRef {
            node,
            href,
            resolved,
            text,
        });
    }
    fn push_node(&mut self, node: NodeId, tag: &'a str, depth: u16) {
        self.nodes.push(ExtractedNodeRef { node, tag, depth });
    }
}

struct CompactSink {
    strings: String,
    attrs: Vec<CompactAttr>,
    links: Vec<CompactLink>,
    nodes: Vec<CompactNode>,
    resolved_scratch: String,
    text_scratch: String,
}

impl CompactSink {
    #[inline]
    fn intern(&mut self, s: &str) -> StrSpan {
        let off = self.strings.len();
        self.strings.push_str(s);
        debug_assert!(off <= u32::MAX as usize && s.len() <= u32::MAX as usize);
        StrSpan {
            off: off as u32,
            len: s.len() as u32,
        }
    }
}

impl<'a> ExtractSink<'a> for CompactSink {
    fn push_attr(&mut self, node: NodeId, tag: &'a str, name: &'a str, value: &'a str) {
        let tag = self.intern(tag);
        let name = self.intern(name);
        let value = self.intern(value);
        self.attrs.push(CompactAttr {
            node,
            tag,
            name,
            value,
        });
    }
    fn push_link(
        &mut self,
        doc: &'a Document,
        node: NodeId,
        href: &'a str,
        include_text: bool,
        normalize: bool,
    ) {
        let resolved = if doc.resolve_url_into(href, &mut self.resolved_scratch) {
            let off = self.strings.len();
            self.strings.push_str(&self.resolved_scratch);
            Some(StrSpan {
                off: off as u32,
                len: self.resolved_scratch.len() as u32,
            })
        } else {
            None
        };
        if include_text {
            doc.collect_link_text_into(node, normalize, &mut self.text_scratch);
        } else {
            self.text_scratch.clear();
        }
        let text = {
            let off = self.strings.len();
            self.strings.push_str(&self.text_scratch);
            StrSpan {
                off: off as u32,
                len: self.text_scratch.len() as u32,
            }
        };
        let href = self.intern(href);
        self.links.push(CompactLink {
            node,
            href,
            resolved,
            text,
        });
    }
    fn push_node(&mut self, node: NodeId, tag: &'a str, depth: u16) {
        let tag = self.intern(tag);
        self.nodes.push(CompactNode { node, tag, depth });
    }
}

struct BuffersSink<'b> {
    buf: &'b mut NativeExtractionBuffers,
    attr_len: usize,
    link_len: usize,
    node_len: usize,
}

impl<'b> BuffersSink<'b> {
    fn finish(self) {
        self.buf.attrs.truncate(self.attr_len);
        self.buf.links.truncate(self.link_len);
        self.buf.nodes.truncate(self.node_len);
    }
}

impl<'a, 'b> ExtractSink<'a> for BuffersSink<'b> {
    fn push_attr(&mut self, node: NodeId, tag: &'a str, name: &'a str, value: &'a str) {
        let idx = self.attr_len;
        if idx < self.buf.attrs.len() {
            let a = &mut self.buf.attrs[idx];
            a.node = node;
            a.tag.clear();
            a.tag.push_str(tag);
            a.name.clear();
            a.name.push_str(name);
            a.value.clear();
            a.value.push_str(value);
        } else {
            self.buf.attrs.push(ExtractedAttr {
                node,
                tag: tag.to_string(),
                name: name.to_string(),
                value: value.to_string(),
            });
        }
        self.attr_len += 1;
    }
    fn push_link(
        &mut self,
        doc: &'a Document,
        node: NodeId,
        href: &'a str,
        include_text: bool,
        normalize: bool,
    ) {
        let idx = self.link_len;
        if idx < self.buf.links.len() {
            let l = &mut self.buf.links[idx];
            l.node = node;
            l.href.clear();
            l.href.push_str(href);
            let has_resolved = match &mut l.resolved {
                Some(s) => doc.resolve_url_into(href, s),
                None => {
                    let mut s = String::new();
                    if doc.resolve_url_into(href, &mut s) {
                        l.resolved = Some(s);
                        true
                    } else {
                        false
                    }
                }
            };
            if !has_resolved {
                l.resolved = None;
            }
            if include_text {
                doc.collect_link_text_into(node, normalize, &mut l.text);
            } else {
                l.text.clear();
            }
        } else {
            let resolved = doc.resolve_url(href);
            let mut text = String::new();
            if include_text {
                doc.collect_link_text_into(node, normalize, &mut text);
            }
            self.buf.links.push(ExtractedLink {
                node,
                href: href.to_string(),
                resolved,
                text,
            });
        }
        self.link_len += 1;
    }
    fn push_node(&mut self, node: NodeId, tag: &'a str, depth: u16) {
        let idx = self.node_len;
        if idx < self.buf.nodes.len() {
            let n = &mut self.buf.nodes[idx];
            n.node = node;
            n.tag.clear();
            n.tag.push_str(tag);
            n.depth = depth;
        } else {
            self.buf.nodes.push(ExtractedNode {
                node,
                tag: tag.to_string(),
                depth,
            });
        }
        self.node_len += 1;
    }
}

// ---------------------------------------------------------------------------
// Selector masks + extraction entry points
// ---------------------------------------------------------------------------

fn fill_selector_mask(
    doc: &Document,
    selectors: &[String],
    mask: &mut Vec<bool>,
) -> Result<(), NativeExtractError> {
    mask.clear();
    mask.resize(doc.arena.len(), false);
    for sel in selectors {
        doc.select_all_with(sel, |id| {
            if let Some(slot) = mask.get_mut(id.0 as usize) {
                *slot = true;
            }
        })
        .map_err(|e| NativeExtractError::Selector(e.to_string()))?;
    }
    Ok(())
}

/// Build the selector include/exclude masks (one `Vec<bool>` over arena
/// slots) using the existing allocation-free selector visitor.
fn selector_mask(
    doc: &Document,
    selectors: &[String],
) -> Result<Option<Vec<bool>>, NativeExtractError> {
    if selectors.is_empty() {
        return Ok(None);
    }
    let mut mask = Vec::new();
    fill_selector_mask(doc, selectors, &mut mask)?;
    Ok(Some(mask))
}

fn ancestor_mask_state(doc: &Document, root: NodeId, mask: Option<&[bool]>) -> bool {
    let Some(mask) = mask else { return false };
    let mut cur = root;
    while let Some(parent) = doc.parent(cur) {
        if mask.get(parent.0 as usize).copied().unwrap_or(false) {
            return true;
        }
        cur = parent;
    }
    false
}

fn extraction_root(doc: &Document) -> NodeId {
    doc.body()
        .or_else(|| doc.document_element())
        .unwrap_or(NodeId(0))
}

/// Extract from an already-parsed document (one-call fast path core).
pub fn extract_document(
    doc: &Document,
    opts: &NativeExtractOptions,
) -> Result<NativeExtraction, NativeExtractError> {
    let include = selector_mask(doc, &opts.include_selectors)?;
    let exclude = selector_mask(doc, &opts.exclude_selectors)?;
    let root = extraction_root(doc);
    let inside0 = ancestor_mask_state(doc, root, include.as_deref());
    let excluded0 = ancestor_mask_state(doc, root, exclude.as_deref());
    let (attrs_est, links_est, nodes_est, text_est, _) = estimate_counts(doc);
    let plan = ExtractPlan {
        opts: ExtractionOptions {
            include_text: opts.include_text,
            include_attrs: opts.include_attrs,
            include_links: opts.include_links,
            only_visible: opts.only_visible,
        },
        include: include.as_deref(),
        exclude: exclude.as_deref(),
        max_text_len: opts.max_text_len,
        collect_nodes: opts.collect_nodes,
        normalize_whitespace: opts.normalize_whitespace,
    };
    let mut sink = OwnedSink {
        attrs: Vec::with_capacity(if opts.include_attrs { attrs_est } else { 0 }),
        links: Vec::with_capacity(if opts.include_links { links_est } else { 0 }),
        nodes: Vec::with_capacity(if opts.collect_nodes { nodes_est } else { 0 }),
        link_scratch: String::new(),
    };
    let wr = if excluded0 {
        WalkResult::excluded_root(String::new())
    } else {
        let text_buf = if opts.include_text {
            String::with_capacity(text_est)
        } else {
            String::new()
        };
        doc.walk_extract(root, inside0, &plan, &mut sink, text_buf)
    };
    let mut title = String::new();
    let (_, has_scripts, has_stylesheets) = doc.scan_title_and_hazards(true, &mut title);
    let mut metadata = doc.metadata();
    metadata.title.clear();
    metadata.title.push_str(&title);
    Ok(NativeExtraction {
        root,
        title,
        text: wr.text,
        attrs: sink.attrs,
        links: sink.links,
        nodes: sink.nodes,
        elements_visited: wr.elements_visited,
        text_nodes: wr.text_nodes,
        hidden_nodes_skipped: wr.hidden_nodes_skipped,
        excluded_nodes_skipped: wr.excluded_nodes_skipped,
        truncated: wr.truncated,
        has_scripts,
        has_stylesheets,
        css_visibility_unresolved: opts.only_visible && has_stylesheets,
        metadata,
    })
}

/// KYVELIX-W428A: borrowed extraction from an already-parsed document.
/// Attributes, hrefs and tags are `&'a str` slices into `doc`; link text
/// borrows a single text child when possible. Output is identical to
/// [`extract_document`].
pub fn extract_document_ref<'a>(
    doc: &'a Document,
    opts: &NativeExtractOptions,
) -> Result<NativeExtractionRef<'a>, NativeExtractError> {
    let include = selector_mask(doc, &opts.include_selectors)?;
    let exclude = selector_mask(doc, &opts.exclude_selectors)?;
    let root = extraction_root(doc);
    let inside0 = ancestor_mask_state(doc, root, include.as_deref());
    let excluded0 = ancestor_mask_state(doc, root, exclude.as_deref());
    let (attrs_est, links_est, nodes_est, text_est, _) = estimate_counts(doc);
    let plan = ExtractPlan {
        opts: ExtractionOptions {
            include_text: opts.include_text,
            include_attrs: opts.include_attrs,
            include_links: opts.include_links,
            only_visible: opts.only_visible,
        },
        include: include.as_deref(),
        exclude: exclude.as_deref(),
        max_text_len: opts.max_text_len,
        collect_nodes: opts.collect_nodes,
        normalize_whitespace: opts.normalize_whitespace,
    };
    let mut sink = RefSink {
        attrs: Vec::with_capacity(if opts.include_attrs { attrs_est } else { 0 }),
        links: Vec::with_capacity(if opts.include_links { links_est } else { 0 }),
        nodes: Vec::with_capacity(if opts.collect_nodes { nodes_est } else { 0 }),
        link_scratch: String::new(),
    };
    let wr = if excluded0 {
        WalkResult::excluded_root(String::new())
    } else {
        let text_buf = if opts.include_text {
            String::with_capacity(text_est)
        } else {
            String::new()
        };
        doc.walk_extract(root, inside0, &plan, &mut sink, text_buf)
    };
    let (title, has_scripts, has_stylesheets) = doc.extraction_title_and_hazards_cow();
    let mut metadata = doc.metadata();
    metadata.title.clear();
    metadata.title.push_str(&title);
    Ok(NativeExtractionRef {
        root,
        title,
        text: wr.text,
        attrs: sink.attrs,
        links: sink.links,
        nodes: sink.nodes,
        elements_visited: wr.elements_visited,
        text_nodes: wr.text_nodes,
        hidden_nodes_skipped: wr.hidden_nodes_skipped,
        excluded_nodes_skipped: wr.excluded_nodes_skipped,
        truncated: wr.truncated,
        has_scripts,
        has_stylesheets,
        css_visibility_unresolved: opts.only_visible && has_stylesheets,
        metadata,
    })
}

/// KYVELIX-W428A: compact owned extraction — all tag/name/value/href/link
/// text/title strings live in one shared `strings` arena with [`StrSpan`]
/// offsets (one arena allocation instead of 3 per attribute). Output is
/// identical to [`extract_document`].
pub fn extract_document_compact(
    doc: &Document,
    opts: &NativeExtractOptions,
) -> Result<NativeExtractionCompact, NativeExtractError> {
    let include = selector_mask(doc, &opts.include_selectors)?;
    let exclude = selector_mask(doc, &opts.exclude_selectors)?;
    let root = extraction_root(doc);
    let inside0 = ancestor_mask_state(doc, root, include.as_deref());
    let excluded0 = ancestor_mask_state(doc, root, exclude.as_deref());
    let (attrs_est, links_est, nodes_est, text_est, string_bytes) = estimate_counts(doc);
    let strings_est = string_bytes + text_est;
    let plan = ExtractPlan {
        opts: ExtractionOptions {
            include_text: opts.include_text,
            include_attrs: opts.include_attrs,
            include_links: opts.include_links,
            only_visible: opts.only_visible,
        },
        include: include.as_deref(),
        exclude: exclude.as_deref(),
        max_text_len: opts.max_text_len,
        collect_nodes: opts.collect_nodes,
        normalize_whitespace: opts.normalize_whitespace,
    };
    let mut sink = CompactSink {
        strings: String::with_capacity(strings_est),
        attrs: Vec::with_capacity(if opts.include_attrs { attrs_est } else { 0 }),
        links: Vec::with_capacity(if opts.include_links { links_est } else { 0 }),
        nodes: Vec::with_capacity(if opts.collect_nodes { nodes_est } else { 0 }),
        resolved_scratch: String::new(),
        text_scratch: String::new(),
    };
    let wr = if excluded0 {
        WalkResult::excluded_root(String::new())
    } else {
        let text_buf = if opts.include_text {
            String::with_capacity(text_est)
        } else {
            String::new()
        };
        doc.walk_extract(root, inside0, &plan, &mut sink, text_buf)
    };
    let mut title = String::new();
    let (_, has_scripts, has_stylesheets) = doc.scan_title_and_hazards(true, &mut title);
    let title_span = sink.intern(&title);
    let mut metadata = doc.metadata();
    metadata.title.clear();
    metadata.title.push_str(&title);
    Ok(NativeExtractionCompact {
        root,
        title: title_span,
        strings: sink.strings,
        text: wr.text,
        attrs: sink.attrs,
        links: sink.links,
        nodes: sink.nodes,
        elements_visited: wr.elements_visited,
        text_nodes: wr.text_nodes,
        hidden_nodes_skipped: wr.hidden_nodes_skipped,
        excluded_nodes_skipped: wr.excluded_nodes_skipped,
        truncated: wr.truncated,
        has_scripts,
        has_stylesheets,
        css_visibility_unresolved: opts.only_visible && has_stylesheets,
        metadata,
    })
}

/// KYVELIX-W428A: extract into caller-owned reusable buffers. After warmup
/// every Vec/String capacity (including per-attribute Strings) is reused.
pub fn extract_document_into(
    doc: &Document,
    opts: &NativeExtractOptions,
    buf: &mut NativeExtractionBuffers,
) -> Result<(), NativeExtractError> {
    let mut include_mask = std::mem::take(&mut buf.include_mask);
    let mut exclude_mask = std::mem::take(&mut buf.exclude_mask);
    let include_active = !opts.include_selectors.is_empty();
    let exclude_active = !opts.exclude_selectors.is_empty();
    let result = (|| -> Result<(), NativeExtractError> {
        if include_active {
            fill_selector_mask(doc, &opts.include_selectors, &mut include_mask)?;
        }
        if exclude_active {
            fill_selector_mask(doc, &opts.exclude_selectors, &mut exclude_mask)?;
        }
        let root = extraction_root(doc);
        let inside0 = if include_active {
            ancestor_mask_state(doc, root, Some(&include_mask))
        } else {
            false
        };
        let excluded0 = if exclude_active {
            ancestor_mask_state(doc, root, Some(&exclude_mask))
        } else {
            false
        };
        let (attrs_est, links_est, nodes_est, text_est, _) = estimate_counts(doc);
        if opts.include_attrs {
            buf.attrs
                .reserve(attrs_est.saturating_sub(buf.attrs.len()));
        }
        if opts.include_links {
            buf.links
                .reserve(links_est.saturating_sub(buf.links.len()));
        }
        if opts.collect_nodes {
            buf.nodes
                .reserve(nodes_est.saturating_sub(buf.nodes.len()));
        }
        let plan = ExtractPlan {
            opts: ExtractionOptions {
                include_text: opts.include_text,
                include_attrs: opts.include_attrs,
                include_links: opts.include_links,
                only_visible: opts.only_visible,
            },
            include: if include_active {
                Some(include_mask.as_slice())
            } else {
                None
            },
            exclude: if exclude_active {
                Some(exclude_mask.as_slice())
            } else {
                None
            },
            max_text_len: opts.max_text_len,
            collect_nodes: opts.collect_nodes,
            normalize_whitespace: opts.normalize_whitespace,
        };
        let mut text_buf = std::mem::take(&mut buf.text);
        text_buf.clear();
        if opts.include_text && text_buf.capacity() < text_est {
            text_buf.reserve(text_est - text_buf.capacity());
        }
        let wr = if excluded0 {
            buf.attrs.truncate(0);
            buf.links.truncate(0);
            buf.nodes.truncate(0);
            WalkResult::excluded_root(text_buf)
        } else {
            let mut sink = BuffersSink {
                buf,
                attr_len: 0,
                link_len: 0,
                node_len: 0,
            };
            let wr = doc.walk_extract(root, inside0, &plan, &mut sink, text_buf);
            sink.finish();
            wr
        };
        buf.root = root;
        buf.text = wr.text;
        buf.elements_visited = wr.elements_visited;
        buf.text_nodes = wr.text_nodes;
        buf.hidden_nodes_skipped = wr.hidden_nodes_skipped;
        buf.excluded_nodes_skipped = wr.excluded_nodes_skipped;
        buf.truncated = wr.truncated;
        let (_, has_scripts, has_stylesheets) =
            doc.scan_title_and_hazards(true, &mut buf.title);
        buf.has_scripts = has_scripts;
        buf.has_stylesheets = has_stylesheets;
        buf.css_visibility_unresolved = opts.only_visible && has_stylesheets;
        doc.metadata_into(&mut buf.metadata);
        buf.metadata.title.clear();
        buf.metadata.title.push_str(&buf.title);
        Ok(())
    })();
    buf.include_mask = include_mask;
    buf.exclude_mask = exclude_mask;
    result
}

/// KYVELIX-W422A: one-call native fast path — parse `html` and extract
/// title/visible text/links/attrs/optional node list without the JS DOM shim.
///
/// The returned [`NativeExtractionResult`] owns the parsed [`Document`], so
/// callers can also use `select_all_with` / wrapper handles on the same tree.
pub fn parse_and_extract(
    html: &str,
    opts: &NativeExtractOptions,
) -> Result<NativeExtractionResult, NativeExtractError> {
    let mut document = crate::html::parse_html(html);
    if let Some(base) = opts.base_url.as_deref() {
        document.set_base_url_str(base);
    }
    let extraction = extract_document(&document, opts)?;
    if document.title.is_empty() && !extraction.title.is_empty() {
        document.set_title(&extraction.title);
    }
    Ok(NativeExtractionResult {
        document,
        extraction,
    })
}

/// KYVELIX-W428A: one-call compact fast path (shared string arena).
pub fn parse_and_extract_compact(
    html: &str,
    opts: &NativeExtractOptions,
) -> Result<NativeExtractionCompactResult, NativeExtractError> {
    let mut document = crate::html::parse_html(html);
    if let Some(base) = opts.base_url.as_deref() {
        document.set_base_url_str(base);
    }
    let extraction = extract_document_compact(&document, opts)?;
    if document.title.is_empty() && !extraction.title().is_empty() {
        document.set_title(extraction.title());
    }
    Ok(NativeExtractionCompactResult {
        document,
        extraction,
    })
}

/// KYVELIX-W428A: one-call fast path into caller-owned reusable buffers.
/// Returns the parsed document; extraction fields live in `buf`.
pub fn parse_and_extract_buffered(
    html: &str,
    opts: &NativeExtractOptions,
    buf: &mut NativeExtractionBuffers,
) -> Result<Document, NativeExtractError> {
    let mut document = crate::html::parse_html(html);
    if let Some(base) = opts.base_url.as_deref() {
        document.set_base_url_str(base);
    }
    extract_document_into(&document, opts, buf)?;
    if document.title.is_empty() && !buf.title.is_empty() {
        document.set_title(&buf.title);
    }
    Ok(document)
}

/// KYVELIX-W422A: byte-input fast path. Valid UTF-8 only (invalid bytes are
/// reported as [`NativeExtractError::InvalidUtf8`] so the caller can fall
/// back to the encoding-sniffing JS path); a UTF-8 BOM is stripped.
pub fn parse_and_extract_bytes(
    bytes: &[u8],
    opts: &NativeExtractOptions,
) -> Result<NativeExtractionResult, NativeExtractError> {
    let bytes = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes);
    let html = std::str::from_utf8(bytes)
        .map_err(|e| NativeExtractError::InvalidUtf8(e.to_string()))?;
    parse_and_extract(html, opts)
}

/// Decode a possibly-incomplete UTF-8 prefix (ignores a trailing partial
/// sequence; rejects invalid bytes) and strip a UTF-8 BOM.
fn decode_prefix(bytes: &[u8]) -> Result<&str, NativeExtractError> {
    let valid_end = match std::str::from_utf8(bytes) {
        Ok(_) => bytes.len(),
        Err(e) => {
            if e.error_len().is_some() {
                return Err(NativeExtractError::InvalidUtf8(e.to_string()));
            }
            e.valid_up_to()
        }
    };
    let mut b = &bytes[..valid_end];
    b = b.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(b);
    std::str::from_utf8(b).map_err(|e| NativeExtractError::InvalidUtf8(e.to_string()))
}

/// KYVELIX-W422A/W428A: chunked/streaming input for the fast path.
///
/// `feed` appends bytes cheaply (O(chunk), no parsing); `finish` parses the
/// complete body once and reuses the arena capacity from any prior partial
/// parse. `partial` reparses the buffered prefix on demand (documented, not
/// an incremental tokenizer); `partial_extraction` does the same but reuses
/// the internal document capacity and returns only the extraction;
/// `partial_if_ready(min_new_bytes)` throttles reparses and returns the
/// cached partial result when not enough new bytes arrived. `finish` output
/// is identical to [`parse_and_extract`].
#[derive(Debug)]
pub struct NativeExtractionStream {
    buffer: Vec<u8>,
    opts: NativeExtractOptions,
    finished: bool,
    reuse_doc: Document,
    cached_partial: Option<Result<NativeExtraction, NativeExtractError>>,
    last_partial_len: usize,
    partial_parses: std::cell::Cell<usize>,
}

impl NativeExtractionStream {
    pub fn new(opts: NativeExtractOptions) -> Self {
        Self::with_capacity(opts, 0)
    }

    /// KYVELIX-W428A: pre-size the input buffer (e.g. from Content-Length).
    pub fn with_capacity(opts: NativeExtractOptions, capacity: usize) -> Self {
        Self {
            buffer: Vec::with_capacity(capacity),
            opts,
            finished: false,
            reuse_doc: Document::new(),
            cached_partial: None,
            last_partial_len: 0,
            partial_parses: std::cell::Cell::new(0),
        }
    }

    /// Reserve additional input-buffer capacity.
    pub fn reserve(&mut self, additional: usize) {
        if !self.finished {
            self.buffer.reserve(additional);
        }
    }

    /// Append a network chunk (no parsing, no UTF-8 validation; O(chunk)).
    pub fn feed(&mut self, chunk: &[u8]) {
        if !self.finished {
            self.buffer.extend_from_slice(chunk);
        }
    }

    pub fn bytes_fed(&self) -> usize {
        self.buffer.len()
    }

    /// Number of partial parses performed so far (throttle diagnostics).
    pub fn partial_parses(&self) -> usize {
        self.partial_parses.get()
    }

    /// Best-effort extraction over the currently buffered bytes. A trailing
    /// incomplete UTF-8 sequence is ignored; incomplete markup is parsed as
    /// the HTML EOF rules dictate. Reparses from the start (documented, not
    /// an incremental tokenizer), but lets a caller start before the full
    /// body arrives.
    pub fn partial(&self) -> Result<NativeExtractionResult, NativeExtractError> {
        let html = decode_prefix(&self.buffer)?;
        parse_and_extract(html, &self.opts)
    }

    fn compute_partial_extraction(&mut self) -> Result<NativeExtraction, NativeExtractError> {
        self.partial_parses.set(self.partial_parses.get() + 1);
        let html = decode_prefix(&self.buffer)?;
        crate::html::parse_html_into(html, &mut self.reuse_doc);
        if let Some(base) = self.opts.base_url.as_deref() {
            self.reuse_doc.set_base_url_str(base);
        }
        let extraction = extract_document(&self.reuse_doc, &self.opts)?;
        if self.reuse_doc.title.is_empty() && !extraction.title.is_empty() {
            self.reuse_doc.set_title(&extraction.title);
        }
        Ok(extraction)
    }

    /// KYVELIX-W428A: partial extraction reusing the internal document
    /// capacity (no Document returned; returns only the extraction).
    pub fn partial_extraction(&mut self) -> Result<NativeExtraction, NativeExtractError> {
        let r = self.compute_partial_extraction();
        self.last_partial_len = self.buffer.len();
        r
    }

    /// KYVELIX-W428A: throttled partial extraction. Reparses only when at
    /// least `min_new_bytes` arrived since the last partial parse (or on the
    /// first call once that much data is buffered); otherwise returns the
    /// cached partial result (or `None` before the first parse).
    pub fn partial_if_ready(
        &mut self,
        min_new_bytes: usize,
    ) -> Option<&Result<NativeExtraction, NativeExtractError>> {
        let delta = self.buffer.len().saturating_sub(self.last_partial_len);
        if self.cached_partial.is_some() && (delta == 0 || delta < min_new_bytes) {
            return self.cached_partial.as_ref();
        }
        if self.cached_partial.is_none() && delta < min_new_bytes {
            return None;
        }
        let r = self.compute_partial_extraction();
        self.last_partial_len = self.buffer.len();
        self.cached_partial = Some(r);
        self.cached_partial.as_ref()
    }

    /// Finish the stream and run the fast path once over the full body.
    /// Reuses the internal document capacity from any partial parse and
    /// drops the input buffer before extraction to lower peak memory.
    pub fn finish(mut self) -> Result<NativeExtractionResult, NativeExtractError> {
        self.finished = true;
        self.cached_partial = None;
        let buffer = std::mem::take(&mut self.buffer);
        let mut document = std::mem::take(&mut self.reuse_doc);
        {
            let b = buffer.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&buffer);
            let html = std::str::from_utf8(b)
                .map_err(|e| NativeExtractError::InvalidUtf8(e.to_string()))?;
            crate::html::parse_html_into(html, &mut document);
        }
        drop(buffer);
        if let Some(base) = self.opts.base_url.as_deref() {
            document.set_base_url_str(base);
        }
        let extraction = extract_document(&document, &self.opts)?;
        if document.title.is_empty() && !extraction.title.is_empty() {
            document.set_title(&extraction.title);
        }
        Ok(NativeExtractionResult {
            document,
            extraction,
        })
    }
}

#[cfg(test)]
mod w422a_unit {
    use super::*;

    #[test]
    fn normalize_whitespace_matches_js_norm_shape() {
        assert_eq!(normalize_ws("  a\n\t b\u{00A0}c \u{FEFF} "), "a b c");
        assert_eq!(normalize_ws(""), "");
        assert_eq!(normalize_ws("x"), "x");
    }

    #[test]
    fn text_limit_is_char_boundary_safe() {
        let mut acc = TextAccum::new(String::new(), false, Some(3));
        acc.push("aé日");
        assert_eq!(acc.out, "aé");
        assert!(acc.truncated);
        let mut acc2 = TextAccum::new(String::new(), false, Some(3));
        acc2.push("abc");
        assert_eq!(acc2.out, "abc");
        assert!(!acc2.truncated);
    }

    #[test]
    fn streaming_normalize_matches_batch_normalize() {
        let chunks = ["  a\n\t", " b\u{00A0}c ", "\u{FEFF} d  "];
        let mut acc = TextAccum::new(String::new(), true, None);
        for c in chunks {
            acc.push(c);
        }
        assert_eq!(acc.out, normalize_ws(&chunks.concat()));
        // normalize + limit parity with normalize-then-truncate
        for limit in 0..8 {
            let mut a = TextAccum::new(String::new(), true, Some(limit));
            for c in chunks {
                a.push(c);
            }
            let full = normalize_ws(&chunks.concat());
            let mut end = limit.min(full.len());
            while end > 0 && !full.is_char_boundary(end) {
                end -= 1;
            }
            assert_eq!(a.out, &full[..end], "limit {limit}");
            assert_eq!(a.truncated, full.len() > limit, "truncated {limit}");
        }
    }

    #[test]
    fn wka47_collapsed_menu_pruned_from_rendered_extraction_only() {
        // KYVELIX-WKA47 end-to-end: the rendered (`only_visible`) extraction
        // text drops a stylesheet-collapsed menu pane; the raw text contract,
        // pages without a stylesheet, and `innerText` keep it.
        let with_css = "<html><head><style>.dropdown-content{display:none}</style></head><body>\
             <p>Visible prose.</p>\
             <div class=\"dropdown-content\"><ul>\
               <li><a href=/a>Alpha</a></li><li><a href=/b>Beta</a></li>\
             </ul></div>\
             <p>Tail prose.</p></body></html>";
        let res = parse_and_extract_compact(with_css, &NativeExtractOptions::default()).unwrap();
        let text = &res.extraction.text;
        assert!(text.contains("Visible prose."), "{text}");
        assert!(text.contains("Tail prose."), "{text}");
        assert!(!text.contains("Alpha"), "collapsed pane must be pruned: {text}");
        assert!(!text.contains("Beta"), "{text}");
        // links of a pruned pane are not emitted either
        assert!(
            res.extraction.links.iter().all(|l| !l.href.get(&res.extraction.strings).contains("/a")),
            "pruned pane links must not be emitted"
        );
        // innerText (DOM semantics) is untouched
        let doc = crate::parse_html(with_css);
        let body = doc.body().unwrap();
        assert!(doc.inner_text(body).contains("Alpha"));

        // `only_visible: false` keeps the raw textContent-parity contract
        let raw_opts = NativeExtractOptions {
            only_visible: false,
            ..NativeExtractOptions::default()
        };
        let raw = parse_and_extract_compact(with_css, &raw_opts).unwrap();
        assert!(raw.extraction.text.contains("Alpha"), "raw text contract unchanged");

        // No stylesheet ⇒ class hiding is impossible ⇒ heuristic stands down.
        let no_css = "<html><body><p>Visible prose.</p>\
             <div class=\"dropdown-content\"><ul>\
               <li><a href=/a>Alpha</a></li><li><a href=/b>Beta</a></li>\
             </ul></div><p>Tail prose.</p></body></html>";
        let plain = parse_and_extract_compact(no_css, &NativeExtractOptions::default()).unwrap();
        assert!(plain.extraction.text.contains("Alpha"), "no-stylesheet page unchanged");
    }

    #[test]
    fn wka47_link_list_without_hidden_token_is_kept() {
        // The heuristic needs BOTH halves: a plain visible link list (HN-style)
        // and a pane whose text dominates outside links are kept verbatim.
        let html = "<html><head><style>a{color:blue}</style></head><body>\
             <div class=\"story-list\"><ul>\
               <li><a href=/1>First story</a></li><li><a href=/2>Second story</a></li>\
             </ul></div>\
             <div class=\"dropdown-content\"><ul>\
               <li><a href=/3>Item</a></li><li><a href=/4>Item2</a></li></ul>\
               <p>A long paragraph of pane prose that Chrome actually shows when the menu is open.</p>\
             </div></body></html>";
        let res = parse_and_extract_compact(html, &NativeExtractOptions::default()).unwrap();
        let text = &res.extraction.text;
        assert!(text.contains("First story") && text.contains("Second story"), "{text}");
        assert!(text.contains("long paragraph of pane prose"), "{text}");
    }

    #[test]
    fn str_span_and_collapse_ascii_whitespace_in_place() {
        let arena = "hello world";
        let sp = StrSpan { off: 6, len: 5 };
        assert_eq!(sp.get(arena), "world");
        assert_eq!(StrSpan { off: 99, len: 2 }.get(arena), "");
        let mut s = String::from("  hi there \n");
        collapse_ascii_whitespace_in_place(&mut s);
        assert_eq!(s, "hi there");
        // KYVELIX-W781A: internal runs (incl. the tabs/newlines of a multi-line
        // `<head>`) collapse to one space, and a single-space title is untouched.
        let mut s = String::from("\n  Foo\t\tBar \r\n baz\u{0C}qux  ");
        collapse_ascii_whitespace_in_place(&mut s);
        assert_eq!(s, "Foo Bar baz qux");
        let mut s = String::from("Plain Title");
        collapse_ascii_whitespace_in_place(&mut s);
        assert_eq!(s, "Plain Title");
        // Non-ASCII whitespace is not ASCII whitespace: it is preserved.
        let mut s = String::from("a\u{00A0}\u{00A0}b");
        collapse_ascii_whitespace_in_place(&mut s);
        assert_eq!(s, "a\u{00A0}\u{00A0}b");
        let mut s = String::from("   ");
        collapse_ascii_whitespace_in_place(&mut s);
        assert_eq!(s, "");
    }
}
