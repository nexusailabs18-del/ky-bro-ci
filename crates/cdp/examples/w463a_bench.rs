//! KYVELIX-W463A — CDP serialization + repeated DOM scan bench (cdp only).
//!
//! Builds a QuickJS world with the real prelude (console + dom + fp + scrape
//! flags) and measures:
//!   * documentElement.outerHTML cold/warm on HN / GitHub / large fixtures
//!   * 1000 repeated DOM scans on the W459A GitHub-like fixture
//!     (querySelectorAll / getElementsByTagName / getElementsByClassName /
//!     getElementById / textContent / querySelector)
//!   * __kyInlineVisEl repeated calls (per-element visibility map)
//!
//! Usage (from repo root):
//!   W463A_PRELUDE=/tmp/opencode/w463a-prelude-before.js \
//!     cargo run --release -p cdp --example w463a_bench
//!
//! Read-only; no repo temp files.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;

use jsrt::backends::quickjs::QuickJsRuntime;
use jsrt::engine::{JsContextHandle, JsRuntimeHandle};
use jsrt::runtime::{Runtime, RuntimeOptions};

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
    let prelude_path = std::env::var("W463A_PRELUDE")
        .unwrap_or_else(|_| "crates/cdp/src/prelude.js".to_string());
    let artifact_path = std::env::var("W463A_ARTIFACT")
        .unwrap_or_else(|_| "crates/cdp/src/prelude_split_bc.bin".to_string());
    let dispatch_path = std::env::var("W463A_DISPATCH")
        .unwrap_or_else(|_| "crates/cdp/src/dispatch.rs".to_string());
    let dom = std::fs::read_to_string(&prelude_path).expect("read prelude.js");
    let dispatch = std::fs::read_to_string(&dispatch_path).expect("read dispatch.rs");
    let mut main = Vec::new();
    let mut chunk = Arc::new(Vec::new());
    if let Ok(artifact) = std::fs::read(&artifact_path) {
        if artifact.len() > HEADER + 16 && &artifact[..8] == b"KYSB392A" {
            let main_len = u32_le(&artifact[12..16]) as usize;
            let chunk_len = u32_le(&artifact[16..20]) as usize;
            let main_end = HEADER + main_len;
            let chunk_end = main_end + chunk_len;
            if chunk_end + 16 <= artifact.len() {
                let source_len = u64_le(&artifact[chunk_end..chunk_end + 8]) as usize;
                let source_hash = u64_le(&artifact[chunk_end + 8..chunk_end + 16]);
                if source_len == dom.len() && source_hash == jsrt::prelude_source_hash(&dom) {
                    main = artifact[HEADER..main_end].to_vec();
                    chunk = Arc::new(artifact[main_end..chunk_end].to_vec());
                }
            }
        }
    }

    let console = extract_raw_const(&dispatch, "CONSOLE_PRELUDE_SRC").expect("console");
    let sweep = extract_str_const(&dispatch, "KY_SWEEP_JS").expect("sweep");
    let canvas_repair = extract_str_const(&dispatch, "KY_CANVAS_REPAIR_JS").expect("canvas");
    let body_brand = extract_raw_const(&dispatch, "BODY_BRAND_PATCH").expect("body");
    let dict_helpers = extract_raw_const(&dispatch, "DICT_LINK_HELPERS_JS").expect("dict");

    let profile = kyvelix_fp::persona::PersonaProfile::Chrome131Win11;
    let mut h: u64 = 0xcbf29ce484222325;
    for b in profile.name().as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    let persona = kyvelix_fp::persona::Persona::from_profile(profile, h);
    let fp = kyvelix_fp::prelude::fingerprint_prelude(&persona);
    let ua_push = format!(
        "try {{ (globalThis[Symbol.for('kyvelix.internal')]||(globalThis[Symbol.for('kyvelix.internal')]=Object.create(null))).__kyEffectiveUA = {q}; }} catch (e) {{}} \
         try {{ Object.defineProperty(navigator, 'userAgent', {{ value: {q}, configurable: true }}); }} catch (e) {{ if (globalThis.navigator) navigator.userAgent = {q}; }}",
        q = serde_json::to_string(&persona.user_agent).unwrap_or_default()
    );

    let mut host_names: Vec<String> = Vec::new();
    let bytes = dom.as_bytes();
    let mut i = 0usize;
    while i + 10 < bytes.len() {
        if &bytes[i..i + 10] == b"__kyvelix_" {
            let mut j = i + 10;
            while j < bytes.len() && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_') {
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

#[derive(Default)]
struct Stats {
    calls: AtomicU64,
    arg_bytes: AtomicU64,
    reply_bytes: AtomicU64,
    ns: AtomicU64,
}

fn register_hosts(ctx: &mut dyn JsContextHandle, p: &Preludes, stats: Arc<Stats>) {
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
    let _ = ctx.register_fn(
        "__kyvelix_perf_anchor",
        1,
        Box::new(|_c, _args| Ok(serde_json::Value::Null)),
    );
    for name in &p.host_names {
        if name == "__kyvelix_load_lazy_tables" || name == "__kyvelix_perf_anchor" {
            continue;
        }
        let st = Arc::clone(&stats);
        let is_vis_batch = name == "__kyvelix_inline_vis_batch";
        let _ = ctx.register_fn(
            name,
            0,
            Box::new(move |_c, args| {
                let t0 = Instant::now();
                let mut ab = 0usize;
                let mut payload = String::new();
                for a in args {
                    let s = a.to_display_string();
                    ab += s.len();
                    if is_vis_batch && payload.is_empty() {
                        payload = s;
                    }
                }
                let reply = if is_vis_batch {
                    let n = serde_json::from_str::<serde_json::Value>(&payload)
                        .ok()
                        .and_then(|v| v.get("targets").and_then(|t| t.as_array()).map(|a| a.len()))
                        .unwrap_or(0);
                    let results: Vec<serde_json::Value> = (0..n)
                        .map(|_| serde_json::json!({"visible":true,"display_none":false,"visibility_hidden":false,"hidden_subtree":false}))
                        .collect();
                    serde_json::json!({"ok": true, "results": results})
                } else {
                    serde_json::Value::Null
                };
                let rb = serde_json::to_string(&reply).map(|s| s.len()).unwrap_or(0);
                st.calls.fetch_add(1, Ordering::Relaxed);
                st.arg_bytes.fetch_add(ab as u64, Ordering::Relaxed);
                st.reply_bytes.fetch_add(rb as u64, Ordering::Relaxed);
                st.ns.fetch_add(t0.elapsed().as_nanos() as u64, Ordering::Relaxed);
                Ok(reply)
            }),
        );
    }
}

fn load_fixture(ctx: &mut dyn JsContextHandle, html: &str) {
    let js_html = serde_json::to_string(html).unwrap();
    let code = format!(
        "try {{ (globalThis[Symbol.for('kyvelix.internal')]||(globalThis[Symbol.for('kyvelix.internal')]=Object.create(null))).__kyvelix_load_document({}, {}, null, true, {}, {}, {}, {}) }} catch (e) {{ 'ERR:' + e }}",
        js_html,
        serde_json::to_string("http://127.0.0.1/index.html").unwrap(),
        serde_json::to_string("text/html").unwrap(),
        serde_json::to_string("").unwrap(),
        serde_json::to_string("").unwrap(),
        serde_json::to_string("").unwrap(),
    );
    let _ = ctx.eval(&code, "load-document");
    let _ = ctx.run_jobs();
    let _ = ctx.eval(
        "if ((globalThis[Symbol.for('kyvelix.internal')]||(globalThis[Symbol.for('kyvelix.internal')]=Object.create(null))).__kyvelix_dcl) (globalThis[Symbol.for('kyvelix.internal')]||(globalThis[Symbol.for('kyvelix.internal')]=Object.create(null))).__kyvelix_dcl();",
        "dcl",
    );
    let _ = ctx.run_jobs();
}

fn eval_num(ctx: &mut dyn JsContextHandle, expr: &str) -> f64 {
    ctx.eval(expr, "bench")
        .ok()
        .and_then(|v| v.to_json().as_f64())
        .unwrap_or(-1.0)
}

fn main() {
    let p = load_preludes();
    let stats = Arc::new(Stats::default());
    let inner = Runtime::with_options(RuntimeOptions::default()).expect("runtime");
    inner.set_prop_source_loc(true);
    let rt = QuickJsRuntime::from_runtime(inner);
    let mut ctx = rt.new_context().expect("context");
    let _ = ctx.register_fn("__kyvelix_console_log", 2, Box::new(|_c: &mut dyn JsContextHandle, _a: &[Box<dyn jsrt::engine::JsValueHandle>]| Ok(serde_json::Value::Null)));
    let _ = ctx.register_fn("__kyvelix_timer_now", 0, Box::new(|_c: &mut dyn JsContextHandle, _a: &[Box<dyn jsrt::engine::JsValueHandle>]| Ok(serde_json::json!(0))));
    let _ = ctx.register_fn("__kyvelix_pump_timers", 0, Box::new(|_c: &mut dyn JsContextHandle, _a: &[Box<dyn jsrt::engine::JsValueHandle>]| Ok(serde_json::Value::Null)));
    register_hosts(&mut *ctx, &p, Arc::clone(&stats));

    let console_bc = jsrt::snapshot::compile_for_handle(&mut *ctx, &p.console, "console-prelude.js").expect("console bc");
    jsrt::snapshot::install_for_handle(&mut *ctx, &console_bc, &p.console).expect("install console");
    let _ = ctx.eval_and_run_jobs(&p.sweep, "ky-sweep");
    if p.main.is_empty() {
        let dom_bc = jsrt::snapshot::compile_for_handle(&mut *ctx, &p.dom, "src/prelude.js").expect("compile dom");
        jsrt::snapshot::install_for_handle(&mut *ctx, &dom_bc, &p.dom).expect("install dom");
    } else {
        ctx.eval_bytecode(&p.main, "src/prelude.js").expect("install dom main");
    }
    let _ = ctx.run_jobs();
    let fp_bc = jsrt::snapshot::compile_for_handle(&mut *ctx, &p.fp, "fp-prelude.js").expect("fp bc");
    jsrt::snapshot::install_for_handle(&mut *ctx, &fp_bc, &p.fp).expect("install fp");
    let _ = ctx.eval_and_run_jobs(&p.canvas_repair, "ky-canvas-repair");
    let _ = ctx.eval_and_run_jobs(&p.ua_push, "effective-ua");
    let _ = ctx.eval_and_run_jobs(&p.body_brand, "body-brand-patch.js");
    let _ = ctx.eval_and_run_jobs(&p.dict_helpers, "dict-link-helpers.js");
    ctx.gc();
    let _ = ctx.eval_and_run_jobs(
        "try { var I = globalThis[Symbol.for('kyvelix.internal')]||(globalThis[Symbol.for('kyvelix.internal')]=Object.create(null)); I.__kyExtractMode = true; I.__kyScrapeGeometry = true; I.__kyScrapeLazyCss = true; I.__kyScrapeInlineVis = true; I.__kyScrapePersonaViewport = true; } catch (_) {}",
        "ky-extract-mode",
    );

    let fixtures: [(&str, &str); 3] = [
        ("hn", "/tmp/opencode/w425a-fixtures/hn/index.html"),
        ("github", "/tmp/opencode/w425a-fixtures/github/index.html"),
        ("large", "/tmp/opencode/w425a-fixtures/large/index.html"),
    ];
    println!("== W463A outerHTML (real prelude, QuickJS) ==");
    println!("fixture | html_B | outer_cold_ms | outer_len | outer_warm_ms");
    for (name, path) in fixtures {
        let html = std::fs::read_to_string(path).unwrap_or_default();
        if html.is_empty() {
            continue;
        }
        load_fixture(&mut *ctx, &html);
        let t = Instant::now();
        let outer_len = eval_num(&mut *ctx, "document.documentElement.outerHTML.length");
        let outer_cold = t.elapsed().as_secs_f64() * 1000.0;
        let t = Instant::now();
        let _ = eval_num(&mut *ctx, "document.documentElement.outerHTML.length");
        let outer_warm = t.elapsed().as_secs_f64() * 1000.0;
        println!(
            "{name} | {} | {outer_cold:.2} | {outer_len:.0} | {outer_warm:.2}",
            html.len()
        );
    }

    let gh = std::fs::read_to_string("/tmp/opencode/w459a-github.html").unwrap_or_default();
    if !gh.is_empty() {
        load_fixture(&mut *ctx, &gh);
        println!("== W463A repeated DOM scans (1000 calls, w459a-github {} B) ==", gh.len());
        let ops: [(&str, &str); 12] = [
            ("qsa_tag_div", "document.querySelectorAll('div').length"),
            ("qsa_class_Box-row", "document.querySelectorAll('.Box-row').length"),
            ("qsa_class_d-flex", "document.querySelectorAll('.d-flex').length"),
            ("qsa_attr_href", "document.querySelectorAll('a[href]').length"),
            ("qsa_attr_testid", "document.querySelectorAll('[data-testid]').length"),
            ("qsa_complex_desc", "document.querySelectorAll('div span').length"),
            ("qsa_complex_child", "document.querySelectorAll('div > span').length"),
            ("qs_first", "document.querySelector('div').tagName.length"),
            ("getByTag_div", "document.getElementsByTagName('div').length"),
            ("getByClass_Box-row", "document.getElementsByClassName('Box-row').length"),
            ("getById_hit", "(document.getElementById('repo-content')||{tagName:''}).tagName.length"),
            ("textContent_body", "document.body.textContent.length"),
        ];
        let iters: usize = std::env::var("W463A_ITERS").ok().and_then(|s| s.parse().ok()).unwrap_or(1000);
        let vis_iters: usize = std::env::var("W463A_VIS_ITERS").ok().and_then(|s| s.parse().ok()).unwrap_or(20);
        for (name, expr) in ops {
            let js = format!(
                "(function(){{var t=(typeof performance!=='undefined'&&performance.now)?performance.now():Date.now();var n=0;for(var i=0;i<{iters};i++){{n+={expr};}}var d=((typeof performance!=='undefined'&&performance.now)?performance.now():Date.now())-t;return d;}})()"
            );
            let ms = eval_num(&mut *ctx, &js);
            println!("scan | {name} | iters={iters} | total_ms={ms:.2} | us_per_op={:.2}", ms * 1000.0 / iters as f64);
        }
        // Inline visibility map: cold first call, then repeated __kyInlineVisEl.
        let vis_cold_js = "(function(){var I=globalThis[Symbol.for('kyvelix.internal')];var t=(typeof performance!=='undefined'&&performance.now)?performance.now():Date.now();var v=I.__kyInlineVisEl(document.body);var d=((typeof performance!=='undefined'&&performance.now)?performance.now():Date.now())-t;return d;})()";
        let vis_cold = eval_num(&mut *ctx, vis_cold_js);
        println!("inline_vis_cold | 1_call | total_ms={vis_cold:.2}");
        let dbg = ctx.eval("(function(){var I=globalThis[Symbol.for('kyvelix.internal')];var e0=I.__kyDomEpochGet();var v1=I.__kyInlineVisEl(document.body);var e1=I.__kyDomEpochGet();var v2=I.__kyInlineVisEl(document.body);var e2=I.__kyDomEpochGet();return [e0,e1,e2,!!v1,!!v2];})()", "dbg").ok().map(|v| v.to_json());
        println!("debug | {dbg:?}");
        let vis_js = format!("(function(){{var I=globalThis[Symbol.for('kyvelix.internal')];var els=[document.body];var all=document.querySelectorAll('div');for(var i=0;i<all.length&&i<8;i++)els.push(all[i]);var t=(typeof performance!=='undefined'&&performance.now)?performance.now():Date.now();var n=0;for(var r=0;r<{vis_iters};r++){{for(var j=0;j<els.length;j++){{var v=I.__kyInlineVisEl(els[j]);if(v)n++;}}}}var d=((typeof performance!=='undefined'&&performance.now)?performance.now():Date.now())-t;return d;}})()");
        let vis_ms = eval_num(&mut *ctx, &vis_js);
        println!("inline_vis | {vis_iters}x9_els | total_ms={vis_ms:.2}");
    }
}
