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
];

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
    pub headings: usize,
    pub scripts: usize,
    pub captcha_hits: usize,
    pub challenge_hits: usize,
    pub status: u16,
    pub sample: String,
}

/// One probe expression: raw body length (a cheap lower bound), link /
/// heading / script counts, captcha/challenge selectors, the navigation
/// response status and a folded 2,000-char text sample.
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
  try { captcha = document.querySelectorAll('[id*=captcha],[class*=captcha],iframe[src*=recaptcha],iframe[src*=hcaptcha],iframe[src*=turnstile]').length; } catch (e) {}
  try { challenge = document.querySelectorAll('#challenge-form,#challenge-running,#challenge-body-text,[id*=px-captcha],[class*=px-captcha],script[src*=challenge],script[src*=captcha]').length; } catch (e) {}
  let status = 0;
  try {
    const nav = (typeof performance !== 'undefined' && performance.getEntriesByType)
      ? (performance.getEntriesByType('navigation') || [])[0] : null;
    if (nav && nav.responseStatus) status = nav.responseStatus | 0;
  } catch (e) {}
  return JSON.stringify({ title: title, text_len: raw.length, links: links,
    headings: headings, scripts: scripts, captcha_hits: captcha,
    challenge_hits: challenge, status: status,
    sample: fold(raw).slice(0, 2000).toLowerCase() });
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
    })
}

/// Classify a capture. `facts` is `None` for a tier-0 skip (no probe ran).
/// Returns `(blocked, reason)`.
pub fn classify(facts: Option<&Facts>, title: &str, text: &str) -> (bool, Option<String>) {
    let status = facts.map(|f| f.status).unwrap_or(0);
    if BLOCK_STATUSES.contains(&status) {
        return (true, Some(format!("http-status-{status}")));
    }
    let text_len = facts
        .map(|f| f.text_len)
        .unwrap_or_else(|| text.chars().count());
    let links = facts.map(|f| f.links).unwrap_or(0);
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
    let sample = match facts {
        Some(f) if !f.sample.is_empty() => f.sample.clone(),
        _ => fold(text).to_lowercase().chars().take(2000).collect(),
    };
    for kw in TEXT_KEYWORDS {
        if sample.contains(kw) {
            return (true, Some(format!("text-keyword:{kw}")));
        }
    }
    (false, None)
}

fn fold(s: &str) -> String {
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
            classify(Some(&f), "", "long real page"),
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
            classify(Some(&thick), "Just a moment...", "captcha"),
            (false, None)
        );
        let thin = Facts {
            status: 200,
            text_len: 900,
            links: 1,
            ..Facts::default()
        };
        assert_eq!(
            classify(Some(&thin), "Just a moment...", ""),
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
            classify(Some(&f), "", ""),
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
            classify(Some(&f), "", ""),
            (true, Some("challenge-dom".to_string()))
        );
    }

    #[test]
    fn tier0_pages_without_facts_are_never_blocked() {
        let long = "real server-rendered text ".repeat(100);
        assert_eq!(classify(None, "Example Domain", &long), (false, None));
    }

    #[test]
    fn parse_facts_reads_the_json_string_reply() {
        let resp = json!({
            "result": {
                "type": "string",
                "value": "{\"title\":\"T\",\"text_len\":123,\"links\":4,\"headings\":2,\"scripts\":1,\"captcha_hits\":0,\"challenge_hits\":0,\"status\":200,\"sample\":\"hello\"}"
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
}
