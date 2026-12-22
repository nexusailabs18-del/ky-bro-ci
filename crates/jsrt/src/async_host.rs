//! KYVELIX-W488A — engine-agnostic async host calls (non-blocking fetch).
//!
//! The existing host-fn seam (`JsContextHandle::register_fn`) is synchronous:
//! the JS call does not return until the Rust closure returns. A host closure
//! that waits on the network therefore holds whatever VM lock the host holds
//! around the eval (on JSC, the shared `JSContextGroup` lock — 25 tabs per
//! group serialize behind one blocking fetch; see W461A/W481A).
//!
//! This module adds an **async** host-call path behind the same §5.0 seam,
//! with no engine types in any public signature:
//!
//! * [`AsyncHostCalls`] is a thread-safe registry of named handlers plus a
//!   pending-call table and a completion queue. A handler is invoked
//!   synchronously by `submit` and must return quickly (start a fetch job,
//!   spawn a task/thread, enqueue work); it receives an [`AsyncCall`] handle
//!   and calls [`AsyncCall::complete`] / [`AsyncCall::fail`] later from any
//!   thread. `submit` returns a numeric **token** immediately.
//! * [`install_async_host_bridge`] registers five small host functions
//!   (`__kyvelix_async_submit`, `__kyvelix_async_poll`,
//!   `__kyvelix_async_cancel`, `__kyvelix_async_pending`,
//!   `__kyvelix_async_stats`) and evaluates a tiny JS shim that wraps the
//!   token in a native `Promise` and keeps `id -> {resolve, reject}` in a
//!   `Map`. The shim is published at
//!   `globalThis[Symbol.for('kyvelix.internal')].__kyvelix_async`:
//!
//!   ```js
//!   const A = globalThis[Symbol.for('kyvelix.internal')].__kyvelix_async;
//!   const result = await A.call('fetch_script', [url, mode, prefetchId, charset], 30000);
//!   ```
//!
//! * The engine's existing job pump drains completions automatically: both
//!   backends' `run_jobs` call [`pump_context_with`] before executing
//!   microtasks. When the registry has a completed call (or an expired
//!   deadline) the pump evaluates a tiny drain snippet that resolves/rejects
//!   the JS promises; the normal microtask pump then runs the continuations.
//!   No VM lock is held while a call is pending — the host fn returned the
//!   token immediately.
//! * Sync host functions (`register_fn` / `register_fn_js`) are untouched.
//!
//! ## cdp hook (exact)
//!
//! ```text
//! let calls = jsrt::async_host::AsyncHostCalls::new();
//! calls.register_handler("fetch_script", move |call, args| {
//!     // start the fetch job (non-blocking) and arrange completion:
//!     let job = ky_script_fetch_start(...);
//!     std::thread::spawn(move || {
//!         let resp = wait_for_job(job);          // no VM lock held
//!         call.complete(resp);                   // or call.fail("network error")
//!     });
//!     Ok(())
//! });
//! let install = jsrt::async_host::install_async_host_bridge(&mut *ctx, calls.clone())?;
//! // store `calls` in the world state; in the existing pump loop:
//! let _ = ctx.run_jobs();                        // auto-drains completions + microtasks
//! // prelude: await I.__kyvelix_async.call('fetch_script', [url, mode, id, charset], 30000)
//! ```
//!
//! `calls.complete(id, value)` / `calls.fail(id, msg)` / `calls.cancel(id)` are
//! thread-safe and may be called from the host's event loop or a worker
//! thread. `calls.poll_async_host_calls()` drains the completion queue for
//! hosts that drive completions themselves (without the JS shim); with the
//! bridge installed, `run_jobs()` is the drain point and cdp should not also
//! call `poll_async_host_calls()` (it would steal completions from the shim).

use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex, Weak};
use std::time::Instant;

use serde_json::{json, Value};

use crate::engine::{JsContextHandle, JsValueHandle};

/// Handler invoked synchronously by [`AsyncHostCalls::submit`].
///
/// It must return quickly and must not block on I/O. `call.complete(...)` /
/// `call.fail(...)` may be called before returning (synchronous completion)
/// or later from any thread.
pub type AsyncHandler =
    dyn Fn(AsyncCall, &[Value]) -> Result<(), String> + Send + Sync + 'static;

