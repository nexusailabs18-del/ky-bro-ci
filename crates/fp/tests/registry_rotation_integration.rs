//! Integration tests for the fp persona registry and its rotation machinery
//! (KYVELIX-W257A).
//!
//! These exercise the public API the way the cdp layer uses it: personas are
//! registered, a [`RotationPolicy`] (the mock standing in for the cdp bridge
//! over stor's `PersonaRotator`) drives [`fp::registry::PersonaRegistry::maybe_rotate`],
//! a [`RotationHook`] observes every active-slot change, and the derived
//! artifacts (prelude bytes, entropy seeds) must follow the active persona.

use std::sync::{Arc, Mutex};

use fp::entropy::EntropyGovernor;
use fp::persona::{Persona, PersonaProfile};
use fp::prelude::fingerprint_prelude;
use fp::registry::{
    global_registry, persona_entropy_seeds, persona_prelude, register_persona, PersonaRegistry,
    RotationEvent, RotationPolicy, RotationReason,
};

/// Build a persona with a fixed id so sorted (round-robin) order is knowable.
fn persona(id: &str, profile: PersonaProfile, seed: u64) -> Persona {
    let mut p = Persona::from_profile(profile, seed);
    p.id = id.to_string();
    p
}

/// Hook sink: every rotation event, in fire order.
fn event_sink() -> (Arc<Mutex<Vec<RotationEvent>>>, impl FnMut(&RotationEvent) + Send) {
    let events = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&events);
    (events, move |ev: &RotationEvent| {
        sink.lock().unwrap().push(ev.clone())
    })
}

/// Mock policy: rotate on every Nth consultation, recording the active id it
/// was consulted with (the bridge contract the cdp layer relies on).
struct EveryNthCallPolicy {
    calls: usize,
    period: usize,
    seen_active: Arc<Mutex<Vec<Option<String>>>>,
}

impl EveryNthCallPolicy {
    fn new(period: usize) -> (Self, Arc<Mutex<Vec<Option<String>>>>) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        (
            Self {
                calls: 0,
                period,
                seen_active: Arc::clone(&seen),
            },
            seen,
        )
    }
}

impl RotationPolicy for EveryNthCallPolicy {
    fn should_rotate(&mut self, active_id: Option<&str>) -> bool {
        self.seen_active
            .lock()
            .unwrap()
            .push(active_id.map(str::to_string));
        self.calls += 1;
        self.calls % self.period == 0
    }
}

/// Mock policy that never asks for rotation.
struct NeverRotate;

impl RotationPolicy for NeverRotate {
    fn should_rotate(&mut self, _active_id: Option<&str>) -> bool {
        false
    }
}

#[test]
fn maybe_rotate_policy_swap_updates_active_prelude_and_entropy_seeds() {
    let mut reg = PersonaRegistry::new();
    let (events, hook) = event_sink();
    reg.add_rotation_hook(Box::new(hook));

    let a = persona("rot-a", PersonaProfile::Chrome131Win11, 101);
    let b = persona("rot-b", PersonaProfile::FirefoxLinux, 202);
    let c = persona("rot-c", PersonaProfile::Chrome131MacOS, 303);
    reg.register(a.clone());
    reg.register(b.clone());
    reg.register(c);

    assert!(reg.set_active("rot-a"));

    // Artifacts derived while "rot-a" is active.
    let prelude_before = reg.active_prelude_bytes().unwrap();
    assert_eq!(prelude_before, fingerprint_prelude(&a).into_bytes());
    let canvas_before = reg.active_entropy_governor().unwrap().derive_canvas_seed("example.com");
    let audio_before = reg.active_entropy_governor().unwrap().derive_audio_seed("example.com");

    // Policy asks for rotation on the first consultation.
    let (policy, _seen) = EveryNthCallPolicy::new(1);
    reg.set_rotation_policy(Box::new(policy));

    let event = reg.maybe_rotate().expect("policy requested rotation");
    assert_eq!(event.reason, RotationReason::Policy);
    assert_eq!(event.previous.as_deref(), Some("rot-a"));
    assert_eq!(event.current.as_deref(), Some("rot-b"));

    // The hook fired for the Manual activation, then for the Policy
    // rotation — with the same event the caller saw.
    {
        let events = events.lock().unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].reason, RotationReason::Manual);
        assert_eq!(events[0].current.as_deref(), Some("rot-a"));
        assert_eq!(events[1], event);
    }

    // Active slot and every derived artifact swapped to "rot-b".
    assert_eq!(reg.active_id(), Some("rot-b"));
    let prelude_after = reg.active_prelude_bytes().unwrap();
    assert_eq!(prelude_after, fingerprint_prelude(&b).into_bytes());
    assert_ne!(prelude_after, prelude_before, "prelude bytes must swap");

    let gov_after = reg.active_entropy_governor().unwrap();
    assert_eq!(
        gov_after.derive_canvas_seed("example.com"),
        EntropyGovernor::new(&b).derive_canvas_seed("example.com")
    );
    assert_eq!(
        gov_after.derive_audio_seed("example.com"),
        EntropyGovernor::new(&b).derive_audio_seed("example.com")
    );
    assert_ne!(gov_after.derive_canvas_seed("example.com"), canvas_before);
    assert_ne!(gov_after.derive_audio_seed("example.com"), audio_before);

    // Entropy seeds reported for the active id are b's seeds.
    assert_eq!(
        reg.entropy_seeds(reg.active_id().unwrap()),
        Some((b.canvas_noise_seed.0, b.audio_noise_seed.0))
    );
    assert_ne!(
        reg.entropy_seeds("rot-a"),
        reg.entropy_seeds("rot-b"),
        "personas must carry distinct entropy seeds"
    );
}

