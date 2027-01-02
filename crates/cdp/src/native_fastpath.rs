//! KYVELIX-W431A — native extraction fast path wiring (cdp side).
//!
//! Phase 4 of the lazy-DOM-arena campaign (W421A arena → W422A native
//! extractor → W424A wrapper bridge → W428A compact/buffered variants).
//!
//! In extraction mode (`KYVELIX_EXTRACTION_MODE`), a navigation whose HTML
//! can never run page script (no `<script>`), whose visibility the native
//! extractor can resolve without the CSS cascade (no `display`/`visibility`
//! rule in any same-document sheet, no external sheet), and whose document
//! has no `<iframe>` child realms, is served by the native path:
//!
//! 1. commit keeps the Rust [`dom::Document`] (unchanged parse) and caches a
//!    [`dom::NativeExtractionCompact`] beside it (`native_extractions`);
//! 2. the eager `__kyvelix_load_document` JS shim eval — the live parse that
//!    builds `class KEl` wrapper objects / the JS DOM mirror (W419A: 4.89 MB
//!    HN, 49.99 MB 1MB, ~166 ms) — is **deferred**: the page HTML and the
//!    response metadata are staged in [`PendingDoc`];
//! 3. the first CDP request that can observe JS/DOM state
//!    (`Runtime.*` evaluate / `DOM.*` via the W349A mirror sync) **materializes**
//!    the shim on demand with the identical `__kyvelix_load_document` call, so
//!    Playwright/Puppeteer/Selenium keep seeing a normal DOM.
//!
//! `Kyvelix.extract` answers the extraction straight from the Rust arena, so a
//! scraper that does not need a JS DOM never materializes one. Escalation
//! (`has_scripts`, unresolved CSS visibility, `<iframe>`, non-HTML MIME, empty
//! body) falls back to the unchanged JS path — see
//! `dom::extract` module docs for the authoritative rule.
//!
//! No prelude change is involved (the shim's lifecycle entry points are reused
//! verbatim), so the W416A prelude artifacts stay byte-identical.

use std::sync::Arc;

use serde_json::{json, Value};

/// Opt-out env (`0/false/no/off` disables). Default ON — but only ever
/// consulted in extraction mode; full_compat never reaches this module.
pub const FASTPATH_ENV: &str = "KYVELIX_NATIVE_FASTPATH";

pub fn enabled() -> bool {
    // Read live (not cached): a test or a client can flip the switch between
    // navigations, and the read happens once per commit/extract call.
    match std::env::var(FASTPATH_ENV) {
        Ok(v) => !matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "no" | "off"
        ),
        Err(_) => true,
    }
}

/// Minimum HTML byte size for the deferred-JS-DOM trade.
///
/// Deferring trades a fixed materialization cost (the shim parse, paid on the
/// first JS/DOM request) for a cheaper commit. Measured on this engine
/// (W431A, QuickJS, textContent predicate): 12 KB eager 144 ms vs deferred
/// 209 ms (+65 ms), 20 KB eager 379 ms vs deferred 336 ms (-43 ms), 45 KB
/// eager 1.10 s vs deferred 0.94 s, 154 KB eager 2.8 s vs deferred 1.5 s.
/// 16 KiB is the crossover, so smaller pages keep the eager path (native
/// extraction is still available and just as cheap there).
pub const DEFAULT_MIN_BYTES: usize = 16 * 1024;

/// `KYVELIX_NATIVE_FASTPATH_MIN` (bytes) overrides [`DEFAULT_MIN_BYTES`];
/// `0` defers every qualifying page (test/tuning knob).
pub fn min_bytes() -> usize {
    match std::env::var("KYVELIX_NATIVE_FASTPATH_MIN") {
        Ok(v) => v.trim().parse::<usize>().unwrap_or(DEFAULT_MIN_BYTES),
        Err(_) => DEFAULT_MIN_BYTES,
    }
}

/// Cheap ASCII pre-scan for a `<script` start tag (case-insensitive).
///
/// Bounded false-positive risk is intentional: a `&lt;script` in a comment or
/// attribute only costs the (unchanged) JS path, never a wrong fast path. A
/// miss is impossible for a real `<script` tag.
pub fn html_may_have_scripts(html: &str) -> bool {
    let b = html.as_bytes();
    if b.len() < 7 {
        return false;
    }
    let mut i = 0;
    while i + 7 <= b.len() {
        if let Some(off) = b[i..].iter().position(|c| *c == b'<') {
            let p = i + off;
            if p + 7 <= b.len() {
                let w = &b[p..p + 7];
                if w.eq_ignore_ascii_case(b"<script") {
                    return true;
                }
            }
            i = p + 1;
        } else {
            return false;
        }
    }
    false
}

/// Same-document CSS cannot hide anything when no sheet mentions a
/// visibility-relevant property (W423A pre-scan semantics) and no external
/// sheet exists to consult. Conservative in every uncertain case.
pub fn css_can_hide(doc: &dom::Document) -> bool {
    // An external sheet we cannot read (no fetch on this path) => unresolved.
    let links = doc.query_selector_all("link").unwrap_or_default();
    if !links.is_empty() {
        for id in links {
            if let Some(node) = doc.node(id) {
                if let Some(el) = node.data.as_element() {
                    if el
                        .attrs
                        .iter()
                        .any(|a| a.name.eq_ignore_ascii_case("rel")
                            && a.value
                                .split_whitespace()
                                .any(|t| t.eq_ignore_ascii_case("stylesheet")))
                    {
                        return true;
                    }
                }
            }
        }
    }
    let mut texts: Vec<String> = Vec::new();
    for id in doc.query_selector_all("style").unwrap_or_default() {
        let mut t = String::new();
        doc.text_content_into(id, &mut t);
        if !t.is_empty() {
            texts.push(t);
        }
    }
    if texts.is_empty() {
        return false;
    }
    // KYVELIX-W468A: W467A scan — true when any sheet carries a visibility
    // rule (including matching @media), an @import (unresolved without a
    // fetch), nested CSS, or an unknown at-rule block. Conservative: any of
    // those declines the deferred fast path.
    crate::vis_index::css_may_hide(&texts)
}

// ===========================================================================
// KYVELIX-WKA36 — TIER-0 CSS VISIBILITY (css::visplan wiring)
// ===========================================================================
//
// WKA30's fidelity audit found the one systematic text defect: extraction
// resolved only *inline* styles, so every class-hidden dropdown / mega-menu /
// language list stayed in the payload (wiki precision 0.635, github 0.491).
// Tier-0 never runs page JS, so reading a bounded number of **same-origin**
// stylesheets to learn what is hidden costs no JS wait and no rendering.
//
// The plan itself is `css::visplan` (WKA16): a bounded, layout-free cascade
// for `display:none` / `visibility:hidden` / `content-visibility:hidden` that
// is applied to the Rust arena as synthetic inline declarations, which the
// existing `dom` extraction walk already honours. `[hidden]`, `aria-hidden`
// and closed `<details>` were already resolved by `dom` (WKA16 UA rules), so
// this module adds only the stylesheet half.
//
// Two deliberate limits, both measured:
//
// * **same-org only** — a sheet owned by another operator is never fetched.
//   Same-org covers the document's own host, its registrable domain, and the
//   same-operator asset CDNs WKA119 already classifies for scripts
//   (`githubassets.com`, `bbci.co.uk`, `gstatic.com`, `alicdn.com`, …), so
//   github (`githubassets.com`) and bbc (`bbci.co.uk`) are readable now;
//   a genuinely third-party CDN stays unreadable and its precision ceiling is
//   whatever inline CSS + UA rules give. (WKA163 replaced the exact-origin
//   test; measured on the 13-site set the change moves github from
//   `foreign-only` to `over-cap` — its 31 distinct sheets exceed the cap — so
//   it recovers no text on that corpus by itself. See `wka163-report.md`.)
// * **the fetch is opt-in** (`KYVELIX_VIS_FETCH_CSS=1`): the old `+335 ms`
//   cost and `0.68 → 0.98` precision pair are **withdrawn** (WKA162; the
//   corrected figure is in `docs/text-scraper.md` §3.2), so the shipped default
//   still applies only the free inline plan. Enabling it is worth it when
//   Chrome-visible text is the deliverable and the reply is served from the
//   tier-0/frozen text; on a page that escalates the fetch buys nothing
//   (`WORKTRACK.md` §4).
// * **complete-or-nothing** — the CSS cascade is order-sensitive, so a
//   *partial* sheet set can hide text that a later (unfetched) sheet
//   re-shows. A plan is applied only when the document's whole screen
//   cascade is represented: every distinct screen `<link rel=stylesheet>` is
//   same-org, all of them were fetched, and no sheet was dropped — or the
//   document has no stylesheet link at all (inline `<style>` only).
//   Measured: the inline-only plan on mdn (20 sheets, cap 2) cost 0.27
//   bigram recall because the unfetched sheets override it. That is why a
//   third-party CDN disables the plan rather than applying a partial one.
//   `KYVELIX_VIS_CSS_PARTIAL=1` opts into the measured partial variant.

/// Master switch for the tier-0 CSS visibility plan (inline `<style>` blocks).
/// Any value except `0/false/no/off` keeps it ON.
pub const VIS_ENV: &str = "KYVELIX_VIS_CSS";
/// External same-org stylesheet fetch switch. **Default OFF** — the
/// measured cost (WKA36, this artifact: wiki TTE +335 ms = +151 %, HN +113 ms,
/// react.dev +102 ms; WKA162 re-measured +235 ms wiki, +152 ms HN) is far above
/// the 5 % budget, so precision-critical
/// scrapes opt in with `KYVELIX_VIS_FETCH_CSS=1`; the free inline plan (no
/// fetch) stays on.
pub const VIS_FETCH_ENV: &str = "KYVELIX_VIS_FETCH_CSS";
/// Escape hatch (A13): fetch and apply same-org sheets even when the
/// navigation fails the size floor or the tier-0 verdict gate. **Default OFF**
/// — unset, empty, `0`, `false`, `no` and `off` all read as OFF (unlike
/// [`VIS_FETCH_ENV`], where an empty value reads as ON).
///
/// `KYVELIX_VIS_FORCE=1` implies [`VIS_FETCH_ENV`] and overrides exactly two
/// decisions: the `KYVELIX_NATIVE_FASTPATH_MIN` floor and the WKA163
/// fetch-worthy verdict gate. It does **not** override a deliberate kill
/// switch (`KYVELIX_VIS_CSS=0`, `KYVELIX_BLOCK_VISUAL_RESOURCES=1`,
/// `KYVELIX_VIS_CSS_MAX=0`, `KYVELIX_VIS_CSS_TIMEOUT_MS=0`), the same-org /
/// foreign-sheet policy, or the sheet cap. Cost: one request per same-org
/// sheet (up to the cap) and their latency before the tier-0 verdict is
/// finalised — measured at 0.65–1.92 ms per sheet on loopback and 200.9 ms on
/// a 200 ms sheet (`tools/measure/`, artifact pin5).
pub const VIS_FORCE_ENV: &str = "KYVELIX_VIS_FORCE";
/// Maximum same-org stylesheets fetched per navigation (default
/// [`DEFAULT_VIS_CSS_MAX`]).
///
/// WKA163 kept the shipped bound (2 sheets / 512 KiB / 1500 ms) deliberately.
/// Tightening to 300 ms would truncate the one page the flag demonstrably
/// helps: wiki's two sheets are 201 KiB and its fetch phase measured 219.9 ms
/// (WKA162 §2), i.e. only 80 ms of headroom, and complete-or-nothing turns a
/// timed-out sheet into a *withheld* plan (the page pays and gains nothing).
/// 256 KiB is safe for wiki (55 KiB headroom) but not for a 2-sheet site at
/// the 300 KiB/page median, so the byte cap stays at 512 KiB.
pub const VIS_CSS_MAX_ENV: &str = "KYVELIX_VIS_CSS_MAX";
/// Total CSS byte ceiling for fetched sheets (default
/// [`DEFAULT_VIS_CSS_BYTES`]; `css::visplan` caps its own parse window).
pub const VIS_CSS_BYTES_ENV: &str = "KYVELIX_VIS_CSS_BYTES";
/// Wall-clock ceiling (ms) for the whole sheet-fetch phase (default
/// [`DEFAULT_VIS_CSS_TIMEOUT_MS`]).
pub const VIS_CSS_TIMEOUT_MS_ENV: &str = "KYVELIX_VIS_CSS_TIMEOUT_MS";
/// Opt-in to applying a *partial* same-origin sheet set (default: complete
/// set or no external rules at all — see the module comment).
pub const VIS_PARTIAL_ENV: &str = "KYVELIX_VIS_CSS_PARTIAL";
/// Viewport used to evaluate `@media` in the plan (the engine's headless
/// viewport, matching the WKA30 Chrome reference).
pub const VIS_VIEWPORT_W_ENV: &str = "KYVELIX_VIS_VIEWPORT_W";
pub const VIS_VIEWPORT_H_ENV: &str = "KYVELIX_VIS_VIEWPORT_H";

pub const DEFAULT_VIS_CSS_MAX: usize = 2;
pub const DEFAULT_VIS_CSS_BYTES: usize = 512 * 1024;
pub const DEFAULT_VIS_CSS_TIMEOUT_MS: u64 = 1500;
pub const DEFAULT_VIS_VIEWPORT_W: f32 = 1920.0;
pub const DEFAULT_VIS_VIEWPORT_H: f32 = 1040.0;

/// Read a default-ON switch: unset (or anything not 0/false/no/off) is ON.
fn vis_switch_on(name: &str) -> bool {
    match std::env::var(name) {
        Ok(v) => !env_disabled(&v),
        Err(_) => true,
    }
}

/// Is the tier-0 CSS visibility plan enabled?
pub fn vis_enabled() -> bool {
    vis_switch_on(VIS_ENV)
}

/// May the tier-0 path fetch same-origin stylesheets? Default OFF (opt in
/// with `KYVELIX_VIS_FETCH_CSS=1`; see [`VIS_FETCH_ENV`]).
pub fn vis_fetch_enabled() -> bool {
    match std::env::var(VIS_FETCH_ENV) {
        Ok(v) => !env_disabled(&v),
        Err(_) => false,
    }
}

/// Is the A13 escape hatch on? (`KYVELIX_VIS_FORCE=1`)
///
/// Stricter than [`vis_fetch_enabled`]: an empty value is OFF, because this
/// switch spends network requests on pages the gate deliberately refused.
pub fn vis_force_enabled() -> bool {
    match std::env::var(VIS_FORCE_ENV) {
        Ok(v) => !v.trim().is_empty() && !env_disabled(&v),
        Err(_) => false,
    }
}

/// The single "may this navigation fetch same-org sheets?" decision.
///
/// Pure so it is unit-testable without mutating process-global environment.
/// `forced` short-circuits `fetch_flag` and `worthwhile`; `phase_ok` (an
/// explicit opt-out or a zero cap/timeout) and `has_sheet` are never
/// overridden — forcing must not turn off a deliberate kill switch, and a page
/// without a same-org sheet has nothing to fetch.
pub fn vis_fetch_allowed(
    fetch_flag: bool,
    forced: bool,
    phase_ok: bool,
    has_sheet: bool,
    worthwhile: bool,
) -> bool {
    phase_ok && has_sheet && (forced || (fetch_flag && worthwhile))
}

/// May a partial same-origin sheet set be applied? **Default OFF** (a partial
/// cascade is the measured mdn/nextjs failure mode).
pub fn vis_partial_enabled() -> bool {
    match std::env::var(VIS_PARTIAL_ENV) {
        Ok(v) => !env_disabled(&v),
        Err(_) => false,
    }
}

/// `KYVELIX_VIS_CSS_MAX` (fetched sheets per navigation). `0` disables the
/// fetch (the inline plan still runs).
pub fn vis_css_max() -> usize {
    match std::env::var(VIS_CSS_MAX_ENV) {
        Ok(v) => v.trim().parse::<usize>().unwrap_or(DEFAULT_VIS_CSS_MAX),
        Err(_) => DEFAULT_VIS_CSS_MAX,
    }
}

/// `KYVELIX_VIS_CSS_BYTES` (total fetched CSS bytes).
pub fn vis_css_bytes() -> usize {
    match std::env::var(VIS_CSS_BYTES_ENV) {
        Ok(v) => v
            .trim()
            .parse::<usize>()
            .unwrap_or(DEFAULT_VIS_CSS_BYTES)
            .max(1),
        Err(_) => DEFAULT_VIS_CSS_BYTES,
    }
}

/// `KYVELIX_VIS_CSS_TIMEOUT_MS` (whole fetch phase; `0` disables the fetch).
pub fn vis_css_timeout_ms() -> u64 {
    match std::env::var(VIS_CSS_TIMEOUT_MS_ENV) {
        Ok(v) => v
            .trim()
            .parse::<u64>()
            .unwrap_or(DEFAULT_VIS_CSS_TIMEOUT_MS),
        Err(_) => DEFAULT_VIS_CSS_TIMEOUT_MS,
    }
}

fn vis_viewport(name: &str, default: f32) -> f32 {
    match std::env::var(name) {
        Ok(v) => match v.trim().parse::<f32>() {
            Ok(f) if f.is_finite() && f > 0.0 => f,
            _ => default,
        },
        Err(_) => default,
    }
}

/// The `VisScanOptions` the tier-0 plan uses (headless viewport, light
/// scheme, screen media — the WKA30 reference conditions).
pub fn vis_scan_options<'a>(base_url: Option<&'a str>) -> css::scrape::VisScanOptions<'a> {
    css::scrape::VisScanOptions {
        viewport_w: vis_viewport(VIS_VIEWPORT_W_ENV, DEFAULT_VIS_VIEWPORT_W),
        viewport_h: vis_viewport(VIS_VIEWPORT_H_ENV, DEFAULT_VIS_VIEWPORT_H),
        base_url,
        ..Default::default()
    }
}

/// One visibility-relevant sheet reference in **document order**: an inline
/// `<style>` (text ready) or an external same-origin `<link rel=stylesheet>`
/// (URL to fetch).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VisSheetRef {
    Inline(String),
    External(String),
}

/// Does a `media` attribute apply to the headless screen at the plan's
/// viewport? Conservative: an unrecognised form is included (a missing sheet
/// under-filters, which is the safe direction for a text scraper); print-only
/// and `not screen` forms are excluded.
fn vis_media_applies(media: &str) -> bool {
    for part in media.split(',') {
        let p = part.trim().to_ascii_lowercase();
        if p.is_empty() {
            continue;
        }
        let p = p.strip_prefix("only ").unwrap_or(&p);
        if p.starts_with("not ") {
            // `not print` still applies on screen; `not screen`/`not all`
            // does not.
            let rest = p.trim_start_matches("not ").trim_start();
            if rest.starts_with("print")
                || rest.starts_with("speech")
                || rest.starts_with("projection")
                || rest.starts_with("tty")
                || rest.starts_with("tv")
                || rest.starts_with("handheld")
                || rest.starts_with("braille")
                || rest.starts_with("embossed")
                || rest.starts_with("aural")
            {
                return true;
            }
            continue;
        }
        if p.starts_with("all") || p.starts_with("screen") || p.starts_with('(') {
            return true;
        }
        if p.starts_with("print")
            || p.starts_with("speech")
            || p.starts_with("projection")
            || p.starts_with("tty")
            || p.starts_with("tv")
            || p.starts_with("handheld")
            || p.starts_with("braille")
            || p.starts_with("embossed")
            || p.starts_with("aural")
        {
            continue;
        }
        // Unknown form (a query without a type, a future keyword): include.
        return true;
    }
    false
}

/// KYVELIX-WKA163 — does a stylesheet belong to the document's operator?
///
/// This is the WKA119 first-party rule applied to `<link rel=stylesheet>`:
/// same host, same registrable domain (eTLD+1), or a known same-operator asset
/// CDN. The CDN table is **not** mirrored here — [`jsrt::selector`] is the
/// single source of truth (`SAME_ORG_CDN_SUFFIXES` + the operator's
/// `KYVELIX_1P_CDN_SUFFIXES`), so a CDN that is first-party for a page's
/// scripts is first-party for its sheets too.
///
/// Why this replaced the exact-same-origin test (WKA36): github.com serves
/// **all 31 distinct screen stylesheets** from `github.githubassets.com`, its
/// own asset CDN. Exact-origin treated every one of them as a third party, so
/// the cascade was declared incomplete and the rules that hide github's
/// trending cards (`visibility:hidden` on `.RepositoryPanel__aloCEP` …) were
/// never read. `bbci.co.uk`↔`bbc.com`, `gstatic.com`↔`google.com`,
/// `alicdn.com`↔`aliexpress.com` are the same shape.
///
/// Fail-**closed** on an unparsable document URL: the classifier's "assume
/// ownership" default is right for deciding whether *our* code may run, but a
/// fetch policy must not widen to "any host" on a malformed base, so an
/// unparsable base only ever gets exact same-origin treatment.
pub fn vis_same_org(base_url: &str, resolved: &str) -> bool {
    let Ok(doc) = url::Url::parse(base_url) else {
        return same_origin(base_url, resolved);
    };
    // Mixed content: Chrome never applies an `http:` stylesheet to an
    // `https:` document, so fetching one would plan against a sheet the
    // reference browser ignores. The old exact-origin test excluded it by
    // comparing schemes; the same-org test must keep that exclusion.
    if doc.scheme() == "https"
        && !url::Url::parse(resolved)
            .map(|u| u.scheme() == "https")
            .unwrap_or(false)
    {
        return false;
    }
    matches!(
        jsrt::selector::script_party(base_url, resolved),
        jsrt::selector::ScriptParty::FirstParty
    )
}

/// Redirect hops followed for one stylesheet fetch (KYVELIX-WKA165).
pub const VIS_CSS_REDIRECT_HOPS: usize = 2;

