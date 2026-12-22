//! KYVELIX-W524A — before/after microbenchmarks for the W518A/W523A jsrt
//! findings: worker idle CPU/wakeups and InlineScriptCache cap/insert cost.
//! No repo temp files.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use jsrt::snapshot::{InlineScriptBytecode, InlineScriptCache, InlineScriptKey};
use jsrt::workers::WorkerOptions;
use jsrt::Runtime;

fn script(source: &str, len: usize) -> Arc<InlineScriptBytecode> {
    Arc::new(InlineScriptBytecode {
        key: InlineScriptKey::of(source),
        bytes: vec![0u8; len],
        filename: "inline.js".to_string(),
    })
}

/// Read (utime+stime ticks, voluntary_ctxt_switches, nonvoluntary) for the
/// worker thread named `kyvelix-worker-*` from /proc/self/task.
fn worker_thread_stats() -> Option<(u64, u64, u64)> {
    let tasks = std::fs::read_dir("/proc/self/task").ok()?;
    for entry in tasks.flatten() {
        let path = entry.path();
        let comm = std::fs::read_to_string(path.join("comm")).unwrap_or_default();
        if !comm.trim().starts_with("kyvelix-worker") {
            continue;
        }
        let stat = std::fs::read_to_string(path.join("stat")).ok()?;
        // Fields after the last ')': state is field 3; utime=14, stime=15.
        let rest = stat.rsplit_once(')')?.1;
        let fields: Vec<&str> = rest.split_whitespace().collect();
        let utime: u64 = fields.get(11)?.parse().ok()?;
        let stime: u64 = fields.get(12)?.parse().ok()?;
        let status = std::fs::read_to_string(path.join("status")).ok()?;
        let mut vol = 0u64;
        let mut nonvol = 0u64;
        for line in status.lines() {
            if let Some(v) = line.strip_prefix("voluntary_ctxt_switches:") {
                vol = v.trim().parse().unwrap_or(0);
            } else if let Some(v) = line.strip_prefix("nonvoluntary_ctxt_switches:") {
                nonvol = v.trim().parse().unwrap_or(0);
            }
        }
        return Some((utime + stime, vol, nonvol));
    }
    None
}

fn bench_worker_idle() {
    let opts = WorkerOptions {
        script_source: Some(
            "self.onmessage = function(e) { self.postMessage({echo: e.data}); };".to_string(),
        ),
        ..WorkerOptions::default()
    };
    let (handle, _rt) = jsrt::spawn_worker("data:text/javascript,", Some(opts)).expect("spawn");
    // Warm up: wait until the worker is in its idle loop.
    handle.post(serde_json::json!({"warm": 1}));
    let _ = handle.wait(Some(Duration::from_secs(5))).expect("warm echo");
    std::thread::sleep(Duration::from_millis(50));
    let before = worker_thread_stats();
    let t = Instant::now();
    std::thread::sleep(Duration::from_millis(500));
    let elapsed = t.elapsed();
    let after = worker_thread_stats();
    handle.terminate();
    let _ = handle.wait_terminated(Duration::from_secs(5));
    if let (Some(b), Some(a)) = (before, after) {
        let ticks = a.0.saturating_sub(b.0);
        // Linux USER_HZ is 100 on this target.
        let cpu_ms = ticks as f64 * 10.0;
        let vol = a.1.saturating_sub(b.1);
        let nonvol = a.2.saturating_sub(b.2);
        println!(
            "WORKER_IDLE elapsed_ms={:.0} cpu_ms={:.1} cpu_pct={:.2} vol_switches={} nonvol_switches={} wakeups_per_s={:.0}",
            elapsed.as_secs_f64() * 1000.0,
            cpu_ms,
            cpu_ms / (elapsed.as_secs_f64() * 1000.0) * 100.0,
            vol,
            nonvol,
            vol as f64 / elapsed.as_secs_f64()
        );
    } else {
        println!("WORKER_IDLE stats unavailable");
    }
}

fn bench_inline_cache() {
    // New bounded LRU cache: 200 distinct 16 KiB blobs (3.2 MiB raw).
    let cache = InlineScriptCache::new();
    let sources: Vec<String> = (0..200).map(|i| format!("/*{}*/ 1", i)).collect();
    let t = Instant::now();
    for s in &sources {
        cache.insert(script(s, 16 * 1024));
    }
    let new_insert_ns = t.elapsed().as_nanos() as f64 / sources.len() as f64;
    let st = cache.stats();
    let kept_first = cache.lookup(&sources[0]).is_some();
    let kept_mid = cache.lookup(&sources[100]).is_some();
    let kept_last = cache.lookup(&sources[199]).is_some();

    // Old-style unbounded cache with O(N) stats refresh per insert (the
    // pre-W524A implementation): same 200 inserts.
    let mut old: HashMap<InlineScriptKey, Arc<InlineScriptBytecode>> = HashMap::new();
    let mut old_entries = 0usize;
    let mut old_bytes = 0usize;
    let t = Instant::now();
    for s in &sources {
        let sc = script(s, 16 * 1024);
        old.insert(sc.key(), sc);
        // refresh_stats(): full scan of the map on every insert.
        old_entries = old.len();
        old_bytes = old.values().map(|p| p.bytecode_len()).sum::<usize>();
    }
    let old_insert_ns = t.elapsed().as_nanos() as f64 / sources.len() as f64;
    let old_bytes_total = old.values().map(|p| p.bytecode_len()).sum::<usize>();
    println!(
        "INLINE_CACHE new_entries={} new_bytes={} new_insert_ns={:.0} kept_first={} kept_mid={} kept_last={} | old_entries={} old_bytes={} old_insert_ns={:.0}",
        st.entries, st.bytes, new_insert_ns, kept_first, kept_mid, kept_last,
        old_entries, old_bytes_total, old_insert_ns
    );
    let _ = old_bytes;
}

fn bench_eval_hit() {
    let rt = Runtime::new().expect("runtime");
    let mut ctx = rt.new_context().expect("ctx");
    let code = "globalThis.__w524b = (globalThis.__w524b || 0) + 1;";
    for _ in 0..3 {
        ctx.eval_value_cached(code, "inline.js").expect("warm");
    }
    let n = 2000usize;
    let t = Instant::now();
    for _ in 0..n {
        ctx.eval_value_cached(code, "inline.js").expect("hit");
    }
    let ns = t.elapsed().as_nanos() as f64 / n as f64;
    let st = rt.inline_script_cache_stats();
    println!(
        "EVAL_INLINE_HIT ns={:.0} entries={} bytes={} hits={}",
        ns, st.entries, st.bytes, st.hits
    );
}

fn main() {
    bench_worker_idle();
    bench_inline_cache();
    bench_eval_hit();
}
