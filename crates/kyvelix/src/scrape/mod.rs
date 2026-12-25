//! KYVELIX-WKA39 — first-class operator scrape loop (`kyvelix scrape`).
//!
//! Before this wave an operator drove the engine by hand over CDP. This
//! module turns that into one command:
//!
//! ```text
//! kyvelix scrape https://example.com https://news.ycombinator.com \
//!     --concurrency 4 --per-host 1 --delay-ms 250 --timeout-ms 20000
//! ```
//!
//! Each URL is scraped by its **own child `kyvelix` engine** (fresh browser
//! state, deterministic teardown), driven over the engine's CDP WebSocket by
//! the minimal id-matched client in [`cdp`]. One JSON object per URL is
//! written to stdout (JSONL); a final `{"summary": true, …}` line closes the
//! run. Nothing else is printed to stdout on this path — the server boot,
//! tracing subscriber and CDP listener are never started.
//!
//! The engine-side scrape primitives are the production ones: extraction mode
//! (`KYVELIX_EXTRACTION_MODE=1`, tier-0 text-first), `Kyvelix.ready` (native
//! readiness, no JS materialization), `Kyvelix.extract` (Rust-arena text +
//! the W714A `json` payload member) and `Kyvelix.textFirstStats`
//! (`t_first_text_ms`). The CLI adds the operator surface the engine does not
//! have: concurrency, per-host politeness, bounded retries with backoff,
//! proxy rotation, cookie sessions and a run summary.
//!
//! Ownership: this file lives in the `kyvelix` bin crate only. It calls the
//! engine, never modifies it (cdp/jsrt/net/… are owned by other waves).

pub mod block;
pub mod cdp;
pub mod engine;
pub mod session;
pub mod waf;

use std::collections::{BTreeMap, VecDeque};
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde_json::{json, Value};

/// Exit codes (documented in `docs/scrape-cli.md`).
pub const EXIT_OK: i32 = 0;
/// At least one URL ended in a transport/timeout error (after retries).
pub const EXIT_ERROR: i32 = 1;
/// Bad invocation (clap itself also exits 2 for parse errors).
pub const EXIT_USAGE: i32 = 2;
/// Every URL was scraped, but at least one was classified as blocked.
pub const EXIT_BLOCKED: i32 = 3;

/// Persona names accepted by the engine's `--profile` flag. Kept in sync with
/// `cli::Cli::profile` (a unit test asserts both lists).
pub const PERSONAS: &[&str] = &[
    "chrome131-win11",
    "chrome131-macos",
    "chrome131-linux",
    "chrome131-headless-linux",
    "chrome131-android",
    "firefox-linux",
];

/// `--js-backend` values accepted by the engine.
pub const JS_BACKENDS: &[&str] = &["auto", "quickjs", "v8", "node", "bun", "aot", "jsc"];

/// KYVELIX-WKA42: how long after `Page.navigate`'s response to wait for the
/// main document's `Network.responseReceived` (the status source). The old
/// fixed 150 ms quiet window dropped it on slow https/h2 TTFB; this is generous
/// enough for a slow origin while still bounding a dead navigation. A
/// `Page.loadEventFired` / `Network.loadingFailed` ends the wait immediately.
pub const NAV_DOCUMENT_WAIT: Duration = Duration::from_millis(2_000);

/// KYVELIX-WKA42: pump interval for the IndexedDB bridge. Each step sleeps this
/// long and evaluates once (which pumps the page's timer/job queue), giving a
/// page that answers `kyvelix-idb-ready` room to finish its open → get → put
/// chain before the CLI flushes; the loop stops as soon as a write shows up.
pub const IDB_SETTLE: Duration = Duration::from_millis(40);

/// Parse `url` into a storage origin (`scheme://host:port`, the engine's
/// `Origin::serialize` form used for CDP `storageId` and stor keys).
fn origin_of(url: &str) -> Option<kyvelix_core::security::origin::Origin> {
    let parsed = url::Url::parse(url).ok()?;
    kyvelix_core::security::origin::Origin::from_url(&parsed)
}

/// The `kyvelix` subcommand surface.
#[derive(clap::Subcommand, Debug, Clone)]
pub enum ScrapeCommand {
    /// Scrape one or more URLs to JSONL with concurrency, per-host politeness,
    /// retries, proxy rotation and cookie sessions.
    Scrape(ScrapeArgs),
}

/// Operator-facing options for `kyvelix scrape`.
#[derive(clap::Args, Debug, Clone)]
pub struct ScrapeArgs {
    /// URLs to scrape (one JSON object per URL on stdout).
    #[arg(value_name = "URL")]
    pub urls: Vec<String>,

    /// Read URLs from a file (one per line; blank lines and `#` comments
    /// skipped). Combined with the positional URLs.
    #[arg(long, value_name = "FILE")]
    pub urls_file: Option<PathBuf>,

    /// Global cap on engines in flight.
    #[arg(long, default_value_t = 4, value_name = "N")]
    pub concurrency: usize,

    /// Per-host cap on engines in flight.
    #[arg(long, default_value_t = 1, value_name = "N")]
    pub per_host: usize,

    /// Minimum delay between two request starts to the same host.
    #[arg(long, default_value_t = 0, value_name = "MS")]
    pub delay_ms: u64,

    /// Per-URL deadline covering navigation + readiness + extraction.
    #[arg(long, default_value_t = 30_000, value_name = "MS")]
    pub timeout_ms: u64,

    /// Retries after the first attempt (transport errors, timeouts, 429/5xx;
    /// and 403 when `--proxy-on-block` is active). 403/404 are never retried
    /// otherwise.
    #[arg(long, default_value_t = 2, value_name = "N")]
    pub retries: usize,

    /// Base exponential backoff between retries (doubled per attempt, plus
    /// deterministic jitter).
    #[arg(long, default_value_t = 250, value_name = "MS")]
    pub retry_base_ms: u64,

    /// Cap on any single backoff sleep.
    #[arg(long, default_value_t = 8_000, value_name = "MS")]
    pub retry_max_ms: u64,

    /// Proxy URL for rotation (repeatable), e.g. `http://user:pass@host:3128`.
    /// One proxy is assigned per attempt, round-robin.
    #[arg(long = "proxy", value_name = "URL")]
    pub proxies: Vec<String>,

    /// File with one proxy URL per line (blank lines and `#` skipped).
    #[arg(long, value_name = "FILE")]
    pub proxy_file: Option<PathBuf>,

