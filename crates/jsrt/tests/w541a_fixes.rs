//! KYVELIX-W541A — regression tests for the W539A jsrt findings:
//! bounded/LRU prelude bytecode caches (QuickJS + JSC) and bounded
//! per-origin stickiness map in the backend selector. Wasm teardown/LRU
//! tests live in tests/wasm_wasmtime.rs (feature `wasm-wasmtime`).

use std::sync::Arc;

use jsrt::selector::{BackendSelector, SelectorConfig, MAX_ORIGIN_RECORDS};
use jsrt::snapshot::{
    PreludeBytecode, PreludeCache, PreludeKey, PRELUDE_CACHE_MAX_BYTES, PRELUDE_CACHE_MAX_ENTRIES,
};

fn tmp_dir(tag: &str) -> std::path::PathBuf {
    let dir = std::path::PathBuf::from(format!(
        "/tmp/opencode/w541a-test-{}-{}-{tag}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::create_dir_all(&dir);
    dir
}

fn prelude(source: &str, byte_len: usize) -> Arc<PreludeBytecode> {
    Arc::new(PreludeBytecode::from_bytes(
        PreludeKey::of(source),
        vec![0x41; byte_len],
        "prelude-w541a.js",
    ))
}

#[test]
fn w541a_prelude_cache_entry_cap_and_lru() {
    let dir = tmp_dir("prelude-entry");
    let cache = PreludeCache::with_disk_dir(Some(dir.clone()));
    let sources: Vec<String> = (0..(PRELUDE_CACHE_MAX_ENTRIES + 8))
        .map(|i| format!("/*w541a-pre-{i}*/ 1;"))
        .collect();
    for s in sources.iter().take(PRELUDE_CACHE_MAX_ENTRIES) {
        cache.insert(prelude(s, 64));
    }
    // Touch entry 0 so it becomes most-recently-used.
    assert!(cache.lookup(&sources[0]).is_some());
    let hits_before = cache.stats().memory_hits;
    assert!(cache.lookup(&sources[0]).is_some());
    assert_eq!(cache.stats().memory_hits, hits_before + 1);

    // Inserting 8 more keeps the entry count capped at 32 and evicts LRU.
    for s in sources.iter().skip(PRELUDE_CACHE_MAX_ENTRIES) {
        cache.insert(prelude(s, 64));
    }
    let st = cache.stats();
    assert_eq!(st.entries, PRELUDE_CACHE_MAX_ENTRIES, "entry cap must hold");
    assert!(st.bytes <= PRELUDE_CACHE_MAX_BYTES);
    assert!(cache.lookup(&sources[0]).is_some(), "touched entry must survive LRU");
    assert!(cache.lookup(&sources[1]).is_none(), "untouched oldest entry must be evicted");
    assert!(
        cache.lookup(sources.last().unwrap()).is_some(),
        "newest entry must be cached"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn w541a_prelude_cache_byte_cap_and_hit_rate() {
    let dir = tmp_dir("prelude-bytes");
    let cache = PreludeCache::with_disk_dir(Some(dir.clone()));
    // 12 x 1 MiB = 12 MiB; the 8 MiB cap must evict oldest blobs.
    let n = 12usize;
    let size = 1024 * 1024;
    let sources: Vec<String> = (0..n).map(|i| format!("/*w541a-big-{i}*/ 1;")).collect();
    for s in &sources {
        cache.insert(prelude(s, size));
    }
    let st = cache.stats();
    assert!(
        st.bytes <= PRELUDE_CACHE_MAX_BYTES,
        "cache bytes {} must not exceed cap {}",
        st.bytes,
        PRELUDE_CACHE_MAX_BYTES
    );
    assert_eq!(st.bytes, PRELUDE_CACHE_MAX_BYTES, "8 x 1 MiB fills the byte cap");
    assert!(st.entries <= PRELUDE_CACHE_MAX_ENTRIES);
    assert!(cache.lookup(&sources[0]).is_none(), "oldest oversized-window entry evicted");
    assert!(cache.lookup(sources.last().unwrap()).is_some(), "newest entry retained");
    // Repeated lookups of the hot last prelude stay hits.
    let before = cache.stats();
    for _ in 0..50 {
        assert!(cache.lookup(sources.last().unwrap()).is_some());
    }
    let after = cache.stats();
    assert_eq!(after.memory_hits - before.memory_hits, 50, "hot prelude hit rate 100%");
    assert_eq!(after.entries, st.entries, "hot lookups must not grow entries");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn w541a_selector_origins_capped_and_lru() {
    let sel = BackendSelector::new(SelectorConfig::default()).expect("selector");
    for i in 0..MAX_ORIGIN_RECORDS {
        let origin = format!("o{i}.example.test");
        let _ = sel.select(&origin, &format!("https://{origin}/"));
    }
    assert_eq!(sel.all_selections().len(), MAX_ORIGIN_RECORDS);

    // Touch origin 0 (becomes MRU), then add 6 new origins.
    std::thread::sleep(std::time::Duration::from_millis(2));
    let _ = sel.select("o0.example.test", "https://o0.example.test/");
    for i in MAX_ORIGIN_RECORDS..(MAX_ORIGIN_RECORDS + 6) {
        let origin = format!("o{i}.example.test");
        let _ = sel.select(&origin, &format!("https://{origin}/"));
    }
    assert_eq!(
        sel.all_selections().len(),
        MAX_ORIGIN_RECORDS,
        "origin map must stay capped at {MAX_ORIGIN_RECORDS}"
    );
    assert!(
        sel.get_origin_selection("o0.example.test").is_some(),
        "recently touched origin must survive LRU eviction"
    );
    let newest = format!("o{}.example.test", MAX_ORIGIN_RECORDS + 5);
    assert!(sel.get_origin_selection(&newest).is_some(), "newest origin retained");
}

#[cfg(feature = "backend-jsc")]
#[test]
fn w541a_jsc_prelude_cache_bounded_entry_and_bytes() {
    use jsrt::backends::jsc::{JscPreludeBytecode, JscPreludeCache};

    let dir = tmp_dir("jsc-prelude");
    let cache = JscPreludeCache::with_disk_dir(Some(dir.clone()));
    let mk = |i: usize, size: usize| {
        let src = format!("/*w541a-jsc-{i}*/ 1;");
        Arc::new(JscPreludeBytecode::from_bytes(
            jsrt::engine::PreludeKey::of(&src),
            vec![0x42; size],
            "jsc-prelude-w541a.js",
            String::new(),
        ))
    };
    // Entry cap.
    for i in 0..(PRELUDE_CACHE_MAX_ENTRIES + 8) {
        cache.insert(mk(i, 64));
    }
    let st = cache.stats();
    assert_eq!(st.entries, PRELUDE_CACHE_MAX_ENTRIES, "JSC entry cap must hold");
    assert!(st.bytes <= PRELUDE_CACHE_MAX_BYTES);

    // Byte cap on a fresh cache: 12 x 1 MiB -> 8 MiB.
    let cache2 = JscPreludeCache::with_disk_dir(Some(dir.clone()));
    for i in 0..12 {
        cache2.insert(mk(100 + i, 1024 * 1024));
    }
    let st2 = cache2.stats();
    assert!(st2.bytes <= PRELUDE_CACHE_MAX_BYTES, "JSC byte cap must hold");
    assert_eq!(st2.bytes, PRELUDE_CACHE_MAX_BYTES);
    assert!(st2.entries <= PRELUDE_CACHE_MAX_ENTRIES);
    let _ = std::fs::remove_dir_all(&dir);
}
