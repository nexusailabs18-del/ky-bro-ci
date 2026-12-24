//! KYVELIX-W762A — frame-realm eager fingerprint activation guard + W759A pin.
//!
//! W759A §11 measured a per-frame-realm regression on the cached-bytecode path:
//! `frame-load` (the `__kyvelix_load_document` host call) went ~3 ms → ~85 ms.
//! W762A attribution (A/B on the pin, no local build): with
//! `KYVELIX_PRELUDE_CACHE=0` (raw, EAGER fp) frame-load is 3.1 ms with the
//! SAME W759A prelude installed — so the tail contributes ~0 and the cost is
//! entirely fp's ONE-SHOT full surface scan (`__kyShapeFixSurface`), which
//! fp's default install-on-first-touch defers to the frame's post-load DCL.
//!
//! Fix: a FRAME realm (full_compat only) sets fp's documented opt-in eager
//! rollback `globalThis.__kyvelix_fp_eager` so fp runs the scan at install,
//! pre-DOM, exactly like the fast raw path. The flag is a SELF-DELETING
//! getter, so fp reads it once at the end of its prelude and it is gone before
//! any page script can observe it.
//!
//! This is a source-level guard (fast, no engine): the eager hook must exist,
//! be frame+non-extraction gated, self-delete, and every W759A surface must
//! still be installed (nothing deleted).

const PRELUDE: &str = include_str!("../src/prelude.js");

#[test]
fn w762a_prelude_sets_the_self_deleting_fp_eager_flag_for_frame_realms() {
    assert!(PRELUDE.contains("KYVELIX-W762A"), "W762A marker missing");
    // Exactly one eager-flag definition.
    assert_eq!(
        PRELUDE.matches("globalThis, '__kyvelix_fp_eager'").count(),
        1,
        "the fp eager flag must be defined exactly once"
    );
    // Frame-realm + non-extraction gated.
    assert!(
        PRELUDE.contains("if (__kyInt.__kyIsFrameRealm === true && __kyInt.__kyExtractMode !== true) {"),
        "eager flag must be gated to frame realms in full_compat"
    );
    // Self-deleting getter that returns FALSE (so fp does NOT activate_all —
    // units stay lazy) after explicitly running only the 'surface' scan.
    assert!(PRELUDE.contains("try { delete globalThis.__kyvelix_fp_eager; } catch (_) {}"));
    assert!(
        PRELUDE.contains("__kyvelix_fp_activate(['surface'])"),
        "the getter must run ONLY the surface scan (units stay lazy)"
    );
    assert!(
        PRELUDE.contains("return false;"),
        "the getter must return false so fp skips __kyvelix_fp_activate_all"
    );
    // Scope the negative check to THIS getter's body (the previous
    // whole-file `return true;\n },\n });` match is over-broad: unrelated
    // Proxy traps elsewhere in the 4.3 MB prelude legitimately `return
    // true;` with the same indentation — W769A observed it matching a
    // `deleteProperty` trap and failing the suite for no real reason).
    let eager_at = PRELUDE
        .find("globalThis, '__kyvelix_fp_eager'")
        .expect("eager flag definition present");
    let eager_block = &PRELUDE[eager_at..(eager_at + 900).min(PRELUDE.len())];
    assert!(
        !eager_block.contains("return true;"),
        "the getter must not return true (that would activate_all = heavier)"
    );
    // It must be the LAST statement (after the globals sweep) so it survives
    // into fp's install and is not swept away.
    let tail = &PRELUDE[PRELUDE.len().saturating_sub(1200)..];
    assert!(
        tail.contains("__kyvelix_fp_eager"),
        "eager flag must be installed at the very end of the prelude (after __kyFinalSweep)"
    );
    // The sweep really precedes it.
    let sweep = PRELUDE.find("(function __kyFinalSweep() {").expect("sweep present");
    let eager = PRELUDE.find("__kyvelix_fp_eager").unwrap();
    assert!(sweep < eager, "eager flag must come after the globals sweep");
}

/// Nothing W759A added may be removed to buy back the cost.
#[test]
fn w762a_w759a_surfaces_are_intact() {
    for anchor in [
        "const __kyW759Iface = function",
        "const __kyW759Adopt = function",
        "const __kyW759Hoist = function",
        "__kyW759WindowChain",
        "__kyW759SingletonIdentity",
        "AudioContext",
        "RTCPeerConnection",
        "createDataChannel",
        "__kyW759Notify",
        "geolocation",
    ] {
        assert!(PRELUDE.contains(anchor), "W759A surface anchor removed: {anchor}");
    }
    for p in [
        "usb", "serial", "hid", "gpu", "locks", "wakeLock",
        "presentation", "userActivation", "scheduling", "mediaSession",
    ] {
        assert!(PRELUDE.contains(&format!("put('{p}'")), "navigator primitive '{p}' removed");
    }
}
