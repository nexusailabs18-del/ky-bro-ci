//! KYVELIX-W453A: async content readiness contract + deterministic fixtures.
//!
//! The W375A extraction predicate (`scrape::extraction_expr_for`) checks
//! `document.title` and `document.body.textContent`. `textContent` includes
//! `<script>` / `<style>` / `<noscript>` / `<template>` source text, so any
//! marker literal that appears in an inline script (SPA templates, JSON
//! payloads, JS strings) makes the predicate true BEFORE the content is
//! rendered — the scraper extracts too early with partial content. Conversely
//! content that only exists in an open shadow root or a same-origin iframe is
//! invisible to `body.textContent`, so the predicate never becomes true and
//! the scrape waits out the full timeout ("hang").
//!
//! This module supplies:
//!
//! * a **visible-text predicate** that walks rendered text nodes, skipping
//!   `script`/`style`/`noscript`/`template`, `hidden` and inline-hidden
//!   elements, and descending into open shadow roots and same-origin iframes;
//! * a **quiescence probe** that reads the engine's own timer/task queues
//!   (`Symbol.for('kyvelix.internal').__kyvelix_timer_queue` /
//!   `__kyvelix_task_queue`) plus a harness-installed MutationObserver
//!   counter — no page-visible function is wrapped, so anti-detection
//!   surfaces are untouched;
//! * [`wait_for_ready`]: predicate true AND no pending one-shot timers /
//!   tasks AND DOM quiet for `quiet_ms` (zero added latency when no mutation
//!   was observed), with a bounded `quiesce_grace_ms` after the predicate
//!   first becomes true so a never-settling fetch cannot hang the scrape;
//! * deterministic fixture HTML for every async pattern (setTimeout(0),
//!   fetch().then, MutationObserver, rAF, 200 ms delayed script, shadow DOM,
//!   iframe, script-source trap, hanging fetch) used by the W453A harness
//!   and unit tests.

use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::harness::CdpClient;

/// Marker used by every deterministic async fixture.
pub const ASYNC_MARKER: &str = "ASYNC-MARKER-42";

/// Default predicate poll interval (first check is immediate).
pub const DEFAULT_POLL: Duration = Duration::from_millis(2);

/// Default overall readiness bound.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

/// Default DOM-quiet window after an observed mutation.
pub const DEFAULT_QUIET_MS: u64 = 20;

/// Default bounded wait after the predicate first becomes true while async
/// work is still pending (a never-settling fetch returns found=true,
/// quiescent=false instead of hanging until the overall timeout).
pub const DEFAULT_QUIESCE_GRACE_MS: u64 = 1000;

/// Readiness contract knobs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReadinessContract {
    pub timeout: Duration,
    pub poll: Duration,
    /// DOM must be mutation-free for this long after the last observed
    /// mutation. Zero mutations observed => immediately quiet (no added
    /// latency on static pages).
    pub quiet_ms: u64,
    /// Maximum wait after the predicate first becomes true while async work
    /// is still pending. After this the result is `found=true,
    /// quiescent=false` (bounded, never a hang).
    pub quiesce_grace_ms: u64,
    pub include_title: bool,
    pub include_shadow: bool,
    pub include_iframes: bool,
}

impl Default for ReadinessContract {
    fn default() -> Self {
        Self {
            timeout: DEFAULT_TIMEOUT,
            poll: DEFAULT_POLL,
            quiet_ms: DEFAULT_QUIET_MS,
            quiesce_grace_ms: DEFAULT_QUIESCE_GRACE_MS,
            include_title: true,
            include_shadow: true,
            include_iframes: true,
        }
    }
}

/// Parsed state of one combined readiness evaluation.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReadinessState {
    pub pred: bool,
    pub pending_timers: u32,
    pub pending_repeat: u32,
    pub tasks: u32,
    pub mutations: u32,
    pub last_mutation_ms: i64,
    pub now_ms: i64,
}

/// Outcome of waiting for the readiness contract.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ReadinessOutcome {
    /// Predicate became true (visible text contains the marker).
    pub found: bool,
    /// Predicate true AND async work drained AND DOM quiet.
    pub quiescent: bool,
    /// Milliseconds from the navigation send to the returned evaluation.
    pub ready_ms: f64,
    /// Milliseconds from the navigation send to the first true predicate.
    pub predicate_ms: f64,
    /// Number of combined evaluations performed.
    pub checks: u32,
    /// Last observed state (for diagnostics).
    pub last: Option<ReadinessState>,
}

/// Pure readiness decision for one observation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadyDecision {
    /// Predicate true and quiescent: return now.
    Ready,
    /// Predicate true but async work pending; keep waiting until grace.
    WaitQuiesce,
    /// Predicate true, grace expired: return found=true, quiescent=false.
    GraceExpired,
    /// Predicate false; keep waiting until timeout.
    WaitPredicate,
    /// Overall timeout expired: return found=false.
    Timeout,
}

/// Decide whether one observation satisfies the contract.
///
/// `elapsed_ms` is time since the navigation send; `since_pred_ms` is time
/// since the predicate first became true (`None` if it has not).
pub fn evaluate_readiness(
    state: &ReadinessState,
    elapsed_ms: f64,
    since_pred_ms: Option<f64>,
    contract: &ReadinessContract,
) -> ReadyDecision {
    if state.pred {
        if is_quiescent(state, contract.quiet_ms) {
            return ReadyDecision::Ready;
        }
        match since_pred_ms {
            Some(s) if s >= contract.quiesce_grace_ms as f64 => ReadyDecision::GraceExpired,
            _ => ReadyDecision::WaitQuiesce,
        }
    } else if elapsed_ms >= contract.timeout.as_secs_f64() * 1000.0 {
        ReadyDecision::Timeout
    } else {
        ReadyDecision::WaitPredicate
    }
}

