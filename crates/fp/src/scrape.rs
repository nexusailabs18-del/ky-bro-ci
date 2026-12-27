//! KYVELIX-W413A: persona-owned scrape-mode viewport / geometry bridge.
//!
//! The scrape path returns deterministic stub geometry without running CSS
//! layout (W409A, `layout::stub`). For the anti-detection surfaces to agree,
//! the persona's `window.innerWidth/innerHeight`, `screen.*`, `devicePixelRatio`
//! and `matchMedia` must describe the SAME viewport the layout stub lays boxes
//! out in. This module makes the persona the single source of truth:
//!
//! * [`ScrapeViewport`] derives the complete, self-consistent window/screen
//!   geometry from a [`Persona`] (including the clamped outer window box that
//!   never exceeds the screen).
//! * [`ScrapeViewport::env_pairs`] / [`packed_spec`](ScrapeViewport::packed_spec)
//!   format the legacy env vars (`KYVELIX_SCRAPE_VIEWPORT_WIDTH/HEIGHT`,
//!   `KYVELIX_SCRAPE_PERSONA_SEED`) and the W542A single packed snapshot
//!   `KYVELIX_SCRAPE_VIEWPORT_SPEC` (`"width,height,0xseed"`) for callers that
//!   install cold process configuration before threads start. Layout readers
//!   parse those variables ONCE into a `OnceLock` cold snapshot (preferring the
//!   packed snapshot); the hot path never reads or writes process env.
//! * The persona registry publishes the active persona's viewport on every
//!   active-slot change (`publish_active_viewport`) into the in-process
//!   publication slot only. W561A: publication NEVER mutates process-global
//!   env (`std::env::set_var`/`remove_var` race with concurrent `getenv` in
//!   layout and libc); hot callers pass the active viewport/seed explicitly
//!   (`ScrapeViewport::layout_values()` -> `layout::stub::StubGeometryConfig`
//!   or `stub_geometry_for_node_fast`), and W521A per-thread overrides keep
//!   concurrent tabs/personas isolated.
//! * The generated prelude stamps the same numbers onto the window/screen
//!   surface and (via `__kyvelix_set_viewport`) the cdp DOM viewport.
//!
//! `fp` still never depends on `layout`/`cdp`; the contract is data only.

use std::cell::RefCell;
use std::sync::{Mutex, OnceLock};

use serde::{Deserialize, Serialize};

use crate::persona::Persona;

/// Env gate for scrape-mode stub geometry (mirrors `layout::stub`).
pub const ENV_STUB_GEOMETRY: &str = "KYVELIX_SCRAPE_STUB_GEOMETRY";
/// Viewport width override read by `layout::stub::StubGeometryConfig::from_env`.
pub const ENV_VIEWPORT_WIDTH: &str = "KYVELIX_SCRAPE_VIEWPORT_WIDTH";
/// Viewport height override read by `layout::stub::StubGeometryConfig::from_env`.
pub const ENV_VIEWPORT_HEIGHT: &str = "KYVELIX_SCRAPE_VIEWPORT_HEIGHT";
/// Persona seed read by `layout::stub::StubGeometryConfig::from_env`.
pub const ENV_PERSONA_SEED: &str = "KYVELIX_SCRAPE_PERSONA_SEED";
/// W542A: single packed `(width,height,seed)` snapshot (`"w,h,0xseed"`).
///
/// Written LAST on publish and removed LAST on clear under the publication
/// lock so readers that take one atomic env snapshot can never observe a torn
/// triple from concurrent writers. Legacy individual vars remain populated
/// (written first / removed first) for existing readers.
pub const ENV_VIEWPORT_SPEC: &str = "KYVELIX_SCRAPE_VIEWPORT_SPEC";

/// Browser chrome height used for the outer window box (matches prelude).
pub const CHROME_UI_HEIGHT: u32 = 88;

