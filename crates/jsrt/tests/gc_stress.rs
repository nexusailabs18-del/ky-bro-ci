//! GC heap-poison reproduction attempts (agent D).
//!
//! Background (crates/testkit/src/test262.rs, `RUNTIME_ROTATION_INTERVAL`):
//! the Test262 runner rotates to a fresh QuickJS runtime every 2,000 tests
//! because long-lived runtimes "accumulate atoms/shapes across thousands of
//! contexts and eventually trip QuickJS-NG GC assertions (`free_zero_refcount`,
//! `gc_obj_list` leaks at `JS_FreeRuntime`) on certain Proxy/ArrayBuffer heap
//! states". Rotated-out runtimes are `mem::forget`-leaked because
//! `JS_FreeRuntime` *aborts* on the poisoned heap.
//!
//! VERDICT (this investigation): **REPRODUCED and root-caused.** The poison
//! is not cumulative atom/shape accumulation — it is a per-trigger refcount
//! leak in `js_array_every` (`special_filter | special_TA`,
//! third_party/quickjs-ng/csrc/quickjs.c:40238-40253): when
//! `TypedArray.prototype.filter` on a **BigInt** TypedArray keeps values
//! that read back as `undefined` (buffer detached or shrunk mid-iteration),
//! the final `set` conversion throws and the `goto exception` path leaks the
//! species-created result array (`JSValue arr` is block-scoped inside the
//! `done:` `if`, so the `exception:` label cannot free it). One leaked
//! refcount-1 object per trigger; `JS_RunGC` cannot collect it (not a
//! cycle), so `JS_FreeRuntime`'s `assert(list_empty(&rt->gc_obj_list))`
//! aborts. Corpus census over a 1,044-file GC/Proxy/ArrayBuffer slice
//! (per-file isolation, one runtime each): exactly one file in the slice
//! leaks — `test/built-ins/TypedArray/prototype/filter/BigInt/callbackfn-detachbuffer-kept-undefined.js`
//! — plus its shrink sibling `callbackfn-shrink-kept-undefined.js` (outside
//! the slice, verified separately).
//!
//! Probes:
//!
//! 1. `single_context_20k_evals_with_periodic_gc` — the prescribed isolation
//!    pattern: ONE runtime + ONE context, 20k small evals mixing allocations
//!    (object graphs with cycles, arrays, strings, closures), `gc()` every
//!    100 evals. The runtime is dropped at the end so `JS_FreeRuntime` runs
//!    (its `assert(list_empty(&rt->gc_obj_list))` is the recorded symptom).
//!    Result: **no repro** (allocation churn alone does not poison).
//! 2. `test262_mirror_context_churn_proxy_arraybuffer` — faithful mirror of
//!    the runner's actual pattern: thousands of short-lived contexts on ONE
//!    runtime, each mixing Proxy traps (incl. revocable), ArrayBuffer
//!    detach, promise jobs, host-fn registration and closures; runtime
//!    dropped at the end. Result: **no repro** (synthetic Proxy/ArrayBuffer
//!    churn does not poison).
//! 3. `test262_corpus_slice_single_runtime_no_rotation` (opt-in: `GC_SLICE=1`)
//!    — the REAL corpus slice on ONE runtime, no rotation: **reproduces**
//!    (SIGABRT at JS_FreeRuntime). Bisection controls: `GC_SLICE_START` /
//!    `GC_SLICE_LIMIT` (file window), `GC_ISOLATE=1` (fresh runtime per
//!    file, pinpoints the leaker), `GC_SKIP=<rel,...>` (skip known leakers).
//! 4. `minimize_poison_case` (opt-in: `GC_MIN_CASE=<n>`) — the bisected case
//!    table; case 1 is the minimal 3-line repro. Verdicts in comments.
//!
//! Probes 3 and 4 abort the process by design (that IS the reproduction
//! signal), so they are opt-in and skipped by default to keep the suite
//! green.

use jsrt::{Runtime, runtime::RuntimeOptions};
use std::time::{Duration, Instant};

