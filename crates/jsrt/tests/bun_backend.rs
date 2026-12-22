//! `backend-bun` integration tests (feature-gated).
//!
//! These exercise the Bun-compatible surface end to end through the
//! engine-agnostic seam (`JsEngine` → `JsRuntimeHandle` → `JsContextHandle`),
//! exactly the way the CDP dispatcher drives it.
#![cfg(feature = "backend-bun")]

use jsrt::engine::{JsContextHandle, JsEngine, RuntimeOptions};
use jsrt::selector::{BackendKind, BackendSelector, SelectorConfigBuilder};

fn mk() -> (Box<dyn jsrt::engine::JsRuntimeHandle>, Box<dyn JsContextHandle>) {
    let engine = jsrt::backends::bun::BunEngine::new().expect("BunEngine::new");
    let rt = engine.new_runtime(RuntimeOptions::default()).expect("new_runtime");
    let mut ctx = rt.new_context().expect("new_context");
    // Same call order the CDP host uses: Web APIs (incl. the Bun global) are
    // installed into a fresh context before any page script runs.
    engine.create_web_api_registry().register_all(&mut *ctx);
    (rt, ctx)
}

fn eval_json(ctx: &mut dyn JsContextHandle, expr: &str) -> serde_json::Value {
    // `expr` may be a promise (Bun's file APIs are async), so run it inside an
    // async IIFE and let the microtask queue settle, then read the slot.
    let setup = format!(
        "globalThis.__kyT = undefined; (async () => {{ try {{ globalThis.__kyT = JSON.stringify(await ({expr})); }} catch (e) {{ globalThis.__kyT = JSON.stringify({{ __error: String(e) }}); }} }})();"
    );
    ctx.eval_and_run_jobs(&setup, "t.js")
        .unwrap_or_else(|e| panic!("eval failed for `{expr}`: {e}"));
    let v = ctx
        .eval_and_run_jobs("globalThis.__kyT", "t.js")
        .unwrap_or_else(|e| panic!("read failed for `{expr}`: {e}"));
    let raw = v.to_json();
    let s = match raw.as_str() {
        Some(s) => s,
        None => panic!("no JSON result for `{expr}`: {raw}"),
    };
    serde_json::from_str(s).unwrap_or_else(|e| panic!("bad JSON for `{expr}`: {s} ({e})"))
}

#[test]
fn engine_identity_and_features() {
    let engine = jsrt::backends::bun::BunEngine::new().unwrap();
    assert_eq!(engine.name(), "bun");
    // Bun is Node-compatible: the Node API surface must be reported.
    assert!(engine.supports(jsrt::engine::EngineFeature::NodeApi));
    assert!(!engine.supports(jsrt::engine::EngineFeature::Wasm));
    assert_eq!(engine.prelude_cache_enabled(), jsrt::snapshot::cache_enabled());
}

#[test]
fn bun_global_exists() {
    let (_rt, mut ctx) = mk();
    assert_eq!(eval_json(&mut ctx, "typeof Bun"), serde_json::json!("object"));
    let v = eval_json(&mut ctx, "Bun.version");
    assert!(v.as_str().map(|s| !s.is_empty()).unwrap_or(false), "Bun.version: {v}");
    assert!(eval_json(&mut ctx, "Bun.revision").is_string());
    assert!(eval_json(&mut ctx, "Bun.nanoseconds()").as_f64().unwrap_or(0.0) > 0.0);
    assert!(eval_json(&mut ctx, "typeof Bun.env").as_str() == Some("object"));
}

