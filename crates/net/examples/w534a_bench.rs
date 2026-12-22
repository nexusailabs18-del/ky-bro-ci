//! KYVELIX-W534A: before/after benchmark for the net remaining bottlenecks.
//!
//! Run: cargo run -p net --example w534a_bench
//! Measures: preload scanner per-feed allocations/time (feed vs feed_into),
//! and H3 pending non-blocking poll / bounded wait timing.

use std::alloc::{GlobalAlloc, Layout, System};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use net::h3::pool::H3Pool;
use net::h3::quic::QuicConfig;
use net::h3::session::H3Request;
use net::preload::PreloadScanner;
use url::Url;

struct Counting;
static ALLOCS: AtomicUsize = AtomicUsize::new(0);
static REALLOCS: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let p = System.alloc(layout);
        if !p.is_null() {
            ALLOCS.fetch_add(1, Ordering::Relaxed);
        }
        p
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        System.dealloc(ptr, layout);
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let p = System.realloc(ptr, layout, new_size);
        if !p.is_null() {
            REALLOCS.fetch_add(1, Ordering::Relaxed);
        }
        p
    }
}

#[global_allocator]
static A: Counting = Counting;

fn allocs() -> usize {
    ALLOCS.load(Ordering::Relaxed)
}
fn reallocs() -> usize {
    REALLOCS.load(Ordering::Relaxed)
}

fn median(mut v: Vec<f64>) -> f64 {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    v[v.len() / 2]
}

fn main() {
    // ---- 1. Preload scanner: chunked HTML, feed vs feed_into -------------
    let mut html = String::from("<!doctype html><html><head>");
    for i in 0..200 {
        html.push_str(&format!(
            "<link rel=\"stylesheet\" href=\"https://cdn{}.example.com/a-{}.css\">",
            i % 20,
            i
        ));
    }
    html.push_str("</head><body>");
    for i in 0..1200 {
        html.push_str(&format!(
            "<script src=\"https://cdn{}.example.com/assets/app-{}.js\"></script>",
            i % 20,
            i
        ));
        if i % 4 == 0 {
            html.push_str(&format!(
                "<img src=\"https://cdn{}.example.com/assets/app-{}.js\">",
                i % 20,
                i
            ));
        }
    }
    html.push_str("</body></html>");
    let base = Url::parse("https://example.com/").unwrap();

    let mut times_feed = Vec::new();
    let mut allocs_feed = 0usize;
    let mut reallocs_feed = 0usize;
    for _ in 0..5 {
        let a0 = allocs();
        let r0 = reallocs();
        let t0 = Instant::now();
        let mut sc = PreloadScanner::new(&base, &[]);
        for chunk in html.as_bytes().chunks(8192) {
            let _ = sc.feed(chunk);
        }
        let _ = sc.finish();
        times_feed.push(t0.elapsed().as_secs_f64() * 1e6);
        allocs_feed = allocs() - a0;
        reallocs_feed = reallocs() - r0;
    }
    println!(
        "PRELOAD_FEED html_bytes={} median_us={:.1} allocs={} reallocs={}",
        html.len(),
        median(times_feed),
        allocs_feed,
        reallocs_feed
    );

    let mut times_into = Vec::new();
    let mut allocs_into = 0usize;
    let mut reallocs_into = 0usize;
    for _ in 0..5 {
        let a0 = allocs();
        let r0 = reallocs();
        let t0 = Instant::now();
        let mut sc = PreloadScanner::new(&base, &[]);
        let mut fresh = Vec::new();
        for chunk in html.as_bytes().chunks(8192) {
            fresh.clear();
            sc.feed_into(chunk, &mut fresh);
            fresh.clear();
        }
        let _ = sc.finish();
        times_into.push(t0.elapsed().as_secs_f64() * 1e6);
        allocs_into = allocs() - a0;
        reallocs_into = reallocs() - r0;
    }
    println!(
        "PRELOAD_INTO html_bytes={} median_us={:.1} allocs={} reallocs={}",
        html.len(),
        median(times_into),
        allocs_into,
        reallocs_into
    );

    // ---- 2. Preload scanner: many chunks, no tags (per-feed buffers) -----
    let text = "x".repeat(64 * 1024);
    let (allocs_text_feed, reallocs_text_feed) = {
        let a0 = allocs();
        let r0 = reallocs();
        let mut sc = PreloadScanner::new(&base, &[]);
        for chunk in text.as_bytes().chunks(64) {
            let _ = sc.feed(chunk);
        }
        let _ = sc.finish();
        (allocs() - a0, reallocs() - r0)
    };
    let (allocs_text_into, reallocs_text_into) = {
        let a0 = allocs();
        let r0 = reallocs();
        let mut sc = PreloadScanner::new(&base, &[]);
        let mut fresh = Vec::new();
        for chunk in text.as_bytes().chunks(64) {
            fresh.clear();
            sc.feed_into(chunk, &mut fresh);
        }
        let _ = sc.finish();
        (allocs() - a0, reallocs() - r0)
    };
    println!(
        "PRELOAD_TEXT chunks={} feed_allocs={} feed_reallocs={} into_allocs={} into_reallocs={}",
        text.len() / 64,
        allocs_text_feed,
        reallocs_text_feed,
        allocs_text_into,
        reallocs_text_into
    );

    // ---- 3. H3 pending: non-blocking poll + bounded wait -----------------
    let pool = H3Pool::new();
    let quic = QuicConfig::default();
    let addr: SocketAddr = "192.0.2.1:443".parse().unwrap();
    let req = H3Request::get(Url::parse("https://example.com/").unwrap());
    let pending = pool
        .submit(
            &quic,
            addr,
            "example.com",
            443,
            req,
            Duration::from_millis(1000),
            Duration::from_millis(1000),
            Duration::from_secs(30),
        )
        .expect("submit");
    let mut pending = pending;
    let t0 = Instant::now();
    let polled = pending.try_wait();
    let poll_us = t0.elapsed().as_secs_f64() * 1e6;
    println!(
        "H3_TRY_WAIT ready={} elapsed_us={:.2}",
        polled.is_some(),
        poll_us
    );
    let t0 = Instant::now();
    let waited = pool.wait_timeout(pending, Duration::from_millis(20));
    let wait_ms = t0.elapsed().as_secs_f64() * 1e3;
    println!(
        "H3_WAIT_TIMEOUT_20MS returned={} elapsed_ms={:.2}",
        waited.is_some(),
        wait_ms
    );

    // Hard-deadline wait: budget 20 ms, wait() must return Err at ~20 ms.
    let req2 = H3Request::get(Url::parse("https://example.com/").unwrap());
    let pending2 = pool
        .submit(
            &quic,
            addr,
            "example.com",
            443,
            req2,
            Duration::from_millis(1000),
            Duration::from_millis(1000),
            Duration::from_millis(20),
        )
        .expect("submit2");
    let t0 = Instant::now();
    let res = pool.wait(pending2);
    let deadline_ms = t0.elapsed().as_secs_f64() * 1e3;
    println!(
        "H3_WAIT_DEADLINE_20MS is_err={} elapsed_ms={:.2}",
        res.is_err(),
        deadline_ms
    );
}
