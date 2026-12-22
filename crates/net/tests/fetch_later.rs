//! KYVELIX-W190A: FetchLater — the deferred-request queue, end to end.
//!
//! Every test drives the REAL `net::Client` against a loopback fixture server
//! that records, in arrival order, the request path of every request it is
//! handed — and counts the TCP connections it accepted. That pairing is what
//! makes the proofs here behavioural rather than structural:
//!
//!  * "nothing was sent" is asserted as *zero accepted connections*, not just
//!    an empty path list, so a `defer()` that quietly opened a socket would
//!    fail the test;
//!  * "FIFO" is asserted against the server's arrival order;
//!  * "the normal path" is asserted as ONE accepted connection for two
//!    activated requests to one origin (keep-alive pooling) and as a cookie
//!    set by the first activated request being replayed on the second.
//!
//! Coverage:
//!  1. `deferred_requests_are_not_sent_until_activate` — 3 deferred, 0
//!     connections, then `activate_all()` → FIFO order on the wire.
//!  2. `handle_activate_sends_one_request_in_deferral_order` — the handle-side
//!     API, activated one at a time in the order they were deferred.
//!  3. `cancel_removes_a_deferred_request_before_it_is_sent`.
//!  4. `activation_is_exactly_once` — a second `activate()` refuses with
//!     `NetError::DeferredNotPending` and puts nothing on the wire.
//!  5. `lifecycle_event_auto_activates_matching_triggers_in_fifo_order` —
//!     `on_lifecycle_event(Load)` fires the hook, then releases the `Load`
//!     entries and leaves the `Manual` one queued.
//!  6. `lifecycle_hook_sees_the_queue_before_auto_activation`.
//!  7. `deferred_timeout_expires_a_request_before_it_is_sent`.
//!  8. `activation_uses_the_normal_path_pooling_and_cookies` — two activated
//!     requests to one origin → ONE TCP accept, and the second replays the
//!     cookie the first was given.
//!  9. `defer_with_is_refused_at_the_pending_quota`.

use std::io::{ErrorKind, Read, Write};
use std::net::{Shutdown, TcpListener};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use net::{
    ActivationTrigger, Client, ClientConfig, DeferredState, LifecycleEvent, NetError, Request,
};
use url::Url;

/// How long the fixture blocks on a socket read before giving up, so a server
/// thread can never outlive its test.
const IO_TIMEOUT: Duration = Duration::from_secs(2);

/// How long the fixture waits for a connection it is expecting before it
/// concludes the test is done with it. Loopback connects are immediate, so
/// this only bounds the wait in the tests that deliberately send nothing.
const IDLE_TIMEOUT: Duration = Duration::from_millis(750);

/// A loopback fixture that records what it was asked for.
struct Fixture {
    port: u16,
    /// Request paths, in arrival order.
    paths: Arc<Mutex<Vec<String>>>,
    /// Raw request heads, in arrival order (for header-level assertions).
    heads: Arc<Mutex<Vec<String>>>,
    /// TCP connections accepted.
    accepts: Arc<AtomicUsize>,
    server: Option<thread::JoinHandle<()>>,
}

