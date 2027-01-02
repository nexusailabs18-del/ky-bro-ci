//! C17 — the decision tree of `docs/js-backend-routing.md`, as assertions.
//!
//! One test per rule of `BackendSelector`'s ordered list (force → backend map →
//! workload profile → sticky/fallback → WASM/Node/Bun origins → code detectors
//! → heavy-JS hints → extraction-mode default → build default), plus the
//! "there is no no-JS backend" case. Every engine-specific expectation is
//! availability-gated, so the file passes on a build without the optional
//! features.

use jsrt::selector::{
    BackendKind, BackendMap, BackendMapRule, BackendSelector, ErrorKind, FallbackPolicy,
    SelectionHints, SelectionReason, SelectorConfig, SelectorConfigBuilder, WorkloadProfile,
    EXTRACTION_JSC_ENV, EXTRACTION_MODE_ENV,
};

struct EnvGuard {
    key: &'static str,
    prev: Option<std::ffi::OsString>,
}

impl EnvGuard {
    fn set(key: &'static str, value: Option<&str>) -> Self {
        let prev = std::env::var_os(key);
        match value {
            Some(v) => std::env::set_var(key, v),
            None => std::env::remove_var(key),
        }
        Self { key, prev }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        match &self.prev {
            Some(v) => std::env::set_var(self.key, v),
            None => std::env::remove_var(self.key),
        }
    }
}

fn map(rules: &[(&str, &str)]) -> BackendMap {
    BackendMap {
        rules: rules
            .iter()
            .map(|(pattern, backend)| BackendMapRule {
                pattern: pattern.to_string(),
                backend: BackendKind::from_str(backend).unwrap(),
            })
            .collect(),
    }
}

fn heavy_hints() -> SelectionHints {
    SelectionHints {
        script_count: 40,
        script_bytes: 400 * 1024,
        inline_js_bytes: 0,
        has_module: false,
        is_spa_shell: false,
    }
}

fn light_hints() -> SelectionHints {
    SelectionHints {
        script_count: 1,
        script_bytes: 512,
        ..SelectionHints::default()
    }
}

#[test]
fn c17_rule1_force_wins_over_everything() {
    let _off = EnvGuard::set(EXTRACTION_MODE_ENV, None);
    let selector = BackendSelector::new(
        SelectorConfigBuilder::new()
            .force_backend(BackendKind::Jsc)
            .wasm_heavy_origins(vec!["example.com".to_string()])
            .build(),
    )
    .unwrap();
    // Forced is explicit intent: recorded as-is, not availability-gated, and
    // it outranks the origin hints and the extraction-mode default.
    let d = selector.for_url_decision("https://example.com/app");
    assert_eq!(d.backend, BackendKind::Jsc);
    assert_eq!(d.reason, SelectionReason::Forced);
}

#[test]
fn c17_rule2_backend_map_beats_the_automatic_default() {
    let _off = EnvGuard::set(EXTRACTION_MODE_ENV, None);
    let selector =
        BackendSelector::new(SelectorConfigBuilder::new().backend_map(map(&[("*.example.com", "quickjs")])).build())
            .unwrap();
    let d = selector.for_url_decision("https://app.example.com/");
    // QuickJS is the always-built backend, so this rule is observable on
    // every build even when the build default is JSC.
    assert_eq!(d.backend, BackendKind::QuickJS);
    assert_eq!(d.reason, SelectionReason::BackendMap);
}

#[test]
fn c17_rule2_map_naming_an_uncompiled_backend_falls_through() {
    let _off = EnvGuard::set(EXTRACTION_MODE_ENV, None);
    let selector = BackendSelector::new(
        SelectorConfigBuilder::new()
            .backend_map(map(&[("*.example.com", "aot")]))
            .build(),
    )
    .unwrap();
    let d = selector.for_url_decision("https://app.example.com/");
    if selector.available(BackendKind::Aot) {
        assert_eq!(d.reason, SelectionReason::BackendMap);
    } else {
        // Warned once, then the decision falls through to the default.
        assert_ne!(d.reason, SelectionReason::BackendMap);
        assert_eq!(d.backend, selector.default_backend());
    }
}

#[test]
fn c17_rule3_speed_profile_routes_to_jsc() {
    let _off = EnvGuard::set(EXTRACTION_MODE_ENV, None);
    let selector = BackendSelector::new(
        SelectorConfigBuilder::new()
            .workload_profile(WorkloadProfile::Speed)
            .build(),
    )
    .unwrap();
    let d = selector.for_url_decision("https://example.com/");
    if selector.available(BackendKind::Jsc) {
        assert_eq!(d.backend, BackendKind::Jsc);
        assert_eq!(d.reason, SelectionReason::WorkloadProfile);
    } else {
        assert_eq!(d.backend, selector.default_backend());
    }
}

#[test]
fn c17_rule4_sticky_per_origin_record_is_reused() {
    let _on = EnvGuard::set(EXTRACTION_MODE_ENV, Some("1"));
    let _jsc = EnvGuard::set(EXTRACTION_JSC_ENV, None);
    let selector = BackendSelector::new(SelectorConfig::default()).unwrap();
    // Recording entry point: first decision is the extraction default…
    let (first, _engine) = selector.select_for_url("https://sticky.example.com/page");
    assert_eq!(first.backend, BackendKind::QuickJS);
    assert_eq!(first.reason, SelectionReason::ExtractionMode);
    // …and the next one for the same origin is served from the record.
    let second = selector.for_url_decision("https://sticky.example.com/other");
    assert_eq!(second.backend, BackendKind::QuickJS);
    assert_eq!(second.reason, SelectionReason::Sticky);
}

