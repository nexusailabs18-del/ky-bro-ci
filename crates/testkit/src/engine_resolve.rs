//! engine_resolve — shared engine-binary resolution for every testkit runner.
//!
//! KYVELIX-W114A added provenance-carrying resolution to the WPT runner
//! (`wpt.rs`): a startup banner naming the exact binary measured, a loud
//! staleness warning when the fallback search picks a binary older than the
//! sources, and `--require-engine-env` to refuse unpinned runs. The same
//! silent-fallback hazard existed in the two other runners — the html5lib
//! `.dat` corpus runner (`wpt_dat.rs::find_engine_binary`) and the
//! CI-enforced bench gate (`bench_gate.rs::find_release_binary`) — where a
//! stale binary silently passes or fails the wrong thing.
//!
//! KYVELIX-W117A moves the resolution machinery here so all three runners
//! share one implementation:
//!
//! * [`resolve_engine_binary`] — env pin → fallback search, with provenance
//!   (path, mtime, size) and the staleness signal attached. Pure: every
//!   input is a parameter, so it unit-tests against fixture directories.
//! * [`EngineResolution::banner`] — the one-line startup announcement.
//! * [`EngineResolution::stale_reason`] / [`EngineResolution::stale_warning`]
//!   — why a fallback binary looks stale (never a pin).
//! * [`announce`] — banner (stdout) + warning (stderr) in one call.
//! * [`ensure_fresh_for_gate`] — the bench-gate policy: a stale fallback
//!   binary is a HARD error unless explicitly overridden, because the gate
//!   is CI-enforced and must never silently measure a stale engine.
//!
//! KYVELIX-W189A adds the engine address-space cap (`ulimit -v`) to the same
//! shared home, because W187A raised the WPT runner's default to 4 GiB while
//! the `.dat` corpus runner kept its own hardcoded 1 GiB — the two runners
//! silently disagreed about the same guard:
//!
//! * [`DEFAULT_ENGINE_VLIMIT_KB`] / [`engine_vlimit_kb`] /
//!   [`engine_vlimit_kb_from`] — the 16 GiB default (W336A: JSC address space
//!   outgrew 4 GiB by ~20 tabs, so the VSZ cap aborted a legit 100-tab soak)
//!   plus the `WPT_ENGINE_VLIMIT_KB` override (`0` disables).
//! * [`engine_vlimit_prefix`] — the `ulimit -v N; ` shell prefix (empty when
//!   disabled).
//! * [`engine_exec_command`] — the one spawn line every runner builds.
//!
//! Only fallback resolutions can be stale: an explicit `WPT_ENGINE_BIN` pin
//! is an intentional freeze (long verification runs pin a copy so dev
//! rebuilds cannot change the engine under a live run) and is never
//! second-guessed.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result};

/// Environment variable pinning the engine binary explicitly. An empty
/// value is a mistake, not a pin — [`engine_env_pin`] filters it out so the
/// fallback search (or a hard requirement) applies.
pub const ENGINE_ENV_VAR: &str = "WPT_ENGINE_BIN";

/// Workspace source tree used for the staleness comparison. The runners are
/// invoked from the workspace root (`make wpt`, `make bench-gate`), like
/// their other relative paths (third_party/wpt, tests/wpt/…).
pub const ENGINE_SOURCE_ROOT: &str = "crates";

/// Absolute-age backstop for the fallback search when no source tree can be
/// found to compare against (runner started outside the workspace).
pub const STALE_FALLBACK_MAX_AGE: Duration = Duration::from_secs(7 * 24 * 60 * 60);

// ===========================================================================
// Engine address-space cap (ulimit -v)
// ===========================================================================

/// Environment variable overriding the engine address-space cap, in KiB.
/// `0` disables the cap entirely; any other parseable value replaces the
/// default in both directions.
pub const ENGINE_VLIMIT_ENV_VAR: &str = "WPT_ENGINE_VLIMIT_KB";

