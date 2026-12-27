//! KYVELIX-W405A: deterministic 3-mode local replay.
//!
//! Compares three page-lifecycle modes on IDENTICAL saved fixtures served by
//! an in-process loopback HTTP server (no live network variance):
//!
//! * **A** — extraction (`KYVELIX_EXTRACTION_MODE=1`),
//! * **B** — extraction + visual resources blocked
//!   (`KYVELIX_EXTRACTION_MODE=1` + `KYVELIX_BLOCK_VISUAL_RESOURCES=1`),
//! * **C** — `full_compat` (engine default: no env overrides).
//!
//! Per run it measures requests/bytes by resource type (from the fixture
//! server's own log, so CDP differences cannot hide a wire fetch), CPU ms
//! from `/proc/<pid>/stat`, RSS/PSS from `/proc` (`smaps_rollup` apportions
//! shared pages), time-to-extraction via the W375A predicate
//! (`scrape::wait_for_extraction` + `extraction_expr_for`), an exact
//! extracted-output JSON and a hidden-element correctness probe.
//!
//! The fixture server is pure `std::net` + threads (no async server
//! dependency) and serves only the given fixture directory. Everything here
//! is deterministic: loopback, fixed bytes, fixed paths.

use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::acceptance::{read_tree_cpu_ms, read_tree_mem};
use crate::harness::{
    find_burst_event, median_f64, percentile_f64, CdpClient, EngineProcess,
};
use crate::scrape::{extraction_expr_for, wait_for_extraction};

/// The three replay modes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Mode {
    /// A — extraction-only lifecycle.
    Extraction,
    /// B — extraction with visual resources blocked.
    ExtractionBlockVisual,
    /// C — full_compat (engine default).
    FullCompat,
}

impl Mode {
    pub const ALL: [Mode; 3] = [Mode::Extraction, Mode::ExtractionBlockVisual, Mode::FullCompat];

    pub fn key(&self) -> &'static str {
        match self {
            Mode::Extraction => "A",
            Mode::ExtractionBlockVisual => "B",
            Mode::FullCompat => "C",
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            Mode::Extraction => "extraction",
            Mode::ExtractionBlockVisual => "extraction+no-visual",
            Mode::FullCompat => "full_compat",
        }
    }

    /// Environment variables set for the engine child (`envs`, `unset`).
    pub fn env(&self) -> (Vec<(&'static str, &'static str)>, Vec<&'static str>) {
        match self {
            Mode::Extraction => (
                vec![("KYVELIX_EXTRACTION_MODE", "1")],
                vec!["KYVELIX_BLOCK_VISUAL_RESOURCES"],
            ),
            Mode::ExtractionBlockVisual => (
                vec![
                    ("KYVELIX_EXTRACTION_MODE", "1"),
                    ("KYVELIX_BLOCK_VISUAL_RESOURCES", "1"),
                ],
                vec![],
            ),
            Mode::FullCompat => (
                vec![],
                vec!["KYVELIX_EXTRACTION_MODE", "KYVELIX_BLOCK_VISUAL_RESOURCES"],
            ),
        }
    }
}

/// One saved fixture served from `/tmp/opencode/w405a-fixtures/<key>/`.
#[derive(Debug, Clone, Copy)]
pub struct Fixture {
    pub key: &'static str,
    pub marker: &'static str,
}

pub const FIXTURES: &[Fixture] = &[
    Fixture {
        key: "static",
        marker: "STATIC-FIXTURE-MARKER",
    },
    Fixture {
        key: "ssr",
        marker: "SSR-CONTENT-MARKER",
    },
    Fixture {
        key: "spa",
        marker: "SPA-RENDERED-MARKER",
    },
];

