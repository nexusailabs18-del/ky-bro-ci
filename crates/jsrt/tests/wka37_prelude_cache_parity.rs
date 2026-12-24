//! KYVELIX-WKA37 — the cached prelude install and the source install must
//! produce the **same world**.
//!
//! The bug this pins (WPT `dom/nodes/Document-base-url-not-live.window.js`,
//! 3/3 Regression with the prelude cache ON, 3/3 Pass with
//! `KYVELIX_PRELUDE_CACHE=0`): a `<iframe>` realm's dom-prelude install ran
//! under the group execution-time watchdog, the watchdog cut it, cdp fell back
//! and the realm was left with a *partial* prelude — `__kyDocBaseURL` missing,
//! so the frame's `baseURI` was recomputed live instead of being the
//! creation-time snapshot the test asserts.
//!
//! The two install mechanisms are now one:
//! * cache ON  → `compile_prelude` (compiled `JSScriptRef`) + `install_prelude`
//! * cache OFF → `compile_prelude` (source-backed) + `install_prelude`
//! and both go through `JscPreludeBytecode::install`, which suspends the
//! watchdog for the duration (see `JscShared::suspend_watchdog`).
//!
//! This file asserts:
//! 1. the cached and source-backed installs expose the same surface
//!    (`globalThis`, `Node.prototype`, the `document`/`baseURI` APIs);
//! 2. the same holds across a real process boundary with
//!    `KYVELIX_PRELUDE_CACHE=0` (the flag is read once per process, so an
//!    in-process A/B is impossible);
//! 3. a cached install completes even when an already-elapsed watchdog
//!    deadline is armed on the context (the unit test in `backends/jsc`).
#![cfg(feature = "backend-jsc")]

use jsrt::backends::jsc::{JscContext, JscEngine, JscPreludeBytecode, JscRuntime};
use jsrt::engine::{InstallMode, JsContextHandle, JsEngine};
use jsrt::snapshot::PreludeKey;

/// The real cdp dom prelude — the exact source the engine installs.
const DOM_PRELUDE: &str = include_str!("../../cdp/src/prelude.js");

/// A concrete JSC world with the Web API registry installed (the CDP order,
/// copied from `w767a_global_names.rs`).
fn mk_world() -> (JscEngine, JscContext) {
    let engine = JscEngine::new().expect("JscEngine::new");
    let mut ctx = JscRuntime::new()
        .new_context_concrete()
        .expect("new_context_concrete");
    engine.create_web_api_registry().register_all(&mut ctx);
    ctx.eval_and_run_jobs(
        "(function () { \
         const noop = function () {}; \
         globalThis.setTimeout = noop; globalThis.clearTimeout = noop; \
         globalThis.setInterval = noop; globalThis.clearInterval = noop; \
         globalThis.requestAnimationFrame = noop; globalThis.cancelAnimationFrame = noop; \
         })();",
        "wka37-timers.js",
    )
    .expect("timer stubs");
    (engine, ctx)
}

fn probe(ctx: &mut dyn JsContextHandle, expr: &str) -> String {
    let code = format!("JSON.stringify(String({expr}))");
    let value = ctx
        .eval_and_run_jobs(&code, "wka37-probe.js")
        .unwrap_or_else(|e| panic!("eval failed for `{expr}`: {e}"));
    match value.to_json().as_str() {
        Some(s) => s.to_string(),
        None => panic!("no JSON string for `{expr}`"),
    }
}

/// The surface the two install paths must agree on. Includes exactly the APIs
/// the regression was about (`Node.prototype.baseURI` → `__kyDocBaseURL`,
/// `document.baseURI`, the document base-URL helpers) plus the whole global
/// and `Node.prototype` name sets, so any difference in *what got installed*
/// shows up as a mismatch.
fn surface(ctx: &mut dyn JsContextHandle) -> String {
    probe(
        ctx,
        r#"(function () {
            const I = globalThis[Symbol.for('kyvelix.internal')];
            const g = Object.getOwnPropertyNames(globalThis).sort().join(',');
            const n = Object.getOwnPropertyNames(Node.prototype).sort().join(',');
            const d = Object.getOwnPropertyDescriptor(Node.prototype, 'baseURI');
            return [
                'g=' + g.length + ':' + g,
                'n=' + n.length + ':' + n,
                'docBaseURL=' + typeof (I && I.__kyDocBaseURL),
                'nodeBaseURL=' + typeof Node.prototype.baseURI,
                'baseURIEnum=' + (d ? d.enumerable : 'none'),
                'document=' + typeof document,
                'baseURI=' + (document && document.baseURI),
                'characterSet=' + (document && document.characterSet),
                'URL=' + (document && document.URL),
            ].join('|');
        })()"#,
    )
}

