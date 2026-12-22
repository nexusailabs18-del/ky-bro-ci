//! kyvelix-w391 — HN DCL pump + script-execute attribution (KYVELIX-W391A).
//!
//! Baseline: fresh-engine HN/example TTE + the engine's `[perf] commit` /
//! `[perf] dcl` / `[perf] js parse/assemble` phase marks, 5 runs, med/p95.
//!
//! Attribution: before `Page.navigate`, a CDP Runtime.evaluate installs
//! counters into the engine's existing `[Symbol.for('kyvelix.internal')]`
//! registry (no engine/prelude edits): wrappers around
//! `__kyvelix_queue_task`, `__kyvelix_pump_timers`, `__kyvelix_dcl`,
//! `__kyvelix_load_document`, every `__kyvelix_*` host fn visible in the
//! registry, custom timers, `EventTarget.prototype.addEventListener`, the
//! DOM methods the page script touches, `Promise.prototype.then` and
//! `queueMicrotask`.  The same global object survives the engine's
//! fresh-window reset (registry is symbol-keyed; `__ky*` kept), so the page
//! navigation runs with the instrumentation in place.
//!
//! This binary is testkit-only; it does not modify the engine or prelude.
//!
//! Usage:
//!   kyvelix-w391 --engine <release/kyvelix> [--runs 5] [--attr-runs 3]
//!                [--log DIR] [--mode baseline|attrib|all]
//!                [--site hn|example|both]

use std::collections::BTreeMap;
use std::net::TcpListener;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde_json::{json, Value};

use testkit::harness::{
    median_f64, parse_perf_commit, percentile_f64, read_rss_sample, spawn_engine, CdpClient,
    EngineProcess, PerfCommit,
};
use testkit::scrape::{extraction_expr_for, site_for_url, wait_for_extraction};

const DEFAULT_RUNS: usize = 5;
const DEFAULT_ATTR_RUNS: usize = 3;

const EXAMPLE_URL: &str = "https://example.com/";
const HN_URL: &str = "https://news.ycombinator.com/";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Site {
    Example,
    Hn,
}

impl Site {
    fn url(self) -> &'static str {
        match self {
            Site::Example => EXAMPLE_URL,
            Site::Hn => HN_URL,
        }
    }
    fn name(self) -> &'static str {
        match self {
            Site::Example => "example.com",
            Site::Hn => "news.ycombinator.com",
        }
    }
}

fn free_port() -> Result<u16> {
    let l = TcpListener::bind(("127.0.0.1", 0))?;
    let port = l.local_addr()?.port();
    drop(l);
    Ok(port)
}

// ---------------------------------------------------------------------------
// page
// ---------------------------------------------------------------------------

struct Page {
    proc: EngineProcess,
    cdp: CdpClient,
    session: String,
}

impl Page {
    async fn open(engine: &str) -> Result<Self> {
        let port = free_port()?;
        let proc = spawn_engine(engine, port, &["--js-backend", "jsc"])?;
        let mut cdp = CdpClient::connect(&proc.ws_url).await?;
        for method in ["Runtime.enable", "Page.enable"] {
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
        for method in ["Runtime.enable", "Page.enable"] {
            cdp.call(method, json!({}), Some(&session)).await?;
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

    /// `Page.navigate` response only (no trailing-event quiet window): the
    /// response is held by the engine until the commit path finishes, so its
    /// offset is the honest nav critical-path prefix.  A trailing event is
    /// simply discarded by `CdpClient::call` while it waits for the id.
    async fn navigate(&mut self, url: &str) -> Result<f64> {
        let t0 = Instant::now();
        let resp = self
            .cdp
            .call(
                "Page.navigate",
                json!({ "url": url }),
                Some(&self.session),
            )
            .await?;
        if let Some(err) = resp.get("errorText").and_then(|v| v.as_str()) {
            anyhow::bail!("Page.navigate {url}: {err}");
        }
        Ok(t0.elapsed().as_secs_f64() * 1000.0)
    }
}

// ---------------------------------------------------------------------------
// [perf] parsing
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default)]
struct PerfDcl {
    dcl_start: f64,
    timer_setup: f64,
    callback_exec: f64,
    sync_script_cb: f64,
    layout_flush: f64,
    microtask_checkpoint: f64,
    dom_content_loaded: f64,
    dcl_end: f64,
    dcl_total: f64,
}

fn parse_num(v: &str, suffix: &str) -> Option<f64> {
    v.strip_suffix(suffix).unwrap_or(v).parse::<f64>().ok()
}

fn parse_perf_dcl(line: &str) -> Option<PerfDcl> {
    let rest = line.strip_prefix("[perf] dcl ")?;
    let mut d = PerfDcl::default();
    for tok in rest.split_whitespace() {
        let Some((k, v)) = tok.split_once('=') else { continue };
        match k {
            "dclStart" => d.dcl_start = v.parse().unwrap_or(0.0),
            "timerSetup" => d.timer_setup = parse_num(v, "ms").unwrap_or(0.0),
            "callbackExec" => d.callback_exec = parse_num(v, "ms").unwrap_or(0.0),
            "syncScriptCb" => d.sync_script_cb = parse_num(v, "ms").unwrap_or(0.0),
            "layoutFlush" => d.layout_flush = parse_num(v, "ms").unwrap_or(0.0),
            "microtaskCheckpoint" => d.microtask_checkpoint = parse_num(v, "ms").unwrap_or(0.0),
            "domContentLoaded" => d.dom_content_loaded = v.parse().unwrap_or(0.0),
            "dclEnd" => d.dcl_end = v.parse().unwrap_or(0.0),
            "dclTotal" => d.dcl_total = parse_num(v, "ms").unwrap_or(0.0),
            _ => {}
        }
    }
    Some(d)
}

fn parse_load_times(line: &str) -> Option<Vec<f64>> {
    let rest = line.strip_prefix("[perf] js parse/assemble ms = ")?;
    let arr: Vec<f64> = serde_json::from_str(rest.trim()).ok()?;
    Some(arr)
}

#[derive(Debug, Clone, Default)]
struct PerfEvalLine {
    scripts: usize,
    total_ms: f64,
    bytes_kb: u64,
}

fn parse_perf_eval_line(line: &str) -> Option<PerfEvalLine> {
    let rest = line.strip_prefix("[perf] eval ")?;
    let mut e = PerfEvalLine::default();
    for tok in rest.split_whitespace() {
        let Some((k, v)) = tok.split_once('=') else { continue };
        match k {
            "scripts" => e.scripts = v.parse().unwrap_or(0),
            "total" => e.total_ms = parse_num(v, "ms").unwrap_or(0.0),
            "bytes" => e.bytes_kb = parse_num(v, "KB").unwrap_or(0.0) as u64,
            _ => {}
        }
    }
    Some(e)
}

#[derive(Debug, Clone, Default)]
struct EvalTop {
    ms: f64,
    bytes: u64,
    label: String,
}

fn parse_eval_top(line: &str) -> Option<EvalTop> {
    let rest = line.strip_prefix("[perf] eval top ")?;
    let (ms_s, rest) = rest.split_once("ms ")?;
    let (bytes_s, label) = rest.split_once('B')?;
    Some(EvalTop {
        ms: ms_s.parse().ok()?,
        bytes: bytes_s.trim().parse().ok()?,
        label: label.trim().to_string(),
    })
}

fn mark(commit: Option<&PerfCommit>, name: &str) -> Option<f64> {
    commit.and_then(|c| c.marks.iter().find(|(n, _, _)| n == name).map(|(_, ms, _)| *ms))
}

// ---------------------------------------------------------------------------
// baseline
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default)]
struct NavSample {
    nav_ms: f64,
    tte_ms: f64,
    commit_total: f64,
    doc_fetch: f64,
    parse: f64,
    synth: f64,
    prejs: f64,
    js_load: f64,
    prefetch_present: bool,
    fetched_present: bool,
    resource_fetch: f64,
    post_load_script_loop: f64,
    dcl_pump: f64,
    frames: f64,
    gc: f64,
    dcl: PerfDcl,
    lt: Vec<f64>,
    eval: PerfEvalLine,
    eval_top: Vec<EvalTop>,
    html_bytes: usize,
    net_fg_ms: f64,
    net_n: usize,
    rss_mb: f64,
}

