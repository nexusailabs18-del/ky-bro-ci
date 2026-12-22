//! KYVELIX-W462A measurement harness: per-identity DNS cache + auto-preconnect.
//!
//! Usage:
//!   cargo run -p net --example w462a_dns -- live [reps]
//!   cargo run -p net --example w462a_dns -- loopback [reps]
//!
//! Arms:
//!   before      DNS cache OFF (KYVELIX_NET_DNS_CACHE=0), auto-preconnect OFF
//!   cache       DNS cache ON, auto-preconnect OFF
//!   preconnect  DNS cache ON, auto-preconnect ON

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use net::dns::{for_scope_with_resolver, DnsConfig, DnsFailure, DnsRecord, DnsResolver, SystemResolver};
use net::hn_timeline::discover_subresources;
use net::{scan_origin_hints, Client, ClientConfig, Request, TlsConfig};
use url::Url;

const PROFILE: &str = "chrome131-win11";

struct CountingResolver {
    inner: SystemResolver,
    map: Option<HashMap<String, u16>>,
    delay: Duration,
    calls: Mutex<HashMap<String, usize>>,
    total: AtomicUsize,
    total_us: AtomicUsize,
}

impl CountingResolver {
    fn system() -> Arc<Self> {
        Arc::new(Self {
            inner: SystemResolver::default(),
            map: None,
            delay: Duration::ZERO,
            calls: Mutex::new(HashMap::new()),
            total: AtomicUsize::new(0),
            total_us: AtomicUsize::new(0),
        })
    }

    fn mapped(map: HashMap<String, u16>, delay: Duration) -> Arc<Self> {
        Arc::new(Self {
            inner: SystemResolver::default(),
            map: Some(map),
            delay,
            calls: Mutex::new(HashMap::new()),
            total: AtomicUsize::new(0),
            total_us: AtomicUsize::new(0),
        })
    }

    fn calls(&self) -> usize {
        self.total.load(Ordering::SeqCst)
    }

    fn dns_ms(&self) -> f64 {
        self.total_us.load(Ordering::SeqCst) as f64 / 1000.0
    }

    fn per_host(&self) -> HashMap<String, usize> {
        self.calls.lock().unwrap().clone()
    }
}

impl DnsResolver for CountingResolver {
    fn resolve(&self, host: &str, port: u16) -> Result<Vec<DnsRecord>, DnsFailure> {
        let t = Instant::now();
        let out = if let Some(map) = &self.map {
            if !self.delay.is_zero() {
                thread::sleep(self.delay);
            }
            let p = map.get(host).copied().unwrap_or(port);
            Ok(vec![DnsRecord {
                addr: SocketAddr::from(([127, 0, 0, 1], p)),
                ttl: Duration::from_secs(60),
            }])
        } else {
            self.inner.resolve(host, port)
        };
        let us = t.elapsed().as_micros() as usize;
        *self.calls.lock().unwrap().entry(host.to_string()).or_insert(0) += 1;
        self.total.fetch_add(1, Ordering::SeqCst);
        self.total_us.fetch_add(us, Ordering::SeqCst);
        out
    }
}

fn set_arm(arm: &str) {
    match arm {
        "before" => {
            std::env::set_var("KYVELIX_NET_DNS_CACHE", "0");
            std::env::set_var("KYVELIX_NET_AUTO_PRECONNECT", "0");
        }
        "cache" => {
            std::env::remove_var("KYVELIX_NET_DNS_CACHE");
            std::env::set_var("KYVELIX_NET_AUTO_PRECONNECT", "0");
        }
        _ => {
            std::env::remove_var("KYVELIX_NET_DNS_CACHE");
            std::env::remove_var("KYVELIX_NET_AUTO_PRECONNECT");
        }
    }
    std::env::remove_var("KYVELIX_NET_PRECONNECT");
    net::reset_env_config_for_tests();
}

fn client_for(identity: &str) -> Client {
    let cfg = ClientConfig {
        connect_timeout: Duration::from_secs(6),
        read_timeout: Duration::from_secs(12),
        tls: TlsConfig {
            identity: identity.to_string(),
            ..TlsConfig::default()
        },
        ..ClientConfig::default()
    };
    Client::new(cfg).expect("client")
}

fn get_req(url: Url) -> Request {
    let mut req = Request::get(url);
    req.headers.set(
        "User-Agent",
        "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36",
    );
    req.headers.set("Accept", "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8");
    req
}

