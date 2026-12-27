//! KYVELIX-WKA111 — the blocked-page JSONL contract.
//!
//! User-reported defect: a `403` block page's prose was emitted in `text`,
//! indistinguishable from content ("KY-BRO returns CSS text from the block
//! page as extracted content"). Detection already worked (`blocked:true`,
//! `reason:"http-status-403"`), but the record still looked like a scrape.
//!
//! The contract this test pins, for **both** extraction paths:
//!
//! * `blocked == true` ⇒ `text == ""`, `text_len == 0`,
//!   `text_is_block_page == true`, and the block page's prose (capped, folded,
//!   CSS-free) in `block_page_text` (≤ 500 chars).
//! * `block_class` is the normalized semantic class (`blocked_by_site` for a
//!   plain 403 / vendor WAF shell), beside the specific `reason`.
//! * No CSS ever reaches `text` or `block_page_text`: the fixture carries
//!   `<style>` in `<head>`, `<style>` in `<body>`, an inline ` style="…"`
//!   attribute and an `@media` block.
//!
//! Arms: the tier-0 native path (`KYVELIX_NATIVE_FASTPATH_MIN=0` makes the
//! sufficiency gate skip page JS) and the escalated path (the default 16 KiB
//! deferral crossover keeps a small fixture on the JS path).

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

/// The CSS the block page carries. Every marker is one the contract forbids
/// in `text`/`block_page_text`.
const CSS_HEAD: &str = "<style>body{font-family:'SecretHeadFont',sans-serif;margin:0}\
@media screen and (max-width:600px){.x{display:none}}.y{color:#ff0000}</style>";
const CSS_BODY: &str = "<style>@media print{.z{font-family:'SecretBodyFont'}}</style>";
const INLINE_STYLE: &str = "font-family:'InlineFace';color:#123456";

/// > 200 visible chars so the tier-0 sufficiency gate can make its own call.
const PROSE: &str = "<h1>You've been blocked</h1>\
<p style=\"InlineStyleSlot\">Your request was blocked by our network security \
policy. Please log in or contact support to continue. This page exists so the \
tier-0 sufficiency gate has enough server-rendered text to make its own \
decision, which is the arm where the native arena extraction is the product \
and no page script ever runs.</p>\
<div class=\"y\" style=\"margin:4px\">Reference code: 18.abcdef</div>\
<p>If you believe this is a mistake, file a ticket with the reference code \
above and our support team will review the request. Repeated attempts from \
the same address may extend the block duration.</p>";

fn block_page(with_script: bool) -> String {
    let script = if with_script {
        "<script>window.__w=1;</script>"
    } else {
        ""
    };
    format!(
        "<!doctype html><html><head><title>Access denied</title>{CSS_HEAD}{script}\
         </head><body>{CSS_BODY}{}</body></html>",
        PROSE.replace("InlineStyleSlot", INLINE_STYLE)
    )
}

fn ok_page() -> String {
    "<!doctype html><html><head><title>Example</title></head><body>\
     <h1>Example Domain</h1><p>This domain is for use in illustrative examples \
     in documents. You may use this domain in literature without prior \
     coordination or asking for permission.</p></body></html>"
        .to_string()
}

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
                        let path = req.split_whitespace().nth(1).unwrap_or("/").to_string();
                        let (status, body) = match path.as_str() {
                            p if p.starts_with("/block403script") => {
                                ("403 Forbidden", block_page(true))
                            }
                            p if p.starts_with("/block403") => ("403 Forbidden", block_page(false)),
                            p if p.starts_with("/ok200") => ("200 OK", ok_page()),
                            _ => ("404 Not Found", "not found".to_string()),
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
    /// The per-URL record for `url` (the JSONL also carries a summary line).
    fn record(&self, url: &str) -> Value {
        for line in self.stdout.lines() {
            let line = line.trim();
            if !line.starts_with('{') {
                continue;
            }
            if let Ok(v) = serde_json::from_str::<Value>(line) {
                if v.get("url").and_then(Value::as_str) == Some(url) {
                    return v;
                }
            }
        }
        panic!("no JSON record for {url} on stdout:\n{}", self.stdout);
    }

    fn summary(&self) -> Value {
        for line in self.stdout.lines().rev() {
            let line = line.trim();
            if !line.starts_with('{') {
                continue;
            }
            if let Ok(v) = serde_json::from_str::<Value>(line) {
                if v.get("summary").and_then(Value::as_bool) == Some(true) {
                    return v;
                }
            }
        }
        panic!("no summary line on stdout:\n{}", self.stdout);
    }
}

