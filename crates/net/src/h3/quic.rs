//! QUIC transport layer using quinn (M10).
//!
//! Implements Chrome-parity transport parameters and connection handling.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use quinn::{ClientConfig, Connection, Endpoint, TransportConfig, VarInt};
use rustls::pki_types::ServerName;

use crate::error::NetError;
use crate::tls::TlsConfig;

/// quinn-proto's hard cap on the number of **outstanding** (non-retired)
/// remote connection IDs a client will track.
///
/// `quinn_proto::cid_queue::CidQueue::LEN` (quinn-proto 0.11.19,
/// `cid_queue.rs:125`) is a `pub(crate) const` with **no configuration knob**:
/// neither `TransportConfig` nor `EndpointConfig` exposes anything
/// CID-queue-related (only the *local* `cid_generator`), so quinn 0.11 offers
/// no way to raise it. A peer that issues a `NEW_CONNECTION_ID` whose sequence
/// number reaches `LEN + retired` trips `InsertError::ExceedsLimit` →
/// `TransportError::CONNECTION_ID_LIMIT_ERROR` and the connection is torn down
/// (quinn-proto `connection/mod.rs`, the `Frame::NewConnectionId` arm).
///
/// Chrome 131 advertises `active_connection_id_limit = 8` (captured), so a
/// server that honours the limit literally issues up to 7 new CIDs up front
/// with `retire_prior_to = 0` — three more than quinn can hold. Advertising
/// the captured value on a quinn-driven connection is therefore an interop
/// bug, not a fingerprint choice; see
/// [`TransportParams::quinn_safe_active_connection_id_limit`] and
/// [`ChromeQuicTransportParams::quinn_safe`](crate::h3::quic_hello::ChromeQuicTransportParams::quinn_safe).
pub const QUINN_REMOTE_CID_LIMIT: u64 = 5;

/// Chrome-parity QUIC transport parameters (readme.md §6.3).
#[derive(Debug, Clone)]
pub struct TransportParams {
    pub initial_max_data: u64,
    pub initial_max_stream_data_bidi_local: u64,
    pub initial_max_stream_data_bidi_remote: u64,
    pub initial_max_stream_data_uni: u64,
    pub initial_max_streams_bidi: u64,
    pub initial_max_streams_uni: u64,
    pub max_idle_timeout: Duration,
    pub max_udp_payload_size: u64,
    pub max_datagram_frame_size: u64,
    pub active_connection_id_limit: u64,
    pub disable_migration: bool,
    pub enable_0rtt: bool,
}

impl Default for TransportParams {
    fn default() -> Self {
        Self::chrome_131()
    }
}

impl TransportParams {
    /// Chrome 131 parity transport parameters, transcribed from a live capture
    /// of Chrome-for-Testing 131.0.6778.33 (netlog
    /// `QUIC_SESSION_TRANSPORT_PARAMETERS_SENT`; see `h3::quic_hello`).
    pub fn chrome_131() -> Self {
        Self {
            initial_max_data: 15 * 1024 * 1024,                  // 15728640
            initial_max_stream_data_bidi_local: 6 * 1024 * 1024, // 6291456
            initial_max_stream_data_bidi_remote: 6 * 1024 * 1024,
            initial_max_stream_data_uni: 6 * 1024 * 1024,
            initial_max_streams_bidi: 100,
            initial_max_streams_uni: 103,
            max_idle_timeout: Duration::from_secs(30), // 30000 ms
            max_udp_payload_size: 1472,
            max_datagram_frame_size: 65536,
            active_connection_id_limit: 8,
            disable_migration: true,
            enable_0rtt: false,
        }
    }

    /// The `active_connection_id_limit` a quinn-driven connection can safely
    /// advertise: the persona value clamped to quinn's remote-CID capacity
    /// ([`QUINN_REMOTE_CID_LIMIT`]).
    ///
    /// quinn-proto's client `CidQueue` holds at most 5 outstanding remote
    /// CIDs and exposes no knob to raise it, so advertising the captured 8
    /// makes a compliant server (one that honours the limit literally) issue
    /// more CIDs than quinn can track — the connection then dies with
    /// `CONNECTION_ID_LIMIT_ERROR` (W198A, reproduced live against
    /// nghttp2.org). The clamp keeps the wire value at or below what quinn
    /// can actually hold.
    pub fn quinn_safe_active_connection_id_limit(&self) -> u64 {
        self.active_connection_id_limit.min(QUINN_REMOTE_CID_LIMIT)
    }

