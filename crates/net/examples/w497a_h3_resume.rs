//! KYVELIX-W497A: live H3 session-resumption / 0-RTT latency harness.
//!
//! Usage: cargo run -p net --example w497a_h3_resume -- <host> [path] [runs]
//!
//! For each run (unique identity):
//!  * prime Alt-Svc with H3 disabled (TCP fetch, same identity),
//!  * cold H3 fetch (full QUIC handshake),
//!  * clear the H3 worker pool (forces a new QUIC connection, keeps tickets),
//!  * resumed H3 fetch (1-RTT resumption or 0-RTT if the ticket allows it),
//!  * clear the pool again and fetch once more.
//! Prints wall ms, status, http_minor, h3 rtt, and the process-wide
//! resumption/0-RTT counters.

use std::time::Instant;

use net::h1::Request;
use net::h3::pool::clear_scope;
use net::h3::resume;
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
    let host = args.get(1).cloned().unwrap_or_else(|| "nghttp2.org".into());
    let path = args.get(2).cloned().unwrap_or_else(|| "/".into());
    let runs: usize = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(5);
    let url = Url::parse(&format!("https://{host}{path}")).expect("url");
    let req = Request::get(url.clone());
    let profile = "chrome131-win11";

    println!("=== W497A H3 resumption ({host}{path}, runs={runs}) ===");
    let mut cold = Vec::new();
    let mut resumed = Vec::new();
    let mut resumed2 = Vec::new();
    let mut body_ok = 0usize;

    for i in 0..runs {
        let id = format!("w497a-bench-{}-{i}", std::process::id());
        // Prime Alt-Svc with H3 disabled under the same identity.
        {
            let mut prime = Client::new(cfg(&id, false)).expect("prime client");
            let _ = prime.fetch_once(&req).expect("prime");
        }
        let mut c = Client::new(cfg(&id, true)).expect("h3 client");
        let t = Instant::now();
        let r1 = c.fetch_once(&req).expect("h3 cold");
        let cold_ms = t.elapsed().as_secs_f64() * 1e3;
        cold.push(cold_ms);
        let o1 = c.last_h3_outcome();
        let e1 = c.last_h3_error();

        clear_scope(profile, &id);
        let t = Instant::now();
        let r2 = c.fetch_once(&req).expect("h3 resumed");
        let res_ms = t.elapsed().as_secs_f64() * 1e3;
        resumed.push(res_ms);
        let o2 = c.last_h3_outcome();
        let e2 = c.last_h3_error();

        clear_scope(profile, &id);
        let t = Instant::now();
        let r3 = c.fetch_once(&req).expect("h3 resumed2");
        let res2_ms = t.elapsed().as_secs_f64() * 1e3;
        resumed2.push(res2_ms);
        let o3 = c.last_h3_outcome();
        let e3 = c.last_h3_error();

        let ok = r1.status == r2.status && r1.body == r2.body && r2.body == r3.body;
        if ok {
            body_ok += 1;
        }
        let (off, acc, rej, res) = resume::counters();
        let (stored, cooldown) = resume::store().stats();
        println!(
            "run {i}: cold={cold_ms:.1}ms (h{}, rtt={:?}, err={:?}) | resumed={res_ms:.1}ms (h{}, rtt={:?}, err={:?}) | resumed2={res2_ms:.1}ms (h{}, rtt={:?}, err={:?}) | body={ok} | counters off={off} acc={acc} rej={rej} resumed={res} store={stored} cd={cooldown}",
            r1.http_minor,
            o1.as_ref().and_then(|o| o.rtt),
            e1,
            r2.http_minor,
            o2.as_ref().and_then(|o| o.rtt),
            e2,
            r3.http_minor,
            o3.as_ref().and_then(|o| o.rtt),
            e3,
        );
    }

    let (cm, cp) = median_p95(cold);
    let (rm, rp) = median_p95(resumed);
    let (r2m, r2p) = median_p95(resumed2);
    println!("\n| arm | median ms | p95 ms |");
    println!("|---|---|---|");
    println!("| H3 cold (full handshake) | {cm:.1} | {cp:.1} |");
    println!("| H3 resumed #1 | {rm:.1} | {rp:.1} |");
    println!("| H3 resumed #2 | {r2m:.1} | {r2p:.1} |");
    println!("body_equal={body_ok}/{runs}");
}
