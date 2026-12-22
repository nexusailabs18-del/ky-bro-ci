//! KYVELIX-W545A: O(1) prelude cache must keep full-Persona collision
//! buckets and bounded FIFO eviction semantics.
use fp::persona::{Persona, PersonaProfile};
use fp::prelude::fingerprint_prelude_shared;
use std::sync::Arc;

#[test]
fn w545a_prelude_cache_hash_buckets_and_fifo_bound() {
    // Same (id, seed) => same cache hash, different content. Both entries
    // must coexist and keep hit-testing by full Persona equality.
    let p1 = Persona::from_profile(PersonaProfile::Chrome131Win11, 0x545A_2001);
    let mut p2 = p1.clone();
    p2.user_agent.push_str(" W545A-HashCollision");
    let a1 = fingerprint_prelude_shared(&p1);
    let a2 = fingerprint_prelude_shared(&p2);
    assert!(!Arc::ptr_eq(&a1, &a2));
    assert!(!a1.contains("W545A-HashCollision"));
    assert!(a2.contains("W545A-HashCollision"));
    let a1b = fingerprint_prelude_shared(&p1);
    let a2b = fingerprint_prelude_shared(&p2);
    assert!(Arc::ptr_eq(&a1, &a1b), "collision bucket lost first persona");
    assert!(Arc::ptr_eq(&a2, &a2b), "collision bucket lost second persona");

    // Fill past the 32-entry cap: recent personas stay warm (Arc reused),
    // the oldest are evicted (regenerated content equal, fresh Arc).
    let mut recent = Vec::new();
    let mut oldest = None;
    for i in 0..40u64 {
        let p = Persona::from_profile(PersonaProfile::Chrome131Linux, 0x545A_3000 + i);
        let s = fingerprint_prelude_shared(&p);
        assert!(s.contains("navigator"));
        if i == 0 {
            oldest = Some((p.clone(), s.clone()));
        }
        if i >= 32 {
            recent.push((p, s));
        }
    }
    for (p, s) in &recent {
        let again = fingerprint_prelude_shared(p);
        assert!(Arc::ptr_eq(s, &again), "recent entry evicted unexpectedly");
    }
    let (op, os) = oldest.unwrap();
    let again = fingerprint_prelude_shared(&op);
    assert_eq!(again.as_ref(), os.as_ref());
    assert!(!Arc::ptr_eq(&os, &again), "oldest entry should have been evicted");
}