/// The structured extraction expression evaluated after TTE. Pure JS (works
/// in JSC and QuickJS), returns a JSON string. The visible-text walk is the
/// scraper-side hidden-element filter under test: it must honour inline
/// `display:none`, `visibility:hidden`, the `hidden` attribute AND CSS class
/// rules from stylesheets.
pub const EXTRACT_EVAL_EXPR: &str = r#"(() => { try {
  const norm = s => String(s).replace(/[\s\uFEFF\xA0]+/g, ' ').trim();
  const hash = s => { let h = 0x811c9dc5 >>> 0; for (let i = 0; i < s.length; i++) { h = Math.imul(h ^ s.charCodeAt(i), 0x01000193) >>> 0; } return ('00000000' + h.toString(16)).slice(-8); };
  const body = document.body;
  const raw = (body && typeof body.textContent === 'string') ? body.textContent : '';
  const text = norm(raw);
  const isHidden = el => {
    if (!el || el.nodeType !== 1) return false;
    try { if (el.hasAttribute && el.hasAttribute('hidden')) return true; } catch (e) {}
    try { const cs = getComputedStyle(el); if (cs && (cs.display === 'none' || cs.visibility === 'hidden' || cs.visibility === 'collapse')) return true; } catch (e) {}
    return false;
  };
  const parts = [];
  const walk = n => {
    if (!n) return;
    if (n.nodeType === 3) { parts.push(n.nodeValue || ''); return; }
    if (n.nodeType !== 1) return;
    if (isHidden(n)) return;
    const kids = n.childNodes || [];
    for (let i = 0; i < kids.length; i++) walk(kids[i]);
  };
  try { walk(body); } catch (e) {}
  const visible = norm(parts.join(''));
  const ids = ['h-inline', 'h-vis', 'h-attr', 'h-class', 'h-visible'];
  const hidden = {};
  for (const id of ids) {
    let el = null;
    try { el = document.getElementById ? document.getElementById(id) : null; } catch (e) {}
    if (!el) { hidden[id] = null; continue; }
    let cs = null;
    try { cs = getComputedStyle(el); } catch (e) {}
    const t = norm(el.textContent || '');
    hidden[id] = {
      display: cs ? cs.display : null,
      visibility: cs ? cs.visibility : null,
      hiddenAttr: !!(el.hasAttribute && el.hasAttribute('hidden')),
      text: t,
      inVisible: t.length > 0 && visible.indexOf(t) >= 0,
      inRaw: t.length > 0 && text.indexOf(t) >= 0
    };
  }
  let links = -1, imgs = -1;
  try { links = document.querySelectorAll('a[href]').length; } catch (e) {}
  try { imgs = document.querySelectorAll('img').length; } catch (e) {}
  const title = (typeof document.title === 'string') ? document.title : '';
  return JSON.stringify({
    title: title, text: text, text_sha: hash(text), text_len: text.length,
    visible: visible, visible_sha: hash(visible), visible_len: visible.length,
    links: links, imgs: imgs,
    script_ran: !!globalThis.__fixtureScriptRan,
    hidden: hidden
  });
} catch (e) { return JSON.stringify({ error: String(e) }); } })()"#;

/// One request observed by the fixture server.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReqRec {
    pub path: String,
    pub bytes: u64,
    pub rtype: String,
}

/// Classify a request path into the resource-type buckets the report uses.
pub fn classify_type(path: &str) -> &'static str {
    let clean = path.split('#').next().unwrap_or(path);
    let clean = clean.split('?').next().unwrap_or(clean);
    let ext = clean.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    match ext.as_str() {
        "html" | "htm" => "Document",
        "css" => "Stylesheet",
        "js" | "mjs" | "cjs" => "Script",
        "png" | "jpg" | "jpeg" | "gif" | "svg" | "webp" | "ico" | "bmp" | "avif" => "Image",
        "woff" | "woff2" | "ttf" | "otf" | "eot" => "Font",
        "mp4" | "webm" | "ogv" | "mov" | "mp3" | "ogg" | "wav" | "m4a" | "aac" | "flac" | "m3u8" => {
            "Media"
        }
        _ => "Other",
    }
}

fn content_type_for(path: &str) -> &'static str {
    match classify_type(path) {
        "Document" => "text/html; charset=utf-8",
        "Stylesheet" => "text/css; charset=utf-8",
        "Script" => "application/javascript; charset=utf-8",
        "Image" => {
            if path.ends_with(".svg") {
                "image/svg+xml"
            } else {
                "image/png"
            }
        }
        "Font" => "font/woff2",
        "Media" => "video/mp4",
        _ => "application/octet-stream",
    }
}

/// In-process loopback fixture server with a per-run request log.
pub struct FixtureServer {
    pub port: u16,
    log: Arc<Mutex<Vec<ReqRec>>>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl FixtureServer {
    pub fn start(dir: &Path) -> Result<Self> {
        let listener =
            TcpListener::bind(("127.0.0.1", 0)).context("bind loopback fixture server")?;
        listener.set_nonblocking(true)?;
        let port = listener.local_addr()?.port();
        let log: Arc<Mutex<Vec<ReqRec>>> = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let root = dir.to_path_buf();
        let log_t = Arc::clone(&log);
        let stop_t = Arc::clone(&stop);
        let handle = std::thread::spawn(move || {
            while !stop_t.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = handle_conn(stream, &root, &log_t);
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    Err(_) => break,
                }
            }
        });
        Ok(Self {
            port,
            log,
            stop,
            handle: Some(handle),
        })
    }

    pub fn url(&self) -> String {
        format!("http://127.0.0.1:{}/index.html", self.port)
    }

    pub fn reset(&self) {
        if let Ok(mut l) = self.log.lock() {
            l.clear();
        }
    }

    pub fn snapshot(&self) -> Vec<ReqRec> {
        self.log.lock().map(|l| l.clone()).unwrap_or_default()
    }
}

