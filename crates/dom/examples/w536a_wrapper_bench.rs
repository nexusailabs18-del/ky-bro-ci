//! KYVELIX-W536A — wrapper table retention / prune benchmark.
//!
//! Simulates cdp-style usage where `release`/`prune` are never called:
//! nodes are created, wrapped, and freed directly in the arena (raw free),
//! so the wrapper table accumulates stale entries unless it self-prunes.

use dom::node::NodeId;
use dom::{parse_html, Document};
use std::time::Instant;

fn rss_kb() -> u64 {
    std::fs::read_to_string("/proc/self/statm")
        .ok()
        .and_then(|s| s.split_whitespace().nth(1)?.parse::<u64>().ok())
        .map(|p| p * 4)
        .unwrap_or(0)
}

fn table_stats(doc: &Document) -> (usize, usize, u64) {
    let t = doc.wrappers.lock().unwrap();
    (t.capacity(), t.live_count(), t.created_total())
}

fn main() {
    // ---- 1. raw-free churn: 100k create/ensure/raw-free ops ----
    {
        let mut doc = Document::new();
        let rss0 = rss_kb();
        let t0 = Instant::now();
        for _ in 0..100_000 {
            let id = doc.create_element("div");
            let h = doc.ensure_wrapper_handle(id).unwrap();
            assert_eq!(doc.resolve_wrapper_handle(h), Some(id));
            doc.arena.free(id);
        }
        let elapsed = t0.elapsed();
        let (cap, live, created) = table_stats(&doc);
        let rss1 = rss_kb();
        println!(
            "raw_free_churn_100k: capacity={cap} live={live} created={created} elapsed_ms={:.2} ns_per_op={:.1} rss_delta_kb={}",
            elapsed.as_secs_f64() * 1000.0,
            elapsed.as_nanos() as f64 / 100_000.0,
            rss1.saturating_sub(rss0)
        );
    }

    // ---- 2. mixed live + churn: 1000 live wrapped nodes + 100k raw-free churn ----
    {
        let mut doc = Document::new();
        let mut live_ids = Vec::with_capacity(1000);
        for _ in 0..1000 {
            let id = doc.create_element("span");
            doc.ensure_wrapper_handle(id).unwrap();
            live_ids.push(id);
        }
        let rss0 = rss_kb();
        let t0 = Instant::now();
        for _ in 0..100_000 {
            let id = doc.create_element("div");
            let h = doc.ensure_wrapper_handle(id).unwrap();
            assert_eq!(doc.resolve_wrapper_handle(h), Some(id));
            doc.arena.free(id);
        }
        let elapsed = t0.elapsed();
        let (cap, live, created) = table_stats(&doc);
        let rss1 = rss_kb();
        // Live handles must still resolve after churn.
        for &id in &live_ids {
            let h = doc.wrapper_handle(id).expect("live handle preserved");
            assert_eq!(doc.resolve_wrapper_handle(h), Some(id));
        }
        println!(
            "mixed_live_churn_100k: capacity={cap} live={live} created={created} elapsed_ms={:.2} ns_per_op={:.1} rss_delta_kb={}",
            elapsed.as_secs_f64() * 1000.0,
            elapsed.as_nanos() as f64 / 100_000.0,
            rss1.saturating_sub(rss0)
        );
    }

    // ---- 3. detached node handle preserved across churn ----
    {
        let mut doc = parse_html("<html><body><div id=a><span id=b>x</span></div></body></html>");
        let a = doc.get_element_by_id("a").unwrap();
        let b = doc.get_element_by_id("b").unwrap();
        let hb = doc.ensure_wrapper_handle(b).unwrap();
        doc.remove_child(a, b).unwrap();
        for _ in 0..10_000 {
            let id = doc.create_element("div");
            doc.ensure_wrapper_handle(id).unwrap();
            doc.arena.free(id);
        }
        assert_eq!(doc.resolve_wrapper_handle(hb), Some(b), "detached handle survives");
        let (cap, live, created) = table_stats(&doc);
        println!("detached_preserved: capacity={cap} live={live} created={created} detached_ok=true");
    }

    // ---- 4. explicit prune cost on a large stale table ----
    {
        let mut doc = Document::new();
        let mut ids = Vec::with_capacity(100_000);
        for _ in 0..100_000 {
            let id = doc.create_element("div");
            doc.ensure_wrapper_handle(id).unwrap();
            ids.push(id);
        }
        for id in ids {
            doc.arena.free(id);
        }
        let (cap_before, live_before, _) = table_stats(&doc);
        let t0 = Instant::now();
        let reclaimed = doc.prune_wrapper_handles();
        let elapsed = t0.elapsed();
        let (cap_after, live_after, _) = table_stats(&doc);
        println!(
            "explicit_prune_100k: cap_before={cap_before} live_before={live_before} reclaimed={reclaimed} cap_after={cap_after} live_after={live_after} elapsed_ms={:.2} ns_per_entry={:.1}",
            elapsed.as_secs_f64() * 1000.0,
            elapsed.as_nanos() as f64 / 100_000.0
        );
    }

    // ---- 5. free_node churn (release path) 100k ops ----
    {
        let mut doc = Document::new();
        let rss0 = rss_kb();
        let t0 = Instant::now();
        for _ in 0..100_000 {
            let id = doc.create_element("div");
            let h = doc.ensure_wrapper_handle(id).unwrap();
            assert_eq!(doc.resolve_wrapper_handle(h), Some(id));
            doc.free_node(id);
        }
        let elapsed = t0.elapsed();
        let (cap, live, created) = table_stats(&doc);
        let rss1 = rss_kb();
        println!(
            "free_node_churn_100k: capacity={cap} live={live} created={created} elapsed_ms={:.2} ns_per_op={:.1} rss_delta_kb={}",
            elapsed.as_secs_f64() * 1000.0,
            elapsed.as_nanos() as f64 / 100_000.0,
            rss1.saturating_sub(rss0)
        );
    }

    // ---- 6. explicit release churn 100k ops ----
    {
        let mut doc = Document::new();
        let t0 = Instant::now();
        for _ in 0..100_000 {
            let id = doc.create_element("div");
            let h = doc.ensure_wrapper_handle(id).unwrap();
            assert!(doc.release_wrapper_handle(h));
            doc.arena.free(id);
        }
        let elapsed = t0.elapsed();
        let (cap, live, created) = table_stats(&doc);
        println!(
            "release_churn_100k: capacity={cap} live={live} created={created} elapsed_ms={:.2} ns_per_op={:.1}",
            elapsed.as_secs_f64() * 1000.0,
            elapsed.as_nanos() as f64 / 100_000.0
        );
    }

    // Keep NodeId import used even if scenarios change.
    let _ = NodeId(0);
}
