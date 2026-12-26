//! KYVELIX-WKA105 — CWD-invariance regression test for the WPT runner.
//!
//! ## What broke (WKA92)
//!
//! `wpt_server::any_js_wrapper()` read `// META: script=` dependencies through
//! `format!("third_party/wpt/{}", test)` — a path relative to the **process
//! CWD**, not to the `--wpt-root` the run was given. Launched from anywhere but
//! the workspace root, every support script was silently dropped, so every
//! `*.any.js`/`*.window.js` that needs `../resources/utils.js` "ran zero
//! sub-tests" and was scored as a **failure**. One full run produced **138 fake
//! Pass→fail flips** (fetch 287/129/72 REG instead of 422/66/0 REG) while still
//! printing a plausible summary and exiting 0.
//!
//! ## What this test pins
//!
//! The same runner, the same corpus, the same arguments — launched from two
//! different working directories (the workspace root and a throw-away temp dir)
//! — must produce **identical setup**: the same resolved root, the same
//! expectations/baseline/results paths, the same discovered test count, the
//! same number of META-dependency-carrying tests and **zero** setup problems.
//!
//! It also proves the *loud* half of the fix: an unresolvable `--wpt-root` is a
//! named, non-zero setup error from either directory.
//!
//! ## Engine arm
//!
//! The full end-to-end assertion (identical Pass/Fail/KnownFail counts from two
//! CWDs) additionally needs the engine binary, which this crate does not build.
//! When `WPT_ENGINE_BIN` points at an executable, the arm runs the same small
//! `url` subset from both directories and asserts the counts match exactly;
//! otherwise it prints why it was not run. The setup assertions above are the
//! ones that actually failed in WKA92 and they always run.

use std::path::{Path, PathBuf};
use std::process::Command;

/// The workspace root (`<ws>/third_party/wpt` is the vendored corpus).
fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("workspace root")
}

fn runner_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_kyvelix-wpt"))
}

/// Run `kyvelix-wpt --print-setup` from `cwd` and return (stdout, exit-code).
fn print_setup_from(cwd: &Path, extra: &[&str]) -> (String, i32) {
    let mut cmd = Command::new(runner_bin());
    cmd.current_dir(cwd)
        .arg("--print-setup")
        .args(extra)
        .env_remove("KYVELIX_WPT_PORT")
        .env_remove("KYVELIX_WPT_CDP_PORT");
    let out = cmd.output().expect("spawn kyvelix-wpt --print-setup");
    let mut text = String::from_utf8_lossy(&out.stdout).to_string();
    text.push_str(&String::from_utf8_lossy(&out.stderr));
    (text, out.status.code().unwrap_or(-1))
}

/// Extract the `value` of a `KEY:  value` line from --print-setup output.
fn field(out: &str, key: &str) -> Option<String> {
    out.lines()
        .find(|l| l.starts_with(key))
        .map(|l| l[key.len()..].trim().to_string())
}

