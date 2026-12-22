//! KYVELIX-W543A — needs_drain lock-free hints (title + journal) correctness.

use dom::parse_html;
use dom::script_dom::ScriptDom;
use dom::journal::Backpressure;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

fn fixture() -> ScriptDom {
    ScriptDom::new(parse_html(
        "<!DOCTYPE html><html><head><title>Old</title></head><body>\
         <div id='root'><p id='p1'>hello</p></div></body></html>",
    ))
}

#[test]
fn w543a_title_flag_lifecycle_and_apply() {
    let mut dom = fixture();
    assert!(!dom.needs_drain());
    assert!(!dom.document().journal.has_pending());
    assert!(!dom.document().script_title_pending.load(Ordering::Acquire));

    dom.set_title("New").unwrap();
    assert!(dom.needs_drain());
    assert!(dom.document().script_title_pending.load(Ordering::Acquire));
    assert_eq!(dom.title(), "New");

    // clear_script_state clears override + hint (without draining).
    dom.document().clear_script_state();
    assert!(!dom.needs_drain());
    assert!(!dom.document().script_title_pending.load(Ordering::Acquire));
    assert_eq!(dom.title(), "Old");

    // set -> drain applies title and clears hint.
    dom.set_title("Applied").unwrap();
    assert!(dom.needs_drain());
    let stats = dom.drain().unwrap();
    assert!(stats.ops == 0 && stats.strict == false);
    assert!(!dom.needs_drain());
    assert!(!dom.document().script_title_pending.load(Ordering::Acquire));
    assert_eq!(dom.title(), "Applied");

    // teardown clears title override hint.
    dom.set_title("Gone").unwrap();
    assert!(dom.needs_drain());
    dom.teardown();
    assert!(!dom.needs_drain());
    assert!(!dom.document().script_title_pending.load(Ordering::Acquire));
}

#[test]
fn w543a_journal_flag_lifecycle_clear_reset_discard() {
    let dom = fixture();
    let p1 = dom.get_element_by_id("p1").unwrap();
    assert!(!dom.needs_drain());
    dom.set_attribute(p1, "data-a", "1").unwrap();
    assert!(dom.needs_drain());
    assert!(dom.document().journal.has_pending());

    // Drain via static exclusive path clears both title + journal hints.
    dom.set_title("T").unwrap();
    let doc = dom.into_document().unwrap();
    let mut doc_mut = doc;
    assert!(doc_mut.journal.has_pending());
    let stats = ScriptDom::drain_document(&mut doc_mut);
    assert_eq!(stats.ops, 1);
    assert_eq!(stats.applied, 1);
    assert!(!doc_mut.journal.has_pending());
    assert_eq!(doc_mut.journal_pending_len(), 0);
    assert!(!doc_mut.script_title_pending.load(Ordering::Acquire));

    // Journal direct clear updates hint.
    let id = doc_mut.get_element_by_id("p1").unwrap();
    let h = doc_mut.ensure_wrapper_handle(id).unwrap();
    doc_mut.enqueue_set_attribute(h, "data-b", "2").unwrap();
    assert!(doc_mut.journal.has_pending());
    assert_eq!(doc_mut.journal.clear(), 1);
    assert!(!doc_mut.journal.has_pending());
    assert_eq!(doc_mut.journal_pending_len(), 0);

    // discard_stale removing all pending entries clears hint.
    doc_mut.enqueue_set_attribute(h, "data-c", "3").unwrap();
    assert!(doc_mut.journal.has_pending());
    assert!(doc_mut.release_wrapper_handle(h));
    let ds = doc_mut.journal_discard_stale();
    assert_eq!((ds.scanned, ds.removed_stale, ds.retained), (1, 1, 0));
    assert!(!doc_mut.journal.has_pending());

    // clear_retain_capacity resets journal + title hints.
    let dom2 = fixture();
    let p2 = dom2.get_element_by_id("p1").unwrap();
    dom2.set_attribute(p2, "data-d", "4").unwrap();
    dom2.set_title("Z").unwrap();
    let mut doc2 = dom2.into_document().unwrap();
    assert!(doc2.journal.has_pending());
    assert!(doc2.script_title_pending.load(Ordering::Acquire));
    doc2.clear_retain_capacity();
    assert!(!doc2.journal.has_pending());
    assert_eq!(doc2.journal_pending_len(), 0);
    assert!(!doc2.script_title_pending.load(Ordering::Acquire));
}