    /// Apply to quinn's `TransportConfig`.
    ///
    /// quinn 0.11 derives the wire transport parameters from this config:
    /// `initial_max_data = receive_window`, all three stream windows =
    /// `stream_receive_window` (Chrome uses 6 MiB for all three, so this is
    /// exact), `initial_max_streams_* = max_concurrent_*_streams`,
    /// `max_datagram_frame_size = datagram_receive_buffer_size`.
    ///
    /// Known residual gaps vs Chrome (only fixable by a BoringSSL-backed
    /// `quinn::crypto::ClientConfig`, which serializes the params itself):
    /// `disable_active_migration` is always false on quinn clients, the
    /// parameter write order is shuffled, and quinn always sends
    /// `min_ack_delay` plus a random grease TP.
    pub fn apply_to_transport_config(&self, config: &mut TransportConfig) {
        config
            .max_concurrent_bidi_streams(VarInt::from_u64(self.initial_max_streams_bidi).unwrap());
        config.max_concurrent_uni_streams(VarInt::from_u64(self.initial_max_streams_uni).unwrap());
        config.receive_window(VarInt::from_u64(self.initial_max_data).unwrap());
        config.stream_receive_window(
            VarInt::from_u64(self.initial_max_stream_data_bidi_local).unwrap(),
        );
        config.max_idle_timeout(Some(self.max_idle_timeout.try_into().unwrap()));
        // Chrome's max_ack_delay is 25 ms (the RFC default Chrome sends).
        let mut ack_freq = quinn::AckFrequencyConfig::default();
        ack_freq.max_ack_delay(Some(Duration::from_millis(25)));
        config.ack_frequency_config(Some(ack_freq));
        config.datagram_receive_buffer_size(Some(self.max_datagram_frame_size as usize));
        // Chrome sends no keep-alive interval on the QUIC path.
        config.keep_alive_interval(None);
    }
}

/// QUIC transport configuration.
#[derive(Debug, Clone)]
pub struct QuicConfig {
    pub transport_params: TransportParams,
    pub tls_config: TlsConfig,
    pub alpn_protocols: Vec<Vec<u8>>,
    /// KYVELIX-W198A: explicit `active_connection_id_limit` to advertise on
    /// QUIC connections.
    ///
    /// `None` (the default) advertises the persona value clamped to quinn's
    /// remote-CID capacity — 5, not the captured Chrome 8 — because
    /// quinn-proto's client `CidQueue::LEN` is a hard-coded 5 with no
    /// configuration knob, and a server that issues a 6th outstanding
    /// `NEW_CONNECTION_ID` kills the connection with
    /// `CONNECTION_ID_LIMIT_ERROR`. The clamp costs one byte of the ext-57
    /// transport parameters and nothing else (JA3/JA4 are unchanged; see
    /// `quic_hello::cid_limit_clamp_does_not_change_ja3_ja4`).
    ///
    /// Set it only when the connection can actually hold that many
    /// outstanding remote CIDs — e.g. a future quinn-proto with a larger
    /// `CidQueue::LEN`, or a vendored/patched quinn-proto. Setting it above
    /// [`QUINN_REMOTE_CID_LIMIT`] on an unpatched quinn is an interop bug,
    /// not a fingerprint win.
    pub active_connection_id_limit: Option<u64>,
}

impl QuicConfig {
    /// Override the advertised `active_connection_id_limit` (see the field
    /// docs for when that is safe).
    pub fn with_active_connection_id_limit(mut self, limit: u64) -> Self {
        self.active_connection_id_limit = Some(limit);
        self
    }

    /// The `active_connection_id_limit` this config puts on the wire for a
    /// quinn-driven connection: the explicit override if set, otherwise the
    /// persona value clamped to quinn's remote-CID capacity.
    pub fn advertised_active_connection_id_limit(&self) -> u64 {
        self.active_connection_id_limit.unwrap_or_else(|| {
            self.transport_params
                .quinn_safe_active_connection_id_limit()
        })
    }
}

impl Default for QuicConfig {
    fn default() -> Self {
        Self {
            transport_params: TransportParams::chrome_131(),
            tls_config: TlsConfig::default(),
            // Chrome 131's QUIC hello offers ALPN "h3" only (captured: the
            // ALPN extension is exactly `02 68 33`).
            alpn_protocols: vec![b"h3".to_vec()],
            // KYVELIX-W198A: clamp the captured 8 down to quinn's real
            // remote-CID capacity (5) — see the field docs.
            active_connection_id_limit: None,
        }
    }
}

/// QUIC transport trait for abstraction (allows mock in tests).
pub trait QuicTransport: Send + Sync {
    fn connect(
        &self,
        host: &str,
        port: u16,
    ) -> Pin<Box<dyn Future<Output = Result<Box<dyn QuicConnection>, NetError>> + Send + '_>>;
    fn endpoint(&self) -> &Endpoint;
}

/// Real QUIC connection using quinn.
pub struct QuicConnectionImpl {
    conn: Connection,
}

impl QuicConnectionImpl {
    pub fn new(conn: Connection) -> Self {
        Self { conn }
    }

    pub fn connection(&self) -> &Connection {
        &self.conn
    }

