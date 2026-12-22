//! ShadowReplay: record/playback of request→response maps keyed by (method,url,body-hash).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use bytes::Bytes;
use http::{Request, Response, StatusCode};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::Result;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReplayEntry {
    pub method: String,
    pub url: String,
    // KYVELIX-W129A: keep every header field line (order + duplicates) instead
    // of a `HashMap<String, String>` that silently dropped all but the last
    // value of a repeated header. `headers_de` still reads the legacy object
    // format so pre-existing replay corpora load.
    #[serde(deserialize_with = "crate::headers_de")]
    pub request_headers: Vec<(String, String)>,
    pub request_body_hash: String,
    pub response_status: u16,
    #[serde(deserialize_with = "crate::headers_de")]
    pub response_headers: Vec<(String, String)>,
    pub response_body: Vec<u8>,
    pub recorded_at: u64,
}

impl ReplayEntry {
    fn key(method: &str, url: &str, body_hash: &str) -> String {
        format!("{} {} {}", method, url, body_hash)
    }

    fn from_request_response(req: &Request<Bytes>, resp: &Response<Bytes>) -> Self {
        let mut hasher = Sha256::new();
        hasher.update(req.body());
        let body_hash = format!("{:x}", hasher.finalize());

        let request_headers = req
            .headers()
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_str().unwrap_or("").to_string()))
            .collect();

        let response_headers = resp
            .headers()
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_str().unwrap_or("").to_string()))
            .collect();

        Self {
            method: req.method().to_string(),
            url: req.uri().to_string(),
            request_headers,
            request_body_hash: body_hash,
            response_status: resp.status().as_u16(),
            response_headers,
            response_body: resp.body().to_vec(),
            recorded_at: now_epoch(),
        }
    }

    fn to_response(&self) -> Response<Bytes> {
        let mut builder = Response::builder().status(StatusCode::from_u16(self.response_status).unwrap_or(StatusCode::OK));
        // KYVELIX-W129A: merge duplicate field lines per RFC 9110 §5.2
        // (comma-join; Set-Cookie kept separate) instead of dropping all but
        // the last value.
        for (name, value) in crate::merge_header_pairs(&self.response_headers) {
            if let (Ok(hname), Ok(hvalue)) = (name.parse::<http::header::HeaderName>(), value.parse::<http::header::HeaderValue>()) {
                builder = builder.header(hname, hvalue);
            }
        }
        builder.body(Bytes::from(self.response_body.clone())).unwrap()
    }
}

/// Result of a replay lookup.
#[derive(Debug, Clone)]
pub enum ReplayResult {
    Hit(Response<Bytes>),
    Miss,
}

impl PartialEq for ReplayResult {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (ReplayResult::Miss, ReplayResult::Miss) => true,
            (ReplayResult::Hit(a), ReplayResult::Hit(b)) => {
                a.status() == b.status()
                    && a.headers().len() == b.headers().len()
                    && a.body() == b.body()
            }
            _ => false,
        }
    }
}

impl Eq for ReplayResult {}

/// Shadow replay store with CAS (content-addressable storage).
pub struct ShadowReplay {
    root_dir: PathBuf,
    entries: Mutex<HashMap<String, ReplayEntry>>, // key -> entry
    recording: Mutex<bool>,
}

/// W559A: bounds for the shadow-replay corpus.
const MAX_REPLAY_ENTRIES: usize = 4096;

impl ShadowReplay {
    fn evict_if_full(&self, entries: &mut HashMap<String, ReplayEntry>, incoming_extra: usize) {
        while entries.len() + incoming_extra > MAX_REPLAY_ENTRIES {
            let Some(oldest) = entries
                .iter()
                .min_by_key(|(_, e)| e.recorded_at)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            entries.remove(&oldest);
            let _ = std::fs::remove_file(self.root_dir.join(Self::file_name_for_key(&oldest)));
        }
    }

