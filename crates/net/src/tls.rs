//! TLS client config + connector.
//!
//! M4 (JA3/JA4 molding): the **client** TCP path (`TlsConnector::wrap`) is now
//! vendored **BoringSSL**, molded to the `fp` persona so the ClientHello is
//! byte-identical to the pinned Chrome-for-Testing 131 build (GREASE, cipher
//! order, groups, signature algorithms, ALPS, ECH GREASE, cert-compression).
//! rustls stays for three other jobs and is untouched here:
//!   * the **server** side (fixture/mock TLS servers in tests),
//!   * the **H3/QUIC** path via [`TlsConfig::build_client_config`], and
//!   * KYVELIX-W161A: the **nested** handshake — TLS-in-TLS, the origin
//!     handshake inside a CONNECT tunnel that itself runs over TLS to an
//!     `https://` proxy ([`TlsConnector::wrap_stream_with_alpn`]). BoringSSL's
//!     `Connection` is fd-bound (`SSL_set_fd`), so it can only ever wrap a
//!     socket; a stream that is already TLS records has no fd to bind.
//!
//! Synchronous: wraps an already-connected `TcpStream` (or CONNECT tunnel).
//!
//! W138A adds TLS **session resumption** on the BoringSSL client path: a
//! per-origin session cache ([`session`]) is harvested through a
//! `new_session_cb` and offered back with `SSL_set_session` on reconnect, so a
//! repeat visit to an origin costs an abbreviated handshake instead of a full
//! one — matching Chrome.
//!
//! W139A partitions that cache by **identity**: the store is process-global,
//! so without the identity half of the key a session harvested under one
//! persona would be offered to every other persona talking to the same origin
//! (readme §16.1.6 — cross-identity reuse is a correlation leak).
//! [`TlsConfig::identity`] names the partition; [`TlsConnector`] carries it and
//! only ever offers sessions harvested under it.
//!
//! W390A adds the **profile** as a mandatory partition component: the key is
//! `(profile, identity, host:port)`, so two profiles that leave `identity` at
//! its default still never share a ticket. `KYVELIX_NET_TLS_TICKETS=0` is the
//! kill switch (default ON).

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::{Arc, Mutex, OnceLock};

#[cfg(feature = "m4-tls")]
pub mod session;

#[cfg(feature = "m4-tls")]
use boringssl::TlsPersona;
use kyvelix_fp::persona::PersonaProfile;
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, RootCertStore};
#[cfg(feature = "m4-tls")]
use session::{cache_key, session_store};

use crate::error::NetError;

/// The identity sessions are cached under when a caller names none.
///
/// [`TlsConfig::identity`] defaults to this, and the harvest callback falls
/// back to it when an `SSL` carries no identity tag (a raw
/// `boringssl::Connection::connect` caller). Keeping one canonical spelling
/// means "no identity named" and "identity named `default`" are the same
/// partition, never two.
///
/// Lives here (not in [`session`]) because [`TlsConfig`] is built without the
/// `m4-tls` feature too, and the two spellings must never drift.
pub const DEFAULT_IDENTITY: &str = "default";

/// Fingerprint surface. Fields here are THE knobs `fp` overwrites per persona.
/// The BoringSSL ClientHello itself is molded by [`tls_persona_for`]; the
/// rustls-only fields below drive the H3/QUIC path. Safe-certificate override
/// is confined to tests / danger mode.
#[derive(Debug, Clone)]
pub struct TlsConfig {
    /// ALPN protocol list (documentation + the H3/QUIC rustls path). The
    /// BoringSSL client offer is owned by the persona (`["h2", "http/1.1"]`).
    pub alpn: Vec<String>,
    /// Offer TLS 1.2 in addition to 1.3 (H3/QUIC rustls path).
    pub enable_tls12: bool,
    /// Retained for forward compatibility (no-op placeholder).
    pub ja3_cipher_order: bool,
    /// Skip certificate validation. FOR TESTS / danger mode only (mock servers
    /// with self-signed certs); a browser persona must never ship this — the
    /// fingerprint-police gate in `fp` rejects a profile that sets it.
    pub danger_accept_invalid_certs: bool,
    /// Which `fp` persona molds the ClientHello. Default `Chrome131Win11`.
    pub persona_profile: PersonaProfile,
    /// Identity (persona id) this config's connections run under.
    ///
    /// KYVELIX-W139A: the TLS session cache is process-global and keyed by
    /// origin + identity, so this field is what keeps two identities from
    /// resuming each other's sessions — cross-identity reuse is a correlation
    /// leak (readme §16.1.6). Defaults to [`session::DEFAULT_IDENTITY`], which
    /// is also the partition every un-named caller shares. `cdp` persona
    /// plumbing (one identity per target/persona) is a separate wave; until it
    /// lands, every caller that does not name an identity shares this one
    /// identity.
    ///
    /// KYVELIX-W390A: the cache partition is `(persona_profile, identity)` —
    /// the profile half is taken from [`Self::persona_profile`] automatically,
    /// so two configs differing ONLY in profile never share a ticket even when
    /// both leave this at the default.
    pub identity: String,
}

