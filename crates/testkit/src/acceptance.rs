//! KYVELIX-W384A: sprint acceptance — structured extraction parity and a
//! matched native-Chrome comparison.
//!
//! The existing scrape runner (W375A) answers "how long until a marker is in
//! the DOM?" with a boolean. Sprint acceptance needs the *data* a scraper
//! would actually consume and a target-independent fingerprint of it:
//!
//! * `title` — `document.title`,
//! * `links` — `a[href]` count (a strong DOM-shape check),
//! * `text_len` / `text_sha` — a normalised `document.body.textContent`
//!   length and FNV-1a 32-bit hash (same JS in every engine, so a match is a
//!   content match, not a Rust-side normalisation artefact).
//!
//! One extraction expression is evaluated on KYVELIX (JSC and QuickJS) and on
//! native Chrome-for-Testing 131 under the same navigation/lifecycle method,
//! then the three structures are compared field by field.
//!
//! The module also supplies the memory/CPU accounting the sprint asks for:
//! RSS and PSS from `/proc` (PSS apportions shared pages, so summing a Chrome
//! process tree is meaningful), and `utime+stime` summed over the same tree.
//! All pure parsers are unit-tested against synthetic `/proc` text.

use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use futures::future::join_all;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::harness::{
    find_burst_event, read_cpu_sample, read_rss_sample, spawn_engine, CdpClient, EngineProcess,
};
use crate::readiness::{descendants, ChromeProcess};

/// The three acceptance sites. `news.ycombinator.com` and
/// `www.wikipedia.org` are deliberately heavier than `example.com`: one is a
/// table-heavy server-rendered board, the other a large linked portal.
#[derive(Debug, Clone, Copy)]
pub struct Site {
    pub key: &'static str,
    pub name: &'static str,
    pub url: &'static str,
}

pub const SITES: &[Site] = &[
    Site {
        key: "example",
        name: "example.com",
        url: "https://example.com/",
    },
    Site {
        key: "hn",
        name: "news.ycombinator.com",
        url: "https://news.ycombinator.com/",
    },
    Site {
        key: "wiki",
        name: "www.wikipedia.org",
        url: "https://www.wikipedia.org/",
    },
];

/// Look up a site by key or host fragment; the CLI accepts both.
pub fn site_for_key(key: &str) -> Option<Site> {
    SITES
        .iter()
        .copied()
        .find(|s| s.key == key || s.name == key || s.url.contains(key))
}

/// The single extraction expression used on every target.
///
/// FNV-1a is implemented in JS over UTF-16 code units so JSC, QuickJS and V8
/// produce the same hash. Whitespace is collapsed first: engines may preserve
/// line endings differently in `textContent`, but the scraper's content is the
/// collapsed text. `raw_len` is kept beside it for diagnostics.
pub const STRUCTURED_EXPR: &str = "(() => { try { \
  const t = (typeof document.title === 'string') ? document.title : ''; \
  const body = (document.body && typeof document.body.textContent === 'string') ? document.body.textContent : ''; \
  const norm = body.replace(/[\\s\\uFEFF\\xA0]+/g, ' ').trim(); \
  let h = 0x811c9dc5 >>> 0; \
  for (let i = 0; i < norm.length; i++) { h = Math.imul(h ^ norm.charCodeAt(i), 0x01000193) >>> 0; } \
  let links = -1; \
  try { links = document.querySelectorAll('a[href]').length; } catch (e) { \
    try { const as = document.getElementsByTagName('a'); let n = 0; \
      for (let i = 0; i < as.length; i++) { if (as[i].getAttribute && as[i].getAttribute('href') != null) n++; } \
      links = n; } catch (e2) {} \
  } \
  let status = 0; \
  try { const nav = (typeof performance !== 'undefined' && performance.getEntriesByType) \
      ? (performance.getEntriesByType('navigation') || [])[0] : null; \
    if (nav && nav.responseStatus) status = nav.responseStatus | 0; } catch (e3) {} \
  return JSON.stringify({ title: t, links: links, text_len: norm.length, raw_len: body.length, \
           text_sha: ('00000000' + h.toString(16)).slice(-8), status: status, \
           sample: norm.slice(0, 2000).toLowerCase() }); \
} catch (e) { return JSON.stringify({ error: String(e), title: '', links: -1, text_len: -1, raw_len: -1, text_sha: '', status: 0, sample: '' }); } })()";

