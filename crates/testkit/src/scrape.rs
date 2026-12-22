//! KYVELIX-W375A: scraping performance benchmark helpers.
//!
//! The W301A/W338A phase harness waited on two harness-owned artifacts after
//! navigation: a first-paint wait (~258 ms in the bottleneck hunt) and a fixed
//! 100 ms settle sleep before the final RSS sample. A scraper does not care
//! when the browser painted or when an arbitrary settle window elapsed — it
//! cares when the requested data is present in the DOM.
//!
//! This module supplies the event-driven replacement:
//!
//! * a per-site extraction predicate (`extraction_expr_for`) that returns
//!   `true` the instant the requested marker is in the title/body,
//! * [`wait_for_extraction`] which evaluates the predicate immediately and
//!   returns at the first `true` (no fixed sleep after the data is ready),
//! * the legacy wait (`LEGACY_SETTLE` + first-paint requirement) kept
//!   behind `--legacy-waits` as a reference,
//! * pure aggregation/rendering (median/p95 over N independent runs).

use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::harness::{CdpClient, PAINT_POLL_EXPR};

/// The fixed settle window the legacy benchmark slept before sampling final
/// RSS (retained only under `--legacy-waits`).
pub const LEGACY_SETTLE: Duration = Duration::from_millis(100);

/// Default extraction predicate timeout for a live page.
pub const DEFAULT_EXTRACT_TIMEOUT: Duration = Duration::from_secs(30);

/// Default extraction poll interval. The first check is immediate; this only
/// paces a page whose data is populated asynchronously after the commit.
pub const DEFAULT_EXTRACT_POLL: Duration = Duration::from_millis(2);

/// One scraping-corpus target: a stable key, the URL and a marker string whose
/// presence in the document title/body means the requested data is available.
#[derive(Debug, Clone, Copy)]
pub struct ScrapeSite {
    pub name: &'static str,
    pub url: &'static str,
    pub marker: &'static str,
}

/// The live scraping corpus compared QuickJS vs JSC (KYVELIX-W375A).
pub const SCRAPE_CORPUS: &[ScrapeSite] = &[
    ScrapeSite {
        name: "example.com",
        url: "https://example.com/",
        marker: "Example Domain",
    },
    ScrapeSite {
        name: "news.ycombinator.com",
        url: "https://news.ycombinator.com/",
        marker: "Hacker News",
    },
    ScrapeSite {
        name: "en.wikipedia.org",
        url: "https://www.wikipedia.org/",
        marker: "Wikipedia",
    },
    ScrapeSite {
        name: "github.com",
        url: "https://github.com/robots.txt",
        marker: "GitHub",
    },
];

/// Look up the corpus site for a URL (host match or exact URL), falling back
/// to the URL's host as the site name and an empty marker.
pub fn site_for_url(url: &str) -> ScrapeSite {
    if let Some(s) = SCRAPE_CORPUS
        .iter()
        .find(|s| url == s.url || url.trim_end_matches('/') == s.url.trim_end_matches('/'))
    {
        return *s;
    }
    // Host-family aliases: www.wikipedia.org / en.m.wikipedia.org are still
    // "wikipedia"; a github.com subpath is still "github"; etc.
    let aliases: &[(&str, &str)] = &[
        ("example.com", "example.com"),
        ("ycombinator.com", "news.ycombinator.com"),
        ("wikipedia.org", "en.wikipedia.org"),
        ("github.com", "github.com"),
    ];
    for (needle, name) in aliases {
        if url.contains(needle) {
            if let Some(s) = SCRAPE_CORPUS.iter().find(|s| s.name == *name) {
                return *s;
            }
        }
    }
    ScrapeSite {
        name: "custom",
        url: "",
        marker: "",
    }
}

/// Render a JS string literal safely for embedding in the extraction
/// predicate (backslash, quotes and line terminators escaped).
pub fn js_string_literal(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\'' => out.push_str("\\'"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\u{2028}' => out.push_str("\\u2028"),
            '\u{2029}' => out.push_str("\\u2029"),
            c => out.push(c),
        }
    }
    out.push('\'');
    out
}

