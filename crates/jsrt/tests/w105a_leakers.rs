//! KYVELIX-W105A — jsrt-owned CreepJS leaker closure (engine level).
//!
//! Closes the three leakers `/mnt/sharedata/worktrack/w99a-report.md` §4.3/§4.4
//! assigns to the jsrt owner, all rooted in
//! `crates/jsrt/src/backends/quickjs/shims.rs`:
//!
//! 1. **`Date.prototype.set*` (and every other shim this file installs)
//!    leaked its JS source** through `Function.prototype.toString`, because
//!    the shims are JS closures. QuickJS serialises a native as
//!    `function sin() {\n    [native code]\n}` (multi-line, quickjs.c:39389)
//!    and a JS function as its verbatim source, so every shim was a loud
//!    tell — and fp's `__kySurfaceFixup` had to mask them one by one.
//!    Fixed by registering each installed function in a WeakMap and
//!    serialising it in V8's one-line native form.
//!
//! 2. **`Function.prototype` own keys included QuickJS-only
//!    `fileName`/`lineNumber`/`columnNumber`** (quickjs.c:39414-39417,
//!    legacy SpiderMonkey-era debug accessors). V8/Chrome has none of them,
//!    so any linter diffing the key set fingerprints the engine. Fixed by
//!    deleting the three configurable accessors.
//!
//! 3. **Const-binding evaluation order** — NOT fixable inside
//!    `crates/jsrt/**` (see `w105a_const_update_order_known_engine_defect`
//!    for the root cause and the patch design). Pinned here as a
//!    characterization test so the deviation stays visible and the
//!    spec-correct boundary stays pinned.
//!
//! Every assertion is eval-based: the tests drive a real `Context` and read
//! the surface a detector would read (`Object.getOwnPropertyNames`,
//! `Function.prototype.toString`, `Reflect.ownKeys`, `error.stack`,
//! TDZ messages).

use jsrt::{Context, ExceptionInfo, RemoteObject, Runtime};

fn rt_ctx() -> (Runtime, Context) {
    let rt = Runtime::new().unwrap();
    let ctx = rt.new_context().unwrap();
    (rt, ctx)
}

/// Eval `code` and return its value as a JSON string (`null` for undefined).
fn eval_json(ctx: &mut Context, code: &str) -> String {
    let r = ctx.eval(code, "w105a.js").result.expect("eval should succeed");
    serde_json::to_string(&r.value.unwrap_or(serde_json::Value::Null)).unwrap()
}

/// Eval `code` and return its string result.
fn eval_str(ctx: &mut Context, code: &str) -> String {
    let v: serde_json::Value =
        serde_json::from_str(&eval_json(ctx, code)).expect("result should be JSON");
    v.as_str()
        .expect("eval result should be a string")
        .to_string()
}

/// Eval `code` and return the thrown exception.
fn eval_err(ctx: &mut Context, code: &str) -> ExceptionInfo {
    match ctx.eval(code, "w105a.js").result {
        Err(e) => e,
        Ok(r) => panic!("expected a throw, got {:?}", r.value),
    }
}

/// Eval `code` and return `(name, message)` of the thrown exception.
fn eval_err_parts(ctx: &mut Context, code: &str) -> (String, String) {
    let e = eval_err(ctx, code);
    (e.name, e.message)
}

// ---------------------------------------------------------------------------
// Leaker 2 — `Function.prototype` own keys
// ---------------------------------------------------------------------------

