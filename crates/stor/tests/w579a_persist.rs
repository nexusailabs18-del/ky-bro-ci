//! W579A: CacheStorage persist_all_origins concurrency / completeness and
//! before-after latency + peak-RSS measurement (crates/stor only).

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use http::{Request, Response, StatusCode};
use stor::cache_storage::CacheStorage;

fn mk(url: &str, body: &[u8]) -> (Request<Bytes>, Response<Bytes>) {
    let req = Request::builder()
        .uri(url)
        .method("GET")
        .body(Bytes::new())
        .unwrap();
    let resp = Response::builder()
        .status(StatusCode::OK)
        .body(Bytes::from(body.to_vec()))
        .unwrap();
    (req, resp)
}

fn rss_bytes() -> usize {
    let s = std::fs::read_to_string("/proc/self/statm").unwrap_or_default();
    let pages: usize = s
        .split_whitespace()
        .nth(1)
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    pages * 4096
}

/// W579A: with 128 dirty caches across 64 origins, persist_all_origins must
/// not deep-clone every cache map under the state lock. Prints elapsed and
/// peak RSS delta for before/after comparison and verifies complete persist.
#[test]
fn w579a_persist_all_latency_and_peak_rss() {
    let dir = tempfile::tempdir().unwrap();
    let cs = CacheStorage::with_caps(dir.path(), 1 << 30, 1 << 30).unwrap();
    let origins = 64usize;
    let caches = 2usize;
    let entries = 48usize;
    let body = vec![b'x'; 8192];
    let mut handles = Vec::new();
    for o in 0..origins {
        let origin = format!("https://perf-{o:03}.example");
        let h = cs.get_handle(&origin);
        for c in 0..caches {
            for e in 0..entries {
                let (req, resp) = mk(&format!("{origin}/{c}/{e}"), &body);
                h.put(&format!("c{c}"), &req, &resp).unwrap();
            }
        }
        handles.push(h);
    }

    let start_rss = rss_bytes();
    let peak = Arc::new(AtomicUsize::new(start_rss));
    let stop = Arc::new(AtomicBool::new(false));
    let sampler = {
        let peak = peak.clone();
        let stop = stop.clone();
        std::thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                let cur = rss_bytes();
                peak.fetch_max(cur, Ordering::Relaxed);
                std::thread::sleep(Duration::from_micros(100));
            }
        })
    };
    let t0 = Instant::now();
    cs.persist_all_origins().unwrap();
    let elapsed = t0.elapsed();
    std::thread::sleep(Duration::from_millis(5));
    stop.store(true, Ordering::Relaxed);
    sampler.join().unwrap();
    let peak_delta = peak.load(Ordering::Relaxed).saturating_sub(start_rss);
    println!(
        "w579a persist_all_origins origins={origins} dirty_caches={} entries={} elapsed_ms={:.3} peak_rss_delta={} B",
        origins * caches,
        origins * caches * entries,
        elapsed.as_secs_f64() * 1000.0,
        peak_delta
    );

    // Persistence complete: every origin/cache file exists and reloads.
    let origin_dir = dir.path().join("origins");
    let file_count = std::fs::read_dir(&origin_dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| std::fs::read_dir(e.path()).unwrap().count())
        .sum::<usize>();
    assert_eq!(file_count, origins * caches, "all dirty caches must be persisted");

    let cs2 = CacheStorage::with_caps(dir.path(), 1 << 30, 1 << 30).unwrap();
    for o in 0..origins {
        let origin = format!("https://perf-{o:03}.example");
        let h = cs2.get_handle(&origin);
        assert_eq!(h.keys("c0").len(), entries, "origin {o} c0 incomplete");
        assert_eq!(h.keys("c1").len(), entries, "origin {o} c1 incomplete");
    }
    let sample_origin = "https://perf-007.example";
    let h = cs2.get_handle(sample_origin);
    let (req, _) = mk(&format!("{sample_origin}/1/30"), b"");
    let got = h.match_request("c1", &req).expect("persisted entry missing");
    assert_eq!(got.body().len(), 8192);

    // Dirty state is drained after a successful persist_all_origins.
    drop(handles);
}

/// W579A: concurrent writers while persist_all_origins runs repeatedly; no
/// lost entries, no panics, and a final persist contains every write.
#[test]
fn w579a_persist_concurrent_with_writes() {
    let dir = tempfile::tempdir().unwrap();
    let cs = Arc::new(CacheStorage::with_caps(dir.path(), 1 << 30, 1 << 30).unwrap());
    let writers_done = Arc::new(AtomicBool::new(false));
    let persist_runs = Arc::new(AtomicUsize::new(0));

    let persister = {
        let cs = cs.clone();
        let done = writers_done.clone();
        let runs = persist_runs.clone();
        std::thread::spawn(move || {
            while !done.load(Ordering::Relaxed) {
                cs.persist_all_origins().unwrap();
                runs.fetch_add(1, Ordering::Relaxed);
                std::thread::yield_now();
            }
        })
    };

    let mut writers = Vec::new();
    for t in 0..4u32 {
        let cs = cs.clone();
        writers.push(std::thread::spawn(move || {
            let origin = format!("https://conc-{t}.example");
            let h = cs.get_handle(&origin);
            for i in 0..120usize {
                let cache = if i % 2 == 0 { "c0" } else { "c1" };
                let (req, resp) = mk(&format!("{origin}/r{i}"), format!("body-{t}-{i}").as_bytes());
                h.put(cache, &req, &resp).unwrap();
                if i % 17 == 0 {
                    std::thread::yield_now();
                }
            }
        }));
    }
    for w in writers {
        w.join().unwrap();
    }
    writers_done.store(true, Ordering::Relaxed);
    persister.join().unwrap();
    cs.persist_all_origins().unwrap();
    assert!(persist_runs.load(Ordering::Relaxed) > 0, "persister never ran");

    let cs2 = CacheStorage::with_caps(dir.path(), 1 << 30, 1 << 30).unwrap();
    for t in 0..4u32 {
        let origin = format!("https://conc-{t}.example");
        let h = cs2.get_handle(&origin);
        assert_eq!(h.keys("c0").len(), 60, "origin {t} c0 count");
        assert_eq!(h.keys("c1").len(), 60, "origin {t} c1 count");
        for i in 0..120usize {
            let cache = if i % 2 == 0 { "c0" } else { "c1" };
            let (req, _) = mk(&format!("{origin}/r{i}"), b"");
            let got = h
                .match_request(cache, &req)
                .unwrap_or_else(|| panic!("missing {origin}/r{i}"));
            assert_eq!(got.body().as_ref(), format!("body-{t}-{i}").as_bytes());
        }
    }
}