/// One completed (or failed/cancelled/timed-out) async host call.
#[derive(Debug, Clone)]
pub struct AsyncCompletion {
    pub id: u64,
    pub ok: bool,
    pub value: Value,
    pub error: String,
    /// `""` on success; `"error"`, `"cancelled"` or `"timeout"` on failure.
    pub code: &'static str,
}

/// Snapshot of registry counters (diagnostics / leak checks).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AsyncHostStats {
    pub submitted: u64,
    pub completed: u64,
    pub failed: u64,
    pub cancelled: u64,
    pub timed_out: u64,
    pub pending: usize,
    pub queued: usize,
    pub max_pending: usize,
}

/// Result of installing the async bridge on a context.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AsyncHostInstall {
    pub install_id: u64,
    pub context_key: usize,
}

struct PendingCall {
    /// Absolute deadline in ns since `EPOCH`; 0 = no timeout.
    deadline_ns: u64,
}

#[derive(Default)]
struct State {
    handlers: HashMap<String, Arc<AsyncHandler>>,
    pending: HashMap<u64, PendingCall>,
    /// KYVELIX-W504A: (deadline_ns, id) ordered set — min deadline is
    /// `iter().next()` (O(1)) and expiry pops only elapsed entries, instead
    /// of scanning all pending calls on every timed submit/complete/poll.
    deadlines: BTreeSet<(u64, u64)>,
    completed: VecDeque<AsyncCompletion>,
    submitted: u64,
    completed_n: u64,
    failed: u64,
    cancelled: u64,
    timed_out: u64,
    max_pending: usize,
}

struct Inner {
    state: Mutex<State>,
    next_id: AtomicU64,
    pending: AtomicUsize,
    queued: AtomicUsize,
    deadline_ns: AtomicU64,
    /// KYVELIX-W554A: optional completion notifier (workers install a
    /// WaitSignal::notify hook so an async completion queued from any thread
    /// wakes a blocked bounded wait immediately instead of sleeping to its
    /// deadline).
    wake_hook: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
}

/// Invoke the installed wake hook (if any) without holding any registry lock.
fn fire_wake_hook(inner: &Arc<Inner>) {
    let hook = inner
        .wake_hook
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    if let Some(h) = hook {
        h();
    }
}

static EPOCH: LazyLock<Instant> = LazyLock::new(Instant::now);

#[inline]
fn now_ns() -> u64 {
    EPOCH.elapsed().as_nanos() as u64
}

#[inline]
fn min_deadline(deadlines: &BTreeSet<(u64, u64)>) -> u64 {
    deadlines.iter().next().map(|(d, _)| *d).unwrap_or(0)
}

/// Thread-safe async host-call registry + completion queue.
///
/// Cheap to clone (an `Arc` handle); clones share the same pending table and
/// completion queue. One registry is normally created per JS context/world.
#[derive(Clone)]
pub struct AsyncHostCalls {
    inner: Arc<Inner>,
}

impl Default for AsyncHostCalls {
    fn default() -> Self {
        Self::new()
    }
}

