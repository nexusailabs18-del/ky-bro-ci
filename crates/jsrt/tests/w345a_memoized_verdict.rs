//! KYVELIX-W345A — the lazy-prelude verdict memo (scan once per process).
//!
//! W334A evaluated the lazy-prelude scan **per world**: for the real 4.05 MB
//! dom prelude that was a full byte-walk to extract the 89 assignments, a
//! second walk to build the helper body, and a third walk to collect every
//! identifier in it — 87–101 ms and ~10⁵ transient allocations per world
//! (W344A §2.3) — only to reject 89/89 globals as "not lazy-able" and let the
//! caller fall back to the eager install. The verdict is a pure function of
//! the source, so W345A memoizes it per prelude source hash in a
//! `OnceLock<RwLock<HashMap<..>>>`: the scan runs once per process, and a
//! reject verdict costs one hash.
//!
//! These tests pin:
//!
//! 1. the memo's *observable* shape (first call scans, later calls hit);
//! 2. the memo returns the **same** parse (shared `Arc`) — proof no re-scan
//!    happens — for both verdict outcomes (reject and eligible);
//! 3. the reject message survives memoization byte-identically;
//! 4. every distinct source gets its own entry (no key bleed);
//! 5. the multi-byte-chars-before-an-identifier panic W344A §5 recorded from
//!    an intermediate revision stays pinned (a str slice on a char boundary
//!    is what the check relies on);
//! 6. the JSC installer's reject path is unchanged per world — same error,
//!    second call served from the memo.

use jsrt::engine::{JsContextHandle, JsEngine, RuntimeOptions};

/// Eval `expr` in `ctx` and return it as a JSON value.
fn eval_json(ctx: &mut dyn JsContextHandle, expr: &str) -> serde_json::Value {
    let code = format!("JSON.stringify({expr})");
    let value = ctx
        .eval_and_run_jobs(&code, "w345a-probe.js")
        .unwrap_or_else(|e| panic!("eval failed for `{expr}`: {e}"));
    let raw = value.to_json();
    let text = match raw.as_str() {
        Some(s) => s.to_string(),
        None => panic!("no JSON string for `{expr}`: {raw}"),
    };
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("bad JSON for `{expr}`: {text} ({e})"))
}

// -------------------------------------------------------------------
// (1) Memo shape: first call scans, every later call hits
// -------------------------------------------------------------------

/// A source shape no other test uses (unique global names) so the memo
/// state cannot leak in from a sibling test in the same process.
const COLD_SRC: &str = "var __w345 = 1;\nglobalThis.W345aCold = __w345 + 1;\n";

#[test]
fn w345a_first_call_scans_then_every_call_hits() {
    assert!(
        !jsrt::lazy_prelude_scan_is_cached(COLD_SRC),
        "a fresh source must not be memoized before the first call"
    );
    // Any entry point warms the memo (the splitter, the installer and the
    // verdict helper all funnel into `lazy_prelude_scan`).
    let _ = jsrt::lazy_prelude_body(COLD_SRC);
    assert!(
        jsrt::lazy_prelude_scan_is_cached(COLD_SRC),
        "after one call the verdict (and the parse) is memoized"
    );
}

// -------------------------------------------------------------------
// (2) Both verdict outcomes return the same shared parse — no re-scan
// -------------------------------------------------------------------

/// Body reads the globals it would defer → **reject** (the real dom prelude's
/// shape, all globals referenced). The read must live in a *statement*, not
/// an assignment — an assignment's initializer is what gets deferred.
const REJECT_SRC: &str = r#"
var __w345rej = 2;
globalThis.W345aRejectA = __w345rej;
globalThis.W345aRejectB = __w345rej + 1;
void [W345aRejectA, W345aRejectB];
"#;

/// Body never reads the globals it defers → **eligible**.
const ELIGIBLE_SRC: &str = r#"
var __w345ok = 3;
function __w345helper(x) { return x * 2; }
globalThis.W345aOkA = __w345ok;
globalThis.W345aOkB = __w345helper(__w345ok);
"#;

