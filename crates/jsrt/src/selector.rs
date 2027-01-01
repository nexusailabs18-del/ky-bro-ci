//! Backend selector for per-context JS engine selection (§5.0.1).
//!
//! Selects the appropriate JS backend (QuickJS, V8, Node, Bun, AOT) based on:
//! - Persona profile
//! - URL hints (WASM-heavy sites, Node API usage)
//! - User config (force_backend flag, `--backend-map` origin patterns)
//! - Runtime fallback history (per-origin stickiness)
//!
//! KYVELIX-W72A: per-origin/per-URL selection is exposed through
//! [`BackendSelector::for_url`] / [`BackendSelector::select_for_url`], which
//! the CDP dispatch layer calls at target creation / navigation (the hook
//! site lives in `crates/cdp/src/dispatch.rs`). The process-wide selector is
//! also installed as a global ([`BackendSelector::install_global`] /
//! [`BackendSelector::global`]) so the dispatch hook needs no signature
//! changes to reach it.
//!
//! KYVELIX-W251A (finalize): the decision order is
//! `force_backend` → `--backend-map` → sticky per-origin record → WASM-heavy
//! origins → Node-API origins → Bun-API origins → code detectors
//! (`*_with_code` entry points only) → the build default
//! ([`BackendSelector::default_backend`]). The *automatic*
//! overrides (origin hint lists, code detectors) are availability-gated
//! (`hint_backend`): they only win when the target backend is compiled in
//! AND initialized, so e.g. a WASM-heavy origin on a build without
//! `backend-v8` stays on the default (one warning per kind) instead of producing
//! a decision the process cannot honour. `force_backend` is deliberately NOT
//! gated — it is explicit user intent, so the decision records it and
//! `engine_for` hands out a safe engine.
//!
//! KYVELIX-W281A: the documented `speed` vs `memory` workload preset
//! ([`WorkloadProfile`]) sits between the backend map and the sticky
//! record: `force_backend` → `--backend-map` → **workload profile** →
//! sticky per-origin record → origin hint lists → code detectors →
//! the build default. `speed` routes to JSC (the speed backend),
//! `memory`/`scale` routes to QuickJS (the memory/scale backend). Setting
//! no profile — the default — changes nothing.
//!
//! KYVELIX-W295A (user directive 2026-12-11): **JavaScriptCore is the
//! DEFAULT engine.** The build default is JSC whenever the `backend-jsc`
//! feature is compiled in and the linked system library passed its smoke
//! evaluation ([`BackendSelector::default_backend`]); QuickJS — always
//! built — is the fallback, reachable explicitly with
//! `--js-backend quickjs` (or a `quickjs` backend-map rule) and
//! automatically whenever JSC is not compiled in / not working.
//!
//! KYVELIX-W408A (user directive): **extraction/scraping mode defaults to
//! QuickJS eager bytecode.** When `KYVELIX_EXTRACTION_MODE` is truthy
//! (same test as the CDP extraction lifecycle: non-empty, not `0`/`false`)
//! the *plain default* decision (no `force_backend`, no `--backend-map`,
//! no workload profile, no origin/code hint) lands on QuickJS instead of
//! JSC. This follows the W394A measurement (QuickJS eager 14.3 MB/tab vs
//! JSC 22.2 MB/tab). JSC remains opt-in inside extraction mode via
//! `--js-backend jsc` (`force_backend`), a `jsc` backend-map rule, the
//! `speed` workload profile, or `KYVELIX_EXTRACTION_JSC=1`. The build
//! default ([`BackendSelector::default_backend`]) is unchanged, so
//! measurement harnesses that pin `--js-backend jsc` and all non-extraction
//! runs keep JSC.
//!
//! KYVELIX-W728A (auto engine for JS-heavy pages): the extraction-mode
//! QuickJS default is leanest on *light/static* pages (W713A/W726A:
//! 6.34 MB/tab, 24 ms boot) but the interpreter runs 24–32× behind JSC on
//! JS-heavy SPA/SSR pages (react.dev 4,249 ms vs 3,090 ms, usa.gov
//! 23,303 ms vs 7,417 ms — W726A). The selector therefore accepts
//! [`SelectionHints`] (HTML weight measured from the fetched document) and
//! routes a *heavy* document to JSC. Both engines remain: QuickJS is the
//! default for light pages, scale/soak and the always-built fallback; JSC is
//! the speed backend the hint selects. The rule is availability-gated like
//! every other automatic override (a build without `backend-jsc` stays on
//! QuickJS with one warning) and never touches fingerprint identity — the
//! persona/TLS/UA document is engine-independent (see the hook spec below).
//!
//! Precedence for the hint-aware entry points (first match wins):
//! `force_backend` (explicit `--js-backend`) → `--backend-map` → workload
//! profile → WASM origin / Node / Bun origin hints → code detectors →
//! **heavy-JS hints → JSC** → default/ExtractionMode. Sticky *fallback*
//! records are still honoured; ordinary stickiness is skipped on the hint
//! path so a later heavy document on a previously-light origin can still
//! escalate (script weight is per-document, not per-origin).
//!
//! ## CDP hook spec (KYVELIX-W728A — implement in `crates/cdp`, not here)
//!
//! The hints must be computed from the *fetched document*, so the hint-aware
//! selection cannot run in `prepare_navigation` (that runs before the body is
//! in hand). Instead:
//!
//! 1. `commit_navigation` (`crates/cdp/src/dispatch.rs`) receives the decoded
//!    document `html: &str`. At its very top (after `let _ = loader_id;`,
//!    **before** `spawn_preconnect_for_document` and before the world block
//!    that reads `js_runtimes`), scan `html` once for script weight:
//!    `script_count` / `script_bytes` / `inline_js_bytes` / `has_module`
//!    (`<script type="module">`) / `is_spa_shell` (e.g. a root `<div id>`
//!    with near-empty visible text and one or more bundles).
//! 2. Ask the selector with the hint-aware API:
//!    `BackendSelector::global().select_for_url_with_hints(final_url, &hints)`.
//! 3. Apply the decision exactly like `select_backend_for_navigation` does:
//!    record the override / remove it, and if the *active* engine for the
//!    target differs (`Arc::ptr_eq`), retire the live world (remove from
//!    `js_runtimes`, defer the runtime drop off the request path) so the next
//!    `get_or_create_js_runtime` rebuilds on the hinted engine. `commit_navigation`
//!    holds no world lock at that point, so retirement is safe; the world is
//!    re-created lazily at the first `Runtime.evaluate` / deferred-script lane.
//! 4. Identity: pass only the *engine* through — never derive persona, UA,
//!    TLS or header templates from the engine decision (constraint #3). Log
//!    the pair `engine + persona key` so a trace can prove the fingerprint
//!    stayed profile-consistent across an engine switch (W722A showed
//!    `date.subtype` is the only cross-engine surface difference).
//!
//! This crate owns the decision model only; wiring it into dispatch is a
//! follow-up cdp wave (see the W728A report).
//!
//! ## KYVELIX-WKA110 — the budget/engine choice for pages that *do* run JS
//!
//! W728A's weight rule was calibrated before the tier-0 extractor existed, so
//! it fires on pages that will skip page JS anyway. Measured on the pin's
//! workload (18 documents, 16 measurable — `wka110-report.md` §1): **6 of the
//! 7 JSC selections on the 13-site benchmark set were waste** (usa.gov,
//! bbc.com/news, react.dev, go.dev, vercel.com, nextjs.org all skipped page
//! JS); the single true positive was github.com, the only escalated page where
//! JSC is measurably faster (371 ms vs QJS 521 ms, W730A).
//!
//! Escalation is not predicted by script weight — it is predicted by the
//! *tier-0 sufficiency gate*. Two cheap selection-time mirrors of that gate
//! (both pure document scans, no DOM, no engine) replace the weight rule as
//! the *demotion* test:
//!
//! * **payload demotion** — the document carries an SSR/hydration payload the
//!   extractor reads as text (`__NEXT_DATA__`, `self.__next_f`, `__NUXT__`,
//!   `__INITIAL_STATE__`, `ytInitialData`, JSON-LD) ⇒ the gate's
//!   `sufficient:payload` arm fires ⇒ do not pay JSC. App-state JSON blobs are
//!   deliberately not markers (github/discourse carry them and still escalate).
//! * **text demotion** — the served HTML already has `>= 200` visible-text
//!   bytes **and** `ratio >= 0.015` ([`PageProfile::text_ratio_per_mille`]),
//!   the gate's own numbers ⇒ tier-0 will likely suffice ⇒ do not pay JSC.
//!
//! and one **boost** for the false-negative shape the weight rule misses: a
//! *thin* document (fails both gate mirrors) whose **executable** script
//! bytes (1p + 3p, see below) are `>= 64 KiB` — thin HTML + a big bundle is
//! the shape that escalates and then burns the deadline (theguardian: 18 k
//! tier-0 chars discarded, `text-thin:ratio`).
//!
//! The weight rule ([`HeavyJsThresholds::is_heavy`]) is unchanged, so every
//! pre-WKA110 caller and test keeps its exact meaning; the new layer is
//! [`HeavyJsModel`] + [`PageProfile`], reachable through the
//! `*_with_profile` entry points. Passing [`PageProfile::unknown`] reproduces
//! the W728A decision bit-for-bit (no profile ⇒ no demotion, no boost).
//!
//! Each decision also carries a [`BudgetPolicy`] — the nav deadline / plateau
//! floor / script budget for the chosen path, derived from the same verdict
//! (escalation-likely ⇒ 90 s, thin-heavy ⇒ 45 s, skip-likely ⇒ 0). Data
//! behind the 90 s: theguardian cut at 1,566 chars under the 20 s default vs
//! 2,043 at 90 s (+30.5 %, `docs/site-policy.md` §4.2). The selector only
//! *publishes* the policy; the cdp owner applies it (see the WKA110 report §4
//! for the one-line wiring).
//!
//! ## KYVELIX-WKA119 — ownership is not workload
//!
//! WKA118 measured two defects in the WKA110 layer, both about the 1p/3p
//! split rather than about the rule that consumes it:
//!
//! 1. **Party classification was an exact-host test**, so an operator's own
//!    asset CDN looked third-party (`github.githubassets.com` scored
//!    `1p0K/3p170K` — github appeared to ship *no* first-party JS).
//!    [`script_party`] now compares **registrable domains** (eTLD+1, with a
//!    small multi-label suffix table), accepts same-host/relative/`data:`/
//!    `blob:` URLs, and additionally accepts known same-org asset CDNs
//!    ([`SAME_ORG_CDN_SUFFIXES`]: `githubassets.com`↔`github.com`,
//!    `bbci.co.uk`↔`bbc.com`/`bbc.co.uk`, `gstatic.com`/`googlevideo.com`↔
//!    `google.com`, `alicdn.com`↔`alibaba.com`/`aliexpress.com`, …), extended
//!    by the operator's `KYVELIX_1P_CDN_SUFFIXES=doc.tld=asset.tld,…`.
//! 2. **The escalated JIT bar counted first-party bytes only**, so a page
//!    whose real workload was a *third-party* app bundle was demoted to the
//!    interpreter: discuss.python.org (34 KiB 1p + 272 KiB 3p) went
//!    **12.8–13.0 s → 21.7–22.1 s (+70 %)** for byte-identical text. The heavy
//!    signal (thin boost and escalated bar) is now **total executable bytes**
//!    ([`PageProfile::total_executable_script_bytes`]); the 1p/3p split
//!    survives only in the template demotion
//!    ([`HeavyJsModel::template_first_party_max_bytes`]) — "does this document
//!    ship app code of its own, or is it a shell for someone else's widgets?"
//!
//! Neither change touches a partition, a threshold or a call site: the
//! weight rule, every demotion arm and [`PageProfile::unknown`] (⇒ W728A
//! bit-for-bit) are unchanged, and a tier-0-skipped page still returns the
//! lean engine by construction ([`Tier0Gate::Skipped`]).
//!
//! ## KYVELIX-WKA149 — per-path JS budget: the API and the exact cdp spec
//!
//! Two independent waves measured the same defect: the **global** 20 s
//! navigation deadline (`KYVELIX_NAV_DEADLINE_MS`, armed by
//! `nav_deadline_budget_ms()` in `crates/cdp`) is **costing real text** on
//! heavy pages.
//!
//! * **aliexpress** — its live hydrated text is **17,460 chars in 10/10 runs**
//!   when given 45 s; at 20 s the host serves the frozen tier-0 **4,579**
//!   (`wka126-report.md`, `wka131-report.md`) ⇒ **+12.9 K chars** available.
//! * **theguardian** — the default arm masks the render entirely
//!   (**19,898 = −8.5 %**); with `NAV_DEADLINE_MS=90000` it reaches **21,741**
//!   (`wka147-report.md` §3).
//! * but raising 20 s **globally** is wrong: with the in-script stop disabled,
//!   **grafana blew the CLI's 60 s attempt budget 5/5** (`status:0`, WKA126).
//!
//! So the budget has to be **per path**. This module publishes
//! [`BudgetClass`] (four buckets: `Skip` 0 / `Default` 20 s / `Escalated`
//! 45 s / `FrameStorm` 90 s), the [`BudgetConfig`] resolution order
//! (**explicit override > URL/pattern rule > class default > 20 s fallback**),
//! a per-class plateau floor (1,000 chars) and a first-party script budget on
//! [`BudgetPolicy`]. **Nothing takes effect until a host consumes it**:
//! [`BudgetPolicy::unknown`] is bit-identical to today's 20 s policy and every
//! pre-WKA149 selector path still publishes exactly that.
//!
//! ### What cdp must do (spec only — this crate does not touch `crates/cdp`)
//!
//! 1. **Where the policy is already computed.** `commit_navigation`
//!    (`crates/cdp/src/dispatch.rs`) calls `apply_post_gate_engine_decision`
//!    (as of WKA149: `dispatch.rs:7778`), which asks
//!    [`BackendSelector::select_for_url_after_gate`] and returns
//!    `decision.budget`; the result is stored in `self.wka112_budget`
//!    (`dispatch.rs:12081–12091`). **That map is written and never read** —
//!    that is the whole gap: the policy value is already there, nothing arms
//!    it.
//! 2. **What to read.** At the arm sites substitute the per-target policy for
//!    the global default when one exists:
//!    `let ms = self.wka112_budget.read().await.get(target_id)`
//!    `.map(|b| b.nav_deadline_ms as u64)`
//!    `.unwrap_or_else(nav_deadline_budget_ms);`
//!    The two **arm** sites (by symbol — WKA148 owns `native_fastpath.rs`
//!    right now): `locked.frame_shared.nav.arm(nav_deadline_budget_ms())` in
//!    `commit_navigation` (`dispatch.rs:11148`) and
//!    `world.frame_shared.nav.arm_aged(nav_deadline_budget_ms(),
//!    commit_elapsed_ms())` in `materialize_pending_js_document`
//!    (`dispatch.rs:8043`, the deferred-JS lane, which must stay *aged* from
//!    the commit instant so a deferred document cannot buy a fresh budget).
//!    The reads at `:5827` (metric), `:13625` (remaining-budget log) and
//!    `:14200` (`Kyvelix.navDeadline` / `Network.loadingFailed`) must show the
//!    same number or the trace lies. `0` keeps its existing meaning — *no*
//!    deadline armed.
//! 3. **What to thread.** (a) The gate outcome, so the class is
//!    gate-authoritative: [`BudgetClass::for_gate`] — a *predicted* skip must
//!    never arm `0`, only a real [`Tier0Gate::Skipped`] may. (b) The
//!    operator's config: `BudgetConfig { explicit_nav_deadline_ms:
//!    KYVELIX_NAV_DEADLINE_MS, rules: KYVELIX_BUDGET_RULES }` — the env var
//!    must win over every class, which is what `explicit_nav_deadline_ms` is
//!    for. (c) Log `class` + `source` per navigation beside the existing
//!    `engine + persona` pair.
//! 4. **Ordering caveat.** The arm at `:11148` runs *before* the gate block at
//!    `:12066` in the same function, so the post-gate policy cannot reach it.
//!    Apply it by **re-arming from the commit instant** —
//!    `arm_aged(policy_ms, commit_elapsed_ms())`, the same shape the deferred
//!    lane already uses at `:8043` — immediately after `self.wka112_budget` is
//!    written (`:12081–12091`) and before the first deferred-script
//!    evaluation.
//!
//! ### Acceptance test cdp should add (the projection gate)
//!
//! Same artifact, same window, text equality otherwise:
//!
//! | page | class applied | expected |
//! |---|---|---|
//! | aliexpress | `Escalated` (45 s) | text **4,579 → ≈17,460** (+12.9 K), `stop_reason` no longer `deadline` |
//! | theguardian | `FrameStorm` (90 s) | text **19,898 → ≈21,741** (+8.5 %) |
//! | grafana | `Default`/`Escalated` — **never** `FrameStorm` | time/text within noise of today; a `grafana.com=20000` rule must reproduce today exactly |
//! | vercel / nextjs / usa.gov | `Skip` (0, from a *real* skip) | unchanged text, no JS deadline armed |
//!
//! The **+12.9 K** and **+8.5 %** stay **projections** from the waves above
//! until that test runs on a pinned artifact.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;
use tracing::{debug, info, warn};

use crate::backends::quickjs::QuickJsEngine;
use crate::engine::{JsEngine, JsError};

#[cfg(feature = "backend-v8")]
use crate::backends::v8::V8Engine;

#[cfg(feature = "backend-node")]
use crate::backends::node::NodeEngine;

#[cfg(feature = "backend-bun")]
use crate::backends::bun::BunEngine;

#[cfg(feature = "backend-aot")]
use crate::backends::aot::AotEngine;

#[cfg(feature = "backend-jsc")]
use crate::backends::jsc::JscEngine;

/// Available JS backend kinds.
///
/// Serde representation is the lowercase name (`"quickjs"`, `"v8"`, …) so
/// backend map files read naturally (`{"pattern": "*.x.test", "backend": "bun"}`).
///
/// KYVELIX-W88B: `Aot` is the AOT engine (V8 frontend, QuickJS-class low
/// memory) — the future production engine. It is only selectable when the
/// `backend-aot` feature is compiled in ([`BackendSelector::available`]
/// gates it). QuickJS remains the soak/perf backend (KYVELIX-W295A: the
/// plain process default is JSC on a `backend-jsc` build).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BackendKind {
    QuickJS,
    V8,
    Node,
    Bun,
    Aot,
    /// KYVELIX-W279A-FU: real JavaScriptCore backend (feature
    /// `backend-jsc`, links the system `libjavascriptcoregtk-4.1`).
    /// Selectable per process / per origin like the others.
    /// KYVELIX-W295A (user directive 2026-12-11): this is the **default**
    /// engine of the shipped binary — the plain default decision lands
    /// here whenever the feature is compiled in and the linked library
    /// works ([`BackendSelector::default_backend`]).
    Jsc,
}

impl BackendKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            BackendKind::QuickJS => "quickjs",
            BackendKind::V8 => "v8",
            BackendKind::Node => "node",
            BackendKind::Bun => "bun",
            BackendKind::Aot => "aot",
            BackendKind::Jsc => "jsc",
        }
    }

    pub fn from_str(s: &str) -> Option<Self> {
        match s.to_lowercase().as_str() {
            "quickjs" => Some(BackendKind::QuickJS),
            "v8" => Some(BackendKind::V8),
            "node" => Some(BackendKind::Node),
            "bun" => Some(BackendKind::Bun),
            "aot" => Some(BackendKind::Aot),
            "jsc" => Some(BackendKind::Jsc),
            _ => None,
        }
    }
}

/// Workload profile preset — the documented `speed` vs `memory` engine
/// choice (KYVELIX-W281A).
///
/// The user directive keeps BOTH engines but splits their roles:
///
/// | profile | routes to | role |
/// |---|---|---|
/// | [`Memory`](WorkloadProfile::Memory) (alias `"scale"`) | QuickJS | the **fallback** engine *and* the memory/scale backend — 100-tab soak, perf gates, RSS budgets |
/// | [`Speed`](WorkloadProfile::Speed) | JSC | the **speed** backend (and, since KYVELIX-W295A, the process default) — raw JS throughput where memory is not the constraint |
///
/// A preset is a *routing* choice only:
///
/// * it never changes the process-wide default — with no profile set
///   (the default) every decision is exactly what it was before;
/// * it never changes any engine's behaviour, only which engine a
///   context gets;
/// * it is availability-gated exactly like the origin hint lists —
///   `Speed` on a build without `backend-jsc` (or with a broken linked
///   library) warns once and the decision falls through to the build
///   default instead of naming an engine the process cannot run.
///
/// Precedence (see [`BackendSelector::decide_for`]): `force_backend` and
/// the per-origin `--backend-map` still win; the profile outranks the
/// sticky per-origin record and the automatic origin/code hints. Under
/// [`Memory`](WorkloadProfile::Memory) those automatic hints and code
/// detectors deliberately do not fire — pinning QuickJS everywhere is
/// the point of the preset.
///
/// ```ignore
/// let config = SelectorConfigBuilder::new()
///     .workload_profile(WorkloadProfile::Speed) // throughput workload
///     .build();
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WorkloadProfile {
    /// Memory / scale workload (alias `"scale"`): QuickJS — the fallback
    /// engine, the soak and perf-gate backend, the low-RSS choice.
    #[default]
    Memory,
    /// Speed workload: JSC — the throughput backend, when the
    /// `backend-jsc` feature is compiled in and the linked system
    /// JavaScriptCore passed its smoke evaluation.
    Speed,
}

impl WorkloadProfile {
    /// Every profile, for help text and documentation.
    pub const ALL: [WorkloadProfile; 2] = [WorkloadProfile::Memory, WorkloadProfile::Speed];

    /// Stable lowercase name (`"memory"` / `"speed"`).
    pub fn as_str(self) -> &'static str {
        match self {
            WorkloadProfile::Memory => "memory",
            WorkloadProfile::Speed => "speed",
        }
    }

    /// Parse a profile name (case-insensitive, trimmed).
    ///
    /// Accepts the documented alias `"scale"` for
    /// [`Memory`](WorkloadProfile::Memory) (the "memory/scale" role in
    /// the user directive); `None` for anything else.
    pub fn from_str(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "memory" | "scale" => Some(WorkloadProfile::Memory),
            "speed" => Some(WorkloadProfile::Speed),
            _ => None,
        }
    }

    /// The backend this profile routes to (before the availability gate).
    pub fn preferred_backend(self) -> BackendKind {
        match self {
            WorkloadProfile::Memory => BackendKind::QuickJS,
            WorkloadProfile::Speed => BackendKind::Jsc,
        }
    }

    /// One-line human-readable summary for boot logs.
    pub fn description(self) -> &'static str {
        match self {
            WorkloadProfile::Memory => {
                "memory/scale workload: QuickJS (fallback engine, soak + perf gates)"
            }
            WorkloadProfile::Speed => "speed workload: JSC (throughput backend)",
        }
    }
}

/// KYVELIX-W728A — HTML-weight hints used to auto-select the JS engine for
/// JS-heavy pages.
///
/// Measured by the host (the CDP commit path) from the *fetched document*,
/// then passed to [`BackendSelector::select_for_url_with_hints`] (or the
/// `for_url_*_with_hints` siblings) before the JS world is created.
///
/// The fields are deliberately engine-agnostic counts/sizes — nothing here
/// leaks a JS-engine type across the seam, and nothing here is used to
/// derive fingerprint identity.
///
/// W713A/W726A evidence behind the heuristic: on light/static pages QuickJS
/// is leanest (6.34 MB/tab, 24 ms boot) and wins TTE, but on JS-heavy
/// SPA/SSR pages the QuickJS interpreter trails JSC by 1.4–3.2× (react.dev,
/// usa.gov) because JSC has a baseline/DFG JIT and QuickJS does not.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SelectionHints {
    /// Number of `<script>` elements (inline + external) in the document.
    pub script_count: u64,
    /// Total inline + referenced script bytes the document will execute.
    /// Use the encoded body sizes of the `<script src>` resources the parser
    /// saw plus the inline `<script>` text length.
    pub script_bytes: u64,
    /// Inline `<script>` text bytes (a subset of `script_bytes`); used to
    /// catch bundle-light documents that still carry a lot of inline JS.
    pub inline_js_bytes: u64,
    /// Any `<script type="module">` (ES-module entry) present.
    pub has_module: bool,
    /// The document looks like an SPA shell: a root mount element with
    /// little/no visible text and a hydration bundle (nextjs.org / react
    /// style). QuickJS fails to extract these whereas JSC hydrates them.
    pub is_spa_shell: bool,
}

/// KYVELIX-W728A — thresholds for the heavy-JS auto-switch (QuickJS → JSC).
///
/// Defaults: `>= 200 KiB` of script bytes **or** `>= 20 scripts` (the
/// W726A/W713A heavy-page envelope), plus the SPA-shell signal. All three
/// are overridable from the environment so a deployment can tune without a
/// rebuild:
///
/// * `KYVELIX_HEAVY_JS` — `0`/`false`/`off`/`no` disables the switch (the
///   extraction-mode QuickJS default is then unconditional); any other
///   value (or unset) keeps it enabled.
/// * `KYVELIX_HEAVY_JS_BYTES` — script-bytes threshold (default 204800).
/// * `KYVELIX_HEAVY_JS_SCRIPTS` — script-count threshold (default 20).
///
/// The switch is only ever *routing*: it never changes an engine's
/// behaviour, and the target (JSC) is availability-gated by the selector, so
/// a build without `backend-jsc` simply stays on QuickJS.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HeavyJsThresholds {
    /// Master switch for the heuristic.
    pub enabled: bool,
    /// Script-byte threshold (default [`Self::DEFAULT_BYTES`]).
    pub min_script_bytes: u64,
    /// Script-count threshold (default [`Self::DEFAULT_SCRIPTS`]).
    pub min_script_count: u64,
    /// Minimum script count for the SPA-shell rule to fire (default 1, so an
    /// empty shell with no JS never escalates).
    pub spa_min_scripts: u64,
}

impl HeavyJsThresholds {
    /// Default script-byte threshold: 200 KiB.
    pub const DEFAULT_BYTES: u64 = 200 * 1024;
    /// Default script-count threshold: 20 scripts.
    pub const DEFAULT_SCRIPTS: u64 = 20;

    /// The heuristic is **enabled** with the 200 KiB / 20-script thresholds.
    pub fn is_heavy_default() -> bool {
        true
    }

    /// Merge environment overrides on top of `self` (read once at selector
    /// construction; env does not change mid-process in normal operation).
    ///
    /// Unknown / unparsable values are ignored (the existing threshold is
    /// kept) so a malformed env var can never silently disable the switch.
    pub fn with_env_overrides(self) -> Self {
        let disable = std::env::var_os(HEAVY_JS_ENV).map(|v| v.to_string_lossy().into_owned());
        let bytes = std::env::var_os(HEAVY_JS_BYTES_ENV).map(|v| v.to_string_lossy().into_owned());
        let scripts =
            std::env::var_os(HEAVY_JS_SCRIPTS_ENV).map(|v| v.to_string_lossy().into_owned());
        self.with_str_overrides(disable.as_deref(), bytes.as_deref(), scripts.as_deref())
    }

    /// Pure form of [`Self::with_env_overrides`] — the env-var values as
    /// optional strings. Exposed for deterministic tests (no process env).
    pub fn with_str_overrides(
        mut self,
        disable: Option<&str>,
        bytes: Option<&str>,
        scripts: Option<&str>,
    ) -> Self {
        if let Some(v) = disable {
            let disabled = v.is_empty()
                || v == "0"
                || v.eq_ignore_ascii_case("false")
                || v.eq_ignore_ascii_case("off")
                || v.eq_ignore_ascii_case("no");
            // A truthy value leaves it enabled (the default); only the
            // documented "off" spellings disable it.
            if disabled && !v.is_empty() {
                self.enabled = false;
            }
        }
        if let Some(n) = bytes.and_then(|v| v.trim().parse::<u64>().ok()) {
            self.min_script_bytes = n;
        }
        if let Some(n) = scripts.and_then(|v| v.trim().parse::<u64>().ok()) {
            self.min_script_count = n;
        }
        self
    }

    /// Is this document heavy enough to prefer the JIT engine (JSC)?
    ///
    /// True when the heuristic is enabled and any of:
    /// * `max(script_bytes, inline_js_bytes) >= min_script_bytes`, or
    /// * `script_count >= min_script_count`, or
    /// * `is_spa_shell && has_module && script_count >= spa_min_scripts`.
    pub fn is_heavy(&self, hints: &SelectionHints) -> bool {
        if !self.enabled {
            return false;
        }
        let bytes = hints.script_bytes.max(hints.inline_js_bytes);
        bytes >= self.min_script_bytes
            || hints.script_count >= self.min_script_count
            || (hints.is_spa_shell
                && hints.has_module
                && hints.script_count >= self.spa_min_scripts)
    }
}

impl Default for HeavyJsThresholds {
    fn default() -> Self {
        Self {
            enabled: Self::is_heavy_default(),
            min_script_bytes: Self::DEFAULT_BYTES,
            min_script_count: Self::DEFAULT_SCRIPTS,
            spa_min_scripts: 1,
        }
    }
}

/// KYVELIX-WKA110 — per-document signals that actually predict *escalation*
/// (whether the page's JS has to run at all), as opposed to the raw script
/// weight [`SelectionHints`] carries.
///
/// Measured by the host from the same single pass over the fetched document
/// that produces [`SelectionHints`] (one scan, no DOM, no allocation on the
/// navigation path). Every field is an engine-agnostic byte/count — nothing
/// here leaks across the JS seam and nothing here is fingerprint input.
///
/// * `document_bytes` — encoded size of the served HTML (the denominator of
///   the tier-0 ratio gate).
/// * `visible_text_bytes` — non-whitespace bytes of tag-stripped text with
///   `<script>`/`<style>`/`<noscript>`/`<svg>`/`<template>`/`<head>` removed:
///   the cheap proxy for the extractor's `tier0_chars`.
/// * `hydration_payload_bytes` — bytes of `<script>` bodies carrying a
///   hydration/SSR payload **the extractor reads as page text**
///   (`__NEXT_DATA__`, `self.__next_f`, `__NUXT__`, `__INITIAL_STATE__`,
///   `ytInitialData`, JSON-LD). Generic app-state JSON is NOT counted: on the
///   pin, github (`react-app.embeddedData`) and discourse (`data-preloaded`)
///   both carry it and both still escalated.
/// * `first_party_script_bytes` — script bytes that will actually execute
///   under the extraction policy (relative/same-origin `src` + inline); the
///   third-party CDN bundles a tier-0 page never runs are separate.
/// * `third_party_script_bytes` — cross-origin `src` bytes (estimated, same
///   `34 KiB`-per-bundle estimator as [`SelectionHints::script_bytes`]).
/// * `async_defer_scripts` — `<script async|defer>` count (lazy bundle ships
///   text the served HTML does not have).
/// * `executable_scripts` / `data_scripts` — executable vs
///   `application/json`+`ld+json`+`importmap`+template script counts.
///
/// All-zero means "not measured" ([`PageProfile::unknown`]) and reproduces the
/// pre-WKA110 decision exactly.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PageProfile {
    /// Encoded size of the served document.
    pub document_bytes: u64,
    /// Stripped visible-text bytes (tier-0 `chars` proxy).
    pub visible_text_bytes: u64,
    /// Recognized SSR/hydration payload bytes the extractor serves as `json`.
    pub hydration_payload_bytes: u64,
    /// Script bytes that will execute (inline + same-origin `src`).
    pub first_party_script_bytes: u64,
    /// Cross-origin `src` script bytes (estimated).
    pub third_party_script_bytes: u64,
    /// `<script async>` / `<script defer>` count.
    pub async_defer_scripts: u64,
    /// Executable `<script>` count (excludes JSON/importmap/template blocks).
    pub executable_scripts: u64,
    /// `<script type="application/json">` / `ld+json` / `importmap` count.
    pub data_scripts: u64,
}

impl PageProfile {
    /// "No profile measured" — the pre-WKA110 behaviour.
    pub fn unknown() -> Self {
        Self::default()
    }

    /// Did the host actually measure this document? (Any non-zero signal.)
    pub fn is_known(&self) -> bool {
        self.document_bytes > 0
            || self.visible_text_bytes > 0
            || self.first_party_script_bytes > 0
            || self.hydration_payload_bytes > 0
    }

    /// Visible-text share of the document in per-mille (`15` == `0.015`).
    ///
    /// Integer form of the tier-0 ratio gate (`KYVELIX_TIER0_MIN_RATIO`), so
    /// the comparison is exact and copyable — no float ordering in a hot path.
    pub fn text_ratio_per_mille(&self) -> u64 {
        if self.document_bytes == 0 {
            return 0;
        }
        self.visible_text_bytes.saturating_mul(1000) / self.document_bytes
    }

    /// KYVELIX-WKA119 — **total executable script bytes** (`1p + 3p`).
    ///
    /// This is the *workload* signal the engine choice is calibrated on: a
    /// page that spends its time in a 272 KiB third-party app bundle pays the
    /// interpreter exactly as much as one whose bundle happens to be
    /// same-origin (discuss.python.org: 34 KiB 1p + 272 KiB 3p, +70 % on
    /// QuickJS for byte-identical text, WKA118 §4). The 1p/3p split is only
    /// an *ownership* fact, kept for the "does the document ship app code of
    /// its own?" demotion ([`HeavyJsModel::template_first_party_max_bytes`]).
    pub fn total_executable_script_bytes(&self) -> u64 {
        self.first_party_script_bytes
            .saturating_add(self.third_party_script_bytes)
    }

    /// KYVELIX-WKA119 — share of the executable script bytes served
    /// first-party, in per-mille (`1000` == all of it).
    ///
    /// Diagnostics only (logs / reports); the decision path compares the raw
    /// byte totals. `0` when nothing executable is referenced.
    pub fn first_party_script_per_mille(&self) -> u64 {
        let total = self.total_executable_script_bytes();
        if total == 0 {
            return 0;
        }
        self.first_party_script_bytes.saturating_mul(1000) / total
    }
}

/// KYVELIX-WKA119 — how a `<script src>` relates to the document's operator.
///
/// `FirstParty` means "same operator": same host, same registrable domain
/// (eTLD+1), or a known same-org asset CDN of the document's registrable
/// domain ([`SAME_ORG_CDN_SUFFIXES`], plus the operator-configured
/// `KYVELIX_1P_CDN_SUFFIXES` pairs).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScriptParty {
    /// Served by the document's own operator (or inline / `data:` / `blob:`).
    FirstParty,
    /// Served by a different operator.
    ThirdParty,
}

impl ScriptParty {
    /// Stable label for logs / traces.
    pub fn as_str(self) -> &'static str {
        match self {
            ScriptParty::FirstParty => "1p",
            ScriptParty::ThirdParty => "3p",
        }
    }
}

/// KYVELIX-WKA119 — second-level labels that need three labels for the
/// registrable domain (`www.example.co.uk` → `example.co.uk`).
///
/// A deliberately small, static table rather than a full public-suffix list:
/// it only has to be *stable*, not exhaustive — an unlisted multi-label suffix
/// degrades to a wider registrable domain (two labels), which can only make
/// the party test more permissive for an obscure ccTLD, never wrong for the
/// hosts this rule was calibrated on.
pub const MULTI_LABEL_SUFFIXES: &[&str] = &[
    "co.uk", "org.uk", "ac.uk", "gov.uk", "me.uk", "net.uk", "ltd.uk", "plc.uk", "sch.uk",
    "com.au", "net.au", "org.au", "edu.au", "gov.au", "id.au", "co.jp", "ne.jp", "or.jp", "ac.jp",
    "go.jp", "com.br", "com.cn", "com.hk", "com.sg", "com.tw", "com.my", "com.ph", "com.vn",
    "com.ua", "com.mx", "com.ar", "com.tr", "com.pl", "com.sa", "com.eg", "com.ng", "com.pk",
    "com.bd", "co.in", "co.nz", "co.za", "co.kr", "co.il", "co.id", "co.th",
];

