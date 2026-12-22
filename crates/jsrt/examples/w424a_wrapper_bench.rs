//! KYVELIX-W424A — lazy DOM wrapper bridge benchmarks (QuickJS + JSC).
//!
//! Run:
//!   cargo run --release -p jsrt --example w424a_wrapper_bench
//!   cargo run --release -p jsrt --features backend-jsc --example w424a_wrapper_bench
//!
//! Measures (per engine):
//! 1. host-call baseline, handle resolve/unwrap, cached wrap, first wrap
//!    (create) — ns/op over large JS loops (empty-loop overhead subtracted);
//! 2. 10k create+drop with GC + finalizer/ prune;
//! 3. per-node wrapper reads vs one bridge bulk read vs the W386A-style
//!    JSON-payload host call (JSON.stringify/parse per op);
//! 4. live memory per wrapper (QuickJS heap; JSC RSS) and reclamation after
//!    dropping the wrappers.

#[path = "../tests/support/dom_wrapper_bridge.rs"]
mod support;

use std::sync::Arc;
use std::time::Instant;

use jsrt::dom_wrapper::{
    DomWrapperBridge, BULK_ATTRS, BULK_LINKS, BULK_TEXT, BULK_VISIBLE_ONLY,
};
use jsrt::engine::{JsContextHandle, JsEngine, JsRuntimeHandle, RuntimeOptions};
use serde_json::{json, Value};

use support::DomArenaBridge;

struct BenchWorld {
    ctx: Box<dyn JsContextHandle>,
    rt: Arc<dyn JsRuntimeHandle>,
    bridge: Arc<DomArenaBridge>,
}

impl BenchWorld {
    fn from_rt(rt: Arc<dyn JsRuntimeHandle>, doc: dom::Document) -> Self {
        let mut ctx = rt.new_context().expect("context");
        let bridge = DomArenaBridge::new(doc);
        support::install(&mut *ctx, bridge.clone()).expect("install bridge");
        Self { ctx, rt, bridge }
    }

    fn js(&mut self, body: &str) -> Value {
        let code = format!(
            "(function(){{var WB=globalThis[Symbol.for('kyvelix.internal')].__kyvelix_dom_bridge;{body}}})()"
        );
        let probe = format!("JSON.stringify({code})");
        let v = self
            .ctx
            .eval_and_run_jobs(&probe, "w424a-bench.js")
            .unwrap_or_else(|e| panic!("eval failed: {e}\n{body}"));
        let raw = v.to_json();
        let text = raw.as_str().unwrap_or_else(|| panic!("no JSON: {raw}"));
        serde_json::from_str(text).unwrap_or_else(|e| panic!("bad JSON {text}: {e}"))
    }

    fn timed(&mut self, body: &str) -> (Value, f64) {
        let t0 = Instant::now();
        let v = self.js(body);
        (v, t0.elapsed().as_secs_f64())
    }

    fn collect(&mut self) {
        self.ctx.gc();
        let _ = self.ctx.run_jobs();
        self.ctx.gc();
        let _ = self.ctx.run_jobs();
    }
}

fn rss_kb() -> u64 {
    let statm = std::fs::read_to_string("/proc/self/statm").unwrap_or_default();
    let resident: u64 = statm
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    resident * 4
}

fn spans_doc(n: u32) -> dom::Document {
    let mut doc = dom::Document::new();
    let root = doc.create_element("div");
    for _ in 0..n {
        let s = doc.create_element("span");
        doc.append_child(root, s).unwrap();
    }
    doc
}

/// N anchors under a root div: ids root=0, anchor_i = 1 + 2*i, text = 2 + 2*i.
fn anchors_doc(n: u32) -> dom::Document {
    let mut doc = dom::Document::new();
    let root = doc.create_element("div");
    for i in 0..n {
        let a = doc.create_element("a");
        doc.set_attribute(a, "data-i", &i.to_string());
        doc.set_attribute(a, "href", &format!("/p/{i}"));
        let t = doc.create_text(&format!("row {i}"));
        doc.append_child(root, a).unwrap();
        doc.append_child(a, t).unwrap();
    }
    doc
}

fn register_mock_json_call(ctx: &mut dyn JsContextHandle, bridge: Arc<DomArenaBridge>) {
    // W386A-style JSON payload host call: JS stringifies a request, the host
    // parses JSON, answers JSON, JS parses it back. Mirrors offset_bridge's
    // wire shape so the bulk bridge can be compared on the same engine.
    let _ = ctx.register_fn(
        "__kyvelix_bench_json_call",
        1,
        Box::new(move |_ctx, args: &[Box<dyn jsrt::engine::JsValueHandle>]| {
            let payload = args
                .first()
                .map(|a| a.to_display_string())
                .unwrap_or_default();
            let req: Value = serde_json::from_str(&payload).unwrap_or(Value::Null);
            let node = req.get("node").and_then(|v| v.as_u64()).unwrap_or(0);
            let name = req.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let attr = bridge.node_attr(node, name);
            let reply = json!({ "value": attr });
            Ok(Value::String(serde_json::to_string(&reply).unwrap()))
        }),
    );
}

