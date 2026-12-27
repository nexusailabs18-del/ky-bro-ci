//! KYVELIX-WKA15: artifact-runnable W434 extraction-resource-policy gate.
//!
//! # Why this exists
//!
//! The W434 policy ("0 violations": no image/media/font wire requests and no
//! eager external stylesheet in extraction mode) used to live **only** in the
//! `kyvelix-w434` testkit binary, which is not one of the six shipped release
//! bins. Every published "W434 0 violations" claim therefore needed a source
//! build, contradicting the artifact-only release rule.
//!
//! This module moves the *verdict* into `kyvelix-gate-runner` as the `w434`
//! (alias `policy`) subcommand: it embeds its own fixture pages, drives the
//! **shipped engine** over CDP and reuses the exact [`crate::w434`] policy
//! predicates, so the claim can be re-derived from a release artifact.
//!
//! # Arms (the verdict is the whole set, not one number)
//!
//! | arm | page | engine config | gate |
//! |---|---|---|---|
//! | `clean/extraction` | inline CSS + inline (data:) image/font | `KYVELIX_EXTRACTION_MODE=1` | 0 image/media/font requests |
//! | `visual/extraction` | external CSS + 4 images + font + video | `KYVELIX_EXTRACTION_MODE=1` | 0 image/media/font requests (W434 claim) |
//! | `visual/extraction+block` | same page | `… + KYVELIX_BLOCK_VISUAL_RESOURCES=1` (W442A F1/F2) | 0 visual requests of **any** type |
//! | `visual/render` | same page | full render (no extraction) | **negative control**: the server *must* observe ≥2 visual classes incl. `Image` + `Stylesheet` |
//!
//! The negative control is what separates "the gate measured the engine" from
//! "the gate prints 0 because its server never sees anything".
//!
//! Exit codes: 0 = every gated arm passed, 1 = a gated arm failed,
//! 2 = setup error (bad args, missing engine, busy port).

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde_json::json;

use crate::harness::{CdpClient, EngineProcess};
use crate::verify::{resolve_engine_meta, VerifyConfig};
use crate::w434::{check_policy, eager_stylesheets, rollup, ResourcePolicy, TypeRoll, TimedReq};

/// Default CDP port for the policy gate (distinct from `verify`'s 10780 so a
/// concurrent review run cannot collide).
pub const DEFAULT_POLICY_PORT: u16 = 10775;
/// Default per-arm navigation budget.
pub const DEFAULT_POLICY_TIMEOUT_MS: u64 = 30_000;
/// Parse-attribution ceiling used by the policy rows. Far below the W425A
/// 71.5 s cliff, far above a loaded-host light page, so it only fires on the
/// regression it was written for.
pub const POLICY_MAX_PARSE_MS: f64 = 10_000.0;
/// Marker that must appear in the extracted body text of every arm.
pub const CLEAN_MARKER: &str = "WKA15-CLEAN-MARKER";
pub const VISUAL_MARKER: &str = "WKA15-VISUAL-MARKER";

// ===========================================================================
// Embedded corpus (served from the gate-runner binary itself)
// ===========================================================================

