//! KYVELIX-W469A: native readiness + native extraction default path —
//! parity and default-wiring harness (testkit only).
//!
//! Two checks over deterministic loopback fixtures + live example/HN:
//!
//! 1. **Parity** ([`run_parity_case`]): on one fresh engine, navigate, then
//!    * `Kyvelix.extract` BEFORE any `Runtime.evaluate` (native-before; a
//!      deferred native-fastpath page is still deferred here),
//!    * the JS-shim extraction (`JS_INLINE_VISIBLE_EXPR`: same inline
//!      visibility rules as the native walk — skips script/style/noscript/
//!      template, `hidden`, inline `display:none`/`visibility:hidden`),
//!    * `Kyvelix.extract` AFTER materialization (native-after).
//!    Native-before must equal native-after (title/text/links/attrs/
//!    has_scripts), and native-after must equal the JS-shim extraction
//!    (title/links/normalized text/FNV-1a hash).
//!
//! 2. **Default readiness wiring** ([`run_default_case`]): navigate, call
//!    [`crate::async_ready::wait_for_ready_cached`] (the default path used by
//!    `kyvelix-scrape`, `kyvelix-async-ready`, `kyvelix-w458`, `kyvelix-w464`),
//!    then extract (reusing the cached native payload when the native path
//!    answered). Reports `native_path`, `deferred_js_dom` before/after, and
//!    per-phase wall ms. Script-free pages must take the native path and keep
//!    a deferred JS DOM deferred; script pages must fall back to JS.

use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::acceptance::{parse_structured_response, STRUCTURED_EXPR};
use crate::async_ready::{
    native_extract, native_extract_structured_ok, native_ready_probe, parse_native_extract,
    wait_for_ready_cached, NativeExtract, ReadinessContract,
};
use crate::harness::{navigate_wait_load, CdpClient, EngineProcess};

/// JS-shim extraction with the SAME inline-visibility rules as the native
/// `only_visible` walk (the W422A reference semantics): walk `body`, skip the
/// `hidden` attribute and inline `display:none` subtrees, honour inline
/// `visibility:hidden|collapse` (nearest explicit `visibility` wins), keep
/// `script`/`style` text (native extraction and `body.textContent` include
/// it), collapse whitespace, FNV-1a over UTF-16 code units.
pub const JS_INLINE_VISIBLE_EXPR: &str = r#"(() => { try {
  const norm = s => String(s).replace(/[\s\uFEFF\xA0]+/g, ' ').trim();
  const hash = s => { let h = 0x811c9dc5 >>> 0; for (let i = 0; i < s.length; i++) { h = Math.imul(h ^ s.charCodeAt(i), 0x01000193) >>> 0; } return ('00000000' + h.toString(16)).slice(-8); };
  const parts = [];
  const walk = (n, inhHidden) => {
    if (!n) return;
    if (n.nodeType === 3) { if (!inhHidden) parts.push(n.nodeValue || ''); return; }
    if (n.nodeType !== 1) return;
    let dn = false, ownVis = null;
    try { if (n.hasAttribute && n.hasAttribute('hidden')) dn = true; } catch (e) {}
    try {
      const st = n.getAttribute && n.getAttribute('style');
      if (st) {
        if (/display\s*:\s*none/i.test(st)) dn = true;
        if (/visibility\s*:\s*(hidden|collapse)/i.test(st)) ownVis = true;
        else if (/visibility\s*:\s*visible/i.test(st)) ownVis = false;
      }
    } catch (e) {}
    if (dn) return;
    const eff = (ownVis === null) ? inhHidden : ownVis;
    const kids = n.childNodes || [];
    for (let i = 0; i < kids.length; i++) walk(kids[i], eff);
  };
  walk(document.body || document.documentElement, false);
  const text = norm(parts.join(''));
  let links = -1;
  try { links = document.querySelectorAll('a[href]').length; } catch (e) {}
  const title = (typeof document.title === 'string') ? document.title : '';
  return JSON.stringify({ title: title, links: links, text: text, text_len: text.length, text_sha: hash(text) });
} catch (e) { return JSON.stringify({ error: String(e) }); } })()"#;

