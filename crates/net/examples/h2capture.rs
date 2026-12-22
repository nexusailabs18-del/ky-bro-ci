//! KYVELIX-W110A: live HTTP/2 fingerprint capture server.
//!
//! Terminates TLS with ALPN `h2` (self-signed cert) and decodes the CLIENT's
//! first frames — connection preface, SETTINGS, connection WINDOW_UPDATE, and
//! every HEADERS frame (pseudo-header order, header order, embedded priority,
//! and the RAW HPACK header-block bytes) — using the engine's own frame/HPACK
//! codecs. It answers with a minimal HTTP/2 response so the client completes.
//!
//! The SAME server captures both the KYVELIX engine and Chrome-for-Testing, so
//! the two fingerprints are recorded with an identical methodology and can be
//! diffed field-by-field (readme.md §6.2, M5 H2 fingerprint gate).
//!
//! Usage:
//!   cargo run --example h2capture -- --port 9501 --out /tmp/cap.json --expect 1
//!
//! The server accepts `--expect` TLS connections, captures each, writes a JSON
//! array, and exits. Point the engine client (danger_accept_invalid_certs) and
//! Chrome (`--ignore-certificate-errors`) at `https://127.0.0.1:<port>/`.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use net::h2::frames::{
    Frame, FrameHeader, FramePayload, FrameType, Setting, SettingId, flags,
};
use net::h2::hpack::{Decoder, Encoder};
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::{ServerConfig, ServerConnection, StreamOwned};

const CERT_PEM: &str = include_str!("ja3_prototype_cert.pem");
const KEY_PEM: &str = include_str!("ja3_prototype_key.pem");

const RESPONSE_BODY: &[u8] = b"KYVELIX-H2-CAPTURE-OK";

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[derive(serde::Serialize)]
struct Meta {
    engine: String,
    captured_at: String,
    port: u16,
    tool: String,
}

#[derive(serde::Serialize)]
struct SettingRec {
    id: u16,
    value: u32,
}

#[derive(serde::Serialize)]
struct HdrRec {
    name: String,
    value: String,
}

#[derive(serde::Serialize)]
struct PriorityRec {
    stream_dependency: u32,
    weight: u8,
    exclusive: bool,
}

#[derive(serde::Serialize)]
struct FrameRec {
    dir: String,
    #[serde(rename = "type")]
    frame_type: String,
    stream_id: u32,
    flags: u8,
    #[serde(skip_serializing_if = "Option::is_none")]
    settings: Option<Vec<SettingRec>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    increment: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    priority: Option<PriorityRec>,
    #[serde(skip_serializing_if = "Option::is_none")]
    headers: Option<Vec<HdrRec>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    header_block_hex: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    end_stream: Option<bool>,
}

#[derive(serde::Serialize)]
struct ConnRec {
    alpn: Option<String>,
    preface_ok: bool,
    frames: Vec<FrameRec>,
    frame_order: Vec<String>,
}

fn now_iso() -> String {
    // Minimal ISO-8601 UTC stamp without extra deps.
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format!("unix:{secs}")
}

fn server_config() -> ServerConfig {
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
    let mut cfg = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("protocol versions")
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .expect("server config");
    // Offer h2 first (Chrome's order) so the client negotiates h2.
    cfg.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    cfg
}

fn frame_type_name(t: FrameType) -> &'static str {
    match t {
        FrameType::Data => "DATA",
        FrameType::Headers => "HEADERS",
        FrameType::Priority => "PRIORITY",
        FrameType::RstStream => "RST_STREAM",
        FrameType::Settings => "SETTINGS",
        FrameType::PushPromise => "PUSH_PROMISE",
        FrameType::Ping => "PING",
        FrameType::GoAway => "GOAWAY",
        FrameType::WindowUpdate => "WINDOW_UPDATE",
        FrameType::Continuation => "CONTINUATION",
    }
}

