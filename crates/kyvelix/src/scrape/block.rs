//! Post-timing block/interstitial classification for `kyvelix scrape`.
//!
//! A compact subset of the testkit scrape rules (the full corpus-tuned set
//! lives in `testkit::scrape`, which this binary intentionally does not link).
//! The probe is sampled **after** the extraction time is recorded, so it can
//! never inflate `t_first_text_ms`. A tier-0 text-first document skips the
//! probe entirely (it had sufficient server-rendered text by construction,
//! and a JS probe would materialize the DOM tier-0 exists to avoid).

use serde_json::{json, Value};

use crate::scrape::cdp::CdpClient;
use crate::scrape::waf;

/// HTTP statuses that are a refusal by definition.
pub const BLOCK_STATUSES: &[u16] = &[403, 429, 451, 503];

/// Title phrases used by WAF/CDN interstitials.
pub const TITLE_KEYWORDS: &[&str] = &[
    "just a moment",
    "attention required",
    "access denied",
    "access to this page has been denied",
    "are you a robot",
    "verify you are human",
    "checking your browser",
    "ddos-guard",
    "captcha",
    "too many requests",
    "request blocked",
    "403 forbidden",
    "pardon our interruption",
    "unusual traffic",
];

/// Body phrases used by WAF/CDN interstitials.
pub const TEXT_KEYWORDS: &[&str] = &[
    "enable javascript and cookies to continue",
    "checking if the site connection is secure",
    "verify you are human",
    "are you a robot",
    "unusual traffic",
    "request unsuccessful",
    "access denied",
    "cf-error-details",
    "px-captcha",
    "please complete the security check",
    // KYVELIX-WKA60: the Alibaba `x5sec` holding page's inline-script markers
    // (a challenge shell's script source is body text, so the sample sees them).
    "x5secdata",
    "_____tmd_____",
    "rgv587",
    "click to feedback",
];

/// KYVELIX-WKA111: the normalized, consumer-facing block class. One of these
/// six names is emitted as `block_class` beside the specific `reason`, so a
/// downstream pipeline never has to parse reason strings. The mapping is
/// documented in [`block_class`].
pub const CLASS_BLOCKED_BY_SITE: &str = "blocked_by_site";
pub const CLASS_CAPTCHA_CHALLENGE: &str = "captcha_challenge";
pub const CLASS_CONSENT_WALL: &str = "consent_wall";
pub const CLASS_REDIRECTED_OFF_TARGET: &str = "redirected_off_target";
pub const CLASS_EMPTY_AFTER_DEADLINE: &str = "empty_after_deadline";
pub const CLASS_THROTTLED: &str = "throttled";

/// Every semantic class, in documentation order (a drift guard asserts the
/// list is exhaustive over the reason vocabulary).
#[allow(dead_code)] // read by the WKA111 guarantee/drift tests
pub const BLOCK_CLASSES: &[&str] = &[
    CLASS_BLOCKED_BY_SITE,
    CLASS_CAPTCHA_CHALLENGE,
    CLASS_CONSENT_WALL,
    CLASS_REDIRECTED_OFF_TARGET,
    CLASS_EMPTY_AFTER_DEADLINE,
    CLASS_THROTTLED,
];

/// KYVELIX-WKA111: how many characters of a block page's prose are kept as
/// the `block_page_text` diagnostic (the block page is never content).
pub const BLOCK_PAGE_TEXT_CAP: usize = 500;

/// KYVELIX-WKA111 P0-4: phrases that make a short page a *placeholder shell*
/// rather than content. Only consulted when the page is below the usable floor
/// and the bounded settle saw no visible change, so a real article that merely
/// contains the word "loading" is never affected.
pub const PLACEHOLDER_PHRASES: &[&str] = &[
    "loading",
    "please wait",
    "one moment",
    "just a moment",
    "initializing",
    "please enable javascript",
    "enable javascript and cookies",
    "holding page",
];

/// Does this text still read as a loading/placeholder shell?
pub fn placeholder_text(text: &str) -> bool {
    let folded = fold(text).to_lowercase();
    PLACEHOLDER_PHRASES.iter().any(|p| folded.contains(p))
}

/// The CSS shapes that must never appear in extracted text or in the block
/// diagnostic (`@media`/`font-family` cover a stylesheet body, the braces an
/// inline rule block, `<style` a style element that reached the text at all).
pub const CSS_MARKERS: &[&str] = &["{", "}", "@media", "font-family", "<style"];

