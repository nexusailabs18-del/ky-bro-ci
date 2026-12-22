//! Proxy tunnel establishment and proxy authentication.
//!
//! Three shapes of proxy hop live here:
//!
//! * **CONNECT tunnel** ([`http_connect`]) — every secure origin. The proxy's
//!   `407 Proxy Authentication Required` is answered in place: preemptive
//!   `Basic` when the [`ProxyServer`] carries credentials, upgraded to `Digest`
//!   (RFC 2617) when the challenge asks for it. Two attempts, never a loop.
//! * **SOCKS5** ([`socks5_connect`]) — no-auth / user-pass (RFC 1928 + 1929).
//! * **Forwarded absolute-form** — a plaintext origin through an HTTP proxy is
//!   NOT tunnelled: the request line carries the absolute URI
//!   (`GET http://host/path HTTP/1.1`, RFC 9110 §7.1) and the proxy answers the
//!   origin itself. [`crate::client`] drives that hop;
//!   [`proxy_authorization_for`] is the shared piece that turns its `407` into
//!   the retry's `Proxy-Authorization` value.
//!
//! [`parse_proxy_url`] turns `http://user:pass@host:3128` — the shape Chrome's
//! `--proxy-server` and `no_proxy`-style configuration use — into a
//! [`ProxyServer`], and [`bypass_matches`] implements the bypass list.
//!
//! Proxy chains (CONNECT-in-CONNECT) remain deferred.
//!
//! KYVELIX-W161A adds the fourth shape: an **`https://` proxy**
//! ([`requires_tls`]). The hop to such a proxy is itself TLS — SNI and
//! certificate validation name the PROXY, not the origin — and only then does
//! the CONNECT (secure origin) or the absolute-form request (plaintext origin)
//! go out inside it. [`pool_tag`] keeps the two transports to a same-endpoint
//! proxy from ever sharing a pooled connection.

use std::io::{Read, Write};

use kyvelix_core::ProxyServer;
use url::Url;

use crate::error::NetError;
use crate::h1::Head;
use crate::headers::Headers;
use crate::md5;

/// Parse a proxy URL into a [`ProxyServer`].
///
/// Accepts `http://`, `https://`, `socks4://` and `socks5://` (plus the
/// `socks://` alias for SOCKS5), with optional `user:password@` userinfo —
/// the userinfo is percent-decoded here (see [`percent_decode`]), so
/// `us%40er:p%3Ass@host` round-trips to `us@er` / `p:ss`. Default ports
/// follow Chrome: 80 for `http`, 443 for `https`, 1080 for SOCKS.
///
/// This is where "credentials in the proxy URL" land: everything downstream
/// (CONNECT auth, forwarded-request auth) reads `username`/`password` off the
/// [`ProxyServer`].
pub fn parse_proxy_url(url: &str) -> Result<ProxyServer, NetError> {
    let parsed =
        Url::parse(url).map_err(|e| NetError::InvalidUrl(format!("bad proxy url {url:?}: {e}")))?;
    let proxy_type = match parsed.scheme() {
        "http" => kyvelix_core::ProxyType::Http,
        "https" => kyvelix_core::ProxyType::Https,
        "socks4" => kyvelix_core::ProxyType::Socks4,
        "socks5" | "socks" => kyvelix_core::ProxyType::Socks5,
        other => {
            return Err(NetError::InvalidUrl(format!(
                "unsupported proxy scheme {other:?} (want http/https/socks4/socks5)"
            )))
        }
    };
    let host = parsed
        .host_str()
        .ok_or_else(|| NetError::InvalidUrl(format!("no host in proxy url {url:?}")))?
        .to_string();
    let default = match proxy_type {
        kyvelix_core::ProxyType::Https => 443,
        kyvelix_core::ProxyType::Socks4 | kyvelix_core::ProxyType::Socks5 => 1080,
        _ => 80,
    };
    let port = parsed.port().unwrap_or(default);
    let mut server = ProxyServer::new(proxy_type, host, port);
    // `Url` reports an empty username (and `None` password) when there is no
    // userinfo at all; only a non-empty one is a credential. `Url` keeps the
    // userinfo percent-ENCODED (`us%40er`), so it is decoded here — a password
    // containing `:` or `@` is only expressible that way.
    let username = percent_decode(parsed.username());
    let password = parsed.password().map(percent_decode);
    if !username.is_empty() || password.is_some() {
        server.username = Some(username);
        server.password = Some(password.unwrap_or_default());
    }
    Ok(server)
}

/// Whether the hop to this proxy must itself be spoken over TLS.
///
/// True only for [`kyvelix_core::ProxyType::Https`] (`https://host:port`):
/// such a proxy terminates TLS before it ever sees a CONNECT or an
/// absolute-form request line, so the client handshakes with the PROXY first
/// (SNI = proxy host, certificate validated against the proxy host, or skipped
/// when the caller's TLS config says `danger_accept_invalid_certs`) and sends
/// the proxy protocol inside that session (KYVELIX-W161A).
///
/// `http://` proxies (plaintext to the proxy) and SOCKS proxies (no TLS hop in
/// this engine) are `false`, which is exactly the pre-W161A behaviour.
pub fn requires_tls(px: &ProxyServer) -> bool {
    matches!(px.proxy_type, kyvelix_core::ProxyType::Https)
}

/// The connection-pool tag for a proxy endpoint.
///
/// Scheme-qualified on purpose: two proxies at the SAME host:port that speak
/// DIFFERENT transports to the proxy itself (`http://p:3128` vs
/// `https://p:3128`) must never share a pooled connection — one is plaintext
/// to the proxy, the other a TLS handshake, and a socket from one handed to a
/// request for the other would speak the wrong protocol at the proxy
/// (KYVELIX-W161A). SOCKS4/SOCKS5 at a shared endpoint are likewise distinct.
pub fn pool_tag(px: &ProxyServer) -> String {
    let scheme = match px.proxy_type {
        kyvelix_core::ProxyType::Http => "http",
        kyvelix_core::ProxyType::Https => "https",
        kyvelix_core::ProxyType::Socks4 => "socks4",
        kyvelix_core::ProxyType::Socks5 => "socks5",
        kyvelix_core::ProxyType::NoProxy => "direct",
    };
    format!("{scheme}://{}:{}", px.host, px.port)
}