/// Mixed-allocation churn script. `iter` is interpolated so every eval
/// compiles distinct source (accumulating atoms/shapes, like the corpus).
fn churn_script(iter: usize) -> String {
    format!(
        r#"(function () {{
            var iter = {iter};
            var objs = [];
            for (var j = 0; j < 20; j++) {{
                objs.push({{ id: j, name: "n" + j, tags: ["a", "b"], meta: {{ k: j }} , next: null }});
            }}
            for (var j = 0; j < 19; j++) objs[j].next = objs[j + 1];
            objs[19].next = objs[0]; // cycle: exercises gc_free_cycles
            var closures = [];
            for (var j = 0; j < 10; j++) closures.push((function (k) {{ return function () {{ return k * 2; }}; }})(j));
            var s = 0;
            for (var j = 0; j < 10; j++) s += closures[j]();
            var strs = [];
            for (var j = 0; j < 10; j++) strs.push("str-" + j + "-" + "x".repeat(4) + "-" + iter);
            var arrs = [];
            for (var j = 0; j < 5; j++) arrs.push([j, j + 1, j + 2]);
            var re = new RegExp("iter-" + iter + "-(\\d+)");
            var m = re.exec("iter-" + iter + "-123");
            return [objs.length, s, strs.length, arrs.length, objs[0].next.next.id, m ? m[1] : "none", iter].join(":");
        }})()"#
    )
}

fn expected_churn(iter: usize) -> String {
    format!("20:90:10:5:2:123:{iter}")
}

/// (1) Prescribed isolation probe: one runtime + one context, 20k evals,
/// gc() every 100 evals, runtime dropped at the end.
#[test]
fn single_context_20k_evals_with_periodic_gc() {
    let rt = Runtime::new().expect("runtime");
    let mut ctx = rt.new_context().expect("context");

    let t0 = Instant::now();
    for i in 0..20_000usize {
        let out = ctx
            .eval_value(&churn_script(i), "churn.js")
            .unwrap_or_else(|e| panic!("eval {i} failed: {e}"));
        assert_eq!(out.to_display_string(), expected_churn(i), "checksum mismatch at {i}");
        if i % 100 == 0 {
            ctx.gc();
        }
    }
    ctx.gc();
    eprintln!("single_context_20k: 20000 evals + 200 gcs in {:?}", t0.elapsed());

    // Context drops first (JS_FreeContext), then the runtime drops
    // (JS_FreeRuntime → JS_RunGC + assert(list_empty(gc_obj_list))).
    drop(ctx);
    drop(rt);
    eprintln!("single_context_20k: runtime freed cleanly (no poison)");
}

