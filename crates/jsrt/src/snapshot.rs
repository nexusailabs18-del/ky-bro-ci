//! KYVELIX-REALMS-PHASE4 — frozen-prelude bytecode cache.
//!
//! SCRAPE-1 §16.1: "Fingerprint baked into frozen QuickJS snapshot
//! (replaces eval-at-load prelude; ~1ms world creation; zero unpatched
//! window)". This module is the pragmatic first step of that roadmap item:
//! the shim preludes (~20K lines of JS) are **compiled once** per process
//! and their bytecode is reused for every world (main context + every
//! per-frame realm), instead of being re-parsed, re-compiled and
//! re-evaluated per context.
//!
//! ## Why bytecode, not a full-context snapshot
//!
//! A full snapshot would serialize the whole global object after the
//! prelude runs. That is **not** expressible with `JS_WriteObject`: the
//! shim's surface is built on top of `__kyvelix_*` HOST functions (Rust
//! closures registered per context), and a serialized object graph cannot
//! carry a native C-function pointer. Restructuring the prelude so every
//! host reference is resolved lazily after deserialization would mean
//! rewriting the shim's install order for a marginal gain over bytecode
//! caching — the parse/compile pass is the dominant cost, and bytecode
//! caching removes exactly that. See `readme.md` §16.1 and the Phase-4
//! assessment in the repo docs.
//!
//! ### Measured cost split (the assessment)
//!
//! `cargo bench -p jsrt --bench prelude_bytecode` on a 1.4 MB prelude of
//! the dom prelude's shape:
//!
//! | stage                       | cost      | share |
//! | --------------------------- | --------- | ----- |
//! | parse + compile (`JS_Eval`) | ~456 ms   | 93 %  |
//! | deserialize (`JS_ReadObject`) | ~10 ms  | 2 %   |
//! | execute (`JS_EvalFunction`) | ~26 ms   | 5 %   |
//!
//! So bytecode caching removes the 93 % and leaves the 7 %. A full-context
//! snapshot would additionally remove the 5 % execute pass (a memcpy +
//! relocation instead of re-instantiating ~24K functions/classes), but it
//! cannot carry the host functions — and the shim's `__kyvelix_*` surface
//! is exactly what makes it a browser rather than a JS shell. Bytecode
//! caching is therefore the Phase-4 deliverable; the full snapshot is
//! deferred until the prelude is restructured so host references resolve
//! lazily (a separate, larger change — see readme.md §16.1).
//!
//! ## Behaviour neutrality
//!
//! `JS_Eval(COMPILE_ONLY)` produces the *same* `JSFunctionBytecode` that a
//! direct `JS_Eval` would execute; `JS_ReadObject` + `JS_EvalFunction`
//! runs that identical bytecode with `this = globalThis`. Host functions
//! are referenced **by name** from the prelude, so they resolve against
//! the live global object at call time — nothing about them is captured in
//! the serialized blob. Every install therefore falls back to a plain
//! `eval` of the original source on any failure, so a stale or corrupt
//! cache can never change what a world sees.
//!
//! Proven empirically: a world built by the bytecode path and a world
//! built by direct eval expose a byte-identical global surface (487
//! property names + the full `typeof` map) and identical results for 36
//! behavioural probes, including cross-realm identity
//! (`contentWindow.parent !== contentWindow`), `document.characterSet`,
//! `getBoundingClientRect`, the navigator/screen surface and the shape of
//! a thrown `TypeError`'s stack.
//!
//! KYVELIX-W275A narrows that claim in exactly one place. The production
//! compile flags now include `JS_WRITE_OBJ_STRIP_SOURCE`
//! ([`DEFAULT_WRITE_FLAGS`]), so a *prelude* function installed from
//! bytecode reports `function name() { [native code] }` instead of its
//! verbatim JS source. Everything the paragraph above measured — property
//! names, the `typeof` map, all 36 behavioural probes, stack shapes — is
//! unchanged, because none of them read a prelude function's source text.
//! The one surface that does, `Function.prototype.toString`, moves *onto*
//! Chrome's built-in form (see [`DEFAULT_WRITE_FLAGS`] for the measurement
//! and the 740 KB source leak this closes).
//!
//! ## The on-disk tier (KYVELIX-W167A)
//!
//! The memory map dies with the process, so every boot re-paid the 93 %
//! compile pass. W167A adds the second tier: the shared content-addressed
//! [`PreludeDiskCache`](crate::prelude_disk) — the `KYAOT` format the AOT
//! backend's N4 cache pioneered, now also serving the default QuickJS path
//! (and the Node backend, which runs on the same machinery) through the
//! `prelude` file-name namespace. A multi-target boot therefore skips
//! re-compiling the console / dom / fingerprint preludes after the first
//! boot. Directory policy, the `KYVELIX_PRELUDE_DISK_CACHE=0` gate and the
//! fail-closed verification live in that module; the install path here
//! still falls back to evaluating the original source, so the disk tier
//! can only ever make a boot faster — never different, never fatal.

use std::collections::{HashMap, VecDeque};
use std::ffi::CString;
use std::path::PathBuf;
use std::slice;
use std::sync::{Arc, Mutex, OnceLock};

use crate::backends::quickjs::QuickJsValueHandle;
use crate::context::Context;
use crate::engine::JsContextHandle;
use crate::ffi;
use crate::prelude_disk::{PreludeDiskCache, PRELUDE_PREFIX};
use crate::runtime::Runtime;

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// Failure modes of prelude compilation / installation. Every variant is
/// recoverable: callers fall back to evaluating the original source.
#[derive(Debug, thiserror::Error)]
pub enum PreludeError {
    #[error("prelude source is empty")]
    EmptySource,
    #[error("prelude compile failed: {0}")]
    Compile(String),
    #[error("bytecode serialization failed (JS_WriteObject returned null)")]
    SerializeFailed,
    #[error("bytecode deserialization failed: {0}")]
    Deserialize(String),
    #[error("compiled object is not a bytecode function (tag {tag})")]
    NotAFunction { tag: i32 },
    #[error("prelude execution failed: {0}")]
    Eval(String),
    /// KYVELIX-W140A: the runtime was entered from a second thread while
    /// another thread was inside it (concurrent use of a non-thread-safe
    /// runtime) — see `crate::runtime::affinity_action`.
    #[error("{0}")]
    ThreadAffinity(String),
    #[error("backend does not expose a native QuickJS context through the seam")]
    NoNativeContext,
}

// ---------------------------------------------------------------------------
// Serialization flags
// ---------------------------------------------------------------------------

/// KYVELIX-W275A: `JS_WriteObject` flags for the production prelude compile
/// path — `JS_WRITE_OBJ_BYTECODE | JS_WRITE_OBJ_STRIP_SOURCE`.
///
/// **Why STRIP_SOURCE.** `JS_ReadObject` re-materializes every function's
/// source text as a *fresh* malloc'd buffer per install
/// (`b->source = js_mallocz(ctx, b->source_len + 1)`, quickjs.c:36782), and
/// `JS_ComputeMemoryUsage` charges it to `js_func_size`
/// (`js_func_size += b->source_len + 1`, quickjs.c:6174). The dom prelude is
/// 3.81 MB across 3865 functions, so **every world paid for its own private
/// copy of the same source text** — measured 3.58 MiB per world, i.e. 358 MB
/// across a 100-tab soak, for bytes that are byte-identical in all of them.
///
/// Measured on the real dom prelude (one world, debug build, unlimited
/// memory limit, `set_prop_source_loc(true)`); reproduce with
/// `crates/jsrt/examples/w275a_real_prelude.rs`, A/B via
/// `KYVELIX_PRELUDE_STRIP_SOURCE=0`:
///
/// | | plain `BYTECODE` | `BYTECODE|STRIP_SOURCE` |
/// | --- | --- | --- |
/// | install heap cost | +9471.0 KiB | **+5805.9 KiB** |
/// | `js_func_size` | +4454.1 KiB | +854.0 KiB |
/// | `js_func_code_size` | +514.3 KiB | +514.3 KiB |
/// | `js_func_pc2line_size` | +107.8 KiB | +107.8 KiB |
/// | serialized blob | 9525 KiB | 1865 KiB |
///
/// **What it costs in fidelity, and why that is a win, not a loss.**
/// `Function.prototype.toString` on a stripped function falls through to
/// quickjs.c:39389 and returns `function <name>() {\n    [native code]\n}`
/// — Chrome's form for a built-in. Today the opposite happens: an audit
/// walking every reachable function in an installed-prelude world found
/// **1042 functions leaking ~740 KB of readable engine JS source** through
/// `toString`, which is precisely the "loud tell" class that
/// `tests/w105a_leakers.rs` closed for the engine shims. With STRIP_SOURCE
/// that drops to 12 (and those 12 are runtime-compiled harness stubs, not
/// prelude bytecode). So the default moves the engine surface *toward*
/// Chrome parity while removing 3.58 MiB/world.
///
/// **What is explicitly NOT affected:**
/// * **Page/user scripts** — compiled at runtime from source, never through
///   this cache, so their `toString` and `Error.stack` are untouched.
/// * **`Error.stack` for prelude frames** — the backtrace reads
///   `b->filename` and the pc2line table (`js_func_pc2line_size` is
///   retained: +106.2 KiB in both columns above), not `b->source`. The only
///   `b->source` readers left in quickjs.c are `#ifdef ENABLE_DUMPS` dump
///   helpers (quickjs.c:30453, 30574).
/// * **Bytecode and line tables** — `js_func_code_size` (+507.4 KiB) and
///   `js_func_pc2line_size` (+106.2 KiB) are identical in both columns.
///
/// `KYVELIX_PRELUDE_STRIP_SOURCE=0` restores the plain flags (A/B and
/// debugging); `PreludeBytecode::compile_with_flags` remains available for
/// callers that want explicit control.
pub const DEFAULT_WRITE_FLAGS: i32 = ffi::JS_WRITE_OBJ_BYTECODE | ffi::JS_WRITE_OBJ_STRIP_SOURCE;

/// The flags the production prelude path actually compiles with:
/// [`DEFAULT_WRITE_FLAGS`], minus `JS_WRITE_OBJ_STRIP_SOURCE` when
/// `KYVELIX_PRELUDE_STRIP_SOURCE=0` is set.
///
/// A function rather than a `const` because the override is read from the
/// environment once per process. Every identity derivation
/// ([`PreludeKey::of`]) and every production compile goes through this, so
/// flipping the switch also flips the cache key and the two flavors can
/// never shadow one another.
pub fn effective_write_flags() -> i32 {
    if strip_source_default() {
        DEFAULT_WRITE_FLAGS
    } else {
        ffi::JS_WRITE_OBJ_BYTECODE
    }
}

/// Whether the production prelude path strips source text.
///
/// Read once per process: `KYVELIX_PRELUDE_STRIP_SOURCE=0` opts out. The
/// default is on — see [`DEFAULT_WRITE_FLAGS`] for the measurement and the
/// fidelity analysis.
pub fn strip_source_default() -> bool {
    static STRIP: OnceLock<bool> = OnceLock::new();
    *STRIP.get_or_init(|| match std::env::var_os("KYVELIX_PRELUDE_STRIP_SOURCE") {
        Some(v) => v != "0" && !v.is_empty(),
        None => true,
    })
}

// ---------------------------------------------------------------------------
// Cache key
// ---------------------------------------------------------------------------

/// Identity of a compiled prelude: a 128-bit hash of (engine version,
/// serialization flags, source length, source bytes). Deterministic across
/// processes so the on-disk cache is stable.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct PreludeKey {
    hash: [u8; 16],
    source_len: u64,
}

impl PreludeKey {
    /// Derive the key for `source` under the current engine version and the
    /// production serialization flags ([`DEFAULT_WRITE_FLAGS`]).
    pub fn of(source: &str) -> Self {
        Self::of_with_flags(source, effective_write_flags())
    }

