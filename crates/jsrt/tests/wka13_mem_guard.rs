//! KYVELIX-WKA13 — regression tests for the **engine memory guard**.
//!
//! A single hostile / pathological page must never be able to allocate the
//! engine (or the host) to death:
//!
//! * WKA10 measured the WPT fixture `html/syntax/parsing/html5lib_url.html`
//!   at **3.14 GB RSS / 132 % CPU** (OOM-killed inside a 4 GB cgroup);
//! * on 2026-12-24 the host was OOM-killed by a `kyvelix` at **11.6 GB RSS**
//!   (`/var/log/kern.log`, pid 550532).
//!
//! These tests pin the guard so a future wave cannot ship an uncapped
//! engine:
//!
//! 1. the engine path resolves a **non-zero** default budget (1 GiB) — the
//!    W83A "unlimited by default" regression;
//! 2. QuickJS: the budget reaches `JS_SetMemoryLimit`, and a runaway
//!    allocation under a small budget fails as a classified `Oom` (never a
//!    process abort) with the world still usable;
//! 3. JSC: the guard terminates a runaway allocation uncatchably, reports
//!    `Oom`, quarantines that world, and a **fresh world on the same
//!    runtime** works ("target survives, next navigation works"). Compiled
//!    out without `backend-jsc`;
//! 4. `#[ignore]` artifact-level: the real `kyvelix-wpt` runner on the real
//!    `html5lib_url.html` fixture stays under 2 GiB RSS and finishes in a
//!    bounded time.
//!
//! Engines here are created through the engine-agnostic seam
//! (`JsEngine::new_runtime`), exactly the way the CDP dispatcher drives a
//! backend — the code path under test is the browser's.

use jsrt::engine::{JsEngine, RuntimeOptions};
use jsrt::selector::ErrorKind;
use jsrt::JsErrorClassify;

/// A page-like allocation runaway: it keeps every chunk live, so no GC can
/// reclaim it (the `html5lib_url.html` shape — a harness accumulating
/// results, not a transient-allocation bug).
const RUNAWAY_JS: &str = "globalThis.__hog = []; \
     while (true) { __hog.push(new Array(65536).fill(1.5)); }";

fn quickjs_engine() -> jsrt::backends::quickjs::QuickJsEngine {
    jsrt::backends::quickjs::QuickJsEngine
}

/// The engine path must never fall back to "unlimited" by default.
///
/// This is the whole point of the wave: before WKA13
/// `engine_default_memory_limit()` returned `0` (unlimited), which is how
/// one page reached 11.6 GB.
#[test]
fn wka13_engine_default_budget_is_bounded() {
    // An operator override in the test environment is legitimate; the guard
    // is about the *shipped* default.
    let overridden = std::env::var_os("KYVELIX_JS_MEMORY_LIMIT_MB").is_some()
        || std::env::var_os("KYVELIX_JS_MEMORY_LIMIT").is_some();
    let limit = jsrt::runtime::engine_default_memory_limit();
    if overridden {
        eprintln!("WKA13: operator budget override in env, effective = {limit} bytes");
        return;
    }
    assert!(
        (768 * 1024 * 1024..=1024 * 1024 * 1024).contains(&limit),
        "engine_default_memory_limit = {limit} bytes, expected 768–1024 MiB"
    );
}

/// The resolved engine budget really reaches the QuickJS allocator
/// (`JS_SetMemoryLimit`) — not just a config struct.
#[test]
fn wka13_quickjs_engine_applies_budget_to_runtime() {
    if std::env::var_os("KYVELIX_GC_MEM_LIMIT").is_some() {
        eprintln!("WKA13: KYVELIX_GC_MEM_LIMIT wins over the engine budget; skipping");
        return;
    }
    let budget = jsrt::runtime::engine_default_memory_limit();
    let rt = jsrt::Runtime::with_options(jsrt::runtime::RuntimeOptions {
        memory_limit: budget,
        ..Default::default()
    })
    .expect("quickjs runtime");
    let usage = rt.used_memory();
    assert_eq!(
        usage.malloc_limit, budget as i64,
        "JS_SetMemoryLimit must carry the engine budget"
    );
}

