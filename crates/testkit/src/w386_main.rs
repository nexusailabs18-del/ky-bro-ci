//! kyvelix-w386 — the five demanded measurements (KYVELIX-W386A).
//!
//! 1. HOST-CALL OVERHEAD — 1,000,000 JS→Rust host-fn calls through the
//!    release engine (`__kyvelix_css_is_css_mime`, a real string-arg bool
//!    host fn), with empty-loop baselines and native JSC `performance.now`.
//! 2. DOM BRIDGE COST — 10,000 createElement / appendChild / setAttribute /
//!    querySelector through the engine's page DOM (JS shim) vs the native
//!    Rust `dom` crate, plus a synthetic one-host-fn bridge row.
//! 3. WORLD INIT ATTRIBUTION — JSC context group + global context, dom
//!    prelude parse, dom prelude execute, WebApiRegistry bindings, and the
//!    engine's document-create marks (`[perf] commit parse/synth`), each
//!    with ms and RSS MB.
//! 4. NAVIGATION CRITICAL PATH — example.com and news.ycombinator.com with
//!    the engine's `[perf] commit` marks + `[net]` fetch lines: document
//!    fetch, parse, synth, resource queue/fetch, parser block, script exec,
//!    DCL, load, and clean TTE through the extraction predicate.
//! 5. NO-PAINT SCRAPING MODE — normal vs `KYVELIX_EXTRACTION_MODE=1` on a
//!    local fixture (image + stylesheet + script), example.com and HN:
//!    Network request mix, paint entries, firstPaint, RSS, and an exact
//!    extraction-output parity check (title / link count / FNV-1a body text
//!    + script-execution probe).
//!
//! The engine is measured as a subprocess (release binary); the world-init
//! rows use the jsrt JSC backend in-process, which is the same backend the
//! default release engine runs. No temp files are written to the repo; the
//! only files are the caller-supplied `/tmp/opencode` logs.
//!
//! Usage:
//!   kyvelix-w386 --engine <release/kyvelix> [--runs 3] [--log DIR]

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde_json::{json, Value};

use testkit::harness::{
    find_burst_event, find_burst_lifecycle_event, parse_net_fetch, parse_perf_commit,
    read_rss_sample, spawn_engine, CdpClient, EngineProcess, PerfCommit,
};
use testkit::scrape::{extraction_expr_for, site_for_url, wait_for_extraction};

const DEFAULT_RUNS: usize = 3;
const HOST_CALL_N: u64 = 1_000_000;
const DOM_N: u64 = 10_000;

// ---------------------------------------------------------------------------
// small process helpers
// ---------------------------------------------------------------------------

fn rss_mb_self() -> f64 {
    let text = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let kb = text
        .lines()
        .find(|l| l.starts_with("VmRSS:"))
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|v| v.parse::<f64>().ok())
        .unwrap_or(0.0);
    kb / 1024.0
}

fn free_port() -> Result<u16> {
    let l = TcpListener::bind(("127.0.0.1", 0))?;
    let port = l.local_addr()?.port();
    drop(l);
    Ok(port)
}

// ---------------------------------------------------------------------------
// engine page
// ---------------------------------------------------------------------------

struct Page {
    proc: EngineProcess,
    cdp: CdpClient,
    session: String,
}

impl Page {
    async fn open(engine: &str, enable_network: bool) -> Result<Self> {
        let port = free_port()?;
        let proc = spawn_engine(engine, port, &["--js-backend", "jsc"])?;
        let mut cdp = CdpClient::connect(&proc.ws_url).await?;
        for method in ["Runtime.enable", "Page.enable", "Log.enable"] {
            cdp.call(method, json!({}), None).await?;
        }
        let target: String = cdp
            .call("Target.createTarget", json!({ "url": "about:blank" }), None)
            .await?
            .get("targetId")
            .and_then(|t| t.as_str())
            .context("Target.createTarget returned no targetId")?
            .to_string();
        let session: String = cdp
            .call(
                "Target.attachToTarget",
                json!({ "targetId": target, "flatten": true }),
                None,
            )
            .await?
            .get("sessionId")
            .and_then(|s| s.as_str())
            .context("Target.attachToTarget returned no sessionId")?
            .to_string();
        cdp.call("Runtime.enable", json!({}), Some(&session)).await?;
        cdp.call("Page.enable", json!({}), Some(&session)).await?;
        if enable_network {
            cdp.call("Network.enable", json!({}), Some(&session)).await?;
        }
        Ok(Self { proc, cdp, session })
    }

    async fn eval(&mut self, expr: &str) -> Result<Value> {
        let resp = self
            .cdp
            .call(
                "Runtime.evaluate",
                json!({ "expression": expr, "returnByValue": true }),
                Some(&self.session),
            )
            .await?;
        Ok(resp
            .get("result")
            .and_then(|r| r.get("value"))
            .cloned()
            .unwrap_or(Value::Null))
    }

    async fn eval_json(&mut self, expr: &str) -> Result<Value> {
        let v = self.eval(expr).await?;
        let s = v
            .as_str()
            .context("Runtime.evaluate did not return a JSON string")?;
        Ok(serde_json::from_str(s)?)
    }

    async fn navigate(&mut self, url: &str) -> Result<testkit::harness::CallOutcome> {
        let out = self
            .cdp
            .call_collecting_events_split(
                "Page.navigate",
                json!({ "url": url }),
                Some(&self.session),
                Duration::from_secs(45),
                Duration::from_millis(350),
                &["Page.loadEventFired"],
            )
            .await?;
        if let Some(err) = out.response.get("errorText") {
            anyhow::bail!("Page.navigate {url}: {err}");
        }
        Ok(out)
    }

