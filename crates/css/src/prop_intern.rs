//! Interned property names.
//!
//! Every property name the computed-style path ever looks up is interned into
//! a dense `PropertySlot` (`u16`) index. A [`ComputedStyle`] stores its values
//! in a direct-index table keyed by slot — `get`/`set` are one name→slot
//! resolution plus one direct table index, with no per-lookup allocation or
//! cloning.
//!
//! Two-tier name→slot resolution:
//!
//! * **Fast path (the layout hot path):** standard CSS property names resolve
//!   through a compile-time [`phf`] perfect hash to a fixed slot — no lock, no
//!   runtime hash, direct table index. Layout's ~80k lookups/nav use only
//!   standard names, so this is the hot path.
//! * **Slow path:** author/unknown names (e.g. from CDP `getComputedStyle`)
//!   resolve through a lazily-populated interner [`HashMap`] and get a slot at
//!   or above [`STANDARD_SLOTS`]. Rare, not on the nav hot path.
//!
//! Slots 0..[`STANDARD_SLOTS`] are reserved for standard properties (preloaded
//! into the interner at init so phf slots and interner slots agree).
//!
//! KYVELIX-W505A: the author-name interner is a bounded process-owned arena
//! (at most [`MAX_INTERNED`] distinct names). Slots are `u32`, so the old
//! `u16` wrap-around at 65,450 names (which silently aliased author names
//! onto standard slots such as `color`) is impossible. Once the cap is
//! reached, [`slot_of`] returns `None` for new names instead of leaking
//! unboundedly; callers fall back gracefully (see `ComputedStyle::set`).

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::OnceLock;

use parking_lot::RwLock;

/// Dense slot assigned to an interned property name.
///
/// KYVELIX-W505A: widened from `u16` to `u32` so author slots can never wrap
/// onto standard slots.
pub type PropertySlot = u32;

/// Number of standard property slots (reserved 0..`STANDARD_SLOTS`).
pub const STANDARD_SLOTS: PropertySlot = 86;

/// Maximum number of distinct author/unknown property names interned per
/// process. Bounds the process-global arena (worst case a few MB) even for
/// adversarial stylesheets with hundreds of thousands of unique custom
/// properties. Names beyond the cap resolve to `None` (fallback path).
pub const MAX_INTERNED: usize = 65_536;

/// Standard property names in `PropertyId` order (id 1..=86 → slot 0..=85),
/// matching [`crate::properties::PropertyRegistry`].
const STANDARD_NAMES: [&str; STANDARD_SLOTS as usize] = [
    "color",                 // 1
    "background-color",      // 2
    "background-image",      // 3
    "background-repeat",     // 4
    "background-position",   // 5
    "background-size",       // 6
    "background-attachment", // 7
    "background-origin",     // 8
    "background-clip",       // 9
    "background",            // 10
    "font-family",           // 11
    "font-size",             // 12
    "font-weight",           // 13
    "font-style",            // 14
    "font-stretch",          // 15
    "font-variant",          // 16
    "font",                  // 17
    "width",                 // 18
    "height",                // 19
    "min-width",             // 20
    "min-height",            // 21
    "max-width",             // 22
    "max-height",            // 23
    "margin-top",            // 24
    "margin-right",          // 25
    "margin-bottom",         // 26
    "margin-left",           // 27
    "margin",                // 28
    "padding-top",           // 29
    "padding-right",         // 30
    "padding-bottom",        // 31
    "padding-left",          // 32
    "padding",               // 33
    "border-top-width",      // 34
    "border-right-width",    // 35
    "border-bottom-width",   // 36
    "border-left-width",     // 37
    "border-width",          // 38
    "border-top-style",      // 39
    "border-right-style",    // 40
    "border-bottom-style",   // 41
    "border-left-style",     // 42
    "border-style",          // 43
    "border-top-color",      // 44
    "border-right-color",    // 45
    "border-bottom-color",   // 46
    "border-left-color",     // 47
    "border-color",          // 48
    "border-top",            // 49
    "border-right",          // 50
    "border-bottom",         // 51
    "border-left",           // 52
    "border",                // 53
    "display",               // 54
    "position",              // 55
    "top",                   // 56
    "right",                 // 57
    "bottom",                // 58
    "left",                  // 59
    "z-index",               // 60
    "flex-direction",        // 61
    "flex-wrap",             // 62
    "flex-flow",             // 63
    "justify-content",       // 64
    "align-items",           // 65
    "align-content",         // 66
    "flex-grow",             // 67
    "flex-shrink",           // 68
    "flex-basis",            // 69
    "flex",                  // 70
    "grid-template-columns", // 71
    "grid-template-rows",    // 72
    "grid-template-areas",   // 73
    "grid-template",         // 74
    "grid-column-start",     // 75
    "grid-column-end",       // 76
    "grid-row-start",        // 77
    "grid-row-end",          // 78
    "grid-column",           // 79
    "grid-row",              // 80
    "grid-area",             // 81
    "opacity",               // 82
    "transform",             // 83
    "transform-origin",      // 84
    "transition",            // 85
    "animation",             // 86
];

