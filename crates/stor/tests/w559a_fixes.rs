//! KYVELIX-W559A: stor isolation, clearing and persistence integration tests.

use std::path::PathBuf;

use bytes::Bytes;
use http::{Request, Response, StatusCode};
use kyvelix_core::security::origin::Origin;
use stor::quota::{StorageMask, StorageType};
use stor::{
    per_process_storage_dir, resolve_storage_dir, CookieStore, StorageContext, STORAGE_DIR_ENV,
};
use url::Url;

fn origin(s: &str) -> Origin {
    Origin::from_url(&Url::parse(s).unwrap()).unwrap()
}

struct EnvGuard;
impl EnvGuard {
    fn set(val: &std::path::Path) -> Self {
        std::env::set_var(STORAGE_DIR_ENV, val);
        Self
    }
}
impl Drop for EnvGuard {
    fn drop(&mut self) {
        std::env::remove_var(STORAGE_DIR_ENV);
    }
}

#[test]
fn w559a_storage_dir_isolation_and_env_override() {
    // Default per-process dirs are unique (pid-scoped, never the legacy
    // shared `/tmp/kyvelix-storage`).
    let a = per_process_storage_dir();
    let b = per_process_storage_dir();
    assert_ne!(a, b);
    let legacy = std::env::temp_dir().join("kyvelix-storage");
    assert_ne!(a, legacy);
    assert!(resolve_storage_dir(None).starts_with(std::env::temp_dir()));

    // Profile-scoped resolution.
    let profile = tempfile::tempdir().unwrap();
    let resolved = resolve_storage_dir(Some(profile.path()));
    assert_eq!(resolved, profile.path().join("storage"));

    // StorageContext::new on the legacy shared path redirects to a private
    // per-process dir instead of sharing `/tmp/kyvelix-storage`.
    let ctx = StorageContext::new(legacy.clone()).unwrap();
    let dir = ctx.storage_dir().to_path_buf();
    assert_ne!(dir, legacy, "legacy shared dir must not be used directly");
    assert!(dir.to_string_lossy().contains("kyvelix-storage-"));
    assert!(dir.exists());
    drop(ctx);
    let _ = std::fs::remove_dir_all(&dir);

    // Env override wins over profile.
    let envdir = tempfile::tempdir().unwrap();
    {
        let _g = EnvGuard::set(envdir.path());
        assert_eq!(resolve_storage_dir(Some(profile.path())), envdir.path().to_path_buf());
        let ctx2 = StorageContext::new_isolated(Some(profile.path())).unwrap();
        assert_eq!(ctx2.storage_dir(), envdir.path());
        // Still honours the override through `new()` too.
        let ctx3 = StorageContext::new(legacy.clone()).unwrap();
        assert_eq!(ctx3.storage_dir(), envdir.path());
    }
    assert!(resolve_storage_dir(Some(profile.path())) != envdir.path().to_path_buf());
}

#[test]
fn w559a_clear_cookies_filters_and_persists() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cookies.json");
    let store = CookieStore::new(&path).unwrap();
    {
        let jar = store.jar();
        let mut jar = jar.lock().unwrap();
        let u = Url::parse("https://example.com/").unwrap();
        jar.set_from_header(&u, "a=1; Path=/");
        jar.set_from_header(&u, "b=2; Path=/app");
        jar.set_from_header(&Url::parse("https://other.test/").unwrap(), "c=3; Path=/");
    }
    store.save().unwrap();
    assert_eq!(store.len(), 3);

    // Filter by name + domain + path.
    assert_eq!(store.clear_matching(Some("b"), None, Some("example.com"), Some("/app")), 1);
    assert_eq!(store.len(), 2);
    // Filter by url host.
    assert_eq!(store.clear_matching(None, Some("https://example.com/x"), None, None), 1);
    assert_eq!(store.len(), 1);
    assert!(store.jar().lock().unwrap().iter().any(|c| c.name == "c"));
    store.save().unwrap();

    // Persisted state matches after reload.
    let reloaded = CookieStore::new(&path).unwrap();
    assert_eq!(reloaded.len(), 1);
    assert!(reloaded.jar().lock().unwrap().iter().any(|c| c.name == "c"));

    // StorageContext::clear_cookies (CDP backing) clears all when no filters.
    let ctx_dir = tempfile::tempdir().unwrap();
    let ctx = StorageContext::new(ctx_dir.path().to_path_buf()).unwrap();
    {
        let jar = ctx.cookie_jar();
        let mut jar = jar.lock().unwrap();
        jar.set_from_header(&Url::parse("https://example.com/").unwrap(), "x=1");
    }
    assert_eq!(ctx.clear_cookies(None, None, None, None), 1);
    assert_eq!(ctx.cookie_store().len(), 0);
}

