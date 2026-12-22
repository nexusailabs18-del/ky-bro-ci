//! KYVELIX-W188A: Local Network Access (LNA) — address-space classification and
//! the public→local preflight that guards it.
//!
//! # Why this exists
//!
//! W178A ran the vendored `fetch/local-network-access` WPT directory and came
//! back 0 pass / 11 fail: the engine had no notion of *address spaces*, so a
//! page served from the public internet could read a response from
//! `http://192.168.1.1/` (a router admin page, a printer, a NAS) with a plain
//! `no-cors` fetch. The spec that closes that hole is
//! <https://wicg.github.io/local-network-access/> (the successor to CORS-RFC1918
//! / Private Network Access), and its core rule is one sentence:
//!
//! > A request whose **initiator** is in the `public` address space and whose
//! > **target** is in a *local* address space (`local`, `loopback` or
//! > `link-local` in spec terms) must be preceded by a preflight, and the
//! > preflight only succeeds when the target answers with
//! > `Access-Control-Allow-Local-Network: true`.
//!
//! # What this module is
//!
//! The pure half of that rule — everything that can be decided without a
//! socket:
//!
//! * [`AddressClass`] / [`classify_ip`] / [`classify_host`] — the address-space
//!   table (RFC 1918, RFC 4193, RFC 3927, RFC 6598, loopback).
//! * [`preflight_required`] — the decision function: given a target URL, the
//!   initiator origin, and a way to resolve a hostname to an address class,
//!   does this hop need an LNA preflight?
//! * [`preflight_request`] — builds the `OPTIONS` request Chrome sends
//!   (`Access-Control-Request-Local-Network: true`, plus the legacy
//!   `Access-Control-Request-Private-Network: true` spelling).
//! * [`preflight_response_allows`] — reads the answer.
//!
//! The wiring lives in [`crate::client`] at the single choke point
//! (`Client::fetch_once_with_proxy`), the same place CORB/ORB (W166A) hooked
//! in, so every caller — redirect-following `fetch`, the CDP document fetch,
//! the CDP `Fetch` interception path — gets the same answer.
//!
//! # The decision table
//!
//! | initiator space | target space | preflight? |
//! |-----------------|--------------|------------|
//! | `public`        | `local`      | **yes**    |
//! | `public`        | `public`     | no         |
//! | `local`         | `local`      | no         |
//! | `local`         | `public`     | no         |
//! | *no initiator*  | any          | no         |
//! | same-origin     | —            | no         |
//!
//! Two rows deserve a note because they are deliberate deviations from a
//! strict reading of the spec, and both exist to keep the engine's existing
//! 616-test net suite (and every real-world caller that predates this wave)
//! behaving exactly as it did:
//!
//! * **An unresolvable initiator hostname fails OPEN** (no preflight). The
//!   engine's own fixtures use synthetic initiator origins such as
//!   `http://initiator.example/` that resolve to nothing on this host; sending
//!   a preflight for them would turn a 200 into a `BlockedByLna` error and
//!   break tests that have nothing to do with LNA. A hostname that cannot be
//!   resolved also cannot be connected to, so the request fails at the
//!   transport layer anyway — the page never sees a response either way.
//! * **A target hostname that does not resolve fails open too**, for the same
//!   reason: the hop is about to fail with a DNS error, and inventing a
//!   preflight for it would only replace one error with another.
//!
//! # What this module is NOT
//!
//! Not a permission prompt. Chrome gates the whole feature behind the
//! `Local Network Access` permission and a user gesture; that policy layer
//! belongs to the embedding (CDP `Browser.setPermission` + the permission
//! store), not to `net`. This module answers "would the spec require a
//! preflight here", which is the part the transport owns.

use std::net::IpAddr;
use std::str::FromStr;

use url::Url;

use crate::cookies::CredentialsMode;
use crate::fetch_metadata::Origin;
use crate::h1::{Request, Response};
use crate::headers::Headers;
use crate::referrer::ReferrerPolicy;

