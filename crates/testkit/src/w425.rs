//! KYVELIX-W425A: global bottleneck sweep A–Z helpers.
//!
//! Deterministic measurement corpus (10 site classes a–j) served from saved
//! loopback fixtures plus live sites, a concurrent loopback fixture server
//! with exact request/byte accounting, run records, and pure aggregation /
//! markdown rendering (unit-tested without an engine).

use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::harness::{median_f64, percentile_f64};
use crate::replay::{classify_type, ReqRec};

/// Fixture root (outside the repo; deterministic saved bytes).
pub const FIXTURE_ROOT: &str = "/tmp/opencode/w425a-fixtures";

/// One sweep corpus site: a local fixture and/or a live URL.
#[derive(Debug, Clone, Copy)]
pub struct SweepSite {
    pub key: &'static str,
    pub class: &'static str,
    pub fixture: Option<&'static str>,
    pub live_url: Option<&'static str>,
    pub marker: &'static str,
}

/// The 10 site classes (a–j) measured deterministically from saved fixtures.
pub const LOCAL_SITES: &[SweepSite] = &[
    SweepSite { key: "static", class: "a static-html", fixture: Some("static"), live_url: None, marker: "STATIC-425-MARKER" },
    SweepSite { key: "large", class: "b large-1mb", fixture: Some("large"), live_url: None, marker: "Python (programming language)" },
    SweepSite { key: "ssr", class: "c ssr-next", fixture: Some("ssr"), live_url: None, marker: "SSR-425-MARKER" },
    SweepSite { key: "spa", class: "d client-spa", fixture: Some("spa"), live_url: None, marker: "SPA-425-MARKER" },
    SweepSite { key: "hn", class: "e news-hn", fixture: Some("hn"), live_url: None, marker: "Hacker News" },
    SweepSite { key: "wiki", class: "f wiki-article", fixture: Some("wiki"), live_url: None, marker: "WIKI-425-MARKER" },
    SweepSite { key: "github", class: "g github-repo", fixture: Some("github"), live_url: None, marker: "GITHUB-425-MARKER" },
    SweepSite { key: "ecom", class: "h ecom-heavy", fixture: Some("ecom"), live_url: None, marker: "ECOM-425-MARKER" },
    SweepSite { key: "antibot", class: "i antibot-cf", fixture: Some("antibot"), live_url: None, marker: "ANTIBOT-425-MARKER" },
    SweepSite { key: "media", class: "j media-heavy", fixture: Some("media"), live_url: None, marker: "MEDIA-425-MARKER" },
];

/// Live sites (reachable on 2026-12-20) for real-network comparison.
pub const LIVE_SITES: &[SweepSite] = &[
    SweepSite { key: "live-example", class: "a static-html", fixture: None, live_url: Some("https://example.com/"), marker: "Example Domain" },
    SweepSite { key: "live-hn", class: "e news-hn", fixture: None, live_url: Some("https://news.ycombinator.com/"), marker: "Hacker News" },
    SweepSite { key: "live-wiki-portal", class: "f wiki-portal", fixture: None, live_url: Some("https://www.wikipedia.org/"), marker: "Wikipedia" },
    SweepSite { key: "live-wiki-article", class: "f wiki-article", fixture: None, live_url: Some("https://en.wikipedia.org/wiki/Web_scraping"), marker: "Web scraping" },
    SweepSite { key: "live-github-robots", class: "g github-robots", fixture: None, live_url: Some("https://github.com/robots.txt"), marker: "GitHub" },
    SweepSite { key: "live-github-repo", class: "g github-repo", fixture: None, live_url: Some("https://github.com/rust-lang/rust"), marker: "rust-lang" },
];

pub fn site_fixture_dir(site: &SweepSite) -> Option<PathBuf> {
    site.fixture.map(|k| Path::new(FIXTURE_ROOT).join(k))
}

// ===========================================================================
// Concurrent loopback fixture server (thread per connection; exact log)
// ===========================================================================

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

