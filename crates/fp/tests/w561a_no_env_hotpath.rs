//! KYVELIX-W561A — no process-env mutation on the viewport/seed hot path.
//!
//! Multiple threads/personas concurrently publish active viewports through
//! `publish_active_viewport`, `publish_persona_viewport`,
//! `apply_scrape_viewport_env`, `PersonaRegistry::sync_scrape_env` and the
//! W521A thread-local guards while reader threads consume the active viewport
//! and hand it explicitly to layout. Process-global `KYVELIX_SCRAPE_*`
//! viewport/seed vars are set to sentinels and must remain byte-identical
//! throughout (the pre-W561A code called `std::env::set_var` under a mutex,
//! which still raced with concurrent `getenv` on other threads).

use fp::persona::{Persona, PersonaProfile};
use fp::registry::PersonaRegistry;
use fp::scrape::{self, ScrapeViewport};
use layout::stub::{stub_geometry_for_node, StubGeometryConfig};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

const KEYS: [&str; 5] = [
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
            saved: KEYS.iter().map(|k| (*k, std::env::var(k).ok())).collect(),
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

fn snapshot() -> Vec<Option<String>> {
    KEYS.iter().map(|k| std::env::var(k).ok()).collect()
}

fn personas() -> Vec<Persona> {
    vec![
        Persona::from_profile(PersonaProfile::Chrome131Win11, 0xDEAD_BEEF_1234_5678),
        Persona::from_profile(PersonaProfile::Chrome131MacOS, 0x1111_2222_3333_4444),
        Persona::from_profile(PersonaProfile::Chrome131Linux, 0x5555_6666_7777_8888),
        Persona::from_profile(PersonaProfile::Chrome131Android, 0x9999_AAAA_BBBB_CCCC),
    ]
}

fn to_layout_cfg(v: ScrapeViewport) -> StubGeometryConfig {
    StubGeometryConfig {
        viewport_width: v.inner_width as f32,
        viewport_height: v.inner_height as f32,
        persona_seed: v.persona_seed,
    }
}

#[test]
fn w561a_no_env_writes_across_threads_personas_and_layout_consumers() {
    let _g = EnvGuard::new();
    std::env::set_var(scrape::ENV_STUB_GEOMETRY, "1");
    std::env::set_var(scrape::ENV_VIEWPORT_WIDTH, "777");
    std::env::set_var(scrape::ENV_VIEWPORT_HEIGHT, "888");
    std::env::set_var(scrape::ENV_PERSONA_SEED, "0x99");
    std::env::set_var(scrape::ENV_VIEWPORT_SPEC, "777,888,0x99");
    let sentinel = snapshot();

    // Layout cold env snapshot is read ONCE (W542A packed spec preserved);
    // later env changes / publications never affect it and it reads no env.
    let cold = StubGeometryConfig::from_env();
    assert_eq!(cold.effective_viewport(), (777.0, 888.0));
    assert_eq!(cold.persona_seed, 0x99);
    assert_eq!(snapshot(), sentinel);

    let ps = personas();
    let views: Vec<ScrapeViewport> = ps.iter().map(|p| p.scrape_viewport()).collect();
    let views = Arc::new(views);

    let mut reg = PersonaRegistry::new();
    for p in &ps {
        reg.register(p.clone());
    }
    assert!(reg.set_active(&ps[0].id));
    let reg = Arc::new(Mutex::new(reg));

    let stop = Arc::new(AtomicBool::new(false));
    let reads = Arc::new(AtomicU64::new(0));
    let mismatches = Arc::new(AtomicU64::new(0));

    // Writer threads: each loops over a different persona and exercises every
    // publication/thread-local API.
    let mut writers = Vec::new();
    for i in 0..ps.len() {
        let p = ps[i].clone();
        let v = views[i];
        let views = Arc::clone(&views);
        let reg = Arc::clone(&reg);
        writers.push(std::thread::spawn(move || {
            for n in 0..2000usize {
                match n % 4 {
                    0 => scrape::publish_active_viewport(Some(views[(i + n / 4) % views.len()])),
                    1 => {
                        scrape::publish_persona_viewport(&p);
                    }
                    2 => {
                        let published = scrape::apply_scrape_viewport_env(&p);
                        assert_eq!(published, v);
                    }
                    _ => {
                        fp::with_persona_viewport(&p, || {
                            assert_eq!(scrape::active_scrape_viewport(), Some(v));
                            let got = reg.lock().unwrap().sync_scrape_env();
                            assert_eq!(got, Some(v));
                        });
                    }
                }
            }
        }));
    }

    // Reader threads: consume active viewport explicitly into layout; verify
    // thread-local override isolation and cold env snapshot stability.
    //
    // KYVELIX-W764A: pin the slot before the readers exist and make each
    // reader do at least ONE iteration (`do … while` shape below).
    // The liveness assertion used to depend on readers being scheduled while
    // the writers were still running: on a loaded box the four writer threads
    // can finish all 2000 iterations first, `stop` flips, and every reader
    // then exits its `while` on the first check with `reads == 0` — a false
    // FAIL in CI ("readers must observe active viewport", fp job
    // ba07db98daca4b724b087d102a8b2b441b2fb76c) with no product regression.
    // No writer ever publishes `None`, so a pinned `Some` keeps every
    // iteration meaningful while preserving the env-immutability contract.
    scrape::publish_active_viewport(Some(views[0]));
    let mut readers = Vec::new();
    for i in 0..3usize {
        let views = Arc::clone(&views);
        let stop = Arc::clone(&stop);
        let reads = Arc::clone(&reads);
        let mismatches = Arc::clone(&mismatches);
        readers.push(std::thread::spawn(move || {
            let doc = dom::parse_html("<!doctype html><html><body><div id=x>x</div></body></html>");
            let root = doc.document_element().unwrap();
            let local = views[(i + 1) % views.len()];
            // Bounded: a reader that cannot observe a viewport must not spin
            // forever (the slot is pinned Some above, so the normal path exits
            // as soon as `stop` flips).
            let mut spins = 0usize;
            while (!stop.load(Ordering::Relaxed) || reads.load(Ordering::Relaxed) == 0)
                && spins < 100_000
            {
                spins += 1;
                let Some(v) = scrape::active_scrape_viewport() else { continue };
                let complete = views.iter().any(|x| *x == v);
                let sg = stub_geometry_for_node(&doc, root, &to_layout_cfg(v));
                let ok = complete
                    && sg.map(|g| {
                        g.viewport_width == v.inner_width as f32
                            && g.viewport_height == v.inner_height as f32
                            && g.persona_seed == v.persona_seed
                    }) == Some(true);
                // Thread-local override must stay isolated from global churn.
                let thread_ok = fp::with_scrape_viewport(local, || {
                    scrape::active_scrape_viewport() == Some(local)
                });
                let cold_ok = {
                    let c = StubGeometryConfig::from_env();
                    c.effective_viewport() == (777.0, 888.0) && c.persona_seed == 0x99
                };
                reads.fetch_add(1, Ordering::Relaxed);
                if !ok || !thread_ok || !cold_ok {
                    mismatches.fetch_add(1, Ordering::Relaxed);
                }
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

    assert!(reads.load(Ordering::Relaxed) > 0, "readers must observe active viewport");
    assert_eq!(
        mismatches.load(Ordering::Relaxed),
        0,
        "explicit viewport/seed handoff or thread-local isolation mismatch"
    );
    let slot = scrape::active_scrape_viewport_global().expect("global slot set");
    assert!(views.iter().any(|v| *v == slot), "global slot must be a complete viewport");
    assert_eq!(snapshot(), sentinel, "W561A: hot path mutated process env");

    scrape::clear_scrape_env();
    assert_eq!(scrape::active_scrape_viewport_global(), None);
    assert_eq!(snapshot(), sentinel, "clear_scrape_env must not mutate process env");
}
