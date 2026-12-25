//! KYVELIX-WKA81 — the prelude install **route** is a memory decision, and the
//! two routes must install the same world.
//!
//! WKA80 measured a JSC 100-tab soak regression from 1,377.8 MB to
//! 2,281.9–2,350.9 MB (+66 %) and WKA81 bisected it to the single commit that
//! flipped `JscEngine::install_prelude` from the group-cached compiled
//! `JSScriptRef` to an unconditional `eval_and_run_jobs(src)` for every world
//! (CI snapshots `d44ae48` 1,361.6 MB PASS → `dec477a` 2,182.6 MB FAIL; the
//! guard knobs move the number by <5 %, so the guard is not the cost).
//! Compiling the 4.3 MB dom prelude **per world** costs ~+8 MB/tab; one shared
//! compile per VM group costs one copy per 6 tabs' group.
//!
//! The default is therefore the compiled route for the **main** world, with
//! WKA37's behaviour fix untouched one level down (a nested `<iframe>` realm
//! install always evaluates the source — `ENGINE_DEPTH > 0` in
//! `JscPreludeBytecode::evaluate_script_inner` — because this JSC build
//! refuses a re-entrant `JSScriptEvaluate` and would leave the realm with a
//! partial prelude).
//!
//! What this test pins (the RSS win itself is measured by the soak harness,
//! which needs the release engine):
//!   1. the default route is the compiled one (`KYVELIX_JSC_PRELUDE_SOURCE_INSTALL`
//!      unset ⇒ `jsc_prelude_source_install() == false`);
//!   2. the WKA37 rollback knob really selects the always-source route;
//!   3. both routes install the **identical** world surface, so the memory fix
//!      cannot silently change what a page sees.
//!
//! `KYVELIX_PRELUDE_CACHE` / `KYVELIX_JSC_PRELUDE_SOURCE_INSTALL` are read once
//! per process, so the A/B arm runs in a child process of this test binary
//! (the same convention as `wka37_prelude_cache_parity.rs`).
#![cfg(feature = "backend-jsc")]

use jsrt::backends::jsc::{jsc_prelude_source_install, JscContext, JscEngine, JscRuntime};
use jsrt::engine::{InstallMode, JsContextHandle, JsEngine};

/// The real cdp dom prelude — the exact source the engine installs.
const DOM_PRELUDE: &str = include_str!("../../cdp/src/prelude.js");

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
        "wka81-timers.js",
    )
    .expect("timer stubs");
    (engine, ctx)
}

fn probe(ctx: &mut dyn JsContextHandle, expr: &str) -> String {
    let code = format!("JSON.stringify(String({expr}))");
    let value = ctx
        .eval_and_run_jobs(&code, "wka81-probe.js")
        .unwrap_or_else(|e| panic!("eval failed for `{expr}`: {e}"));
    match value.to_json().as_str() {
        Some(s) => s.to_string(),
        None => panic!("no JSON string for `{expr}`"),
    }
}

/// The production install: `compile_prelude` + `install_prelude` (the route is
/// decided inside the backend).
fn install_via_engine(engine: &JscEngine, ctx: &mut JscContext) -> InstallMode {
    let bc = engine
        .compile_prelude(ctx, DOM_PRELUDE, "dom-prelude.js")
        .expect("compile_prelude must always return a prelude");
    engine
        .install_prelude(ctx, bc.as_ref(), DOM_PRELUDE)
        .expect("the dom-prelude install must succeed")
}

/// Everything that would change if a route installed a different prelude:
/// the global name set, `Node.prototype`'s name set, the `__kyDocBaseURL`
/// snapshot hook, the `baseURI` accessor shape, and the `document` identity
/// fields the WPT regressions moved.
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

fn world_surface() -> String {
    let (engine, mut ctx) = mk_world();
    install_via_engine(&engine, &mut ctx);
    // The dict-link probe cdp runs right after the dom prelude install.
    ctx.eval_and_run_jobs(
        "(function(){var a=typeof globalThis.__kyDocOriginFor;\
         var b=typeof globalThis.__kyResolveReferrerUrl;\
         var c=typeof globalThis.__kyCspReferrerPolicy;return a+b+c;})()",
        "wka81-dict-link-probe.js",
    )
    .expect("the dict-link probe must run");
    surface(&mut ctx)
}

/// (1) The shipped default is the **compiled** (shared) route.
#[test]
fn wka81_default_route_is_the_shared_compiled_script() {
    // CI never sets the knob; an operator A/B may, so only assert the default
    // when the process has not overridden it (same convention as the WKA22
    // guard test).
    if std::env::var_os("KYVELIX_JSC_PRELUDE_SOURCE_INSTALL").is_none() {
        assert!(
            !jsc_prelude_source_install(),
            "the default prelude install must be the group-cached compiled \
             script (WKA81); KYVELIX_JSC_PRELUDE_SOURCE_INSTALL=1 opts into the \
             WKA37 always-source route"
        );
    }
}

/// (2)+(3) The rollback knob selects the source route in a child process, and
/// that child's world is byte-identical to the compiled-route world.
#[test]
fn wka81_source_route_process_exposes_the_same_surface() {
    if std::env::var_os("KYVELIX_WKA81_CHILD").is_some() {
        // Child: the always-source route (set by the parent).
        println!("WKA81_ROUTE={}", u8::from(jsc_prelude_source_install()));
        println!("WKA81_SURFACE={}", world_surface());
        return;
    }
    let parent = world_surface();
    let exe = std::env::current_exe().expect("current_exe");
    let out = std::process::Command::new(exe)
        .args([
            "--exact",
            "wka81_source_route_process_exposes_the_same_surface",
            "--nocapture",
        ])
        .env("KYVELIX_WKA81_CHILD", "1")
        .env("KYVELIX_JSC_PRELUDE_SOURCE_INSTALL", "1")
        .output()
        .expect("spawn the always-source child");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let route = stdout
        .lines()
        .find_map(|l| l.trim().strip_prefix("WKA81_ROUTE="))
        .unwrap_or_else(|| {
            panic!(
                "the child printed no route (status {:?})\nstdout:\n{stdout}\nstderr:\n{}",
                out.status,
                String::from_utf8_lossy(&out.stderr)
            )
        })
        .trim()
        .to_string();
    assert_eq!(
        route, "1",
        "KYVELIX_JSC_PRELUDE_SOURCE_INSTALL=1 must select the source route"
    );
    let child = stdout
        .lines()
        .find_map(|l| l.trim().strip_prefix("WKA81_SURFACE="))
        .unwrap_or_else(|| {
            panic!(
                "the child printed no surface (status {:?})\nstdout:\n{stdout}\nstderr:\n{}",
                out.status,
                String::from_utf8_lossy(&out.stderr)
            )
        })
        .to_string();
    assert_eq!(
        parent, child,
        "the compiled (default) and source (WKA37 rollback) install routes must \
         produce the identical world surface"
    );
    // Guard against a vacuous pass: the realm really carries the APIs WKA37
    // was about, on both routes.
    assert!(
        parent.contains("docBaseURL=function"),
        "the prelude must publish __kyDocBaseURL: {parent}"
    );
    assert!(
        parent.contains("baseURIEnum=true"),
        "Node.prototype.baseURI must be the enumerable accessor: {parent}"
    );
}
