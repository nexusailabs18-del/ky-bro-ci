//! KYVELIX-W443A — `&Document` (interior-mutable WrapperTable) handle minting,
//! payload builders from shared refs, concurrency, generation safety and
//! no-retention churn.

use dom::node::NodeId;
use dom::{
    parse_html, Document, NodeType, WrapperHandle, WrapperTable, RECORD_ALL, RECORD_ATTRS,
    RECORD_TAG,
};
use std::sync::{Arc, Barrier};

fn elements(doc: &Document) -> Vec<NodeId> {
    (0..doc.arena.len() as u32)
        .map(NodeId)
        .filter(|&id| doc.arena.node_type(id) == Some(NodeType::Element))
        .collect()
}

#[test]
fn w443a_document_remains_send_sync() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Document>();
    assert_send_sync::<WrapperTable>();
    assert_send_sync::<WrapperHandle>();
    // An immutable Arc<Document> is shareable across threads.
    let doc = Arc::new(parse_html("<html><body><p id=p>x</p></body></html>"));
    let d2 = Arc::clone(&doc);
    let h = std::thread::spawn(move || {
        let p = d2.get_element_by_id("p").unwrap();
        d2.ensure_wrapper_handle(p).unwrap()
    })
    .join()
    .unwrap();
    let p = doc.get_element_by_id("p").unwrap();
    assert_eq!(doc.resolve_wrapper_handle(h), Some(p));
    assert_eq!(doc.ensure_wrapper_handle(p), Some(h));
}

#[test]
fn w443a_self_minting_generation_and_detached_semantics() {
    let mut doc = parse_html("<html><body><div id=a><span id=s></span></div><p id=b></p></body></html>");
    let a = doc.get_element_by_id("a").unwrap();
    let b = doc.get_element_by_id("b").unwrap();
    let _s = doc.get_element_by_id("s").unwrap();

    // Mint purely through &Document.
    let shared: &Document = &doc;
    let ha = shared.ensure_wrapper_handle(a).unwrap();
    assert_eq!(shared.ensure_wrapper_handle(a), Some(ha), "idempotent from &self");
    assert_eq!(shared.wrapper_handle(a), Some(ha));
    assert_eq!(shared.resolve_wrapper_handle(ha), Some(a));
    let hb = shared.ensure_wrapper_handle(b).unwrap();
    assert_ne!(ha, hb);
    assert_eq!(shared.wrapper_live_count(), 2);
    assert_eq!(shared.ensure_wrapper_handle(NodeId(9_999_999)), None);
    // Ghost handle never resolves.
    assert_eq!(shared.resolve_wrapper_handle(WrapperHandle::new(999_999, 1)), None);

    // Detach only: handle + identity survive (detached-node support).
    let parent = doc.parent(a).unwrap();
    doc.remove_child(parent, a).unwrap();
    assert_eq!(doc.resolve_wrapper_handle(ha), Some(a));
    assert!(doc.arena.is_live(a));

    // free_node bumps arena generation -> old handle fails closed, and the
    // recycled slot mints a fresh slot generation.
    assert!(doc.free_node(a) >= 1);
    assert_eq!(doc.resolve_wrapper_handle(ha), None);
    assert_eq!(doc.wrapper_handle(a), None);
    let new = doc.create_element("em");
    assert_eq!(new, a, "arena slot recycled");
    let hn = doc.ensure_wrapper_handle(new).unwrap();
    assert_eq!(doc.resolve_wrapper_handle(ha), None, "stale handle must not alias recycled slot");
    assert_eq!(doc.resolve_wrapper_handle(hn), Some(new));
    assert_eq!(doc.arena.is_live(b), true);
    assert_eq!(doc.resolve_wrapper_handle(hb), Some(b));

    // Explicit release invalidates immediately; slot reuse bumps generation.
    let hb_old = hb;
    assert!(doc.release_wrapper_handle(hb_old));
    assert!(!doc.release_wrapper_handle(hb_old));
    assert_eq!(doc.resolve_wrapper_handle(hb_old), None);
    let hb_new = (&doc).ensure_wrapper_handle(b).unwrap();
    assert_eq!(hb_new.slot(), hb_old.slot());
    assert_ne!(hb_new.generation(), hb_old.generation());
    assert_eq!(doc.resolve_wrapper_handle(hb_old), None);
    assert_eq!(doc.resolve_wrapper_handle(hb_new), Some(b));

    // Per-document isolation: same (slot, generation) in another doc resolves
    // only against that doc's nodes.
    let doc_b = parse_html("<html><body><p id=z></p></body></html>");
    let z = doc_b.get_element_by_id("z").unwrap();
    let hz = doc_b.ensure_wrapper_handle(z).unwrap();
    assert_eq!(doc_b.resolve_wrapper_handle(hz), Some(z));
    assert_eq!(doc.resolve_wrapper_handle(hz), None);
    assert_eq!(doc_b.resolve_wrapper_handle(hb_new), None);
    assert_eq!(doc.resolve_wrapper_handle(hb_new), Some(b));
    assert_eq!(doc.wrapper_live_count(), 2, "doc keeps hn + hb_new");
    assert_eq!(doc_b.wrapper_live_count(), 1, "doc_b keeps only hz");
}

