//! KYVELIX-W377A — lazy dom-prelude unit on the QuickJS backend.
//!
//! Pins that the W361A lazy-unit installer now serves the default backend:
//! a monolithic `globalThis.Event = (function(){ … })()` prelude installs
//! as getters, the first gated read runs the unit exactly once, the deferred
//! globals + extras materialize, and failures roll back.

use jsrt::engine::{JsContextHandle, JsEngine, RuntimeOptions};

fn world() -> Box<dyn JsContextHandle> {
    jsrt::backends::quickjs::QuickJsEngine
        .new_runtime(RuntimeOptions::default())
        .expect("quickjs runtime")
        .new_context()
        .expect("quickjs context")
}

fn eval_str(ctx: &mut dyn JsContextHandle, expr: &str) -> String {
    let code = format!("String({expr})");
    let v = ctx.eval_and_run_jobs(&code, "w377a-probe.js").expect("eval");
    let raw = v.to_json();
    raw.as_str().unwrap_or_default().to_string()
}

fn prelude() -> String {
    // A realistic carrier shape: small Tier-1 helper body + one monolithic
    // initializer that defines several globals, padded past the 32 KiB
    // lazy-unit threshold with a string table (cheap to compile, like the
    // real prelude's encoding tables).
    let mut pad = String::from("var pad = '");
    for _ in 0..4000 {
        pad.push_str("0123456789abcdef");
    }
    pad.push_str("';");
    format!(
        "'use strict';\n\
         const __kyInt = globalThis[Symbol.for('kyvelix.internal')] || (globalThis[Symbol.for('kyvelix.internal')] = Object.create(null));\n\
         function __helper(x) {{ return x + 1; }}\n\
         globalThis.Event = (function () {{\n\
           {pad}\n\
           let fired = 0;\n\
           globalThis.Event = class Event {{ constructor(t) {{ this.type = t; }} }};\n\
           globalThis.document = {{ nodeType: 9, _pad: pad.length, tag: 'doc' }};\n\
           globalThis.Element = class Element {{ constructor() {{ fired = __helper(fired); }} }};\n\
           globalThis.Worker = class Worker {{ constructor() {{}} }};\n\
           globalThis.HTMLDialogElement = class HTMLDialogElement {{ constructor() {{}} }};\n\
           Object.defineProperty(globalThis, 'WebGLRenderingContext', {{ value: class WebGLRenderingContext {{ constructor() {{}} }}, writable: true, configurable: true, enumerable: true }});\n\
           __kyInt.ran = (__kyInt.ran || 0) + 1;\n\
           return globalThis.Event;\n\
         }})();\n"
    )
}

#[test]
fn w377a_quickjs_lazy_unit_install_and_fire_once() {
    let src = prelude();
    let mut c = world();
    let _ = c
        .eval_and_run_jobs("globalThis[Symbol.for('kyvelix.internal')] = Object.create(null);", "setup")
        .unwrap();
    let n = jsrt::install_lazy_prelude_unit(&mut *c, &src, &["globalThis[Symbol.for('kyvelix.internal')].extra = 'ran';"])
        .expect("quickjs lazy unit should install");
    assert!(n >= 5, "gated globals = {n}");

    let ran0 = eval_str(&mut *c, "String(globalThis[Symbol.for('kyvelix.internal')].ran)");
    assert_eq!(ran0, "undefined", "after install");
    let ran1 = eval_str(&mut *c, "String('document' in globalThis)");
    assert_eq!(ran1, "true");
    let ran2 = eval_str(&mut *c, "String(globalThis[Symbol.for('kyvelix.internal')].ran)");
    assert_eq!(ran2, "undefined", "after in");
    let ran3 = eval_str(&mut *c, "typeof Object.getOwnPropertyDescriptor(globalThis, 'document').get");
    assert_eq!(ran3, "function");
    let ran = eval_str(&mut *c, "String(globalThis[Symbol.for('kyvelix.internal')].ran)");
    assert_eq!(ran, "undefined", "after descriptor");

    // First read fires the unit exactly once and the value materializes.
    let out = eval_str(
        &mut *c,
        "(function(){ const d = document; return [d.tag, d.nodeType, typeof Event, typeof WebGLRenderingContext, globalThis[Symbol.for('kyvelix.internal')].extra, globalThis[Symbol.for('kyvelix.internal')].ran].join(','); })()",
    );
    assert_eq!(out, "doc,9,function,function,ran,1");

    // Second read: no re-fire.
    let out2 = eval_str(&mut *c, "globalThis[Symbol.for('kyvelix.internal')].ran");
    assert_eq!(out2, "1");
}

#[test]
fn w377a_quickjs_lazy_unit_rejects_small_initializer() {
    let mut c = world();
    let _ = c
        .eval_and_run_jobs("globalThis[Symbol.for('kyvelix.internal')] = Object.create(null);", "setup")
        .unwrap();
    let src = "globalThis.small = (function () { globalThis.small = 1; return 1; })();";
    let err = jsrt::install_lazy_prelude_unit(&mut *c, src, &[]).unwrap_err();
    assert!(err.contains("no lazy unit"), "err = {err}");
    // Fail closed: no getter was left behind.
    assert_eq!(eval_str(&mut *c, "globalThis.small === undefined"), "true");
}

