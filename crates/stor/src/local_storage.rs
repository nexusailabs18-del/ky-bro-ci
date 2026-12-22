//! LocalStorage: origin-keyed String→String map with 10MB quota and JSON persistence.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::OpenOptions;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use kyvelix_core::security::origin::Origin;
use serde::{Deserialize, Serialize};

use crate::quota::{QuotaManager, StorageType};
use crate::{Error, Result};

const QUOTA_BYTES: usize = 10 * 1024 * 1024; // 10MB per origin
/// W559A: bound on in-memory origins (bounded memory over long sessions).
const MAX_ORIGINS: usize = 1024;
/// W586A: append-only delta journal thresholds. Once either threshold is
/// reached the origin file is compacted into a single snapshot line. Between
/// compactions a handle drop writes only the dirty keys (O(dirty)).
const COMPACT_OPS: u64 = 256;
const COMPACT_BYTES: u64 = 128 * 1024;

/// Origin keys are `scheme://host:port`. Used directly as a file name the
/// `//` would make `root_dir.join(key)` create nested directories, so the
/// flat `root_dir/*.json` layout percent-encodes the characters that are
/// unsafe in a path component. Reversible:
/// `decode_origin_key(encode_origin_key(k)) == k`.
fn encode_origin_key(origin: &str) -> String {
    let mut out = String::with_capacity(origin.len() + 8);
    for c in origin.chars() {
        match c {
            '%' => out.push_str("%25"),
            '/' => out.push_str("%2F"),
            '\\' => out.push_str("%5C"),
            ':' => out.push_str("%3A"),
            _ => out.push(c),
        }
    }
    out
}