fn fetch_follow(client: &mut Client, url: Url) -> Result<(net::h1::Response, Url), String> {
    let mut cur = url;
    for _ in 0..6 {
        let resp = client
            .fetch_once(&get_req(cur.clone()))
            .map_err(|e| e.to_string())?;
        if resp.is_redirect() {
            if let Some(loc) = resp.header("Location") {
                if let Ok(next) = cur.join(loc.trim()) {
                    cur = next;
                    continue;
                }
            }
        }
        return Ok((resp, cur));
    }
    Err("too many redirects".into())
}

#[derive(Default, Clone)]
struct Metrics {
    doc_ms: f64,
    doc_dns_ms: f64,
    doc_tcp_ms: f64,
    doc_tls_ms: f64,
    dns_calls: usize,
    dns_ms: f64,
    handshakes: usize,
    preconnect_ms: f64,
    preconnect_origins: usize,
    sub_starts: Vec<f64>,
    sub_total_ms: f64,
    sub_fetch_ms: f64,
    tte_ms: f64,
    sub_ok: usize,
    sub_n: usize,
}

fn run_page(
    site: &str,
    arm: &str,
    rep: usize,
    url: &str,
    resolver: Arc<CountingResolver>,
    identity: &str,
    preconnected_before: Option<usize>,
) -> Metrics {
    set_arm(arm);
    for_scope_with_resolver(PROFILE, identity, resolver.clone(), DnsConfig::default());
    let mut client = client_for(identity);
    let t0 = Instant::now();
    let parsed = Url::parse(url).expect("url");
    let (resp, final_url) = match fetch_follow(&mut client, parsed.clone()) {
        Ok(v) => v,
        Err(e) => {
            println!("LIVE site={site} arm={arm} rep={rep} ERROR={e}");
            return Metrics::default();
        }
    };
    let doc_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let doc_timing = client.take_request_timings().into_iter().last();
    let html = String::from_utf8_lossy(&resp.body).to_string();
    let base = final_url.clone();

    let mut m = Metrics {
        doc_ms,
        doc_dns_ms: doc_timing.as_ref().map(|t| t.t_dns_ms).unwrap_or(0.0),
        doc_tcp_ms: doc_timing.as_ref().map(|t| t.t_tcp_ms).unwrap_or(0.0),
        doc_tls_ms: doc_timing.as_ref().map(|t| t.t_tls_ms).unwrap_or(0.0),
        ..Metrics::default()
    };
    if doc_timing.as_ref().map(|t| !t.pooled).unwrap_or(false) {
        m.handshakes += 1;
    }

    // Origins discovered in HTML (explicit hints + subresource origins).
    let hints = scan_origin_hints(&base, &html);
    let _origins: Vec<Url> = hints.iter().map(|h| h.origin.clone()).collect();
    if arm == "preconnect" {
        let tp = Instant::now();
        m.preconnect_origins = client.preconnect_origins_from_html(&base, &html);
        m.preconnect_ms = tp.elapsed().as_secs_f64() * 1000.0;
    }
    let pre_accepts = preconnected_before;

    // Subresources: unique URLs from the document, capped at 8.
    let mut subs: Vec<Url> = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    for r in discover_subresources(&html, &base) {
        let key = r.url.to_string();
        if seen.iter().any(|s| *s == key) {
            continue;
        }
        seen.push(key);
        subs.push(r.url);
        if subs.len() >= 8 {
            break;
        }
    }
    m.sub_n = subs.len();
    for sub in &subs {
        let ts = Instant::now();
        m.sub_starts.push(ts.duration_since(t0).as_secs_f64() * 1000.0);
        let before = client.take_request_timings().len();
        let ok = client.fetch_once(&get_req(sub.clone())).is_ok();
        if ok {
            m.sub_ok += 1;
        }
        let timings = client.take_request_timings();
        if let Some(t) = timings.get(before..).and_then(|s| s.last()) {
            if !t.pooled && (t.t_tcp_ms > 0.0 || t.t_tls_ms > 0.0 || t.t_connect_ms > 0.0) {
                m.handshakes += 1;
            }
        }
    }
    m.tte_ms = t0.elapsed().as_secs_f64() * 1000.0;
    m.sub_total_ms = m.tte_ms - doc_ms;
    m.sub_fetch_ms = (m.sub_total_ms - m.preconnect_ms).max(0.0);
    m.dns_calls = resolver.calls();
    m.dns_ms = resolver.dns_ms();
    let per_host = resolver.per_host();
    let mut hosts: Vec<(String, usize)> = per_host.into_iter().collect();
    hosts.sort_by(|a, b| b.1.cmp(&a.1));
    let host_str: Vec<String> = hosts.iter().map(|(h, c)| format!("{h}={c}")).collect();
    println!(
        "LIVE site={site} arm={arm} rep={rep} status={} body_len={} final={} doc_ms={:.1} doc_dns={:.1} doc_tcp={:.1} doc_tls={:.1} dns_calls={} dns_ms={:.1} handshakes={} pre_origins={} pre_ms={:.1} pre_accepts={:?} sub_ok={}/{} sub_starts={:?} sub_total_ms={:.1} sub_fetch_ms={:.1} tte_ms={:.1} hosts=[{}]",
        resp.status, resp.body.len(), final_url,
        m.doc_ms, m.doc_dns_ms, m.doc_tcp_ms, m.doc_tls_ms, m.dns_calls, m.dns_ms,
        m.handshakes, m.preconnect_origins, m.preconnect_ms, pre_accepts,
        m.sub_ok, m.sub_n,
        m.sub_starts.iter().map(|v| format!("{v:.0}")).collect::<Vec<_>>(),
        m.sub_total_ms, m.sub_fetch_ms, m.tte_ms, host_str.join(",")
    );
    m
}

