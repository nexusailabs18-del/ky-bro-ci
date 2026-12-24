//! KYVELIX-W356A — the dom prelude's trusted-input hooks must survive every
//! JSC install path.
//!
//! Regression (W355A measurement, dom wheel/mouse family): the WPT runner
//! defaults to the JSC backend (W328A). JSC cannot deserialize the embedded
//! QuickJS dom-prelude bytecode (`eval_bytecode` fails closed), so every
//! world installs the prelude through the eager compile/eval fallback. That
//! fallback used to lose the prelude's trusted-input machinery:
//! `__kyvelix_hit_test` and `__kyTrustedDispatch` (prelude.js ~51180–51225,
//! exposed on the Window prototype layer) plus the passive-listener
//! cancelable downgrade. Symptom: the testdriver shim fell back to untrusted
//! `dispatchEvent` and to `document.body` wheel targeting.
//!
//! Root cause: JavaScriptCore refuses to re-parent the global object
//! (`Object.setPrototypeOf(globalThis, …)` throws — KYVELIX-W296A), so the
//! Window prototype layer never forms and the two hooks land as OWN
//! `__ky*` props on globalThis. THREE sweeps then delete own `__ky*` props:
//! the prelude's own W82B final sweep (`__kyFinalSweep`, strict mode) and
//! the Rust-side `KY_SWEEP_JS` (cdp dispatch.rs, sloppy mode, run after the
//! dom prelude install and again after the host-fn batch). On QuickJS the
//! prototype swap succeeds, the hooks live on the prototype layer, and no
//! sweep ever sees them.
//!
//! Fix (prelude.js): the hooks are exempted from `__kyFinalSweep` and are
//! defined **non-configurable** when they must be own props — a sloppy-mode
//! `delete` is a no-op on a non-configurable property, so `KY_SWEEP_JS`
//! cannot take them back off. On the prototype layer they stay
//! configurable (QuickJS behavior unchanged).
//!
//! These tests pin the fix: the hooks are functions after both the eager
//! (compile/eval fallback) and the lazy (Tier-2 carrier) install paths,
//! and after a verbatim `KY_SWEEP_JS` run.
//!
//! **KYVELIX-W767A update:** the hooks are no longer reachable *by name* on
//! either backend. W763A's `globals-no-leak` fingerprint gate failed on
//! `'__kyvelix_hit_test' in window` (QuickJS, the prototype layer) and on the
//! non-configurable own props JavaScriptCore was forced to create (W296A).
//! jsrt's engine-extras guard (`engine_extras.js`) now refuses the
//! publication and redirects it into the internal registry
//! `globalThis[Symbol.for('kyvelix.internal')]` — the channel the prelude
//! already used internally — so every assertion below reads the hooks from
//! the registry and additionally asserts they are NOT on the window. The
//! behavioural pin for the guard itself is `tests/w767a_global_names.rs`.
//!
//! **KYVELIX-W777A update:** the three W381A compression-dictionary helpers
//! (`__kyDocOriginFor`, `__kyResolveReferrerUrl`, `__kyCspReferrerPolicy`)
//! are registry-only too. W759A had published them as self-deleting
//! `globalThis` accessors so that cdp's `DICT_LINK_HELPERS_JS` `typeof` probe
//! would retire them; that kept `Object.keys`/`in` clean in the shipped
//! engine, but in a bare realm (this file's worlds — the Rust snippet never
//! runs) they stayed as three own properties that
//! `Object.getOwnPropertyNames(window)` could see, which is what made the
//! `w356a_quickjs_eager_install_reference` leftovers assertion red. The
//! prelude now publishes them into the internal registry only, and
//! `DICT_LINK_HELPERS_JS` is registry-guarded (plus deletes any stale global
//! a pre-W777A blob left behind), so no `__ky*` name is an own prop, an
//! enumerable key, or `in` the window in ANY realm — with or without the
//! Rust snippet, before or after it runs. The tests below pin that contract,
//! including the exact production order (prelude → dict-link snippet →
//! `KY_SWEEP_JS`).

/// The real cdp dom prelude — the exact source the engine installs.
const DOM_PRELUDE: &str = include_str!("../../cdp/src/prelude.js");

