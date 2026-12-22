//! KYVELIX-W544A: bounded sampled-LRU eviction vs W532A clock scan.
//!
//! Run:
//!   CARGO_TARGET_DIR=... cargo run --release -p css --example w544a_bench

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

/// Replica of W532A clock/second-chance eviction.
struct ClockEntry {
    m: TextMeasurement,
    referenced: bool,
}

struct OldClock {
    entries: HashMap<TextMeasurementKey, ClockEntry>,
    hits: u64,
    misses: u64,
}

impl OldClock {
    fn new() -> Self {
        Self { entries: HashMap::new(), hits: 0, misses: 0 }
    }
    fn evict_one(&mut self) {
        loop {
            let mut victim: Option<TextMeasurementKey> = None;
            for (k, e) in self.entries.iter_mut() {
                if e.referenced {
                    e.referenced = false;
                } else {
                    victim = Some(k.clone());
                    break;
                }
            }
            if let Some(k) = victim {
                self.entries.remove(&k);
                return;
            }
        }
    }
    fn get(&mut self, key: &TextMeasurementKey) -> Option<TextMeasurement> {
        if let Some(e) = self.entries.get_mut(key) {
            e.referenced = true;
            self.hits += 1;
            return Some(e.m);
        }
        self.misses += 1;
        None
    }
    fn insert(&mut self, key: TextMeasurementKey, m: TextMeasurement) {
        if let Some(e) = self.entries.get_mut(&key) {
            e.m = m;
            e.referenced = true;
            return;
        }
        if self.entries.len() >= TextMeasurementCache::MAX_ENTRIES {
            self.evict_one();
        }
        self.entries.insert(key, ClockEntry { m, referenced: true });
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

    // ---- 1. Worst case: every entry referenced before each overflow insert ----
    let fill: Vec<TextMeasurementKey> =
        (0..cap).map(|i| measurement_key(&face, 16, &format!("fill-{i}"))).collect();
    let rounds = 500usize;
    let extra: Vec<TextMeasurementKey> =
        (0..rounds).map(|i| measurement_key(&face, 16, &format!("extra-{i}"))).collect();

    // Touch-only baseline (same fill + get loop, no overflow insert).
    let mut base_map: HashMap<TextMeasurementKey, ClockEntry> = HashMap::new();
    for k in &fill {
        base_map.insert(k.clone(), ClockEntry { m, referenced: true });
    }
    let t0 = Instant::now();
    for i in 0..rounds {
        for k in &fill {
            if let Some(e) = base_map.get_mut(k) {
                e.referenced = true;
            }
        }
        // keep map size stable like eviction would
        let _ = base_map.remove(&extra[i % rounds]);
    }
    let touch_t = t0.elapsed();
    drop(base_map);

    let mut old = OldClock::new();
    for k in &fill {
        old.insert(k.clone(), m);
    }
    let mut old_insert = std::time::Duration::ZERO;
    let t0 = Instant::now();
    for i in 0..rounds {
        for k in &fill {
            let _ = old.get(k);
        }
        let ti = Instant::now();
        old.insert(extra[i].clone(), m);
        old_insert += ti.elapsed();
    }
    let old_t = t0.elapsed();

    let mut new = TextMeasurementCache::new();
    for k in &fill {
        new.insert(k.clone(), m);
    }
    let mut new_insert = std::time::Duration::ZERO;
    let t0 = Instant::now();
    for i in 0..rounds {
        for k in &fill {
            let _ = new.get(k);
        }
        let ti = Instant::now();
        new.insert(extra[i].clone(), m);
        new_insert += ti.elapsed();
    }
    let new_t = t0.elapsed();

    println!("== worst-case all-referenced eviction ({} rounds x {} touched) ==", rounds, cap);
    println!(
        "touch-only baseline: {:.2} ms ({:.0} ns/round)",
        touch_t.as_secs_f64() * 1e3,
        touch_t.as_secs_f64() * 1e9 / rounds as f64
    );
    println!(
        "BEFORE W532A clock:  total {:.2} ms; insert+evict {:.2} ms ({:.0} ns/evict)",
        old_t.as_secs_f64() * 1e3,
        old_insert.as_secs_f64() * 1e3,
        old_insert.as_secs_f64() * 1e9 / rounds as f64
    );
    println!(
        "AFTER  W544A piece:  total {:.2} ms; insert+evict {:.2} ms ({:.0} ns/evict), len {}",
        new_t.as_secs_f64() * 1e3,
        new_insert.as_secs_f64() * 1e3,
        new_insert.as_secs_f64() * 1e9 / rounds as f64,
        new.len()
    );
    drop(old);

    // ---- 2. Overflow thrash: working set = cap + 1, cyclic access ----
    let ws = cap + 1;
    let ops = 200_000usize;
    let keys: Vec<TextMeasurementKey> =
        (0..ws).map(|i| measurement_key(&face, 16, &format!("thrash-{i}"))).collect();

    let mut old = OldClock::new();
    let t0 = Instant::now();
    for i in 0..ops {
        let k = &keys[i % ws];
        if old.get(k).is_none() {
            old.insert(k.clone(), m);
        }
    }
    let old_thrash = t0.elapsed();
    let old_hit = old.hits as f64 / (old.hits + old.misses) as f64;

    let mut new = TextMeasurementCache::new();
    let t0 = Instant::now();
    for i in 0..ops {
        let k = &keys[i % ws];
        if new.get(k).is_none() {
            new.insert(k.clone(), m);
        }
    }
    let new_thrash = t0.elapsed();

    println!("== overflow thrash (working set {} = cap+1, {} ops) ==", ws, ops);
    println!(
        "BEFORE W532A clock:  hit rate {:.2}% (hits={} misses={}), {:.2} ms ({:.0} ns/op), len {}",
        old_hit * 100.0, old.hits, old.misses, old_thrash.as_secs_f64() * 1e3,
        old_thrash.as_secs_f64() * 1e9 / ops as f64, old.entries.len()
    );
    println!(
        "AFTER  W544A piece:  hit rate {:.2}% (hits={} misses={}), {:.2} ms ({:.0} ns/op), len {}",
        new.hit_rate() * 100.0, new.hits(), new.misses(), new_thrash.as_secs_f64() * 1e3,
        new_thrash.as_secs_f64() * 1e9 / ops as f64, new.len()
    );
    drop(old);

    // ---- 3. Sequential unique inserts: 100k keys ----
    let n = 100_000usize;
    let seq: Vec<TextMeasurementKey> =
        (0..n).map(|i| measurement_key(&face, 16, &format!("seq-{i}"))).collect();

    let l0 = live();
    let mut old = OldClock::new();
    let t0 = Instant::now();
    for k in &seq {
        old.insert(k.clone(), m);
    }
    let old_seq = t0.elapsed();
    let old_live = live() - l0;
    let old_len = old.entries.len();
    drop(old);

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
        "BEFORE W532A clock:  {:.2} ms ({:.0} ns/op), retained live {} B, len {}",
        old_seq.as_secs_f64() * 1e3, old_seq.as_secs_f64() * 1e9 / n as f64, old_live, old_len
    );
    println!(
        "AFTER  W544A piece:  {:.2} ms ({:.0} ns/op), retained live {} B, len {}",
        new_seq.as_secs_f64() * 1e3, new_seq.as_secs_f64() * 1e9 / n as f64, new_live, new_len
    );

    // ---- 4. Memory at cap + hit latency ----
    let l0 = live();
    let mut full = TextMeasurementCache::new();
    for i in 0..cap {
        full.insert(measurement_key(&face, 16, &format!("mem-{i}")), m);
    }
    let full_live = live() - l0;
    let hit_ops = 1_000_000usize;
    let t0 = Instant::now();
    let mut acc = 0.0f32;
    for i in 0..hit_ops {
        if let Some(v) = full.get(&keys[i % cap]) {
            acc += v.width_px;
        }
    }
    let hit_t = t0.elapsed();
    println!(
        "AFTER  memory at cap ({} entries): {} B ({:.1} B/entry); hit latency {:.1} ns/op (acc {:.0})",
        full.len(), full_live, full_live as f64 / cap as f64,
        hit_t.as_secs_f64() * 1e9 / hit_ops as f64, acc
    );
}
