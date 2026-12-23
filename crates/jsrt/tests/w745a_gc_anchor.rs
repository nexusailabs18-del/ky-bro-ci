//! KYVELIX-W745A — per-group GC anchor (crates/jsrt, backend-jsc).
//!
//! Before W745A a world that closed while it was the group's last live
//! context made teardown create a throw-away `JSGlobalContextCreateInGroup`
//! context just to reach the VM for the synchronous collection, then release
//! it — one extra context-create/destroy pair per closed world. A bare JSC
//! embedding (bmalloc, no WebKit memory-pressure handler) keeps the heap
//! high-water of every context it has to build, so that pair is pure floor
//! cost.
//!
//! The anchor is created at most once per group, has an empty global object,
//! is never registered in `CONTEXTS` (so `live_context_count` stays honest)
//! and is released in `JscGroup::drop`.
#![cfg(feature = "backend-jsc")]

use jsrt::backends::jsc::{gc_anchor_count, group_pool_len, live_context_count, JscRuntime};
use jsrt::engine::JsContextHandle;

#[test]
fn w745a_gc_anchor_created_once_per_group_and_worlds_still_release() {
    std::env::set_var("KYVELIX_JSC_GROUP_POOL", "2");
    std::env::remove_var("KYVELIX_JSC_GC_ANCHOR");
    let groups = group_pool_len().max(1);
    let before = gc_anchor_count();

    // The cdp create/close shape: one runtime, one world at a time.
    let rt = JscRuntime::new();
    for cycle in 0..6 {
        let mut ctx = rt.new_context_concrete().expect("world context");
        let out = ctx
            .eval("(function(){let a=[];for(let i=0;i<500;i++)a.push({i:i});return a.length;})()", "w745a.js")
            .expect("eval");
        assert_eq!(out.to_display_string(), "500");
        drop(out);
        drop(ctx);
        assert_eq!(
            live_context_count(),
            0,
            "closed world must unregister from CONTEXTS at cycle {cycle}"
        );
    }

    let created = gc_anchor_count().saturating_sub(before);
    assert!(
        created <= groups,
        "created {created} GC anchors for {groups} group(s) — the anchor must be \
         per group, not per world"
    );

    // A second batch must reuse the anchors: no further context creation.
    let mid = gc_anchor_count();
    for _ in 0..6 {
        let ctx = rt.new_context_concrete().expect("world context");
        drop(ctx);
    }
    assert_eq!(
        gc_anchor_count(),
        mid,
        "the GC anchor must be created once per group and reused by later teardowns"
    );
    assert_eq!(live_context_count(), 0, "no world left registered");

    drop(rt);
    assert_eq!(live_context_count(), 0, "runtime drop leaves no CONTEXTS entries");
}

#[test]
fn w745a_gc_anchor_can_be_disabled() {
    // The kill switch restores the W461A throw-away-context path; nothing may
    // be created (and nothing may break) when it is off.
    std::env::set_var("KYVELIX_JSC_GC_ANCHOR", "0");
    let rt = JscRuntime::new();
    for _ in 0..3 {
        let ctx = rt.new_context_concrete().expect("world context");
        drop(ctx);
    }
    assert_eq!(live_context_count(), 0);
    drop(rt);
    // NOTE: `gc_anchor_enabled()` is memoized per process, so a run that
    // already created anchors keeps them; this test only asserts the path is
    // crash-free and releases its worlds.
    std::env::remove_var("KYVELIX_JSC_GC_ANCHOR");
}