#[test]
fn w543a_backpressure_keeps_hint_consistent() {
    let mut dom = fixture();
    let p1 = dom.get_element_by_id("p1").unwrap();
    dom.document().journal.set_cap(1);
    dom.document().journal.set_backpressure(Backpressure::Reject);
    dom.set_attribute(p1, "a", "1").unwrap();
    assert!(dom.needs_drain());
    assert!(dom.set_attribute(p1, "b", "2").is_err());
    assert!(dom.needs_drain());
    assert_eq!(dom.journal_pending_len(), 1);
    dom.drain().unwrap();
    assert!(!dom.needs_drain());

    dom.document().journal.set_backpressure(Backpressure::DropOldest);
    dom.set_attribute(p1, "c", "3").unwrap();
    dom.set_attribute(p1, "d", "4").unwrap();
    assert!(dom.needs_drain());
    assert_eq!(dom.journal_pending_len(), 1);
    dom.drain().unwrap();
    assert!(!dom.needs_drain());
    assert_eq!(dom.journal_pending_len(), 0);
}

#[test]
fn w543a_concurrent_enqueue_needs_drain_and_drain() {
    let doc = Arc::new(parse_html(
        "<html><body><p id='p1'>x</p></body></html>",
    ));
    doc.journal.set_cap(100_000);
    let base = ScriptDom::from_arc(doc.clone());
    let h = base.get_element_by_id("p1").unwrap();
    let total = 4 * 500usize;
    let done = Arc::new(AtomicBool::new(false));
    let saw_pending = Arc::new(AtomicBool::new(false));
    let reads = Arc::new(AtomicUsize::new(0));

    let reader = {
        let sd = base.clone();
        let done = done.clone();
        let saw = saw_pending.clone();
        let reads = reads.clone();
        std::thread::spawn(move || {
            while !done.load(Ordering::Relaxed) {
                if sd.needs_drain() {
                    saw.store(true, Ordering::Relaxed);
                }
                reads.fetch_add(1, Ordering::Relaxed);
            }
        })
    };
    let writers: Vec<_> = (0..4)
        .map(|t| {
            let sd = base.clone();
            std::thread::spawn(move || {
                for i in 0..500usize {
                    sd.set_attribute(h, "data-t", &format!("{t}-{i}")).unwrap();
                }
            })
        })
        .collect();
    for w in writers {
        w.join().unwrap();
    }
    done.store(true, Ordering::Relaxed);
    reader.join().unwrap();
    assert!(saw_pending.load(Ordering::Relaxed), "reader saw pending");
    assert!(reads.load(Ordering::Relaxed) > 0);
    assert!(base.needs_drain());
    assert!(doc.journal.has_pending());
    assert_eq!(doc.journal_pending_len(), total);

    drop(base);
    let mut doc_arc = doc;
    {
        let doc_mut = Arc::get_mut(&mut doc_arc).expect("exclusive after joins");
        let stats = ScriptDom::drain_document(doc_mut);
        assert_eq!(stats.ops, total);
        assert_eq!(stats.applied, total);
        assert!(!doc_mut.journal.has_pending());
        assert!(!doc_mut.script_title_pending.load(Ordering::Acquire));
    }
}

#[test]
fn w543a_concurrent_title_set_needs_drain() {
    let doc = Arc::new(parse_html("<html><body><p id='p1'>x</p></body></html>"));
    let base = ScriptDom::from_arc(doc);
    // Exclusive ownership only after all clones drop; here set_title/needs_drain
    // are &self and exercised concurrently from several threads.
    let stop = Arc::new(AtomicBool::new(false));
    let saw = Arc::new(AtomicBool::new(false));
    let reader = {
        let sd = base.clone();
        let stop = stop.clone();
        let saw = saw.clone();
        std::thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                if sd.needs_drain() {
                    saw.store(true, Ordering::Relaxed);
                }
            }
        })
    };
    let writers: Vec<_> = (0..4)
        .map(|t| {
            let sd = base.clone();
            std::thread::spawn(move || {
                for i in 0..2000usize {
                    sd.set_title(&format!("t{t}-{i}")).unwrap();
                    let _ = sd.title();
                    if i % 7 == 0 {
                        sd.document().clear_script_state();
                    }
                }
            })
        })
        .collect();
    for w in writers {
        w.join().unwrap();
    }
    stop.store(true, Ordering::Relaxed);
    reader.join().unwrap();
    assert!(saw.load(Ordering::Relaxed));
    // Hint must be true if title override exists, false if absent; never inverted.
    let hint = base.document().script_title_pending.load(Ordering::Acquire);
    let has_title = base
        .document()
        .script_title
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .is_some();
    assert_eq!(hint, has_title, "atomic hint matches title slot");
    assert_eq!(base.needs_drain(), has_title);
}
