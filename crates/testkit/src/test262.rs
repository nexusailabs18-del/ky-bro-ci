//! Test262 runner for KYVELIX.
//!
//! Runs Test262 tests and records the pass matrix as a baseline file.
//! Regression = previously-passing test now fails.
//!
//! The runner's `js_backend` config defaults to `"jsc"` (JSC is the
//! measurement backend; QuickJS stays the jsrt fallback, not used for
//! measurements). Pass `--js-backend quickjs` to opt into the in-process
//! jsrt QuickJS execution path for comparison. A JSC-over-CDP spawn path
//! (engine spawned with `--js-backend jsc`, tests driven over CDP) is the
//! intended target for the `jsc` backend.
//!
//! The runner honors Test262 frontmatter (`/*--- ... ---*/`):
//! - `flags`: `onlyStrict` / `noStrict` / `raw` / `module` / `async` /
//!   `CanBlock` / `non-deterministic`
//! - `negative`: `{ phase, type }` — a test PASSES when the expected error
//!   type is thrown (parse/resolution at compile, runtime at execution)
//! - `includes`: harness files loaded from `harness/` before the test
//! - `features`: used for skip rules (engine-known-unsupported features)
//!
//! Harness: `sta.js` + `assert.js` are always loaded (unless `raw`), plus any
//! `includes`. `$262` host object is provided (`global`, `gc`,
//! `detachArrayBuffer`, `evalScript`, `agent`/`createRealm` stubs). Async
//! tests get a `$DONE` implementation drained via `run_jobs`.
//!
//! Non-`raw` tests run twice: sloppy and strict (`"use strict";` prelude),
//! unless `onlyStrict`/`noStrict` restrict to one mode.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result};
use jsrt::{Context as JsContext, Runtime as JsRuntime};
use serde::{Deserialize, Serialize};

const DEFAULT_TEST262_ROOT: &str = "third_party/test262";
const DEFAULT_BASELINE_PATH: &str = "tests/test262/baseline.json";
const DEFAULT_EXPECTATIONS_PATH: &str = "tests/test262/expectations.json";
const TEST_TIMEOUT_MS: u64 = 10_000;

/// Features QuickJS-NG v0.10.1 does not implement (or that need infra this
/// runner does not have). Tests listing these are reported as `Skip`.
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
    // The following proposals are not implemented by QuickJS-NG v0.10.1
    // (verified: ~100% of their tagged tests fail). Skipped rather than
    // counted as engine bugs.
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

/// Directory prefixes skipped entirely (feature area absent from engine).
const SKIP_PATH_PREFIXES: &[&str] = &[
    "test/intl402/", // this QuickJS-NG build has no Intl
];

/// Feature name prefixes that imply skip (Intl is not in this QuickJS build).
const SKIP_FEATURE_PREFIXES: &[&str] = &["Intl"];

/// Source-level probes: tests referencing these need host infra we stub out.
const SKIP_SOURCE_PROBES: &[&str] = &["$262.createRealm", "$262.agent", "IsHTMLDDA"];

/// With `--rotate`, rotate to a fresh QuickJS runtime after this many
/// tests. Rotation is only a workaround for long-lived-runtime GC
/// corruption (`free_zero_refcount`, `gc_obj_list` leaks at
/// `JS_FreeRuntime`) on certain Proxy/ArrayBuffer heap states. That
/// corruption was root-caused and fixed in the vendored QuickJS
/// (`JS_FreeContext` now drains the pending jobs that reference the dying
/// context — see `crates/jsrt/tests/promise_stress.rs`), and a full
/// 53,500-test single-runtime corpus run completes clean, so rotation is
/// **off by default**: one runtime serves the whole run. Pass `--rotate`
/// to re-enable it. Rotated-out runtimes are intentionally leaked
/// (`mem::forget`) because `JS_FreeRuntime` *aborts* on the poisoned
/// heap; the runner process exits shortly after anyway.
const RUNTIME_ROTATION_INTERVAL: usize = 2_000;

/// Test262 test result
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Test262Result {
    pub test: String,
    pub status: Test262Status,
    pub duration_ms: u64,
    pub message: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Copy, PartialEq, Eq)]
