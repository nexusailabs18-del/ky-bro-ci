//! KYVELIX-W500A — verify a custom error property survives host→JS and
//! JS→host (`eval_script`) round-trips on QuickJS (and JSC when built).

use jsrt::engine::{JsContextHandle, JsEngine, JsRuntimeHandle, RuntimeOptions};
use jsrt::{eval_script_host, HostError};
use serde_json::{json, Value};

fn run(label: &str, mut ctx: Box<dyn JsContextHandle>, _rt: Box<dyn JsRuntimeHandle>) {
    // Host→JS: host fn returns a structured error envelope.
    ctx.register_fn(
        "host_throw",
        0,
        Box::new(|_ctx, _args| {
            Err(HostError::new("Error", "host unsupported")
                .with_prop("__kyNativeUnsupported", json!(true))
                .with_prop("code", json!("E_HOST"))
                .to_envelope())
        }),
    )
    .expect("register host_throw");

    // JS→host→JS: eval_script hook preserves the thrown error's props.
    ctx.register_fn(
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

    let out = ctx
        .eval(
            r#"(function(){
                var r = {};
                try { host_throw(); } catch (e) {
                    r.host = {name:e.name, message:e.message, unsupported:e.__kyNativeUnsupported, code:e.code};
                }
                try {
                    __kyvelix_eval_script(
                        "throw Object.assign(new Error('page unsupported'), " +
                        "{__kyNativeUnsupported: true, code: 'E_PAGE'});"
                    );
                } catch (e) {
                    r.page = {name:e.name, message:e.message, unsupported:e.__kyNativeUnsupported, code:e.code};
                }
                return JSON.stringify(r);
            })()"#,
            "w500a-example.js",
        )
        .expect("eval");
    let raw = out.to_json();
    let s = raw.as_str().expect("string result");
    let v: Value = serde_json::from_str(s).expect("json");
    assert_eq!(v["host"]["unsupported"], json!(true), "{label}: {v}");
    assert_eq!(v["host"]["code"], json!("E_HOST"), "{label}: {v}");
    assert_eq!(v["page"]["unsupported"], json!(true), "{label}: {v}");
    assert_eq!(v["page"]["code"], json!("E_PAGE"), "{label}: {v}");
    println!("W500A_ROUNDTRIP_PASS {label} {v}");
}

fn main() {
    let rt = jsrt::backends::quickjs::QuickJsEngine
        .new_runtime(RuntimeOptions::default())
        .expect("quickjs runtime");
    let ctx = rt.new_context().expect("quickjs context");
    run("quickjs", ctx, rt);

    #[cfg(feature = "backend-jsc")]
    {
        let rt = jsrt::backends::jsc::JscEngine::new()
            .expect("JscEngine::new")
            .new_runtime(RuntimeOptions::default())
            .expect("jsc runtime");
        let ctx = rt.new_context().expect("jsc context");
        run("jsc", ctx, rt);
    }
}
