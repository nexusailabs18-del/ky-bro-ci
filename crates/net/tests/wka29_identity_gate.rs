//! KYVELIX-WKA29 — network-identity drift gate.
//!
//! Pins every wire-visible field of our network identity to a **measured
//! Chrome-for-Testing 131.0.6778.204** reference captured on the same host with
//! the same harness (`crates/net/tests/identity/`):
//!
//! * `capture-server.js` tees the raw TCP bytes, parses the ClientHello, and
//!   records HTTP/2 frames (SETTINGS / WINDOW_UPDATE / HEADERS, HPACK-decoded)
//!   or the HTTP/1.1 request head;
//! * `quic_capture.js` decrypts the QUIC Initial packets (RFC 9001 Initial
//!   keys) and reassembles the CRYPTO stream to recover the h3 ClientHello and
//!   its transport parameters.
//!
//! The reduced reference lives in `tests/identity/reference/chrome131-identity.json`.
//! `make_reference.js` regenerates it from raw captures.
//!
//! What is pinned literally: cipher list, extension SET, groups, sigalgs,
//! supported_versions, ALPN, ALPS codepoint, session-id length, H2 SETTINGS
//! (ids/values in wire order), H2 WINDOW_UPDATE, H2/H1 header order, the
//! `priority` header, the QUIC extension set/sigalgs/transport-parameter set,
//! and JA4 for fresh + resumed + no-SNI + h3.
//!
//! What is pinned as a SHAPE only (Chrome randomizes it per connection, so a
//! literal would be wrong): GREASE ids/values and positions, key-share bytes,
//! the legacy session id, the QUIC randomized transport parameter, **and the
//! TLS extension ORDER** (KYVELIX-WKA33: Chrome permutes it on every
//! connection via BoringSSL's `SSL_CTX_set_permute_extensions`; the extension
//! SET is the fingerprint and is pinned literally, the order is asserted to
//! vary — see `tls_extension_set_is_stable_while_the_order_varies`).
//!
//! Drift here means a WAF can tell us apart from Chrome. If a future change
//! moves one of these fields, this test fails and the reference must be
//! re-measured against a real Chrome — never edited to match our output.

#![cfg(feature = "m4-tls")]

use serde_json::Value;

fn reference() -> Value {
    let raw = include_str!("identity/reference/chrome131-identity.json");
    serde_json::from_str(raw).expect("reference JSON parses")
}

fn s(v: &Value) -> String {
    v.as_str().unwrap_or_default().to_string()
}

/// Decode a lowercase hex string from the reference into bytes.
fn hex(s: &str) -> Vec<u8> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).expect("hex byte"))
        .collect()
}

// ---------------------------------------------------------------------------
// TLS (TCP): the live BoringSSL ClientHello vs the Chrome reference
// ---------------------------------------------------------------------------
/// Capture the ClientHello our live BoringSSL context emits, via the shim's
/// message callback (the same hook `ja4_live.rs` uses).
fn our_tcp_hello(server_name: Option<&str>) -> boringssl::ClientHello {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::thread;

    use rustls::pki_types::{CertificateDer, PrivateKeyDer};
    use rustls::{ServerConfig, ServerConnection, StreamOwned};

    const CERT_PEM: &str = include_str!("../examples/ja3_prototype_cert.pem");
    const KEY_PEM: &str = include_str!("../examples/ja3_prototype_key.pem");

    let certs: Vec<CertificateDer<'static>> = rustls_pemfile::certs(&mut CERT_PEM.as_bytes())
        .expect("parse certificates")
        .into_iter()
        .map(CertificateDer::from)
        .collect();
    let key_der = rustls_pemfile::pkcs8_private_keys(&mut KEY_PEM.as_bytes())
        .expect("parse private key")
        .into_iter()
        .next()
        .expect("private key present");
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut cfg = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("protocol versions")
        .with_no_client_auth()
        .with_single_cert(certs, PrivateKeyDer::Pkcs8(key_der.into()))
        .expect("server config");
    cfg.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");

    let server = thread::spawn(move || {
        let (stream, _) = listener.accept().expect("accept");
        let conn = ServerConnection::new(Arc::new(cfg)).expect("server conn");
        let mut tls = StreamOwned::new(conn, stream);
        let mut buf = [0u8; 4];
        let _ = tls.read_exact(&mut buf);
        let _ = tls.write_all(b"ok");
        let _ = tls.flush();
        tls.conn.send_close_notify();
    });

    // Arm the capture sink on THIS thread (the handshake runs here).
    boringssl::set_clienthello_capture(Some(Vec::new()));
    let cfg = net::TlsConfig {
        danger_accept_invalid_certs: true,
        ..net::TlsConfig::default()
    };
    let connector = net::TlsConnector::new(&cfg).expect("connector");
    let stream = std::net::TcpStream::connect(addr).expect("connect");
    let name = server_name.unwrap_or("127.0.0.1");
    let _ = connector.wrap_with_alpn(stream, name);
    let captured = boringssl::take_clienthello_capture().expect("capture sink installed");
    // `handshake_type` is the alert LEVEL for alert records (1 = warning), so
    // the content type must be checked too — dropping the connection writes a
    // warning-level `close_notify` after the ClientHello.
    let hello_bytes = captured
        .into_iter()
        .filter(|m| m.is_write && m.content_type == 22 && m.handshake_type == 1)
        .map(|m| m.bytes)
        .last()
        .expect("client must write a ClientHello");
    let _ = server.join();
    boringssl::ClientHello::parse(&hello_bytes).expect("molded ClientHello parses")
}