/// Resolve one stylesheet redirect hop, or refuse to follow it.
///
/// Asset CDNs — including the same-org ones (`SAME_ORG_CDN_SUFFIXES`) — answer
/// a sheet URL with a 3xx to a versioned path. `fetch_once` returns that 3xx
/// itself, so the sheet used to be dropped, the cascade was declared incomplete
/// and **every** hiding rule of the page was withheld (complete-set-or-nothing).
/// Chrome follows such hops, so following them is what makes the cascade match
/// the reference browser.
///
/// Fail-closed on anything that would widen the fetch policy: the target must
/// resolve, must be `http(s)`, and must still be **same-org** with the document
/// ([`vis_same_org`]) — a redirect to another operator is never followed.
pub fn vis_redirect_target(base_url: &str, current: &str, location: &str) -> Option<String> {
    let location = location.trim();
    if location.is_empty() {
        return None;
    }
    let next = url::Url::parse(current).ok()?.join(location).ok()?;
    if !matches!(next.scheme(), "http" | "https") {
        return None;
    }
    let next = next.as_str().to_string();
    if !vis_same_org(base_url, &next) {
        return None;
    }
    Some(next)
}

/// Every visibility-relevant sheet of `doc`, in document order.
///
/// Inline `<style>` text is copied (bounded by [`vis_css_bytes`]); external
/// references are included only when they can influence screen rendering:
/// `rel` carries `stylesheet` without `alternate`, `media` is absent or
/// applies to `screen`, the href resolves to an `http(s)` URL, and the URL is
/// **same-org** with `base_url` ([`vis_same_org`]: same host, same registrable
/// domain, or a same-operator asset CDN). A sheet owned by any other operator
/// is never returned and therefore never fetched.
/// Returns `(refs, screen_sheets, foreign_hosts)`: the second value counts
/// **every distinct** screen stylesheet of the document (same-org or not) so
/// the caller can tell a complete cascade (`refs.external == screen_sheets`)
/// from one whose rules it cannot see; the third is the host list of the sheets
/// the same-org rule refused (bounded, for the `KYVELIX_VIS_DEBUG` audit that
/// nothing outside the table is ever fetched). Distinct *sheets* (not `<link>`
/// occurrences) is the right unit: github repeats
/// `primer-react-brand-css….module.css` four times (38 links, 31 distinct
/// sheets) and counting links made the document look like it carried
/// unreadable sheets. `css::visplan`'s decisions are only safe when the cascade
/// is complete — a missing sheet may re-show what an inline or fetched rule
/// hides.
pub fn vis_sheet_refs(
    doc: &dom::Document,
    base_url: &str,
) -> (Vec<VisSheetRef>, usize, Vec<String>) {
    let mut ids: Vec<dom::node::NodeId> = Vec::new();
    ids.extend(doc.query_selector_all("style").unwrap_or_default());
    ids.extend(doc.query_selector_all("link").unwrap_or_default());
    if ids.is_empty() {
        return (Vec::new(), 0, Vec::new());
    }
    // Arena order == document order for a parsed document; sorting makes the
    // interleaving of `<style>` and `<link>` exact.
    ids.sort_unstable_by_key(|n| n.0);
    ids.dedup();
    let base = url::Url::parse(base_url).ok();
    let max_bytes = vis_css_bytes();
    let mut used_bytes = 0usize;
    let mut seen: Vec<String> = Vec::new();
    let mut out: Vec<VisSheetRef> = Vec::new();
    let mut foreign_hosts: Vec<String> = Vec::new();
    let mut screen_links = 0usize;
    for id in ids {
        let Some(node) = doc.node(id) else { continue };
        let Some(el) = node.data.as_element() else { continue };
        if el.tag_name.eq_ignore_ascii_case("style") {
            if used_bytes >= max_bytes {
                continue;
            }
            let mut t = String::new();
            doc.text_content_into(id, &mut t);
            if t.trim().is_empty() {
                continue;
            }
            used_bytes = used_bytes.saturating_add(t.len());
            out.push(VisSheetRef::Inline(t));
            continue;
        }
        if !el.tag_name.eq_ignore_ascii_case("link") {
            continue;
        }
        let get = |name: &str| {
            el.attrs
                .iter()
                .find(|a| a.name.eq_ignore_ascii_case(name))
                .map(|a| a.value.clone())
        };
        let Some(rel) = get("rel") else { continue };
        let rel_tokens: Vec<String> = rel
            .split_whitespace()
            .map(|t| t.to_ascii_lowercase())
            .collect();
        if !rel_tokens.iter().any(|t| t == "stylesheet") {
            continue;
        }
        if rel_tokens.iter().any(|t| t == "alternate") {
            continue;
        }
        if let Some(media) = get("media") {
            if !media.trim().is_empty() && !vis_media_applies(&media) {
                continue;
            }
        }
        let Some(href) = get("href") else { continue };
        let href = href.trim();
        if href.is_empty() {
            continue;
        }
        // Cascade accounting is per distinct sheet: a repeated `<link>` adds a
        // cascade entry but cannot make the document's sheet set *unknown*.
        // Unresolvable / non-http(s) sheets stay counted (their rules are
        // unreadable), keyed by their raw href.
        let resolved = base
            .as_ref()
            .and_then(|b| b.join(href).ok())
            .filter(|u| matches!(u.scheme(), "http" | "https"))
            .map(|u| u.as_str().to_string());
        let identity = resolved.clone().unwrap_or_else(|| href.to_string());
        if seen.iter().any(|s| s == &identity) {
            continue;
        }
        seen.push(identity);
        screen_links += 1;
        let Some(resolved) = resolved else {
            continue;
        };
        // KYVELIX-WKA163: same-org, not exact-origin — the operator's own
        // asset CDN is readable (githubassets/bbci/gstatic/alicdn…), anything
        // else is a third party and is never fetched.
        if !vis_same_org(base_url, &resolved) {
            // Recorded for the audit trail ("nothing outside the same-org
            // table is fetched"): host only, bounded to 8 distinct.
            if let Some(h) = url::Url::parse(&resolved)
                .ok()
                .and_then(|u| u.host_str().map(|s| s.to_ascii_lowercase()))
            {
                if !foreign_hosts.iter().any(|x| x == &h) && foreign_hosts.len() < 8 {
                    foreign_hosts.push(h);
                }
            }
            continue;
        }
        out.push(VisSheetRef::External(resolved));
    }
    (out, screen_links, foreign_hosts)
}

/// Hoisted style attributes so a plan can be applied for the tier-0
/// extraction and then reverted before the arena is handed to page JS / CDP.
#[derive(Debug, Default)]
pub struct VisApplied {
    pub plan: css::visplan::HiddenPlan,
    saved: Vec<(dom::node::NodeId, Option<String>)>,
    pub applied: bool,
}

impl VisApplied {
    /// Number of elements whose text was pruned by the plan.
    pub fn pruned(&self) -> usize {
        self.plan.pruned_subtrees()
    }

    /// Revert every style attribute the plan wrote (byte-exact). The arena is
    /// then indistinguishable from the pristine parse, so materialization /
    /// native DOM / CDP attribute reads never observe synthetic CSS.
    pub fn restore(&self, doc: &mut dom::Document) {
        for (id, prev) in &self.saved {
            let Some(node) = doc.node_mut(*id) else { continue };
            match prev {
                Some(v) => node.set_attr("style", v),
                None => node.remove_attr("style"),
            }
        }
    }
}

/// Build the plan from `sheets` and write it into `doc`'s inline styles
/// (capturing the previous values for [`VisApplied::restore`]).
///
/// The fast path allocates nothing extra: a page whose sheets carry no hiding
/// declaration returns an empty, unapplied plan.
pub fn apply_vis_plan(
    doc: &mut dom::Document,
    sheets: &[String],
    opts: &css::scrape::VisScanOptions<'_>,
) -> VisApplied {
    if sheets.is_empty() {
        return VisApplied::default();
    }
    let plan = css::visplan::build(doc, sheets, opts);
    if plan.nodes.is_empty() && plan.visibility_visible.is_empty() {
        return VisApplied {
            plan,
            saved: Vec::new(),
            applied: false,
        };
    }
    let mut ids: Vec<dom::node::NodeId> = plan.nodes.iter().map(|n| n.node).collect();
    ids.extend(plan.visibility_visible.iter().copied());
    ids.sort_unstable_by_key(|n| n.0);
    ids.dedup();
    let mut saved: Vec<(dom::node::NodeId, Option<String>)> = Vec::with_capacity(ids.len());
    for id in ids {
        let prev = doc
            .node(id)
            .and_then(|n| n.data.as_element().and_then(|e| e.get_attr("style")).map(|s| s.to_string()));
        saved.push((id, prev));
    }
    plan.apply_to_inline_style(doc);
    VisApplied {
        plan,
        saved,
        applied: true,
    }
}

/// Cost/telemetry record for one tier-0 plan.
#[derive(Debug, Clone, Default)]
pub struct VisStats {
    /// Inline `<style>` blocks included.
    pub inline_sheets: usize,
    /// Same-org external sheet references discovered (fetchable).
    pub external_sheets: usize,
    /// KYVELIX-WKA163: distinct screen sheets owned by another operator
    /// (never fetched). `external_sheets + foreign_sheets` is the whole
    /// distinct screen cascade, so `foreign_sheets == 0 && fetched ==
    /// external_sheets` is the completeness test.
    pub foreign_sheets: usize,
    /// KYVELIX-WKA163: hosts of the same-org sheets considered, for the
    /// "nothing outside the same-org table is fetched" audit.
    pub same_org_hosts: String,
    /// KYVELIX-WKA163: hosts of the sheets that stayed prohibited.
    pub foreign_hosts: String,
    /// External sheets actually fetched and appended.
    pub fetched: usize,
    pub fetched_bytes: usize,
    pub fetch_ms: f64,
    pub apply_ms: f64,
    pub plan_nodes: usize,
    pub pruned: usize,
    pub visibility_hidden: usize,
    pub fast_path: bool,
    pub capped: bool,
    pub nested_unresolved: bool,
    /// Some same-org sheets were not fetched (over the cap / fetch failed).
    pub partial: bool,
    /// Why no external sheet was fetched (`disabled`, `block-visual`, `no-max`,
    /// `over-cap`, `budget`, `small-doc`, `same-org-over-cap`, `foreign-only`,
    /// `foreign-sheets`, `incomplete`, `incomplete-set`, `tier0-escalate`).
    pub skip: Option<&'static str>,
}

impl VisStats {
    /// One-line debug record (`KYVELIX_VIS_DEBUG=1`).
    pub fn debug_line(&self, url: &str) -> String {
        format!(
            "[WKA36] vis url={} inline={} external={} foreign={} fetched={} bytes={} fetch_ms={:.2} apply_ms={:.2} nodes={} pruned={} vis_hidden={} fast={} capped={} nested={} partial={} skip={} 1p_hosts=[{}] 3p_hosts=[{}]",
            url,
            self.inline_sheets,
            self.external_sheets,
            self.foreign_sheets,
            self.fetched,
            self.fetched_bytes,
            self.fetch_ms,
            self.apply_ms,
            self.plan_nodes,
            self.pruned,
            self.visibility_hidden,
            self.fast_path,
            self.capped,
            self.nested_unresolved,
            self.partial,
            self.skip.unwrap_or("-"),
            self.same_org_hosts,
            self.foreign_hosts
        )
    }
}

/// The staged navigation an unmaterialized fast-path target materializes from.
#[derive(Debug, Clone)]
pub struct PendingDoc {
    pub html: String,
    pub url: String,
    pub last_modified: Option<String>,
    pub content_type: String,
    pub referrer_policy: String,
    pub csp: String,
    pub link_header: String,
}

fn js_str(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_default()
}

/// The exact `__kyvelix_load_document` call the eager path runs — shared so a
/// deferred materialization is byte-identical to the commit-time parse.
pub fn load_document_eval_args(
    html: &str,
    url: &str,
    last_modified: &Option<String>,
    content_type: &str,
    referrer_policy: &str,
    csp: &str,
    link_header: &str,
) -> String {
    format!(
        "try {{ (globalThis[Symbol.for('kyvelix.internal')]||(globalThis[Symbol.for('kyvelix.internal')]=Object.create(null))).__kyvelix_load_document ? (globalThis[Symbol.for('kyvelix.internal')]||(globalThis[Symbol.for('kyvelix.internal')]=Object.create(null))).__kyvelix_load_document({}, {}, {}, true, {}, {}, {}, {}) : '[]' }} catch (e) {{ console.error('load_document error:', e); throw e; }}",
        js_str(html),
        js_str(url),
        match last_modified {
            Some(s) => js_str(s),
            None => "null".to_string(),
        },
        js_str(content_type),
        js_str(referrer_policy),
        js_str(csp),
        js_str(link_header)
    )
}

pub fn load_document_eval(p: &PendingDoc) -> String {
    load_document_eval_args(
        &p.html,
        &p.url,
        &p.last_modified,
        &p.content_type,
        &p.referrer_policy,
        &p.csp,
        &p.link_header,
    )
}

/// Post-materialization tail: stamp the response Content-Type on the live
/// document (same shape as the W77B commit stamp) and settle `readyState`.
///
/// The deferred commit already fired the shim's DCL (`__kyvelix_dcl`), so the
/// load task it queued may never have been pumped in extraction mode; a
/// materialized document is settled to `complete` explicitly (Chrome after
/// load) so `document.readyState` reads correctly for the rest of the session.
pub fn materialize_tail_eval(content_type: &str) -> String {
    format!(
        "try {{ (function() {{ var I = globalThis[Symbol.for('kyvelix.internal')] || (globalThis[Symbol.for('kyvelix.internal')] = Object.create(null)); var d = globalThis.document; if (d) {{ if (d._isMainDoc === true && !d._contentType) d._contentType = {mime}; if (d.readyState !== 'complete') d.readyState = 'complete'; }} }})(); }} catch (_) {{}}",
        mime = js_str(content_type)
    )
}

/// Build extraction options from a CDP parameter object (W422A request schema;
/// snake_case keys, camelCase accepted for CDP ergonomics).
pub fn options_from_params(params: &Value, default_base: Option<String>) -> dom::NativeExtractOptions {
    let get = |snake: &str, camel: &str| params.get(snake).or_else(|| params.get(camel));
    let mut o = dom::NativeExtractOptions::default();
    if let Some(v) = get("include_text", "includeText").and_then(Value::as_bool) {
        o.include_text = v;
    }
    if let Some(v) = get("include_attrs", "includeAttrs").and_then(Value::as_bool) {
        o.include_attrs = v;
    }
    if let Some(v) = get("include_links", "includeLinks").and_then(Value::as_bool) {
        o.include_links = v;
    }
    if let Some(v) = get("only_visible", "onlyVisible").and_then(Value::as_bool) {
        o.only_visible = v;
    }
    if let Some(v) = get("max_text_len", "maxTextLen").and_then(Value::as_u64) {
        o.max_text_len = Some(v as usize);
    }
    if let Some(v) = get("collect_nodes", "collectNodes").and_then(Value::as_bool) {
        o.collect_nodes = v;
    }
    if let Some(v) = get("normalize_whitespace", "normalizeWhitespace").and_then(Value::as_bool) {
        o.normalize_whitespace = v;
    }
    for (snake, camel, key) in [
        ("include_selectors", "includeSelectors", 0usize),
        ("exclude_selectors", "excludeSelectors", 1usize),
    ] {
        if let Some(arr) = get(snake, camel).and_then(Value::as_array) {
            let sel: Vec<String> = arr
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect();
            if key == 0 {
                o.include_selectors = sel;
            } else {
                o.exclude_selectors = sel;
            }
        }
    }
    o.base_url = get("base_url", "baseUrl")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or(default_base);
    o
}

/// W422A wire shape for a compact extraction (strings borrowed from the shared
/// arena — no per-attr clone beyond the JSON node itself).
pub fn extraction_json(e: &dom::NativeExtractionCompact) -> Value {
    extraction_json_with_base(e, None)
}

/// Resolve one href exactly like `dom::Document::resolve_url_into` (absolute
/// first, then base join) for links the arena extraction left unresolved
/// because the shared `Arc<Document>` carries no base URL.
fn resolve_href(base: &str, href: &str) -> Option<String> {
    if let Ok(u) = url::Url::parse(href) {
        return Some(u.as_str().to_string());
    }
    let b = url::Url::parse(base).ok()?;
    b.join(href).ok().map(|u| u.as_str().to_string())
}

/// W422A wire shape; `base` fills `links[].resolved` for relative hrefs when
/// the extraction ran on a document without a base URL (the cdp `documents`
/// map holds immutable `Arc<dom::Document>`s).
pub fn extraction_json_with_base(e: &dom::NativeExtractionCompact, base: Option<&str>) -> Value {
    let attrs: Vec<Value> = e
        .attrs_iter()
        .map(|(node, tag, name, value)| json!({ "node": node.as_u32(), "tag": tag, "name": name, "value": value }))
        .collect();
    let links: Vec<Value> = e
        .links_iter()
        .map(|(node, href, resolved, text)| {
            let resolved = match (resolved, base) {
                (Some(r), _) => Some(r.to_string()),
                (None, Some(b)) => resolve_href(b, href),
                (None, None) => None,
            };
            json!({
                "node": node.as_u32(),
                "href": href,
                "resolved": resolved,
                "text": text,
            })
        })
        .collect();
    let nodes: Vec<Value> = e
        .nodes_iter()
        .map(|(node, tag, depth)| json!({ "node": node.as_u32(), "tag": tag, "depth": depth }))
        .collect();
    json!({
        "ok": true,
        "root": e.root.as_u32(),
        "title": e.title(),
        "text": e.text,
        "attrs": attrs,
        "links": links,
        "nodes": nodes,
        "elements_visited": e.elements_visited,
        "text_nodes": e.text_nodes,
        "hidden_nodes_skipped": e.hidden_nodes_skipped,
        "excluded_nodes_skipped": e.excluded_nodes_skipped,
        "truncated": e.truncated,
        "has_scripts": e.has_scripts,
        "has_stylesheets": e.has_stylesheets,
        "css_visibility_unresolved": e.css_visibility_unresolved,
        "metadata": {
            "url": e.metadata.url,
            "base_url": e.metadata.base_url,
            "title": e.metadata.title,
            "quirks_mode": e.metadata.quirks_mode,
            "slots": e.metadata.slots,
            "live_nodes": e.metadata.live_nodes,
        },
    })
}

/// Tag a `Kyvelix.extract` reply with whether the target's JS DOM shim is
/// still deferred (i.e. the answer came from the native arena alone).
pub fn with_deferred_flag(mut v: Value, deferred: bool) -> Value {
    if let Some(o) = v.as_object_mut() {
        o.insert("deferred_js_dom".to_string(), Value::Bool(deferred));
    }
    v
}

/// Extract from a parsed document with CDP parameters (native path; no JS).
pub fn extract_doc_json(
    doc: &dom::Document,
    params: &Value,
    default_base: Option<String>,
) -> Result<Value, String> {
    let opts = options_from_params(params, default_base);
    let base = opts.base_url.clone();
    let e = dom::extract_document_compact(doc, &opts).map_err(|e| e.to_string())?;
    Ok(extraction_json_with_base(&e, base.as_deref()))
}

/// Extract straight from an HTML string (`html` parameter of the Kyvelix
/// extension method and of the `__kyvelix_dom_native_extract` host fn).
pub fn extract_html_json(html: &str, params: &Value) -> Result<Value, String> {
    let opts = options_from_params(params, None);
    // parse once, set the base URL on our own document (mutable here, unlike
    // the shared per-target Arc), then extract from the arena.
    let mut doc = dom::parse_html(html);
    if let Some(base) = opts.base_url.as_deref() {
        doc.set_base_url_str(base);
    }
    let e = dom::extract_document_compact(&doc, &opts).map_err(|e| e.to_string())?;
    Ok(extraction_json(&e))
}

/// Shared `Arc` type stored per target beside `documents`.
pub type SharedExtraction = Arc<dom::NativeExtractionCompact>;

// ===========================================================================
// KYVELIX-WKA27 — TIER-0 TEXT-FIRST EXTRACTION + SUFFICIENCY GATE
// ===========================================================================
//
// The product is the text behind the HTML. Once the document is parsed into
// the Rust arena the extraction is cheap (~32 ms/MB, W422A), so it is run
// immediately at commit time (`t_first_text_ms`) with no JS world, no page
// script and no subresource fetch. A document whose server-rendered text is
// already sufficient never starts the commit/JS path at all — that path (first
// party bundles + hydration) is what costs 18.6 s on aliexpress, while tier-0
// needs milliseconds.
//
// Everything here is pure signal computation plus env configuration; the cdp
// commit path owns the decision and the skip. `KYVELIX_TEXTFIRST=0` disables
// the whole feature (no extraction, no gate, no skip) and restores the
// pre-WKA27 behaviour exactly.

/// Master kill switch. Any value except `0/false/no/off` keeps tier-0 ON.
pub const TEXTFIRST_ENV: &str = "KYVELIX_TEXTFIRST";
/// Minimum visible text characters a tier-0 extraction must carry to be
/// considered sufficient on its own (default [`DEFAULT_TIER0_MIN_CHARS`]).
pub const TIER0_MIN_CHARS_ENV: &str = "KYVELIX_TIER0_MIN_CHARS";
/// Minimum visible-text / HTML-bytes ratio (0.0–1.0). A page whose HTML is
/// almost entirely markup/JS has its content somewhere else, so its shallow
/// text is not sufficient (default [`DEFAULT_TIER0_MIN_RATIO`]).
pub const TIER0_MIN_RATIO_ENV: &str = "KYVELIX_TIER0_MIN_RATIO";
/// Escalation stop: how long the visible text must stay flat before the
/// remaining page scripts are abandoned (default [`DEFAULT_PLATEAU_MS`];
/// `0` disables the plateau stop).
pub const PLATEAU_MS_ENV: &str = "KYVELIX_TEXT_PLATEAU_MS";
/// Escalation stop floor: the plateau may only stop a page whose live text has
/// already reached this many characters (default
/// [`DEFAULT_PLATEAU_MIN_CHARS`]). Measured (WKA27): aliexpress' visible text
/// is 0 for the whole hydration and only appears at the end, so a plateau stop
/// without a floor abandoned the hydration and returned 0 chars where today's
/// JSC path returns 17,408 — the floor makes that impossible.
pub const PLATEAU_MIN_CHARS_ENV: &str = "KYVELIX_TEXT_PLATEAU_MIN_CHARS";

