//! KYVELIX-W428A — extraction allocation breakdown + streaming benchmark.
//!
//! Run (release):
//!   CARGO_TARGET_DIR=... cargo run --release -p dom --example w428a_profile

use dom::{
    extract_document_compact, extract_document_into, extract_document_ref, parse_and_extract,
    parse_and_extract_buffered, parse_and_extract_compact, parse_html, NativeExtractOptions,
    NativeExtractionBuffers, NativeExtractionStream,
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
static PEAK_BYTES: AtomicI64 = AtomicI64::new(0);

#[inline]
fn bump_peak(live: i64) {
    let mut p = PEAK_BYTES.load(Ordering::Relaxed);
    while live > p {
        match PEAK_BYTES.compare_exchange_weak(p, live, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => break,
            Err(cur) => p = cur,
        }
    }
}

unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let p = unsafe { System.alloc(layout) };
        if ENABLED.load(Ordering::Relaxed) && !p.is_null() {
            A_CALLS.fetch_add(1, Ordering::Relaxed);
            A_BYTES.fetch_add(layout.size() as u64, Ordering::Relaxed);
            let live = LIVE_BYTES.fetch_add(layout.size() as i64, Ordering::Relaxed)
                + layout.size() as i64;
            bump_peak(live);
        }
        p
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let p = unsafe { System.alloc_zeroed(layout) };
        if ENABLED.load(Ordering::Relaxed) && !p.is_null() {
            A_CALLS.fetch_add(1, Ordering::Relaxed);
            A_BYTES.fetch_add(layout.size() as u64, Ordering::Relaxed);
            let live = LIVE_BYTES.fetch_add(layout.size() as i64, Ordering::Relaxed)
                + layout.size() as i64;
            bump_peak(live);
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
            let live = LIVE_BYTES.fetch_add(
                new_size as i64 - layout.size() as i64,
                Ordering::Relaxed,
            ) + (new_size as i64 - layout.size() as i64);
            bump_peak(live);
        }
        p
    }
}

#[global_allocator]
static ALLOC: CountingAlloc = CountingAlloc;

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
    unsafe {
        clock_gettime(3, &mut ts);
    }
    (ts.tv_sec as u64) * 1_000_000_000 + (ts.tv_nsec as u64)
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
    peak: i64,
}

fn begin() {
    A_CALLS.store(0, Ordering::Relaxed);
    A_BYTES.store(0, Ordering::Relaxed);
    R_CALLS.store(0, Ordering::Relaxed);
    LIVE_BYTES.store(0, Ordering::Relaxed);
    PEAK_BYTES.store(0, Ordering::Relaxed);
    ENABLED.store(true, Ordering::Relaxed);
}

