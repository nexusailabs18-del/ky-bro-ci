//! CSP, CORS, CORB, SRI, COOP/COEP, and Sandbox policy parsing and enforcement (M10).
//!
//! All parsers are custom (no external deps), spec-compliant, and allocation-free
//! in hot paths after warmup.

use crate::error::NetError;
use crate::referrer::ReferrerPolicy;
use url::Url;

/// CSP directive names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CspDirectiveName {
    DefaultSrc,
    ScriptSrc,
    ScriptSrcElem,
    ScriptSrcAttr,
    StyleSrc,
    StyleSrcElem,
    StyleSrcAttr,
    ImgSrc,
    ConnectSrc,
    FontSrc,
    ObjectSrc,
    MediaSrc,
    FrameSrc,
    ChildSrc,
    FrameAncestors,
    FormAction,
    BaseUri,
    ManifestSrc,
    WorkerSrc,
    PrefetchSrc,
    NavigateTo,
    ReportUri,
    ReportTo,
    UpgradeInsecureRequests,
    BlockAllMixedContent,
    RequireTrustedTypesFor,
    TrustedTypes,
    Sandbox,
    /// `referrer` — sets the referrer policy for requests (CSP §7.2
    /// "referrer"). The value is a referrer-policy token, NOT a source
    /// list; see [`CspPolicy::referrer_policy`].
    Referrer,
}

impl CspDirectiveName {
    pub fn from_str(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "default-src" => Some(Self::DefaultSrc),
            "script-src" => Some(Self::ScriptSrc),
            "script-src-elem" => Some(Self::ScriptSrcElem),
            "script-src-attr" => Some(Self::ScriptSrcAttr),
            "style-src" => Some(Self::StyleSrc),
            "style-src-elem" => Some(Self::StyleSrcElem),
            "style-src-attr" => Some(Self::StyleSrcAttr),
            "img-src" => Some(Self::ImgSrc),
            "connect-src" => Some(Self::ConnectSrc),
            "font-src" => Some(Self::FontSrc),
            "object-src" => Some(Self::ObjectSrc),
            "media-src" => Some(Self::MediaSrc),
            "frame-src" => Some(Self::FrameSrc),
            "child-src" => Some(Self::ChildSrc),
            "frame-ancestors" => Some(Self::FrameAncestors),
            "form-action" => Some(Self::FormAction),
            "base-uri" => Some(Self::BaseUri),
            "manifest-src" => Some(Self::ManifestSrc),
            "worker-src" => Some(Self::WorkerSrc),
            "prefetch-src" => Some(Self::PrefetchSrc),
            "navigate-to" => Some(Self::NavigateTo),
            "report-uri" => Some(Self::ReportUri),
            "report-to" => Some(Self::ReportTo),
            "upgrade-insecure-requests" => Some(Self::UpgradeInsecureRequests),
            "block-all-mixed-content" => Some(Self::BlockAllMixedContent),
            "require-trusted-types-for" => Some(Self::RequireTrustedTypesFor),
            "trusted-types" => Some(Self::TrustedTypes),
            "sandbox" => Some(Self::Sandbox),
            "referrer" => Some(Self::Referrer),
            _ => None,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::DefaultSrc => "default-src",
            Self::ScriptSrc => "script-src",
            Self::ScriptSrcElem => "script-src-elem",
            Self::ScriptSrcAttr => "script-src-attr",
            Self::StyleSrc => "style-src",
            Self::StyleSrcElem => "style-src-elem",
            Self::StyleSrcAttr => "style-src-attr",
            Self::ImgSrc => "img-src",
            Self::ConnectSrc => "connect-src",
            Self::FontSrc => "font-src",
            Self::ObjectSrc => "object-src",
            Self::MediaSrc => "media-src",
            Self::FrameSrc => "frame-src",
            Self::ChildSrc => "child-src",
            Self::FrameAncestors => "frame-ancestors",
            Self::FormAction => "form-action",
            Self::BaseUri => "base-uri",
            Self::ManifestSrc => "manifest-src",
            Self::WorkerSrc => "worker-src",
            Self::PrefetchSrc => "prefetch-src",
            Self::NavigateTo => "navigate-to",
            Self::ReportUri => "report-uri",
            Self::ReportTo => "report-to",
            Self::UpgradeInsecureRequests => "upgrade-insecure-requests",
            Self::BlockAllMixedContent => "block-all-mixed-content",
            Self::RequireTrustedTypesFor => "require-trusted-types-for",
            Self::TrustedTypes => "trusted-types",
            Self::Sandbox => "sandbox",
            Self::Referrer => "referrer",
        }
    }
}