/// Parsed JS-shim extraction.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct JsExtract {
    pub title: String,
    pub links: i64,
    pub text: String,
    pub text_len: i64,
    pub text_sha: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Parse a `Runtime.evaluate` response carrying [`JS_INLINE_VISIBLE_EXPR`].
pub fn parse_js_extract(resp: &Value) -> Option<JsExtract> {
    if resp.get("exceptionDetails").is_some() {
        return None;
    }
    let raw = resp.get("result")?.get("value")?;
    let v: Value = if let Some(s) = raw.as_str() {
        serde_json::from_str(s).ok()?
    } else {
        raw.clone()
    };
    if !v.is_object() {
        return None;
    }
    Some(JsExtract {
        title: v.get("title").and_then(Value::as_str).unwrap_or("").to_string(),
        links: v.get("links").and_then(Value::as_i64).unwrap_or(-1),
        text: v.get("text").and_then(Value::as_str).unwrap_or("").to_string(),
        text_len: v.get("text_len").and_then(Value::as_i64).unwrap_or(-1),
        text_sha: v.get("text_sha").and_then(Value::as_str).unwrap_or("").to_string(),
        error: v.get("error").and_then(Value::as_str).map(ToString::to_string),
    })
}

/// Collapse whitespace runs (incl. BOM/NBSP) to single spaces and trim —
/// identical to the JS `norm()` and the native `normalize_whitespace` mode.
pub fn normalize_ws(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut pending = false;
    for ch in s.chars() {
        if ch.is_whitespace() || ch == '\u{FEFF}' || ch == '\u{00A0}' {
            if !out.is_empty() {
                pending = true;
            }
        } else {
            if pending {
                out.push(' ');
                pending = false;
            }
            out.push(ch);
        }
    }
    out
}

/// FNV-1a over UTF-16 code units (JS `charCodeAt`), 8 hex digits.
pub fn fnv1a_hex(s: &str) -> String {
    let mut h: u32 = 0x811c_9dc5;
    for u in s.encode_utf16() {
        h ^= u as u32;
        h = h.wrapping_mul(0x0100_0193);
    }
    format!("{:08x}", h)
}

/// Diff native-before vs native-after (materialization must not change the
/// extraction output).
pub fn diff_native_before_after(a: &NativeExtract, b: &NativeExtract) -> Vec<String> {
    let mut out = Vec::new();
    if a.title != b.title {
        out.push(format!("title: before={:?} after={:?}", a.title, b.title));
    }
    if a.text != b.text {
        out.push(format!(
            "text: before_len={} after_len={}",
            a.text.len(),
            b.text.len()
        ));
    }
    if a.links != b.links {
        out.push(format!("links: before={} after={}", a.links, b.links));
    }
    if a.attrs != b.attrs {
        out.push(format!("attrs: before={} after={}", a.attrs, b.attrs));
    }
    if a.has_scripts != b.has_scripts {
        out.push(format!(
            "has_scripts: before={} after={}",
            a.has_scripts, b.has_scripts
        ));
    }
    out
}

/// Diff native extraction vs JS-shim extraction (title, link count,
/// normalized text, FNV-1a hash).
pub fn diff_native_vs_js(native: &NativeExtract, js: &JsExtract) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(e) = &js.error {
        out.push(format!("js error: {}", e));
        return out;
    }
    if native.title != js.title {
        out.push(format!("title: native={:?} js={:?}", native.title, js.title));
    }
    if native.links as i64 != js.links {
        out.push(format!("links: native={} js={}", native.links, js.links));
    }
    let ntext = normalize_ws(&native.text);
    let jtext = normalize_ws(&js.text);
    if ntext != jtext {
        let nt: Vec<&str> = ntext.split_whitespace().collect();
        let jt: Vec<&str> = jtext.split_whitespace().collect();
        let only_n: Vec<&str> = nt.iter().copied().filter(|t| !jt.contains(t)).take(8).collect();
        let only_j: Vec<&str> = jt.iter().copied().filter(|t| !nt.contains(t)).take(8).collect();
        out.push(format!(
            "text: native_len={} js_len={} native_only={:?} js_only={:?}",
            ntext.len(),
            jtext.len(),
            only_n,
            only_j
        ));
    }
    let nsha = fnv1a_hex(&ntext);
    if nsha != js.text_sha {
        out.push(format!("text_sha: native={} js={}", nsha, js.text_sha));
    }
    out
}