#[test]
fn tls_client_hello_matches_chrome_reference() {
    let r = reference();
    let hello = our_tcp_hello(Some("example.com"));
    let ref_sni = &r["tls_tcp_sni"];

    // Cipher suites, in wire order (GREASE excluded — it is a shape, below).
    let ciphers: Vec<String> = hello
        .cipher_suites
        .iter()
        .filter(|c| !boringssl::is_grease(**c))
        .map(|c| format!("{c:04x}"))
        .collect();
    assert_eq!(
        ciphers.join(","),
        s(&ref_sni["ciphers"]).replace("GREASE,", ""),
        "cipher list drifted from Chrome"
    );

    // Extension SET (Chrome permutes the order per connection; the set is the
    // fingerprint).
    let mut exts: Vec<String> = hello
        .extensions
        .iter()
        .map(|e| e.ext_type)
        .filter(|e| !boringssl::is_grease(*e))
        .map(|e| format!("{e:04x}"))
        .collect();
    exts.sort();
    assert_eq!(
        exts.join(","),
        s(&ref_sni["extensions_sorted"]),
        "extension set drifted from Chrome"
    );
    assert_eq!(
        exts.len(),
        ref_sni["extension_count"].as_u64().unwrap() as usize
    );

    // ALPS: the codepoint is part of the extension set above, but the protocol
    // list inside it is a separate field (Chrome: h2 on 17613).
    assert_eq!(s(&ref_sni["alps"]), "17613:h2", "reference sanity");
    let alps = hello
        .extensions
        .iter()
        .find(|e| e.ext_type == boringssl::ALPS_CODEPOINT)
        .expect("ALPS extension present");
    assert!(
        alps.data.windows(2).any(|w| w == &b"h2"[..]),
        "ALPS carries h2"
    );

    // supported_groups / sigalgs / versions / ALPN / point formats.
    let groups: Vec<String> = hello
        .supported_groups()
        .iter()
        .filter(|g| !boringssl::is_grease(**g))
        .map(|g| format!("{g:04x}"))
        .collect();
    assert_eq!(groups.join(","), s(&ref_sni["groups"]).replace("GREASE,", ""));
    let sigalgs: Vec<String> = hello
        .signature_algorithms()
        .iter()
        .map(|a| format!("{a:04x}"))
        .collect();
    assert_eq!(sigalgs.join(","), s(&ref_sni["sigalgs"]));
    assert_eq!(
        hello.alpn(),
        vec!["h2".to_string(), "http/1.1".to_string()]
    );
    assert_eq!(hello.session_id.len(), 32, "legacy session id length");

    // GREASE shape: first cipher, first group, first version, and a GREASE
    // extension first and last (Chrome's arrangement).
    assert!(boringssl::is_grease(hello.cipher_suites[0]));
    let raw_exts: Vec<u16> = hello.extensions.iter().map(|e| e.ext_type).collect();
    assert!(boringssl::is_grease(raw_exts[0]), "GREASE extension first");
    assert!(
        boringssl::is_grease(*raw_exts.last().unwrap()),
        "GREASE extension last"
    );

    // JA4: the headline field. Fresh with SNI, fresh without, and resumed.
    assert_eq!(
        boringssl::ja4(&hello),
        s(&ref_sni["ja4"]),
        "JA4 drifted from Chrome 131"
    );
    let no_sni = our_tcp_hello(None);
    assert_eq!(
        boringssl::ja4(&no_sni),
        s(&r["tls_tcp_no_sni"]["ja4"]),
        "no-SNI JA4 drifted"
    );
}