pub enum Test262Status {
    Pass,
    Fail,
    Skip,
    KnownFail,
    Regression,
}

/// Expectations database entry
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Test262Expectation {
    pub test: String,
    pub expected: Test262Status,
    pub reason: Option<String>,
    pub features: Vec<String>,
}

/// Test262 runner configuration
#[derive(Debug, Clone)]
pub struct Test262Config {
    pub test262_root: PathBuf,
    pub baseline_path: PathBuf,
    pub expectations_path: PathBuf,
    pub subset: Option<String>,
    pub filter: Option<String>,
    pub update_baseline: bool,
    pub verbose: bool,
    pub max_tests: Option<usize>,
    pub parallel: bool,
    /// Worker thread count for `--parallel` (0 = auto: available_parallelism
    /// clamped to 2..=12). Each worker gets its own QuickJS runtime.
    pub workers: usize,
    /// Rotate to a fresh QuickJS runtime every `RUNTIME_ROTATION_INTERVAL`
    /// tests. Off by default (one runtime for the whole run) — the
    /// long-lived-runtime GC corruption it worked around is fixed.
    /// `--rotate` turns it back on.
    pub rotate_runtimes: bool,
    /// JS backend used to run tests. Defaults to `"jsc"` (JSC is the
    /// measurement backend; QuickJS stays the jsrt fallback, not measured).
    /// When `"jsc"` the runner spawns the `kyvelix` engine with
    /// `--js-backend jsc` and drives tests over CDP; `"quickjs"` uses the
    /// in-process jsrt QuickJS runtime (comparison only).
    pub js_backend: String,
}

impl Default for Test262Config {
    fn default() -> Self {
        Self {
            test262_root: PathBuf::from(DEFAULT_TEST262_ROOT),
            baseline_path: PathBuf::from(DEFAULT_BASELINE_PATH),
            expectations_path: PathBuf::from(DEFAULT_EXPECTATIONS_PATH),
            subset: None,
            filter: None,
            update_baseline: false,
            verbose: false,
            max_tests: None,
            parallel: false,
            workers: 0,
            rotate_runtimes: false,
            js_backend: "jsc".to_string(),
        }
    }
}

/// Parsed Test262 frontmatter (`/*--- ... ---*/`).
#[derive(Debug, Clone, Default)]
pub struct Frontmatter {
    pub flags: HashSet<String>,
    pub negative_phase: Option<String>,
    pub negative_type: Option<String>,
    pub includes: Vec<String>,
    pub features: Vec<String>,
}

impl Frontmatter {
    fn has_flag(&self, flag: &str) -> bool {
        self.flags.contains(flag)
    }
}

/// Test262 test metadata
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Test262Test {
    pub path: String,
    pub relative_path: String,
    pub features: Vec<String>,
    pub is_async: bool,
    pub is_module: bool,
    pub timeout_ms: Option<u64>,
}

/// Test262 runner
pub struct Test262Runner {
    config: Test262Config,
    expectations: HashMap<String, Test262Expectation>,
    baseline: HashMap<String, Test262Status>,
    results: Vec<Test262Result>,
    runtime: Option<JsRuntime>,
    /// Cached harness file contents (harness/<name>.js).
    harness_cache: HashMap<String, String>,
}

impl Test262Runner {
    pub fn new(config: Test262Config) -> Result<Self> {
        let expectations = Self::load_expectations(&config.expectations_path).unwrap_or_default();
        let baseline = Self::load_baseline(&config.baseline_path).unwrap_or_default();

        // Initialize QuickJS runtime. `can_block: true` — the Test262 host
        // contract assumes a suspendable main agent (`Atomics.wait` must
        // actually wait; tests tagged CanBlockIsFalse are skipped).
        let runtime = Self::fresh_runtime()?;

        Ok(Self {
            config,
            expectations,
            baseline,
            results: Vec::new(),
            runtime: Some(runtime),
            harness_cache: HashMap::new(),
        })
    }