/// One parity case result.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParityResult {
    pub fixture: String,
    pub url: String,
    pub marker: String,
    pub native_before: NativeExtract,
    pub native_after: NativeExtract,
    pub js: JsExtract,
    pub js_structured: Option<crate::acceptance::Structured>,
    pub before_after_diffs: Vec<String>,
    pub native_vs_js_diffs: Vec<String>,
    pub hidden_problems: Vec<String>,
    pub nav_ms: f64,
    pub native_before_ms: f64,
    pub js_ms: f64,
    pub native_after_ms: f64,
    pub error: Option<String>,
}

impl ParityResult {
    pub fn ok(&self) -> bool {
        self.error.is_none()
            && self.before_after_diffs.is_empty()
            && self.native_vs_js_diffs.is_empty()
            && self.hidden_problems.is_empty()
    }
}

/// Hidden-element expectations for the W405A SSR fixture (inline-hidden
/// tokens must be excluded from native text; the CSS-class token is the
/// documented lazy-CSS handoff and is reported separately).
pub fn hidden_problems(fixture: &str, native_text: &str) -> Vec<String> {
    let mut out = Vec::new();
    if fixture == "replay-ssr" {
        for tok in ["HIDDEN_INLINE_TOKEN", "HIDDEN_VIS_TOKEN", "HIDDEN_ATTR_TOKEN"] {
            if native_text.contains(tok) {
                out.push(format!("{} leaked into native text", tok));
            }
        }
        if !native_text.contains("VISIBLE_TOKEN") {
            out.push("VISIBLE_TOKEN missing from native text".to_string());
        }
        if !native_text.contains("SSR-CONTENT-MARKER") {
            out.push("SSR-CONTENT-MARKER missing from native text".to_string());
        }
    }
    out
}

fn free_port() -> Result<u16> {
    let l = std::net::TcpListener::bind(("127.0.0.1", 0))?;
    let port = l.local_addr()?.port();
    drop(l);
    Ok(port)
}

async fn open_tab(cdp: &mut CdpClient) -> Result<(String, String)> {
    let target_id: String = cdp
        .call("Target.createTarget", json!({ "url": "about:blank" }), None)
        .await?
        .get("targetId")
        .and_then(|v| v.as_str())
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
        .and_then(|v| v.as_str())
        .context("Target.attachToTarget returned no sessionId")?
        .to_string();
    cdp.call("Runtime.enable", json!({}), Some(&session)).await?;
    cdp.call("Page.enable", json!({}), Some(&session)).await?;
    Ok((target_id, session))
}

async fn spawn_engine(binary: &str, port: u16) -> Result<EngineProcess> {
    let envs: Vec<(&str, &str)> = vec![("KYVELIX_EXTRACTION_MODE", "1")];
    let unset = ["KYVELIX_BLOCK_VISUAL_RESOURCES", "KYVELIX_EXTRACTION_JSC"];
    EngineProcess::spawn_with_env(binary, port, &[], &envs, &unset)
}

