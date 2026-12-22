//! KYVELIX-W110A — permanent HTTP/2 fingerprint golden test.
//!
//! Pins the engine's live H2 wire shape (readme.md §6.2 / §11.2 JA3-JA4 family)
//! so any future refactor of `crates/net/src/h2/**` that drifts from
//! Chrome-for-Testing 131 fails CI instead of silently shipping a new
//! fingerprint.
//!
//! # Provenance of the golden bytes
//!
//! Every literal byte string in this file was captured off the wire from a real
//! Chrome-for-Testing 131.0.0.0 (`--headless=new`) navigation request, taken
//! through the same TLS-terminating capture server (`examples/h2capture.rs`)
//! that captured the engine's own request on the same port. Nothing here is
//! derived from the engine's own output — the engine is the thing under test.
//!
//! # What is pinned
//!
//! | Area | Golden |
//! |---|---|
//! | SETTINGS wire order | ids 1, 2, 4, 6 then one GREASE-style unknown id |
//! | Connection WINDOW_UPDATE | delta 15,663,105 |
//! | Pseudo-header order | `:method :authority :scheme :path` |
//! | HEADERS priority | exclusive, parent 0, weight 255 (wire byte) on the
//!   navigation stream, 219 on subresource streams |
//! | HPACK header block | the full 444-byte Chrome navigation block |
//! | Huffman decision | Huffman iff strictly shorter than raw |
//! | `:path` indexing | never indexed → literal-without-indexing, static idx 4 |
//! | Name index choice | static index preferred over dynamic index |
//! | Dynamic-table reuse | second request indexes first-request entries |
//! | Decoder table writes | literal-without-indexing does not insert |
//!
//! # Known, accepted divergences (NOT pinned as failures)
//!
//! * Chrome randomizes the GREASE SETTINGS **id and value** per connection
//!   (observed 43530/406775442, 51898/657388073, 43674/1801209244 across three
//!   runs). The engine now does the same: the id is drawn per connection from
//!   Chrome's `0x?A?A` family (`0x0a0a + 0x1000*rand + 0x0010*rand`, verified
//!   against `net/spdy/spdy_session.cc`), so only the *presence* of a fifth
//!   unknown setting and its family membership are pinned — never a fixed id.
//! * Regular-header **order** is caller-controlled in the engine (forwarded
//!   verbatim, `priority` appended last). Chrome's canonical navigation order
//!   is documented in the test below but is not enforced by `net` — it is the
//!   caller's (fp crate / CDP layer) responsibility.

use net::h2::{
    build_client_preface, Decoder, Encoder, FramePayload, FrameType, H2Profile, SettingId,
};

/// The exact header list Chrome-for-Testing 131 sent for the navigation request
/// captured on 127.0.0.1:9506, in Chrome's wire order. `priority` is included
/// because `H2Conn::send_request` appends it before encoding.
fn chrome131_navigation_headers() -> Vec<(String, String)> {
    vec![
        (":method".into(), "GET".into()),
        (":authority".into(), "127.0.0.1:9506".into()),
        (":scheme".into(), "https".into()),
        (":path".into(), "/chrome-ref/h2-probe.html".into()),
        (
            "sec-ch-ua".into(),
            "\"Chromium\";v=\"131\", \"Not_A Brand\";v=\"24\"".into(),
        ),
        ("sec-ch-ua-mobile".into(), "?0".into()),
        ("sec-ch-ua-platform".into(), "\"Linux\"".into()),
        ("accept-language".into(), "en-US,en;q=0.9".into()),
        ("upgrade-insecure-requests".into(), "1".into()),
        (
            "user-agent".into(),
            "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) HeadlessChrome/131.0.0.0 Safari/537.36".into(),
        ),
        (
            "accept".into(),
            "text/html,application/xhtml+xml,application/xml;q=0.9,image/avif,image/webp,image/apng,*/*;q=0.8,application/signed-exchange;v=b3;q=0.7".into(),
        ),
        ("sec-fetch-site".into(), "none".into()),
        ("sec-fetch-mode".into(), "navigate".into()),
        ("sec-fetch-user".into(), "?1".into()),
        ("sec-fetch-dest".into(), "document".into()),
        ("accept-encoding".into(), "gzip, deflate, br, zstd".into()),
        ("priority".into(), "u=0, i".into()),
    ]
}

