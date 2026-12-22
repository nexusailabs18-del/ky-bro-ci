//! KYVELIX-W585A-R2: compute_document_styles repeated-call / cache / parity bench.
//!
//! Run:
//!   CARGO_TARGET_DIR=... cargo run --release -p css --example w585a_bench -- \
//!       <1mb.css> <hn.css> <1mb.html> <hn.html>

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::time::Instant;

#[repr(C)]
struct Timespec {
    tv_sec: i64,
    tv_nsec: i64,
}
extern "C" {
    fn clock_gettime(clk_id: i32, tp: *mut Timespec) -> i32;
}
fn cpu_ns() -> u64 {
    let mut ts = Timespec { tv_sec: 0, tv_nsec: 0 };
    unsafe { clock_gettime(2, &mut ts) };
    (ts.tv_sec as u64) * 1_000_000_000 + ts.tv_nsec as u64
}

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

struct StatDelta {
    hits: u64,
    misses: u64,
    builds: u64,
    scratch_reuses: u64,
    scratch_fresh: u64,
}
fn stat_delta(a: css::CascadeCacheStats, b: css::CascadeCacheStats) -> StatDelta {
    StatDelta {
        hits: b.hits - a.hits,
        misses: b.misses - a.misses,
        builds: b.builds - a.builds,
        scratch_reuses: b.scratch_reuses - a.scratch_reuses,
        scratch_fresh: b.scratch_fresh - a.scratch_fresh,
    }
}

fn best<F: FnMut()>(iters: usize, mut f: F) -> (f64, Snap) {
    let mut best = f64::INFINITY;
    let mut snap0 = Snap::default();
    for _ in 0..iters {
        let s = snap();
        let t0 = Instant::now();
        f();
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        if ms < best {
            best = ms;
            snap0 = diff(s, snap());
        }
    }
    (best, snap0)
}

fn cpu_best<F: FnMut()>(iters: usize, mut f: F) -> f64 {
    let mut best = f64::INFINITY;
    for _ in 0..iters {
        let t0 = cpu_ns();
        f();
        let ms = (cpu_ns() - t0) as f64 / 1e6;
        if ms < best {
            best = ms;
        }
    }
    best
}

