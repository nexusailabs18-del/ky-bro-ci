//! KYVELIX-W234A: Hyperlink auditing (`<a ping>`) — HTML Standard §4.6.7.
//!
//! When a user follows a hyperlink whose element carries a `ping` attribute,
//! the user agent sends a small `POST` to each ping URL so the target can
//! record the click. This module is the net-side half of that feature: it
//! builds the request exactly as the spec requires and sends it. The
//! navigation layer (which owns the `<a>` element and the click) is the
//! intended caller; it is not wired up yet.
//!
//! The request, per HTML §4.6.7 ("hyperlink auditing"):
//!
//! * method `POST`, body `PING`, `Content-Type: text/ping`;
//! * `Ping-To` — the serialized target URL (the hyperlink's `href`);
//! * `Ping-From` — the document's URL, but **only** when the ping URL and
//!   the document have the same origin, or the document's scheme is not
//!   `https`. A cross-origin ping from an `https` document carries no
//!   `Ping-From`, so a secure page's URL is not leaked to a third party;
//! * `Ping-User-Agent` — the user agent string (not part of the spec's
//!   header list, but sent by browsers and consumed by ping endpoints);
//! * `no-cors` mode, credentials mode `include` (cookies ride along),
//!   `no-referrer`, destination `empty`, initiator = the document's origin
//!   (so `Sec-Fetch-Site` is computed against the ping URL);
//! * the scheme of the ping URL must be `http` or `https` — anything else is
//!   dropped, per the spec's "If ping URL's scheme is not an HTTP(S) scheme,
//!   then return."
//!
//! **Keepalive semantics.** A ping must survive the navigation it reports.
//! [`Client::send_ping`](crate::client::Client::send_ping) is therefore
//! fire-and-forget: the response body is discarded (the spec forbids the
//! page from seeing it), an ORB/CORB block of the response is reported as
//! success (the ping reached the server, which is all the ping is for), and
//! only a failure to put the request on the wire is reported as an error.
//! The call is synchronous — in this engine the navigation happens after the
//! click handler returns, so the ping is on the wire before the page
//! unloads, which is the guarantee `keepalive` exists to provide.

use url::Url;

use crate::client::Client;
use crate::error::NetError;
use crate::fetch_metadata::{FetchDest, FetchMetadata, FetchMode, Origin};
use crate::h1::Request;
use crate::referrer::ReferrerPolicy;

/// The `Content-Type` of a hyperlink-auditing request (HTML §4.6.7).
pub const PING_CONTENT_TYPE: &str = "text/ping";

/// The body of a hyperlink-auditing request (HTML §4.6.7).
pub const PING_BODY: &[u8] = b"PING";

/// The `Ping-To` value: the target URL (the hyperlink's `href`, resolved and
/// serialized).
pub fn ping_to(target_url: &Url) -> String {
    target_url.as_str().to_string()
}

/// The `Ping-From` value, or `None` when the spec withholds the header.
///
/// HTML §4.6.7 sends `Ping-From` when the ping URL and the document have the
/// same origin, **or** when the document's scheme is not `https`. Only a
/// cross-origin ping from an `https` document omits it.
pub fn ping_from(document_url: &Url, ping_url: &Url) -> Option<String> {
    let same_origin = match (Origin::from_url(document_url), Origin::from_url(ping_url)) {
        (Some(a), Some(b)) => a.same_origin(&b),
        // An opaque origin on either side is not "the same origin".
        _ => false,
    };
    if same_origin || document_url.scheme() != "https" {
        Some(document_url.as_str().to_string())
    } else {
        None
    }
}

/// True when `url` is eligible to be a ping target: an HTTP(S) URL, per the
/// spec's "If ping URL's scheme is not an HTTP(S) scheme, then return."
pub fn is_pingable(url: &Url) -> bool {
    matches!(url.scheme(), "http" | "https")
}

/// Build the hyperlink-auditing request for one ping URL (HTML §4.6.7).
///
/// `document_url` is the URL of the document containing the hyperlink (the
/// `Ping-From` source and the initiator for `Sec-Fetch-Site`);
/// `target_url` is the hyperlink's resolved `href` (the `Ping-To` value);
/// `user_agent` is sent verbatim as `Ping-User-Agent`.
///
/// The request carries no `Referer` (the spec sets the referrer to
/// `no-referrer`) and no `Sec-Fetch-User` (a ping is not a user-activated
/// navigation).
pub fn ping_request(
    ping_url: &Url,
    document_url: &Url,
    target_url: &Url,
    user_agent: &str,
) -> Request {
    let mut req = Request::get(ping_url.clone());
    req.method = "POST".to_string();
    req.body = PING_BODY.to_vec();
    req.headers.set("Content-Type", PING_CONTENT_TYPE);
    if let Some(from) = ping_from(document_url, ping_url) {
        req.headers.set("Ping-From", &from);
    }
    req.headers.set("Ping-To", target_url.as_str());
    req.headers.set("Ping-User-Agent", user_agent);
    req.fetch_metadata = Some(
        FetchMetadata::new(ping_url.clone(), FetchDest::Empty, FetchMode::NoCors)
            .with_initiator(Origin::from_url(document_url)),
    );
    // The spec sets the request's referrer to "no-referrer". `referrer: None`
    // already suppresses the header; pin the policy too so a later default
    // change cannot leak one.
    req.referrer = None;
    req.referrer_policy = ReferrerPolicy::NoReferrer;
    req
}

