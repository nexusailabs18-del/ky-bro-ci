//! KYVELIX-W762A — frame-realm pre-DOM surface-scan guard + W759A surface pin.
//!
//! W759A §11 measured a per-frame-realm regression on the cached-bytecode
//! install path: `frame-load` (the `__kyvelix_load_document` host call that
//! builds the frame document) went from ~3 ms to ~85 ms. Attribution (W762A):
//! the per-realm PRELUDE install itself is unchanged/cheaper (~21-26 ms dom +
//! ~1 ms fp on the bytecode path); the regression is fp's ONE-SHOT full
//! surface scan (`__kyShapeFixSurface`), which the first
//! `Function.prototype.toString` call forces (W396A). A frame realm creates its
//! document only at load time (the prelude skips the initial-document seed for
//! frames), so that first toString came from the engine's POST-DOM DCL
//! lifecycle and the scan walked the materialized `document`/window surface —
//! ~3.5x the pre-DOM cost the MAIN world pays at fp install.
//!
//! The fix forces the scan at the TOP of the frame document-load entry, before
//! anything is parsed, so a frame realm pays the main world's pre-DOM price.
//! It is gated on `__kyIsFrameRealm` (main-world behaviour byte-identical) and
//! idempotent (`__kyEnsure('surface', …)` is once-only).
//!
//! This test is a source-level guard (fast, no engine): the snippet must be
//! present in both document-load entries, frame-gated, and the W759A
//! anti-detection surfaces must still all be installed (nothing deleted).

const PRELUDE: &str = include_str!("../src/prelude.js");

const SNIPPET: &str = "if (__kyInt.__kyIsFrameRealm) {\n                    try { Function.prototype.toString.call(function () {}); } catch (_) {}\n                }";

#[test]
fn w762a_prelude_has_the_frame_gated_pre_dom_scan_trigger() {
    assert!(PRELUDE.contains("KYVELIX-W762A"), "W762A marker missing");
    // Two load entries (the W51520 live-parse body + the W53863 forwarding
    // wrapper that Rust's frame-load host fn calls). Both are gated.
    let n_marker = PRELUDE.matches("KYVELIX-W762A").count();
    assert!(n_marker >= 2, "expected both load entries annotated, got {n_marker}");
    let n_call = PRELUDE.matches("Function.prototype.toString.call(function () {})").count();
    assert_eq!(n_call, 2, "the pre-DOM scan trigger must appear in both document-load entries");
    // Every trigger sits directly under the frame-realm gate (either indent).
    let gated = PRELUDE
        .matches("if (__kyInt.__kyIsFrameRealm) {\n                try { Function.prototype.toString.call(function () {}); } catch (_) {}\n            }")
        .count()
        + PRELUDE.matches(SNIPPET).count();
    assert_eq!(gated, 2, "each scan trigger must be gated on __kyIsFrameRealm");
    // Never fire it unconditionally for the main realm.
    assert!(
        !PRELUDE.contains("} else {\n                    try { Function.prototype.toString.call(function () {}); } catch (_) {}\n                }"),
        "scan trigger must not run for the main realm"
    );
}

#[test]
fn w762a_trigger_is_inside_the_document_load_entry() {
    // The trigger must precede the CSP/parse work of the load entry, i.e. it
    // appears after the `__kyvelix_load_document = function(` assignment and
    // before that entry's first real statement.
    for needle in [
        "__kyInt.__kyvelix_load_document = function(html, url, lastModified, scripting, contentType, referrerPolicy, csp, linkHeader) {",
    ] {
        let mut from = 0usize;
        let mut seen = 0usize;
        while let Some(pos) = PRELUDE[from..].find(needle) {
            let start = from + pos;
            let body = &PRELUDE[start..(start + 900).min(PRELUDE.len())];
            if body.contains("Function.prototype.toString.call(function () {})") {
                seen += 1;
            }
            from = start + needle.len();
        }
        assert!(seen >= 2, "both load entries must carry the trigger, saw {seen}");
    }
}

/// Nothing W759A added may be removed to buy back the cost: every heavy
/// anti-detection surface must still be installed by the prelude.
#[test]
fn w762a_w759a_surfaces_are_intact() {
    for anchor in [
        // (2) interface identity helpers + Window chain
        "const __kyW759Iface = function",
        "const __kyW759Adopt = function",
        "const __kyW759Hoist = function",
        "__kyW759WindowChain",
        // (3) navigator / screen / performance / location / history identity
        "__kyW759SingletonIdentity",
        // (4) Audio / RTC
        "AudioContext",
        "RTCPeerConnection",
        "createDataChannel",
        // (5) Notification / geolocation
        "__kyW759Notify",
        "geolocation",
    ] {
        assert!(PRELUDE.contains(anchor), "W759A surface anchor removed: {anchor}");
    }
    // (6) the navigator primitives W759A §6 added, each installed via put('X').
    for p in [
        "usb", "serial", "hid", "gpu", "locks", "wakeLock",
        "presentation", "userActivation", "scheduling", "mediaSession",
    ] {
        assert!(PRELUDE.contains(&format!("put('{p}'")), "navigator primitive '{p}' removed");
    }
}
