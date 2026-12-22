//! KYVELIX-W554A — worker WaitSignal wake coverage measurements.
//! Host post / port post / terminate abort / timeout semantics, plus
//! async-host completion wake (after fix). Uses script_source only; no repo
//! temp files.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use jsrt::async_host::AsyncHostCalls;
use jsrt::workers::{MessagePort, WorkerKind, WorkerOptions};
use serde_json::json;

fn worker_thread_stats() -> Option<(u64, u64)> {
    let tasks = std::fs::read_dir("/proc/self/task").ok()?;
    for entry in tasks.flatten() {
        let path = entry.path();
        let comm = std::fs::read_to_string(path.join("comm")).unwrap_or_default();
        if !comm.trim().starts_with("kyvelix-worker") {
            continue;
        }
        let status = std::fs::read_to_string(path.join("status")).ok()?;
        let mut vol = 0u64;
        let mut nonvol = 0u64;
        for line in status.lines() {
            if let Some(v) = line.strip_prefix("voluntary_ctxt_switches:") {
                vol = v.trim().parse().unwrap_or(0);
            } else if let Some(v) = line.strip_prefix("nonvoluntary_ctxt_switches:") {
                nonvol = v.trim().parse().unwrap_or(0);
            }
        }
        return Some((vol, nonvol));
    }
    None
}

fn host_wake_case() -> String {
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
    // Wait for install+activate drain to finish (worker posts fetch-waiting later).
    let h2 = handle.clone();
    let dispatch = std::thread::spawn(move || {
        h2.dispatch_fetch_event(
            json!({"url": "https://example.com/a", "method": "GET"}),
            Duration::from_secs(2),
        )
    });
    let _waiting = handle.wait(Some(Duration::from_secs(5)));
    std::thread::sleep(Duration::from_millis(30));
    let before = worker_thread_stats();
    let t = Instant::now();
    handle.post(json!("go"));
    let resp = dispatch.join().unwrap();
    let elapsed = t.elapsed();
    let after = worker_thread_stats();
    let (vol, nonvol) = match (before, after) {
        (Some(b), Some(a)) => (a.0.saturating_sub(b.0), a.1.saturating_sub(b.1)),
        _ => (0, 0),
    };
    handle.terminate();
    let _ = handle.wait_terminated(Duration::from_secs(2));
    format!(
        "HOST_WAKE elapsed_ms={:.1} response={} vol={} nonvol={}",
        elapsed.as_secs_f64() * 1000.0,
        resp.map(|r| format!("body={}", r["body"])).unwrap_or_else(|| "None".to_string()),
        vol,
        nonvol
    )
}

fn port_wake_case() -> String {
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
    let (client_port, worker_port) = MessagePort::new_entangled();
    handle.connect(worker_port);
    let deadline = Instant::now() + Duration::from_secs(5);
    while handle.live_port_count() == 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(2));
    }
    let h2 = handle.clone();
    let dispatch = std::thread::spawn(move || {
        h2.dispatch_fetch_event(
            json!({"url": "https://example.com/p", "method": "GET"}),
            Duration::from_secs(2),
        )
    });
    let _waiting = handle.wait(Some(Duration::from_secs(5)));
    std::thread::sleep(Duration::from_millis(30));
    let before = worker_thread_stats();
    let t = Instant::now();
    client_port.post_message(json!("go2"));
    let resp = dispatch.join().unwrap();
    let elapsed = t.elapsed();
    let after = worker_thread_stats();
    let (vol, nonvol) = match (before, after) {
        (Some(b), Some(a)) => (a.0.saturating_sub(b.0), a.1.saturating_sub(b.1)),
        _ => (0, 0),
    };
    handle.terminate();
    let _ = handle.wait_terminated(Duration::from_secs(2));
    format!(
        "PORT_WAKE elapsed_ms={:.1} response={} vol={} nonvol={}",
        elapsed.as_secs_f64() * 1000.0,
        resp.map(|r| format!("body={}", r["body"])).unwrap_or_else(|| "None".to_string()),
        vol,
        nonvol
    )
}

