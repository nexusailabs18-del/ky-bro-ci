//! KYVELIX-W446A: navigation-origin prewarm measurement harness.
//!
//! Modes:
//!  * `live [reps] [url...]` — live HN/example.com: cold nav vs prewarm
//!    started 0/50/100 ms before nav. Reports doc fetch (headers+body = the
//!    TTE-equivalent network floor), TCP, TLS, TTFB, pooled flag, prewarm
//!    handshake time.
//!  * `loop [reps]` — loopback TLS h2 fixture with a 150 ms one-way delay on
//!    the first server read and first server write (~300 ms handshake, HN
//!    shape), same four arms.
//!  * `waste [url]` — prewarm an origin and never navigate: reports the
//!    handshake cost and whether the idle reaper evicted the socket (set
//!    `KYVELIX_NET_PREWARM_IDLE_MS` to shorten the wait; default 30 s).
//!
//! Env: `KYVELIX_NET_PREWARM=0` (kill switch), `KYVELIX_NET_PREWARM_IDLE_MS`,
//! `W446A_VERBOSE=1` (per-run lines).

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use net::h2::frames::{Frame, FrameHeader, FramePayload, FrameType, Setting, SettingId, flags};
use net::h2::hpack::Encoder;
use net::{prewarm_with_config, Client, ClientConfig, PrewarmKind, Request, TlsConfig};
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::{ServerConfig, ServerConnection, StreamOwned};
use url::Url;

const CERT_PEM: &str = include_str!("ja3_prototype_cert.pem");
const KEY_PEM: &str = include_str!("ja3_prototype_key.pem");
const BODY: &[u8] = b"KYVELIX-W446A-LOOPBACK-OK";

fn main() {
    let mut args = std::env::args().skip(1);
    let mode = args.next().unwrap_or_else(|| "live".into());
    match mode.as_str() {
        "live" => {
            let reps: usize = args.next().and_then(|s| s.parse().ok()).unwrap_or(3);
            let urls: Vec<String> = {
                let rest: Vec<String> = args.collect();
                if rest.is_empty() {
                    vec![
                        "https://news.ycombinator.com/".into(),
                        "https://example.com/".into(),
                    ]
                } else {
                    rest
                }
            };
            for u in urls {
                let url = Url::parse(&u).expect("url");
                run_live(&url, reps);
            }
        }
        "loop" => {
            let reps: usize = args.next().and_then(|s| s.parse().ok()).unwrap_or(3);
            run_loop(reps);
        }
        "waste" => {
            let u = args
                .next()
                .unwrap_or_else(|| "https://news.ycombinator.com/".into());
            run_waste(&u);
        }
        other => {
            eprintln!("unknown mode {other:?} (live|loop|waste)");
            std::process::exit(2);
        }
    }
}

fn live_cfg(identity: &str) -> ClientConfig {
    ClientConfig {
        tls: TlsConfig {
            identity: identity.to_string(),
            ..TlsConfig::default()
        },
        ..ClientConfig::default()
    }
}

fn loop_cfg(identity: &str) -> ClientConfig {
    ClientConfig {
        tls: TlsConfig {
            danger_accept_invalid_certs: true,
            identity: identity.to_string(),
            ..TlsConfig::default()
        },
        h3_enabled: false,
        ..ClientConfig::default()
    }
}

#[derive(Clone, Copy)]
struct Sample {
    doc_ms: f64,
    tcp_ms: f64,
    tls_ms: f64,
    ttfb_ms: f64,
    pooled: bool,
    prewarm_ms: f64,
    prewarm_kind: &'static str,
    pumped: bool,
}

fn kind_str(k: PrewarmKind) -> &'static str {
    match k {
        PrewarmKind::Connected => "connected",
        PrewarmKind::Reused => "reused",
        PrewarmKind::SkippedH3 => "skipped-h3",
        PrewarmKind::Disabled => "disabled",
        PrewarmKind::Unshared => "unshared",
        PrewarmKind::Cancelled => "cancelled",
        PrewarmKind::Failed => "failed",
    }
}

