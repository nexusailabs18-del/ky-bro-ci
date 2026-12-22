//! KYVELIX-W504A — regression tests for the three W501A jsrt findings:
//! EvalScriptCache single-hash/LRU/source-verify, async_host min-deadline
//! ordering, and same-thread stack-guard re-pointing.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use jsrt::async_host::{AsyncCall, AsyncHostCalls};
use jsrt::runtime::{engine_default_max_stack_size, RuntimeOptions, DEFAULT_MEMORY_LIMIT};
use jsrt::snapshot::EvalScriptCache;
use jsrt::Runtime;

#[test]
fn w504a_eval_cache_lru_keeps_recent_entries() {
    let cache = EvalScriptCache::new();
    let sources: Vec<String> = (0..20)
        .map(|i| format!("/*{}*/ {}", i, "x".repeat(9000)))
        .collect();
    for (i, s) in sources.iter().enumerate() {
        cache.insert(s, &format!("f{i}.js"), vec![i as u8; 64]);
    }
    // 16-entry cap: the 4 oldest are evicted, the 16 newest remain.
    for i in 0..4 {
        assert!(
            cache.lookup(&sources[i], &format!("f{i}.js")).is_none(),
            "entry {i} should have been LRU-evicted"
        );
    }
    for i in 4..20 {
        assert!(
            cache.lookup(&sources[i], &format!("f{i}.js")).is_some(),
            "entry {i} should still be cached"
        );
    }
}

#[test]
fn w504a_eval_cache_seen_set_does_not_clear_at_64() {
    let cache = EvalScriptCache::new();
    for i in 0..70 {
        let s = format!("/*seen{}*/ {}", i, "y".repeat(9000));
        assert!(!cache.note_seen(&s, &format!("s{i}.js")));
    }
    let first = format!("/*seen0*/ {}", "y".repeat(9000));
    assert!(
        cache.note_seen(&first, "s0.js"),
        "first source must still be remembered after 70 distinct scripts"
    );
}

#[test]
fn w504a_eval_cache_verifies_source_and_filename() {
    let cache = EvalScriptCache::new();
    let a = format!("/*a*/ globalThis.__v = 1; {}", " ".repeat(9000));
    let b = format!("/*b*/ globalThis.__v = 2; {}", " ".repeat(9000));
    assert_eq!(a.len(), b.len());
    cache.insert(&a, "same.js", vec![1, 2, 3]);
    assert!(cache.lookup(&a, "same.js").is_some());
    assert!(cache.lookup(&b, "same.js").is_none(), "different source must miss");
    assert!(cache.lookup(&a, "other.js").is_none(), "different filename must miss");
}

#[test]
fn w504a_eval_cache_repeated_large_eval_correct() {
    let rt = Runtime::new().expect("runtime");
    let mut ctx = rt.new_context().expect("ctx");
    let a = format!("/*a*/ globalThis.__w504 = 1; {}", " ".repeat(9000));
    let b = format!("/*b*/ globalThis.__w504 = 2; {}", " ".repeat(9000));
    for _ in 0..3 {
        ctx.eval_value(&a, "load-document").expect("eval a");
        assert_eq!(
            ctx.eval_value("globalThis.__w504", "check.js")
                .unwrap()
                .to_json(),
            serde_json::json!(1)
        );
    }
    for _ in 0..3 {
        ctx.eval_value(&b, "load-document").expect("eval b");
        assert_eq!(
            ctx.eval_value("globalThis.__w504", "check.js")
                .unwrap()
                .to_json(),
            serde_json::json!(2)
        );
    }
}

#[test]
fn w504a_async_host_timed_pending_scales_and_completes() {
    let calls = AsyncHostCalls::new();
    let held: Arc<Mutex<Vec<AsyncCall>>> = Arc::new(Mutex::new(Vec::new()));
    let held2 = held.clone();
    calls.register_handler("hold", move |call, _args| {
        held2.lock().unwrap().push(call);
        Ok(())
    });
    let n = 2_000usize;
    let mut ids = Vec::with_capacity(n);
    for _ in 0..n {
        ids.push(calls.submit("hold", &[], 60_000).expect("submit"));
    }
    assert_eq!(calls.pending_count(), n);
    assert!(calls.poll_async_host_calls().is_empty());
    for id in &ids {
        assert!(calls.complete(*id, serde_json::json!(1)));
    }
    let out = calls.poll_async_host_calls();
    assert_eq!(out.len(), n);
    assert_eq!(calls.pending_count(), 0);
    let st = calls.stats();
    assert_eq!(st.submitted, n as u64);
    assert_eq!(st.completed, n as u64);
    assert_eq!(
        st.submitted,
        st.completed + st.failed + st.cancelled + st.timed_out + st.pending as u64
    );
    held.lock().unwrap().clear();
}

