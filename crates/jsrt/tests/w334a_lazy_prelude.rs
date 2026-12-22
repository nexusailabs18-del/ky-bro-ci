//! KYVELIX-W334A — the lazy-pre prelude install path.
//!
//! Pins the two W334A audit fixes:
//!
//! 1. **Runtime backend check** — the compile-time `backend-jsc` gate is not
//!    a decision: the selector can still hand a world to QuickJS on a
//!    `backend-jsc` build. `split_lazy_assignments` therefore returns an
//!    eager source that is free on *every* backend (so evaluating it before
//!    the downcast is harmless), and `jsc_context()` is the runtime check a
//!    caller uses to order the eager work after it.
//! 2. **Fail-closed atomic install** — `install_lazy_globals_from_source`
//!    evaluates the helper body, installs one getter per assignment, logs
//!    every individual failure, and rolls back the whole install if any
//!    single one fails. A world never keeps a partial lazy prelude.
//!
//! Diagnostic (env-gated, no-op when unset):
//! `KYVELIX_W334A_PRELUDE=<path/to/prelude.js> cargo test -p jsrt \
//!   --test w334a_lazy_prelude -- --nocapture` prints the split shape of a
//! real prelude (source size, assignment count, helper-body size).

use jsrt::engine::{JsContextHandle, JsEngine, RuntimeOptions};

/// Eval `expr` in `ctx` and return it as a JSON value.
fn eval_json(ctx: &mut dyn JsContextHandle, expr: &str) -> serde_json::Value {
    let code = format!("JSON.stringify({expr})");
    let value = ctx
        .eval_and_run_jobs(&code, "w334a-probe.js")
        .unwrap_or_else(|e| panic!("eval failed for `{expr}`: {e}"));
    let raw = value.to_json();
    let text = match raw.as_str() {
        Some(s) => s.to_string(),
        None => panic!("no JSON string for `{expr}`: {raw}"),
    };
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("bad JSON for `{expr}`: {text} ({e})"))
}

fn eval_str(ctx: &mut dyn JsContextHandle, expr: &str) -> String {
    eval_json(ctx, &format!("String({expr})"))
        .as_str()
        .unwrap_or_default()
        .to_string()
}

/// A QuickJS world through the engine-agnostic seam.
fn quickjs_world() -> Box<dyn JsContextHandle> {
    jsrt::backends::quickjs::QuickJsEngine
        .new_runtime(RuntimeOptions::default())
        .expect("quickjs runtime")
        .new_context()
        .expect("quickjs context")
}

// -------------------------------------------------------------------
// Split shape (every build — no JSC needed)
// -------------------------------------------------------------------

/// The eager source is a free no-op: evaluating it must not define (or
/// clobber) a single global, on any backend. This is what makes the
/// compile-time-gated eager eval harmless when the selected engine is not
/// JavaScriptCore.
#[test]
fn w334a_eager_source_is_a_free_noop() {
    let (eager, assignments) = jsrt::split_lazy_assignments(
        "var helper = 1;\n\
         globalThis.A = helper + 1;\n\
         globalThis.B = function () { return 2; };\n",
    );
    assert_eq!(eager, jsrt::LAZY_PRELUDE_EAGER_NOOP);
    assert_eq!(assignments.len(), 2);
    assert_eq!(assignments[0].0, "A");
    assert_eq!(assignments[0].1, "helper + 1");
    assert_eq!(assignments[1].0, "B");

    let mut ctx = quickjs_world();
    let before = eval_str(&mut *ctx, "Object.getOwnPropertyNames(globalThis).sort().join(',')");
    ctx.eval(&eager, "dom-prelude-eager").expect("eager eval");
    let after = eval_str(&mut *ctx, "Object.getOwnPropertyNames(globalThis).sort().join(',')");
    assert_eq!(before, after, "the eager source must define nothing");
}

/// The helper body keeps every non-assignment statement and stubs each
    /// lazy initializer to `void 0` — it is what the JSC installer evaluates
    /// before the getters fire, so the top-level helpers the initializers
    /// reference still exist.