impl AsyncHostCalls {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Inner {
                state: Mutex::new(State::default()),
                next_id: AtomicU64::new(1),
                pending: AtomicUsize::new(0),
                queued: AtomicUsize::new(0),
                deadline_ns: AtomicU64::new(0),
                wake_hook: Mutex::new(None),
            }),
        }
    }

    /// KYVELIX-W554A: install a notification hook fired whenever a completion
    /// is queued (complete / fail / cancel / cancel_all) from any thread.
    pub fn set_wake_hook<F>(&self, hook: F)
    where
        F: Fn() + Send + Sync + 'static,
    {
        *self.inner.wake_hook.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(hook));
    }

    /// Remove the completion notification hook.
    pub fn clear_wake_hook(&self) {
        *self.inner.wake_hook.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    /// KYVELIX-W554A: time until the earliest pending call deadline, or
    /// `None` if no call has a deadline. `Some(0)` means a deadline has
    /// already elapsed and the next pump will expire it.
    pub fn time_until_next_deadline(&self) -> Option<std::time::Duration> {
        let d = self.inner.deadline_ns.load(Ordering::Relaxed);
        if d == 0 {
            return None;
        }
        Some(std::time::Duration::from_nanos(d.saturating_sub(now_ns())))
    }

    /// Register (or replace) a named async handler.
    pub fn register_handler<F>(&self, name: impl Into<String>, handler: F)
    where
        F: Fn(AsyncCall, &[Value]) -> Result<(), String> + Send + Sync + 'static,
    {
        let mut st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        st.handlers.insert(name.into(), Arc::new(handler));
    }

    /// Remove a named handler; returns whether it existed.
    pub fn unregister_handler(&self, name: &str) -> bool {
        let mut st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        st.handlers.remove(name).is_some()
    }

    /// Submit a call: allocate a token, insert it into the pending table and
    /// invoke the handler synchronously. Returns the token immediately.
    ///
    /// If the handler returns `Err` (or panics), the pending entry is removed
    /// and the error is returned to the caller (the JS shim turns it into a
    /// rejected promise).
    pub fn submit(&self, name: &str, args: &[Value], timeout_ms: u64) -> Result<u64, String> {
        let id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        let deadline_ns = if timeout_ms > 0 {
            now_ns().saturating_add(timeout_ms.saturating_mul(1_000_000))
        } else {
            0
        };
        let handler = {
            let mut st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            let Some(handler) = st.handlers.get(name).cloned() else {
                return Err(format!("unknown async host handler: {name}"));
            };
            st.submitted += 1;
            st.pending.insert(id, PendingCall { deadline_ns });
            if deadline_ns != 0 {
                st.deadlines.insert((deadline_ns, id));
            }
            let pending = st.pending.len();
            if pending > st.max_pending {
                st.max_pending = pending;
            }
            let deadline = min_deadline(&st.deadlines);
            drop(st);
            self.inner.pending.store(pending, Ordering::Relaxed);
            self.inner.deadline_ns.store(deadline, Ordering::Relaxed);
            handler
        };
        let call = AsyncCall {
            inner: self.inner.clone(),
            id,
        };
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| handler(call, args)));
        match result {
            Ok(Ok(())) => Ok(id),
            Ok(Err(msg)) => {
                remove_pending_no_completion(&self.inner, id);
                Err(msg)
            }
            Err(_) => {
                remove_pending_no_completion(&self.inner, id);
                Err("async host handler panicked".to_string())
            }
        }
    }

    /// Complete a pending call with a JSON value. Returns `false` if the call
    /// is no longer pending (already completed, cancelled or timed out).
    pub fn complete(&self, id: u64, value: Value) -> bool {
        complete_inner(&self.inner, id, value)
    }

    /// Fail a pending call with an error message. Returns `false` if the call
    /// is no longer pending.
    pub fn fail(&self, id: u64, error: impl Into<String>) -> bool {
        fail_inner(&self.inner, id, error.into())
    }

    /// Cancel a pending call. Returns `false` if the call is no longer pending.
    pub fn cancel(&self, id: u64) -> bool {
        cancel_inner(&self.inner, id)
    }

    /// Cancel every pending call (context/world teardown helper). Returns
    /// the number of calls cancelled; each queues a `cancelled` completion.
    pub fn cancel_all(&self) -> usize {
        let mut st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        let ids: Vec<u64> = st.pending.keys().copied().collect();
        let n = ids.len();
        for id in ids {
            if st.pending.remove(&id).is_some() {
                st.cancelled += 1;
                st.completed.push_back(AsyncCompletion {
                    id,
                    ok: false,
                    value: Value::Null,
                    error: "cancelled".to_string(),
                    code: "cancelled",
                });
            }
        }
        st.deadlines.clear();
        let pending = st.pending.len();
        let queued = st.completed.len();
        drop(st);
        self.inner.pending.store(pending, Ordering::Relaxed);
        self.inner.queued.store(queued, Ordering::Relaxed);
        self.inner.deadline_ns.store(0, Ordering::Relaxed);
        if n > 0 {
            fire_wake_hook(&self.inner);
        }
        n
    }

    /// Number of calls still pending (not completed/failed/cancelled/timed out).
    pub fn pending_count(&self) -> usize {
        self.inner.pending.load(Ordering::Relaxed)
    }

    /// Number of completions queued but not yet drained.
    pub fn queued_count(&self) -> usize {
        self.inner.queued.load(Ordering::Relaxed)
    }

    pub fn has_pending(&self) -> bool {
        self.pending_count() > 0
    }

    /// Cheap check used by the job-pump hook: is there a completion queued or
    /// a deadline that has elapsed?
    pub fn has_ready(&self) -> bool {
        if self.inner.queued.load(Ordering::Relaxed) > 0 {
            return true;
        }
        let d = self.inner.deadline_ns.load(Ordering::Relaxed);
        d != 0 && now_ns() >= d
    }

    /// Expire timed-out calls and drain the completion queue.
    ///
    /// With the JS bridge installed, `run_jobs()` drains through the shim's
    /// poll host fn; call this directly only when driving completions from
    /// Rust without the JS shim.
    pub fn poll_async_host_calls(&self) -> Vec<AsyncCompletion> {
        let mut st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        let now = now_ns();
        // Split off all deadlines <= now in O(log N) and drain them without
        // per-entry tree removal (expiry of N calls stays O(N), not O(N log N)).
        let rest = st.deadlines.split_off(&(now.saturating_add(1), 0));
        let expired = std::mem::replace(&mut st.deadlines, rest);
        for (_deadline, id) in expired {
            if st.pending.remove(&id).is_some() {
                st.timed_out += 1;
                st.completed.push_back(AsyncCompletion {
                    id,
                    ok: false,
                    value: Value::Null,
                    error: "async host call timed out".to_string(),
                    code: "timeout",
                });
            }
        }
        let out: Vec<AsyncCompletion> = st.completed.drain(..).collect();
        let pending = st.pending.len();
        let queued = st.completed.len();
        let deadline = min_deadline(&st.deadlines);
        drop(st);
        self.inner.pending.store(pending, Ordering::Relaxed);
        self.inner.queued.store(queued, Ordering::Relaxed);
        self.inner.deadline_ns.store(deadline, Ordering::Relaxed);
        out
    }

    /// Snapshot of counters. Invariant:
    /// `submitted == completed + failed + cancelled + timed_out + pending`.
    pub fn stats(&self) -> AsyncHostStats {
        let st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        AsyncHostStats {
            submitted: st.submitted,
            completed: st.completed_n,
            failed: st.failed,
            cancelled: st.cancelled,
            timed_out: st.timed_out,
            pending: st.pending.len(),
            queued: st.completed.len(),
            max_pending: st.max_pending,
        }
    }
}

