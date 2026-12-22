//! KYVELIX-W462A: per-identity DNS cache + auto-preconnect from HTML.
//!
//! Loopback fixtures only (no live network): a scripted resolver maps test
//! hostnames to loopback ports, counts calls and can sleep to expose
//! concurrency; tiny HTTP/1.1 servers count accepts and requests.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use net::dns::{for_scope_with_resolver, DnsConfig, DnsFailure, DnsRecord, DnsResolver};
use net::{Client, ClientConfig, Request, TlsConfig};
use url::Url;

struct EnvGuard {
    key: &'static str,
    old: Option<String>,
}

impl EnvGuard {
    fn set(key: &'static str, value: &str) -> Self {
        let old = std::env::var(key).ok();
        std::env::set_var(key, value);
        net::reset_env_config_for_tests();
        Self { key, old }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        match &self.old {
            Some(v) => std::env::set_var(self.key, v),
            None => std::env::remove_var(self.key),
        }
        net::reset_env_config_for_tests();
    }
}

struct MapResolver {
    map: HashMap<String, u16>,
    delay: Duration,
    calls: Mutex<HashMap<String, usize>>,
    total: AtomicUsize,
    current: AtomicUsize,
    max: AtomicUsize,
}

impl MapResolver {
    fn new(map: HashMap<String, u16>, delay: Duration) -> Arc<Self> {
        Arc::new(Self {
            map,
            delay,
            calls: Mutex::new(HashMap::new()),
            total: AtomicUsize::new(0),
            current: AtomicUsize::new(0),
            max: AtomicUsize::new(0),
        })
    }

    fn calls(&self, host: &str) -> usize {
        *self.calls.lock().unwrap().get(host).unwrap_or(&0)
    }

    fn total(&self) -> usize {
        self.total.load(Ordering::SeqCst)
    }

    fn max_concurrent(&self) -> usize {
        self.max.load(Ordering::SeqCst)
    }
}

impl DnsResolver for MapResolver {
    fn resolve(&self, host: &str, port: u16) -> Result<Vec<DnsRecord>, DnsFailure> {
        let cur = self.current.fetch_add(1, Ordering::SeqCst) + 1;
        self.max.fetch_max(cur, Ordering::SeqCst);
        *self.calls.lock().unwrap().entry(host.to_string()).or_insert(0) += 1;
        self.total.fetch_add(1, Ordering::SeqCst);
        if !self.delay.is_zero() {
            thread::sleep(self.delay);
        }
        self.current.fetch_sub(1, Ordering::SeqCst);
        let p = self.map.get(host).copied().unwrap_or(port);
        Ok(vec![DnsRecord {
            addr: SocketAddr::from(([127, 0, 0, 1], p)),
            ttl: Duration::from_secs(60),
        }])
    }
}