fn median(mut v: Vec<f64>) -> f64 {
    if v.is_empty() {
        return 0.0;
    }
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    v[v.len() / 2]
}

fn live(reps: usize, only: Option<&str>) {
    let sites = [
        ("HN", "https://news.ycombinator.com/"),
        ("wiki", "https://en.wikipedia.org/wiki/Web_browser"),
        ("github", "https://github.com/"),
        ("example", "https://example.com/"),
    ];
    for (site, url) in sites {
        if let Some(only) = only {
            if site != only {
                continue;
            }
        }
        for arm in ["before", "cache", "preconnect"] {
            let mut ms = Vec::new();
            for rep in 0..reps {
                let resolver = CountingResolver::system();
                let identity = format!("w462a-live-{site}-{arm}-{rep}");
                ms.push(run_page(site, arm, rep, url, resolver, &identity, None));
            }
            println!(
                "SUMMARY site={site} arm={arm} n={} doc_ms_med={:.1} dns_calls_med={:.0} dns_ms_med={:.1} handshakes_med={:.0} sub_total_ms_med={:.1} sub_fetch_ms_med={:.1} tte_ms_med={:.1} pre_ms_med={:.1}",
                ms.len(),
                median(ms.iter().map(|m| m.doc_ms).collect()),
                median(ms.iter().map(|m| m.dns_calls as f64).collect()),
                median(ms.iter().map(|m| m.dns_ms).collect()),
                median(ms.iter().map(|m| m.handshakes as f64).collect()),
                median(ms.iter().map(|m| m.sub_total_ms).collect()),
                median(ms.iter().map(|m| m.sub_fetch_ms).collect()),
                median(ms.iter().map(|m| m.tte_ms).collect()),
                median(ms.iter().map(|m| m.preconnect_ms).collect()),
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Loopback multi-origin fixture
// ---------------------------------------------------------------------------

struct Server {
    port: u16,
    accepts: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl Server {
    fn start(delay: Duration) -> Self {
        Self::start_mode(delay, false)
    }

    fn start_mode(delay: Duration, close_after: bool) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let accepts = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let a = Arc::clone(&accepts);
        let s = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            while !s.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        a.fetch_add(1, Ordering::SeqCst);
                        thread::spawn(move || serve(stream, delay, close_after));
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            port,
            accepts,
            stop,
            handle: Some(handle),
        }
    }
    fn accepts(&self) -> usize {
        self.accepts.load(Ordering::SeqCst)
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn serve(mut stream: TcpStream, delay: Duration, close_after: bool) {
    stream.set_read_timeout(Some(Duration::from_millis(500))).ok();
    let mut buf = Vec::new();
    let mut chunk = [0u8; 2048];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                while let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    buf.drain(..pos + 4);
                    if !delay.is_zero() {
                        thread::sleep(delay);
                    }
                    let body = "ok";
                    let conn = if close_after { "close" } else { "keep-alive" };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: {}\r\n\r\n{}",
                        body.len(),
                        conn,
                        body
                    );
                    if stream.write_all(resp.as_bytes()).is_err() {
                        return;
                    }
                    if close_after {
                        return;
                    }
                }
            }
            Err(ref e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut =>
            {
                continue;
            }
            Err(_) => break,
        }
    }
}

fn loopback(reps: usize) {
    let doc = Server::start(Duration::from_millis(5));
    let b = Server::start(Duration::from_millis(5));
    let c = Server::start(Duration::from_millis(5));
    let d = Server::start(Duration::from_millis(5));
    let mut map = HashMap::new();
    map.insert("doc.test".to_string(), doc.port);
    map.insert("b.test".to_string(), b.port);
    map.insert("c.test".to_string(), c.port);
    map.insert("d.test".to_string(), d.port);
    let html = format!(
        r#"<html><head><link rel="preconnect" href="http://b.test:{bp}"><link rel="dns-prefetch" href="http://d.test:{dp}"><script src="http://c.test:{cp}/a.js"></script></head><body><img src="http://b.test:{bp}/1.png"><img src="http://b.test:{bp}/2.png"><img src="http://c.test:{cp}/1.png"><img src="http://d.test:{dp}/1.png"><img src="http://d.test:{dp}/2.png"></body></html>"#,
        bp = b.port,
        cp = c.port,
        dp = d.port
    );
    let doc_url = format!("http://doc.test:{}/", doc.port);
    for arm in ["before", "cache", "preconnect"] {
        let mut ms = Vec::new();
        for rep in 0..reps {
            set_arm(arm);
            let resolver = CountingResolver::mapped(map.clone(), Duration::from_millis(30));
            let identity = format!("w462a-loop-{arm}-{rep}");
            for_scope_with_resolver(PROFILE, &identity, resolver.clone(), DnsConfig::default());
            let mut client = client_for(&identity);
            let t0 = Instant::now();
            let base = Url::parse(&doc_url).unwrap();
            let (resp, _) = fetch_follow(&mut client, base.clone()).expect("doc");
            let doc_ms = t0.elapsed().as_secs_f64() * 1000.0;
            let doc_timing = client.take_request_timings().into_iter().last();
            let mut m = Metrics {
                doc_ms,
                doc_dns_ms: doc_timing.as_ref().map(|t| t.t_dns_ms).unwrap_or(0.0),
                doc_tcp_ms: doc_timing.as_ref().map(|t| t.t_tcp_ms).unwrap_or(0.0),
                doc_tls_ms: doc_timing.as_ref().map(|t| t.t_tls_ms).unwrap_or(0.0),
                ..Metrics::default()
            };
            if doc_timing.as_ref().map(|t| !t.pooled).unwrap_or(false) {
                m.handshakes += 1;
            }
            let _ = resp;
            let base = Url::parse(&doc_url).unwrap();
            if arm == "preconnect" {
                let tp = Instant::now();
                m.preconnect_origins = client.preconnect_origins_from_html(&base, &html);
                m.preconnect_ms = tp.elapsed().as_secs_f64() * 1000.0;
            }
            let pre_accepts = (b.accepts(), c.accepts(), d.accepts());
            let subs: Vec<Url> = vec![
                Url::parse(&format!("http://b.test:{}/1.png", b.port)).unwrap(),
                Url::parse(&format!("http://b.test:{}/2.png", b.port)).unwrap(),
                Url::parse(&format!("http://c.test:{}/a.js", c.port)).unwrap(),
                Url::parse(&format!("http://c.test:{}/1.png", c.port)).unwrap(),
                Url::parse(&format!("http://d.test:{}/1.png", d.port)).unwrap(),
                Url::parse(&format!("http://d.test:{}/2.png", d.port)).unwrap(),
            ];
            m.sub_n = subs.len();
            for sub in &subs {
                let ts = Instant::now();
                m.sub_starts.push(ts.duration_since(t0).as_secs_f64() * 1000.0);
                let before = client.take_request_timings().len();
                if client.fetch_once(&get_req(sub.clone())).is_ok() {
                    m.sub_ok += 1;
                }
                let timings = client.take_request_timings();
                if let Some(t) = timings.get(before..).and_then(|s| s.last()) {
                    if !t.pooled && (t.t_tcp_ms > 0.0 || t.t_tls_ms > 0.0 || t.t_connect_ms > 0.0) {
                        m.handshakes += 1;
                    }
                }
            }
            m.tte_ms = t0.elapsed().as_secs_f64() * 1000.0;
            m.sub_total_ms = m.tte_ms - doc_ms;
            m.dns_calls = resolver.calls();
            m.dns_ms = resolver.dns_ms();
            println!(
                "LOOP arm={arm} rep={rep} doc_ms={:.1} doc_dns={:.1} dns_calls={} dns_ms={:.1} handshakes={} pre_origins={} pre_ms={:.1} pre_accepts={:?} sub_ok={}/{} sub_starts={:?} sub_total_ms={:.1} tte_ms={:.1}",
                m.doc_ms, m.doc_dns_ms, m.dns_calls, m.dns_ms, m.handshakes,
                m.preconnect_origins, m.preconnect_ms, pre_accepts,
                m.sub_ok, m.sub_n,
                m.sub_starts.iter().map(|v| format!("{v:.0}")).collect::<Vec<_>>(),
                m.sub_total_ms, m.tte_ms
            );
            ms.push(m);
        }
        println!(
            "SUMMARY loop arm={arm} n={} doc_ms_med={:.1} dns_calls_med={:.0} dns_ms_med={:.1} handshakes_med={:.0} sub_total_ms_med={:.1} tte_ms_med={:.1} pre_ms_med={:.1}",
            ms.len(),
            median(ms.iter().map(|m| m.doc_ms).collect()),
            median(ms.iter().map(|m| m.dns_calls as f64).collect()),
            median(ms.iter().map(|m| m.dns_ms).collect()),
            median(ms.iter().map(|m| m.handshakes as f64).collect()),
            median(ms.iter().map(|m| m.sub_total_ms).collect()),
            median(ms.iter().map(|m| m.tte_ms).collect()),
            median(ms.iter().map(|m| m.preconnect_ms).collect()),
        );
    }

    // Per-identity isolation probe: same host, two clients of ONE identity
    // share one DNS entry; two identities each resolve once.
    set_arm("cache");
    let r_same = CountingResolver::mapped(map.clone(), Duration::ZERO);
    for_scope_with_resolver(PROFILE, "w462a-iso-same", r_same.clone(), DnsConfig::default());
    let mut s1 = client_for("w462a-iso-same");
    let mut s2 = client_for("w462a-iso-same");
    let u = Url::parse(&format!("http://doc.test:{}/", doc.port)).unwrap();
    let _ = s1.fetch_once(&Request::get(u.clone()));
    let _ = s2.fetch_once(&Request::get(u.clone()));
    let r_diff = CountingResolver::mapped(map.clone(), Duration::ZERO);
    for_scope_with_resolver(PROFILE, "w462a-iso-a", r_diff.clone(), DnsConfig::default());
    for_scope_with_resolver(PROFILE, "w462a-iso-b", r_diff.clone(), DnsConfig::default());
    let mut a = client_for("w462a-iso-a");
    let mut bcl = client_for("w462a-iso-b");
    let _ = a.fetch_once(&Request::get(u.clone()));
    let _ = bcl.fetch_once(&Request::get(u.clone()));
    println!(
        "ISOLATION same_identity_two_clients_resolver_calls={} (expect 1) two_identities_resolver_calls={} (expect 2)",
        r_same.calls(),
        r_diff.calls()
    );
}

fn loopback_reconnect(reps: usize) {
    let doc = Server::start_mode(Duration::from_millis(5), true);
    let b = Server::start_mode(Duration::from_millis(5), true);
    let c = Server::start_mode(Duration::from_millis(5), true);
    let d = Server::start_mode(Duration::from_millis(5), true);
    let mut map = HashMap::new();
    map.insert("doc.test".to_string(), doc.port);
    map.insert("b.test".to_string(), b.port);
    map.insert("c.test".to_string(), c.port);
    map.insert("d.test".to_string(), d.port);
    let html = format!(
        r#"<html><head><link rel="preconnect" href="http://b.test:{bp}"><link rel="dns-prefetch" href="http://d.test:{dp}"><script src="http://c.test:{cp}/a.js"></script></head><body><img src="http://b.test:{bp}/1.png"><img src="http://b.test:{bp}/2.png"><img src="http://c.test:{cp}/1.png"><img src="http://d.test:{dp}/1.png"><img src="http://d.test:{dp}/2.png"></body></html>"#,
        bp = b.port,
        cp = c.port,
        dp = d.port
    );
    let doc_url = format!("http://doc.test:{}/", doc.port);
    for arm in ["before", "cache", "preconnect"] {
        let mut ms = Vec::new();
        for rep in 0..reps {
            set_arm(arm);
            let resolver = CountingResolver::mapped(map.clone(), Duration::from_millis(30));
            let identity = format!("w462a-recon-{arm}-{rep}");
            for_scope_with_resolver(PROFILE, &identity, resolver.clone(), DnsConfig::default());
            let mut client = client_for(&identity);
            let t0 = Instant::now();
            let base = Url::parse(&doc_url).unwrap();
            let _ = fetch_follow(&mut client, base.clone()).expect("doc");
            let doc_ms = t0.elapsed().as_secs_f64() * 1000.0;
            let doc_timing = client.take_request_timings().into_iter().last();
            let mut m = Metrics {
                doc_ms,
                doc_dns_ms: doc_timing.as_ref().map(|t| t.t_dns_ms).unwrap_or(0.0),
                ..Metrics::default()
            };
            if doc_timing.as_ref().map(|t| !t.pooled).unwrap_or(false) {
                m.handshakes += 1;
            }
            let base = Url::parse(&doc_url).unwrap();
            if arm == "preconnect" {
                let tp = Instant::now();
                m.preconnect_origins = client.preconnect_origins_from_html(&base, &html);
                m.preconnect_ms = tp.elapsed().as_secs_f64() * 1000.0;
            }
            let subs: Vec<Url> = vec![
                Url::parse(&format!("http://b.test:{}/1.png", b.port)).unwrap(),
                Url::parse(&format!("http://b.test:{}/2.png", b.port)).unwrap(),
                Url::parse(&format!("http://c.test:{}/a.js", c.port)).unwrap(),
                Url::parse(&format!("http://c.test:{}/1.png", c.port)).unwrap(),
                Url::parse(&format!("http://d.test:{}/1.png", d.port)).unwrap(),
                Url::parse(&format!("http://d.test:{}/2.png", d.port)).unwrap(),
            ];
            m.sub_n = subs.len();
            for sub in &subs {
                let ts = Instant::now();
                m.sub_starts.push(ts.duration_since(t0).as_secs_f64() * 1000.0);
                let before = client.take_request_timings().len();
                if client.fetch_once(&get_req(sub.clone())).is_ok() {
                    m.sub_ok += 1;
                }
                let timings = client.take_request_timings();
                if let Some(t) = timings.get(before..).and_then(|s| s.last()) {
                    if !t.pooled && (t.t_tcp_ms > 0.0 || t.t_tls_ms > 0.0 || t.t_connect_ms > 0.0) {
                        m.handshakes += 1;
                    }
                }
            }
            m.tte_ms = t0.elapsed().as_secs_f64() * 1000.0;
            m.sub_total_ms = m.tte_ms - doc_ms;
            m.dns_calls = resolver.calls();
            m.dns_ms = resolver.dns_ms();
            println!(
                "RECON arm={arm} rep={rep} doc_ms={:.1} dns_calls={} dns_ms={:.1} handshakes={} pre_origins={} pre_ms={:.1} sub_ok={}/{} sub_starts={:?} sub_total_ms={:.1} tte_ms={:.1}",
                m.doc_ms, m.dns_calls, m.dns_ms, m.handshakes, m.preconnect_origins,
                m.preconnect_ms, m.sub_ok, m.sub_n,
                m.sub_starts.iter().map(|v| format!("{v:.0}")).collect::<Vec<_>>(),
                m.sub_total_ms, m.tte_ms
            );
            ms.push(m);
        }
        println!(
            "SUMMARY recon arm={arm} n={} doc_ms_med={:.1} dns_calls_med={:.0} dns_ms_med={:.1} handshakes_med={:.0} sub_total_ms_med={:.1} tte_ms_med={:.1} pre_ms_med={:.1}",
            ms.len(),
            median(ms.iter().map(|m| m.doc_ms).collect()),
            median(ms.iter().map(|m| m.dns_calls as f64).collect()),
            median(ms.iter().map(|m| m.dns_ms).collect()),
            median(ms.iter().map(|m| m.handshakes as f64).collect()),
            median(ms.iter().map(|m| m.sub_total_ms).collect()),
            median(ms.iter().map(|m| m.tte_ms).collect()),
            median(ms.iter().map(|m| m.preconnect_ms).collect()),
        );
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mode = args.get(1).map(String::as_str).unwrap_or("loopback");
    let reps: usize = args
        .get(2)
        .and_then(|s| s.parse().ok())
        .unwrap_or(2);
    let only = args.get(3).map(String::as_str);
    match mode {
        "live" => live(reps, only),
        "reconnect" => loopback_reconnect(reps),
        _ => loopback(reps),
    }
}