/// The first CSS marker in `text`, if any (used by the WKA111 guarantee tests
/// on both extraction paths).
#[allow(dead_code)] // test-facing assertion helper
pub fn text_css_marker(text: &str) -> Option<&'static str> {
    // `to_ascii_lowercase` preserves byte length, so the offsets found in the
    // lowered copy are valid in the original.
    let lower = text.to_ascii_lowercase();
    CSS_MARKERS.iter().copied().find(|m| lower.contains(*m))
}

/// KYVELIX-WKA111: the diagnostic copy of a block page's prose.
///
/// The emitted `text` of a blocked record is **empty** (a block page is not
/// content); this is the bounded, CSS-free copy kept for the operator. It is
/// capped at [`BLOCK_PAGE_TEXT_CAP`] characters and additionally cut at the
/// first CSS marker, so a stylesheet body that somehow reached the extraction
/// can never be published through the diagnostic field either.
pub fn block_page_text(text: &str) -> String {
    let capped: String = text.chars().take(BLOCK_PAGE_TEXT_CAP).collect();
    let lower = capped.to_ascii_lowercase();
    let mut cut = capped.len();
    for marker in CSS_MARKERS {
        if let Some(i) = lower.find(*marker) {
            cut = cut.min(i);
        }
    }
    fold(&capped[..cut])
}

/// KYVELIX-WKA111: map the specific `reason` (plus the wire status and the
/// `Retry-After` the capture carried) to its normalized class.
///
/// | `reason`                                   | `block_class`            |
/// |--------------------------------------------|--------------------------|
/// | `waf:<vendor>` (Cloudflare/DataDome/PX/…)  | `blocked_by_site`        |
/// | `http-status-4xx` / `http-status-5xx`      | `blocked_by_site`        |
/// | `http-status-429` (or 503 + `Retry-After`) | `throttled`              |
/// | `http-status-3xx`                          | `redirected_off_target`  |
/// | `captcha-dom`, `challenge-dom`             | `captcha_challenge`      |
/// | `title-keyword:captcha` &c.                | `captcha_challenge`      |
/// | `title-keyword:too many requests` &c.      | `throttled`              |
/// | `consent-only:<kw>`                        | `consent_wall`           |
/// | `silent-block:200-empty`                   | `empty_after_deadline`   |
/// | `interstitial:<kw>`, anything unrecognised | `blocked_by_site`        |
///
/// `None` only when there is no reason at all (an unblocked page).
pub fn block_class(reason: &str, status: u16, retry_after_ms: Option<u64>) -> Option<&'static str> {
    let reason = reason.trim();
    if reason.is_empty() {
        return None;
    }
    // Evidence-free by definition: the deadline expired on an empty 200.
    if reason == waf::SILENT_REASON {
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
        return Some(keyword_class(kw, status, retry_after_ms));
    }
    // A vendor shell is the site refusing us: specific, but the same class.
    if reason.starts_with("waf:") {
        return Some(CLASS_BLOCKED_BY_SITE);
    }
    if let Some(code) = reason
        .strip_prefix("http-status-")
        .and_then(|c| c.trim().parse::<u16>().ok())
    {
        return Some(status_class(code, retry_after_ms));
    }
    if reason.starts_with("redirect") || reason.contains("off-target") {
        return Some(CLASS_REDIRECTED_OFF_TARGET);
    }
    // `interstitial:<kw>` (a "continue shopping"/"click below" gate) and any
    // future reason this table has not met yet: fail **closed** — an unknown
    // block is still the site refusing to serve content.
    Some(CLASS_BLOCKED_BY_SITE)
}

/// The class of a bare HTTP refusal status.
fn status_class(code: u16, retry_after_ms: Option<u64>) -> &'static str {
    match code {
        // 429 is a rate limit by definition; a 503 that names a Retry-After
        // is the same conversation (overload), not a content refusal.
        429 => CLASS_THROTTLED,
        503 if retry_after_ms.is_some() => CLASS_THROTTLED,
        300..=399 => CLASS_REDIRECTED_OFF_TARGET,
        _ => CLASS_BLOCKED_BY_SITE,
    }
}

