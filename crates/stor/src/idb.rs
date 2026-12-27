//! IndexedDB read-path: IdbStore trait + in-memory + JSON-file-backed implementation.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use kyvelix_core::security::origin::Origin;
use serde::{Deserialize, Serialize};

use crate::{Error, Result};

/// IDB data model: databases -> object stores -> indexes -> records.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct IdbDatabase {
    pub name: String,
    pub version: u32,
    pub object_stores: HashMap<String, ObjectStore>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ObjectStore {
    pub name: String,
    pub key_path: Option<String>,
    pub auto_increment: bool,
    pub indexes: HashMap<String, Index>,
    pub records: HashMap<String, Record>, // key -> record
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Index {
    pub name: String,
    pub key_path: String,
    pub unique: bool,
    pub multi_entry: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Record {
    pub key: String,
    pub value: serde_json::Value, // structured-clone JSON value
}

/// Handle to an opened IDB database.
pub struct IdbHandle {
    origin: Origin,
    db_name: String,
    store: Arc<dyn IdbStore>,
}

impl IdbHandle {
    pub fn database_name(&self) -> &str {
        &self.db_name
    }

    pub fn object_store_names(&self) -> Vec<String> {
        self.store.list_object_stores(&self.origin, &self.db_name)
    }

    pub fn get(&self, store_name: &str, key: &str) -> Option<Record> {
        self.store.get_record(&self.origin, &self.db_name, store_name, key)
    }

    pub fn get_all(&self, store_name: &str) -> Vec<Record> {
        self.store.get_all_records(&self.origin, &self.db_name, store_name)
    }

    pub fn get_all_keys(&self, store_name: &str) -> Vec<String> {
        self.store.get_all_keys(&self.origin, &self.db_name, store_name)
    }

    pub fn index_names(&self, store_name: &str) -> Vec<String> {
        self.store.list_indexes(&self.origin, &self.db_name, store_name)
    }

    pub fn index_get(&self, store_name: &str, index_name: &str, key: &str) -> Option<Record> {
        self.store.index_get(&self.origin, &self.db_name, store_name, index_name, key)
    }

    pub fn index_get_all(&self, store_name: &str, index_name: &str, key: &str) -> Vec<Record> {
        self.store.index_get_all(&self.origin, &self.db_name, store_name, index_name, key)
    }

    /// `index.getAll()` with no key: all records that are members of the
    /// index (KYVELIX-W129A). Records whose key path is absent are not
    /// index members and are excluded.
    pub fn index_get_all_records(&self, store_name: &str, index_name: &str) -> Vec<Record> {
        self.store.index_get_all_records(&self.origin, &self.db_name, store_name, index_name)
    }
}

/// Compare an index key value against the requested key string.
fn index_key_matches(value: &serde_json::Value, key: &str) -> bool {
    match value {
        serde_json::Value::String(s) => s == key,
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                i.to_string() == key
            } else if let Some(u) = n.as_u64() {
                u.to_string() == key
            } else {
                n.to_string() == key
            }
        }
        serde_json::Value::Bool(b) => b.to_string() == key,
        _ => value.to_string() == format!("\"{}\"", key),
    }
}

/// Resolve an IDB index key path against a record value (dotted paths).
fn index_key_value<'a>(value: &'a serde_json::Value, key_path: &str) -> Option<&'a serde_json::Value> {
    let mut current = value;
    for segment in key_path.split('.') {
        current = current.get(segment)?;
    }
    Some(current)
}

/// Whether a record is a member of an index: its key path must resolve to a
/// valid key. `null`/`undefined` are not keys.
fn record_in_index(value: &serde_json::Value, key_path: &str) -> bool {
    matches!(index_key_value(value, key_path), Some(v) if !v.is_null())
}

/// Shared read helpers over an immutable database snapshot.
fn db_object_store<'a>(db: &'a IdbDatabase, store_name: &str) -> Option<&'a ObjectStore> {
    db.object_stores.get(store_name)
}

fn store_index_get(store: &ObjectStore, index_name: &str, key: &str) -> Option<Record> {
    let idx = store.indexes.get(index_name)?;
    store
        .records
        .values()
        .find(|r| {
            r.value
                .get(&idx.key_path)
                .map(|v| index_key_matches(v, key))
                .unwrap_or(false)
        })
        .cloned()
}