    /// Derive the key for `source` compiled with explicit `JS_WriteObject`
    /// `write_flags`.
    ///
    /// KYVELIX-W275A: the flags are part of the identity. Two blobs of the
    /// same source compiled with different flags are *different artifacts*
    /// (different bytes, different per-world cost, different
    /// `Function.prototype.toString` output), so keying only on the source
    /// would let a stale plain-flags entry shadow a strip-source one — or
    /// vice versa — in the memory map and on disk. Including them makes the
    /// flags change self-invalidating: an entry written by an older build
    /// simply misses and is recompiled.
    pub fn of_with_flags(source: &str, write_flags: i32) -> Self {
        let mut hasher = KeyHasher::new();
        hasher.write(Runtime::engine_version().as_bytes());
        hasher.write(&[0]);
        // KYVELIX-W385A: the source rewrite (lazy tables / compat trim) is
        // part of the artifact identity. A blob produced with a different
        // rewrite must never be served from the memory or disk cache.
        // KYVELIX-W412A: V2 + fp lazy-prop trim byte (a cached fp blob from
        // the pre-W412A rewrite must not shadow the trimmed source).
        // KYVELIX-W420A: V3 — extraction fp trim now emits the incremental
        // __kyShapeFixLite rewrite; cached V2 extraction blobs (which skipped
        // surface shaping) must not shadow it.
        // KYVELIX-W432A: V4 — the fp-prelude lazy-property failure branch is
        // now fixed in EVERY mode (full_compat included), so cached V3
        // full_compat fp blobs (with the navigator re-wrap crash) must not
        // shadow the fixed source.
        hasher.write(b"W385A-PRELUDE-SPLIT-V4");
        hasher.write(&[crate::prelude_split::split_flags()]);
        hasher.write(&[crate::prelude_split::fp_lazy_trim_flag()]);
        hasher.write(&write_flags.to_le_bytes());
        hasher.write(&(source.len() as u64).to_le_bytes());
        hasher.write(source.as_bytes());
        let hash = hasher.finish128();
        Self {
            hash,
            source_len: source.len() as u64,
        }
    }

    /// Get the hash bytes.
    pub fn hash(&self) -> [u8; 16] {
        self.hash
    }

    /// Get the source length.
    pub fn source_len(&self) -> u64 {
        self.source_len
    }

    /// Lower-case hex of the 128-bit hash (used for cache file names).
    pub fn hex(&self) -> String {
        let mut out = String::with_capacity(32);
        for b in self.hash {
            out.push(char::from_digit((b >> 4) as u32, 16).unwrap_or('0'));
            out.push(char::from_digit((b & 0x0f) as u32, 16).unwrap_or('0'));
        }
        out
    }

    /// Construct a key from raw hash and source length (for cross-backend
    /// cache interop, e.g. JSC using the shared disk format).
    pub fn from_parts(hash: [u8; 16], source_len: u64) -> Self {
        Self { hash, source_len }
    }
}

// ---------------------------------------------------------------------------
// KYVELIX-W625A: per-source key memo (QuickJS mirror of JSC's SOURCE_MEMO)
// ---------------------------------------------------------------------------
//
// A page mints one realm per `<iframe>`; every realm's console + fp prelude
// install re-enters `compile_cached` by *source* (the dom prelude already
// carries its blob, but console/fp do not), and each entry derives
// `PreludeKey::of` — a SipHash pass over the whole source (~1.6 ms on the
// 4.1 MB dom prelude). Re-hashing the same stable `&str` N times per page is
// pure waste. Memoize the key on (pointer, length, sampled head/mid/tail
// bytes) so a recycled allocation with different content misses while
// identical content hits. This mirrors `backends/jsc::resolve_prelude_source`
// (W454A) for the QuickJS path.

#[derive(Clone, Copy)]
struct SourceKeyMemo {
    ptr: usize,
    len: usize,
    sample: u64,
    key: PreludeKey,
}

static SOURCE_KEY_MEMO: Mutex<Vec<SourceKeyMemo>> = Mutex::new(Vec::new());

fn source_key_sample(source: &str) -> u64 {
    let b = source.as_bytes();
    let n = b.len();
    let mut h: u64 = 0xcbf2_9ce4_8422_2325 ^ (n as u64);
    let mut take = |slice: &[u8]| {
        for &x in slice {
            h ^= x as u64;
            h = h.wrapping_mul(0x100000001b3);
        }
    };
    take(&b[..n.min(64)]);
    if n > 128 {
        let mid = n / 2;
        take(&b[mid - 32..mid + 32]);
    }
    take(&b[n.saturating_sub(64)..]);
    h
}

/// [`PreludeKey::of`] with a cheap (pointer, length, sample) memo. Correctness:
/// the memo only short-circuits when the pointer, length *and* a 128-byte
/// content sample match, so a reused allocation with different bytes still
/// re-hashes. Keys are process-stable (`effective_write_flags` is read once).
fn memoized_prelude_key(source: &str) -> PreludeKey {
    let ptr = source.as_ptr() as usize;
    let len = source.len();
    let sample = source_key_sample(source);
    if let Ok(guard) = SOURCE_KEY_MEMO.lock() {
        if let Some(e) = guard.iter().find(|e| e.ptr == ptr && e.len == len && e.sample == sample) {
            return e.key;
        }
    }
    let key = PreludeKey::of(source);
    if let Ok(mut guard) = SOURCE_KEY_MEMO.lock() {
        if guard.len() >= 32 {
            guard.remove(0);
        }
        guard.push(SourceKeyMemo { ptr, len, sample, key });
    }
    key
}

/// Small deterministic 128-bit hash (two FNV-1a lanes with different
/// bases). No new dependency; stable across processes and platforms, which
/// the on-disk cache requires.
struct KeyHasher {
    a: u64,
    b: u64,
}

impl KeyHasher {
    const BASE_A: u64 = 0xcbf2_9ce4_8422_2325;
    const BASE_B: u64 = 0x9e37_79b9_7f4a_7c15;
    const PRIME: u64 = 0x0000_0100_0000_01b3;

    fn new() -> Self {
        Self {
            a: Self::BASE_A,
            b: Self::BASE_B,
        }
    }

    fn write(&mut self, bytes: &[u8]) {
        // 8 bytes at a time: the dom prelude is 1.36 MB, and a byte-at-a-time
        // FNV pass over it costs ~1.4 ms per cache lookup.
        // (`slice::as_chunks` would be the idiomatic form but is still
        // unstable on this toolchain.)
        #[allow(clippy::chunks_exact_to_as_chunks)]
        let mut chunks = bytes.chunks_exact(8);
        for chunk in &mut chunks {
            let word = u64::from_le_bytes(chunk.try_into().expect("exact 8 bytes"));
            self.mix(word);
        }
        let mut tail = 0u64;
        for (i, &byte) in chunks.remainder().iter().enumerate() {
            tail |= u64::from(byte) << (8 * i);
        }
        if !chunks.remainder().is_empty() {
            self.mix(tail);
        }
        // Lane separation so the two accumulators cannot collapse onto the
        // same sequence for structured input.
        self.a = self.a.rotate_left(23) ^ self.b;
        self.b = self.b.rotate_left(29) ^ self.a;
    }

    fn mix(&mut self, word: u64) {
        self.a = (self.a ^ word).wrapping_mul(Self::PRIME);
        self.b = (self.b ^ word.rotate_left(31)).wrapping_mul(Self::PRIME);
    }

    fn finish128(self) -> [u8; 16] {
        let mut out = [0u8; 16];
        out[..8].copy_from_slice(&self.a.to_le_bytes());
        out[8..].copy_from_slice(&self.b.to_le_bytes());
        out
    }
}

// ---------------------------------------------------------------------------
// Compiled prelude
// ---------------------------------------------------------------------------

/// Compile one global script to serialized QuickJS bytecode.
fn compile_one(
    ctx: &mut Context,
    source: &str,
    filename: &str,
    write_flags: i32,
) -> Result<Vec<u8>, PreludeError> {
    let mut c_code = Vec::with_capacity(source.len() + 1);
    c_code.extend_from_slice(source.as_bytes());
    c_code.push(0);
    let c_file = CString::new(filename).unwrap_or_else(|_| CString::new("prelude.js").unwrap());

    // SAFETY: `c_code` is NUL-terminated and `c_file` outlives the call.
    let fun = unsafe {
        ffi::JS_Eval(
            ctx.raw(),
            c_code.as_ptr().cast(),
            source.len(),
            c_file.as_ptr(),
            ffi::JS_EVAL_TYPE_GLOBAL | ffi::JS_EVAL_FLAG_COMPILE_ONLY,
        )
    };
    if ffi::js_value_get_tag(fun) == ffi::JS_TAG_EXCEPTION as i32 {
        return Err(PreludeError::Compile(ctx.take_exception().to_string()));
    }
    let tag = ffi::js_value_get_tag(fun);
    if tag != ffi::JS_TAG_FUNCTION_BYTECODE as i32 {
        unsafe { ffi::JS_FreeValue(ctx.raw(), fun) };
        return Err(PreludeError::NotAFunction { tag });
    }

    let mut size: usize = 0;
    // SAFETY: `fun` is a live bytecode function owned by this context.
    let buf = unsafe { ffi::JS_WriteObject(ctx.raw(), &mut size, fun, write_flags) };
    unsafe { ffi::JS_FreeValue(ctx.raw(), fun) };
    if buf.is_null() || size == 0 {
        return Err(PreludeError::SerializeFailed);
    }
    // SAFETY: `JS_WriteObject` returned `size` bytes allocated through the
    // runtime allocator; copy them out before freeing.
    let bytes = unsafe { slice::from_raw_parts(buf, size) }.to_vec();
    // SAFETY: `buf` came from `JS_WriteObject` and is freed exactly once
    // here, through the matching runtime allocator entry point.
    unsafe { ffi::js_free(ctx.raw(), buf.cast()) };
    Ok(bytes)
}

/// One prelude compiled to QuickJS bytecode, ready to be installed into any
/// context of the same runtime family.
#[derive(Debug)]
pub struct PreludeBytecode {
    key: PreludeKey,
    bytes: Vec<u8>,
    filename: String,
    /// KYVELIX-W385A: encoding/IDNA/entity tables lifted out of the main
    /// blob (source text; compiled through the process-wide cache on the
    /// first access to any lifted table). Empty/None for ordinary sources.
    lazy_chunk: OnceLock<Option<Arc<str>>>,
}

impl PreludeBytecode {
    /// Compile `source` (a global script) and serialize its bytecode.
    ///
    /// `ctx` is used only as the compiler; the resulting blob is not tied
    /// to it and can be installed into any other context.
    pub fn compile(ctx: &mut Context, source: &str, filename: &str) -> Result<Self, PreludeError> {
        Self::compile_with_flags(ctx, source, filename, effective_write_flags())
    }

