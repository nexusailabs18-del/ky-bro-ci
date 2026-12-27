//! KYVELIX-W100A — loopback QUIC handshake regression test (W98A R1).
//!
//! The bug: under `quinn-glue`, `QuicClientSession::read_handshake` held the
//! per-`SSL` state mutex across `SSL_do_handshake`. BoringSSL's QUIC hooks
//! (`set_read_secret` / `set_write_secret` / `add_handshake_data`) fire from
//! *inside* `SSL_do_handshake` and re-enter that same non-reentrant mutex to
//! record secrets / flights → self-deadlock that wedged quinn's executor, so
//! every live H3 connection hung forever.
//!
//! This test drives a **full handshake** through `BslClientConfig` against a
//! local loopback quinn server (rustls server side) and round-trips a stream,
//! so the deadlock fails the test instead of hanging CI:
//!
//! * the client attempt runs on its own OS thread with its own current-thread
//!   tokio runtime — a deadlocked session blocks that thread, and the main
//!   test thread's hard `recv_timeout` fires (a `tokio::time::timeout` inside
//!   the same runtime would never fire: a wedged executor cannot run timers);
//! * the server is a real quinn endpoint on 127.0.0.1 speaking rustls, so the
//!   client's BoringSSL session sees a genuine ServerHello flight, derives
//!   handshake + 1-RTT keys, and protects real packets.
//!
//! ```text
//! cargo test -p net --features quinn-glue -- --test-threads=1
//! ```
//!
//! KYVELIX-W198A adds `cid_limit_clamp_is_load_bearing_on_a_quinn_server`:
//! the same loopback pair run twice, once with the production default
//! `active_connection_id_limit` (the captured 8 clamped to quinn's 5-slot
//! remote-CID queue) and once with the raw captured 8, proving the clamp is
//! what keeps a CID-issuing server from killing the connection with
//! `CONNECTION_ID_LIMIT_ERROR`.

#![cfg(feature = "quinn-glue")]

use std::net::SocketAddr;
use std::sync::mpsc;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use boringssl::quic_session::{BslClientConfig, HandshakeData};
use net::h3::quic::QUINN_REMOTE_CID_LIMIT;
use net::h3::quic_hello::ChromeQuicTransportParams;
use net::tls::{tls_persona_for, TlsConfig};
use quinn::{ClientConfig, Endpoint, ServerConfig};
use rustls::pki_types::{CertificateDer, PrivateKeyDer};

/// Self-signed certificate for `localhost` / `127.0.0.1` (test server only),
/// reused from the §16.2 prototype (the client does not verify: the BoringSSL
/// QUIC persona CTX runs with BoringSSL's default `SSL_VERIFY_NONE`).
const CERT_PEM: &str = include_str!("../examples/ja3_prototype_cert.pem");
/// Matching RSA private key.
const KEY_PEM: &str = include_str!("../examples/ja3_prototype_key.pem");

/// Payload echoed over the QUIC stream to prove the handshake completed and
/// 1-RTT keys work end to end.
const PAYLOAD: &[u8] = b"KYVELIX-W100A-QUIC-LOOPBACK";

/// Hard deadline for the whole handshake + round-trip. Generous for a loaded
/// 12-core box, but finite: a deadlock must fail the test, not hang it.
const DEADLINE: Duration = Duration::from_secs(30);

/// Zero-length connection IDs — Chrome 131 parity (captured: `scid_len=0` on
/// fresh QUIC connections). The BoringSSL persona's serialized transport
/// parameters carry `initial_source_connection_id` = empty, so the client's
/// actual SCID MUST be empty too or the server rejects the connection with
/// "CID authentication failure" (same reason `QuicTransportImpl` installs this
/// generator).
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

/// A rustls server config offering ALPN `h3` (what the BoringSSL client
/// persona negotiates), built exactly like the TCP fixture servers.
fn server_config() -> ServerConfig {
    let certs: Vec<CertificateDer<'static>> = rustls_pemfile::certs(&mut CERT_PEM.as_bytes())
        .expect("parse certificates")
        .into_iter()
        .map(CertificateDer::from)
        .collect();
    assert!(!certs.is_empty(), "test certificate missing");
    let key_der = rustls_pemfile::pkcs8_private_keys(&mut KEY_PEM.as_bytes())
        .expect("parse private key")
        .into_iter()
        .next()
        .expect("private key present");
    let key: PrivateKeyDer<'static> = PrivateKeyDer::Pkcs8(key_der.into());

    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut cfg = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("protocol versions")
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .expect("server config");
    cfg.alpn_protocols = vec![b"h3".to_vec()];
    // QUIC forbids `max_early_data_size` values other than 0 / u32::MAX; the
    // rustls default (0) is valid, and the client never sends early data.
    let crypto = quinn::crypto::rustls::QuicServerConfig::try_from(Arc::new(cfg))
        .expect("QUIC-compatible rustls server config");
    ServerConfig::with_crypto(Arc::new(crypto))
}

