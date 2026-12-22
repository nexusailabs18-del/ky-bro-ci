//! KYVELIX-W136A (N4) — content-addressed on-disk cache for AOT prelude blobs.
//!
//! W118A's next-phase recommendation N4: *"the AOT store is memory-only by
//! design; when the production format lands, give it its own on-disk cache
//! (do NOT reuse the QuickJS disk format — different engine, different
//! blob)"*. This module is that cache: a compiled prelude is published once
//! and every later **boot** (cold memory) loads it from disk instead of
//! paying the full parse+compile again.
//!
//! ## One shared format, two namespaces (KYVELIX-W167A)
//!
//! W118A's note said *"do NOT reuse the QuickJS disk format"* while the AOT
//! engine was expected to ship its own V8-frontend blob. Both tiers now
//! store **the same thing**: a `JS_WriteObject` bytecode blob of one
//! prelude source, produced by the same QuickJS machinery and verified the
//! same way. W167A therefore collapsed the two formats onto one — the
//! shared [`PreludeDiskCache`](crate::prelude_disk::PreludeDiskCache)
//! (`KYAOT` magic, the header layout, the FNV-1a checksum, atomic publish,
//! fail-closed load) — and keeps the engines' entries apart with a
//! **file-name namespace** instead of a second format:
//!
//! | backend                     | prefix     | file                                    |
//! | --------------------------- | ---------- | --------------------------------------- |
//! | AOT (`backend-aot`)         | `aot`      | `aot-blob-<key.hex>-<len>.kyaot`        |
//! | QuickJS / Node (default)    | `prelude`  | `prelude-blob-<key.hex>-<len>.kyaot`    |
//!
//! So a shared cache directory can never mix the two engines' blobs, and a
//! format change is still a clean break (the key carries the engine
//! version, so a stale blob simply never resolves). What remains here is
//! the AOT-specific part: the **directory policy** and the thin
//! `&str`-keyed façade the store talks to. The format, the verification
//! and the fail-closed discipline live in `crate::prelude_disk` (which also
//! documents content addressing and the load/store contract).
//!
//! ## Where the cache lives
//!
//! 1. `KYVELIX_CACHE_DIR` (set it to `0` or empty to disable the disk
//!    cache entirely) — `<dir>/kyvelix-aot`.
//! 2. target-dir-adjacent: `$CARGO_TARGET_DIR/kyvelix-aot-cache` when the
//!    process carries that variable.
//! 3. next to the executable (the installed layout) —
//!    `<exe_dir>/kyvelix-aot-cache`, skipped when that location is not
//!    writable.
//! 4. nowhere: the cache stays memory-only (the W118A shape).
//!
//! Unit-test builds resolve to a per-process temp directory instead, so the
//! disk tier is *exercised* by the test suite (not bypassed) while staying
//! hermetic: a blob published by a previous test run can never turn a
//! "compiles exactly once" assertion into a disk hit.

use std::path::PathBuf;
use std::sync::OnceLock;

use crate::prelude_disk::{self, PreludeDiskCache, AOT_PREFIX};
use crate::snapshot::{PreludeBytecode, PreludeKey};

pub use crate::prelude_disk::DiskLoad;

/// Subdirectory under an explicit `KYVELIX_CACHE_DIR`.
const CACHE_SUBDIR: &str = "kyvelix-aot";
/// Directory name for the target-adjacent and exe-adjacent fallbacks.
const CACHE_DIRNAME: &str = "kyvelix-aot-cache";

/// The AOT engine's content-addressed on-disk blob cache.
///
/// Holds no blob itself: every `load` reads the file, verifies it and hands
/// back a fresh `Arc` (the caller promotes it into the process-wide memory
/// store, so at most one copy is live per process).
///
/// A thin façade over the shared [`PreludeDiskCache`]: the format, the
/// verification and the fail-closed discipline are the QuickJS path's
/// (W167A); only the directory policy below is AOT-specific.
pub struct AotDiskCache {
    inner: PreludeDiskCache,
}