/// Inline-only page: CSS, image and font are all `data:` URIs, so an
/// extraction-mode run must produce **zero** subresource requests.
pub const CLEAN_HTML: &str = r##"<!doctype html>
<html><head><meta charset="utf-8"><title>wka15 clean</title>
<style>
@font-face { font-family: GateInline; src: url("data:font/woff2;base64,d09GMgABAAAAAAAgAA0AAAAA") format("woff2"); }
body { margin: 0; font-family: GateInline, sans-serif; color: #123456; }
.gate-hidden { display: none; }
#box { width: 8px; height: 8px; background: #abcdef; }
</style>
</head><body>
<div id="box">WKA15-CLEAN-MARKER</div>
<img alt="" src="data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAACklEQVR4nGMAAQAABQABDQottAAAAABJRU5ErkJggg==">
<p class="gate-hidden">inline-hidden-token</p>
<script>window.__wka15Clean = 1; window.__wka15Ready = 1;</script>
</body></html>
"##;

/// External-resource page: an external stylesheet (which also pulls a font)
/// plus four images and a video. Exactly the shape the W434 policy forbids in
/// extraction mode and the negative control needs in render mode.
pub const VISUAL_HTML: &str = r##"<!doctype html>
<html><head><meta charset="utf-8"><title>wka15 visual</title>
<link rel="stylesheet" href="/gate.css">
</head><body>
<h1>WKA15-VISUAL-MARKER</h1>
<div class="gate-font">font probe text</div>
<img src="/gate-1.png" alt="one">
<img src="/gate-2.png" alt="two">
<img src="/gate-3.png" alt="three">
<img src="/gate-4.png" alt="four">
<video src="/gate.mp4" preload="auto" muted></video>
<p class="gate-hidden">external-hidden-token</p>
<script>window.__wka15Visual = 1; window.__wka15Ready = 1;</script>
</body></html>
"##;

pub const GATE_CSS: &str = r##"@font-face { font-family: GateFont; src: url("/gate.woff2") format("woff2"); }
body { margin: 0; font-family: GateFont, sans-serif; }
.gate-font { font-size: 24px; }
.gate-hidden { display: none; }
"##;

/// 1x1 transparent PNG (67 bytes) — a real decodable image.
const PNG_1X1: &[u8] = &[
    0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44,
    0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f,
    0x15, 0xc4, 0x89, 0x00, 0x00, 0x00, 0x0a, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0x00,
    0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0d, 0x0a, 0x2d, 0xb4, 0x00, 0x00, 0x00, 0x00, 0x49,
    0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
];

/// Minimal WOFF2-shaped blob (the request is what is measured, not the glyphs).
const FONT_BYTES: &[u8] =
    b"wOF2\x00\x01\x00\x00\x00\x00\x00\x20\x00\x01\x00\x00\x00\x00\x00\x00wka15-fake-font";

/// Minimal ISO-BMFF header (ftyp) — enough for a media fetch.
const MEDIA_BYTES: &[u8] = b"\x00\x00\x00\x18ftypmp42\x00\x00\x00\x00mp42isom\x00\x00\x00\x08free";

/// Route table for the embedded corpus: `path -> (content-type, body)`.
pub fn route(path: &str) -> Option<(&'static str, &'static [u8])> {
    let (ctype, body): (&'static str, &'static [u8]) = match path {
        "/" | "/clean.html" => ("text/html; charset=utf-8", CLEAN_HTML.as_bytes()),
        "/visual.html" => ("text/html; charset=utf-8", VISUAL_HTML.as_bytes()),
        "/gate.css" => ("text/css; charset=utf-8", GATE_CSS.as_bytes()),
        "/gate-1.png" | "/gate-2.png" | "/gate-3.png" | "/gate-4.png" => ("image/png", PNG_1X1),
        "/gate.woff2" => ("font/woff2", FONT_BYTES),
        "/gate.mp4" => ("video/mp4", MEDIA_BYTES),
        _ => return None,
    };
    Some((ctype, body))
}

/// In-process loopback fixture server with an exact per-request log
/// ([`TimedReq`] from the W434 harness, so the policy predicates apply
/// unchanged).
pub struct PolicyServer {
    pub port: u16,
    start: Instant,
    log: Arc<Mutex<Vec<TimedReq>>>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl PolicyServer {
    pub fn start() -> Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", 0))
            .context("bind the WKA15 policy fixture server")?;
        listener.set_nonblocking(true)?;
        let port = listener.local_addr()?.port();
        let start = Instant::now();
        let log: Arc<Mutex<Vec<TimedReq>>> = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let log_t = Arc::clone(&log);
        let stop_t = Arc::clone(&stop);
        let handle = std::thread::spawn(move || {
            while !stop_t.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let log = Arc::clone(&log_t);
                        std::thread::spawn(move || serve_conn(stream, &log, start));
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    Err(_) => break,
                }
            }
        });
        Ok(Self { port, start, log, stop, handle: Some(handle) })
    }

    pub fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{}", self.port, path)
    }

    pub fn reset(&self) {
        self.log.lock().unwrap().clear();
    }

    pub fn snapshot(&self) -> Vec<TimedReq> {
        self.log.lock().unwrap().clone()
    }

    /// Milliseconds since the server started (the parse-window reference).
    pub fn elapsed_ms(&self) -> f64 {
        self.start.elapsed().as_secs_f64() * 1000.0
    }
}

impl Drop for PolicyServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn serve_conn(mut stream: TcpStream, log: &Arc<Mutex<Vec<TimedReq>>>, start: Instant) {
    let _ = stream.set_read_timeout(Some(Duration::from_millis(2000)));
    let mut buf = [0u8; 4096];
    let mut req: Vec<u8> = Vec::new();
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
    let t_recv_us = start.elapsed().as_micros() as u64;
    let text = String::from_utf8_lossy(&req);
    let first = text.lines().next().unwrap_or("");
    let mut parts = first.split_whitespace();
    let method = parts.next().unwrap_or("GET");
    let target = parts.next().unwrap_or("/");
    let path = target.split('#').next().unwrap_or(target);
    let path = path.split('?').next().unwrap_or(path);
    let path = if path.is_empty() { "/" } else { path };

    let (status, ctype, body): (&str, &str, &[u8]) = match route(path) {
        Some((c, b)) => ("200 OK", c, b),
        None => ("404 Not Found", "text/plain", b"not found"),
    };
    let rtype = if status.starts_with("200") {
        crate::replay::classify_type(path).to_string()
    } else {
        "Other".to_string()
    };
    let head = format!(
        "HTTP/1.1 {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        status,
        ctype,
        body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    if method != "HEAD" {
        let _ = stream.write_all(body);
    }
    let _ = stream.flush();
    let t_done_us = start.elapsed().as_micros() as u64;
    // The favicon is browser chrome, not page policy.
    if !path.ends_with("/favicon.ico") {
        log.lock().unwrap().push(TimedReq {
            path: path.to_string(),
            rtype,
            bytes: body.len() as u64,
            t_recv_us,
            t_done_us,
            extra_delay_us: 0,
        });
    }
}

// ===========================================================================
// Arms
// ===========================================================================

/// Engine configuration for one arm.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArmMode {
    /// `KYVELIX_EXTRACTION_MODE=1` (the published scraping config).
    Extraction,
    /// `KYVELIX_EXTRACTION_MODE=1` + `KYVELIX_BLOCK_VISUAL_RESOURCES=1`
    /// (the W442A F1/F2 resource gate the "0 violations" claims quote).
    ExtractionBlock,
    /// Full render: the negative control.
    Render,
}

