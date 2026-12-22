//! KYVELIX-W205A: Referrer Policy — the `Referer` request header.
//!
//! Implements the [Referrer Policy] spec closely enough that the values on the
//! wire are indistinguishable from Chrome's:
//!
//! * [`ReferrerPolicy`] — the eight policy tokens. [`ReferrerPolicy::default`]
//!   is the spec's [default referrer policy],
//!   `strict-origin-when-cross-origin`, which is what every request carries
//!   unless a caller says otherwise. The spec's ninth value — the empty
//!   string, "no policy" — is modelled by the ABSENCE of a policy
//!   ([`parse_header_values`] returns `None`), because the empty string only
//!   ever means "inherit"; §8.3 resolves it to the default before it is
//!   evaluated.
//! * [`parse_header_values`] — §8.1 "parse a referrer policy from a
//!   `Referrer-Policy` header": comma-separated tokens, unknown tokens
//!   ignored, the LAST valid one wins (the deployment-with-fallbacks trick
//!   the spec's §"unknown policy values" describes).
//! * [`policy_from_response`] — the same parse over a response's header list,
//!   which is what [`crate::client::redirect_request`] applies on every hop
//!   (§8.2 "set request's referrer policy on redirect").
//! * [`parse_meta`] — HTML's `<meta name=referrer>` spelling: one token,
//!   ASCII case-insensitive.
//! * [`strip_url`] — §8.4 "strip url for use as a referrer": no fragment, no
//!   username/password, and (origin-only) no path or query.
//! * [`compute_referrer`] — §8.3 "determine request's referrer", returning
//!   the `Referer` header value or `None` for "no referrer".
//! * [`inject`] / [`splice`] — the wire injection, at Chrome's position.
//!
//! # Where the value comes from
//!
//! Fetch gives every request a `referrer` (a URL, or "no referrer") and a
//! `referrer policy`; both live on [`crate::h1::Request`]
//! (`referrer` / `referrer_policy`). The header itself is computed at
//! SERIALISATION time — the same pattern [`crate::fetch_metadata`] uses for
//! `Sec-Fetch-*` — because the value depends on the URL actually being sent,
//! and a redirect chain sends the same referrer to a different URL on every
//! hop (Fetch's main fetch re-runs §8.3 per hop).
//!
//! The referrer URL does NOT move to the redirecting URL across hops: Fetch
//! keeps `request`'s referrer fixed at the original initiator URL and only
//! the POLICY is updated from the redirect response (§8.2). A chain
//! `a.com → b.com → c.com` therefore reports `a.com` on the `c.com` request.
//!
//! # Wire position
//!
//! Chrome's captured wire order (`tests/fixtures/request-will-be-sent/
//! wire-order.json`) puts `Referer` after the `sec-fetch-*` group and before
//! `Accept-Encoding`:
//!
//! ```text
//! ... Accept, sec-fetch-site, sec-fetch-mode, sec-fetch-user, sec-fetch-dest,
//! Referer, Accept-Encoding
//! ```
//!
//! so [`splice`] inserts the header immediately after the last `sec-fetch-*`
//! entry (falling back to after `accept`, then to the end). A `Referer` the
//! CALLER already set is never duplicated or overridden — an explicit value
//! wins, exactly as [`crate::fetch_metadata::splice`] treats a caller-set
//! `Sec-Fetch-*`. That is also what keeps every existing caller (which sets
//! `Referer` by hand) byte-identical: the field-driven injection only fires
//! when the caller left the header out.
//!
//! # Worker / service-worker initiators (client vs no-client)
//!
//! The Referrer Policy spec's "determine request's referrer" is defined over
//! the request's *client* — the settings object that initiated the fetch.
//! This module deliberately does NOT model the client: it is a transport
//! layer, so the caller resolves the initiator to a concrete referrer URL (or
//! to "no referrer") before calling in. The contract is:
//!
//! * **Initiator has a client** (a document, a dedicated/shared worker with a
//!   script URL, or a service worker with an active registration): the caller
//!   passes the client's creation URL (the document URL, or the worker/SW
//!   *script* URL — never the page's URL for a worker) as `referrer`. For a
//!   worker the script URL is the worker's `location.href`; for a service
//!   worker it is the SW script URL.
//! * **Initiator has NO client** (e.g. a service worker handling a push event
//!   or a navigation preload with no controlled client, or a request whose
//!   client is gone): the caller passes `None` to [`wire_value`], which omits
//!   the `Referer` header entirely — the same wire result as the `no-referrer`
//!   policy. The two are indistinguishable on the wire, which is why this
//!   module does not distinguish them either.
//! * **`about:client`** is resolved by the CALLER to the client's creation
//!   URL before it reaches this module; this module never sees the literal
//!   string `about:client`.
//!
//! ## Global (worker/document) vs per-request policy
//!
//! This module takes a single [`ReferrerPolicy`] per call and applies it
//! verbatim — it does NOT implement the precedence chain. The precedence is
//! the caller's job and is, per the spec, (highest wins):
//!
//! 1. the request's own `referrerPolicy` (the `Request` init / `Request`
//!    object's `referrerPolicy`),
//! 2. the worker/SW global's policy — for a dedicated worker this is the
//!    Referrer-Policy of the *worker script's* response (the policy container
//!    of the worker global scope), NOT the document's,
//! 3. the document's policy (its `Referrer-Policy` response header, else a
//!    `<meta name=referrer>` element, else the CSP `referrer` directive),
//! 4. the default, `strict-origin-when-cross-origin`.
//!
//! A caller that wants Chrome's behaviour must resolve that chain before
//! calling [`compute_referrer`]; passing the wrong layer's policy here yields
//! a well-formed but wrong `Referer`.
//!
//! ## CSP `referrer` directive interplay
//!
//! The CSP `referrer` directive (CSP §7.2) sets the policy container's
//! referrer policy. This module does NOT read CSP at all — it is a pure
//! policy evaluator. The directive is parsed by [`crate::csp::CspPolicy`]
//! (see [`crate::csp::CspPolicy::referrer_policy`]); wiring that value into
//! the precedence chain above is the caller's responsibility (in this
//! codebase, the cdp shim / jsrt prelude — see the WPT
//! `fetch/api/policies/referrer-*-worker.html` and `csp-blocked-worker.html`
//! tests). A page/worker whose CSP carries `referrer <policy>` therefore gets
//! the directive honoured only when the embedder consults
//! `CspPolicy::referrer_policy()`; this module will not second-guess it.
//!
//! ## Downgrade handling
//!
//! `strict-origin`, `strict-origin-when-cross-origin` and
//! `no-referrer-when-downgrade` suppress the `Referer` when the referrer is
//! potentially trustworthy and the target is not (an https→http downgrade).
//! `origin`, `origin-when-cross-origin` and `unsafe-url` deliberately ignore
//! the downgrade. The potentially-trustworthy test is [`is_potentially_trustworthy`]
//! (loopback http(s) counts as trustworthy, matching Chrome).
//!
//! [Referrer Policy]: https://w3c.github.io/webappsec-referrer-policy/
//! [default referrer policy]: https://w3c.github.io/webappsec-referrer-policy/#default-referrer-policy

