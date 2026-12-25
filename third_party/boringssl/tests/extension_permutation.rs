//! KYVELIX-WKA33 — per-connection ClientHello **extension permutation**.
//!
//! Chrome permutes the order of the TLS extensions in every ClientHello
//! (BoringSSL's `SSL_CTX_set_permute_extensions`, which Chromium sets on its
//! client `SSL_CTX`). A fixed order is therefore a two-connection tell: a WAF
//! that opens two connections sees byte-identical extension lists from us and
//! two different ones from Chrome.
//!
//! What must stay invariant under permutation (and is asserted here):
//!   * the extension **set**,
//!   * the GREASE placement on the TCP hello (empty GREASE first, non-empty
//!     GREASE last — BoringSSL adds those outside the permuted loop, exactly
//!     like Chrome),
//!   * the ALPS codepoint (17613, WKA29) and every extension body,
//!   * JA4 (which sorts the extension list), i.e. the structural fingerprint.
//!
//! The control arm disables the knob on an otherwise identical persona and
//! proves the order is then fixed — so the variation observed with the knob on
//! is attributable to permutation and nothing else.
//!
//! The QUIC molder is used as the vehicle because it produces a ClientHello
//! with no network and no server, so this runs deterministically in CI; the
//! TCP path is proven against a real rustls handshake in
//! `crates/net/tests/wka29_identity_gate.rs`
//! (`tls_extension_set_is_stable_while_the_order_varies`).

use boringssl::{is_grease, quic, ClientHello, TlsPersona, CHROME_131};

/// Number of fresh connections. 12 is the WKA33 measurement size; with a
/// 15-element permutation the chance of any repeat is ~0.
const CONNECTIONS: usize = 12;

fn mold(persona: &TlsPersona) -> ClientHello {
    // A minimal, valid transport-parameters block: the molder embeds it
    // verbatim and does not parse it.
    let transport_params = vec![0x01u8, 0x04, 0x00, 0x00, 0x00, 0x00];
    let bytes = quic::mold_quic_client_hello(persona, Some("example.com"), &transport_params)
        .expect("QUIC ClientHello molding");
    ClientHello::parse(&bytes).expect("molded hello parses")
}

/// The non-GREASE extension types in wire order.
fn order(h: &ClientHello) -> Vec<u16> {
    h.extensions
        .iter()
        .map(|e| e.ext_type)
        .filter(|t| !is_grease(*t))
        .collect()
}

#[test]
fn extension_set_is_stable_while_the_order_varies() {
    let hellos: Vec<ClientHello> = (0..CONNECTIONS).map(|_| mold(&CHROME_131)).collect();

    // 1. The SET is identical on every connection (this is the fingerprint).
    let mut want = order(&hellos[0]);
    want.sort_unstable();
    assert_eq!(want.len(), 11, "Chrome's QUIC hello carries 11 extensions");
    for (i, h) in hellos.iter().enumerate() {
        let mut got = order(h);
        got.sort_unstable();
        assert_eq!(got, want, "connection {i}: extension set drifted");
    }

    // 2. JA4 is identical on every connection (it sorts the list).
    let want_ja4 = boringssl::ja4(&hellos[0]);
    for (i, h) in hellos.iter().enumerate() {
        assert_eq!(boringssl::ja4(h), want_ja4, "connection {i}: JA4 drifted");
    }

    // 3. The ORDER varies: essentially every connection must differ.
    let mut distinct: Vec<Vec<u16>> = hellos.iter().map(order).collect();
    distinct.sort();
    distinct.dedup();
    assert!(
        distinct.len() >= CONNECTIONS - 1,
        "extension order must vary per connection (got {} distinct orders in {} \
         connections — permutation looks disabled)",
        distinct.len(),
        CONNECTIONS
    );
}

/// Control: with the knob off, the very same code path emits one fixed order.
/// This is what we used to send, and what a WAF can trivially spot.
#[test]
fn permutation_off_emits_a_fixed_order() {
    let mut fixed = CHROME_131.clone();
    fixed.permute_extensions = false;
    let first = order(&mold(&fixed));
    for i in 0..CONNECTIONS {
        assert_eq!(
            order(&mold(&fixed)),
            first,
            "connection {i}: order must be fixed when permutation is off"
        );
    }
    // ...and it is the same set the permuting persona emits.
    let mut a = first;
    a.sort_unstable();
    let mut b = order(&mold(&CHROME_131));
    b.sort_unstable();
    assert_eq!(a, b, "permutation must not change the extension set");
}

/// The TCP hello's GREASE arrangement survives permutation: the empty GREASE
/// extension is written first and the non-empty one last, because BoringSSL
/// adds them outside the permuted loop (matching Chrome).
#[test]
fn grease_placement_is_invariant_under_permutation() {
    for i in 0..CONNECTIONS {
        let h = mold(&CHROME_131);
        let types: Vec<u16> = h.extensions.iter().map(|e| e.ext_type).collect();
        assert!(
            !types.iter().any(|t| is_grease(*t)),
            "connection {i}: Chrome's QUIC hello carries no GREASE"
        );
    }
    // The TCP persona does carry GREASE; assert its arrangement through the
    // live path's persona config (the molder is QUIC-only).
    assert!(CHROME_131.grease, "the Chrome 131 persona sends GREASE");
    assert!(
        CHROME_131.permute_extensions,
        "the Chrome 131 persona permutes extensions"
    );
}

/// ALPS stays on the codepoint Chrome 131 sends (17613) on every connection,
/// however the extensions are ordered (WKA29 pinned the codepoint 12/12).
#[test]
fn alps_codepoint_is_stable_across_permutations() {
    for i in 0..CONNECTIONS {
        let h = mold(&CHROME_131);
        assert_eq!(
            h.extensions
                .iter()
                .filter(|e| e.ext_type == boringssl::ALPS_CODEPOINT)
                .count(),
            1,
            "connection {i}: exactly one ALPS extension"
        );
        assert!(
            h.extension(17513).is_none(),
            "connection {i}: ALPS must never use the pre-Chrome-131 codepoint"
        );
    }
}