    /// The ALPN protocol negotiated for this connection, if any.
    ///
    /// quinn hands the crypto session's `handshake_data()` back as a
    /// `Box<dyn Any>`; the concrete type is whichever
    /// `quinn::crypto::ClientConfig` built the session, so the downcast is
    /// feature-dependent. Both variants carry the same `protocol` field.
    pub fn negotiated_alpn(&self) -> Option<Vec<u8>> {
        let data = self.conn.handshake_data()?;
        #[cfg(feature = "quinn-glue")]
        let protocol = data
            .downcast_ref::<crate::h3::bsl_session::HandshakeData>()
            .and_then(|d| d.protocol.clone());
        #[cfg(not(feature = "quinn-glue"))]
        let protocol = data
            .downcast_ref::<quinn::crypto::rustls::HandshakeData>()
            .and_then(|d| d.protocol.clone());
        protocol
    }

    pub async fn open_bidi(&self) -> Result<(quinn::SendStream, quinn::RecvStream), NetError> {
        self.conn
            .open_bi()
            .await
            .map_err(|e| NetError::Quic(e.to_string()))
    }

    pub async fn open_uni(&self) -> Result<quinn::SendStream, NetError> {
        self.conn
            .open_uni()
            .await
            .map_err(|e| NetError::Quic(e.to_string()))
    }

    pub async fn accept_bidi(&self) -> Result<(quinn::SendStream, quinn::RecvStream), NetError> {
        self.conn
            .accept_bi()
            .await
            .map_err(|e| NetError::Quic(e.to_string()))
    }

    pub async fn accept_uni(&self) -> Result<quinn::RecvStream, NetError> {
        self.conn
            .accept_uni()
            .await
            .map_err(|e| NetError::Quic(e.to_string()))
    }

    pub fn close(&self, error_code: u64, reason: &[u8]) {
        let _ = self
            .conn
            .close(VarInt::from_u64(error_code).unwrap(), reason);
    }

    pub fn is_closed(&self) -> bool {
        self.conn.close_reason().is_some()
    }
}

impl QuicConnection for QuicConnectionImpl {
    fn open_bidi(
        &self,
    ) -> Pin<
        Box<
            dyn Future<
                    Output = Result<(Box<dyn QuicSendStream>, Box<dyn QuicRecvStream>), NetError>,
                > + Send
                + '_,
        >,
    > {
        let conn = self.conn.clone();
        Box::pin(async move {
            let (send, recv) = conn
                .open_bi()
                .await
                .map_err(|e| NetError::Quic(e.to_string()))?;
            Ok((
                Box::new(QuicSendStreamImpl::new(send)) as Box<dyn QuicSendStream>,
                Box::new(QuicRecvStreamImpl::new(recv)) as Box<dyn QuicRecvStream>,
            ))
        })
    }

    fn open_uni(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<Box<dyn QuicSendStream>, NetError>> + Send + '_>> {
        let conn = self.conn.clone();
        Box::pin(async move {
            let send = conn
                .open_uni()
                .await
                .map_err(|e| NetError::Quic(e.to_string()))?;
            Ok(Box::new(QuicSendStreamImpl::new(send)) as Box<dyn QuicSendStream>)
        })
    }

    fn accept_bidi(
        &self,
    ) -> Pin<
        Box<
            dyn Future<
                    Output = Result<(Box<dyn QuicSendStream>, Box<dyn QuicRecvStream>), NetError>,
                > + Send
                + '_,
        >,
    > {
        let conn = self.conn.clone();
        Box::pin(async move {
            let (send, recv) = conn
                .accept_bi()
                .await
                .map_err(|e| NetError::Quic(e.to_string()))?;
            Ok((
                Box::new(QuicSendStreamImpl::new(send)) as Box<dyn QuicSendStream>,
                Box::new(QuicRecvStreamImpl::new(recv)) as Box<dyn QuicRecvStream>,
            ))
        })
    }

    fn accept_uni(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<Box<dyn QuicRecvStream>, NetError>> + Send + '_>> {
        let conn = self.conn.clone();
        Box::pin(async move {
            let recv = conn
                .accept_uni()
                .await
                .map_err(|e| NetError::Quic(e.to_string()))?;
            Ok(Box::new(QuicRecvStreamImpl::new(recv)) as Box<dyn QuicRecvStream>)
        })
    }

    fn close(&self, error_code: u64, reason: &[u8]) {
        let _ = self
            .conn
            .close(VarInt::from_u64(error_code).unwrap(), reason);
    }

    fn is_closed(&self) -> bool {
        self.conn.close_reason().is_some()
    }
}

/// QUIC send stream trait.
pub trait QuicSendStream: Send + Sync {
    fn write_all(
        &mut self,
        buf: &[u8],
    ) -> Pin<Box<dyn Future<Output = Result<(), NetError>> + Send + '_>>;
    fn finish(&mut self) -> Pin<Box<dyn Future<Output = Result<(), NetError>> + Send + '_>>;
    fn reset(
        &mut self,
        error_code: u64,
    ) -> Pin<Box<dyn Future<Output = Result<(), NetError>> + Send + '_>>;
}