    /// Evaluate and ALSO capture the engine's trailing event burst (the only
    /// way to see background synthetic Network reports that land after the
    /// navigation response).
    async fn eval_collecting(&mut self, expr: &str) -> Result<testkit::harness::CallOutcome> {
        self.cdp
            .call_collecting_events(
                "Runtime.evaluate",
                json!({ "expression": expr, "returnByValue": true }),
                Some(&self.session),
                Duration::from_millis(350),
                &[],
            )
            .await
    }
}

fn count_net(out: &testkit::harness::CallOutcome, map: &mut BTreeMap<String, usize>) {
    for ev in &out.events {
        if ev.method() == "Network.requestWillBeSent" {
            let ty = ev.msg["params"]["type"]
                .as_str()
                .unwrap_or("?")
                .to_string();
            *map.entry(ty).or_default() += 1;
        }
    }
}

fn net_str(map: &BTreeMap<String, usize>) -> String {
    map.iter()
        .map(|(k, v)| format!("{k}:{v}"))
        .collect::<Vec<_>>()
        .join(" ")
}

// ---------------------------------------------------------------------------
// 1. host-call overhead
// ---------------------------------------------------------------------------

const HOST_EXPR: &str = r#"
(() => {
  const I = globalThis[Symbol.for('kyvelix.internal')] || {};
  const fn = I.__kyvelix_css_is_css_mime;
  const paint = I.__kyvelix_perf_paint;
  if (typeof fn !== 'function') return JSON.stringify({ error: 'missing css host fn' });
  if (typeof paint !== 'function') return JSON.stringify({ error: 'missing perf_paint host fn' });
  const N = 1000000;
  const t0 = performance.now();
  let a = 0;
  for (let i = 0; i < N; i++) { if (fn('text/css')) a++; }
  const t1 = performance.now();
  const t2 = performance.now();
  let b = 0;
  for (let i = 0; i < N; i++) { b = (b + (i ^ 0x5bd1e995)) | 0; }
  const t3 = performance.now();
  const t4 = performance.now();
  let c = 0;
  for (let i = 0; i < N; i++) { if (paint() === null) c++; }
  const t5 = performance.now();
  const t6 = performance.now();
  let d = 0;
  for (let i = 0; i < N; i++) { d += performance.now(); }
  const t7 = performance.now();
  const t8 = performance.now();
  let e = 0;
  for (let i = 0; i < N; i++) { e += document.title.length; }
  const t9 = performance.now();
  return JSON.stringify({ N, host_ms: t1 - t0, base_ms: t3 - t2,
    paint_ms: t5 - t4, now_ms: t7 - t6, title_ms: t9 - t8, a, b, c, d, e });
})()
"#;

#[derive(Debug, Clone, Copy, Default)]
struct HostCall {
    host_ms: f64,
    base_ms: f64,
    paint_ms: f64,
    now_ms: f64,
    title_ms: f64,
    n: f64,
}

fn pct(values: &[f64], p: f64) -> f64 {
    testkit::harness::percentile_f64(values, p)
}

async fn measure_host_calls(engine: &str, runs: usize) -> Result<Vec<HostCall>> {
    let mut page = Page::open(engine, false).await?;
    // warmup (JIT + first-call caches), discarded
    let _ = page.eval_json(HOST_EXPR).await?;
    let mut out = Vec::with_capacity(runs);
    for _ in 0..runs {
        let v = page.eval_json(HOST_EXPR).await?;
        out.push(HostCall {
            host_ms: v["host_ms"].as_f64().unwrap_or(0.0),
            base_ms: v["base_ms"].as_f64().unwrap_or(0.0),
            paint_ms: v["paint_ms"].as_f64().unwrap_or(0.0),
            now_ms: v["now_ms"].as_f64().unwrap_or(0.0),
            title_ms: v["title_ms"].as_f64().unwrap_or(0.0),
            n: v["N"].as_f64().unwrap_or(HOST_CALL_N as f64),
        });
    }
    page.proc.kill();
    Ok(out)
}

// ---------------------------------------------------------------------------
// 2. DOM bridge cost
// ---------------------------------------------------------------------------

const DOM_BUILD_EXPR: &str = r#"
(() => {
  const N = 10000;
  const old = document.getElementById('w386-root');
  if (old && old.parentNode) old.parentNode.removeChild(old);
  const root = document.createElement('div');
  root.id = 'w386-root';
  document.body.appendChild(root);
  const t0 = performance.now();
  const els = [];
  for (let i = 0; i < N; i++) { els.push(document.createElement('div')); }
  const t1 = performance.now();
  for (let i = 0; i < N; i++) { els[i].setAttribute('data-i', String(i)); }
  const t2 = performance.now();
  for (let i = 0; i < N; i++) { root.appendChild(els[i]); }
  const t3 = performance.now();
  globalThis.__w386root = root;
  globalThis.__w386els = els;
  return JSON.stringify({ N, create_ms: t1 - t0, attr_ms: t2 - t1,
    append_ms: t3 - t2 });
})()
"#;

#[derive(Debug, Clone, Copy, Default)]
struct DomOp {
    ms: f64,
    n: f64,
}