#[test]
fn w559a_clear_data_for_origin_clears_all_stores() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = StorageContext::new(dir.path().to_path_buf()).unwrap();
    let o = origin("https://example.com");
    let other = origin("https://other.test");

    // Local storage (persisted via handle drop).
    {
        let h = ctx.local_storage(&o).unwrap();
        h.set("k".into(), "v".into()).unwrap();
    }
    {
        let h = ctx.local_storage(&other).unwrap();
        h.set("keep".into(), "1".into()).unwrap();
    }
    // Session storage for two tabs.
    ctx.session_storage(1, &o).set("s".into(), "1".into()).unwrap();
    ctx.session_storage(2, &o).set("s".into(), "2".into()).unwrap();
    ctx.session_storage(1, &other).set("t".into(), "3".into()).unwrap();
    // Cache storage.
    {
        let h = ctx.cache_storage(&o);
        let req = Request::builder()
            .uri("https://example.com/r")
            .method("GET")
            .body(Bytes::new())
            .unwrap();
        let resp = Response::builder()
            .status(StatusCode::OK)
            .body(Bytes::from("body"))
            .unwrap();
        h.put("c", &req, &resp).unwrap();
    }
    // Cookies for the origin host.
    {
        let jar = ctx.cookie_jar();
        let mut jar = jar.lock().unwrap();
        jar.set_from_header(&Url::parse("https://example.com/").unwrap(), "ck=1");
        jar.set_from_header(&Url::parse("https://other.test/").unwrap(), "ck2=2");
    }
    ctx.quota_manager.add_usage(&o, StorageType::LocalStorage, 10);

    ctx.clear_data_for_origin(&o, StorageMask::ALL);

    assert_eq!(ctx.local_storage(&o).unwrap().len(), 0);
    assert_eq!(ctx.session_storage(1, &o).len(), 0);
    assert_eq!(ctx.session_storage(2, &o).len(), 0);
    assert_eq!(ctx.cache_storage(&o).list_caches().len(), 0);
    assert_eq!(ctx.cookie_store().len(), 1);
    assert_eq!(ctx.quota_manager.get_usage(&o, StorageType::LocalStorage), 0);
    // Other origin untouched.
    assert_eq!(ctx.local_storage(&other).unwrap().get("keep"), Some("1".into()));
    assert_eq!(ctx.session_storage(1, &other).len(), 1);
    assert_eq!(ctx.cookie_store().len(), 1);
    // Quota origin entry pruned when empty.
    let report = ctx.quota_manager.report();
    assert!(report.origins.iter().all(|q| q.origin != o.serialize()));
}

#[test]
fn w559a_close_tab_clears_session_storage() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = StorageContext::new(dir.path().to_path_buf()).unwrap();
    let o = origin("https://example.com");
    ctx.session_storage(7, &o).set("k".into(), "v".into()).unwrap();
    assert_eq!(ctx.session_storage(7, &o).len(), 1);
    ctx.close_tab(7);
    assert_eq!(ctx.session_storage(7, &o).len(), 0);
}

#[test]
fn w559a_local_storage_persists_without_explicit_persist() {
    let dir = tempfile::tempdir().unwrap();
    let o = origin("https://example.com");
    {
        let ctx = StorageContext::new(dir.path().to_path_buf()).unwrap();
        let h = ctx.local_storage(&o).unwrap();
        h.set("auto".into(), "saved".into()).unwrap();
        drop(h);
    }
    let ctx2 = StorageContext::new(dir.path().to_path_buf()).unwrap();
    let h2 = ctx2.local_storage(&o).unwrap();
    assert_eq!(h2.get("auto"), Some("saved".into()));
}

#[test]
fn w559a_quota_clear_prunes_empty_origins() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = StorageContext::new(dir.path().to_path_buf()).unwrap();
    let o = origin("https://example.com");
    ctx.quota_manager.add_usage(&o, StorageType::LocalStorage, 5);
    ctx.quota_manager.add_usage(&o, StorageType::CacheStorage, 7);
    ctx.quota_manager.clear(StorageMask::ALL).unwrap();
    assert!(ctx.quota_manager.report().origins.is_empty());
}

#[allow(dead_code)]
fn _unused(_: PathBuf) {}