impl TlsConfig {
    /// Build a rustls `ClientConfig` from this `TlsConfig`.
    ///
    /// Used ONLY by the H3/QUIC path (`crates/net/src/h3/quic.rs`), which
    /// speaks QUIC through rustls/quinn. The TCP client path uses BoringSSL
    /// (see [`TlsConnector`]).
    pub fn build_client_config(&self) -> Result<ClientConfig, NetError> {
        // KYVELIX-W475A: build the root store and config ONCE (the old
        // `!enable_tls12` branch rebuilt both from scratch, doubling the
        // webpki-roots clone and provider setup).
        let mut roots = RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());

        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let builder = ClientConfig::builder_with_provider(provider);
        let builder = if self.enable_tls12 {
            builder.with_safe_default_protocol_versions()
        } else {
            builder.with_protocol_versions(&[&rustls::version::TLS13])
        }
        .map_err(|e| NetError::Tls(e.to_string()))?;
        let mut cfg = builder
            .with_root_certificates(roots)
            .with_no_client_auth();
        cfg.alpn_protocols = self.alpn.iter().map(|p| p.clone().into_bytes()).collect();

        if self.danger_accept_invalid_certs {
            cfg.dangerous()
                .set_certificate_verifier(Arc::new(crate::tls::danger::NoVerifier));
        }

        let _ = self.ja3_cipher_order;
        Ok(cfg)
    }
}

impl Default for TlsConfig {
    fn default() -> Self {
        Self {
            // Chrome offers h2 first, then http/1.1. Agent B's client.rs
            // branches on the negotiated ALPN returned by `wrap_with_alpn`.
            alpn: vec!["h2".to_string(), "http/1.1".to_string()],
            enable_tls12: true,
            ja3_cipher_order: true,
            danger_accept_invalid_certs: false,
            persona_profile: PersonaProfile::Chrome131Win11,
            identity: DEFAULT_IDENTITY.to_string(),
        }
    }
}

/// **fp → BoringSSL persona seam** (identity-as-data, readme §16.1.3).
///
/// Maps an `fp` persona profile onto the concrete BoringSSL ClientHello knobs
/// ([`boringssl::TlsPersona`]). `fp` does not yet carry TLS-wire fields (cipher
/// order, groups, signature algorithms), so every profile currently molds to
/// the Chrome 131 target. When `fp` gains per-profile TLS fields, branch here
/// so each persona flows through to its own ClientHello.
#[cfg(feature = "m4-tls")]
pub fn tls_persona_for(profile: PersonaProfile) -> &'static TlsPersona {
    match profile {
        // TODO(§16.1.3): once `fp` carries concrete TLS fields, return a
        // per-profile `TlsPersona` here (e.g. Firefox uses a different cipher
        // order / no GREASE). Until then the Chrome 131 target is the only
        // captured reference and every profile molds to it.
        _ => &boringssl::CHROME_131,
    }
}

/// Chrome 131 cipher suite order for JA3/JA4 parity (reference).
/// TLS 1.3 suites (sent first in ClientHello), then TLS 1.2 suites.
/// NOTE: retained as documentation of the target order; the BoringSSL persona
/// (`CHROME_131.cipher_list`) is what actually molds the wire order now.
#[allow(dead_code)]
fn chrome131_cipher_suites() -> Vec<&'static str> {
    vec![
        // TLS 1.3
        "TLS_AES_128_GCM_SHA256",
        "TLS_AES_256_GCM_SHA384",
        "TLS_CHACHA20_POLY1305_SHA256",
        // TLS 1.2 (ECDHE, AEAD only — Chrome 131 drops CBC)
        "TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256",
        "TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256",
        "TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384",
        "TLS_ECDHE_RSA_WITH_AES_256_GCM_SHA384",
        "TLS_ECDHE_ECDSA_WITH_CHACHA20_POLY1305_SHA256",
        "TLS_ECDHE_RSA_WITH_CHACHA20_POLY1305_SHA256",
    ]
}

