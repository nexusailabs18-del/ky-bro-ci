//! KYVELIX-W507A — fp prelude generation/cache benchmark (fp-owned).
//!
//! Measures `fingerprint_prelude` and registry `persona_prelude` first/warm
//! latency, allocation count/bytes, global-registry mutex hold proxy, and
//! generated-source identity (FNV-1a 64) so before/after runs can be compared.
//!
//! Run: cargo run -p fp --example w507a_bench --release

use fp::persona::{Persona, PersonaProfile};
use fp::prelude::fingerprint_prelude;
use std::alloc::{GlobalAlloc, Layout, System};
use std::hint::black_box;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Instant;

struct Counting;
static ALLOCS: AtomicUsize = AtomicUsize::new(0);
static BYTES: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        ALLOCS.fetch_add(1, Ordering::Relaxed);
        BYTES.fetch_add(l.size(), Ordering::Relaxed);
        System.alloc(l)
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        System.dealloc(p, l)
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, new: usize) -> *mut u8 {
        ALLOCS.fetch_add(1, Ordering::Relaxed);
        BYTES.fetch_add(new, Ordering::Relaxed);
        System.realloc(p, l, new)
    }
}

#[global_allocator]
static ALLOC: Counting = Counting;

fn fnv1a(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

fn rss_kb() -> u64 {
    let s = std::fs::read_to_string("/proc/self/statm").unwrap_or_default();
    let pages: u64 = s
        .split_whitespace()
        .nth(1)
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    pages * 4
}

fn measure<F: FnMut() -> usize>(mut f: F) -> (f64, usize, usize, usize) {
    let a0 = ALLOCS.load(Ordering::Relaxed);
    let b0 = BYTES.load(Ordering::Relaxed);
    let t = Instant::now();
    let n = f();
    let ms = t.elapsed().as_secs_f64() * 1000.0;
    (
        ms,
        ALLOCS.load(Ordering::Relaxed) - a0,
        BYTES.load(Ordering::Relaxed) - b0,
        n,
    )
}

fn main() {
    let persona = Persona::from_profile(PersonaProfile::Chrome131Win11, 0xDEAD_BEEF_1234_5678);
    let id = persona.id.clone();
    let rss0 = rss_kb();

    // 1. Direct fingerprint_prelude: first (cold) + warm.
    let (cold_ms, cold_a, cold_b, cold_len) =
        measure(|| black_box(fingerprint_prelude(&persona)).len());
    let hash = fnv1a(fingerprint_prelude(&persona).as_bytes());
    let mut warm_ms = 0.0;
    let mut warm_a = 0usize;
    let mut warm_b = 0usize;
    let n = 20;
    for _ in 0..n {
        let (ms, a, b, _) = measure(|| black_box(fingerprint_prelude(&persona)).len());
        warm_ms += ms;
        warm_a += a;
        warm_b += b;
    }
    println!(
        "direct first_ms={:.3} first_allocs={} first_bytes={} len={} fnv={:016x}",
        cold_ms, cold_a, cold_b, cold_len, hash
    );
    println!(
        "direct warm_ms={:.3} warm_allocs={} warm_bytes={} (avg over {})",
        warm_ms / n as f64,
        warm_a / n,
        warm_b / n,
        n
    );

    // 2. Registry path (global mutex): register + activate, then persona_prelude.
    fp::register_persona(persona.clone());
    fp::set_active_persona(&id);
    let (reg_cold_ms, reg_cold_a, reg_cold_b, reg_cold_len) =
        measure(|| black_box(fp::persona_prelude(&id)).map(|v| v.len()).unwrap_or(0));
    let mut reg_warm_ms = 0.0;
    let mut reg_warm_a = 0usize;
    let mut reg_warm_b = 0usize;
    for _ in 0..n {
        let (ms, a, b, _) = measure(|| {
            black_box(fp::persona_prelude(&id))
                .map(|v| v.len())
                .unwrap_or(0)
        });
        reg_warm_ms += ms;
        reg_warm_a += a;
        reg_warm_b += b;
    }
    println!(
        "registry first_ms={:.3} first_allocs={} first_bytes={} len={}",
        reg_cold_ms, reg_cold_a, reg_cold_b, reg_cold_len
    );
    println!(
        "registry warm_ms={:.3} warm_allocs={} warm_bytes={} (avg over {})",
        reg_warm_ms / n as f64,
        reg_warm_a / n,
        reg_warm_b / n,
        n
    );

    // 3. Mutex hold proxy: contender thread measures max wait to lock the
    // global registry while main thread runs persona_prelude calls.
    let stop = Arc::new(AtomicBool::new(false));
    let stop2 = Arc::clone(&stop);
    let contender = std::thread::spawn(move || {
        let mut max_wait = 0.0f64;
        let mut waits = 0usize;
        while !stop2.load(Ordering::Relaxed) {
            let t = Instant::now();
            let g = fp::global_registry().lock().unwrap_or_else(|e| e.into_inner());
            let w = t.elapsed().as_secs_f64() * 1000.0;
            if w > max_wait {
                max_wait = w;
            }
            waits += 1;
            drop(g);
            std::thread::yield_now();
        }
        (max_wait, waits)
    });
    std::thread::sleep(std::time::Duration::from_millis(2));
    let t = Instant::now();
    for _ in 0..20 {
        black_box(fp::persona_prelude(&id));
    }
    let main_ms = t.elapsed().as_secs_f64() * 1000.0;
    stop.store(true, Ordering::Relaxed);
    let (max_wait, waits) = contender.join().unwrap();
    println!(
        "mutex main_20_calls_ms={:.3} contender_max_wait_ms={:.3} contender_waits={}",
        main_ms, max_wait, waits
    );

    // 4. Memory: RSS delta after one cached persona.
    let rss1 = rss_kb();
    println!("rss_kb before={} after={} delta={}", rss0, rss1, rss1 as i64 - rss0 as i64);
}