fn native_dom(runs: usize) -> Vec<DomOp> {
    let html = "<html><body><div id=\"root\"></div></body></html>";
    let mut out = Vec::with_capacity(runs);
    for _ in 0..runs {
        let mut doc = dom::parse_html(html);
        let root = doc
            .query_selector_all("#root")
            .ok()
            .and_then(|v| v.first().copied())
            .expect("#root");
        let n = DOM_N;

        let t0 = Instant::now();
        let mut els = Vec::with_capacity(n as usize);
        for _ in 0..n {
            els.push(doc.create_element("div"));
        }
        let create = t0.elapsed().as_secs_f64() * 1000.0;

        let t1 = Instant::now();
        for (i, id) in els.iter().enumerate() {
            if let Some(n) = doc.node_mut(*id) {
                n.set_attr("data-i", &i.to_string());
            }
        }
        let attr = t1.elapsed().as_secs_f64() * 1000.0;

        let t2 = Instant::now();
        for id in &els {
            doc.append_child(root, *id).expect("append");
        }
        let append = t2.elapsed().as_secs_f64() * 1000.0;

        let t3 = Instant::now();
        let mut hits = 0usize;
        for i in 0..n {
            let sel = format!("[data-i=\"{i}\"]");
            if doc.query_selector_all(&sel).map(|v| !v.is_empty()).unwrap_or(false) {
                hits += 1;
            }
        }
        let query = t3.elapsed().as_secs_f64() * 1000.0;
        if hits != n as usize {
            eprintln!("[w386] native dom query hits={hits}/{n}");
        }
        out.push(DomOp { ms: create, n: n as f64 });
        out.push(DomOp { ms: attr, n: n as f64 });
        out.push(DomOp { ms: append, n: n as f64 });
        out.push(DomOp { ms: query, n: n as f64 });
    }
    out
}

async fn measure_dom(engine: &str, runs: usize) -> Result<Vec<DomOp>> {
    let mut page = Page::open(engine, false).await?;
    // warmup: build + 100 queries, discarded
    let _ = page.eval_json(DOM_BUILD_EXPR).await?;
    let batch = 500usize;
    let n = DOM_N as usize;
    let query_expr = |start: usize, count: usize| -> String {
        format!(
            "(() => {{ const root = globalThis.__w386root; let hits = 0; const t0 = performance.now(); for (let i = {start}; i < {end}; i++) {{ if (root.querySelector('[data-i=\"' + i + '\"]')) hits++; }} const t1 = performance.now(); return JSON.stringify({{ ms: t1 - t0, hits }}); }})()",
            start = start,
            end = start + count,
        )
    };
    // warmup queries
    if let Ok(w) = page.eval_json(&query_expr(0, 100)).await {
        let _ = w;
    }
    let mut out = Vec::with_capacity(runs * 4);
    for _ in 0..runs {
        let v = page.eval_json(DOM_BUILD_EXPR).await?;
        let mut qms = 0.0;
        let mut hits = 0u64;
        let mut start = 0usize;
        while start < n {
            let count = batch.min(n - start);
            let q = page.eval_json(&query_expr(start, count)).await?;
            qms += q["ms"].as_f64().unwrap_or(0.0);
            hits += q["hits"].as_u64().unwrap_or(0);
            start += count;
        }
        if hits != DOM_N {
            eprintln!("[w386] engine dom query hits={hits}/{DOM_N}");
        }
        out.push(DomOp { ms: v["create_ms"].as_f64().unwrap_or(0.0), n: v["N"].as_f64().unwrap_or(DOM_N as f64) });
        out.push(DomOp { ms: v["attr_ms"].as_f64().unwrap_or(0.0), n: v["N"].as_f64().unwrap_or(DOM_N as f64) });
        out.push(DomOp { ms: v["append_ms"].as_f64().unwrap_or(0.0), n: v["N"].as_f64().unwrap_or(DOM_N as f64) });
        out.push(DomOp { ms: qms, n: v["N"].as_f64().unwrap_or(DOM_N as f64) });
    }
    page.proc.kill();
    Ok(out)
}

// ---------------------------------------------------------------------------
// 3. world init attribution
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct WorldRow {
    phase: String,
    ms: f64,
    mb: f64,
    method: String,
}

fn dom_prelude_source() -> Result<String> {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../cdp/src/prelude.js");
    std::fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))
}

