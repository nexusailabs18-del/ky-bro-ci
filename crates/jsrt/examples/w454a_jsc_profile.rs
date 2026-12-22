//! KYVELIX-W454A — JSC world-init + host-call profile (crates/jsrt only).
//!
//! Read-only diagnostic. Replicates the CDP main-world build path on the real
//! prelude sources (console + dom + fp + extras + host fns + first document)
//! and reports per-stage ms + RSS + JSC heap for the first world and later
//! worlds, plus per-host-call overhead JSC vs QuickJS and JSScript sharing
//! across contexts in the shared group.
//!
//! Never prints prelude source; never writes to the repo.

use std::time::Instant;

use jsrt::backends::jsc::{JscContext, JscEngine, JscRuntime};
use jsrt::backends::quickjs::QuickJsRuntime;
use jsrt::engine::{JsContextHandle, JsEngine, JsRuntimeHandle};
use jsrt::runtime::{Runtime, RuntimeOptions};

fn rss_kib() -> u64 {
    if let Ok(text) = std::fs::read_to_string("/proc/self/smaps_rollup") {
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("Rss:") {
                if let Some(kb) = rest.trim().strip_suffix("kB") {
                    if let Ok(v) = kb.trim().parse::<u64>() {
                        return v;
                    }
                }
            }
        }
    }
    0
}

fn mb(kib: i64) -> f64 {
    kib as f64 / 1024.0
}

fn extract_raw_const(src: &str, name: &str) -> Option<String> {
    let needle = format!("const {name}: &str = r#\"");
    let start = src.find(&needle)? + needle.len();
    let rest = &src[start..];
    let end = rest.find("\"#;")?;
    Some(rest[..end].to_string())
}

fn extract_str_const(src: &str, name: &str) -> Option<String> {
    let needle = format!("const {name}: &str = \"");
    let start = src.find(&needle)? + needle.len();
    let rest = &src[start..];
    let end = rest.find("\";")?;
    Some(rest[..end].to_string())
}

fn hostfn_names(src: &str, out: &mut Vec<String>) {
    let bytes = src.as_bytes();
    let needle = b"__kyvelix_";
    let mut i = 0;
    while i + needle.len() <= bytes.len() {
        if &bytes[i..i + needle.len()] == needle {
            let mut j = i + needle.len();
            while j < bytes.len() && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_') {
                j += 1;
            }
            let name = &src[i..j];
            if !out.iter().any(|n| n == name) {
                out.push(name.to_string());
            }
            i = j;
        } else {
            i += 1;
        }
    }
}

struct Sources {
    console: String,
    dom: String,
    fp: String,
    sweep: String,
    canvas_repair: String,
    body_brand: String,
    dict_helpers: String,
    ua_push: String,
    names: Vec<String>,
}

fn load_sources() -> Sources {
    let dom = std::fs::read_to_string("crates/cdp/src/prelude.js").expect("read prelude.js");
    let dispatch = std::fs::read_to_string("crates/cdp/src/dispatch.rs").expect("read dispatch.rs");
    let console = extract_raw_const(&dispatch, "CONSOLE_PRELUDE_SRC").expect("console");
    let sweep = extract_str_const(&dispatch, "KY_SWEEP_JS").expect("sweep");
    let canvas_repair = extract_str_const(&dispatch, "KY_CANVAS_REPAIR_JS").expect("canvas");
    let body_brand = extract_raw_const(&dispatch, "BODY_BRAND_PATCH").expect("body");
    let dict_helpers = extract_raw_const(&dispatch, "DICT_LINK_HELPERS_JS").expect("dict");
    let profile = fp::persona::PersonaProfile::Chrome131Win11;
    let mut h: u64 = 0xcbf29ce484222325;
    for b in profile.name().as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    let persona = fp::persona::Persona::from_profile(profile, h);
    let fp = fp::prelude::fingerprint_prelude(&persona);
    let ua_push = format!(
        "try {{ (globalThis[Symbol.for('kyvelix.internal')]||(globalThis[Symbol.for('kyvelix.internal')]=Object.create(null))).__kyEffectiveUA = {q}; }} catch (e) {{}} \
         try {{ Object.defineProperty(navigator, 'userAgent', {{ value: {q}, configurable: true }}); }} catch (e) {{ if (globalThis.navigator) navigator.userAgent = {q}; }}",
        q = serde_json::to_string(&persona.user_agent).unwrap_or_default()
    );
    let mut names = Vec::new();
    hostfn_names(&dom, &mut names);
    hostfn_names(&console, &mut names);
    hostfn_names(&dispatch, &mut names);
    names.sort();
    Sources {
        console,
        dom,
        fp,
        sweep,
        canvas_repair,
        body_brand,
        dict_helpers,
        ua_push,
        names,
    }
}

