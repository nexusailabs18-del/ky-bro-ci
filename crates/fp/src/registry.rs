//! Persona registry: fp-side lookup of personas by id, prelude/seed derivation,
//! and rotation hooks. (KYVELIX-W244A)
//!
//! Why this exists (M6 TODO): the cdp layer used to inject the fingerprint
//! prelude with a hardcoded `Chrome131Win11` persona. The persona store lives
//! in `stor`, which depends on `fp` — so `fp` cannot depend on `stor`. The
//! data therefore flows one way: the cdp layer loads personas from stor's
//! `PersonaStore` (or points [`PersonaRegistry::load_dir`] at the store's
//! directory — the on-disk format is `<id>.json` holding a serialized
//! [`Persona`], and `fp` owns that schema) and registers them here. Per
//! target, the cdp layer then queries this registry for the assigned
//! persona's prelude bytes and entropy seeds.
//!
//! `fp` never sees cdp types; the cdp layer never re-derives prelude bytes.
//!
//! Rotation: the registry owns the *active* persona slot and fires
//! [`RotationHook`]s after every change. The rotation *decision* is pluggable
//! via [`RotationPolicy`] — the cdp layer bridges stor's `PersonaRotator`
//! into that trait (e.g. `should_rotate` = `rotator.before_request(id,
//! session).is_none()`), which keeps `fp` free of any `stor` dependency.

use std::collections::HashMap;
use std::io;
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};

use crate::entropy::EntropyGovernor;
use crate::persona::Persona;
use crate::prelude::fingerprint_prelude_shared;

/// Why the active persona changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RotationReason {
    /// Explicit selection via [`PersonaRegistry::set_active`].
    Manual,
    /// A [`RotationPolicy`] asked for rotation via [`PersonaRegistry::maybe_rotate`].
    Policy,
    /// Round-robin advance via [`PersonaRegistry::rotate`].
    RoundRobin,
    /// The active persona was unregistered; the slot is now empty.
    Removed,
}

/// Event delivered to rotation hooks AFTER the active persona slot changes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RotationEvent {
    /// Persona id that was active before the change, if any.
    pub previous: Option<String>,
    /// Persona id that is active after the change (`None` = none).
    pub current: Option<String>,
    /// What caused the change.
    pub reason: RotationReason,
}

/// Hook invoked after every active-persona change, in registration order.
///
/// Hooks run synchronously after the state swap, so the registry is
/// consistent when a hook observes it. A panicking hook propagates to the
/// caller but leaves the registry consistent (the swap already happened).
pub type RotationHook = Box<dyn FnMut(&RotationEvent) + Send>;

/// Policy consulted by [`PersonaRegistry::maybe_rotate`].
///
/// The cdp layer bridges stor's `PersonaRotator` into this trait, which keeps
/// `fp` free of any `stor` dependency. `active_id` is the currently active
/// persona (`None` when none is selected).
pub trait RotationPolicy: Send {
    /// Return `true` to request rotation now.
    fn should_rotate(&mut self, active_id: Option<&str>) -> bool;
}

/// Outcome of [`PersonaRegistry::load_dir`].
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct LoadReport {
    /// Personas successfully parsed and registered.
    pub loaded: usize,
    /// File names (not full paths) that failed to read or parse as a `Persona`.
    pub skipped: Vec<String>,
}

/// Registry of personas known to this process, keyed by persona id.
///
/// The cdp layer populates it from stor's persona store at boot (and on
/// persona add/remove), then queries it per target. All methods are
/// infallible except [`PersonaRegistry::load_dir`] (filesystem) — a missing
/// id is reported as `None`, never as a panic.
pub struct PersonaRegistry {
    personas: HashMap<String, Persona>,
    active: Option<String>,
    hooks: Vec<RotationHook>,
    policy: Option<Box<dyn RotationPolicy>>,
}

