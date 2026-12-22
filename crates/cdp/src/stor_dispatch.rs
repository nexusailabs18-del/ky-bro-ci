//! CDP Storage domain handlers (DOMStorage, Storage, IndexedDB, CacheStorage, DOMSnapshot, Accessibility, CSS, Profiler, HeapProfiler, Tracing, Memory, WebAuthn).
//!
//! Self-contained module the coordinator wires in. Returns Option<CdpResponse> for handled methods.

use std::collections::HashMap;
use std::sync::Arc;

use bytes::Bytes;
use dom::Document;
use http::Request;
use kyvelix_core::security::origin::Origin;
use kyvelix_fp::persona::Persona;
use kyvelix_net::cookies::CookieJar;
use serde_json::{json, Value};
use stor::{
    CacheStorage, CookieStore, IdbStore, LocalStorage, PersonaStore,
    ShadowReplay, ThrottleFabric, SessionStorage, QuotaManager, StorageMask, StorageType,
};
use url::Url;

use crate::protocol::{CdpResponse, ERR_INVALID_PARAMS};

/// Per-target storage state for CDP handlers.
pub struct StorState {
    pub local_storage: Arc<LocalStorage>,
    pub session_storage: Arc<SessionStorage>,
    pub cookie_store: Arc<CookieStore>,
    pub cache_storage: Arc<CacheStorage>,
    pub idb_store: Arc<dyn IdbStore>,
    pub persona_store: Arc<PersonaStore>,
    pub throttle_fabric: Arc<ThrottleFabric>,
    pub shadow_replay: Arc<ShadowReplay>,
    pub cookie_jar: Arc<std::sync::Mutex<CookieJar>>,
    pub quota_manager: Arc<QuotaManager>,
    /// Active target ID for session storage
    pub active_target_id: Option<u64>,
    /// Current persona for WebAuthn
    pub persona: Option<Arc<Persona>>,
}

impl StorState {
    pub fn new(
        local_storage: Arc<LocalStorage>,
        session_storage: Arc<SessionStorage>,
        cookie_store: Arc<CookieStore>,
        cache_storage: Arc<CacheStorage>,
        idb_store: Arc<dyn IdbStore>,
        persona_store: Arc<PersonaStore>,
        throttle_fabric: Arc<ThrottleFabric>,
        shadow_replay: Arc<ShadowReplay>,
        cookie_jar: Arc<std::sync::Mutex<CookieJar>>,
        quota_manager: Arc<QuotaManager>,
    ) -> Self {
        Self {
            local_storage,
            session_storage,
            cookie_store,
            cache_storage,
            idb_store,
            persona_store,
            throttle_fabric,
            shadow_replay,
            cookie_jar,
            quota_manager,
            active_target_id: None,
            persona: None,
        }
    }

    pub fn set_active_target(&mut self, target_id: u64) {
        self.active_target_id = Some(target_id);
    }

    pub fn set_persona(&mut self, persona: Arc<Persona>) {
        self.persona = Some(persona);
    }
}

