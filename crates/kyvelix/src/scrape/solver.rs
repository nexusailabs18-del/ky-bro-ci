//! KYVELIX-WKA74 — external, free/open-source challenge-solver integration.
//!
//! The CLI detects WAF interactive/managed challenges (`waf:cloudflare-challenge`,
//! `waf:datadome`, `waf:px`, `waf:akamai`, `waf:aws-waf`, `waf:imperva`,
//! `waf:alibaba-x5sec`) and the evidence-free `silent-block:200-empty`
//! (see [`super::waf`]). This module delegates *those* URLs — and only those —
//! to an **external solver the operator runs** (no paid API is bundled, none is
//! downloaded here), then hands what the solver produced back to our own engine.
//!
//! Two interfaces, mutually exclusive:
//!
//! | flag | contract |
//! |---|---|
//! | `--solver-url <http endpoint>` | the de-facto **FlareSolverr-compatible JSON API**: `POST {"cmd":"request.get","url":…,"maxTimeout":…}` → `{"status":"ok","solution":{"url","status","headers","cookies","userAgent","response"},"version"}` |
//! | `--solver-cmd <program>` | generic subprocess hook: `<program> <url>`, one JSON object on stdout (`{"status","html"|"response","cookies","user_agent"|"userAgent"}`) |
//!
//! Flow (the state machine in [`Flow`], driven by the caller so every step is
//! unit-testable without an engine):
//!
//! 1. one solver call for the challenged URL;
//! 2. **retry in our own engine** with the solver's cookies in the session jar
//!    and its `user_agent` when one was given — a clean capture wins;
//! 3. if the retry is still a challenge, load the solver's `html` into our own
//!    engine (`Page.setDocumentContent`) and run the *same*
//!    `Kyvelix.ready`/`Kyvelix.extract` pipeline → provenance `solver:html`;
//! 4. otherwise the original block stands, unchanged, with its original reason.
//!
//! Default OFF: with no solver configured [`SolverConfig::from_args`] returns
//! `None`, no code on this path runs, and the JSONL has no solver fields at all.
//!
//! Safety: a run-wide budget ([`SolverConfig::max_calls`] / `--solver-max`), a
//! per-call deadline (`--solver-timeout-ms`, the command hook is killed with its
//! whole process group), the operator's session cookies are **never** sent to
//! the solver unless `--solver-send-session` is set, and a non-challenge capture
//! is never handed to a solver.

use std::io::Read;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde_json::{json, Value};

/// Default per-call budget (`--solver-timeout-ms`).
pub const DEFAULT_TIMEOUT_MS: u64 = 60_000;
/// Default run-wide solver budget (`--solver-max`).
pub const DEFAULT_MAX_CALLS: usize = 10;
/// The FlareSolverr-compatible command used for `--solver-url`.
pub const API_CMD: &str = "request.get";
/// Upper bound on cookies imported from one solver reply.
pub const MAX_COOKIES: usize = 200;
/// Upper bound on the solver `html` accepted from one reply (bytes). A solver
/// reply is untrusted input; one hostile answer must not dominate the CLI.
pub const MAX_HTML_BYTES: usize = 8 * 1024 * 1024;
/// Default bound for the post-solve cookie retry (`--solver-retry-timeout-ms`).
/// A challenge that does not clear in a few seconds usually will not clear at
/// all, and the `html` lane already has the content (WKA82: stalling to the
/// per-URL wall cost 35 s per solved URL for nothing).
pub const DEFAULT_RETRY_TIMEOUT_MS: u64 = 8_000;
/// `solver_retry_skipped` value when the solver's browser family cannot satisfy
/// our own engine's identity (Camoucat is Firefox, our engine is Chrome).
pub const SKIP_FAMILY_MISMATCH: &str = "family-mismatch";
/// The provenance marker for text extracted from a solver's own `html`.
pub const PROVENANCE_HTML: &str = "html";
/// Stable `solver_used` value when no solver answered for this URL.
pub const PROVENANCE_NONE: &str = "none";

/// Which interface answered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SolverKind {
    /// FlareSolverr-compatible JSON API (`--solver-url`).
    Api,
    /// Subprocess hook (`--solver-cmd`).
    Cmd,
}

impl SolverKind {
    /// The `solver_used` provenance value for a capture obtained by retrying
    /// our engine with this solver's cookies.
    pub fn as_str(self) -> &'static str {
        match self {
            SolverKind::Api => "api",
            SolverKind::Cmd => "cmd",
        }
    }
}

/// Browser family of a solver (and of our own engine). Cookies minted by one
/// family do not satisfy the other's fingerprint, so a cross-family cookie
/// retry is pure wall-clock loss.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Family {
    /// Chrome / Chromium (our engine's default identity).
    Chrome,
    /// Firefox / Gecko (the Camoucat patched-Firefox solver).
    Firefox,
    /// Not stated and not sniffable.
    Unknown,
}

impl Family {
    /// The stable lower-case name (`chrome` / `firefox` / `unknown`).
    pub fn as_str(self) -> &'static str {
        match self {
            Family::Chrome => "chrome",
            Family::Firefox => "firefox",
            Family::Unknown => "unknown",
        }
    }

    /// Do two known families disagree? `Unknown` never mismatches.
    pub fn mismatches(self, other: Family) -> bool {
        self != Family::Unknown && other != Family::Unknown && self != other
    }
}

/// Our own engine's family, from the persona the child is launched with.
pub fn engine_family(persona: &str) -> Family {
    if persona.trim().to_ascii_lowercase().starts_with("firefox") {
        Family::Firefox
    } else {
        Family::Chrome
    }
}

/// Parse a family name (`chrome`, `chromium`, `firefox`, `gecko`, `unknown`).
pub fn parse_family(raw: &str) -> Family {
    let v = raw.trim().to_ascii_lowercase();
    // `Gecko/20100101` is Firefox; Chrome's UA says "(KHTML, like Gecko)" with
    // no slash after `Gecko`, so `gecko/` is the discriminating token — a bare
    // "gecko" would misclassify every real Chrome UA as Firefox.
    if v.contains("firefox") || v.contains("gecko/") {
        Family::Firefox
    } else if v.contains("chrome") || v.contains("chromium") {
        Family::Chrome
    } else {
        Family::Unknown
    }
}

/// The browser family behind a solver reply: an explicit `solver_family` wins,
/// otherwise the reported user agent decides. `Unknown` means "retry anyway"
/// (a bounded retry, never the per-URL wall).
pub fn family_of(reply: &SolverReply) -> Family {
    if let Some(raw) = reply.family.as_deref() {
        let f = parse_family(raw);
        if f != Family::Unknown {
            return f;
        }
    }
    match reply.user_agent.as_deref() {
        // A Firefox UA never carries `Chrome/`, so order does not matter here.
        Some(ua) => parse_family(ua),
        None => Family::Unknown,
    }
}

/// Resolved solver configuration. `None` (from [`SolverConfig::from_args`])
/// means "no solver configured", which is the default: nothing changes.
#[derive(Debug, Clone)]
pub struct SolverConfig {
    /// FlareSolverr-compatible endpoint (`--solver-url`).
    pub url: Option<String>,
    /// Subprocess hook (`--solver-cmd`).
    pub cmd: Option<String>,
    /// Per-call deadline.
    pub timeout: Duration,
    /// Bound for the post-solve cookie retry (`--solver-retry-timeout-ms`).
    pub retry_timeout: Duration,
    /// Run-wide cap on solver calls (`0` = configured but never called).
    pub max_calls: usize,
    /// Send the operator's session cookies to the solver (opt-in, off).
    pub send_session: bool,
}

impl SolverConfig {
    /// Validate the solver flags. `Ok(None)` when neither interface is set.
    pub fn from_args(
        url: Option<&str>,
        cmd: Option<&str>,
        timeout_ms: u64,
        retry_timeout_ms: u64,
        max_calls: usize,
        send_session: bool,
    ) -> Result<Option<Self>> {
        let url = url.map(str::trim).filter(|s| !s.is_empty());
        let cmd = cmd.map(str::trim).filter(|s| !s.is_empty());
        if url.is_none() && cmd.is_none() {
            return Ok(None);
        }
        if url.is_some() && cmd.is_some() {
            anyhow::bail!(
                "--solver-url and --solver-cmd are mutually exclusive (configure one solver)"
            );
        }
        if timeout_ms == 0 {
            anyhow::bail!("--solver-timeout-ms must be at least 1");
        }
        if retry_timeout_ms == 0 {
            anyhow::bail!("--solver-retry-timeout-ms must be at least 1");
        }
        if let Some(u) = url {
            if !(u.starts_with("http://") || u.starts_with("https://")) {
                anyhow::bail!("--solver-url must be an http:// or https:// URL (got {u:?})");
            }
        }
        Ok(Some(Self {
            url: url.map(str::to_string),
            cmd: cmd.map(str::to_string),
            timeout: Duration::from_millis(timeout_ms),
            retry_timeout: Duration::from_millis(retry_timeout_ms),
            max_calls,
            send_session,
        }))
    }

