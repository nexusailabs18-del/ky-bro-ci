//! Per-host session persistence for `kyvelix scrape` (KYVELIX-WKA39/WKA42).
//!
//! Each spawned engine is a fresh browser, so cross-run continuity has to be
//! carried by the CLI. WKA39 shipped cookies only. WKA42 extends the same
//! per-host directory to the other storage surfaces, all through the existing
//! `stor` crate:
//!
//! | surface | mechanism |
//! |---|---|
//! | cookies | `Network.getAllCookies` → `<dir>/<host>.cookies.json` → `Network.setCookies` (WKA39) |
//! | `localStorage` | the child gets `KYVELIX_STORAGE_DIR=<dir>/<host>/storage`, so `stor::LocalStorage` persists `<origin>.json` there and a fresh engine loads it at boot |
//! | `IndexedDB` | `stor::idb::JsonFileIdbStore` under the same storage root; the CLI flushes page-declared writes into it and seeds them back through the injected `indexedDB` bridge |
//! | `sessionStorage` | `DOMStorage.*` (`isLocalStorage: false`) → `<dir>/<host>.session_storage.json` → restored before the first request |
//!
//! Files are written atomically (tmp + rename) and per host, so one host's
//! session can never leak into another's.
//!
//! **Why IndexedDB needs the CLI bridge:** the engine's page-JS `indexedDB`
//! object is a cdp-owned presence stub (`crates/cdp/src/prelude.js`, no host
//! function behind `open()`), and the CDP `IndexedDB.*` domain is read-only.
//! So the durable store is `stor`'s, the write path is [`idb_shim_js`]
//! (installed into the page at runtime), and the read path is both the seeded
//! shim and the engine's own `IndexedDB.requestData`. When a real page-JS IDB
//! surface lands, only [`flush_idb_writes`] becomes redundant.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use super::sanitize_component;

fn session_path(dir: &Path, host: &str) -> std::path::PathBuf {
    dir.join(format!("{}.cookies.json", sanitize_component(host)))
}

/// Per-host durable root (`<session-dir>/<host>`): the engine's
/// `--profile-dir` and the parent of the `stor` root.
pub fn host_root(dir: &Path, host: &str) -> PathBuf {
    dir.join(sanitize_component(host))
}

/// The child engine's `KYVELIX_STORAGE_DIR` (`<session-dir>/<host>/storage`).
///
/// `stor::StorageContext::new_isolated(None)` resolves the env override first,
/// so this one directory makes localStorage, CacheStorage and the IndexedDB
/// file store durable per host across runs.
pub fn storage_dir(dir: &Path, host: &str) -> PathBuf {
    host_root(dir, host).join("storage")
}

fn session_storage_path(dir: &Path, host: &str) -> PathBuf {
    dir.join(format!("{}.session_storage.json", sanitize_component(host)))
}

/// Load the persisted cookie array for `host`, if any.
pub fn load_cookies(dir: &Path, host: &str) -> Option<Vec<Value>> {
    let text = std::fs::read_to_string(session_path(dir, host)).ok()?;
    let v: Value = serde_json::from_str(&text).ok()?;
    v.get("cookies").and_then(Value::as_array).cloned()
}

/// Merge `cookies` into the host's session file (last write wins per
/// name+domain+path). Best-effort: session persistence never fails a scrape.
pub fn save_cookies(dir: &Path, host: &str, cookies: &[Value]) {
    if cookies.is_empty() {
        return;
    }
    if std::fs::create_dir_all(dir).is_err() {
        return;
    }
    let mut merged = load_cookies(dir, host).unwrap_or_default();
    for cookie in cookies {
        let key = cookie_key(cookie);
        match merged.iter().position(|m| cookie_key(m) == key) {
            Some(pos) => merged[pos] = cookie.clone(),
            None => merged.push(cookie.clone()),
        }
    }
    let doc = json!({ "host": host, "cookies": merged });
    let Ok(bytes) = serde_json::to_vec_pretty(&doc) else {
        return;
    };
    let path = session_path(dir, host);
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    if std::fs::write(&tmp, bytes).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
}

fn cookie_key(c: &Value) -> String {
    let part = |k: &str| c.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    format!(
        "{}\u{1}{}\u{1}{}",
        part("name"),
        part("domain"),
        part("path")
    )
}

// ---------------------------------------------------------------------------
// sessionStorage (`DOMStorage` with `isLocalStorage: false`)
// ---------------------------------------------------------------------------

