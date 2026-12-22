//! KYVELIX-W521A — concurrent persona viewport/seed publication tests.
//!
//! W518A finding: `publish_active_viewport` wrote the three layout-stub env
//! vars after releasing the active-slot lock, so concurrent tabs/personas
//! could observe a torn or cross-persona `(width, height, seed)` triple, and
//! `active_scrape_viewport()` had no per-thread isolation. These tests cover
//! the per-thread override API and serialized publication.

use fp::persona::{Persona, PersonaProfile};
use fp::registry::PersonaRegistry;
use fp::scrape::{self, ScrapeViewport};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

fn personas() -> Vec<Persona> {
    vec![
        Persona::from_profile(PersonaProfile::Chrome131Win11, 0xDEAD_BEEF_1234_5678),
        Persona::from_profile(PersonaProfile::Chrome131MacOS, 0x1111_2222_3333_4444),
        Persona::from_profile(PersonaProfile::Chrome131Linux, 0x5555_6666_7777_8888),
        Persona::from_profile(PersonaProfile::Chrome131Android, 0x9999_AAAA_BBBB_CCCC),
    ]
}

const VIEWPORT_ENV_KEYS: [&str; 4] = [
    scrape::ENV_VIEWPORT_WIDTH,
    scrape::ENV_VIEWPORT_HEIGHT,
    scrape::ENV_PERSONA_SEED,
    scrape::ENV_VIEWPORT_SPEC,
];

/// Install sentinel viewport env values so any hot-path env mutation is
/// observable; returns the snapshot to compare against.
fn install_env_sentinel() -> Vec<Option<String>> {
    std::env::set_var(scrape::ENV_VIEWPORT_WIDTH, "9001");
    std::env::set_var(scrape::ENV_VIEWPORT_HEIGHT, "9002");
    std::env::set_var(scrape::ENV_PERSONA_SEED, "0x9003");
    std::env::set_var(scrape::ENV_VIEWPORT_SPEC, "9001,9002,0x9003");
    snapshot_env()
}

fn snapshot_env() -> Vec<Option<String>> {
    VIEWPORT_ENV_KEYS.iter().map(|k| std::env::var(k).ok()).collect()
}

fn assert_env_unchanged(sentinel: &[Option<String>], ctx: &str) {
    assert_eq!(
        &snapshot_env(),
        sentinel,
        "W561A: process env mutated on hot path ({ctx})"
    );
}