/// Capture one client connection's HTTP/2 frames, responding minimally.
fn capture_conn(tls: &mut StreamOwned<ServerConnection, TcpStream>, rec: &mut ConnRec) {
    // Server SETTINGS first (RFC default initial window; standard max frame).
    let server_settings = Frame {
        header: FrameHeader {
            length: 0,
            frame_type: FrameType::Settings,
            flags: 0,
            stream_id: 0,
        },
        payload: FramePayload::Settings {
            settings: vec![
                Setting { id: SettingId::InitialWindowSize, value: 65535 },
                Setting { id: SettingId::MaxFrameSize, value: 16384 },
            ],
            ack: false,
        },
    };
    server_settings.write_to(tls).ok();
    tls.flush().ok();

    // 24-byte connection preface.
    let mut preface = [0u8; 24];
    if tls.read_exact(&mut preface).is_err() {
        return;
    }
    rec.preface_ok = &preface == b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";

    // HPACK dynamic-table state is CONNECTION-scoped (RFC 7541 §2.2): one
    // decoder for the whole connection, not one per HEADERS frame.
    let mut hpack_dec = Decoder::new();
    hpack_dec.set_advertised_header_table_limit(65536);
    let mut resp_encoder = Encoder::new();
    loop {
        let frame = match Frame::decode(tls) {
            Ok(f) => f,
            Err(_) => break, // EOF, GOAWAY, or idle timeout
        };
        let sid = frame.header.stream_id;
        let ftype = frame.header.frame_type;
        let fl = frame.header.flags;
        let mut rec_frame = FrameRec {
            dir: "send".into(),
            frame_type: frame_type_name(ftype).into(),
            stream_id: sid,
            flags: fl,
            settings: None,
            increment: None,
            priority: None,
            headers: None,
            header_block_hex: None,
            end_stream: None,
        };
        match &frame.payload {
            FramePayload::Settings { ack: false, settings } => {
                rec_frame.settings = Some(
                    settings
                        .iter()
                        .map(|s| SettingRec { id: s.id.to_u16(), value: s.value })
                        .collect(),
                );
                rec.frames.push(rec_frame);
                rec.frame_order.push(format!("SETTINGS(send)"));
                // ACK the client's SETTINGS.
                let ack = Frame {
                    header: FrameHeader {
                        length: 0,
                        frame_type: FrameType::Settings,
                        flags: flags::SETTINGS_ACK,
                        stream_id: 0,
                    },
                    payload: FramePayload::Settings { settings: Vec::new(), ack: true },
                };
                ack.write_to(tls).ok();
                tls.flush().ok();
            }
            FramePayload::Settings { ack: true, .. } => {
                rec.frames.push(rec_frame);
                rec.frame_order.push("SETTINGS_ACK(send)".into());
            }
            FramePayload::WindowUpdate { window_size_increment } => {
                rec_frame.increment = Some(*window_size_increment);
                rec.frames.push(rec_frame);
                rec.frame_order.push(format!("WINDOW_UPDATE(send,stream={sid},delta={window_size_increment})"));
            }
            FramePayload::Ping { opaque_data, ack: false } => {
                rec.frames.push(rec_frame);
                rec.frame_order.push("PING(send)".into());
                let ack = Frame {
                    header: FrameHeader {
                        length: 0,
                        frame_type: FrameType::Ping,
                        flags: flags::PING_ACK,
                        stream_id: 0,
                    },
                    payload: FramePayload::Ping { opaque_data: *opaque_data, ack: true },
                };
                ack.write_to(tls).ok();
                tls.flush().ok();
            }
            FramePayload::Headers { header_block, end_stream, priority, .. } => {
                let decoded = hpack_dec.decode(header_block).unwrap_or_default();
                rec_frame.headers = Some(
                    decoded
                        .iter()
                        .map(|(n, v)| HdrRec { name: n.clone(), value: v.clone() })
                        .collect(),
                );
                rec_frame.header_block_hex = Some(hex(header_block));
                rec_frame.priority = priority.map(|p| PriorityRec {
                    stream_dependency: p.stream_dependency,
                    weight: p.weight,
                    exclusive: p.exclusive,
                });
                rec_frame.end_stream = Some(*end_stream);
                rec.frames.push(rec_frame);
                rec.frame_order.push(format!("HEADERS(send,stream={sid})"));

                // Respond: HEADERS (:status 200 ...) then DATA (END_STREAM).
                let resp_headers = vec![
                    (":status".to_string(), "200".to_string()),
                    ("content-type".to_string(), "text/html".to_string()),
                    ("content-length".to_string(), RESPONSE_BODY.len().to_string()),
                ];
                let block = resp_encoder.encode(&resp_headers);
                let h = Frame {
                    header: FrameHeader {
                        length: 0,
                        frame_type: FrameType::Headers,
                        flags: 0,
                        stream_id: sid,
                    },
                    payload: FramePayload::Headers {
                        header_block: block,
                        end_stream: false,
                        end_headers: true,
                        padded: false,
                        priority: None,
                    },
                };
                h.write_to(tls).ok();
                let d = Frame {
                    header: FrameHeader {
                        length: 0,
                        frame_type: FrameType::Data,
                        flags: 0,
                        stream_id: sid,
                    },
                    payload: FramePayload::Data {
                        data: RESPONSE_BODY.to_vec(),
                        padded: false,
                        end_stream: true,
                    },
                };
                d.write_to(tls).ok();
                tls.flush().ok();
            }
            FramePayload::GoAway { .. } => {
                rec.frames.push(rec_frame);
                rec.frame_order.push("GOAWAY(send)".into());
                break;
            }
            other => {
                let _ = other;
                rec.frames.push(rec_frame);
                rec.frame_order.push(format!("{}(send)", frame_type_name(ftype)));
            }
        }
    }
}