/// `true` when no one-shot timers/tasks are pending and the DOM has been
/// quiet for `quiet_ms`. Repeating intervals do not block quiescence (they
/// never drain); if they mutate the DOM the mutation quiet window catches it.
pub fn is_quiescent(state: &ReadinessState, quiet_ms: u64) -> bool {
    if state.pending_timers > 0 || state.tasks > 0 {
        return false;
    }
    if state.mutations == 0 {
        return true;
    }
    state.now_ms.saturating_sub(state.last_mutation_ms) >= quiet_ms as i64
}

/// JS helper: walk rendered text nodes, skipping non-rendered containers and
/// hidden elements, descending into open shadow roots and same-origin iframes.
///
/// `pub(crate)` since KYVELIX-W711A: the scrape block/interstitial probe
/// (`crate::scrape::page_facts_expr`) reuses the exact same visible-text walk,
/// so "visible text length" means one thing across the harness.
pub(crate) fn visible_walk_js(include_shadow: bool, include_iframes: bool) -> String {
    format!(
        r#"
  const __kyWalk = (root, parts) => {{
    if (!root) return;
    const kids = root.childNodes || [];
    for (let i = 0; i < kids.length; i++) {{
      const n = kids[i];
      if (n.nodeType === 3) {{ parts.push(n.nodeValue || ''); continue; }}
      if (n.nodeType !== 1) continue;
      const tag = String(n.localName || n.nodeName || '').toLowerCase();
      if (tag === 'script' || tag === 'style' || tag === 'noscript' || tag === 'template') continue;
      try {{ if (n.hasAttribute && n.hasAttribute('hidden')) continue; }} catch (e) {{}}
      try {{
        const st = n.getAttribute && n.getAttribute('style');
        if (st && /display\s*:\s*none|visibility\s*:\s*hidden/i.test(st)) continue;
      }} catch (e) {{}}
      {shadow}
      {iframe}
      __kyWalk(n, parts);
    }}
  }};
"#,
        shadow = if include_shadow {
            "try { if (n.shadowRoot) __kyWalk(n.shadowRoot, parts); } catch (e) {}"
        } else {
            ""
        },
        iframe = if include_iframes {
            "if (tag === 'iframe') { try { const d = n.contentDocument; if (d && d.body) __kyWalk(d.body, parts); } catch (e) {} continue; }"
        } else {
            ""
        },
    )
}

/// The visible-text extraction predicate for a marker string. Never throws.
pub fn visible_text_predicate_expr(marker: &str, contract: &ReadinessContract) -> String {
    let lit = crate::scrape::js_string_literal(marker);
    let walk = visible_walk_js(contract.include_shadow, contract.include_iframes);
    let title_check = if contract.include_title {
        format!("const t = (typeof document.title === 'string') ? document.title : ''; if (t.indexOf({lit}) >= 0) return true;")
    } else {
        String::new()
    };
    format!(
        "(() => {{ try {{ {walk} {title_check} const parts = []; __kyWalk(document.body || document.documentElement, parts); return parts.join('').indexOf({lit}) >= 0; }} catch (e) {{ return false; }} }})()",
        walk = walk,
        title_check = title_check,
        lit = lit,
    )
}

/// JS expression that installs the harness MutationObserver probe (non-
/// invasive: no page-visible function is wrapped). Returns `true`.
pub const INSTALL_MUTATION_PROBE_EXPR: &str = r#"(() => { try {
  const I = globalThis[Symbol.for('kyvelix.internal')] || (globalThis[Symbol.for('kyvelix.internal')] = Object.create(null));
  I.__kyHarnessMut = 0;
  I.__kyHarnessLastMut = 0;
  const start = () => {
    try {
      const root = document.documentElement || document;
      if (!root || typeof MutationObserver !== 'function') return;
      const mo = new MutationObserver((recs) => {
        I.__kyHarnessMut = (I.__kyHarnessMut || 0) + recs.length;
        I.__kyHarnessLastMut = Date.now();
      });
      mo.observe(root, { subtree: true, childList: true, characterData: true, attributes: true });
      I.__kyHarnessMo = mo;
    } catch (e) {}
  };
  if (document.documentElement) start(); else document.addEventListener('DOMContentLoaded', start);
  return true;
} catch (e) { return false; } })()"#;

/// JS expression returning the quiescence state as JSON.
pub fn quiescence_state_expr() -> &'static str {
    r#"(() => { try {
  const I = globalThis[Symbol.for('kyvelix.internal')] || {};
  const q = I.__kyvelix_timer_queue || [];
  let pendingTimers = 0, pendingRepeat = 0;
  for (let i = 0; i < q.length; i++) {
    const t = q[i];
    if (!t || t.cancelled) continue;
    if (t.repeat) { pendingRepeat++; continue; }
    pendingTimers++;
  }
  const tasks = (I.__kyvelix_task_queue || []).length;
  return JSON.stringify({
    pendingTimers: pendingTimers,
    pendingRepeat: pendingRepeat,
    tasks: tasks,
    mutations: I.__kyHarnessMut || 0,
    lastMutation: I.__kyHarnessLastMut || 0,
    now: Date.now()
  });
} catch (e) { return JSON.stringify({ error: String(e) }); } })()"#
}

