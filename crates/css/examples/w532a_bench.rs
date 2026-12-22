//! KYVELIX-W532A: TextMeasurementCache clear-all vs clock eviction benchmark.
//!
//! Run:
//!   CARGO_TARGET_DIR=... cargo run --release -p css --example w532a_bench

use std::alloc::{GlobalAlloc, Layout, System};
use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Instant;

use css::font::{measurement_key, FontFace, FontFaceDescriptor, FontStyle, FontWeightRange, TextMeasurement, TextMeasurementCache, TextMeasurementKey};

struct CountingAlloc;
static LIVE_BYTES: AtomicI64 = AtomicI64::new(0);

unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        LIVE_BYTES.fetch_add(layout.size() as i64, Ordering::Relaxed);
        System.alloc(layout)
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE_BYTES.fetch_sub(layout.size() as i64, Ordering::Relaxed);
        System.dealloc(ptr, layout)
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        LIVE_BYTES.fetch_add(new_size as i64 - layout.size() as i64, Ordering::Relaxed);
        System.realloc(ptr, layout, new_size)
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        LIVE_BYTES.fetch_add(layout.size() as i64, Ordering::Relaxed);
        System.alloc_zeroed(layout)
    }
}

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc;

fn live() -> i64 {
    LIVE_BYTES.load(Ordering::Relaxed)
}

/// Replica of the pre-W532A cache: bounded cap, clear-all on overflow.
struct Baseline {
    entries: HashMap<TextMeasurementKey, TextMeasurement>,
    hits: u64,
    misses: u64,
}

impl Baseline {
    fn new() -> Self {
        Self { entries: HashMap::new(), hits: 0, misses: 0 }
    }
    fn get(&mut self, key: &TextMeasurementKey) -> Option<TextMeasurement> {
        if let Some(m) = self.entries.get(key) {
            self.hits += 1;
            return Some(*m);
        }
        self.misses += 1;
        None
    }
    fn insert(&mut self, key: TextMeasurementKey, m: TextMeasurement) {
        if self.entries.len() >= TextMeasurementCache::MAX_ENTRIES && !self.entries.contains_key(&key) {
            self.entries.clear();
        }
        self.entries.insert(key, m);
    }
}

fn make_face() -> FontFace {
    FontFace {
        descriptor: FontFaceDescriptor {
            font_family: Some("Custom".to_string()),
            font_weight: FontWeightRange { low: 400, high: 400 },
            font_style: FontStyle::Normal,
            ..Default::default()
        },
        resolved_src: Some("https://fonts.example.com/custom.woff2".to_string()),
        order: 0,
    }
}

fn main() {
    let face = make_face();
    let m = TextMeasurement { width_px: 50.0, height_px: 16.0, advance_px: 50.0 };
    let cap = TextMeasurementCache::MAX_ENTRIES;

    // ---- 1. Overflow thrash: working set = cap + 1, cyclic access ----
    let ws = cap + 1;
    let ops = 200_000usize;
    let keys: Vec<TextMeasurementKey> =
        (0..ws).map(|i| measurement_key(&face, 16, &format!("thrash-{i}"))).collect();

    let mut base = Baseline::new();
    let t0 = Instant::now();
    for i in 0..ops {
        let k = &keys[i % ws];
        if base.get(k).is_none() {
            base.insert(k.clone(), m);
        }
    }
    let base_thrash = t0.elapsed();
    let base_hit = base.hits as f64 / (base.hits + base.misses) as f64;

    let mut new = TextMeasurementCache::new();
    let t0 = Instant::now();
    for i in 0..ops {
        let k = &keys[i % ws];
        if new.get(k).is_none() {
            new.insert(k.clone(), m);
        }
    }
    let new_thrash = t0.elapsed();
    let new_hit = new.hit_rate();

    println!("== overflow thrash (working set {} = cap+1, {} ops) ==", ws, ops);
    println!(
        "BEFORE clear-all: hit rate {:.2}% (hits={} misses={}), time {:.2} ms ({:.0} ns/op), len {}",
        base_hit * 100.0, base.hits, base.misses, base_thrash.as_secs_f64() * 1e3,
        base_thrash.as_secs_f64() * 1e9 / ops as f64, base.entries.len()
    );
    println!(
        "AFTER  clock:     hit rate {:.2}% (hits={} misses={}), time {:.2} ms ({:.0} ns/op), len {}",
        new_hit * 100.0, new.hits(), new.misses(), new_thrash.as_secs_f64() * 1e3,
        new_thrash.as_secs_f64() * 1e9 / ops as f64, new.len()
    );

    // ---- 2. Sequential unique inserts: 100k keys, time + retained memory ----
    let n = 100_000usize;
    let seq: Vec<TextMeasurementKey> =
        (0..n).map(|i| measurement_key(&face, 16, &format!("seq-{i}"))).collect();

    let l0 = live();
    let mut base = Baseline::new();
    let t0 = Instant::now();
    for k in &seq {
        base.insert(k.clone(), m);
    }
    let base_seq = t0.elapsed();
    let base_live = live() - l0;
    let base_len = base.entries.len();
    drop(base);

    let l0 = live();
    let mut new = TextMeasurementCache::new();
    let t0 = Instant::now();
    for k in &seq {
        new.insert(k.clone(), m);
    }
    let new_seq = t0.elapsed();
    let new_live = live() - l0;
    let new_len = new.len();

    println!("== sequential unique inserts ({} keys) ==", n);
    println!(
        "BEFORE clear-all: time {:.2} ms ({:.0} ns/op), retained live {} B, len {}",
        base_seq.as_secs_f64() * 1e3, base_seq.as_secs_f64() * 1e9 / n as f64, base_live, base_len
    );
    println!(
        "AFTER  clock:     time {:.2} ms ({:.0} ns/op), retained live {} B, len {}",
        new_seq.as_secs_f64() * 1e3, new_seq.as_secs_f64() * 1e9 / n as f64, new_live, new_len
    );

    // ---- 3. Steady-state hit latency at cap (all hits) ----
    let hit_ops = 1_000_000usize;
    let t0 = Instant::now();
    let mut acc = 0.0f32;
    for i in 0..hit_ops {
        if let Some(v) = new.get(&keys[i % cap]) {
            acc += v.width_px;
        }
    }
    let hit_t = t0.elapsed();
    println!(
        "AFTER  hit latency at cap: {:.1} ns/op (acc {:.0})",
        hit_t.as_secs_f64() * 1e9 / hit_ops as f64, acc
    );

    // ---- 4. Memory at cap (8192 entries) ----
    let l0 = live();
    let mut full = TextMeasurementCache::new();
    for i in 0..cap {
        full.insert(measurement_key(&face, 16, &format!("mem-{i}")), m);
    }
    let full_live = live() - l0;
    println!("AFTER  memory at cap ({} entries): {} B ({:.1} B/entry)", full.len(), full_live, full_live as f64 / cap as f64);
}