/// (2) Test262-mirror probe: thousands of short-lived contexts on ONE
/// runtime, each mixing Proxy traps, ArrayBuffer detach, promise jobs,
/// host-fn registration and closures.
#[test]
fn test262_mirror_context_churn_proxy_arraybuffer() {
    // Mirror the runner's runtime options (can_block: true).
    let rt = Runtime::with_options(RuntimeOptions {
        can_block: true,
        ..RuntimeOptions::default()
    })
    .expect("runtime");

    let t0 = Instant::now();
    for i in 0..3_000usize {
        let mut ctx = rt.new_context().expect("context");

        // Host-fn registration per context (the runner registers $262.gc,
        // $262.detachArrayBuffer, print on every variant).
        ctx.register_fn("__probe_gc", 0, |c, _| {
            c.gc();
            Ok(serde_json::Value::Null)
        })
        .expect("register __probe_gc");

        // Proxy traps (incl. revocable) + ArrayBuffer detach + typed views.
        let out = ctx
            .eval_value(
                r#"(function () {
                    globalThis.__p = new Proxy({ a: 1, b: 2 }, {
                        get(t, k, r) { return k === "a" ? 42 : Reflect.get(t, k, r); },
                        set(t, k, v, r) { t[k] = v; return true; },
                        has(t, k) { return k in t; },
                        deleteProperty(t, k) { delete t[k]; return true; },
                        ownKeys(t) { return Reflect.ownKeys(t); },
                        getOwnPropertyDescriptor(t, k) { return Reflect.getOwnPropertyDescriptor(t, k); },
                        defineProperty(t, k, d) { return Reflect.defineProperty(t, k, d); },
                    });
                    globalThis.__rp = Proxy.revocable({ x: 1 }, { get(t, k) { return 7; } });
                    globalThis.__rp.revoke();
                    globalThis.__ab = new ArrayBuffer(1024);
                    globalThis.__view = new Uint8Array(globalThis.__ab);
                    globalThis.__view[0] = 0x41;
                    globalThis.__jobRan = 0;
                    Promise.resolve().then(function () { globalThis.__jobRan++; });
                    Promise.resolve(1).then(function (v) { return v + 1; }).then(function (v) { globalThis.__jobRan += v; });
                    return "setup";
                })()"#,
                "proxy-setup.js",
            )
            .unwrap_or_else(|e| panic!("setup eval {i} failed: {e}"));
        assert_eq!(out.to_display_string(), "setup");
        // KYVELIX-W69-FIX: drop the value before the context (see below).
        drop(out);

        // Detach the ArrayBuffer through the host hook (recorded trigger path).
        let ab = ctx.eval_value("globalThis.__ab", "ab.js").expect("ab eval");
        ctx.detach_array_buffer(&ab);
        drop(ab);

        let out = ctx
            .eval_value(
                r#"(function () {
                    var results = [];
                    results.push(__p.a);                                   // 42 via trap
                    __p.c = 3;
                    results.push(__p.c);                                   // 3
                    results.push("a" in __p);                              // true
                    results.push(Object.keys(__p).join(","));              // a,b,c
                    var caught = "none";
                    try { __rp.proxy.x; } catch (e) { caught = e.name; }   // TypeError after revoke
                    results.push(caught);
                    var viewLen = "none";
                    try { viewLen = String(new Uint8Array(globalThis.__ab).length); } catch (e) { viewLen = "caught:" + e.name; }
                    results.push(viewLen);                                 // TypeError: ctor on detached buffer
                    results.push(__probe_gc() === undefined || true);      // host fn roundtrip
                    return results.join("|");
                })()"#,
                "proxy-exercise.js",
            )
            .unwrap_or_else(|e| panic!("exercise eval {i} failed: {e}"));
        assert_eq!(
            out.to_display_string(),
            "42|3|true|a,b,c|TypeError|caught:TypeError|true",
            "proxy/arraybuffer semantics mismatch at {i}"
        );
        // KYVELIX-W272A: release the exercise value BEFORE the next
        // `let out` shadows it. A shadowed binding is not dropped at the
        // shadowing point — it lives to scope end, i.e. past `drop(ctx)`
        // below, which is exactly the W269A use-after-free (the W69-FIX
        // dropped only the final `out` and missed this one).
        drop(out);

        // Drain promise jobs (the runner's async path).
        let n = ctx.run_jobs().expect("run_jobs");
        assert_eq!(n, 3, "job count mismatch at {i}");
        let out = ctx
            .eval_value("String(__jobRan)", "job-check.js")
            .expect("job check");
        assert_eq!(out.to_display_string(), "3", "job result mismatch at {i}");

        // Per-context gc like $262.gc, then drop the context (the runner's
        // per-variant lifecycle).
        ctx.gc();
        // KYVELIX-W69-FIX: drop every JsValue BEFORE the context — a value
        // dropped after JS_FreeContext calls JS_FreeValue on freed memory
        // (ctx->rt reads as null → JS_FreeValueRT(rt=0x0) → SIGSEGV). The
        // shadowed `out` above lived to scope end and crashed context 0.
        drop(out);
        drop(ctx);

        if i % 500 == 0 {
            eprintln!("test262_mirror: {i}/3000 contexts ({:?} elapsed)", t0.elapsed());
        }
    }
    eprintln!("test262_mirror: 3000 contexts done in {:?}", t0.elapsed());

    // Drop the runtime: JS_FreeRuntime → JS_RunGC + gc_obj_list assertion.
    drop(rt);
    eprintln!("test262_mirror: runtime freed cleanly (no poison)");
}

// -------------------------------------------------------------------
// (3) Faithful Test262-runner replica over a focused slice of the REAL
//     vendored corpus (Proxy / ArrayBuffer / SharedArrayBuffer / WeakRef /
//     FinalizationRegistry / TypedArray-detach / Atomics-detach / gc-using
//     tests) on ONE runtime with NO rotation, runner-identical per-variant
//     lifecycle (fresh context, host fns incl. register_fn_js, prelude,
//     harness, body, async job drain). The runtime is dropped at the end:
//     a SIGABRT inside the vendored C = reproduction.
// -------------------------------------------------------------------