/// Builds wrapped TLS streams from a shared, immutable BoringSSL context.
#[derive(Clone)]
pub struct TlsConnector {
    #[cfg(feature = "m4-tls")]
    ctx: Arc<boringssl::Context>,
    #[cfg(feature = "m4-tls")]
    persona: &'static TlsPersona,
    /// Cache partition every session this connector offers was harvested under
    /// (W139A identity + W390A persona profile, composed). Copied out of
    /// [`TlsConfig`] at construction so a connector is immutable and cheap to
    /// clone.
    #[cfg(feature = "m4-tls")]
    identity: String,
    /// The rustls client config built from the same [`TlsConfig`] (the H3/QUIC
    /// path uses it too).
    ///
    /// KYVELIX-W161A: with `m4-tls` on this is no longer only a fallback — it
    /// is the one way to run a TLS handshake over a transport that is NOT a
    /// socket (see [`Self::wrap_stream_with_alpn`]). Built in both feature
    /// configurations so the two never drift.
    rustls_cfg: Arc<ClientConfig>,
}

/// `SSL_CTX` new-session callback: harvests resumable sessions (W138A).
///
/// BoringSSL hands the callback a borrowed reference and expects a return of
/// one when we take ownership. We up-ref into an owned [`boringssl::Session`]
/// first, so returning one is correct: the cache holds exactly the reference it
/// will later release.
///
/// The key comes from the two ex_data tags [`tls::TlsConnector`] stamps onto
/// the `SSL` before the handshake — the callback signature carries no user
/// data. `origin` says which server the session belongs to; `identity` says
/// which persona harvested it (W139A), and the two together are the cache key,
/// so a session can only ever be offered back to its own identity.
#[cfg(feature = "m4-tls")]
unsafe extern "C" fn harvest_new_session(
    ssl: *mut boringssl::Ssl,
    session: *mut boringssl::SslSession,
) -> std::ffi::c_int {
    let Some(origin) = boringssl::origin_tag(ssl) else {
        // Untagged connection (a raw `Connection::connect` caller): nothing to
        // key the session by, so let BoringSSL keep its reference.
        return 0;
    };
    // An untagged identity is the default partition, never a new one.
    let identity = boringssl::identity_tag(ssl).unwrap_or_else(|| DEFAULT_IDENTITY.to_string());
    let Some(owned) = boringssl::Session::from_raw_ref(session) else {
        return 0;
    };
    if !owned.is_resumable() {
        return 0;
    }
    let key = session::CacheKey::new(origin, identity);
    session_store().store(&key, owned);
    1
}

static DEFAULT_CONNECTOR: OnceLock<TlsConnector> = OnceLock::new();

/// KYVELIX-W475A: process-wide cache of the heavy, identity-independent TLS
/// parts (BoringSSL `SSL_CTX` + rustls `ClientConfig`). `TlsConnector::new`
/// used to build both from scratch for every `Client` — measured 24,816 B and
/// 5.34 ms each, so the 20 subresource clients paid ~0.5 MB and ~106 ms of
/// startup. The identity is NOT part of the cached parts: it is stamped onto
/// each `SSL` per connection from the connector's own `identity` field, so
/// sharing the context across identities preserves the W139A/W390A session
/// partition exactly.
#[cfg(feature = "m4-tls")]
type CachedTlsParts = (Arc<boringssl::Context>, Arc<ClientConfig>);
#[cfg(not(feature = "m4-tls"))]
type CachedTlsParts = Arc<ClientConfig>;

static TLS_PARTS: OnceLock<Mutex<HashMap<String, CachedTlsParts>>> = OnceLock::new();

fn tls_parts_key(tls: &TlsConfig) -> String {
    format!(
        "{}\u{1f}{}\u{1f}{}\u{1f}{}",
        tls.persona_profile.name(),
        tls.danger_accept_invalid_certs,
        tls.enable_tls12,
        tls.alpn.join(",")
    )
}