#[test]
fn policy_decline_keeps_active_persona_and_fires_no_hook() {
    let mut reg = PersonaRegistry::new();
    let (events, hook) = event_sink();
    reg.add_rotation_hook(Box::new(hook));

    reg.register(persona("decl-a", PersonaProfile::Chrome131Win11, 11));
    reg.register(persona("decl-b", PersonaProfile::FirefoxLinux, 22));
    assert!(reg.set_active("decl-a"));

    let prelude_before = reg.active_prelude_bytes().unwrap();
    // set_active already fired exactly one Manual event.
    let fired_before = events.lock().unwrap().len();
    assert_eq!(fired_before, 1);

    reg.set_rotation_policy(Box::new(NeverRotate));

    assert!(reg.maybe_rotate().is_none());
    assert_eq!(reg.active_id(), Some("decl-a"));
    assert_eq!(reg.active_prelude_bytes().unwrap(), prelude_before);
    assert_eq!(
        events.lock().unwrap().len(),
        fired_before,
        "no hook may fire when the policy declines"
    );
}

#[test]
fn policy_is_consulted_with_current_active_id() {
    let mut reg = PersonaRegistry::new();
    reg.register(persona("cons-a", PersonaProfile::Chrome131Win11, 1));
    reg.register(persona("cons-b", PersonaProfile::FirefoxLinux, 2));

    let (policy, seen) = EveryNthCallPolicy::new(1);
    reg.set_rotation_policy(Box::new(policy));

    // No active persona yet: the policy is consulted with None.
    let first = reg.maybe_rotate().unwrap();
    assert_eq!(first.current.as_deref(), Some("cons-a"));

    assert!(reg.set_active("cons-b"));
    let second = reg.maybe_rotate().unwrap();
    assert_eq!(second.previous.as_deref(), Some("cons-b"));
    assert_eq!(second.current.as_deref(), Some("cons-a"));

    let seen = seen.lock().unwrap();
    assert_eq!(
        &*seen,
        &vec![None, Some("cons-b".to_string())],
        "policy must observe the active id at consultation time"
    );
}

#[test]
fn round_robin_rotate_cycles_and_wraps() {
    let mut reg = PersonaRegistry::new();
    let (events, hook) = event_sink();
    reg.add_rotation_hook(Box::new(hook));

    // Fixed ids so the sorted order is knowable: rr-a < rr-b < rr-c.
    let a = persona("rr-a", PersonaProfile::Chrome131Win11, 7);
    let b = persona("rr-b", PersonaProfile::Chrome131MacOS, 8);
    let c = persona("rr-c", PersonaProfile::FirefoxLinux, 9);
    reg.register(a.clone());
    reg.register(b.clone());
    reg.register(c);

    // First rotation from an empty slot activates the lowest sorted id.
    let first = reg.rotate().expect("non-empty registry rotates");
    assert_eq!(first.previous, None);
    assert_eq!(first.current.as_deref(), Some("rr-a"));
    assert_eq!(first.reason, RotationReason::RoundRobin);
    assert_eq!(reg.active_prelude_bytes().unwrap(), fingerprint_prelude(&a).into_bytes());

    // Two more rotations walk the sorted order; the fourth wraps to rr-a.
    let second = reg.rotate().unwrap();
    assert_eq!(second.previous.as_deref(), Some("rr-a"));
    assert_eq!(second.current.as_deref(), Some("rr-b"));
    assert_eq!(reg.active_prelude_bytes().unwrap(), fingerprint_prelude(&b).into_bytes());

    let third = reg.rotate().unwrap();
    assert_eq!(third.previous.as_deref(), Some("rr-b"));
    assert_eq!(third.current.as_deref(), Some("rr-c"));

    let fourth = reg.rotate().unwrap();
    assert_eq!(fourth.previous.as_deref(), Some("rr-c"));
    assert_eq!(fourth.current.as_deref(), Some("rr-a"));

    // Every rotation fired exactly one hook event, in order.
    let events = events.lock().unwrap();
    assert_eq!(events.len(), 4);
    assert_eq!(events[0], first);
    assert_eq!(events[1], second);
    assert_eq!(events[2], third);
    assert_eq!(events[3], fourth);
    assert!(events.iter().all(|ev| ev.reason == RotationReason::RoundRobin));
}

