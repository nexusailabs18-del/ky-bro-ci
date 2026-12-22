//! KYVELIX-W427A — QuickJS per-tab heap by world-init stage (crates/jsrt only).
//!
//! Replicates the CDP main-world build path on the real prelude sources /
//! split artifact and prints `JS_ComputeMemoryUsage` at every stage:
//! runtime, context (blank world), api-registry + host fns, console prelude,
//! dom prelude, fp prelude + repairs, world-settle GC, document create,
//! DOM mirror (HN), page scripts.
//!
//! Read-only diagnostic; never writes to the repo.
//!
//! Env:
//!   W427A_FIXTURE=blank|hn|both   (default both)
//!   W427A_LAZY=0|1                lazy dom-prelude unit (default 0)
//!   W427A_GC=0|1                  force GC at every stage (default 0)
//!   W427A_PRELUDE=...             default crates/cdp/src/prelude.js
//!   W427A_ARTIFACT=...            default crates/cdp/src/prelude_split_bc.bin
//!   W427A_DISPATCH=...            default crates/cdp/src/dispatch.rs

use std::sync::Arc;
use std::time::Instant;

use jsrt::backends::quickjs::QuickJsRuntime;
use jsrt::engine::{JsContextHandle, JsRuntimeHandle};
use jsrt::runtime::{MemoryUsage, Runtime, RuntimeOptions};
use jsrt::snapshot::PreludeBytecode;

const HEADER: usize = 24;

extern "C" {
    fn JS_RunGC(rt: *mut jsrt::ffi::JSRuntime);
}

fn u32_le(b: &[u8]) -> u32 {
    u32::from_le_bytes([b[0], b[1], b[2], b[3]])
}
fn u64_le(b: &[u8]) -> u64 {
    u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]])
}

fn rss_mb() -> f64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("VmRSS:"))
                .and_then(|l| l.split_whitespace().nth(1).map(str::to_string))
        })
        .and_then(|v| v.parse::<f64>().ok())
        .map(|kb| kb / 1024.0)
        .unwrap_or(0.0)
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

fn mb(bytes: i64) -> f64 {
    bytes as f64 / (1024.0 * 1024.0)
}

fn print_usage(label: &str, u: &MemoryUsage, ms: f64) {
    println!(
        "  {label:<22} heap={:6.2}MB used={:6.2}MB malloc={} obj={:5.2}MB/{} prop={:5.2}MB/{} shape={:5.2}MB/{} str={:5.2}MB/{} atom={:5.2}MB/{} func={:5.2}MB/{} code={:5.2}MB pc2l={:5.2}MB cfunc={} arr={} fast={}/{} bin={:5.2}MB/{} ms={:.1}",
        mb(u.malloc_size),
        mb(u.memory_used_size),
        u.malloc_count,
        mb(u.obj_size),
        u.obj_count,
        mb(u.prop_size),
        u.prop_count,
        mb(u.shape_size),
        u.shape_count,
        mb(u.str_size),
        u.str_count,
        mb(u.atom_size),
        u.atom_count,
        mb(u.js_func_size),
        u.js_func_count,
        mb(u.js_func_code_size),
        mb(u.js_func_pc2line_size),
        u.c_func_count,
        u.array_count,
        u.fast_array_count,
        u.fast_array_elements,
        mb(u.binary_object_size),
        u.binary_object_count,
        ms
    );
}

struct Preludes {
    console: String,
    dom: String,
    fp: String,
    main: Vec<u8>,
    chunk: Arc<Vec<u8>>,
    sweep: String,
    canvas_repair: String,
    body_brand: String,
    dict_helpers: String,
    ua_push: String,
    host_names: Vec<String>,
}