#[test]
fn w105a_function_prototype_own_keys_match_v8() {
    let (_rt, mut ctx) = rt_ctx();

    // V8/Chrome 131: length, name, arguments, caller, constructor, apply,
    // bind, call, toString (+ Symbol.hasInstance). QuickJS-NG adds
    // fileName / lineNumber / columnNumber.
    let keys = eval_str(
        &mut ctx,
        "Object.getOwnPropertyNames(Function.prototype).join(',')",
    );
    assert_eq!(
        keys, "length,name,caller,arguments,call,apply,bind,toString,constructor",
        "Function.prototype own keys must not carry QuickJS-only accessors"
    );
    for leaker in ["fileName", "lineNumber", "columnNumber"] {
        assert_eq!(
            eval_str(
                &mut ctx,
                &format!("String(Function.prototype.{leaker})"),
            ),
            "undefined",
            "Function.prototype.{leaker} must be gone"
        );
        // ...and it must be gone through the prototype chain too, i.e. a
        // plain function must not inherit it either.
        assert_eq!(
            eval_str(&mut ctx, &format!("String((function(){{}}).{leaker})")),
            "undefined",
            "a function must not inherit Function.prototype.{leaker}"
        );
    }
    // The accessors must be *removable by the engine*, not merely shadowed:
    // a detector that re-reads the descriptor must find nothing.
    assert_eq!(
        eval_str(
            &mut ctx,
            "String(Object.getOwnPropertyDescriptor(Function.prototype, 'fileName'))",
        ),
        "undefined"
    );
}

// ---------------------------------------------------------------------------
// Leaker 1 — shims must serialise as native code, not as their own source
// ---------------------------------------------------------------------------

/// The six `Date.prototype.set*` leakers named in w99a-report §4.3, plus the
/// rest of the setter family the same wrapper installs.
const DATE_SETTERS: [&str; 14] = [
    "setDate",
    "setFullYear",
    "setHours",
    "setMilliseconds",
    "setMinutes",
    "setMonth",
    "setSeconds",
    "setUTCDate",
    "setUTCFullYear",
    "setUTCHours",
    "setUTCMilliseconds",
    "setUTCMinutes",
    "setUTCMonth",
    "setUTCSeconds",
];

#[test]
fn w105a_date_setters_report_native_code() {
    let (_rt, mut ctx) = rt_ctx();
    for name in DATE_SETTERS {
        let src = eval_str(
            &mut ctx,
            &format!("Function.prototype.toString.call(Date.prototype.{name})"),
        );
        assert_eq!(
            src,
            format!("function {name}() {{ [native code] }}"),
            "Date.prototype.{name} must report V8's native form, not its JS source"
        );
        // The wrapper's own source must not be reachable by any route.
        assert!(
            !src.contains("apply_") && !src.contains("getTime"),
            "Date.prototype.{name} leaked shim internals: {src}"
        );
    }
}

#[test]
fn w105a_iterator_and_dataview_shims_report_native_code() {
    let (_rt, mut ctx) = rt_ctx();

    for name in [
        "map", "filter", "flatMap", "drop", "take", "every", "some", "find", "forEach", "reduce",
    ] {
        let src = eval_str(
            &mut ctx,
            &format!("Function.prototype.toString.call(Iterator.prototype.{name})"),
        );
        assert_eq!(
            src,
            format!("function {name}() {{ [native code] }}"),
            "Iterator.prototype.{name} must report V8's native form"
        );
    }

    // %IteratorHelperPrototype%.{next,return}
    for name in ["next", "return"] {
        let src = eval_str(
            &mut ctx,
            &format!(
                "Function.prototype.toString.call(\
                 Object.getPrototypeOf(Iterator.prototype.map.call([][Symbol.iterator](), x => x)).{name})"
            ),
        );
        assert_eq!(
            src,
            format!("function {name}() {{ [native code] }}"),
            "IteratorHelper.{name} must report V8's native form"
        );
    }

    // DataView byteLength/byteOffset getters — accessors report as
    // `function get NAME() { [native code] }` in V8.
    for name in ["byteLength", "byteOffset"] {
        let src = eval_str(
            &mut ctx,
            &format!(
                "Function.prototype.toString.call(\
                 Object.getOwnPropertyDescriptor(DataView.prototype, '{name}').get)"
            ),
        );
        assert_eq!(
            src,
            format!("function get {name}() {{ [native code] }}"),
            "the DataView.{name} getter must report V8's native form"
        );
    }
}