/// QUIC receive stream trait.
pub trait QuicRecvStream: Send + Sync {
    fn read(
        &mut self,
        buf: &mut [u8],
    ) -> Pin<Box<dyn Future<Output = Result<Option<usize>, NetError>> + Send + '_>>;
    fn read_to_end(
        &mut self,
        buf: &mut Vec<u8>,
    ) -> Pin<Box<dyn Future<Output = Result<usize, NetError>> + Send + '_>>;
    fn stop(
        &mut self,
        error_code: u64,
    ) -> Pin<Box<dyn Future<Output = Result<(), NetError>> + Send + '_>>;
}

/// QUIC connection trait.
pub trait QuicConnection: Send + Sync {
    fn open_bidi(
        &self,
    ) -> Pin<
        Box<
            dyn Future<
                    Output = Result<(Box<dyn QuicSendStream>, Box<dyn QuicRecvStream>), NetError>,
                > + Send
                + '_,
        >,
    >;
    fn open_uni(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<Box<dyn QuicSendStream>, NetError>> + Send + '_>>;
    fn accept_bidi(
        &self,
    ) -> Pin<
        Box<
            dyn Future<
                    Output = Result<(Box<dyn QuicSendStream>, Box<dyn QuicRecvStream>), NetError>,
                > + Send
                + '_,
        >,
    >;
    fn accept_uni(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<Box<dyn QuicRecvStream>, NetError>> + Send + '_>>;
    fn close(&self, error_code: u64, reason: &[u8]);
    fn is_closed(&self) -> bool;
}

/// Real QUIC send stream wrapper.
pub struct QuicSendStreamImpl {
    stream: quinn::SendStream,
}

impl QuicSendStreamImpl {
    pub fn new(stream: quinn::SendStream) -> Self {
        Self { stream }
    }
}

impl QuicSendStream for QuicSendStreamImpl {
    fn write_all(
        &mut self,
        buf: &[u8],
    ) -> Pin<Box<dyn Future<Output = Result<(), NetError>> + Send + '_>> {
        let stream = &mut self.stream;
        let buf = buf.to_vec();
        Box::pin(async move {
            stream
                .write_all(&buf)
                .await
                .map_err(|e| NetError::Quic(e.to_string()))
        })
    }

    fn finish(&mut self) -> Pin<Box<dyn Future<Output = Result<(), NetError>> + Send + '_>> {
        let stream = &mut self.stream;
        Box::pin(async move { stream.finish().map_err(|e| NetError::Quic(e.to_string())) })
    }

    fn reset(
        &mut self,
        error_code: u64,
    ) -> Pin<Box<dyn Future<Output = Result<(), NetError>> + Send + '_>> {
        let stream = &mut self.stream;
        Box::pin(async move {
            stream
                .reset(VarInt::from_u64(error_code).unwrap())
                .map_err(|e| NetError::Quic(e.to_string()))
        })
    }
}

/// Real QUIC receive stream wrapper.
pub struct QuicRecvStreamImpl {
    stream: quinn::RecvStream,
}

impl QuicRecvStreamImpl {
    pub fn new(stream: quinn::RecvStream) -> Self {
        Self { stream }
    }
}

impl QuicRecvStream for QuicRecvStreamImpl {
    fn read(
        &mut self,
        buf: &mut [u8],
    ) -> Pin<Box<dyn Future<Output = Result<Option<usize>, NetError>> + Send + '_>> {
        let stream = &mut self.stream;
        let mut buf = buf.to_vec();
        Box::pin(async move {
            let n = stream
                .read(&mut buf)
                .await
                .map_err(|e| NetError::Quic(e.to_string()))?;
            Ok(n)
        })
    }

    fn read_to_end(
        &mut self,
        buf: &mut Vec<u8>,
    ) -> Pin<Box<dyn Future<Output = Result<usize, NetError>> + Send + '_>> {
        let stream = &mut self.stream;
        let mut buf = buf.clone();
        Box::pin(async move {
            let data = stream
                .read_to_end(usize::MAX)
                .await
                .map_err(|e| NetError::Quic(e.to_string()))?;
            let n = data.len();
            buf.extend(data);
            Ok(n)
        })
    }

    fn stop(
        &mut self,
        error_code: u64,
    ) -> Pin<Box<dyn Future<Output = Result<(), NetError>> + Send + '_>> {
        let stream = &mut self.stream;
        Box::pin(async move {
            stream
                .stop(VarInt::from_u64(error_code).unwrap())
                .map_err(|e| NetError::Quic(e.to_string()))
        })
    }
}

/// Real QUIC transport using quinn.
pub struct QuicTransportImpl {
    endpoint: Endpoint,
    _client_config: ClientConfig,
    #[cfg_attr(not(feature = "quinn-glue"), allow(dead_code))]
    transport_config: Arc<TransportConfig>,
    /// KYVELIX-W497A: per-identity QUIC session resumption inputs.
    #[cfg(feature = "quinn-glue")]
    persona: &'static boringssl::TlsPersona,
    #[cfg(feature = "quinn-glue")]
    wire_params: Vec<u8>,
    #[cfg(feature = "quinn-glue")]
    profile: String,
    #[cfg(feature = "quinn-glue")]
    identity: String,
}

