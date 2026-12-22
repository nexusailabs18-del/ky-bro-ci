//! KYVELIX-W542A — layout side of atomic viewport/seed env publication.
//!
//! `StubGeometryConfig::from_env_uncached` (cold env parser) prefers the single packed
//! `KYVELIX_SCRAPE_VIEWPORT_SPEC` snapshot (`"width,height,seed"`) written by
//! fp, falling back to the three legacy env vars when it is absent/malformed.

use layout::stub::{
    StubGeometryConfig, ENV_PERSONA_SEED, ENV_VIEWPORT_HEIGHT, ENV_VIEWPORT_SPEC,
    ENV_VIEWPORT_WIDTH,
};

struct EnvGuard {
    saved: Vec<(&'static str, Option<String>)>,
}

impl EnvGuard {
    fn new(keys: &[&'static str]) -> Self {
        Self {
            saved: keys.iter().map(|k| (*k, std::env::var(k).ok())).collect(),
        }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (k, v) in &self.saved {
            match v {
                Some(s) => std::env::set_var(k, s),
                None => std::env::remove_var(k),
            }
        }
    }
}

fn guard() -> EnvGuard {
    EnvGuard::new(&[
        ENV_VIEWPORT_WIDTH,
        ENV_VIEWPORT_HEIGHT,
        ENV_PERSONA_SEED,
        ENV_VIEWPORT_SPEC,
    ])
}

#[test]
fn w542a_packed_spec_preferred_and_legacy_fallback() {
    let _g = guard();

    // Packed snapshot wins even when legacy vars hold a conflicting triple.
    std::env::set_var(ENV_VIEWPORT_WIDTH, "1280");
    std::env::set_var(ENV_VIEWPORT_HEIGHT, "720");
    std::env::set_var(ENV_PERSONA_SEED, "0x2a");
    std::env::set_var(ENV_VIEWPORT_SPEC, "1600,900,0xdeadbeefcafebabe");
    let c = StubGeometryConfig::from_env_uncached();
    assert_eq!(c.effective_viewport(), (1600.0, 900.0));
    assert_eq!(c.persona_seed, 0xdead_beef_cafe_babe);

    // Decimal seed also accepted.
    std::env::set_var(ENV_VIEWPORT_SPEC, "1440, 810, 42");
    let c = StubGeometryConfig::from_env_uncached();
    assert_eq!(c.effective_viewport(), (1440.0, 810.0));
    assert_eq!(c.persona_seed, 42);

    // Absent packed var -> legacy individual vars (backward compatibility).
    std::env::remove_var(ENV_VIEWPORT_SPEC);
    let c = StubGeometryConfig::from_env_uncached();
    assert_eq!(c.effective_viewport(), (1280.0, 720.0));
    assert_eq!(c.persona_seed, 42);

    // Malformed/incomplete packed snapshot falls back to the legacy vars.
    for bad in ["", "1600", "1600,900", "1600,900,0xzz", "1600,900,42,7", "0,900,42"] {
        std::env::set_var(ENV_VIEWPORT_SPEC, bad);
        let c = StubGeometryConfig::from_env_uncached();
        assert_eq!(c.effective_viewport(), (1280.0, 720.0), "bad spec {bad:?}");
        assert_eq!(c.persona_seed, 42, "bad spec {bad:?}");
    }

    // No env at all -> documented defaults.
    std::env::remove_var(ENV_VIEWPORT_WIDTH);
    std::env::remove_var(ENV_VIEWPORT_HEIGHT);
    std::env::remove_var(ENV_PERSONA_SEED);
    std::env::remove_var(ENV_VIEWPORT_SPEC);
    let c = StubGeometryConfig::from_env_uncached();
    assert_eq!(c.effective_viewport(), (1024.0, 768.0));
    assert_eq!(c.persona_seed, 0);
}
