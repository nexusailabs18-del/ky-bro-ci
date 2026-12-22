//! KYVELIX-W252A: network partition keys for connection pooling.
//!
//! Fetch's [network partition key] is what decides whether two requests may
//! share a connection: a socket opened under one key is never handed to a
//! request carrying another, even when both target the same origin. Chrome
//! implements it as the `NetworkIsolationKey` — `(top_frame_site,
//! frame_site)` — and partitions its socket pool by it, so a subresource
//! fetched by a page on `a.example` never rides a connection that a page on
//! `b.example` opened to the same CDN. Reusing across that boundary is a
//! cross-site tracking leak (the CDN observes one client where the user sees
//! two independent sites), which is why the spec makes the key part of
//! connection reuse rather than a pool implementation detail.
//!
//! This module computes the KEY; the pool that is keyed by it is
//! [`crate::h1::PoolKey`] (consumed by [`crate::client::Client`]'s keep-alive
//! pool). The WPT proof lives in `fetch/connection-pool/network-partition-key.html`,
//! whose fixture fails a test the moment one TCP connection carries two
//! different partition ids.
//!
//! A key is Chrome's `SchemableSite`: the scheme plus the registrable domain
//! (eTLD+1). A host with no registrable domain — an IP literal, `localhost`,
//! a single-label intranet name — keys on the host itself, exactly as
//! Chrome's `GetSite` does, so two ports on one IP never share and one IP is
//! its own site.
//!
//! [network partition key]: https://fetch.spec.whatwg.org/#network-partition-key

use url::Url;

use crate::fetch_metadata::etld1;
use crate::h1::Request;

/// The site of the origin `(scheme, host)` — Chrome's `SchemableSite`.
///
/// The scheme is part of the key: `http://a.example` and `https://a.example`
/// are different sites (and their connections are different sockets anyway —
/// one is plaintext, one is TLS — so folding them together would only lose
/// information).
pub fn site_of(scheme: &str, host: &str) -> String {
    match etld1(host) {
        Some(site) => format!("{scheme}://{site}"),
        // No registrable domain (IP literal, `localhost`, single label): the
        // host itself is the site.
        None => format!("{scheme}://{host}"),
    }
}

/// The site of `url`'s origin. See [`site_of`].
pub fn site_of_url(url: &Url) -> String {
    site_of(
        &url.scheme().to_ascii_lowercase(),
        url.host_str().unwrap_or_default(),
    )
}

/// The network partition key the connection for `req` is pooled under.
///
/// The key is the request's **top-frame site**, resolved from the strongest
/// signal the request carries:
///
/// 1. an explicit [`Request::top_frame_site`] — the only place the top frame
///    of an iframe or worker chain is visible, so an embedding that knows it
///    sets it and every request from that frame tree partitions correctly;
/// 2. the Fetch Metadata initiator's site — correct whenever the initiator
///    IS the top frame, which is the common case (a top-level document's
///    subresources, a dedicated worker's fetches, a same-frame XHR);
/// 3. the request URL's own site — a browser-initiated request (an
///    address-bar navigation, a download) has no initiator, and the frame
///    being navigated to becomes the top frame, so its destination site is
///    the key.
pub fn key_for_request(req: &Request) -> String {
    if let Some(site) = req.top_frame_site.as_deref() {
        return site.to_string();
    }
    if let Some(initiator) = req
        .fetch_metadata
        .as_ref()
        .and_then(|m| m.initiator.as_ref())
    {
        return site_of(initiator.scheme(), initiator.host());
    }
    site_of_url(&req.url)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fetch_metadata::{FetchDest, FetchMetadata, FetchMode, Origin};

    fn req(url: &str, initiator: Option<&str>, top_frame_site: Option<&str>) -> Request {
        let parsed = Url::parse(url).expect("url parses");
        let mut req = Request::get(parsed);
        if let Some(init) = initiator {
            let origin = Origin::from_url(&Url::parse(init).expect("initiator parses"))
                .expect("initiator origin");
            req.fetch_metadata = Some(
                FetchMetadata::new(req.url.clone(), FetchDest::Empty, FetchMode::NoCors)
                    .with_initiator(Some(origin)),
            );
        }
        req.top_frame_site = top_frame_site.map(str::to_string);
        req
    }

    #[test]
    fn site_is_scheme_plus_etld1() {
        assert_eq!(site_of("https", "a.example"), "https://a.example");
        // Subdomains fold into the registrable domain.
        assert_eq!(site_of("https", "cdn.a.example"), "https://a.example");
        // Multi-label public suffixes keep their extra label.
        assert_eq!(site_of("https", "x.co.uk"), "https://x.co.uk");
        assert_eq!(site_of("https", "y.x.co.uk"), "https://x.co.uk");
        // The scheme is part of the site.
        assert_eq!(site_of("http", "a.example"), "http://a.example");
    }

    #[test]
    fn host_without_registrable_domain_is_its_own_site() {
        assert_eq!(site_of("http", "127.0.0.1"), "http://127.0.0.1");
        assert_eq!(site_of("http", "localhost"), "http://localhost");
        assert_eq!(site_of("http", "intranet"), "http://intranet");
        // Two ports on one IP are still one site (the port is the pool key's
        // job, not the partition's).
        assert_eq!(site_of("http", "[::1]"), "http://[::1]");
    }

    #[test]
    fn initiator_site_is_the_default_partition() {
        // A subresource of a top-level document: the initiator IS the top
        // frame, so its site is the partition.
        let r = req("https://cdn.example/x.js", Some("https://a.example/"), None);
        assert_eq!(key_for_request(&r), "https://a.example");
        // Same site, different subdomain — same partition.
        let r = req(
            "https://cdn.example/x.js",
            Some("https://www.a.example/"),
            None,
        );
        assert_eq!(key_for_request(&r), "https://a.example");
        // A different site — a different partition.
        let r = req("https://cdn.example/x.js", Some("https://b.example/"), None);
        assert_eq!(key_for_request(&r), "https://b.example");
    }

    #[test]
    fn no_initiator_partitions_by_destination() {
        // A browser-initiated navigation has no initiator; the destination
        // becomes the top frame.
        let r = req("https://a.example/", None, None);
        assert_eq!(key_for_request(&r), "https://a.example");
    }

    #[test]
    fn explicit_top_frame_site_wins() {
        // An iframe on c.example embedded in a.example: the initiator is the
        // IFRAME's origin, but the top frame is a.example — only the
        // explicit field carries that, and it must win.
        let r = req(
            "https://cdn.example/x.js",
            Some("https://c.example/"),
            Some("https://a.example"),
        );
        assert_eq!(key_for_request(&r), "https://a.example");
    }
}