    /// Human-readable identity of the configured interface (logged once).
    pub fn describe(&self) -> String {
        match (&self.url, &self.cmd) {
            (Some(u), _) => format!("api {u}"),
            (_, Some(c)) => format!("cmd {c}"),
            _ => "none".to_string(),
        }
    }
}

/// A normalised solver answer. Either member may be absent: a solver that only
/// produced usable cookies still lets the engine retry succeed.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SolverReply {
    /// HTTP status the solver saw for the URL.
    pub status: Option<u16>,
    /// The solver's own copy of the document (`response` in the API contract).
    pub html: Option<String>,
    /// Cookies, already normalised to `{name, value[, domain, path, …]}`.
    pub cookies: Vec<Value>,
    /// The user agent the solver used, when it reported one.
    pub user_agent: Option<String>,
    /// Explicit `solver_family` (`chrome` / `firefox`), when the adapter states
    /// it instead of leaving it to the user-agent sniff.
    pub family: Option<String>,
    /// Solver identity/version, when it reported one (logged once).
    pub identity: Option<String>,
}

/// One answered solver call.
#[derive(Debug, Clone, PartialEq)]
pub struct SolverCall {
    /// Which interface answered.
    pub kind: SolverKind,
    /// The parsed answer.
    pub reply: SolverReply,
    /// Wall time of the call.
    pub elapsed: Duration,
}

/// Is this block reason a challenge a solver may be asked about?
///
/// Only the seven vendor challenge classes and the evidence-free silent block.
/// `challenge-dom`, `captcha-dom`, `title-keyword:*`, `text-keyword:*` and the
/// plain `http-status-*` refusals are never delegated.
pub fn is_challenge(reason: Option<&str>) -> bool {
    match reason {
        Some(r) => r.starts_with("waf:") || r == super::waf::SILENT_REASON,
        None => false,
    }
}

/// One solver invocation: `<kind, reply, elapsed>`.
///
/// Blocking work (HTTP or a child process) runs on `spawn_blocking`, so the
/// async scrape driver never blocks a runtime worker.
pub async fn call(cfg: &SolverConfig, url: &str, session: Option<&[Value]>) -> Result<SolverCall> {
    let cfg = cfg.clone();
    let url = url.to_string();
    let session: Option<Vec<Value>> = session.map(|s| s.to_vec());
    tokio::task::spawn_blocking(move || call_blocking(&cfg, &url, session.as_deref()))
        .await
        .map_err(|e| anyhow::anyhow!("solver task failed: {e}"))?
}

fn call_blocking(cfg: &SolverConfig, url: &str, session: Option<&[Value]>) -> Result<SolverCall> {
    let started = Instant::now();
    if let Some(endpoint) = &cfg.url {
        let reply = api_request(cfg, endpoint, url, session)?;
        return Ok(SolverCall {
            kind: SolverKind::Api,
            reply,
            elapsed: started.elapsed(),
        });
    }
    if let Some(program) = &cfg.cmd {
        let reply = cmd_request(cfg, program, url, session)?;
        return Ok(SolverCall {
            kind: SolverKind::Cmd,
            reply,
            elapsed: started.elapsed(),
        });
    }
    anyhow::bail!("no solver configured");
}

/// `POST` the FlareSolverr-compatible request to `endpoint` and normalise the
/// answer. The operator's session cookies are included in the request body only
/// when `--solver-send-session` is set.
fn api_request(
    cfg: &SolverConfig,
    endpoint: &str,
    url: &str,
    session: Option<&[Value]>,
) -> Result<SolverReply> {
    let mut body = json!({
        "cmd": API_CMD,
        "url": url,
        "maxTimeout": cfg.timeout.as_millis() as u64,
    });
    if cfg.send_session {
        if let (Some(cookies), Some(o)) = (session, body.as_object_mut()) {
            o.insert("cookies".to_string(), Value::Array(cookies.to_vec()));
        }
    }
    let resp = ureq::post(endpoint)
        .timeout(cfg.timeout)
        .set("Content-Type", "application/json")
        .send_json(body);
    match resp {
        Ok(r) => {
            let v: Value = r.into_json().context("solver reply is not JSON")?;
            parse_reply(&v)
        }
        Err(ureq::Error::Status(code, r)) => {
            let text = r.into_string().unwrap_or_default();
            anyhow::bail!("solver HTTP {code}: {}", head(&text, 200))
        }
        Err(ureq::Error::Transport(t)) => anyhow::bail!("solver transport: {t}"),
    }
}

/// Run `<program> <url>` and parse one JSON object from its stdout, bounded by
/// `cfg.timeout`. The child gets its own session/process group, so a timeout
/// kills the whole tree (a wrapper script's children included).
fn cmd_request(
    cfg: &SolverConfig,
    program: &str,
    url: &str,
    session: Option<&[Value]>,
) -> Result<SolverReply> {
    let mut cmd = Command::new(program);
    cmd.arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if cfg.send_session {
        if let Some(cookies) = session {
            cmd.env(
                "KYVELIX_SOLVER_SESSION",
                json!({ "cookies": cookies }).to_string(),
            );
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: `setsid` is async-signal-safe and does nothing but put the
        // child in a fresh session/process group before it execs.
        unsafe {
            cmd.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
    }
    let mut child = cmd
        .spawn()
        .with_context(|| format!("spawning the solver command {program}"))?;
    let pid = child.id();
    let mut out = child.stdout.take().context("solver stdout not piped")?;
    let mut err = child.stderr.take().context("solver stderr not piped")?;
    // Drain both pipes on their own threads: a chatty solver must not deadlock
    // on a full pipe while we are waiting for the exit status.
    let out_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = out.read_to_end(&mut buf);
        buf
    });
    let err_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = err.read_to_end(&mut buf);
        buf
    });
    let deadline = Instant::now() + cfg.timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                if Instant::now() >= deadline {
                    kill_tree(pid);
                    let _ = child.kill();
                    let _ = child.wait();
                    anyhow::bail!(
                        "solver command timed out after {} ms",
                        cfg.timeout.as_millis()
                    );
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => {
                kill_tree(pid);
                let _ = child.kill();
                let _ = child.wait();
                anyhow::bail!("waiting for the solver command: {e}");
            }
        }
    };
    let stdout = out_thread.join().unwrap_or_default();
    let stderr = err_thread.join().unwrap_or_default();
    if !status.success() {
        let code = status
            .code()
            .map(|c| c.to_string())
            .unwrap_or_else(|| "signal".to_string());
        anyhow::bail!(
            "solver command exited {code}: {}",
            head(&String::from_utf8_lossy(&stderr), 200)
        );
    }
    let text = String::from_utf8_lossy(&stdout).to_string();
    let v: Value =
        serde_json::from_str(text.trim()).context("solver command stdout is not a JSON object")?;
    parse_reply(&v)
}

#[cfg(unix)]
fn kill_tree(pid: u32) {
    // Negative pid = the whole process group; `setsid` made the child its
    // leader. Best effort: the group may already be gone.
    unsafe {
        libc::kill(-(pid as i32), libc::SIGKILL);
    }
}

#[cfg(not(unix))]
fn kill_tree(_pid: u32) {}