fn sample_from_run(
    nav_ms: f64,
    tte_ms: f64,
    commit: Option<&PerfCommit>,
    dcl: Option<&PerfDcl>,
    lt: Vec<f64>,
    eval: PerfEvalLine,
    eval_top: Vec<EvalTop>,
    net: &[testkit::harness::NetFetch],
    rss_mb: f64,
) -> NavSample {
    let m = |n: &str| mark(commit, n).unwrap_or(0.0);
    let has = |n: &str| mark(commit, n).is_some();
    let commit_total = commit.map(|c| c.total_ms).unwrap_or(0.0);
    let js_load = m("js_load");
    let scripts = m("scripts");
    let fetched = m("fetched");
    let prefetch_present = has("prefetch");
    let fetched_present = has("fetched");
    // The W386A bug: `scripts − fetched(0 when the mark is absent)` counted
    // the whole live-parse cost as "script execute".  Anchor the post-load
    // script loop on the last mark that actually exists.
    let anchor = if fetched_present { fetched } else { js_load };
    let resource_fetch = if fetched_present {
        (fetched - js_load).max(0.0)
    } else {
        0.0
    };
    let doc_fetch = (nav_ms - commit_total).max(0.0);
    NavSample {
        nav_ms,
        tte_ms,
        commit_total,
        doc_fetch,
        parse: m("parse"),
        synth: (m("synth") - m("parse")).max(0.0),
        prejs: (m("prejs") - m("synth")).max(0.0),
        js_load: (js_load - m("prejs")).max(0.0),
        prefetch_present,
        fetched_present,
        resource_fetch,
        post_load_script_loop: (scripts - anchor).max(0.0),
        dcl_pump: (m("dcl") - scripts).max(0.0),
        frames: (m("frames") - m("dcl")).max(0.0),
        gc: (m("gc") - m("frames")).max(0.0),
        dcl: dcl.cloned().unwrap_or_default(),
        lt,
        eval,
        eval_top,
        html_bytes: commit.map(|c| c.html_bytes).unwrap_or(0),
        net_fg_ms: net.iter().filter(|n| !n.background).map(|n| n.ms).sum(),
        net_n: net.len(),
        rss_mb,
    }
}

