//! KYVELIX-W416A: no-render scraping path wiring.
//!
//! Extraction/scraping mode (`KYVELIX_EXTRACTION_MODE=1`) must not run paint
//! or full CSS layout. This module resolves the scrape feature flags that the
//! cdp layer feeds into the already-landed primitives:
//!
//! * W409A/W415A stub geometry (`layout::stub`) — geometry probes answered
//!   from the deterministic per-persona stub provider, no stylesheet parse;
//! * W411A lazy CSS (`css::scrape::StyleMode`) — deferred stylesheet shells;
//! * W410A DOM-only inline visibility (`__kyvelix_inline_vis` host fn);
//! * W413A persona viewport (`fp::scrape`) — the persona is the single source
//!   of truth for the window/screen surface and the stub layout viewport.
//!
//! Defaults: extraction mode ON turns all four ON. Each is individually
//! overridable through its own `KYVELIX_SCRAPE_*` env var (explicit value wins
//! over the extraction default; `0`/`false`/`no`/`off` disables). With
//! extraction mode OFF every flag is OFF unless explicitly enabled, so
//! `full_compat` (the engine default) is unchanged.

use kyvelix_fp::scrape::active_scrape_viewport;

/// Env gate for W409A/W415A stub geometry (same variable `layout::stub` reads).
pub const ENV_STUB_GEOMETRY: &str = "KYVELIX_SCRAPE_STUB_GEOMETRY";
/// Env gate for W411A lazy CSS (same variable `css::scrape` reads).
pub const ENV_LAZY_CSS: &str = "KYVELIX_SCRAPE_LAZY_CSS";
/// Env gate for the W410A inline-visibility prelude hook.
pub const ENV_INLINE_VIS: &str = "KYVELIX_SCRAPE_INLINE_VIS";
/// Env gate for the W413A persona viewport sync (prelude + stub provider).
pub const ENV_PERSONA_VIEWPORT: &str = "KYVELIX_SCRAPE_PERSONA_VIEWPORT";
/// KYVELIX-W668A: env gate for the O(1) JS-shim stub geometry (the legacy
/// shim path answers geometry from the deterministic per-tag stub instead of
/// serializing the whole live DOM to the Rust stub provider on every read).
pub const ENV_STUB_FAST: &str = "KYVELIX_SCRAPE_STUB_FAST";
/// Extraction-only lifecycle gate (W376A/W402A).
pub const ENV_EXTRACTION_MODE: &str = "KYVELIX_EXTRACTION_MODE";

/// Resolved scrape feature flags for one decision point.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ScrapeFlags {
    /// `KYVELIX_EXTRACTION_MODE` is truthy (extraction lifecycle + paint skip).
    pub extraction: bool,
    /// Answer JS geometry probes from `layout::stub` (no CSS cascade/layout).
    pub stub_geometry: bool,
    /// Parse stylesheets as W411A deferred shells; materialize on real query.
    pub lazy_css: bool,
    /// Expose/use the W410A Rust inline-visibility hook in the prelude.
    pub inline_vis: bool,
    /// Seed the prelude + stub viewport from the active fp persona.
    pub persona_viewport: bool,
    /// KYVELIX-W668A: the legacy JS-shim geometry path answers from the
    /// deterministic per-tag stub (no whole-document serialization per read).
    /// Defaults to `stub_geometry`; `KYVELIX_SCRAPE_STUB_FAST=0` restores the
    /// Rust-stub-per-read behaviour (exact numbers, 75–201 ms/read at 1k
    /// nodes — the W664A/W666A Amazon wedge).
    pub stub_fast: bool,
}

/// True for the W376A extraction-only lifecycle: any non-empty value except
/// `0`/`false` (case-insensitive).
pub fn extraction_mode() -> bool {
    match std::env::var(ENV_EXTRACTION_MODE) {
        Ok(v) => {
            let s = v.trim();
            !s.is_empty()
                && s != "0"
                && !s.eq_ignore_ascii_case("false")
                && !s.eq_ignore_ascii_case("no")
                && !s.eq_ignore_ascii_case("off")
        }
        Err(_) => false,
    }
}

/// Explicit `KYVELIX_SCRAPE_*` flag: `Some(true/false)` when set,
/// `None` when unset. Unset and empty count as unset.
fn env_flag(name: &str) -> Option<bool> {
    let Ok(v) = std::env::var(name) else {
        return None;
    };
    let s = v.trim();
    if s.is_empty() {
        return None;
    }
    Some(match s.to_ascii_lowercase().as_str() {
        "0" | "false" | "no" | "off" => false,
        _ => true,
    })
}

