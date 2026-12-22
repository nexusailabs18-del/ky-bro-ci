//! KYVELIX-W259A: persona rotation event drain integration tests.
//!
//! Public-API only. Covers the observability half of the rotation machinery:
//! `PersonaRotator` decision events (ordering, bounded buffer, ban/captcha
//! signals, sticky sessions, time-based rules on an injected clock) and the
//! store-level drain (`PersonaStore::next_persona` +
//! `PersonaStore::drain_rotation_events` + the `StorRotationPolicy` bridge
//! into fp's `RotationPolicy`).

use kyvelix_fp::persona::{Persona, PersonaProfile};
use kyvelix_fp::registry::RotationPolicy;
use stor::{
    NextPersona, PersonaRotator, PersonaStore, RotationConfig, RotationEvent, RotationTrigger,
    StorRotationPolicy, MAX_ROTATION_EVENTS,
};

fn store_with_two_personas(dir: &std::path::Path) -> (PersonaStore, String, String) {
    let store = PersonaStore::new(dir).unwrap();
    let mut a = Persona::from_profile(PersonaProfile::Chrome131Win11, 101);
    a.id = "p-a".to_string();
    let mut b = Persona::from_profile(PersonaProfile::FirefoxLinux, 102);
    b.id = "p-b".to_string();
    store.save(&a).unwrap();
    store.save(&b).unwrap();
    (store, "p-a".to_string(), "p-b".to_string())
}

// KYVELIX-W259A: every decision point buffers a `RotationEvent`; draining
// returns them oldest-first, and a second drain is empty.
#[test]
fn rotator_events_drain_oldest_first_with_fake_clock() {
    let config = RotationConfig::parse("rotate every 2 requests").unwrap();
    let rotator = PersonaRotator::new_at(config, 1_000);

    let e1 = rotator.before_request_event_at("p-a", None, 1_000);
    assert_eq!(e1.persona_id, "p-a");
    assert!(!e1.rotate);
    assert_eq!(e1.trigger, None);
    assert_eq!(e1.request_count, 1);
    assert_eq!(e1.at_epoch, 1_000);

    let e2 = rotator.before_request_event_at("p-a", None, 1_001);
    assert!(e2.rotate);
    assert_eq!(e2.trigger, Some(RotationTrigger::EveryRequests(2)));
    assert_eq!(e2.request_count, 2);

    let e3 = rotator.before_request_event_at("p-a", None, 1_002);
    assert!(!e3.rotate);
    assert_eq!(e3.request_count, 3);

    let e4 = rotator.before_request_event_at("p-a", None, 1_003);
    assert!(e4.rotate);
    assert_eq!(e4.request_count, 4);

    assert_eq!(rotator.pending_events(), 4);
    let drained = rotator.drain_events();
    assert_eq!(drained, vec![e1, e2, e3, e4], "events must drain oldest-first");
    assert_eq!(rotator.pending_events(), 0);
    assert!(
        rotator.drain_events().is_empty(),
        "a second drain must be empty"
    );
    assert_eq!(rotator.request_count(), 4);
}

// KYVELIX-W259A: the event buffer is bounded by MAX_ROTATION_EVENTS — a
// caller that never drains must not grow memory without bound; the oldest
// events are the ones dropped.
#[test]
fn rotator_event_buffer_is_bounded_and_drops_oldest() {
    let config = RotationConfig::parse("rotate every 1000000 requests").unwrap();
    let rotator = PersonaRotator::new_at(config, 0);

    for _ in 0..(MAX_ROTATION_EVENTS + 10) {
        rotator.before_request_event_at("p-a", None, 0);
    }

    assert_eq!(rotator.pending_events(), MAX_ROTATION_EVENTS);
    let drained = rotator.drain_events();
    assert_eq!(drained.len(), MAX_ROTATION_EVENTS);
    // The first 10 decisions were dropped to make room.
    assert_eq!(drained[0].request_count, 11);
    assert_eq!(
        drained[MAX_ROTATION_EVENTS - 1].request_count,
        (MAX_ROTATION_EVENTS + 10) as u64
    );
    assert!(drained.iter().all(|e| !e.rotate));
    assert!(rotator.drain_events().is_empty());
}