/// Handle passed to an async handler; completes/fails the pending call.
#[derive(Clone)]
pub struct AsyncCall {
    inner: Arc<Inner>,
    id: u64,
}

impl AsyncCall {
    pub fn id(&self) -> u64 {
        self.id
    }

    /// Complete the call with a JSON value. Returns `false` if it was already
    /// completed/cancelled/timed out.
    pub fn complete(&self, value: Value) -> bool {
        complete_inner(&self.inner, self.id, value)
    }

    /// Fail the call with an error message. Returns `false` if it was already
    /// completed/cancelled/timed out.
    pub fn fail(&self, error: impl Into<String>) -> bool {
        fail_inner(&self.inner, self.id, error.into())
    }

    /// True once the call is no longer pending (cancelled, timed out, or
    /// already completed). Handlers can poll this to stop background work.
    pub fn is_cancelled(&self) -> bool {
        let st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        !st.pending.contains_key(&self.id)
    }
}

fn complete_inner(inner: &Arc<Inner>, id: u64, value: Value) -> bool {
    let mut st = inner.state.lock().unwrap_or_else(|e| e.into_inner());
    let Some(removed) = st.pending.remove(&id) else {
        return false;
    };
    st.completed_n += 1;
    st.completed.push_back(AsyncCompletion {
        id,
        ok: true,
        value,
        error: String::new(),
        code: "",
    });
    let pending = st.pending.len();
    let queued = st.completed.len();
    if removed.deadline_ns != 0 {
        st.deadlines.remove(&(removed.deadline_ns, id));
    }
    let deadline = min_deadline(&st.deadlines);
    drop(st);
    inner.pending.store(pending, Ordering::Relaxed);
    inner.queued.store(queued, Ordering::Relaxed);
    inner.deadline_ns.store(deadline, Ordering::Relaxed);
    fire_wake_hook(inner);
    true
}

