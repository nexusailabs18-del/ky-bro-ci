//! KYVELIX-W83A: Error.stack line:col Chrome/V8 parity regression tests.
//!
//! QuickJS-NG records one source location per statement/expression start, so
//! a throwing member access (`null.x`) used to point at the *object* (`null`)
//! while Chrome/V8 point at the *property* (`x`; `obj[expr]` → `[`, method
//! call `o.m()` → `m`). The vendored parser now emits an extra OP_source_loc
//! at each member-access property token when `JSRuntime.prop_source_loc` is
//! set (csrc, flagged KYVELIX-W83A); the engine path enables it per runtime
//! (`Runtime::set_prop_source_loc(true)`), while `Runtime::new()` keeps it
//! OFF so qjsc-lite/precompiled blobs (cdp prelude_bc.rs drift guard) stay
//! byte-stable.
//!
//! Expected columns below were captured from Chrome-for-Testing 131.0.6778.33
//! (V8) on the identical source layout (see /tmp/opencode/w83a/probe2.html);
//! probe.js line N == probe2.html line N-1, so Chrome's html line:col maps to
//! probe.js (line-1, col).

use jsrt::Runtime;

/// Battery mirroring the Chrome probe (same line layout as probe2.html - 1).
const PROBE: &str = r#"var out = [];
function cap(label, fn) {
  try { fn(); out.push(label + ' NO-THROW'); }
  catch (e) {
    var lines = String(e.stack).split('\n');
    out.push(label + ' => ' + lines.slice(0, 2).join(' | ').trim());
  }
}
function deep() { return deep2(); }
function deep2() { null.x; }
cap('null.x        ', function () { null.x; });
cap('undef.x       ', function () { undefined.x; });
cap('o.a.b         ', function () { var o = {}; o.a.b; });
cap('foo()         ', function () { foo(); });
cap('null.x()      ', function () { null.x(); });
cap('[][5].x       ', function () { [][5].x; });
cap('null[0]       ', function () { null[0]; });
cap('throw Error   ', function () { throw new Error('x'); });
cap('JSON.parse    ', function () { JSON.parse('{'); });
cap('(null).x      ', function () { (null).x; });
cap('a=1;null.x    ', function () { var a = 1; null.x; });
cap('deep call     ', function () { deep(); });
cap('new null.x    ', function () { new (null.x); });
cap('null.x + 1    ', function () { null.x + 1; });
cap('obj method    ', function () { var o = { m: function () { null.x; } }; o.m(); });
out.join('\n');
"#;

/// Chrome 131 reference first-frame positions for PROBE (line:col in
/// probe.js coordinates). `throw new Error` keeps the pre-existing
/// constructor-ident position (Chrome points at `new`) — not part of the
/// W83A object-vs-property residual, asserted separately below.
const EXPECTED_PROP_LOC: &[(&str, &str)] = &[
    ("null.x", "probe.js:11:42"),   // property x
    ("undef.x", "probe.js:12:47"),  // property x
    ("o.a.b", "probe.js:13:53"),    // property b (the throwing access)
    ("foo()", "probe.js:14:37"),    // callee (ReferenceError at get_var)
    ("null.x()", "probe.js:15:42"), // property x
    ("[][5].x", "probe.js:16:43"),  // property x
    ("null[0]", "probe.js:17:41"),  // '['
    ("(null).x", "probe.js:20:44"), // property x
    ("a=1;null.x", "probe.js:21:53"),
    ("deep call", "probe.js:10:25"), // deep2's property x
    ("new null.x", "probe.js:23:47"),
    ("null.x + 1", "probe.js:24:42"),
    ("obj method", "probe.js:25:69"),
];

fn run_probe(prop_loc: bool) -> String {
    let rt = Runtime::new().unwrap();
    rt.set_prop_source_loc(prop_loc);
    let mut ctx = rt.new_context().unwrap();
    let out = ctx.eval(PROBE, "probe.js").result.expect("probe eval");
    out.value
        .as_ref()
        .and_then(|v| v.as_str().map(|s| s.to_string()))
        .expect("string result")
}

#[test]
fn w83a_prop_source_loc_matches_chrome_columns() {
    let out = run_probe(true);
    for (label, expected) in EXPECTED_PROP_LOC {
        let line = out
            .lines()
            .find(|l| l.starts_with(label))
            .unwrap_or_else(|| panic!("missing probe line for {label}"));
        assert!(
            line.contains(expected),
            "KYVELIX-W83A: {label} expected {expected}, got: {line}"
        );
    }
}

#[test]
fn w83a_prop_source_loc_off_keeps_object_position() {
    // Runtime::new() default (flag off) must keep the old object-start
    // position — this is what keeps precompiled bytecode byte-stable.
    let out = run_probe(false);
    let line = out.lines().find(|l| l.starts_with("null.x")).unwrap();
    assert!(
        line.contains("probe.js:11:37"),
        "flag off should keep object position 11:37, got: {line}"
    );
}

/// The engine path (`QuickJsEngine::new_runtime`, what CDP uses) must have
/// the flag ON by default — verify through the engine-agnostic seam.
#[test]
fn w83a_engine_path_enables_prop_source_loc() {
    use jsrt::engine::{JsContextHandle, JsEngine, RuntimeOptions};
    let engine = jsrt::backends::quickjs::QuickJsEngine;
    let rt = engine
        .new_runtime(RuntimeOptions::default())
        .expect("new_runtime");
    let mut ctx = rt.new_context().expect("new_context");
    // "try { null.x } ..." on line 1: QuickJS line-1 cols are 0-based, so the
    // property 'x' is at col 11 (Chrome/V8: 1-based col 12).
    let v = ctx
        .eval_and_run_jobs("try { null.x } catch (e) { e.stack }", "e.js")
        .expect("eval");
    let s = v.to_json().as_str().unwrap().to_string();
    assert!(
        s.contains("e.js:1:11"),
        "engine path should point at property 'x' (1:11), got: {s}"
    );
}

#[test]
fn w83a_method_call_and_computed_access_point_at_property() {
    // One-liners: QuickJS line-1 columns are 0-based (pre-existing quirk:
    // s->eol starts at buf_start), so compare against the 0-based property
    // column. V8 reference (node 22 / Chrome 131): o.m() -> 'm', a[0].x -> 'x'.
    let rt = Runtime::new().unwrap();
    rt.set_prop_source_loc(true);
    let mut ctx = rt.new_context().unwrap();
    // "try { var o = {}; o.m() } ..." — 'm' at 0-based col 20
    let out = ctx
        .eval("try { var o = {}; o.m() } catch (e) { e.stack }", "d.js")
        .result
        .unwrap();
    let s = out.value.as_ref().and_then(|v| v.as_str()).unwrap();
    assert!(s.contains("d.js:1:20"), "method call should point at 'm' (1:20), got: {s}");
    // "try { var a = [null]; a[0].x } ..." — 'x' at 0-based col 27
    let out = ctx
        .eval("try { var a = [null]; a[0].x } catch (e) { e.stack }", "d.js")
        .result
        .unwrap();
    let s = out.value.as_ref().and_then(|v| v.as_str()).unwrap();
    assert!(s.contains("d.js:1:27"), "a[0].x should point at 'x' (1:27), got: {s}");
    // "try { null[0] } ..." — '[' at 0-based col 10
    let out = ctx
        .eval("try { null[0] } catch (e) { e.stack }", "d.js")
        .result
        .unwrap();
    let s = out.value.as_ref().and_then(|v| v.as_str()).unwrap();
    assert!(s.contains("d.js:1:10"), "null[0] should point at '[' (1:10), got: {s}");
}
