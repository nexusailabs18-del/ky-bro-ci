//! BoringSSL-backed quinn crypto glue — the live H3/QUIC path.
//!
//! [`crate::quic`] molds the QUIC CRYPTO-frame ClientHello by driving
//! BoringSSL's QUIC API once and capturing the flight. This module goes the
//! whole way: it implements quinn's `crypto::ClientConfig` / `crypto::Session`
//! traits on top of a **live** QUIC-mode `SSL`, so the H3 path emits the exact
//! molded ClientHello in its first CRYPTO frame and every subsequent packet is
//! protected with keys BoringSSL derived itself.
//!
//! Structure (mirrors `quinn-proto/src/crypto/rustls.rs`):
//!
//! * [`BslClientConfig`] — `crypto::ClientConfig`; `start_session` builds a
//!   fresh QUIC-mode `SSL_CTX` per connection (persona-molded, TLS 1.3 only,
//!   GREASE off, ALPN `h3`), installs the real secret hooks, and drives one
//!   handshake step to emit the ClientHello eagerly.
//! * [`QuicClientSession`] — `crypto::Session`; feeds CRYPTO frames through
//!   `SSL_provide_quic_data` + `SSL_do_handshake`, drains the flight captured by
//!   the `add_handshake_data` hook, and reports Handshake / 1-RTT keys to quinn
//!   at the right moment.
//! * [`RingPacketKey`] / [`RingHeaderKey`] — `crypto::PacketKey` /
//!   `crypto::HeaderKey` on top of `ring`'s AEAD + QUIC header-protection
//!   primitives (same construction as rustls' ring provider).
//! * [`initial_keys`] — RFC 9001 §5.2 initial keys derived from the
//!   destination connection ID (BoringSSL's QUIC mode never pushes
//!   initial-level secrets through the hooks).
//!
//! The hooks find their per-`SSL` state through a process-global map keyed by
//! the `SSL` pointer ([`STATES`]).
//!
//! **Locking rule (W98A R1):** neither the `STATES` map lock nor a per-`SSL`
//! state lock is ever held across a call back into BoringSSL
//! (`SSL_do_handshake`, `SSL_provide_quic_data`,
//! `SSL_process_quic_post_handshake`, …). Those functions re-enter both locks
//! through the `set_read_secret` / `set_write_secret` / `add_handshake_data`
//! hooks, and a `std` mutex is not reentrant — holding one across the call
//! self-deadlocks and wedges quinn's executor (every live H3 connection hung).
//! [`QuicClientSession::read_handshake`] therefore takes the state lock only to
//! read the `SSL` pointer *before* the call and to collect the hooks' results
//! *after* it returns; every other `Session` method likewise holds no lock
//! across any BoringSSL call.

use std::any::Any;
use std::collections::HashMap;
use std::ffi::{c_char, c_int, c_uchar, c_uint, c_void};
use std::io;
use std::sync::{Arc, Mutex, OnceLock, Weak};

use bytes::BytesMut;
use quinn_proto::crypto::{
    self, CryptoError, ExportKeyingMaterialError, HeaderKey, KeyPair, Keys, PacketKey, Session,
    UnsupportedVersion,
};
use quinn_proto::transport_parameters::TransportParameters;
use quinn_proto::{ConnectError, ConnectionId, Side, TransportError, TransportErrorCode};
use ring::aead;

use crate::quic::{quic_ctx, setup_quic_ssl_extras, SslQuicMethod};
use crate::{CryptoBuffer, Ssl, SslCipher, SslCtx, TlsPersona};

// ---------------------------------------------------------------------------
// FFI — BoringSSL QUIC API (not declared in lib.rs: the TCP path never uses it)
// ---------------------------------------------------------------------------

extern "C" {
    #[link_name = "kyv_bsl_SSL_do_handshake"]
    fn SSL_do_handshake(ssl: *mut Ssl) -> c_int;
    #[link_name = "kyv_bsl_SSL_set_connect_state"]
    fn SSL_set_connect_state(ssl: *mut Ssl);
    #[link_name = "kyv_bsl_SSL_set_quic_method"]
    fn SSL_set_quic_method(ssl: *mut Ssl, method: *const SslQuicMethod) -> c_int;
    #[link_name = "kyv_bsl_SSL_set_quic_transport_params"]
    fn SSL_set_quic_transport_params(ssl: *mut Ssl, params: *const c_uchar, params_len: usize)
        -> c_int;
    #[link_name = "kyv_bsl_SSL_new"]
    fn SSL_new(ctx: *mut SslCtx) -> *mut Ssl;
    #[link_name = "kyv_bsl_SSL_free"]
    fn SSL_free(ssl: *mut Ssl);
    #[link_name = "kyv_bsl_SSL_CTX_free"]
    fn SSL_CTX_free(ctx: *mut SslCtx);
    #[link_name = "kyv_bsl_SSL_get0_alpn_selected"]
    fn SSL_get0_alpn_selected(
        ssl: *const Ssl,
        out_data: *mut *const c_uchar,
        out_len: *mut c_uint,
    );
    #[link_name = "kyv_bsl_SSL_quic_read_level"]
    fn SSL_quic_read_level(ssl: *const Ssl) -> c_int;
    #[link_name = "kyv_bsl_SSL_provide_quic_data"]
    fn SSL_provide_quic_data(
        ssl: *mut Ssl,
        level: c_int,
        data: *const c_uchar,
        len: usize,
    ) -> c_int;
    #[link_name = "kyv_bsl_SSL_process_quic_post_handshake"]
    fn SSL_process_quic_post_handshake(ssl: *mut Ssl) -> c_int;
    #[link_name = "kyv_bsl_SSL_get_peer_quic_transport_params"]
    fn SSL_get_peer_quic_transport_params(
        ssl: *const Ssl,
        out_params: *mut *const c_uchar,
        out_params_len: *mut usize,
    );
    #[link_name = "kyv_bsl_SSL_is_init_finished"]
    fn SSL_is_init_finished(ssl: *const Ssl) -> c_int;
    #[link_name = "kyv_bsl_SSL_get_error"]
    fn SSL_get_error(ssl: *const Ssl, ret_code: c_int) -> c_int;
    #[link_name = "kyv_bsl_SSL_CIPHER_get_protocol_id"]
    fn SSL_CIPHER_get_protocol_id(cipher: *const SslCipher) -> c_uint;
    #[link_name = "kyv_bsl_SSL_export_keying_material"]
    fn SSL_export_keying_material(
        ssl: *mut Ssl,
        out: *mut c_uchar,
        out_len: usize,
        label: *const c_char,
        label_len: usize,
        context: *const c_uchar,
        context_len: usize,
        use_context: c_int,
    ) -> c_int;
    #[link_name = "kyv_bsl_SSL_get0_peer_certificates"]
    fn SSL_get0_peer_certificates(ssl: *const Ssl) -> *const OpenStack;
    #[link_name = "kyv_bsl_OPENSSL_sk_num"]
    fn OPENSSL_sk_num(sk: *const OpenStack) -> usize;
    #[link_name = "kyv_bsl_OPENSSL_sk_value"]
    fn OPENSSL_sk_value(sk: *const OpenStack, i: usize) -> *const c_void;
    #[link_name = "kyv_bsl_CRYPTO_BUFFER_data"]
    fn CRYPTO_BUFFER_data(buf: *const CryptoBuffer) -> *const c_uchar;
    #[link_name = "kyv_bsl_CRYPTO_BUFFER_len"]
    fn CRYPTO_BUFFER_len(buf: *const CryptoBuffer) -> usize;
    #[link_name = "kyv_bsl_HKDF_extract"]
    fn HKDF_extract(
        out_key: *mut c_uchar,
        out_len: *mut usize,
        digest: *const EvpMd,
        secret: *const c_uchar,
        secret_len: usize,
        salt: *const c_uchar,
        salt_len: usize,
    ) -> c_int;
    #[link_name = "kyv_bsl_HKDF_expand"]
    fn HKDF_expand(
        out_key: *mut c_uchar,
        out_len: usize,
        digest: *const EvpMd,
        prk: *const c_uchar,
        prk_len: usize,
        info: *const c_uchar,
        info_len: usize,
    ) -> c_int;
    #[link_name = "kyv_bsl_EVP_sha256"]
    fn EVP_sha256() -> *const EvpMd;
    #[link_name = "kyv_bsl_EVP_sha384"]
    fn EVP_sha384() -> *const EvpMd;
}

/// `EVP_MD` — opaque hash algorithm handle.
pub enum EvpMd {}

/// `OPENSSL_STACK` — opaque stack handle (`STACK_OF(CRYPTO_BUFFER)`).
pub enum OpenStack {}

/// `enum ssl_encryption_level_t` values we care about. Level 1 (early data)
/// never occurs: 0-RTT is not enabled on the QUIC path.
const SSL_ENCRYPTION_INITIAL: c_int = 0;
const SSL_ENCRYPTION_HANDSHAKE: c_int = 2;
const SSL_ENCRYPTION_APPLICATION: c_int = 3;

/// `SSL_ERROR_WANT_READ` — `SSL_do_handshake` needs more CRYPTO frames.
const SSL_ERROR_WANT_READ: c_int = 2;

/// `SSL_AD_*` — TLS alert descriptions (for `crypto` transport errors).
const SSL_AD_CLOSE_NOTIFY: u8 = 0;
const SSL_AD_UNEXPECTED_MESSAGE: u8 = 10;
const SSL_AD_BAD_RECORD_MAC: u8 = 20;
const SSL_AD_DECRYPTION_FAILED: u8 = 21;
const SSL_AD_RECORD_OVERFLOW: u8 = 22;
const SSL_AD_DECOMPRESSION_FAILURE: u8 = 30;
const SSL_AD_HANDSHAKE_FAILURE: u8 = 40;
const SSL_AD_NO_CERTIFICATE: u8 = 41;
const SSL_AD_BAD_CERTIFICATE: u8 = 42;
const SSL_AD_UNSUPPORTED_CERTIFICATE: u8 = 43;
const SSL_AD_CERTIFICATE_REVOKED: u8 = 44;
const SSL_AD_CERTIFICATE_EXPIRED: u8 = 45;
const SSL_AD_CERTIFICATE_UNKNOWN: u8 = 46;
const SSL_AD_ILLEGAL_PARAMETER: u8 = 47;
const SSL_AD_UNKNOWN_CA: u8 = 48;
const SSL_AD_ACCESS_DENIED: u8 = 49;
const SSL_AD_DECODE_ERROR: u8 = 50;
const SSL_AD_DECRYPT_ERROR: u8 = 51;
const SSL_AD_PROTOCOL_VERSION: u8 = 70;
const SSL_AD_INTERNAL_ERROR: u8 = 80;
const SSL_AD_USER_CANCELLED: u8 = 90;
const SSL_AD_NO_RENEGOTIATION: u8 = 100;
const SSL_AD_MISSING_EXTENSION: u8 = 109;
const SSL_AD_UNSUPPORTED_EXTENSION: u8 = 110;
const SSL_AD_CERTIFICATE_UNOBTAINABLE: u8 = 111;
const SSL_AD_UNRECOGNIZED_NAME: u8 = 112;
const SSL_AD_BAD_CERTIFICATE_STATUS_RESPONSE: u8 = 113;
const SSL_AD_UNKNOWN_PSK_IDENTITY: u8 = 115;
const SSL_AD_CERTIFICATE_REQUIRED: u8 = 116;
const SSL_AD_NO_APPLICATION_PROTOCOL: u8 = 120;