#[test]
fn w334a_helper_body_keeps_helpers_stubs_initializers() {
    let source = "var __w334a_base = 41;\n\
                  function __w334a_helper(x) { return x + 1; }\n\
                  globalThis.A = __w334a_base;\n\
                  globalThis.B = __w334a_helper(1);\n";
    let body = jsrt::lazy_prelude_body(source);
    assert!(body.contains("globalThis.A = void 0;"), "initializers stub: {body}");
    assert!(body.contains("globalThis.B = void 0;"), "initializers stub: {body}");
    assert!(!body.contains("__w334a_helper(1)"), "no initializer compiles: {body}");
    assert!(body.contains("var __w334a_base = 41;"), "helpers stay: {body}");
    assert!(body.contains("function __w334a_helper"), "helpers stay: {body}");

    let mut ctx = quickjs_world();
    ctx.eval(&body, "body.js").expect("helper body eval");
    assert_eq!(eval_str(&mut *ctx, "typeof __w334a_helper"), "function");
    assert_eq!(eval_json(&mut *ctx, "__w334a_base"), 41);
    assert_eq!(
        eval_str(&mut *ctx, "typeof globalThis.A"),
        "undefined",
        "the body only stubs the lazy assignments"
    );
}

/// Strings, template literals, regexes, nested braces, the guarded
/// `typeof ... === 'undefined'` form and multi-line initializers all have to
/// survive the scan — a half-extracted initializer is a syntax error at
/// install time (and would fail the whole prelude closed).
#[test]
fn w334a_extract_handles_tricky_initializers() {
    let source = r#"
globalThis.S = "a;b } c";
globalThis.T = `t ${ { x: 1 }.x }; tail`;
globalThis.R = /;}/g;
globalThis.M = {
  deep: function () {
    if (true) { return [1, 2, 3]; }
    return null;
  },
};
if (typeof globalThis.G === 'undefined') { globalThis.G = 5; }
globalThis.P = (function () { return 1; })();
"#;
    let assignments = jsrt::extract_lazy_assignments(source);
    let names: Vec<&str> = assignments.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(names, vec!["S", "T", "R", "M", "G", "P"]);

    assert_eq!(assignments[0].1, "\"a;b } c\"");
    assert!(
        assignments[2].1.starts_with("/;}/g"),
        "regex kept whole: {}",
        assignments[2].1
    );
    assert!(
        assignments[3].1.contains("return [1, 2, 3];"),
        "multiline kept whole: {}",
        assignments[3].1
    );
    assert_eq!(assignments[4].1, "5");

    // Every extracted initializer must be a valid expression by itself.
    let mut ctx = quickjs_world();
    for (name, initializer) in &assignments {
        let probe = format!("JSON.stringify(typeof ({initializer}))");
        ctx.eval(&probe, "w334a-probe.js")
            .unwrap_or_else(|e| panic!("initializer for {name} is not an expression: {initializer} ({e})"));
    }
}

/// The real dom prelude installs its globals **inside** `if (...) { ... }`
/// blocks. A statement terminated at depth 0 instead of the depth it
/// started at swallows the rest of the file into one bogus initializer —
/// that runaway is what previously reduced the whole 4 MB prelude to ten
/// "assignments", one of them 3.9 MB long.
#[test]
fn w334a_block_nested_assignment_terminates_at_its_own_depth() {
    let source = "function __w334a_noop() { return /a;b/; }\n\
                  if (typeof globalThis.A === 'undefined') {\n\
                      globalThis.A = class A { m() { return 1; } };\n\
                      globalThis.B = 2;\n\
                  }\n\
                  // globalThis.Commented = 'not an assignment';\n\
                  /* globalThis.BlockCommented = 2; don't } */\n\
                  globalThis.C = 3;\n";
    let assignments = jsrt::extract_lazy_assignments(source);
    let names: Vec<&str> = assignments.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(names, vec!["A", "B", "C"], "only the real assignments");
    assert!(assignments[0].1.contains("class A"), "whole class: {}", assignments[0].1);
    assert_eq!(assignments[1].1, "2");
    assert_eq!(assignments[2].1, "3");

    // The helper body stays a valid program — a block whose only content was
    // a lazy assignment becomes an empty block, not a syntax error.
    let body = jsrt::lazy_prelude_body(source);
    let mut ctx = quickjs_world();
    ctx.eval(&body, "body.js").expect("helper body must stay a valid program");
    assert_eq!(eval_str(&mut *ctx, "typeof globalThis.A"), "undefined");
    assert_eq!(eval_str(&mut *ctx, "typeof globalThis.C"), "undefined");
    assert_eq!(eval_str(&mut *ctx, "typeof __w334a_noop"), "function");

    // Member targets (`globalThis.X.y =`), compound and comparison operators
    // are not lazy assignments — they stay in the eager body.
    let source2 = "globalThis.X = 1;\n\
                   globalThis.Y.prototype.f = function () { return 1; };\n\
                   globalThis.X ||= 2;\n\
                   if (globalThis.X === 1) { globalThis.X += 1; }\n\
                   globalThis.Z = 3;\n";
    let names2: Vec<String> = jsrt::extract_lazy_assignments(source2)
        .into_iter()
        .map(|(name, _)| name)
        .collect();
    assert_eq!(names2, vec!["X", "Z"], "only plain `globalThis.NAME =` sites");

    // An assignment inside an expression (`(globalThis.X = expr).push(m)`)
    // is not a statement: stubbing it would leave
    // `(globalThis.X = void 0;)` — a syntax error in the helper body.
    let source3 = "var __w334a_log = [];\n\
                   (globalThis.__w334aDbg = __w334a_log || []).push('x');\n\
                   globalThis.Ok = 1;\n";
    let names3: Vec<String> = jsrt::extract_lazy_assignments(source3)
        .into_iter()
        .map(|(name, _)| name)
        .collect();
    assert_eq!(names3, vec!["Ok"], "expression-position assignments stay eager");
    let body3 = jsrt::lazy_prelude_body(source3);
    let mut ctx3 = quickjs_world();
    ctx3.eval(&body3, "body.js")
        .expect("helper body must stay a valid program");
    assert_eq!(eval_json(&mut *ctx3, "__w334a_log.length"), 1);
    assert_eq!(eval_str(&mut *ctx3, "typeof globalThis.Ok"), "undefined");
}

