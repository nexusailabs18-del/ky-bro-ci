//! KYVELIX-W390A: per-profile TLS session-ticket / TFO measurement harness.
//!
//! Modes (first argument):
//!
//!  * `seq [url] [runs]` — `runs` SEQUENTIAL FRESH `Client`s under one
//!    profile/identity (the process-global ticket cache is what connects
//!    them). Prints per-run wall + W378A phase split + `tls_resumed`, so the
//!    cold first run and the warm resumed runs sit in one machine-readable
//!    table (`KYVELIX_W390A_COLD_MS`/`..._COLD_TLS_MS` pairs use run 0).
//!  * `profiles [url]` — the isolation probe: profile A cold, profile B cold
//!    (must NOT resume A), then A again (must resume A). Uses
//!    `TlsConfig::identity = profile name`, which is the partition `cdp` pins
//!    per target; the store is process-global so this is the real check that
//!    tickets never cross profiles.
//!  * `tfo [url] [runs]` — TFO arm. `KYVELIX_NET_TFO=0` disables the existing
//!    TCP Fast Open socket option; on a peer that does not advertise TFO the
//!    two arms are byte-identical (see the W390A report on HN's SYN-ACK).
//!
//! The measurement is over the real `Client` path (DNS + Happy Eyeballs +
//! BoringSSL + h2), not the raw connector, so the numbers are what a document
//! fetch actually pays.

use std::time::Instant;

use net::{Client, ClientConfig, Request, TlsConfig};
use url::Url;

fn main() {
    let mode = std::env::args().nth(1).unwrap_or_else(|| "seq".into());
    let url = std::env::args()
        .nth(2)
        .unwrap_or_else(|| "https://news.ycombinator.com/".into());
    let nested = std::env::args().nth(3);
    match mode.as_str() {
        "seq" => seq(&url, parse_runs(nested.as_deref())),
        "profiles" => profiles(&url),
        "tfo" => tfo(&url, parse_runs(nested.as_deref())),
        other => {
            eprintln!("unknown mode {other:?} (seq|profiles|tfo)");
            std::process::exit(2);
        }
    }
}

fn parse_runs(arg: Option<&str>) -> usize {
    arg.and_then(|s| s.parse().ok()).unwrap_or(3).max(1)
}

fn client_config(identity: Option<&str>) -> ClientConfig {
    let mut cfg = ClientConfig::default();
    cfg.h3_enabled = false; // deterministic TCP/h2 request graph
    if let Some(identity) = identity {
        cfg.tls = TlsConfig {
            identity: identity.to_string(),
            ..TlsConfig::default()
        };
    }
    cfg
}

/// One fresh `Client`, one document fetch. `label` tags the printed row.
fn one_fetch(url: &Url, label: &str, identity: Option<&str>, run: usize) {
    let mut client = Client::new(client_config(identity)).expect("client");
    let started = Instant::now();
    let (resp, _redirects) = client.fetch(Request::get(url.clone())).expect("fetch");
    let wall = started.elapsed().as_secs_f64() * 1e3;
    let t = client.take_request_timings().pop().expect("one hop timing");
    println!(
        "W390A arm={label} run={run} status={} body={}B wall={wall:.2} dns={:.2} tcp={:.2} tls={:.2} firstbyte={:.2} headers={:.2} xfer={:.2} post={:.2} total={:.2} tls_resumed={}",
        resp.status,
        resp.body.len(),
        t.t_dns_ms,
        t.t_tcp_ms,
        t.t_tls_ms,
        t.t_first_byte_ms,
        t.t_headers_ms,
        t.t_transfer_ms,
        t.t_post_ms,
        t.t_total_ms,
        t.tls_resumed,
    );
}

fn seq(url: &str, runs: usize) {
    let url = Url::parse(url).expect("url");
    // A fresh Client each run, same default profile/identity: run 0 is cold,
    // run 1.. offers the ticket run 0 harvested (process-global cache).
    for run in 0..runs {
        one_fetch(&url, "seq", None, run);
    }
}

fn profiles(url: &str) {
    let url = Url::parse(url).expect("url");
    // Distinct profiles are distinct identities (what cdp pins per target).
    // A-and-B share nothing even though the store is process-global.
    one_fetch(&url, "A-cold", Some("chrome131-win11"), 0);
    one_fetch(&url, "B-cold", Some("firefox-linux"), 1);
    one_fetch(&url, "A-warm", Some("chrome131-win11"), 2);
    one_fetch(&url, "B-warm", Some("firefox-linux"), 3);
}

fn tfo(url: &str, runs: usize) {
    let url = Url::parse(url).expect("url");
    let arm = if net::dns::tfo_enabled() { "tfo-on" } else { "tfo-off" };
    for run in 0..runs {
        one_fetch(&url, arm, None, run);
    }
}