/// One structured extraction. `error` is `Some` only when the expression
/// itself threw; a thrown expression is never treated as a content match.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Structured {
    pub title: String,
    pub links: i64,
    pub text_len: i64,
    pub raw_len: i64,
    pub text_sha: String,
    /// KYVELIX-W711A: `PerformanceNavigationTiming.responseStatus` (0 = n/a).
    #[serde(default)]
    pub status: i64,
    /// KYVELIX-W711A: lower-cased leading text used for block keyword
    /// scanning (never part of the cross-engine parity compare).
    #[serde(default)]
    pub sample: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl Structured {
    /// The extracted page as block-detection facts (link/heading/script counts
    /// not sampled here are 0; status, title and the text sample are enough to
    /// recognise a throttle/challenge/consent shape).
    pub fn page_facts(&self) -> crate::scrape::PageFacts {
        crate::scrape::PageFacts {
            title: self.title.clone(),
            text_len: self.text_len.max(0) as usize,
            links: self.links.max(0) as usize,
            headings: 0,
            scripts: 0,
            captcha_hits: 0,
            challenge_hits: 0,
            status: self.status.clamp(0, u16::MAX as i64) as u16,
            sample: self.sample.clone(),
            error: self.error.clone(),
            // KYVELIX-WKA43: no cookie/script/DOM witness on this path.
            waf: crate::waf::WafSignals::default(),
        }
    }

    /// KYVELIX-W711A: `None` unless the page is a known block/interstitial.
    pub fn block_reason(&self) -> Option<String> {
        if self.error.is_some() {
            return None;
        }
        crate::scrape::detect_block(&self.page_facts())
    }

    pub fn blocked(&self) -> bool {
        self.block_reason().is_some()
    }

    /// The predicate for "the scraper's data is present": a non-empty title
    /// and body text, with no expression error, and NOT a known
    /// block/interstitial page (a "Server Busy" page has a title and text but
    /// contains no scraped data). Link count may legitimately be `-1` on an
    /// engine missing `querySelectorAll`, so it is reported but not required.
    pub fn ready(&self) -> bool {
        self.error.is_none()
            && !self.title.is_empty()
            && self.text_len > 0
            && !self.blocked()
    }
}

/// Parse the `Runtime.evaluate` (`returnByValue`) response into a
/// [`Structured`]. Pure, so both CDP dialects (`{result:{value:…}}`, and a
/// stringified value) are testable without a browser.
pub fn parse_structured_response(resp: &Value) -> Option<Structured> {
    let value = resp.get("result")?.get("value")?;
    let value = if let Some(s) = value.as_str() {
        serde_json::from_str::<Value>(s).ok()?
    } else {
        value.clone()
    };
    if !value.is_object() {
        return None;
    }
    let get_i64 = |k: &str| value.get(k).and_then(Value::as_i64).unwrap_or(-1);
    Some(Structured {
        title: value
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        links: get_i64("links"),
        text_len: get_i64("text_len"),
        raw_len: get_i64("raw_len"),
        text_sha: value
            .get("text_sha")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        status: value.get("status").and_then(Value::as_i64).unwrap_or(0),
        sample: value
            .get("sample")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        error: value
            .get("error")
            .and_then(Value::as_str)
            .map(ToString::to_string),
    })
}

/// Evaluate the structured expression once. `None` means the CDP round trip
/// failed; an expressed error is returned as [`Structured::error`].
pub async fn eval_structured(cdp: &mut CdpClient, session: &str) -> Option<Structured> {
    let resp = cdp
        .call(
            "Runtime.evaluate",
            json!({ "expression": STRUCTURED_EXPR, "returnByValue": true }),
            Some(session),
        )
        .await
        .ok()?;
    parse_structured_response(&resp)
}