fn temp_cwd(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("wka105-cwd-{}-{}", tag, std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp cwd");
    dir
}

#[test]
fn setup_is_identical_from_the_workspace_root_and_a_foreign_cwd() {
    let ws = workspace_root();
    let foreign = temp_cwd("foreign");
    let subset = ["--subset", "fetch/api/basic"];

    let (from_ws, code_ws) = print_setup_from(&ws, &subset);
    let (from_tmp, code_tmp) = print_setup_from(&foreign, &subset);

    assert_eq!(code_ws, 0, "--print-setup failed from the workspace root:\n{from_ws}");
    assert_eq!(
        code_tmp, 0,
        "--print-setup failed from a foreign CWD (the WKA105 defect):\n{from_tmp}"
    );

    // 1. The resolved corpus root must be the same absolute path in both runs.
    let root_ws = field(&from_ws, "WPT root (resolved):").expect("root line (ws)");
    let root_tmp = field(&from_tmp, "WPT root (resolved):").expect("root line (tmp)");
    assert_eq!(root_ws, root_tmp, "root differs by CWD");
    assert_eq!(
        PathBuf::from(&root_ws),
        ws.join("third_party/wpt").canonicalize().unwrap(),
        "the resolved root is not the vendored corpus"
    );

    // 2. The derived databases are root-derived in both runs (never
    //    <cwd>/tests/wpt/…, which is what made a /tmp run read empty files).
    for key in ["WPT expectations:", "WPT baseline:", "WPT results:"] {
        let a = field(&from_ws, key).expect(key);
        let b = field(&from_tmp, key).expect(key);
        assert_eq!(a, b, "{key} differs by CWD");
        let foreign_prefix = foreign.to_string_lossy().to_string();
        assert!(
            Path::new(&a).is_absolute() && !a.starts_with(&foreign_prefix),
            "{key} is not root-derived: {a}"
        );
    }

    // 3. Identical COUNTS — the actual WKA92 measurement.
    for key in [
        "WPT preflight:",
        "WPT discovered:",
        "WPT meta-dep tests:",
        "WPT setup problems:",
    ] {
        let a = field(&from_ws, key).expect(key);
        let b = field(&from_tmp, key).expect(key);
        assert_eq!(a, b, "{key} differs between CWDs");
    }
    assert_eq!(
        field(&from_tmp, "WPT setup problems:").as_deref(),
        Some("0"),
        "unresolved support scripts from a foreign CWD:\n{from_tmp}"
    );
    // The subset really carries META-dependency tests (23 of 38), so a
    // regression that drops them cannot pass this test by discovering nothing.
    let meta = field(&from_tmp, "WPT meta-dep tests:").expect("meta line");
    let validated: usize = meta
        .split_whitespace()
        .next()
        .and_then(|n| n.parse().ok())
        .unwrap_or(0);
    assert!(
        validated >= 15,
        "expected the fetch/api/basic META-dep tests to be validated, got {meta:?}"
    );

    // 4. The generated wrapper carries its support scripts. This is the exact
    //    artifact WKA92 lost; asserted through the resolver the server uses.
    let root = PathBuf::from(&root_ws);
    let body = testkit::wpt_server::fixture_wrapper_for_test(
        &root,
        "fetch/api/basic/accept-header.any.js",
    )
    .expect("wrapper for a META-dep test");
    assert!(
        body.contains("<script src=\"../resources/utils.js\"></script>"),
        "support script dropped from the wrapper:\n{body}"
    );

    // 5. And it is CWD-independent by construction: the same call from a
    //    foreign CWD (this process is already there) yields the same bytes.
    std::env::set_current_dir(&foreign).expect("chdir");
    let again = testkit::wpt_server::fixture_wrapper_for_test(
        &root,
        "fetch/api/basic/accept-header.any.js",
    )
    .expect("wrapper from a foreign CWD");
    std::env::set_current_dir(&ws).expect("chdir back");
    assert_eq!(body, again, "wrapper depends on the process CWD");

    std::fs::remove_dir_all(&foreign).ok();
}

#[test]
fn unresolvable_wpt_root_is_a_named_nonzero_setup_error_from_any_cwd() {
    let ws = workspace_root();
    let foreign = temp_cwd("badroot");
    let bogus = foreign.join("not-a-corpus");
    std::fs::create_dir_all(&bogus).unwrap();
    let bogus_s = bogus.to_string_lossy().to_string();

    for cwd in [&ws, &foreign] {
        let (out, code) = print_setup_from(cwd, &["--wpt-root", &bogus_s]);
        assert_ne!(code, 0, "an empty --wpt-root must fail (cwd {}):\n{out}", cwd.display());
        assert!(
            out.contains("WPT setup error"),
            "failure is not named a setup error (cwd {}):\n{out}",
            cwd.display()
        );
        assert!(
            out.contains(&bogus_s),
            "failure does not name the root (cwd {}):\n{out}",
            cwd.display()
        );
        assert!(
            out.contains("resources/idlharness.js"),
            "failure does not name a missing required file (cwd {}):\n{out}",
            cwd.display()
        );
    }

    // A root that does not exist at all is likewise named + non-zero.
    let missing = foreign.join("nope");
    let (out, code) = print_setup_from(&foreign, &["--wpt-root", &missing.to_string_lossy()]);
    assert_ne!(code, 0, "{out}");
    assert!(out.contains("--wpt-root") && out.contains("does not exist"), "{out}");

    std::fs::remove_dir_all(&foreign).ok();
}

#[test]
#[ignore = "engine arm: needs WPT_ENGINE_BIN (this crate does not build the engine); run with \
            `WPT_ENGINE_BIN=<artifact>/kyvelix cargo test -p testkit --test wka105_cwd_invariance \
             -- --ignored --test-threads=1`"]
fn real_run_counts_are_identical_from_two_cwds() {
    let Ok(engine) = std::env::var("WPT_ENGINE_BIN") else {
        eprintln!("skipped: WPT_ENGINE_BIN is not set");
        return;
    };
    assert!(Path::new(&engine).is_file(), "WPT_ENGINE_BIN not a file: {engine} (skipped)");
    let ws = workspace_root();
    let foreign = temp_cwd("realrun");

    let run = |cwd: &Path, tag: &str| -> String {
        let results = foreign.join(format!("res-{tag}.json"));
        let out = Command::new(runner_bin())
            .current_dir(cwd)
            .args([
                "--subset",
                "fetch/api/basic",
                "--wpt-root",
                &ws.join("third_party/wpt").to_string_lossy(),
                "--expectations",
                &ws.join("tests/wpt/expectations.json").to_string_lossy(),
                "--baseline",
                &ws.join("tests/wpt/baseline.json").to_string_lossy(),
                "--results",
                &results.to_string_lossy(),
                "--js-backend",
                "jsc",
                "--require-engine-env",
            ])
            .env("WPT_ENGINE_BIN", &engine)
            .env("KYVELIX_WPT_PORT", "12210")
            .env("KYVELIX_WPT_CDP_PORT", "9230")
            .output()
            .expect("spawn the runner");
        let mut text = String::from_utf8_lossy(&out.stdout).to_string();
        text.push_str(&String::from_utf8_lossy(&out.stderr));
        let json = std::fs::read_to_string(&results).unwrap_or_default();
        format!("{}\n---results---\n{}", text, json)
    };

    let a = run(&ws, "ws");
    let b = run(&foreign, "tmp");
    // Same total/Pass/Fail/KnownFail/Regression counts and the same per-test
    // statuses: the WKA92 signature was 17 of 38 flipping Pass→Regression.
    let counts = |text: &str| -> Vec<String> {
        text.lines()
            .filter(|l| {
                let t = l.trim_start_matches(|c: char| c == '║' || c == ' ');
                t.starts_with("Total tests:")
                    || t.starts_with("Passed:")
                    || t.starts_with("Failed:")
                    || t.starts_with("Known Fail:")
                    || t.starts_with("Regressions:")
            })
            .map(|l| l.trim().to_string())
            .collect()
    };
    let ca = counts(&a);
    let cb = counts(&b);
    assert!(!ca.is_empty(), "no counts parsed from the workspace-root run:\n{a}");
    assert_eq!(ca, cb, "counts differ between CWDs (WKA105 regression)");
    assert!(
        !ca.iter().any(|l| l.contains("Regressions:") && !l.contains(" 0")),
        "unexpected regressions from the workspace root:\n{a}"
    );
    std::fs::remove_dir_all(&foreign).ok();
}
