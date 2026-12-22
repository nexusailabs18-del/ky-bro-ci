//! KYVELIX-W488A — async host-call bridge tests (QuickJS + JSC).
//!
//! Exercises `jsrt::async_host`: pending tokens, promise resolution via the
//! existing `run_jobs` pump, timeouts/cancellation, handler errors/panics,
//! concurrent pending calls across contexts, and leak/retention checks.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use jsrt::async_host::{
    async_bridge_count, install_async_host_bridge, uninstall_async_host_bridge, AsyncCall,
    AsyncHostCalls, AsyncHostInstall,
};
use jsrt::engine::{JsContextHandle, JsEngine, JsRuntimeHandle, RuntimeOptions};
use serde_json::{json, Value};

struct World {
    // Drop order: context before runtime.
    ctx: Box<dyn JsContextHandle>,
    rt: Arc<dyn JsRuntimeHandle>,
    calls: AsyncHostCalls,
    install: AsyncHostInstall,
}

impl World {
    fn from_rt(rt: Arc<dyn JsRuntimeHandle>) -> Self {
        let mut ctx = rt.new_context().expect("context");
        let calls = AsyncHostCalls::new();
        let install = install_async_host_bridge(&mut *ctx, calls.clone()).expect("install bridge");
        Self { ctx, rt, calls, install }
    }

    fn eval_str(&mut self, expr: &str) -> String {
        let code = format!("String({expr})");
        let v = self
            .ctx
            .eval_and_run_jobs(&code, "w488a-test.js")
            .unwrap_or_else(|e| panic!("eval failed for `{expr}`: {e}"));
        match v.to_json().as_str() {
            Some(s) => s.to_string(),
            None => panic!("expected string for `{expr}`: {}", v.to_json()),
        }
    }

    fn eval_json(&mut self, expr: &str) -> Value {
        let code = format!("JSON.stringify({expr})");
        let v = self
            .ctx
            .eval_and_run_jobs(&code, "w488a-test.js")
            .unwrap_or_else(|e| panic!("eval failed for `{expr}`: {e}"));
        let raw = v.to_json();
        let s = raw
            .as_str()
            .unwrap_or_else(|| panic!("no JSON string for `{expr}`: {raw}"));
        serde_json::from_str(s).unwrap_or_else(|e| panic!("bad JSON for `{expr}`: {s} ({e})"))
    }

    fn eval_raw(&mut self, code: &str) -> Value {
        let v = self
            .ctx
            .eval_and_run_jobs(code, "w488a-test.js")
            .unwrap_or_else(|e| panic!("eval failed: {e}\ncode: {code}"));
        v.to_json()
    }

    /// Eval without running the job pump (to observe pre-pump state).
    fn eval_no_jobs(&mut self, code: &str) -> Value {
        let v = self
            .ctx
            .eval(code, "w488a-test.js")
            .unwrap_or_else(|e| panic!("eval failed: {e}\ncode: {code}"));
        v.to_json()
    }

    fn pump(&mut self) {
        let _ = self.ctx.run_jobs();
    }
}

fn quickjs_world() -> World {
    let rt: Arc<dyn JsRuntimeHandle> = Arc::from(
        jsrt::backends::quickjs::QuickJsEngine
            .new_runtime(RuntimeOptions::default())
            .expect("quickjs runtime"),
    );
    World::from_rt(rt)
}

#[cfg(feature = "backend-jsc")]
fn jsc_world() -> World {
    let rt: Arc<dyn JsRuntimeHandle> = Arc::from(
        jsrt::backends::jsc::JscEngine::new()
            .expect("JscEngine::new")
            .new_runtime(RuntimeOptions::default())
            .expect("jsc runtime"),
    );
    World::from_rt(rt)
}

const A: &str = "globalThis[Symbol.for('kyvelix.internal')].__kyvelix_async";

