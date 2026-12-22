//! BlueprintCache: persists and retrieves blueprints with TTL and drift detection.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::blueprint::{Blueprint, BlueprintKey};

/// In-memory blueprint cache with optional disk persistence.
pub struct BlueprintCache {
    cache: Arc<RwLock<HashMap<BlueprintKey, CachedBlueprint>>>,
    persist_path: Option<PathBuf>,
    max_entries: usize,
}

/// Cached blueprint with metadata.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct CachedBlueprint {
    blueprint: Blueprint,
    access_count: u64,
    last_access: u64,
}

impl BlueprintCache {
    /// Creates a new in-memory cache.
    pub fn new(max_entries: usize) -> Self {
        Self {
            cache: Arc::new(RwLock::new(HashMap::new())),
            persist_path: None,
            max_entries,
        }
    }

    /// Creates a new cache with disk persistence.
    pub fn with_persistence(max_entries: usize, path: PathBuf) -> Self {
        let cache = Self::new(max_entries);
        let mut cache = cache;
        cache.persist_path = Some(path);
        cache.load_from_disk();
        cache
    }

    /// Stores a blueprint in the cache.
    pub fn put(&self, key: BlueprintKey, blueprint: Blueprint) {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();

        let mut cache = self.cache.write().unwrap();

        // Evict oldest if at capacity
        if cache.len() >= self.max_entries && !cache.contains_key(&key) {
            self.evict_oldest(&mut cache);
        }

        cache.insert(
            key,
            CachedBlueprint {
                blueprint,
                access_count: 1,
                last_access: now,
            },
        );

        self.persist_to_disk();
    }

    /// Retrieves a blueprint from the cache.
    pub fn get(&self, key: &BlueprintKey) -> Option<Blueprint> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();

        let mut cache = self.cache.write().unwrap();
        if let Some(cached) = cache.get_mut(key) {
            if cached.blueprint.is_valid() {
                cached.access_count += 1;
                cached.last_access = now;
                self.persist_to_disk();
                return Some(cached.blueprint.clone());
            } else {
                // Expired - remove
                cache.remove(key);
                self.persist_to_disk();
            }
        }
        None
    }

    /// Invalidates a blueprint in the cache.
    pub fn invalidate(&self, key: &BlueprintKey) {
        let mut cache = self.cache.write().unwrap();
        cache.remove(key);
        self.persist_to_disk();
    }

    /// Returns the number of entries in the cache.
    pub fn len(&self) -> usize {
        self.cache.read().unwrap().len()
    }

    /// Returns true if the cache is empty.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Clears all entries.
    pub fn clear(&self) {
        let mut cache = self.cache.write().unwrap();
        cache.clear();
        self.persist_to_disk();
    }

    /// Evicts the least recently used entry.
    fn evict_oldest(&self, cache: &mut HashMap<BlueprintKey, CachedBlueprint>) {
        if let Some(oldest_key) = cache
            .iter()
            .min_by_key(|(_, v)| v.last_access)
            .map(|(k, _)| k.clone())
        {
            cache.remove(&oldest_key);
        }
    }

    /// Persists cache to disk.
    fn persist_to_disk(&self) {
        if let Some(path) = &self.persist_path {
            let cache = self.cache.read().unwrap();
            let data: Vec<_> = cache.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
            if let Ok(json) = serde_json::to_vec(&data) {
                let _ = std::fs::write(path, json);
            }
        }
    }

    /// Loads cache from disk.
    fn load_from_disk(&mut self) {
        if let Some(path) = &self.persist_path {
            if let Ok(data) = std::fs::read(path) {
                if let Ok(entries) = serde_json::from_slice::<Vec<(BlueprintKey, CachedBlueprint)>>(&data) {
                    let mut cache = self.cache.write().unwrap();
                    let _now = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_secs();
                    for (key, cached) in entries {
                        if cached.blueprint.is_valid() {
                            cache.insert(key, cached);
                        }
                    }
                }
            }
        }
    }
}

impl Default for BlueprintCache {
    fn default() -> Self {
        Self::new(1000)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::blueprint::{Blueprint, BoundaryPattern, PayloadMode, PaginationHints};
    use url::Url;

    fn make_blueprint(item_count: usize) -> Blueprint {
        Blueprint::new(
            item_count,
            None,
            BoundaryPattern::default(),
            1000,
            None, // content_length
            0.9,
            None,
            None,
            PayloadMode::M1,
            None,
            false,
            PaginationHints::default(),
            3600,
        )
    }

    #[test]
    fn cache_put_get() {
        let cache = BlueprintCache::new(100);
        let url = Url::parse("https://example.com/api").unwrap();
        let key = BlueprintKey::from_url(&url, None, None);
        let bp = make_blueprint(10);

        cache.put(key.clone(), bp.clone());
        let retrieved = cache.get(&key).unwrap();

        assert_eq!(retrieved.item_count, 10);
    }

    #[test]
    fn cache_invalidate() {
        let cache = BlueprintCache::new(100);
        let url = Url::parse("https://example.com/api").unwrap();
        let key = BlueprintKey::from_url(&url, None, None);
        let bp = make_blueprint(10);

        cache.put(key.clone(), bp);
        cache.invalidate(&key);
        assert!(cache.get(&key).is_none());
    }

    #[test]
    fn cache_eviction() {
        let cache = BlueprintCache::new(2);
        let bp1 = make_blueprint(1);
        let bp2 = make_blueprint(2);
        let bp3 = make_blueprint(3);

        // Use different path templates that won't be normalized to the same key
        let url1 = Url::parse("https://example.com/api/users/1").unwrap();
        let url2 = Url::parse("https://example.com/api/posts/2").unwrap();
        let url3 = Url::parse("https://example.com/api/comments/3").unwrap();

        let key1 = BlueprintKey::from_url(&url1, None, None);
        let key2 = BlueprintKey::from_url(&url2, None, None);
        let key3 = BlueprintKey::from_url(&url3, None, None);

        cache.put(key1.clone(), bp1);
        cache.put(key2.clone(), bp2);
        assert_eq!(cache.len(), 2);

        cache.put(key3.clone(), bp3);
        assert_eq!(cache.len(), 2);
        // One of the first two should be evicted
    }

    #[test]
    fn cache_expiry() {
        let cache = BlueprintCache::new(100);
        let url = Url::parse("https://example.com/api").unwrap();
        let key = BlueprintKey::from_url(&url, None, None);

        // Create blueprint with very short TTL
        let mut bp = make_blueprint(10);
        bp.ttl_sec = 0; // Expired immediately

        cache.put(key.clone(), bp);
        assert!(cache.get(&key).is_none());
    }
}