#[test]
fn w443a_concurrent_mint_resolve_and_release() {
    let mut html = String::from("<html><body>");
    for i in 0..400 {
        html.push_str(&format!("<div id=\"n{i}\" class=\"c\">t{i}</div>"));
    }
    html.push_str("</body></html>");
    let doc = Arc::new(parse_html(&html));
    let ids = Arc::new(elements(&doc));
    assert!(ids.len() >= 400);

    let nthreads = 4usize;
    let barrier = Arc::new(Barrier::new(nthreads));
    let mut joins = Vec::new();
    for _ in 0..nthreads {
        let doc = Arc::clone(&doc);
        let ids = Arc::clone(&ids);
        let barrier = Arc::clone(&barrier);
        joins.push(std::thread::spawn(move || {
            barrier.wait();
            // Concurrent mint of the same nodes must yield identical handles.
            let handles: Vec<WrapperHandle> = ids
                .iter()
                .map(|&id| doc.ensure_wrapper_handle(id).expect("live node mints"))
                .collect();
            barrier.wait();
            // Concurrent resolve against the shared table.
            for (i, &h) in handles.iter().enumerate() {
                assert_eq!(doc.resolve_wrapper_handle(h), Some(ids[i]));
                assert_eq!(doc.wrapper_handle(ids[i]), Some(h));
            }
            barrier.wait();
            handles
        }));
    }
    let results: Vec<Vec<WrapperHandle>> = joins.into_iter().map(|j| j.join().unwrap()).collect();
    for r in results.iter().skip(1) {
        assert_eq!(r, &results[0], "all threads observe the same identity map");
    }
    assert_eq!(doc.wrapper_live_count(), ids.len());
    for (i, &id) in ids.iter().enumerate() {
        assert_eq!(doc.resolve_wrapper_handle(results[0][i]), Some(id));
    }

    // Concurrent release: every thread races to release every handle; each
    // handle must be won by exactly one thread and become stale afterwards.
    let handles = Arc::new(results[0].clone());
    let barrier = Arc::new(Barrier::new(nthreads));
    let mut joins = Vec::new();
    for _ in 0..nthreads {
        let doc = Arc::clone(&doc);
        let handles = Arc::clone(&handles);
        let barrier = Arc::clone(&barrier);
        joins.push(std::thread::spawn(move || {
            barrier.wait();
            let mut wins = 0usize;
            for &h in handles.iter() {
                // Racy double-release must be safe: at most one succeeds.
                if doc.release_wrapper_handle(h) {
                    wins += 1;
                }
            }
            wins
        }));
    }
    let total: usize = joins.into_iter().map(|j| j.join().unwrap()).sum();
    assert_eq!(total, handles.len(), "each handle released exactly once");
    assert_eq!(doc.wrapper_live_count(), 0);
    for &h in handles.iter() {
        assert_eq!(doc.resolve_wrapper_handle(h), None);
    }
}

fn decode_handle_at(buf: &[u8], pos: &mut usize) -> Option<WrapperHandle> {
    fn uvarint(buf: &[u8], pos: &mut usize) -> u64 {
        let mut v = 0u64;
        let mut shift = 0u32;
        loop {
            let b = buf[*pos];
            *pos += 1;
            v |= ((b & 0x7f) as u64) << shift;
            if b & 0x80 == 0 {
                return v;
            }
            shift += 7;
        }
    }
    let slot1 = uvarint(buf, pos);
    if slot1 == 0 {
        return None;
    }
    let gen = uvarint(buf, pos);
    Some(WrapperHandle::new((slot1 - 1) as u32, gen as u32))
}

fn skip_header(buf: &[u8], pos: &mut usize) {
    assert_eq!(&buf[0..2], b"KP");
    *pos = 4; // magic(2) + version + kind
    let mut shift = 0u32;
    loop {
        let b = buf[*pos];
        *pos += 1;
        if (b & 0x80) == 0 || shift > 28 {
            break;
        }
        shift += 7;
    }
}