impl TlsConnector {
    pub fn new(tls: &TlsConfig) -> Result<Self, NetError> {
        let key = tls_parts_key(tls);
        let cache = TLS_PARTS.get_or_init(|| Mutex::new(HashMap::new()));
        let mut guard = cache.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(parts) = guard.get(&key) {
            #[cfg(feature = "m4-tls")]
            {
                return Ok(Self {
                    ctx: Arc::clone(&parts.0),
                    persona: tls_persona_for(tls.persona_profile),
                    identity: session::partition_identity(
                        &tls.identity,
                        tls.persona_profile.name(),
                    ),
                    rustls_cfg: Arc::clone(&parts.1),
                });
            }
            #[cfg(not(feature = "m4-tls"))]
            {
                return Ok(Self {
                    rustls_cfg: Arc::clone(parts),
                });
            }
        }
        #[cfg(feature = "m4-tls")]
        {
            let persona = tls_persona_for(tls.persona_profile);
            let ctx = boringssl::Context::new(persona).map_err(NetError::Tls)?;

            if tls.danger_accept_invalid_certs {
                // Tests / mock servers with self-signed certs: accept anything
                // (mirrors the rustls `NoVerifier` path).
                ctx.accept_any_certificate();
            } else {
                // Production: verify the chain. BoringSSL's default verification
                // trusts the platform CA store (the pragmatic mirror of the rustls
                // client path's `webpki-roots`; that crate exposes only SPKI trust
                // anchors, not full certificate DER, so it cannot feed BoringSSL's
                // `X509_STORE` directly).
                ctx.require_peer_verification();
                if let Err(e) = ctx.use_default_verify_paths() {
                    // Non-fatal: the connector still builds (matching the rustls
                    // path, whose store always loads). With SSL_VERIFY_PEER set and
                    // no roots, handshakes fail CLOSED (rejected), never silently
                    // accepted.
                    eprintln!(
                        "kyvelix net/tls: default verify paths unavailable ({e}); \
                         TLS verification will fail closed"
                    );
                }
            }

            // W138A: client session resumption. BoringSSL has no internal
            // client cache, so this is what makes the new-session callback
            // fire at all (see `ssl_update_cache`: "Clients never use the
            // internal session cache"). Without the `SSL_SESS_CACHE_CLIENT`
            // bit BoringSSL silently never calls `harvest_new_session`.
            // (A fresh SSL_CTX defaults to SSL_SESS_CACHE_SERVER.)
            let prev_mode = ctx.enable_client_session_cache();
            debug_assert_eq!(
                prev_mode,
                boringssl::SSL_SESS_CACHE_SERVER,
                "unexpected prior session-cache mode"
            );
            debug_assert_eq!(
                ctx.session_cache_mode(),
                boringssl::SSL_SESS_CACHE_CLIENT,
                "client session cache mode must be enabled"
            );
            ctx.set_new_session_callback(Some(harvest_new_session));

            // W161A: the rustls config is built under BOTH feature
            // configurations — it is what the nested (TLS-in-TLS) origin
            // handshake through an `https://` proxy runs on, and what the
            // H3/QUIC path already used.
            let rustls_cfg = Arc::new(tls.build_client_config()?);
            let parts = (Arc::new(ctx), rustls_cfg);
            if guard.len() >= 128 {
                guard.clear();
            }
            guard.insert(key, parts.clone());
            Ok(Self {
                ctx: parts.0,
                persona,
                // W390A: the cache partition is (persona profile, identity),
                // not identity alone — two TlsConfigs differing only in
                // `persona_profile` must never share tickets even when both
                // leave `identity` at its default. The harvest callback reads
                // this composite string back off the SSL ex_data tag.
                identity: session::partition_identity(
                    &tls.identity,
                    tls.persona_profile.name(),
                ),
                rustls_cfg: parts.1,
            })
        }
        #[cfg(not(feature = "m4-tls"))]
        {
            // No BoringSSL: fall back to the rustls client config (the same
            // config the H3/QUIC path uses). No JA3/JA4 molding — tool
            // binaries that never make outbound client connections use this.
            let rustls_cfg = Arc::new(tls.build_client_config()?);
            if guard.len() >= 128 {
                guard.clear();
            }
            guard.insert(key, Arc::clone(&rustls_cfg));
            Ok(Self { rustls_cfg })
        }
    }

