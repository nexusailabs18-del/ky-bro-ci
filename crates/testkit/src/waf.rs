//! KYVELIX-WKA43: per-vendor WAF / anti-bot signature table + classifier.
//!
//! W711A/W715A/W718A classify blocks from **generic** evidence: refusal status
//! codes, a handful of interstitial phrases and a thin-page shape. That corpus
//! is deliberately conservative, and it has two blind spots that matter for the
//! sites a real deployment meets:
//!
//! 1. **The status-200 challenge shell.** A managed challenge (Cloudflare
//!    "Just a moment…", DataDome, PerimeterX `px-captcha`, Akamai `sec-cpt`,
//!    AWS WAF `challenge.js`, Imperva) is returned with `200`, a few hundred
//!    characters of instructions and **no content**. Today that page is scored
//!    `txt≈0, not extracted` — it is not reported as a block, so the vendor is
//!    invisible in the summary and the run looks like an engine failure.
//! 2. **The vendor is not named.** `text-keyword:checking if the site
//!    connection is secure` does not tell an operator whether to rotate the
//!    persona, slow the pace or drop the site.
//!
//! The classifier here is therefore *evidence-class* based, one class per
//! independent kind of proof, and it refuses to fire on a single class:
//!
//! | class    | evidence                                                        |
//! |----------|-----------------------------------------------------------------|
//! | `phrase` | visible-text wording unique to that vendor's interstitial       |
//! | `dom`    | id/class token of the challenge **widget**                      |
//! | `script` | script `src` served **only** by the challenge flow               |
//! | `cookie` | cookie **name** set only by the challenge flow                   |
//! | `header` | response `name: value` marker of a blocked/challenged response   |
//! | `body`   | inline-script marker that only the challenge shell defines       |
//! | `url`    | the **document URL** is the vendor's challenge endpoint (WKA60)  |
//!
//! ## False-positive discipline (the whole point)
//!
//! Every vendor ships a *telemetry* half that is present on every page it
//! protects: Cloudflare's `__cf_bm` cookie and `/cdn-cgi/challenge-platform/
//! scripts/jsd/main.js` beacon, DataDome's `datadome` cookie and
//! `js.datadome.co` tag, PerimeterX's `_px3`/`_pxhd` cookies and
//! `client.perimeterx.net` sensor, Akamai's `_abck`/`bm_sz` cookies and
//! `/akam/13/…` sensor, AWS WAF's `aws-waf-token` cookie (set for *every*
//! visitor), Imperva's `visid_incap_`/`incap_ses_` cookies and
//! `_Incapsula_Resource?SWJIYLWA` sensor. **None of those is a class** — they
//! are listed in [`VendorSignature::telemetry`] and negative-tested. A real
//! short page (example.com, 917 chars, one link) behind Cloudflare with the
//! beacon injected must still count as extracted, and it does: zero classes.
//!
//! The classifier also refuses to run at all on a page with real content
//! ([`waf_shell`]: > 4,000 visible chars or > 10 links), so a long article
//! that merely embeds a vendor script can never be a block.
//!
//! ## KYVELIX-WKA60: the silent block (Alibaba `x5sec`, and the general shape)
//!
//! WKA52 found that aliexpress is served an **Alibaba `x5sec` challenge as a
//! `200` with 0 extracted text** and the old classifier called that a
//! successful empty scrape. The observed shell (one polite fetch, this wave)
//! is the whole story: a 2,057-byte document whose `<head>` script is
//!
//! ```text
//! sessionStorage.x5referer = window.location.href;
//! var url = location.protocol + "//www.aliexpress.com///_____tmd_____/punish?x5secdata=…&x5step=1";
//! window.location.replace(url);
//! window._config_ = {"action":"captcha","url":"…/_____tmd_____/punish?x5secdata=…"};
//! ```
//!
//! with `<body></body>` and `<!--rgv587_flag:sm-->`, and the response carries
//! `set-cookie: x5secdata=…` (`server: Tengine/AServer-Ingress`, status 200).
//! Chrome lands on `…/_____tmd_____/punish?x5secdata=…&x5step=1`, renders 19
//! chars ("Click to feedback >") and runs a reCAPTCHA-enterprise anchor with
//! `"action":"captcharecaptcha"`. `aplus_v2.js` / `tb-beacon-aplus` / `alicdn`
//! / `baxia` / `aliyun` are on every Alibaba page: telemetry, never a class.
//!
//! Two layers, because our engine can be left with **no evidence at all** (the
//! shell's only script is inline in `<head>`, so `body.textContent`, the
//! `document.cookie` (HttpOnly) and `script[src]` are all empty):
//!
//! 1. [`detect`] names `waf:alibaba-x5sec` when any evidence survives (the
//!    punish URL, the `x5secdata` cookie, the `x5secdata=` header, the
//!    `_____tmd_____` body marker, "click to feedback").
//! 2. [`silent_block`] is the **post-run** rule for the evidence-free case: a
//!    `200` whose visible text is empty/trivial **and** whose DOM is a
//!    challenge shell (captcha/challenge widget) or script-dominated. It is
//!    deliberately *not* part of [`detect`]: `detect` is polled while a page is
//!    still hydrating and a `blocked` verdict is terminal there, so a
//!    mid-hydration SPA shell must keep waiting (W711A). Callers apply
//!    [`silent_block`] once, after the extraction deadline, so an empty run is
//!    reported as a named failure instead of a successful empty scrape.
//!
//! Reason strings are stable and namespaced: `waf:cloudflare-challenge`,
//! `waf:datadome`, `waf:px`, `waf:akamai`, `waf:aws-waf`, `waf:imperva`,
//! `waf:alibaba-x5sec`, and the evidence-free `silent-block:200-empty`.

use crate::scrape::{folded, PageFacts};

/// One vendor's challenge fingerprints.
#[derive(Debug, Clone, Copy)]
pub struct VendorSignature {
    /// Short vendor key (`"cloudflare"`), used in the reason string.
    pub vendor: &'static str,
    /// Stable reason emitted by [`detect`].
    pub reason: &'static str,
    /// Cookie **name** prefixes set only by the challenge flow.
    pub cookie_prefixes: &'static [&'static str],
    /// Response `name: value` markers (folded, lower-case, `name:value`).
    pub header_markers: &'static [&'static str],
    /// Script `src` fragments served **only** by the challenge page.
    pub challenge_scripts: &'static [&'static str],
    /// Id/class tokens of the challenge widget.
    pub dom_tokens: &'static [&'static str],
    /// Visible-text phrases unique to the vendor's interstitial.
    pub text_phrases: &'static [&'static str],
    /// Inline-script markers that only the challenge shell defines (the probe
    /// sample includes inline `<script>` source, so these are body-visible).
    pub body_markers: &'static [&'static str],
    /// Vendor infrastructure that is present on **normal** pages too. Never a
    /// class; documented here so the exclusions are reviewable and testable.
    pub telemetry: &'static [&'static str],
}

