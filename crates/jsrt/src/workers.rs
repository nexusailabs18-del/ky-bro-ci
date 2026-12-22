//! Web Worker support (M10).
//!
//! Implements DedicatedWorker and SharedWorker with postMessage/onmessage via cross-thread channels.
//! Each worker gets its own QuickJS Runtime+Context on a dedicated std::thread.
//! SharedWorker: per-origin shared instance with MessagePort entanglement and connect events.
//!
//! # Worker kinds (KYVELIX-W231A)
//!
//! [`WorkerOptions::kind`] selects the global scope installed in the worker:
//!
//! * [`WorkerKind::Dedicated`] (default) — a dedicated worker scope.
//! * [`WorkerKind::Shared`] — a shared worker scope (`onconnect` + ports).
//! * [`WorkerKind::Service`] — a ServiceWorkerGlobalScope: `registration`,
//!   `clients`, `skipWaiting()`, `ExtendableEvent`/`FetchEvent`, automatic
//!   `install`/`activate` dispatch after the script evaluates, and
//!   host-driven `fetch` events via [`WorkerHandle::dispatch_fetch_event`].
//!
//! # Script policy propagation (KYVELIX-W231A)
//!
//! The worker script's response headers (`Referrer-Policy`,
//! `Content-Security-Policy`) are captured when jsrt fetches the script
//! itself, or supplied by the caller via [`WorkerOptions::script_headers`]
//! when the caller pre-fetched it (the `script_source` seam). The policy is
//! exposed to the worker as `self.__kyvelix_script_policy` and to the host
//! via [`WorkerHandle::script_policy`]. Nested `importScripts()` responses do
//! NOT change the worker's policy (per spec, the policy comes from the main
//! script's response only).
//!
//! # Worker script loading (KYVELIX-W97A, R1)
//!
//! `load_worker_script` resolves a worker script URL in three steps:
//!
//! 1. **`data:` URLs** are decoded inline (no fetch, no base needed).
//! 2. **Relative URLs** are resolved against a base URL — the parent
//!    document's URL for the main worker script ([`WorkerOptions::base_url`]),
//!    and the worker's own script URL for `importScripts` (html spec "run a
//!    worker": a worker's base URL is its script URL).
//! 3. **Absolute URLs** are fetched: `file://` from disk, `http://` through a
//!    minimal blocking HTTP/1.1 GET that mirrors cdp's `__kyvelix_fetch_sync`
//!    shim (`crates/cdp/src/dispatch.rs::blocking_http_get_meta`).
//!
//! jsrt deliberately does **not** link the `net` stack (net sits ABOVE the
//! engine and owns TLS/JA3 molding), so `https://` worker scripts cannot be
//! fetched from inside the engine. The seam-clean path for those hosts is
//! [`WorkerOptions::script_source`]: the caller (which owns the real net
//! stack) fetches the script and hands jsrt the source text; `script_url` is
//! then used only as the worker's location/name. Both seams are covered by
//! regression tests below.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread;
use std::time::Duration;

use crossbeam::channel;
use serde_json::Value as Json;

use crate::function::json_to_js;
use crate::runtime::{Runtime, RuntimeOptions};

/// Which kind of worker global scope to install.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WorkerKind {
    /// DedicatedWorkerGlobalScope (default).
    #[default]
    Dedicated,
    /// SharedWorkerGlobalScope (`onconnect` + MessagePorts).
    Shared,
    /// ServiceWorkerGlobalScope (registration/clients/skipWaiting/
    /// ExtendableEvent/FetchEvent + automatic install/activate dispatch).
    Service,
}

/// Policy captured from the worker script's response headers.
///
/// The worker script's response is the ONLY response whose policy applies to
/// the worker (spec: the worker's referrer policy / CSP come from the script
/// response, not from any importScripts() response). jsrt captures the
/// headers when it fetches the script itself, or accepts them from the
/// caller via [`WorkerOptions::script_headers`] when the caller pre-fetched
/// the script (the `script_source` seam).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WorkerScriptPolicy {
    /// `Referrer-Policy` response header of the worker script, if any.
    /// When multiple headers are present the last one wins.
    pub referrer_policy: Option<String>,
    /// `Content-Security-Policy` response header(s) of the worker script,
    /// in wire order (multiple policies are all enforced by the spec).
    pub content_security_policy: Vec<String>,
}

impl WorkerScriptPolicy {
    /// Extract the policy from response headers (names matched
    /// case-insensitively).
    pub fn from_headers(headers: &[(String, String)]) -> Self {
        let mut referrer_policy = None;
        let mut content_security_policy = Vec::new();
        for (name, value) in headers {
            if name.eq_ignore_ascii_case("referrer-policy") {
                referrer_policy = Some(value.trim().to_string());
            } else if name.eq_ignore_ascii_case("content-security-policy") {
                content_security_policy.push(value.trim().to_string());
            }
        }
        Self { referrer_policy, content_security_policy }
    }

    /// True when no policy headers were present.
    pub fn is_empty(&self) -> bool {
        self.referrer_policy.is_none() && self.content_security_policy.is_empty()
    }
}

/// A fetched worker script plus the response headers it came with.
#[derive(Debug)]
pub struct WorkerScript {
    /// The script source text.
    pub source: String,
    /// Response headers (names lowercased). Empty for `data:` URLs, `file://`
    /// reads and pre-fetched scripts whose headers the caller did not supply.
    pub headers: Vec<(String, String)>,
}

/// KYVELIX-W535A: condvar-based wait used by the worker's bounded flag/drain
/// waits. Replaces the 1→8 ms backoff poll: a waiter blocks until notified or
/// the deadline elapses (one timeout wakeup instead of ~1250/s).
struct WaitSignal {
    epoch: Mutex<u64>,
    cv: Condvar,
    /// KYVELIX-W554A: set when the last WorkerHandle drops (no owner left) so
    /// bounded waits abort instead of sleeping to their deadline.
    closed: AtomicBool,
}

impl WaitSignal {
    fn new() -> Self {
        Self {
            epoch: Mutex::new(0),
            cv: Condvar::new(),
            closed: AtomicBool::new(false),
        }
    }

    fn snapshot(&self) -> u64 {
        *self.epoch.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn notify(&self) {
        let mut g = self.epoch.lock().unwrap_or_else(|e| e.into_inner());
        *g = g.wrapping_add(1);
        self.cv.notify_all();
    }

    /// KYVELIX-W554A: mark the worker ownerless and wake every waiter.
    fn close(&self) {
        self.closed.store(true, Ordering::Release);
        self.notify();
    }

    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    /// Block until the epoch changes from `seen` or `deadline` elapses.
    /// Returns true if notified, false on timeout.
    fn wait_for_change(&self, seen: u64, deadline: std::time::Instant) -> bool {
        let mut g = self.epoch.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if *g != seen {
                return true;
            }
            let now = std::time::Instant::now();
            if now >= deadline {
                return false;
            }
            let (ng, res) = self
                .cv
                .wait_timeout(g, deadline - now)
                .unwrap_or_else(|e| e.into_inner());
            g = ng;
            if *g != seen {
                return true;
            }
            if res.timed_out() {
                return false;
            }
        }
    }
}

/// KYVELIX-W535A: combined idle-loop wake channel + condvar notify. Every
/// host->worker message and entangled-port post/close wakes both the idle
/// select and any bounded flag/drain wait.
#[derive(Clone)]
struct WorkerWake {
    tx: channel::Sender<()>,
    signal: Arc<WaitSignal>,
}

impl WorkerWake {
    fn wake(&self) {
        let _ = self.tx.try_send(());
        self.signal.notify();
    }
}

/// KYVELIX-W554A: shared by every clone of a WorkerHandle. Dropping the last
/// handle (no owner left) closes the WaitSignal and wakes the idle loop so a
/// worker blocked in a bounded wait exits promptly instead of sleeping to the
/// deadline.
struct HostLifetime {
    wake: WorkerWake,
}

impl Drop for HostLifetime {
    fn drop(&mut self) {
        self.wake.signal.close();
        let _ = self.wake.tx.try_send(());
    }
}

/// KYVELIX-W554A: clears the async host completion hook when a worker exits
/// (the AsyncHostCalls registry may outlive the worker).
struct AsyncWakeGuard {
    calls: crate::async_host::AsyncHostCalls,
}

impl Drop for AsyncWakeGuard {
    fn drop(&mut self) {
        self.calls.clear_wake_hook();
    }
}

/// Worker handle for communicating with a worker thread.
#[derive(Clone)]
pub struct WorkerHandle {
    sender: channel::Sender<WorkerMessage>,
    receiver: channel::Receiver<Json>,
    terminated: Arc<Mutex<bool>>,
    /// KYVELIX-W269A: set by the worker THREAD (its exit drop guard) once
    /// `worker_thread_main` has returned — i.e. after the port/handler reap
    /// and the Context/Runtime teardown have run. Distinct from
    /// `terminated`, which the host also sets itself in
    /// [`WorkerHandle::terminate`] (so `is_terminated` can be true while the
    /// thread is still winding down). [`WorkerHandle::wait_terminated`] waits
    /// on THIS flag: the deterministic join point for create/destroy soak
    /// loops.
    ///
    /// KYVELIX-W524A: `(exited, condvar)` — the exit guard notifies the
    /// condvar so `wait_terminated` blocks instead of polling every 1 ms.
    exited: Arc<(Mutex<bool>, Condvar)>,
    /// KYVELIX-W524A: wake signal for the worker's idle message loop
    /// (bounded(1); `try_send` coalesces). Sent after every host->worker
    /// message and by entangled MessagePorts on postMessage/close.
    /// KYVELIX-W535A: also notifies the worker's WaitSignal condvar.
    wake: WorkerWake,
    /// KYVELIX-W554A: last-handle-drop wake/close guard.
    _lifetime: Arc<HostLifetime>,
    /// KYVELIX-W97A (R3): number of MessagePorts the worker thread currently
    /// holds (SharedWorker connections). Incremented on `connect`, decremented
    /// when a port is pruned (either end closed) or the worker exits — the
    /// observable for port-lifecycle regression tests.
    live_ports: Arc<AtomicUsize>,
    /// KYVELIX-W231A: policy captured from the worker script's response
    /// headers (empty when the script carried none).
    script_policy: WorkerScriptPolicy,
}

impl WorkerHandle {
    /// KYVELIX-W524A: wake the worker's idle loop (coalesced, non-blocking).
    fn wake(&self) {
        self.wake.wake();
    }

    /// Send a message to the worker (postMessage from host).
    pub fn post(&self, value: Json) {
        let _ = self.sender.send(WorkerMessage::PostMessage(value));
        self.wake();
    }

    /// Send a connect event to the worker (for SharedWorker).
    pub fn connect(&self, port: MessagePort) {
        let _ = self.sender.send(WorkerMessage::Connect(port));
        self.wake();
    }

    /// Poll for a message from the worker (onmessage to host).
    /// Returns None if no message available or worker terminated.
    pub fn poll(&self) -> Option<Json> {
        self.receiver.try_recv().ok()
    }

    /// Blocking wait for a message from the worker.
    pub fn wait(&self, timeout: Option<Duration>) -> Option<Json> {
        match timeout {
            Some(t) => self.receiver.recv_timeout(t).ok(),
            None => self.receiver.recv().ok(),
        }
    }

    /// Terminate the worker.
    pub fn terminate(&self) {
        *self.terminated.lock().unwrap() = true;
        let _ = self.sender.send(WorkerMessage::Terminate);
        self.wake();
    }

    /// Check if worker is terminated.
    ///
    /// KYVELIX-W97A (R2): the flag is shared with the worker thread, which
    /// flips it on EVERY exit path (script error, prelude/host-fn failure,
    /// `Terminate`, channel disconnect, JS `close()`) via a drop guard, so
    /// this reports the real lifecycle — not just host-initiated termination.
    pub fn is_terminated(&self) -> bool {
        *self.terminated.lock().unwrap()
    }

    /// KYVELIX-W269A: block until the worker thread has finished its exit
    /// path (or `timeout` elapses) — the deterministic join point for soak
    /// harnesses that create/destroy workers in a loop.
    ///
    /// Waits on the THREAD's own exit flag (not `terminated`, which the host
    /// sets itself in [`WorkerHandle::terminate`]), so `true` means the
    /// port/handler reap and the Context/Runtime teardown have already run
    /// and the OS thread is moments from being reaped. `false` means the
    /// worker is still running (e.g. stuck in a long script) — the caller
    /// decides whether to keep waiting.
    pub fn wait_terminated(&self, timeout: Duration) -> bool {
        // KYVELIX-W524A: condvar wait (no 1 ms poll loop); the exit guard
        // sets the flag and notifies all waiters.
        let deadline = std::time::Instant::now() + timeout;
        let (lock, cv) = &*self.exited;
        let mut guard = lock.lock().unwrap();
        loop {
            if *guard {
                return true;
            }
            let now = std::time::Instant::now();
            if now >= deadline {
                return false;
            }
            let (g, _) = cv.wait_timeout(guard, deadline - now).unwrap();
            guard = g;
        }
    }

    /// Number of MessagePorts the worker thread currently holds.
    /// See [`WorkerHandle::live_ports`] field docs.
    pub fn live_port_count(&self) -> usize {
        self.live_ports.load(Ordering::Relaxed)
    }

    /// Policy captured from the worker script's response headers
    /// (`Referrer-Policy` / `Content-Security-Policy`). Empty when the
    /// script carried none (e.g. `data:` URLs, `file://` reads, or a
    /// pre-fetched script whose headers the caller did not supply).
    pub fn script_policy(&self) -> &WorkerScriptPolicy {
        &self.script_policy
    }

    /// KYVELIX-W231A: dispatch a `fetch` event into a ServiceWorker global
    /// scope and wait for the outcome.
    ///
    /// `request` is a plain JSON object (`{url, method, headers, body?}`);
    /// it is exposed to the worker as `event.request`. Returns the outcome:
    ///
    /// * `{ "responded": true, "status": u16, "statusText": string,
    ///      "headers": {..}, "body": string }` — a listener called
    ///      `respondWith()` and the promise settled;
    /// * `{ "responded": true, "error": string }` — `respondWith()` was
    ///   called but the promise rejected (or did not settle in time);
    /// * `{ "responded": false }` — no listener called `respondWith()`
    ///   (the fetch should fall through to the network).
    ///
    /// Returns `None` when the worker is gone or the timeout elapses.
    /// Only meaningful for [`WorkerKind::Service`] workers.
    pub fn dispatch_fetch_event(&self, request: Json, timeout: Duration) -> Option<Json> {
        let (tx, rx) = channel::bounded(1);
        self.sender.send(WorkerMessage::FetchEvent { request, respond: tx }).ok()?;
        self.wake();
        rx.recv_timeout(timeout).ok()
    }
}

/// Messages sent to the worker thread.
enum WorkerMessage {
    PostMessage(Json),
    /// Connect event for SharedWorker - carries a new MessagePort for the worker
    Connect(MessagePort),
    /// KYVELIX-W231A: a `fetch` event for a ServiceWorker global scope.
    /// The worker runs the event's listeners and answers on `respond`.
    FetchEvent {
        request: Json,
        respond: channel::Sender<Json>,
    },
    Terminate,
}

/// JS-side worker global scope prelude (for both DedicatedWorker and SharedWorker).
pub const WORKER_PRELUDE: &str = r#"
// Worker global scope
const self = globalThis;

// Console implementation for workers
self.console = {
    log: function(...args) {
        __kyvelix_worker_console_log(args);
    },
    error: function(...args) {
        __kyvelix_worker_console_error(args);
    },
    warn: function(...args) {
        __kyvelix_worker_console_warn(args);
    },
    info: function(...args) {
        __kyvelix_worker_console_info(args);
    },
    debug: function(...args) {
        __kyvelix_worker_console_debug(args);
    },
};

// Event listener registry (shared by every worker kind). Multiple listeners
// per type, `once` support, on<type> handlers and dispatchEvent() all funnel
// through one list, so addEventListener and `self.onmessage = fn` compose
// instead of clobbering each other (the pre-W231A prelude kept a single slot
// per type: the last addEventListener won and removeEventListener only
// worked for that one listener).
self.__kyvelix_listeners = Object.create(null);
self.__kyvelix_report_error = function(e) {
    try {
        var msg = (e && (e.stack || e.message)) ? (e.stack || e.message) : String(e);
        __kyvelix_worker_console_error(['Uncaught ' + msg]);
    } catch (_) {}
};
self.addEventListener = function(type, listener, options) {
    if (typeof listener !== 'function') return;
    var list = self.__kyvelix_listeners[type] || (self.__kyvelix_listeners[type] = []);
    for (var i = 0; i < list.length; i++) {
        if (list[i].listener === listener) return;
    }
    list.push({ listener: listener, once: !!(options && options.once) });
};
self.removeEventListener = function(type, listener) {
    var list = self.__kyvelix_listeners[type];
    if (!list) return;
    self.__kyvelix_listeners[type] = list.filter(function(e) { return e.listener !== listener; });
};
self.dispatchEvent = function(event) {
    if (!event || !event.type) return false;
    var type = event.type;
    var onHandler = self['on' + type];
    if (typeof onHandler === 'function') {
        try { onHandler.call(self, event); } catch (e) { self.__kyvelix_report_error(e); }
    }
    var list = (self.__kyvelix_listeners[type] || []).slice();
    for (var i = 0; i < list.length; i++) {
        try { list[i].listener.call(self, event); } catch (e) { self.__kyvelix_report_error(e); }
    }
    var onceFired = list.filter(function(e) { return e.once; });
    if (onceFired.length) {
        self.__kyvelix_listeners[type] = (self.__kyvelix_listeners[type] || []).filter(function(e) {
            return onceFired.indexOf(e) === -1;
        });
    }
    return true;
};
// Host entry point: build an event of the right class and dispatch it.
self.__kyvelix_dispatch_event = function(type, eventInit) {
    var event;
    if (type === 'fetch' && typeof self.FetchEvent === 'function') {
        event = new self.FetchEvent(type, eventInit || {});
    } else if ((type === 'install' || type === 'activate') && typeof self.ExtendableEvent === 'function') {
        event = new self.ExtendableEvent(type, eventInit || {});
    } else {
        event = new self.MessageEvent(type, eventInit || {});
    }
    return self.dispatchEvent(event);
};

// postMessage implementation (for DedicatedWorker)
self.postMessage = function(message, transfer) {
    // transfer is ignored for now (no Transferable support yet)
    return __kyvelix_worker_post_message(message);
};

// onmessage handler (for DedicatedWorker)
self.onmessage = null;
self.onmessageerror = null;

// onconnect handler (for SharedWorker)
self.onconnect = null;

// MessageEvent constructor
self.MessageEvent = function(type, init) {
    init = init || {};
    this.type = type;
    this.data = ('data' in init) ? init.data : null;
    this.origin = init.origin || '';
    this.lastEventId = init.lastEventId || '';
    this.source = init.source || null;
    this.ports = init.ports || [];
    this.bubbles = false;
    this.cancelable = false;
    this.defaultPrevented = false;
    this.timeStamp = Date.now();
};

