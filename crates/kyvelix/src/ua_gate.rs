//! KYVELIX-WKA42 — discovery ↔ wire ↔ JS User-Agent agreement gate.
//!
//! WKA33 (2026-12-24) measured Chrome 131.0.6778.204 on this host: four
//! surfaces agree on the **reduced** UA (`Chrome/131.0.0.0`) — the raw wire
//! `User-Agent`, CDP `Browser.getVersion().userAgent`, `navigator.userAgent`,
//! and `/json/version`'s `User-Agent` — while the full build version reaches
//! only UA-CH high-entropy values. The engine matched three of those but
//! `/json/version` still advertised `Chrome/131.0.6778.33`, because
//! `cdp::Dispatcher::version_json` renders `BrowserVersion::default()` from
//! `core`. WKA33 reported it as a cross-ownership residual; WKA42 aligns
//! `core`'s `user_agent` and pins the agreement with this gate.
//!
//! The test boots a real engine **in-process** (`BootContext`, which is what
//! `main` does), serves a local fixture over real HTTP, drives one page
//! target over the same CDP WebSocket the scrape CLI uses, and asserts all
//! four surfaces report the persona's reduced UA — byte for byte.
//!
//! `Browser`/`Protocol-Version`/`V8-Version`/`WebKit-Version` do not derive
//! from the UA (Chrome's `Browser` keeps the full build version), so they are
//! asserted for shape only.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use clap::Parser;
use serde_json::{json, Value};

use crate::boot::BootContext;
use crate::cli::Cli;
use crate::scrape::cdp::CdpClient;

const FIXTURE_BODY: &str = "<!doctype html><html><head><title>wka42 ua</title></head>\
<body><p>wka42 user-agent agreement fixture</p></body></html>";

/// A tiny single-purpose HTTP server: records every request's headers and
/// answers 200 with [`FIXTURE_BODY`].
struct Fixture {
    port: u16,
    requests: Arc<std::sync::Mutex<Vec<HashMap<String, String>>>>,
    stop: Arc<AtomicBool>,
}