#[test]
fn c17_rule4_runtime_fallback_is_sticky() {
    let selector = BackendSelector::new(
        SelectorConfigBuilder::new()
            .fallback_policy(FallbackPolicy::QuickJsToV8)
            .build(),
    )
    .unwrap();
    match selector.record_failure_kind("https://fallback.example.com", ErrorKind::Oom) {
        Some((kind, _engine)) => {
            assert_eq!(kind, BackendKind::V8);
            assert_eq!(selector.for_url("https://fallback.example.com/"), BackendKind::V8);
        }
        None => assert!(!selector.available(BackendKind::V8)),
    }
}

#[test]
fn c17_rule5_wasm_heavy_origin_hint() {
    let _off = EnvGuard::set(EXTRACTION_MODE_ENV, None);
    let selector = BackendSelector::new(
        SelectorConfigBuilder::new()
            .wasm_heavy_origins(vec!["wasm.example.com".to_string()])
            .build(),
    )
    .unwrap();
    let d = selector.for_url_decision("https://wasm.example.com/");
    if selector.available(BackendKind::V8) {
        assert_eq!(d.backend, BackendKind::V8);
        assert_eq!(d.reason, SelectionReason::WasmHeavyOrigin);
    } else {
        assert_eq!(d.backend, selector.default_backend());
    }
}

#[test]
fn c17_rule6_node_api_origin_hint() {
    let _off = EnvGuard::set(EXTRACTION_MODE_ENV, None);
    let selector = BackendSelector::new(
        SelectorConfigBuilder::new()
            .node_api_origins(vec!["node.example.com".to_string()])
            .build(),
    )
    .unwrap();
    let d = selector.for_url_decision("https://node.example.com/");
    if selector.available(BackendKind::Node) {
        assert_eq!(d.backend, BackendKind::Node);
        assert_eq!(d.reason, SelectionReason::NodeApiOrigin);
    } else {
        assert_eq!(d.backend, selector.default_backend());
    }
}

#[test]
fn c17_rule6c_code_detector_is_opt_in() {
    let _off = EnvGuard::set(EXTRACTION_MODE_ENV, None);
    let code = "const m = new WebAssembly.Module(bytes);";
    let off = BackendSelector::new(SelectorConfig::default()).unwrap();
    assert_ne!(off.for_url_decision_with_code("https://code.example.com/", code).reason, SelectionReason::WasmDetected);

    let on = BackendSelector::new(SelectorConfigBuilder::new().detect_wasm(true).build()).unwrap();
    let d = on.for_url_decision_with_code("https://code.example.com/", code);
    if on.available(BackendKind::V8) {
        assert_eq!(d.backend, BackendKind::V8);
        assert_eq!(d.reason, SelectionReason::WasmDetected);
    } else {
        assert_eq!(d.backend, on.default_backend());
    }
}

#[test]
fn c17_rule6d_heavy_js_hints_route_to_jsc_light_hints_do_not() {
    let _off = EnvGuard::set(EXTRACTION_MODE_ENV, None);
    let selector = BackendSelector::new(SelectorConfig::default()).unwrap();
    let heavy = selector.for_url_decision_with_hints("https://spa.example.com/", &heavy_hints());
    let light = selector.for_url_decision_with_hints("https://doc.example.com/", &light_hints());
    assert_ne!(light.reason, SelectionReason::HeavyJs);
    if selector.available(BackendKind::Jsc) {
        assert_eq!(heavy.backend, BackendKind::Jsc);
        assert_eq!(heavy.reason, SelectionReason::HeavyJs);
    } else {
        assert_eq!(heavy.backend, selector.default_backend());
    }
}

#[test]
fn c17_rule7_extraction_mode_defaults_to_quickjs_and_jsc_is_opt_in() {
    let _on = EnvGuard::set(EXTRACTION_MODE_ENV, Some("1"));
    let _jsc = EnvGuard::set(EXTRACTION_JSC_ENV, None);
    let selector = BackendSelector::new(SelectorConfig::default()).unwrap();
    let d = selector.for_url_decision("https://example.org/");
    assert_eq!(d.backend, BackendKind::QuickJS);
    assert_eq!(d.reason, SelectionReason::ExtractionMode);

    // KYVELIX_EXTRACTION_JSC=1 only removes that shortcut: the build default
    // applies (JSC when compiled in).
    let _opt_in = EnvGuard::set(EXTRACTION_JSC_ENV, Some("1"));
    let d = selector.for_url_decision("https://example.org/");
    assert_eq!(d.backend, selector.default_backend());
    assert_eq!(d.reason, SelectionReason::Default);
}

#[test]
fn c17_there_is_no_no_js_backend() {
    // "no JS" is an execution state (tier-0 answer), not a routing outcome:
    // only the six concrete engines parse, and "auto"/"none" are not engines.
    assert!(BackendKind::from_str("none").is_none());
    assert!(BackendKind::from_str("auto").is_none());
    assert!(BackendKind::from_str("off").is_none());
    for name in ["quickjs", "jsc", "v8", "node", "bun", "aot"] {
        assert_eq!(BackendKind::from_str(name).unwrap().as_str(), name);
    }
}