fn load_preludes() -> Preludes {
    let prelude_path = std::env::var("W427A_PRELUDE")
        .unwrap_or_else(|_| "crates/cdp/src/prelude.js".to_string());
    let artifact_path = std::env::var("W427A_ARTIFACT")
        .unwrap_or_else(|_| "crates/cdp/src/prelude_split_bc.bin".to_string());
    let dispatch_path = std::env::var("W427A_DISPATCH")
        .unwrap_or_else(|_| "crates/cdp/src/dispatch.rs".to_string());
    let dom = std::fs::read_to_string(&prelude_path).expect("read prelude.js");
    let dispatch = std::fs::read_to_string(&dispatch_path).expect("read dispatch.rs");
    let artifact = std::fs::read(&artifact_path).expect("read split artifact");
    assert_eq!(&artifact[..8], b"KYSB392A", "artifact magic");
    let main_len = u32_le(&artifact[12..16]) as usize;
    let chunk_len = u32_le(&artifact[16..20]) as usize;
    let main_end = HEADER + main_len;
    let chunk_end = main_end + chunk_len;
    let source_len = u64_le(&artifact[chunk_end..chunk_end + 8]) as usize;
    let source_hash = u64_le(&artifact[chunk_end + 8..chunk_end + 16]);
    assert_eq!(source_len, dom.len(), "artifact source length");
    assert_eq!(source_hash, jsrt::prelude_source_hash(&dom), "artifact source hash");
    let main = artifact[HEADER..main_end].to_vec();
    let chunk = Arc::new(artifact[main_end..chunk_end].to_vec());

    let console = extract_raw_const(&dispatch, "CONSOLE_PRELUDE_SRC")
        .expect("extract CONSOLE_PRELUDE_SRC");
    let sweep = extract_str_const(&dispatch, "KY_SWEEP_JS").expect("extract KY_SWEEP_JS");
    let canvas_repair =
        extract_str_const(&dispatch, "KY_CANVAS_REPAIR_JS").expect("extract KY_CANVAS_REPAIR_JS");
    let body_brand = extract_raw_const(&dispatch, "BODY_BRAND_PATCH").expect("extract BODY_BRAND_PATCH");
    let dict_helpers =
        extract_raw_const(&dispatch, "DICT_LINK_HELPERS_JS").expect("extract DICT_LINK_HELPERS_JS");

    // Default persona (Chrome131Win11) with cdp's FNV-1a seed.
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

    // Every __kyvelix_* identifier the prelude references gets a host fn so
    // the install/load path never dies on a missing host binding.
    let mut host_names: Vec<String> = Vec::new();
    let bytes = dom.as_bytes();
    let mut i = 0usize;
    while i + 10 < bytes.len() {
        if &bytes[i..i + 10] == b"__kyvelix_" {
            let mut j = i + 10;
            while j < bytes.len()
                && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_')
            {
                j += 1;
            }
            let name = String::from_utf8_lossy(&bytes[i..j]).to_string();
            if !host_names.contains(&name) {
                host_names.push(name);
            }
            i = j;
        } else {
            i += 1;
        }
    }
    host_names.sort();

    Preludes {
        console,
        dom,
        fp,
        main,
        chunk,
        sweep,
        canvas_repair,
        body_brand,
        dict_helpers,
        ua_push,
        host_names,
    }
}

fn register_hosts(ctx: &mut dyn JsContextHandle, p: &Preludes) {
    // Lazy table chunk host (production split artifact path).
    let chunk = Arc::clone(&p.chunk);
    let _ = ctx.register_fn(
        "__kyvelix_load_lazy_tables",
        0,
        Box::new(move |c, _args| {
            c.eval_bytecode(&chunk, "<kyvelix-lazy-tables>")
                .map(|_| serde_json::Value::Null)
                .map_err(|e| e.to_string())
        }),
    );
    // Perf anchor (cdp registers this before the dom prelude).
    let _ = ctx.register_fn(
        "__kyvelix_perf_anchor",
        1,
        Box::new(|_c, _args| Ok(serde_json::Value::Null)),
    );
    for name in &p.host_names {
        if name == "__kyvelix_load_lazy_tables" || name == "__kyvelix_perf_anchor" {
            continue;
        }
        let _ = ctx.register_fn(
            name,
            0,
            Box::new(|_c, _args| Ok(serde_json::Value::Null)),
        );
    }
}

fn snap(rt: &QuickJsRuntime, label: &str, force_gc: bool, t0: Instant) {
    let u = rt.used_memory();
    print_usage(label, &u, t0.elapsed().as_secs_f64() * 1000.0);
    if force_gc {
        let before = rt.used_memory();
        // SAFETY: the runtime is live; JS_RunGC is safe between evals.
        unsafe { JS_RunGC(rt.raw_rt()) };
        let after = rt.used_memory();
        println!(
            "    gc@{label:<18} before={:6.2}MB after={:6.2}MB freed={:6.2}MB",
            mb(before.malloc_size),
            mb(after.malloc_size),
            mb(before.malloc_size - after.malloc_size)
        );
    }
}