/// QuickJS: a small budget turns a runaway allocation into a classified
/// `Oom` JS error and leaves the world usable (the allocator cap is a
/// catchable `InternalError: out of memory`, never a process abort).
#[test]
fn wka13_quickjs_runaway_is_capped_and_world_survives() {
    let engine = quickjs_engine();
    let rt = engine
        .new_runtime(RuntimeOptions {
            memory_limit: Some(16 * 1024 * 1024),
            ..Default::default()
        })
        .expect("quickjs runtime");
    let mut ctx = rt.new_context().expect("context");
    let err = ctx
        .eval(RUNAWAY_JS, "wka13-hog.js")
        .map(|_| ())
        .expect_err("16 MiB budget must stop the runaway");
    assert_eq!(err.classify(), Some(ErrorKind::Oom), "got: {err}");
    assert!(
        err.to_string().contains("out of memory"),
        "the error must name OOM: {err}"
    );
    // The runtime and context survive (QuickJS OOM is a catchable JS
    // exception; the next eval works).
    let out = ctx.eval("1 + 1", "wka13-after.js").expect("world usable");
    assert_eq!(out.to_json().as_i64(), Some(2));
}

/// The JSC half: a runaway is terminated by the guard (uncatchable
/// watchdog termination), reported as `Oom`, the blown world refuses more
/// JS, and a fresh world on the same runtime works.
#[test]
#[cfg(feature = "backend-jsc")]
fn wka13_jsc_runaway_is_capped_and_next_world_works() {
    use std::time::{Duration, Instant};

    let engine = match jsrt::backends::jsc::JscEngine::new() {
        Ok(e) => e,
        Err(e) => {
            eprintln!("WKA13: skipping JSC guard test (engine unavailable: {e})");
            return;
        }
    };
    // 64 MiB: trips within a few hundred milliseconds of allocation, far
    // above any bootstrap noise.
    let budget = 64 * 1024 * 1024usize;
    let rt = match engine.new_runtime(RuntimeOptions {
        memory_limit: Some(budget),
        ..Default::default()
    }) {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("WKA13: skipping JSC guard test (runtime unavailable: {e})");
            return;
        }
    };
    let mut ctx = rt.new_context().expect("context");
    ctx.eval("globalThis.__hog = [];", "wka13-init.js")
        .expect("init eval");

    let started = Instant::now();
    let err = ctx
        .eval(RUNAWAY_JS, "wka13-hog.js")
        .map(|_| ())
        .expect_err("64 MiB budget must stop the JSC runaway");
    assert!(
        started.elapsed() < Duration::from_secs(60),
        "guard took {:?} to fire",
        started.elapsed()
    );
    assert_eq!(err.classify(), Some(ErrorKind::Oom), "got: {err}");
    assert!(
        err.to_string().contains("out of memory"),
        "the error must name OOM: {err}"
    );

    // The blown world is quarantined: no more page JS this navigation.
    let refused = ctx
        .eval("1 + 1", "wka13-after.js")
        .map(|_| ())
        .expect_err("a world that blew its budget must not run more JS");
    assert_eq!(refused.classify(), Some(ErrorKind::Oom), "got: {refused}");

    // The target survives: a fresh world on the same runtime works.
    let mut fresh = rt.new_context().expect("fresh context");
    let out = fresh.eval("1 + 1", "wka13-fresh.js").expect("fresh world");
    assert_eq!(out.to_json().as_i64(), Some(2));
}

// ---------------------------------------------------------------------
// Artifact-level proof (ignored by default; needs a built release)
// ---------------------------------------------------------------------

