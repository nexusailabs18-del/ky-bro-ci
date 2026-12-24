//! KYVELIX-W771A — process memory watchdog (`memguard`).
//!
//! Incident (2026-12-24 06:53 UTC): the kernel OOM-killer took out a
//! `kyvelix` process at **11.6 GB anon-rss / 85.7 GB total-vm**, and with it
//! every other agent on the host. For a commercial scraping fleet that is
//! fatal: one pathological page (or one runaway test) must never be able to
//! pick the kernel's victim for us.
//!
//! This module is the engine's own last line of defence. A cheap out-of-band
//! thread samples `/proc/self/status` every `KYVELIX_MEMGUARD_INTERVAL_MS`
//! (default 400 ms) and, once resident memory crosses
//! `KYVELIX_MAX_RSS_MB` (or virtual size crosses the optional
//! `KYVELIX_MAX_VSZ_MB`):
//!
//! 1. **soft breach** — one `[memguard]` line with RSS, VSZ and the limit;
//!    sets the process-wide breach flag and wakes the async main, which
//!    closes the browser: every in-flight navigation/target then fails with
//!    the engine's ordinary "browser closed" error instead of the kernel
//!    killing the host.
//! 2. **hard breach** — RSS at or above 125 % of the limit, or the grace
//!    window (`KYVELIX_MEMGUARD_GRACE_MS`, default 2 000 ms) expired while
//!    still over it: a second `[memguard]` line and
//!    `_exit(EXIT_MEMGUARD)` — the distinctive exit code 75 (`EX_TEMPFAIL`)
//!    — so no atexit handler, allocator lock or tracing lock can hang the
//!    exit.
//!
//! The guard only ever acts on **this** process: it never signals, never
//! reads another PID, and never touches the CDP transport.
//!
//! Default is **off** (`KYVELIX_MAX_RSS_MB=0`), so every existing WPT /
//! soak / gate run is byte-for-byte unchanged and an explicit `0` stays off.
//! The recommended value for an extraction fleet is
//! [`DEFAULT_RECOMMENDED_MB`] = 4 096 MiB: a 100-tab soak peaks at ~640 MiB
//! (QuickJS) / ~1 300 MiB (JSC), so 4 GiB leaves real headroom while still
//! catching an 11.6 GB blow-up long before the kernel does.
//!
//! Observability (task 2): the guard's state is published three ways —
//! the `[memguard]` stderr lines, `memguard` fields in the ready file
//! (`ready::payload`: `mem_limit_mb`, `mem_rss_mb`), and, when
//! `KYVELIX_MEMGUARD_STATUS_FILE` is set, a small JSON status file rewritten
//! atomically on every tick (`rss_mb`, `vsz_mb`, `peak_rss_mb`,
//! `limit_mb`, `breached`, `state`) that a scraper can watch without any CDP
//! round trip. The CDP-visible home for these counters would be
//! `Kyvelix.phaseTimings` (cdp-owned, out of scope for this wave).

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

/// Distinctive exit code used when the guard has to end the process:
/// 75 = `EX_TEMPFAIL` from `sysexits.h` ("temporary failure, user is invited
/// to retry"). Deliberately distinct from 1 (generic error), 134 (SIGABRT),
/// 137 (128 + SIGKILL, what the kernel OOM-killer produces) and 143
/// (128 + SIGTERM).
pub const EXIT_MEMGUARD: i32 = 75;

/// Limit env var (MiB). `0` / empty = off (the shared `KYVELIX_*` "off"
/// convention). Recommended value for an extraction fleet: 4 096.
pub const ENV_LIMIT_MB: &str = "KYVELIX_MAX_RSS_MB";
/// Optional virtual-size limit env var (MiB). `0` / unset = off. The
/// incident's 85.7 GB total-vm is exactly what this catches early.
pub const ENV_VSZ_MB: &str = "KYVELIX_MAX_VSZ_MB";
/// Sampling interval env var (ms). Default 400, clamped to 50..60 000.
pub const ENV_INTERVAL_MS: &str = "KYVELIX_MEMGUARD_INTERVAL_MS";
/// Grace window between the soft and the hard breach (ms). Default 2 000.
pub const ENV_GRACE_MS: &str = "KYVELIX_MEMGUARD_GRACE_MS";
/// Optional JSON status file (rewritten atomically on every tick).
pub const ENV_STATUS_FILE: &str = "KYVELIX_MEMGUARD_STATUS_FILE";
/// Optional bound for the `--memguard-selftest` wait (ms). Default 20 000.
/// Only exists so the integration test can assert the "no breach" path fast.
pub const ENV_SELFTEST_MS: &str = "KYVELIX_MEMGUARD_SELFTEST_MS";

