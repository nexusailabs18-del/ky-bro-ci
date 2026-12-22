//! KYVELIX-W181A: 103 Early Hints (RFC 8297) end-to-end over a loopback
//! HTTP/1.1 origin, driven through the REAL `net::Client` fetch path.
//!
//! The fixture server scripts one response per request it serves, so a test
//! can put Early Hints on a plain 200, on a redirect hop, or on both hops of a
//! chain — the shapes a real Early Hints origin produces.
//!
//! What is proven:
//!  1. `h1_early_hints_103_then_200` — the `103` interim response is surfaced
//!     to the caller (the CDP `Network.responseReceivedEarlyHints` hook) with
//!     its `Link: rel=preload/preconnect` hints parsed, and the final `200`
//!     response comes back intact with none of the interim headers.
//!  2. `h1_early_hints_on_redirect_hops` — a redirect chain contributes one
//!     hint group per hop, in chain order, and the redirect itself is still
//!     the final response of its hop.
//!  3. `h1_no_early_hints_means_empty_queue` — a plain origin leaves the queue
//!     empty, so nothing is emitted for a response that carried no hints.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::thread;
use std::time::Duration;

use net::{Client, ClientConfig, Request};
use url::Url;

/// Read timeout for the fixture server: a client that hangs must not hang the
/// test thread.
const IO_TIMEOUT: Duration = Duration::from_millis(2_000);

/// One scripted response: the raw bytes written for the Nth request on a
/// connection.
struct Scripted(&'static [u8]);

/// Serve connections until `requests` scripted responses have been written.
///
/// Every connection is keep-alive: the client pools it and the whole redirect
/// chain runs over one socket, exactly like a real origin.
fn h1_server(listener: TcpListener, responses: Vec<Scripted>) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let mut served = 0usize;
        while served < responses.len() {
            let Ok((mut stream, _)) = listener.accept() else { break };
            stream.set_read_timeout(Some(IO_TIMEOUT)).ok();
            loop {
                if served >= responses.len() {
                    break;
                }
                // Read one request head (bodies are absent on these GETs).
                let mut buf: Vec<u8> = Vec::new();
                let mut chunk = [0u8; 1024];
                let head = loop {
                    if let Some(end) = find_head_end(&buf) {
                        break end;
                    }
                    match stream.read(&mut chunk) {
                        Ok(0) => return,
                        Ok(n) => buf.extend_from_slice(&chunk[..n]),
                        Err(_) => return,
                    }
                };
                let _ = head;
                if stream.write_all(responses[served].0).is_err() {
                    return;
                }
                served += 1;
            }
        }
    })
}

/// Offset just past the request head's terminating blank line.
fn find_head_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n").map(|i| i + 4)
}

/// A 103 Early Hints block: two `Link` fields, three links in total.
const HINTS_103: &[u8] = b"HTTP/1.1 103 Early Hints\r\n\
                           Link: </app.js>; rel=preload; as=script\r\n\
                           Link: </w.css>; rel=preload; as=style, </cdn.example>; rel=preconnect\r\n\
                           \r\n";

/// The final 200 for hop 1 of the redirect chain.
const REDIRECT_301: &[u8] = b"HTTP/1.1 301 Moved Permanently\r\n\
                              Location: /final\r\n\
                              Content-Length: 0\r\n\
                              \r\n";

/// The final 200 for the last hop.
const OK_200: &[u8] = b"HTTP/1.1 200 OK\r\n\
                        Content-Type: text/plain\r\n\
                        Content-Length: 5\r\n\
                        \r\nhello";