fn register_hosts(ctx: &mut dyn JsContextHandle, s: &Sources) {
    let _ = ctx.register_fn(
        "__kyvelix_load_lazy_tables",
        0,
        Box::new(|_c, _a| Ok(serde_json::Value::Null)),
    );
    let _ = ctx.register_fn(
        "__kyvelix_perf_anchor",
        1,
        Box::new(|_c, _a| Ok(serde_json::Value::Null)),
    );
    for name in &s.names {
        if name == "__kyvelix_load_lazy_tables" || name == "__kyvelix_perf_anchor" {
            continue;
        }
        let _ = ctx.register_fn(name, 0, Box::new(|_c, _a| Ok(serde_json::Value::Null)));
    }
}

fn install(engine: &JscEngine, ctx: &mut JscContext, src: &str, name: &str) -> (f64, f64) {
    let t = Instant::now();
    let bc = engine
        .compile_prelude(ctx, src, name)
        .unwrap_or_else(|| panic!("compile_prelude({name}) returned None"));
    let compile_ms = t.elapsed().as_secs_f64() * 1000.0;
    let t = Instant::now();
    engine
        .install_prelude(ctx, bc.as_ref(), src)
        .unwrap_or_else(|e| panic!("install_prelude({name}): {e}"));
    let install_ms = t.elapsed().as_secs_f64() * 1000.0;
    (compile_ms, install_ms)
}

fn build_world(engine: &JscEngine, rt: &JscRuntime, s: &Sources, verbose: bool) -> JscContext {
    let mut prev_rss = rss_kib();
    let mut prev_heap = 0u64;
    let stage = |label: &str, t: Instant, ctx: Option<&JscContext>, prev_rss: &mut u64, prev_heap: &mut u64| {
        let ms = t.elapsed().as_secs_f64() * 1000.0;
        let rss = rss_kib();
        let heap = ctx.and_then(|c| c.heap_stats()).map(|h| h.heap_size).unwrap_or(0);
        if verbose {
            println!(
                "  {label:<22} ms={:7.2} rss={:7.2}MB (+{:6.2}) heap={:6.2}MB (+{:6.2})",
                ms,
                mb(rss as i64),
                mb(rss as i64 - *prev_rss as i64),
                heap as f64 / (1024.0 * 1024.0),
                (heap as i64 - *prev_heap as i64) as f64 / (1024.0 * 1024.0),
            );
        }
        *prev_rss = rss;
        *prev_heap = heap;
    };

    let t = Instant::now();
    let mut ctx = rt.new_context_concrete().expect("context");
    stage("context-create", t, Some(&ctx), &mut prev_rss, &mut prev_heap);

    let t = Instant::now();
    let registry = engine.create_web_api_registry();
    registry.register_all(&mut ctx as &mut dyn JsContextHandle);
    stage("api-registry", t, Some(&ctx), &mut prev_rss, &mut prev_heap);

    let t = Instant::now();
    let _ = ctx.register_fn(
        "__kyvelix_perf_anchor",
        1,
        Box::new(|_c, _a| Ok(serde_json::Value::Null)),
    );
    let _ = ctx.eval(&s.sweep, "ky-sweep");
    stage("perf-anchor+sweep", t, Some(&ctx), &mut prev_rss, &mut prev_heap);

    let t = Instant::now();
    let (c_ms, i_ms) = install(engine, &mut ctx, &s.console, "console-prelude.js");
    if verbose {
        println!("    console compile={c_ms:.2}ms install={i_ms:.2}ms");
    }
    stage("console-prelude", t, Some(&ctx), &mut prev_rss, &mut prev_heap);

    let t = Instant::now();
    let (c_ms, i_ms) = install(engine, &mut ctx, &s.dom, "dom-prelude.js");
    if verbose {
        println!("    dom compile={c_ms:.2}ms install={i_ms:.2}ms");
    }
    stage("dom-prelude", t, Some(&ctx), &mut prev_rss, &mut prev_heap);

    let t = Instant::now();
    let (c_ms, i_ms) = install(engine, &mut ctx, &s.fp, "fingerprint-prelude.js");
    if verbose {
        println!("    fp compile={c_ms:.2}ms install={i_ms:.2}ms");
    }
    stage("fp-prelude", t, Some(&ctx), &mut prev_rss, &mut prev_heap);

    let t = Instant::now();
    let _ = ctx.eval(&s.canvas_repair, "ky-canvas-repair");
    let _ = ctx.eval(&s.ua_push, "effective-ua");
    let _ = ctx.eval(&s.body_brand, "body-brand-patch.js");
    let _ = ctx.eval(&s.dict_helpers, "dict-link-helpers.js");
    stage("extras", t, Some(&ctx), &mut prev_rss, &mut prev_heap);

    let t = Instant::now();
    register_hosts(&mut ctx as &mut dyn JsContextHandle, s);
    stage("host-fns", t, Some(&ctx), &mut prev_rss, &mut prev_heap);

    let t = Instant::now();
    let _ = ctx.eval(&s.sweep, "ky-sweep-post-host-fns");
    stage("sweep-post", t, Some(&ctx), &mut prev_rss, &mut prev_heap);

    let t = Instant::now();
    let doc = r#"(function(){try{const d=document;const nodes=[];for(let i=0;i<100;i++){const el=d.createElement(i%3===0?'p':'span');el.className='n'+(i%7);el.setAttribute('data-i',String(i));el.textContent='node '+i;nodes.push(el);}globalThis.__w454a_nodes=nodes;return 'ok:'+nodes.length;}catch(e){return 'ERR:'+e;}})()"#;
    let out = ctx.eval(doc, "first-document.js").map(|v| v.to_display_string()).unwrap_or_else(|e| format!("ERR:{e}"));
    if verbose {
        println!("    first-document result={out}");
    }
    stage("first-document", t, Some(&ctx), &mut prev_rss, &mut prev_heap);
    ctx
}