/// Handle a storage-related CDP method.
/// Returns Some(response) if handled, None if not a storage method.
pub fn handle_stor_method(
    state: &StorState,
    method: &str,
    params: &Value,
    doc: Option<&Document>,
) -> Option<CdpResponse> {
    let id = params.get("id").and_then(Value::as_i64).unwrap_or(0);

    match method {
        // ---- DOMStorage domain ----
        "DOMStorage.enable" => Some(CdpResponse::ok(id, json!({}), None)),
        "DOMStorage.disable" => Some(CdpResponse::ok(id, json!({}), None)),

        "DOMStorage.getDOMStorageItems" => {
            let (origin, is_local) = dom_storage_target(params)?;
            let items = dom_storage_get_all(state, &origin, is_local);
            let entries: Vec<Value> = items.into_iter().map(|(k, v)| json!({ "key": k, "value": v })).collect();
            Some(CdpResponse::ok(id, json!({ "entries": entries }), None))
        }

        "DOMStorage.setDOMStorageItem" => {
            let (origin, is_local) = dom_storage_target(params)?;
            let key = params.get("key").and_then(Value::as_str).unwrap_or("");
            let value = params.get("value").and_then(Value::as_str).unwrap_or("");
            let res: Result<(), String> = if is_local {
                match state.local_storage.get_handle(&origin) {
                    Ok(h) => h.set(key.to_string(), value.to_string()).map_err(|e| e.to_string()),
                    Err(e) => Err(e.to_string()),
                }
            } else {
                let h = state
                    .session_storage
                    .get_handle(state.active_target_id.unwrap_or(0), &origin);
                h.set(key.to_string(), value.to_string()).map_err(|e| e.to_string())
            };
            match res {
                Ok(()) => Some(CdpResponse::ok(id, json!({}), None)),
                Err(e) => Some(CdpResponse::err(id, ERR_INVALID_PARAMS, e, None)),
            }
        }

        "DOMStorage.removeDOMStorageItem" => {
            let (origin, is_local) = dom_storage_target(params)?;
            let key = params.get("key").and_then(Value::as_str).unwrap_or("");
            if is_local {
                if let Ok(h) = state.local_storage.get_handle(&origin) {
                    h.remove(key);
                }
            } else {
                state
                    .session_storage
                    .get_handle(state.active_target_id.unwrap_or(0), &origin)
                    .remove(key);
            }
            Some(CdpResponse::ok(id, json!({}), None))
        }

        "DOMStorage.clear" => {
            let (origin, is_local) = dom_storage_target(params)?;
            if is_local {
                state.local_storage.clear_origin(&origin);
            } else {
                state
                    .session_storage
                    .clear_origin(state.active_target_id.unwrap_or(0), &origin);
            }
            Some(CdpResponse::ok(id, json!({}), None))
        }

        // ---- Storage domain ----
        "Storage.getCookies" => {
            let browser_context_id = params.get("browserContextId").and_then(Value::as_str);
            let urls = params.get("urls").and_then(|v| v.as_array())
                .map(|arr| arr.iter().filter_map(|v| v.as_str()).collect::<Vec<_>>())
                .unwrap_or_default();

            let mut cookies = Vec::new();
            let jar = state.cookie_jar.lock().unwrap();
            for url_str in urls {
                if let Ok(url) = Url::parse(url_str) {
                    if let Some(header) = jar.header_for(&url) {
                        for pair in header.split("; ") {
                            if let Some((name, value)) = pair.split_once('=') {
                                cookies.push(json!({
                                    "name": name,
                                    "value": value,
                                    "domain": url.host_str().unwrap_or(""),
                                    "path": "/",
                                    "secure": url.scheme() == "https",
                                    "httpOnly": false,
                                    "session": true,
                                    "sameSite": "Lax",
                                    "partitionKey": browser_context_id.unwrap_or(""),
                                }));
                            }
                        }
                    }
                }
            }
            drop(jar);
            Some(CdpResponse::ok(id, json!({ "cookies": cookies }), None))
        }

        "Storage.setCookies" => {
            let empty_vec = vec![];
            let cookies = params.get("cookies").and_then(|v| v.as_array()).unwrap_or(&empty_vec);
            let mut jar = state.cookie_jar.lock().unwrap();
            for cookie in cookies {
                let name = cookie.get("name").and_then(|v| v.as_str()).unwrap_or("");
                let value = cookie.get("value").and_then(|v| v.as_str()).unwrap_or("");
                let domain = cookie.get("domain").and_then(|v| v.as_str()).unwrap_or("");
                let path = cookie.get("path").and_then(|v| v.as_str()).unwrap_or("/");
                let secure = cookie.get("secure").and_then(|v| v.as_bool()).unwrap_or(false);
                let http_only = cookie.get("httpOnly").and_then(|v| v.as_bool()).unwrap_or(false);
                let same_site = cookie.get("sameSite").and_then(|v| v.as_str()).unwrap_or("Lax");
                let expires = cookie.get("expires").and_then(|v| v.as_f64());

                if name.is_empty() || domain.is_empty() {
                    continue;
                }

                let mut set_cookie = format!("{}={}; Domain={}; Path={}", name, value, domain, path);
                if secure { set_cookie.push_str("; Secure"); }
                if http_only { set_cookie.push_str("; HttpOnly"); }
                if let Some(exp) = expires {
                    set_cookie.push_str(&format!("; Expires={}", httpdate::fmt_http_date(std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs_f64(exp))));
                }
                set_cookie.push_str(&format!("; SameSite={}", same_site));

                if let Ok(url) = Url::parse(&format!("http{}://{}{}", if secure { "s" } else { "" }, domain, path)) {
                    jar.set_from_header(&url, &set_cookie);
                }
            }
            drop(jar);
            state.cookie_store.save().ok();
            Some(CdpResponse::ok(id, json!({}), None))
        }

        "Storage.clearCookies" => {
            // KYVELIX-W563A/W567A: real clear through stor's filter + persist
            // (previously a no-op lock + save).
            let name = params.get("name").and_then(|v| v.as_str());
            let url_str = params.get("url").and_then(|v| v.as_str());
            let domain = params.get("domain").and_then(|v| v.as_str());
            let path = params.get("path").and_then(|v| v.as_str());
            let _partition_key = params.get("partitionKey").and_then(|v| v.as_str());
            let _removed = state.cookie_store.clear_matching(name, url_str, domain, path);
            let _ = state.cookie_store.save();
            Some(CdpResponse::ok(id, json!({}), None))
        }

        "Storage.getUsageAndQuota" => {
            let origin_str = params.get("origin").and_then(Value::as_str).unwrap_or("");
            let _origin = Origin::from_url(&Url::parse(origin_str).unwrap_or_else(|_| Url::parse("https://example.com").unwrap())).unwrap_or_else(|| Origin::new("https".into(), "example.com".into(), 443));
            let (usage, quota) = state.quota_manager.get_origin_quota(&_origin);
            Some(CdpResponse::ok(id, json!({ "usage": usage, "quota": quota }), None))
        }

        "Storage.getStorageKeyForFrame" => {
            Some(CdpResponse::ok(id, json!({ "storageKey": "https://example.com" }), None))
        }

        "Storage.clearDataForOrigin" => {
            let origin_str = params.get("origin").and_then(Value::as_str).unwrap_or("");
            let origin = Origin::from_url(&Url::parse(origin_str).unwrap_or_else(|_| Url::parse("https://example.com").unwrap())).unwrap_or_else(|| Origin::new("https".into(), "example.com".into(), 443));
            // KYVELIX-W563A/W567A: CDP sends storageTypes as a string
            // ("cookies,local_storage,..."); legacy callers sent a numeric
            // bitmask. Parse both, then clear the selected backends + quota.
            let mask = parse_storage_mask(params.get("storageTypes"));
            let _ = storage_clear_for_origin(state, &origin, mask);
            Some(CdpResponse::ok(id, json!({}), None))
        }

        "Storage.clearDataForStorageKey" => {
            Some(CdpResponse::ok(id, json!({}), None))
        }

        // ---- IndexedDB domain (read-only) ----
        "IndexedDB.enable" => Some(CdpResponse::ok(id, json!({}), None)),
        "IndexedDB.disable" => Some(CdpResponse::ok(id, json!({}), None)),

        "IndexedDB.requestDatabaseNames" => {
            let origin_str = params.get("origin").and_then(Value::as_str).unwrap_or("");
            let origin = Origin::from_url(&Url::parse(origin_str).unwrap_or_else(|_| Url::parse("https://example.com").unwrap())).unwrap_or_else(|| Origin::new("https".into(), "example.com".into(), 443));
            let names = state.idb_store.list_databases(&origin);
            Some(CdpResponse::ok(id, json!({ "databaseNames": names }), None))
        }

        "IndexedDB.requestDatabase" => {
            let origin_str = params.get("origin").and_then(Value::as_str).unwrap_or("");
            let name = params.get("name").and_then(Value::as_str).unwrap_or("");
            let origin = Origin::from_url(&Url::parse(origin_str).unwrap_or_else(|_| Url::parse("https://example.com").unwrap())).unwrap_or_else(|| Origin::new("https".into(), "example.com".into(), 443));
            match state.idb_store.open(&origin, name) {
                Ok(handle) => {
                    let object_stores = handle.object_store_names().into_iter().map(|n| json!({
                        "name": n,
                        "keyPath": null,
                        "autoIncrement": false,
                        "indexes": [],
                    })).collect::<Vec<_>>();
                    Some(CdpResponse::ok(id, json!({
                        "database": {
                            "name": name,
                            "version": 1,
                            "objectStores": object_stores,
                        }
                    }), None))
                }
                Err(_) => Some(CdpResponse::err(id, ERR_INVALID_PARAMS, "Database not found", None)),
            }
        }

        "IndexedDB.requestData" => {
            let origin_str = params.get("origin").and_then(Value::as_str).unwrap_or("");
            let database_name = params.get("databaseName").and_then(Value::as_str).unwrap_or("");
            let object_store_name = params.get("objectStoreName").and_then(Value::as_str).unwrap_or("");
            let index_name = params.get("indexName").and_then(|v| v.as_str());
            let skip_count = params.get("skipCount").and_then(Value::as_u64).unwrap_or(0);
            let page_size = params.get("pageSize").and_then(Value::as_u64).unwrap_or(100);

            let origin = Origin::from_url(&Url::parse(origin_str).unwrap_or_else(|_| Url::parse("https://example.com").unwrap())).unwrap_or_else(|| Origin::new("https".into(), "example.com".into(), 443));
            let handle = match state.idb_store.open(&origin, database_name) {
                Ok(h) => h,
                Err(_) => return Some(CdpResponse::err(id, ERR_INVALID_PARAMS, "Database not found", None)),
            };

            let records = if let Some(idx_name) = index_name {
                handle.index_get_all_records(object_store_name, idx_name)
            } else {
                handle.get_all(object_store_name)
            };

            let paged: Vec<_> = records.into_iter().skip(skip_count as usize).take(page_size as usize).collect();
            let entries: Vec<Value> = paged.into_iter().map(|r| json!({
                "key": r.key,
                "primaryKey": r.key,
                "value": r.value,
            })).collect();

            Some(CdpResponse::ok(id, json!({ "entries": entries, "hasMore": false }), None))
        }

        "IndexedDB.getMetadata" => {
            Some(CdpResponse::ok(id, json!({ "metadata": {} }), None))
        }

        // ---- CacheStorage domain ----
        "CacheStorage.requestCacheNames" => {
            let origin_str = params.get("origin").and_then(Value::as_str).unwrap_or("");
            let handle = state.cache_storage.get_handle(origin_str);
            let names = handle.list_caches();
            Some(CdpResponse::ok(id, json!({ "cacheNames": names }), None))
        }

        "CacheStorage.requestEntries" => {
            let origin_str = params.get("origin").and_then(Value::as_str).unwrap_or("");
            let cache_name = params.get("cacheName").and_then(Value::as_str).unwrap_or("");
            let handle = state.cache_storage.get_handle(origin_str);
            let keys = handle.keys(cache_name);
            let entries: Vec<Value> = keys.into_iter().map(|k| json!({
                "request": { "url": k.url(), "method": k.method() },
                "response": { "status": 200 },
            })).collect();
            Some(CdpResponse::ok(id, json!({ "entries": entries }), None))
        }

        "CacheStorage.requestCachedResponse" => {
            let origin_str = params.get("origin").and_then(Value::as_str).unwrap_or("");
            let cache_name = params.get("cacheName").and_then(Value::as_str).unwrap_or("");
            let request_url = params.get("request").and_then(|v| v.get("url")).and_then(Value::as_str).unwrap_or("");
            let request_method = params.get("request").and_then(|v| v.get("method")).and_then(Value::as_str).unwrap_or("GET");

            let handle = state.cache_storage.get_handle(origin_str);
            let req = Request::builder()
                .uri(request_url)
                .method(request_method)
                .body(Bytes::new())
                .unwrap();
            let resp = handle.match_request(cache_name, &req);
            match resp {
                Some(r) => Some(CdpResponse::ok(id, json!({
                    "response": {
                        "status": r.status().as_u16(),
                        "headers": r.headers().iter().map(|(k, v)| json!({ "name": k.as_str(), "value": v.to_str().unwrap_or("") })).collect::<Vec<_>>(),
                    }
                }), None)),
                None => Some(CdpResponse::ok(id, json!({}), None)),
            }
        }

        "CacheStorage.deleteCache" => {
            let origin_str = params.get("origin").and_then(Value::as_str).unwrap_or("");
            let cache_name = params.get("cacheName").and_then(Value::as_str).unwrap_or("");
            let handle = state.cache_storage.get_handle(origin_str);
            handle.delete_cache(cache_name);
            Some(CdpResponse::ok(id, json!({}), None))
        }

        "CacheStorage.deleteEntry" => {
            let origin_str = params.get("origin").and_then(Value::as_str).unwrap_or("");
            let cache_name = params.get("cacheName").and_then(Value::as_str).unwrap_or("");
            let request_url = params.get("request").and_then(|v| v.get("url")).and_then(Value::as_str).unwrap_or("");
            let request_method = params.get("request").and_then(|v| v.get("method")).and_then(Value::as_str).unwrap_or("GET");

            let handle = state.cache_storage.get_handle(origin_str);
            let req = Request::builder()
                .uri(request_url)
                .method(request_method)
                .body(Bytes::new())
                .unwrap();
            handle.delete(cache_name, &req);
            Some(CdpResponse::ok(id, json!({}), None))
        }

        // ---- DOMSnapshot domain ----
        "DOMSnapshot.captureSnapshot" => {
            let empty_vec = vec![];
            let computed_styles = params.get("computedStyles").and_then(|v| v.as_array()).unwrap_or(&empty_vec);
            let include_dom_rects = params.get("includeDOMRects").and_then(Value::as_bool).unwrap_or(false);
            let include_paint_order = params.get("includePaintOrder").and_then(Value::as_bool).unwrap_or(false);
            let include_blended_background_colors = params.get("includeBlendedBackgroundColors").and_then(Value::as_bool).unwrap_or(false);

            let doc = doc?;
            let snapshot = capture_dom_snapshot(doc, computed_styles, include_dom_rects, include_paint_order, include_blended_background_colors);
            Some(CdpResponse::ok(id, snapshot, None))
        }

        // ---- Accessibility domain ----
        "Accessibility.getFullAXTree" => {
            let doc = doc?;
            let ax_tree = build_ax_tree(doc);
            Some(CdpResponse::ok(id, json!({ "nodes": ax_tree }), None))
        }

        "Accessibility.getPartialAXTree" => {
            let doc = doc?;
            let node_id = params.get("nodeId").and_then(Value::as_i64).unwrap_or(0);
            let fetch_relatives = params.get("fetchRelatives").and_then(Value::as_bool).unwrap_or(false);
            let ax_tree = build_partial_ax_tree(doc, node_id, fetch_relatives);
            Some(CdpResponse::ok(id, json!({ "nodes": ax_tree }), None))
        }

        // ---- CSS domain ----
        "CSS.enable" => Some(CdpResponse::ok(id, json!({}), None)),
        "CSS.disable" => Some(CdpResponse::ok(id, json!({}), None)),

        "CSS.getComputedStyleForNode" => {
            let node_id = params.get("nodeId").and_then(Value::as_i64).unwrap_or(0);
            let doc = doc?;
            let style = get_computed_style_for_node(doc, node_id);
            Some(CdpResponse::ok(id, json!({ "computedStyle": style }), None))
        }

        "CSS.getMatchedStylesForNode" => {
            let node_id = params.get("nodeId").and_then(Value::as_i64).unwrap_or(0);
            let doc = doc?;
            let matched = get_matched_styles_for_node(doc, node_id);
            Some(CdpResponse::ok(id, json!({ "matchedStyles": matched }), None))
        }

        "CSS.getInlineStylesForNode" => {
            let node_id = params.get("nodeId").and_then(Value::as_i64).unwrap_or(0);
            let doc = doc?;
            let inline = get_inline_styles_for_node(doc, node_id);
            Some(CdpResponse::ok(id, json!({ "inlineStyle": inline }), None))
        }

        // ---- Profiler domain ----
        "Profiler.enable" => Some(CdpResponse::ok(id, json!({}), None)),
        "Profiler.disable" => Some(CdpResponse::ok(id, json!({}), None)),
        "Profiler.start" => Some(CdpResponse::ok(id, json!({}), None)),
        "Profiler.stop" => {
            Some(CdpResponse::ok(id, json!({
                "profile": {
                    "nodes": [],
                    "startTime": 0.0,
                    "endTime": 0.0,
                    "samples": [],
                    "timeDeltas": [],
                }
            }), None))
        }

        // ---- HeapProfiler domain ----
        "HeapProfiler.enable" => Some(CdpResponse::ok(id, json!({}), None)),
        "HeapProfiler.disable" => Some(CdpResponse::ok(id, json!({}), None)),
        "HeapProfiler.takeHeapSnapshot" => {
            Some(CdpResponse::ok(id, json!({ "snapshotId": "snapshot_1" }), None))
        }

        // ---- Tracing domain ----
        "Tracing.start" => Some(CdpResponse::ok(id, json!({}), None)),
        "Tracing.end" => {
            Some(CdpResponse::ok(id, json!({}), None))
        }

        // ---- Memory domain ----
        "Memory.getDOMCounters" => {
            let doc = doc?;
            let counters = get_dom_counters(doc);
            Some(CdpResponse::ok(id, json!({ "counters": counters }), None))
        }

        // ---- WebAuthn domain ----
        "WebAuthn.enable" => Some(CdpResponse::ok(id, json!({}), None)),
        "WebAuthn.disable" => Some(CdpResponse::ok(id, json!({}), None)),

        "WebAuthn.addVirtualAuthenticator" => {
            let _options = params.get("options").cloned().unwrap_or(json!({}));
            let authenticator_id = format!("auth_{}", uuid::Uuid::new_v4().simple());
            Some(CdpResponse::ok(id, json!({ "authenticatorId": authenticator_id }), None))
        }

        "WebAuthn.removeVirtualAuthenticator" => {
            let _authenticator_id = params.get("authenticatorId").and_then(Value::as_str).unwrap_or("");
            Some(CdpResponse::ok(id, json!({}), None))
        }

        "WebAuthn.setAutomaticPresenceSimulation" => Some(CdpResponse::ok(id, json!({}), None)),
        "WebAuthn.setUserVerified" => Some(CdpResponse::ok(id, json!({}), None)),

        "WebAuthn.addCredential" => Some(CdpResponse::ok(id, json!({}), None)),
        "WebAuthn.getCredential" => Some(CdpResponse::ok(id, json!({ "credential": {} }), None)),
        "WebAuthn.getCredentials" => Some(CdpResponse::ok(id, json!({ "credentials": [] }), None)),
        "WebAuthn.removeCredential" => Some(CdpResponse::ok(id, json!({}), None)),
        "WebAuthn.clearCredentials" => Some(CdpResponse::ok(id, json!({}), None)),

        _ => None,
    }
}