impl ArmMode {
    pub fn key(self) -> &'static str {
        match self {
            ArmMode::Extraction => "extraction",
            ArmMode::ExtractionBlock => "extraction+block",
            ArmMode::Render => "render",
        }
    }

    /// `(envs, unset)` for the engine child.
    pub fn env(self) -> (Vec<(&'static str, &'static str)>, Vec<&'static str>) {
        match self {
            ArmMode::Extraction => (
                vec![
                    ("KYVELIX_EXTRACTION_MODE", "1"),
                    ("KYVELIX_NAV_DEADLINE_MS", "20000"),
                    ("KYVELIX_PERF_TIMING", "1"),
                ],
                vec!["KYVELIX_BLOCK_VISUAL_RESOURCES", "KYVELIX_EXTRACTION_JSC"],
            ),
            ArmMode::ExtractionBlock => (
                vec![
                    ("KYVELIX_EXTRACTION_MODE", "1"),
                    ("KYVELIX_BLOCK_VISUAL_RESOURCES", "1"),
                    ("KYVELIX_NAV_DEADLINE_MS", "20000"),
                    ("KYVELIX_PERF_TIMING", "1"),
                ],
                vec!["KYVELIX_EXTRACTION_JSC"],
            ),
            ArmMode::Render => (
                vec![("KYVELIX_PERF_TIMING", "1")],
                vec![
                    "KYVELIX_EXTRACTION_MODE",
                    "KYVELIX_BLOCK_VISUAL_RESOURCES",
                    "KYVELIX_EXTRACTION_JSC",
                ],
            ),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GateRule {
    /// Strict W434 policy: zero requests of every visual type.
    StrictZeroVisual,
    /// Extraction-mode claim: zero image/media/font (a stylesheet fetched for
    /// the CSS-driven visibility walk is the sanctioned lazy escalation).
    NoMediaVisual,
    /// Negative control: the server must observe these classes.
    MustDetect(&'static [&'static str]),
}

#[derive(Debug, Clone, Copy)]
pub struct ArmSpec {
    pub name: &'static str,
    pub page: &'static str,
    pub marker: &'static str,
    pub mode: ArmMode,
    pub gated: bool,
    rule: GateRule,
}

/// The fixed arm set (order is the report order).
pub const ARMS: [ArmSpec; 4] = [
    ArmSpec {
        name: "clean/extraction",
        page: "/clean.html",
        marker: CLEAN_MARKER,
        mode: ArmMode::Extraction,
        gated: true,
        rule: GateRule::StrictZeroVisual,
    },
    ArmSpec {
        name: "visual/extraction",
        page: "/visual.html",
        marker: VISUAL_MARKER,
        mode: ArmMode::Extraction,
        gated: true,
        rule: GateRule::NoMediaVisual,
    },
    ArmSpec {
        name: "visual/extraction+block",
        page: "/visual.html",
        marker: VISUAL_MARKER,
        mode: ArmMode::ExtractionBlock,
        gated: true,
        rule: GateRule::StrictZeroVisual,
    },
    ArmSpec {
        name: "visual/render",
        page: "/visual.html",
        marker: VISUAL_MARKER,
        mode: ArmMode::Render,
        gated: true,
        rule: GateRule::MustDetect(&["Image", "Stylesheet"]),
    },
];

/// Visual request classes the policy cares about.
pub const VISUAL_TYPES: [&str; 4] = ["Image", "Stylesheet", "Font", "Media"];

/// Which visual classes the server observed (sorted, in [`VISUAL_TYPES`] order).
pub fn detected_classes(reqs: &[TimedReq]) -> Vec<&'static str> {
    let roll = rollup(reqs);
    VISUAL_TYPES
        .iter()
        .copied()
        .filter(|t| roll.get(*t).map(|r| r.count).unwrap_or(0) > 0)
        .collect()
}

/// Counts per visual type for one run.
pub fn visual_counts(reqs: &[TimedReq]) -> BTreeMap<&'static str, u64> {
    let roll = rollup(reqs);
    VISUAL_TYPES
        .iter()
        .map(|t| (*t, roll.get(*t).map(|r: &TypeRoll| r.count).unwrap_or(0)))
        .collect()
}

/// One arm's measured result.
#[derive(Debug, Clone)]
pub struct ArmResult {
    pub name: String,
    pub mode: String,
    pub gated: bool,
    pub timed_out: bool,
    pub marker_found: bool,
    pub ready_ms: f64,
    pub reqs: Vec<TimedReq>,
    /// Strict W434 violations (always computed and printed as evidence).
    pub violations_strict: Vec<String>,
    /// Violations under the arm's gate rule.
    pub violations: Vec<String>,
    pub eager_css: usize,
    pub detected: Vec<&'static str>,
    pub passed: bool,
    pub note: String,
}

impl ArmResult {
    /// Per-type count/bytes row for the table.
    pub fn type_cells(&self) -> BTreeMap<String, (u64, u64)> {
        rollup(&self.reqs)
            .into_iter()
            .map(|(k, r)| (k, (r.count, r.bytes)))
            .collect()
    }
}

fn strict_policy() -> ResourcePolicy {
    ResourcePolicy {
        max_image: 0,
        max_media: 0,
        max_font: 0,
        visibility_queried: false,
        max_stylesheet_no_visibility: 0,
        max_parse_ms: POLICY_MAX_PARSE_MS,
    }
}

fn relaxed_policy() -> ResourcePolicy {
    // Extraction mode performs the CSS-driven hidden-text filter, which is the
    // sanctioned visibility escalation — stylesheets are therefore allowed,
    // visual bytes are not.
    ResourcePolicy {
        visibility_queried: true,
        ..strict_policy()
    }
}