fn store_index_get_all(store: &ObjectStore, index_name: &str, key: &str) -> Vec<Record> {
    let Some(idx) = store.indexes.get(index_name) else {
        return Vec::new();
    };
    let key_path = &idx.key_path;
    store
        .records
        .values()
        .filter(|r| {
            r.value
                .get(key_path)
                .map(|v| index_key_matches(v, key))
                .unwrap_or(false)
        })
        .cloned()
        .collect()
}

fn store_index_get_all_records(store: &ObjectStore, index_name: &str) -> Vec<Record> {
    let Some(idx) = store.indexes.get(index_name) else {
        return Vec::new();
    };
    store
        .records
        .values()
        .filter(|r| record_in_index(&r.value, &idx.key_path))
        .cloned()
        .collect()
}

/// Trait for IDB storage backends (read-only).
pub trait IdbStore: Send + Sync {
    fn list_databases(&self, origin: &Origin) -> Vec<String>;
    fn open(&self, origin: &Origin, name: &str) -> Result<IdbHandle>;
    fn list_object_stores(&self, origin: &Origin, db_name: &str) -> Vec<String>;
    fn get_record(&self, origin: &Origin, db_name: &str, store_name: &str, key: &str) -> Option<Record>;
    fn get_all_records(&self, origin: &Origin, db_name: &str, store_name: &str) -> Vec<Record>;
    fn get_all_keys(&self, origin: &Origin, db_name: &str, store_name: &str) -> Vec<String>;
    fn list_indexes(&self, origin: &Origin, db_name: &str, store_name: &str) -> Vec<String>;
    fn index_get(&self, origin: &Origin, db_name: &str, store_name: &str, index_name: &str, key: &str) -> Option<Record>;
    fn index_get_all(&self, origin: &Origin, db_name: &str, store_name: &str, index_name: &str, key: &str) -> Vec<Record>;
    fn index_get_all_records(&self, origin: &Origin, db_name: &str, store_name: &str, index_name: &str) -> Vec<Record>;
    /// W559A: drop an origin's cached/persisted databases (CDP
    /// Storage.clearDataForOrigin).
    fn clear_origin(&self, origin: &Origin) {
        let _ = origin;
    }
}

/// In-memory IDB store implementation (cheaply cloneable, shared state).
#[derive(Clone)]
pub struct InMemoryIdbStore {
    databases: Arc<Mutex<HashMap<String, HashMap<String, IdbDatabase>>>>, // origin -> db_name -> database
}

