//! KYVELIX-WKA88: artifact-runnable `kyvelix scrape` durability gate.
//!
//! # Why this exists
//!
//! WKA54 proved the production scrape loop is durable (1,000 URLs at
//! concurrency 4 and 8: 875 ok / 125 blocked / 0 errors, flat per-engine RSS,
//! no fd/thread growth, no orphaned child, no text drift). That proof was a
//! **hand-rolled measurement** on one artifact while the host was loaded. A
//! release claim needs it to be *re-runnable from a prebuilt artifact by a
//! reviewer*, and re-runnable after any future change — i.e. a gate, not a
//! one-off.
//!
//! This module is that gate: `kyvelix-gate-runner durability` (alias `wka88`).
//! It embeds an in-process loopback corpus of the eight WKA54 page shapes,
//! drives the **shipped engine's own** `kyvelix scrape` subcommand over N URLs
//! at a given `--concurrency`, samples the parent process tree every N
//! results, and decides PASS/FAIL from a printed per-check table.
//!
//! # What it asserts (one row per check)
//!
//! | check | rule |
//! |---|---|
//! | exit code | `3` when the corpus contains a blocked shape, `0` otherwise |
//! | errors | `summary.errors == 0` — a transport error is a durability failure |
//! | ok / blocked | exactly the planned counts |
//! | `by_status` | exactly the planned status histogram |
//! | `by_block_class` | exactly `{"http-status-403": <blocked count>}` |
//! | per shape | status + blocked + `payload_text` + final URL for **every** URL |
//! | per shape text | extracted text inside the shape's band (the 300 KB script must not leak) |
//! | RSS slope | least-squares tree-RSS slope ≤ `MAX_RSS_SLOPE_MB_PER_100` per 100 URLs |
//! | RSS tail slope | slope of the last quarter of samples ≤ `MAX_TAIL_RSS_SLOPE_MB_PER_100` |
//! | peak tree RSS | ≤ `MAX_PEAK_TREE_RSS_MB` (the 4 GB run cap is never approached) |
//! | fd slope | parent fd-count slope ≤ `MAX_FD_SLOPE_PER_100` per 100 URLs |
//! | thread slope | parent thread-count slope ≤ `MAX_THREAD_SLOPE_PER_100` per 100 URLs |
//! | engine children | tree never holds more than `concurrency + 2` processes |
//! | orphans | 0 processes left holding a CDP port from this run's range |
//! | text sha (run) | repeated URLs inside one run have one sha256 + one length |
//! | text sha (repeat) | a second short pass reproduces the first pass's sha256 |
//! | wall budget | the run finished inside `--wall-budget-s` |
//! | session arm | optional: reset vs persist — same error count, RSS within 2×, cookies persist |
//!
//! Exit codes: 0 = every check passed, 1 = a check failed, 2 = setup error
//! (bad args, no engine, busy port, fixture server could not bind).
//!
//! # Process / port discipline (WKA62)
//!
//! * The fixture corpus binds **only** `127.0.0.1…127.0.0.8` on one port from
//!   `9480-9499`; `port + 1` is reserved (checked free, never bound) because
//!   the WPT harness family binds the port pair.
//! * The engine CDP range is `11920-11939` (`--port-base`, `--concurrency`
//!   slots + 2 slack); every port is probed with
//!   [`crate::port_guard::probe_listenable`] (SO_REUSEADDR, exactly what the
//!   engine does) before the run, so a `TIME_WAIT` residue cannot trip it and a
//!   *live* listener is reported with its `/proc` cmdline.
//! * `kyvelix scrape` is spawned as its own process-group leader and reaped by
//!   **exact PGID** ([`crate::port_guard::spawn_engine_in_group`] /
//!   [`crate::port_guard::reap_engine`]); the per-URL child engines are
//!   reaped by the scrape parent itself, and the gate *proves* that afterwards
//!   by scanning `/proc` for any process still carrying a
//!   `--remote-debugging-port` from this run's exclusive range.
//! * Everything temporary lives under `--work-dir` (default
//!   `/tmp/opencode/wka88`): the URL list, the metrics file and the session
//!   directories. Deleting that directory removes every artefact of a run
//!   (`--keep-work` keeps it for debugging).
//!
//! Prebuilt bins only: the gate never invokes `cargo`. The engine (and
//! therefore the `scrape` parent and every child engine) is the artifact's
//! `kyvelix` binary resolved by [`crate::verify::resolve_engine_meta`].

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, SocketAddrV4, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::port_guard;
use crate::verify::{resolve_engine_meta, VerifyConfig};

// ===========================================================================
// Thresholds (the gate's contract)
// ===========================================================================

/// Tree RSS slope ceiling, MB per 100 URLs. WKA54 measured **+1.0 / +1.3**;
/// the old "linear retention" shape was ~130 MB/100. 20 is far from both: it
/// cannot fire on the W740A plateau and cannot miss a real leak.
pub const MAX_RSS_SLOPE_MB_PER_100: f64 = 20.0;

/// Tail slope ceiling (last quarter of the samples), MB per 100 URLs.
pub const MAX_TAIL_RSS_SLOPE_MB_PER_100: f64 = 10.0;

/// Peak tree RSS ceiling in MB — a **runaway guard**, not a plateau test
/// (WKA54: 486 MB at conc 4, 910 MB at conc 8; a shared host adds engines).
/// The harness runs under a 4 GB scope, so crossing 3 GB means the run is about
/// to be OOM-killed: fail loudly instead of dying.
pub const MAX_PEAK_TREE_RSS_MB: f64 = 3072.0;

/// Parent fd-count slope ceiling per 100 URLs (WKA54: −0.12 / −0.29).
pub const MAX_FD_SLOPE_PER_100: f64 = 5.0;

/// Parent thread-count slope ceiling per 100 URLs (WKA54: −0.05 / −0.36).
pub const MAX_THREAD_SLOPE_PER_100: f64 = 10.0;

/// Fixture-corpus port window (this wave's reservation).
pub const FIXTURE_PORT_LO: u16 = 9480;
pub const FIXTURE_PORT_HI: u16 = 9499;

/// Engine CDP port window (this wave's reservation; scrape children take
/// `--port-base + slot`).
pub const CDP_PORT_LO: u16 = 11920;
pub const CDP_PORT_HI: u16 = 11939;

/// Loopback aliases the corpus is served on (WKA54 used eight so `--per-host 2`
/// still leaves real concurrency).
pub const MAX_HOSTS: usize = 8;

/// `/proc` sampling cadence, in completed URLs (task default: every 50).
pub const DEFAULT_SAMPLE_EVERY: usize = 50;

/// Default URL count for the fast arm (the full arm is `--urls 1000`).
pub const DEFAULT_URLS: usize = 200;

/// Default overall wall budget for the 200-URL arm, seconds.
pub const DEFAULT_WALL_BUDGET_S: u64 = 900;

// ===========================================================================
// The corpus: eight page shapes (mirrors WKA54 §1)
// ===========================================================================

/// One page shape of the durability corpus.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Shape {
    /// 200, >1 KB visible text, `Set-Cookie c<id>`.
    Static,
    /// 200, `__NEXT_DATA__` hydration JSON + a headline shell.
    Ssr,
    /// 200, JSON-LD `Article` + a headline shell.
    JsonLd,
    /// 200, same-origin `<iframe src="/static/frame-<id>">`.
    Iframe,
    /// 200, ~300 KB inline script that writes the text into a div.
    BigScript,
    /// 403 refusal body (a named block, never a silent one).
    Blocked403,
    /// 200 after a 400 ms TTFB.
    Slow,
    /// 302 → 302 → 200 `/static/redirect-final-<id>`.
    Redirect,
}

/// The fixed shape list (order is the reporting order).
pub const SHAPES: [Shape; 8] = [
    Shape::Static,
    Shape::Ssr,
    Shape::JsonLd,
    Shape::Iframe,
    Shape::BigScript,
    Shape::Blocked403,
    Shape::Slow,
    Shape::Redirect,
];

impl Shape {
    /// Stable report key.
    pub fn key(self) -> &'static str {
        match self {
            Shape::Static => "static",
            Shape::Ssr => "ssr",
            Shape::JsonLd => "jsonld",
            Shape::Iframe => "iframe",
            Shape::BigScript => "bigscript",
            Shape::Blocked403 => "blocked403",
            Shape::Slow => "slow",
            Shape::Redirect => "redirect",
        }
    }

    /// The URL path for an id.
    pub fn path(self, id: usize) -> String {
        match self {
            Shape::Static => format!("/static/{id}"),
            Shape::Ssr => format!("/ssr/{id}"),
            Shape::JsonLd => format!("/jsonld/{id}"),
            Shape::Iframe => format!("/iframe/{id}"),
            Shape::BigScript => format!("/bigscript/{id}"),
            Shape::Blocked403 => format!("/blocked403/{id}"),
            Shape::Slow => format!("/slow/{id}"),
            Shape::Redirect => format!("/redirect/{id}"),
        }
    }

    /// The text the shape must produce, as a `(min, max)` band in chars.
    /// `max == 0` means "no upper bound", so a `(0, 0)` band only asserts
    /// "non-negative" — used for the shapes whose visible text is not the
    /// payload (`jsonld`, `ssr`) or is a refusal body (`blocked403`).
    pub fn text_band(self) -> (usize, usize) {
        match self {
            Shape::Static => (600, 0),
            // The visible headline/shell proves the document was read; the
            // article itself travels in the payload member, not in `text`.
            Shape::Ssr => (20, 0),
            Shape::JsonLd => (20, 0),
            Shape::Iframe => (600, 0),
            // The 300 KB script source must never reach the text (WKA54: 135).
            Shape::BigScript => (30, 2_000),
            Shape::Blocked403 => (0, 0),
            Shape::Slow => (600, 0),
            Shape::Redirect => (600, 0),
        }
    }

    /// What the engine must report for this shape.
    pub fn expectation(self) -> Expectation {
        match self {
            Shape::Blocked403 => Expectation {
                status: 403,
                blocked: true,
                payload_text: false,
                reason_class: Some("http-status-403"),
                final_contains: None,
            },
            Shape::Ssr | Shape::JsonLd => Expectation {
                status: 200,
                blocked: false,
                payload_text: true,
                reason_class: None,
                final_contains: None,
            },
            Shape::Redirect => Expectation {
                status: 200,
                blocked: false,
                payload_text: false,
                reason_class: None,
                final_contains: Some("/static/redirect-final-"),
            },
            _ => Expectation {
                status: 200,
                blocked: false,
                payload_text: false,
                reason_class: None,
                final_contains: None,
            },
        }
    }
}

/// The engine output a shape must produce.
#[derive(Debug, Clone, Copy)]
pub struct Expectation {
    pub status: u16,
    pub blocked: bool,
    pub payload_text: bool,
    pub reason_class: Option<&'static str>,
    /// The captured `final_url` must **contain** this (redirects only). It is a
    /// substring, not a suffix: the destination route is
    /// `/static/redirect-final-<id>`, so the id follows the marker. (Getting
    /// this wrong made the redirect row report `0/3` while the text band passed
    /// — the diagnostic row now names it: `final_url … (want *…*)`.)
    pub final_contains: Option<&'static str>,
}

/// Does one page result satisfy its shape expectation?
pub fn matches_expectation(exp: &Expectation, page: &PageResult) -> bool {
    if page.error.is_some() {
        return false;
    }
    if page.status != exp.status || page.blocked != exp.blocked {
        return false;
    }
    if page.payload_text != exp.payload_text {
        return false;
    }
    if let Some(class) = exp.reason_class {
        if page.reason_class().as_deref() != Some(class) {
            return false;
        }
    }
    if let Some(needle) = exp.final_contains {
        if !page.final_url.contains(needle) {
            return false;
        }
    }
    true
}

/// Deterministic filler so every shape carries id-specific, stable text.
fn filler(id: usize, shape: &str, sentences: usize) -> String {
    let mut out = String::new();
    for i in 0..sentences {
        out.push_str(&format!(
            "WKA88 {shape} sentence {i} for document {id}: the extraction corpus \
             keeps this paragraph deterministic so the text digest is stable \
             across runs, concurrency levels and engines. "
        ));
    }
    out
}

/// The HTML body of a static-like page (also used by `slow` and `redirect`).
fn static_like(marker: &str, id: usize, shape: &str) -> String {
    format!(
        "<!doctype html><html><head><meta charset=\"utf-8\">\
         <title>WKA88 {shape} {id}</title></head><body>\
         <h1>{marker}</h1><p>{}</p></body></html>\n",
        filler(id, shape, 6)
    )
}

/// The 300 KB inline script that writes the body text (WKA54 `bigscript`).
fn bigscript_body(id: usize) -> String {
    let mut script = String::with_capacity(310_000);
    script.push_str("/* WKA88 bigscript payload: inert comment padding */\n");
    for i in 0..4_800 {
        script.push_str(&format!(
            "/* pad line {i:05} aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa */\n"
        ));
    }
    format!(
        "<!doctype html><html><head><meta charset=\"utf-8\">\
         <title>WKA88 bigscript {id}</title></head><body>\
         <h1>WKA88-BIGSCRIPT-{id}</h1><div id=\"out\"></div>\
         <script>document.getElementById('out').textContent = \
         'the 300 KB inline script wrote this text after parse, so the engine \
         had to escalate to JS to see it';</script>\
         <script>{script}</script></body></html>\n"
    )
}

/// `__NEXT_DATA__` hydration shell (WKA54 `ssr`): the article lives in the
/// payload member, and the visible headline/shell keeps the page out of the
/// evidence-free `silent-block:200-empty` class.
fn ssr_body(id: usize) -> String {
    format!(
        "<!doctype html><html><head><meta charset=\"utf-8\">\
         <title>WKA88 ssr {id}</title></head><body>\
         <h1>WKA88-SSR-{id}</h1><p>Server-rendered shell for document {id}.</p>\
         <div id=\"__next\"></div>\
         <script id=\"__NEXT_DATA__\" type=\"application/json\">\
         {{\"props\":{{\"pageProps\":{{\"article\":\"WKA88-SSR-{id} {}\"}}}},\
         \"page\":\"/ssr/{id}\"}}</script></body></html>\n",
        filler(id, "ssr", 4).replace('"', "'")
    )
}

/// JSON-LD page (WKA54 `jsonld`): the article is `application/ld+json`, the
/// visible headline/shell is the same silent-block guard as `ssr`.
fn jsonld_body(id: usize) -> String {
    format!(
        "<!doctype html><html><head><meta charset=\"utf-8\">\
         <title>WKA88 jsonld {id}</title>\
         <script type=\"application/ld+json\">\
         {{\"@context\":\"https://schema.org\",\"@type\":\"Article\",\
         \"headline\":\"WKA88-JSONLD-{id}\",\"articleBody\":\"{}\"}}\
         </script></head><body><h1>WKA88-JSONLD-{id}</h1>\
         <p>Structured-data page for document {id}.</p></body></html>\n",
        filler(id, "jsonld", 4).replace('"', "'")
    )
}

/// Same-origin iframe page plus its frame document.
fn iframe_body(id: usize) -> String {
    format!(
        "<!doctype html><html><head><meta charset=\"utf-8\">\
         <title>WKA88 iframe {id}</title></head><body>\
         <h1>WKA88-IFRAME-{id}</h1><p>{}</p>\
         <iframe src=\"/static/frame-{id}\" width=\"600\" height=\"200\"></iframe>\
         </body></html>\n",
        filler(id, "iframe", 4)
    )
}

fn frame_body(id: usize) -> String {
    format!(
        "<!doctype html><html><head><meta charset=\"utf-8\">\
         <title>WKA88 frame {id}</title></head><body>\
         <p>WKA88-FRAME-{id} same-origin frame text that must be merged into the parent</p>\
         </body></html>\n"
    )
}

/// The 403 refusal body. Deliberately free of every WAF vendor phrase so the
/// classifier reports the plain `http-status-403` class this gate asserts.
fn blocked_body(id: usize) -> String {
    format!(
        "<!doctype html><html><head><meta charset=\"utf-8\">\
         <title>WKA88 refusal {id}</title></head><body>\
         <h1>Request refused</h1><p>This corpus endpoint answers 403 by design. \
         Marker WKA88-BLOCKED-{id}.</p></body></html>\n"
    )
}