/// The event-driven extraction predicate for a marker string: `true` when the
/// document title or body text contains the marker. Never throws.
pub fn extraction_expr_for(marker: &str) -> String {
    let lit = js_string_literal(marker);
    format!(
        "(() => {{ try {{ \
         const t = (typeof document.title === 'string') ? document.title : ''; \
         const b = (document.body && document.body.textContent) ? document.body.textContent : \
                   ((document.documentElement && document.documentElement.textContent) || ''); \
         return t.indexOf({lit}) >= 0 || b.indexOf({lit}) >= 0; \
         }} catch (e) {{ return false; }} }})()"
    )
}

/// The generic extraction predicate used by the phase harness when no
/// `--extract` expression is given: requested data = non-empty body text.
pub const DEFAULT_EXTRACTION_EXPR: &str =
    "(() => { try { const b = (document.body && document.body.textContent) || ''; return b.trim().length > 0; } catch (e) { return false; } })()";

/// Read a `Runtime.evaluate` (`returnByValue`) response as a boolean
/// predicate. Accepts a JSON boolean or a non-zero number; errors/undefined
/// read as `None`, never as `true`.
pub fn evaluate_extraction_result(resp: &Value) -> Option<bool> {
    if resp.get("exceptionDetails").is_some() {
        return Some(false);
    }
    let value = resp.get("result")?.get("value")?;
    if let Some(b) = value.as_bool() {
        return Some(b);
    }
    if let Some(n) = value.as_f64() {
        return Some(n != 0.0);
    }
    if let Some(s) = value.as_str() {
        return Some(!s.is_empty());
    }
    None
}

/// Read a `Runtime.evaluate` (`returnByValue`) response as a paint-poll
/// number (legacy path only).
pub fn evaluate_paint_number(resp: &Value) -> Option<f64> {
    resp.get("result")
        .and_then(|r| r.get("value"))
        .and_then(Value::as_f64)
}

/// Result of waiting for the requested data to be present.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ExtractionOutcome {
    /// `true` when the predicate returned true before the timeout.
    pub found: bool,
    /// Milliseconds from the navigation send to the successful evaluation.
    pub ready_ms: f64,
    /// Number of predicate evaluations performed (1 = already present on the
    /// very first check, i.e. zero polling waits).
    pub checks: u32,
    /// Last observed predicate value (None when evaluation failed).
    pub last: Option<bool>,
}

/// Evaluate `expr` immediately and return at the first `true`. There is NO
/// sleep after the data is ready and NO settle window: a page whose data is
/// already present costs exactly one CDP `Runtime.evaluate` round trip.
pub async fn wait_for_extraction(
    cdp: &mut CdpClient,
    session: &str,
    expr: &str,
    nav_send: Instant,
    timeout: Duration,
    poll: Duration,
) -> ExtractionOutcome {
    let deadline = Instant::now() + timeout;
    let mut checks: u32 = 0;
    let mut last: Option<bool> = None;
    loop {
        checks = checks.saturating_add(1);
        match cdp
            .call(
                "Runtime.evaluate",
                json!({ "expression": expr, "returnByValue": true }),
                Some(session),
            )
            .await
        {
            Ok(resp) => {
                last = evaluate_extraction_result(&resp);
                if last == Some(true) {
                    return ExtractionOutcome {
                        found: true,
                        ready_ms: nav_send.elapsed().as_secs_f64() * 1000.0,
                        checks,
                        last,
                    };
                }
            }
            Err(_) => {
                // A closed socket or a wedged engine is retried until the
                // deadline; the caller's timeout is the hard bound.
            }
        }
        let now = Instant::now();
        if now >= deadline {
            return ExtractionOutcome {
                found: false,
                ready_ms: nav_send.elapsed().as_secs_f64() * 1000.0,
                checks,
                last,
            };
        }
        let remaining = deadline.saturating_duration_since(now);
        tokio::time::sleep(poll.min(remaining)).await;
    }
}

/// Legacy first-paint wait: evaluate the old body-child paint poll until it
/// reports a non-empty body. Only called under `--legacy-waits` as the
/// reference for the overhead this wave removes.
pub async fn legacy_wait_for_paint(
    cdp: &mut CdpClient,
    session: &str,
    nav_send: Instant,
    timeout: Duration,
    poll: Duration,
) -> f64 {
    let deadline = Instant::now() + timeout;
    loop {
        if let Ok(resp) = cdp
            .call(
                "Runtime.evaluate",
                json!({ "expression": PAINT_POLL_EXPR, "returnByValue": true }),
                Some(session),
            )
            .await
        {
            if evaluate_paint_number(&resp).unwrap_or(0.0) > 0.0 {
                return nav_send.elapsed().as_secs_f64() * 1000.0;
            }
        }
        let now = Instant::now();
        if now >= deadline {
            return nav_send.elapsed().as_secs_f64() * 1000.0;
        }
        tokio::time::sleep(poll.min(deadline.saturating_duration_since(now))).await;
    }
}