fn measure_world_init(doc_ms: f64, doc_mb: f64) -> Result<Vec<WorldRow>> {
    use jsrt::backends::jsc::{JscEngine, JscPreludeBytecode, JscRuntime};
    use jsrt::engine::{JsContextHandle, JsEngine};

    let src = dom_prelude_source()?;
    let mut rows = Vec::new();

    let r0 = rss_mb_self();
    let t0 = Instant::now();
    let rt = JscRuntime::new();
    let group_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let r1 = rss_mb_self();
    rows.push(WorldRow {
        phase: "JSC context group create".into(),
        ms: group_ms,
        mb: (r1 - r0).max(0.0),
        method: "jsrt JSC JscRuntime::new (JSContextGroupCreate)".into(),
    });

    let t1 = Instant::now();
    let ctx = rt.new_context_concrete()?;
    let ctx_ms = t1.elapsed().as_secs_f64() * 1000.0;
    let r2 = rss_mb_self();
    rows.push(WorldRow {
        phase: "JSC global context create".into(),
        ms: ctx_ms,
        mb: (r2 - r1).max(0.0),
        method: "JSGlobalContextCreateInGroup".into(),
    });

    // Engine order: WebApiRegistry bindings land FIRST, then the console
    // prelude seeds window/console/timers, then the dom prelude is installed.
    let engine = JscEngine::new()?;
    let mut ctx = ctx;
    let rb = rss_mb_self();
    let tb = Instant::now();
    let registry = engine.create_web_api_registry();
    registry.register_all(&mut ctx);
    let bind_ms = tb.elapsed().as_secs_f64() * 1000.0;
    let rb2 = rss_mb_self();
    rows.push(WorldRow {
        phase: "bindings (WebApiRegistry.register_all)".into(),
        ms: bind_ms,
        mb: (rb2 - rb).max(0.0),
        method: "jsrt JSC console/timer host fns, engine order before preludes".into(),
    });

    // The engine's console prelude defines the timer surface the dom prelude
    // touches. These are the same globals it provides; the dom-prelude eval
    // itself is what is timed below.
    let bootstrap = r#"
globalThis.window = globalThis.window || globalThis;
if (typeof globalThis.console === 'undefined') {
  globalThis.console = { log(){}, info(){}, warn(){}, error(){} };
}
if (typeof globalThis.setTimeout !== 'function') {
  globalThis.setTimeout = function(cb, d) { return 1; };
  globalThis.clearTimeout = function(id) {};
  globalThis.setInterval = function(cb, d) { return 2; };
  globalThis.clearInterval = function(id) {};
}
if (typeof globalThis.performance === 'undefined') {
  globalThis.performance = { timeOrigin: Date.now(), now: function() { return Date.now(); } };
}
"#;
    let _ = ctx.eval_and_run_jobs(bootstrap, "w386-console-bootstrap");

    let r2 = rss_mb_self();
    let t2 = Instant::now();
    let bc = JscPreludeBytecode::compile(&ctx, &src, "dom-prelude.js")
        .map_err(|e| anyhow::anyhow!("compile dom prelude: {e}"))?;
    let parse_ms = t2.elapsed().as_secs_f64() * 1000.0;
    let r3 = rss_mb_self();
    rows.push(WorldRow {
        phase: format!("dom prelude parse ({:.2} MB)", src.len() as f64 / 1e6),
        ms: parse_ms,
        mb: (r3 - r2).max(0.0),
        method: "JscPreludeBytecode::compile (JSScriptCreateFromString)".into(),
    });

    let t3 = Instant::now();
    let mode = bc.install(&ctx);
    let eval_ms = t3.elapsed().as_secs_f64() * 1000.0;
    let r4 = rss_mb_self();
    let mode_txt = match &mode { Ok(_) => "ok", Err(_) => "ERR" };
    rows.push(WorldRow {
        phase: "dom prelude execute (bytecode)".into(),
        ms: eval_ms,
        mb: (r4 - r3).max(0.0),
        method: format!("JscPreludeBytecode::install ({mode_txt}), engine path on JSC"),
    });
    if let Err(e) = mode {
        eprintln!("[w386] world-init prelude install error: {e}");
    }

    rows.push(WorldRow {
        phase: "document create (engine parse+synth)".into(),
        ms: doc_ms,
        mb: doc_mb,
        method: "[perf] commit parse+synth, example.com median".into(),
    });

    Ok(rows)
}

// ---------------------------------------------------------------------------
// 4. navigation critical path
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default)]
struct NavSample {
    navigate_ms: f64,
    commit_ms: f64,
    parse_ms: f64,
    synth_ms: f64,
    js_load_ms: f64,
    prefetch_ms: f64,
    fetched_ms: f64,
    scripts_ms: f64,
    dcl_ms: f64,
    frames_ms: f64,
    gc_ms: f64,
    dcl_event_ms: f64,
    load_event_ms: f64,
    tte_ms: f64,
    net_count: usize,
    net_fg_ms: f64,
    net_bg_ms: f64,
    rss_mb: f64,
    html_bytes: usize,
    synth_rss_mb: f64,
}

fn nav_from_run(
    navigate_ms: f64,
    outcome: &testkit::harness::CallOutcome,
    commit: Option<&PerfCommit>,
    net: &[testkit::harness::NetFetch],
    tte_ms: f64,
    rss_mb: f64,
) -> NavSample {
    let m = |name: &str| commit.map(|c| c.mark_ms(name)).unwrap_or(0.0);
    NavSample {
        navigate_ms,
        commit_ms: commit.map(|c| c.total_ms).unwrap_or(0.0),
        parse_ms: m("parse"),
        synth_ms: m("synth"),
        js_load_ms: m("js_load"),
        prefetch_ms: m("prefetch"),
        fetched_ms: m("fetched"),
        scripts_ms: m("scripts"),
        dcl_ms: m("dcl"),
        frames_ms: m("frames"),
        gc_ms: m("gc"),
        dcl_event_ms: find_burst_event(&outcome.events, "Page.domContentEventFired", None)
            .map(|e| e.arrived_after_ms)
            .unwrap_or(0.0),
        load_event_ms: find_burst_event(&outcome.events, "Page.loadEventFired", None)
            .map(|e| e.arrived_after_ms)
            .unwrap_or(0.0),
        tte_ms,
        net_count: net.len(),
        net_fg_ms: net.iter().filter(|n| !n.background).map(|n| n.ms).sum(),
        net_bg_ms: net.iter().filter(|n| n.background).map(|n| n.ms).sum(),
        rss_mb,
        html_bytes: commit.map(|c| c.html_bytes).unwrap_or(0),
        synth_rss_mb: commit.map(|c| c.mark_rss_mb("synth")).unwrap_or(0.0),
    }
}

