//! KYVELIX-W167A — the shared content-addressed on-disk prelude-blob cache.
//!
//! W136A (N4) built this cache for the AOT backend (`backends/aot/disk.rs`,
//! `KYAOT` format): a compiled prelude is published once and every later
//! **boot** — cold memory, new process — loads the verified blob from disk
//! instead of paying the full parse+compile again.
//!
//! W167A generalizes it: the same cache now also serves the **default
//! QuickJS prelude path** (`snapshot::PreludeCache`, reached by
//! `QuickJsEngine::compile_prelude` / `install_prelude` and by the Node
//! backend, which runs on the same machinery). A multi-target boot of the
//! production engine therefore skips re-compiling the console / dom /
//! fingerprint preludes after the first boot, exactly like the AOT
//! prototype already did.
//!
//! Measured on the real 3.5 MB dom prelude
//! (`crates/cdp/src/prelude.js`, 10-target boot, release build): the
//! compile pass drops from 195.9 ms to 26.4 ms per boot — see
//! `examples/prelude_disk_bench.rs` and the W167A report.
//!
//! ## One format, two namespaces
//!
//! W118A's N4 note said *"do NOT reuse the QuickJS disk format — different
//! engine, different blob"*. That held while the AOT engine was expected to
//! ship its own V8-frontend blob. Both tiers now store **the same thing**:
//! a `JS_WriteObject` bytecode blob of one prelude source, produced by the
//! same QuickJS machinery and verified the same way — so W167A collapses
//! them onto one format (magic `KYAOT`, the header layout below, FNV-1a
//! checksum, atomic publish, fail-closed load) and keeps the two engines'
//! entries apart with a **file-name namespace** instead of a second format:
//!
//! | backend                     | prefix     | file                                    |
//! | --------------------------- | ---------- | --------------------------------------- |
//! | AOT (`backend-aot`)         | `aot`      | `aot-blob-<key.hex>-<len>.kyaot`        |
//! | QuickJS / Node (default)    | `prelude`  | `prelude-blob-<key.hex>-<len>.kyaot`    |
//!
//! The old QuickJS format (`KYPRE` magic, `prelude-*.kypre`) is gone. A
//! format change is a clean break: the key carries the engine version, so a
//! stale `.kypre` file simply never resolves (and is never read).
//!
//! ## Content addressing
//!
//! A file is named after the identity of the source it was compiled from:
//! `<prefix>-blob-<key.hex()>-<source_len>.kyaot`, where the key is
//! [`PreludeKey::of(source)`] — a deterministic 128-bit hash of (engine
//! version, source length, source bytes). The header repeats the key, the
//! bytecode length, the filename and an FNV-1a checksum of the blob, and
//! every field is re-verified on load, so a file can only ever be served
//! for the exact source it was written for.
//!
//! ## Fail closed, never crash
//!
//! QuickJS bytecode is not a safe input format, so nothing unverified ever
//! reaches `JS_ReadObject`: a blob is handed back only after the magic, the
//! key, the lengths and the checksum all match. Every other outcome is a
//! cache miss — a missing file is a clean [`DiskLoad::Miss`], a corrupt or
//! tampered file is [`DiskLoad::Corrupt`] **and is evicted** (deleted, so no
//! later boot re-reads it), and the caller re-compiles from source. The
//! install path (`snapshot::install_for_handle`) additionally falls back to
//! evaluating the original source if a verified blob still cannot be
//! deserialized, so the disk tier can only ever make a boot faster — never
//! different, never fatal.
//!
//! ## Where the cache lives (the default QuickJS path)
//!
//! 1. `KYVELIX_PRELUDE_CACHE_DIR` (set it to `0` or empty to disable the
//!    disk cache entirely).
//! 2. `KYVELIX_CACHE_DIR` — the shared cache root — `<dir>/kyvelix-prelude`
//!    (`0`/empty disables).
//! 3. target-dir-adjacent: `$CARGO_TARGET_DIR/.kyvelix-cache` — the
//!    **documented default** for dev builds (per-build isolation, never
//!    pollutes `$HOME`, wiped by `cargo clean`).
//! 4. next to the executable (the installed layout) —
//!    `<exe_dir>/kyvelix-prelude-cache`.
//! 5. the user cache directory — `$XDG_CACHE_HOME/kyvelix/prelude-cache`
//!    or `~/.cache/kyvelix/prelude-cache`.
//! 6. nowhere: the cache stays memory-only.
//!
//! Every candidate is accepted only when it is **writable** (the directory
//! is created if needed and probed with a unique empty file): the tier is
//! on by default, but a read-only or unusable location is a silent skip,
//! never an error. `KYVELIX_PRELUDE_DISK_CACHE=0` turns the disk tier off
//! while keeping the in-memory bytecode cache (the narrower sibling of the
//! whole-cache `KYVELIX_PRELUDE_CACHE=0` switch).
//!
//! Unit-test builds resolve to a per-process temp directory instead, so the
//! disk tier is *exercised* by the test suite (not bypassed) while staying
//! hermetic: a blob published by a previous test run can never turn a
//! "compiles exactly once" assertion into a disk hit.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use crate::snapshot::{PreludeBytecode, PreludeKey};