/// One measured scraping run (fresh engine, one page).
#[derive(Debug, Clone)]
pub struct ScrapeRun {
    /// Corpus key (e.g. `example.com`).
    pub site: String,
    pub url: String,
    /// The `--js-backend` value requested for this run (`jsc`, `quickjs`, …).
    pub backend_requested: String,
    /// Stack-probe verdict: the backend that actually served the page.
    pub detected: &'static str,
    /// spawn → DevTools banner (ms).
    pub boot_ms: f64,
    /// `Page.navigate` round trip (document fetch + commit, ms).
    pub navigate_ms: f64,
    /// `Page.domContentEventFired` arrival offset from the navigation send.
    pub dcl_ms: f64,
    /// `Page.loadEventFired` arrival offset from the navigation send.
    pub load_ms: f64,
    /// `Page.lifecycleEvent firstPaint` arrival offset (0 when absent).
    pub first_paint_ms: f64,
    /// CLEAN time-to-correct-extraction: navigation send → requested data
    /// present (ms). Excludes every harness settle/wait.
    pub extraction_ms: f64,
    /// Whether the extraction predicate became true.
    pub extraction_found: bool,
    /// Number of predicate evaluations (1 = ready immediately).
    pub extraction_checks: u32,
    /// KYVELIX-W469A: readiness was satisfied by the native fast path
    /// (`Kyvelix.extract`, no `Runtime.evaluate`).
    pub native_ready: bool,
    /// True when the legacy waits were enabled for this run.
    pub legacy_waits: bool,
    /// Legacy first-paint wait result (ms from navigation send; 0 if n/a).
    pub legacy_paint_ms: f64,
    /// Legacy fixed settle window (ms).
    pub legacy_settle_ms: f64,
    /// Legacy total: navigation send → end of settle window (ms).
    pub legacy_total_ms: f64,
    /// Whole-engine RSS sampled at the end (KiB).
    pub rss_kb: u64,
}

impl ScrapeRun {
    /// Extraction latency after DCL (0 when DCL is unknown or later).
    pub fn post_dcl_ms(&self) -> f64 {
        (self.extraction_ms - self.dcl_ms).max(0.0)
    }
}

/// Aggregated median/p95 for one (site, requested backend, detected backend,
/// legacy flag) group.
#[derive(Debug, Clone)]
pub struct ScrapeAggregate {
    pub site: String,
    pub url: String,
    pub backend_requested: String,
    pub detected: &'static str,
    pub legacy_waits: bool,
    pub n: usize,
    pub found: usize,
    pub boot_median_ms: f64,
    pub boot_p95_ms: f64,
    pub navigate_median_ms: f64,
    pub navigate_p95_ms: f64,
    pub dcl_median_ms: f64,
    pub dcl_p95_ms: f64,
    pub extraction_median_ms: f64,
    pub extraction_p95_ms: f64,
    pub extraction_min_ms: f64,
    pub extraction_max_ms: f64,
    pub post_dcl_median_ms: f64,
    pub post_dcl_p95_ms: f64,
    pub legacy_total_median_ms: f64,
    pub legacy_total_p95_ms: f64,
    pub checks_median: f64,
    pub rss_median_kb: u64,
}

fn pct(values: &[f64], p: f64) -> f64 {
    crate::harness::percentile_f64(values, p)
}

fn pct_u64(values: &[u64], p: f64) -> u64 {
    crate::harness::percentile_u64(values, p)
}