fn handle(
    stream: TcpStream,
    out: Arc<Mutex<Vec<ConnRec>>>,
    _idle: Duration,
) {
    let conn = match ServerConnection::new(Arc::new(server_config())) {
        Ok(c) => c,
        Err(_) => return,
    };
    let mut tls = StreamOwned::new(conn, stream);
    // The underlying TcpStream's read timeout was set before wrapping (in
    // `main`), so `Frame::decode` returns an error on idle and we finalize.
    let alpn = tls.conn.alpn_protocol().map(|p| String::from_utf8_lossy(p).into_owned());
    let mut rec = ConnRec { alpn, preface_ok: false, frames: Vec::new(), frame_order: Vec::new() };
    capture_conn(&mut tls, &mut rec);
    // Only keep connections that actually spoke h2.
    if rec.preface_ok {
        out.lock().unwrap().push(rec);
    }
}

fn arg_value(flag: &str, dflt: &str) -> String {
    let args: Vec<String> = std::env::args().collect();
    let i = args.iter().position(|a| a == flag);
    match i {
        Some(i) if i + 1 < args.len() => args[i + 1].clone(),
        _ => dflt.to_string(),
    }
}

fn main() {
    let port: u16 = arg_value("--port", "9501").parse().unwrap_or(9501);
    let out_path = arg_value("--out", "/tmp/opencode/h2capture.json");
    let expect: usize = arg_value("--expect", "1").parse().unwrap_or(1);
    let idle_ms: u64 = arg_value("--idle-ms", "5000").parse().unwrap_or(5000);
    let engine = arg_value("--engine", "unknown");

    let listener = TcpListener::bind(("127.0.0.1", port)).expect("bind");
    listener.set_nonblocking(true).expect("nonblocking");
    eprintln!("[h2capture] listening on 127.0.0.1:{port} expect={expect} idle={idle_ms}ms engine={engine}");

    let out = Arc::new(Mutex::new(Vec::<ConnRec>::new()));
    let mut handles = Vec::new();
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    while out.lock().unwrap().len() < expect {
        if std::time::Instant::now() > deadline {
            eprintln!("[h2capture] deadline reached with {} conns", out.lock().unwrap().len());
            break;
        }
        match listener.accept() {
            Ok((stream, addr)) => {
                stream.set_read_timeout(Some(Duration::from_millis(idle_ms))).ok();
                stream.set_nodelay(true).ok();
                eprintln!("[h2capture] accepted {addr}");
                let out2 = Arc::clone(&out);
                handles.push(thread::spawn(move || handle(stream, out2, Duration::from_millis(idle_ms))));
            }
            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(50));
            }
            Err(_) => {
                thread::sleep(Duration::from_millis(50));
            }
        }
    }
    for h in handles {
        let _ = h.join();
    }

    let conns = out.lock().unwrap();
    let doc = serde_json::json!({
        "meta": Meta { engine, captured_at: now_iso(), port, tool: "crates/net/examples/h2capture.rs".into() },
        "connections": &*conns,
    });
    std::fs::write(&out_path, serde_json::to_vec_pretty(&doc).unwrap()).expect("write json");
    eprintln!("[h2capture] wrote {} connection(s) to {out_path}", conns.len());
}