//! jsrt-test262 — Test262 runner CLI for the jsrt QuickJS VM tier.
//!
//! KYVELIX-W274A: the real harness behind `make test262`. Runs the vendored
//! Test262 suite (`third_party/test262`) against the jsrt QuickJS engine in
//! strict VM-only mode (the mode of the frozen strict baseline), prints
//! pass/fail/skip summary counts, and can write a machine-readable results
//! JSON report.
//!
//! Examples:
//! ```text
//! jsrt-test262 --filter built-ins/Array/prototype/indexOf
//! jsrt-test262 --subset test/built-ins/Array --max-tests 200 --verbose
//! jsrt-test262 --list --subset test/language
//! jsrt-test262 --output /path/results.json
//! ```
//!
//! Exit codes: 0 = no failures (skips allowed), 1 = at least one failure,
//! 2 = usage / setup error.

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use jsrt::test262::{
    RunMode, RunReport, RunnerConfig, Test262Runner, VM_ONLY_TIER,
};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut config = RunnerConfig::default();
    let mut output: Option<PathBuf> = None;
    let mut list_only = false;
    let mut tier = VM_ONLY_TIER.to_string();

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--root" => {
                i += 1;
                let Some(v) = args.get(i) else {
                    return usage("--root needs a path");
                };
                config.test262_root = PathBuf::from(v);
            }
            "--tier" => {
                i += 1;
                let Some(v) = args.get(i) else {
                    return usage("--tier needs a value");
                };
                tier = v.clone();
            }
            "--mode" => {
                i += 1;
                let Some(v) = args.get(i) else {
                    return usage("--mode needs a value");
                };
                match RunMode::parse(v) {
                    Some(m) => config.mode = m,
                    None => return usage(&format!("unknown --mode '{v}' (strict|sloppy|both)")),
                }
            }
            "--filter" => {
                i += 1;
                let Some(v) = args.get(i) else {
                    return usage("--filter needs a substring");
                };
                config.filter = Some(v.clone());
            }
            "--subset" => {
                i += 1;
                let Some(v) = args.get(i) else {
                    return usage("--subset needs a path");
                };
                config.subset = Some(v.clone());
            }
            "--max-tests" => {
                i += 1;
                let Some(v) = args.get(i) else {
                    return usage("--max-tests needs a number");
                };
                match v.parse::<usize>() {
                    Ok(n) => config.max_tests = Some(n),
                    Err(_) => return usage(&format!("--max-tests: not a number: {v}")),
                }
            }
            "--timeout-ms" => {
                i += 1;
                let Some(v) = args.get(i) else {
                    return usage("--timeout-ms needs a number");
                };
                match v.parse::<u64>() {
                    Ok(ms) => config.timeout = Duration::from_millis(ms),
                    Err(_) => return usage(&format!("--timeout-ms: not a number: {v}")),
                }
            }
            "--output" => {
                i += 1;
                let Some(v) = args.get(i) else {
                    return usage("--output needs a path");
                };
                output = Some(PathBuf::from(v));
            }
            "--list" => list_only = true,
            "--verbose" => config.verbose = true,
            "--help" | "-h" => {
                print_help();
                return ExitCode::SUCCESS;
            }
            other => return usage(&format!("unknown argument: {other}")),
        }
        i += 1;
    }

    // Tier gate: the VM-only tier is the QuickJS bytecode interpreter that
    // backs every jsrt context. The native/AOT/V8 tiers are separate
    // feature-gated backends and must never be mixed into this gate.
    if tier != VM_ONLY_TIER {
        return usage(&format!(
            "unsupported --tier '{tier}' (only '{VM_ONLY_TIER}' is supported)"
        ));
    }

    let mut runner = match Test262Runner::new(config) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("jsrt-test262: {e}");
            return ExitCode::from(2);
        }
    };

    if list_only {
        match runner.discover() {
            Ok(tests) => {
                for t in &tests {
                    println!("{}", t.relative_path);
                }
                eprintln!("jsrt-test262: {} tests discovered", tests.len());
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("jsrt-test262: {e}");
                ExitCode::from(2)
            }
        }
    } else {
        match runner.run_all() {
            Ok(report) => {
                print_summary(&report);
                if let Some(path) = output {
                    if let Some(parent) = path.parent() {
                        if !parent.as_os_str().is_empty() {
                            let _ = std::fs::create_dir_all(parent);
                        }
                    }
                    match serde_json::to_string_pretty(&report) {
                        Ok(json) => {
                            if let Err(e) = std::fs::write(&path, json) {
                                eprintln!("jsrt-test262: failed to write {path:?}: {e}");
                                return ExitCode::from(2);
                            }
                            eprintln!("jsrt-test262: results written to {}", path.display());
                        }
                        Err(e) => {
                            eprintln!("jsrt-test262: failed to serialize report: {e}");
                            return ExitCode::from(2);
                        }
                    }
                }
                if report.summary.fail == 0 {
                    ExitCode::SUCCESS
                } else {
                    ExitCode::from(1)
                }
            }
            Err(e) => {
                eprintln!("jsrt-test262: {e}");
                ExitCode::from(2)
            }
        }
    }
}

fn print_summary(report: &RunReport) {
    let s = &report.summary;
    println!(
        "jsrt-test262: tier={} mode={} engine={}",
        report.tier, report.mode, report.engine
    );
    println!("discovered: {}", s.discovered);
    println!("pass: {}", s.pass);
    println!("fail: {}", s.fail);
    println!("skip: {}", s.skip);
    println!("duration_ms: {}", s.duration_ms);

    // Surface the first few failures with their reasons.
    let failures: Vec<_> = report
        .results
        .iter()
        .filter(|r| matches!(r.status, jsrt::test262::TestStatus::Fail))
        .take(20)
        .collect();
    if !failures.is_empty() {
        println!("failures (first {}):", failures.len());
        for f in &failures {
            match &f.message {
                Some(m) => println!("  FAIL {} — {m}", f.test),
                None => println!("  FAIL {}", f.test),
            }
        }
        let total_fail = s.fail;
        if total_fail > failures.len() {
            println!("  ... and {} more", total_fail - failures.len());
        }
    }
}

fn usage(msg: &str) -> ExitCode {
    eprintln!("jsrt-test262: {msg}");
    print_help();
    ExitCode::from(2)
}

fn print_help() {
    println!("jsrt-test262 — Test262 runner (strict VM-only tier)");
    println!();
    println!("Usage: jsrt-test262 [options]");
    println!();
    println!("Options:");
    println!("  --root PATH       Test262 root directory (default: third_party/test262)");
    println!("  --tier TIER       Only 'vm-only' (default) — the QuickJS VM backend");
    println!("  --mode MODE       strict (default) | sloppy | both");
    println!("  --filter SUBSTR   Keep only tests whose root-relative path contains SUBSTR");
    println!("  --subset PATH     Walk only <root>/<subset> (e.g. test/built-ins/Array)");
    println!("  --max-tests N     Run at most N tests (after filtering)");
    println!("  --timeout-ms N    Per-eval deadline in ms (default: 10000)");
    println!("  --output PATH     Write the results JSON report to PATH");
    println!("  --list            List discovered tests and exit");
    println!("  --verbose         Per-test progress lines");
    println!("  --help            Show this help");
    println!();
    println!("Exit codes: 0 = no failures, 1 = failures present, 2 = usage/setup error.");
}