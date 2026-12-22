//! URL helpers layered over the workspace-pinned `url` crate (same version as `dom`).

use crate::error::NetError;
use url::Url;

/// Default port for the scheme, if well-known.
pub fn default_port(scheme: &str) -> Option<u16> {
    match scheme {
        "http" | "ws" => Some(80),
        "https" | "wss" => Some(443),
        _ => None,
    }
}

/// Effective connection port for a URL.
pub fn port(url: &Url) -> Result<u16, NetError> {
    if let Some(p) = url.port() {
        return Ok(p);
    }
    default_port(url.scheme()).ok_or_else(|| NetError::UnsupportedScheme(url.scheme().to_string()))
}

/// Host string or error (h1 requires a host).
pub fn host(url: &Url) -> Result<String, NetError> {
    url.host_str()
        .map(str::to_string)
        .ok_or_else(|| NetError::InvalidUrl(format!("no host in {url}")))
}

/// Whether the scheme is TLS-wrapped.
pub fn is_secure(url: &Url) -> bool {
    matches!(url.scheme(), "https" | "wss")
}

/// `GET /path?query HTTP/1.1` target: path plus query, `/` when empty.
pub fn request_target(url: &Url) -> String {
    let mut t = if url.path().is_empty() {
        "/".to_string()
    } else {
        url.path().to_string()
    };
    if let Some(q) = url.query() {
        t.push('?');
        t.push_str(q);
    }
    t
}

/// `GET http://host:port/path?query HTTP/1.1` target: the absolute URI
/// (RFC 9110 §7.1 absolute-form), used when a plaintext request is forwarded
/// through an HTTP proxy so the proxy can resolve the origin itself.
///
/// `Url::as_str()` is already the normalized absolute URI (it re-adds the
/// empty path as `/` and keeps the query), which is exactly the form a proxy
/// expects — no hand-rolled reassembly that could disagree with the parser.
pub fn absolute_form(url: &Url) -> String {
    url.as_str().to_string()
}

/// Cache-key origin triple: `(scheme, host, effective-port)`.
pub fn origin_key(url: &Url) -> Result<(String, String, u16), NetError> {
    Ok((
        url.scheme().to_ascii_lowercase(),
        host(url)?.to_ascii_lowercase(),
        port(url)?,
    ))
}

/// `Host` header value, including port only when non-default.
pub fn host_header(url: &Url) -> Result<String, NetError> {
    let h = host(url)?;
    let p = port(url)?;
    Ok(if Some(p) == default_port(url.scheme()) {
        h
    } else {
        format!("{h}:{p}")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_and_host_header() {
        let u = Url::parse("https://example.com:8443/a/b?x=1").unwrap();
        assert_eq!(request_target(&u), "/a/b?x=1");
        assert_eq!(host_header(&u).unwrap(), "example.com:8443");
        assert_eq!(port(&u).unwrap(), 8443);
        assert!(is_secure(&u));

        let u2 = Url::parse("http://example.com").unwrap();
        assert_eq!(request_target(&u2), "/");
        assert_eq!(host_header(&u2).unwrap(), "example.com");
        assert_eq!(port(&u2).unwrap(), 80);
        assert!(!is_secure(&u2));
    }

    #[test]
    fn origin_key_lowercases() {
        let u = Url::parse("HTTP://EXAMPLE.COM/x").unwrap();
        assert_eq!(
            origin_key(&u).unwrap(),
            ("http".into(), "example.com".into(), 80)
        );
    }
}
