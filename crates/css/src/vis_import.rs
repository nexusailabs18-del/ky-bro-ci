//! KYVELIX-W467A: `@import` extraction for the visibility scan.
//!
//! Parses `@import <url> [layer|layer(name)]? [supports(...)]? <media>?;`
//! and resolves the URL against the scan's base URL. Never fetches anything.

use crate::scrape::{VisImport, VisScanOptions};
use crate::vis_media::media_list_matches;

#[inline]
fn eq_ic(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
}

#[inline]
fn starts_with_ic(s: &str, prefix: &str) -> bool {
    s.len() >= prefix.len() && s.as_bytes()[..prefix.len()].eq_ignore_ascii_case(prefix.as_bytes())
}

fn starts_with_word_ic(s: &str, w: &str) -> bool {
    s.len() >= w.len()
        && s.as_bytes()[..w.len()].eq_ignore_ascii_case(w.as_bytes())
        && s[w.len()..]
            .chars()
            .next()
            .map_or(true, |c| c.is_whitespace() || c == '(')
}

fn skip_ws_comments(b: &[u8], mut i: usize) -> usize {
    let n = b.len();
    loop {
        while i < n && b[i].is_ascii_whitespace() {
            i += 1;
        }
        if i + 1 < n && b[i] == b'/' && b[i + 1] == b'*' {
            i += 2;
            while i + 1 < n && !(b[i] == b'*' && b[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(n);
        } else {
            return i;
        }
    }
}

/// Parse an `@import` statement prelude (without the trailing `;`).
pub(crate) fn parse_vis_import<'a>(
    prelude: &'a str,
    opts: &VisScanOptions<'_>,
) -> Option<VisImport<'a>> {
    let b = prelude.as_bytes();
    if b.is_empty() || b[0] != b'@' {
        return None;
    }
    let mut i = 1usize;
    while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'-' || b[i] == b'_') {
        i += 1;
    }
    if !eq_ic(&prelude[1..i], "import") {
        return None;
    }
    let rest = &prelude[i..];
    let rb = rest.as_bytes();
    let n = rb.len();
    let mut p = skip_ws_comments(rb, 0);
    if p >= n {
        return None;
    }
    // URL: quoted string, url(...), or bare token.
    let (url, mut p) = if rb[p] == b'"' || rb[p] == b'\'' {
        let q = rb[p];
        p += 1;
        let start = p;
        while p < n && rb[p] != q {
            if rb[p] == b'\\' {
                p += 2;
            } else {
                p += 1;
            }
        }
        let u = &rest[start..p.min(n)];
        if p < n {
            p += 1;
        }
        (u, p)
    } else if starts_with_ic(&rest[p..], "url(") {
        p += 4;
        let start = p;
        let mut q = 0u8;
        while p < n {
            let c = rb[p];
            if q != 0 {
                if c == b'\\' {
                    p += 2;
                    continue;
                }
                if c == q {
                    q = 0;
                }
                p += 1;
                continue;
            }
            match c {
                b'"' | b'\'' => {
                    q = c;
                    p += 1;
                }
                b'\\' => p += 2,
                b')' => break,
                _ => p += 1,
            }
        }
        let mut inner = rest[start..p.min(n)].trim();
        if inner.len() >= 2
            && ((inner.starts_with('"') && inner.ends_with('"'))
                || (inner.starts_with('\'') && inner.ends_with('\'')))
        {
            inner = &inner[1..inner.len() - 1];
        }
        if p < n {
            p += 1;
        }
        (inner, p)
    } else {
        let start = p;
        while p < n && !rb[p].is_ascii_whitespace() && rb[p] != b';' {
            p += 1;
        }
        (&rest[start..p], p)
    };
    let url = url.trim();
    if url.is_empty() {
        return None;
    }
    // Optional layer / supports conditions, then the media query list.
    let mut layer: Option<&str> = None;
    let mut supports: Option<&str> = None;
    loop {
        p = skip_ws_comments(rb, p);
        if p >= n {
            break;
        }
        let tail = &rest[p..];
        if starts_with_word_ic(tail, "layer") {
            let after = &tail[5..];
            let ab = after.as_bytes();
            let mut k = 0usize;
            while k < ab.len() && ab[k].is_ascii_whitespace() {
                k += 1;
            }
            if k < ab.len() && ab[k] == b'(' {
                let mut d = 1usize;
                let mut j = k + 1;
                while j < ab.len() && d > 0 {
                    match ab[j] {
                        b'(' => {
                            d += 1;
                            j += 1;
                        }
                        b')' => {
                            d -= 1;
                            j += 1;
                        }
                        _ => j += 1,
                    }
                }
                let inner = after[k + 1..j.saturating_sub(1).min(ab.len())].trim();
                layer = Some(inner);
                p += 5 + j;
            } else {
                layer = Some("");
                p += 5;
            }
            continue;
        }
        if starts_with_ic(tail, "supports(") {
            let after = &tail[9..];
            let ab = after.as_bytes();
            let mut d = 1usize;
            let mut j = 0usize;
            while j < ab.len() && d > 0 {
                match ab[j] {
                    b'(' => {
                        d += 1;
                        j += 1;
                    }
                    b')' => {
                        d -= 1;
                        j += 1;
                    }
                    _ => j += 1,
                }
            }
            let inner = after[..j.saturating_sub(1).min(ab.len())].trim();
            supports = Some(inner);
            p += 9 + j;
            continue;
        }
        break;
    }
    let media = rest[p..].trim();
    let media_matches = media_list_matches(media, opts);
    let resolved = resolve_import_url(opts.base_url, url);
    Some(VisImport {
        url,
        resolved,
        media,
        layer,
        supports,
        media_matches,
    })
}