/// Server thread: current-thread runtime, one quinn endpoint on 127.0.0.1,
/// echoes exactly one bidi stream, then shuts down.
fn spawn_server(addr_tx: mpsc::Sender<SocketAddr>) -> thread::JoinHandle<()> {
    thread::Builder::new()
        .name("w100a-quic-server".into())
        .spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("server runtime");
            rt.block_on(async move {
                let endpoint =
                    Endpoint::server(server_config(), "127.0.0.1:0".parse().unwrap())
                        .expect("server endpoint");
                addr_tx
                    .send(endpoint.local_addr().expect("server local_addr"))
                    .expect("addr channel open");
                let incoming = endpoint.accept().await.expect("one incoming connection");
                let conn = match incoming.await {
                    Ok(c) => c,
                    // W198A part (b): the client tears the connection down over
                    // the CID overflow before the server's handshake future
                    // resolves. Expected — not a test failure.
                    Err(e) => {
                        eprintln!("w198a: server-side handshake ended early: {e}");
                        return;
                    }
                };
                let (mut send, mut recv) = match conn.accept_bi().await {
                    Ok(s) => s,
                    // Same story one step later: the connection is already gone.
                    Err(e) => {
                        eprintln!("w198a: server bidi stream ended early: {e}");
                        return;
                    }
                };
                let got = recv
                    .read_to_end(PAYLOAD.len() * 4)
                    .await
                    .expect("server reads the payload");
                assert_eq!(got, PAYLOAD, "echo payload must arrive intact");
                send.write_all(&got).await.expect("server writes the echo");
                send.finish().ok();
                // Let the client drain the echo before tearing the socket down.
                tokio::time::sleep(Duration::from_millis(300)).await;
                conn.close(0u32.into(), b"w100a done");
            });
        })
        .expect("server thread")
}