    /// Process-wide default (Chrome 131 persona, h2-then-http/1.1 ALPN).
    pub fn default_connector() -> &'static TlsConnector {
        DEFAULT_CONNECTOR.get_or_init(|| {
            Self::new(&TlsConfig::default()).expect("default BoringSSL config must build")
        })
    }

    /// Wrap an already-connected stream with TLS for `server_name`, returning
    /// the stream **and the negotiated ALPN protocol** (`"h2"` / `"http/1.1"`
    /// / `None`).
    ///
    /// This is THE interface contract with the HTTP client: callers branch on
    /// the negotiated protocol to pick HTTP/2 vs HTTP/1.1.
    ///
    /// Sessions are cached by `(host[:port], identity)` here; prefer
    /// [`Self::wrap_with_alpn_on`] when the port is known so two services on
    /// one host never share a session. The identity half comes from the
    /// connector's [`TlsConfig::identity`].
    pub fn wrap_with_alpn(
        &self,
        stream: TcpStream,
        server_name: &str,
    ) -> Result<(TlsStream, Option<String>), NetError> {
        self.wrap_with_alpn_on(stream, server_name, None, None)
    }

    /// [`Self::wrap_with_alpn`] with an explicit port for the session-cache key.
    ///
    /// `port` should be the TCP port actually connected to. `None` degrades to
    /// host-only keying (the [`Self::wrap_with_alpn`] behaviour).
    ///
    /// `early_data` optionally provides TLS 1.3 early data (0-RTT) bytes to
    /// send with the initial flight when resuming a cached session. Only
    /// meaningful when `resume` (a cached session) is available; the caller
    /// should check [`TlsStream::early_data_accepted`] after the handshake to
    /// learn whether the server accepted the early data.
    pub fn wrap_with_alpn_on(
        &self,
        stream: TcpStream,
        server_name: &str,
        port: Option<u16>,
        early_data: Option<&[u8]>,
    ) -> Result<(TlsStream, Option<String>), NetError> {
        // Validate the name exactly as the rustls path did: this rejects
        // empty / malformed hostnames BEFORE any blocking handshake (a silent
        // listener would otherwise hang `SSL_connect`).
        ServerName::try_from(server_name.to_string())
            .map_err(|e| NetError::Tls(format!("bad server name {server_name:?}: {e}")))?;
        #[cfg(feature = "m4-tls")]
        {
            // Chrome sends no SNI for a bare IP literal.
            let sni: Option<&str> = if server_name.parse::<std::net::IpAddr>().is_ok() {
                None
            } else {
                Some(server_name)
            };
            // W139A: the key is (origin, identity). The identity half is what
            // stops this connector from offering — or harvesting into — another
            // persona's partition of the process-global cache.
            let key = cache_key(server_name, port, &self.identity);
            // Offer a cached session for this key, if we have one. The
            // returned `Session` owns its own `SSL_SESSION` reference, so the
            // pointer stays valid for the whole handshake no matter what other
            // threads do to the cache meanwhile.
            let resume = session_store().acquire(&key);
            // KYVELIX-W414A: early data is caller-selected (idempotent
            // GET/HEAD only), kill-switchable, and suppressed for a ticket a
            // server has already rejected as 0-RTT. The BoringSSL wrapper
            // treats `Some(..)` as the enable flag; the actual early bytes are
            // the first `SSL_write`s the caller makes after this returns (see
            // `Connection::connect`'s early-data contract).
            let early_data = if early_data.is_some()
                && session::early_data_enabled()
                && !session_store().early_data_rejected(&key)
            {
                early_data
            } else {
                None
            };
            let conn = boringssl::Connection::connect(
                &self.ctx,
                stream,
                sni,
                self.persona,
                resume.as_ref(),
                Some(&key.origin),
                Some(&self.identity),
                early_data,
            )
            .map_err(NetError::Tls)?;
            let alpn = conn.negotiated_alpn();
            Ok((TlsStream::new(conn), alpn))
        }
        #[cfg(not(feature = "m4-tls"))]
        {
            // rustls fallback: no molding, no early data, but the same
            // negotiated-ALPN contract for the HTTP client's h1/h2 branch.
            let _ = (port, early_data);
            use rustls::ClientConnection;
            let name = ServerName::try_from(server_name.to_string())
                .map_err(|e| NetError::Tls(e.to_string()))?;
            let conn = ClientConnection::new(Arc::clone(&self.rustls_cfg), name)
                .map_err(|e| NetError::Tls(e.to_string()))?;
            let stream = rustls::StreamOwned::new(conn, stream);
            let alpn = stream
                .conn
                .alpn_protocol()
                .map(|p| String::from_utf8_lossy(p).into_owned());
            Ok((TlsStream { inner: stream }, alpn))
        }
    }

    /// KYVELIX-W414A: remember that the cached ticket for `host:port` under
    /// this connector's partition was rejected as TLS 1.3 early data.
    ///
    /// The session cache suppresses further 0-RTT offers for that ticket
    /// until a fresh one is harvested, so a server that grants 0-RTT-capable
    /// tickets but declines 0-RTT costs one rejected attempt, not one per
    /// reconnect.
    pub fn note_early_data_rejected(&self, host: &str, port: Option<u16>) {
        #[cfg(feature = "m4-tls")]
        {
            let key = cache_key(host, port, &self.identity);
            session_store().mark_early_data_rejected(&key);
        }
        #[cfg(not(feature = "m4-tls"))]
        {
            let _ = (host, port);
        }
    }

    /// Wrap an already-connected stream with TLS for `server_name`.
    ///
    /// Thin wrapper over [`Self::wrap_with_alpn`] for callers that do not need
    /// the negotiated ALPN protocol.
    pub fn wrap(&self, stream: TcpStream, server_name: &str) -> Result<TlsStream, NetError> {
        self.wrap_with_alpn(stream, server_name).map(|(s, _)| s)
    }

    /// Wrap an ALREADY-TLS transport in a second, nested TLS client handshake
    /// — TLS-in-TLS, the shape an `https://` proxy forces on a secure origin
    /// (KYVELIX-W161A).
    ///
    /// [`Self::wrap_with_alpn_on`] is BoringSSL, and BoringSSL's `Connection`
    /// is bound to a raw file descriptor (`SSL_set_fd`), so it can only ever
    /// wrap a `TcpStream`. A CONNECT tunnel that itself runs over TLS to the
    /// proxy hands the ORIGIN handshake a stream whose plaintext never touches
    /// a socket, so that handshake runs through rustls here: same
    /// negotiated-ALPN contract, same `danger_accept_invalid_certs` honour,
    /// and no JA3/JA4 molding (the vendored BoringSSL wrapper exposes no BIO
    /// API, so it cannot nest).
    ///
    /// The handshake is driven to completion before returning — the negotiated
    /// ALPN is what the HTTP client branches on, and it is only known once the
    /// ServerHello is in.
    pub fn wrap_stream_with_alpn<S: Read + Write + Send + 'static>(
        &self,
        stream: S,
        server_name: &str,
    ) -> Result<(RustlsStream<S>, Option<String>), NetError> {
        // Same name validation as the BoringSSL path: an empty or malformed
        // hostname is rejected before any blocking handshake.
        let name = ServerName::try_from(server_name.to_string())
            .map_err(|e| NetError::Tls(format!("bad server name {server_name:?}: {e}")))?;
        let conn = rustls::ClientConnection::new(Arc::clone(&self.rustls_cfg), name)
            .map_err(|e| NetError::Tls(e.to_string()))?;
        let mut owned = rustls::StreamOwned::new(conn, stream);
        {
            let rustls::StreamOwned { conn, sock } = &mut owned;
            while conn.is_handshaking() {
                conn.complete_io(sock).map_err(NetError::Io)?;
            }
        }
        let alpn = owned
            .conn
            .alpn_protocol()
            .map(|p| String::from_utf8_lossy(p).into_owned());
        Ok((RustlsStream { inner: owned }, alpn))
    }
}