/// Combined readiness expression: visible-text predicate + quiescence state
/// in ONE `Runtime.evaluate` round trip.
pub fn combined_readiness_expr(marker: &str, contract: &ReadinessContract) -> String {
    let lit = crate::scrape::js_string_literal(marker);
    let title_check = if contract.include_title {
        format!("const t = (typeof document.title === 'string') ? document.title : ''; if (t.indexOf({lit}) >= 0) pred = true;")
    } else {
        String::new()
    };
    format!(
        r#"(() => {{ try {{
  const __kyWalk = (root, parts) => {{
    if (!root) return;
    const kids = root.childNodes || [];
    for (let i = 0; i < kids.length; i++) {{
      const n = kids[i];
      if (n.nodeType === 3) {{ parts.push(n.nodeValue || ''); continue; }}
      if (n.nodeType !== 1) continue;
      const tag = String(n.localName || n.nodeName || '').toLowerCase();
      if (tag === 'script' || tag === 'style' || tag === 'noscript' || tag === 'template') continue;
      try {{ if (n.hasAttribute && n.hasAttribute('hidden')) continue; }} catch (e) {{}}
      try {{
        const st = n.getAttribute && n.getAttribute('style');
        if (st && /display\s*:\s*none|visibility\s*:\s*hidden/i.test(st)) continue;
      }} catch (e) {{}}
      {shadow}
      {iframe}
      __kyWalk(n, parts);
    }}
  }};
  let pred = false;
  {title_check}
  if (!pred) {{
    const parts = [];
    __kyWalk(document.body || document.documentElement, parts);
    pred = parts.join('').indexOf({lit}) >= 0;
  }}
  const I = globalThis[Symbol.for('kyvelix.internal')] || {{}};
  const q = I.__kyvelix_timer_queue || [];
  let pendingTimers = 0, pendingRepeat = 0;
  for (let i = 0; i < q.length; i++) {{
    const t = q[i];
    if (!t || t.cancelled) continue;
    if (t.repeat) {{ pendingRepeat++; continue; }}
    pendingTimers++;
  }}
  const tasks = (I.__kyvelix_task_queue || []).length;
  return JSON.stringify({{
    pred: pred,
    pendingTimers: pendingTimers,
    pendingRepeat: pendingRepeat,
    tasks: tasks,
    mutations: I.__kyHarnessMut || 0,
    lastMutation: I.__kyHarnessLastMut || 0,
    now: Date.now()
  }});
}} catch (e) {{ return JSON.stringify({{ error: String(e) }}); }} }})()"#,
        shadow = if contract.include_shadow {
            "try { if (n.shadowRoot) __kyWalk(n.shadowRoot, parts); } catch (e) {}"
        } else {
            ""
        },
        iframe = if contract.include_iframes {
            "if (tag === 'iframe') { try { const d = n.contentDocument; if (d && d.body) __kyWalk(d.body, parts); } catch (e) {} continue; }"
        } else {
            ""
        },
        title_check = title_check,
        lit = lit,
    )
}

/// KYVELIX-W464A: combined readiness expression that also installs the
/// non-invasive MutationObserver probe on its first evaluation (guarded by
/// `__kyHarnessMo` so later checks do not reset the counter). This removes the
/// separate probe-install `Runtime.evaluate` round trip per job (measured
/// 15-70 ms/job on the W464A fixtures) while preserving the same probe
/// semantics: installed immediately before the first predicate/quiescence
/// check, no page-visible function wrapped.
pub fn combined_readiness_with_probe_expr(marker: &str, contract: &ReadinessContract) -> String {
    let base = combined_readiness_expr(marker, contract);
    let probe = r#"
  try {
    const __kyI = globalThis[Symbol.for('kyvelix.internal')] || (globalThis[Symbol.for('kyvelix.internal')] = Object.create(null));
    __kyI.__kyHarnessMut = 0;
    __kyI.__kyHarnessLastMut = 0;
    const __kyStart = () => {
      try {
        const root = document.documentElement || document;
        if (!root || typeof MutationObserver !== 'function') return;
        const mo = new MutationObserver((recs) => {
          __kyI.__kyHarnessMut = (__kyI.__kyHarnessMut || 0) + recs.length;
          __kyI.__kyHarnessLastMut = Date.now();
        });
        mo.observe(root, { subtree: true, childList: true, characterData: true, attributes: true });
        __kyI.__kyHarnessMo = mo;
      } catch (e) {}
    };
    if (document.documentElement) __kyStart(); else document.addEventListener('DOMContentLoaded', __kyStart);
  } catch (e) {}
"#;
    // Inject right after the outer `try {` of the combined IIFE.
    if let Some(pos) = base.find("try {") {
        let at = pos + "try {".len();
        let mut out = String::with_capacity(base.len() + probe.len());
        out.push_str(&base[..at]);
        out.push_str(probe);
        out.push_str(&base[at..]);
        out
    } else {
        base
    }
}

/// Parse a `Runtime.evaluate` response carrying the combined readiness JSON.
pub fn parse_readiness_state(resp: &Value) -> Option<ReadinessState> {
    if resp.get("exceptionDetails").is_some() {
        return None;
    }
    let raw = resp.get("result")?.get("value")?;
    let text = raw.as_str()?;
    let v: Value = serde_json::from_str(text).ok()?;
    if v.get("error").is_some() {
        return None;
    }
    Some(ReadinessState {
        pred: v.get("pred").and_then(Value::as_bool).unwrap_or(false),
        pending_timers: v.get("pendingTimers").and_then(Value::as_u64).unwrap_or(0) as u32,
        pending_repeat: v.get("pendingRepeat").and_then(Value::as_u64).unwrap_or(0) as u32,
        tasks: v.get("tasks").and_then(Value::as_u64).unwrap_or(0) as u32,
        mutations: v.get("mutations").and_then(Value::as_u64).unwrap_or(0) as u32,
        last_mutation_ms: v.get("lastMutation").and_then(Value::as_i64).unwrap_or(0),
        now_ms: v.get("now").and_then(Value::as_i64).unwrap_or(0),
    })
}

