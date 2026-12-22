//! KYVELIX-W497A: loopback QUIC session resumption + 0-RTT tests.
//!
//! A real quinn/rustls server on 127.0.0.1 issues TLS 1.3 session tickets
//! (stateful, clearable store) and accepts 0-RTT. The client is the
//! production BoringSSL-molded QUIC path (`QuicTransportImpl` +
//! `h3::bsl_session`), so these tests exercise the exact wire path the H3
//! pool uses:
//!
//! * cold connection harvests a ticket into the per-identity store;
//! * second connection resumes (1-RTT) and, when the ticket is 0-RTT capable,
//!   sends the request in 0-RTT (server observes it before handshake done);
//! * a different identity never resumes the first identity's ticket;
//! * `KYVELIX_NET_H3_RESUME=0` disables resumption;
//! * clearing the server's session store makes the server reject 0-RTT: the
//!   client resets early data, completes the handshake, marks a 60 s cooldown,
//!   and the next connection does not offer 0-RTT.

#![cfg(feature = "quinn-glue")]

use std::collections::HashMap;
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use net::h3::quic::{QuicConfig, QuicTransportImpl};
use net::h3::resume;
use quinn::{Endpoint, ServerConfig};
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::server::StoresServerSessions;

const CERT_PEM: &str = include_str!("../examples/ja3_prototype_cert.pem");
const KEY_PEM: &str = include_str!("../examples/ja3_prototype_key.pem");
const PAYLOAD: &[u8] = b"KYVELIX-W497A-RESUME";

/// Clearable stateful ticket store so a test can make the server forget the
/// session (forcing a 0-RTT rejection on the next connection).
#[derive(Debug, Default)]
struct ClearableStore {
    inner: Mutex<HashMap<Vec<u8>, Vec<u8>>>,
}

impl ClearableStore {
    fn clear(&self) {
        self.inner.lock().unwrap().clear();
    }
}

impl StoresServerSessions for ClearableStore {
    fn put(&self, key: Vec<u8>, value: Vec<u8>) -> bool {
        self.inner.lock().unwrap().insert(key, value);
        true
    }
    fn get(&self, key: &[u8]) -> Option<Vec<u8>> {
        self.inner.lock().unwrap().get(key).cloned()
    }
    fn take(&self, key: &[u8]) -> Option<Vec<u8>> {
        self.inner.lock().unwrap().remove(key)
    }
    fn can_cache(&self) -> bool {
        true
    }
}

fn server_config(store: Arc<ClearableStore>) -> ServerConfig {
    let certs: Vec<CertificateDer<'static>> = rustls_pemfile::certs(&mut CERT_PEM.as_bytes())
        .expect("parse certificates")
        .into_iter()
        .map(CertificateDer::from)
        .collect();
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
    cfg.max_early_data_size = u32::MAX;
    cfg.session_storage = store;
    let crypto = quinn::crypto::rustls::QuicServerConfig::try_from(Arc::new(cfg))
        .expect("QUIC-compatible rustls server config");
    ServerConfig::with_crypto(Arc::new(crypto))
}

/// Server thread: accepts connections, records whether each request stream
/// arrived before the handshake completed (0-RTT), echoes the payload.
fn spawn_server(
    store: Arc<ClearableStore>,
    early_flags: Arc<Mutex<Vec<bool>>>,
) -> (SocketAddr, thread::JoinHandle<()>) {
    let (addr_tx, addr_rx) = mpsc::channel();
    let handle = thread::Builder::new()
        .name("w497a-quic-server".into())
        .spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("server runtime");
            rt.block_on(async move {
                let endpoint = Endpoint::server(server_config(store), "127.0.0.1:0".parse().unwrap())
                    .expect("server endpoint");
                addr_tx
                    .send(endpoint.local_addr().expect("local_addr"))
                    .expect("addr channel");
                loop {
                    let Some(incoming) = endpoint.accept().await else {
                        break;
                    };
                    let early_flags = early_flags.clone();
                    tokio::spawn(async move {
                        let Ok(connecting) = incoming.accept() else {
                            return;
                        };
                        let Ok((conn, accepted)) = connecting.into_0rtt() else {
                            return;
                        };
                        let handshake_done = Arc::new(AtomicBool::new(false));
                        let hd = handshake_done.clone();
                        tokio::spawn(async move {
                            let _ = accepted.await;
                            hd.store(true, Ordering::SeqCst);
                        });
                        if let Ok((mut send, mut recv)) = conn.accept_bi().await {
                            let early = !handshake_done.load(Ordering::SeqCst);
                            let data = recv.read_to_end(1024).await.unwrap_or_default();
                            early_flags.lock().unwrap().push(early);
                            let _ = send.write_all(&data).await;
                            let _ = send.finish();
                        }
                        tokio::time::sleep(Duration::from_millis(1000)).await;
                        conn.close(0u32.into(), b"done");
                    });
                }
            });
        })
        .expect("server thread");
    let addr = addr_rx.recv().expect("server addr");
    (addr, handle)
}