/// Documented recommendation for an extraction fleet (see module docs).
pub const DEFAULT_RECOMMENDED_MB: u64 = 4096;

const MIB: u64 = 1024 * 1024;

static LAST_RSS: AtomicU64 = AtomicU64::new(0);
static PEAK_RSS: AtomicU64 = AtomicU64::new(0);
static LIMIT_RSS: AtomicU64 = AtomicU64::new(0);
static BREACHED: AtomicBool = AtomicBool::new(false);

/// Watchdog configuration. `limit == 0` disables that dimension.
#[derive(Clone, Copy, Debug)]
pub struct Config {
    /// RSS ceiling in bytes (0 = off).
    pub rss_limit: u64,
    /// VSZ ceiling in bytes (0 = off).
    pub vsz_limit: u64,
    /// Sampling interval.
    pub interval: Duration,
    /// Window between the soft breach and the hard exit.
    pub grace: Duration,
    /// Hard-breach factor in percent of the limit (125 = 1.25x).
    pub hard_pct: u64,
}

impl Config {
    /// Resolve the configuration: `--mem-limit-mb` wins over
    /// `$KYVELIX_MAX_RSS_MB`, which wins over the default `0` (off). An
    /// explicit `0` — flag or env — means off and is honoured.
    pub fn resolve(flag_mb: Option<u64>) -> Config {
        let rss_mb = flag_mb.or_else(|| env_u64(ENV_LIMIT_MB)).unwrap_or(0);
        let vsz_mb = env_u64(ENV_VSZ_MB).unwrap_or(0);
        let interval_ms = env_u64(ENV_INTERVAL_MS).unwrap_or(400).clamp(50, 60_000);
        let grace_ms = env_u64(ENV_GRACE_MS).unwrap_or(2_000).min(600_000);
        Config {
            rss_limit: rss_mb.saturating_mul(MIB),
            vsz_limit: vsz_mb.saturating_mul(MIB),
            interval: Duration::from_millis(interval_ms),
            grace: Duration::from_millis(grace_ms),
            hard_pct: 125,
        }
    }

    /// True when at least one dimension is enforced.
    pub fn enabled(&self) -> bool {
        self.rss_limit > 0 || self.vsz_limit > 0
    }

    /// The hard-exit threshold for one dimension (125 % by default).
    fn hard_bytes(&self, limit: u64) -> u64 {
        if limit == 0 {
            return 0;
        }
        limit.saturating_add(limit.saturating_mul(self.hard_pct.saturating_sub(100)) / 100)
    }
}

/// One `/proc/self/status` observation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Sample {
    /// VmRSS in bytes.
    pub rss_bytes: u64,
    /// VmSize in bytes.
    pub vsz_bytes: u64,
}

/// What the state machine wants the caller to do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Verdict {
    /// Below every configured limit (or the guard is off).
    Ok,
    /// First observation over the limit in this episode: log + begin the
    /// graceful failure.
    Soft { rss: u64, vsz: u64 },
    /// Still over the limit inside the grace window: nothing new to do.
    Held { rss: u64, vsz: u64, elapsed: Duration },
    /// Terminate the process now.
    Hard { rss: u64, vsz: u64, reason: HardReason },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HardReason {
    /// At or above the hard (125 %) threshold.
    AboveHardLimit,
    /// The grace window expired while still over the limit.
    GraceExpired,
}

/// Breach-episode state. Pure: all inputs are explicit, so the threshold
/// logic is testable over a fake reader and a fake clock.
#[derive(Debug, Default)]
struct State {
    breached_at: Option<Instant>,
}