/// Human-readable name for a TLS alert description (RFC 8446 §6.2), used to
/// make the transport error's reason string self-documenting.
fn alert_name(alert: u8) -> &'static str {
    match alert {
        SSL_AD_CLOSE_NOTIFY => "close_notify",
        SSL_AD_UNEXPECTED_MESSAGE => "unexpected_message",
        SSL_AD_BAD_RECORD_MAC => "bad_record_mac",
        SSL_AD_DECRYPTION_FAILED => "decryption_failed",
        SSL_AD_RECORD_OVERFLOW => "record_overflow",
        SSL_AD_DECOMPRESSION_FAILURE => "decompression_failure",
        SSL_AD_HANDSHAKE_FAILURE => "handshake_failure",
        SSL_AD_NO_CERTIFICATE => "no_certificate",
        SSL_AD_BAD_CERTIFICATE => "bad_certificate",
        SSL_AD_UNSUPPORTED_CERTIFICATE => "unsupported_certificate",
        SSL_AD_CERTIFICATE_REVOKED => "certificate_revoked",
        SSL_AD_CERTIFICATE_EXPIRED => "certificate_expired",
        SSL_AD_CERTIFICATE_UNKNOWN => "certificate_unknown",
        SSL_AD_ILLEGAL_PARAMETER => "illegal_parameter",
        SSL_AD_UNKNOWN_CA => "unknown_ca",
        SSL_AD_ACCESS_DENIED => "access_denied",
        SSL_AD_DECODE_ERROR => "decode_error",
        SSL_AD_DECRYPT_ERROR => "decrypt_error",
        SSL_AD_PROTOCOL_VERSION => "protocol_version",
        SSL_AD_INTERNAL_ERROR => "internal_error",
        SSL_AD_USER_CANCELLED => "user_canceled",
        SSL_AD_NO_RENEGOTIATION => "no_renegotiation",
        SSL_AD_MISSING_EXTENSION => "missing_extension",
        SSL_AD_UNSUPPORTED_EXTENSION => "unsupported_extension",
        SSL_AD_CERTIFICATE_UNOBTAINABLE => "certificate_unobtainable",
        SSL_AD_UNRECOGNIZED_NAME => "unrecognized_name",
        SSL_AD_BAD_CERTIFICATE_STATUS_RESPONSE => "bad_certificate_status_response",
        SSL_AD_UNKNOWN_PSK_IDENTITY => "unknown_psk_identity",
        SSL_AD_CERTIFICATE_REQUIRED => "certificate_required",
        SSL_AD_NO_APPLICATION_PROTOCOL => "no_application_protocol",
        _ => "unrecognized",
    }
}

// ---------------------------------------------------------------------------
// HKDF helpers (BoringSSL's HKDF_extract/HKDF_expand)
// ---------------------------------------------------------------------------

/// Hash algorithms used by the TLS 1.3 cipher suites we support.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Hash {
    Sha256,
    Sha384,
}

impl Hash {
    /// SAFETY: returns a static `EVP_MD` owned by BoringSSL.
    unsafe fn md(self) -> *const EvpMd {
        match self {
            Hash::Sha256 => unsafe { EVP_sha256() },
            Hash::Sha384 => unsafe { EVP_sha384() },
        }
    }

    fn len(self) -> usize {
        match self {
            Hash::Sha256 => 32,
            Hash::Sha384 => 48,
        }
    }
}

/// HKDF-Extract (RFC 5869). Note BoringSSL's argument order: the **secret**
/// (IKM) comes before the **salt**.
fn hkdf_extract(hash: Hash, salt: &[u8], ikm: &[u8], out: &mut [u8]) -> bool {
    let mut out_len = out.len();
    // SAFETY: `out` is live for `out.len()` bytes; `salt`/`ikm` are live slices.
    let ok = unsafe {
        HKDF_extract(
            out.as_mut_ptr(),
            &mut out_len,
            hash.md(),
            ikm.as_ptr(),
            ikm.len(),
            salt.as_ptr(),
            salt.len(),
        )
    } == 1;
    ok && out_len == out.len()
}

/// HKDF-Expand (RFC 5869).
fn hkdf_expand(hash: Hash, prk: &[u8], info: &[u8], out: &mut [u8]) -> bool {
    // SAFETY: `out` is live for `out.len()` bytes; `prk`/`info` are live slices.
    let ok = unsafe {
        HKDF_expand(
            out.as_mut_ptr(),
            out.len(),
            hash.md(),
            prk.as_ptr(),
            prk.len(),
            info.as_ptr(),
            info.len(),
        )
    } == 1;
    ok
}

/// HKDF-Expand-Label (RFC 8446 §7.1): `"tls13 " + label`, empty context.
fn hkdf_expand_label(hash: Hash, secret: &[u8], label: &[u8], out: &mut [u8]) -> bool {
    const LABEL_PREFIX: &[u8] = b"tls13 ";
    if 2 + 1 + LABEL_PREFIX.len() + label.len() + 1 > u16::MAX as usize {
        return false;
    }
    let mut info = Vec::with_capacity(2 + 1 + LABEL_PREFIX.len() + label.len() + 1);
    info.extend_from_slice(&(out.len() as u16).to_be_bytes());
    info.push((LABEL_PREFIX.len() + label.len()) as u8);
    info.extend_from_slice(LABEL_PREFIX);
    info.extend_from_slice(label);
    info.push(0);
    hkdf_expand(hash, secret, &info, out)
}

// ---------------------------------------------------------------------------
// QUIC version → initial salt / key-derivation labels
// ---------------------------------------------------------------------------

/// QUIC protocol version, as far as the TLS layer is concerned.
///
/// quinn maps draft-29..32 and v1 to these two variants (see
/// `quinn_proto::crypto::rustls::interpret_version`); v2 is treated as v1 by
/// quinn 0.11, so we mirror that exactly.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Version {
    /// Draft versions 29, 30, 31 and 32.
    V1Draft,
    /// RFC 9000 version 1.
    V1,
}

impl Version {
    fn initial_salt(self) -> &'static [u8; 20] {
        match self {
            // https://datatracker.ietf.org/doc/html/draft-ietf-quic-tls-32#section-5.2
            Self::V1Draft => &[
                0xaf, 0xbf, 0xec, 0x28, 0x99, 0x93, 0xd2, 0x4c, 0x9e, 0x97, 0x86, 0xf1, 0x9c, 0x61,
                0x11, 0xe0, 0x43, 0x90, 0xa8, 0x99,
            ],
            // https://www.rfc-editor.org/rfc/rfc9001.html#name-initial-secrets
            Self::V1 => &[
                0x38, 0x76, 0x2c, 0xf7, 0xf5, 0x59, 0x34, 0xb3, 0x4d, 0x17, 0x9a, 0xe6, 0xa4, 0xc8,
                0x0c, 0xad, 0xcc, 0xbb, 0x7f, 0x0a,
            ],
        }
    }

    fn packet_key_label(self) -> &'static [u8] {
        match self {
            Self::V1Draft | Self::V1 => b"quic key",
        }
    }

    fn packet_iv_label(self) -> &'static [u8] {
        match self {
            Self::V1Draft | Self::V1 => b"quic iv",
        }
    }

    fn header_key_label(self) -> &'static [u8] {
        match self {
            Self::V1Draft | Self::V1 => b"quic hp",
        }
    }

    fn key_update_label(self) -> &'static [u8] {
        match self {
            Self::V1Draft | Self::V1 => b"quic ku",
        }
    }

    fn retry_key(self) -> &'static [u8; 16] {
        match self {
            Self::V1Draft => &[
                0xcc, 0xce, 0x18, 0x7e, 0xd0, 0x9a, 0x09, 0xd0, 0x57, 0x28, 0x15, 0x5a, 0x6c, 0xb9,
                0x6b, 0xe1,
            ],
            Self::V1 => &[
                0xbe, 0x0c, 0x69, 0x0b, 0x9f, 0x66, 0x57, 0x5a, 0x1d, 0x76, 0x6b, 0x54, 0xe3, 0x68,
                0xc8, 0x4e,
            ],
        }
    }

    fn retry_nonce(self) -> &'static [u8; 12] {
        match self {
            Self::V1Draft => &[
                0xe5, 0x49, 0x30, 0xf9, 0x7f, 0x21, 0x36, 0xf0, 0x53, 0x0a, 0x8c, 0x1c,
            ],
            Self::V1 => &[
                0x46, 0x15, 0x99, 0xd3, 0x5d, 0x63, 0x2b, 0xf2, 0x23, 0x98, 0x25, 0xbb,
            ],
        }
    }
}

/// `quinn_proto::crypto::rustls::interpret_version`, mirrored.
fn interpret_version(version: u32) -> Result<Version, UnsupportedVersion> {
    match version {
        0xff00_001d..=0xff00_0020 => Ok(Version::V1Draft),
        0x0000_0001 | 0xff00_0021..=0xff00_0022 => Ok(Version::V1),
        _ => Err(UnsupportedVersion),
    }
}

// ---------------------------------------------------------------------------
// Cipher suites (IANA id → ring AEAD / header-protection algorithms + limits)
// ---------------------------------------------------------------------------

/// One TLS 1.3 cipher suite, resolved to the `ring` primitives quinn needs.
#[derive(Clone, Copy, Debug)]
struct Suite {
    /// IANA cipher suite id (0x1301/0x1302/0x1303).
    id: u16,
    aead: &'static aead::Algorithm,
    hp: &'static aead::quic::Algorithm,
    hash: Hash,
    /// `aead.key_len()`.
    key_len: usize,
    /// RFC 9001 §6.6 / draft-irtf-cfrg-aead-limits.
    confidentiality_limit: u64,
    integrity_limit: u64,
}

/// `TLS_AES_128_GCM_SHA256` — also the mandatory QUIC initial suite.
const SUITE_AES_128: Suite = Suite {
    id: 0x1301,
    aead: &aead::AES_128_GCM,
    hp: &aead::quic::AES_128,
    hash: Hash::Sha256,
    key_len: 16,
    // rustls' ring provider: 2^23 for both AES-GCM suites.
    confidentiality_limit: 1 << 23,
    integrity_limit: 1 << 52,
};