fn run_arm(url: &Url, arm: &str, offset_ms: u64, identity: &str, loopback: bool) -> Result<Sample, String> {
    let config = if loopback {
        loop_cfg(identity)
    } else {
        live_cfg(identity)
    };
    let mut prewarm_ms = 0.0;
    let mut prewarm_kind = "none";
    let mut pumped = false;
    let handle = if arm == "cold" {
        None
    } else {
        let h = prewarm_with_config(config.clone(), url.as_str(), Some(url.scheme()));
        if offset_ms > 0 {
            thread::sleep(Duration::from_millis(offset_ms));
        }
        Some(h)
    };
    let mut client = Client::new(config).map_err(|e| e.to_string())?;
    let t0 = Instant::now();
    let resp = client
        .fetch_once(&Request::get(url.clone()))
        .map_err(|e| e.to_string())?;
    let doc_ms = t0.elapsed().as_secs_f64() * 1e3;
    if resp.status == 0 {
        return Err("status 0".into());
    }
    let hops = client.take_request_timings();
    let hop = hops.last().ok_or("no timing")?;
    if let Some(h) = handle {
        if let Some(r) = h.wait_timeout(Duration::from_secs(5)) {
            prewarm_ms = r.total_ms;
            prewarm_kind = kind_str(r.kind);
            pumped = r.pumped_settings;
        }
    }
    Ok(Sample {
        doc_ms,
        tcp_ms: hop.t_tcp_ms,
        tls_ms: hop.t_tls_ms,
        ttfb_ms: hop.t_first_byte_ms,
        pooled: hop.pooled,
        prewarm_ms,
        prewarm_kind,
        pumped,
    })
}

fn median(v: &mut [f64]) -> f64 {
    if v.is_empty() {
        return f64::NAN;
    }
    v.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    v[v.len() / 2]
}

fn run_live(url: &Url, reps: usize) {
    let host = url.host_str().unwrap_or("?");
    let pid = std::process::id();
    let arms: [(&str, u64); 4] = [("cold", 0), ("pre0", 0), ("pre50", 50), ("pre100", 100)];
    let mut samples: Vec<(&str, Vec<Sample>)> = arms.iter().map(|(a, _)| (*a, Vec::new())).collect();
    for rep in 0..reps {
        // Rotate arm order across reps so drift does not favor one arm.
        for k in 0..arms.len() {
            let (arm, off) = arms[(k + rep) % arms.len()];
            let identity = format!("w446a-live-{host}-{arm}-{rep}-{pid}");
            match run_arm(url, arm, off, &identity, false) {
                Ok(s) => {
                    if std::env::var_os("W446A_VERBOSE").is_some() {
                        eprintln!(
                            "  run url={host} arm={arm} rep={rep} doc={:.1} tcp={:.1} tls={:.1} ttfb={:.1} pooled={} prewarm={:.1} kind={} pumped={}",
                            s.doc_ms, s.tcp_ms, s.tls_ms, s.ttfb_ms, s.pooled, s.prewarm_ms, s.prewarm_kind, s.pumped
                        );
                    }
                    samples.iter_mut().find(|(a, _)| *a == arm).unwrap().1.push(s);
                }
                Err(e) => eprintln!("  run url={host} arm={arm} rep={rep} ERROR {e}"),
            }
        }
    }
    for (arm, list) in samples {
        if list.is_empty() {
            continue;
        }
        let mut doc: Vec<f64> = list.iter().map(|s| s.doc_ms).collect();
        let mut tcp: Vec<f64> = list.iter().map(|s| s.tcp_ms).collect();
        let mut tls: Vec<f64> = list.iter().map(|s| s.tls_ms).collect();
        let mut ttfb: Vec<f64> = list.iter().map(|s| s.ttfb_ms).collect();
        let mut pre: Vec<f64> = list.iter().map(|s| s.prewarm_ms).collect();
        let pooled = list.iter().filter(|s| s.pooled).count();
        let pumped = list.iter().filter(|s| s.pumped).count();
        let kinds: Vec<&str> = list.iter().map(|s| s.prewarm_kind).collect();
        println!(
            "W446A LIVE url={host} arm={arm} n={} doc_med={:.1} tcp_med={:.1} tls_med={:.1} ttfb_med={:.1} pooled={}/{} prewarm_med={:.1} pumped={}/{} kinds={:?}",
            list.len(),
            median(&mut doc),
            median(&mut tcp),
            median(&mut tls),
            median(&mut ttfb),
            pooled,
            list.len(),
            median(&mut pre),
            pumped,
            list.len(),
            kinds,
        );
    }
}