/// KYVELIX-WKA119 — built-in same-operator asset CDNs: `(document
/// registrable domain, asset registrable domain)`, symmetric.
///
/// Measured shapes behind the entries (`wka118-report.md` §4, `wka110-report.md`
/// §1): github serves its own bundles from `github.githubassets.com` (scored
/// `1p0K/3p170K` before this table, i.e. "no first-party JS at all"); the BBC
/// serves static assets from `*.bbci.co.uk` while the document is
/// `bbc.com`/`bbc.co.uk`; Google/YouTube ship JS from `gstatic.com` /
/// `googlevideo.com`; Alibaba/Aliexpress from `*.alicdn.com`.
///
/// Operators extend (or override) this list at runtime with
/// `KYVELIX_1P_CDN_SUFFIXES="doc.tld=asset.tld,doc2.tld=asset2.tld"` — an
/// operator-configured map entry is consulted exactly like a built-in one.
pub const SAME_ORG_CDN_SUFFIXES: &[(&str, &str)] = &[
    // required by WKA119
    ("github.com", "githubassets.com"),
    ("github.com", "githubusercontent.com"),
    ("bbc.com", "bbci.co.uk"),
    ("bbc.co.uk", "bbci.co.uk"),
    ("bbc.com", "bbc.co.uk"),
    ("bbc.co.uk", "bbc.com"),
    ("google.com", "gstatic.com"),
    ("google.com", "googlevideo.com"),
    ("google.com", "googleusercontent.com"),
    ("google.com", "googleapis.com"),
    ("google.com", "youtube.com"),
    ("youtube.com", "google.com"),
    ("youtube.com", "ytimg.com"),
    ("youtube.com", "ggpht.com"),
    ("youtube.com", "googlevideo.com"),
    ("alibaba.com", "alicdn.com"),
    ("alibaba.com", "aliexpress.com"),
    ("aliexpress.com", "alicdn.com"),
    ("aliexpress.com", "alibaba.com"),
    // same-operator shapes the 13-site set exercises
    ("wikipedia.org", "wikimedia.org"),
    ("wikimedia.org", "wikipedia.org"),
    ("mozilla.org", "mozilla.net"),
    ("amazon.com", "media-amazon.com"),
    ("amazon.com", "ssl-images-amazon.com"),
    ("shopify.com", "shopifycdn.com"),
    ("reddit.com", "redditmedia.com"),
    ("reddit.com", "redd.it"),
    ("microsoft.com", "microsoftonline.com"),
];

/// KYVELIX-WKA119 — operator-configured extra same-org CDN pairs.
pub const ONE_PARTY_CDN_ENV: &str = "KYVELIX_1P_CDN_SUFFIXES";

/// KYVELIX-WKA119 — host part of a URL *or* of a bare host (`//h/p`,
/// `https://h:443/p`, `h`, `[::1]:80`). Lowercasing is the caller's job only
/// where a case-insensitive compare is used — this helper is allocation-free.
pub fn host_of(url_or_host: &str) -> Option<&str> {
    let s = url_or_host.trim();
    if s.is_empty() {
        return None;
    }
    let after_scheme = match s.find("://") {
        Some(i) => &s[i + 3..],
        None => s.strip_prefix("//").unwrap_or(s),
    };
    let hostport = after_scheme
        .split(['/', '?', '#'])
        .next()
        .unwrap_or_default();
    if hostport.is_empty() {
        return None;
    }
    let hostport = hostport.rsplit('@').next().unwrap_or(hostport);
    let host = if hostport.starts_with('[') {
        match hostport.find(']') {
            Some(j) => &hostport[..=j],
            None => hostport,
        }
    } else {
        hostport.split(':').next().unwrap_or(hostport)
    };
    let host = host.trim_end_matches('.');
    if host.is_empty() {
        None
    } else {
        Some(host)
    }
}

/// `true` when `sld.tld` is one of [`MULTI_LABEL_SUFFIXES`].
fn is_multi_label_suffix(sld: &str, tld: &str) -> bool {
    MULTI_LABEL_SUFFIXES.iter().any(|s| {
        let mut parts = s.splitn(2, '.');
        let a = parts.next().unwrap_or_default();
        let b = parts.next().unwrap_or_default();
        a.eq_ignore_ascii_case(sld) && b.eq_ignore_ascii_case(tld)
    })
}

/// KYVELIX-WKA119 — registrable domain (eTLD+1) of a host, allocation-free.
///
/// `www.github.com` → `github.com`, `static.example.co.uk` → `example.co.uk`,
/// `localhost` / `127.0.0.1` → unchanged. Uses [`MULTI_LABEL_SUFFIXES`] for
/// the common two-label public suffixes; an unlisted one degrades to two
/// labels (a wider but still operator-scoped domain).
pub fn registrable_domain(host: &str) -> &str {
    let host = host.trim_end_matches('.');
    // IPv4 literals are not domain names — return them unchanged (an IP
    // document host is compared by exact host, never by "registrable" domain).
    if host
        .split('.')
        .all(|l| !l.is_empty() && l.bytes().all(|b| b.is_ascii_digit()))
    {
        return host;
    }
    let Some(d1) = host.rfind('.') else {
        return host;
    };
    let Some(d2) = host[..d1].rfind('.') else {
        return host;
    };
    let tld = &host[d1 + 1..];
    let sld = &host[d2 + 1..d1];
    if is_multi_label_suffix(sld, tld) {
        match host[..d2].rfind('.') {
            Some(d3) => &host[d3 + 1..],
            None => host,
        }
    } else {
        &host[d2 + 1..]
    }
}

/// Operator-configured CDN pairs (`KYVELIX_1P_CDN_SUFFIXES`), parsed once.
///
/// Format: comma-separated `document.tld=asset.tld` pairs, host names as they
/// appear in `src` URLs (use the *registrable* domain). Invalid entries are
/// dropped; a malformed value can never disable the built-in table.
fn extra_cdn_pairs() -> &'static [(&'static str, &'static str)] {
    static PAIRS: OnceLock<Vec<(&'static str, &'static str)>> = OnceLock::new();
    PAIRS.get_or_init(|| {
        let Some(raw) = std::env::var_os(ONE_PARTY_CDN_ENV) else {
            return Vec::new();
        };
        let raw = raw.to_string_lossy().into_owned();
        raw.split(',')
            .filter_map(|pair| {
                let (doc, asset) = pair.split_once('=')?;
                let doc = doc.trim().trim_start_matches("*.").to_ascii_lowercase();
                let asset = asset.trim().trim_start_matches("*.").to_ascii_lowercase();
                if doc.is_empty() || asset.is_empty() {
                    return None;
                }
                // Bounded by the operator's config; read exactly once.
                let doc: &'static str = Box::leak(doc.into_boxed_str());
                let asset: &'static str = Box::leak(asset.into_boxed_str());
                Some((doc, asset))
            })
            .collect()
    })
}

/// KYVELIX-WKA119 — the party classification, with an explicit extra map
/// (deterministic; no process env).
///
/// Rule, in order:
/// 1. no `src` (inline script), a relative/absolute-path `src`, or a
///    `data:`/`blob:`/`about:`/`javascript:` URL → [`ScriptParty::FirstParty`];
/// 2. same host → first-party;
/// 3. same **registrable domain** (eTLD+1) → first-party;
/// 4. `(doc eTLD+1, asset eTLD+1)` matches [`SAME_ORG_CDN_SUFFIXES`] or `extra`
///    in either direction → first-party;
/// 5. otherwise third-party.
///
/// Cross-registrable-domain without a mapping stays third-party (e.g.
/// `python.org` ↔ `undefined-cdn.example`): the classifier must not guess
/// ownership it cannot see. An unparsable document URL classifies everything
/// as first-party — the pre-WKA119 "assume own" default, which can only keep
/// the old behaviour.
pub fn script_party_with_extra(
    doc_url: &str,
    script_src: &str,
    extra: &[(&str, &str)],
) -> ScriptParty {
    let src = script_src.trim().trim_matches(|c| c == '"' || c == '\'');
    if src.is_empty() {
        return ScriptParty::FirstParty;
    }
    // Document-local schemes: never a network fetch of someone else's code.
    for prefix in ["data:", "blob:", "about:", "javascript:"] {
        if src
            .get(..prefix.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
        {
            return ScriptParty::FirstParty;
        }
    }
    let absolute = src.contains("://") || src.starts_with("//");
    if !absolute {
        // Relative path (`js/app.js`, `./app.js`, `/static/app.js`).
        return ScriptParty::FirstParty;
    }
    let Some(doc_host) = host_of(doc_url) else {
        return ScriptParty::FirstParty;
    };
    let Some(asset_host) = host_of(src) else {
        return ScriptParty::FirstParty;
    };
    if asset_host.eq_ignore_ascii_case(doc_host) {
        return ScriptParty::FirstParty;
    }
    let doc_domain = registrable_domain(doc_host);
    let asset_domain = registrable_domain(asset_host);
    if doc_domain.eq_ignore_ascii_case(asset_domain) {
        return ScriptParty::FirstParty;
    }
    for (doc, asset) in SAME_ORG_CDN_SUFFIXES
        .iter()
        .copied()
        .chain(extra.iter().copied())
    {
        let forward =
            doc_domain.eq_ignore_ascii_case(doc) && asset_domain.eq_ignore_ascii_case(asset);
        let reverse =
            doc_domain.eq_ignore_ascii_case(asset) && asset_domain.eq_ignore_ascii_case(doc);
        if forward || reverse {
            return ScriptParty::FirstParty;
        }
    }
    ScriptParty::ThirdParty
}

/// KYVELIX-WKA119 — [`script_party_with_extra`] with the built-in table plus
/// the operator's `KYVELIX_1P_CDN_SUFFIXES` pairs.
///
/// This is the classifier a host's `PageProfile` builder should use in place
/// of the old exact-host `src` test (the cdp owner wires it in `dispatch.rs`;
/// see the WKA119 report).
pub fn script_party(doc_url: &str, script_src: &str) -> ScriptParty {
    script_party_with_extra(doc_url, script_src, extra_cdn_pairs())
}

/// `true` when `script_src` is first-party for `doc_url` — convenience form of
/// [`script_party`].
pub fn is_first_party_script(doc_url: &str, script_src: &str) -> bool {
    script_party(doc_url, script_src) == ScriptParty::FirstParty
}

/// KYVELIX-WKA110 — the heavy-JS *verdict*, i.e. what the weight + profile
/// evidence says about this document. Ordered by the decision the selector
/// takes, not by magnitude.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeavyJsVerdict {
    /// Not heavy and nothing suggests a heavy escalation: stay on the lean
    /// default engine.
    NotHeavy,
    /// Weight rule fired and nothing demotes it: use the JIT engine (JSC).
    HeavyWeight,
    /// Thin document (both tier-0 gate mirrors fail) that still ships a big
    /// **executable** bundle (`1p + 3p`, WKA119): the escalate-then-burn-the-
    /// deadline shape. Use the JIT engine, with the short budget.
    ThinHeavy,
    /// Weight rule fired **but** the document carries an SSR/hydration payload
    /// the extractor reads ⇒ the page will very likely skip page JS ⇒ demote
    /// to the lean default engine.
    DemotedPayload,
    /// Weight rule fired **but** the served HTML already satisfies the tier-0
    /// text gate (chars + ratio) ⇒ demote to the lean default engine.
    DemotedSufficientText,
    /// KYVELIX-WKA110 (WKA107 data): the tier-0 sufficiency gate **skipped**
    /// page JS for this navigation. Paying the JIT engine would buy nothing and
    /// cost a per-navigation world build (JSC 1,295–1,703 ms vs QJS 222–354 ms
    /// once): vercel 1,912→330 ms, usa.gov 1,992→493 ms. Always the lean
    /// engine.
    DemotedGateSkipped,
    /// KYVELIX-WKA110 (WKA107 data; WKA119 re-based on **total** executable
    /// bytes): the page **escalated**, but its executable JS is too small to
    /// amortise the JSC world build (github: 2,951 ms JSC vs 1,880 ms QJS =
    /// −36 %, 170 KiB over 5 tags). Lean engine, with the normal escalation
    /// budget.
    DemotedLowVolume,
}

impl HeavyJsVerdict {
    /// Short stable label for logs / traces.
    pub fn as_str(self) -> &'static str {
        match self {
            HeavyJsVerdict::NotHeavy => "not-heavy",
            HeavyJsVerdict::HeavyWeight => "heavy-weight",
            HeavyJsVerdict::ThinHeavy => "thin-heavy",
            HeavyJsVerdict::DemotedPayload => "demoted-payload",
            HeavyJsVerdict::DemotedSufficientText => "demoted-sufficient-text",
            HeavyJsVerdict::DemotedGateSkipped => "demoted-gate-skipped",
            HeavyJsVerdict::DemotedLowVolume => "demoted-low-volume",
        }
    }

    /// Does this verdict route to the JIT (speed) engine?
    pub fn selects_jit(self) -> bool {
        matches!(
            self,
            HeavyJsVerdict::HeavyWeight | HeavyJsVerdict::ThinHeavy
        )
    }

    /// Was a weight-rule escalation explicitly demoted?
    pub fn is_demoted(self) -> bool {
        matches!(
            self,
            HeavyJsVerdict::DemotedPayload
                | HeavyJsVerdict::DemotedSufficientText
                | HeavyJsVerdict::DemotedGateSkipped
                | HeavyJsVerdict::DemotedLowVolume
        )
    }
}

/// KYVELIX-WKA110 — the tier-0 sufficiency-gate outcome for this navigation.
///
/// The gate (chars ≥ `KYVELIX_TIER0_MIN_CHARS` **and** ratio ≥
/// `KYVELIX_TIER0_MIN_RATIO`, or payload text ≥
/// `KYVELIX_TIER0_PAYLOAD_TEXT`) runs *after* the document is parsed and
/// *before* page JS is expected to run. WKA107 measured that the JS **world
/// build** happens before that gate and is 4–5× more expensive on JSC
/// (`world_build` 1,295–1,703 ms of which dom-prelude 803–1,193 ms, vs QuickJS
/// 222–354 ms built once per target), so a page that ends up skipped pays it
/// for nothing. Passing the outcome here is how a host revises the engine
/// choice at the gate boundary instead of guessing before it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Tier0Gate {
    /// Not evaluated yet (pre-gate): use the document-only hint model.
    #[default]
    Unknown,
    /// The gate skipped page JS — the server text (or payload) was sufficient.
    Skipped,
    /// The gate escalated: page JS has to run.
    Escalated,
}

impl Tier0Gate {
    pub fn as_str(self) -> &'static str {
        match self {
            Tier0Gate::Unknown => "unknown",
            Tier0Gate::Skipped => "skipped",
            Tier0Gate::Escalated => "escalated",
        }
    }

    /// Parse a gate label (`"skipped"` / `"escalated"` / `"unknown"`).
    pub fn from_str(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "unknown" | "" => Some(Tier0Gate::Unknown),
            "skipped" | "skip" | "tier0" | "sufficient" => Some(Tier0Gate::Skipped),
            "escalated" | "escalate" => Some(Tier0Gate::Escalated),
            _ => None,
        }
    }
}

/// KYVELIX-WKA110 — where a [`BudgetPolicy`] came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BudgetSource {
    /// The process default (no hint evidence).
    Default,
    /// Escalation expected on a heavy document: long deadline.
    HeavyJs,
    /// Escalation expected on a thin document with a big bundle: medium deadline.
    ThinHeavy,
    /// The page will likely skip page JS: no JS budget at all.
    SkipLikely,
    /// KYVELIX-WKA149 — an explicit per-navigation override
    /// (`BudgetConfig::explicit_nav_deadline_ms`) won.
    Explicit,
    /// KYVELIX-WKA149 — a URL/pattern rule won.
    Rule,
}

impl BudgetSource {
    pub fn as_str(self) -> &'static str {
        match self {
            BudgetSource::Default => "default",
            BudgetSource::HeavyJs => "heavy-js",
            BudgetSource::ThinHeavy => "thin-heavy",
            BudgetSource::SkipLikely => "skip-likely",
            BudgetSource::Explicit => "explicit",
            BudgetSource::Rule => "rule",
        }
    }
}

/// KYVELIX-WKA149 — the four per-path JS-budget classes.
///
/// [`BudgetPolicy`] used to publish a raw deadline; this names the four
/// buckets the measurements actually justify, so a host can log a *class*
/// instead of a number and an operator can pin one path to one class.
///
/// | class | `nav_deadline_ms` | shape / measured case |
/// |---|---|---|
/// | [`BudgetClass::Skip`] | `0` (no deadline armed) | the tier-0 gate **actually** skipped page JS (vercel, nextjs, usa.gov, bbc, react.dev, go.dev — WKA110 §1). Never *predicted*: see [`BudgetClass::for_gate`]. |
/// | [`BudgetClass::Default`] | `20_000` | today's extraction default, and the fallback when no profile was measured |
/// | [`BudgetClass::Escalated`] | `45_000` | heavy/thin-heavy but **not** frame-storm-shaped — live hydration is still arriving at 20 s (aliexpress: frozen 4,579 vs 17,460 live in 10/10, WKA126/WKA131) |
/// | [`BudgetClass::FrameStorm`] | `90_000` | heavy **and** `async_defer_scripts >= 8` — the render itself continues past 20 s (theguardian: 19,898 masked vs 21,741 at 90 s, WKA147 §3) |
///
/// The 90 s bucket is deliberately narrow. Raising the deadline *globally* is
/// what blew the CLI's 60 s attempt budget on grafana 5/5 (`status:0`) once the
/// in-script stop was disabled (WKA126), so only the frame-storm shape — many
/// `async`/`defer` bundles that produce text late — may buy it. Grafana's
/// single-bundle shape stays `Default`/`Escalated`, and a [`BudgetConfig`]
/// rule can pin it (or any host) to an exact deadline.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BudgetClass {
    /// No JS deadline armed (`0`): the gate established a skip.
    Skip,
    /// 20 s — the extraction default and the no-profile fallback.
    #[default]
    Default,
    /// 45 s — escalation whose live hydration is still arriving at 20 s.
    Escalated,
    /// 90 s — escalation whose text keeps arriving through async/defer bundles.
    FrameStorm,
}

impl BudgetClass {
    /// Every class, narrowest first.
    pub const ALL: [BudgetClass; 4] = [
        BudgetClass::Skip,
        BudgetClass::Default,
        BudgetClass::Escalated,
        BudgetClass::FrameStorm,
    ];

    /// The JS deadline this class arms (`0` == arm no deadline).
    pub fn nav_deadline_ms(self) -> u32 {
        match self {
            BudgetClass::Skip => 0,
            BudgetClass::Default => DEFAULT_ESCALATION_DEADLINE_MS,
            BudgetClass::Escalated => ESCALATED_DEADLINE_MS,
            BudgetClass::FrameStorm => FRAME_STORM_DEADLINE_MS,
        }
    }

    /// The plateau floor this class uses — the shipped 1,000 chars for every
    /// class (inert on `Skip`, whose page JS never runs).
    pub fn plateau_floor_chars(self) -> u32 {
        DEFAULT_PLATEAU_FLOOR_CHARS
    }

    /// Stable label for logs / traces / reports.
    pub fn as_str(self) -> &'static str {
        match self {
            BudgetClass::Skip => "skip",
            BudgetClass::Default => "default",
            BudgetClass::Escalated => "escalated",
            BudgetClass::FrameStorm => "frame-storm",
        }
    }

    /// Parse a class label (`skip` / `default` / `escalated` / `frame-storm`,
    /// plus the deadline aliases `0` / `20` / `45` / `90` and `20s`-style
    /// forms).
    pub fn from_str(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "skip" | "none" | "0" | "0s" => Some(BudgetClass::Skip),
            "default" | "20" | "20s" => Some(BudgetClass::Default),
            "escalated" | "45" | "45s" => Some(BudgetClass::Escalated),
            "frame-storm" | "frame_storm" | "framestorm" | "frame" | "storm" | "90" | "90s" => {
                Some(BudgetClass::FrameStorm)
            }
            _ => None,
        }
    }

    /// The class whose deadline is exactly `ms`, if any.
    pub fn of_deadline_ms(ms: u32) -> Option<Self> {
        Self::ALL
            .iter()
            .copied()
            .find(|class| class.nav_deadline_ms() == ms)
    }

    /// The [`BudgetSource`] this class corresponds to — WKA110's provenance
    /// buckets are the same four, so the class is the generalisation of the
    /// source, not a second vocabulary.
    pub fn default_source(self) -> BudgetSource {
        match self {
            BudgetClass::Skip => BudgetSource::SkipLikely,
            BudgetClass::Default => BudgetSource::Default,
            BudgetClass::Escalated => BudgetSource::ThinHeavy,
            BudgetClass::FrameStorm => BudgetSource::HeavyJs,
        }
    }

    /// KYVELIX-WKA149 — the class a *measured profile alone* justifies.
    ///
    /// This is what a host calls at the tier-0 gate boundary, where it holds
    /// the [`PageProfile`] but not a verdict:
    ///
    /// 1. **not measured** ([`PageProfile::unknown`]) → `Default` (20 s), so a
    ///    caller that supplies no profile is bit-identical to today;
    /// 2. **frame-storm-shaped** → `FrameStorm` (90 s): heavy
    ///    (`total_executable_script_bytes >= 229,376`) **and**
    ///    `async_defer_scripts >= 8` — many late bundles keep producing text
    ///    past 20 s (theguardian);
    /// 3. **heavy** → `Escalated` (45 s): `>= 65,536` executable bytes (1p+3p)
    ///    — live hydration is still arriving at 20 s (aliexpress: 4,579 frozen
    ///    vs 17,460 live);
    /// 4. otherwise → `Default` (20 s): light documents keep today's deadline
    ///    (grafana's single-bundle SPA shape lands here or in `Escalated`, so it
    ///    never inherits 90 s).
    ///
    /// `heavy` is [`PageProfile::total_executable_script_bytes`], which already
    /// exists. There is deliberately **no** `time_derived_risk` input:
    /// time-derived text is detected on the *output* side by
    /// `fp::scrape::text_looks_time_derived` (WKA146), not from the served
    /// document, and a new profile field would change
    /// [`PageProfile::unknown`] identity for every existing caller.
    ///
    /// The `async_defer_scripts >= 8` arm is the only document-side proxy for
    /// "text arrives late" that [`PageProfile`] carries; it is calibrated on
    /// theguardian's shape and must be confirmed by the cdp acceptance run
    /// (module doc, "Acceptance test cdp should add"). A [`BudgetConfig`] rule
    /// overrides it for any host whose shape disagrees.
    pub fn class_for(profile: &PageProfile) -> BudgetClass {
        if !profile.is_known() {
            return BudgetClass::Default;
        }
        let total = profile.total_executable_script_bytes();
        if total >= FRAME_STORM_SCRIPT_MIN_BYTES
            && profile.async_defer_scripts >= FRAME_STORM_ASYNC_DEFER_MIN
        {
            return BudgetClass::FrameStorm;
        }
        if total >= HEAVY_SCRIPT_MIN_BYTES {
            return BudgetClass::Escalated;
        }
        BudgetClass::Default
    }

    /// KYVELIX-WKA149 — the class the **gate** justifies: `Skip` is
    /// gate-authoritative and never predicted.
    ///
    /// * [`Tier0Gate::Skipped`] → `Skip` (0): the page's JS really does not
    ///   run, so arming a deadline would only bound work that cannot happen.
    /// * [`Tier0Gate::Escalated`] / [`Tier0Gate::Unknown`] → [`Self::class_for`]
    ///   with a `Default` floor: a page the gate escalated always keeps a
    ///   deadline, because arming `0` on a mispredicted skip would remove the
    ///   only bound on page JS.
    pub fn for_gate(gate: Tier0Gate, profile: &PageProfile) -> BudgetClass {
        match gate {
            Tier0Gate::Skipped => BudgetClass::Skip,
            Tier0Gate::Escalated | Tier0Gate::Unknown => {
                let class = Self::class_for(profile);
                if class == BudgetClass::Skip {
                    BudgetClass::Default
                } else {
                    class
                }
            }
        }
    }
}

/// KYVELIX-WKA149 — one URL/pattern → deadline rule for [`BudgetConfig`].
///
/// The pattern language is the [`BackendMapRule`] one (same syntax, same
/// specificity order, same wildcard semantics), so operators learn it once:
/// `*`, `example.com`, `*.example.com`, `example.com:8080`,
/// `https://example.com`, `https://*.example.com`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct BudgetRule {
    /// Origin/URL pattern (see [`BackendMapRule`]).
    pub pattern: String,
    /// Deadline this pattern arms (`0` == arm none).
    pub deadline_ms: u32,
}

/// KYVELIX-WKA149 — the operator's per-path budget configuration and its
/// resolution order.
///
/// Precedence, first match wins:
/// **explicit override > URL/pattern rule > class default > 20 s fallback**
/// ([`BudgetConfig::resolve`]). An empty config is [`BudgetConfig::default`],
/// which resolves to [`BudgetPolicy::unknown`] — today's behaviour — for every
/// URL whose profile measured nothing.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BudgetConfig {
    /// Explicit per-navigation deadline (`KYVELIX_NAV_DEADLINE_MS`-shaped).
    /// `Some(0)` means "arm no deadline" and is honoured as an override, not
    /// as "unset".
    pub explicit_nav_deadline_ms: Option<u32>,
    /// URL/pattern rules; the most specific match wins (ties go to the order
    /// they were added in).
    pub rules: Vec<BudgetRule>,
}

impl BudgetConfig {
    /// No overrides: resolution is class-only, and `unknown` profiles fall
    /// through to the 20 s default.
    pub fn is_empty(&self) -> bool {
        self.explicit_nav_deadline_ms.is_none() && self.rules.is_empty()
    }

    /// Set the explicit override (`Some(0)` == arm no deadline).
    pub fn with_explicit_deadline(mut self, ms: u32) -> Self {
        self.explicit_nav_deadline_ms = Some(ms);
        self
    }

    /// Add a URL/pattern rule.
    pub fn with_rule(mut self, pattern: impl Into<String>, deadline_ms: u32) -> Self {
        self.rules.push(BudgetRule {
            pattern: pattern.into(),
            deadline_ms,
        });
        self
    }

    /// The most specific rule matching `url` (same specificity order as
    /// [`BackendMap::resolve`]: exact origin > scheme+`*.host` > host:port >
    /// exact host > `*.host` > `*`).
    pub fn matching_rule(&self, url: &str) -> Option<&BudgetRule> {
        let (scheme, host, port) = url_parts(url);
        let mut best: Option<(u8, usize, &BudgetRule)> = None;
        for (idx, rule) in self.rules.iter().enumerate() {
            // Reuse the backend-map pattern engine so both rule languages stay
            // identical; only the payload differs.
            let probe = BackendMapRule {
                pattern: rule.pattern.clone(),
                backend: BackendKind::QuickJS,
            };
            if let Some((spec, _)) = match_rule(&probe, scheme.as_deref(), host.as_deref(), port) {
                let replace = match &best {
                    None => true,
                    Some((best_spec, best_idx, _)) => {
                        spec > *best_spec || (spec == *best_spec && idx < *best_idx)
                    }
                };
                if replace {
                    best = Some((spec, idx, rule));
                }
            }
        }
        best.map(|(_, _, rule)| rule)
    }

    /// KYVELIX-WKA149 — resolve the per-path budget for `url`.
    ///
    /// 1. **explicit override** — [`Self::explicit_nav_deadline_ms`] wins over
    ///    everything (the operator's `KYVELIX_NAV_DEADLINE_MS`);
    /// 2. **URL/pattern rule** — the most specific matching [`BudgetRule`];
    /// 3. **class default** — `class` when the caller supplies one, else the
    ///    class a *measured* profile justifies
    ///    ([`BudgetClass::class_for`]); for [`BudgetClass::Default`] this is
    ///    exactly [`BudgetPolicy::unknown`];
    /// 4. **20 s fallback** — nothing configured and nothing measured:
    ///    [`BudgetPolicy::unknown`], bit-identical to today.
    ///
    /// The returned [`BudgetPolicy::class`] always records the class the
    /// profile justified, even when an override or rule replaced the deadline;
    /// [`BudgetPolicy::nav_deadline_ms`] is what the host must arm.
    pub fn resolve(
        &self,
        url: &str,
        class: Option<BudgetClass>,
        profile: &PageProfile,
    ) -> BudgetPolicy {
        let class = class.unwrap_or_else(|| BudgetClass::class_for(profile));
        if let Some(ms) = self.explicit_nav_deadline_ms {
            return BudgetPolicy::with_deadline_ms(ms, class, profile, BudgetSource::Explicit);
        }
        if let Some(rule) = self.matching_rule(url) {
            return BudgetPolicy::with_deadline_ms(
                rule.deadline_ms,
                class,
                profile,
                BudgetSource::Rule,
            );
        }
        if profile.is_known() || class != BudgetClass::Default {
            return BudgetPolicy::for_class(class, profile);
        }
        BudgetPolicy::unknown()
    }
}

/// KYVELIX-WKA110 — the JS budget a host should apply for a decision.
///
/// This is the *selector's* recommendation, published on
/// [`SelectionDecision::budget`]; applying it is the host's job (the CDP owner
/// maps `nav_deadline_ms` onto `KYVELIX_NAV_DEADLINE_MS`-equivalent state,
/// `plateau_floor_chars` onto the plateau floor and `script_budget_bytes` onto
/// the per-navigation script byte budget).
///
/// Data behind the numbers (`wka110-report.md` §4):
/// * escalation-likely on a heavy document → **90 s**: theguardian under the
///   20 s default was cut at 1,566 chars, 2,043 with 90 s (+30.5 %,
///   `docs/site-policy.md` §4.2);
/// * thin-heavy → **45 s**: the same order of magnitude the 45 s
///   `discuss.python.org` probe used;
/// * skip-likely → **0** = "do not arm a JS deadline", because the page's JS
///   is not supposed to run (matches `nav_deadline_budget_ms() == 0` outside
///   extraction mode);
/// * otherwise the current extraction default, **20 s**.
///
/// KYVELIX-WKA149 adds [`BudgetPolicy::class`] (which of the four buckets this
/// policy came from), [`BudgetPolicy::first_party_script_budget_bytes`] (the
/// first-party share, kept separate from the total) and the constructors
/// [`BudgetPolicy::for_class`] / [`BudgetPolicy::unknown`] that a per-path
/// resolver ([`BudgetConfig::resolve`]) returns. The three pre-WKA149 fields
/// keep their exact meaning, and [`BudgetPolicy::unknown`] equals
/// [`BudgetPolicy::DEFAULT`], so no existing caller changes behaviour.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BudgetPolicy {
    /// Per-navigation JS deadline in ms (`0` = no JS deadline armed).
    pub nav_deadline_ms: u32,
    /// Minimum chars before the plateau stop may end escalation.
    pub plateau_floor_chars: u32,
    /// Script bytes the page may execute (`0` = process default / unbounded).
    /// This stays the **total** executable budget (1p + 3p) — the WKA119
    /// workload signal — so pre-WKA149 callers keep their meaning.
    pub script_budget_bytes: u64,
    /// KYVELIX-WKA149 — the **first-party** share of the executable script
    /// budget ([`PageProfile::first_party_script_bytes`]; `0` when no profile
    /// was measured, and always `0` on a `Skip` class).
    pub first_party_script_budget_bytes: u64,
    /// KYVELIX-WKA149 — the class this policy was derived from. An explicit
    /// override or a [`BudgetRule`] may replace [`Self::nav_deadline_ms`] while
    /// the class still records what the profile justified.
    pub class: BudgetClass,
    /// Why this policy was chosen.
    pub source: BudgetSource,
}

impl BudgetPolicy {
    /// The extraction default: 20 s deadline, 1,000-char plateau floor, no
    /// explicit script budget.
    pub const DEFAULT: BudgetPolicy = BudgetPolicy {
        nav_deadline_ms: DEFAULT_ESCALATION_DEADLINE_MS,
        plateau_floor_chars: DEFAULT_PLATEAU_FLOOR_CHARS,
        script_budget_bytes: 0,
        first_party_script_budget_bytes: 0,
        class: BudgetClass::Default,
        source: BudgetSource::Default,
    };

    /// KYVELIX-WKA149 — "no per-path evidence": exactly today's behaviour
    /// (20 s, 1,000-char floor, no script budget, [`BudgetClass::Default`]).
    /// Any caller that supplies no profile must land here.
    pub const fn unknown() -> Self {
        Self::DEFAULT
    }

    /// KYVELIX-WKA149 — the policy a class implies for a measured profile.
    ///
    /// `Skip` and `Default` carry **no** explicit script budget (a skipped page
    /// runs no JS; `Default` must stay identical to [`Self::unknown`]), while
    /// `Escalated`/`FrameStorm` carry the document's measured executable bytes
    /// (total + first-party) so the host can bound what the page may run.
    pub fn for_class(class: BudgetClass, profile: &PageProfile) -> Self {
        let (script_budget_bytes, first_party_script_budget_bytes) = match class {
            BudgetClass::Skip | BudgetClass::Default => (0, 0),
            BudgetClass::Escalated | BudgetClass::FrameStorm => (
                profile.total_executable_script_bytes(),
                profile.first_party_script_bytes,
            ),
        };
        BudgetPolicy {
            nav_deadline_ms: class.nav_deadline_ms(),
            plateau_floor_chars: class.plateau_floor_chars(),
            script_budget_bytes,
            first_party_script_budget_bytes,
            class,
            source: class.default_source(),
        }
    }

    /// KYVELIX-WKA149 — a class-derived policy with the deadline replaced by an
    /// operator override or a [`BudgetRule`] (`source` records which).
    fn with_deadline_ms(
        ms: u32,
        class: BudgetClass,
        profile: &PageProfile,
        source: BudgetSource,
    ) -> Self {
        let mut policy = BudgetPolicy::for_class(class, profile);
        policy.nav_deadline_ms = ms;
        policy.source = source;
        policy
    }

    /// KYVELIX-WKA149 — does the armed deadline equal the class's own number?
    /// (`false` when an operator override or rule replaced it; diagnostics.)
    pub fn class_deadline_matches(&self) -> bool {
        self.nav_deadline_ms == self.class.nav_deadline_ms()
    }
}

