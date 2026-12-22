//! `backend-v8` gate-behavior tests (feature-gated) — KYVELIX-W255A.
//!
//! The `backend-v8` feature compiles the V8 backend **skeleton**: the real
//! `v8` crate is not linked (heavy build), so the engine constructs but
//! reports "not initialized". These tests pin the contract that makes that
//! safe:
//!
//! 1. the skeleton engine fails cleanly (typed `JsError`, never a panic),
//! 2. the selector's availability gate (W251A) reports V8 unavailable,
//! 3. every automatic V8 override (WASM-heavy origins, WASM code
//!    detection, `--backend-map` rules, QuickJS→V8 runtime fallback)
//!    falls back to QuickJS, and
//! 4. an explicit `force_backend = v8` still hands out a *working*
//!    QuickJS engine instead of panicking on the request path.
//!
//! The whole file is compiled out unless `backend-v8` is enabled, so
//! `cargo test -p jsrt` (default features) never builds or runs it.
//!
//! When the real `v8` crate lands (`backend-v8 = ["dep:v8"]` +
//! `V8Engine::new()` initializing the native platform), the assertions
//! marked `SKELETON:` below flip — they are the exact gate the real
//! backend must satisfy in reverse.

#![cfg(feature = "backend-v8")]

use jsrt::backends::v8::V8Engine;
use jsrt::engine::{EngineFeature, JsEngine, JsError, RuntimeOptions};
use jsrt::selector::{
    BackendKind, BackendMap, BackendMapRule, BackendSelector, ErrorKind, FallbackPolicy,
    SelectionReason, SelectorConfigBuilder,
};

// -------------------------------------------------------------------
// 1. The skeleton engine itself: constructs, reports not-initialized,
//    fails cleanly.
// -------------------------------------------------------------------

#[test]
fn w255a_skeleton_engine_reports_not_initialized() {
    // Constructs (the feature is compiled in)...
    let engine = V8Engine::new().expect("skeleton engine constructs");
    // ...but the native V8 platform is not initialized.
    assert!(
        !engine.is_initialized(),
        "SKELETON: V8 must report not initialized"
    );
    assert!(
        V8Engine::unavailable_reason().contains("not initialized"),
        "reason must say why: {}",
        V8Engine::unavailable_reason()
    );

    // Identity + capability table carry over unchanged.
    assert_eq!(engine.name(), "v8");
    assert!(engine.supports(EngineFeature::Wasm));
    assert!(engine.supports(EngineFeature::Inspector));
    assert!(!engine.supports(EngineFeature::NodeApi));

    // Every runtime request fails with a typed error, never a panic.
    let err = match engine.new_runtime(RuntimeOptions::default()) {
        Err(e) => e,
        Ok(_) => panic!("new_runtime must fail without the native V8 platform"),
    };
    match &err {
        JsError::Engine(msg) => assert!(msg.contains("not initialized"), "got: {msg}"),
        other => panic!("expected JsError::Engine, got {other:?}"),
    }
}

#[test]
fn w255a_skeleton_event_loop_fires_timers() {
    // The stub event loop is self-contained: a due timer fires on pump.
    let engine = V8Engine::new().expect("skeleton engine constructs");
    let mut event_loop = engine.create_event_loop();
    event_loop.schedule_timer(std::time::Duration::ZERO, Box::new(|| {}));
    assert!(event_loop.pump(), "a due timer must fire");
    assert!(!event_loop.pump(), "nothing left to fire");
}

#[test]
fn w255a_skeleton_web_api_registry_is_engine_agnostic() {
    let engine = V8Engine::new().expect("skeleton engine constructs");
    let registry = engine.create_web_api_registry();
    assert!(registry.api_names().contains(&"console"));
    assert!(registry.api_names().contains(&"timers"));
}

// -------------------------------------------------------------------
// 2. The selector availability gate (W251A): V8 is unavailable.
// -------------------------------------------------------------------

#[test]
fn w255a_selector_gate_v8_unavailable() {
    let selector = BackendSelector::new(SelectorConfigBuilder::new().build()).expect("selector");
    assert!(selector.available(BackendKind::QuickJS));
    // SKELETON: compiled in but not initialized → unavailable.
    assert!(
        !selector.available(BackendKind::V8),
        "the gate must report the uninitialized V8 backend as unavailable"
    );
}