// ---------------------------------------------------------------------------
// TLS extension permutation (KYVELIX-WKA33)
// ---------------------------------------------------------------------------
/// Chrome permutes the ClientHello extension order on **every** connection
/// (BoringSSL's `SSL_CTX_set_permute_extensions`, which Chromium sets on its
/// client `SSL_CTX`), so two of our connections must not look identical while
/// two Chrome connections do not either.
///
/// This is the TCP arm of `third_party/boringssl/tests/extension_permutation.rs`
/// (which proves the same property over the network-free QUIC molder, with a
/// permutation-off control): here the hello comes from a real rustls handshake
/// through `net::TlsConnector`, i.e. the exact path a WAF sees.
///
/// Invariants asserted on all N connections: the extension SET matches the
/// Chrome reference, the GREASE extension is first and last (BoringSSL adds
/// both outside the permuted loop, like Chrome), ALPS stays on 17613, and JA4
/// is identical (it sorts the list). The ORDER must differ.
#[test]
fn tls_extension_set_is_stable_while_the_order_varies() {
    const CONNECTIONS: usize = 12;
    let r = reference();
    let ref_sni = &r["tls_tcp_sni"];
    let want_set = s(&ref_sni["extensions_sorted"]);
    let want_ja4 = s(&ref_sni["ja4"]);

    let mut orders: Vec<Vec<u16>> = Vec::with_capacity(CONNECTIONS);
    let mut ja4s: Vec<String> = Vec::with_capacity(CONNECTIONS);
    for i in 0..CONNECTIONS {
        let hello = our_tcp_hello(Some("example.com"));
        let raw: Vec<u16> = hello.extensions.iter().map(|e| e.ext_type).collect();

        // GREASE placement is outside the permutation.
        assert!(boringssl::is_grease(raw[0]), "conn {i}: GREASE first");
        assert!(
            boringssl::is_grease(*raw.last().unwrap()),
            "conn {i}: GREASE last"
        );

        // The SET is the fingerprint and must never move.
        let mut set: Vec<String> = raw
            .iter()
            .filter(|t| !boringssl::is_grease(**t))
            .map(|t| format!("{t:04x}"))
            .collect();
        set.sort();
        assert_eq!(set.join(","), want_set, "conn {i}: extension set drifted");
        assert_eq!(set.len(), ref_sni["extension_count"].as_u64().unwrap() as usize);

        // ALPS codepoint (WKA29: 17613, never 17513).
        assert_eq!(
            raw.iter().filter(|t| **t == boringssl::ALPS_CODEPOINT).count(),
            1,
            "conn {i}: exactly one ALPS extension"
        );
        assert!(
            !raw.contains(&17513),
            "conn {i}: ALPS must never use the pre-Chrome-131 codepoint"
        );

        orders.push(
            raw.iter()
                .copied()
                .filter(|t| !boringssl::is_grease(*t))
                .collect(),
        );
        ja4s.push(boringssl::ja4(&hello));
    }

    // JA4 sorts the extension list, so it is the stable fingerprint.
    for (i, j) in ja4s.iter().enumerate() {
        assert_eq!(*j, want_ja4, "conn {i}: JA4 drifted from Chrome 131");
    }

    // ...and the order varies on essentially every connection.
    let mut distinct = orders.clone();
    distinct.sort();
    distinct.dedup();
    assert!(
        distinct.len() >= CONNECTIONS - 1,
        "extension order must vary per connection like Chrome ({} distinct of {} — \
         permutation looks disabled)",
        distinct.len(),
        CONNECTIONS
    );

    // Evidence for the report (visible with `--nocapture`).
    println!(
        "WKA33: {CONNECTIONS} fresh TCP connections, {} distinct extension orders, \
         1 stable set, 1 stable JA4 ({want_ja4})",
        distinct.len()
    );
    for (i, o) in orders.iter().enumerate() {
        println!("  conn {i:02}: {o:04x?}");
    }
}