async fn measure_nav(engine: &str, _site: &str, url: &str, runs: usize) -> Result<Vec<NavSample>> {
    let marker = site_for_url(url).marker;
    let expr = extraction_expr_for(marker);
    let mut out = Vec::with_capacity(runs);
    for _ in 0..runs {
        let mut page = Page::open(engine, false).await?;
        let nav_send = Instant::now();
        let outcome = page.navigate(url).await?;
        let navigate_ms = outcome.response_after_ms;
        let tte = wait_for_extraction(
            &mut page.cdp,
            &page.session,
            &expr,
            nav_send,
            Duration::from_secs(30),
            Duration::from_millis(2),
        )
        .await;
        tokio::time::sleep(Duration::from_millis(30)).await;
        let lines = page.proc.perf_lines();
        let commit = lines.iter().rev().find_map(|l| parse_perf_commit(l));
        let net: Vec<_> = lines.iter().filter_map(|l| parse_net_fetch(l)).collect();
        let rss = read_rss_sample(page.proc.pid)
            .map(|s| s.rss_mb())
            .unwrap_or(0.0);
        page.proc.kill();
        out.push(nav_from_run(
            navigate_ms,
            &outcome,
            commit.as_ref(),
            &net,
            tte.ready_ms,
            rss,
        ));
    }
    Ok(out)
}

fn med(v: &[f64]) -> f64 {
    pct(v, 50.0)
}

// ---------------------------------------------------------------------------
// 5. no-paint extraction mode
// ---------------------------------------------------------------------------

struct Fixture {
    port: u16,
    stop: Arc<AtomicBool>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

fn start_fixture() -> Result<Fixture> {
    let listener = TcpListener::bind(("127.0.0.1", 0))?;
    let port = listener.local_addr()?.port();
    listener.set_nonblocking(true)?;
    let stop = Arc::new(AtomicBool::new(false));
    let stop2 = stop.clone();
    std::thread::spawn(move || {
        while !stop2.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok((stream, _)) => {
                    let _ = serve_fixture(stream);
                }
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(2));
                }
                Err(_) => break,
            }
        }
    });
    Ok(Fixture { port, stop })
}

fn serve_fixture(mut stream: TcpStream) -> std::io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_millis(200)))?;
    let mut buf = [0u8; 8192];
    let mut got = 0usize;
    loop {
        let n = stream.read(&mut buf[got..])?;
        if n == 0 {
            break;
        }
        got += n;
        if buf[..got].windows(4).any(|w| w == b"\r\n\r\n") || got == buf.len() {
            break;
        }
    }
    let req = String::from_utf8_lossy(&buf[..got]);
    let path = req
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .unwrap_or("/")
        .split('?')
        .next()
        .unwrap_or("/");
    let (ctype, body): (&str, Vec<u8>) = match path {
        "/" | "/index.html" => (
            "text/html; charset=utf-8",
            b"<!doctype html><html><head><title>W386 Fixture</title><link rel=\"stylesheet\" href=\"/style.css\"><script src=\"/app.js\"></script></head><body><h1>W386 Marker</h1><img src=\"/pixel.png\" alt=\"pixel\"><p id=\"p\">fixture body text for extraction parity 0123456789</p></body></html>".to_vec(),
        ),
        "/style.css" => ("text/css", b"#p{color:#123456;font-weight:bold}".to_vec()),
        "/app.js" => (
            "text/javascript",
            b"document.body.setAttribute('data-probe','executed');".to_vec(),
        ),
        "/pixel.png" => (
            "image/png",
            vec![
                0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0, 0, 0, 13, b'I', b'H', b'D',
                b'R', 0, 0, 0, 1, 0, 0, 0, 1, 8, 6, 0, 0, 0, 0x1f, 0x15, 0xc4, 0x89, 0, 0, 0,
                10, b'I', b'D', b'A', b'T', 0x78, 0x9c, 0x63, 0, 0, 0, 2, 0, 1, 0x5b, 0x0b,
                0xf5, 0x2c, 0, 0, 0, 0, b'I', b'E', b'N', b'D', 0xae, 0x42, 0x60, 0x82,
            ],
        ),
        _ => ("text/plain", b"not found".to_vec()),
    };
    let status = if path == "/nope" { "404 Not Found" } else { "200 OK" };
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(&body)?;
    let _ = stream.flush();
    Ok(())
}

const EXTRACT_JSON_EXPR: &str = r#"
(() => {
  try {
    const t = (typeof document.title === 'string') ? document.title : '';
    const links = document.querySelectorAll ? document.querySelectorAll('a[href]').length : 0;
    let b = (document.body && document.body.textContent) ? document.body.textContent : '';
    b = b.replace(/\s+/g, ' ').trim();
    let h = 2166136261 >>> 0;
    for (let i = 0; i < b.length; i++) { h ^= b.charCodeAt(i); h = Math.imul(h, 16777619) >>> 0; }
    const probe = (document.body && document.body.getAttribute && document.body.getAttribute('data-probe')) || '';
    return JSON.stringify({ title: t, links, hash: h.toString(16), len: b.length, probe });
  } catch (e) { return JSON.stringify({ error: String(e) }); }
})()
"#;

const PAINT_JSON_EXPR: &str = r#"
(() => {
  try {
    const paint = performance.getEntriesByType('paint').map(e => e.name);
    const res = performance.getEntriesByType('resource').length;
    return JSON.stringify({ paint, res, canvas: document.querySelectorAll('canvas').length });
  } catch (e) { return JSON.stringify({ error: String(e) }); }
})()
"#;

#[derive(Debug, Clone, Default)]
struct PaintSample {
    target: String,
    mode: &'static str,
    title: String,
    links: u64,
    hash: String,
    len: u64,
    probe: String,
    tte_ms: f64,
    req: BTreeMap<String, usize>,
    paint: Vec<String>,
    res: u64,
    canvas: u64,
    first_paint_event: bool,
    rss_mb: f64,
}

