//! Test262 heap-corruption reproduction — SECOND path (agent C4).
//!
//! Background (crates/testkit/src/test262.rs, `RUNTIME_ROTATION_INTERVAL`):
//! the Test262 runner rotates to a fresh QuickJS runtime every 2,000 tests.
//! With one runtime for the whole 53,500-test corpus (single-runtime is now
//! the runner default; `--no-rotate` at the time) the run
//! died in `free_zero_refcount` (`csrc/quickjs.c:5704`,
//! `assert(p->ref_count == 0)`) — an object with a *resurrected* refcount is
//! sitting on the runtime's `gc_zero_ref_count_list` when `JS_RunGC` walks it.
//!
//! Wave-12 already fixed the first path (`js_array_every` TA-filter leak,
//! see `ta_filter_leak.rs`); that fix is compiled in and does NOT prevent
//! this crash.
//!
//! ## Investigation trail (deterministic, 4/4 per data point)
//!
//! Bisection of `kyvelix-test262 --max-tests N` (single runtime — the current
//! default; `--no-rotate` at the time), prefix of the sorted corpus:
//!
//! | N      | result                                   |
//! |--------|------------------------------------------|
//! | 12420  | clean                                    |
//! | 12421  | **CRASH** (SIGSEGV 139)                  |
//! | 12422  | **CRASH** (SIGSEGV 139)                  |
//! | 12424  | **CRASH** (SIGABRT 134, assert at 5704)  |
//! | 12428  | **CRASH** (SIGABRT 134)                  |
//! | 12435  | CRASH (139)                             |
//! | 12450  | CRASH (139)                             |
//! | 12480  | CRASH (134)                             |
//! | 12550  | CRASH (139)                             |
//! | 12700  | CRASH (139)                             |
//! | 13000  | CRASH (134)                             |
//! | 13500  | CRASH (139)                             |
//! | 15000  | CRASH (134)                             |
//! | 18000  | CRASH (139)                             |
//! | 25000  | CRASH (134)                             |
//! | 40000  | CRASH (139)                             |
//! | 53500  | CRASH (139) — full corpus                |
//!
//! The corruption is **silent** below the tripwire: every prefix ≤ 12420
//! completes cleanly (including `JS_FreeRuntime` at teardown), so a plain
//! prefix bisect only bounds the *manifestation* window, not the origin.
//! The manifestation window is 8 tests wide — corpus indices 12421..12428,
//! all `test/built-ins/Promise/all/S25.4.4.1_*`:
//!
//! ```text
//! 12421  Promise/all/S25.4.4.1_A2.3_T2.js   <-- first crash
//! 12422  Promise/all/S25.4.4.1_A2.3_T3.js
//! 12423  Promise/all/S25.4.4.1_A3.1_T1.js
//! 12424  Promise/all/S25.4.4.1_A3.1_T2.js
//! 12425  Promise/all/S25.4.4.1_A3.1_T3.js
//! 12426  Promise/all/S25.4.4.1_A4.1_T1.js
//! 12427  Promise/all/S25.4.4.1_A5.1_T1.js
//! 12428  Promise/all/S25.4.4.1_A7.1_T1.js
//! ```
//!
//! The tripwire test (12421) is:
//!
//! ```js
//! var arg = [];
//! Promise.all(arg).then(function (result) {
//!   assert.sameValue(result.length, 0, '...');
//! }).then($DONE, $DONE);
//! ```
//!
//! The runner evaluates every test in a **fresh context** on the shared
//! runtime (`run_test` → `runtime.new_context()`), drains promise jobs with
//! `run_jobs`, then drops the context. So the poisoning is per-context
//! teardown / job-queue state that survives into the runtime's GC lists.
//!
//! ## Probes
//!
//! 1. `promise_all_empty_context_churn` — faithful mirror of the runner's
//!    per-test lifecycle for the tripwire pattern, looped on ONE runtime
//!    (fresh context per iteration, `run_jobs` per iteration, periodic
//!    `gc()`), runtime dropped at the end so `JS_FreeRuntime`'s
//!    `assert(list_empty(&rt->gc_obj_list))` / `free_zero_refcount` is the
//!    signal. Iteration count via `PROMISE_STRESS_ITERS` (default 20,000).
//! 2. `promise_all_empty_single_context_churn` — same pattern but ONE
//!    long-lived context (isolates "context churn" from "pattern").
//! 3. `promise_reaction_chain_churn` — the `.then().then()` reaction-chain
//!    shape only, no `Promise.all`, to isolate which half of the pattern
//!    carries the poison.

use jsrt::{Runtime, runtime::RuntimeOptions};
use std::time::Instant;