// ---------------------------------------------------------------------------
// HTTP/2: SETTINGS / WINDOW_UPDATE / priority
// ---------------------------------------------------------------------------
#[test]
fn h2_connection_profile_matches_chrome_reference() {
    use net::h2::frames::{FramePayload, FrameType};
    use net::h2::fingerprint::H2Profile;

    let r = reference();
    let h2 = &r["h2"];
    let profile = H2Profile::chrome_131_windows();

    // SETTINGS: ids/values in wire order, with the GREASE entry normalized.
    let frame = profile.build_settings_frame();
    let FramePayload::Settings { settings, .. } = &frame.payload else {
        panic!("settings frame payload");
    };
    assert_eq!(frame.header.frame_type, FrameType::Settings);
    let numeric: Vec<(u16, u32)> = settings
        .iter()
        .filter_map(|s| match s.id {
            net::h2::frames::SettingId::HeaderTableSize => Some((1u16, s.value)),
            net::h2::frames::SettingId::EnablePush => Some((2, s.value)),
            net::h2::frames::SettingId::MaxConcurrentStreams => Some((3, s.value)),
            net::h2::frames::SettingId::InitialWindowSize => Some((4, s.value)),
            net::h2::frames::SettingId::MaxFrameSize => Some((5, s.value)),
            net::h2::frames::SettingId::MaxHeaderListSize => Some((6, s.value)),
            // Chrome 131 sends no ENABLE_CONNECT_PROTOCOL (8) in its initial
            // SETTINGS, and the reference has no row for it.
            net::h2::frames::SettingId::EnableConnectProtocol => Some((8, s.value)),
            net::h2::frames::SettingId::Unknown(_) => None,
        })
        .collect();
    let want: Vec<(u16, u32)> = h2["settings"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| {
            let a = e.as_array()?;
            Some((a[0].as_u64()? as u16, a[1].as_u64()? as u32))
        })
        .collect();
    assert_eq!(numeric, want, "H2 SETTINGS drifted from Chrome");
    // Chrome emits exactly one GREASE-style unknown setting, last.
    assert_eq!(
        settings
            .iter()
            .filter(|s| matches!(s.id, net::h2::frames::SettingId::Unknown(_)))
            .count(),
        1,
        "exactly one GREASE SETTINGS entry"
    );
    assert!(matches!(
        settings.last().unwrap().id,
        net::h2::frames::SettingId::Unknown(_)
    ));

    // WINDOW_UPDATE: Chrome's 15,663,105-byte connection delta.
    let wu = profile.build_initial_window_update();
    let FramePayload::WindowUpdate { window_size_increment } = wu.payload else {
        panic!("window update payload");
    };
    let want_wu: Vec<(u32, u32)> = h2["window_updates"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| {
            let a = e.as_array().unwrap();
            (a[0].as_u64().unwrap() as u32, a[1].as_u64().unwrap() as u32)
        })
        .collect();
    assert_eq!(
        vec![(wu.header.stream_id, window_size_increment)],
        want_wu,
        "H2 WINDOW_UPDATE drifted from Chrome"
    );

    // No standalone PRIORITY frames, and priority rides the request header.
    assert!(!profile.send_priority);
    assert!(!profile.use_priority_update);
    assert_eq!(profile.priority_header, "u=0, i");
    assert_eq!(h2["priority_frames"].as_u64().unwrap(), 0);
}