/// Sum RSS (KiB) of `root` and every descendant.
#[cfg(target_os = "linux")]
fn tree_rss_kib(root: u32) -> u64 {
    let mut ppid_of: Vec<(u32, u32)> = Vec::new();
    let mut rss_of: Vec<(u32, u64)> = Vec::new();
    for entry in std::fs::read_dir("/proc").into_iter().flatten().flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        let Ok(pid) = name.parse::<u32>() else { continue };
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
            continue;
        };
        // `comm` is parenthesised and may contain spaces: split on the last ')'.
        let Some((_, rest)) = stat.rsplit_once(')') else { continue };
        let ppid = rest
            .split_whitespace()
            .nth(1)
            .and_then(|v| v.parse::<u32>().ok())
            .unwrap_or(0);
        ppid_of.push((pid, ppid));
        if let Ok(status) = std::fs::read_to_string(format!("/proc/{pid}/status")) {
            let mut rss = 0u64;
            for line in status.lines() {
                if let Some(kb) = line.strip_prefix("VmRSS:") {
                    rss = kb
                        .split_whitespace()
                        .next()
                        .and_then(|v| v.parse::<u64>().ok())
                        .unwrap_or(0);
                }
            }
            rss_of.push((pid, rss));
        }
    }
    let mut members = vec![root];
    let mut index = 0;
    while index < members.len() {
        let parent = members[index];
        index += 1;
        for (pid, ppid) in &ppid_of {
            if *ppid == parent && !members.contains(pid) {
                members.push(*pid);
            }
        }
    }
    rss_of
        .iter()
        .filter(|(pid, _)| members.contains(pid))
        .map(|(_, rss)| *rss)
        .sum()
}

/// The hostile input, end to end: the real WPT runner navigates the real
/// `html5lib_url.html`.
///
/// Uncapped it reached 3.14 GB (WKA10) / >3.2 GB after 200 s (WKA13
/// reproduction). With the guard it must stay under 2 GiB and finish
/// (bounded failure — the fixture is a long-known non-passing WPT case, so a
/// failure *status* is correct; a runaway is not).
///
/// Run with a built artifact:
/// `WPT_ENGINE_BIN=/path/kyvelix KYVELIX_WPT_BIN=/path/kyvelix-wpt cargo
///  test -p jsrt --features backend-jsc --test wka13_mem_guard -- --ignored
///  --test-threads=1 wka13_artifact`
#[test]
#[ignore = "artifact-level: needs WPT_ENGINE_BIN + KYVELIX_WPT_BIN"]
#[cfg(target_os = "linux")]
fn wka13_artifact_hostile_html5lib_is_memory_bounded() {
    use std::process::Command;
    use std::time::{Duration, Instant};

    let engine = std::env::var("WPT_ENGINE_BIN").expect("WPT_ENGINE_BIN (built kyvelix)");
    let wpt = std::env::var("KYVELIX_WPT_BIN").expect("KYVELIX_WPT_BIN (built kyvelix-wpt)");
    let out_dir = std::env::temp_dir().join(format!("wka13-{}", std::process::id()));
    std::fs::create_dir_all(&out_dir).expect("temp dir");
    let results = out_dir.join("hostile.json");
    let baseline = out_dir.join("empty-baseline.json");
    std::fs::write(&baseline, b"{}").expect("baseline");

    let script = format!(
        "WPT_ENGINE_BIN={engine} exec {wpt} --subset html/syntax/parsing \
         --filter html5lib_url --baseline {baseline} --results {results} \
         --max-tests 1",
        baseline = baseline.display(),
        results = results.display(),
    );
    // `setsid` gives the runner its own process group so a timeout can kill
    // the runner *and* the engine it spawned without touching the test.
    let mut child = Command::new("setsid")
        .arg("bash")
        .arg("-c")
        .arg(&script)
        .spawn()
        .expect("spawn kyvelix-wpt");
    let pid = child.id();
    let start = Instant::now();
    let deadline = Duration::from_secs(420);
    let mut peak = 0u64;
    let mut finished = false;
    while start.elapsed() < deadline {
        peak = peak.max(tree_rss_kib(pid));
        if matches!(child.try_wait(), Ok(Some(_))) {
            finished = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    if !finished {
        // Kill the whole group (negative pid), never the test's own.
        let _ = Command::new("kill").arg("-9").arg(format!("-{pid}")).status();
        let _ = child.wait();
    }
    eprintln!(
        "WKA13 artifact: html5lib_url peak tree RSS = {peak} KiB ({:.2} GiB), elapsed {:?}, finished={finished}",
        peak as f64 / 1024.0 / 1024.0,
        start.elapsed()
    );
    assert!(
        peak < 2 * 1024 * 1024,
        "hostile fixture peaked at {peak} KiB (>2 GiB) — the memory guard did not hold"
    );
    assert!(finished, "hostile fixture did not finish within {deadline:?}");
    let _ = std::fs::remove_dir_all(&out_dir);
}
