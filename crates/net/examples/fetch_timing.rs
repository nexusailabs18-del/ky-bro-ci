//! KYVELIX-W300A: real-site latency profiler for the `net` client.
//!
//! Measures where the milliseconds of a real page load go on the Rust side:
//! DNS resolution, TCP connect, TLS handshake (full vs resumed), the HTTP
//! round-trip itself, and the serialization cost of a page's subresources.
//!
//! Everything goes through the real client path (`Client::fetch_once`) or the
//! real public primitives it is built from (`dns::DnsCache`,
//! `tls::TlsConnector`), so the numbers are the ones the engine pays.
//!
//! ```text
//! cargo run --release -p net --example fetch_timing -- https://github.com/
//! cargo run --release -p net --example fetch_timing -- --subresources https://github.com/
//! ```

use std::net::ToSocketAddrs;
use std::sync::Arc;
use std::time::{Duration, Instant};

use net::dns::{connect_happy_eyeballs, DnsCache, DnsConfig, SystemResolver, CONNECTION_ATTEMPT_DELAY};
use net::tls::{TlsConfig, TlsConnector};
use net::{Client, ClientConfig};
use net::h1::Request;

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

/// A fresh DNS cache (private, so a "cold" run really pays `getaddrinfo`).
fn cold_dns() -> DnsCache {
    DnsCache::new(Arc::new(SystemResolver::default()), DnsConfig::default())
}

/// A fresh TLS identity, so the process-global session cache has no entry for
/// this origin and the handshake is a FULL one.
fn cold_tls(tag: &str) -> TlsConfig {
    TlsConfig {
        identity: format!("w300a-{tag}"),
        ..TlsConfig::default()
    }
}

/// Phase breakdown of ONE fresh connection to `host:port`:
/// `getaddrinfo` → TCP connect (Happy Eyeballs) → TLS ClientHello/Finished.
fn phase_breakdown(host: &str, port: u16, tag: &str) -> (f64, f64, f64) {
    let dns = cold_dns();

    let t = Instant::now();
    let addrs = dns.resolve(host, port).expect("resolve");
    let dns_ms = ms(t.elapsed());

    let t = Instant::now();
    let tcp = connect_happy_eyeballs(&addrs, Duration::from_secs(10), CONNECTION_ATTEMPT_DELAY)
        .expect("tcp connect");
    let tcp_ms = ms(t.elapsed());
    tcp.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
    tcp.set_nodelay(true).unwrap();

    let connector = TlsConnector::new(&cold_tls(tag)).expect("connector");
    let t = Instant::now();
    let (_tls, alpn) = connector
        .wrap_with_alpn_on(tcp, host, Some(port), None)
        .expect("tls handshake");
    let tls_ms = ms(t.elapsed());
    println!(
        "    phases: dns={dns_ms:.1}ms tcp={tcp_ms:.1}ms tls={tls_ms:.1}ms (full, cold identity) alpn={:?}",
        alpn
    );
    (dns_ms, tcp_ms, tls_ms)
}

/// Subresource URLs of a page, scraped out of the HTML the way a loader would
/// discover them (src=/href= attributes). Best-effort: this is a latency
/// probe, not a parser.
fn subresources(html: &str, base: &url::Url, limit: usize) -> Vec<url::Url> {
    let mut out = Vec::new();
    let bytes = html.as_bytes();
    let mut i = 0;
    while i + 4 < bytes.len() && out.len() < limit {
        // find the next `src=` / `href=`
        let rest = &html[i..];
        let pos = rest
            .find("src=\"")
            .map(|p| (p, 5))
            .into_iter()
            .chain(rest.find("href=\"").map(|p| (p, 6)))
            .min_by_key(|(p, _)| *p);
        let Some((pos, skip)) = pos else { break };
        let start = i + pos + skip;
        let Some(end) = html[start..].find('"') else { break };
        let raw = &html[start..start + end];
        i = start + end + 1;
        if raw.starts_with("data:") || raw.starts_with("#") || raw.starts_with("javascript:") {
            continue;
        }
        if let Ok(u) = base.join(raw) {
            if u.scheme() == "https" && !out.contains(&u) {
                out.push(u);
            }
        }
    }
    out
}

