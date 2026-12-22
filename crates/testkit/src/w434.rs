//! KYVELIX-W434A: extraction-mode synchronous resource-loading diagnosis
//! (crates/testkit only; read-only on every other crate).
//!
//! W425A measured a parser cliff in extraction mode: ecom QuickJS TTE
//! 115.5 s → 2.86 s and large 37.1 s → 10.0 s once `<img>` is removed, with
//! 10 QuickJS timeouts. This module provides the deterministic reproduction
//! and instrumentation that pinpoints the code path and separates *network
//! stall* from *parse CPU*:
//!
//! * a loopback fixture server with **per-request timing** and an optional
//!   per-type response delay (an RTT discriminator: if parse time grows with
//!   the injected delay the stall is network-wait, not CPU);
//! * deterministic **derived fixtures** (ecom-no-img, ecom-no-css,
//!   ecom64 = a 64-`<img>` slice, large-no-img) written under `/tmp`;
//! * a parser for the engine's `[perf] parseFragment spans = {…}` line so the
//!   `sidefx` / `res_wait` / `starttok` attribution is exact;
//! * per-request-type byte/ms tables and pure analysis helpers, all unit
//!   tested without an engine.

use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};

/// Source corpus produced by W425A (deterministic saved bytes).
pub const SRC_FIXTURE_ROOT: &str = "/tmp/opencode/w425a-fixtures";
/// Derived fixtures + engine logs for this wave.
pub const W434_FIXTURE_ROOT: &str = "/tmp/opencode/w434a-fixtures";

/// One request as seen by the loopback server, with wall timing.
#[derive(Debug, Clone)]
pub struct TimedReq {
    pub path: String,
    pub rtype: String,
    pub bytes: u64,
    /// Microseconds from the server's start instant to the request head.
    pub t_recv_us: u64,
    /// Microseconds from the server's start instant to the last body byte
    /// written (or the moment the 404 body was queued).
    pub t_done_us: u64,
    /// Server-side artificial response delay applied before the body (us).
    pub extra_delay_us: u64,
}

impl TimedReq {
    pub fn recv_ms(&self) -> f64 {
        self.t_recv_us as f64 / 1000.0
    }
    pub fn done_ms(&self) -> f64 {
        self.t_done_us as f64 / 1000.0
    }
    /// Wall time the request occupied the server connection (incl. delay).
    pub fn span_ms(&self) -> f64 {
        (self.t_done_us.saturating_sub(self.t_recv_us)) as f64 / 1000.0
    }
}

/// Per-request-type delay map (destination -> response delay).
#[derive(Debug, Clone, Default)]
pub struct DelayCfg {
    pub image_ms: u64,
    pub stylesheet_ms: u64,
    pub media_ms: u64,
    pub font_ms: u64,
}

impl DelayCfg {
    pub fn for_type(&self, rtype: &str) -> u64 {
        match rtype {
            "Image" => self.image_ms,
            "Stylesheet" => self.stylesheet_ms,
            "Media" => self.media_ms,
            "Font" => self.font_ms,
            _ => 0,
        }
    }
}

/// Loopback fixture server: thread-per-connection, exact request log with
/// arrival/completion instants and a per-type response delay.
pub struct TimedServer {
    pub port: u16,
    start: Instant,
    log: Arc<Mutex<Vec<TimedReq>>>,
    stop: Arc<AtomicBool>,
    delay: Arc<Mutex<DelayCfg>>,
    handle: Option<JoinHandle<()>>,
}

