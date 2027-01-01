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
///
/// KYVELIX-W711A: an **empty** marker never compiles to `indexOf('') >= 0`
/// (always true, which is how Amazon's 2.8 KB "Server Busy" page was scored as
/// extracted in W709A). It falls back to the non-empty-body predicate; a
/// caller that wants the content gate uses [`predicate_mode`] /
/// [`wait_for_extraction_gated`]. Non-empty markers are byte-identical to the
/// W375A expression (KaTeX and every corpus marker).
pub fn extraction_expr_for(marker: &str) -> String {
    if marker.is_empty() {
        return DEFAULT_EXTRACTION_EXPR.to_string();
    }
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

// ===========================================================================
// KYVELIX-W711A: block/interstitial-aware extraction predicate
// ===========================================================================
//
// W709A evidence: an Amazon "Server Busy" page (3,312 B encoded / 2,860 B
// decoded, 32 nodes, 0 scripts, 813 B text) was scored `found = true` because
// a scrape of a site with `marker: ""` reduced the predicate to
// `indexOf('') >= 0`, which is **always true**. Interstitials then entered the
// TTE medians (JSC 829 ms was a throttle page, not an extraction).
//
// Two independent guards now exist:
//
// 1. **Empty marker is not a wildcard.** `predicate_mode` routes an empty
//    marker to the gated predicate below instead of the marker predicate.
// 2. **Block detection.** Every run samples DOM facts (`page_facts_expr`) and
//    `detect_block` classifies known throttle / challenge / captcha /
//    consent-only shapes. A blocked page is reported as `blocked` with a
//    `block_reason` and never counts as extracted.
//
// Explicit markers are untouched: `extraction_expr_for("KaTeX")` still emits
// exactly the old title/body `indexOf` predicate (KaTeX fixtures and every
// marker corpus keep their behaviour).

/// Minimum visible-text length (chars) for an empty-marker page to count as
/// having content when it also has at least one link or heading. `example.com`
/// (190 chars, 1 link) must pass; an SPA shell (tens of chars, no links) must
/// not. The throttle shape is caught by [`detect_block`], not by this length.
pub const EMPTY_MARKER_MIN_TEXT_LEN: usize = 120;

/// Visible-text length that is sufficient on its own (no link/heading
/// required): a long text-only article body.
pub const EMPTY_MARKER_TEXT_ONLY_MIN_LEN: usize = 1000;

/// Characters of visible text kept for keyword scanning (lower-cased).
pub const BLOCK_SAMPLE_CHARS: usize = 2000;

/// KYVELIX-WKA43: raw `body.textContent` length above which the per-vendor WAF
/// evidence (cookies, `script[src]` list, challenge-widget id/class tokens) is
/// **not** sampled. A challenge shell is always small, so a real page never
/// pays for the two extra selector passes in the poll loop.
pub const WAF_PROBE_MAX_RAW: usize = 60_000;

/// HTTP statuses that are, by definition, a refusal rather than content.
pub const BLOCK_HTTP_STATUSES: &[u16] = &[403, 429, 451, 503];

/// Title keywords of known throttle / bot-wall shapes (lower-case).
pub const BLOCK_TITLE_KEYWORDS: &[&str] = &[
    "server busy",
    "too many requests",
    "rate limit",
    "access denied",
    "request blocked",
    "unusual traffic",
    "are you a robot",
    "robot check",
    "verify you are human",
    "checking your browser",
    "just a moment",
    "attention required",
    "captcha",
    "security check",
    "pardon our interruption",
    "why have i been blocked",
    "access to this page has been denied",
];

/// Visible-text keywords of known throttle / bot-wall shapes (lower-case).
/// Deliberately phrase-level: bare words like "busy" or "blocked" are common
/// in real articles.
pub const BLOCK_TEXT_KEYWORDS: &[&str] = &[
    "server busy",
    "too many requests",
    "unusual traffic from your computer",
    "enter the characters you see",
    "type the characters you see",
    "press and hold",
    "press & hold",
    "verify you are human",
    "checking if the site connection is secure",
    "enable javascript and cookies to continue",
    "please verify you are a human",
    "complete the security check",
    "ddos protection by",
    "request unsuccessful",
    "incapsula incident id",
];

/// Strong consent-wall phrases only ("we use cookies" is a footer on real
/// pages and would false-positive; it is deliberately absent).
pub const CONSENT_KEYWORDS: &[&str] = &[
    "before you continue to",
    "manage your cookies",
    "manage cookie preferences",
    "consent to the use of cookies",
    "we and our partners store and/or access",
    "we value your privacy",
];

/// A consent-only interstitial is small and link-poor; a real article that
/// happens to contain a consent phrase is not.
pub const CONSENT_MAX_TEXT_LEN: usize = 1200;
pub const CONSENT_MAX_LINKS: usize = 5;

/// KYVELIX-W718A: "continue"/gate-page phrases. These are wording that a
/// content page does not use in isolation: Amazon answers a bot-flagged
/// request with a 142-char page whose entire visible text is
/// "To discuss automated access to Amazon data please contact
/// api-services-support@amazon.com. Please click the button below to continue
/// shopping." (2 links, 0 scripts). W711A's list did not cover it, so the
/// gated predicate scored the interstitial as extracted (W717A false
/// positive). Matched only inside [`interstitial_shape`] — a tiny,
/// link-poor, essentially script-free document — because "continue shopping"
/// is normal button text on a real (large, scripted) shop page.
pub const INTERSTITIAL_KEYWORDS: &[&str] = &[
    "continue shopping",
    "click the button below",
    "press the button below",
    "click below to continue",
    "tap the button below",
    "enter the characters",
    "type the characters",
    "are you a human",
    "are you a robot",
    "robot check",
    "access denied",
    "request blocked",
    "request was blocked",
    "captcha",
];

/// Shape corroboration for [`INTERSTITIAL_KEYWORDS`]: a gate page is a few
/// hundred visible characters, has essentially no navigation and no scripts
/// of its own (nothing to hydrate). `example.com` (125–190 chars, 1 link,
/// 0 scripts) is *not* matched because it carries no gate phrase; a real
/// article is excluded by length and link count.
pub const INTERSTITIAL_MAX_TEXT_LEN: usize = 600;
pub const INTERSTITIAL_MAX_LINKS: usize = 2;
/// One inline script is tolerated (analytics/redirect shims on a gate page);
/// two or more means a real application shell, which is classified by
/// `challenge-dom` / `captcha-dom` / title instead.
pub const INTERSTITIAL_MAX_SCRIPTS: usize = 1;

/// Keyword-based block reasons only apply to a **thin** page: an interstitial
/// is always small and link-poor, while a real article that happens to carry a
/// phrase like "Just a Moment" in its title has a long body and a real nav.
/// HTTP-status, challenge-DOM and captcha-DOM signals are shape-independent.
pub const BLOCK_KEYWORD_MAX_TEXT_LEN: usize = 20_000;
pub const BLOCK_KEYWORD_MAX_LINKS: usize = 60;

/// Is this page small enough that an interstitial keyword is credible?
fn thin_shape(f: &PageFacts) -> bool {
    f.text_len <= BLOCK_KEYWORD_MAX_TEXT_LEN && f.links <= BLOCK_KEYWORD_MAX_LINKS
}

/// Is this page small, link-poor **and** script-free enough that a
/// [`INTERSTITIAL_KEYWORDS`] phrase can only be a gate? (W718A)
fn interstitial_shape(f: &PageFacts) -> bool {
    f.text_len <= INTERSTITIAL_MAX_TEXT_LEN
        && f.links <= INTERSTITIAL_MAX_LINKS
        && f.scripts <= INTERSTITIAL_MAX_SCRIPTS
}

/// Lower-case + whitespace-collapse, so keyword matching is stable across
/// engines and line endings.
pub(crate) fn folded(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_ws = false;
    for ch in s.chars() {
        if ch.is_whitespace() || ch == '\u{feff}' || ch == '\u{a0}' {
            if !in_ws && !out.is_empty() {
                out.push(' ');
                in_ws = true;
            }
        } else {
            in_ws = false;
            for lc in ch.to_lowercase() {
                out.push(lc);
            }
        }
    }
    out.trim_end().to_string()
}

/// DOM facts sampled once per run and classified in Rust (single source of
/// truth: JSC, QuickJS and Chrome all feed the same [`classify_page`]).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PageFacts {
    pub title: String,
    /// Visible text length. On the cheap path (raw `body.textContent` shorter
    /// than [`EMPTY_MARKER_MIN_TEXT_LEN`]) this is the raw length, which is a
    /// lower bound on the visible length — the ready decision is unaffected
    /// and the expensive visible walk is skipped.
    pub text_len: usize,
    pub links: usize,
    pub headings: usize,
    pub scripts: usize,
    pub captcha_hits: usize,
    pub challenge_hits: usize,
    /// `PerformanceNavigationTiming.responseStatus` (0 = engine does not
    /// expose it).
    pub status: u16,
    /// Lower-cased visible-text sample used for block keyword scanning.
    pub sample: String,
    /// Set when the probe expression itself threw (never treated as blocked).
    pub error: Option<String>,
    /// KYVELIX-WKA43: per-vendor WAF evidence (cookie names, challenge script
    /// URLs, challenge-widget id/class tokens, response-header markers).
    pub waf: crate::waf::WafSignals,
}

/// Block classification of one page.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PageVerdict {
    pub blocked: bool,
    pub block_reason: Option<String>,
    pub ready: bool,
}

