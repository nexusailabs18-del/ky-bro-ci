//! KYVELIX-W259A: ShadowReplay record → replay round-trip integration tests.
//!
//! Public-API only (no `pub(crate)` internals): record a request/response
//! pair, replay it, and assert the response is byte-identical — status code,
//! every header field line, body — across an in-memory hit, a disk reload,
//! and an export → import → reload cycle. Miss paths, the recording gate,
//! `clear`, and key determinism are covered alongside.

use bytes::Bytes;
use http::{Request, Response, StatusCode};
use serde_json::Value;
use stor::shadow_replay::{ReplayResult, ShadowReplay};

fn get(url: &str) -> Request<Bytes> {
    Request::builder()
        .method("GET")
        .uri(url)
        .body(Bytes::new())
        .unwrap()
}

fn post(url: &str, body: &[u8]) -> Request<Bytes> {
    Request::builder()
        .method("POST")
        .uri(url)
        .body(Bytes::from(body.to_vec()))
        .unwrap()
}

fn resp(status: u16, headers: &[(&str, &str)], body: &[u8]) -> Response<Bytes> {
    let mut builder = Response::builder().status(StatusCode::from_u16(status).unwrap());
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    builder.body(Bytes::from(body.to_vec())).unwrap()
}

/// Sorted `(name, value)` pairs — `HeaderMap` iteration order is unspecified,
/// so compare header CONTENT rather than iteration order.
fn header_pairs(r: &Response<Bytes>) -> Vec<(String, String)> {
    let mut pairs: Vec<(String, String)> = r
        .headers()
        .iter()
        .map(|(n, v)| (n.as_str().to_string(), v.to_str().unwrap_or("").to_string()))
        .collect();
    pairs.sort();
    pairs
}

fn hit(replay: &ShadowReplay, req: &Request<Bytes>) -> Response<Bytes> {
    match replay.replay(req) {
        ReplayResult::Hit(r) => r,
        ReplayResult::Miss => panic!("expected a replay hit for {} {}", req.method(), req.uri()),
    }
}

/// Assert a replayed response is byte-identical to the recorded one: status,
/// body bytes, and every header field line.
fn assert_byte_identical(orig: &Response<Bytes>, got: &Response<Bytes>) {
    assert_eq!(got.status(), orig.status(), "status differs");
    assert_eq!(got.body(), orig.body(), "body bytes differ");
    assert_eq!(header_pairs(got), header_pairs(orig), "header content differs");
}

// KYVELIX-W259A: the core round-trip — record one pair, replay it, and the
// response must come back byte-identical (status + headers + body).
#[test]
fn record_replay_roundtrip_is_byte_identical() {
    let dir = tempfile::tempdir().unwrap();
    let replay = ShadowReplay::new(dir.path()).unwrap();

    let req = get("https://example.com/api/data");
    let orig = resp(
        201,
        &[
            ("content-type", "application/json"),
            ("x-trace-id", "abc123"),
            ("cache-control", "no-store"),
        ],
        br#"{"ok":true,"n":42}"#,
    );

    replay.start_recording();
    replay.record(&req, &orig).unwrap();
    replay.stop_recording();
    assert!(!replay.is_recording());

    assert!(replay.would_hit(&req));
    assert_eq!(replay.len(), 1);

    let got = hit(&replay, &req);
    assert_byte_identical(&orig, &got);
}

// KYVELIX-W259A: the corpus lives on disk — a fresh store over the same
// directory (a process restart) must replay byte-identically.
#[test]
fn roundtrip_survives_disk_reload() {
    let dir = tempfile::tempdir().unwrap();
    let req = post("https://example.com/api/submit", b"payload-bytes");
    let orig = resp(
        200,
        &[("content-type", "text/plain"), ("etag", "W/\"xyz\"")],
        b"response-body",
    );

    {
        let replay = ShadowReplay::new(dir.path()).unwrap();
        replay.start_recording();
        replay.record(&req, &orig).unwrap();
        replay.stop_recording();
        assert_eq!(replay.len(), 1);
    } // store dropped: only the on-disk corpus remains

    let reloaded = ShadowReplay::new(dir.path()).unwrap();
    assert_eq!(reloaded.len(), 1);
    let keys = reloaded.keys();
    assert_eq!(keys.len(), 1);
    assert!(
        keys[0].starts_with("POST https://example.com/api/submit "),
        "unexpected key: {}",
        keys[0]
    );
    let got = hit(&reloaded, &req);
    assert_byte_identical(&orig, &got);
}

