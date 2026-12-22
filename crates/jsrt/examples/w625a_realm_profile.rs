//! KYVELIX-W625A — per-realm (child `<iframe>` world) creation profile.
//!
//! Read-only diagnostic. W618A measured ~254 ms/realm on JSC and ~1,847 ms on
//! QuickJS, DCL linear in the frame count. This example isolates the
//! **jsrt-owned** share of a child-realm build: it warms the process-wide
//! prelude cache with one main world, then mints N child contexts **in the
//! same runtime** (the production per-frame path) and reports the per-stage
//! cost of each: context create, console/dom/fp prelude install, host-fn
//! registration, first document. Never prints prelude source; never writes to
//! the repo.
//!
//! Env:
//!   W625A_ENGINE=quickjs|jsc|both   (default: both when compiled with
//!                                    backend-jsc, else quickjs)
//!   W625A_REALMS=6                  (child realms per engine)

use std::sync::Arc;
use std::time::Instant;

use jsrt::backends::quickjs::QuickJsRuntime;
use jsrt::engine::{JsContextHandle, JsRuntimeHandle};
#[cfg(feature = "backend-jsc")]
use jsrt::engine::JsEngine;
use jsrt::runtime::{Runtime, RuntimeOptions};

#[cfg(feature = "backend-jsc")]
use jsrt::backends::jsc::{JscContext, JscEngine, JscRuntime};

const HEADER: usize = 24;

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
                    .map(|_| serde_json::Value::Null)
                    .map_err(|e| e.to_string())
            }),
        );
    }
    let _ = ctx.register_fn("__kyvelix_perf_anchor", 1, Box::new(|_c, _a| Ok(serde_json::Value::Null)));
    for name in &s.names {
        if name == "__kyvelix_load_lazy_tables" || name == "__kyvelix_perf_anchor" {
            continue;
        }
        let _ = ctx.register_fn(name, 0, Box::new(|_c, _a| Ok(serde_json::Value::Null)));
    }
}

const BLANK_HTML: &str = "<!DOCTYPE html><html><head><title>blank</title></head><body></body></html>";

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

const EXTRACT_MODE_JS: &str = "try { var I = globalThis[Symbol.for('kyvelix.internal')]||(globalThis[Symbol.for('kyvelix.internal')]=Object.create(null)); I.__kyExtractMode = true; I.__kyScrapeGeometry = true; I.__kyScrapeLazyCss = true; I.__kyScrapeInlineVis = true; I.__kyScrapePersonaViewport = true; } catch (_) {}";
const DCL_JS: &str = "if ((globalThis[Symbol.for('kyvelix.internal')]||(globalThis[Symbol.for('kyvelix.internal')]=Object.create(null))).__kyvelix_dcl) (globalThis[Symbol.for('kyvelix.internal')]||(globalThis[Symbol.for('kyvelix.internal')]=Object.create(null))).__kyvelix_dcl();";

/// Per-stage timings of one realm build, in milliseconds.
#[derive(Default, Clone, Copy)]
struct RealmTimings {
    context: f64,
    api: f64,
    console: f64,
    dom: f64,
    fp: f64,
    extras: f64,
    hostfns: f64,
    first_doc: f64,
    total: f64,
}

impl RealmTimings {
    fn add(&mut self, o: &RealmTimings) {
        self.context += o.context;
        self.api += o.api;
        self.console += o.console;
        self.dom += o.dom;
        self.fp += o.fp;
        self.extras += o.extras;
        self.hostfns += o.hostfns;
        self.first_doc += o.first_doc;
        self.total += o.total;
    }
    fn scaled(&self, n: f64) -> RealmTimings {
        RealmTimings {
            context: self.context / n,
            api: self.api / n,
            console: self.console / n,
            dom: self.dom / n,
            fp: self.fp / n,
            extras: self.extras / n,
            hostfns: self.hostfns / n,
            first_doc: self.first_doc / n,
            total: self.total / n,
        }
    }
}

fn ms(t: Instant) -> f64 {
    t.elapsed().as_secs_f64() * 1000.0
}

// ---------------------------------------------------------------------------
// QuickJS
// ---------------------------------------------------------------------------

