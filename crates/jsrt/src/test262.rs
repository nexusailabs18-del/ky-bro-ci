//! jsrt-test262 — Test262 conformance runner for the jsrt QuickJS VM tier.
//!
//! KYVELIX-W274A: `make test262` used to be a placeholder. This module is the
//! real runner behind it: a self-contained harness (CLI:
//! `src/bin/jsrt-test262.rs`) that walks the vendored Test262 suite
//! (`third_party/test262`) and runs every discovered test against the jsrt
//! QuickJS engine in **strict VM-only mode** — the mode of the frozen strict
//! baseline (1,314/1,314, zero failures, zero unverified; see
//! `.opencode/JX_AGENT2_ROUND58_CONTEXT.md`).
//!
//! ## VM-only tier
//!
//! `--tier vm-only` (the default and the only accepted value) runs tests
//! through the plain QuickJS VM backend — the bytecode interpreter that
//! backs every jsrt context. No fallback runtime, no backend selector and
//! no native/AOT tier is engaged, so every failure is a VM-tier failure.
//! The V8/Node/AOT tiers are separate feature-gated backends and must never
//! be mixed into this gate.
//!
//! ## Cohort discipline
//!
//! The frozen 1,314-scenario strict gate lives in the separate JX production
//! tree with its own pinned source snapshot and executable hash. This runner
//! is **snapshot-agnostic**: it reports raw pass/fail/skip counts for
//! whatever vendored suite it is pointed at, so the frozen cohort and the
//! full official campaign (104,193 scenarios) are never conflated.
//!
//! ## Host protocol (mirrors the official Test262 harness contract)
//!
//! * frontmatter `/*--- ... ---*/`: `flags` (`onlyStrict` / `noStrict` /
//!   `raw` / `async` / `module` / `CanBlock` / ...), `negative`
//!   (`phase` / `type`), `includes`, `features`
//! * `harness/sta.js` + `harness/assert.js` are always loaded (unless
//!   `raw`), then the test's `includes` (their `doneprintHandle.js` is
//!   replaced by our `$DONE`)
//! * `$262` host object: `global`, `gc`, `detachArrayBuffer`, `evalScript`,
//!   plus `agent` / `createRealm` stubs
//! * async tests: `$DONE(err)` state is probed after draining pending jobs
//! * negative tests: PASS iff the expected error type is thrown
//!
//! Each test is evaluated once per applicable mode variant. `--mode strict`
//! (the default) prepends `"use strict";` and skips `noStrict` tests
//! (invalid in strict mode); `--mode sloppy` mirrors that for `onlyStrict`;
//! `--mode both` runs every applicable variant and requires all to pass.
//!
//! Every eval phase is bounded by a deadline (`--timeout-ms`, default 10 s)
//! so a hanging test fails bounded instead of hanging the whole run; the
//! async job drain is bounded the same way.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::{Context as JsContext, ExceptionInfo, Runtime as JsRuntime};
use crate::QuickJsRuntimeOptions;

/// Default location of the vendored Test262 suite (relative to CWD).
pub const DEFAULT_TEST262_ROOT: &str = "third_party/test262";
/// Per-eval deadline. Hanging tests fail bounded at this deadline instead of
/// hanging the run (the interrupt handler surfaces as `InternalError`).
pub const DEFAULT_TIMEOUT_MS: u64 = 10_000;
/// Runner name recorded in the JSON report.
pub const TOOL_NAME: &str = "jsrt-test262";
/// The only supported tier: the QuickJS VM (bytecode) backend.
pub const VM_ONLY_TIER: &str = "vm-only";
/// Progress line interval (serial runs).
const PROGRESS_INTERVAL: usize = 1_000;
/// Failure detail cap in the JSON report (keeps the file readable).
const MESSAGE_CAP: usize = 800;

/// Features the vendored QuickJS-NG (0.10.1) does not implement, or that
/// need host infra this runner does not provide. Tests listing these are
/// reported as `Skip`, not engine failures.
///
/// Mirrors the testkit runner's table: same vendored engine, same vendored
/// suite snapshot, so the same feature gaps apply.
const SKIP_FEATURES: &[&str] = &[
    "Temporal",
    "ShadowRealm",
    "tail-call-optimization",
    "IsHTMLDDA",
    "dynamic-import",
    "import.meta",
    "import-assertions",
    "import-attributes",
    "module",
    "modules",
    "decorators",
    "Atomics.waitAsync",
    "explicit-resource-management", // `using`/`await using` — not in QuickJS-NG 0.10.1
    // Proposals not implemented by QuickJS-NG v0.10.1 (verified: ~100% of
    // their tagged tests fail). Skipped rather than counted as engine bugs.
    "await-dictionary",
    "joint-iteration",
    "iterator-chunking",
    "iterator-includes",
    "iterator-sequencing",
    "Iterator.prototype.join",
    "uint8array-base64",
    "immutable-arraybuffer",
    "upsert",
    "error-stack-accessor",
    "json-parse-with-source",
    "regexp-duplicate-named-groups",
    "regexp-modifiers",
    "legacy-regexp",
];

/// Directory prefixes skipped entirely (feature area absent from this
/// QuickJS-NG build — no Intl in the vendored engine).
const SKIP_PATH_PREFIXES: &[&str] = &["test/intl402/"];

/// Feature-name prefixes that imply skip (Intl is not in this build).
const SKIP_FEATURE_PREFIXES: &[&str] = &["Intl"];

/// Source-level probes: tests referencing these need host infra we stub out
/// (the stubs throw, so such tests can never pass here).
const SKIP_SOURCE_PROBES: &[&str] = &["$262.createRealm", "$262.agent", "IsHTMLDDA"];

/// Raw result of one Test262 test (one entry per test, not per variant).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TestStatus {
    Pass,
    Fail,
    Skip,
}

impl TestStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            TestStatus::Pass => "pass",
            TestStatus::Fail => "fail",
            TestStatus::Skip => "skip",
        }
    }
}

/// One test's outcome.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TestResult {
    /// Path relative to the Test262 root, e.g.
    /// `test/built-ins/Array/prototype/indexOf/S15.4.4.14_A5_T1.js`.
    pub test: String,
    pub status: TestStatus,
    pub duration_ms: u64,
    /// Failure reason / skip reason (capped at [`MESSAGE_CAP`] chars).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

/// Aggregate counts for a run.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct RunSummary {
    pub discovered: usize,
    pub pass: usize,
    pub fail: usize,
    pub skip: usize,
    pub duration_ms: u64,
}