/// Zero-length connection IDs: Chrome 131 sends `scid_len=0` on fresh QUIC
/// connections (captured from the pinned Chrome-for-Testing build).
struct ZeroCidGenerator;

impl quinn::ConnectionIdGenerator for ZeroCidGenerator {
    fn generate_cid(&mut self) -> quinn::ConnectionId {
        quinn::ConnectionId::new(&[])
    }

    fn cid_len(&self) -> usize {
        0
    }

    fn cid_lifetime(&self) -> Option<Duration> {
        None
    }
}

impl QuicTransportImpl {
    pub fn new(config: QuicConfig) -> Result<Self, NetError> {
        let mut transport_config = TransportConfig::default();
        config
            .transport_params
            .apply_to_transport_config(&mut transport_config);

        // Chrome-parity endpoint config: max_udp_payload_size 1472 (captured),
        // zero-length SCID (captured), grease QUIC bit on (quinn's default,
        // matches Chrome sending TP 0x2ab2).
        let mut endpoint_config = quinn::EndpointConfig::default();
        endpoint_config
            .max_udp_payload_size(config.transport_params.max_udp_payload_size as u16)
            .map_err(|e| NetError::Quic(e.to_string()))?;
        endpoint_config.cid_generator(|| Box::new(ZeroCidGenerator));

        // Two crypto backends behind the same `quinn::crypto::ClientConfig`:
        //
        // * `quinn-glue` (default on `m4-tls`): BoringSSL molds the ClientHello
        //   from the persona, so the QUIC hello is byte-identical to the TCP
        //   one — same GREASE, same cipher order, same key shares, same ECH
        //   GREASE. This is the M4 JA3/JA4 requirement.
        // * otherwise: rustls' own QUIC config (the historical path).
        //
        // KYVELIX-W198A: the advertised `active_connection_id_limit` is
        // clamped to quinn's remote-CID capacity (5, not the captured 8) on
        // BOTH paths, because quinn-proto's client `CidQueue` — not the
        // crypto backend — is what overflows when a server issues more than
        // 5 outstanding NEW_CONNECTION_IDs. Under `quinn-glue` we own the
        // ext-57 bytes, so the clamp is applied here; on the rustls path
        // quinn-proto derives the parameter itself (2, because the
        // zero-length-SCID generator reports `cid_len() == 0`), which is
        // already within the queue.
        let transport_config = Arc::new(transport_config);
        #[cfg(feature = "quinn-glue")]
        let advertised_cid_limit = config.advertised_active_connection_id_limit();
        #[cfg(feature = "quinn-glue")]
        let persona = crate::tls::tls_persona_for(config.tls_config.persona_profile);
        #[cfg(feature = "quinn-glue")]
        let wire_params = {
            // Chrome 131 sends a zero-length SCID on a fresh connection.
            let mut wire_params = crate::h3::quic_hello::ChromeQuicTransportParams::chrome_131();
            wire_params.active_connection_id_limit = advertised_cid_limit;
            wire_params.serialize(&[])
        };
        #[cfg(feature = "quinn-glue")]
        let profile = config.tls_config.persona_profile.name().to_string();
        #[cfg(feature = "quinn-glue")]
        let identity = config.tls_config.identity.clone();
        #[cfg(feature = "quinn-glue")]
        let crypto: Arc<dyn quinn::crypto::ClientConfig> = Arc::new(
            crate::h3::bsl_session::BslClientConfig::new(
                persona,
                wire_params.clone(),
                profile.clone(),
                identity.clone(),
                0,
                false,
            ),
        );
        #[cfg(not(feature = "quinn-glue"))]
        let crypto: Arc<dyn quinn::crypto::ClientConfig> = {
            let mut tls_config = config.tls_config.build_client_config()?;
            tls_config.alpn_protocols = config.alpn_protocols;
            Arc::new(
                quinn::crypto::rustls::QuicClientConfig::try_from(tls_config)
                    .map_err(|e| NetError::Tls(e.to_string()))?,
            )
        };

        let mut client_config = ClientConfig::new(crypto);
        client_config.transport_config(transport_config.clone());

        let socket =
            std::net::UdpSocket::bind("0.0.0.0:0").map_err(|e| NetError::Quic(e.to_string()))?;
        let runtime = quinn::default_runtime()
            .ok_or_else(|| NetError::Quic("no async runtime available".to_string()))?;
        let mut endpoint = Endpoint::new(endpoint_config, None, socket, runtime)
            .map_err(|e| NetError::Quic(e.to_string()))?;
        endpoint.set_default_client_config(client_config.clone());

        Ok(Self {
            endpoint,
            _client_config: client_config,
            transport_config,
            #[cfg(feature = "quinn-glue")]
            persona,
            #[cfg(feature = "quinn-glue")]
            wire_params,
            #[cfg(feature = "quinn-glue")]
            profile,
            #[cfg(feature = "quinn-glue")]
            identity,
        })
    }