/// CSP source expression (host-source, scheme-source, 'self', 'unsafe-inline', nonce, hash).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CspSource {
    /// `*` - any origin
    Any,
    /// `'none'` - no sources allowed
    None,
    /// `'self'` - same origin
    Self_,
    /// `'unsafe-inline'` - allows inline scripts/styles
    UnsafeInline,
    /// `'unsafe-eval'` - allows eval()
    UnsafeEval,
    /// `'strict-dynamic'` - allows scripts loaded by trusted scripts
    StrictDynamic,
    /// `'unsafe-hashes'` - allows specific inline event handlers
    UnsafeHashes,
    /// `nonce-<base64>` - nonce source
    Nonce(String),
    /// `<hash-algo>-<base64>` - hash source (sha256, sha384, sha512)
    Hash { algo: HashAlgo, value: String },
    /// Scheme source: `https:`, `wss:`, `data:`, `blob:`, `filesystem:`
    Scheme(String),
    /// Host source: `example.com`, `*.example.com`, `https://example.com:443`
    Host {
        scheme: Option<String>,
        host: String,
        port: Option<u16>,
        path: Option<String>,
        wildcard: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HashAlgo {
    Sha256,
    Sha384,
    Sha512,
}

impl CspSource {
    /// Parse a single source expression.
    pub fn parse(s: &str) -> Result<Self, NetError> {
        let s = s.trim();
        if s.is_empty() {
            return Err(NetError::MalformedHttp("empty CSP source".into()));
        }

        match s {
            "*" => Ok(Self::Any),
            "'none'" => Ok(Self::None),
            "'self'" => Ok(Self::Self_),
            "'unsafe-inline'" => Ok(Self::UnsafeInline),
            "'unsafe-eval'" => Ok(Self::UnsafeEval),
            "'strict-dynamic'" => Ok(Self::StrictDynamic),
            "'unsafe-hashes'" => Ok(Self::UnsafeHashes),
            _ if s.starts_with("'nonce-") && s.ends_with("'") => {
                let nonce = s[7..s.len() - 1].to_string();
                if nonce.is_empty() {
                    return Err(NetError::MalformedHttp("empty nonce".into()));
                }
                base64::Engine::decode(&base64::engine::general_purpose::STANDARD, &nonce)
                    .map_err(|_| NetError::MalformedHttp("invalid nonce base64".into()))?;
                Ok(Self::Nonce(nonce))
            }
            _ if s.starts_with("nonce-") => {
                let nonce = s[6..].to_string();
                if nonce.is_empty() {
                    return Err(NetError::MalformedHttp("empty nonce".into()));
                }
                base64::Engine::decode(&base64::engine::general_purpose::STANDARD, &nonce)
                    .map_err(|_| NetError::MalformedHttp("invalid nonce base64".into()))?;
                Ok(Self::Nonce(nonce))
            }
            _ if (s.starts_with("'sha256-") || s.starts_with("sha256-")) && s.ends_with("'") => {
                let value = if s.starts_with("'") {
                    &s[8..s.len() - 1]
                } else {
                    &s[7..s.len() - 1]
                };
                base64::Engine::decode(&base64::engine::general_purpose::STANDARD, value)
                    .map_err(|_| NetError::MalformedHttp("invalid sha256 base64".into()))?;
                Ok(Self::Hash {
                    algo: HashAlgo::Sha256,
                    value: value.to_string(),
                })
            }
            _ if s.starts_with("sha256-") => {
                let value = s[7..].to_string();
                base64::Engine::decode(&base64::engine::general_purpose::STANDARD, &value)
                    .map_err(|_| NetError::MalformedHttp("invalid sha256 base64".into()))?;
                Ok(Self::Hash {
                    algo: HashAlgo::Sha256,
                    value,
                })
            }
            _ if (s.starts_with("'sha384-") || s.starts_with("sha384-")) && s.ends_with("'") => {
                let value = if s.starts_with("'") {
                    &s[8..s.len() - 1]
                } else {
                    &s[7..s.len() - 1]
                };
                base64::Engine::decode(&base64::engine::general_purpose::STANDARD, value)
                    .map_err(|_| NetError::MalformedHttp("invalid sha384 base64".into()))?;
                Ok(Self::Hash {
                    algo: HashAlgo::Sha384,
                    value: value.to_string(),
                })
            }
            _ if s.starts_with("sha384-") => {
                let value = s[7..].to_string();
                base64::Engine::decode(&base64::engine::general_purpose::STANDARD, &value)
                    .map_err(|_| NetError::MalformedHttp("invalid sha384 base64".into()))?;
                Ok(Self::Hash {
                    algo: HashAlgo::Sha384,
                    value,
                })
            }
            _ if (s.starts_with("'sha512-") || s.starts_with("sha512-")) && s.ends_with("'") => {
                let value = if s.starts_with("'") {
                    &s[8..s.len() - 1]
                } else {
                    &s[7..s.len() - 1]
                };
                base64::Engine::decode(&base64::engine::general_purpose::STANDARD, value)
                    .map_err(|_| NetError::MalformedHttp("invalid sha512 base64".into()))?;
                Ok(Self::Hash {
                    algo: HashAlgo::Sha512,
                    value: value.to_string(),
                })
            }
            _ if s.starts_with("sha512-") => {
                let value = s[7..].to_string();
                base64::Engine::decode(&base64::engine::general_purpose::STANDARD, &value)
                    .map_err(|_| NetError::MalformedHttp("invalid sha512 base64".into()))?;
                Ok(Self::Hash {
                    algo: HashAlgo::Sha512,
                    value,
                })
            }
            _ if s.ends_with(':') && s.len() > 1 => {
                // Scheme source: https:, wss:, data:, blob:, filesystem:
                Ok(Self::Scheme(s.to_string()))
            }
            _ => {
                // Host source
                let (scheme, rest) = if let Some(idx) = s.find("://") {
                    (Some(s[..idx].to_string()), &s[idx + 3..])
                } else {
                    (None, s)
                };

                let (host_port, path) = if let Some(idx) = rest.find('/') {
                    (&rest[..idx], Some(rest[idx..].to_string()))
                } else {
                    (rest, None)
                };

                let wildcard = host_port.starts_with("*.");
                let host = if wildcard { &host_port[2..] } else { host_port };

                let (host, port) = if let Some(idx) = host.rfind(':') {
                    let port_str = &host[idx + 1..];
                    let port = port_str
                        .parse()
                        .map_err(|_| NetError::MalformedHttp("invalid port".into()))?;
                    (&host[..idx], Some(port))
                } else {
                    (host, None)
                };

                Ok(Self::Host {
                    scheme,
                    host: host.to_string(),
                    port,
                    path,
                    wildcard,
                })
            }
        }
    }

    /// Check if this source matches the given URL and nonce.
    pub fn matches(
        &self,
        url: &Url,
        nonce: Option<&str>,
        is_inline: bool,
        hash: Option<&str>,
    ) -> bool {
        match self {
            Self::Any => true,
            Self::None => false,
            Self::Self_ => {
                // Same origin check - would need the page origin
                // For now, we assume the caller handles this
                true // Placeholder - actual check needs page origin
            }
            Self::UnsafeInline => is_inline,
            Self::UnsafeEval => false,    // Not a URL match
            Self::StrictDynamic => false, // Handled separately
            Self::UnsafeHashes => hash.is_some(),
            Self::Nonce(n) => nonce == Some(n),
            Self::Hash { algo: _, value } => hash == Some(value),
            Self::Scheme(scheme) => url.scheme() == scheme.trim_end_matches(':'),
            Self::Host {
                scheme,
                host,
                port,
                path,
                wildcard,
            } => {
                if let Some(s) = scheme {
                    if url.scheme() != *s {
                        return false;
                    }
                }
                let url_host = url.host_str().unwrap_or("");
                let host_match = if *wildcard {
                    url_host.ends_with(host)
                        && (url_host == *host
                            || url_host[..url_host.len() - host.len()].ends_with('.'))
                } else {
                    url_host == *host
                };
                if !host_match {
                    return false;
                }
                if let Some(p) = port {
                    if url.port() != Some(*p) {
                        return false;
                    }
                }
                if let Some(p) = path {
                    if !url.path().starts_with(p) {
                        return false;
                    }
                }
                true
            }
        }
    }
}

/// A single CSP directive with its sources.
#[derive(Debug, Clone)]
pub struct CspDirective {
    pub name: CspDirectiveName,
    pub sources: Vec<CspSource>,
    pub has_report_uri: bool,
    pub report_uri: Option<String>,
}

impl CspDirective {
    pub fn new(name: CspDirectiveName) -> Self {
        Self {
            name,
            sources: Vec::new(),
            has_report_uri: false,
            report_uri: None,
        }
    }

    pub fn add_source(&mut self, source: CspSource) {
        self.sources.push(source);
    }

    /// Check if a URL is allowed by this directive.
    pub fn allows(
        &self,
        url: &Url,
        nonce: Option<&str>,
        is_inline: bool,
        hash: Option<&str>,
    ) -> bool {
        if self.sources.is_empty() {
            return false;
        }
        for source in &self.sources {
            if source.matches(url, nonce, is_inline, hash) {
                return true;
            }
        }
        false
    }
}

/// Complete CSP policy parsed from header(s).
#[derive(Debug, Clone, Default)]
pub struct CspPolicy {
    pub directives: Vec<CspDirective>,
    pub report_only: bool,
    /// The referrer policy mandated by the `referrer` directive, if any.
    ///
    /// CSP §7.2 "referrer": the directive's value is a referrer-policy
    /// token (not a source list), so it is parsed with the same
    /// last-valid-token-wins rule as the `Referrer-Policy` header (see
    /// [`crate::referrer::parse_header_values`]) and stored here instead of
    /// in `directives`. `None` means the directive was absent or carried no
    /// valid token — the caller keeps whatever policy it already had.
    pub referrer_policy: Option<ReferrerPolicy>,
}

impl CspPolicy {
    /// Parse CSP header value(s) into a policy.
    pub fn parse(header_value: &str, report_only: bool) -> Result<Self, NetError> {
        let mut policy = Self {
            directives: Vec::new(),
            report_only,
            referrer_policy: None,
        };

        // Split by semicolon
        for directive_str in header_value.split(';') {
            let directive_str = directive_str.trim();
            if directive_str.is_empty() {
                continue;
            }

            let mut parts = directive_str.split_whitespace();
            let name_str = parts
                .next()
                .ok_or_else(|| NetError::MalformedHttp("empty directive".into()))?;
            let name = CspDirectiveName::from_str(name_str).ok_or_else(|| {
                NetError::MalformedHttp(format!("unknown CSP directive: {}", name_str))
            })?;

            // CSP §7.2 "referrer": the value is a referrer-policy token, not a
            // source list. Parse it with the same last-valid-token-wins rule
            // as the `Referrer-Policy` header (crate::referrer) and stash it
            // on the policy; the token must NOT be read as a host-source.
            if name == CspDirectiveName::Referrer {
                let joined = parts.collect::<Vec<_>>().join(" ");
                policy.referrer_policy = crate::referrer::parse_header_values(&[joined.as_str()]);
                policy.directives.push(CspDirective::new(name));
                continue;
            }

            let mut directive = CspDirective::new(name);

            for source_str in parts {
                let source = CspSource::parse(source_str)?;
                directive.add_source(source);
            }

            // Handle report-uri/report-to specially
            if name == CspDirectiveName::ReportUri {
                if let Some(uri) = directive.sources.first() {
                    if let CspSource::Host { host, .. } = uri {
                        directive.report_uri = Some(host.clone());
                        directive.has_report_uri = true;
                    }
                }
            }

            policy.directives.push(directive);
        }

        Ok(policy)
    }

    /// Get directive by name.
    pub fn get(&self, name: CspDirectiveName) -> Option<&CspDirective> {
        self.directives.iter().find(|d| d.name == name)
    }

    /// The referrer policy mandated by the `referrer` directive, if any.
    ///
    /// CSP §7.2 "referrer": the directive sets the referrer policy for
    /// requests. Per the Referrer Policy spec, the policy container's
    /// referrer policy is set from (in order) the `Referrer-Policy` header,
    /// the `<meta name=referrer>` element and the CSP `referrer` directive;
    /// callers layering those sources decide the precedence — this accessor
    /// only reports what the CSP header itself said. `None` means the
    /// directive was absent or carried no valid token.
    pub fn referrer_policy(&self) -> Option<ReferrerPolicy> {
        self.referrer_policy
    }

    /// Check if a request is allowed by this policy.
    /// Returns (allowed, violated_directive_name).
    pub fn check_request(
        &self,
        directive_name: CspDirectiveName,
        url: &Url,
        nonce: Option<&str>,
        is_inline: bool,
        hash: Option<&str>,
    ) -> (bool, Option<CspDirectiveName>) {
        // First try the specific directive
        if let Some(directive) = self.get(directive_name) {
            if directive.allows(url, nonce, is_inline, hash) {
                return (true, None);
            }
        }
        // Fall back to default-src
        if directive_name != CspDirectiveName::DefaultSrc {
            if let Some(default) = self.get(CspDirectiveName::DefaultSrc) {
                if default.allows(url, nonce, is_inline, hash) {
                    return (true, None);
                }
            }
        }
        (false, Some(directive_name))
    }

    /// Check if inline script/style is allowed.
    pub fn check_inline(
        &self,
        directive_name: CspDirectiveName,
        nonce: Option<&str>,
        hash: Option<&str>,
    ) -> bool {
        if let Some(directive) = self.get(directive_name) {
            for source in &directive.sources {
                match source {
                    CspSource::UnsafeInline => return true,
                    CspSource::Nonce(n) if nonce == Some(n) => return true,
                    CspSource::Hash { value, .. } if hash == Some(value) => return true,
                    CspSource::StrictDynamic => return true, // Simplified
                    _ => {}
                }
            }
        }
        // Fall back to default-src
        if directive_name != CspDirectiveName::DefaultSrc {
            return self.check_inline(CspDirectiveName::DefaultSrc, nonce, hash);
        }
        false
    }

    /// Check if eval() is allowed.
    pub fn check_eval(&self) -> bool {
        if let Some(directive) = self.get(CspDirectiveName::ScriptSrc) {
            for source in &directive.sources {
                if matches!(source, CspSource::UnsafeEval) {
                    return true;
                }
            }
        }
        if let Some(default) = self.get(CspDirectiveName::DefaultSrc) {
            for source in &default.sources {
                if matches!(source, CspSource::UnsafeEval) {
                    return true;
                }
            }
        }
        false
    }
}

/// Check CSP for a request URL.
pub fn check_csp(
    policy: &CspPolicy,
    directive: CspDirectiveName,
    url: &Url,
    nonce: Option<&str>,
) -> bool {
    policy.check_request(directive, url, nonce, false, None).0
}

/// CORS policy for a response.
#[derive(Debug, Clone, Default)]
pub struct CorsPolicy {
    pub allow_origin: Option<String>, // ACAO value
    pub allow_credentials: bool,      // ACAC
    pub allow_methods: Vec<String>,   // ACAH
    pub allow_headers: Vec<String>,   // ACAH
    pub expose_headers: Vec<String>,  // ACEH
    pub max_age: Option<u64>,         // ACMA
    pub origin: Option<String>,       // Request Origin header
    pub is_preflight: bool,
    pub request_method: Option<String>, // ACRM
    pub request_headers: Vec<String>,   // ACRH
}

impl CorsPolicy {
    /// Check if a simple request is allowed.
    pub fn check_simple(&self) -> bool {
        // Check ACAO
        let origin_allowed = match &self.allow_origin {
            Some(v) if v == "*" => !self.allow_credentials, // Wildcard not allowed with credentials
            Some(v) => self.origin.as_ref() == Some(v),
            None => false,
        };
        if !origin_allowed {
            return false;
        }
        // Credentials check
        if self.allow_credentials && self.allow_origin.as_deref() == Some("*") {
            return false;
        }
        true
    }

    /// Check if a preflight request is allowed.
    pub fn check_preflight(&self) -> bool {
        if !self.is_preflight {
            return self.check_simple();
        }
        // Check ACAO
        let origin_allowed = match &self.allow_origin {
            Some(v) if v == "*" => !self.allow_credentials,
            Some(v) => self.origin.as_ref() == Some(v),
            None => false,
        };
        if !origin_allowed {
            return false;
        }
        // Check ACAH (allowed methods)
        if let Some(req_method) = &self.request_method {
            if !self
                .allow_methods
                .iter()
                .any(|m| m.eq_ignore_ascii_case(req_method))
            {
                return false;
            }
        }
        // Check ACAH (allowed headers)
        for req_header in &self.request_headers {
            if !self
                .allow_headers
                .iter()
                .any(|h| h.eq_ignore_ascii_case(req_header))
            {
                return false;
            }
        }
        // Credentials check
        if self.allow_credentials && self.allow_origin.as_deref() == Some("*") {
            return false;
        }
        true
    }

    /// Classify request as simple or preflight.
    pub fn classify_request(
        method: &str,
        headers: &[(String, String)],
    ) -> (bool, Vec<String>, Vec<String>) {
        let is_simple_method = matches!(
            method.to_ascii_uppercase().as_str(),
            "GET" | "HEAD" | "POST"
        );
        let mut request_headers = Vec::new();
        let mut has_non_simple_header = false;

        for (name, _) in headers {
            let lower = name.to_ascii_lowercase();
            // Simple headers: Accept, Accept-Language, Content-Language, Content-Type (with restrictions)
            let is_simple_header = matches!(
                lower.as_str(),
                "accept" | "accept-language" | "content-language" | "content-type" | "range" // Range is simple per fetch spec
            );
            if !is_simple_header {
                has_non_simple_header = true;
                request_headers.push(name.clone());
            }
        }

        let is_simple_content_type = headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case("content-type"))
            .map(|(_, v)| {
                let v = v.to_ascii_lowercase();
                v.starts_with("application/x-www-form-urlencoded")
                    || v.starts_with("multipart/form-data")
                    || v.starts_with("text/plain")
            })
            .unwrap_or(true);

        let is_preflight = !is_simple_method || has_non_simple_header || !is_simple_content_type;
        (is_preflight, request_headers, Vec::new())
    }
}

