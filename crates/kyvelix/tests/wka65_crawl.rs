//! KYVELIX-WKA65 — crawl mode (`--follow`/`--depth`) against a local site.
//!
//! The unit tests for URL normalisation, the frontier and the host rules live in
//! `src/scrape/crawl.rs`; this file is the *live* proof: a real `kyvelix scrape`
//! run against a fixture site of ~20 pages (two loopback hosts, so per-host
//! politeness is observable) that links to itself, to the other host, to a
//! blocked page, to a 404 and to `mailto:`/`javascript:`/`tel:`.
//!
//! What is asserted, end to end:
//!
//! * **depth** — `--depth 1` yields exactly one level below the seed and names
//!   every deeper link `max-depth`;
//! * **dedupe** — `/dup?b=2&a=1`, `/dup?a=1&b=2` and `/a1#frag` collapse onto
//!   the page already seen;
//! * **blocked parents are not expanded** — a WAF page keeps its links (as
//!   `blocked-parent`) and the fixture shows they were never requested;
//! * **off-site needs `--allow-host`** — `same-host` refuses the other loopback
//!   host, `all` accepts it only through the allow-list (`denied.invalid` stays
//!   refused even under `all`);
//! * **per-host limits hold across the crawl** — with `--per-host 1` no host
//!   ever has two document requests in flight, while two hosts do overlap (so
//!   the limit is per host, not global), and a page discovered on host A but
//!   living on host B counts against B;
//! * **`--max-pages`** stops cleanly, and the JSONL/summary counts match.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value;

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_kyvelix")
}

/// One document request the fixture served.
#[derive(Clone, Debug)]
struct Req {
    /// Which loopback host the connection arrived on (`127.0.0.1`/`127.0.0.2`).
    host: &'static str,
    /// Request path, query stripped.
    path: String,
    start: Instant,
    end: Instant,
}

/// A two-host fixture site.
struct Fleet {
    stop: Arc<AtomicBool>,
    log: Arc<Mutex<Vec<Req>>>,
    a_port: u16,
    b_port: u16,
}

impl Fleet {
    /// `hold_a` / `hold_b` are per-host response delays: a long hold on host B
    /// makes "did host A and host B run concurrently?" measurable without
    /// depending on two engine boots finishing microseconds apart.
    fn start(hold_a: Duration, hold_b: Duration) -> Self {
        let a = TcpListener::bind(("127.0.0.1", 0)).expect("bind 127.0.0.1");
        let b = TcpListener::bind(("127.0.0.2", 0)).expect("bind 127.0.0.2");
        let a_port = a.local_addr().unwrap().port();
        let b_port = b.local_addr().unwrap().port();
        let stop = Arc::new(AtomicBool::new(false));
        let log = Arc::new(Mutex::new(Vec::new()));
        for (listener, host, hold) in [(a, "127.0.0.1", hold_a), (b, "127.0.0.2", hold_b)] {
            let stop = Arc::clone(&stop);
            let log = Arc::clone(&log);
            std::thread::spawn(move || serve(listener, host, b_port, hold, stop, log));
        }
        Fleet {
            stop,
            log,
            a_port,
            b_port,
        }
    }
}

impl Drop for Fleet {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

impl Fleet {
    fn url(&self, host: &str, path: &str) -> String {
        let port = if host == "127.0.0.2" {
            self.b_port
        } else {
            self.a_port
        };
        format!("http://{host}:{port}{path}")
    }

    fn requests(&self) -> Vec<Req> {
        self.log.lock().unwrap().clone()
    }