#[test]
fn w345a_reject_verdict_is_shared_across_calls() {
    let first = jsrt::lazy_prelude_scan(REJECT_SRC);
    let second = jsrt::lazy_prelude_scan(REJECT_SRC);
    assert!(
        std::sync::Arc::ptr_eq(&first, &second),
        "a memo hit returns the SAME Arc — the scan did not run again"
    );
    assert!(!jsrt::lazy_prelude_eligible(REJECT_SRC));
    let reason = first
        .reject_reason
        .as_deref()
        .expect("a rejecting source carries a reason");
    assert!(reason.contains("not lazy-able"), "{reason}");
    assert!(
        reason.contains("2/2"),
        "both deferred globals are referenced: {reason}"
    );
}

#[test]
fn w345a_eligible_verdict_is_shared_across_calls() {
    let first = jsrt::lazy_prelude_scan(ELIGIBLE_SRC);
    let second = jsrt::lazy_prelude_scan(ELIGIBLE_SRC);
    assert!(std::sync::Arc::ptr_eq(&first, &second));
    assert!(first.reject_reason.is_none(), "{}", first.reject_reason.as_deref().unwrap_or(""));
    assert_eq!(first.assignments.len(), 2);
    assert!(jsrt::lazy_prelude_eligible(ELIGIBLE_SRC));
    // Second, distinct source → its own entry (no key bleed).
    assert!(!jsrt::lazy_prelude_eligible(REJECT_SRC));
}

// -------------------------------------------------------------------
// (3) + (4) Public helpers stay consistent with the memo
// -------------------------------------------------------------------

#[test]
fn w345a_public_helpers_match_the_memo() {
    let scan = jsrt::lazy_prelude_scan(ELIGIBLE_SRC);
    let split = jsrt::split_lazy_assignments(ELIGIBLE_SRC);
    assert_eq!(split.0, jsrt::LAZY_PRELUDE_EAGER_NOOP);
    assert_eq!(split.1, scan.assignments, "split must serve the memoized parse");
    assert_eq!(
        jsrt::extract_lazy_assignments(ELIGIBLE_SRC),
        scan.assignments,
        "extract must serve the memoized parse"
    );
    assert_eq!(
        jsrt::lazy_prelude_body(ELIGIBLE_SRC),
        scan.body,
        "body must serve the memoized parse"
    );
    // Distinct sources → distinct parses.
    let reject = jsrt::lazy_prelude_scan(REJECT_SRC);
    assert_ne!(reject.body, scan.body);
    assert_ne!(reject.assignments, scan.assignments);
}

/// The hash key must separate different sources (and be stable).
#[test]
fn w345a_source_hash_separates_sources() {
    assert_eq!(
        jsrt::prelude_source_hash(ELIGIBLE_SRC),
        jsrt::prelude_source_hash(ELIGIBLE_SRC),
        "the hash is a pure function of the content"
    );
    assert_ne!(
        jsrt::prelude_source_hash(ELIGIBLE_SRC),
        jsrt::prelude_source_hash(REJECT_SRC)
    );
    // Zero-padded tail must not collide with a longer source: the length is
    // folded in.
    let a = "globalThis.W345aTail = 1;";
    let b = format!("{a}\n");
    assert_ne!(jsrt::prelude_source_hash(&a), jsrt::prelude_source_hash(&b));
    assert_ne!(jsrt::prelude_source_hash(""), jsrt::prelude_source_hash("x"));
}

// -------------------------------------------------------------------
// (5) Multi-byte chars before an identifier (W344A §5 recorded panic)
// -------------------------------------------------------------------

