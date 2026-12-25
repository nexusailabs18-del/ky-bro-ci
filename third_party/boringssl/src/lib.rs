//! Vendored BoringSSL bindings + ClientHello/JA3/JA4 tooling.
//!
//! Prototype-only: see `PATCHES.md` for the vendoring diff and
//! `crates/net/examples/ja3_prototype.rs` for the end-to-end mold + assert.

mod clienthello;
mod fingerprint;
mod golden;
pub mod quic;
/// Full BoringSSL-backed quinn `Session` glue (QUIC-mode `SSL` + hooks,
/// ring AEAD packet keys, AES-ECB/ChaCha20 header protection, RFC 9001
/// initial keys / retry tag / HKDF). Only built with the `quinn-glue`
/// feature (opted into by `net`'s own `quinn-glue` feature).
#[cfg(feature = "quinn-glue")]
pub mod quic_session;

pub use clienthello::{ClientHello, Extension};
pub use fingerprint::{ja3, ja4, md5, md5_hex};
pub use golden::{
    chrome131_golden_bytes, chrome131_golden_hello, hex_decode, hex_encode,
    CHROME_131_CLIENT_HELLO_HEX, CHROME_131_JA3_MD5, CHROME_131_JA3_STRING, CHROME_131_JA4,
    CHROME_131_JA4_WITH_SNI,
};

use std::ffi::{c_char, c_int, c_long, c_uchar, c_uint, c_ulong, c_void, CStr, CString};
use std::net::TcpStream;
use std::ptr;

// ---------------------------------------------------------------------------
// Opaque types
// ---------------------------------------------------------------------------

/// `SSL_CTX` — connection factory holding the molded ClientHello policy.
pub enum SslCtx {}
/// `SSL` — one TLS connection.
pub enum Ssl {}
/// `SSL_METHOD` — protocol method vtable (`TLS_client_method`).
pub enum SslMethod {}
/// `SSL_CIPHER` — a negotiated cipher suite.
pub enum SslCipher {}
/// `SSL_SESSION` — a resumable TLS session (refcounted, opaque).
pub enum SslSession {}
/// `CRYPTO_BUFFER` — a reference-counted byte buffer (decompressed certs).
pub enum CryptoBuffer {}
/// `CRYPTO_EX_DATA` — the ex_data stack backing `SSL_get_ex_data`.
pub enum CryptoExData {}

/// `TLS1_2_VERSION` (0x0303) — legacy ClientHello version we advertise.
pub const TLS1_2_VERSION: u16 = 0x0303;
/// `TLS1_3_VERSION` (0x0304).
pub const TLS1_3_VERSION: u16 = 0x0304;
/// `SSL_VERIFY_NONE`.
pub const SSL_VERIFY_NONE: c_int = 0x00;
/// `SSL_VERIFY_PEER` — verify the peer's certificate; errors are fatal.
pub const SSL_VERIFY_PEER: c_int = 0x01;
/// `compress_certificate` algorithm id for brotli (RFC 8874).
pub const TLSEXT_CERT_COMPRESSION_BROTLI: u16 = 2;

// ---------------------------------------------------------------------------
// Session-resumption constants (W138A)
// ---------------------------------------------------------------------------

/// `SSL_SESS_CACHE_CLIENT` — client session-cache mode bit.
///
/// BoringSSL **never** uses an internal cache on a client (see
/// `ssl_update_cache`: "Clients never use the internal session cache"), so this
/// bit only *enables the new-session callback*. A client that wants resumption
/// must set this bit, install a `SSL_CTX_sess_set_new_cb` callback, and offer
/// the harvested session back with `SSL_set_session` on the next connection.
pub const SSL_SESS_CACHE_CLIENT: c_int = 0x0001;
/// `SSL_SESS_CACHE_SERVER` — server session-cache mode bit (unused here).
pub const SSL_SESS_CACHE_SERVER: c_int = 0x0002;
/// `SSL_SESS_CACHE_BOTH` — both client and server bits.
pub const SSL_SESS_CACHE_BOTH: c_int = SSL_SESS_CACHE_CLIENT | SSL_SESS_CACHE_SERVER;
/// `SSL_MAX_SID_CTX_LENGTH` — max length of a session-id context.
pub const SSL_MAX_SID_CTX_LENGTH: usize = 32;
/// `TLSEXT_NAMETYPE_host_name` — the `SSL_get_servername` selector for SNI.
pub const TLSEXT_NAMETYPE_HOST_NAME: c_int = 0;

/// `SSL_DEFAULT_SESSION_TIMEOUT` (2 h) — TLS 1.2 session lifetime.
pub const SSL_DEFAULT_SESSION_TIMEOUT: u32 = 2 * 60 * 60;
/// `SSL_DEFAULT_SESSION_PSK_DHE_TIMEOUT` (2 days) — TLS 1.3 PSK lifetime.
pub const SSL_DEFAULT_SESSION_PSK_DHE_TIMEOUT: u32 = 2 * 24 * 60 * 60;

/// `new_session_cb` signature: `int (*)(SSL *ssl, SSL_SESSION *session)`.
///
/// Returns one when the callee took ownership of the reference it was handed
/// (equivalent to `SSL_SESSION_up_ref` + return zero), zero otherwise.
pub type NewSessionFn = unsafe extern "C" fn(*mut Ssl, *mut SslSession) -> c_int;

/// `CRYPTO_EX_free` signature (see `include/openssl/ex_data.h`).
type CryptoExFreeFn = unsafe extern "C" fn(
    *mut c_void,
    *mut c_void,
    *mut CryptoExData,
    c_int,
    c_long,
    *mut c_void,
);

/// `SSL_ERROR_WANT_READ` — the operation would block waiting for read.
const SSL_ERROR_WANT_READ: c_int = 2;
/// `SSL_ERROR_WANT_WRITE` — the operation would block waiting for write.
const SSL_ERROR_WANT_WRITE: c_int = 3;
/// `SSL_ERROR_SYSCALL` — a local I/O error occurred.
const SSL_ERROR_SYSCALL: c_int = 5;
/// `SSL_ERROR_ZERO_RETURN` — the peer closed the connection cleanly.
const SSL_ERROR_ZERO_RETURN: c_int = 6;

/// `enum ssl_verify_result_t` (`ssl_verify_ok` is 0).
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SslVerifyResult {
    Ok = 0,
    Invalid = 1,
    Retry = 2,
}