/// Wait for the readiness contract: visible-text predicate true AND async
/// work drained AND DOM quiet, bounded by `timeout` and `quiesce_grace_ms`.
///
/// KYVELIX-W469A: this is the **default** readiness path. It first tries the
/// native fast path ([`try_native_ready_extract`]): for script-free pages
/// (including deferred native-fastpath documents) the engine answers from the
/// Rust DOM arena via `Kyvelix.extract` with NO `Runtime.evaluate`, so a
/// deferred JS DOM is never materialized. Script pages, missing markers and
/// non-Kyvelix targets (Chrome) fall back to the W453A JS contract
/// ([`wait_for_ready_js`]) unchanged.
pub async fn wait_for_ready(
    cdp: &mut CdpClient,
    session: &str,
    marker: &str,
    nav_send: Instant,
    contract: &ReadinessContract,
) -> ReadinessOutcome {
    wait_for_ready_cached(cdp, session, marker, nav_send, contract)
        .await
        .outcome
}

/// KYVELIX-W469A: default readiness that also returns the native extraction
/// payload when the native fast path answered, so callers can reuse it for
/// extraction without a second `Kyvelix.extract` round trip.
pub struct ReadyWithNative {
    pub outcome: ReadinessOutcome,
    /// Present only when the native fast path satisfied readiness (script-free
    /// page, marker found in native title/text). The DOM cannot mutate after
    /// this (no scripts), so the payload is safe to reuse for extraction.
    pub native: Option<NativeExtract>,
    pub native_path: bool,
}

pub async fn wait_for_ready_cached(
    cdp: &mut CdpClient,
    session: &str,
    marker: &str,
    nav_send: Instant,
    contract: &ReadinessContract,
) -> ReadyWithNative {
    if let Some(nr) = try_native_ready_extract(cdp, session, marker, nav_send).await {
        return ReadyWithNative {
            outcome: nr.outcome,
            native: Some(nr.extract),
            native_path: true,
        };
    }
    let outcome = wait_for_ready_js(cdp, session, marker, nav_send, contract).await;
    ReadyWithNative {
        outcome,
        native: None,
        native_path: false,
    }
}

/// The W453A JS readiness contract (visible-text predicate + quiescence).
/// Used directly by callers that explicitly want the JS path (Chrome, or
/// `--no-native-ready`), and as the fallback of [`wait_for_ready`].
pub async fn wait_for_ready_js(
    cdp: &mut CdpClient,
    session: &str,
    marker: &str,
    nav_send: Instant,
    contract: &ReadinessContract,
) -> ReadinessOutcome {
    // Install the non-invasive mutation probe once (after navigation; the
    // caller invokes this after Page.navigate returns). W464A measured that
    // this first Runtime.evaluate also drains the engine's pending task queue
    // (tasks=1 -> 0) and materializes a deferred native-fastpath JS DOM, so
    // merging it into the combined check does not remove an evaluation: the
    // first combined check would still see tasks=1 and need a second check.
    let _ = cdp
        .call(
            "Runtime.evaluate",
            json!({ "expression": INSTALL_MUTATION_PROBE_EXPR, "returnByValue": true }),
            Some(session),
        )
        .await;
    let expr = combined_readiness_expr(marker, contract);
    let deadline = Instant::now() + contract.timeout;
    let mut checks: u32 = 0;
    let mut last: Option<ReadinessState> = None;
    let mut first_pred_ms: Option<f64> = None;
    loop {
        checks = checks.saturating_add(1);
        let elapsed_ms = nav_send.elapsed().as_secs_f64() * 1000.0;
        if let Ok(resp) = cdp
            .call(
                "Runtime.evaluate",
                json!({ "expression": expr, "returnByValue": true }),
                Some(session),
            )
            .await
        {
            if let Some(state) = parse_readiness_state(&resp) {
                last = Some(state);
                if state.pred && first_pred_ms.is_none() {
                    first_pred_ms = Some(elapsed_ms);
                }
                let since_pred = first_pred_ms.map(|t| elapsed_ms - t);
                match evaluate_readiness(&state, elapsed_ms, since_pred, contract) {
                    ReadyDecision::Ready => {
                        return ReadinessOutcome {
                            found: true,
                            quiescent: true,
                            ready_ms: elapsed_ms,
                            predicate_ms: first_pred_ms.unwrap_or(elapsed_ms),
                            checks,
                            last,
                        };
                    }
                    ReadyDecision::GraceExpired => {
                        return ReadinessOutcome {
                            found: true,
                            quiescent: false,
                            ready_ms: elapsed_ms,
                            predicate_ms: first_pred_ms.unwrap_or(elapsed_ms),
                            checks,
                            last,
                        };
                    }
                    ReadyDecision::Timeout => {
                        return ReadinessOutcome {
                            found: false,
                            quiescent: false,
                            ready_ms: elapsed_ms,
                            predicate_ms: 0.0,
                            checks,
                            last,
                        };
                    }
                    ReadyDecision::WaitQuiesce | ReadyDecision::WaitPredicate => {}
                }
            }
        }
        let now = Instant::now();
        if now >= deadline {
            let elapsed_ms = nav_send.elapsed().as_secs_f64() * 1000.0;
            let found = last.map(|s| s.pred).unwrap_or(false);
            return ReadinessOutcome {
                found,
                quiescent: false,
                ready_ms: elapsed_ms,
                predicate_ms: first_pred_ms.unwrap_or(0.0),
                checks,
                last,
            };
        }
        let remaining = deadline.saturating_duration_since(now);
        tokio::time::sleep(contract.poll.min(remaining)).await;
    }
}

/// KYVELIX-W469A: parsed `Kyvelix.extract` reply (native extraction).
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct NativeExtract {
    pub ok: bool,
    pub title: String,
    pub text: String,
    pub links: usize,
    pub attrs: usize,
    pub has_scripts: bool,
    pub deferred_js_dom: bool,
    pub css_visibility_unresolved: bool,
    pub raw: Value,
}