    /// Start direct and only rotate a proxy in after a block is detected.
    #[arg(long)]
    pub proxy_on_block: bool,

    /// Persist and restore a full per-host browser session under this
    /// directory: cookies (`Network.getAllCookies`), `localStorage` (durable
    /// `stor` root via `KYVELIX_STORAGE_DIR`), `sessionStorage`
    /// (`DOMStorage`), and IndexedDB (durable `stor` IDB store + the injected
    /// `indexedDB` bridge). `--reset-session` deletes it all first.
    #[arg(long, value_name = "DIR")]
    pub session_dir: Option<PathBuf>,

    /// Delete the session directory before starting.
    #[arg(long)]
    pub reset_session: bool,

    /// Fingerprint persona for every spawned engine.
    #[arg(
        long,
        default_value = "chrome131-win11",
        value_parser = [
            "chrome131-win11",
            "chrome131-macos",
            "chrome131-linux",
            "chrome131-headless-linux",
            "chrome131-android",
            "firefox-linux",
        ]
    )]
    pub persona: String,

    /// JS backend for every spawned engine.
    #[arg(
        long,
        default_value = "auto",
        value_parser = ["auto", "quickjs", "v8", "node", "bun", "aot", "jsc"]
    )]
    pub js_backend: String,

    /// Engine binary to spawn (default: this executable, or
    /// `$KYVELIX_ENGINE_BIN` / `$WPT_ENGINE_BIN`).
    #[arg(long, value_name = "PATH")]
    pub engine: Option<PathBuf>,

    /// Base CDP port for the spawned engines (each attempt takes the next
    /// free port from here).
    #[arg(long, default_value_t = 9700, value_name = "PORT")]
    pub port_base: u16,

    /// Disable extraction mode (run the full-compat lifecycle instead).
    #[arg(long)]
    pub full_compat: bool,

    /// Write `{"summary": …, "results": […]}` as one JSON document here.
    #[arg(long, value_name = "FILE")]
    pub metrics_file: Option<PathBuf>,

    /// Cap emitted `text` length (0 = no cap).
    #[arg(long, default_value_t = 0, value_name = "N")]
    pub max_text_chars: usize,
}

/// Resolved, validated run configuration.
struct Config {
    engine: PathBuf,
    persona: String,
    js_backend: String,
    extraction: bool,
    concurrency: usize,
    per_host: usize,
    delay: Duration,
    timeout: Duration,
    retries: usize,
    retry_base: Duration,
    retry_max: Duration,
    proxies: Vec<String>,
    proxy_on_block: bool,
    session_dir: Option<PathBuf>,
    port_base: u16,
    max_text_chars: usize,
    metrics_file: Option<PathBuf>,
    /// Round-robin cursor shared by every job (proxy rotation per attempt).
    proxy_cursor: AtomicUsize,
}

impl Config {
    fn from_args(args: &ScrapeArgs) -> Result<Self> {
        if args.concurrency == 0 {
            anyhow::bail!("--concurrency must be at least 1");
        }
        if args.per_host == 0 {
            anyhow::bail!("--per-host must be at least 1");
        }
        if args.timeout_ms == 0 {
            anyhow::bail!("--timeout-ms must be at least 1");
        }
        if args.retry_base_ms == 0 || args.retry_max_ms == 0 {
            anyhow::bail!("--retry-base-ms and --retry-max-ms must be at least 1");
        }
        if args.reset_session && args.session_dir.is_none() {
            anyhow::bail!("--reset-session requires --session-dir");
        }
        // Defense in depth: clap already restricts these, but a Config built
        // programmatically must not hand an unknown persona/backend to a
        // child engine (the child would fail at its own clap parse).
        if !PERSONAS.contains(&args.persona.as_str()) {
            anyhow::bail!("unknown persona {:?}", args.persona);
        }
        if !JS_BACKENDS.contains(&args.js_backend.as_str()) {
            anyhow::bail!("unknown JS backend {:?}", args.js_backend);
        }
        let engine = args
            .engine
            .clone()
            .or_else(|| std::env::var_os("KYVELIX_ENGINE_BIN").map(PathBuf::from))
            .or_else(|| std::env::var_os("WPT_ENGINE_BIN").map(PathBuf::from))
            .or_else(|| std::env::current_exe().ok())
            .context("cannot resolve the engine binary (use --engine PATH)")?;
        let mut proxies = args.proxies.clone();
        if let Some(path) = &args.proxy_file {
            proxies.extend(read_list_file(path)?);
        }
        if args.proxy_on_block && proxies.is_empty() {
            anyhow::bail!("--proxy-on-block requires --proxy or --proxy-file");
        }
        Ok(Self {
            engine,
            persona: args.persona.clone(),
            js_backend: args.js_backend.clone(),
            extraction: !args.full_compat,
            concurrency: args.concurrency,
            per_host: args.per_host,
            delay: Duration::from_millis(args.delay_ms),
            timeout: Duration::from_millis(args.timeout_ms),
            retries: args.retries,
            retry_base: Duration::from_millis(args.retry_base_ms),
            retry_max: Duration::from_millis(args.retry_max_ms),
            proxies,
            proxy_on_block: args.proxy_on_block,
            session_dir: args.session_dir.clone(),
            port_base: args.port_base,
            max_text_chars: args.max_text_chars,
            metrics_file: args.metrics_file.clone(),
            proxy_cursor: AtomicUsize::new(0),
        })
    }

    /// Proxy for one attempt. Round-robin in the default mode; direct on the
    /// first attempt and rotated in only after a block with `--proxy-on-block`.
    fn pick_proxy(&self, attempt_no: usize) -> Option<String> {
        if self.proxies.is_empty() {
            return None;
        }
        if self.proxy_on_block && attempt_no == 0 {
            return None;
        }
        let i = self.proxy_cursor.fetch_add(1, Ordering::Relaxed) % self.proxies.len();
        Some(self.proxies[i].clone())
    }
}

/// One scrape target.
#[derive(Clone, Debug)]
struct Job {
    url: String,
    host: String,
}

/// A finished URL as emitted on stdout.
struct ScrapeResult {
    url: String,
    final_url: String,
    status: u16,
    blocked: bool,
    reason: Option<String>,
    text: String,
    text_len: usize,
    payload_text: bool,
    json: Option<Value>,
    t_first_text_ms: f64,
    elapsed_ms: f64,
    engine: String,
    engine_reason: String,
    error: Option<String>,
    attempts: usize,
    proxy: Option<String>,
    proxy_rotations: usize,
    rss_hwm_kb: u64,
}