impl Default for BudgetPolicy {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// Default extraction-mode JS deadline (mirrors the CDP
/// `KYVELIX_NAV_DEADLINE_MS` default).
pub const DEFAULT_ESCALATION_DEADLINE_MS: u32 = 20_000;
/// Default plateau floor in chars (mirrors `KYVELIX_TEXT_PLATEAU_MIN_CHARS`).
pub const DEFAULT_PLATEAU_FLOOR_CHARS: u32 = 1_000;

/// KYVELIX-WKA149 — the `Escalated` class deadline (45 s). Equal to
/// [`HeavyJsModel::measured_defaults`]'s `thin_nav_deadline_ms`: aliexpress
/// serves 17,460 live chars within 45 s but only 4,579 frozen ones at 20 s.
pub const ESCALATED_DEADLINE_MS: u32 = 45_000;
/// KYVELIX-WKA149 — the `FrameStorm` class deadline (90 s). Equal to
/// [`HeavyJsModel::measured_defaults`]'s `heavy_nav_deadline_ms`: theguardian
/// reaches 21,741 chars at 90 s against 19,898 masked at 20 s.
pub const FRAME_STORM_DEADLINE_MS: u32 = 90_000;

/// KYVELIX-WKA149 — executable bytes (1p+3p) at/above which a document is
/// *heavy* for the per-path class ([`BudgetClass::class_for`]). Mirrors
/// [`HeavyJsModel::measured_defaults`]'s `thin_executable_script_bytes`
/// (64 KiB): below it a page finishes inside the 20 s default.
pub const HEAVY_SCRIPT_MIN_BYTES: u64 = 65_536;
/// KYVELIX-WKA149 — executable bytes at/above which a frame-storm-shaped
/// document may buy the 90 s class. Mirrors the model's
/// `escalated_big_total_script_bytes` (224 KiB).
pub const FRAME_STORM_SCRIPT_MIN_BYTES: u64 = 229_376;
/// KYVELIX-WKA149 — `<script async|defer>` count at/above which a heavy
/// document is *frame-storm-shaped*: many late bundles keep producing text
/// after the 20 s cut (theguardian). Calibrated on that shape; a
/// [`BudgetConfig`] rule overrides it.
pub const FRAME_STORM_ASYNC_DEFER_MIN: u64 = 8;

/// KYVELIX-WKA110 — the improved heavy-JS hint model (weight + profile).
///
/// Sits *on top of* [`HeavyJsThresholds`] (which stays the pure weight rule so
/// every pre-WKA110 caller means exactly what it meant). Thresholds:
///
/// | knob | default | why |
/// |---|---|---|
/// | `payload_demote_bytes` | 2,048 | any recognized hydration payload block is a `sufficient:payload` candidate (vercel 344 KiB, nextjs 131 KiB measured; aliexpress' 0.5 KiB JSON-LD stays under it) |
/// | `min_sufficient_text_bytes` | 200 | the gate's own `KYVELIX_TIER0_MIN_CHARS` |
/// | `min_sufficient_ratio_per_mille` | 15 | the gate's own `KYVELIX_TIER0_MIN_RATIO` (0.015) |
/// | `thin_executable_script_bytes` | 65,536 | thin HTML + a big *executable* bundle (1p+3p) escalates and burns the deadline (github 137 KiB, discuss 246 KiB activate; example.com 34 KiB does not) |
/// | `escalated_min_total_script_bytes` | 163,840 | WKA119: the escalated JIT bar is on **total executable bytes** (1p+3p), not first-party bytes — a third-party app bundle costs the interpreter exactly as much (discuss.python 306 KiB) |
/// | `escalated_min_executable_scripts` | 10 | the same bar's script-count arm |
/// | `escalated_big_total_script_bytes` | 229,376 | WKA119: volume alone justifies the JIT (a big bundle split over few `<script>` tags still means a lot of JS: discuss 306 KiB over ~9 tags; github 170 KiB stays under it) |
/// | `template_first_party_max_bytes` | 16,384 | WKA119: the only surviving 1p/3p use — a document with almost no code of its own is a template whose bundles belong to someone else; demote it even when its total is over the bar (0 disables) |
/// | `heavy_nav_deadline_ms` | 90,000 | guardian 1,566 → 2,043 chars |
/// | `thin_nav_deadline_ms` | 45,000 | the 45 s probe envelope |
/// | `plateau_floor_chars` | 1,000 | shipped plateau floor |
///
/// Environment overrides (read once at selector construction):
/// `KYVELIX_HEAVY_JS_MODEL` (`0`/`false`/`off`/`no` disables the model, i.e.
/// the W728A weight rule alone decides), `KYVELIX_HEAVY_JS_PAYLOAD_BYTES`,
/// `KYVELIX_HEAVY_JS_TEXT_BYTES`, `KYVELIX_HEAVY_JS_TEXT_RATIO` (per-mille),
/// `KYVELIX_HEAVY_JS_1P_BYTES` (thin **total**-bytes bar, name kept for ops
/// compatibility), `KYVELIX_HEAVY_JS_DEADLINE_MS`,
/// `KYVELIX_HEAVY_JS_ESCALATED_TOTAL_BYTES` (alias:
/// `KYVELIX_HEAVY_JS_ESCALATED_1P_BYTES`), `KYVELIX_HEAVY_JS_ESCALATED_SCRIPTS`,
/// `KYVELIX_HEAVY_JS_ESCALATED_BIG_TOTAL_BYTES`,
/// `KYVELIX_HEAVY_JS_TEMPLATE_1P_MAX_BYTES`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HeavyJsModel {
    /// Master switch for the WKA110 layer (the weight rule keeps its own
    /// `KYVELIX_HEAVY_JS` switch).
    pub enabled: bool,
    /// Recognized hydration payload bytes at/above which a heavy document is
    /// demoted (payload-skip likely).
    pub payload_demote_bytes: u64,
    /// Visible-text bytes at/above which the tier-0 text gate likely passes.
    pub min_sufficient_text_bytes: u64,
    /// Visible-text ratio in per-mille at/above which the gate likely passes.
    pub min_sufficient_ratio_per_mille: u64,
    /// **Total** executable script bytes (1p+3p) at/above which a *thin*
    /// document is escalate-likely (the `ThinHeavy` boost).
    ///
    /// WKA119: this was first-party bytes only; a thin shell whose app bundle
    /// is served from a CDN is the same escalate-and-burn shape.
    pub thin_executable_script_bytes: u64,
    /// KYVELIX-WKA110 (WKA107), re-based on **total** executable bytes by
    /// WKA119: the volume an escalated page must carry before the JIT engine
    /// can amortise its per-navigation world build.
    pub escalated_min_total_script_bytes: u64,
    /// KYVELIX-WKA119: total executable bytes that justify the JIT on volume
    /// alone, without the script-count arm (0 disables this arm).
    pub escalated_big_total_script_bytes: u64,
    /// KYVELIX-WKA110 (WKA107): executable script count for the same bar.
    pub escalated_min_executable_scripts: u64,
    /// KYVELIX-WKA119: first-party executable bytes below which the document
    /// is a *template* — it ships (almost) no app code of its own, so its
    /// third-party bundles are widgets the JIT cannot amortise on this
    /// document (0 disables the demotion).
    pub template_first_party_max_bytes: u64,
    /// JS deadline for [`HeavyJsVerdict::HeavyWeight`].
    pub heavy_nav_deadline_ms: u32,
    /// JS deadline for [`HeavyJsVerdict::ThinHeavy`].
    pub thin_nav_deadline_ms: u32,
    /// Plateau floor in chars for every budget.
    pub plateau_floor_chars: u32,
}

impl HeavyJsModel {
    /// Payload-demotion threshold (2 KiB).
    pub const DEFAULT_PAYLOAD_BYTES: u64 = 2 * 1024;
    /// Tier-0 chars gate mirror (200).
    pub const DEFAULT_TEXT_BYTES: u64 = 200;
    /// Tier-0 ratio gate mirror in per-mille (15 == 0.015).
    pub const DEFAULT_TEXT_RATIO_PER_MILLE: u64 = 15;
    /// Thin-heavy executable threshold (64 KiB, `1p + 3p`).
    pub const DEFAULT_THIN_TOTAL_BYTES: u64 = 64 * 1024;
    /// Escalated JIT bar: **total** executable bytes (160 KiB).
    ///
    /// Calibrated on the measured escalated pages with opposite verdicts —
    /// aliexpress (1p 169 KiB + 3p, 18 executable scripts, JSC 1.85× faster)
    /// vs github (170 KiB over 5 scripts, QJS −36 % / −30 % WKA118) — so the
    /// script-count arm and this byte bar are a **provisional** pair, not a
    /// proven boundary; revisit when more escalated pages are attributed.
    /// WKA119: the byte arm used to be first-party only, which sent
    /// discuss.python.org's 272 KiB *third-party* app bundle to the
    /// interpreter (+70 % for identical text, WKA118 §4).
    pub const DEFAULT_ESCALATED_TOTAL_BYTES: u64 = 160 * 1024;
    /// Escalated JIT bar: total executable bytes that justify the JIT on
    /// volume alone (224 KiB — the midpoint of the measured pair github 170 KiB
    /// (QJS) vs discuss.python 306 KiB (JSC), biased to give the JSC case a
    /// third of margin so live content drift cannot re-demote it).
    pub const DEFAULT_ESCALATED_BIG_TOTAL_BYTES: u64 = 224 * 1024;
    /// Escalated JIT bar: executable script count (10).
    pub const DEFAULT_ESCALATED_SCRIPTS: u64 = 10;
    /// Template demotion: first-party bytes below which the document ships no
    /// app code of its own (16 KiB).
    pub const DEFAULT_TEMPLATE_1P_MAX_BYTES: u64 = 16 * 1024;
    /// Long deadline for escalate-likely heavy documents (90 s).
    pub const DEFAULT_HEAVY_DEADLINE_MS: u32 = 90_000;
    /// Medium deadline for thin-heavy documents (45 s).
    pub const DEFAULT_THIN_DEADLINE_MS: u32 = 45_000;

    /// The measured defaults above, model enabled.
    pub fn measured_defaults() -> Self {
        Self {
            enabled: true,
            payload_demote_bytes: Self::DEFAULT_PAYLOAD_BYTES,
            min_sufficient_text_bytes: Self::DEFAULT_TEXT_BYTES,
            min_sufficient_ratio_per_mille: Self::DEFAULT_TEXT_RATIO_PER_MILLE,
            thin_executable_script_bytes: Self::DEFAULT_THIN_TOTAL_BYTES,
            escalated_min_total_script_bytes: Self::DEFAULT_ESCALATED_TOTAL_BYTES,
            escalated_big_total_script_bytes: Self::DEFAULT_ESCALATED_BIG_TOTAL_BYTES,
            escalated_min_executable_scripts: Self::DEFAULT_ESCALATED_SCRIPTS,
            template_first_party_max_bytes: Self::DEFAULT_TEMPLATE_1P_MAX_BYTES,
            heavy_nav_deadline_ms: Self::DEFAULT_HEAVY_DEADLINE_MS,
            thin_nav_deadline_ms: Self::DEFAULT_THIN_DEADLINE_MS,
            plateau_floor_chars: DEFAULT_PLATEAU_FLOOR_CHARS,
        }
    }

    /// Merge the `KYVELIX_HEAVY_JS_*` model env overrides on top of `self`.
    pub fn with_env_overrides(self) -> Self {
        let get = |k: &str| std::env::var_os(k).map(|v| v.to_string_lossy().into_owned());
        // WKA119: the new escalated-total knob wins over its pre-WKA119 alias.
        let escalated_total =
            get(HEAVY_JS_MODEL_ESC_TOTAL_ENV).or_else(|| get(HEAVY_JS_MODEL_ESC_1P_ENV));
        self.with_str_overrides(
            get(HEAVY_JS_MODEL_ENV).as_deref(),
            get(HEAVY_JS_MODEL_PAYLOAD_ENV).as_deref(),
            get(HEAVY_JS_MODEL_TEXT_ENV).as_deref(),
            get(HEAVY_JS_MODEL_RATIO_ENV).as_deref(),
            get(HEAVY_JS_MODEL_1P_ENV).as_deref(),
            get(HEAVY_JS_MODEL_DEADLINE_ENV).as_deref(),
            escalated_total.as_deref(),
            get(HEAVY_JS_MODEL_ESC_SCRIPTS_ENV).as_deref(),
        )
        .with_extended_overrides(
            get(HEAVY_JS_MODEL_ESC_BIG_TOTAL_ENV).as_deref(),
            get(HEAVY_JS_MODEL_TEMPLATE_1P_ENV).as_deref(),
        )
    }

    /// Pure form of [`Self::with_env_overrides`] (deterministic tests, no
    /// process env). Unparsable values keep the previous setting.
    #[allow(clippy::too_many_arguments)]
    pub fn with_str_overrides(
        mut self,
        disable: Option<&str>,
        payload: Option<&str>,
        text: Option<&str>,
        ratio_per_mille: Option<&str>,
        first_party: Option<&str>,
        deadline: Option<&str>,
        escalated_first_party: Option<&str>,
        escalated_scripts: Option<&str>,
    ) -> Self {
        if let Some(v) = disable {
            let off = v == "0"
                || v.eq_ignore_ascii_case("false")
                || v.eq_ignore_ascii_case("off")
                || v.eq_ignore_ascii_case("no");
            if off {
                self.enabled = false;
            }
        }
        if let Some(n) = payload.and_then(|v| v.trim().parse::<u64>().ok()) {
            self.payload_demote_bytes = n;
        }
        if let Some(n) = text.and_then(|v| v.trim().parse::<u64>().ok()) {
            self.min_sufficient_text_bytes = n;
        }
        if let Some(n) = ratio_per_mille.and_then(|v| v.trim().parse::<u64>().ok()) {
            self.min_sufficient_ratio_per_mille = n;
        }
        if let Some(n) = first_party.and_then(|v| v.trim().parse::<u64>().ok()) {
            self.thin_executable_script_bytes = n;
        }
        if let Some(n) = deadline.and_then(|v| v.trim().parse::<u32>().ok()) {
            self.heavy_nav_deadline_ms = n;
        }
        if let Some(n) = escalated_first_party.and_then(|v| v.trim().parse::<u64>().ok()) {
            self.escalated_min_total_script_bytes = n;
        }
        if let Some(n) = escalated_scripts.and_then(|v| v.trim().parse::<u64>().ok()) {
            self.escalated_min_executable_scripts = n;
        }
        self
    }

    /// KYVELIX-WKA119 — the two knobs added by the total-executable re-base:
    /// the volume-only JIT arm and the template (no own app code) demotion.
    /// Kept separate from [`Self::with_str_overrides`] so every pre-WKA119
    /// caller keeps its exact positional signature.
    pub fn with_extended_overrides(
        mut self,
        escalated_big_total: Option<&str>,
        template_1p_max: Option<&str>,
    ) -> Self {
        if let Some(n) = escalated_big_total.and_then(|v| v.trim().parse::<u64>().ok()) {
            self.escalated_big_total_script_bytes = n;
        }
        if let Some(n) = template_1p_max.and_then(|v| v.trim().parse::<u64>().ok()) {
            self.template_first_party_max_bytes = n;
        }
        self
    }

    /// The decision rule (first match wins):
    ///
    /// 1. weight rule did **not** fire, but the document is thin (chars and
    ///    ratio both below the tier-0 gate mirrors), carries **no** recognized
    ///    hydration payload, and ships `>= thin_executable_script_bytes` of
    ///    **total** executable JS (`1p + 3p`) with at least one script →
    ///    [`HeavyJsVerdict::ThinHeavy`];
    /// 2. weight fired **and** a recognized hydration payload
    ///    `>= payload_demote_bytes` is present → [`HeavyJsVerdict::DemotedPayload`];
    /// 3. weight fired **and** the served text already satisfies the gate
    ///    mirrors → [`HeavyJsVerdict::DemotedSufficientText`];
    /// 4. weight fired → [`HeavyJsVerdict::HeavyWeight`];
    /// 5. otherwise [`HeavyJsVerdict::NotHeavy`].
    ///
    /// An [`PageProfile::unknown`] profile can only produce (4) or (5) — i.e.
    /// exactly the W728A decision.
    pub fn verdict(
        &self,
        weight: &HeavyJsThresholds,
        hints: &SelectionHints,
        profile: &PageProfile,
    ) -> HeavyJsVerdict {
        if !self.enabled {
            return if weight.is_heavy(hints) {
                HeavyJsVerdict::HeavyWeight
            } else {
                HeavyJsVerdict::NotHeavy
            };
        }
        let known = profile.is_known();
        let sufficient_text = known
            && profile.visible_text_bytes >= self.min_sufficient_text_bytes
            && profile.text_ratio_per_mille() >= self.min_sufficient_ratio_per_mille;
        let payload = known
            && self.payload_demote_bytes > 0
            && profile.hydration_payload_bytes >= self.payload_demote_bytes;
        if weight.is_heavy(hints) {
            if payload {
                return HeavyJsVerdict::DemotedPayload;
            }
            if sufficient_text {
                return HeavyJsVerdict::DemotedSufficientText;
            }
            return HeavyJsVerdict::HeavyWeight;
        }
        // Not heavy by weight: the one false-negative shape worth paying JSC for.
        // A payload-shaped document is excluded here too — its text comes from
        // the JSON, so no engine is needed (youtube: 1,063 KiB of script, 0
        // visible text, `ytInitialData`).
        if !sufficient_text
            && !payload
            && profile.total_executable_script_bytes() >= self.thin_executable_script_bytes
            && (hints.has_module || hints.script_count > 0)
        {
            return HeavyJsVerdict::ThinHeavy;
        }
        HeavyJsVerdict::NotHeavy
    }

    /// The JS budget that goes with `verdict` (see [`BudgetPolicy`]).
    pub fn budget(&self, verdict: HeavyJsVerdict, profile: Option<&PageProfile>) -> BudgetPolicy {
        match verdict {
            HeavyJsVerdict::HeavyWeight => BudgetPolicy {
                nav_deadline_ms: self.heavy_nav_deadline_ms,
                plateau_floor_chars: self.plateau_floor_chars,
                script_budget_bytes: profile
                    .map(|p| p.total_executable_script_bytes())
                    .unwrap_or(0),
                first_party_script_budget_bytes: profile
                    .map(|p| p.first_party_script_bytes)
                    .unwrap_or(0),
                class: BudgetClass::FrameStorm,
                source: BudgetSource::HeavyJs,
            },
            HeavyJsVerdict::ThinHeavy => BudgetPolicy {
                nav_deadline_ms: self.thin_nav_deadline_ms,
                plateau_floor_chars: self.plateau_floor_chars,
                script_budget_bytes: profile
                    .map(|p| p.total_executable_script_bytes())
                    .unwrap_or(0),
                first_party_script_budget_bytes: profile
                    .map(|p| p.first_party_script_bytes)
                    .unwrap_or(0),
                class: BudgetClass::Escalated,
                source: BudgetSource::ThinHeavy,
            },
            HeavyJsVerdict::DemotedPayload
            | HeavyJsVerdict::DemotedSufficientText
            | HeavyJsVerdict::DemotedGateSkipped => BudgetPolicy {
                // The page is expected to skip page JS: arm no JS deadline
                // (0 == off, the same convention as `nav_deadline_budget_ms`).
                nav_deadline_ms: 0,
                plateau_floor_chars: self.plateau_floor_chars,
                script_budget_bytes: 0,
                first_party_script_budget_bytes: 0,
                class: BudgetClass::Skip,
                source: BudgetSource::SkipLikely,
            },
            // Escalated but on the lean engine: keep the normal escalation
            // deadline (QuickJS is fast enough at this JS volume).
            HeavyJsVerdict::DemotedLowVolume | HeavyJsVerdict::NotHeavy => BudgetPolicy::DEFAULT,
        }
    }

    /// KYVELIX-WKA110 (WKA107): does this *escalated* document carry enough
    /// executable JS to amortise the JIT engine's per-navigation world build?
    ///
    /// Measured (WKA107 §3): JSC pays `world_build` 1,295–1,703 ms per
    /// navigation (dom-prelude 803–1,193) against QuickJS' one-off 222–354 ms,
    /// so the JIT only wins when the escalated JS work is large — aliexpress
    /// (1p 169 KiB + 3p, 18 executable scripts) JSC 13,040 ms vs QJS
    /// 24,121 ms, versus github (170 KiB over 5 scripts) QJS 1,880 ms vs JSC
    /// 2,951 ms.
    ///
    /// **KYVELIX-WKA119 — the byte arm is TOTAL executable bytes (`1p + 3p`).**
    /// Ownership is not workload: discuss.python.org serves 34 KiB of its own
    /// script and 272 KiB of a third-party app bundle, and the old 1p-only bar
    /// demoted it to the interpreter for **+70 %** time on byte-identical text
    /// (WKA118 §4). Rule, in order:
    ///
    /// 1. `total >= escalated_big_total_script_bytes` (224 KiB) → worth it on
    ///    volume alone (a big bundle split over few `<script>` tags is still a
    ///    big bundle);
    /// 2. `total < escalated_min_total_script_bytes` (160 KiB) → not worth it;
    /// 3. `executable_scripts < escalated_min_executable_scripts` (10) → not
    ///    worth it (github: 170 KiB in 5 tags — mostly inline/template code);
    /// 4. `first_party_script_bytes < template_first_party_max_bytes` (16 KiB)
    ///    → not worth it: the document ships no app code of its own, so this is
    ///    a template page whose third-party bundles are widgets — the only
    ///    surviving use of the 1p/3p split.
    ///
    /// Steps 2–4 are relative to the *document*, so a page with a genuinely
    /// large workload always keeps the JIT whatever host serves its bundles.
    pub fn escalated_volume_worth_jit(&self, profile: &PageProfile) -> bool {
        if !profile.is_known() {
            return false;
        }
        let total = profile.total_executable_script_bytes();
        if self.escalated_big_total_script_bytes > 0
            && total >= self.escalated_big_total_script_bytes
        {
            return true;
        }
        if total < self.escalated_min_total_script_bytes {
            return false;
        }
        if profile.executable_scripts < self.escalated_min_executable_scripts {
            return false;
        }
        if self.template_first_party_max_bytes > 0
            && profile.first_party_script_bytes < self.template_first_party_max_bytes
        {
            return false;
        }
        true
    }

    /// KYVELIX-WKA110 (WKA107): the verdict **after** the tier-0 sufficiency
    /// gate has run — the decision the host should make at the gate boundary
    /// instead of before world creation.
    ///
    /// * [`Tier0Gate::Skipped`] → [`HeavyJsVerdict::DemotedGateSkipped`]:
    ///   **always** the lean engine. The page's JS never runs, so the JIT
    ///   engine can only cost a world build (vercel 1,912→330 ms, usa.gov
    ///   1,992→493 ms, WKA107 §3).
    /// * [`Tier0Gate::Escalated`] → [`HeavyJsVerdict::HeavyWeight`] /
    ///   [`HeavyJsVerdict::ThinHeavy`] when the document carries enough
    ///   executable JS ([`Self::escalated_volume_worth_jit`]), else
    ///   [`HeavyJsVerdict::DemotedLowVolume`] (github −36 % with QuickJS).
    ///   Without a profile the weight rule alone decides (the pre-WKA110
    ///   behaviour, for callers that cannot measure the document).
    /// * [`Tier0Gate::Unknown`] → the document-only model
    ///   ([`Self::verdict`]).
    pub fn verdict_after_gate(
        &self,
        weight: &HeavyJsThresholds,
        hints: &SelectionHints,
        profile: &PageProfile,
        gate: Tier0Gate,
    ) -> HeavyJsVerdict {
        match gate {
            Tier0Gate::Unknown => self.verdict(weight, hints, profile),
            Tier0Gate::Skipped => HeavyJsVerdict::DemotedGateSkipped,
            Tier0Gate::Escalated => {
                if !self.enabled {
                    return if weight.is_heavy(hints) {
                        HeavyJsVerdict::HeavyWeight
                    } else {
                        HeavyJsVerdict::NotHeavy
                    };
                }
                // The gate has established that page JS *must* run, so the
                // document skip-mirrors (payload / sufficient text) are moot:
                // an escalated page is judged on how much JS it will run.
                let known = profile.is_known();
                let sufficient_text = known
                    && profile.visible_text_bytes >= self.min_sufficient_text_bytes
                    && profile.text_ratio_per_mille() >= self.min_sufficient_ratio_per_mille;
                let thin_bundle = !sufficient_text
                    && profile.total_executable_script_bytes() >= self.thin_executable_script_bytes
                    && (hints.has_module || hints.script_count > 0);
                let jit_shaped = weight.is_heavy(hints) || thin_bundle;
                if !jit_shaped {
                    return HeavyJsVerdict::NotHeavy;
                }
                if !known {
                    // No measurement: keep the weight-rule answer (W728A).
                    return HeavyJsVerdict::HeavyWeight;
                }
                if self.escalated_volume_worth_jit(profile) {
                    if weight.is_heavy(hints) {
                        HeavyJsVerdict::HeavyWeight
                    } else {
                        HeavyJsVerdict::ThinHeavy
                    }
                } else {
                    HeavyJsVerdict::DemotedLowVolume
                }
            }
        }
    }
}

impl Default for HeavyJsModel {
    fn default() -> Self {
        Self::measured_defaults()
    }
}

/// KYVELIX-WKA110 — master switch for the weight+profile model.
pub const HEAVY_JS_MODEL_ENV: &str = "KYVELIX_HEAVY_JS_MODEL";
/// KYVELIX-WKA110 — payload-demotion threshold (bytes).
pub const HEAVY_JS_MODEL_PAYLOAD_ENV: &str = "KYVELIX_HEAVY_JS_PAYLOAD_BYTES";
/// KYVELIX-WKA110 — tier-0 text-gate mirror (visible-text bytes).
pub const HEAVY_JS_MODEL_TEXT_ENV: &str = "KYVELIX_HEAVY_JS_TEXT_BYTES";
/// KYVELIX-WKA110 — tier-0 ratio-gate mirror (per-mille).
pub const HEAVY_JS_MODEL_RATIO_ENV: &str = "KYVELIX_HEAVY_JS_TEXT_RATIO";
/// KYVELIX-WKA110 — thin-heavy script threshold (bytes; the thin **total**
/// executable bar since WKA119 — name kept for ops compatibility).
pub const HEAVY_JS_MODEL_1P_ENV: &str = "KYVELIX_HEAVY_JS_1P_BYTES";
/// KYVELIX-WKA110 — heavy-document JS deadline (ms).
pub const HEAVY_JS_MODEL_DEADLINE_ENV: &str = "KYVELIX_HEAVY_JS_DEADLINE_MS";
/// KYVELIX-WKA119 — escalated JIT bar on **total** executable bytes (1p+3p).
pub const HEAVY_JS_MODEL_ESC_TOTAL_ENV: &str = "KYVELIX_HEAVY_JS_ESCALATED_TOTAL_BYTES";
/// KYVELIX-WKA110 — pre-WKA119 name of [`HEAVY_JS_MODEL_ESC_TOTAL_ENV`]
/// (still read as an alias).
pub const HEAVY_JS_MODEL_ESC_1P_ENV: &str = "KYVELIX_HEAVY_JS_ESCALATED_1P_BYTES";
/// KYVELIX-WKA119 — volume-only JIT arm: total executable bytes.
pub const HEAVY_JS_MODEL_ESC_BIG_TOTAL_ENV: &str = "KYVELIX_HEAVY_JS_ESCALATED_BIG_TOTAL_BYTES";
/// KYVELIX-WKA119 — template demotion: first-party bytes below which the page
/// ships no app code of its own (`0` disables).
pub const HEAVY_JS_MODEL_TEMPLATE_1P_ENV: &str = "KYVELIX_HEAVY_JS_TEMPLATE_1P_MAX_BYTES";
/// KYVELIX-WKA110 — escalated JIT bar: executable script count.
pub const HEAVY_JS_MODEL_ESC_SCRIPTS_ENV: &str = "KYVELIX_HEAVY_JS_ESCALATED_SCRIPTS";

/// KYVELIX-W728A — master switch for the heavy-JS auto engine switch.
pub const HEAVY_JS_ENV: &str = "KYVELIX_HEAVY_JS";
/// KYVELIX-W728A — script-byte threshold for the heavy-JS auto switch.
pub const HEAVY_JS_BYTES_ENV: &str = "KYVELIX_HEAVY_JS_BYTES";
/// KYVELIX-W728A — script-count threshold for the heavy-JS auto switch.
pub const HEAVY_JS_SCRIPTS_ENV: &str = "KYVELIX_HEAVY_JS_SCRIPTS";

/// Hard-failure classification for runtime fallback (KYVELIX-W127A).
///
/// The selector only ever falls back on a *hard* engine failure — one the
/// page could not have caught and recovered from inside its own script.
/// Ordinary JS exceptions (a `TypeError` from page code, an uncaught
/// `throw`) are NOT hard failures: they are normal page behaviour and must
/// never move a tab onto another engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ErrorKind {
    /// Eval deadline / interrupt budget exceeded
    /// (`InternalError: interrupted`, `JsError::Timeout`/`Interrupted`).
    Deadline,
    /// Stack exhaustion that is not catchable in-page — the guard trips
    /// outside JS execution (parse/compile), or the overflow escapes the
    /// eval uncaught.
    StackOverflow,
    /// Engine heap cap exceeded (`out of memory`).
    Oom,
    /// Internal engine failure (dead isolate/runtime, FFI or thread error).
    Internal,
}

impl ErrorKind {
    /// Short stable label for logs.
    pub fn as_str(self) -> &'static str {
        match self {
            ErrorKind::Deadline => "deadline",
            ErrorKind::StackOverflow => "stack-overflow",
            ErrorKind::Oom => "oom",
            ErrorKind::Internal => "internal",
        }
    }

    /// Classify an engine-agnostic [`JsError`] into a hard-failure kind.
    ///
    /// Returns `None` for ordinary JS exceptions — the ones a page can
    /// catch (or that are simply its own bugs). Those never trigger a
    /// fallback.
    pub fn from_js_error(err: &JsError) -> Option<ErrorKind> {
        match err {
            JsError::Timeout | JsError::Interrupted => Some(ErrorKind::Deadline),
            JsError::Exception { name, message, .. } => {
                let msg = message.to_ascii_lowercase();
                if msg.contains("out of memory") {
                    Some(ErrorKind::Oom)
                } else if msg.contains("interrupted") {
                    // QuickJS raises the deadline/interrupt as an
                    // InternalError; V8 surfaces it as a plain Error.
                    Some(ErrorKind::Deadline)
                } else if (name == "RangeError" || name == "InternalError") && msg.contains("stack")
                {
                    Some(ErrorKind::StackOverflow)
                } else {
                    None
                }
            }
            JsError::Engine(msg) => {
                let msg = msg.to_ascii_lowercase();
                if msg.contains("out of memory") {
                    Some(ErrorKind::Oom)
                } else if msg.contains("stack") {
                    Some(ErrorKind::StackOverflow)
                } else {
                    // A dead isolate / FFI / thread failure is internal.
                    Some(ErrorKind::Internal)
                }
            }
        }
    }

    /// Classify a free-form error string (the legacy
    /// [`BackendSelector::record_failure`] path, and host-side messages).
    ///
    /// Returns `None` when the text carries no hard-failure signal; the
    /// legacy entry point treats that as [`ErrorKind::Internal`] so its
    /// "any failure may fall back" behaviour is preserved.
    pub fn from_message(msg: &str) -> Option<ErrorKind> {
        let msg = msg.to_ascii_lowercase();
        if msg.contains("out of memory") || msg.contains("oom") {
            Some(ErrorKind::Oom)
        } else if msg.contains("interrupted") || msg.contains("deadline") || msg.contains("timeout")
        {
            Some(ErrorKind::Deadline)
        } else if msg.contains("stack overflow") || msg.contains("maximum call stack") {
            Some(ErrorKind::StackOverflow)
        } else {
            None
        }
    }
}

/// Runtime-fallback policy: what the selector does when a context on the
/// primary backend hits a hard failure (KYVELIX-W127A).
///
/// The default is [`FallbackPolicy::Off`] — the single-engine default
/// behaviour is unchanged, and a hard failure is reported to the host
/// as-is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FallbackPolicy {
    /// No runtime fallback (default).
    #[default]
    Off,
    /// A hard failure on QuickJS re-runs the work on the V8 backend, when
    /// `backend-v8` is compiled in (and initialized) in this process.
    /// Without the feature the policy is inert (no fallback target).
    QuickJsToV8,
}

impl FallbackPolicy {
    /// Is any fallback configured?
    pub fn is_enabled(self) -> bool {
        !matches!(self, FallbackPolicy::Off)
    }

    /// The backend this policy falls back *to*, or `None` when off.
    ///
    /// Availability (compiled in, initialized) is NOT checked here — that
    /// is [`BackendSelector::available`]'s job, applied by
    /// [`BackendSelector::fallback_target_for`].
    pub fn target_backend(self) -> Option<BackendKind> {
        match self {
            FallbackPolicy::Off => None,
            FallbackPolicy::QuickJsToV8 => Some(BackendKind::V8),
        }
    }

    /// Short stable label for logs.
    pub fn as_str(self) -> &'static str {
        match self {
            FallbackPolicy::Off => "off",
            FallbackPolicy::QuickJsToV8 => "quickjs-failure->v8",
        }
    }
}

/// One origin-pattern → backend rule from a backend map file
/// (`--backend-map`, or `<profile_dir>/backend-map.json`).
///
/// Pattern syntax (matched against the URL being loaded):
/// - `*` — every URL
/// - `example.com` — exactly that host
/// - `*.example.com` — that host and any subdomain
/// - `example.com:8080` — host + explicit port
/// - `https://example.com` / `https://example.com:8443` — exact origin
/// - `https://*.example.com` — scheme + host-or-subdomain
///
/// The most specific matching rule wins (exact origin > scheme+wildcard >
/// host:port > host > `*.host` > `*`); ties go to file order.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct BackendMapRule {
    pub pattern: String,
    pub backend: BackendKind,
}

/// A parsed backend map: origin patterns → backend, consulted per URL.
///
/// File format (JSON) — either an object or a bare array of rules:
/// ```json
/// {
///   "default": "quickjs",
///   "rules": [
///     { "pattern": "*.bun-app.test", "backend": "bun" },
///     { "pattern": "https://wasm.example.com", "backend": "v8" },
///     { "pattern": "*.speed-critical.test", "backend": "jsc" }
///   ]
/// }
/// ```
/// `default` is optional and must be `"quickjs"` (the map's catch-all is
/// pinned to the always-built fallback engine; use `--js-backend` to force a
/// different engine process-wide — KYVELIX-W295A: with no rule and no force
/// the selector's own default is JSC on a `backend-jsc` build).
/// See `docs/backend-map.example.json`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BackendMap {
    pub rules: Vec<BackendMapRule>,
}

/// Serde shape of the map file (object form).
#[derive(serde::Deserialize)]
struct BackendMapFile {
    default: Option<String>,
    rules: Option<Vec<BackendMapRule>>,
}

impl BackendMap {
    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    /// Parse a backend map from a JSON string (object or bare-array form).
    pub fn from_json_str(s: &str) -> Result<Self, String> {
        // Bare array form: [ { "pattern": ..., "backend": ... }, ... ]
        if let Ok(rules) = serde_json::from_str::<Vec<BackendMapRule>>(s) {
            return Ok(Self { rules });
        }
        let file: BackendMapFile =
            serde_json::from_str(s).map_err(|e| format!("invalid backend map JSON: {e}"))?;
        if let Some(default) = &file.default {
            match BackendKind::from_str(default) {
                Some(BackendKind::QuickJS) => {}
                Some(other) => {
                    return Err(format!(
                        "backend map \"default\" must be \"quickjs\" (got \"{}\"); \
                         use --js-backend to force a process-wide backend",
                        other.as_str()
                    ))
                }
                None => {
                    return Err(format!(
                        "backend map \"default\" is not a backend name: {default}"
                    ))
                }
            }
        }
        let rules = file.rules.unwrap_or_default();
        for rule in &rules {
            if rule.pattern.trim().is_empty() {
                return Err("backend map rule with empty pattern".to_string());
            }
        }
        Ok(Self { rules })
    }

    /// Load and parse a backend map file.
    pub fn load_file(path: impl AsRef<Path>) -> Result<Self, String> {
        let path = path.as_ref();
        let text = std::fs::read_to_string(path)
            .map_err(|e| format!("cannot read backend map {}: {e}", path.display()))?;
        Self::from_json_str(&text).map_err(|e| format!("{}: {e}", path.display()))
    }

    /// Resolve the backend for `url`: most specific matching rule wins.
    pub fn resolve(&self, url: &str) -> Option<BackendKind> {
        let (scheme, host, port) = url_parts(url);
        let mut best: Option<(u8, usize, BackendKind)> = None; // (specificity, file order, backend)
        for (idx, rule) in self.rules.iter().enumerate() {
            if let Some((spec, backend)) =
                match_rule(rule, scheme.as_deref(), host.as_deref(), port)
            {
                let replace = match &best {
                    None => true,
                    Some((b_spec, b_idx, _)) => spec > *b_spec || (spec == *b_spec && idx < *b_idx),
                };
                if replace {
                    best = Some((spec, idx, backend));
                }
            }
        }
        best.map(|(_, _, b)| b)
    }

    /// A representative URL for a pattern — used for boot-log self-checks of
    /// each rule's resolved decision.
    pub fn example_url(pattern: &str) -> String {
        let p = pattern.trim();
        if p.contains("://") {
            format!("{p}/")
        } else if p == "*" {
            "https://example.invalid/".to_string()
        } else {
            format!("https://{p}/")
        }
    }
}

/// Split a URL into (scheme, host, effective port) for pattern matching.
/// Non-hierarchical URLs (about:blank, data:…) yield no host.
fn url_parts(url: &str) -> (Option<String>, Option<String>, Option<u16>) {
    match url::Url::parse(url) {
        Ok(u) => {
            let scheme = u.scheme().to_string();
            let host = u.host_str().map(|h| h.to_ascii_lowercase());
            let port = u.port_or_known_default();
            (Some(scheme), host, port)
        }
        Err(_) => (None, None, None),
    }
}

/// Does `rule.pattern` match the given URL parts? Returns (specificity, backend).
///
/// Specificity: exact origin (5) > scheme + `*.host` (4) > host:port (3) >
/// exact host (2) > `*.host` (1) > `*` (0). Host comparison is
/// case-insensitive; the URL's effective port (default port filled in) is
/// compared when the pattern carries one.
fn match_rule(
    rule: &BackendMapRule,
    scheme: Option<&str>,
    host: Option<&str>,
    port: Option<u16>,
) -> Option<(u8, BackendKind)> {
    let p = rule.pattern.trim().to_ascii_lowercase();
    let (pat_scheme, pat_rest) = match p.split_once("://") {
        Some((s, rest)) => (Some(s.to_string()), rest.to_string()),
        None => (None, p.clone()),
    };
    if let Some(ps) = &pat_scheme {
        match scheme {
            Some(s) if s == ps => {}
            _ => return None,
        }
    }
    let (pat_host, pat_port) = match pat_rest.split_once(':') {
        Some((h, port_s)) => (h.to_string(), port_s.parse::<u16>().ok()),
        None => (pat_rest.clone(), None),
    };
    let spec = if pat_host == "*" && pat_port.is_none() && pat_scheme.is_none() {
        0 // matches every URL, host or not
    } else {
        let host = host?;
        if pat_host == "*" {
            // "*" with a port or scheme: any host, port/scheme must match
        } else if let Some(suffix) = pat_host.strip_prefix("*.") {
            if !(host == suffix || host.ends_with(&format!(".{suffix}"))) {
                return None;
            }
        } else if host != pat_host {
            return None;
        }
        if let Some(pp) = pat_port {
            if port != Some(pp) {
                return None;
            }
        }
        if pat_scheme.is_some() {
            if pat_host.starts_with("*.") {
                4
            } else {
                5
            }
        } else if pat_host == "*" {
            0
        } else if pat_host.starts_with("*.") {
            1
        } else if pat_port.is_some() {
            3
        } else {
            2
        }
    };
    Some((spec, rule.backend))
}

