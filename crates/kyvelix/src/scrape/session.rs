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
//!
//! ## WKA93 — one host file, many writers
//!
//! Every surface above is a *merge* file: read it, add this capture's delta,
//! write it back. `kyvelix scrape --per-host N` runs N captures of the same
//! host **concurrently in one process**, so that read-merge-write used to be a
//! lost-update race — WKA54 lost 1 of 200 cookies exactly that way. Two things
//! are now structural:
//!
//! * [`path_lock`] serializes the whole read-merge-write per session file
//!   (plus [`FileLock`], an advisory cross-process lock, for two `scrape`
//!   processes sharing one `--session-dir`), and
//! * [`write_atomic`] gives every writer its own temp sibling. The temp name
//!   used to be `<file>.tmp.<pid>` — identical for every worker of one
//!   process, so two renames could eat each other's bytes.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use serde_json::{json, Value};

use super::sanitize_component;

// ---------------------------------------------------------------------------
// WKA93: serialized, atomic session-file writes
// ---------------------------------------------------------------------------

/// One process-wide lock per session file. The merge is read-modify-write, so
/// two workers finishing for the same host at the same moment must not both
/// merge against the same snapshot (the loser's cookie silently disappears).
fn path_lock(path: &Path) -> Arc<Mutex<()>> {
    static LOCKS: OnceLock<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>> = OnceLock::new();
    let map = LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
    Arc::clone(guard.entry(path.to_path_buf()).or_default())
}

/// Cross-process half of the same guarantee: an exclusive advisory lock on
/// `<file>.lock`, held for the read-merge-write. Best effort — a lock file we
/// cannot open just leaves the in-process mutex as the only guard.
#[cfg(unix)]
struct FileLock {
    file: std::fs::File,
}

#[cfg(unix)]
impl FileLock {
    fn acquire(path: &Path) -> Option<FileLock> {
        let mut lock_path = path.as_os_str().to_owned();
        lock_path.push(".lock");
        let file = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .open(PathBuf::from(lock_path))
            .ok()?;
        use std::os::unix::io::AsRawFd;
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } == 0 {
            Some(FileLock { file })
        } else {
            None
        }
    }
}