impl Default for PersonaRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl PersonaRegistry {
    pub fn new() -> Self {
        Self {
            personas: HashMap::new(),
            active: None,
            hooks: Vec::new(),
            policy: None,
        }
    }

    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            personas: HashMap::with_capacity(capacity),
            active: None,
            hooks: Vec::new(),
            policy: None,
        }
    }

    // ---- population ------------------------------------------------------

    /// Insert or replace a persona. Returns the replaced persona, if any.
    ///
    /// Replacing the ACTIVE persona does not change the active id; the next
    /// derivation (prelude/seeds) simply uses the new data.
    pub fn register(&mut self, persona: Persona) -> Option<Persona> {
        let is_active = self.active.as_deref() == Some(persona.id.as_str());
        let replaced = self.personas.insert(persona.id.clone(), persona);
        if is_active {
            self.publish_active_viewport();
        }
        replaced
    }

    /// Register many personas; returns how many were registered.
    pub fn register_all<I: IntoIterator<Item = Persona>>(&mut self, personas: I) -> usize {
        let mut n = 0;
        for persona in personas {
            self.register(persona);
            n += 1;
        }
        n
    }

    /// Remove a persona. If it was the active one, the active slot is cleared
    /// and rotation hooks fire with `current: None` / [`RotationReason::Removed`].
    pub fn unregister(&mut self, id: &str) -> Option<Persona> {
        let removed = self.personas.remove(id)?;
        if self.active.as_deref() == Some(id) {
            let previous = self.active.take();
            self.publish_active_viewport();
            self.fire_hooks(&RotationEvent {
                previous,
                current: None,
                reason: RotationReason::Removed,
            });
        }
        Some(removed)
    }

    /// Load every `<dir>/*.json` that parses as a [`Persona`] into the
    /// registry. This is the fp-side store lookup: the directory is the same
    /// one stor's `PersonaStore` writes (`<persona-id>.json`), so the cdp
    /// layer can point this at stor's persona directory without fp depending
    /// on stor. Files that fail to read or parse are reported in
    /// [`LoadReport::skipped`], not silently dropped.
    pub fn load_dir(&mut self, dir: impl AsRef<Path>) -> io::Result<LoadReport> {
        let mut report = LoadReport::default();
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) != Some("json") {
                continue;
            }
            let parsed = std::fs::read_to_string(&path)
                .ok()
                .and_then(|data| serde_json::from_str::<Persona>(&data).ok());
            match parsed {
                Some(persona) => {
                    self.register(persona);
                    report.loaded += 1;
                }
                None => report
                    .skipped
                    .push(entry.file_name().to_string_lossy().into_owned()),
            }
        }
        Ok(report)
    }

    // ---- lookup ----------------------------------------------------------

    pub fn get(&self, id: &str) -> Option<&Persona> {
        self.personas.get(id)
    }

    pub fn contains(&self, id: &str) -> bool {
        self.personas.contains_key(id)
    }

    pub fn len(&self) -> usize {
        self.personas.len()
    }

    pub fn is_empty(&self) -> bool {
        self.personas.is_empty()
    }

    /// Registered persona ids, sorted (deterministic round-robin order).
    pub fn ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = self.personas.keys().cloned().collect();
        ids.sort();
        ids
    }

    /// Id of the active persona, if any.
    pub fn active_id(&self) -> Option<&str> {
        self.active.as_deref()
    }

    /// The active persona, if any.
    pub fn active(&self) -> Option<&Persona> {
        self.active.as_deref().and_then(|id| self.personas.get(id))
    }

    /// Scrape-mode viewport for a registered persona (persisted in the
    /// persona JSON via `viewport`/`screen`/`seed`, exposed for the layout
    /// stub env bridge).
    pub fn scrape_viewport(&self, id: &str) -> Option<crate::scrape::ScrapeViewport> {
        self.personas.get(id).map(|p| p.scrape_viewport())
    }

    /// Scrape-mode viewport for the active persona, if any.
    pub fn active_scrape_viewport(&self) -> Option<crate::scrape::ScrapeViewport> {
        self.active().map(|p| p.scrape_viewport())
    }

    /// Publish the active persona's scrape viewport (and the layout-stub env
    /// vars when scrape stub geometry is enabled).
    fn publish_active_viewport(&self) {
        let view = self.active_scrape_viewport();
        crate::scrape::publish_active_viewport(view);
    }

    // ---- activation / rotation -------------------------------------------

    /// Select the active persona. Returns `false` (and changes nothing) when
    /// `id` is not registered. Fires rotation hooks with [`RotationReason::Manual`].
    pub fn set_active(&mut self, id: &str) -> bool {
        if !self.personas.contains_key(id) {
            return false;
        }
        self.swap_active(Some(id.to_string()), RotationReason::Manual);
        true
    }

    /// Round-robin to the next persona (sorted id order, wrapping). Returns
    /// the rotation event, or `None` when the registry is empty (nothing
    /// changes, no hooks fire).
    pub fn rotate(&mut self) -> Option<RotationEvent> {
        self.advance(RotationReason::RoundRobin)
    }

    /// Consult the configured [`RotationPolicy`]; if it asks for rotation,
    /// advance round-robin and fire hooks with [`RotationReason::Policy`].
    /// Returns `None` when no policy is set or the policy declines.
    pub fn maybe_rotate(&mut self) -> Option<RotationEvent> {
        let wants = match self.policy.as_mut() {
            Some(policy) => policy.should_rotate(self.active.as_deref()),
            None => false,
        };
        if wants {
            self.advance(RotationReason::Policy)
        } else {
            None
        }
    }

    fn advance(&mut self, reason: RotationReason) -> Option<RotationEvent> {
        let ids = self.ids();
        if ids.is_empty() {
            return None;
        }
        let next = match self
            .active
            .as_deref()
            .and_then(|cur| ids.iter().position(|id| id == cur))
        {
            Some(i) => ids[(i + 1) % ids.len()].clone(),
            None => ids[0].clone(),
        };
        Some(self.swap_active(Some(next), reason))
    }

    fn swap_active(&mut self, next: Option<String>, reason: RotationReason) -> RotationEvent {
        let previous = std::mem::replace(&mut self.active, next.clone());
        self.publish_active_viewport();
        let event = RotationEvent {
            previous,
            current: next,
            reason,
        };
        self.fire_hooks(&event);
        event
    }

    fn fire_hooks(&mut self, event: &RotationEvent) {
        for hook in &mut self.hooks {
            hook(event);
        }
    }

    /// Register a rotation hook. Hooks fire in registration order after every
    /// active-persona change (including [`RotationReason::Removed`]).
    pub fn add_rotation_hook(&mut self, hook: RotationHook) {
        self.hooks.push(hook);
    }

    /// Drop all rotation hooks.
    pub fn clear_rotation_hooks(&mut self) {
        self.hooks.clear();
    }

    /// Install the rotation policy consulted by [`Self::maybe_rotate`].
    pub fn set_rotation_policy(&mut self, policy: Box<dyn RotationPolicy>) {
        self.policy = Some(policy);
    }

    /// Remove the rotation policy.
    pub fn clear_rotation_policy(&mut self) {
        self.policy = None;
    }

    // ---- derivations ------------------------------------------------------

    /// Fingerprint prelude source for `id`, or `None` if unregistered.
    /// KYVELIX-W507A: served from the per-persona prelude cache.
    pub fn prelude(&self, id: &str) -> Option<String> {
        self.prelude_shared(id).map(|s| s.to_string())
    }

    /// Shared fingerprint prelude for `id`, or `None` if unregistered.
    pub fn prelude_shared(&self, id: &str) -> Option<Arc<str>> {
        self.personas
            .get(id)
            .map(|p| fingerprint_prelude_shared(p))
    }

    /// Fingerprint prelude bytes for `id`, or `None` if unregistered.
    pub fn prelude_bytes(&self, id: &str) -> Option<Vec<u8>> {
        self.prelude_shared(id).map(|s| s.as_bytes().to_vec())
    }

    /// Prelude for the active persona, or `None` if none is active.
    pub fn active_prelude(&self) -> Option<String> {
        self.active_prelude_shared().map(|s| s.to_string())
    }

    /// Shared prelude for the active persona, or `None` if none is active.
    pub fn active_prelude_shared(&self) -> Option<Arc<str>> {
        self.active.as_deref().and_then(|id| self.prelude_shared(id))
    }

    /// Prelude bytes for the active persona, or `None` if none is active.
    pub fn active_prelude_bytes(&self) -> Option<Vec<u8>> {
        self.active_prelude_shared()
            .map(|s| s.as_bytes().to_vec())
    }

    /// `(canvas, audio)` base noise seeds for `id`, or `None` if unregistered.
    pub fn entropy_seeds(&self, id: &str) -> Option<(u64, u64)> {
        self.personas
            .get(id)
            .map(|p| (p.canvas_noise_seed.0, p.audio_noise_seed.0))
    }

    /// Entropy governor (per-site seed derivation) for `id`.
    pub fn entropy_governor(&self, id: &str) -> Option<EntropyGovernor> {
        self.personas.get(id).map(EntropyGovernor::new)
    }

    /// Entropy governor for the active persona, or `None` if none is active.
    pub fn active_entropy_governor(&self) -> Option<EntropyGovernor> {
        self.active.as_deref().and_then(|id| self.entropy_governor(id))
    }

    /// Publish the active persona's scrape viewport to the layout-stub env
    /// (explicit call for callers that toggled scrape mode after activation).
    ///
    /// KYVELIX-W521A: if the calling thread has a per-thread viewport override
    /// (concurrent tab/persona), that viewport is published instead of the
    /// registry's global active persona; publication is serialized.
    pub fn sync_scrape_env(&self) -> Option<crate::scrape::ScrapeViewport> {
        let view = crate::scrape::thread_scrape_viewport()
            .or_else(|| self.active_scrape_viewport());
        crate::scrape::publish_active_viewport(view);
        view
    }
}

