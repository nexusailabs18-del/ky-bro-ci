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
//! KYVELIX-WKA65 adds **crawling** on top of that surface (`--depth`,
//! `--follow`, `--max-pages`, `--max-frontier`, `--dedupe`, `--allow-host`,
//! `--deny-host`, `--same-path-prefix`, `--follow-selector`): the anchors of a
//! successfully scraped, unblocked page are admitted into the *same*
//! host-bucketed scheduler, so politeness covers discovered URLs too. The
//! crawl rules themselves live in [`crawl`] (pure, unit-tested); this module
//! only wires them to the scheduler. At the default `--depth 0` nothing in the
//! crawl path runs and the JSONL is byte-identical to WKA39/WKA42.
//!
//! Ownership: this file lives in the `kyvelix` bin crate only. It calls the
//! engine, never modifies it (cdp/jsrt/net/… are owned by other waves).
//!
//! KYVELIX-WKA139 (**WKA133 GAP B**) forwards the engine's stop record to the
//! operator: every page record now carries `stop_reason` (the stable enum
//! `plateau|deadline|ready|marker|thin|unknown`), `engine_stop_reason`,
//! `partial`, `stop_text_len`, `live_chars`, `frozen_chars` and `text_source`,
//! sourced from the `Kyvelix.extract` reply with `Kyvelix.ready` as the
//! fallback, and the summary gains `by_stop_reason` + `partial_records`. Those
//! keys are **additive and always present** (an older engine that carries no
//! stop yields `stop_reason:"unknown"` + `partial:null`), so the earlier
//! "byte-identical to WKA39/WKA42" notes below mean "identical apart from the
//! WKA139 stop fields". The record's `partial` uses the **extract** semantics —
//! see [`StopRecord`] — never `Kyvelix.ready`'s `partial || skipped`.

pub mod block;
pub mod cdp;
pub mod crawl;
pub mod engine;
pub mod session;
pub mod solver;
pub mod waf;

use std::collections::{BTreeMap, BTreeSet, BinaryHeap, HashMap, VecDeque};
use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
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

/// KYVELIX-WKA111 P0-4: default visible-character floor for a page to count
/// as `usable` (the same 200-char default as the engine's tier-0 sufficiency
/// gate, so the CLI's accounting agrees with the scraper's own definition of
/// "enough text"). Override with `--usable-min-chars`.
pub const DEFAULT_USABLE_MIN_CHARS: usize = 200;

/// KYVELIX-WKA111 P0-3: poll interval of the bounded thin-page settle. Each
/// poll is one `Runtime.evaluate`, which is also what pumps the page's timer
/// and job queues, so a 100 ms or 600 ms `setTimeout` lands inside the budget.
pub const SETTLE_POLL: Duration = Duration::from_millis(40);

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
    ///
    /// KYVELIX-WKA128 P1-16: the per-URL rows are **spooled to a sidecar file
    /// while the run is going** and assembled into this document at the end,
    /// so a metrics file costs disk, not parent memory. The row shape (compact:
    /// no `text`) is unchanged.
    #[arg(long, value_name = "FILE")]
    pub metrics_file: Option<PathBuf>,

    /// KYVELIX-WKA128 P1-16: keep **every** finished `ScrapeResult` (text,
    /// json, link diagnostics) in memory until the summary is printed — the
    /// pre-WKA128 behaviour. Off by default: the driver streams the counters
    /// and drops each payload once it has been printed, so parent RSS no
    /// longer grows with the number of completed URLs. Requires
    /// `--metrics-file` (there is nothing else the retained records feed).
    #[arg(long)]
    pub keep_results: bool,

    /// KYVELIX-WKA128 P1-16: write the **detailed** per-URL record (text,
    /// json, link diagnostics) into `--metrics-file`, spooled incrementally to
    /// disk rather than held in memory. Without it the rows stay compact (no
    /// `text`), exactly as before. Requires `--metrics-file`.
    #[arg(long)]
    pub metrics_detail: bool,

    /// Cap emitted `text` length (0 = no cap).
    #[arg(long, default_value_t = 0, value_name = "N")]
    pub max_text_chars: usize,

    /// KYVELIX-WKA111 P0-3: bounded post-ready settle for **thin/placeholder**
    /// pages only (visible text below `--usable-min-chars` at readiness). The
    /// CLI keeps pumping the page's timer/job queue and stops as soon as the
    /// visible text stops being thin or the budget expires; a page that was
    /// already textual pays nothing (there is no global sleep). `0` disables.
    #[arg(long, default_value_t = 900, value_name = "MS")]
    pub settle_ms: u64,

    /// KYVELIX-WKA111 P0-4: visible-character floor for a page to count as
    /// `usable` in the summary (and for `--settle-ms` to call a page no longer
    /// thin). Below it, a captured document is `empty` (no text at all) or
    /// `incomplete` (some text, not enough to be content).
    #[arg(long, default_value_t = DEFAULT_USABLE_MIN_CHARS, value_name = "N")]
    pub usable_min_chars: usize,

    // ---------------------------------------------------------------------
    // KYVELIX-WKA65 — crawl mode. Every flag below is inert at the default
    // `--depth 0`, which keeps the WKA39/WKA42 output byte-identical.
    // ---------------------------------------------------------------------
    /// Follow links found on successfully scraped, **unblocked** pages:
    /// `same-host` (stay on the seed's host — the default once `--depth` is
    /// set), `all` (any host, but only inside a mandatory `--allow-host`), or
    /// `selector` (stay on-host and only follow anchors matching
    /// `--follow-selector`). The walk is breadth-first and bounded.
    #[arg(long, value_name = "MODE", value_parser = ["same-host", "all", "selector"])]
    pub follow: Option<String>,

    /// Crawl depth: `0` (default) scrapes exactly the URLs given, `1` follows
    /// the links of those pages, `2` also follows theirs, …
    #[arg(long, default_value_t = 0, value_name = "N")]
    pub depth: usize,

    /// Global page budget for the crawl (`0` = unlimited). Admission stops at
    /// the budget and every remaining link is reported as `max-pages`.
    #[arg(long, default_value_t = 0, value_name = "N")]
    pub max_pages: usize,

    /// Cap on queued-but-not-started URLs (the frontier). When it is reached,
    /// further links are reported as `frontier-full` instead of growing the
    /// queue, so a link-heavy site cannot exhaust memory.
    #[arg(long, default_value_t = 4096, value_name = "N")]
    pub max_frontier: usize,

    /// Keep normalised-URL dedupe on (the default). `--no-dedupe` re-visits a
    /// URL once per distinct parent, bounded by `--depth`/`--max-pages`.
    #[arg(long, overrides_with = "no_dedupe")]
    pub dedupe: bool,

    /// Disable normalised-URL dedupe (fragments/query order still resolve).
    #[arg(long = "no-dedupe", overrides_with = "dedupe")]
    pub no_dedupe: bool,

    /// Only follow links on these hosts (glob, repeatable). With
    /// `--follow all` this list is **mandatory**; with `same-host`/`selector`
    /// it can only narrow the lineage host.
    #[arg(long = "allow-host", value_name = "GLOB")]
    pub allow_host: Vec<String>,

    /// Never follow links on these hosts (glob, repeatable; wins over
    /// `--allow-host`).
    #[arg(long = "deny-host", value_name = "GLOB")]
    pub deny_host: Vec<String>,

    /// Only follow links whose path starts with this prefix (e.g. `/docs`).
    #[arg(long, value_name = "PREFIX")]
    pub same_path_prefix: Option<String>,

    /// Simple-CSS selector for `--follow selector` (comma-separated simple
    /// selectors: `a.next, .nav-link, a[rel~=next]`). Descendant combinators
    /// and pseudo-classes are rejected — they need the live DOM, which
    /// extraction mode deliberately does not materialise for a tier-0 page.
    #[arg(long, value_name = "SEL")]
    pub follow_selector: Option<String>,

    /// KYVELIX-WKA111 P0-5: also expand links found on a page whose document
    /// status is an error (4xx/5xx). OFF by default: an error document is not
    /// a page of the site, so a `404` must not seed the crawl with whatever
    /// "not found" template links it happens to carry.
    #[arg(long)]
    pub follow_error_status: bool,

    // ---------------------------------------------------------------------
    // KYVELIX-WKA74 — external challenge-solver integration. Every flag below
    // is OFF by default: with no solver configured the JSONL, the exit codes
    // and the retry policy are byte-identical to WKA39/WKA42/WKA65.
    // ---------------------------------------------------------------------
    /// Delegate a WAF interactive/managed challenge to an external,
    /// FlareSolverr-compatible solver HTTP endpoint (`POST
    /// {"cmd":"request.get","url":…,"maxTimeout":…}` →
    /// `{"status":"ok","solution":{…}}`). The operator runs the solver; none is
    /// bundled or downloaded by the engine.
    #[arg(long, value_name = "URL", conflicts_with = "solver_cmd")]
    pub solver_url: Option<String>,

    /// Delegate a challenge to an external solver program: it is run as
    /// `<program> <url>` and must print one JSON object
    /// (`{"status","html"|"response","cookies","user_agent"}`) on stdout.
    #[arg(long, value_name = "PROGRAM", conflicts_with = "solver_url")]
    pub solver_cmd: Option<String>,

    /// Per-call deadline for the solver (HTTP request or child process).
    #[arg(long, default_value_t = solver::DEFAULT_TIMEOUT_MS, value_name = "MS")]
    pub solver_timeout_ms: u64,

    /// Bound on the post-solve cookie retry. A challenge that does not clear in
    /// a few seconds usually will not clear at all, and the solver's own `html`
    /// is already in hand — so the retry must never stall to the per-URL wall
    /// (WKA82 measured 35 s of pure stall per solved URL before this bound).
    #[arg(
        long,
        default_value_t = solver::DEFAULT_RETRY_TIMEOUT_MS,
        value_name = "MS"
    )]
    pub solver_retry_timeout_ms: u64,

    /// Run-wide cap on solver calls (`0` = configured but never called).
    #[arg(long, default_value_t = solver::DEFAULT_MAX_CALLS, value_name = "N")]
    pub solver_max: usize,

    /// Send the operator's session cookies to the solver. Off by default:
    /// a third-party process never receives the session unless asked.
    #[arg(long)]
    pub solver_send_session: bool,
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
    /// KYVELIX-WKA111 P0-3: bounded settle budget for thin/placeholder pages
    /// (`Duration::ZERO` = never settle).
    settle_budget: Duration,
    /// KYVELIX-WKA111 P0-4: visible-char floor for `usable`.
    usable_min_chars: usize,
    metrics_file: Option<PathBuf>,
    /// KYVELIX-WKA128 P1-16: retain the full per-URL records to the summary.
    keep_results: bool,
    /// KYVELIX-WKA128 P1-16: spool the detailed record per URL.
    metrics_detail: bool,
    /// KYVELIX-WKA65: `Some` only when `--depth >= 1`. When it is `None` the
    /// whole crawl path (link discovery, frontier, extra JSONL fields) is
    /// skipped, so a plain scrape is byte-identical to WKA39/WKA42.
    crawl: Option<crawl::CrawlConfig>,
    /// KYVELIX-WKA74: `Some` only when a solver is configured. `None` (the
    /// default) keeps the solver path — and its JSONL fields — completely off.
    solver: Option<solver::SolverConfig>,
    /// Round-robin cursor shared by every job (proxy rotation per attempt).
    proxy_cursor: AtomicUsize,
    /// KYVELIX-WKA74: solver calls spent so far, shared by every job
    /// (`--solver-max` is a per-run budget, not a per-URL one).
    solver_calls: AtomicUsize,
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
        // KYVELIX-WKA128 P1-16: the retention flags only change what the
        // metrics document carries, so a run that passes one without a metrics
        // file would silently keep (or spool) nothing — fail fast instead.
        if args.keep_results && args.metrics_file.is_none() {
            anyhow::bail!("--keep-results requires --metrics-file");
        }
        if args.metrics_detail && args.metrics_file.is_none() {
            anyhow::bail!("--metrics-detail requires --metrics-file");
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
        // KYVELIX-WKA65: validate the crawl flags. `Ok(None)` at `--depth 0`
        // (the default) keeps the plain scrape untouched. `--max-pages` and
        // friends are inert without a depth, but `--follow` without one is a
        // mistake the operator wants to hear about now, not after a run.
        let crawl = crawl::CrawlOptions {
            follow: args.follow.clone(),
            depth: args.depth,
            max_pages: args.max_pages,
            // `--dedupe` (explicit on) and `--no-dedupe` override each other;
            // the default is on, so only `--no-dedupe` changes the answer.
            dedupe: args.dedupe || !args.no_dedupe,
            max_frontier: args.max_frontier,
            allow: args.allow_host.clone(),
            deny: args.deny_host.clone(),
            path_prefix: args.same_path_prefix.clone(),
            selector: args.follow_selector.clone(),
            follow_error_status: args.follow_error_status,
        }
        .build()?;
        // KYVELIX-WKA74: `Ok(None)` when no solver flag is set — the default
        // path is untouched. Validation here is fail-fast at startup, so a
        // misconfigured solver never surprises an operator mid-run.
        let solver = solver::SolverConfig::from_args(
            args.solver_url.as_deref(),
            args.solver_cmd.as_deref(),
            args.solver_timeout_ms,
            args.solver_retry_timeout_ms,
            args.solver_max,
            args.solver_send_session,
        )?;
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
            settle_budget: Duration::from_millis(args.settle_ms),
            usable_min_chars: args.usable_min_chars,
            metrics_file: args.metrics_file.clone(),
            keep_results: args.keep_results,
            metrics_detail: args.metrics_detail,
            crawl,
            solver,
            proxy_cursor: AtomicUsize::new(0),
            solver_calls: AtomicUsize::new(0),
        })
    }

    /// KYVELIX-WKA74: charge one solver call against the run-wide budget.
    /// `false` when the budget is spent (`--solver-max 0` never calls).
    fn take_solver_call(&self) -> bool {
        let Some(cfg) = self.solver.as_ref() else {
            return false;
        };
        if self.solver_calls.load(Ordering::Relaxed) >= cfg.max_calls {
            return false;
        }
        self.solver_calls.fetch_add(1, Ordering::Relaxed) < cfg.max_calls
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
    /// KYVELIX-WKA65: `0` for a seed (and for every job at `--depth 0`),
    /// `parent.depth + 1` for a discovered link.
    depth: usize,
    /// The parent page's final URL (`None` for a seed).
    parent_url: Option<String>,
    /// The crawl lineage's site host — what `--follow same-host` compares to.
    /// Equal to `host` for a seed.
    site_host: String,
}

impl Job {
    /// A seed job: depth 0, no parent, its own site host.
    fn seed(url: String, host: String) -> Self {
        Self {
            site_host: host.clone(),
            url,
            host,
            depth: 0,
            parent_url: None,
        }
    }
}

/// One discovered-but-not-followed link and why.
struct SkippedLink {
    url: String,
    reason: &'static str,
}

/// KYVELIX-WKA65: the crawl half of one page record. Present only when
/// `--depth >= 1`, so a plain scrape's JSONL is unchanged.
struct CrawlRecord {
    depth: usize,
    parent_url: Option<String>,
    site_host: String,
    links_found: usize,
    /// Admitted to the frontier (exact count; the emitted array is capped).
    followed: Vec<String>,
    /// Refused with a reason (exact count; the emitted array is capped).
    skipped: Vec<SkippedLink>,
}

/// KYVELIX-WKA111 P0-3: what the bounded post-ready settle did for one URL.
#[derive(Clone, Debug, Default)]
struct SettleRecord {
    /// Wall time spent settling.
    ms: f64,
    /// Visible-text changes observed while polling.
    mutations: usize,
    /// `content` (text stopped being thin), `budget` (the budget expired),
    /// `probe-failed` (the page would not answer) or `tier0` (no settle: the
    /// tier-0 text is authoritative by construction).
    reason: &'static str,
}

impl SettleRecord {
    fn to_json(&self) -> Value {
        json!({
            "settle_ms": round3(self.ms),
            "settle_mutations": self.mutations,
            "settle_reason": self.reason,
        })
    }
}

/// KYVELIX-WKA139 (WKA133 GAP B): the **stable** `stop_reason` a record carries
/// — the one value a reviewer can grep across runs, artifacts and engines.
///
/// The engine (WKA126) speaks a finer vocabulary (`tier0`, `quiescence`,
/// `scripts-exhausted`, `incomplete`, `html-input`, …). This enum is the
/// stability contract on top of it; the record's `engine_stop_reason` keeps the
/// raw string, so the mapping is auditable and never lossy.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum StopReason {
    /// The content-counted plateau stop fired (`plateau`).
    Plateau,
    /// The navigation/JS deadline cut the lane (`deadline`).
    Deadline,
    /// The lane finished on its own terms: the tier-0 gate served its pre-JS
    /// text (`tier0`), the document quiesced (`quiescence`), the script list ran
    /// out (`scripts-exhausted`), a solver committed the document
    /// (`html-input`), or the engine simply reported `ready`/`live`.
    Ready,
    /// A marker wait decided the stop (`marker`, `marker-missing`).
    Marker,
    /// The lane was cut before the document settled (`incomplete`, `thin`):
    /// the shipped text may be a fraction of the hydrated page.
    Thin,
    /// No stop reached the CLI — an artifact older than WKA126, or a record
    /// produced without an extract reply. Emitted explicitly (never omitted and
    /// never an empty string) so the field's absence is visible, not silent.
    #[default]
    Unknown,
}

impl StopReason {
    /// Every value, in documentation order (the summary seeds its histogram
    /// with all of them so a reviewer can grep a key that never occurred).
    const ALL: [Self; 6] = [
        Self::Plateau,
        Self::Deadline,
        Self::Ready,
        Self::Marker,
        Self::Thin,
        Self::Unknown,
    ];

    fn as_str(self) -> &'static str {
        match self {
            Self::Plateau => "plateau",
            Self::Deadline => "deadline",
            Self::Ready => "ready",
            Self::Marker => "marker",
            Self::Thin => "thin",
            Self::Unknown => "unknown",
        }
    }

    /// Map the engine's own reason vocabulary (WKA126's `tier0|plateau|deadline|
    /// quiescence|scripts-exhausted|incomplete` plus `html-input`/`live`/
    /// `marker-missing`) onto the stable enum. An unrecognised or missing reason
    /// is [`Self::Unknown`] — the raw string still travels in
    /// `engine_stop_reason`, so nothing is lost.
    fn from_engine(raw: Option<&str>) -> Self {
        let Some(raw) = raw.map(str::trim).filter(|r| !r.is_empty()) else {
            return Self::Unknown;
        };
        match raw.to_ascii_lowercase().as_str() {
            "plateau" | "text-plateau" => Self::Plateau,
            "deadline" | "nav-deadline" | "timeout" => Self::Deadline,
            "ready" | "tier0" | "quiescence" | "quiesced" | "scripts-exhausted" | "live"
            | "html-input" => Self::Ready,
            "marker" | "marker-missing" => Self::Marker,
            "thin" | "incomplete" | "partial" | "truncated" => Self::Thin,
            _ => Self::Unknown,
        }
    }
}

/// KYVELIX-WKA139 (WKA133 GAP B): the stop the engine reported for **the text
/// this record ships**, forwarded from the `Kyvelix.extract` reply (falling back
/// member-wise to `Kyvelix.ready`).
///
/// ## `partial` — the GAP E resolution
///
/// On this record `partial` carries the **extract** semantics: `true` iff the
/// configured JS lane stopped before the document's hydration completed, so the
/// text in `text` may be shorter than the fully settled document. It is **not**
/// the `Kyvelix.ready` flag, which publishes `partial || skipped` and therefore
/// answers `true` for a tier-0 skip. A tier-0 skip ships the frozen pre-JS text
/// as the complete product, so its record is `partial:false` — and the
/// record's `text_source` (`"frozen"`) is what tells a consumer which lane served
/// the text. `None` means "no reply carried the flag" (an older artifact); the
/// key is still emitted, as `null`, so the absence is explicit.
#[derive(Clone, Debug, Default)]
struct StopRecord {
    /// The stable enum (see [`StopReason`]); never empty.
    reason: StopReason,
    /// The engine's own reason verbatim (`tier0`, `quiescence`, …).
    engine_reason: Option<String>,
    /// Extract semantics — see the type doc. `None` when no reply carried it.
    partial: Option<bool>,
    /// Chars of text the extract reply actually served (`stop_chars`) — the
    /// landing length, as opposed to `live_chars`/`frozen_chars`, which are the
    /// two lanes' inputs.
    stop_text_len: Option<u64>,
    live_chars: Option<u64>,
    frozen_chars: Option<u64>,
    /// `frozen` (the tier-0 freeze served the text) or `live`.
    text_source: Option<String>,
}

