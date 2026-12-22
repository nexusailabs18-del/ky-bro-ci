//! KYVELIX-W110A: engine-side HTTP/2 fingerprint client.
//!
//! Drives the REAL `net::Client` fetch path (which negotiates ALPN `h2` and
//! runs `crate::h2::H2Conn`) against a capture server, sending a Chrome-131
//! navigation request so the emitted SETTINGS / WINDOW_UPDATE / HEADERS + HPACK
//! can be captured and diffed against Chrome-for-Testing (readme.md §6.2).
//!
//! Usage:
//!   cargo run --example h2client_capture -- https://127.0.0.1:9501/probe.html

use net::{Client, ClientConfig, Request, TlsConfig};

fn main() {
    let url = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "https://127.0.0.1:9501/chrome-ref/h2-probe.html".into());
    let url = url::Url::parse(&url).expect("valid url");

    // danger_accept_invalid_certs: the capture server uses a self-signed cert.
    let cfg = ClientConfig {
        tls: TlsConfig { danger_accept_invalid_certs: true, ..TlsConfig::default() },
        ..ClientConfig::default()
    };
    let mut client = Client::new(cfg).expect("client builds");

    // Chrome 131 navigation request headers, in Chrome's wire order (the engine
    // forwards caller headers in order; `priority` is appended by the h2 driver).
    let mut req = Request::get(url.clone());
    req.headers.append("sec-ch-ua", "\"Chromium\";v=\"131\", \"Not_A Brand\";v=\"24\"");
    req.headers.append("sec-ch-ua-mobile", "?0");
    req.headers.append("sec-ch-ua-platform", "\"Linux\"");
    req.headers.append("accept-language", "en-US,en;q=0.9");
    req.headers.append("upgrade-insecure-requests", "1");
    req.headers.append(
        "user-agent",
        "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) HeadlessChrome/131.0.0.0 Safari/537.36",
    );
    req.headers.append(
        "accept",
        "text/html,application/xhtml+xml,application/xml;q=0.9,image/avif,image/webp,image/apng,*/*;q=0.8,application/signed-exchange;v=b3;q=0.7",
    );
    req.headers.append("sec-fetch-site", "none");
    req.headers.append("sec-fetch-mode", "navigate");
    req.headers.append("sec-fetch-user", "?1");
    req.headers.append("sec-fetch-dest", "document");
    req.headers.append("accept-encoding", "gzip, deflate, br, zstd");

    // Request 1: the navigation (stream 1).
    match client.fetch_once(&req) {
        Ok(r) => println!(
            "OK status={} proto=http2 body={}B",
            r.status,
            r.body.len()
        ),
        Err(e) => println!("ERR {e:?}"),
    }

    // Request 2: a subresource on the SAME origin, so the pooled connection is
    // reused and the HPACK dynamic table carries over — this is what exercises
    // Chrome's indexed-dynamic-entry behaviour (its stream 3).
    let sub_url = url::Url::parse(&format!(
        "{}://{}/favicon.ico",
        url.scheme(),
        url.authority()
    ))
    .expect("valid subresource url");
    let mut sub = Request::get(sub_url);
    sub.headers.append("accept-language", "en-US,en;q=0.9");
    sub.headers.append("upgrade-insecure-requests", "1");
    sub.headers.append("sec-ch-ua-mobile", "?0");
    sub.headers.append(
        "accept",
        "text/html,application/xhtml+xml,application/xml;q=0.9,image/avif,image/webp,image/apng,*/*;q=0.8,application/signed-exchange;v=b3;q=0.7",
    );
    sub.headers.append("sec-fetch-site", "same-origin");
    sub.headers.append("sec-fetch-mode", "no-cors");
    sub.headers.append("sec-fetch-dest", "empty");
    sub.headers.append("referer", url.as_str());

    match client.fetch_once(&sub) {
        Ok(r) => println!(
            "OK2 status={} proto=http2 body={}B",
            r.status,
            r.body.len()
        ),
        Err(e) => println!("ERR2 {e:?}"),
    }
}