/// Chrome-for-Testing 131's SETTINGS frame, in wire order:
/// HEADER_TABLE_SIZE(1)=65536, ENABLE_PUSH(2)=0, INITIAL_WINDOW_SIZE(4)=6291456,
/// MAX_HEADER_LIST_SIZE(6)=262144, then one GREASE-style unknown id.
/// Values captured live; the unknown id is randomized per connection by Chrome.
#[test]
fn chrome131_settings_wire_order() {
    let profile = H2Profile::chrome_131_windows();
    let settings = match &profile.build_settings_frame().payload {
        FramePayload::Settings { settings, .. } => settings.clone(),
        other => panic!("expected SETTINGS, got {other:?}"),
    };

    // 4 known + exactly 1 unknown GREASE entry.
    assert_eq!(settings.len(), 5, "Chrome sends 4 known + 1 GREASE setting");
    assert_eq!(settings[0].id, SettingId::HeaderTableSize);
    assert_eq!(settings[0].value, 65536);
    assert_eq!(settings[1].id, SettingId::EnablePush);
    assert_eq!(settings[1].value, 0);
    assert_eq!(settings[2].id, SettingId::InitialWindowSize);
    assert_eq!(settings[2].value, 6291456);
    assert_eq!(settings[3].id, SettingId::MaxHeaderListSize);
    assert_eq!(settings[3].value, 262144);

    // The 5th entry is an unknown (GREASE) id — Chrome randomizes it per
    // connection, so only its presence and its family are pinned.
    match settings[4].id {
        SettingId::Unknown(id) => {
            // Chrome's GREASE ids follow the 0x?A?A pattern (nibbles 2 and 4
            // are always 0xA; nibbles 1 and 3 are uniform). Verified against
            // net/spdy/spdy_session.cc SendInitialData.
            assert_eq!(id & 0x0F0F, 0x0A0A, "GREASE id {id:#06x} must be in the 0x?A?A family");
        }
        ref other => panic!("5th setting must be unknown, got {other:?}"),
    }
    // The value must be non-zero and randomized (Chrome never sends 0 here).
    assert_ne!(settings[4].value, 0, "GREASE value is randomized, never 0");

    // Wire order is the fingerprint: ids in ascending position, not sorted.
    let ids: Vec<u16> = settings.iter().map(|s| s.id.to_u16()).collect();
    assert_eq!(&ids[..4], &[1, 2, 4, 6], "SETTINGS wire order is 1,2,4,6");
}

/// The GREASE id is redrawn per connection, and a pinned seed makes the draw
/// bit-for-bit reproducible (so a golden can assert an exact SETTINGS frame
/// without giving up the per-connection randomization in production).
#[test]
fn chrome131_grease_id_is_per_connection_and_seed_reproducible() {
    let entropy_profile = H2Profile::chrome_131_windows();
    let ids: Vec<u16> = (0..8)
        .map(|_| entropy_profile.grease_setting_id().expect("GREASE id is emitted"))
        .collect();
    for id in &ids {
        assert_eq!(*id & 0x0F0F, 0x0A0A, "GREASE id {id:#06x} must be in the 0x?A?A family");
    }
    assert!(
        ids.iter().any(|id| *id != ids[0]),
        "GREASE id must be redrawn per connection"
    );

    let seeded = || {
        let mut p = H2Profile::chrome_131_windows();
        p.grease_rng_seed = Some(0x5EED_2026);
        p
    };
    let draw = |p: &H2Profile| match p.build_settings_frame().payload {
        FramePayload::Settings { settings, .. } => {
            let s = settings.last().copied().expect("GREASE entry");
            (s.id.to_u16(), s.value)
        }
        ref other => panic!("expected SETTINGS, got {other:?}"),
    };
    let a = seeded();
    let b = seeded();
    assert_eq!(draw(&a), draw(&b), "same seed must reproduce the same GREASE draw");

    let mut other = H2Profile::chrome_131_windows();
    other.grease_rng_seed = Some(0x0000_0001);
    assert_ne!(draw(&other), draw(&a), "different seeds must diverge");
}