/// Apply an arm's rule to one measured run. Pure (unit-tested).
pub fn evaluate_arm(
    spec: &ArmSpec,
    reqs: &[TimedReq],
    ready_ms: f64,
    timed_out: bool,
    marker_found: bool,
) -> (Vec<String>, Vec<String>, bool, String) {
    let strict = strict_policy();
    let violations_strict = check_policy(spec.name, reqs, ready_ms, timed_out, &strict);
    let counts = visual_counts(reqs);
    match spec.rule {
        GateRule::StrictZeroVisual => (
            violations_strict.clone(),
            violations_strict.clone(),
            violations_strict.is_empty(),
            String::new(),
        ),
        GateRule::NoMediaVisual => {
            let violations = check_policy(spec.name, reqs, ready_ms, timed_out, &relaxed_policy());
            let css = *counts.get("Stylesheet").unwrap_or(&0);
            let note = format!(
                "stylesheet {} (allowed: CSS visibility walk), image {} media {} font {}",
                css,
                counts.get("Image").unwrap_or(&0),
                counts.get("Media").unwrap_or(&0),
                counts.get("Font").unwrap_or(&0)
            );
            let ok = violations.is_empty() && marker_found;
            (violations_strict, violations, ok, note)
        }
        GateRule::MustDetect(required) => {
            let mut missed: Vec<&str> = Vec::new();
            for t in required.iter().copied() {
                let n = counts.get(t).copied().unwrap_or(0);
                if n == 0 {
                    missed.push(t);
                }
            }
            let detected = detected_classes(reqs);
            let mut violations = Vec::new();
            if !missed.is_empty() {
                violations.push(format!(
                    "{}: negative control did not observe {:?} (detected {:?}) — the gate cannot prove detection",
                    spec.name, missed, detected
                ));
            }
            if marker_found && !timed_out {
                // The render arm must also exercise the strict policy: it is
                // the proof that strict-policy violations are detectable.
                if violations_strict.is_empty() {
                    violations.push(format!(
                        "{}: render arm produced zero strict-policy violations — detection unproven",
                        spec.name
                    ));
                }
            }
            let ok = violations.is_empty();
            let note = format!("detected {:?}", detected);
            (violations_strict, violations, ok, note)
        }
    }
}

// ===========================================================================
// Driving the engine
// ===========================================================================

#[derive(Debug, Clone)]
pub struct PolicyConfig {
    pub engine_bin: Option<PathBuf>,
    pub artifact_dir: Option<PathBuf>,
    pub port: u16,
    pub js_backend: Option<String>,
    pub timeout: Duration,
    pub json_out: Option<String>,
    pub quiet: bool,
    pub render_control: bool,
}

impl Default for PolicyConfig {
    fn default() -> Self {
        Self {
            engine_bin: None,
            artifact_dir: None,
            port: DEFAULT_POLICY_PORT,
            js_backend: Some("quickjs".to_string()),
            timeout: Duration::from_millis(DEFAULT_POLICY_TIMEOUT_MS),
            json_out: Some("kyvelix-w434-policy.json".to_string()),
            quiet: false,
            render_control: true,
        }
    }
}

pub const POLICY_USAGE: &str = "\
kyvelix-gate-runner w434 — extraction-resource-policy gate (W434/W442A), artifact-runnable

  --artifact DIR       release artifact directory containing the engine bin
                       (default engine: DIR/kyvelix; reads source-commit.txt +
                       kyvelix.sha256 for provenance)
  --engine-bin PATH    engine binary (overrides --artifact and WPT_ENGINE_BIN)
  --port P             CDP port for the first arm; later arms use P+1… (default 10775)
  --js-backend KIND    engine --js-backend (default quickjs; \"\" = engine default)
  --timeout-ms N       per-arm navigation budget (default 30000)
  --json PATH          JSON report (PATH `-` prints JSON instead of the table)
  --quiet              suppress per-arm progress lines
  --no-render-control  skip the render negative control (not recommended: the
                       gate then cannot prove it detects violations)

Arms and rules:
  clean/extraction            inline-only page, extraction        strict: 0 visual requests
  visual/extraction           external CSS/img/font/video,        no image/media/font
                              extraction (published config)
  visual/extraction+block     same page + KYVELIX_BLOCK_VISUAL_RESOURCES=1
                                                             strict: 0 visual requests
  visual/render               same page, full render             must DETECT Image+Stylesheet

Exit codes: 0 = every gated arm passed, 1 = a gate failed, 2 = setup error.";

fn take<'a>(args: &'a [String], i: &mut usize, what: &str) -> Result<&'a str> {
    *i += 1;
    args.get(*i)
        .map(|s| s.as_str())
        .with_context(|| format!("{} needs a value", what))
}

/// Parse the args AFTER the `w434`/`policy` subcommand.
pub fn parse_policy_args(args: &[String]) -> Result<Option<PolicyConfig>> {
    let mut cfg = PolicyConfig::default();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--artifact" => cfg.artifact_dir = Some(PathBuf::from(take(args, &mut i, "--artifact")?)),
            "--engine-bin" => {
                cfg.engine_bin = Some(PathBuf::from(take(args, &mut i, "--engine-bin")?))
            }
            "--port" => {
                cfg.port = take(args, &mut i, "--port")?
                    .parse()
                    .context("--port needs a port number")?
            }
            "--js-backend" => {
                let v = take(args, &mut i, "--js-backend")?;
                cfg.js_backend = if v.is_empty() { None } else { Some(v.to_string()) };
            }
            "--timeout-ms" => {
                cfg.timeout = Duration::from_millis(
                    take(args, &mut i, "--timeout-ms")?
                        .parse()
                        .context("--timeout-ms needs milliseconds")?,
                )
            }
            "--json" => cfg.json_out = Some(take(args, &mut i, "--json")?.to_string()),
            "--quiet" => cfg.quiet = true,
            "--no-render-control" => cfg.render_control = false,
            "--help" | "-h" => {
                println!("{}", POLICY_USAGE);
                return Ok(None);
            }
            other => anyhow::bail!("unknown argument: {} ({})", other, POLICY_USAGE),
        }
        i += 1;
    }
    Ok(Some(cfg))
}