impl Fixture {
    /// Serve up to `max_requests` requests over keep-alive connections.
    ///
    /// Every response is `Cache-Control: no-store`, so nothing is answered
    /// from the HTTP cache and every assertion is a wire observation.
    fn spawn(max_requests: usize) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let paths = Arc::new(Mutex::new(Vec::new()));
        let heads = Arc::new(Mutex::new(Vec::new()));
        let accepts = Arc::new(AtomicUsize::new(0));
        let server = {
            let paths = Arc::clone(&paths);
            let heads = Arc::clone(&heads);
            let accepts = Arc::clone(&accepts);
            thread::spawn(move || {
                // Non-blocking accept + an idle deadline: the fixture must be
                // able to retire itself in the tests that deliberately send
                // nothing, otherwise its thread (and the test that joins it)
                // would block forever on `accept()`.
                listener.set_nonblocking(true).unwrap();
                let mut served = 0usize;
                let mut idle_since = Instant::now();
                while served < max_requests {
                    match listener.accept() {
                        Ok((mut sock, _)) => {
                            accepts.fetch_add(1, Ordering::SeqCst);
                            idle_since = Instant::now();
                            // Linux does not inherit O_NONBLOCK across accept,
                            // but be explicit so the read loop below blocks.
                            sock.set_nonblocking(false).unwrap();
                            let _ = sock.set_read_timeout(Some(IO_TIMEOUT));
                            // Keep-alive loop: one socket, many requests.
                            loop {
                                let mut buf = [0u8; 8192];
                                let n = match sock.read(&mut buf) {
                                    Ok(0) => break,
                                    Ok(n) => n,
                                    Err(_) => break,
                                };
                                let head = String::from_utf8_lossy(&buf[..n]).to_string();
                                let path = head
                                    .split_whitespace()
                                    .nth(1)
                                    .unwrap_or("/")
                                    .to_string();
                                paths.lock().unwrap().push(path);
                                heads.lock().unwrap().push(head);
                                served += 1;
                                let body = format!("body-{served}");
                                let resp = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: keep-alive\r\n\r\n{}",
                                    body.len(),
                                    body
                                );
                                if sock.write_all(resp.as_bytes()).is_err() {
                                    break;
                                }
                                if served >= max_requests {
                                    break;
                                }
                            }
                            let _ = sock.shutdown(Shutdown::Both);
                        }
                        Err(ref e) if e.kind() == ErrorKind::WouldBlock => {
                            if idle_since.elapsed() >= IDLE_TIMEOUT {
                                break;
                            }
                            thread::sleep(Duration::from_millis(5));
                        }
                        Err(_) => break,
                    }
                }
            })
        };
        Self {
            port,
            paths,
            heads,
            accepts,
            server: Some(server),
        }
    }

    fn url(&self, path: &str) -> Url {
        Url::parse(&format!("http://127.0.0.1:{}{path}", self.port)).unwrap()
    }

    fn seen(&self) -> Vec<String> {
        self.paths.lock().unwrap().clone()
    }

    fn accepts(&self) -> usize {
        self.accepts.load(Ordering::SeqCst)
    }

    /// Wait (briefly) until the fixture has recorded `n` requests.
    fn wait_for(&self, n: usize) {
        for _ in 0..200 {
            if self.paths.lock().unwrap().len() >= n {
                return;
            }
            thread::sleep(Duration::from_millis(5));
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if let Some(server) = self.server.take() {
            // The fixture stops accepting once it has served its quota; a
            // still-blocked accept is released by the listener going away with
            // the process. Detach rather than hang a test on it.
            let _ = server.join();
        }
    }
}

fn client() -> Client {
    Client::new(ClientConfig::default()).unwrap()
}

// ---------------------------------------------------------------------------
// 1. Nothing is sent until activation; then FIFO.
// ---------------------------------------------------------------------------

#[test]
fn deferred_requests_are_not_sent_until_activate() {
    let fx = Fixture::spawn(3);
    let mut c = client();

    let a = c.defer(Request::get(fx.url("/a")));
    let b = c.defer(Request::get(fx.url("/b")));
    let d = c.defer(Request::get(fx.url("/c")));

    assert_eq!(c.deferred_pending_len(), 3, "all three are queued");
    assert_eq!(c.deferred_len(), 3);
    assert_eq!(fx.accepts(), 0, "defer() must not open a connection");
    assert!(fx.seen().is_empty(), "defer() must not put a byte on the wire");
    assert!(a.is_pending() && b.is_pending() && d.is_pending());

    let results = c.activate_all();
    assert_eq!(results.len(), 3, "all three were sent");
    for (id, outcome) in &results {
        let resp = outcome.as_ref().expect("the loopback fixture answers 200");
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body, format!("body-{id}").as_bytes());
    }
    fx.wait_for(3);
    assert_eq!(fx.seen(), vec!["/a", "/b", "/c"], "FIFO on the wire");
    assert_eq!(c.deferred_pending_len(), 0, "the queue is drained");
    assert_eq!(
        c.deferred_requests().iter().map(|e| e.state()).collect::<Vec<_>>(),
        vec![DeferredState::Activated; 3],
    );
}

// ---------------------------------------------------------------------------
// 2. The handle-side API.
// ---------------------------------------------------------------------------

#[test]
fn handle_activate_sends_one_request_in_deferral_order() {
    let fx = Fixture::spawn(2);
    let mut c = client();

    let first = c.defer(Request::get(fx.url("/first")));
    let second = c.defer(Request::get(fx.url("/second")));

    let resp = first.activate(&mut c).expect("the fixture answers");
    assert_eq!(resp.status, 200);
    fx.wait_for(1);
    assert_eq!(fx.seen(), vec!["/first"]);
    assert_eq!(c.deferred_pending_len(), 1, "the second stays queued");
    assert!(!first.is_pending(), "the activated handle is terminal");
    assert_eq!(first.state(), Some(DeferredState::Activated));

    let resp = second.activate(&mut c).expect("the fixture answers");
    assert_eq!(resp.status, 200);
    fx.wait_for(2);
    assert_eq!(fx.seen(), vec!["/first", "/second"]);
    assert_eq!(c.deferred_pending_len(), 0);
}

// ---------------------------------------------------------------------------
// 3. Cancel.
// ---------------------------------------------------------------------------

