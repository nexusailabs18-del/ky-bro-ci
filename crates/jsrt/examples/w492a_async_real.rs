//! KYVELIX-W492A — async host-call bridge verification in the REAL engine
//! context (real console + dom + fp prelude + host fns + blank document).
//!
//! Verifies W488A's `jsrt::async_host` bridge on both engines:
//!   * pending calls resolve through the existing `run_jobs` pump;
//!   * no VM lock is held while a call is pending (eval stays responsive,
//!     including 25 JSC contexts sharing one JSContextGroup);
//!   * no leaks: Rust pending/queued return to 0, JS pending map returns to 0,
//!     stats invariant holds, heap delta reported.
//!
//! Read-only diagnostic; never prints prelude source; never writes to repo.
//! Env: W492A_ENGINE=quickjs|jsc|both (default both).

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use jsrt::async_host::{install_async_host_bridge, AsyncCall, AsyncHostCalls};
use jsrt::backends::jsc::{JscContext, JscEngine, JscRuntime};
use jsrt::backends::quickjs::QuickJsRuntime;
use jsrt::engine::{JsContextHandle, JsEngine, JsRuntimeHandle};
use jsrt::runtime::{Runtime, RuntimeOptions};
use serde_json::{json, Value};

const HEADER: usize = 24;
const A: &str = "globalThis[Symbol.for('kyvelix.internal')].__kyvelix_async";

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

fn u32_le(b: &[u8]) -> u32 {
    u32::from_le_bytes([b[0], b[1], b[2], b[3]])
}
fn u64_le(b: &[u8]) -> u64 {
    u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]])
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

fn hostfn_names_quoted(src: &str, out: &mut Vec<String>) {
    let bytes = src.as_bytes();
    let needle = b"\"__kyvelix_";
    let mut i = 0;
    while i + needle.len() <= bytes.len() {
        if &bytes[i..i + needle.len()] == needle {
            let start = i + 1;
            let mut j = start;
            while j < bytes.len() && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_') {
                j += 1;
            }
            let name = &src[start..j];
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
    main: Vec<u8>,
    chunk: Arc<Vec<u8>>,
    artifact_ok: bool,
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
    hostfn_names_quoted(&dispatch, &mut names);
    for extra in ["__kyvelix_timer_now", "__kyvelix_pump_timers"] {
        if !names.iter().any(|n| n == extra) {
            names.push(extra.to_string());
        }
    }
    names.sort();

    let mut main = Vec::new();
    let mut chunk = Arc::new(Vec::new());
    let mut artifact_ok = false;
    if let Ok(artifact) = std::fs::read("crates/cdp/src/prelude_split_bc.bin") {
        if artifact.len() > HEADER && &artifact[..8] == b"KYSB392A" {
            let main_len = u32_le(&artifact[12..16]) as usize;
            let chunk_len = u32_le(&artifact[16..20]) as usize;
            let main_end = HEADER + main_len;
            let chunk_end = main_end + chunk_len;
            if chunk_end + 28 <= artifact.len() {
                let source_len = u64_le(&artifact[chunk_end..chunk_end + 8]) as usize;
                let source_hash = u64_le(&artifact[chunk_end + 8..chunk_end + 16]);
                if source_len == dom.len() && source_hash == jsrt::prelude_source_hash(&dom) {
                    main = artifact[HEADER..main_end].to_vec();
                    chunk = Arc::new(artifact[main_end..chunk_end].to_vec());
                    artifact_ok = true;
                }
            }
        }
    }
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
        main,
        chunk,
        artifact_ok,
    }
}

fn register_hosts(ctx: &mut dyn JsContextHandle, s: &Sources, chunk: Option<Arc<Vec<u8>>>) {
    if let Some(chunk) = chunk {
        let _ = ctx.register_fn(
            "__kyvelix_load_lazy_tables",
            0,
            Box::new(move |c, _a| {
                c.eval_bytecode(&chunk, "<kyvelix-lazy-tables>")
                    .map(|_| Value::Null)
                    .map_err(|e| e.to_string())
            }),
        );
    }
    let _ = ctx.register_fn(
        "__kyvelix_perf_anchor",
        1,
        Box::new(|_c, _a| Ok(Value::Null)),
    );
    for name in &s.names {
        if name == "__kyvelix_load_lazy_tables" || name == "__kyvelix_perf_anchor" {
            continue;
        }
        let _ = ctx.register_fn(name, 0, Box::new(|_c, _a| Ok(Value::Null)));
    }
}