fn build_world(
    p: &Preludes,
    console_bc: &PreludeBytecode,
    fp_bc: &PreludeBytecode,
    lazy: bool,
    force_gc: bool,
    fixture: &str,
    html: &str,
    script: Option<&str>,
) {
    let t0 = Instant::now();
    let inner = Runtime::with_options(RuntimeOptions::default()).expect("runtime");
    if std::env::var("W427A_PROP_SRC_LOC").map(|v| v != "0").unwrap_or(true) {
        inner.set_prop_source_loc(true);
    }
    let rt = QuickJsRuntime::from_runtime(inner);
    snap(&rt, "runtime", force_gc, t0);

    let mut ctx = rt.new_context().expect("context");
    snap(&rt, "context(blank)", force_gc, t0);

    // Web API registry (console/timers host fns).
    let _ = ctx.register_fn(
        "__kyvelix_console_log",
        2,
        Box::new(|_c, _args| Ok(serde_json::Value::Null)),
    );
    let _ = ctx.register_fn(
        "__kyvelix_timer_now",
        0,
        Box::new(|_c, _args| Ok(serde_json::json!(0))),
    );
    let _ = ctx.register_fn(
        "__kyvelix_pump_timers",
        0,
        Box::new(|_c, _args| Ok(serde_json::Value::Null)),
    );
    register_hosts(&mut *ctx, p);
    snap(&rt, "api-registry", force_gc, t0);

    // Console prelude (steady-state: bytecode compiled once per process).
    jsrt::snapshot::install_for_handle(&mut *ctx, console_bc, &p.console)
        .expect("install console");
    let _ = ctx.eval_and_run_jobs(&p.sweep, "ky-sweep");
    snap(&rt, "console-prelude", force_gc, t0);

    if lazy {
        let extras: Vec<&str> = vec![&p.body_brand, &p.fp, &p.canvas_repair, &p.ua_push];
        let n = jsrt::install_lazy_prelude_unit(&mut *ctx, &p.dom, &extras)
            .expect("lazy prelude unit");
        println!("    lazy unit gated {n} globals");
        snap(&rt, "dom-prelude(lazy)", force_gc, t0);
    } else {
        ctx.eval_bytecode(&p.main, "src/prelude.js")
            .expect("install dom main");
        let _ = ctx.run_jobs();
        snap(&rt, "dom-prelude", force_gc, t0);

        jsrt::snapshot::install_for_handle(&mut *ctx, fp_bc, &p.fp).expect("install fp");
        let _ = ctx.eval_and_run_jobs(&p.canvas_repair, "ky-canvas-repair");
        let _ = ctx.eval_and_run_jobs(&p.ua_push, "effective-ua");
        let _ = ctx.eval_and_run_jobs(&p.body_brand, "body-brand-patch.js");
        let _ = ctx.eval_and_run_jobs(&p.dict_helpers, "dict-link-helpers.js");
        snap(&rt, "fp-prelude", force_gc, t0);
    }

    // cdp world-settle: one GC + malloc_trim.
    ctx.gc();
    snap(&rt, "world-settle(gc)", force_gc, t0);

    // Probe for large binary objects (ArrayBuffer / TypedArray) reachable
    // from globalThis and the internal registry. Opt-in: walking globals
    // triggers the dom prelude's Tier-2 lazy getters (+2.6 MB), so it must
    // not run in the production stage table.
    if std::env::var("W427A_PROBE").map(|v| v == "1").unwrap_or(false) {
    if let Ok(v) = ctx.eval_and_run_jobs(
        r#"(function(){
          var out=[]; var seen=new Set();
          function check(name, v){
            if (!v) return;
            try {
              if (v instanceof ArrayBuffer) out.push({name:name, kind:'ArrayBuffer', bytes:v.byteLength});
              else if (ArrayBuffer.isView(v)) out.push({name:name, kind:(v.constructor&&v.constructor.name)||'view', bytes:v.byteLength});
            } catch(_){}
          }
          function scanObj(prefix, obj, depth){
            if (!obj || (typeof obj!=='object' && typeof obj!=='function')) return;
            if (seen.has(obj)) return; seen.add(obj);
            check(prefix, obj);
            if (depth<=0) return;
            var ps; try { ps=Object.getOwnPropertyNames(obj); } catch(_){ return; }
            for (var i=0;i<ps.length && i<400;i++){
              var pn=ps[i]; var pv;
              try { pv=obj[pn]; } catch(_){ continue; }
              if (!pv) continue;
              if (typeof pv==='object' || typeof pv==='function') scanObj(prefix+'.'+pn, pv, depth-1);
            }
          }
          var ns=Object.getOwnPropertyNames(globalThis);
          for (var i=0;i<ns.length;i++){
            var n=ns[i]; var v;
            try { v=globalThis[n]; } catch(_){ continue; }
            if (typeof v==='object' || typeof v==='function') scanObj(n, v, 1);
          }
          try {
            var I=globalThis[Symbol.for('kyvelix.internal')];
            if (I) scanObj('__kyInt', I, 1);
          } catch(_){}
          out.sort(function(a,b){return b.bytes-a.bytes;});
          return JSON.stringify(out.slice(0,20));
        })()"#,
        "binary-probe",
    ) {
        println!("    binary objects -> {}", v.to_display_string());
    }
    }

    // cdp stamps the scrape flags before load_document (extraction mode).
    let _ = ctx.eval_and_run_jobs(
        "try { var I = globalThis[Symbol.for('kyvelix.internal')]||(globalThis[Symbol.for('kyvelix.internal')]=Object.create(null)); I.__kyExtractMode = true; I.__kyScrapeGeometry = true; I.__kyScrapeLazyCss = true; I.__kyScrapeInlineVis = true; I.__kyScrapePersonaViewport = true; } catch (_) {}",
        "ky-extract-mode",
    );

    // Document create: load a blank document first (the blank-page stage).
    let blank_html = "<!DOCTYPE html><html><head><title>blank</title></head><body></body></html>";
    let load_blank = format!(
        "try {{ (globalThis[Symbol.for('kyvelix.internal')]||(globalThis[Symbol.for('kyvelix.internal')]=Object.create(null))).__kyvelix_load_document({}, {}, null, true, {}, {}, {}, {}) }} catch (e) {{ 'ERR:' + e }}",
        serde_json::to_string(blank_html).unwrap(),
        serde_json::to_string("http://127.0.0.1/index.html").unwrap(),
        serde_json::to_string("text/html").unwrap(),
        serde_json::to_string("").unwrap(),
        serde_json::to_string("").unwrap(),
        serde_json::to_string("").unwrap(),
    );
    match ctx.eval_and_run_jobs(&load_blank, "load-document-blank") {
        Ok(v) => println!(
            "    load blank -> {}",
            v.to_display_string().chars().take(80).collect::<String>()
        ),
        Err(e) => println!("    load blank ERR: {e}"),
    }
    if let Ok(v) = ctx.eval_and_run_jobs(
        "(function(){try{var d=globalThis.document;return (d&&d.documentElement?d.documentElement.nodeName:'NO_DE')+'|nodes='+(d&&d.getElementsByTagName?d.getElementsByTagName('*').length:'?')+'|cn='+(d&&d.childNodes?d.childNodes.length:'?');}catch(e){return 'ERR:'+e}})()",
        "doc-probe-blank",
    ) {
        println!("    doc blank -> {}", v.to_display_string());
    }
    snap(&rt, "document-create", force_gc, t0);
    // cdp DCL + pump + post-parse GC (extraction mode stops after DCL).
    let _ = ctx.eval_and_run_jobs(
        "if ((globalThis[Symbol.for('kyvelix.internal')]||(globalThis[Symbol.for('kyvelix.internal')]=Object.create(null))).__kyvelix_dcl) (globalThis[Symbol.for('kyvelix.internal')]||(globalThis[Symbol.for('kyvelix.internal')]=Object.create(null))).__kyvelix_dcl();",
        "domcontentloaded",
    );
    let _ = ctx.eval(
        "if ((globalThis[Symbol.for('kyvelix.internal')]||(globalThis[Symbol.for('kyvelix.internal')]=Object.create(null))).__kyvelix_pump_timers) (globalThis[Symbol.for('kyvelix.internal')]||(globalThis[Symbol.for('kyvelix.internal')]=Object.create(null))).__kyvelix_pump_timers();",
        "pump-timers-dcl-1",
    );
    let _ = ctx.run_jobs();
    ctx.gc();
    snap(&rt, "dcl+gc(blank)", force_gc, t0);

    if fixture == "hn" {
        let load_hn = format!(
            "try {{ (globalThis[Symbol.for('kyvelix.internal')]||(globalThis[Symbol.for('kyvelix.internal')]=Object.create(null))).__kyvelix_load_document({}, {}, null, true, {}, {}, {}, {}) }} catch (e) {{ 'ERR:' + e }}",
            serde_json::to_string(html).unwrap(),
            serde_json::to_string("http://127.0.0.1/index.html").unwrap(),
            serde_json::to_string("text/html").unwrap(),
            serde_json::to_string("").unwrap(),
            serde_json::to_string("").unwrap(),
            serde_json::to_string("").unwrap(),
        );
        match ctx.eval_and_run_jobs(&load_hn, "load-document-hn") {
            Ok(v) => println!(
                "    load hn -> {}",
                v.to_display_string().chars().take(80).collect::<String>()
            ),
            Err(e) => println!("    load hn ERR: {e}"),
        }
        if let Ok(v) = ctx.eval_and_run_jobs(
            "(function(){try{var d=globalThis.document;return (d&&d.documentElement?d.documentElement.nodeName:'NO_DE')+'|nodes='+(d&&d.getElementsByTagName?d.getElementsByTagName('*').length:'?')+'|cn='+(d&&d.childNodes?d.childNodes.length:'?');}catch(e){return 'ERR:'+e}})()",
            "doc-probe-hn",
        ) {
            println!("    doc hn -> {}", v.to_display_string());
        }
        snap(&rt, "dom-mirror(hn)", force_gc, t0);

        if let Some(code) = script {
            match ctx.eval_and_run_jobs(code, "hn.js") {
                Ok(_) => {}
                Err(e) => println!("    hn.js ERR: {e}"),
            }
            snap(&rt, "page-scripts", force_gc, t0);
        }
        let _ = ctx.eval_and_run_jobs(
            "if ((globalThis[Symbol.for('kyvelix.internal')]||(globalThis[Symbol.for('kyvelix.internal')]=Object.create(null))).__kyvelix_dcl) (globalThis[Symbol.for('kyvelix.internal')]||(globalThis[Symbol.for('kyvelix.internal')]=Object.create(null))).__kyvelix_dcl();",
            "domcontentloaded",
        );
        let _ = ctx.eval(
            "if ((globalThis[Symbol.for('kyvelix.internal')]||(globalThis[Symbol.for('kyvelix.internal')]=Object.create(null))).__kyvelix_pump_timers) (globalThis[Symbol.for('kyvelix.internal')]||(globalThis[Symbol.for('kyvelix.internal')]=Object.create(null))).__kyvelix_pump_timers();",
            "pump-timers-dcl-1",
        );
        let _ = ctx.run_jobs();
        ctx.gc();
        snap(&rt, "dcl+gc(hn)", force_gc, t0);
    }
    println!("    rss={:.2}MB", rss_mb());
}