/// `TLS_AES_256_GCM_SHA384`.
const SUITE_AES_256: Suite = Suite {
    id: 0x1302,
    aead: &aead::AES_256_GCM,
    hp: &aead::quic::AES_256,
    hash: Hash::Sha384,
    key_len: 32,
    confidentiality_limit: 1 << 23,
    integrity_limit: 1 << 52,
};

/// `TLS_CHACHA20_POLY1305_SHA256`.
const SUITE_CHACHA20: Suite = Suite {
    id: 0x1303,
    aead: &aead::CHACHA20_POLY1305,
    hp: &aead::quic::CHACHA20,
    hash: Hash::Sha256,
    key_len: 32,
    // RFC 9001 §6.6: no confidentiality limit for ChaCha20-Poly1305.
    confidentiality_limit: u64::MAX,
    integrity_limit: 1 << 36,
};

fn suite_for_id(id: u16) -> Option<Suite> {
    let suite = match id {
        0x1301 => SUITE_AES_128,
        0x1302 => SUITE_AES_256,
        0x1303 => SUITE_CHACHA20,
        _ => return None,
    };
    // The table is hand-written; make sure the arms and the `id` fields agree.
    debug_assert_eq!(suite.id, id, "cipher suite table is inconsistent");
    Some(suite)
}

// ---------------------------------------------------------------------------
// Packet / header protection keys (ring)
// ---------------------------------------------------------------------------

/// AEAD packet key: `iv ^ packet_number` nonce, 16-byte tag appended on seal.
struct RingPacketKey {
    key: aead::LessSafeKey,
    iv: [u8; aead::NONCE_LEN],
    confidentiality_limit: u64,
    integrity_limit: u64,
}

impl RingPacketKey {
    fn new(suite: Suite, key: &[u8], iv: &[u8]) -> Result<Self, String> {
        if key.len() != suite.key_len {
            return Err(format!(
                "packet key length {} != suite {}",
                key.len(),
                suite.key_len
            ));
        }
        if iv.len() != aead::NONCE_LEN {
            return Err(format!("packet iv length {} != 12", iv.len()));
        }
        let unbound = aead::UnboundKey::new(suite.aead, key)
            .map_err(|_| "ring: could not create AEAD key".to_string())?;
        let mut nonce_iv = [0u8; aead::NONCE_LEN];
        nonce_iv.copy_from_slice(iv);
        Ok(Self {
            key: aead::LessSafeKey::new(unbound),
            iv: nonce_iv,
            confidentiality_limit: suite.confidentiality_limit,
            integrity_limit: suite.integrity_limit,
        })
    }

    /// `iv ^ pn`, where `pn` is the 96-bit big-endian packet number.
    fn nonce(&self, packet_number: u64) -> aead::Nonce {
        let mut nonce = self.iv;
        for (i, b) in packet_number.to_be_bytes().iter().enumerate() {
            nonce[aead::NONCE_LEN - 8 + i] ^= *b;
        }
        aead::Nonce::assume_unique_for_key(nonce)
    }
}

impl crypto::PacketKey for RingPacketKey {
    fn encrypt(&self, packet: u64, buf: &mut [u8], header_len: usize) {
        let (header, payload_tag) = buf.split_at_mut(header_len);
        let (payload, tag_storage) = payload_tag.split_at_mut(payload_tag.len() - self.tag_len());
        let tag = self
            .key
            .seal_in_place_separate_tag(self.nonce(packet), aead::Aad::from(header), payload)
            .expect("AEAD seal of a correctly sized QUIC payload");
        tag_storage.copy_from_slice(tag.as_ref());
    }

    fn decrypt(
        &self,
        packet: u64,
        header: &[u8],
        payload: &mut BytesMut,
    ) -> Result<(), CryptoError> {
        let plain = self
            .key
            .open_in_place(self.nonce(packet), aead::Aad::from(header), payload.as_mut())
            .map_err(|_| CryptoError)?;
        let plain_len = plain.len();
        payload.truncate(plain_len);
        Ok(())
    }

    fn tag_len(&self) -> usize {
        self.key.algorithm().tag_len()
    }

    fn confidentiality_limit(&self) -> u64 {
        self.confidentiality_limit
    }

    fn integrity_limit(&self) -> u64 {
        self.integrity_limit
    }
}

/// Header-protection key (RFC 9001 §5.4): AES-ECB / ChaCha20 mask over the
/// first byte's low bits and the packet number.
struct RingHeaderKey {
    key: aead::quic::HeaderProtectionKey,
    sample_len: usize,
}

impl RingHeaderKey {
    fn new(suite: Suite, key: &[u8]) -> Result<Self, String> {
        if key.len() != suite.key_len {
            return Err(format!(
                "header key length {} != suite {}",
                key.len(),
                suite.key_len
            ));
        }
        let key = aead::quic::HeaderProtectionKey::new(suite.hp, key)
            .map_err(|_| "ring: could not create header protection key".to_string())?;
        Ok(Self {
            sample_len: key.algorithm().sample_len(),
            key,
        })
    }

    /// RFC 9001 §5.4.1 "Header Protection Application", verbatim.
    ///
    /// `masked` selects the unmasking variant, which must derive the packet
    /// number length from the *unmasked* first byte.
    fn xor_in_place(&self, sample: &[u8], first: &mut u8, packet_number: &mut [u8], masked: bool) {
        let mask = self
            .key
            .new_mask(sample)
            .expect("sample of the algorithm's length");
        let (first_mask, pn_mask) = mask.split_first().expect("non-empty mask");
        if packet_number.len() > pn_mask.len() {
            return;
        }

        const LONG_HEADER_FORM: u8 = 0x80;
        let bits = if *first & LONG_HEADER_FORM == LONG_HEADER_FORM {
            0x0f // Long header: 4 bits masked
        } else {
            0x1f // Short header: 5 bits masked
        };

        let first_plain = if masked {
            *first ^ (first_mask & bits)
        } else {
            *first
        };
        let pn_len = (first_plain & 0x03) as usize + 1;

        *first ^= first_mask & bits;
        for (dst, m) in packet_number.iter_mut().zip(pn_mask).take(pn_len) {
            *dst ^= m;
        }
    }
}

impl crypto::HeaderKey for RingHeaderKey {
    fn decrypt(&self, pn_offset: usize, packet: &mut [u8]) {
        let (header, sample) = packet.split_at_mut(pn_offset + 4);
        let (first, rest) = header.split_at_mut(1);
        let pn_end = std::cmp::min(pn_offset + 3, rest.len());
        self.xor_in_place(
            &sample[..self.sample_len],
            &mut first[0],
            &mut rest[pn_offset - 1..pn_end],
            true,
        );
    }

    fn encrypt(&self, pn_offset: usize, packet: &mut [u8]) {
        let (header, sample) = packet.split_at_mut(pn_offset + 4);
        let (first, rest) = header.split_at_mut(1);
        let pn_end = std::cmp::min(pn_offset + 3, rest.len());
        self.xor_in_place(
            &sample[..self.sample_len],
            &mut first[0],
            &mut rest[pn_offset - 1..pn_end],
            false,
        );
    }

    fn sample_size(&self) -> usize {
        self.sample_len
    }
}

/// Derive the packet-protection key for one direction from a traffic secret.
///
/// Key updates (RFC 9001 §6.1) only rotate packet keys, so this is all
/// `next_1rtt_keys` needs.
fn packet_key(
    suite: Suite,
    version: Version,
    secret: &[u8],
) -> Result<Box<dyn PacketKey>, String> {
    let mut key = vec![0u8; suite.key_len];
    if !hkdf_expand_label(suite.hash, secret, version.packet_key_label(), &mut key) {
        return Err("HKDF-Expand-Label(quic key) failed".to_string());
    }
    let mut iv = [0u8; aead::NONCE_LEN];
    if !hkdf_expand_label(suite.hash, secret, version.packet_iv_label(), &mut iv) {
        return Err("HKDF-Expand-Label(quic iv) failed".to_string());
    }
    Ok(Box::new(RingPacketKey::new(suite, &key, &iv)?))
}

/// Derive the packet + header keys for one direction from a traffic secret.
fn directional_keys(
    suite: Suite,
    version: Version,
    secret: &[u8],
) -> Result<(Box<dyn HeaderKey>, Box<dyn PacketKey>), String> {
    let packet = packet_key(suite, version, secret)?;
    let mut hp = vec![0u8; suite.key_len];
    if !hkdf_expand_label(suite.hash, secret, version.header_key_label(), &mut hp) {
        return Err("HKDF-Expand-Label(quic hp) failed".to_string());
    }
    let header: Box<dyn HeaderKey> = Box::new(RingHeaderKey::new(suite, &hp)?);
    Ok((header, packet))
}

/// Build a bidirectional [`Keys`] from the client/server traffic secrets.
fn keys_from_secrets(
    suite: Suite,
    version: Version,
    client_secret: &[u8],
    server_secret: &[u8],
    side: Side,
) -> Result<Keys, String> {
    let (local_secret, remote_secret) = match side {
        Side::Client => (client_secret, server_secret),
        Side::Server => (server_secret, client_secret),
    };
    let (local_header, local_packet) = directional_keys(suite, version, local_secret)?;
    let (remote_header, remote_packet) = directional_keys(suite, version, remote_secret)?;
    Ok(Keys {
        header: KeyPair {
            local: local_header,
            remote: remote_header,
        },
        packet: KeyPair {
            local: local_packet,
            remote: remote_packet,
        },
    })
}

/// RFC 9001 §5.2 initial keys, derived from the client's initial destination
/// connection ID. Always `TLS_AES_128_GCM_SHA256`.
///
/// BoringSSL's QUIC mode never pushes initial-level secrets through the hooks
/// (the null-cipher branch is skipped when `quic_method != nullptr`), so the
/// QUIC stack derives them locally — exactly like rustls' `Keys::initial`.
pub fn initial_keys(version: Version, dst_cid: &ConnectionId, side: Side) -> Keys {
    const CLIENT_LABEL: &[u8] = b"client in";
    const SERVER_LABEL: &[u8] = b"server in";
    let suite = SUITE_AES_128;
    let salt = version.initial_salt();

    // initial_secret = HKDF-Extract(salt, dcid)
    let mut initial_secret = vec![0u8; suite.hash.len()];
    assert!(
        hkdf_extract(suite.hash, salt, dst_cid, &mut initial_secret),
        "HKDF-Extract for the QUIC initial secret"
    );

    let mut client_secret = vec![0u8; suite.hash.len()];
    let mut server_secret = vec![0u8; suite.hash.len()];
    assert!(
        hkdf_expand_label(suite.hash, &initial_secret, CLIENT_LABEL, &mut client_secret),
        "HKDF-Expand-Label(client in)"
    );
    assert!(
        hkdf_expand_label(suite.hash, &initial_secret, SERVER_LABEL, &mut server_secret),
        "HKDF-Expand-Label(server in)"
    );

    keys_from_secrets(suite, version, &client_secret, &server_secret, side)
        .expect("initial keys from RFC 9001 §5.2 secrets")
}