/// Default tier-0 sufficiency floor (chars). Empirically every static text
/// page carries far more; a shell/interstitial carries far less.
pub const DEFAULT_TIER0_MIN_CHARS: usize = 200;
/// Default tier-0 text/HTML ratio floor.
///
/// Chosen from the WKA27 measured table (same-instance tier-0 text vs the
/// post-JS text of the same document): every site whose page JS ADDS content
/// sits below it (vercel 0.004, nextjs 0.013, github 0.012–0.013) and every
/// site whose tier-0 text is already the whole text sits above it
/// (bbc 0.021, react.dev 0.032, wiki 0.050, usa.gov 0.105, HN 0.122).
/// github is byte-identical too, so it stays on today's path only by
/// forgoing a 4× speedup — never by losing payload.
pub const DEFAULT_TIER0_MIN_RATIO: f64 = 0.015;
/// Default plateau window (ms).
pub const DEFAULT_PLATEAU_MS: u64 = 300;
/// Default plateau floor (chars): the plateau stop never fires before the page
/// has produced this much visible text, so a page that hydrates late (text 0
/// until the very end) is never abandoned.
pub const DEFAULT_PLATEAU_MIN_CHARS: usize = 1000;
/// A page that carries a hydration payload but less than this much visible
/// text is the "content lives in the payload" shell shape (youtube: 0 chars,
/// `__NEXT_DATA__`/`ytInitialData` present) — tier-0 must not accept it.
pub const PAYLOAD_SHELL_MIN_CHARS: usize = 2000;

// ---------------------------------------------------------------------------
// KYVELIX-WKA35 — payload-derived text counted toward tier-0 sufficiency
// ---------------------------------------------------------------------------
//
// The last two time-to-text losses (vercel 3.98×, nextjs 1.45×) are App-Router
// pages whose visible SSR text is *real* (2.2 KB / 4.0 KB) but whose text/HTML
// ratio is tiny because the page embeds its own flight payload. The ratio gate
// therefore escalated them into a full hydration. The content is in the HTML:
// `self.__next_f` (RSC), `__NEXT_DATA__`, `__NUXT__`, `__INITIAL_STATE__`,
// JSON-LD. WKA35 counts the payload's own content characters toward
// sufficiency — but ONLY for a thin-visible document that carries one of those
// *framework* payloads, so ordinary pages (no payload, or GitHub's generic
// `application/json` blob) are untouched and never pay the payload scan.

/// Master switch for counting a framework hydration payload toward sufficiency
/// (default ON; only ever consulted for a thin-visible document that carries a
/// recognised framework payload).
pub const TIER0_PAYLOAD_TEXT_ENV: &str = "KYVELIX_TIER0_PAYLOAD_TEXT";
/// Minimum payload-derived content characters that may justify a skip.
pub const TIER0_PAYLOAD_MIN_CHARS_ENV: &str = "KYVELIX_TIER0_PAYLOAD_MIN_CHARS";
/// Default payload-content floor (chars): a payload must carry at least this
/// much real text to stand in for the missing ratio. SEO JSON-LD on ordinary
/// pages is far smaller, so it cannot flip the gate.
pub const DEFAULT_TIER0_PAYLOAD_MIN_CHARS: usize = 300;
/// Visible SSR text floor for payload-sufficiency. Below this the document is a
/// payload *shell* (visible text is not the SSR render — bbc/youtube class) and
/// keeps escalating; the W714A `json`-only path already serves those.
pub const PAYLOAD_ACCEPT_MIN_VISIBLE: usize = 200;

fn env_disabled(raw: &str) -> bool {
    matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "0" | "false" | "no" | "off"
    )
}

/// Is tier-0 text-first extraction enabled? `KYVELIX_TEXTFIRST=0` (or
/// false/no/off) disables it; anything else, including unset, keeps it on.
pub fn textfirst_enabled() -> bool {
    match std::env::var(TEXTFIRST_ENV) {
        Ok(v) => !env_disabled(&v),
        Err(_) => true,
    }
}

/// `KYVELIX_TIER0_MIN_CHARS` (chars). Invalid/absent ⇒ the default.
pub fn tier0_min_chars() -> usize {
    match std::env::var(TIER0_MIN_CHARS_ENV) {
        Ok(v) => v.trim().parse::<usize>().unwrap_or(DEFAULT_TIER0_MIN_CHARS),
        Err(_) => DEFAULT_TIER0_MIN_CHARS,
    }
}

/// `KYVELIX_TIER0_MIN_RATIO` (0.0–1.0, values above 1 clamp to 1). Invalid,
/// negative or non-finite ⇒ the default.
pub fn tier0_min_ratio() -> f64 {
    match std::env::var(TIER0_MIN_RATIO_ENV) {
        Ok(v) => match v.trim().parse::<f64>() {
            Ok(f) if f.is_finite() && f >= 0.0 => f.min(1.0),
            _ => DEFAULT_TIER0_MIN_RATIO,
        },
        Err(_) => DEFAULT_TIER0_MIN_RATIO,
    }
}

/// `KYVELIX_TEXT_PLATEAU_MS` (`0` disables the plateau stop).
pub fn plateau_ms() -> u64 {
    match std::env::var(PLATEAU_MS_ENV) {
        Ok(v) => v.trim().parse::<u64>().unwrap_or(DEFAULT_PLATEAU_MS),
        Err(_) => DEFAULT_PLATEAU_MS,
    }
}

/// `KYVELIX_TEXT_PLATEAU_MIN_CHARS`: the plateau stop's text floor (chars).
pub fn plateau_min_chars() -> usize {
    match std::env::var(PLATEAU_MIN_CHARS_ENV) {
        Ok(v) => v
            .trim()
            .parse::<usize>()
            .unwrap_or(DEFAULT_PLATEAU_MIN_CHARS),
        Err(_) => DEFAULT_PLATEAU_MIN_CHARS,
    }
}

// ---------------------------------------------------------------------------
// KYVELIX-WKA126 — content-state escalation stop (D1) + quiescence drain
// ---------------------------------------------------------------------------
//
// WKA121 measured the defect this section fixes: on IDENTICAL replayed bytes
// the escalated lane produced 3–4 different texts in 10 runs (aliexpress
// 14,932 / 17,460 / 17,603, bbc 13,863 / 13,992) and **no time knob helped**
// (`TEXT_PLATEAU_MS=3000` → 3 distinct, `NAV_DEADLINE_MS=40000` → 2): the
// variable is WHERE the lane stopped, and every stop condition in the old
// code was a WALL-CLOCK predicate — so which scripts ran, and how far async
// hydration got, depended on host speed.
//
// The stop is now CONTENT-counted in both halves of the lane:
//
//   * `plateau_idle_probes()` — the in-script stop fires after N consecutive
//     script probes with no visible-text growth (`N` probes, never `N` ms);
//   * `quiesce_*` — the post-load drain runs until the realm is quiet by
//     CONTENT (no timer fired, the DOM epoch did not move, the visible text
//     did not change, no document-initiated request and no frame load is
//     outstanding) for `quiesce_idle_rounds()` consecutive rounds.
//
// A lane that reaches quiescence is a FIXED POINT: the same input ends at the
// same content state on a fast and a slow host. A lane that does not (round
// ceiling, drain budget, navigation deadline) is INCOMPLETE and is served
// fail-closed from the frozen tier-0 extraction (`partial: true`), which is
// deterministic by construction. See `crates/cdp/src/dispatch.rs`
// (`KY_QUIESCE_PROBE_JS`, the `WKA126` drain block) and `native_extract`.

/// Consecutive script probes with no visible-text growth that abandon the
/// remaining page scripts. **DEFAULT 0 = no in-script stop**: every script
/// runs, which is what makes the executed script set a property of the
/// document (WKA126 D1). Set `N` to opt into the CONTENT-counted early stop;
/// the wall-clock `KYVELIX_TEXT_PLATEAU_MS` no longer participates in any
/// decision (kept only as the legacy on/off switch).
pub const PLATEAU_IDLE_PROBES_ENV: &str = "KYVELIX_TEXT_PLATEAU_PROBES";
/// Content ceiling (chars) for the in-script text probe. A probe that returns
/// more than this disables further probing for the navigation (a very large
/// document costs a whole serialization per probe). Content-based, so it is
/// the same decision on every host.
pub const PLATEAU_PROBE_MAX_CHARS_ENV: &str = "KYVELIX_TEXT_PLATEAU_PROBE_MAX_CHARS";
/// Master switch for the post-load quiescence drain (`0/false/no/off`
/// restores the pre-WKA126 lane byte-for-byte).
pub const QUIESCE_ENV: &str = "KYVELIX_QUIESCE";
/// Wall-clock CEILING for the drain (ms). The drain DECISION is content-based;
/// this only bounds how long the engine may wait for the page's own requests
/// to retire (`0` disables the drain).
pub const QUIESCE_BUDGET_MS_ENV: &str = "KYVELIX_QUIESCE_BUDGET_MS";
/// Consecutive content-idle drain rounds that declare quiescence.
pub const QUIESCE_IDLE_ROUNDS_ENV: &str = "KYVELIX_QUIESCE_IDLE_ROUNDS";
/// Round ceiling for the drain (one queued page task per round).
pub const QUIESCE_MAX_ROUNDS_ENV: &str = "KYVELIX_QUIESCE_MAX_ROUNDS";
/// Ceiling for ONE drained page task (ms). A drain round must be CHEAP: with
/// the navigation's whole remaining budget a single page task can cost seconds
/// (aliexpress: 2.5–4.0 s/round), so confirming a stable text cost more than
/// the hydration it confirmed and pushed the lane past its deadline.
pub const QUIESCE_PUMP_MS_ENV: &str = "KYVELIX_QUIESCE_PUMP_MS";
/// Frame-count ceiling above which the drain is skipped entirely: every round
/// cascades over the frame tree, which on a frame-storm page (grafana: 3 000+)
/// costs far more than the hydration it waits for.
pub const QUIESCE_MAX_FRAMES_ENV: &str = "KYVELIX_QUIESCE_MAX_FRAMES";

/// Default consecutive no-growth probes (2 scripts with no new text).
///
/// KYVELIX-WKA126 (D1): the stop is CONTENT-counted — 2 consecutive script
/// probes with no visible-text growth above the floor — never a wall clock. It
/// stays ON by default because it is what bounds a frame-storm/heavy page's
/// script lane: with it OFF (`KYVELIX_TEXT_PLATEAU_PROBES=0`) aliexpress
/// reaches its fully hydrated 17,460 ch, but play.grafana.org's 9 scripts then
/// run to the navigation deadline and the page blows the CLI's 60 s attempt
/// budget (measured on `cc4dcfc0`: grafana 0 chars / `status:0` on every run).
pub const DEFAULT_PLATEAU_IDLE_PROBES: usize = 2;
/// Default probe ceiling (chars).
pub const DEFAULT_PLATEAU_PROBE_MAX_CHARS: usize = 200_000;
/// Default drain ceiling: 30 s (a stall ceiling, not a decision). The drain's DECISION is content-based (see
/// `KY_QUIESCE_PROBE_JS`); this only bounds how long the engine may watch a
/// page that keeps changing, so a heavy page cannot spend the whole navigation
/// budget here (WKA131: a 6 s default pushed aliexpress past its 20 s nav
/// deadline and cost it 12.9 K chars of hydrated text).
pub const DEFAULT_QUIESCE_BUDGET_MS: u64 = 30_000;
/// Default consecutive content-idle rounds.
pub const DEFAULT_QUIESCE_IDLE_ROUNDS: u32 = 2;
/// Default drain round ceiling.
pub const DEFAULT_QUIESCE_MAX_ROUNDS: u32 = 256;
/// Default per-round page-task ceiling (ms).
pub const DEFAULT_QUIESCE_PUMP_MS: u64 = 250;
/// Default frame-count ceiling for the drain.
pub const DEFAULT_QUIESCE_MAX_FRAMES: usize = 64;

/// `KYVELIX_TEXT_PLATEAU_PROBES` (consecutive no-growth probes; `0` = no stop).
pub fn plateau_idle_probes() -> usize {
    match std::env::var(PLATEAU_IDLE_PROBES_ENV) {
        Ok(v) => v
            .trim()
            .parse::<usize>()
            .unwrap_or(DEFAULT_PLATEAU_IDLE_PROBES),
        Err(_) => DEFAULT_PLATEAU_IDLE_PROBES,
    }
}

/// `KYVELIX_TEXT_PLATEAU_PROBE_MAX_CHARS` (probe ceiling, chars).
pub fn plateau_probe_max_chars() -> usize {
    match std::env::var(PLATEAU_PROBE_MAX_CHARS_ENV) {
        Ok(v) => v
            .trim()
            .parse::<usize>()
            .unwrap_or(DEFAULT_PLATEAU_PROBE_MAX_CHARS),
        Err(_) => DEFAULT_PLATEAU_PROBE_MAX_CHARS,
    }
}

/// Is the post-load quiescence drain enabled? Default ON.
pub fn quiesce_enabled() -> bool {
    match std::env::var(QUIESCE_ENV) {
        Ok(v) => !env_disabled(&v),
        Err(_) => true,
    }
}

/// `KYVELIX_QUIESCE_BUDGET_MS` (drain ceiling, ms; `0` = drain disabled).
pub fn quiesce_budget_ms() -> u64 {
    match std::env::var(QUIESCE_BUDGET_MS_ENV) {
        Ok(v) => v.trim().parse::<u64>().unwrap_or(DEFAULT_QUIESCE_BUDGET_MS),
        Err(_) => DEFAULT_QUIESCE_BUDGET_MS,
    }
}

/// `KYVELIX_QUIESCE_IDLE_ROUNDS` (consecutive content-idle rounds; min 1).
pub fn quiesce_idle_rounds() -> u32 {
    match std::env::var(QUIESCE_IDLE_ROUNDS_ENV) {
        Ok(v) => v
            .trim()
            .parse::<u32>()
            .unwrap_or(DEFAULT_QUIESCE_IDLE_ROUNDS)
            .max(1),
        Err(_) => DEFAULT_QUIESCE_IDLE_ROUNDS,
    }
}

/// `KYVELIX_QUIESCE_PUMP_MS` (one drained page task, ms; min 1).
pub fn quiesce_pump_ms() -> u64 {
    match std::env::var(QUIESCE_PUMP_MS_ENV) {
        Ok(v) => v
            .trim()
            .parse::<u64>()
            .unwrap_or(DEFAULT_QUIESCE_PUMP_MS)
            .max(1),
        Err(_) => DEFAULT_QUIESCE_PUMP_MS,
    }
}

/// `KYVELIX_QUIESCE_MAX_FRAMES` (frame-count ceiling; `0` = drain even a storm).
pub fn quiesce_max_frames() -> usize {
    match std::env::var(QUIESCE_MAX_FRAMES_ENV) {
        Ok(v) => v
            .trim()
            .parse::<usize>()
            .unwrap_or(DEFAULT_QUIESCE_MAX_FRAMES),
        Err(_) => DEFAULT_QUIESCE_MAX_FRAMES,
    }
}

/// `KYVELIX_QUIESCE_MAX_ROUNDS` (round ceiling; min 1).
pub fn quiesce_max_rounds() -> u32 {
    match std::env::var(QUIESCE_MAX_ROUNDS_ENV) {
        Ok(v) => v
            .trim()
            .parse::<u32>()
            .unwrap_or(DEFAULT_QUIESCE_MAX_ROUNDS)
            .max(1),
        Err(_) => DEFAULT_QUIESCE_MAX_ROUNDS,
    }
}

/// KYVELIX-WKA35: is payload-derived text counted toward sufficiency? Default
/// ON (`KYVELIX_TIER0_PAYLOAD_TEXT=0/false/no/off` disables it).
pub fn payload_text_enabled() -> bool {
    match std::env::var(TIER0_PAYLOAD_TEXT_ENV) {
        Ok(v) => !env_disabled(&v),
        Err(_) => true,
    }
}

/// `KYVELIX_TIER0_PAYLOAD_MIN_CHARS` (chars). Invalid/absent ⇒ the default.
pub fn payload_text_min_chars() -> usize {
    match std::env::var(TIER0_PAYLOAD_MIN_CHARS_ENV) {
        Ok(v) => v
            .trim()
            .parse::<usize>()
            .unwrap_or(DEFAULT_TIER0_PAYLOAD_MIN_CHARS),
        Err(_) => DEFAULT_TIER0_PAYLOAD_MIN_CHARS,
    }
}

/// Bounded ASCII-case-insensitive count of `<script` start tags in the raw
/// HTML. A cheap signal only (comments/attributes can inflate it); the gate
/// never relies on it alone.
pub fn script_count(html: &str) -> usize {
    let b = html.as_bytes();
    let mut n = 0usize;
    let mut i = 0usize;
    while i + 7 <= b.len() {
        if b[i] == b'<' && b[i..i + 7].eq_ignore_ascii_case(b"<script") {
            n += 1;
            i += 7;
        } else {
            i += 1;
        }
    }
    n
}

/// Case-insensitive ASCII substring search (no allocation: the payload scan
/// runs on every navigation and the HTML can be megabytes).
fn contains_ascii_ci(hay: &[u8], needle: &str) -> bool {
    let n = needle.as_bytes();
    if n.is_empty() || n.len() > hay.len() {
        return n.is_empty();
    }
    let first = n[0].to_ascii_lowercase();
    let mut i = 0usize;
    while i + n.len() <= hay.len() {
        if hay[i].to_ascii_lowercase() == first
            && hay[i..i + n.len()].eq_ignore_ascii_case(n)
        {
            return true;
        }
        i += 1;
    }
    false
}

/// Does the raw HTML carry a hydration/SSR JSON payload? Cheap needle scan —
/// the content of a `payload_dominant` page lives in that payload, not in the
/// visible text.
pub fn payload_hint(html: &str) -> bool {
    const NEEDLES: &[&str] = &[
        "__next_data__",
        "self.__next_f",
        "__nuxt__",
        "window.__initial_state__",
        "application/ld+json",
        "application/json",
        "ytinitialdata",
        "window.__data",
    ];
    let b = html.as_bytes();
    NEEDLES.iter().any(|n| contains_ascii_ci(b, n))
}

/// KYVELIX-WKA35: does the raw HTML carry a *framework* hydration payload whose
/// embedded data is the page content? Narrower than [`payload_hint`] (which
/// also fires on a generic `application/json` blob like GitHub's), so ordinary
/// pages never pay the payload scan.
///
/// KYVELIX-WKA53: `application/ld+json` is deliberately NOT here any more. It
/// stays in [`payload_hint`] (so a JSON-LD block can still be *served* as the
/// `json` member), but it must never be the PROOF of sufficiency: JSON-LD is
/// SEO metadata, not page content. sephora.com — a client-rendered e-commerce
/// page whose only "framework payload" is 3 JSON-LD blocks (2,208 ch of
/// schema.org) — was judged `sufficient:payload` and had all page JS skipped,
/// answering 326 ch against Chrome's 564. Only a real SSR/hydration store
/// (`__NEXT_DATA__`, `__next_f`/RSC, `__NUXT__`, `__INITIAL_STATE__`, Apollo,
/// preloaded state) may upgrade `ThinRatio` to `SufficientPayload`.
pub fn framework_payload_hint(html: &str) -> bool {
    const NEEDLES: &[&str] = &[
        "self.__next_f",
        "__next_data__",
        "__nuxt__",
        "window.__initial_state__",
        "__initial_state__",
        "__preloaded_state__",
        "__apollo_state__",
    ];
    let b = html.as_bytes();
    NEEDLES.iter().any(|n| contains_ascii_ci(b, n))
}

/// Gate inputs, all computed from the tier-0 (pre-JS) extraction.
#[derive(Debug, Clone, Copy)]
pub struct Tier0Signals {
    /// Visible text characters the extraction found (`chars().count()`).
    pub text_len: usize,
    /// Raw HTML bytes (the ratio denominator).
    pub html_len: usize,
    /// Live arena nodes in the parsed document.
    pub nodes: usize,
    /// `elements_visited` by the extractor.
    pub elements: usize,
    /// Visible links extracted.
    pub links: usize,
    /// `<script` start tags in the raw HTML.
    pub script_count: usize,
    /// A hydration/SSR payload is present in the HTML.
    pub payload_hint: bool,
    /// `document.title` length (empty titles are an interstitial signal).
    pub title_len: usize,
}

/// Why the gate accepted or refused the tier-0 text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GateVerdict {
    /// The pre-JS text is the product: skip the commit/JS path.
    Sufficient,
    /// No visible text at all (JS shell).
    Empty,
    /// Below `KYVELIX_TIER0_MIN_CHARS`.
    ThinChars,
    /// Below `KYVELIX_TIER0_MIN_RATIO`.
    ThinRatio,
    /// Block/challenge/interstitial shape — escalate (never trust it).
    Interstitial,
    /// Hydration payload with a thin visible text.
    PayloadShell,
    /// KYVELIX-WKA35: the visible text is thin by ratio, but a recognised
    /// framework hydration payload (`__NEXT_DATA__`/`__next_f`/…) carries the
    /// page content in the HTML, so the document is sufficient without JS.
    SufficientPayload,
    /// KYVELIX-WKA117 (P0-2): the text LOOKS sufficient by aggregate size, but
    /// it carries a bare unresolved placeholder ("Loading" as a whole line) in
    /// a document that does have script, i.e. the size came from boilerplate
    /// and a real field is still pending. Never a skip.
    UnresolvedPlaceholder,
    /// KYVELIX-WKA117 (P0-2): a required marker (`KYVELIX_TIER0_REQUIRE_MARKER`)
    /// is absent from the tier-0 text — the caller declared that the page is
    /// not usable without it. Never a skip.
    UnresolvedMarker,
    /// KYVELIX-WKA117 (P0-2): a required selector
    /// (`KYVELIX_TIER0_REQUIRE_SELECTOR`) matches nothing in the parsed
    /// document. Never a skip.
    UnresolvedSelector,
}