use url::Url;

use crate::fetch_metadata::{is_potentially_trustworthy, Origin};
use crate::headers::Headers;

// ---------------------------------------------------------------------------
// Policy
// ---------------------------------------------------------------------------

/// A [referrer policy] — everything except the empty string.
///
/// The `Ord`/`PartialOrd` derives are deliberately NOT implemented: the spec
/// itself notes (§"downgrade to less strict policies") that no total order
/// exists between policies, so none is offered.
///
/// [referrer policy]: https://w3c.github.io/webappsec-referrer-policy/#referrer-policy
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ReferrerPolicy {
    /// `no-referrer` — never send the header.
    NoReferrer,
    /// `no-referrer-when-downgrade` — the full URL, but nothing when a
    /// potentially trustworthy referrer would be sent to a non-trustworthy
    /// target.
    NoReferrerWhenDowngrade,
    /// `same-origin` — the full URL for same-origin-referrer requests,
    /// nothing otherwise.
    SameOrigin,
    /// `origin` — always the referrer's origin, downgrades included.
    Origin,
    /// `strict-origin` — the referrer's origin, but nothing on a downgrade.
    StrictOrigin,
    /// `origin-when-cross-origin` — the full URL same-origin, the origin
    /// cross-origin, downgrades included.
    OriginWhenCrossOrigin,
    /// `strict-origin-when-cross-origin` — the full URL same-origin, the
    /// origin cross-origin, nothing on a downgrade. The default.
    StrictOriginWhenCrossOrigin,
    /// `unsafe-url` — always the full URL, downgrades included.
    UnsafeUrl,
}

impl ReferrerPolicy {
    /// The spec's wire token.
    pub fn as_str(self) -> &'static str {
        match self {
            ReferrerPolicy::NoReferrer => "no-referrer",
            ReferrerPolicy::NoReferrerWhenDowngrade => "no-referrer-when-downgrade",
            ReferrerPolicy::SameOrigin => "same-origin",
            ReferrerPolicy::Origin => "origin",
            ReferrerPolicy::StrictOrigin => "strict-origin",
            ReferrerPolicy::OriginWhenCrossOrigin => "origin-when-cross-origin",
            ReferrerPolicy::StrictOriginWhenCrossOrigin => "strict-origin-when-cross-origin",
            ReferrerPolicy::UnsafeUrl => "unsafe-url",
        }
    }

    /// Parse one token, ASCII case-insensitively (Chrome lowercases both the
    /// header and the `<meta>` content before comparing).
    ///
    /// The empty string is NOT a policy — it is the absence of one, which
    /// [`parse_header_values`] reports as `None`.
    pub fn from_token(token: &str) -> Option<Self> {
        Some(match token.trim().to_ascii_lowercase().as_str() {
            "no-referrer" => ReferrerPolicy::NoReferrer,
            "no-referrer-when-downgrade" => ReferrerPolicy::NoReferrerWhenDowngrade,
            "same-origin" => ReferrerPolicy::SameOrigin,
            "origin" => ReferrerPolicy::Origin,
            "strict-origin" => ReferrerPolicy::StrictOrigin,
            "origin-when-cross-origin" => ReferrerPolicy::OriginWhenCrossOrigin,
            "strict-origin-when-cross-origin" => ReferrerPolicy::StrictOriginWhenCrossOrigin,
            "unsafe-url" => ReferrerPolicy::UnsafeUrl,
            _ => return None,
        })
    }

    /// Whether this is the spec's [default referrer policy].
    ///
    /// [default referrer policy]: https://w3c.github.io/webappsec-referrer-policy/#default-referrer-policy
    pub fn is_default(self) -> bool {
        self == ReferrerPolicy::StrictOriginWhenCrossOrigin
    }
}

