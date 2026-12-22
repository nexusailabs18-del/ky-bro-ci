//! KYVELIX-W565A bench: thread_id_map growth across thread churn (old vs
//! fixed mechanism) + actual jsrt Runtime/Context churn plateau.
//!
//! Run: cargo run -p jsrt --example w565a_bench --release

use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock};

fn rss_kb() -> u64 {
    let s = std::fs::read_to_string("/proc/self/statm").expect("statm");
    let pages: u64 = s.split_whitespace().nth(1).unwrap().parse().unwrap();
    pages * 4
}

// Old mechanism (W563A finding): token inserted on first thread touch, never
// removed -> one HashMap entry per thread ever created.
static OLD_NEXT: AtomicU32 = AtomicU32::new(1);
fn old_map() -> &'static Mutex<HashMap<u32, std::thread::ThreadId>> {
    static M: OnceLock<Mutex<HashMap<u32, std::thread::ThreadId>>> = OnceLock::new();
    M.get_or_init(|| Mutex::new(HashMap::new()))
}
thread_local! {
    static OLD_TOKEN: u32 = {
        let t = OLD_NEXT.fetch_add(1, Ordering::Relaxed);
        old_map().lock().unwrap().insert(t, std::thread::current().id());
        t
    };
}

fn run_old(threads: usize) -> usize {
    for _ in 0..threads {
        std::thread::spawn(|| {
            OLD_TOKEN.with(|t| *t);
        })
        .join()
        .unwrap();
    }
    old_map().lock().unwrap().len()
}

fn run_new(threads: usize) -> (usize, f64) {
    let t0 = std::time::Instant::now();
    for _ in 0..threads {
        std::thread::spawn(|| {
            let rt = jsrt::Runtime::new().expect("runtime");
            let mut ctx = rt.new_context().expect("context");
            assert!(ctx.eval("1 + 1", "w565a.js").result.is_ok());
            drop(ctx);
            drop(rt);
        })
        .join()
        .unwrap();
    }
    (
        jsrt::thread_token_map_entries(),
        t0.elapsed().as_secs_f64() * 1000.0,
    )
}

fn main() {
    // Warm the main thread token.
    let _ = jsrt::thread_token_map_entries();
    let base = jsrt::thread_token_map_entries();
    println!("NEW_BASE entries={} rss_kb={}", base, rss_kb());

    // Old-style emulation: pure TLS insert, no removal.
    let rss0 = rss_kb();
    let l1 = run_old(500);
    let rss1 = rss_kb();
    let l2 = run_old(1000);
    let rss2 = rss_kb();
    println!(
        "OLD_EMUL after_500 entries={} rss_delta_kb={} after_1000_total entries={} rss_delta_kb={}",
        l1,
        rss1 as i64 - rss0 as i64,
        l2,
        rss2 as i64 - rss0 as i64
    );

    // Fixed jsrt: threads create/eval/drop Runtime+Context (2 rounds of 250).
    let (e1, ms1) = run_new(250);
    let rss_a = rss_kb();
    let (e2, ms2) = run_new(250);
    let rss_b = rss_kb();
    println!(
        "NEW after_250 entries={} rss_kb={} ms={:.1} | after_500 entries={} rss_kb={} ms={:.1} | entries_delta={} rss_delta_kb={}",
        e1,
        rss_a,
        ms1,
        e2,
        rss_b,
        ms2,
        e2 as i64 - e1 as i64,
        rss_b as i64 - rss_a as i64
    );
    assert_eq!(e1, base);
    assert_eq!(e2, base);
}