impl TimedServer {
    pub fn start(dir: &Path) -> Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).context("bind")?;
        listener.set_nonblocking(true)?;
        let port = listener.local_addr()?.port();
        let start = Instant::now();
        let log: Arc<Mutex<Vec<TimedReq>>> = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let delay = Arc::new(Mutex::new(DelayCfg::default()));
        let root = dir.to_path_buf();
        let log_t = log.clone();
        let stop_t = stop.clone();
        let delay_t = delay.clone();
        let start_t = start;
        let handle = std::thread::spawn(move || {
            while !stop_t.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let root = root.clone();
                        let log = log_t.clone();
                        let delay = delay_t.clone();
                        std::thread::spawn(move || {
                            let _ = handle_conn(stream, &root, &log, &delay, start_t);
                        });
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    Err(_) => break,
                }
            }
        });
        Ok(Self { port, start, log, stop, delay, handle: Some(handle) })
    }

    pub fn url(&self) -> String {
        format!("http://127.0.0.1:{}/index.html", self.port)
    }

    pub fn set_delay(&self, d: DelayCfg) {
        *self.delay.lock().unwrap() = d;
    }

    pub fn reset(&self) {
        self.log.lock().unwrap().clear();
    }

    pub fn snapshot(&self) -> Vec<TimedReq> {
        self.log.lock().unwrap().clone()
    }

    /// Requests seen *before* `mark_us` (server-relative), used to split the
    /// parse window from the post-DCL tail.
    pub fn before(&self, mark_us: u64) -> Vec<TimedReq> {
        self.snapshot().into_iter().filter(|r| r.t_recv_us <= mark_us).collect()
    }

    pub fn start_instant(&self) -> Instant {
        self.start
    }
}

impl Drop for TimedServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn classify(path: &str) -> &'static str {
    crate::replay::classify_type(path)
}

fn content_type_for(rtype: &str, path: &str) -> &'static str {
    match rtype {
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

fn handle_conn(
    mut stream: TcpStream,
    root: &Path,
    log: &Arc<Mutex<Vec<TimedReq>>>,
    delay: &Arc<Mutex<DelayCfg>>,
    start: Instant,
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
    let t_recv_us = start.elapsed().as_micros() as u64;
    let line = String::from_utf8_lossy(&req);
    let first = line.lines().next().unwrap_or("");
    let mut parts = first.split_whitespace();
    let method = parts.next().unwrap_or("GET");
    let target = parts.next().unwrap_or("/");
    let path = target.split('#').next().unwrap_or(target);
    let path = path.split('?').next().unwrap_or(path);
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
        classify(path).to_string()
    } else {
        "Other".to_string()
    };
    let extra_delay_ms = delay.lock().unwrap().for_type(&rtype);
    if extra_delay_ms > 0 {
        std::thread::sleep(Duration::from_millis(extra_delay_ms));
    }
    let ct = content_type_for(&rtype, path);
    let head = format!(
        "HTTP/1.1 {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        status,
        ct,
        body.len()
    );
    stream.write_all(head.as_bytes())?;
    if method != "HEAD" {
        stream.write_all(&body)?;
    }
    let _ = stream.flush();
    let t_done_us = start.elapsed().as_micros() as u64;
    if !path.ends_with("/favicon.ico") {
        log.lock().unwrap().push(TimedReq {
            path: path.to_string(),
            rtype,
            bytes: body.len() as u64,
            t_recv_us,
            t_done_us,
            extra_delay_us: extra_delay_ms * 1000,
        });
    }
    Ok(())
}

// ===========================================================================
// Derived fixtures
// ===========================================================================

/// Recursively copy `src` into `dst`.
fn copy_tree(src: &Path, dst: &Path) -> Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let e = entry?;
        let p = e.path();
        let to = dst.join(e.file_name());
        if p.is_dir() {
            copy_tree(&p, &to)?;
        } else {
            fs::copy(&p, &to)?;
        }
    }
    Ok(())
}

/// Remove every `<img …>` open tag (leaves the text/other tags).
pub fn strip_img_tags(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let bytes = html.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i..].starts_with(b"<img") {
            // find the tag end
            if let Some(rel) = html[i..].find('>') {
                i += rel + 1;
                continue;
            }
        }
        out.push(bytes[i] as char);
        i += 1;
    }
    out
}