// The build script prefixes every global symbol in the vendored archives with
// `kyv_bsl_` (objcopy --redefine-syms) so they can never collide with — or
// satisfy — the system OpenSSL linked into the same binaries. Each FFI
// declaration below therefore carries an explicit `link_name`.
extern "C" {
    #[link_name = "kyv_bsl_SSL_CTX_new"]
    fn SSL_CTX_new(method: *const SslMethod) -> *mut SslCtx;
    #[link_name = "kyv_bsl_SSL_CTX_free"]
    fn SSL_CTX_free(ctx: *mut SslCtx);
    #[link_name = "kyv_bsl_TLS_client_method"]
    fn TLS_client_method() -> *const SslMethod;

    #[link_name = "kyv_bsl_SSL_CTX_set_min_proto_version"]

    fn SSL_CTX_set_min_proto_version(ctx: *mut SslCtx, version: u16) -> c_int;
    #[link_name = "kyv_bsl_SSL_CTX_set_max_proto_version"]
    fn SSL_CTX_set_max_proto_version(ctx: *mut SslCtx, version: u16) -> c_int;
    #[link_name = "kyv_bsl_SSL_CTX_set_grease_enabled"]
    fn SSL_CTX_set_grease_enabled(ctx: *mut SslCtx, enabled: c_int);
    // KYVELIX-WKA33: per-connection ClientHello extension permutation — the
    // same knob Chromium sets on its client `SSL_CTX`.
    #[link_name = "kyv_bsl_SSL_CTX_set_permute_extensions"]
    fn SSL_CTX_set_permute_extensions(ctx: *mut SslCtx, enabled: c_int);
    #[link_name = "kyv_bsl_SSL_CTX_set_cipher_list"]
    fn SSL_CTX_set_cipher_list(ctx: *mut SslCtx, str: *const c_char) -> c_int;
    #[link_name = "kyv_bsl_SSL_CTX_set1_groups_list"]
    fn SSL_CTX_set1_groups_list(ctx: *mut SslCtx, groups: *const c_char) -> c_int;
    #[link_name = "kyv_bsl_SSL_CTX_set1_sigalgs_list"]
    fn SSL_CTX_set1_sigalgs_list(ctx: *mut SslCtx, str: *const c_char) -> c_int;
    #[link_name = "kyv_bsl_SSL_CTX_set_alpn_protos"]
    fn SSL_CTX_set_alpn_protos(
        ctx: *mut SslCtx,
        protos: *const c_uchar,
        protos_len: usize,
    ) -> c_int;
    #[link_name = "kyv_bsl_SSL_CTX_enable_ocsp_stapling"]
    fn SSL_CTX_enable_ocsp_stapling(ctx: *mut SslCtx);
    #[link_name = "kyv_bsl_SSL_CTX_enable_signed_cert_timestamps"]
    fn SSL_CTX_enable_signed_cert_timestamps(ctx: *mut SslCtx);
    #[link_name = "kyv_bsl_SSL_CTX_add_cert_compression_alg"]
    fn SSL_CTX_add_cert_compression_alg(
        ctx: *mut SslCtx,
        alg_id: u16,
        compress: *const c_void,
        decompress: *const c_void,
    ) -> c_int;

    #[link_name = "kyv_bsl_SSL_CTX_set_custom_verify"]

    fn SSL_CTX_set_custom_verify(
        ctx: *mut SslCtx,
        mode: c_int,
        callback: Option<unsafe extern "C" fn(*mut Ssl, *mut u8) -> SslVerifyResult>,
    );
    #[link_name = "kyv_bsl_SSL_CTX_set_msg_callback"]
    fn SSL_CTX_set_msg_callback(
        ctx: *mut SslCtx,
        cb: Option<
            unsafe extern "C" fn(c_int, c_int, c_int, *const c_void, usize, *mut Ssl, *mut c_void),
        >,
    );

    #[link_name = "kyv_bsl_SSL_new"]

    fn SSL_new(ctx: *mut SslCtx) -> *mut Ssl;
    #[link_name = "kyv_bsl_SSL_free"]
    fn SSL_free(ssl: *mut Ssl);
    #[link_name = "kyv_bsl_SSL_set_fd"]
    fn SSL_set_fd(ssl: *mut Ssl, fd: c_int) -> c_int;
    #[link_name = "kyv_bsl_SSL_connect"]
    fn SSL_connect(ssl: *mut Ssl) -> c_int;
    #[link_name = "kyv_bsl_SSL_read"]
    fn SSL_read(ssl: *mut Ssl, buf: *mut c_void, num: c_int) -> c_int;
    #[link_name = "kyv_bsl_SSL_write"]
    fn SSL_write(ssl: *mut Ssl, buf: *const c_void, num: c_int) -> c_int;
    #[link_name = "kyv_bsl_SSL_shutdown"]
    fn SSL_shutdown(ssl: *mut Ssl) -> c_int;
    #[link_name = "kyv_bsl_SSL_get_error"]
    fn SSL_get_error(ssl: *const Ssl, ret_code: c_int) -> c_int;
    #[link_name = "kyv_bsl_SSL_get_version"]
    fn SSL_get_version(ssl: *const Ssl) -> *const c_char;
    #[link_name = "kyv_bsl_SSL_get_current_cipher"]
    fn SSL_get_current_cipher(ssl: *const Ssl) -> *const SslCipher;
    #[link_name = "kyv_bsl_SSL_CIPHER_standard_name"]
    fn SSL_CIPHER_standard_name(cipher: *const SslCipher) -> *const c_char;
    #[link_name = "kyv_bsl_SSL_set_tlsext_host_name"]
    fn SSL_set_tlsext_host_name(ssl: *mut Ssl, name: *const c_char) -> c_int;
    #[link_name = "kyv_bsl_SSL_set_enable_ech_grease"]
    fn SSL_set_enable_ech_grease(ssl: *mut Ssl, enable: c_int);
    #[link_name = "kyv_bsl_SSL_add_application_settings"]
    fn SSL_add_application_settings(
        ssl: *mut Ssl,
        proto: *const c_uchar,
        proto_len: usize,
        settings: *const c_uchar,
        settings_len: usize,
    ) -> c_int;
    #[link_name = "kyv_bsl_SSL_set_alps_use_new_codepoint"]
    fn SSL_set_alps_use_new_codepoint(ssl: *mut Ssl, use_new: c_int);

    #[link_name = "kyv_bsl_SSL_get0_alpn_selected"]

    fn SSL_get0_alpn_selected(
        ssl: *const Ssl,
        out_data: *mut *const c_uchar,
        out_len: *mut c_uint,
    );
    #[link_name = "kyv_bsl_SSL_CTX_set_verify"]
    fn SSL_CTX_set_verify(
        ctx: *mut SslCtx,
        mode: c_int,
        callback: Option<unsafe extern "C" fn(c_int, *mut c_void) -> c_int>,
    );
    #[link_name = "kyv_bsl_SSL_CTX_set_default_verify_paths"]
    fn SSL_CTX_set_default_verify_paths(ctx: *mut SslCtx) -> c_int;

    // -- Session resumption (W138A) -----------------------------------------
    // Client-side resumption in BoringSSL is *entirely* caller-driven: there is
    // no internal client cache. The three pieces are (a) enable the client
    // cache-mode bit so the new-session callback fires, (b) harvest sessions in
    // that callback, (c) offer one back with `SSL_set_session` before
    // `SSL_connect`.

    #[link_name = "kyv_bsl_SSL_CTX_set_session_cache_mode"]
    fn SSL_CTX_set_session_cache_mode(ctx: *mut SslCtx, mode: c_int) -> c_int;
    #[link_name = "kyv_bsl_SSL_CTX_get_session_cache_mode"]
    fn SSL_CTX_get_session_cache_mode(ctx: *const SslCtx) -> c_int;
    #[link_name = "kyv_bsl_SSL_CTX_set_session_id_context"]
    fn SSL_CTX_set_session_id_context(
        ctx: *mut SslCtx,
        sid_ctx: *const u8,
        sid_ctx_len: usize,
    ) -> c_int;
    #[link_name = "kyv_bsl_SSL_CTX_sess_set_new_cb"]
    fn SSL_CTX_sess_set_new_cb(ctx: *mut SslCtx, cb: Option<NewSessionFn>);
    #[link_name = "kyv_bsl_SSL_CTX_set_timeout"]
    fn SSL_CTX_set_timeout(ctx: *mut SslCtx, timeout: u32) -> u32;
    #[link_name = "kyv_bsl_SSL_CTX_set_session_psk_dhe_timeout"]
    fn SSL_CTX_set_session_psk_dhe_timeout(ctx: *mut SslCtx, timeout: u32);
    #[link_name = "kyv_bsl_SSL_set_session"]
    fn SSL_set_session(ssl: *mut Ssl, session: *mut SslSession) -> c_int;
    #[link_name = "kyv_bsl_SSL_get1_session"]
    fn SSL_get1_session(ssl: *const Ssl) -> *mut SslSession;
    #[link_name = "kyv_bsl_SSL_session_reused"]
    fn SSL_session_reused(ssl: *const Ssl) -> c_int;
    #[link_name = "kyv_bsl_SSL_SESSION_up_ref"]
    fn SSL_SESSION_up_ref(session: *mut SslSession) -> c_int;
    #[link_name = "kyv_bsl_SSL_SESSION_free"]
    fn SSL_SESSION_free(session: *mut SslSession);
    #[link_name = "kyv_bsl_SSL_SESSION_get_id"]
    fn SSL_SESSION_get_id(session: *const SslSession, out_len: *mut usize) -> *const u8;
    #[link_name = "kyv_bsl_SSL_SESSION_get_time"]
    fn SSL_SESSION_get_time(session: *const SslSession) -> u64;
    #[link_name = "kyv_bsl_SSL_SESSION_get_timeout"]
    fn SSL_SESSION_get_timeout(session: *const SslSession) -> u32;
    #[link_name = "kyv_bsl_SSL_SESSION_has_ticket"]
    fn SSL_SESSION_has_ticket(session: *const SslSession) -> c_int;
    #[link_name = "kyv_bsl_SSL_SESSION_is_resumable"]
    fn SSL_SESSION_is_resumable(session: *const SslSession) -> c_int;
    #[link_name = "kyv_bsl_SSL_SESSION_should_be_single_use"]
    fn SSL_SESSION_should_be_single_use(session: *const SslSession) -> c_int;
    #[link_name = "kyv_bsl_SSL_get_servername"]
    fn SSL_get_servername(ssl: *const Ssl, ty: c_int) -> *const c_char;
    // ex_data: how the new-session callback recovers which origin a session
    // belongs to (the callback receives no user data).
    #[link_name = "kyv_bsl_SSL_get_ex_new_index"]
    fn SSL_get_ex_new_index(
        argl: c_long,
        argp: *mut c_void,
        unused: *const c_void,
        dup_unused: *const c_void,
        free_func: Option<CryptoExFreeFn>,
    ) -> c_int;
    #[link_name = "kyv_bsl_SSL_set_ex_data"]
    fn SSL_set_ex_data(ssl: *mut Ssl, idx: c_int, data: *mut c_void) -> c_int;
    #[link_name = "kyv_bsl_SSL_get_ex_data"]
    fn SSL_get_ex_data(ssl: *const Ssl, idx: c_int) -> *mut c_void;

    // -- TLS 1.3 early data (0-RTT) -------------------------------------------
    // Only `SSL_set_early_data_enabled` and `SSL_early_data_accepted` exist in
    // this BoringSSL snapshot; `SSL_write_early_data` / `SSL_set_max_early_data`
    // are not available, so early data is written via the regular `SSL_write`
    // path after enabling it (BoringSSL routes `SSL_write` to early data when
    // enabled and the handshake is not yet complete).
    #[link_name = "kyv_bsl_SSL_set_early_data_enabled"]
    fn SSL_set_early_data_enabled(ssl: *mut Ssl, enabled: c_int) -> c_int;
    #[link_name = "kyv_bsl_SSL_early_data_accepted"]
    fn SSL_early_data_accepted(ssl: *const Ssl) -> c_int;

    #[link_name = "kyv_bsl_CRYPTO_BUFFER_alloc"]
    fn CRYPTO_BUFFER_alloc(out_data: *mut *mut c_uchar, len: usize) -> *mut CryptoBuffer;

    #[link_name = "kyv_bsl_ERR_error_string_n"]
    fn ERR_error_string_n(err: c_ulong, buf: *mut c_char, len: usize);
    #[link_name = "kyv_bsl_ERR_get_error"]
    fn ERR_get_error() -> c_ulong;
}