/// A rustls client stream over an arbitrary transport: the nested (origin)
/// half of TLS-in-TLS through an `https://` proxy (KYVELIX-W161A).
///
/// [`TlsStream`] is BoringSSL and therefore socket-bound; this is its
/// stream-based counterpart, carrying the same negotiated-ALPN contract the
/// HTTP client branches on.
pub struct RustlsStream<S: Read + Write> {
    inner: rustls::StreamOwned<rustls::ClientConnection, S>,
}

impl<S: Read + Write> RustlsStream<S> {
    /// Negotiated ALPN protocol (`"h2"` / `"http/1.1"` / `None`).
    pub fn negotiated_alpn(&self) -> Option<String> {
        self.inner
            .conn
            .alpn_protocol()
            .map(|p| String::from_utf8_lossy(p).into_owned())
    }

    /// Negotiated TLS version string (e.g. `TLSv1.3`).
    pub fn version(&self) -> String {
        self.inner
            .conn
            .protocol_version()
            .map(|v| format!("{v:?}"))
            .unwrap_or_default()
    }

    /// Negotiated cipher suite standard name (e.g. `TLS_AES_128_GCM_SHA256`).
    pub fn cipher(&self) -> String {
        self.inner
            .conn
            .negotiated_cipher_suite()
            .map(|c| format!("{:?}", c.suite()))
            .unwrap_or_default()
    }
}

