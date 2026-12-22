//! KYVELIX-W88B — AOT backend prototype (feature `backend-aot`).
//!
//! Production target (readme.md §5.0 backend table): the **AOT engine** —
//! V8 frontend, QuickJS-class low memory — the future production engine that
//! takes over from the V8/Node integration-verification roles once landed.
//! This wave is **scoping + prototype**, not the real engine: the module
//! implements `trait JsEngine` over the existing QuickJS machinery (no new
//! native dependency, zero cost when the feature is off) with a
//! **bytecode-first prelude path** in three tiers:
//!
//! 1. **Baked blob (true AOT).** [`AotEngine::install_baked`] runs a blob
//!    compiled ahead of time — at build time, by `qjsc-lite`, or by a later
//!    boot's cache — with zero compile and zero hashing, and *bakes* it:
//!    the blob is registered process-wide, so every later world installs it
//!    from bytecode through [`AotEngine::install_prelude_chain`] without the
//!    caller re-supplying the bytes. This is the shape a real AOT engine
//!    ships: the code cache is an artifact, not a boot cost.
//!    KYVELIX-W172A completes the tier for a production boot: `bake_blob`
//!    writes the artifact at build time and `KYVELIX_AOT_BAKED_BLOB=<path>`
//!    makes [`AotEngine::new`] find, verify and register it by itself (the
//!    source travels inside the file, so the artifact is self-describing) —
//!    see [`baked`].
//!    KYVELIX-W180A closes the last gap in the tier: the **production**
//!    path reaches it too. Worlds are created through the engine-agnostic
//!    seam (`JsEngine::compile_prelude` → [`AotPreludeStore::warm`]), and
//!    `warm` used to try memory → disk → compile without ever consulting
//!    the registry, so a boot with a valid artifact still logged
//!    `prelude tier=compile` (W179A flagged it; only
//!    `install_prelude_chain` consulted tier 1, and no production caller
//!    can use it — the seam law forbids `cdp` naming an engine type).
//!    `warm` now consults the registry **first** (baked → memory → disk →
//!    compile), and the tier travels with the handle so a blob that cannot
//!    be installed is still evicted fail-closed (W118A).
//! 2. **Process-wide store (first-boot compile, then free).** The first
//!    [`JsEngine::compile_prelude`] for a source compiles it and stores ONE
//!    `Arc` in the process-wide [`AotPreludeStore`]; every later world gets
//!    that same `Arc` — never a re-compile, never a per-world copy. Store
//!    identity is a `(len, bytes)` compare against the held sources, so a
//!    warm lookup costs a memcmp instead of a full source hash. Under it
//!    sits the **on-disk cache** (KYVELIX-W136A N4,
//!    [`AotDiskCache`]): a blob published by an earlier boot is verified
//!    and promoted, so a cold boot pays a file read instead of the full
//!    parse+compile (~157 ms for the real dom prelude, measured).
//! 3. **Direct eval (fallback).** Any blob failure degrades to evaluating
//!    the original source — behaviour-neutral, the same guarantee the
//!    QuickJS backend makes.
//!
//! **Fail closed (KYVELIX-W118A).** QuickJS bytecode is not a safe input
//! format, so the chain never trusts a blob it was handed: a blob that
//! cannot be installed is *evicted* from the registry (never retried), the
//! world is built from source, and the next world takes the next tier down
//! (baked → store → direct). An eviction only ever removes the blob that
//! actually failed — a foreign, caller-held blob never evicts the store's
//! good entry for the same source.
//!
//! **Shared world runtime (KYVELIX-W118A D3, KYVELIX-W136A N1: default).**
//! QuickJS interns atoms per *runtime* (`rt->atom_array`), and contexts of
//! one runtime share them automatically — so [`AotEngine::new`] puts every
//! AOT world on ONE process-wide runtime: one atom table and one GC heap
//! per process instead of per target (W118A measured 3.86x less heap and
//! 3.14x less RSS for 10 worlds). **Constraint: worlds on a shared runtime
//! must be used from a single thread (or fully serialized) — a QuickJS
//! runtime is not thread-safe.** The escape hatch is
//! `KYVELIX_AOT_SHARED_RUNTIME=0` (read once per process) or
//! [`AotEngine::with_shared_world_runtime`]`(false)` for one engine; the
//! per-target-runtime mode stays available for callers that need multi-tab
//! parallelism.
//!
//! What a real V8-frontend AOT changes (design doc:
//! `worktrack/w88b-aot-design.md`): the frontend (parser + bytecode/code
//! emitter), the code-cache format, and the inspector mapping. The seam
//! (`trait JsEngine`), the selector wiring, the prelude-bc strategy and the
//! measurement harness are designed to carry over unchanged.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

use crate::backends::quickjs::{QuickJsEngine, QuickJsEventLoop, QuickJsWebApiRegistry};
use crate::engine::{
    EngineFeature, InstallMode, JsContextHandle, JsEngine, JsError, JsEventLoop, JsRuntimeHandle,
    JsValueHandle, PreludeBytecode, PreludeCacheStats, PreludeKey, RuntimeOptions, WebApiRegistry,
};
use crate::snapshot::{InstallMode as SnapshotInstallMode, PreludeBytecode as QuickJsPreludeBytecode};

mod baked;
mod disk;
pub use baked::{
    bake_blob, bake_blob_with_filename, load_baked_blob_from, load_env_baked_blob,
    resolve_baked_blob_path, BakedArtifact, BAKED_BLOB_ENV, LoadedBaked,
};
pub use disk::{AotDiskCache, DiskLoad};

// ---------------------------------------------------------------------------
// Compiled-prelude handle (engine-agnostic wrapper over the QuickJS blob)
// ---------------------------------------------------------------------------

/// Wrapper that carries the process-wide compiled blob through the
/// engine-agnostic [`PreludeBytecode`] trait. The inner `Arc` is shared with
/// the [`AotPreludeStore`] — installing it into a world never copies it.
///
/// KYVELIX-W180A: the handle also carries the **tier it came from**, so the
/// install path attributes the install to the right counter and — when a
/// blob cannot be installed — evicts the right registry entry (fail closed,
/// W118A) without re-querying the store.
pub struct AotPreludeBytecode {
    blob: Arc<QuickJsPreludeBytecode>,
    tier: Tier,
}

impl AotPreludeBytecode {
    /// Wrap an already-compiled blob from the **store** tier (a memory
    /// hit, a disk promotion or a fresh compile) — the public constructor
    /// for callers outside this module (measurement harnesses, tests).
    pub fn from_arc(blob: Arc<QuickJsPreludeBytecode>) -> Self {
        Self {
            blob,
            tier: Tier::Store,
        }
    }

    /// Wrap a blob served by the tiered warm, carrying the tier that served
    /// it (module-private: `Tier` is an implementation detail).
    fn new(blob: Arc<QuickJsPreludeBytecode>, tier: Tier) -> Self {
        Self { blob, tier }
    }

    /// Whether this handle holds a tier-1 baked blob — the evidence that a
    /// world was served from the ahead-of-time artifact (diagnostics and
    /// tests; production reads the same fact from
    /// [`AotStats::baked_hits`]).
    pub fn is_baked(&self) -> bool {
        matches!(self.tier, Tier::Baked)
    }

    /// The serialized blob, for the ahead-of-time (baked) tier: a caller
    /// that holds this handle can install the same compiled prelude into
    /// later worlds with zero compile and zero hashing.
    pub fn as_bytes(&self) -> &[u8] {
        self.blob.as_bytes()
    }
}

impl PreludeBytecode for AotPreludeBytecode {
    fn key(&self) -> PreludeKey {
        let k = self.blob.key();
        PreludeKey {
            hash: k.hash(),
            source_len: k.source_len(),
        }
    }
    fn bytecode_len(&self) -> usize {
        self.blob.bytecode_len()
    }
    fn filename(&self) -> &str {
        self.blob.filename()
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

fn convert_install_mode(mode: SnapshotInstallMode) -> InstallMode {
    match mode {
        SnapshotInstallMode::Bytecode => InstallMode::Bytecode,
        SnapshotInstallMode::Fallback => InstallMode::Fallback,
        SnapshotInstallMode::Direct => InstallMode::Direct,
    }
}

// ---------------------------------------------------------------------------
// Tier diagnostics (KYVELIX-W156A)
// ---------------------------------------------------------------------------

/// `KYVELIX_AOT_DEBUG=1` prints one line per AOT prelude-tier decision to
/// stderr, so a boot can be audited for which tier served each world
/// (store-memory / disk / compile / baked, and the install mode) without a
/// profiler. Read once per process; off by default — one relaxed atomic
/// load per call and no formatting work when disabled.
fn aot_debug(msg: &str) {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    if *ENABLED.get_or_init(|| std::env::var_os("KYVELIX_AOT_DEBUG").is_some()) {
        eprintln!("[aot] {msg}");
    }
}

/// Stable label for a registry tier (diagnostics only).
fn tier_label(tier: Tier) -> &'static str {
    match tier {
        Tier::Baked => "baked",
        Tier::Store => "store",
    }
}

/// Which registry tier a compiled prelude came from.
///
/// KYVELIX-W180A: provenance is decided once, where the blob is handed
/// out, and travels with the handle — so the install path attributes the
/// install to the right counter and evicts the right registry entry on a
/// failed install (fail closed, W118A) without a second lookup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tier {
    /// Tier 1: an ahead-of-time (baked) blob from the registry.
    Baked,
    /// Tier 2: the process-wide store — a memory hit, a disk promotion or
    /// a fresh compile.
    Store,
}

// ---------------------------------------------------------------------------
// Process-wide compiled-prelude store
// ---------------------------------------------------------------------------

/// Cumulative counters for the AOT prelude path (measurement / diagnostics).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct AotStats {
    /// Distinct prelude sources compiled to bytecode in this process.
    pub warms: u64,
    /// Total time spent compiling prelude bytecode (microseconds).
    pub warm_us: u128,
    /// Store lookups served without compiling (the bytecode-first hit).
    pub store_hits: u64,
    /// KYVELIX-W180A: warm lookups served from the tier-1 baked registry —
    /// worlds that took the ahead-of-time blob with zero compile and zero
    /// hashing. The counter W179A's boot trace was missing: a boot with a
    /// valid artifact used to log `prelude tier=compile` because the seam
    /// path never consulted the registry.
    pub baked_hits: u64,
    /// Worlds created through AOT-backend runtimes.
    pub worlds_created: u64,
    /// Prelude installs served from a baked (ahead-of-time) blob.
    pub baked_installs: u64,
    /// Prelude installs served from process-wide store bytecode.
    pub bytecode_installs: u64,
    /// Prelude installs that fell back to evaluating the source.
    pub fallback_installs: u64,
    /// Prelude installs that went straight to source eval (cache disabled
    /// or no native context recoverable through the seam).
    pub direct_installs: u64,
    /// Total prelude install time (microseconds).
    pub install_us: u128,
    /// Blobs evicted after a failed install — the fail-closed counter.
    /// A dead blob is dropped so no later world retries it.
    pub blob_evictions: u64,
    /// Worlds created on the process-wide shared runtime (D3): one atom
    /// table and one GC heap for the whole process.
    pub shared_worlds: u64,
    /// Prelude blobs loaded from the on-disk cache (N4) — a boot that
    /// skipped the compile entirely.
    pub disk_hits: u64,
    /// Prelude blobs published to the on-disk cache (N4).
    pub disk_stores: u64,
    /// On-disk cache files evicted after failing verification (N4): a
    /// corrupt entry is deleted so no later boot re-reads it.
    pub disk_evictions: u64,
    /// Total time spent reading + verifying on-disk blobs (microseconds).
    pub disk_load_us: u128,
}