/// `"http-status-503"`, `"challenge-dom"`, `"captcha-dom"`,
/// `"title-keyword:<kw>"`, `"text-keyword:<kw>"`, `"consent-only:<kw>"`,
/// `"interstitial:<kw>"` (W718A "continue shopping" gate pages).
pub fn detect_block(f: &PageFacts) -> Option<String> {
    if f.error.is_some() {
        return None;
    }
    // KYVELIX-WKA43: name the vendor first. An Akamai block is `403` +
    // "Reference #18." and a Cloudflare refusal is `403` + `cf_chl_*`: the
    // vendor is the actionable fact, and `http-status-403` alone loses it.
    // A `200` managed-challenge shell (DataDome / PX / AWS WAF) is caught
    // here too — it is the shape that silently produced 0 text before.
    // No vendor evidence falls straight through to the W711A corpus, so a
    // plain `403` keeps its `http-status-403` reason.
    if let Some(reason) = crate::waf::detect(f) {
        return Some(reason);
    }
    // A refusal status is unconditional: by definition there is no content.
    if BLOCK_HTTP_STATUSES.contains(&f.status) {
        return Some(format!("http-status-{}", f.status));
    }
    // Everything below is shape-corroborated: a genuine page may carry an
    // invisible reCAPTCHA iframe or an oddly worded title, but it is never
    // thin (interstitials are small and link-poor).
    if !thin_shape(f) {
        return None;
    }
    if f.challenge_hits > 0 {
        return Some("challenge-dom".to_string());
    }
    if f.captcha_hits > 0 {
        return Some("captcha-dom".to_string());
    }
    let title = folded(&f.title);
    for kw in BLOCK_TITLE_KEYWORDS {
        if title.contains(*kw) {
            return Some(format!("title-keyword:{}", kw));
        }
    }
    let sample = folded(&f.sample);
    for kw in BLOCK_TEXT_KEYWORDS {
        if sample.contains(*kw) {
            return Some(format!("text-keyword:{}", kw));
        }
    }
    for kw in CONSENT_KEYWORDS {
        if sample.contains(*kw)
            && f.text_len <= CONSENT_MAX_TEXT_LEN
            && f.links <= CONSENT_MAX_LINKS
        {
            return Some(format!("consent-only:{}", kw));
        }
    }
    // W718A: "continue shopping" / "click the button below" / "enter the
    // characters" interstitials. The shape gate (tiny, ≤2 links, ≤1 script)
    // is what keeps real shop pages and genuine short pages (`example.com`)
    // out: they never carry a gate phrase in a script-free page this small.
    if interstitial_shape(f) {
        for kw in INTERSTITIAL_KEYWORDS {
            if sample.contains(*kw) {
                return Some(format!("interstitial:{}", kw));
            }
        }
    }
    None
}

/// KYVELIX-WKA111: the normalized, consumer-facing block class (the testkit
/// copy of `kyvelix::scrape::block::block_class`; a drift guard in the CLI
/// asserts both give the same answer over the whole reason vocabulary).
///
/// | `reason`                                   | `block_class`            |
/// |--------------------------------------------|--------------------------|
/// | `waf:<vendor>`, `http-status-4xx/5xx`      | `blocked_by_site`        |
/// | `http-status-429`, `503` + `Retry-After`   | `throttled`              |
/// | `http-status-3xx`                          | `redirected_off_target`  |
/// | `captcha-dom`, `challenge-dom`, captcha kw  | `captcha_challenge`      |
/// | `consent-only:<kw>`                        | `consent_wall`           |
/// | `silent-block:200-empty`                   | `empty_after_deadline`   |
/// | `interstitial:<kw>`, anything else         | `blocked_by_site`        |
pub const CLASS_BLOCKED_BY_SITE: &str = "blocked_by_site";
pub const CLASS_CAPTCHA_CHALLENGE: &str = "captcha_challenge";
pub const CLASS_CONSENT_WALL: &str = "consent_wall";
pub const CLASS_REDIRECTED_OFF_TARGET: &str = "redirected_off_target";
pub const CLASS_EMPTY_AFTER_DEADLINE: &str = "empty_after_deadline";
pub const CLASS_THROTTLED: &str = "throttled";

/// Every semantic block class (documentation order).
pub const BLOCK_CLASSES: &[&str] = &[
    CLASS_BLOCKED_BY_SITE,
    CLASS_CAPTCHA_CHALLENGE,
    CLASS_CONSENT_WALL,
    CLASS_REDIRECTED_OFF_TARGET,
    CLASS_EMPTY_AFTER_DEADLINE,
    CLASS_THROTTLED,
];

/// KYVELIX-WKA111: map a specific block `reason` (plus the wire status and the
/// `Retry-After` the capture carried) to its normalized class. `None` only
/// when there is no reason at all (an unblocked page).
pub fn block_class(reason: &str, status: u16, retry_after_ms: Option<u64>) -> Option<&'static str> {
    let reason = reason.trim();
    if reason.is_empty() {
        return None;
    }
    if reason == crate::waf::SILENT_REASON {
        return Some(CLASS_EMPTY_AFTER_DEADLINE);
    }
    if reason.starts_with("consent-only:") || reason.starts_with("consent-wall") {
        return Some(CLASS_CONSENT_WALL);
    }
    if reason == "captcha-dom" || reason == "challenge-dom" {
        return Some(CLASS_CAPTCHA_CHALLENGE);
    }
    if let Some(kw) = reason
        .strip_prefix("title-keyword:")
        .or_else(|| reason.strip_prefix("text-keyword:"))
    {
        return Some(keyword_block_class(kw, status, retry_after_ms));
    }
    if reason.starts_with("waf:") {
        return Some(CLASS_BLOCKED_BY_SITE);
    }
    if let Some(code) = reason
        .strip_prefix("http-status-")
        .and_then(|c| c.trim().parse::<u16>().ok())
    {
        return Some(status_block_class(code, retry_after_ms));
    }
    if reason.starts_with("redirect") || reason.contains("off-target") {
        return Some(CLASS_REDIRECTED_OFF_TARGET);
    }
    Some(CLASS_BLOCKED_BY_SITE)
}

fn status_block_class(code: u16, retry_after_ms: Option<u64>) -> &'static str {
    match code {
        429 => CLASS_THROTTLED,
        503 if retry_after_ms.is_some() => CLASS_THROTTLED,
        300..=399 => CLASS_REDIRECTED_OFF_TARGET,
        _ => CLASS_BLOCKED_BY_SITE,
    }
}

fn keyword_block_class(kw: &str, status: u16, retry_after_ms: Option<u64>) -> &'static str {
    match kw {
        "too many requests" | "unusual traffic" | "rate limit" | "rate limited" | "server busy" => {
            CLASS_THROTTLED
        }
        "captcha"
        | "are you a robot"
        | "are you a human"
        | "robot check"
        | "verify you are human"
        | "please verify you are a human"
        | "checking your browser"
        | "please complete the security check"
        | "complete the security check"
        | "enter the characters"
        | "enter the characters you see"
        | "type the characters"
        | "type the characters you see"
        | "press and hold"
        | "press & hold" => CLASS_CAPTCHA_CHALLENGE,
        _ => {
            if status == 429 || (status == 503 && retry_after_ms.is_some()) {
                CLASS_THROTTLED
            } else {
                CLASS_BLOCKED_BY_SITE
            }
        }
    }
}

/// Real content evidence, independent of the document title: a long text body
/// on its own, or a medium text body with at least one link/heading. This is
/// the W711A gate minus the title requirement; it is what the benchmark uses
/// to count a run as extracted when the timed predicate never matched (for
/// example a page whose data arrived after a timeout, W715A).
pub fn content_evidence(f: &PageFacts) -> bool {
    if f.error.is_some() || detect_block(f).is_some() {
        return false;
    }
    if f.text_len >= EMPTY_MARKER_TEXT_ONLY_MIN_LEN {
        return true;
    }
    f.text_len >= EMPTY_MARKER_MIN_TEXT_LEN && (f.links >= 1 || f.headings >= 1)
}

/// The empty-marker content gate: not blocked, a non-empty title, and real
/// content evidence (≥1 link/heading with [`EMPTY_MARKER_MIN_TEXT_LEN`] text,
/// or [`EMPTY_MARKER_TEXT_ONLY_MIN_LEN`] text on its own).
pub fn empty_marker_ready(f: &PageFacts) -> bool {
    if f.error.is_some() || detect_block(f).is_some() {
        return false;
    }
    if f.title.trim().is_empty() {
        return false;
    }
    content_evidence(f)
}

/// KYVELIX-W715A: `-1` is the "no DOM sample" sentinel (navigation failed, the
/// engine never answered `Runtime.evaluate`, or the probe timed out). `0` means
/// the probe succeeded and the visible text is genuinely empty (a JS-rendered
/// shell such as DuckDuckGo's SERP before hydration); `> 0` is a real sample.
/// The acceptance harness already uses the same convention on `Structured`.
pub const TEXT_LEN_UNKNOWN: i64 = -1;

/// Per-`Runtime.evaluate` budget for the timed predicate/facts probes. A page
/// executing a long synchronous script legitimately queues the probe; retries
/// continue until the extraction deadline. Bounding each call keeps a wedged
/// engine (`grafana-play`: no response for 90 s) from burning the harness's
/// 120 s per-command budget per attempt.
pub const PROBE_EVAL_BUDGET_MS: u64 = 10_000;

/// After a timed-out wait, how long to wait for the engine to finish loading
/// so the post-timeout probe can prove content (aliexpress DCL 36.1 s vs the
/// 30 s cap; usa.gov 20.9 s). Bounded so a wedged engine is still classified.
pub const POST_TIMEOUT_GRACE_MIN_MS: u64 = 5_000;
pub const POST_TIMEOUT_GRACE_MAX_MS: u64 = 15_000;

/// Budget for the caught-property stack probe (backend detection). Detection
/// is cosmetic for a failed run, so it must never add minutes to a wedge.
pub const STACK_PROBE_BUDGET_MS: u64 = 3_000;

/// Text-length signal for one run: `-1` when no fact was sampled, else the
/// sampled visible-text length.
pub fn text_len_signal(facts: Option<&PageFacts>) -> i64 {
    match facts {
        None => TEXT_LEN_UNKNOWN,
        Some(f) => f.text_len as i64,
    }
}

/// Was a DOM sample obtained at all? (`false` for the `-1` sentinel.)
pub fn text_len_known(signal: i64) -> bool {
    signal >= 0
}

/// A sampled page whose visible text is empty (distinct from `-1`: the engine
/// answered, the content just is not there).
pub fn text_len_empty(signal: i64) -> bool {
    signal == 0
}

/// One call: block classification + empty-marker readiness.
///
/// **Mid-wait semantics**: a `blocked` verdict here is terminal for the wait
/// (no amount of polling turns a challenge page into content), so this is
/// deliberately only *positive* evidence. The evidence-free silent block
/// ([`classify_final`]) is applied after the deadline, not here — a
/// mid-hydration SPA shell (0 text, bundle scripts) must keep waiting.
pub fn classify_page(f: &PageFacts) -> PageVerdict {
    let reason = detect_block(f);
    PageVerdict {
        blocked: reason.is_some(),
        block_reason: reason,
        ready: empty_marker_ready(f),
    }
}