/// Compile-time perfect hash: standard property name → dense slot.
///
/// Lookup is lock-free and does no runtime hashing beyond phf's fixed
/// multiply-shift, so the layout hot path pays ~one array index per `get`.
static STANDARD: phf::Map<&'static str, PropertySlot> = phf::phf_map! {
    "color" => 0,
    "background-color" => 1,
    "background-image" => 2,
    "background-repeat" => 3,
    "background-position" => 4,
    "background-size" => 5,
    "background-attachment" => 6,
    "background-origin" => 7,
    "background-clip" => 8,
    "background" => 9,
    "font-family" => 10,
    "font-size" => 11,
    "font-weight" => 12,
    "font-style" => 13,
    "font-stretch" => 14,
    "font-variant" => 15,
    "font" => 16,
    "width" => 17,
    "height" => 18,
    "min-width" => 19,
    "min-height" => 20,
    "max-width" => 21,
    "max-height" => 22,
    "margin-top" => 23,
    "margin-right" => 24,
    "margin-bottom" => 25,
    "margin-left" => 26,
    "margin" => 27,
    "padding-top" => 28,
    "padding-right" => 29,
    "padding-bottom" => 30,
    "padding-left" => 31,
    "padding" => 32,
    "border-top-width" => 33,
    "border-right-width" => 34,
    "border-bottom-width" => 35,
    "border-left-width" => 36,
    "border-width" => 37,
    "border-top-style" => 38,
    "border-right-style" => 39,
    "border-bottom-style" => 40,
    "border-left-style" => 41,
    "border-style" => 42,
    "border-top-color" => 43,
    "border-right-color" => 44,
    "border-bottom-color" => 45,
    "border-left-color" => 46,
    "border-color" => 47,
    "border-top" => 48,
    "border-right" => 49,
    "border-bottom" => 50,
    "border-left" => 51,
    "border" => 52,
    "display" => 53,
    "position" => 54,
    "top" => 55,
    "right" => 56,
    "bottom" => 57,
    "left" => 58,
    "z-index" => 59,
    "flex-direction" => 60,
    "flex-wrap" => 61,
    "flex-flow" => 62,
    "justify-content" => 63,
    "align-items" => 64,
    "align-content" => 65,
    "flex-grow" => 66,
    "flex-shrink" => 67,
    "flex-basis" => 68,
    "flex" => 69,
    "grid-template-columns" => 70,
    "grid-template-rows" => 71,
    "grid-template-areas" => 72,
    "grid-template" => 73,
    "grid-column-start" => 74,
    "grid-column-end" => 75,
    "grid-row-start" => 76,
    "grid-row-end" => 77,
    "grid-column" => 78,
    "grid-row" => 79,
    "grid-area" => 80,
    "opacity" => 81,
    "transform" => 82,
    "transform-origin" => 83,
    "transition" => 84,
    "animation" => 85,
};

struct Interner {
    /// Author name -> slot (>= `STANDARD_SLOTS`). Standard names never enter
    /// this map: `slot_of` resolves them through the lock-free `phf` table
    /// first, so preloading 86 entries here was pure startup/memory waste
    /// (KYVELIX-W473A).
    map: HashMap<&'static str, PropertySlot>,
    /// Process-owned arena of interned author names, indexed by
    /// `slot - STANDARD_SLOTS`. Standard slots read `STANDARD_NAMES`.
    /// Entries are never removed or mutated, so the heap buffers stay valid
    /// for the rest of the process (see `intern`).
    names: Vec<Box<str>>,
    /// Maximum number of author names this interner accepts.
    cap: usize,
    /// KYVELIX-W585A: number of intern attempts refused because `cap` was
    /// reached (per-interner diagnostic).
    rejected: u64,
}