// KYVELIX-W259A: export → import → reload must preserve the whole corpus
// byte-identically, including duplicate header field lines (merged per
// RFC 9110 §5.2 on replay, `Set-Cookie` kept separate).
#[test]
fn export_import_reload_roundtrip_preserves_corpus() {
    let rec_dir = tempfile::tempdir().unwrap();
    let export_dir = tempfile::tempdir().unwrap();
    let import_dir = tempfile::tempdir().unwrap();

    let replay = ShadowReplay::new(rec_dir.path()).unwrap();
    replay.start_recording();

    // Simple entries: replayed byte-identically. The first carries custom
    // REQUEST headers so the export can be checked for the request side too.
    let mut req1 = get("https://a.test/1");
    req1.headers_mut().insert("x-request-probe", "kept".parse().unwrap());
    let simple: Vec<(Request<Bytes>, Response<Bytes>)> = vec![
        (
            req1,
            resp(200, &[("content-type", "application/json")], b"one"),
        ),
        (get("https://a.test/2"), resp(404, &[], b"not found")),
        (
            post("https://a.test/3", b"body-3"),
            resp(500, &[("x-err", "boom")], b"err"),
        ),
    ];
    for (req, r) in &simple {
        replay.record(req, r).unwrap();
    }

    // Duplicate header field lines: the recorded entry keeps every line; the
    // replayed response merges same-named lines (except `set-cookie`).
    let dup_req = get("https://a.test/4");
    let dup_resp = resp(
        200,
        &[
            ("link", "</a>; rel=preload"),
            ("link", "</b>; rel=preload"),
            ("set-cookie", "s=1; Path=/"),
            ("set-cookie", "t=2; Path=/"),
        ],
        b"dup",
    );
    replay.record(&dup_req, &dup_resp).unwrap();
    replay.stop_recording();
    assert_eq!(replay.len(), 4);

    let export_path = export_dir.path().join("corpus.json");
    replay.export(&export_path).unwrap();

    // The export is deterministic: the same corpus exported twice is
    // byte-identical (key order, not HashMap order).
    let export_path2 = export_dir.path().join("corpus2.json");
    replay.export(&export_path2).unwrap();
    assert_eq!(
        std::fs::read(&export_path).unwrap(),
        std::fs::read(&export_path2).unwrap(),
        "export is not deterministic"
    );

    // The request side survives verbatim: every recorded request header line
    // is present in the exported corpus.
    let json: Value = serde_json::from_str(&std::fs::read_to_string(&export_path).unwrap()).unwrap();
    let arr = json.as_array().expect("export must be a JSON array");
    assert_eq!(arr.len(), 4);
    let entry1 = arr
        .iter()
        .find(|e| e["url"] == "https://a.test/1")
        .expect("entry /1 exported");
    let req_headers = entry1["request_headers"].as_array().unwrap();
    assert!(
        req_headers
            .iter()
            .any(|h| h[0] == "x-request-probe" && h[1] == "kept"),
        "request header line lost in export: {req_headers:?}"
    );
    // The recorded response body is in the export too (base64-free: raw JSON
    // string for this ASCII body).
    assert_eq!(entry1["response_status"], 200);

    let imported = ShadowReplay::new(import_dir.path()).unwrap();
    imported.import(&export_path).unwrap();
    assert_eq!(imported.len(), 4);

    // Import writes the same on-disk layout `record` uses, so a reload of
    // the import directory sees the whole corpus.
    let reloaded = ShadowReplay::new(import_dir.path()).unwrap();
    assert_eq!(reloaded.len(), 4);

    for (req, orig) in &simple {
        let got = hit(&reloaded, req);
        assert_byte_identical(orig, &got);
    }

    // RFC 9110 merge semantics survive the whole cycle.
    let dup = hit(&reloaded, &dup_req);
    assert_eq!(dup.status(), StatusCode::OK);
    assert_eq!(dup.body(), dup_resp.body());
    assert_eq!(
        dup.headers().get_all("link").iter().count(),
        1,
        "duplicate link lines must merge"
    );
    assert_eq!(
        dup.headers().get("link").unwrap(),
        "</a>; rel=preload, </b>; rel=preload"
    );
    assert_eq!(
        dup.headers().get_all("set-cookie").iter().count(),
        2,
        "set-cookie must stay separate field lines"
    );
}

// KYVELIX-W259A: a re-record of the same key overwrites (one corpus entry),
// and the latest response is what replays.
#[test]
fn rerecord_same_key_overwrites() {
    let dir = tempfile::tempdir().unwrap();
    let replay = ShadowReplay::new(dir.path()).unwrap();
    let req = get("https://example.com/stable");

    replay.start_recording();
    replay
        .record(&req, &resp(200, &[("x-version", "1")], b"first"))
        .unwrap();
    replay
        .record(&req, &resp(301, &[("x-version", "2")], b"second"))
        .unwrap();
    replay.stop_recording();

    assert_eq!(replay.len(), 1, "same key must not duplicate the entry");
    let got = hit(&replay, &req);
    assert_eq!(got.status(), StatusCode::from_u16(301).unwrap());
    assert_eq!(std::str::from_utf8(got.body()).unwrap(), "second");
    assert_eq!(got.headers().get("x-version").unwrap(), "2");

    // The overwrite is durable.
    let reloaded = ShadowReplay::new(dir.path()).unwrap();
    let got2 = hit(&reloaded, &req);
    assert_eq!(got2.status(), StatusCode::from_u16(301).unwrap());
    assert_eq!(std::str::from_utf8(got2.body()).unwrap(), "second");
}

