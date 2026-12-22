//! KYVELIX-W535A — before/after microbenchmarks for the W533A/W528A jsrt
//! findings: O(1) LRU eviction at cap (InlineScriptCache/EvalScriptCache),
//! merged compiles counter lock, and condvar worker flag wait wakeups.
//! No repo temp files.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use jsrt::snapshot::{
    EvalScriptCache, EvalScriptKey, InlineScriptBytecode, InlineScriptCache, InlineScriptKey,
};
use jsrt::workers::{WorkerKind, WorkerOptions};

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

fn bench_inline_evict() {
    let cache = InlineScriptCache::new();
    let sources: Vec<String> = (0..128).map(|i| format!("/*fill{}*/ 1", i)).collect();
    for s in &sources {
        cache.insert(script(s, 16));
    }
    let n = 20_000usize;
    let new_scripts: Vec<Arc<InlineScriptBytecode>> = (0..n)
        .map(|i| script(&format!("/*new{}*/ 1", i), 16))
        .collect();
    let t = Instant::now();
    for s in &new_scripts {
        cache.insert(Arc::clone(s));
    }
    let new_ns = t.elapsed().as_nanos() as f64 / n as f64;

    // Old-style O(128) min_by_key eviction per insert.
    let mut old: HashMap<InlineScriptKey, u64> = HashMap::new();
    for (i, s) in sources.iter().enumerate() {
        old.insert(InlineScriptKey::of(s), i as u64);
    }
    let old_keys: Vec<InlineScriptKey> = (0..n)
        .map(|i| InlineScriptKey::of(&format!("/*old{}*/ 1", i)))
        .collect();
    let mut tick = 128u64;
    let t = Instant::now();
    for key in &old_keys {
        if old.len() >= 128 {
            if let Some((&victim, _)) = old.iter().min_by_key(|(_, &v)| v) {
                old.remove(&victim);
            }
        }
        tick += 1;
        old.insert(*key, tick);
    }
    let old_ns = t.elapsed().as_nanos() as f64 / n as f64;
    println!(
        "INLINE_EVICT_AT_CAP n={} new_ns={:.0} old_scan_ns={:.0} speedup={:.1}x",
        n,
        new_ns,
        old_ns,
        old_ns / new_ns.max(1.0)
    );
}

fn bench_eval_evict() {
    let cache = EvalScriptCache::new();
    let sources: Vec<String> = (0..16)
        .map(|i| format!("/*efill{}*/ {}", i, "x".repeat(9000)))
        .collect();
    for (i, s) in sources.iter().enumerate() {
        let key = EvalScriptCache::key(s, &format!("f{i}.js"));
        cache.insert_key(key, &format!("f{i}.js"), vec![i as u8; 64]);
    }
    let n = 20_000usize;
    let keys: Vec<(EvalScriptKey, String)> = (0..n)
        .map(|i| {
            let s = format!("/*enew{}*/ {}", i, "x".repeat(9000));
            let f = format!("n{i}.js");
            (EvalScriptCache::key(&s, &f), f)
        })
        .collect();
    let t = Instant::now();
    for (key, f) in &keys {
        cache.insert_key(*key, f, vec![0u8; 64]);
    }
    let new_ns = t.elapsed().as_nanos() as f64 / n as f64;

    // Old-style O(16) min_by_key eviction per insert (same entry allocation
    // work: Arc + filename String + 64-byte Vec).
    let mut old: HashMap<EvalScriptKey, Arc<(u64, String, Vec<u8>)>> = HashMap::new();
    for (i, s) in sources.iter().enumerate() {
        old.insert(
            EvalScriptCache::key(s, &format!("f{i}.js")),
            Arc::new((i as u64, format!("f{i}.js"), vec![i as u8; 64])),
        );
    }
    let mut tick = 16u64;
    let t = Instant::now();
    for (key, f) in &keys {
        old.remove(key);
        if old.len() >= 16 {
            if let Some((&victim, _)) = old.iter().min_by_key(|(_, e)| e.0) {
                old.remove(&victim);
            }
        }
        tick += 1;
        old.insert(*key, Arc::new((tick, f.clone(), vec![0u8; 64])));
    }
    let old_ns = t.elapsed().as_nanos() as f64 / n as f64;
    println!(
        "EVAL_EVICT_AT_CAP n={} new_ns={:.0} old_scan_ns={:.0} speedup={:.1}x",
        n,
        new_ns,
        old_ns,
        old_ns / new_ns.max(1.0)
    );
}

fn bench_worker_wait() {
    let opts = WorkerOptions {
        kind: WorkerKind::Service,
        script_source: Some("self.addEventListener('fetch', function(e) {});".to_string()),
        ..WorkerOptions::default()
    };
    let (handle, _rt) = jsrt::spawn_worker("data:text/javascript,", Some(opts)).expect("spawn");
    // Let the worker finish install/activate and reach its idle loop.
    std::thread::sleep(Duration::from_millis(100));
    let before = worker_thread_stats();
    let t = Instant::now();
    let resp = handle
        .dispatch_fetch_event(
            serde_json::json!({"url": "https://example.com/", "method": "GET"}),
            Duration::from_secs(3),
        )
        .expect("fetch event answered");
    let elapsed = t.elapsed();
    let after = worker_thread_stats();
    handle.terminate();
    let _ = handle.wait_terminated(Duration::from_secs(5));
    let responded = resp["responded"].as_bool().unwrap_or(true);
    if let (Some(b), Some(a)) = (before, after) {
        let vol = a.1.saturating_sub(b.1);
        let nonvol = a.2.saturating_sub(b.2);
        println!(
            "WORKER_FLAG_WAIT elapsed_ms={:.0} responded={} vol_switches={} nonvol_switches={}",
            elapsed.as_secs_f64() * 1000.0,
            responded,
            vol,
            nonvol
        );
    } else {
        println!("WORKER_FLAG_WAIT stats unavailable");
    }

    // Old-style 1→8 ms backoff sleep loop for the same 1 s wait (proxy for
    // the pre-W535A worker wakeups).
    let deadline = Instant::now() + Duration::from_secs(1);
    let mut backoff = Duration::from_millis(1);
    let mut sleeps = 0u64;
    while Instant::now() < deadline {
        std::thread::sleep(backoff);
        backoff = (backoff * 2).min(Duration::from_millis(8));
        sleeps += 1;
    }
    println!("OLD_BACKOFF_1S sleeps={}", sleeps);
}

fn main() {
    bench_inline_evict();
    bench_eval_evict();
    bench_worker_wait();
}