#[test]
fn w255a_wasm_heavy_origin_falls_back_to_quickjs() {
    let config = SelectorConfigBuilder::new()
        .wasm_heavy_origins(vec!["wasm-site.com".to_string()])
        .build();
    let selector = BackendSelector::new(config).expect("selector");

    let (decision, engine) = selector.select_for_url("https://wasm-site.com/app.js");
    assert_eq!(decision.backend, BackendKind::QuickJS);
    assert_eq!(decision.reason, SelectionReason::Default);
    // The handed-out engine is a working QuickJS engine, not the skeleton.
    assert_eq!(engine.name(), "quickjs");
    assert_eq!(
        selector.for_url("https://wasm-site.com/"),
        BackendKind::QuickJS
    );
}

#[test]
fn w255a_code_detection_cannot_select_unavailable_v8() {
    let config = SelectorConfigBuilder::new().detect_wasm(true).build();
    let selector = BackendSelector::new(config).expect("selector");

    let (decision, engine) = selector.select_for_url_with_code(
        "https://plain.example.com/",
        "WebAssembly.instantiate(bytes);",
    );
    assert_eq!(decision.backend, BackendKind::QuickJS);
    assert_eq!(decision.reason, SelectionReason::Default);
    assert_eq!(engine.name(), "quickjs");
}

#[test]
fn w255a_backend_map_v8_rule_falls_back_to_default() {
    let config = SelectorConfigBuilder::new()
        .backend_map(BackendMap {
            rules: vec![BackendMapRule {
                pattern: "https://wasm.example.com".to_string(),
                backend: BackendKind::V8,
            }],
        })
        .build();
    let selector = BackendSelector::new(config).expect("selector");

    let (decision, engine) = selector.select_for_url("https://wasm.example.com/page");
    assert_eq!(decision.backend, BackendKind::QuickJS);
    assert_eq!(decision.reason, SelectionReason::Default);
    assert_eq!(engine.name(), "quickjs");
}

#[test]
fn w255a_fallback_policy_has_no_target_without_v8() {
    let config = SelectorConfigBuilder::new()
        .fallback_policy(FallbackPolicy::QuickJsToV8)
        .build();
    let selector = BackendSelector::new(config).expect("selector");

    let decision = selector.for_url_decision("https://example.com/");
    assert_eq!(decision.backend, BackendKind::QuickJS);
    // SKELETON: the QuickJS→V8 runtime fallback has no available target.
    assert_eq!(decision.fallback_backend, None);
    assert!(
        selector
            .fallback_decision("https://example.com/", ErrorKind::Deadline)
            .is_none(),
        "no fallback target while V8 is unavailable"
    );
}

// -------------------------------------------------------------------
// 3. Explicit force_backend: the decision is recorded, the engine is safe.
// -------------------------------------------------------------------

#[test]
fn w255a_forced_v8_decision_hands_out_working_engine() {
    let config = SelectorConfigBuilder::new()
        .force_backend(BackendKind::V8)
        .build();
    let selector = BackendSelector::new(config).expect("selector");

    let (decision, engine) = selector.select_for_url("https://example.com/");
    // Explicit user intent is recorded as-is (W251A: force is not gated)...
    assert_eq!(decision.backend, BackendKind::V8);
    assert_eq!(decision.reason, SelectionReason::Forced);
    // ...but the engine handed out is a working QuickJS engine — no panic,
    // no skeleton runtime that cannot eval.
    assert_eq!(engine.name(), "quickjs");
    let rt = engine
        .new_runtime(RuntimeOptions::default())
        .expect("quickjs runtime");
    let mut ctx = rt.new_context().expect("quickjs context");
    let out = ctx.eval("1 + 1", "probe.js").expect("eval");
    assert_eq!(out.to_json(), serde_json::json!(2));

    // Stickiness records the forced decision (existing W251A behavior).
    assert_eq!(selector.for_url("https://example.com/"), BackendKind::V8);
}