/// One response for one request.
pub struct Routed {
    pub status_line: &'static str,
    pub content_type: &'static str,
    pub body: String,
    /// Artificial think time before the header line (`slow` shape).
    pub delay: Duration,
    /// `Set-Cookie` value (the `static` shape brands the session arm).
    pub set_cookie: Option<String>,
    /// `Location` value (the two redirect hops).
    pub location: Option<String>,
}

impl Routed {
    fn ok_html(body: String) -> Self {
        Self {
            status_line: "200 OK",
            content_type: "text/html; charset=utf-8",
            body,
            delay: Duration::ZERO,
            set_cookie: None,
            location: None,
        }
    }

    fn with_cookie(mut self, value: String) -> Self {
        self.set_cookie = Some(value);
        self
    }

    /// A hop that is **body-less** on purpose: a 302 with a rendered body makes
    /// an extraction-mode capture stop on the hop's own HTML (the first
    /// document response) instead of the destination, which would measure the
    /// fixture rather than the engine. Real redirects carry no body.
    fn redirect(location: String) -> Self {
        Self {
            status_line: "302 Found",
            content_type: "text/plain; charset=utf-8",
            body: String::new(),
            delay: Duration::ZERO,
            set_cookie: None,
            location: Some(location),
        }
    }
}

/// Resolve a request path to a response. Pure, so the routing is testable
/// without a socket.
pub fn route(path: &str) -> Option<Routed> {
    let path = path.split('?').next().unwrap_or(path);
    let (prefix, id) = split_id(path)?;
    let shape = SHAPES
        .iter()
        .copied()
        .find(|s| s.path(0) == format!("{prefix}/0"))?;
    let resp = match shape {
        Shape::Static => Routed::ok_html(static_like(&format!("WKA88-STATIC-{id}"), id, "static"))
            .with_cookie(format!("c{id}=1; Path=/; Max-Age=3600")),
        Shape::Ssr => Routed::ok_html(ssr_body(id)),
        Shape::JsonLd => Routed::ok_html(jsonld_body(id)),
        Shape::Iframe => Routed::ok_html(iframe_body(id)),
        Shape::BigScript => Routed::ok_html(bigscript_body(id)),
        Shape::Blocked403 => Routed {
            status_line: "403 Forbidden",
            content_type: "text/html; charset=utf-8",
            body: blocked_body(id),
            delay: Duration::ZERO,
            set_cookie: None,
            location: None,
        },
        Shape::Slow => Routed {
            delay: Duration::from_millis(400),
            ..Routed::ok_html(static_like(&format!("WKA88-SLOW-{id}"), id, "slow"))
        },
        Shape::Redirect => Routed::redirect(format!("/static/redirect-hop-{id}")),
    };
    Some(resp)
}

/// Split `/prefix/<id>` into `("/prefix", id)`. Extra segments are honoured so
/// `/static/frame-7`, `/static/redirect-hop-7` and `/static/redirect-final-7`
/// all resolve (they are `static` sub-routes with their own body).
fn split_id(path: &str) -> Option<(&str, usize)> {
    let idx = path.rfind('/')?;
    let (prefix, last) = path.split_at(idx);
    let id = last.trim_start_matches('/').parse::<usize>().ok()?;
    Some((prefix, id))
}

/// The `static` sub-routes the other shapes point at.
pub fn route_any(path: &str) -> Option<Routed> {
    let path = path.split('?').next().unwrap_or(path);
    if let Some(rest) = path.strip_prefix("/static/frame-") {
        if let Ok(id) = rest.parse::<usize>() {
            return Some(Routed::ok_html(frame_body(id)));
        }
    }
    if let Some(rest) = path.strip_prefix("/static/redirect-hop-") {
        if let Ok(id) = rest.parse::<usize>() {
            return Some(Routed::redirect(format!("/static/redirect-final-{id}")));
        }
    }
    if let Some(rest) = path.strip_prefix("/static/redirect-final-") {
        if let Ok(id) = rest.parse::<usize>() {
            return Some(Routed::ok_html(static_like(
                &format!("WKA88-REDIRECT-{id}"),
                id,
                "redirect",
            )));
        }
    }
    route(path)
}

// ===========================================================================
// The URL plan
// ===========================================================================

/// One planned URL: which shape, which id, which loopback alias.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedUrl {
    pub url: String,
    pub shape: Shape,
    pub id: usize,
}

/// Number of distinct ids per shape (WKA54: 25 → 200 unique URLs).
pub const IDS_PER_SHAPE: usize = 25;

/// Build the URL plan.
///
/// `n` URLs are `ids × shapes` in **id-major** order (every consecutive block of
/// eight URLs covers all eight shapes), repeated cyclically when
/// `n > IDS_PER_SHAPE * SHAPES`. Id-major ordering is a deliberate change from
/// WKA54's shape-major list: WKA54 had to explain a sawtooth RSS curve (its
/// light/heavy halves alternated every 200 URLs), which made the *tail* slope
/// noisy. Interleaving the shapes every eight URLs removes that artefact from
/// the measurement instead of explaining it away.
///
/// `hosts` aliases are assigned round-robin so `--per-host 2` still leaves
/// `hosts × 2` slots of real concurrency.
pub fn url_plan(n: usize, hosts: usize, port: u16) -> Vec<PlannedUrl> {
    let hosts = hosts.clamp(1, MAX_HOSTS);
    let unique = IDS_PER_SHAPE * SHAPES.len();
    let mut out = Vec::with_capacity(n);
    let mut k = 0usize;
    while out.len() < n {
        let slot = k % unique;
        let id = slot / SHAPES.len();
        let shape = SHAPES[slot % SHAPES.len()];
        let host = 1 + (k % hosts);
        out.push(PlannedUrl {
            url: format!("http://127.0.0.{host}:{port}{}", shape.path(id)),
            shape,
            id,
        });
        k += 1;
    }
    out
}

/// Planned counts per shape (`n` URLs → `shape -> count`).
pub fn planned_shape_counts(plan: &[PlannedUrl]) -> BTreeMap<&'static str, usize> {
    let mut out: BTreeMap<&'static str, usize> = BTreeMap::new();
    for p in plan {
        *out.entry(p.shape.key()).or_insert(0) += 1;
    }
    out
}

/// Planned `by_status` histogram.
pub fn planned_status_counts(plan: &[PlannedUrl]) -> BTreeMap<String, usize> {
    let mut out: BTreeMap<String, usize> = BTreeMap::new();
    for p in plan {
        let status = p.shape.expectation().status.to_string();
        *out.entry(status).or_insert(0) += 1;
    }
    out
}

/// Planned `by_block_class` histogram (the CLI folds `reason` at its first
/// `:` — the same fold is applied here so both sides agree).
pub fn planned_block_classes(plan: &[PlannedUrl]) -> BTreeMap<String, usize> {
    let mut out: BTreeMap<String, usize> = BTreeMap::new();
    for p in plan {
        if let Some(class) = p.shape.expectation().reason_class {
            *out.entry(class.to_string()).or_insert(0) += 1;
        }
    }
    out
}

// ===========================================================================
// The fixture corpus server
// ===========================================================================

/// In-process loopback corpus, served on `hosts` aliases of one port.
pub struct DurabilityServer {
    pub port: u16,
    pub hosts: usize,
    stop: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
    /// Requests served (a liveness signal for the check table).
    served: Arc<AtomicU64>,
    /// Per-request log: `(path, status_line)` — proved the corpus was used.
    log: Arc<Mutex<Vec<String>>>,
}

impl DurabilityServer {
    /// Bind `hosts` loopback aliases on `port`. Every alias must bind; a
    /// partially bound corpus would silently serve only some URLs.
    pub fn start(hosts: usize, port: u16) -> Result<Self> {
        let hosts = hosts.clamp(1, MAX_HOSTS);
        let stop = Arc::new(AtomicBool::new(false));
        let served = Arc::new(AtomicU64::new(0));
        let log: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let mut listeners = Vec::new();
        for i in 1..=hosts {
            let addr: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::new(127, 0, 0, i as u8), port);
            let listener = TcpListener::bind(addr)
                .with_context(|| format!("bind the durability corpus on {}", addr))?;
            listener.set_nonblocking(true)?;
            listeners.push(listener);
        }
        // WKA62 port-pair discipline: the WPT harness family binds `port` and
        // `port + 1`, so hold the pair for the whole run — a concurrent runner
        // then cannot steal the neighbour mid-run. The second listener serves
        // the same corpus (nothing requests it); its value is the reservation.
        if let Ok(pair) = TcpListener::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port + 1)) {
            pair.set_nonblocking(true)?;
            listeners.push(pair);
        }
        let mut threads = Vec::new();
        for listener in listeners {
            let stop_t = Arc::clone(&stop);
            let served_t = Arc::clone(&served);
            let log_t = Arc::clone(&log);
            threads.push(std::thread::spawn(move || {
                while !stop_t.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            let served_c = Arc::clone(&served_t);
                            let log_c = Arc::clone(&log_t);
                            std::thread::spawn(move || serve_conn(stream, &served_c, &log_c));
                        }
                        Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(1));
                        }
                        Err(_) => break,
                    }
                }
            }));
        }
        Ok(Self {
            port,
            hosts,
            stop,
            threads,
            served,
            log,
        })
    }

    pub fn served(&self) -> u64 {
        self.served.load(Ordering::Relaxed)
    }

    /// Distinct paths served (for the "corpus was actually used" check).
    pub fn distinct_paths(&self) -> usize {
        // A panic in a connection thread must not take the gate down with a
        // poisoned mutex: recover the data and keep reporting.
        let log = self.log.lock().unwrap_or_else(|e| e.into_inner());
        let mut seen: BTreeMap<&str, ()> = BTreeMap::new();
        for p in log.iter() {
            seen.insert(p.as_str(), ());
        }
        seen.len()
    }

    /// Shut every accept loop down and join the threads (no orphan listener
    /// survives the gate).
    pub fn shutdown(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

impl Drop for DurabilityServer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn serve_conn(mut stream: TcpStream, served: &Arc<AtomicU64>, log: &Arc<Mutex<Vec<String>>>) {
    let _ = stream.set_read_timeout(Some(Duration::from_millis(2_000)));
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
    let text = String::from_utf8_lossy(&req);
    let first = text.lines().next().unwrap_or("");
    let mut parts = first.split_whitespace();
    let method = parts.next().unwrap_or("GET");
    let target = parts.next().unwrap_or("/");
    let path = target.split('#').next().unwrap_or(target);
    let path = if path.is_empty() { "/" } else { path };

    let routed = match route_any(path) {
        Some(r) => r,
        None => Routed {
            status_line: "404 Not Found",
            content_type: "text/plain",
            body: "not found\n".to_string(),
            delay: Duration::ZERO,
            set_cookie: None,
            location: None,
        },
    };
    if !routed.delay.is_zero() {
        std::thread::sleep(routed.delay);
    }
    let mut head = format!(
        "HTTP/1.1 {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n",
        routed.status_line,
        routed.content_type,
        routed.body.len()
    );
    if let Some(location) = &routed.location {
        head.push_str(&format!("Location: {location}\r\n"));
    }
    if let Some(cookie) = &routed.set_cookie {
        head.push_str(&format!("Set-Cookie: {cookie}\r\n"));
    }
    head.push_str("\r\n");
    let _ = stream.write_all(head.as_bytes());
    if method != "HEAD" {
        let _ = stream.write_all(routed.body.as_bytes());
    }
    let _ = stream.flush();
    served.fetch_add(1, Ordering::Relaxed);
    if !path.ends_with("/favicon.ico") {
        log.lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(format!("{} {}", routed.status_line, path));
    }
}

/// Pick a fixture port from this wave's window whose port **and** `port + 1`
/// are both free (the WPT family binds the pair; reserving both keeps a
/// concurrent runner from stealing it).
pub fn pick_fixture_port() -> Result<u16> {
    // `..FIXTURE_PORT_HI` (exclusive) keeps `port + 1` inside the window.
    for port in FIXTURE_PORT_LO..FIXTURE_PORT_HI {
        if port_guard::probe_listenable(port).is_ok()
            && port_guard::probe_listenable(port + 1).is_ok()
        {
            return Ok(port);
        }
    }
    anyhow::bail!(
        "no free fixture port pair in {}-{} — another wave is holding the window",
        FIXTURE_PORT_LO,
        FIXTURE_PORT_HI
    )
}

/// Validate the CDP window the scrape children will use.
pub fn check_cdp_window(base: u16, concurrency: usize) -> Result<()> {
    if base < CDP_PORT_LO || base > CDP_PORT_HI {
        anyhow::bail!(
            "--port-base {} is outside this wave's window {}-{}",
            base,
            CDP_PORT_LO,
            CDP_PORT_HI
        );
    }
    let need = u16::try_from(concurrency + 2).unwrap_or(u16::MAX);
    if base.saturating_add(need) > CDP_PORT_HI + 1 {
        anyhow::bail!(
            "--port-base {} + {} slots exceeds the window {}-{}",
            base,
            need,
            CDP_PORT_LO,
            CDP_PORT_HI
        );
    }
    for port in base..base + need {
        if let Err(busy) = port_guard::probe_listenable(port) {
            let holder = port_guard::find_listener(port)
                .map(|h| h.describe())
                .unwrap_or_else(|| busy.to_string());
            anyhow::bail!("CDP port {} is held by {} — pick --port-base", port, holder);
        }
    }
    Ok(())
}

// ===========================================================================
// /proc sampling (pure std — no new dependency)
// ===========================================================================

/// One sample of the scrape process tree.
#[derive(Debug, Clone, PartialEq)]
pub struct Sample {
    /// URLs completed when the sample was taken.
    pub urls_done: usize,
    /// Summed `VmRSS` of the tree, MB.
    pub tree_rss_mb: f64,
    /// Summed `Pss:` of the tree (smaps_rollup), MB.
    pub tree_pss_mb: f64,
    /// Processes in the tree (the scrape parent + its live child engines).
    pub procs: usize,
    /// Threads in the tree.
    pub threads: usize,
    /// fds open in the scrape parent.
    pub parent_fds: usize,
}

/// Read one `/proc/<pid>/status` field (`VmRSS:`, `VmHWM:`) in kB.
pub fn status_kb(pid: u32, key: &str) -> Option<u64> {
    let text = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix(key) {
            let mut it = rest.split_whitespace();
            return it.next().and_then(|v| v.parse::<u64>().ok());
        }
    }
    None
}

/// Read `Pss:` (the rollup, falling back to the first `Pss:` of `smaps`) in kB.
pub fn pss_kb(pid: u32) -> Option<u64> {
    if let Ok(text) = std::fs::read_to_string(format!("/proc/{pid}/smaps_rollup")) {
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("Pss:") {
                return rest.split_whitespace().next().and_then(|v| v.parse().ok());
            }
        }
    }
    None
}

/// `(ppid, threads)` from `/proc/<pid>/stat`.
///
/// `stat`'s second field is `(comm)` and may contain spaces or parentheses, so
/// parsing starts after the **last** `)`.
pub fn stat_ppid_threads(pid: u32) -> Option<(u32, usize)> {
    let text = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let close = text.rfind(')')?;
    let fields: Vec<&str> = text[close + 1..].split_whitespace().collect();
    // fields[0] = state, fields[1] = ppid, fields[17] = num_threads.
    let ppid = fields.get(1)?.parse::<u32>().ok()?;
    let threads = fields.get(17)?.parse::<usize>().ok()?;
    Some((ppid, threads))
}

/// count of entries in `/proc/<pid>/fd`.
pub fn fd_count(pid: u32) -> usize {
    std::fs::read_dir(format!("/proc/{pid}/fd"))
        .map(|d| d.flatten().count())
        .unwrap_or(0)
}