fn check_basic(w: &mut World) {
    w.calls.register_handler("echo", |call, args| {
        let v = args.first().cloned().unwrap_or(Value::Null);
        call.complete(v);
        Ok(())
    });

    // Promise + then, resolved by the next run_jobs pump.
    let pending = w.eval_no_jobs(&format!(
        "(function(){{var A={A};globalThis.__r=null;globalThis.__e=null;\
         A.call('echo',['hello']).then(function(v){{globalThis.__r=v;}},function(e){{globalThis.__e=String(e);}});\
         return A.pendingCount();}})()"
    ));
    assert_eq!(pending.as_u64(), Some(1), "JS pending map should hold 1");
    assert_eq!(w.calls.pending_count(), 0, "handler completed synchronously");
    assert_eq!(w.calls.queued_count(), 1, "completion queued for pump");
    w.pump();
    assert_eq!(w.eval_str("globalThis.__r"), "hello");
    assert_eq!(w.eval_str("globalThis.__e"), "null");
    assert_eq!(w.eval_str(&format!("{A}.pendingCount()")), "0");
    assert_eq!(w.calls.pending_count(), 0);
    assert_eq!(w.calls.queued_count(), 0);
    let st = w.calls.stats();
    assert_eq!(st.submitted, 1);
    assert_eq!(st.completed, 1);
    assert_eq!(st.pending, 0);

    // async/await inside eval_and_run_jobs (one call resolves it).
    w.eval_raw(&format!(
        "(async function(){{var A={A};globalThis.__a=await A.call('echo',['awaited']);}})()"
    ));
    assert_eq!(w.eval_str("globalThis.__a"), "awaited");
    assert_eq!(w.calls.stats().completed, 2);
}

fn check_after_n_polls(w: &mut World) {
    let held: Arc<Mutex<Vec<AsyncCall>>> = Arc::new(Mutex::new(Vec::new()));
    let held2 = held.clone();
    w.calls.register_handler("delayed", move |call, _args| {
        held2.lock().unwrap().push(call);
        Ok(())
    });
    w.eval_raw(&format!(
        "(function(){{var A={A};globalThis.__d=null;globalThis.__de=null;\
         A.call('delayed',[42]).then(function(v){{globalThis.__d=v;}},function(e){{globalThis.__de=String(e);}});}})()"
    ));
    for _ in 0..5 {
        w.pump();
        assert_eq!(w.eval_str("globalThis.__d"), "null", "must stay pending");
        assert_eq!(w.calls.pending_count(), 1);
    }
    let call = held.lock().unwrap().pop().expect("held call");
    assert!(!call.is_cancelled());
    assert!(call.complete(json!(42)));
    assert!(!call.complete(json!(43)), "second complete must be false");
    w.pump();
    assert_eq!(w.eval_str("globalThis.__d"), "42");
    assert_eq!(w.eval_str("globalThis.__de"), "null");
    assert_eq!(w.calls.pending_count(), 0);
    assert_eq!(w.calls.queued_count(), 0);
}