impl Default for ReferrerPolicy {
    /// The spec's default referrer policy: `strict-origin-when-cross-origin`.
    fn default() -> Self {
        ReferrerPolicy::StrictOriginWhenCrossOrigin
    }
}

impl std::fmt::Display for ReferrerPolicy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

// ---------------------------------------------------------------------------
// Parsing
// ---------------------------------------------------------------------------

/// §8.1 "parse a referrer policy from a `Referrer-Policy` header".
///
/// `values` is the response's `Referrer-Policy` header list, in order (one
/// entry per header line — Fetch's "extracting header list values"). Each
/// value is split on commas; every token that is a referrer policy and is not
/// the empty string replaces the running result, so the LAST valid token
/// wins. `None` means "no policy" (the spec's empty string) — the caller
/// keeps whatever it had.
///
/// ```text
/// Referrer-Policy: origin, unsafe-url   →  unsafe-url
/// Referrer-Policy: bogus, origin        →  origin      (unknown ignored)
/// Referrer-Policy:                      →  None        (no policy)
/// ```
pub fn parse_header_values(values: &[&str]) -> Option<ReferrerPolicy> {
    let mut policy: Option<ReferrerPolicy> = None;
    for value in values {
        for token in value.split(',') {
            if let Some(p) = ReferrerPolicy::from_token(token) {
                policy = Some(p);
            }
        }
    }
    policy
}

/// One `Referrer-Policy` header value (see [`parse_header_values`]).
pub fn parse_header_value(value: &str) -> Option<ReferrerPolicy> {
    parse_header_values(&[value])
}

/// The policy a response's `Referrer-Policy` header(s) declare, or `None`.
///
/// This is the input to §8.2 "set request's referrer policy on redirect":
/// a redirect response with a non-empty parse result REPLACES the request's
/// policy for every later hop.
pub fn policy_from_response(headers: &Headers) -> Option<ReferrerPolicy> {
    parse_header_values(&headers.get_all("Referrer-Policy"))
}

/// HTML's `<meta name=referrer content=…>` spelling.
///
/// The meta algorithm is a single ASCII case-insensitive token match — no
/// comma list — so a value like `origin, unsafe-url` is simply not a policy
/// and the document keeps its inherited one.
pub fn parse_meta(content: &str) -> Option<ReferrerPolicy> {
    ReferrerPolicy::from_token(content)
}

// ---------------------------------------------------------------------------
// Strip url (§8.4)
// ---------------------------------------------------------------------------

/// URL-spec "local schemes" — the ones §8.4 refuses to send as a referrer.
///
/// [URL §4.2]: a scheme is local if it is `about`, `data`, or `blob`.
fn is_local_scheme(scheme: &str) -> bool {
    matches!(scheme, "about" | "data" | "blob")
}

/// §8.4 "strip url for use as a referrer".
///
/// Returns `None` — the spec's "no referrer" — for a local scheme
/// (`about:`/`data:`/`blob:`), which is what keeps a `data:` document from
/// ever producing a `Referer`. Otherwise the fragment, username and password
/// are removed; with `origin_only` the path and query go too, leaving
/// scheme/host/port.
pub fn strip_url(url: &Url, origin_only: bool) -> Option<Url> {
    if is_local_scheme(url.scheme()) {
        return None;
    }
    let mut stripped = url.clone();
    // `set_username`/`set_password` only fail on a cannot-be-a-base URL,
    // which has no credentials to clear anyway.
    let _ = stripped.set_username("");
    let _ = stripped.set_password(None);
    stripped.set_fragment(None);
    if origin_only {
        stripped.set_query(None);
        stripped.set_path("");
    }
    Some(stripped)
}

/// Serialize a stripped origin-only URL as the `Referer` value.
///
/// The spec appends U+002F SOLIDUS to the origin serialization so the value
/// is a valid URL (`https://example.com/`, not `https://example.com`); the
/// same is done here, but only when the serialization does not already end
/// in a slash (the `url` crate keeps the trailing slash on some paths).
fn origin_form(url: &Url) -> String {
    let mut s = url.as_str().to_string();
    if !s.ends_with('/') {
        s.push('/');
    }
    s
}

/// §8.3 step 6: a referrerURL longer than 4096 serialized bytes degrades to
/// its origin form.
const MAX_REFERRER_URL_LENGTH: usize = 4096;

/// Whether the origins of two URLs are the same (scheme, host, port).
///
/// Uses the crate's existing origin comparison (the one `Sec-Fetch-Site` is
/// computed with), which normalises default ports and falls back to
/// scheme+host for non-special schemes — the tuple-origin behaviour Chrome's
/// `SecurityOrigin::IsSameOriginWith` has. A URL with no origin at all (an
/// opaque scheme that is not local, e.g. `mailto:`) is never same-origin.
fn same_origin(a: &Url, b: &Url) -> bool {
    match (Origin::from_url(a), Origin::from_url(b)) {
        (Some(a), Some(b)) => a.same_origin(&b),
        _ => false,
    }
}

