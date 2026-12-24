//! W769A: the ALPS (`application_settings`) extension codepoint must be
//! Chrome's **17513** on every emission path.
//!
//! BoringSSL's `SSL_set_alps_use_new_codepoint(ssl, 1)` selects **17613** (its
//! naming is inverted relative to the wire and the IANA registry), while
//! Chrome 131 sends **17513** — proven by a direct ClientHello capture of the
//! pinned Chrome-for-Testing build (W767A) and by Chrome's published JA4
//! extension hash `02713d6af862` (the 17613 set hashes to `d8a2da3f94cd`).
//! Emitting 17613 changed our JA4 to `…_b6f405a00624` and got the TLS
//! fingerprint soft-blocked below HTTP by Amazon.
//!
//! The TCP path is asserted end-to-end (real `TlsConnector`, captured hello)
//! by `net/tests/ja4_live.rs`; this test pins the constant and the QUIC
//! molding path, which is shared by the H3 hello molder
//! (`quic::mold_quic_client_hello`) and the live BoringSSL QUIC session.

use boringssl::{
    alps_use_new_codepoint_flag, quic::mold_quic_client_hello, ClientHello, ALPS_CODEPOINT,
    BORINGSSL_ALPS_NEW_CODEPOINT, CHROME_131,
};

#[test]
fn alps_codepoint_is_chrome_131s() {
    assert_eq!(ALPS_CODEPOINT, 17513, "Chrome 131 sends ALPS on 17513");
    // The vendored BoringSSL's "new" codepoint, for contrast.
    assert_eq!(BORINGSSL_ALPS_NEW_CODEPOINT, 17613);
    assert_eq!(
        alps_use_new_codepoint_flag(),
        0,
        "the flag must NOT select BoringSSL's 17613"
    );
}

#[test]
fn quic_molded_hello_carries_17513() {
    // Minimal RFC 9000 §18 transport-parameter bytes (id 0x01, length 4); the
    // molder embeds them verbatim in extension 57 and does not parse them.
    let transport_params = vec![0x01u8, 0x04, 0x00, 0x00, 0x00, 0x00];
    let bytes = mold_quic_client_hello(&CHROME_131, Some("example.com"), &transport_params)
        .expect("QUIC ClientHello molding");
    let hello = ClientHello::parse(&bytes).expect("molded hello parses");

    assert_eq!(hello.alpn(), vec!["h3".to_string()]);
    assert!(
        hello.extension(17513).is_some(),
        "ALPS must be emitted on Chrome's 17513 codepoint"
    );
    assert!(
        hello.extension(17613).is_none(),
        "ALPS must never be emitted on BoringSSL's 17613 codepoint"
    );
}