/// Complete, self-consistent persona geometry for scrape mode.
///
/// Every field is derived from the persona's `viewport`/`screen`/`seed` and
/// satisfies the CSSOM View / Chrome window relations the linter checks:
/// `inner <= outer <= screen`, `avail <= screen`, `viewport <= avail`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ScrapeViewport {
    /// `window.innerWidth` (CSS px) — also the stub layout viewport width.
    pub inner_width: u32,
    /// `window.innerHeight` (CSS px) — also the stub layout viewport height.
    pub inner_height: u32,
    /// `window.outerWidth` (clamped to screen width, `>= inner_width`).
    pub outer_width: u32,
    /// `window.outerHeight` (clamped to screen height, `>= inner_height`).
    pub outer_height: u32,
    /// `window.devicePixelRatio`.
    pub device_pixel_ratio: f32,
    /// `screen.width`.
    pub screen_width: u32,
    /// `screen.height`.
    pub screen_height: u32,
    /// `screen.availWidth`.
    pub screen_avail_width: u32,
    /// `screen.availHeight`.
    pub screen_avail_height: u32,
    /// Persona seed mixed into deterministic stub box perturbations.
    pub persona_seed: u64,
}

impl ScrapeViewport {
    /// Derive the scrape viewport from a persona.
    pub fn from_persona(p: &Persona) -> Self {
        let inner_width = p.viewport.width.max(1);
        let inner_height = p.viewport.height.max(1);
        let screen_width = p.screen.width.max(1);
        let screen_height = p.screen.height.max(1);
        let screen_avail_width = p.screen.avail_width;
        let screen_avail_height = p.screen.avail_height;
        // Outer box: a desktop Chrome window has chrome above the viewport,
        // but the outer box can never exceed the screen. Clamping keeps
        // `inner <= outer <= screen` true even when innerHeight == availHeight
        // (e.g. the 1920x1040 Win11 persona on a 1920x1080 screen).
        let outer_width = inner_width.min(screen_width);
        let outer_height = Self::outer_height_for(inner_height, screen_height);
        let dpr = if p.viewport.device_pixel_ratio.is_finite()
            && p.viewport.device_pixel_ratio > 0.0
        {
            p.viewport.device_pixel_ratio
        } else {
            1.0
        };
        Self {
            inner_width,
            inner_height,
            outer_width,
            outer_height,
            device_pixel_ratio: dpr,
            screen_width,
            screen_height,
            screen_avail_width,
            screen_avail_height,
            persona_seed: p.seed,
        }
    }

    /// Clamped outer height: `min(screen_height, inner_height + chrome)`,
    /// never below `inner_height` (and never above `screen_height`).
    pub fn outer_height_for(inner_height: u32, screen_height: u32) -> u32 {
        let with_chrome = inner_height.saturating_add(CHROME_UI_HEIGHT);
        let clamped = with_chrome.min(screen_height);
        clamped.max(inner_height.min(screen_height))
    }

    /// The `(width, height, seed)` triple the layout stub consumes.
    pub fn layout_values(&self) -> (f32, f32, u64) {
        (
            self.inner_width as f32,
            self.inner_height as f32,
            self.persona_seed,
        )
    }

