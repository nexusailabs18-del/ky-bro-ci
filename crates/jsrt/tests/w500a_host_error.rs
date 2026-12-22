//! KYVELIX-W500A — host-fn error propagation across the host→JS boundary.
//!
//! Verifies the structured `{"__kyError":{name,message,stack?,props?}}`
//! envelope on both QuickJS and JSC: custom properties (e.g.
//! `__kyNativeUnsupported`, `code`) survive host→JS, nested eval errors
//! propagate, and JS→host→JS round-trips through `eval_script_host`.

use jsrt::engine::{JsContextHandle, JsEngine, JsRuntimeHandle, RuntimeOptions};
use jsrt::{eval_script_host, HostError};
use serde_json::{json, Value};

struct World {
    ctx: Box<dyn JsContextHandle>,
    _rt: Box<dyn JsRuntimeHandle>,
}

impl World {
    fn quickjs() -> Self {
        let rt = jsrt::backends::quickjs::QuickJsEngine
            .new_runtime(RuntimeOptions::default())
            .expect("quickjs runtime");
        let ctx = rt.new_context().expect("quickjs context");
        Self { ctx, _rt: rt }
    }

    #[cfg(feature = "backend-jsc")]
    fn jsc() -> Self {
        let rt = jsrt::backends::jsc::JscEngine::new()
            .expect("JscEngine::new")
            .new_runtime(RuntimeOptions::default())
            .expect("jsc runtime");
        let ctx = rt.new_context().expect("jsc context");
        Self { ctx, _rt: rt }
    }

    fn eval_json(&mut self, code: &str) -> Value {
        let v = self
            .ctx
            .eval(code, "w500a.js")
            .unwrap_or_else(|e| panic!("eval failed: {e}\ncode: {code}"));
        let raw = v.to_json();
        match raw {
            Value::String(s) => serde_json::from_str(&s)
                .unwrap_or_else(|e| panic!("bad JSON `{s}`: {e}")),
            other => other,
        }
    }

    fn register_eval_script(&mut self) {
        self.ctx
            .register_fn(
                "__kyvelix_eval_script",
                1,
                Box::new(|ctx, args| {
                    let code = args
                        .first()
                        .map(|a| a.to_display_string())
                        .unwrap_or_default();
                    match eval_script_host(ctx, &code, "frame-script.js") {
                        Ok(_) => Ok(Value::Null),
                        Err(envelope) => Err(envelope),
                    }
                }),
            )
            .expect("register __kyvelix_eval_script");
    }
}

fn check_host_error_envelope(w: &mut World) {
    w.ctx
        .register_fn(
            "throw_custom",
            0,
            Box::new(|_ctx, _args| {
                Err(HostError::new("Error", "native-dom unsupported: foo")
                    .with_prop("__kyNativeUnsupported", json!(true))
                    .with_prop("code", json!("E_UNSUPPORTED"))
                    .with_prop("detail", json!({ "a": 1 }))
                    .with_stack("custom-stack")
                    .to_envelope())
            }),
        )
        .expect("register throw_custom");

    let out = w.eval_json(
        r#"(function(){
            try { throw_custom(); return JSON.stringify({threw:false}); }
            catch (e) {
                return JSON.stringify({
                    threw: true,
                    isError: e instanceof Error,
                    name: e.name,
                    message: e.message,
                    unsupported: e.__kyNativeUnsupported,
                    code: e.code,
                    detail: e.detail,
                    stack: e.stack
                });
            }
        })()"#,
    );
    assert_eq!(out["threw"], json!(true));
    assert_eq!(out["isError"], json!(true));
    assert_eq!(out["name"], json!("Error"));
    assert_eq!(out["message"], json!("native-dom unsupported: foo"));
    assert_eq!(out["unsupported"], json!(true));
    assert_eq!(out["code"], json!("E_UNSUPPORTED"));
    assert_eq!(out["detail"], json!({ "a": 1 }));
    assert_eq!(out["stack"], json!("custom-stack"));
}