/// The class of a `title-keyword:` / `text-keyword:` gate phrase.
///
/// Keep these two lists identical to `testkit::scrape::keyword_block_class`:
/// the WKA111 drift guard runs both implementations over both keyword
/// vocabularies.
fn keyword_class(kw: &str, status: u16, retry_after_ms: Option<u64>) -> &'static str {
    match kw {
        // A rate-limit vocabulary is a throttling signal, not a refusal.
        "too many requests" | "unusual traffic" | "rate limit" | "rate limited" | "server busy" => {
            CLASS_THROTTLED
        }
        // Interactive human-verification gates are their own class.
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

/// A page is "thin" when it is too small and link-poor to be real content;
/// every keyword rule below is corroborated by this shape so a genuine page
/// that merely mentions "captcha" is never misclassified.
pub const THIN_MAX_TEXT: usize = 20_000;
pub const THIN_MAX_LINKS: usize = 60;

/// Page facts sampled with one `Runtime.evaluate`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Facts {
    pub title: String,
    pub text_len: usize,
    pub links: usize,
    /// KYVELIX-WKA60: `h1,h2,h3` count (a content page has headings; a holding
    /// page does not).
    pub headings: usize,
    /// KYVELIX-WKA60: every `<script>` (inline + `src`), the script-dominated
    /// half of the silent-block rule.
    pub scripts: usize,
    pub captcha_hits: usize,
    pub challenge_hits: usize,
    pub status: u16,
    pub sample: String,
    /// KYVELIX-WKA42 (WKA43/WKA60): per-vendor WAF evidence — cookie names,
    /// challenge script URLs, challenge-widget id/class tokens, and the
    /// document URL. Response headers are not sampled here (the CLI has no
    /// response-header tap), so that class stays empty.
    pub waf: waf::WafSignals,
}

/// One probe expression: raw body length (a cheap lower bound), the link /
/// heading / script counts, captcha/challenge selectors, the navigation
/// response status, a folded 2,000-char text sample, and (shell-sized
/// documents only) the WAF evidence WKA43/WKA60 need.
pub fn facts_expr() -> &'static str {
    r#"(() => { try {
  const body = document.body || document.documentElement || null;
  const raw = body ? (body.textContent || '') : '';
  const title = (typeof document.title === 'string') ? document.title : '';
  const fold = (s) => String(s || '').replace(/[\s\uFEFF\u00A0]+/g, ' ').trim();
  let links = 0, headings = 0, scripts = 0, captcha = 0, challenge = 0;
  try { links = document.querySelectorAll('a[href]').length; } catch (e) {}
  try { headings = document.querySelectorAll('h1,h2,h3').length; } catch (e) {}
  try { scripts = document.querySelectorAll('script').length; } catch (e) {}
  try { captcha = document.querySelectorAll('[id*=captcha],[class*=captcha],[id*=Captcha],[class*=Captcha],iframe[src*=recaptcha],iframe[src*=hcaptcha],iframe[src*=turnstile]').length; } catch (e) {}
  try { challenge = document.querySelectorAll('#challenge-form,#challenge-running,#challenge-body-text,[id*=px-captcha],[class*=px-captcha],script[src*=challenge],script[src*=captcha]').length; } catch (e) {}
  let status = 0;
  try {
    const nav = (typeof performance !== 'undefined' && performance.getEntriesByType)
      ? (performance.getEntriesByType('navigation') || [])[0] : null;
    if (nav && nav.responseStatus) status = nav.responseStatus | 0;
  } catch (e) {}
  // KYVELIX-WKA43/WKA60: vendor evidence, sampled only for shell-sized
  // documents (a challenge page is always small, so a real page pays nothing).
  const rawLen = raw.length;
  let wcookies = '', wsrcs = '', wdom = '', wurl = '';
  if (rawLen <= 61440) {
    try { wurl = String(location.href || '').slice(0, 400).toLowerCase(); } catch (e) {}
    try { wcookies = String(document.cookie || '').slice(0, 1200); } catch (e) {}
    try {
      const ss = document.querySelectorAll('script[src]');
      const sn = Math.min(ss.length, 24); const so = [];
      for (let i = 0; i < sn; i++) so.push(String(ss[i].src || ''));
      wsrcs = so.join(' ').slice(0, 2000);
    } catch (e) {}
    try {
      const els = document.querySelectorAll('[id*=challenge],[class*=challenge],[id*=captcha],[class*=captcha],[id^=cf-],[class^=cf-],[id^=px-],[class^=px-],[id*=datadome],[class*=datadome],[id*=abck],[class*=abck],[id*=incapsula],[class*=incapsula],[id*=waf],[class*=waf],[id^=dd-],[class^=dd-],[id*=bm-],[class*=bm-],[id*=sec-],[class*=sec-],[id*=nc_],[class*=nc_],[id*=baxia],[class*=baxia],[id*=x5sec],[class*=x5sec],[id*=tmd],[class*=tmd]');
      const en = Math.min(els.length, 64); const eo = [];
      for (let i = 0; i < en; i++) { const el = els[i]; if (el.id) eo.push(String(el.id)); const cn = el.className; if (typeof cn === 'string' && cn) eo.push(cn); }
      wdom = eo.join(' ').slice(0, 2000);
    } catch (e) {}
  }
  return JSON.stringify({ title: title, text_len: rawLen, links: links,
    headings: headings, scripts: scripts,
    captcha_hits: captcha, challenge_hits: challenge, status: status,
    sample: fold(raw).slice(0, 2000).toLowerCase(),
    waf: { cookies: wcookies, scripts: wsrcs, dom_tokens: wdom, url: wurl } });
} catch (e) { return JSON.stringify({ error: String(e) }); } })()"#
}