    /// Compile with explicit `JS_WriteObject` flags.
    ///
    /// KYVELIX-W118A: the D4 compact-bytecode investigation entry point.
    /// KYVELIX-W275A: `JS_WRITE_OBJ_STRIP_SOURCE` is now the *production*
    /// default (see [`DEFAULT_WRITE_FLAGS`]) because the per-world source
    /// text it removes was 3.64 MiB/world of duplicated bytes and a 740 KB
    /// `Function.prototype.toString` source leak. `JS_WRITE_OBJ_STRIP_DEBUG`
    /// is still opt-in only: it drops the pc2line table that `Error.stack`
    /// reads, which is a real fidelity loss for 106 KiB.
    ///
    /// The derived [`PreludeKey`] includes `write_flags`, so a blob compiled
    /// here never collides with one compiled under different flags.
    pub fn compile_with_flags(
        ctx: &mut Context,
        source: &str,
        filename: &str,
        write_flags: i32,
    ) -> Result<Self, PreludeError> {
        // KYVELIX-W140A: compiling allocates on the runtime (parser, atom
        // table, bytecode buffer) — enter the thread-affinity guard.
        let _affinity = ctx.enter_affinity().map_err(|v| PreludeError::ThreadAffinity(v.message))?;
        if source.is_empty() {
            return Err(PreludeError::EmptySource);
        }
        // KYVELIX-W385A: lift the encoding/IDNA/entity tables out of the
        // main script and trim the compatibility tail. Fail closed: any
        // shape mismatch compiles the original source unchanged.
        let split = crate::prelude_split::split_with_strip(
            source,
            write_flags & ffi::JS_WRITE_OBJ_STRIP_SOURCE != 0,
        );
        let (compile_src, chunk): (&str, Option<Arc<str>>) = match &split {
            Some(s) => (
                s.source.as_str(),
                if s.lazy_tables.is_empty() {
                    None
                } else {
                    Some(Arc::from(s.lazy_tables.as_str()))
                },
            ),
            None => (source, None),
        };
        let bytes = match compile_one(ctx, compile_src, filename, write_flags) {
            Ok(bytes) => bytes,
            Err(error) => {
                if split.is_some() {
                    tracing::debug!(error = %error, "transformed prelude compile failed; compiling original source");
                    compile_one(ctx, source, filename, write_flags)?
                } else {
                    return Err(error);
                }
            }
        };
        let lazy_chunk = OnceLock::new();
        let _ = lazy_chunk.set(chunk);
        Ok(Self {
            // KYVELIX-W275A: the flags are part of the identity — see
            // `PreludeKey::of_with_flags`.
            key: PreludeKey::of_with_flags(source, write_flags),
            bytes,
            filename: filename.to_string(),
            lazy_chunk,
        })
    }

    /// Rebuild a compiled prelude from a serialized blob (on-disk cache).
    pub fn from_bytes(key: PreludeKey, bytes: Vec<u8>, filename: impl Into<String>) -> Self {
        Self {
            key,
            bytes,
            filename: filename.into(),
            lazy_chunk: OnceLock::new(),
        }
    }

    /// KYVELIX-W385A: attach the lazy table chunk from the original source
    /// when a blob came from the on-disk cache (the chunk is not serialized
    /// into the main blob). Idempotent and cheap once populated.
    pub(crate) fn ensure_lazy_chunk(&self, source: &str) {
        if self.lazy_chunk.get().is_some() {
            return;
        }
        let chunk = crate::prelude_split::split_with_strip(source, true).and_then(|s| {
            if s.lazy_tables.is_empty() {
                None
            } else {
                Some(Arc::from(s.lazy_tables.as_str()))
            }
        });
        let _ = self.lazy_chunk.set(chunk);
    }

    /// Register the `__kyvelix_load_lazy_tables` host fn before the main
    /// transformed script runs (the prelude's own `__kySweep` then moves it
    /// into the internal registry). No-op for untransformed blobs.
    fn prepare_lazy_host(&self, ctx: *mut ffi::JSContext) -> Result<(), PreludeError> {
        let Some(chunk) = self.lazy_chunk.get().and_then(|c| c.clone()) else {
            return Ok(());
        };
        let mut facade = unsafe { Context::borrow_raw(ctx) };
        let host_source = chunk;
        let result = facade.register_fn(
            crate::prelude_split::LAZY_TABLE_HOST,
            0,
            move |c, _args: &[crate::value::JsValue]| -> Result<serde_json::Value, String> {
                let compiled = PreludeCache::shared()
                    .get_or_compile(c, &host_source, "<kyvelix-lazy-tables>")
                    .map_err(|e| format!("lazy table chunk compile failed: {e}"))?;
                // SAFETY: `c` is the live context behind this host call.
                unsafe { compiled.install_raw(c.raw()) }
                    .map_err(|e| format!("lazy table chunk install failed: {e}"))?;
                Ok(serde_json::Value::Null)
            },
        );
        std::mem::forget(facade);
        result.map_err(PreludeError::Eval)
    }

    /// Rebuild a compiled prelude from a serialized blob with **no source
    /// identity** — the ahead-of-time (baked) tier's constructor.
    ///
    /// KYVELIX-W118A: baked blobs arrive as raw bytes (build-time
    /// `qjsc-lite` output, a previous boot's cache, another process) and
    /// the install path never reads the key, so a zero key keeps the tier
    /// hash-free — the caller carries the identity (the source string).
    /// Never publish such a blob to the on-disk cache: that path keys
    /// entries by the source hash.
    pub fn from_blob(bytes: Vec<u8>, filename: impl Into<String>) -> Self {
        Self {
            key: PreludeKey {
                hash: [0; 16],
                source_len: 0,
            },
            bytes,
            filename: filename.into(),
            lazy_chunk: OnceLock::new(),
        }
    }

    /// Cache key (hash of the source it was compiled from).
    pub fn key(&self) -> PreludeKey {
        self.key
    }

    /// Serialized bytecode length in bytes.
    pub fn bytecode_len(&self) -> usize {
        self.bytes.len()
    }

    /// The serialized blob itself.
    ///
    /// KYVELIX-W88B: exposed so a backend can hand a compiled prelude to the
    /// ahead-of-time tier (`eval_bytecode` / baked-blob install) without
    /// re-compiling, and so tests can exercise the corrupt-blob fallback.
    /// QuickJS bytecode is NOT a safe input format — only feed blobs
    /// produced by this engine build.
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Filename baked into the bytecode (surfaces in stack traces).
    pub fn filename(&self) -> &str {
        &self.filename
    }

    /// Install the prelude into `ctx` by deserializing + running its
    /// bytecode. Equivalent to evaluating the original source.
    pub fn install(&self, ctx: &mut Context) -> Result<(), PreludeError> {
        // KYVELIX-W140A: installing runs bytecode on the runtime — enter the
        // thread-affinity guard (the raw-pointer form `install_raw` is
        // `unsafe` internal API whose callers already hold affinity).
        let _affinity = ctx.enter_affinity().map_err(|v| PreludeError::ThreadAffinity(v.message))?;
        // SAFETY: `ctx` owns the live native context.
        unsafe { self.install_raw(ctx.raw()) }
    }

    /// Deserialize the bytecode object and immediately free it, returning
    /// the elapsed microseconds. Measurement-only: isolates `JS_ReadObject`
    /// from `JS_EvalFunction` so the Phase-4 assessment can say whether the
    /// remaining per-world cost is deserialization or prelude execution.
    pub fn deserialize_only(&self, ctx: &mut Context) -> Result<u128, PreludeError> {
        // KYVELIX-W140A: `JS_ReadObject` allocates on the runtime — guarded.
        let _affinity = ctx.enter_affinity().map_err(|v| PreludeError::ThreadAffinity(v.message))?;
        let t0 = std::time::Instant::now();
        // SAFETY: `ctx` owns the live native context.
        let obj = unsafe {
            ffi::JS_ReadObject(ctx.raw(), self.bytes.as_ptr(), self.bytes.len(), ffi::JS_READ_OBJ_BYTECODE)
        };
        let elapsed = t0.elapsed().as_micros();
        if ffi::js_value_get_tag(obj) == ffi::JS_TAG_EXCEPTION as i32 {
            return Err(PreludeError::Deserialize(ctx.take_exception().to_string()));
        }
        let tag = ffi::js_value_get_tag(obj);
        if tag != ffi::JS_TAG_FUNCTION_BYTECODE as i32 {
            unsafe { ffi::JS_FreeValue(ctx.raw(), obj) };
            return Err(PreludeError::NotAFunction { tag });
        }
        unsafe { ffi::JS_FreeValue(ctx.raw(), obj) };
        Ok(elapsed)
    }

    /// Install and report the `(deserialize, execute)` split in
    /// microseconds — the Phase-4 measurement primitive: it separates
    /// `JS_ReadObject` (rebuilding the bytecode object) from
    /// `JS_EvalFunction` (running it), which is what tells us whether the
    /// remaining cost is deserialization or prelude instantiation.
    pub fn install_timed(&self, ctx: &mut Context) -> Result<(u128, u128), PreludeError> {
        // KYVELIX-W140A: deserialize + execute on the runtime — guarded.
        let _affinity = ctx.enter_affinity().map_err(|v| PreludeError::ThreadAffinity(v.message))?;
        // KYVELIX-W385A: register the lazy-table host fn before executing
        // the main transformed script (outside the measured deserialize/
        // execute window, as in the real install path).
        self.prepare_lazy_host(ctx.raw())?;
        let t0 = std::time::Instant::now();
        // SAFETY: `ctx` owns the live native context.
        let obj = unsafe {
            ffi::JS_ReadObject(ctx.raw(), self.bytes.as_ptr(), self.bytes.len(), ffi::JS_READ_OBJ_BYTECODE)
        };
        let read_us = t0.elapsed().as_micros();
        if ffi::js_value_get_tag(obj) == ffi::JS_TAG_EXCEPTION as i32 {
            return Err(PreludeError::Deserialize(ctx.take_exception().to_string()));
        }
        let tag = ffi::js_value_get_tag(obj);
        if tag != ffi::JS_TAG_FUNCTION_BYTECODE as i32 {
            unsafe { ffi::JS_FreeValue(ctx.raw(), obj) };
            return Err(PreludeError::NotAFunction { tag });
        }
        let t1 = std::time::Instant::now();
        // SAFETY: `obj` is a bytecode function owned by this context;
        // `JS_EvalFunction` consumes it.
        let ret = unsafe { ffi::JS_EvalFunction(ctx.raw(), obj) };
        let exec_us = t1.elapsed().as_micros();
        if ffi::js_value_get_tag(ret) == ffi::JS_TAG_EXCEPTION as i32 {
            return Err(PreludeError::Eval(ctx.take_exception().to_string()));
        }
        unsafe { ffi::JS_FreeValue(ctx.raw(), ret) };
        Ok((read_us, exec_us))
    }

    /// Raw-pointer form of [`Self::install`], for callers that only hold a
    /// `*mut JSContext` recovered through the engine-agnostic seam.
    ///
    /// # Safety
    /// `ctx` must be a live `JSContext` of a runtime compatible with the
    /// engine version this blob was compiled under.
    pub unsafe fn install_raw(&self, ctx: *mut ffi::JSContext) -> Result<(), PreludeError> {
        crate::profile::inc(&crate::profile::PRELUDE_CALLS);
        let t = crate::profile::start();
        let r = self.install_raw_inner(ctx);
        crate::profile::add(&crate::profile::PRELUDE_NS, t);
        r
    }

    unsafe fn install_raw_inner(&self, ctx: *mut ffi::JSContext) -> Result<(), PreludeError> {
        // KYVELIX-W385A: the transformed main script calls the lazy-table
        // host fn on first table access; register it before any bytecode
        // runs (the prelude's `__kySweep` moves it into the internal
        // registry as it does every `__ky*` host function).
        self.prepare_lazy_host(ctx)?;
        // KYVELIX-W72A: raise the GC threshold for the install (mid-install
        // collections are pure overhead on a growing live set — see
        // `gc::INSTALL_GC_THRESHOLD`). The guard restores the previous
        // threshold on every exit path.
        let rt = unsafe { ffi::JS_GetRuntime(ctx) };
        let _gc_guard = if rt.is_null() {
            None
        } else {
            Some(crate::gc::raise_for_install(rt))
        };
        // SAFETY: `self.bytes` is a well-formed blob produced by
        // `JS_WriteObject`; the caller guarantees `ctx` is live.
        let obj = unsafe {
            ffi::JS_ReadObject(ctx, self.bytes.as_ptr(), self.bytes.len(), ffi::JS_READ_OBJ_BYTECODE)
        };
        if ffi::js_value_get_tag(obj) == ffi::JS_TAG_EXCEPTION as i32 {
            let exc = unsafe { ffi::JS_GetException(ctx) };
            let msg = exception_message(ctx, exc);
            unsafe { ffi::JS_FreeValue(ctx, exc) };
            return Err(PreludeError::Deserialize(msg));
        }
        let tag = ffi::js_value_get_tag(obj);
        if tag != ffi::JS_TAG_FUNCTION_BYTECODE as i32 {
            unsafe { ffi::JS_FreeValue(ctx, obj) };
            return Err(PreludeError::NotAFunction { tag });
        }
        // SAFETY: `obj` is a bytecode function owned by this context;
        // `JS_EvalFunction` consumes it.
        let ret = unsafe { ffi::JS_EvalFunction(ctx, obj) };
        if ffi::js_value_get_tag(ret) == ffi::JS_TAG_EXCEPTION as i32 {
            let exc = unsafe { ffi::JS_GetException(ctx) };
            let msg = exception_message(ctx, exc);
            unsafe { ffi::JS_FreeValue(ctx, exc) };
            return Err(PreludeError::Eval(msg));
        }
        unsafe { ffi::JS_FreeValue(ctx, ret) };
        Ok(())
    }
}