fn fail_inner(inner: &Arc<Inner>, id: u64, error: String) -> bool {
    let mut st = inner.state.lock().unwrap_or_else(|e| e.into_inner());
    let Some(removed) = st.pending.remove(&id) else {
        return false;
    };
    st.failed += 1;
    st.completed.push_back(AsyncCompletion {
        id,
        ok: false,
        value: Value::Null,
        error,
        code: "error",
    });
    let pending = st.pending.len();
    let queued = st.completed.len();
    if removed.deadline_ns != 0 {
        st.deadlines.remove(&(removed.deadline_ns, id));
    }
    let deadline = min_deadline(&st.deadlines);
    drop(st);
    inner.pending.store(pending, Ordering::Relaxed);
    inner.queued.store(queued, Ordering::Relaxed);
    inner.deadline_ns.store(deadline, Ordering::Relaxed);
    fire_wake_hook(inner);
    true
}

fn cancel_inner(inner: &Arc<Inner>, id: u64) -> bool {
    let mut st = inner.state.lock().unwrap_or_else(|e| e.into_inner());
    let Some(removed) = st.pending.remove(&id) else {
        return false;
    };
    st.cancelled += 1;
    st.completed.push_back(AsyncCompletion {
        id,
        ok: false,
        value: Value::Null,
        error: "cancelled".to_string(),
        code: "cancelled",
    });
    let pending = st.pending.len();
    let queued = st.completed.len();
    if removed.deadline_ns != 0 {
        st.deadlines.remove(&(removed.deadline_ns, id));
    }
    let deadline = min_deadline(&st.deadlines);
    drop(st);
    inner.pending.store(pending, Ordering::Relaxed);
    inner.queued.store(queued, Ordering::Relaxed);
    inner.deadline_ns.store(deadline, Ordering::Relaxed);
    fire_wake_hook(inner);
    true
}

fn remove_pending_no_completion(inner: &Arc<Inner>, id: u64) -> bool {
    let mut st = inner.state.lock().unwrap_or_else(|e| e.into_inner());
    let Some(removed) = st.pending.remove(&id) else {
        return false;
    };
    st.failed += 1;
    let pending = st.pending.len();
    if removed.deadline_ns != 0 {
        st.deadlines.remove(&(removed.deadline_ns, id));
    }
    let deadline = min_deadline(&st.deadlines);
    drop(st);
    inner.pending.store(pending, Ordering::Relaxed);
    inner.deadline_ns.store(deadline, Ordering::Relaxed);
    true
}

/// Size of one pending-call entry (diagnostics for memory accounting).
pub fn pending_call_struct_bytes() -> usize {
    std::mem::size_of::<PendingCall>()
}

/// Size of one completion entry (diagnostics for memory accounting).
pub fn completion_struct_bytes() -> usize {
    std::mem::size_of::<AsyncCompletion>()
}

// ---------------------------------------------------------------------
// Per-context bridge registry + job-pump hook
// ---------------------------------------------------------------------

struct BridgeEntry {
    calls: AsyncHostCalls,
    #[allow(dead_code)]
    install_id: u64,
}

static BRIDGES: LazyLock<Mutex<HashMap<usize, Arc<BridgeEntry>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static BRIDGE_COUNT: AtomicUsize = AtomicUsize::new(0);
static NEXT_INSTALL_ID: AtomicU64 = AtomicU64::new(1);

thread_local! {
    static BRIDGE_CACHE: RefCell<[(usize, Weak<BridgeEntry>); 8]> =
        RefCell::new(std::array::from_fn(|_| (0usize, Weak::new())));
}

fn lookup_bridge(key: usize) -> Option<Arc<BridgeEntry>> {
    if BRIDGE_COUNT.load(Ordering::Relaxed) == 0 {
        return None;
    }
    let idx = key & 7;
    let cached = BRIDGE_CACHE.with(|c| {
        let c = c.borrow();
        let (k, w) = &c[idx];
        if *k == key {
            w.upgrade()
        } else {
            None
        }
    });
    if cached.is_some() {
        return cached;
    }
    let entry = BRIDGES.lock().ok()?.get(&key).cloned()?;
    BRIDGE_CACHE.with(|c| {
        let mut c = c.borrow_mut();
        c[idx] = (key, Arc::downgrade(&entry));
    });
    Some(entry)
}