/// KYVELIX-W300A AFTER mode: the multiplexed-batch and preconnect
/// measurements, against the same serial baseline the BEFORE runs recorded.
///
/// Everything runs through the real client path, so the numbers are what a
/// JSC-driven site load pays:
///
///  1. serial sweep (one `fetch_once` per URL) — the BEFORE shape;
///  2. `fetch_many` sweep on a cold client — same-origin groups multiplexed
///     over ONE h2 connection each;
///  3. `fetch_many` sweep again on the warm client — steady state;
///  4. `preconnect_all` + first request per origin — the ~35ms/origin setup
///     (DNS + TCP + TLS + preface) removed from the critical path.
fn run_batch_mode(url: &url::Url, host: &str, port: u16, sub_limit: usize) {
    // Discover the page's subresources exactly as the BEFORE runs did.
    let doc = {
        let mut c = Client::new(ClientConfig::default()).expect("client");
        c.fetch_once(&Request::get(url.clone())).expect("doc")
    };
    let html = String::from_utf8_lossy(&doc.body);
    let subs = subresources(&html, url, sub_limit);
    println!(
        "[B0] document {} ({}B), {} subresources discovered (limit {sub_limit})",
        doc.status,
        doc.body.len(),
        subs.len()
    );
    if subs.is_empty() {
        println!("    (no subresources found; nothing to sweep)");
        return;
    }

    // Distinct origins (document host first — Chrome's navigation order).
    let mut origins: Vec<url::Url> = Vec::new();
    for u in std::iter::once(url).chain(subs.iter()) {
        let o = url::Url::parse(&format!("{}://{}", u.scheme(), u.authority())).expect("origin");
        if !origins.contains(&o) {
            origins.push(o);
        }
    }
    println!(
        "[B1] {} distinct origins: {}",
        origins.len(),
        origins
            .iter()
            .map(|u| u.host_str().unwrap_or(""))
            .collect::<Vec<_>>()
            .join(", ")
    );

    // -- 1. Serial baseline (fresh client, cold DNS, fresh identity) --------
    let mut serial_cfg = ClientConfig::default();
    serial_cfg.tls.identity = "w300a-batch-serial".to_string();
    let mut serial = Client::new(serial_cfg).expect("client");
    serial.set_dns_cache(cold_dns());
    let mut serial_ok = 0usize;
    let t_all = Instant::now();
    for (i, u) in subs.iter().enumerate() {
        let t = Instant::now();
        let r = serial.fetch_once(&Request::get(u.clone()));
        let e = t.elapsed();
        if r.is_ok() {
            serial_ok += 1;
        }
        match r {
            Ok(resp) => println!(
                "    serial[{i:>2}] {:>8.1}ms {} {} ({}B)",
                ms(e),
                resp.status,
                u.host_str().unwrap_or(""),
                resp.body.len()
            ),
            Err(err) => println!("    serial[{i:>2}] {:>8.1}ms ERR {err}", ms(e)),
        }
    }
    let serial_wall = ms(t_all.elapsed());
    println!(
        "    => serial total {serial_wall:.1}ms ({serial_ok}/{} ok)",
        subs.len()
    );

    // -- 2. fetch_many on a cold client --------------------------------------
    let mut batch_cfg = ClientConfig::default();
    batch_cfg.tls.identity = "w300a-batch-cold".to_string();
    let mut batch = Client::new(batch_cfg).expect("client");
    batch.set_dns_cache(cold_dns());
    let reqs: Vec<Request> = subs.iter().map(|u| Request::get(u.clone())).collect();
    let t_all = Instant::now();
    let results = batch.fetch_many(&reqs);
    let batch_wall = ms(t_all.elapsed());
    let batch_ok = results.iter().filter(|r| r.is_ok()).count();
    for (i, r) in results.iter().enumerate() {
        match r {
            Ok(resp) => println!(
                "    batch [{i:>2}] {} {} ({}B)",
                resp.status,
                subs[i].host_str().unwrap_or(""),
                resp.body.len()
            ),
            Err(err) => println!("    batch [{i:>2}] ERR {err}"),
        }
    }
    println!(
        "    => fetch_many (cold) total {batch_wall:.1}ms ({batch_ok}/{} ok)  speedup vs serial {:.2}x",
        subs.len(),
        serial_wall / batch_wall
    );

    // -- 3. fetch_many again on the warm client (pooled connections) ---------
    let t_all = Instant::now();
    let results = batch.fetch_many(&reqs);
    let warm_wall = ms(t_all.elapsed());
    let warm_ok = results.iter().filter(|r| r.is_ok()).count();
    println!(
        "    => fetch_many (warm) total {warm_wall:.1}ms ({warm_ok}/{} ok)  speedup vs serial {:.2}x",
        subs.len(),
        serial_wall / warm_wall
    );

    // -- 4. preconnect_all + first request per origin -------------------------
    // Cold reference: a fresh client (cold DNS, fresh identity) pays the full
    // setup on the first request to each origin.
    let mut cold_first = Vec::new();
    for o in &origins {
        let mut cfg = ClientConfig::default();
        cfg.tls.identity = format!("w300a-pre-cold-{}", o.host_str().unwrap_or("x"));
        let mut c = Client::new(cfg).expect("client");
        c.set_dns_cache(cold_dns());
        let t = Instant::now();
        let r = c.fetch_once(&Request::get(o.clone()));
        cold_first.push(ms(t.elapsed()));
        println!(
            "    cold  first req {} {:>8.1}ms -> {}",
            o.host_str().unwrap_or(""),
            ms(t.elapsed()),
            match &r {
                Ok(resp) => format!("{}", resp.status),
                Err(e) => format!("ERR {e}"),
            }
        );
    }
    let cold_first_total: f64 = cold_first.iter().sum();

    // AFTER: preconnect every origin up front (parallel DNS warm + one
    // connection each), then time the first real request per origin.
    let mut pre_cfg = ClientConfig::default();
    pre_cfg.tls.identity = "w300a-pre-warm".to_string();
    let mut pre = Client::new(pre_cfg).expect("client");
    pre.set_dns_cache(cold_dns());
    let t = Instant::now();
    let outcomes = pre.preconnect_all(&origins);
    let preconnect_wall = ms(t.elapsed());
    let pre_ok = outcomes.iter().filter(|r| r.is_ok()).count();
    println!(
        "    => preconnect_all({} origins) {:.1}ms ({pre_ok}/{} ok, parallel DNS warm)",
        origins.len(),
        preconnect_wall,
        origins.len()
    );
    let mut warm_first = Vec::new();
    for o in &origins {
        let t = Instant::now();
        let r = pre.fetch_once(&Request::get(o.clone()));
        warm_first.push(ms(t.elapsed()));
        println!(
            "    warm  first req {} {:>8.1}ms -> {}",
            o.host_str().unwrap_or(""),
            ms(t.elapsed()),
            match &r {
                Ok(resp) => format!("{}", resp.status),
                Err(e) => format!("ERR {e}"),
            }
        );
    }
    let warm_first_total: f64 = warm_first.iter().sum();
    println!(
        "    => first-request-per-origin: cold {:.1}ms vs preconnected {:.1}ms (saved {:.1}ms across {} origins)",
        cold_first_total,
        warm_first_total,
        cold_first_total - warm_first_total,
        origins.len()
    );

    println!(
        "[B2] SUMMARY serial={:.1}ms batch_cold={:.1}ms batch_warm={:.1}ms preconnect={:.1}ms+{:.1}ms",
        serial_wall, batch_wall, warm_wall, preconnect_wall, warm_first_total
    );
    let _ = (host, port);
}

