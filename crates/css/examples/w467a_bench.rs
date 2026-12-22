//! KYVELIX-W467A: visibility scan perf (media/import-aware).
//!
//! Run:
//!   CARGO_TARGET_DIR=... cargo run --release -p css --example w467a_bench -- \
//!       <1mb.css> [hn.css]

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::time::Instant;

struct CountingAlloc;
static ALLOC_CALLS: AtomicU64 = AtomicU64::new(0);
static ALLOC_BYTES: AtomicU64 = AtomicU64::new(0);
static REALLOC_CALLS: AtomicU64 = AtomicU64::new(0);
static LIVE_BYTES: AtomicI64 = AtomicI64::new(0);

unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOC_CALLS.fetch_add(1, Ordering::Relaxed);
        ALLOC_BYTES.fetch_add(layout.size() as u64, Ordering::Relaxed);
        LIVE_BYTES.fetch_add(layout.size() as i64, Ordering::Relaxed);
        System.alloc(layout)
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE_BYTES.fetch_sub(layout.size() as i64, Ordering::Relaxed);
        System.dealloc(ptr, layout)
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        REALLOC_CALLS.fetch_add(1, Ordering::Relaxed);
        ALLOC_BYTES.fetch_add(new_size.saturating_sub(layout.size()) as u64, Ordering::Relaxed);
        LIVE_BYTES.fetch_add(new_size as i64 - layout.size() as i64, Ordering::Relaxed);
        System.realloc(ptr, layout, new_size)
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        ALLOC_CALLS.fetch_add(1, Ordering::Relaxed);
        ALLOC_BYTES.fetch_add(layout.size() as u64, Ordering::Relaxed);
        LIVE_BYTES.fetch_add(layout.size() as i64, Ordering::Relaxed);
        System.alloc_zeroed(layout)
    }
}

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc;

#[derive(Clone, Copy, Default)]
struct Snap {
    calls: u64,
    bytes: u64,
    reallocs: u64,
    live: i64,
}
fn snap() -> Snap {
    Snap {
        calls: ALLOC_CALLS.load(Ordering::Relaxed),
        bytes: ALLOC_BYTES.load(Ordering::Relaxed),
        reallocs: REALLOC_CALLS.load(Ordering::Relaxed),
        live: LIVE_BYTES.load(Ordering::Relaxed),
    }
}
fn diff(a: Snap, b: Snap) -> Snap {
    Snap {
        calls: b.calls.saturating_sub(a.calls),
        bytes: b.bytes.saturating_sub(a.bytes),
        reallocs: b.reallocs.saturating_sub(a.reallocs),
        live: b.live - a.live,
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 2 {
        eprintln!("usage: w467a_bench <1mb.css> [hn.css]");
        std::process::exit(2);
    }
    for path in &args[1..] {
        let name = std::path::Path::new(path)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(path);
        let input = std::fs::read_to_string(path).expect("read css");
        let iters = if input.len() > 100_000 { 7 } else { 50 };
        let opts = css::scrape::VisScanOptions::default();
        let mut best = f64::MAX;
        let mut first = Snap::default();
        let mut rules = 0usize;
        let mut imports = 0usize;
        let mut nested = false;
        for i in 0..iters {
            let s0 = snap();
            let t0 = Instant::now();
            let res = css::scrape::scan_visibility_rules_with(&input, &opts);
            let dt = t0.elapsed().as_secs_f64() * 1000.0;
            let s1 = snap();
            if i == 0 {
                first = diff(s0, s1);
                rules = res.rules.len();
                imports = res.imports.len();
                nested = res.nested_unresolved;
            }
            if dt < best {
                best = dt;
            }
        }
        println!(
            "## {name} ({} B): scan_with default {:.3} ms (best of {}), {} rules, {} imports, nested_unresolved={}; alloc {} calls / {} B / {} reallocs",
            input.len(),
            best,
            iters,
            rules,
            imports,
            nested,
            first.calls,
            first.bytes,
            first.reallocs
        );
        // Legacy API (same default options) for comparison.
        let mut best_old = f64::MAX;
        for _ in 0..iters {
            let t0 = Instant::now();
            let r = css::scrape::scan_visibility_rules(&input);
            let dt = t0.elapsed().as_secs_f64() * 1000.0;
            std::hint::black_box(r.len());
            if dt < best_old {
                best_old = dt;
            }
        }
        println!("   scan_visibility_rules (compat): {:.3} ms", best_old);
    }
}