fn blank_load_js(html: &str) -> String {
    format!(
        "try {{ (globalThis[Symbol.for('kyvelix.internal')]||(globalThis[Symbol.for('kyvelix.internal')]=Object.create(null))).__kyvelix_load_document({}, {}, null, true, {}, {}, {}, {}) }} catch (e) {{ 'ERR:' + e }}",
        serde_json::to_string(html).unwrap(),
        serde_json::to_string("http://127.0.0.1/index.html").unwrap(),
        serde_json::to_string("text/html").unwrap(),
        serde_json::to_string("").unwrap(),
        serde_json::to_string("").unwrap(),
        serde_json::to_string("").unwrap(),
    )
}

const BLANK_HTML: &str = "<!DOCTYPE html><html><head><title>blank</title></head><body></body></html>";

fn build_qjs_world(s: &Sources) -> (QuickJsRuntime, Box<dyn JsContextHandle>) {
    let inner = Runtime::with_options(RuntimeOptions::default()).expect("qjs runtime");
    inner.set_prop_source_loc(true);
    let rt = QuickJsRuntime::from_runtime(inner);
    let mut ctx = rt.new_context().expect("qjs ctx");
    let _ = ctx.register_fn("__kyvelix_console_log", 2, Box::new(|_c, _a| Ok(Value::Null)));
    let _ = ctx.register_fn("__kyvelix_timer_now", 0, Box::new(|_c, _a| Ok(json!(0))));
    let _ = ctx.register_fn("__kyvelix_pump_timers", 0, Box::new(|_c, _a| Ok(Value::Null)));
    let _ = ctx.eval(&s.sweep, "ky-sweep");
    let console_bc = jsrt::snapshot::compile_cached(&mut *ctx, &s.console, "console-prelude.js").expect("console bc");
    jsrt::snapshot::install_for_handle(&mut *ctx, &console_bc, &s.console).expect("console install");
    if s.artifact_ok {
        let chunk = Arc::clone(&s.chunk);
        let _ = ctx.register_fn(
            "__kyvelix_load_lazy_tables",
            0,
            Box::new(move |c, _a| {
                c.eval_bytecode(&chunk, "<kyvelix-lazy-tables>")
                    .map(|_| Value::Null)
                    .map_err(|e| e.to_string())
            }),
        );
        ctx.eval_bytecode(&s.main, "src/prelude.js").expect("dom main");
        let _ = ctx.run_jobs();
    } else {
        let dom_bc = jsrt::snapshot::compile_cached(&mut *ctx, &s.dom, "dom-prelude.js").expect("dom bc");
        jsrt::snapshot::install_for_handle(&mut *ctx, &dom_bc, &s.dom).expect("dom install");
    }
    let _ = ctx.eval_and_run_jobs(&s.body_brand, "body-brand-patch.js");
    let _ = ctx.eval_and_run_jobs(&s.dict_helpers, "dict-link-helpers.js");
    let fp_bc = jsrt::snapshot::compile_cached(&mut *ctx, &s.fp, "fingerprint-prelude.js").expect("fp bc");
    jsrt::snapshot::install_for_handle(&mut *ctx, &fp_bc, &s.fp).expect("fp install");
    let _ = ctx.eval_and_run_jobs(&s.canvas_repair, "ky-canvas-repair");
    let _ = ctx.eval_and_run_jobs(&s.ua_push, "effective-ua");
    register_hosts(&mut *ctx, s, None);
    let _ = ctx.eval(&s.sweep, "ky-sweep-post-host-fns");
    ctx.gc();
    let _ = ctx.eval_and_run_jobs(
        "try { var I = globalThis[Symbol.for('kyvelix.internal')]||(globalThis[Symbol.for('kyvelix.internal')]=Object.create(null)); I.__kyExtractMode = true; I.__kyScrapeGeometry = true; I.__kyScrapeLazyCss = true; I.__kyScrapeInlineVis = true; I.__kyScrapePersonaViewport = true; } catch (_) {}",
        "ky-extract-mode",
    );
    let _ = ctx.eval_and_run_jobs(&blank_load_js(BLANK_HTML), "load-document-blank");
    let _ = ctx.eval_and_run_jobs(
        "if ((globalThis[Symbol.for('kyvelix.internal')]||(globalThis[Symbol.for('kyvelix.internal')]=Object.create(null))).__kyvelix_dcl) (globalThis[Symbol.for('kyvelix.internal')]||(globalThis[Symbol.for('kyvelix.internal')]=Object.create(null))).__kyvelix_dcl();",
        "domcontentloaded",
    );
    let _ = ctx.run_jobs();
    ctx.gc();
    (rt, ctx)
}

