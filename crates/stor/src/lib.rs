//! stor — Storage: LocalStorage, SessionStorage, CookieJar persistence, IndexedDB read,
//! CacheStorage, PersonaStore, ThrottleFabric, ShadowReplay.

pub mod local_storage;
pub mod session_storage;
pub mod cookie_store;
pub mod cache_storage;
pub mod idb;
pub mod persona_store;
pub mod throttle_fabric;
pub mod shadow_replay;
pub mod quota;
pub mod storage_access;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use kyvelix_core::security::origin::Origin;
use kyvelix_net::cookies::CookieJar;

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// W559A: unique per-write temp path so two processes (or threads) sharing a
/// directory can never clobber each other's in-flight atomic write.
pub(crate) fn unique_tmp_path(path: &Path) -> PathBuf {
    let n = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let file_name = path.file_name().and_then(|s| s.to_str()).unwrap_or("store");
    path.with_file_name(format!(".{}.{}.{}.tmp", file_name, pid, n))
}

/// W559A: atomic write via unique tmp + rename (no fixed temp name).
pub(crate) fn atomic_write(path: &Path, data: &[u8]) -> std::io::Result<()> {
    let tmp = unique_tmp_path(path);
    std::fs::write(&tmp, data)?;
    match std::fs::rename(&tmp, path) {
        Ok(()) => Ok(()),
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            Err(e)
        }
    }
}

/// W559A: environment override for the storage root directory.
pub const STORAGE_DIR_ENV: &str = "KYVELIX_STORAGE_DIR";

fn env_storage_dir() -> Option<PathBuf> {
    match std::env::var_os(STORAGE_DIR_ENV) {
        Some(v) if !v.is_empty() => Some(PathBuf::from(v)),
        _ => None,
    }
}

/// W559A: per-process private temp directory (unique per pid + boot nonce).
pub fn per_process_storage_dir() -> PathBuf {
    static NONCE: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let n = NONCE.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!(
        "kyvelix-storage-{}-{:x}-{}",
        std::process::id(),
        nanos,
        n
    ))
}

/// W559A: resolve an isolated storage root.
/// Precedence: `KYVELIX_STORAGE_DIR` env override → `<profile>/storage` when a
/// profile dir is supplied → per-process private temp directory (no two live
/// engine processes share a root by default).
pub fn resolve_storage_dir(profile_dir: Option<&Path>) -> PathBuf {
    if let Some(dir) = env_storage_dir() {
        return dir;
    }
    if let Some(p) = profile_dir {
        return p.join("storage");
    }
    per_process_storage_dir()
}

pub use crate::local_storage::LocalStorage;
pub use crate::session_storage::SessionStorage;
pub use crate::cookie_store::CookieStore;
pub use crate::cache_storage::{CacheStorage, CacheStorageHandle};
pub use crate::idb::{IdbStore, IdbHandle};
pub use crate::persona_store::{
    identity_for_persona, normalize_identity, NextPersona, PersonaRotator, PersonaStore,
    RotationConfig, RotationEvent, RotationRule, RotationTrigger, StorRotationPolicy,
    MAX_ROTATION_EVENTS,
};
pub use crate::throttle_fabric::{ThrottleFabric, ThrottleDecision};
pub use crate::shadow_replay::ShadowReplay;
pub use crate::quota::{
    chrome_quota_from_disk, default_quota_bytes, QuotaManager, StorageMask, StorageType,
};
pub use crate::storage_access::StorageAccessStore;

/// Storage context implementing the StorageContext trait from readme.md §3.7.
pub struct StorageContext {
    pub local_storage: Arc<LocalStorage>,
    pub session_storage: Arc<SessionStorage>,
    pub cookie_store: Arc<CookieStore>,
    pub cache_storage: Arc<CacheStorage>,
    pub idb_store: Arc<dyn IdbStore>,
    pub persona_store: Arc<PersonaStore>,
    pub throttle_fabric: Arc<ThrottleFabric>,
    pub shadow_replay: Arc<ShadowReplay>,
    pub quota_manager: Arc<QuotaManager>,
    /// KYVELIX-W84C: Storage Access API grant state (§17.1) — shared with the
    /// cdp dispatcher's `__kyvelix_storage_access_*` host fns.
    pub storage_access: Arc<StorageAccessStore>,
    _profile_dir: PathBuf,
}

impl StorageContext {
    /// Open a storage context rooted at `profile_dir`.
    ///
    /// W559A: `KYVELIX_STORAGE_DIR` overrides `profile_dir`. The legacy
    /// shared temp root `<tmp>/kyvelix-storage` is redirected to a
    /// per-process private directory so concurrent engine processes cannot
    /// bleed/race each other's storage; use [`Self::new_isolated`] (profile
    /// dir / env override) for durable profile-scoped storage.
    pub fn new(profile_dir: PathBuf) -> Result<Self> {
        if let Some(dir) = env_storage_dir() {
            return Self::new_raw(dir);
        }
        let legacy = std::env::temp_dir().join("kyvelix-storage");
        let root = if profile_dir == legacy {
            per_process_storage_dir()
        } else {
            profile_dir
        };
        Self::new_raw(root)
    }