#[test]
fn w105a_native_functions_serialize_on_one_line() {
    let (_rt, mut ctx) = rt_ctx();

    // QuickJS emits `function sin() {\n    [native code]\n}`; V8 emits one
    // line. This was the loudest engine tell in the whole surface.
    for (expr, want) in [
        ("Math.sin", "function sin() { [native code] }"),
        ("Array.prototype.push", "function push() { [native code] }"),
        ("Object.keys", "function keys() { [native code] }"),
        (
            "Object.getOwnPropertyDescriptor(Object.prototype, '__proto__').get",
            "function get __proto__() { [native code] }",
        ),
        // The override itself: a JS function, so it must be registered too.
        (
            "Function.prototype.toString",
            "function toString() { [native code] }",
        ),
        // V8 reports a bound native as anonymous.
        (
            "Function.prototype.apply.bind(Math.sin)",
            "function () { [native code] }",
        ),
    ] {
        let src = eval_str(
            &mut ctx,
            &format!("Function.prototype.toString.call({expr})"),
        );
        assert_eq!(src, want, "{expr} serialisation");
        assert!(!src.contains('\n'), "{expr} must be one line: {src:?}");
    }
}

#[test]
fn w105a_user_function_source_is_verbatim() {
    let (_rt, mut ctx) = rt_ctx();

    // Everything the engine did NOT install must come back untouched —
    // the override is a pass-through for user code.
    let src = eval_str(
        &mut ctx,
        "function w105aUser(a) { return a + 1; } Function.prototype.toString.call(w105aUser)",
    );
    assert_eq!(src, "function w105aUser(a) { return a + 1; }");

    for (expr, want) in [
        ("(async function w105aAsync(){})", "async function w105aAsync(){}"),
        ("(function* w105aGen(){})", "function* w105aGen(){}"),
        ("(class w105aCls {})", "class w105aCls {}"),
        ("((x) => x * 2)", "(x) => x * 2"),
        ("(function () {})", "function () {}"),
    ] {
        let src = eval_str(
            &mut ctx,
            &format!("Function.prototype.toString.call({expr})"),
        );
        assert_eq!(src, want, "{expr} source must be verbatim");
    }

    // A user function whose SOURCE merely mentions "[native code]" must not
    // be rewritten: the native form is matched as an exact literal suffix,
    // not as a substring.
    let src = eval_str(
        &mut ctx,
        "var w105aTricky = function () { /* [native code] */ return 1; };\
         Function.prototype.toString.call(w105aTricky)",
    );
    assert_eq!(
        src,
        "function () { /* [native code] */ return 1; }",
        "user source mentioning [native code] must be verbatim"
    );
}

// ---------------------------------------------------------------------------
// The shims must not grow new own keys while they are at it
// ---------------------------------------------------------------------------

#[test]
fn w105a_installed_shims_have_native_shaped_own_keys() {
    let (_rt, mut ctx) = rt_ctx();

    // A JS `function` declaration carries an own `prototype` and is
    // constructible; a native builtin has neither. w99a risk 6 also warns
    // that tagging shims with a symbol own key would CREATE lies, so the
    // key set is asserted exactly.
    for expr in [
        "Date.prototype.setDate",
        "Iterator.prototype.map",
        "Object.getPrototypeOf(Iterator.prototype.map.call([][Symbol.iterator](), x => x)).next",
        "Object.getOwnPropertyDescriptor(DataView.prototype, 'byteLength').get",
    ] {
        let keys = eval_str(&mut ctx, &format!("Reflect.ownKeys({expr}).join(',')"));
        assert_eq!(keys, "length,name", "{expr} own keys must be exactly length,name");
        let has_proto = eval_str(&mut ctx, &format!("String('prototype' in {expr})"));
        assert_eq!(has_proto, "false", "{expr} must have no own prototype");
        let ctor = eval_str(
            &mut ctx,
            &format!(
                "(() => {{ try {{ new ({expr})(); return 'no throw'; }} \
                 catch (e) {{ return e.name; }} }})()"
            ),
        );
        assert_eq!(ctor, "TypeError", "{expr} must not be constructible");
    }

    // name/length must still describe the builtin.
    assert_eq!(
        eval_str(&mut ctx, "Date.prototype.setDate.name + '/' + Date.prototype.setDate.length"),
        "setDate/1"
    );
    assert_eq!(
        eval_str(
            &mut ctx,
            "Object.getOwnPropertyDescriptor(DataView.prototype, 'byteLength').get.name",
        ),
        "get byteLength"
    );
}

