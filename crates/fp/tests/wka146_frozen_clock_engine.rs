//! KYVELIX-WKA146 — in-engine proof that the opt-in frozen clock
//! (`KYVELIX_FROZEN_CLOCK_MS`) makes a fresh realm render clock-derived text
//! identically across runs, while the default arm keeps the wall clock.
//!
//! Runs in the real QuickJS backend (the `probe-engine` fp job in CI installs
//! engine-level `performance`, so `timeOrigin`/`now` are live). The guardian
//! `4h ago` drift is a pure `Date.now()` artefact; this test reproduces that
//! arithmetic against the actual prelude rather than a live fetch.

#![cfg(feature = "probe-engine")]

use fp::persona::{Persona, PersonaProfile};
use fp::prelude::fingerprint_prelude_with_clock;
use jsrt::backends::quickjs::QuickJsEngine;
use jsrt::engine::{JsContextHandle, JsEngine, RuntimeOptions};

const BASE: i64 = 1_577_836_800_000; // 2020-01-01T00:00:00Z — clearly "frozen"

fn persona() -> Persona {
    Persona::from_profile(PersonaProfile::Chrome131Win11, 0xDEAD_BEEF_1234_5678)
}

fn bootstrap() -> &'static str {
    "globalThis[Symbol.for('kyvelix.internal')] = Object.create(null); \
     globalThis.window = globalThis; \
     globalThis.screen = {width:1920,height:1080,availWidth:1920,availHeight:1040,colorDepth:24,pixelDepth:24,orientation:{type:'landscape-primary',angle:0}}; \
     globalThis.navigator = {}; 'ok'"
}

fn probe_js(published: i64) -> String {
    format!(
        r#"(function(){{
            var now1 = Date.now();
            var now2 = Date.now();
            var P = {published};
            var d = now1 - P;
            var h = Math.floor(d/3600000);
            var ago = (h >= 1) ? (h + 'h ago') : (Math.floor(d/60000) + 'm ago');
            var dateGet = new Date().getTime();
            var skew = null;
            try {{ skew = Date.now() - (performance.timeOrigin + performance.now()); }} catch (e) {{}}
            return JSON.stringify({{
                now: now1, now2: now2, ago: ago, dateGet: dateGet,
                name: Date.name, ctorOk: (Date.prototype.constructor === Date),
                kyFrozen: Object.getOwnPropertyNames(globalThis).filter(function(n){{return n.indexOf('__ky') === 0 && /frozen|clock/i.test(n);}}).length,
                hasPerf: (typeof performance !== 'undefined'), skew: skew
            }});
        }})()"#
    )
}

fn run_world(prelude: &str, published: i64) -> serde_json::Value {
    let mut ctx = QuickJsEngine
        .new_runtime(RuntimeOptions::default())
        .expect("quickjs runtime")
        .new_context()
        .expect("quickjs context");
    let eval = |ctx: &mut dyn JsContextHandle, code: &str, file: &str| -> String {
        ctx.eval_and_run_jobs(code, file)
            .unwrap_or_else(|e| panic!("{file}: {e}"))
            .to_json()
            .as_str()
            .unwrap_or_default()
            .to_string()
    };
    let _ = eval(&mut *ctx, bootstrap(), "wka146-boot.js");
    let _ = eval(&mut *ctx, prelude, "fp-prelude.js");
    let out = eval(&mut *ctx, &probe_js(published), "wka146-probe.js");
    serde_json::from_str(&out).unwrap_or_else(|e| panic!("bad probe json: {e}: {out}"))
}

#[test]
fn wka146_frozen_clock_collapses_ten_realms_to_one_render() {
    let p = persona();
    let prelude = fingerprint_prelude_with_clock(&p, Some(BASE));
    let published = BASE - (4 * 3600 + 30 * 60) * 1000; // → "4h ago" at BASE

    let mut buckets = std::collections::BTreeSet::new();
    for i in 0..10 {
        let v = run_world(&prelude, published);
        let now = v["now"].as_i64().expect("now");
        let now2 = v["now2"].as_i64().expect("now2");
        assert!(
            (now - BASE).abs() < 120_000,
            "run {i}: Date.now()={now} must be anchored to the frozen base {BASE}"
        );
        assert!(
            now2 >= now,
            "run {i}: clock must be monotonic within a navigation"
        );
        assert_eq!(
            v["ago"].as_str().unwrap(),
            "4h ago",
            "run {i}: relative bucket"
        );
        let date_get = v["dateGet"].as_i64().expect("dateGet");
        assert!(
            (date_get - now).abs() < 5_000,
            "run {i}: new Date() must use the frozen clock (got {date_get} vs {now})"
        );
        assert_eq!(
            v["name"].as_str().unwrap(),
            "Date",
            "run {i}: Date.name preserved"
        );
        assert_eq!(
            v["ctorOk"].as_bool(),
            Some(true),
            "run {i}: Date.prototype.constructor"
        );
        assert_eq!(
            v["kyFrozen"].as_u64(),
            Some(0),
            "run {i}: frozen state must not be an enumerable global"
        );
        assert_eq!(
            v["hasPerf"].as_bool(),
            Some(true),
            "run {i}: performance present"
        );
        if let Some(skew) = v["skew"].as_f64() {
            assert!(
                skew.abs() < 1_000.0,
                "run {i}: timeOrigin skew {skew} ms (W755A)"
            );
        }
        buckets.insert(v["ago"].as_str().unwrap().to_string());
    }
    assert_eq!(
        buckets.len(),
        1,
        "ten frozen runs must render ONE bucket: {buckets:?}"
    );
}

#[test]
fn wka146_clock_off_keeps_the_wall_clock() {
    let p = persona();
    let prelude = fingerprint_prelude_with_clock(&p, None);
    let published = BASE - (4 * 3600 + 30 * 60) * 1000;
    for i in 0..3 {
        let v = run_world(&prelude, published);
        let now = v["now"].as_i64().expect("now");
        assert!(
            (now - BASE).abs() > 1_000_000_000,
            "run {i}: default arm must keep the real wall clock, not the frozen base"
        );
        assert_ne!(
            v["ago"].as_str().unwrap(),
            "4h ago",
            "run {i}: unfrozen clock diverges"
        );
        assert_eq!(
            v["kyFrozen"].as_u64(),
            Some(0),
            "run {i}: frozen state must not be an enumerable global"
        );
        if let Some(skew) = v["skew"].as_f64() {
            assert!(
                skew.abs() < 1_000.0,
                "run {i}: timeOrigin skew {skew} ms (W755A)"
            );
        }
    }
}