struct Server {
    port: u16,
    accepts: Arc<AtomicUsize>,
    requests: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl Server {
    fn start(close_after_response: bool) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let accepts = Arc::new(AtomicUsize::new(0));
        let requests = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let a = Arc::clone(&accepts);
        let r = Arc::clone(&requests);
        let s = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            while !s.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        a.fetch_add(1, Ordering::SeqCst);
                        let r = Arc::clone(&r);
                        thread::spawn(move || serve(stream, r, close_after_response));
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
            requests,
            stop,
            handle: Some(handle),
        }
    }

    fn accepts(&self) -> usize {
        self.accepts.load(Ordering::SeqCst)
    }

    fn requests(&self) -> usize {
        self.requests.load(Ordering::SeqCst)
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

fn serve(mut stream: TcpStream, requests: Arc<AtomicUsize>, close_after: bool) {
    stream.set_read_timeout(Some(Duration::from_millis(500))).ok();
    let mut buf = Vec::new();
    let mut chunk = [0u8; 2048];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                while let Some(pos) = find(&buf, b"\r\n\r\n") {
                    let head = String::from_utf8_lossy(&buf[..pos]).to_string();
                    buf.drain(..pos + 4);
                    let path = head
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/")
                        .to_string();
                    requests.fetch_add(1, Ordering::SeqCst);
                    let body = if path == "/doc" {
                        "<html><body>doc</body></html>"
                    } else {
                        "ok"
                    };
                    let conn = if close_after { "close" } else { "keep-alive" };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: {}\r\n\r\n{}",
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
                // A preconnected socket sends nothing until its first request;
                // keep waiting briefly, then close.
                if buf.is_empty() {
                    continue;
                }
            }
            Err(_) => break,
        }
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn wait_for(mut cond: impl FnMut() -> bool) -> bool {
    let deadline = std::time::Instant::now() + Duration::from_millis(800);
    while std::time::Instant::now() < deadline {
        if cond() {
            return true;
        }
        thread::sleep(Duration::from_millis(5));
    }
    cond()
}

fn client_for(identity: &str) -> Client {
    let cfg = ClientConfig {
        tls: TlsConfig {
            identity: identity.to_string(),
            ..TlsConfig::default()
        },
        ..ClientConfig::default()
    };
    Client::new(cfg).expect("client")
}

const PROFILE: &str = "chrome131-win11";

#[test]
fn w462a_per_identity_dns_cache_shares_within_scope_and_isolates_across() {
    let srv = Server::start(false);
    let mut map = HashMap::new();
    map.insert("iso.test".to_string(), srv.port);
    let resolver = MapResolver::new(map, Duration::ZERO);
    for_scope_with_resolver(PROFILE, "w462a-iso-a", resolver.clone(), DnsConfig::default());
    for_scope_with_resolver(PROFILE, "w462a-iso-b", resolver.clone(), DnsConfig::default());

    let mut a = client_for("w462a-iso-a");
    let mut a2 = client_for("w462a-iso-a");
    let mut b = client_for("w462a-iso-b");
    let url = Url::parse(&format!("http://iso.test:{}/", srv.port)).unwrap();
    a.fetch(Request::get(url.clone())).unwrap();
    a2.fetch(Request::get(url.clone())).unwrap();
    b.fetch(Request::get(url.clone())).unwrap();

    assert_eq!(resolver.calls("iso.test"), 2, "one resolve per identity scope");
    assert_eq!(a.dns_cache().stats().resolver_calls, 1);
    assert_eq!(b.dns_cache().stats().resolver_calls, 1);
    assert_eq!(srv.accepts(), 2, "same identity shares the pool; other identity does not");
    assert_eq!(srv.requests(), 3);
}

#[test]
fn w462a_kill_switch_bypasses_dns_cache() {
    let srv = Server::start(true); // Connection: close -> every fetch reconnects
    let mut map = HashMap::new();
    map.insert("kill.test".to_string(), srv.port);
    let resolver = MapResolver::new(map, Duration::ZERO);
    for_scope_with_resolver(PROFILE, "w462a-kill-on", resolver.clone(), DnsConfig::default());
    for_scope_with_resolver(PROFILE, "w462a-kill-off", resolver.clone(), DnsConfig::default());
    let url = Url::parse(&format!("http://kill.test:{}/", srv.port)).unwrap();

    let mut on = client_for("w462a-kill-on");
    on.fetch(Request::get(url.clone())).unwrap();
    on.fetch(Request::get(url.clone())).unwrap();
    assert_eq!(resolver.calls("kill.test"), 1, "cache on: one resolve for two connects");

    let _guard = EnvGuard::set("KYVELIX_NET_DNS_CACHE", "0");
    let mut off = client_for("w462a-kill-off");
    off.fetch(Request::get(url.clone())).unwrap();
    off.fetch(Request::get(url.clone())).unwrap();
    assert_eq!(resolver.calls("kill.test"), 3, "kill switch: every connect resolves");
    assert_eq!(off.dns_cache().stats().hits, 0);
}

#[test]
fn w462a_auto_preconnect_from_html_warms_origins_and_reuses_them() {
    let doc = Server::start(false);
    let b = Server::start(false);
    let c = Server::start(false);
    let mut map = HashMap::new();
    map.insert("doc.test".to_string(), doc.port);
    map.insert("b.test".to_string(), b.port);
    map.insert("c.test".to_string(), c.port);
    let resolver = MapResolver::new(map, Duration::from_millis(15));
    for_scope_with_resolver(PROFILE, "w462a-pre", resolver.clone(), DnsConfig::default());

    let mut client = client_for("w462a-pre");
    let base = Url::parse(&format!("http://doc.test:{}/", doc.port)).unwrap();
    client.fetch(Request::get(base.clone())).unwrap();
    let html = format!(
        r#"<html><head><link rel="preconnect" href="http://b.test:{bp}"><script src="http://c.test:{cp}/x.js"></script></head><body><img src="http://b.test:{bp}/i.png"></body></html>"#,
        bp = b.port,
        cp = c.port
    );
    let warmed = client.preconnect_origins_from_html(&base, &html);
    assert_eq!(warmed, 2, "b (preconnect) + c (subresource), doc excluded");
    assert!(wait_for(|| b.accepts() == 1), "b preconnected before any fetch");
    assert!(wait_for(|| c.accepts() == 1), "c preconnected before any fetch");
    assert_eq!(b.requests(), 0, "preconnect sends no request bytes");
    assert_eq!(c.requests(), 0);
    assert_eq!(resolver.calls("b.test"), 1);
    assert_eq!(resolver.calls("c.test"), 1);

    let b_url = Url::parse(&format!("http://b.test:{}/i.png", b.port)).unwrap();
    let c_url = Url::parse(&format!("http://c.test:{}/x.js", c.port)).unwrap();
    let results = client.fetch_many(&[Request::get(b_url), Request::get(c_url)]);
    assert!(results.iter().all(|r| r.is_ok()));
    assert_eq!(b.accepts(), 1, "subresource reused the preconnected socket");
    assert_eq!(c.accepts(), 1);
    assert_eq!(b.requests(), 1);
    assert_eq!(c.requests(), 1);
    assert_eq!(resolver.calls("b.test"), 1, "no re-resolution");
    assert_eq!(resolver.calls("c.test"), 1);
    let timings: Vec<_> = client
        .take_request_timings()
        .into_iter()
        .filter(|t| t.url.contains("//b.test") || t.url.contains("//c.test"))
        .collect();
    assert_eq!(timings.len(), 2);
    assert!(timings.iter().all(|t| t.pooled), "both hops pooled: {timings:?}");
    assert!(timings.iter().all(|t| t.t_dns_ms == 0.0 && t.t_tls_ms == 0.0));
}

#[test]
fn w462a_auto_preconnect_kill_switch_opens_nothing() {
    let doc = Server::start(false);
    let b = Server::start(false);
    let mut map = HashMap::new();
    map.insert("doc2.test".to_string(), doc.port);
    map.insert("b2.test".to_string(), b.port);
    let resolver = MapResolver::new(map, Duration::ZERO);
    for_scope_with_resolver(PROFILE, "w462a-pre-off", resolver.clone(), DnsConfig::default());
    let mut client = client_for("w462a-pre-off");
    let base = Url::parse(&format!("http://doc2.test:{}/", doc.port)).unwrap();
    client.fetch(Request::get(base.clone())).unwrap();
    let html = format!(
        r#"<html><head><link rel="preconnect" href="http://b2.test:{}/"></head></html>"#,
        b.port
    );
    let _guard = EnvGuard::set("KYVELIX_NET_AUTO_PRECONNECT", "0");
    assert_eq!(client.preconnect_origins_from_html(&base, &html), 0);
    assert_eq!(b.accepts(), 0, "kill switch: no socket opened");
    assert_eq!(resolver.calls("b2.test"), 0);
    // The real fetch still works and resolves once through the DNS cache.
    let url = Url::parse(&format!("http://b2.test:{}/", b.port)).unwrap();
    client.fetch(Request::get(url)).unwrap();
    assert_eq!(b.accepts(), 1);
    assert_eq!(resolver.calls("b2.test"), 1);
}

#[test]
fn w462a_auto_preconnect_is_bounded_and_identity_isolated() {
    let srv = Server::start(false);
    let mut map = HashMap::new();
    let mut origins = Vec::new();
    for i in 0..6 {
        let host = format!("h{i}.test");
        map.insert(host.clone(), srv.port);
        origins.push(Url::parse(&format!("http://{host}:{}/", srv.port)).unwrap());
    }
    let resolver = MapResolver::new(map, Duration::from_millis(25));
    for_scope_with_resolver(PROFILE, "w462a-bound", resolver.clone(), DnsConfig::default());
    let mut client = client_for("w462a-bound");
    let _guard = EnvGuard::set("KYVELIX_NET_AUTO_PRECONNECT_CONCURRENCY", "2");
    assert_eq!(client.preconnect_origins(&origins), 6);
    assert_eq!(resolver.total(), 6);
    assert!(
        resolver.max_concurrent() <= 2,
        "bounded concurrency: max {}",
        resolver.max_concurrent()
    );
    assert!(wait_for(|| srv.accepts() == 6), "all six preconnects accepted");

    // A second identity preconnecting the same origin gets its own DNS entry
    // and its own socket (no cross-identity reuse).
    let mut map2 = HashMap::new();
    map2.insert("iso2.test".to_string(), srv.port);
    let resolver2 = MapResolver::new(map2, Duration::ZERO);
    for_scope_with_resolver(PROFILE, "w462a-bound-2", resolver2.clone(), DnsConfig::default());
    let mut other = client_for("w462a-bound-2");
    let origin = Url::parse(&format!("http://iso2.test:{}/", srv.port)).unwrap();
    assert_eq!(other.preconnect_origins(&[origin.clone()]), 1);
    assert_eq!(resolver2.calls("iso2.test"), 1);
    let before = srv.accepts();
    assert_eq!(client.preconnect_origins(&[origin]), 1);
    assert_eq!(resolver.calls("iso2.test"), 1, "first identity resolves its own scope");
    assert!(
        wait_for(|| srv.accepts() == before + 1),
        "second identity opens its own socket"
    );
}

#[test]
fn w462a_spawn_preconnect_is_nonblocking_and_warms() {
    let doc = Server::start(false);
    let b = Server::start(false);
    let mut map = HashMap::new();
    map.insert("doc3.test".to_string(), doc.port);
    map.insert("b3.test".to_string(), b.port);
    let resolver = MapResolver::new(map, Duration::from_millis(20));
    for_scope_with_resolver(PROFILE, "w462a-spawn", resolver.clone(), DnsConfig::default());
    let mut client = client_for("w462a-spawn");
    let base = Url::parse(&format!("http://doc3.test:{}/", doc.port)).unwrap();
    client.fetch(Request::get(base.clone())).unwrap();
    let html = format!(
        r#"<html><head><link rel="preconnect" href="http://b3.test:{}/"></head></html>"#,
        b.port
    );
    let handle = client
        .spawn_preconnect_origins_from_html(&base, &html)
        .expect("spawned");
    assert_eq!(handle.join().unwrap(), 1);
    assert!(wait_for(|| b.accepts() == 1));
    assert_eq!(resolver.calls("b3.test"), 1);
}
