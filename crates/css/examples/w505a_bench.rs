//! KYVELIX-W505A: prop_intern lookup / memory benchmark (before vs after).
//!
//! Run:
//!   CARGO_TARGET_DIR=... cargo run --release -p css --example w505a_bench

use std::alloc::{GlobalAlloc, Layout, System};
use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Instant;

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

/// Replica of the pre-W505A interner: `Box::leak` per name + `u16` slot,
/// behind the same `RwLock` the old global interner used.
struct Baseline {
    map: parking_lot::RwLock<HashMap<&'static str, u16>>,
    names: Vec<&'static str>,
}

impl Baseline {
    fn new() -> Self {
        Self { map: parking_lot::RwLock::new(HashMap::new()), names: Vec::new() }
    }
    fn slot_of(&mut self, name: &str) -> u16 {
        if let Some(&s) = self.map.read().get(name) {
            return s;
        }
        let mut g = self.map.write();
        if let Some(&s) = g.get(name) {
            return s;
        }
        let slot = 86u16.wrapping_add(self.names.len() as u16);
        let leaked: &'static str = Box::leak(name.to_string().into_boxed_str());
        g.insert(leaked, slot);
        self.names.push(leaked);
        slot
    }
}

fn main() {
    // ---- lookup ns (warm) ----
    let author = "--w505a-bench-author";
    let new_author_slot = css::prop_intern::slot_of(author).expect("author slot");
    let mut base = Baseline::new();
    let base_author_slot = base.slot_of(author);

    let n = 1_000_000u64;
    // Standard-only (phf fast path, lock-free) — unchanged by W505A.
    let t0 = Instant::now();
    let mut acc = 0u64;
    for i in 0..n {
        let s = match i % 3 {
            0 => css::prop_intern::slot_of("color"),
            1 => css::prop_intern::slot_of("display"),
            _ => css::prop_intern::slot_of("animation"),
        };
        acc = acc.wrapping_add(s.unwrap() as u64);
    }
    let std_ns = t0.elapsed().as_nanos() as f64 / n as f64;
    std::hint::black_box(acc);

    // Author-only (RwLock read + HashMap): old u16 vs new u32.
    let t0 = Instant::now();
    let mut acc = 0u64;
    for _ in 0..n {
        acc = acc.wrapping_add(css::prop_intern::slot_of(author).unwrap() as u64);
    }
    let new_author_ns = t0.elapsed().as_nanos() as f64 / n as f64;
    std::hint::black_box(acc);

    // Mirror the old slot_of: phf miss first, then RwLock + HashMap<u16>.
    static STD: phf::Map<&'static str, u16> = phf::phf_map! {
        "color" => 0, "display" => 53, "animation" => 85,
    };
    let t0 = Instant::now();
    let mut acc = 0u64;
    for _ in 0..n {
        let s = if let Some(&s) = STD.get(author) { s } else { base.slot_of(author) };
        acc = acc.wrapping_add(s as u64);
    }
    let base_author_ns = t0.elapsed().as_nanos() as f64 / n as f64;
    std::hint::black_box(acc);
    println!(
        "lookup ns/op (1M): standard phf {:.2}; author baseline {:.2} -> new {:.2} (author slots {} -> {})",
        std_ns, base_author_ns, new_author_ns, base_author_slot, new_author_slot
    );

    // ---- memory for 100k unique names ----
    let total = 100_000usize;
    let names: Vec<String> = (0..total).map(|i| format!("--w505a-bench-{i}")).collect();

    let b0 = live();
    let mut base = Baseline::new();
    let mut base_wrapped = 0usize;
    for name in &names {
        let s = base.slot_of(name);
        if s < 86 {
            base_wrapped += 1;
        }
    }
    let base_bytes = live() - b0;
    let base_collision = base.slot_of("--w505a-bench-65450");
    println!(
        "baseline 100k unique: live +{} B ({} names, {} wrapped onto standard slots; name#65450 slot={} == color slot 0: {})",
        base_bytes,
        base.names.len(),
        base_wrapped,
        base_collision,
        base_collision == 0
    );
    drop(base);

    let n0 = live();
    let mut some = 0usize;
    let mut none = 0usize;
    let mut max_slot = 0u32;
    for name in &names {
        match css::prop_intern::slot_of(name) {
            Some(s) => {
                some += 1;
                max_slot = max_slot.max(s);
            }
            None => none += 1,
        }
    }
    let new_bytes = live() - n0;
    println!(
        "new 100k unique: live +{} B (interned {}, overflow None {}, slot_count {}, max slot {}, cap {})",
        new_bytes,
        some,
        none,
        css::prop_intern::slot_count(),
        max_slot,
        css::prop_intern::MAX_INTERNED
    );
    // Standard slots intact after overflow.
    println!(
        "post-overflow standard slots: color={:?} display={:?} animation={:?}; overflow repeat={:?}",
        css::prop_intern::slot_of("color"),
        css::prop_intern::slot_of("display"),
        css::prop_intern::slot_of("animation"),
        css::prop_intern::slot_of("--w505a-bench-99999")
    );
}
