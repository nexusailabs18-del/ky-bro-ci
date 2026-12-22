//! SessionStorage: per-tab, per-origin String→String map (no persistence).

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use kyvelix_core::security::origin::Origin;

use crate::quota::{QuotaManager, StorageType};
use crate::{Error, Result};

/// W559A: per-origin quota for sessionStorage (matches QuotaManager default).
pub const SESSION_STORAGE_QUOTA_BYTES: usize = 5 * 1024 * 1024;
/// W559A: bounds on live tabs and per-tab origins.
const MAX_TABS: usize = 256;
const MAX_ORIGINS_PER_TAB: usize = 64;

struct SessionOrigin {
    data: HashMap<String, String>,
    bytes: usize,
}

impl SessionOrigin {
    fn new() -> Self {
        Self { data: HashMap::new(), bytes: 0 }
    }

    fn entry_size(k: &str, v: &str) -> usize {
        k.len() + v.len()
    }
}

/// Handle to a specific tab+origin's sessionStorage.
pub struct KvHandle {
    tab_id: u64,
    origin: Origin,
    storage: Arc<Mutex<SessionOrigin>>,
    quota: usize,
    quota_manager: Option<Arc<QuotaManager>>,
}

impl Clone for KvHandle {
    fn clone(&self) -> Self {
        Self {
            tab_id: self.tab_id,
            origin: self.origin.clone(),
            storage: self.storage.clone(),
            quota: self.quota,
            quota_manager: self.quota_manager.clone(),
        }
    }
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
            .map(|v| SessionOrigin::entry_size(&key, v))
            .unwrap_or(0);
        let new_entry = SessionOrigin::entry_size(&key, &value);
        let new_size = storage.bytes - old_entry + new_entry;
        if new_size > self.quota {
            return Err(Error::QuotaExceeded {
                origin: self.origin.serialize(),
                used: new_size,
                limit: self.quota,
            });
        }
        storage.data.insert(key, value);
        let delta = new_size as isize - storage.bytes as isize;
        storage.bytes = new_size;
        drop(storage);
        if let Some(qm) = &self.quota_manager {
            if delta >= 0 {
                qm.add_usage(&self.origin, StorageType::SessionStorage, delta as u64);
            } else {
                qm.subtract_usage(&self.origin, StorageType::SessionStorage, (-delta) as u64);
            }
        }
        Ok(())
    }

    pub fn remove(&self, key: &str) -> bool {
        let mut storage = self.storage.lock().unwrap();
        let Some(v) = storage.data.remove(key) else { return false };
        let size = SessionOrigin::entry_size(key, &v);
        storage.bytes = storage.bytes.saturating_sub(size);
        drop(storage);
        if let Some(qm) = &self.quota_manager {
            qm.subtract_usage(&self.origin, StorageType::SessionStorage, size as u64);
        }
        true
    }

    pub fn clear(&self) {
        let mut storage = self.storage.lock().unwrap();
        let old = storage.bytes;
        storage.data.clear();
        storage.bytes = 0;
        drop(storage);
        if old > 0 {
            if let Some(qm) = &self.quota_manager {
                qm.subtract_usage(&self.origin, StorageType::SessionStorage, old as u64);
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
        self.storage.lock().unwrap().data.clone()
    }

    pub fn used_bytes(&self) -> usize {
        self.storage.lock().unwrap().bytes
    }

    pub fn quota_bytes(&self) -> usize {
        self.quota
    }

    pub fn tab_id(&self) -> u64 {
        self.tab_id
    }
}

struct TabEntry {
    origins: HashMap<String, Arc<Mutex<SessionOrigin>>>,
    last_used: u64,
}

/// SessionStorage manager: per-tab, per-origin maps.
pub struct SessionStorage {
    tabs: Mutex<HashMap<u64, TabEntry>>,
    quota: usize,
    max_tabs: usize,
    next_use: AtomicU64,
    quota_manager: Mutex<Option<Arc<QuotaManager>>>,
}

impl SessionStorage {
    pub fn new() -> Self {
        Self::with_limits(SESSION_STORAGE_QUOTA_BYTES, MAX_TABS)
    }

    /// W559A: configurable quota / live-tab cap (tests).
    pub fn with_limits(quota: usize, max_tabs: usize) -> Self {
        Self {
            tabs: Mutex::new(HashMap::new()),
            quota,
            max_tabs: max_tabs.max(1),
            next_use: AtomicU64::new(1),
            quota_manager: Mutex::new(None),
        }
    }

    /// W559A: attach the shared QuotaManager for usage accounting.
    pub fn set_quota_manager(&self, qm: Arc<QuotaManager>) {
        *self.quota_manager.lock().unwrap() = Some(qm);
    }

    pub fn get_handle(&self, tab_id: u64, origin: &Origin) -> KvHandle {
        let origin_str = origin.serialize();
        let use_seq = self.next_use.fetch_add(1, Ordering::Relaxed);
        let storage = {
            let mut tabs = self.tabs.lock().unwrap();
            if !tabs.contains_key(&tab_id) && tabs.len() >= self.max_tabs {
                if let Some(oldest) = tabs
                    .iter()
                    .filter(|(tid, _)| **tid != tab_id)
                    .min_by_key(|(_, t)| t.last_used)
                    .map(|(tid, _)| *tid)
                {
                    tabs.remove(&oldest);
                }
            }
            let tab = tabs.entry(tab_id).or_insert_with(|| TabEntry {
                origins: HashMap::new(),
                last_used: use_seq,
            });
            tab.last_used = use_seq;
            if !tab.origins.contains_key(&origin_str) && tab.origins.len() >= MAX_ORIGINS_PER_TAB {
                if let Some(k) = tab.origins.keys().find(|k| **k != origin_str).cloned() {
                    tab.origins.remove(&k);
                }
            }
            tab.origins
                .entry(origin_str)
                .or_insert_with(|| Arc::new(Mutex::new(SessionOrigin::new())))
                .clone()
        };

        KvHandle {
            tab_id,
            origin: origin.clone(),
            storage,
            quota: self.quota,
            quota_manager: self.quota_manager.lock().unwrap().clone(),
        }
    }

    /// W559A: close a tab (navigation teardown / session end).
    pub fn clear_tab(&self, tab_id: u64) {
        let removed = self.tabs.lock().unwrap().remove(&tab_id);
        if let (Some(tab), Some(qm)) = (removed, self.quota_manager.lock().unwrap().clone()) {
            for (origin_str, storage) in tab.origins {
                let bytes = storage.lock().unwrap().bytes;
                if bytes > 0 {
                    qm.subtract_usage_str(&origin_str, StorageType::SessionStorage, bytes as u64);
                }
            }
        }
    }

    pub fn clear_origin(&self, tab_id: u64, origin: &Origin) {
        let origin_str = origin.serialize();
        let removed = self
            .tabs
            .lock()
            .unwrap()
            .get_mut(&tab_id)
            .and_then(|tab| tab.origins.remove(&origin_str));
        if let (Some(storage), Some(qm)) = (removed, self.quota_manager.lock().unwrap().clone()) {
            let bytes = storage.lock().unwrap().bytes;
            if bytes > 0 {
                qm.subtract_usage_str(&origin_str, StorageType::SessionStorage, bytes as u64);
            }
        }
    }

    /// W559A: drop one origin's sessionStorage across every live tab.
    pub fn clear_origin_all_tabs(&self, origin: &Origin) {
        let origin_str = origin.serialize();
        let mut removed = Vec::new();
        {
            let mut tabs = self.tabs.lock().unwrap();
            for tab in tabs.values_mut() {
                if let Some(storage) = tab.origins.remove(&origin_str) {
                    removed.push(storage);
                }
            }
        }
        if let Some(qm) = self.quota_manager.lock().unwrap().clone() {
            for storage in removed {
                let bytes = storage.lock().unwrap().bytes;
                if bytes > 0 {
                    qm.subtract_usage_str(&origin_str, StorageType::SessionStorage, bytes as u64);
                }
            }
        }
    }

    /// W559A: clear all session storage (new browsing session).
    pub fn clear_all(&self) {
        let tabs = std::mem::take(&mut *self.tabs.lock().unwrap());
        if let Some(qm) = self.quota_manager.lock().unwrap().clone() {
            for tab in tabs.values() {
                for (origin_str, storage) in &tab.origins {
                    let bytes = storage.lock().unwrap().bytes;
                    if bytes > 0 {
                        qm.subtract_usage_str(origin_str, StorageType::SessionStorage, bytes as u64);
                    }
                }
            }
        }
    }

    /// Number of live tabs (bounded by the tab cap).
    pub fn tab_count(&self) -> usize {
        self.tabs.lock().unwrap().len()
    }
}

impl Default for SessionStorage {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kyvelix_core::security::origin::Origin;
    use url::Url;

    fn test_origin() -> Origin {
        Origin::from_url(&Url::parse("https://example.com").unwrap()).unwrap()
    }

    #[test]
    fn session_storage_basic() {
        let ss = SessionStorage::new();
        let origin = test_origin();

        let handle1 = ss.get_handle(1, &origin);
        let handle2 = ss.get_handle(1, &origin); // Same tab, same origin
        let handle3 = ss.get_handle(2, &origin); // Different tab

        assert!(handle1.set("key1".into(), "value1".into()).is_ok());
        assert_eq!(handle2.get("key1"), Some("value1".into())); // Shared within tab
        assert_eq!(handle3.get("key1"), None); // Isolated per tab

        handle1.set("key2".into(), "value2".into()).unwrap();
        assert_eq!(handle2.len(), 2);

        handle1.remove("key1");
        assert_eq!(handle2.get("key1"), None);
    }

    #[test]
    fn session_storage_clear_tab() {
        let ss = SessionStorage::new();
        let origin = test_origin();

        let handle = ss.get_handle(1, &origin);
        handle.set("key1".into(), "value1".into()).unwrap();

        ss.clear_tab(1);

        let handle2 = ss.get_handle(1, &origin);
        assert_eq!(handle2.len(), 0);
    }

    /// W559A: per-origin byte quota enforced with incremental accounting.
    #[test]
    fn session_storage_quota() {
        let ss = SessionStorage::with_limits(14, 8);
        let origin = test_origin();
        let h = ss.get_handle(1, &origin);
        h.set("a".into(), "1234567890".into()).unwrap(); // 11 bytes
        assert_eq!(h.used_bytes(), 11);
        assert!(matches!(
            h.set("b".into(), "xyz".into()),
            Err(Error::QuotaExceeded { .. })
        ));
        h.set("a".into(), "1".into()).unwrap(); // shrink to 2
        assert_eq!(h.used_bytes(), 2);
        assert!(h.remove("a"));
        assert_eq!(h.used_bytes(), 0);
    }

    /// W559A: live tab map is bounded (oldest tab evicted).
    #[test]
    fn session_storage_tab_cap() {
        let ss = SessionStorage::with_limits(1024, 2);
        let origin = test_origin();
        ss.get_handle(1, &origin).set("a".into(), "1".into()).unwrap();
        let _ = ss.get_handle(2, &origin);
        let _ = ss.get_handle(3, &origin);
        assert_eq!(ss.tab_count(), 2);
        // Tab 1 was evicted.
        assert_eq!(ss.get_handle(1, &origin).len(), 0);
    }

    /// W559A: clear_origin_all_tabs / clear_all clear without leaks.
    #[test]
    fn session_storage_clear_all_origins() {
        let ss = SessionStorage::new();
        let origin = test_origin();
        ss.get_handle(1, &origin).set("k".into(), "v".into()).unwrap();
        ss.get_handle(2, &origin).set("k".into(), "v".into()).unwrap();
        ss.clear_origin_all_tabs(&origin);
        assert_eq!(ss.get_handle(1, &origin).len(), 0);
        assert_eq!(ss.get_handle(2, &origin).len(), 0);
        ss.get_handle(3, &origin).set("k".into(), "v".into()).unwrap();
        ss.clear_all();
        assert_eq!(ss.tab_count(), 0);
    }
}