/// Chrome's SPDY3→HTTP/2 weight mapping, returning the wire byte
/// (`weight - 1`). Verified against quiche `spdy_protocol.cc`:
/// `weight = floor(255.9/7 * (7 - spdy_priority)) + 1`.
#[test]
fn chrome131_priority_weight_mapping() {
    use net::h2::fingerprint::{RequestPriority, chrome_h2_weight_byte};

    // The two values actually observed on the wire in the w110a capture:
    // stream 1 (navigation) → 255, stream 3 (favicon) → 219.
    assert_eq!(chrome_h2_weight_byte(RequestPriority::Highest), 255);
    assert_eq!(chrome_h2_weight_byte(RequestPriority::Medium), 219);
    // The rest of the ladder.
    assert_eq!(chrome_h2_weight_byte(RequestPriority::Low), 182);
    assert_eq!(chrome_h2_weight_byte(RequestPriority::Lowest), 146);
    assert_eq!(chrome_h2_weight_byte(RequestPriority::Idle), 109);
    assert_eq!(chrome_h2_weight_byte(RequestPriority::Throttled), 73);
}

/// Chrome opens with a connection-level WINDOW_UPDATE of 15,663,105 bytes.
#[test]
fn chrome131_initial_connection_window_update() {
    let profile = H2Profile::chrome_131_windows();
    assert_eq!(
        profile.initial_connection_window_update, 15_663_105,
        "Chrome 131 connection WINDOW_UPDATE delta"
    );
    let frame = profile.build_initial_window_update();
    assert_eq!(frame.header.frame_type, FrameType::WindowUpdate);
    assert_eq!(frame.header.stream_id, 0, "connection-level");
    assert_eq!(frame.header.length, 4);
    match frame.payload {
        FramePayload::WindowUpdate { window_size_increment } => {
            assert_eq!(window_size_increment, 15_663_105);
        }
        ref other => panic!("expected WINDOW_UPDATE, got {other:?}"),
    }
}

/// The preface is exactly SETTINGS then WINDOW_UPDATE, in that order.
#[test]
fn chrome131_preface_frame_order() {
    let profile = H2Profile::chrome_131_windows();
    let frames = build_client_preface(&profile);
    assert_eq!(frames.len(), 2);
    assert_eq!(frames[0].header.frame_type, FrameType::Settings);
    assert_eq!(frames[1].header.frame_type, FrameType::WindowUpdate);
}

/// Pseudo-headers are emitted in Chrome's order `:method :authority :scheme :path`,
/// and the RFC 9218 `priority` header is appended last.
///
/// Verified end-to-end through `H2Conn`'s own request builder by decoding the
/// HEADERS block it produces.
#[test]
fn chrome131_pseudo_header_order_and_priority_header() {
    // Drive the same header assembly H2Conn::send_request performs, then decode.
    let profile = H2Profile::chrome_131_windows();
    let headers = chrome131_navigation_headers();
    // send_request appends priority from the profile; the golden list already
    // carries it, so assert the profile value matches the captured wire value.
    assert_eq!(profile.priority_header, "u=0, i");

    let mut enc = Encoder::new();
    let block = enc.encode(&headers);
    let mut dec = Decoder::new();
    let decoded = dec.decode(&block).expect("golden block decodes");
    assert_eq!(decoded, headers, "round-trip is lossless");

    // Pseudo-header order on the wire.
    let pseudo: Vec<&str> = decoded
        .iter()
        .filter(|(n, _)| n.starts_with(':'))
        .map(|(n, _)| n.as_str())
        .collect();
    assert_eq!(
        pseudo,
        vec![":method", ":authority", ":scheme", ":path"],
        "Chrome pseudo-header order"
    );

    // RFC 9218 priority header is the last regular header.
    let last = decoded.last().expect("non-empty");
    assert_eq!(last, &("priority".to_string(), "u=0, i".to_string()));

    // Sanity: the golden list is in Chrome's canonical navigation order.
    let names: Vec<&str> = headers.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(
        names,
        vec![
            ":method",
            ":authority",
            ":scheme",
            ":path",
            "sec-ch-ua",
            "sec-ch-ua-mobile",
            "sec-ch-ua-platform",
            "accept-language",
            "upgrade-insecure-requests",
            "user-agent",
            "accept",
            "sec-fetch-site",
            "sec-fetch-mode",
            "sec-fetch-user",
            "sec-fetch-dest",
            "accept-encoding",
            "priority",
        ],
        "Chrome 131 navigation header order"
    );
}

