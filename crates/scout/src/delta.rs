//! Delta-Crawl: conditional requests and change detection for efficient re-scraping.

use std::collections::HashMap;

use crate::blueprint::Blueprint;
use crate::probe::{Probe, ProbeConfig};
use url::Url;

/// Computes a normalized resource key from a URL (origin + path template, no port, no validators).
fn resource_key(url: &str) -> String {
    if let Ok(parsed) = Url::parse(url) {
        let origin = format!("{}://{}", parsed.scheme(), parsed.host_str().unwrap_or(""));
        let path = parsed.path().to_string();
        let path_template = path
            .split('/')
            .map(|seg| {
                if seg.parse::<u64>().is_ok() {
                    "*"
                } else {
                    seg
                }
            })
            .collect::<Vec<_>>()
            .join("/");
        format!("{}{}", origin, path_template)
    } else {
        url.to_string()
    }
}

/// Result of a delta crawl operation.
#[derive(Debug, Clone)]
pub enum DeltaResult {
    /// Content unchanged (304 Not Modified).
    Unchanged,
    /// Content changed - new blueprint and body.
    Changed {
        blueprint: Blueprint,
        body: Vec<u8>,
        etag: Option<String>,
        last_modified: Option<String>,
    },
    /// Content changed but no previous blueprint - full crawl needed.
    FirstCrawl {
        blueprint: Blueprint,
        body: Vec<u8>,
        etag: Option<String>,
        last_modified: Option<String>,
    },
    /// Error occurred during delta crawl.
    Error(String),
}

/// Delta-Crawl engine for efficient re-scraping.
pub struct DeltaCrawl {
    /// Cache of previous blueprints keyed by normalized resource key (origin + path template).
    blueprint_cache: HashMap<String, Blueprint>,
    /// Cache of previous response bodies for diffing (optional).
    body_cache: HashMap<String, Vec<u8>>,
}

impl DeltaCrawl {
    /// Creates a new DeltaCrawl engine.
    pub fn new() -> Self {
        Self {
            blueprint_cache: HashMap::new(),
            body_cache: HashMap::new(),
        }
    }

    /// Performs a delta crawl for the given URL.
    ///
    /// If a previous blueprint exists, sends conditional request (If-None-Match/If-Range).
    /// Returns DeltaResult indicating whether content changed.
    pub fn crawl(
        &mut self,
        url: &str,
        probe_config: ProbeConfig,
    ) -> Result<DeltaResult, crate::probe::ProbeError> {
        let mut probe = Probe::new(probe_config)?;

        let res_key = resource_key(url);

        // Check if we have a cached blueprint
        let cached_blueprint = self.blueprint_cache.get(&res_key).cloned();

        // Add conditional headers if we have cached validators
        if let Some(bp) = &cached_blueprint {
            if let Some(etag) = &bp.etag {
                probe.config.headers.insert("If-None-Match".to_string(), etag.clone());
            }
            if let Some(last_modified) = &bp.last_modified {
                probe.config.headers.insert("If-Modified-Since".to_string(), last_modified.clone());
            }
            // If-Range for Range requests
            if probe.config.try_range {
                if let Some(etag) = &bp.etag {
                    probe.config.headers.insert("If-Range".to_string(), etag.clone());
                }
            }
        }

        let result = probe.execute()?;

        match result.status {
            304 => {
                // Not modified
                Ok(DeltaResult::Unchanged)
            }
            200 | 206 => {
                // Content changed or first crawl
                let mut scanner = crate::scanner::Scanner::new(crate::scanner::ScannerConfig::default());
                let scan = scanner.scan(&result)?;

                let blueprint = Blueprint::new(
                    scan.item_count,
                    scan.container_selector,
                    scan.boundaries,
                    result.content_length.unwrap_or(result.body.len() as u64),
                    result.content_length,
                    scan.confidence,
                    result.etag.clone(),
                    result.last_modified.clone(),
                    scan.mode_hint,
                    result.content_type.clone(),
                    result.range_honored,
                    scan.pagination,
                    3600,
                );

                // Cache the new blueprint and body
                self.blueprint_cache.insert(res_key.clone(), blueprint.clone());
                self.body_cache.insert(res_key.clone(), result.body.clone());

                if cached_blueprint.is_some() {
                    Ok(DeltaResult::Changed {
                        blueprint,
                        body: result.body,
                        etag: result.etag,
                        last_modified: result.last_modified,
                    })
                } else {
                    Ok(DeltaResult::FirstCrawl {
                        blueprint,
                        body: result.body,
                        etag: result.etag,
                        last_modified: result.last_modified,
                    })
                }
            }
            status => {
                Err(crate::probe::ProbeError::Http(status))
            }
        }
    }