// ---------------------------------------------------------------------------
// The surface fix must not disturb anything the engine still relies on
// ---------------------------------------------------------------------------

#[test]
fn w105a_error_stacks_and_tdz_messages_unaffected() {
    let (_rt, mut ctx) = rt_ctx();

    // Deleting Function.prototype.fileName/lineNumber/columnNumber must not
    // disturb stack capture — those accessors are the only thing on
    // Function.prototype that even smells like debug info.
    let e = eval_err(&mut ctx, "function w105aBoom() { null.x; } w105aBoom()");
    assert_eq!(e.name, "TypeError");
    assert!(
        e.raw_stack.contains("w105aBoom"),
        "stack must name the throwing frame: {:?}",
        e.raw_stack
    );
    assert!(
        e.raw_stack.contains("w105a.js"),
        "stack must carry the eval filename: {:?}",
        e.raw_stack
    );
    assert!(
        e.raw_stack.contains("at "),
        "stack must carry frame markers: {:?}",
        e.raw_stack
    );
    assert!(
        !e.stack.is_empty(),
        "parsed frames must survive: {:?}",
        e.stack
    );

    // TDZ diagnostics are produced by the same machinery. The inner access
    // is captured (not rethrown) so the eval returns the diagnostic string.
    let tdz = eval_str(
        &mut ctx,
        "(function () {\
         var out;\
         try { (function () { return q; })(); } catch (e) { out = e.name + ': ' + e.message; }\
         let q = 1;\
         return out;\
         })()",
    );
    assert_eq!(tdz, "ReferenceError: q is not initialized");

    // `new Function` and bound functions still work.
    assert_eq!(
        eval_str(&mut ctx, "String(new Function('return 42')())"),
        "42"
    );
    assert_eq!(
        eval_str(&mut ctx, "String(Math.max.bind(null, 1, 2)())"),
        "2"
    );
}

#[test]
fn w105a_shim_behaviour_not_regressed() {
    let (_rt, mut ctx) = rt_ctx();

    // W82C-B: a non-finite argument must set [[DateValue]] to NaN.
    assert_eq!(
        eval_str(
            &mut ctx,
            "var d = new Date(2020, 0, 1); d.setMonth(NaN); String(isNaN(d.getTime()))"
        ),
        "true"
    );
    // W82C-C: IsViewOutOfBounds returns +0 rather than throwing.
    assert_eq!(
        eval_str(
            &mut ctx,
            "var v = new DataView(new ArrayBuffer(8), 4); String(v.byteLength + '/' + v.byteOffset)"
        ),
        "4/4"
    );
    assert_eq!(
        eval_str(
            &mut ctx,
            "(() => { try { \
             Object.getOwnPropertyDescriptor(DataView.prototype, 'byteLength').get.call({}); \
             return 'no throw'; } catch (e) { return e.name; } })()"
        ),
        "TypeError"
    );
    // W82C-A: iterator helpers still work.
    assert_eq!(
        eval_str(
            &mut ctx,
            "[1,2,3].values().map(x => x * 2).toArray ? \
             [...[1,2,3].values().map(x => x * 2)].join(',') : 'n/a'"
        ),
        "2,4,6"
    );
}

// ---------------------------------------------------------------------------
// Leaker 3 — const-binding evaluation order (KNOWN ENGINE DEFECT)
// ---------------------------------------------------------------------------