impl Drop for FixtureServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn handle_conn(
    mut stream: TcpStream,
    root: &Path,
    log: &Arc<Mutex<Vec<ReqRec>>>,
) -> std::io::Result<()> {
    let _ = stream.set_read_timeout(Some(Duration::from_millis(1000)));
    let mut buf = [0u8; 4096];
    let mut req = Vec::new();
    loop {
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                req.extend_from_slice(&buf[..n]);
                if req.windows(4).any(|w| w == b"\r\n\r\n") || req.len() > 8192 {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    let line = String::from_utf8_lossy(&req);
    let target = line
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .unwrap_or("/");
    let path = target.split('#').next().unwrap_or(target);
    let path = path.split('?').next().unwrap_or(path);
    // Path traversal guard: resolve strictly under root.
    let rel = path.trim_start_matches('/');
    let rel = if rel.is_empty() { "index.html" } else { rel };
    let mut full = root.to_path_buf();
    for comp in rel.split('/') {
        if comp == ".." || comp.is_empty() || comp == "." {
            continue;
        }
        full.push(comp);
    }
    let (status, body) = match fs::read(&full) {
        Ok(b) if full.starts_with(root) => ("200 OK", b),
        _ => ("404 Not Found", b"not found".to_vec()),
    };
    let rtype = if status.starts_with("200") {
        classify_type(path).to_string()
    } else {
        "Other".to_string()
    };
    if let Ok(mut l) = log.lock() {
        l.push(ReqRec {
            path: path.to_string(),
            bytes: body.len() as u64,
            rtype,
        });
    }
    let ct = content_type_for(path);
    let head = format!(
        "HTTP/1.1 {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        status,
        ct,
        body.len()
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(&body)?;
    let _ = stream.flush();
    Ok(())
}

/// One fresh-engine run's raw measurements.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunSample {
    pub fixture: String,
    pub mode: String,
    pub run: usize,
    pub boot_ms: f64,
    pub nav_ms: f64,
    pub dcl_ms: f64,
    pub load_ms: f64,
    pub tte_ms: f64,
    pub extraction_found: bool,
    pub extraction_checks: u32,
    pub cpu_total_ms: f64,
    pub cpu_nav_ms: f64,
    pub rss_kb: u64,
    pub pss_kb: u64,
    pub requests: Vec<ReqRec>,
    /// Canonical extracted-output JSON string.
    pub output: String,
}

impl RunSample {
    pub fn req_count(&self) -> u64 {
        self.requests.len() as u64
    }
    pub fn byte_count(&self) -> u64 {
        self.requests.iter().map(|r| r.bytes).sum()
    }
    pub fn bytes_by_type(&self) -> BTreeMap<String, u64> {
        let mut m = BTreeMap::new();
        for r in &self.requests {
            *m.entry(r.rtype.clone()).or_insert(0) += r.bytes;
        }
        m
    }
    pub fn count_by_type(&self) -> BTreeMap<String, u64> {
        let mut m = BTreeMap::new();
        for r in &self.requests {
            *m.entry(r.rtype.clone()).or_insert(0) += 1;
        }
        m
    }
}

/// Spawn one engine, navigate to the fixture URL, wait for the scrape
/// predicate, sample `/proc`, then evaluate the structured extraction.
#[allow(clippy::too_many_arguments)]
pub async fn drive_run(
    binary: &str,
    fixtures_dir: &Path,
    fixture: &Fixture,
    mode: Mode,
    run_idx: usize,
    cdp_port: u16,
    js_backend: Option<&str>,
    timeout: Duration,
    poll: Duration,
    settle: Duration,
) -> Result<RunSample> {
    // KYVELIX-WKA62: reuse-aware, bounded wait instead of a plain std bind
    // (a TIME_WAIT residue from the previous mode's engine is not a conflict).
    crate::port_guard::wait_listenable(cdp_port, crate::port_guard::release_budget())
        .await
        .map_err(|e| {
            let who = crate::port_guard::find_listener(cdp_port)
                .map(|h| h.describe())
                .unwrap_or_else(|| "an unidentified process".to_string());
            anyhow::anyhow!("CDP port {} unusable ({}): {}", cdp_port, e, who)
        })?;
    let server = FixtureServer::start(&fixtures_dir.join(fixture.key))?;
    let url = server.url();
    let (envs, unset) = mode.env();
    let extra: Vec<&str> = match js_backend {
        Some(kind) => vec!["--js-backend", kind],
        None => vec![],
    };
    let t_spawn = Instant::now();
    let mut proc: EngineProcess =
        EngineProcess::spawn_with_env(binary, cdp_port, &extra, &envs, &unset)?;
    let pid = proc.pid;
    let boot_ms = t_spawn.elapsed().as_secs_f64() * 1000.0;
    let ws_url = proc.ws_url.clone();
    let expr = extraction_expr_for(fixture.marker);

    let result = async {
        let mut cdp = CdpClient::connect(&ws_url)
            .await
            .context("connecting to the engine CDP WebSocket")?;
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

        server.reset();
        let cpu_before = read_tree_cpu_ms(pid);
        let nav_send = Instant::now();
        let nav = cdp
            .call_collecting_events(
                "Page.navigate",
                json!({ "url": url }),
                Some(&session),
                timeout,
                &["Page.loadEventFired"],
            )
            .await?;
        if let Some(err) = nav.response.get("errorText") {
            anyhow::bail!("Page.navigate error: {}", err);
        }
        let nav_ms = nav.response_after_ms;
        let dcl_ms = find_burst_event(&nav.events, "Page.domContentEventFired", Some(&session))
            .map(|ev| ev.arrived_after_ms)
            .unwrap_or(0.0);
        let load_ms = find_burst_event(&nav.events, "Page.loadEventFired", Some(&session))
            .map(|ev| ev.arrived_after_ms)
            .unwrap_or(0.0);

        // TTE = W375A clean predicate: nav send → data present, no settle.
        let outcome = wait_for_extraction(&mut cdp, &session, &expr, nav_send, timeout, poll).await;
        let tte_ms = outcome.ready_ms;

        // Sample resources/proc at the TTE instant (before harness eval).
        let mem = read_tree_mem(pid);
        let cpu_after = read_tree_cpu_ms(pid);

        // Let late visual fetches settle so request accounting + output are
        // deterministic across the three modes (this is AFTER TTE/RSS/CPU).
        if !settle.is_zero() {
            tokio::time::sleep(settle).await;
        }
        let eval = cdp
            .call(
                "Runtime.evaluate",
                json!({ "expression": EXTRACT_EVAL_EXPR, "returnByValue": true }),
                Some(&session),
            )
            .await?;
        let raw = eval
            .get("result")
            .and_then(|r| r.get("value"))
            .map(|v| {
                v.as_str()
                    .map(ToString::to_string)
                    .unwrap_or_else(|| v.to_string())
            })
            .unwrap_or_default();
        let canon = serde_json::from_str::<Value>(&raw)
            .map(|v| v.to_string())
            .unwrap_or(raw);

        let requests = server.snapshot();
        Ok::<RunSample, anyhow::Error>(RunSample {
            fixture: fixture.key.to_string(),
            mode: mode.key().to_string(),
            run: run_idx,
            boot_ms,
            nav_ms,
            dcl_ms,
            load_ms,
            tte_ms,
            extraction_found: outcome.found,
            extraction_checks: outcome.checks,
            cpu_total_ms: cpu_after,
            cpu_nav_ms: (cpu_after - cpu_before).max(0.0),
            rss_kb: mem.rss_kb,
            pss_kb: mem.pss_kb,
            requests,
            output: canon,
        })
    }
    .await;

    proc.kill();
    drop(server);
    result
}

/// Aggregate one fixture × mode cell over its runs.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CellAgg {
    pub fixture: String,
    pub mode: String,
    pub runs: usize,
    pub tte_med: f64,
    pub tte_p95: f64,
    pub nav_med: f64,
    pub nav_p95: f64,
    pub cpu_med: f64,
    pub cpu_p95: f64,
    pub rss_med_kb: f64,
    pub rss_p95_kb: f64,
    pub pss_med_kb: f64,
    pub pss_p95_kb: f64,
    pub req_med: f64,
    pub req_p95: f64,
    pub bytes_med: f64,
    pub bytes_p95: f64,
    pub type_count_med: BTreeMap<String, f64>,
    pub type_bytes_med: BTreeMap<String, f64>,
}

fn med_p95(vals: &[f64]) -> (f64, f64) {
    if vals.is_empty() {
        return (0.0, 0.0);
    }
    (median_f64(vals), percentile_f64(vals, 95.0))
}

pub fn aggregate_cell(fixture: &str, mode: &str, runs: &[RunSample]) -> CellAgg {
    let ttes: Vec<f64> = runs.iter().map(|r| r.tte_ms).collect();
    let navs: Vec<f64> = runs.iter().map(|r| r.nav_ms).collect();
    let cpus: Vec<f64> = runs.iter().map(|r| r.cpu_total_ms).collect();
    let rss: Vec<f64> = runs.iter().map(|r| r.rss_kb as f64).collect();
    let pss: Vec<f64> = runs.iter().map(|r| r.pss_kb as f64).collect();
    let reqs: Vec<f64> = runs.iter().map(|r| r.req_count() as f64).collect();
    let bytes: Vec<f64> = runs.iter().map(|r| r.byte_count() as f64).collect();
    let (tte_med, tte_p95) = med_p95(&ttes);
    let (nav_med, nav_p95) = med_p95(&navs);
    let (cpu_med, cpu_p95) = med_p95(&cpus);
    let (rss_med_kb, rss_p95_kb) = med_p95(&rss);
    let (pss_med_kb, pss_p95_kb) = med_p95(&pss);
    let (req_med, req_p95) = med_p95(&reqs);
    let (bytes_med, bytes_p95) = med_p95(&bytes);

    let mut types: Vec<String> = Vec::new();
    for r in runs {
        for (k, _) in r.count_by_type() {
            if !types.contains(&k) {
                types.push(k);
            }
        }
    }
    types.sort();
    let mut type_count_med = BTreeMap::new();
    let mut type_bytes_med = BTreeMap::new();
    for t in types {
        let cs: Vec<f64> = runs
            .iter()
            .map(|r| *r.count_by_type().get(&t).unwrap_or(&0) as f64)
            .collect();
        let bs: Vec<f64> = runs
            .iter()
            .map(|r| *r.bytes_by_type().get(&t).unwrap_or(&0) as f64)
            .collect();
        type_count_med.insert(t.clone(), median_f64(&cs));
        type_bytes_med.insert(t, median_f64(&bs));
    }
    CellAgg {
        fixture: fixture.to_string(),
        mode: mode.to_string(),
        runs: runs.len(),
        tte_med,
        tte_p95,
        nav_med,
        nav_p95,
        cpu_med,
        cpu_p95,
        rss_med_kb,
        rss_p95_kb,
        pss_med_kb,
        pss_p95_kb,
        req_med,
        req_p95,
        bytes_med,
        bytes_p95,
        type_count_med,
        type_bytes_med,
    }
}

/// Exact field-level diff between two canonical extraction JSON strings.
/// Returns an empty vec when they are exactly equal.
pub fn diff_outputs(a: &str, b: &str) -> Vec<String> {
    let va: Value = match serde_json::from_str(a) {
        Ok(v) => v,
        Err(_) => return vec![format!("raw(A) != raw(B): {:?} vs {:?}", a, b)],
    };
    let vb: Value = match serde_json::from_str(b) {
        Ok(v) => v,
        Err(_) => return vec![format!("raw(A) != raw(B): {:?} vs {:?}", a, b)],
    };
    if va == vb {
        return Vec::new();
    }
    let mut out = Vec::new();
    let keys = [
        "title",
        "text",
        "text_sha",
        "text_len",
        "visible",
        "visible_sha",
        "visible_len",
        "links",
        "imgs",
        "script_ran",
    ];
    for k in keys {
        let x = va.get(k).cloned().unwrap_or(Value::Null);
        let y = vb.get(k).cloned().unwrap_or(Value::Null);
        if x != y {
            if k == "text" || k == "visible" {
                let sx = x.as_str().unwrap_or("");
                let sy = y.as_str().unwrap_or("");
                let toks_a: Vec<&str> = sx.split_whitespace().collect();
                let toks_b: Vec<&str> = sy.split_whitespace().collect();
                let only_a: Vec<&str> = toks_a.iter().copied().filter(|t| !toks_b.contains(t)).collect();
                let only_b: Vec<&str> = toks_b.iter().copied().filter(|t| !toks_a.contains(t)).collect();
                out.push(format!(
                    "{}.tokens: A-only={:?} B-only={:?} (len {} vs {})",
                    k,
                    only_a,
                    only_b,
                    sx.len(),
                    sy.len()
                ));
            } else {
                out.push(format!("{}: A={} B={}", k, x, y));
            }
        }
    }
    // hidden map per id
    if let (Some(ha), Some(hb)) = (va.get("hidden"), vb.get("hidden")) {
        for id in ["h-inline", "h-vis", "h-attr", "h-class", "h-visible"] {
            let x = ha.get(id).cloned().unwrap_or(Value::Null);
            let y = hb.get(id).cloned().unwrap_or(Value::Null);
            if x != y {
                out.push(format!("hidden.{}: A={} B={}", id, x, y));
            }
        }
    }
    if out.is_empty() {
        out.push("canonical JSON differs".to_string());
    }
    out
}

/// Hidden-element correctness verdict derived from one extraction output.
/// Checks that the four hidden mechanisms are hidden AND excluded from the
/// extracted visible text, and that the visible control is included.
pub fn hidden_check(fixture: &str, output: &str) -> (bool, Vec<String>) {
    let v: Value = match serde_json::from_str(output) {
        Ok(v) => v,
        Err(e) => return (false, vec![format!("unparseable output: {}", e)]),
    };
    let text = v.get("text").and_then(Value::as_str).unwrap_or("");
    let visible = v.get("visible").and_then(Value::as_str).unwrap_or("");
    let mut problems = Vec::new();
    if fixture == "ssr" {
        let hidden = match v.get("hidden") {
            Some(h) => h,
            None => return (false, vec!["no hidden map".to_string()]),
        };
        let expect = [
            ("h-inline", "display", "none", "HIDDEN_INLINE_TOKEN"),
            ("h-vis", "visibility", "hidden", "HIDDEN_VIS_TOKEN"),
            ("h-attr", "hiddenAttr", "true", "HIDDEN_ATTR_TOKEN"),
            ("h-class", "display", "none", "HIDDEN_CLASS_TOKEN"),
        ];
        for (id, field, want, token) in expect {
            let Some(info) = hidden.get(id) else {
                problems.push(format!("{}: missing", id));
                continue;
            };
            if info.is_null() {
                problems.push(format!("{}: element absent", id));
                continue;
            }
            let got = match field {
                "display" => info.get("display").and_then(Value::as_str).unwrap_or("").to_string(),
                "visibility" => info.get("visibility").and_then(Value::as_str).unwrap_or("").to_string(),
                "hiddenAttr" => info.get("hiddenAttr").and_then(Value::as_bool).unwrap_or(false).to_string(),
                _ => String::new(),
            };
            if got != want {
                problems.push(format!("{}: {}={} want {}", id, field, got, want));
            }
            let in_vis = info.get("inVisible").and_then(Value::as_bool).unwrap_or(true);
            if in_vis {
                problems.push(format!("{}: {} leaked into visible text", id, token));
            }
            if !text.contains(token) {
                problems.push(format!("{}: token missing from raw text", id));
            }
        }
        let Some(vis) = hidden.get("h-visible") else {
            problems.push("h-visible: missing".to_string());
            return (false, problems);
        };
        if vis.is_null() {
            problems.push("h-visible: element absent".to_string());
        } else if !vis.get("inVisible").and_then(Value::as_bool).unwrap_or(false) {
            problems.push("h-visible: VISIBLE_TOKEN not in visible text".to_string());
        }
    } else if fixture == "spa" {
        // Class-based hidden element built by the SPA script (CSS in spa.css).
        if text.contains("SPA_HIDDEN_TOKEN") {
            if visible.contains("SPA_HIDDEN_TOKEN") {
                problems.push("spa .spa-hidden token leaked into visible text".to_string());
            }
        } else {
            problems.push("spa hidden token missing from raw text".to_string());
        }
    }
    (problems.is_empty(), problems)
}

/// A compact request-table row rendered by the main binary.
pub fn render_request_table(cells: &[CellAgg]) -> String {
    let mut s = String::new();
    s.push_str("| fixture | mode | req med/p95 | bytes med/p95 | by-type (med count / med bytes) |\n");
    s.push_str("|---|---|---:|---:|---|\n");
    for c in cells {
        let mut parts = Vec::new();
        for (t, cnt) in &c.type_count_med {
            let b = c.type_bytes_med.get(t).copied().unwrap_or(0.0);
            if *cnt > 0.0 || b > 0.0 {
                parts.push(format!("{} {} / {}", t, *cnt as u64, b as u64));
            }
        }
        s.push_str(&format!(
            "| {} | {} | {:.1}/{:.1} | {:.0}/{:.0} | {} |\n",
            c.fixture,
            c.mode,
            c.req_med,
            c.req_p95,
            c.bytes_med,
            c.bytes_p95,
            if parts.is_empty() { "—".to_string() } else { parts.join("; ") }
        ));
    }
    s
}

pub fn render_latency_table(cells: &[CellAgg]) -> String {
    let mut s = String::new();
    s.push_str("| fixture | mode | TTE ms med/p95 | nav ms med/p95 | CPU ms med/p95 | RSS MB med/p95 | PSS MB med/p95 |\n");
    s.push_str("|---|---|---:|---:|---:|---:|---:|\n");
    for c in cells {
        s.push_str(&format!(
            "| {} | {} | {:.1}/{:.1} | {:.1}/{:.1} | {:.1}/{:.1} | {:.1}/{:.1} | {:.1}/{:.1} |\n",
            c.fixture,
            c.mode,
            c.tte_med,
            c.tte_p95,
            c.nav_med,
            c.nav_p95,
            c.cpu_med,
            c.cpu_p95,
            c.rss_med_kb / 1024.0,
            c.rss_p95_kb / 1024.0,
            c.pss_med_kb / 1024.0,
            c.pss_p95_kb / 1024.0
        ));
    }
    s
}

/// Convenience helper for the report JSON doc.
pub fn summary_json(
    fixture: &str,
    mode: &str,
    runs: &[RunSample],
    diffs: &[String],
    hidden_ok: bool,
    hidden_problems: &[String],
) -> Value {
    json!({
        "fixture": fixture,
        "mode": mode,
        "runs": runs.len(),
        "diff_vs_mode_C": diffs,
        "hidden_ok": hidden_ok,
        "hidden_problems": hidden_problems,
    })
}

/// Best-effort cleanup of the fixture directory when tests need one.
pub fn fixture_dir_default() -> PathBuf {
    PathBuf::from("/tmp/opencode/w405a-fixtures")
}

/// Ensure a directory exists (used by tests / CLI).
pub fn ensure_dir(p: &Path) -> Result<()> {
    fs::create_dir_all(p).with_context(|| format!("create_dir_all {}", p.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_type_buckets() {
        assert_eq!(classify_type("/x/index.html"), "Document");
        assert_eq!(classify_type("/assets/site.css?x=1"), "Stylesheet");
        assert_eq!(classify_type("/assets/app.js"), "Script");
        assert_eq!(classify_type("/assets/pic1.png"), "Image");
        assert_eq!(classify_type("/assets/pic2.svg"), "Image");
        assert_eq!(classify_type("/assets/font.woff2"), "Font");
        assert_eq!(classify_type("/assets/clip.mp4"), "Media");
        assert_eq!(classify_type("/api/data.json"), "Other");
    }

    #[test]
    fn mode_envs_are_exact() {
        let (e, u) = Mode::Extraction.env();
        assert_eq!(e, vec![("KYVELIX_EXTRACTION_MODE", "1")]);
        assert_eq!(u, vec!["KYVELIX_BLOCK_VISUAL_RESOURCES"]);
        let (e, u) = Mode::ExtractionBlockVisual.env();
        assert_eq!(
            e,
            vec![
                ("KYVELIX_EXTRACTION_MODE", "1"),
                ("KYVELIX_BLOCK_VISUAL_RESOURCES", "1")
            ]
        );
        assert!(u.is_empty());
        let (e, u) = Mode::FullCompat.env();
        assert!(e.is_empty());
        assert_eq!(
            u,
            vec!["KYVELIX_EXTRACTION_MODE", "KYVELIX_BLOCK_VISUAL_RESOURCES"]
        );
    }

    #[test]
    fn diff_outputs_equal_and_field_diff() {
        let a = r#"{"title":"T","text":"a b","visible":"a b","text_sha":"x","hidden":{"h-class":{"display":"none","inVisible":false}}}"#;
        assert!(diff_outputs(a, a).is_empty());
        let b = r#"{"title":"T","text":"a b HIDDEN","visible":"a b HIDDEN","text_sha":"y","hidden":{"h-class":{"display":"block","inVisible":true}}}"#;
        let d = diff_outputs(a, b);
        assert!(d.iter().any(|s| s.contains("text.tokens") && s.contains("HIDDEN")));
        assert!(d.iter().any(|s| s.contains("hidden.h-class")));
    }

    #[test]
    fn hidden_check_ssr_pass_and_class_fail() {
        let ok = r#"{
          "text":"SSR-CONTENT-MARKER HIDDEN_INLINE_TOKEN HIDDEN_VIS_TOKEN HIDDEN_ATTR_TOKEN HIDDEN_CLASS_TOKEN VISIBLE_TOKEN",
          "visible":"SSR-CONTENT-MARKER VISIBLE_TOKEN",
          "hidden":{
            "h-inline":{"display":"none","visibility":"visible","hiddenAttr":false,"inVisible":false},
            "h-vis":{"display":"block","visibility":"hidden","hiddenAttr":false,"inVisible":false},
            "h-attr":{"display":"block","visibility":"visible","hiddenAttr":true,"inVisible":false},
            "h-class":{"display":"none","visibility":"visible","hiddenAttr":false,"inVisible":false},
            "h-visible":{"display":"block","visibility":"visible","hiddenAttr":false,"inVisible":true}
          }
        }"#;
        let (pass, probs) = hidden_check("ssr", ok);
        assert!(pass, "{:?}", probs);
        let bad = ok
            .replace(
                "\"h-class\":{\"display\":\"none\",\"visibility\":\"visible\",\"hiddenAttr\":false,\"inVisible\":false}",
                "\"h-class\":{\"display\":\"block\",\"visibility\":\"visible\",\"hiddenAttr\":false,\"inVisible\":true}",
            )
            .replace(
                "\"visible\":\"SSR-CONTENT-MARKER VISIBLE_TOKEN\"",
                "\"visible\":\"SSR-CONTENT-MARKER HIDDEN_CLASS_TOKEN VISIBLE_TOKEN\"",
            );
        let (pass, probs) = hidden_check("ssr", &bad);
        assert!(!pass);
        assert!(probs.iter().any(|p| p.contains("h-class")));
    }

    #[test]
    fn hidden_check_spa_class_token() {
        let good = r#"{"text":"SPA_HIDDEN_TOKEN ok","visible":"ok"}"#;
        assert!(hidden_check("spa", good).0);
        let bad = r#"{"text":"SPA_HIDDEN_TOKEN ok","visible":"SPA_HIDDEN_TOKEN ok"}"#;
        assert!(!hidden_check("spa", bad).0);
    }

    #[test]
    fn aggregate_cell_med_p95_and_types() {
        let mk = |tte: f64, reqs: Vec<ReqRec>| RunSample {
            fixture: "f".into(),
            mode: "A".into(),
            run: 0,
            boot_ms: 1.0,
            nav_ms: 2.0,
            dcl_ms: 1.0,
            load_ms: 0.0,
            tte_ms: tte,
            extraction_found: true,
            extraction_checks: 1,
            cpu_total_ms: 10.0,
            cpu_nav_ms: 5.0,
            rss_kb: 1024,
            pss_kb: 512,
            requests: reqs,
            output: "{}".into(),
        };
        let r1 = mk(10.0, vec![ReqRec { path: "/a.css".into(), bytes: 100, rtype: "Stylesheet".into() }]);
        let r2 = mk(20.0, vec![
            ReqRec { path: "/a.css".into(), bytes: 100, rtype: "Stylesheet".into() },
            ReqRec { path: "/b.js".into(), bytes: 50, rtype: "Script".into() },
        ]);
        let agg = aggregate_cell("f", "A", &[r1, r2]);
        assert_eq!(agg.runs, 2);
        assert!((agg.tte_med - 15.0).abs() < 1e-9);
        assert!((agg.tte_p95 - 19.5).abs() < 1e-9);
        assert!((agg.req_med - 1.5).abs() < 1e-9);
        assert_eq!(agg.type_count_med.get("Stylesheet"), Some(&1.0));
        assert_eq!(agg.type_count_med.get("Script"), Some(&0.5));
    }

    #[test]
    fn fixture_server_serves_and_logs() {
        let dir = std::env::temp_dir().join(format!("w405a-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("f/assets")).unwrap();
        fs::write(dir.join("f/index.html"), "<html>hi</html>").unwrap();
        fs::write(dir.join("f/assets/a.css"), "body{}").unwrap();
        let srv = FixtureServer::start(&dir.join("f")).unwrap();
        let body = ureq::get(&srv.url()).call().unwrap().into_string().unwrap();
        assert!(body.contains("hi"));
        let log = srv.snapshot();
        assert_eq!(log.len(), 1);
        assert_eq!(log[0].path, "/index.html");
        assert_eq!(srv.port > 0, true);
        drop(srv);
        let _ = fs::remove_dir_all(&dir);
    }
}