// KYVELIX-W259A: a ban signal forces exactly one rotation (the signal is
// consumed by the next decision), and only when the config has an OnBan rule.
#[test]
fn ban_signal_forces_exactly_one_rotation() {
    let config = RotationConfig::parse("rotate every 1000000 requests\nrotate on ban").unwrap();
    let rotator = PersonaRotator::new_at(config, 0);
    assert!(rotator.on_ban());

    assert!(rotator.note_ban(), "OnBan rule present: signal recorded");
    let e1 = rotator.before_request_event_at("p-a", None, 5);
    assert!(e1.rotate);
    assert_eq!(e1.trigger, Some(RotationTrigger::OnBan));
    assert_eq!(e1.at_epoch, 5);
    assert_eq!(e1.request_count, 1);

    // The signal is consumed: the next decision is a plain keep.
    let e2 = rotator.before_request_event_at("p-a", None, 6);
    assert!(!e2.rotate);
    assert_eq!(e2.trigger, None);

    // A second signal rotates again.
    assert!(rotator.note_ban());
    let e3 = rotator.before_request_event_at("p-a", None, 7);
    assert!(e3.rotate);
    assert_eq!(e3.trigger, Some(RotationTrigger::OnBan));

    let drained = rotator.drain_events();
    assert_eq!(drained, vec![e1, e2, e3]);
}

// KYVELIX-W259A: without an OnBan rule the ban signal is refused (cheap
// no-op) and never rotates.
#[test]
fn ban_signal_without_rule_is_refused() {
    let config = RotationConfig::parse("rotate every 1000000 requests").unwrap();
    let rotator = PersonaRotator::new_at(config, 0);
    assert!(!rotator.on_ban());
    assert!(!rotator.note_ban(), "no OnBan rule: signal refused");

    let e = rotator.before_request_event_at("p-a", None, 1);
    assert!(!e.rotate);
    assert_eq!(e.trigger, None);
}

// KYVELIX-W259A: same contract as the ban signal, for CAPTCHA challenges.
#[test]
fn captcha_signal_forces_exactly_one_rotation() {
    let config = RotationConfig::parse("rotate on captcha").unwrap();
    let rotator = PersonaRotator::new_at(config, 0);
    assert!(rotator.on_captcha());

    assert!(rotator.note_captcha());
    let e1 = rotator.before_request_event_at("p-a", None, 9);
    assert!(e1.rotate);
    assert_eq!(e1.trigger, Some(RotationTrigger::OnCaptcha));

    let e2 = rotator.before_request_event_at("p-a", None, 10);
    assert!(!e2.rotate);
    assert_eq!(e2.trigger, None);

    // Without an OnCaptcha rule the signal is refused.
    let other = PersonaRotator::new_at(RotationConfig::parse("rotate every 5 requests").unwrap(), 0);
    assert!(!other.on_captcha());
    assert!(!other.note_captcha());

    let drained = rotator.drain_events();
    assert_eq!(drained, vec![e1, e2]);
}

// KYVELIX-W259A: a sticky-session rule keeps the persona and reports the
// StickySession trigger; a non-matching session falls through to no trigger.
#[test]
fn sticky_session_rule_keeps_persona_and_reports_trigger() {
    let config = RotationConfig::parse("sticky session sess-1").unwrap();
    let rotator = PersonaRotator::new_at(config, 0);

    let e1 = rotator.before_request_event_at("p-a", Some("sess-1"), 1);
    assert!(!e1.rotate, "sticky session must keep the persona");
    assert_eq!(e1.trigger, Some(RotationTrigger::StickySession));

    let e2 = rotator.before_request_event_at("p-a", Some("other"), 2);
    assert!(!e2.rotate);
    assert_eq!(e2.trigger, None);

    let drained = rotator.drain_events();
    assert_eq!(drained, vec![e1, e2]);
}

