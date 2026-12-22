//! KYVELIX-W408A — extraction/scraping mode defaults to QuickJS.
//!
//! Verifies the selector's default decision under `KYVELIX_EXTRACTION_MODE`
//! while explicit overrides (`--js-backend` force, backend map, workload
//! profile, `KYVELIX_EXTRACTION_JSC=1`) and the non-extraction build default
//! stay intact.

use jsrt::selector::{
    BackendKind, BackendMap, BackendMapRule, BackendSelector, SelectionReason, SelectorConfig,
    SelectorConfigBuilder, WorkloadProfile, EXTRACTION_JSC_ENV, EXTRACTION_MODE_ENV,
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

fn jsc_expected() -> BackendKind {
    if cfg!(feature = "backend-jsc") {
        BackendKind::Jsc
    } else {
        BackendKind::QuickJS
    }
}

#[test]
fn w408a_extraction_mode_defaults_to_quickjs_and_keeps_overrides() {
    // Non-extraction baseline: unchanged build default (JSC with backend-jsc).
    let _off = EnvGuard::set(EXTRACTION_MODE_ENV, None);
    let _jsc = EnvGuard::set(EXTRACTION_JSC_ENV, None);
    let selector = BackendSelector::new(SelectorConfig::default()).unwrap();
    let d = selector.for_url_decision("https://example.com/");
    assert_eq!(d.backend, jsc_expected());
    assert_eq!(d.reason, SelectionReason::Default);
    assert_eq!(selector.default_backend(), jsc_expected());

    // Extraction mode on: plain default is QuickJS with reason ExtractionMode.
    let _on = EnvGuard::set(EXTRACTION_MODE_ENV, Some("1"));
    let d = selector.for_url_decision("https://example.com/");
    assert_eq!(d.backend, BackendKind::QuickJS);
    assert_eq!(d.reason, SelectionReason::ExtractionMode);
    // The build default itself is unchanged.
    assert_eq!(selector.default_backend(), jsc_expected());

    // Explicit force_backend (--js-backend jsc) still wins.
    let forced = BackendSelector::new(
        SelectorConfigBuilder::new()
            .force_backend(BackendKind::Jsc)
            .build(),
    )
    .unwrap();
    let d = forced.for_url_decision("https://example.com/");
    assert_eq!(d.backend, BackendKind::Jsc);
    assert_eq!(d.reason, SelectionReason::Forced);

    // Backend-map jsc rule still wins (availability-gated: only when the
    // backend-jsc feature is compiled in).
    #[cfg(feature = "backend-jsc")]
    {
        let mapped = BackendSelector::new(
            SelectorConfigBuilder::new()
                .backend_map(map(&[("*.jsc.test", "jsc")]))
                .build(),
        )
        .unwrap();
        let d = mapped.for_url_decision("https://x.jsc.test/");
        assert_eq!(d.backend, BackendKind::Jsc);
        assert_eq!(d.reason, SelectionReason::BackendMap);

        // Workload profile speed still wins.
        let speed = BackendSelector::new(
            SelectorConfigBuilder::new()
                .workload_profile(WorkloadProfile::Speed)
                .build(),
        )
        .unwrap();
        let d = speed.for_url_decision("https://example.com/");
        assert_eq!(d.backend, BackendKind::Jsc);
        assert_eq!(d.reason, SelectionReason::WorkloadProfile);
    }
    #[cfg(not(feature = "backend-jsc"))]
    {
        // Without the feature a jsc hint is unavailable and falls through
        // to the extraction default rather than naming an engine that
        // cannot run.
        let mapped = BackendSelector::new(
            SelectorConfigBuilder::new()
                .backend_map(map(&[("*.jsc.test", "jsc")]))
                .build(),
        )
        .unwrap();
        let d = mapped.for_url_decision("https://x.jsc.test/");
        assert_eq!(d.backend, BackendKind::QuickJS);
    }

    // Env opt-in restores the build default inside extraction mode.
    let _opt = EnvGuard::set(EXTRACTION_JSC_ENV, Some("1"));
    let d = selector.for_url_decision("https://example.com/");
    assert_eq!(d.backend, jsc_expected());
    assert_eq!(d.reason, SelectionReason::Default);

    // "0" / "false" disable extraction mode (same predicate as CDP).
    drop(_opt);
    for off in ["0", "false"] {
        let _g = EnvGuard::set(EXTRACTION_MODE_ENV, Some(off));
        let d = selector.for_url_decision("https://example.com/");
        assert_eq!(d.backend, jsc_expected());
        assert_eq!(d.reason, SelectionReason::Default);
    }
}
