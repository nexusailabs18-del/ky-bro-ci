//! KYVELIX-W477A — world-init memory + startup profile (QuickJS + JSC).
//!
//! Read-only diagnostic. Replicates the CDP main-world build path on the real
//! prelude sources (console + dom + fp + extras + host fns + first document)
//! and reports per-stage ms + RSS + heap for both engines, plus 1/20-tab
//! marginal RSS. Never prints prelude source; never writes to the repo.
//!
//! Env:
//!   W477A_ENGINE=quickjs|jsc|both   (default both)
//!   W477A_TABS=20                   (marginal RSS tab count)
//!   W477A_FIXTURE=blank|hn          (default blank)

use std::sync::Arc;
use std::time::Instant;

use jsrt::backends::jsc::{JscContext, JscEngine, JscRuntime};
use jsrt::backends::quickjs::QuickJsRuntime;
use jsrt::engine::{JsContextHandle, JsEngine, JsRuntimeHandle};
use jsrt::runtime::{Runtime, RuntimeOptions};

const HEADER: usize = 24;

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

    // QuickJS split artifact (cdp main-world path).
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
                    .map(|_| serde_json::Value::Null)
                    .map_err(|e| e.to_string())
            }),
        );
    }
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

fn qjs_stage(label: &str, rt: &QuickJsRuntime, t: Instant, prev_rss: &mut u64, prev_heap: &mut i64) {
    let ms = t.elapsed().as_secs_f64() * 1000.0;
    let rss = rss_kib();
    let heap = rt.used_memory().malloc_size;
    println!(
        "  {label:<22} ms={:7.2} rss={:7.2}MB (+{:6.2}) heap={:6.2}MB (+{:6.2})",
        ms,
        mb(rss as i64),
        mb(rss as i64 - *prev_rss as i64),
        heap as f64 / (1024.0 * 1024.0),
        (heap - *prev_heap) as f64 / (1024.0 * 1024.0),
    );
    *prev_rss = rss;
    *prev_heap = heap;
}