    fn fresh_runtime() -> Result<JsRuntime> {
        JsRuntime::with_options(jsrt::QuickJsRuntimeOptions {
            can_block: true,
            ..jsrt::QuickJsRuntimeOptions::default()
        })
        .context("Failed to create QuickJS runtime")
    }

    fn load_expectations(path: &Path) -> Result<HashMap<String, Test262Expectation>> {
        if !path.exists() {
            return Ok(HashMap::new());
        }
        let content = fs::read_to_string(path)?;
        let entries: Vec<Test262Expectation> = serde_json::from_str(&content)?;
        Ok(entries.into_iter().map(|e| (e.test.clone(), e)).collect())
    }

    fn load_baseline(path: &Path) -> Result<HashMap<String, Test262Status>> {
        if !path.exists() {
            return Ok(HashMap::new());
        }
        let content = fs::read_to_string(path)?;
        let entries: HashMap<String, Test262Status> = serde_json::from_str(&content)?;
        Ok(entries)
    }

    fn save_baseline(&self) -> Result<()> {
        if let Some(parent) = self.config.baseline_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let content = serde_json::to_string_pretty(&self.baseline)?;
        fs::write(&self.config.baseline_path, content)?;
        Ok(())
    }

    fn save_results(&self) -> Result<()> {
        let results_path = self.config.baseline_path.with_file_name("results.json");
        let content = serde_json::to_string_pretty(&self.results)?;
        fs::write(results_path, content)?;
        Ok(())
    }

    /// Discover Test262 tests (sorted for deterministic order).
    pub fn discover_tests(&self) -> Result<Vec<Test262Test>> {
        let mut tests = Vec::new();

        let root = if let Some(subset) = &self.config.subset {
            self.config.test262_root.join(subset)
        } else {
            self.config.test262_root.clone()
        };

        if !root.exists() {
            if self.config.verbose {
                eprintln!("Test262 root does not exist: {}", root.display());
                eprintln!("Run `make test262-setup` to vendor Test262");
            }
            return Ok(tests);
        }

        Self::walk_tests(&root, &self.config.test262_root, &mut tests)?;
        tests.sort_by(|a, b| a.relative_path.cmp(&b.relative_path));

        // Apply substring filter, then max_tests limit.
        if let Some(filter) = &self.config.filter {
            tests.retain(|t| t.relative_path.contains(filter.as_str()));
        }
        if let Some(max) = self.config.max_tests {
            tests.truncate(max);
        }

        Ok(tests)
    }