/// `<dir>/<host>.session_storage.json` → `{"host":…, "origins": {origin: {k: v}}}`.
pub fn load_session_storage(dir: &Path, host: &str) -> BTreeMap<String, BTreeMap<String, String>> {
    let mut out: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    let Ok(text) = std::fs::read_to_string(session_storage_path(dir, host)) else {
        return out;
    };
    let Ok(v) = serde_json::from_str::<Value>(&text) else {
        return out;
    };
    if let Some(origins) = v.get("origins").and_then(Value::as_object) {
        for (origin, entries) in origins {
            let mut m = BTreeMap::new();
            if let Some(obj) = entries.as_object() {
                for (k, val) in obj {
                    if let Some(s) = val.as_str() {
                        m.insert(k.clone(), s.to_string());
                    }
                }
            }
            if !m.is_empty() {
                out.insert(origin.clone(), m);
            }
        }
    }
    out
}

/// Replace the stored entries for one origin. An empty `entries` map drops the
/// origin entirely (so a page that cleared its session storage does not
/// resurrect the old items on the next run).
pub fn save_session_storage_origin(
    dir: &Path,
    host: &str,
    origin: &str,
    entries: &BTreeMap<String, String>,
) {
    let mut all = load_session_storage(dir, host);
    if entries.is_empty() {
        all.remove(origin);
    } else {
        all.insert(origin.to_string(), entries.clone());
    }
    if all.is_empty() {
        let _ = std::fs::remove_file(session_storage_path(dir, host));
        return;
    }
    if std::fs::create_dir_all(dir).is_err() {
        return;
    }
    let doc = json!({ "host": host, "origins": all });
    let Ok(bytes) = serde_json::to_vec_pretty(&doc) else {
        return;
    };
    let path = session_storage_path(dir, host);
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    if std::fs::write(&tmp, bytes).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
}

// ---------------------------------------------------------------------------
// IndexedDB (stor::idb::JsonFileIdbStore under the host's storage root)
// ---------------------------------------------------------------------------

fn idb_store(dir: &Path, host: &str) -> Option<stor::idb::JsonFileIdbStore> {
    stor::idb::JsonFileIdbStore::new(storage_dir(dir, host).join("indexed_db")).ok()
}

/// The page-facing IDB bootstrap for `origin`: every durable record as
/// `{"records":[{"db","store","key","value"}]}` and the record count.
pub fn idb_seed(
    dir: &Path,
    host: &str,
    origin: &kyvelix_core::security::origin::Origin,
) -> (Value, usize) {
    let Some(store) = idb_store(dir, host) else {
        return (json!({ "records": [] }), 0);
    };
    let records = store.export_records(origin);
    let count = records.len();
    let list: Vec<Value> = records
        .into_iter()
        .map(|(db, s, rec)| json!({ "db": db, "store": s, "key": rec.key, "value": rec.value }))
        .collect();
    (json!({ "records": list }), count)
}

/// Persist page-declared writes (`{db,store,key,value}` items, as collected by
/// the injected shim) into the host's durable IndexedDB store. Returns the
/// number of records written. Best-effort: a bad item is skipped, never fatal.
pub fn flush_idb_writes(
    dir: &Path,
    host: &str,
    origin: &kyvelix_core::security::origin::Origin,
    writes: &[Value],
) -> usize {
    let Some(store) = idb_store(dir, host) else {
        return 0;
    };
    let mut written = 0usize;
    for w in writes {
        let db = w.get("db").and_then(Value::as_str).unwrap_or("");
        let s = w.get("store").and_then(Value::as_str).unwrap_or("");
        let key = w.get("key").and_then(Value::as_str).unwrap_or("");
        if db.is_empty() || s.is_empty() || key.is_empty() {
            continue;
        }
        let value = w.get("value").cloned().unwrap_or(Value::Null);
        if store.put_record(origin, db, s, key, value).is_ok() {
            written += 1;
        }
    }
    written
}

/// Durable record count for `origin` (diagnostics/tests).
pub fn idb_record_count(
    dir: &Path,
    host: &str,
    origin: &kyvelix_core::security::origin::Origin,
) -> usize {
    idb_store(dir, host)
        .map(|s| s.export_records(origin).len())
        .unwrap_or(0)
}

/// The `indexedDB` bridge installed into a page (runtime `Runtime.evaluate`).
///
/// Two reasons this exists rather than being page-native: the engine's
/// `indexedDB` global is a cdp-owned presence stub (no host function), and the
/// CDP `IndexedDB.*` domain is read-only. The bridge is an IndexedDB-shaped,
/// promise/request-event API (`open`, `createObjectStore`, `transaction`,
/// `objectStore().put/get/getAll/delete/clear`) whose records live in `stor`'s
/// durable store: reads come from `seed` (exported from the store), writes are
/// collected in `__kyvelix_idb_writes__` for the CLI to flush after the run.
///
/// It also fires `document`'s `kyvelix-idb-ready` event so a page can start
/// using IndexedDB once the bridge is in place.
pub fn idb_shim_js(seed: &Value) -> String {
    IDB_SHIM_TEMPLATE.replace("__SEED__", &seed.to_string())
}