/// KYVELIX-WKA60: apply the post-run silent-block rule to a verdict.
///
/// `classify_page` alone reports a `200` challenge shell with no vendor
/// evidence (Alibaba `x5sec` served to our engine: 2,057 B, one inline
/// `<head>` script, `<body></body>`, no cookie/script/dom signal) as
/// *not blocked, not ready* — i.e. a successful scrape with 0 text. That is
/// the failure class that looks like success. This turns it into a named
/// block (`silent-block:200-empty`).
///
/// Call it **once, after the extraction deadline** (the CLI's post-timing
/// classification). Never inside the readiness poll: `blocked` is terminal
/// there and a page still hydrating would be killed mid-flight.
pub fn finalize_verdict(v: PageVerdict, f: &PageFacts) -> PageVerdict {
    if v.blocked {
        return v;
    }
    match crate::waf::silent_block(f) {
        Some(reason) => PageVerdict {
            blocked: true,
            block_reason: Some(reason),
            ready: false,
        },
        None => v,
    }
}

/// [`classify_page`] + [`finalize_verdict`] in one call: the **final** verdict
/// for a run that has stopped waiting.
pub fn classify_final(f: &PageFacts) -> PageVerdict {
    finalize_verdict(classify_page(f), f)
}

/// JS expression returning [`PageFacts`] as JSON. Cheap first stage: when raw
/// `textContent` is already shorter than the gate, skip the visible walk (a
/// small page polled for 30 s must not re-walk the DOM every 2 ms).
pub fn page_facts_expr() -> String {
    let walk = crate::async_ready::visible_walk_js(true, false);
    format!(
        r#"(() => {{ try {{
  const body = document.body || document.documentElement || null;
  const rawNode = body ? (body.textContent || '') : '';
  const title = (typeof document.title === 'string') ? document.title : '';
  const fold = (s) => String(s || '').replace(/[\s\uFEFF\u00A0]+/g, ' ').trim();
  let links = 0, headings = 0, scripts = 0, captcha = 0, challenge = 0;
  try {{ links = document.querySelectorAll('a[href]').length; }} catch (e) {{ links = -1; }}
  try {{ headings = document.querySelectorAll('h1,h2,h3').length; }} catch (e) {{ headings = -1; }}
  try {{ scripts = document.querySelectorAll('script').length; }} catch (e) {{ scripts = -1; }}
  try {{ captcha = document.querySelectorAll('[id*=captcha],[class*=captcha],[id*=Captcha],[class*=Captcha],iframe[src*=recaptcha],iframe[src*=hcaptcha],iframe[src*=turnstile]').length; }} catch (e) {{ captcha = 0; }}
  try {{ challenge = document.querySelectorAll('#challenge-form,#challenge-running,#challenge-body-text,[id*=px-captcha],[class*=px-captcha],script[src*=challenge],script[src*=captcha]').length; }} catch (e) {{ challenge = 0; }}
  let status = 0;
  try {{
    const nav = (typeof performance !== 'undefined' && performance.getEntriesByType)
      ? (performance.getEntriesByType('navigation') || [])[0] : null;
    if (nav && nav.responseStatus) status = nav.responseStatus | 0;
  }} catch (e) {{}}
  // KYVELIX-WKA43: per-vendor WAF evidence (cookie names, challenge script
  // URLs, challenge-widget id/class tokens). Sampled only for shell-sized
  // documents - a challenge page is always small, so a real page pays nothing
  // for the two extra selector passes.
  const rawLen = rawNode.length;
  let wcookies = '', wsrcs = '', wdom = '', wurl = '';
  if (rawLen <= {waf_max_raw}) {{
    // KYVELIX-WKA60: the document URL itself is evidence - a challenge that
    // redirects lands on the vendor's endpoint (`…/_____tmd_____/punish?x5secdata=…`).
    try {{ wurl = String(location.href || '').slice(0, 400).toLowerCase(); }} catch (e) {{}}
    try {{ wcookies = String(document.cookie || '').slice(0, 1200); }} catch (e) {{}}
    try {{
      const ss = document.querySelectorAll('script[src]');
      const sn = Math.min(ss.length, 24); const so = [];
      for (let i = 0; i < sn; i++) so.push(String(ss[i].src || ''));
      wsrcs = so.join(' ').slice(0, 2000);
    }} catch (e) {{}}
    try {{
      const els = document.querySelectorAll('[id*=challenge],[class*=challenge],[id*=captcha],[class*=captcha],[id^=cf-],[class^=cf-],[id^=px-],[class^=px-],[id*=datadome],[class*=datadome],[id*=abck],[class*=abck],[id*=incapsula],[class*=incapsula],[id*=waf],[class*=waf],[id^=dd-],[class^=dd-],[id*=bm-],[class*=bm-],[id*=sec-],[class*=sec-],[id*=nc_],[class*=nc_],[id*=baxia],[class*=baxia],[id*=x5sec],[class*=x5sec],[id*=tmd],[class*=tmd]');
      const en = Math.min(els.length, 64); const eo = [];
      for (let i = 0; i < en; i++) {{ const el = els[i]; if (el.id) eo.push(String(el.id)); const cn = el.className; if (typeof cn === 'string' && cn) eo.push(cn); }}
      wdom = eo.join(' ').slice(0, 2000);
    }} catch (e) {{}}
  }}
  const sample = fold(rawNode).slice(0, {sample_chars}).toLowerCase();
  if (rawLen < {min_text}) {{
    return JSON.stringify({{ title: title, text_len: rawLen, raw_len: rawLen, cheap: true,
      links: links, headings: headings, scripts: scripts,
      captcha_hits: captcha, challenge_hits: challenge, status: status, sample: sample,
      waf: {{ cookies: wcookies, scripts: wsrcs, dom_tokens: wdom, url: wurl }} }});
  }}
  {walk}
  const parts = [];
  __kyWalk(body || document.documentElement, parts);
  const text = fold(parts.join(' '));
  return JSON.stringify({{ title: title, text_len: text.length, raw_len: rawLen, cheap: false,
    links: links, headings: headings, scripts: scripts,
    captcha_hits: captcha, challenge_hits: challenge, status: status, sample: sample,
    waf: {{ cookies: wcookies, scripts: wsrcs, dom_tokens: wdom, url: wurl }} }});
}} catch (e) {{ return JSON.stringify({{ error: String(e) }}); }} }})()"#,
        sample_chars = BLOCK_SAMPLE_CHARS,
        min_text = EMPTY_MARKER_MIN_TEXT_LEN,
        waf_max_raw = WAF_PROBE_MAX_RAW,
        walk = walk,
    )
}

/// Parse a `Runtime.evaluate` (`returnByValue`) reply of [`page_facts_expr`].
/// Accepts the raw JSON string (returned by the expression) or an object.
pub fn parse_page_facts(resp: &Value) -> Option<PageFacts> {
    if resp.get("exceptionDetails").is_some() {
        return None;
    }
    let value = resp.get("result")?.get("value")?;
    let value = match value.as_str() {
        Some(s) => serde_json::from_str::<Value>(s).ok()?,
        None => value.clone(),
    };
    if !value.is_object() {
        return None;
    }
    let num = |k: &str| value.get(k).and_then(Value::as_i64).unwrap_or(0);
    let non_neg = |k: &str| -> usize { num(k).max(0) as usize };
    // KYVELIX-WKA43: per-vendor evidence. Absent keys (older probe) are empty,
    // so a reply without `waf` parses exactly as before.
    let waf_str = |k: &str| -> String {
        value
            .get("waf")
            .and_then(|w| w.get(k))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    };
    let (waf_cookies, waf_scripts, waf_dom, waf_url) = (
        waf_str("cookies"),
        waf_str("scripts"),
        waf_str("dom_tokens"),
        waf_str("url"),
    );
    Some(PageFacts {
        title: value
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        text_len: non_neg("text_len"),
        links: non_neg("links"),
        headings: non_neg("headings"),
        scripts: non_neg("scripts"),
        captcha_hits: non_neg("captcha_hits"),
        challenge_hits: non_neg("challenge_hits"),
        status: num("status").clamp(0, u16::MAX as i64) as u16,
        sample: value
            .get("sample")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        error: value
            .get("error")
            .and_then(Value::as_str)
            .map(ToString::to_string),
        waf: crate::waf::WafSignals {
            cookies: crate::waf::cookie_names(&waf_cookies),
            scripts: crate::waf::script_urls(&waf_scripts),
            dom_tokens: crate::waf::dom_token_list(&waf_dom),
            // Response headers are not JS-visible; a caller with a CDP
            // `Network.responseReceived` tap fills these in.
            headers: Vec::new(),
            // KYVELIX-WKA60: `location.href`, lower-case (already folded by
            // the probe; folded again so a hand-built reply is treated alike).
            url: waf_url.to_lowercase(),
        },
    })
}

/// Sample the page facts once (cheap post-timing probe).
pub async fn probe_page_facts(cdp: &mut CdpClient, session: &str) -> Option<PageFacts> {
    probe_page_facts_detailed(cdp, session).await.facts
}

/// KYVELIX-W715A: a facts probe that also preserves why it failed, so a run
/// can record `txt=-1` plus the CDP `exceptionDetails` (engine-side error)
/// instead of silently losing the page.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct FactsProbe {
    pub facts: Option<PageFacts>,
    /// `exceptionDetails.exception.description` (or `text`) when the probe
    /// expression threw; `None` when the socket/read itself failed.
    pub exception: Option<String>,
}

/// Extract a human-readable `exceptionDetails` string from a CDP reply.
pub fn parse_exception_text(resp: &Value) -> Option<String> {
    let d = resp.get("exceptionDetails")?;
    let ex = d.get("exception");
    let s = ex
        .and_then(|e| e.get("description"))
        .and_then(Value::as_str)
        .or_else(|| ex.and_then(|e| e.get("value")).and_then(Value::as_str))
        .or_else(|| d.get("text").and_then(Value::as_str))?;
    Some(s.lines().next().unwrap_or(s).chars().take(300).collect())
}

/// Facts probe with failure attribution.
pub async fn probe_page_facts_detailed(cdp: &mut CdpClient, session: &str) -> FactsProbe {
    match cdp
        .call(
            "Runtime.evaluate",
            json!({ "expression": page_facts_expr(), "returnByValue": true }),
            Some(session),
        )
        .await
    {
        Ok(resp) => FactsProbe {
            facts: parse_page_facts(&resp),
            exception: parse_exception_text(&resp),
        },
        Err(_) => FactsProbe::default(),
    }
}

/// Minimum inter-check interval for the gated (empty-marker) predicate: the
/// facts probe is a DOM walk, not a two-property read, so it must not spin at
/// the 2 ms marker poll interval.
pub const GATED_MIN_POLL: Duration = Duration::from_millis(20);