impl Interner {
    fn new(cap: usize) -> Self {
        Self {
            map: HashMap::new(),
            names: Vec::new(),
            cap,
            rejected: 0,
        }
    }

    /// Intern `name`, returning `None` once the cap is reached.
    fn intern(&mut self, name: &str) -> Option<PropertySlot> {
        if let Some(&slot) = self.map.get(name) {
            return Some(slot);
        }
        if self.names.len() >= self.cap {
            self.rejected = self.rejected.saturating_add(1);
            return None;
        }
        let slot = STANDARD_SLOTS + self.names.len() as PropertySlot;
        let boxed: Box<str> = name.into();
        // SAFETY: `boxed` is moved into `self.names`, which lives inside the
        // process-global `INTERNER` and never removes or mutates entries.
        // Moving the `Box` does not move its heap buffer, so the `&str`
        // reference stays valid for the rest of the process (`'static`).
        let key: &'static str = unsafe { &*(boxed.as_ref() as *const str) };
        self.names.push(boxed);
        self.map.insert(key, slot);
        Some(slot)
    }
}

static INTERNER: OnceLock<RwLock<Interner>> = OnceLock::new();
/// KYVELIX-W585A: set once the process-global author interner has reached
/// [`MAX_INTERNED`]. Lets overflow lookups skip the write lock while existing
/// interned names still resolve on the read path.
static CAP_FULL: AtomicBool = AtomicBool::new(false);
/// KYVELIX-W585A: lookups refused after the cap was reached (or forced in
/// unit tests). Diagnostic only — the cascade stores refused names in the
/// per-style fallback instead of silently dropping them.
static REJECTED_LOOKUPS: AtomicU64 = AtomicU64::new(0);
/// KYVELIX-W585A: property entries written into `ComputedStyle`'s overflow
/// fallback storage.
static FALLBACK_ENTRIES: AtomicU64 = AtomicU64::new(0);

#[inline]
fn interner() -> &'static RwLock<Interner> {
    INTERNER.get_or_init(|| {
        CAP_FULL.store(false, Ordering::Relaxed);
        RwLock::new(Interner::new(MAX_INTERNED))
    })
}

/// KYVELIX-W585A: explicit interner-overflow diagnostics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OverflowDiagnostics {
    /// Hard cap on distinct author/unknown names (`MAX_INTERNED`).
    pub max_interned: usize,
    /// Author names currently interned in the process-global arena.
    pub author_interned: usize,
    /// True once a lookup was refused because the cap was reached (or the
    /// test-only overflow hook fired).
    pub cap_reached: bool,
    /// Lookup attempts refused after the cap.
    pub rejected_lookups: u64,
    /// Property writes stored in per-style overflow fallback storage.
    pub fallback_entries: u64,
}

/// KYVELIX-W585A: snapshot the overflow counters.
pub fn overflow_diagnostics() -> OverflowDiagnostics {
    let author_interned = interner().read().names.len();
    OverflowDiagnostics {
        max_interned: MAX_INTERNED,
        author_interned,
        cap_reached: CAP_FULL.load(Ordering::Relaxed)
            || author_interned >= MAX_INTERNED
            || REJECTED_LOOKUPS.load(Ordering::Relaxed) > 0,
        rejected_lookups: REJECTED_LOOKUPS.load(Ordering::Relaxed),
        fallback_entries: FALLBACK_ENTRIES.load(Ordering::Relaxed),
    }
}

/// KYVELIX-W585A: record one property stored in fallback overflow storage.
#[inline]
pub(crate) fn note_fallback_entry() {
    FALLBACK_ENTRIES.fetch_add(1, Ordering::Relaxed);
}

#[inline]
fn note_rejected() -> Option<PropertySlot> {
    CAP_FULL.store(true, Ordering::Relaxed);
    REJECTED_LOOKUPS.fetch_add(1, Ordering::Relaxed);
    None
}

