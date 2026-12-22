//! KYVELIX-W172A — build-time baked artifacts for the AOT backend.
//!
//! W88B's tier 1 ("baked blob (true AOT)") described the shape a real AOT
//! engine ships: *the code cache is an artifact, not a boot cost*. Until now
//! the only way to reach that tier was [`AotEngine::install_baked`], which
//! needs a **caller that already holds the blob bytes** — i.e. an in-process
//! producer (a measurement harness, a test). A production boot has no such
//! caller: the artifact has to be found, verified and registered by the
//! engine itself.
//!
//! This module closes that gap in two halves:
//!
//! **1. The bake (build step).** [`bake_blob`] compiles a prelude source
//! through the seam and writes a **baked artifact** file — the build-step
//! entry point (`build.rs`, a `cargo run --bin` step, a Makefile rule). The
//! artifact is the `KYAOT` family format with one addition: the **source is
//! embedded** (see below), so the file is self-describing.
//!
//! **2. The load (engine init).** `KYVELIX_AOT_BAKED_BLOB=<path>` names a
//! baked artifact. [`AotEngine::new`](super::AotEngine::new) loads it once
//! per process ([`load_env_baked_blob`]): the file is verified field by
//! field and registered in the tier-1 baked registry
//! ([`AotPreludeStore::register_baked`](super::AotPreludeStore::register_baked)),
//! so every later world installs it from bytecode through
//! [`AotEngine::install_prelude_chain`](super::AotEngine::install_prelude_chain)
//! with zero compile and zero hashing. **Fail closed**: an unreadable,
//! truncated, tampered or foreign file is a warning and a no-op — the boot
//! continues down the chain (store → direct) exactly as it would without
//! the variable, so a bad artifact can only ever cost time, never
//! correctness.
//!
//! ## Why the source travels with the blob
//!
//! The disk-cache `KYAOT` header carries the source *key* (a hash), its
//! length and the bytecode — but not the source *bytes*. That is enough
//! there, because the caller supplies the source and the file is looked up
//! by the key derived from it. A baked artifact is the opposite: the file
//! is the only input, and the baked registry is keyed by the source string
//! (identity is a `(len, bytes)` compare —
//! [`same_source`](super::same_source)). So the
//! artifact appends a trailer holding the source itself:
//!
//! ```text
//! [0..8)     magic          KYAOT\x01\x00\x00        (shared with the disk cache)
//! [8..24)    key hash       PreludeKey::of(source)    (engine version + len + bytes)
//! [24..32)   source_len     source.len()
//! [32..40)   bytecode_len   blob.len()
//! [40..48)   checksum       FNV-1a over the bytecode (shared helper)
//! [48..52)   filename_len   filename.len()
//! [52..)     filename       UTF-8 (surfaces in stack traces)
//! [..)       bytecode       the JS_WriteObject blob
//! [..)       source_len     source.len()              <- trailer: the source
//! [..)       source         the source bytes
//! [..)       artifact_sum   FNV-1a over every preceding byte
//! ```
//!
//! Verification on load re-derives the key **from the embedded source** and
//! compares it to the header, so a file can only ever be served for the
//! exact source it was baked for — the same content-addressed guarantee the
//! disk tier makes, reached from the other side. The trailing artifact
//! checksum covers the trailer (the header checksum only covers the
//! bytecode), so a flipped source byte is corruption, not a silent
//! re-identity.
//!
//! The install-time identity check is then the ordinary one: the registry
//! entry is registered under the embedded source, and `baked_lookup` serves
//! it only for an exact `(len, bytes)` match. A world asking for a
//! **different** source never sees this artifact — it falls through to the
//! next tier (store → direct), which is the behaviour-neutrality guarantee
//! the whole chain makes.
//!
//! ## What this module deliberately does not do
//!
//! It does not publish the loaded artifact to the on-disk cache: the
//! artifact is already a file the operator placed, and duplicating it into
//! the cache directory is the disk tier's business (a clean
//! `install_baked` still publishes there, unchanged). It also does not
//! *install* anything at load time — registration is all; the first world
//! that asks for the source pays the install, and a blob that cannot be
//! installed is evicted by the existing fail-closed path.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use crate::backends::quickjs::QuickJsEngine;
use crate::engine::{JsEngine, JsRuntimeHandle, RuntimeOptions};
use crate::prelude_disk::{
    blob_checksum, DISK_HEADER_LEN, DISK_MAGIC, MAX_BLOB_BYTES, MAX_FILENAME_BYTES,
};
use crate::snapshot::{self, PreludeBytecode as QuickJsPreludeBytecode, PreludeKey};