// ---- process-wide registry ------------------------------------------------

static GLOBAL_REGISTRY: OnceLock<Mutex<PersonaRegistry>> = OnceLock::new();

/// Process-wide registry. The cdp layer populates it at boot from stor's
/// persona store; per-target code queries it. Poisoned-mutex recovery is
/// deliberate: a panicking hook must not permanently wedge prelude injection.
pub fn global_registry() -> &'static Mutex<PersonaRegistry> {
    GLOBAL_REGISTRY.get_or_init(|| Mutex::new(PersonaRegistry::new()))
}

fn lock_global() -> std::sync::MutexGuard<'static, PersonaRegistry> {
    global_registry().lock().unwrap_or_else(|e| e.into_inner())
}

/// Prelude bytes for `persona_id` from the process-wide registry, or `None`
/// if the id is not registered. This is the `fp::persona_prelude` entry point
/// the cdp layer queries per target.
///
/// KYVELIX-W507A: clone the persona under the registry lock and drop the lock
/// before deriving the prelude, so generation/cache lookup never holds the
/// global mutex (W501A: previously held across the full ~1.6 ms generation).
pub fn persona_prelude(persona_id: &str) -> Option<Vec<u8>> {
    let persona = {
        let reg = lock_global();
        reg.get(persona_id).cloned()?
    };
    Some(fingerprint_prelude_shared(&persona).as_bytes().to_vec())
}

