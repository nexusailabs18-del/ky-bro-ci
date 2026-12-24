//! KYVELIX-W277A — event-driven CDP readiness signal for the bin crate.
//!
//! Chrome prints `DevTools listening on ...` and launchers (Playwright,
//! Puppeteer, Selenium) either watch that line or poll `/json/version`.
//! Polling costs the launcher 0–50 ms of pure wait per attempt (the
//! controller's 50 ms poll granularity), which dwarfs the engine's own
//! ~2 ms boot. This module gives the engine a **file-based ready event**:
//! the moment the CDP listener is accepting TCP connections, the bin crate
//! writes a small JSON file (atomically, via tmp+rename) that a launcher
//! can `stat()`/read instead of polling the HTTP endpoint.
//!
//! It owns no engine state and touches no engine internals — the only
//! engine fact it uses is "the CDP port accepts a connection", probed with
//! a plain `TcpStream::connect` against our own listener (the connection is
//! closed immediately by the peer side of the probe; the CDP accept loop
//! sees a zero-byte read and drops it, exactly like a health check).

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use tokio::net::TcpStream;
use tokio::sync::Notify;
use tracing::field::{Field, Visit};
use tracing::{info, warn};

use crate::cli::Cli;

/// KYVELIX-W564A: in-process bind notification. `cdp::server` emits
/// `info!("CDP listening on ...")` immediately after `TcpListener::bind`
/// succeeds; `CdpListeningLayer` rings this `Notify` from that event so the
/// ready task wakes on the actual bind instead of polling the port on a
/// timer. `notify_one` stores a permit, so a signal emitted before the wait
/// task awaits is not lost.
static CDP_LISTENING: Notify = Notify::const_new();

/// Tracing layer installed when a ready file is requested; observes the
/// `cdp::server` "CDP listening on" INFO event at any configured log level
/// (it is a separate registry layer, not filtered by the fmt layer).
pub struct CdpListeningLayer;

struct ListeningProbe {
    seen: bool,
}

impl Visit for ListeningProbe {
    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" && value.contains("CDP listening on") {
            self.seen = true;
        }
    }

    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if self.seen || field.name() != "message" {
            return;
        }
        if format!("{value:?}").contains("CDP listening on") {
            self.seen = true;
        }
    }
}

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for CdpListeningLayer {
    fn on_event(
        &self,
        event: &tracing::Event<'_>,
        _ctx: tracing_subscriber::layer::Context<'_, S>,
    ) {
        let meta = event.metadata();
        if *meta.level() != tracing::Level::INFO || !meta.target().starts_with("cdp") {
            return;
        }
        let mut probe = ListeningProbe { seen: false };
        event.record(&mut probe);
        if probe.seen {
            CDP_LISTENING.notify_one();
        }
    }
}

/// Env fallback for `--ready-file` (the shared `KYVELIX_*` convention).
pub const READY_FILE_ENV: &str = "KYVELIX_READY_FILE";

/// Resolve the ready-file path: `--ready-file PATH` wins, otherwise
/// `$KYVELIX_READY_FILE`. `None` disables the signal (default: off, so the
/// default boot is byte-identical in behaviour).
pub fn resolve_path(cli: &Cli) -> Option<PathBuf> {
    cli.ready_file
        .clone()
        .or_else(|| std::env::var_os(READY_FILE_ENV).map(PathBuf::from))
        .filter(|p| !p.as_os_str().is_empty())
}