async fn run_baseline(engine: &str, site: Site, runs: usize) -> Result<Vec<NavSample>> {
    let marker = site_for_url(site.url()).marker;
    let expr = extraction_expr_for(marker);
    let mut out = Vec::with_capacity(runs);
    for _ in 0..runs {
        let mut page = Page::open(engine).await?;
        let t = Instant::now();
        let nav_ms = page.navigate(site.url()).await?;
        let tte = wait_for_extraction(
            &mut page.cdp,
            &page.session,
            &expr,
            t,
            Duration::from_secs(30),
            Duration::from_millis(2),
        )
        .await;
        tokio::time::sleep(Duration::from_millis(30)).await;
        let lt = page
            .eval_json(
                "JSON.stringify((globalThis[Symbol.for('kyvelix.internal')]||{}).__kyLoadTimes||null)",
            )
            .await
            .ok()
            .and_then(|v| v.as_array().cloned())
            .map(|a| a.iter().filter_map(|x| x.as_f64()).collect::<Vec<_>>())
            .unwrap_or_default();
        let lines = page.proc.perf_lines();
        let commit = lines.iter().rev().find_map(|l| parse_perf_commit(l));
        let dcl = lines.iter().rev().find_map(|l| parse_perf_dcl(l));
        let eval = lines
            .iter()
            .rev()
            .find_map(|l| parse_perf_eval_line(l))
            .unwrap_or_default();
        let eval_top: Vec<EvalTop> = lines.iter().filter_map(|l| parse_eval_top(l)).collect();
        let net: Vec<_> = lines
            .iter()
            .filter_map(|l| testkit::harness::parse_net_fetch(l))
            .collect();
        let _ = lines.iter().rev().find_map(|l| parse_load_times(l));
        let rss = read_rss_sample(page.proc.pid)
            .map(|s| s.rss_mb())
            .unwrap_or(0.0);
        page.proc.kill();
        out.push(sample_from_run(
            nav_ms,
            tte.ready_ms,
            commit.as_ref(),
            dcl.as_ref(),
            lt,
            eval,
            eval_top,
            &net,
            rss,
        ));
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// instrumentation (installed through CDP into the live registry)
// ---------------------------------------------------------------------------

const INSTALL_JS: &str = r#"
(() => {
  const I = globalThis[Symbol.for('kyvelix.internal')] || (globalThis[Symbol.for('kyvelix.internal')] = Object.create(null));
  if (I.__w391) return 'already';
  const now = performance.now.bind(performance);
  const S = I.__w391 = {
    t0: now(), tasks: [], timers: [], pumps: [], host: {}, listeners: [],
    dom: {}, micro: { then: 0, cbs: [], total: 0 }, dclEntry: null,
    dclRec: null, loadRec: [], meta: {}, gbcr: [], dclMarkCalls: []
  };
  function srcOf(fn) {
    try {
      const name = (fn && fn.name) ? fn.name + ' ' : '';
      return (name + String(fn)).replace(/\s+/g, ' ').slice(0, 220);
    } catch (_) { return '?'; }
  }
  function stackOf() {
    try { return String(new Error().stack).split('\n').slice(2, 5).join(' | ').slice(0, 300); }
    catch (_) { return ''; }
  }
  // ---- task queue / timers / pumps / DCL entry / load_document ----
  const origQT = I.__kyvelix_queue_task;
  if (typeof origQT === 'function') {
    I.__kyvelix_queue_task = function(fn) {
      const rec = { kind: 'task', name: (fn && fn.name) || '', src: srcOf(fn), stack: stackOf(), q: now(), start: 0, end: 0, ms: 0 };
      S.tasks.push(rec);
      let wrapped = fn;
      if (typeof fn === 'function') {
        wrapped = function() {
          rec.start = now();
          try { return fn.apply(this, arguments); }
          finally { rec.end = now(); rec.ms = +(rec.end - rec.start).toFixed(3); }
        };
        try { wrapped.__kyTaskId = fn.__kyTaskId; } catch (_) {}
      }
      return origQT.call(this, wrapped);
    };
  }
  function wrapTimer(which) {
    const orig = window[which];
    if (typeof orig !== 'function') return;
    window[which] = function(cb, delay) {
      if (typeof cb !== 'function') return orig.apply(this, arguments);
      const rec = { kind: which, src: srcOf(cb), stack: stackOf(), delay: Number(delay) || 0, q: now(), start: 0, end: 0, ms: 0 };
      S.timers.push(rec);
      const wrapped = function() {
        rec.start = now();
        try { return cb.apply(this, arguments); }
        finally { rec.end = now(); rec.ms = +(rec.end - rec.start).toFixed(3); }
      };
      const args = Array.prototype.slice.call(arguments);
      args[0] = wrapped;
      return orig.apply(this, args);
    };
  }
  wrapTimer('setTimeout'); wrapTimer('setInterval');
  const origPump = I.__kyvelix_pump_timers;
  if (typeof origPump === 'function') {
    I.__kyvelix_pump_timers = function() {
      const t0 = now();
      let fired = 0;
      try { fired = origPump.apply(this, arguments) | 0; }
      finally { S.pumps.push({ start: t0, end: now(), ms: +(now() - t0).toFixed(3), fired: fired }); }
      return fired;
    };
  }
  const origDcl = I.__kyvelix_dcl;
  if (typeof origDcl === 'function') {
    I.__kyvelix_dcl = function() {
      const t0 = now();
      try { return origDcl.apply(this, arguments); }
      finally { S.dclEntry = { start: t0, end: now(), ms: +(now() - t0).toFixed(3) }; }
    };
  }
  const origDclRec = I.__kyvelix_perf_dcl_record;
  if (typeof origDclRec === 'function') {
    I.__kyvelix_perf_dcl_record = function(json) {
      try { S.dclRec = String(json); } catch (_) {}
      return origDclRec.apply(this, arguments);
    };
  }
  const origMark = I.__kyDclMark;
  if (typeof origMark === 'function') {
    I.__kyDclMark = function(name) {
      const t0 = now();
      let r;
      try { r = origMark.apply(this, arguments); }
      finally { S.dclMarkCalls.push({ n: String(name), t0: t0, t1: now(), v: r }); }
      return r;
    };
  }
  const origLoadDoc = I.__kyvelix_load_document;
  if (typeof origLoadDoc === 'function') {
    I.__kyvelix_load_document = function() {
      const t0 = now();
      const before = I.__kyLoadTimes || null;
      let ret;
      try { ret = origLoadDoc.apply(this, arguments); }
      finally {
        S.loadRec.push({ start: t0, end: now(), ms: +(now() - t0).toFixed(3), lt: I.__kyLoadTimes || null, before: before });
      }
      return ret;
    };
  }
  // ---- every __kyvelix_* host fn visible in the registry ----
  const skip = { __kyvelix_queue_task: 1, __kyvelix_pump_timers: 1, __kyvelix_dcl: 1, __kyvelix_perf_dcl_record: 1, __kyvelix_load_document: 1 };
  for (const k of Object.keys(I)) {
    if (skip[k] || k.indexOf('__kyvelix_') !== 0) continue;
    const fn = I[k];
    if (typeof fn !== 'function') continue;
    const rec = S.host[k] = { n: 0, ms: 0, max: 0, args: [] };
    I[k] = function() {
      const t0 = now();
      try { return fn.apply(this, arguments); }
      finally {
        const d = now() - t0;
        rec.n++; rec.ms += d; if (d > rec.max) rec.max = d;
        if ((k.indexOf('fetch_start') >= 0 || k.indexOf('fetch_resource_blocking') >= 0 || k.indexOf('fetch_script_blocking') >= 0) && rec.args.length < 8) {
          try { rec.args.push(String(arguments[0]).slice(0, 180)); } catch (_) {}
        }
      }
    };
  }
  // ---- named helpers exposed on the registry ----
  function wrapRegistry(name, bucket) {
    const fn = I[name];
    if (typeof fn !== 'function') return;
    const rec = bucket[name] = { n: 0, ms: 0, max: 0 };
    I[name] = function() {
      const t0 = now();
      try { return fn.apply(this, arguments); }
      finally { const d = now() - t0; rec.n++; rec.ms += d; if (d > rec.max) rec.max = d; }
    };
  }
  wrapRegistry('__kyRbParseDone', S.dom);
  wrapRegistry('__kyvelix_first_paint', S.dom);
  // ---- DOM methods the page script / DCL touch ----
  function wrapProtoMethod(proto, name) {
    if (!proto || typeof proto[name] !== 'function') return;
    const orig = proto[name];
    const rec = S.dom[name] = { n: 0, ms: 0, max: 0 };
    proto[name] = function() {
      const t0 = now();
      try { return orig.apply(this, arguments); }
      finally { const d = now() - t0; rec.n++; rec.ms += d; if (d > rec.max) rec.max = d; }
    };
  }
  const ep = globalThis.Element && Element.prototype;
  const dp = globalThis.Document && Document.prototype;
  wrapProtoMethod(ep, 'getBoundingClientRect');
  wrapProtoMethod(dp, 'getElementsByClassName');
  wrapProtoMethod(dp, 'getElementsByTagName');
  wrapProtoMethod(dp, 'getElementById');
  wrapProtoMethod(dp, 'querySelector');
  wrapProtoMethod(dp, 'querySelectorAll');
  try {
    const desc = ep && Object.getOwnPropertyDescriptor(ep, 'innerHTML');
    if (desc && desc.get) {
      const rec = S.dom.innerHTMLGet = { n: 0, ms: 0, max: 0 };
      Object.defineProperty(ep, 'innerHTML', {
        configurable: desc.configurable, enumerable: desc.enumerable,
        get: function() {
          const t0 = now();
          try { return desc.get.call(this); }
          finally { const d = now() - t0; rec.n++; rec.ms += d; if (d > rec.max) rec.max = d; }
        },
        set: desc.set
      });
    }
  } catch (_) {}
  // ---- listener registrations (DCL dispatch attribution) ----
  function wrapAddEventListener(holder, label) {
    if (!holder || typeof holder.addEventListener !== 'function') return;
    const orig = holder.addEventListener;
    if (orig.__w391) return;
    const wrapped = function(type, cb) {
      try {
        S.listeners.push({ target: label || (this && this.nodeName) || '?', type: String(type), src: srcOf(cb), stack: stackOf() });
      } catch (_) {}
      return orig.apply(this, arguments);
    };
    try { wrapped.__w391 = 1; } catch (_) {}
    try { holder.addEventListener = wrapped; } catch (_) {}
  }
  if (globalThis.EventTarget) wrapAddEventListener(EventTarget.prototype, 'EventTarget.prototype');
  if (dp && dp.addEventListener && (!globalThis.EventTarget || dp.addEventListener !== EventTarget.prototype.addEventListener)) wrapAddEventListener(dp, 'Document.prototype');
  try { if (typeof globalThis.addEventListener === 'function') wrapAddEventListener(globalThis, 'window'); } catch (_) {}
  // ---- microtasks ----
  try {
    const origThen = Promise.prototype.then;
    Promise.prototype.then = function(onFul, onRej) {
      S.micro.then++;
      const wrapCb = function(cb) {
        if (typeof cb !== 'function') return cb;
        const info = { src: srcOf(cb), stack: stackOf(), t0: 0, t1: 0, ms: 0, called: false };
        S.micro.cbs.push(info);
        return function(v) {
          info.called = true; info.t0 = now();
          try { return cb.call(this, v); }
          finally { info.t1 = now(); info.ms = +(info.t1 - info.t0).toFixed(3); S.micro.total += info.ms; }
        };
      };
      return origThen.call(this, wrapCb(onFul), wrapCb(onRej));
    };
  } catch (_) {}
  try {
    const origQM = globalThis.queueMicrotask;
    if (typeof origQM === 'function') {
      globalThis.queueMicrotask = function(cb) {
        if (typeof cb !== 'function') return origQM.apply(this, arguments);
        const info = { src: srcOf(cb), stack: stackOf(), t0: 0, t1: 0, ms: 0, called: false };
        S.micro.cbs.push(info);
        return origQM.call(this, function() {
          info.called = true; info.t0 = now();
          try { return cb.apply(this, arguments); }
          finally { info.t1 = now(); info.ms = +(info.t1 - info.t0).toFixed(3); S.micro.total += info.ms; }
        });
      };
    }
  } catch (_) {}
  // Event construction timestamps (Proxy preserves instanceof / extends).
  try {
    const OrigEvent = globalThis.Event;
    if (typeof OrigEvent === 'function' && typeof Proxy === 'function') {
      S.events = [];
      globalThis.Event = new Proxy(OrigEvent, {
        construct: function(t, args, nt) {
          const t0 = now();
          const e = Reflect.construct(t, args, nt);
          const rec = { type: String(args[0]), start: t0, end: now(), disp: 0, dispStart: 0, dispEnd: 0 };
          let d = false;
          try {
            Object.defineProperty(e, '_dispatching', {
              configurable: true, enumerable: false,
              get: function() { return d; },
              set: function(v) {
                const tt = now();
                if (v && !d) rec.dispStart = tt;
                if (!v && d) { rec.dispEnd = tt; rec.disp = tt - rec.dispStart; }
                d = !!v;
              }
            });
          } catch (_) {}
          S.events.push(rec);
          return e;
        }
      });
    }
  } catch (_) {}
  S.meta.hasLazyTables = !!I.__kyLazyTables;
  S.meta.hasLazyHost = typeof I.__kyvelix_load_lazy_tables === 'function';
  S.meta.env = { extraction: !!(globalThis.__kyvelix_extraction_mode || false) };
  return 'installed';
})()
"#;

const PROBE_JS: &str = r#"JSON.stringify((function(){
  try {
    var d = globalThis.document;
    function tm(f) { var a = performance.now(); var r = f(); return [performance.now() - a, r]; }
    var x1 = tm(function(){ return new Event('readystatechange', { bubbles: false, cancelable: false }); });
    var x2 = tm(function(){ return new Event('DOMContentLoaded', { bubbles: true, cancelable: false }); });
    var x3 = tm(function(){ return d.dispatchEvent(x1[1]); });
    var x4 = tm(function(){ return d.dispatchEvent(x2[1]); });
    var x5 = tm(function(){ return d.documentElement.getBoundingClientRect(); });
    var I = globalThis[Symbol.for('kyvelix.internal')] || {};
    var ls = d[Symbol.for('kyvelix.listeners')] || {};
    var wls = globalThis[Symbol.for('kyvelix.listeners')] || {};
    function desc(m) { var o = {}; for (var k of Object.keys(m)) { var a = m[k] || []; o[k] = a.map(function(r){ try { return String(r.cb && (r.cb.name || r.cb)).slice(0,90); } catch(_){ return '?'; } }); } return o; }
    // Second DCL pass on the SAME loaded document (after the nav's GC/alloc
    // burst): isolates dispatch/GC cost from steady-state dispatch.
    var y0 = performance.now();
    var y2rec = null;
    try { if (I.__kyvelix_dcl) I.__kyvelix_dcl(); } catch (_) {}
    var y1 = performance.now();
    try { if (I.__kyvelix_pump_timers) I.__kyvelix_pump_timers(); } catch (_) {}
    var y2 = performance.now();
    try { y2rec = I.__w391 && I.__w391.dclRec; } catch (_) {}
    return { newRS: x1[0], newDCL: x2[0], dispRS: x3[0], dispDCL: x4[0], gbcr: x5[0], listeners: desc(ls), winListeners: desc(wls), kids: d.childNodes.length, dcl2Entry: y1 - y0, dcl2Pump: y2 - y1, dcl2Rec: y2rec };
  } catch (e) { return { err: String(e) }; }
})())"#;