/// RFC 9001 §5.8 Retry integrity tag verification.
pub fn is_valid_retry(
    version: Version,
    orig_dst_cid: &ConnectionId,
    header: &[u8],
    payload: &[u8],
) -> bool {
    let tag_start = match payload.len().checked_sub(16) {
        Some(x) => x,
        None => return false,
    };

    let mut pseudo_packet = Vec::with_capacity(1 + orig_dst_cid.len() + header.len() + payload.len());
    pseudo_packet.push(orig_dst_cid.len() as u8);
    pseudo_packet.extend_from_slice(orig_dst_cid);
    pseudo_packet.extend_from_slice(header);
    let tag_start = tag_start + pseudo_packet.len();
    pseudo_packet.extend_from_slice(payload);

    let (nonce, key) = (version.retry_nonce(), version.retry_key());
    let nonce = aead::Nonce::assume_unique_for_key(*nonce);
    let key = match aead::UnboundKey::new(&aead::AES_128_GCM, key) {
        Ok(k) => aead::LessSafeKey::new(k),
        Err(_) => return false,
    };

    let (aad, tag) = pseudo_packet.split_at_mut(tag_start);
    key.open_in_place(nonce, aead::Aad::from(aad), tag).is_ok()
}

// ---------------------------------------------------------------------------
// Per-SSL session state + the QUIC hooks
// ---------------------------------------------------------------------------

/// Per-`SSL` QUIC session state, shared between the BoringSSL hooks (which only
/// have the raw `SSL` pointer) and the owning [`QuicClientSession`].
///
/// `Send` is implemented manually: the `SSL`/`SSL_CTX` pointers are only ever
/// dereferenced while the owning session is alive, and quinn serializes access
/// to a connection's crypto session (same contract as rustls'
/// `ClientConnection`).
struct SessionState {
    ssl: *mut Ssl,
    ctx: *mut SslCtx,
    version: Version,
    /// Handshake flight chunks captured by `add_handshake_data`, not yet
    /// drained into a CRYPTO frame by `write_handshake`.
    pending: Vec<(c_int, Vec<u8>)>,
    /// Negotiated cipher suite (learned from the secret hooks' `SSL_CIPHER`).
    suite: Option<Suite>,
    /// Handshake-level traffic secrets: (client, server).
    hs_secrets: Option<(Vec<u8>, Vec<u8>)>,
    /// Application-level traffic secrets: (client, server). Advanced in place by
    /// one key update each time quinn asks for the next 1-RTT keys.
    app_secrets: Option<(Vec<u8>, Vec<u8>)>,
    /// Whether Handshake keys have been reported to quinn.
    reported_hs: bool,
    /// Whether 1-RTT keys have been reported to quinn.
    reported_app: bool,
    /// Whether `handshake_data()` has been reported.
    got_handshake_data: bool,
    /// Negotiated ALPN protocol.
    alpn: Option<Vec<u8>>,
    /// Peer's raw `quic_transport_parameters` extension bytes.
    peer_params: Option<Vec<u8>>,
    /// Last TLS alert description seen.
    alert: Option<u8>,
    /// Last fatal TLS error string.
    error: Option<String>,
}

// SAFETY: see the type's docs — the pointers are only used by the owning
// session, and quinn never touches a connection's crypto session concurrently.
unsafe impl Send for SessionState {}

impl SessionState {
    fn new(ssl: *mut Ssl, ctx: *mut SslCtx, version: Version) -> Self {
        Self {
            ssl,
            ctx,
            version,
            pending: Vec::new(),
            suite: None,
            hs_secrets: None,
            app_secrets: None,
            reported_hs: false,
            reported_app: false,
            got_handshake_data: false,
            alpn: None,
            peer_params: None,
            alert: None,
            error: None,
        }
    }

    /// The highest encryption level quinn is currently allowed to send in.
    fn reported_level(&self) -> c_int {
        if self.reported_app {
            SSL_ENCRYPTION_APPLICATION
        } else if self.reported_hs {
            SSL_ENCRYPTION_HANDSHAKE
        } else {
            SSL_ENCRYPTION_INITIAL
        }
    }

    /// Record a traffic secret handed over by `set_read_secret`/`set_write_secret`.
    fn set_secret(&mut self, level: c_int, suite_id: u16, secret: Vec<u8>, write: bool) -> bool {
        if let Some(suite) = suite_for_id(suite_id) {
            self.suite = Some(suite);
        }
        let slot = match level {
            SSL_ENCRYPTION_HANDSHAKE => self.hs_secrets.get_or_insert_with(Default::default),
            SSL_ENCRYPTION_APPLICATION => self.app_secrets.get_or_insert_with(Default::default),
            // Initial-level secrets never arrive here (BoringSSL skips the
            // null-cipher branch in QUIC mode); 0-RTT is not enabled.
            _ => return true,
        };
        if write {
            slot.0 = secret;
        } else {
            slot.1 = secret;
        }
        true
    }

    /// Advance the stored application secrets by one key update (RFC 9001 §6.1).
    fn advance_app_secrets(&mut self) -> bool {
        let Some(suite) = self.suite else { return false };
        let Some((client, server)) = self.app_secrets.as_mut() else {
            return false;
        };
        let mut next = vec![0u8; suite.hash.len()];
        if !hkdf_expand_label(suite.hash, client, self.version.key_update_label(), &mut next) {
            self.error = Some("HKDF-Expand-Label(quic ku) failed".to_string());
            return false;
        }
        *client = next;
        let mut next = vec![0u8; suite.hash.len()];
        if !hkdf_expand_label(suite.hash, server, self.version.key_update_label(), &mut next) {
            self.error = Some("HKDF-Expand-Label(quic ku) failed".to_string());
            return false;
        }
        *server = next;
        true
    }

    /// Refresh the cached ALPN / peer transport parameters from the `SSL`.
    fn refresh(&mut self) {
        // SAFETY: `self.ssl` is live; the returned pointers alias SSL-owned
        // buffers that outlive this call (we copy them immediately).
        unsafe {
            let mut data: *const c_uchar = std::ptr::null();
            let mut len: c_uint = 0;
            SSL_get0_alpn_selected(self.ssl, &mut data, &mut len);
            if !data.is_null() && len > 0 {
                self.alpn = Some(std::slice::from_raw_parts(data, len as usize).to_vec());
            }
            let mut params: *const c_uchar = std::ptr::null();
            let mut params_len: usize = 0;
            SSL_get_peer_quic_transport_params(self.ssl, &mut params, &mut params_len);
            if !params.is_null() && params_len > 0 {
                self.peer_params = Some(std::slice::from_raw_parts(params, params_len).to_vec());
            }
        }
    }

    /// Build a `TransportError` describing the TLS failure that just happened.
    fn tls_error(&mut self, context: &str) -> TransportError {
        let reason = self
            .error
            .take()
            .unwrap_or_else(|| crate::last_error_string());
        let (code, alert_desc) = match self.alert.take() {
            Some(alert) => (
                TransportErrorCode::crypto(alert),
                format!("alert {alert} ({})", alert_name(alert)),
            ),
            None => (
                TransportErrorCode::crypto(SSL_AD_INTERNAL_ERROR),
                "no TLS alert recorded".to_string(),
            ),
        };
        TransportError {
            code,
            frame: None,
            reason: format!("{context}: {reason} [{alert_desc}]"),
        }
    }

    /// `crypto::Session::write_handshake`: drain the flight BoringSSL produced
    /// and report key changes at the right moment.
    fn write_handshake(&mut self, buf: &mut Vec<u8>) -> Option<Keys> {
        let level = self.reported_level();
        // Drain every chunk BoringSSL has already encrypted at or below the
        // level quinn is currently sending in. quinn captures the outgoing
        // space at the top of its `write_crypto` loop iteration, *before* any
        // key upgrade, so the bytes drained here always go out in the space
        // they were encrypted for.
        let mut i = 0;
        while i < self.pending.len() {
            if self.pending[i].0 <= level {
                let (_, bytes) = self.pending.remove(i);
                buf.extend_from_slice(&bytes);
            } else {
                i += 1;
            }
        }

        // Then decide whether quinn may switch keys.
        if !self.reported_hs {
            if let Some((client, server)) = self.hs_secrets.clone() {
                self.reported_hs = true;
                return self.build_keys(&client, &server);
            }
        }
        if !self.reported_app {
            if let Some((client, server)) = self.app_secrets.clone() {
                self.reported_app = true;
                let keys = self.build_keys(&client, &server);
                // The keys we just handed over are generation 0; the stored
                // secrets advance so the next `next_1rtt_keys` yields gen 1.
                self.advance_app_secrets();
                return keys;
            }
        }
        None
    }

    fn build_keys(&mut self, client_secret: &[u8], server_secret: &[u8]) -> Option<Keys> {
        let suite = self.suite.unwrap_or(SUITE_AES_128);
        match keys_from_secrets(suite, self.version, client_secret, server_secret, Side::Client) {
            Ok(keys) => Some(keys),
            Err(e) => {
                self.error = Some(e);
                None
            }
        }
    }

    /// `crypto::Session::next_1rtt_keys`: the next key-update generation.
    fn next_1rtt_keys(&mut self) -> Option<KeyPair<Box<dyn PacketKey>>> {
        let suite = self.suite?;
        let (client, server) = self.app_secrets.clone()?;
        let local = packet_key(suite, self.version, &client).ok()?;
        let remote = packet_key(suite, self.version, &server).ok()?;
        self.advance_app_secrets();
        Some(KeyPair { local, remote })
    }

    /// `crypto::Session::peer_identity`: the peer's certificate chain (DER).
    ///
    /// An associated function (not a `&self` method) so the session side can
    /// drop the state lock before the BoringSSL getters run — W98A R1: no
    /// BoringSSL call happens while the state mutex is held.
    fn peer_identity(ssl: *mut Ssl) -> Option<Box<dyn Any>> {
        // SAFETY: `ssl` is live; the returned stack and its CRYPTO_BUFFERs
        // are SSL-owned and outlive this call (we copy the DER bytes).
        unsafe {
            let stack = SSL_get0_peer_certificates(ssl);
            if stack.is_null() {
                return None;
            }
            let count = OPENSSL_sk_num(stack);
            let mut chain: Vec<Vec<u8>> = Vec::with_capacity(count);
            for i in 0..count {
                let buf = OPENSSL_sk_value(stack, i) as *const CryptoBuffer;
                if buf.is_null() {
                    continue;
                }
                let data = CRYPTO_BUFFER_data(buf);
                let len = CRYPTO_BUFFER_len(buf);
                if data.is_null() || len == 0 {
                    continue;
                }
                chain.push(std::slice::from_raw_parts(data, len).to_vec());
            }
            if chain.is_empty() {
                None
            } else {
                Some(Box::new(chain))
            }
        }
    }

