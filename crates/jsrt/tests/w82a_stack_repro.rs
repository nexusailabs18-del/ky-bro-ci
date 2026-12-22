//! KYVELIX-W82A: stack-overflow repro — deep JS recursion / deep parse must
//! throw a catchable RangeError, never SIGSEGV the host, even when the eval
//! runs on a small-stack worker thread (tokio worker = 2 MiB) with the
//! runtime created on another thread (stale stack_top).

use jsrt::runtime::{engine_default_max_stack_size, RuntimeOptions};
use jsrt::Runtime;

/// Mimic the engine path: runtime created on the main thread, eval on a
/// 2 MiB tokio-style worker thread, engine-default stack options.
fn eval_on_worker_thread(code: &str, opts: RuntimeOptions) -> Result<jsrt::RemoteObject, jsrt::ExceptionInfo> {
    let rt = Runtime::with_options(opts).unwrap();
    let code = code.to_string();
    let handle = std::thread::Builder::new()
        .stack_size(2 * 1024 * 1024)
        .spawn(move || {
            let mut ctx = rt.new_context().unwrap();
            ctx.eval(&code, "repro.js").result
        })
        .unwrap();
    handle.join().unwrap()
}

#[test]
fn w82a_deep_js_recursion_engine_default_throws_range_error() {
    // Engine default today: max_stack_size = 0 (no guard) — this used to
    // SIGSEGV the worker thread. After the W82A fix it must be a catchable
    // RangeError.
    let opts = RuntimeOptions {
        memory_limit: jsrt::runtime::DEFAULT_MEMORY_LIMIT,
        max_stack_size: engine_default_max_stack_size(),
        can_block: false,
    };
    let r = eval_on_worker_thread("function f(){ return f() + 1 } f()", opts);
    match r {
        Err(e) => {
            let msg = format!("{:?}", e);
            assert!(
                msg.contains("Maximum call stack") || msg.contains("stack"),
                "expected RangeError, got: {msg}"
            );
        }
        Ok(v) => panic!("deep recursion unexpectedly returned: {:?}", v),
    }
}

#[test]
fn w82a_deep_js_recursion_is_catchable_in_js() {
    let opts = RuntimeOptions {
        memory_limit: jsrt::runtime::DEFAULT_MEMORY_LIMIT,
        max_stack_size: engine_default_max_stack_size(),
        can_block: false,
    };
    let r = eval_on_worker_thread(
        "let caught = null; try { (function f(){ f() })() } catch (e) { caught = e.name + ': ' + e.message } caught",
        opts,
    )
    .expect("eval should succeed");
    let v = r.value.expect("string value");
    let s = v.as_str().unwrap();
    assert!(s.starts_with("RangeError"), "expected catchable RangeError, got: {s}");
}

#[test]
fn w82a_deep_paren_parse_throws_not_crashes() {
    let opts = RuntimeOptions {
        memory_limit: jsrt::runtime::DEFAULT_MEMORY_LIMIT,
        max_stack_size: engine_default_max_stack_size(),
        can_block: false,
    };
    let depth = 200_000;
    let mut code = String::new();
    for _ in 0..depth {
        code.push('(');
    }
    code.push('1');
    for _ in 0..depth {
        code.push(')');
    }
    let r = eval_on_worker_thread(&code, opts);
    match r {
        Err(e) => {
            let msg = format!("{:?}", e);
            assert!(
                msg.contains("Maximum call stack") || msg.contains("stack") || msg.contains("SyntaxError"),
                "expected stack-related error, got: {msg}"
            );
        }
        Ok(_) => panic!("200k-deep paren expression unexpectedly evaluated"),
    }
}

#[test]
fn w82a_deep_json_parse_throws_not_crashes() {
    let opts = RuntimeOptions {
        memory_limit: jsrt::runtime::DEFAULT_MEMORY_LIMIT,
        max_stack_size: engine_default_max_stack_size(),
        can_block: false,
    };
    let depth = 100_000;
    let mut code = String::from("JSON.parse('");
    for _ in 0..depth {
        code.push_str("[");
    }
    for _ in 0..depth {
        code.push(']');
    }
    code.push_str("')");
    let r = eval_on_worker_thread(&code, opts);
    // Must not crash the process; any JS-level error is fine.
    if let Err(e) = r {
        let msg = format!("{:?}", e);
        assert!(
            msg.contains("stack") || msg.contains("SyntaxError") || msg.contains("RangeError"),
            "unexpected error: {msg}"
        );
    }
}