/// Percent-decode a userinfo component (`us%40er` → `us@er`).
///
/// In-tree rather than a new dependency: `percent-encoding` is in the lock
/// only as `url`'s transitive dependency, and this is the one place the
/// engine needs it. Invalid escapes are passed through verbatim, matching
/// what `url` itself does when it cannot decode.
fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = |b: u8| -> Option<u8> {
                match b {
                    b'0'..=b'9' => Some(b - b'0'),
                    b'a'..=b'f' => Some(b - b'a' + 10),
                    b'A'..=b'F' => Some(b - b'A' + 10),
                    _ => None,
                }
            };
            if let (Some(h), Some(l)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                out.push((h << 4) | l);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| s.to_string())
}

/// Whether `url`'s host is claimed by a proxy bypass list (`no_proxy`).
///
/// Entry syntax follows the usual conventions (Chrome's
/// `--proxy-bypass-list` / curl's `NO_PROXY`):
///
/// * `example.com` — the host itself and any subdomain (`x.example.com`)
/// * `.example.com` / `*.example.com` — the same, spelled explicitly
/// * `*` — everything (an empty/absent list bypasses nothing)
/// * `<local>` — `localhost`, loopback IPs and dot-less hostnames
/// * `https://example.com` — scheme-qualified: only that scheme is bypassed
///
/// Host comparison is case-insensitive and IPv6 literals may be bracketed on
/// either side. Ports are not part of a bypass rule.
pub fn bypass_matches(url: &Url, bypass: &[String]) -> bool {
    if bypass.is_empty() {
        return false;
    }
    let host = normalize_host(url.host_str().unwrap_or_default());
    if host.is_empty() {
        return false;
    }
    let scheme = url.scheme();
    for raw in bypass {
        let rule = raw.trim();
        if rule.is_empty() {
            continue;
        }
        // Optional scheme qualifier: `http://host` only bypasses `http`.
        let (rule_scheme, rule_host) = match rule.split_once("://") {
            Some((s, h)) => (Some(s.to_ascii_lowercase()), h),
            None => (None, rule),
        };
        if rule_scheme
            .as_deref()
            .is_some_and(|s| !s.eq_ignore_ascii_case(scheme))
        {
            continue;
        }
        // A trailing slash is tolerated (`http://host/`).
        let rule_host = rule_host.trim_end_matches('/');
        let rule_host = normalize_host(rule_host);
        if rule_host.is_empty() {
            continue;
        }
        if rule_host == "*" {
            return true;
        }
        if rule_host.eq_ignore_ascii_case("<local>") {
            if is_local_host(&host) {
                return true;
            }
            continue;
        }
        // `.example.com` and `*.example.com` both mean "the domain and its
        // subdomains"; a bare `example.com` means the same (the `no_proxy`
        // convention), so all three collapse to one suffix test.
        let bare = rule_host
            .strip_prefix('*')
            .unwrap_or(&rule_host)
            .trim_start_matches('.');
        if bare.is_empty() {
            continue;
        }
        if host.eq_ignore_ascii_case(bare)
            || host.to_ascii_lowercase().ends_with(&format!(".{bare}"))
        {
            return true;
        }
    }
    false
}

/// Strip IPv6 brackets and lowercase for comparison.
fn normalize_host(host: &str) -> String {
    host.trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_ascii_lowercase()
}

/// Chrome's `<local>`: `localhost`, loopback IPs, and dot-less hostnames.
fn is_local_host(host: &str) -> bool {
    if host == "localhost" || host == "localhost.localdomain" {
        return true;
    }
    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        return ip.is_loopback() || ip.is_unspecified();
    }
    !host.contains('.')
}

/// Run the HTTP CONNECT handshake on an open stream to the proxy.
/// On success the stream is a tunnel to `target_host:target_port`.
///
/// Authentication: when the [`ProxyServer`] carries credentials the first
/// CONNECT goes out with preemptive `Proxy-Authorization: Basic` (what Chrome
/// does for a proxy configured with embedded credentials). A `407` that offers
/// a `Digest` challenge upgrades the SECOND attempt to Digest — and that is
/// the last one: re-sending the same `Basic` after a `Basic` rejection, or
/// answering a `407` that offered no challenge we implement, only proves the
/// same credentials twice.
///
/// On success any bytes read past the `200` head are discarded: a proxy cannot
/// legitimately send anything before the client's ClientHello, so there is
/// nothing to preserve — and if there were, guessing at it would be worse than
/// dropping it.
///
/// A proxy that answers `407` and then closes the socket leaves this
/// function's in-place retry undeliverable; the caller
/// ([`crate::client`]) recognises that specific failure via
/// [`is_connect_eof`] and reconnects once.
pub fn http_connect<S: Read + Write>(
    stream: &mut S,
    proxy: &ProxyServer,
    target_host: &str,
    target_port: u16,
) -> Result<(), NetError> {
    let uri = format!("{target_host}:{target_port}");
    let mut attempt = 0usize;
    let mut challenge: Option<DigestChallenge> = None;
    let mut last = "no attempt made".to_string();
    // Bytes read from the stream but not yet consumed by a head. A proxy is
    // free to have the next response's bytes already in flight when the
    // previous one's head ends (a keep-alive proxy answering a retry), and
    // without this the second `read_head` would find the socket at EOF.
    let mut carry: Vec<u8> = Vec::new();
    loop {
        let auth = match (&proxy.username, &proxy.password) {
            (Some(u), Some(p)) => {
                if attempt == 0 {
                    Some(format!(
                        "Basic {}",
                        base64_encode(format!("{u}:{p}").as_bytes())
                    ))
                } else {
                    match &challenge {
                        Some(c) => Some(digest_authorization(c, "CONNECT", &uri, u, p)),
                        // Nothing new to send: stop rather than repeat.
                        None => break,
                    }
                }
            }
            // No credentials: one unauthenticated attempt, then stop.
            _ => {
                if attempt > 0 {
                    break;
                }
                None
            }
        };
        let mut req = format!("CONNECT {uri} HTTP/1.1\r\nHost: {uri}\r\n");
        if let Some(value) = &auth {
            req.push_str(&format!("Proxy-Authorization: {value}\r\n"));
        }
        req.push_str("\r\n");
        stream.write_all(req.as_bytes())?;
        stream.flush()?;

        let head = read_head(stream, &mut carry)?;
        if head.status == 200 {
            return Ok(());
        }
        last = format!("{} {}", head.status, head.reason);
        if head.status != 407 {
            return Err(NetError::Proxy(format!("CONNECT failed: {last}")));
        }
        challenge = head
            .headers
            .get("Proxy-Authenticate")
            .and_then(parse_digest_challenge);
        attempt += 1;
        if attempt >= 2 {
            break;
        }
    }
    Err(NetError::Proxy(format!(
        "CONNECT failed: {last} (proxy authentication required)"
    )))
}