use super::{aot_debug, AotPreludeStore};

/// Environment variable naming a build-time baked artifact.
///
/// `0` or an empty value disables the tier (the shared `KYVELIX_*` "off"
/// convention), exactly like `KYVELIX_AOT_SHARED_RUNTIME=0`.
pub const BAKED_BLOB_ENV: &str = "KYVELIX_AOT_BAKED_BLOB";

/// Sanity bound on the embedded source (the real dom prelude is ~3.5 MB).
/// A larger declared length is treated as corruption, never allocated.
const MAX_SOURCE_BYTES: u64 = 64 * 1024 * 1024;

/// Fixed-size part of the source trailer: `source_len(8) + artifact_sum(8)`.
const TRAILER_FIXED: usize = 16;

/// Filename used when [`bake_blob`] cannot derive one from the output path.
const DEFAULT_FILENAME: &str = "baked.js";

// ---------------------------------------------------------------------------
// Bake (build step)
// ---------------------------------------------------------------------------

/// What a bake produced — build-step diagnostics (and the roundtrip test's
/// assertion surface).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BakedArtifact {
    /// The file written.
    pub path: PathBuf,
    /// Filename embedded in the blob (surfaces in stack traces).
    pub filename: String,
    /// Serialized bytecode length in bytes.
    pub bytecode_len: usize,
    /// Source length in bytes.
    pub source_len: usize,
    /// Total artifact size on disk.
    pub artifact_len: usize,
}

/// Compile `source` and write a baked artifact to `out_path`.
///
/// The build-step entry point: a `build.rs`, a `cargo run --bin` step or a
/// Makefile rule calls this once per prelude and ships the file next to the
/// binary; the engine then finds it through `KYVELIX_AOT_BAKED_BLOB` at
/// init. The embedded filename is derived from the output path's file stem
/// (`dom-prelude.kyaot` → `dom-prelude.js`) so stack traces stay
/// meaningful; use [`bake_blob_with_filename`] to choose it explicitly.
///
/// The artifact is read back and verified before returning, so a broken
/// bake fails the build step instead of a later boot.
pub fn bake_blob(source: &str, out_path: &Path) -> Result<BakedArtifact, String> {
    let filename = derived_filename(out_path);
    bake_blob_with_filename(source, &filename, out_path)
}

/// [`bake_blob`] with an explicit embedded filename.
pub fn bake_blob_with_filename(
    source: &str,
    filename: &str,
    out_path: &Path,
) -> Result<BakedArtifact, String> {
    // Compile through the seam with the plain QuickJS engine: baking needs a
    // compiler context and nothing else. (Not `AotEngine::new()` — that
    // would also run the env-artifact load, a surprising side effect for a
    // build step.)
    let engine = QuickJsEngine;
    let rt = engine
        .new_runtime(RuntimeOptions::default())
        .map_err(|e| format!("bake: runtime: {e}"))?;
    let mut ctx = rt
        .new_context()
        .map_err(|e| format!("bake: context: {e}"))?;
    let blob = snapshot::compile_for_handle(&mut ctx, source, filename)
        .ok_or_else(|| "bake: compile failed (no native QuickJS context through the seam)".to_string())?;
    let artifact = write_baked_blob(out_path, source, filename, blob.as_bytes())?;
    // Fail the build step on an artifact that does not verify: the load
    // path would ignore it, and a silently ignored artifact is a boot that
    // quietly pays the compile it was meant to skip.
    let raw = std::fs::read(&artifact.path)
        .map_err(|e| format!("bake: read back {}: {e}", artifact.path.display()))?;
    let (loaded_source, loaded_blob) = parse(&raw)
        .ok_or_else(|| "bake: the written artifact failed verification".to_string())?;
    if loaded_source != source || loaded_blob.as_bytes() != blob.as_bytes() {
        return Err("bake: the written artifact does not round-trip".to_string());
    }
    Ok(artifact)
}