/// Remove the bridge entry for a context (called from context teardown).
pub(crate) fn unregister_context(key: usize) -> bool {
    let removed = match BRIDGES.lock() {
        Ok(mut map) => map.remove(&key).is_some(),
        Err(e) => e.into_inner().remove(&key).is_some(),
    };
    if removed {
        BRIDGE_COUNT.fetch_sub(1, Ordering::Relaxed);
    }
    removed
}

/// Number of contexts with an installed async bridge (diagnostics/tests).
pub fn async_bridge_count() -> usize {
    BRIDGE_COUNT.load(Ordering::Relaxed)
}

/// Native context key for the supported backends (QuickJS / JSC).
///
/// The key is the engine's own context pointer, so it is identical for the
/// owning handle and any borrowed host-fn facade over the same context.
pub fn context_key(ctx: &dyn JsContextHandle) -> Option<usize> {
    if let Some(q) = ctx
        .as_any()
        .downcast_ref::<crate::backends::quickjs::QuickJsContext>()
    {
        return Some(q.raw_ctx() as usize);
    }
    // KYVELIX-W554A: high-level Context (workers own one directly).
    if let Some(c) = ctx
        .as_any()
        .downcast_ref::<crate::context::Context>()
    {
        return Some(c.raw() as usize);
    }
    #[cfg(feature = "backend-jsc")]
    if let Some(j) = ctx
        .as_any()
        .downcast_ref::<crate::backends::jsc::JscContext>()
    {
        return Some(j.raw_ctx_ptr());
    }
    None
}

/// Drain completed async host calls into the JS shim (if any) before the
/// backend's microtask pump runs. Called from both backends' `run_jobs`.
///
/// Fast path when no bridge is installed: one relaxed atomic load. When a
/// bridge is installed but nothing is ready: a thread-local cache hit plus
/// two relaxed atomic loads (no mutex, no eval).
pub(crate) fn pump_context_with<F>(key: usize, mut eval: F) -> usize
where
    F: FnMut(&str, &str) -> Result<(), String>,
{
    let Some(entry) = lookup_bridge(key) else {
        return 0;
    };
    if !entry.calls.has_ready() {
        return 0;
    }
    let _ = eval(DRAIN_JS, "kyvelix-async-drain.js");
    1
}

/// Public manual pump: drain completions into JS promises and let the caller
/// run microtasks (`run_jobs`) afterwards. Normally unnecessary because
/// `run_jobs` already pumps automatically.
pub fn pump_async_host_calls(ctx: &mut dyn JsContextHandle) -> usize {
    let Some(key) = context_key(ctx) else {
        return 0;
    };
    pump_context_with(key, |code, file| {
        ctx.eval(code, file).map(|_| ()).map_err(|e| e.to_string())
    })
}

const DRAIN_JS: &str = "(function(){try{var I=globalThis[Symbol.for('kyvelix.internal')];if(I&&I.__kyvelix_async&&typeof I.__kyvelix_async.drain==='function')return I.__kyvelix_async.drain();}catch(e){}return 0;})()";

const ROLLBACK_JS: &str = "(function(){try{var I=globalThis[Symbol.for('kyvelix.internal')];if(I)delete I.__kyvelix_async;}catch(e){}var n=['__kyvelix_async_submit','__kyvelix_async_poll','__kyvelix_async_cancel','__kyvelix_async_pending','__kyvelix_async_stats'];for(var i=0;i<n.length;i++){try{delete globalThis[n[i]];}catch(e){}}})()";