    /// Performs a delta crawl using an existing blueprint.
    pub fn crawl_with_blueprint(
        &mut self,
        url: &str,
        probe_config: ProbeConfig,
        previous_blueprint: &Blueprint,
    ) -> Result<DeltaResult, crate::probe::ProbeError> {
        // Manually set the cached blueprint
        let res_key = resource_key(url);
        self.blueprint_cache.insert(res_key, previous_blueprint.clone());
        self.crawl(url, probe_config)
    }

    /// Checks if content has changed without fetching full body (HEAD request).
    pub fn check_changed(&mut self, url: &str, probe_config: ProbeConfig) -> Result<bool, crate::probe::ProbeError> {
        let mut config = probe_config;
        config.method = "HEAD".to_string();
        config.probe_budget_bytes = 0;

        let mut probe = Probe::new(config)?;
        let result = probe.execute()?;

        let res_key = resource_key(url);
        if let Some(cached) = self.blueprint_cache.get(&res_key) {
            // Compare ETag
            if let (Some(cached_etag), Some(new_etag)) = (&cached.etag, &result.etag) {
                return Ok(cached_etag != new_etag);
            }
            // Compare Last-Modified
            if let (Some(cached_lm), Some(new_lm)) = (&cached.last_modified, &result.last_modified) {
                return Ok(cached_lm != new_lm);
            }
            // Compare Content-Length
            if let (Some(cached_cl), Some(new_cl)) = (cached.content_length, result.content_length) {
                return Ok(cached_cl != new_cl);
            }
        }

        // No cached validators - assume changed
        Ok(true)
    }

    /// Gets the cached blueprint for a URL.
    pub fn get_cached_blueprint(&self, url: &str) -> Option<&Blueprint> {
        let res_key = resource_key(url);
        self.blueprint_cache.get(&res_key)
    }

    /// Gets the cached body for a URL.
    pub fn get_cached_body(&self, url: &str) -> Option<&Vec<u8>> {
        let res_key = resource_key(url);
        self.body_cache.get(&res_key)
    }

    /// Clears the cache for a specific URL.
    pub fn invalidate(&mut self, url: &str) {
        let res_key = resource_key(url);
        self.blueprint_cache.remove(&res_key);
        self.body_cache.remove(&res_key);
    }

    /// Clears all caches.
    pub fn clear(&mut self) {
        self.blueprint_cache.clear();
        self.body_cache.clear();
    }
}

impl Default for DeltaCrawl {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::probe::ProbeConfig;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread;
    use url::Url;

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
    fn delta_crawl_first_crawl() {
        let response = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nETag: \"v1\"\r\nContent-Length: 27\r\nConnection: close\r\n\r\n{\"data\":[{\"id\":1},{\"id\":2}]}";
        let (port, _handle) = start_test_server(response);

        let url = format!("http://127.0.0.1:{port}/");
        let config = ProbeConfig {
            url: Url::parse(&url).unwrap(),
            try_range: false,
            ..Default::default()
        };

        let mut delta = DeltaCrawl::new();
        let result = delta.crawl(&url, config).unwrap();

        match result {
            DeltaResult::FirstCrawl { blueprint, etag, .. } => {
                assert_eq!(blueprint.item_count, 2);
                assert_eq!(etag, Some("\"v1\"".to_string()));
            }
            _ => panic!("Expected FirstCrawl"),
        }
    }