fn decode_origin_key(encoded: &str) -> String {
    let mut out = String::with_capacity(encoded.len());
    let mut chars = encoded.chars();
    while let Some(c) = chars.next() {
        if c == '%' {
            let hex: String = chars.by_ref().take(2).collect();
            match hex.as_str() {
                "25" => out.push('%'),
                "2F" => out.push('/'),
                "5C" => out.push('\\'),
                "3A" => out.push(':'),
                _ => {
                    out.push('%');
                    out.push_str(&hex);
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

struct OriginStorage {
    /// W586A: COW map (`Arc::make_mut` on mutation). Persist takes an O(1)
    /// Arc snapshot under the state lock and serializes outside it.
    data: Arc<HashMap<String, String>>,
    /// W559A: incremental byte counter (key+value bytes) maintained on every
    /// mutation — avoids the O(N) `total_size()` recompute per `set`.
    bytes: usize,
    /// W586A: keys modified since the last persist (≤1 entry per key).
    dirty_keys: HashSet<String>,
    /// W586A: a `clear()` happened since the last persist — full rewrite.
    dirty_all: bool,
}

impl OriginStorage {
    fn new() -> Self {
        Self {
            data: Arc::new(HashMap::new()),
            bytes: 0,
            dirty_keys: HashSet::new(),
            dirty_all: false,
        }
    }

    fn recalc_size(&mut self) {
        self.bytes = self.data.iter().map(|(k, v)| k.len() + v.len()).sum();
    }

    fn has_dirty(&self) -> bool {
        self.dirty_all || !self.dirty_keys.is_empty()
    }

    #[cfg(test)]
    fn total_size(&self) -> usize {
        self.bytes
    }

    fn entry_size(k: &str, v: &str) -> usize {
        k.len() + v.len()
    }
}

/// W586A: per-origin shared persistence state (used by handles and manager).
struct OriginShared {
    origin_key: String,
    root_dir: PathBuf,
    storage: Arc<Mutex<OriginStorage>>,
    /// Shared LocalStorage write lock (lock order write_lock → storage).
    write_lock: Arc<Mutex<()>>,
    /// Journal delta lines/bytes appended since the last compacted snapshot.
    journal_ops: AtomicU64,
    journal_bytes: AtomicU64,
}

struct OriginEntry {
    shared: Arc<OriginShared>,
    last_used: AtomicU64,
}

/// Handle to a specific origin's localStorage.
///
/// W559A: mutations mark the origin dirty; dropping the last handle (or an
/// explicit `persist_origin` / `flush_dirty`) atomically persists the origin
/// so CDP DOMStorage writes are no longer RAM-only. W586A: persistence is
/// incremental — only dirty keys are appended as a delta line; the full
/// snapshot is rewritten only on compaction (~every 256 flushes / 128KiB).
pub struct KvHandle {
    origin: Origin,
    storage: Arc<Mutex<OriginStorage>>,
    quota: usize,
    shared: Arc<OriginShared>,
    quota_manager: Option<Arc<QuotaManager>>,
}

impl Clone for KvHandle {
    fn clone(&self) -> Self {
        Self {
            origin: self.origin.clone(),
            storage: self.storage.clone(),
            quota: self.quota,
            shared: self.shared.clone(),
            quota_manager: self.quota_manager.clone(),
        }
    }
}

fn origin_path(root_dir: &Path, origin_key: &str) -> PathBuf {
    root_dir.join(format!("{}.json", encode_origin_key(origin_key)))
}

#[derive(Serialize)]
struct SnapshotRef<'a> {
    v: u32,
    snapshot: &'a HashMap<String, String>,
}

#[derive(Deserialize)]
struct SnapshotFile {
    #[allow(dead_code)]
    v: u32,
    snapshot: HashMap<String, String>,
}

#[derive(Deserialize)]
struct LegacyFile {
    data: HashMap<String, String>,
}

#[derive(Serialize)]
struct DeltaRef<'a> {
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    s: BTreeMap<&'a str, &'a str>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    d: Vec<&'a str>,
}

#[derive(Deserialize)]
struct DeltaFile {
    #[serde(default)]
    s: HashMap<String, String>,
    #[serde(default)]
    d: Vec<String>,
}

/// W586A: serialize only the dirty keys (present → set, absent → delete)
/// borrowing from the COW snapshot (no map or value clones).
fn build_delta(snapshot: &HashMap<String, String>, keys: &[String]) -> Result<String> {
    let mut s = BTreeMap::new();
    let mut d = Vec::new();
    for k in keys {
        match snapshot.get(k) {
            Some(v) => {
                s.insert(k.as_str(), v.as_str());
            }
            None => d.push(k.as_str()),
        }
    }
    Ok(serde_json::to_string(&DeltaRef { s, d })?)
}

/// W586A: write a compacted single-line snapshot atomically (tmp + rename).
fn compact_origin(shared: &OriginShared, snapshot: &HashMap<String, String>) -> Result<()> {
    let mut json = serde_json::to_string(&SnapshotRef { v: 1, snapshot })?;
    json.push('\n');
    crate::atomic_write(&origin_path(&shared.root_dir, &shared.origin_key), json.as_bytes())?;
    shared.journal_ops.store(0, Ordering::Relaxed);
    shared.journal_bytes.store(0, Ordering::Relaxed);
    Ok(())
}

/// W586A: append one delta line. If the existing file is a newline-less
/// legacy JSON object, separate it first so the delta starts on its own line.
fn append_delta(root_dir: &Path, origin_key: &str, line: &str) -> Result<()> {
    let path = origin_path(root_dir, origin_key);
    let mut f = OpenOptions::new()
        .create(true)
        .read(true)
        .append(true)
        .open(&path)?;
    let len = f.metadata()?.len();
    if len > 0 {
        f.seek(SeekFrom::End(-1))?;
        let mut last = [0u8; 1];
        f.read_exact(&mut last)?;
        if last[0] != b'\n' {
            f.write_all(b"\n")?;
        }
    }
    f.write_all(line.as_bytes())?;
    f.write_all(b"\n")?;
    Ok(())
}

/// W586A: persist pending dirty keys for one origin. Serialized by the
/// shared write lock; takes an O(1) COW snapshot + drains dirty keys under
/// the state lock, then writes outside it.
fn persist_shared(shared: &OriginShared) -> Result<()> {
    let _w = shared.write_lock.lock().unwrap();
    let (snapshot, keys, dirty_all) = {
        let mut st = shared.storage.lock().unwrap();
        if !st.has_dirty() {
            return Ok(());
        }
        let snapshot = st.data.clone();
        let keys: Vec<String> = st.dirty_keys.drain().collect();
        let all = std::mem::take(&mut st.dirty_all);
        (snapshot, keys, all)
    };
    let res = if dirty_all {
        compact_origin(shared, &snapshot)
    } else if keys.is_empty() {
        Ok(())
    } else {
        match build_delta(&snapshot, &keys) {
            Ok(delta) => {
                let ops = shared.journal_ops.load(Ordering::Relaxed) + 1;
                let bytes = shared.journal_bytes.load(Ordering::Relaxed) + delta.len() as u64;
                if ops >= COMPACT_OPS
                    || bytes >= COMPACT_BYTES
                    || delta.len() as u64 > COMPACT_BYTES / 2
                {
                    compact_origin(shared, &snapshot)
                } else {
                    match append_delta(&shared.root_dir, &shared.origin_key, &delta) {
                        Ok(()) => {
                            shared.journal_ops.store(ops, Ordering::Relaxed);
                            shared.journal_bytes.store(bytes, Ordering::Relaxed);
                            Ok(())
                        }
                        Err(e) => Err(e),
                    }
                }
            }
            Err(e) => Err(e),
        }
    };
    if let Err(e) = res {
        let mut st = shared.storage.lock().unwrap();
        st.dirty_keys.extend(keys);
        if dirty_all {
            st.dirty_all = true;
        }
        return Err(e);
    }
    Ok(())
}

/// W586A: force a full snapshot write (explicit persist_origin/persist_all).
fn force_persist_shared(shared: &OriginShared) -> Result<()> {
    let _w = shared.write_lock.lock().unwrap();
    let (snapshot, keys, _dirty_all) = {
        let mut st = shared.storage.lock().unwrap();
        let snapshot = st.data.clone();
        let keys: Vec<String> = st.dirty_keys.drain().collect();
        let all = std::mem::take(&mut st.dirty_all);
        (snapshot, keys, all)
    };
    match compact_origin(shared, &snapshot) {
        Ok(()) => Ok(()),
        Err(e) => {
            let mut st = shared.storage.lock().unwrap();
            st.dirty_keys.extend(keys);
            st.dirty_all = true;
            Err(e)
        }
    }
}

/// W586A: parse one journal/legacy line into `data`.
fn apply_line(line: &str, data: &mut HashMap<String, String>) -> bool {
    let t = line.trim_start();
    if t.starts_with("{\"v\":") {
        if let Ok(s) = serde_json::from_str::<SnapshotFile>(line) {
            data.clear();
            data.extend(s.snapshot);
            return true;
        }
        return false;
    }
    if t.starts_with("{\"data\"") {
        if let Ok(l) = serde_json::from_str::<LegacyFile>(line) {
            data.clear();
            data.extend(l.data);
            return true;
        }
        return false;
    }
    if t.starts_with("{\"s\":") || t.starts_with("{\"d\":") || t.starts_with("{}") {
        if let Ok(dl) = serde_json::from_str::<DeltaFile>(line) {
            data.extend(dl.s);
            for k in dl.d {
                data.remove(&k);
            }
            return true;
        }
        return false;
    }
    // Fallback for any other JSON ordering (e.g. hand-written files).
    if let Ok(s) = serde_json::from_str::<SnapshotFile>(line) {
        data.clear();
        data.extend(s.snapshot);
        return true;
    }
    if let Ok(l) = serde_json::from_str::<LegacyFile>(line) {
        data.clear();
        data.extend(l.data);
        return true;
    }
    if let Ok(dl) = serde_json::from_str::<DeltaFile>(line) {
        data.extend(dl.s);
        for k in dl.d {
            data.remove(&k);
        }
        return true;
    }
    false
}

/// W586A: load an origin file: legacy `{"data":{...}}` snapshot plus any
/// appended delta lines (torn trailing line ignored), or compacted snapshot.
fn load_origin_text(text: &str) -> Option<OriginStorage> {
    let mut data = HashMap::new();
    let mut applied_any = false;
    let lines: Vec<&str> = text.split('\n').filter(|l| !l.trim().is_empty()).collect();
    if lines.is_empty() {
        return Some(OriginStorage::new());
    }
    for (idx, line) in lines.iter().enumerate() {
        if apply_line(line, &mut data) {
            applied_any = true;
        } else if idx + 1 < lines.len() {
            // Maybe a pretty-printed multi-line legacy JSON object.
            if apply_line(text.trim(), &mut data) {
                applied_any = true;
                break;
            }
            // Corrupt middle line: treat whole file as unreadable rather than
            // silently losing later valid records.
            return None;
        }
    }
    if !applied_any {
        // Maybe a pretty-printed multi-line legacy JSON object.
        if apply_line(text.trim(), &mut data) {
            applied_any = true;
        }
    }
    if !applied_any {
        return None;
    }
    let mut st = OriginStorage {
        data: Arc::new(data),
        bytes: 0,
        dirty_keys: HashSet::new(),
        dirty_all: false,
    };
    st.recalc_size();
    Some(st)
}

impl KvHandle {
    pub fn get(&self, key: &str) -> Option<String> {
        self.storage.lock().unwrap().data.get(key).cloned()
    }

    pub fn set(&self, key: String, value: String) -> Result<()> {
        let mut storage = self.storage.lock().unwrap();
        let old_entry = storage
            .data
            .get(&key)
            .map(|v| OriginStorage::entry_size(&key, v))
            .unwrap_or(0);
        let new_entry = OriginStorage::entry_size(&key, &value);
        let new_size = storage.bytes - old_entry + new_entry;

        if new_size > self.quota {
            return Err(Error::QuotaExceeded {
                origin: self.origin.serialize(),
                used: new_size,
                limit: self.quota,
            });
        }

        storage.dirty_keys.insert(key.clone());
        Arc::make_mut(&mut storage.data).insert(key, value);
        let delta = new_size as isize - storage.bytes as isize;
        storage.bytes = new_size;
        drop(storage);
        if let Some(qm) = &self.quota_manager {
            if delta >= 0 {
                qm.add_usage(&self.origin, StorageType::LocalStorage, delta as u64);
            } else {
                qm.subtract_usage(&self.origin, StorageType::LocalStorage, (-delta) as u64);
            }
        }
        Ok(())
    }

    pub fn remove(&self, key: &str) -> bool {
        let mut storage = self.storage.lock().unwrap();
        let removed = Arc::make_mut(&mut storage.data).remove(key);
        if let Some(v) = &removed {
            let size = OriginStorage::entry_size(key, v);
            storage.bytes = storage.bytes.saturating_sub(size);
            storage.dirty_keys.insert(key.to_string());
            drop(storage);
            if let Some(qm) = &self.quota_manager {
                qm.subtract_usage(&self.origin, StorageType::LocalStorage, size as u64);
            }
            true
        } else {
            false
        }
    }

    pub fn clear(&self) {
        let mut storage = self.storage.lock().unwrap();
        let old = storage.bytes;
        let was_nonempty = !storage.data.is_empty();
        if old > 0 || was_nonempty {
            Arc::make_mut(&mut storage.data).clear();
            storage.bytes = 0;
            storage.dirty_keys.clear();
            storage.dirty_all = true;
            drop(storage);
            if let Some(qm) = &self.quota_manager {
                qm.subtract_usage(&self.origin, StorageType::LocalStorage, old as u64);
            }
        }
    }

    pub fn len(&self) -> usize {
        self.storage.lock().unwrap().data.len()
    }

    pub fn is_empty(&self) -> bool {
        self.storage.lock().unwrap().data.is_empty()
    }

    pub fn keys(&self) -> Vec<String> {
        self.storage.lock().unwrap().data.keys().cloned().collect()
    }

    pub fn get_all(&self) -> HashMap<String, String> {
        self.storage.lock().unwrap().data.as_ref().clone()
    }

    pub fn used_bytes(&self) -> usize {
        self.storage.lock().unwrap().bytes
    }

    pub fn quota_bytes(&self) -> usize {
        self.quota
    }
}

impl Drop for KvHandle {
    fn drop(&mut self) {
        // W559A: persist write-behind on handle teardown so callers that do
        // get_handle → set → drop (CDP DOMStorage) get durable storage without
        // an explicit persist hook. W586A: appends only dirty keys.
        if let Err(e) = persist_shared(&self.shared) {
            eprintln!("[stor] local_storage persist on handle drop failed: {e}");
        }
    }
}

/// LocalStorage manager with per-origin persistence.
pub struct LocalStorage {
    root_dir: PathBuf,
    origins: Mutex<HashMap<String, Arc<OriginEntry>>>,
    quota: usize,
    next_use: AtomicU64,
    quota_manager: Mutex<Option<Arc<QuotaManager>>>,
    write_lock: Arc<Mutex<()>>,
}

impl LocalStorage {
    pub fn new(root_dir: impl AsRef<Path>) -> Result<Self> {
        let root_dir = root_dir.as_ref().to_path_buf();
        std::fs::create_dir_all(&root_dir)?;

        let mut origins = HashMap::new();
        let write_lock = Arc::new(Mutex::new(()));

        // Load existing origins from disk
        for entry in std::fs::read_dir(&root_dir)? {
            let entry = entry?;
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) == Some("json") {
                if let Some(origin_str) = path.file_stem().and_then(|s| s.to_str()) {
                    if let Ok(data) = std::fs::read_to_string(&path) {
                        if let Some(origin_storage) = load_origin_text(&data) {
                            let origin_key = decode_origin_key(origin_str);
                            origins.insert(
                                origin_key.clone(),
                                Arc::new(OriginEntry {
                                    shared: Arc::new(OriginShared {
                                        origin_key,
                                        root_dir: root_dir.clone(),
                                        storage: Arc::new(Mutex::new(origin_storage)),
                                        write_lock: write_lock.clone(),
                                        journal_ops: AtomicU64::new(0),
                                        journal_bytes: AtomicU64::new(0),
                                    }),
                                    last_used: AtomicU64::new(0),
                                }),
                            );
                        }
                    }
                }
            }
        }

        Ok(Self {
            root_dir,
            origins: Mutex::new(origins),
            quota: QUOTA_BYTES,
            next_use: AtomicU64::new(1),
            quota_manager: Mutex::new(None),
            write_lock,
        })
    }

    /// W559A: attach the shared QuotaManager for usage accounting.
    pub fn set_quota_manager(&self, qm: Arc<QuotaManager>) {
        *self.quota_manager.lock().unwrap() = Some(qm);
    }

    pub fn get_handle(&self, origin: &Origin) -> Result<KvHandle> {
        let origin_str = origin.serialize();
        let use_seq = self.next_use.fetch_add(1, Ordering::Relaxed);
        let mut evicted: Option<Arc<OriginEntry>> = None;
        let entry = {
            let mut origins = self.origins.lock().unwrap();
            if !origins.contains_key(&origin_str) && origins.len() >= MAX_ORIGINS {
                if let Some(k) = origins
                    .iter()
                    .filter(|(k, _)| *k != &origin_str)
                    .min_by_key(|(_, e)| e.last_used.load(Ordering::Relaxed))
                    .map(|(k, _)| k.clone())
                {
                    evicted = origins.remove(&k);
                }
            }
            let e = origins
                .entry(origin_str.clone())
                .or_insert_with(|| {
                    Arc::new(OriginEntry {
                        shared: Arc::new(OriginShared {
                            origin_key: origin_str.clone(),
                            root_dir: self.root_dir.clone(),
                            storage: Arc::new(Mutex::new(OriginStorage::new())),
                            write_lock: self.write_lock.clone(),
                            journal_ops: AtomicU64::new(0),
                            journal_bytes: AtomicU64::new(0),
                        }),
                        last_used: AtomicU64::new(use_seq),
                    })
                })
                .clone();
            e.last_used.store(use_seq, Ordering::Relaxed);
            e
        };
        if let Some(e) = evicted {
            if let Err(err) = persist_shared(&e.shared) {
                eprintln!("[stor] local_storage eviction persist failed: {err}");
            }
        }

        Ok(KvHandle {
            origin: origin.clone(),
            storage: entry.shared.storage.clone(),
            quota: self.quota,
            shared: entry.shared.clone(),
            quota_manager: self.quota_manager.lock().unwrap().clone(),
        })
    }

    /// Persist a specific origin to disk (atomic full snapshot via tmp+rename).
    pub fn persist_origin(&self, origin: &Origin) -> Result<()> {
        let origin_str = origin.serialize();
        let entry = {
            let origins = self.origins.lock().unwrap();
            origins.get(&origin_str).cloned()
        };

        if let Some(entry) = entry {
            force_persist_shared(&entry.shared)?;
        }
        Ok(())
    }

    /// W559A: persist all origins currently marked dirty. W586A: incremental
    /// (delta append / compaction per origin).
    pub fn flush_dirty(&self) -> Result<()> {
        let entries: Vec<Arc<OriginShared>> = {
            let origins = self.origins.lock().unwrap();
            origins
                .values()
                .filter(|e| e.shared.storage.lock().unwrap().has_dirty())
                .map(|e| e.shared.clone())
                .collect()
        };
        for shared in entries {
            persist_shared(&shared)?;
        }
        Ok(())
    }

    /// Persist all origins to disk.
    pub fn persist_all(&self) -> Result<()> {
        let entries: Vec<Arc<OriginShared>> = {
            let origins = self.origins.lock().unwrap();
            origins.values().map(|e| e.shared.clone()).collect()
        };
        for shared in entries {
            force_persist_shared(&shared)?;
        }
        Ok(())
    }

    pub fn clear_origin(&self, origin: &Origin) {
        let origin_str = origin.serialize();
        let _w = self.write_lock.lock().unwrap();
        let old = self.origins.lock().unwrap().remove(&origin_str);
        if let Some(entry) = old {
            let bytes = {
                let mut st = entry.shared.storage.lock().unwrap();
                let b = st.bytes;
                st.data = Arc::new(HashMap::new());
                st.bytes = 0;
                st.dirty_keys.clear();
                st.dirty_all = false;
                b
            };
            if let Some(qm) = self.quota_manager.lock().unwrap().clone() {
                qm.subtract_usage(origin, StorageType::LocalStorage, bytes as u64);
            }
        }
        let file_path = origin_path(&self.root_dir, &origin_str);
        let _ = std::fs::remove_file(file_path);
    }

    pub fn list_origins(&self) -> Vec<String> {
        let origins = self.origins.lock().unwrap();
        let mut keys: Vec<String> = origins.keys().cloned().collect();
        keys.sort();
        keys
    }

    /// W559A: origin keys with unpersisted mutations (diagnostics/tests).
    pub fn dirty_origins(&self) -> HashSet<String> {
        let origins = self.origins.lock().unwrap();
        origins
            .iter()
            .filter(|(_, e)| e.shared.storage.lock().unwrap().has_dirty())
            .map(|(k, _)| k.clone())
            .collect()
    }
}

impl Drop for LocalStorage {
    fn drop(&mut self) {
        if let Err(e) = self.flush_dirty() {
            eprintln!("[stor] local_storage flush on drop failed: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;
    use kyvelix_core::security::origin::Origin;
    use url::Url;

    fn test_origin() -> Origin {
        Origin::from_url(&Url::parse("https://example.com").unwrap()).unwrap()
    }

    #[test]
    fn local_storage_basic() {
        let dir = tempdir().unwrap();
        let ls = LocalStorage::new(dir.path()).unwrap();

        let origin = test_origin();
        let handle = ls.get_handle(&origin).unwrap();

        assert!(handle.set("key1".into(), "value1".into()).is_ok());
        assert_eq!(handle.get("key1"), Some("value1".into()));
        assert_eq!(handle.len(), 1);

        assert!(handle.set("key1".into(), "new_value".into()).is_ok());
        assert_eq!(handle.get("key1"), Some("new_value".into()));

        assert!(handle.remove("key1"));
        assert_eq!(handle.get("key1"), None);
        assert_eq!(handle.len(), 0);
    }

    #[test]
    fn local_storage_quota() {
        let dir = tempdir().unwrap();
        let ls = LocalStorage::new(dir.path()).unwrap();

        let origin = test_origin();
        let handle = ls.get_handle(&origin).unwrap();

        // Fill up to quota
        let large_value = "x".repeat(QUOTA_BYTES - 100);
        assert!(handle.set("key1".into(), large_value).is_ok());

        // This should exceed quota
        let result = handle.set("key2".into(), "y".repeat(200));
        assert!(matches!(result, Err(Error::QuotaExceeded { .. })));
    }

    #[test]
    fn local_storage_persistence() {
        let dir = tempdir().unwrap();
        let origin = test_origin();

        {
            let ls = LocalStorage::new(dir.path()).unwrap();
            let handle = ls.get_handle(&origin).unwrap();
            handle.set("persist_key".into(), "persist_value".into()).unwrap();
            ls.persist_origin(&origin).unwrap();
        }

        // Reload
        let ls2 = LocalStorage::new(dir.path()).unwrap();
        let handle2 = ls2.get_handle(&origin).unwrap();
        assert_eq!(handle2.get("persist_key"), Some("persist_value".into()));
    }

    #[test]
    fn local_storage_clear_origin() {
        let dir = tempdir().unwrap();
        let ls = LocalStorage::new(dir.path()).unwrap();

        let origin = test_origin();
        let handle = ls.get_handle(&origin).unwrap();
        handle.set("key1".into(), "value1".into()).unwrap();
        ls.persist_origin(&origin).unwrap();

        ls.clear_origin(&origin);

        let handle2 = ls.get_handle(&origin).unwrap();
        assert_eq!(handle2.len(), 0);
    }

    /// W559A: incremental byte counter stays exact across set/overwrite/
    /// remove/clear and reload.
    #[test]
    fn local_storage_incremental_size_tracking() {
        let dir = tempdir().unwrap();
        let origin = test_origin();
        {
            let ls = LocalStorage::new(dir.path()).unwrap();
            let h = ls.get_handle(&origin).unwrap();
            assert_eq!(h.used_bytes(), 0);
            h.set("a".into(), "12345".into()).unwrap();
            assert_eq!(h.used_bytes(), 6);
            h.set("a".into(), "xy".into()).unwrap();
            assert_eq!(h.used_bytes(), 3);
            h.set("bb".into(), "zzz".into()).unwrap();
            assert_eq!(h.used_bytes(), 8);
            assert!(h.remove("a"));
            assert_eq!(h.used_bytes(), 5);
            assert_eq!(h.used_bytes(), h.storage.lock().unwrap().total_size());
            h.set("cc".into(), "q".into()).unwrap();
            // handle drops here → auto-persist
        }
        let ls2 = LocalStorage::new(dir.path()).unwrap();
        let h2 = ls2.get_handle(&origin).unwrap();
        assert_eq!(h2.get("bb"), Some("zzz".into()));
        assert_eq!(h2.get("cc"), Some("q".into()));
        assert_eq!(h2.used_bytes(), 8);
    }

    /// W559A: handle drop persists without an explicit persist hook.
    #[test]
    fn local_storage_autopersist_on_handle_drop() {
        let dir = tempdir().unwrap();
        let origin = test_origin();
        {
            let ls = LocalStorage::new(dir.path()).unwrap();
            let h = ls.get_handle(&origin).unwrap();
            h.set("k".into(), "v".into()).unwrap();
        }
        let ls2 = LocalStorage::new(dir.path()).unwrap();
        let h2 = ls2.get_handle(&origin).unwrap();
        assert_eq!(h2.get("k"), Some("v".into()));
    }
}