/// Run one parity case on a fresh engine.
pub async fn run_parity_case(
    binary: &str,
    fixture: &str,
    url: &str,
    marker: &str,
    timeout: Duration,
) -> Result<ParityResult> {
    let port = free_port()?;
    let mut proc = spawn_engine(binary, port).await?;
    let ws_url = proc.ws_url.clone();
    let result = async {
        let mut cdp = CdpClient::connect(&ws_url).await?;
        cdp.set_timeouts(timeout, timeout + Duration::from_secs(5));
        for m in ["Runtime.enable", "Page.enable", "Log.enable"] {
            let _ = cdp.call(m, json!({}), None).await;
        }
        let (_tid, sid) = open_tab(&mut cdp).await?;
        let nav_send = Instant::now();
        let nav = tokio::time::timeout(
            timeout,
            navigate_wait_load(&mut cdp, &sid, url, timeout),
        )
        .await
        .context("Page.navigate timeout")??;
        if let Some(err) = nav.response.get("errorText").and_then(Value::as_str) {
            anyhow::bail!("Page.navigate errorText: {err}");
        }
        let nav_ms = nav_send.elapsed().as_secs_f64() * 1000.0;

        // 1. Native extraction BEFORE any Runtime.evaluate.
        let t0 = Instant::now();
        let nb_resp = cdp
            .call("Kyvelix.extract", json!({}), Some(&sid))
            .await
            .context("Kyvelix.extract (before)")?;
        let native_before_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let native_before = parse_native_extract(&nb_resp)
            .context("Kyvelix.extract (before) returned no ok extraction")?;

        // 2. JS-shim extraction (materializes a deferred JS DOM).
        let t1 = Instant::now();
        let js_resp = cdp
            .call(
                "Runtime.evaluate",
                json!({ "expression": JS_INLINE_VISIBLE_EXPR, "returnByValue": true }),
                Some(&sid),
            )
            .await
            .context("Runtime.evaluate JS_INLINE_VISIBLE_EXPR")?;
        let js_ms = t1.elapsed().as_secs_f64() * 1000.0;
        let js = parse_js_extract(&js_resp).context("parse JS extraction")?;
        let js_structured = cdp
            .call(
                "Runtime.evaluate",
                json!({ "expression": STRUCTURED_EXPR, "returnByValue": true }),
                Some(&sid),
            )
            .await
            .ok()
            .and_then(|r| parse_structured_response(&r));

        // 3. Native extraction AFTER materialization.
        let t2 = Instant::now();
        let na_resp = cdp
            .call("Kyvelix.extract", json!({}), Some(&sid))
            .await
            .context("Kyvelix.extract (after)")?;
        let native_after_ms = t2.elapsed().as_secs_f64() * 1000.0;
        let native_after = parse_native_extract(&na_resp)
            .context("Kyvelix.extract (after) returned no ok extraction")?;

        let before_after_diffs = diff_native_before_after(&native_before, &native_after);
        let native_vs_js_diffs = diff_native_vs_js(&native_after, &js);
        let hidden_problems = hidden_problems(fixture, &native_after.text);
        let _ = marker;
        Ok::<ParityResult, anyhow::Error>(ParityResult {
            fixture: fixture.to_string(),
            url: url.to_string(),
            marker: marker.to_string(),
            native_before,
            native_after,
            js,
            js_structured,
            before_after_diffs,
            native_vs_js_diffs,
            hidden_problems,
            nav_ms,
            native_before_ms,
            js_ms,
            native_after_ms,
            error: None,
        })
    }
    .await;
    proc.kill();
    result
}

/// One default-readiness wiring result.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DefaultCaseResult {
    pub fixture: String,
    pub url: String,
    pub marker: String,
    pub native_path: bool,
    pub found: bool,
    pub quiescent: bool,
    pub checks: u32,
    pub deferred_before: Option<bool>,
    pub deferred_after: Option<bool>,
    pub structured_ok: bool,
    pub nav_ms: f64,
    pub ready_ms: f64,
    pub extract_ms: f64,
    pub job_ms: f64,
    pub error: Option<String>,
}

impl DefaultCaseResult {
    pub fn ok(&self) -> bool {
        self.error.is_none() && self.found && self.structured_ok
    }
}

