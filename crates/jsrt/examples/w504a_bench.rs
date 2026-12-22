//! KYVELIX-W504A — before/after microbenchmarks for the three W501A jsrt
//! findings: EvalScriptCache hashing/eviction, async_host min-deadline, and
//! stack-top refresh. No repo temp files.

use std::sync::{Arc, Mutex};
use std::time::Instant;

use jsrt::async_host::{AsyncCall, AsyncHostCalls};
use jsrt::runtime::Runtime;
use jsrt::snapshot::EvalScriptCache;

fn ns_per(total: std::time::Duration, n: usize) -> f64 {
    total.as_nanos() as f64 / n as f64
}

fn bench_eval_cache() {
    // 46 KB source shaped like load-document: comments + trivial expression.
    let mut src = String::with_capacity(46_000);
    src.push_str("/*");
    while src.len() < 45_900 {
        src.push_str("padding-padding-padding-padding-padding-");
    }
    src.push_str("*/ 1");
    let filename = "load-document";

    // Direct cache API: lookup/note_seen/insert each hash the source.
    let cache = EvalScriptCache::new();
    let n = 200usize;
    let t = Instant::now();
    for _ in 0..n {
        let _ = cache.lookup(&src, filename);
    }
    let lookup_ns = ns_per(t.elapsed(), n);
    let t = Instant::now();
    for _ in 0..n {
        let _ = cache.note_seen(&src, filename);
    }
    let note_ns = ns_per(t.elapsed(), n);
    let t = Instant::now();
    for _ in 0..n {
        cache.insert(&src, filename, vec![0u8; 64]);
    }
    let insert_ns = ns_per(t.elapsed(), n);

    // Real eval path: repeated 46 KB eval (cache hit after 2nd occurrence).
    let rt = Runtime::new().expect("runtime");
    let mut ctx = rt.new_context().expect("ctx");
    for _ in 0..3 {
        ctx.eval_value(&src, filename).expect("warm eval");
    }
    let n = 200usize;
    let t = Instant::now();
    for _ in 0..n {
        ctx.eval_value(&src, filename).expect("hit eval");
    }
    let eval_hit_ns = ns_per(t.elapsed(), n);

    // Thrash behavior: 20 distinct entries inserted into a 16-entry cache.
    let cache = EvalScriptCache::new();
    let sources: Vec<String> = (0..20)
        .map(|i| format!("/*{}*/ {}", i, "x".repeat(9000)))
        .collect();
    for (i, s) in sources.iter().enumerate() {
        cache.insert(s, &format!("f{i}.js"), vec![i as u8; 64]);
    }
    let kept_first = cache.lookup(&sources[0], "f0.js").is_some();
    let kept_last = cache.lookup(&sources[19], "f19.js").is_some();
    let kept_mid = cache.lookup(&sources[10], "f10.js").is_some();

    // Seen-set behavior: 70 distinct one-shot sources, then repeat #0.
    let cache = EvalScriptCache::new();
    for i in 0..70 {
        let s = format!("/*seen{}*/ {}", i, "y".repeat(9000));
        let _ = cache.note_seen(&s, &format!("s{i}.js"));
    }
    let repeat_first = cache.note_seen(&format!("/*seen0*/ {}", "y".repeat(9000)), "s0.js");

    println!(
        "EVAL_CACHE lookup_ns={:.1} note_seen_ns={:.1} insert_ns={:.1} eval_hit_ns={:.1} kept_first={} kept_mid={} kept_last={} repeat_first={}",
        lookup_ns, note_ns, insert_ns, eval_hit_ns, kept_first, kept_mid, kept_last, repeat_first
    );
}

fn bench_async_host(n: usize) {
    let calls = AsyncHostCalls::new();
    let held: Arc<Mutex<Vec<AsyncCall>>> = Arc::new(Mutex::new(Vec::new()));
    let held2 = held.clone();
    calls.register_handler("hold", move |call, _args| {
        held2.lock().unwrap().push(call);
        Ok(())
    });

    // Timed submit with N pending (future deadline).
    let t = Instant::now();
    let mut ids = Vec::with_capacity(n);
    for _ in 0..n {
        ids.push(calls.submit("hold", &[], 60_000).expect("submit"));
    }
    let submit_ns = ns_per(t.elapsed(), n);

    // Poll with N timed pending (deadline not yet expired).
    let t = Instant::now();
    let drained = calls.poll_async_host_calls();
    let poll_ns = t.elapsed().as_nanos() as f64;
    assert!(drained.is_empty());

    // Complete all N timed pending calls.
    let t = Instant::now();
    for id in &ids {
        assert!(calls.complete(*id, serde_json::Value::Null));
    }
    let complete_ns = ns_per(t.elapsed(), n);
    let _ = calls.poll_async_host_calls();
    held.lock().unwrap().clear();

    // Expiry path: N timed calls with 1 ms timeout, then poll after sleep.
    let t = Instant::now();
    for _ in 0..n {
        calls.submit("hold", &[], 1).expect("submit timed");
    }
    let submit_exp_ns = ns_per(t.elapsed(), n);
    std::thread::sleep(std::time::Duration::from_millis(5));
    let t = Instant::now();
    let expired = calls.poll_async_host_calls();
    let expire_poll_ns = t.elapsed().as_nanos() as f64;
    assert_eq!(expired.len(), n);
    let st = calls.stats();
    assert_eq!(
        st.submitted,
        st.completed + st.failed + st.cancelled + st.timed_out + st.pending as u64
    );
    println!(
        "ASYNC_HOST n={} submit_ns={:.1} poll_ns={:.1} complete_ns={:.1} submit_exp_ns={:.1} expire_poll_ns={:.1} timed_out={}",
        n, submit_ns, poll_ns, complete_ns, submit_exp_ns, expire_poll_ns, st.timed_out
    );
}

fn bench_stack_top() {
    let rt = Runtime::new().expect("runtime");
    let mut ctx = rt.new_context().expect("ctx");
    let n = 200_000usize;
    // Warm.
    for _ in 0..1000 {
        ctx.debug_refresh_stack_top();
    }
    let t = Instant::now();
    for _ in 0..n {
        ctx.debug_refresh_stack_top();
    }
    let refresh_ns = ns_per(t.elapsed(), n);

    // Small eval path (includes refresh + JS_Eval).
    let n = 20_000usize;
    for _ in 0..100 {
        ctx.eval_value("1", "tiny.js").expect("warm");
    }
    let t = Instant::now();
    for _ in 0..n {
        ctx.eval_value("1", "tiny.js").expect("tiny");
    }
    let eval_small_ns = ns_per(t.elapsed(), n);
    println!(
        "STACK_TOP refresh_ns={:.1} eval_small_ns={:.1}",
        refresh_ns, eval_small_ns
    );
}

fn main() {
    bench_eval_cache();
    bench_async_host(1_000);
    bench_async_host(10_000);
    bench_stack_top();
}
