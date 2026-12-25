//! KYVELIX-WKA42 (port of testkit `waf.rs`, WKA43 + WKA60) — WAF/vendor block
//! reasons for the `kyvelix scrape` CLI.
//!
//! The scrape CLI does not link the testkit harness, so the classifier is
//! copied here verbatim (dependency-free apart from the whitespace folder) and
//! driven through two entry points that take plain arguments instead of
//! testkit's `PageFacts`:
//!
//! * [`detect_parts`] — vendor challenge detection (`waf:cloudflare-challenge`,
//!   `waf:datadome`, `waf:px`, `waf:akamai`, `waf:aws-waf`, `waf:imperva`,
//!   `waf:alibaba-x5sec`). Runs **before** the generic status/keyword rules so
//!   an Akamai 403 "Reference #18." is named after its vendor instead of
//!   `http-status-403`.
//! * [`silent_block_parts`] — the evidence-free `silent-block:200-empty` rule
//!   (a `200` with no readable text whose DOM is a challenge shell or
//!   script-dominated). Applied **once, after the extraction deadline** — never
//!   during a readiness poll, where `blocked` is terminal and would stop a
//!   hydrating SPA.
//!
//! Discipline is unchanged from testkit: a vendor-unique phrase on a shell
//! page, two independent evidence classes, a challenge widget (or challenge
//! endpoint URL) on a widget-only page, or challenge evidence on a text-less
//! page. Infrastructure that every visitor sees (`__cf_bm`, `_abck`, `aplus`,
//! `aws-waf-token`, …) is declared per vendor in `telemetry` and is never a
//! class on its own.
//!
//! The module is a faithful copy of testkit's, so it keeps the full public
//! surface (`reasons`, `header_lines`, `WafSignals::is_empty`, the `telemetry`
//! column) even though the CLI drives only [`detect_parts`] and
//! [`silent_block_parts`].
#![allow(dead_code)]

use super::block::fold as folded;

/// One vendor's challenge fingerprints.
#[derive(Debug, Clone, Copy)]
pub struct VendorSignature {
    /// Short vendor key (`"cloudflare"`), used in the reason string.
    pub vendor: &'static str,
    /// Stable reason emitted by [`detect_parts`].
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



/// The declared reason strings, in priority order (used by reports/tests).
pub fn reasons() -> Vec<&'static str> {
    VENDOR_SIGNATURES.iter().map(|s| s.reason).collect()
}

/// KYVELIX-WKA60: visible text at or below this is "no usable body" for the
/// post-run silent-block rule.
pub const SILENT_MAX_TEXT: usize = WAF_NO_TEXT;

/// KYVELIX-WKA60: the single stable reason for an evidence-free silent block.
pub const SILENT_REASON: &str = "silent-block:200-empty";



