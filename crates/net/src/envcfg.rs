//! KYVELIX-W558A: process-stable net configuration snapshot.
//!
//! Before this module every request path read kill switches and timing knobs
//! with `std::env::var` (`dns_cache_enabled`, `h3_env_on`, shared-pool knobs,
//! …). Reading the process environment from worker/request threads while
//! another crate calls `std::env::set_var` (the browser's per-tab viewport
//! publish does) is a libc data race and makes behaviour depend on timing.
//!
//! All net env reads go through [`env`], which snapshots every knob once on
//! first use (`OnceLock`) and never touches the environment again. Tests that
//! deliberately flip a knob call [`reset_env_config_for_tests`] after
//! mutating the environment (the production path never does).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{OnceLock, RwLock};

#[derive(Clone, Copy, Debug)]
pub(crate) struct NetEnvConfig {
    pub dns_cache: bool,
    pub tfo: bool,
    pub preconnect: bool,
    pub auto_preconnect: bool,
    pub auto_preconnect_concurrency: usize,
    pub auto_preconnect_max: usize,
    pub preconnect_cache_max: usize,
    pub preconnect_cache_ttl_ms: u64,
    pub preconnect_workers: usize,
    pub h3: bool,
    pub h3_connect_timeout_ms: u64,
    pub h3_io_timeout_ms: u64,
    pub h3_sync_wait_ms: u64,
    pub happy_eyeballs_ms: Option<u64>,
    pub h3_resume: bool,
    pub h3_0rtt: bool,
    pub prewarm: bool,
    pub prewarm_idle_ms: u64,
    pub tls_tickets: bool,
    pub tls_0rtt: bool,
    pub h2_coalesce_ms: u64,
    pub h2_burst_conns: usize,
    pub h2_conn_streams: usize,
    pub shared_pool: bool,
    pub stream_decode: bool,
    pub h3_trace: bool,
    /// KYVELIX-W747A: per-dispatch diagnostics for the shared h2 driver
    /// (batch shape, reserved streams, coalesce wait). Off by default; the
    /// line is only written when the driver actually dispatches, so a
    /// diagnostic build costs nothing on the request path.
    pub driver_debug: bool,
}

fn var(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

fn off_name(name: &str) -> bool {
    matches!(
        var(name).unwrap_or_default().trim().to_ascii_lowercase().as_str(),
        "0" | "false" | "off" | "no"
    )
}

fn flag(name: &str) -> bool {
    !off_name(name)
}

fn usize_clamped(name: &str, default: usize, lo: usize, hi: usize) -> usize {
    var(name)
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(default)
        .clamp(lo, hi)
}

fn u64_clamped(name: &str, default: u64, lo: u64, hi: u64) -> u64 {
    var(name)
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(default)
        .clamp(lo, hi)
}

fn u64_positive(name: &str, default: u64) -> u64 {
    var(name)
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|&v| v > 0)
        .unwrap_or(default)
}