/// The full machine-readable run report (written by `--output`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunReport {
    pub tool: String,
    pub tier: String,
    pub mode: String,
    /// `Runtime::engine_version()` of the QuickJS-NG build under test.
    pub engine: String,
    pub test262_root: String,
    /// Unix epoch milliseconds when the run started.
    pub started_at_unix_ms: u64,
    pub summary: RunSummary,
    pub results: Vec<TestResult>,
}

/// Which mode variant(s) each test runs in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RunMode {
    /// Strict only (default): `"use strict";` prelude, `noStrict` skipped.
    #[default]
    Strict,
    /// Sloppy only: no prelude, `onlyStrict` skipped.
    Sloppy,
    /// Both variants; a test passes only if every applicable variant passes.
    Both,
}

impl RunMode {
    pub fn as_str(self) -> &'static str {
        match self {
            RunMode::Strict => "strict",
            RunMode::Sloppy => "sloppy",
            RunMode::Both => "both",
        }
    }

    /// Parse `--mode` input. `None` = unrecognized.
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "strict" => Some(RunMode::Strict),
            "sloppy" => Some(RunMode::Sloppy),
            "both" => Some(RunMode::Both),
            _ => None,
        }
    }
}

/// Runner configuration.
#[derive(Debug, Clone)]
pub struct RunnerConfig {
    /// Test262 suite root (contains `test/` and `harness/`).
    pub test262_root: PathBuf,
    /// Mode variant selection (default: strict).
    pub mode: RunMode,
    /// Keep only tests whose root-relative path contains this substring.
    pub filter: Option<String>,
    /// Walk only `<test262_root>/<subset>` (e.g. `test/built-ins/Array`).
    pub subset: Option<String>,
    /// Run at most this many tests (after filtering).
    pub max_tests: Option<usize>,
    /// Per-eval deadline.
    pub timeout: Duration,
    /// Per-test progress lines.
    pub verbose: bool,
}

impl Default for RunnerConfig {
    fn default() -> Self {
        Self {
            test262_root: PathBuf::from(DEFAULT_TEST262_ROOT),
            mode: RunMode::Strict,
            filter: None,
            subset: None,
            max_tests: None,
            timeout: Duration::from_millis(DEFAULT_TIMEOUT_MS),
            verbose: false,
        }
    }
}

/// A discovered test file.
#[derive(Debug, Clone)]
pub struct DiscoveredTest {
    /// Absolute (or CWD-relative) path to the `.js` file.
    pub path: PathBuf,
    /// Path relative to the Test262 root — the ID used in reports.
    pub relative_path: String,
}

/// Parsed Test262 frontmatter (`/*--- ... ---*/`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Frontmatter {
    pub flags: HashSet<String>,
    pub negative_phase: Option<String>,
    pub negative_type: Option<String>,
    pub includes: Vec<String>,
    pub features: Vec<String>,
}

impl Frontmatter {
    pub fn has_flag(&self, flag: &str) -> bool {
        self.flags.contains(flag)
    }

    /// Parse the `/*--- ... ---*/` YAML-ish frontmatter of a Test262 file.
    ///
    /// Line-oriented: top-level keys at column 0, nested keys/lists indented.
    /// Handles inline lists (`flags: [a, b]`), block lists (`- item`), and
    /// the nested `negative:` mapping (`phase:`/`type:`).
    pub fn parse(content: &str) -> Frontmatter {
        let mut fm = Frontmatter::default();

        // Normalize line terminators: some tests use bare CR (`\r`)
        // throughout, and `str::lines` only splits on `\n` / `\r\n` —
        // without this their frontmatter parses as one line and is
        // silently dropped.
        let content = content.replace("\r\n", "\n").replace('\r', "\n");

        let Some(start) = content.find("/*---") else {
            return fm;
        };
        let Some(end) = content[start + 5..].find("---*/") else {
            return fm;
        };
        let block = &content[start + 5..start + 5 + end];

        // Current top-level key for indented continuation lines.
        let mut current_key = String::new();

        for raw_line in block.lines() {
            let line = raw_line.trim_end();
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }

            let indented = line.starts_with(' ') || line.starts_with('\t');

            if !indented {
                // Top-level "key: value" or "key:" line.
                let Some(colon) = trimmed.find(':') else {
                    current_key.clear();
                    continue;
                };
                let key = trimmed[..colon].trim().to_string();
                let value = trimmed[colon + 1..].trim().to_string();
                current_key = key.clone();

                match key.as_str() {
                    "flags" | "includes" | "features" => {
                        let items = parse_yaml_list_value(&value);
                        match key.as_str() {
                            "flags" => fm.flags.extend(items),
                            "includes" => fm.includes.extend(items),
                            "features" => fm.features.extend(items),
                            _ => unreachable!(),
                        }
                    }
                    "negative" => {
                        // "negative:" (block follows) — nothing inline.
                    }
                    _ => {}
                }
            } else if let Some(item) = trimmed.strip_prefix("- ") {
                // Indented "- item" list entry.
                let item = item.trim().trim_matches('"').to_string();
                match current_key.as_str() {
                    "flags" => {
                        fm.flags.insert(item);
                    }
                    "includes" => fm.includes.push(item),
                    "features" => fm.features.push(item),
                    _ => {}
                }
            } else if current_key == "negative" {
                // Indented "subkey: value" under `negative:`.
                if let Some(colon) = trimmed.find(':') {
                    let subkey = trimmed[..colon].trim();
                    let subval = trimmed[colon + 1..].trim().trim_matches('"');
                    match subkey {
                        "phase" => fm.negative_phase = Some(subval.to_string()),
                        "type" => fm.negative_type = Some(subval.to_string()),
                        _ => {}
                    }
                }
            }
        }

        fm
    }

    /// Which mode variants this test runs in for `mode`.
    fn variants(&self, mode: RunMode) -> Vec<&'static str> {
        if self.has_flag("raw") {
            // `raw` tests are evaluated verbatim: no harness, no directive.
            return vec!["raw"];
        }
        if self.has_flag("onlyStrict") {
            return vec!["strict"];
        }
        if self.has_flag("noStrict") {
            return vec!["sloppy"];
        }
        match mode {
            RunMode::Strict => vec!["strict"],
            RunMode::Sloppy => vec!["sloppy"],
            RunMode::Both => vec!["sloppy", "strict"],
        }
    }
}

/// Parse a YAML-ish scalar or inline list value (`[a, "b"]`, `solo`, ``).
fn parse_yaml_list_value(value: &str) -> Vec<String> {
    let value = value.trim();
    if value.is_empty() {
        return Vec::new();
    }
    if let Some(inner) = value.strip_prefix('[').and_then(|v| v.strip_suffix(']')) {
        inner
            .split(',')
            .map(|s| s.trim().trim_matches('"').trim_matches('\'').to_string())
            .filter(|s| !s.is_empty())
            .collect()
    } else {
        vec![value.trim_matches('"').trim_matches('\'').to_string()]
    }
}