impl StopRecord {
    /// The stop one reply carries, or `None` when it carries no stop at all —
    /// which is what an artifact older than WKA126 looks like.
    fn from_reply(v: &Value) -> Option<Self> {
        let raw = v.get("stop_reason").and_then(Value::as_str);
        let partial = v.get("partial").and_then(Value::as_bool);
        if raw.is_none() && partial.is_none() {
            return None;
        }
        Some(Self {
            reason: StopReason::from_engine(raw),
            engine_reason: raw
                .map(str::trim)
                .filter(|r| !r.is_empty())
                .map(str::to_string),
            partial,
            stop_text_len: v.get("stop_chars").and_then(Value::as_u64),
            live_chars: v.get("live_chars").and_then(Value::as_u64),
            frozen_chars: v.get("frozen_chars").and_then(Value::as_u64),
            text_source: v
                .get("text_source")
                .and_then(Value::as_str)
                .map(str::to_string),
        })
    }

    /// GAP B: the `Kyvelix.extract` reply is the product path, `Kyvelix.ready` is
    /// the fallback, member by member, so a reply-shape change can never make the
    /// fields silently disappear. Neither carrying a stop is an older artifact
    /// ⇒ [`StopReason::Unknown`] + `partial: null`, both emitted explicitly.
    fn resolve(extract: &Value, ready: Option<&Self>) -> Self {
        let mut rec = Self::from_reply(extract).unwrap_or_default();
        if let Some(r) = ready {
            if rec.engine_reason.is_none() {
                rec.engine_reason = r.engine_reason.clone();
                rec.reason = r.reason;
            }
            rec.partial = rec.partial.or(r.partial);
            rec.stop_text_len = rec.stop_text_len.or(r.stop_text_len);
            rec.live_chars = rec.live_chars.or(r.live_chars);
            rec.frozen_chars = rec.frozen_chars.or(r.frozen_chars);
            rec.text_source = rec.text_source.take().or_else(|| r.text_source.clone());
        }
        rec
    }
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
    /// KYVELIX-WKA111: the block page's prose, capped and CSS-free. Present
    /// only for a blocked record — a block page is never emitted as content.
    block_page_text: Option<String>,
    /// KYVELIX-WKA111: the `Retry-After` the capture carried, used to tell a
    /// `503` overload (`throttled`) from a plain refusal.
    retry_after_ms: Option<u64>,
    /// KYVELIX-WKA111 P0-7: a blocked page's hydration payload was withheld
    /// (quarantined) instead of being exported as content.
    payload_quarantined: bool,
    /// KYVELIX-WKA111 P0-3: the engine's terminal readiness reason
    /// (`tier0`/`deadline`/…), preserved even when the settle later found text.
    ready_reason: Option<String>,
    /// KYVELIX-WKA111 P0-3: the bounded thin-page settle, when one ran.
    settle: Option<SettleRecord>,
    /// KYVELIX-WKA139 (WKA133 GAP B): why the extraction lane stopped, and what
    /// it shipped — forwarded from `Kyvelix.extract` (fallback `Kyvelix.ready`).
    /// Never optional: every record says something (`unknown` when no reply
    /// carried a stop), so no emission path can be stop-less.
    stop: StopRecord,
    /// KYVELIX-WKA163: WHY the engine's visibility pass fetched no stylesheet
    /// for this URL (`tier0-escalate`, `over-cap`, `disabled`, …); `null` when
    /// a fetch ran or the pass was off. Always emitted, so a consumer can tell
    /// "no skip" from "this build does not report skips".
    skip: Option<String>,
    /// KYVELIX-WKA111 P1-22: a session write failed for this URL.
    session_error: Option<String>,
    /// KYVELIX-WKA111 P0-4: the run's `--usable-min-chars` floor (recorded per
    /// URL so the emitted `outcome` is reproducible from the record alone).
    usable_min_chars: usize,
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
    /// KYVELIX-WKA65: raw anchors the page carried (never emitted; the driver
    /// takes them for the frontier and drops them).
    links: Vec<crawl::RawLink>,
    /// KYVELIX-WKA65: crawl bookkeeping, `None` at `--depth 0`.
    crawl: Option<CrawlRecord>,
    /// KYVELIX-WKA74: solver bookkeeping, `None` unless a solver is configured
    /// (so an unsolved run's JSONL is byte-identical to WKA39/WKA42/WKA65).
    solver: Option<solver::Record>,
}

/// KYVELIX-WKA111 P0-4: the honest per-URL outcome. One of `usable`, `empty`,
/// `incomplete`, `http_failure`, `blocked`, `error` — mutually exclusive and
/// total, so the summary can no longer call a blank `200` "ok".
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// A captured document with content: `payload_text`, or at least
    /// `usable_min_chars` visible characters.
    Usable,
    /// A captured document with no text at all and no payload (a legitimately
    /// empty page: an empty search result, a bare `200`). **Not** a block.
    Empty,
    /// A captured document with some text, but below the usable floor — a
    /// placeholder shell ("Loading…"), a 16-char stub, a partial extraction.
    Incomplete,
    /// The document arrived with an error status (4xx/5xx, or a 3xx stub left
    /// as the document): `404`, `500`, … Nothing usable by definition.
    HttpFailure,
    /// The site refused us (see [`block::block_class`]).
    Blocked,
    /// No document at all (transport/timeout/extraction failure).
    Error,
}

impl Outcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Usable => "usable",
            Self::Empty => "empty",
            Self::Incomplete => "incomplete",
            Self::HttpFailure => "http_failure",
            Self::Blocked => "blocked",
            Self::Error => "error",
        }
    }
}

impl ScrapeResult {
    /// KYVELIX-WKA111: the normalized semantic class of this block, `None` for
    /// an unblocked page. See [`block::block_class`] for the mapping.
    fn block_class(&self) -> Option<&'static str> {
        let reason = self.reason.as_deref()?;
        block::block_class(reason, self.status, self.retry_after_ms)
    }

    /// KYVELIX-WKA111 P0-4: this URL's honest outcome.
    fn outcome(&self) -> Outcome {
        if self.error.is_some() {
            return Outcome::Error;
        }
        if self.blocked {
            return Outcome::Blocked;
        }
        if !crawl::status_is_expandable(self.status) {
            // 4xx/5xx/3xx document: the origin answered with an error page.
            return Outcome::HttpFailure;
        }
        if self.payload_text {
            return Outcome::Usable;
        }
        if self.text.trim().is_empty() {
            return Outcome::Empty;
        }
        // A short page whose visible text is *still* a loading phrase — and
        // that the bounded settle could not move (no mutation at all) — is a
        // shell that never resolved: content did not arrive. A short page with
        // real text (a fresh item, a one-line result) is usable.
        if self.text_len < self.usable_min_chars && block::placeholder_text(&self.text) {
            let unresolved = match &self.settle {
                None => true,
                Some(s) => s.mutations == 0 && s.reason != "content",
            };
            if unresolved {
                return Outcome::Incomplete;
            }
        }
        Outcome::Usable
    }

    /// KYVELIX-WKA111 P0-7: **every export path** honours the block
    /// eligibility flag. A blocked record never publishes its hydration
    /// payload, whichever field a consumer reads first.
    fn exported_json(&self) -> Value {
        if self.blocked {
            Value::Null
        } else {
            self.json.clone().unwrap_or(Value::Null)
        }
    }

    /// The payload-text flag as a consumer may rely on it.
    fn exported_payload_text(&self) -> bool {
        if self.blocked {
            false
        } else {
            self.payload_text
        }
    }

    fn to_json(&self) -> Value {
        with_settle(
            with_solver(
                with_crawl(
                    json!({
                        "url": self.url,
                        "final_url": self.final_url,
                        "status": self.status,
                        "blocked": self.blocked,
                        "reason": self.reason,
                        // KYVELIX-WKA111: the contract is `text` == "" for a
                        // blocked page; the prose moves to the diagnostic field.
                        "block_class": self.block_class(),
                        "text_is_block_page": self.blocked,
                        "outcome": self.outcome().as_str(),
                        "text": self.text,
                        "text_len": self.text_len,
                        "block_page_text": self.block_page_text,
                        "payload_text": self.exported_payload_text(),
                        "payload_quarantined": self.payload_quarantined,
                        "json": self.exported_json(),
                        "t_first_text_ms": round3(self.t_first_text_ms),
                        "elapsed_ms": round3(self.elapsed_ms),
                        "engine": self.engine,
                        "engine_reason": self.engine_reason,
                        "ready_reason": self.ready_reason,
                        "error": self.error,
                        "attempts": self.attempts,
                        "proxy": self.proxy,
                        "session_error": self.session_error,
                        // KYVELIX-WKA139: always present — a record with no stop
                        // says `unknown` rather than saying nothing.
                        "stop_reason": self.stop.reason.as_str(),
                        "engine_stop_reason": self.stop.engine_reason,
                        "partial": self.stop.partial,
                        "stop_text_len": self.stop.stop_text_len,
                        "live_chars": self.stop.live_chars,
                        "frozen_chars": self.stop.frozen_chars,
                        "text_source": self.stop.text_source,
                        // KYVELIX-WKA163: WHY no stylesheet was read for this
                        // URL — the gate's own skip reason, not a guess.
                        "skip": self.skip,
                    }),
                    self.crawl.as_ref(),
                ),
                self.solver.as_ref(),
            ),
            self.settle.as_ref(),
        )
    }

    fn compact(&self) -> Value {
        with_solver(
            with_crawl(
                json!({
                    "url": self.url,
                    "final_url": self.final_url,
                    "status": self.status,
                    "blocked": self.blocked,
                    "reason": self.reason,
                    "block_class": self.block_class(),
                    "text_is_block_page": self.blocked,
                    "outcome": self.outcome().as_str(),
                    "text_len": self.text_len,
                    "text_bytes": self.text.len(),
                    "payload_text": self.exported_payload_text(),
                    "t_first_text_ms": round3(self.t_first_text_ms),
                    "elapsed_ms": round3(self.elapsed_ms),
                    "engine": self.engine,
                    "error": self.error,
                    "attempts": self.attempts,
                    "proxy": self.proxy,
                    // KYVELIX-WKA139: the metrics rows carry the G2 triple too.
                    "stop_reason": self.stop.reason.as_str(),
                    "engine_stop_reason": self.stop.engine_reason,
                    "partial": self.stop.partial,
                    "stop_text_len": self.stop.stop_text_len,
                }),
                self.crawl.as_ref(),
            ),
            self.solver.as_ref(),
        )
    }

    /// KYVELIX-WKA128 P1-18: the record for a URL whose worker ended **without**
    /// a result (the task panicked or was cancelled). It is a real failure, not
    /// a silent gap: the URL is emitted with `error` set, so the run's exit code
    /// reflects it and the operator sees which URL lost its worker and why.
    fn worker_lost(job: Option<&Job>, err: &tokio::task::JoinError, cfg: &Config) -> Self {
        let url = job.map(|j| j.url.clone()).unwrap_or_default();
        let detail = if err.is_panic() {
            format!("task panicked: {err}")
        } else if err.is_cancelled() {
            "task was cancelled".to_string()
        } else {
            err.to_string()
        };
        Self {
            final_url: url.clone(),
            url,
            status: 0,
            blocked: false,
            reason: Some("worker-lost".to_string()),
            text: String::new(),
            text_len: 0,
            block_page_text: None,
            retry_after_ms: None,
            payload_quarantined: false,
            ready_reason: Some("worker-lost".to_string()),
            settle: None,
            // A lost worker produced no extract reply: `stop_reason:"unknown"` +
            // `partial:null`, emitted, so the gap is visible (WKA139).
            stop: StopRecord::default(),
            skip: None,
            session_error: None,
            usable_min_chars: cfg.usable_min_chars,
            payload_text: false,
            json: None,
            t_first_text_ms: 0.0,
            elapsed_ms: 0.0,
            engine: "unknown".to_string(),
            engine_reason: "worker-lost".to_string(),
            error: Some(format!("worker-lost: {detail}")),
            attempts: 0,
            proxy: None,
            proxy_rotations: 0,
            rss_hwm_kb: 0,
            links: Vec::new(),
            crawl: job.and_then(|j| crawl_record(j, 0, cfg.crawl.is_some())),
            solver: None,
        }
    }
}

/// KYVELIX-WKA128 P1-16: what the driver does with a finished record once it
/// has been printed — the difference between a run whose parent memory is flat
/// in the number of completed URLs and one that is not.
enum RowSink {
    /// Default: nothing is retained. The record (text, `json`, links) is
    /// dropped as soon as it is printed and folded into the counters.
    Drop,
    /// `--metrics-file` (the default shape): the compact row is spooled to a
    /// sidecar file while the run is live and streamed into the final document
    /// at the end, so the metrics file costs disk, not parent memory.
    Spool(MetricsSpool),
    /// `--keep-results`: the full records stay in memory until the summary
    /// (the pre-WKA128 behaviour, kept as an explicit escape hatch).
    Memory(Vec<ScrapeResult>),
}

/// KYVELIX-WKA128 P1-16: incremental per-URL metrics spool.
///
/// The old CLI collected every row in memory and serialised one document at the
/// end. This writes one JSON row per line as each URL finishes, then streams the
/// sidecar into `<metrics-file>` (atomic tmp+rename), so `--metrics-detail`
/// costs the same parent RSS as a plain run.
struct MetricsSpool {
    /// `.<name>.<pid>.rows.tmp` next to the metrics file.
    path: PathBuf,
    file: Option<std::io::BufWriter<std::fs::File>>,
    detail: bool,
}

impl MetricsSpool {
    fn create(metrics_path: &std::path::Path, detail: bool) -> std::io::Result<Self> {
        let (dir, name) = metrics_dir_and_name(metrics_path);
        let path = dir.join(format!(".{name}.{}.rows.tmp", std::process::id()));
        let file = std::fs::File::create(&path)?;
        Ok(Self {
            path,
            file: Some(std::io::BufWriter::new(file)),
            detail,
        })
    }

    fn push(&mut self, r: &ScrapeResult) -> std::io::Result<()> {
        let row = if self.detail {
            r.to_json()
        } else {
            r.compact()
        };
        let Some(file) = self.file.as_mut() else {
            return Ok(());
        };
        serde_json::to_writer(&mut *file, &row)?;
        file.write_all(b"\n")?;
        Ok(())
    }

    /// Assemble `{"summary": …, "results": […]}` from the spool.
    fn finish(mut self, metrics_path: &std::path::Path, summary: &Value) -> std::io::Result<()> {
        if let Some(mut f) = self.file.take() {
            f.flush()?;
        }
        let (dir, name) = metrics_dir_and_name(metrics_path);
        let tmp = dir.join(format!("{name}.{}.tmp", std::process::id()));
        {
            let mut out = std::io::BufWriter::new(std::fs::File::create(&tmp)?);
            out.write_all(b"{\n  \"summary\": ")?;
            serde_json::to_writer(&mut out, summary)?;
            out.write_all(b",\n  \"results\": [")?;
            let mut first = true;
            for line in std::io::BufReader::new(std::fs::File::open(&self.path)?).lines() {
                let line = line?;
                let line = line.trim();
                if line.is_empty() {
                    continue;
                }
                if !first {
                    out.write_all(b",")?;
                }
                first = false;
                out.write_all(b"\n    ")?;
                out.write_all(line.as_bytes())?;
            }
            out.write_all(b"\n  ]\n}\n")?;
            out.flush()?;
        }
        std::fs::rename(&tmp, metrics_path)?;
        let _ = std::fs::remove_file(&self.path);
        Ok(())
    }
}

impl Drop for MetricsSpool {
    /// Never leave a sidecar behind, whichever way the run ends.
    fn drop(&mut self) {
        if self.file.is_some() {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

fn metrics_dir_and_name(metrics_path: &std::path::Path) -> (PathBuf, String) {
    let name = metrics_path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "metrics.json".to_string());
    let dir = match metrics_path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => PathBuf::from("."),
    };
    (dir, name)
}

/// The driver's per-record sink: print, count, and then either drop, spool or
/// (only with `--keep-results`) retain.
struct Collector {
    stats: RunStats,
    sink: RowSink,
}

impl Collector {
    fn new(cfg: &Config) -> Self {
        let sink = match (&cfg.metrics_file, cfg.keep_results) {
            (None, _) => RowSink::Drop,
            (Some(_), true) => RowSink::Memory(Vec::new()),
            (Some(path), false) => match MetricsSpool::create(path, cfg.metrics_detail) {
                Ok(spool) => RowSink::Spool(spool),
                Err(e) => {
                    // Same failure surface as the old end-of-run write: the run
                    // still finishes and still prints, and the rows it would
                    // have spooled stay in memory instead.
                    eprintln!(
                        "kyvelix scrape: --metrics-file {}: {e}; keeping rows in memory",
                        path.display()
                    );
                    RowSink::Memory(Vec::new())
                }
            },
        };
        Self {
            stats: RunStats::default(),
            sink,
        }
    }

    /// Print one finished record and fold it in. The record is dropped here
    /// unless the operator asked for it — this is the whole retention fix.
    fn finish(&mut self, result: ScrapeResult) {
        self.stats.observe(&result);
        println!("{}", result.to_json());
        let _ = std::io::stdout().flush();
        match &mut self.sink {
            RowSink::Drop => {}
            RowSink::Spool(spool) => {
                if let Err(e) = spool.push(&result) {
                    eprintln!("kyvelix scrape: spooling a metrics row: {e}");
                }
            }
            RowSink::Memory(rows) => rows.push(result),
        }
    }
}

/// KYVELIX-WKA74: splice the solver fields into a page record. A record with no
/// solver info is returned untouched (byte-identical unsolved scrape).
fn with_solver(mut v: Value, solver: Option<&solver::Record>) -> Value {
    let Some(rec) = solver else { return v };
    let extra = rec.to_json();
    if let (Some(o), Some(e)) = (v.as_object_mut(), extra.as_object()) {
        for (k, val) in e {
            o.insert(k.clone(), val.clone());
        }
    }
    v
}

/// KYVELIX-WKA111 P0-3: splice the bounded-settle fields into a page record.
/// A record where no settle ran is returned untouched.
fn with_settle(mut v: Value, settle: Option<&SettleRecord>) -> Value {
    let Some(s) = settle else { return v };
    let extra = s.to_json();
    if let (Some(o), Some(e)) = (v.as_object_mut(), extra.as_object()) {
        for (k, val) in e {
            o.insert(k.clone(), val.clone());
        }
    }
    v
}

/// KYVELIX-WKA65: splice the crawl fields into a page record. A record with no
/// crawl info is returned untouched (byte-identical plain scrape).
fn with_crawl(mut v: Value, crawl: Option<&CrawlRecord>) -> Value {
    let Some(c) = crawl else { return v };
    let followed: Vec<Value> = c
        .followed
        .iter()
        .take(crawl::EMIT_CAP)
        .map(|u| json!(u))
        .collect();
    let skipped: Vec<Value> = c
        .skipped
        .iter()
        .take(crawl::EMIT_CAP)
        .map(|s| json!({ "url": s.url, "reason": s.reason }))
        .collect();
    let extra = json!({
        "depth": c.depth,
        "parent_url": c.parent_url,
        "site_host": c.site_host,
        "links_found": c.links_found,
        "links_followed": c.followed.len(),
        "followed_links": followed,
        "skipped_total": c.skipped.len(),
        "skipped_links": skipped,
        "links_truncated": c.followed.len() > crawl::EMIT_CAP || c.skipped.len() > crawl::EMIT_CAP,
    });
    if let (Some(o), Some(e)) = (v.as_object_mut(), extra.as_object()) {
        for (k, val) in e {
            o.insert(k.clone(), val.clone());
        }
    }
    v
}

fn round3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}

/// KYVELIX-WKA128 P1-17: sampled concurrent peak of the whole process tree.
///
/// `rss_hwm_kb` per URL is the high-water mark of **one** engine process, and
/// `self_vm_hwm_kb()` is this process's own; the summary used to report the
/// maximum of those, which understates any run whose engines overlapped (four
/// 60 MB engines are a 240 MB host cost, not 60 MB). The sampler sums the live
/// RSS of the CLI plus every descendant every `TREE_SAMPLE_EVERY` and keeps the
/// maximum — the number the host actually paid. It runs on its own thread so it
/// can never block the driver, and it costs one `/proc` walk per sample.
/// How often the tree sampler walks `/proc`. 100 ms is ~2 % of one core on a
/// 200-process host and still catches overlapping engines (which live for
/// hundreds of milliseconds at minimum).
const TREE_SAMPLE_EVERY: Duration = Duration::from_millis(100);