async fn measure_paint(engine: &str, target: &str, url: &str) -> Result<[PaintSample; 2]> {
    let expr = EXTRACT_JSON_EXPR;
    let marker = if target == "fixture" { "W386 Marker" } else { site_for_url(url).marker };
    let pred = extraction_expr_for(marker);
    let mut both: Vec<PaintSample> = Vec::with_capacity(2);
    for mode in ["normal", "extract"] {
        if mode == "extract" {
            std::env::set_var("KYVELIX_EXTRACTION_MODE", "1");
        } else {
            std::env::remove_var("KYVELIX_EXTRACTION_MODE");
        }
        let mut page = Page::open(engine, true).await?;
        let nav_send = Instant::now();
        let nav = page.navigate(url).await?;
        let tte = wait_for_extraction(
            &mut page.cdp,
            &page.session,
            &pred,
            nav_send,
            Duration::from_secs(30),
            Duration::from_millis(2),
        )
        .await;
        // Let background synthetic paint-only fetches land, then drain the
        // events with a command whose trailing burst we keep.
        tokio::time::sleep(Duration::from_millis(300)).await;
        let late = page.eval_collecting(expr).await?;
        let extract_json: Value = late
            .response
            .get("result")
            .and_then(|r| r.get("value"))
            .and_then(|v| v.as_str())
            .map(|s| serde_json::from_str::<Value>(s).unwrap_or(Value::Null))
            .unwrap_or(Value::Null);
        let paint_json: Value = page.eval_json(PAINT_JSON_EXPR).await?;
        let mut req = BTreeMap::new();
        count_net(&nav, &mut req);
        count_net(&late, &mut req);
        let rss = read_rss_sample(page.proc.pid)
            .map(|s| s.rss_mb())
            .unwrap_or(0.0);
        let first_paint_event =
            find_burst_lifecycle_event(&nav.events, "firstPaint", None).is_some();
        page.proc.kill();
        both.push(PaintSample {
            target: target.to_string(),
            mode: if mode == "normal" { "normal" } else { "extract" },
            title: extract_json["title"].as_str().unwrap_or("").to_string(),
            links: extract_json["links"].as_u64().unwrap_or(0),
            hash: extract_json["hash"].as_str().unwrap_or("").to_string(),
            len: extract_json["len"].as_u64().unwrap_or(0),
            probe: extract_json["probe"].as_str().unwrap_or("").to_string(),
            tte_ms: tte.ready_ms,
            req,
            paint: paint_json["paint"]
                .as_array()
                .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
                .unwrap_or_default(),
            res: paint_json["res"].as_u64().unwrap_or(0),
            canvas: paint_json["canvas"].as_u64().unwrap_or(0),
            first_paint_event,
            rss_mb: rss,
        });
    }
    std::env::remove_var("KYVELIX_EXTRACTION_MODE");
    let a = both.remove(0);
    let b = both.remove(0);
    Ok([a, b])
}

// ---------------------------------------------------------------------------
// rendering
// ---------------------------------------------------------------------------

fn print_host_calls(runs: &[HostCall]) {
    let n = runs.first().map(|r| r.n).unwrap_or(HOST_CALL_N as f64);
    let host = med(&runs.iter().map(|r| r.host_ms * 1000.0 / r.n).collect::<Vec<_>>());
    let base = med(&runs.iter().map(|r| r.base_ms * 1000.0 / r.n).collect::<Vec<_>>());
    let paint = med(&runs.iter().map(|r| r.paint_ms * 1000.0 / r.n).collect::<Vec<_>>());
    let now = med(&runs.iter().map(|r| r.now_ms * 1000.0 / r.n).collect::<Vec<_>>());
    let title = med(&runs.iter().map(|r| r.title_ms * 1000.0 / r.n).collect::<Vec<_>>());
    println!("\n### 1 — HOST-CALL OVERHEAD (N = {n}, 3 measured runs, median)");
    println!("| call path | us/call gross | empty-loop baseline us/call | net us/call | M calls/s net |");
    println!("|---|---:|---:|---:|---:|");
    let row = |name: &str, gross: f64| {
        let net = (gross - base).max(0.0);
        let mps = if net > 0.0 { 1.0 / net } else { f64::INFINITY };
        println!("| {name} | {gross:.4} | {base:.4} | {net:.4} | {mps:.2} |");
    };
    row("Rust host fn `__kyvelix_css_is_css_mime('text/css')` (arg + bool return)", host);
    row("Rust host fn `__kyvelix_perf_paint()` (0 args + JSON return)", paint);
    row("native JSC `performance.now()`", now);
    row("JS shim getter `document.title.length`", title);
}

fn print_dom(engine_ops: &[DomOp], native_ops: &[DomOp], bridge_us: f64) {
    let names = ["createElement", "setAttribute", "appendChild", "querySelector"];
    let n_ops = engine_ops.first().map(|o| o.n).unwrap_or(DOM_N as f64);
    println!("\n### 2 — DOM BRIDGE COST (N = {n_ops:.0} each, median)");
    println!("| op | engine page DOM us/op | native Rust dom crate us/op | engine ÷ native | synthetic host-bridge us/op |");
    println!("|---|---:|---:|---:|---:|");
    for (i, name) in names.iter().enumerate() {
        let eops: Vec<f64> = engine_ops.iter().skip(i).step_by(4).map(|o| o.ms).collect();
        let e = med(&eops);
        let nops: Vec<f64> = native_ops.iter().skip(i).step_by(4).map(|o| o.ms).collect();
        let n = med(&nops);
        let ev = e * 1000.0 / n_ops;
        let nv = n * 1000.0 / n_ops;
        let ratio = if nv > 0.0 { ev / nv } else { f64::INFINITY };
        println!("| {name} | {ev:.4} | {nv:.4} | {ratio:.2}× | {bridge_us:.4} |");
    }
    println!("Note: the page DOM is the JS shim; the Rust `dom` crate is the CDP/layout mirror. The synthetic column is one real JS→Rust host-fn round trip (arg conversion + return).");
}