// ---------------------------------------------------------------------------
// Determine request's referrer (§8.3)
// ---------------------------------------------------------------------------

/// §8.3 "determine request's referrer".
///
/// `referrer` is the request's referrer URL (Fetch's `request`'s referrer —
/// the initiating document's URL, NOT the previous hop of a redirect chain),
/// `current_url` the URL being requested right now, and `policy` the
/// request's referrer policy. Returns the `Referer` header value, or `None`
/// when the policy says to send nothing.
///
/// The potentially-trustworthy test is the crate's shared one
/// ([`is_potentially_trustworthy`], Chromium's `IsUrlPotentiallyTrustworthy`),
/// so a plain-`http` loopback target counts as trustworthy here exactly as it
/// does for `Sec-Fetch-*`.
pub fn compute_referrer(
    referrer: &Url,
    current_url: &Url,
    policy: ReferrerPolicy,
) -> Option<String> {
    // §8.3 steps 4–5: both stripped forms come from the same source URL; a
    // local scheme yields "no referrer" for the whole algorithm.
    let referrer_url = strip_url(referrer, false)?;
    let referrer_origin = strip_url(referrer, true)?;
    // §8.3 step 6: an over-long URL degrades to its origin form.
    let referrer_url = if referrer_url.as_str().len() > MAX_REFERRER_URL_LENGTH {
        referrer_origin.clone()
    } else {
        referrer_url
    };
    let same_origin = same_origin(&referrer_url, current_url);
    let downgrade =
        is_potentially_trustworthy(&referrer_url) && !is_potentially_trustworthy(current_url);
    match policy {
        ReferrerPolicy::NoReferrer => None,
        ReferrerPolicy::Origin => Some(origin_form(&referrer_origin)),
        ReferrerPolicy::UnsafeUrl => Some(referrer_url.as_str().to_string()),
        ReferrerPolicy::StrictOrigin => {
            if downgrade {
                None
            } else {
                Some(origin_form(&referrer_origin))
            }
        }
        ReferrerPolicy::StrictOriginWhenCrossOrigin => {
            if same_origin {
                Some(referrer_url.as_str().to_string())
            } else if downgrade {
                None
            } else {
                Some(origin_form(&referrer_origin))
            }
        }
        ReferrerPolicy::SameOrigin => {
            if same_origin {
                Some(referrer_url.as_str().to_string())
            } else {
                None
            }
        }
        ReferrerPolicy::OriginWhenCrossOrigin => {
            if same_origin {
                Some(referrer_url.as_str().to_string())
            } else {
                Some(origin_form(&referrer_origin))
            }
        }
        ReferrerPolicy::NoReferrerWhenDowngrade => {
            if downgrade {
                None
            } else {
                Some(referrer_url.as_str().to_string())
            }
        }
    }
}

/// The `Referer` value for one hop, or `None` when there is nothing to send.
///
/// `None` referrer means Fetch's "no referrer" — the header is omitted
/// entirely rather than sent empty.
pub fn wire_value(referrer: Option<&Url>, policy: ReferrerPolicy, target: &Url) -> Option<String> {
    let referrer = referrer?;
    compute_referrer(referrer, target, policy)
}

// ---------------------------------------------------------------------------
// Wire injection
// ---------------------------------------------------------------------------

/// Splice the computed `Referer` into a header pair list at Chrome's wire
/// position: immediately after the last `sec-fetch-*` entry, else after the
/// first `accept`, else at the end.
///
/// A no-op when there is no referrer, when the policy computes to "no
/// referrer", or when the caller already set `Referer` (an explicit value
/// wins and is never duplicated). `lowercase` rewrites the name for the
/// h2/h3 wire (RFC 9113 §8.2.1 / RFC 9114 §4.2); h1 keeps Chrome's `Referer`
/// casing.
pub fn splice(
    pairs: &[(String, String)],
    referrer: Option<&Url>,
    policy: ReferrerPolicy,
    target: &Url,
    lowercase: bool,
) -> Vec<(String, String)> {
    if pairs.iter().any(|(n, _)| n.eq_ignore_ascii_case("referer")) {
        return pairs.to_vec();
    }
    let Some(value) = wire_value(referrer, policy, target) else {
        return pairs.to_vec();
    };
    let name = if lowercase { "referer" } else { "Referer" };
    // Chrome's wire position, in priority order: immediately after the LAST
    // `sec-fetch-*` entry (the fixture's `... sec-fetch-dest, Referer,
    // Accept-Encoding`), else after the first `accept`, else at the end. The
    // anchor is chosen BEFORE the rebuild so a group that appears after
    // `accept` still wins over it.
    let last_sec_fetch = pairs
        .iter()
        .enumerate()
        .filter(|(_, (n, _))| n.to_ascii_lowercase().starts_with("sec-fetch-"))
        .map(|(i, _)| i)
        .next_back();
    let anchor = match last_sec_fetch {
        Some(i) => Some(i + 1),
        None => pairs
            .iter()
            .position(|(n, _)| n.eq_ignore_ascii_case("accept"))
            .map(|i| i + 1),
    };
    let mut out: Vec<(String, String)> = Vec::with_capacity(pairs.len() + 1);
    let mut inserted = false;
    for (i, (n, v)) in pairs.iter().enumerate() {
        out.push((n.clone(), v.clone()));
        if !inserted && anchor == Some(i + 1) {
            out.push((name.to_string(), value.clone()));
            inserted = true;
        }
    }
    if !inserted {
        out.push((name.to_string(), value));
    }
    out
}

