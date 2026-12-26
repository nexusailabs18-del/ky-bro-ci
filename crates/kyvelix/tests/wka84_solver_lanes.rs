//! KYVELIX-WKA84 — the two solver lanes, end to end through `kyvelix scrape`.
//!
//! WKA82 proved the solver path on the live Cloudflare-managed challenge and
//! found a cost defect: when the solver is a **different browser family**
//! (Camoucat is patched Firefox, our engine is Chrome-identity) the post-solve
//! cookie retry can never pass, yet it ran to the full per-attempt wall
//! (`--timeout-ms` + 5 s) before the `html` lane delivered content that was
//! already in hand. These two specs pin the fix:
//!
//! * **family mismatch** → the retry is skipped entirely (`solver_retry_skipped:
//!   "family-mismatch"`, `solver_retry_ms: 0`) and the solver's own document is
//!   extracted immediately (`solver_used: "html"`);
//! * **matching family** → the retry *does* run (cookies imported, bounded by
//!   `--solver-retry-timeout-ms`) and its cost is reported as `solver_retry_ms`.
//!
//! One local page fixture (a Cloudflare-shaped 403) and one local
//! FlareSolverr-shaped solver, no external network.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::Value;

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_kyvelix")
}

/// A deliberately small but real page behind the challenge.
const SOLVER_HTML: &str = "<!doctype html><html><head><title>npm | Home</title></head><body>\
<div id=\"app\"><h1>npm</h1>\
<p>Build amazing things. The registry of JavaScript packages, documented, versioned and \
installed with a single command. Search the registry, publish a package, manage your \
organisation, and read the documentation for every release. This paragraph exists so the \
extracted text is unambiguously a real document rather than a holding shell: it names the \
registry, the install command, the publish flow, the organisation model and the release \
notes, and it is long enough that no thin-page rule can mistake it for a challenge.</p>\
<p>This document came from the external solver, not from our own navigation, which is exactly \
the provenance the JSONL must report for this lane. Every sentence here is recoverable text: \
a reader can tell registry content from a Cloudflare interstitial at a glance, and the \
extractor must return it with the solver marker attached.</p></div>\
</body></html>";

/// Cloudflare managed-challenge shape served with a **403** (as WKA42's fixture).
const CF_403: &str = "<!doctype html><html><head><title>Just a moment...</title></head><body>\
<h1>Checking your browser</h1><p>Enable JavaScript and cookies to continue</p>\
<script>window.cf_chl_opt={cvId:'3'};</script>\
<script src=\"/cdn-cgi/challenge-platform/h/b/orchestrate/managed/v1\"></script></body></html>";

struct Server {
    port: u16,
    stop: Arc<AtomicBool>,
}

impl Server {
    /// A fixture page server: only `/cf403` exists (plus subresources -> 404).
    fn page() -> Self {
        Self::start(|path, _body| {
            if path.starts_with("/cf403") {
                (
                    "403 Forbidden".to_string(),
                    CF_403.to_string(),
                    "text/html; charset=utf-8",
                )
            } else {
                (
                    "404 Not Found".to_string(),
                    "not found".to_string(),
                    "text/plain",
                )
            }
        })
    }

    /// A FlareSolverr-shaped solver answering every request with one solution
    /// for the given user agent.
    fn solver(user_agent: &'static str) -> Self {
        let body = format!(
            "{{\"status\":\"ok\",\"message\":\"Challenge solved!\",\"version\":\"camoucat-wka84\",\
             \"solution\":{{\"url\":\"http://fixture/cf403\",\"status\":200,\
             \"headers\":{{\"content-type\":\"text/html\"}},\
             \"cookies\":[{{\"name\":\"__cf_bm\",\"value\":\"v1\",\"domain\":\"127.0.0.1\",\"path\":\"/\"}},\
             {{\"name\":\"_cfuvid\",\"value\":\"v2\",\"domain\":\"127.0.0.1\",\"path\":\"/\"}}],\
             \"userAgent\":{},\"response\":{}}}}}",
            serde_json::to_string(user_agent).expect("ua json"),
            serde_json::to_string(SOLVER_HTML).expect("html json"),
        );
        let body: &'static str = Box::leak(body.into_boxed_str());
        Self::start(move |_path, _req| ("200 OK".to_string(), body.to_string(), "application/json"))
    }