/// Result of the gated (empty-marker) wait.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct GatedExtraction {
    /// Content is ready (never true for a blocked page).
    pub found: bool,
    /// The page was classified as a block/interstitial (terminal for this
    /// navigation: no amount of polling turns it into content).
    pub blocked: bool,
    pub block_reason: Option<String>,
    pub ready_ms: f64,
    pub checks: u32,
    pub facts: Option<PageFacts>,
    /// KYVELIX-W715A: the wait hit its deadline without a terminal verdict
    /// (content may have arrived after the cap; the run is still counted as
    /// extracted when the post-timeout probe sees content).
    pub timed_out: bool,
}

/// The empty-marker wait: sample facts, classify in Rust, return `found` at the
/// first ready page and return immediately (terminal) on a block shape.
pub async fn wait_for_extraction_gated(
    cdp: &mut CdpClient,
    session: &str,
    nav_send: Instant,
    timeout: Duration,
    poll: Duration,
) -> GatedExtraction {
    let expr = page_facts_expr();
    let poll = poll.max(GATED_MIN_POLL);
    let deadline = Instant::now() + timeout;
    let mut checks: u32 = 0;
    let mut last: Option<PageFacts> = None;
    loop {
        checks = checks.saturating_add(1);
        if let Ok(resp) = cdp
            .call(
                "Runtime.evaluate",
                json!({ "expression": expr, "returnByValue": true }),
                Some(session),
            )
            .await
        {
            if let Some(facts) = parse_page_facts(&resp) {
                let verdict = classify_page(&facts);
                let ready_ms = nav_send.elapsed().as_secs_f64() * 1000.0;
                if verdict.blocked {
                    return GatedExtraction {
                        found: false,
                        blocked: true,
                        block_reason: verdict.block_reason,
                        ready_ms,
                        checks,
                        facts: Some(facts),
                        timed_out: false,
                    };
                }
                if verdict.ready {
                    return GatedExtraction {
                        found: true,
                        blocked: false,
                        block_reason: None,
                        ready_ms,
                        checks,
                        facts: Some(facts),
                        timed_out: false,
                    };
                }
                last = Some(facts);
            }
        }
        let now = Instant::now();
        if now >= deadline {
            let facts = last.clone();
            let verdict = facts.as_ref().map(classify_page).unwrap_or_default();
            return GatedExtraction {
                found: false,
                blocked: verdict.blocked,
                block_reason: verdict.block_reason,
                ready_ms: nav_send.elapsed().as_secs_f64() * 1000.0,
                checks,
                facts,
                timed_out: true,
            };
        }
        tokio::time::sleep(poll.min(deadline.saturating_duration_since(now))).await;
    }
}

/// Which predicate a scrape run uses. `Marker` is the untouched W375A path
/// (KaTeX and every explicit marker); `EmptyMarker` is the W711A gated path;
/// `Custom` is a user `--extract` expression.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PredicateMode {
    Custom,
    Marker,
    EmptyMarker,
}

/// Route a run: explicit `--extract` wins, a non-empty marker keeps the old
/// predicate, an empty/absent marker is **never** a wildcard — it is the gated
/// content predicate.
pub fn predicate_mode(marker: Option<&str>, extract: Option<&str>) -> PredicateMode {
    if extract.is_some() {
        PredicateMode::Custom
    } else if marker.map(|m| !m.is_empty()).unwrap_or(false) {
        PredicateMode::Marker
    } else {
        PredicateMode::EmptyMarker
    }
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
    /// KYVELIX-W715A: the wait hit its deadline without the predicate ever
    /// becoming true (`ready_ms` is then the cap, a censored observation).
    pub timed_out: bool,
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
                        timed_out: false,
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
                timed_out: true,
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
    /// Whether the timed extraction predicate became true before the cap.
    /// This is the *selector/marker* match, not the content verdict.
    pub predicate_matched: bool,
    /// KYVELIX-W715A: content-based "extracted". True when the predicate
    /// matched, OR when the post-timing DOM sample proves real content
    /// ([`content_evidence`]) even though the timed predicate missed — e.g. a
    /// page whose data arrived after the extraction timeout (aliexpress 36 s,
    /// usa.gov 20.9 s). A blocked page is never extracted.
    pub extracted: bool,
    /// KYVELIX-W715A: the timed wait hit its deadline. Such a run is counted
    /// as extracted when content is present but is EXCLUDED from the latency
    /// medians (its TTE is censored at the cap, not measured).
    pub timed_out: bool,
    /// Number of predicate evaluations (1 = ready immediately).
    pub extraction_checks: u32,
    /// KYVELIX-W711A: page classified as a block/interstitial (throttle,
    /// challenge, captcha, consent-only). Excluded from every timing median.
    pub blocked: bool,
    /// `None` when not blocked; otherwise the [`detect_block`] reason
    /// (`http-status-503`, `title-keyword:server busy`, …).
    pub block_reason: Option<String>,
    /// `PerformanceNavigationTiming.responseStatus` (0 = unknown).
    pub status: u16,
    /// KYVELIX-W715A: visible text length, `None` when no DOM sample was
    /// obtained (navigation failure, engine wedge, probe timeout). JSON emits
    /// `text_len: null` plus the `-1` sentinel alias `textlen`.
    pub text_len: Option<usize>,
    /// `document.title` sampled after the timed path.
    pub title: String,
    /// KYVELIX-W715A: `Page.navigate` `errorText` (net/CSP/abort), verbatim.
    pub nav_error: Option<String>,
    /// KYVELIX-W715A: `exceptionDetails` text from a failed facts probe.
    pub probe_exception: Option<String>,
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

    /// KYVELIX-W715A: `-1` when no DOM sample was obtained, else the sampled
    /// visible-text length. This is the `txt` column in the benchmark report.
    pub fn text_len_signal(&self) -> i64 {
        self.text_len.map(|n| n as i64).unwrap_or(TEXT_LEN_UNKNOWN)
    }

    /// A run contributes a *measured* clean TTE to the medians when it is not
    /// blocked, did not hit the timeout cap, and either the predicate matched
    /// or a DOM sample was obtained. A no-sample run (`txt=-1`) and a
    /// timed-out run are counted but never timed.
    pub fn measured(&self) -> bool {
        !self.blocked && !self.timed_out && (self.predicate_matched || self.text_len.is_some())
    }
}