/// The ready-file payload. Small, self-describing, and stable: a launcher
/// only needs `ready == true` plus the endpoint coordinates.
///
/// KYVELIX-W771A: also carries the memory watchdog's limit and the current
/// RSS (`mem_limit_mb`, `mem_rss_mb`; both 0 when the guard is off), so a
/// launcher/scraper watching this file can see the guard without a CDP
/// round trip.
pub fn payload(port: u16) -> Value {
    let (mem_limit_mb, mem_rss_mb) = mem_fields();
    json!({
        "ready": true,
        "transport": "tcp",
        "port": port,
        "cdp_http": format!("http://127.0.0.1:{port}/json/version"),
        "ws_base": format!("ws://127.0.0.1:{port}"),
        "pid": std::process::id(),
        "epoch_us": now_us(),
        "mem_limit_mb": mem_limit_mb,
        "mem_rss_mb": mem_rss_mb,
    })
}

/// Pipe transport has no port to probe: the FD 3/4 pipe is usable as soon as
/// `cdp::pipe::start` returns, so the signal is written immediately.
pub fn pipe_payload() -> Value {
    let (mem_limit_mb, mem_rss_mb) = mem_fields();
    json!({
        "ready": true,
        "transport": "pipe",
        "pid": std::process::id(),
        "epoch_us": now_us(),
        "mem_limit_mb": mem_limit_mb,
        "mem_rss_mb": mem_rss_mb,
    })
}

/// KYVELIX-W771A: (limit MiB, current RSS MiB) from the memory watchdog.
fn mem_fields() -> (u64, u64) {
    const MIB: u64 = 1024 * 1024;
    (
        crate::memguard::limit_bytes() / MIB,
        crate::memguard::current_rss_bytes() / MIB,
    )
}

/// Atomic publish: write `<path>.tmp.<pid>` then rename over `<path>`, so a
/// reader ever sees either no file or a complete one (never a partial JSON).
pub fn write_atomic(path: &Path, payload: &Value) -> std::io::Result<()> {
    let bytes = serde_json::to_vec(payload)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(&bytes)?;
        f.write_all(b"\n")?;
        // KYVELIX-W476A: no fdatasync here. The ready file is a transient
        // same-machine readiness signal, not crash-durable state: the atomic
        // rename below publishes the complete bytes through the page cache
        // (a reader sees either no file or the full JSON), while fdatasync
        // cost ~3-5 ms on disk-backed /tmp and dominated spawn→CDP-ready.
    }
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// Probe the CDP port until it accepts a connection, then publish the ready
/// file. Bounded (10 s) so a failed bind can never leave a stray task
/// spinning; on timeout no file is written (an absent file is a safe
/// "not ready", a stale file would not be).
pub async fn wait_and_signal(port: u16, path: PathBuf) {
    let deadline = Instant::now() + Duration::from_secs(10);
    // KYVELIX-W564A: event-driven bind wait. `CdpListeningLayer` rings
    // `CDP_LISTENING` when cdp::server logs "CDP listening on ..." right after
    // `TcpListener::bind` succeeds. Await that notification instead of
    // sleeping on a fixed 100 µs poll loop. The short timer is only a bounded
    // fallback for environments where the tracing event is not observed
    // (e.g. a custom subscriber); normal boots wake on the event itself and
    // never arm a timer.
    tokio::select! {
        _ = CDP_LISTENING.notified() => {}
        _ = tokio::time::sleep(Duration::from_millis(2)) => {}
    }
    // KYVELIX-W491A probe confirmation: connect once to verify the listener's
    // accept path is live (the event fires in the same task right after bind,
    // before its accept loop). If the event was missed, yield for the first
    // attempts, then fall back to bounded exponential backoff (100 µs doubling
    // to 10 ms) so a slow/never bind cannot burn CPU: ≤~1,000 wakeups over
    // the 10 s bound instead of a fixed 100 µs cadence (~100k attempts).
    let mut spins = 0u32;
    let mut backoff = Duration::from_micros(100);
    loop {
        match TcpStream::connect(("127.0.0.1", port)).await {
            Ok(_stream) => break,
            Err(_) if Instant::now() < deadline => {
                if spins < 64 {
                    spins += 1;
                    tokio::task::yield_now().await;
                } else {
                    tokio::time::sleep(backoff).await;
                    backoff = (backoff * 2).min(Duration::from_millis(10));
                }
            }
            Err(_) => {
                warn!(
                    "ready-file: CDP port {port} never accepted a connection within 10s; \
                     no ready file written at {}",
                    path.display()
                );
                return;
            }
        }
    }
    match write_atomic(&path, &payload(port)) {
        Ok(()) => info!(
            "CDP ready signal written: {} (port {port} accepting)",
            path.display()
        ),
        Err(e) => warn!("ready-file: failed to write {}: {e}", path.display()),
    }
}

