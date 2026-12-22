//! Probe: performs a single speculative HTTP request to analyze response structure.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use kyvelix_core::ProxyServer;
use net::{Client, ClientConfig, Request};
use url::Url;

use crate::scanner::{Scanner, ScannerConfig, ScanResult};
use thiserror::Error;

/// Configuration for a probe request.
#[derive(Debug, Clone)]
pub struct ProbeConfig {
    /// Target URL to probe.
    pub url: Url,
    /// HTTP method (default: GET).
    pub method: String,
    /// Request headers.
    pub headers: HashMap<String, String>,
    /// Maximum bytes to read from response body (default: 262144 = 256KB).
    pub probe_budget_bytes: usize,
    /// Optional proxy configuration.
    pub proxy: Option<ProxyServer>,
    /// Request timeout.
    pub timeout: Duration,
    /// Whether to attempt Range request first.
    pub try_range: bool,
}

impl Default for ProbeConfig {
    fn default() -> Self {
        Self {
            url: Url::parse("http://example.com").unwrap(),
            method: "GET".to_string(),
            headers: HashMap::new(),
            probe_budget_bytes: 262_144, // 256KB
            proxy: None,
            timeout: Duration::from_secs(10),
            try_range: true,
        }
    }
}

/// Result of a probe operation.
#[derive(Debug, Clone)]
pub struct ProbeResult {
    /// Response status code.
    pub status: u16,
    /// Response headers.
    pub headers: HashMap<String, String>,
    /// Response body (up to probe_budget_bytes).
    pub body: Vec<u8>,
    /// Whether the response was truncated.
    pub truncated: bool,
    /// Time taken for the request.
    pub elapsed: Duration,
    /// Whether Range request was honored.
    pub range_honored: bool,
    /// Content-Type from response.
    pub content_type: Option<String>,
    /// Content-Length from response (if present).
    pub content_length: Option<u64>,
    /// ETag from response (if present).
    pub etag: Option<String>,
    /// Last-Modified from response (if present).
    pub last_modified: Option<String>,
    /// Accept-Ranges header value (if present).
    pub accept_ranges: Option<String>,
}