/// Client thread: current-thread runtime, connects through
/// [`BslClientConfig`] (the BoringSSL-molded QUIC session under test),
/// round-trips one stream, reports the echo + negotiated ALPN back.
///
/// `advertised_cid_limit` is the `active_connection_id_limit` put on the wire
/// — the knob under test in W198A.
fn spawn_client(
    addr: SocketAddr,
    advertised_cid_limit: u64,
    result_tx: mpsc::Sender<Result<(Vec<u8>, Option<Vec<u8>>), String>>,
) -> thread::JoinHandle<()> {
    thread::Builder::new()
        .name("w100a-quic-client".into())
        .spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("client runtime");
            rt.block_on(async move {
                // Zero-length SCID: the persona's `initial_source_connection_id`
                // transport parameter is empty, so the SCID must match it.
                let mut endpoint_config = quinn::EndpointConfig::default();
                endpoint_config.cid_generator(|| Box::new(ZeroCidGenerator));
                let socket = std::net::UdpSocket::bind("0.0.0.0:0").expect("client socket");
                let runtime = quinn::default_runtime().expect("tokio runtime");
                let endpoint = Endpoint::new(endpoint_config, None, socket, runtime)
                    .expect("client endpoint");
                // The exact crypto config the live H3 path builds under
                // `quinn-glue`: BoringSSL persona + Chrome 131 wire params.
                let persona = tls_persona_for(TlsConfig::default().persona_profile);
                // KYVELIX-W198A: the production default. quinn's client
                // hard-caps *outstanding* (non-retired) remote CIDs at 5
                // (`quinn_proto::cid_queue::CidQueue::LEN`), and quinn's server
                // issues `min(limit, 8) - 1` NEW_CONNECTION_ID frames up front
                // with `retire_prior_to = 0` — so the captured value 8 makes
                // quinn's own server overflow the client's queue and kill the
                // connection with CONNECTION_ID_LIMIT_ERROR before any stream
                // can open (the same failure nghttp2.org hits live). Real
                // servers rotate CIDs with an advancing `retire_prior_to`,
                // which keeps the queue within bounds; this only matters for a
                // quinn-server loopback peer. The persona, ALPN and hello
                // molding — everything the deadlock lived in — stay
                // production-exact.
                let mut wire_params = ChromeQuicTransportParams::chrome_131();
                wire_params.active_connection_id_limit = advertised_cid_limit;
                let wire = wire_params.serialize(&[]);
                let crypto: Arc<dyn quinn::crypto::ClientConfig> =
                    Arc::new(BslClientConfig::new(persona, wire));
                let connecting = match endpoint.connect_with(
                    ClientConfig::new(crypto),
                    addr,
                    "localhost",
                ) {
                    Ok(c) => c,
                    Err(e) => {
                        let _ = result_tx.send(Err(format!("connect_with: {e}")));
                        return;
                    }
                };
                let conn = match connecting.await {
                    Ok(c) => c,
                    Err(e) => {
                        let _ = result_tx.send(Err(format!("QUIC handshake: {e}")));
                        return;
                    }
                };
                let alpn = conn
                    .handshake_data()
                    .as_ref()
                    .and_then(|d| d.downcast_ref::<HandshakeData>())
                    .and_then(|h| h.protocol.clone());
                // KYVELIX-W198A: a local transport error (e.g. the remote-CID
                // overflow) surfaces on the streams as a generic "connection
                // lost"; the real error code only lives on the connection.
                // Report it so the failure is diagnosable.
                let why = |stage: String| -> String {
                    match conn.close_reason() {
                        Some(r) => format!("{stage} ({r})"),
                        None => stage,
                    }
                };
                let (mut send, mut recv) = match conn.open_bi().await {
                    Ok(s) => s,
                    Err(e) => {
                        let _ = result_tx.send(Err(why(format!("open_bi: {e}"))));
                        return;
                    }
                };
                if let Err(e) = send.write_all(PAYLOAD).await {
                    let _ = result_tx.send(Err(why(format!("write: {e}"))));
                    return;
                }
                if let Err(e) = send.finish() {
                    let _ = result_tx.send(Err(why(format!("finish: {e}"))));
                    return;
                }
                let got = match recv.read_to_end(PAYLOAD.len() * 4).await {
                    Ok(g) => g,
                    Err(e) => {
                        let _ = result_tx.send(Err(why(format!("read echo: {e}"))));
                        return;
                    }
                };
                // KYVELIX-W198A: a server that overflows the client's
                // remote-CID queue kills the connection with a transport
                // error that can surface *after* the handshake (live, it did:
                // nghttp2.org failed at the first stream operation, not at the
                // handshake). Give an overflow a window to surface before the
                // clean close so the failure can never race past the echo.
                // Only a *transport* error counts: the server's own clean
                // application close (300 ms after the echo) is expected.
                tokio::time::sleep(Duration::from_millis(250)).await;
                if let Some(quinn::ConnectionError::TransportError(e)) = conn.close_reason() {
                    let _ = result_tx.send(Err(format!("connection closed: {e}")));
                    return;
                }
                conn.close(0u32.into(), b"w100a done");
                let _ = result_tx.send(Ok((got, alpn)));
            });
        })
        .expect("client thread")
}

/// Full handshake + stream round-trip through `BslClientConfig` on loopback.
///
/// Fails (rather than hangs) if the BoringSSL QUIC session deadlocks: the
/// client attempt is bounded by [`DEADLINE`] on the main test thread.
#[test]
fn bsl_client_config_loopback_handshake_and_stream_roundtrip() {
    let started = Instant::now();

    let (addr_tx, addr_rx) = mpsc::channel();
    let server = spawn_server(addr_tx);
    let addr = addr_rx
        .recv_timeout(DEADLINE)
        .expect("server endpoint binds within the deadline");

    let (result_tx, result_rx) = mpsc::channel();
    // Production default: the captured 8 clamped to quinn's remote-CID
    // capacity (5) — exactly what `QuicConfig::default()` advertises.
    let client = spawn_client(addr, QUINN_REMOTE_CID_LIMIT, result_tx);

    let outcome = result_rx.recv_timeout(DEADLINE);
    // Always tear the server down, pass or fail.
    let _ = server.join();

    match outcome {
        Ok(Ok((echo, alpn))) => {
            assert_eq!(
                echo, PAYLOAD,
                "stream round-trip through the BoringSSL QUIC session"
            );
            assert_eq!(
                alpn.as_deref(),
                Some(b"h3".as_slice()),
                "negotiated ALPN must be h3"
            );
            let _ = client.join();
            eprintln!(
                "w100a: loopback QUIC handshake + echo OK in {:?}",
                started.elapsed()
            );
        }
        Ok(Err(e)) => {
            let _ = client.join();
            panic!("loopback QUIC attempt failed: {e}");
        }
        Err(_) => {
            // The client thread is wedged inside a BoringSSL call (the W98A R1
            // self-deadlock); do not join it — the process exits with the
            // harness. Report the exact suspected cause.
            panic!(
                "loopback QUIC handshake did not complete within {DEADLINE:?} — \
                 BslClientConfig's session deadlocked (W98A R1: a lock is held \
                 across SSL_do_handshake while the QUIC hooks re-enter it)"
            );
        }
    }
}