/// Implement the engine-agnostic PreludeBytecode trait for QuickJS's PreludeBytecode.
impl crate::engine::PreludeBytecode for PreludeBytecode {
    fn key(&self) -> crate::engine::PreludeKey {
        // Convert the internal PreludeKey to the engine-agnostic one
        crate::engine::PreludeKey {
            hash: self.key.hash,
            source_len: self.key.source_len,
        }
    }

    fn bytecode_len(&self) -> usize {
        self.bytes.len()
    }

    fn filename(&self) -> &str {
        &self.filename
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// Best-effort `String(exc)` for an exception value (used on the raw path,
/// where no `Context` wrapper is available).
fn exception_message(ctx: *mut ffi::JSContext, exc: ffi::JSValue) -> String {
    let mut len: usize = 0;
    // SAFETY: `exc` is a live value of `ctx`.
    let s = unsafe { ffi::js_to_cstring_len(ctx, &mut len, exc) };
    if s.is_null() {
        return "unknown exception".to_string();
    }
    // SAFETY: `js_to_cstring_len` returned `len` NUL-terminated bytes.
    let out = unsafe { std::str::from_utf8_unchecked(slice::from_raw_parts(s.cast::<u8>(), len)) }
        .to_string();
    unsafe { ffi::JS_FreeCString(ctx, s) };
    out
}

// ---------------------------------------------------------------------------
// Inline Script Compile Cache
// ---------------------------------------------------------------------------
//
// KYVELIX-W373A: cache for inline script bytecode. Inline scripts (the
// `<script>...</script>` content that lands in `Context::eval_value`) are
// compiled on every page load. For pages with many identical inline scripts
// (common in ad-tech / tracking / A/B test bundles), this re-compiles the
// same source repeatedly. The cache hashes the source, stores the serialized
// bytecode, and reuses it via `eval_bytecode` — cutting the parse+compile
// pass (the dominant cost) on repeat hits.
//
// Design mirrors `PreludeCache` but is simpler: no on-disk tier (inline
// scripts are page-specific and not reusable across boots), no filename in
// the key (the filename baked into the bytecode at compile time is what
// surfaces in stack traces; we use a stable synthetic name), and the cache
// is per-runtime (not process-wide) because bytecode is tied to a specific
// `JSRuntime`'s atom table.
//
// Measured cost split (same as prelude):
//   parse + compile (JS_Eval)     ~93%
//   deserialize (JS_ReadObject)   ~2%
//   execute (JS_EvalFunction)     ~5%
// So a cache hit removes ~93% of the inline script compile cost.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

/// Cache key for an inline script: 64-bit hash of the source bytes.
/// Fast to compute, negligible collision probability for the number of
/// distinct inline scripts a page loads (typically <100).
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct InlineScriptKey(u64);

impl InlineScriptKey {
    /// Derive the key for `source`.
    pub fn of(source: &str) -> Self {
        let mut hasher = DefaultHasher::new();
        source.hash(&mut hasher);
        Self(hasher.finish())
    }
}

/// One inline script compiled to QuickJS bytecode.
#[derive(Debug)]
pub struct InlineScriptBytecode {
    /// Cache key (hash of the source it was compiled from).
    pub key: InlineScriptKey,
    /// Serialized bytecode bytes.
    pub bytes: Vec<u8>,
    /// Synthetic filename baked into the bytecode (surfaces in stack traces).
    pub filename: String,
}

impl InlineScriptBytecode {
    /// Compile `source` and serialize its bytecode.
    ///
    /// `ctx` is used only as the compiler; the resulting blob is not tied
    /// to it and can be installed into any other context of the same runtime.
    pub fn compile(ctx: &mut Context, source: &str) -> Result<Self, PreludeError> {
        // KYVELIX-W140A: compiling allocates on the runtime — enter the thread-affinity guard.
        let _affinity = ctx.enter_affinity().map_err(|v| PreludeError::ThreadAffinity(v.message))?;
        if source.is_empty() {
            return Err(PreludeError::EmptySource);
        }
        let mut c_code = Vec::with_capacity(source.len() + 1);
        c_code.extend_from_slice(source.as_bytes());
        c_code.push(0);
        // Use a stable synthetic filename; the real URL is not available here
        // and the bytecode's filename is only for stack traces.
        let c_file = CString::new("inline.js").unwrap();

        // SAFETY: `c_code` is NUL-terminated and `c_file` outlives the call.
        let fun = unsafe {
            ffi::JS_Eval(
                ctx.raw(),
                c_code.as_ptr().cast(),
                source.len(),
                c_file.as_ptr(),
                ffi::JS_EVAL_TYPE_GLOBAL | ffi::JS_EVAL_FLAG_COMPILE_ONLY,
            )
        };
        if ffi::js_value_get_tag(fun) == ffi::JS_TAG_EXCEPTION as i32 {
            return Err(PreludeError::Compile(ctx.take_exception().to_string()));
        }
        let tag = ffi::js_value_get_tag(fun);
        if tag != ffi::JS_TAG_FUNCTION_BYTECODE as i32 {
            unsafe { ffi::JS_FreeValue(ctx.raw(), fun) };
            return Err(PreludeError::NotAFunction { tag });
        }

        let mut size: usize = 0;
        // SAFETY: `fun` is a live bytecode function owned by this context.
        let buf = unsafe {
            ffi::JS_WriteObject(ctx.raw(), &mut size, fun, effective_write_flags())
        };
        unsafe { ffi::JS_FreeValue(ctx.raw(), fun) };
        if buf.is_null() || size == 0 {
            return Err(PreludeError::SerializeFailed);
        }
        // SAFETY: `JS_WriteObject` returned `size` bytes allocated through
        // the runtime allocator; copy them out before freeing.
        let bytes = unsafe { slice::from_raw_parts(buf, size) }.to_vec();
        // SAFETY: `buf` came from `JS_WriteObject` and is freed exactly once
        // here, through the matching runtime allocator entry point.
        unsafe { ffi::js_free(ctx.raw(), buf.cast()) };

        Ok(Self {
            key: InlineScriptKey::of(source),
            bytes,
            filename: "inline.js".to_string(),
        })
    }

    /// Cache key (hash of the source it was compiled from).
    pub fn key(&self) -> InlineScriptKey {
        self.key
    }

    /// Serialized bytecode length in bytes.
    pub fn bytecode_len(&self) -> usize {
        self.bytes.len()
    }

    /// The serialized blob itself.
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Filename baked into the bytecode (surfaces in stack traces).
    pub fn filename(&self) -> &str {
        &self.filename
    }

    /// Install the script into `ctx` by deserializing + running its bytecode.
    pub fn install(&self, ctx: &mut Context) -> Result<(), PreludeError> {
        // KYVELIX-W140A: installing runs bytecode on the runtime — enter the thread-affinity guard.
        let _affinity = ctx.enter_affinity().map_err(|v| PreludeError::ThreadAffinity(v.message))?;
        // SAFETY: `ctx` owns the live native context.
        unsafe { self.install_raw(ctx.raw()) }
    }

    /// Raw-pointer form of [`Self::install`].
    pub unsafe fn install_raw(&self, ctx: *mut ffi::JSContext) -> Result<(), PreludeError> {
        crate::profile::inc(&crate::profile::PRELUDE_CALLS);
        let t = crate::profile::start();
        let r = self.install_raw_inner(ctx);
        crate::profile::add(&crate::profile::PRELUDE_NS, t);
        r
    }

    unsafe fn install_raw_inner(&self, ctx: *mut ffi::JSContext) -> Result<(), PreludeError> {
        // KYVELIX-W72A: raise the GC threshold for the install.
        let rt = unsafe { ffi::JS_GetRuntime(ctx) };
        let _gc_guard = if rt.is_null() {
            None
        } else {
            Some(crate::gc::raise_for_install(rt))
        };
        // SAFETY: `self.bytes` is a well-formed blob produced by `JS_WriteObject`.
        let obj = unsafe {
            ffi::JS_ReadObject(ctx, self.bytes.as_ptr(), self.bytes.len(), ffi::JS_READ_OBJ_BYTECODE)
        };
        if ffi::js_value_get_tag(obj) == ffi::JS_TAG_EXCEPTION as i32 {
            let exc = unsafe { ffi::JS_GetException(ctx) };
            let msg = exception_message(ctx, exc);
            unsafe { ffi::JS_FreeValue(ctx, exc) };
            return Err(PreludeError::Deserialize(msg));
        }
        let tag = ffi::js_value_get_tag(obj);
        if tag != ffi::JS_TAG_FUNCTION_BYTECODE as i32 {
            unsafe { ffi::JS_FreeValue(ctx, obj) };
            return Err(PreludeError::NotAFunction { tag });
        }
        // SAFETY: `obj` is a bytecode function owned by this context; `JS_EvalFunction` consumes it.
        let ret = unsafe { ffi::JS_EvalFunction(ctx, obj) };
        if ffi::js_value_get_tag(ret) == ffi::JS_TAG_EXCEPTION as i32 {
            let exc = unsafe { ffi::JS_GetException(ctx) };
            let msg = exception_message(ctx, exc);
            unsafe { ffi::JS_FreeValue(ctx, exc) };
            return Err(PreludeError::Eval(msg));
        }
        unsafe { ffi::JS_FreeValue(ctx, ret) };
        Ok(())
    }
}

/// KYVELIX-W495A: per-runtime source->bytecode cache for large repeated
/// `Context::eval_value` sources (the 46 KB `load-document` eval and 40 KB
/// page bundles re-evaluated on every navigation of a reused tab).
///
/// Unlike [`InlineScriptCache`] this preserves the real filename and the
/// function source text (`JS_WRITE_OBJ_BYTECODE` without STRIP_SOURCE), so
/// stack traces and `Function.prototype.toString` stay byte-identical to a
/// direct `JS_Eval`. A source is only cached on its **second** occurrence:
/// a one-shot navigation (100-tab soak) pays no serialize cost and keeps no
/// bytecode memory; a reused tab skips parse+compile from the third eval on.
#[derive(Debug, Default)]
pub struct EvalScriptCache {
    inner: Mutex<EvalScriptCacheInner>,
}

/// KYVELIX-W535A: O(1) intrusive LRU over a slab arena. `map` maps key ->
/// slot index; `slots` holds the doubly-linked list (head = LRU, tail = MRU)
/// so touch/evict never hash neighbor keys or scan the map.
#[derive(Debug)]
pub(crate) struct LruSlab<K, V> {
    map: HashMap<K, usize>,
    slots: Vec<Option<LruSlot<K, V>>>,
    free: Vec<usize>,
    head: Option<usize>,
    tail: Option<usize>,
}

#[derive(Debug)]
struct LruSlot<K, V> {
    key: K,
    value: V,
    prev: Option<usize>,
    next: Option<usize>,
}

impl<K, V> Default for LruSlab<K, V> {
    fn default() -> Self {
        Self {
            map: HashMap::new(),
            slots: Vec::new(),
            free: Vec::new(),
            head: None,
            tail: None,
        }
    }
}

impl<K: Copy + Eq + std::hash::Hash, V> LruSlab<K, V> {
    pub(crate) fn len(&self) -> usize {
        self.map.len()
    }

    pub(crate) fn contains_key(&self, key: &K) -> bool {
        self.map.contains_key(key)
    }

    pub(crate) fn get(&self, key: &K) -> Option<&V> {
        let idx = *self.map.get(key)?;
        self.slots.get(idx)?.as_ref().map(|s| &s.value)
    }

    pub(crate) fn remove(&mut self, key: &K) -> Option<V> {
        let idx = self.map.remove(key)?;
        let slot = self.slots.get_mut(idx)?.take()?;
        match slot.prev {
            Some(p) => {
                if let Some(Some(ps)) = self.slots.get_mut(p) {
                    ps.next = slot.next;
                }
            }
            None => self.head = slot.next,
        }
        match slot.next {
            Some(n) => {
                if let Some(Some(ns)) = self.slots.get_mut(n) {
                    ns.prev = slot.prev;
                }
            }
            None => self.tail = slot.prev,
        }
        self.free.push(idx);
        Some(slot.value)
    }

    pub(crate) fn push_back(&mut self, key: K, value: V) {
        let idx = match self.free.pop() {
            Some(i) => i,
            None => {
                self.slots.push(None);
                self.slots.len() - 1
            }
        };
        let prev = self.tail;
        self.slots[idx] = Some(LruSlot {
            key,
            value,
            prev,
            next: None,
        });
        match prev {
            Some(p) => {
                if let Some(Some(ps)) = self.slots.get_mut(p) {
                    ps.next = Some(idx);
                }
            }
            None => self.head = Some(idx),
        }
        self.tail = Some(idx);
        self.map.insert(key, idx);
    }

    pub(crate) fn touch(&mut self, key: &K) -> bool {
        let Some(&idx) = self.map.get(key) else {
            return false;
        };
        if self.tail == Some(idx) {
            return true;
        }
        let (prev, next) = match self.slots.get(idx).and_then(|s| s.as_ref()) {
            Some(s) => (s.prev, s.next),
            None => return false,
        };
        match prev {
            Some(p) => {
                if let Some(Some(ps)) = self.slots.get_mut(p) {
                    ps.next = next;
                }
            }
            None => self.head = next,
        }
        match next {
            Some(n) => {
                if let Some(Some(ns)) = self.slots.get_mut(n) {
                    ns.prev = prev;
                }
            }
            None => self.tail = prev,
        }
        let old_tail = self.tail;
        if let Some(Some(s)) = self.slots.get_mut(idx) {
            s.prev = old_tail;
            s.next = None;
        }
        match old_tail {
            Some(t) => {
                if let Some(Some(ts)) = self.slots.get_mut(t) {
                    ts.next = Some(idx);
                }
            }
            None => self.head = Some(idx),
        }
        self.tail = Some(idx);
        true
    }

    pub(crate) fn pop_front(&mut self) -> Option<(K, V)> {
        let idx = self.head?;
        let key = self.slots.get(idx)?.as_ref()?.key;
        let value = self.remove(&key)?;
        Some((key, value))
    }
}

#[derive(Debug, Default)]
struct EvalScriptCacheInner {
    /// Keys seen once (second occurrence triggers compile+cache), with the
    /// clock tick of their last touch for FIFO/clock eviction.
    seen: HashMap<EvalScriptKey, u64>,
    /// KYVELIX-W524A: insertion order for O(1) seen-set eviction (was an
    /// O(256) min_by_key scan per new script).
    seen_order: VecDeque<EvalScriptKey>,
    /// KYVELIX-W535A: O(1) LRU slab (head = LRU, tail = MRU) instead of an
    /// O(16) min_by_key scan per insert.
    entries: LruSlab<EvalScriptKey, Arc<EvalScriptEntry>>,
    bytes: usize,
    tick: u64,
}

/// KYVELIX-W504A: cache key computed in ONE pass over the source (two
/// independent 64-bit hashes + length + filename hash). The second source
/// hash is stored in the entry and re-checked on lookup so a hash collision
/// can never execute the wrong bytecode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct EvalScriptKey {
    source_hash: u64,
    source_hash2: u64,
    filename_hash: u64,
    len: usize,
}

/// One cached large eval script (source-preserving bytecode).
#[derive(Debug)]
pub struct EvalScriptEntry {
    pub filename: String,
    pub bytes: Vec<u8>,
    source_hash2: u64,
    source_len: usize,
}

/// KYVELIX-W495A: `KYVELIX_QJS_EVAL_CACHE=0` disables the large-source
/// eval bytecode cache (default on).
pub fn eval_cache_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| match std::env::var_os("KYVELIX_QJS_EVAL_CACHE") {
        Some(v) => {
            let s = v.to_string_lossy();
            !(s.is_empty() || s == "0" || s.eq_ignore_ascii_case("false"))
        }
        None => true,
    })
}