fn ensure_port_free(port: u16) -> Result<()> {
    use std::net::SocketAddr;
    let addr: SocketAddr = ([127, 0, 0, 1], port).into();
    match TcpStream::connect_timeout(&addr, Duration::from_millis(150)) {
        Ok(_) => anyhow::bail!("port {} is already in use — pick --port", port),
        Err(_) => Ok(()),
    }
}

/// Navigate one fresh target at `url` and wait until *that* document is
/// complete (the `open_target_at` contract, but returning `timed_out` instead
/// of bailing so the policy can report a nav timeout as the W425A failure).
async fn drive_page(
    cdp: &mut CdpClient,
    url: &str,
    marker: &str,
    timeout: Duration,
) -> Result<(String, String, f64, bool, bool)> {
    let target: String = cdp
        .call("Target.createTarget", json!({ "url": "about:blank" }), None)
        .await?
        .get("targetId")
        .and_then(|v| v.as_str())
        .context("Target.createTarget returned no targetId")?
        .to_string();
    let session: String = cdp
        .call(
            "Target.attachToTarget",
            json!({ "targetId": target.clone(), "flatten": true }),
            None,
        )
        .await?
        .get("sessionId")
        .and_then(|v| v.as_str())
        .context("Target.attachToTarget returned no sessionId")?
        .to_string();
    for method in ["Runtime.enable", "Page.enable"] {
        let _ = cdp.call(method, json!({}), Some(&session)).await;
    }
    let started = Instant::now();
    let nav = cdp
        .call("Page.navigate", json!({ "url": url }), Some(&session))
        .await?;
    if let Some(err) = nav.get("errorText") {
        anyhow::bail!("Page.navigate {} failed: {}", url, err);
    }
    let mut timed_out = true;
    let poll = Duration::from_millis(25);
    while started.elapsed() < timeout {
        // Two completion signals: `readyState === 'complete'` (render mode)
        // and the page's own after-parse flag (extraction mode suppresses the
        // load event's resource tail, so the flag is the reliable signal).
        let ready = cdp
            .call(
                "Runtime.evaluate",
                json!({
                    "expression": "[String(location.href), String(document.readyState), (typeof window.__wka15Ready !== 'undefined') ? String(window.__wka15Ready) : '']",
                    "returnByValue": true
                }),
                Some(&session),
            )
            .await
            .ok()
            .and_then(|v| {
                let arr = v.get("result")?.get("value")?.as_array()?.clone();
                let href = arr.first().and_then(|x| x.as_str()).unwrap_or("");
                let state = arr.get(1).and_then(|x| x.as_str()).unwrap_or("");
                let flag = arr.get(2).and_then(|x| x.as_str()).unwrap_or("");
                Some(href.starts_with(url) && (state == "complete" || flag == "1"))
            })
            .unwrap_or(false);
        if ready {
            timed_out = false;
            break;
        }
        tokio::time::sleep(poll).await;
    }
    let ready_ms = started.elapsed().as_secs_f64() * 1000.0;
    let marker_found = cdp
        .call(
            "Runtime.evaluate",
            json!({
                "expression": "document.body ? String(document.body.textContent) : ''",
                "returnByValue": true
            }),
            Some(&session),
        )
        .await
        .ok()
        .and_then(|v| v.get("result")?.get("value")?.as_str().map(|s| s.contains(marker)))
        .unwrap_or(false);
    Ok((target, session, ready_ms, timed_out, marker_found))
}

async fn run_arm(
    engine: &Path,
    server: &PolicyServer,
    spec: &ArmSpec,
    port: u16,
    js_backend: Option<&str>,
    timeout: Duration,
) -> Result<ArmResult> {
    let (envs, unset) = spec.mode.env();
    let extra: Vec<&str> = match js_backend {
        Some(k) if !k.is_empty() => vec!["--js-backend", k],
        _ => Vec::new(),
    };
    let url = server.url(spec.page);
    server.reset();
    let mut proc = EngineProcess::spawn_with_env(&engine.to_string_lossy(), port, &extra, &envs, &unset)
        .with_context(|| format!("spawning the engine for arm {}", spec.name))?;
    let result: Result<(Vec<TimedReq>, f64, bool, bool)> = async {
        let mut cdp = CdpClient::connect(&proc.ws_url).await?;
        let (_target, _session, ready_ms, timed_out, marker_found) =
            drive_page(&mut cdp, &url, spec.marker, timeout).await?;
        // Let trailing resource requests land before the snapshot.
        tokio::time::sleep(Duration::from_millis(300)).await;
        Ok((server.snapshot(), ready_ms, timed_out, marker_found))
    }
    .await;
    proc.kill();
    let (reqs, ready_ms, timed_out, marker_found) = result?;
    let eager = eager_stylesheets(&reqs, ready_ms);
    let detected = detected_classes(&reqs);
    let (violations_strict, violations, passed, note) =
        evaluate_arm(spec, &reqs, ready_ms, timed_out, marker_found);
    Ok(ArmResult {
        name: spec.name.to_string(),
        mode: spec.mode.key().to_string(),
        gated: spec.gated,
        timed_out,
        marker_found,
        ready_ms,
        reqs,
        violations_strict,
        violations,
        eager_css: eager.len(),
        detected,
        passed,
        note,
    })
}

/// One full policy run.
#[derive(Debug, Clone)]
pub struct PolicyReport {
    pub engine_path: String,
    pub engine_sha256: String,
    pub engine_size: u64,
    pub source_commit: Option<String>,
    pub js_backend: Option<String>,
    pub arms: Vec<ArmResult>,
    pub pass: bool,
}

impl PolicyReport {
    pub fn violations(&self) -> usize {
        self.arms.iter().map(|a| a.violations.len()).sum()
    }
}