impl State {
    fn observe(&mut self, cfg: &Config, s: Sample, now: Instant) -> Verdict {
        if !cfg.enabled() {
            return Verdict::Ok;
        }
        let over = (cfg.rss_limit > 0 && s.rss_bytes >= cfg.rss_limit)
            || (cfg.vsz_limit > 0 && s.vsz_bytes >= cfg.vsz_limit);
        if !over {
            // Recovered: the next breach is a fresh episode (fresh log line,
            // fresh grace window).
            self.breached_at = None;
            return Verdict::Ok;
        }
        let hard = (cfg.rss_limit > 0 && s.rss_bytes >= cfg.hard_bytes(cfg.rss_limit))
            || (cfg.vsz_limit > 0 && s.vsz_bytes >= cfg.hard_bytes(cfg.vsz_limit));
        let first = self.breached_at.is_none();
        if first {
            self.breached_at = Some(now);
        }
        if hard {
            return Verdict::Hard {
                rss: s.rss_bytes,
                vsz: s.vsz_bytes,
                reason: HardReason::AboveHardLimit,
            };
        }
        if let Some(t) = self.breached_at {
            let elapsed = now.saturating_duration_since(t);
            if elapsed >= cfg.grace {
                return Verdict::Hard {
                    rss: s.rss_bytes,
                    vsz: s.vsz_bytes,
                    reason: HardReason::GraceExpired,
                };
            }
            if !first {
                return Verdict::Held {
                    rss: s.rss_bytes,
                    vsz: s.vsz_bytes,
                    elapsed,
                };
            }
        }
        Verdict::Soft {
            rss: s.rss_bytes,
            vsz: s.vsz_bytes,
        }
    }
}

/// A source of memory samples (the real one reads `/proc/self/status`; the
/// tests use a fixed fake).
trait RssReader {
    fn sample(&self) -> Option<Sample>;
}

/// Linux `/proc/self/status` reader (`VmRSS` + `VmSize`).
struct ProcRss;

impl RssReader for ProcRss {
    fn sample(&self) -> Option<Sample> {
        #[cfg(target_os = "linux")]
        {
            let text = std::fs::read_to_string("/proc/self/status").ok()?;
            parse_status(&text)
        }
        #[cfg(not(target_os = "linux"))]
        {
            None
        }
    }
}

/// Parse `VmRSS:` / `VmSize:` (kB) out of `/proc/self/status`.
#[cfg(any(target_os = "linux", test))]
fn parse_status(text: &str) -> Option<Sample> {
    let mut rss_kb = None;
    let mut vsz_kb = None;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            rss_kb = rest.split_whitespace().next().and_then(|v| v.parse::<u64>().ok());
        } else if let Some(rest) = line.strip_prefix("VmSize:") {
            vsz_kb = rest.split_whitespace().next().and_then(|v| v.parse::<u64>().ok());
        }
        if rss_kb.is_some() && vsz_kb.is_some() {
            break;
        }
    }
    // VmRSS alone is enough to police the guard; VmSize is reported and only
    // enforced when the optional VSZ limit is set.
    rss_kb.map(|rss| Sample {
        rss_bytes: rss.saturating_mul(1024),
        vsz_bytes: vsz_kb.unwrap_or(0).saturating_mul(1024),
    })
}

/// Sample + evaluate in one step (used by the monitor loop and the tests).
fn poll_once<R: RssReader>(
    cfg: &Config,
    state: &mut State,
    reader: &R,
    now: Instant,
) -> (Option<Sample>, Verdict) {
    match reader.sample() {
        Some(s) => (Some(s), state.observe(cfg, s, now)),
        // No sample = no evidence. Never act blind, never guess.
        None => (None, Verdict::Ok),
    }
}

/// Handle to a running watchdog. Dropping it does not stop the monitor (the
/// monitor is a process-lifetime daemon by design).
pub struct Guard {
    /// Rung once on the soft breach; the async main selects on it to fail
    /// in-flight work and shut the browser down.
    pub breach: Arc<tokio::sync::Notify>,
    _thread: std::thread::JoinHandle<()>,
}