    pub fn new(root_dir: impl AsRef<Path>) -> Result<Self> {
        let root_dir = root_dir.as_ref().to_path_buf();
        std::fs::create_dir_all(&root_dir)?;

        // key -> (entry, canonical file name?, file name). The key is derived
        // from the entry's OWN fields (content-addressed), so files written
        // by an older naming scheme still load.
        let mut loaded: HashMap<String, (ReplayEntry, bool, String)> = HashMap::new();

        // Load existing entries
        for entry in std::fs::read_dir(&root_dir)? {
            let entry = entry?;
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) == Some("json") {
                if let Ok(data) = std::fs::read_to_string(&path) {
                    if let Ok(replay_entry) = serde_json::from_str::<ReplayEntry>(&data) {
                        let key = ReplayEntry::key(
                            &replay_entry.method,
                            &replay_entry.url,
                            &replay_entry.request_body_hash,
                        );
                        let file_name = path
                            .file_name()
                            .map(|n| n.to_string_lossy().to_string())
                            .unwrap_or_default();
                        let canonical = file_name == Self::file_name_for_key(&key);
                        // KYVELIX-W171A: two files can derive the same key (a
                        // legacy naming collision, or a stale file left behind
                        // when a re-record moved to a new name). Resolve the
                        // conflict deterministically — the canonical current
                        // name first, then the lexicographically smallest —
                        // never `read_dir` order, so a reload always yields
                        // the same corpus.
                        let better = match loaded.get(&key) {
                            None => true,
                            Some((_, was_canonical, prev_name)) => match (canonical, *was_canonical)
                            {
                                (true, false) => true,
                                (false, true) => false,
                                _ => file_name < *prev_name,
                            },
                        };
                        if better {
                            loaded.insert(key, (replay_entry, canonical, file_name));
                        }
                    }
                }
            }
        }

        let entries = loaded.into_iter().map(|(key, (entry, _, _))| (key, entry)).collect();