/// Order-sensitive digest over every computed style (normal + overflow).
fn digest_styles(styles: &[css::ComputedStyle]) -> u128 {
    let mut lo: u64 = 0xcbf2_9ce4_8422_2325;
    let mut hi: u64 = 0x8422_2325_cbf2_9ce4;
    let mut feed = |tag: u8, b: &[u8]| {
        lo = (lo ^ (tag as u64 ^ b.len() as u64))
            .wrapping_mul(0x0000_0100_0000_01b3)
            .rotate_left(13);
        hi = (hi ^ ((tag as u64) << 32 | b.len() as u64).rotate_left(29))
            .wrapping_mul(0x9e37_79b9_7f4a_7c15)
            .rotate_left(7);
        for c in b.chunks(8) {
            let mut a = [0u8; 8];
            a[..c.len()].copy_from_slice(c);
            let v = u64::from_le_bytes(a);
            lo = (lo ^ v).wrapping_mul(0x0000_0100_0000_01b3).rotate_left(13);
            hi = (hi ^ v.rotate_left(29))
                .wrapping_mul(0x9e37_79b9_7f4a_7c15)
                .rotate_left(7);
        }
    };
    feed(0, &(styles.len() as u64).to_le_bytes());
    for s in styles {
        let mut n = 0u64;
        for (k, v) in s.iter() {
            feed(1, k.as_bytes());
            feed(2, v.as_bytes());
            n += 1;
        }
        feed(3, &n.to_le_bytes());
    }
    ((hi as u128) << 64) | lo as u128
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 5 {
        eprintln!("usage: w585a_bench <1mb.css> <hn.css> <1mb.html> <hn.html>");
        std::process::exit(2);
    }
    let fixtures: [(&str, &str, &str); 2] = [
        ("1MB", &args[1], &args[3]),
        ("HN", &args[2], &args[4]),
    ];
    for (name, css_path, html_path) in fixtures {
        let css_text = std::fs::read_to_string(css_path).expect("css");
        let html = std::fs::read_to_string(html_path).expect("html");
        let doc = dom::parse_html(&html);
        let sheet = css::StyleSheet::parse_with_order_mode(
            &css_text,
            0,
            css::StyleMode::Eager,
        )
        .0;
        let iters = if css_text.len() > 100_000 { 5 } else { 40 };
        let elems = (0..doc.arena.len())
            .filter(|&i| {
                doc.node(dom::node::NodeId::new(i as u32))
                    .is_some_and(|n| n.is_element())
            })
            .count();

        css::clear_cascade_cache();
        let st_cold0 = css::cascade_cache_stats();

        // Cold call (first compute for this sheet/content in this process).
        let s0 = snap();
        let t0 = Instant::now();
        let cold_styles = css::compute_document_styles(&doc, std::slice::from_ref(&sheet));
        let cold_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let cold_a = diff(s0, snap());
        let cold_digest = digest_styles(&cold_styles);
        drop(cold_styles);
        let st_cold = css::cascade_cache_stats();
        let d_cold = stat_delta(st_cold0, st_cold);

        // Warm repeat (same sheet reference): every call must be a cache hit.
        let st_warm0 = css::cascade_cache_stats();
        let (warm_ms, warm_a) = best(iters, || {
            let v = css::compute_document_styles(&doc, std::slice::from_ref(&sheet));
            std::hint::black_box(&v);
        });
        let warm_cpu = cpu_best(iters, || {
            let v = css::compute_document_styles(&doc, std::slice::from_ref(&sheet));
            std::hint::black_box(&v);
        });
        let st_warm = css::cascade_cache_stats();
        let d_warm = stat_delta(st_warm0, st_warm);
        let (fp_ms, fp_a) = best(iters, || {
            std::hint::black_box(css::cascade_fingerprint_of(std::slice::from_ref(&sheet)));
        });
        let warm_styles = css::compute_document_styles(&doc, std::slice::from_ref(&sheet));
        let warm_digest = digest_styles(&warm_styles);
        assert_eq!(warm_digest, cold_digest, "{name}: warm digest mismatch");
        drop(warm_styles);

        // Fresh-parsed identical sheet (what cdp document_sheets produces).
        let (fresh_ms, fresh_a) = best(iters, || {
            let (s2, _) =
                css::StyleSheet::parse_with_order_mode(&css_text, 0, css::StyleMode::Eager);
            let v = css::compute_document_styles(&doc, std::slice::from_ref(&s2));
            std::hint::black_box(&v);
        });
        let (parse_ms, _) = best(iters, || {
            let (s2, _) =
                css::StyleSheet::parse_with_order_mode(&css_text, 0, css::StyleMode::Eager);
            std::hint::black_box(&s2);
        });
        {
            let (s2, _) =
                css::StyleSheet::parse_with_order_mode(&css_text, 0, css::StyleMode::Eager);
            let st = css::compute_document_styles(&doc, std::slice::from_ref(&s2));
            assert_eq!(digest_styles(&st), cold_digest, "{name}: fresh digest mismatch");
        }

        // Lazy deferred shell must produce the exact same cascade.
        {
            let (lazy, _) =
                css::StyleSheet::parse_with_order_mode(&css_text, 0, css::StyleMode::Lazy);
            let st = css::compute_document_styles(&doc, std::slice::from_ref(&lazy));
            assert_eq!(digest_styles(&st), cold_digest, "{name}: lazy digest mismatch");
        }

        // Forced rebuild (clear cache before every call) vs warm cache hit.
        let (rebuild_ms, rebuild_a) = best(iters, || {
            css::clear_cascade_cache();
            let v = css::compute_document_styles(&doc, std::slice::from_ref(&sheet));
            std::hint::black_box(&v);
        });
        let rebuild_cpu = cpu_best(iters, || {
            css::clear_cascade_cache();
            let v = css::compute_document_styles(&doc, std::slice::from_ref(&sheet));
            std::hint::black_box(&v);
        });
        {
            let st = css::compute_document_styles(&doc, std::slice::from_ref(&sheet));
            assert_eq!(digest_styles(&st), cold_digest, "{name}: rebuild digest mismatch");
        }

        // Mutate a declaration in place -> must miss once and change output;
        // restore -> must hit the still-cached original plan with identical
        // output (invalidation is exact, not eager eviction).
        let mut mut_sheet =
            css::StyleSheet::parse_with_order_mode(&css_text, 0, css::StyleMode::Eager).0;
        let st_before_mut = css::cascade_cache_stats();
        // Push a rule that necessarily wins (author-important `color`) so the
        // mutation changes computed output as well as the fingerprint.
        let mut extra =
            css::StyleSheet::parse_with_order_mode("* { color: #123456 !important }", 0, css::StyleMode::Eager).0;
        extra.rules[0].order = mut_sheet.rules.len();
        mut_sheet.rules.push(extra.rules.remove(0));
        let mutated_styles =
            css::compute_document_styles(&doc, std::slice::from_ref(&mut_sheet));
        let st_after_mut = css::cascade_cache_stats();
        let dm = stat_delta(st_before_mut, st_after_mut);
        assert_eq!(dm.misses, 1, "{name}: mutation did not invalidate");
        assert_eq!(dm.builds, 1, "{name}: mutation did not rebuild");
        assert_ne!(
            digest_styles(&mutated_styles),
            cold_digest,
            "{name}: mutation did not change output"
        );
        mut_sheet.rules.pop();
        let restored_styles =
            css::compute_document_styles(&doc, std::slice::from_ref(&mut_sheet));
        let st_after_restore = css::cascade_cache_stats();
        let dr = stat_delta(st_after_mut, st_after_restore);
        assert_eq!(dr.hits, 1, "{name}: restore did not hit cached plan");
        assert_eq!(
            digest_styles(&restored_styles),
            cold_digest,
            "{name}: restored digest mismatch"
        );

        println!(
            "  {name} cold stats: hits={} misses={} builds={} scratch_fresh={} | warm {} calls: hits={} misses={} builds={} scratch_reuses={} scratch_fresh={}",
            d_cold.hits, d_cold.misses, d_cold.builds, d_cold.scratch_fresh,
            iters * 2,
            d_warm.hits, d_warm.misses, d_warm.builds,
            d_warm.scratch_reuses, d_warm.scratch_fresh,
        );
        println!(
            "  {name} mutation: miss={} build={} / restore hit={} | fingerprint+flatten {:.2} ms [alloc {} / {} B] | parity cold==warm==fresh==lazy==rebuild==restored digest={:032x}",
            dm.misses, dm.builds, dr.hits, fp_ms, fp_a.calls, fp_a.bytes, cold_digest
        );
        println!(
            "## {name}: {elems} elems, CSS {} B | cold {:.2} ms [alloc {} / {} B / {} re] | warm {:.2} ms cpu {:.2} [alloc {} / {} B / {} re] | rebuild {:.2} ms cpu {:.2} [alloc {} / {} B / {} re] | fresh-parse compute {:.2} ms [alloc {} / {} B / {} re] (parse {:.2} ms)",
            css_text.len(),
            cold_ms, cold_a.calls, cold_a.bytes, cold_a.reallocs,
            warm_ms, warm_cpu,
            warm_a.calls, warm_a.bytes, warm_a.reallocs,
            rebuild_ms, rebuild_cpu,
            rebuild_a.calls, rebuild_a.bytes, rebuild_a.reallocs,
            fresh_ms, fresh_a.calls, fresh_a.bytes, fresh_a.reallocs,
            parse_ms,
        );
    }
}