pub struct SweepServer {
    pub port: u16,
    log: Arc<Mutex<Vec<ReqRec>>>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl SweepServer {
    pub fn start(dir: &Path) -> Result<Self> {
        let listener =
            TcpListener::bind(("127.0.0.1", 0)).context("bind loopback sweep server")?;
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
                        let root = root.clone();
                        let log = Arc::clone(&log_t);
                        std::thread::spawn(move || {
                            let _ = handle_conn(stream, &root, &log);
                        });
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

impl Drop for SweepServer {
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
        classify_type(path).to_string()
    } else {
        "Other".to_string()
    };
    if !path.ends_with("/favicon.ico") {
        if let Ok(mut l) = log.lock() {
            l.push(ReqRec {
                path: path.to_string(),
                bytes: body.len() as u64,
                rtype,
            });
        }
    }
    let ct = content_type_for(path);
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
    Ok(())
}

// ===========================================================================
// Run record + aggregation
// ===========================================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunRec {
    pub site: String,
    pub class: String,
    pub kind: String,
    pub target: String,
    pub run: usize,
    pub url: String,
    pub marker_found: bool,
    pub checks: u32,
    pub boot_ms: f64,
    /// spawn → nav_send (boot + CDP setup + target create/attach + world init).
    pub setup_ms: f64,
    /// spawn → extraction predicate true (end-to-end).
    pub e2e_ms: f64,
    pub nav_ms: f64,
    pub doc_fetch_ms: f64,
    pub dcl_ms: f64,
    pub load_ms: f64,
    pub parse_ms: f64,
    pub parse_fragment_ms: f64,
    pub js_load_ms: f64,
    pub dcl_pump_ms: f64,
    pub post_parse_ms: f64,
    pub tte_ms: f64,
    pub post_dcl_ms: f64,
    pub req_count: u64,
    pub req_bytes: u64,
    pub net_fetches: u64,
    pub net_ms: f64,
    pub html_bytes: u64,
    pub script_count: u64,
    pub script_kb: u64,
    pub eval_ms: f64,
    pub rss_kb: u64,
    pub pss_kb: u64,
    pub cpu_nav_ms: f64,
    pub cpu_total_ms: f64,
    pub req_summary: String,
    pub nav_resp_end_ms: f64,
    pub nav_dcl_end_ms: f64,
    pub nav_load_end_ms: f64,
    pub nav_transfer_bytes: f64,
    pub marks: BTreeMap<String, f64>,
    pub detected: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Agg {
    pub site: String,
    pub class: String,
    pub kind: String,
    pub target: String,
    pub n: usize,
    pub found: usize,
    pub boot_med: f64,
    pub setup_med: f64,
    pub e2e_med: f64,
    pub e2e_p95: f64,
    pub nav_med: f64,
    pub nav_p95: f64,
    pub doc_fetch_med: f64,
    pub parse_med: f64,
    pub parse_fragment_med: f64,
    pub js_load_med: f64,
    pub dcl_pump_med: f64,
    pub post_parse_med: f64,
    pub dcl_med: f64,
    pub dcl_p95: f64,
    pub tte_med: f64,
    pub tte_p95: f64,
    pub post_dcl_med: f64,
    pub req_med: f64,
    pub bytes_med: f64,
    pub rss_med_mb: f64,
    pub pss_med_mb: f64,
    pub cpu_med: f64,
    pub cpu_p95: f64,
    pub html_bytes_med: f64,
    pub req_summary: String,
}

fn mp(vals: &[f64]) -> (f64, f64) {
    if vals.is_empty() {
        (0.0, 0.0)
    } else {
        (median_f64(vals), percentile_f64(vals, 95.0))
    }
}

pub fn aggregate(runs: &[RunRec]) -> Vec<Agg> {
    let mut keys: Vec<(String, String)> = Vec::new();
    let mut groups: Vec<Vec<&RunRec>> = Vec::new();
    for r in runs {
        let key = (r.site.clone(), r.target.clone());
        if let Some(i) = keys.iter().position(|k| k == &key) {
            groups[i].push(r);
        } else {
            keys.push(key);
            groups.push(vec![r]);
        }
    }
    keys.into_iter()
        .zip(groups)
        .map(|((site, target), g)| {
            let v = |f: &dyn Fn(&RunRec) -> f64| -> Vec<f64> { g.iter().map(|r| f(r)).collect() };
            let (nav_med, nav_p95) = mp(&v(&|r| r.nav_ms));
            let (dcl_med, dcl_p95) = mp(&v(&|r| r.dcl_ms));
            let (tte_med, tte_p95) = mp(&v(&|r| r.tte_ms));
            let (e2e_med, e2e_p95) = mp(&v(&|r| r.e2e_ms));
            let (cpu_med, cpu_p95) = mp(&v(&|r| r.cpu_nav_ms));
            let req_med = mp(&v(&|r| r.req_count as f64)).0;
            let bytes_med = mp(&v(&|r| r.req_bytes as f64)).0;
            let rss_med_mb = mp(&v(&|r| r.rss_kb as f64 / 1024.0)).0;
            let pss_med_mb = mp(&v(&|r| r.pss_kb as f64 / 1024.0)).0;
            let html_bytes_med = mp(&v(&|r| r.html_bytes as f64)).0;
            let first = g[0];
            Agg {
                site: site.clone(),
                class: first.class.clone(),
                kind: first.kind.clone(),
                target,
                n: g.len(),
                found: g.iter().filter(|r| r.marker_found).count(),
                boot_med: mp(&v(&|r| r.boot_ms)).0,
                setup_med: mp(&v(&|r| r.setup_ms)).0,
                e2e_med,
                e2e_p95,
                nav_med,
                nav_p95,
                doc_fetch_med: mp(&v(&|r| r.doc_fetch_ms)).0,
                parse_med: mp(&v(&|r| r.parse_ms)).0,
                parse_fragment_med: mp(&v(&|r| r.parse_fragment_ms)).0,
                js_load_med: mp(&v(&|r| r.js_load_ms)).0,
                dcl_pump_med: mp(&v(&|r| r.dcl_pump_ms)).0,
                post_parse_med: mp(&v(&|r| r.post_parse_ms)).0,
                dcl_med,
                dcl_p95,
                tte_med,
                tte_p95,
                post_dcl_med: mp(&v(&|r| r.post_dcl_ms)).0,
                req_med,
                bytes_med,
                rss_med_mb,
                pss_med_mb,
                cpu_med,
                cpu_p95,
                html_bytes_med,
                req_summary: first.req_summary.clone(),
            }
        })
        .collect()
}

pub fn render_timing_table(aggs: &[Agg], kind: &str) -> String {
    let mut out = String::new();
    out.push_str("| site | class | target | n/found | boot | setup | nav | docFetch | parse | parseFrag | jsLoad | dclPump | postParse | DCL | TTE med | TTE p95 | postDCL | e2e med | e2e p95 |\n");
    out.push_str("|---|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|\n");
    for a in aggs.iter().filter(|a| a.kind == kind) {
        out.push_str(&format!(
            "| {} | {} | {} | {}/{} | {:.1} | {:.1} | {:.1} | {:.1} | {:.1} | {:.1} | {:.1} | {:.1} | {:.1} | {:.1} | **{:.1}** | {:.1} | {:.1} | {:.1} | {:.1} |\n",
            a.site, a.class, a.target, a.n, a.found, a.boot_med, a.setup_med, a.nav_med,
            a.doc_fetch_med, a.parse_med, a.parse_fragment_med, a.js_load_med, a.dcl_pump_med,
            a.post_parse_med, a.dcl_med, a.tte_med, a.tte_p95, a.post_dcl_med, a.e2e_med,
            a.e2e_p95
        ));
    }
    out
}

pub fn render_resource_table(aggs: &[Agg], kind: &str) -> String {
    let mut out = String::new();
    out.push_str("| site | target | req med | bytes med | html bytes | RSS MB | PSS MB | CPU nav ms | CPU p95 | req summary |\n");
    out.push_str("|---|---|---:|---:|---:|---:|---:|---:|---:|---|\n");
    for a in aggs.iter().filter(|a| a.kind == kind) {
        out.push_str(&format!(
            "| {} | {} | {:.0} | {:.0} | {:.0} | {:.1} | {:.1} | {:.1} | {:.1} | {} |\n",
            a.site, a.target, a.req_med, a.bytes_med, a.html_bytes_med, a.rss_med_mb,
            a.pss_med_mb, a.cpu_med, a.cpu_p95, a.req_summary
        ));
    }
    out
}

/// Parse a `performance.getEntriesByType('navigation')[0]` JSON string.
/// Returns `(responseEnd, domContentLoadedEventEnd, loadEventEnd, transferSize)`.
pub fn parse_nav_timing(raw: &str) -> Option<(f64, f64, f64, f64)> {
    let v: Value = serde_json::from_str(raw).ok()?;
    if !v.is_object() {
        return None;
    }
    Some((
        v.get("re").and_then(Value::as_f64).unwrap_or(0.0),
        v.get("dcle").and_then(Value::as_f64).unwrap_or(0.0),
        v.get("le").and_then(Value::as_f64).unwrap_or(0.0),
        v.get("ts").and_then(Value::as_f64).unwrap_or(0.0),
    ))
}

/// Format the per-run request type summary (`Doc=1/11912;Script=1/5358`).
pub fn summarize_requests(reqs: &[ReqRec]) -> String {
    let mut m: BTreeMap<String, (u64, u64)> = BTreeMap::new();
    for r in reqs {
        let e = m.entry(r.rtype.clone()).or_insert((0, 0));
        e.0 += 1;
        e.1 += r.bytes;
    }
    m.into_iter()
        .map(|(k, (n, b))| format!("{}={}/{}B", k, n, b))
        .collect::<Vec<_>>()
        .join(";")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_corpus_covers_ten_classes_a_to_j() {
        assert_eq!(LOCAL_SITES.len(), 10);
        let letters: Vec<char> = LOCAL_SITES
            .iter()
            .filter_map(|s| s.class.chars().next())
            .collect();
        assert_eq!(
            letters,
            vec!['a', 'b', 'c', 'd', 'e', 'f', 'g', 'h', 'i', 'j']
        );
        for s in LOCAL_SITES {
            assert!(s.fixture.is_some());
            assert!(!s.marker.is_empty());
        }
        assert!(LIVE_SITES.iter().all(|s| s.live_url.is_some()));
    }

    #[test]
    fn aggregate_computes_median_p95_per_site_target() {
        let mk = |run: usize, tte: f64| RunRec {
            site: "s".into(), class: "a".into(), kind: "local".into(), target: "quickjs".into(),
            run, url: "u".into(), marker_found: true, checks: 1, boot_ms: 1.0,
            setup_ms: 5.0, e2e_ms: tte + 5.0, nav_ms: 10.0,
            doc_fetch_ms: 1.0, dcl_ms: 9.0, load_ms: 10.0, parse_ms: 2.0,
            parse_fragment_ms: 3.0, js_load_ms: 4.0, dcl_pump_ms: 1.0, post_parse_ms: 0.5,
            tte_ms: tte, post_dcl_ms: (tte - 9.0).max(0.0), req_count: 2, req_bytes: 100,
            net_fetches: 1, net_ms: 1.0, html_bytes: 50, script_count: 0, script_kb: 0,
            eval_ms: 0.0, rss_kb: 4096, pss_kb: 2048, cpu_nav_ms: 5.0, cpu_total_ms: 6.0,
            req_summary: "Document=1/50B".into(), nav_resp_end_ms: 0.0, nav_dcl_end_ms: 0.0,
            nav_load_end_ms: 0.0, nav_transfer_bytes: 0.0, marks: BTreeMap::new(),
            detected: "quickjs".into(),
        };
        let runs: Vec<RunRec> = (0..5).map(|i| mk(i, 100.0 + i as f64)).collect();
        let aggs = aggregate(&runs);
        assert_eq!(aggs.len(), 1);
        let a = &aggs[0];
        assert_eq!(a.n, 5);
        assert_eq!(a.found, 5);
        assert!((a.tte_med - 102.0).abs() < 1e-9);
        assert!((a.tte_p95 - 103.8).abs() < 1e-9);
        assert!((a.rss_med_mb - 4.0).abs() < 1e-9);
    }

    #[test]
    fn nav_timing_and_req_summary_parse() {
        let t = parse_nav_timing(r#"{"re":12.5,"dcle":40.0,"le":55.0,"ts":577}"#).unwrap();
        assert_eq!(t, (12.5, 40.0, 55.0, 577.0));
        assert!(parse_nav_timing("null").is_none());
        let reqs = vec![
            ReqRec { path: "/index.html".into(), bytes: 100, rtype: "Document".into() },
            ReqRec { path: "/a.js".into(), bytes: 40, rtype: "Script".into() },
        ];
        let s = summarize_requests(&reqs);
        assert!(s.contains("Document=1/100B"));
        assert!(s.contains("Script=1/40B"));
    }

    #[test]
    fn tables_render_rows_for_matching_kind() {
        let a = Agg {
            site: "s".into(), class: "a".into(), kind: "local".into(), target: "jsc".into(),
            n: 5, found: 5, boot_med: 1.0, setup_med: 4.0, e2e_med: 6.5, e2e_p95: 7.0,
            nav_med: 2.0, nav_p95: 3.0, doc_fetch_med: 0.5,
            parse_med: 1.0, parse_fragment_med: 1.0, js_load_med: 1.0, dcl_pump_med: 0.5,
            post_parse_med: 0.2, dcl_med: 1.5, dcl_p95: 2.0, tte_med: 2.5, tte_p95: 3.0,
            post_dcl_med: 0.1, req_med: 1.0, bytes_med: 100.0, rss_med_mb: 50.0,
            pss_med_mb: 30.0, cpu_med: 1.0, cpu_p95: 1.5, html_bytes_med: 99.0,
            req_summary: "Document=1/99B".into(),
        };
        let t = render_timing_table(&[a.clone()], "local");
        assert!(t.contains("parseFrag"));
        assert!(t.contains("| s |"));
        assert!(!render_timing_table(&[a.clone()], "live").contains("| s |"));
        assert!(render_resource_table(&[a], "local").contains("Document=1/99B"));
    }
}