const SHIM_TEMPLATE: &str = r#"(function () {
  var I = globalThis[Symbol.for('kyvelix.internal')] || (globalThis[Symbol.for('kyvelix.internal')] = Object.create(null));
  var TOKEN = __TOKEN__;
  var submit = globalThis.__kyvelix_async_submit;
  var poll = globalThis.__kyvelix_async_poll;
  var cancelFn = globalThis.__kyvelix_async_cancel;
  var pendingFn = globalThis.__kyvelix_async_pending;
  var statsFn = globalThis.__kyvelix_async_stats;
  try { delete globalThis.__kyvelix_async_submit; } catch (e) {}
  try { delete globalThis.__kyvelix_async_poll; } catch (e) {}
  try { delete globalThis.__kyvelix_async_cancel; } catch (e) {}
  try { delete globalThis.__kyvelix_async_pending; } catch (e) {}
  try { delete globalThis.__kyvelix_async_stats; } catch (e) {}
  var pending = new Map();
  function callWithId(name, args, timeoutMs) {
    var id;
    var t = timeoutMs ? Math.max(0, Math.floor(Number(timeoutMs))) : 0;
    try {
      var a = args === undefined ? [] : args;
      var callArgs = [TOKEN, String(name), t];
      for (var i = 0; i < a.length; i++) callArgs.push(a[i]);
      id = submit.apply(null, callArgs);
    } catch (e) {
      return { id: 0, promise: Promise.reject(e) };
    }
    var promise = new Promise(function (resolve, reject) {
      pending.set(id, { resolve: resolve, reject: reject });
    });
    return { id: id, promise: promise };
  }
  function call(name, args, timeoutMs) {
    return callWithId(name, args, timeoutMs).promise;
  }
  function drain() {
    var list;
    try { list = poll(TOKEN); } catch (e) { return 0; }
    if (!list || !list.length) return 0;
    var n = 0;
    for (var i = 0; i < list.length; i++) {
      var item = list[i];
      var p = pending.get(item.id);
      if (!p) continue;
      pending.delete(item.id);
      n++;
      if (item.ok) {
        p.resolve(item.value);
      } else {
        var err = new Error(item.error || 'async host call failed');
        if (item.code) err.code = item.code;
        p.reject(err);
      }
    }
    return n;
  }
  function cancel(id) {
    var p = pending.get(id);
    if (!p) return false;
    var ok = false;
    try { ok = cancelFn(TOKEN, id) === true; } catch (e) {}
    if (ok) {
      pending.delete(id);
      var err = new Error('cancelled');
      err.code = 'cancelled';
      p.reject(err);
    }
    return ok;
  }
  function pendingCount() {
    return pending.size;
  }
  function stats() {
    try { return statsFn(TOKEN); } catch (e) { return null; }
  }
  I.__kyvelix_async = {
    token: TOKEN,
    call: call,
    callWithId: callWithId,
    drain: drain,
    cancel: cancel,
    pendingCount: pendingCount,
    stats: stats
  };
})();"#;

fn shim_source(install_id: u64) -> String {
    SHIM_TEMPLATE.replace("__TOKEN__", &install_id.to_string())
}

#[inline]
fn arg_u64(args: &[Box<dyn JsValueHandle>], i: usize) -> Option<u64> {
    let v = args.get(i)?.to_json();
    if let Some(n) = v.as_u64() {
        return Some(n);
    }
    let f = v.as_f64()?;
    if f.is_finite() && f >= 0.0 && f.fract() == 0.0 {
        Some(f as u64)
    } else {
        None
    }
}

#[inline]
fn arg_str(args: &[Box<dyn JsValueHandle>], i: usize) -> Option<String> {
    let v = args.get(i)?.to_json();
    v.as_str().map(|s| s.to_owned())
}