const EVAL_CACHE_MAX_ENTRIES: usize = 16;
const EVAL_CACHE_MAX_BYTES: usize = 2 * 1024 * 1024;
const EVAL_CACHE_MAX_SEEN: usize = 256;

fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

/// KYVELIX-W504A: one-pass 128-bit source hash (8 bytes per iteration).
fn hash_source(bytes: &[u8]) -> (u64, u64) {
    let mut h1: u64 = 0xcbf29ce484222325;
    let mut h2: u64 = 0x84222325cbf29ce4;
    let mut chunks = bytes.chunks_exact(8);
    for c in &mut chunks {
        let w = u64::from_le_bytes([c[0], c[1], c[2], c[3], c[4], c[5], c[6], c[7]]);
        h1 ^= w;
        h1 = h1.wrapping_mul(0x100000001b3);
        h2 = h2
            .wrapping_add(w)
            .rotate_left(27)
            .wrapping_mul(0x9e3779b97f4a7c15);
    }
    let rem = chunks.remainder();
    let mut tail = 0u64;
    for (i, &b) in rem.iter().enumerate() {
        tail |= (b as u64) << (i * 8);
    }
    h1 ^= tail;
    h1 = h1.wrapping_mul(0x100000001b3);
    h2 ^= tail.wrapping_mul(0x100000001b3);
    h2 = h2.wrapping_mul(0x9e3779b97f4a7c15);
    let len = bytes.len() as u64;
    h1 ^= len;
    h1 = h1.wrapping_mul(0x100000001b3);
    h2 ^= len;
    h2 = h2.wrapping_mul(0x9e3779b97f4a7c15);
    (h1, h2)
}

impl EvalScriptCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// KYVELIX-W504A: compute the cache key once per eval (single pass over
    /// the source); callers reuse it for lookup/note_seen/insert.
    pub fn key(source: &str, filename: &str) -> EvalScriptKey {
        let (source_hash, source_hash2) = hash_source(source.as_bytes());
        EvalScriptKey {
            source_hash,
            source_hash2,
            filename_hash: fnv1a64(filename.as_bytes()),
            len: source.len(),
        }
    }

    /// Look up a cached entry for `(source, filename)`.
    pub fn lookup(&self, source: &str, filename: &str) -> Option<Arc<EvalScriptEntry>> {
        let key = Self::key(source, filename);
        self.lookup_key(&key, source, filename)
    }

    /// KYVELIX-W504A: lookup with a precomputed key (no re-hash).
    pub fn lookup_key(
        &self,
        key: &EvalScriptKey,
        source: &str,
        filename: &str,
    ) -> Option<Arc<EvalScriptEntry>> {
        let mut g = self.inner.lock().ok()?;
        let tick = g.tick.wrapping_add(1);
        g.tick = tick;
        let e = Arc::clone(g.entries.get(key)?);
        if e.filename == filename
            && e.source_len == source.len()
            && e.source_hash2 == key.source_hash2
        {
            g.entries.touch(key);
            Some(e)
        } else {
            None
        }
    }

    /// Record that `(source, filename)` was evaluated once. Returns `true`
    /// when this is a repeat occurrence (so the caller should compile +
    /// serialize + cache it).
    pub fn note_seen(&self, source: &str, filename: &str) -> bool {
        self.note_seen_key(Self::key(source, filename))
    }

    /// KYVELIX-W504A: note_seen with a precomputed key (no re-hash).
    pub fn note_seen_key(&self, key: EvalScriptKey) -> bool {
        let Ok(mut g) = self.inner.lock() else {
            return false;
        };
        if g.entries.contains_key(&key) {
            return false;
        }
        if g.seen.contains_key(&key) {
            return true;
        }
        while g.seen.len() >= EVAL_CACHE_MAX_SEEN {
            // KYVELIX-W524A: FIFO eviction via the insertion-order deque
            // (O(1) instead of an O(256) min_by_key scan per new script).
            let Some(old) = g.seen_order.pop_front() else {
                break;
            };
            g.seen.remove(&old);
        }
        let tick = g.tick.wrapping_add(1);
        g.tick = tick;
        g.seen.insert(key, tick);
        g.seen_order.push_back(key);
        false
    }

    /// Insert compiled bytecode for `(source, filename)`.
    pub fn insert(&self, source: &str, filename: &str, bytes: Vec<u8>) {
        self.insert_key(Self::key(source, filename), filename, bytes);
    }

    /// KYVELIX-W504A: insert with a precomputed key (no re-hash). Evicts the
    /// least-recently-used entry when at the entry/byte cap instead of
    /// clearing the whole cache.
    pub fn insert_key(&self, key: EvalScriptKey, filename: &str, bytes: Vec<u8>) {
        let Ok(mut g) = self.inner.lock() else {
            return;
        };
        if bytes.len() > EVAL_CACHE_MAX_BYTES {
            return;
        }
        if let Some(old) = g.entries.remove(&key) {
            g.bytes = g.bytes.saturating_sub(old.bytes.len());
        }
        while g.entries.len() >= EVAL_CACHE_MAX_ENTRIES
            || g.bytes.saturating_add(bytes.len()) > EVAL_CACHE_MAX_BYTES
        {
            let Some((_, old)) = g.entries.pop_front() else {
                break;
            };
            g.bytes = g.bytes.saturating_sub(old.bytes.len());
        }
        let tick = g.tick.wrapping_add(1);
        g.tick = tick;
        g.bytes += bytes.len();
        g.entries.push_back(
            key,
            Arc::new(EvalScriptEntry {
                filename: filename.to_string(),
                bytes,
                source_hash2: key.source_hash2,
                source_len: key.len,
            }),
        );
    }
}

/// Per-runtime inline script bytecode cache.
///
/// The serialized blob is runtime-specific (tied to the atom table), so the
/// cache lives on the `Runtime` / `RuntimeInner` and is shared across all
/// contexts of that runtime.
///
/// KYVELIX-W524A: bounded LRU (entry + byte caps) with incremental stats
/// under a single lock (was unbounded, with an O(N) stats refresh per insert
/// and a second lock for the counters).
#[derive(Debug, Default)]
pub struct InlineScriptCache {
    inner: Mutex<InlineScriptCacheInner>,
}

#[derive(Debug, Default)]
struct InlineScriptCacheInner {
    /// KYVELIX-W535A: O(1) LRU slab (head = LRU, tail = MRU) instead of an
    /// O(128) min_by_key scan per insert.
    entries: LruSlab<InlineScriptKey, Arc<InlineScriptBytecode>>,
    bytes: usize,
    tick: u64,
    hits: u64,
    compiles: u64,
}