/// Poll the structured expression until the data is ready. The first check is
/// immediate (a page whose data is already present costs one round trip) and
/// there is no settle sleep after success.
pub async fn wait_structured(
    cdp: &mut CdpClient,
    session: &str,
    nav_send: Instant,
    timeout: Duration,
    poll: Duration,
) -> (Option<Structured>, f64, u32) {
    let deadline = Instant::now() + timeout;
    let mut checks = 0u32;
    let mut last: Option<Structured> = None;
    loop {
        checks = checks.saturating_add(1);
        if let Some(s) = eval_structured(cdp, session).await {
            if s.ready() {
                return (
                    Some(s),
                    nav_send.elapsed().as_secs_f64() * 1000.0,
                    checks,
                );
            }
            last = Some(s);
        }
        let now = Instant::now();
        if now >= deadline {
            return (
                last,
                nav_send.elapsed().as_secs_f64() * 1000.0,
                checks,
            );
        }
        tokio::time::sleep(poll.min(deadline.saturating_duration_since(now))).await;
    }
}

// ===========================================================================
// /proc accounting
// ===========================================================================

/// Parse one `Field:  <n> kB` line (e.g. `Pss:`) out of `/proc/<pid>/smaps_rollup`.
pub fn parse_smaps_field_kb(text: &str, field: &str) -> Option<u64> {
    let prefix = format!("{}:", field);
    for line in text.lines() {
        if let Some(rest) = line.trim_start().strip_prefix(&prefix) {
            let rest = rest.trim();
            return rest
                .strip_suffix("kB")
                .unwrap_or(rest)
                .trim()
                .parse::<u64>()
                .ok();
        }
    }
    None
}

/// `(pid, ppid)` for every process, from `/proc/<pid>/stat`. Field 2 (`comm`)
/// is parenthesised and may contain spaces, so the split happens after the
/// LAST `)`.
pub fn read_ppid_table() -> Vec<(u32, u32)> {
    let mut out = Vec::new();
    let Ok(dir) = fs::read_dir("/proc") else {
        return out;
    };
    for entry in dir.flatten() {
        let name = entry.file_name();
        let Some(pid) = name.to_string_lossy().parse::<u32>().ok() else {
            continue;
        };
        let Ok(text) = fs::read_to_string(format!("/proc/{pid}/stat")) else {
            continue;
        };
        let Some(close) = text.rfind(')') else {
            continue;
        };
        let fields: Vec<&str> = text[close + 1..].split_whitespace().collect();
        if let Some(ppid) = fields.get(1).and_then(|s| s.parse::<u32>().ok()) {
            out.push((pid, ppid));
        }
    }
    out
}

/// Root plus every live descendant, sorted and de-duplicated.
pub fn tree_pids(root: u32) -> Vec<u32> {
    let mut pids = descendants(root, &read_ppid_table());
    pids.push(root);
    pids.sort_unstable();
    pids.dedup();
    pids
}

/// Sum RSS and PSS (KiB) over a process tree. PSS is the number to compare
/// across process models: summing children's RSS double-counts shared pages,
/// while PSS already apportions them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct TreeMem {
    pub rss_kb: u64,
    pub pss_kb: u64,
    pub processes: usize,
}

pub fn read_tree_mem(root: u32) -> TreeMem {
    let mut out = TreeMem::default();
    for pid in tree_pids(root) {
        if let Some(rss) = read_rss_sample(pid) {
            out.rss_kb = out.rss_kb.saturating_add(rss.rss_kb);
            out.processes += 1;
        }
        if let Ok(text) = fs::read_to_string(format!("/proc/{pid}/smaps_rollup")) {
            if let Some(pss) = parse_smaps_field_kb(&text, "Pss") {
                out.pss_kb = out.pss_kb.saturating_add(pss);
            }
        }
    }
    out
}

/// Sum `utime+stime` (ms) over a process tree.
pub fn read_tree_cpu_ms(root: u32) -> f64 {
    tree_pids(root)
        .into_iter()
        .filter_map(read_cpu_sample)
        .map(|c| c.total_ms())
        .sum()
}

// ===========================================================================
// Spawn / drive
// ===========================================================================