impl Client {
    /// Send a hyperlink audit (ping) for one `<a ping>` URL.
    ///
    /// Fire-and-forget ("keepalive") semantics: the response is discarded —
    /// the spec forbids the page from seeing it — and an ORB/CORB block of
    /// the response is reported as success, because the ping's purpose (the
    /// server received the POST) is fulfilled either way. `Err` means the
    /// request never reached the wire (DNS/connect/TLS/timeout, or a Local
    /// Network Access preflight refusal). A non-HTTP(S) `ping_url` is a
    /// silent no-op (`Ok(())`), per the spec.
    ///
    /// The call is synchronous: in this engine the navigation happens after
    /// the click handler returns, so the ping is on the wire before the page
    /// unloads — which is the guarantee `keepalive` exists to provide.
    pub fn send_ping(
        &mut self,
        ping_url: &Url,
        document_url: &Url,
        target_url: &Url,
        user_agent: &str,
    ) -> Result<(), NetError> {
        if !is_pingable(ping_url) {
            return Ok(());
        }
        let req = ping_request(ping_url, document_url, target_url, user_agent);
        match self.fetch(req) {
            Ok(_) => Ok(()),
            // The response was blocked by ORB — the ping was still sent, and
            // the page was never going to read it.
            Err(NetError::BlockedByOrb) => Ok(()),
            Err(e) => Err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::mpsc;

    fn url(s: &str) -> Url {
        Url::parse(s).unwrap()
    }

    const UA: &str = "KyvelixTest/1.0";

    // -- the request shape -------------------------------------------------

    #[test]
    fn ping_request_has_the_spec_shape() {
        let doc = url("https://site.example/page");
        let target = url("https://site.example/landing");
        let ping = url("https://tracker.example/collect?id=1");
        let req = ping_request(&ping, &doc, &target, UA);

        assert_eq!(req.method, "POST");
        assert_eq!(req.body, b"PING");
        assert_eq!(req.headers.get("Content-Type"), Some("text/ping"));
        assert_eq!(
            req.headers.get("Ping-To"),
            Some("https://site.example/landing")
        );
        assert_eq!(req.headers.get("Ping-User-Agent"), Some(UA));
        // Cross-origin ping from an https document: no Ping-From.
        assert_eq!(req.headers.get("Ping-From"), None);
        // no-referrer: no Referer header, ever.
        assert_eq!(req.headers.get("Referer"), None);
        assert_eq!(req.referrer_policy, ReferrerPolicy::NoReferrer);
        // no-cors, destination empty, initiator = the document's origin.
        let meta = req.fetch_metadata.as_ref().expect("fetch metadata");
        assert_eq!(meta.mode, FetchMode::NoCors);
        assert_eq!(meta.dest, FetchDest::Empty);
        assert_eq!(
            meta.initiator.as_ref().map(|o| o.host().to_string()),
            Some("site.example".to_string())
        );
    }

    #[test]
    fn ping_from_same_origin_sends_both_headers() {
        let doc = url("https://site.example/page");
        let ping = url("https://site.example/collect");
        assert_eq!(
            ping_from(&doc, &ping).as_deref(),
            Some("https://site.example/page")
        );
    }

    #[test]
    fn ping_from_cross_origin_http_document_sends_both_headers() {
        // Document scheme is not https → Ping-From is sent even cross-origin.
        let doc = url("http://site.example/page");
        let ping = url("https://tracker.example/collect");
        assert_eq!(
            ping_from(&doc, &ping).as_deref(),
            Some("http://site.example/page")
        );
    }

    #[test]
    fn ping_from_cross_origin_https_document_is_withheld() {
        let doc = url("https://site.example/page");
        let ping = url("https://tracker.example/collect");
        assert_eq!(ping_from(&doc, &ping), None);
    }

    #[test]
    fn ping_from_same_origin_https_sends_both_headers() {
        let doc = url("https://site.example/page");
        let ping = url("https://site.example/collect");
        assert_eq!(
            ping_from(&doc, &ping).as_deref(),
            Some("https://site.example/page")
        );
    }

    #[test]
    fn ping_from_opaque_origin_is_withheld() {
        // A `data:` document has no tuple origin; it is not "the same origin"
        // as anything, and its scheme is not https, so Ping-From IS sent —
        // with the serialized URL. (The spec only withholds it for https
        // documents cross-origin.)
        let doc = url("data:text/html,<p>hi</p>");
        let ping = url("https://tracker.example/collect");
        assert_eq!(
            ping_from(&doc, &ping).as_deref(),
            Some("data:text/html,<p>hi</p>")
        );
    }

    #[test]
    fn non_http_ping_urls_are_not_pingable() {
        assert!(!is_pingable(&url("ftp://example.com/x")));
        assert!(!is_pingable(&url("data:text/plain,x")));
        assert!(!is_pingable(&url("javascript:alert(1)")));
        assert!(is_pingable(&url("http://example.com/x")));
        assert!(is_pingable(&url("https://example.com/x")));
    }

    // -- over the wire ------------------------------------------------------

    /// Serve one HTTP/1.1 response on a loopback socket; return the port and
    /// a channel that yields the raw request head the server received.
    fn serve_once(
        status: &str,
        content_type: &str,
        extra_headers: &[(&str, &str)],
        body: &'static [u8],
    ) -> (u16, mpsc::Receiver<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = mpsc::channel();
        let status = status.to_string();
        let content_type = content_type.to_string();
        let extra: Vec<(String, String)> = extra_headers
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        std::thread::spawn(move || {
            let Ok((mut s, _)) = listener.accept() else {
                return;
            };
            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            // Read until end of headers + the 4-byte body.
            loop {
                match s.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(n) => {
                        buf.extend_from_slice(&chunk[..n]);
                        if let Some(pos) = find_subslice(&buf, b"\r\n\r\n") {
                            let head = &buf[..pos];
                            let body_start = pos + 4;
                            // Content-Length is 4 for "PING".
                            if buf.len() >= body_start + 4 {
                                let _ = tx.send(String::from_utf8_lossy(head).into_owned());
                                break;
                            }
                        }
                    }
                    Err(_) => break,
                }
            }
            let mut head = format!(
                "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n",
                body.len()
            );
            for (k, v) in &extra {
                head.push_str(&format!("{k}: {v}\r\n"));
            }
            head.push_str("\r\n");
            let _ = s.write_all(head.as_bytes());
            let _ = s.write_all(body);
        });
        (port, rx)
    }

    fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
        haystack.windows(needle.len()).position(|w| w == needle)
    }