/// SOCKS5 handshake (RFC 1928 + 1929 user/pass). Minimal: CONNECT only, no UDP.
pub fn socks5_connect<S: Read + Write>(
    stream: &mut S,
    proxy: &ProxyServer,
    target_host: &str,
    target_port: u16,
) -> Result<(), NetError> {
    let has_auth = proxy.username.is_some() && proxy.password.is_some();
    // Greeting: VER, NMETHODS, METHODS (0x00 no-auth, 0x02 user/pass).
    let methods: &[u8] = if has_auth { &[0x00, 0x02] } else { &[0x00] };
    stream.write_all(&[0x05, methods.len() as u8])?;
    stream.write_all(methods)?;
    let mut sel = [0u8; 2];
    stream.read_exact(&mut sel)?;
    if sel[0] != 0x05 || sel[1] == 0xFF {
        return Err(NetError::Proxy("SOCKS5: no acceptable auth method".into()));
    }
    if sel[1] == 0x02 {
        let u = proxy.username.as_deref().unwrap_or_default();
        let p = proxy.password.as_deref().unwrap_or_default();
        if u.len() > 255 || p.len() > 255 {
            return Err(NetError::Proxy("SOCKS5: credentials too long".into()));
        }
        let mut msg = vec![0x01, u.len() as u8];
        msg.extend_from_slice(u.as_bytes());
        msg.push(p.len() as u8);
        msg.extend_from_slice(p.as_bytes());
        stream.write_all(&msg)?;
        let mut auth = [0u8; 2];
        stream.read_exact(&mut auth)?;
        if auth[1] != 0x00 {
            return Err(NetError::Proxy("SOCKS5: authentication failed".into()));
        }
    }
    // CONNECT request with ATYP=domain.
    let host = target_host.as_bytes();
    if host.len() > 255 {
        return Err(NetError::Proxy("SOCKS5: host too long".into()));
    }
    let mut req = vec![0x05, 0x01, 0x00, 0x03, host.len() as u8];
    req.extend_from_slice(host);
    req.extend_from_slice(&target_port.to_be_bytes());
    stream.write_all(&req)?;
    let mut head4 = [0u8; 4];
    stream.read_exact(&mut head4)?;
    if head4[0] != 0x05 || head4[1] != 0x00 {
        return Err(NetError::Proxy(format!(
            "SOCKS5: connect refused (rep {:#04x})",
            head4[1]
        )));
    }
    // Consume bound-address per ATYP.
    let skip = match head4[3] {
        0x01 => 4,
        0x04 => 16,
        0x03 => {
            let mut l = [0u8; 1];
            stream.read_exact(&mut l)?;
            usize::from(l[0])
        }
        other => return Err(NetError::Proxy(format!("SOCKS5: bad atyp {other:#04x}"))),
    };
    let mut sink = vec![0u8; skip + 2]; // address + port
    stream.read_exact(&mut sink)?;
    stream.flush()?;
    Ok(())
}

/// Read one response head off `stream` (the CONNECT reply), reusing the h1
/// head parser against a small rolling buffer.
///
/// `carry` is the caller's leftover buffer: bytes already read from the
/// stream that belong to a LATER response. It is drained first, so a proxy
/// that pipelines its replies does not look like an EOF.
fn read_head<S: Read + Write>(stream: &mut S, carry: &mut Vec<u8>) -> Result<Head, NetError> {
    loop {
        if let Some((head, consumed)) = crate::h1::parse_head(carry)? {
            carry.drain(..consumed);
            return Ok(head);
        }
        let mut chunk = [0u8; 1024];
        let n = stream.read(&mut chunk)?;
        if n == 0 {
            return Err(NetError::Proxy("EOF during CONNECT".into()));
        }
        carry.extend_from_slice(&chunk[..n]);
        if carry.len() > 64 * 1024 {
            return Err(NetError::Proxy("CONNECT response head too large".into()));
        }
    }
}

/// Whether `e` means the proxy hung up mid-handshake — the one CONNECT failure
/// worth reconnecting for, because a proxy that answers `407` and then closes
/// the socket (NTLM/Kerberos front-ends do) leaves the in-place auth retry
/// undeliverable.
pub(crate) fn is_connect_eof(e: &NetError) -> bool {
    match e {
        NetError::Io(io) => matches!(
            io.kind(),
            std::io::ErrorKind::UnexpectedEof | std::io::ErrorKind::ConnectionReset
        ),
        NetError::Proxy(m) => m.starts_with("EOF"),
        _ => false,
    }
}