fn run_waste(target: &str) {
    let url = Url::parse(target).expect("url");
    let identity = format!("w446a-waste-{}", std::process::id());
    let config = live_cfg(&identity);
    let handle = prewarm_with_config(config.clone(), url.as_str(), Some(url.scheme()));
    let res = handle.wait_timeout(Duration::from_secs(5)).expect("prewarm resolved");
    let probe = Client::new(config.clone()).expect("probe");
    let idle_before = probe.idle_count();
    let idle_ms: u64 = std::env::var("KYVELIX_NET_PREWARM_IDLE_MS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(30_000);
    let wait = Duration::from_millis(idle_ms.min(30_000) + 400);
    thread::sleep(wait);
    let idle_after = probe.idle_count();
    println!(
        "W446A WASTE url={} kind={} prewarm_total={:.1}ms tcp={:.1}ms tls={:.1}ms pumped={} idle_before={} idle_after={} (waited {}ms; default idle bound 30000ms)",
        url.host_str().unwrap_or("?"),
        kind_str(res.kind),
        res.total_ms,
        res.tcp_ms,
        res.tls_ms,
        res.pumped_settings,
        idle_before,
        idle_after,
        wait.as_millis(),
    );
}

// ---------------------------------------------------------------------------
// Loopback TLS h2 fixture with a delayed first read/write (~300 ms handshake)
// ---------------------------------------------------------------------------

struct DelayStream {
    inner: TcpStream,
    delay: Duration,
    read_delayed: bool,
    write_delayed: bool,
}

impl Read for DelayStream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if !self.read_delayed {
            self.read_delayed = true;
            thread::sleep(self.delay);
        }
        self.inner.read(buf)
    }
}

impl Write for DelayStream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if !self.write_delayed {
            self.write_delayed = true;
            thread::sleep(self.delay);
        }
        self.inner.write(buf)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

fn server_config() -> ServerConfig {
    let certs: Vec<CertificateDer<'static>> = rustls_pemfile::certs(&mut CERT_PEM.as_bytes())
        .expect("parse certificates")
        .into_iter()
        .map(CertificateDer::from)
        .collect();
    let key_der = rustls_pemfile::pkcs8_private_keys(&mut KEY_PEM.as_bytes())
        .expect("parse private keys")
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
    cfg.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    cfg
}

fn serve_conn(stream: TcpStream, cfg: Arc<ServerConfig>, delay: Duration) {
    stream.set_read_timeout(Some(Duration::from_secs(5))).ok();
    stream.set_nodelay(true).ok();
    let conn = match ServerConnection::new(cfg) {
        Ok(c) => c,
        Err(_) => return,
    };
    let delayed = DelayStream {
        inner: stream,
        delay,
        read_delayed: false,
        write_delayed: false,
    };
    let mut tls = StreamOwned::new(conn, delayed);
    let settings = Frame {
        header: FrameHeader {
            length: 0,
            frame_type: FrameType::Settings,
            flags: 0,
            stream_id: 0,
        },
        payload: FramePayload::Settings {
            settings: vec![
                Setting { id: SettingId::InitialWindowSize, value: 65_535 },
                Setting { id: SettingId::MaxFrameSize, value: 16_384 },
            ],
            ack: false,
        },
    };
    if settings.write_to(&mut tls).is_err() || tls.flush().is_err() {
        return;
    }
    let mut preface = [0u8; 24];
    if tls.read_exact(&mut preface).is_err() {
        return;
    }
    let mut encoder = Encoder::new();
    loop {
        let frame = match Frame::decode(&mut tls) {
            Ok(f) => f,
            Err(_) => break,
        };
        match &frame.payload {
            FramePayload::Settings { ack: false, .. } => {
                let ack = Frame {
                    header: FrameHeader {
                        length: 0,
                        frame_type: FrameType::Settings,
                        flags: flags::SETTINGS_ACK,
                        stream_id: 0,
                    },
                    payload: FramePayload::Settings { settings: Vec::new(), ack: true },
                };
                if ack.write_to(&mut tls).is_err() {
                    break;
                }
                let _ = tls.flush();
            }
            FramePayload::Headers { .. } => {
                let sid = frame.header.stream_id;
                let block = encoder.encode(&[
                    (":status".to_string(), "200".to_string()),
                    ("content-length".to_string(), BODY.len().to_string()),
                ]);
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
                let d = Frame {
                    header: FrameHeader {
                        length: 0,
                        frame_type: FrameType::Data,
                        flags: 0,
                        stream_id: sid,
                    },
                    payload: FramePayload::Data {
                        data: BODY.to_vec(),
                        padded: false,
                        end_stream: true,
                    },
                };
                if h.write_to(&mut tls).is_err() || d.write_to(&mut tls).is_err() {
                    break;
                }
                let _ = tls.flush();
            }
            FramePayload::Ping { ack: false, opaque_data } => {
                let ack = Frame {
                    header: FrameHeader {
                        length: 0,
                        frame_type: FrameType::Ping,
                        flags: flags::PING_ACK,
                        stream_id: 0,
                    },
                    payload: FramePayload::Ping { opaque_data: *opaque_data, ack: true },
                };
                if ack.write_to(&mut tls).is_err() {
                    break;
                }
                let _ = tls.flush();
            }
            FramePayload::GoAway { .. } => break,
            _ => {}
        }
    }
}