/// The vendors a scraping deployment actually meets, in match-priority order
/// (a tie on evidence score resolves to the earlier row).
pub const VENDOR_SIGNATURES: &[VendorSignature] = &[
    VendorSignature {
        vendor: "cloudflare",
        reason: "waf:cloudflare-challenge",
        // `cf_chl_*` / `__cf_chl_tk` are written by the challenge flow only.
        // `__cf_bm` (bot management) is written for every visitor: telemetry.
        cookie_prefixes: &["cf_chl_", "__cf_chl"],
        header_markers: &["cf-mitigated: challenge", "cf-mitigated:challenge"],
        // `/cdn-cgi/challenge-platform/h/…` + `/orchestrate/…` are the managed
        // challenge bundle. `/cdn-cgi/challenge-platform/scripts/jsd/main.js`
        // is injected into normal pages: telemetry.
        challenge_scripts: &[
            "cf_chl",
            "challenge-platform/h/",
            "/orchestrate/managed",
            "/orchestrate/chl_page",
        ],
        dom_tokens: &[
            "challenge-form",
            "challenge-running",
            "challenge-body-text",
            "challenge-stage",
            "cf-chl-widget",
            "cf-challenge",
            "cf-error-details",
        ],
        text_phrases: &[
            "checking if the site connection is secure",
            "enable javascript and cookies to continue",
            "checking your browser before accessing",
            "verify you are human",
        ],
        body_markers: &["cf_chl_opt", "__cf_chl_tk", "cf-chl-widget"],
        telemetry: &[
            "__cf_bm",
            "__cfruid",
            "cdn-cgi/challenge-platform/scripts/jsd",
            "cf-ray",
            "cf-cache-status",
        ],
    },
    VendorSignature {
        vendor: "datadome",
        reason: "waf:datadome",
        cookie_prefixes: &["dd_cookie_test"],
        header_markers: &["x-dd-b", "x-datadome-cid"],
        // `captcha-delivery.com` (geo./ct.) serves the CAPTCHA iframe.
        // `js.datadome.co/…/tags.js` is the tag every protected page loads.
        challenge_scripts: &["captcha-delivery.com", "datadome-captcha"],
        dom_tokens: &[
            "dd-captcha",
            "datadome-captcha",
            "ddv1-captcha",
            "captcha-delivery",
        ],
        text_phrases: &[
            "please verify you are a human",
            "you have been blocked",
            "access is temporarily restricted",
        ],
        body_markers: &["dd-captcha", "captcha-delivery"],
        telemetry: &["datadome", "js.datadome.co", "dd_s"],
    },
    VendorSignature {
        vendor: "px",
        reason: "waf:px",
        // `pxcts` is the challenge timestamp; `_px3`/`_pxhd`/`_pxvid` are
        // written for every visitor by the sensor.
        cookie_prefixes: &["pxcts"],
        header_markers: &["x-px-block", "x-px-captcha"],
        challenge_scripts: &["px-captcha", "captcha.px-cdn.net", "/captcha.js"],
        dom_tokens: &[
            "px-captcha",
            "px-block",
            "_px_captcha",
            "px-captcha-container",
        ],
        text_phrases: &[
            "access to this page has been denied",
            "press & hold",
            "press and hold to confirm",
        ],
        body_markers: &["px-captcha", "px-captcha-container"],
        telemetry: &["_px3", "_pxhd", "_pxvid", "client.perimeterx.net", "px.js"],
    },
    VendorSignature {
        vendor: "akamai",
        reason: "waf:akamai",
        // Akamai's bot manager writes `_abck`/`bm_sz` for every visitor and
        // the `/akam/13/…` sensor runs on normal pages: both are telemetry.
        cookie_prefixes: &["_abck_chl"],
        header_markers: &["akamai-challenge", "x-akamai-challenge"],
        // `sec-cpt` / `_sec/cp_challenge` is the challenge page loader only.
        challenge_scripts: &["sec-cpt", "cp_challenge", "sec-if-cpt"],
        dom_tokens: &[
            "sec-if-cpt-container",
            "cpt-container",
            "sec-container",
            "akamai-challenge",
        ],
        text_phrases: &[
            "reference #18",
            "reference #9.",
            "the requested url was rejected",
            "you don't have permission to access",
        ],
        body_markers: &["bm-verify", "_sec/cp_challenge", "sec-if-cpt-container"],
        telemetry: &["_abck", "bm_sz", "ak_bmsc", "/akam/", "akamaihd.net"],
    },
    VendorSignature {
        vendor: "aws-waf",
        reason: "waf:aws-waf",
        // `aws-waf-token` is set for every visitor by the WAF SDK, including
        // on pages that pass a silent challenge: telemetry, never a class.
        cookie_prefixes: &[],
        header_markers: &["x-amzn-waf-action"],
        challenge_scripts: &["challenge.js", "captcha.awswaf.com"],
        dom_tokens: &["aws-waf-captcha", "waf-captcha", "awswaf-captcha"],
        text_phrases: &["human verification", "verify you are a human"],
        body_markers: &["aws-waf-token", "aws-waf-captcha"],
        telemetry: &["aws-waf-token", "token.awswaf.com", "sdk.js"],
    },
    VendorSignature {
        vendor: "imperva",
        reason: "waf:imperva",
        // `visid_incap_`/`incap_ses_`/`nlbi_` are on every Imperva visit.
        cookie_prefixes: &[],
        header_markers: &["x-cdn: incapsula"],
        // `_Incapsula_Resource?SWJIYLWA` is the sensor embedded in normal
        // pages; the block page is plain HTML (never a scripted challenge).
        challenge_scripts: &["_incapsula_resource?ns_root"],
        dom_tokens: &["incapsula-incident", "incap_iframe", "incapsula"],
        text_phrases: &[
            "request unsuccessful",
            "incapsula incident id",
            "incapsula resource",
        ],
        body_markers: &["incapsula incident id"],
        telemetry: &[
            "visid_incap_",
            "incap_ses_",
            "nlbi_",
            "_incapsula_resource?swjiylwa",
        ],
    },
    VendorSignature {
        vendor: "alibaba-x5sec",
        reason: "waf:alibaba-x5sec",
        // `x5sec` / `x5secdata` / `x5sectag` are written by the x5sec
        // challenge flow: the `200` holding page itself answers with
        // `set-cookie: x5secdata=…` (observed WKA60, 2,057 B body).
        cookie_prefixes: &["x5sec"],
        header_markers: &["x5secdata=", "x5sectag:", "_____tmd_____", "rgv587"],
        // The punish endpoint and its slider assets. `aplus_v2.js`,
        // `tb-beacon-aplus`, `alicdn`, `baxia` and `aliyun` load on every
        // Alibaba page: telemetry. `common/query.do` is Alibaba's documented
        // `x5sec` verification endpoint (not present in this capture).
        challenge_scripts: &[
            "_____tmd_____",
            "/punish?",
            "punish?x5secdata",
            "nc_1_n1z",
            "common/query.do",
        ],
        // The no-CAPTCHA slider (`nc_*`), the `baxia` anti-bot dialog and the
        // punish shell itself.
        dom_tokens: &[
            "nc_1_wrapper",
            "nc_1_n1z",
            "nc-container",
            "baxia-dialog",
            "x5sec",
            "_____tmd_____",
            "tmd-punish",
        ],
        // Chrome's own render of the punish page is 19 chars:
        // "Click to feedback >" (WKA52 chrome arm).
        text_phrases: &[
            "click to feedback",
            "slide to verify",
            "please slide to verify",
            "拖动滑块",
        ],
        // Inline-script markers of the holding/punish shell.
        body_markers: &[
            "_____tmd_____",
            "x5secdata=",
            "x5referer",
            "rgv587",
            "\"action\":\"captcha\"",
        ],
        telemetry: &[
            "aplus",
            "tb-beacon-aplus",
            "alicdn.com",
            "aliyun",
            "baxia",
            "umid",
            "x5step",
        ],
    },
];

/// Visible-text length above which a page has real content and can never be a
/// challenge shell.
pub const WAF_SHELL_MAX_TEXT: usize = 4_000;
/// Link count above which a page has real navigation (a challenge page has
/// none: its only links are the vendor's own boilerplate).
pub const WAF_SHELL_MAX_LINKS: usize = 10;
/// A widget-only page this small has no content of its own.
pub const WAF_DOM_WIDGET_MAX_TEXT: usize = 600;
/// Visible text at or below this is "no readable body" — with a challenge
/// script present the shell is unambiguous.
pub const WAF_NO_TEXT: usize = 40;

/// Vendor evidence sampled from the page (the JS probe fills `cookies`,
/// `scripts` and `dom_tokens`; `headers` is filled by a caller that has the
/// response headers, e.g. a CDP `Network.responseReceived` tap).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WafSignals {
    /// `document.cookie` **names**, lower-case (`["__cf_bm", "cf_chl_2"]`).
    pub cookies: Vec<String>,
    /// `script[src]` values, lower-case, as full URLs.
    pub scripts: Vec<String>,
    /// Lower-case id/class tokens matching the vendor-token prefilter.
    pub dom_tokens: Vec<String>,
    /// `name: value` response-header lines, folded + lower-case.
    pub headers: Vec<String>,
    /// KYVELIX-WKA60: the document URL, lower-case (`location.href`). A
    /// challenge that redirects lands on the vendor's own endpoint
    /// (`…/_____tmd_____/punish?x5secdata=…`), which is the strongest single
    /// marker a JS probe can see without response headers.
    pub url: String,
}

impl WafSignals {
    /// Is no vendor evidence present at all?
    pub fn is_empty(&self) -> bool {
        self.cookies.is_empty()
            && self.scripts.is_empty()
            && self.dom_tokens.is_empty()
            && self.headers.is_empty()
            && self.url.is_empty()
    }

    fn has_cookie(&self, prefix: &str) -> bool {
        self.cookies.iter().any(|c| c.starts_with(prefix))
    }

    fn has_script(&self, fragment: &str) -> bool {
        self.scripts.iter().any(|s| s.contains(fragment))
    }