/// Default engine address-space cap (KiB). See [`engine_vlimit_prefix`].
///
/// KYVELIX-W131A: this cap is load-bearing, not merely defensive. It is what
/// converts an engine runaway into a fast, bounded failure: `url/failure.html`
/// spins at ~100% CPU and grows RSS ~50 MB/s (47 MB -> 1.08 GB in 20 s), and
/// under this cap the engine aborts with "memory allocation of N bytes failed"
/// instead of OOM-killing the host. Raising the default only trades that abort
/// for a slower timeout — the test fails either way, because the runaway is an
/// engine bug. Operators who need headroom for a legitimate heavy page can
/// raise it with [`ENGINE_VLIMIT_ENV_VAR`].
///
/// KYVELIX-W187A: raised 1 GiB (1024*1024) -> 4 GiB (4*1024*1024) because the
/// 1 GiB default sat below the LEGITIMATE steady-state footprint of a heavy
/// page, not merely below a runaway's. W184A measured, for the two
/// `dom/nodes/Document-characterSet-normalization-{1,2}.html` fixtures:
///
///  * ~6.8 MB of address space per live frame realm — each `<iframe>` costs a
///    fresh QuickJS context plus the full Web API registry, prelude bytecode
///    install and per-frame host fns (`cdp` `create_frame_context`), which is
///    ~6 MB even for an empty `srcdoc` frame (200 empty iframes = +1.21 GB);
///  * those fixtures hold ~105 frames alive at once, so frame realms alone
///    are ~0.71 GB, and with the engine's startup VSZ reservation on top the
///    total crosses ~1.06 GB — over the old 1 GiB cap;
///  * the symptom was the engine being killed mid-test, surfacing only as
///    "WebSocket protocol error: Connection reset without closing handshake",
///    which reads like a CDP bug and cost a full wave to root-cause.
///
/// W187A re-measured the peak engine VSZ with the cap disabled
/// (`WPT_ENGINE_VLIMIT_KB=0`), one engine per test:
///
///  * debug engine (VSZ ~365 MB at startup): peak ~1.48 GB — the old 1 GiB
///    cap killed it, and `WPT_ENGINE_VLIMIT_KB=1048576` still kills it today,
///    which is the direct proof that 1 GiB is genuinely too small;
///  * release engine (VSZ ~36 MB at startup): peak ~0.80 GB — it survives
///    1 GiB, which is why the regression only reproduces on a debug engine.
///
/// 4 GiB keeps the runaway guard intact (a runaway still aborts, just later)
/// while giving the measured worst case ~2.7x headroom. The env override
/// still works in both directions: `WPT_ENGINE_VLIMIT_KB=0` disables the cap
/// entirely, and a smaller value restores the old 1 GiB behaviour.
///
/// KYVELIX-W336A: raised 4 GiB (4*1024*1024) -> 16 GiB (16*1024*1024) because
/// the JSC backend's per-tab address space (~106 MB/tab measured, running VSZ
/// rather than RSS) crosses a 4 GiB cap at roughly 20 tabs, which aborted the
/// §12 100-tab soak with "memory allocation of N bytes failed" — a legitimate
/// page shape, not a runaway. The runaway guard itself is unchanged: a
/// runaway still aborts under the cap, and `WPT_ENGINE_VLIMIT_KB` still caps
/// in both directions.
///
/// KYVELIX-W189A: this constant (and the two functions below) used to live in
/// `wpt.rs`, so the `.dat` corpus runner had its own hardcoded
/// `ulimit -v 1048576` that ignored the env override entirely — W187A raised
/// the main runner's default and the `.dat` runner silently kept the old 1 GiB
/// cap. Every testkit runner now resolves the cap here.
pub const DEFAULT_ENGINE_VLIMIT_KB: u64 = 16 * 1024 * 1024;

/// Shell prefix that caps the engine's virtual address space.
///
/// `ulimit -v` bounds VIRTUAL address space, not RSS. The engine's startup
/// VSZ depends on the build: ~36 MB for a release build, ~365 MB for a debug
/// build (W187A measured both). The cap is therefore a coarse guard against
/// runaway allocation, not a memory budget. `0` disables the cap entirely.
pub fn engine_vlimit_prefix(vlimit_kb: u64) -> String {
    if vlimit_kb == 0 {
        String::new()
    } else {
        format!("ulimit -v {}; ", vlimit_kb)
    }
}

/// Resolve the engine address-space cap from an already-read env value.
///
/// Pure (no env access) so every branch is unit-testable: an unset, empty,
/// whitespace-only or unparseable value falls back to
/// [`DEFAULT_ENGINE_VLIMIT_KB`] — never to `0`, which would silently drop the
/// runaway guard.
pub fn engine_vlimit_kb_from(raw: Option<&str>) -> u64 {
    raw.and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_ENGINE_VLIMIT_KB)
}

/// Resolve the engine address-space cap from [`ENGINE_VLIMIT_ENV_VAR`].
pub fn engine_vlimit_kb() -> u64 {
    engine_vlimit_kb_from(std::env::var(ENGINE_VLIMIT_ENV_VAR).ok().as_deref())
}

/// The exact `bash -c` argument every testkit runner uses to spawn the engine:
/// `<vlimit prefix>exec <bin> --remote-debugging-port <port>`.
///
/// KYVELIX-W189A: one constructor for all runners, so the main WPT runner and
/// the `.dat` corpus runner cannot drift apart again (they did: W187A raised
/// one default while the other kept a hardcoded 1 GiB).
pub fn engine_exec_command(engine_bin: &str, port: u16, vlimit_kb: u64) -> String {
    format!(
        "{}exec {} --remote-debugging-port {}",
        engine_vlimit_prefix(vlimit_kb),
        engine_bin,
        port
    )
}

/// KYVELIX-W114A: where the engine binary came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EngineSource {
    /// Explicit pin: `WPT_ENGINE_BIN=/path/to/kyvelix`. Intentional — long
    /// verification runs freeze a copy so dev rebuilds can't change the
    /// engine under a live run. A pin is never reported stale.
    EnvPin,
    /// Fallback search: most-recently-modified candidate under the target
    /// dir(s). This is the path that can silently measure a stale engine.
    Fallback,
}

/// KYVELIX-W114A: resolved engine binary plus the provenance announced at
/// startup and the staleness signal behind the loud warning.
#[derive(Debug, Clone)]
pub struct EngineResolution {
    pub path: String,
    pub source: EngineSource,
    pub mtime: Option<SystemTime>,
    pub size_bytes: Option<u64>,
    /// Newest mtime among files under the workspace `crates/` tree, when
    /// that scan succeeded. `None` when no source tree was found.
    pub newest_source_mtime: Option<SystemTime>,
}

impl EngineResolution {
    /// The one-line startup announcement, always printed so every run
    /// records exactly which binary it measured:
    /// `[wpt] engine: <path> (mtime 2026-11-27 09:15:03 UTC, 5.3 MB, fallback search (WPT_ENGINE_BIN unset))`
    ///
    /// `tag` names the runner (`wpt`, `wpt-dat`, `bench-gate`) so a shared
    /// log stream stays attributable.
    pub fn banner(&self, tag: &str) -> String {
        let mtime = self
            .mtime
            .map(|t| fmt_unix_utc(system_time_to_unix(t)))
            .unwrap_or_else(|| "unknown".to_string());
        let size = self
            .size_bytes
            .map(|b| format!("{:.1} MB", b as f64 / (1024.0 * 1024.0)))
            .unwrap_or_else(|| "unknown size".to_string());
        let how = match self.source {
            EngineSource::EnvPin => "WPT_ENGINE_BIN pin",
            EngineSource::Fallback => "fallback search (WPT_ENGINE_BIN unset)",
        };
        format!(
            "[{}] engine: {} (mtime {}, {}, {})",
            tag, self.path, mtime, size, how
        )
    }