/// Iterations for the context-churn probe (override with
/// `PROMISE_STRESS_ITERS`).
fn iters() -> usize {
    std::env::var("PROMISE_STRESS_ITERS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(20_000)
}

/// Mirror of the runner's per-test prelude: `$DONE` + the async-probe
/// state object, plus a minimal `assert.sameValue` (the real harness file
/// is `third_party/test262/test/harness/assert.js`; only this one assertion
/// is used by the tripwire test).
const HARNESS: &str = r#"
var __t262_async = { done: false, err: null };
function $DONE(err) {
  if (__t262_async.done) { __t262_async.err = new Error('$DONE() called multiple times'); return; }
  __t262_async.done = true;
  if (err) __t262_async.err = err;
}
var assert = {
  sameValue: function (a, b, msg) {
    if (a !== b) throw new Error('sameValue failed: ' + a + ' !== ' + b + ' (' + msg + ')');
  },
  notSameValue: function (a, b, msg) {
    if (a === b) throw new Error('notSameValue failed (' + msg + ')');
  }
};
"#;

/// The tripwire test body (test/built-ins/Promise/all/S25.4.4.1_A2.3_T2.js).
const TRIPWIRE_BODY: &str = r#"
var arg = [];
Promise.all(arg).then(function (result) {
  assert.sameValue(result.length, 0, 'The value of result.length is expected to be 0');
}).then($DONE, $DONE);
"#;

/// Verbatim copy of the runner's per-test prelude
/// (crates/testkit/src/test262.rs, `let prelude = r#"..."#`). Runs in EVERY
/// test's fresh context — 12,420+ times over the corpus. Creates 6 `Proxy`
/// shims on `String.prototype` plus a rebuilt
/// `Array.prototype[Symbol.unscopables]` per context.
const PRELUDE: &str = r#"
var __t262_async = { done: false, err: null };
function $DONE(err) {
  if (__t262_async.done) { __t262_async.err = new Test262Error('$DONE() called multiple times'); return; }
  __t262_async.done = true;
  if (err) __t262_async.err = err;
}
var $262 = {
  global: globalThis,
  gc: function() { __t262_gc(); },
  detachArrayBuffer: function(ab) { __t262_detach(ab); },
  evalScript: function(src) { return __t262_evalScript(src); },
  destroy: function() {},
  agent: {
    start: function() { throw new Test262Error('$262.agent not supported'); },
    broadcast: function() { throw new Test262Error('$262.agent not supported'); },
    getReport: function() { throw new Test262Error('$262.agent not supported'); },
    sleep: function() { throw new Test262Error('$262.agent not supported'); },
    report: function() { throw new Test262Error('$262.agent not supported'); },
    leaving: function() {}
  },
  createRealm: function() { throw new Test262Error('$262.createRealm not supported'); }
};
(function() {
  var __create = Object.create;
  var __Proxy = Proxy;
  var __defineProperty = Object.defineProperty;
  var __symToPrimitive = Symbol.toPrimitive;
  function __isPrimitive(v) {
    var t = typeof v;
    return t === 'string' || t === 'number' || t === 'boolean' ||
           t === 'bigint' || t === 'symbol';
  }
  function __shimStringMethod(name, arity, native) {
    var target = () => {};
    __defineProperty(target, 'length', { value: arity, writable: false, enumerable: false, configurable: true });
    __defineProperty(target, 'name', { value: name, writable: false, enumerable: false, configurable: true });
    var shim = new __Proxy(target, {
      apply: function(_t, thisArg, args) {
        var a0 = args[0], a1 = args[1];
        if (__isPrimitive(a0)) {
          var orig = a0;
          var w = __create(null);
          w[__symToPrimitive] = function() { return orig; };
          a0 = w;
        }
        return native.call(thisArg, a0, a1);
      }
    });
    __defineProperty(String.prototype, name, { value: shim, writable: true, enumerable: false, configurable: true });
  }
  __shimStringMethod('match', 1, String.prototype.match);
  __shimStringMethod('matchAll', 1, String.prototype.matchAll);
  __shimStringMethod('replace', 2, String.prototype.replace);
  __shimStringMethod('replaceAll', 2, String.prototype.replaceAll);
  __shimStringMethod('search', 1, String.prototype.search);
  __shimStringMethod('split', 2, String.prototype.split);
})();
(function() {
  var u = Array.prototype[Symbol.unscopables];
  if (u !== undefined && u.at === undefined) {
    var names = ['at', 'copyWithin', 'entries', 'fill', 'find', 'findIndex',
                 'findLast', 'findLastIndex', 'flat', 'flatMap', 'includes',
                 'keys', 'toReversed', 'toSorted', 'toSpliced', 'values'];
    var fresh = Object.create(null);
    for (var i = 0; i < names.length; i++) {
      Object.defineProperty(fresh, names[i], { value: true, writable: true, enumerable: true, configurable: true });
    }
    Object.defineProperty(Array.prototype, Symbol.unscopables, { value: fresh, writable: false, enumerable: false, configurable: true });
  }
})();
"#;

/// The runner's async probe (crates/testkit/src/test262.rs `async_probe`).
const ASYNC_PROBE: &str = r#"
if (__t262_async.err) throw __t262_async.err;
if (!__t262_async.done) throw new Error('async test did not call $DONE');
"#;

/// One runner-faithful test iteration: fresh context, harness, body,
/// `run_jobs`, probe, context dropped at the end of the scope.
fn run_one_iteration(rt: &Runtime, body: &str) {
    let mut ctx = rt.new_context().expect("context");
    ctx.eval_value(HARNESS, "harness.js")
        .unwrap_or_else(|e| panic!("harness eval failed: {e}"));
    ctx.eval_value(body, "test.js")
        .unwrap_or_else(|e| panic!("body eval failed: {e}"));
    ctx.run_jobs()
        .unwrap_or_else(|e| panic!("run_jobs failed: {e}"));
    ctx.eval_value(ASYNC_PROBE, "async-probe.js")
        .unwrap_or_else(|e| panic!("async probe failed: {e}"));
    // `ctx` drops here → JS_FreeContext, exactly like `run_test` returning.
}

/// (1) Runner-mirror probe: thousands of short-lived contexts on ONE
/// runtime, each running the tripwire pattern, periodic `gc()`.
#[test]
fn promise_all_empty_context_churn() {
    let n = iters();
    let rt = Runtime::with_options(RuntimeOptions {
        can_block: true,
        ..RuntimeOptions::default()
    })
    .expect("runtime");

    let t0 = Instant::now();
    for i in 0..n {
        run_one_iteration(&rt, TRIPWIRE_BODY);
        if i % 500 == 0 {
            rt.new_context().expect("gc context").gc();
        }
    }
    eprintln!(
        "promise_all_empty_context_churn: {n} iterations in {:?}",
        t0.elapsed()
    );

    // Runtime drops here → JS_FreeRuntime → JS_RunGC +
    // assert(list_empty(&rt->gc_obj_list)). A poisoned heap aborts here.
    drop(rt);
    eprintln!("promise_all_empty_context_churn: runtime freed cleanly (no poison)");
}

/// (2) Same pattern, ONE long-lived context — isolates context churn from
/// the pattern itself.
#[test]
fn promise_all_empty_single_context_churn() {
    let n = iters();
    let rt = Runtime::with_options(RuntimeOptions {
        can_block: true,
        ..RuntimeOptions::default()
    })
    .expect("runtime");
    let mut ctx = rt.new_context().expect("context");
    ctx.eval_value(HARNESS, "harness.js")
        .unwrap_or_else(|e| panic!("harness eval failed: {e}"));

    let t0 = Instant::now();
    for i in 0..n {
        // Re-establish the per-test globals the runner's fresh context
        // would give us (the runner re-evals the harness each time).
        ctx.eval_value(
            "var __t262_async = { done: false, err: null };",
            "reset.js",
        )
        .unwrap_or_else(|e| panic!("reset eval failed: {e}"));
        ctx.eval_value(TRIPWIRE_BODY, "test.js")
            .unwrap_or_else(|e| panic!("body eval failed: {e}"));
        ctx.run_jobs()
            .unwrap_or_else(|e| panic!("run_jobs failed: {e}"));
        ctx.eval_value(ASYNC_PROBE, "async-probe.js")
            .unwrap_or_else(|e| panic!("async probe failed: {e}"));
        if i % 500 == 0 {
            ctx.gc();
        }
    }
    ctx.gc();
    eprintln!(
        "promise_all_empty_single_context_churn: {n} iterations in {:?}",
        t0.elapsed()
    );

    drop(ctx);
    drop(rt);
    eprintln!("promise_all_empty_single_context_churn: runtime freed cleanly (no poison)");
}

/// (3) **Prelude-driven probe**: the runner's *verbatim* per-test prelude
/// (6 `Proxy` shims on `String.prototype` + rebuilt
/// `Array.prototype[Symbol.unscopables]`) evaluated in every fresh context,
/// followed by the tripwire body. Isolates the prelude as the poisoner:
/// probe 1 ran the identical context churn WITHOUT the prelude and was
/// clean over 20,000 iterations.
#[test]
fn prelude_context_churn() {
    let n = iters();
    let rt = Runtime::with_options(RuntimeOptions {
        can_block: true,
        ..RuntimeOptions::default()
    })
    .expect("runtime");

    let t0 = Instant::now();
    for i in 0..n {
        let mut ctx = rt.new_context().expect("context");
        ctx.eval_value(PRELUDE, "prelude.js")
            .unwrap_or_else(|e| panic!("prelude eval failed: {e}"));
        ctx.eval_value(HARNESS, "harness.js")
            .unwrap_or_else(|e| panic!("harness eval failed: {e}"));
        ctx.eval_value(TRIPWIRE_BODY, "test.js")
            .unwrap_or_else(|e| panic!("body eval failed: {e}"));
        ctx.run_jobs()
            .unwrap_or_else(|e| panic!("run_jobs failed: {e}"));
        ctx.eval_value(ASYNC_PROBE, "async-probe.js")
            .unwrap_or_else(|e| panic!("async probe failed: {e}"));
        if i % 500 == 0 {
            rt.new_context().expect("gc context").gc();
        }
    }
    eprintln!("prelude_context_churn: {n} iterations in {:?}", t0.elapsed());

    drop(rt);
    eprintln!("prelude_context_churn: runtime freed cleanly (no poison)");
}

/// (4b) Diagnostic: does a throwing async test leave pending jobs that
/// survive `JS_FreeContext`? Prints the observed job counts.
#[test]
fn diag_jobs_survive_context_free() {
    let rt = Runtime::with_options(RuntimeOptions {
        can_block: true,
        ..RuntimeOptions::default()
    })
    .expect("runtime");

    const THROWING_BODY: &str = r#"
Promise.resolve(1).then(function (v) { return v; });
Promise.reject(2).then(null, function (e) { return e; });
throw new Error('boom');
"#;

    let mut ctx = rt.new_context().expect("context");
    ctx.eval_value(PRELUDE, "prelude.js").expect("prelude");
    ctx.eval_value(HARNESS, "harness.js").expect("harness");
    let out = ctx.eval_value(THROWING_BODY, "test.js");
    eprintln!("diag: throwing body outcome is_err={}", out.is_err());
    // Drain from a *different* context to see what the throwing test left.
    let probe = rt.new_context().expect("probe context");
    let n = probe.run_jobs().expect("run_jobs");
    eprintln!("diag: jobs pending after the throwing test's context was still alive: {n}");
    // KYVELIX-W272A: release the JS handle before the context.
    drop(out);
    drop(ctx);
    drop(probe);

    // Now the real scenario: throw, free the context, then look again.
    let mut ctx = rt.new_context().expect("context");
    ctx.eval_value(PRELUDE, "prelude.js").expect("prelude");
    ctx.eval_value(HARNESS, "harness.js").expect("harness");
    let out = ctx.eval_value(THROWING_BODY, "test.js");
    assert!(out.is_err());
    // KYVELIX-W272A: release the JS handle before the context.
    drop(out);
    drop(ctx); // JS_FreeContext — does NOT drain rt->job_list
    let probe = rt.new_context().expect("probe context");
    let n = probe.run_jobs().expect("run_jobs");
    eprintln!("diag: jobs pending AFTER JS_FreeContext of the throwing test: {n}");
    drop(probe);

    drop(rt);
    eprintln!("diag: done");
}

/// (5) **Undrained-job / freed-context probe** — the prime root-cause
/// candidate.
///
/// `JS_EnqueueJob` (quickjs.c:1963) stores a **raw `JSContext *`** (no
/// refcount) and `js_dup`s its argv. `JS_FreeContext` never drains
/// `rt->job_list`; only `JS_FreeRuntime` does (quickjs.c:2095). So a job
/// left pending when its context is freed keeps dangling argv references.
///
/// The runner hits exactly this: `run_variant` early-returns on a thrown
/// test body (`outcome.map_err(|e| e.to_string())?`) **before**
/// `async_probe`/`run_jobs`, then `run_test` drops the context. Any async
/// test that enqueues a reaction job and then throws poisons the runtime.
///
/// This probe mirrors that: a "throwing" test that leaves a pending
/// `promise_reaction_job`, alternating with a clean async test whose
/// `run_jobs()` executes the stale job against the freed context.
#[test]
fn undrained_job_then_context_free() {
    let n = iters();
    let rt = Runtime::with_options(RuntimeOptions {
        can_block: true,
        ..RuntimeOptions::default()
    })
    .expect("runtime");

    // Enqueues a promise_reaction_job (promise already fulfilled), then
    // throws — the runner's `outcome.map_err(..)?` skips `run_jobs`.
    const THROWING_BODY: &str = r#"
Promise.resolve(1).then(function (v) { return v; });
Promise.reject(2).then(null, function (e) { return e; });
throw new Error('boom');
"#;

    let t0 = Instant::now();
    for i in 0..n {
        // Throwing test: leaves pending jobs, context dropped undrained.
        {
            let mut ctx = rt.new_context().expect("context");
            ctx.eval_value(PRELUDE, "prelude.js")
                .unwrap_or_else(|e| panic!("prelude eval failed: {e}"));
            ctx.eval_value(HARNESS, "harness.js")
                .unwrap_or_else(|e| panic!("harness eval failed: {e}"));
            let out = ctx.eval_value(THROWING_BODY, "test.js");
            assert!(out.is_err(), "throwing body should have thrown at {i}");
            // `ctx` drops here with jobs still pending — JS_FreeContext
            // does NOT drain rt->job_list.
        }
        // Clean async test: its run_jobs() executes the stale job against
        // the freed context (exactly what the next corpus test does).
        {
            let mut ctx = rt.new_context().expect("context");
            ctx.eval_value(PRELUDE, "prelude.js")
                .unwrap_or_else(|e| panic!("prelude eval failed: {e}"));
            ctx.eval_value(HARNESS, "harness.js")
                .unwrap_or_else(|e| panic!("harness eval failed: {e}"));
            ctx.eval_value(TRIPWIRE_BODY, "test.js")
                .unwrap_or_else(|e| panic!("body eval failed: {e}"));
            ctx.run_jobs()
                .unwrap_or_else(|e| panic!("run_jobs failed: {e}"));
            ctx.eval_value(ASYNC_PROBE, "async-probe.js")
                .unwrap_or_else(|e| panic!("async probe failed: {e}"));
        }
        if i % 500 == 0 {
            rt.new_context().expect("gc context").gc();
        }
    }
    eprintln!(
        "undrained_job_then_context_free: {n} iterations in {:?}",
        t0.elapsed()
    );

    drop(rt);
    eprintln!("undrained_job_then_context_free: runtime freed cleanly (no poison)");
}

/// (7) **Corpus-prefix mirror** — the bisect tool.
///
/// Faithful re-implementation of the runner's per-test lifecycle
/// (`Test262Runner::run_test` / `run_variant`) over a *prefix* of the sorted
/// corpus, followed by the tripwire test. This is the only way to test
/// "prefix N + tripwire" — the shipped CLI can truncate a prefix
/// (`--max-tests`) but cannot append the tripwire to a shorter prefix.
///
/// `CORPUS_PREFIX=N` runs corpus tests `1..=N` then the tripwire.
/// `CORPUS_PREFIX=0` runs the tripwire alone.
///
/// Fidelity notes (mirrors crates/testkit/src/test262.rs):
/// - runtime `can_block: true`
/// - one fresh context per *variant* (sloppy + strict for non-raw tests)
/// - 4 host fns registered per context
/// - prelude → `sta.js` + `assert.js` + `includes` → body → `run_jobs` →
///   async probe
/// - `run_jobs` is SKIPPED when the body throws (the runner's
///   `outcome.map_err(..)?` early-return) — this is load-bearing
/// - skip rules replicated (path prefixes, flags, features, source probes)
#[test]
fn corpus_prefix_mirror() {
    use std::path::{Path, PathBuf};

    let prefix: usize = std::env::var("CORPUS_PREFIX")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    // Force `JS_RunGC` every N corpus tests (0 = never). The corruption is
    // an *under-count* (premature free): `gc_decref_child`'s
    // `assert(p->ref_count > 0)` only fires when GC happens to walk the
    // stale child, so without forced GCs the manifestation is
    // allocation-timing dependent (observed flaky at the boundary).
    // Forcing GCs makes the boundary deterministic.
    let gc_every: usize = std::env::var("MIRROR_GC_EVERY")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    // Start offset into the sorted corpus (default 0). Lets the same number
    // of tests be drawn from a *different* window — distinguishes
    // "specific culprit tests" from "generic accumulation over N tests".
    let start: usize = std::env::var("CORPUS_START")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    // Skip the final tripwire — turns `drop(rt)` into a pure leak detector
    // (`JS_FreeRuntime`'s `assert(list_empty(&rt->gc_obj_list))`).
    let no_tripwire = std::env::var("NO_TRIPWIRE").is_ok();

    const SKIP_FEATURES: &[&str] = &[
        "Temporal", "ShadowRealm", "tail-call-optimization", "IsHTMLDDA",
        "dynamic-import", "import.meta", "import-assertions",
        "import-attributes", "module", "modules", "decorators",
        "Atomics.waitAsync", "explicit-resource-management", "await-dictionary",
        "joint-iteration", "iterator-chunking", "iterator-includes",
        "iterator-sequencing", "Iterator.prototype.join", "uint8array-base64",
        "immutable-arraybuffer", "upsert", "error-stack-accessor",
        "json-parse-with-source", "regexp-duplicate-named-groups",
        "regexp-modifiers", "legacy-regexp",
    ];
    const SKIP_PATH_PREFIXES: &[&str] = &["test/intl402/"];
    const SKIP_SOURCE_PROBES: &[&str] = &["$262.createRealm", "$262.agent", "IsHTMLDDA"];

    let root = PathBuf::from("../../third_party/test262");
    assert!(root.exists(), "test262 corpus not found at {}", root.display());

    // --- corpus enumeration (mirror of walk_tests + sort) ---
    fn walk(dir: &Path, root: &Path, out: &mut Vec<(String, PathBuf)>) {
        let Ok(rd) = std::fs::read_dir(dir) else { return };
        let mut entries: Vec<_> = rd.flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        for e in entries {
            let p = e.path();
            let name = e.file_name().to_string_lossy().to_string();
            if p.is_dir() {
                if name == "harness" || name == "tools" || name.starts_with('.') {
                    continue;
                }
                walk(&p, root, out);
            } else if p.extension().map_or(false, |x| x == "js") {
                if name.ends_with("_FIXTURE.js") {
                    continue;
                }
                let rel = p.strip_prefix(root).unwrap_or(&p).to_string_lossy().to_string();
                out.push((rel, p));
            }
        }
    }
    let mut corpus = Vec::new();
    walk(&root.join("test"), &root, &mut corpus);
    corpus.sort_by(|a, b| a.0.cmp(&b.0));
    eprintln!("mirror: corpus size {} (start={start}, prefix={prefix})", corpus.len());

    // --- frontmatter (mirror of parse_frontmatter, reduced to what the
    // control flow needs) ---
    #[derive(Default)]
    struct Fm {
        flags: std::collections::HashSet<String>,
        includes: Vec<String>,
        features: Vec<String>,
        neg_phase: Option<String>,
        neg_type: Option<String>,
    }
    fn parse_fm(src: &str) -> Fm {
        let mut fm = Fm::default();
        let content = src.replace("\r\n", "\n").replace('\r', "\n");
        let Some(start) = content.find("/*---") else { return fm };
        let Some(end) = content[start + 5..].find("---*/") else { return fm };
        let block = &content[start + 5..start + 5 + end];
        let mut section = String::new();
        for line in block.lines() {
            if line.trim().is_empty() {
                continue;
            }
            let indent = line.len() - line.trim_start().len();
            let t = line.trim();
            if indent == 0 {
                section = t.trim_end_matches(':').to_string();
                if let Some(v) = t.strip_prefix("flags:") {
                    for it in v.trim().trim_matches(|c| c == '[' || c == ']').split(',') {
                        let it = it.trim();
                        if !it.is_empty() {
                            fm.flags.insert(it.to_string());
                        }
                    }
                }
                continue;
            }
            let Some(rest) = t.strip_prefix("- ") else { continue };
            let rest = rest.trim();
            match section.as_str() {
                "includes" => fm.includes.push(rest.to_string()),
                "features" => fm.features.push(rest.to_string()),
                _ => {}
            }
        }
        // negative: { phase, type } — nested two-space keys
        for line in block.lines() {
            let t = line.trim();
            if let Some(v) = t.strip_prefix("phase:") {
                fm.neg_phase = Some(v.trim().to_string());
            }
            if let Some(v) = t.strip_prefix("type:") {
                fm.neg_type = Some(v.trim().to_string());
            }
        }
        fm
    }

    let harness_dir = root.join("harness");
    let mut harness_cache: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();
    let mut harness = |name: &str| -> Option<String> {
        if let Some(s) = harness_cache.get(name) {
            return Some(s.clone());
        }
        let s = std::fs::read_to_string(harness_dir.join(name)).ok()?;
        harness_cache.insert(name.to_string(), s.clone());
        Some(s)
    };

    let rt = Runtime::with_options(RuntimeOptions {
        can_block: true,
        ..RuntimeOptions::default()
    })
    .expect("runtime");

    let timeout = std::time::Duration::from_millis(10_000);

    // One runner-faithful variant execution in a fresh context.
    let mut run_variant = |rt: &Runtime,
                       prelude: &str,
                       body: &str,
                       filename: &str,
                       harness_names: &[&str],
                       is_async: bool,
                       neg: Option<(&str, &str)>,
                       timeout: std::time::Duration| {
        let mut ctx = rt.new_context().expect("context");
        ctx.register_fn("__t262_gc", 0, |c, _| {
            c.gc();
            Ok(serde_json::Value::Null)
        })
        .expect("register __t262_gc");
        ctx.register_fn("__t262_detach", 1, |c, args| {
            if let Some(v) = args.first() {
                c.detach_array_buffer(v);
            }
            Ok(serde_json::Value::Null)
        })
        .expect("register __t262_detach");
        ctx.register_fn("print", 1, |_c, _| Ok(serde_json::Value::Null))
            .expect("register print");
        ctx.register_fn_js("__t262_evalScript", 1, |c, args| {
            let src = args
                .first()
                .map(|v| v.to_display_string())
                .unwrap_or_default();
            match c.eval_value_or_pending(&src, "evalScript.js") {
                Ok(v) => Ok(v),
                Err(()) => Err(jsrt::HostJsError::Pending),
            }
        })
        .expect("register __t262_evalScript");

        // prelude
        let _ = ctx.eval_with_timeout(prelude, "prelude.js", timeout);
        // harness
        for name in harness_names {
            if *name == "doneprintHandle.js" {
                continue;
            }
            let Some(src) = harness(name) else { continue };
            let _ = ctx.eval_with_timeout(&src, name, timeout);
        }
        // body
        let outcome = ctx.eval_with_timeout(body, filename, timeout);
        // Control flow that decides whether run_jobs happens — must match
        // the runner exactly.
        match (neg, outcome.result.is_err()) {
            // Positive test, body threw: runner early-returns, NO run_jobs.
            (None, true) => return,
            // Negative non-runtime, body threw: runner returns Err, NO run_jobs.
            (Some((phase, _)), true) if phase != "runtime" => return,
            _ => {}
        }
        if is_async {
            let _ = ctx.run_jobs();
            let _ = ctx.eval_with_timeout(ASYNC_PROBE, "async-probe.js", timeout);
        }
    };

    let t0 = Instant::now();
    let mut ran = 0usize;
    for (rel, path) in corpus.iter().skip(start).take(prefix) {
        let Ok(src) = std::fs::read_to_string(path) else { continue };
        let fm = parse_fm(&src);
        // skip rules
        if SKIP_PATH_PREFIXES.iter().any(|p| rel.starts_with(p)) {
            continue;
        }
        if fm.flags.contains("module") || fm.flags.contains("CanBlock") || fm.flags.contains("CanBlockIsFalse") {
            continue;
        }
        if fm
            .features
            .iter()
            .any(|f| SKIP_FEATURES.contains(&f.as_str()) || f.starts_with("Intl"))
        {
            continue;
        }
        if SKIP_SOURCE_PROBES.iter().any(|p| src.contains(p)) {
            continue;
        }
        let raw = fm.flags.contains("raw");
        let variants: Vec<&str> = if raw {
            vec!["raw"]
        } else if fm.flags.contains("onlyStrict") {
            vec!["strict"]
        } else if fm.flags.contains("noStrict") {
            vec!["sloppy"]
        } else {
            vec!["sloppy", "strict"]
        };
        let mut names: Vec<&str> = vec!["sta.js", "assert.js"];
        for inc in &fm.includes {
            names.push(inc.as_str());
        }
        let is_async = fm.flags.contains("async");
        let neg = match (&fm.neg_phase, &fm.neg_type) {
            (Some(p), Some(t)) => Some((p.as_str(), t.as_str())),
            _ => None,
        };
        for variant in variants {
            let body = if variant == "strict" {
                format!("\"use strict\";\n{src}")
            } else {
                src.clone()
            };
            let prelude = if raw { "" } else { PRELUDE };
            let names: Vec<&str> = if raw { vec![] } else { names.clone() };
            run_variant(
                &rt,
                prelude,
                &body,
                rel,
                &names,
                is_async,
                neg,
                timeout,
            );
            ran += 1;
        }
        if gc_every > 0 && ran % gc_every == 0 {
            rt.new_context().expect("gc context").gc();
        }
    }
    eprintln!(
        "mirror: ran {ran} contexts over {prefix} corpus tests in {:?}",
        t0.elapsed()
    );

    // --- the tripwire ---
    if no_tripwire {
        drop(rt);
        eprintln!("mirror: no-tripwire mode — runtime freed cleanly (no leak)");
        return;
    }
    run_variant(
        &rt,
        PRELUDE,
        TRIPWIRE_BODY,
        "test/built-ins/Promise/all/S25.4.4.1_A2.3_T2.js",
        &["sta.js", "assert.js"],
        true,
        None,
        timeout,
    );
    eprintln!("mirror: tripwire completed");

    drop(rt);
    eprintln!("mirror: runtime freed cleanly (no poison)");
}

/// (8) **FinalizationRegistry self-registration probe** — the bisected
/// culprit test (`test/built-ins/FinalizationRegistry/prototype/register/
/// return-undefined-register-itself.js`, corpus index 6576) run in
/// isolation: fresh context per iteration on ONE runtime, periodic `gc()`.
///
/// The test registers the registry as its own weak target (and, in the
/// third call, as its own unregister token). `js_finrec_register` early
/// returns on `js_same_value(target, this_val)`, so no cell is created —
/// the interesting state is the registry object itself carrying a
/// self-referential shape while it is torn down.
const FINREC_SELF_REGISTER: &str = r#"
var fn = function() {};
var finalizationRegistry = new FinalizationRegistry(fn);
var holdings = {};
assert.sameValue(finalizationRegistry.register(finalizationRegistry), undefined, 'Register itself');
assert.sameValue(finalizationRegistry.register(finalizationRegistry, holdings), undefined, 'Register itself with holdings');
assert.sameValue(finalizationRegistry.register(finalizationRegistry, holdings, finalizationRegistry), undefined, 'Register itself with holdings and unregisterToken');
"#;

#[test]
fn finrec_self_register_churn() {
    let n = iters();
    let rt = Runtime::with_options(RuntimeOptions {
        can_block: true,
        ..RuntimeOptions::default()
    })
    .expect("runtime");

    let t0 = Instant::now();
    for i in 0..n {
        let mut ctx = rt.new_context().expect("context");
        ctx.eval_value(PRELUDE, "prelude.js")
            .unwrap_or_else(|e| panic!("prelude eval failed: {e}"));
        ctx.eval_value(HARNESS, "harness.js")
            .unwrap_or_else(|e| panic!("harness eval failed: {e}"));
        ctx.eval_value(FINREC_SELF_REGISTER, "test.js")
            .unwrap_or_else(|e| panic!("body eval failed: {e}"));
        if i % 500 == 0 {
            rt.new_context().expect("gc context").gc();
        }
    }
    eprintln!(
        "finrec_self_register_churn: {n} iterations in {:?}",
        t0.elapsed()
    );

    drop(rt);
    eprintln!("finrec_self_register_churn: runtime freed cleanly (no poison)");
}

/// (9) **Atom-accumulation amplifier probe.** The isolated finrec pattern
/// (probe 8, 50k iterations) does NOT reproduce, but the corpus config
/// `START=6576 PREFIX=6000` does. The one thing the corpus has that a
/// repeated-identical-script loop does not is **fresh atoms**: every test
/// file contributes new identifier/property strings, and QuickJS atoms are
/// per-runtime and only released at `JS_FreeRuntime`.
///
/// This probe runs the finrec self-register pattern in a fresh context per
/// iteration (as the runner does) *and* evals a unique-string script each
/// iteration so the runtime's atom table grows the way the corpus grows it.
#[test]
fn finrec_self_register_with_atom_growth() {
    let n = iters();
    let rt = Runtime::with_options(RuntimeOptions {
        can_block: true,
        ..RuntimeOptions::default()
    })
    .expect("runtime");

    let t0 = Instant::now();
    for i in 0..n {
        let mut ctx = rt.new_context().expect("context");
        ctx.eval_value(PRELUDE, "prelude.js")
            .unwrap_or_else(|e| panic!("prelude eval failed: {e}"));
        ctx.eval_value(HARNESS, "harness.js")
            .unwrap_or_else(|e| panic!("harness eval failed: {e}"));
        // Unique source per iteration → new atoms, like the corpus.
        let unique = format!(
            "var u{i} = {{ k{i}: 'v{i}', w{i}: [1,2,3] }}; \
             function f{i}(a{i}) {{ return a{i} + u{i}.k{i}; }} \
             f{i}({i});"
        );
        ctx.eval_value(&unique, "unique.js")
            .unwrap_or_else(|e| panic!("unique eval failed: {e}"));
        ctx.eval_value(FINREC_SELF_REGISTER, "test.js")
            .unwrap_or_else(|e| panic!("body eval failed: {e}"));
        if i % 500 == 0 {
            rt.new_context().expect("gc context").gc();
        }
    }
    eprintln!(
        "finrec_self_register_with_atom_growth: {n} iterations in {:?}",
        t0.elapsed()
    );

    drop(rt);
    eprintln!("finrec_self_register_with_atom_growth: runtime freed cleanly (no poison)");
}

/// (10) **Diagnostic: does the bisected culprit test leave pending jobs
/// after `JS_FreeContext`?**
///
/// The culprit is corpus index 6577 (1-based) —
/// `test/built-ins/FinalizationRegistry/prototype/register/
/// return-undefined-register-object.js` — which registers the SAME target
/// object three times (plus `fn` itself as a target).
///
/// `reset_weak_ref`'s `JS_WEAK_REF_KIND_FINALIZATION_REGISTRY_ENTRY` arm
/// enqueues a `js_finrec_job` guarded only by `!rt->in_free` — but
/// `JS_FreeContext` does NOT set `rt->in_free` (only `JS_FreeRuntime` does).
/// So context teardown enqueues cleanup jobs that outlive the context.
const FINREC_REGISTER_OBJECT: &str = r#"
var fn = function() {};
var finalizationRegistry = new FinalizationRegistry(fn);

var target = {};
assert.sameValue(finalizationRegistry.register(target), undefined, 'Register a target');
assert.sameValue(finalizationRegistry.register(target), undefined, 'Register the same target again');
assert.sameValue(finalizationRegistry.register(target), undefined, 'Register the same target again and again');

assert.sameValue(finalizationRegistry.register({}), undefined, 'Register other targets');

assert.sameValue(finalizationRegistry.register(target, undefined, {}), undefined, 'Register target with unregisterToken');
assert.sameValue(
  finalizationRegistry.register(target, undefined, target),
  undefined,
  'Register target with unregisterToken being the registered target'
);

assert.sameValue(finalizationRegistry.register(target, undefined, undefined), undefined, 'Register target with explicit undefined unregisterToken');

assert.sameValue(finalizationRegistry.register(fn), undefined, 'register the cleanup callback fn');
"#;

#[test]
fn diag_finrec_jobs_survive_context_free() {
    let rt = Runtime::with_options(RuntimeOptions {
        can_block: true,
        ..RuntimeOptions::default()
    })
    .expect("runtime");

    let mut ctx = rt.new_context().expect("context");
    ctx.eval_value(PRELUDE, "prelude.js").expect("prelude");
    ctx.eval_value(HARNESS, "harness.js").expect("harness");
    ctx.eval_value(FINREC_REGISTER_OBJECT, "test.js")
        .unwrap_or_else(|e| panic!("body eval failed: {e}"));
    // The runner never calls run_jobs for this (non-async) test.
    drop(ctx); // JS_FreeContext — does NOT drain rt->job_list

    let probe = rt.new_context().expect("probe context");
    let n = probe.run_jobs().expect("run_jobs");
    eprintln!("diag_finrec: jobs pending AFTER JS_FreeContext of the culprit test: {n}");
    drop(probe);

    drop(rt);
    eprintln!("diag_finrec: done");
}

/// (11) **Stale finrec-job execution probe.** The culprit test leaves one
/// `js_finrec_job` pending after `JS_FreeContext` (see probe 10). That job
/// carries `e->ctx` = the *torn-down* context and dup'd argv from it. The
/// runner's next test executes it via `run_jobs()`.
///
/// This probe mirrors that: culprit test (leaves a stale job) → next test's
/// `run_jobs()` executes it → repeat on ONE runtime with periodic `gc()`.
#[test]
fn stale_finrec_job_execution() {
    let n = iters();
    let rt = Runtime::with_options(RuntimeOptions {
        can_block: true,
        ..RuntimeOptions::default()
    })
    .expect("runtime");

    let t0 = Instant::now();
    for i in 0..n {
        // Culprit test: leaves a stale js_finrec_job, context dropped.
        {
            let mut ctx = rt.new_context().expect("context");
            ctx.eval_value(PRELUDE, "prelude.js")
                .unwrap_or_else(|e| panic!("prelude eval failed: {e}"));
            ctx.eval_value(HARNESS, "harness.js")
                .unwrap_or_else(|e| panic!("harness eval failed: {e}"));
            ctx.eval_value(FINREC_REGISTER_OBJECT, "test.js")
                .unwrap_or_else(|e| panic!("body eval failed: {e}"));
            // No run_jobs — the runner skips it for non-async tests.
        }
        // Next test: its run_jobs() executes the stale job.
        {
            let mut ctx = rt.new_context().expect("context");
            ctx.eval_value(PRELUDE, "prelude.js")
                .unwrap_or_else(|e| panic!("prelude eval failed: {e}"));
            ctx.eval_value(HARNESS, "harness.js")
                .unwrap_or_else(|e| panic!("harness eval failed: {e}"));
            ctx.eval_value(TRIPWIRE_BODY, "test.js")
                .unwrap_or_else(|e| panic!("body eval failed: {e}"));
            let jobs = ctx
                .run_jobs()
                .unwrap_or_else(|e| panic!("run_jobs failed: {e}"));
            if i < 3 {
                eprintln!("stale_finrec: iteration {i} executed {jobs} jobs");
            }
            ctx.eval_value(ASYNC_PROBE, "async-probe.js")
                .unwrap_or_else(|e| panic!("async probe failed: {e}"));
        }
        if i % 500 == 0 {
            rt.new_context().expect("gc context").gc();
        }
    }
    eprintln!("stale_finrec_job_execution: {n} iterations in {:?}", t0.elapsed());

    drop(rt);
    eprintln!("stale_finrec_job_execution: runtime freed cleanly (no poison)");
}

/// (12) Reaction-chain shape only (no `Promise.all`): isolates which half of
/// the tripwire pattern carries the poison.
#[test]
fn promise_reaction_chain_churn() {
    let n = iters();
    let rt = Runtime::with_options(RuntimeOptions {
        can_block: true,
        ..RuntimeOptions::default()
    })
    .expect("runtime");

    // NOTE: the chain must terminate in `.then($DONE, $DONE)` exactly like
    // the real tripwire (`Promise.all(arg).then(assert).then($DONE, $DONE)`).
    // The chain resolves (never rejects), so $DONE fires on the *fulfilment*
    // path with the assert handler's `undefined` return — `$DONE(undefined)`
    // is not an error, so `__t262_async.done` is set and the async probe
    // passes. Two earlier shapes were pre-existing TEST bugs, not heap
    // corruption: (a) `.then($DONE, $DONE)` directly on a handler returning
    // `v + 1` calls `$DONE(3)` and the probe rethrows the 3; (b) ending on
    // `.then(assert, $DONE)` never calls $DONE at all (the chain resolves),
    // so the probe throws "async test did not call $DONE". Neither touches
    // the finrec-job root cause; this probe is a clean control, not a repro.
    let body = r#"
var p = Promise.resolve(1);
p.then(function (v) { return v + 1; })
 .then(function (v) { return v + 1; })
 .then(function (v) { assert.sameValue(v, 3, 'reaction chain result'); })
 .then($DONE, $DONE);
"#;

    let t0 = Instant::now();
    for i in 0..n {
        run_one_iteration(&rt, body);
        if i % 500 == 0 {
            rt.new_context().expect("gc context").gc();
        }
    }
    eprintln!(
        "promise_reaction_chain_churn: {n} iterations in {:?}",
        t0.elapsed()
    );

    drop(rt);
    eprintln!("promise_reaction_chain_churn: runtime freed cleanly (no poison)");
}

// ---------------------------------------------------------------------------
// CONFIRMED ROOT CAUSE (agent C4) — stale `js_finrec_job` on `rt->job_list`
// ---------------------------------------------------------------------------
//
// `reset_weak_ref()`'s `JS_WEAK_REF_KIND_FINALIZATION_REGISTRY_ENTRY` arm
// (quickjs.c) enqueues a cleanup job for every collected finrec target:
//
//     JS_EnqueueJob(frd->ctx, js_finrec_job, 2, args);
//
// `frd->ctx` is the context that *constructed* the registry, and
// `JS_EnqueueJob` stores it as a **raw pointer with no refcount**
// (`e->ctx = ctx`). The guard in front of the enqueue is
//
//     if (!rt->in_free && (!JS_IsObject(fre->held_val) ||
//                          JS_IsLiveObject(rt, fre->held_val)))
//
// but `rt->in_free` is set only by `JS_FreeRuntime` — **never by
// `JS_FreeContext`**. So when a registry's target is collected as a
// side effect of tearing its own context down, the job is enqueued with
// `frd->ctx` pointing at the context that is *currently being freed*.
//
// `JS_FreeContext` never drains `rt->job_list` (only `JS_FreeRuntime`
// does), so the entry survives with a dangling `e->ctx`. The next test's
// `run_jobs()` then executes it:
//
//     JS_ExecutePendingJob -> js_finrec_job(e->ctx, ...) -> JS_Call(...)
//
// against freed `JSContext` memory. Two enqueue paths reach this:
//
//  * `free_object()` -> `reset_weak_ref()` — object targets, during
//    `free_zero_refcount` (gc_phase DECREF) or `gc_free_cycles`
//    (gc_phase REMOVE_CYCLES);
//  * `JS_FreeAtomStruct()` -> `reset_weak_ref()` — **symbol** targets
//    (`is_valid_weakref_target` accepts non-global symbols), with
//    gc_phase NONE.
//
// The Test262 runner hits this on every non-`async` FinalizationRegistry
// test: it evals the body, skips `run_jobs()` (the runner only drains
// jobs for `async` tests), and drops the context — so the finrec job
// enqueued during teardown outlives it. Over a single long-lived runtime
// the dangling `e->ctx` writes accumulate until a `free_zero_refcount`
// assertion or a wild dereference trips.

/// Non-`async` FinalizationRegistry test body: registers one object target
/// and one symbol target, then returns. The runner evals this, does NOT
/// call `run_jobs()`, and drops the context.
///
/// The targets MUST be strongly reachable (globals) so they survive the
/// eval and only die during `JS_FreeContext` — that is what makes
/// `reset_weak_ref` run *while the owning context is being torn down*.
/// Anonymous targets die during the eval instead, which enqueues the job
/// with a still-live `frd->ctx` and does not reproduce.
const FINREC_LEAKER_BODY: &str = r#"
var fr = new FinalizationRegistry(function (held) { return held; });
var t1 = {};
var s1 = Symbol('sym-target');
fr.register(t1);
fr.register(s1, 'held');
"#;

/// Runner-faithful churn: a "leaker" context (finrec targets die at
/// teardown, job left pending) alternating with a "drainer" context whose
/// `run_jobs()` executes the stale job. One runtime for the whole loop,
/// periodic `gc()`, runtime dropped at the end.
#[test]
fn finrec_stale_context_job_churn() {
    let n = iters();
    let rt = Runtime::with_options(RuntimeOptions {
        can_block: true,
        ..RuntimeOptions::default()
    })
    .expect("runtime");

    let t0 = Instant::now();
    for i in 0..n {
        // Leaker: no run_jobs — exactly like the runner's non-async path.
        {
            let mut ctx = rt.new_context().expect("context");
            ctx.eval_value(FINREC_LEAKER_BODY, "test.js")
                .unwrap_or_else(|e| panic!("leaker eval failed: {e}"));
            // `ctx` drops here with a js_finrec_job pending on rt->job_list
            // whose e->ctx is this (about-to-be-freed) context.
        }
        // Drainer: its run_jobs() executes the stale finrec job against
        // the freed context.
        {
            let mut ctx = rt.new_context().expect("context");
            ctx.eval_value("1 + 1;", "next.js")
                .unwrap_or_else(|e| panic!("drainer eval failed: {e}"));
            ctx.run_jobs()
                .unwrap_or_else(|e| panic!("run_jobs failed: {e}"));
        }
        if i % 500 == 0 {
            rt.new_context().expect("gc context").gc();
        }
    }
    eprintln!("finrec_stale_context_job_churn: {n} iterations in {:?}", t0.elapsed());

    drop(rt);
    eprintln!("finrec_stale_context_job_churn: runtime freed cleanly (no poison)");
}