/// `SSL_EARLY_DATA_NOT_SUPPORTED` — early data not supported by the SSL.
pub const SSL_EARLY_DATA_NOT_SUPPORTED: c_int = -2;
/// `SSL_EARLY_DATA_REJECTED` — early data was rejected by the server.
pub const SSL_EARLY_DATA_REJECTED: c_int = 0;
/// `SSL_EARLY_DATA_ACCEPTED` — early data was accepted by the server.
pub const SSL_EARLY_DATA_ACCEPTED: c_int = 1;
/// `SSL_EARLY_DATA_UNDEFINED` — early data status not yet known.
pub const SSL_EARLY_DATA_UNDEFINED: c_int = 2;

/// True for the 16 RFC 8701 GREASE values.
pub fn is_grease(value: u16) -> bool {
    matches!(
        value,
        0x0a0a | 0x1a1a | 0x2a2a | 0x3a3a | 0x4a4a | 0x5a5a | 0x6a6a | 0x7a7a | 0x8a8a | 0x9a9a
            | 0xaaaa | 0xbaba | 0xcaca | 0xdada | 0xeaea | 0xfafa
    )
}

// ---------------------------------------------------------------------------
// ClientHello capture (message callback)
// ---------------------------------------------------------------------------

/// One handshake message observed through `SSL_CTX_set_msg_callback`.
#[derive(Debug, Clone)]
pub struct CapturedHello {
    /// 1 when we wrote it (ClientHello), 0 when we read it.
    pub is_write: bool,
    /// Record-layer version.
    pub version: u16,
    /// Content type (22 = handshake, 21 = alert).
    pub content_type: u8,
    /// First byte of the message: the handshake type (1 = ClientHello), or the
    /// alert level (1 = warning, 2 = fatal) for alert records.
    pub handshake_type: u8,
    /// Full handshake message bytes (4-byte header + body). For alerts this is
    /// the 2-byte `(level, description)` pair.
    pub bytes: Vec<u8>,
}

impl CapturedHello {
    /// The alert `(level, description)` when this message is an alert record.
    pub fn alert(&self) -> Option<(u8, u8)> {
        if self.content_type == 21 && self.bytes.len() >= 2 {
            Some((self.bytes[0], self.bytes[1]))
        } else {
            None
        }
    }

    /// Human-readable alert, e.g. `"fatal handshake_failure (40)"`.
    pub fn alert_name(&self) -> Option<String> {
        let (level, desc) = self.alert()?;
        Some(format!(
            "{} {} ({desc})",
            if level == 2 { "fatal" } else { "warning" },
            alert_description(desc)
        ))
    }
}

/// IANA TLS alert description name (the subset a server sends during a
/// ClientHello rejection).
pub fn alert_description(desc: u8) -> &'static str {
    match desc {
        0 => "close_notify",
        10 => "unexpected_message",
        20 => "bad_record_mac",
        40 => "handshake_failure",
        42 => "bad_certificate",
        43 => "unsupported_certificate",
        44 => "certificate_revoked",
        45 => "certificate_expired",
        46 => "certificate_unknown",
        47 => "illegal_parameter",
        48 => "unknown_ca",
        49 => "access_denied",
        50 => "decode_error",
        51 => "decrypt_error",
        70 => "protocol_version",
        71 => "internal_error",
        80 => "user_canceled",
        86 => "inappropriate_fallback",
        109 => "missing_extension",
        110 => "unsupported_extension",
        112 => "unrecognized_name",
        116 => "certificate_required",
        120 => "no_application_protocol",
        _ => "unknown_alert",
    }
}

thread_local! {
    static CAPTURE: std::cell::RefCell<Option<Vec<CapturedHello>>> =
        const { std::cell::RefCell::new(None) };
}

/// Installs a capture sink for the current thread, returning the previous one.
pub fn set_clienthello_capture(sink: Option<Vec<CapturedHello>>) -> Option<Vec<CapturedHello>> {
    CAPTURE.with(|cell| cell.replace(sink))
}

/// Takes the captured messages back out of the thread-local sink.
pub fn take_clienthello_capture() -> Option<Vec<CapturedHello>> {
    CAPTURE.with(|cell| cell.borrow_mut().take())
}

unsafe extern "C" fn msg_callback(
    is_write: c_int,
    version: c_int,
    content_type: c_int,
    buf: *const c_void,
    len: usize,
    _ssl: *mut Ssl,
    _arg: *mut c_void,
) {
    // 22 = handshake (ClientHello), 21 = alert (what the server rejected us
    // with — the single most useful signal when a WAF kills the handshake).
    if !matches!(content_type, 22 | 21) || buf.is_null() || len < 2 {
        return;
    }
    let bytes = std::slice::from_raw_parts(buf.cast::<u8>(), len).to_vec();
    let handshake_type = bytes[0];
    CAPTURE.with(|cell| {
        if let Some(sink) = cell.borrow_mut().as_mut() {
            sink.push(CapturedHello {
                is_write: is_write == 1,
                version: version as u16,
                content_type: content_type as u8,
                handshake_type,
                bytes,
            });
        }
    });
}