/// Origin string of a URL (`scheme://host[:port]`), used as the stickiness
/// key and for the origin-list hints. Non-hierarchical URLs (about:blank,
/// data:…) fall back to the URL itself.
pub fn origin_of_url(url: &str) -> String {
    match url::Url::parse(url) {
        Ok(u) => match u.host_str() {
            // `port()` (not `port_or_known_default()`): default ports are
            // normalized away by the url crate, matching Chrome's origin
            // serialization (`https://example.com`, not `…:443`).
            Some(host) => match u.port() {
                Some(p) => format!("{}://{}:{}", u.scheme(), host, p),
                None => format!("{}://{}", u.scheme(), host),
            },
            None => url.to_string(),
        },
        Err(_) => url.to_string(),
    }
}

/// Configuration for backend selection.
#[derive(Debug, Clone, Default)]
pub struct SelectorConfig {
    /// Force a specific backend (overrides all other logic).
    pub force_backend: Option<BackendKind>,
    /// Enable runtime fallback from QuickJS to V8 on failure.
    ///
    /// Legacy boolean switch — the boolean shorthand of
    /// [`Self::fallback_policy`] (`true` == [`FallbackPolicy::QuickJsToV8`]).
    /// Kept so existing callers (and `--enable-fallback`-style config) keep
    /// working unchanged; the structured policy wins when both are set.
    pub enable_fallback: bool,
    /// KYVELIX-W127A: structured runtime-fallback policy. Default
    /// [`FallbackPolicy::Off`] — a hard failure is reported to the host
    /// as-is, exactly like before.
    pub fallback_policy: FallbackPolicy,
    /// List of origins known to be WASM-heavy (prefer V8).
    pub wasm_heavy_origins: Vec<String>,
    /// List of origins known to need Node APIs (prefer Node).
    pub node_api_origins: Vec<String>,
    /// List of origins known to need Bun APIs (`Bun.*`) — prefer Bun.
    pub bun_api_origins: Vec<String>,
    /// KYVELIX-W72A: per-URL origin-pattern → backend map (`--backend-map`).
    /// Consulted after `force_backend`, before stickiness and the origin
    /// lists. Rules naming a backend that is not compiled in fall back to
    /// the default with a one-time warning.
    pub backend_map: BackendMap,
    /// Whether to detect Node API usage from code (require, node:* imports).
    ///
    /// KYVELIX-W251A: consulted only by the code-aware entry points
    /// ([`BackendSelector::for_url_with_code`] / [`BackendSelector::select_for_url_with_code`]
    /// and their `_decision` siblings); the URL-only entry points never read
    /// script source. Off by default — the heuristics are deliberately
    /// conservative and a host opts in explicitly.
    pub detect_node_api: bool,
    /// Whether to detect WASM usage from code.
    ///
    /// Same contract as [`Self::detect_node_api`]: opt-in, consulted only by
    /// the `*_with_code` entry points.
    pub detect_wasm: bool,
    /// KYVELIX-W281A: workload profile preset — the documented `speed` vs
    /// `memory` engine choice (`speed` → JSC, `memory`/`scale` → QuickJS).
    ///
    /// `None` (the default) means no preset: selection behaves exactly as
    /// before. Consulted after `force_backend` and the backend map, before
    /// the sticky record and the automatic hints; availability-gated like
    /// every other automatic override. See [`WorkloadProfile`].
    pub workload_profile: Option<WorkloadProfile>,
    /// KYVELIX-W728A: heavy-JS auto-switch thresholds (QuickJS → JSC for
    /// JS-heavy documents). Defaults to the W726A envelope (200 KiB / 20
    /// scripts) with the switch enabled; environment overrides
    /// (`KYVELIX_HEAVY_JS*`) are merged in when the selector is built.
    /// Consulted only by the hint-aware entry points, right before the
    /// default step; availability-gated like every other automatic override.
    pub heavy_js: HeavyJsThresholds,
    /// KYVELIX-WKA110: the weight+profile hint model — payload/text demotion
    /// and the thin-heavy boost, plus the [`BudgetPolicy`] published on every
    /// decision. Defaults to [`HeavyJsModel::measured_defaults`];
    /// `KYVELIX_HEAVY_JS_MODEL*` env overrides are merged in when the selector
    /// is built.
    pub heavy_js_model: HeavyJsModel,
}

impl SelectorConfig {
    /// The effective runtime-fallback policy: a non-`Off`
    /// `fallback_policy` is authoritative; the legacy `enable_fallback`
    /// boolean remains its shorthand (`true` == `QuickJsToV8`), so a
    /// config that only sets the boolean keeps working unchanged.
    pub fn effective_fallback_policy(&self) -> FallbackPolicy {
        if self.fallback_policy != FallbackPolicy::Off {
            self.fallback_policy
        } else if self.enable_fallback {
            FallbackPolicy::QuickJsToV8
        } else {
            FallbackPolicy::Off
        }
    }
}

/// Selection decision with reasoning for logging.
#[derive(Debug, Clone)]
pub struct SelectionDecision {
    pub backend: BackendKind,
    pub reason: SelectionReason,
    pub origin: String,
    pub timestamp: Instant,
    /// KYVELIX-W127A: the backend this decision falls back to on a hard
    /// failure, per the active [`FallbackPolicy`] and what is compiled in
    /// this process. `None` when fallback is off, when no fallback backend
    /// is available, or when the decision already runs on the fallback
    /// backend.
    pub fallback_backend: Option<BackendKind>,
    /// KYVELIX-WKA110: the JS budget recommended for this decision
    /// ([`BudgetPolicy::DEFAULT`] when no hint evidence exists).
    pub budget: BudgetPolicy,
    /// KYVELIX-WKA110 (WKA107): the tier-0 gate state this decision was made
    /// under ([`Tier0Gate::Unknown`] on the pre-gate entry points).
    pub gate: Tier0Gate,
}

impl SelectionDecision {
    /// Seam-level fallback query (KYVELIX-W127A): the backend to re-run on
    /// after a hard failure of `error_kind` on this decision's backend, or
    /// `None` when the policy maps nothing.
    ///
    /// This is the API a host calls when an eval fails hard:
    /// ```ignore
    /// match decision.fallback(ErrorKind::from_js_error(&err)?) {
    ///     Some(BackendKind::V8) => { /* re-create the context on V8 */ }
    ///     None => { /* report the failure as-is */ }
    /// }
    /// ```
    pub fn fallback(&self, error_kind: ErrorKind) -> Option<BackendKind> {
        let target = self.fallback_backend?;
        // Every ErrorKind is a hard failure by construction (see
        // `ErrorKind::from_js_error`); matched explicitly so a future
        // non-fallbackable variant fails closed instead of silently
        // retrying on the secondary engine.
        match error_kind {
            ErrorKind::Deadline
            | ErrorKind::StackOverflow
            | ErrorKind::Oom
            | ErrorKind::Internal => {}
        }
        debug!(
            "runtime fallback: {:?} on {} -> {} (origin {})",
            error_kind,
            self.backend.as_str(),
            target.as_str(),
            self.origin
        );
        Some(target)
    }
}

/// Reason for backend selection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SelectionReason {
    /// Default choice — the build default (KYVELIX-W295A: JSC when
    /// `backend-jsc` is compiled in and working, QuickJS otherwise).
    Default,
    /// Forced by config flag.
    Forced,
    /// Origin is in WASM-heavy list.
    WasmHeavyOrigin,
    /// Origin is in Node API list.
    NodeApiOrigin,
    /// Origin is in Bun API list.
    BunApiOrigin,
    /// KYVELIX-W72A: URL matched a `--backend-map` origin pattern.
    BackendMap,
    /// WASM detected in page code.
    WasmDetected,
    /// Node API (require/node:*) detected in page code.
    NodeApiDetected,
    /// Sticky per-origin selection from previous decision.
    Sticky,
    /// KYVELIX-W281A: workload profile preset (`speed` → JSC,
    /// `memory`/`scale` → QuickJS). See [`WorkloadProfile`].
    WorkloadProfile,
    /// KYVELIX-W408A: extraction/scraping mode default — QuickJS eager
    /// bytecode when `KYVELIX_EXTRACTION_MODE` is truthy and JSC is not
    /// explicitly opted in. See [`EXTRACTION_MODE_ENV`].
    ExtractionMode,
    /// KYVELIX-W728A: HTML-weight hints exceeded the heavy-JS threshold, so
    /// the document is routed to JSC (the JIT speed backend). See
    /// [`SelectionHints`] / [`HeavyJsThresholds`].
    HeavyJs,
    /// KYVELIX-WKA110: the document is thin (both tier-0 gate mirrors fail)
    /// but ships a big **first-party** bundle — the escalate-then-burn-the-
    /// deadline shape — so it is routed to JSC. See
    /// [`HeavyJsVerdict::ThinHeavy`].
    ThinHeavyJs,
    /// KYVELIX-WKA110: the weight rule fired but the document predicts a
    /// tier-0/payload **skip** (recognized hydration payload, or served text
    /// already over the tier-0 gate), so the decision is the lean default
    /// engine. `backend` is the default (QuickJS in extraction mode, the build
    /// default otherwise); only the *reason* records that a JSC escalation was
    /// considered and deliberately not paid for.
    HeavyJsDemoted,
    /// KYVELIX-WKA110 (WKA107): the tier-0 sufficiency gate **skipped** page
    /// JS for this navigation, so the JIT engine would only have paid a world
    /// build. `backend` is the lean engine.
    GateSkipped,
    /// KYVELIX-WKA110 (WKA107): the engine chosen *before* the tier-0 gate —
    /// always the lean engine, because a page that the gate then skips must
    /// not have paid a JIT world build. Revised at the gate boundary with
    /// [`BackendSelector::select_for_url_after_gate`].
    Provisional,
    /// Fallback after QuickJS failure.
    Fallback,
}

/// KYVELIX-W408A — extraction/scraping lifecycle mode environment switch.
///
/// Mirrors the CDP extraction lifecycle gate (`crates/cdp/src/dispatch.rs`
/// `extraction_mode`): any non-empty value except `0` / `false` enables
/// extraction mode. In extraction mode the selector's plain default
/// backend is QuickJS (the lower-RSS eager-bytecode scraping backend);
/// JSC stays available via explicit `--js-backend jsc`, a backend-map
/// rule, the `speed` workload profile, or [`EXTRACTION_JSC_ENV`].
pub const EXTRACTION_MODE_ENV: &str = "KYVELIX_EXTRACTION_MODE";

/// KYVELIX-W408A — env opt-in that keeps JSC as the default backend even
/// when extraction mode is active (A/B measurement / compute-heavy
/// scraping). Explicit `--js-backend jsc` also opts in.
pub const EXTRACTION_JSC_ENV: &str = "KYVELIX_EXTRACTION_JSC";

/// Is extraction/scraping mode active? (same predicate as CDP's lifecycle
/// gate: non-empty and not `0` / `false`.)
pub fn extraction_mode_enabled() -> bool {
    match std::env::var_os(EXTRACTION_MODE_ENV) {
        None => false,
        Some(value) => {
            let value = value.to_string_lossy();
            !value.is_empty() && value != "0" && value != "false"
        }
    }
}

/// Has JSC been opted into as the extraction-mode default?
fn extraction_jsc_opt_in() -> bool {
    match std::env::var_os(EXTRACTION_JSC_ENV) {
        None => false,
        Some(value) => {
            let value = value.to_string_lossy();
            !(value.is_empty()
                || value == "0"
                || value.eq_ignore_ascii_case("false")
                || value.eq_ignore_ascii_case("off")
                || value.eq_ignore_ascii_case("no"))
        }
    }
}

/// KYVELIX-W541A: cap on per-origin stickiness records; oldest-used entries
/// are evicted on insert/update so long-lived browsers cannot accumulate one
/// record per origin seen forever.
pub const MAX_ORIGIN_RECORDS: usize = 1024;

/// Per-origin stickiness record.
#[derive(Debug, Clone)]
struct OriginRecord {
    backend: BackendKind,
    reason: SelectionReason,
    selected_at: Instant,
    failure_count: u32,
    last_failure: Option<Instant>,
    last_used: Instant,
}

/// KYVELIX-C10: may the JSC backend be handed a page whose text depends on its
/// own JavaScript?
///
/// C6/C9 measured that a page's script never reaches the extracted text on a
/// JSC route (`escalating-shell.html` 22 → 1 char, `example.com` 917 → 158,
/// `f1.html` 745 → 121 chars on `fdf46541`), so JSC is refused for
/// page-script work until the build in hand passes the 14-fixture + 13-site
/// parity suite: `KYVELIX_JSC_PAGE_SCRIPT=1` opts such a build back in.
///
/// Free function (no `backend-jsc` cfg) because the CDP routing hook that
/// enforces it must compile in every build.
pub fn jsc_page_script_capable() -> bool {
    std::env::var_os("KYVELIX_JSC_PAGE_SCRIPT").is_some_and(|v| v == "1")
}

/// Backend selector with per-origin stickiness and fallback tracking.
pub struct BackendSelector {
    config: SelectorConfig,
    /// Per-origin selection stickiness map.
    origins: Arc<Mutex<HashMap<String, OriginRecord>>>,
    /// KYVELIX-W72A: backends already warned about as unavailable (map rules
    /// naming a backend that is not compiled in) — warn once per kind.
    warned_unavailable: Mutex<HashSet<BackendKind>>,
    /// KYVELIX-W728A: resolved heavy-JS thresholds (config defaults merged
    /// with `KYVELIX_HEAVY_JS*` env overrides at construction).
    heavy_js: HeavyJsThresholds,
    /// KYVELIX-WKA110: resolved weight+profile model (config defaults merged
    /// with `KYVELIX_HEAVY_JS_MODEL*` env overrides at construction).
    heavy_js_model: HeavyJsModel,
    /// Available engines (lazy-initialized).
    quickjs_engine: Arc<QuickJsEngine>,
    #[cfg(feature = "backend-v8")]
    v8_engine: Option<Arc<V8Engine>>,
    #[cfg(not(feature = "backend-v8"))]
    #[allow(dead_code)]
    v8_engine: (),
    #[cfg(feature = "backend-node")]
    node_engine: Option<Arc<NodeEngine>>,
    #[cfg(not(feature = "backend-node"))]
    #[allow(dead_code)]
    node_engine: (),
    #[cfg(feature = "backend-bun")]
    bun_engine: Option<Arc<BunEngine>>,
    #[cfg(not(feature = "backend-bun"))]
    #[allow(dead_code)]
    bun_engine: (),
    /// KYVELIX-W88B: AOT engine (feature `backend-aot`). Constructing it
    /// cannot fail (no native init), so `Some` whenever the feature is on.
    #[cfg(feature = "backend-aot")]
    aot_engine: Option<Arc<AotEngine>>,
    #[cfg(not(feature = "backend-aot"))]
    #[allow(dead_code)]
    aot_engine: (),
    /// KYVELIX-W279A-FU: real JavaScriptCore engine (feature
    /// `backend-jsc`). Construction runs a smoke evaluation against the
    /// linked system library, so `None` means "compiled in but the linked
    /// library is broken" — the availability gate then reports JSC
    /// unavailable and every automatic override (and the default decision
    /// itself, KYVELIX-W295A) falls back to QuickJS.
    #[cfg(feature = "backend-jsc")]
    jsc_engine: Option<Arc<JscEngine>>,
    #[cfg(not(feature = "backend-jsc"))]
    #[allow(dead_code)]
    jsc_engine: (),
}

/// Process-wide selector installed at boot ([`BackendSelector::install_global`]).
///
/// KYVELIX-W72A: lets the CDP dispatch hook reach the selector through a clean
/// jsrt API (`jsrt::selector::BackendSelector::global()`) without any engine
/// type crossing the seam or any dispatcher signature change.
static GLOBAL_SELECTOR: OnceLock<Arc<BackendSelector>> = OnceLock::new();

impl BackendSelector {
    /// Create a new backend selector with the given configuration.
    pub fn new(config: SelectorConfig) -> Result<Self, String> {
        let quickjs_engine = Arc::new(QuickJsEngine);

        // KYVELIX-W728A: merge `KYVELIX_HEAVY_JS*` env overrides into the
        // configured thresholds once, so per-navigation decisions stay cheap.
        let config_heavy_js = config.heavy_js.with_env_overrides();
        // KYVELIX-WKA110: same for the weight+profile model.
        let config_heavy_js_model = config.heavy_js_model.with_env_overrides();

        #[cfg(feature = "backend-v8")]
        let v8_engine = V8Engine::new().ok().map(Arc::new);
        #[cfg(not(feature = "backend-v8"))]
        let v8_engine = ();

        #[cfg(feature = "backend-node")]
        let node_engine = NodeEngine::new().ok().map(Arc::new);
        #[cfg(not(feature = "backend-node"))]
        let node_engine = ();

        #[cfg(feature = "backend-bun")]
        let bun_engine = BunEngine::new().ok().map(Arc::new);
        #[cfg(not(feature = "backend-bun"))]
        let bun_engine = ();

        // KYVELIX-W88B: the AOT engine has no fallible native init — it is
        // `Some` exactly when the feature is compiled in.
        #[cfg(feature = "backend-aot")]
        let aot_engine = Some(Arc::new(AotEngine::new()));
        #[cfg(not(feature = "backend-aot"))]
        let aot_engine = ();

        // KYVELIX-W279A-FU: the JSC engine's construction is a smoke
        // evaluation against the linked system library — `None` means the
        // library is broken, which the availability gate reports.
        #[cfg(feature = "backend-jsc")]
        let jsc_engine = JscEngine::new().ok().map(Arc::new);
        #[cfg(not(feature = "backend-jsc"))]
        let jsc_engine = ();

        // Warn if forced backend is not available
        #[cfg(feature = "backend-v8")]
        {
            if let Some(BackendKind::V8) = config.force_backend {
                // KYVELIX-W255A: with the skeleton the engine always
                // constructs, so "forced but unavailable" now means "the
                // native V8 platform is not initialized in this build"
                // rather than "not compiled in".
                if !v8_engine.as_ref().is_some_and(|e| e.is_initialized()) {
                    warn!("V8 backend forced but not initialized (native V8 platform unavailable in this build); falling back to QuickJS");
                }
            }
        }
        #[cfg(feature = "backend-node")]
        {
            if let Some(BackendKind::Node) = config.force_backend {
                if node_engine.is_none() {
                    warn!("Node backend forced but not compiled (enable 'backend-node' feature)");
                }
            }
        }
        #[cfg(feature = "backend-bun")]
        {
            if let Some(BackendKind::Bun) = config.force_backend {
                if bun_engine.is_none() {
                    warn!("Bun backend forced but not compiled (enable 'backend-bun' feature)");
                }
            }
        }
        #[cfg(not(feature = "backend-bun"))]
        {
            if let Some(BackendKind::Bun) = config.force_backend {
                warn!("Bun backend forced but not compiled (enable 'backend-bun' feature)");
            }
        }
        #[cfg(not(feature = "backend-aot"))]
        {
            if let Some(BackendKind::Aot) = config.force_backend {
                warn!("AOT backend forced but not compiled (enable 'backend-aot' feature)");
            }
        }
        #[cfg(feature = "backend-jsc")]
        {
            if let Some(BackendKind::Jsc) = config.force_backend {
                if !jsc_engine.as_ref().is_some_and(|e| e.is_initialized()) {
                    warn!("JSC backend forced but the linked system JavaScriptCore failed its smoke evaluation; falling back to QuickJS");
                }
            }
        }
        #[cfg(not(feature = "backend-jsc"))]
        {
            if let Some(BackendKind::Jsc) = config.force_backend {
                warn!("JSC backend forced but not compiled (enable 'backend-jsc' feature; it links the system javascriptcoregtk-4.1)");
            }
        }

        Ok(Self {
            config,
            origins: Arc::new(Mutex::new(HashMap::new())),
            warned_unavailable: Mutex::new(HashSet::new()),
            heavy_js: config_heavy_js,
            heavy_js_model: config_heavy_js_model,
            quickjs_engine,
            v8_engine,
            node_engine,
            bun_engine,
            aot_engine,
            jsc_engine,
        })
    }

    /// The configured backend map (`--backend-map`), for boot-time logging
    /// and inspection.
    pub fn backend_map(&self) -> &BackendMap {
        &self.config.backend_map
    }

    /// KYVELIX-W728A: the resolved heavy-JS thresholds in effect for this
    /// selector (config defaults merged with `KYVELIX_HEAVY_JS*` env
    /// overrides). For boot logs / inspection.
    pub fn heavy_js_thresholds(&self) -> HeavyJsThresholds {
        self.heavy_js
    }

    /// KYVELIX-WKA110: the resolved weight+profile model in effect (config
    /// defaults merged with `KYVELIX_HEAVY_JS_MODEL*` env overrides). For boot
    /// logs / inspection / measurement harnesses.
    pub fn heavy_js_model(&self) -> HeavyJsModel {
        self.heavy_js_model
    }

    /// Install this selector as the process-wide global (called once at boot).
    /// Returns false if a global was already installed.
    pub fn install_global(selector: Arc<BackendSelector>) -> bool {
        GLOBAL_SELECTOR.set(selector).is_ok()
    }

    /// The process-wide selector installed at boot, if any.
    pub fn global() -> Option<Arc<BackendSelector>> {
        GLOBAL_SELECTOR.get().cloned()
    }

    /// Is `backend` compiled in AND initialized in this process?
    ///
    /// KYVELIX-W72A: `--js-backend auto` may only pick e.g. Bun when the
    /// `backend-bun` feature is compiled in; otherwise the decision falls
    /// back to the build default ([`Self::default_backend`]).
    pub fn available(&self, backend: BackendKind) -> bool {
        match backend {
            BackendKind::QuickJS => true,
            BackendKind::V8 => {
                #[cfg(feature = "backend-v8")]
                {
                    // KYVELIX-W255A: compiled in AND initialized. The
                    // skeleton engine constructs but never initializes (the
                    // real `v8` crate is not linked yet), so this is
                    // `false` until the native backend lands — every
                    // automatic V8 override then falls back to QuickJS.
                    self.v8_engine.as_ref().is_some_and(|e| e.is_initialized())
                }
                #[cfg(not(feature = "backend-v8"))]
                {
                    false
                }
            }
            BackendKind::Node => {
                #[cfg(feature = "backend-node")]
                {
                    self.node_engine.is_some()
                }
                #[cfg(not(feature = "backend-node"))]
                {
                    false
                }
            }
            BackendKind::Bun => {
                #[cfg(feature = "backend-bun")]
                {
                    self.bun_engine.is_some()
                }
                #[cfg(not(feature = "backend-bun"))]
                {
                    false
                }
            }
            // KYVELIX-W88B: the AOT engine is available exactly when the
            // feature is compiled in (construction never fails).
            BackendKind::Aot => {
                #[cfg(feature = "backend-aot")]
                {
                    self.aot_engine.is_some()
                }
                #[cfg(not(feature = "backend-aot"))]
                {
                    false
                }
            }
            // KYVELIX-W279A-FU: compiled in AND the linked system library
            // passed its smoke evaluation.
            BackendKind::Jsc => {
                #[cfg(feature = "backend-jsc")]
                {
                    self.jsc_engine.as_ref().is_some_and(|e| e.is_initialized())
                }
                #[cfg(not(feature = "backend-jsc"))]
                {
                    false
                }
            }
        }
    }

    /// KYVELIX-W295A (user directive 2026-12-11): the engine a plain
    /// default decision lands on in **this** build.
    ///
    /// * `backend-jsc` compiled in AND the linked system JavaScriptCore
    ///   passed its smoke evaluation → [`BackendKind::Jsc`] — JavaScriptCore
    ///   is the default engine of the shipped binary.
    /// * otherwise → [`BackendKind::QuickJS`], the always-built fallback
    ///   (a QuickJS-only or static build never names an engine it cannot
    ///   run).
    ///
    /// This is the last step of [`Self::decide_for`]: `force_backend`, the
    /// `--backend-map`, the workload preset and the automatic hints all
    /// outrank it. QuickJS stays compiled in every build and is reachable
    /// explicitly with `--js-backend quickjs` (or a `quickjs` map rule).
    pub fn default_backend(&self) -> BackendKind {
        if cfg!(feature = "backend-jsc") && self.available(BackendKind::Jsc) {
            BackendKind::Jsc
        } else {
            BackendKind::QuickJS
        }
    }

    /// KYVELIX-W72A: pure per-URL backend decision — the API the CDP dispatch
    /// hook calls at target creation / navigation (one marked site in
    /// `crates/cdp/src/dispatch.rs`):
    ///
    /// ```ignore
    /// let backend = match jsrt::selector::BackendSelector::global() {
    ///     Some(sel) => sel.for_url(url),
    ///     None => jsrt::selector::BackendKind::QuickJS,
    /// };
    /// ```
    ///
    /// Decision order: `force_backend` → backend map (`--backend-map`) →
    /// workload profile preset (KYVELIX-W281A) → sticky per-origin record →
    /// origin hint lists → the build default (KYVELIX-W295A: JSC when
    /// `backend-jsc` is compiled in and working, QuickJS otherwise). Does
    /// NOT record stickiness (a pure query; use [`Self::select_for_url`] when
    /// the decision should be recorded). Logs the selection at info level
    /// whenever it is not the plain default.
    pub fn for_url(&self, url: &str) -> BackendKind {
        self.for_url_decision(url).backend
    }

    /// KYVELIX-W251A: like [`Self::for_url`] but also consults the opt-in
    /// code detectors (`detect_wasm` / `detect_node_api`) against `code` —
    /// the script source the context is about to run. A WASM indicator
    /// selects V8 (`SelectionReason::WasmDetected`), a Node-API indicator
    /// selects Node (`SelectionReason::NodeApiDetected`), each still gated on
    /// the backend being compiled in. Configured origin hints, the backend
    /// map and `force_backend` all outrank the heuristic.
    pub fn for_url_with_code(&self, url: &str, code: &str) -> BackendKind {
        self.for_url_decision_with_code(url, code).backend
    }

    /// KYVELIX-W728A: like [`Self::for_url`] but consults the HTML-weight
    /// [`SelectionHints`] — a *heavy* document routes to JSC (the JIT speed
    /// backend) when `backend-jsc` is available. Pure query (no stickiness
    /// recording). This is the API the CDP commit hook calls after the
    /// document body is parsed (see the module-level hook spec).
    pub fn for_url_with_hints(&self, url: &str, hints: &SelectionHints) -> BackendKind {
        self.for_url_decision_with_hints(url, hints).backend
    }

    /// KYVELIX-WKA110: hints **plus** the escalation [`PageProfile`] — the
    /// full model (payload/text demotion, thin-heavy boost, budget policy).
    /// Pure query; this is the entry point a host should call once it can
    /// measure the document (one scan → `SelectionHints` + `PageProfile`).
    pub fn for_url_with_profile(
        &self,
        url: &str,
        hints: &SelectionHints,
        profile: &PageProfile,
    ) -> BackendKind {
        self.for_url_decision_with_profile(url, hints, profile)
            .backend
    }

    /// Like [`Self::for_url`] but returns the full decision (reason included),
    /// still without recording stickiness.
    pub fn for_url_decision(&self, url: &str) -> SelectionDecision {
        let origin = origin_of_url(url);
        let decision = self.decide_for(&origin, url, None, None, None, Tier0Gate::Unknown, false);
        self.note_decision(url, &decision);
        decision
    }

    /// KYVELIX-W251A: [`Self::for_url_decision`] with the code detectors
    /// consulted (see [`Self::for_url_with_code`]). Pure — no stickiness.
    pub fn for_url_decision_with_code(&self, url: &str, code: &str) -> SelectionDecision {
        let origin = origin_of_url(url);
        let decision = self.decide_for(
            &origin,
            url,
            Some(code),
            None,
            None,
            Tier0Gate::Unknown,
            false,
        );
        self.note_decision(url, &decision);
        decision
    }

    /// KYVELIX-W728A: [`Self::for_url_decision`] with the heavy-JS hints
    /// consulted (see [`Self::for_url_with_hints`]). Pure — no stickiness.
    ///
    /// KYVELIX-WKA110: no [`PageProfile`], so the demotion/boost arms of
    /// [`HeavyJsModel`] cannot fire — the decision is exactly the W728A one
    /// (weight rule only), with the [`BudgetPolicy`] attached.
    pub fn for_url_decision_with_hints(
        &self,
        url: &str,
        hints: &SelectionHints,
    ) -> SelectionDecision {
        let origin = origin_of_url(url);
        let decision = self.decide_for(
            &origin,
            url,
            None,
            Some(hints),
            None,
            Tier0Gate::Unknown,
            false,
        );
        self.note_decision(url, &decision);
        decision
    }

    /// KYVELIX-WKA110: [`Self::for_url_decision`] with hints **and** the
    /// escalation profile consulted. Pure — no stickiness.
    pub fn for_url_decision_with_profile(
        &self,
        url: &str,
        hints: &SelectionHints,
        profile: &PageProfile,
    ) -> SelectionDecision {
        let origin = origin_of_url(url);
        let decision = self.decide_for(
            &origin,
            url,
            None,
            Some(hints),
            Some(profile),
            Tier0Gate::Unknown,
            false,
        );
        self.note_decision(url, &decision);
        decision
    }

    /// KYVELIX-WKA110 (WKA107): the **pre-gate** decision — the engine a target
    /// should run *before* the tier-0 sufficiency gate has decided whether page
    /// JS is needed at all.
    ///
    /// This is deliberately the lean engine (QuickJS in extraction mode, the
    /// build default otherwise): WKA107 measured that JSC rebuilds its JS world
    /// **per navigation** (1,295–1,703 ms, dom-prelude 803–1,193) while QuickJS
    /// builds once per target (222–354 ms), so paying the JIT engine before the
    /// gate costs 72–88 % of nav time on every page the gate then skips.
    /// Explicit config (`force_backend`, `--backend-map`, workload profile) and
    /// a recorded runtime fallback still win.
    ///
    /// Pure — no stickiness recording. Revise with
    /// [`Self::for_url_decision_after_gate`] once the gate has run.
    pub fn for_url_decision_provisional(&self, url: &str) -> SelectionDecision {
        let origin = origin_of_url(url);
        let mut decision =
            self.decide_for(&origin, url, None, None, None, Tier0Gate::Unknown, false);
        if matches!(
            decision.reason,
            SelectionReason::Default | SelectionReason::ExtractionMode
        ) {
            decision.reason = SelectionReason::Provisional;
        }
        self.note_decision(url, &decision);
        decision
    }

    /// KYVELIX-WKA110 (WKA107): the **post-gate** decision — call this at the
    /// tier-0 gate boundary (after the gate, before page JS runs) with the gate
    /// outcome. `Skipped` always stays on the lean engine; `Escalated` only
    /// pays the JIT engine when the document carries enough executable JS to
    /// amortise its world build ([`HeavyJsModel::escalated_volume_worth_jit`]).
    /// Pure — no stickiness recording.
    pub fn for_url_decision_after_gate(
        &self,
        url: &str,
        hints: &SelectionHints,
        profile: &PageProfile,
        gate: Tier0Gate,
    ) -> SelectionDecision {
        let origin = origin_of_url(url);
        let decision = self.decide_for(&origin, url, None, Some(hints), Some(profile), gate, false);
        self.note_decision(url, &decision);
        decision
    }

    /// Log a non-default decision at info level (shared by the `for_url*`
    /// entry points so URL-only and code-aware queries log identically).
    ///
    /// KYVELIX-W295A: "the plain default" is the build default
    /// ([`Self::default_backend`]) with reason [`SelectionReason::Default`] —
    /// on a JSC build that is the common case and must stay silent, so the
    /// log keeps meaning "something overrode the default".
    fn note_decision(&self, url: &str, decision: &SelectionDecision) {
        let plain_build_default = decision.backend == self.default_backend()
            && decision.reason == SelectionReason::Default;
        let plain_extraction_default = decision.backend == BackendKind::QuickJS
            && decision.reason == SelectionReason::ExtractionMode;
        // KYVELIX-WKA110: the provisional pre-gate choice is the common case in
        // extraction mode — keep it off the info log (debug! below).
        let plain_provisional = decision.reason == SelectionReason::Provisional;
        if plain_provisional {
            debug!(
                "JS engine selected (provisional, pre-gate): {} for {}",
                decision.backend.as_str(),
                url
            );
            return;
        }
        if !plain_build_default && !plain_extraction_default {
            info!(
                "JS engine selected: {} (reason: {:?}) for {}",
                decision.backend.as_str(),
                decision.reason,
                url
            );
        }
    }

    /// KYVELIX-W72A: full per-URL selection with stickiness recording and the
    /// engine instance — for callers that create a context for the URL.
    pub fn select_for_url(&self, url: &str) -> (SelectionDecision, Arc<dyn JsEngine>) {
        let origin = origin_of_url(url);
        let decision = self.decide_for(&origin, url, None, None, None, Tier0Gate::Unknown, true);
        let engine = self.engine_for(decision.backend);
        (decision, engine)
    }

    /// KYVELIX-W251A: [`Self::select_for_url`] with the code detectors
    /// consulted (see [`Self::for_url_with_code`]). Records stickiness like
    /// the URL-only form.
    pub fn select_for_url_with_code(
        &self,
        url: &str,
        code: &str,
    ) -> (SelectionDecision, Arc<dyn JsEngine>) {
        let origin = origin_of_url(url);
        let decision = self.decide_for(
            &origin,
            url,
            Some(code),
            None,
            None,
            Tier0Gate::Unknown,
            true,
        );
        let engine = self.engine_for(decision.backend);
        (decision, engine)
    }

    /// KYVELIX-W728A: [`Self::select_for_url`] with the HTML-weight hints
    /// consulted. This is the CDP commit-hook entry point (after body parse,
    /// before world creation). Records stickiness like the URL-only form.
    pub fn select_for_url_with_hints(
        &self,
        url: &str,
        hints: &SelectionHints,
    ) -> (SelectionDecision, Arc<dyn JsEngine>) {
        let origin = origin_of_url(url);
        let decision = self.decide_for(
            &origin,
            url,
            None,
            Some(hints),
            None,
            Tier0Gate::Unknown,
            true,
        );
        let engine = self.engine_for(decision.backend);
        (decision, engine)
    }

    /// KYVELIX-WKA110: [`Self::select_for_url`] with hints **and** the
    /// escalation profile consulted — the full weight+profile model, so the
    /// returned decision carries the [`BudgetPolicy`] the host should apply.
    /// Records stickiness like the URL-only form.
    pub fn select_for_url_with_profile(
        &self,
        url: &str,
        hints: &SelectionHints,
        profile: &PageProfile,
    ) -> (SelectionDecision, Arc<dyn JsEngine>) {
        let origin = origin_of_url(url);
        let decision = self.decide_for(
            &origin,
            url,
            None,
            Some(hints),
            Some(profile),
            Tier0Gate::Unknown,
            true,
        );
        let engine = self.engine_for(decision.backend);
        (decision, engine)
    }

    /// KYVELIX-WKA110 (WKA107): [`Self::select_for_url`] revised at the tier-0
    /// gate boundary — the engine a target should switch to **after** the gate
    /// says `Skipped` / `Escalated`. Records stickiness like the URL-only form.
    /// A host applies it by retiring the live world when the engine differs
    /// (the W728A hook's step 3 retirement path), so the next evaluation
    /// rebuilds on the gate-chosen engine.
    pub fn select_for_url_after_gate(
        &self,
        url: &str,
        hints: &SelectionHints,
        profile: &PageProfile,
        gate: Tier0Gate,
    ) -> (SelectionDecision, Arc<dyn JsEngine>) {
        let origin = origin_of_url(url);
        let decision = self.decide_for(&origin, url, None, Some(hints), Some(profile), gate, true);
        let engine = self.engine_for(decision.backend);
        (decision, engine)
    }

    /// Select a backend for the given origin and URL.
    ///
    /// Returns the selected backend kind and the engine instance.
    pub fn select(&self, origin: &str, url: &str) -> (BackendKind, Arc<dyn JsEngine>) {
        let decision = self.decide_for(origin, url, None, None, None, Tier0Gate::Unknown, true);
        let engine = self.engine_for(decision.backend);
        (decision.backend, engine)
    }

    /// Select a backend and return the decision details (for logging).
    pub fn select_with_decision(
        &self,
        origin: &str,
        url: &str,
    ) -> (SelectionDecision, Arc<dyn JsEngine>) {
        let decision = self.decide_for(origin, url, None, None, None, Tier0Gate::Unknown, true);
        let engine = self.engine_for(decision.backend);
        (decision, engine)
    }

