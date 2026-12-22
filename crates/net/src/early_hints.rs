//! Interim (1xx) responses — Early Hints (RFC 8297) and friends.
//!
//! RFC 9110 §15.2 lets a server send any number of *informational* (1xx)
//! responses before the final one. The one that matters to a browser is
//! **103 Early Hints** (RFC 8297): it carries `Link` headers
//! (`rel=preload`, `rel=preconnect`, …) that let the engine start fetching
//! subresources before the final response — and its headers — even exist.
//!
//! Both wire paths surface those interim responses the same way:
//!
//! * HTTP/2 — a HEADERS frame on the request stream whose `:status` is 1xx
//!   ([`crate::h2::H2Conn::take_early_hints`]);
//! * HTTP/1.1 — an `HTTP/1.1 103 …` head before the final head
//!   ([`crate::h1::H1Conn::take_early_hints`]).
//!
//! An interim response is NEVER the answer to the request: its headers are
//! kept out of the final [`crate::h1::Response`], and the reader keeps going
//! until the final head arrives.

use crate::headers::Headers;

/// Upper bound on the interim responses one connection records. A compliant
/// server sends a handful (usually one or two 103s); a peer that streams more
/// than this is broken, and dropping the extras keeps a long-lived connection
/// from accumulating unbounded state.
pub const MAX_EARLY_HINTS_PER_CONN: usize = 64;

/// Upper bound on the interim responses recorded for a single request stream.
pub const MAX_EARLY_HINTS_PER_STREAM: usize = 16;

/// One interim (1xx) response the peer sent before the final one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EarlyHint {
    /// The interim status code: `103` (Early Hints), `100` (Continue), …
    pub status: u16,
    /// Every header field of the interim response. On HTTP/2 the pseudo-headers
    /// (`:status`) are dropped; everything else is preserved verbatim.
    pub headers: Headers,
    /// The `Link` fields of the interim response, parsed (RFC 8288 §3 shape).
    pub links: Vec<LinkHint>,
}

impl EarlyHint {
    /// Build the record for one interim head: keep its headers and parse the
    /// `Link` fields into [`LinkHint`]s.
    pub fn from_headers(status: u16, headers: Headers) -> Self {
        let mut links = Vec::new();
        for value in headers.get_all("Link") {
            links.extend(parse_link_header(value));
        }
        Self {
            status,
            headers,
            links,
        }
    }

    /// The `rel=preload` links — the subresources the server wants fetched now.
    pub fn preloads(&self) -> impl Iterator<Item = &LinkHint> {
        self.links.iter().filter(|l| l.is_preload())
    }

    /// The `rel=preconnect` links — origins the server wants warmed up now.
    pub fn preconnects(&self) -> impl Iterator<Item = &LinkHint> {
        self.links.iter().filter(|l| l.is_preconnect())
    }
}

/// One `Link` field value: the URI-reference target plus the parameters a
/// browser acts on (RFC 8288 §3, as used by RFC 8297 §3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkHint {
    /// The URI-reference between the angle brackets, verbatim.
    pub target: String,
    /// The `rel` parameter, lowercased. May hold several space-separated
    /// relation types (`preload preconnect`); use [`LinkHint::is_preload`] &co
    /// rather than comparing the whole string.
    pub rel: String,
    /// The `as` parameter (the fetch destination), lowercased, when present.
    pub as_dest: Option<String>,
    /// The `crossorigin` parameter, lowercased, when present. A valueless
    /// `crossorigin` is the boolean form and means `anonymous`.
    pub crossorigin: Option<String>,
}

impl LinkHint {
    /// `rel` contains the `preload` relation type.
    pub fn is_preload(&self) -> bool {
        self.rel.split(' ').any(|r| r == "preload")
    }

    /// `rel` contains the `preconnect` relation type.
    pub fn is_preconnect(&self) -> bool {
        self.rel.split(' ').any(|r| r == "preconnect")
    }

    /// `rel` contains the `modulepreload` relation type.
    pub fn is_modulepreload(&self) -> bool {
        self.rel.split(' ').any(|r| r == "modulepreload")
    }