fn check_timeout_and_cancel(w: &mut World) {
    let held: Arc<Mutex<Vec<AsyncCall>>> = Arc::new(Mutex::new(Vec::new()));
    let held2 = held.clone();
    w.calls.register_handler("never", move |call, _args| {
        held2.lock().unwrap().push(call);
        Ok(())
    });

    // Timeout (Rust-side deadline, checked by the pump).
    w.eval_no_jobs(&format!(
        "(function(){{var A={A};globalThis.__to=null;\
         A.call('never',[],30).catch(function(e){{globalThis.__to=e.code||e.message;}});}})()"
    ));
    assert_eq!(w.calls.pending_count(), 1);
    std::thread::sleep(Duration::from_millis(45));
    w.pump();
    assert_eq!(w.eval_str("globalThis.__to"), "timeout");
    assert_eq!(w.calls.pending_count(), 0);
    assert_eq!(w.calls.stats().timed_out, 1);
    let timed_out_call = held.lock().unwrap().pop().expect("timed out call");
    assert!(timed_out_call.is_cancelled());
    assert!(!timed_out_call.complete(json!(1)), "late complete after timeout");

    // JS-side cancel.
    w.eval_raw(&format!(
        "(function(){{var A={A};globalThis.__cc=null;\
         var r=A.callWithId('never',[]);globalThis.__cid=r.id;\
         r.promise.catch(function(e){{globalThis.__cc=e.code||e.message;}});}})()"
    ));
    let cid = w.eval_raw("globalThis.__cid").as_u64().expect("id");
    assert_eq!(w.eval_str(&format!("{A}.cancel(globalThis.__cid)")), "true");
    w.pump();
    assert_eq!(w.eval_str("globalThis.__cc"), "cancelled");
    assert_eq!(w.calls.pending_count(), 0);
    assert_eq!(w.calls.stats().cancelled, 1);
    let cancelled_call = held.lock().unwrap().pop().expect("cancelled call");
    assert!(!cancelled_call.complete(json!(2)), "complete after cancel");
    assert!(!w.calls.cancel(cid), "double cancel must be false");

    // Rust-side cancel.
    w.eval_raw(&format!(
        "(function(){{var A={A};globalThis.__rc=null;\
         var r=A.callWithId('never',[]);globalThis.__rid=r.id;\
         r.promise.catch(function(e){{globalThis.__rc=e.code||e.message;}});}})()"
    ));
    let rid = w.eval_raw("globalThis.__rid").as_u64().expect("id");
    assert!(w.calls.cancel(rid));
    w.pump();
    assert_eq!(w.eval_str("globalThis.__rc"), "cancelled");
    assert_eq!(w.calls.pending_count(), 0);
    assert_eq!(w.calls.stats().cancelled, 2);
    let _ = held.lock().unwrap().pop();
}

fn check_errors(w: &mut World) {
    w.calls.register_handler("err", |_call, _args| Err("boom".to_string()));
    w.calls.register_handler("panic", |_call, _args| -> Result<(), String> {
        panic!("handler panic test");
    });
    w.eval_raw(&format!(
        "(function(){{var A={A};globalThis.__err=null;globalThis.__pan=null;globalThis.__unk=null;\
         A.call('err',[]).catch(function(e){{globalThis.__err=e.message;}});\
         A.call('panic',[]).catch(function(e){{globalThis.__pan=e.message;}});\
         A.call('nope',[]).catch(function(e){{globalThis.__unk=e.message;}});}})()"
    ));
    w.pump();
    assert!(w.eval_str("globalThis.__err").contains("boom"));
    assert!(w.eval_str("globalThis.__pan").contains("panicked"));
    assert!(w.eval_str("globalThis.__unk").contains("unknown async host handler"));
    assert_eq!(w.calls.pending_count(), 0);
    assert_eq!(w.calls.queued_count(), 0);
    let st = w.calls.stats();
    assert_eq!(st.failed, 2, "err + panic counted as failed");
    assert_eq!(st.submitted, st.completed + st.failed + st.cancelled + st.timed_out + st.pending as u64);
}

fn check_out_of_order(w: &mut World) {
    let held: Arc<Mutex<Vec<AsyncCall>>> = Arc::new(Mutex::new(Vec::new()));
    let held2 = held.clone();
    w.calls.register_handler("hold", move |call, _args| {
        held2.lock().unwrap().push(call);
        Ok(())
    });
    w.eval_raw(&format!(
        "(function(){{var A={A};globalThis.__res=[];\
         for(var i=0;i<50;i++){{(function(k){{A.call('hold',[k]).then(function(v){{globalThis.__res[k]=v;}});}})(i);}}}})()"
    ));
    assert_eq!(w.calls.pending_count(), 50);
    let calls: Vec<AsyncCall> = held.lock().unwrap().drain(..).collect();
    assert_eq!(calls.len(), 50);
    for (i, call) in calls.into_iter().enumerate().rev() {
        assert!(call.complete(json!(i)));
    }
    w.pump();
    let res = w.eval_json("globalThis.__res");
    let arr = res.as_array().expect("array");
    assert_eq!(arr.len(), 50);
    for (i, v) in arr.iter().enumerate() {
        assert_eq!(v.as_u64(), Some(i as u64), "result {i}");
    }
    assert_eq!(w.calls.pending_count(), 0);
    assert_eq!(w.calls.queued_count(), 0);
}

