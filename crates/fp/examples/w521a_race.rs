//! KYVELIX-W521A / W561A — concurrent persona viewport/seed publication probe.
//!
//! Spawns threads that publish distinct personas' scrape viewports
//! concurrently; checks that the process-global slot is always one complete
//! (width, height, seed) triple and that W561A publication never mutates
//! process env (sentinels stay byte-identical).
//!
//! Run: cargo run -p fp --example w521a_race --release

use fp::persona::{Persona, PersonaProfile};
use fp::scrape::{self, ScrapeViewport};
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
    views_arc_check(&views);
    let views = Arc::new(views);

    let rounds = 400u32;
    let per_thread = 300u32;
    let mut slot_missing = 0u32;
    let mut slot_not_persona = 0u32;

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
        match scrape::active_scrape_viewport() {
            Some(v) if views.iter().any(|x| *x == v) => {}
            Some(_) => slot_not_persona += 1,
            None => slot_missing += 1,
        }
    }
    let env_unchanged = snapshot() == sentinel;
    println!(
        "W521A_RACE rounds={rounds} threads={} per_thread={per_thread} slot_missing={slot_missing} slot_not_persona={slot_not_persona} env_unchanged={env_unchanged}",
        views.len()
    );
    scrape::clear_scrape_env();
    if slot_not_persona + slot_missing > 0 || !env_unchanged {
        std::process::exit(1);
    }
}

fn views_arc_check(views: &[ScrapeViewport]) {
    for (i, v) in views.iter().enumerate() {
        for (j, other) in views.iter().enumerate() {
            if i != j {
                assert!((v.inner_width, v.inner_height, v.persona_seed)
                    != (other.inner_width, other.inner_height, other.persona_seed));
            }
        }
    }
}