const STATE_EXPR: &str = r#"JSON.stringify((function(){
  var I = globalThis[Symbol.for('kyvelix.internal')] || {};
  return {
    state: I.__w391 || null,
    loadTimes: I.__kyLoadTimes || null,
    dclMarks: I.__kyDclMarks || null,
    lazy: { tables: !!I.__kyLazyTables, host: typeof I.__kyvelix_load_lazy_tables === 'function' },
    title: (globalThis.document && globalThis.document.title) || '',
    links: (globalThis.document && globalThis.document.getElementsByTagName) ? globalThis.document.getElementsByTagName('a').length : -1
  };
})())"#;

#[derive(Debug, Clone, Default)]
#[allow(dead_code)]
struct AttribRun {
    nav_ms: f64,
    tte_ms: f64,
    state: Value,
    load_times: Vec<f64>,
    dcl_marks: Vec<Value>,
    lazy_tables: bool,
    lazy_host: bool,
    commit: Option<PerfCommit>,
    dcl: PerfDcl,
    eval: PerfEvalLine,
    eval_top: Vec<EvalTop>,
    rss_mb: f64,
}

async fn run_attrib(engine: &str, site: Site, runs: usize) -> Result<Vec<AttribRun>> {
    let marker = site_for_url(site.url()).marker;
    let expr = extraction_expr_for(marker);
    let mut out = Vec::with_capacity(runs);
    for _ in 0..runs {
        let mut page = Page::open(engine).await?;
        let installed = page.eval(INSTALL_JS).await?;
        if installed.as_str() != Some("installed") && installed.as_str() != Some("already") {
            anyhow::bail!("instrumentation install returned {installed}");
        }
        let t = Instant::now();
        let nav_ms = page.navigate(site.url()).await?;
        let tte = wait_for_extraction(
            &mut page.cdp,
            &page.session,
            &expr,
            t,
            Duration::from_secs(30),
            Duration::from_millis(2),
        )
        .await;
        tokio::time::sleep(Duration::from_millis(30)).await;
        let state = page.eval_json(STATE_EXPR).await.unwrap_or(Value::Null);
        let mut state_obj = state.get("state").cloned().unwrap_or(Value::Null);
        let probe = page.eval_json(PROBE_JS).await.unwrap_or(Value::Null);
        if let Some(o) = state_obj.as_object_mut() {
            o.insert("probe".to_string(), probe);
        }
        let load_times = state
            .get("loadTimes")
            .and_then(|v| v.as_array())
            .map(|a| a.iter().filter_map(|x| x.as_f64()).collect())
            .unwrap_or_default();
        let dcl_marks = state
            .get("dclMarks")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        let lines = page.proc.perf_lines();
        let commit = lines.iter().rev().find_map(|l| parse_perf_commit(l));
        let dcl = lines
            .iter()
            .rev()
            .find_map(|l| parse_perf_dcl(l))
            .unwrap_or_default();
        let eval = lines
            .iter()
            .rev()
            .find_map(|l| parse_perf_eval_line(l))
            .unwrap_or_default();
        let eval_top: Vec<EvalTop> = lines.iter().filter_map(|l| parse_eval_top(l)).collect();
        let rss = read_rss_sample(page.proc.pid)
            .map(|s| s.rss_mb())
            .unwrap_or(0.0);
        page.proc.kill();
        out.push(AttribRun {
            nav_ms,
            tte_ms: tte.ready_ms,
            state: state_obj,
            load_times,
            dcl_marks,
            lazy_tables: state
                .get("lazy")
                .and_then(|l| l.get("tables"))
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
            lazy_host: state
                .get("lazy")
                .and_then(|l| l.get("host"))
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
            commit,
            dcl,
            eval,
            eval_top,
            rss_mb: rss,
        });
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// rendering
// ---------------------------------------------------------------------------

fn med(v: &[f64]) -> f64 {
    median_f64(v)
}
fn p95(v: &[f64]) -> f64 {
    percentile_f64(v, 95.0)
}

fn stage_table(site: Site, runs: &[NavSample]) {
    let f = |g: &dyn Fn(&NavSample) -> f64| -> Vec<f64> { runs.iter().map(g).collect() };
    let row = |name: &str, vals: &[f64]| {
        println!("| {name} | {:.1} | {:.1} |", med(vals), p95(vals));
    };
    println!(
        "\n### BASELINE — {} (n = {}, med/p95 ms)",
        site.name(),
        runs.len()
    );
    println!("| stage | med | p95 |");
    println!("|---|---:|---:|");
    row("nav response (send→Page.navigate reply)", &f(&|s| s.nav_ms));
    row("clean TTE (send→predicate true)", &f(&|s| s.tte_ms));
    row("commit total (parse→gc)", &f(&|s| s.commit_total));
    row("document fetch (nav−commit)", &f(&|s| s.doc_fetch));
    row("HTML parse (mark)", &f(&|s| s.parse));
    row("DOM synth (synth−parse)", &f(&|s| s.synth));
    row("pre-js (prejs−synth)", &f(&|s| s.prejs));
    row("JS document load (js_load−prejs)", &f(&|s| s.js_load));
    if runs.iter().any(|s| s.lt.len() >= 6) {
        let lt = |i: usize| -> Vec<f64> {
            runs.iter().map(|s| s.lt.get(i).copied().unwrap_or(0.0)).collect()
        };
        row("  live parseFragment (__kyLt0)", &lt(0));
        row("  script mark+assemble (__kyLt1)", &lt(1));
        row("  frames/shadow/merge tail (__kyLt2..5)", &{
            runs.iter().map(|s| s.lt.iter().skip(2).copied().sum::<f64>()).collect::<Vec<f64>>()
        });
        row("  load_document post-parse (js_load−Σ__kyLt)", &{
            runs.iter()
                .map(|s| (s.js_load - s.lt.iter().sum::<f64>()).max(0.0))
                .collect::<Vec<f64>>()
        });
    }
    if runs.iter().any(|s| s.fetched_present || s.prefetch_present) {
        row("resource fetch (fetched−js_load)", &f(&|s| s.resource_fetch));
    } else {
        println!("| resource fetch (fetched mark absent; live parse fetched scripts inline) | 0.0 | 0.0 |");
    }
    row("post-load script loop (scripts−js_load)", &f(&|s| s.post_load_script_loop));
    row("DCL pump (dcl−scripts)", &f(&|s| s.dcl_pump));
    row("  DCL total (dclTotal)", &f(&|s| s.dcl.dcl_total));
    row("  DCL timer setup (CSS queue)", &f(&|s| s.dcl.timer_setup));
    row("  DCL callback exec", &f(&|s| s.dcl.callback_exec));
    row("  DCL sync script cb", &f(&|s| s.dcl.sync_script_cb));
    row("  DCL layout flush (gBCR)", &f(&|s| s.dcl.layout_flush));
    row("  DCL microtask checkpoint", &f(&|s| s.dcl.microtask_checkpoint));
    row("frame wait (frames−dcl)", &f(&|s| s.frames));
    row("GC (gc−frames)", &f(&|s| s.gc));
    println!(
        "| html bytes / net fg | {:.0} B / {:.1} ms ({} fetches) | — |",
        med(&f(&|s| s.html_bytes as f64)),
        med(&f(&|s| s.net_fg_ms)),
        med(&f(&|s| s.net_n as f64))
    );
    println!(
        "| [perf] eval | scripts={} total={:.1}ms bytes={}KB | — |",
        med(&f(&|s| s.eval.scripts as f64)),
        med(&f(&|s| s.eval.total_ms)),
        med(&f(&|s| s.eval.bytes_kb as f64))
    );
    // top eval entries across runs
    let mut tops: Vec<EvalTop> = runs.iter().flat_map(|s| s.eval_top.clone()).collect();
    tops.sort_by(|a, b| b.ms.partial_cmp(&a.ms).unwrap_or(std::cmp::Ordering::Equal));
    for t in tops.iter().take(3) {
        println!("| eval top | {:.1}ms {}B {} | — |", t.ms, t.bytes, t.label);
    }
    println!(
        "| RSS | {:.1} MB | — |",
        med(&f(&|s| s.rss_mb))
    );
}

fn num(v: &Value, path: &[&str]) -> f64 {
    let mut cur = v;
    for p in path {
        cur = match cur.get(p) {
            Some(x) => x,
            None => return 0.0,
        };
    }
    cur.as_f64().unwrap_or(0.0)
}

fn sval(v: &Value, path: &[&str]) -> String {
    let mut cur = v;
    for p in path {
        cur = match cur.get(p) {
            Some(x) => x,
            None => return String::new(),
        };
    }
    cur.as_str().unwrap_or("").to_string()
}


fn print_attrib(site: Site, runs: &[AttribRun]) {
    println!("\n### ATTRIBUTION — {} (n = {})", site.name(), runs.len());
    println!("| run | nav | TTE | lazy tables/host | DCL pump | callbackExec | microtaskCp |");
    println!("|---|---:|---:|---|---:|---:|---:|");
    for (i, r) in runs.iter().enumerate() {
        let commit = r.commit.as_ref();
        let scripts = mark(commit, "scripts").unwrap_or(0.0);
        let dcl = mark(commit, "dcl").unwrap_or(0.0);
        println!(
            "| {} | {:.1} | {:.1} | {}/{} | {:.1} | {:.1} | {:.1} |",
            i + 1,
            r.nav_ms,
            r.tte_ms,
            if r.lazy_tables { "Y" } else { "n" },
            if r.lazy_host { "Y" } else { "n" },
            (dcl - scripts).max(0.0),
            r.dcl.callback_exec,
            r.dcl.microtask_checkpoint
        );
    }

    // DCL subphase reconstruction from the wrapped record + marks, run 1.
    if let Some(r) = runs.first() {
        let s = &r.state;
        let mut m = BTreeMap::new();
        for item in &r.dcl_marks {
            if let (Some(n), Some(t)) = (
                item.get("n").and_then(|x| x.as_str()),
                item.get("t").and_then(|x| x.as_f64()),
            ) {
                m.insert(n.to_string(), t);
            }
        }
        let g = |k: &str| m.get(k).copied().unwrap_or(0.0);
        let rec: Value = s
            .get("dclRec")
            .and_then(|x| x.as_str())
            .and_then(|t| serde_json::from_str(t).ok())
            .unwrap_or_else(|| json!({}));
        let rv = |k: &str| rec.get(k).and_then(|x| x.as_f64()).unwrap_or(0.0);
        let dcl_start = rv("dclStart");
        println!("\nDCL task reconstruction (run 1, ms; dclRec fields + marks):");
        println!("| subphase | ms |");
        println!("|---|---:|");
        println!("| dclStart→cbStart (CSS queue + Rust eval/pump entry) | {:.1} |", (rv("cbStart") - dcl_start).max(0.0));
        println!("| cbStart→ssEnd: readyState + __kyRbParseDone | {:.1} |", (rv("syncScriptCbEnd") - rv("cbStart")).max(0.0));
        println!("| ssEnd→DCL mark: readystatechange + DOMContentLoaded dispatch | {:.1} |", (rv("domContentLoaded") - rv("syncScriptCbEnd")).max(0.0));
        println!("| layout flush (gBCR + firstPaint host) | {:.1} |", (rv("layoutFlushEnd") - rv("layoutFlushStart")).max(0.0));
        println!("| post-layout DCL tail | {:.1} |", (rv("dclEnd") - rv("layoutFlushEnd")).max(0.0));
        println!("| DCL callback total (cbStart→dclEnd) | {:.1} |", (rv("dclEnd") - rv("cbStart")).max(0.0));
        println!("| DCL total (dclStart→dclEnd) | {:.1} |", (rv("dclEnd") - dcl_start).max(0.0));
        println!("| dclEnd→microtaskCpEnd (pump continues draining due timers) | {:.1} |", (g("microtaskCpEnd") - rv("dclEnd")).max(0.0));
        println!("| dclStart→microtaskCpEnd | {:.1} |", (g("microtaskCpEnd") - dcl_start).max(0.0));
        if let Some(evs) = s.get("events").and_then(|x| x.as_array()) {
            println!("
Events in the DCL window (+ms from dclStart):");
            println!("| type | created | construct | dispatched |");
            println!("|---|---:|---:|---:|");
            for e in evs {
                let st = num(e, &["start"]) - dcl_start;
                if st < -20.0 || st > 700.0 { continue; }
                println!(
                    "| Event({}) | +{:.1} | {:.1} | {:.1} |",
                    sval(e, &["type"]), st,
                    num(e, &["end"]) - num(e, &["start"]),
                    num(e, &["disp"])
                );
            }
        }
        if let Some(mc) = s.get("dclMarkCalls").and_then(|x| x.as_array()) {
            println!("\nDCL mark-call sequence (wrapped __kyDclMark; +ms from dclStart):");
            println!("| # | mark | +ms | Δprev |");
            println!("|---|---|---:|---:|");
            let mut prev = dcl_start;
            for (i, c) in mc.iter().enumerate() {
                let t = num(c, &["t0"]);
                if t < dcl_start - 50.0 || t > dcl_start + 2000.0 { continue; }
                println!("| {} | {} | +{:.1} | {:.1} |", i + 1, sval(c, &["n"]), t - dcl_start, (t - prev).max(0.0));
                prev = t;
            }
            let get_first = |name: &str| -> Option<f64> {
                mc.iter()
                    .find(|c| sval(c, &["n"]) == name)
                    .map(|c| num(c, &["t0"]))
            };
            if let (Some(lfs), Some(lfe), Some(dcl)) =
                (get_first("layoutFlushStart"), get_first("layoutFlushEnd"), get_first("domContentLoaded"))
            {
                println!(
                    "| TRUE early marks: dispatch(ssEnd→domContentLoaded) {:.1} ms; layoutFlush(layoutFlushStart→End) {:.1} ms; cbStart→earlyDCL {:.1} ms | | | |",
                    (dcl - rv("syncScriptCbEnd")).max(0.0),
                    (lfe - lfs).max(0.0),
                    (dcl - rv("cbStart")).max(0.0)
                );
            }
        }
        if let Some(pr) = s.get("probe") {
            println!(
                "| post-nav probe: new Event RS/DCL {:.1}/{:.1} ms, document.dispatchEvent RS/DCL {:.1}/{:.1} ms, gBCR {:.1} ms | |",
                num(pr, &["newRS"]), num(pr, &["newDCL"]),
                num(pr, &["dispRS"]), num(pr, &["dispDCL"]), num(pr, &["gbcr"])
            );
            println!("| probe doc listeners: {} | |", pr.get("listeners").map(|v| v.to_string()).unwrap_or_default());
            println!("| probe win listeners: {} | |", pr.get("winListeners").map(|v| v.to_string()).unwrap_or_default());
            println!("| second DCL pass (same doc): entry {:.1} ms + pump {:.1} ms | |", num(pr, &["dcl2Entry"]), num(pr, &["dcl2Pump"]));
            println!("| second DCL record: {} | |", pr.get("dcl2Rec").and_then(|v| v.as_str()).unwrap_or(""));
        }

        // tasks and pumps
        if let Some(tasks) = s.get("tasks").and_then(|x| x.as_array()) {
            println!("\nQueued task callbacks (run 1):");
            println!("| # | name / source | queued@ | run ms |");
            println!("|---|---|---:|---:|");
            for (i, t) in tasks.iter().enumerate() {
                let src = sval(t, &["src"]);
                println!(
                    "| {} | {} | {:.1} | {:.1} |",
                    i + 1,
                    if src.len() > 120 { format!("{}…", &src[..120]) } else { src },
                    num(t, &["q"]) - g("dclStart"),
                    num(t, &["ms"])
                );
            }
        }
        if let Some(pumps) = s.get("pumps").and_then(|x| x.as_array()) {
            println!("\nPump rounds (run 1; start relative to dclStart, ms):");
            println!("| # | start−dclStart | pump ms | fired |");
            println!("|---|---:|---:|---:|");
            for (i, p) in pumps.iter().enumerate() {
                println!(
                    "| {} | {:.1} | {:.1} | {:.0} |",
                    i + 1,
                    num(p, &["start"]) - g("dclStart"),
                    num(p, &["ms"]),
                    num(p, &["fired"])
                );
            }
        }
        if let Some(timers) = s.get("timers").and_then(|x| x.as_array()) {
            println!("\nTimer callbacks (run 1): {} scheduled", timers.len());
            for (i, t) in timers.iter().enumerate().take(12) {
                println!(
                    "| {} | delay={:.0} | ms={:.1} | {} |",
                    i + 1,
                    num(t, &["delay"]),
                    num(t, &["ms"]),
                    {
                        let src = sval(t, &["src"]);
                        if src.len() > 110 { format!("{}…", &src[..110]) } else { src }
                    }
                );
                if num(t, &["ms"]) > 5.0 {
                    let st = sval(t, &["stack"]);
                    println!("|   stack | | | {} |", if st.len() > 180 { format!("{}…", &st[..180]) } else { st });
                }
            }
        }
        if let Some(ls) = s.get("listeners").and_then(|x| x.as_array()) {
            let mut by_type: BTreeMap<String, usize> = BTreeMap::new();
            for l in ls {
                *by_type.entry(sval(l, &["type"])).or_default() += 1;
            }
            println!(
                "\nListeners registered during load (run 1): {} {:?}",
                ls.len(),
                by_type
            );
        }
    }

    // host calls: aggregate across runs by name.
    let mut host: BTreeMap<String, (f64, f64, f64)> = BTreeMap::new(); // n, ms, max
    for r in runs {
        if let Some(h) = r.state.get("host").and_then(|x| x.as_object()) {
            for (k, v) in h {
                let e = host.entry(k.clone()).or_insert((0.0, 0.0, 0.0));
                e.0 += num(v, &["n"]);
                e.1 += num(v, &["ms"]);
                e.2 = e.2.max(num(v, &["max"]));
            }
        }
    }
    let mut hv: Vec<(String, f64, f64, f64)> = host
        .into_iter()
        .map(|(k, (n, ms, mx))| (k, n, ms, mx))
        .collect();
    hv.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    let total_n: f64 = hv.iter().map(|x| x.1).sum();
    let total_ms: f64 = hv.iter().map(|x| x.2).sum();
    println!("\nHost JS→Rust calls (aggregate {} runs): total {:.0} calls, JS-observed {:.1} ms, 3µs/call bound {:.1} ms", runs.len(), total_n, total_ms, total_n * 0.003);
    println!("| host fn | calls | JS-observed ms | max ms |");
    println!("|---|---:|---:|---:|");
    for (k, n, ms, mx) in hv.iter().take(15) {
        println!("| {} | {:.0} | {:.1} | {:.1} |", k, n / runs.len() as f64, ms / runs.len() as f64, mx);
    }
    for r in runs.iter().take(1) {
        if let Some(h) = r.state.get("host").and_then(|x| x.as_object()) {
            for k in ["__kyvelix_fetch_resource_blocking", "__kyvelix_fetch_start", "__kyvelix_fetch_script_blocking", "__kyvelix_fetch_sheet_await", "__kyvelix_fetch_sheet_meta"] {
                if let Some(v) = h.get(k) {
                    if let Some(args) = v.get("args").and_then(|x| x.as_array()) {
                        for a in args {
                            if let Some(t) = a.as_str() {
                                println!("host {} arg: {}", k, t);
                            }
                        }
                    }
                }
            }
        }
    }

    // DOM/prelude helper timings.
    let mut dom: BTreeMap<String, f64> = BTreeMap::new();
    let mut dom_n: BTreeMap<String, f64> = BTreeMap::new();
    for r in runs {
        if let Some(d) = r.state.get("dom").and_then(|x| x.as_object()) {
            for (k, v) in d {
                *dom.entry(k.clone()).or_default() += num(v, &["ms"]);
                *dom_n.entry(k.clone()).or_default() += num(v, &["n"]);
            }
        }
    }
    println!("\nDOM / prelude helpers (per-run mean):");
    println!("| helper | calls | ms |");
    println!("|---|---:|---:|");
    let mut dv: Vec<_> = dom.iter().collect();
    dv.sort_by(|a, b| b.1.partial_cmp(a.1).unwrap_or(std::cmp::Ordering::Equal));
    for (k, ms) in dv {
        println!(
            "| {} | {:.0} | {:.1} |",
            k,
            dom_n.get(k.as_str()).copied().unwrap_or(0.0) / runs.len() as f64,
            ms / runs.len() as f64
        );
    }

    // microtask callbacks
    let mut micro_total = 0.0;
    let mut micro_n = 0.0;
    let mut micro_top: Vec<(String, f64, f64)> = Vec::new();
    for r in runs {
        if let Some(cbs) = r.state.get("micro").and_then(|m| m.get("cbs")).and_then(|x| x.as_array()) {
            for cb in cbs {
                if cb.get("called").and_then(|x| x.as_bool()).unwrap_or(false) {
                    micro_n += 1.0;
                    let ms = num(cb, &["ms"]);
                    micro_total += ms;
                    if let Some(t0) = cb.get("t0").and_then(|x| x.as_f64()) {
                        micro_top.push((sval(cb, &["src"]), ms, t0));
                    }
                }
            }
        }
    }
    println!(
        "\nMicrotasks (aggregate {} runs): {} callbacks ran, {:.1} ms total (mean {:.1} ms/run)",
        runs.len(),
        micro_n,
        micro_total,
        micro_total / runs.len() as f64
    );
    micro_top.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    for (src, ms, t0) in micro_top.iter().take(6) {
        println!(
            "| {:.1}ms | t0={:.1} | {} |",
            ms,
            t0,
            if src.len() > 100 { format!("{}…", &src[..100]) } else { src.clone() }
        );
    }

    // load_document and __kyLoadTimes
    if let Some(r) = runs.first() {
        if let Some(lr) = r.state.get("loadRec").and_then(|x| x.as_array()) {
            for (i, l) in lr.iter().enumerate() {
                let lt: Vec<f64> = l
                    .get("lt")
                    .and_then(|x| x.as_array())
                    .map(|a| a.iter().filter_map(|x| x.as_f64()).collect())
                    .unwrap_or_default();
                println!(
                    "\nload_document #{}: wrapped {:.1} ms; __kyLoadTimes {:?} (sum {:.1})",
                    i + 1,
                    num(l, &["ms"]),
                    lt,
                    lt.iter().sum::<f64>()
                );
            }
        }
    }

    for t in runs.iter().flat_map(|r| r.eval_top.clone()).take(5) {
        println!("eval top: {:.1}ms {}B {}", t.ms, t.bytes, t.label);
    }
}

// ---------------------------------------------------------------------------
// args + main
// ---------------------------------------------------------------------------

struct Config {
    engine: String,
    runs: usize,
    attr_runs: usize,
    log_dir: String,
    mode: String,
    sites: Vec<Site>,
}

fn parse_args() -> Result<Config> {
    let mut cfg = Config {
        engine: String::new(),
        runs: DEFAULT_RUNS,
        attr_runs: DEFAULT_ATTR_RUNS,
        log_dir: "/tmp/opencode".to_string(),
        mode: "all".to_string(),
        sites: vec![Site::Example, Site::Hn],
    };
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--engine" => cfg.engine = args.next().context("--engine needs a path")?,
            "--runs" => cfg.runs = args.next().context("--runs needs N")?.parse()?,
            "--attr-runs" => cfg.attr_runs = args.next().context("--attr-runs needs N")?.parse()?,
            "--log" => cfg.log_dir = args.next().context("--log needs a dir")?,
            "--mode" => cfg.mode = args.next().context("--mode needs a value")?,
            "--site" => {
                let s = args.next().context("--site needs a value")?;
                cfg.sites = match s.as_str() {
                    "hn" => vec![Site::Hn],
                    "example" => vec![Site::Example],
                    "both" => vec![Site::Example, Site::Hn],
                    _ => anyhow::bail!("--site must be hn|example|both"),
                };
            }
            "--help" | "-h" => {
                println!("kyvelix-w391 --engine PATH [--runs N] [--attr-runs N] [--log DIR] [--mode baseline|attrib|all] [--site hn|example|both]");
                std::process::exit(0);
            }
            other => anyhow::bail!("unknown argument {other}"),
        }
    }
    if cfg.engine.is_empty() {
        anyhow::bail!("--engine PATH is required");
    }
    Ok(cfg)
}

fn main() -> Result<()> {
    let cfg = parse_args()?;
    std::env::set_var("KYVELIX_PERF_TIMING", "1");
    std::env::set_var("KYVELIX_BOOT_PROFILE", "1");
    std::env::set_var("KYVELIX_NET_TIMING", "1");
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let mode_note = if std::env::var_os("KYVELIX_EXTRACTION_MODE").is_some() {
        "extraction=1"
    } else {
        "extraction=0"
    };
    println!(
        "# KYVELIX-W391A · engine {} · JSC · {} · baseline n={} attrib n={}",
        cfg.engine, mode_note, cfg.runs, cfg.attr_runs
    );
    let mut all_json = serde_json::Map::new();
    for site in cfg.sites.clone() {
        if cfg.mode == "baseline" || cfg.mode == "all" {
            let runs = runtime.block_on(run_baseline(&cfg.engine, site, cfg.runs))?;
            stage_table(site, &runs);
            all_json.insert(
                format!("baseline_{}", site.name()),
                serde_json::to_value(runs.iter().map(|r| json!({
                    "nav_ms": r.nav_ms, "tte_ms": r.tte_ms, "commit_total": r.commit_total,
                    "doc_fetch": r.doc_fetch, "js_load": r.js_load, "dcl_pump": r.dcl_pump,
                    "dcl": {"callback_exec": r.dcl.callback_exec, "microtask": r.dcl.microtask_checkpoint,
                             "layout_flush": r.dcl.layout_flush, "dcl_total": r.dcl.dcl_total},
                    "lt": r.lt, "eval_scripts": r.eval.scripts, "eval_total_ms": r.eval.total_ms
                })).collect::<Vec<_>>())?,
            );
        }
        if cfg.mode == "attrib" || cfg.mode == "all" {
            let runs = runtime.block_on(run_attrib(&cfg.engine, site, cfg.attr_runs))?;
            print_attrib(site, &runs);
            all_json.insert(
                format!("attrib_{}", site.name()),
                serde_json::to_value(runs.iter().map(|r| json!({
                    "nav_ms": r.nav_ms, "tte_ms": r.tte_ms, "state": r.state,
                    "dcl": {"callback_exec": r.dcl.callback_exec, "microtask": r.dcl.microtask_checkpoint,
                             "layout_flush": r.dcl.layout_flush, "dcl_total": r.dcl.dcl_total},
                    "lt": r.load_times, "lazy_tables": r.lazy_tables, "lazy_host": r.lazy_host
                })).collect::<Vec<_>>())?,
            );
        }
    }
    let path = format!("{}/w391a-attrib-{}.json", cfg.log_dir, mode_note.replace('=', ""));
    std::fs::write(&path, serde_json::to_string_pretty(&all_json)?)
        .with_context(|| format!("write {path}"))?;
    println!("\njson: {path}");
    println!("W391A-DONE");
    Ok(())
}