//! W586A: LocalStorage incremental/dirty-key persistence tests + benchmark.
//! (crates/stor only; temp fixtures live in tempdirs outside the repo.)

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use kyvelix_core::security::origin::Origin;
use stor::local_storage::LocalStorage;
use url::Url;

fn origin() -> Origin {
    Origin::from_url(&Url::parse("https://example.com").unwrap()).unwrap()
}

fn dir_json_files(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut v: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("json"))
        .collect();
    v.sort();
    v
}

fn wchar_bytes() -> u64 {
    std::fs::read_to_string("/proc/self/io")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("wchar:"))
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|v| v.parse().ok())
        })
        .unwrap_or(0)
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

/// W586A: after a base snapshot, single-key handle-drop updates must append a
/// small delta (O(dirty key)) instead of rewriting the whole-origin JSON.
#[test]
fn w586a_incremental_set_writes_delta_not_full_file() {
    let dir = tempfile::tempdir().unwrap();
    let o = origin();
    let n = 5000usize;
    let value = "v".repeat(64);
    {
        let ls = LocalStorage::new(dir.path()).unwrap();
        let h = ls.get_handle(&o).unwrap();
        for i in 0..n {
            h.set(format!("k{i}"), value.clone()).unwrap();
        }
        // handle drop persists the initial 5000-entry base
    }
    let files = dir_json_files(dir.path());
    assert_eq!(files.len(), 1);
    let base_size = std::fs::metadata(&files[0]).unwrap().len();

    let updates = 60usize;
    let w0 = wchar_bytes();
    {
        let ls = LocalStorage::new(dir.path()).unwrap();
        for i in 0..updates {
            // CDP DOMStorage.setDOMStorageItem shape: get_handle -> set -> drop
            let h = ls.get_handle(&o).unwrap();
            h.set(format!("k{}", i * 7), format!("updated-{i}-{}", "x".repeat(64)))
                .unwrap();
            drop(h);
        }
    }
    let written = wchar_bytes().saturating_sub(w0);
    let per_set = written as f64 / updates as f64;
    let after_size = std::fs::metadata(&files[0]).unwrap().len();
    println!(
        "w586a incremental: entries={n} base_file_bytes={base_size} updates={updates} per_set_write_bytes={per_set:.1} write_bytes_per_set={} final_file_bytes={after_size}",
        written / updates as u64
    );
    // Old implementation rewrote the whole file (~base_size) per set.
    assert!(
        per_set < (base_size as f64) / 4.0,
        "per-set persist wrote {per_set} B vs base snapshot {base_size} B (full rewrite?)"
    );

    let ls2 = LocalStorage::new(dir.path()).unwrap();
    let h2 = ls2.get_handle(&o).unwrap();
    assert_eq!(h2.len(), n);
    for i in 0..n {
        let expected = if i % 7 == 0 && i / 7 < updates {
            format!("updated-{}-{}", i / 7, "x".repeat(64))
        } else {
            value.clone()
        };
        assert_eq!(h2.get(&format!("k{i}")), Some(expected), "key k{i}");
    }
}