/// Parse a `Kyvelix.extract` response. `None` when the reply is not a
/// successful extraction (`ok != true`), e.g. a CDP error object.
pub fn parse_native_extract(resp: &Value) -> Option<NativeExtract> {
    if resp.get("ok").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    Some(NativeExtract {
        ok: true,
        title: resp
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        text: resp
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        links: resp
            .get("links")
            .and_then(Value::as_array)
            .map(|a| a.len())
            .unwrap_or(0),
        attrs: resp
            .get("attrs")
            .and_then(Value::as_array)
            .map(|a| a.len())
            .unwrap_or(0),
        has_scripts: resp
            .get("has_scripts")
            .and_then(Value::as_bool)
            .unwrap_or(true),
        deferred_js_dom: resp
            .get("deferred_js_dom")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        css_visibility_unresolved: resp
            .get("css_visibility_unresolved")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        raw: resp.clone(),
    })
}

/// KYVELIX-W469A: native extraction via `Kyvelix.extract` (no JS DOM shim).
/// Returns `None` on non-Kyvelix targets (Chrome) or CDP errors.
pub async fn native_extract(cdp: &mut CdpClient, session: &str) -> Option<NativeExtract> {
    let resp = cdp
        .call("Kyvelix.extract", json!({}), Some(session))
        .await
        .ok()?;
    parse_native_extract(&resp)
}

/// KYVELIX-W468A/W469A: parsed `Kyvelix.ready` native readiness probe reply.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct NativeReadyProbe {
    pub ok: bool,
    pub native: bool,
    pub ready: bool,
    pub has_scripts: bool,
    pub deferred_js_dom: bool,
    pub title: String,
    pub text: String,
    pub found: bool,
    pub css_visibility_unresolved: bool,
}

/// Parse a `Kyvelix.ready` response.
pub fn parse_native_ready(resp: &Value) -> Option<NativeReadyProbe> {
    if resp.get("ok").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    Some(NativeReadyProbe {
        ok: true,
        native: resp.get("native").and_then(Value::as_bool).unwrap_or(false),
        ready: resp.get("ready").and_then(Value::as_bool).unwrap_or(false),
        has_scripts: resp.get("has_scripts").and_then(Value::as_bool).unwrap_or(true),
        deferred_js_dom: resp
            .get("deferred_js_dom")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        title: resp.get("title").and_then(Value::as_str).unwrap_or("").to_string(),
        text: resp.get("text").and_then(Value::as_str).unwrap_or("").to_string(),
        found: resp.get("found").and_then(Value::as_bool).unwrap_or(false),
        css_visibility_unresolved: resp
            .get("css_visibility_unresolved")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    })
}

/// KYVELIX-W469A: call the W468A `Kyvelix.ready` native readiness probe
/// (no JS eval, no deferred JS DOM materialization, no mirror sync).
pub async fn native_ready_probe(
    cdp: &mut CdpClient,
    session: &str,
    marker: &str,
) -> Option<NativeReadyProbe> {
    let resp = cdp
        .call("Kyvelix.ready", json!({ "marker": marker }), Some(session))
        .await
        .ok()?;
    parse_native_ready(&resp)
}

/// KYVELIX-W469A: pure native-readiness decision — script-free document and
/// the marker present in the native title or visible text.
pub fn native_extract_satisfies(ext: &NativeExtract, marker: &str) -> bool {
    !ext.has_scripts && (ext.title.contains(marker) || ext.text.contains(marker))
}

/// KYVELIX-W469A: pure native-extraction "structured ok" check (mirrors the
/// JS `Structured::ready()` requirement: non-empty title and text).
pub fn native_extract_structured_ok(ext: &NativeExtract) -> bool {
    ext.ok && !ext.title.is_empty() && !ext.text.is_empty()
}

/// KYVELIX-W469A: native readiness + cached native extraction.
pub struct NativeReady {
    pub outcome: ReadinessOutcome,
    pub extract: NativeExtract,
}

/// KYVELIX-W464A/W469A: native fast-path readiness for script-free documents.
///
/// Calls the engine's `Kyvelix.extract` CDP method (W431A) and, when the
/// document has no scripts and the marker is present in the native
/// title/text, returns ready immediately WITHOUT any `Runtime.evaluate`.
/// This avoids materializing a deferred native-fastpath JS DOM (W464A
/// measured readiness `Runtime.evaluate` materializing static20 nf=1 on
/// 20/20 jobs, turning a 42 ms native job into ~485 ms). Returns `None` for
/// script pages, missing markers, or non-Kyvelix targets (Chrome), so the
/// caller falls back to the normal JS readiness contract.
pub async fn try_native_ready_extract(
    cdp: &mut CdpClient,
    session: &str,
    marker: &str,
    nav_send: Instant,
) -> Option<NativeReady> {
    // Prefer the W468A `Kyvelix.ready` probe: it answers from the Rust arena
    // without materializing a deferred JS DOM AND without syncing the JS DOM
    // mirror, so script pages fall back to the JS contract cheaply.
    if let Some(probe) = native_ready_probe(cdp, session, marker).await {
        if !probe.ready || !probe.found {
            return None;
        }
        // Script-free + marker found: fetch the full native extraction
        // (cached for deferred targets; cheap arena extract otherwise).
        let ext = native_extract(cdp, session).await?;
        if !native_extract_satisfies(&ext, marker) {
            return None;
        }
        let elapsed_ms = nav_send.elapsed().as_secs_f64() * 1000.0;
        return Some(NativeReady {
            outcome: ReadinessOutcome {
                found: true,
                quiescent: true,
                ready_ms: elapsed_ms,
                predicate_ms: elapsed_ms,
                checks: 1,
                last: None,
            },
            extract: ext,
        });
    }
    // Older engine without `Kyvelix.ready`: fall back to the W464A
    // `Kyvelix.extract` probe.
    let ext = native_extract(cdp, session).await?;
    if !native_extract_satisfies(&ext, marker) {
        return None;
    }
    let elapsed_ms = nav_send.elapsed().as_secs_f64() * 1000.0;
    Some(NativeReady {
        outcome: ReadinessOutcome {
            found: true,
            quiescent: true,
            ready_ms: elapsed_ms,
            predicate_ms: elapsed_ms,
            checks: 1,
            last: None,
        },
        extract: ext,
    })
}