/// Remove every `<link …stylesheet…>` tag (defeat eager CSS fetch).
pub fn strip_stylesheet_links(html: &str) -> String {
    let lower = html.to_ascii_lowercase();
    let mut out = String::with_capacity(html.len());
    let bytes = html.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i..].starts_with(b"<link") {
            if let Some(rel) = html[i..].find('>') {
                let tag = &lower[i..i + rel + 1];
                if tag.contains("stylesheet") {
                    i += rel + 1;
                    continue;
                }
            }
        }
        out.push(bytes[i] as char);
        i += 1;
    }
    out
}

/// Keep only the first `n` `<img …>` tags (drop the rest).
pub fn limit_img_tags(html: &str, n: usize) -> String {
    let mut out = String::with_capacity(html.len());
    let bytes = html.as_bytes();
    let mut i = 0usize;
    let mut seen = 0usize;
    while i < bytes.len() {
        if bytes[i..].starts_with(b"<img") {
            if let Some(rel) = html[i..].find('>') {
                seen += 1;
                if seen <= n {
                    out.push_str(&html[i..i + rel + 1]);
                }
                i += rel + 1;
                continue;
            }
        }
        out.push(bytes[i] as char);
        i += 1;
    }
    out
}

/// Build the derived corpus under [`W434_FIXTURE_ROOT`] from the W425A
/// fixtures. Idempotent. Returns the prepared key list.
pub fn prepare_fixtures() -> Result<Vec<String>> {
    let src = Path::new(SRC_FIXTURE_ROOT);
    if !src.join("ecom/index.html").exists() {
        anyhow::bail!("missing W425A fixtures at {}", src.display());
    }
    let root = Path::new(W434_FIXTURE_ROOT);
    let mut keys = Vec::new();

    // ecom (verbatim), ecom_noimg, ecom_nocss, ecom64
    let ecom_src = src.join("ecom");
    let ecom_html = fs::read_to_string(ecom_src.join("index.html"))?;
    for (key, transform) in [
        ("ecom", 0usize),
        ("ecom_noimg", 1),
        ("ecom_nocss", 2),
        ("ecom64", 3),
    ] {
        let dst = root.join(key);
        copy_tree(&ecom_src, &dst)?;
        let html = match transform {
            0 => ecom_html.clone(),
            1 => strip_img_tags(&ecom_html),
            2 => strip_stylesheet_links(&ecom_html),
            _ => limit_img_tags(&ecom_html, 64),
        };
        fs::write(dst.join("index.html"), html)?;
        keys.push(key.to_string());
    }

    // large (verbatim) and large_noimg
    let large_src = src.join("large");
    let large_html = fs::read_to_string(large_src.join("index.html"))?;
    for (key, strip) in [("large", false), ("large_noimg", true)] {
        let dst = root.join(key);
        copy_tree(&large_src, &dst)?;
        let html = if strip { strip_img_tags(&large_html) } else { large_html.clone() };
        fs::write(dst.join("index.html"), html)?;
        keys.push(key.to_string());
    }
    Ok(keys)
}

// ===========================================================================
// Parse-span attribution
// ===========================================================================

/// Parse a `[perf] parseFragment spans = "{…}"` line into name→ms.
pub fn parse_spans(line: &str) -> Option<BTreeMap<String, f64>> {
    let idx = line.find("spans = ")?;
    let rest = line[idx + "spans = ".len()..].trim();
    let inner = if rest.starts_with('"') && rest.ends_with('"') && rest.len() >= 2 {
        rest[1..rest.len() - 1].replace("\\\"", "\"")
    } else {
        rest.to_string()
    };
    let v: serde_json::Value = serde_json::from_str(&inner).ok()?;
    let obj = v.as_object()?;
    let mut m = BTreeMap::new();
    for (k, val) in obj {
        if let Some(f) = val.as_f64() {
            m.insert(k.clone(), f);
        }
    }
    Some(m)
}