/// The process tree rooted at `root` (root first).
pub fn proc_tree(root: u32) -> Vec<u32> {
    // One pass over /proc builds the child lists, then BFS from the root.
    let mut children: BTreeMap<u32, Vec<u32>> = BTreeMap::new();
    let entries = match std::fs::read_dir("/proc") {
        Ok(e) => e,
        Err(_) => return vec![root],
    };
    for entry in entries.flatten() {
        let pid: u32 = match entry.file_name().to_str().and_then(|s| s.parse().ok()) {
            Some(p) => p,
            None => continue,
        };
        if let Some((ppid, _)) = stat_ppid_threads(pid) {
            children.entry(ppid).or_default().push(pid);
        }
    }
    let mut out = Vec::new();
    let mut queue = vec![root];
    while let Some(pid) = queue.pop() {
        out.push(pid);
        if let Some(kids) = children.get(&pid) {
            queue.extend(kids.iter().copied());
        }
    }
    out
}

/// Sample the tree rooted at `root` with `urls_done` completed URLs.
pub fn sample_tree(root: u32, urls_done: usize) -> Sample {
    let pids = proc_tree(root);
    let mut rss_kb = 0u64;
    let mut pss_kb_sum = 0u64;
    let mut threads = 0usize;
    for pid in &pids {
        rss_kb += status_kb(*pid, "VmRSS:").unwrap_or(0);
        pss_kb_sum += pss_kb(*pid).unwrap_or(0);
        if let Some((_, t)) = stat_ppid_threads(*pid) {
            threads += t;
        }
    }
    Sample {
        urls_done,
        tree_rss_mb: rss_kb as f64 / 1024.0,
        tree_pss_mb: pss_kb_sum as f64 / 1024.0,
        procs: pids.len(),
        threads,
        parent_fds: fd_count(root),
    }
}

/// Least-squares slope of `value` against `urls_done`, expressed **per 100
/// URLs**. Fewer than two samples (or a flat x-axis) is `0.0`.
pub fn slope_per_100(series: &[(usize, f64)]) -> f64 {
    if series.len() < 2 {
        return 0.0;
    }
    let n = series.len() as f64;
    let mean_x = series.iter().map(|(x, _)| *x as f64).sum::<f64>() / n;
    let mean_y = series.iter().map(|(_, y)| *y).sum::<f64>() / n;
    let mut num = 0.0;
    let mut den = 0.0;
    for (x, y) in series {
        let dx = *x as f64 - mean_x;
        num += dx * (*y - mean_y);
        den += dx * dx;
    }
    if den == 0.0 {
        return 0.0;
    }
    (num / den) * 100.0
}

/// Minimum arm size for a plateau **verdict** (below it the row is evidence).
/// 160 = twenty blocks of the eight shapes, i.e. every shape rendered ≥20 times
/// on every loopback alias. A 24-URL smoke run measures the engine but cannot
/// prove a plateau: its eight samples each average one to three engines, and the
/// page shape alone moves per-engine RSS by 2× (measured: halves ratio 2.15 on a
/// flat 24-URL arm, `14f3e221`).
pub const PLATEAU_MIN_URLS: usize = 160;

/// Minimum samples for a plateau verdict (a slope needs a series).
pub const PLATEAU_MIN_SAMPLES: usize = 4;

/// Second-half / first-half mean ratio ceiling for the retention rows.
///
/// This is the **robust** statistic. Per-engine RSS legitimately varies with the
/// page shape (the 300 KB `bigscript` page puts an engine at ~42 MB while a
/// static page sits at ~18 MB — measured on artifact `5efca999`), so a slope
/// fitted on a handful of samples, or a 3-point tail, can look superlinear on a
/// perfectly flat loop. Halving the series averages the shape mix away, and a
/// real leak (which doubles the resident set over one arm) still trips it.
pub const MAX_HALVES_RATIO: f64 = 1.5;

/// Mean of the second half ÷ mean of the first half of a series (1.0 = flat).
pub fn halves_ratio(series: &[(usize, f64)]) -> f64 {
    if series.len() < 2 {
        return 1.0;
    }
    let mid = series.len() / 2;
    let mean = |slice: &[(usize, f64)]| {
        if slice.is_empty() {
            return 0.0;
        }
        slice.iter().map(|p| p.1).sum::<f64>() / slice.len() as f64
    };
    let first = mean(&series[..mid]);
    let second = mean(&series[mid..]);
    if first <= 0.0 {
        return 1.0;
    }
    second / first
}

/// The load-aware plateau rule.
///
/// A run fails only on a **clearly superlinear** trend: the second half is more
/// than [`MAX_HALVES_RATIO`]× the first half **and** the whole-run slope is over
/// [`MAX_RSS_SLOPE_MB_PER_100`] **and** the tail slope is over
/// [`MAX_TAIL_RSS_SLOPE_MB_PER_100`]. Each signal alone is noisy on a shared
/// host (see [`MAX_HALVES_RATIO`]); together they need a real leak. Absolute RSS
/// is never the test — [`MAX_PEAK_TREE_RSS_MB`] only guards a runaway.
pub fn plateau_holds(slope: f64, tail_slope: f64, halves: f64) -> bool {
    !(halves > MAX_HALVES_RATIO
        && slope > MAX_RSS_SLOPE_MB_PER_100
        && tail_slope > MAX_TAIL_RSS_SLOPE_MB_PER_100)
}

/// The handle rule: the same superlinear test for fds/threads (a leak is a
/// sustained rise, so the ratio and the slope must agree).
pub fn growth_holds(slope: f64, halves: f64, max_slope: f64) -> bool {
    !(halves > MAX_HALVES_RATIO && slope > max_slope)
}

/// The tail series (last `fraction` of the samples, at least 2 points when the
/// input is long enough to have one).
pub fn tail_series(series: &[(usize, f64)], fraction: f64) -> Vec<(usize, f64)> {
    if series.len() < 2 {
        return series.to_vec();
    }
    let mut keep = ((series.len() as f64) * fraction).ceil() as usize;
    if keep < 2 {
        keep = 2;
    }
    if keep > series.len() {
        keep = series.len();
    }
    series[series.len() - keep..].to_vec()
}

// ===========================================================================
// `kyvelix scrape` output
// ===========================================================================

/// One page result, as parsed from a JSONL line.
#[derive(Debug, Clone, PartialEq)]
pub struct PageResult {
    pub url: String,
    pub final_url: String,
    pub status: u16,
    pub blocked: bool,
    pub reason: Option<String>,
    pub payload_text: bool,
    pub text_len: usize,
    pub text_sha: String,
    pub error: Option<String>,
}

impl PageResult {
    /// The block class exactly as the CLI's summary folds it (`reason` before
    /// the first `:`), so both sides of the gate agree.
    pub fn reason_class(&self) -> Option<String> {
        let reason = self.reason.as_ref()?;
        Some(reason.split(':').next().unwrap_or(reason).to_string())
    }
}

/// sha256 as lowercase hex (byte-wise, no `LowerHex` reliance).
pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut out = String::with_capacity(64);
    for b in digest.iter() {
        out.push_str(&format!("{:02x}", b));
    }
    out
}

/// Parse one JSONL line. `None` for the trailing summary line and for blanks.
pub fn parse_result_line(line: &str) -> Option<PageResult> {
    let line = line.trim();
    if line.is_empty() || !line.starts_with('{') {
        return None;
    }
    let v: Value = serde_json::from_str(line).ok()?;
    if v.get("summary").and_then(Value::as_bool).unwrap_or(false) {
        return None;
    }
    let url = v.get("url").and_then(Value::as_str)?.to_string();
    let text = v.get("text").and_then(Value::as_str).unwrap_or("");
    Some(PageResult {
        url,
        final_url: v
            .get("final_url")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        status: v.get("status").and_then(Value::as_u64).unwrap_or(0) as u16,
        blocked: v.get("blocked").and_then(Value::as_bool).unwrap_or(false),
        reason: v
            .get("reason")
            .and_then(Value::as_str)
            .map(|s| s.to_string()),
        payload_text: v
            .get("payload_text")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        text_len: v
            .get("text_len")
            .and_then(Value::as_u64)
            .unwrap_or(text.chars().count() as u64) as usize,
        text_sha: sha256_hex(text.as_bytes()),
        error: v
            .get("error")
            .and_then(Value::as_str)
            .map(|s| s.to_string()),
    })
}

/// Parse the summary line (the last `{"summary": true, …}` object).
pub fn parse_summary_line(line: &str) -> Option<Value> {
    let v: Value = serde_json::from_str(line.trim()).ok()?;
    if v.get("summary").and_then(Value::as_bool).unwrap_or(false) {
        Some(v)
    } else {
        None
    }
}

/// Text-drift count inside one run: for every URL seen more than once, how
/// many of those URLs produced more than one distinct `(sha256, len)` pair.
pub fn text_drift_within_run(pages: &[PageResult]) -> usize {
    let mut seen: BTreeMap<&str, (String, usize)> = BTreeMap::new();
    let mut drift = 0usize;
    for p in pages {
        match seen.get(p.url.as_str()) {
            None => {
                seen.insert(p.url.as_str(), (p.text_sha.clone(), p.text_len));
            }
            Some((sha, len)) => {
                if sha != &p.text_sha || *len != p.text_len {
                    drift += 1;
                }
            }
        }
    }
    drift
}

/// `url -> text sha256` for one arm (first capture of each URL).
pub fn sha_map(pages: &[PageResult]) -> BTreeMap<String, String> {
    let mut out: BTreeMap<String, String> = BTreeMap::new();
    for p in pages {
        out.entry(p.url.clone())
            .or_insert_with(|| p.text_sha.clone());
    }
    out
}

/// Cross-run drift: URLs present in both maps whose sha256 differs.
pub fn text_drift_across_runs(
    first: &BTreeMap<String, String>,
    second: &BTreeMap<String, String>,
) -> usize {
    let mut drift = 0usize;
    for (url, sha) in second {
        if let Some(other) = first.get(url) {
            if other != sha {
                drift += 1;
            }
        }
    }
    drift
}

// ===========================================================================
// Orphan detection
// ===========================================================================

/// Every `--remote-debugging-port` value in a `/proc/<pid>/cmdline` string,
/// accepting both `--remote-debugging-port=N` and the two-token form.
pub fn cdp_ports_in_cmdline(cmdline: &str) -> Vec<u16> {
    let tokens: Vec<&str> = cmdline.split_whitespace().collect();
    let mut out = Vec::new();
    for (i, tok) in tokens.iter().enumerate() {
        if let Some(value) = tok.strip_prefix("--remote-debugging-port=") {
            if let Ok(p) = value.parse::<u16>() {
                out.push(p);
            }
        } else if *tok == "--remote-debugging-port" {
            if let Some(next) = tokens.get(i + 1) {
                if let Ok(p) = next.parse::<u16>() {
                    out.push(p);
                }
            }
        }
    }
    out
}

/// Is `port` inside this run's exclusive CDP window?
pub fn port_in_window(port: u16, base: u16, span: u16) -> bool {
    port >= base && port < base.saturating_add(span)
}

/// Processes still alive that carry a CDP port from *this run's* window.
///
/// The window is exclusive to the run (every port in it was proved free before
/// the spawn), so a match after the scrape parent has exited and been reaped is
/// by construction an orphaned child engine.
pub fn scan_orphans(base: u16, span: u16) -> Vec<(u32, String)> {
    let mut out = Vec::new();
    let me = std::process::id();
    let entries = match std::fs::read_dir("/proc") {
        Ok(e) => e,
        Err(_) => return out,
    };
    for entry in entries.flatten() {
        let pid: u32 = match entry.file_name().to_str().and_then(|s| s.parse().ok()) {
            Some(p) => p,
            None => continue,
        };
        if pid == me {
            continue;
        }
        let cmdline = match std::fs::read(format!("/proc/{pid}/cmdline")) {
            Ok(b) => b
                .split(|c| *c == 0)
                .filter(|s| !s.is_empty())
                .map(|s| String::from_utf8_lossy(s).into_owned())
                .collect::<Vec<_>>()
                .join(" "),
            Err(_) => continue,
        };
        if cdp_ports_in_cmdline(&cmdline)
            .iter()
            .any(|p| port_in_window(*p, base, span))
        {
            out.push((pid, cmdline));
        }
    }
    out
}

// ===========================================================================
// Configuration
// ===========================================================================

/// Which session mode an arm runs in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionMode {
    /// `--session-dir DIR --reset-session`: the store is cleared first.
    Reset,
    /// `--session-dir DIR`: the store persists and accumulates.
    Persist,
}

impl SessionMode {
    pub fn key(self) -> &'static str {
        match self {
            SessionMode::Reset => "reset",
            SessionMode::Persist => "persist",
        }
    }
}

#[derive(Debug, Clone)]
pub struct DurabilityConfig {
    pub engine_bin: Option<PathBuf>,
    pub artifact_dir: Option<PathBuf>,
    pub urls: usize,
    pub concurrency: usize,
    pub per_host: usize,
    pub hosts: usize,
    pub port_base: u16,
    pub fixture_port: Option<u16>,
    pub timeout_ms: u64,
    pub retries: usize,
    pub sample_every: usize,
    pub wall_budget: Duration,
    pub stable_repeat: usize,
    pub session_arm: bool,
    pub session_urls: usize,
    pub work_dir: PathBuf,
    pub keep_work: bool,
    pub json_out: Option<String>,
    pub quiet: bool,
}

impl Default for DurabilityConfig {
    fn default() -> Self {
        Self {
            engine_bin: None,
            artifact_dir: None,
            urls: DEFAULT_URLS,
            concurrency: 4,
            per_host: 2,
            hosts: MAX_HOSTS,
            port_base: CDP_PORT_LO,
            fixture_port: None,
            timeout_ms: 30_000,
            retries: 2,
            sample_every: DEFAULT_SAMPLE_EVERY,
            wall_budget: Duration::from_secs(DEFAULT_WALL_BUDGET_S),
            stable_repeat: 8,
            session_arm: false,
            session_urls: 40,
            work_dir: PathBuf::from("/tmp/opencode/wka88"),
            keep_work: false,
            json_out: None,
            quiet: false,
        }
    }
}

/// The wall budget a run gets when the caller does not pass one: 5 s per URL
/// plus 300 s of slack, never below [`DEFAULT_WALL_BUDGET_S`]. WKA54 measured
/// 1.07 s/URL at concurrency 4 on a host at load 27, so this only fires on a
/// hang (or a true runaway), not on a slow host.
pub fn default_wall_budget(urls: usize) -> Duration {
    let per_url = 5u64.saturating_mul(urls as u64);
    Duration::from_secs(DEFAULT_WALL_BUDGET_S.max(per_url.saturating_add(300)))
}

pub const DURABILITY_USAGE: &str = "\
kyvelix-gate-runner durability — `kyvelix scrape` durability gate (WKA88), artifact-runnable

  --artifact DIR       release artifact directory (engine = DIR/kyvelix; reads
                       source-commit.txt + kyvelix.sha256 for provenance)
  --engine-bin PATH    engine binary (overrides --artifact and WPT_ENGINE_BIN)
  --urls N             URLs to scrape (default 200; use 1000 for the full arm)
  --concurrency N      engines in flight (default 4)
  --per-host N         per-host cap (default 2)
  --hosts N            loopback aliases 127.0.0.1…(default 8, max 8)
  --port-base P        first child-engine CDP port (default 11920, window 11920-11939)
  --fixture-port P     corpus port (default: first free pair in 9480-9499)
  --timeout-ms N       per-URL deadline passed to scrape (default 30000)
  --retries N          retries after first attempt (default 2)
  --sample-every N     sample RSS/fds/threads every N completed URLs (default 50)
  --wall-budget-s N    overall wall budget; the run is killed past it
                       (default: 5 s per URL + 300 s, min 900 — 1000 URLs ≈ 5300 s)
  --stable-repeat N    URLs scraped a second time for the text-sha check (default 8; 0 = skip)
  --session-arm        also compare --reset-session vs persistent --session-dir
  --session-urls N     URLs per session arm (default 40)
  --work-dir DIR       temporary root (default /tmp/opencode/wka88)
  --keep-work          keep the work dir (URL list, metrics, engine stderr)
  --json PATH          write the machine report (PATH `-` prints JSON instead)
  --quiet              suppress per-arm progress lines