/// Both hooks live on the internal registry (the W767A contract).
const HOOKS_REGISTRY_JS: &str = "(function(){var I=globalThis[Symbol.for('kyvelix.internal')];\
     return (I && typeof I.__kyvelix_hit_test === 'function' \
     && typeof I.__kyTrustedDispatch === 'function') ? 'both' : 'missing';})()";

/// Neither hook may be reachable by name on the window (the W763A gate).
const HOOKS_HIDDEN_JS: &str = "(('__kyvelix_hit_test' in globalThis) || \
     ('__kyTrustedDispatch' in globalThis)) ? 'LEAKED' : 'clean'";

/// How many of the three dict-link helper names are reachable on the window —
/// as an own property (enumerable or not), an enumerable key, or through `in`
/// (which walks the prototype chain). Must always be `0`.
const DICT_LINK_LEAK_JS: &str = "['__kyDocOriginFor','__kyResolveReferrerUrl','__kyCspReferrerPolicy']\
     .filter(function (n) { return n in globalThis \
     || Object.prototype.hasOwnProperty.call(globalThis, n) \
     || Object.keys(globalThis).indexOf(n) >= 0; }).length";

/// All three must live on the internal registry (the W777A contract).
const DICT_LINK_REGISTRY_JS: &str = "(function(){var I=globalThis[Symbol.for('kyvelix.internal')];\
     return (I && ['__kyDocOriginFor','__kyResolveReferrerUrl','__kyCspReferrerPolicy']\
     .every(function (n) { return typeof I[n] === 'function'; }));})()";

