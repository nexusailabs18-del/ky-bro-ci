//! KYVELIX-W394A — the lazy dom-prelude unit must be transparent to the
//! page harness: the first `__kyvelix_load_document` (cdp's navigation
//! entry point) must fire the unit and then reach the real prelude loader,
//! and pre-existing console-prelude globals (`window`) must not be lost.
//!
//! The prelude is the real `cdp/src/prelude.js`, because the forwarder's
//! re-entrancy with the prelude's own load-document wrapper is exactly the
//! W363A/W394A failure mode.

const DOM_PRELUDE: &str = include_str!("../../cdp/src/prelude.js");

#[cfg(feature = "backend-jsc")]
mod jsc {
    use super::DOM_PRELUDE;
    use jsrt::backends::jsc::{JscEngine, JscRuntime};
    use jsrt::engine::JsContextHandle;

    fn eval(ctx: &mut impl JsContextHandle, code: &str) -> String {
        ctx.eval_and_run_jobs(code, "w394a-probe.js")
            .map(|v| v.to_display_string())
            .unwrap_or_else(|e| format!("ERR:{e}"))
    }

    #[test]
    fn w394a_lazy_unit_first_load_document_is_transparent() {
        let _engine = JscEngine::new().expect("jsc engine");
        let rt = JscRuntime::new();
        let mut ctx = rt.new_context_concrete().expect("ctx");
        // cdp's console prelude establishes window=globalThis and the timer
        // surface before the dom prelude; the lazy unit must preserve it.
        let boot = r#"globalThis[Symbol.for('kyvelix.internal')] = Object.create(null);
            const noop = function(){};
            globalThis.setTimeout = function(cb,d){ return 1; };
            globalThis.clearTimeout = noop;
            globalThis.setInterval = function(){ return 1; };
            globalThis.clearInterval = noop;
            globalThis.queueMicrotask = function(cb){};
            globalThis.requestAnimationFrame = function(cb){ return 1; };
            globalThis.cancelAnimationFrame = noop;
            globalThis.requestIdleCallback = function(cb){ return 1; };
            globalThis.cancelIdleCallback = noop;
            globalThis.console = { log: noop, warn: noop, error: noop, info: noop, debug: noop, trace: noop };
            globalThis.window = globalThis; 'ok'"#;
        assert_eq!(eval(&mut ctx, boot), "ok");

        const BODY_BRAND_PATCH: &str = r#"(function () {
            const g = globalThis;
            for (const name of ['Request', 'Response']) {
                try {
                    const C = g[name];
                    if (C && C.prototype && !Object.prototype.hasOwnProperty.call(C.prototype, '_bodyStream')) {
                        Object.defineProperty(C.prototype, '_bodyStream', { value: null, writable: true, configurable: true, enumerable: false });
                    }
                } catch (_) {}
            }
        })();"#;
        const CANVAS: &str = "(function(){try{var r=globalThis[Symbol.for('kyvelix.internal')];if(r&&typeof r.__kyC2Repair==='function')r.__kyC2Repair();}catch(_){}})()";
        const MIME: &str = "(function(){try{var I=globalThis[Symbol.for('kyvelix.internal')];if(!I||!I.__kyPendingMime)return;var d=globalThis.document;if(d&&d._isMainDoc===true&&!d._contentType)d._contentType=I.__kyPendingMime;I.__kyPendingMime=undefined;}catch(_){}})()";
        const UA: &str = r#"try { (globalThis[Symbol.for('kyvelix.internal')]||(globalThis[Symbol.for('kyvelix.internal')]=Object.create(null))).__kyEffectiveUA = "UA"; } catch (e) {} try { Object.defineProperty(navigator, 'userAgent', { value: "UA", configurable: true }); } catch (e) { if (globalThis.navigator) navigator.userAgent = "UA"; }"#;
        // fp-prelude-shaped extra: wraps the gated `window`/`document` getters
        // the way fp's __kyWrapGlobalGetter does, and ends in a bare IIFE
        // with no semicolon so the next extra must not parse as a call.
        const FP_STANDIN: &str = r#"(function(){
            function wrap(name) {
                const d = Object.getOwnPropertyDescriptor(globalThis, name);
                if (!d || !d.get) return;
                const og = d.get; let done = false, val;
                function wrapped() {
                    if (!done) { const v = og.call(this); done = true; val = v; }
                    const nd = Object.getOwnPropertyDescriptor(globalThis, name);
                    if (nd && nd.get !== wrapped) {
                        if ('value' in nd) return nd.value;
                        if (typeof nd.get === 'function') return nd.get.call(this);
                    }
                    return val;
                }
                Object.defineProperty(globalThis, name, {
                    get: wrapped,
                    set: d.set || function (v) { Object.defineProperty(globalThis, name, { value: v, writable: true, enumerable: d.enumerable, configurable: true }); },
                    configurable: (d.configurable !== false), enumerable: !!d.enumerable
                });
            }
            wrap('window'); wrap('window'); wrap('document');
            try { Object.defineProperty(navigator, 'userAgent', { value: 'W394A', configurable: true }); } catch (_) {}
            globalThis.w394aFpExtra = 'present';
        })()"#;
        let extras: Vec<&str> = vec![BODY_BRAND_PATCH, FP_STANDIN, CANVAS, MIME, UA];
        let n = jsrt::install_lazy_prelude_unit(&mut ctx, DOM_PRELUDE, &extras)
            .expect("lazy unit install");
        assert!(n > 50, "gated globals = {n}");
        // cdp captures __kyGlobalBaseline after world init (while the unit is
        // still deferred). A later navigation sweeps globals not in this list;
        // the unit must extend it with the surface it materializes.
        assert_eq!(
            eval(&mut ctx, "globalThis[Symbol.for('kyvelix.internal')].__kyGlobalBaseline = Object.getOwnPropertyNames(globalThis); 'ok'"),
            "ok"
        );

        // The first navigation entry point fires the unit and forwards the
        // real arguments to the prelude's own loader (this is the W363A
        // failure: the prelude captured the forwarding stub as __kyPrevLoad).
        let out = eval(
            &mut ctx,
            r#"globalThis[Symbol.for('kyvelix.internal')].__kyvelix_load_document("<!doctype html><html><head><title>w394a</title></head><body><div id=t>hello</div></body></html>", "http://w394a.example/", null, true, "text/html", "", "", "")"#,
        );
        assert_eq!(out, "[]", "load_document result/err = {out}");

        let seen = eval(
            &mut ctx,
            r#"(function(){
                const d = document;
                return [typeof window, d.title, d.body ? d.body.children.length : -1,
                        typeof setTimeout, typeof localStorage, typeof navigator,
                        typeof Event, typeof HTMLElement].join('|');
            })()"#,
        );
        assert_eq!(
            seen,
            "object|w394a|1|function|object|object|function|function",
            "page-harness surface = {seen}"
        );
        assert_eq!(
            eval(&mut ctx, "String(globalThis[Symbol.for('kyvelix.internal')].__kyGlobalBaseline.indexOf('w394aFpExtra') >= 0)"),
            "true",
            "unit-materialized extra must enter the cdp baseline"
        );
    }
}