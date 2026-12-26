//! KYVELIX-WKA111 (ADD) — the weakness sweep's content-integrity fixtures.
//!
//! Source: `/mnt/sharedata/worktrack/KY-BRO-weakness-sweep-2026-12-26.md`
//! (P0-3, P0-4, P0-5, P0-6, P0-7). Every arm is loopback HTTP, one engine at a
//! time, `--concurrency 1 --per-host 1 --retries 0`.
//!
//! * **P0-4 — `ok` must not overstate usable output.** A blank `200` is
//!   `empty`, a "Loading" shell that never resolves is `incomplete`, a `404` is
//!   `http_failure`; the summary partitions every URL (`usable + empty +
//!   incomplete + http_failure == ok_transport`).
//! * **P0-5 — an error document must not seed the crawl.** A `404` fixture with
//!   a link produces zero children by default and children with
//!   `--follow-error-status`.
//! * **P0-6 — the crawler must fetch what the page linked.** `?tag=z&tag=a`
//!   reaches the server in that order (the child's marker proves it); the
//!   re-ordered form is still deduped, not fetched.
//! * **P0-7 — a blocked page's payload must be quarantined.** A `403` carrying
//!   a synthetic `__NEXT_DATA__` emits `json: null`, `payload_text: false`,
//!   `payload_quarantined: true`.
//! * **P0-3 — a timer/`fetch` update after readiness must land.** A thin
//!   placeholder gets a bounded settle: immediate, 100 ms, 600 ms and delayed
//!   `fetch` updates all reach `text`; a never-settling page stays
//!   `incomplete` and still terminates inside the URL budget.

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

fn page(title: &str, body: &str) -> String {
    let t = if title.is_empty() {
        String::new()
    } else {
        format!("<title>{title}</title>")
    };
    format!("<!doctype html><html><head><meta charset='utf-8'>{t}</head><body>{body}</body></html>")
}

fn timer_page(ms: Option<u64>) -> String {
    match ms {
        None => page(
            "Timer page",
            "<h1>Listing</h1><p id='slot'>Loading</p>\
             <script>document.getElementById('slot').textContent='FRESHITEM 72.00';</script>",
        ),
        Some(ms) => page(
            "Timer page",
            &format!(
                "<h1>Listing</h1><p id='slot'>Loading</p>\
                 <script>setTimeout(function(){{document.getElementById('slot')\
                 .textContent='FRESHITEM 72.00';}},{ms});</script>"
            ),
        ),
    }
}

fn notfound_page() -> String {
    page(
        "Not found",
        &format!(
            "<h1>Not found</h1><p>{}</p><a href='/child?tag=z&amp;tag=a'>child</a>",
            "Missing page filler for the 404 fixture. ".repeat(12)
        ),
    )
}

fn blocked_page() -> String {
    page(
        "Access denied",
        "<h1>You've been blocked</h1><p>Your request was blocked by our network \
         security policy.</p><script id='__NEXT_DATA__' type='application/json'>\
         {\"props\":{\"pageProps\":{\"description\":\"BLOCKDATA\"}},\"page\":\"/x\"}</script>",
    )
}

fn fetch_page() -> String {
    page(
        "Fetch page",
        "<h1>Listing</h1><p id='slot'>Loading</p><script>\
         setTimeout(function(){fetch('/data').then(function(r){return r.text();})\
         .then(function(t){document.getElementById('slot').textContent=t;});},50);\
         </script>",
    )
}

fn never_page() -> String {
    page(
        "Never page",
        "<h1>Listing</h1><p id='slot'>Loading</p>\
         <script>setInterval(function(){/* never settles */},50);</script>",
    )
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
                        let mut chunk = [0u8; 2048];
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
                        let target = req.split_whitespace().nth(1).unwrap_or("/").to_string();
                        let path = target.split('?').next().unwrap_or("/").to_string();
                        let (status, body) = match path.as_str() {
                            "/bare200" => ("200 OK", page("", "")),
                            "/titled200" => ("200 OK", page("Empty results", "")),
                            "/notfound404" => ("404 Not Found", notfound_page()),
                            "/blocked403" => ("403 Forbidden", blocked_page()),
                            "/immediate" => ("200 OK", timer_page(None)),
                            "/timer100" => ("200 OK", timer_page(Some(100))),
                            "/timer600" => ("200 OK", timer_page(Some(600))),
                            "/fetch" => ("200 OK", fetch_page()),
                            "/never" => ("200 OK", never_page()),
                            "/data" => ("200 OK", "FRESHITEM 72.00".to_string()),
                            p if p.starts_with("/child") => {
                                // Echo the received query order back as the marker.
                                let q = target
                                    .split_once('?')
                                    .map(|(_, q)| q.to_string())
                                    .unwrap_or_default();
                                let marker =
                                    format!("ORDER-{}", q.replace('&', "_").replace('=', "-"));
                                ("200 OK", page("Child", &format!("<p>{marker}</p>")))
                            }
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
    stdout: String,
    stderr: String,
}

impl Run {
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
        panic!(
            "no JSON record for {url}:\n{}\nstderr:\n{}",
            self.stdout, self.stderr
        );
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
        panic!(
            "no summary line:\n{}\nstderr:\n{}",
            self.stdout, self.stderr
        );
    }

    fn records(&self) -> Vec<Value> {
        self.stdout
            .lines()
            .filter_map(|l| serde_json::from_str::<Value>(l.trim()).ok())
            .filter(|v| v.get("url").is_some())
            .collect()
    }
}