impl GateVerdict {
    /// Stable reason string for diagnostics/reports.
    pub fn reason(self) -> &'static str {
        match self {
            GateVerdict::Sufficient => "sufficient",
            GateVerdict::Empty => "empty-text",
            GateVerdict::ThinChars => "text-thin:chars",
            GateVerdict::ThinRatio => "text-thin:ratio",
            GateVerdict::Interstitial => "block-shape",
            GateVerdict::PayloadShell => "payload-dominant",
            GateVerdict::SufficientPayload => "sufficient:payload",
            GateVerdict::UnresolvedPlaceholder => "unresolved:placeholder",
            GateVerdict::UnresolvedMarker => "unresolved:marker",
            GateVerdict::UnresolvedSelector => "unresolved:selector",
        }
    }

    pub fn sufficient(self) -> bool {
        matches!(self, GateVerdict::Sufficient | GateVerdict::SufficientPayload)
    }
}

/// Shape-only block/gate phrases. Deliberately phrase-level: a real article
/// contains none of these in isolation, and the check is additionally bounded
/// to small, link-poor documents.
const GATE_PHRASES: &[&str] = &[
    "access denied",
    "too many requests",
    "unusual traffic",
    "verify you are human",
    "checking your browser",
    "just a moment",
    "attention required",
    "enable javascript and cookies",
    "robot check",
    "are you a robot",
    "captcha",
    "security check",
    "server busy",
    "request blocked",
    "checking if the site connection is secure",
    "press and hold",
    "click the button below",
    "continue shopping",
];

/// Is this a block/challenge/interstitial document? Only credible when the
/// page is small (`<= 600` visible chars) and essentially script-free
/// (`<= 1` script): an interstitial is by construction tiny, while a real
/// page is neither.
pub fn block_shape(text: &str, signals: &Tier0Signals) -> bool {
    if signals.text_len > 600 || signals.script_count > 1 {
        return false;
    }
    let folded = text.to_ascii_lowercase();
    GATE_PHRASES.iter().any(|p| folded.contains(p))
}

/// Compute the gate signals from an extraction.
pub fn signals_from_extraction(e: &dom::NativeExtractionCompact, html: &str) -> Tier0Signals {
    Tier0Signals {
        text_len: e.text.chars().count(),
        html_len: html.len(),
        nodes: e.metadata.live_nodes,
        elements: e.elements_visited,
        links: e.links.len(),
        script_count: script_count(html),
        payload_hint: payload_hint(html),
        title_len: e.title().chars().count(),
    }
}

/// The sufficiency gate. Order matters: an empty/thin document can never be
/// sufficient, a block shape always escalates, and a payload shell escalates
/// even when its visible text would otherwise pass `MIN_CHARS`.
pub fn tier0_gate_for_text(sig: &Tier0Signals, text: &str) -> GateVerdict {
    tier0_gate_with(sig, text, tier0_min_chars(), tier0_min_ratio())
}

/// The gate with explicit thresholds (pure; the env-configured wrapper is
/// [`tier0_gate_for_text`]). Kept separate so the decision is unit-testable
/// without mutating process-global environment.
pub fn tier0_gate_with(
    sig: &Tier0Signals,
    text: &str,
    min_chars: usize,
    min_ratio: f64,
) -> GateVerdict {
    if sig.text_len == 0 {
        return GateVerdict::Empty;
    }
    if sig.text_len < min_chars {
        return GateVerdict::ThinChars;
    }
    if block_shape(text, sig) {
        return GateVerdict::Interstitial;
    }
    // Payload shell first (more specific than the ratio): a hydrated app whose
    // content lives in `__NEXT_DATA__`/`ytInitialData` must escalate even when
    // its shallow text would pass the ratio floor.
    if sig.payload_hint && sig.text_len < PAYLOAD_SHELL_MIN_CHARS {
        return GateVerdict::PayloadShell;
    }
    let ratio = sig.text_len as f64 / sig.html_len.max(1) as f64;
    if ratio < min_ratio {
        return GateVerdict::ThinRatio;
    }
    GateVerdict::Sufficient
}

/// KYVELIX-WKA35: the gate with a payload-derived character count. Only the
/// thin-visible refusals (`ThinChars`/`ThinRatio`/`PayloadShell`) may be
/// upgraded, and only when the document carries a recognised payload hint, has
/// real SSR text (`>= PAYLOAD_ACCEPT_MIN_VISIBLE`, so a pure shell never
/// flips), and the payload itself contributes `>= payload_floor` characters.
/// Every other verdict — `Sufficient`, `Empty`, `Interstitial` — is unchanged.
pub fn tier0_gate_with_payload(
    sig: &Tier0Signals,
    text: &str,
    payload_chars: usize,
    min_chars: usize,
    min_ratio: f64,
    payload_floor: usize,
) -> GateVerdict {
    let base = tier0_gate_with(sig, text, min_chars, min_ratio);
    if matches!(
        base,
        GateVerdict::ThinChars | GateVerdict::ThinRatio | GateVerdict::PayloadShell
    ) && sig.payload_hint
        && sig.text_len >= PAYLOAD_ACCEPT_MIN_VISIBLE
        && payload_chars >= payload_floor
    {
        return GateVerdict::SufficientPayload;
    }
    base
}

/// Env-configured wrapper for [`tier0_gate_with_payload`]. When the feature is
/// disabled (`KYVELIX_TIER0_PAYLOAD_TEXT=0`) this is exactly
/// [`tier0_gate_for_text`].
pub fn tier0_gate_for_text_payload(
    sig: &Tier0Signals,
    text: &str,
    payload_chars: usize,
) -> GateVerdict {
    if !payload_text_enabled() {
        return tier0_gate_for_text(sig, text);
    }
    tier0_gate_with_payload(
        sig,
        text,
        payload_chars,
        tier0_min_chars(),
        tier0_min_ratio(),
        payload_text_min_chars(),
    )
}

/// Per-navigation tier-0 record: what the pre-JS text was, when it was ready,
/// and what the gate decided. Published as the `Kyvelix.textFirst` event and
/// returned by `Kyvelix.textFirstStats`; the extraction reply itself is never
/// touched (it stays byte-identical).
#[derive(Debug, Clone)]
pub struct TextFirstStats {
    pub url: String,
    /// Navigation start → tier-0 extraction complete (ms, zero JS).
    pub t_first_text_ms: f64,
    pub tier0_chars: usize,
    pub html_len: usize,
    pub ratio: f64,
    pub nodes: usize,
    pub elements: usize,
    pub links: usize,
    pub scripts: usize,
    pub payload_hint: bool,
    pub title_len: usize,
    pub min_chars: usize,
    pub min_ratio: f64,
    /// KYVELIX-WKA35: payload-derived content characters that counted toward
    /// sufficiency (0 when no framework payload was scanned).
    pub payload_text_chars: usize,
    /// KYVELIX-WKA35: the skip was justified by a framework hydration payload
    /// (`reason == "sufficient:payload"`).
    pub payload_driven: bool,
    pub reason: String,
    pub sufficient: bool,
    /// The commit/JS path was skipped entirely (no page script executed).
    pub skipped: bool,
    /// KYVELIX-WKA163: why the visibility pass read no stylesheet for this
    /// navigation (`VisStats::skip`, e.g. `tier0-escalate`); `None` when a
    /// fetch ran or the pass was off. Serialised as `skip` — always present,
    /// `null` when absent, so "no skip" and "field missing" cannot be confused.
    pub skip: Option<&'static str>,
    pub plateau_ms: u64,
    /// The plateau stop's live-text floor (chars).
    pub plateau_min_chars: usize,
    /// Escalated escalation stop counters (0 when JS was skipped).
    pub plateau_stopped: bool,
    pub plateau_peak_chars: usize,
    pub plateau_probes: u32,
    /// KYVELIX-WKA117 (P0-1): the navigation's absolute JS deadline fired, so
    /// the live DOM is a PARTIAL hydration — a live text that merely rewrote a
    /// slice of the frozen content is not proof of a complete replacement.
    pub nav_deadline_hit: bool,
    /// KYVELIX-WKA126 (D3): WHY the escalated lane stopped, as one of
    /// `tier0` (the document never ran page JS), `scripts-exhausted` (every
    /// script ran, drain disabled), `quiescence` (the realm reached a content
    /// fixed point), `plateau` (the content-counted in-script stop fired),
    /// `deadline` (the navigation's JS budget was spent) or `incomplete` (the
    /// drain's round/budget ceiling was reached). NEVER empty — every record
    /// carries one, which is what WKA121 found missing on 0/90 runs.
    pub stop_reason: String,
    /// KYVELIX-WKA126 (D2): the lane stopped before the page was quiet, so the
    /// live text is a PARTIAL hydration. The product serves the frozen tier-0
    /// extraction for such a document (`partial:true`), never the live
    /// snapshot.
    pub partial: bool,
    /// The visible-text length the lane LANDED at (the last content sample of
    /// the stop point), published with `stop_reason` so an operator can see
    /// the cut. Not the served length (`partial` documents serve tier-0).
    pub live_chars: usize,
    /// Quiescence-drain rounds run for this navigation (0 = drain skipped).
    pub quiesce_rounds: u32,
    /// Consecutive content-idle drain rounds reached at the stop.
    pub quiesce_idle: u32,
}

impl TextFirstStats {
    pub fn from_signals(url: &str, sig: &Tier0Signals, verdict: GateVerdict) -> Self {
        Self {
            url: url.to_string(),
            t_first_text_ms: 0.0,
            tier0_chars: sig.text_len,
            html_len: sig.html_len,
            ratio: if sig.html_len == 0 {
                0.0
            } else {
                sig.text_len as f64 / sig.html_len as f64
            },
            nodes: sig.nodes,
            elements: sig.elements,
            links: sig.links,
            scripts: sig.script_count,
            payload_hint: sig.payload_hint,
            title_len: sig.title_len,
            min_chars: tier0_min_chars(),
            min_ratio: tier0_min_ratio(),
            payload_text_chars: 0,
            payload_driven: matches!(verdict, GateVerdict::SufficientPayload),
            reason: verdict.reason().to_string(),
            sufficient: verdict.sufficient(),
            skipped: false,
            skip: None,
            plateau_ms: plateau_ms(),
            plateau_min_chars: plateau_min_chars(),
            plateau_stopped: false,
            plateau_peak_chars: 0,
            plateau_probes: 0,
            nav_deadline_hit: false,
            stop_reason: "tier0".to_string(),
            partial: false,
            live_chars: 0,
            quiesce_rounds: 0,
            quiesce_idle: 0,
        }
    }

    pub fn to_json(&self) -> Value {
        json!({
            "url": self.url,
            "t_first_text_ms": self.t_first_text_ms,
            "tier0_chars": self.tier0_chars,
            "html_len": self.html_len,
            "ratio": self.ratio,
            "nodes": self.nodes,
            "elements": self.elements,
            "links": self.links,
            "scripts": self.scripts,
            "payload_hint": self.payload_hint,
            "title_len": self.title_len,
            "min_chars": self.min_chars,
            "min_ratio": self.min_ratio,
            "payload_text_chars": self.payload_text_chars,
            "payload_driven": self.payload_driven,
            "reason": self.reason,
            "sufficient": self.sufficient,
            "skipped": self.skipped,
            // KYVELIX-WKA163: WHY no stylesheet was read for this navigation.
            // Always emitted; `null` when the pass fetched or was disabled.
            "skip": self.skip,
            "plateau_ms": self.plateau_ms,
            "plateau_min_chars": self.plateau_min_chars,
            "plateau_stopped": self.plateau_stopped,
            "plateau_peak_chars": self.plateau_peak_chars,
            "plateau_probes": self.plateau_probes,
            // KYVELIX-WKA117 (P0-1): the live DOM of this navigation is a
            // PARTIAL hydration (the JS deadline fired), so the tier-0 floor
            // keeps priority over a shorter live text.
            "nav_deadline_hit": self.nav_deadline_hit,
            // KYVELIX-WKA126 (D3): the stop is part of every record — the
            // reason it stopped, whether the served text is a partial
            // hydration, and the visible-text length the lane landed at.
            "stop_reason": self.stop_reason,
            "partial": self.partial,
            "live_chars": self.live_chars,
            "quiesce_rounds": self.quiesce_rounds,
            "quiesce_idle": self.quiesce_idle,
        })
    }
}

// ===========================================================================
// KYVELIX-WKA32 — TEXT FROM ANYWHERE (1): same-origin <iframe> documents
// ===========================================================================
//
// WKA27 made the tier-0 extraction the product's text. It walks the MAIN
// document only, so text that lives inside an `<iframe>` never reached
// `Kyvelix.extract` — and a document that carries any `<iframe>` at all was
// excluded from the tier-0 skip ("a frame's document loads from the main
// parse's frame queue"), which means iframe pages paid the whole JS path and
// still returned no iframe text.
//
// WKA32 closes that from the Rust side, with no JS:
//   * `src` resolving to the SAME origin as the navigation (scheme+host+port)
//     is fetched once, at commit time, by the same persona-consistent client
//     the frame queue uses, and its own native extraction is appended to the
//     parent text;
//   * `srcdoc` and `data:text/html,…` frames are self-contained, so they are
//     decoded in place (no network at all);
//   * a CROSS-ORIGIN frame is never fetched here (documented product rule:
//     the engine must not issue a cross-origin subrequest just to read text),
//     and nested frames are not followed (one level, bounded).
//
// Budgets are hard: `KYVELIX_IFRAME_MAX` frames, `KYVELIX_IFRAME_MAX_BYTES`
// per frame, `KYVELIX_IFRAME_BUDGET_MS` total. A page with no same-origin
// frame does zero extra work — its tier-0 cost is unchanged.
//
// `KYVELIX_IFRAMES=0` disables the whole feature (text byte-identical to
// WKA27 for every page).

/// Master kill switch for same-origin iframe text (default ON, extraction
/// mode only — the cdp commit path is the only caller).
pub const IFRAMES_ENV: &str = "KYVELIX_IFRAMES";
/// Maximum number of same-origin frames included per document.
pub const IFRAME_MAX_ENV: &str = "KYVELIX_IFRAME_MAX";
/// Maximum response bytes read per frame document.
pub const IFRAME_MAX_BYTES_ENV: &str = "KYVELIX_IFRAME_MAX_BYTES";
/// Total wall-clock budget for all frame fetches of one navigation (ms).
pub const IFRAME_BUDGET_MS_ENV: &str = "KYVELIX_IFRAME_BUDGET_MS";
pub const DEFAULT_IFRAME_MAX: usize = 8;
pub const DEFAULT_IFRAME_MAX_BYTES: usize = 512 * 1024;
pub const DEFAULT_IFRAME_BUDGET_MS: u64 = 1200;

pub fn iframes_enabled() -> bool {
    match std::env::var(IFRAMES_ENV) {
        Ok(v) => !env_disabled(&v),
        Err(_) => true,
    }
}

pub fn iframe_max() -> usize {
    match std::env::var(IFRAME_MAX_ENV) {
        Ok(v) => v.trim().parse::<usize>().unwrap_or(DEFAULT_IFRAME_MAX),
        Err(_) => DEFAULT_IFRAME_MAX,
    }
}

pub fn iframe_max_bytes() -> usize {
    match std::env::var(IFRAME_MAX_BYTES_ENV) {
        Ok(v) => v
            .trim()
            .parse::<usize>()
            .unwrap_or(DEFAULT_IFRAME_MAX_BYTES),
        Err(_) => DEFAULT_IFRAME_MAX_BYTES,
    }
}

pub fn iframe_budget_ms() -> u64 {
    match std::env::var(IFRAME_BUDGET_MS_ENV) {
        Ok(v) => v.trim().parse::<u64>().unwrap_or(DEFAULT_IFRAME_BUDGET_MS),
        Err(_) => DEFAULT_IFRAME_BUDGET_MS,
    }
}

/// One `<iframe>`'s contribution to the parent text.
#[derive(Debug, Clone, Default)]
pub struct IframeText {
    /// Raw `src` attribute (or "" for `srcdoc`).
    pub src: String,
    /// Absolute URL the frame document was read from ("" when inline).
    pub resolved: String,
    /// `"srcdoc"` | `"data"` | `"http"` — how the document was obtained.
    pub kind: &'static str,
    pub same_origin: bool,
    /// The document was actually read (inline decode or fetch) this navigation.
    pub fetched: bool,
    pub status: u16,
    pub chars: usize,
    pub fetch_ms: f64,
    /// Why the frame contributed no text (None when it contributed).
    pub skipped: Option<&'static str>,
    pub text: String,
}

impl IframeText {
    /// Did this frame add text to the parent payload?
    pub fn included(&self) -> bool {
        self.skipped.is_none() && !self.text.is_empty()
    }

    /// Wire shape for `Kyvelix.extract`'s optional `iframes` object. The full
    /// text is not repeated (it is already inside `text`); a short sample is
    /// published so a caller can see *what* the frame contributed.
    pub fn to_json(&self) -> Value {
        json!({
            "src": self.src,
            "resolved": self.resolved,
            "kind": self.kind,
            "same_origin": self.same_origin,
            "fetched": self.fetched,
            "status": self.status,
            "chars": self.chars,
            "fetch_ms": self.fetch_ms,
            "included": self.included(),
            "skipped": self.skipped,
            "sample": self.text.chars().take(160).collect::<String>(),
        })
    }
}

/// The `<iframe>` specs of a document, in document order: `(src, srcdoc)`.
/// Kept here (rather than in the cdp caller) so the commit-time collector and
/// the extract-time top-up sweep read the arena the same way.
pub fn iframe_specs(doc: &dom::Document) -> Vec<(String, Option<String>)> {
    doc.query_selector_all("iframe")
        .unwrap_or_default()
        .iter()
        .filter_map(|n| doc.node(*n))
        .filter_map(|node| {
            node.data.as_element().map(|e| {
                let get = |name: &str| {
                    e.attrs
                        .iter()
                        .find(|a| a.name.eq_ignore_ascii_case(name))
                        .map(|a| a.value.as_str().to_string())
                };
                (get("src").unwrap_or_default(), get("srcdoc"))
            })
        })
        .collect()
}

/// Same-origin test by `(scheme, host, port)` — the only relation under which
/// this engine reads a frame document without a cross-origin subrequest.
pub fn same_origin(base: &str, other: &str) -> bool {
    fn key(u: &str) -> Option<(String, String, u16)> {
        let p = url::Url::parse(u).ok()?;
        let host = p.host_str()?.to_ascii_lowercase();
        let port = p.port_or_known_default()?;
        Some((p.scheme().to_ascii_lowercase(), host, port))
    }
    match (key(base), key(other)) {
        (Some(a), Some(b)) => a == b,
        _ => false,
    }
}

/// Percent-decode a `data:text/html,…` URL body. `None` for any other scheme
/// or for a base64 payload (not needed by any measured page; refusing it beats
/// silently mis-decoding).
pub fn data_html(u: &str) -> Option<String> {
    let rest = u.strip_prefix("data:")?;
    let comma = rest.find(',')?;
    let meta = &rest[..comma];
    let body = &rest[comma + 1..];
    let lower = meta.to_ascii_lowercase();
    if !(lower.starts_with("text/html") || lower.starts_with("application/xhtml")) {
        return None;
    }
    if lower.contains(";base64") {
        return None;
    }
    let mut out = Vec::with_capacity(body.len());
    let b = body.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            let hex = std::str::from_utf8(&b[i + 1..i + 3]).ok()?;
            let v = u8::from_str_radix(hex, 16).ok()?;
            out.push(v);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    Some(String::from_utf8_lossy(&out).into_owned())
}

/// Native extraction of one frame document: `(visible text, has_scripts)`.
/// Same parser + same visibility rules as the parent (inline style, `[hidden]`,
/// `aria-hidden`), with the frame URL as the base for links/metadata.
pub fn extract_frame_text(html: &str, base: &str) -> (String, bool) {
    let mut doc = dom::parse_html(html);
    if !base.is_empty() {
        doc.set_base_url_str(base);
    }
    let opts = dom::NativeExtractOptions {
        base_url: if base.is_empty() {
            None
        } else {
            Some(base.to_string())
        },
        ..Default::default()
    };
    match dom::extract_document_compact(&doc, &opts) {
        Ok(e) => (e.text, e.has_scripts),
        Err(_) => (String::new(), false),
    }
}

/// Append every included frame's text to the parent payload, each on its own
/// line (the `\n` block separator the extractor already uses). Returns the
/// number of characters appended (frame text only, separators excluded).
pub fn merge_iframe_text(parent: &mut String, frames: &[IframeText]) -> usize {
    let mut added = 0usize;
    for f in frames {
        if !f.included() {
            continue;
        }
        if !parent.is_empty() {
            parent.push('\n');
        }
        parent.push_str(&f.text);
        added += f.chars;
    }
    added
}

/// The `iframes` summary published beside a `Kyvelix.extract` reply (only when
/// the document actually carried frames, so every frame-free fixture stays
/// byte-identical).
pub fn iframe_summary(frames: &[IframeText]) -> Value {
    let included = frames.iter().filter(|f| f.included()).count();
    let chars: usize = frames.iter().filter(|f| f.included()).map(|f| f.chars).sum();
    let fetch_ms: f64 = frames.iter().map(|f| f.fetch_ms).sum();
    json!({
        "frames": frames.len(),
        "same_origin": frames.iter().filter(|f| f.same_origin).count(),
        "included": included,
        "chars": chars,
        "fetch_ms": (fetch_ms * 100.0).round() / 100.0,
        "items": frames.iter().map(|f| f.to_json()).collect::<Vec<_>>(),
    })
}