struct EnvRestore {
    saved: Vec<(&'static str, Option<String>)>,
}

impl EnvRestore {
    fn new(keys: &[&'static str]) -> Self {
        Self {
            saved: keys.iter().map(|k| (*k, std::env::var(k).ok())).collect(),
        }
    }
}

impl Drop for EnvRestore {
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

fn env_guard() -> EnvRestore {
    EnvRestore::new(&[
        scrape::ENV_STUB_GEOMETRY,
        scrape::ENV_VIEWPORT_WIDTH,
        scrape::ENV_VIEWPORT_HEIGHT,
        scrape::ENV_PERSONA_SEED,
        scrape::ENV_VIEWPORT_SPEC,
    ])
}

#[test]
fn w521a_thread_local_viewport_isolated_across_threads() {
    let _g = env_guard();
    std::env::set_var(scrape::ENV_STUB_GEOMETRY, "1");
    let ps = personas();
    let views: Vec<ScrapeViewport> = ps.iter().map(|p| p.scrape_viewport()).collect();
    let global = views[0];
    scrape::publish_active_viewport(Some(global));

    let stop = Arc::new(AtomicBool::new(false));
    let mut handles = Vec::new();
    let n = views.len();
    for (i, p) in ps.iter().cloned().enumerate() {
        let v = views[i];
        let other = views[(i + 1) % n];
        let stop = Arc::clone(&stop);
        handles.push(std::thread::spawn(move || {
            for _ in 0..2000 {
                fp::with_persona_viewport(&p, || {
                    assert_eq!(scrape::active_scrape_viewport(), Some(v));
                    assert_eq!(scrape::thread_scrape_viewport(), Some(v));
                    // Nested guard restores the outer override.
                    fp::with_scrape_viewport(other, || {
                        assert_eq!(scrape::active_scrape_viewport(), Some(other));
                    });
                    assert_eq!(scrape::active_scrape_viewport(), Some(v));
                });
                if stop.load(Ordering::Relaxed) {
                    break;
                }
            }
            // Guard restored the previous (None) override.
            assert_eq!(scrape::thread_scrape_viewport(), None);
        }));
    }
    // Concurrently churn the process-global slot; thread-local threads must
    // never observe it.
    for _ in 0..2000 {
        scrape::publish_active_viewport(Some(global));
    }
    stop.store(true, Ordering::Relaxed);
    for h in handles {
        h.join().unwrap();
    }
    assert_eq!(scrape::active_scrape_viewport_global(), Some(global));
}

#[test]
fn w521a_thread_local_guard_restores_on_panic() {
    let _g = env_guard();
    let ps = personas();
    let v = ps[1].scrape_viewport();
    let res = std::panic::catch_unwind(|| {
        fp::with_scrape_viewport(v, || {
            assert_eq!(scrape::active_scrape_viewport(), Some(v));
            panic!("boom");
        });
    });
    assert!(res.is_err());
    assert_eq!(scrape::thread_scrape_viewport(), None);
}

#[test]
fn w521a_concurrent_publication_never_torn() {
    let _g = env_guard();
    std::env::set_var(scrape::ENV_STUB_GEOMETRY, "1");
    let sentinel = install_env_sentinel();
    let ps = personas();
    let views: Vec<ScrapeViewport> = ps.iter().map(|p| p.scrape_viewport()).collect();
    let views = Arc::new(views);

    let rounds = 120u32;
    let per_thread = 200u32;
    for _ in 0..rounds {
        let mut handles = Vec::new();
        for i in 0..views.len() {
            let views = Arc::clone(&views);
            handles.push(std::thread::spawn(move || {
                let v = views[i];
                for _ in 0..per_thread {
                    scrape::publish_active_viewport(Some(v));
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        let slot = scrape::active_scrape_viewport_global();
        let slot = slot.expect("global slot must be set");
        assert!(
            views.iter().any(|v| *v == slot),
            "global slot is not a complete persona viewport: {slot:?}"
        );
    }
    assert_env_unchanged(&sentinel, "concurrent publication");
}

#[test]
fn w521a_sync_scrape_env_uses_thread_override_and_is_serialized() {
    let _g = env_guard();
    std::env::set_var(scrape::ENV_STUB_GEOMETRY, "1");
    let sentinel = install_env_sentinel();
    let ps = personas();
    let views: Vec<ScrapeViewport> = ps.iter().map(|p| p.scrape_viewport()).collect();

    let mut reg = PersonaRegistry::new();
    for p in &ps {
        reg.register(p.clone());
    }
    assert!(reg.set_active(&ps[0].id));
    assert_eq!(scrape::active_scrape_viewport_global(), Some(views[0]));

    // No thread override: sync publishes the registry's active persona.
    assert_eq!(reg.sync_scrape_env(), Some(views[0]));
    assert_eq!(scrape::active_scrape_viewport_global(), Some(views[0]));

    // Thread override: sync publishes that thread's persona viewport.
    let got = fp::with_persona_viewport(&ps[2], || reg.sync_scrape_env());
    assert_eq!(got, Some(views[2]));
    assert_eq!(scrape::active_scrape_viewport_global(), Some(views[2]));
    assert_env_unchanged(&sentinel, "sync_scrape_env");

    // Concurrent sync from threads with distinct thread-local personas: the
    // final global slot must be one complete persona.
    let reg = Arc::new(std::sync::Mutex::new(reg));
    let mut handles = Vec::new();
    for i in 0..ps.len() {
        let reg = Arc::clone(&reg);
        let p = ps[i].clone();
        let expected = views[i];
        handles.push(std::thread::spawn(move || {
            fp::with_persona_viewport(&p, || {
                for _ in 0..500 {
                    let v = reg.lock().unwrap().sync_scrape_env();
                    assert_eq!(v, Some(expected));
                }
            });
        }));
    }
    for h in handles {
        h.join().unwrap();
    }
    let slot = scrape::active_scrape_viewport_global().expect("slot set");
    assert!(views.iter().any(|v| *v == slot));
    assert_env_unchanged(&sentinel, "concurrent sync_scrape_env");
}

#[test]
fn w521a_clear_and_publish_serialized() {
    let _g = env_guard();
    std::env::set_var(scrape::ENV_STUB_GEOMETRY, "1");
    let sentinel = install_env_sentinel();
    let ps = personas();
    let views: Vec<ScrapeViewport> = ps.iter().map(|p| p.scrape_viewport()).collect();
    let views = Arc::new(views);

    let mut handles = Vec::new();
    for i in 0..views.len() {
        let views = Arc::clone(&views);
        handles.push(std::thread::spawn(move || {
            for _ in 0..1000 {
                scrape::publish_active_viewport(Some(views[i]));
                if i % 2 == 0 {
                    scrape::clear_scrape_env();
                }
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }
    // Final publish restores a consistent in-process slot; env untouched.
    scrape::publish_active_viewport(Some(views[1]));
    let slot = scrape::active_scrape_viewport_global().unwrap();
    assert_eq!(slot, views[1]);
    assert_env_unchanged(&sentinel, "clear/publish serialized");
}