#[test]
fn w443a_payload_roundtrip_from_shared_ref() {
    let src = "<html><body><div id=a class=x data-k=v><span id=s>hi</span><b>yo</b></div><p id=b>tail</p></body></html>";
    let mut doc = parse_html(src);
    let a = doc.get_element_by_id("a").unwrap();
    let s = doc.get_element_by_id("s").unwrap();
    let mut reference_doc = parse_html(src); // identical, mutated through &mut
    let a_ref = reference_doc.get_element_by_id("a").unwrap();

    let shared: &Document = &doc;
    let mut out_shared = Vec::new();
    let mut out_mut = Vec::new();
    let opts = [0u8, RECORD_TAG, RECORD_ATTRS, RECORD_ALL];
    for o in opts {
        assert_eq!(
            shared.payload_node_record(a, o, &mut out_shared),
            reference_doc.payload_node_record(a_ref, o, &mut out_mut)
        );
        assert_eq!(out_shared, out_mut, "record bytes identical from &Document and &mut Document (opts {o:#x})");
    }
    assert!(shared.payload_wrap_metadata(a, &mut out_shared));
    assert!(reference_doc.payload_wrap_metadata(a_ref, &mut out_mut));
    assert_eq!(out_shared, out_mut);

    // ensure/children/parent/sibling/select/subtree builders from &Document.
    let h = shared.payload_ensure_handle(s, &mut out_shared).unwrap();
    assert_eq!(shared.resolve_wrapper_handle(h), Some(s));
    let mut pos = 0usize;
    skip_header(&out_shared, &mut pos);
    assert_eq!(out_shared[pos], 1);
    pos += 1;
    assert_eq!(decode_handle_at(&out_shared, &mut pos), Some(h));
    assert_eq!(shared.payload_ensure_handle(s, &mut out_shared), Some(h));
    assert_eq!(reference_doc.payload_ensure_handle(a_ref, &mut out_mut), Some(reference_doc.wrapper_handle(a_ref).unwrap()));

    let n = shared.payload_children(a, &mut out_shared);
    let n_ref = reference_doc.payload_children(a_ref, &mut out_mut);
    assert_eq!(n, 2);
    assert_eq!(n, n_ref);
    assert_eq!(out_shared, out_mut, "children list bytes identical");
    pos = 0;
    skip_header(&out_shared, &mut pos);
    let count = u32::from_le_bytes(out_shared[pos..pos + 4].try_into().unwrap()) as usize;
    pos += 4;
    assert_eq!(count, 2);
    let kids: Vec<WrapperHandle> = (0..count).map(|_| decode_handle_at(&out_shared, &mut pos).unwrap()).collect();
    let kid_nodes: Vec<NodeId> = kids.iter().map(|&h| shared.resolve_wrapper_handle(h).unwrap()).collect();
    assert_eq!(kid_nodes, doc.children(a).unwrap().to_vec());

    let hp = shared.payload_parent(s, &mut out_shared).unwrap();
    assert_eq!(shared.resolve_wrapper_handle(hp), Some(a));
    let hf = shared.payload_first_child(a, &mut out_shared).unwrap();
    assert_eq!(shared.resolve_wrapper_handle(hf), Some(kid_nodes[0]));
    let hl = shared.payload_last_child(a, &mut out_shared).unwrap();
    assert_eq!(shared.resolve_wrapper_handle(hl), Some(kid_nodes[1]));
    let hn = shared.payload_next_sibling(kid_nodes[0], &mut out_shared).unwrap();
    assert_eq!(shared.resolve_wrapper_handle(hn), Some(kid_nodes[1]));
    let hprev = shared.payload_prev_sibling(kid_nodes[1], &mut out_shared).unwrap();
    assert_eq!(shared.resolve_wrapper_handle(hprev), Some(kid_nodes[0]));

    let sel = shared
        .payload_query_selector_all(a, "span, b", true, &mut out_shared)
        .unwrap();
    let sel_ref = reference_doc
        .payload_query_selector_all(a_ref, "span, b", true, &mut out_mut)
        .unwrap();
    assert_eq!(sel, 2);
    assert_eq!(sel, sel_ref);
    assert_eq!(out_shared, out_mut, "select-all bytes identical");
    let sel_one = shared.payload_query_selector(s, "span, b", false, &mut out_shared).unwrap();
    assert_eq!(shared.resolve_wrapper_handle(sel_one.unwrap()), Some(s));
    let cnt = shared.payload_subtree(a, RECORD_ALL, &mut out_shared);
    let cnt_ref = reference_doc.payload_subtree(a_ref, RECORD_ALL, &mut out_mut);
    assert!(cnt >= 5, "subtree of div includes div + descendants (got {cnt})");
    assert_eq!(cnt, cnt_ref);
    assert_eq!(out_shared, out_mut, "subtree batch bytes identical");

    // Read-only builders via &Document unchanged.
    assert_eq!(
        shared.payload_get_attr(a, "data-k", &mut out_shared),
        reference_doc.payload_get_attr(a_ref, "data-k", &mut out_mut)
    );
    assert_eq!(out_shared, out_mut);
    assert!(shared.payload_text_content(a, true, &mut out_shared));
    assert!(reference_doc.payload_text_content(a_ref, true, &mut out_mut));
    assert_eq!(out_shared, out_mut);

    // Mutating payload builders still require &mut (through &mut doc).
    assert!(doc.payload_set_attr(a, "data-new", "1", &mut out_shared));
    assert!(reference_doc.payload_set_attr(a_ref, "data-new", "1", &mut out_mut));
}