/// [`silent_block`] equivalent for a caller that does not link testkit (the `kyvelix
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

    fn sig(reason: &str) -> &'static VendorSignature {
        VENDOR_SIGNATURES
            .iter()
            .find(|s| s.reason == reason)
            .unwrap_or_else(|| panic!("no vendor row for {reason}"))
    }

    #[test]
    fn every_vendor_has_a_namespaced_reason_and_telemetry_exclusions() {
        let reasons = reasons();
        assert_eq!(reasons.len(), 7, "WKA43/WKA60 vendor set: {reasons:?}");
        for r in &reasons {
            assert!(r.starts_with("waf:"), "{r} must be namespaced");
        }
        for want in [
            "waf:cloudflare-challenge",
            "waf:datadome",
            "waf:px",
            "waf:akamai",
            "waf:aws-waf",
            "waf:imperva",
            "waf:alibaba-x5sec",
        ] {
            assert!(reasons.contains(&want), "missing vendor {want}");
            // Infrastructure every visitor sees must be declared, never a class.
            assert!(
                !sig(want).telemetry.is_empty(),
                "{want} must declare its telemetry half"
            );
        }
    }

    #[test]
    fn vendor_phrase_on_a_shell_names_the_vendor() {
        let signals = WafSignals::default();
        let got = detect_parts(
            "Just a moment...",
            "enable javascript and cookies to continue",
            120,
            0,
            &signals,
        );
        assert_eq!(got.as_deref(), Some("waf:cloudflare-challenge"));
        // Akamai's 403 interstitial body.
        let got = detect_parts(
            "Access Denied",
            "the requested url was rejected. reference #18.abc123",
            300,
            1,
            &signals,
        );
        assert_eq!(got.as_deref(), Some("waf:akamai"));
    }

    #[test]
    fn alibaba_names_from_the_punish_url_or_a_wire_header() {
        let waf = WafSignals {
            url: "https://x.test/_____tmd_____/punish?x5secdata=abc&x5step=1".to_string(),
            ..WafSignals::default()
        };
        assert_eq!(
            detect_parts("", "", 0, 0, &waf).as_deref(),
            Some("waf:alibaba-x5sec")
        );
        let waf = WafSignals {
            headers: header_lines([("set-cookie", "x5secdata=abc; Path=/")]),
            ..WafSignals::default()
        };
        assert_eq!(
            detect_parts("", "", 0, 0, &waf).as_deref(),
            Some("waf:alibaba-x5sec")
        );
    }

    /// WKA43 discipline: one infrastructure class on a content page is never a
    /// block (the telemetry half), and a real article is never re-classified.
    #[test]
    fn a_single_infrastructure_class_never_blocks_content() {
        let waf = WafSignals {
            cookies: vec!["__cf_bm".to_string()],
            ..WafSignals::default()
        };
        let body = "Real article text that merely sits behind a CDN. ".repeat(20);
        assert_eq!(detect_parts("News", &body, 863, 1, &waf), None);
        // Same page, no evidence at all.
        assert_eq!(detect_parts("News", &body, 863, 1, &WafSignals::default()), None);
    }

    #[test]
    fn silent_block_needs_a_200_and_no_readable_text() {
        // 200 + 0 text + one script + no links/headings: hold page.
        assert_eq!(
            silent_block_parts(200, 0, 0, 0, 1, 0, 0).as_deref(),
            Some(SILENT_REASON)
        );
        // Script-dominated shell.
        assert_eq!(
            silent_block_parts(200, 12, 0, 0, 4, 0, 0).as_deref(),
            Some(SILENT_REASON)
        );
        // Challenge widget.
        assert_eq!(
            silent_block_parts(200, 0, 0, 0, 0, 0, 1).as_deref(),
            Some(SILENT_REASON)
        );
        // Negatives: visible wording, a real page, links/headings, non-200,
        // and a text-less page with no scripts at all.
        assert_eq!(silent_block_parts(200, 85, 0, 1, 0, 0, 0), None);
        assert_eq!(silent_block_parts(200, 863, 1, 3, 2, 0, 0), None);
        assert_eq!(silent_block_parts(200, 0, 2, 0, 4, 0, 0), None);
        assert_eq!(silent_block_parts(200, 0, 0, 2, 4, 0, 0), None);
        assert_eq!(silent_block_parts(403, 0, 0, 0, 4, 0, 0), None);
        assert_eq!(silent_block_parts(0, 0, 0, 0, 4, 0, 0), None);
        assert_eq!(silent_block_parts(200, 0, 0, 0, 0, 0, 0), None);
    }

    #[test]
    fn signal_parsers_split_and_lowercase() {
        assert_eq!(
            cookie_names("A=1; __cf_bm=2; x5secdata=3"),
            vec!["a", "__cf_bm", "x5secdata"]
        );
        assert_eq!(
            script_urls("https://X.TEST/A.js  https://y.test/b.js"),
            vec!["https://x.test/a.js", "https://y.test/b.js"]
        );
        assert_eq!(dom_token_list("NC_1_n1z  x5sec"), vec!["nc_1_n1z", "x5sec"]);
        assert_eq!(
            header_lines([("Set-Cookie", "X5secdata=1")]),
            vec!["set-cookie: x5secdata=1"]
        );
        assert!(WafSignals::default().is_empty());
    }
}