struct ClientResult {
    echo: Vec<u8>,
    is_0rtt: bool,
    accepted: Option<bool>,
    error: Option<String>,
}

/// One client connection through the production QUIC transport.
fn client_roundtrip(addr: SocketAddr, identity: &str, allow_0rtt: bool) -> ClientResult {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("client runtime");
    rt.block_on(async move {
        let mut qc = QuicConfig::default();
        qc.tls_config.identity = identity.to_string();
        let transport = match QuicTransportImpl::new(qc) {
            Ok(t) => t,
            Err(e) => {
                return ClientResult {
                    echo: Vec::new(),
                    is_0rtt: false,
                    accepted: None,
                    error: Some(format!("transport: {e}")),
                }
            }
        };
        let connecting = match transport.connect_with_0rtt(addr, "localhost", addr.port(), allow_0rtt)
        {
            Ok(c) => c,
            Err(e) => {
                return ClientResult {
                    echo: Vec::new(),
                    is_0rtt: false,
                    accepted: None,
                    error: Some(format!("connect: {e}")),
                }
            }
        };
        let (conn, is_0rtt, accepted_fut) = if allow_0rtt {
            match connecting.into_0rtt() {
                Ok((c, accepted)) => (c, true, Some(accepted)),
                Err(connecting) => match connecting.await {
                    Ok(c) => (c, false, None),
                    Err(e) => {
                        return ClientResult {
                            echo: Vec::new(),
                            is_0rtt: false,
                            accepted: None,
                            error: Some(format!("handshake: {e}")),
                        }
                    }
                },
            }
        } else {
            match connecting.await {
                Ok(c) => (c, false, None),
                Err(e) => {
                    return ClientResult {
                        echo: Vec::new(),
                        is_0rtt: false,
                        accepted: None,
                        error: Some(format!("handshake: {e}")),
                    }
                }
            }
        };
        let mut error = None;
        let mut echo = Vec::new();
        match conn.open_bi().await {
            Ok((mut send, mut recv)) => {
                if let Err(e) = send.write_all(PAYLOAD).await {
                    error = Some(format!("write: {e}"));
                } else {
                    let _ = send.finish();
                    match recv.read_to_end(1024).await {
                        Ok(data) => echo = data,
                        Err(e) => error = Some(format!("read: {e}")),
                    }
                }
            }
            Err(e) => error = Some(format!("open_bi: {e}")),
        }
        let accepted = match accepted_fut {
            Some(f) => Some(f.await),
            None => None,
        };
        // Let the server's NewSessionTicket arrive and be processed.
        tokio::time::sleep(Duration::from_millis(250)).await;
        conn.close(0u32.into(), b"done");
        ClientResult {
            echo,
            is_0rtt,
            accepted,
            error,
        }
    })
}