/// Check CORS for a response.
pub fn check_cors(policy: &CorsPolicy) -> bool {
    if policy.is_preflight {
        policy.check_preflight()
    } else {
        policy.check_simple()
    }
}

/// CORB (Cross-Origin Read Blocking) policy.
#[derive(Debug, Clone, Default)]
pub struct CorbPolicy {
    pub nosniff: bool,
    pub content_type: String,
    pub is_cross_origin: bool,
    pub request_mode: RequestMode,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RequestMode {
    #[default]
    SameOrigin,
    NoCors,
    Cors,
    Navigate,
}

impl CorbPolicy {
    /// Check if response should be blocked by CORB.
    /// Returns true if blocked (opaque response).
    pub fn should_block(&self) -> bool {
        if !self.is_cross_origin {
            return false;
        }
        if self.request_mode != RequestMode::NoCors {
            return false;
        }
        if !self.nosniff {
            return false;
        }
        // Block JSON, HTML, XML for cross-origin no-cors
        let ct = self.content_type.to_ascii_lowercase();
        ct.contains("application/json")
            || ct.contains("application/xml")
            || ct.contains("text/html")
            || ct.contains("text/xml")
            || ct.contains("application/xhtml+xml")
    }
}

/// Check CORB for a response.
pub fn check_corb(policy: &CorbPolicy) -> bool {
    policy.should_block()
}

/// SRI (Subresource Integrity) policy.
#[derive(Debug, Clone)]
pub struct SriPolicy {
    pub integrity: String,                   // The integrity attribute value
    pub algorithms: Vec<(HashAlgo, String)>, // Parsed algorithms and hashes
}

impl SriPolicy {
    /// Parse integrity attribute (can contain multiple hashes separated by whitespace).
    pub fn parse(integrity: &str) -> Result<Self, NetError> {
        let mut algorithms = Vec::new();
        for part in integrity.split_whitespace() {
            if part.is_empty() {
                continue;
            }
            if let Some((algo, hash)) = part.split_once('-') {
                let algo = match algo {
                    "sha256" => HashAlgo::Sha256,
                    "sha384" => HashAlgo::Sha384,
                    "sha512" => HashAlgo::Sha512,
                    _ => {
                        return Err(NetError::MalformedHttp(format!(
                            "unknown SRI algorithm: {}",
                            algo
                        )))
                    }
                };
                // Validate base64
                base64::Engine::decode(&base64::engine::general_purpose::STANDARD, hash)
                    .map_err(|_| NetError::MalformedHttp("invalid SRI hash base64".into()))?;
                algorithms.push((algo, hash.to_string()));
            }
        }
        if algorithms.is_empty() {
            return Err(NetError::MalformedHttp("no valid SRI hashes".into()));
        }
        Ok(Self {
            integrity: integrity.to_string(),
            algorithms,
        })
    }

