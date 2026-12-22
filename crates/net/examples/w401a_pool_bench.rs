//! KYVELIX-W401A/W401B: per-identity shared-pool 20-tab benchmark.
//!
//! Modes (first argument):
//!  * `burst [tabs] [url...]` — before/after/isolation arms of N concurrent
//!    tabs, each tab its own `Client` under the same named identity.
//!  * `sequential [tabs] [url...]` — N tabs one after another (warm reuse).
//!  * `sweep [tabs] [url...]` — burst sweep over (max conns, streams/conn).
//!
//! Env: `KYVELIX_NET_SHARED_POOL`, `KYVELIX_NET_H2_BURST_CONNS`,
//! `KYVELIX_NET_H2_CONN_STREAMS`.

use std::sync::{Arc, Barrier};
use std::time::Instant;

use net::{Client, ClientConfig, Request, TlsConfig};
use url::Url;

fn main() {
    let mut args = std::env::args().skip(1);
    let mode = args.next().unwrap_or_else(|| "burst".into());
    let tabs: usize = args.next().and_then(|s| s.parse().ok()).unwrap_or(20);
    let urls: Vec<String> = {
        let rest: Vec<String> = args.collect();
        if rest.is_empty() {
            vec![
                "https://news.ycombinator.com/".into(),
                "https://example.com/".into(),
            ]
        } else {
            rest
        }
    };
    match mode.as_str() {
        "sequential" => {
            for origin in urls {
                let url = Url::parse(&origin).expect("url");
                std::env::set_var("KYVELIX_NET_SHARED_POOL", "1");
                net::reset_env_config_for_tests();
                sequential(&url, tabs, "w401a-seq");
            }
        }
        "sweep" => {
            // (max conns per key, stream cap per conn): W407 sweep shape.
            let pairs: &[(usize, usize)] =
                &[(4, 4), (4, 6), (4, 8), (6, 4), (6, 6), (6, 8)];
            for origin in urls {
                let url = Url::parse(&origin).expect("url");
                for (cap, thr) in pairs {
                    std::env::set_var("KYVELIX_NET_H2_BURST_CONNS", cap.to_string());
                    std::env::set_var("KYVELIX_NET_H2_CONN_STREAMS", thr.to_string());
                    std::env::set_var("KYVELIX_NET_SHARED_POOL", "1");
                    net::reset_env_config_for_tests();
                    let identity = format!("w401a-sweep-c{cap}-s{thr}");
                    run_arm(&url, tabs, true, &identity, &format!("cap{cap}/s{thr}"));
                }
            }
        }
        _ => {
            for origin in urls {
                let url = Url::parse(&origin).expect("url");
                for arm in ["before", "after"] {
                    let shared = arm == "after";
                    std::env::set_var(
                        "KYVELIX_NET_SHARED_POOL",
                        if shared { "1" } else { "0" },
                    );
                    net::reset_env_config_for_tests();
                    let identity = format!("w401a-bench-{arm}");
                    run_arm(&url, tabs, shared, &identity, arm);
                }
                std::env::set_var("KYVELIX_NET_SHARED_POOL", "1");
                net::reset_env_config_for_tests();
                run_isolated(&url, tabs);
            }
        }
    }
}

fn cfg(identity: &str) -> ClientConfig {
    ClientConfig {
        tls: TlsConfig {
            identity: identity.to_string(),
            ..TlsConfig::default()
        },
        h3_enabled: false,
        ..ClientConfig::default()
    }
}