fn host_call_bench() {
    println!("\n== host-call overhead (ns/call, N=20000, min of 5 rounds) ==");
    const N: usize = 20000;
    let loop_js = format!("(function(){{var s=0;for(var i=0;i<{N};i++)s+=i;return s;}})()");
    let null_js = format!("(function(){{for(var i=0;i<{N};i++)__n();return 1;}})()");
    let ign_js = format!("(function(){{for(var i=0;i<{N};i++)__i(i);return 1;}})()");
    let num_js = format!("(function(){{var s=0;for(var i=0;i<{N};i++)s+=__h(i);return s;}})()");
    let str_js = format!("(function(){{var s=0;for(var i=0;i<{N};i++)s+=__hs('abc').length;return s;}})()");
    let obj_js = format!("(function(){{var s=0;for(var i=0;i<{N};i++)s+=__ho(i).a;return s;}})()");

    let reg = |ctx: &mut dyn JsContextHandle| {
        let _ = ctx.register_fn("__n", 0, Box::new(|_c, _a| Ok(serde_json::Value::Null)));
        let _ = ctx.register_fn("__i", 1, Box::new(|_c, _a| Ok(serde_json::Value::Null)));
        let _ = ctx.register_fn("__h", 1, Box::new(|_c, a| {
            let n = a.first().map(|v| v.to_json().as_f64().unwrap_or(0.0)).unwrap_or(0.0);
            Ok(serde_json::json!(n))
        }));
        let _ = ctx.register_fn("__hs", 1, Box::new(|_c, _a| Ok(serde_json::json!("xyz"))));
        let _ = ctx.register_fn("__ho", 1, Box::new(|_c, a| {
            let n = a.first().map(|v| v.to_json().as_f64().unwrap_or(0.0)).unwrap_or(0.0);
            Ok(serde_json::json!({"a": n, "b": "x"}))
        }));
    };

    let jsc_rt = JscRuntime::new();
    let mut jsc = jsc_rt.new_context_concrete().expect("jsc ctx");
    reg(&mut jsc as &mut dyn JsContextHandle);
    let _ = jsc.eval("1", "warm");

    let inner = Runtime::with_options(RuntimeOptions::default()).expect("qjs runtime");
    let qjs_rt = QuickJsRuntime::from_runtime(inner);
    let mut qjs = qjs_rt.new_context().expect("qjs ctx");
    reg(&mut qjs as &mut dyn JsContextHandle);
    let _ = qjs.eval("1", "warm");

    let mut jsc_min = [f64::MAX; 6];
    let mut qjs_min = [f64::MAX; 6];
    let scripts = [&loop_js, &null_js, &ign_js, &num_js, &str_js, &obj_js];
    for _round in 0..5 {
        for (i, js) in scripts.iter().enumerate() {
            let t = Instant::now();
            let _ = jsc.eval(js, "b").unwrap();
            let ns = t.elapsed().as_secs_f64() * 1e9 / N as f64;
            if ns < jsc_min[i] { jsc_min[i] = ns; }
            let t = Instant::now();
            let _ = qjs.eval(js, "b").unwrap();
            let ns = t.elapsed().as_secs_f64() * 1e9 / N as f64;
            if ns < qjs_min[i] { qjs_min[i] = ns; }
        }
    }
    let show = |name: &str, v: &[f64; 6]| {
        let base = v[0];
        println!(
            "  {name:<7} loop={base:.0} null={:.0} (net {:.0}) ign1={:.0} (net {:.0}) num={:.0} (net {:.0}) str={:.0} (net {:.0}) obj={:.0} (net {:.0})",
            v[1], v[1] - base, v[2], v[2] - base, v[3], v[3] - base, v[4], v[4] - base, v[5], v[5] - base
        );
    };
    show("JSC", &jsc_min);
    show("QuickJS", &qjs_min);
}

