//! kyvelix-wpt — WPT test runner binary.

use testkit::wpt::{run_wpt, WptConfig};
use testkit::wpt_dat::{run_dat, DatConfig};
use std::path::PathBuf;

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().collect();

    // html5lib .dat corpus mode: `--dat <file-or-dir>` routes to the dedicated
    // tree-construction runner instead of the stock WPT runner.
    if let Some(pos) = args.iter().position(|a| a == "--dat") {
        let mut dat = DatConfig::default();
        if let Some(p) = args.get(pos + 1) {
            dat.dat_path = PathBuf::from(p);
        }
        let mut i = pos + 2;
        while i < args.len() {
            match args[i].as_str() {
                "--dat-baseline" => {
                    i += 1;
                    if i < args.len() {
                        dat.baseline_path = PathBuf::from(&args[i]);
                    }
                }
                "--update-dat-baseline" => dat.update_baseline = true,
                "--max-cases" => {
                    i += 1;
                    if i < args.len() {
                        dat.max_cases = args[i].parse().ok();
                    }
                }
                "--filter" => {
                    i += 1;
                    if i < args.len() {
                        dat.filter = Some(args[i].clone());
                    }
                }
                "--verbose" => dat.verbose = true,
                _ => {}
            }
            i += 1;
        }
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
        return rt.block_on(run_dat(dat));
    }

    let mut config = WptConfig::default();
    
    // Parse command line arguments
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--wpt-root" => {
                i += 1;
                if i < args.len() {
                    config.wpt_root = PathBuf::from(&args[i]);
                }
            }
            "--expectations" => {
                i += 1;
                if i < args.len() {
                    config.expectations_path = PathBuf::from(&args[i]);
                }
            }
            "--baseline" => {
                i += 1;
                if i < args.len() {
                    config.baseline_path = PathBuf::from(&args[i]);
                }
            }
            "--results" => {
                i += 1;
                if i < args.len() {
                    config.results_path = Some(PathBuf::from(&args[i]));
                }
            }
            "--skip-done" => {
                config.skip_done = true;
            }
            // KYVELIX-W108A: lint-only mode. Reports expectations entries
            // whose reason blames a fixture the fixture server now serves
            // (stale reason) plus entries whose test file is gone. Read-only:
            // expectations.json is never rewritten (the controller owns
            // baseline updates). Exits 1 when a stale reason is found.
            "--check-expectations" => {
                config.check_expectations = true;
            }
            // KYVELIX-W114A: refuse to run against an unpinned engine
            // binary. Without it the fallback search silently picks the
            // most-recently-modified candidate — which may be a stale build.
            "--require-engine-env" => {
                config.require_engine_env = true;
            }
            "--subset" => {
                i += 1;
                if i < args.len() {
                    config.subsets = vec![args[i].clone()];
                }
            }
            "--update-baseline" => {
                config.update_baseline = true;
            }
            "--verbose" => {
                config.verbose = true;
            }
            "--filter" => {
                i += 1;
                if i < args.len() {
                    config.filter = Some(args[i].clone());
                }
            }
            "--dry-run" => {
                config.dry_run = true;
            }
            "--max-tests" => {
                i += 1;
                if i < args.len() {
                    config.max_tests = args[i].parse().ok();
                }
            }
            "--js-backend" => {
                i += 1;
                if i < args.len() {
                    config.js_backend = Some(args[i].clone());
                }
            }
            // KYVELIX-WKA43: per-test DCL budgets. Default: 30 s / 300 s /
            // 10 s; the long tier is above the known-slow fixtures
            // (characterSet-normalization-1/-2 need 120-145 s of per-frame
            // realm bootstrap), so a budget kill is not scored as a
            // semantics failure. Flag > env (WPT_TIMEOUT_*_MS) > default.
            "--timeout-ms" => {
                i += 1;
                if i < args.len() {
                    config.timeouts = config.timeouts.with_overrides(args[i].parse().ok(), None);
                }
            }
            "--timeout-long-ms" => {
                i += 1;
                if i < args.len() {
                    config.timeouts = config.timeouts.with_overrides(None, args[i].parse().ok());
                }
            }
            "--help" => {
                print_help();
                return Ok(());
            }
            _ => {}
        }
        i += 1;
    }
    
    // Create expectations file if it doesn't exist
    if !config.expectations_path.exists() {
        if let Some(parent) = config.expectations_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let default_expectations = r#"[
  {
    "test": "html/syntax/parsing/html5lib_tests/parsing/01.html",
    "expected": "KnownFail",
    "reason": "Parser difference - known limitation"
  }
]"#;
        std::fs::write(&config.expectations_path, default_expectations)?;
    }
    
    // Create baseline file if it doesn't exist
    if !config.baseline_path.exists() {
        if let Some(parent) = config.baseline_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&config.baseline_path, "{}")?;
    }
    
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    
    rt.block_on(run_wpt(config))
}

fn print_help() {
    println!("kyvelix-wpt — WPT test runner");
    println!();
    println!("Usage: kyvelix-wpt [options]");
    println!();
    println!("Options:");
    println!("  --wpt-root PATH       Path to WPT root directory (default: third_party/wpt)");
    println!("  --expectations PATH   Path to expectations database (default: tests/wpt/expectations.json)");
    println!("  --baseline PATH       Path to baseline file (default: tests/wpt/baseline.json)");
    println!("  --results PATH        Path to results file (default: results.json next to baseline)");
    println!("  --skip-done           Skip tests already present in the results file (resume).");
    println!("                        MERGES: prior per-test statuses are kept and the results");
    println!("                        file is rewritten as the union (new entries win).");
    println!("  --check-expectations  Lint expectations.json for stale reasons and exit (no run).");
    println!("                        Flags entries whose reason blames a missing fixture / 404");
    println!("                        that the fixture server now serves. Read-only — never");
    println!("                        rewrites expectations.json. Exits 1 when a stale reason");
    println!("                        is found, 0 when clean.");
    println!("  --require-engine-env  Hard-error when WPT_ENGINE_BIN is unset (no fallback).");
    println!("                        The runner otherwise resolves the most-recently-modified");
    println!("                        engine candidate and announces it at startup; this flag");
    println!("                        makes long verification runs pin the engine explicitly.");
    println!("  --subset NAME         Run only a specific subset (e.g., html/syntax/parsing)");
    println!("  --filter SUBSTR       Run only tests whose path contains SUBSTR");
    println!("  --max-tests N         Maximum number of tests to run");
    println!("  --js-backend KIND     Force JS backend (e.g., jsc, quickjs)");
    println!("  --timeout-ms N        Per-test budget (ms) for the default tier (default 30000).");
    println!("  --timeout-long-ms N   Per-test budget (ms) for `<meta name=timeout content=long>`");
    println!("                        (default 300000; the two known-slow fixtures need 120-145 s).");
    println!("  --dry-run             List discovered tests and exit (no engine)");
    println!("  --update-baseline     Update baseline with current results");
    println!("  --verbose             Verbose output");
    println!("  --help                Show this help");
    println!();
    println!("html5lib .dat corpus mode:");
    println!("  --dat PATH            Run tree-construction .dat corpus (file or dir).");
    println!("                        Routes to the dedicated runner (bypasses the above).");
    println!("  --dat-baseline PATH   Baseline file (default: tests/wpt/dat-baseline.json)");
    println!("  --update-dat-baseline Write current results to the baseline");
    println!("  --max-cases N         Cap cases per file");
    println!("  --filter SUBSTR       Only cases whose #data/#description contains SUBSTR");
}