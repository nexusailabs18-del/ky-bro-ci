//! kyvelix-test262 — Test262 test runner binary.

use testkit::test262::{run_test262, Test262Config};
use std::path::PathBuf;

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    
    let mut config = Test262Config::default();
    
    // Parse command line arguments
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--test262-root" => {
                i += 1;
                if i < args.len() {
                    config.test262_root = PathBuf::from(&args[i]);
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
            "--subset" => {
                i += 1;
                if i < args.len() {
                    config.subset = Some(args[i].clone());
                }
            }
            "--filter" => {
                i += 1;
                if i < args.len() {
                    config.filter = Some(args[i].clone());
                }
            }
            "--update-baseline" => {
                config.update_baseline = true;
            }
            "--verbose" => {
                config.verbose = true;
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
                    config.js_backend = args[i].clone();
                }
            }
            "--parallel" => {
                config.parallel = true;
            }
            "--workers" => {
                i += 1;
                if i < args.len() {
                    config.workers = args[i].parse().unwrap_or(0);
                }
            }
            "--rotate" => {
                // Opt-in workaround: rotate to a fresh QuickJS runtime
                // every RUNTIME_ROTATION_INTERVAL tests. Off by default —
                // the long-lived-runtime GC corruption is fixed, so one
                // runtime now serves the whole run.
                config.rotate_runtimes = true;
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
    "test": "test/language/expressions/async-function-constructor.js",
    "expected": "KnownFail",
    "reason": "QuickJS async function constructor not fully implemented",
    "features": ["async", "Promise"]
  },
  {
    "test": "test/built-ins/Proxy/revocable.js",
    "expected": "KnownFail",
    "reason": "QuickJS Proxy.revocable not implemented",
    "features": ["Proxy"]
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
    
    run_test262(config)
}

fn print_help() {
    println!("kyvelix-test262 — Test262 test runner");
    println!();
    println!("Usage: kyvelix-test262 [options]");
    println!();
    println!("Options:");
    println!("  --test262-root PATH   Path to Test262 root directory (default: third_party/test262)");
    println!("  --expectations PATH   Path to expectations database (default: tests/test262/expectations.json)");
    println!("  --baseline PATH       Path to baseline file (default: tests/test262/baseline.json)");
    println!("  --subset NAME         Run only a specific subset (e.g., test/language)");
    println!("  --filter SUBSTR       Run only tests whose relative path contains SUBSTR");
    println!("  --update-baseline     Update baseline with current results");
    println!("  --verbose             Verbose output");
    println!("  --max-tests N         Maximum number of tests to run");
    println!("  --js-backend KIND     JS backend to run tests with (default: jsc; quickjs kept as the jsrt fallback, not used for measurements)");
    println!("  --parallel            Run tests in parallel across worker threads (each with its own jsrt runtime)");
    println!("  --workers N           Worker count for --parallel (default: auto, clamped to 2..=12)");
    println!("  --rotate              Rotate to a fresh jsrt runtime every 2000 tests (workaround; off by default)");
    println!("  --help                Show this help");
}