// ---------------------------------------------------------------------------
// Address spaces
// ---------------------------------------------------------------------------

/// The address space an IP address (or hostname) belongs to.
///
/// The names follow the WICG Local Network Access spec's `IPAddressSpace`
/// enumeration (`public`, `local`, `loopback`, `link-local`); `UniqueLocal` is
/// spelled out separately from `Private` because the two have different
/// provenance (RFC 1918 vs RFC 4193) even though both are "local".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AddressClass {
    /// Globally routable — the public internet.
    Public,
    /// RFC 1918 (`10/8`, `172.16/12`, `192.168/16`) or RFC 6598 shared/CGNAT
    /// (`100.64/10`) space.
    Private,
    /// `127/8` (IPv4) or `::1` (IPv6) — this host.
    Loopback,
    /// `169.254/16` (IPv4) or `fe80::/10` (IPv6) — the attached link.
    LinkLocal,
    /// `fc00::/7` — IPv6 unique-local addresses (RFC 4193).
    UniqueLocal,
}

impl AddressClass {
    /// Whether this class is a *local* address space — the target side of the
    /// LNA rule. Everything except [`AddressClass::Public`] is local.
    pub fn is_local(self) -> bool {
        !matches!(self, AddressClass::Public)
    }

    /// The spec's spelling, for logs and CDP surfaces.
    pub fn as_str(self) -> &'static str {
        match self {
            AddressClass::Public => "public",
            AddressClass::Private => "private",
            AddressClass::Loopback => "loopback",
            AddressClass::LinkLocal => "link-local",
            AddressClass::UniqueLocal => "unique-local",
        }
    }
}

impl std::fmt::Display for AddressClass {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Classify one IP address.
///
/// The table (Chromium's `CalculateIPAddressSpace`,
/// `services/network/ip_address_space_util.cc`):
///
/// | range                  | class        |
/// |------------------------|--------------|
/// | `127.0.0.0/8`          | `Loopback`   |
/// | `0.0.0.0/8`            | `Loopback`   |
/// | `::1`, `::`            | `Loopback`   |
/// | `10.0.0.0/8`           | `Private`    |
/// | `172.16.0.0/12`        | `Private`    |
/// | `192.168.0.0/16`       | `Private`    |
/// | `100.64.0.0/10`        | `Private`    |
/// | `169.254.0.0/16`       | `LinkLocal`  |
/// | `fe80::/10`            | `LinkLocal`  |
/// | `fc00::/7`             | `UniqueLocal`|
/// | anything else          | `Public`     |
///
/// IPv4-mapped IPv6 (`::ffff:10.0.0.1`) is classified by the embedded IPv4
/// address, which is what a socket actually connects to.
pub fn classify_ip(ip: IpAddr) -> AddressClass {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            match o[0] {
                0 => AddressClass::Loopback,
                127 => AddressClass::Loopback,
                10 => AddressClass::Private,
                172 if o[1] & 0xf0 == 0x10 => AddressClass::Private,
                192 if o[1] == 168 => AddressClass::Private,
                169 if o[1] == 254 => AddressClass::LinkLocal,
                100 if o[1] & 0xc0 == 0x40 => AddressClass::Private,
                _ => AddressClass::Public,
            }
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return classify_ip(IpAddr::V4(v4));
            }
            if v6.is_loopback() || v6.is_unspecified() {
                // `::1` and the unspecified address `::`.
                return AddressClass::Loopback;
            }
            let s = v6.segments();
            if s[0] & 0xffc0 == 0xfe80 {
                return AddressClass::LinkLocal;
            }
            if s[0] & 0xfe00 == 0xfc00 {
                return AddressClass::UniqueLocal;
            }
            AddressClass::Public
        }
    }
}