fn now_us() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_micros())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    /// Env-mutating tests must not race each other: the repo's mandated test
    /// command is `--test-threads=1`, but a plain `cargo test` run would
    /// otherwise interleave these.
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn cli_with(ready_file: Option<PathBuf>) -> Cli {
        let mut cli = Cli::parse_from(["kyvelix"]);
        cli.ready_file = ready_file;
        cli
    }

    #[test]
    fn flag_wins_over_env() {
        let _g = ENV_LOCK.lock().unwrap();
        std::env::set_var(READY_FILE_ENV, "/tmp/from-env");
        let p = resolve_path(&cli_with(Some(PathBuf::from("/tmp/from-flag"))));
        assert_eq!(p, Some(PathBuf::from("/tmp/from-flag")));
        std::env::remove_var(READY_FILE_ENV);
    }

    #[test]
    fn env_is_the_fallback() {
        let _g = ENV_LOCK.lock().unwrap();
        std::env::set_var(READY_FILE_ENV, "/tmp/from-env");
        let p = resolve_path(&cli_with(None));
        assert_eq!(p, Some(PathBuf::from("/tmp/from-env")));
        std::env::remove_var(READY_FILE_ENV);
    }

    #[test]
    fn absent_everywhere_disables_the_signal() {
        let _g = ENV_LOCK.lock().unwrap();
        std::env::remove_var(READY_FILE_ENV);
        assert_eq!(resolve_path(&cli_with(None)), None);
    }

    #[test]
    fn empty_values_disable_the_signal() {
        let _g = ENV_LOCK.lock().unwrap();
        std::env::remove_var(READY_FILE_ENV);
        assert_eq!(resolve_path(&cli_with(Some(PathBuf::new()))), None);
    }

    #[test]
    fn payload_is_self_describing() {
        let v = payload(9333);
        assert_eq!(v["ready"], json!(true));
        assert_eq!(v["port"], json!(9333));
        assert_eq!(v["cdp_http"], json!("http://127.0.0.1:9333/json/version"));
        assert_eq!(v["ws_base"], json!("ws://127.0.0.1:9333"));
        assert!(v["pid"].is_number());
        assert!(v["epoch_us"].is_number());
        // KYVELIX-W771A: the watchdog's limit and RSS ride along (0 = off).
        assert!(v["mem_limit_mb"].is_number());
        assert!(v["mem_rss_mb"].is_number());
    }

    #[test]
    fn pipe_payload_has_no_port() {
        let v = pipe_payload();
        assert_eq!(v["ready"], json!(true));
        assert_eq!(v["transport"], json!("pipe"));
        assert!(v.get("port").is_none());
        // KYVELIX-W771A: the watchdog fields are on both transports.
        assert!(v["mem_limit_mb"].is_number());
        assert!(v["mem_rss_mb"].is_number());
    }

    #[test]
    fn write_atomic_publishes_a_complete_file() {
        let dir = std::env::temp_dir().join(format!("kyvelix-w277a-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("ready.json");
        write_atomic(&path, &payload(9222)).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let v: Value = serde_json::from_str(&text).expect("file must be complete JSON");
        assert_eq!(v["port"], json!(9222));
        // No temp files left behind.
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(leftovers, vec![std::ffi::OsString::from("ready.json")]);
        std::fs::remove_dir_all(&dir).ok();
    }
}