    /// `crypto::Session::transport_parameters`.
    fn transport_parameters(&self) -> Result<Option<TransportParameters>, TransportError> {
        match self.peer_params.as_deref() {
            None => Ok(None),
            Some(buf) => TransportParameters::read(Side::Client, &mut io::Cursor::new(buf))
                .map(Some)
                .map_err(TransportError::from),
        }
    }

    fn is_handshaking(&self) -> bool {
        // SAFETY: `self.ssl` is live.
        unsafe { SSL_is_init_finished(self.ssl) == 0 }
    }
}

/// Per-`SSL` state, keyed by the `SSL` pointer. Weak references: a session that
/// has been dropped takes its state with it.
static STATES: OnceLock<Mutex<HashMap<usize, Weak<Mutex<SessionState>>>>> = OnceLock::new();

fn states() -> &'static Mutex<HashMap<usize, Weak<Mutex<SessionState>>>> {
    STATES.get_or_init(|| Mutex::new(HashMap::new()))
}

fn register(ssl: *mut Ssl, state: &Arc<Mutex<SessionState>>) {
    if let Ok(mut map) = states().lock() {
        map.insert(ssl as usize, Arc::downgrade(state));
    }
}

fn unregister(ssl: *mut Ssl) {
    if let Ok(mut map) = states().lock() {
        map.remove(&(ssl as usize));
    }
}

/// Run `f` against the state registered for `ssl`.
///
/// The map lock is released before the state lock is taken, and neither is held
/// across a call back into BoringSSL: the hooks themselves run inside
/// `SSL_do_handshake` (and friends), so a lock held across such a call is
/// re-entered by the next hook → self-deadlock (W98A R1). Callers on the
/// session side must follow the same rule.
fn with_state<T>(ssl: *mut Ssl, f: impl FnOnce(&mut SessionState) -> T) -> Option<T> {
    let key = ssl as usize;
    let state = {
        let map = states().lock().ok()?;
        map.get(&key)?.upgrade()?
    };
    let mut guard = state.lock().ok()?;
    Some(f(&mut guard))
}

/// Shared body of `set_read_secret` / `set_write_secret`.
unsafe fn secret_hook(
    ssl: *mut Ssl,
    level: c_int,
    cipher: *const SslCipher,
    secret: *const c_uchar,
    secret_len: usize,
    write: bool,
) -> c_int {
    let suite_id = if cipher.is_null() {
        0
    } else {
        // SAFETY: `cipher` is a live SSL_CIPHER for the duration of the call.
        unsafe { SSL_CIPHER_get_protocol_id(cipher) as u16 }
    };
    let bytes = if secret.is_null() || secret_len == 0 {
        Vec::new()
    } else {
        // SAFETY: BoringSSL passes a valid `secret_len`-byte buffer.
        unsafe { std::slice::from_raw_parts(secret, secret_len) }.to_vec()
    };
    match with_state(ssl, |st| st.set_secret(level, suite_id, bytes, write)) {
        Some(ok) if ok => 1,
        // A missing state means the session was already dropped; accept and
        // drop the secret rather than aborting a handshake nobody is watching.
        _ => 1,
    }
}

unsafe extern "C" fn quic_set_read_secret(
    ssl: *mut Ssl,
    level: c_int,
    cipher: *const SslCipher,
    secret: *const c_uchar,
    secret_len: usize,
) -> c_int {
    // SAFETY: the hook contract guarantees live pointers.
    unsafe { secret_hook(ssl, level, cipher, secret, secret_len, false) }
}

unsafe extern "C" fn quic_set_write_secret(
    ssl: *mut Ssl,
    level: c_int,
    cipher: *const SslCipher,
    secret: *const c_uchar,
    secret_len: usize,
) -> c_int {
    // SAFETY: the hook contract guarantees live pointers.
    unsafe { secret_hook(ssl, level, cipher, secret, secret_len, true) }
}

unsafe extern "C" fn quic_add_handshake_data(
    ssl: *mut Ssl,
    level: c_int,
    data: *const c_uchar,
    len: usize,
) -> c_int {
    if data.is_null() || len == 0 {
        return 1;
    }
    // SAFETY: BoringSSL passes a valid `len`-byte buffer.
    let bytes = unsafe { std::slice::from_raw_parts(data, len) }.to_vec();
    match with_state(ssl, |st| st.pending.push((level, bytes))) {
        Some(()) => 1,
        None => 1,
    }
}

unsafe extern "C" fn quic_flush_flight(ssl: *mut Ssl) -> c_int {
    // QUIC carries the flight in CRYPTO frames; `write_handshake` drains it.
    let _ = ssl;
    1
}

unsafe extern "C" fn quic_send_alert(ssl: *mut Ssl, level: c_int, alert: c_uchar) -> c_int {
    let _ = (ssl, level);
    // TLS alerts ride in QUIC as CONNECTION_CLOSE frames; quinn derives the
    // error code from the transport error we return, so we only record the
    // description for diagnostics.
    let _ = with_state(ssl, |st| st.alert = Some(alert));
    1
}

/// The QUIC method vtable carrying real key material. A second static instance
/// of the same layout as [`crate::quic`]'s hello-capturing vtable.
static QUIC_SESSION_METHOD: SslQuicMethod = SslQuicMethod {
    set_read_secret: Some(quic_set_read_secret),
    set_write_secret: Some(quic_set_write_secret),
    add_handshake_data: Some(quic_add_handshake_data),
    flush_flight: Some(quic_flush_flight),
    send_alert: Some(quic_send_alert),
};

// ---------------------------------------------------------------------------
// quinn trait implementations
// ---------------------------------------------------------------------------

/// Payload returned from [`crypto::Session::handshake_data`].
///
/// Field-compatible with `quinn_proto::crypto::rustls::HandshakeData` (which is
/// feature-gated away here); nothing in this workspace downcasts it.
pub struct HandshakeData {
    /// The negotiated application protocol, if ALPN is in use.
    pub protocol: Option<Vec<u8>>,
    /// The server name specified by the client, if any (always `None` for
    /// outgoing connections).
    pub server_name: Option<String>,
}

/// A live BoringSSL-backed QUIC client session.
pub struct QuicClientSession {
    state: Arc<Mutex<SessionState>>,
}

impl QuicClientSession {
    fn lock(&self) -> std::sync::MutexGuard<'_, SessionState> {
        // A poisoned lock only means a panic happened elsewhere; the state is
        // plain data and stays usable.
        match self.state.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    /// Build a QUIC-mode client session molded to `persona`.
    ///
    /// `transport_params` are the **serialized** transport parameters (RFC 9000
    /// §18 wire format) that go into the ClientHello's extension 57.
    fn new(
        persona: &'static TlsPersona,
        version: Version,
        server_name: &str,
        transport_params: &[u8],
    ) -> Result<Self, String> {
        // SAFETY: `quic_ctx` returns a live SSL_CTX; freed on every path below.
        let ctx = unsafe { quic_ctx(persona) }?;
        // SAFETY: `ctx` is live; `SSL_new` returns a fresh SSL.
        let ssl = unsafe { SSL_new(ctx) };
        if ssl.is_null() {
            // SAFETY: `ctx` came from SSL_CTX_new and has no SSL attached.
            unsafe { SSL_CTX_free(ctx) };
            return Err("SSL_new failed".to_string());
        }

        let state = Arc::new(Mutex::new(SessionState::new(ssl, ctx, version)));
        // Register BEFORE driving the handshake: the `add_handshake_data` hook
        // fires inside `SSL_do_handshake` and needs to find this state.
        register(ssl, &state);

        // SAFETY: `ssl` and `ctx` are live for the duration of this block.
        let setup = unsafe {
            if SSL_set_quic_method(ssl, &QUIC_SESSION_METHOD) != 1 {
                Err("SSL_set_quic_method failed".to_string())
            } else if SSL_set_quic_transport_params(
                ssl,
                transport_params.as_ptr(),
                transport_params.len(),
            ) != 1
            {
                Err("SSL_set_quic_transport_params failed".to_string())
            } else {
                setup_quic_ssl_extras(ssl, persona, Some(server_name))
            }
        };
        if let Err(e) = setup {
            unregister(ssl);
            // SAFETY: both handles are live and owned by us.
            unsafe {
                SSL_free(ssl);
                SSL_CTX_free(ctx);
            }
            return Err(e);
        }

        // Client mode (required even in QUIC mode) then one handshake step:
        // emits the ClientHello flight through `add_handshake_data` at the
        // initial encryption level, and stops wanting the ServerHello.
        // SAFETY: `ssl` is live.
        unsafe { SSL_set_connect_state(ssl) };
        // SAFETY: `ssl` is live; the return value is WANT_READ by design.
        let _ = unsafe { SSL_do_handshake(ssl) };

        Ok(Self { state })
    }
}

impl Drop for QuicClientSession {
    fn drop(&mut self) {
        // Unregister BEFORE taking the state lock: the hook path (`with_state`)
        // takes the map lock, upgrades the weak reference, releases the map
        // lock and only then locks the state — nesting the map lock inside the
        // state lock here would invert that order (W98A R1 lock hygiene).
        let (ssl, ctx) = {
            let guard = self.lock();
            (guard.ssl, guard.ctx)
        };
        unregister(ssl);
        // SAFETY: both handles are live and owned by this session, and the
        // state is already unregistered so no hook can reach them.
        unsafe {
            if !ctx.is_null() {
                SSL_CTX_free(ctx);
            }
            if !ssl.is_null() {
                SSL_free(ssl);
            }
        }
    }
}

impl crypto::Session for QuicClientSession {
    fn initial_keys(&self, dst_cid: &ConnectionId, side: Side) -> Keys {
        initial_keys(self.lock().version, dst_cid, side)
    }

    fn handshake_data(&self) -> Option<Box<dyn Any>> {
        let guard = self.lock();
        if !guard.got_handshake_data {
            return None;
        }
        Some(Box::new(HandshakeData {
            protocol: guard.alpn.clone(),
            server_name: None,
        }))
    }

    fn peer_identity(&self) -> Option<Box<dyn Any>> {
        // W98A R1: pointer out from under the lock, BoringSSL getters with no
        // lock held (same rule as `read_handshake`).
        let ssl = self.lock().ssl;
        SessionState::peer_identity(ssl)
    }

    fn early_crypto(&self) -> Option<(Box<dyn HeaderKey>, Box<dyn PacketKey>)> {
        // 0-RTT is not enabled on the QUIC path.
        None
    }

    fn early_data_accepted(&self) -> Option<bool> {
        None
    }