/// Derive the embedded filename from the output path's file stem.
fn derived_filename(out_path: &Path) -> String {
    out_path
        .file_stem()
        .map(|stem| format!("{}.js", stem.to_string_lossy()))
        .unwrap_or_else(|| DEFAULT_FILENAME.to_string())
}

/// Serialize and atomically publish a baked artifact.
fn write_baked_blob(
    out_path: &Path,
    source: &str,
    filename: &str,
    bytecode: &[u8],
) -> Result<BakedArtifact, String> {
    let bytes = encode(source, filename, bytecode);
    if let Some(parent) = out_path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("bake: create {}: {e}", parent.display()))?;
        }
    }
    // A sibling temp file plus rename: a concurrent boot never observes a
    // partial artifact (the same discipline as the disk cache's publish).
    let tmp = tmp_path(out_path);
    if let Err(e) = std::fs::write(&tmp, &bytes) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("bake: write {}: {e}", tmp.display()));
    }
    if let Err(e) = std::fs::rename(&tmp, out_path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("bake: rename to {}: {e}", out_path.display()));
    }
    Ok(BakedArtifact {
        path: out_path.to_path_buf(),
        filename: filename.to_string(),
        bytecode_len: bytecode.len(),
        source_len: source.len(),
        artifact_len: bytes.len(),
    })
}

/// The artifact's temp-file path (a sibling, so the rename stays on one
/// filesystem).
fn tmp_path(out_path: &Path) -> PathBuf {
    let mut name = out_path.as_os_str().to_os_string();
    name.push(format!(".{}.tmp", std::process::id()));
    PathBuf::from(name)
}

/// Serialize a baked artifact (layout in the module docs).
fn encode(source: &str, filename: &str, bytecode: &[u8]) -> Vec<u8> {
    let key = PreludeKey::of(source);
    let mut buf = Vec::with_capacity(
        DISK_HEADER_LEN + filename.len() + bytecode.len() + source.len() + TRAILER_FIXED,
    );
    buf.extend_from_slice(DISK_MAGIC);
    buf.extend_from_slice(&key.hash());
    buf.extend_from_slice(&key.source_len().to_le_bytes());
    buf.extend_from_slice(&(bytecode.len() as u64).to_le_bytes());
    buf.extend_from_slice(&blob_checksum(bytecode).to_le_bytes());
    buf.extend_from_slice(&(filename.len() as u32).to_le_bytes());
    buf.extend_from_slice(filename.as_bytes());
    buf.extend_from_slice(bytecode);
    // Trailer: the source itself, then one checksum over everything before
    // it (the header checksum only covers the bytecode).
    buf.extend_from_slice(&(source.len() as u64).to_le_bytes());
    buf.extend_from_slice(source.as_bytes());
    buf.extend_from_slice(&blob_checksum(&buf).to_le_bytes());
    buf
}

// ---------------------------------------------------------------------------
// Load (engine init)
// ---------------------------------------------------------------------------

/// A verified baked artifact loaded from disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedBaked {
    /// Length of the source recovered from the file.
    pub source_len: usize,
    /// Filename embedded in the blob.
    pub filename: String,
    /// Serialized bytecode length in bytes.
    pub bytecode_len: usize,
}

