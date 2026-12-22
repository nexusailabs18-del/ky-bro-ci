//! KYVELIX-W524A — regression tests for the W518A/W523A jsrt findings:
//! bounded LRU InlineScriptCache (single lock, incremental stats) and
//! event-driven worker idle loop (no 1 ms busy-poll).

use std::sync::Arc;
use std::time::{Duration, Instant};

use jsrt::snapshot::{InlineScriptBytecode, InlineScriptCache, InlineScriptKey};
use jsrt::workers::{MessagePort, WorkerKind, WorkerOptions};
use jsrt::{Runtime, WorkerHandle};

fn script(source: &str, len: usize) -> Arc<InlineScriptBytecode> {
    Arc::new(InlineScriptBytecode {
        key: InlineScriptKey::of(source),
        bytes: vec![0u8; len],
        filename: "inline.js".to_string(),
    })
}

#[test]
fn w524a_inline_cache_entry_cap_lru() {
    let cache = InlineScriptCache::new();
    let sources: Vec<String> = (0..140).map(|i| format!("/*{}*/ 1", i)).collect();
    for s in &sources {
        cache.insert(script(s, 16));
    }
    let st = cache.stats();
    assert_eq!(st.entries, 128, "entry cap must bound the cache");
    assert_eq!(st.bytes, 128 * 16);
    // 12 oldest evicted, 128 newest retained.
    for i in 0..12 {
        assert!(cache.lookup(&sources[i]).is_none(), "entry {i} should be evicted");
    }
    for i in 12..140 {
        assert!(cache.lookup(&sources[i]).is_some(), "entry {i} should be cached");
    }
    // Touch entry 12 (oldest resident), then insert one more: entry 13 must
    // be the LRU victim, not entry 12.
    assert!(cache.lookup(&sources[12]).is_some());
    cache.insert(script("/*new*/ 1", 16));
    assert!(cache.lookup(&sources[12]).is_some(), "touched entry must survive");
    assert!(cache.lookup(&sources[13]).is_none(), "untouched oldest must be evicted");
    assert_eq!(cache.stats().entries, 128);
}

#[test]
fn w524a_inline_cache_byte_cap_and_oversize() {
    let cache = InlineScriptCache::new();
    let a = "/*a*/ 1";
    let b = "/*b*/ 1";
    let c = "/*c*/ 1";
    cache.insert(script(a, 1024 * 1024));
    cache.insert(script(b, 1024 * 1024));
    assert_eq!(cache.stats().entries, 2);
    assert_eq!(cache.stats().bytes, 2 * 1024 * 1024);
    // Third 1 MiB entry evicts the LRU (a) to stay within the 2 MiB cap.
    cache.insert(script(c, 1024 * 1024));
    let st = cache.stats();
    assert_eq!(st.entries, 2);
    assert_eq!(st.bytes, 2 * 1024 * 1024);
    assert!(cache.lookup(a).is_none());
    assert!(cache.lookup(b).is_some());
    assert!(cache.lookup(c).is_some());
    // Oversize blob is not cached (and does not evict existing entries).
    cache.insert(script("/*huge*/ 1", 3 * 1024 * 1024));
    let st = cache.stats();
    assert_eq!(st.entries, 2);
    assert_eq!(st.bytes, 2 * 1024 * 1024);
    assert!(cache.lookup("/*huge*/ 1").is_none());
}

#[test]
fn w524a_inline_cache_stats_incremental() {
    let cache = InlineScriptCache::new();
    let s = "/*stats*/ 1";
    cache.insert(script(s, 64));
    assert_eq!(cache.stats().entries, 1);
    assert_eq!(cache.stats().bytes, 64);
    assert_eq!(cache.stats().hits, 0);
    for _ in 0..5 {
        assert!(cache.lookup(s).is_some());
    }
    let st = cache.stats();
    assert_eq!(st.hits, 5);
    assert_eq!(st.entries, 1);
    assert_eq!(st.bytes, 64);
    // Re-inserting the same key replaces it without double-counting bytes.
    cache.insert(script(s, 32));
    let st = cache.stats();
    assert_eq!(st.entries, 1);
    assert_eq!(st.bytes, 32);
}

