//! QUIC-mode TLS: mold the QUIC CRYPTO-frame ClientHello to the Chrome persona.
//!
//! BoringSSL has a first-class QUIC API (`SSL_set_quic_method`,
//! `SSL_set_quic_transport_params`, `SSL_provide_quic_data`, …). Unlike the TCP
//! path, the ClientHello is NOT sent as a TLS record: `SSL_do_handshake` hands
//! the raw handshake flight to the `add_handshake_data` hook, and the QUIC
//! implementation carries it in CRYPTO frames. This module drives that API once
//! to **capture the exact ClientHello bytes** a QUIC stack would put in the first
//! CRYPTO frame — the same molding the TCP path applies, but with:
//!
//! * TLS 1.3 only (`min = max = TLS1_3_VERSION`; RFC 9001 §4.2 — QUIC forbids
//!   older versions, and Chrome's QUIC hello offers only 1301/1302/1303),
//! * **no GREASE** (a live capture of Chrome-for-Testing 131.0.6778.33 shows the
//!   QUIC hello carries no GREASE cipher/extension, unlike the TCP hello),
//! * ALPN `h3` only,
//! * ALPS for `h3` on [`crate::ALPS_CODEPOINT`] — Chrome's **17613** (0x44cd)
//!   (see the constant's docs),
//! * the caller-supplied serialized QUIC transport parameters in extension 57
//!   (`quic_transport_parameters`).
//!
//! This is the "capture/mold the QUIC CRYPTO" half of the w81b task: the bytes
//! returned here are what goes into the first CRYPTO frame of a QUIC Initial.

use std::cell::RefCell;
use std::ffi::{c_int, c_uchar, CString};
use std::ptr;

use crate::{
    Ssl, SslCipher, SslCtx, TLS1_3_VERSION, TlsPersona, c_string, cert_decompress_brotli, encode_alpn,
    SSL_CTX_add_cert_compression_alg, SSL_CTX_free, SSL_CTX_new, SSL_CTX_set1_groups_list,
    SSL_CTX_set1_sigalgs_list, SSL_CTX_set_alpn_protos, SSL_CTX_set_cipher_list,
    SSL_CTX_set_grease_enabled, SSL_CTX_set_max_proto_version, SSL_CTX_set_min_proto_version,
    SSL_CTX_set_permute_extensions, SSL_CTX_enable_ocsp_stapling,
    SSL_CTX_enable_signed_cert_timestamps, SSL_add_application_settings,
    SSL_free, SSL_get_error, SSL_new, SSL_set_enable_ech_grease,
    SSL_set_alps_use_new_codepoint, SSL_set_tlsext_host_name,
};

// QUIC API — not declared in lib.rs (the TCP path never uses it). The vendored
// archives export them with the `kyv_bsl_` prefix (see build.rs).
extern "C" {
    #[link_name = "kyv_bsl_SSL_do_handshake"]
    fn SSL_do_handshake(ssl: *mut Ssl) -> c_int;
    #[link_name = "kyv_bsl_SSL_set_connect_state"]
    fn SSL_set_connect_state(ssl: *mut Ssl);
    #[link_name = "kyv_bsl_SSL_set_alpn_protos"]
    fn SSL_set_alpn_protos(ssl: *mut Ssl, protos: *const c_uchar, protos_len: usize) -> c_int;
    #[link_name = "kyv_bsl_SSL_set_quic_method"]
    fn SSL_set_quic_method(ssl: *mut Ssl, method: *const SslQuicMethod) -> c_int;
    #[link_name = "kyv_bsl_SSL_set_quic_transport_params"]
    fn SSL_set_quic_transport_params(ssl: *mut Ssl, params: *const c_uchar, params_len: usize) -> c_int;
}

/// `enum ssl_encryption_level_t` (`ssl_encryption_initial`).
const SSL_ENCRYPTION_INITIAL: c_int = 0;

