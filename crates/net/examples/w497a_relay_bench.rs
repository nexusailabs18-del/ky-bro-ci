//! KYVELIX-W497A: H3 resumption/0-RTT through a UDP delay relay.
//!
//! Usage: cargo run -p net --example w497a_relay_bench -- <host> <relay_port> [runs]
//!
//! Points the H3 pool at 127.0.0.1:<relay_port> (a UDP relay that forwards to
//! <host>:443 with an artificial per-direction delay) while keeping the SNI /
//! authority as <host>. Each arm uses a fresh `H3Pool` (new QUIC connection)
//! under the same identity, so cold -> resumed -> resumed2 exercises the
//! session store + 0-RTT path at a controlled RTT.

use std::net::SocketAddr;
use std::time::{Duration, Instant};

use net::h1::Request;
use net::h3::client::h3_request_for;
use net::h3::pool::H3Pool;
use net::h3::quic::QuicConfig;
use net::h3::resume;
use url::Url;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let host = args.get(1).cloned().unwrap_or_else(|| "nghttp2.org".into());
    let relay_port: u16 = args
        .get(2)
        .and_then(|s| s.parse().ok())
        .unwrap_or(4433);
    let path = args.get(3).cloned().unwrap_or_else(|| "/".into());
    let runs: usize = args.get(4).and_then(|s| s.parse().ok()).unwrap_or(3);
    let url = Url::parse(&format!("https://{host}{path}")).expect("url");
    let req = Request::get(url.clone());
    let relay: SocketAddr = format!("127.0.0.1:{relay_port}").parse().expect("relay addr");

    println!("=== W497A relay H3 ({host} via {relay}, runs={runs}) ===");
    for i in 0..runs {
        let id = format!("w497a-relay-{}-{i}", std::process::id());
        let mut quic = QuicConfig::default();
        quic.tls_config.identity = id.clone();

        let mut arm = |label: &str| -> f64 {
            let pool = H3Pool::new();
            let h3req = h3_request_for(&req, &host, 443);
            let t = Instant::now();
            let res = pool.fetch(
                &quic,
                relay,
                &host,
                443,
                h3req,
                Duration::from_millis(2500),
                Duration::from_secs(10),
                Duration::from_secs(13),
            );
            let ms = t.elapsed().as_secs_f64() * 1e3;
            let (off, acc, rej, resd) = resume::counters();
            match res {
                Ok(o) => println!(
                    "run {i} {label}: {ms:.1}ms status={} body={}B rtt={:?} | off={off} acc={acc} rej={rej} resumed={resd}",
                    o.response.status,
                    o.response.body.len(),
                    o.rtt
                ),
                Err(e) => println!("run {i} {label}: {ms:.1}ms ERR {e} | off={off} acc={acc} rej={rej} resumed={resd}"),
            }
            ms
        };
        arm("cold");
        arm("resumed");
        arm("resumed2");
    }
}