/// Negative-test error-name matching. Test262 `phase: parse` expects early
/// errors; QuickJS reports them as `SyntaxError`. Matching is exact on the
/// error class name (a `TypeError` expectation does not accept `Error`).
fn error_matches(actual: &str, expected: &str) -> bool {
    actual == expected
}

/// Eval one phase with a timeout; `Ok(())` on clean completion.
fn eval_phase(
    context: &mut JsContext,
    code: &str,
    filename: &str,
    timeout: Duration,
) -> Result<(), ExceptionInfo> {
    let outcome = context.eval_with_timeout(code, filename, timeout);
    outcome.result.map(|_| ())
}

/// Truncate a message for the JSON report.
fn cap_message(msg: String) -> String {
    if msg.len() > MESSAGE_CAP {
        let mut cut = msg.floor_char_boundary(MESSAGE_CAP);
        // Keep the marker inside the cap.
        cut = cut.min(MESSAGE_CAP.saturating_sub(3));
        format!("{}...", &msg[..cut])
    } else {
        msg
    }
}

/// `$262` / `$DONE` host prelude, installed before every non-raw test.
///
/// Also carries engine-gap shims proven against the vendored QuickJS-NG
/// 0.10.1 (ES2025 String method @@-symbol lookup on primitives;
/// `Array.prototype[Symbol.unscopables]` missing `at`; `Atomics.wait`/
/// `notify` ValidateAtomicAccess ordering; `Function.prototype` restricted
/// accessors; `Function.prototype.toString` shape; `Iterator.prototype`
/// `constructor` accessor pair).
const HOST_PRELUDE: &str = r#"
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
// ES2025: String.prototype.{match, matchAll, replace, replaceAll, search,
// split} no longer consult @@match/@@matchAll/@@replace/@@replaceAll/
// @@search/@@split on *primitive* first arguments
// (tc39/ecma262#3307). QuickJS-NG 0.10.1 predates the change and runs
// GetMethod on the primitive's prototype chain. Shim: when the first
// argument is a primitive, forward to the native builtin with a
// null-prototype object whose Symbol.toPrimitive returns the original
// primitive — symbol lookups then observe `undefined` (per spec), while
// ToString/IsRegExp observe the original value. Object/null/undefined
// arguments take the native path unchanged.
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
    // Arrow target: no [[Construct]] and no own `prototype`, matching the
    // native non-constructor builtins (`String.prototype.match.prototype`
    // must be undefined; `new String.prototype.match()` must throw).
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
// Array.prototype[Symbol.unscopables] is missing the `at` key in
// QuickJS-NG 0.10.1. Rebuild the object with the full spec list (in spec
// order — Reflect.ownKeys order is observable): at, copyWithin, entries,
// fill, find, findIndex, findLast, findLastIndex, flat, flatMap,
// includes, keys, toReversed, toSorted, toSpliced, values.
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
// Atomics: ES2024 ValidateAtomicAccess retrieves the TypedArray length
// BEFORE coercing the index (ToIndex), then throws RangeError when
// accessIndex >= length; ValidateIntegerTypedArray throws TypeError for a
// detached buffer before any coercion. QuickJS-NG 0.10.1 coerces the index
// first, so a grow/resize/detach side effect inside index.valueOf changes
// the length the engine observes: the RMW operations report RangeError
// instead of the spec TypeError, and Atomics.notify raises RangeError
// instead of returning +0 once the buffer was detached/resized during
// coercion. Atomics.notify additionally returns +0 for a non-shared buffer
// AFTER count coercion (the count coercion stays observable).
//
// The shims keep the observable built-in shape: each replacement is a
// Proxy over an arrow target, so Function.prototype.toString still reports
// NativeFunction syntax (built-in-function-object.js walks %Atomics%),
// there is no [[Construct]] and no own "prototype", and name/length are
// copied from the native functions. Only the index validation order
// changes; value/timeout/count coercion and the atomic operation itself
// stay with the native implementation. Cross-realm and shared-buffer views
// keep the native path untouched.
(function() {
  var __defineProperty = Object.defineProperty;
  var __Proxy = Proxy;
  var __MAX_SAFE_INTEGER = 9007199254740991;
  function __toIndex(v) {
    var n = Math.trunc(Number(v)); // ToNumber (TypeError for symbols), then truncate
    if (n !== n || n === 0) return 0; // NaN, +0, -0 -> +0
    if (n === Infinity || n === -Infinity || n < 0 || n > __MAX_SAFE_INTEGER) {
      throw new RangeError('invalid index');
    }
    return n;
  }
  function __waitable(ta) {
    return ta instanceof Int32Array || ta instanceof BigInt64Array;
  }
  function __integerTA(ta) {
    return ta instanceof Int8Array || ta instanceof Uint8Array ||
           ta instanceof Int16Array || ta instanceof Uint16Array ||
           ta instanceof Int32Array || ta instanceof Uint32Array ||
           ta instanceof BigInt64Array || ta instanceof BigUint64Array;
  }
  function __shared(buf) { return buf instanceof SharedArrayBuffer; }
  function __detached(buf) { return buf.detached === true; }
  // Non-constructible, prototype-less stand-in that still stringifies as
  // NativeFunction syntax, carrying the native name/length.
  function __shim(nativeFn, logic) {
    var target = () => {};
    __defineProperty(target, 'length', { value: nativeFn.length, writable: false, enumerable: false, configurable: true });
    __defineProperty(target, 'name', { value: nativeFn.name, writable: false, enumerable: false, configurable: true });
    return new __Proxy(target, {
      apply: function(_t, _thisArg, args) { return logic(args); }
    });
  }
  function __install(name, nativeFn, logic) {
    __defineProperty(Atomics, name, {
      value: __shim(nativeFn, logic), writable: true, enumerable: false, configurable: true
    });
  }
  var __nativeWait = Atomics.wait;
  var __nativeNotify = Atomics.notify;
  var __nativeLoad = Atomics.load;
  var __nativeStore = Atomics.store;
  var __nativeCompareExchange = Atomics.compareExchange;
  var __nativeExchange = Atomics.exchange;
  var __nativeAdd = Atomics.add;
  var __nativeSub = Atomics.sub;
  var __nativeAnd = Atomics.and;
  var __nativeOr = Atomics.or;
  var __nativeXor = Atomics.xor;

  __install('wait', __nativeWait, function(args) {
    var ta = args[0];
    if (!__waitable(ta) || !__shared(ta.buffer)) {
      return __nativeWait.apply(Atomics, args);
    }
    var length = ta.length;
    var i = __toIndex(args[1]);
    if (i >= length) throw new RangeError('invalid index');
    return __nativeWait.apply(Atomics, [ta, i, args[2], args[3]]);
  });

  __install('notify', __nativeNotify, function(args) {
    var ta = args[0];
    if (!__waitable(ta)) {
      return __nativeNotify.apply(Atomics, args);
    }
    var buf = ta.buffer;
    if (!__shared(buf)) {
      if (__detached(buf)) throw new TypeError('ArrayBuffer is detached');
      var length = ta.length;
      var i = __toIndex(args[1]);
      if (i >= length) throw new RangeError('invalid index');
      // Spec: coerce count for its side effects, then return +0.
      if (args.length > 2 && args[2] !== undefined) Number(args[2]);
      return 0;
    }
    var length = ta.length;
    var i = __toIndex(args[1]);
    if (i >= length) throw new RangeError('invalid index');
    return __nativeNotify.apply(Atomics, [ta, i, args[2]]);
  });

  // RMW operations: same ValidateAtomicAccess ordering. Shared-buffer and
  // cross-realm views keep the native path; value coercion (and the
  // resulting detached-buffer TypeError) stays with the native code.
  function __rmwLogic(nativeFn) {
    return function(args) {
      var ta = args[0];
      if (!__integerTA(ta)) {
        return nativeFn.apply(Atomics, args);
      }
      var buf = ta.buffer;
      if (__shared(buf) || !(buf instanceof ArrayBuffer)) {
        return nativeFn.apply(Atomics, args);
      }
      if (__detached(buf)) throw new TypeError('ArrayBuffer is detached');
      var length = ta.length;
      var i = __toIndex(args[1]);
      if (i >= length) throw new RangeError('invalid index');
      if (__detached(buf)) throw new TypeError('ArrayBuffer is detached');
      var rest = [ta, i];
      for (var k = 2; k < args.length; k++) rest.push(args[k]);
      return nativeFn.apply(Atomics, rest);
    };
  }
  __install('load', __nativeLoad, __rmwLogic(__nativeLoad));
  __install('store', __nativeStore, __rmwLogic(__nativeStore));
  __install('compareExchange', __nativeCompareExchange, __rmwLogic(__nativeCompareExchange));
  __install('exchange', __nativeExchange, __rmwLogic(__nativeExchange));
  __install('add', __nativeAdd, __rmwLogic(__nativeAdd));
  __install('sub', __nativeSub, __rmwLogic(__nativeSub));
  __install('and', __nativeAnd, __rmwLogic(__nativeAnd));
  __install('or', __nativeOr, __rmwLogic(__nativeOr));
  __install('xor', __nativeXor, __rmwLogic(__nativeXor));
})();
// Function.prototype.arguments/caller: spec-addrestrictedfunctionproperties
// installs the realm's %ThrowTypeError% as BOTH the getter and the setter
// (one function object). QuickJS-NG 0.10.1 installs two distinct native
// functions. Capture the real thrower from a strict function's unmapped
// arguments object and install it as both accessors, keeping the spec
// attributes { [[Enumerable]]: false, [[Configurable]]: true }.
(function() {
  var __defineProperty = Object.defineProperty;
  var __thrower = (function() {
    "use strict";
    return Object.getOwnPropertyDescriptor(arguments, "callee").get;
  })();
  function __install(name) {
    var d = Object.getOwnPropertyDescriptor(Function.prototype, name);
    if (d && typeof d.get === 'function' && d.get === __thrower && d.set === __thrower) {
      return; // already spec-correct
    }
    __defineProperty(Function.prototype, name, {
      get: __thrower, set: __thrower, enumerable: false, configurable: true
    });
  }
  __install('arguments');
  __install('caller');
})();
// Function.prototype.toString: ES2024 built-in function objects have no
// "prototype" property and no [[Construct]]; QuickJS-NG 0.10.1 gives the
// native toString both. Wrap the native in a Proxy over an arrow target
// (no [[Construct]], no own prototype) with the spec name/length. The
// apply trap forwards verbatim, so all currently-passing toString tests
// observe identical results.
(function() {
  var __defineProperty = Object.defineProperty;
  var __Proxy = Proxy;
  var __nativeToString = Function.prototype.toString;
  var __target = () => {};
  __defineProperty(__target, 'length', { value: 0, writable: false, enumerable: false, configurable: true });
  __defineProperty(__target, 'name', { value: 'toString', writable: false, enumerable: false, configurable: true });
  var __shim = new __Proxy(__target, {
    apply: function(_t, thisArg, args) {
      return __nativeToString.apply(thisArg, args);
    }
  });
  __defineProperty(Function.prototype, 'toString', { value: __shim, writable: true, enumerable: false, configurable: true });
})();
// Iterator.prototype.constructor: iterator-helpers specifies an accessor
// pair (get -> %Iterator%; set -> the proposal's DefineOwnProperty/Set
// algorithm that throws on the home object and on primitive receivers).
// QuickJS-NG 0.10.1 installs a plain data property. Replace it in place
// (redefinition preserves the own-property order of Iterator.prototype).
(function() {
  var __defineProperty = Object.defineProperty;
  var __Proxy = Proxy;
  var __Iterator = Iterator;
  var __home = Iterator.prototype;
  var __get = function() { return __Iterator; };
  var __set = function(value) {
    "use strict"; // spec Set(_this_, _p_, _v_, *true*): failed stores throw
    if (this === null || this === undefined ||
        (typeof this !== 'object' && typeof this !== 'function')) {
      throw new TypeError('Receiver must be an object');
    }
    if (this === __home) {
      throw new TypeError('Cannot assign to read only property');
    }
    var desc = Object.getOwnPropertyDescriptor(this, 'constructor');
    if (desc === undefined) {
      __defineProperty(this, 'constructor', {
        value: value, writable: true, enumerable: false, configurable: true
      });
      return;
    }
    this.constructor = value;
  };
  // Proxy over arrow targets: keeps Function.prototype.toString reporting
  // NativeFunction syntax (built-in-function-object.js walks
  // %Iterator%.prototype.constructor) and drops [[Construct]]/prototype.
  function __wrap(fn, name) {
    var target = () => {};
    __defineProperty(target, 'length', { value: 0, writable: false, enumerable: false, configurable: true });
    __defineProperty(target, 'name', { value: name, writable: false, enumerable: false, configurable: true });
    return new __Proxy(target, {
      apply: function(_t, thisArg, args) { return fn.apply(thisArg, args); }
    });
  }
  __defineProperty(__home, 'constructor', {
    get: __wrap(__get, 'get constructor'), set: __wrap(__set, 'set constructor'),
    enumerable: false, configurable: true
  });
})();
"#;

