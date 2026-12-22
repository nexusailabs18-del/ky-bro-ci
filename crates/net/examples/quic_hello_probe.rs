//! KYVELIX-W98A — isolate the QUIC handshake on the **real** transport path.
//!
//! `quic_probe` builds its own rustls config, so it never exercises
//! `QuicTransportImpl` — and therefore never exercises the BoringSSL-molded
//! ClientHello that `quinn-glue` selects. This probe goes through
//! `QuicTransportImpl::new`, which is exactly what the H3 client uses, and
//! reports how long each stage takes.
//!
//! It also carries the reproduction for the one known-broken configuration:
//! under `quinn-glue` the handshake never completes, and the reason is visible
//! here and nowhere else. The heartbeat runs on its own **OS thread**, not as a
//! tokio task, precisely so that it keeps ticking when the runtime's executor
//! is frozen. Ticks continuing while the handshake has not completed mean a
//! blocking call inside one of quinn's polls has wedged the executor — which
//! is also why `tokio::time::timeout` cannot bound the attempt (a timer task
//! never runs on a wedged executor), and why [`net::Client::h3_fetch`] runs the
//! attempt on a private thread with a hard deadline instead.
//!
//! ```text
//! cargo run -p net --example quic_hello_probe -- cloudflare.com 8          # rustls
//! cargo run -p net --example quic_hello_probe --features quinn-glue -- cloudflare.com 8
//! ```

use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use net::h3::quic::{QuicConfig, QuicConnectionImpl, QuicTransport, QuicTransportImpl};

fn main() {
    let host = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "cloudflare.com".to_string());
    let budget: u64 = std::env::args()
        .nth(2)
        .and_then(|s| s.parse().ok())
        .unwrap_or(8);

    println!("=== quic_hello_probe: {host} (budget {budget}s) ===");
    println!(
        "quinn-glue (BoringSSL-molded ClientHello): {}",
        cfg!(feature = "quinn-glue")
    );

    // Resolve exactly the way the H3 client does.
    let port = 443u16;
    let addr: SocketAddr = format!("{host}:{port}")
        .parse()
        .or_else(|_| {
            use std::net::ToSocketAddrs;
            (host.as_str(), port)
                .to_socket_addrs()
                .ok()
                .and_then(|mut it| it.find(|a| a.is_ipv4()))
                .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "no A record"))
        })
        .expect("resolve");
    println!("resolved: {addr}");

    // Heartbeat on its own thread: it must survive a wedged executor, because
    // that is the symptom being diagnosed.
    let ticks = std::sync::Arc::new(AtomicU64::new(0));
    std::thread::Builder::new()
        .name("quic-hello-probe-hb".into())
        .spawn({
            let ticks = ticks.clone();
            move || {
                for _ in 0..(budget * 2 + 4) {
                    std::thread::sleep(Duration::from_millis(500));
                    let n = ticks.fetch_add(1, Ordering::Relaxed) + 1;
                    eprintln!("[hb] tick {n} — executor alive");
                }
            }
        })
        .expect("heartbeat thread");

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");

    let t1 = Instant::now();
    let result = runtime.block_on(async {
        // Built inside the runtime: `QuicTransportImpl::new` needs a tokio
        // context for quinn's default runtime (exactly as the H3 client does).
        let t_new = Instant::now();
        let transport = match QuicTransportImpl::new(QuicConfig::default()) {
            Ok(t) => t,
            Err(e) => {
                println!("transport build FAILED: {e}");
                return false;
            }
        };
        println!("transport built in {:?}", t_new.elapsed());

        println!("calling endpoint().connect({addr}, {host})");
        let fut = transport.endpoint().connect(addr, &host).expect("connect");
        println!("connect() returned; awaiting the handshake future");
        match tokio::time::timeout(Duration::from_secs(budget), fut).await {
            Ok(Ok(conn)) => {
                println!("HANDSHAKE OK in {:?}", t1.elapsed());
                let alpn = QuicConnectionImpl::new(conn.clone())
                    .negotiated_alpn()
                    .map(|b| String::from_utf8_lossy(&b).into_owned());
                println!("  negotiated ALPN : {alpn:?}");
                println!("  peer UDP addr   : {}", conn.remote_address());
                let stats = conn.stats();
                println!("  rtt             : {:?}", stats.path.rtt);
                conn.close(0u32.into(), b"probe done");
                true
            }
            Ok(Err(e)) => {
                println!("HANDSHAKE FAILED after {:?}: {e}", t1.elapsed());
                false
            }
            Err(_) => {
                println!("HANDSHAKE TIMED OUT after {:?} (budget {budget}s)", t1.elapsed());
                false
            }
        }
    });

    let seen = ticks.load(Ordering::Relaxed);
    println!("heartbeat ticks observed: {seen}");
    if !result && seen > 0 {
        println!(
            "VERDICT: the executor was wedged — the heartbeat kept ticking while the \
             handshake never completed, so a blocking call inside one of quinn's polls \
             is holding the runtime's only thread."
        );
    }
    println!("=== {} ===", if result { "probe complete" } else { "probe failed" });
    std::process::exit(if result { 0 } else { 1 });
}