    /// Env pairs matching `layout::stub`'s variable names. Decimal width/height
    /// and `0x`-hex seed (both accepted by `StubGeometryConfig::from_env`).
    pub fn env_pairs(&self) -> [(&'static str, String); 3] {
        [
            (ENV_VIEWPORT_WIDTH, self.inner_width.to_string()),
            (ENV_VIEWPORT_HEIGHT, self.inner_height.to_string()),
            (ENV_PERSONA_SEED, format!("0x{:016x}", self.persona_seed)),
        ]
    }

    /// W542A: packed env snapshot `"width,height,0xseed"` consumed atomically
    /// by layout's `StubGeometryConfig::from_env` (one env var read).
    pub fn packed_spec(&self) -> String {
        format!(
            "{},{},0x{:016x}",
            self.inner_width, self.inner_height, self.persona_seed
        )
    }

    /// Publish this viewport into the in-process active slot.
    ///
    /// W561A: the legacy name is kept for API compatibility, but this no
    /// longer mutates process-global env (the old `set_var` raced with
    /// concurrent `getenv` on other threads). Use [`packed_spec`](Self::packed_spec)
    /// / [`env_pairs`](Self::env_pairs) only for cold startup configuration.
    pub fn apply_to_env(&self) {
        publish_active_viewport(Some(*self));
    }

    /// Self-consistency check used by the linter and the probe corpus.
    pub fn is_consistent(&self) -> Result<(), String> {
        if self.inner_width == 0 || self.inner_height == 0 {
            return Err("inner viewport must be non-zero".to_string());
        }
        if self.outer_width < self.inner_width || self.outer_width > self.screen_width {
            return Err(format!(
                "outerWidth {} outside [innerWidth {}, screen.width {}]",
                self.outer_width, self.inner_width, self.screen_width
            ));
        }
        if self.outer_height < self.inner_height || self.outer_height > self.screen_height {
            return Err(format!(
                "outerHeight {} outside [innerHeight {}, screen.height {}]",
                self.outer_height, self.inner_height, self.screen_height
            ));
        }
        if self.screen_avail_width > self.screen_width
            || self.screen_avail_height > self.screen_height
        {
            return Err("screen avail box exceeds screen box".to_string());
        }
        if self.inner_width > self.screen_avail_width
            || self.inner_height > self.screen_avail_height
        {
            return Err("inner viewport exceeds screen avail box".to_string());
        }
        if !(self.device_pixel_ratio > 0.0 && self.device_pixel_ratio <= 4.0) {
            return Err(format!(
                "devicePixelRatio {} not in (0, 4]",
                self.device_pixel_ratio
            ));
        }
        if self.persona_seed == 0 {
            return Err("persona seed must be non-zero".to_string());
        }
        Ok(())
    }
}

impl Persona {
    /// Persona-owned scrape-mode geometry (single source of truth for the
    /// window/screen surfaces and the layout stub).
    pub fn scrape_viewport(&self) -> ScrapeViewport {
        ScrapeViewport::from_persona(self)
    }
}

/// True when the scrape stub-geometry env gate is on (`1/true/yes/on`).
///
/// W561A: cold-config read cached once via `OnceLock` (no per-call getenv).
pub fn stub_geometry_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| match std::env::var(ENV_STUB_GEOMETRY) {
        Ok(v) => {
            let v = v.trim();
            v == "1"
                || v.eq_ignore_ascii_case("true")
                || v.eq_ignore_ascii_case("yes")
                || v.eq_ignore_ascii_case("on")
        }
        Err(_) => false,
    })
}

/// W561A: in-process publication state only. No process env mirror.
///
/// The active viewport slot is updated under one mutex so concurrent
/// tabs/personas can never observe a torn or cross-persona mix. Publication
/// performs no `std::env::set_var`/`remove_var` (W560A/W558A/W556A race);
/// layout callers receive the viewport/seed explicitly via
/// [`ScrapeViewport::layout_values`] / `ScrapeViewport::to_layout_config`-style
/// config construction, or read a cold env snapshot once via `OnceLock`.
#[derive(Default)]
struct Publication {
    active: Option<ScrapeViewport>,
}

static PUBLICATION: OnceLock<Mutex<Publication>> = OnceLock::new();

fn publication() -> &'static Mutex<Publication> {
    PUBLICATION.get_or_init(|| Mutex::new(Publication::default()))
}

fn lock_publication() -> std::sync::MutexGuard<'static, Publication> {
    publication().lock().unwrap_or_else(|e| e.into_inner())
}

/// Clear the in-process active scrape viewport.
///
/// W561A: legacy name retained; no longer removes process env vars (fp never
/// mutates process env on the hot path).
pub fn clear_scrape_env() {
    let mut g = lock_publication();
    g.active = None;
}

// ---- per-thread / per-call viewport override (W521A) ----------------------
//
// Concurrent tabs/personas on different threads must not share one
// process-global viewport/seed. A thread-local override is consulted first by
// `active_scrape_viewport()`; the global slot + env mirror remain the
// fallback for single-persona callers (layout stub `from_env`, cdp boot).

thread_local! {
    static THREAD_VIEWPORT: RefCell<Option<ScrapeViewport>> = const { RefCell::new(None) };
}

/// This thread's scrape viewport override, if any.
pub fn thread_scrape_viewport() -> Option<ScrapeViewport> {
    THREAD_VIEWPORT.with(|c| *c.borrow())
}

/// Set (or clear) this thread's scrape viewport override. Returns the previous
/// value. Does not touch the process-global slot or env mirror.
pub fn set_thread_scrape_viewport(view: Option<ScrapeViewport>) -> Option<ScrapeViewport> {
    THREAD_VIEWPORT.with(|c| c.replace(view))
}

/// Clear this thread's scrape viewport override.
pub fn clear_thread_scrape_viewport() {
    THREAD_VIEWPORT.with(|c| {
        *c.borrow_mut() = None;
    });
}

/// RAII guard restoring the previous thread-local viewport on drop (including
/// on panic).
pub struct ThreadViewportGuard {
    previous: Option<ScrapeViewport>,
}