/// RFC 8874 brotli certificate decompressor.
///
/// The Chrome 131 persona advertises `compress_certificate: brotli`, so real
/// servers (Cloudflare-fronted hosts especially) DO send a
/// `CompressedCertificate` message. BoringSSL only advertises an algorithm
/// whose decompress callback is non-null, and it aborts the handshake with
/// `CERT_DECOMPRESSION_FAILED` when the callback fails — a stub here breaks
/// every peer that actually uses the extension we offered.
///
/// Signature is `ssl_cert_decompression_func_t` (see `include/openssl/ssl.h`):
/// ```text
/// int (*)(SSL *ssl, CRYPTO_BUFFER **out, size_t uncompressed_len,
///         const uint8_t *in, size_t in_len);
/// ```
/// On success `*out` takes ownership of a fresh `CRYPTO_BUFFER` holding
/// exactly `uncompressed_len` bytes.
pub(crate) unsafe extern "C" fn cert_decompress_brotli(
    _ssl: *mut Ssl,
    out: *mut *mut CryptoBuffer,
    uncompressed_len: usize,
    input: *const c_uchar,
    input_len: usize,
) -> c_int {
    if out.is_null() || input.is_null() || uncompressed_len == 0 {
        return 0;
    }
    // SAFETY: BoringSSL passes a valid `input_len`-byte buffer.
    let compressed = unsafe { std::slice::from_raw_parts(input, input_len) };
    let mut decompressed = Vec::with_capacity(uncompressed_len);
    // 4 KiB ring buffer; the cert list is a few KiB so this is one pass.
    let mut reader = brotli::Decompressor::new(compressed, 4096);
    use std::io::Read as _;
    if reader.read_to_end(&mut decompressed).is_err() {
        return 0;
    }
    if decompressed.len() != uncompressed_len {
        // BoringSSL re-checks the length; fail here so the error is ours.
        return 0;
    }
    let mut data: *mut c_uchar = ptr::null_mut();
    // SAFETY: `data` is a live stack slot for the call duration.
    let buf = unsafe { CRYPTO_BUFFER_alloc(&mut data, uncompressed_len) };
    if buf.is_null() || data.is_null() {
        return 0;
    }
    // SAFETY: `CRYPTO_BUFFER_alloc` returned `uncompressed_len` writable bytes.
    unsafe {
        std::ptr::copy_nonoverlapping(decompressed.as_ptr(), data, uncompressed_len);
        *out = buf;
    }
    1
}

/// Accept-everything certificate verifier. The prototype talks to a local
/// self-signed test server; a shipped persona must never do this.
unsafe extern "C" fn accept_any_cert(_ssl: *mut Ssl, _alert: *mut u8) -> SslVerifyResult {
    SslVerifyResult::Ok
}

// ---------------------------------------------------------------------------
// ALPS (`application_settings`) codepoint — Chrome 131 sends 17613 (0x44cd)
// ---------------------------------------------------------------------------

/// Wire codepoint of the TLS ALPS (`application_settings`) extension Chrome
/// puts in its ClientHello — **17613** (`0x44cd`) for Chrome 131.
///
/// Three independent measurements agree (W778A tie-break):
/// * W773A raw ClientHello sniffer, Chrome-for-Testing 131.0.6778.204: `0x44cd`
///   on 12/12 connections;
/// * W776A, same binary, fresh profile per run: `0x44cd` on 72/72;
/// * W778A live `https://tls.peet.ws/api/all` from that Chrome: the server
///   echoes `application_settings (17613)` **and** reports
///   `ja4 = t13d1516h2_8daaf6152771_d8a2da3f94cd` — which is exactly the JA4
///   our own engine gets with 17613 (same wave), i.e. this codepoint is what
///   makes our JA4 byte-identical to Chrome's.
///
/// W769A had moved this constant to 17513 (`0x4469`) on the strength of a
/// W767A capture that is contradicted by all of the above; that change is
/// reverted here. Note that JA4 does **not** exclude ALPS from its extension
/// hash (peet's `ja4_r` lists `44cd` verbatim), so the codepoint is visible in
/// the fingerprint: 17513 hashes to `02713d6af862` (the pre-Chrome-131 ALPS
/// value) while Chrome 131's 17613 hashes to `d8a2da3f94cd`.
///
/// The vendored BoringSSL names happen to agree with the wire here: its
/// `TLSEXT_TYPE_application_settings` is 17613 and
/// `SSL_set_alps_use_new_codepoint(ssl, 1)` selects it (its "old" alias is
/// 17513). The flag is still *derived* from this constant so the two can never
/// disagree. If a future Chrome moves the codepoint, edit this one line.
pub const ALPS_CODEPOINT: u16 = 17613;

/// The codepoint `SSL_set_alps_use_new_codepoint(ssl, 1)` selects in this
/// vendored BoringSSL (`TLSEXT_TYPE_application_settings`).
pub const BORINGSSL_ALPS_NEW_CODEPOINT: u16 = 17613;

/// `use_new` argument for `SSL_set_alps_use_new_codepoint` that makes BoringSSL
/// emit [`ALPS_CODEPOINT`]. Derived, so flipping `ALPS_CODEPOINT` to a value
/// BoringSSL calls "new" needs no other change.
pub const fn alps_use_new_codepoint_flag() -> i32 {
    if ALPS_CODEPOINT == BORINGSSL_ALPS_NEW_CODEPOINT {
        1
    } else {
        0
    }
}

// ---------------------------------------------------------------------------
// Persona profile
// ---------------------------------------------------------------------------

/// The JA3/JA4-relevant ClientHello knobs, as a data record.
///
/// This is the shape `crates/fp` will eventually own per persona
/// (identity-as-data, readme §16.1.3); the prototype carries the concrete
/// Chrome 131 target so molding can be asserted against real captured bytes.
#[derive(Debug, Clone)]
pub struct TlsPersona {
    /// Persona name (for reports).
    pub name: &'static str,
    /// Minimum protocol version offered.
    pub min_version: u16,
    /// Maximum protocol version offered.
    pub max_version: u16,
    /// RFC 8701 GREASE cipher/extension/group/version values.
    pub grease: bool,
    /// Permute the ClientHello extension order **per connection** (BoringSSL's
    /// `SSL_CTX_set_permute_extensions`, the knob Chromium sets on its client
    /// `SSL_CTX`). Chrome never sends the same extension order twice, so a
    /// fixed order is a two-connection tell; the extension *set*, the GREASE
    /// placement (empty GREASE first, non-empty GREASE last) and JA4 are
    /// invariant under it. Measured on Chrome-for-Testing 131.0.6778.204
    /// (WKA33): 12/12 fresh connections, one stable set, 12 distinct orders.
    pub permute_extensions: bool,
    /// TLS 1.2 cipher suites, in wire order. (TLS 1.3 suite order is fixed by
    /// BoringSSL and already matches Chrome: AES128-GCM, AES256-GCM, CHACHA20.)
    pub cipher_list: &'static str,
    /// `supported_groups`, in wire order.
    pub groups: &'static str,
    /// `signature_algorithms`, in wire order.
    pub sigalgs: &'static str,
    /// ALPN protocols, in preference order.
    pub alpn: &'static [&'static str],
    /// Send an ECH GREASE extension (`encrypted_client_hello`).
    pub ech_grease: bool,
    /// Send ALPS (`application_settings`) on [`ALPS_CODEPOINT`] — 17613
    /// (`0x44cd`), the codepoint Chrome 131 puts on the wire (W778A).
    pub alps: bool,
    /// ALPN protocols that carry ALPS settings (Chrome 131: `h2` only).
    pub alps_protocols: &'static [&'static str],
    /// Request OCSP stapling (`status_request`).
    pub ocsp_stapling: bool,
    /// Request signed certificate timestamps.
    pub sct: bool,
    /// `compress_certificate` algorithm ids, in preference order.
    pub cert_compression: &'static [u16],
}

/// Chrome 131.0.6778.33 ClientHello target, transcribed from a live capture of
/// the pinned Chrome-for-Testing build (see `tests/chrome131_golden.rs`).
pub const CHROME_131: TlsPersona = TlsPersona {
    name: "Chrome131Win11",
    min_version: TLS1_2_VERSION,
    max_version: TLS1_3_VERSION,
    grease: true,
    permute_extensions: true,
    // BoringSSL's cipher-list parser appends in rule order, so this string *is*
    // the wire order.
    cipher_list: "ECDHE-ECDSA-AES128-GCM-SHA256:\
                  ECDHE-RSA-AES128-GCM-SHA256:\
                  ECDHE-ECDSA-AES256-GCM-SHA384:\
                  ECDHE-RSA-AES256-GCM-SHA384:\
                  ECDHE-ECDSA-CHACHA20-POLY1305:\
                  ECDHE-RSA-CHACHA20-POLY1305:\
                  ECDHE-RSA-AES128-SHA:\
                  ECDHE-RSA-AES256-SHA:\
                  AES128-GCM-SHA256:\
                  AES256-GCM-SHA384:\
                  AES128-SHA:\
                  AES256-SHA",
    groups: "X25519MLKEM768:X25519:P-256:P-384",
    sigalgs: "ecdsa_secp256r1_sha256:\
              rsa_pss_rsae_sha256:\
              rsa_pkcs1_sha256:\
              ecdsa_secp384r1_sha384:\
              rsa_pss_rsae_sha384:\
              rsa_pkcs1_sha384:\
              rsa_pss_rsae_sha512:\
              rsa_pkcs1_sha512",
    alpn: &["h2", "http/1.1"],
    ech_grease: true,
    alps: true,
    alps_protocols: &["h2"],
    ocsp_stapling: true,
    sct: true,
    cert_compression: &[TLSEXT_CERT_COMPRESSION_BROTLI],
};

