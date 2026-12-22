//! KYVELIX-W159A — hard-failure classification on the real QuickJS eval
//! paths.
//!
//! W127A gave the selector an `ErrorKind` vocabulary and a
//! `FallbackPolicy`; this suite proves the vocabulary is actually fed by
//! the engine: a real deadline, a real stack overflow and a real heap-cap
//! trip each classify into the kind the fallback decision expects, and an
//! ordinary (or in-page-caught) exception classifies as nothing at all.
//!
//! Everything goes through the real eval paths — the low-level
//! `jsrt::Context` and the engine-agnostic `QuickJsEngine` seam — so a
//! regression in either conversion is caught here.

use jsrt::classify::{classify_exception, JsErrorClassify};
use jsrt::engine::{JsContextHandle, JsEngine, RuntimeOptions};
use jsrt::runtime::RuntimeOptions as ShellRuntimeOptions;
use jsrt::selector::ErrorKind;
use jsrt::backends::quickjs::QuickJsEngine;
use jsrt::{Context, Runtime};
use std::time::Duration;

fn engine_ctx(options: RuntimeOptions) -> Box<dyn JsContextHandle> {
    let engine = QuickJsEngine;
    let rt = engine.new_runtime(options).expect("runtime");
    rt.new_context().expect("context")
}

fn default_ctx() -> Box<dyn JsContextHandle> {
    engine_ctx(RuntimeOptions::default())
}

/// A shell-style runtime with an explicit heap cap.
fn capped_ctx(limit: usize) -> (Runtime, Context) {
    let rt = Runtime::with_options(ShellRuntimeOptions {
        memory_limit: limit,
        max_stack_size: jsrt::runtime::DEFAULT_MAX_STACK_SIZE,
        can_block: true,
    })
    .expect("runtime");
    let ctx = rt.new_context().expect("context");
    (rt, ctx)
}

/// Runaway script + a real eval deadline → `ErrorKind::Deadline`.
#[test]
fn w159a_deadline_classifies_as_deadline() {
    let (_rt, mut ctx) = capped_ctx(jsrt::runtime::DEFAULT_MEMORY_LIMIT);
    let t0 = std::time::Instant::now();
    let err = ctx
        .eval_with_timeout_classified("while (true) {}", "loop.js", Duration::from_millis(250))
        .err()
        .expect("runaway script must be interrupted");
    assert!(
        t0.elapsed() < Duration::from_secs(5),
        "deadline did not fire: {:?}",
        t0.elapsed()
    );
    assert_eq!(err.kind(), Some(ErrorKind::Deadline), "got: {err}");
    assert!(err.is_hard_failure());
    assert!(err.to_string().contains("deadline"));

    // The engine-agnostic seam classifies the same failure identically.
    let mut ectx = default_ctx();
    let eerr = ectx
        .eval_with_timeout("while (true) {}", "loop.js", Duration::from_millis(250))
        .err()
        .expect("runaway script must be interrupted");
    assert_eq!(eerr.classify(), Some(ErrorKind::Deadline), "got: {eerr}");
    assert!(eerr.is_hard_failure());

    // The context survives the interrupt (the failure is the script's,
    // not the engine's).
    let out = ctx.eval("'alive'", "loop.js").result.expect("eval after interrupt");
    assert_eq!(out.value, Some(serde_json::json!("alive")));
}

/// Uncaught infinite recursion → `ErrorKind::StackOverflow`.
#[test]
fn w159a_uncaught_recursion_classifies_as_stack_overflow() {
    let (_rt, mut ctx) = capped_ctx(jsrt::runtime::DEFAULT_MEMORY_LIMIT);
    let err = ctx
        .eval_classified("(function f() { return 1 + f(); })()", "deep.js")
        .err()
        .expect("infinite recursion must throw");
    assert_eq!(err.kind(), Some(ErrorKind::StackOverflow), "got: {err}");

    // Same through the engine-agnostic seam.
    let mut ectx = default_ctx();
    let eerr = ectx
        .eval("(function f() { return 1 + f(); })()", "deep.js")
        .err()
        .expect("infinite recursion must throw");
    assert_eq!(eerr.classify(), Some(ErrorKind::StackOverflow), "got: {eerr}");
}

/// The SAME recursion, caught inside the page, must NOT classify: the
/// `try` consumed it before it ever reached the error path.
#[test]
fn w159a_caught_range_error_never_reaches_the_classifier() {
    let (_rt, mut ctx) = capped_ctx(jsrt::runtime::DEFAULT_MEMORY_LIMIT);
    let out = ctx
        .eval(
            "var r = 'none'; \
             try { (function f() { return 1 + f(); })(); } \
             catch (e) { r = e.name + ':' + e.message; } \
             r",
            "deep.js",
        )
        .result
        .expect("an in-page-caught exception is a successful eval");
    let s = out.value.as_ref().and_then(|v| v.as_str()).unwrap().to_string();
    assert!(
        s.starts_with("RangeError:"),
        "expected a caught RangeError, got: {s}"
    );
    // No error object exists at all, so there is nothing to classify —
    // the fallback decision is never consulted.

    // Same through the engine-agnostic seam.
    let mut ectx = default_ctx();
    let v = ectx
        .eval(
            "var r = 'none'; \
             try { (function f() { return 1 + f(); })(); } \
             catch (e) { r = e.name; } \
             r",
            "deep.js",
        )
        .expect("caught exception is a successful eval");
    assert_eq!(v.to_display_string(), "RangeError");
}