/// Arm the watchdog. Returns `None` when the guard is disabled (the default)
/// or when the platform cannot provide a sample — in both cases the process
/// behaves exactly as before this wave.
pub fn arm(cfg: Config) -> Option<Guard> {
    LIMIT_RSS.store(cfg.rss_limit, Ordering::Relaxed);
    if !cfg.enabled() {
        return None;
    }
    if !cfg!(target_os = "linux") {
        eprintln!(
            "[memguard] limit configured but RSS sampling is Linux-only on this build; guard inactive"
        );
        return None;
    }
    if ProcRss.sample().is_none() {
        eprintln!("[memguard] /proc/self/status unreadable; guard inactive");
        return None;
    }
    let notify = Arc::new(tokio::sync::Notify::new());
    let thread_notify = notify.clone();
    match std::thread::Builder::new()
        .name("kyvelix-memguard".to_string())
        .spawn(move || run_loop(cfg, thread_notify))
    {
        Ok(thread) => Some(Guard {
            breach: notify,
            _thread: thread,
        }),
        Err(e) => {
            eprintln!("[memguard] failed to spawn monitor thread: {e}; guard inactive");
            None
        }
    }
}

/// The monitor loop. Sleeps `interval`, samples, evaluates, acts.
fn run_loop(cfg: Config, notify: Arc<tokio::sync::Notify>) {
    let reader = ProcRss;
    let mut state = State::default();
    let mut last_held_log: Option<Instant> = None;
    loop {
        std::thread::sleep(cfg.interval);
        let now = Instant::now();
        let (sample, verdict) = poll_once(&cfg, &mut state, &reader, now);
        let Some(s) = sample else { continue };
        LAST_RSS.store(s.rss_bytes, Ordering::Relaxed);
        PEAK_RSS.fetch_max(s.rss_bytes, Ordering::Relaxed);
        write_status(&cfg, s, &verdict);
        match verdict {
            Verdict::Ok => {
                last_held_log = None;
            }
            Verdict::Soft { rss, vsz } => {
                BREACHED.store(true, Ordering::Release);
                last_held_log = Some(now);
                log_breach(
                    "soft breach",
                    &cfg,
                    rss,
                    vsz,
                    "failing in-flight work; hard exit at the hard limit or after the grace window",
                );
                notify.notify_one();
            }
            Verdict::Held { rss, vsz, elapsed } => {
                // At most one line per second: a 400 ms tick must not flood
                // the log of a process that is already in trouble.
                let due = last_held_log
                    .map(|t| t.elapsed() >= Duration::from_secs(1))
                    .unwrap_or(true);
                if due {
                    last_held_log = Some(now);
                    log_breach(
                        "still over limit",
                        &cfg,
                        rss,
                        vsz,
                        &format!("{} ms into the grace window", elapsed.as_millis()),
                    );
                }
            }
            Verdict::Hard { rss, vsz, reason } => {
                BREACHED.store(true, Ordering::Release);
                log_breach(
                    "hard breach",
                    &cfg,
                    rss,
                    vsz,
                    &format!("reason={reason:?}; terminating with exit code {EXIT_MEMGUARD}"),
                );
                // `_exit` (not `exit`): no atexit handlers, no allocator or
                // tracing lock to wait on. stderr is unbuffered, so the two
                // `[memguard]` lines are already out.
                unsafe { libc::_exit(EXIT_MEMGUARD) };
            }
        }
    }
}

fn log_breach(kind: &str, cfg: &Config, rss: u64, vsz: u64, detail: &str) {
    let rss_mb = rss / MIB;
    let vsz_mb = vsz / MIB;
    let rss_hard = cfg.hard_bytes(cfg.rss_limit) / MIB;
    let vsz_hard = cfg.hard_bytes(cfg.vsz_limit) / MIB;
    eprintln!(
        "[memguard] {kind}: rss={rss_mb} MiB (limit {} MiB, hard {rss_hard} MiB) \
         vsz={vsz_mb} MiB (limit {} MiB, hard {vsz_hard} MiB) grace={} ms \
         target=n/a (binary-side guard; cdp-owned targets fail on browser close) — {detail}",
        cfg.rss_limit / MIB,
        cfg.vsz_limit / MIB,
        cfg.grace.as_millis(),
    );
    tracing::error!(
        "[memguard] {kind}: rss={rss_mb} MiB vsz={vsz_mb} MiB rss_limit={} MiB vsz_limit={} MiB",
        cfg.rss_limit / MIB,
        cfg.vsz_limit / MIB,
    );
}