fn build_qjs_realm(rt: &QuickJsRuntime, s: &Sources) -> (RealmTimings, Box<dyn JsContextHandle>) {
    let mut r = RealmTimings::default();
    let t0 = Instant::now();
    let mut ctx = rt.new_context().expect("qjs ctx");
    r.context = ms(t0);

    let t = Instant::now();
    let _ = ctx.register_fn("__kyvelix_console_log", 2, Box::new(|_c, _a| Ok(serde_json::Value::Null)));
    let _ = ctx.register_fn("__kyvelix_timer_now", 0, Box::new(|_c, _a| Ok(serde_json::json!(0))));
    let _ = ctx.register_fn("__kyvelix_pump_timers", 0, Box::new(|_c, _a| Ok(serde_json::Value::Null)));
    r.api = ms(t);

    let t = Instant::now();
    let _ = ctx.eval(&s.sweep, "ky-sweep");
    let console_bc = jsrt::snapshot::compile_cached(&mut *ctx, &s.console, "console-prelude.js").expect("console bc");
    jsrt::snapshot::install_for_handle(&mut *ctx, &console_bc, &s.console).expect("console install");
    r.console = ms(t);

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
    r.dom = ms(t);

    let t = Instant::now();
    let fp_bc = jsrt::snapshot::compile_cached(&mut *ctx, &s.fp, "fingerprint-prelude.js").expect("fp bc");
    jsrt::snapshot::install_for_handle(&mut *ctx, &fp_bc, &s.fp).expect("fp install");
    r.fp = ms(t);

    let t = Instant::now();
    let _ = ctx.eval_and_run_jobs(&s.canvas_repair, "ky-canvas-repair");
    let _ = ctx.eval_and_run_jobs(&s.ua_push, "effective-ua");
    r.extras = ms(t);

    let t = Instant::now();
    register_hosts(&mut *ctx, s, None);
    r.hostfns = ms(t);

    let t = Instant::now();
    let _ = ctx.eval_and_run_jobs(EXTRACT_MODE_JS, "ky-extract-mode");
    let _ = ctx.eval_and_run_jobs(&blank_load_js(BLANK_HTML), "load-document-blank");
    let _ = ctx.eval_and_run_jobs(DCL_JS, "domcontentloaded");
    let _ = ctx.run_jobs();
    ctx.gc();
    r.first_doc = ms(t);
    r.total = r.context + r.api + r.console + r.dom + r.fp + r.extras + r.hostfns + r.first_doc;
    (r, ctx)
}

fn run_qjs(s: &Sources, realms: usize) {
    println!("\n== QuickJS: 1 main world + {realms} child realms (shared runtime) ==");
    let inner = Runtime::with_options(RuntimeOptions::default()).expect("qjs runtime");
    inner.set_prop_source_loc(true);
    let rt = QuickJsRuntime::from_runtime(inner);

    // Warm the process-wide prelude cache with the main world.
    let (main_t, main_ctx) = build_qjs_realm(&rt, s);
    println!("  main world total={:.2}ms (warms prelude cache)", main_t.total);
    drop(main_ctx);

    let mut acc = RealmTimings::default();
    for i in 0..realms {
        let (r, ctx) = build_qjs_realm(&rt, s);
        if i == 0 {
            println!(
                "  child[0] context={:.2} api={:.2} console={:.2} dom={:.2} fp={:.2} extras={:.2} hostfns={:.2} doc={:.2} total={:.2}",
                r.context, r.api, r.console, r.dom, r.fp, r.extras, r.hostfns, r.first_doc, r.total
            );
        }
        acc.add(&r);
        drop(ctx);
    }
    let avg = acc.scaled(realms as f64);
    println!(
        "  child avg  context={:.2} api={:.2} console={:.2} dom={:.2} fp={:.2} extras={:.2} hostfns={:.2} doc={:.2} total={:.2}",
        avg.context, avg.api, avg.console, avg.dom, avg.fp, avg.extras, avg.hostfns, avg.first_doc, avg.total
    );
    let st = jsrt::snapshot::PreludeCache::shared().stats();
    println!(
        "  prelude cache: entries={} mem_hits={} disk_hits={} compiles={}",
        st.entries, st.memory_hits, st.disk_hits, st.compiles
    );
}

// ---------------------------------------------------------------------------
// JSC
// ---------------------------------------------------------------------------

#[cfg(feature = "backend-jsc")]
fn jsc_install(engine: &JscEngine, ctx: &mut JscContext, src: &str, name: &str) {
    let bc = engine
        .compile_prelude(ctx, src, name)
        .unwrap_or_else(|| panic!("compile_prelude({name}) returned None"));
    engine
        .install_prelude(ctx, bc.as_ref(), src)
        .unwrap_or_else(|e| panic!("install_prelude({name}): {e}"));
}