fn has_scheme(s: &str) -> bool {
    let b = s.as_bytes();
    if b.is_empty() || !b[0].is_ascii_alphabetic() {
        return false;
    }
    let mut i = 1usize;
    while i < b.len() {
        let c = b[i];
        if c == b':' {
            return true;
        }
        if !(c.is_ascii_alphanumeric() || c == b'+' || c == b'-' || c == b'.') {
            return false;
        }
        i += 1;
    }
    false
}

fn base_scheme(base: &str) -> Option<&str> {
    let idx = base.find("://")?;
    Some(&base[..idx])
}

fn normalize_path(path: &str) -> String {
    let (p, suffix) = match path.find(|c| c == '?' || c == '#') {
        Some(i) => (&path[..i], &path[i..]),
        None => (path, ""),
    };
    let absolute = p.starts_with('/');
    let mut segs: Vec<&str> = Vec::new();
    for seg in p.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                segs.pop();
            }
            s => segs.push(s),
        }
    }
    let mut out = String::with_capacity(p.len() + suffix.len() + 1);
    if absolute {
        out.push('/');
    }
    for (i, s) in segs.iter().enumerate() {
        if i > 0 {
            out.push('/');
        }
        out.push_str(s);
    }
    out.push_str(suffix);
    out
}

/// Resolve an `@import` URL against `base` (RFC 3986 subset: absolute URLs,
/// protocol-relative, root-relative, relative with `.`/`..` normalization).
pub(crate) fn resolve_import_url(base: Option<&str>, url: &str) -> String {
    let url = url.trim();
    if url.is_empty() {
        return String::new();
    }
    if has_scheme(url) {
        return url.to_string();
    }
    if let Some(rest) = url.strip_prefix("//") {
        if let Some(base) = base {
            if let Some(scheme) = base_scheme(base.trim()) {
                return format!("{scheme}://{rest}");
            }
        }
        return url.to_string();
    }
    let Some(base) = base else {
        return url.to_string();
    };
    let base = base.trim();
    if base.is_empty() {
        return url.to_string();
    }
    let base_no_frag = base.split('#').next().unwrap_or(base);
    let base_no_query = base_no_frag.split('?').next().unwrap_or(base_no_frag);
    if let Some(scheme_end) = base_no_query.find("://") {
        let after = &base_no_query[scheme_end + 3..];
        let origin_end = after
            .find('/')
            .map(|i| scheme_end + 3 + i)
            .unwrap_or(base_no_query.len());
        let origin = &base_no_query[..origin_end];
        let base_path = &base_no_query[origin_end..];
        if url.starts_with('/') {
            return format!("{origin}{}", normalize_path(url));
        }
        if url.starts_with('?') || url.starts_with('#') {
            return format!("{origin}{base_path}{url}");
        }
        let dir = match base_path.rfind('/') {
            Some(i) => &base_path[..=i],
            None => "/",
        };
        let joined = format!("{dir}{url}");
        return format!("{origin}{}", normalize_path(&joined));
    }
    if url.starts_with('/') {
        return normalize_path(url);
    }
    let dir = match base_no_query.rfind('/') {
        Some(i) => &base_no_query[..=i],
        None => "",
    };
    normalize_path(&format!("{dir}{url}"))
}