// ---------------------------------------------------------------------------
// Safe-ish wrapper
// ---------------------------------------------------------------------------

/// A BoringSSL client context configured from a [`TlsPersona`].
pub struct Context {
    raw: *mut SslCtx,
}

impl Context {
    /// Builds a client context that molds its ClientHello to `persona`.
    pub fn new(persona: &TlsPersona) -> Result<Self, String> {
        // SAFETY: `TLS_client_method` returns a static method table.
        let raw = unsafe { SSL_CTX_new(TLS_client_method()) };
        if raw.is_null() {
            return Err("SSL_CTX_new failed".to_string());
        }
        let ctx = Self { raw };
        // SAFETY: `raw` is a live SSL_CTX for the duration of these calls.
        unsafe {
            if SSL_CTX_set_min_proto_version(raw, persona.min_version) != 1
                || SSL_CTX_set_max_proto_version(raw, persona.max_version) != 1
            {
                return Err("BoringSSL: could not set protocol versions".to_string());
            }
            SSL_CTX_set_grease_enabled(raw, c_int::from(persona.grease));
            // KYVELIX-WKA33: Chrome permutes the ClientHello extension order per
            // connection. Two Chrome connections to the same host therefore
            // never share an order, while the extension SET is stable — so a
            // fixed order is detectable by simply opening two connections.
            // BoringSSL does the work: `ssl_setup_extension_permutation` draws
            // a fresh Fisher-Yates permutation per handshake, and the empty
            // GREASE extension stays first / the non-empty one last, exactly
            // as Chrome writes them.
            SSL_CTX_set_permute_extensions(raw, c_int::from(persona.permute_extensions));
            let ciphers = c_string(persona.cipher_list)?;
            if SSL_CTX_set_cipher_list(raw, ciphers.as_ptr()) != 1 {
                return Err("BoringSSL: could not set cipher list".to_string());
            }
            let groups = c_string(persona.groups)?;
            if SSL_CTX_set1_groups_list(raw, groups.as_ptr()) != 1 {
                return Err("BoringSSL: could not set groups list".to_string());
            }
            let sigalgs = c_string(persona.sigalgs)?;
            if SSL_CTX_set1_sigalgs_list(raw, sigalgs.as_ptr()) != 1 {
                return Err("BoringSSL: could not set sigalgs list".to_string());
            }
            let alpn = encode_alpn(persona.alpn)?;
            if SSL_CTX_set_alpn_protos(raw, alpn.as_ptr(), alpn.len()) != 0 {
                return Err("BoringSSL: could not set ALPN".to_string());
            }
            if persona.ocsp_stapling {
                SSL_CTX_enable_ocsp_stapling(raw);
            }
            if persona.sct {
                SSL_CTX_enable_signed_cert_timestamps(raw);
            }
            for alg in persona.cert_compression {
                if SSL_CTX_add_cert_compression_alg(
                    raw,
                    *alg,
                    // Client-only: we never compress a certificate.
                    ptr::null(),
                    cert_decompress_brotli as *const c_void,
                ) != 1
                {
                    return Err("BoringSSL: could not add cert compression alg".to_string());
                }
            }
            // Certificate verification is configured EXPLICITLY by the caller
            // (see `accept_any_certificate` / `require_peer_verification`), so
            // the context is left at BoringSSL's default here. A shipped
            // persona must never silently accept every certificate.
            // NOTE: BoringSSL emits the RFC 5746 `renegotiation_info`
            // extension by default, and the Chrome 131 golden capture DOES
            // contain it (`ff01 0001 00`) — so the default is correct and no
            // suppression is needed.
            SSL_CTX_set_msg_callback(raw, Some(msg_callback));
        }
        Ok(ctx)
    }

    /// Danger / test mode: accept any server certificate (mirrors rustls's
    /// `NoVerifier`). Only reachable for self-signed fixture servers; a
    /// browser persona must never ship this.
    pub fn accept_any_certificate(&self) {
        // SAFETY: `raw` is a live SSL_CTX; the callback is a static fn.
        unsafe { SSL_CTX_set_custom_verify(self.raw, SSL_VERIFY_NONE, Some(accept_any_cert)) };
    }

    /// Production mode: make server certificate errors fatal.
    pub fn require_peer_verification(&self) {
        // SAFETY: `raw` is a live SSL_CTX; a null callback keeps BoringSSL's
        // built-in chain verification.
        unsafe { SSL_CTX_set_verify(self.raw, SSL_VERIFY_PEER, None) };
    }

    /// Production mode: trust the platform's default CA locations (BoringSSL's
    /// default verification). This is the pragmatic mirror of the rustls
    /// client path, which verifies against `webpki-roots` (that crate exposes
    /// only SPKI trust anchors, not full certificate DER, so it cannot be fed
    /// to BoringSSL's `X509_STORE` directly).
    pub fn use_default_verify_paths(&self) -> Result<(), String> {
        // SAFETY: `raw` is a live SSL_CTX.
        if unsafe { SSL_CTX_set_default_verify_paths(self.raw) } == 1 {
            Ok(())
        } else {
            Err("BoringSSL: could not load default verify paths".to_string())
        }
    }

    /// Enables **client** session resumption on this context (W138A).
    ///
    /// BoringSSL has no internal client cache — `ssl_update_cache` skips it
    /// entirely for clients — so resumption is caller-driven:
    ///
    /// 1. `SSL_SESS_CACHE_CLIENT` makes the new-session callback fire (both on
    ///    TLS 1.3 `NewSessionTicket` and on TLS 1.2 handshake completion).
    /// 2. A fixed session-id context partitions the cache from any other
    ///    context in the process (a session is never used in a connection
    ///    without a matching id context).
    /// 3. The caller harvests in the callback and offers the session back with
    ///    [`Connection::connect`]'s `resume` argument.
    ///
    /// Returns the previous cache-mode bits, mirroring the C API.
    pub fn enable_client_session_cache(&self) -> c_int {
        // SAFETY: `raw` is a live SSL_CTX.
        unsafe {
            let sid_ctx: &[u8] = b"kyvelix-client";
            assert!(sid_ctx.len() <= SSL_MAX_SID_CTX_LENGTH);
            SSL_CTX_set_session_id_context(self.raw, sid_ctx.as_ptr(), sid_ctx.len());
            // Keep the peer-granted lifetimes at BoringSSL's defaults (2 h for
            // TLS 1.2, 2 days for TLS 1.3 PSK) — Chrome's effective window.
            SSL_CTX_set_timeout(self.raw, SSL_DEFAULT_SESSION_TIMEOUT);
            SSL_CTX_set_session_psk_dhe_timeout(self.raw, SSL_DEFAULT_SESSION_PSK_DHE_TIMEOUT);
            SSL_CTX_set_session_cache_mode(self.raw, SSL_SESS_CACHE_CLIENT)
        }
    }

    /// Current session-cache mode bits (diagnostic / tests).
    pub fn session_cache_mode(&self) -> c_int {
        // SAFETY: `raw` is a live SSL_CTX.
        unsafe { SSL_CTX_get_session_cache_mode(self.raw) }
    }

    /// Installs the new-session callback used to harvest resumable sessions.
    ///
    /// Must be paired with [`Self::enable_client_session_cache`]: without the
    /// `SSL_SESS_CACHE_CLIENT` bit BoringSSL never invokes the callback.
    pub fn set_new_session_callback(&self, cb: Option<NewSessionFn>) {
        // SAFETY: `raw` is live; `cb` is a static `extern "C"` fn.
        unsafe { SSL_CTX_sess_set_new_cb(self.raw, cb) };
    }
}