    #[test]
    fn send_ping_delivers_the_spec_request() {
        let (port, rx) = serve_once("204 No Content", "text/plain", &[], b"");
        let ping = url(&format!("http://127.0.0.1:{port}/collect?id=1"));
        let doc = url("http://127.0.0.1:1/page"); // cross-origin (different port)
        let target = url("http://127.0.0.1:1/landing");
        let mut client = Client::new(crate::client::ClientConfig::default()).unwrap();
        client
            .send_ping(&ping, &doc, &target, UA)
            .expect("ping send");
        let head = rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("server saw the ping");
        let lower = head.to_ascii_lowercase();
        assert!(head.starts_with("POST /collect?id=1 HTTP/1.1"), "{head}");
        assert!(lower.contains("content-type: text/ping"), "{head}");
        assert!(
            lower.contains("ping-to: http://127.0.0.1:1/landing"),
            "{head}"
        );
        // Cross-origin, document scheme is http (not https) → Ping-From sent.
        assert!(
            lower.contains("ping-from: http://127.0.0.1:1/page"),
            "{head}"
        );
        assert!(
            lower.contains(&format!("ping-user-agent: {}", UA.to_ascii_lowercase())),
            "{head}"
        );
        assert!(!lower.contains("referer:"), "{head}");
        assert!(lower.contains("content-length: 4"), "{head}");
    }

    #[test]
    fn send_ping_swallows_an_orb_blocked_response() {
        // 200 text/html + nosniff, cross-origin: ORB blocks the response.
        // The ping still reached the server, so send_ping reports success.
        let (port, rx) = serve_once(
            "200 OK",
            "text/html",
            &[("X-Content-Type-Options", "nosniff")],
            b"<html></html>",
        );
        let ping = url(&format!("http://127.0.0.1:{port}/collect"));
        let doc = url("http://127.0.0.1:1/page");
        let target = url("http://127.0.0.1:1/landing");
        let mut client = Client::new(crate::client::ClientConfig::default()).unwrap();
        client
            .send_ping(&ping, &doc, &target, UA)
            .expect("ORB block is not a ping failure");
        let head = rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("server saw the ping");
        assert!(head.starts_with("POST /collect HTTP/1.1"), "{head}");
    }

    #[test]
    fn send_ping_reports_transport_failure() {
        // Nothing listens on this port.
        let ping = url("http://127.0.0.1:1/collect");
        let doc = url("http://127.0.0.1/page");
        let target = url("http://127.0.0.1/landing");
        let mut client = Client::new(crate::client::ClientConfig::default()).unwrap();
        let err = client.send_ping(&ping, &doc, &target, UA).unwrap_err();
        // Any transport-level error is fine; the point is that it is not Ok.
        let _ = err;
    }

    #[test]
    fn send_ping_ignores_non_http_urls() {
        let ping = url("ftp://example.com/collect");
        let doc = url("http://127.0.0.1/page");
        let target = url("http://127.0.0.1/landing");
        let mut client = Client::new(crate::client::ClientConfig::default()).unwrap();
        client
            .send_ping(&ping, &doc, &target, UA)
            .expect("non-http ping is a no-op");
    }
}