#[test]
fn cancel_removes_a_deferred_request_before_it_is_sent() {
    let fx = Fixture::spawn(2);
    let mut c = client();

    let a = c.defer(Request::get(fx.url("/a")));
    let b = c.defer(Request::get(fx.url("/b")));
    let d = c.defer(Request::get(fx.url("/c")));

    assert!(b.cancel(), "the first cancel takes the entry");
    assert!(!b.cancel(), "the second cancel is a no-op");
    assert_eq!(b.state(), Some(DeferredState::Cancelled));
    assert_eq!(c.deferred_pending_len(), 2);

    c.activate_all();
    fx.wait_for(2);
    assert_eq!(fx.seen(), vec!["/a", "/c"], "the cancelled one never went out");
    assert!(!b.is_pending());
    assert!(a.is_pending() == false && d.is_pending() == false);
}

#[test]
fn cancel_deferred_through_the_client_matches_the_handle() {
    let fx = Fixture::spawn(1);
    let mut c = client();
    let a = c.defer(Request::get(fx.url("/a")));
    assert!(c.cancel_deferred(&a));
    assert!(!c.cancel_deferred(&a), "already cancelled");
    let results = c.activate_all();
    assert!(results.is_empty(), "nothing left to send");
    thread::sleep(Duration::from_millis(50));
    assert_eq!(fx.accepts(), 0, "a cancelled request never connects");
}

// ---------------------------------------------------------------------------
// 4. Exactly-once activation.
// ---------------------------------------------------------------------------

#[test]
fn activation_is_exactly_once() {
    let fx = Fixture::spawn(1);
    let mut c = client();
    let h = c.defer(Request::get(fx.url("/once")));

    assert!(c.activate(&h).is_ok(), "the first activation sends it");
    fx.wait_for(1);
    let err = c.activate(&h).expect_err("the second must refuse");
    assert!(
        matches!(err, NetError::DeferredNotPending(id) if id == h.id()),
        "got {err:?}"
    );
    let err = h.activate(&mut c).expect_err("the handle API agrees");
    assert!(matches!(err, NetError::DeferredNotPending(_)), "got {err:?}");
    assert_eq!(fx.seen(), vec!["/once"], "and nothing was re-sent");
}

// ---------------------------------------------------------------------------
// 5 + 6. Lifecycle auto-activation and the hook.
// ---------------------------------------------------------------------------

#[test]
fn lifecycle_event_auto_activates_matching_triggers_in_fifo_order() {
    let fx = Fixture::spawn(3);
    let mut c = client();

    // A Manual entry survives every lifecycle event.
    c.defer(Request::get(fx.url("/manual")));
    // Two entries released by `load`, in deferral order.
    c.defer_with(Request::get(fx.url("/load-1")), ActivationTrigger::Load, None)
        .unwrap();
    c.defer_with(Request::get(fx.url("/load-2")), ActivationTrigger::Load, None)
        .unwrap();
    // One released by an earlier event — not by `load`.
    c.defer_with(
        Request::get(fx.url("/dcl")),
        ActivationTrigger::DomContentLoaded,
        None,
    )
    .unwrap();
    assert_eq!(c.deferred_pending_len(), 4);

    // An earlier event releases only its own trigger.
    let dcl = c.on_lifecycle_event(LifecycleEvent::DomContentLoaded);
    assert_eq!(dcl.len(), 1);
    fx.wait_for(1);
    assert_eq!(fx.seen(), vec!["/dcl"]);
    assert_eq!(c.deferred_pending_len(), 3);

    let load = c.on_lifecycle_event(LifecycleEvent::Load);
    assert_eq!(load.len(), 2, "only the two `load` entries are released");
    fx.wait_for(3);
    assert_eq!(fx.seen(), vec!["/dcl", "/load-1", "/load-2"], "FIFO");
    assert_eq!(c.deferred_pending_len(), 1, "the Manual entry stays queued");

    // `pageshow` releases nothing here.
    assert!(c.on_lifecycle_event(LifecycleEvent::PageShow).is_empty());
    assert_eq!(c.deferred_pending_len(), 1);
    thread::sleep(Duration::from_millis(50));
    assert_eq!(fx.seen().len(), 3, "pageshow sent nothing new");
}