    fn hits(&self, host: &str, path: &str) -> usize {
        self.requests()
            .iter()
            .filter(|r| r.host == host && r.path == path)
            .count()
    }
}

// ---------------------------------------------------------------------------
// Fixture server
// ---------------------------------------------------------------------------

/// A Cloudflare-shaped managed challenge (`403`, script-dominated).
const BLOCKED_BODY: &str = "<!doctype html><html><head><title>Just a moment...</title></head>\
<body><h1>Checking your browser</h1><p>Enable JavaScript and cookies to continue</p>\
<a href=\"/wall-next\">continue</a>\
<script>window.cf_chl_opt={cvId:'3'};</script>\
<script src=\"/cdn-cgi/challenge-platform/h/b/orchestrate/managed/v1\"></script></body></html>";

/// ~500 characters of prose so every page clears the tier-0 sufficiency gate
/// (the fixture is text-first, so the engine never has to run page JS).
const PROSE: &str = "The quick brown fox jumps over the lazy dog while the \
fixture server counts every request it serves. This paragraph exists only to \
give the page enough server-rendered text that tier zero extraction can answer \
without materialising a JavaScript DOM, which keeps the crawl fast and keeps \
the test measuring the crawler rather than the engine. Every page in this \
fixture carries the same paragraph and a different link list, so the text is \
never empty and the only thing that varies is the graph the crawler walks.";

fn leaf_page(title: &str, links: &[(&str, &str)]) -> String {
    let mut body = format!(
        "<!doctype html><html><head><title>{title}</title></head><body>\
         <h1>{title}</h1><p>{PROSE}</p><ul>"
    );
    for (href, text) in links {
        body.push_str(&format!("<li><a href=\"{href}\">{text}</a></li>"));
    }
    body.push_str("</ul></body></html>");
    body
}

/// The seed page: every link class the crawler must classify.
fn root_page(b_port: u16) -> String {
    leaf_page(
        "KY WKA65 fixture root",
        &[
            ("/a1", "same host a1"),
            ("/a2", "same host a2"),
            ("/dup?b=2&a=1", "duplicate b-then-a"),
            ("/dup?a=1&b=2", "duplicate a-then-b"),
            ("/a1#frag", "same page, fragment"),
            ("/blocked", "walled page"),
            ("/broken", "missing page"),
            ("mailto:ops@example.test", "mail"),
            ("javascript:void(0)", "js"),
            ("tel:+1555000", "tel"),
            (
                &format!("http://127.0.0.2:{b_port}/off1"),
                "other host off1",
            ),
            (
                &format!("http://127.0.0.2:{b_port}/off2"),
                "other host off2",
            ),
            ("http://denied.invalid/x", "not allowed"),
        ],
    )
}

/// `(status line, body)` for one request path (query stripped).
fn respond(path: &str, b_port: u16) -> (&'static str, String) {
    match path {
        "/" => ("200 OK", root_page(b_port)),
        "/a1" => ("200 OK", leaf_page("a1", &[("/a1-next", "deeper one")])),
        "/a2" => ("200 OK", leaf_page("a2", &[("/a2-next", "deeper two")])),
        "/dup" => ("200 OK", leaf_page("dup", &[("/dup-next", "deeper dup")])),
        "/off1" => (
            "200 OK",
            leaf_page("off1", &[("/off1-next", "deeper off1")]),
        ),
        "/off2" => (
            "200 OK",
            leaf_page("off2", &[("/off2-next", "deeper off2")]),
        ),
        "/blocked" => ("403 Forbidden", BLOCKED_BODY.to_string()),
        "/broken" => (
            "404 Not Found",
            "<!doctype html><html><head><title>Not found</title></head><body>\
             <h1>Not found</h1><p>There is no page at this address.</p></body></html>"
                .to_string(),
        ),
        // Every `/…-next` page exists (it must, if a depth 2 test ever walks
        // here), but it carries no links of its own.
        p if p.ends_with("-next") => ("200 OK", leaf_page(p.trim_start_matches('/'), &[])),
        _ => (
            "404 Not Found",
            "<!doctype html><html><head><title>Not found</title></head><body>\
             <h1>Not found</h1></body></html>"
                .to_string(),
        ),
    }
}

fn serve(
    listener: TcpListener,
    host: &'static str,
    b_port: u16,
    hold: Duration,
    stop: Arc<AtomicBool>,
    log: Arc<Mutex<Vec<Req>>>,
) {
    listener.set_nonblocking(true).ok();
    while !stop.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((mut stream, _)) => {
                let start = Instant::now();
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
                // A socket that never sent a request (the engine's origin
                // preconnect/prewarm opens one and abandons it) is not a
                // request we served: counting it as `/` would corrupt both the
                // per-path counts and the concurrency measurement.
                if buf.is_empty() {
                    continue;
                }
                let req = String::from_utf8_lossy(&buf).to_string();
                let Some(raw_path) = req.split_whitespace().nth(1).map(str::to_string) else {
                    continue;
                };
                let path = raw_path.split(['?', '#']).next().unwrap_or("/").to_string();
                if !hold.is_zero() {
                    std::thread::sleep(hold);
                }
                let (status, body) = respond(&path, b_port);
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.flush();
                log.lock().unwrap().push(Req {
                    host,
                    path,
                    start,
                    end: Instant::now(),
                });
            }
            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(2));
            }
            Err(_) => break,
        }
    }
}