    /// W559A: isolated context: env override → `<profile_dir>/storage` →
    /// per-process private temp dir.
    pub fn new_isolated(profile_dir: Option<&Path>) -> Result<Self> {
        Self::new_raw(resolve_storage_dir(profile_dir))
    }

    fn new_raw(profile_dir: PathBuf) -> Result<Self> {
        std::fs::create_dir_all(&profile_dir)?;

        let quota_manager = Arc::new(QuotaManager::new());
        let local_storage = Arc::new(LocalStorage::new(profile_dir.join("local_storage"))?);
        local_storage.set_quota_manager(quota_manager.clone());
        let session_storage = Arc::new(SessionStorage::new());
        session_storage.set_quota_manager(quota_manager.clone());
        let cookie_store = Arc::new(CookieStore::new(profile_dir.join("cookies.json"))?);
        let cache_storage = Arc::new(CacheStorage::new(profile_dir.join("cache_storage"))?);
        cache_storage.set_quota_manager(quota_manager.clone());
        let idb_store: Arc<dyn IdbStore> = Arc::new(crate::idb::JsonFileIdbStore::new(profile_dir.join("indexed_db"))?);
        let persona_store = Arc::new(PersonaStore::new(profile_dir.join("personas"))?);
        let throttle_fabric = Arc::new(ThrottleFabric::new());
        let shadow_replay = Arc::new(ShadowReplay::new(profile_dir.join("shadow_replay"))?);
        let storage_access = Arc::new(StorageAccessStore::new());

        Ok(Self {
            local_storage,
            session_storage,
            cookie_store,
            cache_storage,
            idb_store,
            persona_store,
            throttle_fabric,
            shadow_replay,
            quota_manager,
            storage_access,
            _profile_dir: profile_dir,
        })
    }

    pub fn storage_dir(&self) -> &Path {
        &self._profile_dir
    }

    pub fn local_storage(&self, origin: &Origin) -> Result<crate::local_storage::KvHandle> {
        self.local_storage.get_handle(origin)
    }

    pub fn session_storage(&self, tab_id: u64, origin: &Origin) -> crate::session_storage::KvHandle {
        self.session_storage.get_handle(tab_id, origin)
    }

    pub fn indexed_db(&self, origin: &Origin, name: &str) -> Result<crate::idb::IdbHandle> {
        self.idb_store.open(origin, name)
    }

    pub fn cache_storage(&self, origin: &Origin) -> crate::cache_storage::CacheStorageHandle {
        self.cache_storage.get_handle(&origin.serialize())
    }

    pub fn quota_report(&self) -> crate::quota::QuotaReport {
        self.quota_manager.report()
    }

    pub fn clear(&self, what: crate::quota::StorageMask) -> Result<()> {
        self.quota_manager.clear(what)
    }

    pub fn persist_persona(&self) -> Result<PathBuf> {
        self.persona_store.save_all()
    }

    pub fn cookie_jar(&self) -> Arc<std::sync::Mutex<CookieJar>> {
        self.cookie_store.jar()
    }

    pub fn cookie_store(&self) -> Arc<CookieStore> {
        self.cookie_store.clone()
    }

    /// KYVELIX-W84C: Storage Access API grant store (§17.1).
    pub fn storage_access(&self) -> Arc<StorageAccessStore> {
        self.storage_access.clone()
    }

    /// W559A: close a tab's session storage (navigation/teardown hook).
    pub fn close_tab(&self, tab_id: u64) {
        self.session_storage.clear_tab(tab_id);
    }

    /// W559A: CDP `Storage.clearCookies` backing — filter by optional
    /// name/url/domain/path (empty strings/None mean "any"), persist.
    pub fn clear_cookies(
        &self,
        name: Option<&str>,
        url: Option<&str>,
        domain: Option<&str>,
        path: Option<&str>,
    ) -> usize {
        let removed = self.cookie_store.clear_matching(name, url, domain, path);
        let _ = self.cookie_store.save();
        removed
    }