    /// Why this binary looks stale, or `None` when it is current.
    ///
    /// Only fallback resolutions can be stale: an explicit WPT_ENGINE_BIN
    /// pin is an intentional freeze and must never be second-guessed.
    pub fn stale_reason(&self) -> Option<String> {
        if self.source != EngineSource::Fallback {
            return None;
        }
        let binary_mtime = self.mtime?;
        if let Some(newest_source) = self.newest_source_mtime {
            if binary_mtime < newest_source {
                return Some(format!(
                    "engine binary {} (mtime {}) is OLDER than the newest source file under {}/ (mtime {}) — a rebuild happened after this binary was linked",
                    self.path,
                    fmt_unix_utc(system_time_to_unix(binary_mtime)),
                    ENGINE_SOURCE_ROOT,
                    fmt_unix_utc(system_time_to_unix(newest_source)),
                ));
            }
            return None;
        }
        // No source tree to compare against: absolute-age backstop.
        match SystemTime::now().duration_since(binary_mtime) {
            Ok(age) if age > STALE_FALLBACK_MAX_AGE => Some(format!(
                "engine binary {} is {} old and no source tree was found under {}/ to prove it is current",
                self.path,
                fmt_age(age),
                ENGINE_SOURCE_ROOT,
            )),
            _ => None,
        }
    }

    /// The loud stderr warning printed when [`stale_reason`] fires, or
    /// `None` when the binary is current. The remedy line is runner-neutral;
    /// callers append their own flag-specific hint (see [`announce`]).
    ///
    /// [`stale_reason`]: EngineResolution::stale_reason
    pub fn stale_warning(&self, tag: &str) -> Option<String> {
        let reason = self.stale_reason()?;
        Some(format!(
            "[{}] WARNING: {} — this run may measure a STALE engine.\n\
             [{}] WARNING: rebuild (`make build`) or pin the intended binary \
             ({}=/path/to/kyvelix).",
            tag, reason, tag, ENGINE_ENV_VAR
        ))
    }
}

/// Read the explicit engine pin from the environment. An empty
/// `WPT_ENGINE_BIN` is a mistake, not a pin — treated as unset so the
/// fallback search (or a hard requirement) applies.
pub fn engine_env_pin() -> Option<String> {
    std::env::var(ENGINE_ENV_VAR)
        .ok()
        .filter(|s| !s.trim().is_empty())
}

/// Engine binary candidates for the fallback search (release AND debug — a
/// fresh debug build must win over an older release build during dev).
/// Order does not decide the winner — the most recently modified existing
/// candidate does.
pub fn engine_candidate_paths() -> Vec<PathBuf> {
    let mut paths = vec![
        PathBuf::from("target/x86_64-unknown-linux-gnu/release/kyvelix"),
        PathBuf::from("target/release/kyvelix"),
        // Debug fallbacks for dev runs.
        PathBuf::from("target/x86_64-unknown-linux-gnu/debug/kyvelix"),
        PathBuf::from("target/debug/kyvelix"),
    ];
    // Also check CARGO_TARGET_DIR
    if let Ok(target_dir) = std::env::var("CARGO_TARGET_DIR") {
        for sub in [
            "x86_64-unknown-linux-gnu/release",
            "release",
            "x86_64-unknown-linux-gnu/debug",
            "debug",
        ] {
            paths.push(PathBuf::from(&target_dir).join(sub).join("kyvelix"));
        }
    }
    paths
}

/// Release-only candidates, for the bench gate: it measures PERFORMANCE, so
/// a debug build winning the fallback search would fail the gates for the
/// wrong reason. Debug candidates are deliberately absent.
pub fn release_candidate_paths() -> Vec<PathBuf> {
    let mut paths = vec![
        PathBuf::from("target/x86_64-unknown-linux-gnu/release/kyvelix"),
        PathBuf::from("target/release/kyvelix"),
    ];
    // Also check CARGO_TARGET_DIR
    if let Ok(target_dir) = std::env::var("CARGO_TARGET_DIR") {
        for sub in ["x86_64-unknown-linux-gnu/release", "release"] {
            paths.push(PathBuf::from(&target_dir).join(sub).join("kyvelix"));
        }
    }
    paths
}