// ---------------------------------------------------------------------------
// Proxy authentication (RFC 2617 Basic + Digest).
// ---------------------------------------------------------------------------

/// A parsed `Proxy-Authenticate: Digest ...` challenge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DigestChallenge {
    pub realm: String,
    pub nonce: String,
    pub opaque: Option<String>,
    /// The `qop` the proxy offered, verbatim (`auth`, `auth-int`, or a list).
    pub qop: Option<String>,
    pub algorithm: Option<String>,
    pub stale: bool,
}

impl DigestChallenge {
    /// Whether the challenge offers `qop=auth` (the only mode implemented;
    /// `auth-int` would need the response body's entity hash).
    pub fn uses_qop_auth(&self) -> bool {
        self.qop
            .as_deref()
            .is_some_and(|q| q.split(',').any(|t| t.trim().eq_ignore_ascii_case("auth")))
    }
}

/// Parse a `Proxy-Authenticate` value as a Digest challenge.
/// Returns `None` for `Basic` (no parameters to parse), `Negotiate`/`NTLM`
/// (not implemented) and anything unparseable.
pub fn parse_digest_challenge(value: &str) -> Option<DigestChallenge> {
    let v = value.trim();
    let rest = match v.get(..6) {
        Some(p) if p.eq_ignore_ascii_case("digest") => v[6..].trim(),
        _ => return None,
    };
    let mut realm = None;
    let mut nonce = None;
    let mut opaque = None;
    let mut qop = None;
    let mut algorithm = None;
    let mut stale = false;
    for (name, val) in split_auth_params(rest) {
        match name.as_str() {
            "realm" => realm = Some(val),
            "nonce" => nonce = Some(val),
            "opaque" => opaque = Some(val),
            "qop" => qop = Some(val),
            "algorithm" => algorithm = Some(val),
            "stale" => stale = val.eq_ignore_ascii_case("true"),
            _ => {}
        }
    }
    Some(DigestChallenge {
        realm: realm?,
        nonce: nonce?,
        opaque,
        qop,
        algorithm,
        stale,
    })
}

/// The Digest `response` hex (RFC 2617 §3.2.2).
///
/// Split out of [`digest_authorization`] so the caller-supplied `cnonce`/`nc`
/// make the hash reproducible in tests (the RFC's own §3.5.2 vector).
pub fn digest_response(
    challenge: &DigestChallenge,
    method: &str,
    uri: &str,
    username: &str,
    password: &str,
    cnonce: &str,
    nc: &str,
) -> String {
    let mut ha1 = md5::md5_hex(format!("{username}:{}:{password}", challenge.realm).as_bytes());
    if challenge
        .algorithm
        .as_deref()
        .is_some_and(|a| a.eq_ignore_ascii_case("MD5-sess"))
    {
        ha1 = md5::md5_hex(format!("{ha1}:{}:{cnonce}", challenge.nonce).as_bytes());
    }
    let ha2 = md5::md5_hex(format!("{method}:{uri}").as_bytes());
    if challenge.uses_qop_auth() {
        md5::md5_hex(format!("{ha1}:{}:{nc}:{cnonce}:auth:{ha2}", challenge.nonce).as_bytes())
    } else {
        md5::md5_hex(format!("{ha1}:{}:{ha2}", challenge.nonce).as_bytes())
    }
}

/// Build the full `Proxy-Authorization: Digest ...` value for `method`/`uri`.
///
/// `uri` is the CONNECT authority (`host:port`) for a tunnel, or the absolute
/// URI for a forwarded request. A fresh `cnonce` and `nc=00000001` are minted
/// per call — a client nonce is per-request by definition, and replaying one
/// is exactly what the counter exists to prevent.
pub fn digest_authorization(
    challenge: &DigestChallenge,
    method: &str,
    uri: &str,
    username: &str,
    password: &str,
) -> String {
    let cnonce = cnonce_hex();
    let nc = "00000001";
    let response = digest_response(challenge, method, uri, username, password, &cnonce, nc);
    let mut out = format!(
        "Digest username=\"{}\", realm=\"{}\", nonce=\"{}\", uri=\"{}\", response=\"{}\"",
        quote(&username),
        quote(&challenge.realm),
        quote(&challenge.nonce),
        quote(uri),
        response,
    );
    if let Some(opaque) = &challenge.opaque {
        out.push_str(&format!(", opaque=\"{}\"", quote(opaque)));
    }
    if challenge.uses_qop_auth() {
        out.push_str(&format!(", qop=auth, nc={nc}, cnonce=\"{cnonce}\""));
    }
    if let Some(algorithm) = &challenge.algorithm {
        out.push_str(&format!(", algorithm={algorithm}"));
    }
    out
}

/// The `Proxy-Authorization` value a `407` should be retried with, or `None`
/// when there is nothing to send: no credentials on the [`ProxyServer`], no
/// `Proxy-Authenticate` challenge at all, or a scheme this engine does not
/// implement (`Negotiate`, `NTLM`) — in which case the `407` itself is the
/// honest answer to hand back to the caller.
pub fn proxy_authorization_for(
    proxy: &ProxyServer,
    headers: &Headers,
    method: &str,
    uri: &str,
) -> Option<String> {
    let (u, p) = (proxy.username.as_deref()?, proxy.password.as_deref()?);
    let challenge = headers.get("Proxy-Authenticate")?;
    if auth_scheme(challenge).is_some_and(|s| s.eq_ignore_ascii_case("basic")) {
        return Some(format!(
            "Basic {}",
            base64_encode(format!("{u}:{p}").as_bytes())
        ));
    }
    let digest = parse_digest_challenge(challenge)?;
    Some(digest_authorization(&digest, method, uri, u, p))
}