/// One compiled prelude plus the source it was compiled from (the store's
/// identity check compares against it, so a warm lookup never re-hashes).
struct AotEntry {
    source: String,
    blob: Arc<QuickJsPreludeBytecode>,
}

/// One ahead-of-time blob plus the source it belongs to. Provenance is the
/// point: baked blobs arrive from outside this process (build-time
/// `qjsc-lite` output, a previous boot's cache, another process), so they
/// are untrusted input — a blob that fails to install is evicted, never
/// retried (fail closed). The store tier's blobs are compiled in-process
/// and keep the behaviour-neutral fallback without eviction pressure.
struct AotBakedEntry {
    source: String,
    blob: Arc<QuickJsPreludeBytecode>,
}

/// A blob handed back by the store's tiered warm together with the tier
/// that served it (KYVELIX-W180A).
struct Warmed {
    /// The compiled blob — the registry's own `Arc`, never a copy.
    blob: Arc<QuickJsPreludeBytecode>,
    /// The tier that served it.
    tier: Tier,
}

/// Identity compare used by both tiers: exact `(len, bytes)` equality, so
/// a warm lookup is a memcmp and never a source hash.
fn same_source(held: &str, source: &str) -> bool {
    held.len() == source.len() && held.as_bytes() == source.as_bytes()
}

/// Process-wide store of compiled prelude bytecode.
///
/// The AOT engine's answer to "compile the prelude once per process": one
/// `Arc<PreludeBytecode>` per distinct source, shared by every world.
///
/// Three tiers live here, in the order the chain tries them:
///
/// - `baked` — tier 1: ahead-of-time blobs, registered once per process
///   ([`AotPreludeStore::register_baked`]) and installed into every later
///   world with zero compile and zero hashing.
/// - `entries` — tier 2: in-process compile-once blobs.
/// - `disk` — the persistence tier under both (KYVELIX-W136A N4): a blob
///   published by an earlier boot is loaded and promoted into `entries`,
///   so a cold boot pays a verified file read instead of the full
///   parse+compile. Fail-closed and content-addressed — see
///   [`AotDiskCache`].
pub struct AotPreludeStore {
    entries: Mutex<HashMap<[u8; 16], AotEntry>>,
    baked: Mutex<Vec<AotBakedEntry>>,
    /// The on-disk blob cache (N4). Holds no blob itself; it reads,
    /// verifies and hands back a fresh `Arc` that the caller promotes.
    disk: AotDiskCache,
    stats: Mutex<AotStats>,
}

impl Default for AotPreludeStore {
    fn default() -> Self {
        Self::new()
    }
}

impl AotPreludeStore {
    /// An empty store whose disk tier resolves its directory from the
    /// environment (see [`AotDiskCache`]).
    pub fn new() -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
            baked: Mutex::new(Vec::new()),
            disk: AotDiskCache::new(),
            stats: Mutex::new(AotStats::default()),
        }
    }

    /// A store pinned to `dir` for its disk tier; `None` disables the disk
    /// tier entirely (memory-only — the W118A shape). Tests pin a directory
    /// to stay hermetic and disable it to prove the memory-only path.
    pub fn with_disk_dir(dir: Option<PathBuf>) -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
            baked: Mutex::new(Vec::new()),
            disk: AotDiskCache::with_dir(dir),
            stats: Mutex::new(AotStats::default()),
        }
    }

    /// The process-wide store.
    pub fn shared() -> &'static AotPreludeStore {
        static SHARED: OnceLock<AotPreludeStore> = OnceLock::new();
        SHARED.get_or_init(AotPreludeStore::new)
    }

    /// Snapshot of the cumulative counters.
    pub fn stats(&self) -> AotStats {
        self.stats.lock().map(|s| *s).unwrap_or_default()
    }

    /// Compiled bytecode for `source`, compiling (once) on a miss.
    ///
    /// Returns `None` when the bytecode cache is disabled
    /// (`KYVELIX_PRELUDE_CACHE=0`), the backend cannot reach a native
    /// context, or compilation fails — the caller then uses the legacy
    /// direct-eval path, exactly like a cacheless backend.
    ///
    /// Lookup order (KYVELIX-W136A N4, KYVELIX-W180A): **baked** (tier 1,
    /// the ahead-of-time artifact) → memory identity → on-disk blob
    /// (promoted into memory on a hit) → compile once and publish.
    ///
    /// This is the seam-visible entry point: production worlds are created
    /// through [`JsEngine::compile_prelude`], which lands here. The tier
    /// that served the blob is recoverable from the handle it hands back
    /// ([`AotPreludeBytecode::is_baked`]) and from
    /// [`AotStats::baked_hits`].
    pub fn warm(
        &self,
        ctx: &mut dyn JsContextHandle,
        source: &str,
        filename: &str,
    ) -> Option<Arc<QuickJsPreludeBytecode>> {
        self.warm_tiered(ctx, source, filename).map(|w| w.blob)
    }

    /// [`AotPreludeStore::warm`] plus the tier that served the blob
    /// (KYVELIX-W180A).
    ///
    /// The production path needs the tier: a blob that fails to install
    /// must be evicted from the registry it came from (fail closed, W118A),
    /// and a baked blob that a later world would otherwise retry forever
    /// is exactly the case the plain `warm` could not express.
    ///
    /// Module-private on purpose: `Tier` is an implementation detail, and
    /// callers outside this module read the same fact from
    /// [`AotStats::baked_hits`] and [`AotPreludeBytecode::is_baked`].
    fn warm_tiered(
        &self,
        ctx: &mut dyn JsContextHandle,
        source: &str,
        filename: &str,
    ) -> Option<Warmed> {
        if !crate::snapshot::cache_enabled() {
            return None;
        }
        // KYVELIX-W180A: tier 1 first. A boot with a valid baked artifact
        // must be served by it — the whole point of baking is that no world
        // ever pays the compile. The registry is keyed by the source
        // embedded in the artifact (W172A's trailer), so a lookup is an
        // exact (len, bytes) identity check: a world asking for a
        // different source never sees this blob.
        if let Some(blob) = self.baked_lookup(source) {
            self.bump(|s| s.baked_hits += 1);
            aot_debug(&format!(
                "prelude tier=baked source_len={} bytecode_len={}",
                source.len(),
                blob.bytecode_len()
            ));
            return Some(Warmed {
                blob,
                tier: Tier::Baked,
            });
        }
        // Fast path: identity by (length, bytes) against the held sources.
        // The dom prelude is ~1.4 MB, so this replaces a full source hash
        // with a memcmp on every warm lookup (the store holds a handful of
        // entries, so the scan stays trivial).
        if let Some(hit) = self.lookup(source) {
            self.bump(|s| s.store_hits += 1);
            aot_debug(&format!(
                "prelude tier=store-memory source_len={} bytecode_len={}",
                source.len(),
                hit.bytecode_len()
            ));
            return Some(Warmed {
                blob: hit,
                tier: Tier::Store,
            });
        }
        // N4 disk tier: a blob published by an earlier boot. A hit is
        // promoted into the memory map, so this process pays the verified
        // read once and every later world is a memcmp away.
        let disk_t0 = Instant::now();
        match self.disk.load(source) {
            DiskLoad::Hit(blob) => {
                let load_us = disk_t0.elapsed().as_micros();
                let key = blob.key().hash();
                if let Ok(mut entries) = self.entries.lock() {
                    entries.insert(
                        key,
                        AotEntry {
                            source: source.to_string(),
                            blob: Arc::clone(&blob),
                        },
                    );
                }
                self.bump(|s| {
                    s.disk_hits += 1;
                    s.disk_load_us += load_us;
                });
                aot_debug(&format!(
                    "prelude tier=disk source_len={} bytecode_len={} load_us={}",
                    source.len(),
                    blob.bytecode_len(),
                    load_us
                ));
                return Some(Warmed {
                    blob,
                    tier: Tier::Store,
                });
            }
            DiskLoad::Corrupt => {
                self.bump(|s| s.disk_evictions += 1);
                aot_debug("prelude tier=disk-corrupt (evicted, recompiling)");
            }
            DiskLoad::Miss => {}
        }
        // Slow path: compile once and publish.
        let t0 = Instant::now();
        // `compile_for_handle` already hands back the shared `Arc`.
        let compiled = crate::snapshot::compile_for_handle(ctx, source, filename)?;
        let warm_us = t0.elapsed().as_micros();
        let key = compiled.key().hash();
        if let Ok(mut entries) = self.entries.lock() {
            entries.insert(
                key,
                AotEntry {
                    source: source.to_string(),
                    blob: Arc::clone(&compiled),
                },
            );
        }
        // N4: publish the fresh blob so the NEXT boot (cold memory) loads
        // it from disk instead of paying this compile again.
        let stored = self.disk.store(source, &compiled);
        self.bump(|s| {
            s.warms += 1;
            s.warm_us += warm_us;
            if stored {
                s.disk_stores += 1;
            }
        });
        aot_debug(&format!(
            "prelude tier=compile source_len={} bytecode_len={} warm_us={} disk_published={}",
            source.len(),
            compiled.bytecode_len(),
            warm_us,
            stored
        ));
        Some(Warmed {
            blob: compiled,
            tier: Tier::Store,
        })
    }

    /// Look up an already-compiled blob without compiling (measurement).
    pub fn lookup(&self, source: &str) -> Option<Arc<QuickJsPreludeBytecode>> {
        let entries = self.entries.lock().ok()?;
        entries
            .values()
            .find(|e| e.source.len() == source.len() && e.source.as_bytes() == source.as_bytes())
            .map(|e| Arc::clone(&e.blob))
    }

    /// Entries held and total serialized bytecode bytes (diagnostics).
    pub fn footprint(&self) -> (usize, usize) {
        self.entries
            .lock()
            .map(|g| {
                g.values()
                    .map(|e| (1usize, e.blob.bytecode_len()))
                    .fold((0usize, 0usize), |(a, b), (x, y)| (a + x, b + y))
            })
            .unwrap_or((0, 0))
    }

    /// The on-disk blob cache (N4) — diagnostics and tests.
    pub fn disk(&self) -> &AotDiskCache {
        &self.disk
    }

    // -- Tier 1: the baked (ahead-of-time) registry -------------------------

    /// Register an ahead-of-time blob for `source` — **bake once per
    /// process**. Replaces any earlier baked entry for the same source (a
    /// newer artifact supersedes an older one) and never touches the store
    /// tier, so a dead baked blob cannot poison a good store entry.
    pub fn register_baked(&self, source: &str, blob: Arc<QuickJsPreludeBytecode>) {
        if let Ok(mut baked) = self.baked.lock() {
            if let Some(entry) = baked.iter_mut().find(|e| same_source(&e.source, source)) {
                entry.blob = blob;
                return;
            }
            baked.push(AotBakedEntry {
                source: source.to_string(),
                blob,
            });
        }
    }

    /// The baked blob for `source`, if one was registered (tier 1).
    pub fn baked_lookup(&self, source: &str) -> Option<Arc<QuickJsPreludeBytecode>> {
        let baked = self.baked.lock().ok()?;
        baked
            .iter()
            .find(|e| same_source(&e.source, source))
            .map(|e| Arc::clone(&e.blob))
    }

    /// Drop the baked entry for `source` (fail-closed eviction). Returns
    /// whether an entry was removed.
    pub fn evict_baked(&self, source: &str) -> bool {
        let Ok(mut baked) = self.baked.lock() else {
            return false;
        };
        let before = baked.len();
        baked.retain(|e| !same_source(&e.source, source));
        baked.len() != before
    }

    /// Drop the store entry for `source` — but only when it is still the
    /// blob that just failed to install. A foreign (caller-held) blob never
    /// evicts the store's entry for the same source: the good blob survives.
    pub fn evict_store_if_same(&self, source: &str, blob: &Arc<QuickJsPreludeBytecode>) -> bool {
        let Ok(mut entries) = self.entries.lock() else {
            return false;
        };
        let Some(key) = entries
            .iter()
            .find(|(_, e)| same_source(&e.source, source))
            .map(|(k, _)| *k)
        else {
            return false;
        };
        let Some(entry) = entries.get(&key) else {
            return false;
        };
        if !Arc::ptr_eq(&entry.blob, blob) {
            return false;
        }
        entries.remove(&key);
        true
    }

    /// Baked-tier footprint: (entries, serialized bytes) held process-wide.
    pub fn baked_footprint(&self) -> (usize, usize) {
        self.baked
            .lock()
            .map(|g| {
                g.iter()
                    .map(|e| (1usize, e.blob.bytecode_len()))
                    .fold((0usize, 0usize), |(a, b), (x, y)| (a + x, b + y))
            })
            .unwrap_or((0, 0))
    }

    fn bump(&self, f: impl FnOnce(&mut AotStats)) {
        if let Ok(mut guard) = self.stats.lock() {
            f(&mut guard);
        }
    }
}