// MessagePort constructor (for SharedWorker)
self.MessagePort = function() {
    // MessagePorts are created by the host and passed via connect events
    // This is a placeholder - actual ports come from __kyvelix_shared_worker_get_port
    throw new TypeError("Illegal constructor");
};

// Helper to create a MessagePort wrapper from a port ID.
// All listeners (addEventListener + the onmessage setter) fan out through ONE
// trampoline registered with the host, so multiple listeners per port work
// and the host keeps a single raw JSValue per port.
self.__kyvelix_create_message_port = function(portId) {
    var listeners = [];
    var port = {
        postMessage: function(message, transfer) {
            return __kyvelix_message_port_post_message(portId, message);
        },
        start: function() {
            return __kyvelix_message_port_start(portId);
        },
        close: function() {
            return __kyvelix_message_port_close(portId);
        },
        addEventListener: function(type, listener, options) {
            if (type !== 'message' || typeof listener !== 'function') return;
            if (listeners.indexOf(listener) === -1) listeners.push(listener);
            sync();
        },
        removeEventListener: function(type, listener) {
            if (type !== 'message') return;
            var i = listeners.indexOf(listener);
            if (i !== -1) listeners.splice(i, 1);
            sync();
        },
        onmessageerror: null,
    };
    var trampoline = function(event) {
        var list = listeners.slice();
        for (var i = 0; i < list.length; i++) {
            try { list[i].call(port, event); } catch (e) { self.__kyvelix_report_error(e); }
        }
    };
    var sync = function() {
        __kyvelix_message_port_set_onmessage(portId, listeners.length ? trampoline : null);
    };
    // onmessage is an accessor so `port.onmessage = fn` composes with
    // addEventListener instead of replacing the trampoline registration.
    Object.defineProperty(port, 'onmessage', {
        get: function() { return port._onmessage || null; },
        set: function(listener) {
            if (port._onmessage) {
                var i = listeners.indexOf(port._onmessage);
                if (i !== -1) listeners.splice(i, 1);
            }
            port._onmessage = (typeof listener === 'function') ? listener : null;
            if (port._onmessage) listeners.push(port._onmessage);
            sync();
        },
        configurable: true,
        enumerable: true,
    });
    return port;
};

// close() - terminate worker (DedicatedWorker)
self.close = function() {
    __kyvelix_worker_close();
};

// importScripts - synchronous script loading
self.importScripts = function(...urls) {
    return __kyvelix_worker_import_scripts(urls);
};

// SharedWorker-specific: get the next connected port (called by host on connect)
self.__kyvelix_shared_worker_get_port = function() {
    const portInfo = __kyvelix_shared_worker_get_port_raw();
    if (portInfo && portInfo.__kyvelix_port_id) {
        return self.__kyvelix_create_message_port(portInfo.__kyvelix_port_id);
    }
    return null;
};
"#;

/// ServiceWorkerGlobalScope additions (KYVELIX-W231A). Installed on top of
/// [`WORKER_PRELUDE`] when [`WorkerOptions::kind`] is [`WorkerKind::Service`].
///
/// Provides the surface a service worker script actually touches:
/// `registration` (scope/update/unregister), `clients` (matchAll/get/claim/
/// openWindow), `skipWaiting()`, `ExtendableEvent` (with `waitUntil`),
/// `FetchEvent` (with `respondWith`), and minimal `Headers`/`Response`
/// classes so `respondWith(new Response(...))` round-trips through
/// [`WorkerHandle::dispatch_fetch_event`].
///
/// Scope notes (honest limits, not spec-complete):
/// * `clients.openWindow` rejects — there is no windowing system here.
/// * `clients.matchAll()` resolves to `[]` — no client registry exists yet.
/// * `registration.active/waiting/installing` are always `null`.
/// * `fetch` events are NOT auto-fired from the network stack; the host
///   dispatches them explicitly via `WorkerHandle::dispatch_fetch_event`.
/// * `Response` bodies are strings (no streams/Blob yet).
pub const SERVICE_WORKER_PRELUDE: &str = r#"
// ---- ServiceWorkerGlobalScope (jsrt) ----
// self.__kyvelix_sw_scope is injected by the host before this prelude runs
// (the directory of the worker script URL, per the spec's default scope).
self.registration = {
    scope: self.__kyvelix_sw_scope || '/',
    installing: null,
    waiting: null,
    active: null,
    update: function() { return Promise.resolve(); },
    unregister: function() { return Promise.resolve(true); },
};
self.skipWaiting = function() { return Promise.resolve(); };
self.clients = {
    matchAll: function() { return Promise.resolve([]); },
    get: function(id) { return Promise.resolve(undefined); },
    claim: function() { return Promise.resolve(); },
    openWindow: function(url) {
        return Promise.reject(new TypeError('clients.openWindow() is not supported in this engine'));
    },
};

function ExtendableEvent(type, eventInitDict) {
    this.type = type;
    this.bubbles = false;
    this.cancelable = false;
    this.defaultPrevented = false;
    this.timeStamp = Date.now();
    this._waitUntil = [];
}
ExtendableEvent.prototype.waitUntil = function(p) {
    var tracked = Promise.resolve(p);
    this._waitUntil.push(tracked);
    self.__kyvelix_wait_until_pending = (self.__kyvelix_wait_until_pending || 0) + 1;
    var done = function() { self.__kyvelix_wait_until_pending = (self.__kyvelix_wait_until_pending || 1) - 1; };
    tracked.then(done, done);
};
ExtendableEvent.prototype.preventDefault = function() {};
ExtendableEvent.prototype.stopPropagation = function() {};
ExtendableEvent.prototype.stopImmediatePropagation = function() {};
self.ExtendableEvent = ExtendableEvent;

function FetchEvent(type, eventInitDict) {
    ExtendableEvent.call(this, type, eventInitDict);
    eventInitDict = eventInitDict || {};
    this.request = eventInitDict.request || null;
    this.clientId = eventInitDict.clientId || '';
    this.resultingClientId = eventInitDict.resultingClientId || '';
    this._respondWith = null;
    this.handled = Promise.resolve();
}
FetchEvent.prototype = Object.create(ExtendableEvent.prototype);
FetchEvent.prototype.constructor = FetchEvent;
FetchEvent.prototype.respondWith = function(responsePromise) {
    if (this._respondWith) {
        throw new TypeError("Failed to execute 'respondWith' on 'FetchEvent': respondWith() has already been called.");
    }
    self.__kyvelix_fetch_responded = true;
    var tracked = Promise.resolve(responsePromise).then(function(resp) {
        self.__kyvelix_fetch_response = resp;
        self.__kyvelix_fetch_settled = true;
        return resp;
    }, function(err) {
        self.__kyvelix_fetch_error = String((err && err.message) || err);
        self.__kyvelix_fetch_settled = true;
        throw err;
    });
    this._respondWith = tracked;
    this.handled = tracked.then(function() {}, function() {});
};
self.FetchEvent = FetchEvent;

// Minimal Headers (enough for respondWith round-trips).
self.Headers = function(init) {
    this._map = Object.create(null);
    if (init) {
        if (Array.isArray(init)) {
            for (var i = 0; i < init.length; i++) this.append(init[i][0], init[i][1]);
        } else if (typeof init.forEach === 'function') {
            var selfH = this;
            init.forEach(function(v, k) { selfH.append(k, v); });
        } else if (typeof init === 'object') {
            for (var k in init) this.append(k, init[k]);
        }
    }
};
self.Headers.prototype.append = function(name, value) {
    var key = String(name).toLowerCase();
    this._map[key] = Object.prototype.hasOwnProperty.call(this._map, key)
        ? this._map[key] + ', ' + String(value)
        : String(value);
};
self.Headers.prototype.set = function(name, value) { this._map[String(name).toLowerCase()] = String(value); };
self.Headers.prototype.get = function(name) {
    var v = this._map[String(name).toLowerCase()];
    return v === undefined ? null : v;
};
self.Headers.prototype.has = function(name) {
    return Object.prototype.hasOwnProperty.call(this._map, String(name).toLowerCase());
};
self.Headers.prototype.delete = function(name) { delete this._map[String(name).toLowerCase()]; };
self.Headers.prototype.forEach = function(cb, thisArg) {
    for (var k in this._map) {
        if (Object.prototype.hasOwnProperty.call(this._map, k)) cb.call(thisArg, this._map[k], k, this);
    }
};

// Minimal Response (string bodies only — enough for SW respondWith round-trips).
self.Response = function(body, init) {
    init = init || {};
    this.body = body == null ? '' : (typeof body === 'string' ? body : String(body));
    this.status = init.status == null ? 200 : (init.status | 0);
    this.statusText = init.statusText || '';
    this.ok = this.status >= 200 && this.status < 300;
    this.headers = new self.Headers(init.headers);
    this.type = 'basic';
    this.url = '';
    this.redirected = false;
    this.bodyUsed = false;
};
self.Response.prototype.text = function() { this.bodyUsed = true; return Promise.resolve(this.body); };
self.Response.prototype.json = function() { this.bodyUsed = true; return Promise.resolve(JSON.parse(this.body)); };
self.Response.prototype.clone = function() {
    return new self.Response(this.body, { status: this.status, statusText: this.statusText, headers: this.headers });
};

// Fetch-event bookkeeping (reset by the host before each dispatch).
self.__kyvelix_fetch_responded = false;
self.__kyvelix_fetch_settled = false;
self.__kyvelix_fetch_response = undefined;
self.__kyvelix_fetch_error = undefined;
self.__kyvelix_wait_until_pending = 0;
"#;

/// Spawn a new dedicated worker.
///
/// Returns a `WorkerHandle` for communication and the worker's `Runtime` (for advanced use).
///
/// The script is loaded by [`load_worker_script`] unless
/// [`WorkerOptions::script_source`] carries a caller-pre-fetched source (the
/// seam for hosts whose TLS/JA3-molded net stack lives above jsrt).
pub fn spawn_worker(
    script_url: &str,
    options: Option<WorkerOptions>,
) -> Result<(WorkerHandle, Runtime), String> {
    let opts = options.unwrap_or_default();
    let (host_tx, worker_rx) = channel::unbounded::<WorkerMessage>();
    let (worker_tx, host_rx) = channel::unbounded::<Json>();
    // KYVELIX-W524A: coalesced wake channel for the worker's idle loop.
    // KYVELIX-W535A: paired with a WaitSignal condvar for bounded waits.
    let (wake_tx, wake_rx) = channel::bounded::<()>(1);
    let wait_signal = Arc::new(WaitSignal::new());
    let wake = WorkerWake {
        tx: wake_tx,
        signal: wait_signal,
    };
    let wake_thread = wake.clone();
    let lifetime = Arc::new(HostLifetime { wake: wake.clone() });
    let terminated = Arc::new(Mutex::new(false));
    let terminated_clone = terminated.clone();
    // KYVELIX-W269A: the thread's own "I have exited" flag (set by the exit
    // drop guard inside `worker_thread_main`, after the reap + teardown).
    // KYVELIX-W524A: paired with a condvar so wait_terminated blocks.
    let exited = Arc::new((Mutex::new(false), Condvar::new()));
    let exited_thread = exited.clone();
    let live_ports = Arc::new(AtomicUsize::new(0));
    let live_ports_thread = live_ports.clone();

    // KYVELIX-W97A (R1): the caller may hand us the already-fetched source
    // (https / fingerprint-molded hosts); otherwise resolve + fetch here.
    // KYVELIX-W231A: the script's response headers (Referrer-Policy / CSP)
    // are captured alongside the source so the worker's policy matches the
    // script response — the spec's rule for both dedicated and service
    // workers.
    let (script_source, script_headers) = match opts.script_source.as_deref() {
        Some(src) => (
            src.to_string(),
            opts.script_headers.clone().unwrap_or_default(),
        ),
        None => {
            let loaded = load_worker_script(script_url, opts.base_url.as_deref())?;
            (loaded.source, loaded.headers)
        }
    };
    let script_policy = WorkerScriptPolicy::from_headers(&script_headers);
    let script_url_owned = script_url.to_string();
    let script_policy_thread = script_policy.clone();

    let _thread_handle = thread::Builder::new()
        .name(format!("kyvelix-worker-{}", script_url))
        .spawn(move || {
            worker_thread_main(
                script_source,
                script_url_owned,
                worker_rx,
                worker_tx,
                wake_rx,
                wake_thread,
                terminated_clone,
                exited_thread,
                opts,
                live_ports_thread,
                script_policy_thread,
            )
        })
        .map_err(|e| format!("failed to spawn worker thread: {}", e))?;

    let handle = WorkerHandle {
        sender: host_tx,
        receiver: host_rx,
        terminated,
        exited,
        wake,
        _lifetime: lifetime,
        live_ports,
        script_policy,
    };

    // Create a runtime for the host to use if needed (e.g., for shared workers)
    let runtime = Runtime::new().map_err(|e| e.to_string())?;

    Ok((handle, runtime))
}

/// Worker options.
#[derive(Clone, Default)]
pub struct WorkerOptions {
    pub name: Option<String>,
    pub memory_limit: Option<usize>,
    pub stack_size: Option<usize>,
    pub type_: WorkerType,
    pub credentials: WorkerCredentials,
    /// KYVELIX-W97A (R1): base URL used to resolve a RELATIVE worker script
    /// URL — normally the parent document's URL (html spec "run a worker":
    /// the script URL is resolved against the incumbent settings object).
    /// `None` keeps the legacy behaviour (a bare path is read from the
    /// process CWD).
    pub base_url: Option<String>,
    /// KYVELIX-W97A (R1): pre-fetched script source. When `Some`, no fetch
    /// happens at all — `script_url` is used only as the worker's
    /// location/name. This is the seam-clean path for hosts whose net stack
    /// (TLS, JA3/JA4 molding, CSP, service-worker interception) lives above
    /// jsrt: they fetch the script through that stack and hand the engine the
    /// text. Required for `https://` scripts, which jsrt cannot fetch itself.
    pub script_source: Option<String>,
    /// KYVELIX-W231A: response headers of the pre-fetched script (names are
    /// matched case-insensitively). Used with `script_source` to propagate
    /// the script's `Referrer-Policy` / `Content-Security-Policy` into the
    /// worker (see [`WorkerHandle::script_policy`]). Ignored when jsrt
    /// fetches the script itself (headers are captured then).
    pub script_headers: Option<Vec<(String, String)>>,
    /// KYVELIX-W231A: which global scope to install. Defaults to
    /// [`WorkerKind::Dedicated`].
    pub kind: WorkerKind,
    /// KYVELIX-W554A: optional async host-call registry installed into the
    /// worker context. Its completion wake hook is wired to the worker's
    /// WaitSignal so completions queued from any thread wake bounded waits.
    pub async_host_calls: Option<crate::async_host::AsyncHostCalls>,
}

impl std::fmt::Debug for WorkerOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorkerOptions")
            .field("name", &self.name)
            .field("memory_limit", &self.memory_limit)
            .field("stack_size", &self.stack_size)
            .field("type_", &self.type_)
            .field("credentials", &self.credentials)
            .field("base_url", &self.base_url)
            .field("script_source", &self.script_source)
            .field("script_headers", &self.script_headers)
            .field("kind", &self.kind)
            .field("async_host_calls", &self.async_host_calls.is_some())
            .finish()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WorkerType {
    #[default]
    Classic,
    Module,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WorkerCredentials {
    #[default]
    SameOrigin,
    Include,
    Omit,
}

/// KYVELIX-W269A: a `Send`/`Sync` wrapper for a worker-thread-only value
/// (the raw `JSValue`s in the port-handler map). The wrapped value is only
/// ever touched on the worker thread that created it.
struct SendWrapper<T>(T);
unsafe impl<T> Send for SendWrapper<T> {}
unsafe impl<T> Sync for SendWrapper<T> {}

/// KYVELIX-W269A: reap everything the worker thread owns that must not
/// outlive the message loop: port registry entries, port-handler JSValues
/// (each owns one `JS_DupValue`'d reference), and the live-port counter.
/// Runs on every exit path once the port host functions exist. `ctx` must
/// still be alive — it is: the reaper runs before the context drops.
fn reap_worker_ports(
    ctx: &mut crate::context::Context,
    worker_ports: &mut Vec<(u32, MessagePort)>,
    handlers: &Mutex<HashMap<u32, SendWrapper<crate::ffi::JSValue>>>,
    live_ports: &AtomicUsize,
) {
    for (port_id, _) in worker_ports.drain(..) {
        take_message_port(port_id);
    }
    // Free EVERY remaining handler — not just the ones whose port is still
    // in `worker_ports`: a handler is registered for ANY port id the
    // worker obtained (including worker-side ports that never entered
    // `worker_ports`). An unfreed entry is a refcount leak that survives
    // `JS_FreeContext`'s accounting and trips `JS_FreeRuntime`'s
    // `assert(list_empty(&rt->gc_obj_list))` on this worker's own runtime.
    let mut guard = handlers.lock().unwrap_or_else(|e| e.into_inner());
    for (_port_id, handler) in guard.drain() {
        // SAFETY: `ctx` is live and each entry owns exactly one reference
        // taken by `JS_DupValue` in `__kyvelix_message_port_set_onmessage`.
        unsafe { crate::ffi::JS_FreeValue(ctx.raw(), handler.0) };
    }
    live_ports.store(0, Ordering::Relaxed);
}

/// KYVELIX-W554A: mutable worker-loop state shared by the idle loop and the
/// bounded waits. During `wait_for_flag` / `drain_wait_until` a waiter pumps
/// pending host messages and port messages (deferring nested FetchEvents so
/// the outer fetch bookkeeping is not clobbered) and checks terminate /
/// ownerless-close aborts after every wake.
struct WorkerWaitState<'a> {
    rx: &'a channel::Receiver<WorkerMessage>,
    worker_ports: &'a mut Vec<(u32, MessagePort)>,
    port_handlers: &'a Mutex<HashMap<u32, SendWrapper<crate::ffi::JSValue>>>,
    live_ports: &'a AtomicUsize,
    next_port: &'a Mutex<Option<u32>>,
    terminated: &'a Mutex<bool>,
    wake: &'a WorkerWake,
    async_host: Option<&'a crate::async_host::AsyncHostCalls>,
    deferred: VecDeque<WorkerMessage>,
}