/// Root cause (verified against the vendored source, quickjs-ng 0.10.1):
///
/// `resolve_scope_var` (quickjs.c:31186-31192) emits an **eager**
/// `OP_throw_error JS_THROW_VAR_RO` whenever it resolves an
/// `OP_scope_make_ref` for a const closure variable:
///
/// ```c
/// if ((op == OP_scope_put_var || op == OP_scope_make_ref) &&
///     s->closure_var[idx].is_const) {
///     dbuf_putc(bc, OP_throw_error);
///     dbuf_putc(bc, JS_DupAtom(ctx, var_name));
///     dbuf_putc(bc, JS_THROW_VAR_RO);
///     goto done;
/// }
/// ```
///
/// `get_lvalue` (quickjs.c:24185) emits that `OP_scope_make_ref` **before**
/// the value is computed:
///
/// * `TOK_INC`/`TOK_DEC` (quickjs.c:25746-25749): `get_lvalue` → `OP_post_inc`
///   → `put_lvalue`, so the eager throw precedes the `ToNumber` that would
///   run `valueOf`.
/// * plain and compound assignment (quickjs.c:26286 vs 26312): `get_lvalue`
///   is called **before** `js_parse_assign_expr2` parses the RHS, so the
///   eager throw precedes the RHS evaluation too.
///
/// Per spec (UpdateExpression / AssignmentExpression) `ToNumber`/the RHS
/// must be evaluated BEFORE `PutValue`, so Chrome reports the `RangeError`
/// from `valueOf` and only then the const TypeError.
///
/// The peephole fold at quickjs.c:33254-33275 (`get_loc post_inc put_loc
/// drop → inc_loc`) only matches `OP_put_loc`, never `OP_put_loc_check`,
/// and `OP_put_ref_value` (quickjs.c:18142) deliberately does not check
/// constness ("JS_PROP_WRITABLE is always true for variable references",
/// quickjs.c:8930) — so there is no runtime path that could be reordered.
///
/// **This cannot be fixed from `crates/jsrt/**`**: the bytecode sequence is
/// chosen by the compiler, and no JS-level hook sits between the
/// `OP_scope_make_ref` and the `OP_post_inc`. Fixing it requires a
/// `third_party/quickjs-ng` change (out of scope for this wave): carry the
/// "defer the const check" intent from `get_lvalue` (it already receives
/// `tok`) through `resolve_scope_var`, and emit the read-only check from
/// `put_lvalue` — i.e. after the value computation — instead of eagerly at
/// the `OP_scope_make_ref`.
///
/// The bug only reaches bindings resolved through `OP_scope_make_ref`, i.e.
/// consts inside a function, block, `for-of` head or `eval`. A **global
/// lexical** const resolves through the "global variable access" path
/// (quickjs.c:31268, `OP_make_var_ref`) which has no eager throw — that
/// case is already spec-correct and is pinned by
/// `w105a_global_lexical_const_update_order_is_spec_correct`.
#[test]
fn w105a_const_update_order_known_engine_defect() {
    let (_rt, mut ctx) = rt_ctx();

    // Characterization test: pins the CURRENT behaviour so the deviation
    // stays visible. If the third_party patch ever lands, this test fails
    // and must be flipped to assert the RangeError.
    let (name, msg) = eval_err_parts(
        &mut ctx,
        "(function () {\
         const c = { valueOf() { throw new RangeError('boom'); } };\
         c++;\
         })()",
    );
    assert_eq!(
        (name.as_str(), msg.as_str()),
        ("TypeError", "'c' is read-only"),
        "KNOWN DEFECT (quickjs.c:31186): Chrome throws RangeError('boom') here — \
         ToNumber must run before the read-only check. See the doc comment on \
         this test for the root cause and the patch design."
    );

    // Same for compound assignment and prefix/postfix decrement.
    for code in [
        "(function () { const c = { valueOf() { throw new RangeError('boom'); } }; c += 1; })()",
        "(function () { const c = { valueOf() { throw new RangeError('boom'); } }; --c; })()",
        "(function () { const c = { valueOf() { throw new RangeError('boom'); } }; c--; })()",
        // ...and for a plain assignment whose RHS throws.
        "(function () { const c = 1; c = (() => { throw new RangeError('rhs'); })(); })()",
    ] {
        let (name, msg) = eval_err_parts(&mut ctx, code);
        assert_eq!(
            (name.as_str(), msg.as_str()),
            ("TypeError", "'c' is read-only"),
            "KNOWN DEFECT for `{code}`: Chrome evaluates the RHS/ToNumber first."
        );
    }

    // `let` has no eager throw, so it is already correct — pinned so a
    // future refactor cannot regress the working path.
    let (name, msg) = eval_err_parts(
        &mut ctx,
        "(function () { let l = { valueOf() { throw new RangeError('boom'); } }; l++; })()",
    );
    assert_eq!((name.as_str(), msg.as_str()), ("RangeError", "boom"));
}