/// Parse storageId like "https://example.com:443" into Origin.
fn parse_storage_id(storage_id: &str) -> Option<Origin> {
    if storage_id.is_empty() {
        return None;
    }
    let url = Url::parse(storage_id).ok()?;
    Origin::from_url(&url)
}

/// KYVELIX-W563A/W567A: DOMStorage storageId is the CDP dictionary
/// `{securityOrigin|storageKey, isLocalStorage}`; accept a bare origin
/// string too for older callers.
fn dom_storage_target(params: &Value) -> Option<(Origin, bool)> {
    let sid = params.get("storageId")?;
    if let Some(s) = sid.as_str() {
        return parse_storage_id(s).map(|o| (o, true));
    }
    let is_local = sid
        .get("isLocalStorage")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let origin_str = sid
        .get("securityOrigin")
        .and_then(Value::as_str)
        .or_else(|| sid.get("storageKey").and_then(Value::as_str))?;
    parse_storage_id(origin_str).map(|o| (o, is_local))
}

fn dom_storage_get_all(
    state: &StorState,
    origin: &Origin,
    is_local: bool,
) -> HashMap<String, String> {
    if is_local {
        state
            .local_storage
            .get_handle(origin)
            .map(|h| h.get_all())
            .unwrap_or_default()
    } else {
        state
            .session_storage
            .get_handle(state.active_target_id.unwrap_or(0), origin)
            .get_all()
    }
}