/// Load + verify the artifact at `path` and register it in the tier-1
/// baked registry.
///
/// The source is recovered from the file, so the caller needs nothing but
/// the path. Fail-closed: every problem is an `Err` (the caller warns and
/// carries on) and nothing is registered — a blob that was not verified
/// never reaches the registry, and a verified one is registered under the
/// source it was baked for.
pub fn load_baked_blob_from(path: &Path) -> Result<LoadedBaked, String> {
    let raw = std::fs::read(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    let (source, blob) = parse(&raw).ok_or_else(|| {
        format!(
            "{} is not a valid baked artifact (expected the KYAOT format with an \
             embedded source — a disk-cache entry is not a baked artifact)",
            path.display()
        )
    })?;
    let loaded = LoadedBaked {
        source_len: source.len(),
        filename: blob.filename().to_string(),
        bytecode_len: blob.bytecode_len(),
    };
    AotPreludeStore::shared().register_baked(&source, Arc::new(blob));
    Ok(loaded)
}

/// Verify and rebuild `(source, blob)` from raw artifact bytes. `None` on
/// ANY mismatch — the caller treats that as an unusable artifact.
///
/// QuickJS bytecode is not a safe input format, so nothing unverified ever
/// reaches `JS_ReadObject`: the magic, every length, both checksums and the
/// content-addressed identity (the key re-derived from the embedded source)
/// are all re-checked here.
fn parse(raw: &[u8]) -> Option<(String, QuickJsPreludeBytecode)> {
    if raw.len() < DISK_HEADER_LEN + TRAILER_FIXED || &raw[..8] != DISK_MAGIC {
        return None;
    }
    let key_hash: [u8; 16] = raw[8..24].try_into().ok()?;
    let source_len = u64::from_le_bytes(raw[24..32].try_into().ok()?);
    let bytecode_len = u64::from_le_bytes(raw[32..40].try_into().ok()?);
    let checksum = u64::from_le_bytes(raw[40..48].try_into().ok()?);
    let filename_len = u32::from_le_bytes(raw[48..52].try_into().ok()?) as usize;
    if bytecode_len > MAX_BLOB_BYTES || filename_len > MAX_FILENAME_BYTES || source_len > MAX_SOURCE_BYTES
    {
        return None;
    }
    // Exact total length: header + filename + bytecode + trailer. Checked
    // arithmetic so a lying length can never wrap.
    let expected = (DISK_HEADER_LEN as u64)
        .checked_add(filename_len as u64)?
        .checked_add(bytecode_len)?
        .checked_add(8)?
        .checked_add(source_len)?
        .checked_add(8)?;
    if raw.len() as u64 != expected {
        return None;
    }
    // Artifact checksum over every byte before the trailing field.
    let sum = u64::from_le_bytes(raw[raw.len() - 8..].try_into().ok()?);
    if blob_checksum(&raw[..raw.len() - 8]) != sum {
        return None;
    }
    let filename =
        String::from_utf8(raw[DISK_HEADER_LEN..DISK_HEADER_LEN + filename_len].to_vec()).ok()?;
    let bc_start = DISK_HEADER_LEN + filename_len;
    let bytecode = &raw[bc_start..bc_start + bytecode_len as usize];
    if blob_checksum(bytecode) != checksum {
        return None;
    }
    let src_start = bc_start + bytecode_len as usize + 8;
    let source = std::str::from_utf8(&raw[src_start..src_start + source_len as usize])
        .ok()?
        .to_string();
    // Content-addressed identity, reached from the file's side: the
    // embedded source must hash to the header key, so the artifact can only
    // ever be registered for the source it was baked for.
    let key = PreludeKey::of(&source);
    if key.hash() != key_hash || key.source_len() != source_len {
        return None;
    }
    Some((
        source,
        QuickJsPreludeBytecode::from_bytes(key, bytecode.to_vec(), filename),
    ))
}

/// Resolve `KYVELIX_AOT_BAKED_BLOB` to a path.
///
/// Pure on purpose: the environment is read once per process (a
/// `OnceLock`), so both branches are unit-testable through this function
/// rather than by mutating the process environment — the same discipline as
/// [`resolve_shared_world_runtime`](super::resolve_shared_world_runtime).
pub fn resolve_baked_blob_path(value: Option<&OsStr>) -> Option<PathBuf> {
    match value {
        // Explicitly set: `0`/empty is the shared "off" convention.
        Some(v) if v.is_empty() || v == "0" => None,
        Some(v) => Some(PathBuf::from(v)),
        None => None,
    }
}

/// `KYVELIX_AOT_BAKED_BLOB` overrides the baked tier (see
/// [`resolve_baked_blob_path`]). Read once per process.
fn baked_blob_path() -> Option<PathBuf> {
    static PATH: OnceLock<Option<PathBuf>> = OnceLock::new();
    PATH.get_or_init(|| resolve_baked_blob_path(std::env::var_os(BAKED_BLOB_ENV).as_deref()))
        .clone()
}

/// Load the artifact named by `KYVELIX_AOT_BAKED_BLOB` into the tier-1
/// baked registry — **once per process**, from [`AotEngine::new`].
///
/// Fail closed, never fatal: a missing, unreadable, corrupt or foreign
/// artifact is a warning and a no-op, and the boot continues down the
/// ordinary chain. The cache can only ever make a boot faster.
pub fn load_env_baked_blob() {
    static LOADED: OnceLock<()> = OnceLock::new();
    LOADED.get_or_init(|| {
        let Some(path) = baked_blob_path() else {
            return;
        };
        match load_baked_blob_from(&path) {
            Ok(loaded) => aot_debug(&format!(
                "baked artifact loaded path={} source_len={} bytecode_len={} filename={}",
                path.display(),
                loaded.source_len,
                loaded.bytecode_len,
                loaded.filename
            )),
            Err(e) => tracing::warn!(
                path = %path.display(),
                error = %e,
                "KYVELIX_AOT_BAKED_BLOB ignored (fail-closed): the prelude chain continues \
                 without the baked tier"
            ),
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backends::aot::AotEngine;
    use crate::engine::InstallMode;

    /// A fresh, empty directory (never inside the repo).
    fn tmp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("kyvelix-aot-baked-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    /// A per-target engine: the baked tests must not depend on the
    /// process-wide shared runtime's state.
    fn per_target_engine() -> AotEngine {
        AotEngine::with_shared_world_runtime(false)
    }

    /// A source no other test in this process bakes or compiles: the store
    /// is process-wide, so identities must stay distinct.
    fn probe(tag: &str) -> String {
        format!("globalThis.__aot_baked_{tag} = '{tag}';")
    }

    #[test]
    fn bake_load_install_roundtrip() {
        // The whole point of the wave: a build step bakes, engine init
        // loads, and every later world installs from bytecode with zero
        // compile and zero hashing.
        let dir = tmp_dir("roundtrip");
        let path = dir.join("probe.kyaot");
        let source = probe("roundtrip");

        let baked = bake_blob(&source, &path).expect("bake");
        assert!(path.exists(), "the artifact must be written");
        assert_eq!(baked.source_len, source.len());
        assert_eq!(baked.filename, "probe.js", "derived from the file stem");
        assert!(baked.bytecode_len > 0);
        assert_eq!(baked.artifact_len, std::fs::metadata(&path).unwrap().len() as usize);
        // The artifact is the KYAOT family format.
        let raw = std::fs::read(&path).unwrap();
        assert_eq!(&raw[..8], DISK_MAGIC);

        // Engine init: load + verify + register.
        let loaded = load_baked_blob_from(&path).expect("load");
        assert_eq!(loaded.source_len, source.len());
        assert_eq!(loaded.filename, "probe.js");
        assert_eq!(loaded.bytecode_len, baked.bytecode_len);
        assert!(
            AotEngine::store().baked_lookup(&source).is_some(),
            "the artifact must be registered in the tier-1 registry"
        );

        // The chain serves tier 1: no compile, no store traffic.
        let engine = per_target_engine();
        let rt = engine.new_runtime(RuntimeOptions::default()).unwrap();
        let mut ctx = rt.new_context().unwrap();
        let warms_before = AotEngine::stats().warms;
        let baked_before = AotEngine::stats().baked_installs;
        let mode = engine
            .install_prelude_chain(&mut ctx, &source, "probe.js")
            .expect("chain");
        assert_eq!(mode, InstallMode::Bytecode);
        assert_eq!(AotEngine::stats().warms, warms_before, "tier 1 must not compile");
        assert_eq!(AotEngine::stats().baked_installs, baked_before + 1);

        // And the world is the one the source describes (behaviour-neutral).
        let mut reference = rt.new_context().unwrap();
        reference.eval_and_run_jobs(&source, "probe.js").unwrap();
        let got = ctx
            .eval("globalThis.__aot_baked_roundtrip", "check.js")
            .unwrap();
        let want = reference
            .eval("globalThis.__aot_baked_roundtrip", "check.js")
            .unwrap();
        assert_eq!(got.to_display_string(), want.to_display_string());
        assert_eq!(got.to_display_string(), "roundtrip");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupt_artifact_is_ignored_and_the_chain_is_unchanged() {
        // Fail closed at init: garbage, truncation, a flipped payload byte
        // and a flipped source byte are all warnings and no-ops — nothing is
        // registered, and the boot takes the ordinary chain (tier 2
        // compiles once) with the world built exactly as before.
        let dir = tmp_dir("corrupt");
        let path = dir.join("probe.kyaot");
        let source = probe("corrupt");
        let good = bake_blob(&source, &path).expect("bake");
        let raw = std::fs::read(&path).unwrap();

        let cases: Vec<(&str, Vec<u8>)> = vec![
            ("garbage", b"not a baked artifact at all".to_vec()),
            ("empty", Vec::new()),
            ("truncated", raw[..raw.len() / 2].to_vec()),
            ("header_only", raw[..DISK_HEADER_LEN].to_vec()),
            ("bad_magic", {
                let mut v = raw.clone();
                v[0] ^= 0xFF;
                v
            }),
            ("flipped_bytecode", {
                // A payload byte: the header checksum must catch it.
                let mut v = raw.clone();
                let mid = DISK_HEADER_LEN + good.filename.len() + 8;
                v[mid] ^= 0xFF;
                v
            }),
            ("flipped_source", {
                // A source byte in the trailer: the artifact checksum and
                // the re-derived key must catch it.
                let mut v = raw.clone();
                let last_source = v.len() - 9;
                v[last_source] ^= 0xFF;
                v
            }),
            ("lying_length", {
                let mut v = raw.clone();
                v[32] ^= 0xFF; // bytecode_len low byte
                v
            }),
        ];
        for (label, bytes) in cases {
            std::fs::write(&path, &bytes).unwrap();
            assert!(
                load_baked_blob_from(&path).is_err(),
                "{label}: must fail closed"
            );
            assert!(
                AotEngine::store().baked_lookup(&source).is_none(),
                "{label}: nothing may be registered"
            );
            // The chain is unchanged: tier 2 compiles once and installs
            // bytecode, and the world is the source's world.
            let engine = per_target_engine();
            let rt = engine.new_runtime(RuntimeOptions::default()).unwrap();
            let mut ctx = rt.new_context().unwrap();
            let mode = engine
                .install_prelude_chain(&mut ctx, &source, "probe.js")
                .expect("chain");
            assert_eq!(mode, InstallMode::Bytecode, "{label}");
            assert_eq!(
                ctx.eval("globalThis.__aot_baked_corrupt", "check.js")
                    .unwrap()
                    .to_json(),
                serde_json::json!("corrupt"),
                "{label}: the world must be built from source"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_disk_cache_entry_is_not_a_baked_artifact() {
        // The two formats are siblings, not the same file: a disk-cache
        // KYAOT entry has no embedded source, so the baked loader must
        // reject it (with a diagnostic that says why) rather than guess a
        // source for it.
        let dir = tmp_dir("disk-entry");
        let cache_dir = dir.join("cache");
        std::fs::create_dir_all(&cache_dir).unwrap();
        let source = probe("disk_entry");
        let cache = crate::backends::aot::AotDiskCache::with_dir(Some(cache_dir));
        let blob = QuickJsPreludeBytecode::from_bytes(
            PreludeKey::of(&source),
            vec![1, 2, 3, 4, 5, 6, 7, 8],
            "probe.js",
        );
        assert!(cache.store(&source, &blob));
        let path = cache.path_for(&source).expect("path");
        let err = load_baked_blob_from(&path).expect_err("must be rejected");
        assert!(
            err.contains("not a valid baked artifact"),
            "the error must name the problem: {err}"
        );
        assert!(AotEngine::store().baked_lookup(&source).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_mismatched_source_falls_through_to_the_next_tier() {
        // Install-time identity: the artifact is registered under the
        // source it was baked for, and a world asking for a DIFFERENT
        // source never sees it — it falls through to tier 2 (compile once)
        // and still gets its own world.
        let dir = tmp_dir("mismatch");
        let path = dir.join("probe.kyaot");
        let baked_source = probe("mismatch_baked");
        let other_source = probe("mismatch_other");
        bake_blob(&baked_source, &path).expect("bake");
        load_baked_blob_from(&path).expect("load");
        assert!(AotEngine::store().baked_lookup(&baked_source).is_some());
        assert!(
            AotEngine::store().baked_lookup(&other_source).is_none(),
            "the registry must not serve a source it was not baked for"
        );

        let engine = per_target_engine();
        let rt = engine.new_runtime(RuntimeOptions::default()).unwrap();
        let warms_before = AotEngine::stats().warms;
        let baked_before = AotEngine::stats().baked_installs;

        // The other source: tier 1 misses, tier 2 compiles.
        let mut ctx = rt.new_context().unwrap();
        let mode = engine
            .install_prelude_chain(&mut ctx, &other_source, "probe.js")
            .expect("chain");
        assert_eq!(mode, InstallMode::Bytecode);
        assert_eq!(AotEngine::stats().warms, warms_before + 1, "tier 2 compiles");
        assert_eq!(
            AotEngine::stats().baked_installs,
            baked_before,
            "the baked tier must not serve a foreign source"
        );
        assert_eq!(
            ctx.eval("globalThis.__aot_baked_mismatch_other", "check.js")
                .unwrap()
                .to_json(),
            serde_json::json!("mismatch_other")
        );

        // The baked source: tier 1, no compile.
        let mut ctx2 = rt.new_context().unwrap();
        let mode = engine
            .install_prelude_chain(&mut ctx2, &baked_source, "probe.js")
            .expect("chain");
        assert_eq!(mode, InstallMode::Bytecode);
        assert_eq!(AotEngine::stats().warms, warms_before + 1, "tier 1 must not compile");
        assert_eq!(AotEngine::stats().baked_installs, baked_before + 1);
        assert_eq!(
            ctx2.eval("globalThis.__aot_baked_mismatch_baked", "check.js")
                .unwrap()
                .to_json(),
            serde_json::json!("mismatch_baked")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolver_off_convention_and_explicit_path() {
        // Pure logic: the env is read once per process, so both branches
        // are only unit-testable through the resolver (no env mutation).
        assert!(resolve_baked_blob_path(None).is_none(), "unset means off");
        assert!(resolve_baked_blob_path(Some(OsStr::new("0"))).is_none());
        assert!(resolve_baked_blob_path(Some(OsStr::new(""))).is_none());
        let path = PathBuf::from("/tmp/artifacts/dom-prelude.kyaot");
        assert_eq!(resolve_baked_blob_path(Some(path.as_os_str())), Some(path));
    }

    #[test]
    fn env_unset_leaves_the_baked_tier_untouched() {
        // The "unchanged behaviour" guarantee: with no artifact named, the
        // loader registers nothing and the chain is exactly what it was.
        // The expectation is computed through the same resolver the loader
        // uses, so the assertion holds whatever the process environment.
        let named = baked_blob_path();
        let before = AotEngine::baked_footprint().0;
        load_env_baked_blob();
        if named.is_none() {
            assert_eq!(
                AotEngine::baked_footprint().0,
                before,
                "no artifact named means nothing registered"
            );
        }
        // And a fresh engine boots (the init hook runs) without disturbing
        // the registry either.
        let before = AotEngine::baked_footprint().0;
        let _engine = AotEngine::new();
        if named.is_none() {
            assert_eq!(AotEngine::baked_footprint().0, before);
        }
    }

    #[test]
    fn a_missing_file_is_a_warning_not_a_panic() {
        // The common operator mistake (a stale path in a deploy script):
        // the boot continues down the chain.
        let dir = tmp_dir("missing");
        let path = dir.join("does-not-exist.kyaot");
        let err = load_baked_blob_from(&path).expect_err("must fail closed");
        assert!(err.contains("read "), "the error must name the read: {err}");
        assert!(AotEngine::store().baked_lookup("globalThis.__aot_baked_missing = 1;").is_none());
    }
}