fn check_plain_string_error(w: &mut World, expect_internal: bool) {
    w.ctx
        .register_fn(
            "fail_plain",
            0,
            Box::new(|_ctx, _args| Err("boom".to_string())),
        )
        .expect("register fail_plain");
    let out = w.eval_json(
        r#"(function(){
            try { fail_plain(); return JSON.stringify({threw:false}); }
            catch (e) {
                return JSON.stringify({threw:true, isError:e instanceof Error, name:e.name, message:e.message});
            }
        })()"#,
    );
    assert_eq!(out["threw"], json!(true));
    assert_eq!(out["isError"], json!(true));
    assert!(out["message"].as_str().unwrap_or("").contains("boom"), "{out}");
    if expect_internal {
        assert_eq!(out["name"], json!("InternalError"), "{out}");
        assert!(out["message"].as_str().unwrap_or("").contains("host function error: boom"), "{out}");
    } else {
        assert_eq!(out["name"], json!("Error"), "{out}");
        assert_eq!(out["message"], json!("boom"), "{out}");
    }
}

fn check_malformed_envelope_falls_back(w: &mut World) {
    w.ctx
        .register_fn(
            "fail_malformed",
            0,
            Box::new(|_ctx, _args| Err("{\"__kyError\": 123}".to_string())),
        )
        .expect("register fail_malformed");
    let out = w.eval_json(
        r#"(function(){
            try { fail_malformed(); return JSON.stringify({threw:false}); }
            catch (e) { return JSON.stringify({threw:true, message:e.message}); }
        })()"#,
    );
    assert_eq!(out["threw"], json!(true));
    assert!(out["message"].as_str().unwrap_or("").contains("__kyError"), "{out}");
}

fn check_register_fn_js_envelope(w: &mut World) {
    w.ctx
        .register_fn_js(
            "live_fail",
            0,
            Box::new(|_ctx, _args| {
                Err(HostError::new("TypeError", "live failure")
                    .with_prop("__kyNativeUnsupported", json!(true))
                    .with_prop("code", json!("E_LIVE"))
                    .to_envelope())
            }),
        )
        .expect("register live_fail");
    let out = w.eval_json(
        r#"(function(){
            try { live_fail(); return JSON.stringify({threw:false}); }
            catch (e) {
                return JSON.stringify({
                    threw:true, isError:e instanceof Error, name:e.name, message:e.message,
                    unsupported:e.__kyNativeUnsupported, code:e.code
                });
            }
        })()"#,
    );
    assert_eq!(out["threw"], json!(true));
    assert_eq!(out["isError"], json!(true));
    assert_eq!(out["name"], json!("TypeError"));
    assert_eq!(out["message"], json!("live failure"));
    assert_eq!(out["unsupported"], json!(true));
    assert_eq!(out["code"], json!("E_LIVE"));
}

fn check_nested_eval_error_propagates(w: &mut World) {
    w.register_eval_script();
    w.ctx
        .register_fn(
            "inner_throw",
            0,
            Box::new(|_ctx, _args| {
                Err(HostError::new("Error", "inner failure")
                    .with_prop("__kyNativeUnsupported", json!(true))
                    .with_prop("code", json!("E_INNER"))
                    .to_envelope())
            }),
        )
        .expect("register inner_throw");
    let out = w.eval_json(
        r#"(function(){
            try { __kyvelix_eval_script("inner_throw()"); return JSON.stringify({threw:false}); }
            catch (e) {
                return JSON.stringify({
                    threw:true, isError:e instanceof Error, name:e.name, message:e.message,
                    unsupported:e.__kyNativeUnsupported, code:e.code
                });
            }
        })()"#,
    );
    assert_eq!(out["threw"], json!(true));
    assert_eq!(out["isError"], json!(true));
    assert_eq!(out["name"], json!("Error"));
    assert_eq!(out["message"], json!("inner failure"));
    assert_eq!(out["unsupported"], json!(true));
    assert_eq!(out["code"], json!("E_INNER"));
}

fn check_js_to_host_to_js_roundtrip(w: &mut World) {
    w.register_eval_script();
    let out = w.eval_json(
        r#"(function(){
            try {
                __kyvelix_eval_script(
                    "var __w500_marker = 7; throw Object.assign(new Error('page boom'), " +
                    "{__kyNativeUnsupported: true, code: 'E_PAGE', extra: {n: 7}});"
                );
                return JSON.stringify({threw:false});
            } catch (e) {
                return JSON.stringify({
                    threw:true, isError:e instanceof Error, name:e.name, message:e.message,
                    unsupported:e.__kyNativeUnsupported, code:e.code, extra:e.extra
                });
            }
        })()"#,
    );
    assert_eq!(out["threw"], json!(true));
    assert_eq!(out["isError"], json!(true));
    assert_eq!(out["name"], json!("Error"));
    assert_eq!(out["message"], json!("page boom"));
    assert_eq!(out["unsupported"], json!(true));
    assert_eq!(out["code"], json!("E_PAGE"));
    assert_eq!(out["extra"], json!({ "n": 7 }));
}