/// `ssl_quic_method_st` (`SSL_QUIC_METHOD`) — the QUIC hooks (ssl.h).
///
/// `pub(crate)`: the live BoringSSL-backed session (`quic_session`) installs a
/// second static instance of this same vtable whose hooks carry real key
/// material; the one below only captures the hello flight.
#[repr(C)]
pub(crate) struct SslQuicMethod {
    pub(crate) set_read_secret: Option<
        unsafe extern "C" fn(*mut Ssl, c_int, *const SslCipher, *const c_uchar, usize) -> c_int,
    >,
    pub(crate) set_write_secret: Option<
        unsafe extern "C" fn(*mut Ssl, c_int, *const SslCipher, *const c_uchar, usize) -> c_int,
    >,
    pub(crate) add_handshake_data:
        Option<unsafe extern "C" fn(*mut Ssl, c_int, *const c_uchar, usize) -> c_int>,
    pub(crate) flush_flight: Option<unsafe extern "C" fn(*mut Ssl) -> c_int>,
    pub(crate) send_alert: Option<unsafe extern "C" fn(*mut Ssl, c_int, c_uchar) -> c_int>,
}

thread_local! {
    /// Captured handshake flight: (encryption level, bytes).
    static QUIC_FLIGHT: RefCell<Vec<(c_int, Vec<u8>)>> = const { RefCell::new(Vec::new()) };
}

unsafe extern "C" fn quic_set_read_secret(
    _ssl: *mut Ssl,
    _level: c_int,
    _cipher: *const SslCipher,
    _secret: *const c_uchar,
    _secret_len: usize,
) -> c_int {
    // Key material is owned by the QUIC stack in a full integration; for
    // hello molding we only need the flight bytes.
    1
}

unsafe extern "C" fn quic_set_write_secret(
    _ssl: *mut Ssl,
    _level: c_int,
    _cipher: *const SslCipher,
    _secret: *const c_uchar,
    _secret_len: usize,
) -> c_int {
    1
}

unsafe extern "C" fn quic_add_handshake_data(
    _ssl: *mut Ssl,
    level: c_int,
    data: *const c_uchar,
    len: usize,
) -> c_int {
    if data.is_null() || len == 0 {
        return 0;
    }
    // SAFETY: BoringSSL passes a valid `len`-byte buffer.
    let bytes = unsafe { std::slice::from_raw_parts(data, len) }.to_vec();
    QUIC_FLIGHT.with(|f| f.borrow_mut().push((level, bytes)));
    1
}

unsafe extern "C" fn quic_flush_flight(_ssl: *mut Ssl) -> c_int {
    1
}

unsafe extern "C" fn quic_send_alert(_ssl: *mut Ssl, _level: c_int, _alert: c_uchar) -> c_int {
    1
}

/// The QUIC method vtable is made of plain `extern "C"` fns, so a single static
/// instance is valid for every context.
static QUIC_METHOD: SslQuicMethod = SslQuicMethod {
    set_read_secret: Some(quic_set_read_secret),
    set_write_secret: Some(quic_set_write_secret),
    add_handshake_data: Some(quic_add_handshake_data),
    flush_flight: Some(quic_flush_flight),
    send_alert: Some(quic_send_alert),
};