/// Resolve a property name to its dense slot.
///
/// Standard names hit the lock-free `phf` fast path. Author/unknown names fall
/// back to the bounded interner (allocates once per distinct name, up to
/// [`MAX_INTERNED`]); names beyond the cap return `None`.
#[inline]
pub fn slot_of(name: &str) -> Option<PropertySlot> {
    // Fast path: standard property, no lock, no runtime hash.
    if let Some(&slot) = STANDARD.get(name) {
        return Some(slot);
    }
    // KYVELIX-W585A: unit-test hook to exercise the overflow fallback without
    // filling the process-global 65,536-name arena.
    #[cfg(test)]
    if name.starts_with("--w585a-overflow") {
        REJECTED_LOOKUPS.fetch_add(1, Ordering::Relaxed);
        return None;
    }
    // Slow path: author/unknown name via the interner.
    let guard = interner().read();
    if let Some(&slot) = guard.map.get(name) {
        return Some(slot);
    }
    // KYVELIX-W585A: once the arena is full, skip the write lock; the
    // caller stores the property in its per-style fallback. W585A-R2: check
    // `CAP_FULL` while still holding the read guard — another thread may have
    // interned this name between our map probe and a post-drop flag load;
    // holding the read lock makes that insertion visible before we reject.
    if CAP_FULL.load(Ordering::Relaxed) {
        drop(guard);
        return note_rejected();
    }
    drop(guard);
    let mut guard = interner().write();
    match guard.intern(name) {
        Some(slot) => Some(slot),
        None => note_rejected(),
    }
}

/// The name for a previously interned slot.
#[allow(dead_code)] // used by tests
pub fn slot_name(slot: PropertySlot) -> &'static str {
    name_of(slot)
}

/// W395A: the `&'static str` name for a slot, without allocating or leaking
/// per call. Standard slots read the compile-time table (no lock); author
/// slots read the interner's arena-owned name. `ComputedStyle::set` uses
/// this instead of `Box::leak`ing a fresh copy of every property name for
/// every element it styles (an unbounded leak on every re-cascade).
#[inline]
pub fn name_of(slot: PropertySlot) -> &'static str {
    if let Some(&name) = STANDARD_NAMES.get(slot as usize) {
        return name;
    }
    let guard = interner().read();
    let idx = (slot - STANDARD_SLOTS) as usize;
    let s: &str = &guard.names[idx];
    // SAFETY: see `Interner::intern` — the `Box<str>` lives in the static
    // interner and is never removed, so its buffer is valid for `'static`.
    unsafe { &*(s as *const str) }
}