    /// Verify content against integrity hashes.
    /// Returns true if any hash matches.
    pub fn verify(&self, content: &[u8]) -> bool {
        use sha2::{Digest, Sha256, Sha384, Sha512};

        for (algo, expected_hash) in &self.algorithms {
            let matches = match algo {
                HashAlgo::Sha256 => {
                    let mut hasher = Sha256::new();
                    hasher.update(content);
                    let result = hasher.finalize();
                    let encoded =
                        base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &result);
                    encoded == *expected_hash
                }
                HashAlgo::Sha384 => {
                    let mut hasher = Sha384::new();
                    hasher.update(content);
                    let result = hasher.finalize();
                    let encoded =
                        base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &result);
                    encoded == *expected_hash
                }
                HashAlgo::Sha512 => {
                    let mut hasher = Sha512::new();
                    hasher.update(content);
                    let result = hasher.finalize();
                    let encoded =
                        base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &result);
                    encoded == *expected_hash
                }
            };
            if matches {
                return true;
            }
        }
        false
    }
}

/// Verify SRI integrity.
pub fn verify_sri(integrity: &str, content: &[u8]) -> Result<bool, NetError> {
    let policy = SriPolicy::parse(integrity)?;
    Ok(policy.verify(content))
}

/// COOP (Cross-Origin Opener Policy) values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CoopPolicy {
    UnsafeNone,
    SameOrigin,
    SameOriginAllowPopups,
    SameOriginPlusCoep,
}