/// Resolve the scrape flags from the environment. Pure read — never mutates
/// the environment, so repeated calls are cheap and tests stay isolated.
pub fn scrape_flags() -> ScrapeFlags {
    let extraction = extraction_mode();
    let stub_geometry = env_flag(ENV_STUB_GEOMETRY).unwrap_or(extraction);
    let lazy_css = env_flag(ENV_LAZY_CSS).unwrap_or(extraction);
    let inline_vis = env_flag(ENV_INLINE_VIS).unwrap_or(extraction);
    // The persona viewport follows the stub-geometry gate by default (the
    // stub provider and the window/screen surface must agree); explicit env
    // wins.
    let persona_viewport = env_flag(ENV_PERSONA_VIEWPORT).unwrap_or(stub_geometry);
    // KYVELIX-W668A: the O(1) shim stub follows the stub-geometry gate (it is
    // the only way the legacy JS-shim path can answer geometry in extraction
    // mode without paying a full-document serialization per read).
    let stub_fast = env_flag(ENV_STUB_FAST).unwrap_or(stub_geometry);
    ScrapeFlags {
        extraction,
        stub_geometry,
        lazy_css,
        inline_vis,
        persona_viewport,
        stub_fast,
    }
}

/// The CSS stylesheet parse mode for the Rust consumers (`offset_bridge`).
pub fn style_mode(flags: &ScrapeFlags) -> css::scrape::StyleMode {
    if flags.lazy_css {
        css::scrape::StyleMode::Lazy
    } else {
        css::scrape::StyleMode::Eager
    }
}

/// Parse a positive finite f32 env value (mirrors `layout::stub`).
fn env_f32_valid(raw: &str) -> bool {
    raw.trim()
        .parse::<f32>()
        .ok()
        .map(|v| v.is_finite() && v > 0.0)
        .unwrap_or(false)
}

/// Parse a decimal or `0x` hex persona seed (mirrors `layout::stub`).
fn env_seed_valid(raw: &str) -> bool {
    let s = raw.trim();
    if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        u64::from_str_radix(hex, 16).is_ok()
    } else {
        s.parse::<u64>().is_ok()
    }
}

/// True when the W542A packed `KYVELIX_SCRAPE_VIEWPORT_SPEC`
/// (`"width,height,seed"`) is present and valid. It covers all three fields
/// atomically (same precedence as `layout::stub`'s cold parser).
fn packed_spec_valid() -> bool {
    let Ok(raw) = std::env::var(layout::stub::ENV_VIEWPORT_SPEC) else {
        return false;
    };
    let mut parts = raw.split(',');
    let (Some(w), Some(h), Some(seed)) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    if parts.next().is_some() {
        return false;
    }
    env_f32_valid(w) && env_f32_valid(h) && env_seed_valid(seed)
}

/// Stub-geometry configuration for a geometry bridge call.
///
/// Precedence: per-thread/per-tab persona viewport (W537A) > explicit env
/// overrides (W542A packed `KYVELIX_SCRAPE_VIEWPORT_SPEC`, else the three
/// legacy `KYVELIX_SCRAPE_VIEWPORT_*` vars) > active fp persona viewport
/// (W413A) > the viewport the prelude sent in the payload.
///
/// W567A: parse env live (`from_env_uncached`) instead of the cold OnceLock
/// snapshot so cdp-side tests/embedded callers that set env at runtime stay
/// order-independent; W561A removed fp's env mirror so env only reflects
/// process boot config. Packed-spec presence now counts as an explicit
/// override for all three fields.
pub fn stub_config(payload_vw: f32, payload_vh: f32) -> layout::stub::StubGeometryConfig {
    let mut cfg = layout::stub::StubGeometryConfig::from_env_uncached();
    // KYVELIX-W537A: a per-thread/per-tab persona viewport override (W521A
    // `with_persona_viewport`) wins over the process-global env mirror so
    // concurrent tabs with different personas never cross-contaminate.
    if let Some(v) = kyvelix_fp::scrape::thread_scrape_viewport() {
        let (w, h, seed) = v.layout_values();
        cfg.viewport_width = w;
        cfg.viewport_height = h;
        cfg.persona_seed = seed;
        return cfg.with_viewport(cfg.viewport_width, cfg.viewport_height);
    }
    let packed = packed_spec_valid();
    let has_w = packed
        || std::env::var(layout::stub::ENV_VIEWPORT_WIDTH)
            .map(|v| env_f32_valid(&v))
            .unwrap_or(false);
    let has_h = packed
        || std::env::var(layout::stub::ENV_VIEWPORT_HEIGHT)
            .map(|v| env_f32_valid(&v))
            .unwrap_or(false);
    let has_seed = packed
        || std::env::var(layout::stub::ENV_PERSONA_SEED)
            .map(|v| env_seed_valid(&v))
            .unwrap_or(false);
    if let Some(v) = active_scrape_viewport() {
        let (w, h, seed) = v.layout_values();
        if !has_w {
            cfg.viewport_width = w;
        }
        if !has_h {
            cfg.viewport_height = h;
        }
        if !has_seed {
            cfg.persona_seed = seed;
        }
    } else {
        if !has_w {
            cfg.viewport_width = payload_vw;
        }
        if !has_h {
            cfg.viewport_height = payload_vh;
        }
    }
    cfg.with_viewport(cfg.viewport_width, cfg.viewport_height)
}