fn status_path() -> Option<&'static Path> {
    static PATH: OnceLock<Option<PathBuf>> = OnceLock::new();
    PATH.get_or_init(|| {
        std::env::var_os(ENV_STATUS_FILE)
            .map(PathBuf::from)
            .filter(|p| !p.as_os_str().is_empty())
    })
    .as_deref()
}

fn write_status(cfg: &Config, s: Sample, verdict: &Verdict) {
    let Some(path) = status_path() else { return };
    let state = match verdict {
        Verdict::Ok => "ok",
        Verdict::Soft { .. } => "soft",
        Verdict::Held { .. } => "held",
        Verdict::Hard { .. } => "hard",
    };
    let payload = serde_json::json!({
        "pid": std::process::id(),
        "rss_mb": s.rss_bytes / MIB,
        "vsz_mb": s.vsz_bytes / MIB,
        "peak_rss_mb": peak_rss_bytes() / MIB,
        "limit_mb": cfg.rss_limit / MIB,
        "vsz_limit_mb": cfg.vsz_limit / MIB,
        "breached": BREACHED.load(Ordering::Relaxed),
        "state": state,
        "epoch_us": now_us(),
    });
    if let Err(e) = crate::ready::write_atomic(path, &payload) {
        // A broken status file must never spam the log or kill the process.
        static WARNED: AtomicBool = AtomicBool::new(false);
        if !WARNED.swap(true, Ordering::Relaxed) {
            eprintln!("[memguard] status file {} unwritable: {e}", path.display());
        }
    }
}

/// Current RSS in bytes (0 before the first sample).
pub fn current_rss_bytes() -> u64 {
    LAST_RSS.load(Ordering::Relaxed)
}

/// Peak RSS seen by the guard in bytes.
pub fn peak_rss_bytes() -> u64 {
    PEAK_RSS.load(Ordering::Relaxed)
}

/// Configured RSS limit in bytes (0 = off).
pub fn limit_bytes() -> u64 {
    LIMIT_RSS.load(Ordering::Relaxed)
}

/// `--memguard-selftest <MB>`: allocate `MB` MiB, touch every page and wait
/// (bounded) for the guard to end the process with [`EXIT_MEMGUARD`]. Only
/// reached from the integration test and manual smoke checks; the allocation
/// is caller-chosen and must stay small (the test uses 64 MiB).
///
/// Returns `Some(exit_code)` when the guard did **not** trip, so `main` can
/// exit non-zero and the test can tell "guard silent" from "guard tripped".
pub fn selftest_if_requested(mb: Option<u64>) -> Option<i32> {
    let mb = mb?;
    let bytes = (mb as usize).saturating_mul(MIB as usize);
    let mut buf = vec![0u8; bytes];
    // `vec![0; n]` is lazily zero-filled, so touch one byte per 4 KiB page to
    // make the pages resident (RSS, not just VSZ).
    let mut i = 0usize;
    while i < bytes {
        buf[i] = 0xA5;
        i += 4096;
    }
    // Escape the allocation: without this a release build sees the whole vec
    // as dead code, LLVM drops the touch loop, the pages stay non-resident
    // and the guard would never see the memory (measured: 64 MiB "allocated"
    // at 0 MiB RSS). `black_box` on the pointer makes the stores observable.
    let keep = std::hint::black_box(buf.as_mut_ptr());
    let wait_ms = env_u64(ENV_SELFTEST_MS).unwrap_or(20_000);
    let deadline = Instant::now() + Duration::from_millis(wait_ms);
    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(25));
    }
    // Keep the allocation observably alive to the end.
    let _ = std::hint::black_box(keep);
    eprintln!(
        "[memguard] selftest: no breach after {wait_ms} ms with {mb} MiB resident (limit {} MiB)",
        limit_bytes() / MIB
    );
    Some(1)
}