pub fn policy_json(rep: &PolicyReport) -> serde_json::Value {
    json!({
        "wave": "WKA15",
        "gate": "w434-extraction-resource-policy",
        "engine": {
            "path": rep.engine_path,
            "size_bytes": rep.engine_size,
            "sha256": rep.engine_sha256,
            "source_commit": rep.source_commit,
        },
        "js_backend": rep.js_backend,
        "arms": rep.arms.iter().map(|a| json!({
            "name": a.name,
            "mode": a.mode,
            "gated": a.gated,
            "ready_ms": a.ready_ms,
            "timed_out": a.timed_out,
            "marker_found": a.marker_found,
            "eager_stylesheets": a.eager_css,
            "detected": a.detected,
            "types": a.type_cells().into_iter().map(|(k, (n, b))| (k, json!({"count": n, "bytes": b}))).collect::<BTreeMap<_, _>>(),
            "violations_strict": a.violations_strict,
            "violations": a.violations,
            "passed": a.passed,
        })).collect::<Vec<_>>(),
        "violations": rep.violations(),
        "pass": rep.pass,
    })
}

/// The human table: one row per arm + per-type counts + violations.
pub fn render_policy_table(rep: &PolicyReport) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "engine   : {} ({} B, sha256 {})\n",
        rep.engine_path,
        rep.engine_size,
        short_sha(&rep.engine_sha256)
    ));
    if let Some(c) = &rep.source_commit {
        out.push_str(&format!("commit   : {}\n", c));
    }
    out.push_str(&format!(
        "backend  : {}\n\n",
        rep.js_backend.as_deref().unwrap_or("engine default")
    ));
    out.push_str("| arm | mode | ready ms | Document | Script | Stylesheet | Image | Font | Media | violations | verdict |\n");
    out.push_str("|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---|\n");
    for a in &rep.arms {
        let t = a.type_cells();
        let cell = |k: &str| t.get(k).map(|(n, _)| *n).unwrap_or(0);
        out.push_str(&format!(
            "| {} | {} | {:.0} | {} | {} | {} | {} | {} | {} | {} | {} |\n",
            a.name,
            a.mode,
            a.ready_ms,
            cell("Document"),
            cell("Script"),
            cell("Stylesheet"),
            cell("Image"),
            cell("Font"),
            cell("Media"),
            a.violations.len(),
            if !a.gated {
                "INFO"
            } else if a.passed {
                "PASS"
            } else {
                "FAIL"
            }
        ));
    }
    out.push('\n');
    for a in &rep.arms {
        if !a.note.is_empty() {
            out.push_str(&format!("  {}: {}\n", a.name, a.note));
        }
        if a.timed_out {
            out.push_str(&format!("  {}: navigation TIMED OUT\n", a.name));
        }
        if !a.marker_found {
            out.push_str(&format!("  {}: marker {:?} not in body text\n", a.name, a.mode));
        }
        for v in &a.violations {
            out.push_str(&format!("  VIOLATION {}\n", v));
        }
        if a.violations.is_empty() && !a.violations_strict.is_empty() {
            out.push_str(&format!(
                "  note {}: {} strict-policy difference(s), permitted by the arm rule (e.g. {})\n",
                a.name,
                a.violations_strict.len(),
                a.violations_strict.first().cloned().unwrap_or_default()
            ));
        }
    }
    out
}

fn short_sha(s: &str) -> String {
    if s.len() > 16 {
        format!("{}…", &s[..16])
    } else {
        s.to_string()
    }
}

/// `kyvelix-gate-runner w434` / `policy` entry point. Returns the process exit
/// code (0 pass, 1 gate failure, 2 setup).
pub fn policy_main(args: &[String]) -> i32 {
    let cfg = match parse_policy_args(args) {
        Ok(Some(c)) => c,
        Ok(None) => return 0,
        Err(e) => {
            eprintln!("[w434] argument error: {}\n{}", e, POLICY_USAGE);
            return 2;
        }
    };
    let vc = VerifyConfig {
        engine_bin: cfg.engine_bin.clone(),
        artifact_dir: cfg.artifact_dir.clone(),
        ..Default::default()
    };
    let meta = match resolve_engine_meta(&vc) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("[w434] setup error: {:#}", e);
            return 2;
        }
    };
    if let Err(e) = ensure_port_free(cfg.port) {
        eprintln!("[w434] setup error: {:#}", e);
        return 2;
    }
    let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("[w434] failed to build the tokio runtime: {}", e);
            return 2;
        }
    };
    let report = match runtime.block_on(run_policy(&cfg, &meta)) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("[w434] runtime error: {:#}", e);
            return 2;
        }
    };
    let json_doc = policy_json(&report);
    let pretty = serde_json::to_string_pretty(&json_doc).unwrap_or_default();
    let mut json_to_stdout = false;
    match cfg.json_out.as_deref() {
        Some("-") => {
            json_to_stdout = true;
            println!("{}", pretty);
        }
        Some(path) => {
            print!("{}", render_policy_table(&report));
            match std::fs::write(path, &pretty) {
                Ok(_) => println!("\n[w434] json={}", path),
                Err(e) => eprintln!("[w434] could not write {}: {}", path, e),
            }
        }
        None => print!("{}", render_policy_table(&report)),
    }
    if json_to_stdout {
        // `--json -` is a machine-readable mode: no marker lines on stdout.
        return if report.pass { 0 } else { 1 };
    }
    println!(
        "[w434] policy violations = {} | W434A_POLICY_DONE",
        report.violations()
    );
    let verdict = if report.pass { "PASS" } else { "FAIL" };
    println!(
        "[w434] arms {} · negative control {} | W434A_GATE_{}",
        report.arms.len(),
        if cfg.render_control { "on" } else { "off" },
        verdict
    );
    if report.pass {
        0
    } else {
        1
    }
}

