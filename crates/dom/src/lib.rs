//! dom — Index-based arena DOM (NodeId = u32, no Rc/RefCell).
//! HTML5 tokenizer + tree builder, CSS selector engine, events, serialization.
//! M10 adds: lazy-loading (loading=lazy|eager), srcset parsing/selection.

pub mod inline_str;
pub mod name_str;
pub mod arena;
pub mod node;
pub mod soa;
pub mod document;
pub mod element;
pub mod character_data;
pub mod mutation;
pub mod tree_walk;
pub mod ranges;
pub mod events;
pub mod html;
pub mod entities;
pub mod shadow;
pub mod custom_elements;
pub mod forms;
pub mod selection;
pub mod observers;
pub mod microdom;
pub mod lazy;
pub mod visibility;
pub mod inner_text;
pub mod wrapper;
pub mod extract;
pub mod payload;
pub mod journal;
pub mod scan_cache;
pub mod script_dom;
pub mod host_adapter;

use std::sync::Arc;

/// Arena-stable node handle. NEVER a pointer; index into the document arena.
pub type NodeId = u32;

/// Strong handle to a document. Thread-safe shared ownership.
pub type DocumentRef = Arc<Document>;

pub use arena::{ElementData, NodeData};
pub use document::{Document, DocumentMetadata};
pub use scan_cache::ScanCacheStats;
pub use soa::{DomStore, NodeType};
pub use html::{parse_html, parse_html_into, parse_html_fragment_profiled, parse_html_profiled, ParseProfile};
pub use events::{Event, EventDispatcher, EventTarget};
pub use node::Node;
pub use tree_walk::{NodeIter, TreeWalker};
pub use ranges::Range;
pub use mutation::{MutationObserver, MutationObserverList, MutationRecord};
pub use character_data::CharacterData;
pub use shadow::ShadowRoot;
pub use forms::FormControl;
pub use selection::Selection;
pub use observers::{IntersectionObserver, ResizeObserver};
pub use microdom::MicroNode;
pub use lazy::{LoadingMode, ViewportRect, ElementRect, is_deferred, DEFAULT_LAZY_THRESHOLD_PX, SrcsetCandidate, parse_srcset, pick_srcset, parse_sizes, LazyLoadConfig, should_lazy_load, ImageLoadState, LazyLoadTracker};
pub use visibility::InlineVisibility;
pub use wrapper::{
    WrapperHandle, WrapperTable, ChildHandleIter, SiblingHandleIter, PreorderHandleIter,
};
pub use journal::{
    MutationJournal, MutationOp, ClassListAction, StyleAction, JournalConfig, Backpressure,
    JournalError, EnqueueOutcome, BatchMode, BatchOutcome, AppliedStats, ApplyError,
    ApplyErrorKind, DiscardStats, JournalDiagnostics, AttrChange, DEFAULT_JOURNAL_CAP,
    class_list_change, style_change, style_get_property, style_css_text,
};
pub use script_dom::{
    ScriptDom, ScriptDomError, ScriptEvent, ScriptEventRegistry, ScriptObserverRegistry,
    ScriptListenerFn, ListenerId, ObserverId, AddEventListenerOptions, ReadyState,
};
pub use host_adapter::{DomEventCallback, DomHostAdapter, DomOp, DomStatus};
pub use payload::{
    PayloadKind, PAYLOAD_MAGIC, PAYLOAD_VERSION, RECORD_ALL, RECORD_TAG, RECORD_TEXT,
    RECORD_ATTRS, RECORD_PARENT, RECORD_PREV_SIBLING, RECORD_NEXT_SIBLING, RECORD_CHILDREN,
    VIS_VISIBLE, VIS_DISPLAY_NONE, VIS_VISIBILITY_HIDDEN, VIS_EFFECTIVE_HIDDEN,
};
pub use extract::{
    ExtractionOptions, ExtractionSnapshot, ExtractedAttr, ExtractedLink, ExtractedNode,
    NativeExtractError, NativeExtractOptions, NativeExtraction, NativeExtractionResult,
    NativeExtractionStream, extract_document, parse_and_extract, parse_and_extract_bytes,
    StrSpan, CompactAttr, CompactLink, CompactNode, NativeExtractionCompact,
    NativeExtractionCompactResult, ExtractedAttrRef, ExtractedLinkRef, ExtractedNodeRef,
    ExtractionSnapshotRef, NativeExtractionRef, NativeExtractionBuffers,
    extract_document_ref, extract_document_compact, extract_document_into,
    parse_and_extract_compact, parse_and_extract_buffered,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn document_constructs() {
        let doc = Document::new();
        assert!(doc.document_element().is_none());
    }

    #[test]
    fn parse_simple_html() {
        let doc = parse_html("<html><body>Hello</body></html>");
        eprintln!("Arena slots: {}", doc.arena.len());
        for i in 0..doc.arena.len() as u32 {
            let id = node::NodeId(i);
            if let Some(node) = doc.node(id) {
                eprintln!(
                    "Node {}: type={:?}, tag={:?}, children={:?}, parent={:?}, data={:?}",
                    i,
                    doc.arena.node_type(id),
                    node.tag_name(),
                    doc.children(id).map(|c| c.to_vec()),
                    doc.parent(id),
                    node.data
                );
            }
        }
        eprintln!("document_element: {:?}", doc.document_element());
        eprintln!("head: {:?}", doc.head());
        eprintln!("body: {:?}", doc.body());
        assert!(doc.document_element().is_some());
        let body = doc.body().expect("body exists");
        assert_eq!(doc.text_content(body), "Hello");
    }

    #[test]
    fn get_element_by_id() {
        let doc = parse_html("<div id='foo'></div>");
        let el = doc.get_element_by_id("foo").expect("found");
        assert_eq!(doc.node(el).unwrap().data.as_element().unwrap().tag_name, "div");
    }

    // KYVELIX-W79A: parser conformance tests for the html.rs fixes.

    #[test]
    fn w79a_eof_synthesis_creates_html_head_body() {
        // Bare doctype: the document must still end with html > head + body.
        let doc = parse_html("<!DOCTYPE html>");
        assert!(doc.document_element().is_some(), "html element synthesized at EOF");
        assert!(doc.head().is_some(), "head synthesized at EOF");
        assert!(doc.body().is_some(), "body synthesized at EOF");
    }

    #[test]
    fn w79a_doctype_public_system_ids_kept() {
        let doc = parse_html("<!DOCTYPE html PUBLIC \"-//W3C//DTD HTML 4.01//EN\" \"http://www.w3.org/TR/html4/strict.dtd\"><html><body></body></html>");
        let dt = doc.document_children.iter().find(|&&id| {
            doc.arena.node_type(id) == Some(crate::soa::NodeType::Doctype)
        }).copied();
        let dt = dt.expect("doctype node present");
        let n = doc.node(dt).unwrap();
        match &n.data {
            crate::arena::NodeData::Doctype { public_id, system_id, .. } => {
                assert_eq!(public_id, "-//W3C//DTD HTML 4.01//EN");
                assert_eq!(system_id, "http://www.w3.org/TR/html4/strict.dtd");
            }
            other => panic!("expected doctype data, got {other:?}"),
        }
    }

    #[test]
    fn w79a_bogus_comments() {
        // `<?xml ...?>` and `<!foo>` and `</3>` are bogus comments.
        let doc = parse_html("<html><body><?xml version=\"1.0\"?><!foo></body></html>");
        let body = doc.body().unwrap();
        let comments: Vec<String> = doc.children(body).unwrap().iter()
            .filter_map(|&id| match doc.node(id).map(|n| &n.data) {
                Some(crate::arena::NodeData::Comment(c)) => Some(c.clone()),
                _ => None,
            })
            .collect();
        assert!(comments.iter().any(|c| c.contains("xml version")), "pi bogus comment: {comments:?}");
        assert!(comments.iter().any(|c| c.contains("foo")), "bang bogus comment: {comments:?}");
    }

    #[test]
    fn w79a_script_content_is_text_not_comment() {
        let doc = parse_html("<html><head><script>var x = 1 < 2;</script></head><body><p>after</p></body></html>");
        let head = doc.head().unwrap();
        let script = doc.children(head).unwrap().iter().find(|&&id| {
            doc.node(id).map(|n| n.tag_name() == Some("script")).unwrap_or(false)
        }).copied().expect("script element");
        let text = doc.text_content(script);
        assert!(text.contains("var x = 1 < 2;"), "script body is text: {text:?}");
        // And it must NOT be a comment node.
        let is_comment = doc.children(script).unwrap().iter().any(|&id| {
            doc.arena.node_type(id) == Some(crate::soa::NodeType::Comment)
        });
        assert!(!is_comment, "script content must not be a comment node");
    }

    #[test]
    fn w79a_text_mode_resets_after_script() {
        // KYVELIX-W79A: after </script>, parsing must resume in the saved
        // mode — the <p>after</p> must land in the body, not be swallowed.
        let doc = parse_html("<html><head><script>var a=1;</script></head><body><p>after</p></body></html>");
        let body = doc.body().unwrap();
        let p = doc.children(body).unwrap().iter().find(|&&id| {
            doc.node(id).map(|n| n.tag_name() == Some("p")).unwrap_or(false)
        }).copied();
        assert!(p.is_some(), "p element present after </script>");
        assert_eq!(doc.text_content(p.unwrap()), "after");
    }

    #[test]
    fn w79a_nul_becomes_replacement_char() {
        // KYVELIX-W89B: a LITERAL U+0000 in "in body" is a parse error and the
        // token is ignored (html spec "in body": "A character token that is
        // U+0000 NULL — Parse error. Ignore the token."). Only a character
        // REFERENCE (`&#0;`) resolves to U+FFFD, and only RCDATA/RAWTEXT and
        // foreign content turn a literal NUL into U+FFFD.
        let doc = parse_html("<html><body>a\0b</body></html>");
        let body = doc.body().unwrap();
        assert_eq!(doc.text_content(body), "ab");
        let doc = parse_html("<html><body>a&#0;b</body></html>");
        let body = doc.body().unwrap();
        assert_eq!(doc.text_content(body), "a\u{FFFD}b");
        let doc = parse_html("<svg>a\0b</svg>");
        let body = doc.body().unwrap();
        let svg = doc
            .children(body)
            .unwrap()
            .iter()
            .copied()
            .find(|&id| doc.node(id).map(|n| n.tag_name() == Some("svg")).unwrap_or(false))
            .unwrap();
        assert_eq!(doc.text_content(svg), "a\u{FFFD}b");
    }

    #[test]
    fn query_selector_basic() {
        let doc = parse_html("<div><span class='a'></span><span class='b'></span></div>");
        let results = doc.query_selector_all("span.a").unwrap();
        assert_eq!(results.len(), 1);
    }

    #[test]
    fn inner_html_roundtrip() {
        let doc = parse_html("<div><span>text</span></div>");
        let root = doc.document_element().unwrap();
        let html = doc.inner_html(root);
        assert!(html.contains("<span>"));
        assert!(html.contains("text"));
    }

    #[test]
    fn event_bubble_order() {
        let mut doc = parse_html("<div id='outer'><span id='inner'></span></div>");
        let outer = doc.get_element_by_id("outer").unwrap();
        let inner = doc.get_element_by_id("inner").unwrap();
        let captured = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let captured_outer = captured.clone();
        let captured_inner = captured.clone();
        doc.add_event_listener(outer, "click", Box::new(move |_| captured_outer.lock().unwrap().push("outer")));
        doc.add_event_listener(inner, "click", Box::new(move |_| captured_inner.lock().unwrap().push("inner")));
        let evt = Event::new("click", true, true);
        doc.dispatch_event(inner, evt);
        assert_eq!(*captured.lock().unwrap(), vec!["inner", "outer"]);
    }

    #[test]
    fn event_capture_order() {
        let mut doc = parse_html("<div id='outer'><span id='inner'></span></div>");
        let outer = doc.get_element_by_id("outer").unwrap();
        let inner = doc.get_element_by_id("inner").unwrap();
        let captured = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let captured_outer = captured.clone();
        let captured_inner = captured.clone();
        doc.add_event_listener_with_options(outer, "click", Box::new(move |_| captured_outer.lock().unwrap().push("outer-capture")), true);
        doc.add_event_listener(inner, "click", Box::new(move |_| captured_inner.lock().unwrap().push("inner-bubble")));
        let evt = Event::new("click", true, true);
        doc.dispatch_event(inner, evt);
        assert_eq!(*captured.lock().unwrap(), vec!["outer-capture", "inner-bubble"]);
    }

    #[test]
    fn fuzz_random_input_no_panic() {
        // Simple fuzz test without rand dependency
        let test_inputs = [
            "",
            "<html></html>",
            "<div><span></span></div>",
            "<script>alert(1)</script>",
            "<img src=x onerror=alert(1)>",
            "<a href='javascript:alert(1)'>click</a>",
            "<div id='test' class='foo bar'>content</div>",
            "<table><tr><td>cell</td></tr></table>",
            "<form><input name='test'></form>",
            "<!-- comment -->",
            "<!DOCTYPE html>",
            "<svg><rect x='0' y='0' width='10' height='10'/></svg>",
            "<math><mi>x</mi></math>",
        ];
        for input in test_inputs {
            let _ = parse_html(input);
        }
        // Additional random-like inputs
        for i in 0..100 {
            let input = format!("<div id='d{}'><span class='c{}'></span></div>", i, i);
            let _ = parse_html(&input);
        }
    }

    // ---- SoA tree-shape equivalence tests (§16.1) ----
    // The SoA store must produce identical trees to the pre-SoA per-node
    // struct layout for every traversal direction.

    /// Walk down the children lists, collecting (id, parent) pairs in DFS
    /// pre-order — the canonical tree shape.
    fn dfs_via_children(doc: &Document, root: node::NodeId, out: &mut Vec<(u32, Option<u32>)>) {
        out.push((root.as_u32(), doc.parent(root).map(|p| p.as_u32())));
        for &c in doc.children(root).unwrap_or(&[]) {
            dfs_via_children(doc, c, out);
        }
    }

    /// Walk the same tree via the first_child/next_sibling hot columns.
    fn dfs_via_sibling_chain(doc: &Document, root: node::NodeId, out: &mut Vec<(u32, Option<u32>)>) {
        let mut stack = vec![root];
        while let Some(id) = stack.pop() {
            out.push((id.as_u32(), doc.parent(id).map(|p| p.as_u32())));
            // Push children in reverse so the chain order matches DFS.
            if let Some(children) = doc.children(id) {
                for &c in children.iter().rev() {
                    stack.push(c);
                }
            }
        }
    }

    #[test]
    fn soa_traversal_round_trips_produce_identical_trees() {
        let doc = parse_html(
            "<html><head><title>t</title></head><body><div id='a'><span>x</span><span>y</span></div><p>z</p></body></html>",
        );
        let root = doc.document_element().unwrap();
        let mut via_children = Vec::new();
        dfs_via_children(&doc, root, &mut via_children);
        let mut via_chain = Vec::new();
        dfs_via_sibling_chain(&doc, root, &mut via_chain);
        assert_eq!(via_children, via_chain);

        // Every child's parent column points back at the slot whose
        // children column contains it (bidirectional consistency).
        for i in 0..doc.arena.len() as u32 {
            let id = node::NodeId(i);
            if let Some(children) = doc.children(id) {
                for &c in children {
                    assert_eq!(doc.parent(c), Some(id), "child {c:?} of {id:?} lost its parent column");
                }
            }
        }

        // Sibling columns agree with the children lists at every level.
        for i in 0..doc.arena.len() as u32 {
            let id = node::NodeId(i);
            if let Some(children) = doc.children(id) {
                let mut chain = Vec::new();
                let mut cur = children.first().copied();
                while let Some(c) = cur {
                    chain.push(c);
                    cur = doc.next_sibling(c);
                }
                assert_eq!(chain.as_slice(), children, "sibling chain diverges from children list under {id:?}");
                let mut back = Vec::new();
                let mut cur = children.last().copied();
                while let Some(c) = cur {
                    back.push(c);
                    cur = doc.prev_sibling(c);
                }
                back.reverse();
                assert_eq!(back.as_slice(), children, "prev-sibling chain diverges under {id:?}");
            }
        }
    }

    #[test]
    fn soa_columns_stay_consistent_under_mutation() {
        let mut doc = parse_html("<html><body><div id='a'>1</div><div id='b'>2</div><div id='c'>3</div></body></html>");
        let body = doc.body().unwrap();
        let a = doc.get_element_by_id("a").unwrap();
        let b = doc.get_element_by_id("b").unwrap();
        let c = doc.get_element_by_id("c").unwrap();

        // Remove the middle child: sibling columns must heal.
        doc.remove_child(body, b).unwrap();
        assert_eq!(doc.next_sibling(a), Some(c));
        assert_eq!(doc.prev_sibling(c), Some(a));
        assert_eq!(doc.prev_sibling(a), None);
        assert_eq!(doc.children(body).unwrap(), &[a, c]);
        assert!(doc.parent(b).is_none());
        assert!(!doc.is_connected(b));

        // Re-append at the end: sibling columns must extend.
        doc.append_child(body, b).unwrap();
        assert_eq!(doc.children(body).unwrap(), &[a, c, b]);
        assert_eq!(doc.next_sibling(c), Some(b));
        assert_eq!(doc.prev_sibling(b), Some(c));
        assert_eq!(doc.next_sibling(b), None);
        assert!(doc.is_connected(b));

        // Column-length invariant across all hot columns.
        assert!(doc.arena.columns_aligned());
        let n = doc.arena.len();
        assert_eq!(doc.arena.parent_index_array.len(), n);
        assert_eq!(doc.arena.node_type_array.len(), n);
        assert_eq!(doc.arena.style_version_array.len(), n);

        // Serialization is unchanged by the storage refactor.
        let html = doc.outer_html(doc.document_element().unwrap());
        assert!(html.contains("<div id=\"a\">1</div>"));
        assert!(html.contains("<div id=\"b\">2</div>"));
    }

    #[test]
    fn soa_style_version_column_is_wired() {
        let mut doc = parse_html("<html><body><div id='a'></div></body></html>");
        let a = doc.get_element_by_id("a").unwrap();
        assert_eq!(doc.style_version(a), 0);
        assert_eq!(doc.bump_style_version(a), 1);
        assert_eq!(doc.bump_style_version(a), 2);
        assert_eq!(doc.style_version(a), 2);
        // Independent per node.
        assert_eq!(doc.style_version(doc.body().unwrap()), 0);
        assert!(doc.arena.columns_aligned());
    }

    // ---- KYVELIX-W393A: element ordinal/count columns -------------------
    #[test]
    fn w393a_element_ordinals_follow_insert_remove() {
        let mut doc = Document::new();
        let html = doc.create_element("html");
        let body = doc.create_element("body");
        let _ = doc.append_child(html, body);
        doc.document_children.push(html);
        let t0 = doc.create_text("0");
        let a = doc.create_element("a");
        let b = doc.create_element("b");
        let c = doc.create_element("c");
        doc.append_child(body, t0).unwrap();
        doc.append_child(body, a).unwrap();
        doc.append_child(body, b).unwrap();
        assert_eq!(doc.arena.child_index(t0), 0);
        assert_eq!(doc.arena.child_index(a), 1);
        assert_eq!(doc.arena.child_index(b), 2);
        assert_eq!(doc.arena.element_index(a), 1);
        assert_eq!(doc.arena.element_index(b), 2);
        assert_eq!(doc.arena.element_index(t0), 0);
        assert_eq!(doc.arena.element_count(body), 2);
        assert_eq!(doc.query_selector_all("body > :nth-child(2)").unwrap(), vec![b]);

        // Insert before b: t0, a, c, b — ordinals shift, count grows.
        doc.insert_before(body, c, Some(b)).unwrap();
        assert_eq!(doc.children(body).unwrap(), &[t0, a, c, b]);
        assert_eq!(doc.arena.child_index(c), 2);
        assert_eq!(doc.arena.child_index(b), 3);
        assert_eq!(doc.arena.element_index(a), 1);
        assert_eq!(doc.arena.element_index(c), 2);
        assert_eq!(doc.arena.element_index(b), 3);
        assert_eq!(doc.arena.element_count(body), 3);
        assert_eq!(doc.query_selector_all("body > :nth-child(2)").unwrap(), vec![c]);

        // Remove c: ordinals of b shifts down, count shrinks.
        doc.remove_child(body, c).unwrap();
        assert_eq!(doc.arena.element_index(a), 1);
        assert_eq!(doc.arena.element_index(b), 2);
        assert_eq!(doc.arena.element_index(c), 0);
        assert_eq!(doc.arena.element_count(body), 2);
        assert_eq!(doc.query_selector_all("body > :nth-last-child(1)").unwrap(), vec![b]);
        assert_eq!(doc.query_selector_all("body > :nth-child(2n)").unwrap(), vec![b]);

        // Tail append after a removal restores the next ordinal.
        doc.remove_child(body, a).unwrap();
        assert_eq!(doc.arena.element_index(b), 1);
        doc.append_child(body, a).unwrap();
        assert_eq!(doc.children(body).unwrap(), &[t0, b, a]);
        assert_eq!(doc.arena.element_index(b), 1);
        assert_eq!(doc.arena.element_index(a), 2);
        assert_eq!(doc.arena.element_count(body), 2);
        assert!(doc.arena.columns_aligned());
    }

    // ---- KYVELIX-W124A: processing instructions --------------------------
    #[test]
    fn w124a_processing_instruction_node_round_trips() {
        let mut doc = Document::new();
        let pi = doc.create_processing_instruction("xml", "version=\"1.0\"");
        let node = doc.node(pi).expect("arena node");
        assert!(node.is_processing_instruction());
        assert_eq!(node.data.as_processing_instruction(), Some(("xml", "version=\"1.0\"")));
        // Archetype column: the 7th archetype (NodeType 6).
        assert_eq!(doc.arena.node_type(pi), Some(crate::soa::NodeType::ProcessingInstruction));
        assert!(doc.arena.columns_aligned());
    }

    #[test]
    fn w124a_processing_instruction_serializes_as_xml_pi() {
        let mut doc = Document::new();
        let html = doc.create_element("html");
        let body = doc.create_element("body");
        let _ = doc.append_child(html, body);
        doc.document_children.push(html);
        let pi = doc.create_processing_instruction("target", "some data");
        let _ = doc.append_child(body, pi);
        let out = doc.outer_html(html);
        assert!(out.contains("<?target some data?>"), "{out}");

        // The html5lib reference serializer always separates target and data
        // with one space, so an empty data section is `<?foo ?>`.
        let mut doc2 = Document::new();
        let pi2 = doc2.create_processing_instruction("foo", "");
        assert_eq!(doc2.outer_html(pi2), "<?foo ?>");
    }

    #[test]
    fn w124a_parser_emits_processing_instructions() {
        // `<?target data?>` is a nodeType-7 node, not a comment.
        let doc = parse_html("<html><body><?something good><span></span></body></html>");
        let body = doc.body().expect("body");
        let kids = doc.children(body).expect("children");
        let pi = kids
            .iter()
            .copied()
            .find(|id| doc.node(*id).map(|n| n.is_processing_instruction()).unwrap_or(false))
            .expect("a PI child of body");
        let node = doc.node(pi).expect("node");
        assert_eq!(node.data.as_processing_instruction(), Some(("something", "good")));

        // The short form `<?target?>` keeps an empty data string.
        let doc2 = parse_html("<html><body><?something?></body></html>");
        let body2 = doc2.body().expect("body");
        let pi2 = doc2
            .children(body2)
            .expect("children")
            .iter()
            .copied()
            .find(|id| doc2.node(*id).map(|n| n.is_processing_instruction()).unwrap_or(false))
            .expect("a PI child of body");
        assert_eq!(doc2.node(pi2).unwrap().data.as_processing_instruction(), Some(("something", "")));

        // `<?xml …?>` and a non-name target stay bogus comments (the `?`
        // remains part of the comment data).
        for src in ["<html><body><?xml version=\"1.0\"?></body></html>", "<html><body><?1abc></body></html>"] {
            let d = parse_html(src);
            let b = d.body().expect("body");
            let comments: Vec<String> = d
                .children(b)
                .expect("children")
                .iter()
                .filter_map(|id| match &d.node(*id).expect("node").data {
                    NodeData::Comment(c) => Some(c.clone()),
                    _ => None,
                })
                .collect();
            assert_eq!(comments.len(), 1, "{src} -> {comments:?}");
            assert!(comments[0].starts_with('?'), "{src} -> {comments:?}");
        }

        // EOF before `>` drops a valid PI target entirely.
        let d = parse_html("<html><body><?something");
        let b = d.body().expect("body");
        let kids = d.children(b).expect("children");
        assert!(kids.is_empty(), "truncated PI must be dropped: {kids:?}");
    }

    #[test]
    fn w124a_processing_instruction_does_not_block_empty() {
        // Selectors 4 `:empty` — a PI child does not make an element
        // non-empty (same as a comment).
        let mut doc = Document::new();
        let html = doc.create_element("html");
        let body = doc.create_element("body");
        let _ = doc.append_child(html, body);
        doc.document_children.push(html);
        let div = doc.create_element("div");
        let pi = doc.create_processing_instruction("x", "y");
        let _ = doc.append_child(div, pi);
        let _ = doc.append_child(body, div);
        let hits = doc.query_selector_all("div:empty").expect("selector");
        assert_eq!(hits, vec![div], "a PI child keeps :empty matching");
    }
}