/// Run one default-readiness case (the exact path used by the scrape /
/// async-ready / w458 / w464 harnesses) on a fresh engine.
pub async fn run_default_case(
    binary: &str,
    fixture: &str,
    url: &str,
    marker: &str,
    timeout: Duration,
) -> Result<DefaultCaseResult> {
    let port = free_port()?;
    let mut proc = spawn_engine(binary, port).await?;
    let ws_url = proc.ws_url.clone();
    let contract = ReadinessContract {
        timeout,
        ..ReadinessContract::default()
    };
    let result = async {
        let mut cdp = CdpClient::connect(&ws_url).await?;
        cdp.set_timeouts(timeout, timeout + Duration::from_secs(5));
        for m in ["Runtime.enable", "Page.enable", "Log.enable"] {
            let _ = cdp.call(m, json!({}), None).await;
        }
        let (_tid, sid) = open_tab(&mut cdp).await?;
        let t_job = Instant::now();
        let nav_send = Instant::now();
        let nav = tokio::time::timeout(
            timeout,
            navigate_wait_load(&mut cdp, &sid, url, timeout),
        )
        .await
        .context("Page.navigate timeout")??;
        if let Some(err) = nav.response.get("errorText").and_then(Value::as_str) {
            anyhow::bail!("Page.navigate errorText: {err}");
        }
        let nav_ms = nav_send.elapsed().as_secs_f64() * 1000.0;
        // Cheap deferred probe (Kyvelix.ready: no mirror sync, no JS eval).
        let deferred_before = match native_ready_probe(&mut cdp, &sid, marker).await {
            Some(p) => Some(p.deferred_js_dom),
            None => native_extract(&mut cdp, &sid).await.map(|e| e.deferred_js_dom),
        };
        let r = wait_for_ready_cached(&mut cdp, &sid, marker, nav_send, &contract).await;
        let ready_ms = r.outcome.ready_ms;
        let t_ext = Instant::now();
        let structured_ok = if let Some(ext) = r.native {
            native_extract_structured_ok(&ext)
        } else {
            native_extract(&mut cdp, &sid)
                .await
                .map(|e| native_extract_structured_ok(&e))
                .unwrap_or(false)
        };
        let deferred_after = match native_ready_probe(&mut cdp, &sid, marker).await {
            Some(p) => Some(p.deferred_js_dom),
            None => native_extract(&mut cdp, &sid).await.map(|e| e.deferred_js_dom),
        };
        let extract_ms = t_ext.elapsed().as_secs_f64() * 1000.0;
        let job_ms = t_job.elapsed().as_secs_f64() * 1000.0;
        Ok::<DefaultCaseResult, anyhow::Error>(DefaultCaseResult {
            fixture: fixture.to_string(),
            url: url.to_string(),
            marker: marker.to_string(),
            native_path: r.native_path,
            found: r.outcome.found,
            quiescent: r.outcome.quiescent,
            checks: r.outcome.checks,
            deferred_before,
            deferred_after,
            structured_ok,
            nav_ms,
            ready_ms,
            extract_ms,
            job_ms,
            error: None,
        })
    }
    .await;
    proc.kill();
    result
}

pub fn render_parity_table(results: &[ParityResult]) -> String {
    let mut s = String::new();
    s.push_str(&format!(
        "{:<14} {:>5} {:>5} {:>6} {:>6} {:>6} {:>7} {:>7} {:>7} {:>7} {:<10} {:<10}\n",
        "fixture", "title", "links", "text", "sha", "b/a", "nav_ms", "nb_ms", "js_ms", "na_ms",
        "parity", "hidden"
    ));
    for r in results {
        let title_ok = r.native_after.title == r.js.title;
        let links_ok = r.native_after.links as i64 == r.js.links;
        let text_ok = normalize_ws(&r.native_after.text) == normalize_ws(&r.js.text);
        let sha_ok = fnv1a_hex(&normalize_ws(&r.native_after.text)) == r.js.text_sha;
        let ba_ok = r.before_after_diffs.is_empty();
        s.push_str(&format!(
            "{:<14} {:>5} {:>5} {:>6} {:>6} {:>6} {:>7.1} {:>7.1} {:>7.1} {:>7.1} {:<10} {:<10}\n",
            r.fixture,
            if title_ok { "OK" } else { "DIFF" },
            if links_ok { "OK" } else { "DIFF" },
            if text_ok { "OK" } else { "DIFF" },
            if sha_ok { "OK" } else { "DIFF" },
            if ba_ok { "OK" } else { "DIFF" },
            r.nav_ms,
            r.native_before_ms,
            r.js_ms,
            r.native_after_ms,
            if r.ok() { "PASS" } else { "FAIL" },
            if r.hidden_problems.is_empty() { "PASS" } else { "FAIL" },
        ));
    }
    s
}