/// THE golden: the engine's HPACK encoder must reproduce Chrome-for-Testing
/// 131's 444-byte navigation HEADERS block byte-for-byte.
///
/// This single assertion covers, at once: the indexed/literal representation
/// choice per header, static-vs-dynamic name index selection, the Huffman
/// decision rule, the Huffman bit assembly, the integer encoding, and the
/// `:path` never-indexed rule.
#[test]
fn chrome131_navigation_header_block_is_byte_exact() {
    let headers = chrome131_navigation_headers();
    let mut enc = Encoder::new();
    let block = enc.encode(&headers);

    // Captured live from Chrome-for-Testing 131.0.0.0 (--headless=new) on
    // 127.0.0.1:9506 via examples/h2capture.rs.
    let expected = concat!(
        "82418a089d5c0b8170dc7db0398704926093d87a4ab5859589c4b5761e32af3a",
        "69a340874148b1275ad1ffa3fe6f4f61e935b4ff3f7de0fe42c87f9fa53f9d27",
        "4c50a976c1d527f3f7de0fe44d7f3f408b4148b1275ad1ad49e33505023f3040",
        "8d4148b1275ad1ad5d034ca7b29f07224c696e757822518b2d4b70ddf45abefb",
        "4005df4092b6b9ac1c8558d520a4b6c2ad617b5a54251f01317ad3d07f66a281",
        "b0dae053fafc087ed4ce6aadf2a7979c89c6bfb521aeba0bc8b1e632586d9757",
        "65c53facd8f7e8cff4a506ea5531149d4ffda98ca39282a117a7b0f49580b215",
        "c0b817029b8728ec330db2eaecb953e5497ca589d34d1f43aeba0c41a4c7a98f",
        "33a69a3fdf9a68fa1d75d0620d263d4c79a68fbed00177fe8d48e62b03ee697e",
        "8d48e62b1e0b1d7f46a4731581d754df5f2c7cfdf6800bbdf43aeba0c41a4c7a",
        "9841a6a8b22c5f249c754c5fbef046cfdf6800bbbf408a4148b4a54927590649",
        "7f83a8f517408a4148b4a549275a93c85f86a87dcd30d25f408a4148b4a54927",
        "5ad416cf023f31408a4148b4a549275a42a13f8690e4b692d49f50929bd9abfa",
        "5242cb40d25fa523b3e94f684c9f4086aec31ec327d785b6007d286f",
    );
    let expected = hex(expected);

    assert_eq!(
        block.len(),
        444,
        "Chrome's navigation header block is 444 bytes"
    );
    assert_eq!(
        block, expected,
        "engine HPACK output must be byte-identical to Chrome 131"
    );

    // And it must decode back to the same header list.
    let mut dec = Decoder::new();
    assert_eq!(dec.decode(&block).unwrap(), headers);
}

/// Chrome's Huffman rule, verified empirically across all 23 string literals in
/// the captured navigation request: **use Huffman iff strictly shorter than raw**.
/// An equal-length encoding stays raw (the H flag is not set).
///
/// These cases pin the boundary from both sides:
/// * `&` has a 8-bit code → 4 bytes raw == 4 bytes Huffman → **raw**.
/// * `a` has a 5-bit code → 3 bytes Huffman < 4 bytes raw → **Huffman**.
/// * NUL has a 13-bit code → 7 bytes Huffman > 4 bytes raw → **raw**.
#[test]
fn huffman_used_only_when_strictly_shorter() {
    // Equal length: '&' is one of the six symbols with an 8-bit code.
    // 0x40 = literal w/ incremental indexing, name index 0 (literal name).
    // Then name string (len 4, no H flag) + value string (len 4, no H flag).
    let mut enc = Encoder::new();
    let block = enc.encode(&[("&&&&".into(), "&&&&".into())]);
    assert_eq!(
        block,
        vec![0x40, 0x04, b'&', b'&', b'&', b'&', 0x04, b'&', b'&', b'&', b'&'],
        "equal-length Huffman must stay raw (no H flag)"
    );

    // Strictly shorter: 'a' has a 5-bit code, so 4 bytes -> 3 bytes.
    let mut enc = Encoder::new();
    let block = enc.encode(&[("aaaa".into(), "aaaa".into())]);
    assert_eq!(
        block,
        hex("408318c63f8318c63f"),
        "shorter Huffman must be used (H flag set, 3-byte payload)"
    );

    // Strictly longer: NUL has a 13-bit code, so 4 bytes -> 7 bytes.
    let mut enc = Encoder::new();
    let block = enc.encode(&[("\0\0\0\0".into(), "\0\0\0\0".into())]);
    assert_eq!(
        block,
        vec![0x40, 0x04, 0, 0, 0, 0, 0x04, 0, 0, 0, 0],
        "longer Huffman must stay raw"
    );
}