// ---------------------------------------------------------------------------
// Engine
// ---------------------------------------------------------------------------

/// AOT engine implementation (prototype: bytecode-first prelude path over
/// the QuickJS machinery).
#[derive(Debug)]
pub struct AotEngine {
    quickjs: QuickJsEngine,
    /// D3 / N1: when true, every AOT world is a context on ONE process-wide
    /// runtime — one atom table and one GC heap per process instead of per
    /// target. **On by default** (W136A N1: the shared tier is where the
    /// memory win is, 3.86x less heap for 10 worlds); worlds on it must be
    /// used from a single thread (or fully serialized), because a QuickJS
    /// runtime is not thread-safe.
    shared_world_runtime: bool,
}

impl Default for AotEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl AotEngine {
    /// Create a new AOT engine.
    ///
    /// KYVELIX-W136A N1: the D3 shared-world-runtime tier is the **default**
    /// — every AOT world lands on one process-wide runtime (one atom table,
    /// one GC heap). `KYVELIX_AOT_SHARED_RUNTIME=0` (read once per process)
    /// opts back out to per-target runtimes;
    /// [`AotEngine::with_shared_world_runtime`] sets it explicitly.
    ///
    /// KYVELIX-W172A: also loads the build-time baked artifact named by
    /// `KYVELIX_AOT_BAKED_BLOB` (once per process) into the tier-1 baked
    /// registry — see [`bake_blob`] for the build step that writes it and
    /// [`load_env_baked_blob`] for the fail-closed load. An absent, stale or
    /// corrupt artifact is a warning and a no-op: the engine boots exactly
    /// as it would without the variable.
    pub fn new() -> Self {
        // KYVELIX-W172A: the build-time artifact is found and verified by
        // the engine itself — a production boot has no caller holding the
        // blob bytes. Idempotent (once per process) and fail-closed.
        baked::load_env_baked_blob();
        Self {
            quickjs: QuickJsEngine,
            shared_world_runtime: shared_world_runtime_enabled(),
        }
    }

    /// Create an AOT engine with the D3 shared-world-runtime tier set
    /// explicitly (no env read) — the per-target escape hatch.
    pub fn with_shared_world_runtime(shared: bool) -> Self {
        Self {
            quickjs: QuickJsEngine,
            shared_world_runtime: shared,
        }
    }

    /// The process-wide prelude store (stats / measurement entry point).
    pub fn store() -> &'static AotPreludeStore {
        AotPreludeStore::shared()
    }

    /// Cumulative AOT prelude-path counters.
    pub fn stats() -> AotStats {
        AotPreludeStore::shared().stats()
    }

    /// Baked-tier footprint: (entries, serialized bytes) held process-wide.
    pub fn baked_footprint() -> (usize, usize) {
        AotPreludeStore::shared().baked_footprint()
    }

    /// Install a prelude compiled **ahead of time** — the true AOT tier —
    /// and bake it: the blob is registered process-wide, so every later
    /// world installs it from bytecode through
    /// [`AotEngine::install_prelude_chain`] without the caller
    /// re-supplying the bytes.
    ///
    /// `bytecode` is a blob this engine build produced earlier (build-time
    /// `qjsc-lite` output, a previous boot's cache, or a blob handed over by
    /// another process). No compile, no source hash, no cache lookup: the
    /// blob is deserialized and run.
    ///
    /// Fail-closed: a blob that cannot be installed is evicted from the
    /// baked registry (never retried) and the world is built by evaluating
    /// `source` — the same behaviour-neutrality guarantee as the store
    /// tier, reported as [`InstallMode::Fallback`].
    ///
    /// KYVELIX-W136A N4: a blob that installs cleanly is **published** to
    /// the on-disk cache, so a later boot (cold memory) loads it from disk
    /// instead of needing the artifact again. A blob that fails closed is
    /// never published.
    ///
    /// The engine-agnostic sibling is [`JsEngine::eval_bytecode`]; this
    /// inherent method adds the bake, the job drain and the AOT counters.
    pub fn install_baked(
        &self,
        ctx: &mut dyn JsContextHandle,
        source: &str,
        bytecode: &[u8],
        filename: &str,
    ) -> Result<InstallMode, String> {
        let blob = Arc::new(QuickJsPreludeBytecode::from_blob(
            bytecode.to_vec(),
            filename,
        ));
        let store = AotPreludeStore::shared();
        store.register_baked(source, Arc::clone(&blob));
        let mode = self.install_blob(store, ctx, source, &blob, Tier::Baked)?;
        if mode == InstallMode::Bytecode && store.disk.store(source, &blob) {
            store.bump(|s| s.disk_stores += 1);
        }
        Ok(mode)
    }

    /// Install a prelude into a world through the **full three-tier
    /// chain** — the one call a world-creation site makes:
    ///
    /// 1. baked blob (zero compile, zero hashing) — the steady state;
    /// 2. process-wide store (compile once, then one shared `Arc`) — which
    ///    first tries the on-disk cache, so a cold boot can skip the
    ///    compile entirely (KYVELIX-W136A N4);
    /// 3. direct eval (behaviour-neutral fallback).
    ///
    /// Fail-closed: a blob that cannot be installed is evicted (never
    /// retried), the world is built from source, and the next world takes
    /// the next tier down.
    ///
    /// KYVELIX-W180A: tiers 1 and 2 are resolved by ONE function
    /// (`AotPreludeStore::warm_tiered`), the same one the engine-agnostic
    /// seam uses — so the chain and `JsEngine::compile_prelude` can never
    /// disagree about which tier serves a world.
    pub fn install_prelude_chain(
        &self,
        ctx: &mut dyn JsContextHandle,
        source: &str,
        filename: &str,
    ) -> Result<InstallMode, String> {
        let store = AotPreludeStore::shared();
        // Tiers 1 + 2: baked → memory → disk → compile, one resolver.
        if let Some(w) = store.warm_tiered(ctx, source, filename) {
            return self.install_blob(store, ctx, source, &w.blob, w.tier);
        }
        // Tier 3: direct eval — the legacy path, always available.
        self.install_direct(ctx, source, filename)
    }

    /// Shared install core: bytecode-first, fail-closed on a blob that
    /// cannot be installed.
    ///
    /// `store` is the registry the blob came from — the one a failed
    /// install must evict from (KYVELIX-W180A: the tier alone is not
    /// enough, the entry lives in a specific store).
    fn install_blob(
        &self,
        store: &AotPreludeStore,
        ctx: &mut dyn JsContextHandle,
        source: &str,
        blob: &Arc<QuickJsPreludeBytecode>,
        tier: Tier,
    ) -> Result<InstallMode, String> {
        let t0 = Instant::now();
        // The seam helper owns the cache gate, the native-context recovery
        // and the source-eval fallback (behaviour-neutrality, one
        // implementation).
        let mode = crate::snapshot::install_for_handle(ctx, blob, source)?;
        match mode {
            SnapshotInstallMode::Bytecode => {
                store.bump(|s| match tier {
                    Tier::Baked => s.baked_installs += 1,
                    Tier::Store => s.bytecode_installs += 1,
                });
            }
            SnapshotInstallMode::Fallback => {
                // Fail closed: drop the dead blob so no later world retries
                // it. Only the registry's own blob is ever evicted — a
                // foreign, caller-held blob leaves the good entry alone.
                let evicted = match tier {
                    Tier::Baked => store.evict_baked(source),
                    Tier::Store => store.evict_store_if_same(source, blob),
                };
                store.bump(|s| {
                    s.fallback_installs += 1;
                    if evicted {
                        s.blob_evictions += 1;
                    }
                });
            }
            SnapshotInstallMode::Direct => store.bump(|s| s.direct_installs += 1),
        }
        store.bump(|s| s.install_us += t0.elapsed().as_micros());
        aot_debug(&format!(
            "install tier={} mode={:?} source_len={} bytecode_len={} us={}",
            tier_label(tier),
            mode,
            source.len(),
            blob.bytecode_len(),
            t0.elapsed().as_micros()
        ));
        Ok(convert_install_mode(mode))
    }

    /// Tier 3: evaluate the source directly (the legacy path).
    fn install_direct(
        &self,
        ctx: &mut dyn JsContextHandle,
        source: &str,
        filename: &str,
    ) -> Result<InstallMode, String> {
        let t0 = Instant::now();
        ctx.eval_and_run_jobs(source, filename)
            .map_err(|e| e.to_string())?;
        AotPreludeStore::shared().bump(|s| {
            s.direct_installs += 1;
            s.install_us += t0.elapsed().as_micros();
        });
        aot_debug(&format!(
            "install tier=direct mode=Direct source_len={} us={}",
            source.len(),
            t0.elapsed().as_micros()
        ));
        Ok(InstallMode::Direct)
    }

    /// The process-wide shared runtime (D3), created on first use.
    ///
    /// One runtime per process: one atom table, one GC heap. The first
    /// caller's [`RuntimeOptions`] win for the process — later callers get
    /// the same runtime (their options are ignored; a per-target runtime is
    /// the mode that honours per-call options).
    fn shared_runtime(&self, options: RuntimeOptions) -> Result<Arc<dyn JsRuntimeHandle>, JsError> {
        static SHARED: OnceLock<Arc<dyn JsRuntimeHandle>> = OnceLock::new();
        if let Some(rt) = SHARED.get() {
            return Ok(Arc::clone(rt));
        }
        let rt: Arc<dyn JsRuntimeHandle> = Arc::from(self.quickjs.new_runtime(options)?);
        // A racing constructor's runtime is dropped here (no world was
        // created on it yet); the first one wins for the process.
        let _ = SHARED.set(rt);
        Ok(Arc::clone(SHARED.get().expect("shared runtime just installed")))
    }
}