#[cfg(feature = "backend-jsc")]
fn build_jsc_realm(engine: &JscEngine, rt: &JscRuntime, s: &Sources) -> (RealmTimings, JscContext) {
    let mut r = RealmTimings::default();
    let t0 = Instant::now();
    let mut ctx = rt.new_context_concrete().expect("jsc ctx");
    r.context = ms(t0);

    let t = Instant::now();
    let registry = engine.create_web_api_registry();
    registry.register_all(&mut ctx as &mut dyn JsContextHandle);
    r.api = ms(t);

    let t = Instant::now();
    let _ = ctx.register_fn("__kyvelix_perf_anchor", 1, Box::new(|_c, _a| Ok(serde_json::Value::Null)));
    let _ = ctx.eval(&s.sweep, "ky-sweep");
    jsc_install(engine, &mut ctx, &s.console, "console-prelude.js");
    r.console = ms(t);

    let t = Instant::now();
    jsc_install(engine, &mut ctx, &s.dom, "dom-prelude.js");
    let _ = ctx.eval(&s.body_brand, "body-brand-patch.js");
    let _ = ctx.eval(&s.dict_helpers, "dict-link-helpers.js");
    r.dom = ms(t);

    let t = Instant::now();
    jsc_install(engine, &mut ctx, &s.fp, "fingerprint-prelude.js");
    r.fp = ms(t);

    let t = Instant::now();
    let _ = ctx.eval(&s.canvas_repair, "ky-canvas-repair");
    let _ = ctx.eval(&s.ua_push, "effective-ua");
    r.extras = ms(t);

    let t = Instant::now();
    register_hosts(&mut ctx as &mut dyn JsContextHandle, s, None);
    r.hostfns = ms(t);

    let t = Instant::now();
    let _ = ctx.eval(EXTRACT_MODE_JS, "ky-extract-mode");
    let _ = ctx.eval(&blank_load_js(BLANK_HTML), "load-document-blank");
    let _ = ctx.eval(DCL_JS, "domcontentloaded");
    let _ = ctx.run_jobs();
    ctx.gc();
    r.first_doc = ms(t);
    r.total = r.context + r.api + r.console + r.dom + r.fp + r.extras + r.hostfns + r.first_doc;
    (r, ctx)
}

#[cfg(feature = "backend-jsc")]
fn run_jsc(s: &Sources, realms: usize) {
    println!("\n== JSC: 1 main world + {realms} child realms (shared group) ==");
    let engine = JscEngine::new().expect("jsc engine");
    let rt = JscRuntime::new();
    let (main_t, main_ctx) = build_jsc_realm(&engine, &rt, s);
    println!("  main world total={:.2}ms (warms prelude cache)", main_t.total);
    drop(main_ctx);

    let mut acc = RealmTimings::default();
    for i in 0..realms {
        let (r, ctx) = build_jsc_realm(&engine, &rt, s);
        if i == 0 {
            println!(
                "  child[0] context={:.2} api={:.2} console={:.2} dom={:.2} fp={:.2} extras={:.2} hostfns={:.2} doc={:.2} total={:.2}",
                r.context, r.api, r.console, r.dom, r.fp, r.extras, r.hostfns, r.first_doc, r.total
            );
        }
        acc.add(&r);
        drop(ctx);
    }
    let avg = acc.scaled(realms as f64);
    println!(
        "  child avg  context={:.2} api={:.2} console={:.2} dom={:.2} fp={:.2} extras={:.2} hostfns={:.2} doc={:.2} total={:.2}",
        avg.context, avg.api, avg.console, avg.dom, avg.fp, avg.extras, avg.hostfns, avg.first_doc, avg.total
    );
    if let Some(st) = jsrt::backends::jsc::jsc_prelude_cache_stats() {
        println!(
            "  prelude cache: entries={} mem_hits={} disk_hits={} compiles={}",
            st.entries, st.memory_hits, st.disk_hits, st.compiles
        );
    }
}

fn main() {
    let default_engine = if cfg!(feature = "backend-jsc") { "both" } else { "quickjs" };
    let engine_sel = std::env::var("W625A_ENGINE").unwrap_or_else(|_| default_engine.to_string());
    let realms: usize = std::env::var("W625A_REALMS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(6);
    let s = load_sources();
    println!(
        "W625A sources: dom={}B console={}B fp={}B host_names={} artifact_ok={} realms={realms}",
        s.dom.len(),
        s.console.len(),
        s.fp.len(),
        s.names.len(),
        s.artifact_ok
    );
    if engine_sel == "quickjs" || engine_sel == "both" {
        run_qjs(&s, realms);
    }
    #[cfg(feature = "backend-jsc")]
    if engine_sel == "jsc" || engine_sel == "both" {
        run_jsc(&s, realms);
    }
    #[cfg(not(feature = "backend-jsc"))]
    if engine_sel == "jsc" || engine_sel == "both" {
        println!("JSC backend not compiled (build with --features backend-jsc)");
    }
}