fn jsc_install(engine: &JscEngine, ctx: &mut JscContext, src: &str, name: &str) {
    let bc = engine
        .compile_prelude(ctx, src, name)
        .unwrap_or_else(|| panic!("compile_prelude({name}) returned None"));
    engine
        .install_prelude(ctx, bc.as_ref(), src)
        .unwrap_or_else(|e| panic!("install_prelude({name}): {e}"));
}

fn build_jsc_world(engine: &JscEngine, rt: &JscRuntime, s: &Sources) -> JscContext {
    let mut ctx = rt.new_context_concrete().expect("jsc ctx");
    let registry = engine.create_web_api_registry();
    registry.register_all(&mut ctx as &mut dyn JsContextHandle);
    let _ = ctx.register_fn("__kyvelix_perf_anchor", 1, Box::new(|_c, _a| Ok(Value::Null)));
    let _ = ctx.eval(&s.sweep, "ky-sweep");
    jsc_install(engine, &mut ctx, &s.console, "console-prelude.js");
    jsc_install(engine, &mut ctx, &s.dom, "dom-prelude.js");
    let _ = ctx.eval(&s.body_brand, "body-brand-patch.js");
    let _ = ctx.eval(&s.dict_helpers, "dict-link-helpers.js");
    jsc_install(engine, &mut ctx, &s.fp, "fingerprint-prelude.js");
    let _ = ctx.eval(&s.canvas_repair, "ky-canvas-repair");
    let _ = ctx.eval(&s.ua_push, "effective-ua");
    register_hosts(&mut ctx as &mut dyn JsContextHandle, s, None);
    let _ = ctx.eval(&s.sweep, "ky-sweep-post-host-fns");
    ctx.gc();
    let _ = ctx.eval(
        "try { var I = globalThis[Symbol.for('kyvelix.internal')]||(globalThis[Symbol.for('kyvelix.internal')]=Object.create(null)); I.__kyExtractMode = true; I.__kyScrapeGeometry = true; I.__kyScrapeLazyCss = true; I.__kyScrapeInlineVis = true; I.__kyScrapePersonaViewport = true; } catch (_) {}",
        "ky-extract-mode",
    );
    let _ = ctx.eval(&blank_load_js(BLANK_HTML), "load-document-blank");
    let _ = ctx.eval(
        "if ((globalThis[Symbol.for('kyvelix.internal')]||(globalThis[Symbol.for('kyvelix.internal')]=Object.create(null))).__kyvelix_dcl) (globalThis[Symbol.for('kyvelix.internal')]||(globalThis[Symbol.for('kyvelix.internal')]=Object.create(null))).__kyvelix_dcl();",
        "domcontentloaded",
    );
    let _ = ctx.run_jobs();
    ctx.gc();
    ctx
}

fn eval_str(ctx: &mut dyn JsContextHandle, expr: &str) -> String {
    let code = format!("String({expr})");
    let v = ctx.eval(&code, "w492a.js").expect("eval");
    v.to_json().as_str().unwrap_or("").to_string()
}