/// KYVELIX-W715A: a run that never produced a signed-off record (navigation
/// failed, the engine never answered, or the harness lost the socket) is still
/// reported — with `text_len: None` / `txt=-1` — instead of silently vanishing
/// from the benchmark (grafana-play previously disappeared entirely).
pub fn failed_run(site: &str, url: &str, backend_requested: &str, error: &str) -> ScrapeRun {
    ScrapeRun {
        site: site.to_string(),
        url: url.to_string(),
        backend_requested: backend_requested.to_string(),
        detected: "none",
        boot_ms: 0.0,
        navigate_ms: 0.0,
        dcl_ms: 0.0,
        load_ms: 0.0,
        first_paint_ms: 0.0,
        extraction_ms: 0.0,
        predicate_matched: false,
        extracted: false,
        timed_out: false,
        extraction_checks: 0,
        blocked: false,
        block_reason: None,
        status: 0,
        text_len: None,
        title: String::new(),
        nav_error: Some(error.to_string()),
        probe_exception: None,
        native_ready: false,
        legacy_waits: false,
        legacy_paint_ms: 0.0,
        legacy_settle_ms: 0.0,
        legacy_total_ms: 0.0,
        rss_kb: 0,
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
    /// Total runs in the group (extracted + blocked + failed).
    pub n: usize,
    /// Runs whose timed predicate matched (selector/marker), excluded from
    /// blocked runs.
    pub found: usize,
    /// KYVELIX-W715A: content-based extracted runs (predicate match OR the
    /// post-timing DOM sample proves content). `found <= extracted`.
    pub extracted: usize,
    /// KYVELIX-W711A: runs excluded from the medians as block/interstitials.
    pub blocked: usize,
    /// KYVELIX-W715A: runs that hit the extraction timeout cap (counted as
    /// extracted when content was found, never timed).
    pub timed_out: usize,
    /// KYVELIX-W715A: runs with no DOM sample at all (`txt=-1`).
    pub no_sample: usize,
    /// Runs the medians are computed over ([`ScrapeRun::measured`]).
    pub counted: usize,
    /// Distinct block reasons seen in the group, sorted.
    pub block_reasons: Vec<String>,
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
            // KYVELIX-W711A/W715A: block/interstitial runs are excluded from
            // every timing median (their timings describe a throttle page, not
            // an extraction); timed-out runs are censored at the cap and
            // no-sample runs (`txt=-1`) have no measurement at all. All three
            // are reported as their own counts.
            let counted: Vec<&ScrapeRun> = g.iter().copied().filter(|r| r.measured()).collect();
            let vals = |f: &dyn Fn(&ScrapeRun) -> f64| -> Vec<f64> {
                counted.iter().map(|r| f(*r)).collect()
            };
            let boot = vals(&|r| r.boot_ms);
            let nav = vals(&|r| r.navigate_ms);
            let dcl = vals(&|r| r.dcl_ms);
            let ext = vals(&|r| r.extraction_ms);
            let post = vals(&|r| r.post_dcl_ms());
            let legacy = vals(&|r| r.legacy_total_ms);
            let checks = vals(&|r| r.extraction_checks as f64);
            let rss: Vec<u64> = counted.iter().map(|r| r.rss_kb).collect();
            let ext_min = ext.iter().cloned().fold(f64::INFINITY, f64::min);
            let ext_max = ext.iter().cloned().fold(f64::NEG_INFINITY, f64::max);
            let mut block_reasons: Vec<String> =
                g.iter().filter_map(|r| r.block_reason.clone()).collect();
            block_reasons.sort();
            block_reasons.dedup();
            ScrapeAggregate {
                site: site.clone(),
                url: g[0].url.clone(),
                backend_requested,
                detected,
                legacy_waits,
                n: g.len(),
                found: g
                    .iter()
                    .filter(|r| r.predicate_matched && !r.blocked)
                    .count(),
                extracted: g.iter().filter(|r| r.extracted).count(),
                blocked: g.iter().filter(|r| r.blocked).count(),
                timed_out: g.iter().filter(|r| r.timed_out).count(),
                no_sample: g.iter().filter(|r| r.text_len.is_none()).count(),
                counted: counted.len(),
                block_reasons,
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
        "site                 | backend | det  | sw | n | cnt | blk | ext | pm | to | ns | boot med | nav med | nav p95 | DCL med | DCL p95 | TTE med | TTE p95 | TTE min | TTE max | postDCL med | checks | legacy med | RSS MB\n",
    );
    out.push_str(
        "---------------------+---------+------+----+---+-----+-----+-----+----+----+----+----------+---------+---------+---------+---------+---------+---------+---------+---------+-------------+--------+------------+-------\n",
    );
    for a in aggs {
        out.push_str(&format!(
            "{:<20} | {:<7} | {:<4} | {:<2} | {} | {:>3} | {:>3} | {:>3} | {:>2} | {:>2} | {:>2} | {:>8.1} | {:>7.1} | {:>7.1} | {:>7.1} | {:>7.1} | {:>7.1} | {:>7.1} | {:>7.1} | {:>7.1} | {:>11.1} | {:>6.1} | {:>10.1} | {:>6.1}\n",
            crate::harness::truncate_url(&a.site, 20),
            if a.backend_requested.is_empty() { "default" } else { a.backend_requested.as_str() },
            a.detected,
            if a.legacy_waits { "on" } else { "off" },
            a.n,
            a.counted,
            a.blocked,
            a.extracted,
            a.found,
            a.timed_out,
            a.no_sample,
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
            "extraction_found": r.predicate_matched,
            "predicate_matched": r.predicate_matched,
            "extracted": r.extracted,
            "timed_out": r.timed_out,
            "extraction_checks": r.extraction_checks,
            "native_ready": r.native_ready,
            "blocked": r.blocked,
            "block_reason": r.block_reason,
            "status": r.status,
            "text_len": r.text_len,
            "textlen": r.text_len_signal(),
            "text_len_known": r.text_len.is_some(),
            // KYVELIX-A11: `text_len` is the harness probe's folded DOM sample
            // (visible walk at the sample point), never the extracted payload.
            // Carried in-band so a JSON consumer cannot read it as the payload.
            "text_len_source": "probe-visible-dom",
            "title": r.title,
            "nav_error": r.nav_error,
            "probe_exception": r.probe_exception,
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
            "predicate_matched": a.found,
            "extracted": a.extracted,
            "counted": a.counted,
            "blocked": a.blocked,
            "timed_out": a.timed_out,
            "no_sample": a.no_sample,
            "block_reasons": a.block_reasons,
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

/// KYVELIX-W711A: run-level verdict. A blocked page is **not** a failure (the
/// site refused; nothing about the engine is wrong) and **not** an extraction
/// (it must never enter a median). `Insufficient` = every run was blocked, so
/// the group has no measurement at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScrapeVerdict {
    Pass,
    Insufficient,
    Fail,
}

impl ScrapeVerdict {
    pub fn as_str(self) -> &'static str {
        match self {
            ScrapeVerdict::Pass => "PASS",
            ScrapeVerdict::Insufficient => "INSUFFICIENT",
            ScrapeVerdict::Fail => "FAIL",
        }
    }
}

pub fn scrape_verdict(runs: &[ScrapeRun]) -> ScrapeVerdict {
    if runs.is_empty() {
        return ScrapeVerdict::Fail;
    }
    if runs.iter().any(|r| !r.extracted && !r.blocked) {
        return ScrapeVerdict::Fail;
    }
    if runs.iter().any(|r| r.extracted) {
        ScrapeVerdict::Pass
    } else {
        ScrapeVerdict::Insufficient
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ---- KYVELIX-WKA111: normalized block class + CSS guarantee ---------

    /// One row per documented class, incl. the fail-closed default.
    #[test]
    fn wka111_block_class_mapping_matches_the_documented_table() {
        let rows: &[(&str, u16, Option<u64>, Option<&str>)] = &[
            (
                "waf:cloudflare-challenge",
                403,
                None,
                Some(CLASS_BLOCKED_BY_SITE),
            ),
            ("waf:datadome", 200, None, Some(CLASS_BLOCKED_BY_SITE)),
            ("http-status-403", 403, None, Some(CLASS_BLOCKED_BY_SITE)),
            ("http-status-451", 451, None, Some(CLASS_BLOCKED_BY_SITE)),
            ("http-status-500", 500, None, Some(CLASS_BLOCKED_BY_SITE)),
            ("http-status-503", 503, None, Some(CLASS_BLOCKED_BY_SITE)),
            ("http-status-429", 429, None, Some(CLASS_THROTTLED)),
            ("http-status-503", 503, Some(60), Some(CLASS_THROTTLED)),
            (
                "http-status-302",
                302,
                None,
                Some(CLASS_REDIRECTED_OFF_TARGET),
            ),
            (
                "redirected-off-target",
                200,
                None,
                Some(CLASS_REDIRECTED_OFF_TARGET),
            ),
            ("captcha-dom", 200, None, Some(CLASS_CAPTCHA_CHALLENGE)),
            ("challenge-dom", 200, None, Some(CLASS_CAPTCHA_CHALLENGE)),
            (
                "title-keyword:captcha",
                200,
                None,
                Some(CLASS_CAPTCHA_CHALLENGE),
            ),
            (
                "title-keyword:too many requests",
                200,
                None,
                Some(CLASS_THROTTLED),
            ),
            ("title-keyword:rate limit", 200, None, Some(CLASS_THROTTLED)),
            (
                "title-keyword:server busy",
                200,
                None,
                Some(CLASS_THROTTLED),
            ),
            (
                "text-keyword:complete the security check",
                200,
                None,
                Some(CLASS_CAPTCHA_CHALLENGE),
            ),
            (
                "text-keyword:unusual traffic",
                200,
                None,
                Some(CLASS_THROTTLED),
            ),
            (
                "title-keyword:access denied",
                200,
                None,
                Some(CLASS_BLOCKED_BY_SITE),
            ),
            (
                "title-keyword:access denied",
                429,
                None,
                Some(CLASS_THROTTLED),
            ),
            (
                "consent-only:we value your privacy",
                200,
                None,
                Some(CLASS_CONSENT_WALL),
            ),
            (
                "silent-block:200-empty",
                200,
                None,
                Some(CLASS_EMPTY_AFTER_DEADLINE),
            ),
            (
                "interstitial:continue shopping",
                200,
                None,
                Some(CLASS_BLOCKED_BY_SITE),
            ),
            ("some-future-reason", 200, None, Some(CLASS_BLOCKED_BY_SITE)),
            ("", 200, None, None),
        ];
        for (reason, status, retry, want) in rows {
            assert_eq!(
                block_class(reason, *status, *retry),
                *want,
                "block_class({reason:?}, {status}, {retry:?})"
            );
            if let Some(want) = want {
                assert!(BLOCK_CLASSES.contains(want), "{want} undocumented");
            }
        }
    }

    /// The classifier's own verdicts land in the documented classes, so the
    /// mapping is total over the reasons this crate actually produces.
    #[test]
    fn wka111_every_detect_block_reason_has_a_class() {
        let cases: &[(&str, usize, usize, u16, &str)] = &[
            ("Just a moment...", 200, 0, 403, "blocked_by_site"),
            ("Access denied", 120, 0, 200, "blocked_by_site"),
        ];
        for (title, text_len, links, status, want) in cases {
            let f = PageFacts {
                title: (*title).into(),
                text_len: *text_len,
                links: *links,
                status: *status,
                ..PageFacts::default()
            };
            let reason = detect_block(&f).expect("a block reason");
            assert_eq!(
                block_class(&reason, f.status, None),
                Some(*want),
                "reason {reason} did not map to {want}"
            );
        }
    }

    /// KYVELIX-WKA111: the DOM/native extraction (the tier-0 path) must never
    /// put CSS into `text` — not with `<style>` in `<head>`, not with
    /// `<style>` in `<body>`, not the inline `style` attribute, not an
    /// `@media` block — and that holds with `include_attrs` on and with the
    /// rendered-text and raw-text contracts.
    #[test]
    fn wka111_native_extraction_never_leaks_css_into_text() {
        let html = "<!doctype html><html><head><title>Access denied</title>\
<style>body{font-family:'SecretHeadFont',sans-serif;margin:0}\
@media screen and (max-width:600px){.x{display:none}}.y{color:red}</style>\
</head><body><style>@media print{.z{font-family:'SecretBodyFont'}}</style>\
<h1>You've been blocked</h1>\
<p style=\"font-family:'InlineFace';color:#123456\">Your request was blocked \
by our network security policy.</p>\
<div class=\"y\" style=\"margin:4px\">Reference code: 18.abcdef</div>\
</body></html>";
        let doc = dom::parse_html(html);
        for only_visible in [true, false] {
            for include_attrs in [true, false] {
                let opts = dom::NativeExtractOptions {
                    include_attrs,
                    only_visible,
                    ..dom::NativeExtractOptions::default()
                };
                let e = dom::extract_document_compact(&doc, &opts).expect("native extraction");
                for (marker, bad) in [
                    ("{", e.text.contains('{')),
                    ("}", e.text.contains('}')),
                    ("@media", e.text.to_ascii_lowercase().contains("@media")),
                    (
                        "font-family",
                        e.text.to_ascii_lowercase().contains("font-family"),
                    ),
                    ("<style", e.text.contains("<style")),
                ] {
                    assert!(
                        !bad,
                        "native extraction leaked {marker} into text \
                         (only_visible={only_visible} include_attrs={include_attrs}): {}",
                        e.text
                    );
                }
                assert!(
                    e.text.contains("You've been blocked"),
                    "the prose must still be extracted: {}",
                    e.text
                );
                assert!(e.text.contains("Reference code"), "{}", e.text);
                // The stylesheet text is not merely hidden, it is excluded.
                assert!(!e.text.contains("SecretHeadFont"), "{}", e.text);
                assert!(!e.text.contains("SecretBodyFont"), "{}", e.text);
                if include_attrs {
                    let styles = e
                        .attrs_iter()
                        .filter(|(_, _, name, _)| *name == "style")
                        .count();
                    assert_eq!(
                        styles, 2,
                        "include_attrs must carry both style attributes as attrs"
                    );
                }
            }
        }
    }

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
            predicate_matched: true,
            extracted: true,
            timed_out: false,
            extraction_checks: if ext <= 101.0 { 1 } else { 3 },
            blocked: false,
            block_reason: None,
            status: 200,
            text_len: Some(5000),
            title: format!("{} title", site),
            nav_error: None,
            probe_exception: None,
            native_ready: false,
            legacy_waits: legacy,
            legacy_paint_ms: if legacy { ext + 250.0 } else { 0.0 },
            legacy_settle_ms: if legacy { 100.0 } else { 0.0 },
            legacy_total_ms: if legacy { ext + 350.0 } else { 0.0 },
            rss_kb: 4096,
        }
    }

    fn blocked_run(
        site: &str,
        backend: &str,
        detected: &'static str,
        ext: f64,
        reason: &str,
        rss_kb: u64,
    ) -> ScrapeRun {
        let mut r = run(site, backend, detected, ext, false);
        r.predicate_matched = false;
        r.extracted = false;
        r.blocked = true;
        r.block_reason = Some(reason.to_string());
        r.rss_kb = rss_kb;
        r
    }

    fn facts(
        title: &str,
        text_len: usize,
        links: usize,
        headings: usize,
        scripts: usize,
        status: u16,
        sample: &str,
    ) -> PageFacts {
        PageFacts {
            title: title.to_string(),
            text_len,
            links,
            headings,
            scripts,
            captcha_hits: 0,
            challenge_hits: 0,
            status,
            sample: sample.to_string(),
            error: None,
            waf: crate::waf::WafSignals::default(),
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

    // ------------------------------------------------------------------
    // KYVELIX-W711A: empty-marker predicate + block/interstitial detection
    // ------------------------------------------------------------------

    #[test]
    fn empty_marker_is_never_a_wildcard() {
        // W709A root cause: `indexOf('')` is always true, so `marker: ""`
        // scored Amazon's 2.8 KB "Server Busy" page as extracted.
        assert_eq!(predicate_mode(None, None), PredicateMode::EmptyMarker);
        assert_eq!(predicate_mode(Some(""), None), PredicateMode::EmptyMarker);
        // An empty document can never satisfy the gated predicate.
        assert!(!empty_marker_ready(&facts("", 0, 0, 0, 0, 200, "")));
        // …while a marker still keeps the untouched W375A predicate path.
        assert_eq!(predicate_mode(Some("KaTeX"), None), PredicateMode::Marker);
        assert_eq!(
            predicate_mode(Some("KaTeX"), Some("(() => true)()")),
            PredicateMode::Custom
        );
        assert_eq!(
            predicate_mode(None, Some("(() => true)()")),
            PredicateMode::Custom
        );
    }

    #[test]
    fn explicit_marker_predicate_is_unchanged() {
        // KaTeX/corpus marker behaviour must not change: the same title/body
        // `indexOf` expression, with no facts probe and no block keywords.
        let expr = extraction_expr_for("KaTeX");
        assert!(expr.contains("indexOf('KaTeX') >= 0"), "{}", expr);
        assert!(expr.contains("document.title"));
        assert!(expr.contains("textContent"));
        assert!(!expr.contains("text_len"), "{}", expr);
        assert!(!expr.contains("__kyWalk"), "{}", expr);
        // Byte-identical to the W375A form (single well-known substitution
        // point: the marker literal).
        assert_eq!(expr, extraction_expr_for("KaTeX"));
        // An empty marker never compiles to the always-true `indexOf('')`.
        assert!(!extraction_expr_for("").contains("indexOf('')"));
        assert_eq!(extraction_expr_for(""), DEFAULT_EXTRACTION_EXPR);
    }

    #[test]
    fn empty_marker_static_page_is_ready() {
        // example.com under `--marker ""`: 190-char text, 1 link.
        let v = classify_page(&facts(
            "Example Domain",
            190,
            1,
            0,
            0,
            200,
            "this domain is for use in illustrative examples in documents.",
        ));
        assert!(v.ready, "{:?}", v);
        assert!(!v.blocked);
    }

    #[test]
    fn empty_marker_amazon_server_busy_2_8kb_page_is_blocked() {
        // W709A interstitial: 3,312 B encoded / 2,860 B decoded, 32 nodes,
        // 0 scripts, title "Server Busy", 813 B text.
        let page = facts(
            "Server Busy",
            813,
            1,
            0,
            0,
            200,
            "sorry something went wrong on our end. please try again or click the button below to continue shopping",
        );
        let v = classify_page(&page);
        assert!(v.blocked, "{:?}", v);
        assert_eq!(v.block_reason.as_deref(), Some("title-keyword:server busy"));
        assert!(!v.ready, "a throttle page is never extracted");

        // Same page when the engine also exposes the HTTP status.
        let mut with_status = page.clone();
        with_status.status = 503;
        assert_eq!(
            detect_block(&with_status).as_deref(),
            Some("http-status-503")
        );

        // Amazon's "continue shopping" button wording alone must not be
        // needed for the verdict — the shape is blocked without keywords too
        // when the status is a refusal.
        let status_only = facts("Amazon.com.au", 813, 1, 0, 0, 429, "");
        assert_eq!(
            detect_block(&status_only).as_deref(),
            Some("http-status-429")
        );
    }

    #[test]
    fn empty_marker_spa_shell_is_not_ready_until_content_arrives() {
        // Shell: title present, root div empty, bundle scripts, no links.
        let shell = facts("Acme App", 12, 0, 0, 3, 200, "loading");
        let v = classify_page(&shell);
        assert!(!v.blocked, "{:?}", v);
        assert!(!v.ready, "an SPA shell is not extracted");
        assert!(!empty_marker_ready(&shell));

        // After hydration the same page carries real content.
        let hydrated = facts(
            "Acme App — Dashboard",
            4200,
            12,
            4,
            3,
            200,
            "your account overview …",
        );
        assert!(empty_marker_ready(&hydrated));
    }

    /// KYVELIX-WKA60: the silent block is a **post-run** verdict. A shell that
    /// is still hydrating must keep the wait alive (`classify_page`), while the
    /// final verdict names an empty run instead of reporting an empty success.
    #[test]
    fn silent_block_is_post_run_only_and_names_an_empty_run() {
        // The observed Alibaba x5sec holding page as our engine sees it:
        // `200`, 0 visible chars, one head-only script, no links/headings and
        // no vendor evidence (HttpOnly cookie, no `script[src]`, no widget id).
        let alibaba = facts("", 0, 0, 0, 1, 200, "");
        assert_eq!(detect_block(&alibaba), None, "no positive evidence");
        let mid = classify_page(&alibaba);
        assert!(!mid.blocked, "a mid-wait poll must not stop the page");
        assert!(!mid.ready);
        let fin = classify_final(&alibaba);
        assert!(fin.blocked, "{:?}", fin);
        assert_eq!(fin.block_reason.as_deref(), Some("silent-block:200-empty"));
        assert!(!fin.ready, "a silent block is never extracted");
        assert!(!content_evidence(&alibaba));

        // An SPA shell still hydrating has the same shape: wait, then name it.
        let shell = facts("Acme App", 12, 0, 0, 3, 200, "loading");
        assert!(!classify_page(&shell).blocked);
        assert!(classify_final(&shell).blocked);

        // Content that arrived is never a block.
        let hydrated = facts(
            "Acme App — Dashboard",
            4200,
            12,
            4,
            3,
            200,
            "your account overview",
        );
        assert!(!classify_final(&hydrated).blocked);
        assert!(classify_final(&hydrated).ready);

        // Negative control: an empty search result says so in words.
        let empty_search = facts(
            "Search results",
            96,
            1,
            1,
            0,
            200,
            "no results found for widget",
        );
        assert!(!classify_final(&empty_search).blocked);

        // A non-200 never becomes a silent block (the status owns the reason).
        let refused = facts("", 0, 0, 0, 1, 503, "");
        assert_eq!(detect_block(&refused).as_deref(), Some("http-status-503"));
        assert_eq!(crate::waf::silent_block(&refused), None);
    }

    #[test]
    fn empty_marker_genuine_article_is_ready() {
        let article = facts(
            "Amazon.com.au: Shop online for Electronics, Apparel, Toys, Books",
            565_000,
            400,
            9,
            113,
            200,
            "shop online for electronics apparel toys books",
        );
        let v = classify_page(&article);
        assert!(!v.blocked, "{:?}", v);
        assert!(v.ready);
        // A long text-only page passes without links/headings.
        assert!(empty_marker_ready(&facts(
            "Long read",
            EMPTY_MARKER_TEXT_ONLY_MIN_LEN,
            0,
            0,
            0,
            200,
            "lorem ipsum"
        )));
        // A short text-only page does not.
        assert!(!empty_marker_ready(&facts(
            "Short", 200, 0, 0, 0, 200, "hello"
        )));
        // Title is required.
        assert!(!empty_marker_ready(&facts("", 4000, 50, 3, 0, 200, "hi")));
    }

    #[test]
    fn consent_only_and_bot_walls_are_blocked() {
        let consent = facts(
            "Before you continue",
            420,
            2,
            1,
            4,
            200,
            "before you continue to google search, we use cookies and data to deliver and maintain services. manage your cookies",
        );
        assert_eq!(
            detect_block(&consent).as_deref(),
            Some("consent-only:before you continue to")
        );

        let mut captcha = facts("Sorry", 300, 0, 0, 2, 200, "please try again");
        captcha.captcha_hits = 1;
        assert_eq!(detect_block(&captcha).as_deref(), Some("captcha-dom"));

        let mut challenge = facts("Just a moment...", 100, 0, 0, 3, 200, "checking");
        challenge.challenge_hits = 2;
        assert_eq!(detect_block(&challenge).as_deref(), Some("challenge-dom"));

        let wall = facts(
            "Access Denied",
            600,
            0,
            0,
            0,
            200,
            "you don't have permission to access this server. incapsula incident id 123",
        );
        assert!(detect_block(&wall).is_some());

        // A genuine article that merely mentions cookies in the footer is not
        // a block page (the phrase list is interstitial-only and shape-gated).
        let article_with_cookie_footer = facts(
            "How HTTP caching works",
            40_000,
            90,
            12,
            5,
            200,
            "this article explains caches… we use cookies in the footer of every page",
        );
        assert_eq!(detect_block(&article_with_cookie_footer), None);
    }

    #[test]
    fn keyword_block_requires_a_thin_page_shape() {
        // A genuine article that happens to be titled like an interstitial is
        // protected by the shape gate (long text, real nav).
        let song = facts(
            "Just a Moment — Wikipedia",
            250_000,
            180,
            20,
            6,
            200,
            "just a moment is a song by the band …",
        );
        assert_eq!(detect_block(&song), None);
        assert!(empty_marker_ready(&song));
        // The same phrase on a 380-byte, one-link wall is a challenge page.
        let cf = facts(
            "Just a moment...",
            380,
            1,
            0,
            2,
            200,
            "checking your browser before accessing the site",
        );
        // KYVELIX-WKA43: this page carries Cloudflare's own wording
        // ("checking your browser before accessing"), so the vendor reason is
        // the more specific one; the shape gate below still decides whether a
        // *generic* keyword applies.
        assert_eq!(
            detect_block(&cf).as_deref(),
            Some("waf:cloudflare-challenge")
        );
        // HTTP status refuses regardless of shape (no keyword needed).
        let big_refusal = facts("Access Denied", 90_000, 300, 5, 2, 403, "");
        assert_eq!(
            detect_block(&big_refusal).as_deref(),
            Some("http-status-403")
        );
    }

    /// KYVELIX-W718A: the exact 142-character Amazon bot interstitial that
    /// W717A saw counted as extracted (title `"Amazon.com"`, 2 links,
    /// 0 scripts, observed 0.25–0.74 s).
    const AMAZON_INTERSTITIAL_142: &str = "To discuss automated access to Amazon data please contact api-services-support@amazon.com. Please click the button below to continue shopping.";

    fn amazon_interstitial() -> PageFacts {
        facts("Amazon.com", 142, 2, 0, 0, 200, AMAZON_INTERSTITIAL_142)
    }

    #[test]
    fn amazon_continue_shopping_142_char_interstitial_is_blocked() {
        // The fixture is the W717A page, not an approximation of it.
        assert_eq!(AMAZON_INTERSTITIAL_142.len(), 142);
        assert!(AMAZON_INTERSTITIAL_142.contains("click the button below to continue shopping"));
        let page = amazon_interstitial();
        assert_eq!(
            detect_block(&page).as_deref(),
            Some("interstitial:continue shopping")
        );
        let v = classify_page(&page);
        assert!(v.blocked, "{:?}", v);
        assert!(!v.ready, "an interstitial is never extracted");
        assert!(
            !content_evidence(&page),
            "the W717A false positive (142 chars + 2 links) must be gone"
        );

        // The refusal statuses are unconditional and win over the phrase.
        for status in [403u16, 429, 503] {
            let mut s = page.clone();
            s.status = status;
            assert_eq!(detect_block(&s), Some(format!("http-status-{}", status)));
        }
    }

    #[test]
    fn interstitial_requires_a_tight_shape() {
        // The same wording on a real shop page (many links, scripts, long
        // text) is ordinary button copy, not a gate.
        let mut many_links = amazon_interstitial();
        many_links.links = INTERSTITIAL_MAX_LINKS + 3;
        assert_eq!(detect_block(&many_links), None);
        let mut scripted = amazon_interstitial();
        scripted.scripts = INTERSTITIAL_MAX_SCRIPTS + 1;
        assert_eq!(detect_block(&scripted), None);
        let mut long = amazon_interstitial();
        long.text_len = INTERSTITIAL_MAX_TEXT_LEN + 1;
        assert_eq!(detect_block(&long), None);
        // One inline analytics shim is tolerated on a gate page.
        let mut shim = amazon_interstitial();
        shim.scripts = INTERSTITIAL_MAX_SCRIPTS;
        assert_eq!(
            detect_block(&shim).as_deref(),
            Some("interstitial:continue shopping")
        );
        // Shapes are inclusive at the boundary.
        let mut edge = amazon_interstitial();
        edge.text_len = INTERSTITIAL_MAX_TEXT_LEN;
        edge.links = INTERSTITIAL_MAX_LINKS;
        assert!(detect_block(&edge).is_some());
    }

    #[test]
    fn every_interstitial_phrase_is_detected() {
        let cases: &[(&str, &str)] = &[
            ("please continue shopping", "interstitial:continue shopping"),
            (
                "click the button below to verify",
                "interstitial:click the button below",
            ),
            (
                "press the button below",
                "interstitial:press the button below",
            ),
            (
                "click below to continue",
                "interstitial:click below to continue",
            ),
            ("tap the button below", "interstitial:tap the button below"),
            (
                "enter the characters shown",
                "interstitial:enter the characters",
            ),
            (
                "type the characters shown",
                "interstitial:type the characters",
            ),
            ("are you a human", "interstitial:are you a human"),
            ("are you a robot", "interstitial:are you a robot"),
            ("robot check", "interstitial:robot check"),
            ("access denied", "interstitial:access denied"),
            ("request blocked", "interstitial:request blocked"),
            (
                "your request was blocked",
                "interstitial:request was blocked",
            ),
            ("please complete the captcha", "interstitial:captcha"),
        ];
        for (sample, reason) in cases {
            let gate = facts("Amazon.com", 180, 1, 0, 0, 200, sample);
            assert_eq!(
                detect_block(&gate).as_deref(),
                Some(*reason),
                "sample {:?}",
                sample
            );
            // Each phrase is ignored outside the tight shape.
            let real_page = facts("Amazon.com", 180, 12, 3, 4, 200, sample);
            assert_eq!(
                detect_block(&real_page),
                None,
                "sample {:?} on a real page",
                sample
            );
        }
        // Every phrase also respects the tiny/link-poor shape on its own.
        let mut no_scripts_but_linked = facts("Amazon.com", 180, 9, 0, 0, 200, "continue shopping");
        assert_eq!(detect_block(&no_scripts_but_linked), None);
        no_scripts_but_linked.links = 2;
        assert!(detect_block(&no_scripts_but_linked).is_some());
    }

    #[test]
    fn genuine_short_pages_still_count_as_extracted() {
        // `example.com` walks to 125 visible chars and carries one link; the
        // W718A shape gate must not turn it into a block page.
        let example = facts(
            "Example Domain",
            125,
            1,
            1,
            0,
            200,
            "this domain is for use in illustrative examples in documents. you may use this domain in literature without prior coordination",
        );
        assert_eq!(detect_block(&example), None);
        assert!(content_evidence(&example), "125 chars + a link is content");
        assert!(classify_page(&example).ready);
        // The W711A 190-char example.com shape keeps working.
        let example_190 = facts(
            "Example Domain",
            190,
            1,
            1,
            0,
            200,
            "this domain is for use in illustrative examples in documents.",
        );
        assert!(classify_page(&example_190).ready);
        // A script-free 300-char page without a gate phrase is content too.
        let short_news = facts(
            "Local news",
            300,
            2,
            1,
            1,
            200,
            "council approves the budget after a long debate",
        );
        assert_eq!(detect_block(&short_news), None);
        assert!(content_evidence(&short_news));
    }

    #[test]
    fn consent_gate_phrase_is_detected_but_a_footer_is_not() {
        let gate = facts(
            "Privacy",
            380,
            2,
            0,
            3,
            200,
            "we value your privacy. we and our partners use cookies to personalise content.",
        );
        assert_eq!(
            detect_block(&gate).as_deref(),
            Some("consent-only:we value your privacy")
        );
        // The same sentence on a real article is long → untouched.
        let article = facts(
            "Privacy engineering",
            22_000,
            40,
            8,
            5,
            200,
            "we value your privacy is a phrase you will see on many sites",
        );
        assert_eq!(detect_block(&article), None);
    }

    #[test]
    fn probe_error_is_never_blocked_and_never_ready() {
        let mut f = facts("x", 5000, 5, 1, 0, 200, "x");
        f.error = Some("boom".to_string());
        assert_eq!(detect_block(&f), None);
        assert!(!empty_marker_ready(&f));
    }

    #[test]
    fn page_facts_expr_embeds_thresholds_and_fields() {
        let expr = page_facts_expr();
        for needle in [
            "text_len",
            "links",
            "headings",
            "scripts",
            "captcha_hits",
            "challenge_hits",
            "responseStatus",
            "sample",
            "__kyWalk",
            "a[href]",
        ] {
            assert!(expr.contains(needle), "missing {} in {}", needle, expr);
        }
        assert!(expr.contains(&EMPTY_MARKER_MIN_TEXT_LEN.to_string()));
        assert!(expr.contains(&BLOCK_SAMPLE_CHARS.to_string()));
        // Balanced-ish sanity: the expression is an IIFE that returns JSON.
        assert!(expr.starts_with("(() => { try {"));
        assert!(expr.ends_with("})()"));
    }

    #[test]
    fn parse_page_facts_reads_string_and_object_replies() {
        // The probe returns a JSON *string* in `value`.
        let resp = json!({"result":{"type":"string","value":"{\"title\":\"Server Busy\",\"text_len\":813,\"links\":1,\"headings\":0,\"scripts\":0,\"captcha_hits\":0,\"challenge_hits\":0,\"status\":503,\"sample\":\"server busy\"}"}});
        let f = parse_page_facts(&resp).expect("parsed");
        assert_eq!(f.title, "Server Busy");
        assert_eq!(f.text_len, 813);
        assert_eq!(f.status, 503);
        assert_eq!(detect_block(&f).as_deref(), Some("http-status-503"));

        // An already-decoded object works too.
        let obj = json!({"result":{"value":{"title":"Example Domain","text_len":190,"links":1,"status":200}}});
        let f = parse_page_facts(&obj).expect("parsed");
        assert!(empty_marker_ready(&f));

        // A thrown expression and a non-object reply are not pages.
        assert!(parse_page_facts(&json!({"exceptionDetails":{}})).is_none());
        assert!(parse_page_facts(&json!({"result":{"value":"nope"}})).is_none());
        let err = parse_page_facts(&json!({"result":{"value":"{\"error\":\"boom\"}"}}))
            .expect("error reply still parses");
        assert!(!empty_marker_ready(&err));
        assert_eq!(detect_block(&err), None);
    }

    #[test]
    fn aggregate_excludes_blocked_runs_from_medians() {
        // Reproduces W709A/W707A: three genuine QJS runs + two 2.8 KB
        // throttle pages whose fast timings used to become the median.
        let runs = vec![
            run("amazon", "jsc", "jsc", 20_000.0, false),
            run("amazon", "jsc", "jsc", 27_000.0, false),
            blocked_run(
                "amazon",
                "jsc",
                "jsc",
                828.0,
                "title-keyword:server busy",
                102_000,
            ),
            blocked_run("amazon", "jsc", "jsc", 707.0, "http-status-503", 99_000),
            run("amazon", "jsc", "jsc", 28_000.0, false),
        ];
        let aggs = aggregate_scrape(&runs);
        assert_eq!(aggs.len(), 1);
        let a = &aggs[0];
        assert_eq!(a.n, 5);
        assert_eq!(a.counted, 3, "blocked runs are not counted");
        assert_eq!(a.blocked, 2);
        assert_eq!(a.found, 3);
        assert_eq!(a.block_reasons.len(), 2);
        // Medians are the genuine page's, not the interstitial's 707–828 ms.
        assert!((a.extraction_median_ms - 27_000.0).abs() < 1e-9);
        assert!((a.extraction_min_ms - 20_000.0).abs() < 1e-9);
        assert_eq!(a.rss_median_kb, 4096);
        // Every run blocked ⇒ no measurement at all (0, never NaN/inf).
        let all_blocked = vec![
            blocked_run("amazon", "jsc", "jsc", 707.0, "http-status-503", 1),
            blocked_run("amazon", "jsc", "jsc", 828.0, "http-status-503", 1),
        ];
        let aggs = aggregate_scrape(&all_blocked);
        assert_eq!(aggs[0].counted, 0);
        assert_eq!(aggs[0].blocked, 2);
        assert_eq!(aggs[0].found, 0);
        assert_eq!(aggs[0].extraction_median_ms, 0.0);
        assert_eq!(aggs[0].rss_median_kb, 0);
    }

    #[test]
    fn scrape_json_and_table_report_blocked_separately() {
        let runs = vec![
            run("amazon", "jsc", "jsc", 20_000.0, false),
            blocked_run(
                "amazon",
                "jsc",
                "jsc",
                828.0,
                "title-keyword:server busy",
                102_000,
            ),
        ];
        let aggs = aggregate_scrape(&runs);
        let doc = scrape_json("w711a", &runs, &aggs);
        assert_eq!(doc["runs"][0]["blocked"], false);
        assert_eq!(doc["runs"][1]["blocked"], true);
        assert_eq!(doc["runs"][1]["block_reason"], "title-keyword:server busy");
        assert_eq!(doc["runs"][1]["status"], 200);
        assert_eq!(doc["runs"][1]["text_len"], 5000);
        assert_eq!(doc["runs"][1]["text_len_source"], "probe-visible-dom");
        assert!(doc["runs"][1]["title"].as_str().unwrap().contains("amazon"));
        assert_eq!(doc["aggregates"][0]["blocked"], 1);
        assert_eq!(doc["aggregates"][0]["counted"], 1);
        assert_eq!(
            doc["aggregates"][0]["block_reasons"][0],
            "title-keyword:server busy"
        );
        let table = render_scrape_table(&aggs);
        assert!(table.contains("blk"), "{}", table);
        assert!(table.contains("cnt"), "{}", table);
    }

    #[test]
    fn verdict_treats_blocked_as_excluded_not_failed() {
        let extracted = vec![run("amazon", "jsc", "jsc", 20_000.0, false)];
        assert_eq!(scrape_verdict(&extracted), ScrapeVerdict::Pass);
        let mixed = vec![
            run("amazon", "jsc", "jsc", 20_000.0, false),
            blocked_run("amazon", "jsc", "jsc", 828.0, "http-status-503", 1),
        ];
        assert_eq!(scrape_verdict(&mixed), ScrapeVerdict::Pass);
        let only_blocked = vec![blocked_run(
            "amazon",
            "jsc",
            "jsc",
            828.0,
            "http-status-503",
            1,
        )];
        assert_eq!(
            scrape_verdict(&only_blocked),
            ScrapeVerdict::Insufficient,
            "nothing was measured, so this is not a PASS"
        );
        let mut failed = run("amazon", "jsc", "jsc", 30_000.0, false);
        failed.predicate_matched = false;
        failed.extracted = false;
        assert_eq!(scrape_verdict(&[failed]), ScrapeVerdict::Fail);
        assert_eq!(scrape_verdict(&[]), ScrapeVerdict::Fail);
        assert_eq!(ScrapeVerdict::Insufficient.as_str(), "INSUFFICIENT");
    }

    // ------------------------------------------------------------------
    // KYVELIX-W715A: content-based counting + txt=-1 semantics
    // ------------------------------------------------------------------

    #[test]
    fn content_evidence_thresholds_and_block_exclusion() {
        // short article body with one link: not enough text
        assert!(!content_evidence(&facts("t", 119, 1, 0, 0, 200, "")));
        // 120 chars + link passes, 120 chars with no link/heading fails
        assert!(content_evidence(&facts("t", 120, 1, 0, 0, 200, "")));
        assert!(content_evidence(&facts("t", 120, 0, 1, 0, 200, "")));
        assert!(!content_evidence(&facts("t", 120, 0, 0, 0, 200, "")));
        // 1000 chars of text alone passes even with zero links
        assert!(content_evidence(&facts("t", 1000, 0, 0, 0, 200, "")));
        // a block page is never content, however much text it has
        let f = facts("Server Busy", 813, 1, 0, 0, 503, "server busy");
        assert!(detect_block(&f).is_some());
        assert!(!content_evidence(&f));
        // the thin-shape gate means a real long article titled "Server Busy"
        // is not a block and its content counts
        let long = facts("Server Busy", 50_000, 100, 20, 5, 200, "");
        assert!(detect_block(&long).is_none());
        assert!(content_evidence(&long));
        // empty_marker_ready additionally requires a title
        assert!(!empty_marker_ready(&facts("", 4649, 109, 17, 51, 200, "")));
        assert!(empty_marker_ready(&facts(
            "AliExpress",
            4649,
            109,
            17,
            51,
            200,
            ""
        )));
    }

    #[test]
    fn text_len_sentinel_distinguishes_no_sample_from_empty_sample() {
        // no fact => -1 (navigation failure / engine wedge / probe timeout)
        assert_eq!(text_len_signal(None), TEXT_LEN_UNKNOWN);
        assert_eq!(text_len_signal(None), -1);
        assert!(!text_len_known(-1));
        assert!(!text_len_empty(-1));
        // sampled but empty (DDG SERP before hydration) => 0
        let empty = facts("rust async runtime at DuckDuckGo", 0, 1, 0, 27, 200, "");
        assert_eq!(text_len_signal(Some(&empty)), 0);
        assert!(text_len_known(0));
        assert!(text_len_empty(0));
        // sampled content
        let content = facts("AliExpress", 4649, 109, 17, 51, 200, "");
        assert_eq!(text_len_signal(Some(&content)), 4649);
        assert!(text_len_known(4649));
        assert!(!text_len_empty(4649));
    }

    #[test]
    fn timed_out_run_with_content_is_extracted_but_not_measured() {
        // aliexpress: predicate never matched inside the 30 s cap, but the
        // post-timeout probe saw 4,649 chars at DCL 36.1 s.
        let mut r = run("aliexpress", "quickjs", "quickjs", 30_000.0, false);
        r.predicate_matched = false;
        r.extracted = true;
        r.timed_out = true;
        r.dcl_ms = 36_152.8;
        r.text_len = Some(4649);
        r.title = "AliExpress - Affordable Chinese Stores".to_string();
        assert!(!r.measured(), "a censored TTE is never timed");
        assert_eq!(scrape_verdict(&[r.clone()]), ScrapeVerdict::Pass);
        let aggs = aggregate_scrape(&[r]);
        assert_eq!(aggs[0].n, 1);
        assert_eq!(aggs[0].found, 0, "the marker predicate never matched");
        assert_eq!(aggs[0].extracted, 1, "content-based count is 1");
        assert_eq!(aggs[0].timed_out, 1);
        assert_eq!(aggs[0].counted, 0);
        assert_eq!(aggs[0].extraction_median_ms, 0.0);
    }

    #[test]
    fn aggregate_reports_predicate_vs_extracted_vs_nosample() {
        let mut late = run("usa-gov", "quickjs", "quickjs", 20_000.0, false);
        late.predicate_matched = false;
        late.extracted = true;
        late.timed_out = true;
        late.text_len = Some(3905);
        let matched = run("hn", "quickjs", "quickjs", 889.0, false);
        let mut ddg = run("ddg-serp", "quickjs", "quickjs", 17_400.0, false);
        ddg.predicate_matched = false;
        ddg.extracted = false;
        ddg.timed_out = true;
        ddg.text_len = Some(0);
        let grafana = failed_run(
            "grafana-play",
            "https://play.grafana.org/",
            "quickjs",
            "evaluate wedged",
        );
        let runs = vec![late, matched, ddg, grafana];
        let aggs = aggregate_scrape(&runs);
        assert_eq!(aggs.len(), 4);
        let usa = &aggs[0];
        assert_eq!(
            (usa.found, usa.extracted, usa.timed_out, usa.counted),
            (0, 1, 1, 0)
        );
        let hn = &aggs[1];
        assert_eq!(
            (hn.found, hn.extracted, hn.timed_out, hn.counted),
            (1, 1, 0, 1)
        );
        let ddg = &aggs[2];
        assert_eq!(
            (ddg.found, ddg.extracted, ddg.timed_out, ddg.no_sample),
            (0, 0, 1, 0)
        );
        let g = &aggs[3];
        assert_eq!((g.found, g.extracted, g.no_sample, g.counted), (0, 0, 1, 0));
        assert_eq!(g.extraction_median_ms, 0.0);
        assert_eq!(
            scrape_verdict(&runs),
            ScrapeVerdict::Fail,
            "ddg + grafana are genuine misses"
        );
    }

    #[test]
    fn failed_run_json_emits_txt_minus_one() {
        let r = failed_run(
            "grafana-play",
            "https://play.grafana.org/",
            "quickjs",
            "Runtime.evaluate timed out",
        );
        assert_eq!(r.text_len_signal(), -1);
        assert!(!r.measured());
        assert_eq!(r.nav_error.as_deref(), Some("Runtime.evaluate timed out"));
        let aggs = aggregate_scrape(&[r.clone()]);
        let doc = scrape_json("w715a", &[r], &aggs);
        assert_eq!(doc["runs"][0]["textlen"], -1);
        assert!(doc["runs"][0]["text_len"].is_null());
        assert_eq!(doc["runs"][0]["text_len_known"], false);
        assert_eq!(doc["runs"][0]["extracted"], false);
        assert_eq!(doc["runs"][0]["timed_out"], false);
        assert_eq!(doc["aggregates"][0]["no_sample"], 1);
        assert_eq!(doc["aggregates"][0]["counted"], 0);
        assert_eq!(
            scrape_verdict(&[failed_run("g", "u", "qjs", "x")]),
            ScrapeVerdict::Fail
        );
    }

    #[test]
    fn parse_exception_text_reads_cdp_exception_details() {
        let resp = json!({
            "exceptionDetails": {
                "text": "Uncaught",
                "exception": { "description": "RangeError: Maximum call stack size exceeded\n    at x" }
            }
        });
        assert_eq!(
            parse_exception_text(&resp).as_deref(),
            Some("RangeError: Maximum call stack size exceeded")
        );
        assert_eq!(parse_exception_text(&json!({"result":{}})), None);
    }
}