#[test]
fn w377a_quickjs_lazy_unit_load_document_forwarder() {
    let src = prelude();
    let mut c = world();
    let _ = c
        .eval_and_run_jobs("globalThis[Symbol.for('kyvelix.internal')] = Object.create(null);", "setup")
        .unwrap();
    jsrt::install_lazy_prelude_unit(&mut *c, &src, &[]).expect("install");
    // The W356A regression shape: cdp calls the internal load-document
    // during navigation. With the prelude deferred the forwarding stub must
    // fire the unit and reach the real implementation.
    let out = eval_str(
        &mut *c,
        "globalThis[Symbol.for('kyvelix.internal')].__kyvelix_load_document('x','y')",
    );
    // The synthetic prelude has no real load_document: the forwarder fires
    // the unit and returns the fail-closed empty list.
    assert_eq!(out, "[]");
    // ... and the unit did run (document now materialized).
    assert_eq!(eval_str(&mut *c, "globalThis[Symbol.for('kyvelix.internal')].ran"), "1");
}
#[cfg(feature = "backend-jsc")]
mod jsc_unit {
    use super::prelude;
    use jsrt::backends::jsc::{JscEngine, JscRuntime};
    use jsrt::engine::JsContextHandle;

    fn jsc_world() -> jsrt::backends::jsc::JscContext {
        let _engine = JscEngine::new().expect("jsc engine");
        JscRuntime::new().new_context_concrete().expect("jsc context")
    }

    fn eval_str(ctx: &mut dyn JsContextHandle, expr: &str) -> String {
        let code = format!("String({expr})");
        let v = ctx.eval_and_run_jobs(&code, "w377a-jsc-probe.js").expect("eval");
        v.to_json().as_str().unwrap_or_default().to_string()
    }

    #[test]
    fn w377a_jsc_lazy_unit_fire_once_and_forwarder() {
        let src = prelude();
        let mut c = jsc_world();
        let _ = c.eval_and_run_jobs(
            "globalThis[Symbol.for('kyvelix.internal')] = Object.create(null);",
            "setup",
        );
        let n = jsrt::install_lazy_prelude_unit(&mut c, &src, &[])
            .expect("jsc lazy unit should install");
        assert!(n >= 5, "gated={n}");
        assert_eq!(
            eval_str(&mut c, "String('document' in globalThis) + '|' + String(globalThis[Symbol.for('kyvelix.internal')].ran)"),
            "true|undefined"
        );
        assert_eq!(
            eval_str(&mut c, "(function(){ const d = document; return d.tag + '|' + globalThis[Symbol.for('kyvelix.internal')].ran; })()"),
            "doc|1"
        );
    }

    #[test]
    fn w377a_jsc_lazy_unit_load_document_forwarder() {
        let src = prelude();
        let mut c = jsc_world();
        let _ = c.eval_and_run_jobs(
            "globalThis[Symbol.for('kyvelix.internal')] = Object.create(null);",
            "setup",
        );
        jsrt::install_lazy_prelude_unit(&mut c, &src, &[]).expect("install");
        assert_eq!(
            eval_str(&mut c, "globalThis[Symbol.for('kyvelix.internal')].__kyvelix_load_document('x','y')"),
            "[]"
        );
        assert_eq!(eval_str(&mut c, "globalThis[Symbol.for('kyvelix.internal')].ran"), "1");
    }
}

/// W377A (3): the compiled prelude artifact is process-wide and Arc-shared
/// across worlds — no per-tab copy and no shared mutable page state (each
/// world still gets its own deserialized bytecode objects at install).
#[test]
fn w377a_compiled_prelude_artifact_is_arc_shared_across_worlds() {
    use std::sync::Arc;
    let src = "globalThis.__w377a_shared = (function(){ return { n: 42 }; })();";
    let mut a = world();
    let mut b = world();
    let ea = jsrt::snapshot::compile_cached(&mut *a, src, "shared.js").expect("compile a");
    let eb = jsrt::snapshot::compile_cached(&mut *b, src, "shared.js").expect("compile b");
    assert!(Arc::ptr_eq(&ea, &eb), "same source must share one Arc artifact");
    // The artifact is immutable bytecode: installing into one world cannot
    // contaminate the other.
    jsrt::snapshot::install_for_handle(&mut *a, &ea, src).expect("install a");
    assert_eq!(eval_str(&mut *a, "globalThis.__w377a_shared.n"), "42");
    assert_eq!(eval_str(&mut *b, "typeof globalThis.__w377a_shared"), "undefined");
    assert_eq!(eb.bytecode_len(), ea.bytecode_len());
    let _ = Arc::strong_count(&ea);
}