/// Magic + format version of a disk-cache file.
///
/// One magic for both namespaces: the payload is the same kind of blob
/// (QuickJS `JS_WriteObject` bytecode) and the file name carries the
/// backend, so a shared directory can never serve one engine's blob for
/// the other's source.
pub(crate) const DISK_MAGIC: &[u8; 8] = b"KYAOT\x01\x00\x00";
/// `magic(8) + key(16) + source_len(8) + bytecode_len(8) + checksum(8) + filename_len(4)`.
pub(crate) const DISK_HEADER_LEN: usize = 8 + 16 + 8 + 8 + 8 + 4;
/// Sanity bound on a stored blob (the real dom prelude's blob is ~8.6 MB).
/// A larger declared length is treated as corruption, never allocated.
pub(crate) const MAX_BLOB_BYTES: u64 = 512 * 1024 * 1024;
/// Sanity bound on the stored filename.
pub(crate) const MAX_FILENAME_BYTES: usize = 4096;
/// File-name namespace of the default (QuickJS / Node) prelude path.
pub const PRELUDE_PREFIX: &str = "prelude";
/// File-name namespace of the AOT backend's path.
pub const AOT_PREFIX: &str = "aot";
/// Subdirectory under an explicit `KYVELIX_CACHE_DIR` for the prelude path.
const PRELUDE_CACHE_SUBDIR: &str = "kyvelix-prelude";
/// Directory name for the target-adjacent default of the prelude path.
const PRELUDE_TARGET_DIRNAME: &str = ".kyvelix-cache";
/// Directory name for the exe-adjacent fallback of the prelude path.
const PRELUDE_EXE_DIRNAME: &str = "kyvelix-prelude-cache";