const IDB_SHIM_TEMPLATE: &str = r#"(function(seed){
  try {
    var recs = {};
    var list = (seed && seed.records) || [];
    for (var i = 0; i < list.length; i++) {
      var r = list[i];
      recs[r.db + '\u0001' + r.store + '\u0001' + r.key] = r.value;
    }
    var writes = [];
    globalThis.__kyvelix_idb_writes__ = writes;
    var Req = function () {
      this.onsuccess = null; this.onerror = null; this.result = undefined;
      this.error = null; this.readyState = 'pending';
    };
    var fire = function (req, fn) {
      setTimeout(function () {
        try { req.result = fn(); }
        catch (e) {
          req.error = { name: 'Error', message: String((e && e.message) || e) };
          req.readyState = 'done';
          if (req.onerror) req.onerror({ target: req });
          return;
        }
        req.readyState = 'done';
        if (req.onsuccess) req.onsuccess({ target: req });
      }, 0);
      return req;
    };
    var prefix = function (db, store) { return db + '\u0001' + store + '\u0001'; };
    var OS = function (db, store) {
      this.name = store; this.keyPath = null; this.autoIncrement = false;
      this.put = function (value, key) {
        var k = (key === undefined || key === null)
          ? ((value && value.id !== undefined) ? String(value.id) : String(writes.length))
          : String(key);
        return fire(new Req(), function () {
          recs[prefix(db, store) + k] = value;
          writes.push({ db: db, store: store, key: k, value: value });
          return k;
        });
      };
      this.add = this.put;
      this.get = function (key) {
        var k = String(key);
        return fire(new Req(), function () { return recs[prefix(db, store) + k]; });
      };
      this.getAll = function () {
        return fire(new Req(), function () {
          var out = [], p = prefix(db, store);
          for (var k in recs) { if (k.indexOf(p) === 0) out.push(recs[k]); }
          return out;
        });
      };
      this.delete = function (key) {
        var k = String(key);
        return fire(new Req(), function () { delete recs[prefix(db, store) + k]; return undefined; });
      };
      this.clear = function () {
        return fire(new Req(), function () {
          var p = prefix(db, store);
          for (var k in recs) { if (k.indexOf(p) === 0) delete recs[k]; }
          return undefined;
        });
      };
    };
    var DB = function (name) {
      this.name = name; this.version = 1;
      this.objectStoreNames = {
        contains: function () { return true; },
        length: 1,
        item: function (i) { return i === 0 ? 'kv' : null; }
      };
      this.createObjectStore = function (n) { return new OS(name, String(n)); };
      this.transaction = function () {
        var self = this;
        return {
          objectStore: function (n) { return new OS(name, String(n)); },
          abort: function () {}, oncomplete: null, onerror: null, mode: 'readwrite',
          db: self
        };
      };
      this.close = function () {};
    };
    var factory = {
      open: function (name, version) {
        var req = new Req();
        var dbName = String(name || '');
        setTimeout(function () {
          req.result = new DB(dbName);
          if (req.onupgradeneeded) req.onupgradeneeded({ target: req });
          if (req.onsuccess) req.onsuccess({ target: req });
        }, 0);
        return req;
      },
      deleteDatabase: function (name) {
        var req = new Req(), p = String(name || '') + '\u0001';
        return fire(req, function () {
          for (var k in recs) { if (k.indexOf(p) === 0) delete recs[k]; }
          return undefined;
        });
      },
      cmp: function (a, b) { return a < b ? -1 : (a > b ? 1 : 0); },
      databases: function () {
        return fire(new Req(), function () {
          var seen = {}, out = [];
          for (var k in recs) {
            var db = k.split('\u0001')[0];
            if (!seen[db]) { seen[db] = 1; out.push({ name: db, version: 1 }); }
          }
          return out;
        });
      }
    };
    try {
      Object.defineProperty(globalThis, 'indexedDB', {
        value: factory, writable: true, configurable: true, enumerable: false
      });
    } catch (e) { globalThis.indexedDB = factory; }
    try {
      if (globalThis.document && globalThis.document.dispatchEvent && globalThis.Event) {
        globalThis.document.dispatchEvent(new globalThis.Event('kyvelix-idb-ready'));
      }
    } catch (e) {}
    return true;
  } catch (e) { return false; }
})(__SEED__)"#;