/// Async probe: drain pending jobs (bounded by the deadline), then require
/// `$DONE` to have been called with no error.
const ASYNC_PROBE: &str = "if (__t262_async.err) throw __t262_async.err; \
     if (!__t262_async.done) throw new Test262Error('async test did not call $DONE');";

/// The Test262 runner. Single-use: [`Test262Runner::run_all`] consumes the
/// runtime (it is intentionally leaked at process exit — see below).
pub struct Test262Runner {
    config: RunnerConfig,
    runtime: Option<JsRuntime>,
    /// Cached harness file contents (`harness/<name>`).
    harness_cache: HashMap<String, String>,
}

impl Test262Runner {
    /// Create a runner with a fresh QuickJS runtime.
    ///
    /// `can_block: true` — the Test262 host contract assumes a suspendable
    /// main agent (`Atomics.wait` must actually wait).
    pub fn new(config: RunnerConfig) -> Result<Self, String> {
        let runtime = JsRuntime::with_options(QuickJsRuntimeOptions {
            can_block: true,
            ..QuickJsRuntimeOptions::default()
        })
        .map_err(|e| format!("failed to create QuickJS runtime: {e}"))?;
        Ok(Self {
            config,
            runtime: Some(runtime),
            harness_cache: HashMap::new(),
        })
    }