/// KYVELIX-W524A: handle one host->worker message. Returns `true` when the
/// worker should leave its message loop (`Terminate`).
fn handle_worker_message(
    msg: WorkerMessage,
    ctx: &mut crate::context::Context,
    st: &mut WorkerWaitState,
) -> bool {
    match msg {
        WorkerMessage::PostMessage(data) => {
            // Dispatch to the worker's message listeners (DedicatedWorker)
            let event = serde_json::json!({
                "type": "message",
                "data": data,
                "origin": "",
                "lastEventId": "",
                "source": null,
                "ports": []
            });
            dispatch_worker_event(ctx, "message", &event);
            false
        }
        WorkerMessage::Connect(port) => {
            // KYVELIX-W524A: attach the worker wake channel to the entangled
            // pair before registering it, so client-side postMessage/close
            // wakes the idle loop.
            port.set_waker(st.wake.clone());
            // Register the port and add to worker_ports for polling
            let port_id = register_message_port(port);
            st.worker_ports.push((port_id, get_message_port(port_id).unwrap()));
            st.live_ports.fetch_add(1, Ordering::Relaxed);

            // Store the port_id for the worker to retrieve via __kyvelix_shared_worker_get_port
            *st.next_port.lock().unwrap() = Some(port_id);

            // Fire the connect event
            let connect_event = serde_json::json!({
                "type": "connect",
                "ports": [] // The worker will call __kyvelix_shared_worker_get_port to get the actual port
            });
            dispatch_worker_event(ctx, "connect", &connect_event);
            false
        }
        WorkerMessage::FetchEvent { request, respond } => {
            let result = handle_fetch_event(ctx, &request, st);
            let _ = respond.send(result);
            false
        }
        WorkerMessage::Terminate => {
            *st.terminated.lock().unwrap_or_else(|e| e.into_inner()) = true;
            true
        }
    }
}

/// Poll worker ports for messages (SharedWorker) and reap closed ports.
/// Extracted from the idle loop so bounded waits can deliver port tasks.
fn service_worker_ports(
    ctx: &mut crate::context::Context,
    worker_ports: &mut Vec<(u32, MessagePort)>,
    port_handlers: &Mutex<HashMap<u32, SendWrapper<crate::ffi::JSValue>>>,
    live_ports: &AtomicUsize,
) -> bool {
    let mut did_work = false;
    // NOTE: no logging on this path — it runs once per message on the
    // worker thread and the hot-path rule (readme.md hard constraint 5)
    // forbids allocation after warmup.
    for (port_id, port) in worker_ports.iter() {
        if let Some(msg) = port.poll() {
            did_work = true;
            // Get the JS handler for this port
            let handler_raw = {
                let handlers = port_handlers.lock().unwrap_or_else(|e| e.into_inner());
                handlers.get(port_id).map(|w| w.0)
            };
            if let Some(handler_raw) = handler_raw {
                // Create message event
                let event = serde_json::json!({
                    "type": "message",
                    "data": msg,
                    "origin": "",
                    "lastEventId": "",
                    "source": null,
                    "ports": []
                });
                let event_val = json_to_js(ctx.raw(), &event);
                let global = ctx.global();
                // KYVELIX-W140A: hold the worker runtime's affinity slot
                // across the raw handler dispatch (see the onmessage
                // dispatch above).
                let _affinity = ctx.enter_affinity_infallible();
                let _ = unsafe {
                    crate::ffi::JS_Call(ctx.raw(), handler_raw, global.raw(), 1, &event_val as *const _ as *mut _)
                };
                unsafe { crate::ffi::JS_FreeValue(ctx.raw(), event_val) };
            }
        }
    }
    // KYVELIX-W97A (R3): reap ports whose either end closed. The
    // entangled pair shares ONE `closed` flag, so a client-side
    // `port.close()` (or the worker's own `port.close()` host call, which
    // already took the registry entry) shows up here on the next sweep.
    // Without this the Vec grew one clone per connection, forever.
    if !worker_ports.is_empty() {
        let mut pruned: Vec<u32> = Vec::new();
        worker_ports.retain(|(port_id, port)| {
            if port.is_closed() {
                pruned.push(*port_id);
                false
            } else {
                true
            }
        });
        if !pruned.is_empty() {
            let mut handlers = port_handlers.lock().unwrap_or_else(|e| e.into_inner());
            for port_id in pruned {
                if let Some(h) = handlers.remove(&port_id) {
                    unsafe { crate::ffi::JS_FreeValue(ctx.raw(), h.0) };
                }
                take_message_port(port_id);
                live_ports.fetch_sub(1, Ordering::Relaxed);
            }
        }
    }
    did_work
}

/// KYVELIX-W554A: deliver pending host messages and port messages while a
/// bounded wait is blocked, dropping nested FetchEvents into `deferred`.
/// Returns `true` when the wait must abort (terminated, ownerless, closed).
fn pump_worker_tasks(
    ctx: &mut crate::context::Context,
    st: &mut WorkerWaitState,
) -> bool {
    if st.wake.signal.is_closed() {
        *st.terminated.lock().unwrap_or_else(|e| e.into_inner()) = true;
        return true;
    }
    if *st.terminated.lock().unwrap_or_else(|e| e.into_inner()) {
        return true;
    }
    loop {
        match st.rx.try_recv() {
            Ok(msg) => match msg {
                WorkerMessage::FetchEvent { .. } => st.deferred.push_back(msg),
                other => {
                    if handle_worker_message(other, ctx, st) {
                        return true;
                    }
                }
            },
            Err(channel::TryRecvError::Empty) => break,
            Err(channel::TryRecvError::Disconnected) => {
                *st.terminated.lock().unwrap_or_else(|e| e.into_inner()) = true;
                return true;
            }
        }
    }
    // Deliver port messages, then dispatch resulting microtasks via run_jobs
    // in the caller; prune closed ports.
    let _ = service_worker_ports(ctx, st.worker_ports, st.port_handlers, st.live_ports);
    if st.wake.signal.is_closed() {
        *st.terminated.lock().unwrap_or_else(|e| e.into_inner()) = true;
        return true;
    }
    *st.terminated.lock().unwrap_or_else(|e| e.into_inner())
}

/// Main worker thread function.
fn worker_thread_main(
    script_source: String,
    script_url: String,
    rx: channel::Receiver<WorkerMessage>,
    tx: channel::Sender<Json>,
    wake_rx: channel::Receiver<()>,
    wake: WorkerWake,
    terminated: Arc<Mutex<bool>>,
    exited: Arc<(Mutex<bool>, Condvar)>,
    options: WorkerOptions,
    live_ports: Arc<AtomicUsize>,
    script_policy: WorkerScriptPolicy,
) {
    // KYVELIX-W97A (R2): flip the REAL termination flag on every exit path —
    // script error, prelude failure, host-fn registration failure, Terminate,
    // channel disconnect, JS close(). SharedWorker instances read this flag
    // through their handle, so without the guard a dead worker looked alive
    // forever (registry leak + dead "recreate" branch in get_or_create).
    // KYVELIX-W269A: the same guard also sets `exited`, the THREAD-owned
    // flag `WorkerHandle::wait_terminated` waits on — it flips only once
    // this function is really returning (after the port/handler reap and the
    // Context/Runtime teardown), so a host that called `terminate()` cannot
    // observe "exited" while the thread is still winding down.
    struct TerminateOnExit {
        terminated: Arc<Mutex<bool>>,
        exited: Arc<(Mutex<bool>, Condvar)>,
    }
    impl Drop for TerminateOnExit {
        fn drop(&mut self) {
            *self.terminated.lock().unwrap() = true;
            let (lock, cv) = &*self.exited;
            *lock.lock().unwrap() = true;
            cv.notify_all();
        }
    }
    let _terminate_guard = TerminateOnExit {
        terminated: terminated.clone(),
        exited: exited.clone(),
    };

    // Create worker runtime
    let rt_opts = RuntimeOptions {
        memory_limit: options.memory_limit.unwrap_or(64 * 1024 * 1024), // 64MB default for workers
        max_stack_size: options.stack_size.unwrap_or(512 * 1024), // 512KB stack
        can_block: false,
    };
    let runtime = match Runtime::with_options(rt_opts) {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("Worker runtime creation failed: {}", e);
            return;
        }
    };
    // KYVELIX-W83A: worker realms behave like page realms — property-level
    // Error.stack source locs (Chrome/V8 parity).
    runtime.set_prop_source_loc(true);

    let mut ctx = match runtime.new_context() {
        Ok(ctx) => ctx,
        Err(e) => {
            eprintln!("Worker context creation failed: {}", e);
            return;
        }
    };

    // Storage for the next port to be delivered via __kyvelix_shared_worker_get_port
    let next_port: Arc<Mutex<Option<u32>>> = Arc::new(Mutex::new(None));
    // List of worker ports (port_id, port) for polling
    let mut worker_ports: Vec<(u32, MessagePort)> = Vec::new();
    // Local registry for MessagePort onmessage handlers (raw JSValues)
    // We use a SendWrapper because JSValue contains a raw pointer but is only accessed from the worker thread.
    let port_handlers: Arc<Mutex<HashMap<u32, SendWrapper<crate::ffi::JSValue>>>> = Arc::new(Mutex::new(HashMap::new()));

    // Install worker prelude
    if let Err(e) = ctx.eval(WORKER_PRELUDE, "worker_prelude.js").result {
        eprintln!("Worker prelude failed: {}", e);
        return;
    }

    // KYVELIX-W231A: expose the worker's location, name, script policy and
    // (for service workers) registration scope before any script runs.
    // `location` is the worker's script URL (html spec: a worker's location
    // is its script URL); `__kyvelix_script_policy` carries the Referrer-Policy
    // / CSP captured from the script response.
    {
        let location_json = worker_location_json(&script_url);
        let name_json = serde_json::to_string(&options.name.clone().unwrap_or_default())
            .unwrap_or_else(|_| "\"\"".to_string());
        let policy_json = serde_json::json!({
            "referrerPolicy": script_policy.referrer_policy,
            "contentSecurityPolicy": script_policy.content_security_policy,
        });
        let scope_json = serde_json::to_string(&worker_scope_url(&script_url))
            .unwrap_or_else(|_| "\"/\"".to_string());
        let snippet = format!(
            "self.location = {loc};\n\
             self.location.toString = function() {{ return this.href; }};\n\
             self.name = {name};\n\
             self.__kyvelix_script_policy = {policy};\n\
             self.__kyvelix_sw_scope = {scope};",
            loc = location_json,
            name = name_json,
            policy = policy_json,
            scope = scope_json,
        );
        if let Err(e) = ctx.eval(&snippet, "worker_globals.js").result {
            eprintln!("Worker globals injection failed: {}", e);
            return;
        }
    }

    // KYVELIX-W231A: ServiceWorkerGlobalScope on top of the base prelude.
    if matches!(options.kind, WorkerKind::Service) {
        if let Err(e) = ctx.eval(SERVICE_WORKER_PRELUDE, "service_worker_prelude.js").result {
            eprintln!("Service worker prelude failed: {}", e);
            return;
        }
    }

    // KYVELIX-W554A: optional async host bridge; its completion wake hook
    // notifies this worker's WaitSignal so completions queued from any thread
    // wake bounded waits (and timed calls wake at their deadline).
    let _async_wake_guard = if let Some(calls) = options.async_host_calls.as_ref() {
        let signal = wake.signal.clone();
        calls.set_wake_hook(move || signal.notify());
        let install = {
            let ctx_dyn: &mut dyn crate::engine::JsContextHandle = &mut ctx;
            crate::async_host::install_async_host_bridge(ctx_dyn, calls.clone())
        };
        if let Err(e) = install {
            eprintln!("Worker async host bridge failed: {}", e);
            return;
        }
        Some(AsyncWakeGuard { calls: calls.clone() })
    } else {
        None
    };

    // Register host functions
    let tx_clone = tx.clone();
    if let Err(e) = ctx.register_fn("__kyvelix_worker_post_message", 1, move |_ctx, args| {
        if args.is_empty() {
            return Err("postMessage requires a message".into());
        }
        let msg = args[0].to_json();
        let _ = tx_clone.send(msg);
        Ok(serde_json::json!(null))
    }) {
        eprintln!("Failed to register postMessage: {}", e);
        return;
    }

    let tx_clone = tx.clone();
    let terminated_close = terminated.clone();
    let close_signal = wake.signal.clone();
    if let Err(e) = ctx.register_fn("__kyvelix_worker_close", 0, move |_ctx, _args| {
        // KYVELIX-W97A (R2): close() terminates the worker (html spec
        // "close()" on DedicatedWorkerGlobalScope) — flip the shared flag so
        // the message loop exits and the drop guard reaps the instance.
        *terminated_close.lock().unwrap() = true;
        // KYVELIX-W554A: wake a bounded wait (e.g. a fetch event wait) so it
        // observes the termination promptly.
        close_signal.notify();
        let _ = tx_clone.send(serde_json::json!({"type": "close"}));
        Ok(serde_json::json!(null))
    }) {
        eprintln!("Failed to register close: {}", e);
        return;
    }

    let tx_clone = tx.clone();
    let script_url_imports = script_url.clone();
    if let Err(e) = ctx.register_fn("__kyvelix_worker_import_scripts", 1, move |ctx, args| {
        if args.is_empty() {
            return Err("importScripts requires at least one URL".into());
        }
        let urls = args[0].to_json();
        let urls_array = urls.as_array().ok_or("importScripts argument must be array")?;

        for url_val in urls_array {
            let url = url_val.as_str().ok_or("importScripts URL must be string")?;
            // KYVELIX-W97A (R1): importScripts URLs resolve against the
            // WORKER's own script URL (its base URL), not the process CWD.
            let source = load_worker_script(url, Some(&script_url_imports)).map(|s| s.source)?;
            if let Err(e) = ctx.eval(&source, url).result {
                let _ = tx_clone.send(serde_json::json!({
                    "type": "error",
                    "message": format!("importScripts failed for {}: {}", url, e)
                }));
                return Err(format!("importScripts failed: {}", e));
            }
        }
        Ok(serde_json::json!(null))
    }) {
        eprintln!("Failed to register importScripts: {}", e);
        return;
    }

    // Register __kyvelix_shared_worker_get_port_raw - returns the next connected port
    let next_port_clone = next_port.clone();
    if let Err(e) = ctx.register_fn_js("__kyvelix_shared_worker_get_port_raw", 0, move |ctx, _args| {
        let mut port_guard = next_port_clone.lock().unwrap();
        if let Some(port_id) = port_guard.take() {
            // Port is already registered, just return its ID
            let port_obj = serde_json::json!({
                "__kyvelix_port_id": port_id,
            });
            let js_val = json_to_js(ctx.raw(), &port_obj);
            Ok(crate::value::JsValue::from_raw(
                unsafe { std::ptr::NonNull::new(ctx.raw()).unwrap() },
                js_val,
            ))
        } else {
            let js_val = json_to_js(ctx.raw(), &serde_json::Value::Null);
            Ok(crate::value::JsValue::from_raw(
                unsafe { std::ptr::NonNull::new(ctx.raw()).unwrap() },
                js_val,
            ))
        }
    }) {
        eprintln!("Failed to register shared_worker_get_port_raw: {}", e);
        return;
    }

    // Register MessagePort host functions
    if let Err(e) = ctx.register_fn("__kyvelix_message_port_post_message", 2, move |ctx, args| {
        if args.len() < 2 {
            return Err("message_port_post_message requires portId and message".into());
        }
        let port_id = args[0].to_json().as_u64().ok_or("portId must be a number")? as u32;
        let msg = args[1].to_json();
        let Some(port) = get_message_port(port_id) else {
            return Err("message port not found".into());
        };
        port.post_message(msg);
        Ok(serde_json::json!(null))
    }) {
        eprintln!("Failed to register message_port_post_message: {}", e);
        return;
    }

    if let Err(e) = ctx.register_fn("__kyvelix_message_port_start", 1, move |_ctx, args| {
        if args.is_empty() {
            return Err("message_port_start requires portId".into());
        }
        let port_id = args[0].to_json().as_u64().ok_or("portId must be a number")? as u32;
        let Some(port) = get_message_port(port_id) else {
            return Err("message port not found".into());
        };
        port.start();
        Ok(serde_json::json!(null))
    }) {
        eprintln!("Failed to register message_port_start: {}", e);
        return;
    }

    if let Err(e) = ctx.register_fn("__kyvelix_message_port_close", 1, move |_ctx, args| {
        if args.is_empty() {
            return Err("message_port_close requires portId".into());
        }
        let port_id = args[0].to_json().as_u64().ok_or("portId must be a number")? as u32;
        let Some(port) = take_message_port(port_id) else {
            return Err("message port not found".into());
        };
        port.close();
        Ok(serde_json::json!(null))
    }) {
        eprintln!("Failed to register message_port_close: {}", e);
        return;
    }

    // Register __kyvelix_message_port_set_onmessage
    let port_handlers_clone = port_handlers.clone();
    if let Err(e) = ctx.register_fn_js("__kyvelix_message_port_set_onmessage", 2, move |ctx, args| {
        if args.len() < 2 {
            return Err(crate::function::HostJsError::Message("message_port_set_onmessage requires portId and handler".into()));
        }
        let port_id = args[0].to_json().as_u64().ok_or_else(|| crate::function::HostJsError::Message("portId must be a number".into()))? as u32;
        let handler = if args[1].is_null() || args[1].is_undefined() {
            None
        } else {
            // Store the raw JSValue (dup it to take ownership)
            let raw = unsafe { crate::ffi::JS_DupValue(ctx.raw(), args[1].raw()) };
            Some(SendWrapper(raw))
        };
        let mut handlers = port_handlers_clone.lock().unwrap();
        if let Some(h) = handler {
            handlers.insert(port_id, h);
        } else {
            if let Some(old) = handlers.remove(&port_id) {
                unsafe { crate::ffi::JS_FreeValue(ctx.raw(), old.0) };
            }
        }
        Ok(crate::value::JsValue::from_raw(
            unsafe { std::ptr::NonNull::new(ctx.raw()).unwrap() },
            crate::ffi::JS_UNDEFINED,
        ))
    }) {
        eprintln!("Failed to register message_port_set_onmessage: {}", e);
        return;
    }

    // Register console functions
    let tx_clone = tx.clone();
    if let Err(e) = ctx.register_fn("__kyvelix_worker_console_log", 1, move |_ctx, args| {
        let msg = args.iter().map(|a| a.to_json().to_string()).collect::<Vec<_>>().join(" ");
        eprintln!("[WORKER CONSOLE LOG] {}", msg);
        let _ = tx_clone.send(serde_json::json!({"type": "console", "level": "log", "message": msg}));
        Ok(serde_json::json!(null))
    }) {
        eprintln!("Failed to register console.log: {}", e);
        return;
    }

    let tx_clone = tx.clone();
    if let Err(e) = ctx.register_fn("__kyvelix_worker_console_error", 1, move |_ctx, args| {
        let msg = args.iter().map(|a| a.to_json().to_string()).collect::<Vec<_>>().join(" ");
        eprintln!("[WORKER CONSOLE ERROR] {}", msg);
        let _ = tx_clone.send(serde_json::json!({"type": "console", "level": "error", "message": msg}));
        Ok(serde_json::json!(null))
    }) {
        eprintln!("Failed to register console.error: {}", e);
        return;
    }

    let tx_clone = tx.clone();
    if let Err(e) = ctx.register_fn("__kyvelix_worker_console_warn", 1, move |_ctx, args| {
        let msg = args.iter().map(|a| a.to_json().to_string()).collect::<Vec<_>>().join(" ");
        eprintln!("[WORKER CONSOLE WARN] {}", msg);
        let _ = tx_clone.send(serde_json::json!({"type": "console", "level": "warn", "message": msg}));
        Ok(serde_json::json!(null))
    }) {
        eprintln!("Failed to register console.warn: {}", e);
        return;
    }

    let tx_clone = tx.clone();
    if let Err(e) = ctx.register_fn("__kyvelix_worker_console_info", 1, move |_ctx, args| {
        let msg = args.iter().map(|a| a.to_json().to_string()).collect::<Vec<_>>().join(" ");
        eprintln!("[WORKER CONSOLE INFO] {}", msg);
        let _ = tx_clone.send(serde_json::json!({"type": "console", "level": "info", "message": msg}));
        Ok(serde_json::json!(null))
    }) {
        eprintln!("Failed to register console.info: {}", e);
        return;
    }

    let tx_clone = tx.clone();
    if let Err(e) = ctx.register_fn("__kyvelix_worker_console_debug", 1, move |_ctx, args| {
        let msg = args.iter().map(|a| a.to_json().to_string()).collect::<Vec<_>>().join(" ");
        eprintln!("[WORKER CONSOLE DEBUG] {}", msg);
        let _ = tx_clone.send(serde_json::json!({"type": "console", "level": "debug", "message": msg}));
        Ok(serde_json::json!(null))
    }) {
        eprintln!("Failed to register console.debug: {}", e);
        return;
    }

    // Evaluate worker script
    if let Err(e) = ctx.eval(&script_source, &script_url).result {
        let _ = tx.send(serde_json::json!({
            "type": "error",
            "message": format!("Worker script error: {}", e)
        }));
        // KYVELIX-W269A: the script may have registered port handlers
        // before throwing — reap them on this exit path too.
        reap_worker_ports(&mut ctx, &mut worker_ports, &port_handlers, &live_ports);
        return;
    }

    // KYVELIX-W554A: shared wait-state for bounded waits and the idle loop.
    let mut wait_state = WorkerWaitState {
        rx: &rx,
        worker_ports: &mut worker_ports,
        port_handlers: &port_handlers,
        live_ports: &live_ports,
        next_port: &next_port,
        terminated: &terminated,
        wake: &wake,
        async_host: options.async_host_calls.as_ref(),
        deferred: VecDeque::new(),
    };

    // KYVELIX-W231A: a ServiceWorker's lifecycle events fire after the
    // script evaluates (install, then activate), per the spec's
    // "run a service worker" steps. waitUntil() promises are drained with a
    // bounded wait so a never-settling promise cannot wedge the worker.
    if matches!(options.kind, WorkerKind::Service) {
        dispatch_worker_event(&mut ctx, "install", &serde_json::json!({}));
        drain_wait_until(&mut ctx, Duration::from_secs(5), &mut wait_state);
        dispatch_worker_event(&mut ctx, "activate", &serde_json::json!({}));
        drain_wait_until(&mut ctx, Duration::from_secs(5), &mut wait_state);
    }

    // Run jobs loop
    let mut pending: Option<WorkerMessage> = None;
    'outer: loop {
        // Check for termination
        if *terminated.lock().unwrap() {
            break;
        }

        let mut did_work = false;

        // Process deferred nested FetchEvents first.
        while let Some(msg) = wait_state.deferred.pop_front() {
            did_work = true;
            if handle_worker_message(msg, &mut ctx, &mut wait_state) {
                break 'outer;
            }
        }

        // Process a message received by the blocking select below.
        if let Some(msg) = pending.take() {
            did_work = true;
            if handle_worker_message(msg, &mut ctx, &mut wait_state) {
                break 'outer;
            }
        }

        // Process incoming messages
        loop {
            match rx.try_recv() {
                Ok(msg) => {
                    did_work = true;
                    if handle_worker_message(msg, &mut ctx, &mut wait_state) {
                        break 'outer;
                    }
                }
                Err(channel::TryRecvError::Empty) => break,
                Err(channel::TryRecvError::Disconnected) => {
                    // Every WorkerHandle was dropped without terminate(): the
                    // worker has no reachable owner, so shut the thread down.
                    // KYVELIX-W97A (R3): break out of the outer loop (not an
                    // early `return`) so the port-reaping sweep below runs.
                    *terminated.lock().unwrap() = true;
                    break 'outer;
                }
            }
        }

        // Poll worker ports for messages (SharedWorker) and reap closed ports.
        if service_worker_ports(
            &mut ctx,
            &mut *wait_state.worker_ports,
            &*wait_state.port_handlers,
            &*wait_state.live_ports,
        ) {
            did_work = true;
        }

        // Run pending JS jobs. `run_jobs` reports Ok(0) once the queue is
        // drained, so the count — not just Ok/Err — decides whether to spin.
        let mut job_ran = false;
        while let Ok(executed) = ctx.run_jobs() {
            if executed == 0 {
                break;
            }
            job_ran = true;
        }
        if job_ran {
            did_work = true;
        }

        // KYVELIX-W524A: block until a host message or port wake arrives
        // (no 1 ms busy-poll; zero idle wakeups).
        if !did_work {
            crossbeam::select! {
                recv(rx) -> msg => match msg {
                    Ok(m) => pending = Some(m),
                    Err(_) => {
                        *terminated.lock().unwrap() = true;
                        break 'outer;
                    }
                },
                recv(wake_rx) -> _ => {}
            }
        }
    }
    drop(wait_state);

    // KYVELIX-W97A (R3): the worker is going away (terminate / disconnect /
    // close / script error) — reap every port it still holds so nothing
    // outlives the thread: registry entries, JS handlers, live counter.
    // (Ports registered before an early return above never existed, so the
    // Vec is empty on those paths.)
    reap_worker_ports(&mut ctx, &mut worker_ports, &port_handlers, &live_ports);
}

