//! ThrottleFabric: per-host token-bucket rate limiter with concurrency cap and latency injection.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// Throttle decision for a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThrottleDecision {
    Allow,
    Delay(u64), // milliseconds
    Reject,
}

/// Configuration for a host's throttle bucket.
#[derive(Debug, Clone)]
pub struct HostThrottleConfig {
    pub requests_per_second: f64,
    pub burst: u32,
    pub max_concurrency: u32,
    pub latency_injection_ms: Option<u64>, // Optional fixed latency to inject
    pub jitter_ms: Option<u64>,            // Optional random jitter (0..jitter_ms)
}

impl Default for HostThrottleConfig {
    fn default() -> Self {
        Self {
            requests_per_second: 10.0,
            burst: 20,
            max_concurrency: 6,
            latency_injection_ms: None,
            jitter_ms: None,
        }
    }
}

/// Per-host throttle state.
struct HostState {
    config: HostThrottleConfig,
    tokens: f64,
    last_refill: u64, // milliseconds since epoch (deterministic clock)
    active_requests: u32,
    request_count: u64,
}

impl HostState {
    fn new(config: HostThrottleConfig, now: u64) -> Self {
        Self {
            tokens: config.burst as f64,
            last_refill: now,
            active_requests: 0,
            request_count: 0,
            config,
        }
    }

    fn refill(&mut self, now: u64) {
        let elapsed_ms = now.saturating_sub(self.last_refill);
        if elapsed_ms > 0 {
            let elapsed_secs = elapsed_ms as f64 / 1000.0;
            self.tokens = (self.tokens + elapsed_secs * self.config.requests_per_second)
                .min(self.config.burst as f64);
            self.last_refill = now;
        }
    }

    fn try_acquire(&mut self, now: u64) -> ThrottleDecision {
        self.refill(now);

        // Check concurrency limit
        if self.active_requests >= self.config.max_concurrency {
            return ThrottleDecision::Reject;
        }

        // Check token bucket
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            self.active_requests += 1;
            self.request_count += 1;

            // Calculate delay
            let mut delay_ms = 0u64;
            if let Some(latency) = self.config.latency_injection_ms {
                delay_ms += latency;
            }
            if let Some(jitter) = self.config.jitter_ms {
                // Deterministic jitter based on request count
                let jitter_val = (self.request_count * 1103515245 + 12345) % (jitter + 1);
                delay_ms += jitter_val;
            }

            if delay_ms > 0 {
                ThrottleDecision::Delay(delay_ms)
            } else {
                ThrottleDecision::Allow
            }
        } else {
            // Calculate time until next token
            let tokens_needed = 1.0 - self.tokens;
            let ms_until_token = ((tokens_needed / self.config.requests_per_second) * 1000.0).ceil() as u64;
            ThrottleDecision::Delay(ms_until_token.max(1))
        }
    }

    fn release(&mut self) {
        if self.active_requests > 0 {
            self.active_requests -= 1;
        }
    }
}

/// W559A: bound on live per-host throttle buckets.
const MAX_THROTTLE_HOSTS: usize = 4096;

/// Global throttle fabric managing per-host buckets.
pub struct ThrottleFabric {
    hosts: Mutex<HashMap<String, HostState>>,
    default_config: HostThrottleConfig,
}

impl ThrottleFabric {
    pub fn new() -> Self {
        Self {
            hosts: Mutex::new(HashMap::new()),
            default_config: HostThrottleConfig::default(),
        }
    }

    pub fn with_default_config(mut self, config: HostThrottleConfig) -> Self {
        self.default_config = config;
        self
    }

    /// Set or update throttle config for a host.
    pub fn set_host_config(&self, host: &str, config: HostThrottleConfig) {
        let mut hosts = self.hosts.lock().unwrap();
        if !hosts.contains_key(host) && hosts.len() >= MAX_THROTTLE_HOSTS {
            if let Some(k) = hosts.keys().find(|k| k.as_str() != host).cloned() {
                hosts.remove(&k);
            }
        }
        let now = 0; // Will be refilled on first acquire
        hosts.insert(host.to_string(), HostState::new(config, now));
    }

    /// Get throttle decision for a request to host.
    /// `now` is a deterministic timestamp in milliseconds (no wall clock in logic).
    pub fn acquire(&self, host: &str, now: u64) -> ThrottleDecision {
        let mut hosts = self.hosts.lock().unwrap();
        if !hosts.contains_key(host) && hosts.len() >= MAX_THROTTLE_HOSTS {
            if let Some(k) = hosts.keys().find(|k| k.as_str() != host).cloned() {
                hosts.remove(&k);
            }
        }
        let state = hosts.entry(host.to_string())
            .or_insert_with(|| HostState::new(self.default_config.clone(), now));
        state.try_acquire(now)
    }

    /// Release a request slot for a host.
    pub fn release(&self, host: &str) {
        let mut hosts = self.hosts.lock().unwrap();
        if let Some(state) = hosts.get_mut(host) {
            state.release();
        }
    }

    /// Get current stats for a host.
    pub fn stats(&self, host: &str) -> Option<HostStats> {
        let hosts = self.hosts.lock().unwrap();
        hosts.get(host).map(|s| HostStats {
            host: host.to_string(),
            tokens: s.tokens,
            active_requests: s.active_requests,
            request_count: s.request_count,
            config: s.config.clone(),
        })
    }

    /// Get all host stats.
    pub fn all_stats(&self) -> Vec<HostStats> {
        let hosts = self.hosts.lock().unwrap();
        hosts.iter().map(|(host, s)| HostStats {
            host: host.clone(),
            tokens: s.tokens,
            active_requests: s.active_requests,
            request_count: s.request_count,
            config: s.config.clone(),
        }).collect()
    }