impl Drop for ThreadViewportGuard {
    fn drop(&mut self) {
        set_thread_scrape_viewport(self.previous);
    }
}

/// Run `f` with `view` as this thread's active scrape viewport, restoring the
/// previous override afterwards. Concurrent threads/personas stay isolated.
pub fn with_scrape_viewport<R>(view: ScrapeViewport, f: impl FnOnce() -> R) -> R {
    let previous = set_thread_scrape_viewport(Some(view));
    let _guard = ThreadViewportGuard { previous };
    f()
}

/// Run `f` with `persona`'s scrape viewport as this thread's active viewport.
pub fn with_persona_viewport<R>(persona: &Persona, f: impl FnOnce() -> R) -> R {
    with_scrape_viewport(ScrapeViewport::from_persona(persona), f)
}

/// Active scrape viewport for the calling thread: thread-local override first,
/// then the process-global slot. Race-free across concurrent tabs/personas.
pub fn active_scrape_viewport() -> Option<ScrapeViewport> {
    if let Some(v) = thread_scrape_viewport() {
        return Some(v);
    }
    lock_publication().active
}

/// Process-global active scrape viewport, ignoring any thread-local override.
pub fn active_scrape_viewport_global() -> Option<ScrapeViewport> {
    lock_publication().active
}

/// Publish the active persona's scrape viewport into the in-process slot.
/// Called by the persona registry on every active-slot change.
///
/// W561A: no process-global env mutation; callers pass the viewport/seed
/// explicitly to layout (`layout_values()` -> `StubGeometryConfig`), or cdp's
/// `stub_config` overlays `active_scrape_viewport()` / the thread override.
/// W521A thread-local overrides remain consulted first by
/// `active_scrape_viewport()`. W542A packed-spec formatting stays available for
/// cold startup env config.
pub fn publish_active_viewport(view: Option<ScrapeViewport>) {
    let mut g = lock_publication();
    g.active = view;
}

/// Convenience: publish the explicit persona's viewport into the in-process
/// active slot. Returns the published viewport.
pub fn publish_persona_viewport(persona: &Persona) -> ScrapeViewport {
    let v = ScrapeViewport::from_persona(persona);
    publish_active_viewport(Some(v));
    v
}

/// Convenience: publish the active persona's viewport into the in-process
/// slot. Returns the published viewport. (W561A: legacy name kept; no process
/// env mutation.)
pub fn apply_scrape_viewport_env(persona: &Persona) -> ScrapeViewport {
    let v = ScrapeViewport::from_persona(persona);
    publish_active_viewport(Some(v));
    v
}

/// KYVELIX-WKA146: heuristic detector for text that carries **time-derived**
/// values (relative timestamps such as `4h ago`, `35m ago`, `5 minutes ago`,
/// `just now`, `yesterday`). A document whose text contains these is
/// clock-sensitive: the same HTML rendered at two different wall-clock instants
/// produces different text unless the clock is frozen
/// (`KYVELIX_FROZEN_CLOCK_MS`, [`crate::prelude::ENV_FROZEN_CLOCK_MS`]).
///
/// Callers that own the scrape record (`cdp`/`kyvelix`, not this crate) should
/// set `time_derived: true` on a record when
/// `text_looks_time_derived(&record.text)` holds — ideally AND-ed with a
/// clock-read marker (`__kyInt.__kyvelix_frozen_clock` or a page `Date.now`
/// probe) so absolute-looking prose ("today's forecast") does not over-flag.
/// This is deliberately a coarse, allocation-light scan: no regex dependency,
/// one ASCII pass, and a fast reject when no cue word is present.
pub fn text_looks_time_derived(text: &str) -> bool {
    if text.is_empty() {
        return false;
    }
    let lower = text.to_ascii_lowercase();
    // Fast reject: the overwhelming majority of documents carry no cue at all.
    if !(lower.contains("ago")
        || lower.contains("just now")
        || lower.contains("yesterday")
        || lower.contains("today")
        || lower.contains("tomorrow"))
    {
        return false;
    }
    if lower.contains("just now")
        || lower.contains("yesterday")
        || lower.contains("today")
        || lower.contains("tomorrow")
    {
        return true;
    }
    // `<number> <unit> ago` and compact `<number><unit> ago` (`4h ago`,
    // `35m ago`, `2d ago`).
    let mut prev: Option<&str> = None;
    let mut prev2: Option<&str> = None;
    for tok in lower.split(|c: char| !c.is_ascii_alphanumeric()) {
        if tok.is_empty() {
            continue;
        }
        if tok == "ago" {
            if let Some(p) = prev {
                if is_time_unit(p) {
                    if let Some(pp) = prev2 {
                        if is_short_number(pp) {
                            return true;
                        }
                    }
                }
                if let Some(unit) = compact_rel_unit(p) {
                    if is_time_unit(unit) {
                        return true;
                    }
                }
            }
        }
        prev2 = prev;
        prev = Some(tok);
    }
    false
}

