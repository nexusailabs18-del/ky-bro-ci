//! KYVELIX-WKA37 — the cached prelude install and the source install must
//! produce the **same world**.
//!
//! The bug this pins (WPT `dom/nodes/Document-base-url-not-live.window.js`,
//! 3/3 Regression with the prelude cache ON, 3/3 Pass with
//! `KYVELIX_PRELUDE_CACHE=0`): a `<iframe>` realm's dom-prelude install runs
//! *inside* the parent realm's engine call (page JS → the
//! `__kyvelix_create_frame_context` host fn → new realm → install), and this
//! JSC build refuses the cached `JSScriptEvaluate` when the engine is
//! re-entered from a host fn — it raises the VM termination sentinel
//! (`JavaScript execution terminated.`), cdp falls back, and the realm is left
//! with a *partial* prelude: `__kyDocBaseURL` missing, so the frame's
//! `baseURI` is recomputed live instead of being the creation-time snapshot
//! the test asserts.
//!
//! The backend now guarantees one world for both cache states: a nested (or
//! cache-off) install evaluates the source through `eval_inner` — the exact
//! `KYVELIX_PRELUDE_CACHE=0` route — and a refused compiled script is retried
//! through the same source path after the pending termination is consumed
//! (`JscPreludeBytecode::consume_pending_termination`). The watchdog is
//! suspended for the install either way (`JscShared::suspend_watchdog`).
//!
//! `KYVELIX_PRELUDE_CACHE` is read once per process, so the cache-on vs
//! cache-off A/B runs in a child process of this same test binary.
#![cfg(feature = "backend-jsc")]

use jsrt::backends::jsc::{JscContext, JscEngine, JscRuntime};
use jsrt::engine::{InstallMode, JsContextHandle, JsEngine};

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

/// The surface both cache states must agree on. Includes exactly the APIs the
/// regression was about (`Node.prototype.baseURI` → `__kyDocBaseURL`,
/// `document.baseURI`) plus the whole global and `Node.prototype` name sets, so
/// any difference in *what got installed* shows up as a mismatch.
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

/// The production install: `compile_prelude` + `install_prelude` (the cached
/// route when the cache is on, the source route when it is off).
fn install_via_engine(engine: &JscEngine, ctx: &mut JscContext) -> InstallMode {
    let bc = engine
        .compile_prelude(ctx, DOM_PRELUDE, "dom-prelude.js")
        .expect("compile_prelude must always return a prelude");
    engine
        .install_prelude(ctx, bc.as_ref(), DOM_PRELUDE)
        .expect("the dom-prelude install must succeed")
}

fn world_surface() -> String {
    let (engine, mut ctx) = mk_world();
    install_via_engine(&engine, &mut ctx);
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
fn wka37_cached_install_surface_is_complete() {
    let s = world_surface();
    // Guard against a vacuous pass: the realm must actually carry the APIs the
    // WPT regression lost.
    assert!(
        s.contains("docBaseURL=function"),
        "the prelude must publish __kyDocBaseURL: {s}"
    );
    // `Node.prototype.baseURI` is a getter, so reading it on the *prototype*
    // yields a string (`about:blank`); what identifies the accessor is the
    // enumerable descriptor the prelude installs (Chrome's shape).
    assert!(
        s.contains("baseURIEnum=true"),
        "Node.prototype.baseURI must be the enumerable accessor: {s}"
    );
    assert!(s.contains("document=object"), "document missing: {s}");
    // ...and the hooks must live in the internal registry, not on the window.
    let (engine, mut ctx) = mk_world();
    install_via_engine(&engine, &mut ctx);
    assert_eq!(
        probe(
            &mut ctx,
            "Object.getOwnPropertyNames(globalThis).filter(function (n) { \
             return n.indexOf('__ky') === 0; }).length"
        ),
        "\"0\"",
        "no `__ky*` own props may leak onto the window"
    );
}

/// Cache ON (this process) vs cache OFF (a child process): the same world.
#[test]
fn wka37_cache_off_process_exposes_the_same_surface() {
    if std::env::var_os("KYVELIX_WKA37_CHILD").is_some() {
        // Child: the cache is OFF (set by the parent). Print the surface.
        println!("WKA37_SURFACE={}", world_surface());
        return;
    }
    let parent = world_surface();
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
        .find_map(|l| l.trim().strip_prefix("WKA37_SURFACE="))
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