fn check_await_chain(w: &mut World) {
    let held: Arc<Mutex<Vec<AsyncCall>>> = Arc::new(Mutex::new(Vec::new()));
    let held2 = held.clone();
    w.calls.register_handler("step", move |call, _args| {
        held2.lock().unwrap().push(call);
        Ok(())
    });
    w.eval_raw(&format!(
        "(async function(){{var A={A};globalThis.__sum=null;\
         var a=await A.call('step',[1]);var b=await A.call('step',[2]);globalThis.__sum=a+b;}})()"
    ));
    assert_eq!(w.calls.pending_count(), 1);
    let first = held.lock().unwrap().pop().expect("first");
    assert!(first.complete(json!(1)));
    w.pump();
    assert_eq!(w.eval_str("globalThis.__sum"), "null");
    assert_eq!(w.calls.pending_count(), 1, "second call submitted by continuation");
    let second = held.lock().unwrap().pop().expect("second");
    assert!(second.complete(json!(2)));
    w.pump();
    assert_eq!(w.eval_str("globalThis.__sum"), "3");
    assert_eq!(w.calls.pending_count(), 0);
}

fn check_sync_path_unchanged(w: &mut World) {
    w.ctx
        .register_fn(
            "sync_add",
            2,
            Box::new(|_ctx, args| {
                let a = args.first().and_then(|v| v.to_json().as_i64()).unwrap_or(0);
                let b = args.get(1).and_then(|v| v.to_json().as_i64()).unwrap_or(0);
                Ok(json!(a + b))
            }),
        )
        .expect("register sync fn");
    assert_eq!(w.eval_str("sync_add(2,3)"), "5");
    assert_eq!(w.calls.stats().submitted, 0, "sync path untouched");
}

fn check_leak_and_uninstall(w: &mut World) {
    let baseline = async_bridge_count();
    let held: Arc<Mutex<Vec<AsyncCall>>> = Arc::new(Mutex::new(Vec::new()));
    let held2 = held.clone();
    w.calls.register_handler("hold", move |call, _args| {
        held2.lock().unwrap().push(call);
        Ok(())
    });
    w.eval_raw(&format!(
        "(function(){{var A={A};for(var i=0;i<200;i++)A.callWithId('hold',[i]);}})()"
    ));
    assert_eq!(w.calls.pending_count(), 200);
    let calls: Vec<AsyncCall> = held.lock().unwrap().drain(..).collect();
    assert_eq!(calls.len(), 200);
    for (i, call) in calls.iter().enumerate() {
        if i < 100 {
            assert!(call.complete(json!(i)));
        } else if i < 150 {
            assert!(call.fail(format!("fail-{i}")));
        } else {
            assert!(call.is_cancelled() == false);
            assert!(w.calls.cancel(call.id()));
        }
    }
    w.pump();
    let st = w.calls.stats();
    assert_eq!(st.submitted, 200);
    assert_eq!(st.completed, 100);
    assert_eq!(st.failed, 50);
    assert_eq!(st.cancelled, 50);
    assert_eq!(st.pending, 0);
    assert_eq!(st.queued, 0);
    assert_eq!(
        st.submitted,
        st.completed + st.failed + st.cancelled + st.timed_out + st.pending as u64
    );
    assert_eq!(w.eval_str(&format!("{A}.pendingCount()")), "0");
    assert_eq!(w.eval_str(&format!("{A}.stats().pending")), "0");

    // cancel_all() cancels every pending call (teardown helper).
    w.eval_raw(&format!(
        "(function(){{var A={A};for(var i=0;i<5;i++)A.callWithId('hold',[i]);}})()"
    ));
    assert_eq!(w.calls.pending_count(), 5);
    assert_eq!(w.calls.cancel_all(), 5);
    assert_eq!(w.calls.pending_count(), 0);
    w.pump();
    assert_eq!(w.eval_str(&format!("{A}.pendingCount()")), "0");
    assert_eq!(w.calls.stats().cancelled, 55);
    let _ = held.lock().unwrap().drain(..);

    // Uninstall removes the shim + raw host fns and the pump hook.
    assert!(uninstall_async_host_bridge(&mut *w.ctx));
    assert_eq!(async_bridge_count(), baseline - 1);
    assert_eq!(
        w.eval_str("typeof globalThis[Symbol.for('kyvelix.internal')].__kyvelix_async"),
        "undefined"
    );
    assert_eq!(w.eval_str("typeof globalThis.__kyvelix_async_submit"), "undefined");
    assert!(!uninstall_async_host_bridge(&mut *w.ctx));
}

