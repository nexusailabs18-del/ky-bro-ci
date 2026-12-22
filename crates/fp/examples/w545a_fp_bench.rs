//! KYVELIX-W545A — fp prelude cache lookup benchmark.
//!
//! Measures the W539A P3 finding: the shared prelude cache did a linear Vec
//! scan + `remove(0)` on every hit/insert. Reports warm lookup latency for a
//! 1-entry cache and a full 32-entry cache (first/middle/last inserted
//! persona), allocations per warm lookup, cached source FNV/len identity,
//! and process RSS delta for 32 cached personas.
//!
//! Run: cargo run -p fp --example w545a_bench --release

use fp::persona::{Persona, PersonaProfile};
use fp::prelude::fingerprint_prelude_shared;
use std::alloc::{GlobalAlloc, Layout, System};
use std::hint::black_box;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;

struct Track;
static TRACK: AtomicBool = AtomicBool::new(false);
static ALLOCS: AtomicU64 = AtomicU64::new(0);
static ALLOC_BYTES: AtomicU64 = AtomicU64::new(0);

unsafe impl GlobalAlloc for Track {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        let p = System.alloc(l);
        if !p.is_null() && TRACK.load(Ordering::Relaxed) {
            ALLOCS.fetch_add(1, Ordering::Relaxed);
            ALLOC_BYTES.fetch_add(l.size() as u64, Ordering::Relaxed);
        }
        p
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        System.dealloc(p, l)
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, new: usize) -> *mut u8 {
        let q = System.realloc(p, l, new);
        if !q.is_null() && TRACK.load(Ordering::Relaxed) {
            ALLOCS.fetch_add(1, Ordering::Relaxed);
            ALLOC_BYTES.fetch_add(new as u64, Ordering::Relaxed);
        }
        q
    }
}

#[global_allocator]
static ALLOC: Track = Track;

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

fn bench(persona: &Persona, iters: usize) -> (f64, u64, u64) {
    // warm
    let _ = fingerprint_prelude_shared(persona);
    let a0 = ALLOCS.load(Ordering::Relaxed);
    let b0 = ALLOC_BYTES.load(Ordering::Relaxed);
    let t0 = Instant::now();
    for _ in 0..iters {
        let s: Arc<str> = fingerprint_prelude_shared(persona);
        black_box(&s);
    }
    let elapsed = t0.elapsed();
    let allocs = ALLOCS.load(Ordering::Relaxed) - a0;
    let bytes = ALLOC_BYTES.load(Ordering::Relaxed) - b0;
    (
        elapsed.as_nanos() as f64 / iters as f64,
        allocs / iters as u64,
        bytes / iters as u64,
    )
}

fn main() {
    // 1-entry cache warm hit (default persona), equivalent to W507A warm.
    let p0 = Persona::from_profile(PersonaProfile::Chrome131Win11, 0x545A_0001);
    let s0 = fingerprint_prelude_shared(&p0);
    println!("prelude_len={}", s0.len());
    println!("prelude_fnv={:016x}", fnv1a(s0.as_bytes()));
    let (ns1, a1, b1) = bench(&p0, 200_000);
    println!("warm_1entry_ns={:.1}", ns1);
    println!("warm_1entry_allocs={}", a1);
    println!("warm_1entry_bytes={}", b1);

    // Fill to the 32-entry cap.
    let rss0 = rss_kb();
    let mut personas: Vec<Persona> = Vec::with_capacity(32);
    personas.push(p0.clone());
    for i in 1..32u64 {
        let p = Persona::from_profile(PersonaProfile::Chrome131Linux, 0x545A_1000 + i);
        let _ = fingerprint_prelude_shared(&p);
        personas.push(p);
    }
    let rss1 = rss_kb();
    println!("rss_delta_32_kb={}", rss1 as i64 - rss0 as i64);

    // Full-cache lookups: oldest, middle, newest inserted (worst Vec scan).
    let iters = 200_000usize;
    let (ns_first, af, bf) = bench(&personas[0], iters);
    let (ns_mid, am, bm) = bench(&personas[15], iters);
    let (ns_last, al, bl) = bench(&personas[31], iters);
    println!("warm_32_first_ns={:.1} allocs={} bytes={}", ns_first, af, bf);
    println!("warm_32_mid_ns={:.1} allocs={} bytes={}", ns_mid, am, bm);
    println!("warm_32_last_ns={:.1} allocs={} bytes={}", ns_last, al, bl);
}