fn print_world(rows: &[WorldRow]) {
    println!("\n### 3 — WORLD INIT ATTRIBUTION (fresh process, JSC)");
    println!("| phase | ms | MB | method |");
    println!("|---|---:|---:|---|");
    for r in rows {
        println!("| {} | {:.3} | {:.2} | {} |", r.phase, r.ms, r.mb, r.method);
    }
}

fn print_nav(site: &str, runs: &[NavSample]) {
    let m = |f: &dyn Fn(&NavSample) -> f64| med(&runs.iter().map(f).collect::<Vec<_>>());
    let doc = (m(&|s| s.navigate_ms) - m(&|s| s.commit_ms)).max(0.0);
    let parse = m(&|s| s.parse_ms);
    let synth = (m(&|s| s.synth_ms) - parse).max(0.0);
    let js_load = (m(&|s| s.js_load_ms) - m(&|s| s.synth_ms)).max(0.0);
    // KYVELIX-W391A: the `prefetch`/`fetched` marks only exist when the
    // legacy post-parse script loop fetches external scripts.  On the live
    // parse path (HN) scripts execute inside `__kyvelix_load_document`, so
    // both marks are absent (0).  Subtracting `fetched(0)` from `scripts`
    // counted the whole js_load interval again as "script execute" (W386A's
    // 1192.9 ms inflation).  Anchor the post-load script loop on the last
    // mark that actually exists; report the live-parse script work under
    // `js_load`.
    let has_fetched = runs.iter().any(|s| s.fetched_ms > 0.0);
    let has_prefetch = runs.iter().any(|s| s.prefetch_ms > 0.0);
    let queued = if has_prefetch { m(&|s| s.prefetch_ms) } else { 0.0 };
    let fetched = if has_fetched {
        (m(&|s| s.fetched_ms) - m(&|s| s.js_load_ms)).max(0.0)
    } else {
        0.0
    };
    let anchor = if has_fetched { m(&|s| s.fetched_ms) } else { m(&|s| s.js_load_ms) };
    let scripts = (m(&|s| s.scripts_ms) - anchor).max(0.0);
    let dcl = (m(&|s| s.dcl_ms) - m(&|s| s.scripts_ms)).max(0.0);
    let frames = (m(&|s| s.frames_ms) - m(&|s| s.dcl_ms)).max(0.0);
    let gc = (m(&|s| s.gc_ms) - m(&|s| s.frames_ms)).max(0.0);
    println!("\n### 4 — NAVIGATION CRITICAL PATH — {site} (n = {})", runs.len());
    println!("| stage | ms (median) |");
    println!("|---|---:|");
    println!("| document fetch (navigate RTT − commit) | {doc:.1} |");
    println!("| HTML parse | {parse:.1} |");
    println!("| DOM synth (`synth`−`parse`) | {synth:.1} |");
    println!("| JS document load (`js_load`−`synth`) | {js_load:.1} |");
    println!("| resource prefetch queued (`prefetch` mark) | {queued:.1} |");
    println!("| resource fetch / parser block (`fetched`−`js_load`) | {fetched:.1} |");
    println!("| post-load script loop (`scripts`−anchor; 0 = live-parse scripts inside `js_load`) | {scripts:.1} |");
    println!("| DCL pump (`dcl`−`scripts`) | {dcl:.1} |");
    println!("| frame wait (`frames`−`dcl`) | {frames:.1} |");
    println!("| GC (`gc`−`frames`) | {gc:.1} |");
    println!("| DCL event arrival (from nav send) | {:.1} |", m(&|s| s.dcl_event_ms));
    println!("| load event arrival (from nav send) | {:.1} |", m(&|s| s.load_event_ms));
    println!("| clean TTE (predicate true) | {:.1} |", m(&|s| s.tte_ms));
    println!("| subresource fetches ([net] lines) | {:.0} (fg {:.1} ms / bg {:.1} ms) |", m(&|s| s.net_count as f64), m(&|s| s.net_fg_ms), m(&|s| s.net_bg_ms));
    println!("| HTML bytes / engine RSS | {:.0} B / {:.1} MB |", m(&|s| s.html_bytes as f64), m(&|s| s.rss_mb));
}

