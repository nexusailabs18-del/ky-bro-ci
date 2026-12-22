//! KYVELIX-W474A — run the W396A identity probe against a prelude file.
//! Env: W474A_PRELUDE_FILE, W474A_MOCK_FILE, W474A_PROBE_FILE, W474A_ENGINE=quickjs|jsc

use jsrt::engine::{JsContextHandle, JsEngine, JsRuntimeHandle, RuntimeOptions};

fn eval_json(ctx: &mut dyn JsContextHandle, code: &str, file: &str) -> String {
    let v = ctx.eval_and_run_jobs(code, file).unwrap_or_else(|e| panic!("{file}: {e}"));
    v.to_json().as_str().unwrap_or_default().to_string()
}

fn main() {
    let prelude = std::fs::read_to_string(std::env::var("W474A_PRELUDE_FILE").unwrap()).unwrap();
    let mock = std::fs::read_to_string(std::env::var("W474A_MOCK_FILE").unwrap()).unwrap();
    let probe = std::fs::read_to_string(std::env::var("W474A_PROBE_FILE").unwrap()).unwrap();
    let engine_name = std::env::var("W474A_ENGINE").unwrap_or_else(|_| "quickjs".into());
    let (mut ctx, engine): (Box<dyn JsContextHandle>, Box<dyn JsEngine>) = match engine_name.as_str() {
        "quickjs" => {
            let e = jsrt::backends::quickjs::QuickJsEngine;
            let rt = e.new_runtime(RuntimeOptions::default()).expect("qjs runtime");
            let ctx = rt.new_context().expect("qjs context");
            (ctx, Box::new(e))
        }
        "jsc" => {
            let e = jsrt::backends::jsc::JscEngine::new().expect("jsc engine");
            let rt = e.new_runtime(RuntimeOptions::default()).expect("jsc runtime");
            let ctx = rt.new_context().expect("jsc context");
            (ctx, Box::new(e))
        }
        other => panic!("unknown engine {other}"),
    };
    let _ = eval_json(&mut *ctx, &mock, "mock.js");
    let bc = engine.compile_prelude(&mut *ctx, &prelude, "fingerprint-prelude.js").expect("compile");
    engine.install_prelude(&mut *ctx, bc.as_ref(), &prelude).expect("install");
    if let Ok(code) = std::env::var("W474A_EVAL") {
        let r = ctx.eval_and_run_jobs(&code, "eval.js");
        match r {
            Ok(v) => println!("EVAL_OK {}", v.to_json()),
            Err(e) => println!("EVAL_ERR {e}"),
        }
        return;
    }
    let _ = eval_json(&mut *ctx, &probe, "w396-probe.js");
    let out = eval_json(&mut *ctx, "JSON.stringify(globalThis.__w396_probe_out)", "probe-out.js");
    println!("{out}");
}