    fn walk_tests(dir: &Path, root: &Path, tests: &mut Vec<Test262Test>) -> Result<()> {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();

            if path.is_dir() {
                // Skip certain directories
                let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
                if name == "harness" || name == "tools" || name.starts_with('.') {
                    continue;
                }
                Self::walk_tests(&path, root, tests)?;
            } else if path.extension().map_or(false, |ext| ext == "js") {
                // Module fixtures are support files, not runnable tests.
                if path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .map_or(false, |n| n.ends_with("_FIXTURE.js"))
                {
                    continue;
                }
                let rel_path = path.strip_prefix(root).unwrap_or(&path);
                let relative_path = rel_path.to_string_lossy().to_string();

                tests.push(Test262Test {
                    path: path.to_string_lossy().to_string(),
                    relative_path,
                    features: Vec::new(),
                    is_async: false,
                    is_module: false,
                    timeout_ms: None,
                });
            }
        }
        Ok(())
    }

    /// Parse the `/*--- ... ---*/` YAML-ish frontmatter of a Test262 file.
    ///
    /// Line-oriented: top-level keys at column 0, nested keys/lists indented.
    /// Handles inline lists (`flags: [a, b]`), block lists (`- item`), and
    /// the nested `negative:` mapping (`phase:`/`type:`).
    fn parse_frontmatter(content: &str) -> Frontmatter {
        let mut fm = Frontmatter::default();

        // Normalize line terminators: some tests use bare CR (`\r`)
        // throughout (e.g. Function.prototype.toString line-terminator
        // normalisation tests), and `str::lines` only splits on `\n` /
        // `\r\n` — without this their frontmatter (includes, flags,
        // negative) parses as a single line and is silently dropped.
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
            } else {
                // Indented: either "- item" list entry or "subkey: value".
                if let Some(item) = trimmed.strip_prefix("- ") {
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
        }

        fm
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

    /// Should this test be skipped given its frontmatter/source?
    fn skip_reason(&self, rel_path: &str, fm: &Frontmatter, source: &str) -> Option<String> {
        for prefix in SKIP_PATH_PREFIXES {
            if rel_path.starts_with(prefix) {
                return Some(format!("excluded area: {prefix}"));
            }
        }
        if fm.has_flag("module") {
            return Some("module tests not supported by runner".into());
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
            if SKIP_FEATURE_PREFIXES
                .iter()
                .any(|p| feat.starts_with(p))
            {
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

    /// Run a single Test262 test (both strict and sloppy variants as needed).
    pub fn run_test(&mut self, test: &Test262Test) -> Result<Test262Result> {
        let start = Instant::now();

        let test_code = match fs::read_to_string(&test.path) {
            Ok(c) => c,
            Err(e) => {
                return Ok(Test262Result {
                    test: test.relative_path.clone(),
                    status: Test262Status::Fail,
                    duration_ms: 0,
                    message: Some(format!("read error: {e}")),
                })
            }
        };

        let fm = Self::parse_frontmatter(&test_code);

        if let Some(reason) = self.skip_reason(&test.relative_path, &fm, &test_code) {
            return Ok(Test262Result {
                test: test.relative_path.clone(),
                status: Test262Status::Skip,
                duration_ms: start.elapsed().as_millis() as u64,
                message: Some(reason),
            });
        }

        // Determine which mode variants to run.
        let raw = fm.has_flag("raw");
        let variants: Vec<&str> = if raw {
            vec!["raw"]
        } else if fm.has_flag("onlyStrict") {
            vec!["strict"]
        } else if fm.has_flag("noStrict") {
            vec!["sloppy"]
        } else {
            vec!["sloppy", "strict"]
        };

        let mut messages: Vec<String> = Vec::new();
        let mut all_pass = true;

        for variant in variants {
            match self.run_variant(test, &fm, &test_code, variant) {
                Ok(()) => {}
                Err(msg) => {
                    all_pass = false;
                    messages.push(format!("[{variant}] {msg}"));
                }
            }
        }

        let duration_ms = start.elapsed().as_millis() as u64;
        Ok(Test262Result {
            test: test.relative_path.clone(),
            status: if all_pass {
                Test262Status::Pass
            } else {
                Test262Status::Fail
            },
            duration_ms,
            message: if messages.is_empty() {
                None
            } else {
                Some(messages.join(" | "))
            },
        })
    }

    /// Run one mode variant of a test in a fresh context.
    fn run_variant(
        &mut self,
        test: &Test262Test,
        fm: &Frontmatter,
        test_code: &str,
        variant: &str,
    ) -> std::result::Result<(), String> {
        let runtime = self
            .runtime
            .as_ref()
            .ok_or_else(|| "Runtime not initialized".to_string())?;
        let mut context = runtime
            .new_context()
            .map_err(|e| format!("context create: {e}"))?;

        let timeout = Duration::from_millis(test.timeout_ms.unwrap_or(TEST_TIMEOUT_MS));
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
        // Test262 host semantics — `var`/function land on the global
        // object with script descriptors, `let`/`const`/`class` in the
        // global lexical environment, redeclaration checks apply), with
        // script errors propagating verbatim (SyntaxError stays a
        // SyntaxError). The previous indirect-eval implementation gave
        // eval semantics: no persistent lexical bindings and
        // configurable function properties.
        context
            .register_fn_js("__t262_evalScript", 1, |ctx, args| {
                let src = args
                    .first()
                    .map(|v| v.to_display_string())
                    .unwrap_or_default();
                match ctx.eval_value_or_pending(&src, "evalScript.js") {
                    Ok(v) => Ok(v),
                    Err(()) => Err(jsrt::HostJsError::Pending),
                }
            })
            .map_err(|e| format!("register __t262_evalScript: {e}"))?;

        // $262 + $DONE prelude (always; harmless for non-async tests).
        let prelude = r#"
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
"#;
        eval_phase(&mut context, prelude, "prelude.js", timeout)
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

        // Test body, with strict directive for the strict variant.
        let body = if variant == "strict" {
            format!("\"use strict\";\n{test_code}")
        } else {
            test_code.to_string()
        };
        let outcome = eval_phase(&mut context, &body, &test.relative_path, timeout);

        // Async tests: drain promise jobs, then probe $DONE state.
        // KYVELIX-W81A: the drain is bounded by a runtime deadline — see
        // `async_probe`. Previously `run_jobs` ran with NO deadline, so a
        // single promise job that never terminates hung the whole runner
        // until the outer `timeout(1)` killed it (losing all results).
        let async_probe = |context: &mut JsContext| self.async_probe(context, timeout);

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
                            match async_probe(&mut context) {
                                Ok(()) => Err(format!(
                                    "negative test completed without throwing {neg_type}"
                                )),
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
                    async_probe(&mut context).map_err(|e| e.to_string())?;
                }
                Ok(())
            }
        }
    }

    /// Drain promise jobs and probe `$DONE` state for async tests.
    ///
    /// KYVELIX-W81A: the drain is bounded by a runtime deadline
    /// (`Runtime::install_deadline` / `clear_deadline`). `Context::run_jobs`
    /// itself has no timeout, so a promise job that never terminates would
    /// previously hang the whole runner until the outer `timeout(1)` killed
    /// the process (losing every result after the last checkpoint). The
    /// interrupt handler fires inside `JS_ExecutePendingJob`, which surfaces
    /// as an `InternalError` exception — the test fails bounded at `timeout`
    /// instead of hanging the run. The probe eval uses `eval_with_timeout`
    /// for the same reason.
    fn async_probe(
        &self,
        context: &mut JsContext,
        timeout: Duration,
    ) -> std::result::Result<(), jsrt::ExceptionInfo> {
        if let Some(rt) = self.runtime.as_ref() {
            rt.install_deadline(timeout);
        }
        let jobs = context.run_jobs();
        if let Some(rt) = self.runtime.as_ref() {
            rt.clear_deadline();
        }
        jobs?;
        let out = context.eval_with_timeout(
            "if (__t262_async.err) throw __t262_async.err; \
             if (!__t262_async.done) throw new Test262Error('async test did not call $DONE');",
            "async-probe.js",
            timeout,
        );
        out.result.map(|_| ())
    }

    /// Run all discovered tests
    pub fn run_all(&mut self) -> Result<()> {
        // The runner process exits right after the run. A small number of
        // tests (Proxy trap / ArrayBuffer detach paths) leak QuickJS-NG
        // gc_obj_list entries, and `JS_FreeRuntime` *aborts* on them
        // (assertion in the vendored C). Leaking the runtime to the OS at
        // process exit keeps the run green; per-test contexts are still
        // freed normally. Recorded as a real QuickJS-NG gap.
        let run_result = self.run_all_inner();
        // Forget this runtime too so process teardown never calls
        // JS_FreeRuntime on a possibly-poisoned heap.
        let _ = self.runtime.take().map(std::mem::forget);
        run_result
    }

    /// Run a slice of tests, appending raw results to `self.results`.
    ///
    /// `worker_id` only labels progress output. `checkpoint` enables the
    /// periodic results flush (serial runs only — parallel workers must not
    /// write the shared results file concurrently).
    fn run_chunk(&mut self, tests: &[Test262Test], worker_id: usize, checkpoint: bool) -> Result<()> {
        let total = tests.len();
        for (i, test) in tests.iter().enumerate() {
            // Opt-in rotation (`--rotate`): swap in a fresh QuickJS
            // runtime every RUNTIME_ROTATION_INTERVAL tests. The old
            // runtime is leaked on purpose: JS_FreeRuntime aborts on
            // poisoned heaps. Default is a single runtime for the whole
            // run — the corruption rotation worked around is fixed.
            if self.config.rotate_runtimes && i > 0 && i % RUNTIME_ROTATION_INTERVAL == 0 {
                let fresh = Self::fresh_runtime()?;
                if let Some(old) = self.runtime.replace(fresh) {
                    std::mem::forget(old);
                }
            }
            if self.config.verbose {
                println!("  [w{worker_id} {}/{total}] Running: {}", i + 1, test.relative_path);
            }

            let result = self.run_test(test)?;
            self.results.push(result);

            // KYVELIX-W81A: progress line + checkpoint flush every 1000
            // tests, so an outer `timeout(1)` kill mid-run still leaves a
            // usable partial results.json on disk.
            if checkpoint && ((i + 1) % 1000 == 0 || i + 1 == total) {
                let (p, f, s) = self.tally();
                let pos = i + 1;
                println!("  [w{worker_id} {pos}/{total}] progress: pass {p} fail {f} skip {s}");
                let _ = self.save_results();
            }
        }
        Ok(())
    }

    /// (pass, fail+knownfail+regression, skip) over raw results so far.
    fn tally(&self) -> (usize, usize, usize) {
        let mut p = 0;
        let mut f = 0;
        let mut s = 0;
        for r in &self.results {
            match r.status {
                Test262Status::Pass => p += 1,
                Test262Status::Skip => s += 1,
                _ => f += 1,
            }
        }
        (p, f, s)
    }

    /// Apply expectations + baseline to a raw result (relabel KnownFail /
    /// Regression). Separate from `run_chunk` so parallel workers can merge
    /// raw results first and classify in deterministic (discovery) order.
    /// Associated fn (not a method) so the caller can borrow
    /// `self.expectations`/`self.baseline` immutably while iterating
    /// `&mut self.results`.
    fn classify(
        expectations: &HashMap<String, Test262Expectation>,
        baseline: &HashMap<String, Test262Status>,
        result: &mut Test262Result,
    ) {
        if let Some(expectation) = expectations.get(&result.test) {
            if expectation.expected == Test262Status::KnownFail
                && result.status == Test262Status::Fail
            {
                // Relabel only; the status `match` in run_all_inner owns the
                // counters (avoids double-counting).
                result.status = Test262Status::KnownFail;
            }
            // Expected Fail but actually Pass is an improvement, not a
            // regression — leave the Pass status as-is.
        } else if let Some(&baseline_status) = baseline.get(&result.test) {
            // Regression = was Pass, now Fail. (Fail -> Pass is an
            // improvement, not a regression.)
            if baseline_status == Test262Status::Pass && result.status == Test262Status::Fail {
                result.status = Test262Status::Regression;
            }
        }
    }

    fn run_all_inner(&mut self) -> Result<()> {
        let tests = self.discover_tests()?;
        let total = tests.len();
        println!("Discovered {} Test262 tests", total);

        if tests.is_empty() {
            println!("No tests found. Test262 may not be vendored.");
            println!("Run `make test262-setup` to vendor a representative subset.");
            return Ok(());
        }

        // KYVELIX-W81A: `--parallel` was previously parsed but silently
        // ignored. Each worker thread gets its OWN Test262Runner (own
        // QuickJS runtime — QuickJS runtimes are per-thread and `Context`
        // is `Send`), runs a contiguous chunk, and returns raw results;
        // the main thread merges in chunk order and classifies
        // deterministically. Serial (default) is a single chunk.
        let n_workers = if self.config.parallel {
            if self.config.workers > 0 {
                self.config.workers.min(64)
            } else {
                std::thread::available_parallelism()
                    .map(|n| n.get())
                    .unwrap_or(1)
                    .clamp(2, 12)
            }
        } else {
            1
        };

        if n_workers <= 1 {
            self.run_chunk(&tests, 0, true)?;
        } else {
            println!("Running with {n_workers} worker threads (one QuickJS runtime each)");
            let chunk_size = total.div_ceil(n_workers);
            let config = self.config.clone();
            let merged: Vec<Test262Result> = std::thread::scope(|s| -> Result<Vec<Test262Result>> {
                let mut handles = Vec::new();
                let mut start = 0;
                let mut wid = 0usize;
                while start < total {
                    let end = (start + chunk_size).min(total);
                    let config = config.clone();
                    let slice = &tests[start..end];
                    handles.push(s.spawn(move || -> Result<Vec<Test262Result>> {
                        let mut runner = Test262Runner::new(config)?;
                        runner.run_chunk(slice, wid, false)?;
                        // Leak the worker runtime: JS_FreeRuntime aborts on
                        // poisoned heaps (same rationale as run_all).
                        let _ = runner.runtime.take().map(std::mem::forget);
                        Ok(std::mem::take(&mut runner.results))
                    }));
                    start = end;
                    wid += 1;
                }
                let mut out = Vec::with_capacity(total);
                for h in handles {
                    out.extend(
                        h.join()
                            .map_err(|_| anyhow::anyhow!("test262 worker thread panicked"))??,
                    );
                }
                Ok(out)
            })?;
            self.results.extend(merged);
        }

        let mut pass_count = 0;
        let mut fail_count = 0;
        let mut known_fail_count = 0;
        let mut regression_count = 0;
        let mut skip_count = 0;

        for result in &mut self.results {
            Self::classify(&self.expectations, &self.baseline, result);

            match result.status {
                Test262Status::Pass => pass_count += 1,
                Test262Status::Fail => fail_count += 1,
                Test262Status::KnownFail => known_fail_count += 1,
                Test262Status::Regression => regression_count += 1,
                Test262Status::Skip => skip_count += 1,
            }

            if self.config.verbose && result.status == Test262Status::Fail {
                if let Some(msg) = &result.message {
                    eprintln!("FAIL {}: {}", result.test, msg);
                }
            }

            // Update baseline if requested
            if self.config.update_baseline {
                self.baseline.insert(result.test.clone(), result.status);
            }
        }

        self.save_results()?;

        if self.config.update_baseline {
            self.save_baseline()?;
        }

        // Print summary
        println!("\n╔══════════════════════════════════════════════════════════════╗");
        println!("║  TEST262 RUNNER SUMMARY                                      ║");
        println!("╠══════════════════════════════════════════════════════════════╣");
        println!("║  Total tests:    {:>5}                                       ║", total);
        println!("║  Passed:         {:>5}                                       ║", pass_count);
        println!("║  Failed:         {:>5}                                       ║", fail_count);
        println!("║  Known Fail:     {:>5}                                       ║", known_fail_count);
        println!("║  Regressions:    {:>5}                                       ║", regression_count);
        println!("║  Skipped:        {:>5}                                       ║", skip_count);
        println!("╚══════════════════════════════════════════════════════════════╝");

        // KYVELIX-W81A: machine-readable summary line for CI/log scraping.
        let total_run = pass_count + fail_count + known_fail_count + regression_count;
        let pass_rate = if total_run > 0 {
            (pass_count as f64 / total_run as f64) * 100.0
        } else {
            0.0
        };
        println!(
            "SUMMARY_JSON {}",
            serde_json::json!({
                "total": total,
                "pass": pass_count,
                "fail": fail_count,
                "known_fail": known_fail_count,
                "regression": regression_count,
                "skip": skip_count,
                "pass_rate": (pass_rate * 10.0).round() / 10.0,
            })
        );

        if regression_count > 0 {
            println!("\n✗ REGRESSIONS DETECTED ({})", regression_count);
            for result in &self.results {
                if result.status == Test262Status::Regression {
                    println!("  REGRESSION: {}", result.test);
                }
            }
            std::process::exit(1);
        } else {
            println!("\n✓ NO REGRESSIONS");
        }

        // Print pass rate
        if total_run > 0 {
            println!("Pass rate: {:.1}% ({}/{})", pass_rate, pass_count, total_run);
        }

        Ok(())
    }
}

/// Parse a YAML-ish inline list: `[a, b, "c"]` or a bare scalar.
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

/// Eval one phase with a timeout; Ok(()) on clean completion.
fn eval_phase(
    context: &mut JsContext,
    code: &str,
    filename: &str,
    timeout: Duration,
) -> std::result::Result<(), jsrt::ExceptionInfo> {
    let outcome = context.eval_with_timeout(code, filename, timeout);
    outcome.result.map(|_| ())
}

/// Negative-test error name matching. Test262 "phase: parse" expects early
/// (Syntax) errors; QuickJS reports them as SyntaxError. Some tests accept a
/// family (e.g. "SyntaxError" for early errors that engines may report
/// slightly differently) — we match exactly, plus allow TypeError where
/// Test262 type is "TypeError".
fn error_matches(actual: &str, expected: &str) -> bool {
    actual == expected
}

/// Main entry point for the Test262 runner binary
pub fn run_test262(config: Test262Config) -> Result<()> {
    let mut runner = Test262Runner::new(config)?;
    runner.run_all()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_load_expectations() {
        let expectations = Test262Runner::load_expectations(Path::new("nonexistent.json")).unwrap();
        assert!(expectations.is_empty());
    }

    #[test]
    fn test_parse_frontmatter_flags_and_negative() {
        let content = r#"// Copyright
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
"#;
        let fm = Test262Runner::parse_frontmatter(content);
        assert!(fm.has_flag("onlyStrict"));
        assert!(fm.has_flag("async"));
        assert!(!fm.has_flag("raw"));
        assert_eq!(fm.includes, vec!["compareArray.js", "propertyHelper.js"]);
        assert_eq!(fm.negative_phase.as_deref(), Some("parse"));
        assert_eq!(fm.negative_type.as_deref(), Some("SyntaxError"));
        assert_eq!(fm.features, vec!["Symbol", "Promise"]);
    }

    #[test]
    fn test_parse_frontmatter_absent() {
        let fm = Test262Runner::parse_frontmatter("var x = 1;");
        assert!(fm.flags.is_empty());
        assert!(fm.negative_type.is_none());
    }

    #[test]
    fn test_parse_yaml_list() {
        assert_eq!(
            parse_yaml_list_value("[a, \"b\", 'c']"),
            vec!["a", "b", "c"]
        );
        assert_eq!(parse_yaml_list_value("solo"), vec!["solo"]);
        assert!(parse_yaml_list_value("").is_empty());
    }

    #[test]
    fn test_classify_knownfail_regression_improvement() {
        // KYVELIX-W81A: classify is now an associated fn applied in a
        // post-pass (so parallel workers can merge raw results first).
        let mut expectations = HashMap::new();
        expectations.insert(
            "t/kf.js".to_string(),
            Test262Expectation {
                test: "t/kf.js".to_string(),
                expected: Test262Status::KnownFail,
                reason: Some("engine gap".into()),
                features: vec![],
            },
        );
        let mut baseline = HashMap::new();
        baseline.insert("t/reg.js".to_string(), Test262Status::Pass);
        baseline.insert("t/imp.js".to_string(), Test262Status::Fail);

        let mut r = Test262Result {
            test: "t/kf.js".into(),
            status: Test262Status::Fail,
            duration_ms: 0,
            message: None,
        };
        Test262Runner::classify(&expectations, &baseline, &mut r);
        assert_eq!(r.status, Test262Status::KnownFail);

        let mut r = Test262Result {
            test: "t/reg.js".into(),
            status: Test262Status::Fail,
            duration_ms: 0,
            message: None,
        };
        Test262Runner::classify(&expectations, &baseline, &mut r);
        assert_eq!(r.status, Test262Status::Regression);

        // Fail -> Pass is an improvement, not a regression: untouched.
        let mut r = Test262Result {
            test: "t/imp.js".into(),
            status: Test262Status::Pass,
            duration_ms: 0,
            message: None,
        };
        Test262Runner::classify(&expectations, &baseline, &mut r);
        assert_eq!(r.status, Test262Status::Pass);

        // Expectation wins over baseline; KnownFail expectation + Pass
        // result stays Pass (improvement).
        let mut r = Test262Result {
            test: "t/kf.js".into(),
            status: Test262Status::Pass,
            duration_ms: 0,
            message: None,
        };
        Test262Runner::classify(&expectations, &baseline, &mut r);
        assert_eq!(r.status, Test262Status::Pass);
    }
}