impl ScrapeResult {
    fn to_json(&self) -> Value {
        json!({
            "url": self.url,
            "final_url": self.final_url,
            "status": self.status,
            "blocked": self.blocked,
            "reason": self.reason,
            "text": self.text,
            "text_len": self.text_len,
            "payload_text": self.payload_text,
            "json": self.json,
            "t_first_text_ms": round3(self.t_first_text_ms),
            "elapsed_ms": round3(self.elapsed_ms),
            "engine": self.engine,
            "engine_reason": self.engine_reason,
            "error": self.error,
            "attempts": self.attempts,
            "proxy": self.proxy,
        })
    }

    fn compact(&self) -> Value {
        json!({
            "url": self.url,
            "final_url": self.final_url,
            "status": self.status,
            "blocked": self.blocked,
            "reason": self.reason,
            "text_len": self.text_len,
            "text_bytes": self.text.len(),
            "payload_text": self.payload_text,
            "t_first_text_ms": round3(self.t_first_text_ms),
            "elapsed_ms": round3(self.elapsed_ms),
            "engine": self.engine,
            "error": self.error,
            "attempts": self.attempts,
            "proxy": self.proxy,
        })
    }
}

fn round3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}

/// Entry point called from `main` before tracing/engine boot.
pub fn run(args: ScrapeArgs) -> Result<()> {
    let cfg = match Config::from_args(&args) {
        Ok(c) => Arc::new(c),
        Err(e) => {
            eprintln!("kyvelix scrape: {e}");
            std::process::exit(EXIT_USAGE);
        }
    };
    let mut raw_urls = args.urls.clone();
    if let Some(path) = &args.urls_file {
        raw_urls.extend(read_list_file(path)?);
    }
    let mut jobs: Vec<Job> = Vec::new();
    for raw in raw_urls {
        let Some(url) = normalize_url(&raw) else {
            continue;
        };
        let host = host_of(&url);
        jobs.push(Job { url, host });
    }
    if jobs.is_empty() {
        eprintln!("kyvelix scrape: no URLs given (positional or --urls-file)");
        std::process::exit(EXIT_USAGE);
    }

    if args.reset_session {
        if let Some(dir) = &cfg.session_dir {
            // KYVELIX-WKA42: the whole per-host tree goes — cookies,
            // sessionStorage, and the durable `stor` root (localStorage +
            // IndexedDB). A reset run therefore starts from a clean profile.
            if let Err(e) = std::fs::remove_dir_all(dir) {
                if e.kind() != std::io::ErrorKind::NotFound {
                    eprintln!(
                        "kyvelix scrape: --reset-session could not clear {}: {e}",
                        dir.display()
                    );
                }
            }
        }
    }

    let started = Instant::now();
    let workers = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .min(cfg.concurrency + 2)
        .max(2);
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(workers)
        .enable_all()
        .build()
        .context("building the scrape runtime")?;
    let (results, rotations) = rt.block_on(drive(Arc::clone(&cfg), jobs));

    let wall_ms = started.elapsed().as_secs_f64() * 1000.0;
    let summary = summarize(&results, rotations, wall_ms);
    println!("{summary}");
    let _ = std::io::stdout().flush();

    if let Some(path) = &cfg.metrics_file {
        let doc = json!({
            "summary": summary,
            "results": results.iter().map(ScrapeResult::compact).collect::<Vec<_>>(),
        });
        if let Err(e) = std::fs::write(path, serde_json::to_vec_pretty(&doc)?) {
            eprintln!(
                "kyvelix scrape: writing --metrics-file {}: {e}",
                path.display()
            );
        }
    }

    let errors = results.iter().filter(|r| r.error.is_some()).count();
    let blocked = results
        .iter()
        .filter(|r| r.blocked && r.error.is_none())
        .count();
    let code = if errors > 0 {
        EXIT_ERROR
    } else if blocked > 0 {
        EXIT_BLOCKED
    } else {
        EXIT_OK
    };
    std::process::exit(code);
}

/// Round-robin scheduler. Hosts are serviced in a rotating order, so a host
/// with a long queue cannot starve the others; a host is eligible only when
/// its own in-flight count is below `--per-host` and its `--delay-ms` window
/// has elapsed.
struct Sched {
    hosts: Vec<String>,
    queues: Vec<VecDeque<usize>>,
    host_inflight: Vec<usize>,
    host_last: Vec<Option<Instant>>,
    next_host: usize,
    inflight: usize,
    pending: usize,
}

impl Sched {
    fn new(jobs: &[Job]) -> Self {
        let mut index: BTreeMap<String, usize> = BTreeMap::new();
        let mut hosts = Vec::new();
        let mut queues: Vec<VecDeque<usize>> = Vec::new();
        for (i, job) in jobs.iter().enumerate() {
            let h = *index.entry(job.host.clone()).or_insert_with(|| {
                hosts.push(job.host.clone());
                queues.push(VecDeque::new());
                hosts.len() - 1
            });
            queues[h].push_back(i);
        }
        let pending = jobs.len();
        Self {
            host_inflight: vec![0; hosts.len()],
            host_last: vec![None; hosts.len()],
            hosts,
            queues,
            next_host: 0,
            inflight: 0,
            pending,
        }
    }

    /// Launch every eligible job. `tx` is cloned per task.
    fn launch_ready(
        &mut self,
        cfg: &Arc<Config>,
        jobs: &[Job],
        tx: &tokio::sync::mpsc::UnboundedSender<JobDone>,
    ) {
        let n = self.hosts.len();
        if n == 0 {
            return;
        }
        loop {
            if self.inflight >= cfg.concurrency {
                return;
            }
            let base = self.next_host;
            let mut launched = false;
            for k in 0..n {
                let h = (base + k) % n;
                if self.queues[h].is_empty() || self.host_inflight[h] >= cfg.per_host {
                    continue;
                }
                if let Some(last) = self.host_last[h] {
                    if last.elapsed() < cfg.delay {
                        continue;
                    }
                }
                let Some(idx) = self.queues[h].pop_front() else {
                    continue;
                };
                self.host_inflight[h] += 1;
                self.host_last[h] = Some(Instant::now());
                self.inflight += 1;
                self.pending = self.pending.saturating_sub(1);
                self.next_host = (h + 1) % n;
                let job = jobs[idx].clone();
                let cfg = Arc::clone(cfg);
                let tx = tx.clone();
                let host = self.hosts[h].clone();
                tokio::spawn(async move {
                    let result = scrape_one(&cfg, &job).await;
                    let _ = tx.send(JobDone { host, result });
                });
                launched = true;
                break;
            }
            if !launched {
                return;
            }
        }
    }
}