fn main() {
    let mut args = std::env::args().skip(1);
    let mut mode = "page";
    let mut target = "https://github.com/".to_string();
    let mut rounds = 5usize;
    let mut sub_limit = 24usize;
    while let Some(a) = args.next() {
        match a.as_str() {
            "--subresources" => mode = "subresources",
            "--batch" => mode = "batch",
            "--page" => mode = "page",
            "--rounds" => {
                rounds = args
                    .next()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(rounds);
            }
            "--sub-limit" => {
                sub_limit = args
                    .next()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(sub_limit);
            }
            other if other.starts_with("http") => target = other.to_string(),
            _ => {}
        }
    }
    let url = url::Url::parse(&target).expect("url");
    let host = url.host_str().expect("host").to_string();
    let port = url.port_or_known_default().unwrap_or(443);

    println!("W300A fetch timing: {url}");
    println!("  host={host} port={port}");

    if mode == "batch" {
        // AFTER mode: the multiplexed batch + preconnect measurements against
        // the same serial baseline the BEFORE runs recorded.
        run_batch_mode(&url, &host, port, sub_limit);
        return;
    }

    // ------------------------------------------------------------------
    // 1. Phase breakdown of one fresh connection (cold DNS + cold TLS).
    // ------------------------------------------------------------------
    println!("[1] fresh-connection phases (cold DNS cache + cold TLS identity)");
    let (dns_ms, tcp_ms, tls_ms) = phase_breakdown(&host, port, "probe");
    println!(
        "    => connect setup = {:.1}ms (dns {:.1} + tcp {:.1} + tls {:.1})",
        dns_ms + tcp_ms + tls_ms,
        dns_ms,
        tcp_ms,
        tls_ms
    );

    // A second handshake under the SAME identity: TLS session resumption.
    {
        let dns = cold_dns();
        let addrs = dns.resolve(&host, port).expect("resolve");
        let connector = TlsConnector::new(&cold_tls("probe")).expect("connector");
        // First connection harvests the NewSessionTicket.
        let tcp = connect_happy_eyeballs(&addrs, Duration::from_secs(10), CONNECTION_ATTEMPT_DELAY)
            .expect("tcp");
        let mut tls = connector
            .wrap_with_alpn_on(tcp, &host, Some(port), None)
            .expect("handshake")
            .0;
        // Drive one read so the TLS 1.3 NewSessionTicket is processed.
        let mut buf = [0u8; 1];
        let _ = std::io::Read::read(&mut tls, &mut buf);
        drop(tls);

        let tcp = connect_happy_eyeballs(&addrs, Duration::from_secs(10), CONNECTION_ATTEMPT_DELAY)
            .expect("tcp");
        let t = Instant::now();
        let _ = connector
            .wrap_with_alpn_on(tcp, &host, Some(port), None)
            .expect("resumed handshake");
        println!(
            "    resumed TLS handshake (same identity, 2nd conn) = {:.1}ms",
            ms(t.elapsed())
        );
    }

    // ------------------------------------------------------------------
    // 1b. TLS session resumption through the REAL client path: two
    // clients under one identity vs a cold identity.
    // ------------------------------------------------------------------
    if mode == "resume" || mode == "page" {
        println!("[1b] TLS session resumption through Client::fetch_once");
        let store = net::tls::session::session_store();
        let cfg_profile = TlsConfig::default().persona_profile.name();
        let key = net::tls::session::cache_key_for(&host, Some(port), "w300a-resume", cfg_profile);
        store.clear();
        for (label, identity) in [
            ("harvest (1st conn, full handshake)", "w300a-resume"),
            ("resume  (2nd conn, same identity)", "w300a-resume"),
            ("resume  (3rd conn, same identity)", "w300a-resume"),
            ("cold    (fresh identity)", "w300a-resume-cold"),
        ] {
            let mut cfg = ClientConfig::default();
            cfg.tls.identity = identity.to_string();
            let mut client = Client::new(cfg).expect("client");
            client.set_dns_cache(cold_dns());
            let t = Instant::now();
            let resp = client.fetch_once(&Request::get(url.clone())).expect("fetch");
            println!(
                "    {label}: {:>8.1}ms status={} offers={} store_len={}",
                ms(t.elapsed()),
                resp.status,
                store.offers(&key),
                store.len()
            );
        }
    }

    // ------------------------------------------------------------------
    // 2. Document fetch: cold client vs warm client (pool reuse).
    // ------------------------------------------------------------------
    println!("[2] document fetch through Client::fetch_once ({rounds} rounds)");
    let mut cold_total = Vec::new();
    for r in 0..rounds {
        // A brand-new client, a private DNS cache and a fresh TLS identity:
        // nothing is reused, which is the cost of the first request.
        let mut cfg = ClientConfig::default();
        cfg.tls.identity = format!("w300a-doc-{r}");
        let mut client = Client::new(cfg).expect("client");
        client.set_dns_cache(cold_dns());
        let req = Request::get(url.clone());
        let t = Instant::now();
        let resp = client.fetch_once(&req).expect("fetch");
        let e = t.elapsed();
        cold_total.push(e);
        println!(
            "    cold  round {r}: {:>8.1}ms  status={} minor={} len={}",
            ms(e),
            resp.status,
            resp.http_minor,
            resp.body.len()
        );
    }
    let cold_avg = cold_total.iter().sum::<Duration>() / cold_total.len() as u32;

    // Warm: one client, same origin, sequential requests. This is what a
    // subresource sweep looks like when the pool works.
    let mut warm_cfg = ClientConfig::default();
    warm_cfg.tls.identity = "w300a-warm".to_string();
    let mut warm = Client::new(warm_cfg).expect("client");
    warm.set_dns_cache(cold_dns());
    let mut warm_total = Vec::new();
    for r in 0..rounds {
        let req = Request::get(url.clone());
        let t = Instant::now();
        let resp = warm.fetch_once(&req).expect("fetch");
        let e = t.elapsed();
        warm_total.push(e);
        println!(
            "    warm  round {r}: {:>8.1}ms  status={} len={} idle_conns={}",
            ms(e),
            resp.status,
            resp.body.len(),
            warm.idle_count()
        );
    }
    let warm_avg = warm_total.iter().sum::<Duration>() / warm_total.len() as u32;

    println!(
        "    => cold avg {:.1}ms | warm avg {:.1}ms (saved {:.1}ms/req)",
        ms(cold_avg),
        ms(warm_avg),
        ms(cold_avg) - ms(warm_avg)
    );

    // ------------------------------------------------------------------
    // 3. Subresource sweep: the serialization cost of a real page.
    // ------------------------------------------------------------------
    let doc = {
        let mut c = Client::new(ClientConfig::default()).expect("client");
        c.fetch_once(&Request::get(url.clone())).expect("doc")
    };
    let html = String::from_utf8_lossy(&doc.body);
    let subs = subresources(&html, &url, sub_limit);
    println!(
        "[3] subresource sweep: {} urls discovered (limit {sub_limit})",
        subs.len()
    );
    if subs.is_empty() {
        println!("    (no subresources found; nothing to sweep)");
        return;
    }

    // Serial: one client, one request at a time — the shape a loader that
    // does not parallelize produces.
    let mut serial_cfg = ClientConfig::default();
    serial_cfg.tls.identity = "w300a-serial".to_string();
    let mut serial = Client::new(serial_cfg).expect("client");
    serial.set_dns_cache(cold_dns());
    let mut serial_ms = Vec::new();
    let t_all = Instant::now();
    for (i, u) in subs.iter().enumerate() {
        let t = Instant::now();
        let r = serial.fetch_once(&Request::get(u.clone()));
        let e = t.elapsed();
        serial_ms.push(ms(e));
        match r {
            Ok(resp) => println!(
                "    serial[{i:>2}] {:>8.1}ms {} {} ({}B)",
                ms(e),
                resp.status,
                u.host_str().unwrap_or(""),
                resp.body.len()
            ),
            Err(err) => println!("    serial[{i:>2}] {:>8.1}ms ERR {err}", ms(e)),
        }
    }
    let serial_wall = ms(t_all.elapsed());
    println!(
        "    => serial total {serial_wall:.1}ms (sum {:.1}ms, avg {:.1}ms)",
        serial_ms.iter().sum::<f64>(),
        serial_ms.iter().sum::<f64>() / serial_ms.len() as f64
    );

    // Parallel: N worker threads, each with its OWN client (its own pool), so
    // the sweep is genuinely concurrent. This is the ceiling the pool can
    // reach when the loader parallelizes.
    for workers in [4usize, 8] {
        let jobs: Vec<url::Url> = subs.clone();
        let n = jobs.len();
        let counter = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let t_all = Instant::now();
        let mut handles = Vec::new();
        for w in 0..workers {
            let jobs = jobs.clone();
            let counter = Arc::clone(&counter);
            handles.push(std::thread::spawn(move || {
                let mut cfg = ClientConfig::default();
                cfg.tls.identity = format!("w300a-par{w}");
                let mut client = Client::new(cfg).expect("client");
                // default DNS cache is the process-global one (warm)
                let mut mine = Vec::new();
                loop {
                    let i = counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    if i >= n {
                        break;
                    }
                    let t = Instant::now();
                    let r = client.fetch_once(&Request::get(jobs[i].clone()));
                    mine.push((i, ms(t.elapsed()), r.is_ok()));
                }
                mine
            }));
        }
        let mut all: Vec<(usize, f64, bool)> = Vec::new();
        for h in handles {
            all.extend(h.join().expect("worker"));
        }
        all.sort_by_key(|(i, _, _)| *i);
        let wall = ms(t_all.elapsed());
        let ok = all.iter().filter(|(_, _, o)| *o).count();
        println!(
            "    => parallel({workers}) total {wall:.1}ms  ({ok}/{n} ok)  speedup vs serial {:.2}x",
            serial_wall / wall
        );
        for (i, t, _) in &all {
            println!("        par[{i:>2}] {t:>8.1}ms");
        }
    }

    // ------------------------------------------------------------------
    // 4. Repeat load of the same page (the JSC "6s" shape): document +
    // subresources, serial, on a warm client.
    // ------------------------------------------------------------------
    println!("[4] full page load, serial, one client (document + subresources)");
    let mut page_cfg = ClientConfig::default();
    page_cfg.tls.identity = "w300a-page".to_string();
    let mut page = Client::new(page_cfg).expect("client");
    // default DNS cache is the process-global one (warm)
    let t_all = Instant::now();
    let mut n_ok = 0usize;
    let doc = page.fetch_once(&Request::get(url.clone()));
    if doc.is_ok() {
        n_ok += 1;
    }
    for u in &subs {
        if page.fetch_once(&Request::get(u.clone())).is_ok() {
            n_ok += 1;
        }
    }
    println!(
        "    => {n_ok}/{} requests in {:.1}ms",
        subs.len() + 1,
        ms(t_all.elapsed())
    );
    println!(
        "    (curl reference: github.com/ dns={:.1}ms connect={:.1}ms tls={:.1}ms total={:.1}ms)",
        {
            let t = Instant::now();
            let _: Vec<_> = (host.as_str(), port).to_socket_addrs().unwrap().collect();
            ms(t.elapsed())
        },
        0.0,
        0.0,
        0.0
    );
}