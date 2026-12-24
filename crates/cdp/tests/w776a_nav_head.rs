//! KYVELIX-W776A — pin the navigation request head to the captured Chrome 131
//! golden, byte for byte and in order.
//!
//! W773A measured four cdp-owned diffs in the head we send on a navigation
//! (live h2 capture vs Chrome-for-Testing 131.0.6778.204):
//!
//!   1. `sec-ch-ua`, `sec-ch-ua-mobile`, `sec-ch-ua-platform` were MISSING;
//!   2. we sent an extra `cache-control: max-age=0` (Chrome sends none on a
//!      normal navigation — it only appears on a form POST);
//!   3. the `Sec-Fetch-*` group was ordered dest, mode, site, user — Chrome's
//!      wire order is site, mode, user, dest;
//!   4. `User-Agent` / `Accept` / `Accept-Language` were in the wrong order.
//!
//! All four are fixed in `cdp::dispatch::build_nav_request`; this test fails if
//! any of them (or any other header, position or value) drifts. The reference
//! is not a hand-written expectation: it is read from the two captures that
//! ship with the repo —
//!
//!   * `tests/chrome-reference/chrome/h2.json` frame 0 (the decoded HEADERS
//!     frame Chrome 131 wrote for a top-level navigation), and
//!   * `crates/net/tests/fixtures/request-will-be-sent/wire-order.json`
//!     `document-navigation` (Chrome's h1 wire order, captured separately).
//!
//! `build_nav_request` emits everything up to and including `sec-fetch-dest`;
//! `accept-encoding` and `priority` are appended by `crates/net` (the client's
//! `negotiate_accept_encoding` and the h2 transport). The test asserts those
//! two net-owned constants equal the golden values and that the CONCATENATION
//! is the full golden list, so the seam is pinned from both sides without
//! touching `crates/net`.

use std::path::PathBuf;

use cdp::dispatch::build_nav_request;
use kyvelix_fp::persona::{Persona, PersonaProfile};

fn repo_path(rel: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join(rel)
}

fn read_json(rel: &str) -> serde_json::Value {
    let p = repo_path(rel);
    let s = std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("read {}: {e}", p.display()));
    serde_json::from_str(&s).unwrap_or_else(|e| panic!("parse {}: {e}", p.display()))
}

/// Chrome's decoded h2 HEADERS frame 0 for a top-level navigation, as an
/// ordered `(lowercase name, value)` list (pseudo-headers dropped).
fn chrome_h2_golden() -> Vec<(String, String)> {
    let doc = read_json("tests/chrome-reference/chrome/h2.json");
    let frame0 = &doc["h2"]["headersFrames"][0];
    // Sanity: this is the navigation, not a subresource.
    assert_eq!(
        frame0["headers"][0]["value"].as_str().unwrap(),
        "GET",
        "h2.json frame 0 is no longer the navigation HEADERS frame"
    );
    frame0["headers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| {
            (
                h["name"].as_str().unwrap().to_string(),
                h["value"].as_str().unwrap().to_string(),
            )
        })
        .filter(|(n, _)| !n.starts_with(':'))
        .collect()
}

/// Chrome's h1 wire order for the same navigation (names only).
fn chrome_wire_golden() -> Vec<String> {
    let doc = read_json("crates/net/tests/fixtures/request-will-be-sent/wire-order.json");
    let row = doc["requests"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["kind"].as_str() == Some("document-navigation"))
        .expect("wire-order.json has no document-navigation row");
    row["headers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| h.as_str().unwrap().to_ascii_lowercase())
        .collect()
}

/// The persona Chrome-for-Testing runs as on this host, with the captured UA
/// passed explicitly (the fp linter forbids the `HeadlessChrome` token, so the
/// persona UA is the headed spelling; the head builder takes the effective UA
/// as its own argument, which is exactly the `setUserAgentOverride` path).
fn headless_linux() -> Persona {
    Persona::from_profile(PersonaProfile::Chrome131HeadlessLinux, 0x776a_0001)
}

const CHROME_UA: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) HeadlessChrome/131.0.0.0 Safari/537.36";

fn head(referrer: Option<&str>) -> Vec<(String, String)> {
    let url = url::Url::parse("https://127.0.0.1:9501/chrome-ref/h2-probe.html").unwrap();
    let req = build_nav_request(&url, referrer, CHROME_UA, &headless_linux());
    req.headers
        .iter()
        .map(|(n, v)| (n.to_ascii_lowercase(), v.to_string()))
        .collect()
}

#[test]
fn nav_head_is_byte_identical_to_chrome131_h2_golden() {
    let golden = chrome_h2_golden();
    // Chrome's last two entries are appended by crates/net, not by cdp.
    assert_eq!(golden[golden.len() - 2].0, "accept-encoding");
    assert_eq!(golden[golden.len() - 1].0, "priority");
    let cdp_part = &golden[..golden.len() - 2];

    assert_eq!(
        head(None),
        cdp_part.to_vec(),
        "navigation head (names, order and values) diverged from Chrome 131's \
         decoded h2 HEADERS frame"
    );
}