struct JobDone {
    host: String,
    result: ScrapeResult,
}

/// Drive every job and stream one JSON line per finished URL.
async fn drive(cfg: Arc<Config>, jobs: Vec<Job>) -> (Vec<ScrapeResult>, usize) {
    let mut sched = Sched::new(&jobs);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<JobDone>();
    let mut results: Vec<ScrapeResult> = Vec::with_capacity(jobs.len());
    let mut rotations = 0usize;
    loop {
        sched.launch_ready(&cfg, &jobs, &tx);
        if sched.pending == 0 && sched.inflight == 0 {
            break;
        }
        // Bounded wait: a completion wakes us immediately; otherwise the tick
        // re-runs eligibility (per-host delay windows).
        match tokio::time::timeout(Duration::from_millis(10), rx.recv()).await {
            Ok(Some(done)) => {
                sched.inflight = sched.inflight.saturating_sub(1);
                if let Some(h) = sched.hosts.iter().position(|x| *x == done.host) {
                    sched.host_inflight[h] = sched.host_inflight[h].saturating_sub(1);
                }
                rotations += done.result.proxy_rotations;
                println!("{}", done.result.to_json());
                let _ = std::io::stdout().flush();
                results.push(done.result);
            }
            // Every task dropped its sender (a panicked task cannot make
            // progress for us); stop instead of spinning.
            Ok(None) => break,
            // Tick: re-run eligibility (per-host delay windows).
            Err(_) => {}
        }
    }
    (results, rotations)
}

/// A transport/protocol failure for one attempt.
struct AttemptError {
    message: String,
    retryable: bool,
}

impl AttemptError {
    fn transport(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            retryable: true,
        }
    }
}

/// A successful page capture for one attempt.
struct PageCapture {
    final_url: String,
    status: u16,
    blocked: bool,
    reason: Option<String>,
    text: String,
    payload_text: bool,
    json: Option<Value>,
    t_first_text_ms: f64,
    engine: String,
    engine_reason: String,
    /// `Retry-After` from the document response, when the engine exposed it.
    retry_after_ms: Option<u64>,
}

/// Scrape one URL with bounded retries.
async fn scrape_one(cfg: &Arc<Config>, job: &Job) -> ScrapeResult {
    let started = Instant::now();
    let mut attempt_no = 0usize;
    let mut proxy_rotations = 0usize;
    let mut peak_rss_kb = 0u64;

    // The loop yields the last attempt's outcome, so every value used below is
    // defined on all paths (no dead initialisers, no "assigned never read").
    let (last_capture, last_error, used_proxy): (
        Option<PageCapture>,
        Option<String>,
        Option<String>,
    ) = loop {
        let proxy = cfg.pick_proxy(attempt_no);
        if attempt_no > 0 && proxy.is_some() {
            proxy_rotations += 1;
        }
        let used = proxy.clone();
        let profile_dir = cfg
            .session_dir
            .as_ref()
            .map(|dir| session::host_root(dir, &job.host));
        let storage_dir = cfg
            .session_dir
            .as_ref()
            .map(|dir| session::storage_dir(dir, &job.host));
        let launch = engine::Launch {
            bin: cfg.engine.clone(),
            port: engine::pick_port(cfg.port_base),
            persona: cfg.persona.clone(),
            js_backend: cfg.js_backend.clone(),
            profile_dir,
            storage_dir,
            proxy,
            extraction: cfg.extraction,
        };
        match attempt(cfg, job, &launch).await {
            Ok((capture, hwm_kb)) => {
                peak_rss_kb = peak_rss_kb.max(hwm_kb);
                match retry_after_capture(cfg, &capture, attempt_no) {
                    Some(wait) => {
                        sleep_backoff(cfg, job, attempt_no, wait).await;
                        attempt_no += 1;
                    }
                    None => break (Some(capture), None, used),
                }
            }
            Err(err) => {
                if !err.retryable || attempt_no >= cfg.retries {
                    break (None, Some(err.message), used);
                }
                sleep_backoff(cfg, job, attempt_no, None).await;
                attempt_no += 1;
            }
        }
    };

    let attempts = attempt_no + 1;
    match last_capture {
        Some(mut cap) => {
            if cfg.max_text_chars > 0 && cap.text.chars().count() > cfg.max_text_chars {
                cap.text = cap.text.chars().take(cfg.max_text_chars).collect();
            }
            ScrapeResult {
                url: job.url.clone(),
                final_url: cap.final_url,
                status: cap.status,
                blocked: cap.blocked,
                reason: cap.reason,
                text_len: cap.text.chars().count(),
                text: cap.text,
                payload_text: cap.payload_text,
                json: cap.json,
                t_first_text_ms: cap.t_first_text_ms,
                elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
                engine: cap.engine,
                engine_reason: cap.engine_reason,
                error: None,
                attempts,
                proxy: used_proxy,
                proxy_rotations,
                rss_hwm_kb: peak_rss_kb,
            }
        }
        None => ScrapeResult {
            url: job.url.clone(),
            final_url: job.url.clone(),
            status: 0,
            blocked: false,
            reason: None,
            text: String::new(),
            text_len: 0,
            payload_text: false,
            json: None,
            t_first_text_ms: 0.0,
            elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
            engine: "unknown".to_string(),
            engine_reason: "no capture".to_string(),
            error: last_error.or_else(|| Some("scrape failed".to_string())),
            attempts,
            proxy: used_proxy,
            proxy_rotations,
            rss_hwm_kb: peak_rss_kb,
        },
    }
}

/// Retry decision for a capture that succeeded (possibly with a block).
/// Returns `Some(retry_after_ms)` when another attempt should run.
fn retry_after_capture(cfg: &Config, cap: &PageCapture, attempt_no: usize) -> Option<Option<u64>> {
    if attempt_no >= cfg.retries {
        return None;
    }
    if matches!(cap.status, 429 | 500..=599) {
        return Some(cap.retry_after_ms);
    }
    if cap.blocked && cfg.proxy_on_block && !cfg.proxies.is_empty() {
        return Some(cap.retry_after_ms);
    }
    None
}