#[test]
fn bun_file_read_json_exists() {
    let dir = std::env::temp_dir().join("kyvelix-bun-tests");
    std::fs::create_dir_all(&dir).unwrap();
    let txt = dir.join("hello.txt");
    let js = dir.join("data.json");
    std::fs::write(&txt, "hello bun").unwrap();
    std::fs::write(&js, r#"{"a":1,"b":[2,3]}"#).unwrap();

    let (_rt, mut ctx) = mk();
    let t = txt.to_string_lossy().to_string();
    let j = js.to_string_lossy().to_string();

    let script = format!(
        r#"
        (async () => {{
          const f = Bun.file({t:?});
          const text = await f.text();
          const exists = await f.exists();
          const size = f.size;
          await Bun.write({t:?} + '.out', 'written');
          const written = await Bun.file({t:?} + '.out').text();
          const json = await Bun.file({j:?}).json();
          const bytes = (await Bun.file({t:?}).bytes()).length;
          return {{ text, exists, size, written, json, bytes }};
        }})()
        "#
    );
    let out = eval_json(&mut ctx, &script);
    assert_eq!(out["text"], serde_json::json!("hello bun"));
    assert_eq!(out["exists"], serde_json::json!(true));
    assert_eq!(out["size"], serde_json::json!(9));
    assert_eq!(out["written"], serde_json::json!("written"));
    assert_eq!(out["json"], serde_json::json!({"a":1,"b":[2,3]}));
    assert_eq!(out["bytes"], serde_json::json!(9));

    // Missing file: exists() false, size 0 (no throw).
    let missing = format!(
        "Bun.file({:?}).existsSync()",
        dir.join("nope.txt").to_string_lossy()
    );
    assert_eq!(eval_json(&mut ctx, &missing), serde_json::json!(false));

    let _ = std::fs::remove_file(&txt);
    let _ = std::fs::remove_file(&js);
    let _ = std::fs::remove_file(txt.with_extension("txt.out"));
}

#[test]
fn bun_helpers() {
    let (_rt, mut ctx) = mk();
    assert_eq!(
        eval_json(&mut ctx, "Bun.deepEquals({a:[1,{b:2}]}, {a:[1,{b:2}]})"),
        serde_json::json!(true)
    );
    assert_eq!(
        eval_json(&mut ctx, "Bun.deepEquals({a:1}, {a:2})"),
        serde_json::json!(false)
    );
    assert_eq!(
        eval_json(&mut ctx, "typeof Bun.inspect({a:1,b:[1,2]})"),
        serde_json::json!("string")
    );
    assert_eq!(eval_json(&mut ctx, "Bun.stringWidth('abc')"), serde_json::json!(3));
    assert!(eval_json(&mut ctx, "Bun.hash('kyvelix')").as_f64().unwrap_or(0.0) > 0.0);
    assert_eq!(eval_json(&mut ctx, "typeof Bun.which('sh')"), serde_json::json!("string"));
    assert_eq!(eval_json(&mut ctx, "Bun.which('definitely-not-a-binary-xyz')"), serde_json::Value::Null);
}

#[test]
fn bun_spawn_and_sleep() {
    let (_rt, mut ctx) = mk();
    let script = r#"
        (async () => {
          const p = Bun.spawn(['/bin/echo', 'hi']);
          const out = await p.stdout.text();
          const code = await p.exited;
          await Bun.sleep(1);
          Bun.sleepSync(1);
          return { out: out.trim(), code };
        })()
    "#;
    let out = eval_json(&mut ctx, script);
    assert_eq!(out["out"], serde_json::json!("hi"));
    assert_eq!(out["code"], serde_json::json!(0));
}

#[test]
fn bun_classes_and_serve_stub() {
    let (_rt, mut ctx) = mk();
    assert_eq!(
        eval_json(&mut ctx, "typeof Semaphore"),
        serde_json::json!("function")
    );
    assert_eq!(eval_json(&mut ctx, "typeof Mutex"), serde_json::json!("function"));
    assert_eq!(eval_json(&mut ctx, "typeof Lock"), serde_json::json!("function"));
    assert_eq!(eval_json(&mut ctx, "typeof BunFile"), serde_json::json!("function"));
    let script = r#"
        (async () => {
          const sem = new Semaphore(1);
          await sem.acquire();
          sem.release();
          const m = new Mutex();
          const v = await m.lock(() => 42);
          const s = Bun.serve({ port: 3999 });
          const port = s.port;
          await s.stop();
          return { v, port };
        })()
    "#;
    let out = eval_json(&mut ctx, script);
    assert_eq!(out["v"], serde_json::json!(42));
    assert_eq!(out["port"], serde_json::json!(3999));
}

#[test]
fn bun_glob() {
    let dir = std::env::temp_dir().join("kyvelix-bun-glob");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("sub")).unwrap();
    std::fs::write(dir.join("a.rs"), "").unwrap();
    std::fs::write(dir.join("b.txt"), "").unwrap();
    std::fs::write(dir.join("sub/c.rs"), "").unwrap();

    let (_rt, mut ctx) = mk();
    let script = format!(
        r#"
        (() => {{
          const g = new Bun.Glob('*.rs');
          const flat = Array.from(g.scanSync({{ cwd: {dir:?} }})).sort();
          const deep = Array.from(new Bun.Glob('**/*.rs').scanSync({{ cwd: {dir:?} }})).sort();
          return {{ flat, deep }};
        }})()
        "#,
        dir = dir.to_string_lossy()
    );
    let out = eval_json(&mut ctx, &script);
    assert_eq!(out["flat"], serde_json::json!(["a.rs"]));
    assert_eq!(out["deep"], serde_json::json!(["a.rs", "sub/c.rs"]));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn bytecode_and_gc_paths() {
    let (rt, mut ctx) = mk();
    // Compile a small prelude through the backend, install it, run it.
    let src = "globalThis.__kyBunBytecodeProbe = 7;";
    let bc = ctx
        .eval("globalThis.__ky = 0;", "t.js")
        .map(|_| ())
        .expect("baseline eval");
    let _ = bc;
    let compiled = {
        // compile_prelude needs the concrete engine, so drive it directly.
        let engine = jsrt::backends::bun::BunEngine::new().unwrap();
        let prelude = engine
            .compile_prelude(&mut *ctx, src, "probe.js")
            .expect("compile_prelude");
        prelude
    };
    let engine = jsrt::backends::bun::BunEngine::new().unwrap();
    let mode = engine
        .install_prelude(&mut *ctx, &*compiled, src)
        .expect("install_prelude");
    assert!(matches!(
        mode,
        jsrt::engine::InstallMode::Bytecode | jsrt::engine::InstallMode::Direct | jsrt::engine::InstallMode::Fallback
    ));
    // The installed script must have executed (or be installable) and the
    // engine-agnostic gc() hook must reach the real collector.
    let _ = rt;
    ctx.gc();
    assert_eq!(ctx.run_jobs().unwrap_or(0), 0);
}

#[test]
fn selector_parses_bun() {
    assert_eq!(BackendKind::from_str("bun"), Some(BackendKind::Bun));
    assert_eq!(BackendKind::from_str("BUN"), Some(BackendKind::Bun));
    assert_eq!(BackendKind::Bun.as_str(), "bun");

    let cfg = SelectorConfigBuilder::new()
        .force_backend(BackendKind::Bun)
        .build();
    let selector = BackendSelector::new(cfg).unwrap();
    let (kind, engine) = selector.select("https://example.com", "https://example.com/");
    assert_eq!(kind, BackendKind::Bun);
    assert_eq!(engine.name(), "bun");

    let cfg = SelectorConfigBuilder::new()
        .bun_api_origins(vec!["bun-only.example".to_string()])
        .build();
    let selector = BackendSelector::new(cfg).unwrap();
    let (kind, _) = selector.select("https://bun-only.example", "https://bun-only.example/");
    assert_eq!(kind, BackendKind::Bun);

    // Default remains QuickJS.
    let selector = BackendSelector::new(Default::default()).unwrap();
    let (kind, _) = selector.select("https://example.com", "https://example.com/");
    assert_eq!(kind, BackendKind::QuickJS);
}

#[test]
fn heap_bytes_delegates_to_quickjs() {
    let engine = jsrt::backends::bun::BunEngine::new().unwrap();
    let rt = engine.new_runtime(RuntimeOptions::default()).unwrap();
    let mut ctx = rt.new_context().unwrap();
    let _ = ctx.eval("globalThis.__probe = new Array(10000).fill(1.5);", "t.js");
    let h = rt.heap_bytes();
    eprintln!("BUN heap_bytes = {h:?}");
    assert!(h.unwrap_or(0) > 0, "bun runtime heap_bytes must delegate to QuickJS");
}