    /// KYVELIX-W497A: connect with a per-connection crypto config so the
    /// session-resumption partition knows the port and 0-RTT can be enabled
    /// only for idempotent requests.
    pub fn connect_with_0rtt(
        &self,
        addr: std::net::SocketAddr,
        host: &str,
        port: u16,
        allow_0rtt: bool,
    ) -> Result<quinn::Connecting, NetError> {
        #[cfg(feature = "quinn-glue")]
        {
            let crypto: Arc<dyn quinn::crypto::ClientConfig> = Arc::new(
                crate::h3::bsl_session::BslClientConfig::new(
                    self.persona,
                    self.wire_params.clone(),
                    self.profile.clone(),
                    self.identity.clone(),
                    port,
                    allow_0rtt,
                ),
            );
            let mut cc = ClientConfig::new(crypto);
            cc.transport_config(self.transport_config.clone());
            self.endpoint
                .connect_with(cc, addr, host)
                .map_err(|e| NetError::Quic(e.to_string()))
        }
        #[cfg(not(feature = "quinn-glue"))]
        {
            let _ = (port, allow_0rtt);
            self.endpoint
                .connect(addr, host)
                .map_err(|e| NetError::Quic(e.to_string()))
        }
    }
}

impl QuicTransport for QuicTransportImpl {
    fn connect(
        &self,
        host: &str,
        port: u16,
    ) -> Pin<Box<dyn Future<Output = Result<Box<dyn QuicConnection>, NetError>> + Send + '_>> {
        let host = host.to_string();
        Box::pin(async move {
            let _server_name = ServerName::try_from(host.clone())
                .map_err(|_| NetError::InvalidHost(host.clone()))?
                .to_owned();

            let addr: std::net::SocketAddr = format!("{host}:{port}")
                .parse()
                .map_err(|e: std::net::AddrParseError| NetError::Quic(e.to_string()))?;
            let conn = self
                .connect_with_0rtt(addr, &host, port, false)?
                .await
                .map_err(|e| NetError::Quic(e.to_string()))?;

            Ok(Box::new(QuicConnectionImpl::new(conn)) as Box<dyn QuicConnection>)
        })
    }

    fn endpoint(&self) -> &Endpoint {
        &self.endpoint
    }
}

/// Mock QUIC transport for testing (in-memory).
#[cfg(test)]
pub mod mock {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    #[derive(Clone)]
    pub struct MockQuicTransport {
        pub connections: Arc<Mutex<VecDeque<MockConnection>>>,
    }

    impl MockQuicTransport {
        pub fn new() -> Self {
            Self {
                connections: Arc::new(Mutex::new(VecDeque::new())),
            }
        }

        pub fn push_connection(&self, conn: MockConnection) {
            self.connections.lock().unwrap().push_back(conn);
        }
    }

    impl QuicTransport for MockQuicTransport {
        fn connect(
            &self,
            _host: &str,
            _port: u16,
        ) -> Pin<Box<dyn Future<Output = Result<Box<dyn QuicConnection>, NetError>> + Send + '_>>
        {
            let conns = self.connections.clone();
            Box::pin(async move {
                let mut guard = conns.lock().unwrap();
                guard
                    .pop_front()
                    .map(|c| Box::new(c) as Box<dyn QuicConnection>)
                    .ok_or_else(|| NetError::Quic("no mock connection available".into()))
            })
        }

        fn endpoint(&self) -> &Endpoint {
            panic!("MockQuicTransport has no real endpoint")
        }
    }

    pub struct MockConnection {
        pub bidi_streams: Arc<Mutex<VecDeque<(MockSendStream, MockRecvStream)>>>,
        pub uni_streams: Arc<Mutex<VecDeque<MockSendStream>>>,
        pub closed: Arc<Mutex<bool>>,
    }

    impl MockConnection {
        pub fn new() -> Self {
            Self {
                bidi_streams: Arc::new(Mutex::new(VecDeque::new())),
                uni_streams: Arc::new(Mutex::new(VecDeque::new())),
                closed: Arc::new(Mutex::new(false)),
            }
        }

        pub fn push_bidi(&self, send: MockSendStream, recv: MockRecvStream) {
            self.bidi_streams.lock().unwrap().push_back((send, recv));
        }

        pub fn push_uni(&self, send: MockSendStream) {
            self.uni_streams.lock().unwrap().push_back(send);
        }
    }