/// Corpus directories probed (GC/Proxy/ArrayBuffer-sensitive areas).
const CORPUS_DIRS: &[&str] = &[
    "test/built-ins/Proxy",
    "test/built-ins/ArrayBuffer",
    "test/built-ins/SharedArrayBuffer",
    "test/built-ins/WeakRef",
    "test/built-ins/FinalizationRegistry",
];

/// Runner-equivalent prelude: $262 + $DONE + the String.prototype Proxy
/// shim (the Proxy-heavy part of the runner's prelude).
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
  __shimStringMethod('split', 1, String.prototype.split);
})();
"#;

/// Minimal frontmatter view (runner-equivalent fields only).
struct Frontmatter {
    flags: Vec<String>,
    includes: Vec<String>,
    negative_phase: Option<String>,
    negative_type: Option<String>,
}

impl Frontmatter {
    fn parse(src: &str) -> Self {
        let mut fm = Frontmatter {
            flags: Vec::new(),
            includes: Vec::new(),
            negative_phase: None,
            negative_type: None,
        };
        let Some(start) = src.find("/*---") else { return fm };
        let Some(end) = src[start..].find("---*/") else { return fm };
        let block = &src[start + 5..start + end];
        let mut in_negative = false;
        for line in block.lines() {
            let line = line.trim();
            if let Some(rest) = line.strip_prefix("flags:") {
                fm.flags = parse_yaml_list(rest);
            } else if let Some(rest) = line.strip_prefix("includes:") {
                fm.includes = parse_yaml_list(rest);
            } else if line.starts_with("negative:") {
                in_negative = true;
            } else if in_negative {
                if let Some(rest) = line.strip_prefix("phase:") {
                    fm.negative_phase = Some(rest.trim().to_string());
                } else if let Some(rest) = line.strip_prefix("type:") {
                    fm.negative_type = Some(rest.trim().to_string());
                }
            }
        }
        fm
    }

    fn has_flag(&self, f: &str) -> bool {
        self.flags.iter().any(|x| x == f)
    }
}

