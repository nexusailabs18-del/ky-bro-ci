//! KYVELIX-W728A — auto engine selection for JS-heavy pages.
//!
//! End-to-end decision matrix for the public hint-aware selector API that the
//! CDP commit hook will call (`select_for_url_with_hints` /
//! `for_url_decision_with_hints`). Kept to a single `#[test]` so the env
//! mutations (`KYVELIX_EXTRACTION_MODE`, `KYVELIX_HEAVY_JS*`) cannot race
//! another test in the same binary.

use jsrt::selector::{
    BackendKind, BackendSelector, HeavyJsThresholds, SelectionHints, SelectionReason, SelectorConfig,
    SelectorConfigBuilder, EXTRACTION_MODE_ENV, HEAVY_JS_BYTES_ENV, HEAVY_JS_ENV,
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

fn heavy() -> SelectionHints {
    SelectionHints {
        script_count: 64,
        script_bytes: 1_200 * 1024,
        inline_js_bytes: 400 * 1024,
        has_module: true,
        is_spa_shell: false,
    }
}

fn light() -> SelectionHints {
    SelectionHints {
        script_count: 2,
        script_bytes: 8 * 1024,
        inline_js_bytes: 4 * 1024,
        has_module: false,
        is_spa_shell: false,
    }
}

fn medium() -> SelectionHints {
    // 25 KiB over a single script — under default (200 KiB / 20) but heavy
    // once KYVELIX_HEAVY_JS_BYTES is lowered.
    SelectionHints {
        script_count: 1,
        script_bytes: 25 * 1024,
        inline_js_bytes: 0,
        has_module: false,
        is_spa_shell: false,
    }
}

#[test]
fn w728a_heavy_js_decision_matrix() {
    let _m = EnvGuard::set(EXTRACTION_MODE_ENV, None);
    let _b = EnvGuard::set(HEAVY_JS_BYTES_ENV, None);
    let _h = EnvGuard::set(HEAVY_JS_ENV, None);

    // --- default (non-extraction) build -----------------------------------
    let sel = BackendSelector::new(SelectorConfig::default()).unwrap();
    let jsc = sel.available(BackendKind::Jsc);
    let heavy_target = if jsc { BackendKind::Jsc } else { BackendKind::QuickJS };
    let default = sel.default_backend();

    // Light → default.
    let d = sel.for_url_decision_with_hints("https://example.com/", &light());
    assert_eq!(d.backend, default);
    assert_ne!(d.reason, SelectionReason::HeavyJs);

    // Heavy → JSC when the backend is available, reason HeavyJs.
    let d = sel.for_url_decision_with_hints("https://react.dev/", &heavy());
    assert_eq!(d.backend, heavy_target);
    if jsc {
        assert_eq!(d.reason, SelectionReason::HeavyJs);
        let (dec, engine) = sel.select_for_url_with_hints("https://react.dev/", &heavy());
        assert_eq!(dec.backend, BackendKind::Jsc);
        assert_eq!(engine.name(), "jsc");
    }

    // Explicit --js-backend wins over the heavy hint.
    let forced = BackendSelector::new(
        SelectorConfigBuilder::new()
            .force_backend(BackendKind::QuickJS)
            .build(),
    )
    .unwrap();
    let d = forced.for_url_decision_with_hints("https://react.dev/", &heavy());
    assert_eq!(d.backend, BackendKind::QuickJS);
    assert_eq!(d.reason, SelectionReason::Forced);

    // --- extraction mode: light stays lean QuickJS, heavy auto-escalates ---
    let _on = EnvGuard::set(EXTRACTION_MODE_ENV, Some("1"));
    let sel = BackendSelector::new(SelectorConfig::default()).unwrap();
    let d = sel.for_url_decision_with_hints("https://example.com/", &light());
    assert_eq!(d.backend, BackendKind::QuickJS);
    assert_eq!(d.reason, SelectionReason::ExtractionMode);

    let d = sel.for_url_decision_with_hints("https://usa.gov/", &heavy());
    assert_eq!(d.backend, heavy_target);
    if jsc {
        assert_eq!(d.reason, SelectionReason::HeavyJs);
    }

    // --- env threshold override: a medium doc becomes heavy ---------------
    let _bytes = EnvGuard::set(HEAVY_JS_BYTES_ENV, Some("16384"));
    let sel = BackendSelector::new(SelectorConfig::default()).unwrap();
    assert_eq!(sel.heavy_js_thresholds().min_script_bytes, 16 * 1024);
    let d = sel.for_url_decision_with_hints("https://mid.test/", &medium());
    assert_eq!(d.backend, heavy_target);
    if jsc {
        assert_eq!(d.reason, SelectionReason::HeavyJs);
    }
    drop(_bytes);

    // --- env master switch off: heavy never escalates ---------------------
    let _off = EnvGuard::set(HEAVY_JS_ENV, Some("0"));
    let sel = BackendSelector::new(SelectorConfig::default()).unwrap();
    assert!(!sel.heavy_js_thresholds().enabled);
    let d = sel.for_url_decision_with_hints("https://react.dev/", &heavy());
    assert_eq!(d.backend, BackendKind::QuickJS); // extraction-mode default
    assert_eq!(d.reason, SelectionReason::ExtractionMode);
    drop(_off);

    // Default thresholds are the documented W726A envelope.
    let t = HeavyJsThresholds::default();
    assert_eq!(t.min_script_bytes, 200 * 1024);
    assert_eq!(t.min_script_count, 20);
    assert!(t.enabled);
}