async fn run_policy(
    cfg: &PolicyConfig,
    meta: &crate::verify::EngineMeta,
) -> Result<PolicyReport> {
    let server = PolicyServer::start().context("starting the policy fixture server")?;
    let engine = PathBuf::from(&meta.path);
    let mut arms = Vec::new();
    let mut idx = 0u16;
    for spec in ARMS.iter() {
        if spec.mode == ArmMode::Render && !cfg.render_control {
            continue;
        }
        let port = cfg.port + idx;
        idx += 1;
        if !cfg.quiet {
            println!(
                "[w434] arm {} ({}) on port {} …",
                spec.name,
                spec.mode.key(),
                port
            );
        }
        let result = run_arm(
            &engine,
            &server,
            spec,
            port,
            cfg.js_backend.as_deref(),
            cfg.timeout,
        )
        .await;
        match result {
            Ok(r) => arms.push(r),
            Err(e) => {
                // A failed arm is a gate failure, not a setup error: report it
                // as a violation-carrying arm so the verdict is honest.
                arms.push(ArmResult {
                    name: spec.name.to_string(),
                    mode: spec.mode.key().to_string(),
                    gated: spec.gated,
                    timed_out: false,
                    marker_found: false,
                    ready_ms: 0.0,
                    reqs: Vec::new(),
                    violations_strict: Vec::new(),
                    violations: vec![format!("{}: arm failed: {:#}", spec.name, e)],
                    eager_css: 0,
                    detected: Vec::new(),
                    passed: !spec.gated,
                    note: String::new(),
                });
            }
        }
    }
    let pass = arms.iter().all(|a| !a.gated || a.passed);
    Ok(PolicyReport {
        engine_path: meta.path.clone(),
        engine_sha256: meta.sha256.clone(),
        engine_size: meta.size_bytes,
        source_commit: meta.source_commit.clone(),
        js_backend: cfg.js_backend.clone(),
        arms,
        pass,
    })
}

// ===========================================================================
// Tests (no engine required)
// ===========================================================================

#[cfg(test)]
mod tests {
    use super::*;

    fn req(path: &str, rtype: &str, bytes: u64, recv_us: u64) -> TimedReq {
        TimedReq {
            path: path.to_string(),
            rtype: rtype.to_string(),
            bytes,
            t_recv_us: recv_us,
            t_done_us: recv_us + 100,
            extra_delay_us: 0,
        }
    }

    #[test]
    fn every_route_resolves_with_a_content_type() {
        for path in [
            "/",
            "/clean.html",
            "/visual.html",
            "/gate.css",
            "/gate-1.png",
            "/gate-4.png",
            "/gate.woff2",
            "/gate.mp4",
        ] {
            let (ctype, body) = route(path).unwrap_or_else(|| panic!("route {}", path));
            assert!(ctype.contains('/'), "{} ctype {}", path, ctype);
            assert!(!body.is_empty(), "{} empty body", path);
        }
        assert!(route("/nope").is_none());
    }

    #[test]
    fn route_classification_matches_the_policy_types() {
        for (path, want) in [
            ("/gate.css", "Stylesheet"),
            ("/gate-2.png", "Image"),
            ("/gate.woff2", "Font"),
            ("/gate.mp4", "Media"),
            ("/visual.html", "Document"),
        ] {
            assert_eq!(crate::replay::classify_type(path), want, "{}", path);
        }
    }

    #[test]
    fn clean_marker_and_visual_page_carry_their_contract() {
        assert!(CLEAN_HTML.contains(CLEAN_MARKER));
        assert!(CLEAN_HTML.contains("data:image/png"));
        assert!(CLEAN_HTML.contains("data:font/woff2"));
        assert!(!CLEAN_HTML.contains("/gate.css"));
        assert!(VISUAL_HTML.contains(VISUAL_MARKER));
        assert!(VISUAL_HTML.contains("/gate.css"));
        assert_eq!(VISUAL_HTML.matches("<img").count(), 4);
        assert!(VISUAL_HTML.contains("/gate.mp4"));
        assert!(GATE_CSS.contains("@font-face"));
        assert!(GATE_CSS.contains("/gate.woff2"));
    }

    /// The negative control is only meaningful if "detected" is derived from
    /// real request records — this pins that mapping.
    #[test]
    fn detected_classes_reports_only_observed_visual_types() {
        let reqs = vec![
            req("/visual.html", "Document", 900, 1),
            req("/gate.css", "Stylesheet", 200, 2),
            req("/gate-1.png", "Image", 67, 3),
        ];
        assert_eq!(detected_classes(&reqs), vec!["Image", "Stylesheet"]);
        let counts = visual_counts(&reqs);
        assert_eq!(counts["Image"], 1);
        assert_eq!(counts["Font"], 0);
    }

    /// A clean extraction run: 0 violations, all gates pass.
    #[test]
    fn clean_extraction_arm_passes_with_no_visual_requests() {
        let spec = ARMS[0];
        let reqs = vec![req("/clean.html", "Document", 900, 1)];
        let (strict, violations, passed, _) =
            evaluate_arm(&spec, &reqs, 120.0, false, true);
        assert!(strict.is_empty(), "strict: {:?}", strict);
        assert!(violations.is_empty(), "violations: {:?}", violations);
        assert!(passed);
    }