/// Parse CDP `Storage.clearDataForOrigin.storageTypes` (space/comma separated
/// type names, or the legacy numeric bitmask).
fn parse_storage_mask(v: Option<&Value>) -> StorageMask {
    match v {
        Some(Value::Number(n)) => StorageMask(n.as_u64().unwrap_or(0) as u32),
        Some(Value::String(s)) => {
            let mut mask = StorageMask(0);
            for tok in s.split(|c: char| c == ',' || c == ' ' || c == '\t') {
                let t = tok.trim().to_ascii_lowercase();
                if t.is_empty() {
                    continue;
                }
                match t.as_str() {
                    "all" => mask |= StorageMask::ALL,
                    "cookies" => mask |= StorageMask::COOKIES,
                    "local_storage" | "localstorage" | "local-storage" => {
                        mask |= StorageMask::LOCAL_STORAGE
                    }
                    "session_storage" | "sessionstorage" | "session-storage" => {
                        mask |= StorageMask::SESSION_STORAGE
                    }
                    "indexeddb" | "indexed_db" | "indexed-db" => {
                        mask |= StorageMask::INDEXED_DB
                    }
                    "cache_storage" | "cachestorage" | "cache-storage" => {
                        mask |= StorageMask::CACHE_STORAGE
                    }
                    "service_workers" | "serviceworkers" => {
                        mask |= StorageMask::SERVICE_WORKER
                    }
                    "file_systems" | "filesystems" => mask |= StorageMask::FILE_SYSTEM,
                    _ => {}
                }
            }
            mask
        }
        _ => StorageMask::ALL,
    }
}