fn main() {
    let fixture = std::env::var("W427A_FIXTURE").unwrap_or_else(|_| "both".to_string());
    let lazy = std::env::var("W427A_LAZY").map(|v| v == "1").unwrap_or(false);
    let force_gc = std::env::var("W427A_GC").map(|v| v == "1").unwrap_or(false);
    let p = load_preludes();
    println!(
        "W427A lazy={lazy} force_gc={force_gc} prelude={}B fp={}B main={}B chunk={}B hosts={}",
        p.dom.len(),
        p.fp.len(),
        p.main.len(),
        p.chunk.len(),
        p.host_names.len()
    );

    // Warm the process-wide prelude cache (console + fp) on a throwaway
    // runtime so the measured world is steady-state (as in tab 2+).
    let (console_bc, fp_bc) = {
        let rt = Runtime::with_options(RuntimeOptions::default()).expect("warm runtime");
        let mut ctx = rt.new_context().expect("warm ctx");
        let console_bc = PreludeBytecode::compile(&mut ctx, &p.console, "console-prelude.js")
            .expect("compile console");
        let fp_bc = PreludeBytecode::compile(&mut ctx, &p.fp, "fingerprint-prelude.js")
            .expect("compile fp");
        if lazy {
            let qrt = QuickJsRuntime::from_runtime(rt);
            let mut qctx = qrt.new_context().expect("warm qctx");
            let extras: Vec<&str> = vec![&p.body_brand, &p.fp, &p.canvas_repair, &p.ua_push];
            let _ = jsrt::install_lazy_prelude_unit(&mut *qctx, &p.dom, &extras);
        }
        (console_bc, fp_bc)
    };

    let blank_html = "<!DOCTYPE html><html><head><title>blank</title></head><body></body></html>";
    let hn_html = std::fs::read_to_string("/tmp/opencode/w425a-fixtures/hn/index.html")
        .or_else(|_| std::fs::read_to_string("/tmp/opencode/w400a-hn.html"))
        .expect("read HN fixture");
    let hn_js = std::fs::read_to_string("/tmp/opencode/w425a-fixtures/hn/hn.js").ok();

    if fixture == "blank" || fixture == "both" {
        println!("== fixture blank ==");
        build_world(&p, &console_bc, &fp_bc, lazy, force_gc, "blank", blank_html, None);
    }
    if fixture == "hn" || fixture == "both" {
        println!("== fixture hn ==");
        build_world(&p, &console_bc, &fp_bc, lazy, force_gc, "hn", &hn_html, hn_js.as_deref());
    }
}