/// Dispatch an event into the worker global scope via the prelude's
/// `__kyvelix_dispatch_event` (which builds the right event class —
/// MessageEvent / ExtendableEvent / FetchEvent — and fans out to both
/// `on<type>` handlers and `addEventListener` listeners).
///
/// Falls back to calling a bare `on<type>` global directly if the prelude
/// is missing the dispatcher (defensive; the prelude always installs it).
fn dispatch_worker_event(ctx: &mut crate::context::Context, event_type: &str, event: &Json) {
    let global = ctx.global();
    let dispatch = unsafe {
        crate::ffi::JS_GetPropertyStr(ctx.raw(), global.raw(), c"__kyvelix_dispatch_event".as_ptr())
    };
    let is_fn = crate::ffi::js_value_get_tag(dispatch) == crate::ffi::JS_TAG_OBJECT as i32
        && unsafe { crate::ffi::JS_IsFunction(ctx.raw(), dispatch) };
    if is_fn {
        let type_val = json_to_js(ctx.raw(), &Json::String(event_type.to_string()));
        let event_val = json_to_js(ctx.raw(), event);
        let mut args = [type_val, event_val];
        // KYVELIX-W140A: raw JS_Call runs page JS on the worker's OWN
        // runtime — hold the affinity slot for the call.
        let _affinity = ctx.enter_affinity_infallible();
        unsafe {
            crate::ffi::JS_Call(ctx.raw(), dispatch, global.raw(), 2, args.as_mut_ptr());
            crate::ffi::JS_FreeValue(ctx.raw(), args[0]);
            crate::ffi::JS_FreeValue(ctx.raw(), args[1]);
        }
    } else {
        let prop = format!("on{}", event_type);
        if let Ok(c_prop) = std::ffi::CString::new(prop) {
            let handler = unsafe {
                crate::ffi::JS_GetPropertyStr(ctx.raw(), global.raw(), c_prop.as_ptr())
            };
            if crate::ffi::js_value_get_tag(handler) == crate::ffi::JS_TAG_OBJECT as i32
                && unsafe { crate::ffi::JS_IsFunction(ctx.raw(), handler) }
            {
                let mut event_val = json_to_js(ctx.raw(), event);
                let _affinity = ctx.enter_affinity_infallible();
                unsafe {
                    crate::ffi::JS_Call(ctx.raw(), handler, global.raw(), 1, &mut event_val as *mut _)
                };
                unsafe { crate::ffi::JS_FreeValue(ctx.raw(), event_val) };
            }
            unsafe { crate::ffi::JS_FreeValue(ctx.raw(), handler) };
        }
    }
    unsafe { crate::ffi::JS_FreeValue(ctx.raw(), dispatch) };
}

/// Drain pending jobs until `expr` evaluates to true or `timeout` elapses.
/// `expr` must evaluate to a boolean (it is eval'd as a global script).
///
/// KYVELIX-W554A: every wake source notifies the WaitSignal (host messages,
/// ports, connect/terminate, self.close, async-host completions, ownerless
/// close); each wake pumps worker tasks + jobs, re-checks the flag, and
/// aborts promptly on terminate/close. Timed async-host calls shorten the
/// condvar wait to their next deadline so timeout completions are pumped on
/// time.
fn wait_for_flag(
    ctx: &mut crate::context::Context,
    expr: &str,
    timeout: Duration,
    st: &mut WorkerWaitState,
) -> bool {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        let seen = st.wake.signal.snapshot();
        let aborted = pump_worker_tasks(ctx, st);
        while let Ok(n) = ctx.run_jobs() {
            if n == 0 {
                break;
            }
        }
        match ctx.eval_value(expr, "flag_check.js") {
            Ok(v) => {
                if v.to_json() == Json::Bool(true) {
                    return true;
                }
            }
            Err(_) => return false,
        }
        if aborted
            || st.wake.signal.is_closed()
            || *st.terminated.lock().unwrap_or_else(|e| e.into_inner())
        {
            return false;
        }
        let now = std::time::Instant::now();
        if now >= deadline {
            return false;
        }
        let wake_at = match st.async_host.and_then(|c| c.time_until_next_deadline()) {
            Some(rem) => std::cmp::min(deadline, now + rem),
            None => deadline,
        };
        let notified = st.wake.signal.wait_for_change(seen, wake_at);
        if !notified && std::time::Instant::now() >= deadline {
            return false;
        }
    }
}

/// Drain jobs until the worker's `__kyvelix_wait_until_pending` counter
/// reaches zero (or `timeout` elapses). Used after install/activate.
fn drain_wait_until(
    ctx: &mut crate::context::Context,
    timeout: Duration,
    st: &mut WorkerWaitState,
) {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        let seen = st.wake.signal.snapshot();
        let aborted = pump_worker_tasks(ctx, st);
        while let Ok(n) = ctx.run_jobs() {
            if n == 0 {
                break;
            }
        }
        match ctx.eval_value("(self.__kyvelix_wait_until_pending|0)", "wait_until_check.js") {
            Ok(v) => {
                if v.to_json().as_i64().unwrap_or(0) <= 0 {
                    return;
                }
            }
            Err(_) => return,
        }
        if aborted
            || st.wake.signal.is_closed()
            || *st.terminated.lock().unwrap_or_else(|e| e.into_inner())
        {
            return;
        }
        let now = std::time::Instant::now();
        if now >= deadline {
            return;
        }
        let wake_at = match st.async_host.and_then(|c| c.time_until_next_deadline()) {
            Some(rem) => std::cmp::min(deadline, now + rem),
            None => deadline,
        };
        let notified = st.wake.signal.wait_for_change(seen, wake_at);
        if !notified && std::time::Instant::now() >= deadline {
            return;
        }
    }
}

/// Handle a `fetch` event for a ServiceWorker global scope: dispatch the
/// event, wait for `respondWith()`'s promise (bounded), and extract the
/// response as JSON. See [`WorkerHandle::dispatch_fetch_event`].
fn handle_fetch_event(
    ctx: &mut crate::context::Context,
    request: &Json,
    st: &mut WorkerWaitState,
) -> Json {
    // Reset the bookkeeping globals the SW prelude maintains.
    let _ = ctx.eval(
        "self.__kyvelix_fetch_responded = false;\n\
         self.__kyvelix_fetch_settled = false;\n\
         self.__kyvelix_fetch_response = undefined;\n\
         self.__kyvelix_fetch_error = undefined;",
        "fetch_reset.js",
    );
    dispatch_worker_event(ctx, "fetch", &serde_json::json!({ "request": request }));
    // Did any listener call respondWith()? (Usually synchronous.)
    if !wait_for_flag(
        ctx,
        "self.__kyvelix_fetch_responded === true",
        Duration::from_secs(1),
        st,
    ) {
        return serde_json::json!({ "responded": false });
    }
    // respondWith was called — wait (bounded) for the promise to settle.
    if !wait_for_flag(
        ctx,
        "self.__kyvelix_fetch_settled === true",
        Duration::from_secs(10),
        st,
    ) {
        let aborted = *st.terminated.lock().unwrap_or_else(|e| e.into_inner())
            || st.wake.signal.is_closed();
        return serde_json::json!({
            "responded": true,
            "error": if aborted {
                "worker terminated before respondWith() promise settled"
            } else {
                "respondWith() promise did not settle within 10s"
            },
        });
    }
    let extract = r#"(function() {
        if (self.__kyvelix_fetch_error) {
            return JSON.stringify({ responded: true, error: String(self.__kyvelix_fetch_error) });
        }
        var resp = self.__kyvelix_fetch_response;
        var headers = {};
        try {
            if (resp && resp.headers) {
                if (typeof resp.headers.forEach === 'function') {
                    resp.headers.forEach(function(v, k) { headers[k] = v; });
                } else {
                    for (var k in resp.headers) { headers[k] = String(resp.headers[k]); }
                }
            }
        } catch (e) {}
        var body = '';
        try {
            body = resp == null ? '' : (typeof resp.body === 'string' ? resp.body : String(resp.body));
        } catch (e) { body = ''; }
        return JSON.stringify({
            responded: true,
            status: (resp && resp.status) | 0 || 200,
            statusText: String((resp && resp.statusText) || ''),
            headers: headers,
            body: body
        });
    })()"#;
    match ctx.eval_value(extract, "fetch_extract.js") {
        Ok(v) => {
            let s = v.to_display_string();
            serde_json::from_str(&s).unwrap_or_else(|_| {
                serde_json::json!({ "responded": true, "error": "failed to decode fetch response" })
            })
        }
        Err(e) => serde_json::json!({ "responded": true, "error": format!("extract failed: {}", e.message) }),
    }
}

/// `location` object for a worker global scope, derived from the script URL.
fn worker_location_json(url: &str) -> Json {
    match url::Url::parse(url) {
        Ok(u) => {
            let host = u.host_str().unwrap_or("").to_string();
            let host_with_port = match u.port() {
                Some(p) => format!("{}:{}", host, p),
                None => host.clone(),
            };
            serde_json::json!({
                "href": u.as_str(),
                "origin": u.origin().ascii_serialization(),
                "protocol": format!("{}:", u.scheme()),
                "host": host_with_port,
                "hostname": host,
                "port": u.port().map(|p| p.to_string()).unwrap_or_default(),
                "pathname": u.path(),
                "search": u.query().map(|q| format!("?{}", q)).unwrap_or_default(),
                "hash": u.fragment().map(|f| format!("#{}", f)).unwrap_or_default(),
            })
        }
        Err(_) => serde_json::json!({
            "href": url,
            "origin": "null",
            "protocol": "",
            "host": "",
            "hostname": "",
            "port": "",
            "pathname": url,
            "search": "",
            "hash": "",
        }),
    }
}

/// Default ServiceWorker registration scope: the directory of the script URL.
fn worker_scope_url(url: &str) -> String {
    match url::Url::parse(url) {
        Ok(mut u) => {
            if u.cannot_be_a_base() {
                return "/".to_string();
            }
            let path = u.path().to_string();
            let scope = match path.rfind('/') {
                Some(i) => path[..=i].to_string(),
                None => "/".to_string(),
            };
            u.set_path(&scope);
            u.set_query(None);
            u.set_fragment(None);
            u.to_string()
        }
        Err(_) => "/".to_string(),
    }
}

/// Maximum number of http→http redirects followed for one worker script fetch.
const WORKER_FETCH_MAX_REDIRECTS: usize = 5;
/// Connect/read timeout for one worker-script fetch leg.
const WORKER_FETCH_TIMEOUT: Duration = Duration::from_secs(10);
/// Hard cap on response header bytes (guards against a runaway server).
const WORKER_FETCH_MAX_HEADERS: usize = 64 * 1024;

/// Load a worker script's source (and, for http(s), its response headers).
///
/// KYVELIX-W97A (R1): see the module docs for the resolution order. In short:
/// `data:` inline · relative URLs resolved against `base` (the parent document
/// URL for the main script, the worker's own script URL for importScripts) ·
/// `file://` from disk · `http://` via a minimal blocking GET that mirrors
/// cdp's `__kyvelix_fetch_sync` shim · `https://` rejected with a pointer to
/// the [`WorkerOptions::script_source`] seam (jsrt has no TLS stack — the
/// JA3-molded client lives in `net`, above the engine).
///
/// KYVELIX-W231A: the returned [`WorkerScript`] carries the response headers
/// (lowercased names) so the caller can propagate the script's
/// `Referrer-Policy` / `Content-Security-Policy` into the worker. `data:`,
/// `file://` and bare-path loads carry no headers.
fn load_worker_script(url: &str, base: Option<&str>) -> Result<WorkerScript, String> {
    // data: URLs carry the source inline — no fetch, no base needed.
    if let Some(source) = decode_data_url(url) {
        return Ok(WorkerScript { source, headers: Vec::new() });
    }
    let abs = resolve_worker_url(url, base);
    if abs.starts_with("file://") {
        let path = abs.strip_prefix("file://").unwrap();
        std::fs::read_to_string(path)
            .map(|source| WorkerScript { source, headers: Vec::new() })
            .map_err(|e| e.to_string())
    } else if abs.starts_with("http://") {
        blocking_http_get(&abs)
    } else if abs.starts_with("https://") {
        Err(format!(
            "https worker script cannot be fetched inside jsrt (no TLS stack below the seam): {}. \
             Pre-fetch it through the net stack and pass the source via WorkerOptions::script_source",
            abs
        ))
    } else if has_scheme(&abs) {
        Err(format!("unsupported worker script URL scheme: {}", abs))
    } else {
        // Legacy behaviour: a bare path is read from the process CWD.
        std::fs::read_to_string(&abs)
            .map(|source| WorkerScript { source, headers: Vec::new() })
            .map_err(|e| e.to_string())
    }
}

/// True when `url` starts with a URL scheme (`file:`, `http:`, `data:`, ...).
fn has_scheme(url: &str) -> bool {
    match url.find(':') {
        Some(0) | None => false,
        Some(i) => {
            let scheme = &url[..i];
            scheme.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
                && scheme.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
        }
    }
}