    /// `rel` contains the `dns-prefetch` relation type.
    pub fn is_dns_prefetch(&self) -> bool {
        self.rel.split(' ').any(|r| r == "dns-prefetch")
    }
}

/// True for an interim (informational, 1xx) response status — never a final
/// response (RFC 9110 §15.2). `101` is the one 1xx a client acts on itself
/// (protocol upgrade), so the wire paths special-case it before calling this.
pub fn is_interim(status: u16) -> bool {
    (100..200).contains(&status)
}

/// Parse one `Link` header field value into its link targets.
///
/// The grammar is RFC 8288 §3 as browsers implement it:
/// `Link = #Link-value`, `Link-value = "<" URI-Reference ">" *( ";" link-param )`.
/// A field value may carry several comma-separated links; a comma inside the
/// angle brackets or inside a quoted parameter value does NOT separate links.
/// Malformed segments (no `<…>` target) are skipped, not fatal — one bad link
/// must not lose the good ones around it.
pub fn parse_link_header(value: &str) -> Vec<LinkHint> {
    let mut out = Vec::new();
    for segment in split_link_list(value) {
        let seg = segment.trim();
        let Some(rest) = seg.strip_prefix('<') else {
            continue;
        };
        let Some(close) = rest.find('>') else {
            continue;
        };
        let target = rest[..close].trim().to_string();
        if target.is_empty() {
            continue;
        }
        let mut rel = String::new();
        let mut as_dest = None;
        let mut crossorigin = None;
        for param in rest[close + 1..].split(';') {
            let param = param.trim();
            if param.is_empty() {
                continue;
            }
            let (name, raw) = match param.split_once('=') {
                Some((n, v)) => (n.trim(), Some(unquote(v.trim()))),
                None => (param, None),
            };
            match name.to_ascii_lowercase().as_str() {
                // `rel` may list several relation types; keep them lowercased.
                "rel" => rel = raw.unwrap_or_default().to_ascii_lowercase(),
                "as" => as_dest = raw.map(|v| v.to_ascii_lowercase()),
                // A valueless `crossorigin` is the boolean form → anonymous.
                "crossorigin" => {
                    crossorigin = Some(
                        raw.map(|v| v.to_ascii_lowercase())
                            .unwrap_or_else(|| "anonymous".into()),
                    )
                }
                _ => {}
            }
        }
        out.push(LinkHint {
            target,
            rel,
            as_dest,
            crossorigin,
        });
    }
    out
}