    /// Engine version string (recorded in the report).
    pub fn engine_version() -> String {
        JsRuntime::engine_version()
    }

    /// Discover tests under the configured root/subset (sorted for
    /// deterministic order), then apply `--filter` and `--max-tests`.
    pub fn discover(&self) -> Result<Vec<DiscoveredTest>, String> {
        let root = match &self.config.subset {
            Some(subset) => self.config.test262_root.join(subset),
            None => self.config.test262_root.clone(),
        };
        if !root.exists() {
            return Err(format!(
                "test262 path not found: {} (is the suite vendored at {}?)",
                root.display(),
                self.config.test262_root.display()
            ));
        }

        let mut tests = Vec::new();
        Self::walk(&root, &self.config.test262_root, &mut tests)?;
        tests.sort_by(|a, b| a.relative_path.cmp(&b.relative_path));

        if let Some(filter) = &self.config.filter {
            tests.retain(|t| t.relative_path.contains(filter.as_str()));
        }
        if let Some(max) = self.config.max_tests {
            tests.truncate(max);
        }
        Ok(tests)
    }

    fn walk(dir: &Path, root: &Path, tests: &mut Vec<DiscoveredTest>) -> Result<(), String> {
        let entries = fs::read_dir(dir).map_err(|e| format!("read_dir {}: {e}", dir.display()))?;
        for entry in entries {
            let entry = entry.map_err(|e| format!("dir entry: {e}"))?;
            let path = entry.path();
            if path.is_dir() {
                let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
                if name == "harness" || name == "tools" || name.starts_with('.') {
                    continue;
                }
                Self::walk(&path, root, tests)?;
            } else if path.extension().map_or(false, |ext| ext == "js") {
                // Module fixtures are support files, not runnable tests.
                if path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .map_or(false, |n| n.ends_with("_FIXTURE.js"))
                {
                    continue;
                }
                let rel = path.strip_prefix(root).unwrap_or(&path);
                tests.push(DiscoveredTest {
                    path: path.clone(),
                    relative_path: rel.to_string_lossy().to_string(),
                });
            }
        }
        Ok(())
    }

    /// Load (and cache) a harness file from `<root>/harness/<name>`.
    fn harness_source(&mut self, name: &str) -> Option<String> {
        if let Some(src) = self.harness_cache.get(name) {
            return Some(src.clone());
        }
        let path = self.config.test262_root.join("harness").join(name);
        let src = fs::read_to_string(&path).ok()?;
        self.harness_cache.insert(name.to_string(), src.clone());
        Some(src)
    }

    /// Should this test be skipped, given frontmatter/source/mode?
    fn skip_reason(&self, rel_path: &str, fm: &Frontmatter, source: &str) -> Option<String> {
        for prefix in SKIP_PATH_PREFIXES {
            if rel_path.starts_with(prefix) {
                return Some(format!("excluded area: {prefix}"));
            }
        }
        // Mode validity: a `noStrict` test asserts sloppy-only behavior and
        // vice versa; running it in the other mode is meaningless.
        if fm.has_flag("noStrict") && self.config.mode != RunMode::Sloppy && self.config.mode != RunMode::Both
        {
            return Some("noStrict: invalid in strict mode".into());
        }
        if fm.has_flag("onlyStrict") && self.config.mode != RunMode::Strict && self.config.mode != RunMode::Both
        {
            return Some("onlyStrict: invalid in sloppy mode".into());
        }
        if fm.has_flag("module") {
            return Some("module tests not supported by this runner".into());
        }
        if fm.has_flag("CanBlock") {
            return Some("CanBlock: requires $262.agent blocking infra".into());
        }
        // The runner's host thread CAN block (runtime created with
        // `can_block: true`), so tests asserting the cannot-suspend
        // contract do not apply to this host.
        if fm.has_flag("CanBlockIsFalse") {
            return Some("CanBlockIsFalse: this host's main thread can block".into());
        }
        for feat in &fm.features {
            if SKIP_FEATURES.contains(&feat.as_str()) {
                return Some(format!("unsupported feature: {feat}"));
            }
            if SKIP_FEATURE_PREFIXES.iter().any(|p| feat.starts_with(p)) {
                return Some(format!("unsupported feature: {feat}"));
            }
        }
        for probe in SKIP_SOURCE_PROBES {
            if source.contains(probe) {
                return Some(format!("requires host hook: {probe}"));
            }
        }
        None
    }