fn run_arm(url: &Url, tabs: usize, shared: bool, identity: &str, label: &str) {
    let barrier = Arc::new(Barrier::new(tabs + 1));
    let mut handles = Vec::with_capacity(tabs);
    for _ in 0..tabs {
        let url = url.clone();
        let identity = identity.to_string();
        let barrier = Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || -> Result<(f64, bool, bool, usize), String> {
            let mut client = Client::new(cfg(&identity)).map_err(|e| e.to_string())?;
            barrier.wait();
            let t0 = Instant::now();
            let resp = client
                .fetch_once(&Request::get(url.clone()))
                .map_err(|e| e.to_string())?;
            let tte = t0.elapsed().as_secs_f64() * 1e3;
            let ring = client.take_request_timings();
            let hop = ring.first().ok_or("no timing")?;
            let handshake = hop.t_tcp_ms > 0.0 || hop.t_tls_ms > 0.0 || hop.t_dns_ms > 0.0;
            Ok((tte, hop.pooled, handshake, resp.body.len()))
        }));
    }
    let t_wall = Instant::now();
    barrier.wait();
    let mut ttes = Vec::new();
    let mut pooled = 0;
    let mut handshakes = 0;
    let mut bytes = 0;
    for h in handles {
        match h.join() {
            Ok(Ok((tte, p, hs, n))) => {
                ttes.push(tte);
                if p {
                    pooled += 1;
                }
                if hs {
                    handshakes += 1;
                }
                bytes += n;
            }
            Ok(Err(e)) => eprintln!("tab error: {e}"),
            Err(_) => eprintln!("tab panicked"),
        }
    }
    let wall = t_wall.elapsed().as_secs_f64() * 1e3;
    ttes.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let med = ttes.get(ttes.len() / 2).copied().unwrap_or(f64::NAN);
    let p95 = ttes
        .get(((ttes.len() as f64 * 0.95).ceil() as usize).saturating_sub(1))
        .copied()
        .unwrap_or(f64::NAN);
    if std::env::var_os("W401A_VERBOSE").is_some() {
        let list: Vec<String> = ttes.iter().map(|v| format!("{v:.0}")).collect();
        eprintln!("[verbose {label}] ttes=[{}]", list.join(","));
    }
    println!(
        "W401A arm={} shared={} tabs={} origin={} ok={} wall={wall:.1}ms tte_med={med:.1}ms \
         tte_p95={p95:.1}ms tcp_tls_handshakes={handshakes} pooled_tabs={pooled} body={bytes}B",
        label,
        shared,
        tabs,
        url.host_str().unwrap_or("?"),
        ttes.len(),
    );
}

fn sequential(url: &Url, tabs: usize, identity: &str) {
    let mut ttes = Vec::new();
    let mut handshakes = 0;
    let mut pooled = 0;
    let mut ok = 0;
    let t_wall = Instant::now();
    for _ in 0..tabs {
        let mut client = match Client::new(cfg(identity)) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("client error: {e}");
                continue;
            }
        };
        let t0 = Instant::now();
        match client.fetch_once(&Request::get(url.clone())) {
            Ok(r) if r.status == 200 => ok += 1,
            _ => {}
        }
        ttes.push(t0.elapsed().as_secs_f64() * 1e3);
        if let Some(hop) = client.take_request_timings().first() {
            if hop.t_tcp_ms > 0.0 || hop.t_tls_ms > 0.0 || hop.t_dns_ms > 0.0 {
                handshakes += 1;
            }
            if hop.pooled {
                pooled += 1;
            }
        }
    }
    let wall = t_wall.elapsed().as_secs_f64() * 1e3;
    ttes.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let med = ttes.get(ttes.len() / 2).copied().unwrap_or(f64::NAN);
    let p95 = ttes
        .get(((ttes.len() as f64 * 0.95).ceil() as usize).saturating_sub(1))
        .copied()
        .unwrap_or(f64::NAN);
    println!(
        "W401A arm=sequential shared=true tabs={tabs} origin={} ok={ok} wall={wall:.1}ms \
         tte_med={med:.1}ms tte_p95={p95:.1}ms tcp_tls_handshakes={handshakes} pooled_tabs={pooled}",
        url.host_str().unwrap_or("?"),
    );
}

fn run_isolated(url: &Url, tabs: usize) {
    let barrier = Arc::new(Barrier::new(tabs + 1));
    let mut handles = Vec::with_capacity(tabs);
    for i in 0..tabs {
        let url = url.clone();
        let identity = format!("w401a-iso-probe-{i}");
        let barrier = Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || -> Option<(f64, bool, bool)> {
            let mut client = Client::new(cfg(&identity)).ok()?;
            barrier.wait();
            let t0 = Instant::now();
            let _ = client.fetch_once(&Request::get(url)).ok()?;
            let tte = t0.elapsed().as_secs_f64() * 1e3;
            let ring = client.take_request_timings();
            let hop = ring.first()?;
            let hs = hop.t_tcp_ms > 0.0 || hop.t_tls_ms > 0.0;
            Some((tte, hop.pooled, hs))
        }));
    }
    let t_wall = Instant::now();
    barrier.wait();
    let mut n = 0;
    let mut handshakes = 0;
    for h in handles {
        if let Ok(Some((_, _, hs))) = h.join() {
            n += 1;
            if hs {
                handshakes += 1;
            }
        }
    }
    let wall = t_wall.elapsed().as_secs_f64() * 1e3;
    println!(
        "W401A arm=isolated shared=true tabs={tabs} origin={} ok={n} wall={wall:.1}ms \
         tcp_tls_handshakes={handshakes} (must equal ok: identities never share)",
        url.host_str().unwrap_or("?"),
    );
}