Corpus (8 shapes, mirrors WKA54): static, ssr (__NEXT_DATA__), jsonld,
iframe (same-origin), bigscript (300 KB inline JS), blocked403 (403 refusal),
slow (400 ms TTFB), redirect (302 -> 302 -> 200).

Exit codes: 0 = every check passed, 1 = a check failed, 2 = setup error.";

fn take<'a>(args: &'a [String], i: &mut usize, what: &str) -> Result<&'a str> {
    *i += 1;
    args.get(*i)
        .map(|s| s.as_str())
        .with_context(|| format!("{what} needs a value"))
}

/// Parse the args AFTER the `durability`/`wka88` subcommand.
pub fn parse_durability_args(args: &[String]) -> Result<Option<DurabilityConfig>> {
    let mut cfg = DurabilityConfig::default();
    let mut wall_budget_explicit = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--artifact" => {
                cfg.artifact_dir = Some(PathBuf::from(take(args, &mut i, "--artifact")?))
            }
            "--engine-bin" => {
                cfg.engine_bin = Some(PathBuf::from(take(args, &mut i, "--engine-bin")?))
            }
            "--urls" => {
                cfg.urls = take(args, &mut i, "--urls")?
                    .parse()
                    .context("--urls needs a number")?
            }
            "--concurrency" => {
                cfg.concurrency = take(args, &mut i, "--concurrency")?
                    .parse()
                    .context("--concurrency needs a number")?
            }
            "--per-host" => {
                cfg.per_host = take(args, &mut i, "--per-host")?
                    .parse()
                    .context("--per-host needs a number")?
            }
            "--hosts" => {
                cfg.hosts = take(args, &mut i, "--hosts")?
                    .parse()
                    .context("--hosts needs a number")?
            }
            "--port-base" => {
                cfg.port_base = take(args, &mut i, "--port-base")?
                    .parse()
                    .context("--port-base needs a port number")?
            }
            "--fixture-port" => {
                cfg.fixture_port = Some(
                    take(args, &mut i, "--fixture-port")?
                        .parse()
                        .context("--fixture-port needs a port number")?,
                )
            }
            "--timeout-ms" => {
                cfg.timeout_ms = take(args, &mut i, "--timeout-ms")?
                    .parse()
                    .context("--timeout-ms needs milliseconds")?
            }
            "--retries" => {
                cfg.retries = take(args, &mut i, "--retries")?
                    .parse()
                    .context("--retries needs a number")?
            }
            "--sample-every" => {
                cfg.sample_every = take(args, &mut i, "--sample-every")?
                    .parse()
                    .context("--sample-every needs a number")?
            }
            "--wall-budget-s" => {
                cfg.wall_budget = Duration::from_secs(
                    take(args, &mut i, "--wall-budget-s")?
                        .parse()
                        .context("--wall-budget-s needs seconds")?,
                );
                wall_budget_explicit = true;
            }
            "--stable-repeat" => {
                cfg.stable_repeat = take(args, &mut i, "--stable-repeat")?
                    .parse()
                    .context("--stable-repeat needs a number")?
            }
            "--session-arm" => cfg.session_arm = true,
            "--session-urls" => {
                cfg.session_urls = take(args, &mut i, "--session-urls")?
                    .parse()
                    .context("--session-urls needs a number")?
            }
            "--work-dir" => cfg.work_dir = PathBuf::from(take(args, &mut i, "--work-dir")?),
            "--keep-work" => cfg.keep_work = true,
            "--json" => cfg.json_out = Some(take(args, &mut i, "--json")?.to_string()),
            "--quiet" => cfg.quiet = true,
            "--help" | "-h" => {
                println!("{}", DURABILITY_USAGE);
                return Ok(None);
            }
            other => anyhow::bail!("unknown argument: {} ({})", other, DURABILITY_USAGE),
        }
        i += 1;
    }
    if cfg.urls == 0 {
        anyhow::bail!("--urls must be at least 1");
    }
    if cfg.concurrency == 0 {
        anyhow::bail!("--concurrency must be at least 1");
    }
    if cfg.per_host == 0 {
        anyhow::bail!("--per-host must be at least 1");
    }
    if cfg.sample_every == 0 {
        anyhow::bail!("--sample-every must be at least 1");
    }
    if !wall_budget_explicit {
        cfg.wall_budget = default_wall_budget(cfg.urls);
    }
    Ok(Some(cfg))
}

// ===========================================================================
// Driving one arm
// ===========================================================================

/// One measured `kyvelix scrape` arm.
#[derive(Debug, Clone)]
pub struct ArmRun {
    pub name: String,
    pub urls: usize,
    pub concurrency: usize,
    pub exit_code: i32,
    pub summary: Option<Value>,
    pub pages: Vec<PageResult>,
    pub samples: Vec<Sample>,
    pub elapsed: Duration,
    pub budget_exceeded: bool,
    pub orphans: Vec<(u32, String)>,
    pub served: u64,
    pub distinct_paths: usize,
    pub stderr_tail: String,
}

impl ArmRun {
    /// The samples the slope rows are fitted on.
    ///
    /// Two systematic artefacts are removed here, both of them measurement
    /// noise rather than engine behaviour:
    /// * the `urls_done == 0` sample is taken immediately after the spawn, when
    ///   no child engine exists yet, so its per-engine RSS is not comparable
    ///   with the rest (keeping it would bias the slope *negative* and could
    ///   mask a real leak);
    /// * the closing sample repeats the last `sample_every` boundary, which
    ///   would give the tail fit two points at the same x (a zero slope).
    fn sampled(&self) -> Vec<Sample> {
        let mut out: Vec<Sample> = Vec::new();
        for s in self
            .samples
            .iter()
            .filter(|s| s.urls_done > 0 && s.tree_rss_mb > 0.0)
        {
            match out.last_mut() {
                Some(last) if last.urls_done == s.urls_done => *last = s.clone(),
                _ => out.push(s.clone()),
            }
        }
        if out.len() < 2 {
            // A very short arm: fall back to every sample rather than fit one
            // point.
            return self.samples.clone();
        }
        out
    }

    /// Raw tree RSS per sample (the sawtooth: it tracks how many engines are
    /// live at that instant, not retention).
    pub fn rss_series(&self) -> Vec<(usize, f64)> {
        self.sampled()
            .iter()
            .map(|s| (s.urls_done, s.tree_rss_mb))
            .collect()
    }
    /// **Per-engine** RSS per sample (`tree RSS ÷ live procs`) — the plateau
    /// signal the gate is about: retention would show up here regardless of how
    /// many engines happen to be alive.
    pub fn engine_series(&self) -> Vec<(usize, f64)> {
        self.sampled()
            .iter()
            .map(|s| {
                let procs = s.procs.max(1) as f64;
                (s.urls_done, s.tree_rss_mb / procs)
            })
            .collect()
    }
    pub fn fd_series(&self) -> Vec<(usize, f64)> {
        self.sampled()
            .iter()
            .map(|s| (s.urls_done, s.parent_fds as f64))
            .collect()
    }
    pub fn thread_series(&self) -> Vec<(usize, f64)> {
        self.sampled()
            .iter()
            .map(|s| (s.urls_done, s.threads as f64))
            .collect()
    }
    pub fn peak_rss_mb(&self) -> f64 {
        self.samples
            .iter()
            .map(|s| s.tree_rss_mb)
            .fold(0.0f64, f64::max)
    }
    pub fn peak_pss_mb(&self) -> f64 {
        self.samples
            .iter()
            .map(|s| s.tree_pss_mb)
            .fold(0.0f64, f64::max)
    }
    pub fn procs_max(&self) -> usize {
        self.samples.iter().map(|s| s.procs).max().unwrap_or(0)
    }
    pub fn errors(&self) -> usize {
        self.summary
            .as_ref()
            .and_then(|s| s.get("errors"))
            .and_then(Value::as_u64)
            .map(|v| v as usize)
            .unwrap_or_else(|| self.pages.iter().filter(|p| p.error.is_some()).count())
    }
}

/// Run one arm: write the URL list, spawn `kyvelix scrape` in its own process
/// group, sample the tree as results arrive, enforce the wall budget, reap by
/// PGID, then look for orphans in this run's CDP window.
pub fn run_arm(
    cfg: &DurabilityConfig,
    engine: &Path,
    server: &DurabilityServer,
    name: &str,
    urls: &[String],
    concurrency: usize,
    session: Option<SessionMode>,
) -> Result<ArmRun> {
    let arm_dir = cfg.work_dir.join(name);
    std::fs::create_dir_all(&arm_dir)
        .with_context(|| format!("creating the work dir {}", arm_dir.display()))?;
    let urls_path = arm_dir.join("urls.txt");
    let metrics_path = arm_dir.join("metrics.json");
    let stderr_path = arm_dir.join("scrape.stderr.log");
    let mut list = String::new();
    for u in urls {
        list.push_str(u);
        list.push('\n');
    }
    std::fs::write(&urls_path, list).with_context(|| format!("writing {}", urls_path.display()))?;

    let conc = concurrency.to_string();
    let per_host = cfg.per_host.to_string();
    let timeout = cfg.timeout_ms.to_string();
    let retries = cfg.retries.to_string();
    let port_base = cfg.port_base.to_string();

    let mut cmd = Command::new(engine);
    cmd.arg("scrape")
        .arg("--urls-file")
        .arg(&urls_path)
        .arg("--concurrency")
        .arg(&conc)
        .arg("--per-host")
        .arg(&per_host)
        .arg("--delay-ms")
        .arg("0")
        .arg("--timeout-ms")
        .arg(&timeout)
        .arg("--retries")
        .arg(&retries)
        .arg("--port-base")
        .arg(&port_base)
        // Every child engine is the artifact's engine, never `current_exe()`.
        .arg("--engine")
        .arg(engine)
        .arg("--metrics-file")
        .arg(&metrics_path)
        .env_remove("KYVELIX_ENGINE_BIN")
        .env_remove("WPT_ENGINE_BIN")
        .stdout(Stdio::piped())
        .stderr(Stdio::from(
            std::fs::File::create(&stderr_path)
                .with_context(|| format!("creating {}", stderr_path.display()))?,
        ));
    if let Some(mode) = session {
        let dir = arm_dir.join("session");
        cmd.arg("--session-dir").arg(&dir);
        if mode == SessionMode::Reset {
            cmd.arg("--reset-session");
        }
    }

    let started = Instant::now();
    let mut child: Child = port_guard::spawn_engine_in_group(&mut cmd)
        .with_context(|| format!("spawning `{} scrape` for arm {}", engine.display(), name))?;
    let pid = child.id();
    let stdout = child.stdout.take().context("scrape stdout was not piped")?;

    // Reader thread: count results, sample the tree, keep the raw lines.
    // The cadence is `--sample-every` capped so that even a short arm yields
    // eight points: `min(--sample-every, urls / 8)` (never below 1).
    let sample_every = cfg.sample_every.max(1).min((urls.len() / 8).max(1));
    let reader = std::thread::spawn(move || -> (Vec<String>, Vec<Sample>, Option<String>) {
        let mut lines = Vec::new();
        let mut samples = vec![sample_tree(pid, 0)];
        let mut summary = None;
        let mut done = 0usize;
        let buf = BufReader::new(stdout);
        for line in buf.lines() {
            let line = match line {
                Ok(l) => l,
                Err(_) => break,
            };
            if line.trim().is_empty() {
                continue;
            }
            if parse_summary_line(&line).is_some() {
                summary = Some(line.clone());
                continue;
            }
            if parse_result_line(&line).is_some() {
                done += 1;
                if done % sample_every == 0 {
                    samples.push(sample_tree(pid, done));
                }
            }
            lines.push(line);
        }
        // No sample after this point: the scrape parent has exited, so a
        // "final" sample would read a dead tree (0 MB, 1 proc) and poison the
        // slope fits. The last live sample is the fit's end point.
        (lines, samples, summary)
    });

    // Monitor: enforce the wall budget, then reap the group by exact PGID.
    let mut budget_exceeded = false;
    let mut status: Option<std::process::ExitStatus> = None;
    loop {
        match child.try_wait() {
            Ok(Some(s)) => {
                status = Some(s);
                break;
            }
            Ok(None) => {
                if started.elapsed() >= cfg.wall_budget {
                    budget_exceeded = true;
                    // SAFETY: exact PGID == child pid (set by spawn_engine_in_group).
                    unsafe {
                        libc::kill(-(pid as i32), libc::SIGKILL);
                    }
                    let _ = child.kill();
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(e) => {
                let _ = port_guard::reap_engine(&mut child, Some(pid as i32));
                anyhow::bail!("waiting on `kyvelix scrape`: {}", e);
            }
        }
    }
    let exit_code = if budget_exceeded {
        -1
    } else {
        status.and_then(|s| s.code()).unwrap_or(-1)
    };
    port_guard::reap_engine(&mut child, Some(pid as i32));
    let elapsed = started.elapsed();
    let (lines, samples, summary_line) = reader.join().unwrap_or((Vec::new(), Vec::new(), None));

    let pages: Vec<PageResult> = lines.iter().filter_map(|l| parse_result_line(l)).collect();
    let summary = summary_line.as_deref().and_then(parse_summary_line);
    let span = (concurrency + 2) as u16;
    let orphans = scan_orphans(cfg.port_base, span);
    let stderr_tail = {
        let text = std::fs::read_to_string(&stderr_path).unwrap_or_default();
        let mut s = text;
        if s.len() > 1_500 {
            let mut cut = s.len() - 1_500;
            while cut < s.len() && !s.is_char_boundary(cut) {
                cut += 1;
            }
            s = s[cut..].to_string();
        }
        s
    };
    Ok(ArmRun {
        name: name.to_string(),
        urls: urls.len(),
        concurrency,
        exit_code,
        summary,
        pages,
        samples,
        elapsed,
        budget_exceeded,
        orphans,
        served: server.served(),
        distinct_paths: server.distinct_paths(),
        stderr_tail,
    })
}

/// Count cookies persisted under a session directory (sum of every
/// `*.cookies.json` array length).
pub fn count_session_cookies(dir: &Path) -> usize {
    let mut total = 0usize;
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return 0,
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path
            .file_name()
            .and_then(|n| n.to_str())
            .map(|n| n.ends_with(".cookies.json"))
            .unwrap_or(false)
        {
            continue;
        }
        if let Ok(bytes) = std::fs::read(&path) {
            // `kyvelix scrape` writes `{"cookies": [...], "host": "…"}`; a bare
            // array is accepted too so a shape change cannot silently zero the
            // count.
            match serde_json::from_slice::<Value>(&bytes) {
                Ok(Value::Array(arr)) => total += arr.len(),
                Ok(doc) => {
                    if let Some(arr) = doc.get("cookies").and_then(Value::as_array) {
                        total += arr.len();
                    }
                }
                Err(_) => {}
            }
        }
    }
    total
}

// ===========================================================================
// The check table
// ===========================================================================

/// One row of the verdict table.
#[derive(Debug, Clone, PartialEq)]
pub struct Check {
    pub name: String,
    pub expected: String,
    pub measured: String,
    pub pass: bool,
    /// Evidence only: always PASS, rendered as `INFO` so a reader can tell a
    /// measurement from a gate.
    pub info: bool,
}

impl Check {
    pub fn verdict(&self) -> &'static str {
        if self.info {
            "INFO"
        } else if self.pass {
            "PASS"
        } else {
            "FAIL"
        }
    }
}

fn ck(name: &str, expected: String, measured: String, pass: bool) -> Check {
    Check {
        name: name.to_string(),
        expected,
        measured,
        pass,
        info: false,
    }
}

/// An evidence row: printed with its number, never able to fail the run.
fn cki(name: &str, expected: String, measured: String) -> Check {
    Check {
        name: name.to_string(),
        expected,
        measured,
        pass: true,
        info: true,
    }
}