/// Verbatim copy of `dispatch.rs`'s `DICT_LINK_HELPERS_JS` (W777A: registry-
/// guarded, no `globalThis` property, retires stale pre-W777A globals).
const DICT_LINK_HELPERS_JS: &str = r#"(function(){
const g=globalThis;
const I=g[Symbol.for('kyvelix.internal')]||(g[Symbol.for('kyvelix.internal')]=Object.create(null));
function href(){let h='';try{h=(g.location&&g.location.href)||''}catch(_){}
if(h==='about:blank'||h==='about:srcdoc'){try{const b=I.__kyDocBaseURL&&g.document&&I.__kyDocBaseURL(g.document);if(b)h=b}catch(_){}}return h}
if(typeof I.__kyDocOriginFor!=='function')I.__kyDocOriginFor=function(t){try{const h=href();const m=/^([a-zA-Z][\w+.\-]*:\/\/[^\/?#]*)/.exec(h);if(!m)return null;if(/^http:\/\//.test(h)&&h.indexOf('.https.')!==-1&&/^https:\/\//i.test(String(t)))return 'https://'+m[1].slice(7);return m[1]}catch(_){return null}};
if(typeof I.__kyResolveReferrerUrl!=='function')I.__kyResolveReferrerUrl=function(r){try{let u=(r&&r.referrer)||'about:client';if(u==='no-referrer'||u==='')return null;if(u==='about:client')u=href();return u?String(u).split('#')[0]:null}catch(_){return null}};
if(typeof I.__kyCspReferrerPolicy!=='function')I.__kyCspReferrerPolicy=function(){return ''};
try{delete g.__kyDocOriginFor}catch(_){}try{delete g.__kyResolveReferrerUrl}catch(_){}try{delete g.__kyCspReferrerPolicy}catch(_){}
})();"#;

/// A bare world with the timer surface the dom prelude schedules against.
fn quickjs_world() -> Box<dyn jsrt::engine::JsContextHandle> {
    use jsrt::engine::{JsEngine, RuntimeOptions};
    let mut ctx = jsrt::backends::quickjs::QuickJsEngine
        .new_runtime(RuntimeOptions::default())
        .expect("quickjs runtime")
        .new_context()
        .expect("quickjs context");
    ctx.eval_and_run_jobs(
        "(function () { \
         const noop = function () {}; \
         globalThis.setTimeout = noop; globalThis.clearTimeout = noop; \
         globalThis.setInterval = noop; globalThis.clearInterval = noop; \
         globalThis.requestAnimationFrame = noop; globalThis.cancelAnimationFrame = noop; \
         })();",
        "w356a-timers.js",
    )
    .expect("timer stubs");
    ctx
}

fn eval_string(ctx: &mut dyn jsrt::engine::JsContextHandle, expr: &str) -> String {
    let code = format!("JSON.stringify(String({expr}))");
    let value = ctx
        .eval_and_run_jobs(&code, "w777a-probe.js")
        .unwrap_or_else(|e| panic!("eval failed for `{expr}`: {e}"));
    value
        .to_json()
        .as_str()
        .unwrap_or_default()
        .to_string()
}

// -------------------------------------------------------------------
// Split shape (every build — no JSC needed)
// -------------------------------------------------------------------

/// The real dom prelude is a lazy shape: the W346A Tier-2 carrier is ONE
/// `globalThis.Event = (function () { … })()` assignment whose helper body
/// (Tier-1 hot core + the split-name Tier-2 once-getter loop) references
/// none of the globals it defers. If a future edit re-introduces a body
/// reference, the JSC lazy path rejects the prelude and every world pays
/// the eager install — this test names the regression.
#[test]
fn w356a_real_prelude_is_a_lazy_shape() {
    let scan = jsrt::lazy_prelude_scan(DOM_PRELUDE);
    assert!(
        !scan.assignments.is_empty(),
        "the dom prelude must expose at least one lazy assignment (the Tier-2 carrier)"
    );
    assert!(
        scan.reject_reason.is_none(),
        "the helper body must not reference the globals it defers: {:?}",
        scan.reject_reason
    );
    assert!(
        jsrt::lazy_prelude_eligible(DOM_PRELUDE),
        "the dom prelude must stay lazy-eligible"
    );
}

// -------------------------------------------------------------------
// JSC install paths: the trusted-input hooks survive
// -------------------------------------------------------------------

/// QuickJS reference point: the same eager install on the backend whose
/// bytecode path the shipped blob targets. The hooks live on the Window
/// prototype layer there (the prototype swap succeeds), so the global
/// object keeps NO `__ky*` own prop at all.
#[test]
fn w356a_quickjs_eager_install_reference() {
    use jsrt::engine::{JsEngine, RuntimeOptions};
    let mut ctx = jsrt::backends::quickjs::QuickJsEngine
        .new_runtime(RuntimeOptions::default())
        .expect("quickjs runtime")
        .new_context()
        .expect("quickjs context");
    ctx.eval_and_run_jobs(
        "(function () { \
         const noop = function () {}; \
         globalThis.setTimeout = noop; globalThis.clearTimeout = noop; \
         globalThis.setInterval = noop; globalThis.clearInterval = noop; \
         globalThis.requestAnimationFrame = noop; globalThis.cancelAnimationFrame = noop; \
         })();",
        "w356a-timers.js",
    )
    .expect("timer stubs");
    ctx.eval_and_run_jobs(DOM_PRELUDE, "dom-prelude.js")
        .expect("the eager dom-prelude install must succeed");
    let leftovers = {
        // `__kyScriptMark` (W309A) and `__kyParsePerfSpan` (W406A) are
        // non-deletable strict-mode top-level function declarations in the
        // prelude (present on both backends); the W82B final sweep cannot
        // delete them. Exempted here so this hook-survival test tracks the
        // trusted hooks, not prelude-internal bindings (the W406A own-prop
        // leak is reported against cdp/prelude.js — out of jsrt scope).
        let code = "JSON.stringify(Object.getOwnPropertyNames(globalThis).filter(function (n) { return n.indexOf('__ky') === 0 && n !== '__kyScriptMark' && n !== '__kyParsePerfSpan'; }).join(','))";
        let value = ctx
            .eval_and_run_jobs(code, "w356a-probe.js")
            .expect("probe");
        value.to_json().as_str().unwrap_or_default().to_string()
    };
    assert_eq!(
        leftovers, "\"\"",
        "QuickJS forms the Window prototype layer, so the sweep leaves no __ky* own prop"
    );
    let hit = {
        let code =
            "JSON.stringify(String((function(){var I=globalThis[Symbol.for('kyvelix.internal')];\
                     return I ? typeof I.__kyvelix_hit_test : 'noregistry';})()))";
        let value = ctx
            .eval_and_run_jobs(code, "w356a-probe.js")
            .expect("probe");
        value.to_json().as_str().unwrap_or_default().to_string()
    };
    assert_eq!(
        hit, "\"function\"",
        "the hit-test hook must reach the internal registry (W767A: not by name)"
    );
    let registry = {
        let code = format!("JSON.stringify(String({HOOKS_REGISTRY_JS}))");
        let value = ctx
            .eval_and_run_jobs(&code, "w356a-probe.js")
            .expect("probe");
        value.to_json().as_str().unwrap_or_default().to_string()
    };
    assert_eq!(
        registry, "\"both\"",
        "both trusted-input hooks must live on the internal registry"
    );
    let hidden = {
        let code = format!("JSON.stringify(String({HOOKS_HIDDEN_JS}))");
        let value = ctx
            .eval_and_run_jobs(&code, "w356a-probe.js")
            .expect("probe");
        value.to_json().as_str().unwrap_or_default().to_string()
    };
    assert_eq!(
        hidden, "\"clean\"",
        "neither hook may be reachable by name on the window (W763A globals-no-leak)"
    );
    // KYVELIX-W777A: the three W381A dict-link helpers are registry-only, so
    // a bare realm — one where cdp's `DICT_LINK_HELPERS_JS` never runs — is
    // clean too: not an own prop, not an enumerable key, not `in` the window.
    assert_eq!(
        eval_string(&mut *ctx, DICT_LINK_LEAK_JS),
        "\"0\"",
        "the dict-link helpers must not be reachable by name (W777A)"
    );
    assert_eq!(
        eval_string(&mut *ctx, DICT_LINK_REGISTRY_JS),
        "\"true\"",
        "the dict-link helpers must live on the internal registry (W777A)"
    );
    // ...and the production order leaves nothing behind either.
    ctx.eval_and_run_jobs(DICT_LINK_HELPERS_JS, "dict-link-helpers.js")
        .expect("the dict-link snippet must run");
    assert_eq!(
        eval_string(&mut *ctx, DICT_LINK_LEAK_JS),
        "\"0\"",
        "the dict-link snippet must not create a window property (W777A)"
    );
    assert_eq!(
        eval_string(&mut *ctx, DICT_LINK_REGISTRY_JS),
        "\"true\"",
        "the dict-link snippet must keep the registry implementations (W777A)"
    );
}

/// KYVELIX-W777A: the exact production order for a JSC/QuickJS world —
/// dom prelude → `DICT_LINK_HELPERS_JS` → `KY_SWEEP_JS` — must leave ZERO
/// `__ky*` names reachable on the window by ANY of the three probes
/// (`Object.keys`, `Object.getOwnPropertyNames`, `in`). This is the contract
/// the W763A `globals-no-leak` fingerprint gate checks in the shipped engine.
#[test]
fn w777a_production_order_leaves_no_ky_names() {
    // Verbatim copies of the two cdp snippets (W777A / W397A).
    const KY_SWEEP_JS: &str = "(function(){var s=Symbol.for('kyvelix.internal');var g=globalThis[s]||(globalThis[s]=Object.create(null));var K={__kyTrustedDispatch:1,__kyvelix_hit_test:1};var ns=Object.getOwnPropertyNames(globalThis);for(var i=0;i<ns.length;i++){var n=ns[i];if(n.indexOf('__ky')===0&&!K[n]){g[n]=globalThis[n];delete globalThis[n];}}var rb=g.__kyvelix_fetch_resource_blocking;if(typeof rb==='function'&&!rb.__w397a){var w=function(u,d){if(d==='image')return null;return rb.apply(this,arguments);};w.__w397a=1;g.__kyvelix_fetch_resource_blocking=w;}})()";
    let mut ctx = quickjs_world();
    ctx.eval_and_run_jobs(DOM_PRELUDE, "dom-prelude.js")
        .expect("the eager dom-prelude install must succeed");
    ctx.eval_and_run_jobs(DICT_LINK_HELPERS_JS, "dict-link-helpers.js")
        .expect("the dict-link snippet must run");
    ctx.eval_and_run_jobs(KY_SWEEP_JS, "ky-sweep")
        .expect("the rust-side sweep must run");

    assert_eq!(
        eval_string(&mut *ctx, "Object.getOwnPropertyNames(globalThis).filter(function (n) { return n.indexOf('__ky') === 0 && n !== '__kyvelix_hit_test' && n !== '__kyTrustedDispatch'; }).join(',')"),
        "\"\"",
        "no __ky* own property may survive the production install order"
    );
    assert_eq!(
        eval_string(&mut *ctx, "Object.keys(globalThis).filter(function (n) { return n.indexOf('__ky') === 0; }).length"),
        "\"0\"",
        "no __ky* enumerable key may survive the production install order"
    );
    assert_eq!(
        eval_string(&mut *ctx, DICT_LINK_LEAK_JS),
        "\"0\"",
        "no dict-link helper may be reachable by name"
    );
    assert_eq!(
        eval_string(&mut *ctx, "['__kyScriptMark','__kyParsePerfSpan','__kyI','__kyNamedParseSyncVer','__namedWinActive'].filter(function (n) { return n in globalThis; }).length"),
        "\"0\"",
        "W759A lexical bindings must not become window properties"
    );
    assert_eq!(
        eval_string(&mut *ctx, DICT_LINK_REGISTRY_JS),
        "\"true\"",
        "the dict-link helpers must remain usable through the registry"
    );
}

#[cfg(feature = "backend-jsc")]
mod jsc_paths {
    use jsrt::backends::jsc::{JscContext, JscEngine, JscRuntime};
    use jsrt::engine::{JsContextHandle, JsEngine};

    /// A concrete JSC world with the Web API registry installed (the CDP
    /// call order).
    fn mk() -> JscContext {
        let engine = JscEngine::new().expect("JscEngine::new");
        let mut ctx = JscRuntime::new()
            .new_context_concrete()
            .expect("new_context_concrete");
        engine.create_web_api_registry().register_all(&mut ctx);
        // The dispatcher installs the console prelude first; it owns the
        // timer surface the dom prelude's top level schedules against.
        // This bare world only needs the timers to EXIST (the deferred
        // patches they queue never run here).
        ctx.eval_and_run_jobs(
            "(function () { \
             const noop = function () {}; \
             globalThis.setTimeout = noop; globalThis.clearTimeout = noop; \
             globalThis.setInterval = noop; globalThis.clearInterval = noop; \
             globalThis.requestAnimationFrame = noop; globalThis.cancelAnimationFrame = noop; \
             })();",
            "w356a-timers.js",
        )
        .expect("timer stubs");
        ctx
    }

    fn probe(ctx: &mut dyn JsContextHandle, expr: &str) -> String {
        let code = format!("JSON.stringify(String({expr}))");
        let value = ctx
            .eval_and_run_jobs(&code, "w356a-probe.js")
            .unwrap_or_else(|e| panic!("eval failed for `{expr}`: {e}"));
        match value.to_json().as_str() {
            Some(s) => s.to_string(),
            None => panic!("no JSON string for `{expr}`"),
        }
    }

    /// The eager path — what the JSC world actually installs in the shipped
    /// binary (cdp's `backend-jsc` feature is off, so the lazy block is
    /// compiled out and `install_dom_prelude` falls back to a direct eval
    /// after the bytecode attempt fails closed).
    ///
    /// W767A: the hooks are registry-only now. On JSC they used to be
    /// non-configurable own props of `globalThis` (W296A) — permanently
    /// page-detectable; the engine-extras guard refuses that definition.
    #[test]
    fn w356a_eager_install_keeps_trusted_input_hooks() {
        let mut ctx = mk();
        ctx.eval_and_run_jobs(super::DOM_PRELUDE, "dom-prelude.js")
            .expect("the eager dom-prelude install must succeed");
        assert_eq!(
            probe(&mut ctx, super::HOOKS_REGISTRY_JS),
            "\"both\"",
            "both trusted-input hooks must reach the internal registry on JSC"
        );
        assert_eq!(
            probe(&mut ctx, super::HOOKS_HIDDEN_JS),
            "\"clean\"",
            "no hook may be reachable by name on a JSC window (W763A globals-no-leak)"
        );
    }

    /// The lazy path — the Tier-2 carrier defers every dom global behind
    /// once-getters; the hooks install when the carrier first fires (the
    /// page's first `document` read) and must survive the carrier's own
    /// final sweep.
    #[test]
    fn w356a_lazy_install_keeps_trusted_input_hooks() {
        let mut ctx = mk();
        let (eager_src, _assignments) = jsrt::split_lazy_assignments(super::DOM_PRELUDE);
        ctx.eval_and_run_jobs(&eager_src, "dom-prelude-eager")
            .expect("the eager tier must evaluate");
        let installed = ctx
            .install_lazy_globals_from_source(super::DOM_PRELUDE)
            .expect("the dom prelude must stay lazy-eligible");
        assert!(installed > 0, "the Tier-2 carrier is one lazy global");
        // Force the carrier the way a page does: read a Tier-2 global.
        assert_eq!(probe(&mut ctx, "typeof globalThis.document"), "\"object\"");
        assert_eq!(
            probe(&mut ctx, super::HOOKS_REGISTRY_JS),
            "\"both\"",
            "both hooks must reach the internal registry after the carrier fires (JSC)"
        );
        assert_eq!(
            probe(&mut ctx, super::HOOKS_HIDDEN_JS),
            "\"clean\"",
            "no hook may be reachable by name after the carrier fires (JSC)"
        );
    }

    /// The Rust-side `KY_SWEEP_JS` (cdp dispatch.rs) runs after the dom
    /// prelude install (and again after the host-fn batch); it deletes every
    /// own `__ky*` prop off globalThis. The registry lives on a **symbol**
    /// key, which `getOwnPropertyNames` never sees, so the hooks survive it —
    /// this is the exact production order on a JSC world.
    #[test]
    fn w356a_hooks_survive_the_rust_side_ky_sweep() {
        // Verbatim copy of dispatch.rs's KY_SWEEP_JS.
        const KY_SWEEP_JS: &str = "(function(){var s=Symbol.for('kyvelix.internal');var g=globalThis[s]||(globalThis[s]=Object.create(null));var ns=Object.getOwnPropertyNames(globalThis);for(var i=0;i<ns.length;i++){var n=ns[i];if(n.indexOf('__ky')===0){g[n]=globalThis[n];delete globalThis[n];}}})()";
        let mut ctx = mk();
        ctx.eval_and_run_jobs(super::DOM_PRELUDE, "dom-prelude.js")
            .expect("the eager dom-prelude install must succeed");
        ctx.eval_and_run_jobs(KY_SWEEP_JS, "ky-sweep")
            .expect("the rust-side sweep must run");
        assert_eq!(
            probe(&mut ctx, super::HOOKS_REGISTRY_JS),
            "\"both\"",
            "both hooks must survive the rust-side ky-sweep in the registry"
        );
        assert_eq!(
            probe(&mut ctx, super::HOOKS_HIDDEN_JS),
            "\"clean\"",
            "the rust-side sweep must leave no hook reachable by name"
        );
    }

    /// The W82B anti-detection invariant still holds for everything else:
    /// no OTHER `__ky*` prop may sit on the global object after the install.
    /// The two trusted-input hooks are the documented exception on an engine
    /// that cannot form the Window prototype layer (JSC); `__kyScriptMark`
    /// (W309A) and `__kyParsePerfSpan` (W406A) are non-deletable strict-mode
    /// top-level function declarations in the prelude (present on QuickJS
    /// too; the W406A leak is reported against cdp/prelude.js).
    #[test]
    fn w356a_sweep_still_cleans_every_other_ky_prop() {
        let mut ctx = mk();
        ctx.eval_and_run_jobs(super::DOM_PRELUDE, "dom-prelude.js")
            .expect("the eager dom-prelude install must succeed");
        let leftovers = probe(
            &mut ctx,
            "Object.getOwnPropertyNames(globalThis).filter(function (n) { return n.indexOf('__ky') === 0 \
             && n !== '__kyvelix_hit_test' && n !== '__kyTrustedDispatch' && n !== '__kyScriptMark' \
             && n !== '__kyParsePerfSpan'; }).join(',')",
        );
        assert_eq!(leftovers, "\"\"", "no stray __ky* own props: {leftovers}");
    }
}
