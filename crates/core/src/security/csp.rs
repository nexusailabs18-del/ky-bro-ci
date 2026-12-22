use std::collections::HashMap;
use thiserror::Error;
use url::Url;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CspDirective {
    DefaultSrc(Vec<String>),
    ScriptSrc(Vec<String>),
    StyleSrc(Vec<String>),
    ImgSrc(Vec<String>),
    ConnectSrc(Vec<String>),
    FontSrc(Vec<String>),
    ObjectSrc(Vec<String>),
    MediaSrc(Vec<String>),
    FrameSrc(Vec<String>),
    ChildSrc(Vec<String>),
    WorkerSrc(Vec<String>),
    ManifestSrc(Vec<String>),
    PrefetchSrc(Vec<String>),
    NavigateTo(Vec<String>),
    FormAction(Vec<String>),
    BaseUri(Vec<String>),
    PluginTypes(Vec<String>),
    Sandbox(Vec<String>),
    ReportUri(String),
    ReportTo(String),
    UpgradeInsecureRequests,
    BlockAllMixedContent,
    RequireTrustedTypesFor(String),
    TrustedTypes(Vec<String>),
    ScriptSrcElem(Vec<String>),
    ScriptSrcAttr(Vec<String>),
    StyleSrcElem(Vec<String>),
    StyleSrcAttr(Vec<String>),
}

#[derive(Debug, Clone)]
pub struct CspPolicy {
    pub directives: HashMap<String, CspDirective>,
    pub report_only: bool,
    pub nonce: Option<String>,
    pub hash_algorithms: Vec<String>,
}

impl CspPolicy {
    pub fn new() -> Self {
        Self {
            directives: HashMap::new(),
            report_only: false,
            nonce: None,
            hash_algorithms: vec!["sha256".to_string(), "sha384".to_string(), "sha512".to_string()],
        }
    }

    pub fn parse(header: &str) -> Result<Self, CspError> {
        let mut policy = Self::new();
        for directive in header.split(';') {
            let directive = directive.trim();
            if directive.is_empty() {
                continue;
            }
            let parts: Vec<&str> = directive.splitn(2, ' ').collect();
            let name = parts[0].to_lowercase();
            let value = parts.get(1).map(|s| s.trim()).unwrap_or("");

            match name.as_str() {
                "default-src" => policy.directives.insert(name, CspDirective::DefaultSrc(value.split_whitespace().map(|s| s.to_string()).collect())),
                "script-src" => policy.directives.insert(name, CspDirective::ScriptSrc(value.split_whitespace().map(|s| s.to_string()).collect())),
                "style-src" => policy.directives.insert(name, CspDirective::StyleSrc(value.split_whitespace().map(|s| s.to_string()).collect())),
                "img-src" => policy.directives.insert(name, CspDirective::ImgSrc(value.split_whitespace().map(|s| s.to_string()).collect())),
                "connect-src" => policy.directives.insert(name, CspDirective::ConnectSrc(value.split_whitespace().map(|s| s.to_string()).collect())),
                "font-src" => policy.directives.insert(name, CspDirective::FontSrc(value.split_whitespace().map(|s| s.to_string()).collect())),
                "object-src" => policy.directives.insert(name, CspDirective::ObjectSrc(value.split_whitespace().map(|s| s.to_string()).collect())),
                "media-src" => policy.directives.insert(name, CspDirective::MediaSrc(value.split_whitespace().map(|s| s.to_string()).collect())),
                "frame-src" => policy.directives.insert(name, CspDirective::FrameSrc(value.split_whitespace().map(|s| s.to_string()).collect())),
                "child-src" => policy.directives.insert(name, CspDirective::ChildSrc(value.split_whitespace().map(|s| s.to_string()).collect())),
                "worker-src" => policy.directives.insert(name, CspDirective::WorkerSrc(value.split_whitespace().map(|s| s.to_string()).collect())),
                "manifest-src" => policy.directives.insert(name, CspDirective::ManifestSrc(value.split_whitespace().map(|s| s.to_string()).collect())),
                "prefetch-src" => policy.directives.insert(name, CspDirective::PrefetchSrc(value.split_whitespace().map(|s| s.to_string()).collect())),
                "navigate-to" => policy.directives.insert(name, CspDirective::NavigateTo(value.split_whitespace().map(|s| s.to_string()).collect())),
                "form-action" => policy.directives.insert(name, CspDirective::FormAction(value.split_whitespace().map(|s| s.to_string()).collect())),
                "base-uri" => policy.directives.insert(name, CspDirective::BaseUri(value.split_whitespace().map(|s| s.to_string()).collect())),
                "plugin-types" => policy.directives.insert(name, CspDirective::PluginTypes(value.split_whitespace().map(|s| s.to_string()).collect())),
                "sandbox" => policy.directives.insert(name, CspDirective::Sandbox(value.split_whitespace().map(|s| s.to_string()).collect())),
                "report-uri" => policy.directives.insert(name, CspDirective::ReportUri(value.to_string())),
                "report-to" => policy.directives.insert(name, CspDirective::ReportTo(value.to_string())),
                "upgrade-insecure-requests" => policy.directives.insert(name, CspDirective::UpgradeInsecureRequests),
                "block-all-mixed-content" => policy.directives.insert(name, CspDirective::BlockAllMixedContent),
                "require-trusted-types-for" => policy.directives.insert(name, CspDirective::RequireTrustedTypesFor(value.to_string())),
                "trusted-types" => policy.directives.insert(name, CspDirective::TrustedTypes(value.split_whitespace().map(|s| s.to_string()).collect())),
                "script-src-elem" => policy.directives.insert(name, CspDirective::ScriptSrcElem(value.split_whitespace().map(|s| s.to_string()).collect())),
                "script-src-attr" => policy.directives.insert(name, CspDirective::ScriptSrcAttr(value.split_whitespace().map(|s| s.to_string()).collect())),
                "style-src-elem" => policy.directives.insert(name, CspDirective::StyleSrcElem(value.split_whitespace().map(|s| s.to_string()).collect())),
                "style-src-attr" => policy.directives.insert(name, CspDirective::StyleSrcAttr(value.split_whitespace().map(|s| s.to_string()).collect())),
                _ => continue,
            };
        }
        Ok(policy)
    }