/// UDP delay relay: forwards client <-> server with `delay` per direction.
fn spawn_udp_relay(server: SocketAddr, delay: Duration) -> SocketAddr {
    let client_sock = UdpSocket::bind("127.0.0.1:0").expect("relay client sock");
    let server_sock = UdpSocket::bind("0.0.0.0:0").expect("relay server sock");
    let relay_addr = client_sock.local_addr().expect("relay addr");
    let client_sock = Arc::new(client_sock);
    let server_sock = Arc::new(server_sock);
    let client_addr: Arc<Mutex<Option<SocketAddr>>> = Arc::new(Mutex::new(None));

    // client -> server
    {
        let cs = client_sock.clone();
        let ss = server_sock.clone();
        let ca = client_addr.clone();
        thread::spawn(move || {
            let mut buf = [0u8; 65535];
            while let Ok((n, from)) = cs.recv_from(&mut buf) {
                *ca.lock().unwrap() = Some(from);
                let data = buf[..n].to_vec();
                let ss = ss.clone();
                thread::spawn(move || {
                    thread::sleep(delay);
                    let _ = ss.send_to(&data, server);
                });
            }
        });
    }
    // server -> client
    {
        let cs = client_sock.clone();
        let ss = server_sock.clone();
        let ca = client_addr.clone();
        thread::spawn(move || {
            let mut buf = [0u8; 65535];
            while let Ok((n, _)) = ss.recv_from(&mut buf) {
                let Some(to) = *ca.lock().unwrap() else { continue };
                let data = buf[..n].to_vec();
                let cs = cs.clone();
                thread::spawn(move || {
                    thread::sleep(delay);
                    let _ = cs.send_to(&data, to);
                });
            }
        });
    }
    relay_addr
}