// ===========================================================================
// KYVELIX-WKA32 — TEXT FROM ANYWHERE (2): bounded lazy reveal (OPT-IN)
// ===========================================================================
//
// Text that only appears after a scroll / "load more" is out of tier-0's
// reach by construction: tier-0 runs before any page JS. `KYVELIX_LAZY_REVEAL=1`
// opts into a bounded reveal pass on the FIRST `Kyvelix.extract` of a
// document whose JS DOM was deferred: materialize the shim (page JS runs),
// scroll to the bottom in `KYVELIX_LAZY_STEPS` steps waiting
// `KYVELIX_LAZY_STEP_WAIT_MS` between them, all inside a hard
// `KYVELIX_LAZY_MAX_MS` budget, then re-extract from the synced arena.
//
// It is OFF by default and must stay that way: it costs the whole page-JS
// path plus `steps × wait`, which is exactly what tier-0 exists to avoid.
// The measured cost/benefit is in the wave report.

pub const LAZY_REVEAL_ENV: &str = "KYVELIX_LAZY_REVEAL";
pub const LAZY_STEPS_ENV: &str = "KYVELIX_LAZY_STEPS";
pub const LAZY_MAX_MS_ENV: &str = "KYVELIX_LAZY_MAX_MS";
pub const LAZY_STEP_WAIT_MS_ENV: &str = "KYVELIX_LAZY_STEP_WAIT_MS";
pub const DEFAULT_LAZY_STEPS: usize = 6;
pub const DEFAULT_LAZY_MAX_MS: u64 = 2500;
pub const DEFAULT_LAZY_STEP_WAIT_MS: u64 = 250;

pub fn lazy_reveal_enabled() -> bool {
    match std::env::var(LAZY_REVEAL_ENV) {
        Ok(v) => !env_disabled(&v),
        Err(_) => false,
    }
}

pub fn lazy_steps() -> usize {
    match std::env::var(LAZY_STEPS_ENV) {
        Ok(v) => v.trim().parse::<usize>().unwrap_or(DEFAULT_LAZY_STEPS),
        Err(_) => DEFAULT_LAZY_STEPS,
    }
}

pub fn lazy_max_ms() -> u64 {
    match std::env::var(LAZY_MAX_MS_ENV) {
        Ok(v) => v.trim().parse::<u64>().unwrap_or(DEFAULT_LAZY_MAX_MS),
        Err(_) => DEFAULT_LAZY_MAX_MS,
    }
}

pub fn lazy_step_wait_ms() -> u64 {
    match std::env::var(LAZY_STEP_WAIT_MS_ENV) {
        Ok(v) => v
            .trim()
            .parse::<u64>()
            .unwrap_or(DEFAULT_LAZY_STEP_WAIT_MS),
        Err(_) => DEFAULT_LAZY_STEP_WAIT_MS,
    }
}

/// One reveal step: scroll one viewport further down and report where the
/// document stands. Pure DOM arithmetic — it never fetches anything itself;
/// whatever the page's own observers do in response is the page's business.
pub fn lazy_scroll_eval(step: usize) -> String {
    format!(
        "(function(){{try{{\
           var d=globalThis.document;var b=d&&(d.scrollingElement||d.documentElement||d.body);\
           var ih=(globalThis.innerHeight||0)||900;var h=(b&&b.scrollHeight)||0;\
           var y=Math.min(h, Math.round(ih*{step}));\
           if(typeof globalThis.scrollTo==='function')globalThis.scrollTo(0,y);\
           try{{var I=globalThis[Symbol.for('kyvelix.internal')];if(I&&typeof I.__kyDeepFrameState==='function'){{var s=I.__kyDeepFrameState(globalThis);s=s||{{}};}}}}catch(_){{}}\
           var t=d&&d.body?String(d.body.textContent||''):'';t=t.replace(/[\\s\\u00A0]+/g,' ').trim();\
           return JSON.stringify([y|0,h|0,t.length|0]);\
         }}catch(e){{return JSON.stringify([0,0,0]);}}}})()",
        step = step
    )
}

/// Per-navigation record of an executed reveal pass.
#[derive(Debug, Clone, Default)]
pub struct LazyRevealStats {
    pub enabled: bool,
    pub ran: bool,
    pub materialized: bool,
    pub steps: usize,
    pub extra_ms: f64,
    pub chars_before: usize,
    pub chars_after: usize,
    /// Why the pass stopped early ("" when it completed its step count).
    pub stop: String,
}

impl LazyRevealStats {
    pub fn to_json(&self) -> Value {
        json!({
            "enabled": self.enabled,
            "ran": self.ran,
            "materialized": self.materialized,
            "steps": self.steps,
            "extra_ms": (self.extra_ms * 100.0).round() / 100.0,
            "chars_before": self.chars_before,
            "chars_after": self.chars_after,
            "gain_chars": self.chars_after.saturating_sub(self.chars_before),
            "stop": self.stop,
        })
    }
}

// ===========================================================================
// KYVELIX-WKA117 — CONTENT-INTEGRITY DEFECTS (P0-1, P0-2, P0-3, P0-8)
// ===========================================================================
//
// The 2026-12-26 weakness sweep (KY-BRO-weakness-sweep-2026-12-26.md) found
// four ways the text scraper can return the WRONG text while looking
// successful. They are all decision defects, not extraction defects, so the
// decisions are pure functions here and the cdp lanes below only read them:
//
//   * P0-1 — `native_extract` compared live vs frozen tier-0 **lengths**, so a
//     shorter valid update ("Previous listing, price 99.00, waiting for a new
//     update" → "FRESHITEM 72.00") lost to the stale longer text. The rule is
//     now field-level evidence ([`serve_live`]): a real replacement (new
//     content present ∧ old content absent) wins over length, while a wipe or
//     a mid-flight truncation still falls back to the frozen SSR text.
//   * P0-2 — the 16 KiB crossover plus aggregate text sufficiency froze pages
//     whose size was BOILERPLATE and whose real field was still an unresolved
//     placeholder. [`tier0_gate_with_unresolved`] refuses the skip for that
//     shape (and for a configured required marker/selector) and escalates.
//   * P0-3 — readiness answered at document completion, so text a timer wrote
//     100–600 ms later was never seen. [`ready_settle_ms`] /
//     [`ready_settle_thin_chars`] bound the post-ready mutation window the cdp
//     probe opens for THIN/PLACEHOLDER documents only.
//   * P0-8 — the tier-0 visibility plan was applied to the pre-JS arena and
//     then restored, so the live walk served class-hidden content again. The
//     plan's sheet set is cached per document ([`VisSheetCache`]) and rebuilt
//     against the CURRENT snapshot ([`vis_rebuild_sheets`]), which also picks
//     up dynamically revealed elements because `visplan::build` already lets a
//     normal inline `display` declaration beat an author hiding rule.

// ---------------------------------------------------------------------------
// P0-2 — "looks sufficient but a field is still pending"
// ---------------------------------------------------------------------------

/// Master switch for the unresolved-placeholder escalation (default ON;
/// `0/false/no/off` restores the pure size gate).
pub const TIER0_UNRESOLVED_ENV: &str = "KYVELIX_TIER0_UNRESOLVED";
/// Optional required marker: when set and absent from the tier-0 text, the
/// document escalates instead of skipping.
pub const TIER0_REQUIRE_MARKER_ENV: &str = "KYVELIX_TIER0_REQUIRE_MARKER";
/// Optional required selector: when set and it matches nothing in the parsed
/// document, the document escalates instead of skipping.
pub const TIER0_REQUIRE_SELECTOR_ENV: &str = "KYVELIX_TIER0_REQUIRE_SELECTOR";

/// Is the tier-0 unresolved-placeholder escalation enabled?
pub fn unresolved_enabled() -> bool {
    match std::env::var(TIER0_UNRESOLVED_ENV) {
        Ok(v) => !env_disabled(&v),
        Err(_) => true,
    }
}

/// `KYVELIX_TIER0_REQUIRE_MARKER` (unset/empty ⇒ no requirement).
pub fn require_marker() -> Option<String> {
    match std::env::var(TIER0_REQUIRE_MARKER_ENV) {
        Ok(v) if !v.trim().is_empty() => Some(v.trim().to_string()),
        _ => None,
    }
}

/// `KYVELIX_TIER0_REQUIRE_SELECTOR` (unset/empty ⇒ no requirement).
pub fn require_selector() -> Option<String> {
    match std::env::var(TIER0_REQUIRE_SELECTOR_ENV) {
        Ok(v) if !v.trim().is_empty() => Some(v.trim().to_string()),
        _ => None,
    }
}

/// Longest line that still counts as an unresolved-field placeholder (chars,
/// trimmed). The sweep's stale shape — "Previous listing, price 99.00, waiting
/// for a new update" at 54 chars — is the calibration point: a real article
/// line is longer, and the phrase must sit on a word boundary anyway.
pub const PLACEHOLDER_LINE_MAX_CHARS: usize = 64;

/// Placeholder phrases (lowercase, word-boundary matched). Deliberately
/// phrase-level: each one names a field that is still being filled.
const PLACEHOLDER_PHRASES: &[&str] = &[
    "loading",
    "please wait",
    "waiting for",
    "waiting on",
    "fetching",
    "processing",
    "just a moment",
    "one moment",
];

fn is_word_byte(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_'
}

/// Case-insensitive, word-boundary substring test (`loading` must not match
/// `unloading`/`reloading`).
fn contains_phrase(lower: &str, needle: &str) -> bool {
    let b = lower.as_bytes();
    let n = needle.as_bytes();
    if n.is_empty() || b.len() < n.len() {
        return false;
    }
    let mut i = 0usize;
    while i + n.len() <= b.len() {
        if b[i..i + n.len()].eq_ignore_ascii_case(n) {
            let before_ok = i == 0 || !is_word_byte(b[i - 1]);
            let after = i + n.len();
            let after_ok = after >= b.len() || !is_word_byte(b[after]);
            if before_ok && after_ok {
                return true;
            }
        }
        i += 1;
    }
    false
}

/// Does this LINE read as an unresolved placeholder? Returns the matched
/// phrase. Line-based because the rendered-text contract already emits block
/// line breaks, so a pending slot is one line.
pub fn placeholder_line(line: &str) -> Option<&'static str> {
    let t = line.trim();
    if t.is_empty() || t.chars().count() > PLACEHOLDER_LINE_MAX_CHARS {
        return None;
    }
    let lower = t.to_ascii_lowercase();
    for p in PLACEHOLDER_PHRASES {
        if contains_phrase(&lower, p) {
            return Some(*p);
        }
    }
    None
}

/// First placeholder LINE of a rendered text, or `None` (line index included
/// for diagnostics).
pub fn placeholder_in_text(text: &str) -> Option<(&'static str, usize)> {
    for (i, line) in text.split('\n').enumerate() {
        if let Some(p) = placeholder_line(line) {
            return Some((p, i));
        }
    }
    None
}

/// Does the text contain any placeholder line? (cheap boolean used by the
/// readiness settle gate.)
pub fn has_placeholder(text: &str) -> bool {
    placeholder_in_text(text).is_some()
}

// ---------------------------------------------------------------------------
// WKA148 — placeholder LINES are not placeholder SLOTS
// ---------------------------------------------------------------------------
//
// WKA117's arm scanned every line for a phrase, so a documentation TITLE that
// merely contains one ("5.4. Loading", "Text Processing Services",
// "select — Waiting for I/O completion", "Loading of .netrc files.",
// "Fetching internet resources with urllib") downgraded a SUFFICIENT page into
// ~870 ms of gain-0 escalation (WKA144: docs.python.org 0.77 → 0.58 p/s).
//
// A pending field is a bare value: the line is the placeholder and nothing
// else. Prose/titles that carry a prefix or trailing words are headings, not
// slots. Two shapes still escalate:
//   * a BARE line (`Loading`, `Please wait…`, `Fetching:`) in any document, and
//   * any placeholder line in a document of ≤ 8 content lines, i.e. a page
//     that is ONE field — WKA117's 54-char calibration
//     ("Previous listing, price 99.00, waiting for a new update").
// `placeholder_line`/`placeholder_in_text` stay as they are: P0-1's field
// evidence and P0-3's settle window deliberately remain phrase-wide.

/// At or below this many non-empty lines a document is ONE field, so a
/// placeholder line is the whole page rather than a heading in prose.
pub const PLACEHOLDER_SLOT_MAX_LINES: usize = 8;

/// Trailing punctuation that a bare field may carry (`Loading…`, `Loading.`).
fn strip_placeholder_punct(line: &str) -> &str {
    let mut t = line.trim_end();
    loop {
        let before = t.len();
        for suf in ["...", "…", ".", "!", ":", ";", ",", "—", "–", "-"] {
            if let Some(s) = t.strip_suffix(suf) {
                t = s.trim_end();
                break;
            }
        }
        if t.len() == before {
            return t;
        }
    }
}

/// Is this LINE a bare placeholder field (the whole line IS the phrase, modulo
/// trailing punctuation)? Titles with a number prefix, a name prefix or
/// trailing prose are not.
pub fn placeholder_slot_line(line: &str) -> Option<&'static str> {
    let t = line.trim();
    if t.is_empty() || t.chars().count() > PLACEHOLDER_LINE_MAX_CHARS {
        return None;
    }
    let lower = strip_placeholder_punct(t).to_ascii_lowercase();
    if lower.is_empty() {
        return None;
    }
    PLACEHOLDER_PHRASES.iter().find(|p| lower == **p).copied()
}

/// First placeholder SLOT of a rendered text, or `None` (line index included
/// for diagnostics). A slot is a bare field line, or any placeholder line when
/// the document is a single field (`≤ PLACEHOLDER_SLOT_MAX_LINES` lines).
pub fn placeholder_slot_in_text(text: &str) -> Option<(&'static str, usize)> {
    let mut content_lines = 0usize;
    let mut bare: Option<(&'static str, usize)> = None;
    for (i, line) in text.split('\n').enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        content_lines += 1;
        if bare.is_none() {
            if let Some(p) = placeholder_slot_line(line) {
                bare = Some((p, i));
            }
        }
    }
    if content_lines <= PLACEHOLDER_SLOT_MAX_LINES {
        return placeholder_in_text(text);
    }
    bare
}

/// Does the text carry a placeholder SLOT? (the gate's arm — see
/// [`placeholder_slot_in_text`]).
pub fn has_placeholder_slot(text: &str) -> bool {
    placeholder_slot_in_text(text).is_some()
}

/// The gate with the WKA117 unresolved signals. Pure and unit-testable: the
/// env-configured wrapper is [`tier0_gate_for_text_unresolved`].
///
/// Only a SUFFICIENT verdict can be downgraded — `Empty`/`ThinChars`/
/// `ThinRatio`/`Interstitial`/`PayloadShell` already escalate, and
/// `SufficientPayload` (a framework hydration payload carries the content) is
/// also left alone: a payload-driven skip is the bbc/youtube class, whose
/// "Loading" line is a *visible* shell that never becomes content.
pub fn tier0_gate_with_unresolved(
    sig: &Tier0Signals,
    text: &str,
    payload_chars: usize,
    require_marker: Option<&str>,
    unresolved_on: bool,
) -> GateVerdict {
    let base = tier0_gate_with_payload(
        sig,
        text,
        payload_chars,
        tier0_min_chars(),
        tier0_min_ratio(),
        payload_text_min_chars(),
    );
    if !matches!(base, GateVerdict::Sufficient) {
        return base;
    }
    // A document with no script cannot resolve anything, so its placeholder is
    // its text (a static page that literally says "Loading" is not our
    // problem to fix by running JS that does not exist).
    //
    // WKA148: only a placeholder SLOT escalates. A documentation heading that
    // merely contains a phrase ("5.4. Loading", "Fetching internet resources
    // with urllib") is text, not a pending field, and must keep the fast path.
    if unresolved_on && sig.script_count > 0 && has_placeholder_slot(text) {
        return GateVerdict::UnresolvedPlaceholder;
    }
    if let Some(m) = require_marker {
        if !m.is_empty() && !text.contains(m) {
            return GateVerdict::UnresolvedMarker;
        }
    }
    base
}

/// Env-configured wrapper (payload counting on/off, marker requirement, the
/// `KYVELIX_TIER0_UNRESOLVED` switch) — exactly
/// [`tier0_gate_for_text_payload`] when nothing applies.
pub fn tier0_gate_for_text_unresolved(
    sig: &Tier0Signals,
    text: &str,
    payload_chars: usize,
    require_marker: Option<&str>,
) -> GateVerdict {
    let payload_chars = if payload_text_enabled() {
        payload_chars
    } else {
        0
    };
    tier0_gate_with_unresolved(
        sig,
        text,
        payload_chars,
        require_marker,
        unresolved_enabled(),
    )
}

// ---------------------------------------------------------------------------
// P0-1 — field-level replacement evidence (live vs frozen tier-0 text)
// ---------------------------------------------------------------------------

/// A frozen document at or below this many characters is ONE field, so a swap
/// in it is trusted as a replacement instead of being judged by retention
/// (the WKA117 fixture: 54 chars "…price 99.00, waiting for a new update" ⇒
/// 16 chars "FRESHITEM 72.00").
pub const SWAP_TRUST_FROZEN_CHARS: usize = 400;
/// Retention floor for a replacement inside a LARGER document: the live text
/// must still carry at least this fraction of the frozen content's weight, so
/// a hydration wipe (or a truncation) can never win by novelty alone.
pub const SWAP_RETAIN_MIN: f64 = 0.5;
/// Above this size the token evidence is skipped (both sides would need a
/// large allocation); the length rule + placeholder arm still apply.
pub const EVIDENCE_MAX_BYTES: usize = 512 * 1024;

/// What the live text did to the frozen text. Published for diagnostics.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TextEvidence {
    pub frozen_chars: usize,
    pub live_chars: usize,
    /// Weighted fraction of the frozen content that is still present live.
    pub retained_ratio: f64,
    /// Content words the live text has and the frozen text does not.
    pub novel_words: usize,
    /// Content words the frozen text has and the live text does not.
    pub lost_words: usize,
    /// The frozen text carries a bare placeholder line.
    pub frozen_placeholder: bool,
    /// The live text carries a bare placeholder line.
    pub live_placeholder: bool,
    /// A real replacement was detected (see [`serve_live`]).
    pub replacement: bool,
}

/// Content words: lowercased alphanumeric runs of at least 2 chars. Weight is
/// the word's character count, so a long paragraph outweighs a menu label.
fn content_words(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut cur = String::new();
    for c in text.chars() {
        if c.is_alphanumeric() {
            for lc in c.to_lowercase() {
                cur.push(lc);
            }
        } else if !cur.is_empty() {
            if cur.chars().count() >= 2 {
                out.push(std::mem::take(&mut cur));
            } else {
                cur.clear();
            }
        }
    }
    if cur.chars().count() >= 2 {
        out.push(cur);
    }
    out
}

fn word_weight(w: &str) -> usize {
    w.chars().count()
}

/// Compare a live extraction with the frozen tier-0 text.
///
/// `partial_hydration` = the navigation's JS was abandoned (deadline hit or
/// the plateau stop fired), so the live DOM is a PARTIAL hydration: a live
/// text that merely rewrote a slice of the frozen content is not proof of a
/// complete replacement and the frozen floor stays authoritative (WKA53's
/// asos 1,566 vs 1,590 case).
pub fn text_evidence(frozen: &str, live: &str, partial_hydration: bool) -> TextEvidence {
    let frozen_chars = frozen.chars().count();
    let live_chars = live.chars().count();
    let frozen_placeholder = placeholder_in_text(frozen).is_some();
    let live_placeholder = placeholder_in_text(live).is_some();
    let mut ev = TextEvidence {
        frozen_chars,
        live_chars,
        retained_ratio: if frozen_chars == 0 { 1.0 } else { 0.0 },
        novel_words: 0,
        lost_words: 0,
        frozen_placeholder,
        live_placeholder,
        replacement: false,
    };
    if frozen.is_empty() || live.is_empty() {
        ev.replacement = frozen.is_empty() && !live.is_empty();
        ev.retained_ratio = if frozen_chars == 0 { 1.0 } else { 0.0 };
        return ev;
    }
    if frozen.len() > EVIDENCE_MAX_BYTES || live.len() > EVIDENCE_MAX_BYTES {
        // Too large to tokenise here: fall back to the placeholder signal.
        ev.replacement = frozen_placeholder && !live_placeholder;
        return ev;
    }
    // Multiset difference both ways (sorted merge, no hashing).
    let mut f_sorted = content_words(frozen);
    f_sorted.sort_unstable();
    let mut l_sorted = content_words(live);
    l_sorted.sort_unstable();
    let mut total: usize = f_sorted.iter().map(|w| word_weight(w)).sum();
    if total == 0 {
        total = 1;
    }
    let mut retained: usize = 0;
    let mut novel: usize = 0;
    let mut lost: usize = 0;
    let (mut i, mut j) = (0usize, 0usize);
    while i < f_sorted.len() || j < l_sorted.len() {
        if i >= f_sorted.len() {
            novel += 1;
            j += 1;
        } else if j >= l_sorted.len() {
            lost += 1;
            i += 1;
        } else {
            match f_sorted[i].cmp(&l_sorted[j]) {
                std::cmp::Ordering::Equal => {
                    retained += word_weight(&f_sorted[i]);
                    i += 1;
                    j += 1;
                }
                std::cmp::Ordering::Less => {
                    lost += 1;
                    i += 1;
                }
                std::cmp::Ordering::Greater => {
                    novel += 1;
                    j += 1;
                }
            }
        }
    }
    ev.retained_ratio = retained as f64 / total as f64;
    ev.novel_words = novel;
    ev.lost_words = lost;
    let small = frozen_chars <= SWAP_TRUST_FROZEN_CHARS;
    let retains = small || ev.retained_ratio >= SWAP_RETAIN_MIN;
    ev.replacement = (frozen_placeholder && !live_placeholder && retains)
        || (!partial_hydration && novel > 0 && lost > 0 && retains);
    ev
}

