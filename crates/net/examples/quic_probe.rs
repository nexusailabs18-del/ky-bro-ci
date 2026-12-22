//! Bare quinn probe: connect to a real H3 server with quinn's own defaults,
//! bypassing `QuicTransportImpl` entirely. Diagnostic for Wave 92A.
//!
//! Usage: quic_probe <host> [zerocid] [relay] [chrome-tp] [ackfreq] [bigwin] [mtu1472]

use std::net::SocketAddr;
use std::time::Duration;

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let host = args.first().cloned().unwrap_or_else(|| "www.cloudflare.com".to_string());
    let has = |f: &str| args.iter().any(|a| a == f);
    let zero_cid = has("zerocid");
    let via_relay = has("relay");
    let chrome_tp = has("chrome-tp");
    let ackfreq = has("ackfreq");
    let bigwin = has("bigwin");
    let mtu1472 = has("mtu1472");

    let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host.as_str(), 443u16))
        .await
        .expect("dns")
        .collect();
    let server = addrs.into_iter().find(|a| a.is_ipv4()).expect("v4");
    println!("server {server}  flags: zerocid={zero_cid} relay={via_relay} chrome_tp={chrome_tp} ackfreq={ackfreq} bigwin={bigwin} mtu1472={mtu1472}");

    rustls::crypto::ring::default_provider()
        .install_default()
        .expect("install ring provider");

    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());

    let mut tls = rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    tls.alpn_protocols = vec![b"h3".to_vec()];
    let crypto = quinn::crypto::rustls::QuicClientConfig::try_from(tls).expect("quic client config");

    let mut client = quinn::ClientConfig::new(std::sync::Arc::new(crypto));
    let mut transport = quinn::TransportConfig::default();
    if has("net-tp") {
        // Exactly what `QuicConfig::default()` does.
        net::h3::TransportParams::chrome_131().apply_to_transport_config(&mut transport);
        println!("applied net::h3::TransportParams::chrome_131()");
    }
    if chrome_tp {
        transport.max_concurrent_bidi_streams(quinn::VarInt::from_u32(100));
        transport.max_concurrent_uni_streams(quinn::VarInt::from_u32(103));
    }
    if bigwin {
        transport.receive_window(quinn::VarInt::from_u32(15 * 1024 * 1024));
        transport.stream_receive_window(quinn::VarInt::from_u32(6 * 1024 * 1024));
    }
    transport.max_idle_timeout(Some(Duration::from_secs(30).try_into().unwrap()));
    if ackfreq {
        let mut af = quinn::AckFrequencyConfig::default();
        af.max_ack_delay(Some(Duration::from_millis(25)));
        transport.ack_frequency_config(Some(af));
    }
    transport.keep_alive_interval(None);
    client.transport_config(std::sync::Arc::new(transport));

    // Optional loopback-fronted UDP relay: bound to 0.0.0.0 so the server sees
    // a routable source address, but the client connects on 127.0.0.1.
    let target = if via_relay {
        let sock = tokio::net::UdpSocket::bind("0.0.0.0:0").await.expect("relay bind");
        let la = sock.local_addr().unwrap();
        let client_facing = SocketAddr::new(
            match la {
                SocketAddr::V4(_) => std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
                SocketAddr::V6(_) => std::net::IpAddr::V6(std::net::Ipv6Addr::LOCALHOST),
            },
            la.port(),
        );
        tokio::spawn(async move {
            let mut client: Option<SocketAddr> = None;
            let mut buf = vec![0u8; 64 * 1024];
            let (mut c2s, mut s2c) = (0usize, 0usize);
            loop {
                let Ok((n, from)) = sock.recv_from(&mut buf).await else { continue };
                if client.is_none() {
                    client = Some(from);
                }
                let to = if Some(from) == client {
                    c2s += 1;
                    if c2s <= 8 {
                        println!("[relay] c->s #{c2s}: {n} bytes");
                    }
                    server
                } else {
                    s2c += 1;
                    if s2c <= 8 {
                        println!("[relay] s->c #{s2c}: {n} bytes");
                    }
                    client.unwrap()
                };
                let _ = sock.send_to(&buf[..n], to).await;
            }
        });
        println!("relay front {client_facing} -> {server}");
        client_facing
    } else {
        server
    };

    let mut endpoint = quinn::Endpoint::client("0.0.0.0:0".parse().unwrap()).expect("endpoint");
    if zero_cid || mtu1472 {
        struct ZeroCid;
        impl quinn::ConnectionIdGenerator for ZeroCid {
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
        let mut ec = quinn::EndpointConfig::default();
        if mtu1472 {
            ec.max_udp_payload_size(1472).unwrap();
        }
        if zero_cid {
            ec.cid_generator(|| Box::new(ZeroCid));
        }
        endpoint = quinn::Endpoint::new(
            ec,
            None,
            std::net::UdpSocket::bind("0.0.0.0:0").unwrap(),
            quinn::default_runtime().unwrap(),
        )
        .expect("endpoint custom");
    }
    endpoint.set_default_client_config(client);

    println!("connecting...");
    match endpoint.connect(target, &host) {
        Ok(connecting) => match tokio::time::timeout(Duration::from_secs(15), connecting).await {
            Ok(Ok(conn)) => {
                println!("HANDSHAKE OK");
                conn.close(0u32.into(), b"done");
            }
            Ok(Err(e)) => println!("handshake error: {e}"),
            Err(_) => println!("handshake TIMED OUT"),
        },
        Err(e) => println!("connect error: {e}"),
    }
    endpoint.close(0u32.into(), b"done");
    tokio::time::sleep(Duration::from_millis(200)).await;
}