async fn sleep_backoff(cfg: &Config, job: &Job, attempt_no: usize, retry_after: Option<u64>) {
    let exp = (cfg.retry_base.as_millis() as u64).saturating_mul(1u64 << attempt_no.min(8));
    let jitter = (fnv1a(job.url.as_bytes()) % 100) as u64;
    let mut ms = exp
        .saturating_add(jitter)
        .min(cfg.retry_max.as_millis() as u64);
    if let Some(after) = retry_after {
        ms = ms.max(after.min(60_000));
    }
    tokio::time::sleep(Duration::from_millis(ms)).await;
}

/// One engine process, one target, one URL.
async fn attempt(
    cfg: &Config,
    job: &Job,
    launch: &engine::Launch,
) -> Result<(PageCapture, u64), AttemptError> {
    let launch = launch.clone();
    let proc = tokio::task::spawn_blocking(move || engine::spawn(&launch))
        .await
        .map_err(|e| AttemptError::transport(format!("engine spawn task failed: {e}")))?
        .map_err(|e| AttemptError::transport(format!("engine spawn failed: {e:#}")))?;

    let ws_url = proc.ws_url.clone();
    let boot_engine = Arc::clone(&proc.boot_engine);
    let body = capture(cfg, job, &ws_url, &boot_engine);
    let outcome = tokio::time::timeout(cfg.timeout + Duration::from_secs(5), body).await;
    let hwm = engine::vm_hwm_kb(proc.pid).unwrap_or(0);
    match outcome {
        Ok(r) => r.map(|cap| (cap, hwm)),
        Err(_) => Err(AttemptError::transport(format!(
            "attempt exceeded {} ms",
            (cfg.timeout + Duration::from_secs(5)).as_millis()
        ))),
    }
}