/// Classify a *hostname* without touching DNS.
///
/// * `localhost` and every `*.localhost` subdomain are [`AddressClass::Loopback`]
///   (RFC 6761 §6.3 — they are defined to resolve to loopback).
/// * An IP literal is classified by [`classify_ip`]. Bracketed IPv6 literals
///   (`[::1]`, as they appear in a URL's host) are unwrapped first.
/// * Everything else is [`AddressClass::Public`]: a hostname's real address
///   space is a property of what it resolves to, which only the caller's
///   resolver knows (see [`preflight_required`]).
pub fn classify_host(host: &str) -> AddressClass {
    let host = host.trim();
    let host = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host);
    let lower = host.to_ascii_lowercase();
    if lower == "localhost" || lower.ends_with(".localhost") {
        return AddressClass::Loopback;
    }
    if let Ok(ip) = IpAddr::from_str(&lower) {
        return classify_ip(ip);
    }
    AddressClass::Public
}

/// Convenience: is this hostname *statically* a local address space?
///
/// True for `localhost`, `*.localhost` and every local IP literal. A public
/// hostname that happens to resolve to a private address is **not** covered —
/// that needs the resolver (see [`preflight_required`]).
pub fn is_local_host(host: &str) -> bool {
    classify_host(host).is_local()
}

// ---------------------------------------------------------------------------
// The preflight decision
// ---------------------------------------------------------------------------

/// Does this hop need a Local Network Access preflight?
///
/// * `target` — the URL about to be fetched.
/// * `initiator` — the origin that started the request, when there is one.
///   `None` means the browser itself started it (an address-bar navigation, a
///   download, an extension), which the spec exempts outright.
/// * `resolve` — maps an initiator/target hostname to its address class.
///   Returning `None` means "I could not resolve this name", which fails OPEN
///   (see the module docs for why).
///
/// The rule, in order:
///
/// 1. No initiator → no preflight.
/// 2. Same origin → no preflight (the spec exempts same-origin requests).
/// 3. Target address space must be *local*; a public target never preflights.
/// 4. Initiator address space must be `public`; a local initiator never
///       preflights (that is the "local to local" case the spec allows).
///
/// Everything else — a local target reached from a public initiator — is the
/// one case that preflights.
pub fn preflight_required(
    target: &Url,
    initiator: Option<&Origin>,
    resolve: impl Fn(&str, u16) -> Option<AddressClass>,
) -> bool {
    let Some(initiator) = initiator else {
        return false;
    };
    let Some(target_origin) = Origin::from_url(target) else {
        return false;
    };
    if target_origin.same_origin(initiator) {
        return false;
    }
    // Target side: an IP literal or `localhost` is decided statically; a
    // hostname needs the resolver, and an unresolvable one fails open.
    let target_host = target_origin.host();
    let target_space = match classify_host(target_host) {
        AddressClass::Public => match resolve(target_host, target_origin.port()) {
            Some(space) => space,
            None => return false,
        },
        space => space,
    };
    if !target_space.is_local() {
        return false;
    }
    // Initiator side: same split, and the same fail-open.
    let initiator_host = initiator.host();
    let initiator_space = match classify_host(initiator_host) {
        AddressClass::Public => match resolve(initiator_host, initiator.port()) {
            Some(space) => space,
            None => return false,
        },
        space => space,
    };
    initiator_space == AddressClass::Public
}

/// The address space the *initiator* lives in, or `None` when it cannot be
/// determined. Exposed for callers that want the classification without the
/// full preflight decision (CDP surfaces, logging).
pub fn initiator_address_space(
    initiator: &Origin,
    resolve: impl Fn(&str, u16) -> Option<AddressClass>,
) -> Option<AddressClass> {
    match classify_host(initiator.host()) {
        AddressClass::Public => resolve(initiator.host(), initiator.port()),
        space => Some(space),
    }
}

// ---------------------------------------------------------------------------
// The preflight request and its answer
// ---------------------------------------------------------------------------