/// A page's own `throw` / `TypeError` is normal behaviour: no kind.
#[test]
fn w159a_ordinary_exceptions_do_not_classify() {
    let (_rt, mut ctx) = capped_ctx(jsrt::runtime::DEFAULT_MEMORY_LIMIT);
    for code in [
        "throw new TypeError('page bug')",
        "null.x",
        "undefinedFn()",
        "JSON.parse('{')",
        // A RangeError a page can catch and recover from.
        "new Array(-1)",
    ] {
        let err = ctx
            .eval_classified(code, "page.js")
            .err()
            .unwrap_or_else(|| panic!("{code} should throw"));
        assert_eq!(err.kind(), None, "{code} should not classify: {err}");
        assert!(!err.is_hard_failure(), "{code} should not be a hard failure");
    }

    // Same through the engine-agnostic seam.
    let mut ectx = default_ctx();
    for code in ["throw new TypeError('page bug')", "null.x", "new Array(-1)"] {
        let eerr = ectx
            .eval(code, "page.js")
            .err()
            .unwrap_or_else(|| panic!("{code} should throw"));
        assert_eq!(eerr.classify(), None, "{code} should not classify: {eerr}");
    }
}

/// Heap cap (`JS_SetMemoryLimit`) trip → `ErrorKind::Oom`.
#[test]
fn w159a_memory_cap_classifies_as_oom() {
    // A 4 MiB cap: the 2^21-element JSON.parse needs ~45 MiB.
    let (_rt, mut ctx) = capped_ctx(4 * 1024 * 1024);
    let code = r#"var body = "0,"; for (var i = 0; i < 21; i++) body = body + body; JSON.parse('[' + body + '0]')"#;
    let err = ctx
        .eval_classified(code, "repro.js")
        .err()
        .expect("4 MiB cap should trip");
    assert_eq!(err.kind(), Some(ErrorKind::Oom), "got: {err}");

    // The low-level `ExceptionInfo` classifier agrees.
    let exc = jsrt::ExceptionInfo {
        name: "InternalError".to_string(),
        message: "out of memory".to_string(),
        stack: Vec::new(),
        raw_stack: String::new(),
    };
    assert_eq!(classify_exception(&exc), Some(ErrorKind::Oom));
}

/// The same parse succeeds with the default (unlimited) engine heap, so
/// the OOM above is the cap and not a parser bug.
#[test]
fn w159a_same_parse_succeeds_without_the_cap() {
    let (_rt, mut ctx) = capped_ctx(jsrt::runtime::DEFAULT_MEMORY_LIMIT);
    let out = ctx
        .eval(
            r#"var body = "0,"; for (var i = 0; i < 21; i++) body = body + body; JSON.parse('[' + body + '0]').length"#,
            "repro.js",
        )
        .result
        .expect("unlimited heap should parse");
    assert_eq!(
        out.value.as_ref().and_then(|v| v.as_f64()),
        Some(2097153.0)
    );
}

/// Engine-level (non-JS) failure → `ErrorKind::Internal`.
#[test]
fn w159a_engine_level_failure_classifies_as_internal() {
    // `compile_bytecode` rejects an empty source with a jsrt engine error
    // (name `EngineError`), not a JS exception.
    let (_rt, mut ctx) = capped_ctx(jsrt::runtime::DEFAULT_MEMORY_LIMIT);
    let exc = ctx
        .compile_bytecode("", "empty.js")
        .err()
        .expect("empty source must fail");
    assert_eq!(exc.name, jsrt::context::ENGINE_ERROR_NAME, "got: {exc}");
    assert_eq!(classify_exception(&exc), Some(ErrorKind::Internal), "got: {exc}");

    // A corrupt bytecode blob is reported by QuickJS's reader as an
    // ordinary (catchable) SyntaxError — not a hard engine failure, so it
    // must not move a tab onto another backend.
    let mut ectx = default_ctx();
    let err = ectx
        .eval_bytecode(&[0u8, 1, 2, 3, 4, 5, 6, 7], "blob.js")
        .err()
        .expect("garbage blob must fail closed");
    assert_eq!(err.classify(), None, "got: {err}");
}

/// A successful eval produces no error, hence nothing to classify.
#[test]
fn w159a_success_is_not_a_failure() {
    let (_rt, mut ctx) = capped_ctx(jsrt::runtime::DEFAULT_MEMORY_LIMIT);
    let out = ctx.eval("6 * 7", "probe.js").result.expect("eval");
    assert_eq!(out.value.as_ref().and_then(|v| v.as_f64()), Some(42.0));

    let mut ectx = default_ctx();
    let v = ectx.eval("6 * 7", "probe.js").expect("eval");
    assert_eq!(v.to_json().as_f64(), Some(42.0));
}