/// Normalise a solver reply. Both the FlareSolverr envelope
/// (`{status:"ok",solution:{…},version}`) and a bare object
/// (`{status:200,html:…}`) are accepted, so one parser serves both interfaces.
fn parse_reply(v: &Value) -> Result<SolverReply> {
    if let Some(err) = v.get("error").and_then(Value::as_str) {
        if !err.trim().is_empty() {
            anyhow::bail!("solver error: {err}");
        }
    }
    let status_text = v.get("status").and_then(Value::as_str).unwrap_or("");
    let solution = v.get("solution").filter(|s| s.is_object());
    if solution.is_none() && status_text.eq_ignore_ascii_case("error") {
        anyhow::bail!(
            "solver reported error: {}",
            v.get("message")
                .and_then(Value::as_str)
                .unwrap_or("no message")
        );
    }
    let sol = solution.unwrap_or(v);
    let status = sol
        .get("status")
        .and_then(Value::as_u64)
        .map(|n| n.min(u64::from(u16::MAX)) as u16);
    let html = sol
        .get("response")
        .or_else(|| sol.get("html"))
        // A Camoucat-style adapter may hand back the extracted text instead of
        // the html (`{status, text, cookies, user_agent}`); both are content.
        .or_else(|| sol.get("text"))
        .and_then(Value::as_str)
        .filter(|h| !h.trim().is_empty())
        .map(|h| cap_html(h.to_string()));
    let user_agent = sol
        .get("userAgent")
        .or_else(|| sol.get("user_agent"))
        .and_then(Value::as_str)
        .filter(|u| !u.trim().is_empty())
        .map(str::to_string);
    let cookies = sol
        .get("cookies")
        .map(normalise_cookies)
        .unwrap_or_default();
    let family = sol
        .get("solver_family")
        .or_else(|| v.get("solver_family"))
        .or_else(|| sol.get("family"))
        .and_then(Value::as_str)
        .filter(|f| !f.trim().is_empty())
        .map(str::to_string);
    let identity = v
        .get("version")
        .or_else(|| sol.get("version"))
        // A Camoucat-style adapter names itself with `solver` instead.
        .or_else(|| sol.get("solver"))
        .or_else(|| v.get("solver"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string);
    Ok(SolverReply {
        status,
        html,
        cookies,
        user_agent,
        family,
        identity,
    })
}

/// Cookies arrive either as objects (`[{name,value,domain,path,…}]`) or as a
/// `Cookie`-header style string (`"a=1; b=2"`). Both become objects.
fn normalise_cookies(v: &Value) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    match v {
        Value::Array(list) => {
            for c in list {
                if c.is_object() {
                    out.push(c.clone());
                } else if let Some(pair) = c.as_str() {
                    push_cookie_pair(&mut out, pair);
                }
            }
        }
        Value::String(s) => {
            for pair in s.split(';') {
                push_cookie_pair(&mut out, pair);
            }
        }
        _ => {}
    }
    out.truncate(MAX_COOKIES);
    out
}

fn push_cookie_pair(out: &mut Vec<Value>, pair: &str) {
    let pair = pair.trim();
    if pair.is_empty() {
        return;
    }
    let (name, value) = match pair.split_once('=') {
        Some((n, v)) => (n.trim(), v.trim()),
        None => return,
    };
    if name.is_empty() {
        return;
    }
    out.push(json!({ "name": name, "value": value }));
}

/// Convert the solver's cookies into CDP `Network.setCookies` objects for this
/// host/url. `domain` defaults to the job host and `path` to `/`; `secure` is
/// set for an https URL so the jar accepts them on the retry.
pub fn cdp_cookies(reply: &SolverReply, host: &str, url: &str) -> Vec<Value> {
    let https = url.starts_with("https://");
    let mut out: Vec<Value> = Vec::new();
    for c in &reply.cookies {
        let Some(name) = c.get("name").and_then(Value::as_str) else {
            continue;
        };
        if name.is_empty() {
            continue;
        }
        let value = c.get("value").and_then(Value::as_str).unwrap_or("");
        let domain = c
            .get("domain")
            .and_then(Value::as_str)
            .filter(|d| !d.trim().is_empty())
            .unwrap_or(host);
        let path = c
            .get("path")
            .and_then(Value::as_str)
            .filter(|p| !p.trim().is_empty())
            .unwrap_or("/");
        let mut obj = serde_json::Map::new();
        obj.insert("name".to_string(), json!(name));
        obj.insert("value".to_string(), json!(value));
        obj.insert("domain".to_string(), json!(domain));
        obj.insert("path".to_string(), json!(path));
        if https || c.get("secure").and_then(Value::as_bool).unwrap_or(false) {
            obj.insert("secure".to_string(), json!(true));
        }
        if let Some(h) = c.get("httpOnly").and_then(Value::as_bool) {
            obj.insert("httpOnly".to_string(), json!(h));
        }
        if let Some(e) = c.get("expires").and_then(Value::as_f64) {
            obj.insert("expires".to_string(), json!(e));
        }
        out.push(Value::Object(obj));
        if out.len() >= MAX_COOKIES {
            break;
        }
    }
    out
}

/// Truncate `s` to at most [`MAX_HTML_BYTES`] on a char boundary.
fn cap_html(s: String) -> String {
    if s.len() <= MAX_HTML_BYTES {
        return s;
    }
    let mut end = MAX_HTML_BYTES;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}

/// First `n` characters of `s`, with an ellipsis marker when cut.
fn head(s: &str, n: usize) -> String {
    let mut out: String = s.chars().take(n).collect();
    if out.chars().count() < s.chars().count() {
        out.push('…');
    }
    out
}

/// What the caller should do next for one challenged URL.
#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    /// Ask the configured solver for this URL.
    CallSolver,
    /// Re-run the URL in our own engine with the solver's cookies/UA.
    RetryEngine(RetryHints),
    /// Load the solver's `html` into our own engine and extract from it.
    ExtractHtml(String),
    /// Stop: keep whatever the original attempt produced.
    Keep,
}

/// Everything the engine needs for one solver-driven attempt.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RetryHints {
    /// Cookies imported from the solver, in CDP `Network.setCookies` shape.
    pub cookies: Vec<Value>,
    /// The solver's user agent, applied with `Emulation.setUserAgentOverride`.
    pub user_agent: Option<String>,
    /// When set, commit this document instead of navigating (`solver:html`).
    pub html: Option<String>,
    /// The solver's status, reported for a document that was committed.
    pub status: Option<u16>,
}

/// One observation fed back into the flow.
#[derive(Debug, Clone, PartialEq)]
pub enum Observation {
    /// `--solver-max` is spent (or `--solver-max 0`): do not call.
    BudgetExhausted,
    /// The solver call failed (transport, timeout, bad reply, non-zero exit).
    SolverFailed(String),
    /// The solver answered.
    SolverAnswered(SolverCall),
    /// The engine run spawned by this flow failed (spawn/navigate/extract).
    EngineFailed {
        /// The failure message.
        message: String,
        /// Wall time the bounded engine run consumed.
        retry_ms: f64,
    },
    /// The engine produced a capture, classified as `blocked`/`reason`.
    EngineCapture {
        /// Was the capture classified as a block?
        blocked: bool,
        /// Its reason when blocked.
        reason: Option<String>,
        /// Extracted text length in characters.
        text_len: usize,
        /// Wall time the bounded engine run consumed.
        retry_ms: f64,
    },
}

/// The solver half of one page record (all five documented JSONL fields plus
/// the solver's identity/error, which are diagnostics).
#[derive(Debug, Clone, PartialEq)]
pub struct Record {
    /// `none` | `api` | `cmd` | `html`.
    pub used: &'static str,
    /// Wall time of the solver call, in milliseconds.
    pub solver_ms: f64,
    /// Cookies the retry actually imported (`0` when the retry was skipped).
    pub cookies_imported: usize,
    /// Why the post-solve cookie retry was not run (`family-mismatch`), if it
    /// was skipped.
    pub retry_skipped: Option<&'static str>,
    /// Wall time of the bounded post-solve cookie retry (`0` when skipped or
    /// not attempted).
    pub retry_ms: f64,
    /// The challenge reason seen *before* solving.
    pub challenge_before: Option<String>,
    /// The challenge reason the post-solver engine run still saw (`null` when
    /// that run produced content).
    pub challenge_after: Option<String>,
    /// Why the solver path did not produce content (null on success).
    pub solver_error: Option<String>,
    /// Solver identity/version, when the solver reported one.
    pub solver_identity: Option<String>,
}

impl Record {
    /// A record for a URL the solver was not asked about (configured run).
    pub fn untouched(before: Option<String>) -> Self {
        Self {
            used: PROVENANCE_NONE,
            solver_ms: 0.0,
            cookies_imported: 0,
            retry_skipped: None,
            retry_ms: 0.0,
            challenge_before: before,
            challenge_after: None,
            solver_error: None,
            solver_identity: None,
        }
    }