/// Clear the selected storage backends for `origin` (same semantics as
/// `stor::StorageContext::clear_data_for_origin`).
fn storage_clear_for_origin(state: &StorState, origin: &Origin, mask: StorageMask) {
    if mask.contains(StorageType::LocalStorage) {
        state.local_storage.clear_origin(origin);
    }
    if mask.contains(StorageType::SessionStorage) {
        state.session_storage.clear_origin_all_tabs(origin);
    }
    if mask.contains(StorageType::CacheStorage) {
        state.cache_storage.clear_origin(&origin.serialize());
    }
    if mask.contains(StorageType::IndexedDB) {
        state.idb_store.clear_origin(origin);
    }
    if mask.contains(StorageType::Cookies) {
        state
            .cookie_store
            .clear_matching(None, None, Some(&origin.host), None);
        let _ = state.cookie_store.save();
    }
    state.quota_manager.clear_origin(origin, mask);
}

/// Build DOMSnapshot from a document.
fn capture_dom_snapshot(
    doc: &Document,
    _computed_styles: &[Value],
    include_dom_rects: bool,
    _include_paint_order: bool,
    _include_blended_background_colors: bool,
) -> Value {
    let mut documents = Vec::new();
    let mut nodes = Vec::new();
    let mut strings = Vec::new();

    strings.push("#document".to_string());
    nodes.push(json!({
        "nodeType": 9,
        "nodeName": 0,
        "childNodeCount": 1,
    }));

    if let Some(root) = doc.document_element() {
        walk_dom_for_snapshot(doc, root, &mut nodes, &mut strings, &mut documents, include_dom_rects);
    }

    json!({
        "documents": documents,
        "nodes": nodes,
        "strings": strings,
    })
}

fn walk_dom_for_snapshot(
    doc: &Document,
    node_id: dom::node::NodeId,
    nodes: &mut Vec<Value>,
    strings: &mut Vec<String>,
    documents: &mut Vec<Value>,
    include_dom_rects: bool,
) -> usize {
    let node = doc.node(node_id).unwrap();
    let current_index = nodes.len();

    let (node_type, node_name, node_value) = match &node.data {
        dom::NodeData::Element(el) => {
            let name_idx = get_or_add_string(strings, &el.tag_name.to_uppercase());
            (1, name_idx, 0)
        }
        dom::NodeData::Text(t) => {
            let val_idx = get_or_add_string(strings, t);
            (3, 0, val_idx)
        }
        dom::NodeData::Comment(c) => {
            let val_idx = get_or_add_string(strings, c);
            (8, 0, val_idx)
        }
        // KYVELIX-W124A: DOMSnapshot reports a processing instruction as
        // nodeType 7 with the target as its name and the data as its value.
        dom::NodeData::ProcessingInstruction { target, data } => {
            let name_idx = get_or_add_string(strings, target);
            let val_idx = get_or_add_string(strings, data);
            (7, name_idx, val_idx)
        }
        _ => (0, 0, 0),
    };

    let mut child_indices = Vec::new();
    if let Some(children) = doc.children(node_id) {
        for &child in children {
            child_indices.push(walk_dom_for_snapshot(doc, child, nodes, strings, documents, include_dom_rects));
        }
    }

    let mut node_json = json!({
        "nodeType": node_type,
        "nodeName": node_name,
        "nodeValue": node_value,
        "childNodeCount": child_indices.len(),
    });

    if !child_indices.is_empty() {
        node_json["children"] = Value::Array(child_indices.iter().map(|&i| json!(i)).collect());
    }

    if let dom::NodeData::Element(el) = &node.data {
        let mut attrs = Vec::new();
        for attr in &el.attrs {
            let name_idx = get_or_add_string(strings, &attr.name);
            let value_idx = get_or_add_string(strings, &attr.value);
            attrs.push(json!({ "name": name_idx, "value": value_idx }));
        }
        if !attrs.is_empty() {
            node_json["attributes"] = Value::Array(attrs);
        }
    }

    if include_dom_rects {
        node_json["layout"] = json!({
            "nodeIndex": current_index,
            "bounds": [0.0, 0.0, 0.0, 0.0],
            "content": [0.0, 0.0, 0.0, 0.0],
        });
    }

    nodes.push(node_json);
    current_index
}

fn get_or_add_string(strings: &mut Vec<String>, s: &str) -> usize {
    if let Some(idx) = strings.iter().position(|x| x == s) {
        idx
    } else {
        strings.push(s.to_string());
        strings.len() - 1
    }
}

/// Build accessibility tree from DOM.
fn build_ax_tree(doc: &Document) -> Vec<Value> {
    let mut nodes = Vec::new();
    if let Some(root) = doc.document_element() {
        build_ax_node(doc, root, &mut nodes, None);
    }
    nodes
}

fn build_ax_node(doc: &Document, node_id: dom::node::NodeId, nodes: &mut Vec<Value>, parent_id: Option<usize>) -> usize {
    let node = doc.node(node_id).unwrap();
    let current_id = nodes.len();

    let (role, name) = match &node.data {
        dom::NodeData::Element(el) => {
            let role = element_role(&el.tag_name);
            let name = el.attrs.iter().find(|a| a.name == "aria-label")
                .map(|a| a.value.clone())
                .or_else(|| {
                    if el.tag_name == "img" {
                        el.attrs.iter().find(|a| a.name == "alt").map(|a| a.value.clone())
                    } else {
                        None
                    }
                })
                .or_else(|| {
                    let text = doc.text_content(node_id);
                    if !text.trim().is_empty() { Some(text) } else { None }
                });
            (role, name)
        }
        dom::NodeData::Text(t) => {
            if t.trim().is_empty() {
                return current_id;
            }
            ("text".to_string(), Some(t.clone()))
        }
        _ => ("generic".to_string(), None),
    };

    let mut children = Vec::new();
    if let Some(child_ids) = doc.children(node_id) {
        for &child in child_ids {
            children.push(build_ax_node(doc, child, nodes, Some(current_id)));
        }
    }

    let mut node_json = json!({
        "role": { "value": role },
        "childIds": children,
    });

    if let Some(name) = name {
        node_json["name"] = json!({ "value": name });
    }

    if let Some(pid) = parent_id {
        node_json["parentId"] = json!(pid);
    }

    nodes.push(node_json);
    current_id
}

fn element_role(tag: &str) -> String {
    match tag {
        "a" => "link",
        "button" => "button",
        "input" => "textbox",
        "select" => "combobox",
        "textarea" => "textbox",
        "img" => "image",
        "h1" => "heading",
        "h2" => "heading",
        "h3" => "heading",
        "h4" => "heading",
        "h5" => "heading",
        "h6" => "heading",
        "nav" => "navigation",
        "main" => "main",
        "header" => "banner",
        "footer" => "contentinfo",
        "form" => "form",
        "table" => "table",
        "ul" => "list",
        "ol" => "list",
        "li" => "listitem",
        _ => "generic",
    }.to_string()
}

fn build_partial_ax_tree(doc: &Document, _node_id: i64, _fetch_relatives: bool) -> Vec<Value> {
    build_ax_tree(doc)
}