/// KYVELIX-W136A N1: resolve the D3 shared-world-runtime default.
///
/// The shared tier is the **default** when the AOT engine is the selected
/// engine (W118A D3 measured the win: one atom table and one GC heap per
/// process, 3.86x less heap for 10 worlds). `KYVELIX_AOT_SHARED_RUNTIME=0`
/// or an empty value is the escape hatch back to per-target runtimes; any
/// other value keeps the shared tier on.
///
/// Pure on purpose: the environment is read once per process (a
/// `OnceLock`), so both branches can only be unit-tested through this
/// function rather than by mutating the process environment.
fn resolve_shared_world_runtime(value: Option<&OsStr>) -> bool {
    match value {
        // Explicitly set: only "0"/empty opts out.
        Some(v) => v != "0" && !v.is_empty(),
        // Unset: the shared tier is the default (N1).
        None => true,
    }
}

/// `KYVELIX_AOT_SHARED_RUNTIME` overrides the shared-world-runtime default
/// (see [`resolve_shared_world_runtime`]). Read once per process.
fn shared_world_runtime_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        resolve_shared_world_runtime(std::env::var_os("KYVELIX_AOT_SHARED_RUNTIME").as_deref())
    })
}

impl JsEngine for AotEngine {
    fn name(&self) -> &'static str {
        "aot"
    }

    fn new_runtime(&self, options: RuntimeOptions) -> Result<Box<dyn JsRuntimeHandle>, JsError> {
        // D3: the shared tier puts every world on ONE process-wide runtime
        // (one atom table, one GC heap). Worlds on it must be used from a
        // single thread or fully serialized — see the module docs.
        if self.shared_world_runtime {
            let shared = self.shared_runtime(options)?;
            return Ok(Box::new(AotRuntime {
                inner: shared,
                shared: true,
            }));
        }
        let rt = Arc::from(self.quickjs.new_runtime(options)?);
        Ok(Box::new(AotRuntime {
            inner: rt,
            shared: false,
        }))
    }

    fn supports(&self, feature: EngineFeature) -> bool {
        // Honest prototype capabilities: this is the QuickJS machinery with
        // a bytecode-first prelude path — NOT yet the V8-frontend engine.
        match feature {
            // Same host-fn bridge the QuickJS backend uses (crates/jsrt/src/wasm.rs).
            EngineFeature::Wasm => cfg!(feature = "wasm-wasmtime"),
            // No Node API surface on the AOT backend.
            EngineFeature::NodeApi => false,
            // A real V8-frontend AOT owns the inspector; the prototype does not.
            EngineFeature::Inspector => false,
            EngineFeature::SharedArrayBuffer => false,
            EngineFeature::BigInt => true,
            EngineFeature::TopLevelAwait => true,
        }
    }

    fn create_event_loop(&self) -> Box<dyn JsEventLoop> {
        Box::new(QuickJsEventLoop::new())
    }

    fn create_web_api_registry(&self) -> Box<dyn WebApiRegistry> {
        Box::new(QuickJsWebApiRegistry)
    }

    fn compile_prelude(
        &self,
        ctx: &mut dyn JsContextHandle,
        source: &str,
        filename: &str,
    ) -> Option<Box<dyn PreludeBytecode>> {
        // KYVELIX-W88B: the AOT store — compile once per process, share one
        // Arc with every world. A warm lookup is a memcmp, not a source hash.
        // KYVELIX-W180A: `warm_tiered` so the tier travels with the handle —
        // a baked blob that fails to install is evicted from the baked
        // registry (fail closed), not from the store.
        AotPreludeStore::shared()
            .warm_tiered(ctx, source, filename)
            .map(|w| Box::new(AotPreludeBytecode::new(w.blob, w.tier)) as Box<dyn PreludeBytecode>)
    }

    fn install_prelude(
        &self,
        ctx: &mut dyn JsContextHandle,
        bytecode: &dyn PreludeBytecode,
        source: &str,
    ) -> Result<InstallMode, String> {
        let blob = bytecode
            .as_any()
            .downcast_ref::<AotPreludeBytecode>()
            .ok_or_else(|| "PreludeBytecode is not from the AOT backend".to_string())?;
        // Bytecode-first: the seam helper owns the cache gate, the
        // native-context recovery and the source-eval fallback. The handle
        // the caller holds IS the registry's `Arc` in the normal case
        // (`compile_prelude` handed it over from the process-wide store),
        // so a failed install evicts the dead entry from the tier that
        // produced it; a foreign blob never does.
        self.install_blob(
            AotPreludeStore::shared(),
            ctx,
            source,
            &blob.blob,
            blob.tier,
        )
    }

    fn prelude_cache_enabled(&self) -> bool {
        // KYVELIX-W62-SEAM: the same env escape hatch the QuickJS backend
        // reads, surfaced through the engine-agnostic seam.
        crate::snapshot::cache_enabled()
    }

    fn prelude_cache_stats(&self) -> Option<PreludeCacheStats> {
        // Report the store's shape through the engine-agnostic counters so
        // callers can log it without naming an engine type. KYVELIX-W136A
        // N4: `disk_hits` is the on-disk tier's contribution (blobs loaded
        // from a previous boot's publish instead of compiled).
        // KYVELIX-W180A: `baked_hits` is the tier-1 registry's contribution
        // (worlds served the build-time blob with zero compile) — the seam
        // field the browser logs as the AOT tier.
        let (entries, bytes) = AotPreludeStore::shared().footprint();
        let s = AotPreludeStore::shared().stats();
        Some(PreludeCacheStats {
            entries,
            bytes,
            memory_hits: s.store_hits,
            disk_hits: s.disk_hits,
            baked_hits: s.baked_hits,
            compiles: s.warms,
        })
    }
}

// ---------------------------------------------------------------------------
// Runtime / context wrappers (delegate to the QuickJS machinery)
// ---------------------------------------------------------------------------

/// AOT runtime wrapper. Thin today (the prototype reuses the QuickJS
/// runtime); the seam place where a real AOT runtime (own heap, own code
/// cache) lands without any caller change.
///
/// The inner handle is an `Arc` so the D3 shared tier can hand the SAME
/// process-wide runtime to every world (one atom table, one GC heap).
pub struct AotRuntime {
    inner: Arc<dyn JsRuntimeHandle>,
    /// True when this is the process-wide shared runtime (D3). Worlds on it
    /// share one atom table and one GC heap — and must be used from a
    /// single thread (or fully serialized).
    shared: bool,
}

impl JsRuntimeHandle for AotRuntime {
    fn new_context(&self) -> Result<Box<dyn JsContextHandle>, JsError> {
        let ctx = self.inner.new_context()?;
        AotPreludeStore::shared().bump(|s| {
            s.worlds_created += 1;
            if self.shared {
                s.shared_worlds += 1;
            }
        });
        Ok(Box::new(AotContext { inner: ctx }))
    }

    fn set_interrupt_handler(&self, handler: Box<dyn Fn() -> bool + Send + Sync>) {
        self.inner.set_interrupt_handler(handler);
    }

    fn heap_bytes(&self) -> Option<u64> {
        self.inner.heap_bytes()
    }
}

/// AOT context wrapper — delegates every operation to the QuickJS context.
pub struct AotContext {
    inner: Box<dyn JsContextHandle>,
}

impl JsContextHandle for AotContext {
    fn eval(&mut self, code: &str, filename: &str) -> Result<Box<dyn JsValueHandle>, JsError> {
        self.inner.eval(code, filename)
    }

    fn eval_and_run_jobs(&mut self, code: &str, filename: &str) -> Result<Box<dyn JsValueHandle>, JsError> {
        self.inner.eval_and_run_jobs(code, filename)
    }

    fn eval_with_timeout(
        &mut self,
        code: &str,
        filename: &str,
        timeout: std::time::Duration,
    ) -> Result<Box<dyn JsValueHandle>, JsError> {
        self.inner.eval_with_timeout(code, filename, timeout)
    }

    fn eval_bytecode(
        &mut self,
        bytecode: &[u8],
        filename: &str,
    ) -> Result<Box<dyn JsValueHandle>, JsError> {
        self.inner.eval_bytecode(bytecode, filename)
    }

    fn run_jobs(&mut self) -> Result<usize, JsError> {
        self.inner.run_jobs()
    }

    fn gc(&mut self) {
        self.inner.gc();
    }

    fn register_fn(
        &mut self,
        name: &str,
        length: i32,
        f: Box<dyn Fn(&mut dyn JsContextHandle, &[Box<dyn JsValueHandle>]) -> Result<serde_json::Value, String> + Send + Sync + 'static>,
    ) -> Result<(), String> {
        self.inner.register_fn(name, length, f)
    }

    fn register_fn_js(
        &mut self,
        name: &str,
        length: i32,
        f: Box<
            dyn Fn(&mut dyn JsContextHandle, &[Box<dyn JsValueHandle>]) -> Result<Box<dyn JsValueHandle>, String>
                + Send
                + Sync
                + 'static,
        >,
    ) -> Result<(), String> {
        self.inner.register_fn_js(name, length, f)
    }

