use url::Url;
use serde::{Serialize, Deserialize};

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Origin {
    pub scheme: String,
    pub host: String,
    pub port: u16,
}

impl Origin {
    pub fn new(scheme: String, host: String, port: u16) -> Self {
        Self { scheme, host, port }
    }

    pub fn from_url(url: &Url) -> Option<Self> {
        let scheme = url.scheme().to_string();
        let host = url.host_str()?.to_string();
        let port = url.port_or_known_default()?;
        Some(Self::new(scheme, host, port))
    }

    pub fn opaque() -> Self {
        Self {
            scheme: "null".to_string(),
            host: "".to_string(),
            port: 0,
        }
    }

    pub fn is_opaque(&self) -> bool {
        self.scheme == "null"
    }

    pub fn same_origin(&self, other: &Origin) -> bool {
        self == other
    }

    pub fn serialize(&self) -> String {
        if self.is_opaque() {
            "null".to_string()
        } else {
            format!("{}://{}:{}", self.scheme, self.host, self.port)
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Site {
    pub scheme: String,
    pub registrable_domain: String,
}

impl Site {
    pub fn from_origin(origin: &Origin) -> Self {
        Self {
            scheme: origin.scheme.clone(),
            registrable_domain: origin.host.clone(),
        }
    }

    pub fn same_site(&self, other: &Site) -> bool {
        self == other
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct OpaqueOrigin {
    pub id: u64,
}

impl OpaqueOrigin {
    pub fn new() -> Self {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(1);
        Self {
            id: COUNTER.fetch_add(1, Ordering::SeqCst),
        }
    }
}

impl Default for OpaqueOrigin {
    fn default() -> Self {
        Self::new()
    }
}