    fn has_dom(&self, token: &str) -> bool {
        self.dom_tokens.iter().any(|d| d.contains(token))
    }

    fn has_header(&self, marker: &str) -> bool {
        self.headers.iter().any(|h| h.contains(marker))
    }

    /// KYVELIX-WKA60: does the document URL carry a challenge-endpoint
    /// fragment? Reuses the challenge-script table (the punish endpoint *is*
    /// the vendor's challenge resource).
    fn has_url(&self, fragment: &str) -> bool {
        !self.url.is_empty() && self.url.contains(fragment)
    }
}

/// Split a `document.cookie` string into lower-case cookie **names**.
pub fn cookie_names(raw: &str) -> Vec<String> {
    raw.split(';')
        .filter_map(|pair| {
            let name = pair.split('=').next()?.trim().to_lowercase();
            (!name.is_empty()).then_some(name)
        })
        .take(64)
        .collect()
}

/// Split a whitespace-joined `script[src]` list into lower-case URLs.
pub fn script_urls(raw: &str) -> Vec<String> {
    raw.split_whitespace()
        .map(|s| s.to_lowercase())
        .take(32)
        .collect()
}

/// Split a whitespace-joined id/class token list into lower-case tokens.
pub fn dom_token_list(raw: &str) -> Vec<String> {
    raw.split_whitespace()
        .map(|s| s.to_lowercase())
        .take(200)
        .collect()
}

/// Normalise `name: value` header lines for [`WafSignals::headers`] matching.
pub fn header_lines<I, S>(headers: I) -> Vec<String>
where
    I: IntoIterator<Item = (S, S)>,
    S: AsRef<str>,
{
    headers
        .into_iter()
        .map(|(n, v)| format!("{}: {}", n.as_ref(), v.as_ref()).to_lowercase())
        .collect()
}

/// Evidence classes found for one vendor (public for reports/diagnostics).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Classes {
    /// Visible-text phrase hit.
    pub phrase: bool,
    /// Challenge-widget id/class hit.
    pub dom: bool,
    /// Challenge-only script `src` hit.
    pub script: bool,
    /// Challenge-only cookie name hit.
    pub cookie: bool,
    /// Response-header marker hit.
    pub header: bool,
    /// Inline-script (body) marker hit.
    pub body: bool,
    /// KYVELIX-WKA60: the document URL is the vendor's challenge endpoint.
    pub url: bool,
}

impl Classes {
    /// Number of independent evidence classes.
    pub fn count(&self) -> u8 {
        [
            self.phrase,
            self.dom,
            self.script,
            self.cookie,
            self.header,
            self.body,
            self.url,
        ]
        .iter()
        .filter(|b| **b)
        .count() as u8
    }

    /// Weighted score: a vendor-unique phrase outweighs a single infrastructure
    /// class, and a challenge widget tips a two-class tie.
    pub fn score(&self) -> u8 {
        self.count()
            + if self.phrase { 4 } else { 0 }
            + if self.url { 3 } else { 0 }
            + u8::from(self.dom && !self.phrase)
    }

    /// Does this evidence prove a block?
    ///
    /// * a vendor-unique phrase on a shell-shaped page, or
    /// * **two independent classes** (never one — that is the telemetry half), or
    /// * the challenge widget on a widget-only page, or
    /// * the challenge endpoint as the document URL on a text-less page, or
    /// * a challenge script/header on a page with no readable text at all
    ///   (WKA60: the Alibaba `x5sec` holding page answers `200` with
    ///   `set-cookie: x5secdata=…` and an empty body, so the wire header is the
    ///   only class left — and on a text-less page it is decisive).
    pub fn is_block(&self, text_len: usize) -> bool {
        self.phrase
            || self.count() >= 2
            || (self.dom && text_len <= WAF_DOM_WIDGET_MAX_TEXT)
            || (self.url && text_len <= WAF_DOM_WIDGET_MAX_TEXT)
            || (text_len <= WAF_NO_TEXT
                && (self.script || self.body || self.dom || self.url || self.header))
    }
}

/// Is this page shaped like a challenge shell (no real content)?
pub fn waf_shell(f: &PageFacts) -> bool {
    f.text_len <= WAF_SHELL_MAX_TEXT && f.links <= WAF_SHELL_MAX_LINKS
}

fn classes_for(sig: &VendorSignature, surface: &str, waf: &WafSignals) -> Classes {
    Classes {
        phrase: sig.text_phrases.iter().any(|p| surface.contains(p)),
        dom: sig.dom_tokens.iter().any(|t| waf.has_dom(t)),
        script: sig.challenge_scripts.iter().any(|s| waf.has_script(s)),
        cookie: sig.cookie_prefixes.iter().any(|c| waf.has_cookie(c)),
        header: sig.header_markers.iter().any(|h| waf.has_header(h)),
        body: sig.body_markers.iter().any(|b| surface.contains(b)),
        url: sig.challenge_scripts.iter().any(|s| waf.has_url(s)),
    }
}

/// Classify `f` as a vendor challenge page. `None` = not blocked, or blocked
/// but not attributable to a known vendor (the W711A rules stay in charge).
///
/// Runs **before** the generic keyword rules so the summary names the vendor
/// instead of a phrase, and only on shell-shaped pages so a real article is
/// never re-classified.
pub fn detect(f: &PageFacts) -> Option<String> {
    if f.error.is_some() {
        return None;
    }
    detect_parts(&f.title, &f.sample, f.text_len, f.links, &f.waf)
}

/// Dependency-free entry point for a caller that does **not** link testkit —
/// e.g. the `kyvelix scrape` CLI, which keeps its own `Facts` struct. Copy this
/// module (it has no dependencies beyond [`WafSignals`] + a whitespace folder)
/// and call these two functions:
///
/// ```ignore
/// if let Some(r) = waf::detect_parts(title, &sample, text_len, links, &signals) {
///     return (true, Some(r));
/// }
/// // …after the extraction deadline, never inside the readiness poll:
/// if let Some(r) = waf::silent_block_parts(status, text_len, links, headings,
///                                          scripts, captcha_hits, challenge_hits) {
///     return (true, Some(r));
/// }
/// ```
pub fn detect_parts(
    title: &str,
    sample: &str,
    text_len: usize,
    links: usize,
    waf: &WafSignals,
) -> Option<String> {
    if text_len > WAF_SHELL_MAX_TEXT || links > WAF_SHELL_MAX_LINKS {
        return None;
    }
    let surface = folded(&format!("{} {}", title, sample)).to_lowercase();
    let mut best: Option<(&VendorSignature, Classes, u8)> = None;
    for sig in VENDOR_SIGNATURES {
        let classes = classes_for(sig, &surface, waf);
        if !classes.is_block(text_len) {
            continue;
        }
        let score = classes.score();
        // Strictly greater keeps the earlier (priority) row on a tie.
        let better = match best {
            None => true,
            Some((_, _, prev)) => score > prev,
        };
        if better {
            best = Some((sig, classes, score));
        }
    }
    best.map(|(sig, _, _)| sig.reason.to_string())
}

/// Diagnostic: every vendor class hit for a page, for reports and tests.
pub fn evidence(f: &PageFacts) -> Vec<(&'static str, Classes)> {
    let surface = folded(&format!("{} {}", f.title, f.sample)).to_lowercase();
    VENDOR_SIGNATURES
        .iter()
        .map(|sig| (sig.reason, classes_for(sig, &surface, &f.waf)))
        .filter(|(_, c)| c.count() > 0)
        .collect()
}

/// The declared reason strings, in priority order (used by reports/tests).
pub fn reasons() -> Vec<&'static str> {
    VENDOR_SIGNATURES.iter().map(|s| s.reason).collect()
}

/// KYVELIX-WKA60: visible text at or below this is "no usable body" for the
/// post-run silent-block rule.
pub const SILENT_MAX_TEXT: usize = WAF_NO_TEXT;

/// KYVELIX-WKA60: the single stable reason for an evidence-free silent block.
pub const SILENT_REASON: &str = "silent-block:200-empty";