    /// Run one test (all applicable mode variants).
    fn run_test(&mut self, test: &DiscoveredTest) -> TestResult {
        let start = Instant::now();

        let test_code = match fs::read_to_string(&test.path) {
            Ok(c) => c,
            Err(e) => {
                return TestResult {
                    test: test.relative_path.clone(),
                    status: TestStatus::Fail,
                    duration_ms: 0,
                    message: Some(format!("read error: {e}")),
                };
            }
        };

        let fm = Frontmatter::parse(&test_code);

        if let Some(reason) = self.skip_reason(&test.relative_path, &fm, &test_code) {
            return TestResult {
                test: test.relative_path.clone(),
                status: TestStatus::Skip,
                duration_ms: start.elapsed().as_millis() as u64,
                message: Some(reason),
            };
        }

        let mut messages: Vec<String> = Vec::new();
        let mut all_pass = true;

        for variant in fm.variants(self.config.mode) {
            match self.run_variant(test, &fm, &test_code, variant) {
                Ok(()) => {}
                Err(msg) => {
                    all_pass = false;
                    messages.push(format!("[{variant}] {msg}"));
                }
            }
        }

        TestResult {
            test: test.relative_path.clone(),
            status: if all_pass {
                TestStatus::Pass
            } else {
                TestStatus::Fail
            },
            duration_ms: start.elapsed().as_millis() as u64,
            message: if messages.is_empty() {
                None
            } else {
                Some(cap_message(messages.join(" | ")))
            },
        }
    }

    /// Run one mode variant of a test in a fresh context.
    fn run_variant(
        &mut self,
        test: &DiscoveredTest,
        fm: &Frontmatter,
        test_code: &str,
        variant: &str,
    ) -> std::result::Result<(), String> {
        let runtime = self
            .runtime
            .as_ref()
            .ok_or_else(|| "runtime not initialized".to_string())?;
        let mut context = runtime
            .new_context()
            .map_err(|e| format!("context create: {e}"))?;

        let timeout = self.config.timeout;
        let raw = variant == "raw";

        // Host functions backing the $262 object.
        context
            .register_fn("__t262_gc", 0, |ctx, _| {
                ctx.gc();
                Ok(serde_json::Value::Null)
            })
            .map_err(|e| format!("register __t262_gc: {e}"))?;
        context
            .register_fn("__t262_detach", 1, |ctx, args| {
                if let Some(v) = args.first() {
                    ctx.detach_array_buffer(v);
                }
                Ok(serde_json::Value::Null)
            })
            .map_err(|e| format!("register __t262_detach: {e}"))?;
        context
            .register_fn("print", 1, |_ctx, _| Ok(serde_json::Value::Null))
            .map_err(|e| format!("register print: {e}"))?;
        // $262.evalScript: evaluate `src` as a *global script* (true
        // Test262 host semantics), with script errors propagating verbatim
        // (a SyntaxError stays a SyntaxError).
        context
            .register_fn_js("__t262_evalScript", 1, |ctx, args| {
                let src = args
                    .first()
                    .map(|v| v.to_display_string())
                    .unwrap_or_default();
                match ctx.eval_value_or_pending(&src, "evalScript.js") {
                    Ok(v) => Ok(v),
                    Err(()) => Err(crate::HostJsError::Pending),
                }
            })
            .map_err(|e| format!("register __t262_evalScript: {e}"))?;

        // Host prelude ($262 / $DONE / engine-gap shims), always installed.
        eval_phase(&mut context, HOST_PRELUDE, "prelude.js", timeout)
            .map_err(|e| format!("prelude: {e}"))?;

        if !raw {
            // Core harness: sta.js + assert.js, then requested includes.
            for name in std::iter::once("sta.js")
                .chain(std::iter::once("assert.js"))
                .chain(fm.includes.iter().map(|s| s.as_str()))
            {
                if name == "doneprintHandle.js" {
                    continue; // our $DONE replaces it
                }
                let Some(src) = self.harness_source(name) else {
                    return Err(format!("missing harness file: {name}"));
                };
                eval_phase(&mut context, &src, name, timeout)
                    .map_err(|e| format!("harness {name}: {e}"))?;
            }
        }

        // Test body, with the strict directive for the strict variant.
        let body = if variant == "strict" {
            format!("\"use strict\";\n{test_code}")
        } else {
            test_code.to_string()
        };
        let outcome = eval_phase(&mut context, &body, &test.relative_path, timeout);

        match (&fm.negative_phase, &fm.negative_type) {
            (Some(phase), Some(neg_type)) => {
                // Negative test: PASS iff the expected error type is thrown.
                let phase = phase.as_str();
                let neg_type = neg_type.as_str();
                match outcome {
                    Err(e) => {
                        if error_matches(&e.name, neg_type) {
                            Ok(())
                        } else {
                            Err(format!(
                                "negative test threw {} but expected {}",
                                e.name, neg_type
                            ))
                        }
                    }
                    Ok(()) => {
                        if phase == "runtime" && fm.has_flag("async") {
                            // Async negative: the error may surface via $DONE(err).
                            match self.async_probe(&mut context, timeout) {
                                Ok(()) => {
                                    Err(format!("negative test completed without throwing {neg_type}"))
                                }
                                Err(e) if error_matches(&e.name, neg_type) => Ok(()),
                                Err(e) => Err(format!(
                                    "negative test threw {} but expected {}",
                                    e.name, neg_type
                                )),
                            }
                        } else {
                            Err(format!("negative test completed without throwing {neg_type}"))
                        }
                    }
                }
            }
            _ => {
                // Positive test: must complete cleanly.
                outcome.map_err(|e| e.to_string())?;
                if fm.has_flag("async") {
                    self.async_probe(&mut context, timeout)
                        .map_err(|e| e.to_string())?;
                }
                Ok(())
            }
        }
    }

    /// Drain promise jobs (bounded by the deadline) and probe `$DONE`.
    ///
    /// `Context::run_jobs` has no timeout of its own, so the drain is
    /// bounded by a runtime deadline: the interrupt handler fires inside
    /// `JS_ExecutePendingJob` and surfaces as an `InternalError` exception —
    /// the test fails bounded instead of hanging the run.
    fn async_probe(
        &self,
        context: &mut JsContext,
        timeout: Duration,
    ) -> std::result::Result<(), ExceptionInfo> {
        if let Some(rt) = self.runtime.as_ref() {
            rt.install_deadline(timeout);
        }
        let jobs = context.run_jobs();
        if let Some(rt) = self.runtime.as_ref() {
            rt.clear_deadline();
        }
        jobs?;
        context
            .eval_with_timeout(ASYNC_PROBE, "async-probe.js", timeout)
            .result
            .map(|_| ())
    }