/// Sample the page facts once. `None` on any engine/probe failure (never
/// treated as a block).
pub async fn probe(cdp: &mut CdpClient, session: &str) -> Option<Facts> {
    let resp = cdp
        .call(
            "Runtime.evaluate",
            json!({ "expression": facts_expr(), "returnByValue": true }),
            Some(session),
        )
        .await
        .ok()?;
    parse_facts(&resp)
}

/// Parse a `Runtime.evaluate` (`returnByValue`) reply of [`facts_expr`].
pub fn parse_facts(resp: &Value) -> Option<Facts> {
    if resp.get("exceptionDetails").is_some() {
        return None;
    }
    let value = resp.get("result")?.get("value")?;
    let value = match value.as_str() {
        Some(s) => serde_json::from_str::<Value>(s).ok()?,
        None => value.clone(),
    };
    if !value.is_object() || value.get("error").is_some() {
        return None;
    }
    let num = |k: &str| value.get(k).and_then(Value::as_i64).unwrap_or(0);
    let non_neg = |k: &str| -> usize { num(k).max(0) as usize };
    // KYVELIX-WKA43/WKA60: the `waf` block is optional (older probes and
    // engines that answer without it must still parse).
    let waf_raw = value.get("waf");
    let waf_str = |k: &str| -> String {
        waf_raw
            .and_then(|w| w.get(k))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    };
    let waf = waf::WafSignals {
        cookies: waf::cookie_names(&waf_str("cookies")),
        scripts: waf::script_urls(&waf_str("scripts")),
        dom_tokens: waf::dom_token_list(&waf_str("dom_tokens")),
        headers: Vec::new(),
        url: waf_str("url"),
    };
    Some(Facts {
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
        waf,
    })
}

/// Classify a capture. `facts` is `None` for a tier-0 skip (no probe ran).
/// Returns `(blocked, reason)`.
///
/// Order matters (KYVELIX-WKA43): **vendor detection runs before the status
/// check**, so an Akamai 403 "Reference #18." is reported as `waf:akamai`
/// instead of `http-status-403`; with no vendor evidence the corpus-tuned
/// status/keyword rules below stay in charge. The evidence-free
/// `silent-block:200-empty` rule (WKA60) is evaluated **last**, once we know
/// the capture really has no readable text.
pub fn classify(
    facts: Option<&Facts>,
    title: &str,
    text: &str,
    status: u16,
) -> (bool, Option<String>) {
    let text_len = facts
        .map(|f| f.text_len)
        .unwrap_or_else(|| text.chars().count());
    let links = facts.map(|f| f.links).unwrap_or(0);
    let empty_waf = waf::WafSignals::default();
    let signals = facts.map(|f| &f.waf).unwrap_or(&empty_waf);
    let sample = match facts {
        Some(f) if !f.sample.is_empty() => f.sample.clone(),
        _ => fold(text).to_lowercase().chars().take(2000).collect(),
    };
    // KYVELIX-WKA43: name the vendor before the generic status/keyword rules.
    if let Some(reason) = waf::detect_parts(title, &sample, text_len, links, signals) {
        return (true, Some(reason));
    }
    if BLOCK_STATUSES.contains(&status) {
        return (true, Some(format!("http-status-{status}")));
    }
    let thin = text_len <= THIN_MAX_TEXT && links <= THIN_MAX_LINKS;
    if !thin {
        return (false, None);
    }
    if let Some(f) = facts {
        if f.challenge_hits > 0 {
            return (true, Some("challenge-dom".to_string()));
        }
        if f.captcha_hits > 0 {
            return (true, Some("captcha-dom".to_string()));
        }
    }
    let folded_title = fold(title).to_lowercase();
    for kw in TITLE_KEYWORDS {
        if folded_title.contains(kw) {
            return (true, Some(format!("title-keyword:{kw}")));
        }
    }
    for kw in TEXT_KEYWORDS {
        if sample.contains(kw) {
            return (true, Some(format!("text-keyword:{kw}")));
        }
    }
    // KYVELIX-WKA60: an evidence-free `200` with no readable text is a named
    // failure, not an empty successful scrape. Evaluated once, post-deadline
    // (never in a readiness poll, where `blocked` is terminal).
    if let Some(reason) = waf::silent_block_parts(
        status,
        text_len,
        links,
        facts.map(|f| f.headings).unwrap_or(0),
        facts.map(|f| f.scripts).unwrap_or(0),
        facts.map(|f| f.captcha_hits).unwrap_or(0),
        facts.map(|f| f.challenge_hits).unwrap_or(0),
    ) {
        return (true, Some(reason));
    }
    (false, None)
}