    impl QuicConnection for MockConnection {
        fn open_bidi(
            &self,
        ) -> Pin<
            Box<
                dyn Future<
                        Output = Result<
                            (Box<dyn QuicSendStream>, Box<dyn QuicRecvStream>),
                            NetError,
                        >,
                    > + Send
                    + '_,
            >,
        > {
            let streams = self.bidi_streams.clone();
            Box::pin(async move {
                let mut guard = streams.lock().unwrap();
                guard
                    .pop_front()
                    .map(|(s, r)| {
                        (
                            Box::new(s) as Box<dyn QuicSendStream>,
                            Box::new(r) as Box<dyn QuicRecvStream>,
                        )
                    })
                    .ok_or_else(|| NetError::Quic("no mock bidi stream".into()))
            })
        }

        fn open_uni(
            &self,
        ) -> Pin<Box<dyn Future<Output = Result<Box<dyn QuicSendStream>, NetError>> + Send + '_>>
        {
            let streams = self.uni_streams.clone();
            Box::pin(async move {
                let mut guard = streams.lock().unwrap();
                guard
                    .pop_front()
                    .map(|s| Box::new(s) as Box<dyn QuicSendStream>)
                    .ok_or_else(|| NetError::Quic("no mock uni stream".into()))
            })
        }

        fn accept_bidi(
            &self,
        ) -> Pin<
            Box<
                dyn Future<
                        Output = Result<
                            (Box<dyn QuicSendStream>, Box<dyn QuicRecvStream>),
                            NetError,
                        >,
                    > + Send
                    + '_,
            >,
        > {
            self.open_bidi()
        }

        fn accept_uni(
            &self,
        ) -> Pin<Box<dyn Future<Output = Result<Box<dyn QuicRecvStream>, NetError>> + Send + '_>>
        {
            Box::pin(async { Err(NetError::Quic("not implemented".into())) })
        }

        fn close(&self, _error_code: u64, _reason: &[u8]) {
            *self.closed.lock().unwrap() = true;
        }

        fn is_closed(&self) -> bool {
            *self.closed.lock().unwrap()
        }
    }

    #[derive(Clone)]
    pub struct MockSendStream {
        data: Arc<Mutex<Vec<u8>>>,
        finished: Arc<Mutex<bool>>,
    }

    impl MockSendStream {
        pub fn new() -> Self {
            Self {
                data: Arc::new(Mutex::new(Vec::new())),
                finished: Arc::new(Mutex::new(false)),
            }
        }

        pub fn take_data(&self) -> Vec<u8> {
            std::mem::take(&mut *self.data.lock().unwrap())
        }
    }

    impl QuicSendStream for MockSendStream {
        fn write_all(
            &mut self,
            buf: &[u8],
        ) -> Pin<Box<dyn Future<Output = Result<(), NetError>> + Send + '_>> {
            let data = self.data.clone();
            let buf = buf.to_vec();
            Box::pin(async move {
                data.lock().unwrap().extend_from_slice(&buf);
                Ok(())
            })
        }

