//! KYVELIX-W536A — wrapper table self-pruning / release / retention tests.
//!
//! The cdp native-DOM bridge never calls `release_wrapper_handle` or
//! `prune_wrapper_handles`; the table must therefore reclaim stale entries
//! (arena node freed/reused without release) on its own, while preserving
//! generation safety, detached-node handles and per-document isolation.

use dom::node::NodeId;
use dom::{parse_html, Document, WrapperHandle};

fn stats(doc: &Document) -> (usize, usize, u64, u64, u64) {
    let t = doc.wrappers.lock().unwrap();
    (
        t.capacity(),
        t.live_count(),
        t.created_total(),
        t.auto_prune_sweeps(),
        t.auto_prune_reclaimed(),
    )
}

#[test]
fn w536a_auto_prune_reclaims_raw_free_churn_without_explicit_prune() {
    let mut doc = Document::new();
    let mut last_handle = WrapperHandle::INVALID;
    let mut last_id = NodeId(0);
    for _ in 0..100_000 {
        let id = doc.create_element("div");
        let h = doc.ensure_wrapper_handle(id).unwrap();
        assert_eq!(doc.resolve_wrapper_handle(h), Some(id));
        last_handle = h;
        last_id = id;
        // Raw arena free bypasses Document::free_node (no release call).
        doc.arena.free(id);
    }
    let (cap, live, created, sweeps, reclaimed) = stats(&doc);
    assert_eq!(created, 100_000);
    assert!(cap <= 128, "table capacity must plateau, got {cap}");
    assert!(live <= 64, "stale live count must stay bounded, got {live}");
    assert!(sweeps > 0, "automatic sweeps must have run");
    assert!(reclaimed >= 99_000, "stale entries reclaimed: {reclaimed}");
    // The last handle's node was raw-freed -> stale; a fresh node reusing the
    // slot must not alias it.
    assert_eq!(doc.resolve_wrapper_handle(last_handle), None);
    let new_id = doc.create_element("span");
    assert_eq!(new_id, last_id, "arena slot reused");
    let new_h = doc.ensure_wrapper_handle(new_id).unwrap();
    assert_eq!(doc.resolve_wrapper_handle(last_handle), None);
    assert_eq!(doc.resolve_wrapper_handle(new_h), Some(new_id));
}

#[test]
fn w536a_auto_prune_preserves_live_detached_and_isolation() {
    let mut doc = parse_html(
        "<html><body><div id=a><span id=b>x</span></div><p id=c>y</p></body></html>",
    );
    let a = doc.get_element_by_id("a").unwrap();
    let b = doc.get_element_by_id("b").unwrap();
    let c = doc.get_element_by_id("c").unwrap();
    let ha = doc.ensure_wrapper_handle(a).unwrap();
    let hb = doc.ensure_wrapper_handle(b).unwrap();
    let hc = doc.ensure_wrapper_handle(c).unwrap();
    // Detach b: handle must survive (detached-node support).
    doc.remove_child(a, b).unwrap();
    // Raw-free c: its handle becomes stale and is reclaimable.
    doc.arena.free(c);
    assert_eq!(doc.resolve_wrapper_handle(hc), None);

    // Second document for per-document isolation.
    let doc2 = parse_html("<html><body><div id=z>z</div></body></html>");
    let z = doc2.get_element_by_id("z").unwrap();
    let hz = doc2.ensure_wrapper_handle(z).unwrap();

    // Churn enough to trigger several automatic sweeps.
    for _ in 0..20_000 {
        let id = doc.create_element("div");
        let h = doc.ensure_wrapper_handle(id).unwrap();
        assert_eq!(doc.resolve_wrapper_handle(h), Some(id));
        doc.arena.free(id);
    }
    let (cap, _live, _created, sweeps, reclaimed) = stats(&doc);
    assert!(cap <= 128, "capacity plateau, got {cap}");
    assert!(sweeps > 0 && reclaimed > 0);
    // Live and detached handles still resolve; stale handle stays invalid.
    assert_eq!(doc.resolve_wrapper_handle(ha), Some(a));
    assert_eq!(doc.resolve_wrapper_handle(hb), Some(b));
    assert_eq!(doc.resolve_wrapper_handle(hc), None);
    assert_eq!(doc.wrapper_handle(b), Some(hb));
    // Per-document isolation: doc2's table untouched.
    assert_eq!(doc2.resolve_wrapper_handle(hz), Some(z));
    assert_eq!(doc2.wrapper_handle(z), Some(hz));
    assert_eq!(doc2.wrapper_live_count(), 1);
    let (cap2, live2, created2, sweeps2, _) = stats(&doc2);
    assert_eq!((cap2, live2, created2, sweeps2), (1, 1, 1, 0));
}