fn terminate_wake_case() -> String {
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
        let t = Instant::now();
        let r = h2.dispatch_fetch_event(
            json!({"url": "https://example.com/t", "method": "GET"}),
            Duration::from_secs(3),
        );
        (t.elapsed(), r)
    });
    let _waiting = handle.wait(Some(Duration::from_secs(5)));
    std::thread::sleep(Duration::from_millis(30));
    let t = Instant::now();
    handle.terminate();
    let (dispatch_elapsed, resp) = dispatch.join().unwrap();
    let join_ms = t.elapsed().as_secs_f64() * 1000.0;
    let tx = Instant::now();
    let term = handle.wait_terminated(Duration::from_millis(500));
    let term_ms = tx.elapsed().as_secs_f64() * 1000.0;
    format!(
        "TERM_WAKE dispatch_ms={:.1} terminate_to_join_ms={:.1} wait_terminated={} in_ms={:.1} response={}",
        dispatch_elapsed.as_secs_f64() * 1000.0,
        join_ms,
        term,
        term_ms,
        resp.map(|r| r.to_string()).unwrap_or_else(|| "None".to_string())
    )
}

fn timeout_semantics_case() -> String {
    let opts = WorkerOptions {
        kind: WorkerKind::Service,
        script_source: Some("self.addEventListener('fetch', function(e) {});".to_string()),
        ..WorkerOptions::default()
    };
    let (handle, _rt) = jsrt::spawn_worker("data:text/javascript,", Some(opts)).expect("spawn");
    std::thread::sleep(Duration::from_millis(100));
    let t = Instant::now();
    let resp = handle
        .dispatch_fetch_event(
            json!({"url": "https://example.com/none", "method": "GET"}),
            Duration::from_secs(3),
        )
        .expect("fetch event answered");
    let elapsed = t.elapsed();
    handle.terminate();
    let _ = handle.wait_terminated(Duration::from_secs(2));
    format!(
        "TIMEOUT_SEMANTICS elapsed_ms={:.1} responded={}",
        elapsed.as_secs_f64() * 1000.0,
        resp["responded"]
    )
}


fn async_host_wake_case() -> String {
    let calls = AsyncHostCalls::new();
    let held: Arc<Mutex<Vec<jsrt::async_host::AsyncCall>>> = Arc::new(Mutex::new(Vec::new()));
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
    std::thread::sleep(Duration::from_millis(100));
    let h2 = handle.clone();
    let dispatch = std::thread::spawn(move || {
        h2.dispatch_fetch_event(
            json!({"url": "https://example.com/async", "method": "GET"}),
            Duration::from_secs(2),
        )
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    while held.lock().unwrap().is_empty() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(2));
    }
    std::thread::sleep(Duration::from_millis(20));
    let before = worker_thread_stats();
    let t = Instant::now();
    let completed = held.lock().unwrap().pop().map(|c| c.complete(json!("done"))).unwrap_or(false);
    let resp = dispatch.join().unwrap();
    let elapsed = t.elapsed();
    let after = worker_thread_stats();
    let (vol, nonvol) = match (before, after) {
        (Some(b), Some(a)) => (a.0.saturating_sub(b.0), a.1.saturating_sub(b.1)),
        _ => (0, 0),
    };
    handle.terminate();
    let _ = handle.wait_terminated(Duration::from_secs(2));
    format!(
        "ASYNC_HOST_WAKE completed={} elapsed_ms={:.1} response={} vol={} nonvol={}",
        completed,
        elapsed.as_secs_f64() * 1000.0,
        resp.map(|r| format!("body={}", r["body"])).unwrap_or_else(|| "None".to_string()),
        vol,
        nonvol
    )
}

fn async_host_timeout_case() -> String {
    let calls = AsyncHostCalls::new();
    let held: Arc<Mutex<Vec<jsrt::async_host::AsyncCall>>> = Arc::new(Mutex::new(Vec::new()));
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
    std::thread::sleep(Duration::from_millis(100));
    let t = Instant::now();
    let resp = handle
        .dispatch_fetch_event(
            json!({"url": "https://example.com/timeout", "method": "GET"}),
            Duration::from_secs(2),
        );
    let elapsed = t.elapsed();
    handle.terminate();
    let _ = handle.wait_terminated(Duration::from_secs(2));
    format!(
        "ASYNC_HOST_TIMEOUT elapsed_ms={:.1} response={}",
        elapsed.as_secs_f64() * 1000.0,
        resp.map(|r| format!("body={}", r["body"])).unwrap_or_else(|| "None".to_string())
    )
}

fn main() {
    println!("{}", host_wake_case());
    println!("{}", port_wake_case());
    println!("{}", terminate_wake_case());
    println!("{}", timeout_semantics_case());
    println!("{}", async_host_wake_case());
    println!("{}", async_host_timeout_case());
}