/// Extract the last parseFragment span map from captured perf lines.
pub fn last_spans(lines: &[String]) -> BTreeMap<String, f64> {
    for l in lines.iter().rev() {
        if l.contains("parseFragment spans = ") {
            if let Some(m) = parse_spans(l) {
                return m;
            }
        }
    }
    BTreeMap::new()
}

/// Per-request-type rollup: (count, bytes, first_recv_ms, last_done_ms, total_span_ms, delay_ms).
#[derive(Debug, Clone, Default)]
pub struct TypeRoll {
    pub count: u64,
    pub bytes: u64,
    pub first_recv_ms: f64,
    pub last_done_ms: f64,
    pub total_span_ms: f64,
    pub delay_ms: u64,
}

/// Roll requests up by type, sorted by type name.
pub fn rollup(reqs: &[TimedReq]) -> BTreeMap<String, TypeRoll> {
    let mut m: BTreeMap<String, TypeRoll> = BTreeMap::new();
    for r in reqs {
        let e = m.entry(r.rtype.clone()).or_default();
        if e.count == 0 {
            e.first_recv_ms = r.recv_ms();
            e.delay_ms = r.extra_delay_us / 1000;
        }
        e.count += 1;
        e.bytes += r.bytes;
        e.total_span_ms += r.span_ms();
        e.last_done_ms = e.last_done_ms.max(r.done_ms());
    }
    m
}

/// Render a compact per-type table row set for the report.
pub fn render_rollup(label: &str, reqs: &[TimedReq]) -> String {
    let roll = rollup(reqs);
    let mut out = format!(
        "| {} | {} | {} | {} | {:.1} | {:.1} | {} |\n",
        label,
        roll.values().map(|r| r.count).sum::<u64>(),
        roll.values().map(|r| r.bytes).sum::<u64>(),
        "",
        roll.values().map(|r| r.delay_ms).max().unwrap_or(0),
        roll.values().map(|r| r.total_span_ms).sum::<f64>(),
        roll
            .iter()
            .map(|(k, r)| format!("{}={}/{}B", k, r.count, r.bytes))
            .collect::<Vec<_>>()
            .join(";")
    );
    out.push('\n');
    out
}

// ===========================================================================
// Extraction-mode resource policy — the fix specification, as executable
// assertions over a run's request log and parse attribution.
// ===========================================================================

/// Desired extraction-mode resource policy (the W434A fix spec).
///
/// A scraping page that never queries visibility must issue **zero**
/// image/media/font requests and **zero** stylesheet requests; a stylesheet
/// may only be fetched after a visibility escalation. No large/ecom run may
/// time out. These thresholds are the acceptance criteria the harness asserts.
#[derive(Debug, Clone)]
pub struct ResourcePolicy {
    pub max_image: u64,
    pub max_media: u64,
    pub max_font: u64,
    /// True when the run actually performed a visibility/computedStyle query
    /// (which legitimately escalates deferred stylesheets).
    pub visibility_queried: bool,
    /// stylesheets permitted when no visibility query ran (should be 0).
    pub max_stylesheet_no_visibility: u64,
    /// parse wall-time ceiling (ms) that must hold to call the run non-timeout.
    pub max_parse_ms: f64,
}

impl Default for ResourcePolicy {
    fn default() -> Self {
        Self {
            max_image: 0,
            max_media: 0,
            max_font: 0,
            visibility_queried: false,
            max_stylesheet_no_visibility: 0,
            max_parse_ms: 5_000.0,
        }
    }
}

/// Every stylesheet request received at or before `parse_end_ms` was fetched
/// *during* the parse window — i.e. eagerly, defeating lazy CSS.
pub fn eager_stylesheets(reqs: &[TimedReq], parse_end_ms: f64) -> Vec<TimedReq> {
    reqs.iter()
        .filter(|r| r.rtype == "Stylesheet" && r.recv_ms() <= parse_end_ms)
        .cloned()
        .collect()
}