/// Get computed style for a node.
///
/// KYVELIX-W134A: was a hardcoded three-property stub (`display: block`,
/// `color: rgb(0, 0, 0)`, `font-size: 16px`) returned for every node, so
/// every CDP consumer read fiction. It now runs the real cascade —
/// `css::compute_document_styles` over the document's own `<style>` sheets
/// plus the inline `style` attribute, with the property set derived from
/// what the cascade actually declares (see
/// `crate::offset_bridge::computed_style_for_document`).
fn get_computed_style_for_node(doc: &Document, node_id: i64) -> Vec<Value> {
    let cdp_node_id = node_id;
    if cdp_node_id == 1 || cdp_node_id < 2 {
        return vec![];
    }
    let dom_node_id = dom::node::NodeId::new((cdp_node_id - 2) as u32);
    crate::offset_bridge::computed_style_for_document(doc, dom_node_id)
}

fn get_matched_styles_for_node(_doc: &Document, _node_id: i64) -> Vec<Value> {
    vec![]
}

fn get_inline_styles_for_node(doc: &Document, node_id: i64) -> Value {
    let cdp_node_id = node_id;
    if cdp_node_id < 2 {
        return json!({});
    }
    let dom_node_id = dom::node::NodeId::new((cdp_node_id - 2) as u32);
    let node = doc.node(dom_node_id);
    if let Some(node) = node {
        if let dom::NodeData::Element(el) = &node.data {
            let mut style = HashMap::new();
            for attr in &el.attrs {
                if attr.name == "style" {
                    for decl in attr.value.split(';') {
                        if let Some((prop, val)) = decl.split_once(':') {
                            style.insert(prop.trim().to_string(), val.trim().to_string());
                        }
                    }
                }
            }
            return json!({
                "style": {
                    "cssProperties": style.into_iter().map(|(n, v)| json!({ "name": n, "value": v })).collect::<Vec<_>>(),
                }
            });
        }
    }
    json!({})
}

fn get_dom_counters(doc: &Document) -> Value {
    let node_count = doc.arena.len();
    let element_count = doc.arena.iter().filter(|n| n.data.as_element().is_some()).count();
    let text_count = doc.arena.iter().filter(|n| n.data.as_text().is_some()).count();

    json!({
        "documents": 1,
        "nodes": node_count,
        "elements": element_count,
        "textNodes": text_count,
        "eventListeners": 0,
        "layoutObjects": element_count,
        "layoutCount": 0,
        "recalcStyleCount": 0,
    })
}

/// HAR module for building HAR 1.2 JSON.
pub mod har {
    use serde_json::{json, Value};
    use std::time::{SystemTime, UNIX_EPOCH};

    #[derive(Debug, Clone)]
    pub struct HarEntry {
        pub started_date_time: String,
        pub time: f64,
        pub request: HarRequest,
        pub response: HarResponse,
        pub timings: HarTimings,
    }

    #[derive(Debug, Clone)]
    pub struct HarRequest {
        pub method: String,
        pub url: String,
        pub http_version: String,
        pub headers: Vec<HarHeader>,
        pub query_string: Vec<HarQueryParam>,
        pub cookies: Vec<HarCookie>,
        pub headers_size: i64,
        pub body_size: i64,
        pub post_data: Option<HarPostData>,
    }

    #[derive(Debug, Clone)]
    pub struct HarPostData {
        pub mime_type: String,
        pub params: Vec<HarPostParam>,
        pub text: Option<String>,
    }

    #[derive(Debug, Clone)]
    pub struct HarPostParam {
        pub name: String,
        pub value: String,
        pub file_name: Option<String>,
        pub content_type: Option<String>,
    }

    #[derive(Debug, Clone)]
    pub struct HarResponse {
        pub status: u16,
        pub status_text: String,
        pub http_version: String,
        pub headers: Vec<HarHeader>,
        pub cookies: Vec<HarCookie>,
        pub content: HarContent,
        pub headers_size: i64,
        pub body_size: i64,
        pub redirect_url: String,
    }

    #[derive(Debug, Clone)]
    pub struct HarContent {
        pub size: i64,
        pub mime_type: String,
        pub text: Option<String>,
        pub encoding: Option<String>,
    }

    #[derive(Debug, Clone)]
    pub struct HarTimings {
        pub blocked: Option<f64>,
        pub dns: Option<f64>,
        pub connect: Option<f64>,
        pub send: f64,
        pub wait: f64,
        pub receive: f64,
        pub ssl: Option<f64>,
    }

    #[derive(Debug, Clone)]
    pub struct HarHeader {
        pub name: String,
        pub value: String,
    }

    #[derive(Debug, Clone)]
    pub struct HarQueryParam {
        pub name: String,
        pub value: String,
    }

    #[derive(Debug, Clone)]
    pub struct HarCookie {
        pub name: String,
        pub value: String,
        pub path: String,
        pub domain: String,
        pub expires: Option<String>,
        pub http_only: bool,
        pub secure: bool,
    }

    pub fn build_har(entries: &[HarEntry]) -> Value {
        json!({
            "log": {
                "version": "1.2",
                "creator": {
                    "name": "Kyvelix",
                    "version": "0.1.0",
                },
                "entries": entries.iter().map(|e| json!({
                    "startedDateTime": e.started_date_time,
                    "time": e.time,
                    "request": {
                        "method": e.request.method,
                        "url": e.request.url,
                        "httpVersion": e.request.http_version,
                        "headers": e.request.headers.iter().map(|h| json!({ "name": h.name, "value": h.value })).collect::<Vec<_>>(),
                        "queryString": e.request.query_string.iter().map(|q| json!({ "name": q.name, "value": q.value })).collect::<Vec<_>>(),
                        "cookies": e.request.cookies.iter().map(|c| json!({
                            "name": c.name, "value": c.value, "path": c.path, "domain": c.domain,
                            "expires": c.expires, "httpOnly": c.http_only, "secure": c.secure
                        })).collect::<Vec<_>>(),
                        "headersSize": e.request.headers_size,
                        "bodySize": e.request.body_size,
                        "postData": e.request.post_data.as_ref().map(|pd| json!({
                            "mimeType": pd.mime_type,
                            "params": pd.params.iter().map(|p| json!({
                                "name": p.name,
                                "value": p.value,
                                "fileName": p.file_name,
                                "contentType": p.content_type,
                            })).collect::<Vec<_>>(),
                            "text": pd.text,
                        })),
                    },
                    "response": {
                        "status": e.response.status,
                        "statusText": e.response.status_text,
                        "httpVersion": e.response.http_version,
                        "headers": e.response.headers.iter().map(|h| json!({ "name": h.name, "value": h.value })).collect::<Vec<_>>(),
                        "cookies": e.response.cookies.iter().map(|c| json!({
                            "name": c.name, "value": c.value, "path": c.path, "domain": c.domain,
                            "expires": c.expires, "httpOnly": c.http_only, "secure": c.secure
                        })).collect::<Vec<_>>(),
                        "content": {
                            "size": e.response.content.size,
                            "mimeType": e.response.content.mime_type,
                            "text": e.response.content.text,
                            "encoding": e.response.content.encoding,
                        },
                        "headersSize": e.response.headers_size,
                        "bodySize": e.response.body_size,
                        "redirectURL": e.response.redirect_url,
                    },
                    "timings": {
                        "blocked": e.timings.blocked,
                        "dns": e.timings.dns,
                        "connect": e.timings.connect,
                        "send": e.timings.send,
                        "wait": e.timings.wait,
                        "receive": e.timings.receive,
                        "ssl": e.timings.ssl,
                    },
                })).collect::<Vec<_>>(),
            }
        })
    }