fn register_host_fns(
    ctx: &mut dyn JsContextHandle,
    calls: AsyncHostCalls,
    install_id: u64,
) -> Result<(), String> {
    let c = calls.clone();
    ctx.register_fn(
        "__kyvelix_async_submit",
        3,
        Box::new(move |_ctx, args| {
            if arg_u64(args, 0) != Some(install_id) {
                return Err("async host bridge: stale token".to_string());
            }
            let name = arg_str(args, 1).ok_or_else(|| "async submit: name required".to_string())?;
            let timeout_ms = arg_u64(args, 2).unwrap_or(0);
            // Variadic call arguments (args[3..]) are converted directly —
            // no JSON.stringify/parse round-trip on the hot path.
            let mut call_args: Vec<Value> = Vec::with_capacity(args.len().saturating_sub(3));
            for a in args.iter().skip(3) {
                call_args.push(a.to_json());
            }
            let id = c.submit(&name, &call_args, timeout_ms)?;
            Ok(json!(id))
        }),
    )?;

    let c = calls.clone();
    ctx.register_fn(
        "__kyvelix_async_poll",
        1,
        Box::new(move |_ctx, args| {
            if arg_u64(args, 0) != Some(install_id) {
                return Ok(Value::Array(Vec::new()));
            }
            let list = c.poll_async_host_calls();
            let arr: Vec<Value> = list
                .into_iter()
                .map(|item| {
                    if item.ok {
                        json!({"id": item.id, "ok": true, "value": item.value})
                    } else {
                        json!({"id": item.id, "ok": false, "error": item.error, "code": item.code})
                    }
                })
                .collect();
            Ok(Value::Array(arr))
        }),
    )?;

    let c = calls.clone();
    ctx.register_fn(
        "__kyvelix_async_cancel",
        2,
        Box::new(move |_ctx, args| {
            if arg_u64(args, 0) != Some(install_id) {
                return Ok(json!(false));
            }
            let id = arg_u64(args, 1).unwrap_or(0);
            Ok(json!(c.cancel(id)))
        }),
    )?;

    let c = calls.clone();
    ctx.register_fn(
        "__kyvelix_async_pending",
        1,
        Box::new(move |_ctx, args| {
            if arg_u64(args, 0) != Some(install_id) {
                return Ok(json!(0));
            }
            Ok(json!(c.pending_count()))
        }),
    )?;

    let c = calls;
    ctx.register_fn(
        "__kyvelix_async_stats",
        1,
        Box::new(move |_ctx, args| {
            if arg_u64(args, 0) != Some(install_id) {
                return Ok(Value::Null);
            }
            let s = c.stats();
            Ok(json!({
                "submitted": s.submitted,
                "completed": s.completed,
                "failed": s.failed,
                "cancelled": s.cancelled,
                "timedOut": s.timed_out,
                "pending": s.pending,
                "queued": s.queued,
                "maxPending": s.max_pending
            }))
        }),
    )?;
    Ok(())
}

/// Install the async host-call bridge on `ctx`.
///
/// Registers the five `__kyvelix_async_*` host functions, evaluates the JS
/// promise shim (which deletes the raw host-fn globals and publishes
/// `globalThis[Symbol.for('kyvelix.internal')].__kyvelix_async`), and hooks
/// the context into the backend's `run_jobs` pump. Additive: sync host
/// functions and the existing prelude are untouched.
///
/// Supported backends: QuickJS and JavaScriptCore (the two engines behind the
/// seam). Returns `Err` on other backends without touching the context.
pub fn install_async_host_bridge(
    ctx: &mut dyn JsContextHandle,
    calls: AsyncHostCalls,
) -> Result<AsyncHostInstall, String> {
    let key = context_key(ctx).ok_or_else(|| {
        "async host bridge: unsupported backend (QuickJS/JSC only)".to_string()
    })?;
    let install_id = NEXT_INSTALL_ID.fetch_add(1, Ordering::Relaxed);
    register_host_fns(ctx, calls.clone(), install_id)?;
    let source = shim_source(install_id);
    if let Err(e) = ctx.eval(&source, "kyvelix-async-host.js") {
        let _ = ctx.eval(ROLLBACK_JS, "kyvelix-async-host-rollback.js");
        return Err(format!("async host bridge install failed: {e}"));
    }
    let entry = Arc::new(BridgeEntry { calls, install_id });
    let mut map = BRIDGES.lock().unwrap_or_else(|e| e.into_inner());
    if map.insert(key, entry).is_none() {
        BRIDGE_COUNT.fetch_add(1, Ordering::Relaxed);
    }
    Ok(AsyncHostInstall {
        install_id,
        context_key: key,
    })
}

/// Remove the async bridge from `ctx` (deletes the shim + raw host fns and
/// unregisters the pump hook). Returns whether a bridge was installed.
pub fn uninstall_async_host_bridge(ctx: &mut dyn JsContextHandle) -> bool {
    let Some(key) = context_key(ctx) else {
        return false;
    };
    let removed = unregister_context(key);
    let _ = ctx.eval(ROLLBACK_JS, "kyvelix-async-host-uninstall.js");
    removed
}