        fn finish(&mut self) -> Pin<Box<dyn Future<Output = Result<(), NetError>> + Send + '_>> {
            let finished = self.finished.clone();
            Box::pin(async move {
                *finished.lock().unwrap() = true;
                Ok(())
            })
        }

        fn reset(
            &mut self,
            _error_code: u64,
        ) -> Pin<Box<dyn Future<Output = Result<(), NetError>> + Send + '_>> {
            let finished = self.finished.clone();
            Box::pin(async move {
                *finished.lock().unwrap() = true;
                Ok(())
            })
        }
    }

    #[derive(Clone)]
    pub struct MockRecvStream {
        data: Arc<Mutex<VecDeque<u8>>>,
        closed: Arc<Mutex<bool>>,
    }

    impl MockRecvStream {
        pub fn new(data: Vec<u8>) -> Self {
            Self {
                data: Arc::new(Mutex::new(data.into())),
                closed: Arc::new(Mutex::new(false)),
            }
        }
    }

    impl QuicRecvStream for MockRecvStream {
        fn read(
            &mut self,
            buf: &mut [u8],
        ) -> Pin<Box<dyn Future<Output = Result<Option<usize>, NetError>> + Send + '_>> {
            let data = self.data.clone();
            let mut buf = buf.to_vec();
            Box::pin(async move {
                let mut data = data.lock().unwrap();
                if data.is_empty() {
                    return Ok(None);
                }
                let len = buf.len().min(data.len());
                for i in 0..len {
                    buf[i] = data.pop_front().unwrap();
                }
                Ok(Some(len))
            })
        }

        fn read_to_end(
            &mut self,
            buf: &mut Vec<u8>,
        ) -> Pin<Box<dyn Future<Output = Result<usize, NetError>> + Send + '_>> {
            let data = self.data.clone();
            let mut data = data.lock().unwrap();
            let len = data.len();
            buf.extend(data.drain(..));
            Box::pin(std::future::ready(Ok(len)))
        }

        fn stop(
            &mut self,
            _error_code: u64,
        ) -> Pin<Box<dyn Future<Output = Result<(), NetError>> + Send + '_>> {
            let closed = self.closed.clone();
            Box::pin(async move {
                *closed.lock().unwrap() = true;
                Ok(())
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mock::*;

    #[tokio::test]
    async fn mock_transport_roundtrip() {
        let transport = MockQuicTransport::new();
        let conn = MockConnection::new();
        let (send, recv) = (
            MockSendStream::new(),
            MockRecvStream::new(b"hello".to_vec()),
        );
        conn.push_bidi(send.clone(), recv);
        transport.push_connection(conn);

        let boxed_conn = transport.connect("example.com", 443).await.unwrap();
        let (mut send_stream, mut recv_stream) = boxed_conn.open_bidi().await.unwrap();
        send_stream.write_all(b"test").await.unwrap();
        send_stream.finish().await.unwrap();

        let mut buf = Vec::new();
        recv_stream.read_to_end(&mut buf).await.unwrap();
        assert_eq!(buf, b"hello");
    }

    #[test]
    fn transport_params_chrome_131() {
        // Values transcribed from a live capture of Chrome-for-Testing
        // 131.0.6778.33 (netlog QUIC_SESSION_TRANSPORT_PARAMETERS_SENT).
        let params = TransportParams::chrome_131();
        assert_eq!(params.initial_max_data, 15_728_640);
        assert_eq!(params.initial_max_stream_data_bidi_local, 6_291_456);
        assert_eq!(params.initial_max_stream_data_bidi_remote, 6_291_456);
        assert_eq!(params.initial_max_stream_data_uni, 6_291_456);
        assert_eq!(params.initial_max_streams_bidi, 100);
        assert_eq!(params.initial_max_streams_uni, 103);
        assert_eq!(params.max_idle_timeout, Duration::from_secs(30));
        assert_eq!(params.max_udp_payload_size, 1472);
        assert_eq!(params.max_datagram_frame_size, 65_536);
        assert!(params.disable_migration);
        assert!(!params.enable_0rtt);
    }

    #[test]
    fn quic_config_alpn_is_h3_only() {
        // Chrome 131's QUIC hello offers ALPN "h3" only (captured wire bytes).
        let cfg = QuicConfig::default();
        assert_eq!(cfg.alpn_protocols, vec![b"h3".to_vec()]);
    }

    // --- KYVELIX-W198A: active_connection_id_limit vs quinn's CID queue ----

    #[test]
    fn transport_params_keep_the_captured_cid_limit() {
        // `chrome_131()` is the *captured* persona: byte-exact Chrome 131
        // values, including active_connection_id_limit = 8.
        let params = TransportParams::chrome_131();
        assert_eq!(params.active_connection_id_limit, 8);
    }

    #[test]
    fn quinn_safe_cid_limit_clamps_to_the_queue_capacity() {
        let params = TransportParams::chrome_131();
        assert_eq!(
            params.quinn_safe_active_connection_id_limit(),
            QUINN_REMOTE_CID_LIMIT
        );
        // A persona value below the capacity is left alone.
        let mut low = params.clone();
        low.active_connection_id_limit = 3;
        assert_eq!(low.quinn_safe_active_connection_id_limit(), 3);
        // 0 and 1 are legal (RFC 9000 §18.2 allows >= 1); the clamp is a min.
        let mut zero = params.clone();
        zero.active_connection_id_limit = 0;
        assert_eq!(zero.quinn_safe_active_connection_id_limit(), 0);
    }

    #[test]
    fn quic_config_advertises_the_clamped_cid_limit_by_default() {
        // The default config must never advertise more than quinn's client
        // CidQueue can hold: a server honouring the limit literally issues
        // that many outstanding NEW_CONNECTION_IDs and quinn aborts the
        // connection with CONNECTION_ID_LIMIT_ERROR (W198A).
        let cfg = QuicConfig::default();
        assert!(cfg.active_connection_id_limit.is_none());
        assert_eq!(
            cfg.advertised_active_connection_id_limit(),
            QUINN_REMOTE_CID_LIMIT
        );
        assert!(
            cfg.advertised_active_connection_id_limit() <= QUINN_REMOTE_CID_LIMIT,
            "default advertisement must fit quinn's remote-CID queue"
        );
    }

    #[test]
    fn quic_config_cid_limit_override_is_honoured() {
        // The knob exists so a future (or vendored/patched) quinn-proto with
        // a larger CidQueue can restore the captured 8.
        let cfg = QuicConfig::default().with_active_connection_id_limit(8);
        assert_eq!(cfg.advertised_active_connection_id_limit(), 8);
        let cfg = QuicConfig::default().with_active_connection_id_limit(2);
        assert_eq!(cfg.advertised_active_connection_id_limit(), 2);
    }

    #[tokio::test]
    async fn quic_transport_impl_builds_with_chrome131_shape() {
        // Builds a real UDP endpoint with the Chrome-131 endpoint config
        // (max_udp_payload_size 1472, zero-length SCID generator). Needs a
        // tokio runtime for quinn's socket wrapper.
        let transport = QuicTransportImpl::new(QuicConfig::default()).expect("builds");
        let _ = transport.endpoint();
    }
}