impl NetEnvConfig {
    fn from_env() -> Self {
        let preconnect = flag("KYVELIX_NET_PRECONNECT");
        let auto_preconnect = preconnect && flag("KYVELIX_NET_AUTO_PRECONNECT");
        let h3_resume = flag("KYVELIX_NET_H3_RESUME");
        Self {
            dns_cache: flag("KYVELIX_NET_DNS_CACHE"),
            tfo: flag("KYVELIX_NET_TFO"),
            preconnect,
            auto_preconnect,
            auto_preconnect_concurrency: usize_clamped(
                "KYVELIX_NET_AUTO_PRECONNECT_CONCURRENCY",
                4,
                1,
                8,
            ),
            auto_preconnect_max: usize_clamped("KYVELIX_NET_AUTO_PRECONNECT_MAX", 8, 1, 32),
            preconnect_cache_max: usize_clamped("KYVELIX_NET_PRECONNECT_CACHE_MAX", 16, 1, 64),
            preconnect_cache_ttl_ms: u64_clamped(
                "KYVELIX_NET_PRECONNECT_CACHE_TTL_MS",
                120_000,
                50,
                600_000,
            ),
            preconnect_workers: usize_clamped("KYVELIX_NET_PRECONNECT_WORKERS", 4, 1, 8),
            h3: flag("KYVELIX_NET_H3"),
            h3_connect_timeout_ms: u64_positive("KYVELIX_NET_H3_TIMEOUT_MS", 1500),
            h3_io_timeout_ms: u64_positive("KYVELIX_NET_H3_IO_TIMEOUT_MS", 3000),
            h3_sync_wait_ms: u64_positive("KYVELIX_NET_H3_SYNC_WAIT_MS", 2000),
            happy_eyeballs_ms: var("KYVELIX_NET_HAPPY_EYEBALLS_MS")
                .and_then(|v| v.parse::<u64>().ok()),
            h3_resume,
            h3_0rtt: h3_resume && flag("KYVELIX_NET_H3_0RTT"),
            prewarm: flag("KYVELIX_NET_PREWARM"),
            prewarm_idle_ms: u64_clamped("KYVELIX_NET_PREWARM_IDLE_MS", 30_000, 50, 30_000),
            tls_tickets: flag("KYVELIX_NET_TLS_TICKETS"),
            tls_0rtt: flag("KYVELIX_NET_TLS_0RTT"),
            h2_coalesce_ms: var("KYVELIX_NET_H2_COALESCE_MS")
                .and_then(|v| v.trim().parse::<u64>().ok())
                .unwrap_or(4)
                .min(50),
            h2_burst_conns: usize_clamped("KYVELIX_NET_H2_BURST_CONNS", 6, 1, 16),
            h2_conn_streams: usize_clamped("KYVELIX_NET_H2_CONN_STREAMS", 4, 1, 64),
            shared_pool: flag("KYVELIX_NET_SHARED_POOL"),
            stream_decode: std::env::var_os("KYVELIX_NET_STREAM_DECODE")
                .map(|v| v != "0")
                .unwrap_or(true),
            h3_trace: std::env::var_os("KYVELIX_H3_TRACE").is_some(),
            driver_debug: std::env::var_os("KYVELIX_NET_DRIVER_DEBUG").is_some(),
        }
    }
}

static BASE: OnceLock<NetEnvConfig> = OnceLock::new();
static HAS_OVERRIDE: AtomicBool = AtomicBool::new(false);
static TEST_OVERRIDE: RwLock<Option<NetEnvConfig>> = RwLock::new(None);

/// The process-stable net config snapshot (one env read per process in
/// production; tests refresh it through [`reset_env_config_for_tests`]).
pub(crate) fn env() -> NetEnvConfig {
    if HAS_OVERRIDE.load(Ordering::Acquire) {
        if let Ok(g) = TEST_OVERRIDE.read() {
            if let Some(c) = *g {
                return c;
            }
        }
    }
    *BASE.get_or_init(NetEnvConfig::from_env)
}

/// Re-read the environment into the test override after a test mutates a
/// `KYVELIX_NET_*` variable. Not for production use.
#[doc(hidden)]
pub fn reset_env_config_for_tests() {
    let c = NetEnvConfig::from_env();
    if let Ok(mut g) = TEST_OVERRIDE.write() {
        *g = Some(c);
        HAS_OVERRIDE.store(true, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn w558a_env_snapshot_is_stable_until_reset() {
        let old = std::env::var("KYVELIX_NET_DNS_CACHE").ok();
        std::env::remove_var("KYVELIX_NET_DNS_CACHE");
        reset_env_config_for_tests();
        assert!(env().dns_cache, "default ON");
        std::env::set_var("KYVELIX_NET_DNS_CACHE", "0");
        // The production snapshot does not re-read the environment.
        assert!(env().dns_cache, "cached snapshot unaffected by set_var");
        reset_env_config_for_tests();
        assert!(!env().dns_cache, "explicit test reset re-reads env");
        match old {
            Some(v) => std::env::set_var("KYVELIX_NET_DNS_CACHE", v),
            None => std::env::remove_var("KYVELIX_NET_DNS_CACHE"),
        }
        reset_env_config_for_tests();
    }
}