    /// Did a solver call turn this challenge into content?
    pub fn succeeded(&self) -> bool {
        self.used != PROVENANCE_NONE
    }

    /// Did a solver call happen at all (answered or not)?
    pub fn called(&self) -> bool {
        self.solver_ms > 0.0 || self.used != PROVENANCE_NONE || self.solver_identity.is_some()
    }

    /// The five documented JSONL fields plus `solver_error`/`solver_identity`.
    pub fn to_json(&self) -> Value {
        json!({
            "solver_used": self.used,
            "solver_ms": (self.solver_ms * 1000.0).round() / 1000.0,
            "cookies_imported": self.cookies_imported,
            "challenge_before": self.challenge_before,
            "challenge_after": self.challenge_after,
            "solver_error": self.solver_error,
            "solver_identity": self.solver_identity,
            "solver_retry_skipped": self.retry_skipped,
            "solver_retry_ms": (self.retry_ms * 1000.0).round() / 1000.0,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Solver,
    Retry,
    Html,
    Done,
}

/// The solve-then-retry state machine for one challenged URL.
///
/// `Flow` owns every decision; the caller only performs the [`Action`] it is
/// handed and reports the [`Observation`]. That keeps the whole policy
/// (provenance, provenance precedence, budget, fallbacks) unit-testable without
/// an engine, a network or a solver.
pub struct Flow {
    phase: Phase,
    before: Option<String>,
    host: String,
    url: String,
    /// Our engine's identity family (Chrome by default, Firefox for a
    /// `firefox-*` persona).
    engine: Family,
    /// The solver's family, once it answered.
    family: Family,
    retry_skipped: Option<&'static str>,
    retry_ms: f64,
    kind: &'static str,
    used: &'static str,
    html: Option<String>,
    status: Option<u16>,
    user_agent: Option<String>,
    cookies: Vec<Value>,
    identity: Option<String>,
    solver_ms: f64,
    after: Option<String>,
    error: Option<String>,
    html_tried: bool,
}

impl Flow {
    /// A flow for one blocked capture, whose reason was `before`, retried in an
    /// engine of family `engine`.
    pub fn new(before: Option<String>, host: &str, url: &str, engine: Family) -> Self {
        Self {
            phase: Phase::Solver,
            before,
            host: host.to_string(),
            url: url.to_string(),
            engine,
            family: Family::Unknown,
            retry_skipped: None,
            retry_ms: 0.0,
            kind: PROVENANCE_NONE,
            used: PROVENANCE_NONE,
            html: None,
            status: None,
            user_agent: None,
            cookies: Vec::new(),
            identity: None,
            solver_ms: 0.0,
            after: None,
            error: None,
            html_tried: false,
        }
    }

    /// The first action: always one solver call (the caller enforces the
    /// budget and answers [`Observation::BudgetExhausted`] when it is spent).
    pub fn begin(&self) -> Action {
        Action::CallSolver
    }

    /// The user agent the caller should use for the html attempt.
    pub fn user_agent(&self) -> Option<&str> {
        self.user_agent.as_deref()
    }

    /// The solver status the caller should report for the html attempt.
    pub fn status(&self) -> Option<u16> {
        self.status
    }

    /// Feed one observation and get the next action.
    pub fn step(&mut self, obs: Observation) -> Action {
        match obs {
            Observation::BudgetExhausted => {
                self.phase = Phase::Done;
                self.error
                    .get_or_insert_with(|| "solver budget exhausted (--solver-max)".to_string());
                Action::Keep
            }
            Observation::SolverFailed(e) => {
                self.phase = Phase::Done;
                self.error = Some(e);
                Action::Keep
            }
            Observation::SolverAnswered(call) => {
                self.kind = call.kind.as_str();
                self.solver_ms = call.elapsed.as_secs_f64() * 1000.0;
                self.status = call.reply.status;
                self.user_agent = call.reply.user_agent.clone();
                self.identity = call.reply.identity.clone();
                self.html = call.reply.html.clone();
                self.cookies = cdp_cookies(&call.reply, &self.host, &self.url);
                self.family = family_of(&call.reply);
                // KYVELIX-WKA84: a cookie minted by another browser family can
                // never satisfy our fingerprint (Camoucat is Firefox, we are
                // Chrome). Retrying it costs the whole bounded retry and always
                // ends in the html lane, so skip straight to the content we
                // already have.
                if self.family.mismatches(self.engine) {
                    self.retry_skipped = Some(SKIP_FAMILY_MISMATCH);
                    if let Some(html) = self.html.clone() {
                        self.html_tried = true;
                        self.phase = Phase::Html;
                        return Action::ExtractHtml(html);
                    }
                    self.phase = Phase::Done;
                    self.error = Some(format!(
                        "{SKIP_FAMILY_MISMATCH}: solver is {} and our engine is {}, and it returned no html to extract",
                        self.family.as_str(),
                        self.engine.as_str()
                    ));
                    return Action::Keep;
                }
                self.phase = Phase::Retry;
                Action::RetryEngine(RetryHints {
                    cookies: self.cookies.clone(),
                    user_agent: self.user_agent.clone(),
                    html: None,
                    status: None,
                })
            }
            Observation::EngineFailed { message, retry_ms } => {
                if self.phase == Phase::Retry {
                    self.retry_ms = retry_ms;
                }
                self.error = Some(message);
                match self.phase {
                    Phase::Retry => self.next_html(),
                    _ => {
                        self.phase = Phase::Done;
                        Action::Keep
                    }
                }
            }
            Observation::EngineCapture {
                blocked,
                reason,
                text_len,
                retry_ms,
            } => {
                // Only the cookie-retry lane's wall is `solver_retry_ms`; the
                // html extraction is the lane that delivers, not a retry.
                if self.phase == Phase::Retry {
                    self.retry_ms = retry_ms;
                }
                let has_text = !blocked && text_len > 0;
                match self.phase {
                    Phase::Retry if has_text => {
                        self.used = self.kind;
                        self.after = None;
                        self.phase = Phase::Done;
                        Action::Keep
                    }
                    Phase::Retry => {
                        self.after = reason;
                        self.next_html()
                    }
                    Phase::Html if has_text => {
                        self.used = PROVENANCE_HTML;
                        // The html lane delivered: a retry that merely failed or
                        // timed out is cost (`retry_ms`), not an error.
                        self.error = None;
                        self.phase = Phase::Done;
                        Action::Keep
                    }
                    Phase::Html => {
                        self.phase = Phase::Done;
                        // The html lane itself was refused/empty: say what the
                        // engine saw of the solver's own document, so a 403 arm
                        // is diagnosable instead of a bare "no content".
                        if blocked {
                            self.after = reason;
                        }
                        if self.error.is_none() {
                            self.error = Some(if blocked {
                                "solver html was still classified as a challenge".to_string()
                            } else {
                                "solver html produced no extractable text".to_string()
                            });
                        }
                        Action::Keep
                    }
                    _ => {
                        self.phase = Phase::Done;
                        Action::Keep
                    }
                }
            }
        }
    }

    /// Fall back to the solver's own `html` once, or stop.
    fn next_html(&mut self) -> Action {
        if let Some(html) = self.html.clone() {
            if !self.html_tried {
                self.html_tried = true;
                self.phase = Phase::Html;
                return Action::ExtractHtml(html);
            }
        }
        self.phase = Phase::Done;
        if self.error.is_none() {
            self.error = Some(if self.after.is_some() {
                "still classified as a challenge after the solver retry".to_string()
            } else {
                "solver retry produced no text".to_string()
            });
        }
        Action::Keep
    }

    /// The record for this URL.
    pub fn record(&self) -> Record {
        Record {
            used: self.used,
            solver_ms: self.solver_ms,
            // What the engine actually imported: a skipped retry imports none.
            cookies_imported: if self.retry_skipped.is_none()
                && (self.solver_ms > 0.0 || self.used != PROVENANCE_NONE)
            {
                self.cookies.len()
            } else {
                0
            },
            retry_skipped: self.retry_skipped,
            retry_ms: self.retry_ms,
            challenge_before: self.before.clone(),
            challenge_after: self.after.clone(),
            solver_error: self.error.clone(),
            solver_identity: self.identity.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    //! KYVELIX-WKA74 mock-solver proofs. No engine, no network, no operator
    //! solver: a loopback HTTP server and shell-script hooks stand in for the
    //! external solver, and [`Flow`] is driven directly.

    use super::*;
    use serde_json::Value;
    // `Read` is already in scope through `use super::*`.
    use std::io::Write;
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    // ---- mock solver (loopback HTTP/1.1) --------------------------------

    struct MockSolver {
        port: u16,
        seen: Arc<Mutex<Vec<String>>>,
        stop: Arc<AtomicBool>,
    }

    impl MockSolver {
        fn start(status_line: &'static str, body: &'static str) -> Self {
            let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind mock solver");
            listener.set_nonblocking(true).expect("nonblocking");
            let port = listener.local_addr().expect("addr").port();
            let seen = Arc::new(Mutex::new(Vec::new()));
            let stop = Arc::new(AtomicBool::new(false));
            let flag = Arc::clone(&stop);
            let sink = Arc::clone(&seen);
            std::thread::spawn(move || {
                while !flag.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            stream.set_read_timeout(Some(Duration::from_secs(5))).ok();
                            let mut buf = Vec::new();
                            let mut chunk = [0u8; 2048];
                            loop {
                                if let Some(end) =
                                    buf.windows(4).position(|w| w == b"\r\n\r\n").map(|p| p + 4)
                                {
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
                                match stream.read(&mut chunk) {
                                    Ok(0) => break,
                                    Ok(n) => buf.extend_from_slice(&chunk[..n]),
                                    Err(_) => break,
                                }
                            }
                            if let Ok(mut g) = sink.lock() {
                                g.push(String::from_utf8_lossy(&buf).to_string());
                            }
                            let response = format!(
                                "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\n\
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
            Self { port, seen, stop }
        }

        fn endpoint(&self) -> String {
            format!("http://127.0.0.1:{}/v1", self.port)
        }

        fn requests(&self) -> Vec<String> {
            self.seen.lock().map(|g| g.clone()).unwrap_or_default()
        }

        fn bodies(&self) -> Vec<String> {
            self.requests()
                .iter()
                .map(|r| r.splitn(2, "\r\n\r\n").nth(1).unwrap_or("").to_string())
                .collect()
        }
    }

    impl Drop for MockSolver {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
        }
    }

    fn api_cfg(endpoint: &str, send_session: bool) -> SolverConfig {
        SolverConfig::from_args(
            Some(endpoint),
            None,
            5_000,
            DEFAULT_RETRY_TIMEOUT_MS,
            10,
            send_session,
        )
        .expect("valid solver config")
        .expect("configured solver")
    }

    // ---- configuration ---------------------------------------------------

    #[test]
    fn solver_is_off_by_default_and_the_flags_validate() {
        assert!(SolverConfig::from_args(
            None,
            None,
            DEFAULT_TIMEOUT_MS,
            DEFAULT_RETRY_TIMEOUT_MS,
            DEFAULT_MAX_CALLS,
            false,
        )
        .expect("ok")
        .is_none());
        assert!(SolverConfig::from_args(
            Some("   "),
            None,
            DEFAULT_TIMEOUT_MS,
            DEFAULT_RETRY_TIMEOUT_MS,
            10,
            false
        )
        .expect("blank is off")
        .is_none());
        let cfg = SolverConfig::from_args(
            Some("http://127.0.0.1:8191/v1"),
            None,
            60_000,
            DEFAULT_RETRY_TIMEOUT_MS,
            10,
            false,
        )
        .expect("ok")
        .expect("configured");
        assert_eq!(cfg.max_calls, 10);
        assert_eq!(cfg.timeout, Duration::from_millis(60_000));
        assert!(!cfg.send_session);
        assert!(cfg.describe().starts_with("api "));
        // Both interfaces configured is a usage error: never silently pick one.
        let err = SolverConfig::from_args(
            Some("http://h/v1"),
            Some("/bin/solver"),
            60_000,
            DEFAULT_RETRY_TIMEOUT_MS,
            10,
            false,
        )
        .err()
        .expect("mutually exclusive");
        assert!(err.to_string().contains("mutually exclusive"), "{err}");
        // A non-http endpoint is refused (the API contract is HTTP).
        assert!(SolverConfig::from_args(
            Some("/run/solver.sock"),
            None,
            60_000,
            DEFAULT_RETRY_TIMEOUT_MS,
            10,
            false,
        )
        .is_err());
        // A zero deadline is refused.
        assert!(SolverConfig::from_args(Some("http://h/v1"), None, 0, 8_000, 10, false).is_err());
        // A zero retry bound is refused too.
        assert!(SolverConfig::from_args(Some("http://h/v1"), None, 60_000, 0, 10, false).is_err());
        // The command hook is a program path, not a URL.
        let cfg = SolverConfig::from_args(None, Some("/usr/local/bin/solver"), 1_000, 500, 0, true)
            .expect("ok")
            .expect("configured");
        assert_eq!(cfg.cmd.as_deref(), Some("/usr/local/bin/solver"));
        assert!(cfg.send_session);
        assert!(cfg.describe().starts_with("cmd "));
    }

    #[test]
    fn only_waf_and_silent_blocks_are_delegated() {
        for r in crate::scrape::waf::reasons() {
            assert!(is_challenge(Some(r)), "{r} must be solver-eligible");
        }
        assert!(is_challenge(Some(crate::scrape::waf::SILENT_REASON)));
        for r in [
            "http-status-403",
            "http-status-503",
            "challenge-dom",
            "captcha-dom",
            "title-keyword:captcha",
            "text-keyword:captcha",
        ] {
            assert!(!is_challenge(Some(r)), "{r} must never reach a solver");
        }
        assert!(!is_challenge(None));
    }

    // ---- FlareSolverr-compatible API -------------------------------------

    #[tokio::test]
    async fn api_contract_is_flaresolverr_compatible() {
        const BODY: &str = r#"{"status":"ok","message":"Challenge solved!","solution":{"url":"https://cf.test/","status":200,"headers":{"server":"cloudflare"},"cookies":[{"name":"cf_clearance","value":"abc","domain":".cf.test","path":"/","expires":1900000000,"httpOnly":true,"secure":true}],"userAgent":"Mozilla/5.0 (X11) Chrome/131.0.0.0","response":"<html><body><h1>Real content</h1></body></html>"},"version":"FlareSolverr/2.7.1"}"#;
        let mock = MockSolver::start("200 OK", BODY);
        let call = call(&api_cfg(&mock.endpoint(), false), "https://cf.test/", None)
            .await
            .expect("solver call");
        assert_eq!(call.kind, SolverKind::Api);
        assert_eq!(call.reply.status, Some(200));
        assert_eq!(
            call.reply.user_agent.as_deref(),
            Some("Mozilla/5.0 (X11) Chrome/131.0.0.0")
        );
        assert!(call
            .reply
            .html
            .as_deref()
            .unwrap_or_default()
            .contains("Real content"));
        assert_eq!(call.reply.identity.as_deref(), Some("FlareSolverr/2.7.1"));
        // The reply converts into CDP cookies for the retry.
        let cdp = cdp_cookies(&call.reply, "cf.test", "https://cf.test/");
        assert_eq!(cdp.len(), 1, "{cdp:?}");
        assert_eq!(cdp[0]["name"], "cf_clearance");
        assert_eq!(cdp[0]["value"], "abc");
        assert_eq!(cdp[0]["domain"], ".cf.test");
        assert_eq!(cdp[0]["path"], "/");
        assert_eq!(cdp[0]["secure"], true);
        assert_eq!(cdp[0]["httpOnly"], true);
        assert_eq!(cdp[0]["expires"], 1_900_000_000.0);
        // Wire contract: POST, JSON, `request.get`, the URL, the deadline.
        let req = mock.requests().remove(0);
        assert!(req.starts_with("POST /v1 HTTP/1.1"), "{req}");
        assert!(
            req.to_lowercase()
                .contains("content-type: application/json"),
            "{req}"
        );
        let sent: Value = serde_json::from_str(&mock.bodies().remove(0)).expect("json body");
        assert_eq!(sent["cmd"], "request.get");
        assert_eq!(sent["url"], "https://cf.test/");
        assert_eq!(sent["maxTimeout"], 5_000);
        assert!(
            sent.get("cookies").is_none(),
            "the operator session must not be sent by default: {sent}"
        );
    }

    #[tokio::test]
    async fn session_cookies_are_sent_only_when_opted_in() {
        const BODY: &str =
            r#"{"status":"ok","solution":{"status":200,"response":"<html>x</html>"}}"#;
        let mock = MockSolver::start("200 OK", BODY);
        let session = vec![json!({"name":"sid","value":"s3cret","domain":"cf.test","path":"/"})];
        call(
            &api_cfg(&mock.endpoint(), false),
            "https://cf.test/",
            Some(&session),
        )
        .await
        .expect("off call");
        call(
            &api_cfg(&mock.endpoint(), true),
            "https://cf.test/",
            Some(&session),
        )
        .await
        .expect("on call");
        let bodies = mock.bodies();
        assert_eq!(bodies.len(), 2, "{bodies:?}");
        let off: Value = serde_json::from_str(&bodies[0]).expect("json");
        let on: Value = serde_json::from_str(&bodies[1]).expect("json");
        assert!(
            off.get("cookies").is_none(),
            "--solver-send-session is OFF: {off}"
        );
        assert_eq!(on["cookies"][0]["name"], "sid", "{on}");
        assert_eq!(on["cookies"][0]["value"], "s3cret", "{on}");
    }

    #[tokio::test]
    async fn api_errors_and_bad_replies_fail_cleanly() {
        let mock = MockSolver::start("500 Internal Server Error", "totally not json");
        let err = call(&api_cfg(&mock.endpoint(), false), "https://x.test/", None)
            .await
            .expect_err("http 500")
            .to_string();
        assert!(err.contains("solver HTTP 500"), "{err}");
        assert!(err.contains("not json"), "{err}");

        let mock = MockSolver::start("200 OK", "not json at all");
        let err = call(&api_cfg(&mock.endpoint(), false), "https://x.test/", None)
            .await
            .expect_err("bad json")
            .to_string();
        assert!(err.contains("not JSON"), "{err}");
    }

    #[test]
    fn replies_accept_both_shapes_and_reject_error_envelopes() {
        let r = parse_reply(&json!({"status":200,"html":"<p>x</p>","cookies":"a=1; b=2"}))
            .expect("cookie header string");
        assert_eq!(r.cookies.len(), 2);
        assert_eq!(r.cookies[1]["name"], "b");
        let cdp = cdp_cookies(&r, "h.test", "http://h.test/");
        assert_eq!(cdp.len(), 2);
        assert_eq!(cdp[0]["domain"], "h.test");
        assert_eq!(cdp[0]["path"], "/");
        assert!(cdp[0].get("secure").is_none());
        // The solver's own `status:"error"` envelope and a bare `error` fail.
        assert!(parse_reply(&json!({"status":"error","message":"Challenge not solved"})).is_err());
        assert!(parse_reply(&json!({"error":"no browser"})).is_err());
        // A bare object (the `--solver-cmd` shape) is accepted.
        let r = parse_reply(&json!({"status":204,"user_agent":"UA/1","html":"<p>x</p>"}))
            .expect("bare object");
        assert_eq!(r.status, Some(204));
        assert_eq!(r.user_agent.as_deref(), Some("UA/1"));
        // An oversized html is bounded, on a char boundary.
        let big = "é".repeat(MAX_HTML_BYTES);
        let r = parse_reply(&json!({"status":200,"html":big})).expect("big");
        assert!(r.html.as_deref().unwrap().len() <= MAX_HTML_BYTES);
    }

    // ---- generic command hook -------------------------------------------

    #[cfg(unix)]
    mod cmd {
        use super::*;
        use std::os::unix::fs::PermissionsExt;

        fn tmp(tag: &str) -> std::path::PathBuf {
            let dir =
                std::env::temp_dir().join(format!("kyv-wka74-cmd-{}-{}", std::process::id(), tag));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("tmp dir");
            dir
        }

        fn script(dir: &std::path::Path, name: &str, body: &str) -> std::path::PathBuf {
            let path = dir.join(name);
            std::fs::write(&path, body).expect("write script");
            let mut perms = std::fs::metadata(&path).expect("meta").permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&path, perms).expect("chmod");
            path
        }

        fn cmd_cfg(path: &std::path::Path, timeout_ms: u64) -> SolverConfig {
            SolverConfig::from_args(
                None,
                Some(path.to_str().expect("utf8 path")),
                timeout_ms,
                DEFAULT_RETRY_TIMEOUT_MS,
                10,
                false,
            )
            .expect("ok")
            .expect("configured")
        }

        /// The documented, tested path (WKA75): a Camoucat-style adapter --
        /// `camoucat-adapter <url>` -- prints `{status, html, cookies[{name,
        /// value}], user_agent}`. The engine never links the solver; it is a
        /// separate process (`--solver-cmd`).
        #[tokio::test]
        async fn cmd_hook_gets_the_url_and_returns_json() {
            let dir = tmp("ok");
            let path = script(
                &dir,
                "solver.sh",
                "#!/bin/sh\nprintf '{\"status\":200,\"html\":\"<html>%s</html>\",\"cookies\":[{\"name\":\"cf_clearance\",\"value\":\"v1\"}],\"user_agent\":\"UA/2\"}' \"$1\"\n",
            );
            let call = call(&cmd_cfg(&path, 10_000), "https://cf.test/landing", None)
                .await
                .expect("cmd solver");
            assert_eq!(call.kind, SolverKind::Cmd);
            assert_eq!(call.reply.status, Some(200));
            assert!(
                call.reply
                    .html
                    .as_deref()
                    .unwrap_or_default()
                    .contains("https://cf.test/landing"),
                "argv[1] must be the URL: {:?}",
                call.reply.html
            );
            assert_eq!(call.reply.user_agent.as_deref(), Some("UA/2"));
            assert_eq!(
                cdp_cookies(&call.reply, "cf.test", "https://cf.test/").len(),
                1
            );
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[tokio::test]
        async fn cmd_hook_timeout_kills_the_process_group() {
            let dir = tmp("slow");
            let path = script(&dir, "slow.sh", "#!/bin/sh\nsleep 30 &\nsleep 30\n");
            let started = Instant::now();
            let err = call(&cmd_cfg(&path, 300), "https://cf.test/", None)
                .await
                .expect_err("must time out")
                .to_string();
            assert!(err.contains("timed out"), "{err}");
            assert!(
                started.elapsed() < Duration::from_secs(5),
                "timeout took {:?}",
                started.elapsed()
            );
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[tokio::test]
        async fn cmd_hook_nonzero_exit_is_an_error() {
            let dir = tmp("bad");
            let path = script(&dir, "bad.sh", "#!/bin/sh\necho 'no browser' >&2\nexit 7\n");
            let err = call(&cmd_cfg(&path, 10_000), "https://cf.test/", None)
                .await
                .expect_err("exit 7")
                .to_string();
            assert!(err.contains("exited 7"), "{err}");
            assert!(err.contains("no browser"), "{err}");
            let _ = std::fs::remove_dir_all(&dir);
        }

        /// WKA75: a Camoucat solve costs ~10 s. The CLI must measure it, not
        /// absorb it silently, so `SolverCall::elapsed` is real wall time.
        #[tokio::test]
        async fn cmd_hook_slow_adapter_reports_wall_time() {
            let dir = tmp("slow-ok");
            let path = script(
                &dir,
                "slow-adapter.sh",
                "#!/bin/sh\nsleep 1\nprintf '{\"status\":200,\"html\":\"<html>npm</html>\",\"cookies\":[],\"user_agent\":\"Firefox/159\"}'\n",
            );
            let started = Instant::now();
            let call = call(&cmd_cfg(&path, 30_000), "https://www.npmjs.com/", None)
                .await
                .expect("slow adapter");
            assert_eq!(call.kind, SolverKind::Cmd);
            assert!(
                call.elapsed >= Duration::from_millis(900),
                "a ~1 s adapter must be measured, got {:?}",
                call.elapsed
            );
            assert!(
                call.elapsed <= started.elapsed(),
                "the reported solver time cannot exceed the call"
            );
            assert_eq!(call.reply.user_agent.as_deref(), Some("Firefox/159"));
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    // ---- the solve → retry → html flow ----------------------------------

    fn answered(html: Option<&str>, cookies: &str) -> SolverCall {
        SolverCall {
            kind: SolverKind::Api,
            reply: SolverReply {
                status: Some(200),
                html: html.map(str::to_string),
                cookies: if cookies.is_empty() {
                    Vec::new()
                } else {
                    normalise_cookies(&json!(cookies))
                },
                user_agent: Some("UA/131".to_string()),
                family: None,
                identity: Some("FlareSolverr/2.7.1".to_string()),
            },
            elapsed: Duration::from_millis(120),
        }
    }

    /// The default harness: a Chrome-identity engine (the scrape default) and
    /// a solver reply whose family is unknown (so the retry lane runs).
    fn challenge(before: &str) -> Flow {
        Flow::new(
            Some(before.to_string()),
            "cf.test",
            "https://cf.test/",
            Family::Chrome,
        )
    }

    #[test]
    fn flow_retry_with_solver_cookies_yields_content() {
        let mut flow = challenge("waf:cloudflare-challenge");
        assert_eq!(flow.begin(), Action::CallSolver);
        let next = flow.step(Observation::SolverAnswered(answered(
            Some("<html><body>solver copy</body></html>"),
            "cf_clearance=abc",
        )));
        match next {
            Action::RetryEngine(h) => {
                assert_eq!(h.cookies.len(), 1, "the solver cookie is imported");
                assert_eq!(h.cookies[0]["name"], "cf_clearance");
                assert_eq!(h.cookies[0]["domain"], "cf.test");
                assert_eq!(h.user_agent.as_deref(), Some("UA/131"));
                assert!(h.html.is_none(), "a cookie retry navigates");
            }
            other => panic!("expected a cookie retry, got {other:?}"),
        }
        assert_eq!(
            flow.step(Observation::EngineCapture {
                blocked: false,
                reason: None,
                text_len: 812,
                retry_ms: 0.0,
            }),
            Action::Keep
        );
        let rec = flow.record();
        assert_eq!(rec.used, "api");
        assert_eq!(rec.cookies_imported, 1);
        assert_eq!(
            rec.challenge_before.as_deref(),
            Some("waf:cloudflare-challenge")
        );
        assert!(rec.challenge_after.is_none());
        assert!(rec.solver_error.is_none());
        assert!(rec.succeeded());
        assert!(rec.called());
        assert_eq!(rec.solver_ms, 120.0);
        assert_eq!(rec.solver_identity.as_deref(), Some("FlareSolverr/2.7.1"));
        let doc = rec.to_json();
        for key in [
            "solver_used",
            "solver_ms",
            "cookies_imported",
            "challenge_before",
            "challenge_after",
            "solver_error",
            "solver_identity",
        ] {
            assert!(doc.get(key).is_some(), "JSONL missing {key}: {doc}");
        }
        assert_eq!(doc["solver_used"], "api");
        assert_eq!(doc["cookies_imported"], 1);
    }

    /// WKA75: `solver_used:"cmd"` must carry the solver's real cost (~10 s for
    /// a Camoucat solve), so an operator sees the price in the metrics.
    #[test]
    fn flow_records_the_solver_ms_of_a_slow_cmd_solve() {
        let mut flow = challenge("waf:cloudflare-challenge");
        let mut call = answered(Some("<html>npm home</html>"), "cf_clearance=1");
        call.kind = SolverKind::Cmd;
        call.elapsed = Duration::from_millis(10_240);
        assert_eq!(flow.begin(), Action::CallSolver);
        match flow.step(Observation::SolverAnswered(call)) {
            Action::RetryEngine(h) => assert_eq!(h.cookies.len(), 1),
            other => panic!("{other:?}"),
        }
        assert_eq!(
            flow.step(Observation::EngineCapture {
                blocked: false,
                reason: None,
                text_len: 1_256,
                retry_ms: 0.0,
            }),
            Action::Keep
        );
        let rec = flow.record();
        assert_eq!(rec.used, "cmd");
        assert!(
            (rec.solver_ms - 10_240.0).abs() < 0.001,
            "slow solver time must be recorded, got {}",
            rec.solver_ms
        );
        assert_eq!(rec.to_json()["solver_ms"], 10_240.0);
    }

    // ---- KYVELIX-WKA84: two lanes (family mismatch vs bounded retry) ----

    #[test]
    fn family_is_sniffed_from_the_ua_or_taken_from_the_explicit_field() {
        assert_eq!(parse_family("firefox"), Family::Firefox);
        assert_eq!(parse_family("Gecko/20100101"), Family::Firefox);
        assert_eq!(parse_family("Chrome"), Family::Chrome);
        assert_eq!(parse_family("chromium-131"), Family::Chrome);
        assert_eq!(parse_family(""), Family::Unknown);
        assert_eq!(engine_family("chrome131-win11"), Family::Chrome);
        assert_eq!(engine_family("firefox-linux"), Family::Firefox);
        // A UA sniff: Camoucat's patched Firefox vs our Chrome.
        let mut reply = answered(Some("<html>x</html>"), "").reply;
        reply.user_agent =
            Some("Mozilla/5.0 (X11; Linux x86_64; rv:159.0) Gecko/20100101 Firefox/159.0".into());
        assert_eq!(family_of(&reply), Family::Firefox);
        assert!(family_of(&reply).mismatches(Family::Chrome));
        // A *real* Chrome UA says "(KHTML, like Gecko)" — that must not be
        // mistaken for a Firefox/Gecko identity.
        reply.user_agent =
            Some("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36".into());
        assert_eq!(family_of(&reply), Family::Chrome);
        assert!(!family_of(&reply).mismatches(Family::Chrome));
        // No UA at all is Unknown: never a mismatch, so the bounded retry runs.
        reply.user_agent = None;
        assert_eq!(family_of(&reply), Family::Unknown);
        assert!(!family_of(&reply).mismatches(Family::Chrome));
        // An explicit `solver_family` wins over the UA.
        reply.family = Some("firefox".into());
        reply.user_agent = Some("Chrome/131".into());
        assert_eq!(family_of(&reply), Family::Firefox);
    }

    /// The Camoucat case (WKA82/WKA84): a Firefox solver's cookies can never
    /// satisfy our Chrome engine, so the retry is skipped and the html lane —
    /// which already has the content — is taken immediately.
    #[test]
    fn flow_skips_the_cookie_retry_when_the_families_mismatch() {
        let mut flow = challenge("waf:cloudflare-challenge");
        let mut call = answered(Some("<html>npm content</html>"), "cf_clearance=1");
        call.kind = SolverKind::Cmd;
        call.reply.user_agent = Some("Mozilla/5.0 Gecko/20100101 Firefox/159.0".into());
        assert_eq!(flow.begin(), Action::CallSolver);
        match flow.step(Observation::SolverAnswered(call)) {
            Action::ExtractHtml(html) => assert_eq!(html, "<html>npm content</html>"),
            other => panic!("a family mismatch must go straight to html, got {other:?}"),
        }
        assert_eq!(
            flow.step(Observation::EngineCapture {
                blocked: false,
                reason: None,
                text_len: 1_259,
                retry_ms: 0.0,
            }),
            Action::Keep
        );
        let rec = flow.record();
        assert_eq!(rec.used, "html");
        assert_eq!(rec.retry_skipped, Some(SKIP_FAMILY_MISMATCH));
        assert_eq!(rec.retry_ms, 0.0, "no retry ran, so no retry cost");
        assert_eq!(rec.cookies_imported, 0, "a skipped retry imports nothing");
        assert!(rec.challenge_after.is_none());
        let doc = rec.to_json();
        assert_eq!(doc["solver_retry_skipped"], "family-mismatch");
        assert_eq!(doc["solver_retry_ms"], 0.0);
    }

    /// A same-family (or unknown-family) solver keeps the retry — and its cost
    /// is recorded under `solver_retry_ms`.
    #[test]
    fn flow_retries_a_matching_family_and_records_the_retry_ms() {
        let mut flow = challenge("waf:cloudflare-challenge");
        let mut call = answered(Some("<html>copy</html>"), "cf_clearance=1");
        call.reply.user_agent = Some("Mozilla/5.0 Chrome/131.0.0.0 Safari/537.36".into());
        assert_eq!(flow.begin(), Action::CallSolver);
        match flow.step(Observation::SolverAnswered(call)) {
            Action::RetryEngine(h) => assert_eq!(h.cookies.len(), 1),
            other => panic!("a matching family must retry, got {other:?}"),
        }
        assert_eq!(
            flow.step(Observation::EngineCapture {
                blocked: false,
                reason: None,
                text_len: 900,
                retry_ms: 1_200.0,
            }),
            Action::Keep
        );
        let rec = flow.record();
        assert_eq!(rec.used, "api");
        assert!(rec.retry_skipped.is_none());
        assert_eq!(rec.retry_ms, 1_200.0);
        assert_eq!(rec.cookies_imported, 1);
        assert_eq!(rec.to_json()["solver_retry_ms"], 1_200.0);
    }

    #[test]
    fn flow_mismatch_without_html_keeps_the_block() {
        let mut flow = challenge("waf:cloudflare-challenge");
        let mut call = answered(None, "a=1");
        call.reply.user_agent = Some("Firefox/159.0".into());
        assert_eq!(flow.begin(), Action::CallSolver);
        assert_eq!(flow.step(Observation::SolverAnswered(call)), Action::Keep);
        let rec = flow.record();
        assert_eq!(rec.used, "none");
        assert_eq!(rec.retry_skipped, Some(SKIP_FAMILY_MISMATCH));
        let err = rec.solver_error.unwrap_or_default();
        assert!(err.contains("family-mismatch"), "{err}");
    }

    /// A bounded retry that fails (spawn/readiness/timeout) still records its
    /// wall time and hands over to the html lane, without a bogus error on a
    /// successful result.
    #[test]
    fn flow_retry_failure_records_its_wall_then_uses_the_html() {
        let mut flow = challenge("waf:cloudflare-challenge");
        assert_eq!(flow.begin(), Action::CallSolver);
        match flow.step(Observation::SolverAnswered(answered(
            Some("<html>content</html>"),
            "cf_clearance=1",
        ))) {
            Action::RetryEngine(_) => {}
            other => panic!("{other:?}"),
        }
        match flow.step(Observation::EngineFailed {
            message: "attempt exceeded 8000 ms".to_string(),
            retry_ms: 8_000.0,
        }) {
            Action::ExtractHtml(html) => assert_eq!(html, "<html>content</html>"),
            other => panic!("{other:?}"),
        }
        assert_eq!(
            flow.step(Observation::EngineCapture {
                blocked: false,
                reason: None,
                text_len: 500,
                retry_ms: 0.0,
            }),
            Action::Keep
        );
        let rec = flow.record();
        assert_eq!(rec.used, PROVENANCE_HTML);
        assert_eq!(rec.retry_ms, 8_000.0);
        assert!(
            rec.solver_error.is_none(),
            "a delivered html lane is a success: {:?}",
            rec.solver_error
        );
    }

    #[test]
    fn flow_falls_back_to_the_solver_html() {
        let mut flow = Flow::new(
            Some("waf:datadome".into()),
            "dd.test",
            "https://dd.test/p",
            Family::Chrome,
        );
        assert_eq!(flow.begin(), Action::CallSolver);
        match flow.step(Observation::SolverAnswered(answered(
            Some("<html><body>solver page</body></html>"),
            "dd_cookie_test=1",
        ))) {
            Action::RetryEngine(_) => {}
            other => panic!("expected a cookie retry, got {other:?}"),
        }
        let next = flow.step(Observation::EngineCapture {
            blocked: true,
            reason: Some("waf:datadome".to_string()),
            text_len: 90,
            retry_ms: 0.0,
        });
        match next {
            Action::ExtractHtml(html) => assert!(html.contains("solver page")),
            other => panic!("expected the html fallback, got {other:?}"),
        }
        assert_eq!(
            flow.step(Observation::EngineCapture {
                blocked: false,
                reason: None,
                text_len: 4_000,
                retry_ms: 0.0,
            }),
            Action::Keep
        );
        let rec = flow.record();
        assert_eq!(rec.used, PROVENANCE_HTML, "provenance is solver:html");
        assert_eq!(rec.challenge_before.as_deref(), Some("waf:datadome"));
        assert_eq!(rec.challenge_after.as_deref(), Some("waf:datadome"));
        assert_eq!(rec.cookies_imported, 1);
        assert!(rec.solver_error.is_none());
    }

    #[test]
    fn flow_solver_failure_keeps_the_original_block() {
        let mut flow = challenge("waf:akamai");
        assert_eq!(flow.begin(), Action::CallSolver);
        assert_eq!(
            flow.step(Observation::SolverFailed(
                "solver transport: timed out".to_string()
            )),
            Action::Keep
        );
        let rec = flow.record();
        assert_eq!(rec.used, "none");
        assert_eq!(rec.challenge_before.as_deref(), Some("waf:akamai"));
        assert_eq!(
            rec.solver_error.as_deref(),
            Some("solver transport: timed out")
        );
        assert!(!rec.succeeded());
        assert_eq!(rec.cookies_imported, 0);
    }

    #[test]
    fn flow_budget_exhaustion_keeps_the_original_block() {
        let mut flow = challenge("waf:px");
        assert_eq!(flow.begin(), Action::CallSolver);
        assert_eq!(flow.step(Observation::BudgetExhausted), Action::Keep);
        let rec = flow.record();
        assert_eq!(rec.used, "none");
        assert!(rec
            .solver_error
            .as_deref()
            .unwrap_or_default()
            .contains("--solver-max"));
        assert!(!rec.called());
        assert_eq!(rec.challenge_before.as_deref(), Some("waf:px"));
    }

    #[test]
    fn flow_without_html_stops_after_a_still_blocked_retry() {
        let mut flow = challenge("waf:aws-waf");
        assert_eq!(flow.begin(), Action::CallSolver);
        match flow.step(Observation::SolverAnswered(answered(None, "a=1"))) {
            Action::RetryEngine(_) => {}
            other => panic!("{other:?}"),
        }
        assert_eq!(
            flow.step(Observation::EngineCapture {
                blocked: true,
                reason: Some("waf:aws-waf".to_string()),
                text_len: 50,
                retry_ms: 0.0,
            }),
            Action::Keep,
            "no html to fall back to"
        );
        let rec = flow.record();
        assert_eq!(rec.used, "none");
        assert_eq!(rec.challenge_after.as_deref(), Some("waf:aws-waf"));
    }

    #[test]
    fn flow_rejects_a_solver_html_that_is_itself_a_challenge() {
        let mut flow = challenge("waf:imperva");
        assert_eq!(flow.begin(), Action::CallSolver);
        match flow.step(Observation::SolverAnswered(answered(
            Some("<html>hold</html>"),
            "",
        ))) {
            Action::RetryEngine(_) => {}
            other => panic!("{other:?}"),
        }
        match flow.step(Observation::EngineCapture {
            blocked: true,
            reason: Some("waf:imperva".to_string()),
            text_len: 10,
            retry_ms: 0.0,
        }) {
            Action::ExtractHtml(_) => {}
            other => panic!("{other:?}"),
        }
        assert_eq!(
            flow.step(Observation::EngineCapture {
                blocked: true,
                reason: Some("waf:imperva".to_string()),
                text_len: 10,
                retry_ms: 0.0,
            }),
            Action::Keep
        );
        let rec = flow.record();
        assert_eq!(rec.used, "none", "a challenge html is not content");
        assert_eq!(
            rec.challenge_after.as_deref(),
            Some("waf:imperva"),
            "a refused html lane must report what the engine saw"
        );
        assert!(rec
            .solver_error
            .as_deref()
            .unwrap_or_default()
            .contains("still classified as a challenge"));
    }

    #[test]
    fn flow_empty_retry_falls_through_to_html_exactly_once() {
        let mut flow = challenge("silent-block:200-empty");
        assert_eq!(flow.begin(), Action::CallSolver);
        match flow.step(Observation::SolverAnswered(answered(
            Some("<html>real</html>"),
            "x=1",
        ))) {
            Action::RetryEngine(_) => {}
            other => panic!("{other:?}"),
        }
        // A non-blocked but empty retry is not content.
        match flow.step(Observation::EngineCapture {
            blocked: false,
            reason: None,
            text_len: 0,
            retry_ms: 0.0,
        }) {
            Action::ExtractHtml(h) => assert_eq!(h, "<html>real</html>"),
            other => panic!("{other:?}"),
        }
        assert_eq!(
            flow.step(Observation::EngineCapture {
                blocked: false,
                reason: None,
                text_len: 700,
                retry_ms: 0.0,
            }),
            Action::Keep
        );
        assert_eq!(flow.record().used, PROVENANCE_HTML);
    }
}
