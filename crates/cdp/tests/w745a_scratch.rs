//! KYVELIX-W745A — cdp-side per-world scratch teardown (floor work).
//!
//! W739A/W740A measured that two per-thread caches in cdp outlive every
//! closed world:
//!
//! * `native_dom::DOM_SCRATCH` — the reply buffer (`out`) grows to the
//!   largest reply the thread ever produced and the parsed-selector table
//!   keeps up to 128 owned keys, and neither was ever cleared;
//! * `vis_index::INDEX_CACHE` — a one-entry cache of the **last** built CSS
//!   visibility index (that page's sheets + parsed rules), never dropped.
//!
//! Both are now dropped when the last live page target closes. These tests
//! pin the observable contract: the hooks are safe on a thread that never
//! used the bridge, and the CSS index is reused within one page's lifetime
//! but rebuilt (a different `Arc`) after a teardown.

#[test]
fn w745a_dom_scratch_release_is_safe_without_prior_use() {
    // A thread that never touched the bridge must not panic on a release,
    // and repeated releases must be idempotent.
    cdp::native_dom::note_last_target_closed();
    cdp::native_dom::note_last_target_closed();
}

#[test]
fn w745a_vis_index_is_dropped_on_last_target_close() {
    let sheets = vec![
        ".hidden{display:none}".to_string(),
        ".shown{display:block}".to_string(),
    ];
    let first = cdp::vis_index::cached_index(&sheets);
    let again = cdp::vis_index::cached_index(&sheets);
    match (&first, &again) {
        (Some(a), Some(b)) => assert!(
            std::sync::Arc::ptr_eq(a, b),
            "the index must be reused within one page's lifetime"
        ),
        (None, None) => {}
        _ => panic!("cached_index must be stable for identical sheets"),
    }

    // The last target closed: the retained index must not be handed out again.
    cdp::vis_index::note_last_target_closed();
    let rebuilt = cdp::vis_index::cached_index(&sheets);
    match (&first, &rebuilt) {
        (Some(a), Some(b)) => assert!(
            !std::sync::Arc::ptr_eq(a, b),
            "the closed page's CSS index must not be reused after teardown"
        ),
        (None, None) => {}
        _ => panic!("cached_index must be stable across a release"),
    }
}