/// Group runs by (site, requested backend, detected backend, legacy flag) and
/// compute median/p95 for every timing. Group order is first-seen order.
pub fn aggregate_scrape(runs: &[ScrapeRun]) -> Vec<ScrapeAggregate> {
    let mut groups: Vec<Vec<&ScrapeRun>> = Vec::new();
    let mut keys: Vec<(String, String, &'static str, bool)> = Vec::new();
    for r in runs {
        let key = (
            r.site.clone(),
            r.backend_requested.clone(),
            r.detected,
            r.legacy_waits,
        );
        if let Some(idx) = keys.iter().position(|k| k == &key) {
            groups[idx].push(r);
        } else {
            keys.push(key);
            groups.push(vec![r]);
        }
    }
    keys.into_iter()
        .zip(groups)
        .map(|((site, backend_requested, detected, legacy_waits), g)| {
            let vals = |f: &dyn Fn(&ScrapeRun) -> f64| -> Vec<f64> { g.iter().map(|r| f(r)).collect() };
            let boot = vals(&|r| r.boot_ms);
            let nav = vals(&|r| r.navigate_ms);
            let dcl = vals(&|r| r.dcl_ms);
            let ext = vals(&|r| r.extraction_ms);
            let post = vals(&|r| r.post_dcl_ms());
            let legacy = vals(&|r| r.legacy_total_ms);
            let checks = vals(&|r| r.extraction_checks as f64);
            let rss: Vec<u64> = g.iter().map(|r| r.rss_kb).collect();
            let ext_min = ext.iter().cloned().fold(f64::INFINITY, f64::min);
            let ext_max = ext.iter().cloned().fold(f64::NEG_INFINITY, f64::max);
            ScrapeAggregate {
                site: site.clone(),
                url: g[0].url.clone(),
                backend_requested,
                detected,
                legacy_waits,
                n: g.len(),
                found: g.iter().filter(|r| r.extraction_found).count(),
                boot_median_ms: pct(&boot, 50.0),
                boot_p95_ms: pct(&boot, 95.0),
                navigate_median_ms: pct(&nav, 50.0),
                navigate_p95_ms: pct(&nav, 95.0),
                dcl_median_ms: pct(&dcl, 50.0),
                dcl_p95_ms: pct(&dcl, 95.0),
                extraction_median_ms: pct(&ext, 50.0),
                extraction_p95_ms: pct(&ext, 95.0),
                extraction_min_ms: if ext.is_empty() { 0.0 } else { ext_min },
                extraction_max_ms: if ext.is_empty() { 0.0 } else { ext_max },
                post_dcl_median_ms: pct(&post, 50.0),
                post_dcl_p95_ms: pct(&post, 95.0),
                legacy_total_median_ms: pct(&legacy, 50.0),
                legacy_total_p95_ms: pct(&legacy, 95.0),
                checks_median: pct(&checks, 50.0),
                rss_median_kb: pct_u64(&rss, 50.0),
            }
        })
        .collect()
}

/// Render the per-(site, backend) median/p95 table.
pub fn render_scrape_table(aggs: &[ScrapeAggregate]) -> String {
    let mut out = String::new();
    out.push_str(
        "site                 | backend | det  | sw | n | found | boot med | nav med | nav p95 | DCL med | DCL p95 | TTE med | TTE p95 | TTE min | TTE max | postDCL med | checks | legacy med | RSS MB\n",
    );
    out.push_str(
        "---------------------+---------+------+----+---+-------+----------+---------+---------+---------+---------+---------+---------+---------+---------+-------------+--------+------------+-------\n",
    );
    for a in aggs {
        out.push_str(&format!(
            "{:<20} | {:<7} | {:<4} | {:<2} | {} | {:>5} | {:>8.1} | {:>7.1} | {:>7.1} | {:>7.1} | {:>7.1} | {:>7.1} | {:>7.1} | {:>7.1} | {:>7.1} | {:>11.1} | {:>6.1} | {:>10.1} | {:>6.1}\n",
            crate::harness::truncate_url(&a.site, 20),
            if a.backend_requested.is_empty() { "default" } else { a.backend_requested.as_str() },
            a.detected,
            if a.legacy_waits { "on" } else { "off" },
            a.n,
            a.found,
            a.boot_median_ms,
            a.navigate_median_ms,
            a.navigate_p95_ms,
            a.dcl_median_ms,
            a.dcl_p95_ms,
            a.extraction_median_ms,
            a.extraction_p95_ms,
            a.extraction_min_ms,
            a.extraction_max_ms,
            a.post_dcl_median_ms,
            a.checks_median,
            if a.legacy_waits { a.legacy_total_median_ms } else { 0.0 },
            a.rss_median_kb as f64 / 1024.0,
        ));
    }
    out
}

/// JSON document for one run + aggregates.
pub fn scrape_json(label: &str, runs: &[ScrapeRun], aggs: &[ScrapeAggregate]) -> Value {
    json!({
        "label": label,
        "metric": "time-to-correct-extraction (nav send -> requested data present; no settle)",
        "runs": runs.iter().map(|r| json!({
            "site": r.site,
            "url": r.url,
            "backend_requested": r.backend_requested,
            "detected": r.detected,
            "boot_ms": r.boot_ms,
            "navigate_ms": r.navigate_ms,
            "dcl_ms": r.dcl_ms,
            "load_ms": r.load_ms,
            "first_paint_ms": r.first_paint_ms,
            "extraction_ms": r.extraction_ms,
            "extraction_found": r.extraction_found,
            "extraction_checks": r.extraction_checks,
            "native_ready": r.native_ready,
            "post_dcl_ms": r.post_dcl_ms(),
            "legacy_waits": r.legacy_waits,
            "legacy_paint_ms": r.legacy_paint_ms,
            "legacy_settle_ms": r.legacy_settle_ms,
            "legacy_total_ms": r.legacy_total_ms,
            "rss_kb": r.rss_kb,
        })).collect::<Vec<_>>(),
        "aggregates": aggs.iter().map(|a| json!({
            "site": a.site,
            "url": a.url,
            "backend_requested": a.backend_requested,
            "detected": a.detected,
            "legacy_waits": a.legacy_waits,
            "n": a.n,
            "found": a.found,
            "boot_median_ms": a.boot_median_ms,
            "boot_p95_ms": a.boot_p95_ms,
            "navigate_median_ms": a.navigate_median_ms,
            "navigate_p95_ms": a.navigate_p95_ms,
            "dcl_median_ms": a.dcl_median_ms,
            "dcl_p95_ms": a.dcl_p95_ms,
            "extraction_median_ms": a.extraction_median_ms,
            "extraction_p95_ms": a.extraction_p95_ms,
            "extraction_min_ms": a.extraction_min_ms,
            "extraction_max_ms": a.extraction_max_ms,
            "post_dcl_median_ms": a.post_dcl_median_ms,
            "post_dcl_p95_ms": a.post_dcl_p95_ms,
            "legacy_total_median_ms": a.legacy_total_median_ms,
            "legacy_total_p95_ms": a.legacy_total_p95_ms,
            "checks_median": a.checks_median,
            "rss_median_kb": a.rss_median_kb,
        })).collect::<Vec<_>>()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn corpus_has_the_four_required_sites() {
        let names: Vec<&str> = SCRAPE_CORPUS.iter().map(|s| s.name).collect();
        assert_eq!(
            names,
            vec![
                "example.com",
                "news.ycombinator.com",
                "en.wikipedia.org",
                "github.com"
            ]
        );
        for s in SCRAPE_CORPUS {
            assert!(!s.marker.is_empty());
            assert!(s.url.starts_with("https://"));
        }
    }

    #[test]
    fn site_lookup_matches_host_and_exact_url() {
        assert_eq!(
            site_for_url("https://news.ycombinator.com/").name,
            "news.ycombinator.com"
        );
        assert_eq!(
            site_for_url("https://en.wikipedia.org/wiki/Main_Page").name,
            "en.wikipedia.org"
        );
        assert_eq!(
            site_for_url("https://www.wikipedia.org/").name,
            "en.wikipedia.org"
        );
        assert_eq!(
            site_for_url("https://github.com/some/repo").name,
            "github.com"
        );
        assert_eq!(site_for_url("https://example.com/").name, "example.com");
        assert_eq!(site_for_url("https://unknown.invalid/").name, "custom");
    }

    #[test]
    fn js_string_literal_escapes_quotes_and_backslashes() {
        assert_eq!(js_string_literal("a'b\\c\n"), "'a\\'b\\\\c\\n'");
    }

    #[test]
    fn extraction_expr_contains_escaped_marker() {
        let e = extraction_expr_for("Hacker's News");
        assert!(e.contains("Hacker\\'s News"), "{}", e);
        assert!(e.contains("document.title"));
        assert!(e.contains("textContent"));
    }

    #[test]
    fn evaluate_extraction_result_reads_bools_numbers_and_errors() {
        assert_eq!(
            evaluate_extraction_result(&json!({"result":{"type":"boolean","value":true}})),
            Some(true)
        );
        assert_eq!(
            evaluate_extraction_result(&json!({"result":{"type":"boolean","value":false}})),
            Some(false)
        );
        assert_eq!(
            evaluate_extraction_result(&json!({"result":{"value":3}})),
            Some(true)
        );
        assert_eq!(
            evaluate_extraction_result(&json!({"result":{"value":"x"}})),
            Some(true)
        );
        assert_eq!(
            evaluate_extraction_result(&json!({"result":{"type":"undefined"}})),
            None
        );
        assert_eq!(
            evaluate_extraction_result(&json!({"exceptionDetails":{}})),
            Some(false)
        );
    }

    fn run(site: &str, backend: &str, detected: &'static str, ext: f64, legacy: bool) -> ScrapeRun {
        ScrapeRun {
            site: site.to_string(),
            url: format!("https://{}/", site),
            backend_requested: backend.to_string(),
            detected,
            boot_ms: 2.0,
            navigate_ms: 100.0,
            dcl_ms: 95.0,
            load_ms: 100.0,
            first_paint_ms: 100.0,
            extraction_ms: ext,
            extraction_found: true,
            extraction_checks: if ext <= 101.0 { 1 } else { 3 },
            native_ready: false,
            legacy_waits: legacy,
            legacy_paint_ms: if legacy { ext + 250.0 } else { 0.0 },
            legacy_settle_ms: if legacy { 100.0 } else { 0.0 },
            legacy_total_ms: if legacy { ext + 350.0 } else { 0.0 },
            rss_kb: 4096,
        }
    }

    #[test]
    fn post_dcl_clamps_negative() {
        let mut r = run("example.com", "jsc", "jsc", 90.0, false);
        assert_eq!(r.post_dcl_ms(), 0.0);
        r.extraction_ms = 103.0;
        assert_eq!(r.post_dcl_ms(), 8.0);
    }

    #[test]
    fn aggregate_scrape_computes_median_p95_and_groups_by_backend() {
        let runs = vec![
            run("example.com", "jsc", "jsc", 101.0, false),
            run("example.com", "jsc", "jsc", 102.0, false),
            run("example.com", "jsc", "jsc", 103.0, false),
            run("example.com", "jsc", "jsc", 104.0, false),
            run("example.com", "jsc", "jsc", 105.0, false),
            run("example.com", "quickjs", "quickjs", 110.0, false),
            run("example.com", "jsc", "jsc", 120.0, true),
        ];
        let aggs = aggregate_scrape(&runs);
        assert_eq!(aggs.len(), 3);
        let jsc = &aggs[0];
        assert_eq!(jsc.n, 5);
        assert_eq!(jsc.found, 5);
        assert!((jsc.extraction_median_ms - 103.0).abs() < 1e-9);
        // linear-interpolated p95 over 5 points = rank 3.8 -> 104 + 0.8
        assert!((jsc.extraction_p95_ms - 104.8).abs() < 1e-9);
        assert_eq!(jsc.extraction_min_ms, 101.0);
        assert_eq!(jsc.extraction_max_ms, 105.0);
        assert_eq!(jsc.backend_requested, "jsc");
        assert_eq!(jsc.detected, "jsc");
        assert!(!jsc.legacy_waits);
        let qjs = &aggs[1];
        assert_eq!(qjs.detected, "quickjs");
        assert_eq!(qjs.n, 1);
        let legacy = &aggs[2];
        assert!(legacy.legacy_waits);
        assert_eq!(legacy.n, 1);
        assert!((legacy.legacy_total_median_ms - 470.0).abs() < 1e-9);
    }

    #[test]
    fn render_scrape_table_has_every_group() {
        let runs = vec![
            run("example.com", "jsc", "jsc", 101.0, false),
            run("github.com", "quickjs", "quickjs", 130.0, true),
        ];
        let aggs = aggregate_scrape(&runs);
        let table = render_scrape_table(&aggs);
        assert!(table.contains("TTE med"), "{}", table);
        assert!(table.contains("example.com"), "{}", table);
        assert!(table.contains("github.com"), "{}", table);
        assert!(table.contains("quickjs"), "{}", table);
        assert!(table.contains("legacy med"), "{}", table);
    }

    #[test]
    fn scrape_json_carries_runs_and_aggregates() {
        let runs = vec![run("example.com", "jsc", "jsc", 101.0, false)];
        let aggs = aggregate_scrape(&runs);
        let doc = scrape_json("w375a", &runs, &aggs);
        assert_eq!(doc["label"], "w375a");
        assert_eq!(doc["runs"].as_array().unwrap().len(), 1);
        assert_eq!(doc["aggregates"].as_array().unwrap().len(), 1);
        assert_eq!(doc["aggregates"][0]["n"], 1);
    }
}
