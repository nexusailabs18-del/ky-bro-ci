//! fp — Fingerprint profile consistency (canvas, audio, WebGL, fonts, client hints,
//! navigator, screen, timezone, hardware). Profile-consistent everywhere or refuse to run.

pub mod persona;
pub mod linter;
pub mod entropy;
pub mod fontmetrics;
pub mod prelude;
pub mod registry;
// KYVELIX-WKA56: the probe-report model is a faithful mirror of
// `window.__fpReport` — every field exists so serde can accept the payload, but
// the linter only inspects a subset. Without this the moved DTOs report
// `fields are never read` (the code used to live in an example, where the
// warning did not fire), and the workspace's zero-warning state would regress.
#[allow(dead_code)]
pub mod report;
pub mod scrape;

pub use persona::{Persona, PersonaGenerator, UaClientHints, Viewport, Screen, Timezone, Locale, WebGlInfo, CanvasNoiseSeed, AudioNoiseSeed};
pub use linter::{lint, RuleViolation, LintRule};
pub use entropy::{derive_site_seed, derive_canvas_seed, derive_audio_seed, EntropyGovernor};
pub use prelude::{fingerprint_prelude, fingerprint_prelude_shared, PRELUDE_UNITS};
pub use prelude::{
    fingerprint_prelude_with_clock, frozen_clock_ms, parse_frozen_clock_ms, ENV_FROZEN_CLOCK_MS,
};
pub use report::{reconstruct_persona, ua_ch_shape_violations};
pub use registry::{
    global_registry, persona_entropy_seeds, persona_prelude, persona_prelude_shared,
    register_persona, set_active_persona, LoadReport, PersonaRegistry, RotationEvent,
    RotationHook, RotationPolicy, RotationReason,
};
pub use scrape::{
    active_scrape_viewport, active_scrape_viewport_global, apply_scrape_viewport_env,
    clear_scrape_env, clear_thread_scrape_viewport, publish_active_viewport,
    publish_persona_viewport, set_thread_scrape_viewport, stub_geometry_enabled,
    thread_scrape_viewport, with_persona_viewport, with_scrape_viewport, ScrapeViewport,
    ThreadViewportGuard, CHROME_UI_HEIGHT,
    text_looks_time_derived,
    ENV_PERSONA_SEED as SCRAPE_ENV_PERSONA_SEED,
    ENV_STUB_GEOMETRY as SCRAPE_ENV_STUB_GEOMETRY,
    ENV_VIEWPORT_HEIGHT as SCRAPE_ENV_VIEWPORT_HEIGHT,
    ENV_VIEWPORT_SPEC as SCRAPE_ENV_VIEWPORT_SPEC,
    ENV_VIEWPORT_WIDTH as SCRAPE_ENV_VIEWPORT_WIDTH,
};