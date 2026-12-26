//! KYVELIX-WKA42 — vendor WAF reasons + the silent-block rule in the CLI JSONL.
//!
//! Two specs landed in the testkit classifier first and must reach `kyvelix
//! scrape`:
//!
//! * **WKA43** — vendor reasons (`waf:cloudflare-challenge`, `waf:datadome`,
//!   `waf:px`, `waf:akamai`, `waf:aws-waf`, `waf:imperva`, `waf:alibaba-x5sec`)
//!   from `detect_parts(...)`, applied **before** the generic status rule so a
//!   vendor's 403 is attributable.
//! * **WKA60** — `silent-block:200-empty`: a `200` with no readable text whose
//!   DOM is a challenge shell / script-dominated is a named failure, not an
//!   empty *successful* scrape.
//!
//! Three local fixtures, one scrape each, asserting the emitted JSONL
//! `blocked`/`reason` fields and the documented exit codes.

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

/// Cloudflare managed-challenge shape served with a **403**.
const CF_403: &str = "<!doctype html><html><head><title>Just a moment...</title></head><body>\
<h1>Checking your browser</h1><p>Enable JavaScript and cookies to continue</p>\
<script>window.cf_chl_opt={cvId:'3'};</script>\
<script src=\"/cdn-cgi/challenge-platform/h/b/orchestrate/managed/v1\"></script></body></html>";

/// Alibaba `x5sec`-shaped holding page: `200`, empty body, script-dominated.
const SILENT_200: &str = "<!doctype html><html><head><title>x5 holding</title>\
<script>var __x=1;</script>\
<script src=\"/s1.js\"></script><script src=\"/s2.js\"></script>\
<script src=\"/s3.js\"></script></head><body></body></html>";

/// A legitimately empty result page: visible wording, no scripts — must stay
/// `blocked:false`.
const EMPTY_OK_200: &str = "<!doctype html><html><head><title>Search</title></head><body>\
<h1>Search results</h1><p>No results found for that query. Try a different search term.</p>\
</body></html>";

struct Fixture {
    port: u16,
    stop: Arc<AtomicBool>,
}

impl Fixture {
    fn start() -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind fixture");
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
                        let mut chunk = [0u8; 1024];
                        loop {
                            match stream.read(&mut chunk) {
                                Ok(0) => break,
                                Ok(n) => {
                                    buf.extend_from_slice(&chunk[..n]);
                                    if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                                        break;
                                    }
                                }
                                Err(_) => break,
                            }
                        }
                        let req = String::from_utf8_lossy(&buf).to_string();
                        let path = req
                            .split_whitespace()
                            .nth(1)
                            .unwrap_or("/")
                            .to_string();
                        let (status, body) = match path.as_str() {
                            p if p.starts_with("/cf403") => ("403 Forbidden", CF_403),
                            p if p.starts_with("/silent200") => ("200 OK", SILENT_200),
                            p if p.starts_with("/empty200") => ("200 OK", EMPTY_OK_200),
                            // Subresource requests from the shell pages.
                            _ => ("404 Not Found", "not found"),
                        };
                        let response = format!(
                            "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\n\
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

impl Drop for Fixture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

struct Run {
    code: Option<i32>,
    stdout: String,
    stderr: String,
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
}

fn scrape(port_base: u16, url: &str) -> Run {
    let port_base = port_base.to_string();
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
    }
}

#[test]
fn vendor_403_is_named_after_the_vendor_not_the_status() {
    let fixture = Fixture::start();
    let run = scrape(9900, &fixture.url("/cf403"));
    let rec = run.record();
    assert_eq!(
        rec["blocked"], true,
        "a Cloudflare challenge page must be blocked: {rec}"
    );
    assert_eq!(
        rec["reason"], "waf:cloudflare-challenge",
        "the vendor must be named (WKA43), not http-status-403: {rec}"
    );
    assert_eq!(rec["status"], 403, "the wire status stays reported: {rec}");
    assert_eq!(run.code, Some(3), "blocked runs exit 3; stderr:\n{}", run.stderr);
}

#[test]
fn a_200_challenge_shell_is_a_named_silent_block() {
    let fixture = Fixture::start();
    let run = scrape(9910, &fixture.url("/silent200"));
    let rec = run.record();
    assert_eq!(
        rec["status"], 200,
        "the fixture answers 200 (the silent-block shape): {rec}"
    );
    assert_eq!(
        rec["blocked"], true,
        "a 200 with no readable text and a scripted shell must be blocked: {rec}"
    );
    assert_eq!(
        rec["reason"], "silent-block:200-empty",
        "WKA60's evidence-free reason must surface: {rec}"
    );
    assert_eq!(run.code, Some(3), "blocked runs exit 3; stderr:\n{}", run.stderr);
}

#[test]
fn a_legitimately_empty_page_stays_unblocked() {
    let fixture = Fixture::start();
    let run = scrape(9920, &fixture.url("/empty200"));
    let rec = run.record();
    assert_eq!(rec["status"], 200, "{rec}");
    assert_eq!(
        rec["blocked"], false,
        "visible wording (\"no results found\") is not a block: {rec}"
    );
    assert!(
        rec["reason"].is_null(),
        "an unblocked page carries no reason: {rec}"
    );
    assert_eq!(run.code, Some(0), "exit 0; stderr:\n{}", run.stderr);
}