    fn is_handshaking(&self) -> bool {
        // W98A R1: pointer out from under the lock, then the getter.
        let ssl = self.lock().ssl;
        // SAFETY: `ssl` is live.
        unsafe { SSL_is_init_finished(ssl) == 0 }
    }

    fn read_handshake(&mut self, buf: &[u8]) -> Result<bool, TransportError> {
        // W98A R1 lock hygiene: read the `SSL` pointer under the state lock,
        // then release it — **no** lock is held across the BoringSSL calls
        // below. The QUIC hooks (`set_read_secret` / `set_write_secret` /
        // `add_handshake_data`) fire from *inside* them and re-enter this same
        // non-reentrant state mutex; holding it across the call self-deadlocked
        // and wedged quinn's executor (every live H3 connection hung). The
        // hooks' results are collected afterwards, under a fresh lock.
        let ssl = self.lock().ssl;

        // SAFETY: `ssl` is live for the duration of the calls; `buf` is a live
        // slice of `buf.len()` bytes.
        let level = unsafe { SSL_quic_read_level(ssl) };
        if unsafe { SSL_provide_quic_data(ssl, level, buf.as_ptr(), buf.len()) } != 1 {
            return Err(self
                .lock()
                .tls_error("SSL_provide_quic_data rejected the CRYPTO frame"));
        }
        let ret = unsafe { SSL_do_handshake(ssl) };
        if ret != 1 {
            let err = unsafe { SSL_get_error(ssl, ret) };
            if err != SSL_ERROR_WANT_READ {
                return Err(self.lock().tls_error("SSL_do_handshake failed"));
            }
        }
        if level == SSL_ENCRYPTION_APPLICATION {
            // Post-handshake data (NewSessionTicket) needs an explicit pump:
            // `SSL_do_handshake` is a no-op once the handshake is complete.
            // SAFETY: `ssl` is live.
            let _ = unsafe { SSL_process_quic_post_handshake(ssl) };
        }

        let mut guard = self.lock();
        guard.refresh();
        // Hack around the lack of an explicit signal: ALPN negotiation
        // completing (or the handshake finishing) is when the data is ready.
        if !guard.got_handshake_data && (guard.alpn.is_some() || !guard.is_handshaking()) {
            guard.got_handshake_data = true;
            return Ok(true);
        }
        Ok(false)
    }

    fn transport_parameters(&self) -> Result<Option<TransportParameters>, TransportError> {
        self.lock().transport_parameters()
    }

    fn write_handshake(&mut self, buf: &mut Vec<u8>) -> Option<Keys> {
        self.lock().write_handshake(buf)
    }

    fn next_1rtt_keys(&mut self) -> Option<KeyPair<Box<dyn PacketKey>>> {
        self.lock().next_1rtt_keys()
    }

    fn is_valid_retry(&self, orig_dst_cid: &ConnectionId, header: &[u8], payload: &[u8]) -> bool {
        is_valid_retry(self.lock().version, orig_dst_cid, header, payload)
    }

    fn export_keying_material(
        &self,
        output: &mut [u8],
        label: &[u8],
        context: &[u8],
    ) -> Result<(), ExportKeyingMaterialError> {
        // W98A R1: pointer out from under the lock, BoringSSL call with no
        // lock held (same rule as `read_handshake`).
        let ssl = self.lock().ssl;
        // SAFETY: `ssl` is live; `output` is live for `output.len()` bytes and
        // `label`/`context` are live slices.
        let ok = unsafe {
            SSL_export_keying_material(
                ssl,
                output.as_mut_ptr(),
                output.len(),
                label.as_ptr().cast::<c_char>(),
                label.len(),
                context.as_ptr(),
                context.len(),
                1,
            )
        } == 1;
        if ok {
            Ok(())
        } else {
            Err(ExportKeyingMaterialError)
        }
    }
}

/// A QUIC-compatible TLS client configuration backed by the vendored BoringSSL.
///
/// Holds the persona to mold the ClientHello to plus the **serialized**
/// transport parameters to advertise in extension 57 (Chrome's captured wire
/// order — quinn's own serializer reorders and adds parameters we do not want
/// on the wire).
pub struct BslClientConfig {
    persona: &'static TlsPersona,
    transport_params: Vec<u8>,
}

impl BslClientConfig {
    pub fn new(persona: &'static TlsPersona, transport_params: Vec<u8>) -> Self {
        Self {
            persona,
            transport_params,
        }
    }
}

impl crypto::ClientConfig for BslClientConfig {
    fn start_session(
        self: Arc<Self>,
        version: u32,
        server_name: &str,
        // quinn's own transport parameters drive the transport state machine;
        // the hello advertises the persona's captured wire bytes instead (the
        // whole point of the BoringSSL-backed path).
        _params: &TransportParameters,
    ) -> Result<Box<dyn Session>, ConnectError> {
        let version = interpret_version(version)?;
        QuicClientSession::new(self.persona, version, server_name, &self.transport_params)
            .map(|session| Box::new(session) as Box<dyn Session>)
            .map_err(|e| {
                // quinn-proto 0.11 has no generic `ConnectError` variant; the
                // message carries the real cause.
                ConnectError::InvalidServerName(format!("BoringSSL QUIC session setup failed: {e}"))
            })
    }
}