impl Drop for Context {
    fn drop(&mut self) {
        // SAFETY: `raw` came from `SSL_CTX_new` and is not used afterwards.
        unsafe { SSL_CTX_free(self.raw) };
    }
}

// ---------------------------------------------------------------------------
// Session resumption (W138A)
// ---------------------------------------------------------------------------

/// An owned reference to a BoringSSL `SSL_SESSION`.
///
/// `SSL_SESSION` is refcounted, so a session can be parked in a caller-owned
/// cache and offered to many connections. This type holds exactly one
/// reference and releases it on drop, which is what makes a
/// `Mutex<HashMap<K, Session>>` cache sound.
pub struct Session {
    raw: *mut SslSession,
}

impl Session {
    /// Takes a NEW reference to `raw` (the caller keeps its own).
    ///
    /// Returns `None` when `raw` is null or the up-ref failed.
    pub fn from_raw_ref(raw: *mut SslSession) -> Option<Self> {
        if raw.is_null() {
            return None;
        }
        // SAFETY: `raw` is a live SSL_SESSION for the call duration.
        if unsafe { SSL_SESSION_up_ref(raw) } != 1 {
            return None;
        }
        Some(Self { raw })
    }

    /// Adopts a reference the caller already owns (e.g. the one
    /// `SSL_get1_session` hands out, or the one a new-session callback is
    /// given when it returns "took ownership").
    ///
    /// Returns `None` for a null pointer; no up-ref is performed.
    pub fn from_raw_owned(raw: *mut SslSession) -> Option<Self> {
        if raw.is_null() {
            return None;
        }
        Some(Self { raw })
    }

    /// Borrows the raw pointer for `SSL_set_session` (which does NOT take
    /// ownership — it up-refs internally).
    pub fn as_ptr(&self) -> *mut SslSession {
        self.raw
    }

    /// The session id (TLS 1.2) or ticket (TLS 1.3) bytes.
    pub fn id(&self) -> Vec<u8> {
        // SAFETY: `raw` is live; the returned span is borrowed from the session.
        unsafe {
            let mut len: usize = 0;
            let p = SSL_SESSION_get_id(self.raw, &mut len);
            if p.is_null() || len == 0 {
                return Vec::new();
            }
            std::slice::from_raw_parts(p, len).to_vec()
        }
    }

    /// True when the peer issued a session ticket (TLS 1.3 always does).
    pub fn has_ticket(&self) -> bool {
        // SAFETY: `raw` is live.
        unsafe { SSL_SESSION_has_ticket(self.raw) == 1 }
    }

    /// True when the session carries an id or a ticket and is not marked
    /// non-resumable — i.e. it is worth offering.
    pub fn is_resumable(&self) -> bool {
        // SAFETY: `raw` is live.
        unsafe { SSL_SESSION_is_resumable(self.raw) == 1 }
    }

    /// True for TLS 1.3 sessions. BoringSSL's advice is that such a session be
    /// offered at most once (see `include/openssl/ssl.h`); the caller decides
    /// the policy.
    pub fn should_be_single_use(&self) -> bool {
        // SAFETY: `raw` is live.
        unsafe { SSL_SESSION_should_be_single_use(self.raw) == 1 }
    }

    /// Unix timestamp at which the session was created.
    pub fn created_at(&self) -> u64 {
        // SAFETY: `raw` is live.
        unsafe { SSL_SESSION_get_time(self.raw) }
    }

    /// Lifetime in seconds granted by the peer.
    pub fn timeout_secs(&self) -> u32 {
        // SAFETY: `raw` is live.
        unsafe { SSL_SESSION_get_timeout(self.raw) }
    }

    /// True once the peer-granted lifetime has elapsed.
    pub fn is_expired(&self, now: u64) -> bool {
        self.created_at().saturating_add(u64::from(self.timeout_secs())) <= now
    }
}

impl std::fmt::Debug for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Session")
            .field("id_len", &self.id().len())
            .field("has_ticket", &self.has_ticket())
            .field("resumable", &self.is_resumable())
            .field("single_use", &self.should_be_single_use())
            .field("timeout_secs", &self.timeout_secs())
            .finish()
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        // SAFETY: `raw` came from `SSL_SESSION_up_ref` / a transferred
        // new-session-callback reference and is not used afterwards.
        unsafe { SSL_SESSION_free(self.raw) };
    }
}

// SAFETY: an `SSL_SESSION` is refcounted with atomics and is never mutated
// through a shared reference by BoringSSL, so it can cross threads.
unsafe impl Send for Session {}
unsafe impl Sync for Session {}

/// Process-wide ex_data index used to tag each `SSL` with its origin key.
///
/// The new-session callback receives only `(SSL *, SSL_SESSION *)` — no user
/// data — so the origin a harvested session belongs to has to travel with the
/// `SSL` itself. ex_data is the supported hook for that.
static ORIGIN_EX_DATA_IDX: std::sync::OnceLock<c_int> = std::sync::OnceLock::new();

/// Process-wide ex_data index used to tag each `SSL` with its **identity**
/// (persona) key (KYVELIX-W139A).
///
/// Same reason as [`ORIGIN_EX_DATA_IDX`]: the new-session callback has no user
/// data, and the session cache is keyed by `(origin, identity)` so that two
/// identities never resume each other's sessions (readme §16.1.6 — cross-
/// identity reuse is a correlation leak). A second slot keeps the two halves of
/// the key separate instead of smuggling a composite string through one.
static IDENTITY_EX_DATA_IDX: std::sync::OnceLock<c_int> = std::sync::OnceLock::new();

/// Lazily allocates the ex_data index for `slot`.
fn ex_data_index(slot: &'static std::sync::OnceLock<c_int>) -> c_int {
    *slot.get_or_init(|| {
        // SAFETY: null argp/new/dup; the free callback reclaims the boxed
        // `CString` we store, so nothing leaks when the `SSL` dies. The return
        // value IS the new index (-1 on failure).
        let idx = unsafe {
            SSL_get_ex_new_index(0, ptr::null_mut(), ptr::null(), ptr::null(), Some(free_tag))
        };
        assert!(idx >= 0, "SSL_get_ex_new_index failed");
        idx
    })
}

/// `CRYPTO_EX_free` hook: releases an origin or identity tag.
///
/// BoringSSL stores ex_data as an opaque `void *` and hands back exactly the
/// pointer we gave it, so the tag is stored as the `CString`'s own buffer
/// (`CString::into_raw`) and reclaimed here with `CString::from_raw`. Storing a
/// `Box<CString>` instead would make `SSL_get_ex_data` return the address of
/// the *struct*, not of the text — which reads back as garbage.
///
/// One function serves both slots: the callback only ever frees the pointer it
/// is handed, and both slots hold a `CString` buffer.
unsafe extern "C" fn free_tag(
    _parent: *mut c_void,
    ptr: *mut c_void,
    _ad: *mut CryptoExData,
    _index: c_int,
    _argl: c_long,
    _argp: *mut c_void,
) {
    if ptr.is_null() {
        return;
    }
    // SAFETY: `ptr` came from `CString::into_raw` in `set_tag`.
    drop(unsafe { CString::from_raw(ptr.cast::<c_char>()) });
}

/// Tags `ssl` with `value` in `slot` so the new-session callback can key the
/// cache.
///
/// The tag lives as long as the `SSL` (freed by [`free_tag`], which `~SSL`
/// invokes via `CRYPTO_free_ex_data`).
fn set_tag(slot: &'static std::sync::OnceLock<c_int>, ssl: *mut Ssl, value: &str) {
    let Ok(tag) = c_string(value) else { return };
    let idx = ex_data_index(slot);
    // SAFETY: `ssl` is live; `idx` was allocated by `SSL_get_ex_new_index`.
    let prev = unsafe { SSL_get_ex_data(ssl, idx) };
    if !prev.is_null() {
        // Defensive: a fresh `SSL` has no tag, but never leak one if it does.
        // SAFETY: `prev` is a `*mut c_char` from `CString::into_raw`.
        unsafe { drop(CString::from_raw(prev.cast::<c_char>())) };
    }
    // SAFETY: `ssl` is live; ownership of the `CString` moves into the slot.
    unsafe { SSL_set_ex_data(ssl, idx, tag.into_raw().cast::<c_void>()) };
}