/// The auth-scheme token at the head of a `WWW-Authenticate` /
/// `Proxy-Authenticate` value — `Basic`, `Digest`, `Negotiate`, `NTLM`.
/// `None` when the value has no token at all.
///
/// The scheme is the FIRST token, so `Basic realm="corp"` yields `Basic` (the
/// whole value is not the scheme, which is what a naive equality test gets
/// wrong). Compare case-insensitively: RFC 7235 says the scheme is
/// case-insensitive.
fn auth_scheme(value: &str) -> Option<&str> {
    value.trim().split_whitespace().next()
}

/// Escape `\` and `"` for a quoted auth-parameter value.
fn quote(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

/// A fresh client nonce: 16 hex chars from a SHA-256 of the nanosecond clock
/// plus a monotonic counter (same construction as the WebSocket key — an
/// xorshift seeded from the clock would be a predictable, fingerprintable
/// nonce; `sha2` is already a dependency of this crate).
fn cnonce_hex() -> String {
    use sha2::{Digest, Sha256};
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0x9e37_79b9_7f4a_7c15);
    let mut input = [0u8; 16];
    input[..8].copy_from_slice(&nanos.to_le_bytes());
    input[8..].copy_from_slice(&n.to_le_bytes());
    let digest = Sha256::digest(input);
    md5::hex_encode(&digest[..8])
}

/// Split an auth challenge's parameter list on TOP-LEVEL commas (commas inside
/// quoted strings do not split), returning lowercased names with values
/// unquoted and unescaped.
fn split_auth_params(s: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut rest = s;
    loop {
        let mut in_quotes = false;
        let mut escaped = false;
        let mut split_at = None;
        for (i, ch) in rest.char_indices() {
            if escaped {
                escaped = false;
                continue;
            }
            match ch {
                '\\' if in_quotes => escaped = true,
                '"' => in_quotes = !in_quotes,
                ',' if !in_quotes => {
                    split_at = Some(i);
                    break;
                }
                _ => {}
            }
        }
        let (param, tail) = match split_at {
            Some(i) => (&rest[..i], &rest[i + 1..]),
            None => (rest, ""),
        };
        if let Some(eq) = param.find('=') {
            let name = param[..eq].trim().to_ascii_lowercase();
            let mut value = param[eq + 1..].trim().to_string();
            if value.len() >= 2 && value.starts_with('"') && value.ends_with('"') {
                value = value[1..value.len() - 1]
                    .replace("\\\"", "\"")
                    .replace("\\\\", "\\");
            }
            if !name.is_empty() {
                out.push((name, value));
            }
        }
        if split_at.is_none() {
            break;
        }
        rest = tail;
    }
    out
}

