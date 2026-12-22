//! KYVELIX-W83A: regression tests for the 4 Test262 staging/sm OOM-limit
//! failures (test/staging/sm/{RegExp/unicode-braced, RegExp/unicode-class-braced,
//! String/unicode-braced, JSON/parse-mega-huge-array}.js).
//!
//! Root cause (diagnosed by bisecting sizes x memory limits): NOT a
//! QuickJS-NG internal limit — the jsrt `DEFAULT_MEMORY_LIMIT` (was 32 MiB)
//! heap cap. The 2^24-digit `\u{...}` escapes build ~4 x 16.8 MB transient
//! strings (~67 MiB peak) and the 2^21-element JSON.parse needs ~45 MiB;
//! both pass at 512 MiB and fail at 32 MiB exactly at the top sizes.
//! QuickJS-NG's own limits are far away (`JS_STRING_LEN_MAX` = 2^30-1, the
//! JSON parser has no element-count cap). Fix: `DEFAULT_MEMORY_LIMIT`
//! 32 MiB -> 512 MiB (runtime.rs, KYVELIX-W83A). The engine path is
//! unaffected (it maps `None` to unlimited); only shell-like runtimes
//! (tests, the Test262 runner, qjsc-lite) use this default.

use jsrt::Runtime;

fn eval_ok(code: &str) -> Result<String, String> {
    // Runtime::new() = the default the Test262 runner uses.
    let rt = Runtime::new().unwrap();
    let mut ctx = rt.new_context().unwrap();
    match ctx.eval(code, "repro.js").result {
        Ok(v) => Ok(format!("{:?}", v)),
        Err(e) => Err(format!("{e:?}")),
    }
}

/// String/unicode-braced.js mega-escape: eval of a string literal whose
/// \u{...} braced escape has 2^24 hex digits (leading zeros + "1234").
#[test]
fn w83a_string_braced_escape_2pow24() {
    let code = r#"eval(`"\\u{${"0".repeat(Math.pow(2, 24)) + "1234"}}"`) === String.fromCodePoint(0x1234)"#;
    let r = eval_ok(code);
    assert!(r.as_deref().map(|s| s.contains("Bool(true)")).unwrap_or(false), "got: {r:?}");
}

/// RegExp/unicode-braced.js mega-escape via RegExp constructor.
#[test]
fn w83a_regexp_braced_escape_ctor_2pow24() {
    let code = r#"new RegExp(`\\u{${"0".repeat(Math.pow(2, 24)) + "1234"}}`, "u").exec("\u{1234}")[0] === "\u{1234}""#;
    let r = eval_ok(code);
    assert!(r.as_deref().map(|s| s.contains("Bool(true)")).unwrap_or(false), "got: {r:?}");
}

/// RegExp/unicode-class-braced.js mega-escape via regex literal eval.
#[test]
fn w83a_regexp_class_braced_escape_literal_2pow24() {
    let code = r#"eval(`/[\\u{${"0".repeat(Math.pow(2, 24)) + "1234"}}]/u`).exec("\u{1234}")[0] === "\u{1234}""#;
    let r = eval_ok(code);
    assert!(r.as_deref().map(|s| s.contains("Bool(true)")).unwrap_or(false), "got: {r:?}");
}

/// JSON/parse-mega-huge-array.js: array with 2^21 + 1 elements.
#[test]
fn w83a_json_parse_mega_array_2pow21() {
    let code = r#"var body = "0,"; for (var i = 0; i < 21; i++) body = body + body; JSON.parse('[' + body + '0]').length === Math.pow(2, 21) + 1"#;
    let r = eval_ok(code);
    assert!(r.as_deref().map(|s| s.contains("Bool(true)")).unwrap_or(false), "got: {r:?}");
}

/// Sanity: the cap still trips (with a catchable InternalError, never an
/// abort) when a runtime is explicitly given a small limit.
#[test]
fn w83a_small_explicit_limit_still_trips() {
    use jsrt::runtime::RuntimeOptions;
    let rt = Runtime::with_options(RuntimeOptions {
        memory_limit: 8 * 1024 * 1024,
        max_stack_size: jsrt::runtime::DEFAULT_MAX_STACK_SIZE,
        can_block: true,
    })
    .unwrap();
    let mut ctx = rt.new_context().unwrap();
    let r = ctx.eval(r#"var body = "0,"; for (var i = 0; i < 21; i++) body = body + body; JSON.parse('[' + body + '0]')"#, "repro.js").result;
    match r {
        Err(e) => {
            let msg = format!("{e:?}");
            assert!(msg.contains("out of memory"), "expected OOM, got: {msg}");
        }
        Ok(_) => panic!("8 MiB limit should trip on the 2^21-element parse"),
    }
}