fn eval_json(ctx: &mut dyn JsContextHandle, expr: &str) -> Value {
    let code = format!("JSON.stringify({expr})");
    let v = ctx.eval(&code, "w492a.js").expect("eval");
    let raw = v.to_json();
    let s = raw.as_str().unwrap_or("");
    serde_json::from_str(s).unwrap_or(Value::Null)
}

fn heap_bytes(ctx: &dyn JsContextHandle, rt: &dyn JsRuntimeHandle) -> Option<u64> {
    if let Some(h) = rt.heap_bytes() {
        return Some(h);
    }
    #[cfg(feature = "backend-jsc")]
    if let Some(j) = ctx.as_any().downcast_ref::<JscContext>() {
        return j.heap_stats().map(|h| h.heap_size);
    }
    None
}

fn verify_single(
    name: &str,
    ctx: &mut dyn JsContextHandle,
    rt: &dyn JsRuntimeHandle,
) -> Result<(), String> {
    let calls = AsyncHostCalls::new();
    let held: Arc<Mutex<Vec<AsyncCall>>> = Arc::new(Mutex::new(Vec::new()));
    let held2 = held.clone();
    calls.register_handler("echo", |call, args| {
        call.complete(args.first().cloned().unwrap_or(Value::Null));
        Ok(())
    });
    calls.register_handler("deferred", move |call, _args| {
        held2.lock().unwrap().push(call);
        Ok(())
    });
    calls.register_handler("sleep", |call, args| {
        let v = args.first().cloned().unwrap_or(Value::Null);
        let ms = args.get(1).and_then(|x| x.as_u64()).unwrap_or(1);
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(ms));
            call.complete(v);
        });
        Ok(())
    });
    install_async_host_bridge(ctx, calls.clone()).map_err(|e| format!("install: {e}"))?;

    // 1. Basic promise resolution via run_jobs pump.
    let pending = eval_str(
        ctx,
        &format!(
            "(function(){{var A={A};globalThis.__r=null;globalThis.__e=null;\
             A.call('echo',['hello']).then(function(v){{globalThis.__r=v;}},function(e){{globalThis.__e=String(e);}});\
             return A.pendingCount();}})()"
        ),
    );
    if pending != "1" {
        return Err(format!("basic: JS pendingCount={pending}"));
    }
    if calls.pending_count() != 0 || calls.queued_count() != 1 {
        return Err(format!(
            "basic: rust pending={} queued={}",
            calls.pending_count(),
            calls.queued_count()
        ));
    }
    let _ = ctx.run_jobs();
    if eval_str(ctx, "globalThis.__r") != "hello" {
        return Err("basic: promise did not resolve to hello".into());
    }

    // 2. Deferred call: eval stays responsive while pending (no VM lock held).
    let _ = eval_str(
        ctx,
        &format!(
            "(function(){{var A={A};globalThis.__r=null;globalThis.__e=null;\
             A.call('deferred',[42]).then(function(v){{globalThis.__r=v;}},function(e){{globalThis.__e=String(e);}});\
             return A.pendingCount();}})()"
        ),
    );
    if calls.pending_count() != 1 {
        return Err(format!("deferred: rust pending={}", calls.pending_count()));
    }
    let t = Instant::now();
    let two = eval_str(ctx, "String(1+1)");
    let eval_us = t.elapsed().as_secs_f64() * 1e6;
    if two != "2" {
        return Err(format!("deferred: eval while pending returned {two}"));
    }
    let call = held.lock().unwrap().pop().ok_or("deferred: no held call")?;
    let t = Instant::now();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(5));
        call.complete(json!(42));
    });
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut pumps = 0usize;
    while Instant::now() < deadline {
        let _ = ctx.run_jobs();
        pumps += 1;
        if eval_str(ctx, "globalThis.__r") == "42" {
            break;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    let deferred_ms = t.elapsed().as_secs_f64() * 1e3;
    if eval_str(ctx, "globalThis.__r") != "42" {
        return Err("deferred: did not resolve to 42".into());
    }
    if calls.pending_count() != 0 || calls.queued_count() != 0 {
        return Err(format!(
            "deferred: after drain pending={} queued={}",
            calls.pending_count(),
            calls.queued_count()
        ));
    }

    // 3. 200 out-of-order calls resolved by worker threads + pump.
    let heap_before = heap_bytes(ctx, rt);
    let t = Instant::now();
    let p200 = eval_str(
        ctx,
        &format!(
            "(function(){{var A={A};globalThis.__res=[];globalThis.__cnt=0;\
             for(var i=0;i<200;i++){{(function(i){{A.call('sleep',[i,((i*37)%20)+1]).then(function(v){{globalThis.__res[v]=v;globalThis.__cnt++;}});}})(i);}}\
             return A.pendingCount();}})()"
        ),
    );
    if p200 != "200" {
        return Err(format!("200: JS pendingCount={p200}"));
    }
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut pumps200 = 0usize;
    while Instant::now() < deadline {
        let _ = ctx.run_jobs();
        pumps200 += 1;
        if eval_str(ctx, "globalThis.__cnt") == "200" {
            break;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    let wall200_ms = t.elapsed().as_secs_f64() * 1e3;
    if eval_str(ctx, "globalThis.__cnt") != "200" {
        return Err(format!("200: only {} resolved", eval_str(ctx, "globalThis.__cnt")));
    }
    let res = eval_json(ctx, "globalThis.__res");
    let arr = res.as_array().ok_or("200: __res not array")?;
    if arr.len() != 200 || arr.iter().enumerate().any(|(i, v)| v.as_u64() != Some(i as u64)) {
        return Err("200: result array mismatch".into());
    }
    let st = calls.stats();
    if st.pending != 0 || st.queued != 0 {
        return Err(format!("200: stats pending={} queued={}", st.pending, st.queued));
    }
    if st.submitted != st.completed + st.failed + st.cancelled + st.timed_out + st.pending as u64 {
        return Err(format!("200: stats invariant broken: {st:?}"));
    }
    if eval_str(ctx, &format!("{A}.pendingCount()")) != "0" {
        return Err("200: JS pending map not empty".into());
    }
    let heap_after = heap_bytes(ctx, rt);

    // 4. Timing: 2000 echo calls (submit + pump) in the real world.
    const N: usize = 2000;
    let t = Instant::now();
    let _ = ctx
        .eval(
            &format!("(function(){{var A={A};for(var i=0;i<{N};i++)A.callWithId('echo',[i]);}})()"),
            "w492a-bench.js",
        )
        .map_err(|e| format!("bench submit: {e}"))?;
    let submit_ns = t.elapsed().as_nanos() as f64 / N as f64;
    let t = Instant::now();
    let mut bp = 0usize;
    loop {
        let _ = ctx.run_jobs();
        bp += 1;
        if eval_str(ctx, &format!("{A}.pendingCount()")) == "0" {
            break;
        }
        if bp > 100 {
            return Err("bench: pump did not drain".into());
        }
    }
    let pump_ns = t.elapsed().as_nanos() as f64 / N as f64;
    let st2 = calls.stats();
    if st2.pending != 0 || st2.queued != 0 {
        return Err(format!("bench: leak pending={} queued={}", st2.pending, st2.queued));
    }
    if st2.submitted != st2.completed + st2.failed + st2.cancelled + st2.timed_out + st2.pending as u64 {
        return Err(format!("bench: stats invariant broken: {st2:?}"));
    }

    println!(
        "[W492A] {name} single-world: basic=OK deferred=OK eval_while_pending={eval_us:.1}us deferred_roundtrip={deferred_ms:.2}ms pumps={pumps} 200_out_of_order=OK wall={wall200_ms:.1}ms pumps={pumps200} stats(sub={} comp={} fail={} canc={} to={} pend={} queued={} max_pend={}) js_pending=0 heap_before={:?} heap_after={:?} bench_submit={submit_ns:.0}ns/call bench_pump={pump_ns:.0}ns/call",
        st.submitted, st.completed, st.failed, st.cancelled, st.timed_out, st.pending, st.queued, st.max_pending,
        heap_before, heap_after
    );
    Ok(())
}

fn verify_concurrent_qjs(s: &Sources, n: usize) -> Result<(), String> {
    let inner = Runtime::with_options(RuntimeOptions::default()).expect("qjs runtime");
    inner.set_prop_source_loc(true);
    let rt = QuickJsRuntime::from_runtime(inner);
    let mut worlds: Vec<(Box<dyn JsContextHandle>, AsyncHostCalls)> = Vec::new();
    let held: Arc<Mutex<Vec<(usize, AsyncCall)>>> = Arc::new(Mutex::new(Vec::new()));
    for i in 0..n {
        let mut ctx = rt.new_context().expect("qjs ctx");
        // Real prelude world on the shared runtime.
        let _ = ctx.register_fn("__kyvelix_console_log", 2, Box::new(|_c, _a| Ok(Value::Null)));
        let _ = ctx.register_fn("__kyvelix_timer_now", 0, Box::new(|_c, _a| Ok(json!(0))));
        let _ = ctx.register_fn("__kyvelix_pump_timers", 0, Box::new(|_c, _a| Ok(Value::Null)));
        let _ = ctx.eval(&s.sweep, "ky-sweep");
        let console_bc = jsrt::snapshot::compile_cached(&mut *ctx, &s.console, "console-prelude.js").expect("console bc");
        jsrt::snapshot::install_for_handle(&mut *ctx, &console_bc, &s.console).expect("console install");
        let dom_bc = jsrt::snapshot::compile_cached(&mut *ctx, &s.dom, "dom-prelude.js").expect("dom bc");
        jsrt::snapshot::install_for_handle(&mut *ctx, &dom_bc, &s.dom).expect("dom install");
        let _ = ctx.eval_and_run_jobs(&s.body_brand, "body-brand-patch.js");
        let _ = ctx.eval_and_run_jobs(&s.dict_helpers, "dict-link-helpers.js");
        let fp_bc = jsrt::snapshot::compile_cached(&mut *ctx, &s.fp, "fingerprint-prelude.js").expect("fp bc");
        jsrt::snapshot::install_for_handle(&mut *ctx, &fp_bc, &s.fp).expect("fp install");
        let _ = ctx.eval_and_run_jobs(&s.canvas_repair, "ky-canvas-repair");
        let _ = ctx.eval_and_run_jobs(&s.ua_push, "effective-ua");
        register_hosts(&mut *ctx, s, None);
        let _ = ctx.eval(&s.sweep, "ky-sweep-post-host-fns");
        ctx.gc();
        let _ = ctx.eval_and_run_jobs(&blank_load_js(BLANK_HTML), "load-document-blank");
        let _ = ctx.run_jobs();
        ctx.gc();

        let calls = AsyncHostCalls::new();
        let held2 = held.clone();
        let idx = i;
        calls.register_handler("deferred", move |call, _args| {
            held2.lock().unwrap().push((idx, call));
            Ok(())
        });
        install_async_host_bridge(&mut *ctx, calls.clone()).map_err(|e| format!("install: {e}"))?;
        let _ = eval_str(
            &mut *ctx,
            &format!(
                "(function(){{var A={A};globalThis.__res=null;globalThis.__e=null;\
                 A.call('deferred',[{i}]).then(function(v){{globalThis.__res=v;}},function(e){{globalThis.__e=String(e);}});\
                 return A.pendingCount();}})()"
            ),
        );
        if calls.pending_count() != 1 {
            return Err(format!("qjs concurrent ctx {i}: pending={}", calls.pending_count()));
        }
        worlds.push((ctx, calls));
    }
    let t0 = Instant::now();
    let mut max_eval_us = 0.0f64;
    for (i, (ctx, calls)) in worlds.iter_mut().enumerate() {
        let t = Instant::now();
        let v = eval_str(&mut **ctx, "String(1+1)");
        let us = t.elapsed().as_secs_f64() * 1e6;
        if us > max_eval_us {
            max_eval_us = us;
        }
        if v != "2" {
            return Err(format!("qjs concurrent ctx {i}: eval={v}"));
        }
        if calls.pending_count() != 1 {
            return Err(format!("qjs concurrent ctx {i}: pending changed"));
        }
    }
    let eval_total_ms = t0.elapsed().as_secs_f64() * 1e3;
    let held2 = held.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(50));
        let mut h = held2.lock().unwrap();
        for (idx, call) in h.drain(..) {
            call.complete(json!(idx));
        }
    });
    let mut done = vec![false; n];
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && done.iter().any(|d| !d) {
        for (i, (ctx, _)) in worlds.iter_mut().enumerate() {
            if done[i] {
                continue;
            }
            let _ = ctx.run_jobs();
            if eval_str(&mut **ctx, "globalThis.__res") != "null" {
                done[i] = true;
            }
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    let wall_ms = t0.elapsed().as_secs_f64() * 1e3;
    if !done.iter().all(|d| *d) {
        return Err(format!("qjs concurrent: unresolved {done:?}"));
    }
    for (i, (ctx, calls)) in worlds.iter_mut().enumerate() {
        if eval_str(&mut **ctx, "globalThis.__res") != i.to_string() {
            return Err(format!("qjs concurrent ctx {i}: wrong result"));
        }
        if calls.pending_count() != 0 || calls.queued_count() != 0 {
            return Err(format!("qjs concurrent ctx {i}: leak"));
        }
        if eval_str(&mut **ctx, &format!("{A}.pendingCount()")) != "0" {
            return Err(format!("qjs concurrent ctx {i}: JS pending leak"));
        }
    }
    let serial_ms = (n as f64) * 50.0;
    println!(
        "[W492A] quickjs concurrent: n={n} real-world contexts wall={wall_ms:.1}ms (serialized ~{serial_ms:.0}ms) eval_while_pending_total={eval_total_ms:.2}ms max_eval={max_eval_us:.1}us all_resolved=OK pending=0 queued=0 js_pending=0"
    );
    Ok(())
}

fn verify_concurrent_jsc(s: &Sources, n: usize) -> Result<(), String> {
    let engine = JscEngine::new().map_err(|e| format!("jsc engine: {e}"))?;
    let rt = JscRuntime::new();
    let mut worlds: Vec<(JscContext, AsyncHostCalls)> = Vec::new();
    let held: Arc<Mutex<Vec<(usize, AsyncCall)>>> = Arc::new(Mutex::new(Vec::new()));
    for i in 0..n {
        let mut ctx = build_jsc_world(&engine, &rt, s);
        let calls = AsyncHostCalls::new();
        let held2 = held.clone();
        let idx = i;
        calls.register_handler("deferred", move |call, _args| {
            held2.lock().unwrap().push((idx, call));
            Ok(())
        });
        install_async_host_bridge(&mut ctx as &mut dyn JsContextHandle, calls.clone())
            .map_err(|e| format!("install: {e}"))?;
        let _ = eval_str(
            &mut ctx as &mut dyn JsContextHandle,
            &format!(
                "(function(){{var A={A};globalThis.__res=null;globalThis.__e=null;\
                 A.call('deferred',[{i}]).then(function(v){{globalThis.__res=v;}},function(e){{globalThis.__e=String(e);}});\
                 return A.pendingCount();}})()"
            ),
        );
        if calls.pending_count() != 1 {
            return Err(format!("jsc concurrent ctx {i}: pending={}", calls.pending_count()));
        }
        worlds.push((ctx, calls));
    }
    let t0 = Instant::now();
    let mut max_eval_us = 0.0f64;
    for (i, (ctx, calls)) in worlds.iter_mut().enumerate() {
        let t = Instant::now();
        let v = eval_str(&mut *ctx as &mut dyn JsContextHandle, "String(1+1)");
        let us = t.elapsed().as_secs_f64() * 1e6;
        if us > max_eval_us {
            max_eval_us = us;
        }
        if v != "2" {
            return Err(format!("jsc concurrent ctx {i}: eval={v}"));
        }
        if calls.pending_count() != 1 {
            return Err(format!("jsc concurrent ctx {i}: pending changed"));
        }
    }
    let eval_total_ms = t0.elapsed().as_secs_f64() * 1e3;
    let held2 = held.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(50));
        let mut h = held2.lock().unwrap();
        for (idx, call) in h.drain(..) {
            call.complete(json!(idx));
        }
    });
    let mut done = vec![false; n];
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && done.iter().any(|d| !d) {
        for (i, (ctx, _)) in worlds.iter_mut().enumerate() {
            if done[i] {
                continue;
            }
            let _ = ctx.run_jobs();
            if eval_str(&mut *ctx as &mut dyn JsContextHandle, "globalThis.__res") != "null" {
                done[i] = true;
            }
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    let wall_ms = t0.elapsed().as_secs_f64() * 1e3;
    if !done.iter().all(|d| *d) {
        return Err(format!("jsc concurrent: unresolved {done:?}"));
    }
    for (i, (ctx, calls)) in worlds.iter_mut().enumerate() {
        if eval_str(&mut *ctx as &mut dyn JsContextHandle, "globalThis.__res") != i.to_string() {
            return Err(format!("jsc concurrent ctx {i}: wrong result"));
        }
        if calls.pending_count() != 0 || calls.queued_count() != 0 {
            return Err(format!("jsc concurrent ctx {i}: leak"));
        }
        if eval_str(&mut *ctx as &mut dyn JsContextHandle, &format!("{A}.pendingCount()")) != "0" {
            return Err(format!("jsc concurrent ctx {i}: JS pending leak"));
        }
    }
    let serial_ms = (n as f64) * 50.0;
    println!(
        "[W492A] jsc concurrent: n={n} real-world contexts in ONE shared group wall={wall_ms:.1}ms (serialized ~{serial_ms:.0}ms) eval_while_pending_total={eval_total_ms:.2}ms max_eval={max_eval_us:.1}us all_resolved=OK pending=0 queued=0 js_pending=0"
    );
    Ok(())
}

fn main() {
    let engine_sel = std::env::var("W492A_ENGINE").unwrap_or_else(|_| "both".to_string());
    let s = load_sources();
    println!(
        "W492A sources: dom={}B console={}B fp={}B host_names={} artifact_ok={}",
        s.dom.len(),
        s.console.len(),
        s.fp.len(),
        s.names.len(),
        s.artifact_ok
    );
    let mut failed = false;
    if engine_sel == "quickjs" || engine_sel == "both" {
        let (rt, mut ctx) = build_qjs_world(&s);
        match verify_single("quickjs", &mut *ctx, &rt) {
            Ok(()) => {}
            Err(e) => {
                println!("[W492A] quickjs single-world FAIL: {e}");
                failed = true;
            }
        }
        drop(ctx);
        drop(rt);
        if let Err(e) = verify_concurrent_qjs(&s, 8) {
            println!("[W492A] quickjs concurrent FAIL: {e}");
            failed = true;
        }
    }
    if engine_sel == "jsc" || engine_sel == "both" {
        let engine = JscEngine::new().expect("jsc engine");
        let rt = JscRuntime::new();
        let mut ctx = build_jsc_world(&engine, &rt, &s);
        match verify_single("jsc", &mut ctx as &mut dyn JsContextHandle, &rt) {
            Ok(()) => {}
            Err(e) => {
                println!("[W492A] jsc single-world FAIL: {e}");
                failed = true;
            }
        }
        drop(ctx);
        drop(rt);
        if let Err(e) = verify_concurrent_jsc(&s, 25) {
            println!("[W492A] jsc concurrent FAIL: {e}");
            failed = true;
        }
    }
    println!(
        "[W492A] rss={:.1}MB verdict={}",
        rss_kib() as f64 / 1024.0,
        if failed { "FAIL" } else { "PASS" }
    );
    if failed {
        std::process::exit(1);
    }
}