    /// Reset all state (for testing).
    pub fn reset(&self) {
        self.hosts.lock().unwrap().clear();
    }
}

impl Default for ThrottleFabric {
    fn default() -> Self {
        Self::new()
    }
}

/// Host throttle statistics.
#[derive(Debug, Clone)]
pub struct HostStats {
    pub host: String,
    pub tokens: f64,
    pub active_requests: u32,
    pub request_count: u64,
    pub config: HostThrottleConfig,
}

/// RAII guard for automatic release.
pub struct ThrottleGuard {
    fabric: Arc<ThrottleFabric>,
    host: String,
}

impl ThrottleGuard {
    pub fn new(fabric: Arc<ThrottleFabric>, host: String) -> Self {
        Self { fabric, host }
    }
}

impl Drop for ThrottleGuard {
    fn drop(&mut self) {
        self.fabric.release(&self.host);
    }
}

impl ThrottleFabric {
    /// Acquire and return a guard that auto-releases on drop.
    pub fn acquire_guard(self: &Arc<Self>, host: &str, now: u64) -> (ThrottleDecision, Option<ThrottleGuard>) {
        let decision = self.acquire(host, now);
        match decision {
            ThrottleDecision::Allow | ThrottleDecision::Delay(_) => {
                (decision, Some(ThrottleGuard::new(self.clone(), host.to_string())))
            }
            ThrottleDecision::Reject => (decision, None),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn throttle_fabric_basic() {
        let fabric = Arc::new(ThrottleFabric::new());
        let config = HostThrottleConfig {
            requests_per_second: 10.0,
            burst: 5,
            max_concurrency: 3,
            latency_injection_ms: None,
            jitter_ms: None,
        };
        fabric.set_host_config("example.com", config);

        // First 5 requests should be allowed (burst). Each request is
        // released so the concurrency cap does not mask the token bucket,
        // and the timestamps are tight so the 10 req/s refill cannot
        // refill the bucket between requests.
        for i in 0..5u64 {
            let decision = fabric.acquire("example.com", i);
            assert_eq!(decision, ThrottleDecision::Allow, "Request {} should be allowed", i);
            fabric.release("example.com");
        }

        // 6th request should be delayed (bucket drained; refill is 1 token / 100ms)
        let decision = fabric.acquire("example.com", 5);
        assert!(matches!(decision, ThrottleDecision::Delay(_)));

        // After 1 second the bucket has refilled (capped at burst)
        let decision = fabric.acquire("example.com", 1005);
        assert_eq!(decision, ThrottleDecision::Allow);
    }

    #[test]
    fn throttle_fabric_concurrency() {
        let fabric = Arc::new(ThrottleFabric::new());
        let config = HostThrottleConfig {
            requests_per_second: 100.0,
            burst: 100,
            max_concurrency: 2,
            latency_injection_ms: None,
            jitter_ms: None,
        };
        fabric.set_host_config("example.com", config);

        // Acquire 2 concurrent
        let (d1, g1) = fabric.acquire_guard("example.com", 0);
        let (d2, g2) = fabric.acquire_guard("example.com", 0);
        assert_eq!(d1, ThrottleDecision::Allow);
        assert_eq!(d2, ThrottleDecision::Allow);
        assert!(g1.is_some());
        assert!(g2.is_some());

        // 3rd should be rejected (concurrency limit)
        let (d3, g3) = fabric.acquire_guard("example.com", 0);
        assert_eq!(d3, ThrottleDecision::Reject);
        assert!(g3.is_none());

        // Release one
        drop(g1);

        // Now should be allowed
        let (d4, g4) = fabric.acquire_guard("example.com", 0);
        assert_eq!(d4, ThrottleDecision::Allow);
        assert!(g4.is_some());
    }

    #[test]
    fn throttle_fabric_latency_injection() {
        let fabric = Arc::new(ThrottleFabric::new());
        let config = HostThrottleConfig {
            requests_per_second: 100.0,
            burst: 100,
            max_concurrency: 10,
            latency_injection_ms: Some(50),
            jitter_ms: None,
        };
        fabric.set_host_config("example.com", config);

        let decision = fabric.acquire("example.com", 0);
        assert!(matches!(decision, ThrottleDecision::Delay(50)));
    }

    #[test]
    fn throttle_fabric_jitter() {
        let fabric = ThrottleFabric::new();
        let config = HostThrottleConfig {
            requests_per_second: 100.0,
            burst: 100,
            max_concurrency: 10,
            latency_injection_ms: Some(10),
            jitter_ms: Some(20),
        };
        fabric.set_host_config("example.com", config);

        let decision = fabric.acquire("example.com", 0);
        assert!(matches!(decision, ThrottleDecision::Delay(d) if d >= 10 && d <= 30));
    }

    #[test]
    fn throttle_fabric_deterministic() {
        // Same inputs should produce same outputs
        let fabric1 = ThrottleFabric::new();
        let fabric2 = ThrottleFabric::new();
        let config = HostThrottleConfig {
            requests_per_second: 10.0,
            burst: 5,
            max_concurrency: 10,
            latency_injection_ms: Some(5),
            jitter_ms: Some(10),
        };
        fabric1.set_host_config("example.com", config.clone());
        fabric2.set_host_config("example.com", config);

        for i in 0..10 {
            let d1 = fabric1.acquire("example.com", i * 100);
            let d2 = fabric2.acquire("example.com", i * 100);
            assert_eq!(d1, d2, "Decision {} differs", i);
        }
    }
}