/// Apply the extraction resource policy to one run. Returns human-readable
/// violations (empty == the run conforms to the fix spec).
pub fn check_policy(
    label: &str,
    reqs: &[TimedReq],
    parse_total_ms: f64,
    timed_out: bool,
    policy: &ResourcePolicy,
) -> Vec<String> {
    let mut v = Vec::new();
    if timed_out {
        v.push(format!("{label}: run timed out (the W425A failure mode)"));
    }
    if parse_total_ms > policy.max_parse_ms && !timed_out {
        v.push(format!(
            "{label}: parseFragment {:.0}ms > ceiling {:.0}ms",
            parse_total_ms, policy.max_parse_ms
        ));
    }
    let roll = rollup(reqs);
    let get = |k: &str| roll.get(k).map(|r| r.count).unwrap_or(0);
    if get("Image") > policy.max_image {
        v.push(format!(
            "{label}: {} image requests > {} (visual resource loaded in extraction)",
            get("Image"),
            policy.max_image
        ));
    }
    if get("Media") > policy.max_media {
        v.push(format!("{label}: {} media requests > {}", get("Media"), policy.max_media));
    }
    if get("Font") > policy.max_font {
        v.push(format!("{label}: {} font requests > {}", get("Font"), policy.max_font));
    }
    if !policy.visibility_queried {
        let css = get("Stylesheet");
        if css > policy.max_stylesheet_no_visibility {
            v.push(format!(
                "{label}: {} stylesheet requests with no visibility query (should be lazy)",
                css
            ));
        }
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_img_removes_every_open_tag() {
        let h = "<p>hi</p><img src=\"/a.png\"><img alt=x src=\"/b.png\"><div>z</div>";
        let s = strip_img_tags(h);
        assert!(!s.contains("<img"));
        assert!(s.contains("<p>hi</p>"));
        assert!(s.contains("<div>z</div>"));
    }

    #[test]
    fn strip_stylesheet_links_keeps_other_links() {
        let h = r#"<link rel="stylesheet" href="/a.css"><link rel="icon" href="/f.ico"><img src="/x.png">"#;
        let s = strip_stylesheet_links(h);
        assert!(!s.contains("stylesheet"));
        assert!(s.contains("rel=\"icon\""));
        assert!(s.contains("<img"));
    }

    #[test]
    fn limit_img_tags_keeps_first_n() {
        let h = "<img src=1><img src=2><img src=3><img src=4>";
        let s = limit_img_tags(h, 2);
        assert_eq!(s.matches("<img").count(), 2);
        assert!(s.contains("src=\"1\"") || s.contains("src=1"));
    }

    #[test]
    fn parse_spans_handles_quoted_json() {
        let line = r#"[perf] parseFragment spans = "{\"scan\":1.5,\"sidefx\":111826.7,\"starttok\":744.3,\"total\":113468.5}""#;
        let m = parse_spans(line).expect("parses");
        assert!((m["sidefx"] - 111826.7).abs() < 1e-6);
        assert!((m["total"] - 113468.5).abs() < 1e-6);
        assert_eq!(m.len(), 4);
    }

    #[test]
    fn parse_spans_unquoted_and_missing() {
        let m = parse_spans("[perf] parseFragment spans = {\"a\":2}").unwrap();
        assert_eq!(m["a"], 2.0);
        assert!(parse_spans("no spans here").is_none());
    }

    #[test]
    fn last_spans_picks_latest() {
        let lines = vec![
            r#"[perf] parseFragment spans = "{\"total\":1}""#.to_string(),
            r#"[perf] parseFragment spans = "{\"total\":9}""#.to_string(),
        ];
        assert_eq!(last_spans(&lines)["total"], 9.0);
        assert!(last_spans(&[]).is_empty());
    }

    #[test]
    fn rollup_groups_and_orders() {
        let mk = |p: &str, t: &str, b: u64, r: u64, d: u64| TimedReq {
            path: p.into(),
            rtype: t.into(),
            bytes: b,
            t_recv_us: r,
            t_done_us: d,
            extra_delay_us: 0,
        };
        let reqs = vec![
            mk("/index.html", "Document", 100, 0, 500),
            mk("/a.png", "Image", 10, 1000, 1500),
            mk("/b.png", "Image", 20, 2000, 2600),
        ];
        let r = rollup(&reqs);
        assert_eq!(r["Image"].count, 2);
        assert_eq!(r["Image"].bytes, 30);
        assert!((r["Image"].first_recv_ms - 1.0).abs() < 1e-9);
        assert!((r["Image"].last_done_ms - 2.6).abs() < 1e-9);
        let rendered = render_rollup("x", &reqs);
        assert!(rendered.contains("Image=2/30B"));
    }

    #[test]
    fn delay_cfg_for_type() {
        let d = DelayCfg { image_ms: 40, stylesheet_ms: 5, media_ms: 0, font_ms: 0 };
        assert_eq!(d.for_type("Image"), 40);
        assert_eq!(d.for_type("Stylesheet"), 5);
        assert_eq!(d.for_type("Document"), 0);
    }

    fn req(p: &str, t: &str, b: u64, recv: u64, done: u64) -> TimedReq {
        TimedReq {
            path: p.into(),
            rtype: t.into(),
            bytes: b,
            t_recv_us: recv,
            t_done_us: done,
            extra_delay_us: 0,
        }
    }

    #[test]
    fn eager_stylesheets_detects_parse_window_fetch() {
        let reqs = vec![
            req("/index.html", "Document", 100, 0, 100),
            req("/a.css", "Stylesheet", 50, 200_000, 300_000), // 200 ms: during parse
            req("/b.css", "Stylesheet", 50, 6_000_000, 6_100_000), // 6000 ms: after parse
        ];
        let e = eager_stylesheets(&reqs, 2000.0);
        assert_eq!(e.len(), 1);
        assert!(e[0].path.ends_with("a.css"));
    }

    #[test]
    fn policy_flags_images_and_eager_css() {
        let reqs = vec![
            req("/index.html", "Document", 100, 0, 100),
            req("/a.png", "Image", 10, 200, 300),
            req("/a.css", "Stylesheet", 50, 250, 300),
        ];
        let v = check_policy("ecom", &reqs, 12000.0, false, &ResourcePolicy::default());
        assert!(v.iter().any(|s| s.contains("image requests")));
        assert!(v.iter().any(|s| s.contains("stylesheet requests")));
        assert!(v.iter().any(|s| s.contains("parseFragment")));
    }

    #[test]
    fn policy_passes_clean_run() {
        let reqs = vec![
            req("/index.html", "Document", 100, 0, 100),
            req("/app.js", "Script", 2000, 150, 400),
        ];
        let v = check_policy("ecom", &reqs, 800.0, false, &ResourcePolicy::default());
        assert!(v.is_empty(), "expected clean, got {v:?}");
    }

    #[test]
    fn policy_allows_css_after_visibility_query() {
        let reqs = vec![req("/a.css", "Stylesheet", 50, 5000, 5100)];
        let mut pol = ResourcePolicy::default();
        pol.visibility_queried = true;
        let v = check_policy("x", &reqs, 800.0, false, &pol);
        assert!(v.is_empty(), "css after visibility should pass: {v:?}");
    }

    #[test]
    fn policy_flags_timeout_and_media_font() {
        let reqs = vec![
            req("/v.mp4", "Media", 999, 0, 10),
            req("/f.woff2", "Font", 999, 0, 10),
        ];
        let v = check_policy("ecom", &reqs, 0.0, true, &ResourcePolicy::default());
        assert!(v.iter().any(|s| s.contains("timed out")));
        assert!(v.iter().any(|s| s.contains("media requests")));
        assert!(v.iter().any(|s| s.contains("font requests")));
    }
}