/// Back-compat wrapper: native readiness outcome only.
pub async fn try_native_ready(
    cdp: &mut CdpClient,
    session: &str,
    marker: &str,
    nav_send: Instant,
) -> Option<ReadinessOutcome> {
    try_native_ready_extract(cdp, session, marker, nav_send)
        .await
        .map(|nr| nr.outcome)
}

// ===========================================================================
// Deterministic async fixtures
// ===========================================================================

/// One deterministic async fixture: name, HTML, and whether the marker is
/// expected to be visible in rendered text (false for the hanging fetch).
#[derive(Debug, Clone, Copy)]
pub struct AsyncFixture {
    pub name: &'static str,
    pub html: &'static str,
    pub expect_found: bool,
    pub expect_quiescent: bool,
}

/// All deterministic fixtures. The marker is split in script source
/// (`'ASYNC-'+'MARKER-42'`) except in the two trap fixtures, which
/// deliberately embed the literal marker in script source / title.
pub const ASYNC_FIXTURES: &[AsyncFixture] = &[
    AsyncFixture {
        name: "static",
        html: "<!doctype html><html><head><title>t</title></head><body><div id=out>ASYNC-MARKER-42</div></body></html>",
        expect_found: true,
        expect_quiescent: true,
    },
    AsyncFixture {
        name: "settimeout0",
        html: "<!doctype html><html><body><div id=out>loading</div><script>var M='ASYNC-'+'MARKER-42';setTimeout(function(){document.getElementById('out').textContent=M;},0);</script></body></html>",
        expect_found: true,
        expect_quiescent: true,
    },
    AsyncFixture {
        name: "fetch_then",
        html: "<!doctype html><html><body><div id=out>loading</div><script>fetch('/data.txt').then(function(r){return r.text();}).then(function(t){document.getElementById('out').textContent=t;});</script></body></html>",
        expect_found: true,
        expect_quiescent: true,
    },
    AsyncFixture {
        name: "mutation",
        html: "<!doctype html><html><body><div id=out>loading</div><script>var M='ASYNC-'+'MARKER-42';var o=new MutationObserver(function(){if(document.getElementById('out').textContent==='trigger'){document.getElementById('out').textContent=M;}});o.observe(document.getElementById('out'),{childList:true,characterData:true,subtree:true});setTimeout(function(){document.getElementById('out').textContent='trigger';},0);</script></body></html>",
        expect_found: true,
        expect_quiescent: true,
    },
    AsyncFixture {
        name: "raf",
        html: "<!doctype html><html><body><div id=out>loading</div><script>var M='ASYNC-'+'MARKER-42';requestAnimationFrame(function(){document.getElementById('out').textContent=M;});</script></body></html>",
        expect_found: true,
        expect_quiescent: true,
    },
    AsyncFixture {
        name: "delayed200",
        html: "<!doctype html><html><body><div id=out>loading</div><script>var M='ASYNC-'+'MARKER-42';setTimeout(function(){document.getElementById('out').textContent=M;},200);</script></body></html>",
        expect_found: true,
        expect_quiescent: true,
    },
    AsyncFixture {
        name: "script200",
        html: "<!doctype html><html><body><div id=out>loading</div><script src='/slow.js'></script></body></html>",
        expect_found: true,
        expect_quiescent: true,
    },
    AsyncFixture {
        name: "async_script200",
        html: "<!doctype html><html><body><div id=out>loading</div><script async src='/slow.js'></script></body></html>",
        expect_found: true,
        expect_quiescent: true,
    },
    AsyncFixture {
        name: "trap_script_source",
        html: "<!doctype html><html><body><div id=out>loading</div><script>var M='ASYNC-MARKER-42';setTimeout(function(){document.getElementById('out').textContent=M;},200);</script></body></html>",
        expect_found: true,
        expect_quiescent: true,
    },
    AsyncFixture {
        name: "trap_title",
        html: "<!doctype html><html><head><title>ASYNC-MARKER-42</title></head><body><div id=out>loading</div><script>var M='ASYNC-'+'MARKER-42';setTimeout(function(){document.getElementById('out').textContent=M;},200);</script></body></html>",
        expect_found: true,
        expect_quiescent: true,
    },
    AsyncFixture {
        name: "shadow",
        html: "<!doctype html><html><body><div id=host></div><script>var M='ASYNC-'+'MARKER-42';var r=document.getElementById('host').attachShadow({mode:'open'});r.innerHTML='<div>'+M+'</div>';</script></body></html>",
        expect_found: true,
        expect_quiescent: true,
    },
    AsyncFixture {
        name: "iframe",
        html: "<!doctype html><html><body><iframe src='/frame.html'></iframe></body></html>",
        expect_found: true,
        expect_quiescent: true,
    },
    AsyncFixture {
        name: "microtask",
        html: "<!doctype html><html><body><div id=out>loading</div><script>var M='ASYNC-'+'MARKER-42';Promise.resolve().then(function(){document.getElementById('out').textContent=M;});</script></body></html>",
        expect_found: true,
        expect_quiescent: true,
    },
    AsyncFixture {
        name: "nested_timers",
        html: "<!doctype html><html><body><div id=out>loading</div><script>var M='ASYNC-'+'MARKER-42';setTimeout(function(){setTimeout(function(){setTimeout(function(){document.getElementById('out').textContent=M;},0);},0);},0);</script></body></html>",
        expect_found: true,
        expect_quiescent: true,
    },
    AsyncFixture {
        name: "interval",
        html: "<!doctype html><html><body><div id=out>loading</div><script>var M='ASYNC-'+'MARKER-42';var n=0;var h=setInterval(function(){if(++n>=3){clearInterval(h);document.getElementById('out').textContent=M;}},0);</script></body></html>",
        expect_found: true,
        expect_quiescent: true,
    },
    AsyncFixture {
        name: "fetch_slow",
        html: "<!doctype html><html><body><div id=out>loading</div><script>fetch('/slowdata.txt').then(function(r){return r.text();}).then(function(t){document.getElementById('out').textContent=t;});</script></body></html>",
        expect_found: true,
        expect_quiescent: true,
    },
    AsyncFixture {
        name: "fetch_hang",
        html: "<!doctype html><html><body><div id=out>loading</div><script>var M='ASYNC-'+'MARKER-42';fetch('/hang').then(function(r){return r.text();}).then(function(t){document.getElementById('out').textContent=M;});</script></body></html>",
        expect_found: false,
        expect_quiescent: false,
    },
];