/// Which browser an acceptance run drives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    Jsc,
    QuickJs,
    Chrome,
}

impl Target {
    pub fn key(&self) -> &'static str {
        match self {
            Self::Jsc => "jsc",
            Self::QuickJs => "quickjs",
            Self::Chrome => "chrome",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "jsc" => Some(Self::Jsc),
            "quickjs" | "qjs" => Some(Self::QuickJs),
            "chrome" => Some(Self::Chrome),
            _ => None,
        }
    }
    pub fn is_engine(&self) -> bool {
        !matches!(self, Self::Chrome)
    }
}

/// A spawned target. The variants' `Drop` implementations already kill the
/// process tree; `kill` exists so the caller can stop it before sampling is
/// finished (and to make the intent explicit).
pub enum Spawned {
    Engine(EngineProcess),
    Chrome(ChromeProcess),
}

impl Spawned {
    pub fn pid(&self) -> u32 {
        match self {
            Self::Engine(p) => p.pid,
            Self::Chrome(p) => p.pid,
        }
    }
    pub fn ws_url(&self) -> &str {
        match self {
            Self::Engine(p) => &p.ws_url,
            Self::Chrome(p) => &p.ws_url,
        }
    }
    pub fn kill(&mut self) {
        match self {
            Self::Engine(p) => p.kill(),
            Self::Chrome(p) => p.kill(),
        }
    }
}

/// Spawn one fresh target process. Chrome is launched from the pinned
/// Chrome-for-Testing binary with a throwaway profile outside the repo.
pub fn spawn_target(
    target: Target,
    engine: &str,
    chrome: &str,
    port: u16,
    profile_tag: &str,
) -> Result<Spawned> {
    match target {
        Target::Jsc | Target::QuickJs => {
            let backend = if target == Target::Jsc { "jsc" } else { "quickjs" };
            let proc = spawn_engine(engine, port, &["--js-backend", backend])?;
            Ok(Spawned::Engine(proc))
        }
        Target::Chrome => {
            let profile = std::env::temp_dir()
                .join("opencode")
                .join(format!("w384a-chrome-{}-{}", std::process::id(), profile_tag));
            let proc = ChromeProcess::spawn(chrome, port, &profile)?;
            Ok(Spawned::Chrome(proc))
        }
    }
}

/// Create + attach a flattened tab session and enable the domains every run
/// needs. Returns `(session_id, dcl_ms, load_ms)` from the navigation burst.
pub async fn open_tab(cdp: &mut CdpClient) -> Result<String> {
    let target_id: String = cdp
        .call("Target.createTarget", json!({ "url": "about:blank" }), None)
        .await?
        .get("targetId")
        .and_then(|t| t.as_str())
        .context("Target.createTarget returned no targetId")?
        .to_string();
    let session: String = cdp
        .call(
            "Target.attachToTarget",
            json!({ "targetId": target_id, "flatten": true }),
            None,
        )
        .await?
        .get("sessionId")
        .and_then(|s| s.as_str())
        .context("Target.attachToTarget returned no sessionId")?
        .to_string();
    cdp.call("Runtime.enable", json!({}), Some(&session)).await?;
    cdp.call("Page.enable", json!({}), Some(&session)).await?;
    Ok(session)
}

/// One navigation + extraction over an already-open tab. Returns the TTE and
/// structured data; `nav_ms`/`dcl_ms`/`load_ms` are the burst offsets.
pub async fn navigate_and_extract(
    cdp: &mut CdpClient,
    session: &str,
    url: &str,
    timeout: Duration,
    poll: Duration,
) -> Result<(Option<Structured>, f64, f64, f64, f64, u32)> {
    let nav_send = Instant::now();
    let nav = cdp
        .call_collecting_events_split(
            "Page.navigate",
            json!({ "url": url }),
            Some(session),
            // The response may take the whole navigation window on KYVELIX
            // (its Page.navigate blocks until commit/load), but the trailing
            // loadEventFired must not hold extraction hostage for that long
            // when a concurrent tab misses the event.
            timeout,
            Duration::from_millis(250),
            &["Page.loadEventFired"],
        )
        .await?;
    if let Some(err) = nav.response.get("errorText") {
        anyhow::bail!("Page.navigate error: {err}");
    }
    let nav_ms = nav.response_after_ms;
    let dcl_ms = find_burst_event(&nav.events, "Page.domContentEventFired", Some(session))
        .map(|e| e.arrived_after_ms)
        .unwrap_or(0.0);
    let load_ms = find_burst_event(&nav.events, "Page.loadEventFired", Some(session))
        .map(|e| e.arrived_after_ms)
        .unwrap_or(0.0);
    let (data, tte_ms, checks) = wait_structured(cdp, session, nav_send, timeout, poll).await;
    Ok((data, tte_ms, nav_ms, dcl_ms, load_ms, checks))
}

