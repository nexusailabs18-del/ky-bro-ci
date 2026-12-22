//! KYVELIX-W542A / W561A — viewport publication without process env mutation.
//!
//! W542A added a packed `KYVELIX_SCRAPE_VIEWPORT_SPEC` snapshot that layout
//! parsed. W560A/W558A/W556A found fp's `std::env::set_var` still raced with
//! layout `getenv` on other threads, so W561A removes env mutation from the
//! hot path entirely: fp publishes into the in-process slot only, layout reads
//! a cold env snapshot once via `OnceLock` (keeping W542A packed-spec
//! precedence for that cold config), and hot callers hand viewport/seed to
//! layout explicitly via `StubGeometryConfig`.

use fp::persona::{Persona, PersonaProfile};
use fp::scrape::{self, ScrapeViewport};
use layout::stub::{stub_geometry_for_node, StubGeometryConfig};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

fn personas() -> Vec<Persona> {
    vec![
        Persona::from_profile(PersonaProfile::Chrome131Win11, 0xDEAD_BEEF_1234_5678),
        Persona::from_profile(PersonaProfile::Chrome131MacOS, 0x1111_2222_3333_4444),
        Persona::from_profile(PersonaProfile::Chrome131Linux, 0x5555_6666_7777_8888),
        Persona::from_profile(PersonaProfile::Chrome131Android, 0x9999_AAAA_BBBB_CCCC),
    ]
}

const ENV_KEYS: [&str; 5] = [
    scrape::ENV_STUB_GEOMETRY,
    scrape::ENV_VIEWPORT_WIDTH,
    scrape::ENV_VIEWPORT_HEIGHT,
    scrape::ENV_PERSONA_SEED,
    scrape::ENV_VIEWPORT_SPEC,
];

struct EnvGuard {
    saved: Vec<(&'static str, Option<String>)>,
}

impl EnvGuard {
    fn new() -> Self {
        Self {
            saved: ENV_KEYS.iter().map(|k| (*k, std::env::var(k).ok())).collect(),
        }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        scrape::publish_active_viewport(None);
        scrape::clear_thread_scrape_viewport();
        for (k, v) in &self.saved {
            match v {
                Some(s) => std::env::set_var(k, s),
                None => std::env::remove_var(k),
            }
        }
    }
}

fn install_sentinel() -> Vec<Option<String>> {
    std::env::set_var(scrape::ENV_STUB_GEOMETRY, "1");
    std::env::set_var(scrape::ENV_VIEWPORT_WIDTH, "777");
    std::env::set_var(scrape::ENV_VIEWPORT_HEIGHT, "888");
    std::env::set_var(scrape::ENV_PERSONA_SEED, "0x99");
    std::env::set_var(scrape::ENV_VIEWPORT_SPEC, "777,888,0x99");
    snapshot()
}

fn snapshot() -> Vec<Option<String>> {
    ENV_KEYS.iter().map(|k| std::env::var(k).ok()).collect()
}

#[test]
fn w542a_packed_spec_cold_config_preferred_and_publish_never_writes_env() {
    let _g = EnvGuard::new();
    let sentinel = install_sentinel();
    let p = personas().remove(0);
    let v = p.scrape_viewport();

    // Hot-path publication updates only the in-process slot.
    scrape::publish_active_viewport(Some(v));
    assert_eq!(scrape::active_scrape_viewport_global(), Some(v));
    assert_eq!(snapshot(), sentinel, "publish_active_viewport must not mutate process env");

    // W542A packed spec remains the cold config contract for layout: prefer
    // the complete packed snapshot over conflicting legacy vars.
    std::env::set_var(scrape::ENV_VIEWPORT_WIDTH, "333");
    std::env::set_var(scrape::ENV_VIEWPORT_HEIGHT, "444");
    std::env::set_var(scrape::ENV_PERSONA_SEED, "0x55");
    std::env::set_var(scrape::ENV_VIEWPORT_SPEC, &v.packed_spec());
    let cfg = StubGeometryConfig::from_env_uncached();
    assert_eq!(cfg.effective_viewport(), (v.inner_width as f32, v.inner_height as f32));
    assert_eq!(cfg.persona_seed, v.persona_seed);

    // Clearing the in-process slot does not touch process env either.
    let before_clear = snapshot();
    scrape::clear_scrape_env();
    assert_eq!(scrape::active_scrape_viewport_global(), None);
    assert_eq!(snapshot(), before_clear, "clear_scrape_env must not mutate process env");
}

#[test]
fn w542a_concurrent_publish_and_explicit_layout_config_never_torn() {
    let _g = EnvGuard::new();
    let sentinel = install_sentinel();
    let ps = personas();
    let views: Vec<ScrapeViewport> = ps.iter().map(|p| p.scrape_viewport()).collect();
    let views = Arc::new(views);
    scrape::publish_active_viewport(Some(views[0]));

    let stop = Arc::new(AtomicBool::new(false));
    let reads = Arc::new(AtomicU64::new(0));
    let torn = Arc::new(AtomicU64::new(0));
    let mut readers = Vec::new();
    for _ in 0..3 {
        let views = Arc::clone(&views);
        let stop = Arc::clone(&stop);
        let reads = Arc::clone(&reads);
        let torn = Arc::clone(&torn);
        readers.push(std::thread::spawn(move || {
            let doc = dom::parse_html("<!doctype html><html><body><div id=x>x</div></body></html>");
            let root = doc.document_element().unwrap();
            while !stop.load(Ordering::Relaxed) {
                let Some(v) = scrape::active_scrape_viewport() else { continue };
                let cfg = StubGeometryConfig {
                    viewport_width: v.inner_width as f32,
                    viewport_height: v.inner_height as f32,
                    persona_seed: v.persona_seed,
                };
                let ok = views.iter().any(|x| *x == v)
                    && stub_geometry_for_node(&doc, root, &cfg)
                        .map(|sg| {
                            sg.viewport_width == v.inner_width as f32
                                && sg.viewport_height == v.inner_height as f32
                                && sg.persona_seed == v.persona_seed
                        })
                        .unwrap_or(false);
                reads.fetch_add(1, Ordering::Relaxed);
                if !ok {
                    torn.fetch_add(1, Ordering::Relaxed);
                }
            }
        }));
    }

    let writers: Vec<_> = (0..views.len())
        .map(|i| {
            let views = Arc::clone(&views);
            std::thread::spawn(move || {
                for n in 0..4000usize {
                    scrape::publish_active_viewport(Some(views[(i + n) % views.len()]));
                }
            })
        })
        .collect();
    for w in writers {
        w.join().unwrap();
    }
    stop.store(true, Ordering::Relaxed);
    for r in readers {
        r.join().unwrap();
    }
    assert!(reads.load(Ordering::Relaxed) > 0, "readers must observe active viewport");
    assert_eq!(
        torn.load(Ordering::Relaxed),
        0,
        "reader observed a torn/mixed viewport triple"
    );
    assert_eq!(snapshot(), sentinel, "concurrent publication must not mutate process env");
}