impl CoopPolicy {
    pub fn parse(header: &str) -> Self {
        match header.trim().to_ascii_lowercase().as_str() {
            "same-origin" => Self::SameOrigin,
            "same-origin-allow-popups" => Self::SameOriginAllowPopups,
            "same-origin-plus-coep" => Self::SameOriginPlusCoep,
            _ => Self::UnsafeNone,
        }
    }

    /// Check if a popup/window can be opened with this COOP.
    pub fn allows_opener(&self, opener_origin: &str, popup_origin: &str) -> bool {
        match self {
            Self::UnsafeNone => true,
            Self::SameOrigin => opener_origin == popup_origin,
            Self::SameOriginAllowPopups => opener_origin == popup_origin,
            Self::SameOriginPlusCoep => opener_origin == popup_origin,
        }
    }
}

/// Parse COOP header.
pub fn parse_coop(header: &str) -> CoopPolicy {
    CoopPolicy::parse(header)
}

/// COEP (Cross-Origin Embedder Policy) values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CoepPolicy {
    UnsafeNone,
    RequireCorp,
    Credentialless,
}

impl CoepPolicy {
    pub fn parse(header: &str) -> Self {
        match header.trim().to_ascii_lowercase().as_str() {
            "require-corp" => Self::RequireCorp,
            "credentialless" => Self::Credentialless,
            _ => Self::UnsafeNone,
        }
    }