#[test]
fn net_tail_constants_match_the_golden_and_complete_the_head() {
    let golden = chrome_h2_golden();
    let mut full = head(None);
    full.push((
        "accept-encoding".to_string(),
        kyvelix_net::ACCEPT_ENCODING.to_string(),
    ));
    full.push((
        "priority".to_string(),
        kyvelix_net::h2::fingerprint::rfc9218_priority_header(
            kyvelix_net::h2::fingerprint::RequestPriority::Highest,
        )
        .to_string(),
    ));
    // The whole wire list — cdp's head + net's two — is the Chrome list.
    assert_eq!(full, golden);
}

#[test]
fn nav_head_names_match_chrome_h1_wire_order_golden() {
    // Host/Connection are transport-owned and Accept-Encoding is net's; every
    // other name must be present, once, in Chrome's position.
    let golden: Vec<String> = chrome_wire_golden()
        .into_iter()
        .filter(|n| !matches!(n.as_str(), "host" | "connection" | "accept-encoding"))
        .collect();
    let ours: Vec<String> = head(None).into_iter().map(|(n, _)| n).collect();
    assert_eq!(ours, golden);
}

#[test]
fn the_four_w773a_diffs_are_gone() {
    let h = head(None);
    let names: Vec<&str> = h.iter().map(|(n, _)| n.as_str()).collect();

    // (1) the client-hint trio is present, and comes from the persona.
    for want in ["sec-ch-ua", "sec-ch-ua-mobile", "sec-ch-ua-platform"] {
        assert!(names.contains(&want), "missing {want}");
    }
    let sec_ch_ua = h
        .iter()
        .find(|(n, _)| n == "sec-ch-ua")
        .map(|(_, v)| v.clone())
        .unwrap();
    assert_eq!(
        sec_ch_ua, "\"Chromium\";v=\"131\", \"Not_A Brand\";v=\"24\"",
        "sec-ch-ua must be the persona's UA-CH brand list verbatim"
    );
    assert_eq!(
        h.iter()
            .find(|(n, _)| n == "sec-ch-ua-platform")
            .map(|(_, v)| v.as_str()),
        Some("\"Linux\""),
        "sec-ch-ua-platform must follow the persona platform"
    );
    assert_eq!(
        h.iter()
            .find(|(n, _)| n == "sec-ch-ua-mobile")
            .map(|(_, v)| v.as_str()),
        Some("?0"),
        "desktop persona must not claim mobile"
    );

    // (2) no Cache-Control on a navigation (Chrome sends none).
    assert!(
        !names.contains(&"cache-control"),
        "Chrome sends no cache-control on a normal navigation"
    );

    // (3) sec-fetch order: site, mode, user, dest.
    let sf: Vec<&str> = names
        .iter()
        .copied()
        .filter(|n| n.starts_with("sec-fetch-"))
        .collect();
    assert_eq!(
        sf,
        vec![
            "sec-fetch-site",
            "sec-fetch-mode",
            "sec-fetch-user",
            "sec-fetch-dest"
        ]
    );

    // (4) UA / Accept / Accept-Language order: Accept-Language well before
    // User-Agent, which is immediately followed by Accept.
    let pos = |n: &str| names.iter().position(|x| *x == n).unwrap();
    assert!(pos("accept-language") < pos("upgrade-insecure-requests"));
    assert!(pos("upgrade-insecure-requests") < pos("user-agent"));
    assert_eq!(pos("accept"), pos("user-agent") + 1);
    assert_eq!(
        h.iter()
            .find(|(n, _)| n == "accept-language")
            .map(|(_, v)| v.as_str()),
        Some("en-US,en;q=0.9"),
        "Chrome re-offers the base language at q=0.9"
    );
}

#[test]
fn referer_lands_after_sec_fetch_dest() {
    // Chrome's form-POST wire row puts Referer right after the sec-fetch group
    // and before Accept-Encoding; the same position holds for a navigated
    // document that has a referrer.
    let h = head(Some("https://127.0.0.1:9501/chrome-ref/h2-probe.html"));
    let names: Vec<&str> = h.iter().map(|(n, _)| n.as_str()).collect();
    let dest = names.iter().position(|n| *n == "sec-fetch-dest").unwrap();
    assert_eq!(names[dest + 1], "referer");
    // Nothing cdp-owned follows the referrer; accept-encoding/priority are
    // appended by crates/net after the whole caller head.
    assert_eq!(names.len(), dest + 2);
}

#[test]
fn accept_language_follows_the_persona_languages() {
    // The de-DE Linux persona must not be handed the en-US string: the rule is
    // primary, then its base subtag at q=0.9.
    let persona = Persona::from_profile(PersonaProfile::Chrome131Linux, 0x776a_0002);
    let url = url::Url::parse("https://example.test/").unwrap();
    let req = build_nav_request(&url, None, CHROME_UA, &persona);
    assert_eq!(req.headers.get("Accept-Language"), Some("de-DE,de;q=0.9"));
}