/// KYVELIX-WKA42 drift guard: this module is a **copy** of `testkit::waf`, so
/// the two implementations can silently diverge (WKA43 and WKA60 both evolved
/// the signatures on 2026-12-25). `testkit` is a *dev-dependency only* — the
/// shipped `kyvelix` binary still links no harness (WKA39) — and this module
/// runs **both** implementations over one fixture table and requires identical
/// `reason` strings, identical `silent-block` decisions, and an identical
/// vendor list/order.
///
/// Follow-up (not this wave): extract the table + `detect_parts` /
/// `silent_block_parts` into a shared dependency-free crate so there is one
/// implementation.
#[cfg(test)]
mod drift_guard {
    use super::*;

    /// One page, described the way both probes describe it.
    struct Case {
        name: &'static str,
        title: &'static str,
        sample: &'static str,
        text_len: usize,
        links: usize,
        cookies: &'static str,
        scripts: &'static str,
        dom_tokens: &'static str,
        url: &'static str,
        headers: &'static [(&'static str, &'static str)],
    }

    impl Case {
        fn signals(&self) -> WafSignals {
            WafSignals {
                cookies: cookie_names(self.cookies),
                scripts: script_urls(self.scripts),
                dom_tokens: dom_token_list(self.dom_tokens),
                headers: header_lines(self.headers.iter().copied()),
                url: self.url.to_string(),
            }
        }

        fn testkit_signals(&self) -> testkit::waf::WafSignals {
            testkit::waf::WafSignals {
                cookies: testkit::waf::cookie_names(self.cookies),
                scripts: testkit::waf::script_urls(self.scripts),
                dom_tokens: testkit::waf::dom_token_list(self.dom_tokens),
                headers: testkit::waf::header_lines(self.headers.iter().copied()),
                url: self.url.to_string(),
            }
        }
    }

    const fn case(
        name: &'static str,
        title: &'static str,
        sample: &'static str,
        text_len: usize,
        links: usize,
    ) -> Case {
        Case {
            name,
            title,
            sample,
            text_len,
            links,
            cookies: "",
            scripts: "",
            dom_tokens: "",
            url: "",
            headers: &[],
        }
    }

    /// The seven vendor positives (phrase / script / URL / header driven) and
    /// the negatives: a legit short page, an empty search result, a real page
    /// that also loads a challenge script, and a 403 whose body names no vendor.
    fn vendor_cases() -> Vec<Case> {
        vec![
            case(
                "cf-phrase",
                "Just a moment...",
                "enable javascript and cookies to continue",
                120,
                0,
            ),
            Case {
                scripts: "/cdn-cgi/challenge-platform/h/b/orchestrate/managed/v1",
                ..case("cf-script-0text", "", "", 0, 0)
            },
            case(
                "datadome-phrase",
                "",
                "please verify you are a human",
                200,
                0,
            ),
            case("px-phrase", "", "press & hold to confirm", 150, 0),
            case(
                "akamai-phrase",
                "Access Denied",
                "the requested url was rejected. reference #18.1a2b",
                300,
                1,
            ),
            case("aws-phrase", "", "human verification", 180, 0),
            case(
                "imperva-phrase",
                "",
                "request unsuccessful. incapsula incident id: 123",
                150,
                0,
            ),
            Case {
                url: "https://x.test/_____tmd_____/punish?x5secdata=abc&x5step=1",
                ..case("alibaba-url", "", "", 0, 0)
            },
            Case {
                headers: &[("set-cookie", "x5secdata=abc; Path=/")],
                ..case("alibaba-header", "", "", 0, 0)
            },
            // Negatives.
            Case {
                cookies: "__cf_bm; __cfruid",
                scripts: "https://x.test/cdn-cgi/challenge-platform/scripts/jsd/main.js",
                ..case(
                    "telemetry-only",
                    "News",
                    "real article text from a site behind a cdn. ",
                    900,
                    1,
                )
            },
            case(
                "long-article-with-phrase",
                "",
                "enable javascript and cookies to continue",
                5_000,
                2,
            ),
            case("plain-403-body", "", "forbidden", 120, 0),
        ]
    }