// ---------------------------------------------------------------------------
// Tests — RFC 9001 known-answer vectors + live-session hello equality
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use quinn_proto::crypto::ClientConfig;
    use crate::{ClientHello, CHROME_131};

    /// Decode a hex literal, ignoring whitespace and line wrapping.
    fn hex(literal: &str) -> Vec<u8> {
        let compact: String = literal.chars().filter(|c| !c.is_whitespace()).collect();
        assert_eq!(compact.len() % 2, 0, "odd-length hex literal");
        (0..compact.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&compact[i..i + 2], 16).expect("hex digit"))
            .collect()
    }

    /// Lowercase hex rendering, for comparing against the RFC's printed vectors.
    fn hexs(bytes: &[u8]) -> String {
        let mut out = String::with_capacity(bytes.len() * 2);
        for b in bytes {
            out.push(char::from_digit((b >> 4) as u32, 16).unwrap());
            out.push(char::from_digit((b & 0x0f) as u32, 16).unwrap());
        }
        out
    }

    /// Chrome 131's serialized `quic_transport_parameters` (RFC 9000 §18),
    /// replicated locally so this crate stays independent of `crates/net`.
    /// Order and values mirror `h3::quic_hello::ChromeQuicTransportParams`.
    fn chrome_131_transport_params() -> Vec<u8> {
        fn vint(value: u64) -> Vec<u8> {
            let mut out = Vec::new();
            if value < 1 << 6 {
                out.push(value as u8);
            } else if value < 1 << 14 {
                out.push(0x40 | (value >> 8) as u8);
                out.push(value as u8);
            } else if value < 1 << 30 {
                out.push(0x80 | (value >> 24) as u8);
                out.push((value >> 16) as u8);
                out.push((value >> 8) as u8);
                out.push(value as u8);
            } else {
                out.push(0xc0 | (value >> 56) as u8);
                for shift in [48, 40, 32, 24, 16, 8, 0] {
                    out.push((value >> shift) as u8);
                }
            }
            out
        }
        let mut out = Vec::with_capacity(96);
        macro_rules! param {
            ($id:expr, $value:expr) => {{
                // `Vec<u8>` and `&[u8]` both land here as an owned buffer.
                let value: Vec<u8> = $value.into();
                out.extend_from_slice(&vint($id));
                out.extend_from_slice(&vint(value.len() as u64));
                out.extend_from_slice(&value);
            }};
        }
        param!(0x01, vint(30_000)); // max_idle_timeout
        param!(0x03, vint(1472)); // max_udp_payload_size
        param!(0x04, vint(15 * 1024 * 1024)); // initial_max_data
        param!(0x05, vint(6 * 1024 * 1024)); // initial_max_stream_data_bidi_local
        param!(0x06, vint(6 * 1024 * 1024)); // initial_max_stream_data_bidi_remote
        param!(0x07, vint(6 * 1024 * 1024)); // initial_max_stream_data_uni
        param!(0x08, vint(100)); // initial_max_streams_bidi
        param!(0x09, vint(103)); // initial_max_streams_uni
        param!(0x0c, &[][..]); // disable_active_migration
        param!(0x0e, vint(8)); // active_connection_id_limit
        param!(0x0f, &[][..]); // initial_source_connection_id (zero-length SCID)
        param!(0x20, vint(65_536)); // max_datagram_frame_size
        param!(0x2ab2, &[][..]); // grease_quic_bit
        param!(0x1b, &[0xa5; 16][..]); // reserved grease transport parameter
        out
    }

    /// RFC 9001 §A.1: the initial-secret derivation chain, vector by vector.
    #[test]
    fn rfc9001_a1_initial_secrets() {
        let cid = hex("8394c8f03e515708");
        let salt = hex("38762cf7f55934b34d179ae6a4c80cadccbb7f0a");

        let mut initial_secret = [0u8; 32];
        assert!(hkdf_extract(Hash::Sha256, &salt, &cid, &mut initial_secret));
        assert_eq!(
            hexs(&initial_secret),
            "7db5df06e7a69e432496adedb00851923595221596ae2ae9fb8115c1e9ed0a44"
        );

        let mut client = [0u8; 32];
        assert!(hkdf_expand_label(Hash::Sha256, &initial_secret, b"client in", &mut client));
        assert_eq!(
            hexs(&client),
            "c00cf151ca5be075ed0ebfb5c80323c42d6b7db67881289af4008f1f6c357aea"
        );

        let mut server = [0u8; 32];
        assert!(hkdf_expand_label(Hash::Sha256, &initial_secret, b"server in", &mut server));
        assert_eq!(
            hexs(&server),
            "3c199828fd139efd216c155ad844cc81fb82fa8d7446fa7d78be803acdda951b"
        );

        for (secret, key, iv, hp) in [
            (
                client.as_slice(),
                "1f369613dd76d5467730efcbe3b1a22d",
                "fa044b2f42a3fd3b46fb255c",
                "9f50449e04a0e810283a1e9933adedd2",
            ),
            (
                server.as_slice(),
                "cf3a5331653c364c88f0f379b6067e37",
                "0ac1493ca1905853b0bba03e",
                "c206b8d9b9f0f37644430b490eeaa314",
            ),
        ] {
            let mut k = [0u8; 16];
            assert!(hkdf_expand_label(Hash::Sha256, secret, b"quic key", &mut k));
            assert_eq!(hexs(&k), key);
            let mut i = [0u8; 12];
            assert!(hkdf_expand_label(Hash::Sha256, secret, b"quic iv", &mut i));
            assert_eq!(hexs(&i), iv);
            let mut h = [0u8; 16];
            assert!(hkdf_expand_label(Hash::Sha256, secret, b"quic hp", &mut h));
            assert_eq!(hexs(&h), hp);
        }
    }

    /// RFC 9001 §A.2: decrypt the client's Initial packet with the keys
    /// [`initial_keys`] derives, then re-protect it and require byte equality.
    ///
    /// This is the end-to-end check on the AEAD nonce construction, the AAD
    /// (the unprotected header), and AES header protection.
    #[test]
    fn rfc9001_a2_client_initial_packet() {
        const PROTECTED: &str = "\
c000000001088394c8f03e5157080000449e7b9aec34d1b1c98dd7689fb8ec11\
d242b123dc9bd8bab936b47d92ec356c0bab7df5976d27cd449f63300099f399\
1c260ec4c60d17b31f8429157bb35a1282a643a8d2262cad67500cadb8e7378c\
8eb7539ec4d4905fed1bee1fc8aafba17c750e2c7ace01e6005f80fcb7df6212\
30c83711b39343fa028cea7f7fb5ff89eac2308249a02252155e2347b63d58c5\
457afd84d05dfffdb20392844ae812154682e9cf012f9021a6f0be17ddd0c208\
4dce25ff9b06cde535d0f920a2db1bf362c23e596d11a4f5a6cf3948838a3aec\
4e15daf8500a6ef69ec4e3feb6b1d98e610ac8b7ec3faf6ad760b7bad1db4ba3\
485e8a94dc250ae3fdb41ed15fb6a8e5eba0fc3dd60bc8e30c5c4287e53805db\
059ae0648db2f64264ed5e39be2e20d82df566da8dd5998ccabdae053060ae6c\
7b4378e846d29f37ed7b4ea9ec5d82e7961b7f25a9323851f681d582363aa5f8\
9937f5a67258bf63ad6f1a0b1d96dbd4faddfcefc5266ba6611722395c906556\
be52afe3f565636ad1b17d508b73d8743eeb524be22b3dcbc2c7468d54119c74\
68449a13d8e3b95811a198f3491de3e7fe942b330407abf82a4ed7c1b311663a\
c69890f4157015853d91e923037c227a33cdd5ec281ca3f79c44546b9d90ca00\
f064c99e3dd97911d39fe9c5d0b23a229a234cb36186c4819e8b9c5927726632\
291d6a418211cc2962e20fe47feb3edf330f2c603a9d48c0fcb5699dbfe58964\
25c5bac4aee82e57a85aaf4e2513e4f05796b07ba2ee47d80506f8d2c25e50fd\
14de71e6c418559302f939b0e1abd576f279c4b2e0feb85c1f28ff18f58891ff\
ef132eef2fa09346aee33c28eb130ff28f5b766953334113211996d20011a198\
e3fc433f9f2541010ae17c1bf202580f6047472fb36857fe843b19f5984009dd\
c324044e847a4f4a0ab34f719595de37252d6235365e9b84392b061085349d73\
203a4a13e96f5432ec0fd4a1ee65accdd5e3904df54c1da510b0ff20dcc0c77f\
cb2c0e0eb605cb0504db87632cf3d8b4dae6e705769d1de354270123cb11450e\
fc60ac47683d7b8d0f811365565fd98c4c8eb936bcab8d069fc33bd801b03ade\
a2e1fbc5aa463d08ca19896d2bf59a071b851e6c239052172f296bfb5e724047\
90a2181014f3b94a4e97d117b438130368cc39dbb2d198065ae3986547926cd2\
162f40a29f0c3c8745c0f50fba3852e566d44575c29d39a03f0cda721984b6f4\
40591f355e12d439ff150aab7613499dbd49adabc8676eef023b15b65bfc5ca0\
6948109f23f350db82123535eb8a7433bdabcb909271a6ecbcb58b936a88cd4e\
8f2e6ff5800175f113253d8fa9ca8885c2f552e657dc603f252e1a8e308f76f0\
be79e2fb8f5d5fbbe2e30ecadd220723c8c0aea8078cdfcb3868263ff8f09400\
54da48781893a7e49ad5aff4af300cd804a6b6279ab3ff3afb64491c85194aab\
760d58a606654f9f4400e8b38591356fbf6425aca26dc85244259ff2b19c41b9\
f96f3ca9ec1dde434da7d2d392b905ddf3d1f9af93d1af5950bd493f5aa731b4\
056df31bd267b6b90a079831aaf579be0a39013137aac6d404f518cfd4684064\
7e78bfe706ca4cf5e9c5453e9f7cfd2b8b4c8d169a44e55c88d4a9a7f9474241\
e221af44860018ab0856972e194cd934";

        let protected = hex(PROTECTED);
        assert_eq!(protected.len(), 1200);
        let cid = ConnectionId::new(&hex("8394c8f03e515708"));
        let keys = initial_keys(Version::V1, &cid, Side::Client);

        // Long-header Initial: 1 (first) + 4 (version) + 1 + 8 (dcid) +
        // 1 (empty scid) + 1 (empty token) + 2 (length) = 18 bytes before the
        // packet number.
        const PN_OFFSET: usize = 18;
        let mut packet = protected.clone();
        keys.header.local.decrypt(PN_OFFSET, &mut packet);

        let pn_len = (packet[0] & 0x03) as usize + 1;
        assert_eq!(packet[0], 0xc3, "unprotected first byte");
        assert_eq!(pn_len, 4, "4-byte packet number encoding");
        let mut pn_bytes = [0u8; 4];
        pn_bytes.copy_from_slice(&packet[PN_OFFSET..PN_OFFSET + 4]);
        let pn = u32::from_be_bytes(pn_bytes) as u64;
        assert_eq!(pn, 2);

        let header_len = PN_OFFSET + pn_len;
        assert_eq!(
            hexs(&packet[..header_len]),
            "c300000001088394c8f03e5157080000449e00000002"
        );

        let mut payload = BytesMut::from(&packet[header_len..]);
        keys.packet
            .local
            .decrypt(pn, &packet[..header_len], &mut payload)
            .expect("A.2 payload authenticates under the client initial keys");
        assert_eq!(payload.len(), 1162);
        // CRYPTO frame (offset 0, length 0x400) + the ClientHello prefix.
        assert!(payload.starts_with(&hex(
            "060040f1010000ed0303ebf8fa56f12939b9584a3896472ec40bb863cfd3e868\
             04fe3a47f06a2b69484c00000413011302010000c000000010000e00000b6578\
             616d706c652e636f6dff01000100000a00080006001d00170018001000070005\
             04616c706e000500050100000000003300260024001d00209370b2c9caa47fba\
             baf4559fedba753de171fa71f50f1ce15d43e994ec74d748002b000302030400\
             0d0010000e0403050306030203080408050806002d00020101001c0002400100\
             3900320408ffffffffffffffff05048000ffff07048000ffff08011001048000\
             75300901100f088394c8f03e51570806048000ffff"
        )));

        // Re-protect: must reproduce the RFC's bytes exactly.
        let mut repacked = Vec::with_capacity(header_len + payload.len() + 16);
        repacked.extend_from_slice(&packet[..header_len]);
        repacked.extend_from_slice(&payload);
        repacked.extend_from_slice(&[0u8; 16]);
        keys.packet.local.encrypt(pn, &mut repacked, header_len);
        keys.header.local.encrypt(PN_OFFSET, &mut repacked);
        assert_eq!(repacked, protected, "re-protected packet is byte-identical");
    }

    /// RFC 9001 §A.3: the server's Initial packet, decrypted with the server
    /// half of [`initial_keys`].
    #[test]
    fn rfc9001_a3_server_initial_packet() {
        const PROTECTED: &str = "\
cf000000010008f067a5502a4262b5004075c0d95a482cd0991cd25b0aac406a\
5816b6394100f37a1c69797554780bb38cc5a99f5ede4cf73c3ec2493a1839b3\
dbcba3f6ea46c5b7684df3548e7ddeb9c3bf9c73cc3f3bded74b562bfb19fb84\
022f8ef4cdd93795d77d06edbb7aaf2f58891850abbdca3d20398c276456cbc4\
2158407dd074ee";

        let protected = hex(PROTECTED);
        assert_eq!(protected.len(), 135);
        let cid = ConnectionId::new(&hex("8394c8f03e515708"));
        let keys = initial_keys(Version::V1, &cid, Side::Server);

        const PN_OFFSET: usize = 18;
        let mut packet = protected.clone();
        keys.header.local.decrypt(PN_OFFSET, &mut packet);

        let pn_len = (packet[0] & 0x03) as usize + 1;
        assert_eq!(pn_len, 2, "2-byte packet number encoding");
        let pn = u16::from_be_bytes([packet[PN_OFFSET], packet[PN_OFFSET + 1]]) as u64;
        assert_eq!(pn, 1);

        let header_len = PN_OFFSET + pn_len;
        assert_eq!(
            hexs(&packet[..header_len]),
            "c1000000010008f067a5502a4262b50040750001"
        );

        let mut payload = BytesMut::from(&packet[header_len..]);
        keys.packet
            .local
            .decrypt(pn, &packet[..header_len], &mut payload)
            .expect("A.3 payload authenticates under the server initial keys");
        assert_eq!(
            hexs(&payload),
            "02000000000600405a020000560303eefce7f7b37ba1d1632e96677825ddf739\
             88cfc79825df566dc5430b9a045a1200130100002e00330024001d00209d3c94\
             0d89690b84d08a60993c144eca684d1081287c834d5311bcf32bb9da1a002b00\
             020304"
        );
    }

    /// RFC 9001 §A.4: Retry integrity tag, plus the negative cases.
    #[test]
    fn rfc9001_a4_retry_integrity() {
        let odcid = ConnectionId::new(&hex("8394c8f03e515708"));
        let header = hex("ff000000010008f067a5502a4262b5");
        let payload = hex("746f6b656e04a265ba2eff4d829058fb3f0f2496ba");

        assert!(is_valid_retry(Version::V1, &odcid, &header, &payload));

        // A single flipped bit anywhere — token (AAD) or tag — must fail.
        for i in 0..payload.len() {
            let mut corrupted = payload.clone();
            corrupted[i] ^= 0x01;
            assert!(
                !is_valid_retry(Version::V1, &odcid, &header, &corrupted),
                "flipping payload byte {i} must invalidate the tag"
            );
        }
        // A wrong original destination connection ID must fail.
        let wrong = ConnectionId::new(&hex("8394c8f03e515709"));
        assert!(!is_valid_retry(Version::V1, &wrong, &header, &payload));
        // Too short to hold a tag: rejected, not panicked on.
        assert!(!is_valid_retry(Version::V1, &odcid, &header, &payload[..15]));
    }

    /// RFC 9001 §A.5: ChaCha20-Poly1305 key derivation, packet protection and
    /// the raw-ChaCha20 header protection mask.
    #[test]
    fn rfc9001_a5_chacha20_short_header() {
        let secret = hex("9ac312a7f877468ebe69422748ad00a15443f18203a07d6060f688f30f21632b");

        let mut key = [0u8; 32];
        assert!(hkdf_expand_label(Hash::Sha256, &secret, b"quic key", &mut key));
        assert_eq!(
            hexs(&key),
            "c6d98ff3441c3fe1b2182094f69caa2ed4b716b65488960a7a984979fb23e1c8"
        );
        let mut iv = [0u8; 12];
        assert!(hkdf_expand_label(Hash::Sha256, &secret, b"quic iv", &mut iv));
        assert_eq!(hexs(&iv), "e0459b3474bdd0e44a41c144");
        let mut hp = [0u8; 32];
        assert!(hkdf_expand_label(Hash::Sha256, &secret, b"quic hp", &mut hp));
        assert_eq!(
            hexs(&hp),
            "25a282b9e82f06f21f488917a4fc8f1b73573685608597d0efcb076b0ab7a7a4"
        );
        let mut ku = [0u8; 32];
        assert!(hkdf_expand_label(Hash::Sha256, &secret, b"quic ku", &mut ku));
        assert_eq!(
            hexs(&ku),
            "1223504755036d556342ee9361d253421a826c9ecdf3c7148684b36b714881f9"
        );

        // Empty DCID → 4-byte short header, 3-byte packet number (pn mod 2^24
        // = 49140 = 0xbff4), one PING frame.
        const PN: u64 = 654_360_564;
        let packet_key = RingPacketKey::new(SUITE_CHACHA20, &key, &iv).unwrap();
        let mut packet = hex("4200bff4");
        packet.push(0x01);
        packet.extend_from_slice(&[0u8; 16]);
        packet_key.encrypt(PN, &mut packet, 4);
        assert_eq!(hexs(&packet), "4200bff4655e5cd55c41f69080575d7999c25a5bfb");

        let header_key = RingHeaderKey::new(SUITE_CHACHA20, &hp).unwrap();
        assert_eq!(header_key.sample_size(), 16);
        header_key.encrypt(1, &mut packet);
        assert_eq!(hexs(&packet), "4cfe4189655e5cd55c41f69080575d7999c25a5bfb");

        // And back to the unprotected form.
        header_key.decrypt(1, &mut packet);
        assert_eq!(hexs(&packet), "4200bff4655e5cd55c41f69080575d7999c25a5bfb");
        let mut payload = BytesMut::from(&packet[4..]);
        packet_key
            .decrypt(PN, &packet[..4], &mut payload)
            .expect("A.5 payload authenticates");
        assert_eq!(hexs(&payload), "01");
    }

    /// `interpret_version` mirrors quinn's mapping exactly.
    #[test]
    fn interpret_version_matrix() {
        assert!(matches!(interpret_version(0xff00_001d), Ok(Version::V1Draft)));
        assert!(matches!(interpret_version(0xff00_001e), Ok(Version::V1Draft)));
        assert!(matches!(interpret_version(0xff00_001f), Ok(Version::V1Draft)));
        assert!(matches!(interpret_version(0xff00_0020), Ok(Version::V1Draft)));
        assert!(matches!(interpret_version(0x0000_0001), Ok(Version::V1)));
        assert!(matches!(interpret_version(0xff00_0021), Ok(Version::V1)));
        assert!(matches!(interpret_version(0xff00_0022), Ok(Version::V1)));
        assert!(interpret_version(0xff00_0023).is_err());
        assert!(interpret_version(0xff00_001c).is_err());
        assert!(interpret_version(0).is_err());
    }

    /// The live session's first CRYPTO frame must be byte-identical to the
    /// hello `quic::mold_quic_client_hello` produces (modulo the per-`SSL`
    /// `random` and `key_share` values, which are freshly generated).
    #[test]
    fn live_session_emits_the_molded_client_hello() {
        let transport_params = chrome_131_transport_params();
        let mut session =
            QuicClientSession::new(&CHROME_131, Version::V1, "example.com", &transport_params)
                .expect("BoringSSL QUIC session setup");

        let mut flight = Vec::new();
        let keys = session.write_handshake(&mut flight);
        // The ClientHello goes out in the Initial space, so no key change yet.
        assert!(keys.is_none());
        assert!(!flight.is_empty(), "the ClientHello flight was captured");

        let expected =
            crate::quic::mold_quic_client_hello(&CHROME_131, Some("example.com"), &transport_params)
                .expect("hello molding");
        let actual = ClientHello::parse(&flight).expect("session flight parses as a ClientHello");
        let molded = ClientHello::parse(&expected).expect("molded hello parses");

        // The molded hello keeps its captured Chrome 131 shape.
        assert_eq!(molded.cipher_suites, vec![0x1301, 0x1302, 0x1303]);
        assert!(molded.session_id.is_empty());
        assert_eq!(molded.supported_versions(), vec![0x0304]);
        assert_eq!(molded.alpn(), vec!["h3".to_string()]);
        assert_eq!(molded.server_names(), vec!["example.com".to_string()]);
        assert_eq!(molded.key_share_groups().first(), Some(&0x11ec));
        for group in [0x11ecu16, 0x001d, 0x0017, 0x0018] {
            assert!(
                molded.supported_groups().contains(&group),
                "group {group:#06x} in supported_groups"
            );
        }
        assert!(molded.extensions.iter().all(|e| !crate::is_grease(e.ext_type)));

        // ... and the live session reproduces it exactly.
        assert_hello_eq(&actual, &molded);
    }

    /// A `TransportParameters` value to hand to `start_session` (whose
    /// argument our implementation ignores — the hello carries the serialized
    /// wire bytes instead). Parsed back from the same Chrome 131 wire bytes;
    /// `TransportParameters::default` is `pub(crate)` in quinn-proto.
    fn parsed_chrome_131_params() -> TransportParameters {
        TransportParameters::read(
            Side::Client,
            &mut io::Cursor::new(&chrome_131_transport_params()[..]),
        )
        .expect("Chrome 131 transport params parse")
    }

    /// The live quinn entry point — `crypto::ClientConfig::start_session`,
    /// which is what `QuicTransportImpl::new` hands to quinn — must emit the
    /// exact molded ClientHello in its first CRYPTO frame.
    #[test]
    fn client_config_start_session_emits_the_molded_client_hello() {
        let transport_params = chrome_131_transport_params();
        let config = Arc::new(BslClientConfig::new(&CHROME_131, transport_params.clone()));
        let mut session = config
            .start_session(1, "example.com", &parsed_chrome_131_params())
            .expect("start_session over the BoringSSL QUIC glue");

        let mut flight = Vec::new();
        let keys = session.write_handshake(&mut flight);
        // The ClientHello goes out in the Initial space, so no key change yet.
        assert!(keys.is_none());
        assert!(!flight.is_empty(), "the ClientHello flight was captured");

        let expected = crate::quic::mold_quic_client_hello(
            &CHROME_131,
            Some("example.com"),
            &transport_params,
        )
        .expect("hello molding");
        let actual = ClientHello::parse(&flight).expect("session flight parses as a ClientHello");
        let molded = ClientHello::parse(&expected).expect("molded hello parses");
        assert_hello_eq(&actual, &molded);
    }

    /// `start_session` accepts exactly the QUIC versions quinn maps (v1 plus
    /// the reserved v2 aliases) and rejects everything else.
    #[test]
    fn client_config_version_gate() {
        let config = Arc::new(BslClientConfig::new(
            &CHROME_131,
            chrome_131_transport_params(),
        ));
        let params = parsed_chrome_131_params();
        for version in [0u32, 2, 0x0000_0000, 0xff00_001c, 0xff00_0023] {
            let err = config
                .clone()
                .start_session(version, "example.com", &params)
                .err()
                .unwrap_or_else(|| panic!("version {version:#x} must be rejected"));
            assert!(
                matches!(err, ConnectError::UnsupportedVersion),
                "version {version:#x} rejected as {err:?}"
            );
        }
        for version in [1u32, 0xff00_001d, 0xff00_0020, 0xff00_0021, 0xff00_0022] {
            assert!(
                config
                    .clone()
                    .start_session(version, "example.com", &params)
                    .is_ok(),
                "version {version:#x} must be accepted"
            );
        }
    }

    /// Field-by-field comparison; `random` and the `key_share` bodies are the
    /// only per-`SSL` differences and are compared structurally instead.
    fn assert_hello_eq(actual: &ClientHello, molded: &ClientHello) {
        assert_eq!(actual.client_version, molded.client_version);
        assert_eq!(actual.session_id, molded.session_id);
        assert_eq!(actual.cipher_suites, molded.cipher_suites);
        assert_eq!(actual.compression_methods, molded.compression_methods);
        assert_eq!(actual.supported_versions(), molded.supported_versions());
        assert_eq!(actual.supported_groups(), molded.supported_groups());
        assert_eq!(actual.signature_algorithms(), molded.signature_algorithms());
        assert_eq!(actual.alpn(), molded.alpn());
        assert_eq!(actual.server_names(), molded.server_names());
        assert_eq!(actual.key_share_groups(), molded.key_share_groups());
        assert_eq!(actual.psk_key_exchange_modes(), molded.psk_key_exchange_modes());
        assert_eq!(actual.ec_point_formats(), molded.ec_point_formats());
        assert_eq!(
            actual.cert_compression_algorithms(),
            molded.cert_compression_algorithms()
        );

        // KYVELIX-WKA33: per-connection extension permutation means a live
        // session flight and a separate mold never share an extension ORDER
        // (Chrome behaves the same way). Compare the SET, then each body by
        // type.
        let mut actual_types: Vec<u16> = actual.extensions.iter().map(|e| e.ext_type).collect();
        let mut molded_types: Vec<u16> = molded.extensions.iter().map(|e| e.ext_type).collect();
        actual_types.sort_unstable();
        molded_types.sort_unstable();
        assert_eq!(actual_types, molded_types, "extension set differs");
        for a in actual.extensions.iter() {
            let m = molded
                .extensions
                .iter()
                .find(|m| m.ext_type == a.ext_type)
                .unwrap_or_else(|| panic!("molded hello missing extension {}", a.ext_type));
            match a.ext_type {
                // key_share carries a fresh X25519MLKEM768 public key per SSL.
                51 => continue,
                // ECH GREASE (0xfe0d): BoringSSL mints a fresh GREASE config
                // per SSL — random kem id, random 32-byte public key and a
                // random-length trailing payload. Only the fixed outer shape
                // is comparable: `config_id(0) || 0x0100 || 0x01<grease> ||
                // hpke_pubkey_len(32)`.
                0xfe0d => {
                    assert!(a.data.len() >= 40 && m.data.len() >= 40, "ECH GREASE size");
                    assert_eq!(a.data[..5], m.data[..5], "ECH GREASE outer header");
                    assert_eq!(&a.data[6..8], &[0x00, 0x20], "ECH GREASE key length");
                    continue;
                }
                _ => {}
            }
            assert_eq!(a.data, m.data, "extension {} body differs", a.ext_type);
        }
    }
}