//! KYVELIX-W540A: before/after benchmark for auto-preconnect spawn path.
//!
//! Run: cargo run -p net --example w540a_bench
//! Measures: spawn call latency, HTML clone/copy bytes (allocator bytes),
//! threads touched per navigation, join/preconnect latency, RSS.

use std::alloc::{GlobalAlloc, Layout, System};
use std::collections::HashMap;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use net::dns::{for_scope_with_resolver, DnsConfig, DnsFailure, DnsRecord, DnsResolver};
use net::{Client, ClientConfig, TlsConfig};
use url::Url;

struct Counting;
static ALLOC_BYTES: AtomicUsize = AtomicUsize::new(0);
static ALLOCS: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let p = System.alloc(layout);
        if !p.is_null() {
            ALLOC_BYTES.fetch_add(layout.size(), Ordering::Relaxed);
            ALLOCS.fetch_add(1, Ordering::Relaxed);
        }
        p
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        System.dealloc(ptr, layout);
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let p = System.realloc(ptr, layout, new_size);
        if !p.is_null() {
            if new_size > layout.size() {
                ALLOC_BYTES.fetch_add(new_size - layout.size(), Ordering::Relaxed);
            }
            ALLOCS.fetch_add(1, Ordering::Relaxed);
        }
        p
    }
}

#[global_allocator]
static A: Counting = Counting;

struct MapResolver {
    map: HashMap<String, u16>,
    delay: Duration,
    total: AtomicUsize,
    current: AtomicUsize,
    max: AtomicUsize,
}

impl MapResolver {
    fn new(map: HashMap<String, u16>, delay: Duration) -> Arc<Self> {
        Arc::new(Self {
            map,
            delay,
            total: AtomicUsize::new(0),
            current: AtomicUsize::new(0),
            max: AtomicUsize::new(0),
        })
    }
}

impl DnsResolver for MapResolver {
    fn resolve(&self, host: &str, port: u16) -> Result<Vec<DnsRecord>, DnsFailure> {
        let cur = self.current.fetch_add(1, Ordering::SeqCst) + 1;
        self.max.fetch_max(cur, Ordering::SeqCst);
        self.total.fetch_add(1, Ordering::SeqCst);
        if !self.delay.is_zero() {
            std::thread::sleep(self.delay);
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
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl Server {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let s = Arc::clone(&stop);
        let handle = std::thread::spawn(move || {
            let mut held: Vec<TcpStream> = Vec::new();
            while !s.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        stream.set_nonblocking(true).ok();
                        held.push(stream);
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    Err(_) => break,
                }
            }
            drop(held);
        });
        Self {
            port,
            stop,
            handle: Some(handle),
        }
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

fn threads_now() -> usize {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("Threads:"))
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|v| v.parse().ok())
        })
        .unwrap_or(0)
}

fn rss_kb() -> usize {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("VmRSS:"))
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|v| v.parse().ok())
        })
        .unwrap_or(0)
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