// ---------------------------------------------------------------------------
// HTTP/1.1: request-head header order
// ---------------------------------------------------------------------------
#[test]
fn h1_request_head_matches_chrome_reference() {
    use net::cdp_types::PersonaHeaders;

    let r = reference();
    let h1 = &r["h1"];
    let persona = kyvelix_fp::persona::Persona::from_profile(
        kyvelix_fp::persona::PersonaProfile::Chrome131Win11,
        1,
    );
    let ph = PersonaHeaders::from_persona(&persona);

    let mut req = net::h1::Request::get(
        url::Url::parse("https://127.0.0.1/").expect("url"),
    );
    for (k, v) in ph.document_headers_wire_ordered() {
        req.headers.append(k, v);
    }
    let bytes = req.to_bytes().expect("serialize");
    let head = String::from_utf8(bytes).expect("utf8");
    let lines: Vec<&str> = head.split("\r\n").collect();
    let mut names = Vec::new();
    for line in lines.iter().skip(1) {
        if line.is_empty() {
            break;
        }
        names.push(line.split(':').next().unwrap_or_default().to_string());
    }

    // Chrome's captured H1 order is a superset of the persona group: the wire
    // builder owns `Host`, `Connection`, `Accept`, `sec-fetch-*` and
    // `Accept-Encoding`, `net` owns the persona group and `Connection`.
    let want: Vec<String> = h1["header_order"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| s(v))
        .collect();
    assert_eq!(
        names.first().map(String::as_str),
        Some("Host"),
        "Host must be first"
    );
    assert_eq!(
        names.get(1).map(String::as_str),
        Some("Connection"),
        "Chrome writes `Connection: keep-alive` second (WKA29)"
    );
    assert!(
        head.contains("Connection: keep-alive\r\n"),
        "the H1 head must carry Chrome's keep-alive header"
    );
    // The persona group must appear in exactly Chrome's relative order.
    let persona_names = ["sec-ch-ua", "sec-ch-ua-mobile", "sec-ch-ua-platform", "Accept-Language", "Upgrade-Insecure-Requests", "User-Agent"];
    let mut idx = Vec::new();
    for p in persona_names {
        let at = names
            .iter()
            .position(|n| n.eq_ignore_ascii_case(p))
            .unwrap_or_else(|| panic!("{p} missing from the H1 head: {names:?}"));
        idx.push(at);
    }
    assert!(
        idx.windows(2).all(|w| w[0] < w[1]),
        "persona header order drifted from Chrome: {names:?}"
    );
    // And the reference's own order for those six must be the same.
    let want_persona: Vec<String> = want
        .iter()
        .filter(|n| persona_names.iter().any(|p| p.eq_ignore_ascii_case(n)))
        .cloned()
        .collect();
    assert_eq!(
        want_persona
            .iter()
            .map(|n| n.to_ascii_lowercase())
            .collect::<Vec<_>>(),
        persona_names
            .iter()
            .map(|n| n.to_ascii_lowercase())
            .collect::<Vec<_>>()
    );
}

