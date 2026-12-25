//! KYVELIX-WKA42 — `status` is always populated for a page we actually
//! fetched (the `status: 0` tier-0 regression).
//!
//! WKA41 reproduced the bug: HN reported `status: 0` through `kyvelix scrape`
//! but `200` when driven directly with a 250 ms settle, because the CLI stopped
//! collecting the navigation burst after a fixed **150 ms** post-response
//! quiet window — shorter than the TTFB of a slow https/h2 document response,
//! so `Network.responseReceived` (the status source) was dropped and a tier-0
//! page (no JS probe to fall back on) reported zero.
//!
//! The collection loop is now event-driven (wait for the main document's
//! `Network.responseReceived`, bounded by `NAV_DOCUMENT_WAIT`), so:
//!
//! * a fixture whose headers take **400 ms** still reports `status: 200`;
//! * a genuine connection failure still reports `status: 0` **plus an error**
//!   (never a silent zero).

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

/// > 200 chars of server-rendered text, so the page is tier-0 eligible (the
/// tier-0 path is exactly the one with no JS probe to recover the status).
const BODY: &str = "<!doctype html><html><head><title>wka42 slow status</title></head><body>\
<p>wka42 slow ttfb fixture. This paragraph is deliberately long enough that the extraction \
tier-0 sufficiency gate accepts the document without running a single line of page script, \
so the reported HTTP status can only come from the navigation burst the CLI collects. \
Padding padding padding padding padding padding padding padding padding padding.</p>\
</body></html>";

/// HTTP server that sleeps `ttfb` before writing the response headers.
struct SlowServer {
    port: u16,
    stop: Arc<AtomicBool>,
}

impl SlowServer {
    fn start(ttfb: Duration) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind slow fixture");
        listener.set_nonblocking(true).expect("nonblocking");
        let port = listener.local_addr().expect("addr").port();
        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        std::thread::spawn(move || {
            while !flag.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        stream.set_read_timeout(Some(Duration::from_secs(10))).ok();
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
                        // Time-to-first-byte: far beyond the old 150 ms window.
                        std::thread::sleep(ttfb);
                        let response = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\n\
                             Content-Length: {}\r\nConnection: close\r\n\r\n{}",
                            BODY.len(),
                            BODY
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
}

impl Drop for SlowServer {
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
            "15000",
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
fn slow_ttfb_document_still_reports_status_200() {
    let server = SlowServer::start(Duration::from_millis(400));
    let url = format!("http://127.0.0.1:{}/slow", server.port);
    let run = scrape(9850, &url);
    let rec = run.record();
    assert_eq!(run.code, Some(0), "exit code; stderr:\n{}", run.stderr);
    assert_eq!(
        rec["status"], 200,
        "a document we actually fetched must report its status (400 ms TTFB, \
         old 150 ms quiet window returned 0); record: {rec}"
    );
    assert!(
        rec["error"].is_null(),
        "a fetched page must not carry an error: {rec}"
    );
    let text = rec["text"].as_str().unwrap_or("");
    assert!(
        text.contains("wka42 slow ttfb fixture"),
        "the slow fixture body must be extracted: {text}"
    );
}

#[test]
fn genuine_network_failure_reports_status_zero_with_an_error() {
    // A port nobody listens on: bind, learn the port, drop the listener.
    let port = {
        let l = TcpListener::bind(("127.0.0.1", 0)).expect("bind probe");
        l.local_addr().expect("addr").port()
    };
    let url = format!("http://127.0.0.1:{port}/nothing");
    let run = scrape(9860, &url);
    let rec = run.record();
    assert_eq!(
        rec["status"], 0,
        "a connection failure must stay status 0: {rec}"
    );
    assert!(
        rec["error"].as_str().map(|e| !e.is_empty()).unwrap_or(false),
        "status 0 must be accompanied by an error, never a silent zero: {rec}"
    );
    assert_eq!(run.code, Some(1), "a transport failure exits 1: {rec}");
}
