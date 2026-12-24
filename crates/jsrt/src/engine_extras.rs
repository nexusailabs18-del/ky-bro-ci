//! KYVELIX-W755A — engine-level web-surface extras (`performance`, `console`,
//! `Intl`) installed once per context, on **both** backends, before any
//! consumer prelude runs.
//!
//! The JS lives in [`engine_extras.js`](./engine_extras.js) (one source for
//! QuickJS and JavaScriptCore). Two entry points:
//!
//! * [`install`] — evaluate the whole unit once per context. QuickJS routes it
//!   through a process-wide bytecode cache (same pattern as the W412A engine
//!   shims); JSC evaluates it directly.
//! * [`run_fixups`] — re-apply the idempotent fixups (currently `Intl`) after a
//!   consumer prelude has been installed, because the fp prelude installs its
//!   own `Intl` lazily *after* context creation. The re-run is a ~90-byte
//!   script, so three prelude installs per world cost microseconds.
//!
//! Why the engine owns these surfaces at all (readme.md §5.0 seam): none of
//! them is a fingerprint value. `performance.timeOrigin` was simply wrong on
//! QuickJS (CLOCK_MONOTONIC ms since boot — a 57-year skew, W750A HIGH #4),
//! `console` is absent from quickjs-ng (no quickjs-libc), and `Intl` must
//! answer with the persona zone/locale the fp layer publishes rather than the
//! host's ICU defaults (W750A HIGH #10/#11). Fingerprint *values* stay in fp;
//! this module only reads them off the internal registry.
//!
//! `KYVELIX_ENGINE_EXTRAS=0` disables the unit (debugging / A-B only).

use crate::engine::{JsContextHandle, JsError};

/// The unit itself, shared by both backends.
pub(crate) const ENGINE_EXTRAS_JS: &str = include_str!("engine_extras.js");

/// Re-apply the idempotent fixups. Cheap enough to run after every prelude.
pub(crate) const FIXUP_JS: &str = concat!(
    "(function(){try{var i=globalThis[Symbol.for('kyvelix.internal')];",
    "var f=i&&i.__kyEngineFixups;if(typeof f==='function')f();}catch(e){}})();"
);

/// Whether the extras are installed (default on).
pub(crate) fn enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var("KYVELIX_ENGINE_EXTRAS")
            .map(|v| v != "0")
            .unwrap_or(true)
    })
}

/// Evaluate the extras in `ctx`. Errors are fatal at context creation: the
/// engine refuses to run with a half-installed surface (same policy as the
/// W82C conformance shims).
///
/// Only the JSC backend calls this directly — QuickJS installs the same unit
/// through its bytecode cache in `runtime::new_context_inner`.
#[cfg_attr(not(feature = "backend-jsc"), allow(dead_code))]
pub(crate) fn install(ctx: &mut dyn JsContextHandle) -> Result<(), JsError> {
    if !enabled() {
        return Ok(());
    }
    ctx.eval(ENGINE_EXTRAS_JS, "kyvelix-w755a-engine-extras.js")?;
    Ok(())
}

/// Re-run the fixups; never fatal (a prelude install must not fail because a
/// fixup did).
pub(crate) fn run_fixups(ctx: &mut dyn JsContextHandle) {
    if !enabled() {
        return;
    }
    let _ = ctx.eval(FIXUP_JS, "<kyvelix-w755a-fixups>");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extras_source_is_non_trivial_and_iife_wrapped() {
        assert!(ENGINE_EXTRAS_JS.len() > 8_000, "extras unit present");
        assert!(ENGINE_EXTRAS_JS
            .trim_start()
            .starts_with("// KYVELIX-W755A"));
        assert!(ENGINE_EXTRAS_JS.contains("__kyEngineFixups"));
        // The unit must not leak a bare global: everything is inside one IIFE.
        let iife_lines = ENGINE_EXTRAS_JS
            .lines()
            .filter(|l| l.trim() == "(function () {")
            .count();
        assert_eq!(iife_lines, 1, "exactly one top-level IIFE");
        assert!(ENGINE_EXTRAS_JS.trim_end().ends_with("})();"));
        assert!(FIXUP_JS.len() < 200, "fixup re-run stays tiny");
    }

    /// KYVELIX-W767A: the global-name hygiene guard must be part of the unit
    /// (it is what keeps the trusted-input hooks off the window and refuses a
    /// global whose name is not an identifier). The behavioural pin lives in
    /// `tests/w767a_global_names.rs`.
    #[test]
    fn extras_carries_the_w767a_global_name_guard() {
        for needle in [
            "guardDefine",
            "HIDDEN_HOOKS",
            "__kyBadGlobalNames",
            "__kyHookLeaks",
            "hookBackstop",
        ] {
            assert!(
                ENGINE_EXTRAS_JS.contains(needle),
                "engine extras must carry the W767A guard marker `{needle}`"
            );
        }
    }
}