async fn capture(
    cfg: &Config,
    job: &Job,
    ws_url: &str,
    boot_engine: &Arc<std::sync::Mutex<Option<String>>>,
) -> Result<PageCapture, AttemptError> {
    let mut cdp = cdp::CdpClient::connect(ws_url)
        .await
        .map_err(|e| AttemptError::transport(format!("CDP connect: {e:#}")))?;
    cdp.set_timeouts(cfg.timeout, cfg.timeout + Duration::from_secs(2));

    for method in ["Runtime.enable", "Page.enable", "Network.enable"] {
        let _ = cdp.call(method, json!({}), None).await;
    }

    // Session restore happens before the first request so the cookies apply
    // to the navigation itself.
    if let Some(dir) = &cfg.session_dir {
        if let Some(cookies) = session::load_cookies(dir, &job.host) {
            let _ = cdp
                .call("Network.setCookies", json!({ "cookies": cookies }), None)
                .await;
        }
    }

    let target = cdp
        .call("Target.createTarget", json!({ "url": "about:blank" }), None)
        .await
        .map_err(|e| AttemptError::transport(format!("Target.createTarget: {e:#}")))?
        .get("targetId")
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| AttemptError::transport("Target.createTarget returned no targetId"))?;
    let session_id = cdp
        .call(
            "Target.attachToTarget",
            json!({ "targetId": target, "flatten": true }),
            None,
        )
        .await
        .map_err(|e| AttemptError::transport(format!("Target.attachToTarget: {e:#}")))?
        .get("sessionId")
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| AttemptError::transport("Target.attachToTarget returned no sessionId"))?;
    let sid = session_id.as_str();
    for method in ["Runtime.enable", "Page.enable", "Network.enable"] {
        let _ = cdp.call(method, json!({}), Some(sid)).await;
    }

    // KYVELIX-WKA42: sessionStorage restore, before the navigation so the page
    // sees the previous run's items during its very first script. `DOMStorage`
    // with `isLocalStorage: false` addresses the SAME per-target session store
    // (`stor::SessionStorage`, keyed by the stable `target_owner_id` hash) that
    // the prelude's `sessionStorage` host fn reads, so nothing is injected into
    // the page and no pre-document hook is needed.
    let job_origin = origin_of(&job.url);
    if let (Some(dir), Some(origin)) = (&cfg.session_dir, job_origin.as_ref()) {
        let saved = session::load_session_storage(dir, &job.host);
        if let Some(entries) = saved.get(&origin.serialize()) {
            for (key, value) in entries {
                let _ = cdp
                    .call(
                        "DOMStorage.setDOMStorageItem",
                        json!({
                            "storageId": { "securityOrigin": origin.serialize(), "isLocalStorage": false },
                            "key": key,
                            "value": value,
                        }),
                        Some(sid),
                    )
                    .await;
            }
        }
    }

    let nav_start = Instant::now();
    let nav = cdp
        .call_collecting(
            "Page.navigate",
            json!({ "url": job.url }),
            Some(sid),
            cfg.timeout,
            Duration::from_millis(150),
            NAV_DOCUMENT_WAIT,
            &["Page.loadEventFired"],
        )
        .await
        .map_err(|e| AttemptError::transport(format!("Page.navigate: {e:#}")))?;
    if let Some(err) = nav.response.get("errorText").and_then(Value::as_str) {
        if !err.is_empty() {
            return Err(AttemptError::transport(format!("navigation failed: {err}")));
        }
    }
    let (nav_status, nav_retry_after) = cdp::document_status(&nav.events);

    // Readiness: `Kyvelix.ready` answers from the Rust arena (no JS
    // materialization) and reports `textfirst` for a tier-0 skip, which is
    // ready by construction.
    let mut textfirst_skipped = false;
    let mut first_text_ms = 0.0f64;
    let mut consecutive_errors = 0u32;
    loop {
        match cdp.call("Kyvelix.ready", json!({}), Some(sid)).await {
            Ok(v) => {
                consecutive_errors = 0;
                if v.get("ready").and_then(Value::as_bool).unwrap_or(false) {
                    textfirst_skipped =
                        v.get("textfirst").and_then(Value::as_bool).unwrap_or(false);
                    let text = v.get("text").and_then(Value::as_str).unwrap_or("");
                    if first_text_ms == 0.0 && !text.is_empty() {
                        first_text_ms = nav_start.elapsed().as_secs_f64() * 1000.0;
                    }
                    break;
                }
            }
            Err(_) => {
                consecutive_errors += 1;
                if consecutive_errors >= 3 {
                    break;
                }
            }
        }
        if nav_start.elapsed() >= cfg.timeout {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    if let Ok(stats) = cdp
        .call("Kyvelix.textFirstStats", json!({}), Some(sid))
        .await
    {
        if let Some(t) = stats.get("t_first_text_ms").and_then(Value::as_f64) {
            if t > 0.0 {
                first_text_ms = t;
            }
        }
        if stats
            .get("skipped")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            textfirst_skipped = true;
        }
    }

    // Post-timing block/status probe. Skipped for a tier-0 document: by
    // construction it had sufficient server-rendered text, and a JS probe
    // would materialize a DOM the whole point of tier-0 is to avoid.
    let facts = if textfirst_skipped {
        None
    } else {
        block::probe(&mut cdp, sid).await
    };

    // KYVELIX-WKA42: IndexedDB bridge. `--session-dir` runs install an
    // IndexedDB-shaped API seeded from the host's durable `stor` IDB store and
    // fire `kyvelix-idb-ready`; writes are flushed back into the store after
    // the run. (The engine's own page-JS `indexedDB` is a cdp-owned presence
    // stub, and the CDP `IndexedDB.*` domain is read-only — see
    // [`session::idb_shim_js`].) A page that writes IndexedDB in response to
    // the event gets a short, bounded settle so its records reach the store
    // *and* its own read-back can appear in the extracted text.
    if let (Some(dir), Some(origin)) = (&cfg.session_dir, job_origin.as_ref()) {
        let (seed, restored) = session::idb_seed(dir, &job.host, origin);
        let js = session::idb_shim_js(&seed);
        let installed = cdp
            .call(
                "Runtime.evaluate",
                json!({ "expression": js, "returnByValue": true }),
                Some(sid),
            )
            .await
            .ok()
            .and_then(|v| v.get("result").and_then(|r| r.get("value")).and_then(Value::as_bool))
            .unwrap_or(false);
        if installed {
            // The bridge is asynchronous by design (IDB request objects fire
            // on a timer). Each `Runtime.evaluate` pumps the page's timer/job
            // queue, so poll a few times: the page's open → get → put chain
            // needs one pump per step, and its own read-back needs the same
            // pumps *before* extraction reads the DOM.
            let mut writes: Vec<Value> = Vec::new();
            for _ in 0..8 {
                tokio::time::sleep(IDB_SETTLE).await;
                let read = cdp
                    .call(
                        "Runtime.evaluate",
                        json!({
                            "expression": "JSON.stringify(globalThis.__kyvelix_idb_writes__||[])",
                            "returnByValue": true,
                        }),
                        Some(sid),
                    )
                    .await
                    .ok()
                    .and_then(|v| {
                        v.get("result")
                            .and_then(|r| r.get("value"))
                            .and_then(Value::as_str)
                            .and_then(|s| serde_json::from_str::<Vec<Value>>(s).ok())
                    })
                    .unwrap_or_default();
                if !read.is_empty() {
                    writes = read;
                    break;
                }
            }
            let persisted = session::flush_idb_writes(dir, &job.host, origin, &writes);
            let durable = session::idb_record_count(dir, &job.host, origin);
            eprintln!(
                "[session] host={} origin={} idb restored={} persisted={} durable={}",
                job.host,
                origin.serialize(),
                restored,
                persisted,
                durable
            );
        }
    }

    let mut extract_error: Option<String> = None;
    let extract = match cdp
        .call("Kyvelix.extract", json!({ "ssr_json": true }), Some(sid))
        .await
    {
        Ok(v) => v,
        Err(e) => {
            extract_error = Some(format!("{e:#}"));
            Value::Null
        }
    };

    let mut text = extract
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let mut title = extract
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let final_url = extract
        .get("metadata")
        .and_then(|m| m.get("url"))
        .and_then(Value::as_str)
        .filter(|u| !u.is_empty())
        .unwrap_or(job.url.as_str())
        .to_string();
    let json_member = extract.get("json").filter(|v| !v.is_null()).cloned();
    let payload_text = extract
        .get("payload_text")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || json_member
            .as_ref()
            .and_then(|j| j.get("text"))
            .and_then(Value::as_str)
            .map(|t| !t.is_empty())
            .unwrap_or(false);

    if text.is_empty() && extract_error.is_some() {
        // Last-resort JS text read (the engine's native extraction failed).
        if let Ok(r) = cdp
            .call(
                "Runtime.evaluate",
                json!({
                    "expression": "(document.body?document.body.innerText:'')",
                    "returnByValue": true,
                }),
                Some(sid),
            )
            .await
        {
            text = r
                .get("result")
                .and_then(|x| x.get("value"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if text.is_empty() {
                return Err(AttemptError::transport(format!(
                    "extraction failed: {}",
                    extract_error.unwrap_or_default()
                )));
            }
        } else {
            return Err(AttemptError::transport(format!(
                "extraction failed: {}",
                extract_error.unwrap_or_default()
            )));
        }
    }

    if title.is_empty() {
        if let Some(f) = &facts {
            title = f.title.clone();
        }
    }
    // The JS probe's status wins when it answered (it reads the same timing
    // entry); the navigation burst's `Network.responseReceived` covers the
    // tier-0 path, where no JS probe runs.
    let status = facts
        .as_ref()
        .map(|f| f.status)
        .filter(|s| *s != 0)
        .unwrap_or(nav_status);
    // A transport failure (DNS/TLS/connect) can surface as a *successful*
    // CDP navigate over the initial about:blank document, with no
    // `errorText`. Reporting that as an empty successful scrape would hide a
    // dead URL from the operator (and from the retry policy), so an empty
    // capture with no status and no final document is a retryable error.
    if text.is_empty()
        && title.is_empty()
        && (status == 0 || final_url.is_empty() || final_url.starts_with("about:"))
    {
        return Err(AttemptError::transport(format!(
            "no document captured (final_url={final_url})"
        )));
    }
    let (blocked, reason) = block::classify(facts.as_ref(), &title, &text, status);

    if let Some(dir) = &cfg.session_dir {
        if let Ok(v) = cdp.call("Network.getAllCookies", json!({}), None).await {
            if let Some(arr) = v.get("cookies").and_then(Value::as_array) {
                session::save_cookies(dir, &job.host, arr);
            }
        }
        // KYVELIX-WKA42: capture the tab's sessionStorage for the *final*
        // origin (a redirect lands the items on the destination origin). The
        // engine's stor store is the same one the page wrote through.
        let final_origin = origin_of(&final_url).or(job_origin.clone());
        if let Some(origin) = final_origin {
            if let Ok(v) = cdp
                .call(
                    "DOMStorage.getDOMStorageItems",
                    json!({
                        "storageId": { "securityOrigin": origin.serialize(), "isLocalStorage": false }
                    }),
                    Some(sid),
                )
                .await
            {
                let mut entries = std::collections::BTreeMap::new();
                let none: Vec<Value> = Vec::new();
                for item in v.get("entries").and_then(Value::as_array).unwrap_or(&none) {
                    let key = item.get("key").and_then(Value::as_str).unwrap_or("");
                    let value = item.get("value").and_then(Value::as_str).unwrap_or("");
                    if !key.is_empty() {
                        entries.insert(key.to_string(), value.to_string());
                    }
                }
                session::save_session_storage_origin(
                    dir,
                    &job.host,
                    &origin.serialize(),
                    &entries,
                );
            }
        }
    }

    let engine_name = boot_engine
        .lock()
        .ok()
        .and_then(|g| g.as_ref().cloned())
        .unwrap_or_else(|| "unknown".to_string());
    let engine_reason = if textfirst_skipped {
        "tier-0 text-first (no JS executed)".to_string()
    } else if cfg.js_backend == "auto" {
        "auto-selected".to_string()
    } else {
        format!("forced by --js-backend {}", cfg.js_backend)
    };

    Ok(PageCapture {
        final_url,
        status,
        blocked,
        reason,
        text,
        payload_text,
        json: json_member,
        t_first_text_ms: first_text_ms,
        engine: engine_name,
        engine_reason,
        retry_after_ms: nav_retry_after,
    })
}

/// Final summary line.
fn summarize(results: &[ScrapeResult], rotations: usize, wall_ms: f64) -> Value {
    let mut by_status: BTreeMap<String, usize> = BTreeMap::new();
    let mut by_block_class: BTreeMap<String, usize> = BTreeMap::new();
    let mut t_first: Vec<f64> = Vec::new();
    let mut text_bytes = 0usize;
    let mut retries = 0usize;
    let mut errors = 0usize;
    let mut blocked = 0usize;
    let mut peak_rss_kb = 0u64;
    for r in results {
        *by_status.entry(r.status.to_string()).or_insert(0) += 1;
        if let Some(reason) = &r.reason {
            let class = reason.split(':').next().unwrap_or(reason.as_str());
            *by_block_class.entry(class.to_string()).or_insert(0) += 1;
        }
        if r.error.is_some() {
            errors += 1;
        }
        if r.blocked && r.error.is_none() {
            blocked += 1;
        }
        if r.error.is_none() && r.t_first_text_ms > 0.0 {
            t_first.push(r.t_first_text_ms);
        }
        text_bytes += r.text.len();
        retries += r.attempts.saturating_sub(1);
        peak_rss_kb = peak_rss_kb.max(r.rss_hwm_kb);
    }
    let self_hwm = session::self_vm_hwm_kb().unwrap_or(0);
    peak_rss_kb = peak_rss_kb.max(self_hwm);
    json!({
        "summary": true,
        "urls": results.len(),
        "ok": results.len().saturating_sub(errors).saturating_sub(blocked),
        "errors": errors,
        "blocked": blocked,
        "by_status": by_status,
        "by_block_class": by_block_class,
        "text_bytes": text_bytes,
        "p50_t_first_text_ms": round3(percentile(&t_first, 50.0)),
        "p95_t_first_text_ms": round3(percentile(&t_first, 95.0)),
        "retries": retries,
        "proxy_rotations": rotations,
        "peak_rss_mb": round3(peak_rss_kb as f64 / 1024.0),
        "elapsed_ms": round3(wall_ms),
    })
}

/// Nearest-rank percentile over the successful samples (0.0 when empty).
fn percentile(values: &[f64], p: f64) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let rank = ((p / 100.0) * sorted.len() as f64).ceil() as usize;
    let idx = rank.saturating_sub(1).min(sorted.len() - 1);
    sorted[idx]
}

fn normalize_url(raw: &str) -> Option<String> {
    let s = raw.trim();
    if s.is_empty() || s.starts_with('#') {
        return None;
    }
    if s.contains("://") {
        Some(s.to_string())
    } else {
        Some(format!("https://{s}"))
    }
}

fn host_of(url: &str) -> String {
    url::Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()))
        .unwrap_or_else(|| url.to_string())
}