/// Number of names interned so far.
#[allow(dead_code)] // used by tests
pub fn slot_count() -> usize {
    STANDARD_SLOTS as usize + interner().read().names.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn standard_names_map_to_fixed_slots() {
        assert_eq!(slot_of("color"), Some(0));
        assert_eq!(slot_of("display"), Some(53));
        assert_eq!(slot_of("animation"), Some(85));
        assert_eq!(slot_name(0), "color");
        assert_eq!(slot_name(53), "display");
    }

    #[test]
    fn author_names_get_dynamic_slots_above_standard() {
        let a = slot_of("__w313a_author_prop");
        assert!(a.is_some() && a.unwrap() >= STANDARD_SLOTS);
        // Same name -> same slot, no growth.
        assert_eq!(slot_of("__w313a_author_prop"), a);
    }

    #[test]
    fn unknown_name_without_set_returns_none_through_interner() {
        // `slot_of` allocates on first sight; there is no "miss" distinction
        // by design — callers treat `None` from `ComputedStyle::get` as
        // absent. This test just confirms repeatability.
        let a = slot_of("__w313a_repeatable");
        assert_eq!(slot_of("__w313a_repeatable"), a);
    }

    #[test]
    fn w505a_unknown_names_fallback_roundtrip() {
        let name = "__w505a_unknown_fallback_prop";
        let slot = slot_of(name).expect("unknown name below cap interns");
        assert!(slot >= STANDARD_SLOTS);
        assert_eq!(slot_of(name), Some(slot));
        assert_eq!(name_of(slot), name);
        assert_eq!(slot_name(slot), name);
        // Standard slots are unaffected by author interning.
        assert_eq!(slot_of("color"), Some(0));
        assert_eq!(slot_of("display"), Some(53));
        assert_eq!(slot_of("animation"), Some(85));
        assert_eq!(name_of(0), "color");
        assert_eq!(name_of(85), "animation");
    }

    #[test]
    fn w505a_simulated_small_cap_overflow_is_safe() {
        let mut it = Interner::new(4);
        let mut slots = Vec::new();
        for i in 0..4 {
            let name = format!("--w505a-small-{i}");
            let slot = it.intern(&name).expect("within cap");
            assert_eq!(slot, STANDARD_SLOTS + i as PropertySlot);
            slots.push((name, slot));
        }
        // Beyond the cap: None, no growth, no panic, no slot reuse.
        for i in 4..100 {
            let name = format!("--w505a-small-{i}");
            assert_eq!(it.intern(&name), None);
        }
        assert_eq!(it.names.len(), 4);
        assert_eq!(it.map.len(), 4);
        // KYVELIX-W585A: overflow attempts are counted, existing hits are not.
        assert_eq!(it.rejected, 96);
        for (name, _) in &slots {
            assert!(it.intern(name).is_some());
        }
        assert_eq!(it.rejected, 96);
        // Existing names still resolve to their original slots.
        for (name, slot) in &slots {
            assert_eq!(it.intern(name), Some(*slot));
            assert_eq!(&*it.names[(*slot - STANDARD_SLOTS) as usize], name.as_str());
        }
    }

    #[test]
    fn w505a_over_65450_unique_names_no_corruption() {
        // 100k unique names: the old u16 slot wrapped at 65,450 and aliased
        // author names onto standard slots (e.g. slot 0 == "color").
        let mut it = Interner::new(MAX_INTERNED);
        let total = 100_000usize;
        let mut interned = 0usize;
        for i in 0..total {
            let name = format!("--w505a-p{i}");
            match it.intern(&name) {
                Some(slot) => {
                    assert_eq!(slot, STANDARD_SLOTS + interned as PropertySlot);
                    assert!(slot < STANDARD_SLOTS + MAX_INTERNED as PropertySlot);
                    assert_eq!(&*it.names[interned], name.as_str());
                    interned += 1;
                }
                None => {
                    assert_eq!(interned, MAX_INTERNED);
                    // Overflow names stay None on repeat and never grow.
                    assert_eq!(it.intern(&name), None);
                }
            }
        }
        assert_eq!(interned, MAX_INTERNED);
        assert_eq!(it.names.len(), MAX_INTERNED);
        assert_eq!(it.map.len(), MAX_INTERNED);
        // Standard slots are still intact (no wrap-around aliasing).
        assert_eq!(STANDARD.get("color"), Some(&0));
        assert_eq!(STANDARD.get("display"), Some(&53));
        assert_eq!(STANDARD.get("animation"), Some(&85));
        // Spot-check roundtrip of the last interned name.
        let last = format!("--w505a-p{}", MAX_INTERNED - 1);
        let last_slot = it.intern(&last).expect("last interned name");
        assert_eq!(last_slot, STANDARD_SLOTS + MAX_INTERNED as PropertySlot - 1);
        assert_eq!(&*it.names[(last_slot - STANDARD_SLOTS) as usize], last.as_str());
    }

    #[test]
    fn w505a_memory_bounded_under_100k_unique_names() {
        let mut it = Interner::new(MAX_INTERNED);
        for i in 0..100_000usize {
            let name = format!("--w505a-mem-{i}");
            let _ = it.intern(&name);
        }
        assert_eq!(it.names.len(), MAX_INTERNED);
        assert_eq!(it.map.len(), MAX_INTERNED);
        // Arena payload + Box headers + map capacity stay bounded (well under
        // 16 MiB even with HashMap load factor and name bytes).
        let arena_bytes: usize = it
            .names
            .iter()
            .map(|s| s.len() + std::mem::size_of::<Box<str>>())
            .sum();
        let map_bytes = it.map.capacity()
            * (std::mem::size_of::<&'static str>() + std::mem::size_of::<PropertySlot>());
        assert!(
            arena_bytes + map_bytes < 16 * 1024 * 1024,
            "interner memory not bounded: arena {arena_bytes} + map {map_bytes}"
        );
    }

    #[test]
    fn w505a_repeated_lookups_fast() {
        let author = "__w505a_hot_author_prop";
        let author_slot = slot_of(author).expect("author prop");
        let start = std::time::Instant::now();
        let mut acc = 0u64;
        for i in 0..200_000u64 {
            let s = match i % 4 {
                0 => slot_of("color"),
                1 => slot_of("display"),
                2 => slot_of(author),
                _ => slot_of("animation"),
            };
            acc = acc.wrapping_add(s.unwrap() as u64);
        }
        let elapsed = start.elapsed();
        assert_eq!(acc, 200_000 / 4 * (0 + 53 + author_slot as u64 + 85));
        // Very loose bound: 200k lookups should take a few ms, not seconds.
        assert!(elapsed.as_secs_f64() < 5.0, "lookups too slow: {elapsed:?}");
    }
}
