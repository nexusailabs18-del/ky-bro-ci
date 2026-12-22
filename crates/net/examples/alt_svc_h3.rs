//! KYVELIX-W98A — live proof that the real `net::Client` upgrades to HTTP/3
//! on `Alt-Svc`, and that the QUIC hop really is QUIC.
//!
//! What it does, in order:
//!
//! 1. `GET https://<host>/` over the ordinary TCP path (h2 or h1, chosen by
//!    ALPN). The response carries `Alt-Svc: h3=":443"`, which the client
//!    learns into its per-origin cache.
//! 2. `GET https://<host>/` again — this time the client takes the H3 path,
//!    because the origin now has a live `h3` advertisement.
//! 3. Prints, for both hops, the protocol actually used plus the
//!    transport-level facts that separate QUIC from TCP: negotiated ALPN, the
//!    local UDP socket address, and quinn's RTT / congestion-window estimates
//!    (concepts that do not exist on a TCP connection).
//!
//! Run with the BoringSSL-molded QUIC ClientHello (the fingerprint-relevant
//! configuration — the H3 hello then byte-matches the TCP one):
//!
//! ```text
//! CARGO_TARGET_DIR=... cargo run -p net --example alt_svc_h3 --features quinn-glue -- cloudflare.com
//! ```
//!
//! The plain rustls QUIC path also works (`--no-default-features`), it just
//! emits rustls' own ClientHello instead of the persona-molded one.

use std::time::Instant;

use net::h1::Request;
use net::{Client, ClientConfig};
use url::Url;

fn main() {
    let host = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "cloudflare.com".to_string());
    let path = std::env::args()
        .nth(2)
        .unwrap_or_else(|| "/".to_string());
    let url = Url::parse(&format!("https://{host}{path}")).expect("url");

    let mut cfg = ClientConfig::default();
    // Force the upgrade on regardless of the feature set, so the example
    // demonstrates the wiring rather than the default toggle.
    cfg.h3_enabled = true;
    let mut client = Client::new(cfg).expect("client");

    println!("=== KYVELIX-W98A: Alt-Svc -> HTTP/3 live proof ({host}) ===");
    println!("quinn-glue (BoringSSL-molded QUIC ClientHello): {}", cfg!(feature = "quinn-glue"));

    // --- hop 1: TCP (h2/h1 by ALPN), learns Alt-Svc -------------------------
    let t0 = Instant::now();
    let first = client
        .fetch_once(&Request::get(url.clone()))
        .expect("first hop");
    let tcp_ms = t0.elapsed().as_secs_f64() * 1e3;
    let alt_svc: Vec<String> = first
        .headers
        .get_all("Alt-Svc")
        .iter()
        .map(|v| v.to_string())
        .collect();
    println!("\n[hop 1] TCP path");
    println!("  status            : {} {}", first.status, first.reason.trim());
    println!("  http_minor        : {} (1 = h1, 2 = h2)", first.http_minor);
    println!("  elapsed           : {tcp_ms:.1} ms");
    println!("  Alt-Svc           : {}", if alt_svc.is_empty() { "<none>".into() } else { alt_svc.join(" | ") });
    println!(
        "  learned H3 target : {:?}",
        client.h3_target_for(&url)
    );

    // --- hop 2: same request, now over HTTP/3 -------------------------------
    let t1 = Instant::now();
    let second = client
        .fetch_once(&Request::get(url.clone()))
        .expect("second hop");
    let h3_ms = t1.elapsed().as_secs_f64() * 1e3;
    println!("\n[hop 2] same origin, same request");
    println!("  status            : {} {}", second.status, second.reason.trim());
    println!("  http_minor        : {} (3 = HTTP/3)", second.http_minor);
    println!("  elapsed           : {h3_ms:.1} ms");
    println!("  body              : {} bytes", second.body.len());

    // --- the QUIC-vs-TCP proof ---------------------------------------------
    let outcome = client.last_h3_outcome();
    println!("\n[proof] transport-level facts of the last H3 hop");
    match &outcome {
        Some(o) => {
            println!("  negotiated ALPN   : {:?}  <- QUIC crypto session, not a TCP TLS session", o.alpn);
            println!("  local UDP socket  : {:?}  <- UDP: a TCP hop has no such thing", o.local_udp);
            println!("  peer UDP address  : {:?}  <- where the datagrams went", o.remote_udp);
            println!("  quinn RTT         : {:?}  <- QUIC transport-level estimate", o.rtt);
            println!("  quinn cwnd        : {:?} bytes", o.cwnd);
        }
        None => {
            println!("  <none> — the hop did not go over HTTP/3");
            if let Some(err) = client.last_h3_error() {
                println!("  last H3 error     : {err}");
            }
        }
    }

    let verdict = if second.http_minor == 3 && outcome.is_some() {
        "PASS: the second hop was served over HTTP/3 (QUIC), upgraded from Alt-Svc"
    } else if second.http_minor == 3 {
        "PARTIAL: http_minor == 3 but no QUIC facts recorded"
    } else {
        "FAIL: the client stayed on the TCP path (no live Alt-Svc, or the H3 attempt failed and fell back)"
    };
    println!("\n=== {verdict} ===");
    if second.http_minor != 3 {
        std::process::exit(1);
    }
}