fn run_loop(reps: usize) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let addr = listener.local_addr().unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stop2 = Arc::clone(&stop);
    let accept = thread::spawn(move || {
        listener.set_nonblocking(true).ok();
        let cfg = Arc::new(server_config());
        while !stop2.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((stream, _)) => {
                    stream.set_nonblocking(false).ok();
                    let cfg = Arc::clone(&cfg);
                    thread::spawn(move || serve_conn(stream, cfg, Duration::from_millis(150)));
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(2));
                }
                Err(_) => break,
            }
        }
    });
    let url = Url::parse(&format!("https://127.0.0.1:{}/", addr.port())).unwrap();
    let pid = std::process::id();
    let arms: [(&str, u64); 4] = [("cold", 0), ("pre0", 0), ("pre50", 50), ("pre100", 100)];
    let mut samples: Vec<(&str, Vec<Sample>)> = arms.iter().map(|(a, _)| (*a, Vec::new())).collect();
    for rep in 0..reps {
        for k in 0..arms.len() {
            let (arm, off) = arms[(k + rep) % arms.len()];
            let identity = format!("w446a-loop-{arm}-{rep}-{pid}");
            match run_arm(&url, arm, off, &identity, true) {
                Ok(s) => {
                    if std::env::var_os("W446A_VERBOSE").is_some() {
                        eprintln!(
                            "  run loop arm={arm} rep={rep} doc={:.1} tcp={:.1} tls={:.1} ttfb={:.1} pooled={} prewarm={:.1} kind={} pumped={}",
                            s.doc_ms, s.tcp_ms, s.tls_ms, s.ttfb_ms, s.pooled, s.prewarm_ms, s.prewarm_kind, s.pumped
                        );
                    }
                    samples.iter_mut().find(|(a, _)| *a == arm).unwrap().1.push(s);
                }
                Err(e) => eprintln!("  run loop arm={arm} rep={rep} ERROR {e}"),
            }
        }
    }
    for (arm, list) in samples {
        if list.is_empty() {
            continue;
        }
        let mut doc: Vec<f64> = list.iter().map(|s| s.doc_ms).collect();
        let mut tcp: Vec<f64> = list.iter().map(|s| s.tcp_ms).collect();
        let mut tls: Vec<f64> = list.iter().map(|s| s.tls_ms).collect();
        let mut ttfb: Vec<f64> = list.iter().map(|s| s.ttfb_ms).collect();
        let mut pre: Vec<f64> = list.iter().map(|s| s.prewarm_ms).collect();
        let pooled = list.iter().filter(|s| s.pooled).count();
        let pumped = list.iter().filter(|s| s.pumped).count();
        let kinds: Vec<&str> = list.iter().map(|s| s.prewarm_kind).collect();
        println!(
            "W446A LOOP arm={arm} n={} doc_med={:.1} tcp_med={:.1} tls_med={:.1} ttfb_med={:.1} pooled={}/{} prewarm_med={:.1} pumped={}/{} kinds={:?}",
            list.len(),
            median(&mut doc),
            median(&mut tcp),
            median(&mut tls),
            median(&mut ttfb),
            pooled,
            list.len(),
            median(&mut pre),
            pumped,
            list.len(),
            kinds,
        );
    }
    stop.store(true, Ordering::Relaxed);
    let _ = accept.join();
}