/// Capture `dt` from `start` to now in ms (a helper for CPU% / jobs-per-sec).
pub fn elapsed_ms(start: Instant) -> f64 {
    start.elapsed().as_secs_f64() * 1000.0
}

/// Extractions per second (one job finishes in `tte_ms`).
pub fn jobs_per_sec_one(tte_ms: f64) -> f64 {
    if tte_ms <= 0.0 {
        0.0
    } else {
        1000.0 / tte_ms
    }
}

/// Jobs per second for a batch: `n` completed in `wall_ms`.
pub fn jobs_per_sec_batch(n: usize, wall_ms: f64) -> f64 {
    if wall_ms <= 0.0 {
        0.0
    } else {
        n as f64 * 1000.0 / wall_ms
    }
}

/// Percent CPU of one core-equivalent: CPU ms burned per wall ms.
pub fn cpu_pct(cpu_ms: f64, wall_ms: f64) -> f64 {
    if wall_ms <= 0.0 {
        0.0
    } else {
        cpu_ms * 100.0 / wall_ms
    }
}

/// True when this PID still exists (used to avoid a misleading zero sample).
pub fn pid_alive(pid: u32) -> bool {
    Path::new(&format!("/proc/{pid}")).exists()
}

/// Accounting for one concurrent-tab batch: the wall window starts when the
/// last tab is attached and every navigation is launched, and ends when the
/// last extraction completes. `rss/pss` are the post-batch live-tree numbers.
#[derive(Debug, Clone, Copy, Default, Serialize)]
pub struct BatchAccount {
    pub wall_ms: f64,
    pub cpu_ms: f64,
    pub rss_kb: u64,
    pub pss_kb: u64,
    pub processes: usize,
}

/// One tab's result inside a concurrent batch. A per-tab navigation failure
/// is recorded here instead of aborting the whole batch, so a 20-tab run
/// reports "17/20 extracted" with the failing sites rather than no data.
#[derive(Debug, Clone, Serialize)]
pub struct BatchTab {
    pub index: usize,
    pub site: String,
    pub data: Option<Structured>,
    pub tte_ms: f64,
    pub checks: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Run N tabs concurrently. Each tab owns its own CDP WebSocket (the engine
/// and Chrome both accept multiple browser-level connections), so the
/// navigations genuinely overlap instead of being serialised by one client.
pub async fn run_tab_batch(
    ws_url: &str,
    pid: u32,
    tabs: usize,
    sites: &[Site],
    timeout: Duration,
    poll: Duration,
) -> Result<(Vec<BatchTab>, BatchAccount)> {
    // Phase 1: create/attach every tab (concurrently), keeping each tab on its
    // own connection so the phase-2 navigations cannot block one another.
    let setups = (0..tabs).map(|i| {
        let ws = ws_url.to_string();
        async move {
            let mut cdp = CdpClient::connect(&ws).await?;
            let session = open_tab(&mut cdp).await?;
            Ok::<_, anyhow::Error>((i, cdp, session))
        }
    });
    let mut opened = Vec::with_capacity(tabs);
    for res in join_all(setups).await {
        opened.push(res?);
    }

    // Phase 2: navigate all tabs against one common start instant.
    let cpu_start = read_tree_cpu_ms(pid);
    let start = Instant::now();
    let runs = opened.into_iter().map(|(i, mut cdp, session)| {
        let site = sites[i % sites.len()];
        async move {
            let t0 = Instant::now();
            match navigate_and_extract(&mut cdp, &session, site.url, timeout, poll).await {
                Ok((data, tte_ms, _nav, _dcl, _load, checks)) => BatchTab {
                    index: i,
                    site: site.key.to_string(),
                    data,
                    tte_ms,
                    checks,
                    error: None,
                },
                Err(e) => BatchTab {
                    index: i,
                    site: site.key.to_string(),
                    data: None,
                    tte_ms: elapsed_ms(t0),
                    checks: 0,
                    error: Some(format!("{e:#}")),
                },
            }
        }
    });
    let mut out = Vec::with_capacity(tabs);
    for res in join_all(runs).await {
        out.push(res);
    }
    let wall_ms = elapsed_ms(start);
    let cpu_ms = (read_tree_cpu_ms(pid) - cpu_start).max(0.0);
    let mem = read_tree_mem(pid);
    Ok((
        out,
        BatchAccount {
            wall_ms,
            cpu_ms,
            rss_kb: mem.rss_kb,
            pss_kb: mem.pss_kb,
            processes: mem.processes,
        },
    ))
}

// ===========================================================================
// Unit tests
// ===========================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn three_sites_are_pinned() {
        assert_eq!(SITES.len(), 3);
        let keys: Vec<&str> = SITES.iter().map(|s| s.key).collect();
        assert_eq!(keys, vec!["example", "hn", "wiki"]);
        assert!(SITES.iter().all(|s| s.url.starts_with("https://")));
    }