/// KYVELIX-W524A: caps for the per-runtime inline script bytecode cache.
/// A page typically has <100 inline scripts of a few KB each; 128 entries /
/// 2 MiB keeps hot scripts resident while bounding worst-case memory.
const INLINE_CACHE_MAX_ENTRIES: usize = 128;
const INLINE_CACHE_MAX_BYTES: usize = 2 * 1024 * 1024;

/// Cumulative counters for inline script cache behaviour.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct InlineScriptCacheStats {
    /// Distinct inline scripts held in memory.
    pub entries: usize,
    /// Total serialized bytecode bytes held in memory.
    pub bytes: usize,
    /// Blobs served from the cache.
    pub hits: u64,
    /// Scripts compiled from source (cache miss).
    pub compiles: u64,
}

impl InlineScriptCache {
    /// Create a new empty cache.
    pub fn new() -> Self {
        Self::default()
    }

    /// Snapshot of the cumulative counters.
    pub fn stats(&self) -> InlineScriptCacheStats {
        match self.inner.lock() {
            Ok(g) => InlineScriptCacheStats {
                entries: g.entries.len(),
                bytes: g.bytes,
                hits: g.hits,
                compiles: g.compiles,
            },
            Err(_) => InlineScriptCacheStats::default(),
        }
    }

    /// Look up compiled bytecode for `source` without compiling.
    pub fn lookup(&self, source: &str) -> Option<Arc<InlineScriptBytecode>> {
        let key = InlineScriptKey::of(source);
        let Ok(mut g) = self.inner.lock() else {
            return None;
        };
        let tick = g.tick.wrapping_add(1);
        g.tick = tick;
        let script = Arc::clone(g.entries.get(&key)?);
        g.entries.touch(&key);
        g.hits += 1;
        Some(script)
    }

    /// Compiled bytecode for `source`, compiling (and caching) on a miss.
    pub fn get_or_compile(
        &self,
        ctx: &mut Context,
        source: &str,
    ) -> Result<Arc<InlineScriptBytecode>, PreludeError> {
        if let Some(hit) = self.lookup(source) {
            return Ok(hit);
        }
        let compiled = Arc::new(InlineScriptBytecode::compile(ctx, source)?);
        // KYVELIX-W535A: count the compile under the same lock as the insert
        // (was a second lock acquisition after insert).
        self.insert_inner(Arc::clone(&compiled), true);
        Ok(compiled)
    }

    /// Insert an already-compiled script into the memory map, evicting the
    /// least-recently-used entries when the entry/byte cap is reached.
    pub fn insert(&self, script: Arc<InlineScriptBytecode>) {
        self.insert_inner(script, false);
    }

    fn insert_inner(&self, script: Arc<InlineScriptBytecode>, compiled: bool) {
        let Ok(mut g) = self.inner.lock() else {
            return;
        };
        if compiled {
            g.compiles += 1;
        }
        let key = script.key();
        let new_bytes = script.bytecode_len();
        if let Some(old) = g.entries.remove(&key) {
            g.bytes = g.bytes.saturating_sub(old.bytecode_len());
        }
        if new_bytes > INLINE_CACHE_MAX_BYTES {
            return;
        }
        while g.entries.len() >= INLINE_CACHE_MAX_ENTRIES
            || g.bytes.saturating_add(new_bytes) > INLINE_CACHE_MAX_BYTES
        {
            let Some((_, old)) = g.entries.pop_front() else {
                break;
            };
            g.bytes = g.bytes.saturating_sub(old.bytecode_len());
        }
        let tick = g.tick.wrapping_add(1);
        g.tick = tick;
        g.bytes += new_bytes;
        g.entries.push_back(key, script);
    }
}

// ---------------------------------------------------------------------------
// Cache (memory + optional on-disk)
// ---------------------------------------------------------------------------

/// Cumulative counters for cache behaviour (measurement / diagnostics).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct PreludeCacheStats {
    /// Distinct preludes held in memory.
    pub entries: usize,
    /// Total serialized bytecode bytes held in memory.
    pub bytes: usize,
    /// Blobs served from the in-memory map.
    pub memory_hits: u64,
    /// Blobs loaded from the on-disk cache.
    pub disk_hits: u64,
    /// Blobs compiled from source (memory + disk both missed).
    pub compiles: u64,
}

/// Process-wide prelude bytecode cache.
///
/// The serialized blob is runtime-independent, so one compile serves every
/// context in the process (main world + all per-frame realms) and, via the
/// on-disk cache, every subsequent boot.
///
/// KYVELIX-W167A: the on-disk tier is the shared content-addressed
/// [`PreludeDiskCache`] (`crate::prelude_disk` — the `KYAOT` format the AOT
/// backend's N4 cache pioneered), reached through the `prelude` file-name
/// namespace. The directory policy, the fail-closed verification and the
/// `KYVELIX_PRELUDE_DISK_CACHE=0` gate live there.
/// KYVELIX-W541A: in-memory prelude bytecode cache caps (LRU by access).
/// Persona rotation compiles distinct preludes; the memory map is bounded so
/// old blobs are evicted instead of retained for the process lifetime.
pub const PRELUDE_CACHE_MAX_ENTRIES: usize = 32;
pub const PRELUDE_CACHE_MAX_BYTES: usize = 8 * 1024 * 1024;

struct PreludeMem {
    lru: LruSlab<PreludeKey, Arc<PreludeBytecode>>,
    bytes: usize,
}

pub struct PreludeCache {
    mem: Mutex<PreludeMem>,
    disk: PreludeDiskCache,
    stats: Mutex<PreludeCacheStats>,
}

impl Default for PreludeCache {
    fn default() -> Self {
        Self::new()
    }
}

impl PreludeCache {
    /// An empty cache with the default (env-derived) disk location.
    pub fn new() -> Self {
        Self {
            mem: Mutex::new(PreludeMem {
                lru: LruSlab::default(),
                bytes: 0,
            }),
            disk: PreludeDiskCache::env(PRELUDE_PREFIX, crate::prelude_disk::resolve_prelude_dir),
            stats: Mutex::new(PreludeCacheStats::default()),
        }
    }

    /// An empty cache pinned to `disk_dir`; `None` falls back to the default
    /// (env-derived) location.
    pub fn with_disk_dir(disk_dir: Option<PathBuf>) -> Self {
        let disk = match disk_dir {
            Some(dir) => PreludeDiskCache::pinned(Some(dir), PRELUDE_PREFIX),
            None => PreludeDiskCache::env(PRELUDE_PREFIX, crate::prelude_disk::resolve_prelude_dir),
        };
        Self {
            mem: Mutex::new(PreludeMem {
                lru: LruSlab::default(),
                bytes: 0,
            }),
            disk,
            stats: Mutex::new(PreludeCacheStats::default()),
        }
    }

    /// The process-wide cache.
    pub fn shared() -> &'static PreludeCache {
        static SHARED: OnceLock<PreludeCache> = OnceLock::new();
        SHARED.get_or_init(PreludeCache::new)
    }

    /// Snapshot of the cumulative counters.
    pub fn stats(&self) -> PreludeCacheStats {
        self.stats.lock().map(|s| *s).unwrap_or_default()
    }

    /// The on-disk file a blob for `source` would live in (diagnostics /
    /// tests); `None` when the disk tier is off.
    pub fn path_for(&self, source: &str) -> Option<PathBuf> {
        self.disk.path_for(source)
    }

    /// Look up compiled bytecode for `source` without compiling.
    ///
    /// A blob loaded from disk is **promoted into the memory map**: the
    /// dom prelude's blob is 3.5 MB, and without the promotion every world
    /// in the process would re-read and re-allocate it (measured: +3.6 MB
    /// per tab over a 100-tab soak).
    pub fn lookup(&self, source: &str) -> Option<Arc<PreludeBytecode>> {
        // KYVELIX-W625A: memoized key derivation — a page re-enters this for
        // the console + fp preludes once per child realm, and the dom prelude
        // is 4.1 MB; re-hashing it per realm was ~1.6 ms each.
        let key = memoized_prelude_key(source);
        if let Some(hit) = self.mem_lookup(&key) {
            hit.ensure_lazy_chunk(source);
            self.bump(|s| s.memory_hits += 1);
            return Some(hit);
        }
        // KYVELIX-W167A: the disk tier is the shared content-addressed
        // cache. A hit is verified (magic, key, lengths, checksum) before
        // it is handed back; a corrupt entry is evicted there, so both
        // outcomes other than a hit are simply "not in the cache".
        match self.disk.load(&key) {
            crate::prelude_disk::DiskLoad::Hit(blob) => {
                // KYVELIX-W385A: the disk blob holds only the main chunk;
                // re-extract the lazy table chunk from the original source.
                blob.ensure_lazy_chunk(source);
                self.bump(|s| s.disk_hits += 1);
                self.insert(Arc::clone(&blob));
                Some(blob)
            }
            crate::prelude_disk::DiskLoad::Miss | crate::prelude_disk::DiskLoad::Corrupt => None,
        }
    }

    /// Compiled bytecode for `source`, compiling (and caching) on a miss.
    pub fn get_or_compile(
        &self,
        ctx: &mut Context,
        source: &str,
        filename: &str,
    ) -> Result<Arc<PreludeBytecode>, PreludeError> {
        if let Some(hit) = self.lookup(source) {
            return Ok(hit);
        }
        let compiled = Arc::new(PreludeBytecode::compile(ctx, source, filename)?);
        self.insert(Arc::clone(&compiled));
        self.disk.store(&compiled.key(), &compiled);
        self.bump(|s| s.compiles += 1);
        Ok(compiled)
    }

    /// Insert an already-compiled prelude into the memory map and publish it
    /// to the on-disk cache.
    pub fn store(&self, prelude: Arc<PreludeBytecode>) {
        self.disk.store(&prelude.key(), &prelude);
        self.insert(prelude);
    }

    /// Insert an already-compiled prelude into the memory map only.
    pub fn insert(&self, prelude: Arc<PreludeBytecode>) {
        let Ok(mut g) = self.mem.lock() else {
            return;
        };
        let key = prelude.key();
        let new_bytes = prelude.bytecode_len();
        if let Some(old) = g.lru.remove(&key) {
            g.bytes = g.bytes.saturating_sub(old.bytecode_len());
        }
        if new_bytes <= PRELUDE_CACHE_MAX_BYTES {
            while g.lru.len() >= PRELUDE_CACHE_MAX_ENTRIES
                || g.bytes.saturating_add(new_bytes) > PRELUDE_CACHE_MAX_BYTES
            {
                let Some((_, old)) = g.lru.pop_front() else {
                    break;
                };
                g.bytes = g.bytes.saturating_sub(old.bytecode_len());
            }
            g.bytes += new_bytes;
            g.lru.push_back(key, prelude);
        }
        let entries = g.lru.len();
        let bytes = g.bytes;
        drop(g);
        self.bump(|s| {
            s.entries = entries;
            s.bytes = bytes;
        });
    }

    fn mem_lookup(&self, key: &PreludeKey) -> Option<Arc<PreludeBytecode>> {
        let mut g = self.mem.lock().ok()?;
        let hit = g.lru.get(key).map(Arc::clone)?;
        g.lru.touch(key);
        Some(hit)
    }

    fn bump(&self, f: impl FnOnce(&mut PreludeCacheStats)) {
        if let Ok(mut guard) = self.stats.lock() {
            f(&mut guard);
        }
    }
}

// ---------------------------------------------------------------------------
// Seam-safe helpers (no engine type crosses `dyn JsContextHandle`)
// ---------------------------------------------------------------------------

/// Is the prelude bytecode cache enabled?
///
/// `KYVELIX_PRELUDE_CACHE=0` forces the legacy direct-eval path everywhere —
/// the A/B switch used to measure the Phase-4 win in a single binary.
pub fn cache_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| match std::env::var_os("KYVELIX_PRELUDE_CACHE") {
        Some(v) => v != "0" && !v.is_empty(),
        None => true,
    })
}

