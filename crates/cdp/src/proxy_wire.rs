//! KYVELIX-WKA41: process-wide outbound proxy plumbing for the CDP layer.
//!
//! ## Why this module exists
//!
//! `kyvelix scrape` (WKA39) rotates a proxy per attempt by spawning **one
//! child engine per URL** and passing `--proxy <url>` to that child. The net
//! layer already implements HTTP/HTTPS `CONNECT` (and TLS-in-TLS) in
//! `kyvelix_net::proxy` and `kyvelix_net::client`, but the CDP layer built
//! every fetch client with `proxy: None`, so the flag never reached the wire
//! and nothing tunnelled.
//!
//! This module is the single place that turns the process's own launch
//! arguments (the CLI's per-child rotation) into the [`ProxyServer`] the net
//! clients must carry, and exposes the three call-site helpers the dispatch
//! layer uses when it builds a `kyvelix_net::Client`:
//!
//! * [`apply_to`] — set `proxy` + `proxy_bypass` on a `ClientConfig`
//!   (the document fetch and every pooled subresource fetch);
//! * [`pool_tag`] — the key suffix that keeps a per-identity subresource pool
//!   from ever mixing connections opened under different proxies (readme
//!   §16.1.6: cross-identity/cross-proxy reuse = correlation leak);
//! * [`proxy_chain`] — the `core::ProxyChain` for `ContextOpts` /
//!   `Target.createBrowserContext`.
//!
//! ## Default is inert (byte-identical no-proxy path)
//!
//! With no `--proxy` / `--proxy-server` flag and no `KYVELIX_PROXY` env var,
//! [`config`] is `ProxyConfig::default()` (`server: None`), so [`apply_to`]
//! leaves `cfg.proxy == None` — the exact pre-WKA41 client. Nothing in this
//! module allocates or touches the network on that path.
//!
//! ## What is wired where
//!
//! * `crates/cdp/src/server.rs::CdpServer::new` calls [`init_from_process`]
//!   once, so the global config is populated at boot from the process's own
//!   argv/env — the "browser reads its own `--proxy-server`" pattern Chrome
//!   uses.
//! * The dispatch-side call sites (document client + subresource pool +
//!   `ContextOpts`) are the remaining 3-line edits; they live in
//!   `dispatch.rs`, which a concurrent wave owns this round, so they are
//!   specified (not applied) in the WKA41 report. Until they land this module
//!   is dormant-but-tested, and the no-proxy behaviour is unchanged.

use std::sync::OnceLock;

use kyvelix_core::proxy::ProxyChain;
use kyvelix_core::ProxyServer;

/// Resolved proxy configuration for the process.
#[derive(Debug, Clone, Default)]
pub struct ProxyConfig {
    /// The single proxy this engine process routes through (`None` = direct).
    pub server: Option<ProxyServer>,
    /// `no_proxy` / `--proxy-bypass-list` entries.
    pub bypass: Vec<String>,
}

impl ProxyConfig {
    /// True when a proxy is configured (the only case that changes behaviour).
    pub fn is_active(&self) -> bool {
        self.server.is_some()
    }
}

static CONFIG: OnceLock<ProxyConfig> = OnceLock::new();

/// Parse one proxy URL (`http://[user:pass@]host:port`, `https://…`,
/// `socks5://…`) into a [`ProxyServer`], surfacing the net-layer error as a
/// `String` for the boot log.
pub fn parse(value: &str) -> Result<ProxyServer, String> {
    kyvelix_net::proxy::parse_proxy_url(value).map_err(|e| e.to_string())
}