#[test]
fn w536a_explicit_release_and_prune_semantics() {
    let mut doc = parse_html("<html><body><div id=a></div><div id=b></div></body></html>");
    let a = doc.get_element_by_id("a").unwrap();
    let b = doc.get_element_by_id("b").unwrap();
    let ha = doc.ensure_wrapper_handle(a).unwrap();
    let hb = doc.ensure_wrapper_handle(b).unwrap();
    assert_eq!(doc.wrapper_live_count(), 2);

    // Explicit release invalidates immediately; double release is false.
    assert!(doc.release_wrapper_handle(ha));
    assert!(!doc.release_wrapper_handle(ha));
    assert_eq!(doc.resolve_wrapper_handle(ha), None);
    assert_eq!(doc.wrapper_live_count(), 1);
    // Slot reuse bumps generation; old handle never aliases.
    let ha2 = doc.ensure_wrapper_handle(a).unwrap();
    assert_eq!(ha2.slot(), ha.slot());
    assert_ne!(ha2.generation(), ha.generation());
    assert_eq!(doc.resolve_wrapper_handle(ha), None);
    assert_eq!(doc.resolve_wrapper_handle(ha2), Some(a));

    // Explicit prune reclaims raw-freed entries only, never live/detached.
    let detached = doc.create_element("span");
    let hd = doc.ensure_wrapper_handle(detached).unwrap();
    doc.arena.free(b);
    assert_eq!(doc.resolve_wrapper_handle(hb), None);
    let reclaimed = doc.prune_wrapper_handles();
    assert_eq!(reclaimed, 1);
    assert_eq!(doc.prune_wrapper_handles(), 0);
    assert_eq!(doc.resolve_wrapper_handle(ha2), Some(a));
    assert_eq!(doc.resolve_wrapper_handle(hd), Some(detached));
    assert_eq!(doc.wrapper_live_count(), 2);
    // Explicit prune does not count as an automatic sweep.
    let (_, _, _, sweeps, auto_reclaimed) = stats(&doc);
    assert_eq!((sweeps, auto_reclaimed), (0, 0));
}

#[test]
fn w536a_retention_plateau_100k_mixed_ops() {
    let mut doc = Document::new();
    let mut live_ids = Vec::with_capacity(1000);
    for _ in 0..1000 {
        let id = doc.create_element("span");
        doc.ensure_wrapper_handle(id).unwrap();
        live_ids.push(id);
    }
    for _ in 0..100_000 {
        let id = doc.create_element("div");
        let h = doc.ensure_wrapper_handle(id).unwrap();
        assert_eq!(doc.resolve_wrapper_handle(h), Some(id));
        doc.arena.free(id);
    }
    let (cap, live, created, sweeps, reclaimed) = stats(&doc);
    assert_eq!(created, 101_000);
    assert!(cap <= 2048, "mixed churn capacity plateau, got {cap}");
    assert!(live <= 2048, "live count bounded by capacity, got {live}");
    assert!(sweeps > 0 && reclaimed >= 99_000);
    assert!(sweeps <= 1000, "sweeps must be amortized, got {sweeps}");
    // Explicit prune after churn leaves exactly the 1000 live handles.
    assert_eq!(doc.prune_wrapper_handles(), live - 1000);
    assert_eq!(doc.wrapper_live_count(), 1000);
    for &id in &live_ids {
        let h = doc.wrapper_handle(id).expect("live handle preserved");
        assert_eq!(doc.resolve_wrapper_handle(h), Some(id));
    }
    // clear_retain_capacity resets table + auto-prune diagnostics.
    doc.clear_retain_capacity();
    let (cap, live, created, sweeps, reclaimed) = stats(&doc);
    assert_eq!((cap, live, created, sweeps, reclaimed), (0, 0, 0, 0, 0));
}

#[test]
fn w536a_free_node_and_release_paths_stay_bounded() {
    let mut doc = Document::new();
    for _ in 0..50_000 {
        let id = doc.create_element("div");
        let h = doc.ensure_wrapper_handle(id).unwrap();
        assert_eq!(doc.resolve_wrapper_handle(h), Some(id));
        doc.free_node(id);
    }
    let (cap, live, created, sweeps, _) = stats(&doc);
    assert_eq!(created, 50_000);
    assert_eq!(live, 0);
    assert_eq!(cap, 1, "free_node releases the slot for immediate reuse");
    assert_eq!(sweeps, 0, "no stale sweep needed when release is used");

    for _ in 0..50_000 {
        let id = doc.create_element("div");
        let h = doc.ensure_wrapper_handle(id).unwrap();
        assert!(doc.release_wrapper_handle(h));
        doc.arena.free(id);
    }
    let (cap, live, created, sweeps, _) = stats(&doc);
    assert_eq!(created, 100_000);
    assert_eq!(live, 0);
    assert_eq!(cap, 1);
    assert_eq!(sweeps, 0);
}
