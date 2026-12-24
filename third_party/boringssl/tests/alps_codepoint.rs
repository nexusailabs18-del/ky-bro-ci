//! W778A: the ALPS (`application_settings`) extension codepoint must be
//! Chrome's **17613** (`0x44cd`) on every emission path.
//!
//! Evidence for 17613 (W778A tie-break, three independent measurements):
//! * W773A raw ClientHello sniffer on Chrome-for-Testing 131.0.6778.204 —
//!   `0x44cd` on 12/12 connections;
//! * W776A, same binary, fresh profile per run — `0x44cd` on 72/72;
//! * W778A live `https://tls.peet.ws/api/all` loaded by that Chrome — the
//!   server echoes `application_settings (17613)` and reports
//!   `ja4 = t13d1516h2_8daaf6152771_d8a2da3f94cd`, identical to the JA4 our own
//!   engine gets while sending 17613.
//!
//! W769A's 17513 (from a contradicted W767A capture) is reverted. JA4 does not
//! exclude ALPS from the extension hash, so the codepoint is visible in the
//! fingerprint: 17513 ⇒ `02713d6af862`, 17613 ⇒ `d8a2da3f94cd`.
//!
//! The TCP path is asserted end-to-end (real `TlsConnector`, captured hello)
//! by `net/tests/ja4_live.rs`; this test pins the constant and the QUIC
//! molding path, which is shared by the H3 hello molder
//! (`quic::mold_quic_client_hello`) and the live BoringSSL QUIC session. Both
//! paths go through `alps_use_new_codepoint_flag()`, so asserting the constant
//! plus the molded hello proves TCP and QUIC agree.

use boringssl::{
    alps_use_new_codepoint_flag, quic::mold_quic_client_hello, ClientHello, ALPS_CODEPOINT,
    BORINGSSL_ALPS_NEW_CODEPOINT, CHROME_131,
};

#[test]
fn alps_codepoint_is_chrome_131s() {
    assert_eq!(ALPS_CODEPOINT, 17613, "Chrome 131 sends ALPS on 17613 (0x44cd)");
    // Chrome 131's codepoint is BoringSSL's "new" one; the flag must select it.
    assert_eq!(BORINGSSL_ALPS_NEW_CODEPOINT, 17613);
    assert_eq!(
        alps_use_new_codepoint_flag(),
        1,
        "the flag must select Chrome's 17613 codepoint"
    );
    // Guardrail (kept from W769A): the derived flag and the constant can never
    // disagree, so the value BoringSSL is told to emit is always the one
    // asserted above.
    assert_eq!(
        ALPS_CODEPOINT,
        if alps_use_new_codepoint_flag() == 1 {
            BORINGSSL_ALPS_NEW_CODEPOINT
        } else {
            17513
        }
    );
}

#[test]
fn quic_molded_hello_carries_17613() {
    // Minimal RFC 9000 §18 transport-parameter bytes (id 0x01, length 4); the
    // molder embeds them verbatim in extension 57 and does not parse them.
    let transport_params = vec![0x01u8, 0x04, 0x00, 0x00, 0x00, 0x00];
    let bytes = mold_quic_client_hello(&CHROME_131, Some("example.com"), &transport_params)
        .expect("QUIC ClientHello molding");
    let hello = ClientHello::parse(&bytes).expect("molded hello parses");

    assert_eq!(hello.alpn(), vec!["h3".to_string()]);
    let alps = hello
        .extension(17613)
        .expect("ALPS must be emitted on Chrome's 17613 codepoint");
    assert_eq!(
        alps.data,
        vec![0x00, 0x03, 0x02, b'h', b'3'],
        "ALPS body must be Chrome's h3 settings list"
    );
    assert!(
        hello.extension(17513).is_none(),
        "ALPS must never be emitted on the pre-Chrome-131 17513 codepoint"
    );
    // QUIC and TCP must agree: both drive the same derived flag.
    assert_eq!(hello.extensions.iter().filter(|e| e.ext_type == ALPS_CODEPOINT).count(), 1);
}