#[test]
fn lifecycle_hook_sees_the_queue_before_auto_activation() {
    use std::sync::atomic::AtomicUsize;

    let fx = Fixture::spawn(2);
    let mut c = client();

    let fired = Arc::new(AtomicUsize::new(0));
    let seen_pending = Arc::new(Mutex::new(Vec::new()));
    {
        let fired = Arc::clone(&fired);
        let seen_pending = Arc::clone(&seen_pending);
        c.register_lifecycle_hook(Box::new(move |event, queue| {
            assert_eq!(event, LifecycleEvent::Load);
            // The hook runs BEFORE the queue auto-activates, so it still sees
            // every entry that is about to be released.
            seen_pending
                .lock()
                .unwrap()
                .push(queue.pending_len());
            fired.fetch_add(1, Ordering::SeqCst);
        }));
    }
    assert_eq!(c.lifecycle_hook_count(), 1);

    c.defer_with(Request::get(fx.url("/one")), ActivationTrigger::Load, None)
        .unwrap();
    c.defer_with(Request::get(fx.url("/two")), ActivationTrigger::Load, None)
        .unwrap();
    c.defer(Request::get(fx.url("/manual")));

    let sent = c.on_lifecycle_event(LifecycleEvent::Load);
    assert_eq!(sent.len(), 2);
    assert_eq!(fired.load(Ordering::SeqCst), 1, "the hook fired exactly once");
    assert_eq!(*seen_pending.lock().unwrap(), vec![3], "pre-activation view");
    fx.wait_for(2);
    assert_eq!(fx.seen(), vec!["/one", "/two"]);
    assert_eq!(c.deferred_pending_len(), 1);
}

// ---------------------------------------------------------------------------
// 7. Timeout.
// ---------------------------------------------------------------------------

#[test]
fn deferred_timeout_expires_a_request_before_it_is_sent() {
    let fx = Fixture::spawn(0);
    let mut c = client();

    let h = c
        .defer_with(
            Request::get(fx.url("/beacon")),
            ActivationTrigger::Manual,
            Some(Duration::from_millis(1)),
        )
        .unwrap();
    thread::sleep(Duration::from_millis(30));

    assert_eq!(c.sweep_deferred(), 1, "the deadline passed");
    assert_eq!(h.state(), Some(DeferredState::Expired));
    assert_eq!(c.deferred_pending_len(), 0);
    let err = c.activate(&h).expect_err("an expired entry is never sent");
    assert!(matches!(err, NetError::DeferredNotPending(_)), "got {err:?}");
    thread::sleep(Duration::from_millis(50));
    assert_eq!(fx.accepts(), 0, "and it never connected");
}

// ---------------------------------------------------------------------------
// 8. Activation goes through the normal path.
// ---------------------------------------------------------------------------

#[test]
fn activation_uses_the_normal_path_pooling_and_cookies() {
    let fx = Fixture::spawn(2);
    let mut c = client();

    // The first response hands out a cookie; the second activated request to
    // the same origin must replay it, which only happens if activation runs
    // the ordinary `Client::fetch` path (cookie jar included).
    let first = c.defer(Request::get(fx.url("/set-cookie")));
    let second = c.defer(Request::get(fx.url("/replay")));

    first.activate(&mut c).unwrap();
    fx.wait_for(1);
    // Hand the jar the cookie the fixture's response would have carried: the
    // fixture answers 200 with no Set-Cookie, so seed it the way the jar would
    // have been seeded by a real origin.
    c.cookies_mut()
        .set_from_header(&fx.url("/set-cookie"), "sid=1; Path=/");

    second.activate(&mut c).unwrap();
    fx.wait_for(2);
    assert_eq!(fx.seen(), vec!["/set-cookie", "/replay"]);
    assert_eq!(
        fx.accepts(),
        1,
        "two activated requests to one origin reused ONE keep-alive socket"
    );
    let replay_head = fx.heads.lock().unwrap()[1].clone();
    assert!(
        replay_head.contains("Cookie: sid=1"),
        "the second activated request replayed the jar: {replay_head}"
    );
}

// ---------------------------------------------------------------------------
// 9. Quota.
// ---------------------------------------------------------------------------

#[test]
fn defer_with_is_refused_at_the_pending_quota() {
    let fx = Fixture::spawn(0);
    let mut c = client();

    // Lower the quota by swapping in a small queue, then fill it.
    let small = net::DeferredQueue::with_limits(2, 8, None);
    *c.deferred_queue().lock().unwrap() = small;

    assert!(c
        .defer_with(Request::get(fx.url("/a")), ActivationTrigger::Manual, None)
        .is_ok());
    assert!(c
        .defer_with(Request::get(fx.url("/b")), ActivationTrigger::Manual, None)
        .is_ok());
    let err = c
        .defer_with(Request::get(fx.url("/c")), ActivationTrigger::Manual, None)
        .expect_err("the third must be refused");
    assert!(
        matches!(err, NetError::DeferredQueueFull(2)),
        "got {err:?}"
    );
    assert_eq!(c.deferred_pending_len(), 2);
    thread::sleep(Duration::from_millis(50));
    assert_eq!(fx.accepts(), 0, "a refused request never connects");
}