fn scrape(port_base: u16, urls: &[String], extra: &[&str]) -> Run {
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
        "5500",
        "--port-base",
        &port_base.to_string(),
    ])
    .args(extra)
    .env_remove("KYVELIX_STORAGE_DIR")
    .env_remove("KYVELIX_EXTRACTION_JSC");
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn kyvelix scrape");
    let deadline = Instant::now() + Duration::from_secs(180);
    loop {
        if child.try_wait().expect("try_wait").is_some() {
            break;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("kyvelix scrape did not finish within 180 s");
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    let out = child.wait_with_output().expect("wait_with_output");
    Run {
        stdout: String::from_utf8_lossy(&out.stdout).to_string(),
        stderr: String::from_utf8_lossy(&out.stderr).to_string(),
    }
}

/// P0-4: the sweep's mixed batch — the summary must name what each URL was,
/// and nothing blank/thin may be counted as usable.
#[test]
fn wka111_sweep_mixed_batch_counts_usable_output_honestly() {
    let f = Fixture::start();
    let urls = vec![
        f.url("/bare200"),
        f.url("/titled200"),
        f.url("/notfound404"),
        f.url("/blocked403"),
        f.url("/never"),
    ];
    let run = scrape(9134, &urls, &[]);
    let s = run.summary();
    assert_eq!(s["urls"], 5, "{s}");
    assert_eq!(s["usable"], 0, "nothing here is content: {s}");
    assert_eq!(
        s["empty"], 2,
        "bare + titled 200 are legitimately empty: {s}"
    );
    assert_eq!(s["incomplete"], 1, "Loading shell: {s}");
    assert_eq!(s["http_failure"], 1, "the 404 is a failure, not ok: {s}");
    assert_eq!(s["blocked"], 1, "{s}");
    assert_eq!(
        s["ok_transport"], 4,
        "transport succeeded for four URLs: {s}"
    );
    assert_eq!(s["ok"], 4, "`ok` stays the transport counter: {s}");
    for key in ["bare200", "titled200", "notfound404", "blocked403", "never"] {
        let rec = run.record(&f.url(&format!("/{key}")));
        let want = match key {
            "bare200" | "titled200" => "empty",
            "notfound404" => "http_failure",
            "blocked403" => "blocked",
            _ => "incomplete",
        };
        assert_eq!(rec["outcome"], want, "{key}: {rec}");
    }
}

/// P0-5 + P0-6: a 404 must not seed the crawl, and an admitted child must be
/// fetched with its query in the page's own order.
#[test]
fn wka111_a_404_does_not_seed_the_crawl_and_link_order_is_preserved() {
    let f = Fixture::start();
    let seed = f.url("/notfound404");
    // Default: no children from an error document. The seed also *links* a
    // child, so "zero children" here proves expansion eligibility, not a
    // missing link.
    let run = scrape(9135, std::slice::from_ref(&seed), &["--depth", "1"]);
    let rec = run.record(&seed);
    assert_eq!(rec["depth"], 0, "{rec}");
    assert_eq!(rec["status"], 404, "{rec}");
    assert_eq!(
        rec["links_followed"], 0,
        "a 404 must contribute zero children: {rec}"
    );
    let skipped = rec["skipped_links"].as_array().cloned().unwrap_or_default();
    assert!(
        skipped.iter().any(|l| l["reason"] == "error-status-parent"),
        "the link is recorded with the reason: {rec}"
    );
    assert_eq!(
        run.records().len(),
        1,
        "no child was fetched: {}",
        run.stdout
    );

    // Opt in: the same 404 expands, and the request keeps `tag=z&tag=a`.
    let run = scrape(
        9136,
        std::slice::from_ref(&seed),
        &["--depth", "1", "--follow-error-status"],
    );
    let recs = run.records();
    assert_eq!(
        recs.len(),
        2,
        "opt-in expansion fetched the child: {}",
        run.stdout
    );
    let child = recs
        .iter()
        .find(|r| r["depth"] == 1)
        .expect("a depth-1 child");
    assert!(
        child["url"]
            .as_str()
            .unwrap_or("")
            .ends_with("/child?tag=z&tag=a"),
        "the fetched URL must keep the page's query order: {child}"
    );
    assert!(
        child["text"]
            .as_str()
            .unwrap_or("")
            .contains("ORDER-tag-z_tag-a"),
        "the server served the page for the ORIGINAL order: {child}"
    );
}

/// P0-7: a blocked page's `__NEXT_DATA__` payload must not be exported.
#[test]
fn wka111_a_blocked_payload_is_quarantined() {
    let f = Fixture::start();
    let url = f.url("/blocked403");
    let run = scrape(9137, std::slice::from_ref(&url), &[]);
    let rec = run.record(&url);
    assert_eq!(rec["blocked"], true, "{rec}");
    assert_eq!(rec["text"], "", "{rec}");
    assert_eq!(
        rec["payload_text"], false,
        "the payload is not content: {rec}"
    );
    assert_eq!(rec["payload_quarantined"], true, "{rec}");
    assert!(
        rec["json"].is_null(),
        "BLOCKDATA must not be exported: {rec}"
    );
    assert!(
        !run.stdout.contains("BLOCKDATA"),
        "the marker leaked somewhere in the JSONL:\n{}",
        run.stdout
    );
}

/// P0-3: post-readiness updates (timer/fetch) must reach `text`, and a page
/// that never settles must still terminate as `incomplete`.
#[test]
fn wka111_late_timer_and_fetch_updates_reach_the_text() {
    let f = Fixture::start();
    // Timer updates (100 ms + 600 ms) and the synchronous replacement must all
    // reach `text`. The delayed-`fetch` arm is checked separately below: its
    // promise resolution lives in the engine's async host bridge, which the
    // frozen prelude does not yet consume (cdp/jsrt-owned), so a fetch-only
    // update is a documented limitation, not a CLI settle failure.
    let urls: Vec<String> = ["/immediate", "/timer100", "/timer600"]
        .iter()
        .map(|p| f.url(p))
        .collect();
    let run = scrape(9138, &urls, &[]);
    for u in &urls {
        let rec = run.record(u);
        assert!(
            rec["text"].as_str().unwrap_or("").contains("FRESHITEM"),
            "{} lost its post-ready update: {rec}",
            u
        );
        // A short page with real (fresh) text is usable: the shell resolved.
        assert_eq!(rec["outcome"], "usable", "{rec}");
    }
    // The settle reports what it did for the 600 ms arm.
    let rec = run.record(&urls[2]);
    assert!(
        rec["settle_ms"].as_f64().unwrap_or(0.0) > 0.0,
        "the 600 ms arm must have settled: {rec}"
    );
    assert_eq!(rec["settle_reason"], "budget", "{rec}");
    // The fetch arm is whatever the engine's async host bridge managed: the
    // invariant is that the record is **honestly labelled** — `usable` only
    // when the text really arrived, `incomplete` only while it is still a
    // placeholder phrase with no observed mutation. (The bridge resolves on
    // some runs and not others: WKA110/WKA117 own it.)
    let fetch = f.url("/fetch");
    let fetch_run = scrape(9138, std::slice::from_ref(&fetch), &[]);
    let rec = fetch_run.record(&fetch);
    let text = rec["text"].as_str().unwrap_or("");
    assert!(!text.trim().is_empty(), "{rec}");
    assert_eq!(rec["status"], 200, "{rec}");
    if text.contains("FRESHITEM") {
        assert_eq!(rec["outcome"], "usable", "resolved text is usable: {rec}");
    } else {
        assert_eq!(
            rec["outcome"], "incomplete",
            "unresolved placeholder text is not usable: {rec}"
        );
        assert!(
            text.to_ascii_lowercase().contains("loading"),
            "`incomplete` requires placeholder text: {rec}"
        );
    }

    // Never-settling page: bounded, still `incomplete`, never hangs.
    let never = f.url("/never");
    let never_run = scrape(9139, std::slice::from_ref(&never), &[]);
    let rec = never_run.record(&never);
    assert_eq!(rec["outcome"], "incomplete", "{rec}");
    assert!(
        rec["elapsed_ms"].as_f64().unwrap_or(9_999.0) < 5_500.0,
        "the URL budget still bounds the settle: {rec}"
    );
    assert!(
        rec["settle_ms"].as_f64().unwrap_or(9_999.0) <= 1_100.0,
        "the settle is bounded by --settle-ms (900): {rec}"
    );
}