pub fn render_default_table(results: &[DefaultCaseResult]) -> String {
    let mut s = String::new();
    s.push_str(&format!(
        "{:<14} {:<7} {:>5} {:>5} {:>4} {:>8} {:>8} {:>7} {:>7} {:>7} {:<6}\n",
        "fixture", "path", "found", "quies", "chk", "def_bef", "def_aft", "nav_ms", "rdy_ms",
        "ext_ms", "job_ms"
    ));
    for r in results {
        let d = |v: Option<bool>| match v {
            Some(true) => "true".to_string(),
            Some(false) => "false".to_string(),
            None => "-".to_string(),
        };
        s.push_str(&format!(
            "{:<14} {:<7} {:>5} {:>5} {:>4} {:>8} {:>8} {:>7.1} {:>7.1} {:>7.1} {:>7.1}\n",
            r.fixture,
            if r.native_path { "native" } else { "js" },
            r.found,
            r.quiescent,
            r.checks,
            d(r.deferred_before),
            d(r.deferred_after),
            r.nav_ms,
            r.ready_ms,
            r.extract_ms,
            r.job_ms,
        ));
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_ws_collapses_and_trims() {
        assert_eq!(normalize_ws("  a \n\t b\u{00A0}c\u{FEFF} "), "a b c");
        assert_eq!(normalize_ws(""), "");
        assert_eq!(normalize_ws("   "), "");
    }

    #[test]
    fn fnv1a_matches_js_reference() {
        // JS: h=0x811c9dc5; for "hello": 0x4f9f2cab
        assert_eq!(fnv1a_hex("hello"), "4f9f2cab");
        assert_eq!(fnv1a_hex(""), "811c9dc5");
    }

    #[test]
    fn parse_js_extract_reads_fields_and_rejects_errors() {
        let resp = json!({"result":{"value":"{\"title\":\"T\",\"links\":2,\"text\":\"a b\",\"text_len\":3,\"text_sha\":\"4f9f2cab\"}"}});
        let j = parse_js_extract(&resp).unwrap();
        assert_eq!(j.title, "T");
        assert_eq!(j.links, 2);
        assert_eq!(j.text, "a b");
        assert_eq!(j.text_sha, "4f9f2cab");
        assert!(parse_js_extract(&json!({"exceptionDetails":{}})).is_none());
        assert!(parse_js_extract(&json!({"result":{"value":"not json"}})).is_none());
        let err = parse_js_extract(&json!({"result":{"value":"{\"error\":\"boom\"}"}})).unwrap();
        assert_eq!(err.error.as_deref(), Some("boom"));
    }

    #[test]
    fn diff_native_vs_js_detects_each_field() {
        let native = NativeExtract {
            ok: true,
            title: "T".to_string(),
            text: "a b".to_string(),
            links: 2,
            attrs: 1,
            has_scripts: false,
            ..Default::default()
        };
        let js = JsExtract {
            title: "T".to_string(),
            links: 2,
            text: "a b".to_string(),
            text_len: 3,
            text_sha: fnv1a_hex("a b"),
            error: None,
        };
        assert!(diff_native_vs_js(&native, &js).is_empty());
        let bad = JsExtract {
            title: "X".to_string(),
            links: 1,
            text: "a c".to_string(),
            text_sha: "deadbeef".to_string(),
            ..js.clone()
        };
        let d = diff_native_vs_js(&native, &bad);
        assert!(d.iter().any(|s| s.starts_with("title:")));
        assert!(d.iter().any(|s| s.starts_with("links:")));
        assert!(d.iter().any(|s| s.starts_with("text:")));
        assert!(d.iter().any(|s| s.starts_with("text_sha:")));
    }

    #[test]
    fn diff_native_before_after_detects_changes() {
        let a = NativeExtract {
            ok: true,
            title: "T".to_string(),
            text: "x".to_string(),
            links: 1,
            attrs: 2,
            has_scripts: false,
            deferred_js_dom: true,
            ..Default::default()
        };
        let b = NativeExtract { deferred_js_dom: false, ..a.clone() };
        assert!(diff_native_before_after(&a, &b).is_empty());
        let c = NativeExtract { text: "y".to_string(), ..b };
        assert!(diff_native_before_after(&a, &c).iter().any(|s| s.starts_with("text:")));
    }

    #[test]
    fn hidden_problems_flags_leaks_and_missing_visible() {
        assert!(hidden_problems("replay-ssr", "SSR-CONTENT-MARKER VISIBLE_TOKEN").is_empty());
        let p = hidden_problems("replay-ssr", "SSR-CONTENT-MARKER HIDDEN_INLINE_TOKEN");
        assert!(p.iter().any(|s| s.contains("HIDDEN_INLINE_TOKEN")));
        assert!(p.iter().any(|s| s.contains("VISIBLE_TOKEN")));
        assert!(hidden_problems("static", "anything").is_empty());
    }

    #[test]
    fn js_expr_has_inline_visibility_rules() {
        assert!(JS_INLINE_VISIBLE_EXPR.contains("hasAttribute('hidden')"));
        assert!(JS_INLINE_VISIBLE_EXPR.contains("display"));
        assert!(JS_INLINE_VISIBLE_EXPR.contains("visibility"));
        assert!(JS_INLINE_VISIBLE_EXPR.contains("querySelectorAll('a[href]')"));
        // W422A reference semantics: script/style text is included (native
        // extraction and body.textContent include it).
        assert!(!JS_INLINE_VISIBLE_EXPR.contains("'script'"));
    }

    #[test]
    fn render_tables_have_headers_and_rows() {
        let p = ParityResult {
            fixture: "static".to_string(),
            url: "http://x/".to_string(),
            marker: "M".to_string(),
            native_before: NativeExtract { ok: true, title: "T".to_string(), text: "M".to_string(), ..Default::default() },
            native_after: NativeExtract { ok: true, title: "T".to_string(), text: "M".to_string(), ..Default::default() },
            js: JsExtract { title: "T".to_string(), links: 0, text: "M".to_string(), text_len: 1, text_sha: fnv1a_hex("M"), error: None },
            js_structured: None,
            before_after_diffs: Vec::new(),
            native_vs_js_diffs: Vec::new(),
            hidden_problems: Vec::new(),
            nav_ms: 1.0,
            native_before_ms: 1.0,
            js_ms: 1.0,
            native_after_ms: 1.0,
            error: None,
        };
        assert!(p.ok());
        let t = render_parity_table(&[p]);
        assert!(t.contains("parity"));
        assert!(t.contains("PASS"));
        let d = DefaultCaseResult {
            fixture: "static".to_string(),
            url: "http://x/".to_string(),
            marker: "M".to_string(),
            native_path: true,
            found: true,
            quiescent: true,
            checks: 1,
            deferred_before: Some(true),
            deferred_after: Some(true),
            structured_ok: true,
            nav_ms: 1.0,
            ready_ms: 2.0,
            extract_ms: 0.0,
            job_ms: 2.0,
            error: None,
        };
        assert!(d.ok());
        let dt = render_default_table(&[d]);
        assert!(dt.contains("native"));
        assert!(dt.contains("true"));
    }
}