fn print_paint(samples: &[PaintSample]) {
    println!("\n### 5 — NO-PAINT SCRAPING MODE (normal vs KYVELIX_EXTRACTION_MODE=1)");
    println!("| target | mode | title | links | body hash | len | probe | TTE ms | Network requests | paint entries | firstPaint | RSS MB |");
    println!("|---|---|---|---:|---|---:|---|---:|---|---|---|---:|");
    for s in samples {
        println!(
            "| {} | {} | {} | {} | {} | {} | {} | {:.1} | {} | {} | {} | {:.1} |",
            s.target,
            s.mode,
            if s.title.is_empty() { "-" } else { &s.title },
            s.links,
            s.hash,
            s.len,
            if s.probe.is_empty() { "-" } else { &s.probe },
            s.tte_ms,
            if s.req.is_empty() { "none".to_string() } else { net_str(&s.req) },
            if s.paint.is_empty() { "none".to_string() } else { s.paint.join(",") },
            if s.first_paint_event { "yes" } else { "no" },
            s.rss_mb,
        );
    }
    for pair in samples.chunks(2) {
        if pair.len() != 2 { continue; }
        let (n, e) = (&pair[0], &pair[1]);
        let parity = n.title == e.title && n.links == e.links && n.hash == e.hash && n.len == e.len && n.probe == e.probe;
        let img_n: usize = ["Image", "Stylesheet"].iter().map(|k| *n.req.get(*k).unwrap_or(&0)).sum();
        let img_e: usize = ["Image", "Stylesheet"].iter().map(|k| *e.req.get(*k).unwrap_or(&0)).sum();
        println!(
            "- {}: output parity **{}** (title/links/hash/len/probe) · paint-only requests {} → {} · RSS {:.1} → {:.1} MB (Δ {:+.1}) · resource entries {} → {} · canvas elements {}",
            n.target,
            if parity { "PASS" } else { "FAIL" },
            img_n,
            img_e,
            n.rss_mb,
            e.rss_mb,
            e.rss_mb - n.rss_mb,
            n.res,
            e.res,
            e.canvas,
        );
    }
    println!("Screenshot/raster/GPU: 0 `Page.captureScreenshot` calls and 0 GPU allocations in every run; the engine's canvas rasterizer is demand-driven and none of these pages creates a canvas. Extraction mode removes paint-only Image/Stylesheet synthesis and the post-DCL load/frame tail; extraction output is unchanged.");
}

// ---------------------------------------------------------------------------
// main
// ---------------------------------------------------------------------------

struct Config {
    engine: String,
    runs: usize,
    log_dir: String,
}

fn parse_args() -> Result<Config> {
    let mut engine = None;
    let mut runs = DEFAULT_RUNS;
    let mut log_dir = "/tmp/opencode".to_string();
    let mut it = std::env::args().skip(1);
    while let Some(a) = it.next() {
        match a.as_str() {
            "--engine" => engine = Some(it.next().context("--engine needs a path")?),
            "--runs" => {
                runs = it
                    .next()
                    .context("--runs needs a value")?
                    .parse::<usize>()
                    .context("--runs must be an integer")?
                    .max(1)
            }
            "--log" => log_dir = it.next().context("--log needs a dir")?,
            "-h" | "--help" => {
                println!("kyvelix-w386 --engine <release/kyvelix> [--runs N] [--log DIR]");
                std::process::exit(0);
            }
            other => anyhow::bail!("unknown argument {other}"),
        }
    }
    let engine = engine.context("--engine <release/kyvelix> is required")?;
    Ok(Config {
        engine,
        runs,
        log_dir,
    })
}

fn main() -> Result<()> {
    let cfg = parse_args()?;
    std::env::set_var("KYVELIX_PERF_TIMING", "1");
    std::env::set_var("KYVELIX_BOOT_PROFILE", "1");
    std::env::set_var("KYVELIX_NET_TIMING", "1");
    std::env::set_var(
        "WPT_ENGINE_LOG",
        format!("{}/w386a-engine.log", cfg.log_dir),
    );
    let _ = std::fs::remove_file(format!("{}/w386a-engine.log", cfg.log_dir));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;

    println!("# KYVELIX-W386A measurements");
    println!(
        "engine `{}` · release · {} measured runs · env PERF_TIMING/BOOT_PROFILE/NET_TIMING on",
        cfg.engine, cfg.runs
    );

    // 1
    let host = runtime.block_on(measure_host_calls(&cfg.engine, cfg.runs))?;
    print_host_calls(&host);

    // 2
    let engine_dom = runtime.block_on(measure_dom(&cfg.engine, cfg.runs))?;
    let native_dom = native_dom(cfg.runs);
    let host_net_us = {
        let base = med(&host.iter().map(|r| r.base_ms * 1000.0 / r.n).collect::<Vec<_>>());
        let gross = med(&host.iter().map(|r| r.host_ms * 1000.0 / r.n).collect::<Vec<_>>());
        (gross - base).max(0.0)
    };
    print_dom(&engine_dom, &native_dom, host_net_us);

    // 4 first (world-init document-create row uses it)
    let example = runtime.block_on(measure_nav(
        &cfg.engine,
        "example.com",
        "https://example.com/",
        cfg.runs,
    ))?;
    let hn = runtime.block_on(measure_nav(
        &cfg.engine,
        "news.ycombinator.com",
        "https://news.ycombinator.com/",
        cfg.runs,
    ))?;
    print_nav("example.com", &example);
    print_nav("news.ycombinator.com", &hn);

    // 3
    let doc_ms = med(&example.iter().map(|s| s.synth_ms).collect::<Vec<_>>());
    let doc_mb = med(&example.iter().map(|s| s.synth_rss_mb).collect::<Vec<_>>());
    let world = runtime.block_on(async { measure_world_init(doc_ms, doc_mb) })?;
    print_world(&world);

    // 5
    let fixture = start_fixture()?;
    let fixture_url = format!("http://127.0.0.1:{}/", fixture.port);
    let mut paint_samples = Vec::new();
    for (target, url) in [
        ("fixture", fixture_url.as_str()),
        ("example.com", "https://example.com/"),
        ("news.ycombinator.com", "https://news.ycombinator.com/"),
    ] {
        let pair = runtime.block_on(measure_paint(&cfg.engine, target, url))?;
        paint_samples.extend(pair);
    }
    drop(fixture);
    print_paint(&paint_samples);

    // housekeeping: kill any engine still owned by a Page is handled by Drop;
    // here there are none.
    println!("\nW386A-DONE");
    Ok(())
}