fn env_u64(name: &str) -> Option<u64> {
    std::env::var(name)
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
}

fn now_us() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_micros())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Env-mutating tests must not race each other (the mandated run is
    /// `--test-threads=1`, but a plain `cargo test` would interleave).
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    struct FakeRss(Sample);

    impl RssReader for FakeRss {
        fn sample(&self) -> Option<Sample> {
            Some(self.0)
        }
    }

    struct NoSample;

    impl RssReader for NoSample {
        fn sample(&self) -> Option<Sample> {
            None
        }
    }

    fn cfg(rss_mb: u64, vsz_mb: u64) -> Config {
        Config {
            rss_limit: rss_mb * MIB,
            vsz_limit: vsz_mb * MIB,
            interval: Duration::from_millis(400),
            grace: Duration::from_millis(2_000),
            hard_pct: 125,
        }
    }

    fn sample(rss_mb: u64, vsz_mb: u64) -> Sample {
        Sample {
            rss_bytes: rss_mb * MIB,
            vsz_bytes: vsz_mb * MIB,
        }
    }

    #[test]
    fn hard_threshold_is_one_and_a_quarter() {
        assert_eq!(cfg(4096, 0).hard_bytes(4096 * MIB), 5120 * MIB);
        assert_eq!(cfg(0, 0).hard_bytes(0), 0);
    }

    #[test]
    fn disabled_limit_never_breaches() {
        let mut state = State::default();
        let c = cfg(0, 0);
        let t = Instant::now();
        assert_eq!(state.observe(&c, sample(1_000_000, 1_000_000), t), Verdict::Ok);
        assert!(!c.enabled());
    }

    #[test]
    fn below_limit_is_ok_and_resets_the_episode() {
        let mut state = State::default();
        let c = cfg(100, 0);
        let t0 = Instant::now();
        assert!(matches!(
            state.observe(&c, sample(120, 0), t0),
            Verdict::Soft { .. }
        ));
        // Back under the limit: episode cleared, so the next breach is soft
        // again (a fresh log line) rather than an immediate hard exit.
        assert_eq!(state.observe(&c, sample(90, 0), t0 + Duration::from_millis(100)), Verdict::Ok);
        assert!(matches!(
            state.observe(&c, sample(120, 0), t0 + Duration::from_millis(200)),
            Verdict::Soft { .. }
        ));
    }

    #[test]
    fn soft_then_held_then_hard_after_the_grace_window() {
        let mut state = State::default();
        let c = cfg(100, 0);
        let t0 = Instant::now();
        assert!(matches!(
            state.observe(&c, sample(110, 0), t0),
            Verdict::Soft { .. }
        ));
        match state.observe(&c, sample(110, 0), t0 + Duration::from_millis(500)) {
            Verdict::Held { elapsed, .. } => {
                assert_eq!(elapsed, Duration::from_millis(500));
            }
            other => panic!("expected Held, got {other:?}"),
        }
        match state.observe(&c, sample(110, 0), t0 + Duration::from_millis(2_000)) {
            Verdict::Hard { reason, .. } => assert_eq!(reason, HardReason::GraceExpired),
            other => panic!("expected Hard, got {other:?}"),
        }
    }

    #[test]
    fn hard_limit_trips_immediately() {
        let mut state = State::default();
        let c = cfg(100, 0);
        // 125 MiB == exactly 125 % of 100 MiB.
        match state.observe(&c, sample(125, 0), Instant::now()) {
            Verdict::Hard { reason, rss, .. } => {
                assert_eq!(reason, HardReason::AboveHardLimit);
                assert_eq!(rss, 125 * MIB);
            }
            other => panic!("expected Hard, got {other:?}"),
        }
    }

    #[test]
    fn vsz_limit_is_enforced_when_configured() {
        let mut state = State::default();
        let c = cfg(0, 2048);
        let t = Instant::now();
        // Small RSS, huge virtual size: the 85.7 GB total-vm shape. 2100 MiB
        // is over the 2048 MiB limit but under the 2560 MiB hard threshold,
        // so this is the soft breach the async main acts on.
        match state.observe(&c, sample(100, 2100), t) {
            Verdict::Soft { vsz, .. } => assert_eq!(vsz, 2100 * MIB),
            other => panic!("expected Soft, got {other:?}"),
        }
        // And it is off unless asked for.
        let mut state = State::default();
        let c = cfg(4096, 0);
        assert_eq!(state.observe(&c, sample(100, 3000), t), Verdict::Ok);
    }

    #[test]
    fn a_missing_sample_never_acts() {
        let mut state = State::default();
        let c = cfg(1, 0);
        let (s, v) = poll_once(&c, &mut state, &NoSample, Instant::now());
        assert!(s.is_none());
        assert_eq!(v, Verdict::Ok);
    }

    #[test]
    fn a_fake_reader_drives_the_state_machine() {
        let mut state = State::default();
        let c = cfg(64, 0);
        let t = Instant::now();
        let (s, v) = poll_once(&c, &mut state, &FakeRss(sample(10, 0)), t);
        assert_eq!(s.unwrap().rss_bytes, 10 * MIB);
        assert_eq!(v, Verdict::Ok);
        let (_, v) = poll_once(&c, &mut state, &FakeRss(sample(200, 0)), t);
        assert!(matches!(v, Verdict::Hard { .. }));
    }

    #[test]
    fn status_line_parses_vmrss_and_vmsize() {
        let text = "Name:\tkyvelix\nVmPeak:\t  900000 kB\nVmSize:\t  800000 kB\n\
                    VmLck:\t       0 kB\nVmRSS:\t  123456 kB\n";
        let s = parse_status(text).expect("VmRSS present");
        assert_eq!(s.rss_bytes, 123_456 * 1024);
        assert_eq!(s.vsz_bytes, 800_000 * 1024);
        assert!(parse_status("Name:\tkyvelix\n").is_none());
    }

    #[test]
    fn flag_wins_and_an_explicit_zero_disables() {
        let _g = ENV_LOCK.lock().unwrap();
        std::env::remove_var(ENV_LIMIT_MB);
        std::env::remove_var(ENV_VSZ_MB);
        assert_eq!(Config::resolve(None).rss_limit, 0);
        assert!(!Config::resolve(None).enabled());
        assert_eq!(Config::resolve(Some(0)).rss_limit, 0);
        assert!(!Config::resolve(Some(0)).enabled());
        assert_eq!(
            Config::resolve(Some(DEFAULT_RECOMMENDED_MB)).rss_limit,
            4096 * MIB
        );
        std::env::set_var(ENV_LIMIT_MB, "2048");
        assert_eq!(Config::resolve(None).rss_limit, 2048 * MIB);
        // The flag still wins over the environment, including an explicit 0.
        assert_eq!(Config::resolve(Some(0)).rss_limit, 0);
        assert_eq!(Config::resolve(Some(64)).rss_limit, 64 * MIB);
        std::env::remove_var(ENV_LIMIT_MB);
    }

    #[test]
    fn an_explicit_env_zero_stays_off() {
        let _g = ENV_LOCK.lock().unwrap();
        std::env::set_var(ENV_LIMIT_MB, "0");
        assert_eq!(Config::resolve(None).rss_limit, 0);
        assert!(!Config::resolve(None).enabled());
        std::env::remove_var(ENV_LIMIT_MB);
    }

    #[test]
    fn interval_and_grace_are_clamped() {
        let _g = ENV_LOCK.lock().unwrap();
        std::env::set_var(ENV_INTERVAL_MS, "1");
        std::env::set_var(ENV_GRACE_MS, "999999999");
        let c = Config::resolve(None);
        assert_eq!(c.interval, Duration::from_millis(50));
        assert_eq!(c.grace, Duration::from_millis(600_000));
        std::env::remove_var(ENV_INTERVAL_MS);
        std::env::remove_var(ENV_GRACE_MS);
    }
}