    pub fn check_script(&self, url: &Url, nonce: Option<&str>, hash: Option<&str>) -> Result<(), CspViolation> {
        if let Some(CspDirective::ScriptSrc(sources)) = self.directives.get("script-src") {
            if self.matches_source(url, nonce, hash, sources) {
                return Ok(());
            }
        }
        if let Some(CspDirective::DefaultSrc(sources)) = self.directives.get("default-src") {
            if self.matches_source(url, nonce, hash, sources) {
                return Ok(());
            }
        }
        Err(CspViolation {
            directive: "script-src".to_string(),
            blocked_url: url.to_string(),
            message: "Script blocked by CSP".to_string(),
        })
    }

    fn matches_source(&self, url: &Url, nonce: Option<&str>, hash: Option<&str>, sources: &[String]) -> bool {
        for source in sources {
            match source.as_str() {
                "'self'" => {
                    if url.scheme() == "https" || url.scheme() == "http" {
                        return true;
                    }
                }
                "'unsafe-inline'" => return true,
                "'unsafe-eval'" => return true,
                "'strict-dynamic'" => return true,
                s if s.starts_with("'nonce-") => {
                    if let Some(n) = nonce {
                        if s == format!("'nonce-{}'", n) {
                            return true;
                        }
                    }
                }
                s if s.starts_with("'sha256-") || s.starts_with("'sha384-") || s.starts_with("'sha512-") => {
                    if let Some(h) = hash {
                        if s == format!("'{}'", h) {
                            return true;
                        }
                    }
                }
                s if s.starts_with("https:") || s.starts_with("http:") || s.starts_with("data:") || s.starts_with("blob:") => {
                    if url.as_str().starts_with(s) {
                        return true;
                    }
                }
                s if s.contains('*') => {
                    if wildcard_match(s, url.as_str()) {
                        return true;
                    }
                }
                _ => {}
            }
        }
        false
    }
}

/// Simple glob-style wildcard matching: `*` matches any sequence (including empty).
fn wildcard_match(pattern: &str, text: &str) -> bool {
    let mut p = pattern.chars().peekable();
    let mut t = text.chars().peekable();

    fn inner(p: &mut std::iter::Peekable<std::str::Chars>, t: &mut std::iter::Peekable<std::str::Chars>) -> bool {
        loop {
            match p.next() {
                Some('*') => {
                    // Skip consecutive '*'
                    while p.peek() == Some(&'*') {
                        p.next();
                    }
                    if p.peek().is_none() {
                        return true; // trailing '*' matches everything
                    }
                    // Try to match remainder at each position
                    let mut t_clone = t.clone();
                    loop {
                        let mut p_clone = p.clone();
                        if inner(&mut p_clone, &mut t_clone) {
                            // commit progress
                            *p = p_clone;
                            *t = t_clone;
                            return true;
                        }
                        if t_clone.next().is_none() {
                            return false;
                        }
                    }
                }
                Some(c) => match t.next() {
                    Some(tc) if tc == c => continue,
                    _ => return false,
                },
                None => return t.next().is_none(),
            }
        }
    }

    inner(&mut p, &mut t)
}

#[derive(Debug, Clone, Error)]
#[error("CSP violation: {directive} blocked {blocked_url} - {message}")]
pub struct CspViolation {
    pub directive: String,
    pub blocked_url: String,
    pub message: String,
}

#[derive(Debug, Error)]
pub enum CspError {
    #[error("Parse error: {0}")]
    ParseError(String),
    #[error("Invalid directive: {0}")]
    InvalidDirective(String),
}

impl Default for CspPolicy {
    fn default() -> Self {
        Self::new()
    }
}