fn rss_kb() -> Option<u64> {
    let s = std::fs::read_to_string("/proc/self/statm").ok()?;
    let pages: u64 = s.split_whitespace().nth(1)?.parse().ok()?;
    Some(pages * 4)
}

#[test]
fn w443a_no_memory_retention_100k_minted_dropped() {
    let mut html = String::from("<html><body>");
    for i in 0..1000 {
        html.push_str(&format!("<div id=\"d{i}\">x</div>"));
    }
    html.push_str("</body></html>");
    let mut doc = parse_html(&html);
    let ids = elements(&doc);
    assert!(ids.len() >= 1000);
    let capped: Vec<NodeId> = ids.iter().copied().take(1000).collect();

    // 100 batches x 1000 mint+release = 100k minted/dropped handles.
    let mut rss_after_warm: Option<u64> = None;
    for batch in 0..100 {
        let shared: &Document = &doc;
        let handles: Vec<WrapperHandle> = capped
            .iter()
            .map(|&id| shared.ensure_wrapper_handle(id).unwrap())
            .collect();
        for (i, &h) in handles.iter().enumerate() {
            assert_eq!(shared.resolve_wrapper_handle(h), Some(capped[i]));
        }
        for &h in &handles {
            assert!(shared.release_wrapper_handle(h));
        }
        assert_eq!(shared.wrapper_live_count(), 0, "no live handles after batch {batch}");
        if batch == 4 {
            rss_after_warm = rss_kb();
        }
    }
    {
        let t = doc.wrappers.lock().unwrap();
        assert_eq!(t.live_count(), 0);
        assert_eq!(t.created_total(), 100_000);
        assert_eq!(t.capacity(), 1000, "handle table slots plateau at peak live (1000)");
        assert!(t.is_empty());
    }
    if let (Some(warm), Some(end)) = (rss_after_warm, rss_kb()) {
        let delta = end.saturating_sub(warm);
        assert!(delta < 8192, "RSS grew {delta} KiB across 95k churned handles (expected plateau)");
    }

    // Node churn: 20 batches x 5000 created/minted/freed nodes = 100k more
    // handles dropped; table slots must reuse freed slots and stay bounded.
    for _batch in 0..20 {
        let mut fresh = Vec::with_capacity(5000);
        for _ in 0..5000 {
            let id = doc.create_element("span");
            let h = doc.ensure_wrapper_handle(id).unwrap();
            assert_eq!(doc.resolve_wrapper_handle(h), Some(id));
            fresh.push(id);
        }
        assert_eq!(doc.wrapper_live_count(), 5000);
        for id in fresh {
            assert_eq!(doc.free_node(id), 1);
        }
        assert_eq!(doc.wrapper_live_count(), 0);
    }
    {
        let t = doc.wrappers.lock().unwrap();
        assert_eq!(t.live_count(), 0);
        assert_eq!(t.created_total(), 200_000);
        assert!(t.capacity() <= 6000, "table capacity plateau ({} <= 6000)", t.capacity());
    }

    // clear_retain_capacity resets the interior-mutable table too.
    let root = doc.document_element().unwrap();
    let h_old = doc.ensure_wrapper_handle(root).unwrap();
    assert_eq!(doc.resolve_wrapper_handle(h_old), Some(root));
    doc.clear_retain_capacity();
    assert_eq!(doc.resolve_wrapper_handle(h_old), None);
    assert_eq!(doc.wrapper_live_count(), 0);
    assert_eq!(doc.wrappers.lock().unwrap().created_total(), 0);
}