impl<S: Read + Write> Read for RustlsStream<S> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.inner.read(buf)
    }
}

impl<S: Read + Write> Write for RustlsStream<S> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.inner.write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// Boxable TLS-over-TCP stream (implements [`crate::h1::Io`]).
///
/// `m4-tls`: backed by a BoringSSL connection (molded ClientHello).
/// Otherwise: the rustls `StreamOwned` fallback.
pub struct TlsStream {
    #[cfg(feature = "m4-tls")]
    inner: boringssl::Connection,
    #[cfg(not(feature = "m4-tls"))]
    inner: rustls::StreamOwned<rustls::ClientConnection, TcpStream>,
}

impl TlsStream {
    #[cfg(feature = "m4-tls")]
    fn new(inner: boringssl::Connection) -> Self {
        Self { inner }
    }

    /// Negotiated ALPN protocol (`"h2"` / `"http/1.1"` / `None`).
    pub fn negotiated_alpn(&self) -> Option<String> {
        #[cfg(feature = "m4-tls")]
        {
            self.inner.negotiated_alpn()
        }
        #[cfg(not(feature = "m4-tls"))]
        {
            self.inner
                .conn
                .alpn_protocol()
                .map(|p| String::from_utf8_lossy(p).into_owned())
        }
    }

    /// Negotiated TLS version string (e.g. `TLSv1.3`).
    pub fn version(&self) -> String {
        #[cfg(feature = "m4-tls")]
        {
            self.inner.version()
        }
        #[cfg(not(feature = "m4-tls"))]
        {
            self.inner
                .conn
                .protocol_version()
                .map(|v| format!("{v:?}"))
                .unwrap_or_default()
        }
    }

    /// Negotiated cipher suite standard name (e.g. `TLS_AES_128_GCM_SHA256`).
    pub fn cipher(&self) -> String {
        #[cfg(feature = "m4-tls")]
        {
            self.inner.cipher()
        }
        #[cfg(not(feature = "m4-tls"))]
        {
            self.inner
                .conn
                .negotiated_cipher_suite()
                .map(|c| format!("{:?}", c.suite()))
                .unwrap_or_default()
        }
    }

    /// True when this connection resumed a cached session (abbreviated
    /// handshake) instead of performing a full key exchange (W138A).
    ///
    /// This is the client-side proof of resumption; the server-side proof is
    /// that it sends no certificate chain.
    pub fn session_reused(&self) -> bool {
        #[cfg(feature = "m4-tls")]
        {
            self.inner.session_reused()
        }
        #[cfg(not(feature = "m4-tls"))]
        {
            false
        }
    }

    /// Whether the server accepted this connection's early data (0-RTT).
    ///
    /// `Some(true)` when early data was accepted, `Some(false)` when it was
    /// rejected, `None` when early data was not negotiated. Only meaningful
    /// on the BoringSSL client path with `m4-tls`.
    ///
    /// KYVELIX-W414A caveat: the wrapper samples this immediately after
    /// `SSL_connect`. When a 0-RTT offer makes BoringSSL return before the
    /// ServerHello, the verdict is not known yet and reads `Some(false)`.
    /// Acceptance/rejection is therefore observed where it is definitive:
    /// accepted 0-RTT delivers the response on the first read; rejection
    /// surfaces as [`NetError::Io`] with the W414A early-data token (mapped
    /// from `SSL_ERROR_EARLY_DATA_REJECTED`). Do NOT use this accessor to
    /// decide whether the request rode 0-RTT.
    pub fn early_data_accepted(&self) -> Option<bool> {
        #[cfg(feature = "m4-tls")]
        {
            self.inner.early_data_accepted()
        }
        #[cfg(not(feature = "m4-tls"))]
        {
            None
        }
    }
}

/// KYVELIX-W414A: the BoringSSL wrapper maps `SSL_get_error == 15`
/// (`SSL_ERROR_EARLY_DATA_REJECTED`) to an `InvalidData` io::Error whose
/// message is `"boringssl error 15"` (it has no dedicated error variant).
/// The wrapper lives in `third_party/boringssl`, outside `net`'s ownership,
/// so `TlsStream` translates that exact sentinel into a recognisable token;
/// the HTTP client depends on this to retry a rejected idempotent request
/// transparently over a fresh 1-RTT connection.
const EARLY_DATA_REJECTED_TOKEN: &str = "kyvelix-tls: early data rejected";