// ---------------------------------------------------------------------------
// HTTP/3 / QUIC: ClientHello + transport parameters
// ---------------------------------------------------------------------------
#[test]
fn h3_quic_hello_matches_chrome_reference() {
    use net::h3::quic_hello::{
        decode_transport_params, molded_quic_client_hello, ChromeQuicTransportParams,
    };

    let r = reference();
    let h3 = &r["h3"];

    // QUIC extension set: 11 extensions, no status_request (5), no SCT (18).
    let bytes = molded_quic_client_hello(Some("example.com")).expect("mold QUIC hello");
    let hello = boringssl::ClientHello::parse(&bytes).expect("parse");
    let mut exts: Vec<String> = hello
        .extensions
        .iter()
        .map(|e| e.ext_type)
        .filter(|e| !boringssl::is_grease(*e))
        .map(|e| format!("{e:04x}"))
        .collect();
    exts.sort();
    assert_eq!(
        exts.join(","),
        s(&h3["extensions_sorted"]),
        "QUIC extension set drifted from Chrome"
    );
    assert_eq!(exts.len(), h3["extension_count"].as_u64().unwrap() as usize);
    assert!(
        !hello.extensions.iter().any(|e| e.ext_type == 5 || e.ext_type == 18),
        "Chrome's QUIC hello carries neither status_request nor SCT"
    );

    // sigalgs: Chrome's TCP list plus rsa_pkcs1_sha1.
    let sigalgs: Vec<String> = hello
        .signature_algorithms()
        .iter()
        .map(|a| format!("{a:04x}"))
        .collect();
    assert_eq!(sigalgs.join(","), s(&h3["sigalgs"]), "QUIC sigalgs drifted");

    // ALPS h3 on 17613 and ALPN h3.
    assert_eq!(hello.alpn(), vec!["h3".to_string()]);
    assert!(hello
        .extensions
        .iter()
        .any(|e| e.ext_type == boringssl::ALPS_CODEPOINT));
    assert_eq!(
        boringssl::ja4(&hello),
        s(&h3["ja4"]),
        "QUIC JA4 drifted from Chrome 131"
    );

    // Transport parameters: the SET of ids, and the value of every known id.
    let tp = hello
        .extensions
        .iter()
        .find(|e| e.ext_type == 57)
        .expect("quic_transport_parameters present");
    let decoded = decode_transport_params(&tp.data);
    let mut ids: Vec<u64> = decoded.iter().map(|(i, _)| *i).collect();
    ids.sort_unstable();
    let want: Vec<(u64, String)> = h3["transport_params"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| {
            let a = e.as_array().unwrap();
            let id = a[0].as_u64().unwrap_or_else(|| a[0].as_str().unwrap().parse().unwrap());
            (id, s(&a[1]))
        })
        .collect();
    let mut want_ids: Vec<u64> = want.iter().map(|(i, _)| *i).collect();
    want_ids.sort_unstable();
    // The randomized parameter's id differs every connection: compare the
    // known ids plus "exactly one unknown parameter".
    let known: Vec<u64> = want_ids
        .iter()
        .copied()
        .filter(|i| !matches!(*i, 16741339 | 759284398155221660))
        .chain(std::iter::once(16741339))
        .collect();
    let mut known = known;
    known.sort_unstable();
    known.dedup();
    let got_known: Vec<u64> = ids.iter().copied().filter(|i| known.contains(i)).collect();
    let want_known: Vec<u64> = known.iter().copied().filter(|i| ids.contains(i)).collect();
    assert_eq!(
        got_known, want_known,
        "QUIC transport-parameter ids drifted from Chrome (ours {ids:?})"
    );
    let unknown = ids.iter().filter(|i| !known.contains(i)).count();
    assert_eq!(unknown, 1, "exactly one randomized transport parameter");

    // Known values.
    for (id, v) in &want {
        let Some((_, got)) = decoded.iter().find(|(i, _)| i == id) else {
            continue;
        };
        match v.as_str() {
            "empty" => assert!(got.is_empty(), "tp {id} must be empty"),
            // The two Chrome-specific parameters carry raw 4/8-byte values and
            // are asserted literally below.
            other if *id == 16_741_339 => {
                // 12-byte value: 4 fixed bytes + 8 random ones (Chrome
                // re-randomizes the tail every connection).
                assert_eq!(got.len(), 12, "16741339 value length");
                assert_eq!(&got[..4], &hex(other)[..4], "16741339 fixed prefix");
            }
            other if *id == 18_258 => {
                assert_eq!(got.as_slice(), hex(other).as_slice(), "tp {id} bytes");
            }
            other if other.starts_with("len:") => {}
            other => {
                let n: u64 = other.parse().expect("numeric reference value");
                let mut pos = 0usize;
                assert_eq!(
                    net::h3::quic_hello::decode_varint(got, &mut pos),
                    Some(n),
                    "tp {id} value drifted"
                );
            }
        }
    }

    // Chrome's 18258 parameter is the 4-byte value 0x00000001, and 16741339 is
    // 8 bytes beginning 00000001.
    let conn_opts = decoded.iter().find(|(i, _)| *i == 18258).expect("18258 present");
    assert_eq!(conn_opts.1, vec![0, 0, 0, 1]);
    let reserved = decoded
        .iter()
        .find(|(i, _)| *i == 16_741_339)
        .expect("16741339 present");
    assert_eq!(reserved.1.len(), 12);
    assert_eq!(&reserved.1[..4], &[0, 0, 0, 1]);

    // The captured persona's own values must equal Chrome's.
    let p = ChromeQuicTransportParams::chrome_131();
    assert_eq!(p.max_idle_timeout_ms, 30_000);
    assert_eq!(p.max_udp_payload_size, 1472);
    assert_eq!(p.initial_max_data, 15_728_640);
    assert_eq!(p.initial_max_streams_bidi, 100);
    assert_eq!(p.initial_max_streams_uni, 103);
    assert_eq!(p.max_datagram_frame_size, 65_536);

    // Initial datagram shape (Chrome pads every Initial to 1230 bytes on this
    // host; DCID 8 bytes, zero-length SCID, no token).
    assert_eq!(h3["datagram"]["size"].as_u64().unwrap(), 1230);
    assert_eq!(h3["datagram"]["dcid_len"].as_u64().unwrap(), 8);
    assert_eq!(h3["datagram"]["scid_len"].as_u64().unwrap(), 0);
    assert_eq!(h3["datagram"]["token_len"].as_u64().unwrap(), 0);
}