/// KYVELIX-WKA60: the evidence-free silent block, evaluated **once after the
/// extraction deadline** (never inside the readiness poll, where a `blocked`
/// verdict is terminal and would stop a page from hydrating).
///
/// A `200` whose visible text is empty/trivial is never a successful scrape
/// when the DOM is a challenge shell or is script-dominated:
///
/// * **challenge shell** — a captcha/challenge widget is present, or
/// * **empty document** — 0 visible chars, ≥1 script, no links/headings (the
///   observed Alibaba `x5sec` holding page: 2,057 B, one inline `<head>`
///   script, `<body></body>`), or
/// * **script-dominated** — ≥3 scripts and ≤40 chars with no links/headings.
///
/// Negative controls (see the tests): a page with visible wording — an empty
/// search result saying "no results found", `example.com` — has more than
/// [`SILENT_MAX_TEXT`] chars or no scripts, so it never fires; a single
/// analytics script next to real prose never fires; a page with real content
/// never fires (it is not thin at all).
pub fn silent_block(f: &PageFacts) -> Option<String> {
    if f.error.is_some() {
        return None;
    }
    silent_block_parts(
        f.status,
        f.text_len,
        f.links,
        f.headings,
        f.scripts,
        f.captcha_hits,
        f.challenge_hits,
    )
}