    #[test]
    fn structured_expr_has_the_three_fields_and_fnv() {
        assert!(STRUCTURED_EXPR.contains("document.title"));
        assert!(STRUCTURED_EXPR.contains("querySelectorAll"));
        assert!(STRUCTURED_EXPR.contains("text_sha"));
        assert!(STRUCTURED_EXPR.contains("Math.imul"));
    }

    #[test]
    fn parse_structured_reads_a_cdp_object_value() {
        let resp = json!({
            "result": { "value": {
                "title": "Example Domain", "links": 1, "text_len": 129,
                "raw_len": 129, "text_sha": "abc12345"
            }}
        });
        let s = parse_structured_response(&resp).unwrap();
        assert_eq!(s.title, "Example Domain");
        assert_eq!(s.links, 1);
        assert_eq!(s.text_len, 129);
        assert_eq!(s.text_sha, "abc12345");
        assert!(s.ready());
    }

    #[test]
    fn parse_structured_accepts_a_stringified_value_and_flags_errors() {
        let inner = json!({"error":"boom","title":"","links":-1,"text_len":-1,"raw_len":-1,"text_sha":""});
        let resp = json!({"result": {"value": inner.to_string()}});
        let s = parse_structured_response(&resp).unwrap();
        assert_eq!(s.error.as_deref(), Some("boom"));
        assert!(!s.ready(), "an expression error is never readiness");
    }

    #[test]
    fn parse_structured_rejects_non_object_values() {
        assert!(parse_structured_response(&json!({"result": {"value": 42}})).is_none());
        assert!(parse_structured_response(&json!({})).is_none());
    }

    // ------------------------------------------------------------------
    // KYVELIX-W711A: block/interstitial pages are not "ready" data
    // ------------------------------------------------------------------

    #[test]
    fn structured_throttle_page_is_blocked_not_ready() {
        // W709A: Amazon "Server Busy" — title + 813 B text, 2.86 KB body.
        let resp = json!({
            "result": { "value": {
                "title": "Server Busy", "links": 1, "text_len": 813,
                "raw_len": 860, "text_sha": "deadbeef",
                "status": 200,
                "sample": "sorry something went wrong on our end. click the button below to continue shopping"
            }}
        });
        let s = parse_structured_response(&resp).unwrap();
        assert!(s.blocked(), "a throttle page is a block, not data");
        assert_eq!(s.block_reason().as_deref(), Some("title-keyword:server busy"));
        assert!(!s.ready(), "a block page is never a readiness match");

        // With the HTTP status exposed, the refusal is classified first.
        let resp = json!({
            "result": { "value": {
                "title": "Request blocked", "links": 0, "text_len": 120,
                "raw_len": 120, "text_sha": "x", "status": 429, "sample": ""
            }}
        });
        let s = parse_structured_response(&resp).unwrap();
        assert_eq!(s.block_reason().as_deref(), Some("http-status-429"));
    }