/// Relative-time units as they appear in `ago` phrases (singular/plural).
fn is_time_unit(tok: &str) -> bool {
    matches!(
        tok,
        "s" | "sec"
            | "secs"
            | "second"
            | "seconds"
            | "m"
            | "min"
            | "mins"
            | "minute"
            | "minutes"
            | "h"
            | "hr"
            | "hrs"
            | "hour"
            | "hours"
            | "d"
            | "day"
            | "days"
            | "w"
            | "wk"
            | "wks"
            | "week"
            | "weeks"
            | "mo"
            | "mos"
            | "month"
            | "months"
            | "y"
            | "yr"
            | "yrs"
            | "year"
            | "years"
    )
}

fn is_short_number(tok: &str) -> bool {
    !tok.is_empty() && tok.len() <= 4 && tok.bytes().all(|b| b.is_ascii_digit())
}

/// Split a compact token like `4h` / `35m` / `2d` into its unit suffix.
fn compact_rel_unit(tok: &str) -> Option<&str> {
    let digits = tok.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 || digits == tok.len() || digits > 4 {
        return None;
    }
    Some(&tok[digits..])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::persona::PersonaProfile;

    #[test]
    fn wka146_time_derived_detector_flags_relative_times() {
        for t in [
            "published 4h ago",
            "2h ago",
            "35m ago",
            "5 minutes ago",
            "2 days ago",
            "1 yr ago",
            "posted just now",
            "yesterday",
        ] {
            assert!(text_looks_time_derived(t), "should flag: {t:?}");
        }
        for t in [
            "Hello world",
            "the team went away two weeks earlier",
            "a while ago the plan changed",
            "today's forecast is sunny", // flagged by 'today' cue — documented over-inclusion
        ] {
            let flagged = text_looks_time_derived(t);
            // The last case is the documented coarse over-inclusion.
            if t.contains("today") {
                assert!(flagged, "today cue is coarse by design");
            } else {
                assert!(!flagged, "should not flag: {t:?}");
            }
        }
        assert!(!text_looks_time_derived(""));
    }


    #[test]
    fn w413a_scrape_viewport_derivation_is_consistent_for_all_profiles() {
        for profile in PersonaProfile::all() {
            let p = Persona::from_profile(*profile, 0x1234_5678_9abc_def0);
            let v = p.scrape_viewport();
            assert!(v.is_consistent().is_ok(), "{:?}: {:?}", profile, v.is_consistent());
            assert_eq!(v.inner_width, p.viewport.width);
            assert_eq!(v.inner_height, p.viewport.height);
            assert!(v.outer_width >= v.inner_width && v.outer_width <= v.screen_width);
            assert!(v.outer_height >= v.inner_height && v.outer_height <= v.screen_height);
            assert_eq!(v.persona_seed, p.seed);
            let pairs = v.env_pairs();
            assert_eq!(pairs[0].0, ENV_VIEWPORT_WIDTH);
            assert_eq!(pairs[0].1, v.inner_width.to_string());
            assert_eq!(pairs[1].0, ENV_VIEWPORT_HEIGHT);
            assert_eq!(pairs[2].0, ENV_PERSONA_SEED);
            assert!(pairs[2].1.starts_with("0x"));
        }
    }

    #[test]
    fn w413a_outer_height_clamps_to_screen() {
        assert_eq!(ScrapeViewport::outer_height_for(1040, 1080), 1080);
        assert_eq!(ScrapeViewport::outer_height_for(800, 1080), 888);
        assert_eq!(ScrapeViewport::outer_height_for(1080, 1080), 1080);
        assert_eq!(ScrapeViewport::outer_height_for(900, 800), 800);
    }
}