/// Peak RSS (`VmHWM`) of this process, in KiB.
pub fn self_vm_hwm_kb() -> Option<u64> {
    super::engine::vm_hwm_kb(std::process::id())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_dir(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("kyv-wka42-sess-{}-{}", std::process::id(), tag));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    fn origin(url: &str) -> kyvelix_core::security::origin::Origin {
        kyvelix_core::security::origin::Origin::from_url(&url::Url::parse(url).unwrap()).unwrap()
    }

    #[test]
    fn cookie_round_trip_merges_by_identity() {
        let dir = tmp_dir("cookie");
        save_cookies(
            &dir,
            "example.com",
            &[json!({"name":"a","value":"1","domain":"example.com","path":"/"})],
        );
        save_cookies(
            &dir,
            "example.com",
            &[
                json!({"name":"a","value":"2","domain":"example.com","path":"/"}),
                json!({"name":"b","value":"3","domain":"example.com","path":"/"}),
            ],
        );
        let got = load_cookies(&dir, "example.com").expect("cookies");
        assert_eq!(got.len(), 2);
        let a = got
            .iter()
            .find(|c| c.get("name").and_then(Value::as_str) == Some("a"))
            .expect("cookie a");
        assert_eq!(a.get("value").and_then(Value::as_str), Some("2"));
        assert!(load_cookies(&dir, "other.test").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn host_paths_are_sanitized() {
        assert_eq!(sanitize_component("a:b/c"), "a_b_c");
        assert_eq!(sanitize_component("sub.example.com"), "sub.example.com");
    }

    #[test]
    fn session_storage_round_trips_and_drops_empty_origins() {
        let dir = tmp_dir("ss");
        let mut entries = BTreeMap::new();
        entries.insert("wka42-ss".to_string(), "v2".to_string());
        save_session_storage_origin(&dir, "example.com", "https://example.com:443", &entries);

        let loaded = load_session_storage(&dir, "example.com");
        assert_eq!(
            loaded
                .get("https://example.com:443")
                .and_then(|m| m.get("wka42-ss")),
            Some(&"v2".to_string())
        );
        // A second origin coexists; other hosts are isolated.
        let mut o2 = BTreeMap::new();
        o2.insert("k".to_string(), "v".to_string());
        save_session_storage_origin(&dir, "example.com", "https://other.test:443", &o2);
        assert_eq!(load_session_storage(&dir, "example.com").len(), 2);
        assert!(load_session_storage(&dir, "elsewhere.test").is_empty());

        // Clearing one origin leaves the other intact.
        save_session_storage_origin(
            &dir,
            "example.com",
            "https://example.com:443",
            &BTreeMap::new(),
        );
        let loaded = load_session_storage(&dir, "example.com");
        assert_eq!(loaded.len(), 1);
        assert!(loaded.contains_key("https://other.test:443"));
        // Clearing the last origin removes the file entirely.
        save_session_storage_origin(
            &dir,
            "example.com",
            "https://other.test:443",
            &BTreeMap::new(),
        );
        assert!(load_session_storage(&dir, "example.com").is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn idb_writes_persist_under_the_host_storage_root() {
        let dir = tmp_dir("idb");
        let o = origin("https://fixture.test");
        let writes = vec![json!({"db":"wka42","store":"kv","key":"k1","value":{"n":42}})];
        assert_eq!(flush_idb_writes(&dir, "fixture.test", &o, &writes), 1);
        // Durable file lands where the child engine's stor root expects it.
        assert!(storage_dir(&dir, "fixture.test")
            .join("indexed_db")
            .join(o.serialize())
            .join("wka42.json")
            .is_file());
        assert_eq!(idb_record_count(&dir, "fixture.test", &o), 1);
        let (seed, count) = idb_seed(&dir, "fixture.test", &o);
        assert_eq!(count, 1);
        assert_eq!(seed["records"][0]["key"], "k1");
        assert_eq!(seed["records"][0]["value"]["n"], 42);
        // A bad write is skipped, never fatal.
        assert_eq!(
            flush_idb_writes(
                &dir,
                "fixture.test",
                &o,
                &[json!({"db":"","store":"kv","key":"x"})]
            ),
            0
        );
        // Empty seed for a host with nothing stored.
        assert_eq!(idb_seed(&dir, "nohost.test", &o).1, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn idb_shim_js_embeds_the_seed_and_returns_a_self_invoking_script() {
        let seed = json!({ "records": [{ "db": "d", "store": "s", "key": "k", "value": 1 }] });
        let js = idb_shim_js(&seed);
        assert!(js.starts_with("(function(seed){"));
        assert!(js.contains("kyvelix-idb-ready"));
        assert!(js.contains("__kyvelix_idb_writes__"));
        // The serialized seed is embedded verbatim (no placeholder left).
        // Key order is serde_json's (BTreeMap: db, key, store, value), so the
        // assertions are per-field rather than on one whole-object substring.
        assert!(js.contains(r#""records""#), "seed records missing");
        assert!(js.contains(r#""db":"d""#), "seed db missing");
        assert!(js.contains(r#""store":"s""#), "seed store missing");
        assert!(js.contains(r#""key":"k""#), "seed key missing");
        assert!(js.contains(r#""value":1"#), "seed value missing");
        assert!(!js.contains("__SEED__"));
    }
}