    #[test]
    fn the_copy_and_testkit_name_the_same_vendor_for_every_fixture() {
        let cases = vendor_cases();
        assert_eq!(cases.len(), 12, "fixture table size changed");
        for c in &cases {
            let mine = detect_parts(c.title, c.sample, c.text_len, c.links, &c.signals());
            let theirs = testkit::waf::detect_parts(
                c.title,
                c.sample,
                c.text_len,
                c.links,
                &c.testkit_signals(),
            );
            assert_eq!(
                mine, theirs,
                "WAF drift on case '{}': kyvelix={:?} testkit={:?}",
                c.name, mine, theirs
            );
        }
        // Several positives must actually *be* positives, so a table that
        // silently stops firing cannot pass this test vacuously.
        let vendors: Vec<Option<String>> = cases
            .iter()
            .map(|c| detect_parts(c.title, c.sample, c.text_len, c.links, &c.signals()))
            .collect();
        for (i, want) in [
            (0, "waf:cloudflare-challenge"),
            (1, "waf:cloudflare-challenge"),
            (2, "waf:datadome"),
            (3, "waf:px"),
            (4, "waf:akamai"),
            (5, "waf:aws-waf"),
            (6, "waf:imperva"),
            (7, "waf:alibaba-x5sec"),
            (8, "waf:alibaba-x5sec"),
        ] {
            assert_eq!(
                vendors[i].as_deref(),
                Some(want),
                "case {} ({}) must be {want}",
                i,
                cases[i].name
            );
        }
        for i in 9..12 {
            assert_eq!(vendors[i], None, "case {} must not block", cases[i].name);
        }
    }

    #[test]
    fn the_copy_and_testkit_agree_on_the_vendor_list_and_order() {
        assert_eq!(
            reasons(),
            testkit::waf::reasons(),
            "the vendor table (names or priority order) drifted"
        );
        assert_eq!(SILENT_REASON, testkit::waf::SILENT_REASON);
        assert_eq!(SILENT_MAX_TEXT, testkit::waf::SILENT_MAX_TEXT);
        assert_eq!(WAF_SHELL_MAX_TEXT, testkit::waf::WAF_SHELL_MAX_TEXT);
        assert_eq!(WAF_SHELL_MAX_LINKS, testkit::waf::WAF_SHELL_MAX_LINKS);
        assert_eq!(WAF_DOM_WIDGET_MAX_TEXT, testkit::waf::WAF_DOM_WIDGET_MAX_TEXT);
        assert_eq!(WAF_NO_TEXT, testkit::waf::WAF_NO_TEXT);
    }

    /// `(status, text_len, links, headings, scripts, captcha, challenge)`.
    const SILENT_CASES: &[(u16, usize, usize, usize, usize, usize, usize)] = &[
        // Positives: hold page, script-dominated shell, challenge widget.
        (200, 0, 0, 0, 1, 0, 0),
        (200, 12, 0, 0, 4, 0, 0),
        (200, 0, 0, 0, 0, 0, 1),
        // Negatives: legit short page, empty search result, real page that
        // also carries a challenge script, a page with links, non-200, and a
        // text-less page with nothing else.
        (200, 85, 0, 1, 0, 0, 0),
        (200, 863, 1, 3, 2, 0, 0),
        (200, 4_000, 1, 3, 2, 0, 1),
        (200, 0, 2, 0, 4, 0, 0),
        (200, 0, 0, 2, 4, 0, 0),
        (403, 0, 0, 0, 4, 0, 0),
        (0, 0, 0, 0, 4, 0, 0),
        (200, 0, 0, 0, 0, 0, 0),
    ];

    #[test]
    fn the_copy_and_testkit_agree_on_the_silent_block_rule() {
        for &(status, text_len, links, headings, scripts, captcha, challenge) in SILENT_CASES {
            let mine =
                silent_block_parts(status, text_len, links, headings, scripts, captcha, challenge);
            let theirs = testkit::waf::silent_block_parts(
                status, text_len, links, headings, scripts, captcha, challenge,
            );
            assert_eq!(
                mine, theirs,
                "silent-block drift at {:?}",
                (status, text_len, links, headings, scripts, captcha, challenge)
            );
        }
        // The three positives and the eight negatives must be what they claim.
        assert_eq!(
            silent_block_parts(200, 0, 0, 0, 1, 0, 0).as_deref(),
            Some("silent-block:200-empty")
        );
        assert_eq!(silent_block_parts(200, 85, 0, 1, 0, 0, 0), None);
        assert_eq!(silent_block_parts(200, 863, 1, 3, 2, 0, 0), None);
    }
}