/// Look up a deterministic fixture by name.
pub fn fixture_by_name(name: &str) -> Option<&'static AsyncFixture> {
    ASYNC_FIXTURES.iter().find(|f| f.name == name)
}

/// The external slow script body served at `/slow.js` (200 ms delay).
pub const SLOW_SCRIPT_JS: &str =
    "document.getElementById('out').textContent='ASYNC-'+'MARKER-42';";

/// The iframe document served at `/frame.html`.
pub const FRAME_HTML: &str =
    "<!doctype html><html><body><div>ASYNC-MARKER-42</div></body></html>";

// ===========================================================================
// Tests
// ===========================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn visible_predicate_excludes_script_style_noscript_template() {
        let c = ReadinessContract::default();
        let e = visible_text_predicate_expr("MARK", &c);
        assert!(e.contains("'script'"));
        assert!(e.contains("'style'"));
        assert!(e.contains("'noscript'"));
        assert!(e.contains("'template'"));
        assert!(e.contains("shadowRoot"));
        assert!(e.contains("contentDocument"));
        assert!(e.contains("document.title"));
    }

    #[test]
    fn visible_predicate_can_disable_title_shadow_iframes() {
        let c = ReadinessContract {
            include_title: false,
            include_shadow: false,
            include_iframes: false,
            ..ReadinessContract::default()
        };
        let e = visible_text_predicate_expr("MARK", &c);
        assert!(!e.contains("document.title"));
        assert!(!e.contains("shadowRoot"));
        assert!(!e.contains("contentDocument"));
    }

    #[test]
    fn combined_expr_carries_predicate_and_quiescence_fields() {
        let c = ReadinessContract::default();
        let e = combined_readiness_expr("A'B", &c);
        assert!(e.contains("A\\'B"));
        assert!(e.contains("pendingTimers"));
        assert!(e.contains("pendingRepeat"));
        assert!(e.contains("__kyvelix_timer_queue"));
        assert!(e.contains("__kyvelix_task_queue"));
        assert!(e.contains("__kyHarnessMut"));
        assert!(e.contains("pred: pred"));
    }

    #[test]
    fn parse_readiness_state_reads_all_fields() {
        let resp = json!({"result":{"type":"string","value":
            "{\"pred\":true,\"pendingTimers\":2,\"pendingRepeat\":1,\"tasks\":3,\"mutations\":4,\"lastMutation\":1000,\"now\":1050}"}});
        let s = parse_readiness_state(&resp).unwrap();
        assert!(s.pred);
        assert_eq!(s.pending_timers, 2);
        assert_eq!(s.pending_repeat, 1);
        assert_eq!(s.tasks, 3);
        assert_eq!(s.mutations, 4);
        assert_eq!(s.last_mutation_ms, 1000);
        assert_eq!(s.now_ms, 1050);
    }

    #[test]
    fn parse_readiness_state_rejects_errors_and_garbage() {
        assert!(parse_readiness_state(&json!({"exceptionDetails":{}})).is_none());
        assert!(parse_readiness_state(&json!({"result":{"value":"not json"}})).is_none());
        assert!(parse_readiness_state(&json!({"result":{"value":"{\"error\":\"x\"}"}})).is_none());
        assert!(parse_readiness_state(&json!({})).is_none());
    }

    #[test]
    fn quiescence_requires_no_timers_tasks_and_quiet_dom() {
        let base = ReadinessState { pred: true, now_ms: 1000, ..Default::default() };
        assert!(is_quiescent(&base, 20));
        // No mutations observed => immediately quiet (static page, zero tax).
        assert!(is_quiescent(&ReadinessState { mutations: 0, ..base }, 20));
        // Pending one-shot timer blocks.
        assert!(!is_quiescent(&ReadinessState { pending_timers: 1, ..base }, 20));
        // Pending task blocks.
        assert!(!is_quiescent(&ReadinessState { tasks: 1, ..base }, 20));
        // Repeating interval alone does not block.
        assert!(is_quiescent(&ReadinessState { pending_repeat: 5, ..base }, 20));
        // Recent mutation blocks until quiet_ms elapses.
        let recent = ReadinessState { mutations: 1, last_mutation_ms: 990, now_ms: 1000, ..base };
        assert!(!is_quiescent(&recent, 20));
        let old = ReadinessState { mutations: 1, last_mutation_ms: 900, now_ms: 1000, ..base };
        assert!(is_quiescent(&old, 20));
    }

    #[test]
    fn decision_ready_wait_grace_timeout() {
        let c = ReadinessContract { timeout: Duration::from_millis(500), quiesce_grace_ms: 100, ..Default::default() };
        let ready = ReadinessState { pred: true, ..Default::default() };
        assert_eq!(evaluate_readiness(&ready, 10.0, Some(0.0), &c), ReadyDecision::Ready);
        let pending = ReadinessState { pred: true, pending_timers: 1, ..Default::default() };
        assert_eq!(evaluate_readiness(&pending, 50.0, Some(50.0), &c), ReadyDecision::WaitQuiesce);
        assert_eq!(evaluate_readiness(&pending, 150.0, Some(150.0), &c), ReadyDecision::GraceExpired);
        let not_yet = ReadinessState { pred: false, ..Default::default() };
        assert_eq!(evaluate_readiness(&not_yet, 100.0, None, &c), ReadyDecision::WaitPredicate);
        assert_eq!(evaluate_readiness(&not_yet, 500.0, None, &c), ReadyDecision::Timeout);
    }

    #[test]
    fn fixtures_cover_every_async_pattern_and_split_marker() {
        let names: Vec<&str> = ASYNC_FIXTURES.iter().map(|f| f.name).collect();
        for want in [
            "static", "settimeout0", "fetch_then", "mutation", "raf", "delayed200",
            "script200", "async_script200", "trap_script_source", "trap_title",
            "shadow", "iframe", "microtask", "nested_timers", "interval",
            "fetch_slow", "fetch_hang",
        ] {
            assert!(names.contains(&want), "missing fixture {}", want);
        }
        // Every non-trap fixture must not embed the literal marker in script
        // source (so the old textContent predicate cannot false-positive).
        for f in ASYNC_FIXTURES {
            if f.name == "trap_script_source" || f.name == "trap_title" || f.name == "static" {
                continue;
            }
            if f.name == "iframe" {
                continue;
            }
            assert!(
                !f.html.contains("'ASYNC-MARKER-42'"),
                "fixture {} embeds literal marker in script source",
                f.name
            );
        }
        assert!(fixture_by_name("delayed200").is_some());
        assert!(fixture_by_name("nope").is_none());
        assert!(SLOW_SCRIPT_JS.contains("'ASYNC-'+'MARKER-42'"));
        assert!(FRAME_HTML.contains(ASYNC_MARKER));
    }

    #[test]
    fn w464_merged_probe_expr_is_valid_and_contains_probe() {
        let c = ReadinessContract::default();
        let e = combined_readiness_with_probe_expr("MARK", &c);
        assert!(e.contains("__kyHarnessMo"));
        assert!(e.contains("__kyWalk"));
        let _ = std::fs::write("/tmp/opencode/w464a-expr.js", &e);
    }

    #[test]
    fn w469_parse_native_extract_reads_fields_and_rejects_errors() {
        let resp = json!({
            "ok": true, "title": "T", "text": "hello MARK", "links": [{"href":"/a"},{"href":"/b"}],
            "attrs": [{"name":"id"}], "has_scripts": false, "deferred_js_dom": true,
            "css_visibility_unresolved": false
        });
        let e = parse_native_extract(&resp).unwrap();
        assert!(e.ok);
        assert_eq!(e.title, "T");
        assert_eq!(e.text, "hello MARK");
        assert_eq!(e.links, 2);
        assert_eq!(e.attrs, 1);
        assert!(!e.has_scripts);
        assert!(e.deferred_js_dom);
        assert!(!e.css_visibility_unresolved);
        assert!(parse_native_extract(&json!({"ok": false})).is_none());
        assert!(parse_native_extract(&json!({"error": {"code": -32601}})).is_none());
        assert!(parse_native_extract(&json!({})).is_none());
    }

    #[test]
    fn w469_parse_native_ready_probe_reads_fields() {
        let resp = json!({
            "ok": true, "native": true, "ready": true, "has_scripts": false,
            "deferred_js_dom": true, "title": "T", "text": "body MARK",
            "found": true, "css_visibility_unresolved": false
        });
        let p = parse_native_ready(&resp).unwrap();
        assert!(p.ok && p.native && p.ready && p.found && !p.has_scripts);
        assert!(p.deferred_js_dom);
        assert_eq!(p.title, "T");
        assert_eq!(p.text, "body MARK");
        // Script page: native:false, ready:false, has_scripts:true.
        let s = parse_native_ready(&json!({
            "ok": true, "native": false, "ready": false, "has_scripts": true,
            "deferred_js_dom": false, "title": "", "text": "", "found": false,
            "css_visibility_unresolved": false
        }))
        .unwrap();
        assert!(!s.ready && s.has_scripts && !s.native);
        assert!(parse_native_ready(&json!({"ok": false})).is_none());
        assert!(parse_native_ready(&json!({"error": {"code": -32601}})).is_none());
    }

    #[test]
    fn w469_native_ready_decision_requires_script_free_and_marker() {
        let base = NativeExtract {
            ok: true,
            title: "T".to_string(),
            text: "body MARK".to_string(),
            has_scripts: false,
            ..Default::default()
        };
        assert!(native_extract_satisfies(&base, "MARK"));
        assert!(native_extract_satisfies(
            &NativeExtract { text: "body".to_string(), title: "MARK title".to_string(), ..base.clone() },
            "MARK"
        ));
        assert!(!native_extract_satisfies(&base, "OTHER"));
        // Script pages always fall back to the JS contract.
        assert!(!native_extract_satisfies(
            &NativeExtract { has_scripts: true, ..base.clone() },
            "MARK"
        ));
        assert!(native_extract_structured_ok(&base));
        assert!(!native_extract_structured_ok(
            &NativeExtract { title: String::new(), ..base.clone() }
        ));
        assert!(!native_extract_structured_ok(
            &NativeExtract { text: String::new(), ..base }
        ));
    }

    #[test]
    fn default_contract_is_bounded_and_zero_tax_on_static() {
        let c = ReadinessContract::default();
        assert_eq!(c.timeout, Duration::from_secs(30));
        assert_eq!(c.poll, Duration::from_millis(2));
        assert_eq!(c.quiet_ms, 20);
        assert_eq!(c.quiesce_grace_ms, 1000);
        assert!(c.include_title && c.include_shadow && c.include_iframes);
        // Static page: predicate true, no timers/tasks/mutations => Ready at
        // the very first observation (no quiet sleep).
        let s = ReadinessState { pred: true, ..Default::default() };
        assert_eq!(evaluate_readiness(&s, 1.0, Some(1.0), &c), ReadyDecision::Ready);
    }
}