fn bench_engine(name: &str, engine: &dyn JsEngine) {
    println!("[w424a-bench] ===== engine: {name} =====");

    // ---- 1/2: ops on a 50k-span document --------------------------------
    let rt: Arc<dyn JsRuntimeHandle> =
        Arc::from(engine.new_runtime(RuntimeOptions::default()).expect("runtime"));
    // install timing (context create + bridge install)
    let t_install = Instant::now();
    let mut w = BenchWorld::from_rt(rt.clone(), spans_doc(50_000));
    let install_us = t_install.elapsed().as_secs_f64() * 1e6;
    println!("[w424a-bench] ctx+bridge install (incl. 50k-node doc build) = {:.1} us", install_us);

    const N: u64 = 200_000;
    let loop_base = w
        .timed(&format!("var s=0; for (var i=0;i<{N};i++) s+=i; return s;"))
        .1;
    let ns_per = |secs: f64| ((secs - loop_base).max(0.0) / N as f64) * 1e9;

    // host-call floor: WB.live() = one host fn call with token arg.
    let (_, d) = w.timed(&format!("var s=0; for (var i=0;i<{N};i++) s+=WB.live(); return s;"));
    let host_call_ns = ns_per(d);
    // unwrap = one host resolve call (handle -> node via WrapperTable).
    let (_, d) = w.timed(&format!(
        "var x=WB.wrap(1); var s=0; for (var i=0;i<{N};i++) s+=WB.unwrap(x); return s;"
    ));
    let unwrap_ns = ns_per(d);
    // cached wrap = ensure host call (idempotent) + WeakRef identity lookup.
    let (_, d) = w.timed(&format!(
        "var s=0; for (var i=0;i<{N};i++) s+=WB.wrap(1)===null?0:1; return s;"
    ));
    let cached_wrap_ns = ns_per(d);
    // first wrap (create) over 50k unique nodes: JS loop reads WB.wrap(n).
    const CREATE_N: u64 = 50_000;
    let t_create = Instant::now();
    let created = w.js(&format!(
        "var s=0; for (var i=0;i<{CREATE_N};i++) {{ var x=WB.wrap(1+i); if (x!==null) s++; }} return s;"
    ));
    let create_secs = t_create.elapsed().as_secs_f64();
    let create_ns = ((create_secs - loop_base * (CREATE_N as f64 / N as f64)).max(0.0)
        / CREATE_N as f64)
        * 1e9;
    assert_eq!(created, json!(CREATE_N));
    println!(
        "[w424a-bench] host_call(resolve-token-only) {:.0} ns | unwrap(resolve handle->node) {:.0} ns | cached_wrap(ensure+identity) {:.0} ns | first_wrap(create handle+wrapper) {:.0} ns",
        host_call_ns, unwrap_ns, cached_wrap_ns, create_ns
    );

    // 10k create+drop: fresh 10k-node world, wrap each once, drop, GC,
    // finalizers release handles, prune.
    let rt10: Arc<dyn JsRuntimeHandle> =
        Arc::from(engine.new_runtime(RuntimeOptions::default()).expect("runtime"));
    let mut w10 = BenchWorld::from_rt(rt10, spans_doc(10_000));
    w10.collect();
    let t10 = Instant::now();
    let out = w10.js(
        "for (var i=0;i<10000;i++) { var x = WB.wrap(1+i); } return { live: WB.live() };",
    );
    let create10_ms = t10.elapsed().as_secs_f64() * 1e3;
    assert_eq!(out["live"], json!(10_000));
    let t_gc = Instant::now();
    w10.collect();
    let _ = w10.bridge.prune_handles();
    let gc_ms = t_gc.elapsed().as_secs_f64() * 1e3;
    let live_after = w10.bridge.live_handle_count();
    println!(
        "[w424a-bench] 10k create+drop: create {:.2} ms ({:.0} ns/op), gc+finalize+prune {:.2} ms, live after {live_after}",
        create10_ms, create10_ms * 1e6 / 10_000.0, gc_ms
    );

    // ---- 3: bulk read vs per-node wrapper calls vs JSON-per-call -------
    let rt_b: Arc<dyn JsRuntimeHandle> =
        Arc::from(engine.new_runtime(RuntimeOptions::default()).expect("runtime"));
    let mut wb = BenchWorld::from_rt(rt_b, anchors_doc(2000));
    register_mock_json_call(&mut *wb.ctx, wb.bridge.clone());

    const PER_NODE_K: u64 = 200;
    const REPS: u64 = 20;
    // wrapper getAttribute + textContent per node: 2 host calls / node.
    let (_, d_wrap) = wb.timed(&format!(
        "var s=0; for (var r=0;r<{REPS};r++) {{ for (var i=0;i<{PER_NODE_K};i++) {{ var a=WB.wrap(1+2*i); s+=a.getAttribute('data-i').length; s+=a.textContent.length; }} }} return s;"
    ));
    let wrap_host_ops = REPS * PER_NODE_K * 2;
    let wrap_us_per_node = d_wrap * 1e6 / (REPS * PER_NODE_K) as f64;
    let wrap_us_per_host_op = d_wrap * 1e6 / wrap_host_ops as f64;

    // bulk read: one host call returns text+attrs+links for root (2000 rows).
    let flags = BULK_TEXT | BULK_ATTRS | BULK_LINKS | BULK_VISIBLE_ONLY;
    let (bulk_val, d_bulk) = wb.timed(&format!(
        "var r=WB.wrap(0); var s=0; for (var k=0;k<{REPS};k++) {{ var b=r.bulkRead({flags}); s+=b.text.length; }} return s;"
    ));
    let bulk_us = d_bulk * 1e6 / REPS as f64;
    let bulk_us_per_node = bulk_us / 2000.0;
    assert!(bulk_val.as_u64().unwrap() > 0);
    let t_rust = Instant::now();
    for _ in 0..REPS {
        let v = wb.bridge.bulk_read(0, flags).expect("rust bulk");
        std::hint::black_box(v);
    }
    let bulk_rust_us = t_rust.elapsed().as_secs_f64() * 1e6 / REPS as f64;

    // JSON-per-call baseline: JSON.stringify request / JSON.parse reply per
    // op through a host fn (the current offset-bridge wire shape).
    let (_, d_json) = wb.timed(&format!(
        "var s=0; for (var r=0;r<{REPS};r++) {{ for (var i=0;i<{PER_NODE_K};i++) {{ var req=JSON.stringify({{node:1+2*i,name:'data-i'}}); var res=JSON.parse(__kyvelix_bench_json_call(req)); s+=res.value.length; }} }} return s;"
    ));
    let json_us_per_op = d_json * 1e6 / (REPS * PER_NODE_K) as f64;

    println!(
        "[w424a-bench] 2000-row doc: wrapper getAttr+textContent {:.2} us/node ({:.2} us/host-op) | JSON-per-call {:.2} us/op | bulk_read {:.1} us total ({:.3} us/node, 1 host call; Rust snapshot {:.1} us, JS conversion {:.1} us)",
        wrap_us_per_node, wrap_us_per_host_op, json_us_per_op, bulk_us, bulk_us_per_node,
        bulk_rust_us, (bulk_us - bulk_rust_us).max(0.0)
    );

    // ---- 4: memory per live wrapper ------------------------------------
    let rt_m: Arc<dyn JsRuntimeHandle> =
        Arc::from(engine.new_runtime(RuntimeOptions::default()).expect("runtime"));
    let mut wm = BenchWorld::from_rt(rt_m, spans_doc(50_000));
    wm.collect();
    let rss0 = rss_kb();
    let heap0 = wm.rt.heap_bytes();
    const LIVE_N: u64 = 50_000;
    let out = wm.js(&format!(
        "globalThis.__keep=[]; for (var i=0;i<{LIVE_N};i++) globalThis.__keep.push(WB.wrap(1+i)); return globalThis.__keep.length;"
    ));
    assert_eq!(out, json!(LIVE_N));
    let rss1 = rss_kb();
    let heap1 = wm.rt.heap_bytes();
    let live1 = wm.bridge.live_handle_count();
    let rss_per = (rss1.saturating_sub(rss0) * 1024) as f64 / LIVE_N as f64;
    let heap_per = match (heap0, heap1) {
        (Some(a), Some(b)) => (b.saturating_sub(a)) as f64 / LIVE_N as f64,
        _ => f64::NAN,
    };
    wm.js("globalThis.__keep=null; return 1;");
    wm.collect();
    let _ = wm.bridge.prune_handles();
    let rss2 = rss_kb();
    let heap2 = wm.rt.heap_bytes();
    let live_after_gc = wm.bridge.live_handle_count();
    // Context-teardown path (JSC's C API does not deliver FR callbacks).
    let _ = wm.js("return WB.releaseAll();");
    wm.collect();
    let _ = wm.bridge.prune_handles();
    let rss3 = rss_kb();
    let live2 = wm.bridge.live_handle_count();
    println!(
        "[w424a-bench] memory {LIVE_N} live wrappers: live_handles {live1}->gc {live_after_gc}->teardown {live2} | RSS +{rss_per:.0} B/wrapper ({rss0}->{rss1}->{rss2}->{rss3} KiB) | JS heap {heap_per:.0} B/wrapper ({heap0:?}->{heap1:?}->{heap2:?} B)",
    );
}

fn main() {
    bench_engine("quickjs", &jsrt::backends::quickjs::QuickJsEngine);
    #[cfg(feature = "backend-jsc")]
    bench_engine("jsc", &jsrt::backends::jsc::JscEngine);
    #[cfg(not(feature = "backend-jsc"))]
    println!("[w424a-bench] jsc: not compiled (build with --features backend-jsc)");
}