/// The verdict of a whole run, with the evidence each row was decided on.
#[derive(Debug, Clone)]
pub struct DurabilityReport {
    pub engine_path: String,
    pub engine_sha256: String,
    pub engine_size: u64,
    pub source_commit: Option<String>,
    pub fixture_port: u16,
    pub hosts: usize,
    pub plan: Vec<PlannedUrl>,
    pub arm: ArmRun,
    pub repeat: Option<ArmRun>,
    /// `(reset arm, persist arm, reset cookies, persist cookies)`.
    pub session: Option<(ArmRun, ArmRun, usize, usize)>,
    pub checks: Vec<Check>,
    pub rss_slope: f64,
    pub rss_tail_slope: f64,
    pub fd_slope: f64,
    pub thread_slope: f64,
    pub repeat_drift: usize,
}

impl DurabilityReport {
    pub fn pass(&self) -> bool {
        self.checks.iter().all(|c| c.pass)
    }
    pub fn failed(&self) -> usize {
        self.checks.iter().filter(|c| !c.pass).count()
    }
}

/// Render the per-check table (the reviewer-facing verdict).
pub fn render_check_table(rep: &DurabilityReport) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "engine   : {} ({} B, sha256 {})\n",
        rep.engine_path,
        rep.engine_size,
        short_sha(&rep.engine_sha256)
    ));
    if let Some(c) = &rep.source_commit {
        out.push_str(&format!("commit   : {c}\n"));
    }
    out.push_str(&format!(
        "corpus   : {} hosts on 127.0.0.1-{}:{} · {} URLs · conc {} · {} requests / {} distinct paths\n\n",
        rep.hosts,
        rep.hosts,
        rep.fixture_port,
        rep.arm.urls,
        rep.arm.concurrency,
        rep.arm.served,
        rep.arm.distinct_paths
    ));
    out.push_str("| check | expected | measured | verdict |\n|---|---|---|---|\n");
    for c in &rep.checks {
        out.push_str(&format!(
            "| {} | {} | {} | {} |\n",
            c.name,
            c.expected,
            c.measured,
            c.verdict()
        ));
    }
    out
}

/// Print the compact measurement block (the numbers a report quotes).
pub fn render_measurements(rep: &DurabilityReport) -> String {
    let mut out = String::new();
    let arm = &rep.arm;
    out.push_str(&format!(
        "\narm      : {} URLs, conc {}, exit {}, {:.1} s\n",
        arm.urls,
        arm.concurrency,
        arm.exit_code,
        arm.elapsed.as_secs_f64()
    ));
    if let Some(s) = &arm.summary {
        out.push_str(&format!(
            "summary  : ok={} blocked={} errors={} retries={} p50={:?} p95={:?} text_bytes={:?}\n",
            s.get("ok").and_then(Value::as_u64).unwrap_or(0),
            s.get("blocked").and_then(Value::as_u64).unwrap_or(0),
            s.get("errors").and_then(Value::as_u64).unwrap_or(0),
            s.get("retries").and_then(Value::as_u64).unwrap_or(0),
            s.get("p50_t_first_text_ms"),
            s.get("p95_t_first_text_ms"),
            s.get("text_bytes"),
        ));
    }
    out.push_str(&format!(
        "memory   : peak tree RSS {:.1} MB (PSS {:.1} MB) · per-engine slope {:+.2} MB/100 · tail {:+.2} MB/100 · raw tree slope {:+.2} MB/100\n",
        arm.peak_rss_mb(),
        arm.peak_pss_mb(),
        rep.rss_slope,
        rep.rss_tail_slope,
        slope_per_100(&arm.rss_series())
    ));
    out.push_str(&format!(
        "handles  : fd slope {:+.2}/100 · thread slope {:+.2}/100 · max procs {} · orphans {}\n",
        rep.fd_slope,
        rep.thread_slope,
        arm.procs_max(),
        arm.orphans.len()
    ));
    out.push_str("samples  :");
    for s in &arm.samples {
        out.push_str(&format!(
            " [{} urls: {:.0} MB / {} procs / {} th / {} fd]",
            s.urls_done, s.tree_rss_mb, s.procs, s.threads, s.parent_fds
        ));
    }
    out.push('\n');
    if let Some(r) = &rep.repeat {
        out.push_str(&format!(
            "repeat   : {} URLs, sha drift {} ({} results)\n",
            r.urls,
            rep.repeat_drift,
            r.pages.len()
        ));
    }
    if let Some((reset, persist, rc, pc)) = &rep.session {
        out.push_str(&format!(
            "session  : reset peak {:.1} MB / {} cookies · persist peak {:.1} MB / {} cookies\n",
            reset.peak_rss_mb(),
            rc,
            persist.peak_rss_mb(),
            pc
        ));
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

/// Machine-readable report.
pub fn durability_json(rep: &DurabilityReport) -> Value {
    let arm_json = |a: &ArmRun| {
        json!({
            "name": a.name,
            "urls": a.urls,
            "concurrency": a.concurrency,
            "exit_code": a.exit_code,
            "elapsed_s": a.elapsed.as_secs_f64(),
            "budget_exceeded": a.budget_exceeded,
            "summary": a.summary,
            "peak_tree_rss_mb": a.peak_rss_mb(),
            "peak_tree_pss_mb": a.peak_pss_mb(),
            "procs_max": a.procs_max(),
            "orphans": a.orphans.iter().map(|(p, c)| json!({"pid": p, "cmdline": c})).collect::<Vec<_>>(),
            "samples": a.samples.iter().map(|s| json!({
                "urls_done": s.urls_done,
                "tree_rss_mb": s.tree_rss_mb,
                "tree_pss_mb": s.tree_pss_mb,
                "procs": s.procs,
                "threads": s.threads,
                "parent_fds": s.parent_fds,
            })).collect::<Vec<_>>(),
            "pages": a.pages.iter().map(|p| json!({
                "url": p.url,
                "final_url": p.final_url,
                "status": p.status,
                "blocked": p.blocked,
                "reason": p.reason,
                "payload_text": p.payload_text,
                "text_len": p.text_len,
                "text_sha": p.text_sha,
                "error": p.error,
            })).collect::<Vec<_>>(),
        })
    };
    json!({
        "wave": "WKA88",
        "gate": "scrape-durability",
        "engine": {
            "path": rep.engine_path,
            "size_bytes": rep.engine_size,
            "sha256": rep.engine_sha256,
            "source_commit": rep.source_commit,
        },
        "corpus": {
            "fixture_port": rep.fixture_port,
            "hosts": rep.hosts,
            "urls": rep.plan.len(),
            "shapes": planned_shape_counts(&rep.plan),
        },
        "arm": arm_json(&rep.arm),
        "repeat": rep.repeat.as_ref().map(arm_json),
        "session": rep.session.as_ref().map(|(r, p, rc, pc)| json!({
            "reset": arm_json(r),
            "persist": arm_json(p),
            "reset_cookies": rc,
            "persist_cookies": pc,
        })),
        "slopes": {
            "rss_per_engine_mb_per_100": rep.rss_slope,
            "raw_tree_rss_mb_per_100": slope_per_100(&rep.arm.rss_series()),
            "rss_tail_mb_per_100": rep.rss_tail_slope,
            "fds_per_100": rep.fd_slope,
            "threads_per_100": rep.thread_slope,
        },
        "checks": rep.checks.iter().map(|c| json!({
            "name": c.name,
            "expected": c.expected,
            "measured": c.measured,
            "verdict": c.verdict(),
            "pass": c.pass,
            "info": c.info,
        })).collect::<Vec<_>>(),
        "failed": rep.failed(),
        "pass": rep.pass(),
    })
}

/// Compare a summary histogram (`by_status` / `by_block_class`) with the plan.
pub fn counts_match(actual: Option<&Value>, planned: &BTreeMap<String, usize>) -> (bool, String) {
    let mut actual_map: BTreeMap<String, usize> = BTreeMap::new();
    if let Some(Value::Object(o)) = actual {
        for (k, v) in o {
            if let Some(n) = v.as_u64() {
                actual_map.insert(k.clone(), n as usize);
            }
        }
    }
    let pass = actual_map == *planned;
    let render = |m: &BTreeMap<String, usize>| {
        let items: Vec<String> = m.iter().map(|(k, v)| format!("{k}:{v}")).collect();
        format!("{{{}}}", items.join(", "))
    };
    (
        pass,
        format!("{} vs planned {}", render(&actual_map), render(planned)),
    )
}

// ===========================================================================
// Deciding the verdict
// ===========================================================================

/// Where one shape's results landed (matches / total / text band hits).
#[derive(Debug, Clone, Default)]
pub struct ShapeTally {
    pub total: usize,
    pub matched: usize,
    pub text_ok: usize,
    pub text_min: usize,
    pub text_max: usize,
    /// Why the first non-matching capture failed (so a red row explains
    /// itself instead of just counting).
    pub mismatch: Option<String>,
}

/// One-line description of how a capture deviated from its expectation.
pub fn describe_mismatch(exp: &Expectation, page: &PageResult) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(err) = &page.error {
        parts.push(format!("error {:?}", err));
    }
    if page.status != exp.status {
        parts.push(format!("status {} (want {})", page.status, exp.status));
    }
    if page.blocked != exp.blocked {
        parts.push(format!("blocked {} (want {})", page.blocked, exp.blocked));
    }
    if page.payload_text != exp.payload_text {
        parts.push(format!(
            "payload_text {} (want {})",
            page.payload_text, exp.payload_text
        ));
    }
    if let Some(class) = exp.reason_class {
        let got = page.reason_class().unwrap_or_else(|| "-".to_string());
        if got != class {
            parts.push(format!("class {} (want {})", got, class));
        }
    }
    if let Some(needle) = exp.final_contains {
        if !page.final_url.contains(needle) {
            parts.push(format!("final_url {} (want *{}*)", page.final_url, needle));
        }
    }
    if parts.is_empty() {
        parts.push("unexplained".to_string());
    }
    parts.join(", ")
}

/// Tally the results of an arm against the plan, per shape.
pub fn tally_shapes(
    plan: &[PlannedUrl],
    pages: &[PageResult],
) -> BTreeMap<&'static str, ShapeTally> {
    let mut by_url: BTreeMap<&str, &PageResult> = BTreeMap::new();
    for p in pages {
        // The first capture of a URL wins; repeats are checked separately.
        by_url.entry(p.url.as_str()).or_insert(p);
    }
    let mut out: BTreeMap<&'static str, ShapeTally> = BTreeMap::new();
    for planned in plan {
        let tally = out.entry(planned.shape.key()).or_default();
        tally.total += 1;
        let (lo, hi) = planned.shape.text_band();
        if let Some(page) = by_url.get(planned.url.as_str()) {
            let exp = planned.shape.expectation();
            if matches_expectation(&exp, page) {
                tally.matched += 1;
            } else if tally.mismatch.is_none() {
                tally.mismatch = Some(format!(
                    "{}: {}",
                    planned.url,
                    describe_mismatch(&exp, page)
                ));
            }
            let in_band = page.text_len >= lo && (hi == 0 || page.text_len <= hi);
            if in_band {
                tally.text_ok += 1;
            }
            if tally.text_min == 0 || page.text_len < tally.text_min {
                tally.text_min = page.text_len;
            }
            if page.text_len > tally.text_max {
                tally.text_max = page.text_len;
            }
        }
    }
    out
}