pub(super) fn fold(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut space = false;
    for c in s.chars() {
        if c.is_whitespace() || c == '\u{feff}' || c == '\u{a0}' {
            space = true;
        } else {
            if space && !out.is_empty() {
                out.push(' ');
            }
            space = false;
            out.push(c);
        }
    }
    out.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refusal_status_is_always_a_block() {
        let f = Facts {
            status: 503,
            text_len: 100_000,
            links: 500,
            ..Facts::default()
        };
        assert_eq!(
            classify(Some(&f), "", "long real page", f.status),
            (true, Some("http-status-503".to_string()))
        );
    }

    #[test]
    fn keyword_rules_need_a_thin_shape() {
        let thick = Facts {
            status: 200,
            text_len: 40_000,
            links: 100,
            ..Facts::default()
        };
        assert_eq!(
            classify(Some(&thick), "Just a moment...", "captcha", thick.status),
            (false, None)
        );
        let thin = Facts {
            status: 200,
            text_len: 900,
            links: 1,
            ..Facts::default()
        };
        assert_eq!(
            classify(Some(&thin), "Just a moment...", "", thin.status),
            (true, Some("title-keyword:just a moment".to_string()))
        );
    }

    #[test]
    fn captcha_and_challenge_selectors_block_thin_pages_only() {
        let f = Facts {
            status: 200,
            text_len: 800,
            links: 1,
            captcha_hits: 2,
            ..Facts::default()
        };
        assert_eq!(
            classify(Some(&f), "", "", f.status),
            (true, Some("captcha-dom".to_string()))
        );
        let f = Facts {
            status: 200,
            text_len: 800,
            links: 1,
            challenge_hits: 1,
            ..Facts::default()
        };
        assert_eq!(
            classify(Some(&f), "", "", f.status),
            (true, Some("challenge-dom".to_string()))
        );
    }

    #[test]
    fn tier0_pages_without_facts_are_never_blocked() {
        let long = "real server-rendered text ".repeat(100);
        assert_eq!(classify(None, "Example Domain", &long, 0), (false, None));
    }

    #[test]
    fn parse_facts_reads_the_json_string_reply() {
        let resp = json!({
            "result": {
                "type": "string",
                "value": "{\"title\":\"T\",\"text_len\":123,\"links\":4,\"captcha_hits\":0,\"challenge_hits\":0,\"status\":200,\"sample\":\"hello\"}"
            }
        });
        let f = parse_facts(&resp).expect("facts");
        assert_eq!(f.title, "T");
        assert_eq!(f.text_len, 123);
        assert_eq!(f.links, 4);
        assert_eq!(f.status, 200);
        assert_eq!(f.sample, "hello");
        assert!(parse_facts(&json!({"exceptionDetails": {}})).is_none());
    }

    #[test]
    fn fold_collapses_whitespace() {
        assert_eq!(fold("  a \n\t b\u{a0}c "), "a b c");
    }

    // ---- KYVELIX-WKA111: normalized block class + CSS guarantees --------

    /// The mapping table, one row per documented class.
    #[test]
    fn wka111_block_class_mapping_is_total_and_semantic() {
        let rows: &[(&str, u16, Option<u64>, Option<&str>)] = &[
            // vendor WAF shells are a refusal by the site
            (
                "waf:cloudflare-challenge",
                403,
                None,
                Some(CLASS_BLOCKED_BY_SITE),
            ),
            ("waf:datadome", 200, None, Some(CLASS_BLOCKED_BY_SITE)),
            ("waf:akamai", 403, None, Some(CLASS_BLOCKED_BY_SITE)),
            ("waf:alibaba-x5sec", 200, None, Some(CLASS_BLOCKED_BY_SITE)),
            // block statuses
            ("http-status-403", 403, None, Some(CLASS_BLOCKED_BY_SITE)),
            ("http-status-451", 451, None, Some(CLASS_BLOCKED_BY_SITE)),
            ("http-status-500", 500, None, Some(CLASS_BLOCKED_BY_SITE)),
            ("http-status-503", 503, None, Some(CLASS_BLOCKED_BY_SITE)),
            // throttling is its own class
            ("http-status-429", 429, None, Some(CLASS_THROTTLED)),
            ("http-status-429", 429, Some(120), Some(CLASS_THROTTLED)),
            ("http-status-503", 503, Some(30), Some(CLASS_THROTTLED)),
            // a redirect that never produced the target document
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
            // interactive challenge vs plain refusal
            ("captcha-dom", 200, None, Some(CLASS_CAPTCHA_CHALLENGE)),
            ("challenge-dom", 200, None, Some(CLASS_CAPTCHA_CHALLENGE)),
            (
                "title-keyword:captcha",
                200,
                None,
                Some(CLASS_CAPTCHA_CHALLENGE),
            ),
            (
                "title-keyword:are you a robot",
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
                "text-keyword:press & hold",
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
            // a gate phrase whose page is a plain refusal
            (
                "title-keyword:access denied",
                200,
                None,
                Some(CLASS_BLOCKED_BY_SITE),
            ),
            (
                "text-keyword:enable javascript and cookies to continue",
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
            // consent wall + empty-after-deadline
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
            // interstitials and unknown future reasons fail closed
            (
                "interstitial:continue shopping",
                200,
                None,
                Some(CLASS_BLOCKED_BY_SITE),
            ),
            ("some-future-reason", 200, None, Some(CLASS_BLOCKED_BY_SITE)),
            // no reason at all = no class
            ("", 200, None, None),
            ("   ", 200, None, None),
        ];
        for (reason, status, retry, want) in rows {
            assert_eq!(
                block_class(reason, *status, *retry),
                *want,
                "block_class({reason:?}, {status}, {retry:?})"
            );
            if let Some(want) = want {
                assert!(
                    BLOCK_CLASSES.contains(want),
                    "{want} is not in the documented BLOCK_CLASSES list"
                );
            }
        }
    }

    /// P0-4: placeholder detection is phrase-level and only meaningful for a
    /// short page (the caller applies the length rule).
    #[test]
    fn wka111_placeholder_text_recognises_loading_shells() {
        assert!(placeholder_text("Loading"));
        assert!(placeholder_text("Listing  Loading"));
        assert!(placeholder_text("Just a moment..."));
        assert!(placeholder_text(
            "Please enable JavaScript and cookies to continue"
        ));
        assert!(!placeholder_text("FRESHITEM 72.00"));
        assert!(!placeholder_text("Example Domain"));
        assert!(!placeholder_text(""));
    }

    /// `block_page_text` is capped, folded, and structurally CSS-free.
    #[test]
    fn wka111_block_page_text_is_capped_and_cuts_css() {
        let prose = "You've been blocked by network security. ";
        assert_eq!(block_page_text(prose), prose.trim());
        // A stylesheet body is cut at its first marker, so nothing of the rule
        // text survives even in the diagnostic field.
        let leaked = "blocked <style> body{font-family:'X'}</style> more";
        let out = block_page_text(leaked);
        assert!(
            text_css_marker(&out).is_none(),
            "diagnostic leaked CSS: {out}"
        );
        assert!(out.ends_with("blocked"), "cut at the marker: {out}");
        let at_media = "refused @media print{.z{font-family:Y}}";
        assert!(text_css_marker(&block_page_text(at_media)).is_none());
        // Cap: never more than BLOCK_PAGE_TEXT_CAP chars.
        let long: String = "a".repeat(BLOCK_PAGE_TEXT_CAP * 3);
        assert_eq!(block_page_text(&long).chars().count(), BLOCK_PAGE_TEXT_CAP);
        // Whitespace is folded (the diagnostic is one line).
        assert_eq!(block_page_text("a\n\n  b\tc"), "a b c");
    }

    /// The CSS marker helper is case-insensitive and byte-safe.
    #[test]
    fn wka111_text_css_marker_is_case_insensitive() {
        assert_eq!(text_css_marker("nothing here"), None);
        assert_eq!(text_css_marker("x { color: red }"), Some("{"));
        assert_eq!(text_css_marker("@MEDIA print"), Some("@media"));
        assert_eq!(text_css_marker("FONT-FAMILY: X"), Some("font-family"));
        // Non-ASCII text must not break the byte-offset search.
        assert_eq!(text_css_marker("blödé — blocked"), None);
    }

    /// KYVELIX-WKA111 drift guard: `testkit::scrape::block_class` is the
    /// harness copy of this mapping. Both implementations must agree over the
    /// whole reason vocabulary, so a gate can never disagree with the CLI.
    #[test]
    fn wka111_block_class_does_not_drift_from_testkit() {
        let statuses = [0u16, 200, 302, 403, 429, 451, 500, 503];
        let retries = [None, Some(0u64), Some(120u64)];
        let mut reasons: Vec<String> = Vec::new();
        for r in [
            "",
            "waf:cloudflare-challenge",
            "waf:datadome",
            "waf:px",
            "waf:akamai",
            "waf:aws-waf",
            "waf:imperva",
            "waf:alibaba-x5sec",
            "http-status-403",
            "http-status-429",
            "http-status-451",
            "http-status-500",
            "http-status-503",
            "captcha-dom",
            "challenge-dom",
            "consent-only:we value your privacy",
            "interstitial:continue shopping",
            "some-future-reason",
        ] {
            reasons.push(r.to_string());
        }
        for kw in TITLE_KEYWORDS.iter().chain(TEXT_KEYWORDS.iter()) {
            reasons.push(format!("title-keyword:{kw}"));
            reasons.push(format!("text-keyword:{kw}"));
        }
        // The harness vocabularies too: a keyword added there but missing here
        // (or classified differently) must fail this test.
        for kw in testkit::scrape::BLOCK_TITLE_KEYWORDS
            .iter()
            .chain(testkit::scrape::BLOCK_TEXT_KEYWORDS.iter())
        {
            reasons.push(format!("title-keyword:{kw}"));
            reasons.push(format!("text-keyword:{kw}"));
        }
        for kw in testkit::scrape::CONSENT_KEYWORDS.iter() {
            reasons.push(format!("consent-only:{kw}"));
        }
        for kw in testkit::scrape::INTERSTITIAL_KEYWORDS.iter() {
            reasons.push(format!("interstitial:{kw}"));
        }
        for reason in &reasons {
            for status in statuses {
                for retry in retries {
                    let ours = block_class(reason, status, retry);
                    let theirs = testkit::scrape::block_class(reason, status, retry);
                    assert_eq!(
                        ours, theirs,
                        "block_class drift on {reason:?} status={status} retry={retry:?}"
                    );
                }
            }
        }
        // And the vocabulary lists themselves must not drift.
        let mut ours = BLOCK_CLASSES.to_vec();
        let mut theirs = testkit::scrape::BLOCK_CLASSES.to_vec();
        ours.sort_unstable();
        theirs.sort_unstable();
        assert_eq!(ours, theirs, "the block-class vocabulary drifted");
    }

    /// The published text of a blocked page must carry no CSS on the tier-0
    /// native extraction path, with `include_attrs` on (the stylesheet lives
    /// in attrs/nodes, never in `text`).
    #[test]
    fn wka111_native_extraction_never_puts_css_in_text() {
        let html = "<!doctype html><html><head><title>Access denied</title>\
<style>body{font-family:'SecretHeadFont',sans-serif;margin:0}\
@media screen and (max-width:600px){.x{display:none}}</style></head><body>\
<style>@media print{.z{font-family:'SecretBodyFont'}}</style>\
<h1>You've been blocked</h1>\
<p style=\"font-family:'InlineFace';color:#123456\">Your request was blocked \
by our network security policy.</p>\
<div class=\"y\" style=\"margin:4px\">Reference code: 18.abcdef</div>\
</body></html>";
        let out = cdp::native_fastpath::extract_html_json(
            html,
            &json!({ "include_attrs": true, "include_text": true }),
        )
        .expect("native extraction");
        let text = out.get("text").and_then(Value::as_str).unwrap_or("");
        assert!(!text.is_empty(), "the prose must still be extracted: {out}");
        assert!(
            text_css_marker(text).is_none(),
            "native extraction leaked CSS into `text`: {text}"
        );
        assert!(text.contains("You've been blocked"), "{text}");
        assert!(text.contains("Reference code"), "{text}");
        // `include_attrs` was on: the style attributes are reported as attrs.
        let styles = out
            .get("attrs")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter(|x| x.get("name").and_then(Value::as_str) == Some("style"))
                    .count()
            })
            .unwrap_or(0);
        assert_eq!(
            styles, 2,
            "include_attrs must report both style attrs: {out}"
        );
        // And the same document through the block diagnostic stays CSS-free.
        assert!(text_css_marker(&block_page_text(text)).is_none());
    }

    /// KYVELIX-WKA43: the vendor name wins over the refusal status, so a
    /// Cloudflare/Akamai 403 is attributable instead of a bare `http-status-403`.
    #[test]
    fn vendor_reason_beats_the_refusal_status() {
        let f = Facts {
            status: 403,
            text_len: 120,
            links: 0,
            sample: "enable javascript and cookies to continue".to_string(),
            ..Facts::default()
        };
        assert_eq!(
            classify(Some(&f), "Just a moment...", "", f.status),
            (true, Some("waf:cloudflare-challenge".to_string()))
        );
        // No vendor evidence → the untouched refusal rule still applies.
        let f = Facts {
            status: 403,
            text_len: 120,
            links: 0,
            sample: "forbidden".to_string(),
            ..Facts::default()
        };
        assert_eq!(
            classify(Some(&f), "", "", f.status),
            (true, Some("http-status-403".to_string()))
        );
    }

    /// KYVELIX-WKA60: a `200` whose body is an empty scripted shell is a named
    /// silent block, while visible wording on a small page is a success.
    #[test]
    fn silent_block_is_the_last_rule_and_spares_visible_wording() {
        let shell = Facts {
            status: 200,
            text_len: 0,
            scripts: 4,
            ..Facts::default()
        };
        assert_eq!(
            classify(Some(&shell), "x5 holding", "", shell.status),
            (true, Some("silent-block:200-empty".to_string()))
        );
        let results = Facts {
            status: 200,
            text_len: 85,
            headings: 1,
            scripts: 1,
            ..Facts::default()
        };
        assert_eq!(
            classify(
                Some(&results),
                "Search",
                "no results found for that query",
                results.status
            ),
            (false, None)
        );
        // A real article never reaches the rule (it is not thin-free of text).
        let article = Facts {
            status: 200,
            text_len: 3_000,
            links: 5,
            headings: 4,
            scripts: 6,
            ..Facts::default()
        };
        assert_eq!(
            classify(Some(&article), "News", "", article.status),
            (false, None)
        );
    }

    #[test]
    fn the_probe_samples_the_waf_and_silent_block_fields() {
        let expr = facts_expr();
        for needle in [
            "headings",
            "scripts",
            "document.cookie",
            "location.href",
            "script[src]",
            "dom_tokens",
            "waf:",
            "x5sec",
        ] {
            assert!(expr.contains(needle), "facts_expr missing {needle}");
        }
        // The extended reply parses with and without the optional `waf` block.
        let with_waf = json!({
            "result": { "value": "{\"title\":\"T\",\"text_len\":0,\"links\":0,\"headings\":0,\"scripts\":4,\"captcha_hits\":0,\"challenge_hits\":0,\"status\":200,\"sample\":\"\",\"waf\":{\"cookies\":\"x5secdata=1; __cf_bm=2\",\"scripts\":\"https://x/punish?x5secdata=1\",\"dom_tokens\":\"nc_1_n1z\",\"url\":\"https://x/_____tmd_____/punish?x5secdata=1\"}}" }
        });
        let f = parse_facts(&with_waf).expect("facts");
        assert_eq!(f.text_len, 0);
        assert_eq!(f.scripts, 4);
        assert_eq!(f.headings, 0);
        assert_eq!(
            f.waf.cookies,
            vec!["x5secdata".to_string(), "__cf_bm".to_string()]
        );
        assert_eq!(f.waf.scripts.len(), 1);
        assert_eq!(f.waf.dom_tokens, vec!["nc_1_n1z".to_string()]);
        assert!(f.waf.url.contains("x5secdata"));
        // An older reply without `waf` still parses.
        let plain = json!({
            "result": { "value": "{\"title\":\"T\",\"text_len\":10,\"links\":1,\"captcha_hits\":0,\"challenge_hits\":0,\"status\":200,\"sample\":\"hi\"}" }
        });
        let f = parse_facts(&plain).expect("facts");
        assert_eq!(f.headings, 0);
        assert_eq!(f.scripts, 0);
        assert!(f.waf.is_empty());
    }
}