fn scrape(port_base: u16, urls: &[String], fastpath_min_zero: bool) -> Run {
    let port_base = port_base.to_string();
    let mut cmd = Command::new(bin());
    cmd.arg("scrape");
    for u in urls {
        cmd.arg(u);
    }
    cmd.args([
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
    .env_remove("KYVELIX_NATIVE_FASTPATH_MIN");
    if fastpath_min_zero {
        // The tier-0 skip is normally gated on a 16 KiB document; zero makes
        // the small fixture take the native (arena) route as well.
        cmd.env("KYVELIX_NATIVE_FASTPATH_MIN", "0");
    }
    let mut child = cmd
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

/// The whole blocked-record contract, asserted in one place so both arms
/// (tier-0 and escalated) cannot drift apart.
fn assert_blocked_contract(rec: &Value) {
    assert_eq!(rec["blocked"], true, "a 403 must be blocked: {rec}");
    let reason = rec["reason"].as_str().unwrap_or_else(|| {
        panic!("a blocked record carries a specific reason: {rec}");
    });
    assert!(
        !reason.is_empty(),
        "a blocked record carries a reason: {rec}"
    );
    assert_eq!(
        rec["block_class"], "blocked_by_site",
        "the normalized class must be blocked_by_site: {rec}"
    );
    assert_eq!(
        rec["text_is_block_page"], true,
        "a blocked record must flag its (empty) text: {rec}"
    );
    assert_eq!(
        rec["text"], "",
        "a block page is NOT content — `text` must be empty: {rec}"
    );
    assert_eq!(
        rec["text_len"], 0,
        "`text_len` must match the empty `text`: {rec}"
    );
    let diag = rec["block_page_text"]
        .as_str()
        .unwrap_or_else(|| panic!("block_page_text must carry the prose: {rec}"));
    assert!(
        diag.contains("You've been blocked"),
        "the diagnostic keeps the prose for the operator: {diag}"
    );
    assert!(
        diag.chars().count() <= 500,
        "the diagnostic is capped at 500 chars ({} here)",
        diag.chars().count()
    );
    for (marker, bad) in [
        ("{", diag.contains('{')),
        ("}", diag.contains('}')),
        ("@media", diag.to_ascii_lowercase().contains("@media")),
        (
            "font-family",
            diag.to_ascii_lowercase().contains("font-family"),
        ),
        ("SecretHeadFont", diag.contains("SecretHeadFont")),
        ("SecretBodyFont", diag.contains("SecretBodyFont")),
        ("InlineFace", diag.contains("InlineFace")),
    ] {
        assert!(!bad, "CSS leaked into block_page_text ({marker}): {diag}");
    }
}

#[test]
fn tier0_native_block_page_is_not_emitted_as_content() {
    let fixture = Fixture::start();
    let url = fixture.url("/block403");
    let run = scrape(9130, std::slice::from_ref(&url), true);
    let rec = run.record(&url);
    assert!(
        rec["engine_reason"]
            .as_str()
            .unwrap_or("")
            .contains("tier-0 text-first"),
        "this arm must take the tier-0 native path (no page JS): {rec}"
    );
    // The status tap (the `Network.responseReceived` half) is cdp-owned and can
    // be missed on a slow debug build; the *contract* below must hold either
    // way. The classification is still the site refusing us.
    assert_blocked_contract(&rec);
    assert!(
        matches!(
            rec["reason"].as_str().unwrap_or(""),
            "http-status-403" | "title-keyword:access denied"
        ),
        "the tier-0 arm classifies by status or by the refusal title: {rec}"
    );
    assert_eq!(
        run.code,
        Some(3),
        "blocked runs exit 3; stderr:\n{}",
        run.stderr
    );
}

#[test]
fn escalated_block_page_is_not_emitted_as_content() {
    let fixture = Fixture::start();
    let url = fixture.url("/block403script");
    let run = scrape(9131, std::slice::from_ref(&url), false);
    let rec = run.record(&url);
    assert!(
        !rec["engine_reason"]
            .as_str()
            .unwrap_or("")
            .contains("tier-0"),
        "this arm must take the escalated (page JS) path: {rec}"
    );
    assert_blocked_contract(&rec);
    // On the escalated path the JS probe answers the status, so the specific
    // reason is deterministic.
    assert_eq!(rec["status"], 403, "the wire status stays reported: {rec}");
    assert_eq!(
        rec["reason"], "http-status-403",
        "the specific reason stays the vendor-free status: {rec}"
    );
    assert_eq!(
        run.code,
        Some(3),
        "blocked runs exit 3; stderr:\n{}",
        run.stderr
    );
}

#[test]
fn a_200_content_page_keeps_its_text_and_has_no_block_metadata() {
    let fixture = Fixture::start();
    let blocked = fixture.url("/block403");
    let ok = fixture.url("/ok200");
    // Both URLs in one run so the summary can be checked as well.
    let run = scrape(9132, &[blocked.clone(), ok.clone()], false);
    let rec = run.record(&ok);
    assert_eq!(rec["status"], 200, "{rec}");
    assert_eq!(rec["blocked"], false, "{rec}");
    assert_eq!(rec["text_is_block_page"], false, "{rec}");
    assert!(rec["block_class"].is_null(), "{rec}");
    assert!(rec["block_page_text"].is_null(), "{rec}");
    let text = rec["text"].as_str().unwrap_or("");
    assert!(
        text.contains("illustrative examples"),
        "an unblocked page keeps its text: {rec}"
    );
    assert_eq!(
        rec["text_len"].as_u64().unwrap_or(0),
        text.chars().count() as u64,
        "text_len matches the text for a content page: {rec}"
    );
    assert_blocked_contract(&run.record(&blocked));

    // The summary: blocked text is excluded from `text_bytes`, and the
    // semantic histogram names the class.
    let summary = run.summary();
    assert_eq!(summary["blocked"], 1, "{summary}");
    assert_eq!(
        summary["by_block_semantic"]["blocked_by_site"], 1,
        "{summary}"
    );
    assert_eq!(
        summary["text_bytes"].as_u64().unwrap_or(0),
        text.len() as u64,
        "only the content page contributes text bytes: {summary}"
    );
    assert_eq!(
        summary["by_block_class"]["http-status-403"], 1,
        "the legacy reason histogram is unchanged: {summary}"
    );
}