    /// Internal decision logic. `code` is the optional script source the
    /// context is about to run (consulted by the opt-in code detectors;
    /// `None` for the URL-only entry points). `record` controls stickiness
    /// recording (`for_url` queries without recording; `select*` record).
    ///
    /// Decision order (first match wins):
    /// 1. `force_backend` — explicit user intent, never availability-gated.
    /// 2. `--backend-map` origin patterns (config).
    /// 3. KYVELIX-W281A: workload profile preset (`speed` → JSC,
    ///    `memory`/`scale` → QuickJS) — availability-gated.
    /// 4. Sticky per-origin record (including a recorded runtime fallback).
    /// 5. WASM-heavy origin list → V8.
    /// 6. Node-API origin list → Node.
    /// 6b. Bun-API origin list → Bun.
    /// 6c. Code detectors → V8 / Node (opt-in, `*_with_code` only).
    /// 6d. KYVELIX-W728A: heavy-JS [`SelectionHints`] → JSC
    ///    (hint-aware entry points only; availability-gated). A memory
    ///    workload profile still pins QuickJS (step 3 returns first).
    /// 7. KYVELIX-W295A: the build default — JSC when `backend-jsc` is
    ///    compiled in and its linked library works, QuickJS otherwise
    ///    ([`Self::default_backend`]).
    ///
    /// Steps 3-6d are *automatic* overrides and go through
    /// [`Self::hint_backend`]: they only win when the target backend is
    /// compiled in AND initialized. A hint whose backend is absent is skipped
    /// (warned once per kind) and the decision falls through — ending on the
    /// build default rather than naming an engine the process cannot run.
    ///
    /// `hints` is `Some` only on the hint-aware entry points. When it is set,
    /// ordinary (non-`Fallback`) stickiness is skipped so a per-document
    /// heavy-JS decision is never masked by a previous light decision for the
    /// same origin; a recorded runtime *fallback* still wins (step 4) so an
    /// origin that hard-failed stays on its fallback engine.
    fn decide_for(
        &self,
        origin: &str,
        url: &str,
        code: Option<&str>,
        hints: Option<&SelectionHints>,
        profile: Option<&PageProfile>,
        gate: Tier0Gate,
        record: bool,
    ) -> SelectionDecision {
        let mk = |backend, reason| SelectionDecision {
            backend,
            reason,
            origin: origin.to_string(),
            timestamp: Instant::now(),
            // KYVELIX-W127A: every decision carries its fallback target
            // (policy- and availability-gated), so a host that hits a hard
            // failure can ask the decision itself instead of re-deriving it.
            fallback_backend: self.fallback_target_for(backend),
            // KYVELIX-WKA110: the default budget; the hint-aware path replaces
            // it with the policy derived from the heavy-JS verdict.
            budget: BudgetPolicy::DEFAULT,
            gate,
        };
        // 1. Check forced backend
        if let Some(forced) = self.config.force_backend {
            // KYVELIX-C9: an explicit override still wins, because that is what
            // forcing means (W255A) and the tests pin it. What it may not do is
            // fail silently: if the host cannot run the backend, say so once
            // here, and the world-build seam in dispatch rebuilds on the default
            // engine rather than serving the text from before the page's
            // JavaScript ran.
            if !self.available(forced) {
                let mut warned = self.warned_unavailable.lock().unwrap();
                if warned.insert(forced) {
                    warn!(
                        "backend '{}' forced but not available on this host; \
                         the JS world will fall back to the default engine",
                        forced.as_str()
                    );
                }
            }
            let decision = mk(forced, SelectionReason::Forced);
            if record {
                self.record_decision(origin, &decision);
            }
            return decision;
        }

        // 2. KYVELIX-W72A: check the backend map (`--backend-map` origin
        //    patterns) — config wins over stickiness. A rule naming a
        //    backend that is not compiled in falls through to the default
        //    (warn once per kind).
        if let Some(mapped) = self.config.backend_map.resolve(url) {
            if self.available(mapped) {
                let decision = mk(mapped, SelectionReason::BackendMap);
                if record {
                    self.record_decision(origin, &decision);
                }
                return decision;
            }
            let mut warned = self.warned_unavailable.lock().unwrap();
            if warned.insert(mapped) {
                warn!(
                    "backend map selects '{}' for {} but that backend is not compiled in; using the default",
                    mapped.as_str(),
                    url
                );
            }
        }

        // 3. KYVELIX-W281A: workload profile preset (`speed` → JSC,
        //    `memory`/`scale` → QuickJS). Explicit process-wide config
        //    (force_backend, --backend-map) still wins; the preset outranks
        //    stickiness and the automatic hints, so a `memory` profile pins
        //    QuickJS even for a WASM-heavy origin. Availability-gated like
        //    every other automatic override: `speed` on a build without
        //    `backend-jsc` warns once and falls through.
        if let Some(profile) = self.config.workload_profile {
            if let Some(backend) = self.hint_backend(profile.preferred_backend()) {
                let decision = mk(backend, SelectionReason::WorkloadProfile);
                if record {
                    self.record_decision(origin, &decision);
                }
                return decision;
            }
        }

        // 4. Check sticky per-origin selection
        {
            let mut origins = self.origins.lock().unwrap();
            if let Some(record_) = origins.get_mut(origin) {
                record_.last_used = Instant::now();
                // KYVELIX-W127A: an origin that already fell back stays on
                // the fallback backend. Without this the flip recorded by
                // `record_failure*` was re-derived away by the very next
                // `for_url` (the fall-through below re-runs the config
                // rules, which land on the QuickJS default), so a fallback
                // would never survive a navigation.
                if record_.reason == SelectionReason::Fallback {
                    return mk(record_.backend, SelectionReason::Fallback);
                }
                // If we've had failures, consider fallback
                let failing = record_.failure_count > 0
                    && self.config.effective_fallback_policy().is_enabled();
                // KYVELIX-W728A: on the hint path, ordinary stickiness is
                // bypassed — script weight is per-document, so a
                // previously-light origin must still be able to escalate to
                // JSC on a heavy navigation. Fall through to the automatic
                // hints below (a recorded *Fallback* already returned above).
                if !failing && hints.is_none() {
                    return mk(record_.backend, SelectionReason::Sticky);
                }
            }
        }

        // 5. Check configured WASM-heavy origins
        if self
            .config
            .wasm_heavy_origins
            .iter()
            .any(|o| origin.contains(o))
        {
            if let Some(v8) = self.hint_backend(BackendKind::V8) {
                let decision = mk(v8, SelectionReason::WasmHeavyOrigin);
                if record {
                    self.record_decision(origin, &decision);
                }
                return decision;
            }
        }

        // 6. Check configured Node API origins
        if self
            .config
            .node_api_origins
            .iter()
            .any(|o| origin.contains(o))
        {
            if let Some(node) = self.hint_backend(BackendKind::Node) {
                let decision = mk(node, SelectionReason::NodeApiOrigin);
                if record {
                    self.record_decision(origin, &decision);
                }
                return decision;
            }
        }

        // 6b. Check configured Bun API origins.
        if self
            .config
            .bun_api_origins
            .iter()
            .any(|o| origin.contains(o))
        {
            if let Some(bun) = self.hint_backend(BackendKind::Bun) {
                let decision = mk(bun, SelectionReason::BunApiOrigin);
                if record {
                    self.record_decision(origin, &decision);
                }
                return decision;
            }
        }

        // 6c. KYVELIX-W251A: code-level detection (opt-in via `detect_wasm` /
        //     `detect_node_api`). Consulted after the configured origin lists:
        //     explicit per-origin config outranks a heuristic reading of the
        //     script text. Same availability gate as the hint lists.
        if let Some(code) = code {
            if self.config.detect_wasm && self.detect_wasm_in_code(code) {
                if let Some(v8) = self.hint_backend(BackendKind::V8) {
                    let decision = mk(v8, SelectionReason::WasmDetected);
                    if record {
                        self.record_decision(origin, &decision);
                    }
                    return decision;
                }
            }
            if self.config.detect_node_api && self.detect_node_api_in_code(code) {
                if let Some(node) = self.hint_backend(BackendKind::Node) {
                    let decision = mk(node, SelectionReason::NodeApiDetected);
                    if record {
                        self.record_decision(origin, &decision);
                    }
                    return decision;
                }
            }
        }

        // 6d. KYVELIX-W728A / KYVELIX-WKA110: heavy-JS hints → JSC (the JIT
        //     speed backend), refined by the [`PageProfile`] escalation
        //     evidence. Only consulted by the hint-aware entry points
        //     (`hints` is `Some`). Explicit config (force/map) and the
        //     WASM/Node/Bun origin + code hints above all outrank it; a
        //     `memory` workload profile returned at step 3, so it pins QuickJS
        //     here too.
        //
        //     WKA110 precedence inside this step: measurement (payload or
        //     tier-0 text mirrors) *demotes* a weight-rule escalation to the
        //     lean default; a thin document with a big first-party bundle
        //     *boosts* to JSC even under the weight rule. Both JSC arms are
        //     availability-gated (a build without `backend-jsc` warns once and
        //     falls through to the default).
        if let Some(h) = hints {
            let profile_copy = profile.copied().unwrap_or_else(PageProfile::unknown);
            let verdict =
                self.heavy_js_model
                    .verdict_after_gate(&self.heavy_js, h, &profile_copy, gate);
            match verdict {
                HeavyJsVerdict::HeavyWeight | HeavyJsVerdict::ThinHeavy => {
                    if let Some(jsc) = self.hint_backend(BackendKind::Jsc) {
                        let reason = if verdict == HeavyJsVerdict::ThinHeavy {
                            SelectionReason::ThinHeavyJs
                        } else {
                            SelectionReason::HeavyJs
                        };
                        let mut decision = mk(jsc, reason);
                        decision.budget = self.heavy_js_model.budget(verdict, Some(&profile_copy));
                        debug!(
                            "heavy-JS verdict {} (gate {}) for {} -> {} (budget {} ms)",
                            verdict.as_str(),
                            gate.as_str(),
                            url,
                            jsc.as_str(),
                            decision.budget.nav_deadline_ms
                        );
                        if record {
                            self.record_decision(origin, &decision);
                        }
                        return decision;
                    }
                }
                verdict if verdict.is_demoted() => {
                    // Never pay the JIT engine here: either the document
                    // predicts a tier-0/payload skip, the gate already skipped
                    // page JS, or the escalated JS is too small to amortise the
                    // JIT world build. Record *why*.
                    let backend = if extraction_mode_enabled() && !extraction_jsc_opt_in() {
                        BackendKind::QuickJS
                    } else {
                        self.default_backend()
                    };
                    let reason = if verdict == HeavyJsVerdict::DemotedGateSkipped {
                        SelectionReason::GateSkipped
                    } else {
                        SelectionReason::HeavyJsDemoted
                    };
                    let mut decision = mk(backend, reason);
                    decision.budget = self.heavy_js_model.budget(verdict, Some(&profile_copy));
                    debug!(
                        "heavy-JS verdict {} (gate {}) for {} -> {} (page JS not worth the JIT)",
                        verdict.as_str(),
                        gate.as_str(),
                        url,
                        backend.as_str()
                    );
                    if record {
                        self.record_decision(origin, &decision);
                    }
                    return decision;
                }
                _ => {}
            }
        }

        // 7. KYVELIX-W295A (user directive 2026-12-11): default to the build
        //    default — JavaScriptCore when `backend-jsc` is compiled in and
        //    the linked system library works, QuickJS (the always-built
        //    fallback) otherwise. Availability-gated so a broken JSC link
        //    silently degrades to QuickJS instead of naming an engine the
        //    process cannot run.
        //
        //    KYVELIX-W408A (user directive): in extraction/scraping mode
        //    the plain default is QuickJS eager bytecode instead (JSC
        //    stays opt-in via force_backend / backend-map / workload
        //    profile / KYVELIX_EXTRACTION_JSC=1; all of those are checked
        //    before this step). Explicit user config still outranks it.
        let (backend, reason) = if extraction_mode_enabled() && !extraction_jsc_opt_in() {
            (BackendKind::QuickJS, SelectionReason::ExtractionMode)
        } else {
            (self.default_backend(), SelectionReason::Default)
        };
        let decision = mk(backend, reason);
        if record {
            self.record_decision(origin, &decision);
        }
        decision
    }

    /// KYVELIX-W251A: availability gate for the *automatic* overrides — the
    /// origin hint lists (WASM/Node/Bun) and the code detectors.
    ///
    /// Returns `Some(backend)` when it is compiled in AND initialized in this
    /// process; otherwise the hint is skipped, warned about once per kind
    /// (sharing the backend map's warn-once set), and the caller falls
    /// through to the next rule — ending on the build default
    /// ([`Self::default_backend`]).
    ///
    /// `force_backend` deliberately does NOT go through here: it is explicit
    /// user intent, so its decision is recorded as-is and `engine_for` hands
    /// out a safe engine (with a warning) instead.
    fn hint_backend(&self, backend: BackendKind) -> Option<BackendKind> {
        if self.available(backend) {
            return Some(backend);
        }
        let mut warned = self.warned_unavailable.lock().unwrap();
        if warned.insert(backend) {
            warn!(
                "backend hint selects '{}' but that backend is not compiled in; using the default",
                backend.as_str()
            );
        }
        None
    }

    /// Evict oldest-used origin records down to [`MAX_ORIGIN_RECORDS`].
    fn trim_origins_locked(origins: &mut HashMap<String, OriginRecord>) {
        while origins.len() > MAX_ORIGIN_RECORDS {
            let Some(oldest) = origins
                .iter()
                .min_by_key(|(_, r)| r.last_used)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            origins.remove(&oldest);
        }
    }

    /// Record a selection decision for stickiness.
    fn record_decision(&self, origin: &str, decision: &SelectionDecision) {
        let mut origins = self.origins.lock().unwrap();
        let now = Instant::now();
        origins.insert(
            origin.to_string(),
            OriginRecord {
                backend: decision.backend,
                reason: decision.reason.clone(),
                selected_at: decision.timestamp,
                failure_count: 0,
                last_failure: None,
                last_used: now,
            },
        );
        Self::trim_origins_locked(&mut origins);
        debug!(
            "Backend selected for origin '{}': {} (reason: {:?})",
            origin,
            decision.backend.as_str(),
            decision.reason
        );
    }

    /// Get the engine instance for a backend kind.
    ///
    /// KYVELIX-W251A: never panics. The decision layer (`decide_for` /
    /// `hint_backend`) already gates every automatic override on
    /// availability, so the only way to reach an unavailable backend here is
    /// an explicit `force_backend` (or a direct call) — and even then the
    /// caller gets a working QuickJS engine plus a log line instead of a
    /// panic on the request path. `BackendSelector::new` warns once at boot
    /// when a forced backend is not compiled in.
    pub fn engine_for(&self, backend: BackendKind) -> Arc<dyn JsEngine> {
        match backend {
            BackendKind::QuickJS => self.quickjs_engine.clone(),
            BackendKind::V8 => {
                #[cfg(feature = "backend-v8")]
                {
                    // KYVELIX-W255A: hand out the V8 engine only when the
                    // native platform is initialized; the skeleton (feature
                    // on, native V8 absent) falls back to QuickJS instead
                    // of returning an engine that cannot create runtimes.
                    match self.v8_engine.clone() {
                        Some(e) if e.is_initialized() => e,
                        _ => {
                            debug!(
                                "V8 backend unavailable (not initialized); falling back to QuickJS"
                            );
                            self.quickjs_engine.clone()
                        }
                    }
                }
                #[cfg(not(feature = "backend-v8"))]
                {
                    debug!("V8 backend selected but not compiled; falling back to QuickJS");
                    self.quickjs_engine.clone()
                }
            }
            BackendKind::Node => {
                #[cfg(feature = "backend-node")]
                {
                    match self.node_engine.clone() {
                        Some(e) => e,
                        None => {
                            debug!("Node backend unavailable (not initialized); falling back to QuickJS");
                            self.quickjs_engine.clone()
                        }
                    }
                }
                #[cfg(not(feature = "backend-node"))]
                {
                    debug!("Node backend selected but not compiled; falling back to QuickJS");
                    self.quickjs_engine.clone()
                }
            }
            BackendKind::Bun => {
                #[cfg(feature = "backend-bun")]
                {
                    match self.bun_engine.clone() {
                        Some(e) => e,
                        None => {
                            warn!("Bun backend failed to initialize; falling back to QuickJS");
                            self.quickjs_engine.clone()
                        }
                    }
                }
                #[cfg(not(feature = "backend-bun"))]
                {
                    warn!("Bun backend selected but not compiled; falling back to QuickJS");
                    self.quickjs_engine.clone()
                }
            }
            // KYVELIX-W88B: route to the AOT engine when compiled in; the
            // selector never hands out a backend that is not available (the
            // decide_for / available gates run first), so the fallback here
            // is the belt-and-braces path for a direct engine_for call.
            BackendKind::Aot => {
                #[cfg(feature = "backend-aot")]
                {
                    match self.aot_engine.clone() {
                        Some(e) => e,
                        None => {
                            warn!("AOT backend unavailable; falling back to QuickJS");
                            self.quickjs_engine.clone()
                        }
                    }
                }
                #[cfg(not(feature = "backend-aot"))]
                {
                    warn!("AOT backend selected but not compiled; falling back to QuickJS");
                    self.quickjs_engine.clone()
                }
            }
            // KYVELIX-W279A-FU: route to the real JSC engine when compiled
            // in and the linked library works; otherwise QuickJS.
            BackendKind::Jsc => {
                #[cfg(feature = "backend-jsc")]
                {
                    match self.jsc_engine.clone() {
                        Some(e) if e.is_initialized() => e,
                        _ => {
                            debug!(
                                "JSC backend unavailable (linked library failed its smoke evaluation); falling back to QuickJS"
                            );
                            self.quickjs_engine.clone()
                        }
                    }
                }
                #[cfg(not(feature = "backend-jsc"))]
                {
                    debug!("JSC backend selected but not compiled; falling back to QuickJS");
                    self.quickjs_engine.clone()
                }
            }
        }
    }

    /// KYVELIX-W127A: the fallback target for a context running on
    /// `primary`, per the effective [`FallbackPolicy`] and what is compiled
    /// in this process.
    ///
    /// `None` when fallback is off, when the policy names a backend that is
    /// not compiled in (or failed to initialize), or when `primary` already
    /// IS the fallback backend (nothing to fall back to).
    fn fallback_target_for(&self, primary: BackendKind) -> Option<BackendKind> {
        let target = self.config.effective_fallback_policy().target_backend()?;
        if primary == BackendKind::QuickJS && self.available(target) {
            Some(target)
        } else {
            None
        }
    }

    /// KYVELIX-W127A: the fallback decision for `url` after a hard failure
    /// of `kind` — the seam-level "what do I re-run on, and why" answer.
    ///
    /// A pure query (no stickiness recording). Returns `None` when the
    /// policy maps nothing: fallback off, no fallback backend compiled in,
    /// or the URL's decision already runs on the fallback backend.
    pub fn fallback_decision(&self, url: &str, kind: ErrorKind) -> Option<SelectionDecision> {
        let decision = self.for_url_decision(url);
        let backend = decision.fallback(kind)?;
        Some(SelectionDecision {
            backend,
            reason: SelectionReason::Fallback,
            origin: decision.origin,
            timestamp: Instant::now(),
            // The fallback decision is itself terminal: it names the
            // secondary engine, so there is no further fallback from it.
            fallback_backend: None,
            budget: decision.budget,
            gate: decision.gate,
        })
    }

    /// Record a failure for an origin, triggering potential fallback.
    ///
    /// Returns the fallback backend if fallback is enabled and conditions are met.
    ///
    /// Legacy free-form entry point: an unclassified message is treated as
    /// [`ErrorKind::Internal`], so "any failure may fall back" behaves
    /// exactly as before. Prefer [`Self::record_failure_kind`] with a
    /// classified [`ErrorKind`].
    pub fn record_failure(
        &self,
        origin: &str,
        error: &str,
    ) -> Option<(BackendKind, Arc<dyn JsEngine>)> {
        let kind = ErrorKind::from_message(error).unwrap_or(ErrorKind::Internal);
        self.record_failure_inner(origin, kind, error)
    }

    /// KYVELIX-W127A: record a *classified* hard failure for an origin.
    ///
    /// Same bookkeeping as [`Self::record_failure`] (failure count, sticky
    /// record, log), but gated on the structured [`FallbackPolicy`] rather
    /// than the legacy boolean, and it names the failure kind in the log.
    /// Returns the fallback backend + engine when the policy maps this
    /// failure onto a compiled-in backend.
    pub fn record_failure_kind(
        &self,
        origin: &str,
        kind: ErrorKind,
    ) -> Option<(BackendKind, Arc<dyn JsEngine>)> {
        self.record_failure_inner(origin, kind, kind.as_str())
    }

    /// Shared failure bookkeeping: always records the failure (count,
    /// timestamp, log — unchanged legacy behaviour), then applies the
    /// effective fallback policy.
    fn record_failure_inner(
        &self,
        origin: &str,
        kind: ErrorKind,
        detail: &str,
    ) -> Option<(BackendKind, Arc<dyn JsEngine>)> {
        let mut origins = self.origins.lock().unwrap();
        // KYVELIX-W295A: a failure on an origin with no prior decision
        // seeds the record with the build default (JSC on a JSC build), so
        // the sticky record agrees with what a fresh `for_url` would pick.
        let record = origins.entry(origin.to_string()).or_insert(OriginRecord {
            backend: self.default_backend(),
            reason: SelectionReason::Default,
            selected_at: Instant::now(),
            failure_count: 0,
            last_failure: None,
            last_used: Instant::now(),
        });

        let now = Instant::now();
        record.failure_count += 1;
        record.last_failure = Some(now);
        record.last_used = now;

        warn!(
            "Backend failure for origin '{}' (count: {}, kind: {}): {}",
            origin,
            record.failure_count,
            kind.as_str(),
            detail
        );

        // Check if we should fallback (policy-gated, availability-gated).
        let backend = record.backend;
        let failure_count = record.failure_count;
        let target_opt = self.fallback_target_for(backend);
        Self::trim_origins_locked(&mut origins);
        let target = target_opt?;
        if failure_count >= 1 {
            if let Some(record) = origins.get_mut(origin) {
                record.backend = target;
                record.reason = SelectionReason::Fallback;
            }
            info!(
                "Triggering fallback from {} to {} for origin '{}' (kind: {})",
                backend.as_str(),
                target.as_str(),
                origin,
                kind.as_str()
            );
            return Some((target, self.engine_for(target)));
        }

        None
    }

    /// Check if a code snippet contains WASM usage indicators.
    pub fn detect_wasm_in_code(&self, code: &str) -> bool {
        if !self.config.detect_wasm {
            return false;
        }
        // Simple heuristics for WASM detection
        code.contains("WebAssembly")
            || code.contains("wasm")
            || code.contains(".wasm")
            || code.contains("instantiateStreaming")
            || code.contains("compileStreaming")
    }

    /// Check if a code snippet contains Node API usage indicators.
    pub fn detect_node_api_in_code(&self, code: &str) -> bool {
        if !self.config.detect_node_api {
            return false;
        }
        // Simple heuristics for Node API detection
        code.contains("require(")
            || code.contains("node:")
            || code.contains("module.exports")
            || code.contains("process.")
            || code.contains("__dirname")
            || code.contains("__filename")
    }

    /// Get the current selection for an origin (for debugging).
    pub fn get_origin_selection(&self, origin: &str) -> Option<SelectionDecision> {
        let origins = self.origins.lock().unwrap();
        origins.get(origin).map(|r| SelectionDecision {
            backend: r.backend,
            reason: r.reason.clone(),
            origin: origin.to_string(),
            timestamp: r.selected_at,
            fallback_backend: self.fallback_target_for(r.backend),
            budget: BudgetPolicy::DEFAULT,
            gate: Tier0Gate::Unknown,
        })
    }

    /// Clear the stickiness map (for testing or session reset).
    pub fn clear_stickiness(&self) {
        self.origins.lock().unwrap().clear();
    }

    /// Get all recorded origin selections (for debugging/logging).
    pub fn all_selections(&self) -> Vec<SelectionDecision> {
        let origins = self.origins.lock().unwrap();
        origins
            .iter()
            .map(|(origin, record)| SelectionDecision {
                backend: record.backend,
                reason: record.reason.clone(),
                origin: origin.clone(),
                timestamp: record.selected_at,
                fallback_backend: self.fallback_target_for(record.backend),
                budget: BudgetPolicy::DEFAULT,
                gate: Tier0Gate::Unknown,
            })
            .collect()
    }
}

/// Builder for SelectorConfig.
pub struct SelectorConfigBuilder {
    config: SelectorConfig,
}

impl SelectorConfigBuilder {
    pub fn new() -> Self {
        Self {
            config: SelectorConfig::default(),
        }
    }

    pub fn force_backend(mut self, backend: impl Into<Option<BackendKind>>) -> Self {
        self.config.force_backend = backend.into();
        self
    }

    pub fn enable_fallback(mut self, enable: bool) -> Self {
        self.config.enable_fallback = enable;
        self
    }

    /// KYVELIX-W127A: set the structured runtime-fallback policy.
    ///
    /// Authoritative for the boolean too: [`FallbackPolicy::QuickJsToV8`]
    /// also sets the legacy `enable_fallback` flag (so every existing gate
    /// sees the same "fallback on" state), and [`FallbackPolicy::Off`]
    /// clears it.
    pub fn fallback_policy(mut self, policy: FallbackPolicy) -> Self {
        self.config.fallback_policy = policy;
        self.config.enable_fallback = policy.is_enabled();
        self
    }

    pub fn wasm_heavy_origins(mut self, origins: Vec<String>) -> Self {
        self.config.wasm_heavy_origins = origins;
        self
    }

    pub fn node_api_origins(mut self, origins: Vec<String>) -> Self {
        self.config.node_api_origins = origins;
        self
    }

    pub fn bun_api_origins(mut self, origins: Vec<String>) -> Self {
        self.config.bun_api_origins = origins;
        self
    }

    /// KYVELIX-W72A: set the per-URL origin-pattern → backend map.
    pub fn backend_map(mut self, map: BackendMap) -> Self {
        self.config.backend_map = map;
        self
    }

    pub fn detect_node_api(mut self, detect: bool) -> Self {
        self.config.detect_node_api = detect;
        self
    }

    pub fn detect_wasm(mut self, detect: bool) -> Self {
        self.config.detect_wasm = detect;
        self
    }

    /// KYVELIX-W281A: set the workload profile preset (see
    /// [`WorkloadProfile`]) — the documented `speed` vs `memory` engine
    /// choice. `Speed` routes to JSC (the speed backend) when
    /// `backend-jsc` is compiled in and the linked library works;
    /// `Memory` pins QuickJS (the default and the memory/scale backend).
    ///
    /// A preset is routing-only: it never changes the process-wide
    /// default, and `force_backend` / `--backend-map` still outrank it.
    pub fn workload_profile(mut self, profile: WorkloadProfile) -> Self {
        self.config.workload_profile = Some(profile);
        self
    }

    /// KYVELIX-W728A: set the heavy-JS auto-switch thresholds (QuickJS → JSC
    /// for JS-heavy documents). `KYVELIX_HEAVY_JS*` env overrides are merged
    /// on top when the selector is built, so this pins the defaults a
    /// deployment starts from.
    pub fn heavy_js_thresholds(mut self, thresholds: HeavyJsThresholds) -> Self {
        self.config.heavy_js = thresholds;
        self
    }

    /// KYVELIX-WKA110: set the weight+profile hint model (payload/text
    /// demotion, thin-heavy boost, budget policy). `KYVELIX_HEAVY_JS_MODEL*`
    /// env overrides are merged on top when the selector is built.
    pub fn heavy_js_model(mut self, model: HeavyJsModel) -> Self {
        self.config.heavy_js_model = model;
        self
    }

    pub fn build(self) -> SelectorConfig {
        self.config
    }
}

impl Default for SelectorConfigBuilder {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_default_selection() {
        let config = SelectorConfig::default();
        let selector = BackendSelector::new(config).unwrap();

        let (backend, _engine) = selector.select("https://example.com", "https://example.com/page");
        // KYVELIX-W295A: the plain default is the build default (JSC on a
        // `backend-jsc` build, QuickJS otherwise).
        assert_eq!(backend, selector.default_backend());
    }

    #[test]
    fn test_force_backend_v8() {
        let config = SelectorConfigBuilder::new()
            .force_backend(BackendKind::V8)
            .build();
        let selector = BackendSelector::new(config).unwrap();

        let (backend, _engine) = selector.select("https://example.com", "https://example.com/page");
        assert_eq!(backend, BackendKind::V8);
    }

    #[test]
    fn test_force_backend_node() {
        let config = SelectorConfigBuilder::new()
            .force_backend(BackendKind::Node)
            .build();
        let selector = BackendSelector::new(config).unwrap();

        let (backend, _engine) = selector.select("https://example.com", "https://example.com/page");
        assert_eq!(backend, BackendKind::Node);
    }

    #[test]
    fn test_wasm_heavy_origin() {
        let config = SelectorConfigBuilder::new()
            .wasm_heavy_origins(vec!["wasm-site.com".to_string()])
            .build();
        let selector = BackendSelector::new(config).unwrap();

        let (backend, engine) =
            selector.select("https://wasm-site.com", "https://wasm-site.com/app");
        if selector.available(BackendKind::V8) {
            assert_eq!(backend, BackendKind::V8);
            assert_eq!(engine.name(), "v8");
        } else {
            // KYVELIX-W251A: the hint is availability-gated — without
            // `backend-v8` the origin stays on the build default (and keeps
            // the default engine, so no world churn downstream).
            assert_eq!(backend, selector.default_backend());
            assert_eq!(engine.name(), selector.default_backend().as_str());
        }
    }

    #[test]
    fn test_node_api_origin() {
        let config = SelectorConfigBuilder::new()
            .node_api_origins(vec!["node-app.com".to_string()])
            .build();
        let selector = BackendSelector::new(config).unwrap();

        let (backend, engine) = selector.select("https://node-app.com", "https://node-app.com/app");
        if selector.available(BackendKind::Node) {
            assert_eq!(backend, BackendKind::Node);
            assert_eq!(engine.name(), "node");
        } else {
            // KYVELIX-W251A: same availability gate as the WASM hint.
            assert_eq!(backend, selector.default_backend());
            assert_eq!(engine.name(), selector.default_backend().as_str());
        }
    }

    #[test]
    fn test_stickiness() {
        let config = SelectorConfigBuilder::new()
            .wasm_heavy_origins(vec!["wasm-site.com".to_string()])
            .build();
        let selector = BackendSelector::new(config).unwrap();
        // The hint only wins when its backend is compiled in (W251A).
        let expected = if selector.available(BackendKind::V8) {
            BackendKind::V8
        } else {
            selector.default_backend()
        };

        // First selection for wasm-site.com
        let (backend1, _) = selector.select("https://wasm-site.com", "https://wasm-site.com/app");
        assert_eq!(backend1, expected);

        // Second selection for same origin should be sticky
        let (backend2, _) = selector.select("https://wasm-site.com", "https://wasm-site.com/other");
        assert_eq!(backend2, expected);

        // Different origin should use the build default
        let (backend3, _) = selector.select("https://other.com", "https://other.com/page");
        assert_eq!(backend3, selector.default_backend());
    }

    #[test]
    fn test_fallback_recording() {
        let config = SelectorConfigBuilder::new().enable_fallback(true).build();
        let selector = BackendSelector::new(config).unwrap();

        // Initial selection is the build default
        let (backend1, _) = selector.select("https://example.com", "https://example.com/page");
        assert_eq!(backend1, selector.default_backend());

        // Record a failure
        let _fallback = selector.record_failure("https://example.com", "WASM not supported");
        // Note: fallback will be None if V8 backend not compiled
        // This test documents the expected behavior

        // Next selection should be sticky to fallback if it happened
        let (_backend2, _) = selector.select("https://example.com", "https://example.com/page2");
        // If V8 is available, backend2 should be V8; otherwise QuickJS
    }

    #[test]
    fn test_detect_wasm_in_code() {
        let config = SelectorConfigBuilder::new().detect_wasm(true).build();
        let selector = BackendSelector::new(config).unwrap();

        assert!(selector.detect_wasm_in_code("const m = new WebAssembly.Module(bytes);"));
        assert!(selector.detect_wasm_in_code("fetch('app.wasm')"));
        assert!(selector.detect_wasm_in_code("WebAssembly.instantiateStreaming(response)"));
        assert!(!selector.detect_wasm_in_code("const x = 1 + 1;"));
    }

    #[test]
    fn test_detect_node_api_in_code() {
        let config = SelectorConfigBuilder::new().detect_node_api(true).build();
        let selector = BackendSelector::new(config).unwrap();

        assert!(selector.detect_node_api_in_code("const fs = require('fs');"));
        assert!(selector.detect_node_api_in_code("import fs from 'node:fs';"));
        assert!(selector.detect_node_api_in_code("module.exports = {};"));
        assert!(selector.detect_node_api_in_code("process.env.NODE_ENV"));
        assert!(!selector.detect_node_api_in_code("const x = 1 + 1;"));
    }

    #[test]
    fn test_clear_stickiness() {
        let config = SelectorConfigBuilder::new()
            .wasm_heavy_origins(vec!["wasm-site.com".to_string()])
            .build();
        let selector = BackendSelector::new(config).unwrap();
        let expected = if selector.available(BackendKind::V8) {
            BackendKind::V8
        } else {
            selector.default_backend()
        };

        let (backend1, _) = selector.select("https://wasm-site.com", "https://wasm-site.com/app");
        assert_eq!(backend1, expected);

        selector.clear_stickiness();

        // The sticky record is gone: the origin re-derives from config.
        assert!(selector
            .get_origin_selection("https://wasm-site.com")
            .is_none());
        let (backend2, _) = selector.select("https://wasm-site.com", "https://wasm-site.com/app");
        assert_eq!(backend2, expected);

        // A selector without the hint config uses the build default.
        let config2 = SelectorConfig::default();
        let selector2 = BackendSelector::new(config2).unwrap();
        let (backend3, _) = selector2.select("https://wasm-site.com", "https://wasm-site.com/app");
        assert_eq!(backend3, selector2.default_backend());
    }

    // ---- KYVELIX-W72A: backend map + for_url ----

    fn map(rules: &[(&str, &str)]) -> BackendMap {
        BackendMap {
            rules: rules
                .iter()
                .map(|(p, b)| BackendMapRule {
                    pattern: p.to_string(),
                    backend: BackendKind::from_str(b).unwrap(),
                })
                .collect(),
        }
    }

    #[test]
    fn test_backend_map_json_object_and_array_forms() {
        let obj =
            r#"{"default": "quickjs", "rules": [{"pattern": "*.bun.test", "backend": "bun"}]}"#;
        let m = BackendMap::from_json_str(obj).unwrap();
        assert_eq!(m.rules.len(), 1);
        assert_eq!(m.rules[0].pattern, "*.bun.test");
        assert_eq!(m.rules[0].backend, BackendKind::Bun);

        let arr = r#"[{"pattern": "wasm.example.com", "backend": "v8"}]"#;
        let m2 = BackendMap::from_json_str(arr).unwrap();
        assert_eq!(m2.rules.len(), 1);
        assert_eq!(m2.rules[0].backend, BackendKind::V8);
    }