/// Maximum number of requests in flight at once, over the selected subset.
fn max_overlap(reqs: &[Req], keep: impl Fn(&Req) -> bool) -> usize {
    let mut events: Vec<(Instant, i32)> = Vec::new();
    for r in reqs.iter().filter(|r| keep(r)) {
        events.push((r.start, 1));
        events.push((r.end, -1));
    }
    events.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));
    let (mut cur, mut peak) = (0i32, 0i32);
    for (_, d) in events {
        cur += d;
        peak = peak.max(cur);
    }
    peak as usize
}

// ---------------------------------------------------------------------------
// Running the CLI
// ---------------------------------------------------------------------------

struct Run {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

impl Run {
    /// Every per-page record, in emission (completion) order.
    fn records(&self) -> Vec<Value> {
        self.stdout
            .lines()
            .filter_map(|l| serde_json::from_str::<Value>(l.trim()).ok())
            .filter(|v| v.get("url").is_some())
            .collect()
    }

    fn summary(&self) -> Value {
        self.stdout
            .lines()
            .filter_map(|l| serde_json::from_str::<Value>(l.trim()).ok())
            .find(|v| v.get("summary").is_some())
            .unwrap_or_else(|| {
                panic!(
                    "no summary line on stdout:\n{}\n{}",
                    self.stdout, self.stderr
                )
            })
    }