impl Default for AotDiskCache {
    fn default() -> Self {
        Self::new()
    }
}

impl AotDiskCache {
    /// A cache whose directory is resolved from the environment on first
    /// use (see the module docs for the resolution order).
    pub fn new() -> Self {
        Self {
            inner: PreludeDiskCache::env(AOT_PREFIX, resolve_dir),
        }
    }

    /// A cache pinned to `dir`; `None` disables the disk tier entirely
    /// (memory-only — the W118A shape).
    ///
    /// Unlike `snapshot::PreludeCache::with_disk_dir`, an explicit `None`
    /// here means *disabled*, not "fall back to the environment": tests pin
    /// a directory to stay hermetic and disable the tier to prove the
    /// memory-only path is unchanged.
    pub fn with_dir(dir: Option<PathBuf>) -> Self {
        Self {
            inner: PreludeDiskCache::pinned(dir, AOT_PREFIX),
        }
    }

    /// The resolved cache directory (`None` when the disk tier is off).
    pub fn dir(&self) -> Option<PathBuf> {
        self.inner.dir()
    }

    /// The file a blob for `source` would live in (diagnostics / tests).
    pub fn path_for(&self, source: &str) -> Option<PathBuf> {
        self.inner.path_for(source)
    }

    /// Load the blob published for `source`, verifying every header field.
    ///
    /// Fail-closed: a missing file is [`DiskLoad::Miss`]; anything that
    /// fails verification is evicted from disk and reported as
    /// [`DiskLoad::Corrupt`] so the caller re-compiles.
    pub fn load(&self, source: &str) -> DiskLoad {
        self.inner.load(&PreludeKey::of(source))
    }

    /// Publish `blob` for `source`. Returns whether a file was written.
    ///
    /// An existing entry is left alone (it verified on load or it would
    /// have been evicted), so a warm cache is never rewritten. The publish
    /// is atomic — a unique temp file plus rename — so a concurrent reader
    /// never observes a partial blob.
    pub fn store(&self, source: &str, blob: &PreludeBytecode) -> bool {
        self.inner.store(&PreludeKey::of(source), blob)
    }
}

/// Resolve the on-disk cache directory (module docs list the order).
fn resolve_dir() -> Option<PathBuf> {
    // 1. Explicit wins; "0"/empty disables the disk cache entirely.
    if let Some(value) = std::env::var_os("KYVELIX_CACHE_DIR") {
        if value == "0" || value.is_empty() {
            return None;
        }
        return Some(PathBuf::from(value).join(CACHE_SUBDIR));
    }
    // 2. Unit-test builds: a per-process temp dir. The disk tier stays
    //    ACTIVE (the suite exercises it) but hermetic — a blob published by
    //    a previous run can never satisfy this run's lookups.
    #[cfg(test)]
    if let Some(dir) = test_dir() {
        return Some(dir);
    }
    // 3. Target-dir-adjacent, when the process carries the variable.
    if let Some(value) = std::env::var_os("CARGO_TARGET_DIR") {
        if !value.is_empty() {
            return Some(PathBuf::from(value).join(CACHE_DIRNAME));
        }
    }
    // 4. Next to the executable (the installed layout), like the QuickJS
    //    prelude cache; skipped when that location is not writable.
    if let Ok(exe) = std::env::current_exe() {
        if let Some(parent) = exe.parent() {
            let candidate = parent.join(CACHE_DIRNAME);
            if candidate.is_dir() || std::fs::create_dir_all(&candidate).is_ok() {
                return Some(candidate);
            }
        }
    }
    None
}