#[test]
fn h1_early_hints_103_then_200() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind fixture server");
    let port = listener.local_addr().expect("fixture address").port();
    // One response group: the 103 block, then the final 200.
    let mut group = Vec::new();
    group.extend_from_slice(HINTS_103);
    group.extend_from_slice(OK_200);
    let group: &'static [u8] = Box::leak(group.into_boxed_slice());
    let server = h1_server(listener, vec![Scripted(group)]);

    let mut client = Client::new(ClientConfig::default()).expect("client builds");
    let url = Url::parse(&format!("http://127.0.0.1:{port}/early-hints.html")).unwrap();
    let (resp, chain) = client.fetch(Request::get(url)).expect("fetch succeeds");

    // The FINAL response is what the caller gets — the 103 is not the answer.
    assert_eq!(resp.status, 200);
    assert_eq!(resp.body, b"hello");
    assert_eq!(resp.header("content-type"), Some("text/plain"));
    // ... and the interim headers never leak into it.
    assert_eq!(resp.header("link"), None);
    assert!(chain.is_empty(), "no redirect was taken");

    // The interim response is queued for the caller, in arrival order.
    let hints = client.take_early_hints();
    assert_eq!(hints.len(), 1, "one 103 interim response recorded");
    assert_eq!(hints[0].status, 103);
    assert_eq!(hints[0].links.len(), 3);
    assert_eq!(hints[0].links[0].target, "/app.js");
    assert!(hints[0].links[0].is_preload());
    assert_eq!(hints[0].links[0].as_dest.as_deref(), Some("script"));
    assert_eq!(hints[0].links[1].target, "/w.css");
    assert!(hints[0].links[1].is_preload());
    assert_eq!(hints[0].links[1].as_dest.as_deref(), Some("style"));
    assert_eq!(hints[0].links[2].target, "/cdn.example");
    assert!(hints[0].links[2].is_preconnect());
    assert_eq!(hints[0].preloads().count(), 2);
    assert_eq!(hints[0].preconnects().count(), 1);
    // The interim headers stay available verbatim (both Link fields).
    assert_eq!(hints[0].headers.get_all("link").len(), 2);
    // Drained: a second take is empty.
    assert!(client.take_early_hints().is_empty());

    server.join().expect("fixture server exits");
}

#[test]
fn h1_early_hints_on_redirect_hops() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind fixture server");
    let port = listener.local_addr().expect("fixture address").port();

    // Hop 1: Early Hints, then the redirect. Hop 2: Early Hints, then the 200.
    let mut hop1 = Vec::new();
    hop1.extend_from_slice(HINTS_103);
    hop1.extend_from_slice(REDIRECT_301);
    let hop1: &'static [u8] = Box::leak(hop1.into_boxed_slice());
    let mut hop2 = Vec::new();
    hop2.extend_from_slice(HINTS_103);
    hop2.extend_from_slice(OK_200);
    let hop2: &'static [u8] = Box::leak(hop2.into_boxed_slice());
    let server = h1_server(listener, vec![Scripted(hop1), Scripted(hop2)]);

    let mut client = Client::new(ClientConfig::default()).expect("client builds");
    let url = Url::parse(&format!("http://127.0.0.1:{port}/start")).unwrap();
    let (resp, chain) = client.fetch(Request::get(url)).expect("fetch succeeds");

    // The redirect chain completed: the final response is the last hop's 200.
    assert_eq!(resp.status, 200);
    assert_eq!(resp.body, b"hello");
    assert_eq!(chain.len(), 1, "one redirect hop was taken");
    assert_eq!(chain[0].status, 301);

    // One hint group per hop, in chain order — the hints belong to the hop
    // that carried them, and the redirect is still that hop's final response.
    let hints = client.take_early_hints();
    assert_eq!(hints.len(), 2, "both hops contributed their 103");
    assert_eq!(hints[0].status, 103);
    assert_eq!(hints[1].status, 103);
    assert_eq!(hints[0].links[0].target, "/app.js");
    assert_eq!(hints[1].links[0].target, "/app.js");
    // The interim headers never reached the final response.
    assert_eq!(resp.header("link"), None);
    assert!(client.take_early_hints().is_empty());

    server.join().expect("fixture server exits");
}

#[test]
fn h1_no_early_hints_means_empty_queue() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind fixture server");
    let port = listener.local_addr().expect("fixture address").port();
    let server = h1_server(listener, vec![Scripted(OK_200)]);

    let mut client = Client::new(ClientConfig::default()).expect("client builds");
    let url = Url::parse(&format!("http://127.0.0.1:{port}/plain.html")).unwrap();
    let (resp, _chain) = client.fetch(Request::get(url)).expect("fetch succeeds");
    assert_eq!(resp.status, 200);
    assert_eq!(resp.body, b"hello");
    // A plain origin emits nothing.
    assert!(client.take_early_hints().is_empty());

    server.join().expect("fixture server exits");
}