/// Resolve a possibly-relative worker script URL against a base URL.
///
/// Absolute URLs pass through untouched. With a base, resolution follows the
/// URL spec (`Url::join`); a plain-filesystem base (or `file://` base) is
/// joined against its directory. Without a base the URL is returned as-is
/// (legacy bare-path behaviour).
fn resolve_worker_url(url: &str, base: Option<&str>) -> String {
    if has_scheme(url) {
        return url.to_string();
    }
    let Some(base) = base.filter(|b| !b.is_empty()) else {
        return url.to_string();
    };
    if let Ok(base_url) = url::Url::parse(base) {
        if let Ok(joined) = base_url.join(url) {
            return joined.to_string();
        }
    }
    // Base is a plain path (or file:// URL): join against its directory.
    let base_path = base.strip_prefix("file://").unwrap_or(base);
    let dir = base_path.trim_end_matches('/');
    let dir = dir.rsplit_once('/').map(|(d, _)| d).unwrap_or(dir);
    if dir.is_empty() {
        url.to_string()
    } else {
        format!("{}/{}", dir, url)
    }
}

/// Decode a `data:` URL to its source text. Supports percent-encoded and
/// base64 payloads (mirrors the cdp shim's `__kyDecodeDataUri`). Returns None
/// for any other URL.
fn decode_data_url(url: &str) -> Option<String> {
    let rest = strip_prefix_ci(url, "data:")?;
    let (meta, data) = rest.split_once(',')?;
    let is_base64 = meta.rsplit(';').any(|p| p.eq_ignore_ascii_case("base64"));
    if is_base64 {
        base64_decode(data).map(|bytes| String::from_utf8_lossy(&bytes).to_string())
    } else {
        Some(percent_decode(data))
    }
}

fn strip_prefix_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    (s.len() >= prefix.len() && s[..prefix.len()].eq_ignore_ascii_case(prefix))
        .then(|| &s[prefix.len()..])
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok();
            if let Some(hex) = hex {
                if let Ok(byte) = u8::from_str_radix(hex, 16) {
                    out.push(byte);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

/// Minimal standard-alphabet base64 decoder (no external dep in jsrt).
fn base64_decode(s: &str) -> Option<Vec<u8>> {
    let mut out: Vec<u8> = Vec::with_capacity(s.len() / 4 * 3 + 3);
    let mut acc: u32 = 0;
    let mut bits: u32 = 0;
    for c in s.bytes() {
        let val = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' | b'\r' | b'\n' | b' ' | b'\t' => continue,
            _ => return None,
        };
        acc = (acc << 6) | val as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Some(out)
}

/// Minimal blocking HTTP/1.1 GET — the jsrt mirror of cdp's
/// `__kyvelix_fetch_sync` shim (`crates/cdp/src/dispatch.rs::
/// blocking_http_get_meta`). jsrt cannot call the net stack (net sits ABOVE
/// the engine and owns TLS/JA3 molding), so the plain-HTTP leg is mirrored
/// here: raw TCP, keep-alive-free request, Content-Length/chunked framing.
/// Follows http→http redirects only; `https` needs the caller pre-fetch seam.
/// Returns the final response's body and headers (lowercased names) — the
/// headers of the FINAL response, after redirects, which is the response
/// whose policy applies to the worker.
fn blocking_http_get(url: &str) -> Result<WorkerScript, String> {
    let mut current = url.to_string();
    for _ in 0..WORKER_FETCH_MAX_REDIRECTS {
        let (status, location, headers, body) = http_get_once(&current)?;
        match status {
            200..=299 => return Ok(WorkerScript { source: body, headers }),
            300..=399 => {
                let location = location
                    .ok_or_else(|| format!("worker script redirect without Location: {}", current))?;
                let next = url::Url::parse(&current)
                    .ok()
                    .and_then(|b| b.join(&location).ok())
                    .map(|u| u.to_string())
                    .unwrap_or(location);
                if !next.starts_with("http://") {
                    return Err(format!(
                        "worker script redirect to non-http URL (use WorkerOptions::script_source): {}",
                        next
                    ));
                }
                current = next;
            }
            _ => return Err(format!("worker script fetch failed: {} -> status {}", current, status)),
        }
    }
    Err("worker script fetch: too many redirects".into())
}

/// One HTTP GET leg. Returns (status, Location header, all response headers
/// with lowercased names, body).
fn http_get_once(url: &str) -> Result<(u16, Option<String>, Vec<(String, String)>, String), String> {
    use std::io::Write;
    let rest = url
        .strip_prefix("http://")
        .ok_or_else(|| format!("not an http URL: {}", url))?;
    let (hostport, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let path = path.split('#').next().unwrap_or(path);
    let mut it = hostport.split(':');
    let host = it.next().unwrap_or(hostport);
    let port: u16 = it.next().and_then(|p| p.parse().ok()).unwrap_or(80);
    let mut stream = std::net::TcpStream::connect((host, port))
        .map_err(|e| format!("worker script connect {}:{} failed: {}", host, port, e))?;
    stream.set_read_timeout(Some(WORKER_FETCH_TIMEOUT)).ok();
    stream.set_write_timeout(Some(WORKER_FETCH_TIMEOUT)).ok();
    // Connection: close — the server closes after the body, so a body without
    // Content-Length still terminates the read.
    let req = format!(
        "GET {} HTTP/1.1\r\nHost: {}\r\nUser-Agent: kyvelix-worker\r\nAccept: */*\r\nConnection: close\r\n\r\n",
        path, hostport
    );
    stream
        .write_all(req.as_bytes())
        .map_err(|e| format!("worker script write failed: {}", e))?;
    let (head, body) = read_http_response(&mut stream)?;
    let status: u16 = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| format!("worker script response: bad status line: {}", head.lines().next().unwrap_or("")))?;
    let headers = parse_response_headers(&head);
    let location = headers
        .iter()
        .find(|(name, _)| name == "location")
        .map(|(_, value)| value.clone());
    Ok((status, location, headers, String::from_utf8_lossy(&body).to_string()))
}

/// Parse response headers from a raw head block: lowercased names, trimmed
/// values, in wire order. The status line is skipped.
fn parse_response_headers(head: &str) -> Vec<(String, String)> {
    head.lines()
        .skip(1)
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.trim().to_ascii_lowercase(), value.trim().to_string()))
        .collect()
}

/// Read one HTTP response: headers first, then the body framed by
/// Content-Length / chunked / read-to-EOF (in that order of preference).
fn read_http_response(stream: &mut std::net::TcpStream) -> Result<(String, Vec<u8>), String> {
    use std::io::Read;
    let mut buf: Vec<u8> = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];
    let head_end = loop {
        if let Some(pos) = find_subsequence(&buf, b"\r\n\r\n") {
            break pos;
        }
        let n = stream
            .read(&mut chunk)
            .map_err(|e| format!("worker script read failed: {}", e))?;
        if n == 0 {
            return Err("worker script response: connection closed before headers".into());
        }
        buf.extend_from_slice(&chunk[..n]);
        if buf.len() > WORKER_FETCH_MAX_HEADERS {
            return Err("worker script response: headers too large".into());
        }
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
    let mut body = buf[head_end + 4..].to_vec();
    let (content_length, chunked) = parse_response_framing(&head);
    if let Some(len) = content_length {
        while body.len() < len {
            let n = stream
                .read(&mut chunk)
                .map_err(|e| format!("worker script read failed: {}", e))?;
            if n == 0 {
                break;
            }
            body.extend_from_slice(&chunk[..n]);
        }
        body.truncate(len);
    } else if chunked {
        loop {
            let n = stream
                .read(&mut chunk)
                .map_err(|e| format!("worker script read failed: {}", e))?;
            if n == 0 {
                break;
            }
            body.extend_from_slice(&chunk[..n]);
        }
        body = dechunk(&body);
    } else {
        loop {
            let n = stream
                .read(&mut chunk)
                .map_err(|e| format!("worker script read failed: {}", e))?;
            if n == 0 {
                break;
            }
            body.extend_from_slice(&chunk[..n]);
        }
    }
    Ok((head, body))
}

/// (Content-Length, chunked?) from a response head.
fn parse_response_framing(head: &str) -> (Option<usize>, bool) {
    let mut content_length = None;
    let mut chunked = false;
    for line in head.lines().skip(1) {
        if let Some((name, value)) = line.split_once(':') {
            let name = name.trim();
            if name.eq_ignore_ascii_case("content-length") {
                content_length = value.trim().parse().ok();
            } else if name.eq_ignore_ascii_case("transfer-encoding")
                && value.to_ascii_lowercase().contains("chunked")
            {
                chunked = true;
            }
        }
    }
    (content_length, chunked)
}

/// De-chunk a `Transfer-Encoding: chunked` body (best effort: stops at the
/// terminating zero-size chunk or on any malformed input).
fn dechunk(data: &[u8]) -> Vec<u8> {
    let mut out: Vec<u8> = Vec::with_capacity(data.len());
    let mut rest = data;
    while let Some(line_end) = find_subsequence(rest, b"\r\n") {
        let size_hex = String::from_utf8_lossy(&rest[..line_end]);
        let size_hex = size_hex.split(';').next().unwrap_or("").trim();
        let Ok(size) = usize::from_str_radix(size_hex, 16) else {
            break;
        };
        rest = &rest[line_end + 2..];
        if size == 0 {
            break;
        }
        let take = size.min(rest.len());
        out.extend_from_slice(&rest[..take]);
        rest = &rest[take..];
        if rest.len() >= 2 {
            rest = &rest[2..];
        }
    }
    out
}

fn find_subsequence(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// MessagePort for SharedWorker communication.
/// Two MessagePorts are entangled - messages sent to one are received by the other.
#[derive(Clone)]
pub struct MessagePort {
    sender: channel::Sender<Json>,
    receiver: Arc<Mutex<channel::Receiver<Json>>>,
    closed: Arc<Mutex<bool>>,
    /// KYVELIX-W524A: shared wake hook for the worker thread that owns the
    /// entangled peer. Set when the worker receives the port via `Connect`;
    /// `post_message`/`close` signal it so the worker's idle loop wakes
    /// instead of polling every 1 ms.
    wake: Arc<Mutex<Option<WorkerWake>>>,
}

impl MessagePort {
    /// Create a new entangled pair of MessagePorts.
    pub fn new_entangled() -> (Self, Self) {
        let (tx1, rx1) = channel::unbounded();
        let (tx2, rx2) = channel::unbounded();
        let closed1 = Arc::new(Mutex::new(false));
        let closed2 = closed1.clone();
        let wake = Arc::new(Mutex::new(None));
        let port1 = Self {
            sender: tx1,
            receiver: Arc::new(Mutex::new(rx2)),
            closed: closed1,
            wake: wake.clone(),
        };
        let port2 = Self {
            sender: tx2,
            receiver: Arc::new(Mutex::new(rx1)),
            closed: closed2,
            wake,
        };
        (port1, port2)
    }

    /// KYVELIX-W524A: attach the owning worker's wake channel to this
    /// entangled pair (shared by both ends).
    fn set_waker(&self, wake: WorkerWake) {
        *self.wake.lock().unwrap() = Some(wake);
    }

    fn notify_wake(&self) {
        if let Some(wake) = self.wake.lock().unwrap().as_ref() {
            wake.wake();
        }
    }

    /// Post a message to the entangled port.
    pub fn post_message(&self, msg: Json) {
        if !*self.closed.lock().unwrap() {
            let _ = self.sender.send(msg);
            self.notify_wake();
        }
    }

    /// Poll for a message from the entangled port.
    pub fn poll(&self) -> Option<Json> {
        self.receiver.lock().unwrap().try_recv().ok()
    }

    /// Start receiving messages (no-op in this implementation, messages are always delivered).
    pub fn start(&self) {
        // Messages are always delivered immediately
    }

    /// Close the port.
    pub fn close(&self) {
        *self.closed.lock().unwrap() = true;
        self.notify_wake();
    }

    /// Check if the port is closed.
    pub fn is_closed(&self) -> bool {
        *self.closed.lock().unwrap()
    }
}

impl Default for MessagePort {
    fn default() -> Self {
        let (tx, rx) = channel::unbounded();
        Self {
            sender: tx,
            receiver: Arc::new(Mutex::new(rx)),
            closed: Arc::new(Mutex::new(false)),
            wake: Arc::new(Mutex::new(None)),
        }
    }
}

/// Global registry for MessagePorts, keyed by integer ID.
/// Used to retrieve MessagePorts from JS host functions.
static MESSAGE_PORT_REGISTRY: OnceLock<Mutex<HashMap<u32, MessagePort>>> = OnceLock::new();
static MESSAGE_PORT_NEXT_ID: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(1);

/// Register a MessagePort and return its ID.
pub fn register_message_port(port: MessagePort) -> u32 {
    let id = MESSAGE_PORT_NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let registry = MESSAGE_PORT_REGISTRY.get_or_init(|| Mutex::new(HashMap::new()));
    registry.lock().unwrap().insert(id, port);
    id
}

/// Retrieve and remove a MessagePort by ID.
fn take_message_port(id: u32) -> Option<MessagePort> {
    MESSAGE_PORT_REGISTRY.get().map(|r| r.lock().unwrap().remove(&id)).flatten()
}

/// Get a reference to a MessagePort by ID.
fn get_message_port(id: u32) -> Option<MessagePort> {
    MESSAGE_PORT_REGISTRY.get().map(|r| r.lock().unwrap().get(&id).cloned()).flatten()
}

/// Trampoline for MessagePort.postMessage
pub extern "C" fn message_port_post_message_trampoline(
    ctx: *mut crate::ffi::JSContext,
    _this_val: crate::ffi::JSValueConst,
    argc: std::ffi::c_int,
    argv: *mut crate::ffi::JSValueConst,
    _magic: std::ffi::c_int,
    func_data: *mut crate::ffi::JSValueConst,
) -> crate::ffi::JSValue {
    let fail = |ctx: *mut crate::ffi::JSContext, msg: &str| -> crate::ffi::JSValue {
        let c = std::ffi::CString::new(msg).unwrap_or_else(|_| std::ffi::CString::new("host fn error").unwrap());
        unsafe { crate::ffi::JS_ThrowInternalError(ctx, c"%s".as_ptr(), c.as_ptr()) }
    };
    if func_data.is_null() {
        return fail(ctx, "jsrt: missing func_data");
    }
    let data = unsafe { *func_data };
    let port_id = unsafe { data.u.int32 } as u32;
    let Some(port) = get_message_port(port_id) else {
        return fail(ctx, "jsrt: message port not found");
    };
    if argc < 1 {
        return fail(ctx, "postMessage requires 1 argument");
    }
    let v = unsafe { *argv.offset(0) };
    let dup = unsafe { crate::ffi::JS_DupValue(ctx, v) };
    let js_val = crate::value::JsValue::from_raw(unsafe { std::ptr::NonNull::new(ctx).unwrap() }, dup);
    let json = js_val.to_json();
    port.post_message(json);
    crate::ffi::JS_UNDEFINED
}

/// Trampoline for MessagePort.close
pub extern "C" fn message_port_close_trampoline(
    ctx: *mut crate::ffi::JSContext,
    _this_val: crate::ffi::JSValueConst,
    _argc: std::ffi::c_int,
    _argv: *mut crate::ffi::JSValueConst,
    _magic: std::ffi::c_int,
    func_data: *mut crate::ffi::JSValueConst,
) -> crate::ffi::JSValue {
    let fail = |ctx: *mut crate::ffi::JSContext, msg: &str| -> crate::ffi::JSValue {
        let c = std::ffi::CString::new(msg).unwrap_or_else(|_| std::ffi::CString::new("host fn error").unwrap());
        unsafe { crate::ffi::JS_ThrowInternalError(ctx, c"%s".as_ptr(), c.as_ptr()) }
    };
    if func_data.is_null() {
        return fail(ctx, "jsrt: missing func_data");
    }
    let data = unsafe { *func_data };
    let port_id = unsafe { data.u.int32 } as u32;
    let Some(port) = take_message_port(port_id) else {
        return fail(ctx, "jsrt: message port not found");
    };
    port.close();
    crate::ffi::JS_UNDEFINED
}

/// A connection to a SharedWorker from a client context.
/// Holds the client's MessagePort for communicating with the worker.
pub struct SharedWorkerClient {
    port: MessagePort,
    /// The shared instance behind this connection (kept alive by the client
    /// even after the registry drops a terminated worker — KYVELIX-W97A R2).
    instance: Arc<SharedWorkerInstance>,
}

impl SharedWorkerClient {
    /// Get the MessagePort for communicating with the shared worker.
    pub fn port(&self) -> &MessagePort {
        &self.port
    }

    /// Close the connection to the shared worker.
    pub fn close(&self) {
        self.port.close();
    }

    /// True once the underlying worker has terminated for ANY reason (host
    /// terminate, script error, JS close, channel disconnect).
    pub fn worker_terminated(&self) -> bool {
        self.instance.is_terminated()
    }

    /// The worker script's error message, if it died with one (the payload of
    /// the `error` event fired at the SharedWorker).
    pub fn worker_error(&self) -> Option<String> {
        self.instance.last_error()
    }

    /// Number of MessagePorts the worker thread currently holds.
    pub fn live_port_count(&self) -> usize {
        self.instance.live_port_count()
    }

    /// Terminate the underlying shared worker (management hook; the HTML spec
    /// has no client-side terminate, but hosts and tests need one).
    pub fn terminate_worker(&self) {
        self.instance.terminate();
    }
}

/// Debug snapshot of a registered shared worker (KYVELIX-W97A).
#[derive(Debug, Clone)]
pub struct SharedWorkerDebugInfo {
    /// Real lifecycle flag (false while the worker runs).
    pub terminated: bool,
    /// Ports the worker thread currently holds.
    pub live_ports: usize,
    /// Last worker-script error, if any.
    pub last_error: Option<String>,
}

/// Debug getter: state of the shared worker registered for (origin, url).
/// `None` when no instance is registered (never created, or already reaped
/// after termination — html spec: terminated workers are removed).
pub fn debug_shared_worker(origin: &str, url: &str) -> Option<SharedWorkerDebugInfo> {
    SharedWorkerRegistry::global()
        .workers
        .lock()
        .unwrap()
        .get(&(origin.to_string(), url.to_string()))
        .map(|instance| SharedWorkerDebugInfo {
            terminated: instance.is_terminated(),
            live_ports: instance.live_port_count(),
            last_error: instance.last_error(),
        })
}

/// Internal representation of a running shared worker instance.
struct SharedWorkerInstance {
    handle: WorkerHandle,
    /// Worker-side ports of every live connection (clones; the entangled
    /// `closed` flag is shared with the client end, so a client-side close
    /// shows up here too). Swept of closed ports on connect and by the
    /// monitor.
    ports: Mutex<Vec<MessagePort>>,
    /// Last error reported by the worker script (the `error` event payload).
    last_error: Mutex<Option<String>>,
}

impl SharedWorkerInstance {
    /// KYVELIX-W97A (R2): the instance's lifecycle flag IS the worker's real
    /// flag (read through the handle). The old code built a FRESH
    /// `Arc<Mutex<bool>>` here that nobody ever set, so `is_terminated()`
    /// always returned false: terminated workers were never reaped from the
    /// registry and the "recreate" branch in `get_or_create` was dead code.
    fn new(handle: WorkerHandle) -> Self {
        Self {
            handle,
            ports: Mutex::new(Vec::new()),
            last_error: Mutex::new(None),
        }
    }

    fn add_port(&self, port: MessagePort) {
        let mut ports = self.ports.lock().unwrap();
        // Sweep dead connections so the list only holds live worker-side
        // ports (the entangled `closed` flag is shared with the client end).
        ports.retain(|p| !p.is_closed());
        ports.push(port);
    }

    fn notify_connect(&self) {
        // Send the newest port to the worker thread. The instance keeps its
        // own clone (for the error-event fan-out below); the worker thread
        // registers the clone it receives. Both share the same channels.
        let port = self.ports.lock().unwrap().last().cloned();
        match port {
            Some(port) => self.handle.connect(port),
            // Fallback: send a dummy port (shouldn't happen in normal operation)
            None => self.handle.connect(MessagePort::default()),
        }
    }

    fn is_terminated(&self) -> bool {
        self.handle.is_terminated()
    }

    fn last_error(&self) -> Option<String> {
        self.last_error.lock().unwrap().clone()
    }

    fn live_port_count(&self) -> usize {
        self.handle.live_port_count()
    }

    fn terminate(&self) {
        self.handle.terminate();
    }

    /// Record the worker-script error (the `error` event payload).
    fn record_error(&self, message: &str) {
        *self.last_error.lock().unwrap() = Some(message.to_string());
    }

    /// Fire the `error` event at every still-open client: jsrt has no
    /// per-client event object, so the notification is delivered on the
    /// entangled port (the same channel the dedicated-worker `error` message
    /// uses) and recorded on the instance for `worker_error()` readers.
    fn fire_error_event(&self, message: &str) {
        for port in self.ports.lock().unwrap().iter() {
            if !port.is_closed() {
                port.post_message(serde_json::json!({ "type": "error", "message": message }));
            }
        }
    }

    /// Drop closed connections from the instance-side port list.
    fn prune_closed_ports(&self) {
        self.ports.lock().unwrap().retain(|p| !p.is_closed());
    }
}

/// Global registry of shared workers, keyed by (origin, url).
/// This ensures per-origin shared instances as per the HTML spec.
struct SharedWorkerRegistry {
    workers: Mutex<HashMap<(String, String), Arc<SharedWorkerInstance>>>,
}

impl SharedWorkerRegistry {
    fn global() -> &'static SharedWorkerRegistry {
        static REGISTRY: OnceLock<SharedWorkerRegistry> = OnceLock::new();
        REGISTRY.get_or_init(|| SharedWorkerRegistry {
            workers: Mutex::new(HashMap::new()),
        })
    }

    /// Get or create a shared worker for the given origin and URL.
    fn get_or_create(
        &self,
        origin: &str,
        url: &str,
        options: Option<WorkerOptions>,
    ) -> Result<Arc<SharedWorkerInstance>, String> {
        let key = (origin.to_string(), url.to_string());
        let mut workers = self.workers.lock().unwrap();

        if let Some(instance) = workers.get(&key) {
            if !instance.is_terminated() {
                return Ok(instance.clone());
            }
            // Worker was terminated, remove it and create a new one
            // (html spec: a terminated shared worker is removed, so the next
            // SharedWorker(url) starts a fresh instance).
            workers.remove(&key);
        }

        // Create new shared worker instance. Shared workers get the Shared
        // kind (a no-op today — the SharedWorker behavior comes from the
        // Connect message flow — but keeps `WorkerKind` honest for hosts
        // that inspect it).
        let options = options.map(|mut o| {
            o.kind = WorkerKind::Shared;
            o
        });
        let (handle, runtime) = spawn_worker(url, options)?;
        let instance = Arc::new(SharedWorkerInstance::new(handle));
        workers.insert(key.clone(), instance.clone());
        drop(workers);
        spawn_shared_worker_monitor(instance.clone(), key);
        Ok(instance)
    }

    /// Remove the registry entry for `key` if it still maps to `instance`.
    /// Used by the monitor when the worker dies (proactive reaping — the
    /// lazy check in `get_or_create` is the backstop).
    fn remove_if_same(&self, key: &(String, String), instance: &Arc<SharedWorkerInstance>) {
        let mut workers = self.workers.lock().unwrap();
        if let Some(current) = workers.get(key) {
            if Arc::ptr_eq(current, instance) {
                workers.remove(key);
            }
        }
    }

    /// Connect to a shared worker, returning a client with a MessagePort.
    pub fn connect(
        &self,
        origin: &str,
        url: &str,
        options: Option<WorkerOptions>,
    ) -> Result<SharedWorkerClient, String> {
        let instance = self.get_or_create(origin, url, options)?;

        // Create entangled port pair
        let (client_port, worker_port) = MessagePort::new_entangled();

        // Add worker's port to the instance
        instance.add_port(worker_port);

        // Notify worker of new connection (connect event)
        instance.notify_connect();

        Ok(SharedWorkerClient { port: client_port, instance })
    }
}