    #[test]
    fn test_backend_map_json_rejects_non_quickjs_default_and_garbage() {
        assert!(BackendMap::from_json_str(r#"{"default": "bun", "rules": []}"#).is_err());
        assert!(BackendMap::from_json_str(r#"{"default": "nope"}"#).is_err());
        assert!(BackendMap::from_json_str("not json").is_err());
        assert!(
            BackendMap::from_json_str(r#"{"rules": [{"pattern": "", "backend": "bun"}]}"#).is_err()
        );
    }

    #[test]
    fn test_backend_map_resolve_patterns() {
        let m = map(&[
            ("*", "node"),
            ("*.bun.test", "bun"),
            ("app.bun.test", "v8"),
            ("bun.test:8443", "node"),
            ("https://exact.example.com", "v8"),
            ("https://*.wild.example.com", "bun"),
            ("other.com:8080", "node"),
        ]);
        // wildcard host+subdomain
        assert_eq!(m.resolve("https://bun.test/"), Some(BackendKind::Bun));
        assert_eq!(
            m.resolve("https://x.bun.test/path?q=1"),
            Some(BackendKind::Bun)
        );
        // exact host beats *.host
        assert_eq!(m.resolve("https://app.bun.test/"), Some(BackendKind::V8));
        // host:port beats host
        assert_eq!(m.resolve("https://bun.test:8443/"), Some(BackendKind::Node));
        // exact origin beats everything
        assert_eq!(
            m.resolve("https://exact.example.com/"),
            Some(BackendKind::V8)
        );
        assert_eq!(
            m.resolve("http://exact.example.com/"),
            Some(BackendKind::Node)
        ); // scheme differs -> *
           // scheme + wildcard
        assert_eq!(
            m.resolve("https://a.wild.example.com/"),
            Some(BackendKind::Bun)
        );
        assert_eq!(
            m.resolve("http://a.wild.example.com/"),
            Some(BackendKind::Node)
        );
        // host:port
        assert_eq!(
            m.resolve("http://other.com:8080/x"),
            Some(BackendKind::Node)
        );
        assert_eq!(
            m.resolve("http://other.com:9090/x"),
            Some(BackendKind::Node)
        ); // * fallback
           // catch-all
        assert_eq!(
            m.resolve("https://anything-else.org/"),
            Some(BackendKind::Node)
        );
        assert_eq!(m.resolve("about:blank"), Some(BackendKind::Node)); // * matches even hostless
                                                                       // case-insensitive host
        assert_eq!(m.resolve("https://APP.BUN.TEST/"), Some(BackendKind::V8));
        // default port normalization: https://x:443 == https://x
        assert_eq!(
            m.resolve("https://exact.example.com:443/"),
            Some(BackendKind::V8)
        );
    }

    #[test]
    fn test_for_url_uses_backend_map() {
        let config = SelectorConfigBuilder::new()
            .backend_map(map(&[("*.bun.test", "bun"), ("wasm.example.com", "v8")]))
            .build();
        let selector = BackendSelector::new(config).unwrap();

        // matching origin -> mapped backend (when compiled in; bun/node/v8
        // may be absent in a default build — then the decision falls back to
        // the build default, which the availability check below also covers)
        let b = selector.for_url("https://app.bun.test/page");
        if selector.available(BackendKind::Bun) {
            assert_eq!(b, BackendKind::Bun);
        } else {
            assert_eq!(b, selector.default_backend());
        }
        // non-matching origin -> the build default
        assert_eq!(
            selector.for_url("https://example.com/"),
            selector.default_backend()
        );
        assert_eq!(selector.for_url("about:blank"), selector.default_backend());
        // decision carries the BackendMap reason
        let d = selector.for_url_decision("https://app.bun.test/page");
        if selector.available(BackendKind::Bun) {
            assert_eq!(d.reason, SelectionReason::BackendMap);
            assert_eq!(d.backend, BackendKind::Bun);
        }
    }

    #[test]
    fn test_for_url_force_overrides_map() {
        let config = SelectorConfigBuilder::new()
            .force_backend(BackendKind::QuickJS)
            .backend_map(map(&[("*", "bun")]))
            .build();
        let selector = BackendSelector::new(config).unwrap();
        assert_eq!(
            selector.for_url("https://anything.test/"),
            BackendKind::QuickJS
        );
        let d = selector.for_url_decision("https://anything.test/");
        assert_eq!(d.reason, SelectionReason::Forced);
    }

    #[test]
    fn test_for_url_map_unavailable_backend_falls_back() {
        // bun is not compiled in a default build: a bun rule must NOT win.
        let config = SelectorConfigBuilder::new()
            .backend_map(map(&[("*.bun.test", "bun")]))
            .build();
        let selector = BackendSelector::new(config).unwrap();
        if !selector.available(BackendKind::Bun) {
            assert_eq!(
                selector.for_url("https://app.bun.test/"),
                selector.default_backend()
            );
        }
    }

    #[test]
    fn test_select_for_url_records_stickiness() {
        // Map rules are config and win over stickiness on every call, so
        // exercise stickiness through the origin-list path.
        let config = SelectorConfigBuilder::new()
            .wasm_heavy_origins(vec!["wasm-site.com".to_string()])
            .backend_map(map(&[("*.bun.test", "bun")]))
            .build();
        let selector = BackendSelector::new(config).unwrap();
        let origin = origin_of_url("https://app.bun.test/a");
        assert_eq!(origin, "https://app.bun.test");
        let (d1, _e) = selector.select_for_url("https://app.bun.test/a");
        if selector.available(BackendKind::Bun) {
            assert_eq!(d1.backend, BackendKind::Bun);
            assert_eq!(d1.reason, SelectionReason::BackendMap);
            // same origin again: the map (config) still wins, not the record
            let (d2, _e) = selector.select_for_url("https://app.bun.test/b");
            assert_eq!(d2.backend, BackendKind::Bun);
            assert_eq!(d2.reason, SelectionReason::BackendMap);
        } else {
            assert_eq!(d1.backend, selector.default_backend());
        }
        // origin-list path records and sticks
        let (w1, _e) = selector.select_for_url("https://wasm-site.com/app");
        let (w2, _e) = selector.select_for_url("https://wasm-site.com/other");
        if selector.available(BackendKind::V8) {
            assert_eq!(w1.backend, BackendKind::V8);
            assert_eq!(w1.reason, SelectionReason::WasmHeavyOrigin);
            assert_eq!(w2.backend, BackendKind::V8);
        } else {
            assert_eq!(w1.backend, selector.default_backend());
            assert_eq!(w2.backend, selector.default_backend());
        }
        assert_eq!(w2.reason, SelectionReason::Sticky);
        // for_url (pure) does not record: a fresh origin still resolves via map
        assert_eq!(selector.for_url("https://other.bun.test/"), {
            if selector.available(BackendKind::Bun) {
                BackendKind::Bun
            } else {
                selector.default_backend()
            }
        });
    }

    #[test]
    fn test_origin_of_url() {
        assert_eq!(
            origin_of_url("https://example.com/path?q=1"),
            "https://example.com"
        );
        assert_eq!(
            origin_of_url("https://example.com:8443/"),
            "https://example.com:8443"
        );
        assert_eq!(
            origin_of_url("http://127.0.0.1:9780/"),
            "http://127.0.0.1:9780"
        );
        assert_eq!(
            origin_of_url("https://example.com:443/"),
            "https://example.com"
        ); // default port dropped
        assert_eq!(origin_of_url("about:blank"), "about:blank");
    }

    #[test]
    fn test_backend_map_example_url() {
        assert_eq!(BackendMap::example_url("*"), "https://example.invalid/");
        assert_eq!(BackendMap::example_url("*.bun.test"), "https://*.bun.test/");
        assert_eq!(
            BackendMap::example_url("https://x.example.com"),
            "https://x.example.com/"
        );
    }

    #[test]
    fn test_backend_map_load_file() {
        let dir = std::env::temp_dir().join(format!("kyvelix-w72a-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("backend-map.json");
        std::fs::write(
            &path,
            r#"{"rules":[{"pattern":"*.bun.test","backend":"bun"}]}"#,
        )
        .unwrap();
        let m = BackendMap::load_file(&path).unwrap();
        assert_eq!(m.rules.len(), 1);
        assert!(BackendMap::load_file(dir.join("missing.json")).is_err());
        std::fs::remove_dir_all(&dir).ok();
    }

    // ---- KYVELIX-W88B: AOT backend selection ----

    #[test]
    fn test_backend_kind_aot_roundtrip() {
        assert_eq!(BackendKind::Aot.as_str(), "aot");
        assert_eq!(BackendKind::from_str("aot"), Some(BackendKind::Aot));
        assert_eq!(BackendKind::from_str("AOT"), Some(BackendKind::Aot));
        // JSON (backend map files) uses the lowercase name.
        let rule: BackendMapRule =
            serde_json::from_str(r#"{"pattern":"*.aot.test","backend":"aot"}"#).unwrap();
        assert_eq!(rule.backend, BackendKind::Aot);
    }

    #[test]
    fn test_aot_default_is_the_build_default() {
        // The AOT engine is opt-in: no force, no map rule → the build
        // default (KYVELIX-W295A: JSC on a `backend-jsc` build, QuickJS
        // otherwise) — never AOT.
        let selector = BackendSelector::new(SelectorConfig::default()).unwrap();
        assert_eq!(
            selector.for_url("https://example.com/"),
            selector.default_backend()
        );
        assert_ne!(selector.for_url("https://example.com/"), BackendKind::Aot);
        assert_eq!(
            selector.available(BackendKind::Aot),
            cfg!(feature = "backend-aot")
        );
    }

    #[cfg(feature = "backend-aot")]
    #[test]
    fn test_aot_forced_routes_to_aot_engine() {
        use crate::engine::JsEngine;
        let config = SelectorConfigBuilder::new()
            .force_backend(BackendKind::Aot)
            .build();
        let selector = BackendSelector::new(config).unwrap();
        assert!(selector.available(BackendKind::Aot));
        let (kind, engine) = selector.select("https://example.com", "https://example.com/");
        assert_eq!(kind, BackendKind::Aot);
        assert_eq!(engine.name(), "aot");
        // A backend-map rule routes the same way (user-config selection).
        let config = SelectorConfigBuilder::new()
            .backend_map(map(&[("*.aot.test", "aot")]))
            .build();
        let selector = BackendSelector::new(config).unwrap();
        assert_eq!(selector.for_url("https://x.aot.test/"), BackendKind::Aot);
    }

    #[cfg(not(feature = "backend-aot"))]
    #[test]
    fn test_aot_unavailable_without_feature() {
        // Without the feature the selector refuses Aot and falls back to
        // the build default (KYVELIX-W295A: JSC on a `backend-jsc` build,
        // QuickJS otherwise) — never hands out an engine that is not
        // compiled in.
        let config = SelectorConfigBuilder::new()
            .backend_map(map(&[("*.aot.test", "aot")]))
            .build();
        let selector = BackendSelector::new(config).unwrap();
        assert!(!selector.available(BackendKind::Aot));
        assert_eq!(
            selector.for_url("https://x.aot.test/"),
            selector.default_backend()
        );
    }

    // ---- KYVELIX-W279A-FU: JSC backend selection ----

    #[test]
    fn test_backend_kind_jsc_roundtrip() {
        assert_eq!(BackendKind::Jsc.as_str(), "jsc");
        assert_eq!(BackendKind::from_str("jsc"), Some(BackendKind::Jsc));
        assert_eq!(BackendKind::from_str("JSC"), Some(BackendKind::Jsc));
        // JSON (backend map files) uses the lowercase name.
        let rule: BackendMapRule =
            serde_json::from_str(r#"{"pattern":"*.jsc.test","backend":"jsc"}"#).unwrap();
        assert_eq!(rule.backend, BackendKind::Jsc);
    }

    #[test]
    fn test_jsc_is_the_default_engine() {
        // KYVELIX-W295A (user directive 2026-12-11): JavaScriptCore is the
        // DEFAULT engine. With `backend-jsc` compiled in (and the linked
        // system library passing its smoke evaluation) the plain default
        // decision — no force, no map rule — lands on JSC; without the
        // feature it stays on the always-built QuickJS fallback.
        let selector = BackendSelector::new(SelectorConfig::default()).unwrap();
        let expected = if cfg!(feature = "backend-jsc") {
            BackendKind::Jsc
        } else {
            BackendKind::QuickJS
        };
        assert_eq!(selector.default_backend(), expected);
        assert_eq!(selector.for_url("https://example.com/"), expected);
        let d = selector.for_url_decision("https://example.com/");
        assert_eq!(d.backend, expected);
        assert_eq!(d.reason, SelectionReason::Default);
        // QuickJS stays compiled in every build and is the fallback.
        assert!(selector.available(BackendKind::QuickJS));
        assert_eq!(
            selector.available(BackendKind::Jsc),
            cfg!(feature = "backend-jsc")
        );
    }

    #[cfg(feature = "backend-jsc")]
    #[test]
    fn test_jsc_forced_routes_to_jsc_engine() {
        let config = SelectorConfigBuilder::new()
            .force_backend(BackendKind::Jsc)
            .build();
        let selector = BackendSelector::new(config).unwrap();
        assert!(selector.available(BackendKind::Jsc));
        let (kind, engine) = selector.select("https://example.com", "https://example.com/");
        assert_eq!(kind, BackendKind::Jsc);
        assert_eq!(engine.name(), "jsc");
        // A backend-map rule routes the same way (user-config selection).
        let config = SelectorConfigBuilder::new()
            .backend_map(map(&[("*.jsc.test", "jsc")]))
            .build();
        let selector = BackendSelector::new(config).unwrap();
        assert_eq!(selector.for_url("https://x.jsc.test/"), BackendKind::Jsc);
    }

    #[cfg(not(feature = "backend-jsc"))]
    #[test]
    fn test_jsc_unavailable_without_feature() {
        // Without the feature the selector refuses Jsc and falls back to
        // QuickJS — never hands out an engine that is not compiled in.
        let config = SelectorConfigBuilder::new()
            .backend_map(map(&[("*.jsc.test", "jsc")]))
            .build();
        let selector = BackendSelector::new(config).unwrap();
        assert!(!selector.available(BackendKind::Jsc));
        assert_eq!(
            selector.for_url("https://x.jsc.test/"),
            selector.default_backend()
        );
    }

    // ---- KYVELIX-W127A: runtime fallback policy ----

    fn exception(name: &str, message: &str) -> JsError {
        JsError::Exception {
            name: name.to_string(),
            message: message.to_string(),
            stack: Vec::new(),
            raw_stack: String::new(),
        }
    }

    #[test]
    fn w127a_error_kind_labels_and_defaults() {
        assert_eq!(ErrorKind::Deadline.as_str(), "deadline");
        assert_eq!(ErrorKind::StackOverflow.as_str(), "stack-overflow");
        assert_eq!(ErrorKind::Oom.as_str(), "oom");
        assert_eq!(ErrorKind::Internal.as_str(), "internal");
        // Off is the default: QuickJS-only behaviour is unchanged.
        assert_eq!(FallbackPolicy::default(), FallbackPolicy::Off);
        assert!(!FallbackPolicy::default().is_enabled());
        assert_eq!(FallbackPolicy::default().as_str(), "off");
        assert_eq!(FallbackPolicy::default().target_backend(), None);
        assert!(FallbackPolicy::QuickJsToV8.is_enabled());
        assert_eq!(FallbackPolicy::QuickJsToV8.as_str(), "quickjs-failure->v8");
        assert_eq!(
            FallbackPolicy::QuickJsToV8.target_backend(),
            Some(BackendKind::V8)
        );
    }

    #[test]
    fn w127a_error_kind_from_js_error_classifies_hard_failures_only() {
        // Deadline / interrupt budget.
        assert_eq!(
            ErrorKind::from_js_error(&JsError::Timeout),
            Some(ErrorKind::Deadline)
        );
        assert_eq!(
            ErrorKind::from_js_error(&JsError::Interrupted),
            Some(ErrorKind::Deadline)
        );
        // QuickJS raises the deadline as an InternalError exception.
        assert_eq!(
            ErrorKind::from_js_error(&exception("InternalError", "interrupted")),
            Some(ErrorKind::Deadline)
        );
        // Non-catchable stack overflow.
        assert_eq!(
            ErrorKind::from_js_error(&exception("RangeError", "Maximum call stack size exceeded")),
            Some(ErrorKind::StackOverflow)
        );
        assert_eq!(
            ErrorKind::from_js_error(&exception("InternalError", "stack overflow")),
            Some(ErrorKind::StackOverflow)
        );
        // Heap cap.
        assert_eq!(
            ErrorKind::from_js_error(&exception("InternalError", "out of memory")),
            Some(ErrorKind::Oom)
        );
        // Dead isolate / FFI / thread failure.
        assert_eq!(
            ErrorKind::from_js_error(&JsError::Engine("Isolate thread dead".to_string())),
            Some(ErrorKind::Internal)
        );
        assert_eq!(
            ErrorKind::from_js_error(&JsError::Engine("out of memory".to_string())),
            Some(ErrorKind::Oom)
        );

        // Ordinary page exceptions are NOT hard failures: no fallback.
        assert_eq!(
            ErrorKind::from_js_error(&exception("TypeError", "x is not a function")),
            None
        );
        assert_eq!(ErrorKind::from_js_error(&exception("Error", "boom")), None);
        assert_eq!(
            ErrorKind::from_js_error(&exception("SyntaxError", "unexpected token")),
            None
        );
        // A *catchable* RangeError from page code (e.g. a thrown one) is
        // not a stack overflow.
        assert_eq!(
            ErrorKind::from_js_error(&exception("RangeError", "value out of range")),
            None
        );
    }

    #[test]
    fn w127a_error_kind_from_message() {
        assert_eq!(
            ErrorKind::from_message("out of memory"),
            Some(ErrorKind::Oom)
        );
        assert_eq!(ErrorKind::from_message("OOM killed"), Some(ErrorKind::Oom));
        assert_eq!(
            ErrorKind::from_message("eval deadline exceeded"),
            Some(ErrorKind::Deadline)
        );
        assert_eq!(
            ErrorKind::from_message("interrupted"),
            Some(ErrorKind::Deadline)
        );
        assert_eq!(
            ErrorKind::from_message("timeout"),
            Some(ErrorKind::Deadline)
        );
        assert_eq!(
            ErrorKind::from_message("Maximum call stack size exceeded"),
            Some(ErrorKind::StackOverflow)
        );
        assert_eq!(
            ErrorKind::from_message("stack overflow"),
            Some(ErrorKind::StackOverflow)
        );
        // Unclassifiable text → None (the legacy entry point maps it to
        // Internal so its "any failure may fall back" behaviour is kept).
        assert_eq!(ErrorKind::from_message("WASM not supported"), None);
    }

    #[test]
    fn w127a_default_policy_off_means_no_fallback_target() {
        let selector = BackendSelector::new(SelectorConfig::default()).unwrap();
        let decision = selector.for_url_decision("https://example.com/");
        assert_eq!(decision.backend, selector.default_backend());
        assert_eq!(decision.fallback_backend, None);
        for kind in [
            ErrorKind::Deadline,
            ErrorKind::StackOverflow,
            ErrorKind::Oom,
            ErrorKind::Internal,
        ] {
            assert_eq!(decision.fallback(kind), None, "{kind:?} must not fall back");
        }
        assert!(selector
            .fallback_decision("https://example.com/", ErrorKind::Oom)
            .is_none());
    }

    #[test]
    fn w127a_policy_on_names_fallback_target_when_compiled_in() {
        let config = SelectorConfigBuilder::new()
            .fallback_policy(FallbackPolicy::QuickJsToV8)
            .build();
        let selector = BackendSelector::new(config).unwrap();
        let decision = selector.for_url_decision("https://example.com/");
        assert_eq!(decision.backend, selector.default_backend());

        // KYVELIX-W255A: the target exists exactly when the V8 backend is
        // *available* — compiled in AND initialized. The skeleton compiles
        // the feature but never initializes the native platform, so the
        // fallback path is inert (`None`) until the real crate lands.
        let expected = selector
            .available(BackendKind::V8)
            .then_some(BackendKind::V8);
        assert_eq!(decision.fallback_backend, expected);
        for kind in [
            ErrorKind::Deadline,
            ErrorKind::StackOverflow,
            ErrorKind::Oom,
            ErrorKind::Internal,
        ] {
            assert_eq!(decision.fallback(kind), expected, "{kind:?}");
        }

        let fb = selector.fallback_decision("https://example.com/", ErrorKind::Oom);
        match expected {
            Some(v8) => {
                let fb = fb.expect("fallback decision");
                assert_eq!(fb.backend, v8);
                assert_eq!(fb.reason, SelectionReason::Fallback);
                // The fallback decision is terminal.
                assert_eq!(fb.fallback_backend, None);
            }
            None => assert!(fb.is_none()),
        }
    }

    #[test]
    fn w127a_legacy_boolean_is_the_policy_shorthand() {
        // `enable_fallback(true)` == `fallback_policy(QuickJsToV8)`.
        let legacy = SelectorConfigBuilder::new().enable_fallback(true).build();
        assert_eq!(
            legacy.effective_fallback_policy(),
            FallbackPolicy::QuickJsToV8
        );
        let structured = SelectorConfigBuilder::new()
            .fallback_policy(FallbackPolicy::QuickJsToV8)
            .build();
        assert!(structured.enable_fallback);
        assert_eq!(
            structured.effective_fallback_policy(),
            FallbackPolicy::QuickJsToV8
        );
        // The builder method is authoritative in both directions: Off
        // clears a previously-set boolean.
        let cleared = SelectorConfigBuilder::new()
            .enable_fallback(true)
            .fallback_policy(FallbackPolicy::Off)
            .build();
        assert!(!cleared.enable_fallback);
        assert_eq!(cleared.effective_fallback_policy(), FallbackPolicy::Off);
        // Direct struct construction keeps the legacy boolean meaningful.
        let both = SelectorConfig {
            enable_fallback: true,
            fallback_policy: FallbackPolicy::Off,
            ..SelectorConfig::default()
        };
        assert_eq!(
            both.effective_fallback_policy(),
            FallbackPolicy::QuickJsToV8
        );
    }

    #[test]
    fn w127a_no_fallback_from_the_fallback_backend() {
        // A decision that already runs on V8 has nothing to fall back to.
        let config = SelectorConfigBuilder::new()
            .fallback_policy(FallbackPolicy::QuickJsToV8)
            .force_backend(BackendKind::V8)
            .build();
        let selector = BackendSelector::new(config).unwrap();
        let decision = selector.for_url_decision("https://example.com/");
        assert_eq!(decision.backend, BackendKind::V8);
        assert_eq!(decision.fallback_backend, None);
        assert_eq!(decision.fallback(ErrorKind::Oom), None);
    }

    #[test]
    fn w127a_record_failure_kind_applies_the_policy() {
        let config = SelectorConfigBuilder::new()
            .fallback_policy(FallbackPolicy::QuickJsToV8)
            .build();
        let selector = BackendSelector::new(config).unwrap();

        // Policy off by default → no fallback, but the failure is recorded.
        let off = BackendSelector::new(SelectorConfig::default()).unwrap();
        assert!(off
            .record_failure_kind("https://example.com", ErrorKind::Oom)
            .is_none());
        assert_eq!(off.for_url("https://example.com/"), off.default_backend());

        // Policy on → the classified failure flips the origin to V8 when
        // the backend is compiled in.
        match selector.record_failure_kind("https://example.com", ErrorKind::Deadline) {
            Some((kind, _engine)) => {
                assert_eq!(kind, BackendKind::V8);
                assert_eq!(selector.for_url("https://example.com/"), BackendKind::V8);
            }
            None => assert!(!selector.available(BackendKind::V8)),
        }
    }

    #[test]
    fn w127a_legacy_record_failure_behaviour_preserved() {
        // The legacy free-form entry point still falls back on any
        // unclassified message (treated as Internal).
        let config = SelectorConfigBuilder::new().enable_fallback(true).build();
        let selector = BackendSelector::new(config).unwrap();
        match selector.record_failure("https://example.com", "WASM not supported") {
            Some((kind, _engine)) => assert_eq!(kind, BackendKind::V8),
            None => assert!(!selector.available(BackendKind::V8)),
        }
    }

    #[test]
    fn w127a_sticky_record_carries_fallback_target() {
        let config = SelectorConfigBuilder::new()
            .fallback_policy(FallbackPolicy::QuickJsToV8)
            .build();
        let selector = BackendSelector::new(config).unwrap();
        selector.select("https://example.com", "https://example.com/page");
        let sticky = selector
            .get_origin_selection("https://example.com")
            .expect("sticky record");
        assert_eq!(sticky.backend, selector.default_backend());
        // KYVELIX-W255A: availability, not mere compilation — the skeleton
        // never initializes the native platform.
        assert_eq!(
            sticky.fallback_backend,
            selector
                .available(BackendKind::V8)
                .then_some(BackendKind::V8)
        );
        let all = selector.all_selections();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].fallback_backend, sticky.fallback_backend);
    }

    // ---- KYVELIX-W251A: availability-gated hints + code detectors ----

    #[test]
    fn w251a_hint_without_backend_feature_stays_on_default() {
        // The automatic overrides only fire when their backend is compiled
        // in: without `backend-v8` a WASM-heavy origin is the plain default
        // (and likewise Node without `backend-node`).
        let config = SelectorConfigBuilder::new()
            .wasm_heavy_origins(vec!["wasm-site.com".to_string()])
            .node_api_origins(vec!["node-app.com".to_string()])
            .build();
        let selector = BackendSelector::new(config).unwrap();
        if !selector.available(BackendKind::V8) {
            let d = selector.for_url_decision("https://wasm-site.com/app");
            assert_eq!(d.backend, selector.default_backend());
            assert_eq!(d.reason, SelectionReason::Default);
        }
        if !selector.available(BackendKind::Node) {
            let d = selector.for_url_decision("https://node-app.com/app");
            assert_eq!(d.backend, selector.default_backend());
            assert_eq!(d.reason, SelectionReason::Default);
        }
    }

    #[test]
    fn w251a_forced_backend_is_not_gated() {
        // force_backend is explicit user intent: the decision records it even
        // when the backend is not compiled in, and engine_for hands out a
        // working engine instead of panicking.
        let config = SelectorConfigBuilder::new()
            .force_backend(BackendKind::V8)
            .build();
        let selector = BackendSelector::new(config).unwrap();
        let (kind, engine) = selector.select("https://example.com", "https://example.com/");
        assert_eq!(kind, BackendKind::V8);
        if selector.available(BackendKind::V8) {
            assert_eq!(engine.name(), "v8");
        } else {
            assert_eq!(engine.name(), "quickjs");
        }
    }

    #[test]
    fn w251a_code_detection_selects_backend_when_enabled() {
        let config = SelectorConfigBuilder::new()
            .detect_wasm(true)
            .detect_node_api(true)
            .build();
        let selector = BackendSelector::new(config).unwrap();

        let wasm = selector.for_url_decision_with_code(
            "https://example.com/",
            "const m = new WebAssembly.Module(bytes);",
        );
        let node = selector
            .for_url_decision_with_code("https://example.com/", "const fs = require('fs');");
        if selector.available(BackendKind::V8) {
            assert_eq!(wasm.backend, BackendKind::V8);
            assert_eq!(wasm.reason, SelectionReason::WasmDetected);
        } else {
            assert_eq!(wasm.backend, selector.default_backend());
        }
        if selector.available(BackendKind::Node) {
            assert_eq!(node.backend, BackendKind::Node);
            assert_eq!(node.reason, SelectionReason::NodeApiDetected);
        } else {
            assert_eq!(node.backend, selector.default_backend());
        }
    }

    #[test]
    fn w251a_code_detection_off_by_default() {
        // The detectors are opt-in: the default config never reads the code,
        // and the URL-only entry points never read it either.
        let selector = BackendSelector::new(SelectorConfig::default()).unwrap();
        assert_eq!(
            selector.for_url_with_code(
                "https://example.com/",
                "new WebAssembly.Module(b); const fs = require('fs');"
            ),
            selector.default_backend()
        );
        assert_eq!(
            selector.for_url("https://example.com/"),
            selector.default_backend()
        );
    }

    #[test]
    fn w251a_code_detection_never_overrides_force_or_map() {
        // force_backend (step 1) and the backend map (step 2) are config and
        // outrank the code heuristic.
        let config = SelectorConfigBuilder::new()
            .force_backend(BackendKind::QuickJS)
            .detect_wasm(true)
            .detect_node_api(true)
            .build();
        let selector = BackendSelector::new(config).unwrap();
        assert_eq!(
            selector.for_url_with_code("https://example.com/", "new WebAssembly.Module(b);"),
            BackendKind::QuickJS
        );

        let config = SelectorConfigBuilder::new()
            .backend_map(map(&[("*.mapped.test", "quickjs")]))
            .detect_wasm(true)
            .build();
        let selector = BackendSelector::new(config).unwrap();
        let d = selector
            .for_url_decision_with_code("https://a.mapped.test/", "new WebAssembly.Module(b);");
        assert_eq!(d.backend, BackendKind::QuickJS);
        assert_eq!(d.reason, SelectionReason::BackendMap);
    }

    #[test]
    fn w251a_origin_hints_outrank_code_detection() {
        // Explicit per-origin config beats a heuristic reading of the script.
        let config = SelectorConfigBuilder::new()
            .node_api_origins(vec!["node-app.com".to_string()])
            .detect_wasm(true)
            .detect_node_api(true)
            .build();
        let selector = BackendSelector::new(config).unwrap();
        let d = selector
            .for_url_decision_with_code("https://node-app.com/", "new WebAssembly.Module(b);");
        if selector.available(BackendKind::Node) {
            assert_eq!(d.backend, BackendKind::Node);
            assert_eq!(d.reason, SelectionReason::NodeApiOrigin);
        } else {
            assert_eq!(d.backend, selector.default_backend());
        }
    }

    #[test]
    fn w251a_select_for_url_with_code_records_stickiness() {
        let config = SelectorConfigBuilder::new().detect_wasm(true).build();
        let selector = BackendSelector::new(config).unwrap();
        let expected = if selector.available(BackendKind::V8) {
            BackendKind::V8
        } else {
            selector.default_backend()
        };
        let (d1, _e) =
            selector.select_for_url_with_code("https://example.com/", "WebAssembly.instantiate(x)");
        assert_eq!(d1.backend, expected);
        // Recorded: a later URL-only query for the same origin is sticky.
        let d2 = selector.for_url_decision("https://example.com/other");
        assert_eq!(d2.backend, expected);
        assert_eq!(d2.reason, SelectionReason::Sticky);
        // for_url_with_code (pure) does not record.
        let pure =
            BackendSelector::new(SelectorConfigBuilder::new().detect_wasm(true).build()).unwrap();
        let _ = pure.for_url_with_code("https://fresh.test/", "WebAssembly.instantiate(x)");
        assert!(pure.get_origin_selection("https://fresh.test").is_none());
    }

    // ---- KYVELIX-W281A: workload profile presets (speed vs memory) ----

    #[test]
    fn w281a_workload_profile_names_and_mapping() {
        assert_eq!(WorkloadProfile::Memory.as_str(), "memory");
        assert_eq!(WorkloadProfile::Speed.as_str(), "speed");
        // Memory is the default preset value (the preset itself defaults to
        // memory/QuickJS; the process-wide engine default is JSC on a
        // `backend-jsc` build — KYVELIX-W295A).
        assert_eq!(WorkloadProfile::default(), WorkloadProfile::Memory);
        // Parsing: canonical names, the documented "scale" alias, case
        // insensitivity; anything else is rejected.
        assert_eq!(
            WorkloadProfile::from_str("memory"),
            Some(WorkloadProfile::Memory)
        );
        assert_eq!(
            WorkloadProfile::from_str("MEMORY"),
            Some(WorkloadProfile::Memory)
        );
        assert_eq!(
            WorkloadProfile::from_str("scale"),
            Some(WorkloadProfile::Memory)
        );
        assert_eq!(
            WorkloadProfile::from_str("speed"),
            Some(WorkloadProfile::Speed)
        );
        assert_eq!(
            WorkloadProfile::from_str("Speed"),
            Some(WorkloadProfile::Speed)
        );
        assert_eq!(WorkloadProfile::from_str("spidermonkey"), None);
        assert_eq!(WorkloadProfile::from_str(""), None);
        // The routing map: speed → jsc, memory/scale → quickjs.
        assert_eq!(
            WorkloadProfile::Memory.preferred_backend(),
            BackendKind::QuickJS
        );
        assert_eq!(WorkloadProfile::Speed.preferred_backend(), BackendKind::Jsc);
        assert_eq!(WorkloadProfile::ALL.len(), 2);
        assert!(WorkloadProfile::ALL.contains(&WorkloadProfile::Memory));
        assert!(WorkloadProfile::ALL.contains(&WorkloadProfile::Speed));
        assert!(!WorkloadProfile::Memory.description().is_empty());
        assert!(!WorkloadProfile::Speed.description().is_empty());
    }

    #[test]
    fn w281a_no_profile_means_unchanged_default() {
        // The default config carries no preset: the decision is the plain
        // build default with reason Default — adding the preset must not
        // change any existing decision.
        let config = SelectorConfig::default();
        assert_eq!(config.workload_profile, None);
        let selector = BackendSelector::new(config).unwrap();
        let d = selector.for_url_decision("https://example.com/");
        assert_eq!(d.backend, selector.default_backend());
        assert_eq!(d.reason, SelectionReason::Default);
    }

    #[cfg(feature = "backend-jsc")]
    #[test]
    fn w281a_speed_profile_routes_to_jsc_engine() {
        let config = SelectorConfigBuilder::new()
            .workload_profile(WorkloadProfile::Speed)
            .build();
        let selector = BackendSelector::new(config).unwrap();
        assert!(selector.available(BackendKind::Jsc));
        let d = selector.for_url_decision("https://example.com/");
        assert_eq!(d.backend, BackendKind::Jsc);
        assert_eq!(d.reason, SelectionReason::WorkloadProfile);
        // The routing is real: the handed-out engine is the JSC engine.
        let (kind, engine) = selector.select("https://example.com", "https://example.com/");
        assert_eq!(kind, BackendKind::Jsc);
        assert_eq!(engine.name(), "jsc");
        // The memory profile pins QuickJS even with the feature compiled in.
        let config = SelectorConfigBuilder::new()
            .workload_profile(WorkloadProfile::Memory)
            .build();
        let selector = BackendSelector::new(config).unwrap();
        let d = selector.for_url_decision("https://example.com/");
        assert_eq!(d.backend, BackendKind::QuickJS);
        assert_eq!(d.reason, SelectionReason::WorkloadProfile);
    }

    #[cfg(not(feature = "backend-jsc"))]
    #[test]
    fn w281a_speed_profile_without_feature_stays_on_default() {
        // Without `backend-jsc` the preset is availability-gated: the
        // decision falls through to the build default (and never names
        // an engine the process cannot run).
        let config = SelectorConfigBuilder::new()
            .workload_profile(WorkloadProfile::Speed)
            .build();
        let selector = BackendSelector::new(config).unwrap();
        assert!(!selector.available(BackendKind::Jsc));
        let d = selector.for_url_decision("https://example.com/");
        assert_eq!(d.backend, selector.default_backend());
        assert_eq!(d.reason, SelectionReason::Default);
        // The memory profile is a no-op routing-wise without the feature.
        let config = SelectorConfigBuilder::new()
            .workload_profile(WorkloadProfile::Memory)
            .build();
        let selector = BackendSelector::new(config).unwrap();
        assert_eq!(
            selector.for_url("https://example.com/"),
            selector.default_backend()
        );
    }

    #[test]
    fn w281a_profile_outranks_hints_but_not_explicit_config() {
        // The preset beats the automatic origin hints: a memory profile
        // pins QuickJS even for a WASM-heavy origin.
        let config = SelectorConfigBuilder::new()
            .workload_profile(WorkloadProfile::Memory)
            .wasm_heavy_origins(vec!["wasm-site.com".to_string()])
            .build();
        let selector = BackendSelector::new(config).unwrap();
        let d = selector.for_url_decision("https://wasm-site.com/app");
        assert_eq!(d.backend, BackendKind::QuickJS);
        assert_eq!(d.reason, SelectionReason::WorkloadProfile);

        // force_backend still beats the preset (explicit single backend).
        let config = SelectorConfigBuilder::new()
            .workload_profile(WorkloadProfile::Speed)
            .force_backend(BackendKind::QuickJS)
            .build();
        let selector = BackendSelector::new(config).unwrap();
        let d = selector.for_url_decision("https://example.com/");
        assert_eq!(d.backend, BackendKind::QuickJS);
        assert_eq!(d.reason, SelectionReason::Forced);

        // The per-origin backend map still beats the preset.
        let config = SelectorConfigBuilder::new()
            .workload_profile(WorkloadProfile::Speed)
            .backend_map(map(&[("*.mapped.test", "quickjs")]))
            .build();
        let selector = BackendSelector::new(config).unwrap();
        let d = selector.for_url_decision("https://a.mapped.test/");
        assert_eq!(d.backend, BackendKind::QuickJS);
        assert_eq!(d.reason, SelectionReason::BackendMap);
        // …and a non-matching origin under the same config takes the preset.
        let d2 = selector.for_url_decision("https://elsewhere.test/");
        if selector.available(BackendKind::Jsc) {
            assert_eq!(d2.backend, BackendKind::Jsc);
            assert_eq!(d2.reason, SelectionReason::WorkloadProfile);
        } else {
            assert_eq!(d2.backend, BackendKind::QuickJS);
        }
    }

    #[cfg(feature = "backend-jsc")]
    #[test]
    fn w281a_speed_profile_outranks_wasm_hint() {
        // speed → jsc even for a WASM-heavy origin: the preset pins the
        // engine for the workload, the V8 hint does not fire under it.
        let config = SelectorConfigBuilder::new()
            .workload_profile(WorkloadProfile::Speed)
            .wasm_heavy_origins(vec!["wasm-site.com".to_string()])
            .build();
        let selector = BackendSelector::new(config).unwrap();
        let d = selector.for_url_decision("https://wasm-site.com/app");
        assert_eq!(d.backend, BackendKind::Jsc);
        assert_eq!(d.reason, SelectionReason::WorkloadProfile);
    }

    #[cfg(feature = "backend-jsc")]
    #[test]
    fn w281a_profile_beats_stickiness() {
        // A sticky record from an earlier decision does not survive the
        // preset: config outranks the per-origin record.
        let config = SelectorConfigBuilder::new()
            .workload_profile(WorkloadProfile::Speed)
            .build();
        let selector = BackendSelector::new(config).unwrap();
        let (d1, _e) = selector.select_for_url("https://example.com/a");
        assert_eq!(d1.backend, BackendKind::Jsc);
        assert_eq!(d1.reason, SelectionReason::WorkloadProfile);
        let d2 = selector.for_url_decision("https://example.com/b");
        assert_eq!(d2.backend, BackendKind::Jsc);
        assert_eq!(d2.reason, SelectionReason::WorkloadProfile);
    }

    // ---- KYVELIX-W728A: heavy-JS auto engine selection ----

    /// A light document: one tiny script, no module, not an SPA shell.
    fn light_hints() -> SelectionHints {
        SelectionHints {
            script_count: 1,
            script_bytes: 4 * 1024,
            inline_js_bytes: 2 * 1024,
            has_module: false,
            is_spa_shell: false,
        }
    }

    /// A heavy document: past the default 200 KiB / 20-script envelope.
    fn heavy_hints() -> SelectionHints {
        SelectionHints {
            script_count: 48,
            script_bytes: 900 * 1024,
            inline_js_bytes: 300 * 1024,
            has_module: true,
            is_spa_shell: false,
        }
    }

    #[test]
    fn w728a_hints_default_is_light_and_threshold_defaults() {
        assert!(!HeavyJsThresholds::default().is_heavy(&SelectionHints::default()));
        let t = HeavyJsThresholds::default();
        assert!(t.enabled);
        assert_eq!(t.min_script_bytes, HeavyJsThresholds::DEFAULT_BYTES);
        assert_eq!(t.min_script_count, HeavyJsThresholds::DEFAULT_SCRIPTS);
        assert_eq!(t.spa_min_scripts, 1);
        // Not heavy: one tiny script.
        assert!(!t.is_heavy(&light_hints()));
        // Heavy: 48 scripts / 900 KiB.
        assert!(t.is_heavy(&heavy_hints()));
    }

    #[test]
    fn w728a_thresholds_bytes_and_count_either_arm() {
        let t = HeavyJsThresholds::default();
        // Bytes arm alone (2 scripts but 250 KiB).
        let by_bytes = SelectionHints {
            script_count: 2,
            script_bytes: 250 * 1024,
            inline_js_bytes: 0,
            has_module: false,
            is_spa_shell: false,
        };
        assert!(t.is_heavy(&by_bytes));
        // Count arm alone (20 scripts, tiny).
        let by_count = SelectionHints {
            script_count: 20,
            script_bytes: 1024,
            inline_js_bytes: 0,
            has_module: false,
            is_spa_shell: false,
        };
        assert!(t.is_heavy(&by_count));
        // Just below both: not heavy.
        let below = SelectionHints {
            script_count: 19,
            script_bytes: 200 * 1024 - 1,
            inline_js_bytes: 0,
            has_module: false,
            is_spa_shell: false,
        };
        assert!(!t.is_heavy(&below));
        // inline_js_bytes alone can trip the bytes arm.
        let inline_only = SelectionHints {
            script_count: 1,
            script_bytes: 0,
            inline_js_bytes: 220 * 1024,
            has_module: false,
            is_spa_shell: false,
        };
        assert!(t.is_heavy(&inline_only));
    }

    #[test]
    fn w728a_spa_shell_signal_needs_module_and_a_script() {
        let t = HeavyJsThresholds::default();
        let shell = SelectionHints {
            script_count: 1,
            script_bytes: 8 * 1024,
            inline_js_bytes: 0,
            has_module: true,
            is_spa_shell: true,
        };
        assert!(t.is_heavy(&shell));
        // A shell flag without a module does not fire.
        let no_module = SelectionHints {
            has_module: false,
            ..shell
        };
        assert!(!t.is_heavy(&no_module));
        // A module with no script at all does not fire.
        let no_script = SelectionHints {
            script_count: 0,
            ..shell
        };
        assert!(!t.is_heavy(&no_script));
    }

    #[test]
    fn w728a_disabled_switch_never_heavy() {
        let t = HeavyJsThresholds {
            enabled: false,
            ..HeavyJsThresholds::default()
        };
        assert!(!t.is_heavy(&heavy_hints()));
    }

    #[test]
    fn w728a_env_overrides_parse_off_spellings_and_values() {
        // `KYVELIX_HEAVY_JS` off spellings disable; a truthy value keeps on.
        for off in ["0", "false", "FALSE", "off", "no"] {
            let t = HeavyJsThresholds::default().with_str_overrides(Some(off), None, None);
            assert!(!t.enabled, "{off} should disable");
        }
        assert!(
            HeavyJsThresholds::default()
                .with_str_overrides(Some("1"), None, None)
                .enabled
        );
        assert!(
            HeavyJsThresholds::default()
                .with_str_overrides(Some("true"), None, None)
                .enabled
        );
        // Numeric thresholds override; garbage keeps the previous value.
        let t = HeavyJsThresholds::default().with_str_overrides(None, Some("4096"), Some("3"));
        assert_eq!(t.min_script_bytes, 4096);
        assert_eq!(t.min_script_count, 3);
        let g = HeavyJsThresholds::default().with_str_overrides(None, Some("nope"), Some(""));
        assert_eq!(g.min_script_bytes, HeavyJsThresholds::DEFAULT_BYTES);
        assert_eq!(g.min_script_count, HeavyJsThresholds::DEFAULT_SCRIPTS);
    }

    #[test]
    fn w728a_heavy_hints_route_to_jsc_when_available() {
        let selector = BackendSelector::new(SelectorConfig::default()).unwrap();
        let d = selector.for_url_decision_with_hints("https://react.dev/", &heavy_hints());
        if selector.available(BackendKind::Jsc) {
            assert_eq!(d.backend, BackendKind::Jsc);
            assert_eq!(d.reason, SelectionReason::HeavyJs);
            // The routing is real: the handed-out engine is JSC.
            let (kind, engine) =
                selector.select_for_url_with_hints("https://react.dev/", &heavy_hints());
            assert_eq!(kind.backend, BackendKind::Jsc);
            assert_eq!(engine.name(), "jsc");
        } else {
            // Availability-gated: no JSC build stays on the default.
            assert_eq!(d.backend, selector.default_backend());
        }
    }

    #[test]
    fn w728a_light_hints_stay_on_default() {
        // A light document never triggers the heavy switch: it lands on the
        // plain default (build default / extraction-mode QuickJS), whatever
        // that is for this build.
        let selector = BackendSelector::new(SelectorConfig::default()).unwrap();
        let d = selector.for_url_decision_with_hints("https://example.com/", &light_hints());
        // Reason is the default/extraction reason, never HeavyJs.
        assert_ne!(d.reason, SelectionReason::HeavyJs);
        assert_eq!(d.backend, selector.default_backend());
    }

    #[test]
    fn w728a_heavy_never_overrides_force_or_map() {
        // Explicit --js-backend wins over the heavy hint.
        let forced = BackendSelector::new(
            SelectorConfigBuilder::new()
                .force_backend(BackendKind::QuickJS)
                .build(),
        )
        .unwrap();
        let d = forced.for_url_decision_with_hints("https://react.dev/", &heavy_hints());
        assert_eq!(d.backend, BackendKind::QuickJS);
        assert_eq!(d.reason, SelectionReason::Forced);
        // A backend map rule wins over the heavy hint too.
        let mapped = BackendSelector::new(
            SelectorConfigBuilder::new()
                .backend_map(map(&[("*.pinned.test", "quickjs")]))
                .build(),
        )
        .unwrap();
        let d = mapped.for_url_decision_with_hints("https://a.pinned.test/", &heavy_hints());
        assert_eq!(d.backend, BackendKind::QuickJS);
        assert_eq!(d.reason, SelectionReason::BackendMap);
    }

    #[test]
    fn w728a_wasm_origin_hint_outranks_heavy() {
        // WASM-heavy origin (→ V8 when available) outranks the heavy hint.
        let config = SelectorConfigBuilder::new()
            .wasm_heavy_origins(vec!["wasm-site.com".to_string()])
            .build();
        let selector = BackendSelector::new(config).unwrap();
        let d = selector.for_url_decision_with_hints("https://wasm-site.com/app", &heavy_hints());
        if selector.available(BackendKind::V8) {
            assert_eq!(d.backend, BackendKind::V8);
            assert_eq!(d.reason, SelectionReason::WasmHeavyOrigin);
        } else {
            // V8 absent → falls through to the heavy hint (JSC when present).
            assert_ne!(d.reason, SelectionReason::WasmHeavyOrigin);
        }
    }

    #[test]
    fn w728a_memory_profile_pins_quickjs_over_heavy() {
        let selector = BackendSelector::new(
            SelectorConfigBuilder::new()
                .workload_profile(WorkloadProfile::Memory)
                .build(),
        )
        .unwrap();
        let d = selector.for_url_decision_with_hints("https://react.dev/", &heavy_hints());
        assert_eq!(d.backend, BackendKind::QuickJS);
        assert_eq!(d.reason, SelectionReason::WorkloadProfile);
    }

    #[test]
    fn w728a_hints_bypass_ordinary_stickiness() {
        // A light navigation records a QuickJS/Default sticky record; a
        // subsequent heavy navigation on the same origin must still be able
        // to escalate (hints bypass ordinary stickiness).
        let selector = BackendSelector::new(SelectorConfig::default()).unwrap();
        let (light, _e) = selector.select_for_url_with_hints("https://app.test/a", &light_hints());
        assert_ne!(light.reason, SelectionReason::HeavyJs);
        let (heavy, _e) = selector.select_for_url_with_hints("https://app.test/b", &heavy_hints());
        if selector.available(BackendKind::Jsc) {
            assert_eq!(heavy.backend, BackendKind::Jsc);
            assert_eq!(heavy.reason, SelectionReason::HeavyJs);
        } else {
            assert_eq!(heavy.backend, selector.default_backend());
        }
        // Non-hint URL-only query still sees the recorded record as Sticky.
        let d = selector.for_url_decision("https://app.test/c");
        assert_eq!(d.reason, SelectionReason::Sticky);
    }

    #[test]
    fn w728a_url_only_entrypoints_are_unchanged() {
        // Without hints the decision is exactly the pre-W728A default.
        let selector = BackendSelector::new(SelectorConfig::default()).unwrap();
        let d = selector.for_url_decision("https://react.dev/");
        assert_eq!(d.backend, selector.default_backend());
        assert_eq!(d.reason, SelectionReason::Default);
    }

    // ---- KYVELIX-WKA110: weight + profile model (payload/text demotion) ----

    /// The model under test: the measured WKA110 thresholds.
    fn wka110() -> HeavyJsModel {
        HeavyJsModel::measured_defaults()
    }

    fn hints_of(
        script_count: u64,
        script_bytes: u64,
        inline_js_bytes: u64,
        has_module: bool,
        is_spa_shell: bool,
    ) -> SelectionHints {
        SelectionHints {
            script_count,
            script_bytes,
            inline_js_bytes,
            has_module,
            is_spa_shell,
        }
    }

    /// One measured document from the WKA110 workload
    /// (`wka110-report.md` §1): the served-HTML facts the host scan produced,
    /// the verdict the model must reach, whether the page *actually* skipped
    /// page JS on the pin, and whether JSC is measurably faster there.
    struct Row {
        url: &'static str,
        s: SelectionHints,
        p: PageProfile,
        expect: HeavyJsVerdict,
        skip: bool,
        jsc_helps: bool,
        /// WKA107 §3 measured TTE pair `(quickjs_ms, jsc_ms)` where both arms
        /// ran; `None` when the page was not measured head-to-head.
        tte: Option<(u32, u32)>,
    }

    #[allow(clippy::too_many_arguments)]
    fn row(
        url: &'static str,
        (sc, sb, inl, module, shell): (u64, u64, u64, bool, bool),
        (vis, doc, pay, fp, exec): (u64, u64, u64, u64, u64),
        expect: HeavyJsVerdict,
        skip: bool,
        jsc_helps: bool,
        tte: Option<(u32, u32)>,
    ) -> Row {
        Row {
            url,
            s: hints_of(sc, sb, inl, module, shell),
            p: PageProfile {
                document_bytes: doc,
                visible_text_bytes: vis,
                hydration_payload_bytes: pay,
                first_party_script_bytes: fp,
                third_party_script_bytes: 0,
                async_defer_scripts: 0,
                executable_scripts: exec,
                data_scripts: 0,
            },
            expect,
            skip,
            jsc_helps,
            tte,
        }
    }

    /// The measured workload, fetched 2026-12-26 with the Chrome-131 UA and
    /// scanned by the same single-pass algorithm as
    /// `crates/cdp/src/dispatch.rs::js_hints_from_html` (extended with the
    /// [`PageProfile`] fields). `skip` = the pin's recorded tier decision
    /// (wka98 §2 / docs/site-policy.md §2). theguardian.com is absent on
    /// purpose: it answers 403 from this host, so no document could be
    /// measured — its documented shape is covered by
    /// `wka110_thin_heavy_shape_from_the_gate_numbers`.
    #[rustfmt::skip]
    fn wka110_rows() -> Vec<Row> {
        vec![
            // 13-site benchmark set (wka98 §2) · TTE pairs from WKA107 §3 where measured
            row("example.com", (1, 34816, 0, false, false), (132, 577, 0, 34816, 1),
                HeavyJsVerdict::NotHeavy, false, false, None),
            row("news.ycombinator.com", (1, 34816, 0, false, false), (3198, 33282, 0, 34816, 1),
                HeavyJsVerdict::NotHeavy, true, false, None),
            row("en.wikipedia.org/wiki/Main_Page", (5, 40960, 6144, false, false),
                (13681, 261259, 0, 40960, 4), HeavyJsVerdict::NotHeavy, true, false, None),
            row("github.com", (13, 324608, 150528, true, false), (6760, 532077, 0, 140288, 5),
                HeavyJsVerdict::HeavyWeight, false, false, Some((1_880, 2_951))),
            row("vercel.com", (171, 1835008, 372736, false, false),
                (3156, 622145, 352256, 1835008, 164),
                HeavyJsVerdict::DemotedPayload, true, false, Some((330, 1_912))),
            row("nextjs.org", (96, 1113088, 138240, false, false),
                (3697, 267856, 134144, 1113088, 95),
                HeavyJsVerdict::DemotedPayload, true, false, None),
            row("react.dev", (15, 387072, 4096, false, false), (6726, 252513, 0, 352256, 14),
                HeavyJsVerdict::DemotedSufficientText, true, false, None),
            row("usa.gov", (15, 214016, 5120, false, false), (3879, 47985, 0, 214016, 12),
                HeavyJsVerdict::DemotedSufficientText, true, false, Some((493, 1_992))),
            row("bbc.com/news", (58, 1840128, 99328, true, false), (7694, 373939, 0, 98304, 56),
                HeavyJsVerdict::DemotedSufficientText, true, false, None),
            row("developer.mozilla.org", (6, 174080, 0, true, false), (4997, 117687, 0, 174080, 6),
                HeavyJsVerdict::NotHeavy, true, false, None),
            row("kernel.org", (2, 69632, 0, false, false), (1274, 19375, 0, 34816, 2),
                HeavyJsVerdict::NotHeavy, true, false, None),
            row("go.dev", (12, 348160, 0, false, false), (6090, 63607, 0, 348160, 12),
                HeavyJsVerdict::DemotedSufficientText, true, false, None),
            row("lite.cnn.com", (3, 36864, 36864, false, false), (6909, 256883, 0, 36864, 2),
                HeavyJsVerdict::NotHeavy, true, false, None),
            // escalated extras (docs/site-policy.md §2)
            row("discuss.python.org", (15, 543744, 230400, true, false),
                (179, 271728, 0, 251904, 12), HeavyJsVerdict::HeavyWeight, false, false, None),
            row("youtube.com", (39, 1088512, 879616, false, false),
                (114, 914843, 16384, 1088512, 39), HeavyJsVerdict::DemotedPayload, false, false, None),
            row("aliexpress.com", (22, 363520, 154624, false, false),
                (3921, 460372, 0, 189440, 19), HeavyJsVerdict::HeavyWeight, false, true,
                Some((24_121, 13_040))),
            row("etsy.com", (2, 34816, 0, false, false), (36, 779, 0, 0, 2),
                HeavyJsVerdict::NotHeavy, false, false, None),
        ]
    }

    /// WKA110/WKA107 measurement → guardrail table (pre-gate model).
    ///
    /// Before (W728A weight rule): **6 of the 7** JSC selections on the
    /// 13-site benchmark set were pages that then skipped page JS. After
    /// (payload/text demotion): 0. The escalated page where JSC measurably
    /// wins (aliexpress, 13,040 vs 24,121 ms) keeps the JIT, so the quality
    /// false-negative count is 0 in both models.
    #[test]
    fn wka110_measured_workload_fp_fn_table() {
        let m = wka110();
        let w = HeavyJsThresholds::default();
        let rows = wka110_rows();
        let (mut old_fp, mut new_fp) = (0, 0);
        let (mut fn_old, mut fn_new) = (0, 0);
        let mut skipped = 0;
        for r in &rows {
            let old_jit = w.is_heavy(&r.s);
            let v = m.verdict(&w, &r.s, &r.p);
            assert_eq!(v, r.expect, "{}: verdict {:?} for {:?}", r.url, v, r.p);
            if r.skip {
                skipped += 1;
                // Guardrail: a page the tier-0/payload gate will skip must
                // never pay the JIT engine.
                assert!(!v.selects_jit(), "{} must not select JSC", r.url);
                assert!(!old_jit || v.is_demoted(), "{}: demotion expected", r.url);
            }
            if r.jsc_helps {
                // Guardrail: the pages where JSC measurably wins keep it.
                assert!(v.selects_jit(), "{} must keep JSC", r.url);
            }
            if old_jit && r.skip {
                old_fp += 1;
            }
            if v.selects_jit() && r.skip {
                new_fp += 1;
            }
            if !old_jit && r.jsc_helps {
                fn_old += 1;
            }
            if !v.selects_jit() && r.jsc_helps {
                fn_new += 1;
            }
        }
        assert_eq!(rows.len(), 17);
        assert_eq!(
            skipped, 11,
            "11 of the 17 measured documents skipped page JS"
        );
        assert_eq!(old_fp, 6, "W728A weight rule: 6 wasted JSC selections");
        assert_eq!(new_fp, 0, "WKA110 model: 0 wasted JSC selections");
        assert_eq!(fn_old, 0);
        assert_eq!(fn_new, 0, "no JSC-helped page is demoted");
    }

    /// WKA107 §3 folded in: the **post-gate** decision, with the measured TTE
    /// pairs as the cost of a wrong engine choice.
    ///
    /// JSC rebuilds its JS world per navigation (1,295–1,703 ms; dom-prelude
    /// 803–1,193) where QuickJS builds once per target (222–354 ms), so
    /// choosing JSC before the gate wastes 72–88 % of nav on each skipped page:
    /// vercel 1,912→330 ms (−83 %), usa.gov 1,992→493 ms (−75 %), and even on
    /// an **escalated** page with little JS github is 2,951 vs 1,880 ms
    /// (−36 %). The model must therefore (a) stay lean when the gate skipped,
    /// and (b) on escalation only pay JSC when the executable volume amortises
    /// the world build (aliexpress 24,121 vs 13,040 ms keeps JSC).
    #[test]
    fn wka110_after_gate_engine_regret_table() {
        let m = wka110();
        let w = HeavyJsThresholds::default();
        let mut regret_old: u64 = 0; // W728A pre-gate choice, measured pages only
        let mut regret_gate: u64 = 0; // WKA110 post-gate choice
        let mut jit_old = 0;
        let mut jit_gate = 0;
        let mut measured = 0;
        for r in &wka110_rows() {
            let gate = if r.skip {
                Tier0Gate::Skipped
            } else {
                Tier0Gate::Escalated
            };
            let old_jit = w.is_heavy(&r.s);
            let v = m.verdict_after_gate(&w, &r.s, &r.p, gate);
            // (a) a skipped page never pays the JIT engine.
            if r.skip {
                assert_eq!(v, HeavyJsVerdict::DemotedGateSkipped, "{}", r.url);
                assert!(!v.selects_jit());
            }
            // (b) an escalated page keeps JSC only when the volume amortises it.
            if gate == Tier0Gate::Escalated {
                match r.url {
                    "aliexpress.com" | "discuss.python.org" | "youtube.com" => assert!(
                        v.selects_jit(),
                        "{} carries enough executable JS for the JIT",
                        r.url
                    ),
                    _ => assert!(!v.selects_jit(), "{} should stay lean", r.url),
                }
            }
            if old_jit {
                jit_old += 1;
            }
            if v.selects_jit() {
                jit_gate += 1;
            }
            if let Some((qjs, jsc)) = r.tte {
                measured += 1;
                let best = u64::from(qjs.min(jsc));
                let pick_old = u64::from(if old_jit { jsc } else { qjs });
                let pick_gate = u64::from(if v.selects_jit() { jsc } else { qjs });
                regret_old += pick_old - best;
                regret_gate += pick_gate - best;
            }
        }
        assert_eq!(measured, 4, "WKA107 measured four head-to-head pages");
        // W728A pre-gate: github +1,071 ms, vercel +1,582 ms, usa.gov +1,499 ms.
        assert_eq!(regret_old, 4_152, "measured time wasted by the weight rule");
        assert_eq!(regret_gate, 0, "post-gate model picks the faster engine");
        assert_eq!(
            jit_old, 10,
            "the W728A weight rule fired on 10 of 17 documents"
        );
        assert_eq!(
            jit_gate, 3,
            "post-gate JIT only on the volume-heavy escalated set"
        );
    }

    /// Guardrail: a [`PageProfile::unknown`] profile reproduces the W728A
    /// decision exactly (weight rule only) on every measured document, and the
    /// two hint-aware entry points agree.
    #[test]
    fn wka110_unknown_profile_reproduces_w728a() {
        let m = wka110();
        let w = HeavyJsThresholds::default();
        let selector = BackendSelector::new(SelectorConfig::default()).unwrap();
        for r in &wka110_rows() {
            let old = m.verdict(&w, &r.s, &PageProfile::unknown());
            let expect = if w.is_heavy(&r.s) {
                HeavyJsVerdict::HeavyWeight
            } else {
                HeavyJsVerdict::NotHeavy
            };
            assert_eq!(old, expect, "{}", r.url);
            let a = selector.for_url_decision_with_hints("https://x.test/", &r.s);
            let b = selector.for_url_decision_with_profile(
                "https://x.test/",
                &r.s,
                &PageProfile::unknown(),
            );
            assert_eq!(a.backend, b.backend, "{}", r.url);
            assert_eq!(a.reason, b.reason, "{}", r.url);
            assert_eq!(a.budget, b.budget, "{}", r.url);
        }
    }

    /// The theguardian shape (unmeasurable this wave: 403 from this host):
    /// 18,190 visible chars — over the char floor but **under** the 0.015
    /// ratio floor on a 1.65 MB document — plus a big first-party bundle. The
    /// weight rule sees a light page (few scripts), so this is the false
    /// negative the thin-heavy boost exists for.
    #[test]
    fn wka110_thin_heavy_shape_from_the_gate_numbers() {
        let m = wka110();
        let w = HeavyJsThresholds::default();
        let guardian = PageProfile {
            document_bytes: 1_650_000,
            visible_text_bytes: 18_190,
            hydration_payload_bytes: 0,
            first_party_script_bytes: 120 * 1024,
            third_party_script_bytes: 200 * 1024,
            async_defer_scripts: 4,
            executable_scripts: 12,
            data_scripts: 0,
        };
        let light_hints = hints_of(6, 200 * 1024 - 1, 0, true, false);
        assert!(!w.is_heavy(&light_hints));
        assert_eq!(guardian.text_ratio_per_mille(), 11);
        assert_eq!(
            m.verdict(&w, &light_hints, &guardian),
            HeavyJsVerdict::ThinHeavy
        );
        // Same document, but the chart/JSON payload present ⇒ demoted instead.
        let mut with_payload = guardian;
        with_payload.hydration_payload_bytes = 64 * 1024;
        assert_eq!(
            m.verdict(&w, &light_hints, &with_payload),
            HeavyJsVerdict::NotHeavy,
            "a payload-shape document does not need the thin-heavy boost"
        );
        // KYVELIX-WKA119: a thin page whose bundle is *third-party* is the
        // same escalate-and-burn shape as a same-origin one — ownership is not
        // workload (discuss.python.org: 34 KiB 1p + 272 KiB 3p). The boost now
        // reads **total** executable bytes, so 8 KiB + 200 KiB is boosted.
        let mut third_party_only = guardian;
        third_party_only.first_party_script_bytes = 8 * 1024;
        assert_eq!(
            m.verdict(&w, &light_hints, &third_party_only),
            HeavyJsVerdict::ThinHeavy
        );
        // …but a thin page whose *total* executable volume is under the bar is
        // still never boosted (8 KiB 1p + 40 KiB 3p ≪ 64 KiB).
        let mut small_total = guardian;
        small_total.first_party_script_bytes = 8 * 1024;
        small_total.third_party_script_bytes = 40 * 1024;
        assert_eq!(
            m.verdict(&w, &light_hints, &small_total),
            HeavyJsVerdict::NotHeavy
        );
        // A page with no script at all is never boosted.
        assert_eq!(
            m.verdict(&w, &SelectionHints::default(), &guardian),
            HeavyJsVerdict::NotHeavy
        );
    }

    /// Threshold matrix: every arm of [`HeavyJsModel::verdict`], including the
    /// exact boundaries (payload −1 / text −1 byte / ratio −1 per-mille).
    #[test]
    fn wka110_verdict_threshold_matrix() {
        let m = wka110();
        let w = HeavyJsThresholds::default();
        let heavy = hints_of(48, 900 * 1024, 0, false, false);
        assert!(w.is_heavy(&heavy));

        // 1. weight, no profile evidence → HeavyWeight (W728A).
        assert_eq!(
            m.verdict(&w, &heavy, &PageProfile::unknown()),
            HeavyJsVerdict::HeavyWeight
        );
        // 2. weight + payload at/over the threshold → DemotedPayload.
        let payload = PageProfile {
            document_bytes: 500_000,
            visible_text_bytes: 10,
            hydration_payload_bytes: m.payload_demote_bytes,
            ..PageProfile::unknown()
        };
        assert_eq!(
            m.verdict(&w, &heavy, &payload),
            HeavyJsVerdict::DemotedPayload
        );
        // 3. payload one byte under → not demoted (still heavy).
        let under = PageProfile {
            hydration_payload_bytes: m.payload_demote_bytes - 1,
            ..payload
        };
        assert_eq!(m.verdict(&w, &heavy, &under), HeavyJsVerdict::HeavyWeight);
        // 4. weight + sufficient text (chars floor exactly met) → text demote.
        let text = PageProfile {
            document_bytes: 100_000,
            visible_text_bytes: 10_000, // 100 per-mille ≫ 15
            hydration_payload_bytes: 0,
            ..PageProfile::unknown()
        };
        assert_eq!(
            m.verdict(&w, &heavy, &text),
            HeavyJsVerdict::DemotedSufficientText
        );
        // 5. chars over the floor but ratio under it → NOT sufficient
        //    (this is the theguardian/tier-0-ratio shape).
        let thin_ratio = PageProfile {
            document_bytes: 1_000_000,
            visible_text_bytes: 14_999,
            ..text
        };
        assert_eq!(thin_ratio.text_ratio_per_mille(), 14);
        assert_eq!(
            m.verdict(&w, &heavy, &thin_ratio),
            HeavyJsVerdict::HeavyWeight
        );
        // 6. chars under the floor → NOT sufficient even at a big ratio.
        let few_chars = PageProfile {
            document_bytes: 1_000,
            visible_text_bytes: m.min_sufficient_text_bytes - 1,
            ..text
        };
        assert_eq!(
            m.verdict(&w, &heavy, &few_chars),
            HeavyJsVerdict::HeavyWeight
        );
        // 7. payload wins over sufficient text (payload is the stronger skip
        //    signal: vercel/nextjs carry little visible text but 131–344 KiB).
        let both = PageProfile {
            hydration_payload_bytes: 200 * 1024,
            ..text
        };
        assert_eq!(m.verdict(&w, &heavy, &both), HeavyJsVerdict::DemotedPayload);
        // 8. thin + first-party exactly at the threshold → ThinHeavy.
        let thin = PageProfile {
            document_bytes: 200_000,
            visible_text_bytes: 10,
            hydration_payload_bytes: 0,
            first_party_script_bytes: m.thin_executable_script_bytes,
            ..PageProfile::unknown()
        };
        let light = hints_of(3, 150 * 1024, 0, true, false);
        assert!(!w.is_heavy(&light));
        assert_eq!(m.verdict(&w, &light, &thin), HeavyJsVerdict::ThinHeavy);
        // 9. one byte under the total-executable threshold → NotHeavy.
        let under_thin = PageProfile {
            first_party_script_bytes: m.thin_executable_script_bytes - 1,
            ..thin
        };
        assert_eq!(m.verdict(&w, &light, &under_thin), HeavyJsVerdict::NotHeavy);
        // 10. master switch off → the weight rule alone (W728A).
        let off = HeavyJsModel {
            enabled: false,
            ..m
        };
        assert_eq!(
            off.verdict(&w, &heavy, &both),
            HeavyJsVerdict::HeavyWeight,
            "disabled model never demotes"
        );
        assert_eq!(off.verdict(&w, &light, &thin), HeavyJsVerdict::NotHeavy);
    }

    /// The budget policy published on every decision (`wka110-report.md` §4).
    #[test]
    fn wka110_budget_policy_matrix() {
        let m = wka110();
        let profile = PageProfile {
            first_party_script_bytes: 250 * 1024,
            ..PageProfile::unknown()
        };
        let heavy = m.budget(HeavyJsVerdict::HeavyWeight, Some(&profile));
        assert_eq!(heavy.nav_deadline_ms, 90_000);
        assert_eq!(heavy.plateau_floor_chars, 1_000);
        assert_eq!(heavy.script_budget_bytes, 250 * 1024);
        assert_eq!(heavy.source, BudgetSource::HeavyJs);

        let thin = m.budget(HeavyJsVerdict::ThinHeavy, Some(&profile));
        assert_eq!(thin.nav_deadline_ms, 45_000);
        assert_eq!(thin.source, BudgetSource::ThinHeavy);

        for v in [
            HeavyJsVerdict::DemotedPayload,
            HeavyJsVerdict::DemotedSufficientText,
        ] {
            let skip = m.budget(v, Some(&profile));
            assert_eq!(skip.nav_deadline_ms, 0, "skip-likely arms no JS deadline");
            assert_eq!(skip.script_budget_bytes, 0);
            assert_eq!(skip.source, BudgetSource::SkipLikely);
        }

        let default = m.budget(HeavyJsVerdict::NotHeavy, Some(&profile));
        assert_eq!(default, BudgetPolicy::DEFAULT);
        assert_eq!(default.nav_deadline_ms, DEFAULT_ESCALATION_DEADLINE_MS);
        // No profile ⇒ no script budget, but the deadline still applies.
        let heavy_no_profile = m.budget(HeavyJsVerdict::HeavyWeight, None);
        assert_eq!(heavy_no_profile.script_budget_bytes, 0);
        assert_eq!(heavy_no_profile.nav_deadline_ms, 90_000);
    }

    /// Precedence matrix: explicit override > URL hints > payload/text
    /// demotion > heavy-JS > thin-heavy > default. (The code detectors are
    /// only reachable on the code-aware entry points, which take no hints —
    /// unchanged by WKA110.)
    #[test]
    fn wka110_precedence_matrix() {
        let heavy = hints_of(48, 900 * 1024, 0, false, false);
        let demoting = PageProfile {
            document_bytes: 500_000,
            visible_text_bytes: 20_000,
            ..PageProfile::unknown()
        };
        let model = wka110();
        let w = HeavyJsThresholds::default();
        // The model alone: demotion beats the weight rule.
        assert_eq!(
            model.verdict(&w, &heavy, &demoting),
            HeavyJsVerdict::DemotedSufficientText
        );

        // 1. force_backend wins over every hint (and over demotion).
        let forced = BackendSelector::new(
            SelectorConfigBuilder::new()
                .force_backend(BackendKind::Jsc)
                .build(),
        )
        .unwrap();
        let d = forced.for_url_decision_with_profile("https://usa.gov/", &heavy, &demoting);
        assert_eq!(d.backend, BackendKind::Jsc);
        assert_eq!(d.reason, SelectionReason::Forced);
        // …and an explicit force to QuickJS also survives a heavy document.
        let forced_qjs = BackendSelector::new(
            SelectorConfigBuilder::new()
                .force_backend(BackendKind::QuickJS)
                .build(),
        )
        .unwrap();
        let d = forced_qjs.for_url_decision_with_profile(
            "https://github.com/",
            &heavy,
            &PageProfile::unknown(),
        );
        assert_eq!(d.backend, BackendKind::QuickJS);
        assert_eq!(d.reason, SelectionReason::Forced);

        // 2. --backend-map wins over the hints.
        let mapped = BackendSelector::new(
            SelectorConfigBuilder::new()
                .backend_map(map(&[("*.pinned.test", "quickjs")]))
                .build(),
        )
        .unwrap();
        let d = mapped.for_url_decision_with_profile(
            "https://a.pinned.test/",
            &heavy,
            &PageProfile::unknown(),
        );
        assert_eq!(d.backend, BackendKind::QuickJS);
        assert_eq!(d.reason, SelectionReason::BackendMap);

        // 3. workload profile wins over the hints (memory pins QuickJS even
        //    for a heavy document with no demotion evidence).
        let mem = BackendSelector::new(
            SelectorConfigBuilder::new()
                .workload_profile(WorkloadProfile::Memory)
                .build(),
        )
        .unwrap();
        let d = mem.for_url_decision_with_profile(
            "https://github.com/",
            &heavy,
            &PageProfile::unknown(),
        );
        assert_eq!(d.backend, BackendKind::QuickJS);
        assert_eq!(d.reason, SelectionReason::WorkloadProfile);

        // 4. WASM origin hint outranks heavy-JS / demotion.
        let wasm = BackendSelector::new(
            SelectorConfigBuilder::new()
                .wasm_heavy_origins(vec!["wasm-site.com".to_string()])
                .build(),
        )
        .unwrap();
        let d = wasm.for_url_decision_with_profile(
            "https://wasm-site.com/app",
            &heavy,
            &PageProfile::unknown(),
        );
        if wasm.available(BackendKind::V8) {
            assert_eq!(d.reason, SelectionReason::WasmHeavyOrigin);
        }

        // 5. Demotion (default engine) vs heavy-JS (JSC) on the same hints.
        let selector = BackendSelector::new(SelectorConfig::default()).unwrap();
        let jsc = selector.available(BackendKind::Jsc);
        let demoted = selector.for_url_decision_with_profile("https://usa.gov/", &heavy, &demoting);
        assert_eq!(demoted.reason, SelectionReason::HeavyJsDemoted);
        assert!(
            demoted.backend == BackendKind::QuickJS
                || demoted.backend == selector.default_backend(),
            "demotion lands on the lean/default engine, got {:?}",
            demoted.backend
        );
        assert_eq!(demoted.budget.source, BudgetSource::SkipLikely);
        let kept = selector.for_url_decision_with_profile(
            "https://github.com/",
            &heavy,
            &PageProfile::unknown(),
        );
        if jsc {
            assert_eq!(kept.backend, BackendKind::Jsc);
            assert_eq!(kept.reason, SelectionReason::HeavyJs);
            assert_eq!(kept.budget.nav_deadline_ms, 90_000);
        } else {
            assert_eq!(kept.backend, selector.default_backend());
        }

        // 6. Thin-heavy boost reaches JSC on a light-weight document.
        let thin = PageProfile {
            document_bytes: 200_000,
            visible_text_bytes: 10,
            first_party_script_bytes: 200 * 1024,
            ..PageProfile::unknown()
        };
        let light = hints_of(3, 100 * 1024, 0, true, false);
        let d = selector.for_url_decision_with_profile("https://app.test/", &light, &thin);
        if jsc {
            assert_eq!(d.backend, BackendKind::Jsc);
            assert_eq!(d.reason, SelectionReason::ThinHeavyJs);
            assert_eq!(d.budget.nav_deadline_ms, 45_000);
        }

        // 7. Nothing fires → the plain default.
        let d = selector.for_url_decision_with_profile(
            "https://example.com/",
            &hints_of(1, 4 * 1024, 2 * 1024, false, false),
            &PageProfile::unknown(),
        );
        assert_eq!(d.backend, selector.default_backend());
        assert!(matches!(
            d.reason,
            SelectionReason::Default | SelectionReason::ExtractionMode
        ));
        assert_eq!(d.budget, BudgetPolicy::DEFAULT);
    }

    /// WKA107: the pre-gate choice is the lean engine on purpose, the gate
    /// revision is what may pay the JIT, and the gate outcome is on the
    /// decision so a trace can prove which stage chose the engine.
    #[test]
    fn wka110_provisional_and_gate_boundary_api() {
        let selector = BackendSelector::new(SelectorConfig::default()).unwrap();
        let jsc = selector.available(BackendKind::Jsc);
        // The engine a "lean" decision lands on: QuickJS in extraction mode,
        // the build default otherwise (JSC by directive — W295A).
        let lean = if extraction_mode_enabled() {
            BackendKind::QuickJS
        } else {
            selector.default_backend()
        };

        // Pre-gate: never a hint-driven escalation, even for a document the
        // weight rule calls heavy.
        let p = selector.for_url_decision_provisional("https://vercel.com/");
        assert_ne!(
            p.reason,
            SelectionReason::HeavyJs,
            "no JIT hint before the gate"
        );
        assert_eq!(p.backend, lean);
        assert_eq!(p.gate, Tier0Gate::Unknown);
        assert_eq!(p.budget, BudgetPolicy::DEFAULT);

        // Gate skipped → lean engine + no JS deadline, whatever the document
        // weighs (the −83 %/−75 % class).
        let heavy = hints_of(171, 1835008, 372736, false, false);
        let profile = PageProfile {
            document_bytes: 622145,
            visible_text_bytes: 3156,
            hydration_payload_bytes: 352256,
            first_party_script_bytes: 1835008,
            executable_scripts: 164,
            ..PageProfile::unknown()
        };
        let (skip, _e) = selector.select_for_url_after_gate(
            "https://vercel.com/",
            &heavy,
            &profile,
            Tier0Gate::Skipped,
        );
        assert_eq!(skip.backend, lean);
        assert_eq!(skip.reason, SelectionReason::GateSkipped);
        assert_eq!(skip.gate, Tier0Gate::Skipped);
        assert_eq!(skip.budget.source, BudgetSource::SkipLikely);
        assert_eq!(skip.budget.nav_deadline_ms, 0);

        // Gate escalated, big executable volume → JIT (aliexpress class).
        let ali = PageProfile {
            document_bytes: 460372,
            visible_text_bytes: 3921,
            hydration_payload_bytes: 0,
            first_party_script_bytes: 189440,
            executable_scripts: 19,
            ..PageProfile::unknown()
        };
        let (esc, _e) = selector.select_for_url_after_gate(
            "https://aliexpress.com/",
            &heavy,
            &ali,
            Tier0Gate::Escalated,
        );
        assert_eq!(esc.gate, Tier0Gate::Escalated);
        if jsc {
            assert_eq!(esc.backend, BackendKind::Jsc);
            assert_eq!(esc.reason, SelectionReason::HeavyJs);
            assert_eq!(esc.budget.source, BudgetSource::HeavyJs);
            assert_eq!(esc.budget.nav_deadline_ms, 90_000);
        }

        // Gate escalated, small executable volume → lean (github class, −36 %).
        let gh = PageProfile {
            document_bytes: 532077,
            visible_text_bytes: 6760,
            hydration_payload_bytes: 0,
            first_party_script_bytes: 140288,
            executable_scripts: 5,
            ..PageProfile::unknown()
        };
        let d = selector.for_url_decision_after_gate(
            "https://github.com/",
            &hints_of(13, 324608, 150528, true, false),
            &gh,
            Tier0Gate::Escalated,
        );
        assert_eq!(d.backend, lean, "low volume stays lean");
        assert_eq!(d.reason, SelectionReason::HeavyJsDemoted);
        assert!(
            d.budget.nav_deadline_ms > 0,
            "an escalated page keeps a JS deadline"
        );
    }

    /// The escalated-JIT bar: both arms must be met (bytes **and** executable
    /// script count), and it is unavailable without a measured profile.
    #[test]
    fn wka110_escalated_volume_bar() {
        let m = wka110();
        let w = HeavyJsThresholds::default();
        let heavy = hints_of(48, 900 * 1024, 0, false, false);
        let base = PageProfile {
            document_bytes: 400_000,
            visible_text_bytes: 10,
            hydration_payload_bytes: 0,
            first_party_script_bytes: m.escalated_min_total_script_bytes,
            executable_scripts: m.escalated_min_executable_scripts,
            ..PageProfile::unknown()
        };
        assert!(m.escalated_volume_worth_jit(&base));
        // One byte under the byte bar.
        let few_bytes = PageProfile {
            first_party_script_bytes: m.escalated_min_total_script_bytes - 1,
            ..base
        };
        assert!(!m.escalated_volume_worth_jit(&few_bytes));
        assert_eq!(
            m.verdict_after_gate(&w, &heavy, &few_bytes, Tier0Gate::Escalated),
            HeavyJsVerdict::DemotedLowVolume
        );
        // One script under the count bar.
        let few_scripts = PageProfile {
            executable_scripts: m.escalated_min_executable_scripts - 1,
            ..base
        };
        assert!(!m.escalated_volume_worth_jit(&few_scripts));
        assert_eq!(
            m.verdict_after_gate(&w, &heavy, &few_scripts, Tier0Gate::Escalated),
            HeavyJsVerdict::DemotedLowVolume
        );
        // Both bars met → the JIT verdict survives the gate.
        assert_eq!(
            m.verdict_after_gate(&w, &heavy, &base, Tier0Gate::Escalated),
            HeavyJsVerdict::HeavyWeight
        );
        // A light document that escalated stays lean (example.com class): the
        // weight rule does not fire, so only the thin-bundle arm can reach the
        // JIT — and the volume bar then still demotes it.
        let light = hints_of(1, 34816, 0, false, false);
        assert_eq!(
            m.verdict_after_gate(&w, &light, &few_bytes, Tier0Gate::Escalated),
            HeavyJsVerdict::DemotedLowVolume
        );
        let tiny = PageProfile {
            first_party_script_bytes: 34816,
            executable_scripts: 1,
            ..few_bytes
        };
        assert_eq!(
            m.verdict_after_gate(&w, &light, &tiny, Tier0Gate::Escalated),
            HeavyJsVerdict::NotHeavy
        );
        // No profile: the weight rule alone decides (W728A fallback).
        assert_eq!(
            m.verdict_after_gate(&w, &heavy, &PageProfile::unknown(), Tier0Gate::Escalated),
            HeavyJsVerdict::HeavyWeight
        );
        // Gate parsed from the label a host would pass through.
        assert_eq!(Tier0Gate::from_str("skipped"), Some(Tier0Gate::Skipped));
        assert_eq!(Tier0Gate::from_str("ESCALATED"), Some(Tier0Gate::Escalated));
        assert_eq!(Tier0Gate::from_str("sufficient"), Some(Tier0Gate::Skipped));
        assert_eq!(Tier0Gate::from_str("???"), None);
        assert_eq!(Tier0Gate::Escalated.as_str(), "escalated");
    }

    /// Env overrides for the model: only "off" spellings disable it, numbers
    /// parse, garbage is ignored (a malformed env can never silently demote).
    #[test]
    fn wka110_model_env_overrides_parse() {
        for off in ["0", "false", "FALSE", "off", "no"] {
            let m = HeavyJsModel::measured_defaults().with_str_overrides(
                Some(off),
                None,
                None,
                None,
                None,
                None,
                None,
                None,
            );
            assert!(!m.enabled, "{off} should disable");
        }
        assert!(
            HeavyJsModel::measured_defaults()
                .with_str_overrides(Some("1"), None, None, None, None, None, None, None)
                .enabled
        );
        let m = HeavyJsModel::measured_defaults().with_str_overrides(
            None,
            Some("4096"),
            Some("500"),
            Some("40"),
            Some("131072"),
            Some("120000"),
            Some("262144"),
            Some("24"),
        );
        assert_eq!(m.payload_demote_bytes, 4096);
        assert_eq!(m.min_sufficient_text_bytes, 500);
        assert_eq!(m.min_sufficient_ratio_per_mille, 40);
        assert_eq!(m.thin_executable_script_bytes, 131_072);
        assert_eq!(m.heavy_nav_deadline_ms, 120_000);
        assert_eq!(m.escalated_min_total_script_bytes, 262_144);
        assert_eq!(m.escalated_min_executable_scripts, 24);
        let g = HeavyJsModel::measured_defaults().with_str_overrides(
            None,
            Some("nope"),
            Some(""),
            Some("x"),
            None,
            None,
            Some("y"),
            None,
        );
        assert_eq!(g.payload_demote_bytes, HeavyJsModel::DEFAULT_PAYLOAD_BYTES);
        assert_eq!(
            g.min_sufficient_text_bytes,
            HeavyJsModel::DEFAULT_TEXT_BYTES
        );
        assert_eq!(
            g.min_sufficient_ratio_per_mille,
            HeavyJsModel::DEFAULT_TEXT_RATIO_PER_MILLE
        );
        assert_eq!(
            g.escalated_min_total_script_bytes,
            HeavyJsModel::DEFAULT_ESCALATED_TOTAL_BYTES
        );
        // The defaults are the measured thresholds documented in the report.
        let d = HeavyJsModel::measured_defaults();
        assert_eq!(d.payload_demote_bytes, 2048);
        assert_eq!(d.min_sufficient_text_bytes, 200);
        assert_eq!(d.min_sufficient_ratio_per_mille, 15);
        assert_eq!(d.thin_executable_script_bytes, 65_536);
        assert_eq!(d.escalated_min_total_script_bytes, 163_840);
        assert_eq!(d.escalated_min_executable_scripts, 10);
        assert_eq!(d.heavy_nav_deadline_ms, 90_000);
        assert_eq!(d.thin_nav_deadline_ms, 45_000);
        assert_eq!(d.plateau_floor_chars, 1_000);
        assert_eq!(PageProfile::unknown().text_ratio_per_mille(), 0);
        // WKA119 defaults: total-executable bar + volume-only arm + template.
        assert_eq!(d.escalated_big_total_script_bytes, 229_376);
        assert_eq!(d.template_first_party_max_bytes, 16_384);
        assert_eq!(PageProfile::unknown().total_executable_script_bytes(), 0);
    }

    /// KYVELIX-WKA119 — the env plumbing for the two knobs the re-base added,
    /// and the deprecated alias for the escalated byte bar.
    #[test]
    fn wka119_extended_overrides_parse() {
        let m = HeavyJsModel::measured_defaults()
            .with_str_overrides(None, None, None, None, None, None, Some("200704"), None)
            .with_extended_overrides(Some("393216"), Some("0"));
        assert_eq!(m.escalated_min_total_script_bytes, 200_704);
        assert_eq!(m.escalated_big_total_script_bytes, 393_216);
        assert_eq!(m.template_first_party_max_bytes, 0);
        // Garbage keeps the previous value (never silently disables an arm).
        let g = HeavyJsModel::measured_defaults().with_extended_overrides(Some("nope"), Some(""));
        assert_eq!(
            g.escalated_big_total_script_bytes,
            HeavyJsModel::DEFAULT_ESCALATED_BIG_TOTAL_BYTES
        );
        assert_eq!(
            g.template_first_party_max_bytes,
            HeavyJsModel::DEFAULT_TEMPLATE_1P_MAX_BYTES
        );
    }

    /// KYVELIX-WKA119 — party classification: registrable domain (eTLD+1) plus
    /// known same-org asset CDNs, so an operator's own CDN is not "third
    /// party" (`github.githubassets.com` scored `1p0K/3p170K` before WKA119).
    #[test]
    fn wka119_party_classification() {
        // Host / registrable-domain plumbing.
        assert_eq!(host_of("https://github.com/a/b"), Some("github.com"));
        assert_eq!(host_of("//cdn.example.com/x.js"), Some("cdn.example.com"));
        assert_eq!(host_of("https://user@h.test:8443/p?q#f"), Some("h.test"));
        assert_eq!(host_of("example.com."), Some("example.com"));
        assert_eq!(host_of(""), None);
        assert_eq!(registrable_domain("www.github.com"), "github.com");
        assert_eq!(registrable_domain("static.example.co.uk"), "example.co.uk");
        assert_eq!(registrable_domain("example.com"), "example.com");
        assert_eq!(registrable_domain("localhost"), "localhost");
        assert_eq!(registrable_domain("127.0.0.1"), "127.0.0.1");
        assert_eq!(registrable_domain("[::1]"), "[::1]");

        // Rule 1: inline / relative / document-local schemes.
        for src in [
            "",
            "js/app.js",
            "./app.js",
            "/static/app.js",
            "data:text/js,1",
            "blob:https://x.test/1",
        ] {
            assert_eq!(
                script_party("https://example.com/", src),
                ScriptParty::FirstParty,
                "{src} should be first-party"
            );
        }
        // Rule 2/3: same host, same registrable domain (incl. multi-label TLD).
        assert_eq!(
            script_party("https://example.com/", "https://example.com/a.js"),
            ScriptParty::FirstParty
        );
        assert_eq!(
            script_party(
                "https://www.example.co.uk/",
                "https://static.example.co.uk/a.js"
            ),
            ScriptParty::FirstParty
        );
        // Rule 5: cross-registrable-domain stays third-party — and the classic
        // sibling-suffix trap (`notexample.com` vs `example.com`) never merges.
        assert_eq!(
            script_party("https://example.com/", "https://cdn.jsdelivr.net/a.js"),
            ScriptParty::ThirdParty
        );
        assert_eq!(
            script_party("https://example.com/", "https://notexample.com/a.js"),
            ScriptParty::ThirdParty
        );
        // Rule 4: the operator's own asset CDNs (WKA119 required set).
        for (doc, src) in [
            (
                "https://github.com/",
                "https://github.githubassets.com/assets/app.js",
            ),
            (
                "https://bbc.com/news",
                "https://static.bbci.co.uk/frameworks/x.js",
            ),
            (
                "https://www.bbc.co.uk/news",
                "https://static.bbci.co.uk/frameworks/x.js",
            ),
            ("https://www.google.com/", "https://www.gstatic.com/x.js"),
            ("https://www.google.com/", "https://r1.googlevideo.com/y.js"),
            (
                "https://www.aliexpress.com/",
                "https://ae01.alicdn.com/kf/x.js",
            ),
            (
                "https://www.alibaba.com/",
                "https://ae01.alicdn.com/kf/x.js",
            ),
            (
                "https://en.wikipedia.org/",
                "https://upload.wikimedia.org/x.js",
            ),
        ] {
            assert_eq!(
                script_party(doc, src),
                ScriptParty::FirstParty,
                "{doc} + {src} should be first-party"
            );
            assert!(is_first_party_script(doc, src));
        }
        // An unrelated CDN of an unrelated operator stays third-party even for
        // a mapped document (the map is per-operator, not a wildcard).
        assert_eq!(
            script_party("https://github.com/", "https://cdn.jsdelivr.net/a.js"),
            ScriptParty::ThirdParty
        );
        // Operator-configured map (`KYVELIX_1P_CDN_SUFFIXES` semantics).
        let extra: &[(&str, &str)] = &[("python.org", "py-cdn.test")];
        assert_eq!(
            script_party_with_extra(
                "https://discuss.python.org/",
                "https://a.py-cdn.test/x.js",
                extra
            ),
            ScriptParty::FirstParty
        );
        assert_eq!(
            script_party_with_extra(
                "https://discuss.python.org/",
                "https://a.py-cdn.test/x.js",
                &[]
            ),
            ScriptParty::ThirdParty
        );
        // Symmetric: the pair matches whichever side is the document.
        assert_eq!(
            script_party_with_extra(
                "https://a.py-cdn.test/",
                "https://www.python.org/x.js",
                extra
            ),
            ScriptParty::FirstParty
        );
        // Unparsable document URL → the pre-WKA119 "assume own" default.
        assert_eq!(
            script_party("", "https://cdn.jsdelivr.net/a.js"),
            ScriptParty::FirstParty
        );
        assert_eq!(ScriptParty::FirstParty.as_str(), "1p");
        assert_eq!(ScriptParty::ThirdParty.as_str(), "3p");
    }

    /// KYVELIX-WKA119 — the demotion rule now weighs **total** executable
    /// bytes, so a page whose real workload is a third-party app bundle is not
    /// demoted to the interpreter (discuss.python.org +70 %, WKA118 §4), while
    /// github (few tags) and the template shape still stay lean.
    #[test]
    fn wka119_total_executable_rule() {
        let m = wka110();
        let w = HeavyJsThresholds::default();
        // Measured shapes (WKA118 §4 / WKA110 §1): (1p, 3p, exec).
        let discuss = PageProfile {
            document_bytes: 271_728,
            visible_text_bytes: 179,
            first_party_script_bytes: 34 * 1024,
            third_party_script_bytes: 272 * 1024,
            executable_scripts: 9,
            ..PageProfile::unknown()
        };
        assert_eq!(discuss.total_executable_script_bytes(), 306 * 1024);
        assert_eq!(discuss.first_party_script_per_mille(), 111);
        assert!(
            m.escalated_volume_worth_jit(&discuss),
            "306 KiB of executable JS is worth the JIT whoever serves it"
        );
        assert_eq!(
            m.verdict_after_gate(
                &w,
                &hints_of(15, 543_744, 230_400, true, false),
                &discuss,
                Tier0Gate::Escalated
            ),
            HeavyJsVerdict::HeavyWeight,
            "discuss.python.org must return to the JIT engine"
        );
        // github: the party fix moves its 170 KiB into 1p, but it is still 5
        // tags of a 170 KiB total → lean (the −30 %/−36 % measurement).
        let github = PageProfile {
            document_bytes: 532_077,
            visible_text_bytes: 6_760,
            first_party_script_bytes: 170 * 1024,
            third_party_script_bytes: 0,
            executable_scripts: 5,
            ..PageProfile::unknown()
        };
        assert!(!m.escalated_volume_worth_jit(&github));
        assert_eq!(
            m.verdict_after_gate(
                &w,
                &hints_of(13, 324_608, 150_528, true, false),
                &github,
                Tier0Gate::Escalated
            ),
            HeavyJsVerdict::DemotedLowVolume
        );
        // github before the party fix (`1p0K/3p170K`) reaches the same verdict:
        // the rule is party-independent for this shape.
        let github_unwired = PageProfile {
            first_party_script_bytes: 0,
            third_party_script_bytes: 170 * 1024,
            ..github
        };
        assert_eq!(
            m.verdict_after_gate(
                &w,
                &hints_of(13, 324_608, 150_528, true, false),
                &github_unwired,
                Tier0Gate::Escalated
            ),
            HeavyJsVerdict::DemotedLowVolume
        );
        // aliexpress keeps the JIT (1p 169 KiB + 3p, 18 tags).
        let aliexpress = PageProfile {
            document_bytes: 460_372,
            visible_text_bytes: 3_921,
            first_party_script_bytes: 169 * 1024,
            third_party_script_bytes: 34 * 1024,
            executable_scripts: 18,
            ..PageProfile::unknown()
        };
        assert!(m.escalated_volume_worth_jit(&aliexpress));
        assert_eq!(
            m.verdict_after_gate(
                &w,
                &hints_of(22, 363_520, 154_624, false, false),
                &aliexpress,
                Tier0Gate::Escalated
            ),
            HeavyJsVerdict::HeavyWeight
        );
        // Template demotion — the only surviving 1p use: a document with 8 KiB
        // of its own code is a shell for someone else's widgets.
        let template = PageProfile {
            document_bytes: 271_728,
            visible_text_bytes: 179,
            first_party_script_bytes: 8 * 1024,
            third_party_script_bytes: 174 * 1024,
            executable_scripts: 12,
            ..PageProfile::unknown()
        };
        assert_eq!(template.total_executable_script_bytes(), 182 * 1024);
        assert!(
            !m.escalated_volume_worth_jit(&template),
            "no app code of its own ⇒ do not pay the JIT"
        );
        // Volume-only arm: a big aggregate over few tags still means big JS.
        let big_few_tags = PageProfile {
            first_party_script_bytes: 0,
            third_party_script_bytes: 300 * 1024,
            executable_scripts: 3,
            ..template
        };
        assert!(m.escalated_volume_worth_jit(&big_few_tags));
        // Disabling either arm restores the old shape without panicking.
        let no_template = HeavyJsModel {
            template_first_party_max_bytes: 0,
            ..m
        };
        assert!(no_template.escalated_volume_worth_jit(&template));
        let no_big = HeavyJsModel {
            escalated_big_total_script_bytes: 0,
            ..m
        };
        assert!(!no_big.escalated_volume_worth_jit(&big_few_tags));
        // Guardrail: a tier-0-skipped page never reaches the volume rule.
        assert_eq!(
            m.verdict_after_gate(
                &w,
                &hints_of(15, 543_744, 230_400, true, false),
                &discuss,
                Tier0Gate::Skipped
            ),
            HeavyJsVerdict::DemotedGateSkipped
        );
        // Guardrail: `PageProfile::unknown()` is still W728A bit-for-bit.
        for h in [
            hints_of(1, 34_816, 0, false, false),
            hints_of(13, 324_608, 150_528, true, false),
            hints_of(48, 900 * 1024, 0, false, false),
        ] {
            let old = if w.is_heavy(&h) {
                HeavyJsVerdict::HeavyWeight
            } else {
                HeavyJsVerdict::NotHeavy
            };
            assert_eq!(m.verdict(&w, &h, &PageProfile::unknown()), old);
            assert_eq!(
                m.verdict_after_gate(&w, &h, &PageProfile::unknown(), Tier0Gate::Escalated),
                old
            );
            assert_eq!(
                m.verdict_after_gate(&w, &h, &PageProfile::unknown(), Tier0Gate::Unknown),
                old
            );
        }
    }

    // ---- KYVELIX-WKA149: the per-path budget API -------------------------
    //
    // These tests pin the *pure* API only: nothing here asserts that text is
    // recovered, because nothing recovers text until cdp reads the policy
    // (module doc, "What cdp must do"). The +12.9 K / +8.5 % are projections.

    /// The three motivating shapes (`wka126-report.md`, `wka131-report.md`,
    /// `wka147-report.md` §3) plus a light page.
    fn wka149_aliexpress() -> PageProfile {
        PageProfile {
            document_bytes: 190_000,
            visible_text_bytes: 4_500,
            first_party_script_bytes: 169 * 1024,
            third_party_script_bytes: 120 * 1024,
            async_defer_scripts: 3,
            executable_scripts: 18,
            ..PageProfile::unknown()
        }
    }

    fn wka149_guardian() -> PageProfile {
        PageProfile {
            document_bytes: 120_000,
            visible_text_bytes: 1_200,
            first_party_script_bytes: 210 * 1024,
            third_party_script_bytes: 80 * 1024,
            async_defer_scripts: 12,
            executable_scripts: 26,
            ..PageProfile::unknown()
        }
    }

    fn wka149_grafana() -> PageProfile {
        PageProfile {
            document_bytes: 900_000,
            visible_text_bytes: 900,
            first_party_script_bytes: 820 * 1024,
            third_party_script_bytes: 40 * 1024,
            async_defer_scripts: 2,
            executable_scripts: 9,
            ..PageProfile::unknown()
        }
    }

    fn wka149_light() -> PageProfile {
        PageProfile {
            document_bytes: 8_000,
            visible_text_bytes: 6_000,
            first_party_script_bytes: 2_048,
            executable_scripts: 1,
            ..PageProfile::unknown()
        }
    }

    /// The four classes are exactly the measured buckets: 0 / 20 s / 45 s / 90 s.
    #[test]
    fn wka149_budget_classes_are_the_four_measured_buckets() {
        assert_eq!(BudgetClass::Skip.nav_deadline_ms(), 0);
        assert_eq!(BudgetClass::Default.nav_deadline_ms(), 20_000);
        assert_eq!(BudgetClass::Escalated.nav_deadline_ms(), 45_000);
        assert_eq!(BudgetClass::FrameStorm.nav_deadline_ms(), 90_000);
        assert_eq!(BudgetClass::Default, BudgetClass::default());
        assert_eq!(BudgetClass::ALL.len(), 4);
        for class in BudgetClass::ALL {
            assert_eq!(class.plateau_floor_chars(), 1_000);
            assert_eq!(BudgetClass::from_str(class.as_str()), Some(class));
            assert_eq!(
                BudgetClass::of_deadline_ms(class.nav_deadline_ms()),
                Some(class)
            );
        }
        assert_eq!(
            BudgetClass::from_str("  FRAME_STORM "),
            Some(BudgetClass::FrameStorm)
        );
        assert_eq!(BudgetClass::from_str("90s"), Some(BudgetClass::FrameStorm));
        assert_eq!(BudgetClass::from_str("nonsense"), None);
        assert_eq!(BudgetClass::of_deadline_ms(1_000), None);
        // The classes and the WKA110 provenance buckets are one vocabulary.
        assert_eq!(BudgetClass::Skip.default_source(), BudgetSource::SkipLikely);
        assert_eq!(BudgetClass::Default.default_source(), BudgetSource::Default);
        assert_eq!(
            BudgetClass::Escalated.default_source(),
            BudgetSource::ThinHeavy
        );
        assert_eq!(
            BudgetClass::FrameStorm.default_source(),
            BudgetSource::HeavyJs
        );
    }

    /// `unknown()` is exactly today's behaviour, on every path.
    #[test]
    fn wka149_unknown_is_todays_behaviour() {
        let unknown = BudgetPolicy::unknown();
        assert_eq!(unknown, BudgetPolicy::DEFAULT);
        assert_eq!(unknown.nav_deadline_ms, DEFAULT_ESCALATION_DEADLINE_MS);
        assert_eq!(unknown.plateau_floor_chars, DEFAULT_PLATEAU_FLOOR_CHARS);
        assert_eq!(unknown.script_budget_bytes, 0);
        assert_eq!(unknown.first_party_script_budget_bytes, 0);
        assert_eq!(unknown.class, BudgetClass::Default);
        assert_eq!(unknown.source, BudgetSource::Default);
        assert!(unknown.class_deadline_matches());

        // A Default class is byte-identical to today's policy for ANY profile.
        for profile in [
            PageProfile::unknown(),
            wka149_aliexpress(),
            wka149_guardian(),
            wka149_light(),
        ] {
            assert_eq!(
                BudgetPolicy::for_class(BudgetClass::Default, &profile),
                BudgetPolicy::unknown()
            );
        }

        // Empty config + unmeasured profile == today (step 4, 20 s fallback).
        let config = BudgetConfig::default();
        assert!(config.is_empty());
        assert_eq!(
            config.resolve("https://example.com/", None, &PageProfile::unknown()),
            BudgetPolicy::unknown()
        );

        // A caller that never supplies a profile keeps the pre-WKA149 decision.
        let selector = BackendSelector::new(SelectorConfig::default()).unwrap();
        assert_eq!(
            selector.for_url_decision("https://example.com/page").budget,
            BudgetPolicy::DEFAULT
        );
        assert_eq!(
            selector
                .for_url_decision_after_gate(
                    "https://example.com/page",
                    &hints_of(1, 1_024, 0, false, false),
                    &PageProfile::unknown(),
                    Tier0Gate::Unknown,
                )
                .budget,
            BudgetPolicy::DEFAULT
        );
    }

    /// The class mapping for the three cited cases (+ the light-page floor).
    #[test]
    fn wka149_class_for_the_three_motivating_cases() {
        // aliexpress: thin shell, 18 executable scripts, 1p 169 KiB + 3p, few
        // async/defer bundles — live hydration still arriving at 20 s.
        assert_eq!(
            BudgetClass::class_for(&wka149_aliexpress()),
            BudgetClass::Escalated
        );
        // theguardian: heavy AND many async/defer bundles — the render itself
        // continues past 20 s.
        assert_eq!(
            BudgetClass::class_for(&wka149_guardian()),
            BudgetClass::FrameStorm
        );
        // grafana: a single big SPA bundle — it must NEVER inherit the 90 s
        // class (WKA126: grafana blew the CLI's 60 s attempt budget 5/5 with
        // the in-script stop disabled).
        assert_eq!(
            BudgetClass::class_for(&wka149_grafana()),
            BudgetClass::Escalated
        );
        assert_ne!(
            BudgetClass::class_for(&wka149_grafana()),
            BudgetClass::FrameStorm
        );
        // Light pages and unmeasured profiles keep today's 20 s.
        assert_eq!(
            BudgetClass::class_for(&wka149_light()),
            BudgetClass::Default
        );
        assert_eq!(
            BudgetClass::class_for(&PageProfile::unknown()),
            BudgetClass::Default
        );

        // `Skip` is gate-authoritative: only a real skip may arm 0.
        assert_eq!(
            BudgetClass::for_gate(Tier0Gate::Skipped, &wka149_aliexpress()),
            BudgetClass::Skip
        );
        assert_eq!(
            BudgetClass::for_gate(Tier0Gate::Escalated, &wka149_aliexpress()),
            BudgetClass::Escalated
        );
        assert_eq!(
            BudgetClass::for_gate(Tier0Gate::Escalated, &PageProfile::unknown()),
            BudgetClass::Default
        );
        assert_eq!(
            BudgetClass::for_gate(Tier0Gate::Unknown, &wka149_guardian()),
            BudgetClass::FrameStorm
        );
        for profile in [wka149_aliexpress(), wka149_guardian(), wka149_light()] {
            for gate in [Tier0Gate::Unknown, Tier0Gate::Escalated] {
                assert_ne!(
                    BudgetClass::for_gate(gate, &profile),
                    BudgetClass::Skip,
                    "a predicted skip must never arm no deadline"
                );
            }
        }

        // The policies those classes produce.
        let escalated = BudgetPolicy::for_class(BudgetClass::Escalated, &wka149_aliexpress());
        assert_eq!(escalated.nav_deadline_ms, 45_000);
        assert_eq!(escalated.plateau_floor_chars, 1_000);
        assert_eq!(
            escalated.script_budget_bytes,
            wka149_aliexpress().total_executable_script_bytes()
        );
        assert_eq!(escalated.first_party_script_budget_bytes, 169 * 1024);
        assert_eq!(escalated.source, BudgetSource::ThinHeavy);
        assert!(escalated.class_deadline_matches());

        let storm = BudgetPolicy::for_class(BudgetClass::FrameStorm, &wka149_guardian());
        assert_eq!(storm.nav_deadline_ms, 90_000);
        assert_eq!(storm.source, BudgetSource::HeavyJs);

        let skip = BudgetPolicy::for_class(BudgetClass::Skip, &wka149_aliexpress());
        assert_eq!(skip.nav_deadline_ms, 0);
        assert_eq!(skip.script_budget_bytes, 0);
        assert_eq!(skip.first_party_script_budget_bytes, 0);
        assert_eq!(skip.source, BudgetSource::SkipLikely);
    }

    /// Precedence: explicit override > URL/pattern rule > class > 20 s fallback.
    #[test]
    fn wka149_precedence_matrix() {
        let profile = wka149_aliexpress();
        let class = BudgetClass::class_for(&profile);
        assert_eq!(class, BudgetClass::Escalated);
        let url = "https://www.aliexpress.com/item/1.html";

        // 3. class default.
        let class_only = BudgetConfig::default().resolve(url, Some(class), &profile);
        assert_eq!(class_only.nav_deadline_ms, 45_000);
        assert_eq!(class_only.source, BudgetSource::ThinHeavy);

        // 2. rule beats class; the most specific rule wins.
        let config = BudgetConfig::default()
            .with_rule("*.aliexpress.com", 30_000)
            .with_rule("www.aliexpress.com", 35_000);
        let ruled = config.resolve(url, Some(class), &profile);
        assert_eq!(ruled.nav_deadline_ms, 35_000);
        assert_eq!(ruled.source, BudgetSource::Rule);
        assert_eq!(ruled.class, class, "the class still records the profile");
        assert_eq!(ruled.plateau_floor_chars, 1_000);
        assert!(!ruled.class_deadline_matches());
        // The wildcard rule still applies to a different subdomain.
        assert_eq!(
            config
                .resolve("https://m.aliexpress.com/x", Some(class), &profile)
                .nav_deadline_ms,
            30_000
        );

        // 1. explicit override beats both.
        let explicit =
            config
                .clone()
                .with_explicit_deadline(7_000)
                .resolve(url, Some(class), &profile);
        assert_eq!(explicit.nav_deadline_ms, 7_000);
        assert_eq!(explicit.source, BudgetSource::Explicit);
        // `Some(0)` is an override ("arm nothing"), not "unset".
        let off =
            BudgetConfig::default()
                .with_explicit_deadline(0)
                .resolve(url, Some(class), &profile);
        assert_eq!(off.nav_deadline_ms, 0);
        assert_eq!(off.source, BudgetSource::Explicit);

        // A rule that does not match falls through to the class.
        assert_eq!(
            config
                .resolve("https://example.org/", Some(class), &profile)
                .nav_deadline_ms,
            45_000
        );
        // No class supplied: a measured profile derives one.
        assert_eq!(
            BudgetConfig::default()
                .resolve(url, None, &profile)
                .nav_deadline_ms,
            45_000
        );
        // Operator escape hatch: pin a frame-storm-shaped host back to 20 s.
        let pinned = BudgetConfig::default()
            .with_rule("grafana.com", 20_000)
            .resolve(
                "https://grafana.com/play",
                Some(BudgetClass::class_for(&wka149_grafana())),
                &wka149_grafana(),
            );
        assert_eq!(pinned.nav_deadline_ms, 20_000);
        assert_eq!(pinned.source, BudgetSource::Rule);
        // 4. nothing configured, nothing measured: today's 20 s.
        assert_eq!(
            BudgetConfig::default().resolve("https://example.com/", None, &PageProfile::unknown()),
            BudgetPolicy::unknown()
        );
    }

    /// Every pre-WKA149 path keeps its exact meaning (W728A weight rule, the
    /// WKA110 verdicts, `Tier0Gate`, and the `HeavyJsModel::budget` numbers).
    #[test]
    fn wka149_existing_paths_unchanged() {
        let model = wka110();
        let weight = HeavyJsThresholds::default();
        assert!(weight.is_heavy(&hints_of(48, 900 * 1024, 0, false, false)));
        assert!(!weight.is_heavy(&hints_of(1, 34_816, 0, false, false)));
        assert_eq!(Tier0Gate::from_str("skipped"), Some(Tier0Gate::Skipped));
        assert_eq!(Tier0Gate::Escalated.as_str(), "escalated");

        let profile = PageProfile {
            first_party_script_bytes: 250 * 1024,
            ..PageProfile::unknown()
        };
        let heavy = model.budget(HeavyJsVerdict::HeavyWeight, Some(&profile));
        assert_eq!(heavy.nav_deadline_ms, 90_000);
        assert_eq!(heavy.script_budget_bytes, 250 * 1024);
        assert_eq!(heavy.first_party_script_budget_bytes, 250 * 1024);
        assert_eq!(heavy.class, BudgetClass::FrameStorm);
        assert_eq!(heavy.source, BudgetSource::HeavyJs);

        let thin = model.budget(HeavyJsVerdict::ThinHeavy, Some(&profile));
        assert_eq!(thin.nav_deadline_ms, 45_000);
        assert_eq!(thin.class, BudgetClass::Escalated);
        assert_eq!(thin.source, BudgetSource::ThinHeavy);

        for verdict in [
            HeavyJsVerdict::DemotedPayload,
            HeavyJsVerdict::DemotedSufficientText,
            HeavyJsVerdict::DemotedGateSkipped,
        ] {
            let skip = model.budget(verdict, Some(&profile));
            assert_eq!(skip.nav_deadline_ms, 0);
            assert_eq!(skip.class, BudgetClass::Skip);
            assert_eq!(skip.source, BudgetSource::SkipLikely);
        }

        let plain = model.budget(HeavyJsVerdict::NotHeavy, Some(&profile));
        assert_eq!(plain, BudgetPolicy::DEFAULT);
        assert_eq!(plain.class, BudgetClass::Default);
        assert_eq!(
            model.budget(HeavyJsVerdict::DemotedLowVolume, None),
            BudgetPolicy::DEFAULT
        );
        assert_eq!(
            model
                .budget(HeavyJsVerdict::HeavyWeight, None)
                .script_budget_bytes,
            0
        );

        // The post-gate verdicts are untouched by the new API.
        let hints = hints_of(15, 543_744, 230_400, true, false);
        assert_eq!(
            model.verdict_after_gate(&weight, &hints, &PageProfile::unknown(), Tier0Gate::Skipped),
            HeavyJsVerdict::DemotedGateSkipped
        );
    }
}