fn build_qjs_world(s: &Sources, verbose: bool) -> (QuickJsRuntime, Box<dyn JsContextHandle>) {
    let mut prev_rss = rss_kib();
    let mut prev_heap = 0i64;
    let t = Instant::now();
    let inner = Runtime::with_options(RuntimeOptions::default()).expect("qjs runtime");
    inner.set_prop_source_loc(true);
    let rt = QuickJsRuntime::from_runtime(inner);
    if verbose {
        qjs_stage("runtime", &rt, t, &mut prev_rss, &mut prev_heap);
    }
    let t = Instant::now();
    let mut ctx = rt.new_context().expect("qjs ctx");
    if verbose {
        qjs_stage("context", &rt, t, &mut prev_rss, &mut prev_heap);
    }
    let t = Instant::now();
    let _ = ctx.register_fn("__kyvelix_console_log", 2, Box::new(|_c, _a| Ok(serde_json::Value::Null)));
    let _ = ctx.register_fn("__kyvelix_timer_now", 0, Box::new(|_c, _a| Ok(serde_json::json!(0))));
    let _ = ctx.register_fn("__kyvelix_pump_timers", 0, Box::new(|_c, _a| Ok(serde_json::Value::Null)));
    if verbose {
        qjs_stage("api-registry", &rt, t, &mut prev_rss, &mut prev_heap);
    }
    let t = Instant::now();
    let _ = ctx.eval(&s.sweep, "ky-sweep");
    if verbose {
        qjs_stage("perf-anchor+sweep", &rt, t, &mut prev_rss, &mut prev_heap);
    }
    let t = Instant::now();
    let console_bc = jsrt::snapshot::compile_cached(&mut *ctx, &s.console, "console-prelude.js").expect("console bc");
    jsrt::snapshot::install_for_handle(&mut *ctx, &console_bc, &s.console).expect("console install");
    if verbose {
        qjs_stage("console-prelude", &rt, t, &mut prev_rss, &mut prev_heap);
    }
    let t = Instant::now();
    if s.artifact_ok {
        let chunk = Arc::clone(&s.chunk);
        let _ = ctx.register_fn(
            "__kyvelix_load_lazy_tables",
            0,
            Box::new(move |c, _a| {
                c.eval_bytecode(&chunk, "<kyvelix-lazy-tables>")
                    .map(|_| serde_json::Value::Null)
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
    if verbose {
        qjs_stage("dom-prelude", &rt, t, &mut prev_rss, &mut prev_heap);
    }
    let t = Instant::now();
    let fp_bc = jsrt::snapshot::compile_cached(&mut *ctx, &s.fp, "fingerprint-prelude.js").expect("fp bc");
    jsrt::snapshot::install_for_handle(&mut *ctx, &fp_bc, &s.fp).expect("fp install");
    if verbose {
        qjs_stage("fp-prelude", &rt, t, &mut prev_rss, &mut prev_heap);
    }
    let t = Instant::now();
    let _ = ctx.eval_and_run_jobs(&s.canvas_repair, "ky-canvas-repair");
    let _ = ctx.eval_and_run_jobs(&s.ua_push, "effective-ua");
    if verbose {
        qjs_stage("extras", &rt, t, &mut prev_rss, &mut prev_heap);
    }
    let t = Instant::now();
    register_hosts(&mut *ctx, s, None);
    if verbose {
        qjs_stage("host-fns", &rt, t, &mut prev_rss, &mut prev_heap);
    }
    let t = Instant::now();
    let _ = ctx.eval(&s.sweep, "ky-sweep-post-host-fns");
    if verbose {
        qjs_stage("sweep-post", &rt, t, &mut prev_rss, &mut prev_heap);
    }
    let t = Instant::now();
    ctx.gc();
    if verbose {
        qjs_stage("world-settle-gc", &rt, t, &mut prev_rss, &mut prev_heap);
    }
    let t = Instant::now();
    let _ = ctx.eval_and_run_jobs(
        "try { var I = globalThis[Symbol.for('kyvelix.internal')]||(globalThis[Symbol.for('kyvelix.internal')]=Object.create(null)); I.__kyExtractMode = true; I.__kyScrapeGeometry = true; I.__kyScrapeLazyCss = true; I.__kyScrapeInlineVis = true; I.__kyScrapePersonaViewport = true; } catch (_) {}",
        "ky-extract-mode",
    );
    let load_out = ctx.eval_and_run_jobs(&blank_load_js(BLANK_HTML), "load-document-blank");
    if verbose {
        match &load_out {
            Ok(v) => println!("    load blank -> {}", v.to_display_string().chars().take(80).collect::<String>()),
            Err(e) => println!("    load blank ERR: {e}"),
        }
    }
    let _ = ctx.eval_and_run_jobs(
        "if ((globalThis[Symbol.for('kyvelix.internal')]||(globalThis[Symbol.for('kyvelix.internal')]=Object.create(null))).__kyvelix_dcl) (globalThis[Symbol.for('kyvelix.internal')]||(globalThis[Symbol.for('kyvelix.internal')]=Object.create(null))).__kyvelix_dcl();",
        "domcontentloaded",
    );
    let _ = ctx.run_jobs();
    ctx.gc();
    if verbose {
        qjs_stage("first-document", &rt, t, &mut prev_rss, &mut prev_heap);
    }
    (rt, ctx)
}

fn jsc_stage(label: &str, t: Instant, ctx: Option<&JscContext>, prev_rss: &mut u64, prev_heap: &mut u64) {
    let ms = t.elapsed().as_secs_f64() * 1000.0;
    let rss = rss_kib();
    let heap = ctx.and_then(|c| c.heap_stats()).map(|h| h.heap_size).unwrap_or(0);
    println!(
        "  {label:<22} ms={:7.2} rss={:7.2}MB (+{:6.2}) heap={:6.2}MB (+{:6.2})",
        ms,
        mb(rss as i64),
        mb(rss as i64 - *prev_rss as i64),
        heap as f64 / (1024.0 * 1024.0),
        (heap as i64 - *prev_heap as i64) as f64 / (1024.0 * 1024.0),
    );
    *prev_rss = rss;
    *prev_heap = heap;
}

fn jsc_install(engine: &JscEngine, ctx: &mut JscContext, src: &str, name: &str) -> (f64, f64) {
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

fn build_jsc_world(engine: &JscEngine, rt: &JscRuntime, s: &Sources, verbose: bool) -> JscContext {
    let mut prev_rss = rss_kib();
    let mut prev_heap = 0u64;
    let t = Instant::now();
    let mut ctx = rt.new_context_concrete().expect("jsc ctx");
    if verbose {
        jsc_stage("context", t, Some(&ctx), &mut prev_rss, &mut prev_heap);
    }
    let t = Instant::now();
    let registry = engine.create_web_api_registry();
    registry.register_all(&mut ctx as &mut dyn JsContextHandle);
    if verbose {
        jsc_stage("api-registry", t, Some(&ctx), &mut prev_rss, &mut prev_heap);
    }
    let t = Instant::now();
    let _ = ctx.register_fn("__kyvelix_perf_anchor", 1, Box::new(|_c, _a| Ok(serde_json::Value::Null)));
    let _ = ctx.eval(&s.sweep, "ky-sweep");
    if verbose {
        jsc_stage("perf-anchor+sweep", t, Some(&ctx), &mut prev_rss, &mut prev_heap);
    }
    let t = Instant::now();
    let (c_ms, i_ms) = jsc_install(engine, &mut ctx, &s.console, "console-prelude.js");
    if verbose {
        println!("    console compile={c_ms:.2}ms install={i_ms:.2}ms");
        jsc_stage("console-prelude", t, Some(&ctx), &mut prev_rss, &mut prev_heap);
    }
    let t = Instant::now();
    let (c_ms, i_ms) = jsc_install(engine, &mut ctx, &s.dom, "dom-prelude.js");
    let _ = ctx.eval(&s.body_brand, "body-brand-patch.js");
    let _ = ctx.eval(&s.dict_helpers, "dict-link-helpers.js");
    if verbose {
        println!("    dom compile={c_ms:.2}ms install={i_ms:.2}ms");
        jsc_stage("dom-prelude", t, Some(&ctx), &mut prev_rss, &mut prev_heap);
    }
    let t = Instant::now();
    let (c_ms, i_ms) = jsc_install(engine, &mut ctx, &s.fp, "fingerprint-prelude.js");
    if verbose {
        println!("    fp compile={c_ms:.2}ms install={i_ms:.2}ms");
        jsc_stage("fp-prelude", t, Some(&ctx), &mut prev_rss, &mut prev_heap);
    }
    let t = Instant::now();
    let _ = ctx.eval(&s.canvas_repair, "ky-canvas-repair");
    let _ = ctx.eval(&s.ua_push, "effective-ua");
    if verbose {
        jsc_stage("extras", t, Some(&ctx), &mut prev_rss, &mut prev_heap);
    }
    let t = Instant::now();
    register_hosts(&mut ctx as &mut dyn JsContextHandle, s, None);
    if verbose {
        jsc_stage("host-fns", t, Some(&ctx), &mut prev_rss, &mut prev_heap);
    }
    let t = Instant::now();
    let _ = ctx.eval(&s.sweep, "ky-sweep-post-host-fns");
    if verbose {
        jsc_stage("sweep-post", t, Some(&ctx), &mut prev_rss, &mut prev_heap);
    }
    let t = Instant::now();
    ctx.gc();
    if verbose {
        jsc_stage("world-settle-gc", t, Some(&ctx), &mut prev_rss, &mut prev_heap);
    }
    let t = Instant::now();
    let _ = ctx.eval(
        "try { var I = globalThis[Symbol.for('kyvelix.internal')]||(globalThis[Symbol.for('kyvelix.internal')]=Object.create(null)); I.__kyExtractMode = true; I.__kyScrapeGeometry = true; I.__kyScrapeLazyCss = true; I.__kyScrapeInlineVis = true; I.__kyScrapePersonaViewport = true; } catch (_) {}",
        "ky-extract-mode",
    );
    let load_out = ctx.eval(&blank_load_js(BLANK_HTML), "load-document-blank");
    if verbose {
        match &load_out {
            Ok(v) => println!("    load blank -> {}", v.to_display_string().chars().take(80).collect::<String>()),
            Err(e) => println!("    load blank ERR: {e}"),
        }
    }
    let _ = ctx.eval(
        "if ((globalThis[Symbol.for('kyvelix.internal')]||(globalThis[Symbol.for('kyvelix.internal')]=Object.create(null))).__kyvelix_dcl) (globalThis[Symbol.for('kyvelix.internal')]||(globalThis[Symbol.for('kyvelix.internal')]=Object.create(null))).__kyvelix_dcl();",
        "domcontentloaded",
    );
    let _ = ctx.run_jobs();
    ctx.gc();
    if verbose {
        jsc_stage("first-document", t, Some(&ctx), &mut prev_rss, &mut prev_heap);
    }
    ctx
}

fn main() {
    let engine_sel = std::env::var("W477A_ENGINE").unwrap_or_else(|_| "both".to_string());
    let tabs: usize = std::env::var("W477A_TABS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(20);
    let s = load_sources();
    println!(
        "W477A sources: dom={}B console={}B fp={}B host_names={} artifact_ok={}",
        s.dom.len(),
        s.console.len(),
        s.fp.len(),
        s.names.len(),
        s.artifact_ok
    );

    if engine_sel == "quickjs" || engine_sel == "both" {
        println!("\n== QuickJS first world ==");
        let base_rss = rss_kib();
        let (rt0, ctx0) = build_qjs_world(&s, true);
        println!(
            "  after first world: rss={:.2}MB (+{:.2}) heap={:.2}MB",
            mb(rss_kib() as i64),
            mb(rss_kib() as i64 - base_rss as i64),
            rt0.used_memory().malloc_size as f64 / (1024.0 * 1024.0)
        );
        drop(ctx0);
        drop(rt0);

        println!("\n== QuickJS later world (warm cache) ==");
        let (rt1, ctx1) = build_qjs_world(&s, true);
        drop(ctx1);
        drop(rt1);

        // Marginal RSS: N tabs (one runtime+context+preludes+doc each).
        let before = rss_kib();
        let mut worlds = Vec::with_capacity(tabs);
        for _ in 0..tabs {
            worlds.push(build_qjs_world(&s, false));
        }
        let after = rss_kib();
        println!(
            "W477A quickjs tabs={tabs} rss_before={:.2}MB rss_after={:.2}MB marginal={:.2}MB/tab",
            mb(before as i64),
            mb(after as i64),
            mb(after as i64 - before as i64) / tabs as f64
        );
        drop(worlds);
    }

    if engine_sel == "jsc" || engine_sel == "both" {
        println!("\n== JSC first runtime + world ==");
        let base_rss = rss_kib();
        let engine = JscEngine::new().expect("jsc engine");
        let t = Instant::now();
        let rt = JscRuntime::new();
        let rt_ms = t.elapsed().as_secs_f64() * 1000.0;
        println!(
            "  runtime(dlopen+groups) ms={rt_ms:.2} rss={:.2}MB (+{:.2})",
            mb(rss_kib() as i64),
            mb(rss_kib() as i64 - base_rss as i64)
        );
        let w0 = build_jsc_world(&engine, &rt, &s, true);
        println!(
            "  after first world: rss={:.2}MB (+{:.2}) heap={:.2}MB",
            mb(rss_kib() as i64),
            mb(rss_kib() as i64 - base_rss as i64),
            w0.heap_stats().map(|h| h.heap_size).unwrap_or(0) as f64 / (1024.0 * 1024.0)
        );
        drop(w0);

        println!("\n== JSC later world (warm cache) ==");
        let w1 = build_jsc_world(&engine, &rt, &s, true);
        drop(w1);

        let before = rss_kib();
        let mut worlds = Vec::with_capacity(tabs);
        for _ in 0..tabs {
            let r = JscRuntime::new();
            let c = build_jsc_world(&engine, &r, &s, false);
            worlds.push((r, c));
        }
        let after = rss_kib();
        println!(
            "W477A jsc tabs={tabs} rss_before={:.2}MB rss_after={:.2}MB marginal={:.2}MB/tab",
            mb(before as i64),
            mb(after as i64),
            mb(after as i64 - before as i64) / tabs as f64
        );
        drop(worlds);
    }
}