    fn global(&self) -> Box<dyn JsValueHandle> {
        self.inner.global()
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Distinct sources per test: the store is process-wide and tests share
    // one process, so a shared source would make the "compiles exactly once"
    // assertions order-dependent.
    const PROBE: &str =
        "globalThis.__aot_probe = (function () { return 40 + 2; })(); globalThis.__aot_arr = [1, 2, 3];";
    const PROBE_2: &str = "globalThis.__aot_two = 'second';";
    const PROBE_3: &str = "globalThis.__aot_three = 3;";
    const PROBE_4: &str = "globalThis.__aot_four = 'four';";
    const PROBE_5: &str = "globalThis.__aot_five = 5;";
    const PROBE_6: &str = "globalThis.__aot_six = 'six';";
    const PROBE_7: &str = "globalThis.__aot_seven = 7;";
    const PROBE_8: &str = "globalThis.__aot_eight = 'eight';";
    const PROBE_9: &str = "globalThis.__aot_nine = 9;";
    const PROBE_10: &str = "globalThis.__aot_ten = 'ten';";
    const PROBE_11: &str = "globalThis.__aot_eleven = 11;";
    const PROBE_12: &str = "globalThis.__aot_twelve = 'twelve';";
    const PROBE_13: &str = "globalThis.__aot_thirteen = 13;";
    const PROBE_14: &str = "globalThis.__aot_fourteen = 14;";
    const PROBE_15: &str = "globalThis.__aot_fifteen = 'fifteen';";
    const PROBE_16: &str = "globalThis.__aot_sixteen = 16;";

    #[test]
    fn engine_name_and_honest_supports() {
        let engine = AotEngine::new();
        assert_eq!(engine.name(), "aot");
        // Prototype truth: QuickJS machinery, no inspector, no Node API.
        assert!(!engine.supports(EngineFeature::Inspector));
        assert!(!engine.supports(EngineFeature::NodeApi));
        assert!(!engine.supports(EngineFeature::SharedArrayBuffer));
        assert!(engine.supports(EngineFeature::BigInt));
        assert!(engine.supports(EngineFeature::TopLevelAwait));
        assert_eq!(engine.supports(EngineFeature::Wasm), cfg!(feature = "wasm-wasmtime"));
        // The prelude cache escape hatch is surfaced through the seam.
        assert!(engine.prelude_cache_enabled());
        assert!(engine.prelude_cache_stats().is_some());
    }

    #[test]
    fn store_compiles_once_and_shares_one_arc() {
        let engine = AotEngine::new();
        let rt = engine.new_runtime(RuntimeOptions::default()).unwrap();
        let mut ctx = rt.new_context().unwrap();

        let warms_before = AotEngine::stats().warms;
        let hits_before = AotEngine::stats().store_hits;
        let first = engine.compile_prelude(&mut ctx, PROBE_4, "probe.js").expect("compile");
        let second = engine.compile_prelude(&mut ctx, PROBE_4, "probe.js").expect("warm hit");
        assert_eq!(
            AotEngine::stats().warms,
            warms_before + 1,
            "prelude must compile exactly once"
        );
        assert_eq!(
            AotEngine::stats().store_hits,
            hits_before + 1,
            "second call must be a store hit"
        );
        // One shared blob: the wrapper carries the store's Arc.
        let a = first.as_any().downcast_ref::<AotPreludeBytecode>().unwrap();
        let b = second.as_any().downcast_ref::<AotPreludeBytecode>().unwrap();
        assert!(
            Arc::ptr_eq(&a.blob, &b.blob),
            "both callers must hold the SAME compiled blob"
        );
        assert!(AotEngine::store().lookup(PROBE_4).is_some());
        // A source no test compiles must never appear in the store.
        assert!(AotEngine::store()
            .lookup("globalThis.__aot_never_compiled = 1;")
            .is_none());
    }

    #[test]
    fn bytecode_install_matches_direct_eval() {
        let engine = AotEngine::new();
        let rt = engine.new_runtime(RuntimeOptions::default()).unwrap();
        let mut ctx = rt.new_context().unwrap();

        let mut reference = rt.new_context().unwrap();
        reference.eval_and_run_jobs(PROBE_2, "probe.js").unwrap();

        let bc = engine.compile_prelude(&mut ctx, PROBE_2, "probe.js").unwrap();
        let mode = engine.install_prelude(&mut ctx, bc.as_ref(), PROBE_2).unwrap();
        assert_eq!(mode, InstallMode::Bytecode);

        let got = ctx.eval("globalThis.__aot_two", "check.js").unwrap();
        let want = reference.eval("globalThis.__aot_two", "check.js").unwrap();
        assert_eq!(got.to_display_string(), want.to_display_string());
        assert_eq!(got.to_display_string(), "second");
    }

    #[test]
    fn baked_blob_installs_without_compiling() {
        // The true AOT tier: a blob produced earlier runs with zero compile
        // and zero store traffic.
        let engine = AotEngine::new();
        let rt = engine.new_runtime(RuntimeOptions::default()).unwrap();
        let mut producer = rt.new_context().unwrap();
        let mut ctx = rt.new_context().unwrap();

        let bc = engine
            .compile_prelude(&mut producer, PROBE_3, "probe.js")
            .expect("compile");
        let bytes = bc
            .as_any()
            .downcast_ref::<AotPreludeBytecode>()
            .unwrap()
            .blob
            .as_bytes()
            .to_vec();

        let warms_before = AotEngine::stats().warms;
        let baked_before = AotEngine::stats().baked_installs;
        let mode = engine
            .install_baked(&mut ctx, PROBE_3, &bytes, "probe.js")
            .expect("baked");
        assert_eq!(mode, InstallMode::Bytecode);
        assert_eq!(AotEngine::stats().warms, warms_before, "baked path must not compile");
        assert_eq!(AotEngine::stats().baked_installs, baked_before + 1);
        assert_eq!(
            ctx.eval("globalThis.__aot_three", "check.js")
                .unwrap()
                .to_json(),
            serde_json::json!(3)
        );
    }

    #[test]
    fn baked_blob_is_baked_once_and_reused_from_the_registry() {
        // Bake once per process: `install_baked` registers the blob, and
        // every later world installs it from bytecode through the chain —
        // no compile, no hashing, no caller-held bytes.
        let engine = AotEngine::new();
        let rt = engine.new_runtime(RuntimeOptions::default()).unwrap();
        let mut producer = rt.new_context().unwrap();
        let bc = engine
            .compile_prelude(&mut producer, PROBE_5, "probe.js")
            .expect("compile");
        let bytes = bc
            .as_any()
            .downcast_ref::<AotPreludeBytecode>()
            .unwrap()
            .as_bytes()
            .to_vec();

        let warms_before = AotEngine::stats().warms;
        // The registry is process-wide and tests share one process, so
        // assert the delta, not the absolute count.
        let baked_entries_before = AotEngine::baked_footprint().0;
        let mut ctx = rt.new_context().unwrap();
        let mode = engine
            .install_baked(&mut ctx, PROBE_5, &bytes, "probe.js")
            .expect("baked");
        assert_eq!(mode, InstallMode::Bytecode);
        assert!(AotEngine::store().baked_lookup(PROBE_5).is_some());
        assert_eq!(AotEngine::baked_footprint().0, baked_entries_before + 1);

        // A later world takes tier 1 straight from the registry.
        let baked_before = AotEngine::stats().baked_installs;
        let hits_before = AotEngine::stats().baked_hits;
        let mut ctx2 = rt.new_context().unwrap();
        let mode = engine
            .install_prelude_chain(&mut ctx2, PROBE_5, "probe.js")
            .expect("chain");
        assert_eq!(mode, InstallMode::Bytecode);
        assert_eq!(AotEngine::stats().baked_installs, baked_before + 1);
        assert_eq!(
            AotEngine::stats().baked_hits,
            hits_before + 1,
            "the chain must count the tier-1 serve exactly like the seam path"
        );
        assert_eq!(
            AotEngine::stats().warms,
            warms_before,
            "tier 1 must not compile"
        );
        assert_eq!(
            ctx2.eval("globalThis.__aot_five", "check.js")
                .unwrap()
                .to_json(),
            serde_json::json!(5)
        );
    }

    #[test]
    fn seam_stats_report_the_baked_tier_after_a_baked_serve() {
        // KYVELIX-W180A: the engine-agnostic counters must carry the tier-1
        // baked count, so a caller (cdp) can log the AOT tier as a number
        // without naming an engine type. The registry is process-wide and
        // tests share one process, so assert the delta.
        let engine = AotEngine::new();
        let rt = engine.new_runtime(RuntimeOptions::default()).unwrap();
        let mut producer = rt.new_context().unwrap();
        let bc = engine
            .compile_prelude(&mut producer, PROBE_16, "probe.js")
            .expect("compile");
        let bytes = bc
            .as_any()
            .downcast_ref::<AotPreludeBytecode>()
            .unwrap()
            .as_bytes()
            .to_vec();

        // Bake once: the blob is registered in the tier-1 registry.
        let mut ctx = rt.new_context().unwrap();
        engine
            .install_baked(&mut ctx, PROBE_16, &bytes, "probe.js")
            .expect("baked");

        let before = engine
            .prelude_cache_stats()
            .expect("aot stats")
            .baked_hits;
        // A later world is served by tier 1 through the seam path.
        let mut ctx2 = rt.new_context().unwrap();
        let mode = engine
            .install_prelude_chain(&mut ctx2, PROBE_16, "probe.js")
            .expect("chain");
        assert_eq!(mode, InstallMode::Bytecode);
        let after = engine.prelude_cache_stats().expect("aot stats");
        assert_eq!(
            after.baked_hits,
            before + 1,
            "a tier-1 serve must be visible through the seam counters"
        );
        assert_eq!(
            after.baked_hits,
            AotEngine::stats().baked_hits,
            "the seam counter must mirror the engine counter"
        );
        assert_eq!(
            ctx2.eval("globalThis.__aot_sixteen", "check.js")
                .unwrap()
                .to_json(),
            serde_json::json!(16)
        );
    }

    #[test]
    fn corrupt_baked_blob_fails_closed_then_takes_the_store_tier() {
        // Fail-closed chain: a corrupt baked blob is evicted (never
        // retried), this world is built from source, and the NEXT world
        // takes the store tier (compile once) instead of the dead blob.
        let engine = AotEngine::new();
        let rt = engine.new_runtime(RuntimeOptions::default()).unwrap();
        let mut ctx = rt.new_context().unwrap();

        let warms_before = AotEngine::stats().warms;
        let evictions_before = AotEngine::stats().blob_evictions;
        let mode = engine
            .install_baked(&mut ctx, PROBE_6, &[0xDE, 0xAD, 0xBE, 0xEF], "probe.js")
            .expect("fail-closed, not an error");
        assert_eq!(mode, InstallMode::Fallback);
        assert_eq!(
            ctx.eval("globalThis.__aot_six", "check.js")
                .unwrap()
                .to_json(),
            serde_json::json!("six"),
            "the world must be built from source"
        );
        assert!(
            AotEngine::store().baked_lookup(PROBE_6).is_none(),
            "the dead blob must be evicted"
        );
        assert_eq!(AotEngine::stats().blob_evictions, evictions_before + 1);

        // Next world: tier 1 is empty, so tier 2 compiles once and installs
        // bytecode.
        let mut ctx2 = rt.new_context().unwrap();
        let mode = engine
            .install_prelude_chain(&mut ctx2, PROBE_6, "probe.js")
            .expect("chain");
        assert_eq!(mode, InstallMode::Bytecode);
        assert_eq!(AotEngine::stats().warms, warms_before + 1);
        assert_eq!(
            ctx2.eval("globalThis.__aot_six", "check.js")
                .unwrap()
                .to_json(),
            serde_json::json!("six")
        );
    }

    #[test]
    fn corrupt_baked_blob_does_not_poison_the_store() {
        // The tiers are independent provenance: a dead baked blob must not
        // remove the store's good entry for the same source, and the next
        // world must be served bytecode from the store without re-compiling.
        let engine = AotEngine::new();
        let rt = engine.new_runtime(RuntimeOptions::default()).unwrap();
        let mut ctx = rt.new_context().unwrap();

        // Tier 2 first: a good, in-process compiled blob.
        let good = AotEngine::store()
            .warm(&mut ctx, PROBE_7, "probe.js")
            .expect("compile");
        let warms_before = AotEngine::stats().warms;

        // A corrupt baked blob for the SAME source fails closed and evicts
        // only itself.
        let mode = engine
            .install_baked(&mut ctx, PROBE_7, &[0xFF; 8], "probe.js")
            .expect("fail-closed");
        assert_eq!(mode, InstallMode::Fallback);
        let surviving = AotEngine::store()
            .lookup(PROBE_7)
            .expect("the store entry must survive");
        assert!(
            Arc::ptr_eq(&surviving, &good),
            "the store's blob must be untouched"
        );
        assert_eq!(
            AotEngine::stats().warms,
            warms_before,
            "a dead baked blob must not force a re-compile"
        );

        // The next world takes tier 2 (the surviving good blob).
        let mut ctx2 = rt.new_context().unwrap();
        let mode = engine
            .install_prelude_chain(&mut ctx2, PROBE_7, "probe.js")
            .expect("chain");
        assert_eq!(mode, InstallMode::Bytecode);
        assert_eq!(
            AotEngine::stats().warms,
            warms_before,
            "store hit, still no re-compile"
        );
        assert_eq!(
            ctx2.eval("globalThis.__aot_seven", "check.js")
                .unwrap()
                .to_json(),
            serde_json::json!(7)
        );
    }

    #[test]
    fn truncated_empty_and_wrong_version_blobs_fail_closed() {
        // Every shape of unusable blob — truncated, empty, garbage, wrong
        // version byte — fails closed to source eval, and the world (and
        // the context) stay fully usable afterwards. QuickJS bytecode is
        // not a safe input format; the chain is the guard.
        let engine = AotEngine::new();
        let rt = engine.new_runtime(RuntimeOptions::default()).unwrap();
        let mut producer = rt.new_context().unwrap();
        let bc = engine
            .compile_prelude(&mut producer, PROBE_8, "probe.js")
            .expect("compile");
        let good = bc
            .as_any()
            .downcast_ref::<AotPreludeBytecode>()
            .unwrap()
            .as_bytes()
            .to_vec();

        let mut wrong_version = good.clone();
        // Byte 0 is the low byte of the serialized `bc_version` header: the
        // reader rejects a version mismatch before touching the payload.
        wrong_version[0] ^= 0xFF;
        let cases: Vec<(&str, Vec<u8>)> = vec![
            ("truncated", good[..good.len() / 2].to_vec()),
            ("empty", Vec::new()),
            ("garbage", vec![0x00, 0x01, 0x02, 0x03]),
            ("wrong_version", wrong_version),
        ];
        for (label, bytes) in cases {
            let mut ctx = rt.new_context().unwrap();
            let mode = engine
                .install_baked(&mut ctx, PROBE_8, &bytes, "probe.js")
                .unwrap_or_else(|e| panic!("{label}: must fail closed, not error: {e}"));
            assert_eq!(mode, InstallMode::Fallback, "{label}");
            assert_eq!(
                ctx.eval("globalThis.__aot_eight", "check.js")
                    .unwrap()
                    .to_json(),
                serde_json::json!("eight"),
                "{label}: world must be built from source"
            );
            assert_eq!(
                ctx.eval("6*7", "check.js").unwrap().to_json(),
                serde_json::json!(42),
                "{label}: context must stay usable"
            );
            assert!(
                AotEngine::store().baked_lookup(PROBE_8).is_none(),
                "{label}: dead blob must be evicted"
            );
        }
    }

    #[test]
    fn chain_installs_from_store_bytecode() {
        // No baked entry: the chain takes tier 2 — compile once, then one
        // shared Arc installed as bytecode into every world.
        let engine = AotEngine::new();
        let rt = engine.new_runtime(RuntimeOptions::default()).unwrap();
        let warms_before = AotEngine::stats().warms;
        let hits_before = AotEngine::stats().store_hits;

        let mut a = rt.new_context().unwrap();
        let mode = engine
            .install_prelude_chain(&mut a, PROBE_9, "probe.js")
            .expect("chain");
        assert_eq!(mode, InstallMode::Bytecode);
        let mut b = rt.new_context().unwrap();
        let mode = engine
            .install_prelude_chain(&mut b, PROBE_9, "probe.js")
            .expect("chain");
        assert_eq!(mode, InstallMode::Bytecode);
        assert_eq!(
            AotEngine::stats().warms,
            warms_before + 1,
            "compiled exactly once"
        );
        assert_eq!(
            AotEngine::stats().store_hits,
            hits_before + 1,
            "the second world is a store hit"
        );
        assert_eq!(
            a.eval("globalThis.__aot_nine", "check.js")
                .unwrap()
                .to_json(),
            serde_json::json!(9)
        );
        assert_eq!(
            b.eval("globalThis.__aot_nine", "check.js")
                .unwrap()
                .to_json(),
            serde_json::json!(9)
        );
    }

    #[test]
    fn shared_world_runtime_reuses_one_runtime() {
        // D3: the opt-in shared tier puts every world on ONE process-wide
        // runtime — one atom table, one GC heap. Worlds stay isolated
        // contexts (separate globals), and the prelude chain works on it.
        let engine = AotEngine::with_shared_world_runtime(true);
        let a = engine.new_runtime(RuntimeOptions::default()).expect("rt a");
        let b = engine.new_runtime(RuntimeOptions::default()).expect("rt b");

        let before = AotEngine::stats().worlds_created;
        let shared_before = AotEngine::stats().shared_worlds;
        let mut wa = a.new_context().expect("world a");
        let mut wb = b.new_context().expect("world b");
        assert_eq!(AotEngine::stats().worlds_created, before + 2);
        assert_eq!(
            AotEngine::stats().shared_worlds,
            shared_before + 2,
            "both worlds must be counted on the shared runtime"
        );

        // Both handles front the SAME runtime: a world created through `a`
        // is visible in `b`'s allocator accounting (one atom table, one
        // heap). Separate runtimes would report different numbers.
        wa.eval("globalThis.__shared_probe = 'a'", "probe.js").unwrap();
        assert_eq!(
            a.heap_bytes(),
            b.heap_bytes(),
            "both handles must front ONE shared runtime"
        );

        // Worlds remain isolated contexts: separate globals, separate state.
        assert_eq!(
            wb.eval("typeof globalThis.__shared_probe", "check.js")
                .unwrap()
                .to_json(),
            serde_json::json!("undefined")
        );
        let mode = engine
            .install_prelude_chain(&mut wb, PROBE, "probe.js")
            .expect("chain on the shared runtime");
        assert_eq!(mode, InstallMode::Bytecode);
        assert_eq!(
            wb.eval("String(globalThis.__aot_probe)", "check.js")
                .unwrap()
                .to_display_string(),
            "42"
        );
    }

    #[test]
    fn corrupt_blob_falls_back_to_source_eval() {
        // Behaviour-neutrality: a blob that cannot be installed must degrade
        // to evaluating the original source — the world is unchanged.
        let engine = AotEngine::new();
        let rt = engine.new_runtime(RuntimeOptions::default()).unwrap();
        let mut ctx = rt.new_context().unwrap();

        let good = AotPreludeStore::shared()
            .warm(&mut ctx, PROBE, "probe.js")
            .expect("compile");
        // A well-formed wrapper around garbage bytes: `JS_ReadObject` fails
        // closed (QuickJS bytecode is not a safe input format), the engine
        // evaluates the original source instead.
        let corrupted = QuickJsPreludeBytecode::from_bytes(
            good.key(),
            vec![0xFF; 64],
            good.filename().to_string(),
        );
        let wrapper = AotPreludeBytecode::from_arc(Arc::new(corrupted));
        let mode = engine.install_prelude(&mut ctx, &wrapper, PROBE).unwrap();
        assert_eq!(mode, InstallMode::Fallback);
        assert_eq!(
            ctx.eval("String(globalThis.__aot_probe)", "check.js")
                .unwrap()
                .to_display_string(),
            "42"
        );
    }

    #[test]
    fn worlds_created_is_counted() {
        let engine = AotEngine::new();
        let rt = engine.new_runtime(RuntimeOptions::default()).unwrap();
        let before = AotEngine::stats().worlds_created;
        let _a = rt.new_context().unwrap();
        let _b = rt.new_context().unwrap();
        assert_eq!(AotEngine::stats().worlds_created, before + 2);
    }

    #[test]
    fn bytecode_install_function_tostring_fidelity() {
        // Fingerprint-relevant fidelity probe (anti-bot probes read
        // `Function.prototype.toString`).
        //
        // KYVELIX-W275A: the production prelude path now compiles with
        // `JS_WRITE_OBJ_STRIP_SOURCE` (see `snapshot::DEFAULT_WRITE_FLAGS`),
        // so a prelude function installed from bytecode reports Chrome's
        // built-in form instead of leaking its JS source — 3.58 MiB/world of
        // duplicated source text removed, and a 740 KB `toString` source leak
        // closed. That is what `engine.compile_prelude` (default flags) must
        // produce, and it is asserted first.
        //
        // The invariant this test originally pinned — "plain-flag bytecode
        // install round-trips the source verbatim" — still holds and is
        // asserted second, so neither behaviour can drift silently. A real
        // V8-frontend AOT must preserve both (design doc §Risks).
        let engine = AotEngine::new();
        let rt = engine.new_runtime(RuntimeOptions::default()).unwrap();
        let mut reference = rt.new_context().unwrap();
        let mut stripped = rt.new_context().unwrap();

        let src = "globalThis.__aot_fn = function kyvelixFn(a) { return a * 2; };";
        reference.eval_and_run_jobs(src, "probe.js").unwrap();
        let want = reference
            .eval("globalThis.__aot_fn.toString()", "check.js")
            .unwrap()
            .to_display_string();

        // Default (production) flags: source stripped → Chrome's native form.
        // The W82C shim's `toString` override rebuilds QuickJS's multi-line
        // native suffix into V8's one-line form, so this is the exact text a
        // detector sees.
        let bc = engine.compile_prelude(&mut stripped, src, "probe.js").unwrap();
        engine.install_prelude(&mut stripped, bc.as_ref(), src).unwrap();
        let got = stripped
            .eval("globalThis.__aot_fn.toString()", "check.js")
            .unwrap()
            .to_display_string();
        assert_eq!(
            got, "function kyvelixFn() { [native code] }",
            "default prelude flags must present engine JS as native code (W275A)"
        );

        // Explicit plain flags: the source round-trips verbatim. Driven
        // straight through the snapshot layer (the AOT engine's
        // `install_prelude` downcasts to its own wrapper, which only the
        // default-flags path produces).
        let plain_rt = crate::runtime::Runtime::new().unwrap();
        let mut plain_ctx = plain_rt.new_context().unwrap();
        let bc = crate::snapshot::PreludeBytecode::compile_with_flags(
            &mut plain_ctx,
            src,
            "probe.js",
            crate::ffi::JS_WRITE_OBJ_BYTECODE,
        )
        .expect("compile with plain flags");
        bc.install(&mut plain_ctx).expect("install plain blob");
        let got = plain_ctx
            .eval_value("globalThis.__aot_fn.toString()", "check.js")
            .unwrap()
            .to_display_string();
        assert_eq!(
            got, want,
            "plain-flag bytecode install must not change toString()"
        );
    }

    // -- KYVELIX-W136A N1: the shared world runtime is the default --------

    #[test]
    fn shared_world_runtime_resolver_defaults_on_with_an_explicit_opt_out() {
        // Pure logic: the env is read once per process, so both branches
        // are only unit-testable through the resolver (no env mutation).
        assert!(
            resolve_shared_world_runtime(None),
            "unset means the shared tier is the default (N1)"
        );
        assert!(resolve_shared_world_runtime(Some(OsStr::new("1"))));
        assert!(resolve_shared_world_runtime(Some(OsStr::new("true"))));
        assert!(
            !resolve_shared_world_runtime(Some(OsStr::new("0"))),
            "KYVELIX_AOT_SHARED_RUNTIME=0 is the escape hatch"
        );
        assert!(!resolve_shared_world_runtime(Some(OsStr::new(""))));
    }

    #[test]
    fn shared_world_runtime_is_the_default_and_the_escape_hatch_works() {
        // N1: `AotEngine::new()` takes the shared path unless the env
        // escape hatch opts out. The env is read once per process, so the
        // expectation is computed through the same pure resolver.
        let default_on = resolve_shared_world_runtime(
            std::env::var_os("KYVELIX_AOT_SHARED_RUNTIME").as_deref(),
        );

        let engine = AotEngine::new();
        let a = engine.new_runtime(RuntimeOptions::default()).expect("rt a");
        let b = engine.new_runtime(RuntimeOptions::default()).expect("rt b");
        let shared_before = AotEngine::stats().shared_worlds;
        let mut wa = a.new_context().expect("world a");
        let mut wb = b.new_context().expect("world b");
        assert_eq!(
            AotEngine::stats().shared_worlds - shared_before,
            if default_on { 2 } else { 0 },
            "the default engine must take the shared path when the escape hatch is not set"
        );
        if default_on {
            // Both handles front ONE runtime: a world created through `a`
            // is visible in `b`'s allocator accounting (one atom table,
            // one GC heap). Separate runtimes would report different
            // numbers.
            wa.eval("globalThis.__shared_default = 'a'", "probe.js")
                .unwrap();
            assert_eq!(
                a.heap_bytes(),
                b.heap_bytes(),
                "both handles must front ONE shared runtime"
            );
            // Worlds remain isolated contexts: separate globals.
            assert_eq!(
                wb.eval("typeof globalThis.__shared_default", "check.js")
                    .unwrap()
                    .to_json(),
                serde_json::json!("undefined")
            );
        }

        // The per-target escape hatch, set explicitly (no env read): an
        // engine built with it never shares, whatever the process default.
        let engine = AotEngine::with_shared_world_runtime(false);
        let c = engine.new_runtime(RuntimeOptions::default()).expect("rt c");
        let d = engine.new_runtime(RuntimeOptions::default()).expect("rt d");
        let shared_before = AotEngine::stats().shared_worlds;
        let _wc = c.new_context().expect("world c");
        let _wd = d.new_context().expect("world d");
        assert_eq!(
            AotEngine::stats().shared_worlds,
            shared_before,
            "the escape hatch must keep one runtime per target"
        );
    }

    // -- KYVELIX-W136A N4: the on-disk blob cache --------------------------

    /// A pinned, empty cache directory (never inside the repo).
    fn disk_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("kyvelix-aot-store-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    /// A per-target (non-shared) engine, so the disk tests do not depend on
    /// the process-wide shared runtime's state.
    fn per_target_engine() -> AotEngine {
        AotEngine::with_shared_world_runtime(false)
    }

    #[test]
    fn disk_cache_serves_a_cold_boot_without_compiling() {
        // N4: a blob published by one boot is loaded by the next (cold
        // memory) — verified from disk, promoted into the store, installed
        // as bytecode. No compile on the second boot.
        let dir = disk_dir("cold");
        let engine = per_target_engine();
        let source = "globalThis.__aot_disk_cold = 'cold';";

        // Boot 1: cold memory, cold disk — compiles once and publishes.
        let store1 = AotPreludeStore::with_disk_dir(Some(dir.clone()));
        let rt = engine.new_runtime(RuntimeOptions::default()).unwrap();
        let mut ctx = rt.new_context().unwrap();
        let blob = store1.warm(&mut ctx, source, "probe.js").expect("compile");
        let published_bytes = blob.as_bytes().to_vec();
        let published_len = blob.bytecode_len();
        let stats1 = store1.stats();
        assert_eq!(stats1.warms, 1);
        assert_eq!(stats1.disk_hits, 0);
        assert_eq!(stats1.disk_stores, 1, "the fresh blob must be published");
        let path = store1.disk().path_for(source).expect("path");
        assert!(path.exists(), "the blob must be on disk");

        // Boot 2: cold memory (a fresh store), warm disk — loads the blob.
        let store2 = AotPreludeStore::with_disk_dir(Some(dir.clone()));
        let rt = engine.new_runtime(RuntimeOptions::default()).unwrap();
        let mut ctx = rt.new_context().unwrap();
        let loaded = store2
            .warm(&mut ctx, source, "probe.js")
            .expect("disk load");
        let stats2 = store2.stats();
        assert_eq!(stats2.warms, 0, "a disk hit must not compile");
        assert_eq!(stats2.disk_hits, 1);
        assert_eq!(loaded.bytecode_len(), published_len);
        assert_eq!(loaded.as_bytes(), published_bytes.as_slice());
        assert!(
            store2.lookup(source).is_some(),
            "a disk hit must be promoted into the memory map"
        );

        // The loaded blob installs as bytecode and behaves like the source.
        let mode = engine
            .install_prelude(&mut ctx, &AotPreludeBytecode::from_arc(Arc::clone(&loaded)), source)
            .expect("install");
        assert_eq!(mode, InstallMode::Bytecode);
        assert_eq!(
            ctx.eval("globalThis.__aot_disk_cold", "check.js")
                .unwrap()
                .to_json(),
            serde_json::json!("cold")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupt_disk_entry_is_evicted_and_the_source_recompiles() {
        // Fail-closed on disk too: a tampered file is evicted (never
        // re-read), the boot recompiles from source — behaviour-neutral —
        // and the cache self-heals by republishing the good blob.
        let dir = disk_dir("corrupt");
        let engine = per_target_engine();
        let source = "globalThis.__aot_disk_corrupt = 7;";

        // Boot 1 publishes a good blob.
        let store1 = AotPreludeStore::with_disk_dir(Some(dir.clone()));
        let rt = engine.new_runtime(RuntimeOptions::default()).unwrap();
        let mut ctx = rt.new_context().unwrap();
        store1.warm(&mut ctx, source, "probe.js").expect("compile");
        let path = store1.disk().path_for(source).expect("path");

        // Tamper with the published blob (flip a payload byte).
        let mut raw = std::fs::read(&path).unwrap();
        let last = raw.len() - 1;
        raw[last] ^= 0xFF;
        std::fs::write(&path, &raw).unwrap();

        // Boot 2: the corrupt file is evicted, the source recompiles.
        let store2 = AotPreludeStore::with_disk_dir(Some(dir.clone()));
        let rt = engine.new_runtime(RuntimeOptions::default()).unwrap();
        let mut ctx = rt.new_context().unwrap();
        let blob = store2
            .warm(&mut ctx, source, "probe.js")
            .expect("recompile");
        let stats2 = store2.stats();
        assert_eq!(stats2.disk_evictions, 1, "the bad file must be evicted");
        assert_eq!(stats2.disk_hits, 0);
        assert_eq!(stats2.warms, 1, "the corrupt entry must force a recompile");
        assert_eq!(stats2.disk_stores, 1, "the cache must self-heal");
        assert!(path.exists(), "the recompiled blob must be republished");
        assert!(blob.bytecode_len() > 0);
        // The recompiled blob installs as bytecode and runs.
        let mode = engine
            .install_prelude(&mut ctx, &AotPreludeBytecode::from_arc(Arc::clone(&blob)), source)
            .expect("install");
        assert_eq!(mode, InstallMode::Bytecode);
        assert_eq!(
            ctx.eval("globalThis.__aot_disk_corrupt", "check.js")
                .unwrap()
                .to_json(),
            serde_json::json!(7)
        );

        // Boot 3: the republished blob is a hit again.
        let store3 = AotPreludeStore::with_disk_dir(Some(dir.clone()));
        let rt = engine.new_runtime(RuntimeOptions::default()).unwrap();
        let mut ctx = rt.new_context().unwrap();
        let loaded = store3
            .warm(&mut ctx, source, "probe.js")
            .expect("disk load");
        assert_eq!(store3.stats().warms, 0);
        assert_eq!(store3.stats().disk_hits, 1);
        let mode = engine
            .install_prelude(&mut ctx, &AotPreludeBytecode::from_arc(Arc::clone(&loaded)), source)
            .expect("install");
        assert_eq!(mode, InstallMode::Bytecode);
        assert_eq!(
            ctx.eval("globalThis.__aot_disk_corrupt", "check.js")
                .unwrap()
                .to_json(),
            serde_json::json!(7)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn disk_tier_disabled_is_memory_only() {
        // `with_disk_dir(None)` keeps the W118A shape: nothing is
        // published, nothing is loaded, every cold boot compiles.
        let engine = per_target_engine();
        let source = "globalThis.__aot_disk_off = 1;";

        let store = AotPreludeStore::with_disk_dir(None);
        assert!(store.disk().dir().is_none(), "the disk tier must be off");
        let rt = engine.new_runtime(RuntimeOptions::default()).unwrap();
        let mut ctx = rt.new_context().unwrap();
        store.warm(&mut ctx, source, "probe.js").expect("compile");
        let stats = store.stats();
        assert_eq!(stats.warms, 1);
        assert_eq!(stats.disk_stores, 0, "nothing may be published");
        assert_eq!(stats.disk_hits, 0);
        assert!(store.disk().path_for(source).is_none());

        // A second, independent store (a cold boot) compiles again: with
        // the disk tier off there is nothing to load.
        let store2 = AotPreludeStore::with_disk_dir(None);
        let rt = engine.new_runtime(RuntimeOptions::default()).unwrap();
        let mut ctx = rt.new_context().unwrap();
        store2.warm(&mut ctx, source, "probe.js").expect("compile");
        assert_eq!(store2.stats().warms, 1);
        assert_eq!(store2.stats().disk_hits, 0);
    }

    #[test]
    fn baked_blob_is_published_to_disk_after_a_clean_install() {
        // N4: a baked blob that installs cleanly is published, so a later
        // boot loads it from disk through the store tier instead of
        // needing the artifact again. A blob that fails closed is never
        // published. The engine publishes through the process-wide store,
        // whose disk tier is active (hermetic) in test builds.
        let engine = per_target_engine();
        // Two distinct sources: the compile publishes its own source, so
        // the baked source must be one nothing has published yet.
        let producer_src = "globalThis.__aot_disk_baked_producer = 1;";
        let source = "globalThis.__aot_disk_baked = 'baked';";
        let disk = AotPreludeStore::shared().disk();
        let published = disk
            .path_for(source)
            .expect("the disk tier must be active in test builds");
        let _ = std::fs::remove_file(&published);

        // Produce a good blob in-process.
        let rt = engine.new_runtime(RuntimeOptions::default()).unwrap();
        let mut producer = rt.new_context().unwrap();
        let bc = engine
            .compile_prelude(&mut producer, producer_src, "probe.js")
            .expect("compile");
        let bytes = bc
            .as_any()
            .downcast_ref::<AotPreludeBytecode>()
            .unwrap()
            .blob
            .as_bytes()
            .to_vec();

        assert!(!published.exists());
        let mut ctx = rt.new_context().unwrap();
        let mode = engine
            .install_baked(&mut ctx, source, &bytes, "probe.js")
            .expect("baked");
        assert_eq!(mode, InstallMode::Bytecode);
        assert!(
            published.exists(),
            "a clean baked install must publish the blob"
        );
        assert_eq!(
            ctx.eval("globalThis.__aot_disk_baked_producer", "check.js")
                .unwrap()
                .to_json(),
            serde_json::json!(1),
            "the published blob must be the one that ran"
        );

        // A corrupt baked blob fails closed and is NOT published.
        let bad_source = "globalThis.__aot_disk_baked_bad = 0;";
        let bad_path = disk.path_for(bad_source).expect("path");
        let _ = std::fs::remove_file(&bad_path);
        let mut ctx2 = rt.new_context().unwrap();
        let mode = engine
            .install_baked(&mut ctx2, bad_source, &[0xDE, 0xAD, 0xBE, 0xEF], "probe.js")
            .expect("fail-closed");
        assert_eq!(mode, InstallMode::Fallback);
        assert!(!bad_path.exists(), "a dead blob must never be published");
        let _ = std::fs::remove_file(&published);
    }

    // -- KYVELIX-W180A: the seam path consults tier 1 first ----------------

    /// A hermetic, memory-only store (no disk tier, no shared state) so the
    /// tier assertions are exact rather than process-wide deltas.
    fn hermetic_store() -> AotPreludeStore {
        AotPreludeStore::with_disk_dir(None)
    }

    #[test]
    fn warm_consults_the_baked_registry_first() {
        // The gap W179A flagged: production worlds are created through the
        // engine-agnostic seam (`JsEngine::compile_prelude` →
        // `AotPreludeStore::warm`), and `warm` used to try memory → disk →
        // compile without ever consulting the registry — so a boot with a
        // valid artifact still paid the compile.
        let engine = AotEngine::new();
        let rt = engine.new_runtime(RuntimeOptions::default()).unwrap();
        let mut producer = rt.new_context().unwrap();

        // Produce a good blob in-process (through the shared store).
        let bc = engine
            .compile_prelude(&mut producer, PROBE_10, "probe.js")
            .expect("compile");
        let bytes = bc
            .as_any()
            .downcast_ref::<AotPreludeBytecode>()
            .unwrap()
            .as_bytes()
            .to_vec();

        // A fresh store with that blob registered as the tier-1 artifact.
        let store = hermetic_store();
        store.register_baked(
            PROBE_10,
            Arc::new(QuickJsPreludeBytecode::from_blob(bytes, "probe.js")),
        );

        let mut ctx = rt.new_context().unwrap();
        let before = store.stats();
        let warmed = store
            .warm_tiered(&mut ctx, PROBE_10, "probe.js")
            .expect("warm");
        assert_eq!(
            warmed.tier,
            Tier::Baked,
            "the baked registry must be consulted FIRST"
        );
        let after = store.stats();
        assert_eq!(after.baked_hits, before.baked_hits + 1, "tier 1 must be counted");
        assert_eq!(after.warms, before.warms, "tier 1 must not compile");
        assert_eq!(
            after.store_hits, before.store_hits,
            "tier 1 must not fall through to memory"
        );
        assert_eq!(
            after.disk_hits, before.disk_hits,
            "tier 1 must not fall through to disk"
        );
        // The provenance travels with the handle.
        let handle = AotPreludeBytecode::new(warmed.blob, warmed.tier);
        assert!(handle.is_baked());
        assert_eq!(handle.bytecode_len(), bc.bytecode_len());
    }

    #[test]
    fn a_different_source_never_sees_the_baked_artifact() {
        // Identity: the registry is keyed by the exact source, so a world
        // asking for a different prelude falls through to the store tier
        // (behaviour-neutrality — the artifact is never a silent re-identity).
        let engine = AotEngine::new();
        let rt = engine.new_runtime(RuntimeOptions::default()).unwrap();
        let mut producer = rt.new_context().unwrap();

        let bc = engine
            .compile_prelude(&mut producer, PROBE_11, "probe.js")
            .expect("compile");
        let bytes = bc
            .as_any()
            .downcast_ref::<AotPreludeBytecode>()
            .unwrap()
            .as_bytes()
            .to_vec();

        let store = hermetic_store();
        store.register_baked(
            PROBE_11,
            Arc::new(QuickJsPreludeBytecode::from_blob(bytes, "probe.js")),
        );

        let mut ctx = rt.new_context().unwrap();
        let warmed = store
            .warm_tiered(&mut ctx, PROBE_12, "probe.js")
            .expect("warm");
        assert_eq!(
            warmed.tier,
            Tier::Store,
            "a foreign source must not be served by the artifact"
        );
        assert_eq!(store.stats().baked_hits, 0);
        assert_eq!(store.stats().warms, 1, "the foreign source compiles normally");
        assert!(store.baked_lookup(PROBE_12).is_none());
    }

    #[test]
    fn compile_prelude_is_served_by_the_baked_registry() {
        // The end-to-end W179A gap, through the real seam entry point:
        // `JsEngine::compile_prelude` must hand back a baked-tier handle
        // when an artifact is registered, with no compile.
        let engine = AotEngine::new();
        let rt = engine.new_runtime(RuntimeOptions::default()).unwrap();
        let mut producer = rt.new_context().unwrap();

        let bc = engine
            .compile_prelude(&mut producer, PROBE_13, "probe.js")
            .expect("compile");
        let bytes = bc
            .as_any()
            .downcast_ref::<AotPreludeBytecode>()
            .unwrap()
            .as_bytes()
            .to_vec();
        AotEngine::store().register_baked(
            PROBE_13,
            Arc::new(QuickJsPreludeBytecode::from_blob(bytes, "probe.js")),
        );

        let warms_before = AotEngine::stats().warms;
        let baked_before = AotEngine::stats().baked_hits;
        let mut ctx = rt.new_context().unwrap();
        let served = engine
            .compile_prelude(&mut ctx, PROBE_13, "probe.js")
            .expect("compile");
        let handle = served.as_any().downcast_ref::<AotPreludeBytecode>().unwrap();
        assert!(handle.is_baked(), "the seam path must be served by tier 1");
        assert_eq!(AotEngine::stats().baked_hits, baked_before + 1);
        assert_eq!(
            AotEngine::stats().warms,
            warms_before,
            "a boot with a valid artifact must not compile"
        );

        // And the install is attributed to the baked tier (not the store).
        let installs_before = AotEngine::stats().baked_installs;
        let mode = engine
            .install_prelude(&mut ctx, &*served, PROBE_13)
            .expect("install");
        assert_eq!(mode, InstallMode::Bytecode);
        assert_eq!(
            AotEngine::stats().baked_installs,
            installs_before + 1,
            "a baked-served blob must be attributed to the baked tier"
        );
        assert_eq!(
            ctx.eval("globalThis.__aot_thirteen", "check.js")
                .unwrap()
                .to_json(),
            serde_json::json!(13)
        );
    }

    #[test]
    fn baked_blob_served_by_warm_is_evicted_when_it_fails_to_install() {
        // Fail-closed, W118A semantics, now reachable from the seam path:
        // a baked blob that cannot be installed is evicted from the baked
        // registry (never retried) and the next warm takes the store tier.
        let engine = AotEngine::new();
        let rt = engine.new_runtime(RuntimeOptions::default()).unwrap();
        let mut ctx = rt.new_context().unwrap();

        let store = hermetic_store();
        store.register_baked(
            PROBE_14,
            Arc::new(QuickJsPreludeBytecode::from_blob(
                vec![0xFF; 64],
                "probe.js",
            )),
        );

        let evictions_before = store.stats().blob_evictions;
        let warmed = store
            .warm_tiered(&mut ctx, PROBE_14, "probe.js")
            .expect("warm");
        assert_eq!(warmed.tier, Tier::Baked, "the lookup cannot know it is dead");
        let mode = engine
            .install_blob(&store, &mut ctx, PROBE_14, &warmed.blob, warmed.tier)
            .expect("fail-closed, not an error");
        assert_eq!(mode, InstallMode::Fallback);
        assert_eq!(
            store.baked_footprint().0,
            0,
            "the dead baked entry must be evicted, never retried"
        );
        assert_eq!(store.stats().blob_evictions, evictions_before + 1);
        // Behaviour-neutral: the world was still built from source.
        assert_eq!(
            ctx.eval("globalThis.__aot_fourteen", "check.js")
                .unwrap()
                .to_json(),
            serde_json::json!(14)
        );

        // The next warm takes the store tier and compiles — no dead retry.
        let next = store
            .warm_tiered(&mut ctx, PROBE_14, "probe.js")
            .expect("warm");
        assert_eq!(next.tier, Tier::Store);
        assert_eq!(store.stats().warms, 1);
        assert_eq!(store.stats().baked_hits, 1, "only the first warm saw tier 1");
    }

    #[test]
    fn warm_without_a_baked_entry_is_unchanged() {
        // No artifact registered: the chain is exactly what it was before
        // W180A (memory → disk → compile), and the baked counters stay 0.
        let engine = AotEngine::new();
        let rt = engine.new_runtime(RuntimeOptions::default()).unwrap();
        let mut ctx = rt.new_context().unwrap();

        let store = hermetic_store();
        let first = store
            .warm_tiered(&mut ctx, PROBE_15, "probe.js")
            .expect("warm");
        assert_eq!(first.tier, Tier::Store);
        let second = store
            .warm_tiered(&mut ctx, PROBE_15, "probe.js")
            .expect("warm");
        assert_eq!(second.tier, Tier::Store);
        assert!(Arc::ptr_eq(&first.blob, &second.blob));
        let stats = store.stats();
        assert_eq!(stats.baked_hits, 0);
        assert_eq!(stats.warms, 1, "compile once");
        assert_eq!(stats.store_hits, 1, "then one memory hit");
    }
}