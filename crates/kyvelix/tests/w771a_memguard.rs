//! KYVELIX-W771A — bounded end-to-end check of the process memory watchdog.
//!
//! These tests drive the *real* binary through the hidden
//! `--memguard-selftest <MB>` path: it allocates a caller-chosen, deliberately
//! small block (96 MiB / 8 MiB here — never an unbounded allocation), touches
//! every page and waits for the guard to end the process. They assert the
//! documented failure path (exit code 75 + the `[memguard]` line) and the
//! documented "explicit 0 = off" path.
//!
//! The unit tests for the threshold state machine (fake reader, fake clock)
//! live in `src/memguard.rs`; this file only proves the process-level wiring.

use std::io::Read;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_kyvelix")
}

/// Run the selftest binary to completion with a hard wall-clock bound so a
/// regression can never hang CI (and never leak a process).
fn run_selftest(args: &[&str], extra_env: &[(&str, &str)]) -> (Option<i32>, String) {
    let mut cmd = Command::new(bin());
    cmd.args(args)
        .env_remove("KYVELIX_MAX_RSS_MB")
        .env_remove("KYVELIX_MAX_VSZ_MB")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in extra_env.iter() {
        cmd.env(*k, *v);
    }
    let mut child = cmd.spawn().expect("spawn the kyvelix selftest");

    let deadline = Instant::now() + Duration::from_secs(60);
    let status = loop {
        if let Some(status) = child.try_wait().expect("try_wait") {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("memguard selftest did not finish within 60 s");
        }
        std::thread::sleep(Duration::from_millis(25));
    };

    let mut stderr = String::new();
    if let Some(mut pipe) = child.stderr.take() {
        let _ = pipe.read_to_string(&mut stderr);
    }
    (status.code(), stderr)
}

#[test]
fn guard_trips_a_bounded_allocation_with_the_documented_exit_code() {
    // 96 MiB resident against a 32 MiB limit: the first sample is already at
    // or above 125 % (the 40 MiB hard threshold), so the guard ends the
    // process with the documented exit code instead of letting it grow. If a
    // sample lands mid-touch, the 2 s grace window still ends it the same way.
    let (code, stderr) = run_selftest(
        &["--memguard-selftest", "96", "--mem-limit-mb", "32"],
        &[("KYVELIX_MEMGUARD_INTERVAL_MS", "25")],
    );

    assert_eq!(
        code,
        Some(75),
        "documented memguard exit code (EX_TEMPFAIL); stderr:\n{stderr}"
    );
    assert!(
        stderr.contains("[memguard]"),
        "the failure must be a clear [memguard] line; stderr:\n{stderr}"
    );
    assert!(
        stderr.contains("breach"),
        "the line must name the breach; stderr:\n{stderr}"
    );
    assert!(
        stderr.contains("rss="),
        "the line must carry the RSS; stderr:\n{stderr}"
    );
}

#[test]
fn explicit_zero_keeps_the_guard_off() {
    // `--mem-limit-mb 0` is the documented "off": the selftest allocates a
    // small block, the guard never arms, and the process reports the bounded
    // "no breach" outcome with exit code 1 (not 75).
    let (code, stderr) = run_selftest(
        &["--memguard-selftest", "8", "--mem-limit-mb", "0"],
        &[
            ("KYVELIX_MEMGUARD_INTERVAL_MS", "25"),
            ("KYVELIX_MEMGUARD_SELFTEST_MS", "250"),
        ],
    );

    assert_eq!(code, Some(1), "off means no guard exit; stderr:\n{stderr}");
    assert!(
        stderr.contains("no breach"),
        "the disabled guard must say so; stderr:\n{stderr}"
    );
    assert!(
        stderr.contains("disabled by --mem-limit-mb 0"),
        "the explicit-0 hint must be printed; stderr:\n{stderr}"
    );
}
