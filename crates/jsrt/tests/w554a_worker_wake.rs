//! KYVELIX-W554A — worker WaitSignal wake coverage tests (crates/jsrt only).
//! Every wake source must resolve/abort bounded worker waits promptly:
//! host postMessage, connect+port message, terminate, self.close, last-handle
//! drop, async-host completion + timed async-host deadlines. Timeout
//! semantics stay intact. Uses script_source only (no repo temp files).

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use jsrt::async_host::{AsyncCall, AsyncHostCalls};
use jsrt::workers::{MessagePort, WorkerKind, WorkerOptions};
use serde_json::json;

fn wait_until(mut pred: impl FnMut() -> bool, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if pred() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn worker_thread_count() -> usize {
    let Ok(tasks) = std::fs::read_dir("/proc/self/task") else {
        return 0;
    };
    let mut n = 0;
    for entry in tasks.flatten() {
        let comm = std::fs::read_to_string(entry.path().join("comm")).unwrap_or_default();
        if comm.trim().starts_with("kyvelix-worker") {
            n += 1;
        }
    }
    n
}

#[test]
fn w554a_host_post_resolves_sw_wait_promptly() {
    let script = r#"
        self.onmessage = function(ev) {
            var r = self.__resolver;
            if (r) { self.__resolver = null; r(new Response('host:' + ev.data)); }
        };
        self.addEventListener('fetch', function(e) {
            e.respondWith(new Promise(function(resolve) {
                self.__resolver = resolve;
                self.postMessage({ ev: 'waiting' });
            }));
        });
    "#;
    let opts = WorkerOptions {
        kind: WorkerKind::Service,
        script_source: Some(script.to_string()),
        ..WorkerOptions::default()
    };
    let (handle, _rt) = jsrt::spawn_worker("data:text/javascript,", Some(opts)).expect("spawn");
    let h2 = handle.clone();
    let dispatch = std::thread::spawn(move || {
        h2.dispatch_fetch_event(
            json!({"url": "https://example.com/a", "method": "GET"}),
            Duration::from_secs(3),
        )
    });
    let waiting = handle.wait(Some(Duration::from_secs(5))).expect("worker ready");
    assert_eq!(waiting["ev"], "waiting");
    std::thread::sleep(Duration::from_millis(30));
    let t = Instant::now();
    handle.post(json!("go"));
    let resp = dispatch.join().unwrap().expect("fetch event answered");
    let elapsed = t.elapsed();
    assert_eq!(resp["responded"], true);
    assert_eq!(resp["body"], "host:go");
    assert!(
        elapsed < Duration::from_millis(500),
        "host post must resolve the waiter promptly, took {:?}",
        elapsed
    );
    handle.terminate();
    assert!(handle.wait_terminated(Duration::from_secs(2)));
}

#[test]
fn w554a_connect_and_port_message_resolve_sw_wait_promptly() {
    let script = r#"
        self.__resolver = null;
        self.addEventListener('fetch', function(e) {
            e.respondWith(new Promise(function(resolve) {
                self.__resolver = resolve;
                self.postMessage({ ev: 'waiting' });
            }));
        });
        self.onconnect = function() {
            var p = self.__kyvelix_shared_worker_get_port();
            p.onmessage = function(m) {
                var r = self.__resolver;
                if (r) { self.__resolver = null; r(new Response('port:' + m.data)); }
            };
            p.start();
        };
    "#;
    let opts = WorkerOptions {
        kind: WorkerKind::Service,
        script_source: Some(script.to_string()),
        ..WorkerOptions::default()
    };
    let (handle, _rt) = jsrt::spawn_worker("data:text/javascript,", Some(opts)).expect("spawn");
    let h2 = handle.clone();
    let dispatch = std::thread::spawn(move || {
        h2.dispatch_fetch_event(
            json!({"url": "https://example.com/p", "method": "GET"}),
            Duration::from_secs(3),
        )
    });
    let waiting = handle.wait(Some(Duration::from_secs(5))).expect("worker ready");
    assert_eq!(waiting["ev"], "waiting");
    std::thread::sleep(Duration::from_millis(30));
    let (client_port, worker_port) = MessagePort::new_entangled();
    let t = Instant::now();
    handle.connect(worker_port);
    client_port.post_message(json!("go2"));
    let resp = dispatch.join().unwrap().expect("fetch event answered");
    let elapsed = t.elapsed();
    assert_eq!(resp["responded"], true);
    assert_eq!(resp["body"], "port:go2");
    assert!(
        elapsed < Duration::from_millis(500),
        "connect+port message must resolve the waiter promptly, took {:?}",
        elapsed
    );
    handle.terminate();
    assert!(handle.wait_terminated(Duration::from_secs(2)));
}

#[test]
fn w554a_terminate_aborts_fetch_wait_promptly() {
    let script = r#"
        self.addEventListener('fetch', function(e) {
            e.respondWith(new Promise(function() {
                self.postMessage({ ev: 'waiting' });
            }));
        });
    "#;
    let opts = WorkerOptions {
        kind: WorkerKind::Service,
        script_source: Some(script.to_string()),
        ..WorkerOptions::default()
    };
    let (handle, _rt) = jsrt::spawn_worker("data:text/javascript,", Some(opts)).expect("spawn");
    let h2 = handle.clone();
    let dispatch = std::thread::spawn(move || {
        h2.dispatch_fetch_event(
            json!({"url": "https://example.com/t", "method": "GET"}),
            Duration::from_secs(3),
        )
    });
    let waiting = handle.wait(Some(Duration::from_secs(5))).expect("worker ready");
    assert_eq!(waiting["ev"], "waiting");
    std::thread::sleep(Duration::from_millis(30));
    let t = Instant::now();
    handle.terminate();
    let resp = dispatch.join().unwrap().expect("terminate must answer promptly");
    let join_ms = t.elapsed();
    assert_eq!(resp["responded"], true);
    assert!(join_ms < Duration::from_millis(500), "terminate wake took {:?}", join_ms);
    let t2 = Instant::now();
    assert!(handle.wait_terminated(Duration::from_millis(500)));
    assert!(t2.elapsed() < Duration::from_millis(500));
}

#[test]
fn w554a_self_close_aborts_fetch_wait_promptly() {
    let script = r#"
        self.addEventListener('fetch', function(e) {
            e.respondWith(new Promise(function() {}));
            self.postMessage({ ev: 'waiting' });
        });
        self.onmessage = function() { self.close(); };
    "#;
    let opts = WorkerOptions {
        kind: WorkerKind::Service,
        script_source: Some(script.to_string()),
        ..WorkerOptions::default()
    };
    let (handle, _rt) = jsrt::spawn_worker("data:text/javascript,", Some(opts)).expect("spawn");
    let h2 = handle.clone();
    let dispatch = std::thread::spawn(move || {
        h2.dispatch_fetch_event(
            json!({"url": "https://example.com/c", "method": "GET"}),
            Duration::from_secs(3),
        )
    });
    let waiting = handle.wait(Some(Duration::from_secs(5))).expect("worker ready");
    assert_eq!(waiting["ev"], "waiting");
    std::thread::sleep(Duration::from_millis(30));
    let t = Instant::now();
    handle.post(json!("close-now"));
    let resp = dispatch.join().unwrap().expect("self.close must answer promptly");
    assert_eq!(resp["responded"], true);
    assert!(
        t.elapsed() < Duration::from_millis(500),
        "self.close wake took {:?}",
        t.elapsed()
    );
    assert!(handle.wait_terminated(Duration::from_millis(500)));
}

#[test]
fn w554a_drop_handle_aborts_wait_promptly() {
    // Wait until no stale worker threads from earlier tests remain.
    let _ = wait_until(|| worker_thread_count() == 0, Duration::from_secs(1));
    let baseline = worker_thread_count();
    let script = r#"
        self.addEventListener('fetch', function(e) {
            e.respondWith(new Promise(function() {}));
        });
    "#;
    let opts = WorkerOptions {
        kind: WorkerKind::Service,
        script_source: Some(script.to_string()),
        ..WorkerOptions::default()
    };
    let (handle, _rt) = jsrt::spawn_worker("data:text/javascript,", Some(opts)).expect("spawn");
    assert!(wait_until(|| worker_thread_count() > baseline, Duration::from_secs(2)));
    std::thread::sleep(Duration::from_millis(80));
    // Host timeout returns while the worker is still in its 10s settle wait.
    let resp = handle.dispatch_fetch_event(
        json!({"url": "https://example.com/d", "method": "GET"}),
        Duration::from_millis(50),
    );
    assert!(resp.is_none(), "host timeout must return None");
    drop(handle); // last handle -> HostLifetime closes WaitSignal
    assert!(
        wait_until(|| worker_thread_count() <= baseline, Duration::from_millis(800)),
        "ownerless worker must exit promptly instead of sleeping to deadline"
    );
}

#[test]
fn w554a_timeout_semantics_preserved() {
    let script = r#"
        self.addEventListener('fetch', function(e) {
            e.respondWith(new Promise(function() {}));
        });
    "#;
    let opts = WorkerOptions {
        kind: WorkerKind::Service,
        script_source: Some(script.to_string()),
        ..WorkerOptions::default()
    };
    let (handle, _rt) = jsrt::spawn_worker("data:text/javascript,", Some(opts)).expect("spawn");
    std::thread::sleep(Duration::from_millis(100));
    let t = Instant::now();
    let resp = handle.dispatch_fetch_event(
        json!({"url": "https://example.com/timeout", "method": "GET"}),
        Duration::from_millis(120),
    );
    let elapsed = t.elapsed();
    assert!(resp.is_none(), "host timeout must still return None");
    assert!(elapsed >= Duration::from_millis(100), "timed out too early: {:?}", elapsed);
    assert!(elapsed < Duration::from_millis(800), "timeout overshot: {:?}", elapsed);
    // Terminating afterwards still aborts the internal 10s wait promptly.
    let t2 = Instant::now();
    handle.terminate();
    assert!(handle.wait_terminated(Duration::from_millis(500)));
    assert!(t2.elapsed() < Duration::from_millis(500));
}

#[test]
fn w554a_async_host_completion_resolves_sw_wait_promptly() {
    let calls = AsyncHostCalls::new();
    let held: Arc<Mutex<Vec<AsyncCall>>> = Arc::new(Mutex::new(Vec::new()));
    let held2 = held.clone();
    calls.register_handler("slow", move |call, _args| {
        held2.lock().unwrap().push(call);
        Ok(())
    });
    let script = r#"
        var A = globalThis[Symbol.for('kyvelix.internal')].__kyvelix_async;
        self.addEventListener('fetch', function(e) {
            e.respondWith(A.call('slow', [1]).then(function(v) {
                return new Response('async:' + v);
            }));
        });
    "#;
    let opts = WorkerOptions {
        kind: WorkerKind::Service,
        script_source: Some(script.to_string()),
        async_host_calls: Some(calls.clone()),
        ..WorkerOptions::default()
    };
    let (handle, _rt) = jsrt::spawn_worker("data:text/javascript,", Some(opts)).expect("spawn");
    let h2 = handle.clone();
    let dispatch = std::thread::spawn(move || {
        h2.dispatch_fetch_event(
            json!({"url": "https://example.com/async", "method": "GET"}),
            Duration::from_secs(3),
        )
    });
    assert!(
        wait_until(|| !held.lock().unwrap().is_empty(), Duration::from_secs(5)),
        "worker never submitted the async host call"
    );
    std::thread::sleep(Duration::from_millis(30));
    let t = Instant::now();
    let completed = held.lock().unwrap().pop().map(|c| c.complete(json!("done"))).unwrap_or(false);
    assert!(completed);
    let resp = dispatch.join().unwrap().expect("fetch event answered");
    let elapsed = t.elapsed();
    assert_eq!(resp["responded"], true);
    assert_eq!(resp["body"], "async:done");
    assert!(
        elapsed < Duration::from_millis(500),
        "async completion must wake the waiter promptly, took {:?}",
        elapsed
    );
    handle.terminate();
    assert!(handle.wait_terminated(Duration::from_secs(2)));
}

#[test]
fn w554a_async_host_deadline_wakes_waiter_promptly() {
    let calls = AsyncHostCalls::new();
    let held: Arc<Mutex<Vec<AsyncCall>>> = Arc::new(Mutex::new(Vec::new()));
    let held2 = held.clone();
    calls.register_handler("hang", move |call, _args| {
        held2.lock().unwrap().push(call);
        Ok(())
    });
    let script = r#"
        var A = globalThis[Symbol.for('kyvelix.internal')].__kyvelix_async;
        self.addEventListener('fetch', function(e) {
            e.respondWith(A.callWithId('hang', [], 60).promise.then(
                function() { return new Response('unexpected'); },
                function(err) { return new Response('timeout:' + err.code); }
            ));
        });
    "#;
    let opts = WorkerOptions {
        kind: WorkerKind::Service,
        script_source: Some(script.to_string()),
        async_host_calls: Some(calls.clone()),
        ..WorkerOptions::default()
    };
    let (handle, _rt) = jsrt::spawn_worker("data:text/javascript,", Some(opts)).expect("spawn");
    std::thread::sleep(Duration::from_millis(80));
    let t = Instant::now();
    let resp = handle
        .dispatch_fetch_event(
            json!({"url": "https://example.com/adeadline", "method": "GET"}),
            Duration::from_secs(2),
        )
        .expect("deadline must settle the wait promptly");
    let elapsed = t.elapsed();
    assert_eq!(resp["responded"], true);
    assert_eq!(resp["body"], "timeout:timeout");
    assert!(
        elapsed >= Duration::from_millis(40) && elapsed < Duration::from_millis(800),
        "deadline wake off: {:?}",
        elapsed
    );
    handle.terminate();
    assert!(handle.wait_terminated(Duration::from_secs(2)));
}

#[test]
fn w554a_async_host_wake_hook_all_completion_paths() {
    let calls = AsyncHostCalls::new();
    let count = Arc::new(AtomicUsize::new(0));
    let c2 = count.clone();
    calls.set_wake_hook(move || {
        c2.fetch_add(1, Ordering::SeqCst);
    });
    let held: Arc<Mutex<Vec<AsyncCall>>> = Arc::new(Mutex::new(Vec::new()));
    let held2 = held.clone();
    calls.register_handler("hold", move |call, _args| {
        held2.lock().unwrap().push(call);
        Ok(())
    });
    let submit = |calls: &AsyncHostCalls| {
        let id = calls.submit("hold", &[], 0).expect("submit");
        let call = held.lock().unwrap().pop().expect("held call");
        (id, call)
    };
    let (_id1, call1) = submit(&calls);
    assert_eq!(count.load(Ordering::SeqCst), 0);
    assert!(call1.complete(json!(1)));
    assert_eq!(count.load(Ordering::SeqCst), 1, "complete notifies");
    assert!(!call1.complete(json!(2)));
    assert_eq!(count.load(Ordering::SeqCst), 1, "failed complete must not notify again");

    let (_id2, call2) = submit(&calls);
    assert!(call2.fail("boom"));
    assert_eq!(count.load(Ordering::SeqCst), 2, "fail notifies");

    let (id3, _call3) = submit(&calls);
    assert!(calls.cancel(id3));
    assert_eq!(count.load(Ordering::SeqCst), 3, "cancel notifies");

    let (_id4, _call4) = submit(&calls);
    assert_eq!(calls.cancel_all(), 1);
    assert_eq!(count.load(Ordering::SeqCst), 4, "cancel_all notifies");

    calls.clear_wake_hook();
    let (_id5, call5) = submit(&calls);
    assert!(call5.complete(json!(5)));
    assert_eq!(count.load(Ordering::SeqCst), 4, "cleared hook must not fire");
}