/// Split a comma/whitespace-separated bypass list (`a.com,b.com`).
fn split_bypass(raw: &str) -> Vec<String> {
    raw.split([',', ' ', '\t', '\n'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

/// Extract `--name value` / `--name=value` from an argument list.
fn arg_value(args: &[String], name: &str) -> Option<String> {
    let eq = format!("{name}=");
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if a == name {
            if let Some(v) = args.get(i + 1) {
                if !v.starts_with("--") {
                    return Some(v.clone());
                }
            }
            return None;
        }
        if let Some(v) = a.strip_prefix(eq.as_str()) {
            if !v.is_empty() {
                return Some(v.to_string());
            }
        }
        i += 1;
    }
    None
}

/// Build a [`ProxyConfig`] from a raw argument list + env lookups.
///
/// Precedence: `KYVELIX_PROXY` env (explicit, used by tests/embedding) wins
/// over `--proxy`, which wins over `--proxy-server`. Bypass comes from
/// `KYVELIX_PROXY_BYPASS` env or `--proxy-bypass-list`. A malformed URL logs a
/// warning and falls back to DIRECT (never fails the boot: a bad proxy must
/// not wedge the engine).
pub fn config_from(
    args: &[String],
    env_proxy: Option<&str>,
    env_bypass: Option<&str>,
) -> ProxyConfig {
    let proxy_src = env_proxy
        .map(str::to_string)
        .or_else(|| arg_value(args, "--proxy"))
        .or_else(|| arg_value(args, "--proxy-server"));
    let server = match proxy_src.as_deref() {
        Some(url) if !url.is_empty() => match parse(url) {
            Ok(ps) => Some(ps),
            Err(e) => {
                tracing::warn!("[WKA41] ignoring malformed --proxy {url:?}: {e}");
                None
            }
        },
        _ => None,
    };
    let bypass = env_bypass
        .map(split_bypass)
        .filter(|v| !v.is_empty())
        .or_else(|| arg_value(args, "--proxy-bypass-list").map(|s| split_bypass(&s)))
        .unwrap_or_default();
    ProxyConfig { server, bypass }
}

/// Resolve the process-wide config from the real argv/env, once.
///
/// Idempotent: subsequent calls return the already-initialized value (a proxy
/// is a per-process launch decision; runtime rotation happens by spawning a
/// new engine, which is exactly how the scrape CLI rotates).
pub fn init_from_process() -> &'static ProxyConfig {
    CONFIG.get_or_init(|| {
        let args: Vec<String> = std::env::args_os()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        let env_proxy = std::env::var("KYVELIX_PROXY").ok();
        let env_bypass = std::env::var("KYVELIX_PROXY_BYPASS").ok();
        let cfg = config_from(&args, env_proxy.as_deref(), env_bypass.as_deref());
        if let Some(ps) = &cfg.server {
            tracing::info!(
                "[WKA41] outbound proxy configured: {}://{}:{} bypass={:?}",
                proxy_scheme_name(ps),
                ps.host,
                ps.port,
                cfg.bypass
            );
        }
        cfg
    })
}

/// The process-wide resolved config.
pub fn config() -> &'static ProxyConfig {
    init_from_process()
}

/// The configured proxy, if any.
pub fn global_proxy() -> Option<ProxyServer> {
    config().server.clone()
}

fn proxy_scheme_name(ps: &ProxyServer) -> &'static str {
    use kyvelix_core::proxy::ProxyType;
    match &ps.proxy_type {
        ProxyType::Http => "http",
        ProxyType::Https => "https",
        ProxyType::Socks4 => "socks4",
        ProxyType::Socks5 => "socks5",
        ProxyType::NoProxy => "direct",
    }
}

/// Apply `c` to a net client config (the document fetch + every subresource
/// fetch go through this). A `None` server leaves the config untouched.
pub fn apply_config(cfg: &mut kyvelix_net::ClientConfig, c: &ProxyConfig) {
    if let Some(server) = &c.server {
        cfg.proxy = Some(server.clone());
        cfg.proxy_bypass = c.bypass.clone();
    }
}

/// Apply the process-wide config to a net client config.
pub fn apply_to(cfg: &mut kyvelix_net::ClientConfig) {
    apply_config(cfg, config());
}

/// The pool-key suffix for a config: `None` when direct, otherwise the
/// scheme-qualified `host:port` tag (`http://127.0.0.1:3128`). Callers append
/// this to their identity key **only when it is `Some`**, so the no-proxy key
/// stays byte-identical to today's.
pub fn pool_tag_for(c: &ProxyConfig) -> Option<String> {
    c.server.as_ref().map(kyvelix_net::proxy::pool_tag)
}

/// The process-wide pool-key suffix (see [`pool_tag_for`]).
pub fn pool_tag() -> Option<String> {
    pool_tag_for(config())
}

/// Build the `core::ProxyChain` for `ContextOpts` / `Target.createBrowserContext`
/// (`None` when direct).
pub fn proxy_chain_for(c: &ProxyConfig) -> Option<ProxyChain> {
    let server = c.server.clone()?;
    let mut chain = ProxyChain::new();
    chain.add_server(server);
    for b in &c.bypass {
        chain.add_bypass(b.clone());
    }
    Some(chain)
}