        Ok(Self {
            root_dir,
            entries: Mutex::new(entries),
            recording: Mutex::new(false),
        })
    }

    /// Start recording mode.
    pub fn start_recording(&self) {
        *self.recording.lock().unwrap() = true;
    }

    /// Stop recording mode.
    pub fn stop_recording(&self) {
        *self.recording.lock().unwrap() = false;
    }

    /// Check if currently recording.
    pub fn is_recording(&self) -> bool {
        *self.recording.lock().unwrap()
    }

    /// On-disk file name for a replay key: `/` and `:` are not portable in file
    /// names, and the key embeds both (method + URL + body hash).
    ///
    /// KYVELIX-W171A: the old scheme (`replace('/')` then `replace(':')`) was
    /// NOT injective — `https://x.test/a_b` and `https://x.test/a/b` both
    /// sanitized to the same name, so recording both kept only one corpus
    /// entry after a reload. The escape below is injective: original `_` is
    /// doubled first, so every remaining single `_` introduces an escape
    /// (`_s` = `/`, `_c` = `:`) and decoding is unambiguous.
    fn file_name_for_key(key: &str) -> String {
        let escaped = key.replace('_', "__").replace('/', "_s").replace(':', "_c");
        format!("{}.json", escaped)
    }

    /// Sorted keys of a locked entry map — the one deterministic order used by
    /// both [`Self::keys`] and [`Self::export`] (a `HashMap`'s iteration
    /// order is randomized per process).
    fn sorted_keys(entries: &HashMap<String, ReplayEntry>) -> Vec<String> {
        let mut keys: Vec<String> = entries.keys().cloned().collect();
        keys.sort();
        keys
    }

    /// Record a request/response pair.
    pub fn record(&self, req: &Request<Bytes>, resp: &Response<Bytes>) -> Result<()> {
        if !self.is_recording() {
            return Ok(());
        }

        let entry = ReplayEntry::from_request_response(req, resp);
        let key = ReplayEntry::key(&entry.method, &entry.url, &entry.request_body_hash);

        // Save to disk (atomic, unique temp name)
        let file_path = self.root_dir.join(Self::file_name_for_key(&key));
        let json = serde_json::to_string(&entry)?;
        crate::atomic_write(&file_path, json.as_bytes())?;

        // Update in-memory index (bounded)
        let mut entries = self.entries.lock().unwrap();
        self.evict_if_full(&mut *entries, 1);
        entries.insert(key, entry);
        Ok(())
    }

    /// Lookup a response for a request (playback mode).
    pub fn replay(&self, req: &Request<Bytes>) -> ReplayResult {
        let mut hasher = Sha256::new();
        hasher.update(req.body());
        let body_hash = format!("{:x}", hasher.finalize());

        let key = ReplayEntry::key(req.method().as_str(), &req.uri().to_string(), &body_hash);
        let entries = self.entries.lock().unwrap();

        entries.get(&key)
            .map(|e| ReplayResult::Hit(e.to_response()))
            .unwrap_or(ReplayResult::Miss)
    }

    /// Check if a request would hit in replay (without returning response).
    pub fn would_hit(&self, req: &Request<Bytes>) -> bool {
        let mut hasher = Sha256::new();
        hasher.update(req.body());
        let body_hash = format!("{:x}", hasher.finalize());

        let key = ReplayEntry::key(req.method().as_str(), &req.uri().to_string(), &body_hash);
        self.entries.lock().unwrap().contains_key(&key)
    }

    /// Get all recorded keys (for debugging/inspection).
    ///
    /// KYVELIX-W171A: sorted, so the list is a deterministic function of the
    /// corpus rather than of `HashMap` iteration order.
    pub fn keys(&self) -> Vec<String> {
        Self::sorted_keys(&self.entries.lock().unwrap())
    }

    /// Get entry count.
    pub fn len(&self) -> usize {
        self.entries.lock().unwrap().len()
    }

    /// Clear all entries.
    pub fn clear(&self) -> Result<()> {
        self.entries.lock().unwrap().clear();
        for entry in std::fs::read_dir(&self.root_dir)? {
            let entry = entry?;
            let path = entry.path();
            // Drop both `*.json` entries and the `*.json.tmp` leftovers from
            // an interrupted atomic write (the old extension check left the
            // tmp files behind forever).
            let is_entry = match path.extension().and_then(|s| s.to_str()) {
                Some("json") => true,
                Some("tmp") => true,
                _ => false,
            };
            if is_entry {
                std::fs::remove_file(path)?;
            }
        }
        Ok(())
    }

    /// Export all entries as JSON array.
    ///
    /// KYVELIX-W171A: entries are emitted in key order, so exporting the same
    /// corpus twice — or from two stores that recorded it in different
    /// insertion orders — produces the same bytes. The previous
    /// `HashMap::values` order was randomized per process.
    pub fn export(&self, path: impl AsRef<Path>) -> Result<()> {
        let entries = self.entries.lock().unwrap();
        let all: Vec<ReplayEntry> = Self::sorted_keys(&entries)
            .into_iter()
            .map(|key| entries[&key].clone())
            .collect();
        let json = serde_json::to_string_pretty(&all)?;
        std::fs::write(path, json)?;
        Ok(())
    }

    /// Import entries from JSON array.
    ///
    /// Imported entries are written to disk in the same layout `record`
    /// uses, so they survive a reload — an in-memory-only import silently
    /// lost the whole corpus on restart.
    pub fn import(&self, path: impl AsRef<Path>) -> Result<()> {
        let data = std::fs::read_to_string(path)?;
        let all: Vec<ReplayEntry> = serde_json::from_str(&data)?;
        let mut entries = self.entries.lock().unwrap();
        for entry in all {
            let key = ReplayEntry::key(&entry.method, &entry.url, &entry.request_body_hash);
            let file_path = self.root_dir.join(Self::file_name_for_key(&key));
            let json = serde_json::to_string(&entry)?;
            crate::atomic_write(&file_path, json.as_bytes())?;
            self.evict_if_full(&mut *entries, 1);
            entries.insert(key, entry);
        }
        Ok(())
    }
}