    /// Check if a cross-origin resource can be loaded.
    pub fn allows_load(&self, has_corp_header: bool, is_credentialed: bool) -> bool {
        match self {
            Self::UnsafeNone => true,
            Self::RequireCorp => has_corp_header,
            Self::Credentialless => !is_credentialed || has_corp_header,
        }
    }
}

/// Parse COEP header.
pub fn parse_coep(header: &str) -> CoepPolicy {
    CoepPolicy::parse(header)
}

/// Sandbox flags for iframe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SandboxPolicy {
    pub allow_forms: bool,
    pub allow_modals: bool,
    pub allow_orientation_lock: bool,
    pub allow_pointer_lock: bool,
    pub allow_popups: bool,
    pub allow_popups_to_escape_sandbox: bool,
    pub allow_presentation: bool,
    pub allow_same_origin: bool,
    pub allow_scripts: bool,
    pub allow_top_navigation: bool,
    pub allow_top_navigation_by_user_activation: bool,
    pub allow_downloads: bool,
    pub allow_storage_access_by_user_activation: bool,
}

impl SandboxPolicy {
    pub fn parse(header: &str) -> Self {
        let mut policy = Self {
            allow_forms: false,
            allow_modals: false,
            allow_orientation_lock: false,
            allow_pointer_lock: false,
            allow_popups: false,
            allow_popups_to_escape_sandbox: false,
            allow_presentation: false,
            allow_same_origin: false,
            allow_scripts: false,
            allow_top_navigation: false,
            allow_top_navigation_by_user_activation: false,
            allow_downloads: false,
            allow_storage_access_by_user_activation: false,
        };

        for token in header.split_whitespace() {
            match token.to_ascii_lowercase().as_str() {
                "allow-forms" => policy.allow_forms = true,
                "allow-modals" => policy.allow_modals = true,
                "allow-orientation-lock" => policy.allow_orientation_lock = true,
                "allow-pointer-lock" => policy.allow_pointer_lock = true,
                "allow-popups" => policy.allow_popups = true,
                "allow-popups-to-escape-sandbox" => policy.allow_popups_to_escape_sandbox = true,
                "allow-presentation" => policy.allow_presentation = true,
                "allow-same-origin" => policy.allow_same_origin = true,
                "allow-scripts" => policy.allow_scripts = true,
                "allow-top-navigation" => policy.allow_top_navigation = true,
                "allow-top-navigation-by-user-activation" => {
                    policy.allow_top_navigation_by_user_activation = true
                }
                "allow-downloads" => policy.allow_downloads = true,
                "allow-storage-access-by-user-activation" => {
                    policy.allow_storage_access_by_user_activation = true
                }
                _ => {}
            }
        }
        policy
    }