/// Diagnostic: report the split shape of a real prelude (no assertions —
/// the numbers are the evidence for the memory report).
#[test]
fn w334a_real_prelude_split_stats() {
    let Ok(path) = std::env::var("KYVELIX_W334A_PRELUDE") else {
        return;
    };
    let source = std::fs::read_to_string(&path).expect("read prelude");
    let assignments = jsrt::extract_lazy_assignments(&source);
    let body = jsrt::lazy_prelude_body(&source);
    eprintln!(
        "[w334a] prelude {path}: source={}B assignments={} body={}B ({:.1}% of source)",
        source.len(),
        assignments.len(),
        body.len(),
        100.0 * body.len() as f64 / source.len().max(1) as f64,
    );
    // Per-assignment shape: a runaway expression (one initializer holding a
    // large share of the source) is the extractor's known failure mode.
    let mut by_size: Vec<(&str, usize)> = assignments
        .iter()
        .map(|(name, initializer)| (name.as_str(), initializer.len()))
        .collect();
    by_size.sort_by_key(|(_, len)| std::cmp::Reverse(*len));
    for (name, len) in by_size.iter().take(12) {
        eprintln!("[w334a]   lazy global {name}: initializer={len}B");
    }
    // The helper body must be a valid program, and every initializer must be
    // a valid expression — otherwise the fail-closed install rejects the
    // prelude and the caller has to install it eagerly.
    let mut ctx = quickjs_world();
    match ctx.eval(&body, "w334a-body.js") {
        Ok(_) => eprintln!("[w334a]   helper body: OK ({}B)", body.len()),
        Err(e) => {
            eprintln!("[w334a]   helper body: FAILED — {e:?}");
            // Dump the body next to the log so a syntax error can be located
            // by line (outside the repository).
            let dump = std::env::temp_dir().join("w334a-body.js");
            if std::fs::write(&dump, &body).is_ok() {
                eprintln!("[w334a]   helper body dumped to {}", dump.display());
            }
        }
    }
    let mut bad = 0usize;
    for (name, initializer) in &assignments {
        let probe = format!("JSON.stringify(typeof ({initializer}))");
        match ctx.eval(&probe, "w334a-probe.js") {
            Ok(_) => {}
            Err(e) => {
                bad += 1;
                eprintln!("[w334a]   initializer NOT an expression: {name} — {e}");
                if bad <= 2 {
                    let head: String = initializer.chars().take(120).collect();
                    eprintln!("[w334a]     head: {head}");
                }
            }
        }
    }
    eprintln!(
        "[w334a]   initializers: {} ok, {} not-an-expression",
        assignments.len() - bad,
        bad
    );
    let referenced = jsrt::lazy_names_referenced_by_body(&body, &assignments);
    eprintln!(
        "[w334a]   body references {}/{} lazy globals → not lazy-able: {}",
        referenced.len(),
        assignments.len(),
        referenced.iter().take(8).cloned().collect::<Vec<_>>().join(", "),
    );
}