fn now_epoch() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use http::{Request, Response, StatusCode};
    use std::path::Path;

    // KYVELIX-W129A: a replayed response must carry every duplicate header
    // value, merged per RFC 9110 §5.2 except Set-Cookie (separate values).
    #[test]
    fn shadow_replay_duplicate_headers_survive() {
        let dir = tempfile::tempdir().unwrap();
        let replay = ShadowReplay::new(dir.path()).unwrap();

        let req = Request::builder()
            .method("GET")
            .uri("https://example.com/api/data")
            .body(Bytes::new())
            .unwrap();

        let resp = Response::builder()
            .status(StatusCode::OK)
            .header("link", "</a>; rel=preload")
            .header("link", "</b>; rel=preload")
            .header("set-cookie", "a=1; Path=/")
            .header("set-cookie", "b=2; Path=/")
            .body(Bytes::from("body"))
            .unwrap();

        replay.start_recording();
        replay.record(&req, &resp).unwrap();
        replay.stop_recording();

        let hit = match replay.replay(&req) {
            ReplayResult::Hit(r) => r,
            ReplayResult::Miss => panic!("expected a replay hit"),
        };
        assert_eq!(hit.headers().get_all("link").iter().count(), 1, "link must be merged");
        assert_eq!(hit.headers().get("link").unwrap(), "</a>; rel=preload, </b>; rel=preload");
        assert_eq!(hit.headers().get_all("set-cookie").iter().count(), 2, "set-cookie must not be merged");

        // The raw duplicates also survive an export/import round-trip.
        let export_path = dir.path().join("export.json");
        replay.export(&export_path).unwrap();
        let dir2 = tempfile::tempdir().unwrap();
        let replay2 = ShadowReplay::new(dir2.path()).unwrap();
        replay2.import(&export_path).unwrap();
        let hit2 = match replay2.replay(&req) {
            ReplayResult::Hit(r) => r,
            ReplayResult::Miss => panic!("expected a replay hit after import"),
        };
        assert_eq!(hit2.headers().get_all("set-cookie").iter().count(), 2);
        assert_eq!(hit2.headers().get_all("link").iter().count(), 1);
    }

    #[test]
    fn shadow_replay_record_replay() {
        let dir = tempfile::tempdir().unwrap();
        let replay = ShadowReplay::new(dir.path()).unwrap();

        let req = Request::builder()
            .method("GET")
            .uri("https://example.com/api/data")
            .body(Bytes::new())
            .unwrap();

        let resp = Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "application/json")
            .body(Bytes::from(r#"{"data": "test"}"#))
            .unwrap();

        replay.start_recording();
        replay.record(&req, &resp).unwrap();
        replay.stop_recording();

        // Replay
        let result = replay.replay(&req);
        assert!(matches!(result, ReplayResult::Hit(_)));
        let hit_resp = match result {
            ReplayResult::Hit(r) => r,
            _ => unreachable!(),
        };
        assert_eq!(hit_resp.status(), StatusCode::OK);
        assert_eq!(std::str::from_utf8(hit_resp.body()).unwrap(), r#"{"data": "test"}"#);
    }

    #[test]
    fn shadow_replay_miss() {
        let dir = tempfile::tempdir().unwrap();
        let replay = ShadowReplay::new(dir.path()).unwrap();

        let req = Request::builder()
            .method("GET")
            .uri("https://example.com/api/data")
            .body(Bytes::new())
            .unwrap();

        let result = replay.replay(&req);
        assert_eq!(result, ReplayResult::Miss);
    }

    #[test]
    fn shadow_replay_body_hash_differentiation() {
        let dir = tempfile::tempdir().unwrap();
        let replay = ShadowReplay::new(dir.path()).unwrap();

        let req1 = Request::builder()
            .method("POST")
            .uri("https://example.com/api")
            .body(Bytes::from("data1"))
            .unwrap();

        let req2 = Request::builder()
            .method("POST")
            .uri("https://example.com/api")
            .body(Bytes::from("data2"))
            .unwrap();

        let resp = Response::builder()
            .status(StatusCode::OK)
            .body(Bytes::from("response"))
            .unwrap();

        replay.start_recording();
        replay.record(&req1, &resp).unwrap();
        replay.stop_recording();

        // req1 should hit
        assert!(matches!(replay.replay(&req1), ReplayResult::Hit(_)));
        // req2 should miss (different body hash)
        assert_eq!(replay.replay(&req2), ReplayResult::Miss);
    }

    #[test]
    fn shadow_replay_persistence() {
        let dir = tempfile::tempdir().unwrap();
        let origin_dir = dir.path().join("replay");
        std::fs::create_dir_all(&origin_dir).unwrap();

        let req = Request::builder()
            .method("GET")
            .uri("https://example.com/test")
            .body(Bytes::new())
            .unwrap();

        let resp = Response::builder()
            .status(StatusCode::OK)
            .body(Bytes::from("persisted"))
            .unwrap();

        {
            let replay = ShadowReplay::new(&origin_dir).unwrap();
            replay.start_recording();
            replay.record(&req, &resp).unwrap();
            replay.stop_recording();
        }

        // Reload
        let replay2 = ShadowReplay::new(&origin_dir).unwrap();
        let result = replay2.replay(&req);
        assert!(matches!(result, ReplayResult::Hit(_)));
        let hit_resp = match result {
            ReplayResult::Hit(r) => r,
            _ => unreachable!(),
        };
        assert_eq!(std::str::from_utf8(hit_resp.body()).unwrap(), "persisted");
    }

    #[test]
    fn shadow_replay_export_import() {
        let dir = tempfile::tempdir().unwrap();
        let replay = ShadowReplay::new(dir.path()).unwrap();

        let req = Request::builder()
            .method("GET")
            .uri("https://example.com/test")
            .body(Bytes::new())
            .unwrap();

        let resp = Response::builder()
            .status(StatusCode::OK)
            .body(Bytes::from("export_test"))
            .unwrap();

        replay.start_recording();
        replay.record(&req, &resp).unwrap();
        replay.stop_recording();

        let export_path = dir.path().join("export.json");
        replay.export(&export_path).unwrap();

        let replay2 = ShadowReplay::new(dir.path().join("replay2")).unwrap();
        replay2.import(&export_path).unwrap();

        let result = replay2.replay(&req);
        assert!(matches!(result, ReplayResult::Hit(_)));
    }

    // KYVELIX-W106A: `import` only updated the in-memory index, so an
    // imported corpus vanished on the next `ShadowReplay::new`.
    #[test]
    fn shadow_replay_import_persists_to_disk() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        std::fs::create_dir_all(&src).unwrap();

        let req = Request::builder()
            .method("GET")
            .uri("https://example.com/imported")
            .body(Bytes::new())
            .unwrap();
        let resp = Response::builder()
            .status(StatusCode::OK)
            .body(Bytes::from("imported_body"))
            .unwrap();

        {
            let replay = ShadowReplay::new(&src).unwrap();
            replay.start_recording();
            replay.record(&req, &resp).unwrap();
            replay.stop_recording();
        }
        let export_path = dir.path().join("export.json");
        ShadowReplay::new(&src).unwrap().export(&export_path).unwrap();

        let dst = dir.path().join("dst");
        {
            let replay = ShadowReplay::new(&dst).unwrap();
            replay.import(&export_path).unwrap();
        }

        // Reload from disk: the imported entry must survive.
        let replay2 = ShadowReplay::new(&dst).unwrap();
        assert!(matches!(replay2.replay(&req), ReplayResult::Hit(_)));
    }

    // KYVELIX-W106A: `clear` only removed `*.json`, leaving `*.json.tmp`
    // files from interrupted atomic writes behind forever.
    #[test]
    fn shadow_replay_clear_removes_tmp_leftovers() {
        let dir = tempfile::tempdir().unwrap();
        let replay = ShadowReplay::new(dir.path()).unwrap();

        let req = Request::builder()
            .method("GET")
            .uri("https://example.com/clearme")
            .body(Bytes::new())
            .unwrap();
        let resp = Response::builder()
            .status(StatusCode::OK)
            .body(Bytes::from("x"))
            .unwrap();

        replay.start_recording();
        replay.record(&req, &resp).unwrap();
        replay.stop_recording();
        // Simulate an interrupted atomic write.
        std::fs::write(dir.path().join("stale.json.tmp"), b"{}").unwrap();

        replay.clear().unwrap();
        assert_eq!(replay.len(), 0);
        let leftovers: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        assert!(leftovers.is_empty(), "clear left files behind: {leftovers:?}");
    }

    // ---- KYVELIX-W171A: replay ordering + determinism ----

    /// A small recorded corpus: `(request, response)` pairs with distinct
    /// keys (different method / url / body), distinct statuses and bodies,
    /// and one entry carrying duplicate response headers.
    fn sample_corpus() -> Vec<(Request<Bytes>, Response<Bytes>)> {
        vec![
            (
                Request::builder()
                    .method("GET")
                    .uri("https://example.com/1")
                    .body(Bytes::new())
                    .unwrap(),
                Response::builder()
                    .status(200)
                    .header("content-type", "text/plain")
                    .body(Bytes::from_static(b"one"))
                    .unwrap(),
            ),
            (
                Request::builder()
                    .method("POST")
                    .uri("https://example.com/2")
                    .body(Bytes::from_static(b"req-body"))
                    .unwrap(),
                Response::builder()
                    .status(201)
                    .header("link", "</a>; rel=preload")
                    .header("link", "</b>; rel=preload")
                    .header("set-cookie", "a=1; Path=/")
                    .body(Bytes::from_static(b"two"))
                    .unwrap(),
            ),
            (
                Request::builder()
                    .method("GET")
                    .uri("https://example.com/3")
                    .body(Bytes::new())
                    .unwrap(),
                Response::builder()
                    .status(404)
                    .body(Bytes::from_static(b"three"))
                    .unwrap(),
            ),
        ]
    }

    /// Unwrap a replay hit.
    fn hit(result: ReplayResult) -> Response<Bytes> {
        match result {
            ReplayResult::Hit(resp) => resp,
            ReplayResult::Miss => panic!("expected a replay hit"),
        }
    }

    /// The parts of a response replay must reproduce verbatim.
    fn status_body(resp: &Response<Bytes>) -> (u16, Vec<u8>) {
        (resp.status().as_u16(), resp.body().to_vec())
    }

    /// Order-independent signature of a replayed response: status, the
    /// (sorted) header field lines, and the body. Sorting the field lines
    /// keeps the comparison stable across `HeaderMap` iteration orders.
    fn response_signature(resp: &Response<Bytes>) -> (u16, Vec<(String, String)>, Vec<u8>) {
        let mut headers: Vec<(String, String)> = resp
            .headers()
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_str().unwrap_or("").to_string()))
            .collect();
        headers.sort();
        (resp.status().as_u16(), headers, resp.body().to_vec())
    }

    /// Replay every request of `corpus` and return the full signatures.
    fn replay_all(
        replay: &ShadowReplay,
        corpus: &[(Request<Bytes>, Response<Bytes>)],
    ) -> Vec<(u16, Vec<(String, String)>, Vec<u8>)> {
        corpus
            .iter()
            .map(|(req, _)| response_signature(&hit(replay.replay(req))))
            .collect()
    }

    #[test]
    fn shadow_replay_recorded_order_replays_in_sequence() {
        let dir = tempfile::tempdir().unwrap();
        let replay = ShadowReplay::new(dir.path()).unwrap();
        let corpus = sample_corpus();
        let expected: Vec<(u16, Vec<u8>)> =
            corpus.iter().map(|(_, resp)| status_body(resp)).collect();

        replay.start_recording();
        for (req, resp) in &corpus {
            replay.record(req, resp).unwrap();
        }
        replay.stop_recording();

        // Replayed in the RECORDED order: the response sequence matches the
        // recorded sequence exactly (no cross-wiring between entries).
        let in_order: Vec<(u16, Vec<u8>)> =
            corpus.iter().map(|(req, _)| status_body(&hit(replay.replay(req)))).collect();
        assert_eq!(in_order, expected);

        // Replayed in REVERSE order: each request still resolves to its own
        // response — the keying is per-request, so replay order cannot
        // reorder or swap responses.
        let mut expected_rev = expected.clone();
        expected_rev.reverse();
        let reversed: Vec<(u16, Vec<u8>)> =
            corpus.iter().rev().map(|(req, _)| status_body(&hit(replay.replay(req)))).collect();
        assert_eq!(reversed, expected_rev);
    }

    #[test]
    fn shadow_replay_same_corpus_same_replay_after_reload() {
        let dir = tempfile::tempdir().unwrap();
        let corpus = sample_corpus();

        let snapshot = {
            let replay = ShadowReplay::new(dir.path()).unwrap();
            replay.start_recording();
            for (req, resp) in &corpus {
                replay.record(req, resp).unwrap();
            }
            replay.stop_recording();
            replay_all(&replay, &corpus)
        };

        // Reload #1 from disk: same corpus → same replay (full signatures,
        // merged duplicate headers included).
        let reloaded = ShadowReplay::new(dir.path()).unwrap();
        assert_eq!(reloaded.len(), corpus.len());
        assert_eq!(replay_all(&reloaded, &corpus), snapshot);

        // Reload #2: the reload itself is deterministic.
        let reloaded_again = ShadowReplay::new(dir.path()).unwrap();
        assert_eq!(replay_all(&reloaded_again, &corpus), snapshot);

        // Export → import into a fresh root → reload: the load/save roundtrip
        // preserves every replay byte-for-byte (W106A made `import` persist).
        let export_path = dir.path().join("export.json");
        reloaded.export(&export_path).unwrap();
        let dir2 = tempfile::tempdir().unwrap();
        {
            let imported = ShadowReplay::new(dir2.path()).unwrap();
            imported.import(&export_path).unwrap();
        }
        let after_roundtrip = ShadowReplay::new(dir2.path()).unwrap();
        assert_eq!(after_roundtrip.len(), corpus.len());
        assert_eq!(replay_all(&after_roundtrip, &corpus), snapshot);
    }

    #[test]
    fn shadow_replay_replay_twice_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let replay = ShadowReplay::new(dir.path()).unwrap();
        let corpus = sample_corpus();
        let (req, resp) = &corpus[1];

        replay.start_recording();
        replay.record(req, resp).unwrap();
        replay.stop_recording();

        // Replaying the same request any number of times returns the same
        // response — replay is a pure lookup, never a consuming one.
        let first = replay.replay(req);
        let second = replay.replay(req);
        let third = replay.replay(req);
        assert!(matches!(first, ReplayResult::Hit(_)));
        assert_eq!(first, second);
        assert_eq!(second, third);
        assert_eq!(response_signature(&hit(second)), response_signature(&hit(third)));

        // Recording the SAME pair again is idempotent: one entry, same replay.
        replay.start_recording();
        replay.record(req, resp).unwrap();
        replay.stop_recording();
        assert_eq!(replay.len(), 1);
        assert_eq!(replay.replay(req), first);

        // Re-recording the same key with a different response is a
        // deterministic last-write-wins — before AND after a reload.
        let resp_v2 = Response::builder()
            .status(500)
            .body(Bytes::from_static(b"two-v2"))
            .unwrap();
        replay.start_recording();
        replay.record(req, &resp_v2).unwrap();
        replay.stop_recording();
        assert_eq!(replay.len(), 1);
        assert_eq!(status_body(&hit(replay.replay(req))), (500, b"two-v2".to_vec()));

        let reloaded = ShadowReplay::new(dir.path()).unwrap();
        assert_eq!(reloaded.len(), 1);
        assert_eq!(status_body(&hit(reloaded.replay(req))), (500, b"two-v2".to_vec()));
    }

    #[test]
    fn shadow_replay_export_and_keys_are_deterministic() {
        let corpus = sample_corpus();

        // Two stores record the SAME corpus in DIFFERENT insertion orders.
        let dir_a = tempfile::tempdir().unwrap();
        let store_a = ShadowReplay::new(dir_a.path()).unwrap();
        store_a.start_recording();
        for (req, resp) in &corpus {
            store_a.record(req, resp).unwrap();
        }
        store_a.stop_recording();

        let dir_b = tempfile::tempdir().unwrap();
        let store_b = ShadowReplay::new(dir_b.path()).unwrap();
        store_b.start_recording();
        for (req, resp) in corpus.iter().rev() {
            store_b.record(req, resp).unwrap();
        }
        store_b.stop_recording();

        // `keys()` is sorted and identical for both stores.
        let keys_a = store_a.keys();
        let mut sorted = keys_a.clone();
        sorted.sort();
        assert_eq!(keys_a, sorted, "keys() must be sorted");
        assert_eq!(store_b.keys(), keys_a, "insertion order must not change keys()");

        // Export order is key order, so both exports list the same entries in
        // the same sequence (recorded_at differs per store, so the claim is
        // about entry order, not raw bytes).
        let export_a = dir_a.path().join("export-a.json");
        let export_b = dir_b.path().join("export-b.json");
        store_a.export(&export_a).unwrap();
        store_b.export(&export_b).unwrap();
        let keys_of = |path: &Path| -> Vec<String> {
            let text = std::fs::read_to_string(path).unwrap();
            let entries: Vec<ReplayEntry> = serde_json::from_str(&text).unwrap();
            entries
                .iter()
                .map(|e| ReplayEntry::key(&e.method, &e.url, &e.request_body_hash))
                .collect()
        };
        assert_eq!(keys_of(&export_a), keys_a);
        assert_eq!(keys_of(&export_b), keys_a);

        // Exporting the SAME store twice is byte-identical.
        let export_a2 = dir_a.path().join("export-a2.json");
        store_a.export(&export_a2).unwrap();
        assert_eq!(
            std::fs::read_to_string(&export_a).unwrap(),
            std::fs::read_to_string(&export_a2).unwrap(),
            "export must be byte-deterministic"
        );

        // And the key list survives a reload unchanged.
        let reloaded = ShadowReplay::new(dir_a.path()).unwrap();
        assert_eq!(reloaded.keys(), keys_a);
    }

    #[test]
    fn shadow_replay_key_collision_roundtrips() {
        let dir = tempfile::tempdir().unwrap();
        let replay = ShadowReplay::new(dir.path()).unwrap();

        // Two DISTINCT keys whose old sanitized file names collided
        // (`/a_b` and `/a/b` both became `_a_b`).
        let req_under = Request::builder()
            .method("GET")
            .uri("https://x.test/a_b")
            .body(Bytes::new())
            .unwrap();
        let req_slash = Request::builder()
            .method("GET")
            .uri("https://x.test/a/b")
            .body(Bytes::new())
            .unwrap();
        let resp_under = Response::builder()
            .status(200)
            .body(Bytes::from_static(b"underscore"))
            .unwrap();
        let resp_slash = Response::builder()
            .status(200)
            .body(Bytes::from_static(b"slash"))
            .unwrap();

        replay.start_recording();
        replay.record(&req_under, &resp_under).unwrap();
        replay.record(&req_slash, &resp_slash).unwrap();
        replay.stop_recording();

        assert_eq!(replay.len(), 2);
        assert_eq!(status_body(&hit(replay.replay(&req_under))), (200, b"underscore".to_vec()));
        assert_eq!(status_body(&hit(replay.replay(&req_slash))), (200, b"slash".to_vec()));

        // The whole point: BOTH entries survive the load/save roundtrip. The
        // old file-name scheme aliased the two keys to one file, so a reload
        // silently dropped one corpus entry.
        let reloaded = ShadowReplay::new(dir.path()).unwrap();
        assert_eq!(reloaded.len(), 2);
        assert_eq!(status_body(&hit(reloaded.replay(&req_under))), (200, b"underscore".to_vec()));
        assert_eq!(status_body(&hit(reloaded.replay(&req_slash))), (200, b"slash".to_vec()));
    }
}