    #[test]
    fn delta_crawl_unchanged() {
        let response = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nETag: \"v1\"\r\nContent-Length: 27\r\nConnection: close\r\n\r\n{\"data\":[{\"id\":1},{\"id\":2}]}";
        let (port, _handle) = start_test_server(response);

        let url = format!("http://127.0.0.1:{port}/");
        let config = ProbeConfig {
            url: Url::parse(&url).unwrap(),
            try_range: false,
            ..Default::default()
        };

        let mut delta = DeltaCrawl::new();

        // First crawl
        let _ = delta.crawl(&url, config.clone()).unwrap();

        // Second crawl with same ETag - server returns 304
        let response_304 = b"HTTP/1.1 304 Not Modified\r\nETag: \"v1\"\r\nConnection: close\r\n\r\n";
        let (port2, _handle2) = start_test_server(response_304);
        let url2 = format!("http://127.0.0.1:{port2}/");
        let config2 = ProbeConfig {
            url: Url::parse(&url2).unwrap(),
            try_range: false,
            ..Default::default()
        };

        let result = delta.crawl(&url2, config2).unwrap();
        match result {
            DeltaResult::Unchanged => {}
            _ => panic!("Expected Unchanged"),
        }
    }

    #[test]
    fn delta_crawl_changed() {
        let response_v1 = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nETag: \"v1\"\r\nContent-Length: 27\r\nConnection: close\r\n\r\n{\"data\":[{\"id\":1},{\"id\":2}]}";
        let (port, _handle) = start_test_server(response_v1);

        let url = format!("http://127.0.0.1:{port}/");
        let config = ProbeConfig {
            url: Url::parse(&url).unwrap(),
            try_range: false,
            ..Default::default()
        };

        let mut delta = DeltaCrawl::new();

        // First crawl
        let _ = delta.crawl(&url, config.clone()).unwrap();

        // Second crawl with different ETag - server returns 200 with new content
        let response_v2 = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nETag: \"v2\"\r\nContent-Length: 36\r\nConnection: close\r\n\r\n{\"data\":[{\"id\":1},{\"id\":2},{\"id\":3}]}";
        let (port2, _handle2) = start_test_server(response_v2);
        let url2 = format!("http://127.0.0.1:{port2}/");
        let config2 = ProbeConfig {
            url: Url::parse(&url2).unwrap(),
            try_range: false,
            ..Default::default()
        };

        let result = delta.crawl(&url2, config2).unwrap();
        match result {
            DeltaResult::Changed { blueprint, etag, .. } => {
                assert_eq!(blueprint.item_count, 3);
                assert_eq!(etag, Some("\"v2\"".to_string()));
            }
            _ => panic!("Expected Changed"),
        }
    }

    #[test]
    fn delta_crawl_check_changed() {
        let response = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nETag: \"v1\"\r\nContent-Length: 18\r\nConnection: close\r\n\r\n{\"data\":[{\"id\":1}]}";
        let (port, _handle) = start_test_server(response);

        let url = format!("http://127.0.0.1:{port}/");
        let config = ProbeConfig {
            url: Url::parse(&url).unwrap(),
            try_range: false,
            ..Default::default()
        };

        let mut delta = DeltaCrawl::new();
        let _ = delta.crawl(&url, config.clone()).unwrap();

        // Check with same ETag - should return false (not changed)
        let response_same = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nETag: \"v1\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
        let (port2, _handle2) = start_test_server(response_same);
        let url2 = format!("http://127.0.0.1:{port2}/");
        let config2 = ProbeConfig {
            url: Url::parse(&url2).unwrap(),
            try_range: false,
            ..Default::default()
        };

        let changed = delta.check_changed(&url2, config2).unwrap();
        assert!(!changed);

        // Check with different ETag - should return true (changed)
        let response_diff = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nETag: \"v2\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
        let (port3, _handle3) = start_test_server(response_diff);
        let url3 = format!("http://127.0.0.1:{port3}/");
        let config3 = ProbeConfig {
            url: Url::parse(&url3).unwrap(),
            try_range: false,
            ..Default::default()
        };

        let changed = delta.check_changed(&url3, config3).unwrap();
        assert!(changed);
    }
}