fn check_concurrent_contexts(engine: &str, n: usize) {
    // Build n contexts. QuickJS: one runtime with n contexts (per-tab
    // runtimes are even more independent). JSC: one runtime with n contexts
    // in the SAME shared group — the worst case from W461A/W481A.
    let rt: Arc<dyn JsRuntimeHandle> = if engine == "quickjs" {
        Arc::from(
            jsrt::backends::quickjs::QuickJsEngine
                .new_runtime(RuntimeOptions::default())
                .expect("quickjs runtime"),
        )
    } else {
        #[cfg(feature = "backend-jsc")]
        {
            Arc::from(
                jsrt::backends::jsc::JscEngine::new()
                    .expect("JscEngine::new")
                    .new_runtime(RuntimeOptions::default())
                    .expect("jsc runtime"),
            )
        }
        #[cfg(not(feature = "backend-jsc"))]
        {
            panic!("jsc not compiled");
        }
    };
    let mut worlds: Vec<World> = (0..n).map(|_| World::from_rt(rt.clone())).collect();
    for (i, w) in worlds.iter_mut().enumerate() {
        let idx = i as u64;
        w.calls.register_handler("sleep", move |call, args| {
            let v = args.first().cloned().unwrap_or(json!(idx));
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(50));
                call.complete(v);
            });
            Ok(())
        });
        w.eval_no_jobs(&format!(
            "(function(){{var A={A};globalThis.__res=null;globalThis.__err=null;\
             A.call('sleep',[{idx}]).then(function(v){{globalThis.__res=v;}},function(e){{globalThis.__err=String(e);}});}})()"
        ));
        assert_eq!(w.calls.pending_count(), 1, "ctx {i} pending after submit");
    }
    let t0 = Instant::now();
    // While all n calls are pending, every context must still be responsive
    // (no VM lock held during the wait). Use eval without the job pump so
    // the pending calls stay pending for the check.
    for (i, w) in worlds.iter_mut().enumerate() {
        let t = Instant::now();
        let v = w.eval_no_jobs("String(1+1)");
        assert_eq!(v.as_str(), Some("2"), "context {i} responsive while pending");
        assert!(t.elapsed() < Duration::from_millis(100), "context {i} eval blocked");
        assert_eq!(w.calls.pending_count(), 1);
    }
    let mut done = vec![false; n];
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && done.iter().any(|d| !d) {
        for (i, w) in worlds.iter_mut().enumerate() {
            if done[i] {
                continue;
            }
            w.pump();
            if w.eval_str("globalThis.__res") != "null" {
                done[i] = true;
            }
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    let elapsed = t0.elapsed();
    assert!(done.iter().all(|d| *d), "all {n} contexts resolved: {done:?}");
    for (i, w) in worlds.iter_mut().enumerate() {
        assert_eq!(w.eval_str("globalThis.__res"), i.to_string(), "ctx {i} value");
        assert_eq!(w.eval_str("globalThis.__err"), "null");
        assert_eq!(w.calls.pending_count(), 0);
        assert_eq!(w.calls.queued_count(), 0);
    }
    // Serialized waits would be n * 50ms; concurrent waits ~50-150ms.
    let serial_ms = (n as u64) * 50;
    assert!(
        elapsed < Duration::from_millis(serial_ms / 2),
        "{engine}: {n} concurrent pending calls took {elapsed:?} (serialized would be ~{serial_ms}ms)"
    );
    eprintln!(
        "[W488A] {engine}: {n} contexts concurrent pending async calls resolved in {:.1}ms (serialized ~{serial_ms}ms)",
        elapsed.as_secs_f64() * 1000.0
    );
}

#[test]
fn w488a_quickjs_basic() {
    let mut w = quickjs_world();
    check_basic(&mut w);
}

#[test]
fn w488a_quickjs_after_n_polls() {
    let mut w = quickjs_world();
    check_after_n_polls(&mut w);
}

#[test]
fn w488a_quickjs_timeout_cancel() {
    let mut w = quickjs_world();
    check_timeout_and_cancel(&mut w);
}

#[test]
fn w488a_quickjs_errors() {
    let mut w = quickjs_world();
    check_errors(&mut w);
}

#[test]
fn w488a_quickjs_out_of_order() {
    let mut w = quickjs_world();
    check_out_of_order(&mut w);
}

#[test]
fn w488a_quickjs_await_chain() {
    let mut w = quickjs_world();
    check_await_chain(&mut w);
}

#[test]
fn w488a_quickjs_sync_path() {
    let mut w = quickjs_world();
    check_sync_path_unchanged(&mut w);
}

#[test]
fn w488a_quickjs_leak_uninstall() {
    let mut w = quickjs_world();
    check_leak_and_uninstall(&mut w);
}

#[test]
fn w488a_quickjs_concurrent_contexts() {
    check_concurrent_contexts("quickjs", 8);
}

#[cfg(feature = "backend-jsc")]
#[test]
fn w488a_jsc_basic() {
    let mut w = jsc_world();
    check_basic(&mut w);
}

#[cfg(feature = "backend-jsc")]
#[test]
fn w488a_jsc_after_n_polls() {
    let mut w = jsc_world();
    check_after_n_polls(&mut w);
}

#[cfg(feature = "backend-jsc")]
#[test]
fn w488a_jsc_timeout_cancel() {
    let mut w = jsc_world();
    check_timeout_and_cancel(&mut w);
}

#[cfg(feature = "backend-jsc")]
#[test]
fn w488a_jsc_errors() {
    let mut w = jsc_world();
    check_errors(&mut w);
}

#[cfg(feature = "backend-jsc")]
#[test]
fn w488a_jsc_out_of_order() {
    let mut w = jsc_world();
    check_out_of_order(&mut w);
}

#[cfg(feature = "backend-jsc")]
#[test]
fn w488a_jsc_await_chain() {
    let mut w = jsc_world();
    check_await_chain(&mut w);
}

#[cfg(feature = "backend-jsc")]
#[test]
fn w488a_jsc_sync_path() {
    let mut w = jsc_world();
    check_sync_path_unchanged(&mut w);
}

#[cfg(feature = "backend-jsc")]
#[test]
fn w488a_jsc_leak_uninstall() {
    let mut w = jsc_world();
    check_leak_and_uninstall(&mut w);
}

#[cfg(feature = "backend-jsc")]
#[test]
fn w488a_jsc_concurrent_contexts() {
    check_concurrent_contexts("jsc", 25);
}