// KYVELIX-W259A: the time-based rule fires once the interval has elapsed and
// only then — the watermark advances on each fire, and a clock that steps
// backwards must not fire (saturating arithmetic).
#[test]
fn every_seconds_fires_once_interval_elapsed_on_fake_clock() {
    let config = RotationConfig::parse("rotate every 60 seconds").unwrap();
    let rotator = PersonaRotator::new_at(config, 1_000);

    // Within the interval: hold.
    let e1 = rotator.before_request_event_at("p-a", None, 1_030);
    assert!(!e1.rotate);
    assert_eq!(e1.trigger, None);

    // Interval elapsed: fire once, watermark advances to 1_060.
    let e2 = rotator.before_request_event_at("p-a", None, 1_060);
    assert!(e2.rotate);
    assert_eq!(e2.trigger, Some(RotationTrigger::EverySeconds(60)));

    // Immediately after: hold again (watermark re-stamped).
    let e3 = rotator.before_request_event_at("p-a", None, 1_061);
    assert!(!e3.rotate);

    // A clock that steps backwards saturates to 0 elapsed: no fire.
    let e4 = rotator.before_request_event_at("p-a", None, 500);
    assert!(!e4.rotate);

    // Next fire only after another full interval from the watermark.
    let e5 = rotator.before_request_event_at("p-a", None, 1_119);
    assert!(!e5.rotate);
    let e6 = rotator.before_request_event_at("p-a", None, 1_120);
    assert!(e6.rotate);
    assert_eq!(e6.trigger, Some(RotationTrigger::EverySeconds(60)));

    let drained = rotator.drain_events();
    assert_eq!(drained, vec![e1, e2, e3, e4, e5, e6]);
}

// KYVELIX-W259A: store-driven rotation — `next_persona` advances round-robin
// when the active persona's rotator fires, bundles the decision event, and
// the store's cached rotators buffer events that drain afterwards.
#[test]
fn store_next_persona_rotates_round_robin_and_events_drain() {
    let dir = tempfile::tempdir().unwrap();
    let (store, id_a, id_b) = store_with_two_personas(dir.path());
    let cfg = RotationConfig::parse("rotate every 1 requests").unwrap();
    store.set_rotation_config(&id_a, cfg.clone()).unwrap();
    store.set_rotation_config(&id_b, cfg).unwrap();
    assert!(store.set_active_persona(&id_a));
    assert_eq!(store.current_identity(), "chrome131-win11");

    // Request 1: p-a's rotator fires immediately → round-robin advance to p-b.
    let n1: NextPersona = store.next_persona(Some("sess")).unwrap();
    assert!(n1.rotated);
    assert_eq!(n1.persona.id, id_b);
    assert!(n1.event.rotate);
    assert_eq!(n1.event.trigger, Some(RotationTrigger::EveryRequests(1)));
    assert_eq!(n1.event.persona_id, id_a, "the decision was made FOR p-a");
    assert_eq!(n1.event.request_count, 1);
    assert_eq!(store.current_identity(), "firefox-linux");

    // Request 2: p-b fires → back to p-a (round-robin wraps).
    let n2 = store.next_persona(Some("sess")).unwrap();
    assert!(n2.rotated);
    assert_eq!(n2.persona.id, id_a);
    assert_eq!(n2.event.persona_id, id_b);
    assert_eq!(n2.event.request_count, 1, "each persona has its own counter");
    assert_eq!(store.current_identity(), "chrome131-win11");

    // The decisions buffered by the store's cached rotators drain. Events are
    // grouped per persona (order across personas is unspecified), so compare
    // as a set.
    let drained = store.drain_rotation_events();
    assert_eq!(drained.len(), 2);
    let mut by_persona: Vec<(String, bool, Option<RotationTrigger>)> = drained
        .iter()
        .map(|e| (e.persona_id.clone(), e.rotate, e.trigger))
        .collect();
    // RotationTrigger is not Ord; sort by persona id only.
    by_persona.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(
        by_persona,
        vec![
            ("p-a".to_string(), true, Some(RotationTrigger::EveryRequests(1))),
            ("p-b".to_string(), true, Some(RotationTrigger::EveryRequests(1))),
        ]
    );
    // Drained: a second drain is empty.
    assert!(store.drain_rotation_events().is_empty());

    // The per-persona counters survive across the round-robin wrap: p-a's
    // next decision is its 2nd request.
    let n3 = store.next_persona(Some("sess")).unwrap();
    assert_eq!(n3.event.persona_id, id_a);
    assert_eq!(n3.event.request_count, 2);
}