fn end() -> Counts {
    ENABLED.store(false, Ordering::Relaxed);
    Counts {
        calls: A_CALLS.load(Ordering::Relaxed),
        bytes: A_BYTES.load(Ordering::Relaxed),
        reallocs: R_CALLS.load(Ordering::Relaxed),
        retained: LIVE_BYTES.load(Ordering::Relaxed),
        peak: PEAK_BYTES.load(Ordering::Relaxed),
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

fn load(path: &str, fallback: impl Fn() -> String) -> (String, String) {
    match std::fs::read_to_string(path) {
        Ok(s) => (s, path.to_string()),
        Err(_) => (fallback(), "synthetic".to_string()),
    }
}

fn measure_extract<F: FnOnce() -> R, R>(label: &str, f: F) -> R {
    begin();
    let r = f();
    let c = end();
    println!(
        "  {label:<28} calls={:<7} bytes={:<10} reallocs={:<6} retained={:<9} peak={:<9}",
        c.calls, c.bytes, c.reallocs, c.retained, c.peak
    );
    r
}

fn main() {
    let (hn, hn_src) = load("/tmp/opencode/w400a-hn.html", || {
        "<!doctype html><html><head><title>HN</title></head><body><a href=\"/x\">x</a></body></html>".to_string()
    });
    let (big, big_src) = load("/tmp/opencode/w400a-1mb.html", synthetic_1mb);

    for (name, html, src) in [("HN", &hn, &hn_src), ("1MB", &big, &big_src)] {
        println!("\n=== {name} src={src} bytes={}", html.len());

        // parse only
        let (parse_us, parse_min) = med_min_cpu_us(25, || {
            std::hint::black_box(parse_html(html));
        });
        begin();
        let doc = parse_html(html);
        let pc = end();
        let doc_live = pc.retained;
        println!(
            "parse_only med_us={parse_us:.1} min_us={parse_min:.1} calls={} bytes={} reallocs={} retained={} peak={}",
            pc.calls, pc.bytes, pc.reallocs, pc.retained, pc.peak
        );

        // --- extraction category breakdown on the parsed doc ---
        let body = doc.body().unwrap();
        let base_opts = NativeExtractOptions {
            include_text: false,
            include_attrs: false,
            include_links: false,
            ..Default::default()
        };
        let none = measure_extract("extract_none(base)", || {
            dom::extract_document(&doc, &base_opts).unwrap()
        });
        let text_only = measure_extract("extract_text", || {
            dom::extract_document(
                &doc,
                &NativeExtractOptions { include_text: true, ..base_opts.clone() },
            )
            .unwrap()
        });
        let attrs_only = measure_extract("extract_attrs", || {
            dom::extract_document(
                &doc,
                &NativeExtractOptions { include_attrs: true, ..base_opts.clone() },
            )
            .unwrap()
        });
        let links_only = measure_extract("extract_links(no text)", || {
            dom::extract_document(
                &doc,
                &NativeExtractOptions { include_links: true, ..base_opts.clone() },
            )
            .unwrap()
        });
        let links_text = measure_extract("extract_links+text", || {
            dom::extract_document(
                &doc,
                &NativeExtractOptions {
                    include_text: true,
                    include_links: true,
                    ..base_opts.clone()
                },
            )
            .unwrap()
        });
        let nodes_only = measure_extract("extract_nodes", || {
            dom::extract_document(
                &doc,
                &NativeExtractOptions { collect_nodes: true, ..base_opts.clone() },
            )
            .unwrap()
        });
        let norm = measure_extract("extract_full+normalize", || {
            dom::extract_document(
                &doc,
                &NativeExtractOptions { normalize_whitespace: true, ..Default::default() },
            )
            .unwrap()
        });
        let full = measure_extract("extract_full(default)", || {
            dom::extract_document(&doc, &NativeExtractOptions::default()).unwrap()
        });
        let base_url = measure_extract("extract_full+base_url", || {
            dom::extract_document(
                &doc,
                &NativeExtractOptions {
                    base_url: Some("https://example.test/dir/page".to_string()),
                    ..Default::default()
                },
            )
            .unwrap()
        });
        let title = measure_extract("title_only", || doc.extraction_title());
        let meta = measure_extract("metadata_only", || doc.metadata());
        let snap = measure_extract("snapshot_only(W421A)", || {
            doc.extraction_snapshot(body)
        });
        let ref_ext = measure_extract("extract_ref(W428A)", || {
            extract_document_ref(&doc, &NativeExtractOptions::default()).unwrap()
        });
        let compact_ext = measure_extract("extract_compact(W428A)", || {
            extract_document_compact(&doc, &NativeExtractOptions::default()).unwrap()
        });
        let mut bufs = NativeExtractionBuffers::new();
        let buf_first = measure_extract("extract_into(cold)", || {
            extract_document_into(&doc, &NativeExtractOptions::default(), &mut bufs).unwrap();
        });
        let buf_warm = measure_extract("extract_into(warm)", || {
            extract_document_into(&doc, &NativeExtractOptions::default(), &mut bufs).unwrap();
        });
        let _ = (buf_first, buf_warm);
        println!(
            "  counts: attrs={} links={} nodes={} text_bytes={} title_bytes={} norm_text={} base_resolved={} snap_attrs={} snap_links={}",
            full.attrs.len(),
            full.links.len(),
            nodes_only.nodes.len(),
            full.text.len(),
            title.len(),
            norm.text.len(),
            base_url.links.iter().filter(|l| l.resolved.is_some()).count(),
            snap.attrs.len(),
            snap.links.len()
        );
        drop((none, text_only, attrs_only, links_only, links_text, nodes_only, norm, full, base_url, title, meta, snap, ref_ext, compact_ext, bufs));

        // --- one-call parse+extract ---
        let opts = NativeExtractOptions::default();
        let (fast_us, fast_min) = med_min_cpu_us(25, || {
            std::hint::black_box(parse_and_extract(html, &opts).unwrap());
        });
        begin();
        let res = parse_and_extract(html, &opts).unwrap();
        let fc = end();
        let fast_live = fc.retained;
        println!(
            "fastpath_default med_us={fast_us:.1} min_us={fast_min:.1} calls={} bytes={} reallocs={} retained={} peak={} doc_retained={} extraction_retained={}",
            fc.calls, fc.bytes, fc.reallocs, fc.retained, fc.peak, doc_live, fast_live - doc_live
        );
        drop(res);

        // --- W428A one-call variants ---
        let (compact_us, compact_min) = med_min_cpu_us(25, || {
            std::hint::black_box(parse_and_extract_compact(html, &opts).unwrap());
        });
        begin();
        let cres = parse_and_extract_compact(html, &opts).unwrap();
        let cc = end();
        println!(
            "fastpath_compact med_us={compact_us:.1} min_us={compact_min:.1} calls={} bytes={} reallocs={} retained={} peak={}",
            cc.calls, cc.bytes, cc.reallocs, cc.retained, cc.peak
        );
        drop(cres);

        let mut warm_buf = NativeExtractionBuffers::new();
        let _ = parse_and_extract_buffered(html, &opts, &mut warm_buf).unwrap();
        let (buf_us, buf_min) = med_min_cpu_us(25, || {
            std::hint::black_box(parse_and_extract_buffered(html, &opts, &mut warm_buf).unwrap());
        });
        begin();
        let bdoc = parse_and_extract_buffered(html, &opts, &mut warm_buf).unwrap();
        let bc = end();
        println!(
            "fastpath_buffered_warm med_us={buf_us:.1} min_us={buf_min:.1} calls={} bytes={} reallocs={} retained={} peak={}",
            bc.calls, bc.bytes, bc.reallocs, bc.retained, bc.peak
        );
        drop(bdoc);
        drop(warm_buf);

        // --- streaming: feed 8KB chunks + finish ---
        let chunk = 8192usize;
        let (stream_us, stream_min) = med_min_cpu_us(7, || {
            let mut s = NativeExtractionStream::new(opts.clone());
            for c in html.as_bytes().chunks(chunk) {
                s.feed(c);
            }
            std::hint::black_box(s.finish().unwrap());
        });
        begin();
        let mut s = NativeExtractionStream::new(opts.clone());
        for c in html.as_bytes().chunks(chunk) {
            s.feed(c);
        }
        let sres = s.finish().unwrap();
        let sc = end();
        println!(
            "stream_feed8k_finish med_us={stream_us:.1} min_us={stream_min:.1} calls={} bytes={} reallocs={} retained={} peak={} text_eq={}",
            sc.calls, sc.bytes, sc.reallocs, sc.retained, sc.peak,
            sres.extraction.text.len()
        );
        drop(sres);

        // --- streaming: partial every 8KB chunk (baseline reparse cost) ---
        let t0 = Instant::now();
        let mut s = NativeExtractionStream::new(opts.clone());
        let mut last_len = 0usize;
        for c in html.as_bytes().chunks(chunk) {
            s.feed(c);
            let p = s.partial().unwrap();
            last_len = p.extraction.text.len();
        }
        let partial_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let fin = s.finish().unwrap();
        println!(
            "stream_partial_every8k wall_ms={partial_ms:.1} last_partial_text={last_len} final_text={}",
            fin.extraction.text.len()
        );
        drop(fin);

        // --- streaming: throttled partial_if_ready(64KB) every 8KB chunk ---
        let t0 = Instant::now();
        let mut s = NativeExtractionStream::new(opts.clone());
        let mut last_len = 0usize;
        for c in html.as_bytes().chunks(chunk) {
            s.feed(c);
            if let Some(r) = s.partial_if_ready(65536) {
                last_len = r.as_ref().unwrap().text.len();
            }
        }
        let throttled_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let parses = s.partial_parses();
        let fin = s.finish().unwrap();
        println!(
            "stream_partial_throttled64k wall_ms={throttled_ms:.1} parses={parses} last_partial_text={last_len} final_text={}",
            fin.extraction.text.len()
        );
        drop(fin);

        // --- streaming: partial_extraction (reused doc capacity) every 8KB ---
        let t0 = Instant::now();
        let mut s = NativeExtractionStream::new(opts.clone());
        let mut last_len = 0usize;
        for c in html.as_bytes().chunks(chunk) {
            s.feed(c);
            let p = s.partial_extraction().unwrap();
            last_len = p.text.len();
        }
        let reuse_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let fin = s.finish().unwrap();
        println!(
            "stream_partial_extraction_every8k wall_ms={reuse_ms:.1} last_partial_text={last_len} final_text={}",
            fin.extraction.text.len()
        );
        drop(fin);

        // --- 1000-iteration throughput ---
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

        // 1000-iteration buffered throughput (reused buffers, parse still fresh)
        let mut b = NativeExtractionBuffers::new();
        let c0 = cpu_ns();
        let t0 = Instant::now();
        let mut acc = 0usize;
        for _ in 0..iters {
            let _d = parse_and_extract_buffered(html, &opts, &mut b).unwrap();
            acc += b.text.len() + b.attrs.len() + b.links.len();
        }
        let elapsed = t0.elapsed();
        let cpu_elapsed = (cpu_ns() - c0) as f64 / 1e9;
        std::hint::black_box(acc);
        println!(
            "throughput_1000_buffered iters={iters} wall_ms={:.2} cpu_ms={:.2} ms_per_iter_cpu={:.3} iters_per_sec_cpu={:.1}",
            elapsed.as_secs_f64() * 1000.0,
            cpu_elapsed * 1000.0,
            cpu_elapsed * 1000.0 / iters as f64,
            iters as f64 / cpu_elapsed
        );

        // 1000-iteration compact throughput
        let c0 = cpu_ns();
        let t0 = Instant::now();
        let mut acc = 0usize;
        for _ in 0..iters {
            let r = parse_and_extract_compact(html, &opts).unwrap();
            acc += r.extraction.text.len() + r.extraction.attrs.len() + r.extraction.links.len();
        }
        let elapsed = t0.elapsed();
        let cpu_elapsed = (cpu_ns() - c0) as f64 / 1e9;
        std::hint::black_box(acc);
        println!(
            "throughput_1000_compact iters={iters} wall_ms={:.2} cpu_ms={:.2} ms_per_iter_cpu={:.3} iters_per_sec_cpu={:.1}",
            elapsed.as_secs_f64() * 1000.0,
            cpu_elapsed * 1000.0,
            cpu_elapsed * 1000.0 / iters as f64,
            iters as f64 / cpu_elapsed
        );
    }
}