    /// Extraction arm: an external stylesheet is sanctioned (visibility walk),
    /// an image request is a violation.
    #[test]
    fn extraction_arm_allows_css_but_flags_images() {
        let spec = ARMS[1];
        let css_only = vec![
            req("/visual.html", "Document", 900, 1),
            req("/gate.css", "Stylesheet", 200, 2),
        ];
        let (strict, violations, passed, note) =
            evaluate_arm(&spec, &css_only, 150.0, false, true);
        assert!(violations.is_empty(), "css allowed: {:?}", violations);
        assert!(!strict.is_empty(), "strict policy still reports the sheet");
        assert!(passed, "note {}", note);

        let with_img = vec![
            req("/visual.html", "Document", 900, 1),
            req("/gate.css", "Stylesheet", 200, 2),
            req("/gate-1.png", "Image", 67, 3),
        ];
        let (_, violations, passed, _) = evaluate_arm(&spec, &with_img, 150.0, false, true);
        assert!(violations.iter().any(|v| v.contains("image requests")));
        assert!(!passed);
    }

    /// The block arm is strict: any visual request fails it.
    #[test]
    fn block_arm_is_strict_zero_visual() {
        let spec = ARMS[2];
        let reqs = vec![
            req("/visual.html", "Document", 900, 1),
            req("/gate-1.png", "Image", 67, 3),
        ];
        let (_, violations, passed, _) = evaluate_arm(&spec, &reqs, 150.0, false, true);
        assert!(!violations.is_empty());
        assert!(!passed);

        let clean = vec![req("/visual.html", "Document", 900, 1)];
        let (_, violations, passed, _) = evaluate_arm(&spec, &clean, 150.0, false, true);
        assert!(violations.is_empty(), "{:?}", violations);
        assert!(passed);
    }

    /// Negative control: it must fail when the server observes nothing, and
    /// pass when it observes the required classes.
    #[test]
    fn render_arm_is_a_real_negative_control() {
        let spec = ARMS[3];
        let nothing = vec![req("/visual.html", "Document", 900, 1)];
        let (_, violations, passed, _) = evaluate_arm(&spec, &nothing, 150.0, false, true);
        assert!(violations.iter().any(|v| v.contains("did not observe")));
        assert!(!passed);

        let observed = vec![
            req("/visual.html", "Document", 900, 1),
            req("/gate.css", "Stylesheet", 200, 2),
            req("/gate-1.png", "Image", 67, 3),
            req("/gate.woff2", "Font", 60, 4),
            req("/gate.mp4", "Media", 40, 5),
        ];
        let (strict, violations, passed, note) =
            evaluate_arm(&spec, &observed, 400.0, false, true);
        assert!(violations.is_empty(), "{:?}", violations);
        assert!(passed);
        assert!(!strict.is_empty(), "render must trip the strict policy too");
        assert!(note.contains("Image"));
    }

    /// Every arm name is unique and the gated set is exactly the four arms.
    #[test]
    fn arm_set_is_fixed_and_unique() {
        assert_eq!(ARMS.len(), 4);
        let mut names: Vec<&str> = ARMS.iter().map(|a| a.name).collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), 4);
        assert!(ARMS.iter().all(|a| a.gated));
        assert_eq!(ARMS[3].mode, ArmMode::Render);
    }

    #[test]
    fn mode_env_matches_the_replay_modes() {
        let (envs, unset) = ArmMode::Extraction.env();
        assert!(envs.contains(&("KYVELIX_EXTRACTION_MODE", "1")));
        assert!(unset.contains(&"KYVELIX_BLOCK_VISUAL_RESOURCES"));
        let (envs, unset) = ArmMode::ExtractionBlock.env();
        assert!(envs.contains(&("KYVELIX_BLOCK_VISUAL_RESOURCES", "1")));
        assert!(!unset.contains(&"KYVELIX_BLOCK_VISUAL_RESOURCES"));
        let (envs, unset) = ArmMode::Render.env();
        assert!(envs.iter().all(|(k, _)| *k != "KYVELIX_EXTRACTION_MODE"));
        assert!(unset.contains(&"KYVELIX_EXTRACTION_MODE"));
    }

    #[test]
    fn report_counts_only_gated_violations() {
        let rep = PolicyReport {
            engine_path: "fake".into(),
            engine_sha256: "0".repeat(64),
            engine_size: 1,
            source_commit: None,
            js_backend: Some("quickjs".into()),
            arms: vec![ArmResult {
                name: "x".into(),
                mode: "extraction".into(),
                gated: true,
                timed_out: false,
                marker_found: true,
                ready_ms: 1.0,
                reqs: Vec::new(),
                violations_strict: Vec::new(),
                violations: vec!["v".into()],
                eager_css: 0,
                detected: Vec::new(),
                passed: false,
                note: String::new(),
            }],
            pass: false,
        };
        assert_eq!(rep.violations(), 1);
        let table = render_policy_table(&rep);
        assert!(table.contains("VIOLATION v"));
        assert!(table.contains("FAIL"));
    }

    #[test]
    fn server_serves_the_embedded_corpus_over_loopback() {
        let s = PolicyServer::start().expect("server");
        for (path, want) in [
            ("/clean.html", CLEAN_MARKER),
            ("/visual.html", VISUAL_MARKER),
            ("/gate.css", "@font-face"),
        ] {
            let body = ureq::get(&s.url(path)).call().expect("GET").into_string().expect("body");
            assert!(body.contains(want), "{} missing {}", path, want);
        }
        // The 404 path must not be recorded as a visual request.
        let _ = ureq::get(&s.url("/missing.png")).call();
        let reqs = s.snapshot();
        assert!(reqs.iter().any(|r| r.path == "/clean.html"));
        assert!(reqs.iter().any(|r| r.path == "/missing.png" && r.rtype == "Other"));
    }
}