/// P0-1 decision: may the live text REPLACE the frozen tier-0 text even
/// though it is shorter? (The caller only asks when `live < frozen`; a longer
/// live text always wins, as before.)
///
/// Order matters:
///  1. an empty live text is a wipe ⇒ keep the frozen SSR text;
///  2. a live text that is itself an unresolved placeholder ⇒ keep frozen;
///  3. a frozen PLACEHOLDER that the live text resolved ⇒ replacement (this is
///     the "19,448 chars with a stale Loading field" class);
///  4. otherwise a swap is trusted only with positive evidence both ways —
///     something new appeared ∧ something old disappeared — and either the
///     document is one field (`<= SWAP_TRUST_FROZEN_CHARS`) or the live text
///     still carries most of the frozen content (`SWAP_RETAIN_MIN`), and the
///     hydration was not abandoned mid-flight.
pub fn serve_live(frozen: &str, live: &str, partial_hydration: bool) -> bool {
    if live.trim().is_empty() {
        return false;
    }
    let frozen_chars = frozen.chars().count();
    let live_chars = live.chars().count();
    if live_chars >= frozen_chars {
        // KYVELIX-WKA126 (D2, gap 2): a LENGTH comparison may never override a
        // partial hydration. WKA131 measured the consequence on bbc: 6 of 9
        // deadline-cut runs served the longer live read (13,992) instead of the
        // frozen tier-0 text (13,863), i.e. the fail-closed contract was open in
        // the `live > frozen` direction. Making it a property of THIS function
        // (not of one call site) means a second caller cannot re-open it.
        // Field-level evidence below still applies: a resolved placeholder is
        // a real replacement even on a cut lane (WKA117 P0-2).
        return !partial_hydration;
    }
    if frozen_chars == 0 {
        return true;
    }
    let ev = text_evidence(frozen, live, partial_hydration);
    if ev.live_placeholder && !ev.frozen_placeholder {
        return false;
    }
    ev.replacement
}

// ---------------------------------------------------------------------------
// P0-3 — bounded post-ready mutation window (thin / placeholder documents)
// ---------------------------------------------------------------------------

/// Post-ready settle budget (ms). `0` disables the window entirely.
pub const READY_SETTLE_MS_ENV: &str = "KYVELIX_READY_SETTLE_MS";
/// A document whose WHOLE visible text is below this many characters is an
/// empty shell (a thin/placeholder document — "Loading", "0 items", nothing),
/// not a page: only those pay the post-ready window.
pub const READY_SETTLE_THIN_CHARS_ENV: &str = "KYVELIX_READY_SETTLE_THIN_CHARS";
pub const DEFAULT_READY_SETTLE_MS: u64 = 900;
pub const DEFAULT_READY_SETTLE_THIN_CHARS: usize = 8;

/// `KYVELIX_READY_SETTLE_MS` (default 900; `0` disables).
pub fn ready_settle_ms() -> u64 {
    match std::env::var(READY_SETTLE_MS_ENV) {
        Ok(v) => v.trim().parse::<u64>().unwrap_or(DEFAULT_READY_SETTLE_MS),
        Err(_) => DEFAULT_READY_SETTLE_MS,
    }
}

/// `KYVELIX_READY_SETTLE_THIN_CHARS` (default 8).
pub fn ready_settle_thin_chars() -> usize {
    match std::env::var(READY_SETTLE_THIN_CHARS_ENV) {
        Ok(v) => v
            .trim()
            .parse::<usize>()
            .unwrap_or(DEFAULT_READY_SETTLE_THIN_CHARS),
        Err(_) => DEFAULT_READY_SETTLE_THIN_CHARS,
    }
}

/// Should this document open the post-ready mutation window?
///
/// Only two shapes can be waiting for data: a text that still carries an
/// unresolved placeholder (`Loading` / `waiting for …`), and an effectively
/// EMPTY document (nothing but whitespace). Everything else — including a
/// small page that already shows its final text — pays nothing, which is the
/// "no cost on substantial pages" rule read strictly: the sweep's own
/// immediate-replacement page (16 chars of fresh text) must not pay the window.
/// `KYVELIX_READY_SETTLE_THIN_CHARS` is the "effectively empty" ceiling.
pub fn wants_ready_settle(text: &str, empty_chars: usize) -> bool {
    if has_placeholder(text) {
        return true;
    }
    text.trim().chars().count() < empty_chars
}

// ---------------------------------------------------------------------------
// P0-8 — reapply the tier-0 visibility plan to a CURRENT snapshot
// ---------------------------------------------------------------------------

/// Per-navigation cache of the sheet set the tier-0 visibility plan was built
/// from, so an extraction of a LATER snapshot can rebuild the same plan
/// against the live arena. `inline_count` / `screen_links` are stored so a
/// document whose stylesheet structure changed (a script inserted a `<style>`
/// or a `<link>`) is detected rather than planned from a stale set.
#[derive(Debug, Clone, Default)]
pub struct VisSheetCache {
    pub base_url: String,
    pub inline_count: usize,
    pub screen_links: usize,
    pub external: Vec<(String, String)>,
    /// The commit-time plan was applicable (complete cascade, or the measured
    /// partial opt-in).
    pub applied: bool,
}

impl VisSheetCache {
    pub fn is_usable(&self) -> bool {
        self.applied && (self.inline_count > 0 || !self.external.is_empty())
    }
}

/// Rebuild the sheet list (document order) for the CURRENT document from a
/// commit-time [`VisSheetCache`]: inline `<style>` texts are read live (a
/// script may have edited them), external sheet bytes come from the cache (no
/// fetch at extraction time). `None` when the sheet structure changed or a
/// sheet the plan depended on is missing — the caller then keeps the
/// unfiltered walk rather than planning from an incomplete cascade.
pub fn vis_rebuild_sheets(
    doc: &dom::Document,
    base_url: &str,
    cache: &VisSheetCache,
) -> Option<Vec<String>> {
    if !cache.is_usable() {
        return None;
    }
    let base = if base_url.is_empty() {
        cache.base_url.as_str()
    } else {
        base_url
    };
    let (refs, screen_links, _foreign_hosts) = vis_sheet_refs(doc, base);
    if screen_links != cache.screen_links {
        return None;
    }
    let mut inline = 0usize;
    let mut sheets: Vec<String> = Vec::new();
    for r in refs {
        match r {
            VisSheetRef::Inline(t) => {
                inline += 1;
                sheets.push(t);
            }
            VisSheetRef::External(u) => {
                let hit = cache.external.iter().find(|(url, _)| url == &u)?;
                sheets.push(hit.1.clone());
            }
        }
    }
    if inline != cache.inline_count || sheets.is_empty() {
        return None;
    }
    Some(sheets)
}