/// The process-wide proxy chain (see [`proxy_chain_for`]).
pub fn proxy_chain() -> Option<ProxyChain> {
    proxy_chain_for(config())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::{Arc, Mutex};

    #[test]
    fn parse_accepts_http_https_socks_and_credentials() {
        let p = parse("http://user:pass@127.0.0.1:3128").unwrap();
        assert_eq!(p.host, "127.0.0.1");
        assert_eq!(p.port, 3128);
        assert_eq!(p.username.as_deref(), Some("user"));
        assert_eq!(p.password.as_deref(), Some("pass"));
        assert_eq!(parse("https://p.example:8443").unwrap().port, 8443);
        assert_eq!(parse("socks5://p.example").unwrap().port, 1080);
        assert!(parse("not a url").is_err());
    }

    #[test]
    fn default_config_is_inert() {
        let c = ProxyConfig::default();
        assert!(!c.is_active());
        let mut cfg = kyvelix_net::ClientConfig::default();
        apply_config(&mut cfg, &c);
        assert!(cfg.proxy.is_none(), "no proxy -> untouched client");
        assert!(cfg.proxy_bypass.is_empty());
        assert_eq!(pool_tag_for(&c), None);
        assert!(proxy_chain_for(&c).is_none());
    }

    #[test]
    fn apply_config_sets_proxy_and_bypass() {
        let ps = parse("http://127.0.0.1:3128").unwrap();
        let c = ProxyConfig {
            server: Some(ps),
            bypass: vec!["example.com".into(), "<local>".into()],
        };
        let mut cfg = kyvelix_net::ClientConfig::default();
        apply_config(&mut cfg, &c);
        let got = cfg.proxy.as_ref().expect("proxy set");
        assert_eq!(got.host, "127.0.0.1");
        assert_eq!(got.port, 3128);
        assert_eq!(cfg.proxy_bypass, vec!["example.com", "<local>"]);
        assert_eq!(pool_tag_for(&c).as_deref(), Some("http://127.0.0.1:3128"));
        let chain = proxy_chain_for(&c).expect("chain");
        assert_eq!(chain.servers.len(), 1);
        assert_eq!(chain.bypass_list.len(), 2);
    }

    #[test]
    fn config_from_precedence_env_over_flag_and_bypass_parsing() {
        let args = vec![
            "kyvelix".to_string(),
            "--remote-debugging-port".to_string(),
            "9700".to_string(),
            "--proxy".to_string(),
            "http://flagproxy:8080".to_string(),
            "--proxy-bypass-list".to_string(),
            "a.com,b.com".to_string(),
        ];
        // Flag path (no env).
        let c = config_from(&args, None, None);
        assert_eq!(c.server.as_ref().unwrap().host, "flagproxy");
        assert_eq!(c.bypass, vec!["a.com", "b.com"]);
        // Env wins over the flag.
        let c = config_from(&args, Some("http://envproxy:3129"), None);
        assert_eq!(c.server.as_ref().unwrap().host, "envproxy");
        // `--proxy=URL` form.
        let eq = vec![
            "kyvelix".to_string(),
            "--proxy=http://eqproxy:81".to_string(),
        ];
        assert_eq!(config_from(&eq, None, None).server.unwrap().host, "eqproxy");
        // Malformed -> direct, never panics.
        let bad = vec![
            "kyvelix".to_string(),
            "--proxy".to_string(),
            "garbage".to_string(),
        ];
        assert!(config_from(&bad, None, None).server.is_none());
    }

    #[test]
    fn parsed_proxy_drives_a_real_connect_handshake() {
        // A loopback "proxy" that records the CONNECT line, answers 200, then
        // echoes one payload — proving the ProxyServer this module builds is a
        // working CONNECT endpoint (the tunnel the document/subresource
        // clients will use).
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen2 = Arc::clone(&seen);
        let handle = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut buf = Vec::new();
            let mut tmp = [0u8; 256];
            while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = s.read(&mut tmp).unwrap();
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&tmp[..n]);
            }
            let head = String::from_utf8_lossy(&buf).to_string();
            let first = head.lines().next().unwrap_or("").to_string();
            seen2.lock().unwrap().push(first);
            s.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
                .unwrap();
            // Echo one payload chunk over the tunnel.
            let mut p = [0u8; 4];
            if s.read(&mut p).unwrap_or(0) > 0 {
                let _ = s.write_all(&p);
            }
        });

        let ps = parse(&format!("http://127.0.0.1:{port}")).unwrap();
        let c = ProxyConfig {
            server: Some(ps),
            bypass: Vec::new(),
        };
        let mut cfg = kyvelix_net::ClientConfig::default();
        apply_config(&mut cfg, &c);
        let server = cfg.proxy.clone().expect("proxy on cfg");

        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        kyvelix_net::proxy::http_connect(&mut stream, &server, "example.test", 443)
            .expect("CONNECT succeeds");
        stream.write_all(b"ping").unwrap();
        let mut back = [0u8; 4];
        stream.read_exact(&mut back).unwrap();
        assert_eq!(&back, b"ping", "tunnel echoes payload");
        handle.join().unwrap();
        assert_eq!(
            seen.lock().unwrap().first().map(String::as_str),
            Some("CONNECT example.test:443 HTTP/1.1"),
            "the parsed proxy drove a real CONNECT to the target authority"
        );
    }
}