// KYVELIX-W259A: an active persona with no rotation config keeps the persona
// with a synthetic keep event (request_count 0, no trigger) and caches no
// rotator, so there is nothing to drain.
#[test]
fn next_persona_without_config_keeps_active_with_synthetic_event() {
    let dir = tempfile::tempdir().unwrap();
    let (store, id_a, _id_b) = store_with_two_personas(dir.path());
    assert!(store.set_active_persona(&id_a));

    let n: NextPersona = store.next_persona(None).unwrap();
    assert!(!n.rotated);
    assert_eq!(n.persona.id, id_a);
    assert!(!n.event.rotate);
    assert_eq!(n.event.trigger, None);
    assert_eq!(n.event.request_count, 0);
    assert_eq!(n.event.persona_id, id_a);
    assert_eq!(store.current_identity(), "chrome131-win11");
    assert!(
        store.drain_rotation_events().is_empty(),
        "no config → no cached rotator → nothing to drain"
    );
}

// KYVELIX-W259A: the fp bridge — `StorRotationPolicy` counts one request per
// `should_rotate` call, always rotates when the registry has no active
// persona, and exposes its decisions through `drain_events`.
#[test]
fn rotation_policy_bridge_counts_requests_and_drains() {
    let dir = tempfile::tempdir().unwrap();
    let (store, id_a, _id_b) = store_with_two_personas(dir.path());
    store
        .set_rotation_config(&id_a, RotationConfig::parse("rotate every 3 requests").unwrap())
        .unwrap();
    assert!(store.set_active_persona(&id_a));

    let mut policy: StorRotationPolicy = store.rotation_policy(Some("sess-1")).unwrap();
    assert_eq!(policy.session_id(), Some("sess-1"));

    // Registry without an active persona: rotate so it selects one. This
    // path does not consult (or buffer into) the wrapped rotator.
    assert!(policy.should_rotate(None));

    // With an active id: one request counted per call; fires on the 3rd.
    assert!(!policy.should_rotate(Some(&id_a)), "request 1 keeps");
    assert!(!policy.should_rotate(Some(&id_a)), "request 2 keeps");
    assert!(policy.should_rotate(Some(&id_a)), "request 3 rotates");
    assert!(!policy.should_rotate(Some(&id_a)), "request 4 keeps");
    assert_eq!(policy.rotator().request_count(), 4);

    let drained: Vec<RotationEvent> = policy.drain_events();
    assert_eq!(drained.len(), 4, "the None call buffers no event");
    let counts: Vec<u64> = drained.iter().map(|e| e.request_count).collect();
    assert_eq!(counts, vec![1, 2, 3, 4]);
    let rotated: Vec<bool> = drained.iter().map(|e| e.rotate).collect();
    assert_eq!(rotated, vec![false, false, true, false]);
    assert_eq!(drained[2].trigger, Some(RotationTrigger::EveryRequests(3)));
    assert!(drained.iter().all(|e| e.persona_id == id_a));
    assert!(policy.drain_events().is_empty());
}

// KYVELIX-W259A: a store with no personas has nothing to rotate to.
#[test]
fn next_persona_on_empty_store_is_none() {
    let dir = tempfile::tempdir().unwrap();
    let store = PersonaStore::new(dir.path()).unwrap();
    assert!(store.next_persona(None).is_none());
    assert!(store.rotate().is_none());
    assert!(store.rotator().is_none());
    assert!(store.rotation_policy(None).is_none());
    assert!(store.drain_rotation_events().is_empty());
}