/// KYVELIX-W114A: pure engine-binary resolution (env pin → fallback
/// search) with provenance and staleness metadata attached.
///
/// * `env_bin` — `WPT_ENGINE_BIN`, when set.
/// * `candidates` — fallback search list; the most recently modified
///   existing entry wins (ties keep the earlier candidate).
/// * `source_root` — workspace source tree (`crates/`) for the staleness
///   comparison; `None` (or a missing tree) disables it.
/// * `require_env` — hard-error when `env_bin` is `None`. Used by the WPT
///   runner's `--require-engine-env`; the bench gate uses the stricter
///   [`ensure_fresh_for_gate`] instead.
pub fn resolve_engine_binary(
    env_bin: Option<&str>,
    candidates: &[PathBuf],
    source_root: Option<&Path>,
    require_env: bool,
) -> Result<EngineResolution> {
    if require_env && env_bin.is_none() {
        anyhow::bail!(
            "WPT_ENGINE_BIN is not set and --require-engine-env was given — \
             refusing to fall back to an unpinned engine binary. \
             Pin the engine explicitly: WPT_ENGINE_BIN=/path/to/kyvelix"
        );
    }
    // Explicit pin: an intentional freeze, never warned about.
    if let Some(path) = env_bin {
        let meta = fs::metadata(path)
            .with_context(|| format!("WPT_ENGINE_BIN={} does not exist", path))?;
        return Ok(EngineResolution {
            path: path.to_string(),
            source: EngineSource::EnvPin,
            mtime: meta.modified().ok(),
            size_bytes: Some(meta.len()),
            newest_source_mtime: None,
        });
    }
    // Fallback: pick the most recently built candidate (release or debug)
    // so dev iteration against a fresh debug build works.
    let mut best: Option<(SystemTime, String, u64)> = None;
    for path in candidates {
        let Ok(meta) = fs::metadata(path) else {
            continue;
        };
        let Ok(modified) = meta.modified() else {
            continue;
        };
        if best.as_ref().map_or(true, |(t, _, _)| modified > *t) {
            best = Some((modified, path.to_string_lossy().into_owned(), meta.len()));
        }
    }
    let (mtime, path, size) = best.context(
        "kyvelix binary not found (release or debug). Run `make build` or `cargo build -p kyvelix` first.",
    )?;
    Ok(EngineResolution {
        path,
        source: EngineSource::Fallback,
        mtime: Some(mtime),
        size_bytes: Some(size),
        newest_source_mtime: source_root.and_then(newest_mtime_under),
    })
}

/// KYVELIX-W117A: bench-gate staleness policy. The bench gate is
/// CI-enforced: measuring a stale engine can silently PASS (masking a real
/// regression) or silently FAIL (a phantom regression that wastes a debug
/// cycle). A stale FALLBACK binary is therefore a hard error unless the
/// caller explicitly opts out.
///
/// * An env pin is never stale (intentional freeze) — always allowed.
/// * `allow_stale` (the `--allow-stale-engine` escape hatch) downgrades the
///   error to a loud warning for deliberate local measurements.
///
/// Returns `Ok(())` when the engine may be measured.
pub fn ensure_fresh_for_gate(
    resolution: &EngineResolution,
    allow_stale: bool,
    tag: &str,
) -> Result<()> {
    let Some(reason) = resolution.stale_reason() else {
        return Ok(());
    };
    if allow_stale {
        eprintln!(
            "[{}] WARNING: {} — --allow-stale-engine given; measuring anyway.",
            tag, reason
        );
        return Ok(());
    }
    anyhow::bail!(
        "refusing to measure a STALE engine: {} — rebuild (`make build`), \
         pin the intended binary ({}:/path/to/kyvelix), or pass \
         --allow-stale-engine to override",
        reason,
        ENGINE_ENV_VAR
    )
}

/// Print the startup banner (stdout) and, when the binary looks stale, the
/// loud warning (stderr). Returns `true` when a staleness warning was
/// printed, so callers can append their own flag-specific hint.
pub fn announce(resolution: &EngineResolution, tag: &str) -> bool {
    println!("{}", resolution.banner(tag));
    if let Some(warning) = resolution.stale_warning(tag) {
        eprintln!("{}", warning);
        true
    } else {
        false
    }
}

/// Seconds since the Unix epoch (0 when the clock predates it).
fn system_time_to_unix(t: SystemTime) -> u64 {
    t.duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// `YYYY-MM-DD HH:MM:SS UTC` for a Unix timestamp. Civil-from-days, integer
/// only — the testkit carries no date dependency and the banner must not
/// grow one.
fn fmt_unix_utc(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let (year, month, day) = civil_from_days(days);
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02} UTC",
        year,
        month,
        day,
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
}

/// Days since 1970-01-01 → (year, month, day) — Howard Hinnant's
/// `civil_from_days`.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365; // [0, 399]
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32; // [1, 31]
    let m = (if mp < 10 { mp + 3 } else { mp - 9 }) as u32; // [1, 12]
    (y + i64::from(m <= 2), m, d)
}

/// Coarse age rendering for the backstop warning ("9 days", "5 hours").
fn fmt_age(age: Duration) -> String {
    let days = age.as_secs() / 86_400;
    if days >= 1 {
        format!("{} days", days)
    } else {
        format!("{} hours", age.as_secs() / 3600)
    }
}

/// Newest mtime among regular files under `root` (recursive). Unreadable
/// entries are skipped; a missing or empty tree yields `None`.
pub fn newest_mtime_under(root: &Path) -> Option<SystemTime> {
    let mut newest: Option<SystemTime> = None;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        // `fs::metadata` (not `symlink_metadata`): a rebuild touches the
        // linked file, so the link's own mtime must not shadow it.
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(_) => continue,
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let meta = match fs::metadata(&path) {
                Ok(meta) => meta,
                Err(_) => continue,
            };
            if meta.is_dir() {
                stack.push(path);
            } else if let Ok(modified) = meta.modified() {
                newest = Some(match newest {
                    Some(current) if current >= modified => current,
                    _ => modified,
                });
            }
        }
    }
    newest
}

#[cfg(test)]
mod tests {
    use super::*;

    // =================================================================
    // KYVELIX-W114A (moved here from wpt.rs by W117A): resolution rules
    // =================================================================