/// Split a `Link` field value on the commas that separate links — the ones
/// outside `<…>` and outside a quoted-string parameter value.
fn split_link_list(value: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut quoted = false;
    let mut angle = false;
    let mut start = 0usize;
    let mut chars = value.char_indices();
    while let Some((i, c)) = chars.next() {
        match c {
            // A backslash inside a quoted string escapes the next character.
            '\\' if quoted => {
                chars.next();
            }
            '"' => quoted = !quoted,
            '<' if !quoted => angle = true,
            '>' if !quoted => angle = false,
            ',' if !quoted && !angle => {
                out.push(&value[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    out.push(&value[start..]);
    out
}

/// Strip one layer of surrounding double quotes, honouring backslash escapes
/// (`"a\"b"` → `a"b`). An unquoted value is returned verbatim.
fn unquote(value: &str) -> String {
    if value.len() < 2 || !value.starts_with('"') || !value.ends_with('"') {
        return value.to_string();
    }
    let inner = &value[1..value.len() - 1];
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            if let Some(next) = chars.next() {
                out.push(next);
            }
        } else {
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(pairs: &[(&str, &str)]) -> Headers {
        let mut h = Headers::new();
        for (n, v) in pairs {
            h.append(*n, *v);
        }
        h
    }

    #[test]
    fn single_preload_link() {
        let links = parse_link_header("</style.css>; rel=preload; as=style");
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].target, "/style.css");
        assert_eq!(links[0].rel, "preload");
        assert_eq!(links[0].as_dest.as_deref(), Some("style"));
        assert!(links[0].is_preload());
        assert!(!links[0].is_preconnect());
    }

    #[test]
    fn comma_separated_links() {
        let links =
            parse_link_header("</a.css>; rel=preload; as=style, </b.js>; rel=preload; as=script");
        assert_eq!(links.len(), 2);
        assert_eq!(links[0].target, "/a.css");
        assert_eq!(links[0].as_dest.as_deref(), Some("style"));
        assert_eq!(links[1].target, "/b.js");
        assert_eq!(links[1].as_dest.as_deref(), Some("script"));
    }

    #[test]
    fn absolute_and_quoted_targets() {
        // A comma inside the angle brackets belongs to the URI, not the list.
        let links = parse_link_header("<https://ex.com/a,b.css>; rel=preload");
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].target, "https://ex.com/a,b.css");
        // Quoted parameter values are unquoted.
        let links = parse_link_header("</a.css>; rel=\"preload\"; as=\"style\"");
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].rel, "preload");
        assert_eq!(links[0].as_dest.as_deref(), Some("style"));
        // A comma inside a quoted value does not split either.
        let links = parse_link_header("</a.css>; rel=preload; title=\"a, b\"");
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].target, "/a.css");
    }

    #[test]
    fn multiple_rel_tokens_and_crossorigin_forms() {
        let links = parse_link_header("</a>; rel=\"preload preconnect\"; crossorigin");
        assert_eq!(links.len(), 1);
        assert!(links[0].is_preload());
        assert!(links[0].is_preconnect());
        assert_eq!(links[0].crossorigin.as_deref(), Some("anonymous"));
        let links = parse_link_header("</a>; rel=preload; crossorigin=use-credentials");
        assert_eq!(links[0].crossorigin.as_deref(), Some("use-credentials"));
        let links = parse_link_header("</a>; rel=modulepreload");
        assert!(links[0].is_modulepreload());
        let links = parse_link_header("</a>; rel=dns-prefetch");
        assert!(links[0].is_dns_prefetch());
    }

    #[test]
    fn malformed_segments_skipped_not_fatal() {
        // No angle brackets at all.
        assert!(parse_link_header("preload").is_empty());
        // Unterminated target.
        assert!(parse_link_header("</a.css; rel=preload").is_empty());
        // Empty target.
        assert!(parse_link_header("<>; rel=preload").is_empty());
        // One bad segment does not lose the good one after it.
        let links = parse_link_header("garbage, </a.css>; rel=preload");
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].target, "/a.css");
        // An empty field value yields nothing.
        assert!(parse_link_header("").is_empty());
        assert!(parse_link_header("   ").is_empty());
    }

    #[test]
    fn early_hint_from_headers_collects_every_link_field() {
        let hint = EarlyHint::from_headers(
            103,
            headers(&[
                ("link", "</a.css>; rel=preload; as=style"),
                (
                    "link",
                    "</b.js>; rel=preload; as=script, </c>; rel=preconnect",
                ),
                ("content-type", "text/html"),
            ]),
        );
        assert_eq!(hint.status, 103);
        assert_eq!(hint.links.len(), 3);
        assert_eq!(hint.preloads().count(), 2);
        assert_eq!(hint.preconnects().count(), 1);
        // The interim headers stay available verbatim.
        assert_eq!(hint.headers.get("content-type"), Some("text/html"));
        // Link lookup is case-insensitive, like every header name.
        let hint = EarlyHint::from_headers(103, headers(&[("LINK", "</a>; rel=preload")]));
        assert_eq!(hint.links.len(), 1);
    }

    #[test]
    fn is_interim_covers_1xx_only() {
        assert!(is_interim(100));
        assert!(is_interim(103));
        assert!(is_interim(199));
        // 101 is 1xx as well; the wire paths special-case the protocol upgrade
        // before consulting this, so it is fine that it reports true here.
        assert!(is_interim(101));
        assert!(!is_interim(200));
        assert!(!is_interim(0));
        assert!(!is_interim(301));
        assert!(!is_interim(500));
    }
}