/// Build the plan against `doc`'s CURRENT snapshot and write it into the
/// inline styles. The caller MUST `restore` it (`VisApplied::restore`) right
/// after the walk — the arena is otherwise left with synthetic CSS.
///
/// `visplan::build` re-evaluates selector matching AND the inline overlay, so a
/// page script that revealed a hidden element with an inline `display` wins
/// over the class rule (dynamically revealed elements stay visible) while an
/// element the plan hides again is pruned.
pub fn vis_reapply(
    doc: &mut dom::Document,
    base_url: &str,
    cache: &VisSheetCache,
) -> Option<VisApplied> {
    let sheets = vis_rebuild_sheets(doc, base_url, cache)?;
    let opts = vis_scan_options(if base_url.is_empty() {
        None
    } else {
        Some(base_url)
    });
    Some(apply_vis_plan(doc, &sheets, &opts))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hn_like() -> String {
        r#"<html><head><title>T</title><style>body{margin:0}</style></head>
           <body><div class="x" style="display:none">HIDDEN</div><p id="p">Hello
           <a href="/a">A</a></p></body></html>"#
            .to_string()
    }

    #[test]
    fn w431a_script_prescan() {
        assert!(!html_may_have_scripts(""));
        assert!(!html_may_have_scripts("<p>no scripts here</p>"));
        assert!(html_may_have_scripts("<SCRIPT>x</SCRIPT>"));
        assert!(html_may_have_scripts("<body><script src=a.js></script>"));
        assert!(!html_may_have_scripts("<p>scrip t</p>"));
    }

    #[test]
    fn w431a_css_can_hide() {
        let doc = dom::parse_html(&hn_like());
        // body{margin:0} — no display/visibility rule => cannot hide.
        assert!(!css_can_hide(&doc));
        let doc = dom::parse_html("<html><head><style>.h{display:none}</style></head><body></body></html>");
        assert!(css_can_hide(&doc));
        let doc = dom::parse_html("<html><head><link rel=stylesheet href=/a.css></head><body></body></html>");
        assert!(css_can_hide(&doc));
        let doc = dom::parse_html("<html><body><p>x</p></body></html>");
        assert!(!css_can_hide(&doc));
    }

    #[test]
    fn w431a_extraction_json_matches_native_snapshot() {
        let html = hn_like();
        let doc = dom::parse_html(&html);
        let opts = dom::NativeExtractOptions::default();
        let compact = dom::extract_document_compact(&doc, &opts).expect("compact");
        let owned = dom::extract_document(&doc, &opts).expect("owned");
        let j = extraction_json(&compact);
        assert_eq!(j["ok"], json!(true));
        assert_eq!(j["title"], json!(owned.title));
        assert_eq!(j["text"], json!(owned.text));
        assert_eq!(j["attrs"].as_array().unwrap().len(), owned.attrs.len());
        assert_eq!(j["links"].as_array().unwrap().len(), owned.links.len());
        assert_eq!(j["hidden_nodes_skipped"], json!(owned.hidden_nodes_skipped));
        for (i, a) in owned.attrs.iter().enumerate() {
            assert_eq!(j["attrs"][i]["tag"], json!(a.tag));
            assert_eq!(j["attrs"][i]["name"], json!(a.name));
            assert_eq!(j["attrs"][i]["value"], json!(a.value));
        }
        // Inline `display:none` subtree stays hidden in the extraction.
        assert!(owned.hidden_nodes_skipped >= 1);
        assert!(!owned.text.contains("HIDDEN"));
    }

    #[test]
    fn w431a_options_from_params() {
        let p = json!({
            "include_text": false,
            "includeAttrs": false,
            "max_text_len": 7,
            "collect_nodes": true,
            "normalizeWhitespace": true,
            "include_selectors": ["p"],
            "base_url": "http://h/base/"
        });
        let o = options_from_params(&p, Some("http://default/".into()));
        assert!(!o.include_text);
        assert!(!o.include_attrs);
        assert!(o.include_links);
        assert_eq!(o.max_text_len, Some(7));
        assert!(o.collect_nodes);
        assert!(o.normalize_whitespace);
        assert_eq!(o.include_selectors, vec!["p".to_string()]);
        assert_eq!(o.base_url.as_deref(), Some("http://h/base/"));
        // default base falls through when the param is absent
        let o2 = options_from_params(&json!({}), Some("http://default/".into()));
        assert_eq!(o2.base_url.as_deref(), Some("http://default/"));
    }

    #[test]
    fn w431a_load_document_eval_shape() {
        let p = PendingDoc {
            html: "<p>a\"b</p>".into(),
            url: "http://h/".into(),
            last_modified: None,
            content_type: "text/html".into(),
            referrer_policy: String::new(),
            csp: String::new(),
            link_header: String::new(),
        };
        let s = load_document_eval(&p);
        assert!(s.contains("__kyvelix_load_document("));
        assert!(s.contains(r#""<p>a\"b</p>""#));
        assert!(s.contains(", true, "));
        assert!(s.contains("null"));
        let t = materialize_tail_eval("text/html");
        assert!(t.contains("readyState"));
        assert!(t.contains("_contentType"));
    }

    /// The shared builder must reproduce the pre-W431A inline `load_code`
    /// format byte-for-byte (that is what keeps the eager path and the
    /// deferred materialization identical).
    #[test]
    fn w431a_load_document_eval_matches_legacy_format() {
        let html = "<html><body><p>q\"uote</p></body></html>";
        let url = "http://h/p?a=1";
        let last_modified: Option<String> = Some("Wed, 21 Oct 2015 07:28:00 GMT".into());
        let content_type = "text/html; charset=utf-8";
        let referrer_policy = "strict-origin-when-cross-origin";
        let csp = "default-src 'self'";
        let link_header = "</a.css>; rel=preload";
        let legacy = format!(
            "try {{ (globalThis[Symbol.for('kyvelix.internal')]||(globalThis[Symbol.for('kyvelix.internal')]=Object.create(null))).__kyvelix_load_document ? (globalThis[Symbol.for('kyvelix.internal')]||(globalThis[Symbol.for('kyvelix.internal')]=Object.create(null))).__kyvelix_load_document({}, {}, {}, true, {}, {}, {}, {}) : '[]' }} catch (e) {{ console.error('load_document error:', e); throw e; }}",
            serde_json::to_string(html).unwrap_or_default(),
            serde_json::to_string(url).unwrap_or_default(),
            serde_json::to_string(&last_modified).unwrap_or_else(|_| "null".to_string()),
            serde_json::to_string(content_type).unwrap_or_else(|_| "\"text/html\"".to_string()),
            serde_json::to_string(referrer_policy).unwrap_or_else(|_| "\"\"".to_string()),
            serde_json::to_string(csp).unwrap_or_else(|_| "\"\"".to_string()),
            serde_json::to_string(link_header).unwrap_or_else(|_| "\"\"".to_string())
        );
        let shared = load_document_eval_args(
            html,
            url,
            &last_modified,
            content_type,
            referrer_policy,
            csp,
            link_header,
        );
        assert_eq!(shared, legacy);
        // `None` last-modified serializes as JS `null` in both forms.
        let none_legacy = format!(
            "try {{ x({}, {}, {}, true, {}, {}, {}, {}) : '[]' }}",
            serde_json::to_string(html).unwrap(),
            serde_json::to_string(url).unwrap(),
            serde_json::to_string(&Option::<String>::None).unwrap_or_else(|_| "null".to_string()),
            serde_json::to_string(content_type).unwrap(),
            serde_json::to_string(referrer_policy).unwrap(),
            serde_json::to_string(csp).unwrap(),
            serde_json::to_string(link_header).unwrap()
        );
        assert!(none_legacy.contains("null"));
        let p = PendingDoc {
            html: html.into(),
            url: url.into(),
            last_modified: None,
            content_type: content_type.into(),
            referrer_policy: referrer_policy.into(),
            csp: csp.into(),
            link_header: link_header.into(),
        };
        assert_eq!(load_document_eval(&p), load_document_eval_args(html, url, &None, content_type, referrer_policy, csp, link_header));
    }

    #[test]
    fn w431a_extract_html_json_parses_once() {
        let html = "<html><head><title>X</title></head><body><p>hello</p><a href=/z>z</a></body></html>";
        let j = extract_html_json(html, &json!({ "base_url": "http://h/" })).expect("ok");
        assert_eq!(j["title"], json!("X"));
        assert_eq!(j["links"][0]["resolved"], json!("http://h/z"));
        assert_eq!(j["has_scripts"], json!(false));
        let j = extract_html_json("<script>1</script>", &json!({})).expect("ok");
        assert_eq!(j["has_scripts"], json!(true));
    }

    // ---- KYVELIX-WKA27: tier-0 text-first gate ----

    fn sig(text_len: usize, html_len: usize) -> Tier0Signals {
        Tier0Signals {
            text_len,
            html_len,
            nodes: 100,
            elements: 50,
            links: 5,
            script_count: 3,
            payload_hint: false,
            title_len: 10,
        }
    }

    #[test]
    fn wka27_script_count_and_payload_hint() {
        assert_eq!(script_count("<p>no</p>"), 0);
        assert_eq!(script_count("<script></script><SCRIPT src=a></SCRIPT>"), 2);
        assert!(!payload_hint("<p>hello</p>"));
        assert!(payload_hint("<script id=\"__NEXT_DATA__\" type=\"application/json\">{}</script>"));
        assert!(payload_hint("<script type=\"APPLICATION/LD+JSON\">{}</script>"));
    }

    /// KYVELIX-WKA53: JSON-LD is SEO metadata, not page content. It stays a
    /// generic [`payload_hint`] (so it can still be *served* as `json`), but it
    /// must never be the *framework* proof of sufficiency — sephora.com was
    /// skipped on 2,208 ch of schema.org and answered 326 ch of a
    /// client-rendered page.
    #[test]
    fn wka53_jsonld_is_not_a_framework_payload() {
        let ld = "<script type=\"application/ld+json\">{\"@type\":\"WebSite\"}</script>";
        assert!(!framework_payload_hint(ld), "JSON-LD must not prove sufficiency");
        assert!(payload_hint(ld), "JSON-LD must still be servable as `json`");
        assert!(!framework_payload_hint("<p>hello</p>"));
        // The genuine SSR/hydration stores still count.
        assert!(framework_payload_hint(
            "<script id=\"__NEXT_DATA__\" type=\"application/json\">{}</script>"
        ));
        assert!(framework_payload_hint("<script>self.__next_f.push([1,\"x\"])</script>"));
        assert!(framework_payload_hint("<script>window.__NUXT__={}</script>"));
        assert!(framework_payload_hint("<script>window.__INITIAL_STATE__={}</script>"));
        // ...and the gate can therefore never be upgraded by JSON-LD alone:
        // `framework_payload_hint` is what decides whether the payload is
        // scanned at all, so a JSON-LD-only page reaches the gate with
        // `payload_chars == 0`.
        let mut s = sig(300, 40_000);
        s.payload_hint = true;
        assert_eq!(
            tier0_gate_with_payload(&s, "visible text", 600, 200, 0.015, 300),
            GateVerdict::SufficientPayload,
            "the payload path itself is unchanged"
        );
        assert_ne!(
            tier0_gate_with_payload(&s, "visible text", 0, 200, 0.015, 300),
            GateVerdict::SufficientPayload,
            "JSON-LD alone must not satisfy the gate"
        );
    }

    /// KYVELIX-WKA126: the escalation stop is CONTENT-counted and the stop
    /// reason is total, so no record can ever be reason-less (WKA121 measured
    /// 0/90 records with a stop field on the pin).
    #[test]
    fn wka126_stop_knobs_and_reason_contract() {
        let saved: Vec<(String, Option<String>)> = [
            PLATEAU_IDLE_PROBES_ENV,
            PLATEAU_PROBE_MAX_CHARS_ENV,
            QUIESCE_ENV,
            QUIESCE_BUDGET_MS_ENV,
            QUIESCE_IDLE_ROUNDS_ENV,
            QUIESCE_MAX_ROUNDS_ENV,
            QUIESCE_PUMP_MS_ENV,
        ]
        .iter()
        .map(|k| (k.to_string(), std::env::var(k).ok()))
        .collect();
        for k in [
            PLATEAU_IDLE_PROBES_ENV,
            PLATEAU_PROBE_MAX_CHARS_ENV,
            QUIESCE_ENV,
            QUIESCE_BUDGET_MS_ENV,
            QUIESCE_IDLE_ROUNDS_ENV,
            QUIESCE_MAX_ROUNDS_ENV,
            QUIESCE_PUMP_MS_ENV,
        ] {
            std::env::remove_var(k);
        }
        // Defaults: 2 consecutive no-growth probes, drain ON, 6 s ceiling.
        assert_eq!(plateau_idle_probes(), DEFAULT_PLATEAU_IDLE_PROBES);
        assert_eq!(
            DEFAULT_PLATEAU_IDLE_PROBES, 2,
            "D1's stop is a PROBE COUNT (2 no-growth script probes)"
        );
        assert_eq!(plateau_probe_max_chars(), DEFAULT_PLATEAU_PROBE_MAX_CHARS);
        std::env::set_var(PLATEAU_IDLE_PROBES_ENV, "2");
        assert_eq!(plateau_idle_probes(), 2, "opt-in stop is a PROBE COUNT");
        assert!(quiesce_enabled());
        assert_eq!(quiesce_budget_ms(), DEFAULT_QUIESCE_BUDGET_MS);
        assert_eq!(quiesce_idle_rounds(), DEFAULT_QUIESCE_IDLE_ROUNDS);
        assert_eq!(quiesce_max_rounds(), DEFAULT_QUIESCE_MAX_ROUNDS);
        assert_eq!(quiesce_pump_ms(), DEFAULT_QUIESCE_PUMP_MS);
        assert!(quiesce_pump_ms() <= 1_000, "a drain round must stay cheap");
        assert_eq!(quiesce_max_frames(), DEFAULT_QUIESCE_MAX_FRAMES);
        // `0` disables the in-script stop (every script runs); the drain's
        // own switches stay independent.
        std::env::set_var(PLATEAU_IDLE_PROBES_ENV, "0");
        assert_eq!(plateau_idle_probes(), 0);
        std::env::set_var(QUIESCE_ENV, "0");
        assert!(!quiesce_enabled());
        std::env::set_var(QUIESCE_ENV, "1");
        assert!(quiesce_enabled());
        std::env::set_var(QUIESCE_BUDGET_MS_ENV, "0");
        assert_eq!(quiesce_budget_ms(), 0, "0 = drain disabled");
        // A hand-written 0 must never create a busy loop: idle rounds floor at 1.
        std::env::set_var(QUIESCE_IDLE_ROUNDS_ENV, "0");
        assert_eq!(quiesce_idle_rounds(), 1);
        std::env::set_var(QUIESCE_MAX_ROUNDS_ENV, "0");
        assert_eq!(quiesce_max_rounds(), 1);

        // The record ALWAYS carries a reason: the default (nothing ran yet) and
        // every published shape are non-empty strings.
        let s = sig(20, 1000);
        let st = TextFirstStats::from_signals("http://x/", &s, GateVerdict::ThinChars);
        assert!(!st.stop_reason.is_empty());
        let j = st.to_json();
        assert!(j["stop_reason"].as_str().map(|s| !s.is_empty()).unwrap_or(false));
        assert_eq!(j["partial"], json!(false));
        assert_eq!(j["live_chars"], json!(0));

        for (k, v) in saved {
            match v {
                Some(v) => std::env::set_var(k, v),
                None => std::env::remove_var(k),
            }
        }
    }

    /// KYVELIX-WKA163: the visibility pass's skip reason must be in the stats
    /// JSON whether or not it fired — a record with no skip carries `skip:null`,
    /// never a missing key, so an operator (and a consumer) can tell "no skip"
    /// from "this build does not report skips".
    #[test]
    fn wka163_vis_skip_is_serialised_and_null_when_absent() {
        let s = sig(20, 1000);
        let st = TextFirstStats::from_signals("http://x/", &s, GateVerdict::Interstitial);
        assert_eq!(st.skip, None);
        let j = st.to_json();
        assert!(j.get("skip").is_some(), "`skip` must never be omitted: {j}");
        assert!(j["skip"].is_null(), "no skip ⇒ null: {j}");

        let mut fired = st.clone();
        fired.skip = Some("tier0-escalate");
        let j = fired.to_json();
        assert_eq!(j["skip"], json!("tier0-escalate"));
        assert_eq!(j["reason"], json!("block-shape"), "verdict is unchanged");
    }

    /// The gate must accept a real text page and refuse every shell shape.
    /// Env is read live, so the thresholds are exercised explicitly.
    #[test]
    fn wka27_gate_accepts_text_refuses_shells() {
        let saved: Vec<(String, Option<String>)> = [
            TEXTFIRST_ENV,
            TIER0_MIN_CHARS_ENV,
            TIER0_MIN_RATIO_ENV,
            PLATEAU_MS_ENV,
        ]
        .iter()
        .map(|k| (k.to_string(), std::env::var(k).ok()))
        .collect();
        std::env::remove_var(TIER0_MIN_CHARS_ENV);
        std::env::remove_var(TIER0_MIN_RATIO_ENV);
        assert_eq!(tier0_min_chars(), DEFAULT_TIER0_MIN_CHARS);
        assert!((tier0_min_ratio() - DEFAULT_TIER0_MIN_RATIO).abs() < 1e-9);
        assert_eq!(plateau_ms(), DEFAULT_PLATEAU_MS);
        assert!(textfirst_enabled());
        std::env::set_var(TEXTFIRST_ENV, "0");
        assert!(!textfirst_enabled());
        std::env::set_var(TEXTFIRST_ENV, "1");
        assert!(textfirst_enabled());

        // The gate itself is pure: exercise it with the default thresholds.
        const MC: usize = DEFAULT_TIER0_MIN_CHARS;
        const MR: f64 = DEFAULT_TIER0_MIN_RATIO;
        // A real page: 5 KB text on a 30 KB document.
        assert_eq!(
            tier0_gate_with(&sig(5000, 30_000), "real article", MC, MR),
            GateVerdict::Sufficient
        );
        // Empty / thin / low-ratio shells escalate.
        assert_eq!(tier0_gate_with(&sig(0, 30_000), "", MC, MR), GateVerdict::Empty);
        assert_eq!(
            tier0_gate_with(&sig(120, 30_000), "short", MC, MR),
            GateVerdict::ThinChars
        );
        assert_eq!(
            tier0_gate_with(&sig(400, 1_000_000), "thin in a huge document", MC, MR),
            GateVerdict::ThinRatio
        );
        // Payload shell: enough text for MIN_CHARS and a normal text/HTML
        // ratio, but a hydration payload means the content is elsewhere
        // (youtube / app shells).
        let mut p = sig(800, 8_000);
        p.payload_hint = true;
        assert_eq!(tier0_gate_with(&p, "payload", MC, MR), GateVerdict::PayloadShell);
        // Block shape: tiny, script-free, gate phrase.
        let mut b = sig(300, 4_000);
        b.script_count = 0;
        assert_eq!(
            tier0_gate_with(&b, "Access Denied - please verify you are human", MC, MR),
            GateVerdict::Interstitial
        );
        // The same phrase on a real (long, scripted) page is ordinary text.
        let mut longb = sig(300, 3_000);
        longb.script_count = 12;
        assert_eq!(tier0_gate_with(&longb, "access denied", MC, MR), GateVerdict::Sufficient);
        // An explicit floor is honoured.
        assert_eq!(
            tier0_gate_with(&sig(5000, 30_000), "x", 6000, DEFAULT_TIER0_MIN_RATIO),
            GateVerdict::ThinChars
        );

        // Env parsing (invalid values fall back to the defaults).
        std::env::set_var(TIER0_MIN_CHARS_ENV, "bogus");
        assert_eq!(tier0_min_chars(), DEFAULT_TIER0_MIN_CHARS);
        std::env::set_var(TIER0_MIN_RATIO_ENV, "-1");
        assert!((tier0_min_ratio() - DEFAULT_TIER0_MIN_RATIO).abs() < 1e-9);

        for (k, v) in saved {
            match v {
                Some(val) => std::env::set_var(&k, val),
                None => std::env::remove_var(&k),
            }
        }
    }

    /// The gate reads a real extraction: a text page passes, a script-only
    /// shell does not.
    #[test]
    fn wka27_signals_from_real_extraction() {
        let long_text = "word ".repeat(400);
        let html = format!(
            "<html><head><title>t</title></head><body><p>{long_text}</p><script>void 0;</script></body></html>"
        );
        let doc = dom::parse_html(&html);
        let opts = dom::NativeExtractOptions::default();
        let e = dom::extract_document_compact(&doc, &opts).expect("compact");
        let s = signals_from_extraction(&e, &html);
        assert!(s.text_len >= 1900, "text_len={}", s.text_len);
        assert_eq!(s.script_count, 1);
        assert!(!s.payload_hint);
        assert_eq!(
            tier0_gate_with(
                &s,
                &e.text,
                DEFAULT_TIER0_MIN_CHARS,
                DEFAULT_TIER0_MIN_RATIO
            ),
            GateVerdict::Sufficient
        );

        // A JS app shell: no visible text, scripts everywhere.
        let shell = "<html><body><div id=root></div><script src=a.js></script></body></html>";
        let doc = dom::parse_html(shell);
        let e = dom::extract_document_compact(&doc, &opts).expect("compact");
        let s = signals_from_extraction(&e, shell);
        assert_eq!(
            tier0_gate_with(
                &s,
                &e.text,
                DEFAULT_TIER0_MIN_CHARS,
                DEFAULT_TIER0_MIN_RATIO
            ),
            GateVerdict::Empty
        );
    }

    #[test]
    fn wka27_stats_json_shape() {
        let st = TextFirstStats::from_signals(
            "http://h/",
            &sig(5000, 30_000),
            GateVerdict::Sufficient,
        );
        let j = st.to_json();
        assert_eq!(j["tier0_chars"], json!(5000));
        assert_eq!(j["sufficient"], json!(true));
        assert_eq!(j["skipped"], json!(false));
        assert_eq!(j["reason"], json!("sufficient"));
        assert_eq!(j["min_chars"], json!(DEFAULT_TIER0_MIN_CHARS));
    }

    /// KYVELIX-WKA35: a thin-ratio framework page becomes sufficient when its
    /// hydration payload carries real content; every other shape is unchanged.
    #[test]
    fn wka35_payload_sufficiency_gate() {
        const MC: usize = DEFAULT_TIER0_MIN_CHARS;
        const MR: f64 = DEFAULT_TIER0_MIN_RATIO;
        const PF: usize = DEFAULT_TIER0_PAYLOAD_MIN_CHARS;

        // vercel-like: 2251 visible chars on a 622 KB document (ratio 0.0036).
        let mut s = sig(2251, 622_145);
        s.payload_hint = true;
        // Without a payload it is a thin-ratio refusal (today's behaviour).
        assert_eq!(tier0_gate_with(&s, "x", MC, MR), GateVerdict::ThinRatio);
        // A substantial framework payload upgrades it.
        assert_eq!(
            tier0_gate_with_payload(&s, "x", 3000, MC, MR, PF),
            GateVerdict::SufficientPayload
        );
        assert!(GateVerdict::SufficientPayload.sufficient());
        assert_eq!(GateVerdict::SufficientPayload.reason(), "sufficient:payload");
        // A payload below the floor does NOT justify a skip.
        assert_eq!(
            tier0_gate_with_payload(&s, "x", 50, MC, MR, PF),
            GateVerdict::ThinRatio
        );
        // No payload hint ⇒ unchanged even with a huge payload count.
        let mut np = sig(2251, 622_145);
        np.payload_hint = false;
        assert_eq!(
            tier0_gate_with_payload(&np, "x", 3000, MC, MR, PF),
            GateVerdict::ThinRatio
        );
        // A pure shell (visible < 200) never flips, even with a huge payload.
        let mut shell = sig(120, 900_000);
        shell.payload_hint = true;
        assert_eq!(
            tier0_gate_with_payload(&shell, "shell", 9000, MC, MR, PF),
            GateVerdict::ThinChars
        );
        // An already-sufficient page is untouched.
        assert_eq!(
            tier0_gate_with_payload(&sig(5000, 30_000), "x", 0, MC, MR, PF),
            GateVerdict::Sufficient
        );
        // An interstitial is never upgraded.
        let mut b = sig(300, 4_000);
        b.script_count = 0;
        b.payload_hint = true;
        assert_eq!(
            tier0_gate_with_payload(&b, "Access Denied - please verify you are human", 9000, MC, MR, PF),
            GateVerdict::Interstitial
        );
    }

    #[test]
    fn wka35_stats_payload_fields() {
        let st = TextFirstStats::from_signals(
            "http://h/",
            &sig(2251, 622_145),
            GateVerdict::SufficientPayload,
        );
        assert!(st.payload_driven);
        let j = st.to_json();
        assert_eq!(j["payload_driven"], json!(true));
        assert_eq!(j["reason"], json!("sufficient:payload"));
        assert_eq!(j["payload_text_chars"], json!(0));
        // The default verdict carries the new fields without changing shape.
        let st2 = TextFirstStats::from_signals("http://h/", &sig(5000, 30_000), GateVerdict::Sufficient);
        assert!(!st2.payload_driven);
        assert_eq!(st2.to_json()["payload_text_chars"], json!(0));
    }

    // ---- WKA32: same-origin iframe text ---------------------------------

    #[test]
    fn wka32_same_origin_matrix() {
        assert!(same_origin("https://a.example/x", "https://a.example/y"));
        assert!(same_origin("https://a.example/x", "https://A.EXAMPLE:443/y"));
        assert!(same_origin("http://a.example/", "http://a.example:80/"));
        // scheme / host / port differences are all cross-origin
        assert!(!same_origin("https://a.example/", "http://a.example/"));
        assert!(!same_origin("https://a.example/", "https://b.example/"));
        assert!(!same_origin("https://a.example/", "https://a.example:8443/"));
        assert!(!same_origin("https://a.example/", "https://sub.a.example/"));
        // non-http schemes and junk never compare equal
        assert!(!same_origin("https://a.example/", "about:blank"));
        assert!(!same_origin("https://a.example/", "data:text/html,hi"));
        assert!(!same_origin("", ""));
        assert!(!same_origin("not a url", "https://a.example/"));
    }

    #[test]
    fn wka32_data_url_decodes_percent_escapes() {
        let h = data_html("data:text/html,%3Cp%3EHi%20there%3C%2Fp%3E").expect("decoded");
        assert_eq!(h, "<p>Hi there</p>");
        // charset parameter in the mediatype is still text/html
        assert!(data_html("data:text/html;charset=utf-8,<p>x</p>").is_some());
        // anything else is refused, never guessed
        assert!(data_html("data:image/png,abc").is_none());
        assert!(data_html("data:text/html;base64,PGI+eDwvYj4=").is_none());
        assert!(data_html("https://a.example/").is_none());
        assert!(data_html("data:text/html").is_none());
    }

    #[test]
    fn wka32_frame_extract_respects_visibility() {
        let (text, has_scripts) = extract_frame_text(
            "<html><body><div style=\"display:none\">HIDDEN</div><p>Frame text</p>\
             <script>x()</script></body></html>",
            "https://a.example/frame.html",
        );
        assert!(text.contains("Frame text"), "got {text:?}");
        assert!(!text.contains("HIDDEN"), "hidden inline subtree leaked: {text:?}");
        assert!(has_scripts);
    }

    #[test]
    fn wka32_merge_appends_only_included_frames() {
        let mut parent = String::from("main");
        let frames = vec![
            IframeText {
                src: "/a".into(),
                resolved: "https://a.example/a".into(),
                kind: "http",
                same_origin: true,
                fetched: true,
                status: 200,
                chars: 4,
                fetch_ms: 1.0,
                skipped: None,
                text: "aaaa".into(),
            },
            IframeText {
                src: "https://x.example/".into(),
                resolved: "https://x.example/".into(),
                kind: "http",
                same_origin: false,
                fetched: false,
                status: 0,
                chars: 0,
                fetch_ms: 0.0,
                skipped: Some("cross-origin"),
                text: String::new(),
            },
        ];
        assert_eq!(merge_iframe_text(&mut parent, &frames), 4);
        assert_eq!(parent, "main\naaaa");
        // an empty parent gets no leading separator
        let mut empty = String::new();
        assert_eq!(merge_iframe_text(&mut empty, &frames), 4);
        assert_eq!(empty, "aaaa");
    }

    #[test]
    fn wka32_iframe_summary_counts() {
        let frames = vec![
            IframeText {
                chars: 10,
                text: "0123456789".into(),
                same_origin: true,
                fetched: true,
                kind: "srcdoc",
                fetch_ms: 0.5,
                ..Default::default()
            },
            IframeText {
                same_origin: false,
                skipped: Some("cross-origin"),
                ..Default::default()
            },
        ];
        let j = iframe_summary(&frames);
        assert_eq!(j["frames"], json!(2));
        assert_eq!(j["same_origin"], json!(1));
        assert_eq!(j["included"], json!(1));
        assert_eq!(j["chars"], json!(10));
        assert_eq!(j["items"][1]["skipped"], json!("cross-origin"));
        assert_eq!(j["items"][0]["sample"], json!("0123456789"));
    }

    #[test]
    fn wka32_lazy_reveal_is_off_by_default_and_scroll_is_pure() {
        // default OFF is a hard product rule: the reveal pays the whole JS path.
        assert!(!lazy_reveal_enabled());
        assert_eq!(lazy_steps(), DEFAULT_LAZY_STEPS);
        assert!(lazy_max_ms() >= DEFAULT_LAZY_STEP_WAIT_MS);
        let js = lazy_scroll_eval(3);
        assert!(js.contains("scrollTo"));
        assert!(js.contains("innerHeight"));
        assert!(js.contains("*3"));
        assert!(js.contains("kyDeepFrameState"));
        // no network surface: the step script must never reference fetch/XHR
        assert!(!js.contains("fetch("));
        assert!(!js.contains("XMLHttpRequest"));
    }

    #[test]
    fn wka32_iframe_specs_reads_src_and_srcdoc() {
        let doc = dom::parse_html(
            "<html><body><iframe src=\"/a.html\"></iframe>\
             <iframe srcdoc=\"&lt;p&gt;x&lt;/p&gt;\"></iframe>\
             <iframe></iframe><div>no</div></body></html>",
        );
        let s = iframe_specs(&doc);
        assert_eq!(s.len(), 3, "one spec per <iframe>, got {s:?}");
        assert_eq!(s[0].0, "/a.html");
        assert!(s[0].1.is_none());
        assert!(s[1].1.is_some(), "srcdoc must be read: {s:?}");
        assert_eq!(s[2].0, "");
        assert!(s[2].1.is_none());
    }

    #[test]
    fn wka32_lazy_stats_json_shape() {
        let st = LazyRevealStats {
            enabled: true,
            ran: true,
            materialized: true,
            steps: 4,
            extra_ms: 1234.567,
            chars_before: 100,
            chars_after: 400,
            stop: String::new(),
        };
        let j = st.to_json();
        assert_eq!(j["gain_chars"], json!(300));
        assert_eq!(j["extra_ms"], json!(1234.57));
        assert_eq!(j["steps"], json!(4));
    }

    // ---- KYVELIX-WKA36: tier-0 CSS visibility ----

    #[test]
    fn wka36_sheet_refs_are_same_org_screen_and_ordered() {
        let html = r##"<html><head>
            <link rel="stylesheet" href="/a.css">
            <style>.x{display:none}</style>
            <link rel="alternate stylesheet" href="/alt.css">
            <link rel="stylesheet" media="print" href="/print.css">
            <link rel="stylesheet" href="https://cdn.example.net/x.css">
            <link rel="stylesheet" media="screen" href="/a.css">
            <link rel="stylesheet" href="b.css">
        </head><body><p>hi</p></body></html>"##;
        let doc = dom::parse_html(html);
        let (refs, screen_links, foreign) = vis_sheet_refs(&doc, "https://www.example.com/page");
        // `/a.css` (deduped), the alternate/print/cross-origin links are not
        // screen sheets, `b.css` is: two same-org + one foreign, counted per
        // distinct sheet (WKA163 — the duplicate `/a.css` is one sheet).
        assert_eq!(screen_links, 3, "distinct a.css/b.css + foreign cdn");
        assert_eq!(foreign, vec!["cdn.example.net".to_string()], "audit: foreign host recorded");
        let got: Vec<String> = refs
            .iter()
            .map(|r| match r {
                VisSheetRef::Inline(t) => format!("inline:{t}"),
                VisSheetRef::External(u) => u.clone(),
            })
            .collect();
        assert_eq!(
            got,
            vec![
                "https://www.example.com/a.css".to_string(),
                "inline:.x{display:none}".to_string(),
                "https://www.example.com/b.css".to_string(),
            ],
            "cross-origin/alternate/print dropped, duplicate deduped, order kept"
        );
    }

    // ---- KYVELIX-WKA163: same-org sheet classification ----

    /// The operator's own asset CDN is readable; another operator's is not.
    ///
    /// This is the github shape measured in WKA161/WKA162: 38 screen
    /// `<link>`s (31 distinct sheets), every one on `github.githubassets.com`.
    #[test]
    fn wka163_sheet_org_accepts_same_org_cdn_and_refuses_foreign() {
        // document registrable domain ↔ asset CDN, from the WKA119 table.
        for (doc, asset, ok) in [
            ("https://github.com/", "https://github.githubassets.com/a.css", true),
            ("https://www.bbc.com/news", "https://static.bbci.co.uk/a.css", true),
            ("https://www.google.com/", "https://www.gstatic.com/a.css", true),
            ("https://www.aliexpress.com/", "https://ae01.alicdn.com/a.css", true),
            ("https://github.com/", "https://github.com/a.css", true),
            ("https://github.com/", "https://cdn.jsdelivr.net/a.css", false),
            ("https://www.example.com/", "https://cdn.example.net/a.css", false),
            // Same-org is *not* "any subdomain of anything": a foreign CDN
            // that merely shares a label is still a third party.
            ("https://github.com/", "https://githubassets.com.evil.test/a.css", false),
        ] {
            assert_eq!(
                vis_same_org(doc, asset),
                ok,
                "vis_same_org({doc}, {asset}) should be {ok}"
            );
        }
        // A malformed base never widens the policy to "every host": it falls
        // back to exact same-origin, which cannot parse either ⇒ refuse.
        assert!(!vis_same_org("not a url", "https://github.githubassets.com/a.css"));
        assert!(!vis_same_org("not a url", "not a url"));
        // Mixed content: an https document never fetches an http sheet (Chrome
        // does not apply it either), even from the operator's own CDN.
        assert!(!vis_same_org("https://github.com/", "http://github.githubassets.com/a.css"));
        assert!(vis_same_org("http://github.com/", "http://github.githubassets.com/a.css"));
    }

    /// The 38-link / 31-sheet github census: duplicates are one cascade entry,
    /// so a complete same-org cascade is expressible as
    /// `refs.external == screen_sheets`.
    #[test]
    fn wka163_duplicate_links_are_one_distinct_sheet() {
        let html = r##"<html><head>
            <link rel="stylesheet" href="/theme.css">
            <link rel="stylesheet" href="/theme.css">
            <link rel="stylesheet" href="/theme.css">
            <link rel="stylesheet" href="https://cdn.other.test/x.css">
            <link rel="stylesheet" href="https://cdn.other.test/x.css">
        </head><body><p>hi</p></body></html>"##;
        let doc = dom::parse_html(html);
        let (refs, screen_sheets, foreign) = vis_sheet_refs(&doc, "https://www.example.com/page");
        let ext: Vec<String> = refs
            .iter()
            .filter_map(|r| match r {
                VisSheetRef::External(u) => Some(u.clone()),
                VisSheetRef::Inline(_) => None,
            })
            .collect();
        assert_eq!(ext, vec!["https://www.example.com/theme.css".to_string()]);
        assert_eq!(screen_sheets, 2, "one same-org + one foreign distinct sheet");
        assert_eq!(foreign, vec!["cdn.other.test".to_string()]);
    }

    #[test]
    fn wka36_plan_prunes_hidden_text_and_restores_pristine_arena() {
        let html = r##"<html><head><style>.menu{display:none} .vh{visibility:hidden}</style></head>
            <body><p>keep me</p><div class="menu">MENU SECRET</div>
            <span class="vh">VIS SECRET</span></body></html>"##;
        let mut doc = dom::parse_html(html);
        let opts = vis_scan_options(Some("https://example.com/"));
        let sheets = vec![".menu{display:none} .vh{visibility:hidden}".to_string()];
        let applied = apply_vis_plan(&mut doc, &sheets, &opts);
        assert!(applied.applied);
        assert_eq!(applied.pruned(), 1);
        assert_eq!(applied.plan.visibility_hidden_count(), 1);
        let ext = dom::extract_document_compact(&doc, &dom::NativeExtractOptions::default())
            .expect("extract");
        assert!(ext.text.contains("keep me"), "{}", ext.text);
        assert!(!ext.text.contains("MENU SECRET"), "{}", ext.text);
        assert!(!ext.text.contains("VIS SECRET"), "{}", ext.text);
        // Restore: byte-identical arena (no synthetic style attribute left).
        applied.restore(&mut doc);
        let menu = doc.query_selector(".menu").unwrap().unwrap();
        assert!(doc.node(menu).unwrap().data.as_element().unwrap().get_attr("style").is_none());
        let after = dom::extract_document_compact(&doc, &dom::NativeExtractOptions::default())
            .expect("extract");
        assert!(after.text.contains("MENU SECRET"), "{}", after.text);
        assert!(after.text.contains("VIS SECRET"), "{}", after.text);
    }

    #[test]
    fn wka36_fast_path_mutates_nothing_without_hiding_rules() {
        let mut doc = dom::parse_html(
            "<html><head><style>.a{color:red}</style></head><body><p>text</p></body></html>",
        );
        let opts = vis_scan_options(Some("https://example.com/"));
        let applied = apply_vis_plan(&mut doc, &[".a{color:red}".to_string()], &opts);
        assert!(!applied.applied, "no hiding declaration => no mutation");
        assert!(applied.plan.fast_path);
        assert!(applied.plan.is_empty());
    }

    #[test]
    fn wka36_close_details_is_doms_job_not_the_plan() {
        // The UA rule (closed <details>) is already resolved by dom; the plan
        // only adds the stylesheet half and must not double-apply it.
        let mut doc = dom::parse_html(
            "<html><body><details><summary>sum</summary><p>HIDDEN BODY</p></details>\
             <p>visible</p></body></html>",
        );
        let opts = vis_scan_options(Some("https://example.com/"));
        let applied = apply_vis_plan(&mut doc, &[".nothing{display:none}".to_string()], &opts);
        assert!(!applied.applied);
        let ext = dom::extract_document_compact(&doc, &dom::NativeExtractOptions::default())
            .expect("extract");
        assert!(ext.text.contains("visible"), "{}", ext.text);
        assert!(!ext.text.contains("HIDDEN BODY"), "{}", ext.text);
    }
}

// ===========================================================================
// KYVELIX-WKA77 — CLICK-GATED CONTENT: bounded reveal pass (OPT-IN)
// ===========================================================================
//
// WKA32 measured the scroll half of the recall gap and closed it as a
// non-issue (0 chars on 18/18 real pages). The text that IS still missing sits
// behind a *click*: "Load more reviews", "Show all specs", "Read more",
// a gov.uk/IRS accordion toggle. No amount of scrolling or tier-0 parsing
// reaches it, because the nodes do not exist until the page's own handler runs.
//
// `KYVELIX_REVEAL_CLICKS=1` opts into a bounded pass on the FIRST
// `Kyvelix.extract` of a document: materialize the deferred shim (this is what
// runs the page's scripts), then repeatedly pick the FIRST not-yet-clicked
// candidate in document order, click it (`el.click()`, which the prelude
// dispatches as a real bubbling MouseEvent), pump the timer queue for
// `KYVELIX_REVEAL_CLICKS_WAIT_MS`, and re-walk the arena — at most
// `KYVELIX_REVEAL_CLICKS_MAX` clicks (default 5) inside a hard
// `KYVELIX_REVEAL_CLICKS_BUDGET_MS` wall clock (default 3000 ms).
//
// Candidate rules (conservative by construction — this pass clicks page
// controls, so a false positive is worse than a miss):
//   * tags: button, a, summary, [role=button]
//   * visible text ≤ 60 folded chars AND contains one of `REVEAL_CLICK_PHRASES`
//   * `<a>` only when it is a JS toggle (no href / `#…` / `javascript:`, or
//     aria-expanded, or data-toggle|data-target|data-bs-toggle, or role=button)
//     — never a link that would navigate away
//   * never when the text holds a `REVEAL_CLICK_DENY` word (subscribe, buy,
//     login, delete, send, apply, download, pay, …)
//   * never hidden / disabled / aria-hidden
//
// The pass is OFF by default and must stay that way: it costs the whole
// page-JS path plus up to `max × wait`, exactly what tier-0 exists to avoid.
// Its result is subject to the "never lose text" rule: the reply serves
// `max(revealed, frozen tier-0, pre-pass)`, so an opt-in reveal can add text
// but can never shrink what the default lane would have answered.

pub const REVEAL_CLICKS_ENV: &str = "KYVELIX_REVEAL_CLICKS";
pub const REVEAL_CLICKS_MAX_ENV: &str = "KYVELIX_REVEAL_CLICKS_MAX";
pub const REVEAL_CLICKS_BUDGET_MS_ENV: &str = "KYVELIX_REVEAL_CLICKS_BUDGET_MS";
pub const REVEAL_CLICKS_WAIT_MS_ENV: &str = "KYVELIX_REVEAL_CLICKS_WAIT_MS";
pub const DEFAULT_REVEAL_CLICKS_MAX: usize = 5;
pub const DEFAULT_REVEAL_CLICKS_BUDGET_MS: u64 = 3000;
pub const DEFAULT_REVEAL_CLICKS_WAIT_MS: u64 = 600;
/// Hard ceiling on clicks, whatever the env says — the pass is bounded by
/// construction, not by operator discipline.
pub const REVEAL_CLICKS_HARD_MAX: usize = 12;

/// Conservative expander phrases (lower-case, matched as substrings of the
/// folded visible text). Every entry is an affordance that expands content IN
/// PLACE; navigation affordances ("read the full article") are excluded by the
/// `<a>`-is-a-JS-toggle rule, not by this list.
pub const REVEAL_CLICK_PHRASES: &[&str] = &[
    "load more",
    "show more",
    "read more",
    "view more",
    "show all",
    "see all",
    "more reviews",
    "expand",
    "show details",
    "continue reading",
];

/// Words that make a candidate transactional/destructive or a navigation away
/// from the document. A match anywhere in the candidate's visible text
/// disqualifies it — "show more reviews" survives, "show more payment
/// options" does not.
pub const REVEAL_CLICK_DENY: &[&str] = &[
    "subscribe",
    "buy",
    "purchase",
    "checkout",
    "cart",
    "login",
    "log in",
    "sign in",
    "sign up",
    "register",
    "delete",
    "remove",
    "send",
    "apply",
    "download",
    "install",
    "order",
    "pay",
    "donate",
    "book",
    "reserve",
    "unsubscribe",
    "share",
    "print",
    "report",
    "upgrade",
];

pub fn reveal_clicks_enabled() -> bool {
    match std::env::var(REVEAL_CLICKS_ENV) {
        Ok(v) => !v.trim().is_empty() && !env_disabled(&v),
        Err(_) => false,
    }
}

pub fn reveal_clicks_max() -> usize {
    let raw = match std::env::var(REVEAL_CLICKS_MAX_ENV) {
        Ok(v) => v
            .trim()
            .parse::<usize>()
            .unwrap_or(DEFAULT_REVEAL_CLICKS_MAX),
        Err(_) => DEFAULT_REVEAL_CLICKS_MAX,
    };
    raw.clamp(1, REVEAL_CLICKS_HARD_MAX)
}

pub fn reveal_clicks_budget_ms() -> u64 {
    match std::env::var(REVEAL_CLICKS_BUDGET_MS_ENV) {
        Ok(v) => v
            .trim()
            .parse::<u64>()
            .unwrap_or(DEFAULT_REVEAL_CLICKS_BUDGET_MS),
        Err(_) => DEFAULT_REVEAL_CLICKS_BUDGET_MS,
    }
}

pub fn reveal_clicks_wait_ms() -> u64 {
    match std::env::var(REVEAL_CLICKS_WAIT_MS_ENV) {
        Ok(v) => v
            .trim()
            .parse::<u64>()
            .unwrap_or(DEFAULT_REVEAL_CLICKS_WAIT_MS),
        Err(_) => DEFAULT_REVEAL_CLICKS_WAIT_MS,
    }
}

/// The phrase a candidate's folded visible text matches, if any. Pure and
/// unit-tested: the engine's JS mirror uses the same two lists, so a phrase
/// added here must be added in `reveal_click_eval` (it is generated from these
/// constants, so that cannot drift).
pub fn reveal_phrase_match(text: &str) -> Option<&'static str> {
    let t = text.to_ascii_lowercase();
    REVEAL_CLICK_PHRASES
        .iter()
        .find(|p| t.contains(**p))
        .copied()
}

/// Would this candidate's visible text be disqualified?
pub fn reveal_click_denied(text: &str) -> bool {
    let t = text.to_ascii_lowercase();
    REVEAL_CLICK_DENY.iter().any(|d| t.contains(*d))
}

fn js_str_array(items: &[&str]) -> String {
    let mut out = String::from("[");
    for (i, s) in items.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push('"');
        out.push_str(s);
        out.push('"');
    }
    out.push(']');
    out
}