#[test]
fn w504a_async_host_expires_in_deadline_order() {
    let calls = AsyncHostCalls::new();
    calls.register_handler("hold", |_call, _args| Ok(()));
    let _a = calls.submit("hold", &[], 20).expect("submit 20");
    let _b = calls.submit("hold", &[], 60).expect("submit 60");
    let _c = calls.submit("hold", &[], 100).expect("submit 100");
    assert_eq!(calls.pending_count(), 3);
    std::thread::sleep(Duration::from_millis(35));
    let first = calls.poll_async_host_calls();
    assert_eq!(first.len(), 1, "only the 20ms deadline should expire");
    assert_eq!(first[0].code, "timeout");
    assert_eq!(calls.pending_count(), 2);
    std::thread::sleep(Duration::from_millis(80));
    let rest = calls.poll_async_host_calls();
    assert_eq!(rest.len(), 2, "60ms and 100ms deadlines should expire");
    assert!(rest.iter().all(|c| c.code == "timeout"));
    assert_eq!(calls.pending_count(), 0);
    let st = calls.stats();
    assert_eq!(st.timed_out, 3);
    assert_eq!(
        st.submitted,
        st.completed + st.failed + st.cancelled + st.timed_out + st.pending as u64
    );
}

#[inline(never)]
fn burn_stack(depth: usize, ctx: &mut jsrt::Context) -> usize {
    let mut buf = [0u8; 1024];
    buf[0] = depth as u8;
    std::hint::black_box(&buf);
    if depth == 0 {
        // First eval on this thread happens deep in the Rust stack: this
        // records a low stack_top. Before W504A the same-thread memoization
        // skipped re-pointing on the later shallow eval, leaving stack_limit
        // below the real stack bottom (SIGSEGV on deep JS recursion).
        ctx.eval_value("1", "deep-entry.js").expect("deep entry eval");
        return 0;
    }
    let r = burn_stack(depth - 1, ctx);
    std::hint::black_box(buf[0]) as usize + r
}

#[test]
fn w504a_stack_guard_repoints_on_shallower_same_thread_eval() {
    let opts = RuntimeOptions {
        memory_limit: DEFAULT_MEMORY_LIMIT,
        max_stack_size: engine_default_max_stack_size(),
        can_block: false,
    };
    let rt = Runtime::with_options(opts).expect("runtime");
    // Create the context on the main thread, then migrate it to a 2 MiB
    // worker thread (sequential migration is legal). The first eval on the
    // worker happens deep in the Rust stack; the later shallow eval must
    // re-point the guard (before W504A the same-thread memoization skipped
    // it, leaving stack_limit below the real stack bottom -> SIGSEGV).
    let mut ctx = rt.new_context().expect("ctx");
    let handle = std::thread::Builder::new()
        .stack_size(2 * 1024 * 1024)
        .spawn(move || {
            // Consume ~1.3 MiB of the 2 MiB stack, then eval once.
            burn_stack(900, &mut ctx);
            // Back at a shallow stack: the guard must be re-pointed here so
            // deep JS recursion throws RangeError instead of SIGSEGV.
            let r = ctx.eval_value("function f(){ return f() + 1 } f()", "deep.js");
            match r {
                Err(e) => {
                    let msg = format!("{:?}", e);
                    assert!(
                        msg.contains("Maximum call stack") || msg.contains("stack"),
                        "expected stack RangeError, got: {msg}"
                    );
                }
                Ok(v) => panic!("deep recursion unexpectedly returned: {:?}", v),
            }
            // A normal eval still works afterwards.
            assert_eq!(
                ctx.eval_value("1 + 1", "ok.js").unwrap().to_json(),
                serde_json::json!(2)
            );
        })
        .expect("spawn");
    handle.join().expect("worker thread must not crash");
}