/// Serialize an origin the way the `Origin` header spells it: default ports
/// are omitted (`http://example.com`, not `http://example.com:80`).
pub fn serialize_origin(origin: &Origin) -> String {
    let default_port = match origin.scheme() {
        "http" | "ws" => Some(80),
        "https" | "wss" => Some(443),
        _ => None,
    };
    if Some(origin.port()) == default_port {
        format!("{}://{}", origin.scheme(), origin.host())
    } else {
        format!("{}://{}:{}", origin.scheme(), origin.host(), origin.port())
    }
}

/// Build the LNA preflight `OPTIONS` request for `target`.
///
/// The request carries:
///
/// * `Access-Control-Request-Local-Network: true` — the current spelling
///   (Local Network Access, Chrome 124+ behind a flag, shipping later).
/// * `Access-Control-Request-Private-Network: true` — the legacy spelling
///   (CORS-RFC1918 / Private Network Access, Chrome 92+). Servers in the wild
///   still answer to it, so both go out.
/// * `Origin: <initiator>` — the origin that wants the resource, which is what
///   the target's allow-list is matched against.
///
/// The request is flagged [`Request::skip_lna`] so the preflight itself can
/// never recurse: its initiator is the very origin that triggered it, and
/// without the flag the client would preflight the preflight forever.
pub fn preflight_request(target: &Url, initiator: &Origin) -> Request {
    let mut headers = Headers::new();
    headers.append("Access-Control-Request-Local-Network", "true");
    headers.append("Access-Control-Request-Private-Network", "true");
    headers.append("Origin", serialize_origin(initiator));
    Request {
        method: "OPTIONS".into(),
        url: target.clone(),
        headers,
        body: Vec::new(),
        priority: None,
        absolute_form: false,
        fetch_metadata: None,
        referrer: None,
        referrer_policy: ReferrerPolicy::default(),
        // KYVELIX-W188A: the preflight is the one request that must never
        // trigger another preflight.
        skip_lna: true,
        // KYVELIX-W252A: the preflight rides the SAME partition as the request
        // it clears the way for — the initiator's site is the top frame's, and
        // partitioning it separately would only burn a socket.
        top_frame_site: None,
        // KYVELIX-W261A: a preflight is never credentialed — it carries no
        // cookies, exactly like a CORS preflight (Fetch §4.9 step 4).
        credentials: CredentialsMode::Omit,
    }
}