fn check_eval_script_host_direct(w: &mut World) {
    // Direct Rust-side call: the thrown error's custom props come back in
    // the envelope, and a successful script still returns normally.
    let err = match eval_script_host(
        &mut *w.ctx,
        "throw Object.assign(new Error('direct'), {__kyNativeUnsupported: true, code: 'E_DIRECT'});",
        "frame-script.js",
    ) {
        Ok(_) => panic!("script must throw"),
        Err(e) => e,
    };
    let parsed = HostError::parse_envelope(&err).expect("envelope");
    assert_eq!(parsed.name, "Error");
    assert_eq!(parsed.message, "direct");
    assert_eq!(parsed.props.get("__kyNativeUnsupported"), Some(&json!(true)));
    assert_eq!(parsed.props.get("code"), Some(&json!("E_DIRECT")));

    let ok = eval_script_host(&mut *w.ctx, "globalThis.__w500_ok = 42;", "frame-script.js");
    assert!(ok.is_ok(), "successful eval must not error: {:?}", ok.err());
    let v = w.eval_json("globalThis.__w500_ok");
    assert_eq!(v, json!(42));
}

fn check_parse_envelope_flat_props() {
    let env = r#"{"__kyError":{"name":"Error","message":"m","__kyNativeUnsupported":true,"code":"E_FLAT"}}"#;
    let parsed = HostError::parse_envelope(env).expect("flat envelope");
    assert_eq!(parsed.name, "Error");
    assert_eq!(parsed.message, "m");
    assert_eq!(parsed.props.get("__kyNativeUnsupported"), Some(&json!(true)));
    assert_eq!(parsed.props.get("code"), Some(&json!("E_FLAT")));
    assert!(HostError::parse_envelope("plain string").is_none());
    assert!(HostError::parse_envelope("{\"other\":1}").is_none());
}

#[test]
fn quickjs_host_error_envelope_preserves_props() {
    let mut w = World::quickjs();
    check_host_error_envelope(&mut w);
}

#[test]
fn quickjs_plain_string_error_unchanged() {
    let mut w = World::quickjs();
    check_plain_string_error(&mut w, true);
}

#[test]
fn quickjs_malformed_envelope_falls_back() {
    let mut w = World::quickjs();
    check_malformed_envelope_falls_back(&mut w);
}

#[test]
fn quickjs_register_fn_js_envelope() {
    let mut w = World::quickjs();
    check_register_fn_js_envelope(&mut w);
}

#[test]
fn quickjs_nested_eval_error_propagates() {
    let mut w = World::quickjs();
    check_nested_eval_error_propagates(&mut w);
}

#[test]
fn quickjs_js_to_host_to_js_roundtrip() {
    let mut w = World::quickjs();
    check_js_to_host_to_js_roundtrip(&mut w);
}

#[test]
fn quickjs_eval_script_host_direct() {
    let mut w = World::quickjs();
    check_eval_script_host_direct(&mut w);
}

#[test]
fn parse_envelope_flat_props_and_plain_strings() {
    check_parse_envelope_flat_props();
}

#[cfg(feature = "backend-jsc")]
#[test]
fn jsc_host_error_envelope_preserves_props() {
    let mut w = World::jsc();
    check_host_error_envelope(&mut w);
}

#[cfg(feature = "backend-jsc")]
#[test]
fn jsc_plain_string_error_unchanged() {
    let mut w = World::jsc();
    check_plain_string_error(&mut w, false);
}

#[cfg(feature = "backend-jsc")]
#[test]
fn jsc_malformed_envelope_falls_back() {
    let mut w = World::jsc();
    check_malformed_envelope_falls_back(&mut w);
}

#[cfg(feature = "backend-jsc")]
#[test]
fn jsc_register_fn_js_envelope() {
    let mut w = World::jsc();
    check_register_fn_js_envelope(&mut w);
}

#[cfg(feature = "backend-jsc")]
#[test]
fn jsc_nested_eval_error_propagates() {
    let mut w = World::jsc();
    check_nested_eval_error_propagates(&mut w);
}

#[cfg(feature = "backend-jsc")]
#[test]
fn jsc_js_to_host_to_js_roundtrip() {
    let mut w = World::jsc();
    check_js_to_host_to_js_roundtrip(&mut w);
}

#[cfg(feature = "backend-jsc")]
#[test]
fn jsc_eval_script_host_direct() {
    let mut w = World::jsc();
    check_eval_script_host_direct(&mut w);
}
