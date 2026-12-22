//! Workload-profile routing tests (`speed` vs `memory`) — KYVELIX-W281A.
//!
//! The user directive keeps BOTH engines but splits their roles:
//! QuickJS is the memory/scale backend (100-tab soak, perf gates, RSS
//! budgets); JSC is the **speed** backend. KYVELIX-W295A (user directive
//! 2026-12-11) additionally makes JSC the plain **default** engine whenever
//! `backend-jsc` is compiled in and working, with QuickJS as the
//! always-built fallback. These tests pin that routing contract through
//! the public `jsrt` API:
//!
//! 1. no preset (the default) → every decision is the plain build default
//!    (KYVELIX-W295A: JSC on a `backend-jsc` build, QuickJS otherwise),
//!    unchanged by the preset machinery;
//! 2. `speed` → the JSC engine when `backend-jsc` is compiled in and the
//!    linked system library works;
//! 3. `speed` without the feature → warn-once fall-through to the build
//!    default (never a decision the process cannot honour);
//! 4. `memory`/`scale` → QuickJS pinned, outranking the automatic origin
//!    hints;
//! 5. explicit config (`force_backend`, `--backend-map`) still outranks
//!    the preset.
//!
//! The JSC-specific assertions are feature-gated, so
//! `cargo test -p jsrt` (default features) and
//! `cargo test -p jsrt --features backend-jsc` both stay green.

// `engine.name()` is called on the `Arc<dyn JsEngine>` the selector hands
// out, which needs no trait import.
use jsrt::selector::{
    BackendKind, BackendMap, BackendMapRule, BackendSelector, SelectionReason, SelectorConfig,
    SelectorConfigBuilder, WorkloadProfile,
};

fn selector_for(profile: WorkloadProfile) -> BackendSelector {
    BackendSelector::new(SelectorConfigBuilder::new().workload_profile(profile).build()).unwrap()
}

fn map(rules: &[(&str, &str)]) -> BackendMap {
    BackendMap {
        rules: rules
            .iter()
            .map(|(p, b)| BackendMapRule {
                pattern: p.to_string(),
                backend: BackendKind::from_str(b).unwrap(),
            })
            .collect(),
    }
}

// -------------------------------------------------------------------
// 1. The preset itself: names, aliases, routing map.
// -------------------------------------------------------------------

#[test]
fn w281a_profile_names_aliases_and_routing_map() {
    assert_eq!(WorkloadProfile::Memory.as_str(), "memory");
    assert_eq!(WorkloadProfile::Speed.as_str(), "speed");
    assert_eq!(WorkloadProfile::default(), WorkloadProfile::Memory);
    // "scale" is the documented alias of the memory profile.
    assert_eq!(
        WorkloadProfile::from_str("scale"),
        Some(WorkloadProfile::Memory)
    );
    assert_eq!(
        WorkloadProfile::from_str("memory"),
        Some(WorkloadProfile::Memory)
    );
    assert_eq!(
        WorkloadProfile::from_str("SPEED"),
        Some(WorkloadProfile::Speed)
    );
    assert_eq!(WorkloadProfile::from_str("v8"), None);
    // The routing map: speed → jsc, memory/scale → quickjs.
    assert_eq!(
        WorkloadProfile::Memory.preferred_backend(),
        BackendKind::QuickJS
    );
    assert_eq!(
        WorkloadProfile::Speed.preferred_backend(),
        BackendKind::Jsc
    );
}

#[test]
fn w281a_no_preset_leaves_the_default_untouched() {
    // The default config carries no preset: the decision is the plain
    // build default with reason Default (KYVELIX-W295A: JSC on a
    // `backend-jsc` build, QuickJS otherwise).
    let selector = BackendSelector::new(SelectorConfig::default()).unwrap();
    let decision = selector.for_url_decision("https://example.com/");
    assert_eq!(decision.backend, selector.default_backend());
    assert_eq!(decision.reason, SelectionReason::Default);
}

// -------------------------------------------------------------------
// 2. `speed` → the JSC engine (feature-gated).
// -------------------------------------------------------------------

#[cfg(feature = "backend-jsc")]
#[test]
fn w281a_speed_profile_routes_to_the_jsc_engine() {
    let selector = selector_for(WorkloadProfile::Speed);
    assert!(selector.available(BackendKind::Jsc));
    let (decision, engine) = selector.select_for_url("https://speed.test/app");
    assert_eq!(decision.backend, BackendKind::Jsc);
    assert_eq!(decision.reason, SelectionReason::WorkloadProfile);
    // The routing is real: the handed-out engine is the JSC engine.
    assert_eq!(engine.name(), "jsc");
}

