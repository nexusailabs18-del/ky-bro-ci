//! KYVELIX-W561A — layout cold env snapshot (OnceLock, read once).
//!
//! W542A packed-spec precedence is preserved for cold configuration, but env
//! is read ONCE per process into a `OnceLock`; later env edits (e.g. tests or
//! legacy callers) do not alter the hot-path snapshot, and layout never writes
//! process env. `from_env_uncached` remains the explicit parser for tests.

use layout::stub::{
    LayoutMode, StubGeometryConfig, ENV_PERSONA_SEED, ENV_STUB_GEOMETRY, ENV_VIEWPORT_HEIGHT,
    ENV_VIEWPORT_SPEC, ENV_VIEWPORT_WIDTH,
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

#[test]
fn w561a_cold_env_snapshot_read_once_and_override_is_env_free() {
    // Single test in this integration binary so the OnceLock is fresh here and
    // observes the env values installed below.
    let keys = [
        ENV_STUB_GEOMETRY,
        ENV_VIEWPORT_WIDTH,
        ENV_VIEWPORT_HEIGHT,
        ENV_PERSONA_SEED,
        ENV_VIEWPORT_SPEC,
    ];
    let _g = EnvGuard::new(&keys);

    std::env::set_var(ENV_STUB_GEOMETRY, "1");
    std::env::set_var(ENV_VIEWPORT_WIDTH, "1111");
    std::env::set_var(ENV_VIEWPORT_HEIGHT, "2222");
    std::env::set_var(ENV_PERSONA_SEED, "0x33");
    // Packed spec (W542A) wins over conflicting legacy vars at cold read.
    std::env::set_var(ENV_VIEWPORT_SPEC, "1600,900,0xdeadbeefcafebabe");

    let before = keys.iter().map(|k| std::env::var(k).ok()).collect::<Vec<_>>();

    let cold = StubGeometryConfig::from_env();
    assert_eq!(cold.effective_viewport(), (1600.0, 900.0));
    assert_eq!(cold.persona_seed, 0xdead_beef_cafe_babe);
    assert_eq!(LayoutMode::from_env(), LayoutMode::StubGeometry);

    // Mutate process env AFTER first read: cached snapshot must not change.
    std::env::set_var(ENV_VIEWPORT_SPEC, "640,480,0x55");
    std::env::remove_var(ENV_STUB_GEOMETRY);
    let cold_again = StubGeometryConfig::from_env();
    assert_eq!(cold_again, cold, "from_env must be a read-once cold snapshot");
    assert_eq!(LayoutMode::from_env(), LayoutMode::StubGeometry);

    // Explicit uncached parser sees current env (used by tests/cold reloads).
    let fresh = StubGeometryConfig::from_env_uncached();
    assert_eq!(fresh.effective_viewport(), (640.0, 480.0));
    assert_eq!(fresh.persona_seed, 0x55);
    assert_eq!(LayoutMode::from_env_uncached(), LayoutMode::FullCompat);

    // Atomic mode override switches mode without touching process env.
    let env_before = keys.iter().map(|k| std::env::var(k).ok()).collect::<Vec<_>>();
    layout::stub::set_stub_mode_override(Some(LayoutMode::FullCompat));
    assert_eq!(LayoutMode::from_env(), LayoutMode::FullCompat);
    layout::stub::set_stub_mode_override(Some(LayoutMode::StubGeometry));
    assert_eq!(LayoutMode::from_env(), LayoutMode::StubGeometry);
    layout::stub::set_stub_mode_override(None);
    assert_eq!(LayoutMode::from_env(), LayoutMode::StubGeometry); // cold env was "1"
    let env_after = keys.iter().map(|k| std::env::var(k).ok()).collect::<Vec<_>>();
    assert_eq!(env_before, env_after, "layout must never mutate process env");

    // Restore pre-test viewport env so guard Drop is consistent.
    for (k, v) in keys.iter().zip(before.iter()) {
        match v {
            Some(s) => std::env::set_var(k, s),
            None => std::env::remove_var(k),
        }
    }
}