fn read_list_file(path: &std::path::Path) -> Result<Vec<String>> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    Ok(text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(str::to_string)
        .collect())
}

/// Directory-safe host name for per-host session state.
pub(crate) fn sanitize_component(host: &str) -> String {
    host.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn fnv1a(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in bytes {
        h ^= *b as u64;
        h = h.wrapping_mul(0x1000_0000_01b3);
    }
    h
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percentile_is_nearest_rank() {
        let v = [10.0, 20.0, 30.0, 40.0];
        assert_eq!(percentile(&v, 50.0), 20.0);
        assert_eq!(percentile(&v, 95.0), 40.0);
        assert_eq!(percentile(&[], 50.0), 0.0);
        assert_eq!(percentile(&[7.0], 99.0), 7.0);
    }

    #[test]
    fn host_grouping_preserves_order_and_buckets() {
        let jobs = vec![
            Job {
                url: "https://a.test/1".into(),
                host: "a.test".into(),
            },
            Job {
                url: "https://b.test/1".into(),
                host: "b.test".into(),
            },
            Job {
                url: "https://a.test/2".into(),
                host: "a.test".into(),
            },
        ];
        let sched = Sched::new(&jobs);
        assert_eq!(
            sched.hosts,
            vec!["a.test".to_string(), "b.test".to_string()]
        );
        assert_eq!(sched.queues[0].len(), 2);
        assert_eq!(sched.queues[1].len(), 1);
        assert_eq!(sched.pending, 3);
    }

    #[test]
    fn normalize_adds_https_and_skips_comments() {
        assert_eq!(
            normalize_url("example.com").as_deref(),
            Some("https://example.com")
        );
        assert_eq!(
            normalize_url(" http://x.test/a ").as_deref(),
            Some("http://x.test/a")
        );
        assert_eq!(normalize_url("# comment"), None);
        assert_eq!(normalize_url("   "), None);
        assert_eq!(host_of("https://Sub.Example.COM/x"), "sub.example.com");
    }

    #[test]
    fn proxy_rotation_is_round_robin_and_proxy_on_block_starts_direct() {
        let base = ScrapeArgs {
            urls: vec![],
            urls_file: None,
            concurrency: 2,
            per_host: 1,
            delay_ms: 0,
            timeout_ms: 1000,
            retries: 1,
            retry_base_ms: 10,
            retry_max_ms: 20,
            proxies: vec!["http://p1:1".into(), "http://p2:2".into()],
            proxy_file: None,
            proxy_on_block: false,
            session_dir: None,
            reset_session: false,
            persona: "chrome131-win11".into(),
            js_backend: "auto".into(),
            engine: None,
            port_base: 9700,
            full_compat: false,
            metrics_file: None,
            max_text_chars: 0,
        };
        let cfg = Config::from_args(&base).unwrap();
        assert_eq!(cfg.pick_proxy(0).as_deref(), Some("http://p1:1"));
        assert_eq!(cfg.pick_proxy(1).as_deref(), Some("http://p2:2"));
        assert_eq!(cfg.pick_proxy(2).as_deref(), Some("http://p1:1"));

        let mut on_block = base.clone();
        on_block.proxy_on_block = true;
        let cfg = Config::from_args(&on_block).unwrap();
        assert_eq!(cfg.pick_proxy(0), None, "first attempt is direct");
        assert!(cfg.pick_proxy(1).is_some());
    }

    #[test]
    fn retry_policy_never_retries_403_404_without_proxy_on_block() {
        let args = ScrapeArgs {
            urls: vec![],
            urls_file: None,
            concurrency: 1,
            per_host: 1,
            delay_ms: 0,
            timeout_ms: 1000,
            retries: 3,
            retry_base_ms: 10,
            retry_max_ms: 20,
            proxies: vec![],
            proxy_file: None,
            proxy_on_block: false,
            session_dir: None,
            reset_session: false,
            persona: "chrome131-win11".into(),
            js_backend: "auto".into(),
            engine: None,
            port_base: 9700,
            full_compat: false,
            metrics_file: None,
            max_text_chars: 0,
        };
        let cfg = Config::from_args(&args).unwrap();
        let cap = |status: u16, blocked: bool| PageCapture {
            final_url: String::new(),
            status,
            blocked,
            reason: if blocked {
                Some(format!("http-status-{status}"))
            } else {
                None
            },
            text: String::new(),
            payload_text: false,
            json: None,
            t_first_text_ms: 0.0,
            engine: "quickjs".into(),
            engine_reason: String::new(),
            retry_after_ms: None,
        };
        assert!(retry_after_capture(&cfg, &cap(429, true), 0).is_some());
        assert!(retry_after_capture(&cfg, &cap(503, true), 0).is_some());
        assert!(retry_after_capture(&cfg, &cap(500, false), 0).is_some());
        assert!(retry_after_capture(&cfg, &cap(403, true), 0).is_none());
        assert!(retry_after_capture(&cfg, &cap(404, false), 0).is_none());
        assert!(retry_after_capture(&cfg, &cap(200, false), 0).is_none());
        // Retries exhausted.
        assert!(retry_after_capture(&cfg, &cap(503, true), 3).is_none());
    }

    #[test]
    fn cli_accepts_scrape_subcommand_and_keeps_server_defaults() {
        use clap::Parser;
        let cli = crate::cli::Cli::parse_from([
            "kyvelix",
            "scrape",
            "https://example.com",
            "--concurrency",
            "2",
            "--proxy",
            "http://p:1",
            "--session-dir",
            "/tmp/s",
        ]);
        let Some(ScrapeCommand::Scrape(args)) = cli.command else {
            panic!("scrape subcommand not parsed");
        };
        assert_eq!(args.urls, vec!["https://example.com".to_string()]);
        assert_eq!(args.concurrency, 2);
        assert_eq!(args.proxies, vec!["http://p:1".to_string()]);
        // The server flags still parse with no subcommand.
        let cli = crate::cli::Cli::parse_from(["kyvelix", "--remote-debugging-port", "9333"]);
        assert!(cli.command.is_none());
        assert_eq!(cli.remote_debugging_port, 9333);
    }

    #[test]
    fn every_advertised_persona_and_backend_parses() {
        use clap::Parser;
        for &p in PERSONAS {
            crate::cli::Cli::try_parse_from([
                "kyvelix",
                "scrape",
                "https://x.test",
                "--persona",
                p,
            ])
            .unwrap_or_else(|e| panic!("persona {p} rejected: {e}"));
        }
        for &b in JS_BACKENDS {
            crate::cli::Cli::try_parse_from([
                "kyvelix",
                "scrape",
                "https://x.test",
                "--js-backend",
                b,
            ])
            .unwrap_or_else(|e| panic!("backend {b} rejected: {e}"));
        }
        assert!(crate::cli::Cli::try_parse_from([
            "kyvelix",
            "scrape",
            "https://x.test",
            "--persona",
            "safari17"
        ])
        .is_err());
        let help = <crate::cli::Cli as clap::CommandFactory>::command()
            .render_help()
            .to_string();
        assert!(
            help.contains("scrape"),
            "--help must list the scrape subcommand"
        );
    }

    #[test]
    fn summary_counts_statuses_and_block_classes() {
        let mk = |url: &str,
                  status: u16,
                  blocked: bool,
                  reason: Option<&str>,
                  err: Option<&str>,
                  t: f64,
                  text: &str,
                  attempts: usize| ScrapeResult {
            url: url.into(),
            final_url: url.into(),
            status,
            blocked,
            reason: reason.map(str::to_string),
            text: text.into(),
            text_len: text.chars().count(),
            payload_text: false,
            json: None,
            t_first_text_ms: t,
            elapsed_ms: 1.0,
            engine: "quickjs".into(),
            engine_reason: String::new(),
            error: err.map(str::to_string),
            attempts,
            proxy: None,
            proxy_rotations: 0,
            rss_hwm_kb: 0,
        };
        let results = vec![
            mk("https://a/1", 200, false, None, None, 10.0, "abcd", 1),
            mk("https://a/2", 200, false, None, None, 20.0, "ab", 2),
            mk(
                "https://a/3",
                403,
                true,
                Some("http-status-403"),
                None,
                0.0,
                "",
                1,
            ),
            mk("https://a/4", 0, false, None, Some("boom"), 0.0, "", 3),
        ];
        let s = summarize(&results, 2, 12.5);
        assert_eq!(s["urls"], 4);
        assert_eq!(s["ok"], 2);
        assert_eq!(s["blocked"], 1);
        assert_eq!(s["errors"], 1);
        assert_eq!(s["text_bytes"], 6);
        assert_eq!(s["retries"], 3);
        assert_eq!(s["proxy_rotations"], 2);
        assert_eq!(s["by_status"]["200"], 2);
        assert_eq!(s["by_block_class"]["http-status-403"], 1);
        assert_eq!(s["p50_t_first_text_ms"], 10.0);
    }
}