    fn find(&self, suffix: &str) -> Value {
        self.records()
            .into_iter()
            .find(|r| r["url"].as_str().unwrap_or("").ends_with(suffix))
            .unwrap_or_else(|| {
                panic!(
                    "no record ending with {suffix}:\n{}\n{}",
                    self.stdout, self.stderr
                )
            })
    }
}

fn scrape(port_base: u16, urls: &[String], extra: &[&str]) -> Run {
    let port_base = port_base.to_string();
    let mut cmd = Command::new(bin());
    cmd.arg("scrape");
    for u in urls {
        cmd.arg(u);
    }
    cmd.args([
        "--js-backend",
        "quickjs",
        "--timeout-ms",
        "30000",
        "--retries",
        "0",
        "--port-base",
        port_base.as_str(),
    ]);
    cmd.args(extra);
    cmd.env_remove("KYVELIX_STORAGE_DIR")
        .env_remove("KYVELIX_EXTRACTION_JSC")
        .env_remove("KYVELIX_NAV_DEADLINE_MS")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().expect("spawn kyvelix scrape");
    let deadline = Instant::now() + Duration::from_secs(240);
    loop {
        if child.try_wait().expect("try_wait").is_some() {
            break;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("kyvelix scrape crawl did not finish within 240 s");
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

/// How many skipped links of `rec` carry `reason`.
fn skips(rec: &Value, reason: &str) -> usize {
    rec["skipped_links"]
        .as_array()
        .map(|a| a.iter().filter(|s| s["reason"] == reason).count())
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

/// Depth, dedupe, the skip vocabulary, blocked parents and the JSONL counts —
/// one `--depth 1 --follow same-host` run.
#[test]
fn wka65_depth_dedupe_and_skip_reasons() {
    let fleet = Fleet::start(Duration::ZERO, Duration::ZERO);
    let root = fleet.url("127.0.0.1", "/");
    let run = scrape(
        11300,
        &[root.clone()],
        &[
            "--follow",
            "same-host",
            "--depth",
            "1",
            "--concurrency",
            "2",
            "--per-host",
            "1",
        ],
    );
    let recs = run.records();
    assert_eq!(recs.len(), 6, "seed + five pages:\n{}", run.stdout);

    // -- the seed ---------------------------------------------------------
    let seeds: Vec<&Value> = recs.iter().filter(|r| r["depth"] == 0).collect();
    assert_eq!(
        seeds.len(),
        1,
        "exactly one depth-0 record:\n{}",
        run.stdout
    );
    let seed = seeds[0];
    assert_eq!(seed["url"].as_str().unwrap(), root.as_str());
    assert!(seed["parent_url"].is_null(), "a seed has no parent: {seed}");
    assert_eq!(
        seed["links_found"], 13,
        "the fixture root has 13 anchors: {seed}"
    );
    assert_eq!(
        seed["links_followed"], 5,
        "a1, a2, the deduped /dup, /blocked, /broken: {seed}"
    );
    assert_eq!(
        skips(seed, "unsupported-scheme"),
        3,
        "mailto/javascript/tel: {seed}"
    );
    assert_eq!(
        skips(seed, "denied-host"),
        3,
        "two pages on the other host + denied.invalid: {seed}"
    );
    assert_eq!(
        skips(seed, "dedupe"),
        2,
        "/dup re-ordered + /a1#frag: {seed}"
    );

    // -- exactly one level ------------------------------------------------
    let level1: Vec<&Value> = recs.iter().filter(|r| r["depth"] == 1).collect();
    assert_eq!(
        level1.len(),
        5,
        "--depth 1 stops at the second level:\n{}",
        run.stdout
    );
    for r in &level1 {
        assert_eq!(
            r["parent_url"].as_str(),
            seed["url"].as_str(),
            "every depth-1 page names the seed: {r}"
        );
        // a1/a2/dup carry exactly one child each, refused for the level it
        // would need; the WAF page's child is refused as `blocked-parent`
        // instead; the 404 page carries no links at all.
        if r["url"].as_str().unwrap_or("").ends_with("/broken") {
            assert_eq!(r["links_found"], 0, "the 404 page has no anchors: {r}");
            assert_eq!(r["skipped_total"], 0, "{r}");
        } else {
            let deep = skips(r, "max-depth") + skips(r, "blocked-parent");
            assert_eq!(deep, 1, "its only child is refused, with a reason: {r}");
        }
    }

    // -- a blocked parent is recorded, never expanded ----------------------
    let blocked = run.find("/blocked");
    assert_eq!(
        blocked["blocked"], true,
        "the WAF page is classified: {blocked}"
    );
    assert!(
        blocked["error"].is_null(),
        "a blocked page is still a scrape: {blocked}"
    );
    assert_eq!(
        skips(&blocked, "blocked-parent"),
        1,
        "its link is kept with the reason: {blocked}"
    );
    assert_eq!(
        fleet.hits("127.0.0.1", "/wall-next"),
        0,
        "the blocked page's link was never fetched"
    );
    assert!(
        !recs
            .iter()
            .any(|r| r["url"].as_str().unwrap_or("").contains("wall-next")),
        "no record for the blocked page's link:\n{}",
        run.stdout
    );

    // -- a 404 is a page, not an error -------------------------------------
    let broken = run.find("/broken");
    assert_eq!(broken["blocked"], false, "{broken}");
    assert!(broken["error"].is_null(), "{broken}");

    // -- dedupe really collapsed the fetches -------------------------------
    assert_eq!(
        fleet.hits("127.0.0.1", "/dup"),
        1,
        "one fetch for three anchors"
    );
    assert_eq!(
        fleet.hits("127.0.0.1", "/a1"),
        1,
        "/a1 and /a1#frag are one page"
    );
    assert_eq!(
        fleet.hits("127.0.0.1", "/"),
        1,
        "the seed document is fetched once (served: {:?})",
        fleet
            .requests()
            .iter()
            .map(|r| format!("{}:{}", r.host, r.path))
            .collect::<Vec<_>>()
    );

    // -- the summary counts ------------------------------------------------
    let s = run.summary();
    assert_eq!(s["crawl"]["mode"], "same-host");
    assert_eq!(s["crawl"]["depth"], 1);
    assert_eq!(s["crawl"]["pages"], 6);
    assert_eq!(s["crawl"]["followed"], 5);
    assert_eq!(s["crawl"]["by_depth"]["0"], 1);
    assert_eq!(s["crawl"]["by_depth"]["1"], 5);
    assert_eq!(s["crawl"]["skipped_by_reason"]["unsupported-scheme"], 3);
    assert_eq!(s["crawl"]["skipped_by_reason"]["denied-host"], 3);
    assert_eq!(s["urls"], 6);
    assert_eq!(
        run.code,
        Some(3),
        "one blocked page => exit 3; stderr:\n{}",
        run.stderr
    );
}

/// `--follow all` is off-site only through `--allow-host`; per-host politeness
/// is measured from the fixture's own request log, per host.
#[test]
fn wka65_offsite_needs_the_allow_list_and_per_host_politeness_holds() {
    // Host B answers every document after a 3 s hold, host A immediately. Host
    // A's five remaining pages are served (one at a time, `--per-host 1`) while
    // host B is holding, so "two hosts were in flight at once" follows from the
    // scheduler rather than from two engine boots racing — while `--per-host 1`
    // still shows at most one request in flight per host.
    let fleet = Fleet::start(Duration::ZERO, Duration::from_millis(3000));
    let root = fleet.url("127.0.0.1", "/");
    let run = scrape(
        11302,
        &[root.clone()],
        &[
            "--follow",
            "all",
            "--allow-host",
            "127.0.0.1",
            "--allow-host",
            "127.0.0.2",
            "--depth",
            "1",
            "--concurrency",
            "4",
            "--per-host",
            "1",
        ],
    );
    let recs = run.records();
    assert_eq!(
        recs.len(),
        8,
        "seed + a1, a2, dup, blocked, broken, off1, off2:\n{}",
        run.stdout
    );

    // The off-host pages were really fetched on the *other* host.
    assert_eq!(
        fleet.hits("127.0.0.2", "/off1"),
        1,
        "off1 fetched on host B"
    );
    assert_eq!(
        fleet.hits("127.0.0.2", "/off2"),
        1,
        "off2 fetched on host B"
    );
    assert_eq!(
        fleet.hits("127.0.0.1", "/off1"),
        0,
        "host A never served off1"
    );

    // The allow-list is still a wall: denied.invalid stayed refused.
    let seeds: Vec<&Value> = recs.iter().filter(|r| r["depth"] == 0).collect();
    let seed = seeds[0];
    assert_eq!(seed["links_found"], 13, "{seed}");
    assert_eq!(seed["links_followed"], 7, "{seed}");
    assert_eq!(skips(seed, "denied-host"), 1, "only denied.invalid: {seed}");
    assert_eq!(skips(seed, "unsupported-scheme"), 3, "{seed}");
    assert_eq!(skips(seed, "dedupe"), 2, "{seed}");

    // -- per-host politeness over the whole crawl --------------------------
    let reqs = fleet.requests();
    let on_a = max_overlap(&reqs, |r| r.host == "127.0.0.1");
    let on_b = max_overlap(&reqs, |r| r.host == "127.0.0.2");
    assert_eq!(on_a, 1, "--per-host 1 on host A (requests: {})", reqs.len());
    assert_eq!(
        on_b, 1,
        "--per-host 1 on host B too: a page discovered on A but living on B counts against B"
    );
    assert!(
        max_overlap(&reqs, |_| true) >= 2,
        "the limit is per host, not global: two hosts must overlap ({} requests)",
        reqs.len()
    );
    assert_eq!(
        fleet.hits("127.0.0.1", "/off1-next"),
        0,
        "--depth 1 still applies to the off-host pages"
    );

    let s = run.summary();
    assert_eq!(s["crawl"]["mode"], "all");
    assert_eq!(s["crawl"]["pages"], 8);
    assert_eq!(s["crawl"]["by_depth"]["1"], 7);
    assert_eq!(run.code, Some(3), "the walled page is still blocked");
}

/// The global page budget stops the crawl cleanly and is visible per link.
#[test]
fn wka65_max_pages_budget_stops_the_crawl_cleanly() {
    let fleet = Fleet::start(Duration::ZERO, Duration::ZERO);
    let root = fleet.url("127.0.0.1", "/");
    let run = scrape(
        11304,
        &[root],
        &[
            "--follow",
            "same-host",
            "--depth",
            "2",
            "--max-pages",
            "4",
            "--concurrency",
            "2",
        ],
    );
    let recs = run.records();
    assert_eq!(
        recs.len(),
        4,
        "the budget is a hard page cap:\n{}",
        run.stdout
    );
    let s = run.summary();
    assert_eq!(s["crawl"]["pages"], 4);
    assert_eq!(s["crawl"]["max_pages"], 4);
    assert_eq!(s["crawl"]["stopped"], "max-pages");
    assert_eq!(s["crawl"]["by_depth"]["0"], 1);
    assert_eq!(s["crawl"]["by_depth"]["1"], 3);
    assert!(
        s["crawl"]["by_depth"].get("2").is_none(),
        "the second level was never admitted: {s}"
    );
    assert!(
        s["crawl"]["skipped_by_reason"]["max-pages"]
            .as_u64()
            .unwrap_or(0)
            >= 5,
        "2 root links + 3 children over budget: {s}"
    );
    // Nothing past the budget was fetched, and depth 2 never ran.
    assert_eq!(fleet.hits("127.0.0.1", "/blocked"), 0);
    assert_eq!(fleet.hits("127.0.0.1", "/broken"), 0);
    assert_eq!(fleet.hits("127.0.0.1", "/a1-next"), 0);
    assert_eq!(
        run.code,
        Some(0),
        "no blocked page was fetched:\n{}",
        run.stderr
    );
}