/// How often the shared-worker monitor wakes up to sweep closed ports.
const SHARED_WORKER_MONITOR_INTERVAL: Duration = Duration::from_millis(250);

/// Spawn the per-instance monitor thread (KYVELIX-W97A, R2).
///
/// Watches the worker's message channel until the worker dies:
/// * a `{"type":"error"}` message records + fires the `error` event;
/// * the channel closing (thread exit) or the real termination flag flipping
///   ends the watch.
/// On exit it sweeps closed ports and REMOVES the instance from the registry
/// — html spec: terminated workers are removed, so the next
/// `SharedWorker(url)` creates a fresh one.
fn spawn_shared_worker_monitor(instance: Arc<SharedWorkerInstance>, key: (String, String)) {
    let spawned = thread::Builder::new()
        .name("kyvelix-sw-monitor".to_string())
        .spawn(move || {
            loop {
                match instance.handle.wait(Some(SHARED_WORKER_MONITOR_INTERVAL)) {
                    Some(msg) => {
                        if msg.get("type").and_then(|t| t.as_str()) == Some("error") {
                            let message = msg
                                .get("message")
                                .and_then(|m| m.as_str())
                                .unwrap_or("worker error")
                                .to_string();
                            instance.record_error(&message);
                            instance.fire_error_event(&message);
                            break;
                        }
                        // console / close / other: keep watching — the worker
                        // exits right after `close`, which drops the channel.
                    }
                    None => {
                        if instance.handle.is_terminated() {
                            break;
                        }
                    }
                }
                instance.prune_closed_ports();
            }
            instance.prune_closed_ports();
            // html spec: a terminated shared worker is removed from the
            // registry so a new SharedWorker(url) starts a fresh instance.
            SharedWorkerRegistry::global().remove_if_same(&key, &instance);
        });
    if let Err(e) = spawned {
        eprintln!("Failed to spawn shared worker monitor: {}", e);
    }
}

/// Connect to a shared worker.
/// 
/// Returns a `SharedWorkerClient` with a `MessagePort` for communication.
/// Multiple calls with the same origin and URL will connect to the same worker instance.
pub fn connect_shared_worker(
    origin: &str,
    url: &str,
    options: Option<WorkerOptions>,
) -> Result<SharedWorkerClient, String> {
    SharedWorkerRegistry::global().connect(origin, url, options)
}

/// Worker pool for managing multiple workers.
pub struct WorkerPool {
    workers: Vec<WorkerHandle>,
    max_workers: usize,
}

impl WorkerPool {
    pub fn new(max_workers: usize) -> Self {
        Self {
            workers: Vec::new(),
            max_workers,
        }
    }

    pub fn spawn(&mut self, script_url: &str, options: Option<WorkerOptions>) -> Result<WorkerHandle, String> {
        if self.workers.len() >= self.max_workers {
            return Err("worker pool exhausted".into());
        }
        let (handle, _) = spawn_worker(script_url, options)?;
        self.workers.push(handle.clone());
        Ok(handle)
    }

    pub fn terminate_all(&mut self) {
        for worker in self.workers.drain(..) {
            worker.terminate();
        }
    }

    pub fn active_count(&self) -> usize {
        self.workers.iter().filter(|w| !w.is_terminated()).count()
    }
}