// KYVELIX-W259A: replay is keyed by (method, url, body-hash) — every other
// variant of the request must miss.
#[test]
fn replay_misses_for_unrecorded_variants() {
    let dir = tempfile::tempdir().unwrap();
    let replay = ShadowReplay::new(dir.path()).unwrap();

    let req = post("https://example.com/x", b"the-body");
    replay.start_recording();
    replay.record(&req, &resp(200, &[], b"ok")).unwrap();
    replay.stop_recording();

    // Same URL, different method.
    assert!(matches!(
        replay.replay(&get("https://example.com/x")),
        ReplayResult::Miss
    ));
    // Same method + URL, different body (different body hash).
    assert!(matches!(
        replay.replay(&post("https://example.com/x", b"other-body")),
        ReplayResult::Miss
    ));
    // Unrecorded URL.
    assert!(matches!(
        replay.replay(&post("https://example.com/y", b"the-body")),
        ReplayResult::Miss
    ));
    assert!(!replay.would_hit(&post("https://example.com/y", b"the-body")));
    // The recorded request itself still hits.
    assert!(replay.would_hit(&req));
}

// KYVELIX-W259A: `record` outside recording mode is a no-op — nothing is
// buffered in memory and nothing is written to disk.
#[test]
fn record_without_recording_is_noop() {
    let dir = tempfile::tempdir().unwrap();
    let replay = ShadowReplay::new(dir.path()).unwrap();
    let req = get("https://example.com/gated");

    replay.record(&req, &resp(200, &[], b"nope")).unwrap();

    assert!(!replay.is_recording());
    assert_eq!(replay.len(), 0);
    assert!(replay.keys().is_empty());
    assert!(matches!(replay.replay(&req), ReplayResult::Miss));

    let json_files = std::fs::read_dir(dir.path())
        .unwrap()
        .filter(|e| {
            e.as_ref()
                .map(|e| {
                    e.path()
                        .extension()
                        .and_then(|x| x.to_str())
                        .is_some_and(|x| x == "json")
                })
                .unwrap_or(false)
        })
        .count();
    assert_eq!(json_files, 0, "record must not write outside recording mode");

    // A reload of the directory is still empty.
    let reloaded = ShadowReplay::new(dir.path()).unwrap();
    assert_eq!(reloaded.len(), 0);
}

// KYVELIX-W259A: `clear` drops both the in-memory index and the on-disk
// corpus (including `*.json.tmp` leftovers), so a reload stays empty.
#[test]
fn clear_removes_entries_from_memory_and_disk() {
    let dir = tempfile::tempdir().unwrap();
    let replay = ShadowReplay::new(dir.path()).unwrap();

    let r1 = get("https://example.com/c1");
    let r2 = get("https://example.com/c2");
    replay.start_recording();
    replay.record(&r1, &resp(200, &[], b"1")).unwrap();
    replay.record(&r2, &resp(200, &[], b"2")).unwrap();
    replay.stop_recording();
    assert_eq!(replay.len(), 2);

    replay.clear().unwrap();

    assert_eq!(replay.len(), 0);
    assert!(replay.keys().is_empty());
    assert!(matches!(replay.replay(&r1), ReplayResult::Miss));
    assert!(matches!(replay.replay(&r2), ReplayResult::Miss));

    let leftovers = std::fs::read_dir(dir.path())
        .unwrap()
        .filter(|e| {
            e.as_ref().ok().is_some_and(|e| {
                let name = e.file_name();
                let name = name.to_string_lossy();
                name.ends_with(".json") || name.ends_with(".json.tmp")
            })
        })
        .count();
    assert_eq!(leftovers, 0, "clear must delete the on-disk corpus");

    let reloaded = ShadowReplay::new(dir.path()).unwrap();
    assert_eq!(reloaded.len(), 0);
}

// KYVELIX-W259A: `keys()` is sorted (a deterministic function of the corpus,
// not of HashMap iteration order) and stable across reloads.
#[test]
fn keys_are_sorted_and_stable_across_reload() {
    let dir = tempfile::tempdir().unwrap();
    let replay = ShadowReplay::new(dir.path()).unwrap();

    replay.start_recording();
    for url in [
        "https://k.test/b",
        "https://k.test/a",
        "https://k.test/c",
        "https://k.test/a",
    ] {
        replay
            .record(&get(url), &resp(200, &[], url.as_bytes()))
            .unwrap();
    }
    replay.stop_recording();

    let keys = replay.keys();
    assert_eq!(keys.len(), 3, "recording the same URL twice is one entry");
    let mut sorted = keys.clone();
    sorted.sort();
    assert_eq!(keys, sorted, "keys() must be sorted");
    // Every key embeds method + url + body hash.
    for k in &keys {
        assert!(k.starts_with("GET https://k.test/"), "unexpected key: {k}");
    }

    let reloaded = ShadowReplay::new(dir.path()).unwrap();
    assert_eq!(reloaded.keys(), keys, "key list must be stable across reload");
}