fn wait_for_ticket(min_entries: usize) {
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if resume::store().stats().0 >= min_entries {
            return;
        }
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn w497a_0rtt_saves_one_rtt_loopback() {
    resume::store().clear();
    let store = Arc::new(ClearableStore::default());
    let early_flags = Arc::new(Mutex::new(Vec::new()));
    let (server_addr, _server) = spawn_server(store, early_flags);
    // 60 ms per direction = 120 ms RTT.
    let relay = spawn_udp_relay(server_addr, Duration::from_millis(60));

    let mut cold = Vec::new();
    let mut zero = Vec::new();
    for i in 0..3 {
        let id = format!("w497a-rtt-{}-{i}", std::process::id());
        let t = Instant::now();
        let r = client_roundtrip(relay, &id, false);
        cold.push(t.elapsed().as_secs_f64() * 1e3);
        assert!(r.error.is_none(), "cold error: {:?}", r.error);
        assert_eq!(r.echo, PAYLOAD);
        wait_for_ticket(i + 1);

        let t = Instant::now();
        let r = client_roundtrip(relay, &id, true);
        zero.push(t.elapsed().as_secs_f64() * 1e3);
        assert!(r.error.is_none(), "0-RTT error: {:?}", r.error);
        assert_eq!(r.echo, PAYLOAD);
        assert!(r.is_0rtt);
        assert_eq!(r.accepted, Some(true));
    }
    cold.sort_by(|a, b| a.partial_cmp(b).unwrap());
    zero.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let cold_med = cold[1];
    let zero_med = zero[1];
    eprintln!(
        "w497a loopback 120ms RTT: cold median={cold_med:.1}ms 0-RTT median={zero_med:.1}ms (saved {:.1}ms)",
        cold_med - zero_med
    );
    assert!(
        zero_med + 70.0 < cold_med,
        "0-RTT should save ~1 RTT: cold={cold_med:.1}ms 0-RTT={zero_med:.1}ms"
    );
}

#[test]
fn w497a_resumption_and_0rtt_loopback() {
    resume::store().clear();
    let store = Arc::new(ClearableStore::default());
    let early_flags = Arc::new(Mutex::new(Vec::new()));
    let (addr, _server) = spawn_server(store.clone(), early_flags.clone());
    let id = format!("w497a-loop-{}", std::process::id());

    // 1. Cold connection: full handshake, harvests a ticket.
    let r1 = client_roundtrip(addr, &id, false);
    assert!(r1.error.is_none(), "cold error: {:?}", r1.error);
    assert_eq!(r1.echo, PAYLOAD);
    assert!(!r1.is_0rtt);
    let (stored, _) = resume::store().stats();
    assert!(stored >= 1, "cold connection must harvest a QUIC ticket");

    // 2. Resumed connection with 0-RTT allowed: request rides early data.
    let before = resume::counters();
    let r2 = client_roundtrip(addr, &id, true);
    assert!(r2.error.is_none(), "resumed error: {:?}", r2.error);
    assert_eq!(r2.echo, PAYLOAD);
    assert!(r2.is_0rtt, "second connection should offer 0-RTT");
    assert_eq!(r2.accepted, Some(true), "server should accept 0-RTT");
    let after = resume::counters();
    assert_eq!(after.0, before.0 + 1, "one 0-RTT offer");
    assert_eq!(after.1, before.1 + 1, "one 0-RTT acceptance");
    assert_eq!(after.3, before.3 + 1, "one resumed handshake");
    assert_eq!(
        early_flags.lock().unwrap().last().copied(),
        Some(true),
        "server must observe the request before handshake completion"
    );

    // 3. Different identity: no resumption, no 0-RTT, full handshake.
    let other = format!("{id}-other");
    let before = resume::counters();
    let r3 = client_roundtrip(addr, &other, true);
    assert!(r3.error.is_none(), "other identity error: {:?}", r3.error);
    assert_eq!(r3.echo, PAYLOAD);
    assert!(!r3.is_0rtt, "different identity must not offer 0-RTT");
    let after = resume::counters();
    assert_eq!(after.3, before.3, "different identity must not resume");
    assert_eq!(after.0, before.0, "different identity must not offer 0-RTT");

    // 4. Kill switch: same identity, resumption disabled -> full handshake.
    std::env::set_var("KYVELIX_NET_H3_RESUME", "0");
    net::reset_env_config_for_tests();
    let before = resume::counters();
    let r4 = client_roundtrip(addr, &id, true);
    std::env::remove_var("KYVELIX_NET_H3_RESUME");
    net::reset_env_config_for_tests();
    assert!(r4.error.is_none(), "kill-switch error: {:?}", r4.error);
    assert_eq!(r4.echo, PAYLOAD);
    assert!(!r4.is_0rtt, "kill switch must disable 0-RTT");
    let after = resume::counters();
    assert_eq!(after.3, before.3, "kill switch must disable resumption");
    assert_eq!(after.0, before.0, "kill switch must disable 0-RTT offers");
}

#[test]
fn w497a_0rtt_rejection_falls_back_and_cools_down() {
    resume::store().clear();
    let store = Arc::new(ClearableStore::default());
    let early_flags = Arc::new(Mutex::new(Vec::new()));
    let (addr, _server) = spawn_server(store.clone(), early_flags.clone());
    let id = format!("w497a-reject-{}", std::process::id());

    // Harvest a 0-RTT-capable ticket.
    let r1 = client_roundtrip(addr, &id, false);
    assert!(r1.error.is_none(), "cold error: {:?}", r1.error);
    assert_eq!(r1.echo, PAYLOAD);

    // Server forgets the session -> it rejects the client's 0-RTT offer.
    store.clear();
    let before = resume::counters();
    let r2 = client_roundtrip(addr, &id, true);
    assert!(r2.is_0rtt, "client should still offer 0-RTT");
    assert_eq!(r2.accepted, Some(false), "server must reject 0-RTT");
    assert!(
        r2.error.as_deref().unwrap_or("").contains("0-RTT rejected"),
        "0-RTT stream must fail with ZeroRttRejected, got {:?}",
        r2.error
    );
    let after = resume::counters();
    assert_eq!(after.0, before.0 + 1, "one 0-RTT offer");
    assert_eq!(after.2, before.2 + 1, "one 0-RTT rejection");
    let key = resume::key_for("localhost", addr.port(), &id, "chrome131-win11");
    assert!(
        resume::store().early_rejected(&key),
        "rejection must set the 60 s cooldown"
    );

    // Next connection: cooldown suppresses 0-RTT; handshake + request succeed.
    let before = resume::counters();
    let r3 = client_roundtrip(addr, &id, true);
    assert!(r3.error.is_none(), "post-reject error: {:?}", r3.error);
    assert_eq!(r3.echo, PAYLOAD);
    assert!(!r3.is_0rtt, "cooldown must suppress the 0-RTT offer");
    let after = resume::counters();
    assert_eq!(after.0, before.0, "no 0-RTT offer during cooldown");
}