struct TreeSampler {
    stop: Arc<AtomicBool>,
    peak_kb: Arc<AtomicU64>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl TreeSampler {
    fn start() -> Self {
        let root = std::process::id();
        let stop = Arc::new(AtomicBool::new(false));
        let peak_kb = Arc::new(AtomicU64::new(0));
        let (s, p) = (Arc::clone(&stop), Arc::clone(&peak_kb));
        let handle = std::thread::Builder::new()
            .name("kyv-tree-peak".to_string())
            .spawn(move || {
                while !s.load(Ordering::Relaxed) {
                    let kb = read_tree_rss_kb(root);
                    p.fetch_max(kb, Ordering::Relaxed);
                    std::thread::sleep(TREE_SAMPLE_EVERY);
                }
                // One last sample: the tail of the run is where overlapping
                // engines are most likely to be caught by a lucky tick.
                p.fetch_max(read_tree_rss_kb(root), Ordering::Relaxed);
            })
            .ok();
        Self {
            stop,
            peak_kb,
            handle,
        }
    }

    /// Stop sampling and return the peak (KiB, 0 when no sample landed).
    fn stop(mut self) -> u64 {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
        self.peak_kb.load(Ordering::Relaxed)
    }
}

/// Sum of the resident set of `root` and every descendant, from a
/// `(pid, ppid, rss_kb)` snapshot of `/proc`. Pure, so it is unit-testable.
fn tree_rss_kb(root: u32, rows: &[(u32, u32, u64)]) -> u64 {
    let mut total = 0u64;
    let mut live: Vec<u32> = vec![root];
    let mut seen: BTreeSet<u32> = BTreeSet::new();
    seen.insert(root);
    // Breadth-first over the parent links; a cycle (impossible in `/proc`, but
    // this must not hang) is stopped by `seen`.
    while let Some(pid) = live.pop() {
        total += rows
            .iter()
            .find(|(p, _, _)| *p == pid)
            .map(|(_, _, kb)| *kb)
            .unwrap_or(0);
        for (child, parent, _) in rows {
            if *parent == pid && seen.insert(*child) {
                live.push(*child);
            }
        }
    }
    total
}

/// One `/proc` snapshot: `(pid, ppid, rss_kb)` for every readable process.
fn proc_snapshot() -> Vec<(u32, u32, u64)> {
    let mut rows = Vec::new();
    let Ok(dir) = std::fs::read_dir("/proc") else {
        return rows;
    };
    for entry in dir.flatten() {
        let name = entry.file_name();
        let Some(pid) = name.to_str().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        let Ok(text) = std::fs::read_to_string(format!("/proc/{pid}/status")) else {
            continue;
        };
        let mut ppid = 0u32;
        let mut rss = 0u64;
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("PPid:") {
                ppid = rest.trim().parse().unwrap_or(0);
            } else if let Some(rest) = line.strip_prefix("VmRSS:") {
                rss = rest
                    .trim()
                    .trim_end_matches("kB")
                    .trim()
                    .parse()
                    .unwrap_or(0);
            }
        }
        rows.push((pid, ppid, rss));
    }
    rows
}

/// Live process-tree RSS (KiB) rooted at `root`.
fn read_tree_rss_kb(root: u32) -> u64 {
    tree_rss_kb(root, &proc_snapshot())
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
        jobs.push(Job::seed(url, host));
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
    let outcome = rt.block_on(drive(Arc::clone(&cfg), jobs));

    let wall_ms = started.elapsed().as_secs_f64() * 1000.0;
    let RunOutcome {
        stats,
        rows,
        rotations,
        crawl: crawl_stats,
        tree_peak_kb,
    } = outcome;
    let summary = stats.summary(
        rotations,
        wall_ms,
        crawl_stats.as_ref(),
        cfg.crawl.as_ref(),
        cfg.solver.is_some(),
        tree_peak_kb,
    );
    println!("{summary}");
    let _ = std::io::stdout().flush();

    // KYVELIX-WKA128 P1-16: nothing above held a finished record; the metrics
    // document is assembled from the spool (or, only with `--keep-results`,
    // from the retained records) here.
    if let Some(path) = &cfg.metrics_file {
        let written = match rows {
            RowSink::Spool(spool) => spool.finish(path, &summary),
            RowSink::Memory(records) => write_metrics_from_records(path, &summary, &records),
            // Unreachable: a metrics file always selects a spool or memory.
            RowSink::Drop => write_metrics_from_records(path, &summary, &[]),
        };
        if let Err(e) = written {
            eprintln!(
                "kyvelix scrape: writing --metrics-file {}: {e}",
                path.display()
            );
        }
    }

    let errors = stats.errors;
    let blocked = stats.blocked;
    let code = if errors > 0 {
        EXIT_ERROR
    } else if blocked > 0 {
        EXIT_BLOCKED
    } else {
        EXIT_OK
    };
    std::process::exit(code);
}

/// The `--keep-results` metrics path: the records really are in memory, so the
/// document is built from them (atomic tmp+rename, like the spool path).
fn write_metrics_from_records(
    path: &std::path::Path,
    summary: &Value,
    records: &[ScrapeResult],
) -> std::io::Result<()> {
    let (dir, name) = metrics_dir_and_name(path);
    let tmp = dir.join(format!("{name}.{}.tmp", std::process::id()));
    {
        let mut out = std::io::BufWriter::new(std::fs::File::create(&tmp)?);
        write!(out, "{{\n  \"summary\": ")?;
        serde_json::to_writer(&mut out, summary)?;
        write!(out, ",\n  \"results\": [")?;
        for (i, r) in records.iter().enumerate() {
            if i > 0 {
                write!(out, ",")?;
            }
            write!(out, "\n    ")?;
            serde_json::to_writer_pretty(&mut out, &r.to_json())?;
        }
        write!(out, "\n  ]\n}}\n")?;
        out.flush()?;
    }
    std::fs::rename(&tmp, path)
}

/// Round-robin scheduler. Hosts are serviced in a rotating order, so a host
/// with a long queue cannot starve the others; a host is eligible only when
/// its own in-flight count is below `--per-host` and its `--delay-ms` window
/// has elapsed.
///
/// KYVELIX-WKA128 P1-19: the eligible hosts are kept in **stable host-index
/// order** in a `BTreeSet`, so a pick is a range query from the rotating
/// cursor (`O(log n)`) instead of a walk over every host ever registered. A
/// host whose `--delay-ms` window is still open is parked on a due-time heap
/// and promoted when the window closes. A drained or delayed bucket is
/// therefore never re-scanned, which is what made a sparse large frontier
/// quadratic (the scan re-walked 5,000 drained buckets once per pick). The
/// candidate order is the old scan's first hit, so per-host fairness and the
/// `--delay-ms` guarantee are unchanged.
struct Sched {
    hosts: Vec<String>,
    /// `host -> bucket` (a `BTreeMap`, so a completion releases its slot in
    /// `O(log n)`; the pre-WKA128 driver did a linear `position` search).
    index: BTreeMap<String, usize>,
    queues: Vec<VecDeque<usize>>,
    host_inflight: Vec<usize>,
    host_last: Vec<Option<Instant>>,
    next_host: usize,
    inflight: usize,
    pending: usize,
    /// KYVELIX-WKA128 P1-19: hosts startable *now* — queued work, below
    /// `--per-host`, delay window closed — in stable host-index order.
    eligible: BTreeSet<usize>,
    /// KYVELIX-WKA128 P1-19: hosts parked until their delay window closes.
    delayed: BinaryHeap<std::cmp::Reverse<(Instant, usize)>>,
    /// The `(--per-host, --delay-ms)` pair `eligible`/`delayed` were built
    /// for. Both are constant for a run; a caller that changes either (the
    /// unit tests do) gets one `O(n)` rebuild, never a wrong answer.
    caps: Option<(usize, Duration)>,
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
            // Every host starts with at least one queued job, zero in-flight
            // and no previous start, so all of them are startable now.
            eligible: (0..hosts.len()).collect(),
            delayed: BinaryHeap::new(),
            caps: None,
            hosts,
            index,
            queues,
            next_host: 0,
            inflight: 0,
            pending,
        }
    }

    /// KYVELIX-WKA65: admit one discovered job mid-run. A new host registers
    /// its own bucket, so a page discovered on host A but living on host B
    /// counts against **B**'s `--per-host`/`--delay-ms` from its first start.
    /// The job goes to the back of its host queue, which is what makes the
    /// walk breadth-first: everything already queued for that host (an
    /// earlier level) is started first.
    fn enqueue(&mut self, jobs: &mut Vec<Job>, job: Job) {
        let h = match self.index.get(&job.host) {
            Some(h) => *h,
            None => {
                let h = self.hosts.len();
                self.hosts.push(job.host.clone());
                self.index.insert(job.host.clone(), h);
                self.queues.push(VecDeque::new());
                self.host_inflight.push(0);
                self.host_last.push(None);
                h
            }
        };
        jobs.push(job);
        self.queues[h].push_back(jobs.len() - 1);
        self.pending += 1;
        // KYVELIX-WKA128 P1-19: a fresh job makes its bucket startable again
        // (a host that had drained left the eligible index).
        self.mark_eligible(h);
    }

    /// Pick the next startable job: the global `--concurrency` cap, the host's
    /// `--per-host` cap and the host's `--delay-ms` window must all allow it.
    /// Hosts are visited in a rotating order so one host cannot starve the
    /// others. Pure state transition — unit-testable without a runtime.
    ///
    /// KYVELIX-WKA128 P1-19: the candidate comes from the eligible index with
    /// a range query from `next_host` (wrapping), which is exactly the host the
    /// old `for k in 0..n` scan would have taken first.
    fn pick(
        &mut self,
        concurrency: usize,
        per_host: usize,
        delay: Duration,
    ) -> Option<(usize, String)> {
        if self.inflight >= concurrency {
            return None;
        }
        let n = self.hosts.len();
        if n == 0 {
            return None;
        }
        if self.caps != Some((per_host, delay)) {
            self.caps = Some((per_host, delay));
            self.rebuild(per_host, delay);
        }
        self.promote_due(Instant::now(), per_host);
        let h = self.next_startable(delay)?;
        let Some(idx) = self.queues[h].pop_front() else {
            // Unreachable: `eligible` only holds buckets with queued work.
            self.eligible.remove(&h);
            return None;
        };
        self.host_inflight[h] += 1;
        self.host_last[h] = Some(Instant::now());
        self.inflight += 1;
        self.pending = self.pending.saturating_sub(1);
        self.next_host = (h + 1) % n;
        // The bucket keeps its place only while it still has work *and* room;
        // an open `--delay-ms` window parks it on the due-time heap instead of
        // leaving it in the scan path.
        let busy = self.queues[h].is_empty() || self.host_inflight[h] >= per_host;
        if busy {
            self.eligible.remove(&h);
        } else if delay > Duration::ZERO {
            self.eligible.remove(&h);
            if let Some(last) = self.host_last[h] {
                self.delayed.push(std::cmp::Reverse((last + delay, h)));
            }
        }
        Some((idx, self.hosts[h].clone()))
    }

    /// The first startable host in rotating order, or `None` when the
    /// frontier is waiting on in-flight work / delay windows only.
    fn next_startable(&mut self, delay: Duration) -> Option<usize> {
        loop {
            let cand = self
                .eligible
                .range(self.next_host..)
                .next()
                .copied()
                .or_else(|| self.eligible.iter().next().copied());
            let h = cand?;
            if let Some(last) = self.host_last[h] {
                if last.elapsed() < delay {
                    // Window open: park it and look at the next host.
                    self.eligible.remove(&h);
                    self.delayed.push(std::cmp::Reverse((last + delay, h)));
                    continue;
                }
            }
            return Some(h);
        }
    }

    /// Promote every parked host whose window has closed.
    fn promote_due(&mut self, now: Instant, per_host: usize) {
        while let Some(&std::cmp::Reverse((ready, h))) = self.delayed.peek() {
            if ready > now {
                break;
            }
            self.delayed.pop();
            if !self.queues[h].is_empty() && self.host_inflight[h] < per_host {
                self.eligible.insert(h);
            }
        }
    }

    /// Recompute `eligible`/`delayed` from scratch. Only runs when the caller
    /// changes `--per-host`/`--delay-ms` mid-run (the unit tests do; a real
    /// run sets them once at startup).
    fn rebuild(&mut self, per_host: usize, delay: Duration) {
        self.eligible.clear();
        self.delayed.clear();
        let now = Instant::now();
        for h in 0..self.hosts.len() {
            if self.queues[h].is_empty() || self.host_inflight[h] >= per_host {
                continue;
            }
            match self.host_last[h] {
                Some(last) => {
                    let ready = last + delay;
                    if ready <= now {
                        self.eligible.insert(h);
                    } else {
                        self.delayed.push(std::cmp::Reverse((ready, h)));
                    }
                }
                None => {
                    self.eligible.insert(h);
                }
            }
        }
    }

    /// Make `h` visible to `pick` again after it gained work or a free slot.
    fn mark_eligible(&mut self, h: usize) {
        let Some((per_host, delay)) = self.caps else {
            return;
        };
        if self.queues[h].is_empty() || self.host_inflight[h] >= per_host {
            return;
        }
        match self.host_last[h] {
            Some(last) if last.elapsed() < delay => {
                self.delayed.push(std::cmp::Reverse((last + delay, h)));
            }
            _ => {
                self.eligible.insert(h);
            }
        }
    }

    /// KYVELIX-WKA128 P1-18: give a finished slot back. **Both** counters are
    /// released here — the global in-flight cap and the host's — so a worker
    /// that ends without a result (panic, abort) cannot wedge the batch.
    fn release(&mut self, host: &str) {
        self.inflight = self.inflight.saturating_sub(1);
        let Some(h) = self.index.get(host).copied() else {
            return;
        };
        self.host_inflight[h] = self.host_inflight[h].saturating_sub(1);
        self.mark_eligible(h);
    }

    /// Launch every eligible job as one observed task. The task carries its own
    /// `Job` in `task_job`, keyed by task id, so a task that ends **without** a
    /// `JobDone` (panic or cancellation) can still be attributed to its host
    /// and failed with a diagnostic instead of stalling the batch.
    fn launch_ready<W, F>(
        &mut self,
        cfg: &Arc<Config>,
        jobs: &[Job],
        tasks: &mut tokio::task::JoinSet<JobDone>,
        task_job: &mut HashMap<tokio::task::Id, Job>,
        worker: &W,
    ) where
        W: Fn(Arc<Config>, Job) -> F,
        F: std::future::Future<Output = ScrapeResult> + Send + 'static,
    {
        while let Some((idx, host)) = self.pick(cfg.concurrency, cfg.per_host, cfg.delay) {
            let job = jobs[idx].clone();
            let fut = worker(Arc::clone(cfg), job.clone());
            let handle = tasks.spawn(async move {
                JobDone {
                    host,
                    result: fut.await,
                }
            });
            task_job.insert(handle.id(), job);
        }
    }
}

struct JobDone {
    host: String,
    result: ScrapeResult,
}

/// Drive every job and stream one JSON line per finished URL.
///
/// KYVELIX-WKA65: with `--depth >= 1` this is also the crawl driver — each
/// finished page offers its extracted anchors to the [`crawl::Crawler`], which
/// admits them into the same host-bucketed scheduler (so per-host politeness
/// covers discovered URLs too) or names why it refused them.
async fn drive(cfg: Arc<Config>, jobs: Vec<Job>) -> RunOutcome {
    drive_with(cfg, jobs, |cfg: Arc<Config>, job: Job| async move {
        scrape_one(&cfg, &job).await
    })
    .await
}