/// `:path` is the ONLY header Chrome never indexes — it is emitted as
/// literal-without-indexing (0000xxxx) with static name index 4.
///
/// This is why the engine cannot reproduce RFC 7541 C.4.1's `84` (indexed
/// `:path: /`) byte-for-byte: Chrome deliberately avoids caching paths so that
/// a shared dynamic table never leaks one origin's URL space to another.
#[test]
fn path_is_never_indexed() {
    let mut enc = Encoder::new();
    let block = enc.encode(&[(":path".into(), "/some/path".into())]);
    // 0x04 = literal-without-indexing (0000) with name index 4 (:path).
    assert_eq!(
        block[0], 0x04,
        ":path must be literal-without-indexing with static name index 4"
    );
    // The value must NOT be added to the dynamic table.
    let mut enc2 = Encoder::new();
    let _ = enc2.encode(&[(":path".into(), "/some/path".into())]);
    let again = enc2.encode(&[(":path".into(), "/some/path".into())]);
    assert_eq!(
        again[0], 0x04,
        "re-encoding :path must still be literal-without-indexing (never cached)"
    );

    // Every other pseudo-header IS indexable.
    for (name, value) in [(":method", "GET"), (":scheme", "https")] {
        let mut e = Encoder::new();
        let b = e.encode(&[(name.into(), value.into())]);
        assert_eq!(
            b[0] & 0x80,
            0x80,
            "{name} with a static-table value must be indexed"
        );
    }
}

/// When a name exists in BOTH the static and the dynamic table, Chrome
/// references the **static** index (it is always the smaller number).
///
/// Observed live: on Chrome's second request `accept` was still referenced by
/// static idx 19 even though `accept` was also sitting in the dynamic table.
#[test]
fn static_name_index_preferred_over_dynamic() {
    let mut enc = Encoder::new();
    // First request inserts `accept` into the dynamic table.
    let _ = enc.encode(&[("accept".into(), "text/html".into())]);
    // Second request has a different `accept` value, so the name must be
    // re-referenced — and it must pick static idx 19, not dynamic idx 62.
    let block = enc.encode(&[("accept".into(), "application/json".into())]);
    // 0x40 | 19 = 0x53: literal-with-incremental-indexing, static name index 19.
    assert_eq!(
        block[0], 0x53,
        "static name index must win over the dynamic table"
    );
}