impl Fixture {
    fn start() -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind fixture server");
        listener
            .set_nonblocking(true)
            .expect("fixture listener nonblocking");
        let port = listener.local_addr().expect("fixture addr").port();
        let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let req_sink = Arc::clone(&requests);
        let stop_flag = Arc::clone(&stop);
        std::thread::spawn(move || {
            while !stop_flag.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        stream
                            .set_read_timeout(Some(Duration::from_secs(5)))
                            .ok();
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
                        let text = String::from_utf8_lossy(&buf).to_string();
                        let mut headers = HashMap::new();
                        for line in text.split("\r\n").skip(1) {
                            if line.is_empty() {
                                break;
                            }
                            if let Some((name, value)) = line.split_once(':') {
                                headers.insert(
                                    name.trim().to_ascii_lowercase(),
                                    value.trim().to_string(),
                                );
                            }
                        }
                        if !headers.is_empty() {
                            req_sink.lock().unwrap().push(headers);
                        }
                        let response = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\n\
                             Content-Length: {}\r\nConnection: close\r\n\r\n{}",
                            FIXTURE_BODY.len(),
                            FIXTURE_BODY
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
        Self {
            port,
            requests,
            stop,
        }
    }

    fn url(&self) -> String {
        format!("http://127.0.0.1:{}/fixture", self.port)
    }

    /// Every recorded `user-agent` header value.
    fn user_agents(&self) -> Vec<String> {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .filter_map(|h| h.get("user-agent").cloned())
            .collect()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

fn free_port() -> u16 {
    let l = TcpListener::bind(("127.0.0.1", 0)).expect("bind probe");
    l.local_addr().expect("probe addr").port()
}

/// GET `path` from a plain HTTP/1.1 socket; returns the full raw response.
fn http_get(port: u16, path: &str) -> Option<String> {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
    )
    .ok()?;
    let mut out = String::new();
    stream.read_to_string(&mut out).ok()?;
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

fn http_json(port: u16, path: &str) -> Option<Value> {
    let raw = http_get(port, path)?;
    let (_, body) = raw.split_once("\r\n\r\n")?;
    serde_json::from_str::<Value>(body.trim()).ok()
}

async fn evaluate_string(cdp: &mut CdpClient, sid: &str, expression: &str) -> Option<String> {
    let r = cdp
        .call(
            "Runtime.evaluate",
            json!({ "expression": expression, "returnByValue": true }),
            Some(sid),
        )
        .await
        .ok()?;
    r.get("result")
        .and_then(|x| x.get("value"))
        .and_then(Value::as_str)
        .map(str::to_string)
}

#[test]
fn wka42_discovery_wire_and_js_report_the_same_reduced_user_agent() {
    // Single source of truth: the persona's own UA (the reduced shape).
    let expected = fp::PersonaGenerator::new(fp::persona::PersonaProfile::Chrome131Win11, 0x5eed)
        .generate()
        .user_agent;
    assert!(
        expected.contains("Chrome/131.0.0.0 "),
        "persona UA must be the reduced form, got {expected}"
    );
    assert!(
        !expected.contains("131.0.6778"),
        "persona UA must not carry the full build version, got {expected}"
    );

    let fixture = Fixture::start();
    let page_url = fixture.url();
    let cdp_port = free_port();

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("test runtime");

    let (boot, discovery, version_ua, nav_ua) = rt.block_on(async {
        let cdp_port_arg = cdp_port.to_string();
        let cli = Cli::parse_from([
            "kyvelix",
            "--remote-debugging-port",
            cdp_port_arg.as_str(),
            "--js-backend",
            "quickjs",
            "--profile",
            "chrome131-win11",
            "--log-level",
            "off",
        ]);
        let boot = BootContext::new(cli, None).await.expect("engine boot");

        // The listener binds inside the spawned CDP task: poll discovery.
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut discovery = Value::Null;
        while Instant::now() < deadline {
            if let Some(v) = http_json(cdp_port, "/json/version") {
                discovery = v;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_ne!(discovery, Value::Null, "/json/version never answered");

        let ws_url = discovery["webSocketDebuggerUrl"]
            .as_str()
            .expect("discovery webSocketDebuggerUrl")
            .to_string();
        let mut cdp = CdpClient::connect(&ws_url).await.expect("CDP connect");
        cdp.set_timeouts(Duration::from_secs(20), Duration::from_secs(40));

        let version = cdp
            .call("Browser.getVersion", json!({}), None)
            .await
            .expect("Browser.getVersion");
        let version_ua = version["userAgent"].as_str().unwrap_or("").to_string();
        // `product` keeps the full build version (Chrome parity) — assert the
        // shape only, it is not derived from the UA.
        assert!(
            version["product"]
                .as_str()
                .unwrap_or("")
                .starts_with("Chrome/131."),
            "Browser.getVersion().product must stay a Chrome 131 build: {version}"
        );

        let target = cdp
            .call(
                "Target.createTarget",
                json!({ "url": "about:blank" }),
                None,
            )
            .await
            .expect("Target.createTarget")["targetId"]
            .as_str()
            .expect("targetId")
            .to_string();
        let sid = cdp
            .call(
                "Target.attachToTarget",
                json!({ "targetId": target, "flatten": true }),
                None,
            )
            .await
            .expect("Target.attachToTarget")["sessionId"]
            .as_str()
            .expect("sessionId")
            .to_string();
        for method in ["Runtime.enable", "Page.enable", "Network.enable"] {
            let _ = cdp.call(method, json!({}), Some(&sid)).await;
        }
        cdp.call("Page.navigate", json!({ "url": page_url }), Some(&sid))
            .await
            .expect("Page.navigate");

        // Wait until the fixture document is live, then read the JS surface.
        let mut nav_ua = String::new();
        let deadline = Instant::now() + Duration::from_secs(20);
        while Instant::now() < deadline {
            let probe = evaluate_string(
                &mut cdp,
                &sid,
                "(function(){try{return String(navigator.userAgent)+'|'+String(globalThis.location&&location.href||'');}catch(e){return '';}})()",
            )
            .await
            .unwrap_or_default();
            if let Some((ua, href)) = probe.split_once('|') {
                if href.contains("/fixture") {
                    nav_ua = ua.to_string();
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(!nav_ua.is_empty(), "navigator.userAgent never answered for the fixture");
        (boot, discovery, version_ua, nav_ua)
    });

    // (1) CDP discovery.
    let discovery_ua = discovery["User-Agent"].as_str().unwrap_or("");
    assert_eq!(
        discovery_ua, expected,
        "/json/version User-Agent must be the persona's reduced UA"
    );
    // Chrome-shaped, non-derivable fields (WKA33-measured values/shape).
    assert_eq!(discovery["Protocol-Version"], "1.3");
    assert!(discovery["Browser"]
        .as_str()
        .unwrap_or("")
        .starts_with("Chrome/131."));
    assert!(discovery["webSocketDebuggerUrl"]
        .as_str()
        .unwrap_or("")
        .starts_with(&format!("ws://127.0.0.1:{cdp_port}/devtools/browser/")));

    // (2) Browser.getVersion (the surface Playwright/Puppeteer read).
    assert_eq!(version_ua, expected, "Browser.getVersion().userAgent must agree");

    // (3) The wire: every request the fixture server saw carried the same UA.
    let wire = fixture.user_agents();
    assert!(!wire.is_empty(), "the fixture server saw no request");
    for ua in &wire {
        assert_eq!(ua.as_str(), expected.as_str(), "wire User-Agent must agree");
    }

    // (4) JS.
    assert_eq!(nav_ua, expected, "navigator.userAgent must agree");

    // All four surfaces agree with each other, not just with `expected`.
    assert_eq!(discovery_ua, version_ua);
    assert_eq!(version_ua, nav_ua);
    assert_eq!(nav_ua, wire[0]);

    drop(boot);
    drop(rt);
}
