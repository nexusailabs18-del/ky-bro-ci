//! KYVELIX-W552A: before/after benchmark for the net W550A fixes.
//!
//! Run: cargo run -p net --example w552a_bench
//! Measures: (1) duplicate origin-hint scan elimination (scan cache),
//! (2) bounded per-identity preconnect client cache growth vs old unbounded
//! retention, (3) sync H3 caller-side wait cap.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use kyvelix_fp::persona::PersonaProfile;
use net::h3::pool::H3Pool;
use net::{
    clear_preconnect_cache, clear_scan_origin_hints_cache, preconnect_cache_stats,
    scan_origin_hints, scan_origin_hints_stats, spawn_preconnect_cached, Client, ClientConfig,
    H3Request, PreconnectCacheStats, QuicConfig, TlsConfig,
};
use url::Url;

fn rss_kb() -> usize {
    std::fs::read_to_string("/proc/self/statm")
        .ok()
        .and_then(|s| s.split_whitespace().nth(1)?.parse::<usize>().ok())
        .map(|pages| pages * 4)
        .unwrap_or(0)
}

fn main() {
    // ---- 1. Duplicate scan: scan_origin_hints called twice on same doc ----
    {
        let base = Url::parse("https://news.ycombinator.com/").unwrap();
        let mut html = String::from("<!doctype html><html><head>");
        for i in 0..20 {
            html.push_str(&format!(
                "<link rel=\"stylesheet\" href=\"https://cdn{i}.w552a.example/a.css\">"
            ));
        }
        html.push_str("</head><body>");
        while html.len() < 100_000 {
            html.push_str("<p>hello world lorem ipsum dolor sit amet consectetur</p>");
        }
        html.push_str("</body></html>");

        clear_scan_origin_hints_cache();
        let t0 = Instant::now();
        let a = scan_origin_hints(&base, &html);
        let t_first = t0.elapsed();
        let t1 = Instant::now();
        let b = scan_origin_hints(&base, &html);
        let t_second = t1.elapsed();
        assert_eq!(a, b);
        let st = scan_origin_hints_stats();
        println!(
            "scan_cache: doc={}B hints={} first={:.1}us second={:.1}us scans={} hits={} entries={} (duplicate scans avoided={})",
            html.len(),
            a.len(),
            t_first.as_secs_f64() * 1e6,
            t_second.as_secs_f64() * 1e6,
            st.scans,
            st.hits,
            st.entries,
            st.hits
        );
        clear_scan_origin_hints_cache();
    }

    // ---- 2. Preconnect client cache growth: old unbounded vs new cap 16 ----
    {
        let profile = PersonaProfile::Chrome131Win11;
        let n = 96usize;
        let base = Url::parse("http://doc.invalid/").unwrap();
        let html = r#"<html><head><link rel="preconnect" href="http://127.0.0.1:9/"></head></html>"#;

        // Old-style: cdp PRECONNECT_CLIENTS keeps every per-identity Client
        // alive in an unbounded HashMap.
        clear_preconnect_cache();
        let r0 = rss_kb();
        let mut old: Vec<Arc<Mutex<Client>>> = Vec::with_capacity(n);
        for i in 0..n {
            let cfg = ClientConfig {
                tls: TlsConfig {
                    identity: format!("w552a-old-{i}"),
                    persona_profile: profile,
                    ..TlsConfig::default()
                },
                ..ClientConfig::default()
            };
            old.push(Arc::new(Mutex::new(Client::new(cfg).expect("client"))));
        }
        let old_rss_delta = rss_kb().saturating_sub(r0);
        let old_retained = old.len();
        drop(old);
        clear_preconnect_cache();

        // New: net's bounded LRU/TTL cache (default cap 16).
        let r1 = rss_kb();
        let mut tasks = Vec::new();
        for i in 0..n {
            let id = format!("w552a-new-{i}");
            if let Some(t) = spawn_preconnect_cached(
                "chrome131-win11",
                profile,
                &id,
                &base,
                html,
            ) {
                tasks.push(t);
            }
        }
        for t in tasks {
            let _ = t.join_timeout(Duration::from_millis(500));
        }
        let new_rss_delta = rss_kb().saturating_sub(r1);
        let PreconnectCacheStats {
            entries,
            max_entries,
            hits,
            created,
            evicted,
            expired,
        } = preconnect_cache_stats();
        println!(
            "preconnect_cache: identities={n} old_retained={old_retained} old_rss_delta={old_rss_delta}KB | new_entries={entries}/{max_entries} created={created} evicted={evicted} hits={hits} expired={expired} new_rss_delta={new_rss_delta}KB"
        );
        clear_preconnect_cache();
    }

    // ---- 3. Sync H3 wait: bounded caller wait vs full hard budget --------
    {
        let pool = H3Pool::new();
        let quic = QuicConfig::default();
        let addr: SocketAddr = "192.0.2.1:443".parse().unwrap();
        let url = Url::parse("https://w552a-blackhole.example/").unwrap();
        let req = H3Request::get(url);
        let connect = Duration::from_millis(5000);
        let io = Duration::from_millis(3000);
        let hard_budget = connect + io + Duration::from_millis(250);
        let sync_cap = Duration::from_millis(2000);
        let pending = pool
            .submit(
                &quic,
                addr,
                "w552a-blackhole.example",
                443,
                req,
                connect,
                io,
                hard_budget,
            )
            .expect("submitted");
        let t = Instant::now();
        let timed_out = pending_wait(pool, pending, sync_cap).is_none();
        let elapsed = t.elapsed();
        println!(
            "h3_sync_wait: hard_budget={}ms default_hard_budget=4750ms sync_cap={}ms measured_stall_wait={:.1}ms timed_out={timed_out}",
            hard_budget.as_millis(),
            sync_cap.as_millis(),
            elapsed.as_secs_f64() * 1e3,
        );
    }
}

fn pending_wait(
    pool: H3Pool,
    pending: net::h3::pool::H3Pending,
    timeout: Duration,
) -> Option<Result<net::H3Outcome, net::NetError>> {
    // H3Pool::wait_timeout consumes self? No: &self; but pool is owned here.
    pool.wait_timeout(pending, timeout)
}