#[test]
fn w524a_eval_value_cached_uses_bounded_cache() {
    let rt = Runtime::new().expect("runtime");
    let mut ctx = rt.new_context().expect("ctx");
    let code = "globalThis.__w524 = (globalThis.__w524 || 0) + 1;";
    for _ in 0..3 {
        ctx.eval_value_cached(code, "inline.js").expect("eval");
    }
    assert_eq!(
        ctx.eval_value("globalThis.__w524", "check.js").unwrap().to_json(),
        serde_json::json!(3)
    );
    let st = rt.inline_script_cache_stats();
    assert_eq!(st.entries, 1);
    assert_eq!(st.hits, 2, "2nd and 3rd eval must hit the inline cache");
    assert!(st.bytes > 0);
}

fn wait_until(mut pred: impl FnMut() -> bool, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if pred() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn w524a_worker_wakes_from_idle_on_post() {
    let opts = WorkerOptions {
        script_source: Some(
            "self.onmessage = function(e) { self.postMessage({echo: e.data}); };".to_string(),
        ),
        ..WorkerOptions::default()
    };
    let (handle, _rt) = jsrt::spawn_worker("data:text/javascript,", Some(opts)).expect("spawn");
    // Let the worker reach its idle wait.
    std::thread::sleep(Duration::from_millis(50));
    handle.post(serde_json::json!({"ping": 1}));
    let msg = handle.wait(Some(Duration::from_secs(5))).expect("echo after idle");
    assert_eq!(msg["echo"]["ping"], serde_json::json!(1));
    handle.terminate();
    assert!(handle.wait_terminated(Duration::from_secs(5)));
}

#[test]
fn w524a_shared_worker_port_wakes_from_idle() {
    let opts = WorkerOptions {
        kind: WorkerKind::Shared,
        script_source: Some(
            "self.onconnect = function() { const p = self.__kyvelix_shared_worker_get_port(); \
             p.onmessage = function(ev) { p.postMessage({echo: ev.data}); }; p.start(); };"
                .to_string(),
        ),
        ..WorkerOptions::default()
    };
    let (handle, _rt) = jsrt::spawn_worker("data:text/javascript,", Some(opts)).expect("spawn");
    let (client_port, worker_port) = MessagePort::new_entangled();
    handle.connect(worker_port);
    assert!(
        wait_until(|| handle.live_port_count() == 1, Duration::from_secs(5)),
        "worker never received the connect event"
    );
    // Idle wait, then a port message must wake the worker (no 1 ms poll).
    std::thread::sleep(Duration::from_millis(50));
    client_port.post_message(serde_json::json!({"ping": 2}));
    let echoed = wait_until(
        || {
            client_port
                .poll()
                .as_ref()
                .and_then(|m| m["echo"]["ping"].as_i64())
                .is_some()
        },
        Duration::from_secs(5),
    );
    assert!(echoed, "worker did not wake for port message");
    handle.terminate();
    assert!(handle.wait_terminated(Duration::from_secs(5)));
}

#[test]
fn w524a_wait_terminated_returns_false_on_timeout_and_true_on_exit() {
    let opts = WorkerOptions {
        script_source: Some("self.onmessage = function() {};".to_string()),
        ..WorkerOptions::default()
    };
    let (handle, _rt) = jsrt::spawn_worker("data:text/javascript,", Some(opts)).expect("spawn");
    let t = Instant::now();
    assert!(!handle.wait_terminated(Duration::from_millis(30)));
    assert!(t.elapsed() >= Duration::from_millis(25));
    handle.terminate();
    assert!(handle.wait_terminated(Duration::from_secs(5)));
    // Already-exited handle returns immediately.
    let t = Instant::now();
    assert!(handle.wait_terminated(Duration::from_secs(5)));
    assert!(t.elapsed() < Duration::from_millis(100));
}

#[allow(dead_code)]
fn _assert_handle_send(_: WorkerHandle) {}