// -------------------------------------------------------------------
// JavaScriptCore: atomic fail-closed install + runtime backend check
// -------------------------------------------------------------------

#[cfg(feature = "backend-jsc")]
mod jsc {
    use super::{eval_json, eval_str};
    use jsrt::backends::jsc::{JscContext, JscEngine, JscRuntime};
    use jsrt::engine::{JsEngine, RuntimeOptions};

    /// A concrete JSC context with the Web API registry installed (the CDP
    /// call order).
    fn mk() -> JscContext {
        let engine = JscEngine::new().expect("JscEngine::new");
        let mut ctx = JscRuntime::new()
            .new_context_concrete()
            .expect("new_context_concrete");
        engine.create_web_api_registry().register_all(&mut ctx);
        ctx
    }

    const PRELUDE: &str = r#"
var __w334a_base = 41;
function __w334a_helper(x) { return x + 1; }
globalThis.W334aA = __w334a_base;
globalThis.W334aB = __w334a_helper(1);
globalThis.W334aSideEffect = (globalThis.__w334a_fired = (globalThis.__w334a_fired || 0) + 1, 7);
globalThis.W334aDeep = { list: [1, 2, 3], nested: function () { return 4; } };
"#;

    /// The happy path is atomic and *lazy*: the helper body runs, every
    /// assignment becomes a getter, untouched globals are never compiled,
    /// and the count matches the assignments found.
    #[test]
    fn w334a_lazy_install_succeeds_and_stays_lazy() {
        let mut ctx = mk();
        let installed = ctx
            .install_lazy_globals_from_source(PRELUDE)
            .expect("lazy prelude install");
        assert_eq!(installed, 4, "one getter per assignment");

        // The helper body ran: the initializers' dependencies exist.
        assert_eq!(eval_str(&mut ctx, "typeof __w334a_helper"), "function");

        // Values resolve on first access (the getter replaces itself).
        assert_eq!(eval_json(&mut ctx, "globalThis.W334aA"), 41);
        assert_eq!(eval_json(&mut ctx, "globalThis.W334aB"), 2);
        assert_eq!(eval_json(&mut ctx, "globalThis.W334aDeep.nested()"), 4);

        // Nothing was initialized before it was touched.
        assert_eq!(eval_json(&mut ctx, "globalThis.__w334a_fired || 0"), 0);
        assert_eq!(eval_json(&mut ctx, "globalThis.W334aSideEffect"), 7);
        assert_eq!(eval_json(&mut ctx, "globalThis.__w334a_fired"), 1);

        // A not-yet-touched global is still a getter, not a compiled value.
        let mut fresh = mk();
        fresh
            .install_lazy_globals_from_source(PRELUDE)
            .expect("lazy prelude install");
        assert_eq!(
            eval_str(
                &mut fresh,
                "typeof Object.getOwnPropertyDescriptor(globalThis, 'W334aA').get"
            ),
            "function",
            "W334aA must still be a lazy getter"
        );
    }

    /// Audit fix 2: a single failing install fails the whole call closed and
    /// rolls back the getters it already installed — no partial prelude.
    #[test]
    fn w334a_lazy_install_fails_closed_and_rolls_back() {
        // The bad initializer is bounded by its own `;` — an unterminated
        // statement is left in the eager body instead (fail closed there).
        let source = "var __w334a_ok = 7;\n\
                      globalThis.W334aGood = __w334a_ok;\n\
                      globalThis.W334aGood2 = __w334a_ok * 2;\n\
                      globalThis.W334aBad = @;\n";
        let mut ctx = mk();
        let err = ctx
            .install_lazy_globals_from_source(source)
            .expect_err("a single bad initializer must fail the call");
        assert!(err.contains("W334aBad"), "evidence names the failure: {err}");
        assert!(err.contains("1/3"), "evidence counts the failure: {err}");
        assert!(err.contains("rolled back 2"), "evidence reports the rollback: {err}");

        // Rollback: no lazy getter survives (the helper body is plain code
        // and stays — the caller's eager fallback redefines it).
        assert_eq!(eval_str(&mut ctx, "typeof globalThis.W334aGood"), "undefined");
        assert_eq!(eval_str(&mut ctx, "typeof globalThis.W334aGood2"), "undefined");
        assert_eq!(eval_str(&mut ctx, "typeof globalThis.W334aBad"), "undefined");
        assert_eq!(eval_str(&mut ctx, "typeof __w334a_ok"), "number");
    }