/// Reads back the tag stored in `slot` by [`set_tag`].
///
/// This is how a new-session callback recovers which origin (and which
/// identity) a harvested session belongs to: the callback signature carries no
/// user data, so both halves of the cache key travel with the `SSL` in ex_data.
fn get_tag(slot: &'static std::sync::OnceLock<c_int>, ssl: *const Ssl) -> Option<String> {
    let idx = ex_data_index(slot);
    // SAFETY: `ssl` is live for the call duration.
    let p = unsafe { SSL_get_ex_data(ssl, idx) };
    if p.is_null() {
        return None;
    }
    // SAFETY: `p` points at a live, NUL-terminated `CString` buffer.
    unsafe { CStr::from_ptr(p.cast::<c_char>()) }
        .to_str()
        .ok()
        .map(str::to_owned)
}

/// Tags `ssl` with `origin` so the new-session callback can key the cache.
pub(crate) fn set_origin_tag(ssl: *mut Ssl, origin: &str) {
    set_tag(&ORIGIN_EX_DATA_IDX, ssl, origin);
}

/// Reads back the origin tag set by [`set_origin_tag`].
pub fn origin_tag(ssl: *const Ssl) -> Option<String> {
    get_tag(&ORIGIN_EX_DATA_IDX, ssl)
}

/// Tags `ssl` with the identity (persona) its sessions must be cached under
/// (KYVELIX-W139A).
pub(crate) fn set_identity_tag(ssl: *mut Ssl, identity: &str) {
    set_tag(&IDENTITY_EX_DATA_IDX, ssl, identity);
}

/// Reads back the identity tag set by [`set_identity_tag`].
///
/// `None` when the connection was opened without an identity (a raw
/// `Connection::connect` caller that never set one) — callers then fall back to
/// the default identity.
pub fn identity_tag(ssl: *const Ssl) -> Option<String> {
    get_tag(&IDENTITY_EX_DATA_IDX, ssl)
}

/// A live TLS connection over an already-connected [`TcpStream`].
pub struct Connection {
    raw: *mut Ssl,
    stream: TcpStream,
    /// Whether the server accepted this connection's early data (0-RTT).
    /// `None` when early data was not negotiated; `Some(true)`/`Some(false)`
    /// after the handshake completes.
    early_data_status: Option<bool>,
}

impl Connection {
    /// Wraps `stream` in a TLS client handshake molded to `persona`.
    ///
    /// `server_name` is the SNI value; `None` sends no `server_name` extension
    /// (what Chrome does for a bare IP literal).
    ///
    /// `resume` optionally offers a previously cached session for this origin,
    /// turning the handshake into an abbreviated (PSK) one. `origin_key` is the
    /// cache key the new-session callback stamps onto harvested sessions; it
    /// defaults to `server_name` when `None`.
    ///
    /// `identity` is the second half of that cache key (KYVELIX-W139A): the
    /// persona/identity the connection runs under. Sessions are harvested and
    /// offered per `(origin, identity)`, so two identities talking to the same
    /// origin never resume each other's sessions. `None` leaves the identity
    /// slot empty and the caller's cache falls back to its default identity.
    ///
    /// `early_data` optionally provides application data to send as TLS 1.3
    /// early data (0-RTT) on a resumed connection. After the handshake,
    /// [`Self::early_data_accepted`] reports whether the server accepted the
    /// early data.
    pub fn connect(
        ctx: &Context,
        stream: TcpStream,
        server_name: Option<&str>,
        persona: &TlsPersona,
        resume: Option<&Session>,
        origin_key: Option<&str>,
        identity: Option<&str>,
        early_data: Option<&[u8]>,
    ) -> Result<Self, String> {
        // SAFETY: `ctx.raw` is live; `SSL_new` returns a fresh SSL.
        let raw = unsafe { SSL_new(ctx.raw) };
        if raw.is_null() {
            return Err("SSL_new failed".to_string());
        }
        // Tag BEFORE the handshake: the new-session callback can fire from
        // inside `SSL_connect` (TLS 1.2) or from the first `SSL_read`
        // (TLS 1.3 NewSessionTicket), and it needs the origin either way.
        let tag = origin_key.or(server_name);
        if let Some(tag) = tag {
            set_origin_tag(raw, tag);
        }
        if let Some(id) = identity {
            set_identity_tag(raw, id);
        }
        let mut conn = Self {
            raw,
            stream,
            early_data_status: None,
        };
        // The socket handle must reach BoringSSL in the width its ABI
        // expects: a Unix fd (`c_int`), or on Windows a `SOCKET` narrowed into
        // that same `c_int` parameter. The narrowing is the documented
        // contract, not a blind cast — `include/openssl/ssl.h` states "On
        // Windows, |fd| is cast to a |SOCKET| and used with Winsock APIs",
        // and the socket BIO widens it back for `recv`/`send`
        // (crypto/bio/socket.c). Windows kernel socket handles are 32-bit
        // significant, so the narrowing is lossless. Ownership is unchanged:
        // `SSL_set_fd` installs the BIO with `BIO_NOCLOSE`, so BoringSSL never
        // closes the socket — the `TcpStream` in `conn` keeps it and outlives
        // the handshake.
        #[cfg(unix)]
        let sock_fd = {
            use std::os::unix::io::AsRawFd;
            conn.stream.as_raw_fd()
        };
        #[cfg(windows)]
        let sock_fd = {
            use std::os::windows::io::AsRawSocket;
            conn.stream.as_raw_socket() as c_int
        };
        // SAFETY: `raw` is live and the socket outlives the handshake.
        unsafe {
            if SSL_set_fd(raw, sock_fd) != 1 {
                return Err("SSL_set_fd failed".to_string());
            }
            if let Some(name) = server_name {
                let host = c_string(name)?;
                if SSL_set_tlsext_host_name(raw, host.as_ptr()) != 1 {
                    return Err("SSL_set_tlsext_host_name failed".to_string());
                }
            }
            // Offer the cached session. `SSL_set_session` ABORTS if the
            // handshake has already begun, so this must stay above
            // `SSL_connect` — which is exactly where it is.
            if let Some(session) = resume {
                if SSL_set_session(raw, session.as_ptr()) != 1 {
                    // Non-fatal: fall through to a full handshake rather than
                    // failing the connection.
                    eprintln!(
                        "kyvelix boringssl: SSL_set_session failed: {}",
                        last_error_string()
                    );
                }
            }
            // TLS 1.3 early data (0-RTT): enable before the handshake so the
            // server's `early_data` extension can be negotiated. Early data
            // bytes are written via the regular `SSL_write` path (BoringSSL
            // routes `SSL_write` to early data when enabled and the handshake
            // is not yet complete).
            if early_data.is_some() {
                SSL_set_early_data_enabled(raw, 1);
            }
            if persona.ech_grease {
                SSL_set_enable_ech_grease(raw, 1);
            }
            if persona.alps {
                // Chrome 131 sends ALPS on 17613 (0x44cd) — the codepoint
                // BoringSSL calls "new". The flag is derived from
                // ALPS_CODEPOINT so it can never disagree with the constant
                // (W778A reverted W769A's 17513).
                SSL_set_alps_use_new_codepoint(raw, alps_use_new_codepoint_flag());
                for proto in persona.alps_protocols {
                    let proto = c_string(proto)?;
                    if SSL_add_application_settings(
                        raw,
                        proto.as_ptr().cast::<c_uchar>(),
                        proto.as_bytes().len(),
                        // Empty ALPS settings value, as Chrome sends.
                        ptr::null(),
                        0,
                    ) != 1
                    {
                        return Err("SSL_add_application_settings failed".to_string());
                    }
                }
            }
            if SSL_connect(raw) != 1 {
                let err = SSL_get_error(raw, -1);
                return Err(format!(
                    "SSL_connect failed (SSL_get_error={err}): {}",
                    last_error_string()
                ));
            }
            // Record whether the server accepted early data.
            let status = SSL_early_data_accepted(raw);
            conn.early_data_status = match status {
                s if s == SSL_EARLY_DATA_ACCEPTED => Some(true),
                s if s == SSL_EARLY_DATA_REJECTED => Some(false),
                _ => None,
            };
        }
        Ok(conn)
    }

