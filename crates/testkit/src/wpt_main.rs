//! kyvelix-wpt — WPT test runner binary.

use testkit::wpt::{run_wpt, WptConfig};
use testkit::wpt_dat::{run_dat, DatConfig};
use testkit::wpt_paths;
use std::path::{Path, PathBuf};

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().collect();

    // KYVELIX-WKA105: --print-setup — resolve + preflight + discover + validate
    // META support scripts, print the whole setup, and exit WITHOUT running a
    // test (no engine, no fixture server). This is the reproducible proof that
    // a run's setup does not depend on the process CWD: the WKA92 defect was
    // invisible to every output the runner produced.
    let print_setup = args.iter().any(|a| a == "--print-setup");

    // html5lib .dat corpus mode: `--dat <file-or-dir>` routes to the dedicated
    // tree-construction runner instead of the stock WPT runner.
    if let Some(pos) = args.iter().position(|a| a == "--dat") {
        // An explicitly named .dat path/baseline needs no corpus root; the
        // DEFAULTS do (they used to be CWD-relative, so a run from any other
        // directory silently scanned an empty corpus).
        let explicit_dat: Option<PathBuf> = args
            .get(pos + 1)
            .filter(|p| !p.starts_with("--"))
            .map(PathBuf::from);
        let explicit_dat_baseline: Option<PathBuf> = args
            .iter()
            .position(|a| a == "--dat-baseline")
            .and_then(|p| args.get(p + 1))
            .map(PathBuf::from);
        let resolved = wpt_paths::resolve_wpt_root(
            args.iter()
                .position(|a| a == "--wpt-root")
                .and_then(|p| args.get(p + 1))
                .map(Path::new),
        );
        let mut dat = match &resolved {
            Ok(root) => {
                println!("WPT root (resolved): {}", root.root.display());
                println!("WPT root source:     {}", root.source.label());
                DatConfig::for_root(root.root.clone())
            }
            Err(e) => {
                // Without a root the run is only meaningful when BOTH paths were
                // given explicitly — otherwise the defaults are unknowable.
                if explicit_dat.is_none() || explicit_dat_baseline.is_none() {
                    return Err(e);
                }
                eprintln!("[wpt-paths] WARNING: {} (both paths were given explicitly)", e);
                DatConfig::default()
            }
        };
        if let Some(p) = explicit_dat {
            dat.dat_path = p;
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

    // KYVELIX-WKA105: resolve the corpus root FIRST so the config is built
    // from it — `WptConfig::default()` would have to guess (and would warn
    // about a fallback it does not actually use). The `--wpt-root` scan below
    // is the same one the argument loop performs; the loop only re-assigns the
    // identical value.
    let early_root = wpt_paths::resolve_wpt_root(
        args.iter()
            .position(|a| a == "--wpt-root")
            .and_then(|p| args.get(p + 1))
            .map(Path::new),
    );
    let mut config = match &early_root {
        Ok(root) => WptConfig::for_root(root.root.clone()),
        Err(_) => WptConfig::default(),
    };
    // KYVELIX-WKA105: which paths the CALLER supplied. Everything not supplied
    // is derived from the resolved corpus root below — never from the process
    // CWD (WKA92: a CWD-relative corpus lookup silently dropped every META
    // support script and flipped 138 tests Pass→fail with exit code 0).
    let mut explicit_root: Option<PathBuf> = None;
    let mut explicit_expectations = false;
    let mut explicit_baseline = false;

    // Parse command line arguments
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--wpt-root" => {
                i += 1;
                if i < args.len() {
                    config.wpt_root = PathBuf::from(&args[i]);
                    explicit_root = Some(config.wpt_root.clone());
                }
            }
            "--expectations" => {
                i += 1;
                if i < args.len() {
                    config.expectations_path = PathBuf::from(&args[i]);
                    explicit_expectations = true;
                }
            }
            "--baseline" => {
                i += 1;
                if i < args.len() {
                    config.baseline_path = PathBuf::from(&args[i]);
                    explicit_baseline = true;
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

    // KYVELIX-WKA105: RESOLVE THE CORPUS ROOT BEFORE ANY OTHER PATH IS USED.
    // `--wpt-root` (canonicalised) → runner-binary ascent → build tree → named
    // setup error. The CWD is never consulted.
    let resolved_root = wpt_paths::resolve_wpt_root(explicit_root.as_deref())?;
    let root = resolved_root.root.clone();
    // Loud startup preflight: prints every resolved path and refuses to run on
    // a root that is missing required corpus files.
    wpt_paths::preflight_or_fail(&root, &resolved_root.source)?;
    config.wpt_root = root.clone();

    // Expectations/baseline defaults hang off the RESOLVED root's workspace, so
    // a run from /tmp reads the workspace's databases instead of creating
    // empty ones beside itself.
    if !explicit_expectations {
        config.expectations_path = wpt_paths::default_meta_path(&root, "expectations.json");
    }
    if !explicit_baseline {
        config.baseline_path = wpt_paths::default_meta_path(&root, "baseline.json");
    }
    println!(
        "WPT expectations:    {}",
        config.expectations_path.display()
    );
    println!("WPT baseline:        {}", config.baseline_path.display());
    {
        // `--results` when given, else `results.json` next to the baseline —
        // both root-derived, never CWD-derived.
        let results = config
            .results_path
            .clone()
            .unwrap_or_else(|| config.baseline_path.with_file_name("results.json"));
        println!("WPT results:         {}", results.display());
    }

    // KYVELIX-WKA105: --print-setup — prove the setup (and only the setup) from
    // any directory: resolved paths + preflight + discovered count + META-dep
    // validation. No engine, no fixture server, no test scored.
    if print_setup {
        config.setup_preflight = true;
        let runner = testkit::wpt::WptRunner::new(config.clone());
        let tests = runner.discover_tests()?;
        println!("WPT discovered:      {} tests", tests.len());
        let paths: Vec<String> = tests.iter().map(|t| t.path.clone()).collect();
        let (problems, examined, exempt) = wpt_paths::validate_meta_deps(&root, &paths);
        println!(
            "WPT meta-dep tests:  {} validated, {} `.https.` exempt",
            examined, exempt
        );
        println!("WPT setup problems:  {}", problems.len());
        for p in problems.iter().take(20) {
            println!("  SETUP ERROR: {}", p);
        }
        if !problems.is_empty() {
            anyhow::bail!(
                "WPT setup error: {} selected test(s) reference support scripts absent from {}",
                problems.len(),
                root.display()
            );
        }
        return Ok(());
    }

    // KYVELIX-WKA105: hard setup gate for every real run. The preflight above
    // already resolved + printed the paths; this makes the runner itself check
    // every selected test's META support scripts before scoring anything.
    config.setup_preflight = true;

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
    println!("  --wpt-root PATH       Path to WPT root directory. Default: derived from the runner");
    println!("                        binary's own location (never from the process CWD); a root");
    println!("                        that cannot be resolved is a named setup error (WKA105).");
    println!("  --expectations PATH   Path to expectations database (default: <ws>/tests/wpt/expectations.json,");
    println!("                        derived from the resolved --wpt-root)");
    println!("  --baseline PATH       Path to baseline file (default: <ws>/tests/wpt/baseline.json,");
    println!("                        derived from the resolved --wpt-root)");
    println!("  --results PATH        Path to results file (default: results.json next to baseline)");
    println!("  --print-setup         Print the resolved setup (root + source + preflight + discovered");
    println!("                        count + META support-script validation) and exit without running");
    println!("                        a test. Also the CWD-invariance check (WKA105).");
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