/// Errors that can occur during probing.
#[derive(Debug, Error)]
pub enum ProbeError {
    #[error("network error: {0}")]
    Network(#[from] net::error::NetError),
    #[error("invalid URL: {0}")]
    InvalidUrl(String),
    #[error("timeout after {0:?}")]
    Timeout(Duration),
    #[error("HTTP error: {0}")]
    Http(u16),
    #[error("scanner error: {0}")]
    Scanner(#[from] crate::scanner::ScannerError),
}

/// Performs a probe request and returns the result.
pub struct Probe {
    client: Client,
    pub config: ProbeConfig,
}

impl Probe {
    /// Creates a new probe with the given configuration.
    pub fn new(config: ProbeConfig) -> Result<Self, ProbeError> {
        let client_config = ClientConfig {
            proxy: config.proxy.clone(),
            tls: net::tls::TlsConfig::default(),
            max_redirects: 5,
            connect_timeout: config.timeout,
            read_timeout: config.timeout,
            dns_pin: HashMap::new(),
            // KYVELIX-W95A build unblock: net::client::ClientConfig gained
            // `h3_enabled` / `quic` (KYVELIX-W98A). Scout's probe path is
            // TCP-only and frozen, so H3 stays off and the QUIC knobs keep
            // their defaults -- byte-for-byte the pre-W98A behaviour.
            h3_enabled: false,
            quic: Default::default(),
            // KYVELIX-W155A: net::client::ClientConfig gained a `no_proxy`
            // bypass list. Scout's probe path is TCP-only and frozen, so the
            // list stays empty -- byte-for-byte the pre-W155A behaviour (a
            // configured proxy is used for every origin).
            proxy_bypass: Vec::new(),
        };

        let client = Client::new(client_config)?;
        Ok(Self { client, config })
    }

    /// Executes the probe and returns the result.
    pub fn execute(&mut self) -> Result<ProbeResult, ProbeError> {
        let start = Instant::now();

        // Build the request
        let mut req = Request::get(self.config.url.clone());
        req.method = self.config.method.clone();

        // Add headers
        for (k, v) in &self.config.headers {
            req.headers.append(k.clone(), v.clone());
        }

        // Try Range request first if enabled
        let mut truncated = false;
        let mut headers = HashMap::new();
        let mut content_type = None;
        let mut content_length = None;
        let mut etag = None;
        let mut last_modified = None;
        let mut accept_ranges = None;

        if self.config.try_range {
            // Add Range header for first 256KB
            req.headers.append("Range", format!("bytes=0-{}", self.config.probe_budget_bytes - 1));
        }

        let (resp, _redirects) = self.client.fetch(req)?;

        let status = resp.status;
        let range_honored = resp.status == 206; // 206 Partial Content

        // Extract headers
        for (k, v) in resp.headers.iter() {
            headers.insert(k.to_string(), v.to_string());
            match k.to_ascii_lowercase().as_str() {
                "content-type" => content_type = Some(v.to_string()),
                "content-length" => content_length = v.parse().ok(),
                "etag" => etag = Some(v.to_string()),
                "last-modified" => last_modified = Some(v.to_string()),
                "accept-ranges" => accept_ranges = Some(v.to_string()),
                _ => {}
            }
        }

        // Read body up to budget
        let budget = self.config.probe_budget_bytes;
        let body = if resp.body.len() > budget {
            truncated = true;
            resp.body[..budget].to_vec()
        } else {
            resp.body
        };

        // If Range was not honored and we got full body, truncate
        let body = if !range_honored && body.len() > budget {
            truncated = true;
            body[..budget].to_vec()
        } else {
            body
        };

        let elapsed = start.elapsed();

        eprintln!("DEBUG PROBE: status={}, body_len={}, truncated={}, content_length={:?}", status, body.len(), truncated, content_length);
        eprintln!("DEBUG PROBE: body bytes={:?}", body);
        eprintln!("DEBUG PROBE: body={:?}", String::from_utf8_lossy(&body));

        Ok(ProbeResult {
            status,
            headers,
            body,
            truncated,
            elapsed,
            range_honored,
            content_type,
            content_length,
            etag,
            last_modified,
            accept_ranges,
        })
    }

    /// Executes a probe and scans the result in one call.
    pub fn execute_and_scan(&mut self, scanner_config: ScannerConfig) -> Result<ScanResult, ProbeError> {
        let result = self.execute()?;
        let mut scanner = Scanner::new(scanner_config);
        scanner.scan(&result).map_err(ProbeError::Scanner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread;

    fn start_test_server(response: &'static [u8]) -> (u16, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = thread::spawn(move || {
            for _ in 0..10 {
                if let Ok((mut stream, _)) = listener.accept() {
                    let mut buf = [0u8; 2048];
                    let _ = stream.read(&mut buf);
                    let _ = stream.write_all(response);
                    let _ = stream.flush();
                }
            }
        });
        (port, handle)
    }

    #[test]
    fn probe_basic() {
        let response = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 17\r\n\r\n{\"hello\":\"world\"}";
        let (port, _handle) = start_test_server(response);

        let url = Url::parse(&format!("http://127.0.0.1:{port}/")).unwrap();
        let config = ProbeConfig {
            url,
            probe_budget_bytes: 1024,
            ..Default::default()
        };

        let mut probe = Probe::new(config).unwrap();
        let result = probe.execute().unwrap();

        assert_eq!(result.status, 200);
        assert_eq!(result.content_type, Some("application/json".to_string()));
        assert!(result.body.starts_with(b"{\"hello\":\"world\"}"));
        assert!(!result.truncated);
    }

    #[test]
    fn probe_range_request() {
        // Server that honors Range requests
        let response = b"HTTP/1.1 206 Partial Content\r\nContent-Type: application/json\r\nContent-Range: bytes 0-9/100\r\nContent-Length: 10\r\n\r\n0123456789";
        let (port, _handle) = start_test_server(response);

        let url = Url::parse(&format!("http://127.0.0.1:{port}/")).unwrap();
        let config = ProbeConfig {
            url,
            probe_budget_bytes: 1024,
            try_range: true,
            ..Default::default()
        };

        let mut probe = Probe::new(config).unwrap();
        let result = probe.execute().unwrap();

        assert_eq!(result.status, 206);
        assert!(result.range_honored);
        assert_eq!(result.body, b"0123456789");
    }

    #[test]
    fn probe_truncation() {
        let long_body = "x".repeat(5000);
        let response = Box::leak(format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\n\r\n{}",
            long_body.len(),
            long_body
        ).into_boxed_str());
        let (port, _handle) = start_test_server(response.as_bytes());

        let url = Url::parse(&format!("http://127.0.0.1:{port}/")).unwrap();
        let config = ProbeConfig {
            url,
            probe_budget_bytes: 100,
            try_range: false,
            ..Default::default()
        };

        let mut probe = Probe::new(config).unwrap();
        let result = probe.execute().unwrap();

        assert_eq!(result.status, 200);
        assert!(result.truncated);
        assert_eq!(result.body.len(), 100);
    }

    #[test]
    fn probe_etag_and_last_modified() {
        let response = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nETag: \"abc123\"\r\nLast-Modified: Wed, 21 Oct 2015 07:28:00 GMT\r\nContent-Length: 2\r\n\r\n{}";
        let (port, _handle) = start_test_server(response);

        let url = Url::parse(&format!("http://127.0.0.1:{port}/")).unwrap();
        let config = ProbeConfig {
            url,
            ..Default::default()
        };

        let mut probe = Probe::new(config).unwrap();
        let result = probe.execute().unwrap();

        assert_eq!(result.etag, Some("\"abc123\"".to_string()));
        assert_eq!(result.last_modified, Some("Wed, 21 Oct 2015 07:28:00 GMT".to_string()));
    }
}