fn main() {
    // Keep resolver alive and allow only the bench's own threads.
    let doc_html: String = {
        let mut h = String::from("<!doctype html><html><head><title>t</title></head><body>");
        while h.len() < 100_000 {
            h.push_str("<p>hello world lorem ipsum dolor sit amet consectetur</p>");
        }
        h.push_str("</body></html>");
        h
    };

    // ---- Scenario 1: no-origin 100 KB doc, spawn call cost + threads ----
    {
        let resolver = MapResolver::new(HashMap::new(), Duration::ZERO);
        for_scope_with_resolver(PROFILE, "w540a-noext", resolver.clone(), DnsConfig::default());
        let client = client_for("w540a-noext");
        let base = Url::parse("http://doc.invalid/").unwrap();
        // warm lazy state
        let _ = net::preload::scan_origin_hints(&base, &doc_html);
        let t0 = threads_now();
        let b0 = ALLOC_BYTES.load(Ordering::Relaxed);
        let n = 50;
        let start = Instant::now();
        let mut handles = Vec::new();
        for _ in 0..n {
            if let Some(h) = client.spawn_preconnect_origins_from_html(&base, &doc_html) {
                handles.push(h);
            }
        }
        let call_us = start.elapsed().as_secs_f64() * 1e6 / n as f64;
        let peak_threads = threads_now().saturating_sub(t0);
        for h in handles {
            let _ = h.join();
        }
        let bytes_per_call = ALLOC_BYTES.load(Ordering::Relaxed).saturating_sub(b0) as f64 / n as f64;
        println!(
            "noext_100kb: spawn_call={:.1}us threads_peak=+{} alloc_bytes/call={:.0}",
            call_us, peak_threads, bytes_per_call
        );
    }

    // ---- Scenario 2: 100 KB doc with one external origin ----------------
    {
        let srv = Server::start();
        let mut map = HashMap::new();
        map.insert("ext.test".to_string(), srv.port);
        let resolver = MapResolver::new(map, Duration::from_millis(20));
        for_scope_with_resolver(PROFILE, "w540a-ext", resolver.clone(), DnsConfig::default());
        let client = client_for("w540a-ext");
        let base = Url::parse("http://doc.invalid/").unwrap();
        let mut html = doc_html.clone();
        html.push_str(&format!(
            r#"<link rel="preconnect" href="http://ext.test:{}/">"#,
            srv.port
        ));
        let _ = net::preload::scan_origin_hints(&base, &html);

        // warm
        let _ = client.spawn_preconnect_origins_from_html(&base, &html);

        let t0 = threads_now();
        let b0 = ALLOC_BYTES.load(Ordering::Relaxed);
        let n = 20;
        let start = Instant::now();
        let mut handles = Vec::new();
        for _ in 0..n {
            if let Some(h) = client.spawn_preconnect_origins_from_html(&base, &html) {
                handles.push(h);
            }
        }
        let call_us = start.elapsed().as_secs_f64() * 1e6 / n as f64;
        let peak_threads = threads_now().saturating_sub(t0);
        let join_start = Instant::now();
        let mut warmed = 0usize;
        for h in handles {
            warmed += h.join().unwrap_or(0);
        }
        let join_ms = join_start.elapsed().as_secs_f64() * 1e3;
        let bytes_per_call = ALLOC_BYTES.load(Ordering::Relaxed).saturating_sub(b0) as f64 / n as f64;
        println!(
            "ext_100kb_x{}: spawn_call={:.1}us threads_peak=+{} join_all={:.1}ms warmed={} alloc_bytes/call={:.0}",
            n, call_us, peak_threads, join_ms, warmed, bytes_per_call
        );
    }

    // ---- Scenario 3: cold unique-origin spawn+join: old vs new -----------
    {
        let mk_resolver = |tag: &str| {
            let srv = Server::start();
            let mut map = HashMap::new();
            for i in 0..20 {
                map.insert(format!("u{}.test", i), srv.port);
            }
            let resolver = MapResolver::new(map, Duration::from_millis(5));
            for_scope_with_resolver(PROFILE, tag, resolver.clone(), DnsConfig::default());
            let client = client_for(tag);
            let base = Url::parse("http://doc.invalid/").unwrap();
            (
                srv,
                client,
                base,
                r#"<html><head><link rel="preconnect" href="http://u"#.to_string(),
            )
        };
        // Old path replicated: full-HTML String clone + OS thread per call.
        let (_srv_old, c_old, base_old, prefix_old) = mk_resolver("w540a-old3");
        let mut old_samples = Vec::new();
        for i in 0..20 {
            let html = format!("{}{}.test:1/\"></head></html>", prefix_old, i);
            // Use the mapped origin port by resolving through the base host:
            // MapResolver ignores the port and maps host u{i}.test -> srv.port.
            let start = Instant::now();
            let h = {
                let mut worker = c_old.sibling();
                let base = base_old.clone();
                let html2 = html.clone();
                std::thread::Builder::new()
                    .name("kyvelix-preconnect".into())
                    .stack_size(512 * 1024)
                    .spawn(move || worker.preconnect_origins_from_html(&base, &html2))
                    .ok()
            };
            let _ = h.map(|h| h.join());
            old_samples.push(start.elapsed().as_secs_f64() * 1e3);
        }
        old_samples.sort_by(|a, b| a.partial_cmp(b).unwrap());

        let (_srv_new, client, base, prefix) = mk_resolver("w540a-new3");
        let mut new_samples = Vec::new();
        for i in 0..20 {
            let html = format!("{}{}.test:1/\"></head></html>", prefix, i);
            let start = Instant::now();
            if let Some(h) = client.spawn_preconnect_origins_from_html(&base, &html) {
                let _ = h.join();
            }
            new_samples.push(start.elapsed().as_secs_f64() * 1e3);
        }
        new_samples.sort_by(|a, b| a.partial_cmp(b).unwrap());
        println!(
            "cold_unique spawn+join median old={:.2}ms new={:.2}ms | p95 old={:.2}ms new={:.2}ms | rss={}KB threads={}",
            old_samples[10],
            new_samples[10],
            old_samples[19],
            new_samples[19],
            rss_kb(),
            threads_now()
        );
    }
}