/// Compile `source` through a context obtained via the engine-agnostic seam.
///
/// The backend's native context pointer is recovered from the global-object
/// handle (`JsValueHandle::as_any`), so no QuickJS type appears in any
/// signature. Backends that are not QuickJS return `None`.
pub fn compile_for_handle(
    ctx: &mut dyn JsContextHandle,
    source: &str,
    filename: &str,
) -> Option<Arc<PreludeBytecode>> {
    compile_for_handle_with_flags(ctx, source, filename, effective_write_flags())
}

/// [`compile_for_handle`] with explicit `JS_WriteObject` flags.
///
/// KYVELIX-W118A (D4): lets a backend measure blob size against the
/// fingerprint-visible content the strip flags remove, without touching
/// the default path's flags. Same seam rules: backends that are not
/// QuickJS return `None`.
pub fn compile_for_handle_with_flags(
    ctx: &mut dyn JsContextHandle,
    source: &str,
    filename: &str,
    write_flags: i32,
) -> Option<Arc<PreludeBytecode>> {
    let native = native_context(ctx)?;
    // SAFETY: `native` is the live context behind `ctx`, which stays
    // borrowed for the whole call. The facade never runs its `Drop`.
    let borrowed = unsafe { Context::borrow_raw(native) };
    let mut inner = std::mem::ManuallyDrop::into_inner(borrowed);
    let out = PreludeBytecode::compile_with_flags(&mut inner, source, filename, write_flags).ok();
    std::mem::forget(inner);
    out.map(Arc::new)
}

/// Compiled bytecode for `source` from the process-wide cache, compiling
/// (and publishing to disk) on a miss. `None` when the cache is disabled,
/// the backend is not QuickJS, or compilation fails.
pub fn compile_cached(
    ctx: &mut dyn JsContextHandle,
    source: &str,
    filename: &str,
) -> Option<Arc<PreludeBytecode>> {
    if !cache_enabled() {
        return None;
    }
    let cache = PreludeCache::shared();
    if let Some(hit) = cache.lookup(source) {
        return Some(hit);
    }
    let compiled = compile_for_handle(ctx, source, filename)?;
    cache.store(Arc::clone(&compiled));
    Some(compiled)
}

/// How a prelude reached a world — the Phase-4 measurement's mode field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallMode {
    /// Installed by deserializing + running cached bytecode.
    Bytecode,
    /// Bytecode was available but unusable; evaluated from source.
    Fallback,
    /// Cache disabled, or the backend has no bytecode support.
    Direct,
}

impl InstallMode {
    /// Short label for logs.
    pub fn label(self) -> &'static str {
        match self {
            Self::Bytecode => "bytecode",
            Self::Fallback => "fallback",
            Self::Direct => "direct",
        }
    }
}

/// Install an already-compiled prelude into a context obtained via the
/// engine-agnostic seam, falling back to evaluating `source` when the blob
/// cannot be used.
///
/// This is the behaviour-neutrality guarantee: the legacy `eval` path is
/// always available, so a bad cache degrades to today's cost, never to a
/// different world.
pub fn install_for_handle(
    ctx: &mut dyn JsContextHandle,
    prelude: &PreludeBytecode,
    source: &str,
) -> Result<InstallMode, String> {
    if !cache_enabled() {
        return eval_fallback(ctx, source, prelude.filename()).map(|()| InstallMode::Direct);
    }
    match native_context(ctx) {
        Some(native) => {
            // SAFETY: `native` is the live context behind `ctx`.
            match unsafe { prelude.install_raw(native) } {
                Ok(()) => {
                    let _ = ctx.run_jobs();
                    Ok(InstallMode::Bytecode)
                }
                Err(e) => {
                    tracing::debug!(error = %e, "prelude bytecode install failed; falling back to eval");
                    eval_fallback(ctx, source, prelude.filename()).map(|()| InstallMode::Fallback)
                }
            }
        }
        None => eval_fallback(ctx, source, prelude.filename()).map(|()| InstallMode::Direct),
    }
}

/// Install `source` from the process-wide cache, compiling on a miss.
///
/// The one-call form for call sites that hold only the source (the main
/// context); per-frame realms use [`install_for_handle`] with the blob they
/// already carry, so they never re-hash the source.
pub fn install_cached(
    ctx: &mut dyn JsContextHandle,
    source: &str,
    filename: &str,
) -> Result<InstallMode, String> {
    if !cache_enabled() {
        return eval_fallback(ctx, source, filename).map(|()| InstallMode::Direct);
    }
    match compile_cached(ctx, source, filename) {
        Some(prelude) => install_for_handle(ctx, &prelude, source),
        None => eval_fallback(ctx, source, filename).map(|()| InstallMode::Direct),
    }
}