/// KYVELIX-W198A — the `active_connection_id_limit` clamp is load-bearing.
///
/// quinn-proto's client `CidQueue` holds at most [`QUINN_REMOTE_CID_LIMIT`]
/// outstanding remote CIDs (`CidQueue::LEN`, a `pub(crate) const` with no
/// configuration knob). quinn's *server* honours the advertised limit
/// literally: it issues `min(limit, 8) - 1` NEW_CONNECTION_ID frames up front
/// with `retire_prior_to = 0`, so:
///
/// * advertising the clamped 5 → 4 new CIDs (seq 1..4) + the initial CID
///   (seq 0) = 5 outstanding → fits the queue exactly, connection survives;
/// * advertising the captured 8 → 7 new CIDs (seq 1..7) → seq 5 trips
///   `InsertError::ExceedsLimit` → `CONNECTION_ID_LIMIT_ERROR`, connection
///   torn down. This is the exact failure nghttp2.org produced live before
///   the clamp.
///
/// Both halves run against the same loopback quinn server, so the only
/// variable is the advertised limit.
#[test]
fn cid_limit_clamp_is_load_bearing_on_a_quinn_server() {
    // (a) The production default survives a quinn server that issues CIDs.
    {
        let (addr_tx, addr_rx) = mpsc::channel();
        let server = spawn_server(addr_tx);
        let addr = addr_rx
            .recv_timeout(DEADLINE)
            .expect("server endpoint binds within the deadline");

        let (result_tx, result_rx) = mpsc::channel();
        let client = spawn_client(addr, QUINN_REMOTE_CID_LIMIT, result_tx);
        let outcome = result_rx.recv_timeout(DEADLINE);
        let _ = server.join();
        match outcome {
            Ok(Ok((echo, alpn))) => {
                assert_eq!(echo, PAYLOAD, "clamped limit: stream round-trip");
                assert_eq!(alpn.as_deref(), Some(b"h3".as_slice()), "clamped limit: ALPN");
                let _ = client.join();
                eprintln!(
                    "w198a: advertised active_connection_id_limit = {QUINN_REMOTE_CID_LIMIT} \
                     survives quinn's up-front CID issuance"
                );
            }
            Ok(Err(e)) => {
                let _ = client.join();
                panic!("clamped limit must survive a quinn server: {e}");
            }
            Err(_) => panic!("clamped limit: handshake did not complete within {DEADLINE:?}"),
        }
    }

    // (b) KYVELIX-WKA29: the parameter is no longer ADVERTISED at all.
    //
    // Chrome 131 omits `active_connection_id_limit` (it equals the RFC 9000
    // §18.2 default), so the captured-8 failure mode this test used to pin
    // cannot occur on the wire any more: a client configured with 8 serializes
    // the same Chrome parameter set as the clamped one and the handshake
    // completes. The wire assertion is made on the serialized block (no 0x0e),
    // and the loopback server is the proof it still interoperates.
    {
        let mut params = net::h3::quic_hello::ChromeQuicTransportParams::chrome_131();
        params.active_connection_id_limit = 8;
        params.grease_seed = Some(1);
        let wire = params.serialize(&[]);
        let ids: Vec<u64> = net::h3::quic_hello::decode_transport_params(&wire)
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        assert!(
            !ids.contains(&0x0e),
            "active_connection_id_limit must not be transmitted (Chrome omits it); got {ids:?}"
        );

        let (addr_tx, addr_rx) = mpsc::channel();
        let server = spawn_server(addr_tx);
        let addr = addr_rx
            .recv_timeout(DEADLINE)
            .expect("server endpoint binds within the deadline");

        let (result_tx, result_rx) = mpsc::channel();
        let client = spawn_client(addr, 8, result_tx);
        let outcome = result_rx.recv_timeout(DEADLINE);
        let _ = server.join();
        match outcome {
            Ok(Ok((echo, alpn))) => {
                assert_eq!(echo, PAYLOAD, "limit-8 config still round-trips");
                assert_eq!(alpn.as_deref(), Some(b"h3".as_slice()), "ALPN h3");
                let _ = client.join();
                eprintln!(
                    "wka29: a limit-8 config no longer advertises 0x0e, so it no longer \
                     overflows quinn's CID queue"
                );
            }
            Ok(Err(e)) => {
                let _ = client.join();
                panic!("limit-8 config must survive now that 0x0e is not sent: {e}");
            }
            Err(_) => panic!("limit-8: handshake did not complete within {DEADLINE:?}"),
        }
    }
}