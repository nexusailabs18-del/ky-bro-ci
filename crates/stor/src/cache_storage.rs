//! CacheStorage: match/put/delete for Request/Response pairs keyed by (cache name, url).

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use http::{Request, Response, StatusCode, header};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::quota::{QuotaManager, StorageType};
use crate::{Error, Result};

/// W559A: compact base64 body encoding for on-disk cache files (legacy files
/// stored the body as a JSON array of byte integers and still deserialize).
mod body_codec {
    use serde::de::{SeqAccess, Visitor};
    use serde::{Deserializer, Serializer};
    use std::fmt;

    const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

    pub fn encode(data: &[u8]) -> String {
        let mut out = String::with_capacity((data.len() + 2) / 3 * 4);
        for chunk in data.chunks(3) {
            let b0 = chunk[0] as u32;
            let b1 = *chunk.get(1).unwrap_or(&0) as u32;
            let b2 = *chunk.get(2).unwrap_or(&0) as u32;
            let n = (b0 << 16) | (b1 << 8) | b2;
            out.push(B64[((n >> 18) & 63) as usize] as char);
            out.push(B64[((n >> 12) & 63) as usize] as char);
            if chunk.len() > 1 {
                out.push(B64[((n >> 6) & 63) as usize] as char);
            } else {
                out.push('=');
            }
            if chunk.len() > 2 {
                out.push(B64[(n & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
        out
    }

    fn val(b: u8) -> Option<u32> {
        match b {
            b'A'..=b'Z' => Some((b - b'A') as u32),
            b'a'..=b'z' => Some((b - b'a' + 26) as u32),
            b'0'..=b'9' => Some((b - b'0' + 52) as u32),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }

    pub fn decode(s: &str) -> std::result::Result<Vec<u8>, String> {
        let mut out = Vec::with_capacity(s.len() / 4 * 3);
        let mut acc: u32 = 0;
        let mut bits: u32 = 0;
        for b in s.bytes() {
            if b == b'=' {
                continue;
            }
            if b.is_ascii_whitespace() {
                continue;
            }
            let v = val(b).ok_or_else(|| format!("invalid base64 byte {b}"))?;
            acc = (acc << 6) | v;
            bits += 6;
            if bits >= 8 {
                bits -= 8;
                out.push(((acc >> bits) & 0xff) as u8);
            }
        }
        Ok(out)
    }

    pub fn serialize<S>(data: &Vec<u8>, s: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        s.serialize_str(&encode(data))
    }

    pub fn deserialize<'de, D>(d: D) -> std::result::Result<Vec<u8>, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = Vec<u8>;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a base64 string or a byte array")
            }
            fn visit_str<E>(self, v: &str) -> std::result::Result<Vec<u8>, E>
            where
                E: serde::de::Error,
            {
                decode(v).map_err(E::custom)
            }
            fn visit_seq<A>(self, mut seq: A) -> std::result::Result<Vec<u8>, A::Error>
            where
                A: SeqAccess<'de>,
            {
                let mut out = Vec::new();
                while let Some(b) = seq.next_element::<u8>()? {
                    out.push(b);
                }
                Ok(out)
            }
        }
        d.deserialize_any(V)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CachedResponse {
    status: u16,
    // KYVELIX-W129A: store every header field line (order + duplicates
    // preserved) instead of a `HashMap<String, String>` that silently kept
    // only the last value of a repeated header. `headers_de` still reads the
    // legacy object format so pre-existing on-disk caches load.
    #[serde(deserialize_with = "crate::headers_de")]
    headers: Vec<(String, String)>,
    #[serde(with = "body_codec")]
    body: Vec<u8>,
    created_at: u64,
    url: String,
}

impl CachedResponse {
    fn from_response(resp: &Response<Bytes>, url: &str) -> Self {
        let mut headers = Vec::new();
        for (name, value) in resp.headers() {
            headers.push((name.to_string(), value.to_str().unwrap_or("").to_string()));
        }
        Self {
            status: resp.status().as_u16(),
            headers,
            body: resp.body().to_vec(),
            created_at: now_epoch(),
            url: url.to_string(),
        }
    }

    fn into_response(self) -> Response<Bytes> {
        let mut builder = Response::builder().status(StatusCode::from_u16(self.status).unwrap_or(StatusCode::OK));
        for (name, value) in crate::merge_header_pairs(&self.headers) {
            if let (Ok(hname), Ok(hvalue)) = (name.parse::<header::HeaderName>(), value.parse::<header::HeaderValue>()) {
                builder = builder.header(hname, hvalue);
            }
        }
        builder.body(Bytes::from(self.body)).unwrap()
    }

    fn bytes(&self) -> usize {
        self.body.len() + ENTRY_OVERHEAD
    }
}

/// Key for cache entries: (cache_name, request_url, request_method, request_body_hash)
#[derive(Debug, Clone, Hash, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheKey {
    cache_name: String,
    url: String,
    method: String,
    body_hash: String,
}

impl CacheKey {
    fn new(cache_name: &str, req: &Request<Bytes>) -> Self {
        let mut hasher = Sha256::new();
        hasher.update(req.body());
        let body_hash = format!("{:x}", hasher.finalize());
        Self {
            cache_name: cache_name.to_string(),
            url: req.uri().to_string(),
            method: req.method().to_string(),
            body_hash,
        }
    }

    pub fn url(&self) -> &str {
        &self.url
    }

    pub fn method(&self) -> &str {
        &self.method
    }
}

/// W559A: per-entry accounting overhead (matches previous W69 accounting).
const ENTRY_OVERHEAD: usize = 256;
/// KYVELIX-W69: per-origin byte cap for CacheStorage.
const CACHE_STORAGE_ORIGIN_MAX_BYTES: usize = 64 * 1024 * 1024;
/// W559A: global byte cap across every origin (previously 64MiB × 256
/// origins = 16GiB with no overall bound).
const CACHE_STORAGE_GLOBAL_MAX_BYTES: usize = 512 * 1024 * 1024;
/// KYVELIX-W69: bound on the number of origins held in memory.
const CACHE_STORAGE_MAX_ORIGINS: usize = 256;

/// W579A: cache maps are shared behind `Arc` so persist/flush can snapshot an
/// O(1) handle under the state lock and serialize outside it without deep
/// cloning every cache map. Mutations use copy-on-write (`Arc::make_mut`), so
/// an in-flight snapshot remains a consistent frozen view.
type CacheMap = HashMap<CacheKey, CachedResponse>;
type CacheSnapshot = Arc<CacheMap>;
type SnapshotPairs = Option<CacheSnapshot>;
type PersistSnap = (String, String, SnapshotPairs);

/// W559A: per-origin in-memory state with O(1) byte counter + LRU queue.
struct OriginState {
    caches: HashMap<String, CacheSnapshot>,
    total_bytes: usize,
    /// W573A: recency stamp for cross-origin LRU eviction (max seq touched).
    last_used: u64,
    /// LRU/insertion queue (seq, cache_name, key). Stale seqs are skipped.
    order: VecDeque<(u64, String, CacheKey)>,
    /// (cache_name, key) -> (current seq, bytes)
    meta: HashMap<(String, CacheKey), (u64, usize)>,
}

impl OriginState {
    fn new() -> Self {
        Self {
            caches: HashMap::new(),
            total_bytes: 0,
            last_used: 0,
            order: VecDeque::new(),
            meta: HashMap::new(),
        }
    }

    fn insert(&mut self, cache_name: &str, key: CacheKey, resp: CachedResponse, seq: u64) -> (usize, usize) {
        // returns (old_bytes_removed, new_bytes_added)
        let bytes = resp.bytes();
        let mut old = 0usize;
        let map = self
            .caches
            .entry(cache_name.to_string())
            .or_insert_with(|| Arc::new(HashMap::new()));
        if let Some(prev) = Arc::make_mut(map).insert(key.clone(), resp) {
            old = prev.bytes();
        }
        if old > 0 {
            self.total_bytes = self.total_bytes.saturating_sub(old);
        }
        self.total_bytes += bytes;
        self.last_used = seq;
        self.meta.insert((cache_name.to_string(), key.clone()), (seq, bytes));
        self.order.push_back((seq, cache_name.to_string(), key));
        (old, bytes)
    }

    fn remove(&mut self, cache_name: &str, key: &CacheKey) -> Option<usize> {
        let map = self.caches.get_mut(cache_name)?;
        let removed = Arc::make_mut(map).remove(key)?;
        let bytes = removed.bytes();
        self.meta.remove(&(cache_name.to_string(), key.clone()));
        self.total_bytes = self.total_bytes.saturating_sub(bytes);
        if self.caches.get(cache_name).is_some_and(|c| c.is_empty()) {
            self.caches.remove(cache_name);
        }
        Some(bytes)
    }

    fn compact_if_needed(&mut self) {
        if self.order.len() > self.meta.len() * 4 + 64 {
            let mut items: Vec<(u64, String, CacheKey)> = self
                .meta
                .iter()
                .map(|((cache, key), (seq, _))| (*seq, cache.clone(), key.clone()))
                .collect();
            items.sort_by_key(|(seq, _, _)| *seq);
            self.order = items.into_iter().collect();
        }
    }
}

struct CacheState {
    origins: HashMap<String, OriginState>,
    loaded: HashSet<String>,
    global_order: VecDeque<(u64, String, String, CacheKey)>,
    global_bytes: usize,
    next_seq: u64,
    /// (origin, cache_name) pairs mutated since the last flush.
    dirty: HashSet<(String, String)>,
}

impl CacheState {
    fn new() -> Self {
        Self {
            origins: HashMap::new(),
            loaded: HashSet::new(),
            global_order: VecDeque::new(),
            global_bytes: 0,
            next_seq: 1,
            dirty: HashSet::new(),
        }
    }

    /// W579A: O(1) snapshot of one cache map (Arc bump, no deep clone).
    fn snapshot_cache(&self, origin: &str, cache: &str) -> SnapshotPairs {
        self.origins
            .get(origin)
            .and_then(|os| os.caches.get(cache))
            .map(Arc::clone)
    }

    /// W579A: drain dirty keys for one origin, returning Arc snapshots.
    fn take_dirty_for_origin(&mut self, origin: &str) -> Vec<PersistSnap> {
        let mut caches: Vec<String> = Vec::new();
        self.dirty.retain(|(o, c)| {
            if o == origin {
                caches.push(c.clone());
                false
            } else {
                true
            }
        });
        caches
            .into_iter()
            .map(|c| {
                let snap = self.snapshot_cache(origin, &c);
                (origin.to_string(), c, snap)
            })
            .collect()
    }

    /// W579A: drain every dirty key (moved, not cloned) into small snapshot
    /// work units holding only Arc handles; serialization happens outside the
    /// state lock.
    fn take_all_dirty(&mut self) -> Vec<PersistSnap> {
        let dirty: Vec<(String, String)> = self.dirty.drain().collect();
        dirty
            .into_iter()
            .map(|(o, c)| {
                let snap = self.snapshot_cache(&o, &c);
                (o, c, snap)
            })
            .collect()
    }

    fn remove_key(&mut self, origin: &str, cache: &str, key: &CacheKey) -> Option<usize> {
        let bytes = match self.origins.get_mut(origin) {
            Some(o) => o.remove(cache, key)?,
            None => return None,
        };
        self.global_bytes = self.global_bytes.saturating_sub(bytes);
        Some(bytes)
    }

    fn compact_global_if_needed(&mut self) {
        let total_entries: usize = self.origins.values().map(|o| o.meta.len()).sum();
        if self.global_order.len() > total_entries * 4 + 1024 {
            let mut items: Vec<(u64, String, String, CacheKey)> = Vec::new();
            for (origin, o) in &self.origins {
                for ((cache, key), (seq, _)) in &o.meta {
                    items.push((*seq, origin.clone(), cache.clone(), key.clone()));
                }
            }
            items.sort_by_key(|(seq, _, _, _)| *seq);
            self.global_order = items.into_iter().collect();
        }
    }
}

struct SharedConfig {
    root_dir: PathBuf,
    origin_max: usize,
    global_max: usize,
    quota_manager: Mutex<Option<Arc<QuotaManager>>>,
}

impl SharedConfig {
    fn origin_dir(&self, origin: &str) -> PathBuf {
        self.root_dir.join("origins").join(encode_path_component(origin))
    }

    fn cache_file(&self, origin: &str, cache_name: &str) -> PathBuf {
        self.origin_dir(origin)
            .join(format!("{}.json", encode_path_component(cache_name)))
    }
}

/// Handle to a specific origin's CacheStorage.
pub struct CacheStorageHandle {
    origin: String,
    state: Arc<Mutex<CacheState>>,
    cfg: Arc<SharedConfig>,
    /// W559A: set when this handle mutated state; Drop flushes dirty caches.
    mutated: Arc<AtomicBool>,
    /// W579A: serializes disk snapshot writes (and file removals) so an older
    /// snapshot can never overwrite a newer one. Always acquired before the
    /// state lock (never the reverse) to keep lock ordering acyclic.
    write_lock: Arc<Mutex<()>>,
}

impl Clone for CacheStorageHandle {
    fn clone(&self) -> Self {
        Self {
            origin: self.origin.clone(),
            state: self.state.clone(),
            cfg: self.cfg.clone(),
            mutated: self.mutated.clone(),
            write_lock: self.write_lock.clone(),
        }
    }
}

impl Drop for CacheStorageHandle {
    fn drop(&mut self) {
        if self.mutated.load(Ordering::Acquire) {
            self.flush_dirty_origin();
        }
    }
}

impl CacheStorageHandle {
    fn take_dirty_snapshots(&self, origin: &str) -> Vec<PersistSnap> {
        let mut st = self.state.lock().unwrap();
        st.take_dirty_for_origin(origin)
    }

    /// W579A: serialize borrowed snapshot entries (same on-disk array-of-pairs
    /// format) and write atomically; no per-entry deep clones.
    fn write_snapshot(
        cfg: &SharedConfig,
        origin: &str,
        cache: &str,
        pairs: SnapshotPairs,
    ) -> Result<()> {
        let file = cfg.cache_file(origin, cache);
        match pairs {
            Some(map) => {
                let entries: Vec<(&CacheKey, &CachedResponse)> = map.iter().collect();
                let json = serde_json::to_string(&entries)?;
                std::fs::create_dir_all(cfg.origin_dir(origin))?;
                crate::atomic_write(&file, json.as_bytes())?;
                Ok(())
            }
            None => match std::fs::remove_file(&file) {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(e.into()),
            },
        }
    }

    /// W559A: flush dirty caches of this origin (called on handle Drop).
    pub fn flush_dirty_origin(&self) {
        let _write_guard = self.write_lock.lock().unwrap();
        let snaps = self.take_dirty_snapshots(&self.origin);
        for (o, c, p) in snaps {
            if let Err(e) = Self::write_snapshot(&self.cfg, &o, &c, p) {
                eprintln!("[stor] cache flush failed for {o}/{c}: {e}");
            }
        }
    }

    pub fn match_request(&self, cache_name: &str, req: &Request<Bytes>) -> Option<Response<Bytes>> {
        let key = CacheKey::new(cache_name, req);
        let mut st = self.state.lock().unwrap();
        let hit = st
            .origins
            .get_mut(&self.origin)
            .and_then(|o| o.caches.get(cache_name)?.get(&key).cloned());
        let resp = hit?;
        // W559A: LRU touch (O(1) amortized via seq + stale-skipping queue).
        let seq = st.next_seq;
        st.next_seq += 1;
        if let Some(o) = st.origins.get_mut(&self.origin) {
            o.last_used = seq;
            if let Some(m) = o.meta.get_mut(&(cache_name.to_string(), key.clone())) {
                m.0 = seq;
                o.order.push_back((seq, cache_name.to_string(), key.clone()));
                o.compact_if_needed();
            }
        }
        st.global_order
            .push_back((seq, self.origin.clone(), cache_name.to_string(), key));
        st.compact_global_if_needed();
        Some(resp.into_response())
    }

    pub fn put(&self, cache_name: &str, req: &Request<Bytes>, resp: &Response<Bytes>) -> Result<()> {
        let key = CacheKey::new(cache_name, req);
        let cached = CachedResponse::from_response(resp, &key.url);
        let origin = self.origin.clone();
        let mut deltas: HashMap<String, isize> = HashMap::new();
        {
            let mut st = self.state.lock().unwrap();
            st.origins.entry(origin.clone()).or_insert_with(OriginState::new);
            let seq = st.next_seq;
            st.next_seq += 1;
            let (old, added) = st
                .origins
                .get_mut(&origin)
                .unwrap()
                .insert(cache_name, key.clone(), cached, seq);
            st.global_bytes = st.global_bytes + added - old;
            *deltas.entry(origin.clone()).or_default() += added as isize - old as isize;
            st.dirty.insert((origin.clone(), cache_name.to_string()));
            st.global_order
                .push_back((seq, origin.clone(), cache_name.to_string(), key.clone()));

            // Per-origin cap eviction (O(1) amortized queue pop).
            let origin_max = self.cfg.origin_max;
            loop {
                let over = st
                    .origins
                    .get(&origin)
                    .is_some_and(|o| o.total_bytes > origin_max);
                if !over {
                    break;
                }
                let front = st.origins.get(&origin).and_then(|o| o.order.front().cloned());
                let Some((fseq, fcache, fkey)) = front else { break };
                let valid = st
                    .origins
                    .get(&origin)
                    .and_then(|o| o.meta.get(&(fcache.clone(), fkey.clone())))
                    .is_some_and(|(s, _)| *s == fseq);
                if !valid {
                    if let Some(o) = st.origins.get_mut(&origin) {
                        o.order.pop_front();
                    }
                    continue;
                }
                if fseq == seq {
                    break; // never evict the just-inserted entry
                }
                if let Some(o) = st.origins.get_mut(&origin) {
                    o.order.pop_front();
                }
                if let Some(bytes) = st.remove_key(&origin, &fcache, &fkey) {
                    *deltas.entry(origin.clone()).or_default() -= bytes as isize;
                    st.dirty.insert((origin.clone(), fcache));
                }
            }

            // Global cap eviction across origins (O(1) amortized queue pop).
            let global_max = self.cfg.global_max;
            loop {
                if st.global_bytes <= global_max {
                    break;
                }
                let Some((gseq, gorigin, gcache, gkey)) = st.global_order.pop_front() else { break };
                let valid = st
                    .origins
                    .get(&gorigin)
                    .and_then(|o| o.meta.get(&(gcache.clone(), gkey.clone())))
                    .is_some_and(|(s, _)| *s == gseq);
                if !valid {
                    continue;
                }
                if gseq == seq {
                    st.global_order.push_back((gseq, gorigin, gcache, gkey));
                    break; // only the just-inserted entry remains
                }
                if let Some(bytes) = st.remove_key(&gorigin, &gcache, &gkey) {
                    *deltas.entry(gorigin.clone()).or_default() -= bytes as isize;
                    st.dirty.insert((gorigin, gcache));
                }
            }
            if let Some(o) = st.origins.get_mut(&origin) {
                o.compact_if_needed();
            }
            st.compact_global_if_needed();
        }
        if let Some(qm) = self.cfg.quota_manager.lock().unwrap().clone() {
            for (o, delta) in deltas {
                if delta >= 0 {
                    qm.add_usage_str(&o, StorageType::CacheStorage, delta as u64);
                } else {
                    qm.subtract_usage_str(&o, StorageType::CacheStorage, (-delta) as u64);
                }
            }
        }
        self.mutated.store(true, Ordering::Release);
        Ok(())
    }

    pub fn delete(&self, cache_name: &str, req: &Request<Bytes>) -> bool {
        let key = CacheKey::new(cache_name, req);
        let origin = self.origin.clone();
        let removed = {
            let mut st = self.state.lock().unwrap();
            let bytes = st.remove_key(&origin, cache_name, &key);
            if let Some(bytes) = bytes {
                st.dirty.insert((origin.clone(), cache_name.to_string()));
                Some(bytes)
            } else {
                None
            }
        };
        if let Some(bytes) = removed {
            if let Some(qm) = self.cfg.quota_manager.lock().unwrap().clone() {
                qm.subtract_usage_str(&origin, StorageType::CacheStorage, bytes as u64);
            }
            self.mutated.store(true, Ordering::Release);
            true
        } else {
            false
        }
    }

    pub fn delete_cache(&self, cache_name: &str) -> bool {
        let origin = self.origin.clone();
        // W579A: serialize file removal with in-flight snapshot writes so a
        // stale snapshot cannot resurrect the deleted cache on disk.
        let _write_guard = self.write_lock.lock().unwrap();
        let removed = {
            let mut st = self.state.lock().unwrap();
            let removed = st.origins.get_mut(&origin).and_then(|o| {
                let cache = o.caches.remove(cache_name)?;
                let bytes: usize = cache.values().map(|r| r.bytes()).sum();
                o.meta.retain(|(cn, _), _| cn != cache_name);
                o.total_bytes = o.total_bytes.saturating_sub(bytes);
                Some(bytes)
            });
            if let Some(bytes) = removed {
                st.global_bytes = st.global_bytes.saturating_sub(bytes);
                st.dirty.remove(&(origin.clone(), cache_name.to_string()));
            }
            removed
        };
        // W559A: remove the persisted file immediately so a fresh store
        // cannot resurrect the deleted cache.
        let _ = std::fs::remove_file(self.cfg.cache_file(&origin, cache_name));
        if let Some(bytes) = removed {
            if let Some(qm) = self.cfg.quota_manager.lock().unwrap().clone() {
                qm.subtract_usage_str(&origin, StorageType::CacheStorage, bytes as u64);
            }
            self.mutated.store(true, Ordering::Release);
            true
        } else {
            false
        }
    }

    pub fn list_caches(&self) -> Vec<String> {
        let st = self.state.lock().unwrap();
        st.origins
            .get(&self.origin)
            .map(|o| o.caches.keys().cloned().collect())
            .unwrap_or_default()
    }

    pub fn keys(&self, cache_name: &str) -> Vec<CacheKey> {
        let st = self.state.lock().unwrap();
        st.origins
            .get(&self.origin)
            .and_then(|o| o.caches.get(cache_name))
            .map(|c| c.keys().cloned().collect())
            .unwrap_or_default()
    }

    /// Persist a specific cache to disk (atomic write, unique tmp name).
    pub fn persist_cache(&self, cache_name: &str) -> Result<()> {
        let _write_guard = self.write_lock.lock().unwrap();
        let snapshot = {
            let mut st = self.state.lock().unwrap();
            st.dirty.remove(&(self.origin.clone(), cache_name.to_string()));
            st.snapshot_cache(&self.origin, cache_name)
        };
        if let Some(map) = snapshot {
            Self::write_snapshot(&self.cfg, &self.origin, cache_name, Some(map))?;
        }
        Ok(())
    }

    /// Persist all caches of this origin to disk.
    pub fn persist_all(&self) -> Result<()> {
        let _write_guard = self.write_lock.lock().unwrap();
        let caches: Vec<(String, SnapshotPairs)> = {
            let mut st = self.state.lock().unwrap();
            let origin = self.origin.clone();
            st.dirty.retain(|(o, _)| o != &origin);
            st.origins
                .get(&origin)
                .map(|o| {
                    o.caches
                        .iter()
                        .map(|(name, m)| (name.clone(), Some(Arc::clone(m))))
                        .collect()
                })
                .unwrap_or_default()
        };
        for (name, snap) in caches {
            Self::write_snapshot(&self.cfg, &self.origin, &name, snap)?;
        }
        Ok(())
    }
}

/// CacheStorage manager: per-origin, per-cache-name storage.
pub struct CacheStorage {
    state: Arc<Mutex<CacheState>>,
    load_locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    cfg: Arc<SharedConfig>,
    /// W579A: serialize snapshot writes/removals (lock order: write_lock → state).
    write_lock: Arc<Mutex<()>>,
}

impl CacheStorage {
    pub fn new(root_dir: impl AsRef<Path>) -> Result<Self> {
        Self::with_caps(
            root_dir,
            CACHE_STORAGE_ORIGIN_MAX_BYTES,
            CACHE_STORAGE_GLOBAL_MAX_BYTES,
        )
    }

    /// W559A: explicit per-origin / global byte caps (tests, tuning).
    pub fn with_caps(root_dir: impl AsRef<Path>, origin_max: usize, global_max: usize) -> Result<Self> {
        let root_dir = root_dir.as_ref().to_path_buf();
        std::fs::create_dir_all(&root_dir)?;
        std::fs::create_dir_all(root_dir.join("origins"))?;
        Ok(Self {
            state: Arc::new(Mutex::new(CacheState::new())),
            load_locks: Mutex::new(HashMap::new()),
            write_lock: Arc::new(Mutex::new(())),
            cfg: Arc::new(SharedConfig {
                root_dir,
                origin_max: origin_max.max(1),
                global_max: global_max.max(1),
                quota_manager: Mutex::new(None),
            }),
        })
    }

    /// W559A: attach the shared QuotaManager for usage accounting.
    pub fn set_quota_manager(&self, qm: Arc<QuotaManager>) {
        *self.cfg.quota_manager.lock().unwrap() = Some(qm);
    }

    fn load_origin_from_disk(&self, origin: &str) -> HashMap<String, HashMap<CacheKey, CachedResponse>> {
        let mut out: HashMap<String, HashMap<CacheKey, CachedResponse>> = HashMap::new();
        let origin_dir = self.cfg.origin_dir(origin);
        if let Ok(rd) = std::fs::read_dir(&origin_dir) {
            for entry in rd.flatten() {
                let path = entry.path();
                let Some(file_name) = path.file_name().and_then(|s| s.to_str()) else { continue };
                let Some(stem) = file_name.strip_suffix(".json") else { continue };
                let cache_name = decode_path_component(stem);
                if let Ok(data) = std::fs::read_to_string(&path) {
                    if let Ok(pairs) = serde_json::from_str::<Vec<(CacheKey, CachedResponse)>>(&data) {
                        out.insert(cache_name, pairs.into_iter().collect());
                    }
                }
            }
        }
        out
    }

    pub fn get_handle(&self, origin: &str) -> CacheStorageHandle {
        // W559A: don't rescan the origin directory after the first load, and
        // never hold the global state mutex across disk IO.
        // W573A: per-origin load locks are ephemeral: the map entry is pruned
        // once no thread holds a clone, so the map stays bounded by concurrent
        // loaders instead of growing by one entry per origin ever visited.
        let load_lock = {
            let mut locks = self.load_locks.lock().unwrap();
            locks
                .entry(origin.to_string())
                .or_insert_with(|| Arc::new(Mutex::new(())))
                .clone()
        };
        {
            let _guard = load_lock.lock().unwrap();
            let need_load = {
                let st = self.state.lock().unwrap();
                !st.loaded.contains(origin)
            };
            if need_load {
                let disk = self.load_origin_from_disk(origin);
                // W579A: lock order write_lock → state; held across the
                // eviction snapshot write so stale snapshots cannot reorder.
                let _write_guard = self.write_lock.lock().unwrap();
                let mut total_added = 0usize;
                let mut pending_persist: Vec<PersistSnap> = Vec::new();
                {
                    let mut st = self.state.lock().unwrap();
                    if !st.loaded.contains(origin) {
                        if !st.origins.contains_key(origin) && st.origins.len() >= CACHE_STORAGE_MAX_ORIGINS {
                            // W573A: evict the least-recently-used origin (was:
                            // arbitrary first HashMap key). Tie-break on name.
                            let victim = st
                                .origins
                                .iter()
                                .filter(|(k, _)| k.as_str() != origin)
                                .min_by(|(ka, a), (kb, b)| {
                                    a.last_used.cmp(&b.last_used).then_with(|| ka.cmp(kb))
                                })
                                .map(|(k, _)| k.clone());
                            if let Some(k) = victim {
                                // Persist any unflushed dirty caches of the victim
                                // before dropping it; otherwise pending dirty keys
                                // would later write `None` and delete disk files.
                                // W579A: Arc snapshots, no deep clone under lock.
                                pending_persist.extend(st.take_dirty_for_origin(&k));
                                if let Some(old) = st.origins.remove(&k) {
                                    st.global_bytes = st.global_bytes.saturating_sub(old.total_bytes);
                                }
                                st.loaded.remove(&k);
                            }
                        }
                        let mut ostate = OriginState::new();
                        let mut last_seq = 0u64;
                        for (cache_name, cache) in disk {
                            for (k, v) in cache {
                                let seq = st.next_seq;
                                st.next_seq += 1;
                                last_seq = seq;
                                ostate.insert(&cache_name, k.clone(), v, seq);
                                st.global_order
                                    .push_back((seq, origin.to_string(), cache_name.clone(), k));
                            }
                        }
                        let ts = st.next_seq;
                        st.next_seq += 1;
                        ostate.last_used = if last_seq > 0 { last_seq } else { ts };
                        total_added = ostate.total_bytes;
                        st.global_bytes += total_added;
                        st.origins.insert(origin.to_string(), ostate);
                        st.loaded.insert(origin.to_string());

                        // W559A: enforce per-origin and global caps on loaded data too.
                        let origin_max = self.cfg.origin_max;
                        loop {
                            let over = st.origins.get(origin).is_some_and(|o| o.total_bytes > origin_max);
                            if !over {
                                break;
                            }
                            let front = st.origins.get(origin).and_then(|o| o.order.front().cloned());
                            let Some((fseq, fcache, fkey)) = front else { break };
                            let valid = st
                                .origins
                                .get(origin)
                                .and_then(|o| o.meta.get(&(fcache.clone(), fkey.clone())))
                                .is_some_and(|(s, _)| *s == fseq);
                            if !valid {
                                if let Some(o) = st.origins.get_mut(origin) {
                                    o.order.pop_front();
                                }
                                continue;
                            }
                            if fseq == last_seq {
                                break;
                            }
                            if let Some(o) = st.origins.get_mut(origin) {
                                o.order.pop_front();
                            }
                            if let Some(b) = st.remove_key(origin, &fcache, &fkey) {
                                total_added = total_added.saturating_sub(b);
                            }
                        }
                        let global_max = self.cfg.global_max;
                        loop {
                            if st.global_bytes <= global_max {
                                break;
                            }
                            let Some((gseq, go, gc, gk)) = st.global_order.pop_front() else { break };
                            let valid = st
                                .origins
                                .get(&go)
                                .and_then(|o| o.meta.get(&(gc.clone(), gk.clone())))
                                .is_some_and(|(s, _)| *s == gseq);
                            if !valid {
                                continue;
                            }
                            if gseq == last_seq {
                                st.global_order.push_back((gseq, go, gc, gk));
                                break;
                            }
                            if let Some(b) = st.remove_key(&go, &gc, &gk) {
                                if go == origin {
                                    total_added = total_added.saturating_sub(b);
                                }
                            }
                        }
                    }
                }
                for (o, c, pairs) in pending_persist {
                    if let Err(e) = CacheStorageHandle::write_snapshot(&self.cfg, &o, &c, pairs) {
                        eprintln!("[stor] cache persist on eviction failed for {o}/{c}: {e}");
                    }
                }
                if total_added > 0 {
                    if let Some(qm) = self.cfg.quota_manager.lock().unwrap().clone() {
                        qm.add_usage_str(origin, StorageType::CacheStorage, total_added as u64);
                    }
                }
            }
        }
        drop(load_lock);
        {
            let mut locks = self.load_locks.lock().unwrap();
            if locks.get(origin).is_some_and(|a| Arc::strong_count(a) == 1) {
                locks.remove(origin);
            }
        }

        CacheStorageHandle {
            origin: origin.to_string(),
            state: self.state.clone(),
            cfg: self.cfg.clone(),
            mutated: Arc::new(AtomicBool::new(false)),
            write_lock: self.write_lock.clone(),
        }
    }

    /// W559A: flush all dirty caches across every origin.
    /// W579A: drain dirty keys into Arc snapshots under the state lock (no
    /// deep map clones), then serialize/write each cache outside the lock,
    /// one work unit at a time. Writes are serialized by write_lock so a
    /// concurrent writer's flush cannot be overwritten by an older snapshot.
    pub fn persist_all_origins(&self) -> Result<()> {
        let _write_guard = self.write_lock.lock().unwrap();
        let snaps: Vec<PersistSnap> = {
            let mut st = self.state.lock().unwrap();
            st.take_all_dirty()
        };
        let mut first_err: Option<Error> = None;
        for (o, c, pairs) in snaps {
            if let Err(e) = CacheStorageHandle::write_snapshot(&self.cfg, &o, &c, pairs) {
                eprintln!("[stor] persist_all_origins failed for {o}/{c}: {e}");
                {
                    let mut st = self.state.lock().unwrap();
                    st.dirty.insert((o, c));
                }
                if first_err.is_none() {
                    first_err = Some(e);
                }
            }
        }
        match first_err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    pub fn clear_origin(&self, origin: &str) {
        let removed_bytes = {
            let _write_guard = self.write_lock.lock().unwrap();
            let bytes = {
                let mut st = self.state.lock().unwrap();
                let bytes = st.origins.remove(origin).map(|o| o.total_bytes).unwrap_or(0);
                st.global_bytes = st.global_bytes.saturating_sub(bytes);
                st.loaded.remove(origin);
                st.dirty.retain(|(o, _)| o != origin);
                bytes
            };
            let _ = std::fs::remove_dir_all(self.cfg.origin_dir(origin));
            bytes
        };
        self.load_locks.lock().unwrap().remove(origin);
        if removed_bytes > 0 {
            if let Some(qm) = self.cfg.quota_manager.lock().unwrap().clone() {
                qm.subtract_usage_str(origin, StorageType::CacheStorage, removed_bytes as u64);
            }
        }
    }
}

impl Drop for CacheStorage {
    fn drop(&mut self) {
        let _write_guard = self.write_lock.lock().unwrap();
        let snaps: Vec<PersistSnap> = {
            let mut st = self.state.lock().unwrap();
            st.take_all_dirty()
        };
        for (o, c, p) in snaps {
            if let Err(e) = CacheStorageHandle::write_snapshot(&self.cfg, &o, &c, p) {
                eprintln!("[stor] cache persist on drop failed for {o}/{c}: {e}");
            }
        }
    }
}

/// Percent-encode a string into a single filesystem-safe path component.
///
/// KYVELIX-W129A: cache names (page-chosen via `caches.open(name)`) and origin
/// strings are used directly as on-disk path components
/// (`{origin}/{cache}.json`). Used verbatim, a name such as
/// `../../etc/passwd` or `/etc/passwd` escapes the storage root (path
/// traversal). Encoding every byte outside `[A-Za-z0-9._-]` as `%XX`
/// guarantees the result is one path component with no separator, NUL, or
/// control byte. Reversible via [`decode_path_component`].
///
/// A *leading* `.` is also encoded: a component of `.` or `..` resolves to a
/// directory, and `Path::with_extension` derives a degenerate stem from
/// `".json"`/`"..json"` file names (a path with no file name at all), which
/// turns the atomic-write temp file into `EISDIR`. Encoding the leading dots
/// keeps every generated file name a plain file.
fn encode_path_component(s: &str) -> String {
    let bytes = s.as_bytes();
    let leading_dots = bytes.iter().take_while(|&&b| b == b'.').count();
    let mut out = String::with_capacity(bytes.len());
    for (i, &b) in bytes.iter().enumerate() {
        if b.is_ascii_alphanumeric() || (matches!(b, b'.' | b'_' | b'-') && i >= leading_dots) {
            out.push(b as char);
        } else {
            out.push('%');
            out.push_str(&format!("{:02X}", b));
        }
    }
    out
}

/// Reverse [`encode_path_component`]. An incomplete or non-hex `%` sequence
/// (only reachable from a hand-edited file name) is kept literal rather than
/// dropped, so decoding never panics or silently truncates a name.
fn decode_path_component(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16);
            let lo = (bytes[i + 2] as char).to_digit(16);
            if let (Some(h), Some(l)) = (hi, lo) {
                out.push((h * 16 + l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn now_epoch() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use http::{Request, Response, StatusCode};

    #[test]
    fn cache_storage_basic() {
        let dir = tempfile::tempdir().unwrap();
        let cs = CacheStorage::new(dir.path()).unwrap();

        let handle = cs.get_handle("https://example.com");

        let req = Request::builder()
            .uri("https://example.com/resource")
            .method("GET")
            .body(Bytes::new())
            .unwrap();

        let resp = Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "text/plain")
            .body(Bytes::from("hello world"))
            .unwrap();

        handle.put("my-cache", &req, &resp).unwrap();

        let matched = handle.match_request("my-cache", &req);
        assert!(matched.is_some());
        let matched = matched.unwrap();
        assert_eq!(matched.status(), StatusCode::OK);
        assert_eq!(matched.headers().get("content-type").unwrap(), "text/plain");
        assert_eq!(std::str::from_utf8(matched.body()).unwrap(), "hello world");

        assert!(handle.delete("my-cache", &req));
        assert!(handle.match_request("my-cache", &req).is_none());
    }

    #[test]
    fn cache_storage_different_methods() {
        let dir = tempfile::tempdir().unwrap();
        let cs = CacheStorage::new(dir.path()).unwrap();

        let handle = cs.get_handle("https://example.com");

        let get_req = Request::builder()
            .uri("https://example.com/resource")
            .method("GET")
            .body(Bytes::new())
            .unwrap();

        let post_req = Request::builder()
            .uri("https://example.com/resource")
            .method("POST")
            .body(Bytes::from("data"))
            .unwrap();

        let resp = Response::builder()
            .status(StatusCode::OK)
            .body(Bytes::from("response"))
            .unwrap();

        handle.put("cache", &get_req, &resp).unwrap();
        handle.put("cache", &post_req, &resp).unwrap();

        assert_eq!(handle.keys("cache").len(), 2);
    }

    #[test]
    fn cache_storage_origin_byte_cap_evicts_oldest() {
        let dir = tempfile::tempdir().unwrap();
        let cs = CacheStorage::new(dir.path()).unwrap();
        let handle = cs.get_handle("https://example.com");

        let mk = |url: &str, body: &[u8]| {
            let req = Request::builder().uri(url).method("GET").body(Bytes::new()).unwrap();
            let resp = Response::builder()
                .status(StatusCode::OK)
                .body(Bytes::from(body.to_vec()))
                .unwrap();
            (req, resp)
        };
        let big = vec![b'x'; 8 * 1024 * 1024];
        for i in 0..10 {
            let (req, resp) = mk(&format!("https://example.com/r{i}"), &big);
            handle.put("c", &req, &resp).unwrap();
        }
        let keys = handle.keys("c");
        assert!(keys.len() < 10, "expected eviction, got {} entries", keys.len());
        let (req_last, _) = mk("https://example.com/r9", b"");
        assert!(handle.match_request("c", &req_last).is_some(), "newest entry was evicted");
    }

    #[test]
    fn cache_storage_delete_cache() {
        let dir = tempfile::tempdir().unwrap();
        let cs = CacheStorage::new(dir.path()).unwrap();

        let handle = cs.get_handle("https://example.com");

        let req = Request::builder()
            .uri("https://example.com/resource")
            .method("GET")
            .body(Bytes::new())
            .unwrap();

        let resp = Response::builder()
            .status(StatusCode::OK)
            .body(Bytes::from("response"))
            .unwrap();

        handle.put("cache1", &req, &resp).unwrap();
        handle.put("cache2", &req, &resp).unwrap();

        assert!(handle.delete_cache("cache1"));
        assert!(handle.match_request("cache1", &req).is_none());
        assert!(handle.match_request("cache2", &req).is_some());
    }

    #[test]
    fn cache_storage_get_handle_keeps_unpersisted_puts() {
        let dir = tempfile::tempdir().unwrap();
        let cs = CacheStorage::new(dir.path()).unwrap();

        let req = Request::builder()
            .uri("https://example.com/resource")
            .method("GET")
            .body(Bytes::new())
            .unwrap();
        let resp = Response::builder()
            .status(StatusCode::OK)
            .body(Bytes::from("unpersisted"))
            .unwrap();

        let handle = cs.get_handle("https://example.com");
        handle.put("c", &req, &resp).unwrap();

        let handle2 = cs.get_handle("https://example.com");
        let matched = handle2.match_request("c", &req);
        assert!(matched.is_some(), "unpersisted put was clobbered by the disk reload");
        assert_eq!(std::str::from_utf8(matched.unwrap().body()).unwrap(), "unpersisted");
    }

    #[test]
    fn cache_storage_delete_cache_survives_get_handle() {
        let dir = tempfile::tempdir().unwrap();
        let cs = CacheStorage::new(dir.path()).unwrap();

        let req = Request::builder()
            .uri("https://example.com/resource")
            .method("GET")
            .body(Bytes::new())
            .unwrap();
        let resp = Response::builder()
            .status(StatusCode::OK)
            .body(Bytes::from("persisted"))
            .unwrap();

        let handle = cs.get_handle("https://example.com");
        handle.put("c", &req, &resp).unwrap();
        handle.persist_all().unwrap();

        assert!(handle.delete_cache("c"));

        let handle2 = cs.get_handle("https://example.com");
        assert!(!handle2.list_caches().contains(&"c".to_string()));
        assert!(handle2.match_request("c", &req).is_none());
    }

    #[test]
    fn cache_storage_persist_reload_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let req = Request::builder()
            .uri("https://example.com/resource")
            .method("GET")
            .body(Bytes::new())
            .unwrap();
        let resp = Response::builder()
            .status(StatusCode::OK)
            .body(Bytes::from("persisted"))
            .unwrap();

        {
            let cs = CacheStorage::new(dir.path()).unwrap();
            let handle = cs.get_handle("https://example.com");
            handle.put("c", &req, &resp).unwrap();
            handle.persist_all().unwrap();
        }

        let cs2 = CacheStorage::new(dir.path()).unwrap();
        let handle2 = cs2.get_handle("https://example.com");
        assert_eq!(handle2.list_caches(), vec!["c".to_string()]);
        let matched = handle2.match_request("c", &req).unwrap();
        assert_eq!(std::str::from_utf8(matched.body()).unwrap(), "persisted");
    }

    #[test]
    fn encode_decode_path_component_roundtrip() {
        for s in [
            "ok-name",
            "my cache",
            "../../etc/passwd",
            "/etc/passwd",
            "..",
            ".",
            "...",
            ".hidden",
            "a/b/c",
            "with%percent",
            "café/☃",
            "",
        ] {
            let enc = encode_path_component(s);
            assert!(!enc.contains('/') && !enc.contains('\\') && !enc.contains('\0'), "encoded {s:?} -> {enc:?} has a separator");
            let file_name = format!("{enc}.json");
            assert!(file_name != "." && file_name != "..", "encoded {s:?} yields a directory name");
            let tmp = std::path::Path::new(&file_name).with_extension("json.tmp");
            assert!(tmp.file_name().is_some(), "encoded {s:?} yields a temp path with no file name");
            assert_eq!(decode_path_component(&enc), s, "round-trip failed for {s:?}");
        }
    }

    #[test]
    fn cache_storage_cache_name_path_traversal_is_contained() {
        let dir = tempfile::tempdir().unwrap();
        let cs = CacheStorage::new(dir.path()).unwrap();
        let handle = cs.get_handle("https://example.com");

        let req = Request::builder()
            .uri("https://example.com/r")
            .method("GET")
            .body(Bytes::new())
            .unwrap();
        let resp = Response::builder()
            .status(StatusCode::OK)
            .body(Bytes::from("secret"))
            .unwrap();

        let names = [
            "../../../../etc/evil",
            "/etc/evil",
            "..",
            ".",
            "...",
            ".hidden",
            "a/b/c",
            "ok-name",
            "",
        ];
        for name in names {
            handle.put(name, &req, &resp).unwrap();
        }
        handle.persist_all().unwrap();

        assert!(!dir.path().join("etc").exists(), "cache name escaped the storage root");
        assert!(!dir.path().join("origins").join("etc").exists());

        let origin_dir = dir.path().join("origins").join(encode_path_component("https://example.com"));
        let files: Vec<String> = std::fs::read_dir(&origin_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(files.len(), names.len(), "unexpected files: {files:?}");
        for f in &files {
            assert!(!f.contains('/') && !f.contains('\\'), "unsafe file name: {f}");
        }

        let cs2 = CacheStorage::new(dir.path()).unwrap();
        let handle2 = cs2.get_handle("https://example.com");
        for name in names {
            assert!(
                handle2.match_request(name, &req).is_some(),
                "cache {name:?} did not round-trip through the encoded file name"
            );
        }

        assert!(handle2.delete_cache("../../../../etc/evil"));
        assert!(handle2.match_request("../../../../etc/evil", &req).is_none());
        assert!(!dir.path().join("etc").exists());
    }

    #[test]
    fn cache_storage_duplicate_headers_merge_per_rfc() {
        let dir = tempfile::tempdir().unwrap();
        let cs = CacheStorage::new(dir.path()).unwrap();
        let handle = cs.get_handle("https://example.com");

        let req = Request::builder()
            .uri("https://example.com/r")
            .method("GET")
            .body(Bytes::new())
            .unwrap();
        let resp = Response::builder()
            .status(StatusCode::OK)
            .header("link", "</a>; rel=preload")
            .header("link", "</b>; rel=preload")
            .header("set-cookie", "a=1; Path=/")
            .header("set-cookie", "b=2; Path=/")
            .header("content-type", "text/plain")
            .body(Bytes::from("x"))
            .unwrap();
        handle.put("c", &req, &resp).unwrap();

        let matched = handle.match_request("c", &req).unwrap();
        assert_eq!(matched.headers().get_all("link").iter().count(), 1, "link must be merged");
        assert_eq!(
            matched.headers().get("link").unwrap(),
            "</a>; rel=preload, </b>; rel=preload"
        );
        assert_eq!(matched.headers().get_all("set-cookie").iter().count(), 2, "set-cookie must not be merged");
        assert_eq!(matched.headers().get("content-type").unwrap(), "text/plain");

        handle.persist_all().unwrap();
        let cs2 = CacheStorage::new(dir.path()).unwrap();
        let matched2 = cs2.get_handle("https://example.com").match_request("c", &req).unwrap();
        assert_eq!(matched2.headers().get_all("link").iter().count(), 1);
        assert_eq!(matched2.headers().get_all("set-cookie").iter().count(), 2);
    }

    // ---- W559A new tests ----

    fn mk(url: &str, body: &[u8]) -> (Request<Bytes>, Response<Bytes>) {
        let req = Request::builder().uri(url).method("GET").body(Bytes::new()).unwrap();
        let resp = Response::builder()
            .status(StatusCode::OK)
            .body(Bytes::from(body.to_vec()))
            .unwrap();
        (req, resp)
    }

    /// W559A: global byte cap evicts oldest entries across origins.
    #[test]
    fn cache_storage_global_cap_across_origins() {
        let dir = tempfile::tempdir().unwrap();
        // entry bytes = body + 256
        let cs = CacheStorage::with_caps(dir.path(), 1000, 1200).unwrap();
        let ha = cs.get_handle("https://a.test");
        let hb = cs.get_handle("https://b.test");
        let body = vec![b'a'; 400]; // 656 bytes/entry
        let (ra, sa) = mk("https://a.test/1", &body);
        ha.put("c", &ra, &sa).unwrap();
        let (rb, sb) = mk("https://b.test/1", &body);
        hb.put("c", &rb, &sb).unwrap();
        // 656 + 656 = 1312 > 1200 → A's older entry evicted, B survives.
        assert!(ha.match_request("c", &ra).is_none(), "global cap must evict oldest origin entry");
        assert!(hb.match_request("c", &rb).is_some());
    }

    /// W559A: origin eviction is LRU (match touches recency).
    #[test]
    fn cache_storage_lru_eviction() {
        let dir = tempfile::tempdir().unwrap();
        let cs = CacheStorage::with_caps(dir.path(), 1000, 100_000).unwrap();
        let h = cs.get_handle("https://example.com");
        let body = vec![b'z'; 200]; // 456 bytes/entry; 2 = 912 <= 1000
        let (r1, s1) = mk("https://example.com/r1", &body);
        h.put("c", &r1, &s1).unwrap();
        let (r2, s2) = mk("https://example.com/r2", &body);
        h.put("c", &r2, &s2).unwrap();
        // Touch r1 → r2 becomes the oldest.
        assert!(h.match_request("c", &r1).is_some());
        let (r3, s3) = mk("https://example.com/r3", &body);
        h.put("c", &r3, &s3).unwrap();
        assert!(h.match_request("c", &r1).is_some(), "recently touched entry must survive");
        assert!(h.match_request("c", &r2).is_none(), "least recently used entry must be evicted");
        assert!(h.match_request("c", &r3).is_some());
    }

    /// W559A: mutations are persisted automatically when the handle/store
    /// closes (no explicit persist call needed).
    #[test]
    fn cache_storage_persists_on_handle_drop() {
        let dir = tempfile::tempdir().unwrap();
        let req = Request::builder()
            .uri("https://example.com/x")
            .method("GET")
            .body(Bytes::new())
            .unwrap();
        let resp = Response::builder()
            .status(StatusCode::OK)
            .body(Bytes::from(vec![7u8; 1024]))
            .unwrap();
        {
            let cs = CacheStorage::new(dir.path()).unwrap();
            let h = cs.get_handle("https://example.com");
            h.put("autosave", &req, &resp).unwrap();
            // handle + store drop at scope end
        }
        let cs2 = CacheStorage::new(dir.path()).unwrap();
        let h2 = cs2.get_handle("https://example.com");
        let got = h2.match_request("autosave", &req).expect("cache must persist on close");
        assert_eq!(got.body().as_ref(), &vec![7u8; 1024][..]);
    }

    /// W559A: concurrent puts/reads across threads/origins are safe and all
    /// entries are retained under the caps.
    #[test]
    fn cache_storage_concurrent_puts() {
        let dir = tempfile::tempdir().unwrap();
        let cs = Arc::new(CacheStorage::new(dir.path()).unwrap());
        let mut threads = Vec::new();
        for t in 0..4 {
            let cs = cs.clone();
            threads.push(std::thread::spawn(move || {
                let origin = format!("https://o{t}.test");
                for i in 0..100 {
                    let h = cs.get_handle(&origin);
                    let (req, resp) = mk(&format!("{origin}/r{i}"), b"payload");
                    h.put("c", &req, &resp).unwrap();
                    assert!(h.match_request("c", &req).is_some());
                    // drop handle each iteration → flushes dirty caches
                }
            }));
        }
        for th in threads {
            th.join().unwrap();
        }
        for t in 0..4 {
            let h = cs.get_handle(&format!("https://o{t}.test"));
            assert_eq!(h.keys("c").len(), 100, "origin {t} lost entries under concurrency");
        }
    }

    /// W559A: legacy JSON byte-array body format still deserializes.
    #[test]
    fn cache_storage_legacy_body_array_loads() {
        let dir = tempfile::tempdir().unwrap();
        let cs = CacheStorage::new(dir.path()).unwrap();
        let origin = "https://legacy.test";
        let origin_dir = dir.path().join("origins").join(encode_path_component(origin));
        std::fs::create_dir_all(&origin_dir).unwrap();
        let key = CacheKey {
            cache_name: "c".into(),
            url: "https://legacy.test/x".into(),
            method: "GET".into(),
            body_hash: format!("{:x}", Sha256::digest(b"")),
        };
        let entry = CachedResponse {
            status: 200,
            headers: vec![("content-type".into(), "text/plain".into())],
            body: b"legacy".to_vec(),
            created_at: 1,
            url: "https://legacy.test/x".into(),
        };
        // Simulate legacy writer: body as array of integers.
        let legacy = serde_json::json!([[
            key,
            {
                "status": entry.status,
                "headers": entry.headers,
                "body": entry.body,
                "created_at": entry.created_at,
                "url": entry.url,
            }
        ]]);
        std::fs::write(origin_dir.join("c.json"), legacy.to_string()).unwrap();
        let h = cs.get_handle(origin);
        let (req, _) = mk("https://legacy.test/x", b"");
        let got = h.match_request("c", &req).expect("legacy cache must load");
        assert_eq!(got.body().as_ref(), b"legacy");
    }


    // ---- W573A tests: load_locks pruning + cross-origin LRU ----

    fn rss_bytes() -> usize {
        let s = std::fs::read_to_string("/proc/self/statm").unwrap_or_default();
        let pages: usize = s.split_whitespace().nth(1).and_then(|v| v.parse().ok()).unwrap_or(0);
        pages * 4096
    }

    /// W573A: per-origin load locks are removed after the load completes, so
    /// visiting many origins does not accumulate map entries or memory.
    #[test]
    fn w573a_load_locks_pruned_across_many_origins() {
        let dir = tempfile::tempdir().unwrap();
        let cs = CacheStorage::with_caps(dir.path(), 1 << 20, 1 << 30).unwrap();
        let rss0 = rss_bytes();
        for i in 0..2000 {
            let h = cs.get_handle(&format!("https://origin-{i}.example"));
            drop(h);
        }
        let rss1 = rss_bytes();
        let entries = cs.load_locks.lock().unwrap().len();
        println!("w573a load_locks entries={entries} rss_delta={} B (2000 origins)", rss1.saturating_sub(rss0));
        assert_eq!(entries, 0, "load_locks must be pruned after loads complete");
        assert_eq!(cs.state.lock().unwrap().origins.len(), CACHE_STORAGE_MAX_ORIGINS);
    }

    /// W573A: concurrent loaders share/release the per-origin lock without
    /// leaking entries.
    #[test]
    fn w573a_load_locks_pruned_concurrent() {
        let dir = tempfile::tempdir().unwrap();
        let cs = Arc::new(CacheStorage::new(dir.path()).unwrap());
        let mut threads = Vec::new();
        for t in 0..8 {
            let cs = cs.clone();
            threads.push(std::thread::spawn(move || {
                for i in 0..200 {
                    let origin = format!("https://c{}.test", (i + t) % 50);
                    let _ = cs.get_handle(&origin);
                }
            }));
        }
        for th in threads {
            th.join().unwrap();
        }
        assert_eq!(cs.load_locks.lock().unwrap().len(), 0, "load_locks leaked after concurrent loads");
    }

    /// W573A: when the origin cap is reached, the least-recently-used origin
    /// is evicted (match/put touch recency), not an arbitrary HashMap key.
    #[test]
    fn w573a_origin_eviction_is_lru() {
        let dir = tempfile::tempdir().unwrap();
        let cs = CacheStorage::with_caps(dir.path(), 1 << 20, 1 << 30).unwrap();
        let mut reqs = Vec::new();
        for i in 0..CACHE_STORAGE_MAX_ORIGINS {
            let origin = format!("https://lru-{i:04}.example");
            let (req, resp) = mk(&format!("{origin}/x"), b"v");
            let h = cs.get_handle(&origin);
            h.put("c", &req, &resp).unwrap();
            reqs.push((origin, req));
        }
        // Touch origin 0 → origin 1 becomes the least recently used.
        let touched = cs.get_handle(&reqs[0].0);
        assert!(touched.match_request("c", &reqs[0].1).is_some());
        drop(touched);
        {
            let st = cs.state.lock().unwrap();
            assert!(st.origins.contains_key(&reqs[0].0));
            assert_eq!(st.origins.len(), CACHE_STORAGE_MAX_ORIGINS);
        }
        // Insert one more origin → caps trigger eviction of the LRU origin (#1).
        let extra = "https://lru-extra.example";
        let h = cs.get_handle(extra);
        drop(h);
        let st = cs.state.lock().unwrap();
        assert!(st.origins.contains_key(&reqs[0].0), "recently touched origin must survive");
        assert!(!st.origins.contains_key(&reqs[1].0), "least recently used origin must be evicted");
        assert!(st.origins.contains_key(extra));
        assert_eq!(st.origins.len(), CACHE_STORAGE_MAX_ORIGINS);
    }

    /// W573A: evicting an origin with unflushed dirty caches persists them to
    /// disk first so data is not lost and stale dirty keys cannot delete files.
    #[test]
    /// W579A: persist_all_origins drains the dirty map completely and writes
    /// every dirty cache so a fresh store reloads all entries.
    #[test]
    fn w579a_persist_all_drains_dirty_and_persists_complete() {
        let dir = tempfile::tempdir().unwrap();
        let cs = CacheStorage::with_caps(dir.path(), 1 << 30, 1 << 30).unwrap();
        let mut handles = Vec::new();
        let origins = 12usize;
        let caches = 3usize;
        let entries = 4usize;
        for o in 0..origins {
            let origin = format!("https://drain-{o}.example");
            let h = cs.get_handle(&origin);
            for c in 0..caches {
                for e in 0..entries {
                    let (req, resp) = mk(&format!("{origin}/{c}/{e}"), format!("v-{o}-{c}-{e}").as_bytes());
                    h.put(&format!("c{c}"), &req, &resp).unwrap();
                }
            }
            handles.push(h);
        }
        assert_eq!(
            cs.state.lock().unwrap().dirty.len(),
            origins * caches,
            "all caches should be dirty before persist"
        );
        cs.persist_all_origins().unwrap();
        assert!(cs.state.lock().unwrap().dirty.is_empty(), "dirty map must be drained");

        let cs2 = CacheStorage::with_caps(dir.path(), 1 << 30, 1 << 30).unwrap();
        for o in 0..origins {
            let origin = format!("https://drain-{o}.example");
            let h = cs2.get_handle(&origin);
            for c in 0..caches {
                assert_eq!(h.keys(&format!("c{c}")).len(), entries, "cache c{c} count for {origin}");
                for e in 0..entries {
                    let (req, _) = mk(&format!("{origin}/{c}/{e}"), b"");
                    let got = h
                        .match_request(&format!("c{c}"), &req)
                        .unwrap_or_else(|| panic!("missing {origin}/{c}/{e}"));
                    assert_eq!(got.body().as_ref(), format!("v-{o}-{c}-{e}").as_bytes());
                }
            }
        }
        // Handles still alive: later Drop flush sees an empty dirty map.
        drop(handles);
        assert!(cs.state.lock().unwrap().dirty.is_empty());
    }

    /// W579A: the lock-held snapshot phase is O(dirty keys), not O(cached
    /// bytes): 128 dirty caches (~50MB of bodies) snapshot in microseconds.
    #[test]
    fn w579a_snapshot_phase_does_not_copy_cached_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let cs = CacheStorage::with_caps(dir.path(), 1 << 30, 1 << 30).unwrap();
        let body = vec![b'x'; 8192];
        let mut handles = Vec::new();
        for o in 0..64usize {
            let origin = format!("https://snap-{o:03}.example");
            let h = cs.get_handle(&origin);
            for c in 0..2usize {
                for e in 0..48usize {
                    let (req, resp) = mk(&format!("{origin}/{c}/{e}"), &body);
                    h.put(&format!("c{c}"), &req, &resp).unwrap();
                }
            }
            handles.push(h);
        }
        let t0 = std::time::Instant::now();
        let snaps = {
            let mut st = cs.state.lock().unwrap();
            st.take_all_dirty()
        };
        let elapsed = t0.elapsed();
        println!(
            "w579a take_all_dirty dirty={} elapsed_us={:.1}",
            snaps.len(),
            elapsed.as_secs_f64() * 1e6
        );
        assert_eq!(snaps.len(), 128);
        assert!(cs.state.lock().unwrap().dirty.is_empty());
        assert!(elapsed.as_micros() < 50_000, "snapshot phase should be O(dirty keys), took {:?}", elapsed);
        drop(handles);
    }

    fn w573a_origin_eviction_persists_dirty_victim() {
        let dir = tempfile::tempdir().unwrap();
        let cs = CacheStorage::with_caps(dir.path(), 1 << 20, 1 << 30).unwrap();
        let origin_a = "https://victim.example";
        let (req, resp) = mk(&format!("{origin_a}/x"), b"dirty-data");
        let h_a = cs.get_handle(origin_a);
        h_a.put("c", &req, &resp).unwrap(); // dirty, handle kept alive (no Drop flush yet)
        for i in 0..(CACHE_STORAGE_MAX_ORIGINS - 1) {
            let h = cs.get_handle(&format!("https://fill-{i:04}.example"));
            drop(h);
        }
        // One more origin forces eviction of origin_a (oldest last_used).
        let _ = cs.get_handle("https://trigger.example");
        {
            let st = cs.state.lock().unwrap();
            assert!(!st.origins.contains_key(origin_a), "victim origin should be evicted");
        }
        // Dirty data was flushed before eviction → a fresh store can reload it.
        let cs2 = CacheStorage::with_caps(dir.path(), 1 << 20, 1 << 30).unwrap();
        let h2 = cs2.get_handle(origin_a);
        let got = h2.match_request("c", &req).expect("dirty victim cache must be persisted before eviction");
        assert_eq!(got.body().as_ref(), b"dirty-data");
        drop(h_a);
    }
}