/// The driver, with the per-URL worker injected (the tests run it with a fake
/// worker so the accounting can be exercised without an engine).
async fn drive_with<W, F>(cfg: Arc<Config>, mut jobs: Vec<Job>, worker: W) -> RunOutcome
where
    W: Fn(Arc<Config>, Job) -> F,
    F: std::future::Future<Output = ScrapeResult> + Send + 'static,
{
    // Seed the crawl: every positional URL is a depth-0 page on its own site.
    let mut crawler = match cfg.crawl.as_ref() {
        Some(crawl_cfg) => {
            let mut c = crawl::Crawler::new(crawl_cfg.clone());
            let mut kept: Vec<Job> = Vec::with_capacity(jobs.len());
            for mut job in jobs.drain(..) {
                if crawl_cfg.max_pages > 0 && c.stats.pages >= crawl_cfg.max_pages {
                    eprintln!(
                        "kyvelix scrape: seed {} skipped: --max-pages {} already spent",
                        job.url, crawl_cfg.max_pages
                    );
                    continue;
                }
                if !c.add_seed(&job.url) {
                    eprintln!(
                        "kyvelix scrape: duplicate seed {} skipped (--dedupe)",
                        job.url
                    );
                    continue;
                }
                job.depth = 0;
                job.parent_url = None;
                job.site_host = job.host.clone();
                kept.push(job);
            }
            jobs = kept;
            Some(c)
        }
        None => None,
    };

    let mut sched = Sched::new(&jobs);
    // KYVELIX-WKA128 P1-17: sample the whole process tree while the run is
    // live, so the summary can report the real concurrent peak next to the
    // per-process high-water marks it used to report alone.
    let sampler = TreeSampler::start();
    // KYVELIX-WKA128 P1-18: the tasks are observed. The old driver detached
    // them and learned about a completion only through the channel, so a task
    // that ended without sending (a panic, an abort) left `inflight` — and the
    // batch — waiting forever.
    let mut tasks: tokio::task::JoinSet<JobDone> = tokio::task::JoinSet::new();
    let mut task_job: HashMap<tokio::task::Id, Job> = HashMap::new();
    let mut collector = Collector::new(&cfg);
    let mut rotations = 0usize;
    loop {
        sched.launch_ready(&cfg, &jobs, &mut tasks, &mut task_job, &worker);
        if sched.pending == 0 && sched.inflight == 0 {
            break;
        }
        // Bounded wait: a completion wakes us immediately; otherwise the tick
        // re-runs eligibility (per-host delay windows).
        match tokio::time::timeout(Duration::from_millis(10), tasks.join_next_with_id()).await {
            Ok(Some(Ok((id, done)))) => {
                task_job.remove(&id);
                sched.release(&done.host);
                rotations += done.result.proxy_rotations;
                let mut result = done.result;
                if let Some(crawler) = crawler.as_mut() {
                    expand(crawler, &mut sched, &mut jobs, &mut result);
                }
                collector.finish(result);
            }
            // KYVELIX-WKA128 P1-18: the worker vanished (panic or a cancelled
            // task). Release **both** counters for its host and fail the URL
            // with a diagnostic, so one lost task can never hang the batch.
            Ok(Some(Err(err))) => {
                let job = task_job.remove(&err.id());
                let host = job
                    .as_ref()
                    .map(|j| j.host.clone())
                    .unwrap_or_else(|| String::new());
                if !host.is_empty() {
                    sched.release(&host);
                } else {
                    sched.inflight = sched.inflight.saturating_sub(1);
                }
                collector.finish(ScrapeResult::worker_lost(job.as_ref(), &err, &cfg));
            }
            // Nothing is running right now. If the frontier is only waiting on
            // a `--delay-ms` window the tick hands control back to
            // `launch_ready`; otherwise the loop top has already broken out.
            Ok(None) => {
                if sched.pending == 0 && sched.inflight == 0 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            // Tick: re-run eligibility (per-host delay windows).
            Err(_) => {}
        }
    }
    let tree_peak_kb = sampler.stop();
    let stats = crawler.map(|c| {
        let mut s = c.stats;
        s.frontier_peak = s.frontier_peak.max(sched.pending);
        s
    });
    RunOutcome {
        stats: collector.stats,
        rows: collector.sink,
        rotations,
        crawl: stats,
        tree_peak_kb,
    }
}

/// Everything one finished run hands to the summary writer — and nothing that
/// grows with the number of completed URLs unless the operator asked for it.
struct RunOutcome {
    /// KYVELIX-WKA128 P1-16: the streamed counters (no per-URL payload).
    stats: RunStats,
    rows: RowSink,
    rotations: usize,
    crawl: Option<crawl::CrawlStats>,
    /// KYVELIX-WKA128 P1-17: concurrent peak of the whole process tree (KiB).
    tree_peak_kb: u64,
}

/// KYVELIX-WKA65: offer one finished page's anchors to the crawler and enqueue
/// whatever it admits.
fn expand(
    crawler: &mut crawl::Crawler,
    sched: &mut Sched,
    jobs: &mut Vec<Job>,
    result: &mut ScrapeResult,
) {
    let Some(rec) = result.crawl.as_ref() else {
        return;
    };
    // The resolution base is the *final* URL: a redirect changes the meaning of
    // a relative href, and it is also the honest `parent_url` for the child.
    let base = if result.final_url.is_empty() {
        result.url.clone()
    } else {
        result.final_url.clone()
    };
    let depth = rec.depth;
    let site_host = rec.site_host.clone();
    // KYVELIX-WKA111 P0-5: expansion requires an **eligible document status**.
    // A blocked page, an errored page and an error *document* (4xx/5xx — e.g. a
    // 404 "not found" template) are all "do not expand": the links are still
    // recorded with a reason so the operator sees them, but an error document
    // must never seed the frontier (the sweep's 404 spawned a child from its
    // own template). `status == 0` means the navigation tap was missed, not an
    // error, and a tier-0 skip reports it — those stay expandable.
    // `--follow-error-status` opts in to expanding error documents.
    let status_ok = crawl::status_is_expandable(result.status);
    let (blocked, skip_reason) = if result.blocked || result.error.is_some() {
        // A refusal shell or a transport failure: never expand, whatever the
        // opt-in says (there is no document to read).
        (true, crawl::SKIP_BLOCKED_PARENT)
    } else if !status_ok && !crawler.follows_error_status() {
        (true, crawl::SKIP_ERROR_STATUS_PARENT)
    } else {
        (false, crawl::SKIP_BLOCKED_PARENT)
    };
    let links = std::mem::take(&mut result.links);
    let admissions = crawler.offer(
        &crawl::ParentView {
            url: &base,
            depth,
            site_host: &site_host,
            blocked,
            skip_reason: Some(skip_reason),
        },
        &links,
        sched.pending,
    );
    let Some(rec) = result.crawl.as_mut() else {
        return;
    };
    for a in admissions {
        match a {
            crawl::Admission::Follow { url, depth } => {
                rec.followed.push(url.clone());
                let host = host_of(&url);
                sched.enqueue(
                    jobs,
                    Job {
                        url,
                        host,
                        depth,
                        parent_url: Some(base.clone()),
                        site_host: site_host.clone(),
                    },
                );
            }
            crawl::Admission::Skipped { url, reason } => {
                rec.skipped.push(SkippedLink { url, reason });
            }
        }
    }
    crawler.note_frontier(sched.pending);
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
    /// KYVELIX-WKA65: the anchors this page carried (empty unless crawling).
    links: Vec<crawl::RawLink>,
    /// KYVELIX-WKA111 P0-3: the engine's terminal readiness reason.
    ready_reason: Option<String>,
    /// KYVELIX-WKA111 P0-3: the bounded thin-page settle (if one ran).
    settle: Option<SettleRecord>,
    /// KYVELIX-WKA139 (WKA133 GAP B): the stop the engine reported for the text
    /// this capture ships — `Kyvelix.extract` first, `Kyvelix.ready` as the
    /// fallback, `unknown` when neither carried one.
    stop: StopRecord,
    /// KYVELIX-WKA111 P1-22: a session write failure for this URL.
    session_error: Option<String>,
    /// KYVELIX-WKA163: WHY the engine's visibility pass fetched no stylesheet
    /// for this navigation (`Kyvelix.textFirstStats.skip`, e.g.
    /// `tier0-escalate`); `None` when a fetch ran or the pass was off.
    vis_skip: Option<String>,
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
        // The ordinary attempt keeps the historical wall: `--timeout-ms` + 5 s.
        match attempt(
            cfg,
            job,
            &launch,
            &AttemptHints::default(),
            cfg.timeout + Duration::from_secs(5),
        )
        .await
        {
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

    // KYVELIX-WKA74: the external-solver path. `None` solver (the default)
    // returns `(None, None)` without touching anything, so an unsolved run is
    // unchanged. Otherwise one record is emitted for this URL, and a solver
    // that turned the challenge into content replaces the capture below.
    let (solver_record, replacement) = run_solver(cfg, job, &last_capture, &mut peak_rss_kb).await;
    let last_capture = replacement.or(last_capture);

    let attempts = attempt_no + 1;
    match last_capture {
        Some(mut cap) => {
            if cfg.max_text_chars > 0 && cap.text.chars().count() > cfg.max_text_chars {
                cap.text = cap.text.chars().take(cfg.max_text_chars).collect();
            }
            // KYVELIX-WKA111: a block page is a refusal, not content. The
            // emitted `text` is emptied and the prose moves to the capped
            // `block_page_text` diagnostic, so no downstream consumer can
            // index (or concatenate) a WAF/consent shell as if it were the
            // page. This is the single funnel: every capture, escalated or
            // tier-0, solver-adopted or not, passes through here.
            let (text, block_page_text, retry_after_ms) = if cap.blocked {
                (
                    String::new(),
                    Some(block::block_page_text(&cap.text)),
                    cap.retry_after_ms,
                )
            } else {
                (cap.text, None, cap.retry_after_ms)
            };
            // KYVELIX-WKA111 P0-7: quarantine the hydration payload of a
            // blocked page. A refusal shell can carry a synthetic
            // `__NEXT_DATA__`/JSON-LD object; exporting it as `json` (or
            // `payload_text: true`) let a consumer that indexes *all* fields
            // ingest the block page through the back door. Ordinary 200
            // payloads are untouched.
            let payload_quarantined = cap.blocked && (cap.json.is_some() || cap.payload_text);
            let (json, payload_text) = if cap.blocked {
                (None, false)
            } else {
                (cap.json, cap.payload_text)
            };
            let links_found = cap.links.len();
            ScrapeResult {
                url: job.url.clone(),
                final_url: cap.final_url,
                status: cap.status,
                blocked: cap.blocked,
                reason: cap.reason,
                text_len: text.chars().count(),
                text,
                block_page_text,
                retry_after_ms,
                payload_quarantined,
                ready_reason: cap.ready_reason,
                settle: cap.settle,
                stop: cap.stop,
                // KYVELIX-WKA163: the visibility pass's skip reason for this URL.
                skip: cap.vis_skip,
                session_error: cap.session_error,
                usable_min_chars: cfg.usable_min_chars,
                payload_text,
                json,
                t_first_text_ms: cap.t_first_text_ms,
                elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
                engine: cap.engine,
                engine_reason: cap.engine_reason,
                error: None,
                attempts,
                proxy: used_proxy,
                proxy_rotations,
                rss_hwm_kb: peak_rss_kb,
                links: cap.links,
                crawl: crawl_record(job, links_found, cfg.crawl.is_some()),
                solver: solver_record,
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
            block_page_text: None,
            retry_after_ms: None,
            payload_quarantined: false,
            ready_reason: None,
            settle: None,
            // No document at all: there is no lane to describe, and the record
            // says so explicitly (WKA139: the key is never missing).
            stop: StopRecord::default(),
            skip: None,
            session_error: None,
            usable_min_chars: cfg.usable_min_chars,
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
            links: Vec::new(),
            crawl: crawl_record(job, 0, cfg.crawl.is_some()),
            solver: solver_record,
        },
    }
}

/// KYVELIX-WKA65: the crawl fields of one page record. `None` at `--depth 0`
/// — a plain scrape emits exactly the WKA39/WKA42 shape.
fn crawl_record(job: &Job, links_found: usize, crawling: bool) -> Option<CrawlRecord> {
    if !crawling {
        return None;
    }
    Some(CrawlRecord {
        depth: job.depth,
        parent_url: job.parent_url.clone(),
        site_host: job.site_host.clone(),
        links_found,
        followed: Vec::new(),
        skipped: Vec::new(),
    })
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

/// KYVELIX-WKA74: what a solver-driven attempt carries into the engine.
/// `Default` is the ordinary attempt (navigate, session as configured).
#[derive(Default)]
struct AttemptHints {
    /// Cookies imported from the solver (CDP `Network.setCookies` shape).
    cookies: Vec<Value>,
    /// The solver's user agent, applied before the document is loaded.
    user_agent: Option<String>,
    /// When set, commit this document instead of navigating (`solver:html`).
    html: Option<String>,
    /// The solver's status, reported for a committed document.
    status: Option<u16>,
}

/// One engine process, one target, one URL.
async fn attempt(
    cfg: &Config,
    job: &Job,
    launch: &engine::Launch,
    hints: &AttemptHints,
    wall: Duration,
) -> Result<(PageCapture, u64), AttemptError> {
    let launch = launch.clone();
    let proc = tokio::task::spawn_blocking(move || engine::spawn(&launch))
        .await
        .map_err(|e| AttemptError::transport(format!("engine spawn task failed: {e}")))?
        .map_err(|e| AttemptError::transport(format!("engine spawn failed: {e:#}")))?;

    let ws_url = proc.ws_url.clone();
    let boot_engine = Arc::clone(&proc.boot_engine);
    let body = capture(cfg, job, &ws_url, &boot_engine, hints, wall);
    let outcome = tokio::time::timeout(wall, body).await;
    let hwm = engine::vm_hwm_kb(proc.pid).unwrap_or(0);
    match outcome {
        Ok(r) => r.map(|cap| (cap, hwm)),
        Err(_) => Err(AttemptError::transport(format!(
            "attempt exceeded {} ms",
            wall.as_millis()
        ))),
    }
}

/// KYVELIX-WKA74: one extra engine run for a solver-driven attempt (fresh
/// engine, no proxy rotation — the solver already carries the session).
async fn solver_retry(
    cfg: &Arc<Config>,
    job: &Job,
    hints: &AttemptHints,
    wall: Duration,
) -> Result<(PageCapture, u64), AttemptError> {
    let launch = engine::Launch {
        bin: cfg.engine.clone(),
        port: engine::pick_port(cfg.port_base),
        persona: cfg.persona.clone(),
        js_backend: cfg.js_backend.clone(),
        profile_dir: cfg
            .session_dir
            .as_ref()
            .map(|dir| session::host_root(dir, &job.host)),
        storage_dir: cfg
            .session_dir
            .as_ref()
            .map(|dir| session::storage_dir(dir, &job.host)),
        proxy: None,
        extraction: cfg.extraction,
    };
    attempt(cfg, job, &launch, hints, wall).await
}

/// KYVELIX-WKA74: run the solver flow for one finished capture.
///
/// Returns `(record, replacement)`:
/// * `record` is `None` only when no solver is configured (the default);
/// * `replacement` is `Some` only when the solver turned the challenge into
///   content (a cookie retry or the solver's own `html`, extracted by the same
///   `Kyvelix.ready`/`Kyvelix.extract` pipeline).
///
/// Every decision lives in [`solver::Flow`]; this function only performs the
/// action it hands back and reports what the engine observed.
async fn run_solver(
    cfg: &Arc<Config>,
    job: &Job,
    capture: &Option<PageCapture>,
    peak_rss_kb: &mut u64,
) -> (Option<solver::Record>, Option<PageCapture>) {
    let Some(scfg) = cfg.solver.as_ref() else {
        return (None, None);
    };
    let Some(cap) = capture.as_ref() else {
        // A transport error is not a challenge: nothing to solve.
        return (Some(solver::Record::untouched(None)), None);
    };
    // Never hand a non-challenge to a solver.
    if !(cap.blocked && solver::is_challenge(cap.reason.as_deref())) {
        return (Some(solver::Record::untouched(cap.reason.clone())), None);
    }

    // Our own identity family decides whether a solver's cookies can ever be
    // replayed (Chrome engine vs Camoucat's Firefox — see `solver::Family`).
    let mut flow = solver::Flow::new(
        cap.reason.clone(),
        &job.host,
        &job.url,
        solver::engine_family(&cfg.persona),
    );
    // KYVELIX-WKA84: the retry is bounded by `--solver-retry-timeout-ms`, never
    // by the per-URL wall. WKA82 measured 35 s of stall per solved URL when it
    // was not.
    let retry_wall = scfg.retry_timeout;
    let mut replacement: Option<PageCapture> = None;
    let mut action = flow.begin();
    loop {
        action = match action {
            solver::Action::CallSolver => {
                if !cfg.take_solver_call() {
                    flow.step(solver::Observation::BudgetExhausted)
                } else {
                    // Session cookies reach the solver only on explicit opt-in.
                    let session = if scfg.send_session {
                        cfg.session_dir
                            .as_ref()
                            .and_then(|dir| session::load_cookies(dir, &job.host))
                    } else {
                        None
                    };
                    match solver::call(scfg, &job.url, session.as_deref()).await {
                        Ok(call) => {
                            log_solver_identity_once(scfg, &call);
                            flow.step(solver::Observation::SolverAnswered(call))
                        }
                        Err(e) => flow.step(solver::Observation::SolverFailed(format!("{e:#}"))),
                    }
                }
            }
            solver::Action::RetryEngine(hints) => {
                let attempt_hints = AttemptHints {
                    cookies: hints.cookies,
                    user_agent: hints.user_agent,
                    html: hints.html,
                    status: hints.status,
                };
                adopt_engine_run(
                    cfg,
                    job,
                    &mut flow,
                    &attempt_hints,
                    retry_wall,
                    &mut replacement,
                    peak_rss_kb,
                )
                .await
            }
            solver::Action::ExtractHtml(html) => {
                let attempt_hints = AttemptHints {
                    cookies: Vec::new(),
                    user_agent: flow.user_agent().map(str::to_string),
                    html: Some(html),
                    status: flow.status(),
                };
                adopt_engine_run(
                    cfg,
                    job,
                    &mut flow,
                    &attempt_hints,
                    retry_wall,
                    &mut replacement,
                    peak_rss_kb,
                )
                .await
            }
            solver::Action::Keep => break,
        };
    }
    (Some(flow.record()), replacement)
}

/// One engine run for the solver flow: report what it saw to the flow and keep
/// the capture when it is content (the flow's `used` provenance then says so).
#[allow(clippy::too_many_arguments)]
async fn adopt_engine_run(
    cfg: &Arc<Config>,
    job: &Job,
    flow: &mut solver::Flow,
    hints: &AttemptHints,
    wall: Duration,
    replacement: &mut Option<PageCapture>,
    peak_rss_kb: &mut u64,
) -> solver::Action {
    let started = Instant::now();
    let result = solver_retry(cfg, job, hints, wall).await;
    // KYVELIX-WKA84: the retry's own cost is reported even when it fails, so a
    // bounded retry that burns its 8 s is visible as `solver_retry_ms`.
    let retry_ms = started.elapsed().as_secs_f64() * 1000.0;
    match result {
        Ok((cap, hwm)) => {
            *peak_rss_kb = (*peak_rss_kb).max(hwm);
            let text_len = cap.text.trim().chars().count();
            let adopt = !cap.blocked && text_len > 0;
            let obs = solver::Observation::EngineCapture {
                blocked: cap.blocked,
                reason: cap.reason.clone(),
                text_len,
                retry_ms,
            };
            let next = flow.step(obs);
            if adopt {
                *replacement = Some(cap);
            }
            next
        }
        Err(e) => flow.step(solver::Observation::EngineFailed {
            message: e.message,
            retry_ms,
        }),
    }
}

/// KYVELIX-WKA74: log the solver's identity/version exactly once per run.
fn log_solver_identity_once(scfg: &solver::SolverConfig, call: &solver::SolverCall) {
    static LOGGED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if LOGGED.swap(true, Ordering::Relaxed) {
        return;
    }
    eprintln!(
        "[solver] {} kind={} identity={} (further solver calls are not re-logged)",
        scfg.describe(),
        call.kind.as_str(),
        call.reply.identity.as_deref().unwrap_or("unknown")
    );
}

async fn capture(
    cfg: &Config,
    job: &Job,
    ws_url: &str,
    boot_engine: &Arc<std::sync::Mutex<Option<String>>>,
    hints: &AttemptHints,
    wall: Duration,
) -> Result<PageCapture, AttemptError> {
    let mut cdp = cdp::CdpClient::connect(ws_url)
        .await
        .map_err(|e| AttemptError::transport(format!("CDP connect: {e:#}")))?;
    // KYVELIX-WKA84: every inner budget is capped by the attempt's own wall, so
    // a bounded solver retry cannot sit in a readiness poll for the per-URL
    // deadline. For an ordinary attempt `wall` is `--timeout-ms` + 5 s, which
    // leaves these values exactly as they were before this wave.
    let io_budget = cfg.timeout.min(wall);
    cdp.set_timeouts(io_budget, io_budget + Duration::from_secs(2));

    for method in ["Runtime.enable", "Page.enable", "Network.enable"] {
        let _ = cdp.call(method, json!({}), None).await;
    }

    // KYVELIX-WKA93: session and solver cookies are restored AFTER the target
    // exists and on ITS session — see the `Network.setCookies` block below
    // `Target.attachToTarget`. They used to be set here, at browser level,
    // before `Target.createTarget`: `Network.*` resolves a session-less call to
    // the *active* target (empty at boot), so the cookies landed in a NetState
    // key `""` while the new target's jar — the one the document request reads
    // — stayed empty. Restore was a silent no-op for every navigation.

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

    // KYVELIX-WKA93: cookie restore, session-scoped and before the first
    // request. `Network.setCookies` addresses the attached target's own
    // cookie jar — the exact jar `Page.navigate` builds its `Cookie` header
    // from — so a restored session now actually reaches the site. (Session
    // JSON is the CDP `Network.getAllCookies` shape, which `setCookies`
    // accepts as-is.)
    // KYVELIX-WKA111 P1-21: keep the array this engine was given, so the
    // harvest can tell a page's deletion (restored but gone) from a cookie
    // this engine never had (another URL's jar, which must survive).
    let mut restored_cookies: Vec<Value> = Vec::new();
    if let Some(dir) = &cfg.session_dir {
        if let Some(cookies) = session::load_cookies(dir, &job.host) {
            let restored = cookies.len();
            let _ = cdp
                .call(
                    "Network.setCookies",
                    json!({ "cookies": cookies.clone() }),
                    Some(sid),
                )
                .await;
            restored_cookies = cookies;
            if restored > 0 {
                eprintln!("[session] host={} cookies restored={}", job.host, restored);
            }
        }
    }

    // KYVELIX-WKA74: solver-imported cookies are set after the session restore
    // (so they win for the same name/domain/path — the solver just proved they
    // work) and on the same target session, so they apply to the document this
    // target is about to load.
    if !hints.cookies.is_empty() {
        let _ = cdp
            .call(
                "Network.setCookies",
                json!({ "cookies": &hints.cookies }),
                Some(sid),
            )
            .await;
    }

    // KYVELIX-WKA74: a solver that reported its own user agent is replayed
    // through `Emulation.setUserAgentOverride` before the document loads, so
    // the anti-bot cookie the solver earned stays valid against the UA.
    if let Some(ua) = &hints.user_agent {
        let _ = cdp
            .call(
                "Emulation.setUserAgentOverride",
                json!({ "userAgent": ua }),
                Some(sid),
            )
            .await;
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
    // KYVELIX-WKA74 (`solver:html`): when the solver's own document is in hand,
    // commit it with `Page.setDocumentContent` (the same primitive Puppeteer's
    // `setContent` uses) instead of navigating, then run the *same*
    // `Kyvelix.ready` + `Kyvelix.extract` pipeline as a real capture. Nothing
    // is re-parsed by the CLI.
    let (nav_status, nav_retry_after) = if let Some(html) = &hints.html {
        let frame_id = cdp
            .call("Page.getFrameTree", json!({}), Some(sid))
            .await
            .ok()
            .and_then(|v| {
                v.get("frameTree")
                    .and_then(|f| f.get("frame"))
                    .and_then(|f| f.get("id"))
                    .and_then(Value::as_str)
                    .map(str::to_string)
            });
        let Some(frame_id) = frame_id else {
            return Err(AttemptError::transport(
                "solver html: Page.getFrameTree returned no frame id",
            ));
        };
        cdp.call(
            "Page.setDocumentContent",
            json!({ "frameId": frame_id, "html": html }),
            Some(sid),
        )
        .await
        .map_err(|e| AttemptError::transport(format!("Page.setDocumentContent: {e:#}")))?;
        (hints.status.unwrap_or(0), None)
    } else {
        let nav = cdp
            .call_collecting(
                "Page.navigate",
                json!({ "url": job.url }),
                Some(sid),
                io_budget,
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
        cdp::document_status(&nav.events)
    };
    // A committed solver document has no navigation to wait for; the readiness
    // loop is still how the engine reports that extraction is safe, but a dead
    // document must not burn the attempt's wall (WKA84: 5 s is plenty for a
    // committed `Page.setDocumentContent`, 8 s max for a bounded retry).
    let ready_budget = if hints.html.is_some() {
        io_budget.min(Duration::from_secs(5))
    } else {
        io_budget
    };

    // Readiness: `Kyvelix.ready` answers from the Rust arena (no JS
    // materialization) and reports `textfirst` for a tier-0 skip, which is
    // ready by construction.
    let mut textfirst_skipped = false;
    let mut first_text_ms = 0.0f64;
    // KYVELIX-WKA163: the visibility pass's skip reason for this navigation.
    let mut vis_skip: Option<String> = None;
    let mut consecutive_errors = 0u32;
    // KYVELIX-WKA111 P0-3: preserve the terminal readiness reason instead of
    // discarding it (a `deadline`/error exit still reaches extraction, and the
    // operator must be able to see why).
    let mut ready_reason: Option<String> = None;
    // KYVELIX-WKA139 (WKA133 GAP B): the same per-document stop record the poll
    // now carries, kept as the FALLBACK for the extract reply. Only the small
    // stop fields are copied — never the polled `text`, so a page's text is not
    // duplicated per attempt (WKA128 P1-16).
    let mut ready_stop: Option<StopRecord> = None;
    loop {
        match cdp.call("Kyvelix.ready", json!({}), Some(sid)).await {
            Ok(v) => {
                consecutive_errors = 0;
                if let Some(r) = v.get("reason").and_then(Value::as_str) {
                    if !r.is_empty() {
                        ready_reason = Some(r.to_string());
                    }
                }
                if let Some(s) = StopRecord::from_reply(&v) {
                    ready_stop = Some(s);
                }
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
                    ready_reason = Some("ready-probe-failed".to_string());
                    break;
                }
            }
        }
        if nav_start.elapsed() >= ready_budget {
            ready_reason = Some("deadline".to_string());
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
        // KYVELIX-WKA163: the visibility pass's skip reason, verbatim. The
        // engine always emits the key; `null` means "no skip" and stays `None`.
        if let Some(s) = stats.get("skip").and_then(Value::as_str) {
            vis_skip = Some(s.to_string());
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

    // KYVELIX-WKA111 P0-3: bounded post-ready settle for **thin/placeholder**
    // pages. Readiness means "the document is committed and its modules ran",
    // not "the data arrived": a shell that renders "Loading" and fills itself
    // from a `setTimeout`/`fetch` 100–600 ms later was extracted empty. Only a
    // page whose visible text is still below the usable floor pays: the loop
    // polls one cheap `Runtime.evaluate` (which also pumps the timer/job queue)
    // and stops as soon as the text stops being thin or the budget expires.
    // There is no global sleep, and a tier-0 skip never settles (its text is
    // authoritative by construction).
    let settle = if textfirst_skipped {
        Some(SettleRecord {
            ms: 0.0,
            mutations: 0,
            reason: "tier0",
        })
    } else {
        let thin = facts.as_ref().map(|f| f.text_len).unwrap_or(0) < cfg.usable_min_chars;
        if thin && !cfg.settle_budget.is_zero() {
            Some(settle_thin_page(&mut cdp, sid, cfg.settle_budget, cfg.usable_min_chars).await)
        } else {
            None
        }
    };

    // KYVELIX-WKA111 P1-22: session persistence must never fail silently —
    // a write that could not land becomes this URL's `session_error`.
    let mut session_error: Option<String> = None;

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
            .and_then(|v| {
                v.get("result")
                    .and_then(|r| r.get("value"))
                    .and_then(Value::as_bool)
            })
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
        .filter(|u| !u.is_empty() && !u.starts_with("about:"))
        .unwrap_or(job.url.as_str())
        .to_string();
    // KYVELIX-WKA65: crawl discovery. The anchors come out of the same
    // `Kyvelix.extract` reply the text came from (no extra engine work), and
    // nothing is parsed at `--depth 0`.
    let links = match cfg.crawl.as_ref() {
        Some(c) => crawl::discover_links(&extract, &final_url, c.selector.as_ref()),
        None => Vec::new(),
    };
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
    } // The JS probe's status wins when it answered (it reads the same timing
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
        // KYVELIX-WKA93: one dropped `Network.getAllCookies` used to lose this
        // capture's cookies with no trace at all. One bounded retry, and a
        // loud `[session]` line when the harvest really failed, so a
        // completeness gap can never again look like "nothing to save".
        let mut harvest: Option<Vec<Value>> = None;
        for attempt in 0..2u8 {
            match cdp
                .call("Network.getAllCookies", json!({}), Some(sid))
                .await
            {
                Ok(v) => {
                    if let Some(arr) = v.get("cookies").and_then(Value::as_array) {
                        harvest = Some(arr.clone());
                        break;
                    }
                    if attempt == 1 {
                        eprintln!(
                            "[session] host={} cookie harvest returned no cookie array",
                            job.host
                        );
                    }
                }
                Err(e) => {
                    if attempt == 1 {
                        eprintln!("[session] host={} cookie harvest failed: {e:#}", job.host);
                    }
                }
            }
        }
        if let Some(arr) = harvest {
            // KYVELIX-WKA111 P1-21: the harvest is THIS engine's jar, and the
            // cookies it was given but no longer has are deletions the page
            // made (a logout); `restored_cookies` is what lets the save tell
            // those apart from another URL's cookie. P1-22: a failed write is
            // reported, not swallowed.
            let saved = session::save_cookies(dir, &job.host, &arr, &restored_cookies);
            eprintln!(
                "[session] host={} cookies harvested={} stored={} removed={} write_ok={}",
                job.host,
                arr.len(),
                saved.stored,
                saved.removed,
                saved.write_ok
            );
            if !saved.write_ok {
                session_error = Some(format!(
                    "cookie session write failed ({} harvested, {} stored)",
                    arr.len(),
                    saved.stored
                ));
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
                if !session::save_session_storage_origin(
                    dir,
                    &job.host,
                    &origin.serialize(),
                    &entries,
                ) {
                    session_error = Some(format!(
                        "sessionStorage write failed for {}",
                        origin.serialize()
                    ));
                }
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
        links,
        ready_reason,
        settle,
        stop: StopRecord::resolve(&extract, ready_stop.as_ref()),
        session_error,
        vis_skip,
    })
}

/// KYVELIX-WKA111 P0-3: one cheap signature of the page's visible text — its
/// length and a short prefix. Evaluating this **pumps** the page's timer/job
/// queue (every `Runtime.evaluate` does), which is what lets a `setTimeout`
/// callback scheduled for 100–600 ms run inside the settle window.
const SETTLE_SIGNATURE_EXPR: &str = "(() => { try { const b = document.body; const t = b ? (b.innerText || '') : ''; return t.length + ':' + t.slice(0, 96); } catch (e) { return 'err'; } })()";

/// Visible length parsed from [`SETTLE_SIGNATURE_EXPR`] (`None` when the page
/// answered `err` or something unexpected).
fn signature_len(sig: &str) -> Option<usize> {
    let (len, _) = sig.split_once(':')?;
    len.trim().parse::<usize>().ok()
}

/// KYVELIX-WKA111 P0-3: the bounded thin-page settle.
///
/// Polls [`SETTLE_SIGNATURE_EXPR`] every [`SETTLE_POLL`] until the visible text
/// reaches `min_chars` (`reason: "content"`), the page stops answering
/// (`"probe-failed"`), or `budget` expires (`"budget"`). It never sleeps when
/// the page was already textual, and it never runs for a tier-0 skip.
async fn settle_thin_page(
    cdp: &mut cdp::CdpClient,
    sid: &str,
    budget: Duration,
    min_chars: usize,
) -> SettleRecord {
    let started = Instant::now();
    let mut rec = SettleRecord {
        ms: 0.0,
        mutations: 0,
        reason: "budget",
    };
    let Some(mut last) = settle_signature(cdp, sid).await else {
        rec.reason = "probe-failed";
        rec.ms = started.elapsed().as_secs_f64() * 1000.0;
        return rec;
    };
    while started.elapsed() < budget {
        tokio::time::sleep(SETTLE_POLL).await;
        let Some(sig) = settle_signature(cdp, sid).await else {
            rec.reason = "probe-failed";
            break;
        };
        if sig != last {
            rec.mutations += 1;
            last = sig;
        }
        if signature_len(&last)
            .map(|n| n >= min_chars)
            .unwrap_or(false)
        {
            rec.reason = "content";
            break;
        }
    }
    rec.ms = started.elapsed().as_secs_f64() * 1000.0;
    rec
}

/// One [`SETTLE_SIGNATURE_EXPR`] evaluation (`None` on any engine failure).
async fn settle_signature(cdp: &mut cdp::CdpClient, sid: &str) -> Option<String> {
    let r = cdp
        .call(
            "Runtime.evaluate",
            json!({ "expression": SETTLE_SIGNATURE_EXPR, "returnByValue": true }),
            Some(sid),
        )
        .await
        .ok()?;
    r.get("result")?.get("value")?.as_str().map(str::to_string)
}

/// KYVELIX-WKA128 P1-16: the run's counters, folded in as each URL finishes.
///
/// The summary used to be computed from `&[ScrapeResult]`, which forced the
/// driver to retain every record — `text`, the `json` payload and the link
/// diagnostics — until the last URL was in. Every number the summary reports is
/// a counter or a percentile sample, so the driver now folds each record in as
/// it arrives and drops it. The only per-URL arrays kept are the percentile
/// samples (`t_first_text_ms` and the solver timings), 8 bytes each by design.
#[derive(Default)]
struct RunStats {
    urls: usize,
    by_status: BTreeMap<String, usize>,
    /// The historical `reason` histogram (folded at its first `:` — the
    /// durability gate asserts it).
    by_block_class: BTreeMap<String, usize>,
    /// KYVELIX-WKA111: the normalized semantic class (`block_class`).
    by_block_semantic: BTreeMap<String, usize>,
    /// KYVELIX-WKA111 P0-4: `usable + empty + incomplete + http_failure ==
    /// ok_transport` by construction.
    by_outcome: BTreeMap<String, usize>,
    t_first: Vec<f64>,
    text_bytes: usize,
    retries: usize,
    errors: usize,
    blocked: usize,
    ok_transport: usize,
    peak_rss_kb: u64,
    /// KYVELIX-WKA139: how each URL's extraction lane stopped (the stable enum),
    /// plus how many shipped text the engine flagged as `partial`.
    by_stop_reason: BTreeMap<String, usize>,
    partial_records: usize,
    // ---- KYVELIX-WKA74/WKA84 solver counters -----------------------------
    solver_calls: usize,
    solver_challenges: usize,
    solver_resolved: usize,
    solver_by_provenance: BTreeMap<String, usize>,
    solver_ms: Vec<f64>,
    solver_retries_skipped: usize,
    solver_retry_ms: Vec<f64>,
}

impl RunStats {
    /// Fold one finished record into the counters. This is the **only** place a
    /// finished record is read on the summary path, so nothing downstream of it
    /// has to keep the payload alive.
    fn observe(&mut self, r: &ScrapeResult) {
        self.urls += 1;
        *self.by_status.entry(r.status.to_string()).or_insert(0) += 1;
        if let Some(reason) = &r.reason {
            let class = reason.split(':').next().unwrap_or(reason.as_str());
            *self.by_block_class.entry(class.to_string()).or_insert(0) += 1;
        }
        if let Some(class) = r.block_class() {
            *self.by_block_semantic.entry(class.to_string()).or_insert(0) += 1;
        }
        if r.error.is_some() {
            self.errors += 1;
        }
        if r.blocked && r.error.is_none() {
            self.blocked += 1;
        }
        if r.error.is_none() && !r.blocked {
            self.ok_transport += 1;
        }
        *self
            .by_outcome
            .entry(r.outcome().as_str().to_string())
            .or_insert(0) += 1;
        if r.error.is_none() && r.t_first_text_ms > 0.0 {
            self.t_first.push(r.t_first_text_ms);
        }
        // KYVELIX-WKA111: text statistics are content statistics. A blocked
        // page contributes no text (its emitted text is empty by contract);
        // the guard makes that explicit so a future path cannot count it.
        if !r.blocked {
            self.text_bytes += r.text.len();
        }
        self.retries += r.attempts.saturating_sub(1);
        self.peak_rss_kb = self.peak_rss_kb.max(r.rss_hwm_kb);
        // KYVELIX-WKA139: the stop histogram is what makes a determinism gate
        // (WKA131 G2) readable from the summary alone, not only per record.
        *self
            .by_stop_reason
            .entry(r.stop.reason.as_str().to_string())
            .or_insert(0) += 1;
        if r.stop.partial == Some(true) {
            self.partial_records += 1;
        }
        if let Some(rec) = r.solver.as_ref() {
            if rec.called() {
                self.solver_calls += 1;
                self.solver_ms.push(rec.solver_ms);
            }
            // KYVELIX-WKA84: how often the cross-family retry was skipped, and
            // what the retries that did run cost.
            if rec.retry_skipped.is_some() {
                self.solver_retries_skipped += 1;
            }
            if rec.retry_ms > 0.0 {
                self.solver_retry_ms.push(rec.retry_ms);
            }
            if rec.challenge_before.is_some() {
                self.solver_challenges += 1;
            }
            if rec.succeeded() {
                self.solver_resolved += 1;
            }
            *self
                .solver_by_provenance
                .entry(rec.used.to_string())
                .or_insert(0) += 1;
        }
    }

    /// KYVELIX-WKA74/WKA75: solver counters for the summary line.
    ///
    /// `challenges` is how many URLs entered the solver flow, and `resolved` is
    /// how many of those became content (`success_rate` is `resolved /
    /// challenges`). A Camoucat solve costs ~10 s; the solver's time is inside
    /// each record's `elapsed_ms` (it is real wall time for that URL) and is
    /// summarised here, so a slow solver can never look free.
    fn solver_summary(&self) -> Value {
        let rate = if self.solver_challenges == 0 {
            0.0
        } else {
            self.solver_resolved as f64 / self.solver_challenges as f64
        };
        // `f64::sum` folds from `-0.0`, so an empty sum would print as `-0.0`;
        // a run with no solver call must report a clean `0.0`.
        let total: f64 = self.solver_ms.iter().fold(0.0, |acc, v| acc + v);
        json!({
            "calls": self.solver_calls,
            "challenges": self.solver_challenges,
            "resolved": self.solver_resolved,
            "success_rate": round3(rate),
            "by_provenance": self.solver_by_provenance,
            "solver_ms_total": round3(total),
            "p50_solver_ms": round3(percentile(&self.solver_ms, 50.0)),
            "max_solver_ms": round3(percentile(&self.solver_ms, 100.0)),
            "retries_skipped": self.solver_retries_skipped,
            "p50_retry_ms": round3(percentile(&self.solver_retry_ms, 50.0)),
        })
    }

    /// Final summary line.
    fn summary(
        &self,
        rotations: usize,
        wall_ms: f64,
        crawl_stats: Option<&crawl::CrawlStats>,
        crawl_cfg: Option<&crawl::CrawlConfig>,
        solver_configured: bool,
        tree_peak_kb: u64,
    ) -> Value {
        // KYVELIX-WKA128 P1-17: keep the historical figure, but name it. It is
        // the max of **separate** high-water marks (the busiest single engine,
        // and this process), which understates a run whose engines overlapped.
        let mut peak_rss_kb = self.peak_rss_kb;
        let self_hwm = session::self_vm_hwm_kb().unwrap_or(0);
        peak_rss_kb = peak_rss_kb.max(self_hwm);
        let count = |o: Outcome| self.by_outcome.get(o.as_str()).copied().unwrap_or(0);
        let (usable, empty, incomplete, http_failure) = (
            count(Outcome::Usable),
            count(Outcome::Empty),
            count(Outcome::Incomplete),
            count(Outcome::HttpFailure),
        );
        // KYVELIX-WKA139: seed the stop histogram with every enum value before
        // folding the counters in (see the `by_stop_reason` key below).
        let mut by_stop_reason: BTreeMap<String, usize> = StopReason::ALL
            .iter()
            .map(|r| (r.as_str().to_string(), 0usize))
            .collect();
        for (k, v) in &self.by_stop_reason {
            by_stop_reason.insert(k.clone(), *v);
        }
        let mut out = json!({
            "summary": true,
            "urls": self.urls,
            // `ok` keeps its historical meaning — a document arrived and the site
            // did not refuse us — because the WKA88 durability gate asserts it.
            // It is NOT a usable-output count: read `usable` (or `by_outcome`) for
            // that. `ok_transport` spells the same number out for new consumers.
            "ok": self.ok_transport,
            "ok_transport": self.ok_transport,
            "usable": usable,
            "empty": empty,
            "incomplete": incomplete,
            "http_failure": http_failure,
            "by_outcome": self.by_outcome,
            "errors": self.errors,
            "blocked": self.blocked,
            "by_status": self.by_status,
            "by_block_class": self.by_block_class,
            "by_block_semantic": self.by_block_semantic,
            "text_bytes": self.text_bytes,
            "p50_t_first_text_ms": round3(percentile(&self.t_first, 50.0)),
            "p95_t_first_text_ms": round3(percentile(&self.t_first, 95.0)),
            "retries": self.retries,
            "proxy_rotations": rotations,
            // KYVELIX-WKA139: every enum value is present (0 when it never
            // occurred), so a reviewer can grep `by_stop_reason.<value>` and get
            // an answer instead of a missing key; `partial_records` counts the
            // URLs whose shipped text the engine flagged `partial`.
            "by_stop_reason": by_stop_reason,
            "partial_records": self.partial_records,
            // KYVELIX-WKA128 P1-17: `peak_rss_mb` is the **single-process max**
            // (the busiest engine's `VmHWM` or this process's, whichever is
            // larger); `peak_tree_rss_mb` is the sampled peak of the whole
            // process tree — the CLI plus every engine alive at that instant —
            // which is the figure that describes the host's real cost while
            // workers overlap. `peak_rss_kind` names the old one explicitly so
            // no dashboard can mistake it for the concurrent peak again.
            "peak_rss_mb": round3(peak_rss_kb as f64 / 1024.0),
            "peak_rss_kind": "single-process-max",
            "peak_tree_rss_mb": round3(tree_peak_kb as f64 / 1024.0),
            "elapsed_ms": round3(wall_ms),
        });
        // KYVELIX-WKA65: the crawl block appears only in crawl mode, so a plain
        // run's summary carries no crawl key at all. (KYVELIX-WKA139 added
        // `by_stop_reason`/`partial_records` unconditionally, so the summary line
        // is no longer byte-identical to WKA39/WKA42 — every other key is.)
        if let (Some(stats), Some(cfg), Some(o)) = (crawl_stats, crawl_cfg, out.as_object_mut()) {
            o.insert("crawl".to_string(), stats.to_json(cfg));
        }
        // KYVELIX-WKA74: the solver block appears only when a solver is configured,
        // so an unsolved run carries no solver key.
        if solver_configured {
            if let Some(o) = out.as_object_mut() {
                o.insert("solver".to_string(), self.solver_summary());
            }
        }
        out
    }
}

/// Test-only view of the same summary from a retained slice. The driver itself
/// folds records through [`RunStats::observe`] and never keeps them (WKA128
/// P1-16), so this exists to keep the historical assertions honest.
#[cfg(test)]
fn summarize(
    results: &[ScrapeResult],
    rotations: usize,
    wall_ms: f64,
    crawl_stats: Option<&crawl::CrawlStats>,
    crawl_cfg: Option<&crawl::CrawlConfig>,
    solver_configured: bool,
) -> Value {
    let mut stats = RunStats::default();
    for r in results {
        stats.observe(r);
    }
    stats.summary(
        rotations,
        wall_ms,
        crawl_stats,
        crawl_cfg,
        solver_configured,
        0,
    )
}

/// Test-only: the same solver block computed from a retained slice (the
/// driver folds the solver counters through [`RunStats::observe`]).
#[cfg(test)]
fn solver_summary(results: &[ScrapeResult]) -> Value {
    let mut stats = RunStats::default();
    for r in results {
        stats.observe(r);
    }
    stats.solver_summary()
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

    /// KYVELIX-WKA65: one canonical `ScrapeArgs` for the CLI-level tests; the
    /// crawl flags all start at "off", which is also the byte-identical
    /// default the guardrail requires.
    fn base_args() -> ScrapeArgs {
        ScrapeArgs {
            urls: vec![],
            urls_file: None,
            concurrency: 2,
            per_host: 1,
            delay_ms: 0,
            timeout_ms: 1000,
            retries: 1,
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
            keep_results: false,
            metrics_detail: false,
            max_text_chars: 0,
            settle_ms: 900,
            usable_min_chars: DEFAULT_USABLE_MIN_CHARS,
            follow: None,
            depth: 0,
            max_pages: 0,
            max_frontier: 4096,
            dedupe: false,
            no_dedupe: false,
            allow_host: vec![],
            deny_host: vec![],
            same_path_prefix: None,
            follow_selector: None,
            follow_error_status: false,
            solver_url: None,
            solver_cmd: None,
            solver_timeout_ms: solver::DEFAULT_TIMEOUT_MS,
            solver_retry_timeout_ms: solver::DEFAULT_RETRY_TIMEOUT_MS,
            solver_max: solver::DEFAULT_MAX_CALLS,
            solver_send_session: false,
        }
    }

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
            Job::seed("https://a.test/1".into(), "a.test".into()),
            Job::seed("https://b.test/1".into(), "b.test".into()),
            Job::seed("https://a.test/2".into(), "a.test".into()),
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

    // ---- KYVELIX-WKA65: crawl mode ---------------------------------------

    #[test]
    fn wka65_crawl_is_off_by_default_and_adds_no_jsonl_fields() {
        let cfg = Config::from_args(&base_args()).unwrap();
        assert!(
            cfg.crawl.is_none(),
            "--depth 0 (the default) must not build a crawler"
        );
        let mk = |crawl: Option<CrawlRecord>| ScrapeResult {
            url: "https://a.test/".into(),
            final_url: "https://a.test/".into(),
            status: 200,
            blocked: false,
            reason: None,
            text: "hi".into(),
            text_len: 2,
            block_page_text: None,
            retry_after_ms: None,
            payload_quarantined: false,
            ready_reason: None,
            settle: None,
            stop: StopRecord::default(),
            skip: None,
            session_error: None,
            usable_min_chars: DEFAULT_USABLE_MIN_CHARS,
            payload_text: false,
            json: None,
            t_first_text_ms: 1.0,
            elapsed_ms: 2.0,
            engine: "quickjs".into(),
            engine_reason: String::new(),
            error: None,
            attempts: 1,
            proxy: None,
            proxy_rotations: 0,
            rss_hwm_kb: 0,
            links: Vec::new(),
            crawl,
            solver: None,
        };
        // Plain record: not one crawl key anywhere.
        let plain = mk(None).to_json();
        for key in [
            "depth",
            "parent_url",
            "site_host",
            "links_found",
            "links_followed",
            "skipped_links",
            "skipped_total",
            "followed_links",
            "links_truncated",
        ] {
            assert!(
                plain.get(key).is_none(),
                "--depth 0 must not emit {key}: {plain}"
            );
        }
        // Crawl record: the documented fields, with reasons.
        let crawl = mk(Some(CrawlRecord {
            depth: 1,
            parent_url: Some("https://a.test/".into()),
            site_host: "a.test".into(),
            links_found: 3,
            followed: vec!["https://a.test/a".into()],
            skipped: vec![
                SkippedLink {
                    url: "mailto:x@y".into(),
                    reason: crawl::SKIP_SCHEME,
                },
                SkippedLink {
                    url: "https://a.test/a#frag".into(),
                    reason: crawl::SKIP_DEDUPE,
                },
            ],
        }))
        .to_json();
        assert_eq!(crawl["depth"], 1);
        assert_eq!(crawl["parent_url"], "https://a.test/");
        assert_eq!(crawl["links_found"], 3);
        assert_eq!(crawl["links_followed"], 1);
        assert_eq!(crawl["skipped_total"], 2);
        assert_eq!(crawl["skipped_links"][0]["reason"], "unsupported-scheme");
        assert_eq!(crawl["skipped_links"][1]["reason"], "dedupe");
        assert_eq!(crawl["links_truncated"], false);
    }

    #[test]
    fn wka65_enqueue_keeps_fifo_order_and_registers_new_hosts() {
        // Seeds: two pages on a.test.
        let mut jobs = vec![
            Job::seed("https://a.test/1".into(), "a.test".into()),
            Job::seed("https://a.test/2".into(), "a.test".into()),
        ];
        let mut sched = Sched::new(&jobs);
        assert_eq!(sched.pending, 2);
        // A depth-1 page discovered on host B registers its own bucket.
        sched.enqueue(
            &mut jobs,
            Job {
                url: "https://b.test/x".into(),
                host: "b.test".into(),
                depth: 1,
                parent_url: Some("https://a.test/1".into()),
                site_host: "a.test".into(),
            },
        );
        assert_eq!(
            sched.hosts,
            vec!["a.test".to_string(), "b.test".to_string()]
        );
        assert_eq!(sched.queues[1].len(), 1);
        assert_eq!(sched.pending, 3);
        // Breadth-first within a host: FIFO, and a new depth-1 URL joins the
        // back of the queue behind everything already waiting.
        sched.enqueue(
            &mut jobs,
            Job {
                url: "https://a.test/3".into(),
                host: "a.test".into(),
                depth: 1,
                parent_url: Some("https://a.test/1".into()),
                site_host: "a.test".into(),
            },
        );
        assert_eq!(sched.queues[0].len(), 3);
        // Start order: host A's own FIFO (1 then 2 then 3, so a depth-1 URL
        // never overtakes a queued depth-1 URL of the same host), interleaved
        // with host B by the round-robin cursor.
        let mut order: Vec<(String, String)> = Vec::new();
        while let Some((idx, host)) = sched.pick(4, 4, Duration::ZERO) {
            order.push((jobs[idx].url.clone(), host));
        }
        assert_eq!(
            order,
            vec![
                ("https://a.test/1".to_string(), "a.test".to_string()),
                ("https://b.test/x".to_string(), "b.test".to_string()),
                ("https://a.test/2".to_string(), "a.test".to_string()),
                ("https://a.test/3".to_string(), "a.test".to_string()),
            ],
            "breadth-first within a host, level-interleaved across hosts"
        );
        assert_eq!(sched.pending, 0);
        assert_eq!(sched.inflight, 4);
    }

    #[test]
    fn wka65_per_host_cap_and_delay_gate_hold_across_the_crawl() {
        let jobs = vec![
            Job::seed("https://a.test/1".into(), "a.test".into()),
            Job::seed("https://a.test/2".into(), "a.test".into()),
            Job::seed("https://b.test/1".into(), "b.test".into()),
        ];
        let mut sched = Sched::new(&jobs);
        // --per-host 1 --concurrency 4: one request per host in flight, but
        // both hosts run together (the per-host limit is per host, not global).
        let (_, h1) = sched.pick(4, 1, Duration::ZERO).unwrap();
        let (_, h2) = sched.pick(4, 1, Duration::ZERO).unwrap();
        assert_ne!(h1, h2, "two hosts may run concurrently");
        assert!(
            sched.pick(4, 1, Duration::ZERO).is_none(),
            "a.test already has its one slot"
        );
        assert_eq!(sched.inflight, 2);
        assert_eq!(sched.pending, 1);

        // The global cap still applies.
        let jobs2 = vec![
            Job::seed("https://a.test/1".into(), "a.test".into()),
            Job::seed("https://b.test/1".into(), "b.test".into()),
        ];
        let mut sched2 = Sched::new(&jobs2);
        assert!(sched2.pick(1, 1, Duration::ZERO).is_some());
        assert!(
            sched2.pick(1, 1, Duration::ZERO).is_none(),
            "--concurrency 1"
        );

        // The --delay-ms window gates the next start on that host.
        let jobs3 = vec![
            Job::seed("https://c.test/1".into(), "c.test".into()),
            Job::seed("https://c.test/2".into(), "c.test".into()),
        ];
        let mut sched3 = Sched::new(&jobs3);
        assert!(sched3.pick(4, 4, Duration::ZERO).is_some());
        assert!(
            sched3.pick(4, 4, Duration::from_millis(50)).is_none(),
            "the host's delay window has not elapsed"
        );
        // KYVELIX-WKA128: the window is a real clock, so wait it out instead of
        // clearing `host_last` by hand (the P1-19 eligible index is maintained
        // from that field, and a white-box reset would test nothing real).
        std::thread::sleep(Duration::from_millis(60));
        assert!(
            sched3.pick(4, 4, Duration::from_millis(50)).is_some(),
            "an elapsed window (or a fresh host) is startable"
        );
    }

    #[test]
    fn wka65_crawl_flags_parse_and_validate() {
        use clap::Parser;
        let cli = crate::cli::Cli::parse_from([
            "kyvelix",
            "scrape",
            "https://a.test/",
            "--follow",
            "all",
            "--allow-host",
            "*.a.test",
            "--depth",
            "2",
            "--max-pages",
            "10",
            "--max-frontier",
            "64",
            "--no-dedupe",
            "--deny-host",
            "private.a.test",
            "--same-path-prefix",
            "/docs",
        ]);
        let Some(ScrapeCommand::Scrape(args)) = cli.command else {
            panic!("scrape subcommand not parsed");
        };
        assert_eq!(args.follow.as_deref(), Some("all"));
        assert_eq!(args.depth, 2);
        assert_eq!(args.max_pages, 10);
        assert_eq!(args.max_frontier, 64);
        assert!(args.no_dedupe && !args.dedupe);
        assert_eq!(args.allow_host, vec!["*.a.test".to_string()]);
        assert_eq!(args.deny_host, vec!["private.a.test".to_string()]);
        assert_eq!(args.same_path_prefix.as_deref(), Some("/docs"));
        let cfg = Config::from_args(&args).unwrap();
        let crawl = cfg.crawl.expect("crawl mode");
        assert_eq!(crawl.mode, crawl::FollowMode::All);
        assert_eq!(crawl.max_depth, 2);
        assert!(!crawl.dedupe, "--no-dedupe wins over the default");
        // `--dedupe` is the explicit on switch (default is on anyway).
        let cli = crate::cli::Cli::parse_from(["kyvelix", "scrape", "https://a.test/", "--dedupe"]);
        let Some(ScrapeCommand::Scrape(args)) = cli.command else {
            panic!();
        };
        assert!(args.dedupe && !args.no_dedupe);

        // An unknown mode is a clap error; `--follow all` without an
        // allow-list and `--follow` at `--depth 0` are config errors.
        assert!(crate::cli::Cli::try_parse_from([
            "kyvelix",
            "scrape",
            "https://a.test/",
            "--follow",
            "sideways"
        ])
        .is_err());
        let mut bad = base_args();
        bad.follow = Some("all".into());
        bad.depth = 1;
        // `.err()` rather than `.expect_err()`: `Config` is not `Debug` (it holds
        // a non-Debug proxy cursor), and the error is what this asserts on.
        let err = Config::from_args(&bad)
            .err()
            .expect("--follow all needs --allow-host");
        assert!(err.to_string().contains("--allow-host"), "{err}");
        let mut bad = base_args();
        bad.follow = Some("same-host".into());
        let err = Config::from_args(&bad)
            .err()
            .expect("--follow needs a --depth");
        assert!(err.to_string().contains("--depth"), "{err}");
        // `--follow-selector` needs `--follow selector`, which needs one.
        let mut bad = base_args();
        bad.depth = 1;
        bad.follow = Some("selector".into());
        assert!(Config::from_args(&bad).is_err());
        let mut ok = base_args();
        ok.depth = 1;
        ok.follow = Some("selector".into());
        ok.follow_selector = Some(".next".into());
        assert!(Config::from_args(&ok).unwrap().crawl.is_some());
    }

    #[test]
    fn wka65_summary_reports_the_crawl_block_only_in_crawl_mode() {
        let results: Vec<ScrapeResult> = Vec::new();
        let plain = summarize(&results, 0, 1.0, None, None, false);
        assert!(plain.get("crawl").is_none());
        let cfg = crawl::CrawlOptions {
            follow: Some("same-host".into()),
            depth: 2,
            max_pages: 5,
            dedupe: true,
            max_frontier: 16,
            allow: vec![],
            deny: vec![],
            path_prefix: None,
            selector: None,
            follow_error_status: false,
        }
        .build()
        .unwrap()
        .unwrap();
        let mut stats = crawl::CrawlStats::default();
        stats.pages = 3;
        stats.followed = 2;
        stats.by_depth.insert(0, 1);
        stats.by_depth.insert(1, 2);
        stats.skipped.insert("dedupe".into(), 4);
        let s = summarize(&results, 0, 1.0, Some(&stats), Some(&cfg), false);
        assert_eq!(s["crawl"]["mode"], "same-host");
        assert_eq!(s["crawl"]["depth"], 2);
        assert_eq!(s["crawl"]["pages"], 3);
        assert_eq!(s["crawl"]["followed"], 2);
        assert_eq!(s["crawl"]["by_depth"]["1"], 2);
        assert_eq!(s["crawl"]["skipped_by_reason"]["dedupe"], 4);
        assert_eq!(s["crawl"]["stopped"], "exhausted");
    }

    #[test]
    fn proxy_rotation_is_round_robin_and_proxy_on_block_starts_direct() {
        let mut base = base_args();
        base.proxies = vec!["http://p1:1".into(), "http://p2:2".into()];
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
        let mut args = base_args();
        args.concurrency = 1;
        args.retries = 3;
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
            links: Vec::new(),
            ready_reason: None,
            settle: None,
            stop: StopRecord::default(),
            vis_skip: None,
            session_error: None,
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
            block_page_text: None,
            retry_after_ms: None,
            payload_quarantined: false,
            ready_reason: None,
            settle: None,
            stop: StopRecord::default(),
            skip: None,
            session_error: None,
            usable_min_chars: DEFAULT_USABLE_MIN_CHARS,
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
            links: Vec::new(),
            crawl: None,
            solver: None,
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
        let s = summarize(&results, 2, 12.5, None, None, false);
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

    // ---- KYVELIX-WKA111: the blocked-page JSONL contract ---------------

    /// A record as the emission funnel builds it (`text` already empty for a
    /// blocked page; the prose, if any, is in `block_page_text`).
    fn mk_result(
        url: &str,
        status: u16,
        blocked: bool,
        reason: Option<&str>,
        text: &str,
    ) -> ScrapeResult {
        ScrapeResult {
            url: url.into(),
            final_url: url.into(),
            status,
            blocked,
            reason: reason.map(str::to_string),
            text: text.into(),
            text_len: text.chars().count(),
            block_page_text: None,
            retry_after_ms: None,
            payload_quarantined: false,
            ready_reason: None,
            settle: None,
            stop: StopRecord::default(),
            skip: None,
            session_error: None,
            usable_min_chars: DEFAULT_USABLE_MIN_CHARS,
            payload_text: false,
            json: None,
            t_first_text_ms: 0.0,
            elapsed_ms: 1.0,
            engine: "quickjs".into(),
            engine_reason: String::new(),
            error: None,
            attempts: 1,
            proxy: None,
            proxy_rotations: 0,
            rss_hwm_kb: 0,
            links: Vec::new(),
            crawl: None,
            solver: None,
        }
    }

    #[test]
    fn wka111_blocked_record_never_carries_the_block_page_as_text() {
        let mut blocked = mk_result(
            "https://a.test/blocked",
            403,
            true,
            Some("http-status-403"),
            "",
        );
        blocked.block_page_text = Some("You've been blocked".into());
        let doc = blocked.to_json();
        assert_eq!(doc["blocked"], true);
        assert_eq!(doc["reason"], "http-status-403");
        assert_eq!(doc["block_class"], "blocked_by_site");
        assert_eq!(doc["text_is_block_page"], true);
        assert_eq!(doc["text"], "", "a block page is not content: {doc}");
        assert_eq!(doc["text_len"], 0, "text_len must match the empty text");
        assert_eq!(
            doc["block_page_text"], "You've been blocked",
            "the diagnostic copy is where the prose goes: {doc}"
        );
        // The metrics shape carries the class but never the prose.
        let compact = blocked.compact();
        assert_eq!(compact["block_class"], "blocked_by_site");
        assert_eq!(compact["text_len"], 0);
        assert_eq!(compact["text_bytes"], 0);
        assert_eq!(compact["text_is_block_page"], true);
        assert!(compact.get("text").is_none());
        assert!(compact.get("block_page_text").is_none());

        // An unblocked page keeps its text and carries no block metadata.
        let ok = mk_result("https://a.test/ok", 200, false, None, "real content");
        let doc = ok.to_json();
        assert_eq!(doc["text"], "real content");
        assert_eq!(doc["text_len"], 12);
        assert_eq!(doc["text_is_block_page"], false);
        assert!(doc["block_class"].is_null());
        assert!(doc["block_page_text"].is_null());
    }

    #[test]
    fn wka111_summary_excludes_blocked_text_and_histograms_the_class() {
        let mut blocked = mk_result("https://a.test/403", 403, true, Some("http-status-403"), "");
        // Even if a future path left prose on a blocked record, the text
        // statistics must not count it.
        blocked.text = "block page prose".into();
        let throttled = mk_result("https://a.test/429", 429, true, Some("http-status-429"), "");
        let ok = mk_result("https://a.test/ok", 200, false, None, "abcd");
        let results = vec![blocked, throttled, ok];
        let s = summarize(&results, 0, 1.0, None, None, false);
        assert_eq!(s["text_bytes"], 4, "only the unblocked page counts: {s}");
        assert_eq!(s["by_block_semantic"]["blocked_by_site"], 1);
        assert_eq!(s["by_block_semantic"]["throttled"], 1);
        // The legacy reason-prefix histogram is unchanged (durability gate):
        // a status reason has no `:`, so its key is the whole `http-status-…`.
        assert_eq!(s["by_block_class"]["http-status-403"], 1);
        assert_eq!(s["by_block_class"]["http-status-429"], 1);
    }

    // ---- KYVELIX-WKA111 P0-4/P0-7: outcome accounting + payload quarantine

    #[test]
    fn wka111_outcome_partitions_every_url_honestly() {
        let bare = mk_result("https://a/1", 200, false, None, "");
        assert_eq!(bare.outcome(), Outcome::Empty, "a blank 200 is empty");
        let titled = mk_result("https://a/2", 200, false, None, "   ");
        assert_eq!(titled.outcome(), Outcome::Empty, "whitespace is not text");
        // A placeholder shell ("Listing Loading") is NOT success.
        let shell = mk_result("https://a/3", 200, false, None, "Listing Loading");
        assert_eq!(shell.outcome(), Outcome::Incomplete);
        // Enough text is usable.
        let long: String = "word ".repeat(120);
        assert_eq!(
            mk_result("https://a/4", 200, false, None, &long).outcome(),
            Outcome::Usable
        );
        // A payload member is content even when the shell is thin.
        let mut payload = mk_result("https://a/5", 200, false, None, "shell");
        payload.payload_text = true;
        assert_eq!(payload.outcome(), Outcome::Usable);
        // An error document is an http_failure, never "ok".
        assert_eq!(
            mk_result("https://a/6", 404, false, None, "Not found").outcome(),
            Outcome::HttpFailure
        );
        // A blocked page and a transport error are their own classes.
        assert_eq!(
            mk_result("https://a/7", 403, true, Some("http-status-403"), "").outcome(),
            Outcome::Blocked
        );
        let mut err = mk_result("https://a/8", 0, false, None, "");
        err.error = Some("boom".into());
        assert_eq!(err.outcome(), Outcome::Error);
        // A tier-0 skip reports status 0 but is not an http_failure.
        assert_eq!(
            mk_result("https://a/9", 0, false, None, &long).outcome(),
            Outcome::Usable
        );
    }

    #[test]
    fn wka111_summary_reports_usable_empty_incomplete_and_http_failure() {
        let long: String = "word ".repeat(120);
        let results = vec![
            mk_result("https://a/1", 200, false, None, &long), // usable
            mk_result("https://a/2", 200, false, None, ""),    // empty
            mk_result("https://a/3", 200, false, None, "Listing Loading"), // incomplete
            mk_result("https://a/4", 404, false, None, "Not found"), // http_failure
            mk_result("https://a/5", 403, true, Some("http-status-403"), ""), // blocked
        ];
        let s = summarize(&results, 0, 1.0, None, None, false);
        assert_eq!(s["usable"], 1, "{s}");
        assert_eq!(s["empty"], 1, "{s}");
        assert_eq!(s["incomplete"], 1, "{s}");
        assert_eq!(s["http_failure"], 1, "{s}");
        assert_eq!(s["blocked"], 1, "{s}");
        // The two transport-level counters agree with the old `ok` and the
        // partition adds up (no URL is lost and none is double-counted).
        assert_eq!(s["ok_transport"], 4, "{s}");
        assert_eq!(s["ok"], 4, "{s}");
        let sum = s["usable"].as_u64().unwrap()
            + s["empty"].as_u64().unwrap()
            + s["incomplete"].as_u64().unwrap()
            + s["http_failure"].as_u64().unwrap();
        assert_eq!(sum, s["ok_transport"].as_u64().unwrap(), "{s}");
        assert_eq!(s["by_outcome"]["http_failure"], 1, "{s}");
        // Text statistics count every emitted (non-blocked) byte — the block
        // page is the only record excluded, by contract.
        assert_eq!(
            s["text_bytes"].as_u64().unwrap(),
            (long.len() + "Listing Loading".len() + "Not found".len()) as u64,
            "{s}"
        );
    }

    #[test]
    fn wka111_a_blocked_payload_is_quarantined() {
        let mut blocked = mk_result("https://a/x", 403, true, Some("http-status-403"), "");
        blocked.payload_text = true;
        blocked.json = Some(json!({"text":"BLOCKDATA"}));
        blocked.payload_quarantined = true;
        let doc = blocked.to_json();
        assert_eq!(doc["payload_quarantined"], true, "{doc}");
        assert!(
            doc["json"].is_null(),
            "the payload must not be exported: {doc}"
        );
        assert_eq!(doc["payload_text"], false, "{doc}");
        assert_eq!(doc["outcome"], "blocked", "{doc}");
        // An ordinary 200 payload still rides through untouched.
        let mut ok = mk_result("https://a/ok", 200, false, None, "shell");
        ok.payload_text = true;
        ok.json = Some(json!({"text":"REALDATA"}));
        let doc = ok.to_json();
        assert_eq!(doc["json"]["text"], "REALDATA", "{doc}");
        assert_eq!(doc["payload_text"], true, "{doc}");
        assert_eq!(doc["outcome"], "usable", "{doc}");
        assert_eq!(doc["payload_quarantined"], false, "{doc}");
    }

    #[test]
    fn wka111_ready_reason_and_settle_are_emitted() {
        let mut r = mk_result("https://a/p", 200, false, None, &"word ".repeat(120));
        r.ready_reason = Some("deadline".into());
        r.settle = Some(SettleRecord {
            ms: 640.0,
            mutations: 2,
            reason: "content",
        });
        let doc = r.to_json();
        assert_eq!(doc["ready_reason"], "deadline", "{doc}");
        assert_eq!(doc["settle_reason"], "content", "{doc}");
        assert_eq!(doc["settle_mutations"], 2, "{doc}");
        assert_eq!(doc["settle_ms"], 640.0, "{doc}");
        // No settle ⇒ no settle keys at all.
        let plain = mk_result("https://a/q", 200, false, None, &"word ".repeat(120));
        let doc = plain.to_json();
        assert!(doc.get("settle_reason").is_none(), "{doc}");
        assert!(doc["ready_reason"].is_null(), "{doc}");
    }

    #[test]
    fn wka111_signature_len_reads_the_settle_probe() {
        assert_eq!(signature_len("16:Listing  Loading"), Some(16));
        assert_eq!(signature_len("0:"), Some(0));
        assert_eq!(signature_len("err"), None);
        assert_eq!(signature_len("nonsense"), None);
    }

    // ---- KYVELIX-WKA74: external solver wiring ---------------------------

    /// (d) With no solver configured, the default run is untouched: no solver
    /// config, and not one solver key in either JSONL shape.
    #[test]
    fn wka74_solver_is_off_by_default_and_adds_no_jsonl_fields() {
        let cfg = Config::from_args(&base_args()).unwrap();
        assert!(cfg.solver.is_none(), "no solver flags must mean no solver");
        assert!(!cfg.take_solver_call(), "no solver, no call budget");
        let result = ScrapeResult {
            url: "https://a.test/".into(),
            final_url: "https://a.test/".into(),
            status: 200,
            blocked: false,
            reason: None,
            text: "hi".into(),
            text_len: 2,
            block_page_text: None,
            retry_after_ms: None,
            payload_quarantined: false,
            ready_reason: None,
            settle: None,
            stop: StopRecord::default(),
            skip: None,
            session_error: None,
            usable_min_chars: DEFAULT_USABLE_MIN_CHARS,
            payload_text: false,
            json: None,
            t_first_text_ms: 1.0,
            elapsed_ms: 2.0,
            engine: "quickjs".into(),
            engine_reason: String::new(),
            error: None,
            attempts: 1,
            proxy: None,
            proxy_rotations: 0,
            rss_hwm_kb: 0,
            links: Vec::new(),
            crawl: None,
            solver: None,
        };
        for doc in [result.to_json(), result.compact()] {
            for key in [
                "solver_used",
                "solver_ms",
                "cookies_imported",
                "challenge_before",
                "challenge_after",
                "solver_error",
                "solver_identity",
            ] {
                assert!(
                    doc.get(key).is_none(),
                    "an unsolved run must not emit {key}: {doc}"
                );
            }
        }
        let summary = summarize(&[], 0, 1.0, None, None, false);
        assert!(summary.get("solver").is_none(), "{summary}");
    }

    #[test]
    fn wka74_solver_flags_parse_validate_and_add_the_jsonl_fields() {
        use clap::Parser;
        let cli = crate::cli::Cli::parse_from([
            "kyvelix",
            "scrape",
            "https://a.test/",
            "--solver-url",
            "http://127.0.0.1:8191/v1",
            "--solver-timeout-ms",
            "2500",
            "--solver-max",
            "3",
            "--solver-send-session",
        ]);
        let Some(ScrapeCommand::Scrape(args)) = cli.command else {
            panic!("scrape subcommand not parsed");
        };
        assert_eq!(args.solver_url.as_deref(), Some("http://127.0.0.1:8191/v1"));
        assert_eq!(args.solver_timeout_ms, 2_500);
        assert_eq!(
            args.solver_retry_timeout_ms,
            solver::DEFAULT_RETRY_TIMEOUT_MS
        );
        assert_eq!(args.solver_max, 3);
        assert!(args.solver_send_session);
        let cfg = Config::from_args(&args).expect("valid solver config");
        let scfg = cfg.solver.as_ref().expect("configured solver");
        assert_eq!(scfg.max_calls, 3);
        assert!(scfg.send_session);
        assert_eq!(scfg.timeout, std::time::Duration::from_millis(2_500));
        // The two interfaces are mutually exclusive at the clap layer too.
        assert!(crate::cli::Cli::try_parse_from([
            "kyvelix",
            "scrape",
            "https://a.test/",
            "--solver-url",
            "http://127.0.0.1:8191/v1",
            "--solver-cmd",
            "/usr/local/bin/solver",
        ])
        .is_err());
        // The command hook is accepted on its own.
        let cli = crate::cli::Cli::parse_from([
            "kyvelix",
            "scrape",
            "https://a.test/",
            "--solver-cmd",
            "/usr/local/bin/solver",
        ]);
        let Some(ScrapeCommand::Scrape(args)) = cli.command else {
            panic!();
        };
        assert!(Config::from_args(&args).unwrap().solver.is_some());
        // The help documents the whole surface (the flags live on the
        // `scrape` subcommand, so render that command's help).
        let mut top = <crate::cli::Cli as clap::CommandFactory>::command();
        let help = top
            .find_subcommand_mut("scrape")
            .map(|c| c.render_help().to_string())
            .unwrap_or_default();
        for needle in [
            "--solver-url",
            "--solver-cmd",
            "--solver-timeout-ms",
            "--solver-retry-timeout-ms",
            "--solver-max",
            "--solver-send-session",
        ] {
            assert!(
                help.contains(needle),
                "scrape --help missing {needle}: {help}"
            );
        }

        // With a solver configured, every record carries the documented fields.
        let rec = solver::Record {
            used: "api",
            solver_ms: 120.0,
            cookies_imported: 1,
            retry_skipped: None,
            retry_ms: 1_200.0,
            challenge_before: Some("waf:cloudflare-challenge".into()),
            challenge_after: None,
            solver_error: None,
            solver_identity: Some("FlareSolverr/2.7.1".into()),
        };
        let result = ScrapeResult {
            url: "https://a.test/".into(),
            final_url: "https://a.test/".into(),
            status: 200,
            blocked: false,
            reason: None,
            text: "content".into(),
            text_len: 7,
            block_page_text: None,
            retry_after_ms: None,
            payload_quarantined: false,
            ready_reason: None,
            settle: None,
            stop: StopRecord::default(),
            skip: None,
            session_error: None,
            usable_min_chars: DEFAULT_USABLE_MIN_CHARS,
            payload_text: false,
            json: None,
            t_first_text_ms: 5.0,
            elapsed_ms: 900.0,
            engine: "quickjs".into(),
            engine_reason: String::new(),
            error: None,
            attempts: 1,
            proxy: None,
            proxy_rotations: 0,
            rss_hwm_kb: 0,
            links: Vec::new(),
            crawl: None,
            solver: Some(rec),
        };
        let doc = result.to_json();
        assert_eq!(doc["solver_used"], "api");
        assert_eq!(doc["solver_ms"], 120.0);
        assert_eq!(doc["cookies_imported"], 1);
        assert_eq!(doc["solver_retry_ms"], 1_200.0);
        assert!(doc["solver_retry_skipped"].is_null());
        assert_eq!(doc["challenge_before"], "waf:cloudflare-challenge");
        assert!(doc["challenge_after"].is_null());
        assert!(doc["solver_error"].is_null());
        // The compact (metrics-file) shape carries them too.
        let compact = result.compact();
        assert_eq!(compact["solver_used"], "api");
        assert!(compact.get("text").is_none());
    }

    #[test]
    fn wka74_solver_summary_counts_and_success_rate() {
        let mk = |url: &str, solver: Option<solver::Record>| ScrapeResult {
            url: url.into(),
            final_url: url.into(),
            status: 200,
            blocked: false,
            reason: None,
            text: "x".into(),
            text_len: 1,
            block_page_text: None,
            retry_after_ms: None,
            payload_quarantined: false,
            ready_reason: None,
            settle: None,
            stop: StopRecord::default(),
            skip: None,
            session_error: None,
            usable_min_chars: DEFAULT_USABLE_MIN_CHARS,
            payload_text: false,
            json: None,
            t_first_text_ms: 1.0,
            elapsed_ms: 2.0,
            engine: "quickjs".into(),
            engine_reason: String::new(),
            error: None,
            attempts: 1,
            proxy: None,
            proxy_rotations: 0,
            rss_hwm_kb: 0,
            links: Vec::new(),
            crawl: None,
            solver,
        };
        let results = vec![
            // A challenge solved by the API and captured by the cookie retry.
            mk(
                "https://a/1",
                Some(solver::Record {
                    used: "api",
                    solver_ms: 120.0,
                    cookies_imported: 2,
                    retry_skipped: None,
                    retry_ms: 900.0,
                    challenge_before: Some("waf:cloudflare-challenge".into()),
                    challenge_after: None,
                    solver_error: None,
                    solver_identity: Some("FlareSolverr/2.7.1".into()),
                }),
            ),
            // A challenge solved through the solver's own html.
            mk(
                "https://a/2",
                Some(solver::Record {
                    used: solver::PROVENANCE_HTML,
                    solver_ms: 80.0,
                    cookies_imported: 0,
                    retry_skipped: Some(solver::SKIP_FAMILY_MISMATCH),
                    retry_ms: 0.0,
                    challenge_before: Some("waf:datadome".into()),
                    challenge_after: Some("waf:datadome".into()),
                    solver_error: None,
                    solver_identity: Some("FlareSolverr/2.7.1".into()),
                }),
            ),
            // A challenge the solver could not solve.
            mk(
                "https://a/3",
                Some(solver::Record {
                    used: "none",
                    solver_ms: 60.0,
                    cookies_imported: 0,
                    retry_skipped: None,
                    retry_ms: 4_000.0,
                    challenge_before: Some("waf:px".into()),
                    challenge_after: Some("waf:px".into()),
                    solver_error: Some("still classified as a challenge".into()),
                    solver_identity: None,
                }),
            ),
            // A plain page: never handed to a solver.
            mk("https://a/4", Some(solver::Record::untouched(None))),
        ];
        let s = summarize(&results, 0, 10.0, None, None, true);
        assert_eq!(s["solver"]["calls"], 3);
        assert_eq!(s["solver"]["challenges"], 3);
        assert_eq!(s["solver"]["resolved"], 2);
        assert_eq!(s["solver"]["success_rate"], 0.667);
        assert_eq!(s["solver"]["by_provenance"]["api"], 1);
        assert_eq!(s["solver"]["by_provenance"]["html"], 1);
        assert_eq!(s["solver"]["by_provenance"]["none"], 2);
        // KYVELIX-WKA75: the solver's cost is surfaced, not hidden.
        assert_eq!(s["solver"]["solver_ms_total"], 260.0);
        assert_eq!(s["solver"]["p50_solver_ms"], 80.0);
        assert_eq!(s["solver"]["max_solver_ms"], 120.0);
        // KYVELIX-WKA84: the skipped cross-family retry and the retry cost.
        assert_eq!(s["solver"]["retries_skipped"], 1);
        // The retries that ran cost 900 ms and 4,000 ms -> nearest-rank p50 = 900.
        assert_eq!(s["solver"]["p50_retry_ms"], 900.0);
        // No challenges at all is a 0.0 rate, not a division by zero.
        let s = summarize(&results[3..], 0, 10.0, None, None, true);
        assert_eq!(s["solver"]["challenges"], 0);
        assert_eq!(s["solver"]["success_rate"], 0.0);
    }

    // ---- KYVELIX-WKA128: CLI-scale reliability (P1-16..19) ----------------

    /// Raw-stderr write: libtest captures `print!`/`eprintln!`, but a direct
    /// fd write reaches the CI log, which is where these measurements are read.
    fn say(msg: &str) {
        use std::io::Write as _;
        let _ = std::io::stderr().write_all(msg.as_bytes());
    }

    /// This process's RSS (`VmRSS`, KiB).
    fn rss_kb_self() -> u64 {
        let text = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("VmRSS:") {
                return rest
                    .trim()
                    .trim_end_matches("kB")
                    .trim()
                    .parse()
                    .unwrap_or(0);
            }
        }
        0
    }

    /// KYVELIX-WKA128 P1-16: the streamed counters must reproduce, exactly,
    /// what the old retain-everything summary produced.
    #[test]
    fn wka128_streamed_counters_equal_the_retained_summary() {
        let mut results = vec![
            mk_result("https://a.test/1", 200, false, None, "abcd"),
            mk_result(
                "https://a.test/2",
                403,
                true,
                Some("http-status-403:forbidden"),
                "",
            ),
            mk_result("https://a.test/3", 0, false, None, ""),
            mk_result("https://a.test/4", 200, false, None, "Loading\u{2026}"),
        ];
        results[0].t_first_text_ms = 12.5;
        results[0].attempts = 2;
        results[2].error = Some("boom".into());
        results[3].settle = Some(SettleRecord {
            ms: 4.0,
            mutations: 1,
            reason: "content",
        });
        let mut stats = RunStats::default();
        for r in &results {
            stats.observe(r);
        }
        let retained = summarize(&results, 3, 99.5, None, None, false);
        let streamed = stats.summary(3, 99.5, None, None, false, 0);
        assert_eq!(
            retained, streamed,
            "the streamed counters must reproduce the retained summary byte for byte"
        );
        assert_eq!(streamed["urls"], 4);
        assert_eq!(streamed["errors"], 1);
        assert_eq!(streamed["blocked"], 1);
        assert_eq!(streamed["retries"], 1);
        assert_eq!(streamed["peak_rss_kind"], "single-process-max");
        assert_eq!(streamed["peak_tree_rss_mb"], 0.0);
    }

    /// KYVELIX-WKA128 P1-16: 2,000 URLs at a **fixed** 8 KiB page size — the
    /// parent's RSS cost per 100 URLs with the records retained (the pre-WKA128
    /// shape) versus streamed (the new default). The streamed arm runs first:
    /// a freed heap need not return to the OS, so measuring it second would
    /// understate the retained figure.
    #[test]
    fn wka128_retention_is_flat_when_rows_are_streamed() {
        const N: usize = 2_000;
        let page: String =
            "Ordinary user guide paragraph about tools and clocks. ".repeat(8 * 1024 / 58);
        let make = |i: usize| {
            let mut r = mk_result(&format!("https://a.test/{i}"), 200, false, None, &page);
            r.json = Some(json!({ "props": { "pageProps": { "blob": page } } }));
            r
        };

        let before = rss_kb_self();
        let mut stats = RunStats::default();
        for i in 0..N {
            // The record dies at the end of this iteration: counters only.
            let r = make(i);
            stats.observe(&r);
        }
        let streamed_mb = rss_kb_self().saturating_sub(before) as f64 / 1024.0;

        let before = rss_kb_self();
        let kept: Vec<ScrapeResult> = (0..N).map(make).collect();
        let kept_mb = rss_kb_self().saturating_sub(before) as f64 / 1024.0;

        let per_100 = |mb: f64| mb / (N as f64 / 100.0);
        say(&format!(
            "[wka128] retention {N} URLs x {} KiB: streamed +{streamed_mb:.1} MB \
             ({:.3} MB/100 URLs) | retained +{kept_mb:.1} MB ({:.3} MB/100 URLs)\n",
            page.len() / 1024,
            per_100(streamed_mb),
            per_100(kept_mb)
        ));
        assert_eq!(stats.urls, N);
        assert_eq!(stats.text_bytes, N * page.len());
        assert!(
            streamed_mb < 8.0,
            "streamed retention must stay flat, got {streamed_mb:.1} MB"
        );
        assert!(
            kept_mb > streamed_mb * 4.0,
            "the retained arm must dominate: {kept_mb:.1} MB vs {streamed_mb:.1} MB"
        );
        drop(kept);
    }

    /// KYVELIX-WKA128 P1-17: the process-tree peak sums the live descendants and
    /// ignores every other process on the host.
    #[test]
    fn wka128_tree_peak_sums_live_descendants() {
        let rows = vec![
            (100u32, 1u32, 10_240u64),
            (101, 100, 40 * 1024),
            (102, 100, 50 * 1024),
            (103, 102, 1_024),   // an engine's own helper
            (999, 1, 1_023_000), // not ours
        ];
        assert_eq!(
            tree_rss_kb(100, &rows),
            10 * 1024 + 40 * 1024 + 50 * 1024 + 1024
        );
        // A parent cycle must not hang the walk (both members are counted once).
        assert_eq!(tree_rss_kb(7, &[(7, 8, 1), (8, 7, 2)]), 3);
        assert_eq!(tree_rss_kb(42, &[]), 0);
        // The live sampler sees at least this process.
        assert!(read_tree_rss_kb(std::process::id()) > 0);
    }

    /// The pre-WKA128 `pick`: a linear scan of every registered host from the
    /// rotating cursor. Kept verbatim as the fairness oracle for P1-19.
    fn pick_reference(
        sched: &mut Sched,
        concurrency: usize,
        per_host: usize,
        delay: Duration,
    ) -> Option<(usize, String)> {
        if sched.inflight >= concurrency {
            return None;
        }
        let n = sched.hosts.len();
        for k in 0..n {
            let h = (sched.next_host + k) % n;
            if sched.queues[h].is_empty() || sched.host_inflight[h] >= per_host {
                continue;
            }
            if let Some(last) = sched.host_last[h] {
                if last.elapsed() < delay {
                    continue;
                }
            }
            let Some(idx) = sched.queues[h].pop_front() else {
                continue;
            };
            sched.host_inflight[h] += 1;
            sched.host_last[h] = Some(Instant::now());
            sched.inflight += 1;
            sched.pending = sched.pending.saturating_sub(1);
            sched.next_host = (h + 1) % n;
            return Some((idx, sched.hosts[h].clone()));
        }
        None
    }

    /// KYVELIX-WKA128 P1-19: on a 5,000-host frontier (one deep host plus 4,999
    /// single-page hosts) the indexed scheduler must produce **exactly** the
    /// reference scan's start order, and must not pay the scan's quadratic
    /// re-walk of drained buckets.
    #[test]
    fn wka128_scheduler_index_matches_the_reference_scan_on_5000_hosts() {
        const DEEP: usize = 5_000; // jobs on the one link-heavy host
        const SPARSE: usize = 4_999; // single-page hosts
        let mut jobs: Vec<Job> = Vec::with_capacity(DEEP + SPARSE);
        for i in 0..DEEP {
            jobs.push(Job::seed(
                format!("https://deep.test/{i}"),
                "deep.test".into(),
            ));
        }
        for i in 0..SPARSE {
            jobs.push(Job::seed(
                format!("https://h{i}.test/"),
                format!("h{i}.test"),
            ));
        }
        let (conc, per_host, delay) = (20_000usize, 20_000usize, Duration::ZERO);

        let mut indexed = Sched::new(&jobs);
        let mut reference = Sched::new(&jobs);

        let t0 = Instant::now();
        let mut a: Vec<(usize, String)> = Vec::new();
        while let Some(p) = indexed.pick(conc, per_host, delay) {
            a.push(p);
        }
        let indexed_s = t0.elapsed().as_secs_f64();

        let t0 = Instant::now();
        let mut b: Vec<(usize, String)> = Vec::new();
        while let Some(p) = pick_reference(&mut reference, conc, per_host, delay) {
            b.push(p);
        }
        let reference_s = t0.elapsed().as_secs_f64();

        assert_eq!(a.len(), DEEP + SPARSE);
        assert_eq!(b.len(), DEEP + SPARSE);
        assert_eq!(a, b, "the index must reproduce the scan's start order");
        let (pa, pb) = (a.len() as f64 / indexed_s, b.len() as f64 / reference_s);
        say(&format!(
            "[wka128] scheduler {} picks on {} hosts: indexed {:.0} picks/s ({:.3} s) \
             | reference scan {:.0} picks/s ({:.3} s) | {:.1}x\n",
            a.len(),
            SPARSE + 1,
            pa,
            indexed_s,
            pb,
            reference_s,
            pa / pb.max(f64::MIN_POSITIVE)
        ));
        assert!(
            pa >= pb,
            "the indexed scheduler must not be slower than the scan ({pa:.0} vs {pb:.0} picks/s)"
        );
    }

    /// KYVELIX-WKA128 P1-18: an aborted worker is **observed**, not detached —
    /// both counters come back, so the batch cannot wait forever.
    #[tokio::test]
    async fn wka128_cancelled_worker_is_observed_and_releases_both_counters() {
        let mut args = base_args();
        args.per_host = 2;
        args.concurrency = 2;
        let cfg = Arc::new(Config::from_args(&args).expect("config"));
        let jobs = vec![
            Job::seed("https://a.test/1".into(), "a.test".into()),
            Job::seed("https://a.test/2".into(), "a.test".into()),
        ];
        let mut sched = Sched::new(&jobs);
        let mut tasks: tokio::task::JoinSet<JobDone> = tokio::task::JoinSet::new();
        let mut task_job: HashMap<tokio::task::Id, Job> = HashMap::new();
        // A worker that never finishes: exactly the "vanished" case.
        let worker = |_cfg: Arc<Config>, _job: Job| async move {
            std::future::pending::<ScrapeResult>().await
        };
        sched.launch_ready(&cfg, &jobs, &mut tasks, &mut task_job, &worker);
        assert_eq!(sched.inflight, 2);
        assert_eq!(sched.host_inflight[0], 2);
        assert_eq!(task_job.len(), 2);
        tasks.abort_all();
        // Both cancellations are observed within the driver's tick, not "never".
        for _ in 0..2 {
            let joined = tokio::time::timeout(Duration::from_secs(5), tasks.join_next_with_id())
                .await
                .expect("an aborted task must be observed")
                .expect("a task was in the set");
            // `joined` is `Result<(Id, JobDone), JoinError>`: take the error
            // without an `expect_err` (that would demand `Debug` on JobDone).
            let err = joined.err().expect("a cancelled task reports an error");
            assert!(err.is_cancelled(), "expected a cancellation: {err:?}");
            let job = task_job.remove(&err.id()).expect("the task keeps its job");
            assert_eq!(job.host, "a.test");
            sched.release(&job.host);
        }
        // The set drains, so the driver's `join_next` returns `None` instead of
        // waiting on a completion that can never come.
        assert!(tasks.is_empty(), "no task may be left unobserved");
        assert_eq!(sched.inflight, 0);
        assert_eq!(sched.host_inflight[0], 0);
    }

    /// KYVELIX-WKA128 P1-18: end to end — a worker that panics mid-batch fails
    /// its own URL with a diagnostic and the run finishes.
    #[tokio::test]
    async fn wka128_panicked_worker_fails_the_url_and_never_hangs() {
        let dir = std::env::temp_dir().join(format!("kyv-wka128-{}-lost", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        let mut args = base_args();
        args.metrics_file = Some(dir.join("metrics.json"));
        args.keep_results = true; // so the test can read the emitted record
        let cfg = Arc::new(Config::from_args(&args).expect("config"));
        let jobs = vec![
            Job::seed("https://a.test/ok".into(), "a.test".into()),
            Job::seed("https://a.test/panic".into(), "a.test".into()),
        ];
        let worker = |_cfg: Arc<Config>, job: Job| async move {
            if job.url.ends_with("/panic") {
                panic!("worker exploded");
            }
            let mut r = mk_result(&job.url, 200, false, None, "ok text");
            r.t_first_text_ms = 1.0;
            r
        };
        let outcome = tokio::time::timeout(
            Duration::from_secs(20),
            drive_with(Arc::clone(&cfg), jobs, worker),
        )
        .await
        .expect("a panicking worker must not hang the batch");
        assert_eq!(outcome.stats.urls, 2, "the lost URL is still reported");
        assert_eq!(outcome.stats.errors, 1);
        assert_eq!(outcome.stats.ok_transport, 1);
        let RowSink::Memory(rows) = outcome.rows else {
            panic!("--keep-results must retain the rows");
        };
        let lost = rows
            .iter()
            .find(|r| r.url.ends_with("/panic"))
            .expect("the lost URL is emitted");
        let err = lost.error.as_deref().unwrap_or("");
        assert!(err.contains("worker-lost"), "diagnostic was {err:?}");
        assert!(err.contains("panicked"), "diagnostic was {err:?}");
        assert_eq!(lost.reason.as_deref(), Some("worker-lost"));
        assert_eq!(lost.status, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// KYVELIX-WKA128 P1-16: the metrics spool writes the same document shape
    /// and leaves no sidecar behind; `--metrics-detail` is what adds `text`.
    #[test]
    fn wka128_metrics_spool_round_trips_compact_and_detail() {
        let dir = std::env::temp_dir().join(format!("kyv-wka128-{}-spool", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        for detail in [false, true] {
            let path = dir.join(if detail {
                "detail.json"
            } else {
                "compact.json"
            });
            let mut spool = MetricsSpool::create(&path, detail).expect("spool");
            spool
                .push(&mk_result("https://a.test/1", 200, false, None, "hello"))
                .expect("push");
            let mut blocked = mk_result("https://a.test/2", 403, true, Some("http-status-403"), "");
            blocked.block_page_text = Some("go away".into());
            spool.push(&blocked).expect("push");
            spool
                .finish(&path, &json!({"summary": true, "urls": 2}))
                .expect("finish");
            let doc: Value =
                serde_json::from_slice(&std::fs::read(&path).expect("read")).expect("valid JSON");
            assert_eq!(doc["summary"]["urls"], 2);
            let rows = doc["results"].as_array().expect("results array");
            assert_eq!(rows.len(), 2);
            assert_eq!(rows[0]["url"], "https://a.test/1");
            assert_eq!(rows[1]["block_class"], "blocked_by_site");
            if detail {
                assert_eq!(rows[0]["text"], "hello");
            } else {
                assert!(
                    rows[0].get("text").is_none(),
                    "the compact row must not carry the body"
                );
                assert_eq!(rows[0]["text_bytes"], 5);
            }
            let leftovers: Vec<String> = std::fs::read_dir(&dir)
                .expect("read_dir")
                .flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|n| n.ends_with(".tmp"))
                .collect();
            assert!(
                leftovers.is_empty(),
                "no sidecar or tmp file may be left behind: {leftovers:?}"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// KYVELIX-WKA128 P1-16: the retention flags are off by default, parse
    /// through clap, and fail fast without a metrics file.
    #[test]
    fn wka128_retention_flags_default_off_and_require_a_metrics_file() {
        let plain = base_args();
        assert!(!plain.keep_results && !plain.metrics_detail);

        let mut args = base_args();
        args.keep_results = true;
        let err = Config::from_args(&args)
            .err()
            .expect("--keep-results alone must fail");
        assert!(format!("{err}").contains("--metrics-file"), "{err}");
        let mut args = base_args();
        args.metrics_detail = true;
        let err = Config::from_args(&args)
            .err()
            .expect("--metrics-detail alone must fail");
        assert!(format!("{err}").contains("--metrics-file"), "{err}");

        let mut args = base_args();
        args.metrics_file = Some(std::env::temp_dir().join("kyv-wka128-metrics.json"));
        args.metrics_detail = true;
        let cfg = Config::from_args(&args).expect("metrics-detail with a metrics file");
        assert!(cfg.metrics_detail && !cfg.keep_results);

        use clap::Parser;
        let cli = crate::cli::Cli::parse_from([
            "kyvelix",
            "scrape",
            "https://a.test/",
            "--metrics-file",
            "/tmp/m.json",
            "--metrics-detail",
        ]);
        let Some(ScrapeCommand::Scrape(a)) = cli.command else {
            panic!("scrape subcommand not parsed");
        };
        assert!(a.metrics_detail && !a.keep_results);
    }

    // ---- KYVELIX-WKA139 (WKA133 GAP B): the stop triple reaches the record --

    /// The `Kyvelix.extract` reply shape WKA126 publishes (D3): the stop triple
    /// plus both lanes' lengths and which of them served the text.
    fn extract_reply(stop: &str, partial: bool, stop_chars: u64) -> Value {
        json!({
            "text": "hello world",
            "stop_reason": stop,
            "partial": partial,
            "live_chars": stop_chars.saturating_sub(5),
            "frozen_chars": 0,
            "stop_chars": stop_chars,
            "text_source": if stop == "tier0" { "frozen" } else { "live" },
        })
    }

    fn record_with_stop(stop: StopRecord) -> ScrapeResult {
        let mut r = mk_result("https://a.test/x", 200, false, None, "hello world");
        r.stop = stop;
        r
    }

    #[test]
    fn wka139_extract_reply_supplies_the_stop_triple() {
        let reply = extract_reply("deadline", true, 1_234);
        let stop = StopRecord::resolve(&reply, None);
        assert_eq!(stop.reason, StopReason::Deadline);
        assert_eq!(stop.engine_reason.as_deref(), Some("deadline"));
        assert_eq!(stop.partial, Some(true));
        assert_eq!(stop.stop_text_len, Some(1_234), "the landing length");
        assert_eq!(stop.text_source.as_deref(), Some("live"));

        let doc = record_with_stop(stop.clone()).to_json();
        assert_eq!(doc["stop_reason"], "deadline", "{doc}");
        assert_eq!(doc["engine_stop_reason"], "deadline", "{doc}");
        assert_eq!(doc["partial"], true, "{doc}");
        assert_eq!(doc["stop_text_len"], 1_234, "{doc}");
        assert_eq!(doc["text_source"], "live", "{doc}");
        // `live_chars` is the lane's input, not the landing length.
        assert_eq!(doc["live_chars"], 1_229, "{doc}");

        // The WKA128 metrics row carries the same triple.
        let row = record_with_stop(stop).compact();
        assert_eq!(row["stop_reason"], "deadline", "{row}");
        assert_eq!(row["partial"], true, "{row}");
        assert_eq!(row["stop_text_len"], 1_234, "{row}");
    }

    #[test]
    fn wka139_reply_without_the_triple_is_explicitly_unknown() {
        // An artifact older than WKA126: text, no stop anywhere.
        let reply = json!({ "text": "hello world" });
        assert!(StopRecord::from_reply(&reply).is_none());
        let stop = StopRecord::resolve(&reply, None);
        assert_eq!(stop.reason, StopReason::Unknown);
        assert_eq!(stop.partial, None);

        // The keys are still EMITTED — the absence is visible, never silent.
        let doc = record_with_stop(stop.clone()).to_json();
        assert_eq!(doc["stop_reason"], "unknown", "{doc}");
        assert!(doc["partial"].is_null(), "{doc}");
        assert!(doc["engine_stop_reason"].is_null(), "{doc}");
        assert!(doc["stop_text_len"].is_null(), "{doc}");
        assert!(doc["text_source"].is_null(), "{doc}");
        let row = record_with_stop(stop).compact();
        assert_eq!(row["stop_reason"], "unknown", "{row}");
        assert!(row["partial"].is_null(), "{row}");
    }

    #[test]
    fn wka139_ready_reply_is_the_member_wise_fallback() {
        // `Kyvelix.ready` is the polled path: it carries the stop when the
        // extract reply does not.
        let ready = StopRecord::from_reply(&json!({
            "ready": true,
            "stop_reason": "quiescence",
            "partial": false,
            "live_chars": 900,
            "frozen_chars": 700,
            "text_source": "live",
        }))
        .expect("the polled reply carries the triple");
        let stop = StopRecord::resolve(&json!({ "text": "hello world" }), Some(&ready));
        assert_eq!(stop.reason, StopReason::Ready);
        assert_eq!(stop.engine_reason.as_deref(), Some("quiescence"));
        assert_eq!(stop.partial, Some(false));
        assert_eq!(stop.live_chars, Some(900));
        assert_eq!(stop.frozen_chars, Some(700));

        // Member-wise: an extract reply with the reason but no flag takes the
        // flag from the poll.
        let stop = StopRecord::resolve(&json!({ "stop_reason": "plateau" }), Some(&ready));
        assert_eq!(stop.reason, StopReason::Plateau);
        assert_eq!(stop.partial, Some(false));

        // And the extract reply always wins where it speaks.
        let stop = StopRecord::resolve(&extract_reply("deadline", true, 10), Some(&ready));
        assert_eq!(stop.reason, StopReason::Deadline);
        assert_eq!(stop.partial, Some(true));
    }

    #[test]
    fn wka139_gap_e_partial_is_the_extract_flag_not_the_ready_flag() {
        // GAP E: for a tier-0 skip `Kyvelix.ready` publishes `partial || skipped`
        // (true) while `Kyvelix.extract` publishes `st.partial` (false). The
        // record carries the EXTRACT meaning — the text it ships is the complete
        // frozen tier-0 product — and `text_source` says which lane served it.
        let ready = StopRecord::from_reply(&json!({
            "stop_reason": "tier0",
            "partial": true,
            "frozen_chars": 950,
            "text_source": "frozen",
        }))
        .unwrap();
        let extract = json!({
            "text": "frozen",
            "stop_reason": "tier0",
            "partial": false,
            "frozen_chars": 950,
            "stop_chars": 950,
            "text_source": "frozen",
        });
        let stop = StopRecord::resolve(&extract, Some(&ready));
        assert_eq!(
            stop.partial,
            Some(false),
            "the extract flag decides the record, not the ready flag"
        );
        assert_eq!(
            stop.reason,
            StopReason::Ready,
            "a tier-0 skip is a ready stop"
        );
        let doc = record_with_stop(stop).to_json();
        assert_eq!(doc["partial"], false, "{doc}");
        assert_eq!(doc["text_source"], "frozen", "{doc}");
        assert_eq!(doc["engine_stop_reason"], "tier0", "{doc}");
        assert_eq!(doc["stop_reason"], "ready", "{doc}");
    }

    #[test]
    fn wka139_engine_reasons_map_onto_the_stable_enum() {
        for (raw, want) in [
            (Some("plateau"), "plateau"),
            (Some("deadline"), "deadline"),
            (Some("tier0"), "ready"),
            (Some("quiescence"), "ready"),
            (Some("quiesced"), "ready"),
            (Some("scripts-exhausted"), "ready"),
            (Some("html-input"), "ready"),
            (Some("ready"), "ready"),
            (Some("live"), "ready"),
            (Some("marker"), "marker"),
            (Some("marker-missing"), "marker"),
            (Some("incomplete"), "thin"),
            (Some("thin"), "thin"),
            (Some("  Plateau "), "plateau"),
            (Some(""), "unknown"),
            (Some("worker-lost"), "unknown"),
            (None, "unknown"),
        ] {
            assert_eq!(
                StopReason::from_engine(raw).as_str(),
                want,
                "engine reason {raw:?} must map to {want}"
            );
        }
        let all: Vec<&str> = StopReason::ALL.iter().map(|r| r.as_str()).collect();
        assert_eq!(
            all,
            ["plateau", "deadline", "ready", "marker", "thin", "unknown"],
            "the stable vocabulary is a contract"
        );
    }

    #[test]
    fn wka139_no_emission_path_is_stop_less() {
        // Every shape a record can take in-process: blocked, transport error,
        // payload-only, solver, crawl, settle, plain — plus the `unknown`
        // default the worker-lost and no-capture paths use.
        let mut blocked = mk_result("https://a.test/403", 403, true, Some("http-status-403"), "");
        blocked.stop = StopRecord::from_reply(&extract_reply("tier0", false, 3)).unwrap();
        let mut err = mk_result("https://a.test/e", 0, false, None, "");
        err.error = Some("boom".into());
        let mut payload = mk_result("https://a.test/p", 200, false, None, "shell");
        payload.payload_text = true;
        payload.json = Some(json!({ "text": "PAYLOAD" }));
        let mut solved = mk_result("https://a.test/s", 200, false, None, "x");
        solved.solver = Some(solver::Record::untouched(None));
        let mut crawling = mk_result("https://a.test/c", 200, false, None, "x");
        crawling.crawl = Some(CrawlRecord {
            depth: 1,
            parent_url: None,
            site_host: "a.test".into(),
            links_found: 0,
            followed: Vec::new(),
            skipped: Vec::new(),
        });
        let mut settled = mk_result("https://a.test/t", 200, false, None, "x");
        settled.settle = Some(SettleRecord {
            ms: 1.0,
            mutations: 0,
            reason: "budget",
        });
        let plain = mk_result("https://a.test/plain", 200, false, None, "hi");
        for r in [blocked, err, payload, solved, crawling, settled, plain] {
            for (shape, doc) in [("jsonl", r.to_json()), ("metrics", r.compact())] {
                let reason = doc
                    .get("stop_reason")
                    .unwrap_or_else(|| panic!("{shape} row has no stop_reason: {doc}"))
                    .as_str()
                    .unwrap_or_else(|| panic!("{shape} stop_reason is not a string: {doc}"))
                    .to_string();
                assert!(
                    StopReason::ALL
                        .iter()
                        .any(|x| x.as_str() == reason.as_str()),
                    "{shape}: {reason:?} is not one of the six documented values: {doc}"
                );
                assert!(
                    doc.get("partial").is_some(),
                    "{shape} row has no `partial` key: {doc}"
                );
            }
        }
        // The worker-lost / no-capture default is the explicit `unknown`.
        assert_eq!(StopRecord::default().reason, StopReason::Unknown);
    }

    #[test]
    fn wka139_summary_histograms_every_stop_reason() {
        let mut plateau = mk_result("https://a/1", 200, false, None, "x");
        plateau.stop = StopRecord::from_reply(&extract_reply("plateau", true, 5)).unwrap();
        let mut deadline = mk_result("https://a/2", 200, false, None, "x");
        deadline.stop = StopRecord::from_reply(&extract_reply("deadline", true, 5)).unwrap();
        let plain = mk_result("https://a/3", 200, false, None, "x");
        let s = summarize(&[plateau, deadline, plain], 0, 1.0, None, None, false);
        assert_eq!(s["by_stop_reason"]["plateau"], 1, "{s}");
        assert_eq!(s["by_stop_reason"]["deadline"], 1, "{s}");
        assert_eq!(s["by_stop_reason"]["unknown"], 1, "{s}");
        // Seeded with every value, so a value that never fired still answers.
        assert_eq!(s["by_stop_reason"]["ready"], 0, "{s}");
        assert_eq!(s["by_stop_reason"]["marker"], 0, "{s}");
        assert_eq!(s["by_stop_reason"]["thin"], 0, "{s}");
        assert_eq!(s["partial_records"], 2, "{s}");
    }
}
