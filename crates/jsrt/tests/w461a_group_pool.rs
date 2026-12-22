//! KYVELIX-W461A — group-pool least-loaded assignment + multi-world Eden GC
//! path (crates/jsrt only).
#![cfg(feature = "backend-jsc")]

use jsrt::backends::jsc::{group_live_counts, group_pool_len, live_context_count, JscRuntime};
use jsrt::engine::JsContextHandle;

#[test]
fn w461a_group_pool_least_loaded_and_multi_world_gc() {
    std::env::set_var("KYVELIX_JSC_GROUP_POOL", "4");
    std::env::set_var("KYVELIX_JSC_GC_FULL_EVERY", "16");
    std::env::set_var("KYVELIX_JSC_GC_CAP_SLACK_MB", "8");

    assert_eq!(group_pool_len(), 4, "pool size from env");

    // One runtime per tab (the cdp shape): 8 tabs spread 2 per group.
    let mut tabs: Vec<(JscRuntime, jsrt::backends::jsc::JscContext)> = Vec::new();
    for _ in 0..8 {
        let rt = JscRuntime::new();
        let ctx = rt.new_context_concrete().expect("ctx");
        tabs.push((rt, ctx));
    }
    let counts = group_live_counts();
    assert_eq!(counts.len(), 4);
    assert_eq!(counts.iter().sum::<usize>(), 8);
    assert!(
        counts.iter().max().unwrap() - counts.iter().min().unwrap() <= 1,
        "least-loaded assignment unbalanced: {counts:?}"
    );

    // Churn: drop half, create four more — still balanced.
    tabs.truncate(4);
    for _ in 0..4 {
        let rt = JscRuntime::new();
        let ctx = rt.new_context_concrete().expect("ctx");
        tabs.push((rt, ctx));
    }
    let counts = group_live_counts();
    assert_eq!(counts.iter().sum::<usize>(), 8);
    assert!(
        counts.iter().max().unwrap() - counts.iter().min().unwrap() <= 1,
        "least-loaded assignment unbalanced after churn: {counts:?}"
    );

    // Multi-world group: one runtime with 4 contexts takes the Eden GC path
    // on explicit gc() (no crash) and keeps live values intact.
    let rt = JscRuntime::new();
    let mut ctxs = Vec::new();
    for _ in 0..4 {
        ctxs.push(rt.new_context_concrete().expect("ctx"));
    }
    for (i, c) in ctxs.iter_mut().enumerate() {
        let out = c
            .eval(
                "(function(){let a=[];for(let j=0;j<2000;j++)a.push({j:j,s:'x'+j});\
                 globalThis.__keep=a;return a.length;})()",
                "w461a.js",
            )
            .expect("eval");
        assert_eq!(out.to_display_string(), "2000");
        c.gc();
        let out = c
            .eval("globalThis.__keep.length + ':' + globalThis.__keep[1999].s", "w461a-check.js")
            .expect("check");
        assert_eq!(out.to_display_string(), "2000:x1999", "ctx {i}");
    }

    // Teardown batching: close all worlds; live count returns to zero.
    drop(ctxs);
    drop(tabs);
    assert_eq!(live_context_count(), 0);
    assert_eq!(group_live_counts().iter().sum::<usize>(), 0);
}