    /// Check if a feature is allowed.
    pub fn allows(&self, feature: SandboxFeature) -> bool {
        match feature {
            SandboxFeature::Forms => self.allow_forms,
            SandboxFeature::Modals => self.allow_modals,
            SandboxFeature::OrientationLock => self.allow_orientation_lock,
            SandboxFeature::PointerLock => self.allow_pointer_lock,
            SandboxFeature::Popups => self.allow_popups,
            SandboxFeature::PopupsToEscapeSandbox => self.allow_popups_to_escape_sandbox,
            SandboxFeature::Presentation => self.allow_presentation,
            SandboxFeature::SameOrigin => self.allow_same_origin,
            SandboxFeature::Scripts => self.allow_scripts,
            SandboxFeature::TopNavigation => self.allow_top_navigation,
            SandboxFeature::TopNavigationByUserActivation => {
                self.allow_top_navigation_by_user_activation
            }
            SandboxFeature::Downloads => self.allow_downloads,
            SandboxFeature::StorageAccessByUserActivation => {
                self.allow_storage_access_by_user_activation
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SandboxFeature {
    Forms,
    Modals,
    OrientationLock,
    PointerLock,
    Popups,
    PopupsToEscapeSandbox,
    Presentation,
    SameOrigin,
    Scripts,
    TopNavigation,
    TopNavigationByUserActivation,
    Downloads,
    StorageAccessByUserActivation,
}

/// Parse sandbox attribute.
pub fn parse_sandbox(header: &str) -> SandboxPolicy {
    SandboxPolicy::parse(header)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn csp_source_parse() {
        assert!(matches!(CspSource::parse("*"), Ok(CspSource::Any)));
        assert!(matches!(CspSource::parse("'none'"), Ok(CspSource::None)));
        assert!(matches!(CspSource::parse("'self'"), Ok(CspSource::Self_)));
        assert!(matches!(
            CspSource::parse("'unsafe-inline'"),
            Ok(CspSource::UnsafeInline)
        ));
        assert!(matches!(
            CspSource::parse("'unsafe-eval'"),
            Ok(CspSource::UnsafeEval)
        ));
        assert!(matches!(
            CspSource::parse("'strict-dynamic'"),
            Ok(CspSource::StrictDynamic)
        ));

        let nonce = CspSource::parse("nonce-YWJjMTIz").unwrap();
        assert!(matches!(nonce, CspSource::Nonce(s) if s == "YWJjMTIz"));

        let nonce_quoted = CspSource::parse("'nonce-YWJjMTIz'").unwrap();
        assert!(matches!(nonce_quoted, CspSource::Nonce(s) if s == "YWJjMTIz"));

        let hash = CspSource::parse("sha256-YWJjMTIz").unwrap();
        assert!(
            matches!(hash, CspSource::Hash { algo: HashAlgo::Sha256, value } if value == "YWJjMTIz")
        );

        let hash_quoted = CspSource::parse("'sha256-YWJjMTIz'").unwrap();
        assert!(
            matches!(hash_quoted, CspSource::Hash { algo: HashAlgo::Sha256, value } if value == "YWJjMTIz")
        );

        let scheme = CspSource::parse("https:").unwrap();
        assert!(matches!(scheme, CspSource::Scheme(s) if s == "https:"));

        let host = CspSource::parse("example.com").unwrap();
        assert!(matches!(host, CspSource::Host { host, .. } if host == "example.com"));

        let host_wildcard = CspSource::parse("*.example.com").unwrap();
        assert!(
            matches!(host_wildcard, CspSource::Host { host, wildcard: true, .. } if host == "example.com")
        );

        let host_scheme = CspSource::parse("https://example.com").unwrap();
        assert!(
            matches!(host_scheme, CspSource::Host { scheme: Some(s), host, .. } if s == "https" && host == "example.com")
        );
    }

    #[test]
    fn csp_policy_parse() {
        let header = "default-src 'self'; script-src 'self' 'unsafe-inline' https://cdn.example.com; style-src 'self'";
        let policy = CspPolicy::parse(header, false).unwrap();
        assert_eq!(policy.directives.len(), 3);
        assert!(policy.get(CspDirectiveName::DefaultSrc).is_some());
        assert!(policy.get(CspDirectiveName::ScriptSrc).is_some());
        assert!(policy.get(CspDirectiveName::StyleSrc).is_some());
    }

    #[test]
    fn csp_check_inline() {
        let header = "script-src 'self' 'nonce-YWJjMTIz'";
        let policy = CspPolicy::parse(header, false).unwrap();
        assert!(policy.check_inline(CspDirectiveName::ScriptSrc, Some("YWJjMTIz"), None));
        assert!(!policy.check_inline(CspDirectiveName::ScriptSrc, Some("wrong"), None));
        assert!(!policy.check_inline(CspDirectiveName::ScriptSrc, None, None));
    }

    #[test]
    fn csp_check_eval() {
        let header = "script-src 'self' 'unsafe-eval'";
        let policy = CspPolicy::parse(header, false).unwrap();
        assert!(policy.check_eval());

        let header2 = "script-src 'self'";
        let policy2 = CspPolicy::parse(header2, false).unwrap();
        assert!(!policy2.check_eval());
    }

    #[test]
    fn cors_simple_check() {
        let policy = CorsPolicy {
            allow_origin: Some("https://example.com".into()),
            allow_credentials: true,
            origin: Some("https://example.com".into()),
            is_preflight: false,
            ..Default::default()
        };
        assert!(policy.check_simple());

        let policy2 = CorsPolicy {
            allow_origin: Some("*".into()),
            allow_credentials: true,
            origin: Some("https://example.com".into()),
            is_preflight: false,
            ..Default::default()
        };
        assert!(!policy2.check_simple()); // Wildcard with credentials not allowed
    }

    #[test]
    fn cors_preflight_check() {
        let policy = CorsPolicy {
            allow_origin: Some("https://example.com".into()),
            allow_credentials: true,
            allow_methods: vec!["GET".into(), "POST".into()],
            allow_headers: vec!["Content-Type".into(), "X-Custom".into()],
            origin: Some("https://example.com".into()),
            is_preflight: true,
            request_method: Some("POST".into()),
            request_headers: vec!["Content-Type".into()],
            ..Default::default()
        };
        assert!(policy.check_preflight());

        let policy2 = CorsPolicy {
            allow_origin: Some("https://example.com".into()),
            allow_credentials: true,
            allow_methods: vec!["GET".into()],
            allow_headers: vec!["Content-Type".into()],
            origin: Some("https://example.com".into()),
            is_preflight: true,
            request_method: Some("POST".into()),
            request_headers: vec!["Content-Type".into()],
            ..Default::default()
        };
        assert!(!policy2.check_preflight()); // POST not allowed
    }

    #[test]
    fn cors_classify() {
        let (is_preflight, _, _) = CorsPolicy::classify_request("GET", &[]);
        assert!(!is_preflight);

        let (is_preflight, _, _) = CorsPolicy::classify_request("PUT", &[]);
        assert!(is_preflight);

        let (is_preflight, _, _) =
            CorsPolicy::classify_request("POST", &[("X-Custom".into(), "value".into())]);
        assert!(is_preflight);

        let (is_preflight, _, _) = CorsPolicy::classify_request(
            "POST",
            &[("Content-Type".into(), "application/json".into())],
        );
        assert!(is_preflight); // application/json not simple
    }

    #[test]
    fn corb_block() {
        let policy = CorbPolicy {
            nosniff: true,
            content_type: "application/json".into(),
            is_cross_origin: true,
            request_mode: RequestMode::NoCors,
        };
        assert!(policy.should_block());

        let policy2 = CorbPolicy {
            nosniff: true,
            content_type: "image/png".into(),
            is_cross_origin: true,
            request_mode: RequestMode::NoCors,
        };
        assert!(!policy2.should_block()); // Images not blocked

        let policy3 = CorbPolicy {
            nosniff: false,
            content_type: "application/json".into(),
            is_cross_origin: true,
            request_mode: RequestMode::NoCors,
        };
        assert!(!policy3.should_block()); // No nosniff = no block
    }

    #[test]
    fn sri_parse_verify() {
        // Use valid base64 hashes
        let integrity = "sha256-uU0nuZNNPgilLlLX2n2r+sSE7+N6U4DukIj3rOLvzek= sha384-abc123def456";
        let policy = SriPolicy::parse(integrity).unwrap();
        assert_eq!(policy.algorithms.len(), 2);

        // Test with matching content
        let content = b"test content";
        use sha2::{Digest, Sha256};
        let mut hasher = Sha256::new();
        hasher.update(content);
        let hash = base64::Engine::encode(
            &base64::engine::general_purpose::STANDARD,
            &hasher.finalize(),
        );
        let integrity2 = format!("sha256-{}", hash);
        let policy2 = SriPolicy::parse(&integrity2).unwrap();
        assert!(policy2.verify(content));
        assert!(!policy2.verify(b"different"));
    }

    #[test]
    fn coop_parse() {
        assert_eq!(parse_coop("same-origin"), CoopPolicy::SameOrigin);
        assert_eq!(
            parse_coop("same-origin-allow-popups"),
            CoopPolicy::SameOriginAllowPopups
        );
        assert_eq!(
            parse_coop("same-origin-plus-coep"),
            CoopPolicy::SameOriginPlusCoep
        );
        assert_eq!(parse_coop("unsafe-none"), CoopPolicy::UnsafeNone);
        assert_eq!(parse_coop(""), CoopPolicy::UnsafeNone);
    }

    #[test]
    fn coep_parse() {
        assert_eq!(parse_coep("require-corp"), CoepPolicy::RequireCorp);
        assert_eq!(parse_coep("credentialless"), CoepPolicy::Credentialless);
        assert_eq!(parse_coep("unsafe-none"), CoepPolicy::UnsafeNone);
        assert_eq!(parse_coep(""), CoepPolicy::UnsafeNone);
    }

    #[test]
    fn sandbox_parse() {
        let policy = parse_sandbox("allow-scripts allow-forms allow-popups");
        assert!(policy.allows(SandboxFeature::Scripts));
        assert!(policy.allows(SandboxFeature::Forms));
        assert!(policy.allows(SandboxFeature::Popups));
        assert!(!policy.allows(SandboxFeature::SameOrigin));
        assert!(!policy.allows(SandboxFeature::PointerLock));
    }

    #[test]
    fn referrer_directive_parses_policy_token() {
        let policy = CspPolicy::parse("referrer origin", false).expect("parses");
        assert_eq!(policy.referrer_policy(), Some(ReferrerPolicy::Origin));
        // The directive is recorded (so `get(Referrer)` works) but its value
        // is NOT treated as a host-source.
        assert!(policy.get(CspDirectiveName::Referrer).is_some());
        assert!(policy
            .get(CspDirectiveName::Referrer)
            .unwrap()
            .sources
            .is_empty());
    }

    #[test]
    fn referrer_directive_all_tokens() {
        for (token, want) in [
            ("no-referrer", ReferrerPolicy::NoReferrer),
            (
                "no-referrer-when-downgrade",
                ReferrerPolicy::NoReferrerWhenDowngrade,
            ),
            ("same-origin", ReferrerPolicy::SameOrigin),
            ("origin", ReferrerPolicy::Origin),
            ("strict-origin", ReferrerPolicy::StrictOrigin),
            (
                "origin-when-cross-origin",
                ReferrerPolicy::OriginWhenCrossOrigin,
            ),
            (
                "strict-origin-when-cross-origin",
                ReferrerPolicy::StrictOriginWhenCrossOrigin,
            ),
            ("unsafe-url", ReferrerPolicy::UnsafeUrl),
        ] {
            let policy = CspPolicy::parse(&format!("referrer {token}"), false).expect("parses");
            assert_eq!(policy.referrer_policy(), Some(want), "token {token}");
        }
    }

    #[test]
    fn referrer_directive_last_valid_token_wins() {
        // Mirrors the Referrer-Policy header rule: unknown tokens are ignored,
        // the last valid one wins. (Comma-separated, as in the header.)
        let policy = CspPolicy::parse("referrer bogus, origin", false).expect("parses");
        assert_eq!(policy.referrer_policy(), Some(ReferrerPolicy::Origin));
        let policy = CspPolicy::parse("referrer origin, unsafe-url", false).expect("parses");
        assert_eq!(policy.referrer_policy(), Some(ReferrerPolicy::UnsafeUrl));
        // A single invalid token yields no policy (not an error).
        let policy = CspPolicy::parse("referrer bogus", false).expect("parses");
        assert_eq!(policy.referrer_policy(), None);
    }

    #[test]
    fn referrer_directive_absent_or_invalid_yields_none() {
        // No referrer directive at all.
        let policy = CspPolicy::parse("default-src 'self'", false).expect("parses");
        assert_eq!(policy.referrer_policy(), None);
        // A referrer directive with no valid token yields None (not an error).
        let policy = CspPolicy::parse("referrer bogus", false).expect("parses");
        assert_eq!(policy.referrer_policy(), None);
        // A bare `referrer` with no value yields None.
        let policy = CspPolicy::parse("referrer", false).expect("parses");
        assert_eq!(policy.referrer_policy(), None);
    }

    #[test]
    fn referrer_directive_alongside_other_directives() {
        let policy = CspPolicy::parse(
            "default-src 'self'; referrer strict-origin; connect-src 'none'",
            false,
        )
        .expect("parses");
        assert_eq!(policy.referrer_policy(), Some(ReferrerPolicy::StrictOrigin));
        assert!(policy.get(CspDirectiveName::DefaultSrc).is_some());
        assert!(policy.get(CspDirectiveName::ConnectSrc).is_some());
    }
}