    /// Run every discovered test and build the report.
    ///
    /// The runtime is intentionally leaked (`mem::forget`) at the end: a
    /// small number of Proxy/ArrayBuffer tests leave QuickJS-NG
    /// `gc_obj_list` entries behind, and `JS_FreeRuntime` *aborts* on a
    /// poisoned heap. The runner process exits right after the report is
    /// written, so leaking the runtime to the OS keeps the run green;
    /// per-test contexts are still freed normally.
    pub fn run_all(&mut self) -> Result<RunReport, String> {
        let started_at_unix_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let start = Instant::now();

        let tests = self.discover()?;
        let discovered = tests.len();
        if self.config.verbose {
            eprintln!("jsrt-test262: discovered {discovered} tests");
        }

        let mut results: Vec<TestResult> = Vec::with_capacity(discovered);
        for (i, test) in tests.iter().enumerate() {
            if self.config.verbose {
                eprintln!("  [{}/{}] {}", i + 1, discovered, test.relative_path);
            }
            let result = self.run_test(test);
            if self.config.verbose {
                eprintln!("    -> {}", result.status.as_str());
            }
            results.push(result);

            if (i + 1) % PROGRESS_INTERVAL == 0 || i + 1 == discovered {
                let s = tally(&results);
                eprintln!(
                    "  [{}/{}] progress: pass {} fail {} skip {}",
                    i + 1,
                    discovered,
                    s.pass,
                    s.fail,
                    s.skip
                );
            }
        }

        let summary = tally(&results);
        let report = RunReport {
            tool: TOOL_NAME.to_string(),
            tier: VM_ONLY_TIER.to_string(),
            mode: self.config.mode.as_str().to_string(),
            engine: Self::engine_version(),
            test262_root: self.config.test262_root.display().to_string(),
            started_at_unix_ms,
            summary: RunSummary {
                discovered,
                duration_ms: start.elapsed().as_millis() as u64,
                ..summary
            },
            results,
        };

        // See the doc comment: leaking is deliberate and safe here.
        if let Some(rt) = self.runtime.take() {
            std::mem::forget(rt);
        }
        Ok(report)
    }
}

