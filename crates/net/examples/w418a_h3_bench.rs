//! KYVELIX-W418A: live H3 vs H2 latency + correctness benchmark.
//!
//! Usage: cargo run -p net --example w418a_h3_bench -- <host> [path] [runs]
//!
//! For each run:
//!  * H2 arm: fresh Client (h3_enabled=false, unique identity), cold fetch
//!    (TCP+TLS+h2), then warm fetch on the pooled h2 connection.
//!  * H3 arm: same unique identity, first a priming fetch with h3 disabled so
//!    the shared per-identity Alt-Svc cache learns the origin's advertisement
//!    (google.com is already seeded), then a fresh Client with H3 enabled
//!    measures a cold H3 fetch (QUIC handshake + request) and a warm H3 fetch
//!    on the reused QUIC connection.
//! Body bytes/status/headers are compared between the two arms.

use std::time::Instant;

use net::h1::Request;
use net::{Client, ClientConfig};
use url::Url;

fn median_p95(mut v: Vec<f64>) -> (f64, f64) {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let med = v[v.len() / 2];
    let idx = ((v.len() as f64) * 0.95).ceil() as usize;
    let p95 = v[idx.saturating_sub(1).min(v.len() - 1)];
    (med, p95)
}

fn cfg(identity: &str, h3: bool) -> ClientConfig {
    let mut c = ClientConfig::default();
    c.h3_enabled = h3;
    c.tls.identity = identity.to_string();
    c
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let host = args.get(1).cloned().unwrap_or_else(|| "www.google.com".into());
    let path = args.get(2).cloned().unwrap_or_else(|| "/".into());
    let runs: usize = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(7);
    let url = Url::parse(&format!("https://{host}{path}")).expect("url");
    let req = Request::get(url.clone());

    println!("=== W418A H3 vs H2 ({host}{path}, runs={runs}) ===");
    let mut h2_cold = Vec::new();
    let mut h2_warm = Vec::new();
    let mut h3_cold = Vec::new();
    let mut h3_warm = Vec::new();
    let mut ref_body: Option<(u16, Vec<u8>)> = None;
    let mut body_ok = 0usize;
    let mut header_ok = 0usize;

    for i in 0..runs {
        let id = format!("w418a-bench-{}-{i}", std::process::id());
        // --- H2 arm ---
        let mut c2 = Client::new(cfg(&id, false)).expect("h2 client");
        let t = Instant::now();
        let r1 = c2.fetch_once(&req).expect("h2 cold");
        h2_cold.push(t.elapsed().as_secs_f64() * 1e3);
        let t = Instant::now();
        let r2 = c2.fetch_once(&req).expect("h2 warm");
        h2_warm.push(t.elapsed().as_secs_f64() * 1e3);
        let h2_minor = r2.http_minor;
        let h2_self_equal = r1.body == r2.body;
        let (h2_status, h2_body) = (r2.status, r2.body.clone());
        let h2_ct = r2.header("content-type").map(|s| s.to_string());
        let h2_alt = r2
            .headers
            .get_all("alt-svc")
            .first()
            .map(|s| s.to_string());
        if ref_body.is_none() {
            ref_body = Some((r2.status, r2.body.clone()));
        }

        // --- H3 arm: prime Alt-Svc with h3 disabled under the same identity ---
        {
            let mut prime = Client::new(cfg(&id, false)).expect("prime client");
            let _ = prime.fetch_once(&req).expect("prime");
        }
        let mut c3 = Client::new(cfg(&id, true)).expect("h3 client");
        let t = Instant::now();
        let r3 = c3.fetch_once(&req).expect("h3 cold");
        h3_cold.push(t.elapsed().as_secs_f64() * 1e3);
        let t = Instant::now();
        let r4 = c3.fetch_once(&req).expect("h3 warm");
        h3_warm.push(t.elapsed().as_secs_f64() * 1e3);
        let t = Instant::now();
        let r5 = c3.fetch_once(&req).expect("h3 warm2");
        let h3_warm2 = t.elapsed().as_secs_f64() * 1e3;
        let _ = r5;
        let h3_minor = r4.http_minor;
        let h3_ct = r4.header("content-type").map(|s| s.to_string());
        let outcome = c3.last_h3_outcome();
        let err = c3.last_h3_error();

        let ok = r4.status == h2_status && r4.body == h2_body;
        if ok {
            body_ok += 1;
        } else {
            let diff = h2_body.iter().zip(r4.body.iter()).position(|(a,b)| a != b);
            println!("  MISMATCH h2_status={h2_status} h2_len={} h3_status={} h3_len={} first_diff={:?}", h2_body.len(), r4.status, r4.body.len(), diff);
        }
        let ct_match = h3_ct == h2_ct;
        if ct_match {
            header_ok += 1;
        }
        println!(
            "run {i}: h2 cold={:.1} warm={:.1} (h{}) | h3 cold={:.1} warm={:.1} warm2={:.1} (h{}) | body={} ct={} h2self={} | h3_udp={:?} rtt={:?} err={:?}",
            h2_cold[i],
            h2_warm[i],
            h2_minor,
            h3_cold[i],
            h3_warm[i],
            h3_warm2,
            h3_minor,
            ok,
            ct_match,
            h2_self_equal,
            outcome.as_ref().and_then(|o| o.local_udp),
            outcome.as_ref().and_then(|o| o.rtt),
            err,
        );
        // keep vars used
        let _ = (h2_alt, r3.status, r4.status);
    }

    let (c2m, c2p) = median_p95(h2_cold);
    let (w2m, w2p) = median_p95(h2_warm);
    let (c3m, c3p) = median_p95(h3_cold);
    let (w3m, w3p) = median_p95(h3_warm);
    println!("\n| arm | median ms | p95 ms |");
    println!("|---|---|---|");
    println!("| H2 cold | {c2m:.1} | {c2p:.1} |");
    println!("| H2 warm | {w2m:.1} | {w2p:.1} |");
    println!("| H3 cold | {c3m:.1} | {c3p:.1} |");
    println!("| H3 warm | {w3m:.1} | {w3p:.1} |");
    println!("body_equal={body_ok}/{runs} headers_equal={header_ok}/{runs}");
}