/// Build a QUIC-mode client `SSL_CTX` molded to `persona`.
///
/// Differences from the TCP [`crate::Context`]: TLS 1.3 only, GREASE off,
/// ALPN forced to `h3`, ALPS on `h3`.
pub(crate) unsafe fn quic_ctx(persona: &TlsPersona) -> Result<*mut SslCtx, String> {
    // SAFETY: `TLS_client_method` returns a static method table.
    let raw = unsafe { SSL_CTX_new(crate::TLS_client_method()) };
    if raw.is_null() {
        return Err("SSL_CTX_new failed".to_string());
    }
    // SAFETY: `raw` is a live SSL_CTX for the duration of these calls.
    unsafe {
        // QUIC mandates TLS 1.3 (RFC 9001 §4.2); Chrome's QUIC hello offers
        // only the three TLS 1.3 suites.
        if SSL_CTX_set_min_proto_version(raw, TLS1_3_VERSION) != 1
            || SSL_CTX_set_max_proto_version(raw, TLS1_3_VERSION) != 1
        {
            return Err("BoringSSL: could not pin TLS 1.3 for QUIC".to_string());
        }
        // Chrome's QUIC ClientHello carries no GREASE values (live capture,
        // Chrome-for-Testing 131.0.6778.33).
        SSL_CTX_set_grease_enabled(raw, 0);
        // KYVELIX-WKA33: Chrome permutes the QUIC ClientHello's extension order
        // per connection too — the same `permute_extensions` config drives the
        // QUIC-mode handshake (handshake_client.cc calls
        // `ssl_setup_extension_permutation` for both methods). Chrome's QUIC
        // hello carries no GREASE, so only the order of the 11 real
        // extensions varies.
        SSL_CTX_set_permute_extensions(raw, c_int::from(persona.permute_extensions));
        let ciphers = c_string(persona.cipher_list)?;
        if SSL_CTX_set_cipher_list(raw, ciphers.as_ptr()) != 1 {
            return Err("BoringSSL: could not set cipher list".to_string());
        }
        let groups = c_string(persona.groups)?;
        if SSL_CTX_set1_groups_list(raw, groups.as_ptr()) != 1 {
            return Err("BoringSSL: could not set groups list".to_string());
        }
        // KYVELIX-WKA29: Chrome 131's QUIC hello appends `rsa_pkcs1_sha1`
        // (0x0201) after the eight TCP sigalgs — measured on the wire from
        // Chrome-for-Testing 131.0.6778.204 (capture:
        // crates/net/tests/identity/reference/chrome-h3.json,
        // `signature_algorithms = 0403,0804,0401,0503,0805,0501,0806,0601,0201`).
        // QUIC-only: the TCP hello does not carry it.
        let sigalgs = c_string(&format!("{}:rsa_pkcs1_sha1", persona.sigalgs))?;
        if SSL_CTX_set1_sigalgs_list(raw, sigalgs.as_ptr()) != 1 {
            return Err("BoringSSL: could not set sigalgs list".to_string());
        }
        // QUIC always negotiates ALPN h3.
        let alpn = encode_alpn(&["h3"])?;
        if SSL_CTX_set_alpn_protos(raw, alpn.as_ptr(), alpn.len()) != 0 {
            return Err("BoringSSL: could not set ALPN h3".to_string());
        }
        // KYVELIX-WKA29: Chrome's QUIC hello carries NEITHER `status_request`
        // (0x0005) nor `signed_certificate_timestamp` (0x0012), even though its
        // TCP hello carries both — Chrome requests neither over QUIC. The
        // capture shows 11 extensions for the QUIC hello vs 16 for TCP, and the
        // extra pair was the only structural difference (JA4 `a` field 13 vs
        // 11). The persona's `ocsp_stapling` / `sct` flags stay authoritative
        // for the TCP hello (see `Context::new`), so they are simply not
        // applied here.
        for alg in persona.cert_compression {
            if SSL_CTX_add_cert_compression_alg(
                raw,
                *alg,
                // Client-only: we never compress a certificate.
                ptr::null(),
                cert_decompress_brotli as *const std::ffi::c_void,
            ) != 1
            {
                return Err("BoringSSL: could not add cert compression alg".to_string());
            }
        }
    }
    Ok(raw)
}

/// Per-`SSL` QUIC-mode setup shared by the hello molder and the live
/// BoringSSL-backed QUIC session (`quic_session`): SNI (DNS names only —
/// Chrome sends no `server_name` for bare IP literals), ALPN `h3` on the SSL
/// itself, ECH GREASE, and ALPS for `h3` on [`crate::ALPS_CODEPOINT`] (17613,
/// the codepoint Chrome 131 sends).
///
/// The caller must have already installed the QUIC method and the transport
/// parameters on `ssl`.
pub(crate) unsafe fn setup_quic_ssl_extras(
    ssl: *mut Ssl,
    persona: &TlsPersona,
    server_name: Option<&str>,
) -> Result<(), String> {
    // SAFETY: `ssl` is a live SSL for the duration of this function.
    unsafe {
        if let Some(name) = server_name {
            // Chrome sends SNI only for DNS names, not IP literals.
            if name.parse::<std::net::IpAddr>().is_err() {
                let host: CString = c_string(name)?;
                if SSL_set_tlsext_host_name(ssl, host.as_ptr()) != 1 {
                    return Err("SSL_set_tlsext_host_name failed".to_string());
                }
            }
        }
        // ALPN h3 on the SSL itself (overrides the ctx list; QUIC is always h3).
        let alpn = encode_alpn(&["h3"])?;
        if SSL_set_alpn_protos(ssl, alpn.as_ptr(), alpn.len()) != 0 {
            return Err("SSL_set_alpn_protos failed".to_string());
        }
        if persona.ech_grease {
            SSL_set_enable_ech_grease(ssl, 1);
        }
        if persona.alps {
            // Chrome 131 sends ALPS on 17613 for h3 too; the flag is derived
            // from ALPS_CODEPOINT so it can never disagree with the constant.
            SSL_set_alps_use_new_codepoint(ssl, crate::alps_use_new_codepoint_flag());
            for proto in ["h3"] {
                let p = c_string(proto)?;
                if SSL_add_application_settings(
                    ssl,
                    p.as_ptr().cast::<c_uchar>(),
                    p.as_bytes().len(),
                    ptr::null(),
                    0,
                ) != 1
                {
                    return Err("SSL_add_application_settings failed".to_string());
                }
            }
        }
    }
    Ok(())
}

