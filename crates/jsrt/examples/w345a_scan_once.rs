//! KYVELIX-W345A — scan-once timing for the lazy-prelude verdict memo.
//!
//! W344A §2.3 measured the W334A lazy path at **87–101 ms per world** on
//! the real 4.05 MB dom prelude: three full scans (extract assignments /
//! build the helper body / collect every identifier in it) followed by a
//! 89/89 "not lazy-able" rejection, then the caller's eager fallback — the
//! scan cost is paid and thrown away on every single world. W345A memoizes
//! the verdict (and the parse) per prelude source hash, so the scan runs
//! once per process.
//!
//! This example measures the same sequence CDP's main-world creation runs
//! (`split_lazy_assignments` + `install_lazy_globals_from_source`, the
//! reject → eager-fallback path) with a synthetic prelude that mirrors the
//! real one's shape — 89 `globalThis.X =` assignments over ~4 MB whose
//! helper body reads the globals it defers:
//!
//! * **phase A (before)** — one *unique* source per world, so the memo can
//!   never hit: exactly the pre-W345A per-world behavior;
//! * **phase B (after)** — the same `'static` source for every world: one
//!   scan, then hash-only worlds.
//!
//! Run:
//!   cargo run --release -p jsrt --features backend-jsc --example w345a_scan_once
//!   KYVELIX_W345A_WORLDS=12 KYVELIX_W345A_KB=4054 cargo run --release \
//!     -p jsrt --features backend-jsc --example w345a_scan_once

/// The timing harness drives the JSC installer's reject path; without
/// `backend-jsc` there is no JSC installer to drive, so the example
/// explains itself instead of failing to build.
#[cfg(not(feature = "backend-jsc"))]
fn main() {
    eprintln!(
        "w345a_scan_once: needs --features backend-jsc \
         (it measures the JSC lazy-prelude install path)"
    );
}

#[cfg(feature = "backend-jsc")]
use std::time::Instant;

#[cfg(feature = "backend-jsc")]
use jsrt::backends::jsc::{JscContext, JscEngine, JscRuntime};
#[cfg(feature = "backend-jsc")]
use jsrt::engine::JsEngine;

/// A concrete JSC context with the Web API registry installed (the CDP
/// call order).
#[cfg(feature = "backend-jsc")]
fn mk() -> JscContext {
    let engine = JscEngine::new().expect("JscEngine::new");
    let mut ctx = JscRuntime::new()
        .new_context_concrete()
        .expect("new_context_concrete");
    engine.create_web_api_registry().register_all(&mut ctx);
    ctx
}

/// One big initializer body for a `globalThis.X = …` assignment — the
/// shape the dom prelude uses (helpers, classes, object literals),
/// padded with a benign expression to the requested byte size.
fn initializer_body(i: usize, pad_bytes: usize) -> String {
    let mut s = String::with_capacity(pad_bytes + 256);
    s.push_str(&format!(
        "(function __kyG{i}() {{ let acc = 0; \
         for (let j = 0; j < 32; j++) {{ acc += (j * {i}) ^ (j + {i}); }} \
         const lit = {{ a{i}: {i}, b{i}: 'v{i}', re{i}: /x+{i}/g }}; \
         return [acc, lit, '{i}-{i}-{i}']; }})()"
    ));
    // Pad with a string expression so the total size matches the target.
    if pad_bytes > 64 {
        s.push_str(" + (");
        s.push('"');
        let body = "p".repeat(pad_bytes.saturating_sub(64));
        s.push_str(&body);
        s.push('"');
        s.push(')');
    }
    s
}

/// The real dom prelude's shape: helpers, exactly `globals` ×
/// `globalThis.Gn = <initializer>` (each ~`target/globals` bytes), then a
/// trailing **plain statement** that reads the deferred globals — that
/// read is what makes it reject as "not lazy-able" (89/89 referenced on
/// the real prelude).
fn synthetic_prelude(tag: &str, globals: usize, target_bytes: usize) -> String {
    let mut out = String::with_capacity(target_bytes + 8192);
    out.push_str("/* kyvelix-w345a synthetic dom-prelude shape ");
    out.push_str(tag);
    out.push_str(" */\n");
    out.push_str("var __kyvelixBase = 1;\n");
    out.push_str("function __kyvelixHelper(a, b) { return (a || 0) + (b || 0); }\n");
    let per = target_bytes / globals.max(1);
    let names: Vec<String> = (0..globals).map(|i| format!("__kyG{i}")).collect();
    for (i, name) in names.iter().enumerate() {
        out.push_str(&format!("globalThis.{name} = {};\n", initializer_body(i, per)));
    }
    // The trailing read — a statement, not an assignment, so it stays in
    // the helper body and the referenced-names check rejects the source.
    out.push_str("void [");
    for (i, name) in names.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str(name);
    }
    out.push_str("];\n");
    out
}

fn median(v: &[f64]) -> f64 {
    let mut s = v.to_vec();
    s.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    s[s.len() / 2]
}