    /// W559A: CDP `Storage.clearDataForOrigin` backing — actually clears the
    /// selected storage backends for `origin` and updates quota accounting.
    pub fn clear_data_for_origin(&self, origin: &Origin, mask: StorageMask) {
        if mask.contains(StorageType::LocalStorage) {
            self.local_storage.clear_origin(origin);
        }
        if mask.contains(StorageType::SessionStorage) {
            self.session_storage.clear_origin_all_tabs(origin);
        }
        if mask.contains(StorageType::CacheStorage) {
            self.cache_storage.clear_origin(&origin.serialize());
        }
        if mask.contains(StorageType::IndexedDB) {
            self.idb_store.clear_origin(origin);
        }
        if mask.contains(StorageType::Cookies) {
            self.cookie_store.clear_matching(None, None, Some(&origin.host), None);
            let _ = self.cookie_store.save();
        }
        self.quota_manager.clear_origin(origin, mask);
    }

    /// W559A: flush all dirty/persisted stores (local dirty origins, cookies,
    /// cache storage caches).
    pub fn persist_all(&self) -> Result<()> {
        self.local_storage.flush_dirty()?;
        self.cookie_store.save()?;
        self.cache_storage.persist_all_origins()?;
        Ok(())
    }
}

impl Drop for StorageContext {
    fn drop(&mut self) {
        if let Err(e) = self.local_storage.flush_dirty() {
            eprintln!("[stor] local_storage flush on drop failed: {e}");
        }
        if let Err(e) = self.cookie_store.save() {
            eprintln!("[stor] cookie_store save on drop failed: {e}");
        }
        // W573A (W571A finding): flush CacheStorage dirty caches on context drop
        // instead of relying only on explicit persist_all / handle drops.
        // W579A: log drop-time persist failures instead of discarding them.
        if let Err(e) = self.cache_storage.persist_all_origins() {
            eprintln!("[stor] cache_storage persist on drop failed: {e}");
        }
    }
}

/// Merge duplicate header field lines per RFC 9110 §5.2.
///
/// A stored response can carry repeated header names (multiple `Link`,
/// `Set-Cookie`, …). RFC 9110 §5.2 lets a recipient combine same-named field
/// lines into one comma-separated value — EXCEPT `Set-Cookie` (§5.3), whose
/// values contain commas (Expires dates) and MUST remain separate field
/// lines. Input order is preserved and a merged value keeps the first
/// occurrence's original name casing. `Set-Cookie` pairs are emitted
/// one-per-value so callers can append them as distinct header values.
pub(crate) fn merge_header_pairs(pairs: &[(String, String)]) -> Vec<(String, String)> {
    let mut merged: Vec<(String, String)> = Vec::with_capacity(pairs.len());
    let mut index: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for (name, value) in pairs {
        let lower = name.to_ascii_lowercase();
        if lower == "set-cookie" {
            // Never merged: each Set-Cookie is its own field line.
            merged.push((name.clone(), value.clone()));
            continue;
        }
        if let Some(&i) = index.get(&lower) {
            merged[i].1.push_str(", ");
            merged[i].1.push_str(value);
        } else {
            index.insert(lower, merged.len());
            merged.push((name.clone(), value.clone()));
        }
    }
    merged
}

/// Deserialize header pairs from EITHER a JSON object (the legacy
/// `HashMap<String, String>` on-disk format, which collapsed duplicate names)
/// or an array of `[name, value]` pairs (the current format, which preserves
/// duplicates). Accepting both keeps pre-existing persisted caches / replay
/// corpora loadable after the W129A format change (KYVELIX-W129A).
pub(crate) fn headers_de<'de, D>(deserializer: D) -> std::result::Result<Vec<(String, String)>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct HeadersVisitor;

    impl<'de> serde::de::Visitor<'de> for HeadersVisitor {
        type Value = Vec<(String, String)>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("a header map or a list of [name, value] pairs")
        }

        fn visit_map<A>(self, mut map: A) -> std::result::Result<Self::Value, A::Error>
        where
            A: serde::de::MapAccess<'de>,
        {
            let mut out = Vec::new();
            while let Some((k, v)) = map.next_entry::<String, String>()? {
                out.push((k, v));
            }
            Ok(out)
        }

        fn visit_seq<A>(self, mut seq: A) -> std::result::Result<Self::Value, A::Error>
        where
            A: serde::de::SeqAccess<'de>,
        {
            let mut out = Vec::new();
            while let Some((k, v)) = seq.next_element::<(String, String)>()? {
                out.push((k, v));
            }
            Ok(out)
        }
    }

    deserializer.deserialize_any(HeadersVisitor)
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
    #[error("Serialization error: {0}")]
    Serde(#[from] serde_json::Error),
    #[error("Sled error: {0}")]
    Sled(#[from] sled::Error),
    #[error("Quota exceeded for origin {origin}: {used} bytes used, limit {limit}")]
    QuotaExceeded { origin: String, used: usize, limit: usize },
    #[error("Not found: {0}")]
    NotFound(String),
    #[error("Invalid input: {0}")]
    InvalidInput(String),
}

pub type Result<T> = std::result::Result<T, Error>;