    fn w114a_dir(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("engine-resolve-{}-{}", tag, std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Deterministic mtime for a fixture file (the resolution logic compares
    /// mtimes, so the fixtures must not depend on wall-clock ordering).
    fn set_mtime(path: &Path, secs: u64) {
        let file = fs::OpenOptions::new()
            .write(true)
            .open(path)
            .expect("open fixture for set_mtime");
        let times =
            fs::FileTimes::new().set_modified(std::time::UNIX_EPOCH + Duration::from_secs(secs));
        file.set_times(times).expect("set_times");
    }

    /// A fake engine binary at `path` with the given mtime.
    fn w114a_binary(path: &Path, mtime_secs: u64) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, b"fake-kyvelix-engine").unwrap();
        set_mtime(path, mtime_secs);
    }

    fn now_secs() -> u64 {
        SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
    }

    /// --require-engine-env must fail fast when WPT_ENGINE_BIN is unset,
    /// instead of silently falling back to whatever binary it finds.
    #[test]
    fn require_engine_env_errors_when_env_unset() {
        let err = resolve_engine_binary(None, &[], None, true).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("WPT_ENGINE_BIN"), "message: {}", msg);
        assert!(msg.contains("--require-engine-env"), "message: {}", msg);
    }

    /// …but an explicit pin still satisfies the requirement.
    #[test]
    fn require_engine_env_accepts_an_explicit_pin() {
        let dir = w114a_dir("require-pin");
        let pinned = dir.join("pinned-kyvelix");
        w114a_binary(&pinned, now_secs());
        let res = resolve_engine_binary(
            Some(pinned.to_str().unwrap()),
            &[],
            None,
            true, // require_env
        )
        .unwrap();
        assert_eq!(res.source, EngineSource::EnvPin);
        assert_eq!(res.path, pinned.to_string_lossy());
        let _ = fs::remove_dir_all(&dir);
    }

    /// A pin is an intentional freeze: never reported stale, however old.
    #[test]
    fn env_pin_is_never_reported_stale() {
        let dir = w114a_dir("pin-not-stale");
        let pinned = dir.join("pinned-kyvelix");
        w114a_binary(&pinned, 1_000_000_000); // 2001 — ancient
                                              // Sources far newer than the pin…
        let src = dir.join("crates");
        fs::create_dir_all(src.join("dom")).unwrap();
        fs::write(src.join("dom/lib.rs"), "// fresh").unwrap();
        set_mtime(&src.join("dom/lib.rs"), now_secs());
        let res =
            resolve_engine_binary(Some(pinned.to_str().unwrap()), &[], Some(&src), false).unwrap();
        assert!(res.stale_reason().is_none(), "a pin must never be stale");
        assert!(res.banner("wpt").contains("WPT_ENGINE_BIN pin"));
        let _ = fs::remove_dir_all(&dir);
    }

    /// A pin pointing at a missing file still fails loudly (unchanged rule).
    #[test]
    fn missing_env_pin_errors_with_the_path() {
        let missing = "/nonexistent/kyvelix-w114a-pin";
        let err = resolve_engine_binary(Some(missing), &[], None, false).unwrap_err();
        assert!(err.to_string().contains(missing), "err: {}", err);
    }

