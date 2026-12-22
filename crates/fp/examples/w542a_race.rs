//! KYVELIX-W542A / W561A — viewport publication race probe.
//!
//! Writer threads concurrently publish distinct persona viewports through
//! `fp::scrape::publish_active_viewport`; reader threads consume
//! `active_scrape_viewport()` and hand it explicitly to layout
//! (`StubGeometryConfig` -> `stub_geometry_for_node`), counting any missing or
//! torn/mixed triple. W561A: process env sentinels must stay unchanged (no
//! `set_var` on the hot path).
//!
//! Run: cargo run -p fp --example w542a_race --release

use fp::persona::{Persona, PersonaProfile};
use fp::scrape::{self, ScrapeViewport};
use layout::stub::{stub_geometry_for_node, StubGeometryConfig};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

const KEYS: [&str; 4] = [
    scrape::ENV_VIEWPORT_WIDTH,
    scrape::ENV_VIEWPORT_HEIGHT,
    scrape::ENV_PERSONA_SEED,
    scrape::ENV_VIEWPORT_SPEC,
];

fn snapshot() -> Vec<Option<String>> {
    KEYS.iter().map(|k| std::env::var(k).ok()).collect()
}

fn main() {
    std::env::set_var(scrape::ENV_STUB_GEOMETRY, "1");
    std::env::set_var(scrape::ENV_VIEWPORT_WIDTH, "9001");
    std::env::set_var(scrape::ENV_VIEWPORT_HEIGHT, "9002");
    std::env::set_var(scrape::ENV_PERSONA_SEED, "0x9003");
    std::env::set_var(scrape::ENV_VIEWPORT_SPEC, "9001,9002,0x9003");
    let sentinel = snapshot();
    let personas: Vec<Persona> = vec![
        Persona::from_profile(PersonaProfile::Chrome131Win11, 0xDEAD_BEEF_1234_5678),
        Persona::from_profile(PersonaProfile::Chrome131MacOS, 0x1111_2222_3333_4444),
        Persona::from_profile(PersonaProfile::Chrome131Linux, 0x5555_6666_7777_8888),
        Persona::from_profile(PersonaProfile::Chrome131Android, 0x9999_AAAA_BBBB_CCCC),
    ];
    let views: Vec<ScrapeViewport> = personas.iter().map(|p| p.scrape_viewport()).collect();
    let views = Arc::new(views);

    // Prime the publication so early readers already have a complete triple.
    scrape::publish_active_viewport(Some(views[0]));

    let stop = Arc::new(AtomicBool::new(false));
    let reads = Arc::new(AtomicU64::new(0));
    let torn = Arc::new(AtomicU64::new(0));
    let reader_count = 4usize;
    let mut readers = Vec::new();
    for _ in 0..reader_count {
        let views = Arc::clone(&views);
        let stop = Arc::clone(&stop);
        let reads = Arc::clone(&reads);
        let torn = Arc::clone(&torn);
        readers.push(std::thread::spawn(move || {
            let doc = dom::parse_html("<!doctype html><html><body><div id=x>x</div></body></html>");
            let root = doc.document_element().unwrap();
            while !stop.load(Ordering::Relaxed) {
                let Some(v) = scrape::active_scrape_viewport() else {
                    reads.fetch_add(1, Ordering::Relaxed);
                    torn.fetch_add(1, Ordering::Relaxed);
                    continue;
                };
                let cfg = StubGeometryConfig {
                    viewport_width: v.inner_width as f32,
                    viewport_height: v.inner_height as f32,
                    persona_seed: v.persona_seed,
                };
                let ok = views.iter().any(|x| *x == v)
                    && stub_geometry_for_node(&doc, root, &cfg)
                        .map(|g| {
                            g.viewport_width == cfg.viewport_width
                                && g.viewport_height == cfg.viewport_height
                                && g.persona_seed == cfg.persona_seed
                        })
                        .unwrap_or(false);
                reads.fetch_add(1, Ordering::Relaxed);
                if !ok {
                    torn.fetch_add(1, Ordering::Relaxed);
                }
            }
        }));
    }

    let writer_iters = 20_000u32;
    let mut writers = Vec::new();
    for i in 0..views.len() {
        let views = Arc::clone(&views);
        writers.push(std::thread::spawn(move || {
            for n in 0..writer_iters {
                let idx = (i + n as usize) % views.len();
                scrape::publish_active_viewport(Some(views[idx]));
            }
        }));
    }
    for w in writers {
        w.join().unwrap();
    }
    stop.store(true, Ordering::Relaxed);
    for r in readers {
        r.join().unwrap();
    }
    let reads = reads.load(Ordering::Relaxed);
    let torn = torn.load(Ordering::Relaxed);
    let env_unchanged = snapshot() == sentinel;
    println!(
        "W561A_RACE writers={} readers={} writes_per_writer={} layout_reads={} torn_reads={} env_unchanged={}",
        views.len(),
        reader_count,
        writer_iters,
        reads,
        torn,
        env_unchanged
    );
    scrape::clear_scrape_env();
    if torn > 0 || !env_unchanged {
        std::process::exit(1);
    }
}