/// Mold the QUIC CRYPTO-frame ClientHello to `persona` and return its bytes.
///
/// `transport_params` are the **serialized** QUIC transport parameters
/// (RFC 9000 §18 wire format: varint id, varint length, value) that go into the
/// `quic_transport_parameters` extension (57). `server_name` is the SNI value;
/// `None` sends no `server_name` extension (bare IP literal).
///
/// The returned bytes are the raw TLS handshake message(s) of the initial
/// encryption level — exactly what a QUIC stack places in the first CRYPTO
/// frame of the first Initial packet.
pub fn mold_quic_client_hello(
    persona: &TlsPersona,
    server_name: Option<&str>,
    transport_params: &[u8],
) -> Result<Vec<u8>, String> {
    // SAFETY: `quic_ctx` returns a live SSL_CTX; freed on all paths below.
    let ctx = unsafe { quic_ctx(persona) }?;
    struct CtxGuard(*mut SslCtx);
    impl Drop for CtxGuard {
        fn drop(&mut self) {
            // SAFETY: the ctx came from SSL_CTX_new and is not used afterwards.
            unsafe { SSL_CTX_free(self.0) }
        }
    }
    let _guard = CtxGuard(ctx);

    QUIC_FLIGHT.with(|f| f.borrow_mut().clear());

    // SAFETY: `ctx` is live; `SSL_new` returns a fresh SSL.
    let ssl = unsafe { SSL_new(ctx) };
    if ssl.is_null() {
        return Err("SSL_new failed".to_string());
    }
    // SAFETY: `ssl` is live for the duration of this function.
    unsafe {
        if SSL_set_quic_method(ssl, &QUIC_METHOD) != 1 {
            SSL_free(ssl);
            return Err("SSL_set_quic_method failed".to_string());
        }
        if SSL_set_quic_transport_params(ssl, transport_params.as_ptr(), transport_params.len()) != 1 {
            SSL_free(ssl);
            return Err("SSL_set_quic_transport_params failed".to_string());
        }
        if let Err(e) = setup_quic_ssl_extras(ssl, persona, server_name) {
            SSL_free(ssl);
            return Err(e);
        }
        // Client mode (required even in QUIC mode: CONNECTION_TYPE_NOT_SET
        // otherwise), then drive one handshake step: emits the ClientHello
        // flight through `add_handshake_data` at the initial encryption level.
        SSL_set_connect_state(ssl);
        let _ = SSL_do_handshake(ssl);
        let err = SSL_get_error(ssl, -1);
        let flight = QUIC_FLIGHT.with(|f| std::mem::take(&mut *f.borrow_mut()));
        SSL_free(ssl);
        let initial: Vec<u8> = flight
            .into_iter()
            .filter(|(level, _)| *level == SSL_ENCRYPTION_INITIAL)
            .flat_map(|(_, bytes)| bytes)
            .collect();
        if initial.is_empty() {
            return Err(format!(
                "QUIC handshake produced no initial flight (SSL_get_error={err}): {}",
                crate::last_error_string()
            ));
        }
        Ok(initial)
    }
}