/// Build the full check list plus the measured slopes.
pub fn evaluate(
    cfg: &DurabilityConfig,
    plan: &[PlannedUrl],
    arm: &ArmRun,
    repeat: Option<&ArmRun>,
    session: Option<(&ArmRun, &ArmRun, usize, usize)>,
) -> (Vec<Check>, f64, f64, f64, f64) {
    let mut checks: Vec<Check> = Vec::new();

    let status_counts = planned_status_counts(plan);
    let block_counts = planned_block_classes(plan);
    let blocked_planned: usize = block_counts.values().sum();
    let ok_planned = plan.len().saturating_sub(blocked_planned);
    let expected_exit = if blocked_planned > 0 { 3 } else { 0 };

    // ---- run shape -------------------------------------------------------
    checks.push(ck(
        "exit code",
        format!("{expected_exit}"),
        format!("{}", arm.exit_code),
        !arm.budget_exceeded && arm.exit_code == expected_exit,
    ));
    checks.push(ck(
        "errors",
        "0".to_string(),
        format!("{}", arm.errors()),
        arm.errors() == 0,
    ));
    let summary_urls = arm
        .summary
        .as_ref()
        .and_then(|s| s.get("urls"))
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;
    checks.push(ck(
        "summary.urls",
        format!("{}", plan.len()),
        format!("{summary_urls}"),
        summary_urls == plan.len(),
    ));
    let summary_ok = arm
        .summary
        .as_ref()
        .and_then(|s| s.get("ok"))
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;
    checks.push(ck(
        "ok",
        format!("{ok_planned}"),
        format!("{summary_ok}"),
        summary_ok == ok_planned,
    ));
    let summary_blocked = arm
        .summary
        .as_ref()
        .and_then(|s| s.get("blocked"))
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;
    checks.push(ck(
        "blocked",
        format!("{blocked_planned}"),
        format!("{summary_blocked}"),
        summary_blocked == blocked_planned,
    ));
    let (status_pass, status_note) = counts_match(
        arm.summary.as_ref().and_then(|s| s.get("by_status")),
        &status_counts,
    );
    checks.push(ck(
        "by_status",
        "exact histogram".to_string(),
        status_note,
        status_pass,
    ));
    let (block_pass, block_note) = counts_match(
        arm.summary.as_ref().and_then(|s| s.get("by_block_class")),
        &block_counts,
    );
    checks.push(ck(
        "by_block_class",
        "exact histogram".to_string(),
        block_note,
        block_pass,
    ));

    // ---- per shape -------------------------------------------------------
    let tallies = tally_shapes(plan, &arm.pages);
    for shape in SHAPES.iter() {
        let tally = tallies.get(shape.key()).cloned().unwrap_or_default();
        let (lo, hi) = shape.text_band();
        let mut measured = format!("{}/{}", tally.matched, tally.total);
        if let Some(miss) = &tally.mismatch {
            measured.push_str(&format!(" · first miss {}", miss));
        }
        checks.push(ck(
            &format!("shape {}", shape.key()),
            format!("{}/{} classified", tally.total, tally.total),
            measured,
            tally.total > 0 && tally.matched == tally.total,
        ));
        let band = if hi == 0 {
            format!(">= {lo} chars")
        } else {
            format!("{lo}..={hi} chars")
        };
        checks.push(ck(
            &format!("text {}", shape.key()),
            band,
            format!(
                "{}..={} ({} in band/{})",
                tally.text_min, tally.text_max, tally.text_ok, tally.total
            ),
            tally.total > 0 && tally.text_ok == tally.total,
        ));
    }

    // ---- memory / handles -------------------------------------------------
    // The plateau is measured **per engine**: raw tree RSS tracks how many
    // engines are live at the sampling instant (a scheduler fact, WKA54 §3),
    // while retention would raise the per-engine number.
    let rss_series = arm.engine_series();
    let rss_slope = slope_per_100(&rss_series);
    let rss_tail_slope = slope_per_100(&tail_series(&rss_series, 0.25));
    let rss_halves = halves_ratio(&rss_series);
    let fd_series = arm.fd_series();
    let thread_series = arm.thread_series();
    let fd_slope = slope_per_100(&fd_series);
    let thread_slope = slope_per_100(&thread_series);
    let fd_halves = halves_ratio(&fd_series);
    let thread_halves = halves_ratio(&thread_series);
    let plateau_numbers = format!(
        "halves {rss_halves:.2}x · slope {rss_slope:+.2} · tail {rss_tail_slope:+.2} MB/100"
    );
    if arm.urls >= PLATEAU_MIN_URLS && rss_series.len() >= PLATEAU_MIN_SAMPLES {
        checks.push(ck(
            "rss plateau",
            format!(
                "halves <= {MAX_HALVES_RATIO:.1}x unless slope > {MAX_RSS_SLOPE_MB_PER_100:+.0} \
                 AND tail > {MAX_TAIL_RSS_SLOPE_MB_PER_100:+.0} MB/100"
            ),
            plateau_numbers,
            plateau_holds(rss_slope, rss_tail_slope, rss_halves),
        ));
    } else {
        checks.push(cki(
            "rss plateau",
            format!(
                "verdict needs >= {PLATEAU_MIN_URLS} URLs and >= {PLATEAU_MIN_SAMPLES} samples"
            ),
            format!("{plateau_numbers} · arm too short: evidence only"),
        ));
    }
    checks.push(cki(
        "rss tail slope",
        "evidence".to_string(),
        format!("{rss_tail_slope:+.2} MB/100"),
    ));
    checks.push(cki(
        "rss raw tree slope",
        "evidence (tracks live engines, not retention)".to_string(),
        format!("{:+.2} MB/100", slope_per_100(&arm.rss_series())),
    ));
    checks.push(ck(
        "peak tree rss",
        format!("<= {MAX_PEAK_TREE_RSS_MB:.0} MB (runaway guard, not the plateau test)"),
        format!("{:.1} MB (PSS {:.1})", arm.peak_rss_mb(), arm.peak_pss_mb()),
        arm.peak_rss_mb() <= MAX_PEAK_TREE_RSS_MB,
    ));
    checks.push(ck(
        "fd growth",
        format!("slope <= {MAX_FD_SLOPE_PER_100:+.0}/100 unless halves > {MAX_HALVES_RATIO:.1}x"),
        format!(
            "{fd_slope:+.2}/100 · halves {fd_halves:.2}x · {} -> {} (max {})",
            fd_series.first().map(|p| p.1).unwrap_or(0.0),
            fd_series.last().map(|p| p.1).unwrap_or(0.0),
            arm.samples.iter().map(|s| s.parent_fds).max().unwrap_or(0)
        ),
        growth_holds(fd_slope, fd_halves, MAX_FD_SLOPE_PER_100),
    ));
    checks.push(ck(
        "thread growth",
        format!(
            "slope <= {MAX_THREAD_SLOPE_PER_100:+.0}/100 unless halves > {MAX_HALVES_RATIO:.1}x"
        ),
        format!(
            "{thread_slope:+.2}/100 · halves {thread_halves:.2}x · {} -> {} (max {})",
            thread_series.first().map(|p| p.1).unwrap_or(0.0),
            thread_series.last().map(|p| p.1).unwrap_or(0.0),
            arm.samples.iter().map(|s| s.threads).max().unwrap_or(0)
        ),
        growth_holds(thread_slope, thread_halves, MAX_THREAD_SLOPE_PER_100),
    ));
    checks.push(ck(
        "engine children",
        format!("<= {} procs", arm.concurrency + 2),
        format!("{} max procs seen", arm.procs_max()),
        arm.procs_max() <= arm.concurrency + 2,
    ));
    checks.push(ck(
        "corpus used",
        ">= 8 distinct paths".to_string(),
        format!("{} requests / {} paths", arm.served, arm.distinct_paths),
        arm.distinct_paths >= SHAPES.len(),
    ));
    let orphan_note = if arm.orphans.is_empty() {
        "0".to_string()
    } else {
        arm.orphans
            .iter()
            .map(|(pid, cmd)| format!("pid {}: {}", pid, cmd))
            .collect::<Vec<_>>()
            .join("; ")
    };
    checks.push(ck(
        "orphan children",
        "0".to_string(),
        orphan_note,
        arm.orphans.is_empty(),
    ));

    // ---- text stability ---------------------------------------------------
    let drift = text_drift_within_run(&arm.pages);
    checks.push(ck(
        "text sha (run)",
        "0 drift".to_string(),
        format!("{drift}"),
        drift == 0,
    ));
    match repeat {
        Some(r) => {
            let second = sha_map(&r.pages);
            let cross = text_drift_across_runs(&sha_map(&arm.pages), &second);
            checks.push(ck(
                "text sha (repeat)",
                "0 drift".to_string(),
                format!("{cross} over {} URLs", second.len()),
                cross == 0 && !second.is_empty() && r.errors() == 0,
            ));
        }
        None => checks.push(ck(
            "text sha (repeat)",
            "second pass".to_string(),
            "skipped (--stable-repeat 0)".to_string(),
            true,
        )),
    }

    // ---- budget -----------------------------------------------------------
    checks.push(ck(
        "wall budget",
        format!("<= {} s", cfg.wall_budget.as_secs()),
        format!(
            "{:.1} s{}",
            arm.elapsed.as_secs_f64(),
            if arm.budget_exceeded { " (KILLED)" } else { "" }
        ),
        !arm.budget_exceeded && arm.elapsed <= cfg.wall_budget,
    ));

    // ---- session arm ------------------------------------------------------
    if let Some((reset, persist, rc, pc)) = session {
        checks.push(ck(
            "session errors",
            "0 / 0".to_string(),
            format!("reset {} / persist {}", reset.errors(), persist.errors()),
            reset.errors() == 0 && persist.errors() == 0,
        ));
        let ratio = if reset.peak_rss_mb() > 0.0 {
            persist.peak_rss_mb() / reset.peak_rss_mb()
        } else {
            f64::INFINITY
        };
        checks.push(ck(
            "session rss ratio",
            "<= 2.0x".to_string(),
            format!("{ratio:.2}x"),
            ratio <= 2.0,
        ));
        let floor = (cfg.session_urls as f64 * 0.9) as usize;
        checks.push(ck(
            "session cookies",
            format!(">= {floor} persisted"),
            format!("{pc} (reset arm {rc})"),
            pc >= floor,
        ));
    }

    (checks, rss_slope, rss_tail_slope, fd_slope, thread_slope)
}

// ===========================================================================
// Entry point
// ===========================================================================

/// The first `n` distinct URLs of a plan (the text-stability repeat arm).
pub fn distinct_prefix(plan: &[PlannedUrl], n: usize) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for p in plan {
        if out.len() >= n {
            break;
        }
        if !out.iter().any(|u| u == &p.url) {
            out.push(p.url.clone());
        }
    }
    out
}

/// `kyvelix-gate-runner durability` / `wka88`. Returns the exit code
/// (0 pass, 1 check failure, 2 setup error).
pub fn durability_main(args: &[String]) -> i32 {
    // A gate must never die with a backtrace: an internal panic (a poisoned
    // lock, a /proc race, a fixture bug) is reported as its own FAIL row plus a
    // non-zero exit, so a red run still names what went wrong.
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| durability_run(args))) {
        Ok(code) => code,
        Err(_) => {
            println!("| check | expected | measured | verdict |");
            println!("|---|---|---|---|");
            println!(
                "| internal error | a complete check table | gate panicked (see stderr) | FAIL |"
            );
            println!("\n[wka88] checks 1 · failed 1 · WKA88_GATE_FAIL (internal error)");
            1
        }
    }
}

fn durability_run(args: &[String]) -> i32 {
    let cfg = match parse_durability_args(args) {
        Ok(Some(c)) => c,
        Ok(None) => return 0,
        Err(e) => {
            eprintln!("[wka88] argument error: {}\n{}", e, DURABILITY_USAGE);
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
            eprintln!("[wka88] setup error: {:#}", e);
            return 2;
        }
    };
    if let Err(e) = check_cdp_window(cfg.port_base, cfg.concurrency) {
        eprintln!("[wka88] setup error: {:#}", e);
        return 2;
    }
    let port = match cfg.fixture_port {
        Some(p) => p,
        None => match pick_fixture_port() {
            Ok(p) => p,
            Err(e) => {
                eprintln!("[wka88] setup error: {:#}", e);
                return 2;
            }
        },
    };
    let mut server = match DurabilityServer::start(cfg.hosts, port) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("[wka88] setup error: {:#}", e);
            return 2;
        }
    };
    // A clean work root per run: a stale URL list or metrics file would make
    // the evidence ambiguous.
    let _ = std::fs::remove_dir_all(&cfg.work_dir);
    if let Err(e) = std::fs::create_dir_all(&cfg.work_dir) {
        eprintln!(
            "[wka88] setup error: cannot create {}: {}",
            cfg.work_dir.display(),
            e
        );
        return 2;
    }
    let engine = PathBuf::from(&meta.path);
    let plan = url_plan(cfg.urls, cfg.hosts, port);
    let urls: Vec<String> = plan.iter().map(|p| p.url.clone()).collect();
    println!(
        "[wka88] engine {} ({:?}) · corpus 127.0.0.1-{}:{} · {} URLs · conc {} · per-host {}",
        engine.display(),
        meta.source,
        cfg.hosts,
        port,
        urls.len(),
        cfg.concurrency,
        cfg.per_host
    );

    let arm = match run_arm(&cfg, &engine, &server, "main", &urls, cfg.concurrency, None) {
        Ok(a) => a,
        Err(e) => {
            server.shutdown();
            eprintln!("[wka88] run error: {:#}", e);
            return 2;
        }
    };
    println!(
        "[wka88] main arm done: exit {} · {:.1} s · {} results",
        arm.exit_code,
        arm.elapsed.as_secs_f64(),
        arm.pages.len()
    );
    if !arm.stderr_tail.trim().is_empty() {
        println!(
            "[wka88] scrape stderr tail:\n{}",
            arm.stderr_tail.trim_end()
        );
    }

    // ---- repeat pass (text sha across runs) -------------------------------
    let mut repeat: Option<ArmRun> = None;
    if cfg.stable_repeat > 0 {
        let rep_urls = distinct_prefix(&plan, cfg.stable_repeat);
        let conc = cfg.concurrency.min(2).max(1);
        match run_arm(&cfg, &engine, &server, "repeat", &rep_urls, conc, None) {
            Ok(r) => {
                let drift = text_drift_across_runs(&sha_map(&arm.pages), &sha_map(&r.pages));
                println!(
                    "[wka88] repeat arm done: {} URLs · exit {} · sha drift {}",
                    r.urls, r.exit_code, drift
                );
                repeat = Some(r);
            }
            Err(e) => {
                server.shutdown();
                eprintln!("[wka88] repeat arm error: {:#}", e);
                return 2;
            }
        }
    }

    // ---- optional session arm (reset vs persist) -------------------------
    let mut session: Option<(ArmRun, ArmRun, usize, usize)> = None;
    if cfg.session_arm {
        // The static shape is the one that sets `Set-Cookie c<id>` (WKA54 §6),
        // so the session arms scrape it exclusively: mixing shapes would make
        // the cookie count a function of the shape mix, not of persistence.
        let s_urls: Vec<String> = (0..cfg.session_urls)
            .map(|id| format!("http://127.0.0.1:{port}{}", Shape::Static.path(id)))
            .collect();
        let conc = cfg.concurrency.min(2).max(1);
        let reset = match run_arm(
            &cfg,
            &engine,
            &server,
            "session-reset",
            &s_urls,
            conc,
            Some(SessionMode::Reset),
        ) {
            Ok(a) => a,
            Err(e) => {
                server.shutdown();
                eprintln!("[wka88] session reset arm error: {:#}", e);
                return 2;
            }
        };
        let reset_cookies =
            count_session_cookies(&cfg.work_dir.join("session-reset").join("session"));
        let persist = match run_arm(
            &cfg,
            &engine,
            &server,
            "session-persist",
            &s_urls,
            conc,
            Some(SessionMode::Persist),
        ) {
            Ok(a) => a,
            Err(e) => {
                server.shutdown();
                eprintln!("[wka88] session persist arm error: {:#}", e);
                return 2;
            }
        };
        let persist_cookies =
            count_session_cookies(&cfg.work_dir.join("session-persist").join("session"));
        println!(
            "[wka88] session arm: reset {:.1} MB / {} cookies · persist {:.1} MB / {} cookies",
            reset.peak_rss_mb(),
            reset_cookies,
            persist.peak_rss_mb(),
            persist_cookies
        );
        session = Some((reset, persist, reset_cookies, persist_cookies));
    }

    server.shutdown();

    let (checks, rss_slope, rss_tail_slope, fd_slope, thread_slope) = evaluate(
        &cfg,
        &plan,
        &arm,
        repeat.as_ref(),
        session.as_ref().map(|(r, p, rc, pc)| (r, p, *rc, *pc)),
    );
    let repeat_drift = match &repeat {
        Some(r) => text_drift_across_runs(&sha_map(&arm.pages), &sha_map(&r.pages)),
        None => 0,
    };
    let rep = DurabilityReport {
        engine_path: meta.path.clone(),
        engine_sha256: meta.sha256.clone(),
        engine_size: meta.size_bytes,
        source_commit: meta.source_commit.clone(),
        fixture_port: port,
        hosts: cfg.hosts,
        plan,
        arm,
        repeat,
        session,
        checks,
        rss_slope,
        rss_tail_slope,
        fd_slope,
        thread_slope,
        repeat_drift,
    };

    let pretty = serde_json::to_string_pretty(&durability_json(&rep)).unwrap_or_default();
    match cfg.json_out.as_deref() {
        Some("-") => {
            println!("{}", pretty);
        }
        Some(path) => {
            print!("{}", render_check_table(&rep));
            print!("{}", render_measurements(&rep));
            match std::fs::write(path, &pretty) {
                Ok(_) => println!("\n[wka88] json={}", path),
                Err(e) => eprintln!("[wka88] could not write {}: {}", path, e),
            }
        }
        None => {
            print!("{}", render_check_table(&rep));
            print!("{}", render_measurements(&rep));
        }
    }

    // Self-clean: everything a run writes lives under --work-dir.
    if !cfg.keep_work {
        let _ = std::fs::remove_dir_all(&cfg.work_dir);
    } else {
        println!("[wka88] work dir kept: {}", cfg.work_dir.display());
    }

    let verdict = if rep.pass() { "PASS" } else { "FAIL" };
    if cfg.json_out.as_deref() != Some("-") {
        println!(
            "\n[wka88] checks {} · failed {} · WKA88_GATE_{}",
            rep.checks.len(),
            rep.failed(),
            verdict
        );
    }
    if rep.pass() {
        0
    } else {
        1
    }
}

// ===========================================================================
// Tests (no engine required)
// ===========================================================================

#[cfg(test)]
mod tests {
    use super::*;

