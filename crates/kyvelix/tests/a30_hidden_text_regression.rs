//! A30 — hidden text must never reach scrape output (all fixtures, one gate).
//!
//! The assertion table (which tokens are inside `display:none` /
//! `visibility:hidden` elements, and which control tokens prove the page was
//! really extracted) lives in `tools/measure/a30/hidden_text_gate.py`, which is
//! also runnable by hand against a shipped artifact. This test drives the same
//! gate against the binary built by this crate, so CI fails on the first
//! fixture whose hidden text leaks.
//!
//! `A27` (`crates/cdp/tests/wka117_content_integrity.rs`) pins the visibility
//! decisions as pure functions; this is the separate, broader end-to-end gate.

use std::process::Command;

const GATE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../tools/measure/a30/hidden_text_gate.py"
);

const FIXTURES: [&str; 8] = [
    "hidden-mechs.html",
    "hidden-mechs-all.html",
    "hidden-mechs-extra.html",
    "tier0-hides.html",
    "same-origin.html",
    "over-cap.html",
    "hidden-negative-control.html",
    "hidden-inline-only.html",
];

fn run_gate(mode: &str) -> (bool, String) {
    let engine = env!("CARGO_BIN_EXE_kyvelix");
    let out = Command::new("python3")
        .args([GATE, "--engine", engine, "--mode", mode])
        .output()
        .expect("python3 is required to run the A30 gate");
    let log = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    (out.status.success(), log)
}

#[test]
fn a30_no_hidden_text_leaks() {
    let (ok, log) = run_gate("clean");
    for page in FIXTURES {
        assert!(
            log.contains(&format!("ok   {page}")),
            "hidden text leaked (or the visible control vanished) for {page}:\n{log}"
        );
    }
    assert!(ok, "A30 gate reported failures:\n{log}");
}

#[test]
#[ignore = "slow; run with --ignored to prove the gate goes red when the plan is off"]
fn a30_gate_has_teeth() {
    let (ok, log) = run_gate("leak");
    assert!(
        ok && log.contains("gate is red as required"),
        "the gate stayed green with the visibility plan disabled — it cannot \
         catch a leak:\n{log}"
    );
}