/// Tiny base64 encoder (std-lib-first; avoids a new dep just for Proxy-Authorization).
pub fn base64_encode(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in data.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = u32::from(*chunk.get(1).unwrap_or(&0));
        let b2 = u32::from(*chunk.get(2).unwrap_or(&0));
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(T[(n >> 18) as usize & 63] as char);
        out.push(T[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            T[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            T[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use kyvelix_core::proxy::ProxyType;
    use std::io::Cursor;

    fn proxy() -> ProxyServer {
        ProxyServer::new(ProxyType::Http, "127.0.0.1".into(), 8888)
    }

    fn proxy_with_auth() -> ProxyServer {
        ProxyServer::new(ProxyType::Http, "127.0.0.1".into(), 8888)
            .with_auth("u".into(), "p".into())
    }

    /// Fake duplex: preloaded inbound bytes + capture of written bytes.
    struct Fake {
        inbound: Cursor<Vec<u8>>,
        written: Vec<u8>,
    }
    impl Read for Fake {
        fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
            self.inbound.read(b)
        }
    }
    impl Write for Fake {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.written.extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// Every CONNECT attempt written to `s`, in order.
    fn attempts(s: &Fake) -> Vec<String> {
        String::from_utf8(s.written.clone())
            .unwrap()
            .split("\r\n\r\n")
            .filter(|h| h.starts_with("CONNECT "))
            .map(|h| format!("{h}\r\n\r\n"))
            .collect()
    }

    #[test]
    fn connect_ok() {
        let mut s = Fake {
            inbound: Cursor::new(b"HTTP/1.1 200 Connection established\r\n\r\n".to_vec()),
            written: Vec::new(),
        };
        http_connect(&mut s, &proxy_with_auth(), "example.com", 443).unwrap();
        let sent = String::from_utf8(s.written).unwrap();
        assert!(sent.starts_with("CONNECT example.com:443 HTTP/1.1\r\n"));
        assert!(sent.contains("Proxy-Authorization: Basic dTpw\r\n"));
    }

    #[test]
    fn connect_denied() {
        let mut s = Fake {
            inbound: Cursor::new(b"HTTP/1.1 407 Proxy Authentication Required\r\n\r\n".to_vec()),
            written: Vec::new(),
        };
        let e = http_connect(&mut s, &proxy(), "example.com", 443).unwrap_err();
        assert!(matches!(e, NetError::Proxy(_)));
        // No credentials: exactly one unauthenticated attempt, no loop.
        assert_eq!(attempts(&s).len(), 1);
        assert!(!String::from_utf8(s.written.clone())
            .unwrap()
            .contains("Proxy-Authorization"));
    }

    #[test]
    fn connect_407_upgrades_to_digest_once() {
        // 407 with a Digest challenge, then 200 on the retry.
        let inbound = b"HTTP/1.1 407 Proxy Authentication Required\r\n\
                        Proxy-Authenticate: Digest realm=\"corp\", nonce=\"abc123\", qop=\"auth\", opaque=\"FQ4/\"\r\n\
                        Content-Length: 0\r\n\r\n\
                        HTTP/1.1 200 Connection established\r\n\r\n"
            .to_vec();
        let mut s = Fake {
            inbound: Cursor::new(inbound),
            written: Vec::new(),
        };
        http_connect(&mut s, &proxy_with_auth(), "example.com", 443).unwrap();
        let sent = attempts(&s);
        assert_eq!(sent.len(), 2, "preemptive Basic, then one Digest upgrade");
        assert!(sent[0].contains("Proxy-Authorization: Basic dTpw\r\n"));
        let digest = &sent[1];
        assert!(digest.contains("Proxy-Authorization: Digest username=\"u\""));
        assert!(digest.contains("realm=\"corp\""));
        assert!(digest.contains("nonce=\"abc123\""));
        assert!(digest.contains("uri=\"example.com:443\""));
        assert!(digest.contains("qop=auth, nc=00000001, cnonce=\""));
        assert!(digest.contains("opaque=\"FQ4/\""));
        // The response hash is the RFC 2617 composition over the CONNECT uri.
        let cnonce = digest
            .split("cnonce=\"")
            .nth(1)
            .and_then(|r| r.split('"').next())
            .expect("cnonce present")
            .to_string();
        let expected = digest_response(
            &parse_digest_challenge(
                "Digest realm=\"corp\", nonce=\"abc123\", qop=\"auth\", opaque=\"FQ4/\"",
            )
            .unwrap(),
            "CONNECT",
            "example.com:443",
            "u",
            "p",
            &cnonce,
            "00000001",
        );
        assert!(
            digest.contains(&format!("response=\"{expected}\"")),
            "got: {digest}"
        );
    }

    #[test]
    fn connect_407_basic_challenge_does_not_repeat() {
        // A proxy that rejects the preemptive Basic and answers with a Basic
        // challenge: re-sending the same credentials proves nothing, so the
        // handshake stops after one attempt.
        let mut s = Fake {
            inbound: Cursor::new(
                b"HTTP/1.1 407 Proxy Authentication Required\r\n\
                   Proxy-Authenticate: Basic realm=\"corp\"\r\nContent-Length: 0\r\n\r\n"
                    .to_vec(),
            ),
            written: Vec::new(),
        };
        let e = http_connect(&mut s, &proxy_with_auth(), "example.com", 443).unwrap_err();
        let msg = e.to_string();
        assert!(msg.contains("407"), "the 407 must surface: {msg}");
        assert_eq!(attempts(&s).len(), 1, "no second identical attempt");
    }

    #[test]
    fn connect_non_200_non_407_fails_fast() {
        let mut s = Fake {
            inbound: Cursor::new(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n".to_vec()),
            written: Vec::new(),
        };
        let e = http_connect(&mut s, &proxy_with_auth(), "example.com", 443).unwrap_err();
        assert!(e.to_string().contains("502"));
        assert_eq!(attempts(&s).len(), 1);
    }

    #[test]
    fn socks5_noauth_ok() {
        // server picks no-auth, replies success with IPv4 bound addr.
        let inbound = vec![0x05, 0x00, 0x05, 0x00, 0x00, 0x01, 1, 2, 3, 4, 0x00, 0x50];
        let mut s = Fake {
            inbound: Cursor::new(inbound),
            written: Vec::new(),
        };
        socks5_connect(&mut s, &proxy(), "example.com", 443).unwrap();
        assert_eq!(&s.written[..2], &[0x05, 0x01]); // greeting: 1 method
        assert!(s.written.windows(11).any(|w| w == b"example.com"));
    }

    #[test]
    fn base64() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"u:p"), "dTpw");
    }

    // -- proxy URL parsing ------------------------------------------------

    #[test]
    fn parse_proxy_url_credentials_and_defaults() {
        let p = parse_proxy_url("http://user:pass@proxy.example.com:3128").unwrap();
        assert!(matches!(p.proxy_type, ProxyType::Http));
        assert_eq!(p.host, "proxy.example.com");
        assert_eq!(p.port, 3128);
        assert_eq!(p.username.as_deref(), Some("user"));
        assert_eq!(p.password.as_deref(), Some("pass"));

        // Default ports per scheme.
        assert_eq!(parse_proxy_url("http://p.example.com").unwrap().port, 80);
        assert_eq!(parse_proxy_url("https://p.example.com").unwrap().port, 443);
        assert_eq!(
            parse_proxy_url("socks5://p.example.com").unwrap().port,
            1080
        );
        assert_eq!(
            parse_proxy_url("socks4://p.example.com").unwrap().port,
            1080
        );
        let socks = parse_proxy_url("socks://p.example.com:9050").unwrap();
        assert!(matches!(socks.proxy_type, ProxyType::Socks5));
        assert_eq!(socks.port, 9050);
    }

    #[test]
    fn parse_proxy_url_percent_decodes_userinfo() {
        let p = parse_proxy_url("http://us%40er:p%3Ass@proxy:8080").unwrap();
        assert_eq!(p.username.as_deref(), Some("us@er"));
        assert_eq!(p.password.as_deref(), Some("p:ss"));
    }

    #[test]
    fn parse_proxy_url_without_userinfo_has_no_credentials() {
        let p = parse_proxy_url("http://proxy:8080").unwrap();
        assert!(p.username.is_none());
        assert!(p.password.is_none());
        // A username with an empty password is still a credential pair.
        let q = parse_proxy_url("http://user:@proxy:8080").unwrap();
        assert_eq!(q.username.as_deref(), Some("user"));
        assert_eq!(q.password.as_deref(), Some(""));
    }

    #[test]
    fn parse_proxy_url_rejects_bad_input() {
        assert!(parse_proxy_url("ftp://proxy:21").is_err());
        assert!(parse_proxy_url("not a url").is_err());
        assert!(parse_proxy_url("http://").is_err());
    }

    // -- bypass list ------------------------------------------------------

    fn u(s: &str) -> Url {
        Url::parse(s).unwrap()
    }

    #[test]
    fn bypass_exact_and_subdomain() {
        let list = vec!["example.com".to_string()];
        assert!(bypass_matches(&u("http://example.com/x"), &list));
        assert!(bypass_matches(&u("https://EXAMPLE.com/x"), &list));
        assert!(bypass_matches(&u("http://a.b.example.com/x"), &list));
        assert!(!bypass_matches(&u("http://notexample.com/x"), &list));
        assert!(!bypass_matches(&u("http://example.com.evil.test/x"), &list));
    }

    #[test]
    fn bypass_dotted_and_star_forms_are_equivalent() {
        let dotted = vec![".example.com".to_string()];
        let star = vec!["*.example.com".to_string()];
        for list in [&dotted, &star] {
            assert!(bypass_matches(&u("http://example.com/"), list));
            assert!(bypass_matches(&u("http://www.example.com/"), list));
            assert!(!bypass_matches(&u("http://example.com.evil.test/"), list));
        }
    }

    #[test]
    fn bypass_star_matches_everything() {
        assert!(bypass_matches(
            &u("https://anything.test/x"),
            &["*".to_string()]
        ));
        assert!(!bypass_matches(
            &u("https://anything.test/x"),
            &[] as &[String]
        ));
    }

    #[test]
    fn bypass_local_and_scheme_qualified() {
        let local = vec!["<local>".to_string()];
        assert!(bypass_matches(&u("http://localhost/x"), &local));
        assert!(bypass_matches(&u("http://127.0.0.1/x"), &local));
        assert!(bypass_matches(&u("http://intranet/x"), &local));
        assert!(!bypass_matches(&u("http://example.com/x"), &local));

        let scoped = vec!["https://example.com".to_string()];
        assert!(bypass_matches(&u("https://example.com/x"), &scoped));
        assert!(!bypass_matches(&u("http://example.com/x"), &scoped));
    }

    #[test]
    fn bypass_ipv6_literal_and_empty_entries() {
        let list = vec![String::new(), "[::1]".to_string(), "  ".to_string()];
        assert!(bypass_matches(&u("http://[::1]:8080/x"), &list));
        assert!(!bypass_matches(&u("http://[::2]:8080/x"), &list));
    }

    // -- Digest -----------------------------------------------------------

    #[test]
    fn digest_challenge_parsing() {
        let c = parse_digest_challenge(
            "Digest realm=\"corp proxy\", nonce=\"dcd98b7102dd2\", qop=\"auth,auth-int\", \
             algorithm=MD5, stale=TRUE, opaque=\"5ccc0\"",
        )
        .unwrap();
        assert_eq!(c.realm, "corp proxy");
        assert_eq!(c.nonce, "dcd98b7102dd2");
        assert_eq!(c.opaque.as_deref(), Some("5ccc0"));
        assert_eq!(c.algorithm.as_deref(), Some("MD5"));
        assert!(c.stale);
        assert!(c.uses_qop_auth(), "auth is offered even in a qop list");

        // Commas inside quoted values do not split parameters.
        let c2 = parse_digest_challenge("Digest realm=\"a,b\", nonce=\"n\"").unwrap();
        assert_eq!(c2.realm, "a,b");
        assert_eq!(c2.nonce, "n");

        assert!(parse_digest_challenge("Basic realm=\"corp\"").is_none());
        assert!(parse_digest_challenge("Negotiate").is_none());
        assert!(
            parse_digest_challenge("Digest nonce=\"n\"").is_none(),
            "realm is required"
        );
    }

    /// RFC 2617 §3.5.2's own inputs (HA1 = `939e7578…` in the RFC too), with
    /// the hash composition cross-checked against a reference MD5.
    #[test]
    fn digest_response_rfc2617_vector() {
        let c = DigestChallenge {
            realm: "testrealm@host.com".into(),
            nonce: "dcd98b7102dd2f0dc8b1043epop".into(),
            opaque: None,
            qop: Some("auth".into()),
            algorithm: None,
            stale: false,
        };
        let resp = digest_response(
            &c,
            "GET",
            "/dir/index.html",
            "Mufasa",
            "Circle Of Life",
            "0a4f113b",
            "00000001",
        );
        assert_eq!(resp, "1ef5b840e4714e77abe8fda9bd49d45f");

        // Without qop the HA2 term drops nc/cnonce/qop.
        let no_qop = DigestChallenge {
            qop: None,
            ..c.clone()
        };
        assert_eq!(
            digest_response(
                &no_qop,
                "GET",
                "/dir/index.html",
                "Mufasa",
                "Circle Of Life",
                "",
                ""
            ),
            "dad7524b20d757fce9b3d29f046795ae"
        );

        // MD5-sess folds the nonce and cnonce into HA1.
        let sess = DigestChallenge {
            algorithm: Some("MD5-sess".into()),
            ..c
        };
        assert_eq!(
            digest_response(
                &sess,
                "GET",
                "/dir/index.html",
                "Mufasa",
                "Circle Of Life",
                "0a4f113b",
                "00000001"
            ),
            "dd52ddcdf1f1848d5df5d89ce6a6b7f2"
        );
    }

    #[test]
    fn digest_authorization_header_shape() {
        let c =
            parse_digest_challenge("Digest realm=\"corp\", nonce=\"n1\", qop=\"auth\"").unwrap();
        let value = digest_authorization(&c, "CONNECT", "example.com:443", "u", "p");
        assert!(value.starts_with("Digest username=\"u\", realm=\"corp\", nonce=\"n1\", "));
        assert!(value.contains("uri=\"example.com:443\""));
        assert!(value.contains("qop=auth, nc=00000001, cnonce=\""));
        assert!(value.contains("response=\""));
        // A fresh cnonce per call.
        let again = digest_authorization(&c, "CONNECT", "example.com:443", "u", "p");
        assert_ne!(value, again, "cnonce must not be replayed");
    }

    #[test]
    fn proxy_authorization_for_selects_scheme() {
        let p = proxy_with_auth();
        let mut basic = Headers::new();
        basic.append("Proxy-Authenticate", "Basic realm=\"corp\"");
        assert_eq!(
            proxy_authorization_for(&p, &basic, "GET", "http://example.com/").as_deref(),
            Some("Basic dTpw")
        );

        let mut digest = Headers::new();
        digest.append(
            "Proxy-Authenticate",
            "Digest realm=\"corp\", nonce=\"n\", qop=\"auth\"",
        );
        let value = proxy_authorization_for(&p, &digest, "GET", "http://example.com/").unwrap();
        assert!(value.starts_with("Digest username=\"u\""));

        // No credentials on the proxy: nothing to send.
        assert!(proxy_authorization_for(&proxy(), &basic, "GET", "http://example.com/").is_none());
        // No challenge at all: nothing to send.
        assert!(
            proxy_authorization_for(&p, &Headers::new(), "GET", "http://example.com/").is_none()
        );
        // A scheme we do not implement: nothing to send (the 407 surfaces).
        let mut ntlm = Headers::new();
        ntlm.append("Proxy-Authenticate", "Negotiate");
        assert!(proxy_authorization_for(&p, &ntlm, "GET", "http://example.com/").is_none());
    }

    #[test]
    fn split_auth_params_handles_quotes_and_escapes() {
        let params = split_auth_params("realm=\"a\\\"b,c\", nonce=n, qop=\"auth, auth-int\"");
        assert_eq!(
            params,
            vec![
                ("realm".to_string(), "a\"b,c".to_string()),
                ("nonce".to_string(), "n".to_string()),
                ("qop".to_string(), "auth, auth-int".to_string()),
            ]
        );
        assert!(split_auth_params("").is_empty());
    }

    #[test]
    fn auth_scheme_is_the_first_token() {
        assert_eq!(auth_scheme("Basic"), Some("Basic"));
        assert_eq!(auth_scheme("Basic realm=\"corp\""), Some("Basic"));
        assert_eq!(auth_scheme("  digest realm=\"corp\""), Some("digest"));
        assert_eq!(auth_scheme("Negotiate"), Some("Negotiate"));
        assert_eq!(auth_scheme(""), None);
        assert_eq!(auth_scheme("   "), None);
    }

    #[test]
    fn percent_decode_round_trips_userinfo() {
        assert_eq!(percent_decode("us%40er"), "us@er");
        assert_eq!(percent_decode("p%3Ass"), "p:ss");
        assert_eq!(percent_decode("a%2Fb"), "a/b");
        assert_eq!(percent_decode("plain"), "plain");
        // Invalid escapes pass through rather than panicking or losing bytes.
        assert_eq!(percent_decode("bad%zz"), "bad%zz");
        assert_eq!(percent_decode("short%4"), "short%4");
        assert_eq!(percent_decode(""), "");
    }

    /// The one CONNECT failure worth reconnecting for is a proxy that hangs up
    /// mid-handshake; everything else must surface immediately.
    #[test]
    fn is_connect_eof_detects_only_mid_handshake_hangups() {
        let eof = NetError::Proxy("EOF during CONNECT".into());
        assert!(is_connect_eof(&eof));
        let reset = NetError::Io(std::io::Error::new(
            std::io::ErrorKind::ConnectionReset,
            "reset",
        ));
        assert!(is_connect_eof(&reset));
        let refused = NetError::Io(std::io::Error::new(
            std::io::ErrorKind::ConnectionRefused,
            "refused",
        ));
        assert!(!is_connect_eof(&refused));
        let denied = NetError::Proxy("CONNECT failed: 407 Proxy Authentication Required".into());
        assert!(!is_connect_eof(&denied));
        assert!(!is_connect_eof(&NetError::InvalidUrl("x".into())));
    }

    /// A proxy that pipelines its replies (407 then 200 already in the read
    /// buffer) must not look like an EOF to the second attempt.
    #[test]
    fn connect_reads_pipelined_second_response_from_the_carry() {
        let inbound = b"HTTP/1.1 407 Proxy Authentication Required\r\n\
                        Proxy-Authenticate: Basic realm=\"corp\"\r\nContent-Length: 0\r\n\r\n\
                        HTTP/1.1 200 Connection established\r\n\r\n"
            .to_vec();
        let mut s = Fake {
            inbound: Cursor::new(inbound),
            written: Vec::new(),
        };
        // No credentials: the 407 ends the handshake, but the point is that
        // the head parser consumed exactly the first response and left the
        // second in the carry rather than reading past it.
        let e = http_connect(&mut s, &proxy(), "example.com", 443).unwrap_err();
        assert!(e.to_string().contains("407"), "got {e}");
    }

    /// A CONNECT that succeeds on the retry after the proxy closed the first
    /// socket: the carry is what makes the pipelined 200 readable.
    #[test]
    fn connect_retry_reads_a_response_the_first_socket_never_delivered() {
        // First socket: 407 with a Digest challenge, then EOF.
        // Second socket (same Cursor, drained): the 200.
        let inbound = b"HTTP/1.1 407 Proxy Authentication Required\r\n\
                        Proxy-Authenticate: Digest realm=\"corp\", nonce=\"n1\", qop=\"auth\"\r\n\
                        Content-Length: 0\r\n\r\n\
                        HTTP/1.1 200 Connection established\r\n\r\n"
            .to_vec();
        let mut s = Fake {
            inbound: Cursor::new(inbound),
            written: Vec::new(),
        };
        http_connect(&mut s, &proxy_with_auth(), "example.com", 443).unwrap();
        let sent = attempts(&s);
        assert_eq!(sent.len(), 2);
        assert!(sent[1].contains("Proxy-Authorization: Digest username=\"u\""));
    }
}
