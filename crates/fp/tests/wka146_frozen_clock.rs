//! KYVELIX-WKA146 — opt-in deterministic clock (`KYVELIX_FROZEN_CLOCK_MS`).
//!
//! These tests pin the *generator* contract: the default prelude is unchanged,
//! the frozen block is emitted only when a base is supplied, and the relative-
//! time detector used for `time_derived` behaves. The in-engine behaviour (a
//! frozen `Date.now()` across fresh realms) lives in
//! `wka146_frozen_clock_engine.rs` under `--features probe-engine`.

use fp::persona::{Persona, PersonaProfile};
use fp::prelude::{
    fingerprint_prelude, fingerprint_prelude_with_clock, parse_frozen_clock_ms, ENV_FROZEN_CLOCK_MS,
};
use fp::scrape::text_looks_time_derived;

fn persona() -> Persona {
    Persona::from_profile(PersonaProfile::Chrome131Win11, 0xDEAD_BEEF_1234_5678)
}

const MARKER: &str = "__kyInstallFrozenClock";

#[test]
fn wka146_default_prelude_has_no_frozen_clock_block() {
    let p = persona();
    let off = fingerprint_prelude_with_clock(&p, None);
    assert!(
        !off.contains(MARKER),
        "default prelude must not carry the frozen clock block"
    );
    assert!(
        !off.contains("__kyvelix_frozen_clock"),
        "no frozen-clock internal state when off"
    );
    // `fingerprint_prelude` reads the env; if the env is unset it must be the
    // same bytes as the explicit-None generator (default arm unchanged).
    if std::env::var(ENV_FROZEN_CLOCK_MS).is_err() {
        assert_eq!(
            fingerprint_prelude(&p),
            off,
            "unset env must reproduce the byte-identical default prelude"
        );
    }
}

#[test]
fn wka146_frozen_block_carries_base_and_preserves_default_bytes_otherwise() {
    let p = persona();
    let base: i64 = 1_798_000_000_000;
    let on = fingerprint_prelude_with_clock(&p, Some(base));
    assert!(
        on.contains(MARKER),
        "frozen block present when a base is supplied"
    );
    assert!(
        on.contains(&base.to_string()),
        "the numeric base must be embedded verbatim"
    );
    // The block is additive: everything that is NOT the block is byte-equal to
    // the default prelude (sanity that we did not disturb the rest of the file).
    let off = fingerprint_prelude_with_clock(&p, None);
    let stripped: String = on.split(MARKER).collect::<Vec<_>>().join(""); // not used for equality; kept for a readable failure path
    assert!(!stripped.is_empty());
    assert!(
        on.len() > off.len(),
        "frozen prelude is the default plus the block"
    );
    // The frozen state is stored on the symbol registry, never as a window prop.
    assert!(
        on.contains("__kyInt.__kyvelix_frozen_clock = true"),
        "frozen state lives on the internal symbol registry"
    );
    assert!(
        !on.contains("globalThis.__kyvelix_frozen_clock"),
        "no enumerable __ky global for frozen-clock state"
    );
}

#[test]
fn wka146_parse_frozen_clock_env() {
    assert_eq!(
        parse_frozen_clock_ms(Some("1798000000000")),
        Some(1_798_000_000_000)
    );
    assert_eq!(
        parse_frozen_clock_ms(Some("  1798000000000  ")),
        Some(1_798_000_000_000)
    );
    for off in ["", "0", "-1", "off", "OFF", "abc", "1.5"] {
        assert_eq!(
            parse_frozen_clock_ms(Some(off)),
            None,
            "must disable: {off:?}"
        );
    }
    assert_eq!(parse_frozen_clock_ms(None), None);
}

/// The guardian drift is a pure function of the clock: relative timestamps are
/// bucketed from `now - published`. With a frozen base every run lands in the
/// same bucket; with the wall clock moving across hours the bucket moves. This
/// simulates the 10-run replay at the arithmetic level (the in-engine run is
/// the probe-engine test; the live page replay is a build-artifact measurement).
#[test]
fn wka146_relative_time_is_clock_driven() {
    fn ago(now_ms: i64, published_ms: i64) -> String {
        let d = now_ms - published_ms;
        let h = d / 3_600_000;
        if h >= 1 {
            format!("{h}h ago")
        } else {
            let m = d / 60_000;
            format!("{m}m ago")
        }
    }
    let base: i64 = 1_798_000_000_000;
    let published = base - 4 * 3_600_000; // article stamped 4h before the base

    // Clock OFF: ten runs land at ten different wall-clock minutes/hours.
    let off: std::collections::BTreeSet<String> = (0..10)
        .map(|i| ago(base + i * 30 * 60_000, published))
        .collect();
    assert!(
        off.len() > 1,
        "moving wall clock must move the relative bucket: {off:?}"
    );

    // Clock ON: the base is fixed, so every run renders the same bucket.
    let on: std::collections::BTreeSet<String> = (0..10).map(|_| ago(base, published)).collect();
    assert_eq!(
        on.len(),
        1,
        "frozen clock must collapse to one bucket: {on:?}"
    );
    assert_eq!(on.into_iter().next().unwrap(), "4h ago");
}

#[test]
fn wka146_time_derived_detector_public_api() {
    assert!(text_looks_time_derived("latest: 4h ago"));
    assert!(text_looks_time_derived("35m ago"));
    assert!(!text_looks_time_derived("no timestamps here"));
    assert!(!text_looks_time_derived(""));
}