    /// A prelude whose load-time body reads the globals it installs is not
    /// lazy-able — and the rejection must be **static** (free): the body is
    /// never evaluated, so nothing is parsed twice and no side effect runs.
    #[test]
    fn w334a_body_dependency_rejects_statically_and_cheaply() {
        let source = "var __w334a_marker = 1;\n\
                      globalThis.W334aA = class A { m() { return 1; } };\n\
                      Object.defineProperty(globalThis.W334aA, 'name', { value: 'A' });\n\
                      globalThis.W334aB = 2;\n";
        let mut ctx = mk();
        let err = ctx
            .install_lazy_globals_from_source(source)
            .expect_err("a body that reads the deferred globals must fail closed");
        assert!(err.contains("not lazy-able"), "{err}");
        assert!(err.contains("W334aA"), "evidence names the dependent global: {err}");
        // The rejection is static: the body never ran, so its side effect
        // (and its parse cost) is not paid.
        assert_eq!(
            eval_str(&mut ctx, "typeof __w334a_marker"),
            "undefined",
            "the body must not have been evaluated"
        );

        // The pure helper reports the same dependency.
        let assignments = jsrt::extract_lazy_assignments(source);
        let body = jsrt::lazy_prelude_body(source);
        let referenced = jsrt::lazy_names_referenced_by_body(&body, &assignments);
        assert_eq!(referenced, vec!["W334aA".to_string()]);
        // A lazy-safe body references none of its own assignments.
        let safe = "var __w334a_base = 41;\nglobalThis.Ok = __w334a_base;\n";
        let safe_assignments = jsrt::extract_lazy_assignments(safe);
        let safe_body = jsrt::lazy_prelude_body(safe);
        assert!(jsrt::lazy_names_referenced_by_body(&safe_body, &safe_assignments).is_empty());
        // …and the `void 0` stubs themselves do not count as references.
        assert!(
            jsrt::lazy_names_referenced_by_body("globalThis.Ok = void 0;", &safe_assignments).is_empty(),
            "the splitter's own stubs are not references"
        );
    }

    /// A source with no lazy assignments is not a lazy-prelude shape: fail
    /// closed so the caller installs it eagerly instead.
    #[test]
    fn w334a_lazy_install_requires_a_lazy_shape() {
        let mut ctx = mk();
        let err = ctx
            .install_lazy_globals_from_source("var x = 1; function f() { return x; }")
            .expect_err("no assignments must fail closed");
        assert!(err.contains("lazy-prelude shape"), "{err}");
    }

    /// The env kill switch forces the eager path without a rebuild.
    #[test]
    fn w334a_env_kill_switch_fails_closed() {
        let mut ctx = mk();
        std::env::set_var("KYVELIX_JSC_LAZY_PRELUDE", "0");
        let err = ctx
            .install_lazy_globals_from_source(PRELUDE)
            .expect_err("the kill switch must fail closed");
        std::env::remove_var("KYVELIX_JSC_LAZY_PRELUDE");
        assert!(err.contains("KYVELIX_JSC_LAZY_PRELUDE"), "{err}");
        assert_eq!(eval_str(&mut ctx, "typeof globalThis.W334aA"), "undefined");

        // …and the path is live again afterwards.
        assert!(ctx.install_lazy_globals_from_source(PRELUDE).is_ok());
    }

    /// Audit fix 1: the runtime backend check. A QuickJS world on a
    /// `backend-jsc` build answers `None`, a JSC world answers `Some`.
    #[test]
    fn w334a_runtime_backend_check() {
        let mut quickjs = super::quickjs_world();
        assert!(
            jsrt::jsc_context(&*quickjs).is_none(),
            "a QuickJS world must not be mistaken for JSC"
        );

        let jsc = mk();
        let checked = jsrt::jsc_context(&jsc).expect("a JSC world must be recognised at runtime");
        assert!(
            std::ptr::eq(checked, &jsc),
            "the recognised context must be the same object, not a copy"
        );
        let _ = quickjs.eval("1+1", "keepalive.js");
    }
}
