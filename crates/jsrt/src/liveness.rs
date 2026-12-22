//! KYVELIX-W272A — debug-only context-generation guard for
//! [`crate::value::JsValue`].
//!
//! W269A found a deterministic SIGSEGV when a `JsValue` is dropped after
//! its [`crate::context::Context`]: `JS_FreeValue` then runs drop glue
//! against a freed QuickJS heap. The crash is silent on a fresh process
//! (the freed pages still map) and only fires after heap churn, which
//! makes it a heisenbug in soak tests.
//!
//! The guard turns that silent corruption into a loud, deterministic
//! panic in debug builds:
//!
//! * every owning `Context` registers a process-unique **generation**,
//!   keyed by its native context pointer, when it is created;
//! * `JsValue` captures the generation of its context at creation
//!   (`from_raw` / `Clone`);
//! * `Context::drop` retires the generation after all internal value
//!   teardown (host fns, wasm import table, teardown GC — all of which
//!   drop `JsValue`s while the context is still alive) and before
//!   `JS_FreeContext`;
//! * `JsValue::drop` asserts (debug-only) that its generation is still
//!   alive **before** calling `JS_FreeValue`, so the panic replaces the
//!   corruption instead of following it.
//!
//! A stale value keeps failing even if the OS hands the same address to a
//! new context: generations are never reused, and the pointer key is
//! re-registered under a fresh generation.
//!
//! Release builds compile this module out entirely — `JsValue` carries no
//! generation field and no check runs. Zero cost, unchanged layout.

#[cfg(debug_assertions)]
use std::collections::HashMap;
#[cfg(debug_assertions)]
use std::sync::atomic::{AtomicU64, Ordering};
#[cfg(debug_assertions)]
use std::sync::{Mutex, OnceLock};

use crate::ffi;

/// Process-unique generation counter. Starts at 1; generation 0 means
/// "untracked" (a context pointer jsrt did not create).
#[cfg(debug_assertions)]
static NEXT_GENERATION: AtomicU64 = AtomicU64::new(1);

/// Live generations: pointer → generation (for `generation_of`) plus the
/// inverse generation → pointer set for O(1) `is_alive` and exact O(1)
/// `retire` (KYVELIX-W565A replaced the linear `values().any` scan and
/// `retain` sweep). Freed exactly when the owning `Context` drops.
#[cfg(debug_assertions)]
#[derive(Default)]
struct Live {
    by_ctx: HashMap<usize, u64>,
    by_gen: HashMap<u64, usize>,
}

/// A pointer is in the map only while its owning `Context` is alive.
#[cfg(debug_assertions)]
static LIVE: OnceLock<Mutex<Live>> = OnceLock::new();

#[cfg(debug_assertions)]
fn live() -> std::sync::MutexGuard<'static, Live> {
    // A panic while the lock is held must not poison the registry: every
    // entry point below is a short, non-reentrant critical section.
    LIVE.get_or_init(|| Mutex::new(Live::default()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Register a freshly created owning context; returns its generation.
#[cfg(debug_assertions)]
pub(crate) fn register(ctx: *mut ffi::JSContext) -> u64 {
    let generation = NEXT_GENERATION.fetch_add(1, Ordering::Relaxed);
    let key = ctx as usize;
    let mut g = live();
    // If the OS handed back an address still mapped, retire the stale gen.
    if let Some(old) = g.by_ctx.insert(key, generation) {
        g.by_gen.remove(&old);
    }
    g.by_gen.insert(generation, key);
    generation
}

/// Retire `generation` — its context is about to be freed.
#[cfg(debug_assertions)]
pub(crate) fn retire(generation: u64) {
    if generation != 0 {
        let mut g = live();
        if let Some(ctx) = g.by_gen.remove(&generation) {
            g.by_ctx.remove(&ctx);
        }
    }
}

/// The generation of the live context at `ctx`, or 0 when untracked.
#[cfg(debug_assertions)]
pub(crate) fn generation_of(ctx: *mut ffi::JSContext) -> u64 {
    live().by_ctx.get(&(ctx as usize)).copied().unwrap_or(0)
}

/// Is `generation` still alive? Generation 0 (untracked context) counts as
/// alive so the guard never fires on values from contexts jsrt did not
/// create — the guard must never produce false positives.
#[cfg(debug_assertions)]
pub(crate) fn is_alive(generation: u64) -> bool {
    generation == 0 || live().by_gen.contains_key(&generation)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A null pointer stands in for a context pointer: the registry only
    /// ever compares keys, it never dereferences them.
    const FAKE_CTX: *mut ffi::JSContext = std::ptr::null_mut();

    #[test]
    fn register_retire_round_trip() {
        let gen = register(FAKE_CTX);
        assert_ne!(gen, 0, "generations start at 1");
        assert_eq!(generation_of(FAKE_CTX), gen);
        assert!(is_alive(gen));
        retire(gen);
        assert!(!is_alive(gen), "a retired generation is dead");
        assert_eq!(generation_of(FAKE_CTX), 0, "the pointer is untracked again");
    }

    #[test]
    fn untracked_generation_counts_as_alive() {
        assert!(is_alive(0), "generation 0 (untracked) must never trip the guard");
    }

    /// KYVELIX-W565A: register/retire churn must leave both live maps at
    /// their baseline size (O(1) retire, no stale by_gen entries).
    #[test]
    fn registry_churn_returns_to_baseline() {
        let base_ctx = live().by_ctx.len();
        let base_gen = live().by_gen.len();
        for i in 0..2000usize {
            // Never dereferenced — identifier only; 0 is reserved for FAKE_CTX.
            let p = (i + 1) as *mut ffi::JSContext;
            let gen = register(p);
            assert_eq!(generation_of(p), gen);
            assert!(is_alive(gen));
            retire(gen);
            assert_eq!(generation_of(p), 0);
            assert!(!is_alive(gen));
        }
        let g = live();
        assert_eq!(g.by_ctx.len(), base_ctx, "by_ctx must not grow");
        assert_eq!(g.by_gen.len(), base_gen, "by_gen must not grow");
        assert_eq!(g.by_ctx.len(), g.by_gen.len(), "inverse maps stay in sync");
    }

    #[test]
    fn generations_are_unique_and_address_reuse_is_caught() {
        let first = register(FAKE_CTX);
        retire(first);
        // The OS hands the same address to a new context: a fresh
        // generation, and the stale one stays dead.
        let second = register(FAKE_CTX);
        assert_ne!(first, second);
        assert!(!is_alive(first), "the stale generation must stay dead");
        assert!(is_alive(second));
        retire(second);
    }
}