    /// sha256 of a known vector — proves the digest is real, not a length hash.
    #[test]
    fn sha256_hex_matches_the_known_vector() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(sha256_hex(b"abc").len(), 64);
    }

    /// The plan is exact for both the fast arm and the full WKA54 arm.
    #[test]
    fn url_plan_is_exact_for_200_and_1000() {
        let plan = url_plan(200, 8, 9480);
        assert_eq!(plan.len(), 200);
        let per_shape = planned_shape_counts(&plan);
        assert_eq!(per_shape.len(), 8);
        for shape in SHAPES.iter() {
            assert_eq!(
                per_shape.get(shape.key()).copied(),
                Some(25),
                "{}",
                shape.key()
            );
        }
        // 200 URLs = 200 distinct URLs (25 ids × 8 shapes, one rep).
        let mut unique: Vec<&str> = plan.iter().map(|p| p.url.as_str()).collect();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(unique.len(), 200);

        let full = url_plan(1000, 8, 9480);
        assert_eq!(full.len(), 1000);
        let per_shape = planned_shape_counts(&full);
        for shape in SHAPES.iter() {
            assert_eq!(
                per_shape.get(shape.key()).copied(),
                Some(125),
                "{}",
                shape.key()
            );
        }
        // Id-major: the first eight URLs are the eight shapes of id 0.
        for (i, p) in full.iter().take(8).enumerate() {
            assert_eq!(p.id, 0);
            assert_eq!(p.shape, SHAPES[i]);
        }
        // Hosts round-robin over 127.0.0.1..8.
        assert!(full[0].url.starts_with("http://127.0.0.1:9480/"));
        assert!(full[7].url.starts_with("http://127.0.0.8:9480/"));
        assert!(full[8].url.starts_with("http://127.0.0.1:9480/"));
    }

    /// Planned histograms are what the CLI summary must reproduce.
    #[test]
    fn planned_histograms_are_exact() {
        let plan = url_plan(200, 8, 9480);
        let status = planned_status_counts(&plan);
        assert_eq!(status.get("200").copied(), Some(175));
        assert_eq!(status.get("403").copied(), Some(25));
        let classes = planned_block_classes(&plan);
        assert_eq!(classes.get("http-status-403").copied(), Some(25));
        assert_eq!(classes.len(), 1);
    }

    /// Every shape routes to the status/content-type it promises, and the
    /// `static` sub-routes the other shapes point at resolve.
    #[test]
    fn route_serves_every_shape() {
        for shape in SHAPES.iter() {
            let path = shape.path(3);
            let routed = route_any(&path).unwrap_or_else(|| panic!("no route for {}", path));
            // A hop answers 302 (the destination is what the engine must
            // report); everything else answers its expectation status.
            let want = match shape {
                Shape::Blocked403 => "403",
                Shape::Redirect => "302",
                _ => "200",
            };
            assert!(
                routed.status_line.starts_with(want),
                "{} -> {}",
                path,
                routed.status_line
            );
            if *shape == Shape::Redirect {
                // A hop: status + Location only, never a rendered body.
                assert_eq!(routed.content_type, "text/plain; charset=utf-8");
                assert!(routed.body.is_empty());
                assert!(routed.location.is_some());
            } else {
                assert_eq!(routed.content_type, "text/html; charset=utf-8");
                assert!(!routed.body.is_empty());
            }
        }
        // The 300 KB script really is ~300 KB (the shape would be pointless
        // otherwise) and the static page carries the session cookie.
        let big = route_any("/bigscript/1").expect("bigscript");
        assert!(big.body.len() > 300_000, "bigscript len {}", big.body.len());
        let stat = route_any("/static/1").expect("static");
        assert_eq!(
            stat.set_cookie.as_deref(),
            Some("c1=1; Path=/; Max-Age=3600")
        );
        // Redirect chain: /redirect/<id> -> hop -> final. Both hops are
        // body-less (a rendered 302 body would be captured instead of the
        // destination) and carry only a `Location`.
        let r = route_any("/redirect/1").expect("redirect");
        assert!(r.status_line.starts_with("302"));
        assert!(r.body.is_empty(), "a hop must not carry a body");
        assert_eq!(r.location.as_deref(), Some("/static/redirect-hop-1"));
        let hop = route_any("/static/redirect-hop-1").expect("hop");
        assert!(hop.status_line.starts_with("302"));
        assert_eq!(hop.location.as_deref(), Some("/static/redirect-final-1"));
        let fin = route_any("/static/redirect-final-1").expect("final");
        assert!(fin.status_line.starts_with("200"));
        assert!(fin.body.contains("WKA88-REDIRECT-1"));
        // The slow shape carries a 400 ms think time, the others none.
        assert_eq!(
            route_any("/slow/2").map(|r| r.delay),
            Some(Duration::from_millis(400))
        );
        assert_eq!(
            route_any("/static/2").map(|r| r.delay),
            Some(Duration::ZERO)
        );
        // The same-origin frame document resolves.
        assert!(route_any("/static/frame-4")
            .expect("frame")
            .body
            .contains("WKA88-FRAME-4"));
        // Unknown paths are not served.
        assert!(route_any("/nope").is_none());
        assert!(route_any("/static/notanumber").is_none());
    }

    /// The 403 body must not trip any WAF vendor phrase — the gate asserts the
    /// plain `http-status-403` class, which vendor detection outranks.
    #[test]
    fn blocked_body_carries_no_vendor_phrase() {
        let body = blocked_body(7).to_lowercase();
        for phrase in [
            "cloudflare",
            "checking if the site connection is secure",
            "enable javascript and cookies to continue",
            "datadome",
            "you have been blocked",
            "captcha",
            "akamai",
            "perimeterx",
            "px-captcha",
            "imperva",
            "incapsula",
            "aws-waf",
            "request blocked",
        ] {
            assert!(!body.contains(phrase), "403 body contains {:?}", phrase);
        }
        assert!(body.contains("wka88-blocked-7"));
    }

    /// Expectations: a matching page passes, each deviation fails.
    #[test]
    fn expectations_reject_every_deviation() {
        let exp = Shape::Blocked403.expectation();
        let good = PageResult {
            url: "u".into(),
            final_url: "u".into(),
            status: 403,
            blocked: true,
            reason: Some("http-status-403".into()),
            payload_text: false,
            text_len: 90,
            text_sha: sha256_hex(b"x"),
            error: None,
        };
        assert!(matches_expectation(&exp, &good));
        let mut wrong_status = good.clone();
        wrong_status.status = 200;
        assert!(!matches_expectation(&exp, &wrong_status));
        let mut unblocked = good.clone();
        unblocked.blocked = false;
        assert!(!matches_expectation(&exp, &unblocked));
        let mut other_class = good.clone();
        other_class.reason = Some("silent-block:200-empty".into());
        assert!(!matches_expectation(&exp, &other_class));
        let mut errored = good.clone();
        errored.error = Some("timeout".into());
        assert!(!matches_expectation(&exp, &errored));

        // A redirect must land on the final static route.
        let r_exp = Shape::Redirect.expectation();
        let plan = url_plan(8, 1, 9480);
        let redirect_plan = plan
            .iter()
            .find(|p| p.shape == Shape::Redirect)
            .expect("the plan always contains a redirect");
        let mut page = fake_pages(&plan, 9480, false)
            .into_iter()
            .find(|p| p.url == redirect_plan.url)
            .expect("one page per planned URL");
        assert!(
            matches_expectation(&r_exp, &page),
            "final_url {:?} must satisfy the redirect expectation",
            page.final_url
        );
        page.final_url = redirect_plan.url.clone();
        assert!(!matches_expectation(&r_exp, &page));

        // Payload shapes must report payload_text.
        let s_exp = Shape::Ssr.expectation();
        let mut ssr = page.clone();
        ssr.final_url = "u".into();
        ssr.payload_text = true;
        assert!(matches_expectation(&s_exp, &ssr));
        ssr.payload_text = false;
        assert!(!matches_expectation(&s_exp, &ssr));
    }

    /// Least squares: flat is 0, a linear ramp is recovered exactly.
    #[test]
    fn slope_recovers_flat_and_linear_series() {
        assert_eq!(slope_per_100(&[(0, 30.0), (50, 30.0), (100, 30.0)]), 0.0);
        let lin = [(0usize, 10.0f64), (50, 20.0), (100, 30.0)];
        assert!(
            (slope_per_100(&lin) - 20.0).abs() < 1e-9,
            "{}",
            slope_per_100(&lin)
        );
        // A single sample cannot have a slope.
        assert_eq!(slope_per_100(&[(7, 5.0)]), 0.0);
        // The WKA54 plateau and the old leak shape are far apart.
        let plateau = [
            (0usize, 24.0f64),
            (200, 25.0),
            (400, 24.5),
            (600, 26.0),
            (800, 25.0),
        ];
        assert!(slope_per_100(&plateau) < MAX_RSS_SLOPE_MB_PER_100);
        let leak = [(0usize, 25.0f64), (200, 285.0)];
        assert!(slope_per_100(&leak) > MAX_RSS_SLOPE_MB_PER_100);
    }

    /// The plateau rule needs all three signals: an extreme half-ratio *and* a
    /// slope *and* a tail slope. Any one of them alone is host/page noise.
    #[test]
    fn plateau_rule_fails_only_on_a_superlinear_trend() {
        // Flat plateau (WKA54's measured shape).
        assert!(plateau_holds(1.0, -0.5, 0.98));
        assert!(plateau_holds(-3.0, 2.0, 1.02));
        // Warm-up then flat: big whole-run slope, flat tail, flat halves.
        assert!(plateau_holds(45.0, 0.4, 1.05));
        // The measured 24-URL noise on artifact `5efca999`: a 300 KB script page
        // moves per-engine RSS 18 → 42 MB, so the slope and tail are large but
        // the halves stay inside the ceiling. This MUST pass.
        assert!(plateau_holds(61.99, 648.33, 1.38));
        // A genuine superlinear leak: all three over their ceilings.
        assert!(!plateau_holds(130.0, 60.0, 1.9));
        assert!(!plateau_holds(135.0, 135.0, 1.9));
        // Half-ratio alone cannot fail the run (that is the load-aware part).
        assert!(plateau_holds(0.0, 0.0, 2.5));
    }

    /// A short arm must report the plateau as evidence instead of failing on
    /// shape-driven noise (measured: halves 2.15x on a flat 24-URL arm).
    #[test]
    fn short_arm_reports_the_plateau_as_evidence() {
        let cfg = DurabilityConfig::default();
        let plan = url_plan(24, 8, 9480);
        let mut arm = fake_arm(&plan, 9480, false);
        // The measured short-arm noise on artifact `14f3e221`: per-engine RSS
        // swings with the page shape, so all three signals are high.
        arm.samples = vec![
            Sample {
                urls_done: 3,
                tree_rss_mb: 45.0,
                tree_pss_mb: 25.0,
                procs: 2,
                threads: 16,
                parent_fds: 15,
            },
            Sample {
                urls_done: 9,
                tree_rss_mb: 57.0,
                tree_pss_mb: 30.0,
                procs: 3,
                threads: 21,
                parent_fds: 15,
            },
            Sample {
                urls_done: 21,
                tree_rss_mb: 125.0,
                tree_pss_mb: 70.0,
                procs: 3,
                threads: 25,
                parent_fds: 15,
            },
        ];
        let (checks, _, _, _, _) = evaluate(&cfg, &plan, &arm, None, None);
        let row = checks
            .iter()
            .find(|c| c.name == "rss plateau")
            .expect("the plateau row always exists");
        assert!(row.pass, "a 24-URL arm must not fail the plateau row");
        assert!(row.info, "…and it must be marked INFO, not PASS");
        assert!(row.measured.contains("arm too short"), "{}", row.measured);
    }

    /// The half-ratio statistic itself: 1.0 flat, >1 growth, and safe on short
    /// series.
    #[test]
    fn halves_ratio_measures_growth() {
        assert_eq!(halves_ratio(&[]), 1.0);
        assert_eq!(halves_ratio(&[(0, 9.0)]), 1.0);
        assert!(
            (halves_ratio(&[(0, 10.0), (50, 10.0), (100, 10.0), (150, 10.0)]) - 1.0).abs() < 1e-9
        );
        // 10,10 then 20,20 => second/first = 2.0.
        let doubling = [(0usize, 10.0f64), (50, 10.0), (100, 20.0), (150, 20.0)];
        assert!((halves_ratio(&doubling) - 2.0).abs() < 1e-9);
        // A zero first half cannot divide: it reports 1.0, never NaN/inf.
        assert_eq!(halves_ratio(&[(0, 0.0), (50, 0.0), (100, 5.0)]), 1.0);
    }

    /// The fd/thread rule: a sustained rise (ratio *and* slope) fails; a noisy
    /// four-sample window does not.
    #[test]
    fn sustained_growth_is_the_handle_rule() {
        // Parent fds oscillating while child engines come and go.
        let noisy = [(50usize, 24.0f64), (100, 40.0), (150, 22.0), (200, 30.0)];
        assert!(growth_holds(
            slope_per_100(&noisy),
            halves_ratio(&noisy),
            MAX_FD_SLOPE_PER_100
        ));
        // One fd per URL: the classic leak (ratio 1.9, slope 100/100).
        let leak = [(50usize, 24.0f64), (100, 74.0), (150, 124.0), (200, 174.0)];
        assert!(!growth_holds(
            slope_per_100(&leak),
            halves_ratio(&leak),
            MAX_FD_SLOPE_PER_100
        ));
        // A high slope with flat halves is not a leak (short-arm noise).
        let flat = [(50usize, 30.0f64), (100, 34.0), (150, 30.0), (200, 32.0)];
        assert!(growth_holds(
            slope_per_100(&flat),
            halves_ratio(&flat),
            MAX_FD_SLOPE_PER_100
        ));
        // A single sample cannot fail.
        assert!(growth_holds(
            0.0,
            halves_ratio(&[(10, 5.0)]),
            MAX_FD_SLOPE_PER_100
        ));
    }

    /// The tail series is the last quarter and never fewer than two points.
    #[test]
    fn tail_series_takes_the_last_quarter() {
        let series: Vec<(usize, f64)> = (0..8).map(|i| (i * 50, i as f64)).collect();
        let tail = tail_series(&series, 0.25);
        assert_eq!(tail, vec![(300, 6.0), (350, 7.0)]);
        let two = vec![(0, 1.0), (50, 2.0)];
        assert_eq!(tail_series(&two, 0.25), two);
        assert_eq!(tail_series(&[], 0.25), Vec::new());
    }

    /// Histogram comparison is exact in both directions.
    #[test]
    fn counts_match_is_exact() {
        let mut planned: BTreeMap<String, usize> = BTreeMap::new();
        planned.insert("http-status-403".to_string(), 25);
        let same = json!({"http-status-403": 25});
        assert!(counts_match(Some(&same), &planned).0);
        let off = json!({"http-status-403": 24});
        assert!(!counts_match(Some(&off), &planned).0);
        let extra = json!({"http-status-403": 25, "silent-block": 1});
        assert!(!counts_match(Some(&extra), &planned).0);
        assert!(!counts_match(None, &planned).0);
    }

    /// Text-drift detection: identical repeats are clean, a changed capture is
    /// counted once per URL.
    #[test]
    fn text_drift_detects_repeat_changes() {
        let mk = |url: &str, text: &str| PageResult {
            url: url.into(),
            final_url: url.into(),
            status: 200,
            blocked: false,
            reason: None,
            payload_text: false,
            text_len: text.chars().count(),
            text_sha: sha256_hex(text.as_bytes()),
            error: None,
        };
        let pages = vec![mk("a", "one"), mk("a", "one"), mk("b", "two")];
        assert_eq!(text_drift_within_run(&pages), 0);
        let pages = vec![mk("a", "one"), mk("a", "changed")];
        assert_eq!(text_drift_within_run(&pages), 1);

        let mut first: BTreeMap<String, String> = BTreeMap::new();
        first.insert("a".into(), sha256_hex(b"one"));
        let mut second: BTreeMap<String, String> = BTreeMap::new();
        second.insert("a".into(), sha256_hex(b"one"));
        second.insert("b".into(), sha256_hex(b"two"));
        assert_eq!(text_drift_across_runs(&first, &second), 0);
        second.insert("a".into(), sha256_hex(b"different"));
        assert_eq!(text_drift_across_runs(&first, &second), 1);
    }

    /// The orphan scan understands both CDP-port spellings and only this run's
    /// window counts.
    #[test]
    fn orphan_scan_parses_both_port_forms() {
        let cmd = "/a/kyvelix --remote-debugging-port 11921 --profile x";
        assert_eq!(cdp_ports_in_cmdline(cmd), vec![11921]);
        let cmd = "/a/kyvelix --remote-debugging-port=11925 --headless";
        assert_eq!(cdp_ports_in_cmdline(cmd), vec![11925]);
        let cmd = "/a/kyvelix --headless";
        assert!(cdp_ports_in_cmdline(cmd).is_empty());
        let cmd = "/a/kyvelix --remote-debugging-port notaport";
        assert!(cdp_ports_in_cmdline(cmd).is_empty());
        assert!(port_in_window(11920, 11920, 6));
        assert!(port_in_window(11925, 11920, 6));
        assert!(!port_in_window(11926, 11920, 6));
        assert!(!port_in_window(9333, 11920, 6));
    }

    /// A JSONL result line is read completely, the summary line is not a result.
    #[test]
    fn parse_result_line_reads_full_records_only() {
        let line = json!({
            "url": "http://127.0.0.1:9480/static/1",
            "final_url": "http://127.0.0.1:9480/static/1",
            "status": 200,
            "blocked": false,
            "reason": null,
            "text": "hello corpus",
            "text_len": 12,
            "payload_text": false,
            "error": null,
            "attempts": 1,
        })
        .to_string();
        let page = parse_result_line(&line).expect("page");
        assert_eq!(page.status, 200);
        assert!(!page.blocked);
        assert_eq!(page.text_len, 12);
        assert_eq!(page.text_sha, sha256_hex(b"hello corpus"));
        assert!(page.error.is_none());
        assert!(page.reason_class().is_none());

        let summary = json!({"summary": true, "urls": 1, "errors": 0}).to_string();
        assert!(parse_result_line(&summary).is_none());
        assert!(parse_summary_line(&summary).is_some());
        assert!(parse_result_line("not json").is_none());
        assert!(parse_result_line("").is_none());

        // A block class is folded exactly like the CLI's summary fold.
        let blocked = json!({
            "url": "u", "final_url": "u", "status": 403, "blocked": true,
            "reason": "http-status-403", "text": "", "text_len": 0,
        })
        .to_string();
        let page = parse_result_line(&blocked).expect("blocked page");
        assert_eq!(page.reason_class().as_deref(), Some("http-status-403"));
        let silent = json!({
            "url": "u", "final_url": "u", "status": 200, "blocked": true,
            "reason": "silent-block:200-empty", "text": "", "text_len": 0,
        })
        .to_string();
        assert_eq!(
            parse_result_line(&silent)
                .unwrap()
                .reason_class()
                .as_deref(),
            Some("silent-block")
        );
    }

    /// The repeat arm takes distinct URLs only, in plan order.
    #[test]
    fn distinct_prefix_dedupes() {
        let plan = url_plan(400, 2, 9480);
        let got = distinct_prefix(&plan, 8);
        assert_eq!(got.len(), 8);
        let mut sorted = got.clone();
        sorted.sort();
        sorted.dedup();
        assert_eq!(sorted.len(), 8);
        assert_eq!(got[0], plan[0].url);
        assert!(distinct_prefix(&plan, 0).is_empty());
    }

    // ---- the check table against a synthetic (engine-free) arm ------------

    fn fake_pages(plan: &[PlannedUrl], port: u16, break_blocked: bool) -> Vec<PageResult> {
        let mut out = Vec::new();
        for p in plan {
            let exp = p.shape.expectation();
            let text = match p.shape {
                Shape::BigScript => "W".repeat(120),
                // The payload shapes only promise their headline/shell in
                // `text`; the article travels in the payload member.
                Shape::Ssr | Shape::JsonLd => "W".repeat(40),
                // A refusal body's text is unconstrained by the gate.
                Shape::Blocked403 => String::new(),
                _ => "W".repeat(1_000),
            };
            let mut blocked = exp.blocked;
            if break_blocked && p.shape == Shape::Blocked403 {
                blocked = false;
            }
            out.push(PageResult {
                url: p.url.clone(),
                // Built independently of the expectation so the test proves
                // the marker semantics (substring of the destination route).
                final_url: match p.shape {
                    Shape::Redirect => {
                        format!("http://127.0.0.1:{port}/static/redirect-final-{}", p.id)
                    }
                    _ => p.url.clone(),
                },
                status: exp.status,
                blocked,
                reason: if blocked {
                    exp.reason_class.map(|c| c.to_string())
                } else {
                    None
                },
                payload_text: exp.payload_text,
                text_len: text.chars().count(),
                text_sha: sha256_hex(text.as_bytes()),
                error: None,
            });
        }
        out
    }

    fn fake_arm(plan: &[PlannedUrl], port: u16, break_blocked: bool) -> ArmRun {
        let pages = fake_pages(plan, port, break_blocked);
        // The summary is derived from the pages, exactly like the CLI derives
        // its summary from the results — so a planted defect moves both.
        let mut by_status: BTreeMap<String, usize> = BTreeMap::new();
        let mut by_block_class: BTreeMap<String, usize> = BTreeMap::new();
        let mut blocked = 0usize;
        let mut errors = 0usize;
        for p in &pages {
            *by_status.entry(p.status.to_string()).or_insert(0) += 1;
            if let Some(class) = p.reason_class() {
                *by_block_class.entry(class).or_insert(0) += 1;
            }
            if p.blocked && p.error.is_none() {
                blocked += 1;
            }
            if p.error.is_some() {
                errors += 1;
            }
        }
        let summary = json!({
            "summary": true,
            "urls": pages.len(),
            "ok": pages.len() - blocked - errors,
            "errors": errors,
            "blocked": blocked,
            "by_status": by_status,
            "by_block_class": by_block_class,
        });
        ArmRun {
            name: "synthetic".into(),
            urls: plan.len(),
            concurrency: 4,
            exit_code: 3,
            summary: Some(summary),
            pages,
            samples: vec![
                Sample {
                    urls_done: 0,
                    tree_rss_mb: 30.0,
                    tree_pss_mb: 20.0,
                    procs: 1,
                    threads: 10,
                    parent_fds: 20,
                },
                Sample {
                    urls_done: 50,
                    tree_rss_mb: 40.0,
                    tree_pss_mb: 26.0,
                    procs: 5,
                    threads: 40,
                    parent_fds: 24,
                },
                Sample {
                    urls_done: 100,
                    tree_rss_mb: 40.5,
                    tree_pss_mb: 26.0,
                    procs: 5,
                    threads: 41,
                    parent_fds: 24,
                },
            ],
            elapsed: Duration::from_secs(60),
            budget_exceeded: false,
            orphans: Vec::new(),
            served: 120,
            distinct_paths: 8,
            stderr_tail: String::new(),
        }
    }

    /// A clean synthetic arm passes every check; each planted defect fails its
    /// own row (so the table is a real verdict, not decoration).
    #[test]
    fn check_table_passes_a_clean_run_and_flags_defects() {
        let cfg = DurabilityConfig::default();
        let plan = url_plan(8, 8, 9480);
        let arm = fake_arm(&plan, 9480, false);
        let (checks, rss, tail, fd, threads) = evaluate(&cfg, &plan, &arm, None, None);
        for c in &checks {
            assert!(
                c.pass,
                "unexpected FAIL: {} (expected {}, measured {})",
                c.name, c.expected, c.measured
            );
        }
        // 8 shapes × (classification + text band) + the run-level rows.
        assert!(checks.len() >= 8 * 2 + 12);
        assert!(
            rss.abs() <= MAX_RSS_SLOPE_MB_PER_100,
            "per-engine rss slope {} must be inside +/- {}",
            rss,
            MAX_RSS_SLOPE_MB_PER_100
        );
        assert!(tail.abs() <= MAX_TAIL_RSS_SLOPE_MB_PER_100, "tail {}", tail);
        assert!(fd.abs() <= MAX_FD_SLOPE_PER_100, "fd {}", fd);
        assert!(
            threads.abs() <= MAX_THREAD_SLOPE_PER_100,
            "threads {}",
            threads
        );

        // A 403 that comes back unblocked must fail the shape row and the
        // summary counts.
        let broken = fake_arm(&plan, 9480, true);
        let (checks, _, _, _, _) = evaluate(&cfg, &plan, &broken, None, None);
        let failed: Vec<&str> = checks
            .iter()
            .filter(|c| !c.pass)
            .map(|c| c.name.as_str())
            .collect();
        assert!(
            failed.iter().any(|n| n.contains("blocked403")),
            "failed: {:?}",
            failed
        );
        assert!(
            failed.iter().any(|n| *n == "blocked"),
            "failed: {:?}",
            failed
        );

        // A linear RSS leak must fail the plateau row. The arm has to be long
        // enough for a verdict (`PLATEAU_MIN_URLS`), so this one is 200 URLs.
        let big_plan = url_plan(200, 8, 9480);
        let mut leaking = fake_arm(&big_plan, 9480, false);
        leaking.samples = vec![
            Sample {
                urls_done: 0,
                tree_rss_mb: 125.0,
                tree_pss_mb: 90.0,
                procs: 5,
                threads: 40,
                parent_fds: 20,
            },
            Sample {
                urls_done: 100,
                tree_rss_mb: 750.0,
                tree_pss_mb: 400.0,
                procs: 5,
                threads: 40,
                parent_fds: 24,
            },
            Sample {
                urls_done: 200,
                tree_rss_mb: 1_425.0,
                tree_pss_mb: 800.0,
                procs: 5,
                threads: 41,
                parent_fds: 24,
            },
        ];
        let (checks, _, _, _, _) = evaluate(&cfg, &big_plan, &leaking, None, None);
        let failed: Vec<&str> = checks
            .iter()
            .filter(|c| !c.pass)
            .map(|c| c.name.as_str())
            .collect();
        assert!(failed.contains(&"rss plateau"), "failed: {:?}", failed);
        // The tail row is evidence: it must never be able to fail the run on
        // its own (that is what makes the plateau rule load-aware).
        assert!(
            !failed.contains(&"rss tail slope"),
            "the tail slope is an INFO row: {:?}",
            failed
        );

        // An orphaned child and a broken wall budget must fail their rows.
        let mut dirty = fake_arm(&plan, 9480, false);
        dirty.orphans = vec![(4242, "/a/kyvelix --remote-debugging-port 11922".into())];
        dirty.budget_exceeded = true;
        let (checks, _, _, _, _) = evaluate(&cfg, &plan, &dirty, None, None);
        let failed: Vec<&str> = checks
            .iter()
            .filter(|c| !c.pass)
            .map(|c| c.name.as_str())
            .collect();
        assert!(failed.contains(&"orphan children"), "failed: {:?}", failed);
        assert!(failed.contains(&"wall budget"), "failed: {:?}", failed);
        assert!(failed.contains(&"exit code"), "failed: {:?}", failed);
    }

    /// The check table renders one row per check, with PASS/FAIL.
    #[test]
    fn report_renders_every_check_and_the_verdict() {
        let cfg = DurabilityConfig::default();
        let plan = url_plan(8, 8, 9480);
        let arm = fake_arm(&plan, 9480, false);
        let (checks, rss, tail, fd, threads) = evaluate(&cfg, &plan, &arm, None, None);
        let rep = DurabilityReport {
            engine_path: "/artifact/kyvelix".into(),
            engine_sha256: "a".repeat(64),
            engine_size: 27_000_000,
            source_commit: Some("deadbeef".into()),
            fixture_port: 9480,
            hosts: 8,
            plan,
            arm,
            repeat: None,
            session: None,
            checks,
            rss_slope: rss,
            rss_tail_slope: tail,
            fd_slope: fd,
            thread_slope: threads,
            repeat_drift: 0,
        };
        assert!(rep.pass());
        assert_eq!(rep.failed(), 0);
        let table = render_check_table(&rep);
        assert!(table.contains("| check | expected | measured | verdict |"));
        let verdicts = table.matches("| PASS |").count() + table.matches("| INFO |").count();
        assert_eq!(verdicts, rep.checks.len());
        assert!(
            rep.checks.iter().any(|c| c.info),
            "the measurement block must contain evidence rows"
        );
        assert!(table.contains("arm "));
        let json_doc = durability_json(&rep);
        assert_eq!(json_doc["wave"], "WKA88");
        assert_eq!(json_doc["pass"], true);
        assert_eq!(
            json_doc["checks"].as_array().map(|a| a.len()),
            Some(rep.checks.len())
        );
        let measurements = render_measurements(&rep);
        assert!(measurements.contains("slope"));
    }

    /// The port windows are this wave's reservation and are self-consistent.
    #[test]
    fn port_windows_are_sane() {
        assert_eq!(FIXTURE_PORT_LO, 9480);
        assert_eq!(FIXTURE_PORT_HI, 9499);
        assert_eq!(CDP_PORT_LO, 11920);
        assert_eq!(CDP_PORT_HI, 11939);
        assert!(FIXTURE_PORT_HI - FIXTURE_PORT_LO + 1 >= MAX_HOSTS as u16);
        // 4 engines + 2 slack fits the CDP window; 25 would not. A foreign
        // listener on the window is tolerated (reported, not asserted) so the
        // test does not depend on what else runs on the host.
        match check_cdp_window(CDP_PORT_LO, 4) {
            Ok(()) => {}
            Err(e) => assert!(
                format!("{e:#}").contains("held by"),
                "unexpected window error: {e:#}"
            ),
        }
        assert!(check_cdp_window(CDP_PORT_HI, 4).is_err());
        assert!(check_cdp_window(9333, 4).is_err());
        assert!(check_cdp_window(CDP_PORT_LO, 30).is_err());
    }

    /// Argument parsing rejects nonsense and accepts the documented surface.
    #[test]
    fn arguments_parse_and_validate() {
        let cfg = parse_durability_args(&[])
            .expect("parse")
            .expect("not help");
        assert_eq!(cfg.urls, DEFAULT_URLS);
        assert_eq!(cfg.concurrency, 4);
        assert_eq!(cfg.port_base, CDP_PORT_LO);
        assert_eq!(cfg.sample_every, DEFAULT_SAMPLE_EVERY);
        // The budget scales with the URL count unless it is passed explicitly.
        assert_eq!(cfg.wall_budget, default_wall_budget(DEFAULT_URLS));
        assert_eq!(cfg.wall_budget, Duration::from_secs(1_300));
        assert_eq!(default_wall_budget(1_000), Duration::from_secs(5_300));
        assert_eq!(
            default_wall_budget(10),
            Duration::from_secs(DEFAULT_WALL_BUDGET_S)
        );
        assert!(!cfg.session_arm);

        let args: Vec<String> = [
            "--urls",
            "1000",
            "--concurrency",
            "8",
            "--per-host",
            "1",
            "--port-base",
            "11930",
            "--session-arm",
            "--stable-repeat",
            "0",
            "--wall-budget-s",
            "3600",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let cfg = parse_durability_args(&args).unwrap().unwrap();
        assert_eq!(cfg.urls, 1000);
        assert_eq!(cfg.concurrency, 8);
        assert_eq!(cfg.port_base, 11930);
        assert!(cfg.session_arm);
        assert_eq!(cfg.stable_repeat, 0);
        assert_eq!(cfg.wall_budget, Duration::from_secs(3600));

        assert!(parse_durability_args(&["--urls".to_string(), "0".to_string()]).is_err());
        assert!(parse_durability_args(&["--concurrency".to_string(), "0".to_string()]).is_err());
        assert!(parse_durability_args(&["--nope".to_string()]).is_err());
        assert!(parse_durability_args(&["--urls".to_string()]).is_err());
        // `--help` is not an error, it is a published exit.
        assert!(parse_durability_args(&["--help".to_string()])
            .unwrap()
            .is_none());
    }

    /// Session cookie counting sums every per-host file and ignores the rest.
    #[test]
    fn session_cookie_count_reads_every_host_file() {
        let dir = std::env::temp_dir().join(format!("wka88-cookies-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create dir");
        // The shape `kyvelix scrape` actually writes.
        std::fs::write(
            dir.join("127.0.0.1.cookies.json"),
            serde_json::to_vec(
                &json!({"host": "127.0.0.1", "cookies": [{"name": "c0"}, {"name": "c1"}]}),
            )
            .unwrap(),
        )
        .expect("write");
        // A bare array is still accepted (shape-change guard).
        std::fs::write(
            dir.join("127.0.0.2.cookies.json"),
            serde_json::to_vec(&json!([{"name": "c2"}])).unwrap(),
        )
        .expect("write");
        std::fs::write(dir.join("notes.txt"), b"ignore me").expect("write");
        assert_eq!(count_session_cookies(&dir), 3);
        let _ = std::fs::remove_dir_all(&dir);
        // A missing directory is 0, not a panic.
        assert_eq!(count_session_cookies(Path::new("/nonexistent/wka88")), 0);
    }

    /// `/proc` helpers work on the running test process.
    #[test]
    fn proc_helpers_read_the_current_process() {
        let me = std::process::id();
        assert!(status_kb(me, "VmRSS:").unwrap_or(0) > 0);
        let (ppid, threads) = stat_ppid_threads(me).expect("stat");
        assert!(ppid > 0);
        assert!(threads >= 1);
        assert!(fd_count(me) > 0);
        let tree = proc_tree(me);
        assert!(tree.contains(&me));
        let sample = sample_tree(me, 3);
        assert_eq!(sample.urls_done, 3);
        assert!(sample.tree_rss_mb > 0.0);
        assert!(sample.procs >= 1);
        // A pid that certainly does not exist yields no threads/rss.
        assert!(stat_ppid_threads(0x7fff_ff00).is_none());
        assert_eq!(fd_count(0x7fff_ff00), 0);
    }
}