#[cfg(not(feature = "backend-jsc"))]
#[test]
fn w281a_speed_profile_without_the_feature_stays_on_quickjs() {
    // Availability-gated like every automatic override: without the
    // feature the decision falls through to the QuickJS default.
    let selector = selector_for(WorkloadProfile::Speed);
    assert!(!selector.available(BackendKind::Jsc));
    let decision = selector.for_url_decision("https://speed.test/app");
    assert_eq!(decision.backend, BackendKind::QuickJS);
    assert_eq!(decision.reason, SelectionReason::Default);
}

// -------------------------------------------------------------------
// 3. `memory`/`scale` → QuickJS pinned, outranking the automatic hints.
// -------------------------------------------------------------------

#[test]
fn w281a_memory_profile_pins_quickjs_over_the_wasm_hint() {
    let config = SelectorConfigBuilder::new()
        .workload_profile(WorkloadProfile::Memory)
        .wasm_heavy_origins(vec!["wasm-site.com".to_string()])
        .build();
    let selector = BackendSelector::new(config).unwrap();
    let decision = selector.for_url_decision("https://wasm-site.com/app");
    assert_eq!(decision.backend, BackendKind::QuickJS);
    assert_eq!(decision.reason, SelectionReason::WorkloadProfile);
}

#[cfg(feature = "backend-jsc")]
#[test]
fn w281a_speed_profile_outranks_the_wasm_hint() {
    // speed → jsc even for a WASM-heavy origin: the preset pins the
    // engine for the workload.
    let config = SelectorConfigBuilder::new()
        .workload_profile(WorkloadProfile::Speed)
        .wasm_heavy_origins(vec!["wasm-site.com".to_string()])
        .build();
    let selector = BackendSelector::new(config).unwrap();
    let decision = selector.for_url_decision("https://wasm-site.com/app");
    assert_eq!(decision.backend, BackendKind::Jsc);
    assert_eq!(decision.reason, SelectionReason::WorkloadProfile);
}

// -------------------------------------------------------------------
// 3b. The documented backend-map example (docs/backend-map.example.json)
// stays loadable and shows the speed → jsc routing.
// -------------------------------------------------------------------

#[test]
fn w281a_documented_backend_map_example_routes_jsc() {
    // The repo-root docs example is the documented form of the same
    // split (speed-critical origins → jsc; everything else → quickjs).
    // Skipped when the file is absent (out-of-tree checkouts).
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../docs/backend-map.example.json");
    let Ok(text) = std::fs::read_to_string(&path) else {
        return;
    };
    // The `_comment` documentation key must not break parsing.
    let map = BackendMap::from_json_str(&text).expect("documented example must parse");
    assert_eq!(
        map.resolve("https://x.speed-critical.test/"),
        Some(BackendKind::Jsc)
    );
    // The default stays quickjs everywhere else.
    assert_eq!(
        map.resolve("https://example.com/"),
        Some(BackendKind::QuickJS)
    );
}

// -------------------------------------------------------------------
// 4. Explicit config still outranks the preset.
// -------------------------------------------------------------------

#[test]
fn w281a_force_backend_outranks_the_preset() {
    let config = SelectorConfigBuilder::new()
        .workload_profile(WorkloadProfile::Speed)
        .force_backend(BackendKind::QuickJS)
        .build();
    let selector = BackendSelector::new(config).unwrap();
    let decision = selector.for_url_decision("https://speed.test/app");
    assert_eq!(decision.backend, BackendKind::QuickJS);
    assert_eq!(decision.reason, SelectionReason::Forced);
}

#[test]
fn w281a_backend_map_outranks_the_preset() {
    let config = SelectorConfigBuilder::new()
        .workload_profile(WorkloadProfile::Speed)
        .backend_map(map(&[("*.mapped.test", "quickjs")]))
        .build();
    let selector = BackendSelector::new(config).unwrap();
    // The per-origin map wins for a matching origin…
    let decision = selector.for_url_decision("https://a.mapped.test/");
    assert_eq!(decision.backend, BackendKind::QuickJS);
    assert_eq!(decision.reason, SelectionReason::BackendMap);
    // …and a non-matching origin takes the preset.
    let other = selector.for_url_decision("https://elsewhere.test/");
    if selector.available(BackendKind::Jsc) {
        assert_eq!(other.backend, BackendKind::Jsc);
        assert_eq!(other.reason, SelectionReason::WorkloadProfile);
    } else {
        assert_eq!(other.backend, BackendKind::QuickJS);
    }
}