fn parse_yaml_list(rest: &str) -> Vec<String> {
    let inner = rest.trim().trim_start_matches('[').trim_end_matches(']');
    inner
        .split(',')
        .map(|s| s.trim().trim_matches('"').trim_matches('\'').to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

fn collect_js_files(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for e in entries.flatten() {
        let p = e.path();
        if p.is_dir() {
            collect_js_files(&p, out);
        } else if p.extension().map(|x| x == "js").unwrap_or(false) {
            out.push(p);
        }
    }
}

/// Minimization case table (bisected from the corpus repro). Verdicts:
/// 0 ABORT (full test shape) · 1 ABORT (minimal repro) · 2 clean (non-BigInt)
/// · 3 ABORT (uncaught variant) · 4 clean (detach alone) · 5 clean (no kept
/// values) · 6 clean (no detach) · 7 clean (map path) · 8 clean (single
/// element) · 9 clean (ToBigInt throw alone) · 10 clean (detach on last
/// callback) · 11 ABORT (BigUint64Array) · 12 ABORT (+gc before free) ·
/// 13 clean (keep only defined) · 14 ABORT (shrink variant) · 15 clean
/// (non-BigInt shrink).
///
/// Opt-in via `GC_MIN_CASE=<n>` (one case) — aborts the process by design.
#[test]
fn minimize_poison_case() {
    let Ok(sel) = std::env::var("GC_MIN_CASE") else {
        eprintln!("minimize_poison_case: opt-in via GC_MIN_CASE=<case>");
        return;
    };
    let cases: Vec<(&str, &str)> = vec![
        (
            "0-full-test-shape",
            r#"
            var sample = new BigInt64Array([1n, 2n, 3n]);
            var calls = 0;
            try {
              sample.filter(function (value, index, array) {
                calls++;
                if (calls === 1) __t262_detach(sample.buffer);
                return true;
              });
            } catch (e) {}
            "#,
        ),
        (
            "1-minimal-bigint-filter-detach",
            r#"
            var sample = new BigInt64Array([1n, 2n, 3n]);
            try {
              sample.filter(function (v, i, a) { if (i === 0) __t262_detach(sample.buffer); return true; });
            } catch (e) {}
            "#,
        ),
        (
            "2-minimal-uint8-filter-detach",
            r#"
            var sample = new Uint8Array([1, 2, 3]);
            try {
              sample.filter(function (v, i, a) { if (i === 0) __t262_detach(sample.buffer); return true; });
            } catch (e) {}
            "#,
        ),
        (
            "3-no-trycatch-bigint",
            r#"
            var sample = new BigInt64Array([1n, 2n, 3n]);
            sample.filter(function (v, i, a) { if (i === 0) __t262_detach(sample.buffer); return true; });
            "#,
        ),
        (
            "4-detach-only",
            r#"
            var sample = new BigInt64Array([1n, 2n, 3n]);
            __t262_detach(sample.buffer);
            "#,
        ),
        (
            "5-filter-return-false",
            r#"
            var sample = new BigInt64Array([1n, 2n, 3n]);
            try {
              sample.filter(function (v, i, a) { if (i === 0) __t262_detach(sample.buffer); return false; });
            } catch (e) {}
            "#,
        ),
        (
            "6-filter-no-detach",
            r#"
            var sample = new BigInt64Array([1n, 2n, 3n]);
            sample.filter(function (v) { return true; });
            "#,
        ),
        (
            "7-detach-in-map",
            r#"
            var sample = new BigInt64Array([1n, 2n, 3n]);
            try {
              sample.map(function (v, i, a) { if (i === 0) __t262_detach(sample.buffer); return v; });
            } catch (e) {}
            "#,
        ),
        (
            "8-single-element-bigint-filter-detach",
            r#"
            var sample = new BigInt64Array([1n]);
            try {
              sample.filter(function (v, i, a) { __t262_detach(sample.buffer); return true; });
            } catch (e) {}
            "#,
        ),
        (
            "9-bigint-of-undefined",
            r#"
            try { BigInt(undefined); } catch (e) {}
            "#,
        ),
        (
            "10-detach-on-last-callback",
            r#"
            var sample = new BigInt64Array([1n, 2n, 3n]);
            try {
              sample.filter(function (v, i, a) { if (i === 2) __t262_detach(sample.buffer); return true; });
            } catch (e) {}
            "#,
        ),
        (
            "11-biguint64-filter-detach",
            r#"
            var sample = new BigUint64Array([1n, 2n, 3n]);
            try {
              sample.filter(function (v, i, a) { if (i === 0) __t262_detach(sample.buffer); return true; });
            } catch (e) {}
            "#,
        ),
        (
            "12-case1-plus-gc-before-free",
            r#"
            var sample = new BigInt64Array([1n, 2n, 3n]);
            try {
              sample.filter(function (v, i, a) { if (i === 0) __t262_detach(sample.buffer); return true; });
            } catch (e) {}
            "#,
        ),
        (
            "13-keep-only-defined-no-throw",
            r#"
            var sample = new BigInt64Array([1n, 2n, 3n]);
            try {
              sample.filter(function (v, i, a) { if (i === 0) __t262_detach(sample.buffer); return i === 0; });
            } catch (e) {}
            "#,
        ),
        (
            "14-shrink-kept-undefined-bigint",
            r#"
            var buffer = new ArrayBuffer(24, { maxByteLength: 24 });
            var sample = new BigInt64Array(buffer);
            sample[0] = 1n; sample[1] = 2n; sample[2] = 3n;
            try {
              sample.filter(function (v, i, a) { if (i === 0) buffer.resize(8); return true; });
            } catch (e) {}
            "#,
        ),
        (
            "15-shrink-kept-undefined-uint8",
            r#"
            var buffer = new ArrayBuffer(3, { maxByteLength: 3 });
            var sample = new Uint8Array(buffer);
            sample[0] = 1; sample[1] = 2; sample[2] = 3;
            try {
              sample.filter(function (v, i, a) { if (i === 0) buffer.resize(1); return true; });
            } catch (e) {}
            "#,
        ),
    ];

    let only: Option<usize> = sel.parse().ok();
    for (idx, (name, src)) in cases.iter().enumerate() {
        if let Some(o) = only {
            if o != idx {
                continue;
            }
        }
        let rt = Runtime::new().expect("runtime");
        let mut ctx = rt.new_context().expect("context");
        ctx.register_fn("__t262_detach", 1, |c, args| {
            if let Some(v) = args.first() {
                c.detach_array_buffer(v);
            }
            Ok(serde_json::Value::Null)
        })
        .expect("register");
        let _ = ctx.eval_value(src, "case.js");
        if name.contains("gc-before-free") {
            eprintln!("MIN-CASE {idx}: running gc() before free...");
            ctx.gc();
        }
        drop(ctx);
        eprintln!("MIN-CASE {idx} ({name}): freeing runtime...");
        drop(rt);
        eprintln!("MIN-CASE {idx} ({name}): clean");
    }
}

#[test]
fn test262_corpus_slice_single_runtime_no_rotation() {
    // Opt-in: this probe reproduces the poison (SIGABRT) by design.
    if std::env::var("GC_SLICE").is_err() {
        eprintln!("corpus slice probe: opt-in via GC_SLICE=1");
        return;
    }
    let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let root = manifest.join("../../third_party/test262");
    if !root.join("harness/sta.js").exists() {
        eprintln!("corpus not vendored — skipping");
        return;
    }

    // Focused slice: GC/Proxy/ArrayBuffer-sensitive dirs + every corpus
    // file mentioning detachArrayBuffer or $262.gc.
    let mut files: Vec<std::path::PathBuf> = Vec::new();
    for d in CORPUS_DIRS {
        collect_js_files(&root.join(d), &mut files);
    }
    let mut all: Vec<std::path::PathBuf> = Vec::new();
    collect_js_files(&root.join("test"), &mut all);
    for f in &all {
        let Ok(src) = std::fs::read_to_string(f) else { continue };
        if src.contains("detachArrayBuffer") || src.contains("$262.gc") {
            files.push(f.clone());
        }
    }
    files.sort();
    files.dedup();

    // Bisection controls (env): GC_SLICE_START (file offset) and
    // GC_SLICE_LIMIT (max files). Default: the whole slice.
    let start: usize = std::env::var("GC_SLICE_START")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let limit: usize = std::env::var("GC_SLICE_LIMIT")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(files.len());
    let files: Vec<_> = files
        .into_iter()
        .skip(start)
        .take(limit)
        .collect();
    eprintln!(
        "corpus slice: {} files (start={start}, limit={limit})",
        files.len()
    );

    let harness = |name: &str| std::fs::read_to_string(root.join("harness").join(name)).ok();

    // Census mode (GC_ISOLATE=1): a FRESH runtime per file, so an abort
    // pinpoints the individual leaking corpus file. GC_SKIP=<rel,...> skips
    // already-identified leakers.
    let isolate = std::env::var("GC_ISOLATE").is_ok();
    let skip: Vec<String> = std::env::var("GC_SKIP")
        .ok()
        .map(|s| s.split(',').map(|x| x.trim().to_string()).collect())
        .unwrap_or_default();

    // ONE runtime for the whole slice — no rotation (the runner rotates
    // every 2,000 tests; that workaround is exactly what we disable).
    // In census mode a fresh runtime per file instead.
    let mut rt: Option<Runtime> = Some(
        Runtime::with_options(RuntimeOptions {
            can_block: true,
            ..RuntimeOptions::default()
        })
        .expect("runtime"),
    );

    let t0 = Instant::now();
    let mut variants_run = 0usize;
    let mut evals_ok = 0usize;
    let mut evals_err = 0usize;

    'outer: for (i, path) in files.iter().enumerate() {
        let Ok(src) = std::fs::read_to_string(path) else { continue };
        let rel = path
            .strip_prefix(&root)
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        let fm = Frontmatter::parse(&src);
        if files.len() <= 8 {
            eprintln!("corpus slice file: {rel}");
        }

        // Runner-equivalent skips.
        if rel.starts_with("test/intl402/") || fm.has_flag("module") || fm.has_flag("CanBlock") {
            continue;
        }
        if src.contains("$262.createRealm") || src.contains("$262.agent") || src.contains("IsHTMLDDA") {
            continue;
        }
        if skip.iter().any(|s| s == &rel) {
            continue;
        }
        if isolate {
            rt = Some(
                Runtime::with_options(RuntimeOptions {
                    can_block: true,
                    ..RuntimeOptions::default()
                })
                .expect("runtime"),
            );
        }
        // Harness availability (sta.js + assert.js always; includes on demand).
        let Some(sta) = harness("sta.js") else { continue };
        let Some(assert) = harness("assert.js") else { continue };
        let mut harness_srcs = vec![sta, assert];
        let mut missing = false;
        for inc in &fm.includes {
            if inc == "doneprintHandle.js" {
                continue;
            }
            match harness(inc) {
                Some(s) => harness_srcs.push(s),
                None => {
                    missing = true;
                    break;
                }
            }
        }
        if missing {
            continue;
        }

        let variants: Vec<&str> = if fm.has_flag("raw") {
            vec!["raw"]
        } else if fm.has_flag("onlyStrict") {
            vec!["strict"]
        } else if fm.has_flag("noStrict") {
            vec!["sloppy"]
        } else {
            vec!["sloppy", "strict"]
        };

        for variant in variants {
            let mut ctx = match rt.as_ref().expect("runtime").new_context() {
                Ok(c) => c,
                Err(e) => panic!("context create failed at {rel}: {e}"),
            };

            // Host fns (runner-equivalent).
            let _ = ctx.register_fn("__t262_gc", 0, |c, _| {
                c.gc();
                Ok(serde_json::Value::Null)
            });
            let _ = ctx.register_fn("__t262_detach", 1, |c, args| {
                if let Some(v) = args.first() {
                    c.detach_array_buffer(v);
                }
                Ok(serde_json::Value::Null)
            });
            let _ = ctx.register_fn("print", 1, |_c, _| Ok(serde_json::Value::Null));
            let _ = ctx.register_fn_js("__t262_evalScript", 1, |c, args| {
                let s = args
                    .first()
                    .map(|v| v.to_display_string())
                    .unwrap_or_default();
                match c.eval_value_or_pending(&s, "evalScript.js") {
                    Ok(v) => Ok(v),
                    Err(()) => Err(jsrt::HostJsError::Pending),
                }
            });

            // Phases: prelude, harness, body (strict directive for strict).
            for phase in std::iter::once(PRELUDE).chain(harness_srcs.iter().map(|s| s.as_str())) {
                match ctx.eval_value_with_timeout(phase, "phase.js", Duration::from_secs(5)) {
                    Ok(_) => evals_ok += 1,
                    Err(_) => evals_err += 1,
                }
            }
            let body = if variant == "strict" {
                format!("\"use strict\";\n{src}")
            } else {
                src.clone()
            };
            match ctx.eval_value_with_timeout(&body, &rel, Duration::from_secs(5)) {
                Ok(_) => evals_ok += 1,
                Err(_) => evals_err += 1,
            }
            variants_run += 1;

            // Async drain (runner-equivalent; outcomes ignored).
            if fm.has_flag("async") {
                let _ = ctx.run_jobs();
            }

            drop(ctx);

            // Periodic runtime-wide GC to bound RSS (the corpus slice is
            // far larger than one rotation interval).
            if variants_run % 250 == 0 && !isolate {
                // Any context can drive a runtime-wide GC.
                if let Some(r) = rt.as_ref() {
                    if let Ok(gc_ctx) = r.new_context() {
                        gc_ctx.gc();
                    }
                }
                eprintln!(
                    "corpus slice: {variants_run} variants, {}/{} files ({:?} elapsed)",
                    i + 1,
                    files.len(),
                    t0.elapsed()
                );
            }
            // Safety valve: keep the probe bounded.
            if variants_run >= 6_000 {
                eprintln!("corpus slice: variant cap reached");
                break 'outer;
            }
        }

        // Census mode: free this file's runtime now; an abort here means
        // THIS file leaks gc_obj_list entries.
        if isolate {
            eprintln!("ISOLATE-LEAK-CHECK {rel}");
            rt = None;
        }
    }

    eprintln!(
        "corpus slice: {variants_run} variants ({evals_ok} ok / {evals_err} err evals) in {:?}",
        t0.elapsed()
    );

    // Drop the runtime: JS_FreeRuntime → JS_RunGC + gc_obj_list assertion.
    if let Some(r) = rt {
        drop(r);
    }
    eprintln!("corpus slice: runtime freed cleanly (no poison)");
}