/// W586A: legacy single-object file (no trailing newline) loads, appends
/// deltas, honors delete tombstones, compacts, and reloads complete.
#[test]
fn w586a_reload_completeness_legacy_delta_compaction() {
    let dir = tempfile::tempdir().unwrap();
    let o = origin();
    let encoded = o
        .serialize()
        .replace('%', "%25")
        .replace('/', "%2F")
        .replace('\\', "%5C")
        .replace(':', "%3A");
    let legacy_path = dir.path().join(format!("{encoded}.json"));
    // Legacy W559A format: one JSON object, no trailing newline.
    std::fs::write(&legacy_path, r#"{"data":{"a":"1","b":"2"}}"#).unwrap();
    {
        let ls = LocalStorage::new(dir.path()).unwrap();
        let h = ls.get_handle(&o).unwrap();
        assert_eq!(h.get("a"), Some("1".into()));
        assert_eq!(h.get("b"), Some("2".into()));
        h.set("c".into(), "3".into()).unwrap();
        assert!(h.remove("a"));
        // drop persists delta appended after legacy line
    }
    {
        let ls = LocalStorage::new(dir.path()).unwrap();
        let h = ls.get_handle(&o).unwrap();
        assert_eq!(h.get("a"), None);
        assert_eq!(h.get("b"), Some("2".into()));
        assert_eq!(h.get("c"), Some("3".into()));
        assert_eq!(h.len(), 2);
    }
    // Trigger compaction (>256 appends) and verify final state.
    {
        let ls = LocalStorage::new(dir.path()).unwrap();
        let h = ls.get_handle(&o).unwrap();
        h.set("d".into(), "4".into()).unwrap();
        drop(h);
        for i in 0..300usize {
            let h = ls.get_handle(&o).unwrap();
            h.set("d".into(), format!("v{i}")).unwrap();
            drop(h);
        }
        // one handle with removes as well
        let h = ls.get_handle(&o).unwrap();
        assert!(h.remove("b"));
    }
    {
        let ls = LocalStorage::new(dir.path()).unwrap();
        let h = ls.get_handle(&o).unwrap();
        assert_eq!(h.get("a"), None);
        assert_eq!(h.get("b"), None);
        assert_eq!(h.get("c"), Some("3".into()));
        assert_eq!(h.get("d"), Some("v299".into()));
        assert_eq!(h.len(), 2);
    }
    let bytes = std::fs::read_to_string(&legacy_path).unwrap();
    assert!(
        bytes.starts_with("{\"v\":1,\"snapshot\":"),
        "expected compacted snapshot, got prefix {:?}",
        &bytes[..bytes.len().min(40)]
    );
    // clear_origin removes persisted state for reload.
    {
        let ls = LocalStorage::new(dir.path()).unwrap();
        ls.clear_origin(&o);
    }
    let ls2 = LocalStorage::new(dir.path()).unwrap();
    assert_eq!(ls2.get_handle(&o).unwrap().len(), 0);
    assert!(dir_json_files(dir.path()).is_empty());
}

/// W586A: concurrent same-origin single-key handle drops plus continuous
/// flush_dirty must not lose or corrupt writes (write_lock ordering).
#[test]
fn w586a_concurrent_writes_complete() {
    let dir = tempfile::tempdir().unwrap();
    let o = origin();
    let ls = Arc::new(LocalStorage::new(dir.path()).unwrap());
    let done = Arc::new(AtomicBool::new(false));
    let flushes = Arc::new(AtomicUsize::new(0));

    let flusher = {
        let ls = ls.clone();
        let done = done.clone();
        let flushes = flushes.clone();
        std::thread::spawn(move || {
            while !done.load(Ordering::Relaxed) {
                ls.flush_dirty().unwrap();
                flushes.fetch_add(1, Ordering::Relaxed);
                std::thread::yield_now();
            }
        })
    };
    let mut writers = Vec::new();
    for t in 0..4usize {
        let ls = ls.clone();
        let o = o.clone();
        writers.push(std::thread::spawn(move || {
            for i in 0..100usize {
                let h = ls.get_handle(&o).unwrap();
                h.set(format!("t{t}-k{i}"), format!("v-{t}-{i}")).unwrap();
                drop(h);
                if i % 13 == 0 {
                    std::thread::yield_now();
                }
            }
        }));
    }
    for w in writers {
        w.join().unwrap();
    }
    done.store(true, Ordering::Relaxed);
    flusher.join().unwrap();
    assert!(flushes.load(Ordering::Relaxed) > 0, "flusher never ran");
    ls.flush_dirty().unwrap();
    drop(ls);

    let ls2 = LocalStorage::new(dir.path()).unwrap();
    let h2 = ls2.get_handle(&o).unwrap();
    assert_eq!(h2.len(), 400, "all concurrent keys must be persisted");
    for t in 0..4usize {
        for i in 0..100usize {
            assert_eq!(
                h2.get(&format!("t{t}-k{i}")),
                Some(format!("v-{t}-{i}")),
                "missing t{t}-k{i}"
            );
        }
    }
}

/// W586A: before/after measurement — 5000-entry origin, 200 CDP-style sets.
#[test]
fn w586a_bench_5k_set_cost_and_memory() {
    let dir = tempfile::tempdir().unwrap();
    let o = origin();
    let n = 5000usize;
    let value = "v".repeat(64);
    {
        let ls = LocalStorage::new(dir.path()).unwrap();
        let h = ls.get_handle(&o).unwrap();
        for i in 0..n {
            h.set(format!("k{i}"), value.clone()).unwrap();
        }
    }
    let files = dir_json_files(dir.path());
    let base_size = std::fs::metadata(&files[0]).unwrap().len();
    let ls = LocalStorage::new(dir.path()).unwrap();
    let ops = 200usize;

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
    let w0 = wchar_bytes();
    let t0 = Instant::now();
    for i in 0..ops {
        let h = ls.get_handle(&o).unwrap();
        h.set(format!("k{}", i * 11), format!("bench-{i}-{}", "y".repeat(64)))
            .unwrap();
        drop(h);
    }
    let elapsed = t0.elapsed();
    let written = wchar_bytes().saturating_sub(w0);
    std::thread::sleep(Duration::from_millis(5));
    stop.store(true, Ordering::Relaxed);
    sampler.join().unwrap();
    let peak_delta = peak.load(Ordering::Relaxed).saturating_sub(start_rss);
    let final_size = std::fs::metadata(&files[0]).unwrap().len();
    println!(
        "w586a bench: entries={n} base_file_bytes={base_size} ops={ops} avg_set_us={:.1} total_write_bytes={written} write_bytes_per_set={} final_file_bytes={final_size} peak_rss_delta={} B",
        elapsed.as_secs_f64() * 1e6 / ops as f64,
        written / ops as u64,
        peak_delta
    );
    drop(ls);

    let ls2 = LocalStorage::new(dir.path()).unwrap();
    let h2 = ls2.get_handle(&o).unwrap();
    assert_eq!(h2.len(), n);
    for i in 0..ops {
        assert_eq!(
            h2.get(&format!("k{}", i * 11)),
            Some(format!("bench-{i}-{}", "y".repeat(64))),
            "key k{}",
            i * 11
        );
    }
}