impl Drop for WorkerPool {
    fn drop(&mut self) {
        self.terminate_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// KYVELIX-W554A: WaitSignal notify wakes a waiter promptly; deadline
    /// timeout semantics preserved; close wakes + flags ownerless.
    #[test]
    fn w554a_wait_signal_notify_timeout_close() {
        let sig = Arc::new(WaitSignal::new());
        let seen = sig.snapshot();
        let s2 = sig.clone();
        let t = std::time::Instant::now();
        let waiter = std::thread::spawn(move || {
            s2.wait_for_change(seen, std::time::Instant::now() + Duration::from_secs(5))
        });
        std::thread::sleep(Duration::from_millis(20));
        let tn = std::time::Instant::now();
        sig.notify();
        assert!(waiter.join().unwrap(), "notify must wake the waiter");
        assert!(tn.elapsed() < Duration::from_millis(500));

        // Timeout honored with no notification.
        let seen2 = sig.snapshot();
        let t2 = std::time::Instant::now();
        let woke = sig.wait_for_change(seen2, std::time::Instant::now() + Duration::from_millis(40));
        assert!(!woke, "wait must return false on deadline");
        assert!(t2.elapsed() >= Duration::from_millis(30));
        assert!(t2.elapsed() < Duration::from_millis(500));

        // close() flags + wakes.
        assert!(!sig.is_closed());
        let seen3 = sig.snapshot();
        let s3 = sig.clone();
        let waiter = std::thread::spawn(move || {
            s3.wait_for_change(seen3, std::time::Instant::now() + Duration::from_secs(5))
        });
        std::thread::sleep(Duration::from_millis(20));
        sig.close();
        assert!(sig.is_closed());
        assert!(waiter.join().unwrap(), "close must wake the waiter");
        assert!(t.elapsed() < Duration::from_secs(2), "no deadline-length sleep");
    }

    /// Poll a predicate until it holds or `timeout` expires (load-robust
    /// replacement for fixed sleeps — see `wait_port_msg`).
    fn wait_until(mut pred: impl FnMut() -> bool, timeout: Duration) -> bool {
        let deadline = std::time::Instant::now() + timeout;
        loop {
            if pred() {
                return true;
            }
            if std::time::Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// One fixture-server route: what to answer for a request path.
    #[derive(Clone)]
    struct FixtureResponse {
        status: u16,
        location: Option<String>,
        chunked: bool,
        body: String,
        /// Extra response headers (e.g. Referrer-Policy / CSP for the
        /// script-policy propagation tests).
        headers: Vec<(String, String)>,
    }

    impl FixtureResponse {
        fn ok(body: &str) -> Self {
            Self { status: 200, location: None, chunked: false, body: body.to_string(), headers: Vec::new() }
        }
    }

    /// Tiny HTTP/1.1 fixture server for the worker-script fetch tests.
    ///
    /// Serves exactly `requests` connections from `routes` (path → response),
    /// then exits. Bodies are framed with `Content-Length` (or chunked when
    /// the route asks for it) + `Connection: close` — exactly what the
    /// mirrored sync fetch in `http_get_once`/`read_http_response` parses.
    /// Returns the listening port.
    fn spawn_fixture_server(routes: Vec<(String, FixtureResponse)>, requests: usize) -> u16 {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for _ in 0..requests {
                let Ok((mut stream, _)) = listener.accept() else { break };
                stream.set_read_timeout(Some(Duration::from_secs(10))).ok();
                let mut buf = [0u8; 4096];
                let mut data = Vec::new();
                loop {
                    match stream.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            data.extend_from_slice(&buf[..n]);
                            if find_subsequence(&data, b"\r\n\r\n").is_some() {
                                break;
                            }
                        }
                        Err(_) => break,
                    }
                }
                let head = String::from_utf8_lossy(&data).to_string();
                let path = head
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/")
                    .to_string();
                let route = routes
                    .iter()
                    .find(|(p, _)| *p == path)
                    .map(|(_, r)| r.clone())
                    .unwrap_or_else(|| FixtureResponse::ok(""));
                let reason = match route.status {
                    200 => "OK",
                    302 => "Found",
                    _ => "Test",
                };
                let mut out = format!("HTTP/1.1 {} {}\r\n", route.status, reason);
                if let Some(loc) = &route.location {
                    out.push_str(&format!("Location: {}\r\n", loc));
                }
                for (name, value) in &route.headers {
                    out.push_str(&format!("{}: {}\r\n", name, value));
                }
                if route.chunked {
                    out.push_str("Content-Type: text/javascript\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n");
                    out.push_str(&format!("{:x}\r\n{}\r\n0\r\n\r\n", route.body.len(), route.body));
                } else {
                    out.push_str(&format!(
                        "Content-Type: text/javascript\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        route.body.len()
                    ));
                    out.push_str(&route.body);
                }
                stream.write_all(out.as_bytes()).ok();
                stream.flush().ok();
            }
        });
        port
    }

    /// Poll a `MessagePort` until a message arrives or `timeout` expires.
    ///
    /// The shared-worker tests previously used fixed `thread::sleep` windows
    /// (100–500 ms) followed by a single non-blocking `poll()`. That is not
    /// load-robust: when the worker thread is starved on a busy machine the
    /// echo routinely lands after the window closes (reproduced at a ~33%
    /// failure rate for `shared_worker_connect_event` under 12x CPU
    /// oversubscription on this VPS). Polling with a generous deadline keeps
    /// the suite deterministic without changing any production timing
    /// behaviour — the message path itself is lossless (unbounded channels,
    /// `try_recv` drain loop), only the test's observation window was racy.
    fn wait_port_msg(port: &MessagePort, timeout: Duration) -> Option<Json> {
        let deadline = std::time::Instant::now() + timeout;
        loop {
            if let Some(msg) = port.poll() {
                return Some(msg);
            }
            if std::time::Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn worker_spawn_terminate() {
        let script = r#"
            self.onmessage = function(e) {
                self.postMessage({echo: e.data});
            };
        "#;

        // Write temp script
        let temp_dir = std::env::temp_dir();
        let script_path = temp_dir.join("test_worker.js");
        std::fs::write(&script_path, script).unwrap();

        let (handle, _runtime) = spawn_worker(
            &format!("file://{}", script_path.display()),
            None
        ).unwrap();

        // Send message
        handle.post(serde_json::json!({"test": "hello"}));

        // Wait for response
        let response = handle.wait(Some(Duration::from_secs(5))).unwrap();
        assert_eq!(response["echo"]["test"], "hello");

        // Terminate
        handle.terminate();
        assert!(handle.is_terminated());
    }

    #[test]
    fn worker_multi_message() {
        let script = r#"
            self.onmessage = function(e) {
                self.postMessage({echo: e.data});
            };
        "#;

        let temp_dir = std::env::temp_dir();
        let script_path = temp_dir.join("test_worker_multi.js");
        std::fs::write(&script_path, script).unwrap();

        let (handle, _runtime) = spawn_worker(
            &format!("file://{}", script_path.display()),
            None
        ).unwrap();

        handle.post(serde_json::json!({"n": 1}));
        let first = handle.wait(Some(Duration::from_secs(5))).unwrap();
        assert_eq!(first["echo"]["n"], 1);

        handle.post(serde_json::json!({"n": 2}));
        let second = handle.wait(Some(Duration::from_secs(5))).unwrap();
        assert_eq!(second["echo"]["n"], 2);

        handle.terminate();
    }

    #[test]
    fn worker_import_scripts() {
        // importScripts loads classic scripts (not modules) per HTML spec.
        // Classic scripts define globals via var/self. = not export.
        let script1 = r#"
            self.value = 42;
        "#;
        
        let temp_dir = std::env::temp_dir();
        let lib_path = temp_dir.join("worker_lib.js");
        std::fs::write(&lib_path, script1).unwrap();
        
        let script2 = format!(
            r#"
            importScripts('file://{}');
            self.postMessage({{value: value}});
            "#,
            lib_path.display()
        );

        let script2_path = temp_dir.join("worker_main.js");
        std::fs::write(&script2_path, script2).unwrap();

        let (handle, _runtime) = spawn_worker(
            &format!("file://{}", script2_path.display()),
            None
        ).unwrap();

        let response = handle.wait(Some(Duration::from_secs(5))).unwrap();
        assert_eq!(response["value"], 42);

        handle.terminate();
    }

    #[test]
    fn worker_pool() {
        let mut pool = WorkerPool::new(2);
        let script = r#"self.postMessage({ready: true});"#;
        let temp_dir = std::env::temp_dir();
        let script_path = temp_dir.join("pool_worker.js");
        std::fs::write(&script_path, script).unwrap();

        let handle1 = pool.spawn(&format!("file://{}", script_path.display()), None).unwrap();
        let handle2 = pool.spawn(&format!("file://{}", script_path.display()), None).unwrap();

        assert_eq!(pool.active_count(), 2);

        let _ = handle1.wait(Some(Duration::from_secs(2)));
        let _ = handle2.wait(Some(Duration::from_secs(2)));

        pool.terminate_all();
        assert_eq!(pool.active_count(), 0);
    }

    #[test]
    fn message_port() {
        let (port1, port2) = MessagePort::new_entangled();
        port1.post_message(serde_json::json!({"msg": "hello"}));
        let received = port2.poll().unwrap();
        assert_eq!(received["msg"], "hello");
    }

    #[test]
    fn shared_worker_basic() {
        // Test basic SharedWorker connection and messaging
        let script = r#"
            self.onconnect = function(e) {
                const port = self.__kyvelix_shared_worker_get_port();
                port.onmessage = function(e) {
                    port.postMessage({echo: e.data});
                };
                port.start();
            };
        "#;

        let temp_dir = std::env::temp_dir();
        let script_path = temp_dir.join("shared_worker_basic.js");
        std::fs::write(&script_path, script).unwrap();

        let url = format!("file://{}", script_path.display());
        let origin = "https://example.com";

        // Connect first client
        let client1 = connect_shared_worker(origin, &url, None).unwrap();
        let port1 = client1.port();

        // Connect second client (should get same worker)
        let client2 = connect_shared_worker(origin, &url, None).unwrap();
        let port2 = client2.port();

        // Send message from client 1
        port1.post_message(serde_json::json!({"test": "from_client1"}));

        // Receive on client 1's port (echo from worker). The worker-side port
        // is entangled with the client port, so the echo returns on the same
        // port that sent the message.
        let response1 = wait_port_msg(port1, Duration::from_secs(10));
        assert_eq!(
            response1.as_ref().and_then(|r| r["echo"]["test"].as_str()),
            Some("from_client1"),
            "worker should echo back on the same port"
        );

        // Send message from client 2
        port2.post_message(serde_json::json!({"test": "from_client2"}));

        // Receive on client 2's port
        let response2 = wait_port_msg(port2, Duration::from_secs(10));
        assert_eq!(
            response2.as_ref().and_then(|r| r["echo"]["test"].as_str()),
            Some("from_client2"),
            "worker should echo back on the same port"
        );

        // Clean up
        client1.close();
        client2.close();
    }

    #[test]
    fn shared_worker_same_instance() {
        // Test that two connections to same origin+url share the same worker instance
        let script = r#"
            self.sharedValue = 0;
            self.onconnect = function(e) {
                const port = self.__kyvelix_shared_worker_get_port();
                console.log("Worker: onconnect, got port", port);
                port.onmessage = function(e) {
                    console.log("Worker: received message", JSON.stringify(e.data));
                    if (e.data.increment) {
                        self.sharedValue++;
                        console.log("Worker: incrementing to", self.sharedValue);
                        port.postMessage({value: self.sharedValue});
                    } else if (e.data.getValue) {
                        console.log("Worker: getting value", self.sharedValue);
                        port.postMessage({value: self.sharedValue});
                    }
                };
                port.start();
            };
        "#;

        let temp_dir = std::env::temp_dir();
        let script_path = temp_dir.join("shared_worker_instance.js");
        std::fs::write(&script_path, script).unwrap();

        let url = format!("file://{}", script_path.display());
        let origin = "https://example.com";

        // Connect first client
        let client1 = connect_shared_worker(origin, &url, None).unwrap();
        let port1 = client1.port();

        // Connect second client
        let client2 = connect_shared_worker(origin, &url, None).unwrap();
        let port2 = client2.port();

        // Increment from client 1
        port1.post_message(serde_json::json!({"increment": true}));

        // Get value from client 2 - should see the incremented value
        port2.post_message(serde_json::json!({"getValue": true}));

        // Wait for both responses with a deadline (fixed sleeps are not
        // load-robust; see wait_port_msg).
        let resp1 = wait_port_msg(port1, Duration::from_secs(10));
        let resp2 = wait_port_msg(port2, Duration::from_secs(10));

        // At least one should have the value (depending on which port gets the response)
        let got_value = resp1.as_ref().map(|r| r["value"].as_u64()).flatten()
            .or_else(|| resp2.as_ref().map(|r| r["value"].as_u64()).flatten());
        
        // The shared value should be 1 (incremented once)
        assert_eq!(got_value, Some(1), "Shared worker should maintain shared state across connections");

        client1.close();
        client2.close();
    }

    #[test]
    fn shared_worker_different_origins() {
        // Test that different origins get different worker instances
        let script = r#"
            self.originValue = "unknown";
            self.onconnect = function(e) {
                const port = self.__kyvelix_shared_worker_get_port();
                port.onmessage = function(e) {
                    if (e.data.setOrigin) {
                        self.originValue = e.data.setOrigin;
                    }
                    port.postMessage({originValue: self.originValue});
                };
                port.start();
            };
        "#;

        let temp_dir = std::env::temp_dir();
        let script_path = temp_dir.join("shared_worker_origin.js");
        std::fs::write(&script_path, script).unwrap();

        let url = format!("file://{}", script_path.display());

        // Connect from origin 1
        let client1 = connect_shared_worker("https://origin1.com", &url, None).unwrap();
        let port1 = client1.port();

        // Connect from origin 2
        let client2 = connect_shared_worker("https://origin2.com", &url, None).unwrap();
        let port2 = client2.port();

        // Set value from origin 1
        port1.post_message(serde_json::json!({"setOrigin": "origin1"}));

        // Get value from origin 2 - should be different
        port2.post_message(serde_json::json!({"getValue": true}));

        // Wait for both responses with a deadline (see wait_port_msg).
        let resp1 = wait_port_msg(port1, Duration::from_secs(10));
        let resp2 = wait_port_msg(port2, Duration::from_secs(10));

        // They should have different values since they're different workers
        let val1 = resp1.as_ref().map(|r| r["originValue"].as_str()).flatten();
        let val2 = resp2.as_ref().map(|r| r["originValue"].as_str()).flatten();

        // Origin 1's worker saw the setOrigin message; origin 2's worker is a
        // separate instance that never did, so it still reports "unknown".
        assert_eq!(val1, Some("origin1"), "origin1 worker should echo its own state");
        assert_eq!(val2, Some("unknown"), "origin2 worker must not share origin1 state");

        client1.close();
        client2.close();
    }

    #[test]
    fn shared_worker_connect_event() {
        // Test that onconnect event fires with ports
        let script = r#"
            self.connectCount = 0;
            self.onconnect = function(e) {
                self.connectCount++;
                const port = self.__kyvelix_shared_worker_get_port();
                port.onmessage = function(e) {
                    port.postMessage({connectCount: self.connectCount});
                };
                port.start();
            };
        "#;

        let temp_dir = std::env::temp_dir();
        let script_path = temp_dir.join("shared_worker_connect.js");
        std::fs::write(&script_path, script).unwrap();

        let url = format!("file://{}", script_path.display());
        let origin = "https://example.com";

        // Connect first client
        let client1 = connect_shared_worker(origin, &url, None).unwrap();
        let port1 = client1.port();

        // Connect second client
        let client2 = connect_shared_worker(origin, &url, None).unwrap();
        let port2 = client2.port();

        // Query connect count from both ports
        port1.post_message(serde_json::json!({}));
        port2.post_message(serde_json::json!({}));

        // Wait for both echoes with a deadline (see wait_port_msg). The worker
        // drains its control channel to empty before polling ports, so by the
        // time either port message is dispatched both `onconnect` handlers
        // have run and `connectCount` is already 2 — the previous fixed
        // 100 ms windows were the only racy part.
        let resp1 = wait_port_msg(port1, Duration::from_secs(10));
        let resp2 = wait_port_msg(port2, Duration::from_secs(10));

        // Both should see connectCount = 2 (two connections)
        let count1 = resp1.as_ref().map(|r| r["connectCount"].as_u64()).flatten();
        let count2 = resp2.as_ref().map(|r| r["connectCount"].as_u64()).flatten();

        // At least one should have the correct count
        let got_count = count1.or(count2);
        assert_eq!(got_count, Some(2), "onconnect should fire for each connection");

        client1.close();
        client2.close();
    }

    // ======================================================================
    // KYVELIX-W97A regression tests (R1 script resolution, R2 shared-worker
    // lifecycle, R3 port pruning).
    // ======================================================================

    /// R1: URL resolution + data-URL decoding (pure functions).
    #[test]
    fn worker_url_resolution() {
        // Absolute URLs pass through untouched.
        assert_eq!(
            resolve_worker_url("http://h/p/w.js", Some("http://h/d/page.html")),
            "http://h/p/w.js"
        );
        assert_eq!(
            resolve_worker_url("file:///tmp/w.js", Some("http://h/d/page.html")),
            "file:///tmp/w.js"
        );
        // Relative against an http base (the parent document URL).
        assert_eq!(
            resolve_worker_url("w.js", Some("http://h/d/page.html")),
            "http://h/d/w.js"
        );
        assert_eq!(
            resolve_worker_url("./w.js", Some("http://h/d/page.html")),
            "http://h/d/w.js"
        );
        assert_eq!(
            resolve_worker_url("../w.js", Some("http://h/d/sub/page.html")),
            "http://h/d/w.js"
        );
        assert_eq!(
            resolve_worker_url("/w.js", Some("http://h/d/page.html")),
            "http://h/w.js"
        );
        // Relative against a file:// base and against a plain path base.
        assert_eq!(
            resolve_worker_url("w.js", Some("file:///tmp/d/page.html")),
            "file:///tmp/d/w.js"
        );
        assert_eq!(resolve_worker_url("w.js", Some("/tmp/d/page.html")), "/tmp/d/w.js");
        // No base → legacy bare-path behaviour.
        assert_eq!(resolve_worker_url("w.js", None), "w.js");

        // Scheme detection.
        assert!(has_scheme("http://h/"));
        assert!(has_scheme("https://h/"));
        assert!(has_scheme("file:///x"));
        assert!(has_scheme("data:text/javascript,x"));
        assert!(!has_scheme("w.js"));
        assert!(!has_scheme("./w.js"));
        assert!(!has_scheme("../w.js"));
        assert!(!has_scheme("/abs/w.js"));

        // data: URL decoding (percent-encoded + base64).
        assert_eq!(
            decode_data_url("data:text/javascript,self.postMessage(%7Bok%3A%20true%7D);").unwrap(),
            "self.postMessage({ok: true});"
        );
        assert_eq!(
            decode_data_url("data:text/javascript;base64,c2VsZg==").unwrap(),
            "self"
        );
        assert!(decode_data_url("http://h/w.js").is_none());
    }

    /// R1: a worker script fetched over http:// through the mirrored sync
    /// fetch (Content-Length framing, echo round-trip).
    #[test]
    fn worker_script_from_http_url() {
        let script = r#"
            self.onmessage = function(e) {
                self.postMessage({echo: e.data, via: "http"});
            };
        "#;
        let port = spawn_fixture_server(
            vec![("/worker.js".to_string(), FixtureResponse::ok(script))],
            1,
        );
        let url = format!("http://127.0.0.1:{}/worker.js", port);

        let (handle, _runtime) = spawn_worker(&url, None).unwrap();
        handle.post(serde_json::json!({"hello": "http"}));
        let response = handle.wait(Some(Duration::from_secs(10))).unwrap();
        assert_eq!(response["echo"]["hello"], "http");
        assert_eq!(response["via"], "http");

        handle.terminate();
    }

    /// R1: a RELATIVE worker script URL resolves against the parent
    /// document's base URL (`WorkerOptions::base_url`), including `../`.
    #[test]
    fn worker_script_relative_to_base_url() {
        let dir_script = r#"self.postMessage({which: "dir"});"#;
        let root_script = r#"self.postMessage({which: "root"});"#;
        let port = spawn_fixture_server(
            vec![
                ("/dir/worker.js".to_string(), FixtureResponse::ok(dir_script)),
                ("/worker.js".to_string(), FixtureResponse::ok(root_script)),
            ],
            2,
        );
        let base = format!("http://127.0.0.1:{}/dir/page.html", port);

        // "worker.js" against .../dir/page.html → .../dir/worker.js
        let opts = WorkerOptions {
            base_url: Some(base.clone()),
            ..Default::default()
        };
        let (handle, _runtime) = spawn_worker("worker.js", Some(opts)).unwrap();
        let response = handle.wait(Some(Duration::from_secs(10))).unwrap();
        assert_eq!(response["which"], "dir", "relative URL must resolve against the base");
        handle.terminate();

        // "../worker.js" against .../dir/page.html → .../worker.js
        let opts = WorkerOptions {
            base_url: Some(base),
            ..Default::default()
        };
        let (handle, _runtime) = spawn_worker("../worker.js", Some(opts)).unwrap();
        let response = handle.wait(Some(Duration::from_secs(10))).unwrap();
        assert_eq!(response["which"], "root", "'../' must climb out of the base directory");
        handle.terminate();
    }

    /// R1: the pre-fetched-source seam — an https script URL is never fetched
    /// inside jsrt; the caller hands the engine the source text.
    #[test]
    fn worker_script_prefetched_source_seam() {
        // https cannot be fetched below the seam — the error points at it.
        let err = load_worker_script("https://example.com/worker.js", None).unwrap_err();
        assert!(
            err.contains("script_source"),
            "https error must point at the pre-fetch seam, got: {}",
            err
        );

        // The seam itself: pre-fetched source + https URL, no fetch attempted.
        let opts = WorkerOptions {
            script_source: Some(r#"self.postMessage({seam: "ok"});"#.to_string()),
            ..Default::default()
        };
        let (handle, _runtime) = spawn_worker("https://example.com/worker.js", Some(opts)).unwrap();
        let response = handle.wait(Some(Duration::from_secs(10))).unwrap();
        assert_eq!(response["seam"], "ok");

        handle.terminate();
    }

    /// R1: a worker script from a data: URL (decoded inline, no fetch).
    #[test]
    fn worker_script_data_url() {
        let (handle, _runtime) = spawn_worker(
            "data:text/javascript,self.postMessage(%7Bok%3A%20true%7D);",
            None,
        )
        .unwrap();
        let response = handle.wait(Some(Duration::from_secs(10))).unwrap();
        assert_eq!(response["ok"], true);

        handle.terminate();
    }

    /// R1: a worker script served with `Transfer-Encoding: chunked` framing
    /// (the dechunk path in `read_http_response`).
    #[test]
    fn worker_script_chunked_http() {
        let script = r#"self.postMessage({framing: "chunked"});"#;
        let port = spawn_fixture_server(
            vec![(
                "/chunked.js".to_string(),
                FixtureResponse { chunked: true, ..FixtureResponse::ok(script) },
            )],
            1,
        );
        let url = format!("http://127.0.0.1:{}/chunked.js", port);

        let (handle, _runtime) = spawn_worker(&url, None).unwrap();
        let response = handle.wait(Some(Duration::from_secs(10))).unwrap();
        assert_eq!(response["framing"], "chunked");

        handle.terminate();
    }

    /// R1: an http→http redirect is followed (Location header) up to the
    /// fetch's redirect cap.
    #[test]
    fn worker_script_http_redirect() {
        let script = r#"self.postMessage({via: "redirect"});"#;
        let port = spawn_fixture_server(
            vec![
                (
                    "/old.js".to_string(),
                    FixtureResponse {
                        status: 302,
                        location: Some("/new.js".to_string()),
                        ..FixtureResponse::ok("")
                    },
                ),
                ("/new.js".to_string(), FixtureResponse::ok(script)),
            ],
            2,
        );
        let url = format!("http://127.0.0.1:{}/old.js", port);

        let (handle, _runtime) = spawn_worker(&url, None).unwrap();
        let response = handle.wait(Some(Duration::from_secs(10))).unwrap();
        assert_eq!(response["via"], "redirect");

        handle.terminate();
    }

    /// R1: a non-2xx/3xx response fails the fetch with a clear error (no
    /// silent empty script).
    #[test]
    fn worker_script_http_error_status() {
        let port = spawn_fixture_server(
            vec![(
                "/missing.js".to_string(),
                FixtureResponse { status: 404, ..FixtureResponse::ok("not found") },
            )],
            1,
        );
        let url = format!("http://127.0.0.1:{}/missing.js", port);

        let err = match spawn_worker(&url, None) {
            Ok((handle, _)) => {
                handle.terminate();
                panic!("404 response must fail the worker script fetch");
            }
            Err(e) => e,
        };
        assert!(err.contains("404"), "fetch error must carry the status, got: {}", err);
    }

    /// R2: JS `close()` terminates the worker (flips the real lifecycle flag
    /// the SharedWorker registry reads).
    #[test]
    fn worker_close_terminates() {
        let script = r#"
            self.postMessage({started: true});
            self.close();
        "#;
        let temp_dir = std::env::temp_dir();
        let script_path = temp_dir.join("w97a_close_worker.js");
        std::fs::write(&script_path, script).unwrap();

        let (handle, _runtime) =
            spawn_worker(&format!("file://{}", script_path.display()), None).unwrap();
        let response = handle.wait(Some(Duration::from_secs(10))).unwrap();
        assert_eq!(response["started"], true);

        assert!(
            wait_until(|| handle.is_terminated(), Duration::from_secs(10)),
            "close() must terminate the worker"
        );
    }

    /// R2: a terminated SharedWorker is removed from the registry, so a new
    /// `SharedWorker(url)` creates a FRESH instance (spec: terminated workers
    /// are removed). Regression for the dummy `terminated` flag that made
    /// `is_terminated()` always false.
    #[test]
    fn shared_worker_terminated_recreated() {
        // A fresh instance gets a fresh bootId (Math.random per context).
        let script = r#"
            self.bootId = Math.random().toString(36).slice(2);
            self.onconnect = function(e) {
                const port = self.__kyvelix_shared_worker_get_port();
                port.onmessage = function(e) {
                    port.postMessage({bootId: self.bootId});
                };
                port.start();
            };
        "#;
        let temp_dir = std::env::temp_dir();
        let script_path = temp_dir.join("w97a_sw_recreate.js");
        std::fs::write(&script_path, script).unwrap();
        let url = format!("file://{}", script_path.display());
        let origin = "https://w97a-recreate.example";

        let client1 = connect_shared_worker(origin, &url, None).unwrap();
        let port1 = client1.port();
        port1.post_message(serde_json::json!({"get": true}));
        let resp1 = wait_port_msg(port1, Duration::from_secs(10)).unwrap();
        let boot1 = resp1["bootId"].as_str().unwrap().to_string();
        assert!(!boot1.is_empty());
        assert!(!client1.worker_terminated(), "live worker must not report terminated");

        // Terminate the shared worker.
        client1.terminate_worker();
        assert!(client1.worker_terminated(), "terminate must flip the real flag");
        assert!(
            wait_until(|| client1.live_port_count() == 0, Duration::from_secs(10)),
            "worker exit must reap its ports"
        );
        assert!(
            wait_until(|| debug_shared_worker(origin, &url).is_none(), Duration::from_secs(10)),
            "terminated shared worker must be removed from the registry"
        );

        // A new SharedWorker(url) must get a FRESH instance (new bootId).
        let client2 = connect_shared_worker(origin, &url, None).unwrap();
        let port2 = client2.port();
        port2.post_message(serde_json::json!({"get": true}));
        let resp2 = wait_port_msg(port2, Duration::from_secs(10)).unwrap();
        let boot2 = resp2["bootId"].as_str().unwrap().to_string();
        assert_ne!(boot1, boot2, "terminated shared worker must be recreated fresh");
        assert!(!client2.worker_terminated());

        client2.close();
    }

    /// R2: a worker SCRIPT ERROR fires the error event (recorded on the
    /// instance + delivered on the client port), terminates the worker, and
    /// removes it from the registry so the next connect re-runs the script.
    #[test]
    fn shared_worker_script_error_event() {
        let script = r#"throw new Error("boom-w97a");"#;
        let temp_dir = std::env::temp_dir();
        let script_path = temp_dir.join("w97a_sw_error.js");
        std::fs::write(&script_path, script).unwrap();
        let url = format!("file://{}", script_path.display());
        let origin = "https://w97a-error.example";

        let client1 = connect_shared_worker(origin, &url, None).unwrap();
        let msg = wait_port_msg(client1.port(), Duration::from_secs(10))
            .expect("error event must be delivered on the client port");
        assert_eq!(msg["type"], "error");
        assert!(
            msg["message"].as_str().unwrap_or("").contains("boom-w97a"),
            "error event must carry the script error, got: {}",
            msg
        );
        assert!(
            wait_until(|| client1.worker_error().is_some(), Duration::from_secs(10)),
            "error must be recorded on the instance"
        );
        assert!(client1.worker_error().unwrap().contains("boom-w97a"));
        assert!(
            wait_until(|| client1.worker_terminated(), Duration::from_secs(10)),
            "script error must terminate the worker"
        );
        assert!(
            wait_until(|| debug_shared_worker(origin, &url).is_none(), Duration::from_secs(10)),
            "errored shared worker must be removed from the registry"
        );

        // The terminated instance was removed, so a new connect creates a
        // FRESH worker — which re-runs the script and fires the error event
        // again on the new client's port (only a new worker can do that).
        let client2 = connect_shared_worker(origin, &url, None).unwrap();
        let msg2 = wait_port_msg(client2.port(), Duration::from_secs(10))
            .expect("fresh instance must re-run the script and re-fire the error event");
        assert_eq!(msg2["type"], "error");
        assert!(msg2["message"].as_str().unwrap_or("").contains("boom-w97a"));

        client2.close();
    }

    /// R3: a closed connection's port is pruned from the worker's port list
    /// (observable through `live_port_count`), while the worker itself lives
    /// on — and when the worker terminates, its remaining ports are reaped.
    #[test]
    fn shared_worker_port_pruned_on_close() {
        let script = r#"
            self.onconnect = function(e) {
                const port = self.__kyvelix_shared_worker_get_port();
                port.onmessage = function(e) {
                    port.postMessage({echo: e.data});
                };
                port.start();
            };
        "#;
        let temp_dir = std::env::temp_dir();
        let script_path = temp_dir.join("w97a_sw_prune.js");
        std::fs::write(&script_path, script).unwrap();
        let url = format!("file://{}", script_path.display());
        let origin = "https://w97a-prune.example";

        let client = connect_shared_worker(origin, &url, None).unwrap();

        // The worker thread registers the port on connect.
        assert!(
            wait_until(|| client.live_port_count() == 1, Duration::from_secs(10)),
            "connected port must be registered by the worker thread"
        );

        // Closing the client end closes the entangled pair (shared flag), so
        // the worker's pruning sweep must drop it.
        client.close();
        assert!(
            wait_until(|| client.live_port_count() == 0, Duration::from_secs(10)),
            "closed port must be pruned from worker_ports"
        );

        // The worker itself is still alive — only the port went away.
        assert!(!client.worker_terminated(), "closing a port must not kill the worker");
        assert!(
            debug_shared_worker(origin, &url).is_some(),
            "live worker must stay registered"
        );

        // Terminating the worker reaps whatever ports it still holds.
        let client2 = connect_shared_worker(origin, &url, None).unwrap();
        assert!(
            wait_until(|| client2.live_port_count() == 1, Duration::from_secs(10)),
            "second connection must register a port"
        );
        client2.terminate_worker();
        assert!(
            wait_until(|| client2.live_port_count() == 0, Duration::from_secs(10)),
            "worker termination must reap its ports"
        );
        assert!(
            wait_until(|| debug_shared_worker(origin, &url).is_none(), Duration::from_secs(10)),
            "terminated worker must be removed from the registry"
        );
    }

    // =====================================================================
    // KYVELIX-W231A: message-passing fan-out, script-policy propagation,
    // location/name globals, and the ServiceWorker global scope.
    // =====================================================================

    /// Multiple addEventListener listeners for the same event type all fire,
    /// `onmessage` composes with them, and removeEventListener removes only
    /// the given listener.
    #[test]
    fn worker_message_multiple_listeners() {
        let script = r#"
            self.addEventListener('message', function(e) { self.postMessage({listener: 'a'}); });
            self.addEventListener('message', function(e) { self.postMessage({listener: 'b'}); });
            self.onmessage = function(e) { self.postMessage({listener: 'onmessage'}); };
        "#;
        let temp_dir = std::env::temp_dir();
        let script_path = temp_dir.join("w231a_multi_listener.js");
        std::fs::write(&script_path, script).unwrap();

        let (handle, _runtime) = spawn_worker(&format!("file://{}", script_path.display()), None).unwrap();
        handle.post(serde_json::json!({"ping": 1}));

        let mut seen = Vec::new();
        for _ in 0..3 {
            let msg = handle.wait(Some(Duration::from_secs(10))).expect("worker should reply");
            seen.push(msg["listener"].as_str().unwrap_or("?").to_string());
        }
        seen.sort();
        assert_eq!(seen, vec!["a".to_string(), "b".to_string(), "onmessage".to_string()]);

        handle.terminate();
    }

    /// removeEventListener removes exactly the given listener.
    #[test]
    fn worker_remove_event_listener() {
        let script = r#"
            var handler = function(e) { self.postMessage({listener: 'removed'}); };
            self.addEventListener('message', handler);
            self.addEventListener('message', function(e) { self.postMessage({listener: 'kept'}); });
            self.removeEventListener('message', handler);
        "#;
        let temp_dir = std::env::temp_dir();
        let script_path = temp_dir.join("w231a_remove_listener.js");
        std::fs::write(&script_path, script).unwrap();

        let (handle, _runtime) = spawn_worker(&format!("file://{}", script_path.display()), None).unwrap();
        handle.post(serde_json::json!({"ping": 1}));

        let msg = handle.wait(Some(Duration::from_secs(10))).expect("worker should reply");
        assert_eq!(msg["listener"], "kept");
        // The removed listener must not fire; give it a chance to (it mustn't).
        assert!(handle.wait(Some(Duration::from_millis(500))).is_none());

        handle.terminate();
    }

    /// A listener registered with { once: true } fires exactly once.
    #[test]
    fn worker_once_listener() {
        let script = r#"
            self.addEventListener('message', function(e) { self.postMessage({listener: 'once'}); }, { once: true });
        "#;
        let temp_dir = std::env::temp_dir();
        let script_path = temp_dir.join("w231a_once_listener.js");
        std::fs::write(&script_path, script).unwrap();

        let (handle, _runtime) = spawn_worker(&format!("file://{}", script_path.display()), None).unwrap();
        handle.post(serde_json::json!({"n": 1}));
        handle.post(serde_json::json!({"n": 2}));

        let first = handle.wait(Some(Duration::from_secs(10))).expect("first message");
        assert_eq!(first["listener"], "once");
        assert!(handle.wait(Some(Duration::from_millis(500))).is_none(), "once listener must not fire twice");

        handle.terminate();
    }

    /// The worker script's Referrer-Policy / CSP response headers are
    /// captured by the built-in http fetch and exposed to the worker as
    /// self.__kyvelix_script_policy and to the host via script_policy().
    #[test]
    fn worker_script_policy_from_http_headers() {
        let script = r#"
            self.postMessage({
                rp: self.__kyvelix_script_policy && self.__kyvelix_script_policy.referrerPolicy,
                csp: self.__kyvelix_script_policy && self.__kyvelix_script_policy.contentSecurityPolicy,
            });
        "#;
        let port = spawn_fixture_server(
            vec![(
                "/worker.js".to_string(),
                FixtureResponse {
                    status: 200,
                    location: None,
                    chunked: false,
                    body: script.to_string(),
                    headers: vec![
                        ("Referrer-Policy".to_string(), "origin".to_string()),
                        ("Content-Security-Policy".to_string(), "default-src 'none'".to_string()),
                    ],
                },
            )],
            1,
        );
        let url = format!("http://127.0.0.1:{}/worker.js", port);

        let (handle, _runtime) = spawn_worker(&url, None).unwrap();
        let resp = handle.wait(Some(Duration::from_secs(10))).unwrap();
        assert_eq!(resp["rp"], "origin");
        assert_eq!(resp["csp"][0], "default-src 'none'");

        let policy = handle.script_policy();
        assert_eq!(policy.referrer_policy.as_deref(), Some("origin"));
        assert_eq!(policy.content_security_policy, vec!["default-src 'none'".to_string()]);

        handle.terminate();
    }

    /// A pre-fetched script (script_source seam) carries its policy via
    /// script_headers — the caller (which owns the net stack) supplies them.
    #[test]
    fn worker_script_policy_prefetched_headers() {
        let opts = WorkerOptions {
            script_source: Some(
                "self.postMessage({rp: self.__kyvelix_script_policy.referrerPolicy, csp: self.__kyvelix_script_policy.contentSecurityPolicy});".to_string(),
            ),
            script_headers: Some(vec![
                ("referrer-policy".to_string(), "no-referrer".to_string()),
                ("content-security-policy".to_string(), "connect-src 'none'".to_string()),
            ]),
            ..Default::default()
        };
        let (handle, _runtime) = spawn_worker("https://example.com/sw.js", Some(opts)).unwrap();
        let resp = handle.wait(Some(Duration::from_secs(10))).unwrap();
        assert_eq!(resp["rp"], "no-referrer");
        assert_eq!(resp["csp"][0], "connect-src 'none'");
        assert_eq!(handle.script_policy().referrer_policy.as_deref(), Some("no-referrer"));
        handle.terminate();
    }

    /// A script response without policy headers yields an empty policy.
    #[test]
    fn worker_script_policy_absent() {
        let script = "self.postMessage({rp: self.__kyvelix_script_policy.referrerPolicy});";
        let port = spawn_fixture_server(
            vec![("/worker.js".to_string(), FixtureResponse::ok(script))],
            1,
        );
        let url = format!("http://127.0.0.1:{}/worker.js", port);
        let (handle, _runtime) = spawn_worker(&url, None).unwrap();
        let resp = handle.wait(Some(Duration::from_secs(10))).unwrap();
        assert!(resp["rp"].is_null());
        assert!(handle.script_policy().is_empty());
        handle.terminate();
    }

    /// The worker global scope exposes location (script URL) and name.
    #[test]
    fn worker_location_and_name() {
        let script = r#"
            self.postMessage({
                href: self.location.href,
                pathname: self.location.pathname,
                name: self.name,
                str: String(self.location),
            });
        "#;
        let temp_dir = std::env::temp_dir();
        let script_path = temp_dir.join("w231a_location.js");
        std::fs::write(&script_path, script).unwrap();

        let opts = WorkerOptions {
            name: Some("w231a-worker".to_string()),
            ..Default::default()
        };
        let url = format!("file://{}", script_path.display());
        let (handle, _runtime) = spawn_worker(&url, Some(opts)).unwrap();
        let resp = handle.wait(Some(Duration::from_secs(10))).unwrap();
        assert_eq!(resp["href"], url);
        assert_eq!(resp["pathname"], script_path.display().to_string());
        assert_eq!(resp["name"], "w231a-worker");
        assert_eq!(resp["str"], url);
        handle.terminate();
    }

    /// A ServiceWorker global scope installs registration/clients/
    /// skipWaiting/ExtendableEvent/FetchEvent, and install + activate fire
    /// automatically after the script evaluates (in order).
    #[test]
    fn service_worker_global_scope_and_lifecycle() {
        let script = r#"
            self.addEventListener('install', function(e) {
                self.postMessage({ ev: 'install', isExtendable: e instanceof ExtendableEvent });
            });
            self.addEventListener('activate', function(e) {
                self.postMessage({ ev: 'activate', isExtendable: e instanceof ExtendableEvent });
            });
            self.postMessage({
                ev: 'script',
                hasSkipWaiting: typeof self.skipWaiting === 'function',
                hasClaim: typeof self.clients === 'object' && typeof self.clients.claim === 'function',
                hasMatchAll: typeof self.clients === 'object' && typeof self.clients.matchAll === 'function',
                hasRegistration: !!self.registration && typeof self.registration.scope === 'string',
                scope: self.registration && self.registration.scope,
                hasExtendableEvent: typeof self.ExtendableEvent === 'function',
                hasFetchEvent: typeof self.FetchEvent === 'function',
                hasHeaders: typeof self.Headers === 'function',
                hasResponse: typeof self.Response === 'function',
            });
        "#;
        let temp_dir = std::env::temp_dir();
        let script_path = temp_dir.join("w231a_sw.js");
        std::fs::write(&script_path, script).unwrap();
        let url = format!("file://{}", script_path.display());

        let opts = WorkerOptions {
            kind: WorkerKind::Service,
            ..Default::default()
        };
        let (handle, _runtime) = spawn_worker(&url, Some(opts)).unwrap();

        // The script's own postMessage arrives first (script evaluates before
        // install/activate are dispatched).
        let first = handle.wait(Some(Duration::from_secs(10))).unwrap();
        assert_eq!(first["ev"], "script");
        assert_eq!(first["hasSkipWaiting"], true);
        assert_eq!(first["hasClaim"], true);
        assert_eq!(first["hasMatchAll"], true);
        assert_eq!(first["hasRegistration"], true);
        assert_eq!(first["hasExtendableEvent"], true);
        assert_eq!(first["hasFetchEvent"], true);
        assert_eq!(first["hasHeaders"], true);
        assert_eq!(first["hasResponse"], true);
        // Scope is the directory of the script URL.
        let expected_scope = format!("file://{}/", temp_dir.display());
        assert_eq!(first["scope"], expected_scope);

        let install = handle.wait(Some(Duration::from_secs(10))).unwrap();
        assert_eq!(install["ev"], "install");
        assert_eq!(install["isExtendable"], true);
        let activate = handle.wait(Some(Duration::from_secs(10))).unwrap();
        assert_eq!(activate["ev"], "activate");
        assert_eq!(activate["isExtendable"], true);

        handle.terminate();
    }

    /// skipWaiting() and clients.claim() resolve; openWindow rejects.
    #[test]
    fn service_worker_clients_and_skip_waiting() {
        let script = r#"
            Promise.all([
                self.skipWaiting().then(function() { return 'skipWaiting:ok'; }),
                self.clients.claim().then(function() { return 'claim:ok'; }),
                self.clients.matchAll().then(function(c) { return 'matchAll:' + c.length; }),
                self.clients.openWindow('https://example.com/').then(
                    function() { return 'openWindow:resolved'; },
                    function(e) { return 'openWindow:rejected:' + e.constructor.name; }
                ),
            ]).then(function(results) {
                self.postMessage({ results: results });
            });
        "#;
        let temp_dir = std::env::temp_dir();
        let script_path = temp_dir.join("w231a_sw_clients.js");
        std::fs::write(&script_path, script).unwrap();
        let url = format!("file://{}", script_path.display());

        let opts = WorkerOptions {
            kind: WorkerKind::Service,
            ..Default::default()
        };
        let (handle, _runtime) = spawn_worker(&url, Some(opts)).unwrap();
        let resp = handle.wait(Some(Duration::from_secs(10))).unwrap();
        let results: Vec<&str> = resp["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert!(results.contains(&"skipWaiting:ok"), "results: {:?}", results);
        assert!(results.contains(&"claim:ok"), "results: {:?}", results);
        assert!(results.contains(&"matchAll:0"), "results: {:?}", results);
        assert!(
            results.iter().any(|r| r.starts_with("openWindow:rejected:")),
            "results: {:?}",
            results
        );

        handle.terminate();
    }

    /// A fetch event dispatched by the host is answered via respondWith().
    #[test]
    fn service_worker_fetch_event_respond_with() {
        let script = r#"
            self.addEventListener('fetch', function(e) {
                e.respondWith(new Response('sw-body', {
                    status: 201,
                    statusText: 'Created',
                    headers: { 'x-sw': 'yes' },
                }));
            });
        "#;
        let temp_dir = std::env::temp_dir();
        let script_path = temp_dir.join("w231a_sw_fetch.js");
        std::fs::write(&script_path, script).unwrap();
        let url = format!("file://{}", script_path.display());

        let opts = WorkerOptions {
            kind: WorkerKind::Service,
            ..Default::default()
        };
        let (handle, _runtime) = spawn_worker(&url, Some(opts)).unwrap();
        // Give the worker a moment to evaluate the script + fire install/activate.
        std::thread::sleep(Duration::from_millis(200));

        let resp = handle
            .dispatch_fetch_event(
                serde_json::json!({
                    "url": "https://example.com/api",
                    "method": "GET",
                    "headers": { "accept": "*/*" },
                }),
                Duration::from_secs(10),
            )
            .expect("fetch event must be answered");
        assert_eq!(resp["responded"], true);
        assert_eq!(resp["status"], 201);
        assert_eq!(resp["statusText"], "Created");
        assert_eq!(resp["headers"]["x-sw"], "yes");
        assert_eq!(resp["body"], "sw-body");

        handle.terminate();
    }

    /// A fetch event with no respondWith() listener reports responded=false
    /// (the fetch falls through to the network).
    #[test]
    fn service_worker_fetch_event_no_listener() {
        let script = "// no fetch listener registered\n";
        let temp_dir = std::env::temp_dir();
        let script_path = temp_dir.join("w231a_sw_fetch_none.js");
        std::fs::write(&script_path, script).unwrap();
        let url = format!("file://{}", script_path.display());

        let opts = WorkerOptions {
            kind: WorkerKind::Service,
            ..Default::default()
        };
        let (handle, _runtime) = spawn_worker(&url, Some(opts)).unwrap();
        std::thread::sleep(Duration::from_millis(200));

        let resp = handle
            .dispatch_fetch_event(
                serde_json::json!({ "url": "https://example.com/", "method": "GET" }),
                Duration::from_secs(10),
            )
            .expect("fetch event must be answered");
        assert_eq!(resp["responded"], false);

        handle.terminate();
    }

    /// respondWith() with a rejected promise surfaces the error.
    #[test]
    fn service_worker_fetch_event_rejected() {
        let script = r#"
            self.addEventListener('fetch', function(e) {
                e.respondWith(Promise.reject(new Error('sw-boom')));
            });
        "#;
        let temp_dir = std::env::temp_dir();
        let script_path = temp_dir.join("w231a_sw_fetch_reject.js");
        std::fs::write(&script_path, script).unwrap();
        let url = format!("file://{}", script_path.display());

        let opts = WorkerOptions {
            kind: WorkerKind::Service,
            ..Default::default()
        };
        let (handle, _runtime) = spawn_worker(&url, Some(opts)).unwrap();
        std::thread::sleep(Duration::from_millis(200));

        let resp = handle
            .dispatch_fetch_event(
                serde_json::json!({ "url": "https://example.com/", "method": "GET" }),
                Duration::from_secs(10),
            )
            .expect("fetch event must be answered");
        assert_eq!(resp["responded"], true);
        assert!(
            resp["error"].as_str().unwrap_or("").contains("sw-boom"),
            "expected the rejection message, got: {}",
            resp
        );

        handle.terminate();
    }

    /// A shared worker port supports multiple listeners via the trampoline.
    #[test]
    fn shared_worker_port_multiple_listeners() {
        let script = r#"
            self.onconnect = function(e) {
                var port = self.__kyvelix_shared_worker_get_port();
                port.addEventListener('message', function(e) {
                    port.postMessage({listener: 'a', data: e.data});
                });
                port.addEventListener('message', function(e) {
                    port.postMessage({listener: 'b', data: e.data});
                });
            };
        "#;
        let temp_dir = std::env::temp_dir();
        let script_path = temp_dir.join("w231a_sw_port_listeners.js");
        std::fs::write(&script_path, script).unwrap();
        let url = format!("file://{}", script_path.display());
        let origin = "https://w231a-ports.example";

        let client = connect_shared_worker(origin, &url, None).unwrap();
        let port = client.port();
        port.post_message(serde_json::json!({"ping": 1}));

        let mut seen = Vec::new();
        for _ in 0..2 {
            let msg = wait_port_msg(port, Duration::from_secs(10)).expect("port message");
            seen.push(msg["listener"].as_str().unwrap_or("?").to_string());
        }
        seen.sort();
        assert_eq!(seen, vec!["a".to_string(), "b".to_string()]);

        client.close();
    }
}