/// h1 flavour of [`splice`]: rebuild a [`Headers`] with `Referer` spliced in.
///
/// Short-circuits to a plain clone when there is nothing to add, so a request
/// with no referrer pays exactly what it paid before this field existed.
pub fn inject(
    headers: &Headers,
    referrer: Option<&Url>,
    policy: ReferrerPolicy,
    target: &Url,
) -> Headers {
    if referrer.is_none() || headers.contains("Referer") {
        return headers.clone();
    }
    if wire_value(referrer, policy, target).is_none() {
        return headers.clone();
    }
    let pairs: Vec<(String, String)> = headers
        .iter()
        .map(|(n, v)| (n.to_string(), v.to_string()))
        .collect();
    let spliced = splice(&pairs, referrer, policy, target, false);
    let mut out = Headers::new();
    for (n, v) in spliced {
        out.append(n, v);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(s: &str) -> Url {
        Url::parse(s).expect("test url parses")
    }

    fn hdrs(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(n, v)| (n.to_string(), v.to_string()))
            .collect()
    }

    fn names(pairs: &[(String, String)]) -> Vec<&str> {
        pairs.iter().map(|(n, _)| n.as_str()).collect()
    }

    fn value_of<'a>(pairs: &'a [(String, String)], name: &str) -> Option<&'a str> {
        pairs
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    // -- policy enum -------------------------------------------------------

    #[test]
    fn default_is_strict_origin_when_cross_origin() {
        assert_eq!(
            ReferrerPolicy::default(),
            ReferrerPolicy::StrictOriginWhenCrossOrigin
        );
        assert!(ReferrerPolicy::default().is_default());
        assert!(!ReferrerPolicy::UnsafeUrl.is_default());
        assert_eq!(
            ReferrerPolicy::default().as_str(),
            "strict-origin-when-cross-origin"
        );
    }

    #[test]
    fn tokens_roundtrip() {
        for p in [
            ReferrerPolicy::NoReferrer,
            ReferrerPolicy::NoReferrerWhenDowngrade,
            ReferrerPolicy::SameOrigin,
            ReferrerPolicy::Origin,
            ReferrerPolicy::StrictOrigin,
            ReferrerPolicy::OriginWhenCrossOrigin,
            ReferrerPolicy::StrictOriginWhenCrossOrigin,
            ReferrerPolicy::UnsafeUrl,
        ] {
            assert_eq!(ReferrerPolicy::from_token(p.as_str()), Some(p));
        }
        assert_eq!(ReferrerPolicy::from_token(""), None);
        assert_eq!(ReferrerPolicy::from_token("nonsense"), None);
        // ASCII case-insensitive, and surrounding whitespace is trimmed.
        assert_eq!(
            ReferrerPolicy::from_token("ORIGIN"),
            Some(ReferrerPolicy::Origin)
        );
        assert_eq!(
            ReferrerPolicy::from_token("  Unsafe-URL  "),
            Some(ReferrerPolicy::UnsafeUrl)
        );
    }

    // -- parsing -----------------------------------------------------------

    #[test]
    fn parse_last_valid_token_wins() {
        assert_eq!(
            parse_header_value("origin, unsafe-url"),
            Some(ReferrerPolicy::UnsafeUrl)
        );
        assert_eq!(
            parse_header_value("no-referrer,unsafe-url"),
            Some(ReferrerPolicy::UnsafeUrl)
        );
        assert_eq!(parse_header_value("origin"), Some(ReferrerPolicy::Origin));
        // The deployment-with-fallbacks trick: an older UA ignores the token
        // it does not know and keeps the earlier one.
        assert_eq!(
            parse_header_value("origin, from-the-future"),
            Some(ReferrerPolicy::Origin)
        );
        // Multiple header lines behave like one comma list.
        assert_eq!(
            parse_header_values(&["no-referrer", "unsafe-url"]),
            Some(ReferrerPolicy::UnsafeUrl)
        );
    }

    #[test]
    fn parse_ignores_unknown_and_empty_tokens() {
        assert_eq!(parse_header_value(""), None);
        assert_eq!(parse_header_value("   "), None);
        assert_eq!(parse_header_value(",,,"), None);
        assert_eq!(parse_header_value("bogus"), None);
        assert_eq!(parse_header_value("bogus, also-bogus"), None);
        assert_eq!(
            parse_header_value("no-referrer, "),
            Some(ReferrerPolicy::NoReferrer)
        );
        assert_eq!(
            parse_header_value("strict-origin , no-referrer"),
            Some(ReferrerPolicy::NoReferrer)
        );
        // Case-insensitive on the wire too.
        assert_eq!(
            parse_header_value("No-Referrer"),
            Some(ReferrerPolicy::NoReferrer)
        );
    }

    #[test]
    fn parse_meta_is_a_single_token() {
        assert_eq!(parse_meta("origin"), Some(ReferrerPolicy::Origin));
        assert_eq!(parse_meta(" UNSAFE-URL "), Some(ReferrerPolicy::UnsafeUrl));
        // HTML's meta algorithm does not split on commas.
        assert_eq!(parse_meta("origin, unsafe-url"), None);
        assert_eq!(parse_meta(""), None);
        assert_eq!(parse_meta("garbage"), None);
    }

    #[test]
    fn policy_from_response_reads_every_header_line() {
        let mut h = Headers::new();
        h.append("Content-Type", "text/html");
        h.append("Referrer-Policy", "no-referrer");
        h.append("Referrer-Policy", "unsafe-url");
        assert_eq!(policy_from_response(&h), Some(ReferrerPolicy::UnsafeUrl));

        let mut h = Headers::new();
        h.append("Referrer-Policy", "nonsense");
        assert_eq!(policy_from_response(&h), None);

        let h = Headers::new();
        assert_eq!(policy_from_response(&h), None);
    }

    // -- strip url ---------------------------------------------------------

    #[test]
    fn strip_removes_fragment_and_credentials() {
        let stripped = strip_url(&url("https://user:pass@example.com:8443/p?q#frag"), false)
            .expect("not a local scheme");
        assert_eq!(stripped.as_str(), "https://example.com:8443/p?q");
    }

    #[test]
    fn strip_origin_only_drops_path_and_query() {
        let stripped = strip_url(&url("https://user:pass@example.com:8443/p?q#frag"), true)
            .expect("not a local scheme");
        // Credentials/path/query/fragment gone; an EXPLICIT port stays (only a
        // default port is dropped by the URL parser), and the trailing slash
        // the spec appends is added by `origin_form`.
        assert_eq!(origin_form(&stripped), "https://example.com:8443/");
        // A default port is dropped by the URL parser itself.
        let stripped = strip_url(&url("https://user:pass@example.com/p?q#frag"), true)
            .expect("not a local scheme");
        assert_eq!(origin_form(&stripped), "https://example.com/");
        let stripped = strip_url(&url("http://127.0.0.1:8000/a?b"), true).expect("not local");
        assert_eq!(origin_form(&stripped), "http://127.0.0.1:8000/");
    }

    #[test]
    fn strip_refuses_local_schemes() {
        for u in [
            "data:text/html,hi",
            "about:blank",
            "blob:https://example.com/1234",
        ] {
            assert!(
                strip_url(&url(u), false).is_none(),
                "{u} must yield no referrer"
            );
            assert!(
                strip_url(&url(u), true).is_none(),
                "{u} must yield no referrer"
            );
        }
    }

    #[test]
    fn strip_keeps_non_special_schemes() {
        let stripped = strip_url(&url("myapp://host/path?q"), false).expect("not local");
        assert_eq!(stripped.as_str(), "myapp://host/path?q");
    }

    // -- compute: the policy matrix ----------------------------------------

    /// The full §8.3 matrix over the shapes that matter. `expect` is the
    /// `Referer` value, or `None` for "no referrer".
    fn matrix(policy: ReferrerPolicy, referrer: &str, target: &str, expect: Option<&str>) {
        let got = compute_referrer(&url(referrer), &url(target), policy);
        assert_eq!(
            got.as_deref(),
            expect,
            "{policy} from {referrer} to {target}"
        );
    }

    #[test]
    fn default_policy_matrix() {
        let p = ReferrerPolicy::default();
        // Same-origin: the full URL.
        matrix(
            p,
            "https://example.com/a?q#f",
            "https://example.com/b",
            Some("https://example.com/a?q"),
        );
        // Cross-origin, both trustworthy: the origin only.
        matrix(
            p,
            "https://example.com/a",
            "https://other.example/b",
            Some("https://example.com/"),
        );
        // Cross-origin downgrade: nothing.
        matrix(p, "https://example.com/a", "http://other.example/b", None);
        // Same-origin downgrade (port change is an origin change): nothing.
        matrix(
            p,
            "https://example.com/a",
            "http://example.com:8080/b",
            None,
        );
        // Loopback plain-http is potentially trustworthy, so a loopback
        // cross-port hop is an ordinary cross-origin request.
        matrix(
            p,
            "http://127.0.0.1:8000/a",
            "http://127.0.0.1:9000/b",
            Some("http://127.0.0.1:8000/"),
        );
        // A non-trustworthy referrer to a non-trustworthy target is not a
        // downgrade, so it is sent — cross-origin, hence the origin form.
        matrix(
            p,
            "http://example.com/a",
            "http://other.example/b",
            Some("http://example.com/"),
        );
        // An upgrade (http → https) is cross-origin but not a downgrade.
        matrix(
            p,
            "http://example.com/a",
            "https://example.com/b",
            Some("http://example.com/"),
        );
    }

    #[test]
    fn no_referrer_never_sends() {
        for (r, t) in [
            ("https://example.com/a", "https://example.com/b"),
            ("https://example.com/a", "http://other.example/b"),
            ("http://example.com/a", "http://other.example/b"),
        ] {
            matrix(ReferrerPolicy::NoReferrer, r, t, None);
        }
    }

    #[test]
    fn no_referrer_when_downgrade_matrix() {
        let p = ReferrerPolicy::NoReferrerWhenDowngrade;
        // Full URL in every non-downgrade case, same- or cross-origin.
        matrix(
            p,
            "https://example.com/a",
            "https://example.com/b",
            Some("https://example.com/a"),
        );
        matrix(
            p,
            "https://example.com/a",
            "https://other.example/b",
            Some("https://example.com/a"),
        );
        matrix(
            p,
            "http://example.com/a",
            "http://other.example/b",
            Some("http://example.com/a"),
        );
        // Downgrade: nothing.
        matrix(p, "https://example.com/a", "http://other.example/b", None);
    }

    #[test]
    fn origin_policy_always_sends_the_origin() {
        let p = ReferrerPolicy::Origin;
        matrix(
            p,
            "https://example.com/a?q",
            "https://example.com/b",
            Some("https://example.com/"),
        );
        matrix(
            p,
            "https://example.com/a",
            "https://other.example/b",
            Some("https://example.com/"),
        );
        // Unlike strict-origin, `origin` ignores the downgrade entirely.
        matrix(
            p,
            "https://example.com/a",
            "http://other.example/b",
            Some("https://example.com/"),
        );
    }

    #[test]
    fn strict_origin_matrix() {
        let p = ReferrerPolicy::StrictOrigin;
        // Origin form even same-origin.
        matrix(
            p,
            "https://example.com/a",
            "https://example.com/b",
            Some("https://example.com/"),
        );
        matrix(
            p,
            "https://example.com/a",
            "https://other.example/b",
            Some("https://example.com/"),
        );
        // Downgrade: nothing.
        matrix(p, "https://example.com/a", "http://other.example/b", None);
        // A non-trustworthy referrer keeps its origin even to a trustworthy
        // target (that is an upgrade, not a downgrade).
        matrix(
            p,
            "http://example.com/a",
            "https://other.example/b",
            Some("http://example.com/"),
        );
    }

    #[test]
    fn origin_when_cross_origin_matrix() {
        let p = ReferrerPolicy::OriginWhenCrossOrigin;
        matrix(
            p,
            "https://example.com/a",
            "https://example.com/b",
            Some("https://example.com/a"),
        );
        matrix(
            p,
            "https://example.com/a",
            "https://other.example/b",
            Some("https://example.com/"),
        );
        // Ignores the downgrade, like `origin`.
        matrix(
            p,
            "https://example.com/a",
            "http://other.example/b",
            Some("https://example.com/"),
        );
        // A protocol upgrade counts as cross-origin (spec note), so it gets
        // the origin form.
        matrix(
            p,
            "http://example.com/a",
            "https://example.com/b",
            Some("http://example.com/"),
        );
    }

    #[test]
    fn same_origin_policy_matrix() {
        let p = ReferrerPolicy::SameOrigin;
        matrix(
            p,
            "https://example.com/a",
            "https://example.com/b",
            Some("https://example.com/a"),
        );
        matrix(p, "https://example.com/a", "https://other.example/b", None);
        matrix(
            p,
            "https://example.com/a",
            "https://example.com:8443/b",
            None,
        );
        matrix(p, "https://example.com/a", "http://other.example/b", None);
    }

    #[test]
    fn unsafe_url_matrix() {
        let p = ReferrerPolicy::UnsafeUrl;
        matrix(
            p,
            "https://example.com/sekrit?a#f",
            "https://example.com/b",
            Some("https://example.com/sekrit?a"),
        );
        matrix(
            p,
            "https://example.com/sekrit",
            "http://other.example/b",
            Some("https://example.com/sekrit"),
        );
        matrix(
            p,
            "https://example.com/sekrit",
            "https://other.example/b",
            Some("https://example.com/sekrit"),
        );
    }

    #[test]
    fn local_scheme_referrers_send_nothing() {
        for r in [
            "data:text/html,x",
            "about:blank",
            "blob:https://example.com/1",
        ] {
            for p in [
                ReferrerPolicy::NoReferrerWhenDowngrade,
                ReferrerPolicy::Origin,
                ReferrerPolicy::StrictOrigin,
                ReferrerPolicy::OriginWhenCrossOrigin,
                ReferrerPolicy::StrictOriginWhenCrossOrigin,
                ReferrerPolicy::UnsafeUrl,
            ] {
                matrix(p, r, "https://example.com/b", None);
            }
        }
    }

    #[test]
    fn over_long_referrer_degrades_to_origin() {
        // §8.3 step 6: a serialized referrerURL over 4096 bytes is replaced by
        // its origin form — observable under `unsafe-url`, which otherwise
        // always sends the full URL.
        let long = format!("https://example.com/{}", "a".repeat(4200));
        let target = "https://other.example/b";
        assert!(long.len() > MAX_REFERRER_URL_LENGTH);
        matrix(
            ReferrerPolicy::UnsafeUrl,
            &long,
            target,
            Some("https://example.com/"),
        );
        // Just under the limit the full URL survives.
        let ok = format!("https://example.com/{}", "a".repeat(4000));
        matrix(ReferrerPolicy::UnsafeUrl, &ok, target, Some(ok.as_str()));
    }

    #[test]
    fn wire_value_is_none_without_a_referrer() {
        assert_eq!(
            wire_value(
                None,
                ReferrerPolicy::default(),
                &url("https://example.com/b")
            ),
            None
        );
    }

    // -- injection ---------------------------------------------------------

    #[test]
    fn no_referrer_means_no_header() {
        let pairs = hdrs(&[("Host", "example.com"), ("Accept", "*/*")]);
        assert_eq!(
            splice(
                &pairs,
                None,
                ReferrerPolicy::default(),
                &url("https://example.com/b"),
                false
            ),
            pairs
        );
    }

    #[test]
    fn lands_after_the_sec_fetch_group_and_before_accept_encoding() {
        let referrer = url("https://example.com/a");
        let target = url("https://other.example/b");
        let pairs = hdrs(&[
            ("Host", "other.example"),
            ("Accept", "*/*"),
            ("Sec-Fetch-Site", "cross-site"),
            ("Sec-Fetch-Mode", "no-cors"),
            ("Sec-Fetch-Dest", "script"),
            ("Accept-Encoding", "gzip, deflate, br, zstd"),
        ]);
        let out = splice(
            &pairs,
            Some(&referrer),
            ReferrerPolicy::default(),
            &target,
            false,
        );
        assert_eq!(
            names(&out),
            vec![
                "Host",
                "Accept",
                "Sec-Fetch-Site",
                "Sec-Fetch-Mode",
                "Sec-Fetch-Dest",
                "Referer",
                "Accept-Encoding",
            ]
        );
        assert_eq!(value_of(&out, "Referer"), Some("https://example.com/"));
    }

    #[test]
    fn lands_after_accept_without_a_sec_fetch_group() {
        let referrer = url("https://example.com/a");
        let pairs = hdrs(&[
            ("Host", "other.example"),
            ("Accept", "*/*"),
            ("Accept-Encoding", "gzip"),
        ]);
        let out = splice(
            &pairs,
            Some(&referrer),
            ReferrerPolicy::default(),
            &url("https://other.example/b"),
            false,
        );
        assert_eq!(
            names(&out),
            vec!["Host", "Accept", "Referer", "Accept-Encoding"]
        );
    }

    #[test]
    fn appends_when_there_is_nothing_to_anchor_on() {
        let referrer = url("https://example.com/a");
        let pairs = hdrs(&[("Host", "other.example")]);
        let out = splice(
            &pairs,
            Some(&referrer),
            ReferrerPolicy::default(),
            &url("https://other.example/b"),
            false,
        );
        assert_eq!(names(&out), vec!["Host", "Referer"]);
    }

    #[test]
    fn lowercases_for_h2() {
        let referrer = url("https://example.com/a");
        let pairs = hdrs(&[("accept", "*/*")]);
        let out = splice(
            &pairs,
            Some(&referrer),
            ReferrerPolicy::default(),
            &url("https://example.com/b"),
            true,
        );
        assert_eq!(out[1].0, "referer");
        assert_eq!(out[1].1, "https://example.com/a");
    }

    #[test]
    fn a_caller_set_referer_is_never_duplicated_or_overridden() {
        let referrer = url("https://example.com/a");
        let pairs = hdrs(&[("Accept", "*/*"), ("Referer", "https://caller.example/")]);
        let out = splice(
            &pairs,
            Some(&referrer),
            ReferrerPolicy::default(),
            &url("https://example.com/b"),
            false,
        );
        assert_eq!(out, pairs);
    }

    #[test]
    fn policy_that_sends_nothing_injects_nothing() {
        let referrer = url("https://example.com/a");
        let pairs = hdrs(&[("Accept", "*/*")]);
        let out = splice(
            &pairs,
            Some(&referrer),
            ReferrerPolicy::NoReferrer,
            &url("https://example.com/b"),
            false,
        );
        assert_eq!(out, pairs);
    }

    #[test]
    fn inject_rebuilds_headers_and_short_circuits() {
        let mut h = Headers::new();
        h.append("Accept", "*/*");
        h.append("Accept-Encoding", "gzip");
        let referrer = url("https://example.com/a");
        let out = inject(
            &h,
            Some(&referrer),
            ReferrerPolicy::default(),
            &url("https://other.example/b"),
        );
        let order: Vec<&str> = out.iter().map(|(n, _)| n).collect();
        assert_eq!(order, vec!["Accept", "Referer", "Accept-Encoding"]);
        assert_eq!(out.get("Referer"), Some("https://example.com/"));

        // No referrer: byte-identical clone.
        assert_eq!(
            inject(
                &h,
                None,
                ReferrerPolicy::default(),
                &url("https://other.example/b")
            ),
            h
        );
        // Caller-set Referer: untouched.
        let mut h2 = h.clone();
        h2.append("Referer", "https://caller.example/");
        assert_eq!(
            inject(
                &h2,
                Some(&referrer),
                ReferrerPolicy::default(),
                &url("https://other.example/b")
            ),
            h2
        );
    }
}
