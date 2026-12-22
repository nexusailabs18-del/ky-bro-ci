//! KYVELIX-W184A: pin the dom crate's lazy per-document contract.
//!
//! Wave 184A triaged the 4 remaining dom-subset WPT regressions. Two of them
//! — `dom/nodes/Document-characterSet-normalization-{1,2}.html` — fail
//! deterministically with "WebSocket protocol error: Connection reset
//! without closing handshake": each test creates ~105 simultaneous iframes
//! and the engine's virtual address space crosses the WPT runner's 1 GiB
//! `ulimit -v` guard (`WPT_ENGINE_VLIMIT_KB`, wpt.rs `DEFAULT_ENGINE_VLIMIT_KB`),
//! so the engine dies mid-test and the CDP socket resets.
//!
//! Attribution was measured, not assumed:
//!  * 200 `<div>` nodes appended to one document: +548 KB RSS total — the
//!    dom node/column path costs a few KB per document, not per node page;
//!  * 200 iframes — even empty `srcdoc` ones with no network and no parse:
//!    +1.21 GB, i.e. ~6 MB per frame realm. That cost is spent in cdp
//!    `create_frame_context` (dispatch.rs): a fresh QuickJS context per
//!    frame plus the full Web API registry, prelude bytecode install and
//!    per-frame host fns — NOT in the frame's dom `Document`;
//!  * re-running both tests with `WPT_ENGINE_VLIMIT_KB=4194304`: both PASS.
//!    There is no behavioral bug anywhere; the failure is pure address-space
//!    exhaustion owned by the cdp frame-realm path (and the runner's guard).
//!
//! dom is exonerated, but only by an implicit contract: `Document` and its
//! `DomStore` columns must stay lazy, because every frame realm owns one
//! document and ~105 of them are alive at once in these tests. A future
//! "preallocate the arena" change would silently make this failure class
//! dom-owned again. These tests pin that contract.

use dom::Document;

/// A fresh document must not preallocate ANY arena column: every column
/// starts at capacity 0, so a frame realm's `Document` costs bytes before
/// its first node instead of a fixed page-sized reservation.
#[test]
fn w184a_fresh_document_preallocates_nothing() {
    let doc = Document::new();
    let a = &doc.arena;
    // hot structural columns
    assert_eq!(a.node_type_array.capacity(), 0, "node_type_array");
    assert_eq!(a.parent_index_array.capacity(), 0, "parent_index_array");
    assert_eq!(a.children_array.capacity(), 0, "children_array");
    assert_eq!(a.prev_sibling_array.capacity(), 0, "prev_sibling_array");
    assert_eq!(a.next_sibling_array.capacity(), 0, "next_sibling_array");
    assert_eq!(a.flags_array.capacity(), 0, "flags_array");
    assert_eq!(a.style_version_array.capacity(), 0, "style_version_array");
    assert_eq!(a.archetype_slot_array.capacity(), 0, "archetype_slot_array");
    // archetype payload columns
    assert_eq!(a.element_array.capacity(), 0, "element_array");
    assert_eq!(a.text_content_array.capacity(), 0, "text_content_array");
    assert_eq!(a.comment_array.capacity(), 0, "comment_array");
    assert_eq!(a.doctype_array.capacity(), 0, "doctype_array");
    assert_eq!(a.fragment_array.capacity(), 0, "fragment_array");
    assert_eq!(a.pi_array.capacity(), 0, "pi_array");
    assert_eq!(a.len(), 0);
    assert_eq!(a.live_count(), 0);
}

/// Frame-realm scale: the characterSet tests hold ~105 live frame documents
/// simultaneously. 2000 fresh documents — 20x that count — must each still
/// be completely empty: nothing in `Default` may reserve per-document
/// capacity, or the per-frame-realm memory bill becomes dom-owned.
#[test]
fn w184a_many_documents_stay_lazy() {
    let docs: Vec<Document> = (0..2000).map(|_| Document::new()).collect();
    for (i, d) in docs.iter().enumerate() {
        assert_eq!(
            d.arena.node_type_array.capacity(),
            0,
            "document {i} preallocated node_type_array"
        );
        assert_eq!(
            d.arena.children_array.capacity(),
            0,
            "document {i} preallocated children_array"
        );
        assert_eq!(
            d.arena.element_array.capacity(),
            0,
            "document {i} preallocated element_array"
        );
        assert_eq!(d.arena.len(), 0, "document {i} not empty");
    }
}

/// Amortized-growth guard: after building a small tree (the shape of a real
/// frame document — html > head + body > paragraphs), every hot column's
/// capacity must track the node count within `Vec`'s amortized doubling.
/// A fixed per-document preallocation (e.g. `with_capacity(1024)`) would
/// blow past `2 * len` and fail here.
#[test]
fn w184a_column_capacity_tracks_node_count() {
    let mut doc = Document::new();
    let html = doc.create_element("html");
    let head = doc.create_element("head");
    let body = doc.create_element("body");
    doc.append_child(html, head).expect("append head");
    doc.append_child(html, body).expect("append body");
    for i in 0..8 {
        let p = doc.create_element("p");
        doc.append_child(body, p).expect("append p");
        let t = doc.create_text(&format!("para {i}"));
        doc.append_child(p, t).expect("append text");
    }

    let len = doc.arena.len();
    // 3 + 8 elements + 8 text nodes = 19 slots, all live (no recycling).
    assert_eq!(len, 19);
    assert_eq!(doc.arena.live_count(), len, "no vacant slots after pure creation");

    let a = &doc.arena;
    for (name, cap) in [
        ("node_type_array", a.node_type_array.capacity()),
        ("parent_index_array", a.parent_index_array.capacity()),
        ("children_array", a.children_array.capacity()),
        ("prev_sibling_array", a.prev_sibling_array.capacity()),
        ("next_sibling_array", a.next_sibling_array.capacity()),
        ("flags_array", a.flags_array.capacity()),
        ("style_version_array", a.style_version_array.capacity()),
        ("archetype_slot_array", a.archetype_slot_array.capacity()),
    ] {
        assert!(
            cap <= 2 * len,
            "{name}: capacity {cap} exceeds 2*len ({}) — fixed preallocation?",
            2 * len
        );
    }
    // Payload columns hold only their own archetype's nodes (11 elements,
    // 8 text nodes) — same amortized bound, per archetype.
    assert!(a.element_array.capacity() <= 2 * 11, "element_array");
    assert!(a.text_content_array.capacity() <= 2 * 8, "text_content_array");
}