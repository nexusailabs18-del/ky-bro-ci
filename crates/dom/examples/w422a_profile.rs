//! KYVELIX-W422A — native extraction fast-path benchmark (release):
//! parse vs parse+extract end-to-end ms/alloc/retained bytes, and 1000-iteration
//! throughput on HN + 1MB fixtures.
//!
//! Run:
//!   CARGO_TARGET_DIR=... cargo run --release -p dom --example w422a_profile

use dom::{
    parse_and_extract, parse_html, ExtractionOptions, NativeExtractOptions,
};
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::time::Instant;

struct CountingAlloc;
static ENABLED: AtomicBool = AtomicBool::new(false);
static A_CALLS: AtomicU64 = AtomicU64::new(0);
static A_BYTES: AtomicU64 = AtomicU64::new(0);
static R_CALLS: AtomicU64 = AtomicU64::new(0);
static LIVE_BYTES: AtomicI64 = AtomicI64::new(0);

unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let p = unsafe { System.alloc(layout) };
        if ENABLED.load(Ordering::Relaxed) && !p.is_null() {
            A_CALLS.fetch_add(1, Ordering::Relaxed);
            A_BYTES.fetch_add(layout.size() as u64, Ordering::Relaxed);
            LIVE_BYTES.fetch_add(layout.size() as i64, Ordering::Relaxed);
        }
        p
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let p = unsafe { System.alloc_zeroed(layout) };
        if ENABLED.load(Ordering::Relaxed) && !p.is_null() {
            A_CALLS.fetch_add(1, Ordering::Relaxed);
            A_BYTES.fetch_add(layout.size() as u64, Ordering::Relaxed);
            LIVE_BYTES.fetch_add(layout.size() as i64, Ordering::Relaxed);
        }
        p
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        if ENABLED.load(Ordering::Relaxed) {
            LIVE_BYTES.fetch_sub(layout.size() as i64, Ordering::Relaxed);
        }
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let p = unsafe { System.realloc(ptr, layout, new_size) };
        if ENABLED.load(Ordering::Relaxed) && !p.is_null() {
            R_CALLS.fetch_add(1, Ordering::Relaxed);
            LIVE_BYTES.fetch_add(new_size as i64 - layout.size() as i64, Ordering::Relaxed);
        }
        p
    }
}

#[global_allocator]
static ALLOC: CountingAlloc = CountingAlloc;

fn load(path: &str, fallback: impl Fn() -> String) -> (String, String) {
    match std::fs::read_to_string(path) {
        Ok(s) => (s, path.to_string()),
        Err(_) => (fallback(), "synthetic".to_string()),
    }
}

fn synthetic_1mb() -> String {
    let row = "<div class=\"item row\" data-k=\"v\"><span class=\"t\">text &amp; more</span><a href=\"/p\">link</a></div>\n";
    let mut s = String::with_capacity(1_100_000);
    s.push_str("<!doctype html><html><head><title>synthetic</title></head><body>");
    while s.len() < 1_030_000 {
        s.push_str(row);
    }
    s.push_str("</body></html>");
    s
}


#[repr(C)]
struct Timespec {
    tv_sec: i64,
    tv_nsec: i64,
}
extern "C" {
    fn clock_gettime(clk_id: i32, tp: *mut Timespec) -> i32;
}
/// CLOCK_THREAD_CPUTIME_ID = 3 (Linux): excludes host preemption so the
/// benchmark is comparable while concurrent waves build.
fn cpu_ns() -> u64 {
    let mut ts = Timespec { tv_sec: 0, tv_nsec: 0 };
    unsafe {
        clock_gettime(3, &mut ts);
    }
    (ts.tv_sec as u64) * 1_000_000_000 + (ts.tv_nsec as u64)
}

fn med_cpu_us<F: FnMut()>(runs: usize, mut f: F) -> f64 {
    let (med, _min) = med_min_cpu_us(runs, &mut f);
    med
}

fn med_min_cpu_us<F: FnMut()>(runs: usize, mut f: F) -> (f64, f64) {
    let mut v = Vec::with_capacity(runs);
    for _ in 0..runs {
        let t = cpu_ns();
        f();
        v.push((cpu_ns() - t) as f64 / 1000.0);
    }
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    (v[v.len() / 2], v[0])
}

struct Counts {
    calls: u64,
    bytes: u64,
    reallocs: u64,
    retained: i64,
}

fn begin() {
    A_CALLS.store(0, Ordering::Relaxed);
    A_BYTES.store(0, Ordering::Relaxed);
    R_CALLS.store(0, Ordering::Relaxed);
    LIVE_BYTES.store(0, Ordering::Relaxed);
    ENABLED.store(true, Ordering::Relaxed);
}