/// Shared prelude for `persona_id` from the process-wide registry, or `None`
/// if the id is not registered. Avoids the per-call byte copy of
/// [`persona_prelude`] for callers that can hold an `Arc<str>`.
pub fn persona_prelude_shared(persona_id: &str) -> Option<Arc<str>> {
    let persona = {
        let reg = lock_global();
        reg.get(persona_id).cloned()?
    };
    Some(fingerprint_prelude_shared(&persona))
}

/// `(canvas, audio)` base noise seeds for `persona_id` from the process-wide
/// registry, or `None` if the id is not registered.
pub fn persona_entropy_seeds(persona_id: &str) -> Option<(u64, u64)> {
    lock_global().entropy_seeds(persona_id)
}

/// Register (or replace) a persona in the process-wide registry.
pub fn register_persona(persona: Persona) -> Option<Persona> {
    lock_global().register(persona)
}

/// Select the active persona in the process-wide registry.
pub fn set_active_persona(id: &str) -> bool {
    lock_global().set_active(id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::persona::{Persona, PersonaProfile};
    use crate::prelude::fingerprint_prelude;
    use std::sync::{Arc, Mutex as StdMutex};

    fn persona(profile: PersonaProfile, seed: u64) -> Persona {
        Persona::from_profile(profile, seed)
    }

    #[test]
    fn register_get_unregister_roundtrip() {
        let mut reg = PersonaRegistry::new();
        let p = persona(PersonaProfile::Chrome131Win11, 42);
        let id = p.id.clone();
        assert!(reg.is_empty());
        assert!(reg.register(p.clone()).is_none());
        assert_eq!(reg.len(), 1);
        assert!(reg.contains(&id));
        assert_eq!(reg.get(&id).unwrap().id, id);
        // Re-register replaces and returns the old one.
        let old = reg.register(p).unwrap();
        assert_eq!(old.id, id);
        assert_eq!(reg.len(), 1);
        let removed = reg.unregister(&id).unwrap();
        assert_eq!(removed.id, id);
        assert!(reg.is_empty());
        assert!(reg.unregister(&id).is_none());
    }

    #[test]
    fn prelude_matches_direct_derivation() {
        let mut reg = PersonaRegistry::new();
        let p = persona(PersonaProfile::Chrome131MacOS, 7);
        let id = p.id.clone();
        let expected = fingerprint_prelude(&p);
        reg.register(p);
        assert_eq!(reg.prelude(&id).unwrap(), expected);
        assert_eq!(reg.prelude_bytes(&id).unwrap(), expected.into_bytes());
        assert!(reg.prelude("no-such-id").is_none());
        assert!(reg.prelude_bytes("no-such-id").is_none());
    }

    #[test]
    fn entropy_seeds_match_persona_and_governor_derives() {
        let mut reg = PersonaRegistry::new();
        let p = persona(PersonaProfile::FirefoxLinux, 99);
        let id = p.id.clone();
        let (canvas, audio) = (p.canvas_noise_seed.0, p.audio_noise_seed.0);
        reg.register(p);
        assert_eq!(reg.entropy_seeds(&id), Some((canvas, audio)));
        let gov = reg.entropy_governor(&id).unwrap();
        // Same (base, site, purpose) → same seed, every time.
        assert_eq!(gov.derive_canvas_seed("example.com"), gov.derive_canvas_seed("example.com"));
        assert_ne!(gov.derive_canvas_seed("a.com"), gov.derive_canvas_seed("b.com"));
        assert!(reg.entropy_seeds("no-such-id").is_none());
        assert!(reg.entropy_governor("no-such-id").is_none());
    }

    #[test]
    fn set_active_fires_hook_and_unknown_id_is_noop() {
        let mut reg = PersonaRegistry::new();
        let events = Arc::new(StdMutex::new(Vec::new()));
        let sink = Arc::clone(&events);
        reg.add_rotation_hook(Box::new(move |ev| sink.lock().unwrap().push(ev.clone())));

        let p = persona(PersonaProfile::Chrome131Win11, 1);
        let id = p.id.clone();
        reg.register(p);

        // Unknown id: no state change, no hook.
        assert!(!reg.set_active("nope"));
        assert!(events.lock().unwrap().is_empty());
        assert!(reg.active_id().is_none());

        assert!(reg.set_active(&id));
        assert_eq!(reg.active_id(), Some(id.as_str()));
        let events = events.lock().unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].previous, None);
        assert_eq!(events[0].current.as_deref(), Some(id.as_str()));
        assert_eq!(events[0].reason, RotationReason::Manual);
    }

    #[test]
    fn rotate_round_robins_sorted_ids_and_wraps() {
        let mut reg = PersonaRegistry::new();
        // Fixed ids so the sorted order is knowable.
        let mut a = persona(PersonaProfile::Chrome131Win11, 1);
        a.id = "p-b".to_string();
        let mut b = persona(PersonaProfile::FirefoxLinux, 2);
        b.id = "p-a".to_string();
        let mut c = persona(PersonaProfile::Chrome131MacOS, 3);
        c.id = "p-c".to_string();
        reg.register(a);
        reg.register(b);
        reg.register(c);

        // No active persona: first rotation activates the lowest sorted id.
        let ev = reg.rotate().unwrap();
        assert_eq!(ev.current.as_deref(), Some("p-a"));
        assert_eq!(ev.reason, RotationReason::RoundRobin);
        assert_eq!(reg.rotate().unwrap().current.as_deref(), Some("p-b"));
        assert_eq!(reg.rotate().unwrap().current.as_deref(), Some("p-c"));
        assert_eq!(reg.rotate().unwrap().current.as_deref(), Some("p-a"));
    }

    #[test]
    fn rotate_on_empty_registry_is_none_and_silent() {
        let mut reg = PersonaRegistry::new();
        let fired = Arc::new(StdMutex::new(0usize));
        let sink = Arc::clone(&fired);
        reg.add_rotation_hook(Box::new(move |_| *sink.lock().unwrap() += 1));
        assert!(reg.rotate().is_none());
        assert_eq!(*fired.lock().unwrap(), 0);
    }

    struct AlwaysRotate;
    impl RotationPolicy for AlwaysRotate {
        fn should_rotate(&mut self, _active_id: Option<&str>) -> bool {
            true
        }
    }

    struct NeverRotate;
    impl RotationPolicy for NeverRotate {
        fn should_rotate(&mut self, _active_id: Option<&str>) -> bool {
            false
        }
    }

    #[test]
    fn maybe_rotate_consults_policy() {
        let mut reg = PersonaRegistry::new();
        let p = persona(PersonaProfile::Chrome131Win11, 5);
        reg.register(p);

        // No policy installed: never rotates.
        assert!(reg.maybe_rotate().is_none());

        reg.set_rotation_policy(Box::new(NeverRotate));
        assert!(reg.maybe_rotate().is_none());

        reg.set_rotation_policy(Box::new(AlwaysRotate));
        let ev = reg.maybe_rotate().unwrap();
        assert_eq!(ev.reason, RotationReason::Policy);
        assert!(ev.current.is_some());

        reg.clear_rotation_policy();
        assert!(reg.maybe_rotate().is_none());
    }

    #[test]
    fn unregister_active_persona_clears_slot_and_fires_hook() {
        let mut reg = PersonaRegistry::new();
        let events = Arc::new(StdMutex::new(Vec::new()));
        let sink = Arc::clone(&events);
        reg.add_rotation_hook(Box::new(move |ev| sink.lock().unwrap().push(ev.clone())));

        let p = persona(PersonaProfile::Chrome131Win11, 11);
        let id = p.id.clone();
        reg.register(p);
        assert!(reg.set_active(&id));
        assert!(reg.unregister(&id).is_some());
        assert_eq!(reg.active_id(), None);
        assert!(reg.active().is_none());
        assert!(reg.active_prelude().is_none());
        let events = events.lock().unwrap();
        let last = events.last().unwrap();
        assert_eq!(last.reason, RotationReason::Removed);
        assert_eq!(last.current, None);
        assert_eq!(last.previous.as_deref(), Some(id.as_str()));
    }

    #[test]
    fn hooks_fire_in_registration_order() {
        let mut reg = PersonaRegistry::new();
        let order = Arc::new(StdMutex::new(Vec::new()));
        for tag in ["first", "second", "third"] {
            let sink = Arc::clone(&order);
            reg.add_rotation_hook(Box::new(move |_| sink.lock().unwrap().push(tag)));
        }
        let p = persona(PersonaProfile::Chrome131Win11, 3);
        let id = p.id.clone();
        reg.register(p);
        reg.set_active(&id);
        assert_eq!(*order.lock().unwrap(), vec!["first", "second", "third"]);
    }

    #[test]
    fn load_dir_reads_persona_store_format() {
        let dir = tempfile::tempdir().unwrap();
        let p1 = persona(PersonaProfile::Chrome131Win11, 21);
        let p2 = persona(PersonaProfile::FirefoxLinux, 22);
        std::fs::write(
            dir.path().join(format!("{}.json", p1.id)),
            serde_json::to_string_pretty(&p1).unwrap(),
        )
        .unwrap();
        std::fs::write(
            dir.path().join(format!("{}.json", p2.id)),
            serde_json::to_string(&p2).unwrap(),
        )
        .unwrap();
        // A corrupt file is reported, not fatal.
        std::fs::write(dir.path().join("broken.json"), "{ not json").unwrap();
        // Non-json files are ignored.
        std::fs::write(dir.path().join("notes.txt"), "hello").unwrap();

        let mut reg = PersonaRegistry::new();
        let report = reg.load_dir(dir.path()).unwrap();
        assert_eq!(report.loaded, 2);
        assert_eq!(report.skipped, vec!["broken.json".to_string()]);
        assert!(reg.contains(&p1.id));
        assert!(reg.contains(&p2.id));
        // The loaded persona derives the same prelude as the original.
        assert_eq!(reg.prelude(&p1.id).unwrap(), fingerprint_prelude(&p1));
    }

    #[test]
    fn load_dir_missing_directory_is_io_error() {
        let mut reg = PersonaRegistry::new();
        assert!(reg.load_dir("/definitely/does/not/exist/w244a").is_err());
    }

    #[test]
    fn active_prelude_and_seeds_follow_activation() {
        let mut reg = PersonaRegistry::new();
        assert!(reg.active_prelude().is_none());
        assert!(reg.active_prelude_bytes().is_none());
        assert!(reg.active_entropy_governor().is_none());

        let p = persona(PersonaProfile::Chrome131Android, 31);
        let id = p.id.clone();
        reg.register(p);
        assert!(reg.set_active(&id));
        assert_eq!(reg.active_prelude().unwrap(), reg.prelude(&id).unwrap());
        assert_eq!(reg.active_prelude_bytes().unwrap(), reg.prelude_bytes(&id).unwrap());
        assert!(reg.active_entropy_governor().is_some());
    }

    #[test]
    fn global_registry_roundtrip() {
        // Unique id so parallel/global state from other tests cannot collide.
        let mut p = persona(PersonaProfile::Chrome131Win11, 0x244);
        p.id = "w244a-global-registry-test".to_string();
        let expected = fingerprint_prelude(&p).into_bytes();
        let (canvas, audio) = (p.canvas_noise_seed.0, p.audio_noise_seed.0);

        register_persona(p);
        assert_eq!(persona_prelude("w244a-global-registry-test").unwrap(), expected);
        assert_eq!(persona_entropy_seeds("w244a-global-registry-test"), Some((canvas, audio)));
        assert!(set_active_persona("w244a-global-registry-test"));

        // Cleanup so the global registry does not leak into other tests.
        lock_global().unregister("w244a-global-registry-test");
        assert!(persona_prelude("w244a-global-registry-test").is_none());
    }

    #[test]
    fn w507a_persona_prelude_shared_reuses_cache_and_matches_bytes() {
        let mut p = persona(PersonaProfile::Chrome131Win11, 0x507A);
        p.id = "w507a-global-shared-test".to_string();
        let expected = fingerprint_prelude(&p).into_bytes();
        register_persona(p);
        let a = persona_prelude_shared("w507a-global-shared-test").unwrap();
        let b = persona_prelude_shared("w507a-global-shared-test").unwrap();
        assert!(Arc::ptr_eq(&a, &b));
        assert_eq!(a.as_bytes(), expected.as_slice());
        assert_eq!(persona_prelude("w507a-global-shared-test").unwrap(), expected);
        assert!(persona_prelude_shared("w507a-missing").is_none());
        lock_global().unregister("w507a-global-shared-test");
    }
}