#[cfg(unix)]
impl Drop for FileLock {
    fn drop(&mut self) {
        use std::os::unix::io::AsRawFd;
        unsafe {
            libc::flock(self.file.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

/// Non-unix: no advisory file lock (the in-process mutex still applies).
#[cfg(not(unix))]
struct FileLock;

#[cfg(not(unix))]
impl FileLock {
    fn acquire(_path: &Path) -> Option<FileLock> {
        None
    }
}

/// A temp sibling unique to this write: `<stem>.tmp.<pid>.<seq>`. WKA93: the
/// name used to carry the pid only, so concurrent workers of one process
/// shared one temp file and their renames raced.
fn tmp_sibling(path: &Path) -> PathBuf {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    path.with_extension(format!("tmp.{}.{}", std::process::id(), seq))
}

/// Write `bytes` to `path` through a private temp file + rename, so a reader
/// (or a crash) never observes a half-written session file.
fn write_atomic(path: &Path, bytes: &[u8]) -> bool {
    let tmp = tmp_sibling(path);
    if std::fs::write(&tmp, bytes).is_err() {
        let _ = std::fs::remove_file(&tmp);
        return false;
    }
    if std::fs::rename(&tmp, path).is_err() {
        let _ = std::fs::remove_file(&tmp);
        return false;
    }
    true
}

/// Test seam (WKA93): hold the window between the read and the write open, so
/// the concurrency invariant is asserted deterministically instead of hoping
/// the scheduler interleaves. Never compiled into a release build.
#[cfg(test)]
pub(crate) static WKA93_PAUSE_MS: AtomicU64 = AtomicU64::new(0);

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
    read_cookies(&session_path(dir, host))
}

fn read_cookies(path: &Path) -> Option<Vec<Value>> {
    let text = std::fs::read_to_string(path).ok()?;
    let v: Value = serde_json::from_str(&text).ok()?;
    v.get("cookies").and_then(Value::as_array).cloned()
}

/// The result of one cookie save (KYVELIX-WKA111 P1-21/P1-22).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SaveOutcome {
    /// Cookies in the stored jar after the save.
    pub stored: usize,
    /// Cookies removed because this capture's engine **lost** them (a
    /// deletion the page performed, not an eviction we never saw).
    pub removed: usize,
    /// `false` = the file could not be written; the on-disk state is the last
    /// valid one and the caller must surface the failure.
    pub write_ok: bool,
}

impl SaveOutcome {
    fn failed(existing: usize) -> Self {
        Self {
            stored: existing,
            removed: 0,
            write_ok: false,
        }
    }
}

/// Persist one capture's cookie jar.
///
/// `observed` is the engine's `Network.getAllCookies` array (the whole jar of
/// **that** engine); `restored` is the array this CLI handed that same engine
/// before it navigated.
///
/// Two kinds of write must both survive (KYVELIX-WKA111 P1-21):
///
/// * **A page's deletion.** A cookie that the engine was *given* (`restored`)
///   and no longer has (`observed`) was deleted inside this session — a
///   logout, a consent reset, an expired `Max-Age`. The stored jar must drop
///   it; the old union could never express that ("absence is not a deletion"),
///   so a logout silently resurrected every cookie on the next run.
/// * **Another URL's cookie.** Different URLs of one host are scraped by
///   *different* engine processes with *different* jars, so a cookie only the
///   other engine saw must survive; the save therefore still merges, but
///   deletions are applied on top of the merge.
///
/// A failed write returns `write_ok: false` instead of looking successful
/// (P1-22): `write_atomic` keeps the last valid state and the caller reports
/// the failure on the URL's record. WKA93: the read-merge-write runs under the
/// file's own lock.
pub fn save_cookies(dir: &Path, host: &str, observed: &[Value], restored: &[Value]) -> SaveOutcome {
    let path = session_path(dir, host);
    if std::fs::create_dir_all(dir).is_err() {
        // Report against whatever is on disk (a stale count is enough for a
        // diagnostic that says "nothing was written").
        return SaveOutcome::failed(read_cookies(&path).map(|c| c.len()).unwrap_or(0));
    }
    let lock = path_lock(&path);
    let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    let _xproc = FileLock::acquire(&path);
    // WKA93: the read MUST be inside the lock — a snapshot taken before it is
    // exactly the stale-merge window that loses a concurrent writer's cookie.
    let mut merged = read_cookies(&path).unwrap_or_default();
    // WKA93 test seam: the lost-update window this fix has to close.
    #[cfg(test)]
    {
        let ms = WKA93_PAUSE_MS.load(Ordering::Relaxed);
        if ms > 0 {
            std::thread::sleep(std::time::Duration::from_millis(ms));
        }
    }
    // 1. deletions: restored-but-gone cookies are tombstoned.
    let mut removed = 0usize;
    for cookie in restored {
        let key = cookie_key(cookie);
        if observed.iter().any(|o| cookie_key(o) == key) {
            continue;
        }
        let before = merged.len();
        merged.retain(|m| cookie_key(m) != key);
        if merged.len() != before {
            removed += 1;
        }
    }
    // 2. everything this engine observed (last write wins per identity).
    merge_cookie_identity(&mut merged, observed);
    let stored = merged.len();
    let doc = json!({ "host": host, "cookies": merged });
    let ok = match serde_json::to_vec_pretty(&doc) {
        Ok(bytes) => write_atomic(&path, &bytes),
        Err(_) => false,
    };
    SaveOutcome {
        stored,
        removed,
        write_ok: ok,
    }
}

/// Last write wins per cookie identity (`name`, `domain`, `path`).
fn merge_cookie_identity(merged: &mut Vec<Value>, cookies: &[Value]) {
    for cookie in cookies {
        let key = cookie_key(cookie);
        match merged.iter().position(|m| cookie_key(m) == key) {
            Some(pos) => merged[pos] = cookie.clone(),
            None => merged.push(cookie.clone()),
        }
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
    read_session_storage(&session_storage_path(dir, host))
}

fn read_session_storage(path: &Path) -> BTreeMap<String, BTreeMap<String, String>> {
    let mut out: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    let Ok(text) = std::fs::read_to_string(path) else {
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
) -> bool {
    if std::fs::create_dir_all(dir).is_err() {
        return false;
    }
    // WKA93: same serialized read-merge-write as `save_cookies` — two workers
    // finishing for one host must not overwrite each other's origin.
    let path = session_storage_path(dir, host);
    let lock = path_lock(&path);
    let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    let _xproc = FileLock::acquire(&path);
    let mut all = read_session_storage(&path);
    if entries.is_empty() {
        all.remove(origin);
    } else {
        all.insert(origin.to_string(), entries.clone());
    }
    if all.is_empty() {
        // Clearing the last origin: the file itself must go. A failed removal
        // is a write failure like any other (KYVELIX-WKA111 P1-22).
        return match std::fs::remove_file(&path) {
            Ok(()) => true,
            Err(e) => e.kind() == std::io::ErrorKind::NotFound,
        };
    }
    let doc = json!({ "host": host, "origins": all });
    match serde_json::to_vec_pretty(&doc) {
        Ok(bytes) => write_atomic(&path, &bytes),
        Err(_) => false,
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
            &[],
        );
        save_cookies(
            &dir,
            "example.com",
            &[
                json!({"name":"a","value":"2","domain":"example.com","path":"/"}),
                json!({"name":"b","value":"3","domain":"example.com","path":"/"}),
            ],
            &[json!({"name":"a","value":"1","domain":"example.com","path":"/"})],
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

    /// KYVELIX-WKA111 P1-21: a page's deletion must be persisted. The engine
    /// was given `a` and `b`; its harvest no longer has `b` (a logout), so `b`
    /// must be gone from the stored jar, while `c` — a cookie another URL's
    /// engine set — survives the merge.
    #[test]
    fn wka111_a_logout_deletion_is_persisted() {
        let dir = tmp_dir("wka111-logout");
        let restored = vec![
            json!({"name":"a","value":"1","domain":"example.com","path":"/"}),
            json!({"name":"b","value":"2","domain":"example.com","path":"/"}),
        ];
        let first = save_cookies(&dir, "example.com", &restored, &[]);
        assert_eq!(first.stored, 2);
        assert!(first.write_ok);
        // Another URL of the same host stores `c` (its own jar).
        let other = save_cookies(
            &dir,
            "example.com",
            &[json!({"name":"c","value":"3","domain":"example.com","path":"/"})],
            &[],
        );
        assert_eq!(other.stored, 3, "the merge keeps both jars: {other:?}");
        // Now the logout: this engine was given {a,b} and came back with {a}.
        let gone = save_cookies(
            &dir,
            "example.com",
            &[json!({"name":"a","value":"1","domain":"example.com","path":"/"})],
            &restored,
        );
        assert_eq!(gone.removed, 1, "b was deleted: {gone:?}");
        assert_eq!(gone.stored, 2, "a and c remain: {gone:?}");
        let got = load_cookies(&dir, "example.com").expect("cookies");
        let have = names(&got);
        assert!(have.contains("a"), "{have:?}");
        assert!(
            have.contains("c"),
            "another URL's cookie must survive: {have:?}"
        );
        assert!(
            !have.contains("b"),
            "the deleted cookie came back: {have:?}"
        );
        // An empty harvest with nothing restored is not a deletion storm.
        let empty = save_cookies(&dir, "example.com", &[], &[]);
        assert_eq!(
            empty.removed, 0,
            "absence alone is not a deletion: {empty:?}"
        );
        assert_eq!(empty.stored, 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// KYVELIX-WKA111 P1-22: a write that cannot land must report failure
    /// instead of looking successful, and must leave the last valid state.
    #[cfg(unix)]
    #[test]
    fn wka111_an_unwritable_session_dir_is_reported() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tmp_dir("wka111-ro");
        std::fs::create_dir_all(&dir).expect("mkdir");
        save_cookies(
            &dir,
            "example.com",
            &[json!({"name":"a","value":"1","domain":"example.com","path":"/"})],
            &[],
        );
        // Read-only directory: the temp file cannot be created.
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).expect("chmod");
        let blocked = save_cookies(
            &dir,
            "example.com",
            &[json!({"name":"a","value":"2","domain":"example.com","path":"/"})],
            &[],
        );
        assert!(!blocked.write_ok, "a failed write must not look successful");
        let mut entries = BTreeMap::new();
        entries.insert("k".to_string(), "v".to_string());
        assert!(
            !save_session_storage_origin(&dir, "example.com", "https://example.com:443", &entries),
            "a failed sessionStorage write must not look successful"
        );
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).expect("chmod back");
        // The last valid state is intact (value 1, not the failed 2).
        let got = load_cookies(&dir, "example.com").expect("cookies");
        assert_eq!(
            got[0]["value"],
            json!("1"),
            "last valid state kept: {got:?}"
        );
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

    // -----------------------------------------------------------------------
    // WKA93 — session-completeness invariants
    // -----------------------------------------------------------------------

    /// The WKA54 shape: `n` distinct cookies for ONE host, with the four
    /// attribute shapes that used to be at risk of being skipped (expiry,
    /// session, `HttpOnly`, path prefix) plus Secure and SameSite.
    fn cookie_shapes(n: usize) -> Vec<Value> {
        (0..n)
            .map(|i| {
                let mut c = json!({
                    "name": format!("c{i}"),
                    "value": "1",
                    "domain": "127.0.0.1",
                    "path": "/",
                    "secure": false,
                    "httpOnly": false,
                    "session": true,
                    "sameSite": "Lax",
                });
                let obj = c.as_object_mut().expect("object");
                match i % 6 {
                    1 => {
                        obj.insert("expires".into(), json!(1_900_000_000.0));
                        obj.insert("session".into(), json!(false));
                    }
                    2 => {
                        obj.insert("httpOnly".into(), json!(true));
                    }
                    3 => {
                        obj.insert("path".into(), json!("/static"));
                    }
                    4 => {
                        obj.insert("secure".into(), json!(true));
                        obj.insert("sameSite".into(), json!("Strict"));
                    }
                    5 => {
                        obj.insert("sameSite".into(), json!("None"));
                    }
                    _ => {}
                }
                c
            })
            .collect()
    }

    fn names(cookies: &[Value]) -> std::collections::BTreeSet<String> {
        cookies
            .iter()
            .filter_map(|c| c.get("name").and_then(Value::as_str))
            .map(str::to_string)
            .collect()
    }

    /// The invariant: **everything the jar held after run 1 is present in
    /// run 2**. One `save_cookies` per capture, exactly as the CLI does it,
    /// with every attribute shape in the corpus.
    #[test]
    fn wka93_round_trip_keeps_all_200_cookies() {
        let dir = tmp_dir("wka93-rt");
        let all = cookie_shapes(200);
        for c in &all {
            save_cookies(&dir, "127.0.0.1", std::slice::from_ref(c), &[]);
        }
        let got = load_cookies(&dir, "127.0.0.1").expect("cookies");
        let want: std::collections::BTreeSet<String> = (0..200).map(|i| format!("c{i}")).collect();
        let have = names(&got);
        let missing: Vec<&String> = want.difference(&have).collect();
        assert!(missing.is_empty(), "run 2 lost cookies: {missing:?}");
        assert_eq!(got.len(), 200, "round trip must keep every cookie");
        // Values and attributes ride along untouched (a merge must not
        // rewrite a cookie it was not given).
        let expired = got.iter().find(|c| c["name"] == "c1").expect("c1 present");
        assert_eq!(expired["expires"], json!(1_900_000_000.0));
        assert_eq!(expired["session"], json!(false));
        let httponly = got.iter().find(|c| c["name"] == "c2").expect("c2");
        assert_eq!(httponly["httpOnly"], json!(true));
        let prefixed = got.iter().find(|c| c["name"] == "c3").expect("c3");
        assert_eq!(prefixed["path"], json!("/static"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The WKA54 arm shape: `--per-host 2` = two workers saving the same host
    /// concurrently. Nothing either worker saw may be lost.
    #[test]
    fn wka93_two_workers_keep_every_cookie() {
        use std::sync::Barrier;
        let dir = tmp_dir("wka93-two-workers");
        for round in 0..25 {
            let _ = std::fs::remove_dir_all(&dir);
            let barrier = Arc::new(Barrier::new(2));
            let mut handles = Vec::new();
            for worker in 0..2 {
                let dir = dir.clone();
                let barrier = Arc::clone(&barrier);
                handles.push(std::thread::spawn(move || {
                    barrier.wait();
                    for i in 0..40 {
                        let cookie = json!({
                            "name": format!("w{worker}c{i}"),
                            "value": "1",
                            "domain": "127.0.0.1",
                            "path": "/",
                            "secure": false,
                            "httpOnly": false,
                            "session": true,
                            "sameSite": "Lax",
                        });
                        save_cookies(&dir, "127.0.0.1", std::slice::from_ref(&cookie), &[]);
                    }
                }));
            }
            for h in handles {
                h.join().expect("worker joined");
            }
            let got = load_cookies(&dir, "127.0.0.1").expect("cookies");
            assert_eq!(
                got.len(),
                80,
                "round {round}: concurrent saves lost a cookie (got {})",
                got.len()
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Deterministic version of the same race: writer A is paused between the
    /// read and the write (the stale-snapshot window a preempted worker sits
    /// in on a loaded host), writer B completes in full. With the lock held
    /// across the read-merge-write, neither cookie can be lost.
    #[test]
    fn wka93_save_holds_the_lock_across_read_then_write() {
        use std::sync::Barrier;
        let dir = tmp_dir("wka93-lock");
        save_cookies(
            &dir,
            "127.0.0.1",
            &[json!({"name":"base","value":"1","domain":"127.0.0.1","path":"/"})],
            &[],
        );
        let barrier = Arc::new(Barrier::new(2));
        WKA93_PAUSE_MS.store(150, Ordering::Relaxed);
        let mut handles = Vec::new();
        for name in ["alpha", "beta"] {
            let dir = dir.clone();
            let barrier = Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                barrier.wait();
                save_cookies(
                    &dir,
                    "127.0.0.1",
                    &[json!({"name": name, "value": "1", "domain": "127.0.0.1", "path": "/"})],
                    &[],
                );
            }));
        }
        for h in handles {
            h.join().expect("writer joined");
        }
        WKA93_PAUSE_MS.store(0, Ordering::Relaxed);
        let got = load_cookies(&dir, "127.0.0.1").expect("cookies");
        let have = names(&got);
        for want in ["base", "alpha", "beta"] {
            assert!(have.contains(want), "lost {want} (have {have:?})");
        }
        assert_eq!(got.len(), 3);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Structural: every writer gets its own temp sibling, so two renames can
    /// never move the same bytes (the old name was `<file>.tmp.<pid>`).
    #[test]
    fn wka93_tmp_names_are_unique_per_write() {
        let dir = tmp_dir("wka93-tmp");
        std::fs::create_dir_all(&dir).expect("dir");
        let path = session_path(&dir, "127.0.0.1");
        let unique: std::collections::BTreeSet<PathBuf> =
            (0..64).map(|_| tmp_sibling(&path)).collect();
        assert_eq!(unique.len(), 64, "temp siblings collided");
        // The session file itself is never the temp target.
        assert!(unique.iter().all(|p| p != &path));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `sessionStorage` merges through the same read-merge-write, so two
    /// workers writing different origins of one host must both survive.
    #[test]
    fn wka93_session_storage_merges_under_concurrency() {
        use std::sync::Barrier;
        let dir = tmp_dir("wka93-ss");
        let barrier = Arc::new(Barrier::new(2));
        let mut handles = Vec::new();
        for worker in 0..2 {
            let dir = dir.clone();
            let barrier = Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                barrier.wait();
                for i in 0..8 {
                    let mut entries = BTreeMap::new();
                    entries.insert(format!("k{i}"), format!("w{worker}"));
                    save_session_storage_origin(
                        &dir,
                        "127.0.0.1",
                        &format!("http://127.0.0.1:{}", 9000 + worker),
                        &entries,
                    );
                }
            }));
        }
        for h in handles {
            h.join().expect("writer joined");
        }
        let got = load_session_storage(&dir, "127.0.0.1");
        assert_eq!(got.len(), 2, "one worker's origin was lost: {got:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