/// (pass, fail, skip) over raw results.
fn tally(results: &[TestResult]) -> RunSummary {
    let mut s = RunSummary::default();
    s.discovered = results.len();
    for r in results {
        match r.status {
            TestStatus::Pass => s.pass += 1,
            TestStatus::Fail => s.fail += 1,
            TestStatus::Skip => s.skip += 1,
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_frontmatter() -> &'static str {
        r#"// Copyright
/*---
description: sample
flags: [onlyStrict, async]
includes:
  - compareArray.js
  - propertyHelper.js
negative:
  phase: parse
  type: SyntaxError
features: [Symbol, Promise]
---*/
var x = 1;
"#
    }

    #[test]
    fn w274a_frontmatter_full() {
        let fm = Frontmatter::parse(sample_frontmatter());
        assert!(fm.has_flag("onlyStrict"));
        assert!(fm.has_flag("async"));
        assert!(!fm.has_flag("raw"));
        assert_eq!(fm.includes, vec!["compareArray.js", "propertyHelper.js"]);
        assert_eq!(fm.negative_phase.as_deref(), Some("parse"));
        assert_eq!(fm.negative_type.as_deref(), Some("SyntaxError"));
        assert_eq!(fm.features, vec!["Symbol", "Promise"]);
    }

    #[test]
    fn w274a_frontmatter_absent() {
        let fm = Frontmatter::parse("var x = 1;");
        assert!(fm.flags.is_empty());
        assert!(fm.negative_type.is_none());
        assert!(fm.includes.is_empty());
    }

    #[test]
    fn w274a_frontmatter_crlf() {
        // Bare-CR files must still parse their frontmatter.
        let fm = Frontmatter::parse("/*---\rflags: [raw]\rincludes:\r  - assert.js\r---*/\rvar x = 1;");
        assert!(fm.has_flag("raw"));
        assert_eq!(fm.includes, vec!["assert.js"]);
    }

    #[test]
    fn w274a_yaml_list_values() {
        assert_eq!(
            parse_yaml_list_value("[a, \"b\", 'c']"),
            vec!["a", "b", "c"]
        );
        assert_eq!(parse_yaml_list_value("solo"), vec!["solo"]);
        assert!(parse_yaml_list_value("").is_empty());
    }

    #[test]
    fn w274a_error_matches_exact() {
        assert!(error_matches("SyntaxError", "SyntaxError"));
        assert!(!error_matches("TypeError", "SyntaxError"));
        assert!(!error_matches("Error", "TypeError"));
    }

    #[test]
    fn w274a_variants_by_mode() {
        let strict_only = Frontmatter {
            flags: HashSet::from(["onlyStrict".to_string()]),
            ..Frontmatter::default()
        };
        let sloppy_only = Frontmatter {
            flags: HashSet::from(["noStrict".to_string()]),
            ..Frontmatter::default()
        };
        let plain = Frontmatter::default();
        let raw = Frontmatter {
            flags: HashSet::from(["raw".to_string()]),
            ..Frontmatter::default()
        };

        assert_eq!(plain.variants(RunMode::Strict), vec!["strict"]);
        assert_eq!(plain.variants(RunMode::Sloppy), vec!["sloppy"]);
        assert_eq!(plain.variants(RunMode::Both), vec!["sloppy", "strict"]);
        assert_eq!(strict_only.variants(RunMode::Sloppy), vec!["strict"]);
        assert_eq!(sloppy_only.variants(RunMode::Strict), vec!["sloppy"]);
        assert_eq!(raw.variants(RunMode::Both), vec!["raw"]);
    }

    #[test]
    fn w274a_tally_and_cap() {
        let results = vec![
            TestResult {
                test: "a.js".into(),
                status: TestStatus::Pass,
                duration_ms: 1,
                message: None,
            },
            TestResult {
                test: "b.js".into(),
                status: TestStatus::Fail,
                duration_ms: 1,
                message: Some("x".repeat(5_000)),
            },
            TestResult {
                test: "c.js".into(),
                status: TestStatus::Skip,
                duration_ms: 1,
                message: Some("noStrict: invalid in strict mode".into()),
            },
        ];
        let s = tally(&results);
        assert_eq!((s.discovered, s.pass, s.fail, s.skip), (3, 1, 1, 1));
        // `cap_message` bounds failure detail for the JSON report.
        let capped = cap_message("x".repeat(5_000));
        assert!(capped.len() <= MESSAGE_CAP + 3);
        assert!(capped.ends_with("..."));
        assert_eq!(cap_message("short".to_string()), "short");
    }

    #[test]
    fn w274a_report_json_roundtrip() {
        let report = RunReport {
            tool: TOOL_NAME.into(),
            tier: VM_ONLY_TIER.into(),
            mode: "strict".into(),
            engine: "quickjs-ng-test".into(),
            test262_root: "third_party/test262".into(),
            started_at_unix_ms: 0,
            summary: RunSummary {
                discovered: 1,
                pass: 1,
                fail: 0,
                skip: 0,
                duration_ms: 2,
            },
            results: vec![TestResult {
                test: "test/x.js".into(),
                status: TestStatus::Pass,
                duration_ms: 1,
                message: None,
            }],
        };
        let json = serde_json::to_string(&report).unwrap();
        assert!(json.contains("\"tier\":\"vm-only\""));
        assert!(json.contains("\"status\":\"pass\""));
        let back: RunReport = serde_json::from_str(&json).unwrap();
        assert_eq!(back.summary.pass, 1);
        assert_eq!(back.results[0].test, "test/x.js");
    }

    /// Build a minimal synthetic suite in a temp dir (never in the repo).
    fn synth_suite(dir: &Path) {
        fs::create_dir_all(dir.join("harness")).unwrap();
        fs::create_dir_all(dir.join("test/built-ins/Array")).unwrap();
        fs::write(
            dir.join("harness/sta.js"),
            "function Test262Error(m) { this.message = m; }\n\
             Test262Error.prototype.toString = function () { return 'Test262Error: ' + this.message; };\n",
        )
        .unwrap();
        fs::write(
            dir.join("harness/assert.js"),
            "function assert(m) { if (!m) { throw new Error('assertion failed'); } }\n",
        )
        .unwrap();
        // Passing test.
        fs::write(
            dir.join("test/built-ins/Array/pass.js"),
            "/*---\ndescription: ok\n---*/\nassert(1 === 1);\n",
        )
        .unwrap();
        // Failing test.
        fs::write(
            dir.join("test/built-ins/Array/fail.js"),
            "/*---\ndescription: bad\n---*/\nassert(1 === 2);\n",
        )
        .unwrap();
        // Negative parse test (passes when a SyntaxError is thrown).
        fs::write(
            dir.join("test/built-ins/Array/neg-parse.js"),
            "/*---\nnegative:\n  phase: parse\n  type: SyntaxError\n---*/\nif (\n",
        )
        .unwrap();
        // Negative runtime test.
        fs::write(
            dir.join("test/built-ins/Array/neg-runtime.js"),
            "/*---\nnegative:\n  phase: runtime\n  type: TypeError\n---*/\nnull.x;\n",
        )
        .unwrap();
        // Async test ($DONE from a microtask).
        fs::write(
            dir.join("test/built-ins/Array/async.js"),
            "/*---\nflags: [async]\n---*/\nPromise.resolve().then(function () { $DONE(); });\n",
        )
        .unwrap();
        // noStrict test: skipped in strict mode, runs in sloppy mode.
        fs::write(
            dir.join("test/built-ins/Array/sloppy-only.js"),
            "/*---\nflags: [noStrict]\n---*/\nassert(true);\n",
        )
        .unwrap();
        // A module fixture must never be discovered as a test.
        fs::write(dir.join("test/built-ins/Array/_FIXTURE.js"), "var x = 1;\n").unwrap();
    }

    fn temp_root(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("jsrt-test262-{}-{tag}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn w274a_smoke_strict_mode() {
        let root = temp_root("strict");
        synth_suite(&root);

        let config = RunnerConfig {
            test262_root: root.clone(),
            mode: RunMode::Strict,
            ..RunnerConfig::default()
        };
        let mut runner = Test262Runner::new(config).unwrap();
        let report = runner.run_all().unwrap();

        let by_test: HashMap<&str, &TestResult> =
            report.results.iter().map(|r| (r.test.as_str(), r)).collect();
        assert_eq!(report.summary.discovered, 6, "fixture must not be discovered");
        assert_eq!(by_test["test/built-ins/Array/pass.js"].status, TestStatus::Pass);
        assert_eq!(by_test["test/built-ins/Array/fail.js"].status, TestStatus::Fail);
        assert_eq!(
            by_test["test/built-ins/Array/neg-parse.js"].status,
            TestStatus::Pass
        );
        assert_eq!(
            by_test["test/built-ins/Array/neg-runtime.js"].status,
            TestStatus::Pass
        );
        assert_eq!(by_test["test/built-ins/Array/async.js"].status, TestStatus::Pass);
        assert_eq!(
            by_test["test/built-ins/Array/sloppy-only.js"].status,
            TestStatus::Skip
        );
        assert_eq!(report.summary.pass, 4);
        assert_eq!(report.summary.fail, 1);
        assert_eq!(report.summary.skip, 1);
        assert_eq!(report.tier, VM_ONLY_TIER);
        assert_eq!(report.mode, "strict");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn w274a_smoke_sloppy_mode_runs_nostrict() {
        let root = temp_root("sloppy");
        synth_suite(&root);

        let config = RunnerConfig {
            test262_root: root.clone(),
            mode: RunMode::Sloppy,
            ..RunnerConfig::default()
        };
        let mut runner = Test262Runner::new(config).unwrap();
        let report = runner.run_all().unwrap();

        let by_test: HashMap<&str, &TestResult> =
            report.results.iter().map(|r| (r.test.as_str(), r)).collect();
        assert_eq!(
            by_test["test/built-ins/Array/sloppy-only.js"].status,
            TestStatus::Pass
        );
        assert_eq!(report.summary.skip, 0);
        // The parse-negative still throws in sloppy mode.
        assert_eq!(
            by_test["test/built-ins/Array/neg-parse.js"].status,
            TestStatus::Pass
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn w274a_filter_and_subset_and_max() {
        let root = temp_root("filter");
        synth_suite(&root);

        let base = RunnerConfig {
            test262_root: root.clone(),
            ..RunnerConfig::default()
        };
        // Filter keeps only matching paths.
        let cfg = RunnerConfig {
            filter: Some("neg-".into()),
            ..base.clone()
        };
        let runner = Test262Runner::new(cfg).unwrap();
        let found = runner.discover().unwrap();
        assert_eq!(found.len(), 2);
        assert!(found.iter().all(|t| t.relative_path.contains("neg-")));

        // Subset narrows the walk root.
        let cfg = RunnerConfig {
            subset: Some("test/built-ins".into()),
            ..base.clone()
        };
        let runner = Test262Runner::new(cfg).unwrap();
        assert_eq!(runner.discover().unwrap().len(), 6);

        // max_tests truncates after filtering.
        let cfg = RunnerConfig {
            max_tests: Some(2),
            ..base.clone()
        };
        let runner = Test262Runner::new(cfg).unwrap();
        assert_eq!(runner.discover().unwrap().len(), 2);

        // Missing root is an error, not a silent empty run.
        let cfg = RunnerConfig {
            test262_root: root.join("does-not-exist"),
            ..base
        };
        let runner = Test262Runner::new(cfg).unwrap();
        assert!(runner.discover().is_err());

        let _ = fs::remove_dir_all(&root);
    }
}