#[test]
fn persona_prelude_returns_per_persona_bytes_from_global_registry() {
    // Unique ids: the process-wide registry is shared with other tests.
    let alpha = persona("w257a-global-alpha", PersonaProfile::Chrome131Win11, 0xA17A);
    let beta = persona("w257a-global-beta", PersonaProfile::FirefoxLinux, 0xB37A);

    let alpha_bytes = fingerprint_prelude(&alpha).into_bytes();
    let beta_bytes = fingerprint_prelude(&beta).into_bytes();
    assert_ne!(alpha_bytes, beta_bytes, "distinct personas, distinct preludes");

    register_persona(alpha.clone());
    register_persona(beta.clone());

    assert_eq!(persona_prelude("w257a-global-alpha"), Some(alpha_bytes.clone()));
    assert_eq!(persona_prelude("w257a-global-beta"), Some(beta_bytes));
    assert_eq!(
        persona_entropy_seeds("w257a-global-alpha"),
        Some((alpha.canvas_noise_seed.0, alpha.audio_noise_seed.0))
    );
    assert_eq!(
        persona_entropy_seeds("w257a-global-beta"),
        Some((beta.canvas_noise_seed.0, beta.audio_noise_seed.0))
    );
    assert!(persona_prelude("w257a-global-missing").is_none());
    assert!(persona_entropy_seeds("w257a-global-missing").is_none());

    // Cleanup so the global registry does not leak into other tests.
    let mut global = global_registry().lock().unwrap();
    global.unregister("w257a-global-alpha");
    global.unregister("w257a-global-beta");
    drop(global);
    assert!(persona_prelude("w257a-global-alpha").is_none());
    assert!(persona_prelude("w257a-global-beta").is_none());
}

#[test]
fn rotation_lifecycle_fires_all_reasons_in_order() {
    let mut reg = PersonaRegistry::new();
    let (events, hook) = event_sink();
    reg.add_rotation_hook(Box::new(hook));

    reg.register(persona("life-a", PersonaProfile::Chrome131Win11, 41));
    reg.register(persona("life-b", PersonaProfile::FirefoxLinux, 42));

    // Manual selection.
    assert!(reg.set_active("life-a"));
    // Policy-driven rotation.
    let (policy, _seen) = EveryNthCallPolicy::new(1);
    reg.set_rotation_policy(Box::new(policy));
    assert!(reg.maybe_rotate().is_some());
    // Explicit round-robin.
    assert!(reg.rotate().is_some());
    // Removing the active persona clears the slot.
    assert!(reg.unregister("life-a").is_some());

    let events = events.lock().unwrap();
    let reasons: Vec<RotationReason> = events.iter().map(|ev| ev.reason).collect();
    assert_eq!(
        reasons,
        vec![
            RotationReason::Manual,
            RotationReason::Policy,
            RotationReason::RoundRobin,
            RotationReason::Removed,
        ]
    );
    assert_eq!(events[0].previous, None);
    assert_eq!(events[0].current.as_deref(), Some("life-a"));
    assert_eq!(events[1].previous.as_deref(), Some("life-a"));
    assert_eq!(events[1].current.as_deref(), Some("life-b"));
    assert_eq!(events[2].previous.as_deref(), Some("life-b"));
    assert_eq!(events[2].current.as_deref(), Some("life-a"));
    assert_eq!(events[3].previous.as_deref(), Some("life-a"));
    assert_eq!(events[3].current, None);

    // After the active persona is removed there is nothing to derive.
    assert!(reg.active_id().is_none());
    assert!(reg.active_prelude_bytes().is_none());
    assert!(reg.active_entropy_governor().is_none());
}