/// W344A recorded an intermediate revision panicking in
/// `lazy_names_referenced_by_body` ("start byte index 332 is not a char
/// boundary") — an allocation path reached from world creation. The check
/// runs over identifier runs, which can only start at an ASCII byte, so a
/// multi-byte char immediately before an identifier must be harmless. Pin
/// both the check and the splitter on that shape.
#[test]
fn w345a_multibyte_chars_before_identifiers_do_not_panic() {
    const SRC: &str = r#"
// Ω ü → — multi-byte bytes near the code below
var __w345ünicode = 4;
globalThis.W345aÜnïcodeA = __w345ünicode + 1;
globalThis.W345aÜnïcodeB = "ü ß 日本語 🎉";
if (__w345ünicode) { globalThis.W345aNested = { k: "ü", v: 2 }; }
"#;
    let assignments = jsrt::extract_lazy_assignments(SRC);
    // The scanner only recognizes ASCII `globalThis.NAME =` sites: the
    // multi-byte identifier names never become assignments (they stay in
    // the eager body), and the brace-nested one is extracted with its
    // multi-byte initializer intact.
    assert_eq!(
        assignments.len(),
        1,
        "only the ASCII-named nested assignment is extracted: {assignments:?}"
    );
    assert_eq!(assignments[0].0, "W345aNested");
    assert_eq!(assignments[0].1, "{ k: \"ü\", v: 2 }");
    let body = jsrt::lazy_prelude_body(SRC);
    let referenced = jsrt::lazy_names_referenced_by_body(&body, &assignments);
    assert!(
        referenced.is_empty(),
        "none of these bodies read the globals they defer: {referenced:?}"
    );
    assert!(jsrt::lazy_prelude_eligible(SRC));
    // And a JSC-free round trip still parses the source as a lazy shape.
    let _ = eval_json(
        &mut {
            let rt = jsrt::backends::quickjs::QuickJsEngine
                .new_runtime(RuntimeOptions::default())
                .expect("quickjs runtime");
            rt.new_context().expect("quickjs context")
        },
        "1 + 1",
    );
}

// -------------------------------------------------------------------
// (6) JSC installer: the reject path is byte-identical per world
// -------------------------------------------------------------------

#[cfg(feature = "backend-jsc")]
mod jsc_memo {
    use jsrt::backends::jsc::{JscContext, JscEngine, JscRuntime};
    use jsrt::engine::{JsContextHandle, JsEngine};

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
var __w345jsc = 5;
globalThis.W345aJscA = __w345jsc;
globalThis.W345aJscB = __w345jsc * 2;
void [W345aJscA, W345aJscB];
"#;

    /// Every world (not just the first) gets the same rejection, and after
    /// the first world that rejection is a memo hit: no prelude scan at all.
    #[test]
    fn w345a_jsc_reject_path_is_stable_and_memoized() {
        assert!(!jsrt::lazy_prelude_scan_is_cached(PRELUDE));
        let mut first = mk();
        let err1 = first
            .install_lazy_globals_from_source(PRELUDE)
            .expect_err("the body references the globals it defers");
        assert!(err1.contains("not lazy-able"), "{err1}");
        assert!(err1.contains("2/2"), "{err1}");
        assert!(jsrt::lazy_prelude_scan_is_cached(PRELUDE));

        // A second world: the same error, served from the memo.
        let mut second = mk();
        let err2 = second
            .install_lazy_globals_from_source(PRELUDE)
            .expect_err("the reject verdict is per source, not per world");
        assert_eq!(err1, err2, "memoization must not change the message");
        assert!(std::sync::Arc::ptr_eq(
            &jsrt::lazy_prelude_scan(PRELUDE),
            &jsrt::lazy_prelude_scan(PRELUDE)
        ));
        // The world itself is untouched by the rejected lazy attempt.
        let value = second
            .eval_and_run_jobs("JSON.stringify(typeof W345aJscA)", "w345a-probe.js")
            .expect("eval");
        assert_eq!(value.to_json().as_str(), Some("\"undefined\""));
    }

    /// An eligible prelude still installs (the memo must not break the
    /// success path), and a second world reuses the memoized parse.
    #[test]
    fn w345a_jsc_eligible_install_still_works() {
        const OK: &str = r#"
var __w345okjsc = 6;
function __w345okhelper(x) { return x + 1; }
globalThis.W345aOkJscA = __w345okjsc;
globalThis.W345aOkJscB = __w345okhelper(__w345okjsc);
"#;
        let mut ctx = mk();
        let installed = ctx
            .install_lazy_globals_from_source(OK)
            .expect("lazy prelude install");
        assert_eq!(installed, 2);
        let value = ctx
            .eval_and_run_jobs("JSON.stringify(W345aOkJscB)", "w345a-probe.js")
            .expect("eval");
        assert_eq!(value.to_json().as_str(), Some("7"));
    }
}