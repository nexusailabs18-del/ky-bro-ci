use std::collections::HashMap;
use serde::{Deserialize, Serialize};
use url::Url;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ProxyType {
    Http,
    Https,
    Socks4,
    Socks5,
    NoProxy,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProxyServer {
    pub proxy_type: ProxyType,
    pub host: String,
    pub port: u16,
    pub username: Option<String>,
    pub password: Option<String>,
}

impl ProxyServer {
    pub fn new(proxy_type: ProxyType, host: String, port: u16) -> Self {
        Self {
            proxy_type,
            host,
            port,
            username: None,
            password: None,
        }
    }

    pub fn with_auth(mut self, username: String, password: String) -> Self {
        self.username = Some(username);
        self.password = Some(password);
        self
    }

    pub fn to_url(&self) -> Url {
        let scheme = match self.proxy_type {
            ProxyType::Http => "http",
            ProxyType::Https => "https",
            ProxyType::Socks4 => "socks4",
            ProxyType::Socks5 => "socks5",
            ProxyType::NoProxy => "noproxy",
        };
        Url::parse(&format!("{}://{}:{}", scheme, self.host, self.port)).unwrap()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProxyChain {
    pub servers: Vec<ProxyServer>,
    pub bypass_list: Vec<String>,
}

impl ProxyChain {
    pub fn new() -> Self {
        Self {
            servers: Vec::new(),
            bypass_list: Vec::new(),
        }
    }

    pub fn add_server(&mut self, server: ProxyServer) {
        self.servers.push(server);
    }

    pub fn add_bypass(&mut self, pattern: String) {
        self.bypass_list.push(pattern);
    }

    pub fn is_empty(&self) -> bool {
        self.servers.is_empty()
    }

    pub fn first(&self) -> Option<&ProxyServer> {
        self.servers.first()
    }
}

impl Default for ProxyChain {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProxyConfig {
    pub mode: ProxyMode,
    pub chain: Option<ProxyChain>,
    pub pac_url: Option<Url>,
    pub rules: HashMap<String, ProxyChain>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ProxyMode {
    Direct,
    AutoDetect,
    PacScript,
    FixedServers,
    System,
}

impl Default for ProxyConfig {
    fn default() -> Self {
        Self {
            mode: ProxyMode::Direct,
            chain: None,
            pac_url: None,
            rules: HashMap::new(),
        }
    }
}