/// Cache ON: the compiled-script install (production path).
fn install_cached(engine: &JscEngine, ctx: &mut JscContext) -> InstallMode {
    let bc = engine
        .compile_prelude(ctx, DOM_PRELUDE, "dom-prelude.js")
        .expect("compile_prelude must return a prelude");
    engine
        .install_prelude(ctx, bc.as_ref(), DOM_PRELUDE)
        .expect("cached install must succeed")
}

/// Cache OFF: the exact source-backed mechanism `compile_prelude` now returns
/// when `KYVELIX_PRELUDE_CACHE=0`.
fn install_source_backed(ctx: &mut JscContext) -> InstallMode {
    let prelude = JscPreludeBytecode::from_source(
        PreludeKey::of(DOM_PRELUDE),
        DOM_PRELUDE.to_string(),
        "dom-prelude.js",
    );
    prelude.install(ctx).expect("source-backed install must succeed")
}

fn world_surface(use_cache: bool) -> String {
    let (engine, mut ctx) = mk_world();
    if use_cache {
        install_cached(&engine, &mut ctx);
    } else {
        install_source_backed(&mut ctx);
    }
    // The dict-link probe cdp runs right after the dom prelude install (the
    // self-deleting accessors retire on it) — part of the production order.
    ctx.eval_and_run_jobs(
        "(function(){var a=typeof globalThis.__kyDocOriginFor;\
         var b=typeof globalThis.__kyResolveReferrerUrl;\
         var c=typeof globalThis.__kyCspReferrerPolicy;return a+b+c;})()",
        "wka37-dict-link-probe.js",
    )
    .expect("the dict-link probe must run");
    surface(&mut ctx)
}

#[test]
fn wka37_cached_and_source_installs_expose_the_same_surface() {
    let cached = world_surface(true);
    let source = world_surface(false);
    assert_eq!(
        cached, source,
        "the cached prelude install and the source install must produce the \
         identical world surface (globalThis / Node.prototype / document.baseURI)"
    );
    // Guard against a vacuous comparison (an empty surface would also match).
    assert!(
        cached.contains("docBaseURL=function"),
        "the prelude must publish __kyDocBaseURL (the API the WPT regression \
         lost): {cached}"
    );
    assert!(
        cached.contains("document=object"),
        "the prelude must install a document: {cached}"
    );
}

/// The process-wide cache switch is read once, so the cache-ON vs cache-OFF
/// A/B runs in a child process of this same test binary.
#[test]
fn wka37_cache_off_process_exposes_the_same_surface() {
    if std::env::var_os("KYVELIX_WKA37_CHILD").is_some() {
        // Child: the cache is OFF (set by the parent). Print the surface.
        let s = world_surface(true);
        println!("WKA37_SURFACE={s}");
        return;
    }
    let parent = world_surface(true);
    let exe = std::env::current_exe().expect("current_exe");
    let out = std::process::Command::new(exe)
        .args([
            "--exact",
            "wka37_cache_off_process_exposes_the_same_surface",
            "--nocapture",
        ])
        .env("KYVELIX_WKA37_CHILD", "1")
        .env("KYVELIX_PRELUDE_CACHE", "0")
        .output()
        .expect("spawn the cache-off child");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let child = stdout
        .lines()
        .find_map(|l| l.strip_prefix("WKA37_SURFACE="))
        .unwrap_or_else(|| {
            panic!(
                "the cache-off child printed no surface (status {:?})\nstdout:\n{stdout}\nstderr:\n{}",
                out.status,
                String::from_utf8_lossy(&out.stderr)
            )
        })
        .to_string();
    assert_eq!(
        parent, child,
        "KYVELIX_PRELUDE_CACHE=0 must produce the identical world surface"
    );
}