    /// Negotiated TLS version string (e.g. `TLSv1.3`).
    pub fn version(&self) -> String {
        // SAFETY: `raw` is live; `SSL_get_version` returns a static string.
        unsafe {
            let v = SSL_get_version(self.raw);
            if v.is_null() {
                return String::new();
            }
            CStr::from_ptr(v).to_string_lossy().into_owned()
        }
    }

    /// Negotiated cipher suite standard name (e.g. `TLS_AES_128_GCM_SHA256`).
    pub fn cipher(&self) -> String {
        // SAFETY: `raw` is live.
        unsafe {
            let cipher = SSL_get_current_cipher(self.raw);
            if cipher.is_null() {
                return String::new();
            }
            let name = SSL_CIPHER_standard_name(cipher);
            if name.is_null() {
                return String::new();
            }
            CStr::from_ptr(name).to_string_lossy().into_owned()
        }
    }

    /// True when this connection resumed a previously cached session
    /// (abbreviated handshake) instead of doing a full key exchange.
    ///
    /// This is the definitive client-side proof of resumption: BoringSSL sets
    /// it from the ServerHello's `pre_shared_key` / `session_id` echo.
    pub fn session_reused(&self) -> bool {
        // SAFETY: `raw` is live and the handshake has completed.
        unsafe { SSL_session_reused(self.raw) == 1 }
    }

    /// Whether the server accepted this connection's early data (0-RTT).
    ///
    /// `Some(true)` when early data was accepted, `Some(false)` when it was
    /// rejected, `None` when early data was not negotiated.
    pub fn early_data_accepted(&self) -> Option<bool> {
        self.early_data_status
    }

    /// An owned reference to this connection's established session.
    ///
    /// Useful for parking a session in a caller-owned cache. NOTE: for TLS 1.3
    /// the session that carries the *ticket* only exists once the peer's
    /// `NewSessionTicket` has been processed (during the first `SSL_read`), and
    /// BoringSSL hands that one to the new-session callback rather than
    /// replacing `established_session` — so prefer the callback and use this
    /// only as a fallback / diagnostic.
    pub fn session(&self) -> Option<Session> {
        // SAFETY: `raw` is live; `SSL_get1_session` returns a new reference.
        let raw = unsafe { SSL_get1_session(self.raw) };
        Session::from_raw_owned(raw)
    }

    /// The SNI hostname sent on this connection, if any.
    pub fn servername(&self) -> Option<String> {
        // SAFETY: `raw` is live; the returned pointer is owned by the SSL.
        unsafe {
            let p = SSL_get_servername(self.raw, TLSEXT_NAMETYPE_HOST_NAME);
            if p.is_null() {
                return None;
            }
            CStr::from_ptr(p).to_str().ok().map(str::to_owned)
        }
    }

    /// Negotiated ALPN protocol (e.g. `"h2"` / `"http/1.1"`), or `None` when
    /// the server did not select one.
    pub fn negotiated_alpn(&self) -> Option<String> {
        // SAFETY: `raw` is live; `SSL_get0_alpn_selected` borrows from the SSL.
        unsafe {
            let mut data: *const c_uchar = ptr::null();
            let mut len: c_uint = 0;
            SSL_get0_alpn_selected(self.raw, &mut data, &mut len);
            if len == 0 || data.is_null() {
                return None;
            }
            let bytes = std::slice::from_raw_parts(data, len as usize);
            Some(String::from_utf8_lossy(bytes).into_owned())
        }
    }

    /// Writes `buf`, then reads one application-data chunk back.
    pub fn echo(&mut self, buf: &[u8]) -> Result<Vec<u8>, String> {
        // SAFETY: `raw` is live; both buffers are valid for the call duration.
        unsafe {
            let written = SSL_write(self.raw, buf.as_ptr().cast(), buf.len() as c_int);
            if written <= 0 {
                return Err(format!("SSL_write failed ({})", SSL_get_error(self.raw, written)));
            }
            let mut out = vec![0u8; buf.len()];
            let read = SSL_read(self.raw, out.as_mut_ptr().cast(), out.len() as c_int);
            if read <= 0 {
                return Err(format!("SSL_read failed ({})", SSL_get_error(self.raw, read)));
            }
            out.truncate(read as usize);
            Ok(out)
        }
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        // SAFETY: `raw` came from `SSL_new` and is not used afterwards.
        unsafe {
            SSL_shutdown(self.raw);
            SSL_free(self.raw);
        }
    }
}

/// Maps a non-positive `SSL_read`/`SSL_write` result to an `io::Error`.
fn io_error_from_ssl(err: c_int) -> std::io::Error {
    use std::io::ErrorKind;
    match err {
        SSL_ERROR_WANT_READ => std::io::Error::from(ErrorKind::WouldBlock),
        SSL_ERROR_WANT_WRITE => std::io::Error::from(ErrorKind::WouldBlock),
        SSL_ERROR_ZERO_RETURN => std::io::Error::from(ErrorKind::UnexpectedEof),
        SSL_ERROR_SYSCALL => std::io::Error::from(ErrorKind::ConnectionReset),
        other => std::io::Error::new(ErrorKind::InvalidData, format!("boringssl error {other}")),
    }
}

impl std::io::Read for Connection {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        // SAFETY: `raw` is live; `buf` is valid for the call duration.
        let n = unsafe { SSL_read(self.raw, buf.as_mut_ptr().cast(), buf.len() as c_int) };
        if n > 0 {
            return Ok(n as usize);
        }
        let err = unsafe { SSL_get_error(self.raw, n) };
        if err == SSL_ERROR_ZERO_RETURN {
            // Peer sent close_notify — a clean EOF for the reader.
            return Ok(0);
        }
        Err(io_error_from_ssl(err))
    }
}

impl std::io::Write for Connection {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        // SAFETY: `raw` is live; `buf` is valid for the call duration.
        let n = unsafe { SSL_write(self.raw, buf.as_ptr().cast(), buf.len() as c_int) };
        if n > 0 {
            return Ok(n as usize);
        }
        let err = unsafe { SSL_get_error(self.raw, n) };
        Err(io_error_from_ssl(err))
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

// SAFETY: an `SSL_CTX` is immutable after setup and BoringSSL permits `SSL_new`
// on a shared context from multiple threads, so the context can be shared.
unsafe impl Send for Context {}
unsafe impl Sync for Context {}
// SAFETY: an `SSL` object owns its connection state and is never shared; moving
// ownership to another thread is sound (it is simply not used concurrently).
unsafe impl Send for Connection {}

pub(crate) fn c_string(value: &str) -> Result<CString, String> {
    CString::new(value).map_err(|_| format!("interior NUL in {value:?}"))
}

/// Drains the thread's BoringSSL error queue into a readable string.
///
/// `SSL_get_error` alone only says *that* the TLS layer failed; the error queue
/// says *why* (e.g. `DECRYPTION_FAILED_OR_BAD_RECORD_MAC` after a bad key
/// exchange). This is the single most useful signal when a server kills the
/// handshake mid-flight.
pub fn last_error_string() -> String {
    let mut parts: Vec<String> = Vec::new();
    // SAFETY: each call pops one error off the thread-local queue; the loop
    // terminates when the queue is empty (0).
    loop {
        let code = unsafe { ERR_get_error() };
        if code == 0 {
            break;
        }
        let mut buf = [0 as c_char; 256];
        // SAFETY: `buf` is a live 256-byte buffer for the call duration.
        unsafe {
            ERR_error_string_n(code, buf.as_mut_ptr(), buf.len());
        }
        let text = unsafe { CStr::from_ptr(buf.as_ptr()) }
            .to_string_lossy()
            .into_owned();
        parts.push(text);
        if parts.len() >= 8 {
            break;
        }
    }
    if parts.is_empty() {
        "(empty error queue)".to_string()
    } else {
        parts.join(" | ")
    }
}

/// ALPN wire encoding: for each protocol, one length byte + the bytes.
pub(crate) fn encode_alpn(protocols: &[&str]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    for proto in protocols {
        let bytes = proto.as_bytes();
        if bytes.len() > 255 {
            return Err(format!("ALPN protocol too long: {proto:?}"));
        }
        out.push(bytes.len() as u8);
        out.extend_from_slice(bytes);
    }
    Ok(out)
}