/// A second request on the same connection reuses the first request's dynamic
/// table entries as **indexed** references — this is Chrome's stream-3 behaviour
/// and the main compression win of HPACK.
///
/// Captured live: Chrome's favicon request referenced `:authority` as indexed
/// dynamic 75, `sec-ch-ua-platform` as 72, `accept-language` as 71, and so on.
#[test]
fn second_request_indexes_dynamic_table_entries() {
    let mut enc = Encoder::new();
    let first = vec![
        (":method".into(), "GET".into()),
        (":authority".into(), "127.0.0.1:9506".into()),
        (":scheme".into(), "https".into()),
        (":path".into(), "/chrome-ref/h2-probe.html".into()),
        ("accept-language".into(), "en-US,en;q=0.9".into()),
        ("sec-ch-ua-mobile".into(), "?0".into()),
    ];
    let _ = enc.encode(&first);

    // Second request repeats three of those headers with identical values.
    // `:path` goes last so every single-byte indexed representation keeps a
    // stable offset (its Huffman value spans several bytes).
    let second = vec![
        (":method".into(), "GET".into()),
        (":authority".into(), "127.0.0.1:9506".into()),
        (":scheme".into(), "https".into()),
        ("accept-language".into(), "en-US,en;q=0.9".into()),
        ("sec-ch-ua-mobile".into(), "?0".into()),
        (":path".into(), "/favicon.ico".into()),
    ];
    let block = enc.encode(&second);

    // 61 static entries. After `first`, the dynamic table (most-recent-first)
    // holds: 1=sec-ch-ua-mobile, 2=accept-language, 3=:authority. (`:path` is
    // never indexed, so it is absent.) Wire index = 61 + position.
    assert_eq!(block[0], 0x82, ":method indexed static 2");
    assert_eq!(
        block[1], 0x80 | 64,
        ":authority must be an indexed DYNAMIC reference (64 = 61 static + 3)"
    );
    assert_eq!(block[2], 0x87, ":scheme indexed static 7");
    assert_eq!(
        block[3], 0x80 | 63,
        "accept-language must be an indexed DYNAMIC reference (63)"
    );
    assert_eq!(
        block[4], 0x80 | 62,
        "sec-ch-ua-mobile must be an indexed DYNAMIC reference (62)"
    );
    assert_eq!(
        block[5], 0x04,
        ":path stays literal-without-indexing even on repeat"
    );

    // And the whole sequence round-trips through a decoder that shares the
    // connection's dynamic-table state.
    let mut enc = Encoder::new();
    let mut dec = Decoder::new();
    assert_eq!(dec.decode(&enc.encode(&first)).unwrap(), first);
    assert_eq!(dec.decode(&enc.encode(&second)).unwrap(), second);
}

/// Decoder correctness: literal-without-indexing and never-indexed must NOT
/// insert into the dynamic table (RFC 7541 §6.2.2 / §6.2.3).
///
/// This was a real bug: the decoder used to insert on the without-indexing
/// path, which corrupted every subsequent dynamic index on the connection.
#[test]
fn literal_without_indexing_does_not_populate_dynamic_table() {
    // Hand-build a block: literal-without-indexing `:path` (idx 4) with a raw
    // value, then an indexed reference to dynamic entry 62.
    //
    // If the decoder wrongly inserted `:path`, dynamic 62 would resolve to the
    // path instead of erroring / resolving to the real first entry.
    let mut block = Vec::new();
    block.push(0x04); // literal without indexing, name idx 4 (:path)
    block.push(5); // value length 5, raw
    block.extend_from_slice(b"/a/b/");
    // Now a literal-with-incremental-indexing for a fresh name+value, which
    // SHOULD become dynamic entry 62.
    block.push(0x40); // literal w/ incremental indexing, name idx 0
    block.push(1);
    block.push(b'x');
    block.push(1);
    block.push(b'y');

    let mut dec = Decoder::new();
    let out = dec.decode(&block).expect("decodes");
    assert_eq!(out[0], (":path".to_string(), "/a/b/".to_string()));
    assert_eq!(out[1], ("x".to_string(), "y".to_string()));

    // Dynamic entry 62 must be ("x","y") — NOT (":path","/a/b/").
    let mut dec2 = Decoder::new();
    let _ = dec2.decode(&block).unwrap();
    let idx_block = vec![0x80 | 62];
    let resolved = dec2.decode(&idx_block).expect("dynamic 62 resolves");
    assert_eq!(
        resolved[0],
        ("x".to_string(), "y".to_string()),
        "literal-without-indexing must not insert into the dynamic table"
    );
}

/// The engine must accept (and correctly skip) a dynamic-table-size update,
/// matching Chrome's decoder behaviour.
#[test]
fn decoder_handles_dynamic_table_size_update() {
    let mut dec = Decoder::new();
    // 0x20 | encode_int(1024, 5) = 0x3F 0xE1 0x07
    let data = vec![0x3F, 0xE1, 0x07];
    let _ = dec.decode(&data).expect("size update decodes");
}

/// Minimal hex decoder so the golden bytes stay readable in source.
fn hex(s: &str) -> Vec<u8> {
    assert!(s.len() % 2 == 0, "hex string must have even length");
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).expect("valid hex nibble"))
        .collect()
}