fn main() {
    let s = load_sources();
    println!(
        "W454A sources: dom={}B console={}B fp={}B host_names={}",
        s.dom.len(),
        s.console.len(),
        s.fp.len(),
        s.names.len()
    );
    let base_rss = rss_kib();
    let engine = JscEngine::new().expect("engine");
    let t = Instant::now();
    let rt = JscRuntime::new();
    let first_rt_ms = t.elapsed().as_secs_f64() * 1000.0;
    println!(
        "W454A first JscRuntime::new (dlopen+group)={first_rt_ms:.2}ms rss={:.2}MB (+{:.2})",
        mb(rss_kib() as i64),
        mb(rss_kib() as i64 - base_rss as i64)
    );
    let t = Instant::now();
    let _rt2 = JscRuntime::new();
    println!("W454A second JscRuntime::new (shared group)={:.3}ms", t.elapsed().as_secs_f64() * 1000.0);

    println!("\n== first world ==");
    let w0 = build_world(&engine, &rt, &s, true);
    println!(
        "  after first world: rss={:.2}MB heap={:.2}MB",
        mb(rss_kib() as i64),
        w0.heap_stats().map(|h| h.heap_size).unwrap_or(0) as f64 / (1024.0 * 1024.0)
    );
    drop(w0);

    println!("\n== later worlds (2..4) ==");
    for i in 0..3 {
        println!(" world {}", i + 2);
        let w = build_world(&engine, &rt, &s, true);
        drop(w);
    }

    // Script sharing: compile once, install into 5 fresh contexts.
    println!("\n== JSScript sharing across contexts in shared group ==");
    let mut c0 = rt.new_context_concrete().expect("ctx");
    let t = Instant::now();
    let bc = engine.compile_prelude(&mut c0, &s.dom, "dom-prelude.js").expect("compile");
    let compile_ms = t.elapsed().as_secs_f64() * 1000.0;
    let console_bc = engine.compile_prelude(&mut c0, &s.console, "console-prelude.js").expect("console bc");
    let mut install_ms = Vec::new();
    for i in 0..5 {
        let mut c = rt.new_context_concrete().expect("ctx");
        engine.install_prelude(&mut c, console_bc.as_ref(), &s.console).expect("console install");
        let t = Instant::now();
        engine.install_prelude(&mut c, bc.as_ref(), &s.dom).expect("install");
        install_ms.push(t.elapsed().as_secs_f64() * 1000.0);
        let ok = c
            .eval("typeof document + ',' + typeof window + ',' + typeof Element", "verify")
            .map(|v| v.to_display_string())
            .unwrap_or_else(|e| format!("ERR:{e}"));
        if i == 0 {
            println!("  verify world0: {ok}");
        }
    }
    println!("  compile_once={compile_ms:.2}ms installs={install_ms:?}");

    host_call_bench();
}