#[cfg(feature = "m4-tls")]
fn map_ssl_io_error(e: std::io::Error) -> std::io::Error {
    if e.kind() == std::io::ErrorKind::InvalidData && e.to_string() == "boringssl error 15" {
        std::io::Error::new(std::io::ErrorKind::Other, EARLY_DATA_REJECTED_TOKEN)
    } else {
        e
    }
}

#[cfg(not(feature = "m4-tls"))]
fn map_ssl_io_error(e: std::io::Error) -> std::io::Error {
    e
}

/// True when `e` is BoringSSL's `SSL_ERROR_EARLY_DATA_REJECTED` surfaced
/// through [`TlsStream`] (KYVELIX-W414A).
pub(crate) fn is_early_data_rejected(e: &NetError) -> bool {
    matches!(e, NetError::Io(io) if io.to_string() == EARLY_DATA_REJECTED_TOKEN)
}

/// Whether TLS 1.3 0-RTT early data is enabled (kill switch
/// `KYVELIX_NET_TLS_0RTT=0`). Always false without the BoringSSL backend.
pub(crate) fn early_data_enabled() -> bool {
    #[cfg(feature = "m4-tls")]
    {
        session::early_data_enabled()
    }
    #[cfg(not(feature = "m4-tls"))]
    {
        false
    }
}

impl Read for TlsStream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.inner.read(buf).map_err(map_ssl_io_error)
    }
}

impl Write for TlsStream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.inner.write(buf).map_err(map_ssl_io_error)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// Verifier accepting any certificate. Only reachable when
/// [`TlsConfig::danger_accept_invalid_certs`] is set (tests / mock servers),
/// and only on the rustls H3/QUIC path.
#[doc(hidden)]
mod danger {
    use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
    use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
    use rustls::{DigitallySignedStruct, SignatureScheme};

    #[derive(Debug)]
    pub struct NoVerifier;

    impl ServerCertVerifier for NoVerifier {
        fn verify_server_cert(
            &self,
            _end_entity: &CertificateDer<'_>,
            _intermediates: &[CertificateDer<'_>],
            _server_name: &ServerName<'_>,
            _ocsp_response: &[u8],
            _now: UnixTime,
        ) -> Result<ServerCertVerified, rustls::Error> {
            Ok(ServerCertVerified::assertion())
        }

        fn verify_tls12_signature(
            &self,
            _message: &[u8],
            _cert: &CertificateDer<'_>,
            _dss: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, rustls::Error> {
            Ok(HandshakeSignatureValid::assertion())
        }

        fn verify_tls13_signature(
            &self,
            _message: &[u8],
            _cert: &CertificateDer<'_>,
            _dss: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, rustls::Error> {
            Ok(HandshakeSignatureValid::assertion())
        }

        fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
            vec![
                SignatureScheme::RSA_PKCS1_SHA256,
                SignatureScheme::RSA_PKCS1_SHA384,
                SignatureScheme::RSA_PKCS1_SHA512,
                SignatureScheme::ECDSA_NISTP256_SHA256,
                SignatureScheme::ECDSA_NISTP384_SHA384,
                SignatureScheme::ECDSA_NISTP521_SHA512,
                SignatureScheme::RSA_PSS_SHA256,
                SignatureScheme::RSA_PSS_SHA384,
                SignatureScheme::RSA_PSS_SHA512,
                SignatureScheme::ED25519,
            ]
        }
    }
}

#[allow(unused_imports)]
use danger::NoVerifier;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_connector_offers_h2_then_http1() {
        // The default persona (Chrome131Win11) must offer h2 first — Agent B's
        // client.rs branches on the negotiated ALPN from `wrap_with_alpn`.
        #[cfg(feature = "m4-tls")]
        {
            let persona = tls_persona_for(TlsConfig::default().persona_profile);
            assert_eq!(persona.alpn, &["h2", "http/1.1"]);
        }
        // The production (verify) connector must build.
        TlsConnector::new(&TlsConfig::default()).expect("default connector builds");
        TlsConnector::default_connector();
    }

    #[test]
    fn bad_server_name_rejected() {
        let c = TlsConnector::default_connector();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let stream = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        // Rejected at name validation, before any blocking handshake.
        let res = c.wrap(stream, "not a host!");
        assert!(matches!(res, Err(NetError::Tls(_))));
    }
}
