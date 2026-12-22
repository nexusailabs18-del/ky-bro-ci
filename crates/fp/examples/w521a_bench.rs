//! KYVELIX-W521A — fp scrape viewport/seed publication benchmark (fp-owned).
//!
//! Measures global/thread-local viewport lookup, publication (env mirror),
//! sync_scrape_env, and prelude identity so before/after runs compare.
//!
//! Run: cargo run -p fp --example w521a_bench --release

use fp::persona::{Persona, PersonaProfile};
use fp::prelude::fingerprint_prelude;
use fp::registry::PersonaRegistry;
use fp::scrape::{self, ScrapeViewport};
use std::hint::black_box;
use std::time::Instant;

fn fnv1a(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

fn rss_kb() -> u64 {
    let s = std::fs::read_to_string("/proc/self/statm").unwrap_or_default();
    let pages: u64 = s
        .split_whitespace()
        .nth(1)
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    pages * 4
}

fn bench<F: FnMut()>(name: &str, iters: u32, mut f: F) -> f64 {
    // warmup
    for _ in 0..(iters / 10).max(1) {
        f();
    }
    let t = Instant::now();
    for _ in 0..iters {
        f();
    }
    let ns = t.elapsed().as_nanos() as f64 / iters as f64;
    println!("{name}: {ns:.1} ns/op ({iters} iters)");
    ns
}

fn main() {
    std::env::set_var(scrape::ENV_STUB_GEOMETRY, "1");
    let p1 = Persona::from_profile(PersonaProfile::Chrome131Win11, 0xDEAD_BEEF_1234_5678);
    let p2 = Persona::from_profile(PersonaProfile::Chrome131Android, 0x2222_3333_4444_5555);
    let v1 = p1.scrape_viewport();
    let v2 = p2.scrape_viewport();

    let rss0 = rss_kb();
    scrape::publish_active_viewport(Some(v1));
    let rss1 = rss_kb();

    // 1. Global lookup (no thread-local override).
    bench("active_scrape_viewport(global)", 1_000_000, || {
        black_box(scrape::active_scrape_viewport());
    });

    // 1b. Thread-local override lookup (W521A).
    fp::with_scrape_viewport(v1, || {
        bench("active_scrape_viewport(thread-local)", 1_000_000, || {
            black_box(scrape::active_scrape_viewport());
        });
    });

    // 2. Publish same viewport repeatedly (env mirror already in sync).
    bench("publish_active_viewport(same)", 200_000, || {
        scrape::publish_active_viewport(Some(v1));
    });

    // 3. Publish alternating personas (env mirror changes each call).
    let mut flip = false;
    bench("publish_active_viewport(alternating)", 100_000, || {
        flip = !flip;
        scrape::publish_active_viewport(Some(if flip { v1 } else { v2 }));
    });

    // 4. Explicit env apply.
    bench("apply_scrape_viewport_env", 100_000, || {
        black_box(scrape::apply_scrape_viewport_env(&p1));
    });

    // 5. Registry sync_scrape_env.
    let mut reg = PersonaRegistry::new();
    reg.register(p1.clone());
    reg.set_active(&p1.id);
    bench("registry.sync_scrape_env", 100_000, || {
        black_box(reg.sync_scrape_env());
    });

    // Prelude identity (must stay unchanged by W521A).
    let prelude = fingerprint_prelude(&p1);
    println!(
        "prelude: len={} fnv1a={:016x}",
        prelude.len(),
        fnv1a(prelude.as_bytes())
    );
    println!(
        "ScrapeViewport size={} align={} rss_before={}KB rss_after_publish={}KB",
        std::mem::size_of::<ScrapeViewport>(),
        std::mem::align_of::<ScrapeViewport>(),
        rss0,
        rss1
    );
    scrape::clear_scrape_env();
}