    /// The fallback search picks the most recently modified candidate and
    /// ignores candidates that do not exist.
    #[test]
    fn fallback_picks_the_most_recently_modified_candidate() {
        let dir = w114a_dir("fallback-pick");
        let older = dir.join("target/release/kyvelix");
        let newer = dir.join("target/debug/kyvelix");
        let absent = dir.join("target/nope/kyvelix");
        let base = now_secs() - 3_600;
        w114a_binary(&older, base);
        w114a_binary(&newer, base + 7_200);
        let res = resolve_engine_binary(None, &[absent, older.clone(), newer.clone()], None, false)
            .unwrap();
        assert_eq!(res.source, EngineSource::Fallback);
        assert_eq!(res.path, newer.to_string_lossy());
        assert_eq!(res.size_bytes, Some("fake-kyvelix-engine".len() as u64));
        // Fresh binary, no source tree → age backstop silent.
        assert!(res.stale_reason().is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    /// THE W111A hazard: the fallback binary is older than the sources.
    #[test]
    fn fallback_warns_when_binary_is_older_than_sources() {
        let dir = w114a_dir("stale");
        let binary = dir.join("target/release/kyvelix");
        let now = now_secs();
        w114a_binary(&binary, now - 10 * 86_400); // built 10 days ago
        let src = dir.join("crates");
        fs::create_dir_all(src.join("dom")).unwrap();
        fs::write(src.join("dom/lib.rs"), "// touched yesterday").unwrap();
        set_mtime(&src.join("dom/lib.rs"), now - 86_400);
        let res = resolve_engine_binary(None, &[binary.clone()], Some(&src), false).unwrap();
        let reason = res
            .stale_reason()
            .expect("older-than-sources binary is stale");
        assert!(
            reason.contains(&binary.to_string_lossy().to_string()),
            "{}",
            reason
        );
        assert!(reason.contains("OLDER"), "{}", reason);
        assert!(reason.contains("crates/"), "{}", reason);
        let _ = fs::remove_dir_all(&dir);
    }

    /// A fallback binary newer than every source file is current.
    #[test]
    fn fallback_is_clean_when_binary_is_newer_than_sources() {
        let dir = w114a_dir("fresh");
        let binary = dir.join("target/release/kyvelix");
        let now = now_secs();
        w114a_binary(&binary, now);
        let src = dir.join("crates");
        fs::create_dir_all(src.join("css")).unwrap();
        fs::write(src.join("css/lib.rs"), "// old").unwrap();
        set_mtime(&src.join("css/lib.rs"), now - 5 * 86_400);
        let res = resolve_engine_binary(None, &[binary], Some(&src), false).unwrap();
        assert!(res.stale_reason().is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    /// Without a source tree to compare against, the absolute-age backstop
    /// still catches an ancient fallback binary.
    #[test]
    fn age_backstop_warns_without_a_source_tree() {
        let dir = w114a_dir("backstop");
        let binary = dir.join("target/release/kyvelix");
        w114a_binary(&binary, now_secs() - 30 * 86_400);
        let res = resolve_engine_binary(None, &[binary], None, false).unwrap();
        let reason = res.stale_reason().expect("30-day-old binary is stale");
        assert!(reason.contains("30 days"), "{}", reason);
        // A recent binary with no source tree stays quiet.
        let fresh = dir.join("target/debug/kyvelix");
        w114a_binary(&fresh, now_secs() - 3_600);
        let res = resolve_engine_binary(None, &[fresh], None, false).unwrap();
        assert!(res.stale_reason().is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    /// No candidate exists → the original hard error is preserved.
    #[test]
    fn no_candidates_errors() {
        let dir = w114a_dir("no-candidates");
        let err =
            resolve_engine_binary(None, &[dir.join("nope/kyvelix")], None, false).unwrap_err();
        assert!(err.to_string().contains("not found"), "err: {}", err);
        let _ = fs::remove_dir_all(&dir);
    }

    /// The source scan walks nested directories and skips unreadable ones.
    #[test]
    fn newest_mtime_under_walks_nested_dirs() {
        let dir = w114a_dir("newest");
        let root = dir.join("crates");
        fs::create_dir_all(root.join("dom/observable")).unwrap();
        let shallow = root.join("dom/lib.rs");
        let deep = root.join("dom/observable/mod.rs");
        let base = now_secs() - 10 * 86_400;
        fs::write(&shallow, "// a").unwrap();
        set_mtime(&shallow, base);
        fs::write(&deep, "// b").unwrap();
        set_mtime(&deep, base + 86_400);
        assert_eq!(
            newest_mtime_under(&root),
            Some(std::time::UNIX_EPOCH + Duration::from_secs(base + 86_400))
        );
        // Missing tree → None (the age backstop takes over).
        assert_eq!(newest_mtime_under(&dir.join("absent")), None);
        let _ = fs::remove_dir_all(&dir);
    }

    /// The banner is one clear line: tag, path, mtime, size, provenance.
    #[test]
    fn banner_reports_path_mtime_size_and_provenance() {
        let pin = EngineResolution {
            path: "/mnt/engines/kyvelix-pinned".to_string(),
            source: EngineSource::EnvPin,
            mtime: Some(std::time::UNIX_EPOCH + Duration::from_secs(1_735_689_600)),
            size_bytes: Some(5 * 1024 * 1024 + 1024 * 1024 / 2), // 5.5 MB
            newest_source_mtime: None,
        };
        assert_eq!(
            pin.banner("wpt"),
            "[wpt] engine: /mnt/engines/kyvelix-pinned (mtime 2025-01-01 00:00:00 UTC, 5.5 MB, WPT_ENGINE_BIN pin)"
        );
        let fallback = EngineResolution {
            path: "target/release/kyvelix".to_string(),
            source: EngineSource::Fallback,
            mtime: None,
            size_bytes: None,
            newest_source_mtime: None,
        };
        let banner = fallback.banner("bench-gate");
        assert!(
            banner.starts_with("[bench-gate] engine: target/release/kyvelix (mtime unknown,"),
            "{}",
            banner
        );
        assert!(banner.contains("unknown size"), "{}", banner);
        assert!(
            banner.ends_with("fallback search (WPT_ENGINE_BIN unset))"),
            "{}",
            banner
        );
        // Unknown mtime → never stale (nothing to compare).
        assert!(fallback.stale_reason().is_none());
    }

    /// UTC formatting: epoch, a leap day, and a non-midnight timestamp.
    #[test]
    fn fmt_unix_utc_formats_known_timestamps() {
        assert_eq!(fmt_unix_utc(0), "1970-01-01 00:00:00 UTC");
        assert_eq!(fmt_unix_utc(951_782_400), "2000-02-29 00:00:00 UTC");
        assert_eq!(fmt_unix_utc(1_735_689_600), "2025-01-01 00:00:00 UTC");
        assert_eq!(fmt_unix_utc(1_735_693_261), "2025-01-01 01:01:01 UTC");
        assert_eq!(fmt_unix_utc(1_764_201_600), "2025-11-27 00:00:00 UTC");
    }

    // =================================================================
    // KYVELIX-W117A: shared-path additions (tagged warning, gate policy)
    // =================================================================

    /// The warning carries the tag, the reason, and the runner-neutral
    /// remedy; it is `None` for a current binary and for a pin.
    #[test]
    fn stale_warning_is_tagged_and_names_the_remedy() {
        let dir = w114a_dir("warning");
        let binary = dir.join("target/release/kyvelix");
        let now = now_secs();
        w114a_binary(&binary, now - 10 * 86_400);
        let src = dir.join("crates");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("lib.rs"), "// fresh").unwrap();
        set_mtime(&src.join("lib.rs"), now);
        let res = resolve_engine_binary(None, &[binary], Some(&src), false).unwrap();
        let warning = res.stale_warning("wpt-dat").expect("stale binary warns");
        assert!(
            warning.starts_with("[wpt-dat] WARNING: engine binary"),
            "{}",
            warning
        );
        assert!(
            warning.contains("may measure a STALE engine"),
            "{}",
            warning
        );
        assert!(warning.contains("rebuild (`make build`)"), "{}", warning);
        assert!(
            warning.contains("WPT_ENGINE_BIN=/path/to/kyvelix"),
            "{}",
            warning
        );
        // A current binary has no warning.
        let fresh = dir.join("target/debug/kyvelix");
        w114a_binary(&fresh, now + 60);
        let res = resolve_engine_binary(None, &[fresh], Some(&src), false).unwrap();
        assert!(res.stale_warning("wpt-dat").is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    /// The bench gate hard-errors on a stale fallback binary — CI must
    /// never silently measure a stale engine.
    #[test]
    fn gate_errors_on_a_stale_fallback_binary() {
        let dir = w114a_dir("gate-stale");
        let binary = dir.join("target/release/kyvelix");
        let now = now_secs();
        w114a_binary(&binary, now - 10 * 86_400);
        let src = dir.join("crates");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("lib.rs"), "// fresh").unwrap();
        set_mtime(&src.join("lib.rs"), now);
        let res = resolve_engine_binary(None, &[binary], Some(&src), false).unwrap();
        let err = ensure_fresh_for_gate(&res, false, "bench-gate").unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("STALE"), "{}", msg);
        assert!(msg.contains("--allow-stale-engine"), "{}", msg);
        assert!(msg.contains("WPT_ENGINE_BIN"), "{}", msg);
        let _ = fs::remove_dir_all(&dir);
    }

    /// …but `--allow-stale-engine` downgrades it to a warning, and a fresh
    /// binary passes either way.
    #[test]
    fn gate_allows_stale_with_the_escape_hatch_and_always_allows_fresh() {
        let dir = w114a_dir("gate-hatch");
        let binary = dir.join("target/release/kyvelix");
        let now = now_secs();
        w114a_binary(&binary, now - 10 * 86_400);
        let src = dir.join("crates");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("lib.rs"), "// fresh").unwrap();
        set_mtime(&src.join("lib.rs"), now);
        let stale = resolve_engine_binary(None, &[binary.clone()], Some(&src), false).unwrap();
        assert!(ensure_fresh_for_gate(&stale, true, "bench-gate").is_ok());
        // Fresh binary: no error even without the hatch.
        let fresh = dir.join("target/debug/kyvelix");
        w114a_binary(&fresh, now + 60);
        let fresh = resolve_engine_binary(None, &[fresh], Some(&src), false).unwrap();
        assert!(ensure_fresh_for_gate(&fresh, false, "bench-gate").is_ok());
        let _ = fs::remove_dir_all(&dir);
    }

    /// A pinned engine is an intentional freeze: the gate never blocks it,
    /// however old the pin is.
    #[test]
    fn gate_always_allows_an_explicit_pin() {
        let dir = w114a_dir("gate-pin");
        let pinned = dir.join("pinned-kyvelix");
        w114a_binary(&pinned, 1_000_000_000); // 2001 — ancient
        let src = dir.join("crates");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("lib.rs"), "// fresh").unwrap();
        set_mtime(&src.join("lib.rs"), now_secs());
        let res =
            resolve_engine_binary(Some(pinned.to_str().unwrap()), &[], Some(&src), false).unwrap();
        assert!(ensure_fresh_for_gate(&res, false, "bench-gate").is_ok());
        let _ = fs::remove_dir_all(&dir);
    }

    /// The env pin reader treats an empty value as unset (a mistake, not a
    /// pin) so the fallback search still applies.
    #[test]
    fn engine_env_pin_filters_empty_values() {
        // Unset → None.
        std::env::remove_var(ENGINE_ENV_VAR);
        assert_eq!(engine_env_pin(), None);
        // Empty / whitespace → None.
        std::env::set_var(ENGINE_ENV_VAR, "");
        assert_eq!(engine_env_pin(), None);
        std::env::set_var(ENGINE_ENV_VAR, "   ");
        assert_eq!(engine_env_pin(), None);
        // A real path → Some.
        std::env::set_var(ENGINE_ENV_VAR, "/mnt/engines/kyvelix");
        assert_eq!(engine_env_pin().as_deref(), Some("/mnt/engines/kyvelix"));
        std::env::remove_var(ENGINE_ENV_VAR);
    }

    /// The release-only candidate list (bench gate) must not contain debug
    /// paths — a debug build winning would fail the perf gates for the
    /// wrong reason.
    #[test]
    fn release_candidates_exclude_debug_paths() {
        for path in release_candidate_paths() {
            let s = path.to_string_lossy();
            assert!(!s.contains("/debug/"), "debug candidate leaked: {}", s);
            assert!(s.ends_with("release/kyvelix"), "not a release path: {}", s);
        }
        // The default list keeps debug candidates for dev runs.
        assert!(engine_candidate_paths()
            .iter()
            .any(|p| p.to_string_lossy().contains("/debug/")));
    }

    // =======================================================================
    // KYVELIX-W189A: engine address-space cap (shared by every runner)
    // =======================================================================

    /// The prefix must actually be emitted for a non-zero cap, and must be
    /// EMPTY for `0` (an empty prefix keeps the `exec` line valid). A
    /// regression here either drops the runaway guard or produces an invalid
    /// shell line.
    #[test]
    fn engine_vlimit_prefix_emits_or_omits_the_cap() {
        assert_eq!(engine_vlimit_prefix(4 * 1024 * 1024), "ulimit -v 4194304; ");
        assert_eq!(engine_vlimit_prefix(1), "ulimit -v 1; ");
        assert_eq!(engine_vlimit_prefix(0), "");
    }

    /// The default must stay at 16 GiB (W336A). W184A measured ~6.8 MB of
    /// address space per live frame realm, so a ~105-iframe page
    /// (`dom/nodes/Document-characterSet-normalization-*.html`) legitimately
    /// needs ~1.06 GB and the old 1 GiB default killed the engine mid-test,
    /// surfacing only as a bare CDP socket reset. W187A re-measured the peak
    /// engine VSZ with the cap disabled: ~1.48 GB on a debug engine, ~0.80 GB
    /// on a release engine — so 1 GiB is genuinely too small for the debug
    /// case. W336A then raised 4 GiB -> 16 GiB for the JSC 100-tab soak
    /// (~106 MB of address space per tab), and this assertion is its pin: a
    /// regression in either direction re-breaks those runs.
    #[test]
    fn engine_vlimit_default_is_sixteen_gib() {
        assert_eq!(DEFAULT_ENGINE_VLIMIT_KB, 16 * 1024 * 1024);
        // 16 GiB expressed in KiB, and comfortably above both the measured
        // ~1.06 GB frame-realm cost of a 105-frame page and the ~2.7x
        // headroom the 4 GiB default used to carry.
        assert_eq!(DEFAULT_ENGINE_VLIMIT_KB, 16_777_216);
        assert!(
            DEFAULT_ENGINE_VLIMIT_KB > 4_194_304,
            "the default must still clear the old 4 GiB default"
        );
        assert!(
            DEFAULT_ENGINE_VLIMIT_KB > 1_060_000,
            "the default must clear the measured ~1.06 GB frame-realm cost"
        );
    }

    /// Pure resolution from an already-read env value: every branch without
    /// touching the process environment. Unset / empty / whitespace /
    /// unparseable / negative all fall back to the 4 GiB default — never to
    /// `0`, which would silently drop the runaway guard.
    #[test]
    fn engine_vlimit_kb_from_is_pure_and_fails_safe() {
        assert_eq!(engine_vlimit_kb_from(None), DEFAULT_ENGINE_VLIMIT_KB);
        assert_eq!(engine_vlimit_kb_from(Some("")), DEFAULT_ENGINE_VLIMIT_KB);
        assert_eq!(engine_vlimit_kb_from(Some("   ")), DEFAULT_ENGINE_VLIMIT_KB);
        assert_eq!(engine_vlimit_kb_from(Some("not-a-number")), DEFAULT_ENGINE_VLIMIT_KB);
        assert_eq!(engine_vlimit_kb_from(Some("-1")), DEFAULT_ENGINE_VLIMIT_KB);
        // Explicit values win, in both directions, with surrounding
        // whitespace tolerated.
        assert_eq!(engine_vlimit_kb_from(Some("1048576")), 1024 * 1024);
        assert_eq!(engine_vlimit_kb_from(Some(" 8388608 ")), 8 * 1024 * 1024);
        // 0 is the only way to disable the cap, and it is honoured verbatim.
        assert_eq!(engine_vlimit_kb_from(Some("0")), 0);
        assert_eq!(engine_vlimit_prefix(engine_vlimit_kb_from(Some("0"))), "");
    }

    /// The env wiring: `WPT_ENGINE_VLIMIT_KB` overrides the default in both
    /// directions, `0` disables, and a bad value falls back to the default.
    ///
    /// This test mutates the process environment, so testkit must keep
    /// running with `-- --test-threads=1` (AGENTS.md). The caller's value is
    /// saved and restored so an outer `WPT_ENGINE_VLIMIT_KB` survives.
    #[test]
    fn engine_vlimit_env_override_beats_the_default() {
        let saved = std::env::var(ENGINE_VLIMIT_ENV_VAR).ok();

        // Explicit smaller value → the old 1 GiB guard.
        std::env::set_var(ENGINE_VLIMIT_ENV_VAR, "1048576");
        assert_eq!(engine_vlimit_kb(), 1024 * 1024);
        // Explicit larger value.
        std::env::set_var(ENGINE_VLIMIT_ENV_VAR, "8388608");
        assert_eq!(engine_vlimit_kb(), 8 * 1024 * 1024);
        // 0 disables the cap entirely.
        std::env::set_var(ENGINE_VLIMIT_ENV_VAR, "0");
        assert_eq!(engine_vlimit_kb(), 0);
        // Unset → the 16 GiB default.
        std::env::remove_var(ENGINE_VLIMIT_ENV_VAR);
        assert_eq!(engine_vlimit_kb(), DEFAULT_ENGINE_VLIMIT_KB);
        // Garbage / whitespace → default, never a panic and never a 0 cap.
        std::env::set_var(ENGINE_VLIMIT_ENV_VAR, "  not-a-number  ");
        assert_eq!(engine_vlimit_kb(), DEFAULT_ENGINE_VLIMIT_KB);

        match saved {
            Some(v) => std::env::set_var(ENGINE_VLIMIT_ENV_VAR, v),
            None => std::env::remove_var(ENGINE_VLIMIT_ENV_VAR),
        }
    }

    /// One spawn line for every runner: the WPT runner, the `.dat` corpus
    /// runner and the bench gate all build their `bash -c` argument here, so
    /// they cannot disagree about the cap again (W187A/W189A: they did).
    #[test]
    fn engine_exec_command_is_the_single_spawn_line() {
        assert_eq!(
            engine_exec_command(
                "/mnt/engines/kyvelix",
                9443,
                DEFAULT_ENGINE_VLIMIT_KB
            ),
            "ulimit -v 16777216; exec /mnt/engines/kyvelix --remote-debugging-port 9443"
        );
        // The old 1 GiB guard is still reachable through the env override.
        assert_eq!(
            engine_exec_command("/mnt/engines/kyvelix", 9443, 1024 * 1024),
            "ulimit -v 1048576; exec /mnt/engines/kyvelix --remote-debugging-port 9443"
        );
        // 0 → no cap at all, and the line stays a valid `exec` command.
        assert_eq!(
            engine_exec_command("/mnt/engines/kyvelix", 9443, 0),
            "exec /mnt/engines/kyvelix --remote-debugging-port 9443"
        );
    }
}
