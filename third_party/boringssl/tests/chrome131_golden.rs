//! Golden fixture: a **real** ClientHello captured from the pinned
//! Chrome-for-Testing build (`Google Chrome for Testing 131.0.6778.33`,
//! `--headless=new`, navigating to `https://127.0.0.1:9443/`), sniffed by a raw
//! TCP listener before any TLS parsing.
//!
//! The bytes live in `src/golden.rs` (single source of truth, shared with the
//! live diff tooling in `crates/net/examples/hello_capture.rs`); this file is
//! the regression fixture for the fingerprint math (the JA3/JA4 values below
//! were produced by the FoxIO reference implementation, `python/ja4.py`).

use boringssl::{
    chrome131_golden_hello, ja3, ja4, CHROME_131_JA3_MD5, CHROME_131_JA3_STRING, CHROME_131_JA4,
};

#[test]
fn chrome131_fixture_structure() {
    let hello = chrome131_golden_hello();
    assert_eq!(hello.client_version, 0x0303);
    assert_eq!(hello.session_id.len(), 32);

    // GREASE cipher first, then the 15 real suites in Chrome's wire order.
    assert_eq!(
        hello.cipher_suites,
        vec![
            0x4a4a, 0x1301, 0x1302, 0x1303, 0xc02b, 0xc02f, 0xc02c, 0xc030, 0xcca9, 0xcca8,
            0xc013, 0xc014, 0x009c, 0x009d, 0x002f, 0x0035,
        ]
    );

    // 17 extensions, two of them GREASE. Chrome randomizes this order per
    // connection (chromestatus 5124606246518784), so only the *set* is stable.
    assert_eq!(hello.extensions.len(), 17);
    assert_eq!(hello.supported_groups(), vec![0x4a4a, 0x11ec, 0x001d, 0x0017, 0x0018]);
    assert_eq!(
        hello.signature_algorithms(),
        vec![0x0403, 0x0804, 0x0401, 0x0503, 0x0805, 0x0501, 0x0806, 0x0601]
    );
    assert_eq!(hello.alpn(), vec!["h2", "http/1.1"]);
    assert_eq!(hello.supported_versions(), vec![0x3a3a, 0x0304, 0x0303]);
    assert_eq!(hello.key_share_groups(), vec![0x4a4a, 0x11ec, 0x001d]);
    assert_eq!(hello.psk_key_exchange_modes(), vec![1]);
    assert_eq!(hello.cert_compression_algorithms(), vec![0, 2]);
    assert_eq!(hello.ec_point_formats(), vec![0]);
    assert!(hello.server_names().is_empty());
    // ALPS on the codepoint Chrome 131 actually sends (17613 / 0x44cd) — the
    // pristine capture value, restored by W778A after W769A's bad "correction"
    // to 17513 — and an ECH GREASE extension.
    assert!(hello.extension(17613).is_some());
    assert!(hello.extension(17513).is_none());
    // The fixture and the emission constant must agree, or our JA4 could not
    // match Chrome's.
    assert_eq!(
        hello
            .extensions
            .iter()
            .filter(|e| e.ext_type == boringssl::ALPS_CODEPOINT)
            .count(),
        1,
        "golden capture must carry ALPS on the codepoint we emit"
    );
    assert!(hello.extension(65037).is_some());
}

#[test]
fn chrome131_ja3_matches_reference() {
    let (string, md5) = ja3(&chrome131_golden_hello());
    assert_eq!(string, CHROME_131_JA3_STRING);
    assert_eq!(md5, CHROME_131_JA3_MD5);
}

#[test]
fn chrome131_ja4_matches_reference() {
    // JA4 sorts both lists, so it is stable across Chrome's per-connection
    // extension permutation — this is the value the M4 gate must assert.
    assert_eq!(ja4(&chrome131_golden_hello()), CHROME_131_JA4);
}

#[test]
fn ja4_is_stable_under_extension_permutation() {
    let hello = chrome131_golden_hello();
    let mut shuffled = hello.clone();
    shuffled.extensions.reverse();
    assert_eq!(ja4(&hello), ja4(&shuffled));
    // JA3 is order-sensitive by construction and therefore is *not* stable for
    // Chrome 131 — the prototype asserts JA3 component equality instead.
    assert_ne!(ja3(&hello).1, ja3(&shuffled).1);
}