/// One main-world creation attempt exactly as CDP runs it: the split (the
/// eager half is a free no-op; the assignments half is what W334A ran per
/// world) followed by the lazy install, which rejects and hands the world
/// back to the eager fallback. Returns (ms, reject error head).
#[cfg(feature = "backend-jsc")]
fn world_attempt(src: &str) -> (f64, String) {
    let mut ctx = mk();
    let t = Instant::now();
    let (_eager, _assignments) = jsrt::split_lazy_assignments(src);
    let err = ctx
        .install_lazy_globals_from_source(src)
        .expect_err("this shape is not lazy-able — the eager fallback follows");
    (t.elapsed().as_secs_f64() * 1000.0, err)
}

#[cfg(feature = "backend-jsc")]
fn main() {
    let worlds: usize = std::env::var("KYVELIX_W345A_WORLDS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(8);
    let kb: usize = std::env::var("KYVELIX_W345A_KB")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(4054);
    let src = synthetic_prelude("stable", 89, kb * 1024);
    let assignments = jsrt::extract_lazy_assignments(&src);
    println!(
        "# w345a_scan_once: source={} B assignments={} eligible={} worlds={worlds}",
        src.len(),
        assignments.len(),
        jsrt::lazy_prelude_eligible(&src),
    );
    assert_eq!(assignments.len(), 89, "the dom prelude's 89 globals");
    assert!(
        !jsrt::lazy_prelude_eligible(&src),
        "the dom prelude shape rejects (body reads the globals it defers)"
    );

    // Phase A — BEFORE: W334A's per-world sequence, walked once per call
    // with a fresh source each time so the memo cannot collapse it
    // (the real pre-W345A code walked the same prelude four times per
    // world: cdp's `split_lazy_assignments`, then the installer's
    // `extract_lazy_assignments` + `lazy_prelude_body` +
    // `lazy_names_referenced_by_body`, before rejecting 89/89 and letting
    // the caller fall back to the eager install).
    let mut before: Vec<f64> = Vec::with_capacity(worlds);
    for w in 0..worlds {
        let u_split = format!("{src}\n// w345a-before-{w}-split\n");
        let u_extract = format!("{src}\n// w345a-before-{w}-extract\n");
        let u_body = format!("{src}\n// w345a-before-{w}-body\n");
        let mut ctx = mk();
        let t = Instant::now();
        // Walk 1 — cdp dispatch.rs:7034 `split_lazy_assignments`.
        let (_eager, _assignments) = jsrt::split_lazy_assignments(&u_split);
        // Walks 2–4 — the old installer body: extract, body, referenced.
        let assignments = jsrt::extract_lazy_assignments(&u_extract);
        let body = jsrt::lazy_prelude_body(&u_body);
        let referenced = jsrt::lazy_names_referenced_by_body(&body, &assignments);
        assert!(!referenced.is_empty(), "the dom-prelude shape references 89/89");
        let err = ctx
            .install_lazy_globals_from_source(&u_extract)
            .expect_err("not lazy-able — the eager fallback follows");
        assert!(err.contains("not lazy-able"), "{err}");
        before.push(t.elapsed().as_secs_f64() * 1000.0);
        println!("  before world {w}: {:.2} ms (4 scans + reject)", before[w]);
    }

    // Phase B — AFTER: the same source for every world — the scan runs
    // once (process-wide), then each world pays one hash + memo hit.
    let mut after: Vec<f64> = Vec::with_capacity(worlds);
    for w in 0..worlds {
        let (ms, err) = world_attempt(&src);
        assert!(err.contains("not lazy-able"), "same rejection: {err}");
        after.push(ms);
        println!("  after  world {w}: {ms:.2} ms (shared source)");
    }

    // The per-world cost of the memo key itself on this source.
    let mut hash_ms = Vec::new();
    for _ in 0..20 {
        let t = Instant::now();
        std::hint::black_box(jsrt::prelude_source_hash(&src));
        hash_ms.push(t.elapsed().as_secs_f64() * 1000.0);
    }

    // The one process-wide scan cost (memo miss on a fresh hash).
    let fresh = synthetic_prelude("fresh", 89, kb * 1024);
    let t = Instant::now();
    let scan = jsrt::lazy_prelude_scan(&fresh);
    let cold_ms = t.elapsed().as_secs_f64() * 1000.0;

    println!(
        "# RESULT split+install per world: before median={:.2} ms (min {:.2}) | after median={:.2} ms (min {:.2}) | memo-key hash median={:.3} ms",
        median(&before),
        before.iter().copied().fold(f64::INFINITY, f64::min),
        median(&after),
        after.iter().copied().fold(f64::INFINITY, f64::min),
        median(&hash_ms),
    );
    println!(
        "# RESULT one-time scan (memo miss): {cold_ms:.2} ms → {} assignments, reject={}",
        scan.assignments.len(),
        scan.reject_reason.is_some(),
    );
}