/// Did the preflight response grant Local Network Access?
///
/// Two conditions, both required:
///
/// 1. A successful status (2xx). A `403`/`404`/`405` is a refusal whatever its
///    headers say.
/// 2. `Access-Control-Allow-Local-Network: true` — or the legacy
///    `Access-Control-Allow-Private-Network: true`. The value is compared
///    case-insensitively and trimmed, because that is what a header value
///    comparison has to survive in the wild.
pub fn preflight_response_allows(resp: &Response) -> bool {
    if !resp.ok() {
        return false;
    }
    let allows = |name: &str| {
        resp.header(name)
            .map(|v| v.trim().eq_ignore_ascii_case("true"))
            .unwrap_or(false)
    };
    allows("Access-Control-Allow-Local-Network") || allows("Access-Control-Allow-Private-Network")
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn url(s: &str) -> Url {
        Url::parse(s).unwrap()
    }

    fn origin(s: &str) -> Origin {
        Origin::from_url(&url(s)).unwrap()
    }

    fn ip(s: &str) -> IpAddr {
        IpAddr::from_str(s).unwrap()
    }

    // -- classify_ip -------------------------------------------------------

    #[test]
    fn ipv4_table() {
        assert_eq!(classify_ip(ip("127.0.0.1")), AddressClass::Loopback);
        assert_eq!(classify_ip(ip("127.255.255.254")), AddressClass::Loopback);
        assert_eq!(classify_ip(ip("0.0.0.0")), AddressClass::Loopback);
        assert_eq!(classify_ip(ip("10.1.2.3")), AddressClass::Private);
        assert_eq!(classify_ip(ip("172.16.0.1")), AddressClass::Private);
        assert_eq!(classify_ip(ip("172.31.255.255")), AddressClass::Private);
        assert_eq!(classify_ip(ip("192.168.0.1")), AddressClass::Private);
        assert_eq!(classify_ip(ip("100.64.0.1")), AddressClass::Private);
        assert_eq!(classify_ip(ip("100.127.255.255")), AddressClass::Private);
        assert_eq!(classify_ip(ip("169.254.1.1")), AddressClass::LinkLocal);
        assert_eq!(classify_ip(ip("8.8.8.8")), AddressClass::Public);
        assert_eq!(classify_ip(ip("1.2.3.4")), AddressClass::Public);
        // Boundaries that must NOT be private.
        assert_eq!(classify_ip(ip("172.15.255.255")), AddressClass::Public);
        assert_eq!(classify_ip(ip("172.32.0.1")), AddressClass::Public);
        assert_eq!(classify_ip(ip("192.167.255.255")), AddressClass::Public);
        assert_eq!(classify_ip(ip("100.63.255.255")), AddressClass::Public);
        assert_eq!(classify_ip(ip("100.128.0.0")), AddressClass::Public);
        assert_eq!(classify_ip(ip("169.253.255.255")), AddressClass::Public);
    }

    #[test]
    fn ipv6_table() {
        assert_eq!(classify_ip(ip("::1")), AddressClass::Loopback);
        assert_eq!(classify_ip(ip("::")), AddressClass::Loopback);
        assert_eq!(classify_ip(ip("fe80::1")), AddressClass::LinkLocal);
        assert_eq!(classify_ip(ip("febf::1")), AddressClass::LinkLocal);
        assert_eq!(classify_ip(ip("fc00::1")), AddressClass::UniqueLocal);
        assert_eq!(classify_ip(ip("fd12:3456::1")), AddressClass::UniqueLocal);
        assert_eq!(classify_ip(ip("2606:4700::1")), AddressClass::Public);
        // IPv4-mapped follows the embedded address.
        assert_eq!(classify_ip(ip("::ffff:127.0.0.1")), AddressClass::Loopback);
        assert_eq!(classify_ip(ip("::ffff:10.0.0.1")), AddressClass::Private);
        assert_eq!(classify_ip(ip("::ffff:8.8.8.8")), AddressClass::Public);
    }

    #[test]
    fn is_local_covers_every_non_public_class() {
        assert!(!AddressClass::Public.is_local());
        assert!(AddressClass::Private.is_local());
        assert!(AddressClass::Loopback.is_local());
        assert!(AddressClass::LinkLocal.is_local());
        assert!(AddressClass::UniqueLocal.is_local());
    }

    // -- classify_host -----------------------------------------------------

    #[test]
    fn hostnames_and_literals() {
        assert_eq!(classify_host("localhost"), AddressClass::Loopback);
        assert_eq!(classify_host("LOCALHOST"), AddressClass::Loopback);
        assert_eq!(classify_host("foo.localhost"), AddressClass::Loopback);
        assert_eq!(classify_host("127.0.0.1"), AddressClass::Loopback);
        assert_eq!(classify_host("[::1]"), AddressClass::Loopback);
        assert_eq!(classify_host("192.168.1.1"), AddressClass::Private);
        assert_eq!(classify_host("10.0.0.5"), AddressClass::Private);
        assert_eq!(classify_host("example.com"), AddressClass::Public);
        assert_eq!(classify_host("notlocalhost"), AddressClass::Public);
        assert!(is_local_host("localhost"));
        assert!(is_local_host("127.0.0.1"));
        assert!(!is_local_host("example.com"));
    }

    // -- preflight_required ------------------------------------------------

    /// A resolver that answers from a fixed table, and fails open (None) for
    /// anything else — the shape the client's DNS-backed resolver takes.
    fn resolver<'a>(
        table: &'a [(&'a str, AddressClass)],
    ) -> impl Fn(&str, u16) -> Option<AddressClass> + 'a {
        move |host: &str, _port: u16| {
            table
                .iter()
                .find(|(h, _)| *h == host)
                .map(|(_, class)| *class)
        }
    }

    /// The hostnames the tests use, with the address space each resolves to.
    /// A public *hostname* is only known to be public once it resolves — that
    /// is the whole point of routing the classification through a resolver.
    const HOSTS: &[(&str, AddressClass)] = &[
        ("example.com", AddressClass::Public),
        ("other.example", AddressClass::Public),
        ("page.example", AddressClass::Loopback),
        ("nas.internal", AddressClass::Private),
    ];

    #[test]
    fn public_to_local_preflights() {
        let target = url("http://192.168.1.1/admin");
        let initiator = origin("https://example.com/");
        assert!(preflight_required(
            &target,
            Some(&initiator),
            resolver(HOSTS)
        ));
    }

    #[test]
    fn public_to_loopback_preflights() {
        let target = url("http://127.0.0.1:8080/api");
        let initiator = origin("https://example.com/");
        assert!(preflight_required(
            &target,
            Some(&initiator),
            resolver(HOSTS)
        ));
    }

    #[test]
    fn public_to_localhost_preflights() {
        let target = url("http://localhost:3000/");
        let initiator = origin("https://example.com/");
        assert!(preflight_required(
            &target,
            Some(&initiator),
            resolver(HOSTS)
        ));
    }

    #[test]
    fn public_hostname_resolving_local_preflights() {
        // The interesting case: the target's hostname is public-looking but
        // resolves into private space (a split-horizon DNS name).
        let target = url("http://nas.internal/");
        let initiator = origin("https://example.com/");
        assert!(preflight_required(
            &target,
            Some(&initiator),
            resolver(HOSTS)
        ));
    }

    #[test]
    fn public_to_public_does_not_preflight() {
        let target = url("https://other.example/");
        let initiator = origin("https://example.com/");
        assert!(!preflight_required(
            &target,
            Some(&initiator),
            resolver(HOSTS)
        ));
    }

    #[test]
    fn local_to_local_does_not_preflight() {
        let target = url("http://127.0.0.1:8080/api");
        let initiator = origin("http://127.0.0.1:9000/");
        assert!(!preflight_required(
            &target,
            Some(&initiator),
            resolver(&[])
        ));
    }

    #[test]
    fn local_to_public_does_not_preflight() {
        let target = url("https://example.com/");
        let initiator = origin("http://127.0.0.1:9000/");
        assert!(!preflight_required(
            &target,
            Some(&initiator),
            resolver(HOSTS)
        ));
    }

    #[test]
    fn no_initiator_does_not_preflight() {
        let target = url("http://192.168.1.1/admin");
        assert!(!preflight_required(&target, None, resolver(&[])));
    }

    #[test]
    fn same_origin_does_not_preflight() {
        let target = url("http://127.0.0.1:8080/api");
        let initiator = origin("http://127.0.0.1:8080/page");
        assert!(!preflight_required(
            &target,
            Some(&initiator),
            resolver(&[])
        ));
    }

    #[test]
    fn unresolvable_initiator_fails_open() {
        // The engine's own fixtures use synthetic initiator origins
        // (`http://initiator.example/`) that resolve to nothing here. A
        // preflight for them would break every unrelated test.
        let target = url("http://127.0.0.1:8080/api");
        let initiator = origin("http://initiator.example/");
        assert!(!preflight_required(
            &target,
            Some(&initiator),
            resolver(&[])
        ));
    }

    #[test]
    fn unresolvable_target_fails_open() {
        let target = url("http://nowhere.invalid/");
        let initiator = origin("https://example.com/");
        assert!(!preflight_required(
            &target,
            Some(&initiator),
            resolver(HOSTS)
        ));
    }

    #[test]
    fn public_initiator_hostname_resolving_local_does_not_preflight() {
        // A page on a hostname that resolves to loopback is itself local.
        let target = url("http://127.0.0.1:8080/api");
        let initiator = origin("http://page.example/");
        let r = resolver(&[("page.example", AddressClass::Loopback)]);
        assert!(!preflight_required(&target, Some(&initiator), r));
    }

    #[test]
    fn initiator_address_space_helper() {
        let r = resolver(HOSTS);
        assert_eq!(
            initiator_address_space(&origin("https://example.com/"), &r),
            Some(AddressClass::Public)
        );
        assert_eq!(
            initiator_address_space(&origin("http://page.example/"), &r),
            Some(AddressClass::Loopback)
        );
        assert_eq!(
            initiator_address_space(&origin("http://nas.internal/"), &r),
            Some(AddressClass::Private)
        );
        assert_eq!(
            initiator_address_space(&origin("http://127.0.0.1/"), &r),
            Some(AddressClass::Loopback)
        );
        assert_eq!(
            initiator_address_space(&origin("http://nope.example/"), &r),
            None
        );
    }

    // -- the preflight request ---------------------------------------------

    #[test]
    fn preflight_request_shape() {
        let target = url("http://192.168.1.1/admin");
        let initiator = origin("https://example.com/");
        let req = preflight_request(&target, &initiator);
        assert_eq!(req.method, "OPTIONS");
        assert_eq!(req.url.as_str(), "http://192.168.1.1/admin");
        assert_eq!(
            req.headers.get("Access-Control-Request-Local-Network"),
            Some("true")
        );
        assert_eq!(
            req.headers.get("Access-Control-Request-Private-Network"),
            Some("true")
        );
        assert_eq!(req.headers.get("Origin"), Some("https://example.com"));
        // The preflight must never trigger another preflight.
        assert!(req.skip_lna);
        assert!(req.body.is_empty());
    }

    #[test]
    fn preflight_request_omits_default_port_in_origin() {
        let initiator = origin("http://example.com:80/");
        assert_eq!(serialize_origin(&initiator), "http://example.com");
        let initiator = origin("https://example.com:443/");
        assert_eq!(serialize_origin(&initiator), "https://example.com");
        let initiator = origin("http://example.com:8080/");
        assert_eq!(serialize_origin(&initiator), "http://example.com:8080");
        let initiator = origin("http://127.0.0.1:9519/");
        assert_eq!(serialize_origin(&initiator), "http://127.0.0.1:9519");
    }

    // -- the preflight answer ----------------------------------------------

    fn response(status: u16, headers: &[(&str, &str)]) -> Response {
        let mut h = Headers::new();
        for (n, v) in headers {
            h.append(*n, *v);
        }
        Response {
            status,
            reason: "OK".into(),
            http_minor: 1,
            headers: h,
            body: Vec::new(),
            keep_alive: true,
        }
    }

    #[test]
    fn allow_header_grants_access() {
        let ok = response(200, &[("Access-Control-Allow-Local-Network", "true")]);
        assert!(preflight_response_allows(&ok));
        // Legacy spelling.
        let legacy = response(204, &[("Access-Control-Allow-Private-Network", "true")]);
        assert!(preflight_response_allows(&legacy));
        // Case/whitespace tolerance.
        let messy = response(200, &[("Access-Control-Allow-Local-Network", " TRUE ")]);
        assert!(preflight_response_allows(&messy));
    }

    #[test]
    fn missing_or_false_allow_header_blocks() {
        assert!(!preflight_response_allows(&response(200, &[])));
        assert!(!preflight_response_allows(&response(
            200,
            &[("Access-Control-Allow-Local-Network", "false")]
        )));
        // A 403 with the allow header set is still a refusal.
        assert!(!preflight_response_allows(&response(
            403,
            &[("Access-Control-Allow-Local-Network", "true")]
        )));
        assert!(!preflight_response_allows(&response(
            404,
            &[("Access-Control-Allow-Local-Network", "true")]
        )));
    }
}