    pub fn now_iso8601() -> String {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        let secs = now.as_secs();
        let millis = now.subsec_millis();
        format!("2024-01-01T00:00:{:02}.{:03}Z", secs % 60, millis)
    }

    /// Convert a ResourceReport to a HarEntry for HAR recording.
    pub fn resource_report_to_har_entry(report: &crate::net_dispatch::ResourceReport) -> HarEntry {
        // Convert request headers
        let request_headers: Vec<HarHeader> = report
            .request_headers
            .iter()
            .map(|(k, v)| HarHeader {
                name: k.clone(),
                value: v.as_str().unwrap_or("").to_string(),
            })
            .collect();

        // Convert response headers
        let response_headers: Vec<HarHeader> = report
            .response_headers
            .iter()
            .map(|(k, v)| HarHeader {
                name: k.clone(),
                value: v.as_str().unwrap_or("").to_string(),
            })
            .collect();

        // Extract charset from mime_type
        let charset = report
            .mime_type
            .split(';')
            .nth(1)
            .map(|p| p.split('=').nth(1).unwrap_or("").trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "utf-8".to_string());

        // Build query string from URL
        let query_string: Vec<HarQueryParam> = url::Url::parse(&report.url)
            .map(|u| {
                u.query_pairs()
                    .map(|(k, v)| HarQueryParam {
                        name: k.into_owned(),
                        value: v.into_owned(),
                    })
                    .collect()
            })
            .unwrap_or_default();

        HarEntry {
            started_date_time: now_iso8601(),
            time: report.request_time * 1000.0, // Convert to milliseconds
            request: HarRequest {
                method: report.method.clone(),
                url: report.url.clone(),
                http_version: report.protocol.clone(),
                headers: request_headers,
                query_string,
                cookies: vec![], // TODO: extract cookies from headers
                headers_size: -1, // Unknown
                body_size: report.post_data.as_ref().map(|s| s.len() as i64).unwrap_or(0),
                post_data: report.post_data.as_ref().map(|pd| HarPostData {
                    mime_type: "application/x-www-form-urlencoded".to_string(),
                    params: url::form_urlencoded::parse(pd.as_bytes())
                        .map(|(k, v)| HarPostParam {
                            name: k.into_owned(),
                            value: v.into_owned(),
                            file_name: None,
                            content_type: None,
                        })
                        .collect(),
                    text: Some(pd.clone()),
                }),
            },
            response: HarResponse {
                status: report.status,
                status_text: report.status_text.clone(),
                http_version: report.protocol.clone(),
                headers: response_headers,
                cookies: vec![],
                content: HarContent {
                    size: report.data_length,
                    mime_type: report.mime_type.clone(),
                    text: None, // Body not captured in report
                    encoding: None,
                },
                headers_size: -1,
                body_size: report.encoded_data_length,
                redirect_url: "".to_string(),
            },
            timings: HarTimings {
                blocked: None,
                dns: None,
                connect: None,
                send: 0.0,
                wait: report.request_time * 1000.0,
                receive: 0.0,
                ssl: None,
            },
        }
    }
}

/// KYVELIX-W589A: JS CacheStorage (`caches.*` / `Cache.*`) host bridge into
/// stor's CacheStorage. `origin` is the URL origin serialization (matching
/// CDP's CacheStorage handlers). Request/response bodies cross as hex.
fn cache_hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0xf) as usize] as char);
    }
    out
}

fn cache_hex_decode(s: &str) -> Vec<u8> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len() / 2);
    let mut i = 0;
    while i + 1 < b.len() {
        let hi = (b[i] as char).to_digit(16);
        let lo = (b[i + 1] as char).to_digit(16);
        match (hi, lo) {
            (Some(h), Some(l)) => out.push(((h << 4) | l) as u8),
            _ => break,
        }
        i += 2;
    }
    out
}

fn cache_build_request(v: &Value) -> Option<Request<Bytes>> {
    let url = v.get("url")?.as_str()?;
    let method = v
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or("GET")
        .to_ascii_uppercase();
    let body = cache_hex_decode(v.get("body").and_then(Value::as_str).unwrap_or(""));
    Request::builder()
        .method(method.as_str())
        .uri(url)
        .body(Bytes::from(body))
        .ok()
}

fn cache_resp_json(r: &http::Response<Bytes>) -> Value {
    let headers: Vec<Value> = r
        .headers()
        .iter()
        .map(|(k, v)| json!([k.as_str(), String::from_utf8_lossy(v.as_bytes())]))
        .collect();
    json!({
        "status": r.status().as_u16(),
        "statusText": r.status().canonical_reason().unwrap_or(""),
        "headers": headers,
        "body_hex": cache_hex_encode(r.body()),
    })
}