    #[test]
    fn structured_amazon_continue_shopping_interstitial_is_blocked() {
        // KYVELIX-W718A: the exact 142-char Amazon "continue shopping" gate
        // page W717A counted as extracted (title "Amazon.com", 2 links,
        // 0 scripts, status 200).
        let resp = json!({
            "result": { "value": {
                "title": "Amazon.com", "links": 2, "text_len": 142,
                "raw_len": 150, "text_sha": "abc123", "status": 200,
                "sample": "to discuss automated access to amazon data please contact api-services-support@amazon.com. please click the button below to continue shopping."
            }}
        });
        let s = parse_structured_response(&resp).unwrap();
        assert!(s.blocked(), "a continue-shopping gate is a block, not data");
        assert_eq!(
            s.block_reason().as_deref(),
            Some("interstitial:continue shopping")
        );
        assert!(!s.ready(), "a gate page is never a readiness match");

        // A genuine 125-char page (example.com shape) stays ready.
        let good = parse_structured_response(&json!({
            "result": { "value": {
                "title": "Example Domain", "links": 1, "text_len": 125,
                "raw_len": 130, "text_sha": "cafe", "status": 200,
                "sample": "this domain is for use in illustrative examples in documents"
            }}
        }))
        .unwrap();
        assert!(!good.blocked());
        assert!(good.ready());
    }

    #[test]
    fn structured_genuine_page_and_expression_error_are_unchanged() {
        let good = parse_structured_response(&json!({
            "result": { "value": {
                "title": "Hacker News", "links": 240, "text_len": 9000,
                "raw_len": 9100, "text_sha": "cafef00d", "status": 200,
                "sample": "hacker news new past comments ask show jobs"
            }}
        }))
        .unwrap();
        assert!(!good.blocked());
        assert!(good.ready());
        // The old contract still holds for a thrown expression.
        let bad = parse_structured_response(&json!({
            "result": { "value": "{\"error\":\"boom\",\"title\":\"\",\"links\":-1,\"text_len\":-1,\"raw_len\":-1,\"text_sha\":\"\"}" }
        }))
        .unwrap();
        assert!(!bad.ready());
        assert!(!bad.blocked());
    }

    #[test]
    fn smaps_pss_parser_reads_kb_and_ignores_other_fields() {
        let text = "Rss:  1024 kB\nPss:   768 kB\nPss_Anon: 12 kB\n";
        assert_eq!(parse_smaps_field_kb(text, "Pss"), Some(768));
        assert_eq!(parse_smaps_field_kb(text, "Pss_Anon"), Some(12));
        assert_eq!(parse_smaps_field_kb(text, "Missing"), None);
    }

    #[test]
    fn jobs_and_cpu_formulas_are_defined_for_zero() {
        assert_eq!(jobs_per_sec_one(0.0), 0.0);
        assert_eq!(jobs_per_sec_batch(20, 0.0), 0.0);
        assert_eq!(cpu_pct(10.0, 0.0), 0.0);
        assert!((jobs_per_sec_one(100.0) - 10.0).abs() < 1e-9);
        assert!((jobs_per_sec_batch(20, 2000.0) - 10.0).abs() < 1e-9);
        assert!((cpu_pct(50.0, 100.0) - 50.0).abs() < 1e-9);
    }

    #[test]
    fn target_parsing_is_explicit() {
        assert_eq!(Target::parse("jsc"), Some(Target::Jsc));
        assert_eq!(Target::parse("quickjs"), Some(Target::QuickJs));
        assert_eq!(Target::parse("qjs"), Some(Target::QuickJs));
        assert_eq!(Target::parse("chrome"), Some(Target::Chrome));
        assert_eq!(Target::parse("v8"), None);
    }
}