    fn start<F>(answer: F) -> Self
    where
        F: Fn(&str, &str) -> (String, String, &'static str) + Send + 'static,
    {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind");
        listener.set_nonblocking(true).expect("nonblocking");
        let port = listener.local_addr().expect("addr").port();
        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        std::thread::spawn(move || {
            while !flag.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        stream.set_read_timeout(Some(Duration::from_secs(5))).ok();
                        let mut buf = Vec::new();
                        let mut chunk = [0u8; 2048];
                        loop {
                            match stream.read(&mut chunk) {
                                Ok(0) => break,
                                Ok(n) => {
                                    buf.extend_from_slice(&chunk[..n]);
                                    if let Some(end) =
                                        buf.windows(4).position(|w| w == b"\r\n\r\n").map(|p| p + 4)
                                    {
                                        // Read exactly the announced body, then
                                        // answer: over-reading would block until
                                        // this socket's read timeout.
                                        let head = String::from_utf8_lossy(&buf[..end]).to_string();
                                        let want = head
                                            .lines()
                                            .find_map(|l| {
                                                let (k, v) = l.split_once(':')?;
                                                if k.trim().eq_ignore_ascii_case("content-length") {
                                                    v.trim().parse::<usize>().ok()
                                                } else {
                                                    None
                                                }
                                            })
                                            .unwrap_or(0);
                                        while buf.len() < end + want {
                                            match stream.read(&mut chunk) {
                                                Ok(0) => break,
                                                Ok(n) => buf.extend_from_slice(&chunk[..n]),
                                                Err(_) => break,
                                            }
                                        }
                                        break;
                                    }
                                }
                                Err(_) => break,
                            }
                        }
                        let req = String::from_utf8_lossy(&buf).to_string();
                        let path = req.split_whitespace().nth(1).unwrap_or("/").to_string();
                        let (status, body, ctype) = answer(&path, &req);
                        let response = format!(
                            "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\n\
                             Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = stream.write_all(response.as_bytes());
                        let _ = stream.flush();
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Self { port, stop }
    }

    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

struct Run {
    code: Option<i32>,
    stdout: String,
    stderr: String,
    wall: Duration,
}

impl Run {
    fn record(&self) -> Value {
        for line in self.stdout.lines() {
            let line = line.trim();
            if !line.starts_with('{') {
                continue;
            }
            if let Ok(v) = serde_json::from_str::<Value>(line) {
                if v.get("url").is_some() {
                    return v;
                }
            }
        }
        panic!("no per-URL JSON record on stdout:\n{}", self.stdout);
    }

    fn summary(&self) -> Value {
        for line in self.stdout.lines() {
            let line = line.trim();
            if !line.starts_with('{') {
                continue;
            }
            if let Ok(v) = serde_json::from_str::<Value>(line) {
                if v.get("summary").and_then(Value::as_bool).unwrap_or(false) {
                    return v;
                }
            }
        }
        panic!("no summary line on stdout:\n{}", self.stdout);
    }
}

fn scrape(port_base: u16, url: &str, solver: &str) -> Run {
    let port_base = port_base.to_string();
    let started = Instant::now();
    let mut child = Command::new(bin())
        .args([
            "scrape",
            url,
            "--js-backend",
            "quickjs",
            "--concurrency",
            "1",
            "--per-host",
            "1",
            "--retries",
            "0",
            "--timeout-ms",
            "20000",
            "--port-base",
            port_base.as_str(),
            "--solver-url",
            solver,
            "--solver-timeout-ms",
            "30000",
        ])
        .env_remove("KYVELIX_STORAGE_DIR")
        .env_remove("KYVELIX_EXTRACTION_JSC")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn kyvelix scrape");
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        if child.try_wait().expect("try_wait").is_some() {
            break;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("kyvelix scrape did not finish within 120 s");
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    let out = child.wait_with_output().expect("wait_with_output");
    Run {
        code: out.status.code(),
        stdout: String::from_utf8_lossy(&out.stdout).to_string(),
        stderr: String::from_utf8_lossy(&out.stderr).to_string(),
        wall: started.elapsed(),
    }
}

/// WKA84 lane 1: a Firefox-family solver against our Chrome-identity engine.
/// The cookie retry is pointless, so it must not run at all — and the content
/// must arrive through `solver:html` immediately (no per-attempt wall stall).
#[test]
fn wka84_family_mismatch_skips_the_retry_and_uses_the_solver_html() {
    let page = Server::page();
    let solver =
        Server::solver("Mozilla/5.0 (X11; Linux x86_64; rv:159.0) Gecko/20100101 Firefox/159.0");
    let run = scrape(9930, &page.url("/cf403"), &solver.url("/v1"));
    let rec = run.record();
    assert_eq!(
        rec["solver_used"], "html",
        "the html lane must deliver the content: {rec}\nstderr:\n{}",
        run.stderr
    );
    assert_eq!(
        rec["solver_retry_skipped"], "family-mismatch",
        "the cross-family retry must be recorded as skipped: {rec}"
    );
    assert_eq!(
        rec["solver_retry_ms"], 0.0,
        "a skipped retry costs nothing: {rec}"
    );
    assert_eq!(
        rec["cookies_imported"], 0,
        "a skipped retry imports no cookies: {rec}"
    );
    assert_eq!(rec["blocked"], false, "{rec}");
    assert_eq!(rec["status"], 200, "the solver's status is reported: {rec}");
    assert!(
        rec["text_len"].as_u64().unwrap_or(0) >= 500,
        "the solver html must be extracted to real text: {rec}"
    );
    assert!(rec["challenge_after"].is_null(), "{rec}");
    assert_eq!(rec["challenge_before"], "waf:cloudflare-challenge", "{rec}");
    assert_eq!(
        run.code,
        Some(0),
        "content, so exit 0; stderr:\n{}",
        run.stderr
    );
    assert!(
        run.wall < Duration::from_secs(20),
        "a skipped retry must not stall the URL: wall {:?}",
        run.wall
    );
    let summary = run.summary();
    assert_eq!(summary["solver"]["retries_skipped"], 1, "{summary}");
    assert_eq!(summary["solver"]["resolved"], 1, "{summary}");
    assert_eq!(summary["solver"]["p50_retry_ms"], 0.0, "{summary}");
}

/// WKA84 lane 2: a Chrome-family solver keeps the cookie retry. Our fixture
/// still refuses (403), so the lane continues to the html extraction — but the
/// retry ran, imported the cookies and its bounded cost is reported.
#[test]
fn wka84_matching_family_still_runs_the_bounded_retry() {
    let page = Server::page();
    let solver = Server::solver(
        "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) \
         Chrome/131.0.0.0 Safari/537.36",
    );
    let run = scrape(9940, &page.url("/cf403"), &solver.url("/v1"));
    let rec = run.record();
    assert!(
        rec["solver_retry_skipped"].is_null(),
        "a matching family must not skip the retry: {rec}"
    );
    let retry_ms = rec["solver_retry_ms"].as_f64().unwrap_or(0.0);
    assert!(
        retry_ms > 0.0,
        "the retry ran, so its cost must be reported: {rec}"
    );
    assert!(
        retry_ms < 20_000.0,
        "the retry is bounded by --solver-retry-timeout-ms (8 s default): {rec}"
    );
    assert!(
        rec["cookies_imported"].as_u64().unwrap_or(0) >= 1,
        "the retry imports the solver's cookies: {rec}"
    );
    assert_eq!(
        rec["challenge_after"], "waf:cloudflare-challenge",
        "the fixture always refuses, so the retry's verdict is honest: {rec}"
    );
    assert_eq!(
        rec["solver_used"], "html",
        "content still arrives from the solver html: {rec}"
    );
    assert!(
        rec["text_len"].as_u64().unwrap_or(0) >= 500,
        "the solver html must be extracted to real text: {rec}"
    );
    assert_eq!(run.code, Some(0), "stderr:\n{}", run.stderr);
    let summary = run.summary();
    assert_eq!(summary["solver"]["retries_skipped"], 0, "{summary}");
    assert!(
        summary["solver"]["p50_retry_ms"].as_f64().unwrap_or(0.0) > 0.0,
        "{summary}"
    );
}