/// One click step: scan the document for candidate expanders in document
/// order, click the FIRST one not already clicked in this pass, and report
/// what happened. Per-document state lives on `globalThis.__kyW77` (the pass
/// runs inside one realm), keyed by `tag|text#nth-occurrence` so it survives
/// the wrapper churn that a re-render causes — an index would not.
///
/// Returns JSON: `{exhausted, found, clicked, nth, tag, text, phrase, key,
/// err, href}` on success, `{error}` if the scan itself threw.
pub fn reveal_click_eval() -> String {
    format!(
        "(function(){{try{{\
           var d=globalThis.document;if(!d)return JSON.stringify({{error:'no-document'}});\
           var W=globalThis.__kyW77||(globalThis.__kyW77={{done:{{}},n:0,log:[]}});\
           var PHRASES={phrases};var DENY={deny};\
           function fold(s){{return String(s==null?'':s).replace(/[\\s\\u00A0]+/g,' ').trim().toLowerCase();}}\
           var sels=['button','a','summary','[role=\\\"button\\\"]'];\
           var seen={{}},cands=[],scanned=0;\
           for(var i=0;i<sels.length;i++){{\
             var list=null;try{{list=d.querySelectorAll(sels[i]);}}catch(_e){{continue;}}\
             if(!list)continue;\
             var lim=list.length<240?list.length:240;\
             for(var j=0;j<lim;j++){{\
               var el=list[j];if(!el)continue;scanned++;\
               var tag=String(el.localName||'').toLowerCase();\
               var tt='';\
               try{{tt=String(el.getAttribute&&el.getAttribute('type')||'').toLowerCase();}}catch(_e){{}}\
               if(tt==='submit'||tt==='image'||tt==='reset')continue;\
               if(tag==='a'){{\
                 var href='';try{{href=String(el.getAttribute('href')||'');}}catch(_e){{}}\
                 var role='';try{{role=String(el.getAttribute('role')||'').toLowerCase();}}catch(_e){{}}\
                 var tgt='';try{{tgt=String(el.getAttribute('target')||'').toLowerCase();}}catch(_e){{}}\
                 if(tgt&&tgt!=='_self')continue;\
                 var tog=false;\
                 try{{tog=!!(href===''||href.charAt(0)==='#'||/^javascript:/i.test(href)||\
                   el.hasAttribute('aria-expanded')||el.hasAttribute('data-toggle')||\
                   el.hasAttribute('data-target')||el.hasAttribute('data-bs-toggle')||role==='button');}}catch(_e){{}}\
                 if(!tog)continue;\
               }}\
               if(el.disabled===true)continue;\
               var hid=false;try{{hid=!!(el.hasAttribute&&(el.hasAttribute('hidden')||\
                 String(el.getAttribute('aria-hidden')||'').toLowerCase()==='true'));}}catch(_e){{}}\
               if(hid)continue;\
               var stl='';try{{stl=String(el.getAttribute&&el.getAttribute('style')||'').toLowerCase();}}catch(_e){{}}\
               if(stl.indexOf('display:none')>=0||stl.indexOf('display: none')>=0)continue;\
               var t='';try{{t=fold(el.textContent||'');}}catch(_e){{continue;}}\
               if(!t||t.length>60)continue;\
               var ph=null;for(var k=0;k<PHRASES.length;k++){{if(t.indexOf(PHRASES[k])>=0){{ph=PHRASES[k];break;}}}}\
               if(!ph)continue;\
               var denied=false;for(var k2=0;k2<DENY.length;k2++){{if(t.indexOf(DENY[k2])>=0){{denied=true;break;}}}}\
               if(denied)continue;\
               var base=tag+'|'+t;var nth=(seen[base]||0);seen[base]=nth+1;\
               cands.push({{el:el,key:base+'#'+nth,tag:tag,text:t.slice(0,80),phrase:ph}});\
             }}\
           }}\
           var pick=null;\
           for(var m=0;m<cands.length;m++){{if(!W.done[cands[m].key]){{pick=cands[m];break;}}}}\
           if(!pick)return JSON.stringify({{exhausted:true,found:cands.length,clicked:W.n,scanned:scanned}});\
           W.done[pick.key]=1;W.n++;\
           var err=null;\
           try{{if(typeof pick.el.click==='function')pick.el.click();else err='no-click';}}\
           catch(e){{err=String(e&&e.message||e).slice(0,120);}}\
           var href='';try{{href=String(globalThis.location&&globalThis.location.href||'');}}catch(_e){{}}\
           W.log.push([pick.tag,pick.text,pick.phrase,err?1:0]);\
           return JSON.stringify({{exhausted:false,found:cands.length,scanned:scanned,clicked:W.n,nth:W.n,\
             key:pick.key,tag:pick.tag,text:pick.text,phrase:pick.phrase,err:err,href:href}});\
         }}catch(e){{return JSON.stringify({{error:String(e&&e.message||e).slice(0,180)}});}}}})()",
        phrases = js_str_array(REVEAL_CLICK_PHRASES),
        deny = js_str_array(REVEAL_CLICK_DENY)
    )
}

/// One click the pass performed, with the text the arena held right after it.
#[derive(Debug, Clone, Default)]
pub struct RevealClick {
    pub nth: usize,
    pub tag: String,
    pub text: String,
    pub phrase: String,
    pub chars: usize,
    pub errored: bool,
}

/// Per-navigation record of an executed click-reveal pass.
#[derive(Debug, Clone, Default)]
pub struct ClickRevealStats {
    pub enabled: bool,
    pub ran: bool,
    pub materialized: bool,
    pub found: usize,
    pub chars_before: usize,
    pub chars_after: usize,
    pub extra_ms: f64,
    pub clicks: Vec<RevealClick>,
    /// The best arena walk any point of the pass produced (kept out of
    /// `to_json`; used by the caller's "never lose text" rule so a click that
    /// wipes the page cannot discard an earlier, larger reveal).
    pub best_reply: Option<Value>,
    /// Why the pass stopped ("" when it exhausted the candidates).
    pub stop: String,
}

impl ClickRevealStats {
    pub fn clicked(&self) -> usize {
        self.clicks.len()
    }

    pub fn to_json(&self) -> Value {
        json!({
            "enabled": self.enabled,
            "ran": self.ran,
            "materialized": self.materialized,
            "found": self.found,
            "clicked": self.clicked(),
            "max_clicks": reveal_clicks_max(),
            "budget_ms": reveal_clicks_budget_ms(),
            "extra_ms": (self.extra_ms * 100.0).round() / 100.0,
            "chars_before": self.chars_before,
            "chars_after": self.chars_after,
            "gain_chars": self.chars_after.saturating_sub(self.chars_before),
            "clicks": self
                .clicks
                .iter()
                .map(|c| json!({
                    "nth": c.nth,
                    "tag": c.tag,
                    "text": c.text,
                    "phrase": c.phrase,
                    "chars": c.chars,
                    "errored": c.errored,
                }))
                .collect::<Vec<Value>>(),
            "stop": self.stop,
        })
    }
}

#[cfg(test)]
mod wka77_tests {
    use super::*;

    #[test]
    fn wka77_reveal_clicks_off_by_default() {
        // NOTE: the crate test suite runs with `--test-threads=1`; no other
        // test reads this variable.
        let saved = std::env::var_os(REVEAL_CLICKS_ENV);
        std::env::remove_var(REVEAL_CLICKS_ENV);
        assert!(!reveal_clicks_enabled());
        std::env::set_var(REVEAL_CLICKS_ENV, "0");
        assert!(!reveal_clicks_enabled());
        std::env::set_var(REVEAL_CLICKS_ENV, "off");
        assert!(!reveal_clicks_enabled());
        std::env::set_var(REVEAL_CLICKS_ENV, "1");
        assert!(reveal_clicks_enabled());
        match saved {
            Some(v) => std::env::set_var(REVEAL_CLICKS_ENV, v),
            None => std::env::remove_var(REVEAL_CLICKS_ENV),
        }
    }

    #[test]
    fn wka77_bounds_are_hard_capped() {
        assert_eq!(DEFAULT_REVEAL_CLICKS_MAX, 5);
        assert!(reveal_clicks_max() >= 1);
        assert!(reveal_clicks_max() <= REVEAL_CLICKS_HARD_MAX);
        assert!(DEFAULT_REVEAL_CLICKS_BUDGET_MS <= 5000);
    }

    #[test]
    fn wka77_phrase_list_is_conservative() {
        assert_eq!(reveal_phrase_match("Load more reviews"), Some("load more"));
        assert_eq!(reveal_phrase_match("  SHOW ALL  specs "), Some("show all"));
        assert_eq!(reveal_phrase_match("Read more"), Some("read more"));
        assert_eq!(reveal_phrase_match("Show details"), Some("show details"));
        assert_eq!(reveal_phrase_match("Continue reading"), Some("continue reading"));
        assert_eq!(reveal_phrase_match("More reviews"), Some("more reviews"));
        // No phrase ⇒ no click.
        assert_eq!(reveal_phrase_match("Home"), None);
        assert_eq!(reveal_phrase_match(""), None);
        // Transactional affordances are denied even when a phrase matches.
        assert!(reveal_click_denied("show more payment options"));
        assert!(reveal_click_denied("Show more – Buy now"));
        assert!(reveal_click_denied("read more and subscribe"));
        assert!(reveal_click_denied("See all downloads"));
        assert!(!reveal_click_denied("load more reviews"));
        assert!(!reveal_click_denied("Show all specs"));
    }

    #[test]
    fn wka77_click_eval_carries_the_lists_and_is_bounded() {
        let js = reveal_click_eval();
        for p in REVEAL_CLICK_PHRASES {
            assert!(js.contains(&format!("\"{}\"", p)), "phrase {} missing", p);
        }
        for d in REVEAL_CLICK_DENY {
            assert!(js.contains(&format!("\"{}\"", d)), "deny {} missing", d);
        }
        // The scan is index-free (re-render safe) and clicks at most one
        // element per call.
        assert!(js.contains("__kyW77"));
        assert!(js.contains("querySelectorAll"));
        assert!(js.contains("exhausted"));
        assert_eq!(js.matches(".click()").count(), 1);
    }

    #[test]
    fn wka77_stats_json_shape() {
        let st = ClickRevealStats {
            enabled: true,
            ran: true,
            materialized: true,
            found: 3,
            chars_before: 100,
            chars_after: 350,
            extra_ms: 123.456,
            clicks: vec![RevealClick {
                nth: 1,
                tag: "button".into(),
                text: "load more reviews".into(),
                phrase: "load more".into(),
                chars: 350,
                errored: false,
            }],
            best_reply: None,
            stop: String::new(),
        };
        let j = st.to_json();
        assert_eq!(j["clicked"], json!(1));
        assert_eq!(j["gain_chars"], json!(250));
        assert_eq!(j["clicks"][0]["phrase"], json!("load more"));
        assert_eq!(j["extra_ms"], json!(123.46));
    }
}

#[cfg(test)]
mod vis_force_tests {
    use super::vis_fetch_allowed;

    #[test]
    fn off_flag_off_force_fetches_nothing() {
        assert!(!vis_fetch_allowed(false, false, true, true, true));
    }

    #[test]
    fn flag_needs_a_worthwhile_verdict() {
        assert!(vis_fetch_allowed(true, false, true, true, true));
        assert!(!vis_fetch_allowed(true, false, true, true, false));
    }

    #[test]
    fn force_fetches_even_when_the_flag_is_off_and_the_verdict_is_not_worthwhile() {
        assert!(vis_fetch_allowed(false, true, true, true, false));
    }

    #[test]
    fn force_never_overrides_an_explicit_opt_out() {
        assert!(!vis_fetch_allowed(true, true, false, true, true));
    }

    #[test]
    fn force_never_fetches_a_page_without_a_same_org_sheet() {
        assert!(!vis_fetch_allowed(true, true, true, false, true));
    }
}

#[cfg(test)]
mod vis_redirect_tests {
    use super::vis_redirect_target;

    const DOC: &str = "https://www.example.com/page";
    const SHEET: &str = "https://www.example.com/assets/site.css";

    #[test]
    fn a_relative_hop_stays_on_the_sheet() {
        assert_eq!(
            vis_redirect_target(DOC, SHEET, "/assets/site-1.css").as_deref(),
            Some("https://www.example.com/assets/site-1.css")
        );
    }

    #[test]
    fn a_same_org_cdn_hop_is_followed() {
        // github serves every screen sheet from its own asset CDN; the hopped
        // URL must still be admitted by the same-org table, not by exact origin.
        let doc = "https://github.com/trending";
        let sheet = "https://github.githubassets.com/assets/primer.css";
        let hopped = "https://github.githubassets.com/assets/primer-2.css";
        assert_eq!(
            vis_redirect_target(doc, sheet, hopped).as_deref(),
            Some(hopped)
        );
    }

    #[test]
    fn a_foreign_hop_is_refused() {
        // Following this would fetch a third-party sheet the policy never reads.
        assert!(vis_redirect_target(DOC, SHEET, "https://cdn.invalid.test/site.css").is_none());
    }

    #[test]
    fn a_non_http_hop_is_refused() {
        assert!(vis_redirect_target(DOC, SHEET, "data:text/css,body{}").is_none());
        assert!(vis_redirect_target(DOC, SHEET, "file:///etc/passwd").is_none());
    }

    #[test]
    fn a_downgrade_hop_is_refused() {
        // Chrome never applies an `http:` sheet to an `https:` document.
        assert!(
            vis_redirect_target(DOC, SHEET, "http://www.example.com/assets/site.css").is_none()
        );
    }

    #[test]
    fn an_empty_location_is_refused() {
        assert!(vis_redirect_target(DOC, SHEET, "").is_none());
        assert!(vis_redirect_target(DOC, SHEET, "   ").is_none());
    }
}