/// Publish the active persona's scrape viewport to the fp registry slot (and
/// the layout env when the stub gate is on) — the W413A `sync_scrape_env`
/// hook. Returns the published viewport when one is active.
pub fn sync_persona_viewport() -> Option<kyvelix_fp::scrape::ScrapeViewport> {
    let reg = kyvelix_fp::global_registry();
    let guard = reg.lock().unwrap_or_else(|e| e.into_inner());
    guard.sync_scrape_env()
}

/// JS snippet stamping the scrape flags onto the prelude's internal registry
/// (`globalThis[Symbol.for('kyvelix.internal')]`). Idempotent; the prelude
/// reads these flags dynamically (never captured at prelude eval time, which
/// happens before the per-navigation stamp).
pub fn prelude_flags_js(flags: &ScrapeFlags) -> String {
    format!(
        "try {{ (globalThis[Symbol.for('kyvelix.internal')]||(globalThis[Symbol.for('kyvelix.internal')]=Object.create(null))).__kyExtractMode = {}; \
         const __kyI = globalThis[Symbol.for('kyvelix.internal')]; \
         __kyI.__kyScrapeGeometry = {}; __kyI.__kyScrapeLazyCss = {}; __kyI.__kyScrapeInlineVis = {}; __kyI.__kyScrapePersonaViewport = {}; \
         __kyI.__kyScrapeStubFast = {}; }} catch (_) {{}}",
        flags.extraction,
        flags.stub_geometry,
        flags.lazy_css,
        flags.inline_vis,
        flags.persona_viewport,
        flags.stub_fast,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    // Tests mutate process env, so they must run under `--test-threads=1`
    // (the repo's mandatory test mode) and restore every variable.
    fn with_env(vars: &[(&str, Option<&str>)], f: impl FnOnce()) {
        let saved: Vec<(String, Option<String>)> = vars
            .iter()
            .map(|(k, _)| (k.to_string(), std::env::var(k).ok()))
            .collect();
        for (k, v) in vars {
            match v {
                Some(val) => std::env::set_var(k, val),
                None => std::env::remove_var(k),
            }
        }
        f();
        for (k, v) in saved {
            match v {
                Some(val) => std::env::set_var(&k, val),
                None => std::env::remove_var(&k),
            }
        }
    }

    #[test]
    fn w416a_flags_default_off_without_extraction() {
        with_env(
            &[
                (ENV_EXTRACTION_MODE, None),
                (ENV_STUB_GEOMETRY, None),
                (ENV_LAZY_CSS, None),
                (ENV_INLINE_VIS, None),
                (ENV_PERSONA_VIEWPORT, None),
            ],
            || {
                let f = scrape_flags();
                assert!(!f.extraction);
                assert!(!f.stub_geometry);
                assert!(!f.lazy_css);
                assert!(!f.inline_vis);
                assert!(!f.persona_viewport);
                assert!(!f.stub_fast);
                assert_eq!(style_mode(&f), css::scrape::StyleMode::Eager);
            },
        );
    }

    #[test]
    fn w416a_extraction_defaults_all_on_and_each_can_be_disabled() {
        with_env(
            &[
                (ENV_EXTRACTION_MODE, Some("1")),
                (ENV_STUB_GEOMETRY, None),
                (ENV_LAZY_CSS, None),
                (ENV_INLINE_VIS, None),
                (ENV_PERSONA_VIEWPORT, None),
            ],
            || {
                let f = scrape_flags();
                assert!(f.extraction);
                assert!(f.stub_geometry);
                assert!(f.lazy_css);
                assert!(f.inline_vis);
                assert!(f.persona_viewport);
                // KYVELIX-W668A: the O(1) shim stub follows stub geometry.
                assert!(f.stub_fast);
                assert_eq!(style_mode(&f), css::scrape::StyleMode::Lazy);
                let js = prelude_flags_js(&f);
                assert!(js.contains("__kyExtractMode = true"));
                assert!(js.contains("__kyScrapeGeometry = true"));
                assert!(js.contains("__kyScrapeLazyCss = true"));
                assert!(js.contains("__kyScrapeInlineVis = true"));
                assert!(js.contains("__kyScrapeStubFast = true"));
            },
        );
        // Individually disabled: explicit 0/false/off wins over extraction.
        with_env(
            &[
                (ENV_EXTRACTION_MODE, Some("1")),
                (ENV_STUB_GEOMETRY, Some("0")),
                (ENV_LAZY_CSS, Some("false")),
                (ENV_INLINE_VIS, Some("off")),
                (ENV_PERSONA_VIEWPORT, None),
            ],
            || {
                let f = scrape_flags();
                assert!(f.extraction);
                assert!(!f.stub_geometry);
                assert!(!f.lazy_css);
                assert!(!f.inline_vis);
                // persona viewport follows stub geometry (off) when unset
                assert!(!f.persona_viewport);
                assert!(!f.stub_fast);
                assert_eq!(style_mode(&f), css::scrape::StyleMode::Eager);
            },
        );
        // Explicit scrape flags compose without extraction mode.
        with_env(
            &[
                (ENV_EXTRACTION_MODE, None),
                (ENV_STUB_GEOMETRY, Some("1")),
                (ENV_LAZY_CSS, None),
                (ENV_INLINE_VIS, None),
                (ENV_PERSONA_VIEWPORT, None),
            ],
            || {
                let f = scrape_flags();
                assert!(!f.extraction);
                assert!(f.stub_geometry);
                assert!(!f.lazy_css);
                assert!(!f.inline_vis);
                assert!(f.persona_viewport);
                // explicit stub geometry without extraction still turns the
                // O(1) shim stub on (it follows the stub-geometry gate).
                assert!(f.stub_fast);
            },
        );
    }

    /// KYVELIX-W668A: the fast shim stub has its own override, so the exact
    /// Rust-stub-per-read behaviour stays reachable inside extraction mode.
    #[test]
    fn w668a_stub_fast_overrides_independently() {
        with_env(
            &[
                (ENV_EXTRACTION_MODE, Some("1")),
                (ENV_STUB_GEOMETRY, None),
                (ENV_LAZY_CSS, None),
                (ENV_INLINE_VIS, None),
                (ENV_PERSONA_VIEWPORT, None),
                (ENV_STUB_FAST, Some("0")),
            ],
            || {
                let f = scrape_flags();
                assert!(f.extraction && f.stub_geometry);
                assert!(!f.stub_fast);
                let js = prelude_flags_js(&f);
                assert!(js.contains("__kyScrapeStubFast = false"));
            },
        );
        with_env(
            &[
                (ENV_EXTRACTION_MODE, None),
                (ENV_STUB_GEOMETRY, Some("1")),
                (ENV_LAZY_CSS, None),
                (ENV_INLINE_VIS, None),
                (ENV_PERSONA_VIEWPORT, None),
                (ENV_STUB_FAST, Some("1")),
            ],
            || {
                let f = scrape_flags();
                assert!(!f.extraction);
                assert!(f.stub_geometry && f.stub_fast);
                assert!(prelude_flags_js(&f).contains("__kyScrapeStubFast = true"));
            },
        );
    }

    #[test]
    fn w416a_extraction_mode_truthiness() {
        for v in ["1", "true", "yes", "on", "TRUE"] {
            with_env(&[(ENV_EXTRACTION_MODE, Some(v))], || {
                assert!(extraction_mode(), "{v}");
            });
        }
        for v in ["0", "false", "FALSE", "no", "off", ""] {
            with_env(&[(ENV_EXTRACTION_MODE, Some(v))], || {
                assert!(!extraction_mode(), "{v}");
            });
        }
    }

    #[test]
    fn w567a_packed_viewport_spec_counts_as_explicit_override() {
        with_env(
            &[
                (layout::stub::ENV_VIEWPORT_SPEC, Some("800,600,0x42")),
                (layout::stub::ENV_VIEWPORT_WIDTH, None),
                (layout::stub::ENV_VIEWPORT_HEIGHT, None),
                (layout::stub::ENV_PERSONA_SEED, None),
            ],
            || {
                let c = stub_config(111.0, 222.0);
                assert_eq!(c.viewport_width, 800.0);
                assert_eq!(c.viewport_height, 600.0);
                assert_eq!(c.persona_seed, 0x42);
            },
        );
        // Legacy explicit vars still win over payload-derived defaults and
        // are parsed live (no cold OnceLock/test-order dependence).
        with_env(
            &[
                (layout::stub::ENV_VIEWPORT_SPEC, None),
                (layout::stub::ENV_VIEWPORT_WIDTH, Some("640")),
                (layout::stub::ENV_VIEWPORT_HEIGHT, Some("480")),
                (layout::stub::ENV_PERSONA_SEED, Some("7")),
            ],
            || {
                let c = stub_config(111.0, 222.0);
                assert_eq!(c.viewport_width, 640.0);
                assert_eq!(c.viewport_height, 480.0);
                assert_eq!(c.persona_seed, 7);
            },
        );
    }
}