/// FNV-1a over the serialized bytecode, stored in the cache-file header.
///
/// QuickJS bytecode is NOT a safe input format — `JS_ReadObject` trusts its
/// input — so a blob is only handed to it after this checksum verifies.
/// That turns truncation, disk corruption and tampering into a cache miss
/// (which re-compiles) instead of undefined behaviour.
///
/// `pub(crate)`: the AOT backend's build-time baked-artifact format
/// (`backends/aot/baked.rs`, KYVELIX-W172A) is the same KYAOT family and
/// verifies its payload with the same checksum — one implementation, one
/// discipline.
pub(crate) fn blob_checksum(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &byte in bytes {
        hash = (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// How a disk lookup resolved (counter attribution in the callers).
///
/// Not `Copy`/`PartialEq`: the hit carries the loaded blob.
#[derive(Debug, Clone)]
pub enum DiskLoad {
    /// A verified blob was loaded; promote it into the memory map.
    Hit(Arc<PreludeBytecode>),
    /// No file for this source — a clean miss, nothing to evict.
    Miss,
    /// A file existed but failed verification; it was evicted.
    Corrupt,
}

/// A content-addressed on-disk blob cache.
///
/// Holds no blob itself: every `load` reads the file, verifies it and hands
/// back a fresh `Arc` (the caller promotes it into its process-wide memory
/// tier, so at most one copy is live per process).
pub struct PreludeDiskCache {
    /// Resolved once per process; `Some(None)` means explicitly disabled.
    dir: OnceLock<Option<PathBuf>>,
    /// `Some(resolver)` resolves the directory from the environment on
    /// first use; `None` pins the tier off (memory-only).
    resolve: Option<fn() -> Option<PathBuf>>,
    /// File-name namespace (`aot` / `prelude`).
    prefix: &'static str,
}

impl PreludeDiskCache {
    /// A cache whose directory is resolved from the environment on first
    /// use (see the module docs for the resolution order).
    pub fn env(prefix: &'static str, resolve: fn() -> Option<PathBuf>) -> Self {
        Self {
            dir: OnceLock::new(),
            resolve: Some(resolve),
            prefix,
        }
    }

    /// A cache pinned to `dir`; `None` disables the disk tier entirely
    /// (memory-only).
    ///
    /// An explicit `None` here means *disabled*, not "fall back to the
    /// environment": tests pin a directory to stay hermetic and disable
    /// the tier to prove the memory-only path is unchanged.
    pub fn pinned(dir: Option<PathBuf>, prefix: &'static str) -> Self {
        let lock = OnceLock::new();
        let _ = lock.set(dir);
        Self {
            dir: lock,
            resolve: None,
            prefix,
        }
    }

    /// The file-name namespace (`aot` / `prelude`).
    pub fn prefix(&self) -> &'static str {
        self.prefix
    }

    /// The resolved cache directory (`None` when the disk tier is off).
    pub fn dir(&self) -> Option<PathBuf> {
        if let Some(resolve) = self.resolve {
            return self.dir.get_or_init(resolve).clone();
        }
        self.dir.get().cloned().flatten()
    }

    /// The file a blob for `source` would live in (diagnostics / tests).
    pub fn path_for(&self, source: &str) -> Option<PathBuf> {
        Some(self.dir()?.join(file_name(self.prefix, &PreludeKey::of(source))))
    }

    /// Load the blob published for `key`, verifying every header field.
    ///
    /// Fail-closed: a missing file is [`DiskLoad::Miss`]; anything that
    /// fails verification is evicted from disk and reported as
    /// [`DiskLoad::Corrupt`] so the caller re-compiles.
    pub fn load(&self, key: &PreludeKey) -> DiskLoad {
        let Some(path) = self.dir().map(|d| d.join(file_name(self.prefix, key))) else {
            return DiskLoad::Miss;
        };
        let Ok(raw) = std::fs::read(&path) else {
            return DiskLoad::Miss;
        };
        match parse(&raw, key) {
            Some(blob) => DiskLoad::Hit(Arc::new(blob)),
            None => {
                // Evict: a corrupt entry must never be re-read by a later
                // boot (the same discipline as the in-memory tiers).
                let _ = std::fs::remove_file(&path);
                DiskLoad::Corrupt
            }
        }
    }

    /// Publish `blob` for `key`. Returns whether a file was written.
    ///
    /// An existing entry is left alone (it verified on load or it would
    /// have been evicted), so a warm cache is never rewritten. The publish
    /// is atomic — a unique temp file plus rename — so a concurrent reader
    /// never observes a partial blob.
    pub fn store(&self, key: &PreludeKey, blob: &PreludeBytecode) -> bool {
        let prefix = self.prefix;
        let Some(dir) = self.dir() else {
            return false;
        };
        let path = dir.join(file_name(self.prefix, key));
        if path.exists() {
            return false;
        }
        let filename = blob.filename().as_bytes();
        let mut buf = Vec::with_capacity(DISK_HEADER_LEN + filename.len() + blob.bytecode_len());
        buf.extend_from_slice(DISK_MAGIC);
        buf.extend_from_slice(&key.hash());
        buf.extend_from_slice(&key.source_len().to_le_bytes());
        buf.extend_from_slice(&(blob.bytecode_len() as u64).to_le_bytes());
        buf.extend_from_slice(&blob_checksum(blob.as_bytes()).to_le_bytes());
        buf.extend_from_slice(&(filename.len() as u32).to_le_bytes());
        buf.extend_from_slice(filename);
        buf.extend_from_slice(blob.as_bytes());
        if std::fs::create_dir_all(&dir).is_err() {
            return false;
        }
        let tmp = dir.join(format!(
            ".{prefix}-blob-{}-{}.tmp",
            std::process::id(),
            key.hex()
        ));
        if std::fs::write(&tmp, &buf).is_ok() && std::fs::rename(&tmp, &path).is_ok() {
            true
        } else {
            let _ = std::fs::remove_file(&tmp);
            false
        }
    }
}

/// Content-addressed file name: the source's key plus its length.
pub(crate) fn file_name(prefix: &str, key: &PreludeKey) -> String {
    format!("{prefix}-blob-{}-{}.kyaot", key.hex(), key.source_len())
}

/// Verify and rebuild a blob from raw file bytes. `None` on ANY mismatch —
/// the caller treats that as corruption and evicts.
fn parse(raw: &[u8], key: &PreludeKey) -> Option<PreludeBytecode> {
    if raw.len() < DISK_HEADER_LEN || &raw[..8] != DISK_MAGIC {
        return None;
    }
    // Content-addressed identity: the file must be the one THIS source
    // hashes to (engine version + length + bytes), not merely well-formed.
    if raw[8..24] != key.hash()[..] {
        return None;
    }
    if u64::from_le_bytes(raw[24..32].try_into().ok()?) != key.source_len() {
        return None;
    }
    let bytecode_len = u64::from_le_bytes(raw[32..40].try_into().ok()?);
    let checksum = u64::from_le_bytes(raw[40..48].try_into().ok()?);
    let filename_len = u32::from_le_bytes(raw[48..52].try_into().ok()?) as usize;
    if bytecode_len > MAX_BLOB_BYTES || filename_len > MAX_FILENAME_BYTES {
        return None;
    }
    let body = (raw.len() - DISK_HEADER_LEN) as u64;
    if body != bytecode_len + filename_len as u64 {
        return None;
    }
    let filename =
        String::from_utf8(raw[DISK_HEADER_LEN..DISK_HEADER_LEN + filename_len].to_vec()).ok()?;
    let bytes = raw[DISK_HEADER_LEN + filename_len..].to_vec();
    if blob_checksum(&bytes) != checksum {
        return None;
    }
    Some(PreludeBytecode::from_bytes(*key, bytes, filename))
}

// ---------------------------------------------------------------------------
// Directory policy for the default (QuickJS / Node) prelude path
// ---------------------------------------------------------------------------

/// The environment inputs the prelude disk-cache directory resolution
/// reads. A struct (rather than `std::env` calls sprinkled through the
/// resolver) so the whole resolution order is unit-testable without
/// mutating the process environment.
#[derive(Debug, Default, Clone)]
pub struct PreludeDiskEnv {
    /// `KYVELIX_PRELUDE_CACHE_DIR` — explicit override; `0`/empty disables.
    pub explicit_dir: Option<OsString>,
    /// `KYVELIX_CACHE_DIR` — shared cache root; `0`/empty disables.
    pub cache_dir: Option<OsString>,
    /// `CARGO_TARGET_DIR` — the build-local default.
    pub target_dir: Option<OsString>,
    /// Directory next to the running executable (the installed layout).
    pub exe_dir: Option<PathBuf>,
    /// User cache base (`$XDG_CACHE_HOME` or `$HOME/.cache`).
    pub user_cache_base: Option<PathBuf>,
    /// `KYVELIX_PRELUDE_DISK_CACHE=0` — the disk-tier gate.
    pub disk_disabled: bool,
    /// The hermetic per-process directory unit-test builds resolve to.
    ///
    /// Set by [`PreludeDiskEnv::from_process`] under `cfg(test)` only, so
    /// the suite *exercises* the disk tier (a blob published by a previous
    /// run can never satisfy this run's lookups) while production builds
    /// walk the documented order below. A field rather than a `cfg(test)`
    /// branch inside the resolver, so the production order is testable.
    pub hermetic_dir: Option<PathBuf>,
}

impl PreludeDiskEnv {
    /// Snapshot the process environment.
    pub fn from_process() -> Self {
        Self {
            explicit_dir: non_empty(std::env::var_os("KYVELIX_PRELUDE_CACHE_DIR")),
            cache_dir: non_empty(std::env::var_os("KYVELIX_CACHE_DIR")),
            target_dir: non_empty(std::env::var_os("CARGO_TARGET_DIR")),
            exe_dir: std::env::current_exe()
                .ok()
                .and_then(|exe| exe.parent().map(Path::to_path_buf)),
            user_cache_base: non_empty(std::env::var_os("XDG_CACHE_HOME"))
                .map(PathBuf::from)
                .or_else(|| {
                    non_empty(std::env::var_os("HOME")).map(|h| PathBuf::from(h).join(".cache"))
                }),
            disk_disabled: !prelude_disk_gate(std::env::var_os("KYVELIX_PRELUDE_DISK_CACHE").as_deref()),
            hermetic_dir: test_dir(),
        }
    }
}

/// Drop empty values: an exported-but-unset variable must not resolve to a
/// relative path like `kyvelix-prelude`.
fn non_empty(value: Option<OsString>) -> Option<OsString> {
    value.filter(|v| !v.is_empty())
}

/// The `KYVELIX_PRELUDE_DISK_CACHE` gate: `0`/empty disables the disk tier
/// (the in-memory bytecode cache stays on), anything else — or unset —
/// leaves it on. Pure, so both branches are unit-testable without env
/// mutation.
pub fn prelude_disk_gate(value: Option<&OsStr>) -> bool {
    match value {
        Some(v) => v != "0" && !v.is_empty(),
        None => true,
    }
}

/// Resolve the prelude disk-cache directory from an explicit environment
/// view (the documented order lives in the module docs).
pub fn resolve_prelude_dir_from(env: &PreludeDiskEnv) -> Option<PathBuf> {
    if env.disk_disabled {
        return None;
    }
    // 1. Explicit override wins; `0`/empty disables the disk cache. An
    //    explicit location that cannot be used is a silent skip — never a
    //    fall-through to a directory the caller did not ask for.
    if let Some(value) = env.explicit_dir.as_deref() {
        if disabled_value(value) {
            return None;
        }
        return usable_dir(Path::new(value));
    }
    // 2. The shared cache root.
    if let Some(value) = env.cache_dir.as_deref() {
        if disabled_value(value) {
            return None;
        }
        return usable_dir(&Path::new(value).join(PRELUDE_CACHE_SUBDIR));
    }
    // 3. Unit-test builds: a per-process temp dir. The disk tier stays
    //    ACTIVE (the suite exercises it) but hermetic — a blob published by
    //    a previous run can never satisfy this run's lookups. Only
    //    `from_process` populates this, and only under `cfg(test)`.
    if let Some(dir) = env.hermetic_dir.as_deref() {
        return Some(dir.to_path_buf());
    }
    // 4. Target-dir-adjacent: the documented dev default.
    if let Some(value) = env.target_dir.as_deref() {
        if let Some(dir) = usable_dir(&Path::new(value).join(PRELUDE_TARGET_DIRNAME)) {
            return Some(dir);
        }
    }
    // 5. Next to the executable (the installed layout).
    if let Some(parent) = env.exe_dir.as_deref() {
        if let Some(dir) = usable_dir(&parent.join(PRELUDE_EXE_DIRNAME)) {
            return Some(dir);
        }
    }
    // 6. The user cache directory.
    if let Some(base) = env.user_cache_base.as_deref() {
        let candidate = base.join("kyvelix").join("prelude-cache");
        if let Some(dir) = usable_dir(&candidate) {
            return Some(dir);
        }
    }
    None
}

/// Resolve the prelude disk-cache directory from the process environment.
pub fn resolve_prelude_dir() -> Option<PathBuf> {
    resolve_prelude_dir_from(&PreludeDiskEnv::from_process())
}

/// `0`/empty is the "off" convention shared by every `KYVELIX_*` switch.
fn disabled_value(value: &OsStr) -> bool {
    value.is_empty() || value == "0"
}

/// Accept a candidate directory only when it can be created AND written
/// to.
///
/// The disk tier is on by default, but a read-only or otherwise unusable
/// location is a **silent skip** (the tier stays off) — never an error and
/// never a crash, because the cache can only ever make a boot faster.
fn usable_dir(dir: &Path) -> Option<PathBuf> {
    if std::fs::create_dir_all(dir).is_err() {
        return None;
    }
    // An existing directory is not necessarily writable (a read-only
    // install prefix, a full disk): probe with a unique empty file.
    let probe = dir.join(format!(".kyvelix-probe-{}", std::process::id()));
    if std::fs::write(&probe, b"").is_err() {
        return None;
    }
    let _ = std::fs::remove_file(&probe);
    Some(dir.to_path_buf())
}

/// The per-process hermetic cache dir used by unit-test builds.
///
/// `None` in production builds: the documented order below is the whole
/// policy there. A function (rather than a `cfg(test)` branch at the call
/// site) so `from_process` compiles unchanged in both builds.
fn test_dir() -> Option<PathBuf> {
    #[cfg(test)]
    {
        let dir = std::env::temp_dir().join(format!("kyvelix-prelude-disk-{}", std::process::id()));
        std::fs::create_dir_all(&dir).ok()?;
        Some(dir)
    }
    #[cfg(not(test))]
    {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fresh, empty pinned directory (never inside the repo).
    fn tmp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("kyvelix-prelude-disk-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    /// A blob with arbitrary bytes: the disk layer never interprets them
    /// (it only checksums), so no JS context is needed to test the format.
    fn fake_blob(source: &str, bytes: Vec<u8>) -> PreludeBytecode {
        PreludeBytecode::from_bytes(PreludeKey::of(source), bytes, "probe.js")
    }

    /// The cache key for a source — the tests speak in sources, the disk
    /// layer in keys.
    fn key(source: &str) -> PreludeKey {
        PreludeKey::of(source)
    }

    #[test]
    fn disk_roundtrip_write_read() {
        let dir = tmp_dir("roundtrip");
        let cache = PreludeDiskCache::pinned(Some(dir.clone()), PRELUDE_PREFIX);
        let source = "globalThis.__disk_roundtrip = 1;";
        let blob = fake_blob(source, vec![1, 2, 3, 4, 5, 6, 7, 8]);

        assert!(cache.store(&key(source), &blob), "first publish must write");
        let path = cache.path_for(source).expect("path");
        assert!(path.exists());
        assert!(
            path.to_string_lossy().contains("prelude-blob-"),
            "the file must be content-addressed: {path:?}"
        );
        assert!(path.to_string_lossy().ends_with(".kyaot"));

        match cache.load(&key(source)) {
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
            cache.load(&key("globalThis.__disk_other = 2;")),
            DiskLoad::Miss
        ));
        assert!(cache.path_for("globalThis.__disk_other = 2;").is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn republish_is_a_noop_and_leaves_no_temp_files() {
        let dir = tmp_dir("republish");
        let cache = PreludeDiskCache::pinned(Some(dir.clone()), PRELUDE_PREFIX);
        let source = "globalThis.__disk_republish = 1;";
        let blob = fake_blob(source, vec![9, 9, 9]);
        assert!(cache.store(&key(source), &blob));
        assert!(!cache.store(&key(source), &blob), "an existing entry is never rewritten");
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
        let cache = PreludeDiskCache::pinned(Some(dir.clone()), PRELUDE_PREFIX);
        let source = "globalThis.__disk_corrupt = 1;";
        let blob = fake_blob(source, vec![1, 2, 3, 4]);
        assert!(cache.store(&key(source), &blob));
        let path = cache.path_for(source).expect("path");

        // Garbage in place of the whole file.
        std::fs::write(&path, b"not a prelude blob at all").unwrap();
        assert!(matches!(cache.load(&key(source)), DiskLoad::Corrupt));
        assert!(!path.exists(), "a corrupt entry must be evicted, never retried");

        // After the eviction the same source is a clean miss (and a fresh
        // publish works again — the cache self-heals).
        assert!(matches!(cache.load(&key(source)), DiskLoad::Miss));
        assert!(cache.store(&key(source), &blob));
        assert!(matches!(cache.load(&key(source)), DiskLoad::Hit(_)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn truncated_and_tampered_files_fail_closed() {
        let dir = tmp_dir("tamper");
        let cache = PreludeDiskCache::pinned(Some(dir.clone()), PRELUDE_PREFIX);
        let source = "globalThis.__disk_tamper = 1234;";
        let blob = fake_blob(source, vec![7; 96]);
        assert!(cache.store(&key(source), &blob));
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
                matches!(cache.load(&key(source)), DiskLoad::Corrupt),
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
        let cache = PreludeDiskCache::pinned(Some(dir.clone()), PRELUDE_PREFIX);
        let source = "globalThis.__disk_missing = 1;";
        assert!(matches!(cache.load(&key(source)), DiskLoad::Miss));
        // A miss writes nothing (no empty files, no temp files).
        let entries: Vec<_> = std::fs::read_dir(&dir).unwrap().collect();
        assert!(entries.is_empty(), "a miss must not touch the disk");
        // An empty source is a valid identity too: it publishes and loads
        // back like any other (no special case, no panic).
        assert!(cache.store(&key(""), &fake_blob("", vec![1])));
        assert!(matches!(cache.load(&key("")), DiskLoad::Hit(_)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn disabled_cache_is_memory_only() {
        let cache = PreludeDiskCache::pinned(None, PRELUDE_PREFIX);
        assert!(cache.dir().is_none());
        assert!(cache.path_for("globalThis.__x = 1;").is_none());
        assert!(!cache.store(&key("globalThis.__x = 1;"), &fake_blob("globalThis.__x = 1;", vec![1])));
        assert!(matches!(cache.load(&key("globalThis.__x = 1;")), DiskLoad::Miss));
    }

    #[test]
    fn oversized_declared_blob_is_rejected() {
        // A header claiming a huge blob must be rejected before any
        // allocation, not trusted.
        let dir = tmp_dir("oversize");
        let cache = PreludeDiskCache::pinned(Some(dir.clone()), PRELUDE_PREFIX);
        let source = "globalThis.__disk_oversize = 1;";
        let blob_key = PreludeKey::of(source);
        let path = cache.path_for(source).expect("path");
        let mut raw = Vec::new();
        raw.extend_from_slice(DISK_MAGIC);
        raw.extend_from_slice(&blob_key.hash());
        raw.extend_from_slice(&blob_key.source_len().to_le_bytes());
        raw.extend_from_slice(&(MAX_BLOB_BYTES + 1).to_le_bytes());
        raw.extend_from_slice(&0u64.to_le_bytes());
        raw.extend_from_slice(&0u32.to_le_bytes());
        std::fs::write(&path, &raw).unwrap();
        assert!(matches!(cache.load(&key(source)), DiskLoad::Corrupt));
        assert!(!path.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unwritable_dir_is_a_silent_skip() {
        // A pinned cache on a path that can never be a directory
        // (`/dev/null` is a file, so `create_dir_all` fails even for root):
        // every operation degrades to a miss, nothing panics, nothing is
        // written. The same discipline the env resolver applies.
        let cache = PreludeDiskCache::pinned(
            Some(PathBuf::from("/dev/null/kyvelix-prelude-cache")),
            PRELUDE_PREFIX,
        );
        assert!(cache.dir().is_some(), "the pin is kept as given");
        assert!(cache.path_for("globalThis.__x = 1;").is_some());
        assert!(!cache.store(&key("globalThis.__x = 1;"), &fake_blob("globalThis.__x = 1;", vec![1])));
        assert!(matches!(cache.load(&key("globalThis.__x = 1;")), DiskLoad::Miss));
    }

    #[test]
    fn resolver_skips_an_unwritable_candidate() {
        // The env resolver must not fall back to a directory the caller
        // did not ask for, and must not accept an unusable explicit one.
        let env = PreludeDiskEnv {
            explicit_dir: Some(OsString::from("/dev/null/kyvelix-prelude-cache")),
            ..PreludeDiskEnv::default()
        };
        assert!(
            resolve_prelude_dir_from(&env).is_none(),
            "an unusable explicit dir disables the tier (silent skip)"
        );
        // With no explicit dir, an unusable target-dir candidate falls
        // through to the exe-adjacent one.
        let env = PreludeDiskEnv {
            target_dir: Some(OsString::from("/dev/null")),
            exe_dir: Some(tmp_dir("exe-fallback")),
            ..PreludeDiskEnv::default()
        };
        let resolved = resolve_prelude_dir_from(&env).expect("exe-adjacent fallback");
        assert!(resolved.ends_with("kyvelix-prelude-cache"), "got {resolved:?}");
    }

    #[test]
    fn resolver_order_is_explicit_then_shared_then_defaults() {
        // 1. The explicit override wins outright.
        let explicit = tmp_dir("explicit");
        let shared = tmp_dir("shared-root");
        let target = tmp_dir("target");
        let env = PreludeDiskEnv {
            explicit_dir: Some(explicit_dir_value(&explicit)),
            cache_dir: Some(explicit_dir_value(&shared)),
            target_dir: Some(explicit_dir_value(&target)),
            ..PreludeDiskEnv::default()
        };
        assert_eq!(resolve_prelude_dir_from(&env), Some(explicit.clone()));

        // 2. The shared root gets its own subdirectory.
        let env = PreludeDiskEnv {
            cache_dir: Some(explicit_dir_value(&shared)),
            target_dir: Some(explicit_dir_value(&target)),
            ..PreludeDiskEnv::default()
        };
        assert_eq!(
            resolve_prelude_dir_from(&env),
            Some(shared.join("kyvelix-prelude"))
        );

        // 3. The documented default: `<target-dir>/.kyvelix-cache`.
        let env = PreludeDiskEnv {
            target_dir: Some(explicit_dir_value(&target)),
            ..PreludeDiskEnv::default()
        };
        assert_eq!(
            resolve_prelude_dir_from(&env),
            Some(target.join(".kyvelix-cache"))
        );

        // 4. `0`/empty on either explicit switch disables the tier.
        for value in ["0", ""] {
            let env = PreludeDiskEnv {
                explicit_dir: Some(OsString::from(value)),
                target_dir: Some(explicit_dir_value(&target)),
                ..PreludeDiskEnv::default()
            };
            assert!(resolve_prelude_dir_from(&env).is_none(), "{value}: must disable");
            let env = PreludeDiskEnv {
                cache_dir: Some(OsString::from(value)),
                target_dir: Some(explicit_dir_value(&target)),
                ..PreludeDiskEnv::default()
            };
            assert!(resolve_prelude_dir_from(&env).is_none(), "{value}: must disable");
        }
    }

    #[test]
    fn test_builds_resolve_to_a_hermetic_dir() {
        // The suite exercises the disk tier but never against a blob a
        // previous run published: `from_process` pins a per-process temp
        // dir (production builds leave the field `None`, so the documented
        // order applies there).
        let env = PreludeDiskEnv::from_process();
        let dir = env.hermetic_dir.clone().expect("cfg(test) hermetic dir");
        assert!(dir.exists(), "the hermetic dir must be usable: {dir:?}");
        assert_eq!(resolve_prelude_dir_from(&env), Some(dir));
        // And the production order still resolves once the field is cleared.
        let target = tmp_dir("hermetic-off");
        let env = PreludeDiskEnv {
            target_dir: Some(explicit_dir_value(&target)),
            hermetic_dir: None,
            ..PreludeDiskEnv::default()
        };
        assert_eq!(
            resolve_prelude_dir_from(&env),
            Some(target.join(".kyvelix-cache"))
        );
    }

    #[test]
    fn disk_gate_disables_the_tier_without_touching_memory() {
        // `KYVELIX_PRELUDE_DISK_CACHE=0` is the disk-tier-only switch: the
        // resolver reports "off" and the in-memory bytecode cache is
        // untouched (that is `KYVELIX_PRELUDE_CACHE=0`'s job).
        assert!(prelude_disk_gate(None), "unset means on");
        assert!(prelude_disk_gate(Some(OsStr::new("1"))));
        assert!(prelude_disk_gate(Some(OsStr::new("true"))));
        assert!(!prelude_disk_gate(Some(OsStr::new("0"))));
        assert!(!prelude_disk_gate(Some(OsStr::new(""))));
        let env = PreludeDiskEnv {
            target_dir: Some(OsString::from("/tmp/target")),
            disk_disabled: true,
            ..PreludeDiskEnv::default()
        };
        assert!(resolve_prelude_dir_from(&env).is_none());
    }

    #[test]
    fn namespaces_keep_backends_apart() {
        // One format, two namespaces: the same source published by both
        // backends lands in two files, and each load resolves its own.
        let dir = tmp_dir("namespaces");
        let prelude = PreludeDiskCache::pinned(Some(dir.clone()), PRELUDE_PREFIX);
        let aot = PreludeDiskCache::pinned(Some(dir.clone()), AOT_PREFIX);
        let source = "globalThis.__shared_format = 1;";
        let blob = fake_blob(source, vec![4, 5, 6]);

        assert!(prelude.store(&key(source), &blob));
        assert!(aot.store(&key(source), &blob));
        let prelude_path = prelude.path_for(source).expect("prelude path");
        let aot_path = aot.path_for(source).expect("aot path");
        assert_ne!(prelude_path, aot_path, "namespaces must not collide");
        assert!(prelude_path.to_string_lossy().contains("prelude-blob-"));
        assert!(aot_path.to_string_lossy().contains("aot-blob-"));
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2);
        assert!(matches!(prelude.load(&key(source)), DiskLoad::Hit(_)));
        assert!(matches!(aot.load(&key(source)), DiskLoad::Hit(_)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An `OsString` for a path that exists (the resolver probes it).
    fn explicit_dir_value(dir: &Path) -> OsString {
        dir.as_os_str().to_os_string()
    }
}