/// The per-process hermetic cache dir used by unit-test builds.
#[cfg(test)]
fn test_dir() -> Option<PathBuf> {
    let dir = std::env::temp_dir().join(format!("kyvelix-aot-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).ok()?;
    Some(dir)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prelude_disk::{DISK_HEADER_LEN, DISK_MAGIC, MAX_BLOB_BYTES};

    /// A fresh, empty pinned directory (never inside the repo).
    fn tmp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("kyvelix-aot-disk-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    /// A blob with arbitrary bytes: the disk layer never interprets them
    /// (it only checksums), so no JS context is needed to test the format.
    fn fake_blob(source: &str, bytes: Vec<u8>) -> PreludeBytecode {
        PreludeBytecode::from_bytes(PreludeKey::of(source), bytes, "probe.js")
    }

    #[test]
    fn disk_roundtrip_write_read() {
        let dir = tmp_dir("roundtrip");
        let cache = AotDiskCache::with_dir(Some(dir.clone()));
        let source = "globalThis.__disk_roundtrip = 1;";
        let blob = fake_blob(source, vec![1, 2, 3, 4, 5, 6, 7, 8]);

        assert!(cache.store(source, &blob), "first publish must write");
        let path = cache.path_for(source).expect("path");
        assert!(path.exists());
        assert!(
            path.to_string_lossy().contains("aot-blob-"),
            "the file must be content-addressed: {path:?}"
        );
        assert!(path.to_string_lossy().ends_with(".kyaot"));

        match cache.load(source) {
            DiskLoad::Hit(loaded) => {
                assert_eq!(loaded.key(), blob.key());
                assert_eq!(loaded.bytecode_len(), blob.bytecode_len());
                assert_eq!(loaded.as_bytes(), blob.as_bytes());
                assert_eq!(loaded.filename(), "probe.js");
            }
            other => panic!("expected a hit, got {other:?}"),
        }
        // A different source never resolves to the same file.
        assert!(matches!(
            cache.load("globalThis.__disk_other = 2;"),
            DiskLoad::Miss
        ));
        assert!(cache.path_for("globalThis.__disk_other = 2;").is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn republish_is_a_noop_and_leaves_no_temp_files() {
        let dir = tmp_dir("republish");
        let cache = AotDiskCache::with_dir(Some(dir.clone()));
        let source = "globalThis.__disk_republish = 1;";
        let blob = fake_blob(source, vec![9, 9, 9]);
        assert!(cache.store(source, &blob));
        assert!(!cache.store(source, &blob), "an existing entry is never rewritten");
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n.contains(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "atomic publish must not leave temp files: {leftovers:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupt_blob_is_evicted_and_reported() {
        let dir = tmp_dir("corrupt");
        let cache = AotDiskCache::with_dir(Some(dir.clone()));
        let source = "globalThis.__disk_corrupt = 1;";
        let blob = fake_blob(source, vec![1, 2, 3, 4]);
        assert!(cache.store(source, &blob));
        let path = cache.path_for(source).expect("path");

        // Garbage in place of the whole file.
        std::fs::write(&path, b"not an aot blob at all").unwrap();
        assert!(matches!(cache.load(source), DiskLoad::Corrupt));
        assert!(!path.exists(), "a corrupt entry must be evicted, never retried");

        // After the eviction the same source is a clean miss (and a fresh
        // publish works again — the cache self-heals).
        assert!(matches!(cache.load(source), DiskLoad::Miss));
        assert!(cache.store(source, &blob));
        assert!(matches!(cache.load(source), DiskLoad::Hit(_)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn truncated_and_tampered_files_fail_closed() {
        let dir = tmp_dir("tamper");
        let cache = AotDiskCache::with_dir(Some(dir.clone()));
        let source = "globalThis.__disk_tamper = 1234;";
        let blob = fake_blob(source, vec![7; 96]);
        assert!(cache.store(source, &blob));
        let path = cache.path_for(source).expect("path");
        let good = std::fs::read(&path).unwrap();

        let cases: Vec<(&str, Vec<u8>)> = vec![
            ("truncated_body", good[..good.len() - 8].to_vec()),
            ("header_only", good[..DISK_HEADER_LEN].to_vec()),
            ("empty", Vec::new()),
            ("bad_magic", {
                let mut v = good.clone();
                v[0] ^= 0xFF;
                v
            }),
            ("tampered_body", {
                let mut v = good.clone();
                let last = v.len() - 1;
                v[last] ^= 0xFF;
                v
            }),
            ("tampered_key", {
                let mut v = good.clone();
                v[10] ^= 0xFF;
                v
            }),
            ("lying_lengths", {
                let mut v = good.clone();
                v[32] ^= 0xFF; // bytecode_len low byte
                v
            }),
        ];
        for (label, bytes) in cases {
            std::fs::write(&path, &bytes).unwrap();
            assert!(
                matches!(cache.load(source), DiskLoad::Corrupt),
                "{label}: must fail closed as corrupt"
            );
            assert!(!path.exists(), "{label}: the bad file must be evicted");
            // Restore for the next case.
            std::fs::write(&path, &good).unwrap();
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_file_is_a_clean_miss() {
        let dir = tmp_dir("miss");
        let cache = AotDiskCache::with_dir(Some(dir.clone()));
        let source = "globalThis.__disk_missing = 1;";
        assert!(matches!(cache.load(source), DiskLoad::Miss));
        // A miss writes nothing (no empty files, no temp files).
        let entries: Vec<_> = std::fs::read_dir(&dir).unwrap().collect();
        assert!(entries.is_empty(), "a miss must not touch the disk");
        // An empty source is a valid identity too: it publishes and loads
        // back like any other (no special case, no panic).
        assert!(cache.store("", &fake_blob("", vec![1])));
        assert!(matches!(cache.load(""), DiskLoad::Hit(_)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn disabled_cache_is_memory_only() {
        let cache = AotDiskCache::with_dir(None);
        assert!(cache.dir().is_none());
        assert!(cache.path_for("globalThis.__x = 1;").is_none());
        assert!(!cache.store("globalThis.__x = 1;", &fake_blob("globalThis.__x = 1;", vec![1])));
        assert!(matches!(cache.load("globalThis.__x = 1;"), DiskLoad::Miss));
    }

    #[test]
    fn oversized_declared_blob_is_rejected() {
        // A header claiming a huge blob must be rejected before any
        // allocation, not trusted.
        let dir = tmp_dir("oversize");
        let cache = AotDiskCache::with_dir(Some(dir.clone()));
        let source = "globalThis.__disk_oversize = 1;";
        let key = PreludeKey::of(source);
        let path = cache.path_for(source).expect("path");
        let mut raw = Vec::new();
        raw.extend_from_slice(DISK_MAGIC);
        raw.extend_from_slice(&key.hash());
        raw.extend_from_slice(&key.source_len().to_le_bytes());
        raw.extend_from_slice(&(MAX_BLOB_BYTES + 1).to_le_bytes());
        raw.extend_from_slice(&0u64.to_le_bytes());
        raw.extend_from_slice(&0u32.to_le_bytes());
        std::fs::write(&path, &raw).unwrap();
        assert!(matches!(cache.load(source), DiskLoad::Corrupt));
        assert!(!path.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_aot_namespace_is_its_own_file() {
        // W167A: the shared format keeps the engines apart by file name.
        // The AOT façade must publish under the `aot` prefix, so a shared
        // cache directory can never serve an AOT blob to the QuickJS path.
        let dir = tmp_dir("namespace");
        let cache = AotDiskCache::with_dir(Some(dir.clone()));
        let source = "globalThis.__aot_ns = 1;";
        assert!(cache.store(source, &fake_blob(source, vec![1, 2])));
        let path = cache.path_for(source).expect("path");
        assert!(path.to_string_lossy().contains("aot-blob-"), "{path:?}");
        assert!(!path.to_string_lossy().contains("prelude-blob-"), "{path:?}");
        assert_eq!(prelude_disk::file_name(prelude_disk::AOT_PREFIX, &PreludeKey::of(source)), path.file_name().unwrap().to_string_lossy().into_owned());
        let _ = std::fs::remove_dir_all(&dir);
    }
}