fn end() -> Counts {
    ENABLED.store(false, Ordering::Relaxed);
    Counts {
        calls: A_CALLS.load(Ordering::Relaxed),
        bytes: A_BYTES.load(Ordering::Relaxed),
        reallocs: R_CALLS.load(Ordering::Relaxed),
        retained: LIVE_BYTES.load(Ordering::Relaxed),
    }
}

fn main() {
    let (hn, hn_src) = load("/tmp/opencode/w400a-hn.html", || {
        "<!doctype html><html><head><title>HN</title></head><body><a href=\"/x\">x</a></body></html>".to_string()
    });
    let (big, big_src) = load("/tmp/opencode/w400a-1mb.html", synthetic_1mb);

    for (name, html, src) in [("HN", &hn, &hn_src), ("1MB", &big, &big_src)] {
        println!("\n=== {name} src={src} bytes={}", html.len());

        // --- parse only (W421A baseline comparison) ---
        let (parse_us, parse_min_us) = med_min_cpu_us(25, || {
            std::hint::black_box(parse_html(html));
        });
        begin();
        let doc = parse_html(html);
        let pc = end();
        let doc_live = pc.retained;
        println!(
            "parse_only med_us={parse_us:.1} min_us={parse_min_us:.1} alloc_calls={} alloc_bytes={} reallocs={} retained_bytes={} live_nodes={}",
            pc.calls, pc.bytes, pc.reallocs, pc.retained, doc.arena.live_count()
        );
        // existing W421A snapshot (parse + snapshot end-to-end)
        let body = doc.body().unwrap();
        let snap_us = med_cpu_us(7, || {
            std::hint::black_box(doc.extraction_snapshot(body));
        });
        begin();
        let snap = doc.extraction_snapshot(body);
        let sc = end();
        println!(
            "snapshot_only med_us={snap_us:.1} alloc_calls={} retained_bytes={} attrs={} links={} text_bytes={}",
            sc.calls, sc.retained, snap.attrs.len(), snap.links.len(), snap.text.len()
        );

        // --- W422A fast path: parse + extract in one call ---
        let opts = NativeExtractOptions::default();
        let (fast_us, fast_min_us) = med_min_cpu_us(25, || {
            std::hint::black_box(parse_and_extract(html, &opts).unwrap());
        });
        begin();
        let res = parse_and_extract(html, &opts).unwrap();
        let fc = end();
        let fast_live = fc.retained;
        println!(
            "fastpath_default med_us={fast_us:.1} min_us={fast_min_us:.1} alloc_calls={} alloc_bytes={} reallocs={} retained_bytes={} doc_retained={} extraction_retained={} title={:?} text_bytes={} attrs={} links={} nodes={} hidden_skipped={} scripts={} stylesheets={}",
            fc.calls, fc.bytes, fc.reallocs, fc.retained, doc_live, fast_live - doc_live,
            res.extraction.title, res.extraction.text.len(), res.extraction.attrs.len(),
            res.extraction.links.len(), res.extraction.nodes.len(),
            res.extraction.hidden_nodes_skipped, res.extraction.has_scripts,
            res.extraction.has_stylesheets
        );
        drop(res);

        // parse + snapshot (existing two-step path) end-to-end, same root.
        let two_step_us = med_cpu_us(7, || {
            let d = parse_html(html);
            let root = d.body().unwrap();
            std::hint::black_box(d.extraction_snapshot_with(root, &ExtractionOptions::default()));
        });
        println!("two_step_parse_snapshot med_us={two_step_us:.1}");

        // collect_nodes variant (optional node list).
        let nodes_opts = NativeExtractOptions {
            collect_nodes: true,
            ..Default::default()
        };
        let nodes_us = med_cpu_us(7, || {
            std::hint::black_box(parse_and_extract(html, &nodes_opts).unwrap());
        });
        let nres = parse_and_extract(html, &nodes_opts).unwrap();
        println!(
            "fastpath_collect_nodes med_us={nodes_us:.1} nodes={}",
            nres.extraction.nodes.len()
        );
        drop(nres);

        // --- 1000-iteration end-to-end throughput ---
        let iters = 1000usize;
        let c0 = cpu_ns();
        let t0 = Instant::now();
        let mut acc = 0usize;
        for _ in 0..iters {
            let r = parse_and_extract(html, &opts).unwrap();
            acc += r.extraction.text.len() + r.extraction.attrs.len() + r.extraction.links.len();
        }
        let elapsed = t0.elapsed();
        let cpu_elapsed = (cpu_ns() - c0) as f64 / 1e9;
        std::hint::black_box(acc);
        println!(
            "throughput_1000 iters={iters} wall_ms={:.2} cpu_ms={:.2} ms_per_iter_cpu={:.3} iters_per_sec_cpu={:.1}",
            elapsed.as_secs_f64() * 1000.0,
            cpu_elapsed * 1000.0,
            cpu_elapsed * 1000.0 / iters as f64,
            iters as f64 / cpu_elapsed
        );
    }
}
