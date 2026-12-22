//! KYVELIX-W558A: before/after microbenchmarks for net internal bottlenecks.
//! Debug-build timings (relative comparison only). No network I/O.

use std::hint::black_box;
use std::time::Instant;

use net::cache::HttpCache;
use net::cookies::CookieJar;
use net::headers::Headers;
use net::h1::{Request, Response};
use url::Url;

fn cookie_lookup(n: usize, iters: usize) -> (usize, f64) {
    let mut jar = CookieJar::new();
    let target = Url::parse("http://target.example.com/app/x").unwrap();
    for i in 0..n.saturating_sub(1) {
        let host = format!("d{i}.example.com");
        let u = Url::parse(&format!("http://{host}/")).unwrap();
        jar.set_from_header(&u, &format!("c{i}=v{i}; Path=/"));
    }
    // Insert the target cookie last so the bounded jar keeps it even when
    // n exceeds the global cookie cap (pre-fix benchmark inserted it first).
    jar.set_from_header(&target, "sid=abc; Path=/");
    // Warm any lazy state.
    let warm = jar.header_for(&target);
    let t0 = Instant::now();
    for _ in 0..iters {
        black_box(jar.header_for(&target));
    }
    let ms = t0.elapsed().as_secs_f64() * 1000.0;
    (jar.len(), if warm.is_some() { ms } else { -1.0 })
}

fn mk_response(body: Vec<u8>, max_age: u64) -> Response {
    let mut headers = Headers::new();
    headers.set("Cache-Control", format!("max-age={max_age}"));
    Response {
        status: 200,
        reason: "OK".into(),
        http_minor: 1,
        headers,
        body,
        keep_alive: true,
    }
}

fn cache_evict_bench(entries: usize, body_len: usize, extra: usize) -> (usize, f64) {
    let cap = entries * body_len;
    let mut cache = HttpCache::new(cap);
    let req = Request::get(Url::parse("http://cache.example/").unwrap());
    for i in 0..entries {
        let key = HttpCache::key("GET", &format!("http://cache.example/{i}"));
        cache.put(
            key,
            "GET",
            &req,
            &mk_response(vec![b'a'; body_len], 60 + (i as u64 % 17)),
        );
    }
    let before_len = cache.len();
    let t0 = Instant::now();
    for i in 0..extra {
        let key = HttpCache::key("GET", &format!("http://cache.example/x{i}"));
        let r = mk_response(vec![b'b'; body_len], 120 + (i as u64 % 13));
        cache.put(key, "GET", &req, &r);
    }
    let ms = t0.elapsed().as_secs_f64() * 1000.0;
    (before_len, ms)
}

fn cache_bulk_victim_bench(entries: usize, body_len: usize, big_len: usize) -> f64 {
    let cap = entries * body_len;
    let mut cache = HttpCache::new(cap);
    let req = Request::get(Url::parse("http://cache.example/").unwrap());
    for i in 0..entries {
        let key = HttpCache::key("GET", &format!("http://cache.example/b{i}"));
        cache.put(
            key,
            "GET",
            &req,
            &mk_response(vec![b'a'; body_len], 60 + (i as u64 % 17)),
        );
    }
    let t0 = Instant::now();
    cache.put(
        "GET http://cache.example/big".to_string(),
        "GET",
        &req,
        &mk_response(vec![b'z'; big_len], 600),
    );
    t0.elapsed().as_secs_f64() * 1000.0
}

fn env_read_bench(iters: usize) -> (f64, f64) {
    let t0 = Instant::now();
    let mut acc = 0usize;
    for _ in 0..iters {
        if net::dns::dns_cache_enabled() {
            acc += 1;
        }
        if net::preload::auto_preconnect_enabled() {
            acc += 1;
        }
    }
    let ns = t0.elapsed().as_nanos() as f64 / (iters as f64 * 2.0);
    black_box(acc);
    (ns, 0.0)
}

fn main() {
    for n in [1_000usize, 10_000usize] {
        let iters = 200;
        let (stored, ms) = cookie_lookup(n, iters);
        println!(
            "cookie_lookup n={n} stored={stored} iters={iters} total_ms={ms:.3} per_us={:.3}",
            ms * 1000.0 / iters as f64
        );
    }
    let (len, ms) = cache_evict_bench(1024, 1024, 1024);
    println!("cache_evict cap=1MiB pre_len={len} extra=1024 total_ms={ms:.3}");
    let ms2 = cache_bulk_victim_bench(1024, 1024, 512 * 1024);
    println!("cache_bulk_victims 512KiB_insert total_ms={ms2:.3}");
    let (ns1, _) = env_read_bench(100_000);
    println!("env_read two_flags per_call_ns={ns1:.2}");
    // Also expose the raw libc getenv path in the same build for reference.
    let t0 = Instant::now();
    let mut acc = 0usize;
    for _ in 0..100_000 {
        if std::env::var_os("KYVELIX_NET_PREWARM").is_none() {
            acc += 1;
        }
    }
    println!(
        "env_read raw_var_os per_call_ns={:.2}",
        t0.elapsed().as_nanos() as f64 / 100_000.0
    );
    black_box(acc);
}