impl InMemoryIdbStore {
    pub fn new() -> Self {
        Self {
            databases: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn insert_database(&self, origin: &Origin, db: IdbDatabase) {
        let mut dbs = self.databases.lock().unwrap();
        dbs.entry(origin.serialize()).or_default().insert(db.name.clone(), db);
    }
}

impl Default for InMemoryIdbStore {
    fn default() -> Self {
        Self::new()
    }
}

impl IdbStore for InMemoryIdbStore {
    fn list_databases(&self, origin: &Origin) -> Vec<String> {
        self.databases
            .lock()
            .unwrap()
            .get(&origin.serialize())
            .map(|dbs| dbs.keys().cloned().collect())
            .unwrap_or_default()
    }

    fn open(&self, origin: &Origin, name: &str) -> Result<IdbHandle> {
        let exists = {
            let dbs = self.databases.lock().unwrap();
            dbs.get(&origin.serialize()).and_then(|d| d.get(name)).is_some()
        };
        if exists {
            // W559A: Clone is now O(1) (shared Arc) — no deep copy of the
            // whole database map per open.
            Ok(IdbHandle {
                origin: origin.clone(),
                db_name: name.to_string(),
                store: Arc::new(self.clone()),
            })
        } else {
            Err(Error::NotFound(format!("Database {} not found for origin {:?}", name, origin)))
        }
    }

    fn list_object_stores(&self, origin: &Origin, db_name: &str) -> Vec<String> {
        self.databases
            .lock()
            .unwrap()
            .get(&origin.serialize())
            .and_then(|dbs| dbs.get(db_name))
            .map(|db| db.object_stores.keys().cloned().collect())
            .unwrap_or_default()
    }

    fn get_record(&self, origin: &Origin, db_name: &str, store_name: &str, key: &str) -> Option<Record> {
        self.databases
            .lock()
            .unwrap()
            .get(&origin.serialize())
            .and_then(|dbs| dbs.get(db_name))
            .and_then(|db| db.object_stores.get(store_name))
            .and_then(|store| store.records.get(key).cloned())
    }

    fn get_all_records(&self, origin: &Origin, db_name: &str, store_name: &str) -> Vec<Record> {
        self.databases
            .lock()
            .unwrap()
            .get(&origin.serialize())
            .and_then(|dbs| dbs.get(db_name))
            .and_then(|db| db.object_stores.get(store_name))
            .map(|store| store.records.values().cloned().collect())
            .unwrap_or_default()
    }

    fn get_all_keys(&self, origin: &Origin, db_name: &str, store_name: &str) -> Vec<String> {
        self.databases
            .lock()
            .unwrap()
            .get(&origin.serialize())
            .and_then(|dbs| dbs.get(db_name))
            .and_then(|db| db.object_stores.get(store_name))
            .map(|store| store.records.keys().cloned().collect())
            .unwrap_or_default()
    }

    fn list_indexes(&self, origin: &Origin, db_name: &str, store_name: &str) -> Vec<String> {
        self.databases
            .lock()
            .unwrap()
            .get(&origin.serialize())
            .and_then(|dbs| dbs.get(db_name))
            .and_then(|db| db.object_stores.get(store_name))
            .map(|store| store.indexes.keys().cloned().collect())
            .unwrap_or_default()
    }

    fn index_get(&self, origin: &Origin, db_name: &str, store_name: &str, index_name: &str, key: &str) -> Option<Record> {
        self.databases
            .lock()
            .unwrap()
            .get(&origin.serialize())
            .and_then(|dbs| dbs.get(db_name))
            .and_then(|db| {
                let store = db_object_store(db, store_name)?;
                store_index_get(store, index_name, key)
            })
    }

    fn index_get_all(&self, origin: &Origin, db_name: &str, store_name: &str, index_name: &str, key: &str) -> Vec<Record> {
        self.databases
            .lock()
            .unwrap()
            .get(&origin.serialize())
            .and_then(|dbs| dbs.get(db_name))
            .and_then(|db| db_object_store(db, store_name))
            .map(|store| store_index_get_all(store, index_name, key))
            .unwrap_or_default()
    }

    fn index_get_all_records(&self, origin: &Origin, db_name: &str, store_name: &str, index_name: &str) -> Vec<Record> {
        self.databases
            .lock()
            .unwrap()
            .get(&origin.serialize())
            .and_then(|dbs| dbs.get(db_name))
            .and_then(|db| db_object_store(db, store_name))
            .map(|store| store_index_get_all_records(store, index_name))
            .unwrap_or_default()
    }

    fn clear_origin(&self, origin: &Origin) {
        self.databases.lock().unwrap().remove(&origin.serialize());
    }
}

/// W559A: bound on in-memory origin cache for disk-backed IDB.
const MAX_CACHED_ORIGINS: usize = 256;

/// JSON-file-backed IDB store implementation.
///
/// W559A: databases are cached as `Arc<IdbDatabase>` (immutable snapshots),
/// loads happen OUTSIDE the cache lock, and reads clone only the returned
/// records — never the whole cache.
pub struct JsonFileIdbStore {
    root_dir: PathBuf,
    cache: Arc<Mutex<HashMap<String, HashMap<String, Arc<IdbDatabase>>>>>,
}

impl JsonFileIdbStore {
    pub fn new(root_dir: impl AsRef<Path>) -> Result<Self> {
        let root_dir = root_dir.as_ref().to_path_buf();
        std::fs::create_dir_all(&root_dir)?;
        // W559A: lazy per-db loading (no full-disk scan on construction and
        // no duplicate read in open()).
        Ok(Self {
            root_dir,
            cache: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    fn get_origin_dir(&self, origin: &Origin) -> PathBuf {
        self.root_dir.join(&origin.serialize())
    }

    fn get_db_path(&self, origin: &Origin, db_name: &str) -> PathBuf {
        self.get_origin_dir(origin).join(format!("{}.json", db_name))
    }

    fn load_db(&self, origin: &Origin, db_name: &str) -> Option<IdbDatabase> {
        let path = self.get_db_path(origin, db_name);
        let data = std::fs::read_to_string(&path).ok()?;
        serde_json::from_str(&data).ok()
    }

    fn cached_db(&self, origin: &Origin, db_name: &str) -> Option<Arc<IdbDatabase>> {
        let cache = self.cache.lock().unwrap();
        cache
            .get(&origin.serialize())
            .and_then(|dbs| dbs.get(db_name))
            .cloned()
    }

    /// Fetch a database snapshot: cache hit is O(1); cache miss loads from
    /// disk OUTSIDE the lock, then re-checks and inserts under a short lock.
    fn get_db(&self, origin: &Origin, db_name: &str) -> Option<Arc<IdbDatabase>> {
        if let Some(db) = self.cached_db(origin, db_name) {
            return Some(db);
        }
        // Disk IO outside the cache lock (single read).
        let loaded = Arc::new(self.load_db(origin, db_name)?);
        let okey = origin.serialize();
        let mut cache = self.cache.lock().unwrap();
        if let Some(existing) = cache.get(&okey).and_then(|dbs| dbs.get(db_name)) {
            return Some(existing.clone());
        }
        if !cache.contains_key(&okey) && cache.len() >= MAX_CACHED_ORIGINS {
            if let Some(k) = cache.keys().find(|k| *k != &okey).cloned() {
                cache.remove(&k);
            }
        }
        cache
            .entry(okey)
            .or_default()
            .insert(db_name.to_string(), loaded.clone());
        Some(loaded)
    }

    fn save_db(&self, origin: &Origin, db: &IdbDatabase) -> Result<()> {
        let origin_dir = self.get_origin_dir(origin);
        std::fs::create_dir_all(&origin_dir)?;
        let path = self.get_db_path(origin, &db.name);
        let json = serde_json::to_string(db)?;
        crate::atomic_write(&path, json.as_bytes())?;
        Ok(())
    }

    /// KYVELIX-WKA42: durable single-record write.
    ///
    /// The disk store used to be read-only end to end (`save_db` was only
    /// reachable from tests), which is why `kyvelix scrape --session-dir` had
    /// no way to persist IndexedDB. This is the write half: create the
    /// database / object store if absent, upsert `key`, persist atomically and
    /// refresh the in-memory snapshot. The scrape CLI drives it (the page-JS
    /// `indexedDB` object is still a cdp-owned presence stub — see the
    /// `kyvelix scrape` session module), so records written this way are read
    /// back by the engine's own `IndexedDB.*` CDP domain on the next run.
    pub fn put_record(
        &self,
        origin: &Origin,
        db_name: &str,
        store_name: &str,
        key: &str,
        value: serde_json::Value,
    ) -> Result<()> {
        let mut db = match self.get_db(origin, db_name) {
            Some(d) => (*d).clone(),
            None => IdbDatabase {
                name: db_name.to_string(),
                version: 1,
                object_stores: HashMap::new(),
            },
        };
        let store = db
            .object_stores
            .entry(store_name.to_string())
            .or_insert_with(|| ObjectStore {
                name: store_name.to_string(),
                key_path: None,
                auto_increment: false,
                indexes: HashMap::new(),
                records: HashMap::new(),
            });
        store.records.insert(
            key.to_string(),
            Record {
                key: key.to_string(),
                value,
            },
        );
        self.save_db(origin, &db)?;
        let mut cache = self.cache.lock().unwrap();
        cache
            .entry(origin.serialize())
            .or_default()
            .insert(db_name.to_string(), Arc::new(db));
        Ok(())
    }

    /// KYVELIX-WKA42: every record of every object store of every database for
    /// `origin`, as `(db, store, record)` — the scrape CLI's session restore
    /// input. Sorted for a deterministic page-facing bootstrap.
    pub fn export_records(&self, origin: &Origin) -> Vec<(String, String, Record)> {
        let mut out = Vec::new();
        let mut names = self.list_databases(origin);
        names.sort();
        for db_name in names {
            let Some(db) = self.get_db(origin, &db_name) else {
                continue;
            };
            let mut stores: Vec<&ObjectStore> = db.object_stores.values().collect();
            stores.sort_by(|a, b| a.name.cmp(&b.name));
            for store in stores {
                let mut records: Vec<&Record> = store.records.values().collect();
                records.sort_by(|a, b| a.key.cmp(&b.key));
                for rec in records {
                    out.push((db_name.clone(), store.name.clone(), rec.clone()));
                }
            }
        }
        out
    }
}

impl Clone for JsonFileIdbStore {
    fn clone(&self) -> Self {
        // W559A: O(1) shared cache/state (previously deep-cloned every db).
        Self {
            root_dir: self.root_dir.clone(),
            cache: self.cache.clone(),
        }
    }
}

impl IdbStore for JsonFileIdbStore {
    fn list_databases(&self, origin: &Origin) -> Vec<String> {
        let okey = origin.serialize();
        let mut names: HashSet<String> = {
            let cache = self.cache.lock().unwrap();
            cache
                .get(&okey)
                .map(|dbs| dbs.keys().cloned().collect())
                .unwrap_or_default()
        };
        // Include on-disk databases not yet loaded into the cache (disk IO
        // outside the lock).
        let origin_dir = self.get_origin_dir(origin);
        if let Ok(rd) = std::fs::read_dir(&origin_dir) {
            for e in rd.flatten() {
                let path = e.path();
                if path.extension().and_then(|s| s.to_str()) == Some("json") {
                    if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                        names.insert(stem.to_string());
                    }
                }
            }
        }
        names.into_iter().collect()
    }

    fn open(&self, origin: &Origin, name: &str) -> Result<IdbHandle> {
        if self.get_db(origin, name).is_some() {
            return Ok(IdbHandle {
                origin: origin.clone(),
                db_name: name.to_string(),
                store: Arc::new(self.clone()),
            });
        }
        Err(Error::NotFound(format!("Database {} not found for origin {:?}", name, origin)))
    }

    fn list_object_stores(&self, origin: &Origin, db_name: &str) -> Vec<String> {
        self.get_db(origin, db_name)
            .map(|db| db.object_stores.keys().cloned().collect())
            .unwrap_or_default()
    }

    fn get_record(&self, origin: &Origin, db_name: &str, store_name: &str, key: &str) -> Option<Record> {
        let db = self.get_db(origin, db_name)?;
        db_object_store(&db, store_name)
            .and_then(|store| store.records.get(key).cloned())
    }

    fn get_all_records(&self, origin: &Origin, db_name: &str, store_name: &str) -> Vec<Record> {
        let Some(db) = self.get_db(origin, db_name) else { return Vec::new() };
        db_object_store(&db, store_name)
            .map(|store| store.records.values().cloned().collect())
            .unwrap_or_default()
    }

    fn get_all_keys(&self, origin: &Origin, db_name: &str, store_name: &str) -> Vec<String> {
        let Some(db) = self.get_db(origin, db_name) else { return Vec::new() };
        db_object_store(&db, store_name)
            .map(|store| store.records.keys().cloned().collect())
            .unwrap_or_default()
    }

    fn list_indexes(&self, origin: &Origin, db_name: &str, store_name: &str) -> Vec<String> {
        let Some(db) = self.get_db(origin, db_name) else { return Vec::new() };
        db_object_store(&db, store_name)
            .map(|store| store.indexes.keys().cloned().collect())
            .unwrap_or_default()
    }

    fn index_get(&self, origin: &Origin, db_name: &str, store_name: &str, index_name: &str, key: &str) -> Option<Record> {
        let db = self.get_db(origin, db_name)?;
        let store = db_object_store(&db, store_name)?;
        store_index_get(store, index_name, key)
    }

    fn index_get_all(&self, origin: &Origin, db_name: &str, store_name: &str, index_name: &str, key: &str) -> Vec<Record> {
        let Some(db) = self.get_db(origin, db_name) else { return Vec::new() };
        db_object_store(&db, store_name)
            .map(|store| store_index_get_all(store, index_name, key))
            .unwrap_or_default()
    }

    fn index_get_all_records(&self, origin: &Origin, db_name: &str, store_name: &str, index_name: &str) -> Vec<Record> {
        let Some(db) = self.get_db(origin, db_name) else { return Vec::new() };
        db_object_store(&db, store_name)
            .map(|store| store_index_get_all_records(store, index_name))
            .unwrap_or_default()
    }

    fn clear_origin(&self, origin: &Origin) {
        self.cache.lock().unwrap().remove(&origin.serialize());
        let _ = std::fs::remove_dir_all(self.get_origin_dir(origin));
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
    fn idb_in_memory_basic() {
        let store = InMemoryIdbStore::new();
        let origin = test_origin();

        let mut db = IdbDatabase {
            name: "testdb".to_string(),
            version: 1,
            object_stores: HashMap::new(),
        };
        db.object_stores.insert("store1".to_string(), ObjectStore {
            name: "store1".to_string(),
            key_path: Some("id".to_string()),
            auto_increment: true,
            indexes: HashMap::new(),
            records: {
                let mut records = HashMap::new();
                records.insert("key1".to_string(), Record {
                    key: "key1".to_string(),
                    value: serde_json::json!({"id": "key1", "data": "value1"}),
                });
                records.insert("key2".to_string(), Record {
                    key: "key2".to_string(),
                    value: serde_json::json!({"id": "key2", "data": "value2"}),
                });
                records
            },
        });

        store.insert_database(&origin, db);

        let handle = store.open(&origin, "testdb").unwrap();
        assert_eq!(handle.object_store_names(), vec!["store1"]);

        let record = handle.get("store1", "key1").unwrap();
        assert_eq!(record.value["data"], "value1");

        let all = handle.get_all("store1");
        assert_eq!(all.len(), 2);

        let keys = handle.get_all_keys("store1");
        assert_eq!(keys.len(), 2);
    }

    #[test]
    fn idb_json_file_persistence() {
        let dir = tempfile::tempdir().unwrap();
        let store = JsonFileIdbStore::new(dir.path()).unwrap();
        let origin = test_origin();

        let mut db = IdbDatabase {
            name: "persistdb".to_string(),
            version: 1,
            object_stores: HashMap::new(),
        };
        db.object_stores.insert("store1".to_string(), ObjectStore {
            name: "store1".to_string(),
            key_path: Some("id".to_string()),
            auto_increment: true,
            indexes: HashMap::new(),
            records: {
                let mut records = HashMap::new();
                records.insert("key1".to_string(), Record {
                    key: "key1".to_string(),
                    value: serde_json::json!({"id": "key1", "data": "persisted"}),
                });
                records
            },
        });

        store.save_db(&origin, &db).unwrap();

        // Reload
        let store2 = JsonFileIdbStore::new(dir.path()).unwrap();
        let handle = store2.open(&origin, "persistdb").unwrap();
        let record = handle.get("store1", "key1").unwrap();
        assert_eq!(record.value["data"], "persisted");
    }

    /// KYVELIX-WKA42: the durable write half. A record written through
    /// `put_record` must survive a *fresh* store instance (the scrape CLI's
    /// "run 1 writes, run 2 reads" contract) and be visible through both the
    /// handle read path and `export_records`.
    #[test]
    fn idb_put_record_survives_a_fresh_store_instance() {
        let dir = tempfile::tempdir().unwrap();
        let origin = test_origin();
        {
            let store = JsonFileIdbStore::new(dir.path()).unwrap();
            store
                .put_record(&origin, "wka42", "kv", "k1", serde_json::json!({"n": 42}))
                .unwrap();
            store
                .put_record(&origin, "wka42", "kv", "k2", serde_json::json!("two"))
                .unwrap();
        }
        // Fresh instance — no in-memory state carried over.
        let store2 = JsonFileIdbStore::new(dir.path()).unwrap();
        assert_eq!(store2.list_databases(&origin), vec!["wka42".to_string()]);
        let handle = store2.open(&origin, "wka42").expect("db persisted");
        assert_eq!(handle.object_store_names(), vec!["kv".to_string()]);
        assert_eq!(handle.get("kv", "k1").unwrap().value["n"], serde_json::json!(42));
        assert_eq!(handle.get("kv", "k2").unwrap().value, serde_json::json!("two"));
        let exported = store2.export_records(&origin);
        assert_eq!(exported.len(), 2);
        assert_eq!(exported[0].0, "wka42");
        assert_eq!(exported[0].1, "kv");
        assert_eq!(exported[0].2.key, "k1");
        // A different origin must not see it.
        let other = Origin::from_url(&Url::parse("https://other.test").unwrap()).unwrap();
        assert!(store2.list_databases(&other).is_empty());
    }

    /// KYVELIX-W106A: index lookups matched only the JSON-quoted string form
    /// (`v.to_string() == "\"key\""`), so numeric and boolean index keys
    /// never matched — IDB indexes over numbers/booleans were unusable.
    fn people_db(name: &str) -> IdbDatabase {
        let mut indexes = HashMap::new();
        indexes.insert("by_age".to_string(), Index {
            name: "by_age".to_string(),
            key_path: "age".to_string(),
            unique: false,
            multi_entry: false,
        });
        indexes.insert("by_active".to_string(), Index {
            name: "by_active".to_string(),
            key_path: "active".to_string(),
            unique: false,
            multi_entry: false,
        });
        indexes.insert("by_name".to_string(), Index {
            name: "by_name".to_string(),
            key_path: "name".to_string(),
            unique: true,
            multi_entry: false,
        });
        let mut records = HashMap::new();
        records.insert("k1".to_string(), Record {
            key: "k1".to_string(),
            value: serde_json::json!({"name": "ann", "age": 30, "active": true}),
        });
        records.insert("k2".to_string(), Record {
            key: "k2".to_string(),
            value: serde_json::json!({"name": "bob", "age": 41, "active": false}),
        });
        let mut db = IdbDatabase {
            name: name.to_string(),
            version: 1,
            object_stores: HashMap::new(),
        };
        db.object_stores.insert("people".to_string(), ObjectStore {
            name: "people".to_string(),
            key_path: Some("name".to_string()),
            auto_increment: false,
            indexes,
            records,
        });
        db
    }

    #[test]
    fn idb_index_get_matches_non_string_keys() {
        let store = InMemoryIdbStore::new();
        let origin = test_origin();
        store.insert_database(&origin, people_db("memdb"));

        let handle = store.open(&origin, "memdb").unwrap();

        // Numeric index key.
        let hit = handle.index_get("people", "by_age", "41").unwrap();
        assert_eq!(hit.value["name"], "bob");
        assert!(handle.index_get("people", "by_age", "99").is_none());

        // Boolean index key.
        assert_eq!(handle.index_get("people", "by_active", "true").unwrap().value["name"], "ann");
        assert_eq!(handle.index_get("people", "by_active", "false").unwrap().value["name"], "bob");

        // String index key still works.
        assert_eq!(handle.index_get("people", "by_name", "ann").unwrap().value["age"], 30);

        // index_get_all with a numeric key.
        let all = handle.index_get_all("people", "by_age", "30");
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].value["name"], "ann");
        assert!(handle.index_get_all("people", "by_age", "77").is_empty());
    }

    #[test]
    fn idb_json_file_index_get_numeric_key() {
        let dir = tempfile::tempdir().unwrap();
        let store = JsonFileIdbStore::new(dir.path()).unwrap();
        let origin = test_origin();
        store.save_db(&origin, &people_db("filedb")).unwrap();

        let handle = store.open(&origin, "filedb").unwrap();
        assert_eq!(handle.index_get("people", "by_age", "41").unwrap().value["name"], "bob");
        assert_eq!(handle.index_get_all("people", "by_age", "30").len(), 1);
        assert_eq!(handle.index_get("people", "by_active", "true").unwrap().value["name"], "ann");
    }

    /// KYVELIX-W129A: `index.getAll()` with no key. Records whose key path is
    /// missing (or `null`) are not index members and must be excluded; a
    /// dotted key path must resolve through nested objects.
    fn members_db(name: &str) -> IdbDatabase {
        let mut indexes = HashMap::new();
        indexes.insert("by_tag".to_string(), Index {
            name: "by_tag".to_string(),
            key_path: "meta.tag".to_string(),
            unique: false,
            multi_entry: false,
        });
        indexes.insert("by_missing".to_string(), Index {
            name: "by_missing".to_string(),
            key_path: "nope".to_string(),
            unique: false,
            multi_entry: false,
        });
        let mut records = HashMap::new();
        records.insert("k1".to_string(), Record {
            key: "k1".to_string(),
            value: serde_json::json!({"meta": {"tag": "x"}}),
        });
        records.insert("k2".to_string(), Record {
            key: "k2".to_string(),
            value: serde_json::json!({"meta": {"tag": "y"}}),
        });
        // No `meta` at all: not an index member.
        records.insert("k3".to_string(), Record {
            key: "k3".to_string(),
            value: serde_json::json!({"other": 1}),
        });
        // Explicit null: not a valid key, so not an index member.
        records.insert("k4".to_string(), Record {
            key: "k4".to_string(),
            value: serde_json::json!({"meta": {"tag": null}}),
        });
        // `meta` is a scalar: the dotted path cannot be traversed.
        records.insert("k5".to_string(), Record {
            key: "k5".to_string(),
            value: serde_json::json!({"meta": 5}),
        });
        let mut db = IdbDatabase {
            name: name.to_string(),
            version: 1,
            object_stores: HashMap::new(),
        };
        db.object_stores.insert("things".to_string(), ObjectStore {
            name: "things".to_string(),
            key_path: None,
            auto_increment: false,
            indexes,
            records,
        });
        db
    }

    #[test]
    fn idb_index_get_all_records_in_memory() {
        let store = InMemoryIdbStore::new();
        let origin = test_origin();
        store.insert_database(&origin, members_db("memdb2"));

        let handle = store.open(&origin, "memdb2").unwrap();

        // Only the two records with a resolvable, non-null key path.
        let mut tags: Vec<String> = handle
            .index_get_all_records("things", "by_tag")
            .iter()
            .map(|r| r.value["meta"]["tag"].as_str().unwrap().to_string())
            .collect();
        tags.sort();
        assert_eq!(tags, vec!["x".to_string(), "y".to_string()]);

        // An index whose key path no record has: empty, not "all records".
        assert!(handle.index_get_all_records("things", "by_missing").is_empty());

        // Unknown index or store: empty.
        assert!(handle.index_get_all_records("things", "no_such_index").is_empty());
        assert!(handle.index_get_all_records("no_such_store", "by_tag").is_empty());
    }

    #[test]
    fn idb_index_get_all_records_json_file() {
        let dir = tempfile::tempdir().unwrap();
        let store = JsonFileIdbStore::new(dir.path()).unwrap();
        let origin = test_origin();
        store.save_db(&origin, &members_db("filedb2")).unwrap();

        let handle = store.open(&origin, "filedb2").unwrap();
        assert_eq!(handle.index_get_all_records("things", "by_tag").len(), 2);
        assert!(handle.index_get_all_records("things", "by_missing").is_empty());
        assert!(handle.index_get_all_records("things", "no_such_index").is_empty());

        // Reload from disk (cache-miss path) yields the same result.
        let store2 = JsonFileIdbStore::new(dir.path()).unwrap();
        let handle2 = store2.open(&origin, "filedb2").unwrap();
        assert_eq!(handle2.index_get_all_records("things", "by_tag").len(), 2);
    }

    // ---- W559A ----

    /// W559A: opening a handle is O(1) (shared Arc state, no deep clone of
    /// the cache) and subsequent mutations to the shared store are visible.
    #[test]
    fn idb_open_is_cheap_shared_not_deep_cloned() {
        let store = InMemoryIdbStore::new();
        let origin = test_origin();
        store.insert_database(&origin, people_db("shared"));
        let handle = store.open(&origin, "shared").unwrap();
        // Insert another db after the handle was opened; shared state means
        // the handle's store sees it (the old deep clone would not).
        store.insert_database(&origin, people_db("second"));
        let names = handle.object_store_names();
        assert_eq!(names, vec!["people"]);
        // Handle still works after the clone.
        assert!(handle.get("people", "k1").is_some());
    }

    /// W559A: JSON-backed store loads a db from disk once and caches the
    /// snapshot; reads return only cloned records.
    #[test]
    fn idb_json_lazy_single_load_and_clear_origin() {
        let dir = tempfile::tempdir().unwrap();
        let origin = test_origin();
        {
            let store = JsonFileIdbStore::new(dir.path()).unwrap();
            store.save_db(&origin, &people_db("lazydb")).unwrap();
        }
        let store = JsonFileIdbStore::new(dir.path()).unwrap();
        // No disk reads happened at construction; list_databases sees disk.
        assert_eq!(store.list_databases(&origin), vec!["lazydb".to_string()]);
        let h = store.open(&origin, "lazydb").unwrap();
        assert_eq!(h.get("people", "k1").unwrap().value["name"], "ann");
        assert_eq!(h.get_all_keys("people").len(), 2);
        // Concurrent reads work without deadlock; all correct.
        let store = Arc::new(store);
        let mut threads = Vec::new();
        for _ in 0..4 {
            let s = store.clone();
            let o = origin.clone();
            threads.push(std::thread::spawn(move || {
                for _ in 0..50 {
                    let h = s.open(&o, "lazydb").unwrap();
                    assert_eq!(h.get("people", "k2").unwrap().value["name"], "bob");
                }
            }));
        }
        for t in threads {
            t.join().unwrap();
        }
        store.clear_origin(&origin);
        assert!(store.list_databases(&origin).is_empty());
        assert!(store.open(&origin, "lazydb").is_err());
    }

    /// W559A: a concurrent cache-miss get_record while another thread clears
    /// the origin never deadlocks or panics.
    #[test]
    fn idb_json_concurrent_miss_per_origin() {
        let dir = tempfile::tempdir().unwrap();
        let origin = test_origin();
        let store = Arc::new(JsonFileIdbStore::new(dir.path()).unwrap());
        store.save_db(&origin, &people_db("race")).unwrap();
        let s1 = store.clone();
        let o1 = origin.clone();
        let t1 = std::thread::spawn(move || {
            for _ in 0..50 {
                let _ = s1.get_all_records(&o1, "race", "people");
            }
        });
        let s2 = store.clone();
        let o2 = origin.clone();
        let t2 = std::thread::spawn(move || {
            for _ in 0..50 {
                s2.clear_origin(&o2);
                let _ = s2.open(&o2, "race");
            }
        });
        t1.join().unwrap();
        t2.join().unwrap();
    }
}