/// [`silent_block`] for a caller that does not link testkit (the `kyvelix
/// scrape` CLI keeps its own facts struct). Same rule, same reason string.
pub fn silent_block_parts(
    status: u16,
    text_len: usize,
    links: usize,
    headings: usize,
    scripts: usize,
    captcha_hits: usize,
    challenge_hits: usize,
) -> Option<String> {
    // Only a `200` can be a *silent* block: every refusal status already has
    // its own reason, and an unknown status (0) proves nothing.
    if status != 200 || text_len > SILENT_MAX_TEXT {
        return None;
    }
    let challenge_shell = challenge_hits > 0 || captcha_hits > 0;
    let empty_document = text_len == 0 && scripts >= 1 && links == 0 && headings == 0;
    let script_dominated = scripts >= 3 && links == 0 && headings == 0;
    (challenge_shell || empty_document || script_dominated).then(|| SILENT_REASON.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scrape::{classify_final, classify_page, content_evidence, detect_block, PageFacts};

    // ------------------------------------------------------------------
    // Fixture harness: build `PageFacts` from a real inline HTML snippet the
    // way the probe does (visible walk, script srcs, id/class tokens, cookie
    // names), so every test below is "does this markup classify as a block?",
    // not "does a hand-written fact struct classify as a block?".
    // ------------------------------------------------------------------

    /// Remove tags; with `drop_bodies` also drop `<script>`/`<style>` text.
    /// Fixtures are ASCII + lower-case tags (documented constraint).
    fn text_of(html: &str, drop_bodies: bool) -> String {
        let mut out = String::with_capacity(html.len());
        let mut rest = html;
        while let Some(lt) = rest.find('<') {
            out.push_str(&rest[..lt]);
            let gt = match rest[lt..].find('>') {
                Some(g) => lt + g + 1,
                None => {
                    out.push_str(&rest[lt..]);
                    return out;
                }
            };
            let tag = rest[lt..gt].to_lowercase();
            rest = &rest[gt..];
            let closing = if tag.starts_with("<script") {
                Some("</script")
            } else if tag.starts_with("<style") {
                Some("</style")
            } else {
                None
            };
            if drop_bodies {
                if let Some(closing) = closing {
                    match rest.find(closing) {
                        Some(e) => {
                            let after = e + closing.len();
                            let close_gt = rest[after..]
                                .find('>')
                                .map(|g| after + g + 1)
                                .unwrap_or(after);
                            rest = &rest[close_gt..];
                        }
                        None => rest = "",
                    }
                }
            }
            out.push(' ');
        }
        out.push_str(rest);
        out
    }

    /// All `attr="value"` values for one attribute name (lower-case name).
    fn attr_values(html: &str, attr: &str) -> Vec<String> {
        // ASCII-lowercase preserves byte length, so offsets taken from `hay`
        // stay valid when slicing `html`.
        let hay = html.to_ascii_lowercase();
        let needle = format!("{}=", attr);
        let mut out = Vec::new();
        let mut at = 0;
        while let Some(p) = hay[at..].find(&needle) {
            let vstart = at + p + needle.len();
            let quote = hay.as_bytes().get(vstart).copied();
            let (open, end_delim) = match quote {
                Some(b'"') => (vstart + 1, "\""),
                Some(b'\'') => (vstart + 1, "'"),
                _ => (vstart, " "),
            };
            let stop = hay[open..]
                .find(end_delim)
                .map(|e| open + e)
                .unwrap_or(hay.len());
            let val = html[open..stop].trim().to_string();
            if !val.is_empty() {
                out.push(val);
            }
            // Advance past this match: an empty value (`attr=""`) must not
            // make the search spin on the same offset.
            at = stop.max(vstart + 1).min(hay.len());
            if at >= hay.len() {
                break;
            }
        }
        out
    }

    /// Fold exactly like the probe does before slicing the sample.
    fn fold_ws(s: &str) -> String {
        s.split_whitespace().collect::<Vec<_>>().join(" ")
    }

    fn page(html: &str, status: u16, cookie: &str) -> PageFacts {
        let lower = html.to_ascii_lowercase();
        let title = lower
            .split("<title>")
            .nth(1)
            .and_then(|t| t.split("</title>").next())
            .unwrap_or("")
            .trim()
            .to_string();
        let body = match lower.find("<body") {
            Some(p) => &html[p..],
            None => html,
        };
        let visible = fold_ws(&text_of(body, true));
        let raw = fold_ws(&text_of(body, false));
        let srcs: Vec<String> = html
            .split("<script")
            .skip(1)
            .filter_map(|chunk| chunk.split('>').next())
            .filter_map(|attrs| attr_values(attrs, "src").into_iter().next())
            .collect();
        let mut dom = Vec::new();
        for v in attr_values(body, "id")
            .into_iter()
            .chain(attr_values(body, "class"))
        {
            dom.extend(v.split_whitespace().map(|t| t.to_lowercase()));
        }
        PageFacts {
            title,
            text_len: visible.chars().count(),
            links: body.to_lowercase().matches("<a ").count(),
            headings: ["<h1", "<h2", "<h3"]
                .iter()
                .map(|h| body.to_lowercase().matches(h).count())
                .sum(),
            // The probe counts `document.querySelectorAll('script')` — the
            // whole document, `<head>` included (the Alibaba `x5sec` shell's
            // only script lives in `<head>`).
            scripts: lower.matches("<script").count(),
            captcha_hits: 0,
            challenge_hits: 0,
            status,
            sample: raw
                .chars()
                .take(crate::scrape::BLOCK_SAMPLE_CHARS)
                .collect::<String>()
                .to_lowercase(),
            error: None,
            waf: WafSignals {
                cookies: cookie_names(cookie),
                scripts: script_urls(&srcs.join(" ")),
                dom_tokens: dom,
                headers: Vec::new(),
                url: String::new(),
            },
        }
    }

    fn with_headers(mut f: PageFacts, headers: &[(&str, &str)]) -> PageFacts {
        f.waf.headers = header_lines(headers.iter().copied());
        f
    }

    /// Set the sampled `location.href` (WKA60 URL evidence).
    fn with_url(mut f: PageFacts, url: &str) -> PageFacts {
        f.waf.url = url.to_lowercase();
        f
    }

    // ------------------------------ fixtures ------------------------------

    const CF_MANAGED_CHALLENGE: &str = r#"<!doctype html><html><head><title>Just a moment...</title></head><body>
<div class="main-wrapper" role="main"><div class="main-content">
<h1 class="zone-name-title h1">example.com</h1>
<h2 id="challenge-body-text" class="h2">Checking if the site connection is secure</h2>
<div id="challenge-stage"><div id="challenge-form">
<p>example.com needs to review the security of your connection before proceeding.</p>
<p>Enable JavaScript and cookies to continue</p>
</div></div></div></div>
<script>(function(){window._cf_chl_opt={cvId:'3',cType:'managed',cRay:'8a1b',cZone:'example.com'};})();</script>
<script src="/cdn-cgi/challenge-platform/h/b/orchestrate/chl_page/v1?ray=8a1b"></script>
</body></html>"#;

    const CF_ZERO_TEXT_SHELL: &str = r#"<html><head><title>example.com</title></head><body>
<div id="challenge-stage"></div><div id="cf-chl-widget-9x2"></div>
<script src="/cdn-cgi/challenge-platform/h/g/orchestrate/managed/v1?ray=8a1b"></script>
</body></html>"#;

    const DATADOME_CHALLENGE: &str = r#"<html><head><title>example.com</title></head><body>
<div id="dd-captcha" class="dd-captcha-container" style="display:none"></div>
<noscript><h1>Please verify you are a human</h1></noscript>
<script src="https://ct.captcha-delivery.com/c.js"></script>
</body></html>"#;

    const PX_CAPTCHA: &str = r#"<html><head><title>Access to this page has been denied</title></head><body>
<div id="px-captcha" class="px-captcha-container"><p>Press &amp; hold to confirm you are a human</p></div>
<script src="https://captcha.px-cdn.net/ns/captcha.js"></script>
</body></html>"#;

    const AKAMAI_REFERENCE: &str = r#"<html><head><title>Access Denied</title></head><body>
<h1>Access Denied</h1>
<p>You don't have permission to access "http://example.com/" on this server.</p>
<p>Reference #18.5f3d1e17.1700000000.1a2b3c4</p>
<script src="/sec-cpt/abc/def/ghi.js"></script>
</body></html>"#;

    const AWS_WAF_CAPTCHA: &str = r#"<html><head><title>Human Verification</title></head><body>
<div id="captcha-container" class="aws-waf-captcha"><p>Complete the security check to continue.</p></div>
<script src="https://abc123.token.awswaf.com/abc123/def456/challenge.js" defer></script>
</body></html>"#;

    const IMPERVA_BLOCK: &str = r#"<html><head><title>example.com</title></head><body>
<h1>Request unsuccessful. Incapsula incident ID: 601-0000001234-987654321-123456789</h1>
</body></html>"#;

    /// KYVELIX-WKA60: the Alibaba `x5sec` holding page **exactly as our engine
    /// is served it** (one polite fetch, WKA60: 2,057 B, status 200,
    /// `server: Tengine/AServer-Ingress`, `set-cookie: x5secdata=…`). The only
    /// script is inline in `<head>`, the body is empty and there is no cookie
    /// (`HttpOnly`), no `script[src]` and no widget id — i.e. **no JS-visible
    /// vendor evidence at all**. The `x5secdata` value is truncated.
    const ALIBABA_X5SEC_HOLDING: &str = r#"<html><head><script>sessionStorage.x5referer = window.location.href;var url = window.location.protocol + "//www.aliexpress.com///_____tmd_____/punish?x5secdata=xf9p8iuzw8oWh0YKgT4zv2N1-suG48Ze72NjNUxgQjnIovA8GoUvlDgg4clhOVVoZxDq9uB5LomGgMY2k&x5step=1";window.location.replace(url);window._config_ = {"action":"captcha","url":"https://www.aliexpress.com///_____tmd_____/punish?x5secdata=xf9p8iuzw8oWh0YKgT4zv2N1-suG48Ze72NjNUxgQjnIovA8GoUvlDgg4clhOVVoZxDq9uB5LomGgMY2k&x5step=1"};</script><!--rgv587_flag:sm--></head><body></body></html>"#;

    /// KYVELIX-WKA60: the `_____tmd_____/punish` page Chrome renders (WKA52
    /// chrome arm: 19 chars "Click to feedback >", 16 scripts, 1 reCAPTCHA
    /// iframe, `"action":"captcharecaptcha"`, slider widget).
    const ALIBABA_PUNISH_PAGE: &str = r#"<!doctype html><html><head><title></title></head><body>
<div id="feedback">Click to feedback &gt;</div>
<div id="nc_1_wrapper" class="nc-container"><div class="nc_1_n1z">Slide to verify</div></div>
<script>window._config_ = {"action":"captcharecaptcha","HOST":"www.aliexpress.com"};</script>
<script src="https://g.alicdn.com/alilog/mlog/aplus_v2.js"></script>
<script src="https://www.google.com/recaptcha/enterprise/anchor?ar=1&amp;k=6LcsZOwpAAAAAFfDsdu7pUv7GeN"></script>
<iframe src="https://www.google.com/recaptcha/enterprise/anchor?ar=1&amp;k=6LcsZOwpAAAAAFfDsdu7pUv7GeN"></iframe>
</body></html>"#;

    /// The punish endpoint Chrome lands on (query value truncated).
    const ALIBABA_PUNISH_URL: &str = "https://www.aliexpress.com///_____tmd_____/punish?x5secdata=xf9p8iuzw8oWh0YKgT4zv2N1&x5step=1";

    /// A genuinely empty search result: the wording IS the content.
    const EMPTY_SEARCH_RESULT: &str = r#"<html><head><title>Search results</title></head><body>
<h1>Search</h1><p>No results found for "widget". Try a different query or browse the categories.</p>
<form><input name="q"></form>
</body></html>"#;

    /// A real article: long text, real navigation, real headings.
    const REAL_ARTICLE: &str = r#"<html><head><title>How HTTP caching works</title></head><body>
<nav><a href="/"> home</a><a href="/blog">blog</a><a href="/about">about</a><a href="/rss">rss</a></nav>
<article><h1>How HTTP caching works</h1>
<p>A cache stores a copy of a response so a later request can be served without going back to the origin. The rules that decide whether a stored response may be reused are defined by freshness, validation and the request method.</p>
<p>Freshness is a lifetime: the number of seconds a response may be served from cache without revalidation. It comes from the cache-control max-age directive, or from an expires header, or heuristically from the last-modified header when neither is present.</p>
<p>Validation is the fallback. When a cached response is stale the client may ask the origin to confirm it is still good, with if-none-match against the stored etag or if-modified-since against the stored last-modified date. A 304 reply refreshes the stored metadata without resending the body.</p>
<p>Shared caches add two more constraints: a response marked private may only be stored by one user agent, and a response marked no-store may not be written to disk at all. Proxies must also honour vary, which widens the cache key by the listed request headers.</p>
<h2>Why it matters for a scraper</h2>
<p>Conditional requests make a polite crawler cheaper than a naive one: a 304 costs a header round trip instead of a body, and it also tells you the page did not change, which is exactly the signal a change detector needs. Combine it with a cache-control request directive to bound staleness.</p>
</article>
<h2>Conditional requests in practice</h2>
<p>A conditional GET is a request that carries a validator, either an entity tag from an earlier response or a date taken from its last modified header. The origin compares the validator against the current representation and answers with a body when it changed, or with an empty 304 when it did not. The 304 still refreshes the stored metadata: the new date, the new entity tag and the new freshness lifetime all replace the old ones, so a client that keeps validating stays current without ever refetching the bytes.</p>
<p>There are three ways a response becomes stale. The first is the expiry of a freshness lifetime the origin chose. The second is an explicit invalidation, a request that changed the resource, which forces every stored copy to be considered stale even if its lifetime has not run out. The third is the absence of any freshness information at all: a response with no cache control and no expiry header has only a heuristic lifetime, and a client may choose to revalidate it on every use rather than guess.</p>
<p>Intermediaries complicate the picture because they are allowed to store and reuse responses on behalf of many clients. The cache key normally covers the method and the target uri, and the vary header widens it by request headers such as accept-encoding or accept-language, which is why a compressed and an uncompressed representation never share an entry. A shared cache must also refuse to store a response marked private, and it must not store a response marked no-store under any circumstances, because those directives are the origin's statement about who may keep a copy.</p>
<p>Revalidation is where the costs show up. A naive crawler refetches every page on a schedule and pays the full body every time. A conditional crawler pays one request header and, for unchanged pages, receives a nearly empty reply. On a corpus of a few thousand pages with a low change rate the saving is an order of magnitude in bytes, and the latency profile is better too, because the origin does not need to serialise a body it knows the client already holds.</p>
<h2>Measuring the effect</h2>
<p>To see the difference, count bytes on the wire and conditions evaluated rather than requests issued. A run that revalidates a thousand unchanged pages moves a few hundred kilobytes of headers and almost no bodies; the same run without validators moves the bodies of every page in the corpus. The second number is what a bandwidth budget notices, and it is also what makes a crawler visible, because a burst of full body transfers looks exactly like a scraper that ignores cache semantics.</p>
<footer><a href="/privacy">privacy</a><a href="/terms">terms</a></footer>
<script src="/static/app.js"></script>
</body></html>"#;

    /// A short but genuinely legitimate page: 900-odd chars of real prose, one
    /// navigation link (the shape of `example.com`, 917 chars in the corpus).
    const SHORT_LEGIT: &str = r#"<html><head><title>Example Domain</title></head><body>
<div><h1>Example Domain</h1>
<p>This domain is for use in illustrative examples in documents. You may use this domain in literature without prior coordination or asking for permission.</p>
<p>More information about this domain is available at the IANA-managed reserved domain registry, which documents the reserved example domains and the RFC that defines them for documentation and test suites.</p>
<p>Reserved example domains are documented in RFC 2606 and RFC 6761 so that documentation, test suites and illustrative code can use stable names without colliding with any real registration. The three top level names reserved for this purpose are example, invalid and test, and the second level name example.com is delegated for exactly the same reason. The registry also explains why queries against these names should not resolve to anything useful in production traffic.</p>
<p><a href="https://www.iana.org/domains/example">More information...</a></p>
</div>
</body></html>"#;

    // ------------------------------ vendor positives -----------------------

    #[test]
    fn cloudflare_managed_challenge_200_shell_is_named() {
        let f = page(
            CF_MANAGED_CHALLENGE,
            200,
            "__cf_bm=abc123; cf_chl_2=0f1e; cf_chl_prog=x11",
        );
        assert_eq!(detect(&f).as_deref(), Some("waf:cloudflare-challenge"));
        assert_eq!(
            detect_block(&f).as_deref(),
            Some("waf:cloudflare-challenge")
        );
        let v = classify_page(&f);
        assert!(v.blocked, "{:?}", v);
        assert!(!v.ready, "a challenge shell is never extracted");
        assert!(
            !content_evidence(&f),
            "0-text shell must not count as content"
        );
        // The reason is the vendor, not the wording keyword.
        assert!(!detect_block(&f).unwrap().starts_with("text-keyword:"));
    }

    #[test]
    fn cloudflare_zero_text_shell_is_named() {
        // `200` + no readable body + challenge bundle: the shape that used to
        // be reported as `txt=0` and silently produced no text.
        let f = page(CF_ZERO_TEXT_SHELL, 200, "__cf_bm=abc123");
        assert_eq!(f.text_len, 0, "fixture must have no visible text");
        assert_eq!(detect(&f).as_deref(), Some("waf:cloudflare-challenge"));
    }

    #[test]
    fn datadome_captcha_delivery_is_named() {
        let f = page(
            DATADOME_CHALLENGE,
            200,
            "datadome=xyz789; dd_cookie_test_9=1",
        );
        assert_eq!(detect(&f).as_deref(), Some("waf:datadome"));
        assert!(classify_page(&f).blocked);
    }

    #[test]
    fn perimeterx_px_captcha_is_named() {
        let f = page(PX_CAPTCHA, 200, "_px3=abc; _pxhd=def; pxcts=1700000000");
        assert_eq!(detect(&f).as_deref(), Some("waf:px"));
    }

    #[test]
    fn akamai_reference_18_is_named_even_on_403() {
        // Akamai's block is a 403 whose body carries "Reference #18." — the
        // vendor must survive the refusal status.
        let f = page(
            AKAMAI_REFERENCE,
            403,
            "_abck=abc~0~1; bm_sz=def; ak_bmsc=ghi",
        );
        assert_eq!(detect_block(&f).as_deref(), Some("waf:akamai"));
        // Same body with a 200 still names the vendor.
        let f200 = page(AKAMAI_REFERENCE, 200, "_abck=abc~0~1");
        assert_eq!(detect_block(&f200).as_deref(), Some("waf:akamai"));
    }

    #[test]
    fn aws_waf_captcha_is_named_but_silent_challenge_is_not() {
        let f = page(AWS_WAF_CAPTCHA, 200, "aws-waf-token=eyJhbGciOi.abc.def");
        assert_eq!(detect(&f).as_deref(), Some("waf:aws-waf"));

        // A normal page that runs the AWS WAF silent challenge: token cookie +
        // `challenge.js` on real content. Not a block.
        let mut real = page(REAL_ARTICLE, 200, "aws-waf-token=eyJhbGciOi.abc.def");
        real.waf.scripts = script_urls(
            "/static/app.js https://abc123.token.awswaf.com/abc123/def456/challenge.js",
        );
        assert!(!waf_shell(&real), "fixture must have real content");
        assert_eq!(detect(&real), None);
        assert_eq!(detect_block(&real), None);
    }

    #[test]
    fn imperva_incapsula_incident_is_named() {
        let f = page(
            IMPERVA_BLOCK,
            200,
            "visid_incap_123=abc; incap_ses_456=def; nlbi_789=ghi",
        );
        assert_eq!(detect(&f).as_deref(), Some("waf:imperva"));
        assert!(classify_page(&f).blocked);
    }

    // ------------------------ KYVELIX-WKA60: Alibaba x5sec ----------------

    /// The response header is the only vendor evidence our engine keeps: the
    /// holding page's `set-cookie: x5secdata=…` on a 0-text `200` names the
    /// vendor (a header is corroborating on a content page, decisive on a
    /// text-less one).
    #[test]
    fn alibaba_x5sec_holding_page_is_named_from_the_response_header() {
        let f = page(ALIBABA_X5SEC_HOLDING, 200, "");
        assert_eq!(f.text_len, 0, "the holding page has an empty body");
        assert!(
            f.waf.is_empty(),
            "no JS-visible evidence at all (head-only script, HttpOnly cookie)"
        );
        // Without the wire headers there is nothing to attribute…
        assert_eq!(detect(&f), None);
        // …with them the vendor is named.
        let f = with_headers(
            f,
            &[
                ("set-cookie", "x5secdata=xf9p8iuzw8oWh0YKgT4zv2N1; Path=/"),
                ("server", "Tengine/AServer-Ingress"),
            ],
        );
        assert_eq!(detect(&f).as_deref(), Some("waf:alibaba-x5sec"));
        assert_eq!(detect_block(&f).as_deref(), Some("waf:alibaba-x5sec"));
        let v = classify_final(&f);
        assert!(v.blocked, "{:?}", v);
        assert!(!v.ready);
    }

    /// The evidence-free case — the one WKA52 hit — is caught by the post-run
    /// silent rule, never reported as an empty successful scrape.
    #[test]
    fn alibaba_x5sec_holding_page_without_headers_is_a_silent_block() {
        let f = page(ALIBABA_X5SEC_HOLDING, 200, "");
        assert_eq!(detect(&f), None, "no evidence to name a vendor with");
        // Mid-wait this is not terminal (the shell could still redirect and
        // render)…
        assert!(!classify_page(&f).blocked);
        assert!(!classify_page(&f).ready);
        // …but the post-run verdict is a named failure, not an empty success.
        assert_eq!(
            crate::waf::silent_block(&f).as_deref(),
            Some("silent-block:200-empty")
        );
        let v = classify_final(&f);
        assert!(v.blocked, "{:?}", v);
        assert_eq!(v.block_reason.as_deref(), Some("silent-block:200-empty"));
        assert!(!v.ready);
        assert!(!content_evidence(&f));
    }

    /// Chrome's shape: punish URL + slider widget + "Click to feedback" + the
    /// `x5secdata` cookie. Several independent classes, so the vendor is named.
    #[test]
    fn alibaba_punish_page_is_named_from_url_widget_and_phrase() {
        let f = page(ALIBABA_PUNISH_PAGE, 200, "x5secdata=abc123");
        let f = with_url(f, ALIBABA_PUNISH_URL);
        assert_eq!(detect(&f).as_deref(), Some("waf:alibaba-x5sec"));
        assert_eq!(detect_block(&f).as_deref(), Some("waf:alibaba-x5sec"));
        let (_, classes) = evidence(&f)
            .into_iter()
            .find(|(r, _)| *r == "waf:alibaba-x5sec")
            .expect("alibaba evidence");
        assert!(classes.phrase, "click to feedback");
        assert!(classes.dom, "nc_1_wrapper");
        assert!(classes.url, "_____tmd_____/punish");
        assert!(classes.cookie, "x5secdata");
        assert!(classes.count() >= 2);
    }

    /// The punish endpoint as the document URL, with no text at all: decisive
    /// on its own (`is_block`'s text-less arm), which is how a redirect-following
    /// engine names the vendor without headers or cookies.
    #[test]
    fn alibaba_punish_url_alone_on_a_textless_page_blocks() {
        let f = page(ALIBABA_X5SEC_HOLDING, 200, "");
        let f = with_url(f, ALIBABA_PUNISH_URL);
        assert_eq!(detect(&f).as_deref(), Some("waf:alibaba-x5sec"));
    }

    /// Alibaba's analytics/CDN half is on every page it serves: telemetry. The
    /// `x5secdata` cookie is decisive only on a text-less page, never alone on
    /// real content.
    #[test]
    fn alibaba_telemetry_on_a_real_page_is_not_a_block() {
        let mut f = page(REAL_ARTICLE, 200, "x5secdata=abc");
        f.waf.scripts = script_urls(
            "/static/app.js https://g.alicdn.com/alilog/mlog/aplus_v2.js https://g.alicdn.com/umid/um.js",
        );
        f.waf.dom_tokens.push("baxia".to_string());
        let f = with_url(f, "https://www.aliexpress.com/item/1005006.html");
        assert!(content_evidence(&f));
        assert_eq!(detect(&f), None, "one cookie class on real content");
        assert_eq!(crate::waf::silent_block(&f), None);
        assert!(!classify_final(&f).blocked);

        // Pure telemetry (no x5sec cookie at all) on a short real page.
        let mut short = page(SHORT_LEGIT, 200, "");
        short.waf.scripts = script_urls(
            "https://g.alicdn.com/alilog/mlog/aplus_v2.js https://g.alicdn.com/umid/um.js",
        );
        assert_eq!(detect(&short), None);
        assert!(!classify_final(&short).blocked);
        assert!(content_evidence(&short));
    }

    // ---------------------- KYVELIX-WKA60: silent block -------------------

    /// A genuinely empty page whose wording IS the content ("no results") is
    /// not a silent block: it has more than [`SILENT_MAX_TEXT`] chars.
    #[test]
    fn legitimately_empty_search_result_is_not_a_silent_block() {
        let f = page(EMPTY_SEARCH_RESULT, 200, "");
        assert!(f.text_len > SILENT_MAX_TEXT, "text_len = {}", f.text_len);
        assert_eq!(crate::waf::silent_block(&f), None);
        let v = classify_final(&f);
        assert!(!v.blocked, "{:?}", v);
        assert_eq!(detect(&f), None);
        // It is still not "extracted" by the 200-char gate, but it is not a
        // block either — the operator sees a real page with real wording.
        assert!(!v.ready);
    }

    /// A tiny page with one analytics script and real prose is not
    /// script-dominated: 1 script, 17 chars of visible text.
    #[test]
    fn tiny_legit_page_with_one_script_is_not_a_silent_block() {
        let f = page(
            r#"<html><head><title>Status</title></head><body><p>Nothing here yet.</p><script src="/app.js"></script></body></html>"#,
            200,
            "",
        );
        assert_eq!(f.scripts, 1);
        assert!(f.text_len > 0 && f.text_len <= SILENT_MAX_TEXT);
        assert_eq!(crate::waf::silent_block(&f), None);
        assert!(!classify_final(&f).blocked);
    }

    /// A challenge *script* on a page with real content is never a block —
    /// neither vendor-classified nor silently.
    #[test]
    fn challenge_script_with_real_content_is_not_a_silent_block() {
        let mut f = page(REAL_ARTICLE, 200, "");
        f.waf.scripts = script_urls("/static/app.js https://abc.token.awswaf.com/abc/challenge.js");
        assert_eq!(crate::waf::silent_block(&f), None);
        assert_eq!(detect(&f), None);
        assert!(!classify_final(&f).blocked);
    }

    /// Nothing at all (0 text, 0 scripts) is not attributable: a refusal status
    /// owns the reason, and an empty document with no script is not evidence of
    /// a challenge.
    #[test]
    fn empty_document_without_a_script_or_status_is_not_flagged() {
        let f = page(
            "<html><head><title>Blank</title></head><body></body></html>",
            200,
            "",
        );
        assert_eq!(f.scripts, 0);
        assert_eq!(crate::waf::silent_block(&f), None);
        let f403 = page(ALIBABA_X5SEC_HOLDING, 403, "");
        assert_eq!(crate::waf::silent_block(&f403), None, "not a 200");
        assert_eq!(detect_block(&f403).as_deref(), Some("http-status-403"));
    }

    // ------------------------------ false positives ------------------------

    #[test]
    fn real_content_page_with_cloudflare_beacon_is_extracted() {
        // The page loads Cloudflare's JS-detection beacon, carries `__cf_bm`
        // and the `cf-ray` header, and has a `cf-`-prefixed element. It is a
        // real article: content evidence, zero vendor classes, not blocked.
        let mut f = page(REAL_ARTICLE, 200, "__cf_bm=abc123; __cfruid=xyz");
        f.waf.scripts =
            script_urls("/static/app.js /cdn-cgi/challenge-platform/scripts/jsd/main.js");
        f.waf.dom_tokens.push("cf-something".to_string());
        let f = with_headers(
            f,
            &[
                ("cf-ray", "8a1bcd-SJC"),
                ("cf-cache-status", "HIT"),
                ("server", "cloudflare"),
            ],
        );
        assert!(content_evidence(&f));
        assert_eq!(detect(&f), None, "telemetry beacon is not a block");
        assert_eq!(detect_block(&f), None);
        let v = classify_page(&f);
        assert!(!v.blocked, "{:?}", v);
        assert!(v.ready, "real content must still count as extracted");
    }

    #[test]
    fn short_legit_page_with_beacon_still_counts_as_extracted() {
        // example.com-shaped page (one link, ~900 chars) behind Cloudflare with
        // the beacon injected: the narrowest false-positive trap.
        let mut f = page(SHORT_LEGIT, 200, "__cf_bm=abc123");
        f.waf.scripts = script_urls("/cdn-cgi/challenge-platform/scripts/jsd/main.js");
        let f = with_headers(f, &[("cf-ray", "8a1bcd-SJC")]);
        assert!(f.text_len >= 800, "fixture text_len = {}", f.text_len);
        assert_eq!(detect(&f), None);
        assert!(content_evidence(&f), "short legit page is content");
        let v = classify_page(&f);
        assert!(!v.blocked);
        assert!(v.ready, "example.com-shaped page must be extracted");
    }

    #[test]
    fn telemetry_halves_are_not_classes_for_any_vendor() {
        // Documented telemetry infrastructure on an otherwise clean short page.
        let page_with = |cookie: &str, script: &str| {
            let mut f = page(SHORT_LEGIT, 200, cookie);
            f.waf.scripts = script_urls(script);
            f
        };
        let cases = [
            (
                "__cf_bm=1",
                "/cdn-cgi/challenge-platform/scripts/jsd/main.js",
            ),
            ("datadome=1; dd_s=2", "https://js.datadome.co/tags.js"),
            (
                "_px3=1; _pxhd=2; _pxvid=3",
                "https://client.perimeterx.net/PXabc/main.min.js",
            ),
            (
                "_abck=1~0~1; bm_sz=2; ak_bmsc=3",
                "https://example.com/akam/13/9f8e7d",
            ),
            (
                "aws-waf-token=eyJ",
                "https://abc.token.awswaf.com/abc/sdk.js",
            ),
            (
                "visid_incap_1=a; incap_ses_2=b; nlbi_3=c",
                "https://example.com/_Incapsula_Resource?SWJIYLWA=719d34d31c8e3a6e3ffb6c7c9e",
            ),
        ];
        for (cookie, script) in cases {
            let f = page_with(cookie, script);
            assert_eq!(detect(&f), None, "telemetry only: {cookie} / {script}");
            assert_eq!(
                detect_block(&f),
                None,
                "telemetry only: {cookie} / {script}"
            );
            assert!(content_evidence(&f), "real content must survive: {cookie}");
        }
    }

    #[test]
    fn single_class_never_blocks() {
        // One vendor class is telemetry-shaped by definition: prove it for the
        // two classes that are easiest to over-read (script and cookie).
        let mut script_only = page(CF_ZERO_TEXT_SHELL, 200, "");
        script_only.waf.dom_tokens.clear();
        script_only.text_len = 120;
        // No dom token, no cookie: only the challenge script -> not enough.
        assert_eq!(detect(&script_only), None);

        let mut cookie_only = page(SHORT_LEGIT, 200, "cf_chl_2=abc");
        cookie_only.waf.scripts.clear();
        cookie_only.waf.dom_tokens.clear();
        assert_eq!(detect(&cookie_only), None);
    }

    #[test]
    fn plain_403_without_a_waf_body_keeps_the_status_reason() {
        let f = page(
            "<html><head><title>Forbidden</title></head><body><h1>Forbidden</h1><p>You do not have access to /admin.</p></body></html>",
            403,
            "",
        );
        assert_eq!(detect(&f), None);
        assert_eq!(detect_block(&f).as_deref(), Some("http-status-403"));
    }

    #[test]
    fn long_page_with_waf_vendor_dom_is_never_a_block() {
        // A long article whose markup happens to include a vendor-named node
        // and the challenge script: the shell gate (>4,000 chars / >10 links)
        // keeps it out of vendor classification entirely.
        let mut f = page(REAL_ARTICLE, 200, "cf_chl_2=abc");
        f.waf.scripts = script_urls("/cdn-cgi/challenge-platform/h/b/orchestrate/chl_page/v1");
        f.waf.dom_tokens.push("challenge-form".to_string());
        assert!(
            f.text_len > WAF_SHELL_MAX_TEXT,
            "fixture text_len = {}",
            f.text_len
        );
        assert_eq!(detect(&f), None);
        assert_eq!(detect_block(&f), None);
    }

    // ------------------------------ regressions ----------------------------

    #[test]
    fn non_vendor_interstitials_keep_their_w711a_reason() {
        // The Amazon 142-char "continue shopping" gate has no vendor signal.
        let f = page(
            "<html><head><title>Amazon.com</title></head><body><p>To discuss automated access to Amazon data please contact api-services-support@amazon.com. Please click the button below to continue shopping.</p></body></html>",
            200,
            "",
        );
        assert_eq!(detect(&f), None);
        assert_eq!(
            detect_block(&f).as_deref(),
            Some("interstitial:continue shopping")
        );
    }

    /// The CLI port path (`detect_parts`) must be the same classifier as the
    /// testkit path (`detect`), and must carry the shell gate itself.
    #[test]
    fn detect_matches_the_dependency_free_entry_point() {
        let f = page(CF_MANAGED_CHALLENGE, 200, "cf_chl_2=abc");
        assert_eq!(
            detect(&f),
            detect_parts(&f.title, &f.sample, f.text_len, f.links, &f.waf)
        );
        // Oversized / link-rich pages are excluded inside detect_parts too.
        assert_eq!(
            detect_parts("Access to this page has been denied", "x", 9_000, 0, &f.waf),
            None
        );
        assert_eq!(
            detect_parts("Access to this page has been denied", "x", 200, 40, &f.waf),
            None
        );
    }

    /// The exclusions in the table are the false-positive defence, so they are
    /// asserted, not just documented: nothing declared as telemetry may also
    /// appear in a decisive class.
    #[test]
    fn declared_telemetry_is_never_decisive() {
        for sig in VENDOR_SIGNATURES {
            for t in sig.telemetry {
                assert!(
                    !sig.cookie_prefixes.iter().any(|c| c == t),
                    "{}: telemetry {t} listed as a decisive cookie",
                    sig.reason
                );
                assert!(
                    !sig.challenge_scripts.iter().any(|c| c == t),
                    "{}: telemetry {t} listed as a challenge script",
                    sig.reason
                );
                assert!(
                    !sig.header_markers.iter().any(|c| c == t),
                    "{}: telemetry {t} listed as a header marker",
                    sig.reason
                );
            }
        }
    }

    #[test]
    fn reason_namespace_is_stable() {
        assert_eq!(
            reasons(),
            vec![
                "waf:cloudflare-challenge",
                "waf:datadome",
                "waf:px",
                "waf:akamai",
                "waf:aws-waf",
                "waf:imperva",
                "waf:alibaba-x5sec",
            ]
        );
        // Every reason is namespaced, so a report can group by prefix.
        assert!(reasons().iter().all(|r| r.starts_with("waf:")));
    }

    #[test]
    fn evidence_reports_the_classes_it_used() {
        let f = page(CF_MANAGED_CHALLENGE, 200, "cf_chl_2=abc");
        let e = evidence(&f);
        let (reason, classes) = e
            .iter()
            .find(|(r, _)| *r == "waf:cloudflare-challenge")
            .expect("cloudflare evidence");
        assert_eq!(*reason, "waf:cloudflare-challenge");
        assert!(classes.phrase && classes.dom && classes.script && classes.cookie && classes.body);
        assert!(classes.count() >= 2);
    }

    #[test]
    fn parsers_normalise_probe_output() {
        assert_eq!(
            cookie_names("__cf_bm=abc; cf_chl_2=0f1e;  CF_CHL_PROG=x11"),
            vec!["__cf_bm", "cf_chl_2", "cf_chl_prog"]
        );
        assert_eq!(cookie_names(""), Vec::<String>::new());
        assert_eq!(
            script_urls("/a.js HTTPS://CT.CAPTCHA-DELIVERY.COM/c.js"),
            vec!["/a.js", "https://ct.captcha-delivery.com/c.js"]
        );
        assert_eq!(
            header_lines([("CF-Mitigated", "challenge")]),
            vec!["cf-mitigated: challenge".to_string()]
        );
        assert!(WafSignals::default().is_empty());
    }

    #[test]
    fn response_header_marker_counts_as_a_class() {
        // `cf-mitigated: challenge` is Cloudflare's own "I served a challenge"
        // header. The discipline is uniform: it corroborates, it is not
        // decisive alone (no single class is).
        let mut f = page(CF_ZERO_TEXT_SHELL, 200, "");
        f.waf.dom_tokens.clear();
        f.text_len = 200;
        // The challenge script stays: script + header = two classes.
        let f = with_headers(f, &[("cf-mitigated", "challenge")]);
        assert_eq!(detect(&f).as_deref(), Some("waf:cloudflare-challenge"));

        // Header alone on a content-shaped page is not enough.
        let mut alone = page(SHORT_LEGIT, 200, "");
        alone.waf.scripts.clear();
        alone.waf.dom_tokens.clear();
        let alone = with_headers(alone, &[("cf-mitigated", "challenge")]);
        assert_eq!(detect(&alone), None);
    }

    #[test]
    fn probe_expression_carries_the_waf_evidence_fields() {
        let expr = crate::scrape::page_facts_expr();
        for needle in [
            "cookies",
            "dom_tokens",
            "script[src]",
            "document.cookie",
            // WKA60: the document URL is evidence (punish endpoint).
            "location.href",
            "url: wurl",
        ] {
            assert!(expr.contains(needle), "probe expression missing {needle}");
        }
        // BOTH return branches must carry the evidence block. The cheap path
        // (raw textContent < 120 chars) is exactly the 0-text challenge shell
        // this classifier exists for, so missing it there would be the bug.
        assert_eq!(
            expr.matches("waf: {").count(),
            2,
            "each of the two JSON return branches must emit the waf block"
        );
    }

    #[test]
    fn parse_page_facts_reads_the_waf_block_and_tolerates_its_absence() {
        let reply = serde_json::json!({ "result": { "value": {
            "title": "Just a moment...", "text_len": 240, "links": 0, "headings": 1,
            "scripts": 2, "captcha_hits": 0, "challenge_hits": 0, "status": 200,
            "sample": "checking if the site connection is secure",
            "waf": { "cookies": "cf_chl_2=0f1e", "scripts": "/cdn-cgi/challenge-platform/h/b/orchestrate/chl_page/v1",
                     "dom_tokens": "challenge-form challenge-running" } } } });
        let f = crate::scrape::parse_page_facts(&reply).expect("facts");
        assert_eq!(f.waf.cookies, vec!["cf_chl_2".to_string()]);
        assert_eq!(
            f.waf.dom_tokens,
            vec!["challenge-form", "challenge-running"]
        );
        assert_eq!(detect(&f).as_deref(), Some("waf:cloudflare-challenge"));

        // An older probe without `waf` parses as before (empty evidence).
        let legacy = serde_json::json!({ "result": { "value": {
            "title": "T", "text_len": 1200, "links": 3, "headings": 2, "scripts": 1,
            "captcha_hits": 0, "challenge_hits": 0, "status": 200, "sample": "hello" } } });
        let f = crate::scrape::parse_page_facts(&legacy).expect("facts");
        assert!(f.waf.is_empty());

        // KYVELIX-WKA60: the URL evidence round-trips through the parser
        // (upper-case in the reply, matched lower-case) and names the vendor
        // on a text-less page.
        let with_url = serde_json::json!({ "result": { "value": {
            "title": "", "text_len": 0, "links": 0, "headings": 0, "scripts": 1,
            "captcha_hits": 0, "challenge_hits": 0, "status": 200, "sample": "",
            "waf": { "cookies": "", "scripts": "", "dom_tokens": "",
                     "url": "https://www.aliexpress.com///_____TMD_____/punish?x5secdata=abc&x5step=1" } } } });
        let f = crate::scrape::parse_page_facts(&with_url).expect("facts");
        assert_eq!(
            f.waf.url,
            "https://www.aliexpress.com///_____tmd_____/punish?x5secdata=abc&x5step=1"
        );
        assert_eq!(detect(&f).as_deref(), Some("waf:alibaba-x5sec"));
        assert!(classify_final(&f).blocked);
    }
}