/// Handle one `__kyvelix_caches_op` call. Returns `{ok:false}` when the
/// payload is invalid; never panics.
pub fn cache_op_reply(
    store: &CacheStorage,
    origin: &str,
    op: &str,
    name: &str,
    payload: &str,
) -> Value {
    let handle = store.get_handle(origin);
    match op {
        "has" => json!({ "ok": true, "has": handle.list_caches().iter().any(|c| c == name) }),
        "list" => json!({ "ok": true, "names": handle.list_caches() }),
        "delete_cache" => json!({ "ok": true, "deleted": handle.delete_cache(name) }),
        "keys" => {
            let entries: Vec<Value> = handle
                .keys(name)
                .into_iter()
                .map(|k| json!({ "url": k.url(), "method": k.method() }))
                .collect();
            json!({ "ok": true, "entries": entries })
        }
        "put" => {
            let parsed: Value = serde_json::from_str(payload).unwrap_or(Value::Null);
            let Some(req) = parsed.get("req").and_then(cache_build_request) else {
                return json!({ "ok": false });
            };
            let resp_v = parsed.get("resp").cloned().unwrap_or(Value::Null);
            let status = resp_v.get("status").and_then(Value::as_u64).unwrap_or(200) as u16;
            let mut rb = http::Response::builder().status(status);
            if let Some(hdrs) = resp_v.get("headers").and_then(Value::as_array) {
                for pair in hdrs {
                    let Some(arr) = pair.as_array() else { continue };
                    let (Some(k), Some(v)) = (
                        arr.first().and_then(Value::as_str),
                        arr.get(1).and_then(Value::as_str),
                    ) else {
                        continue;
                    };
                    if let (Ok(hn), Ok(hv)) = (
                        k.parse::<http::header::HeaderName>(),
                        v.parse::<http::header::HeaderValue>(),
                    ) {
                        rb = rb.header(hn, hv);
                    }
                }
            }
            let body = cache_hex_decode(resp_v.get("body_hex").and_then(Value::as_str).unwrap_or(""));
            let Ok(resp) = rb.body(Bytes::from(body)) else {
                return json!({ "ok": false });
            };
            match handle.put(name, &req, &resp) {
                Ok(()) => json!({ "ok": true }),
                Err(e) => json!({ "ok": false, "err": e.to_string() }),
            }
        }
        "match" => {
            let parsed: Value = serde_json::from_str(payload).unwrap_or(Value::Null);
            let Some(req) = parsed.get("req").and_then(cache_build_request) else {
                return json!({ "ok": false });
            };
            match handle.match_request(name, &req) {
                Some(r) => json!({ "ok": true, "hit": true, "resp": cache_resp_json(&r) }),
                None => json!({ "ok": true, "hit": false }),
            }
        }
        "delete" => {
            let parsed: Value = serde_json::from_str(payload).unwrap_or(Value::Null);
            let Some(req) = parsed.get("req").and_then(cache_build_request) else {
                return json!({ "ok": false });
            };
            json!({ "ok": true, "deleted": handle.delete(name, &req) })
        }
        "match_any" => {
            let parsed: Value = serde_json::from_str(payload).unwrap_or(Value::Null);
            let Some(req) = parsed.get("req").and_then(cache_build_request) else {
                return json!({ "ok": false });
            };
            for cname in handle.list_caches() {
                if let Some(r) = handle.match_request(&cname, &req) {
                    return json!({ "ok": true, "hit": true, "resp": cache_resp_json(&r) });
                }
            }
            json!({ "ok": true, "hit": false })
        }
        _ => json!({ "ok": false }),
    }
}

#[cfg(test)]
mod tests {
    use super::har::{build_har, HarEntry, HarRequest, HarResponse, HarContent, HarTimings, HarHeader, now_iso8601};
    use super::cache_op_reply;
    use serde_json::json;
    use stor::CacheStorage;

    #[test]
    fn w589a_cache_op_reply_round_trip() {
        let dir = std::env::temp_dir().join(format!("w589a-cache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = CacheStorage::new(&dir).unwrap();
        let origin = "https://example.com";
        let list = cache_op_reply(&store, origin, "list", "", "");
        assert_eq!(list["names"].as_array().unwrap().len(), 0);
        let put = json!({
            "req": {"url": "https://example.com/a", "method": "GET", "body": ""},
            "resp": {"status": 200, "statusText": "OK", "headers": [["content-type", "text/plain"]], "body_hex": "6869"}
        });
        let r = cache_op_reply(&store, origin, "put", "v1", &put.to_string());
        assert_eq!(r["ok"], json!(true), "{r}");
        let r = cache_op_reply(&store, origin, "has", "v1", "");
        assert_eq!(r["has"], json!(true), "{r}");
        let keys = cache_op_reply(&store, origin, "keys", "v1", "");
        assert_eq!(keys["entries"][0]["url"], "https://example.com/a");
        let m = cache_op_reply(
            &store,
            origin,
            "match",
            "v1",
            &json!({"req": {"url": "https://example.com/a", "method": "GET", "body": ""}}).to_string(),
        );
        assert_eq!(m["hit"], json!(true), "{m}");
        assert_eq!(m["resp"]["body_hex"], "6869", "{m}");
        let any = cache_op_reply(
            &store,
            origin,
            "match_any",
            "",
            &json!({"req": {"url": "https://example.com/a", "method": "GET", "body": ""}}).to_string(),
        );
        assert_eq!(any["hit"], json!(true), "{any}");
        let d = cache_op_reply(
            &store,
            origin,
            "delete",
            "v1",
            &json!({"req": {"url": "https://example.com/a", "method": "GET", "body": ""}}).to_string(),
        );
        assert_eq!(d["deleted"], json!(true), "{d}");
        // Put a fresh entry, then delete the whole cache.
        let r = cache_op_reply(&store, origin, "put", "v1", &put.to_string());
        assert_eq!(r["ok"], json!(true), "{r}");
        let dc = cache_op_reply(&store, origin, "delete_cache", "v1", "");
        assert_eq!(dc["deleted"], json!(true), "{dc}");
        let has = cache_op_reply(&store, origin, "has", "v1", "");
        assert_eq!(has["has"], json!(false), "{has}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn har_build_basic() {
        let entry = HarEntry {
            started_date_time: now_iso8601(),
            time: 100.0,
            request: HarRequest {
                method: "GET".to_string(),
                url: "https://example.com/".to_string(),
                http_version: "HTTP/1.1".to_string(),
                headers: vec![HarHeader { name: "User-Agent".to_string(), value: "test".to_string() }],
                query_string: vec![],
                cookies: vec![],
                headers_size: 100,
                body_size: 0,
                post_data: None,
            },
            response: HarResponse {
                status: 200,
                status_text: "OK".to_string(),
                http_version: "HTTP/1.1".to_string(),
                headers: vec![HarHeader { name: "Content-Type".to_string(), value: "text/html".to_string() }],
                cookies: vec![],
                content: HarContent {
                    size: 100,
                    mime_type: "text/html".to_string(),
                    text: Some("<html></html>".to_string()),
                    encoding: None,
                },
                headers_size: 100,
                body_size: 100,
                redirect_url: "".to_string(),
            },
            timings: HarTimings {
                blocked: Some(0.0),
                dns: Some(10.0),
                connect: Some(20.0),
                send: 5.0,
                wait: 50.0,
                receive: 15.0,
                ssl: Some(5.0),
            },
        };

        let har = build_har(&[entry]);
        assert_eq!(har["log"]["version"], "1.2");
        assert_eq!(har["log"]["entries"].as_array().unwrap().len(), 1);
        assert_eq!(har["log"]["entries"][0]["request"]["method"], "GET");
        assert_eq!(har["log"]["entries"][0]["response"]["status"], 200);
    }
}