/// Legacy path: evaluate `source` as a global script and drain jobs.
fn eval_fallback(
    ctx: &mut dyn JsContextHandle,
    source: &str,
    filename: &str,
) -> Result<(), String> {
    // KYVELIX-W432A: the bytecode cache is off / the blob could not be
    // deserialized — this direct-eval path must still see the same fp-prelude
    // lazy-property failure fix the compile path applies (fail-closed: only
    // the exact fp anchor is rewritten; the dom prelude passes through).
    let fixed = crate::prelude_split::fix_fp_lazy_prop_source(source);
    let source = fixed.as_deref().unwrap_or(source);
    ctx.eval_and_run_jobs(source, filename)
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// Recover the native QuickJS context pointer behind a seam handle.
///
/// Uses the global-object handle's `as_any` downcast — the same mechanism
/// the QuickJS backend already uses for cross-realm live-value handoff.
pub(crate) fn native_context(ctx: &mut dyn JsContextHandle) -> Option<*mut ffi::JSContext> {
    // KYVELIX-W470A: downcast the context handle directly (no global()
    // dup/box/free per prelude install).
    if let Some(q) = ctx
        .as_any()
        .downcast_ref::<crate::backends::quickjs::QuickJsContext>()
    {
        return Some(q.raw_ctx());
    }
    let global = ctx.global();
    global
        .as_any()
        .downcast_ref::<QuickJsValueHandle>()
        .map(QuickJsValueHandle::raw_ctx)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Runtime;
    use crate::value::JsValue;

    #[test]
    fn key_is_deterministic_and_source_sensitive() {
        let a = PreludeKey::of("globalThis.a = 1;");
        let b = PreludeKey::of("globalThis.a = 1;");
        let c = PreludeKey::of("globalThis.a = 2;");
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert_eq!(a.hex().len(), 32);
    }

    // KYVELIX-W625A: the per-source key memo must return exactly the key
    // `PreludeKey::of` derives — a memo is a cache, never a different
    // identity. Also: identical content re-hits, different content misses
    // even when it reuses the same allocation slot.
    #[test]
    fn memoized_key_matches_direct_and_is_content_sensitive() {
        let src = "globalThis.__memo = 7; /* a reasonably long prelude-shaped source */";
        let direct = PreludeKey::of(src);
        assert_eq!(memoized_prelude_key(src), direct);
        // Second call hits the memo (same ptr/len/sample) and still matches.
        assert_eq!(memoized_prelude_key(src), direct);
        // A different source at a *different* pointer must miss.
        let other = String::from("globalThis.__memo = 8; /* different */");
        assert_ne!(memoized_prelude_key(&other), direct);
        // A recycled allocation (same address, different content) must miss:
        // reuse a boxed buffer's address across two contents.
        let mut boxed = String::with_capacity(src.len());
        boxed.push_str(src);
        let p1 = boxed.as_ptr();
        let k1 = memoized_prelude_key(&boxed);
        boxed.clear();
        boxed.push_str(&"x".repeat(src.len()));
        let p2 = boxed.as_ptr();
        assert_eq!(p1, p2, "test expects the buffer address to be reused");
        let k2 = memoized_prelude_key(&boxed);
        assert_ne!(k1, k2, "memo must not serve a key for changed content at the same address");
    }

    #[test]
    fn compile_and_install_matches_direct_eval() {
        let rt = Runtime::new().unwrap();
        let mut ctx = rt.new_context().unwrap();
        let source = "globalThis.__probe = (function(){ return 41 + 1; })(); globalThis.__arr = [1,2,3];";

        let mut reference = rt.new_context().unwrap();
        reference.eval_value(source, "probe.js").unwrap();

        let compiled = PreludeBytecode::compile(&mut ctx, source, "probe.js").unwrap();
        assert!(compiled.bytecode_len() > 0);
        compiled.install(&mut ctx).unwrap();

        assert_eq!(
            ctx.eval_value("String(globalThis.__probe)", "check.js")
                .unwrap()
                .to_display_string(),
            reference
                .eval_value("String(globalThis.__probe)", "check.js")
                .unwrap()
                .to_display_string()
        );
        assert_eq!(
            ctx.eval_value("globalThis.__arr.length", "check.js")
                .unwrap()
                .to_json(),
            serde_json::json!(3)
        );
    }

    #[test]
    fn install_is_idempotent_and_reusable_across_contexts() {
        let rt = Runtime::new().unwrap();
        let mut compiler = rt.new_context().unwrap();
        let source = "globalThis.__marker = 'phase4';";
        let compiled = PreludeBytecode::compile(&mut compiler, source, "marker.js").unwrap();
        for _ in 0..3 {
            let mut ctx = rt.new_context().unwrap();
            compiled.install(&mut ctx).unwrap();
            assert_eq!(
                ctx.eval_value("globalThis.__marker", "check.js")
                    .unwrap()
                    .to_display_string(),
                "phase4"
            );
        }
    }

    #[test]
    fn host_functions_resolve_after_bytecode_install() {
        // The shim's preludes reference `__kyvelix_*` host fns BY NAME; the
        // blob must not capture them, and they must resolve at call time.
        let rt = Runtime::new().unwrap();
        let mut ctx = rt.new_context().unwrap();
        ctx.register_fn("__kyvelix_probe", 1, Box::new(|_c: &mut Context, args: &[JsValue]| {
            Ok(serde_json::json!(format!("host:{}", args[0].to_display_string())))
        }))
        .unwrap();
        let source = "globalThis.call = function(v){ return __kyvelix_probe(v); };";
        let compiled = PreludeBytecode::compile(&mut ctx, source, "host.js").unwrap();
        compiled.install(&mut ctx).unwrap();
        assert_eq!(
            ctx.eval_value("globalThis.call('x')", "check.js")
                .unwrap()
                .to_display_string(),
            "host:x"
        );
    }

    #[test]
    fn disk_cache_round_trip() {
        let dir = std::env::temp_dir().join(format!("kyvelix-prelude-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cache = PreludeCache::with_disk_dir(Some(dir.clone()));

        let rt = Runtime::new().unwrap();
        let mut ctx = rt.new_context().unwrap();
        let source = "globalThis.__disk = 7;";
        let first = cache.get_or_compile(&mut ctx, source, "disk.js").unwrap();
        assert_eq!(cache.stats().compiles, 1);

        // A fresh cache instance (simulating a new boot) must load the blob
        // from disk and install an identical world.
        let reboot = PreludeCache::with_disk_dir(Some(dir.clone()));
        let second = reboot.lookup(source).expect("disk hit");
        assert_eq!(reboot.stats().disk_hits, 1);
        assert_eq!(second.bytecode_len(), first.bytecode_len());

        let mut fresh = rt.new_context().unwrap();
        second.install(&mut fresh).unwrap();
        assert_eq!(
            fresh
                .eval_value("globalThis.__disk", "check.js")
                .unwrap()
                .to_json(),
            serde_json::json!(7)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupt_disk_blob_is_ignored() {
        let dir = std::env::temp_dir().join(format!("kyvelix-prelude-bad-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cache = PreludeCache::with_disk_dir(Some(dir.clone()));
        let rt = Runtime::new().unwrap();
        let mut ctx = rt.new_context().unwrap();
        let source = "globalThis.__bad = 1;";
        let compiled = cache.get_or_compile(&mut ctx, source, "bad.js").unwrap();
        let path = cache.path_for(source).expect("path");
        std::fs::write(&path, b"not a prelude blob at all").unwrap();
        // A fresh cache (new boot) must reject the corrupt blob rather than
        // install garbage — and must not serve it from memory either.
        let reboot = PreludeCache::with_disk_dir(Some(dir.clone()));
        assert!(reboot.lookup(source).is_none());
        assert_eq!(reboot.stats().disk_hits, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn disk_blob_is_promoted_to_memory() {
        // Regression guard: a disk-cache hit must be promoted into the memory
        // map. Without the promotion every world re-reads and re-allocates
        // the blob — the dom prelude's blob is 3.5 MB, so a 100-tab soak paid
        // +3.6 MB per tab.
        let dir = std::env::temp_dir().join(format!("kyvelix-prelude-promote-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let seeder = PreludeCache::with_disk_dir(Some(dir.clone()));
        let rt = Runtime::new().unwrap();
        let mut ctx = rt.new_context().unwrap();
        let source = "globalThis.__promote = 1;";
        seeder.get_or_compile(&mut ctx, source, "promote.js").unwrap();

        // Fresh cache (new boot): the first lookup is a disk hit, every later
        // one must be a memory hit, and the blob must be read once.
        let cache = PreludeCache::with_disk_dir(Some(dir.clone()));
        for _ in 0..5 {
            assert!(cache.lookup(source).is_some());
        }
        let stats = cache.stats();
        assert_eq!(stats.disk_hits, 1, "disk blob re-read instead of promoted");
        assert_eq!(stats.memory_hits, 4);
        assert_eq!(stats.entries, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tampered_bytecode_body_is_rejected_by_checksum() {
        // A well-formed header with a flipped bytecode byte must fail the
        // checksum: QuickJS bytecode is not a safe input format, so nothing
        // unverified ever reaches `JS_ReadObject`.
        let dir = std::env::temp_dir().join(format!("kyvelix-prelude-tamper-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cache = PreludeCache::with_disk_dir(Some(dir.clone()));
        let rt = Runtime::new().unwrap();
        let mut ctx = rt.new_context().unwrap();
        let source = "globalThis.__tamper = 1234;";
        let compiled = cache.get_or_compile(&mut ctx, source, "tamper.js").unwrap();
        let path = cache.path_for(source).expect("path");
        let mut raw = std::fs::read(&path).unwrap();
        let last = raw.len() - 1;
        raw[last] ^= 0xff;
        std::fs::write(&path, &raw).unwrap();
        let reboot = PreludeCache::with_disk_dir(Some(dir.clone()));
        assert!(reboot.lookup(source).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn empty_source_is_rejected() {
        let rt = Runtime::new().unwrap();
        let mut ctx = rt.new_context().unwrap();
        assert!(matches!(
            PreludeBytecode::compile(&mut ctx, "", "empty.js"),
            Err(PreludeError::EmptySource)
        ));
    }

    #[test]
    fn compiled_bytecode_is_shared_across_contexts() {
        // KYVELIX-W64-GC (round-2 memory agent, item 3): the compiled
        // prelude blob must be ONE process-wide `Arc` served to every
        // context — never re-read from disk or re-compiled per world (the
        // dom prelude's blob is ~3.5 MB; a per-world copy is +3.5 MB/tab
        // over a 100-tab soak). `Arc::ptr_eq` on two lookups of the same
        // source proves the sharing; the cache counters prove the second
        // lookup did no I/O.
        let dir = std::env::temp_dir().join(format!("kyvelix-prelude-share-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cache = PreludeCache::with_disk_dir(Some(dir.clone()));

        let rt = Runtime::new().unwrap();
        let mut first = rt.new_context().unwrap();
        let mut second = rt.new_context().unwrap();
        let source = "globalThis.__shared = 'one blob';";

        let a = cache
            .get_or_compile(&mut first, source, "share.js")
            .expect("first compile");
        let b = cache
            .get_or_compile(&mut second, source, "share.js")
            .expect("second lookup");
        assert!(
            Arc::ptr_eq(&a, &b),
            "each context must receive the SAME compiled blob, not a per-context copy"
        );

        // And the blob installs into both contexts from that one copy.
        a.install(&mut first).unwrap();
        b.install(&mut second).unwrap();
        for ctx in [&mut first, &mut second] {
            assert_eq!(
                ctx.eval_value("globalThis.__shared", "check.js")
                    .unwrap()
                    .to_display_string(),
                "one blob"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Runtime memory accounting for the current heap.
    fn memory_used(rt: &Runtime) -> i64 {
        memory_usage(rt).memory_used_size
    }

    /// Full runtime memory accounting snapshot.
    fn memory_usage(rt: &Runtime) -> ffi::JSMemoryUsage {
        let mut usage = ffi::JSMemoryUsage::default();
        // SAFETY: `rt` is live and `usage` is a valid out-pointer.
        unsafe { ffi::JS_ComputeMemoryUsage(rt.raw_rt(), &mut usage) };
        usage
    }

    /// A prelude with the dom prelude's shape: many repeated string
    /// constants (property names) plus function declarations.
    fn string_heavy_prelude(reps: usize) -> String {
        let mut out = String::from("(function(){\n'use strict';\n");
        for i in 0..reps {
            out.push_str(&format!(
                "function __kyF{i}(o) {{ return o.document.createElement('div').setAttribute('class', 'x') && o.window.location.href && o.navigator.userAgent && '{i}'; }}\n"
            ));
        }
        out.push_str("globalThis.__kyDone = true;\n})();\n");
        out
    }

    /// A prelude with the dom prelude's *distinct-string* density: ~22K lines
    /// where nearly every identifier and string literal is unique (the real
    /// dom prelude names hundreds of distinct DOM APIs).
    fn distinct_string_prelude(reps: usize) -> String {
        let mut out = String::from("(function(){\n'use strict';\n");
        for i in 0..reps {
            out.push_str(&format!(
                "function __kyApi{i}(o) {{ return o.__kyProp{i}__{i} && o['__kyAttr{i}__{i}'] && o.__kyMethod{i}('__kyArg{i}__{i}') && \"__kyLit{i}__{i}\"; }}\n"
            ));
        }
        out.push_str("globalThis.__kyDone = true;\n})();\n");
        out
    }

    #[test]
    fn bytecode_install_costs_no_more_per_world_than_direct_eval() {
        // The 100-tab soak budget (≤2 GB) is a per-world memory budget, so
        // the Phase-4 path must not cost more heap per context than the
        // direct-eval path it replaces.
        let source = string_heavy_prelude(400);

        // Baseline: one runtime, N contexts, direct eval.
        let rt_eval = Runtime::new().unwrap();
        let probe = rt_eval.new_context().unwrap();
        let base_eval = memory_used(&rt_eval);
        let mut worlds_eval = Vec::new();
        for _ in 0..8 {
            let mut ctx = rt_eval.new_context().unwrap();
            ctx.eval_value(&source, "prelude.js").unwrap();
            worlds_eval.push(ctx);
        }
        let per_world_eval = (memory_used(&rt_eval) - base_eval) / worlds_eval.len() as i64;
        drop(worlds_eval);
        drop(probe);

        // Phase-4 path: same runtime shape, bytecode install.
        let rt_bc = Runtime::new().unwrap();
        let mut compiler = rt_bc.new_context().unwrap();
        let bytecode = PreludeBytecode::compile(&mut compiler, &source, "prelude.js").unwrap();
        drop(compiler);
        let base_bc = memory_used(&rt_bc);
        let mut worlds_bc = Vec::new();
        for _ in 0..8 {
            let mut ctx = rt_bc.new_context().unwrap();
            bytecode.install(&mut ctx).unwrap();
            worlds_bc.push(ctx);
        }
        let per_world_bc = (memory_used(&rt_bc) - base_bc) / worlds_bc.len() as i64;

        eprintln!(
            "[phase4-memory] per-world heap: direct_eval={per_world_eval} B, bytecode={per_world_bc} B, ratio={:.3}",
            per_world_bc as f64 / per_world_eval as f64
        );
        assert!(
            per_world_bc <= per_world_eval + (per_world_eval / 20),
            "bytecode install costs {per_world_bc} B/world vs {per_world_eval} B/world for direct eval"
        );
    }

    #[test]
    fn memory_breakdown_large_prelude() {
        // Diagnostic: WHERE does the per-world heap go, for a prelude the
        // size of the real dom prelude? Prints the JSMemoryUsage split so a
        // regression in any one bucket (atoms, strings, bytecode, objects)
        // is attributable. Run with `--nocapture`.
        let source = distinct_string_prelude(6000);
        eprintln!("[phase4-memory] prelude: {} bytes", source.len());

        let rt_eval = Runtime::new().unwrap();
        let base_eval = memory_usage(&rt_eval);
        let mut worlds = Vec::new();
        for _ in 0..4 {
            let mut ctx = rt_eval.new_context().unwrap();
            ctx.eval_value(&source, "prelude.js").unwrap();
            worlds.push(ctx);
        }
        let used_eval = memory_usage(&rt_eval);
        drop(worlds);

        let rt_bc = Runtime::new().unwrap();
        let mut compiler = rt_bc.new_context().unwrap();
        let bytecode = PreludeBytecode::compile(&mut compiler, &source, "prelude.js").unwrap();
        eprintln!("[phase4-memory] bytecode blob: {} bytes", bytecode.bytecode_len());
        drop(compiler);
        let base_bc = memory_usage(&rt_bc);
        let mut worlds = Vec::new();
        for _ in 0..4 {
            let mut ctx = rt_bc.new_context().unwrap();
            bytecode.install(&mut ctx).unwrap();
            worlds.push(ctx);
        }
        let used_bc = memory_usage(&rt_bc);

        let d = |a: i64, b: i64| (a - b) / 4;
        eprintln!(
            "[phase4-memory] per-world delta (bytecode - eval):\n  \
             memory_used={} malloc_size={}\n  \
             atom_count={} atom_size={}\n  \
             str_count={} str_size={}\n  \
             obj_count={} obj_size={}\n  \
             js_func_count={} js_func_size={} js_func_code_size={}\n  \
             binary_object_count={} binary_object_size={}",
            d(used_bc.memory_used_size, base_bc.memory_used_size) - d(used_eval.memory_used_size, base_eval.memory_used_size),
            d(used_bc.malloc_size, base_bc.malloc_size) - d(used_eval.malloc_size, base_eval.malloc_size),
            d(used_bc.atom_count, base_bc.atom_count) - d(used_eval.atom_count, base_eval.atom_count),
            d(used_bc.atom_size, base_bc.atom_size) - d(used_eval.atom_size, base_eval.atom_size),
            d(used_bc.str_count, base_bc.str_count) - d(used_eval.str_count, base_eval.str_count),
            d(used_bc.str_size, base_bc.str_size) - d(used_eval.str_size, base_eval.str_size),
            d(used_bc.obj_count, base_bc.obj_count) - d(used_eval.obj_count, base_eval.obj_count),
            d(used_bc.obj_size, base_bc.obj_size) - d(used_eval.obj_size, base_eval.obj_size),
            d(used_bc.js_func_count, base_bc.js_func_count) - d(used_eval.js_func_count, base_eval.js_func_count),
            d(used_bc.js_func_size, base_bc.js_func_size) - d(used_eval.js_func_size, base_eval.js_func_size),
            d(used_bc.js_func_code_size, base_bc.js_func_code_size) - d(used_eval.js_func_code_size, base_eval.js_func_code_size),
            d(used_bc.binary_object_count, base_bc.binary_object_count) - d(used_eval.binary_object_count, base_eval.binary_object_count),
            d(used_bc.binary_object_size, base_bc.binary_object_size) - d(used_eval.binary_object_size, base_eval.binary_object_size),
        );
    }
}