#[test]
fn w105a_global_lexical_const_update_order_is_spec_correct() {
    let (_rt, mut ctx) = rt_ctx();

    // A top-level `const` is a global lexical: `resolve_scope_var` takes
    // the global path (quickjs.c:31268) with no eager throw, so the
    // ToNumber-before-store order already matches Chrome.
    let (name, msg) = eval_err_parts(
        &mut ctx,
        "const w105aG = { valueOf() { throw new RangeError('boom'); } }; w105aG++",
    );
    assert_eq!(
        (name.as_str(), msg.as_str()),
        ("RangeError", "boom"),
        "global lexical const update must evaluate ToNumber first"
    );

    // And the store itself is still refused.
    let (name, msg) = eval_err_parts(&mut ctx, "const w105aH = 1; w105aH++");
    assert_eq!((name.as_str(), msg.as_str()), ("TypeError", "'w105aH' is read-only"));
}

// ---------------------------------------------------------------------------
// The override must be a well-formed base layer for the consumer preludes
// ---------------------------------------------------------------------------

#[test]
fn w105a_to_string_override_is_a_replaceable_base_layer() {
    let (_rt, mut ctx) = rt_ctx();

    // cdp's dom-prelude and fp's prelude both install their own
    // `Function.prototype.toString` on top of this one and delegate here for
    // anything they do not recognise. That only works if the property stays
    // writable + configurable and non-enumerable, exactly like Chrome's.
    let desc = eval_str(
        &mut ctx,
        "(() => { const d = Object.getOwnPropertyDescriptor(Function.prototype, 'toString');\
         return [d.writable, d.enumerable, d.configurable].join(','); })()",
    );
    assert_eq!(desc, "true,false,true");

    // A consumer layer that captures + delegates must still see native code
    // for engine shims and verbatim source for user functions.
    let out = eval_str(
        &mut ctx,
        "(() => {\
         const orig = Function.prototype.toString;\
         Object.defineProperty(Function.prototype, 'toString', {\
           value: function () { return orig.call(this); },\
           writable: true, enumerable: false, configurable: true });\
         const a = Function.prototype.toString.call(Date.prototype.setDate);\
         const b = Function.prototype.toString.call(Math.sin);\
         function w105aInner(x) { return x; }\
         const c = Function.prototype.toString.call(w105aInner);\
         return [a, b, c].join('|');\
         })()",
    );
    assert_eq!(
        out,
        "function setDate() { [native code] }|\
         function sin() { [native code] }|\
         function w105aInner(x) { return x; }"
    );

    // Non-function receivers still throw a TypeError (delegated, so the
    // engine's own behaviour is preserved for fp to shape).
    let out = eval_str(
        &mut ctx,
        "(() => { try { Function.prototype.toString.call({}); return 'no throw'; }\
         catch (e) { return e.name; } })()",
    );
    assert_eq!(out, "TypeError");
}

/// A `RemoteObject` round-trip through the shims: the surface fix must not
/// change how a function value is reported to CDP.
#[test]
fn w105a_function_remote_object_shape_unchanged() {
    let (_rt, mut ctx) = rt_ctx();
    let r: RemoteObject = ctx
        .eval("(function w105aShape(){})", "w105a.js")
        .result
        .expect("eval should succeed");
    assert_eq!(r.object_type, "function");
    assert_eq!(r.subtype, None);
}