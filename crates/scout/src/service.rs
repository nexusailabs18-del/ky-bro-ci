//! Scout service: orchestrates probes, scanning, caching, and calibration.

use crate::blueprint::{Blueprint, BlueprintKey};
use crate::cache::BlueprintCache;
use crate::calibrate::{Calibration, CalibrationConfig, CalibrationResult};
use crate::delta::DeltaCrawl;
use crate::probe::{Probe, ProbeConfig};
use crate::scanner::{Scanner, ScannerConfig};
use thiserror::Error;
use url::Url;

/// Target for scout operation.
#[derive(Debug, Clone)]
pub struct ScoutTarget {
    pub url: Url,
    pub probe_config: Option<ProbeConfig>,
    pub force_refresh: bool,
}

/// Errors that can occur in the Scout service.
#[derive(Debug, Error)]
pub enum ScoutError {
    #[error("probe error: {0}")]
    Probe(#[from] crate::probe::ProbeError),
    #[error("scanner error: {0}")]
    Scanner(#[from] crate::scanner::ScannerError),
    #[error("invalid URL: {0}")]
    InvalidUrl(String),
    #[error("calibration failed: {0}")]
    Calibration(String),
}

/// Main Scout service.
pub struct Scout {
    cache: BlueprintCache,
    delta: DeltaCrawl,
    calibration: Calibration,
    scanner_config: ScannerConfig,
    default_probe_config: ProbeConfig,
}

impl Scout {
    /// Creates a new Scout service with default configuration.
    pub fn new() -> Self {
        Self {
            cache: BlueprintCache::new(1000),
            delta: DeltaCrawl::new(),
            calibration: Calibration::new(CalibrationConfig::default()),
            scanner_config: ScannerConfig::default(),
            default_probe_config: ProbeConfig::default(),
        }
    }

    /// Creates a new Scout service with custom configuration.
    pub fn with_config(
        cache_size: usize,
        scanner_config: ScannerConfig,
        calibration_config: CalibrationConfig,
        default_probe_config: ProbeConfig,
    ) -> Self {
        Self {
            cache: BlueprintCache::new(cache_size),
            delta: DeltaCrawl::new(),
            calibration: Calibration::new(calibration_config),
            scanner_config,
            default_probe_config,
        }
    }

    /// Performs a full scout operation: probe -> scan -> blueprint.
    pub fn probe(&self, target: ScoutTarget) -> Result<Blueprint, ScoutError> {
        let url = target.url.clone();
        let mut probe_config = target.probe_config.unwrap_or_else(|| self.default_probe_config.clone());
        probe_config.url = url.clone();

        // Check cache first (unless force_refresh)
        if !target.force_refresh {
            let key = BlueprintKey::from_url(&url, None, None);
            if let Some(cached) = self.cache.get(&key) {
                return Ok(cached);
            }
        }

        // Execute probe
        let mut probe = Probe::new(probe_config.clone())?;
        let probe_result = probe.execute()?;

        // Scan the result
        let mut scanner = Scanner::new(self.scanner_config.clone());
        let scan_result = scanner.scan(&probe_result)?;

        // Run calibration for slice count
        let _calibration_result = self.calibration.run_with_blueprint(&probe_config, &Blueprint::new(
            scan_result.item_count,
            scan_result.container_selector.clone(),
            scan_result.boundaries.clone(),
            probe_result.content_length.unwrap_or(probe_result.body.len() as u64),
            probe_result.content_length,
            scan_result.confidence,
            probe_result.etag.clone(),
            probe_result.last_modified.clone(),
            scan_result.mode_hint,
            probe_result.content_type.clone(),
            probe_result.range_honored,
            scan_result.pagination.clone(),
            3600,
        ))?;

        // Build blueprint
        let blueprint = Blueprint::new(
            scan_result.item_count,
            scan_result.container_selector,
            scan_result.boundaries,
            probe_result.content_length.unwrap_or(probe_result.body.len() as u64),
            probe_result.content_length,
            scan_result.confidence,
            probe_result.etag,
            probe_result.last_modified,
            scan_result.mode_hint,
            probe_result.content_type,
            probe_result.range_honored,
            scan_result.pagination,
            3600,
        );

        // Cache the blueprint using the same key as lookup (without validators)
        let key = BlueprintKey::from_url(&url, None, None);
        self.cache.put(key, blueprint.clone());

        Ok(blueprint)
    }

    /// Performs a delta crawl (conditional request).
    pub fn delta_crawl(&mut self, url: &str, probe_config: ProbeConfig) -> Result<crate::delta::DeltaResult, ScoutError> {
        self.delta.crawl(url, probe_config).map_err(ScoutError::Probe)
    }

    /// Runs calibration probes for a target.
    pub fn calibrate(&self, probe_config: &ProbeConfig) -> Result<CalibrationResult, ScoutError> {
        self.calibration.run(probe_config).map_err(|e| ScoutError::Calibration(e.to_string()))
    }

    /// Gets a cached blueprint.
    pub fn blueprint_cached(&self, key: &BlueprintKey) -> Option<Blueprint> {
        self.cache.get(key)
    }

    /// Invalidates a cached blueprint.
    pub fn invalidate(&self, key: &BlueprintKey) {
        self.cache.invalidate(key);
    }

    /// Returns the cache size.
    pub fn cache_size(&self) -> usize {
        self.cache.len()
    }
}

impl Default for Scout {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::blueprint::PayloadMode;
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
    fn scout_probe_json() {
        let response = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 36\r\nConnection: close\r\n\r\n{\"data\":[{\"id\":1},{\"id\":2},{\"id\":3}]}";
        let (port, _handle) = start_test_server(response);

        let url = Url::parse(&format!("http://127.0.0.1:{port}/")).unwrap();
        let target = ScoutTarget {
            url,
            probe_config: Some(ProbeConfig {
                try_range: false,
                ..Default::default()
            }),
            force_refresh: false,
        };

        let scout = Scout::new();
        let blueprint = scout.probe(target).unwrap();

        eprintln!("DEBUG: item_count = {}, body would be scanned here", blueprint.item_count);
        assert_eq!(blueprint.item_count, 3);
        assert!(blueprint.confidence > 0.5);
        assert_eq!(blueprint.mode_hint, PayloadMode::M1);
    }

    #[test]
    fn scout_caching() {
        let response = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nETag: \"abc\"\r\nContent-Length: 27\r\nConnection: close\r\n\r\n{\"data\":[{\"id\":1},{\"id\":2}]}";
        let (port, _handle) = start_test_server(response);

        let url = Url::parse(&format!("http://127.0.0.1:{port}/")).unwrap();
        let probe_config = Some(ProbeConfig {
            try_range: false,
            ..Default::default()
        });
        let target = ScoutTarget {
            url: url.clone(),
            probe_config: probe_config.clone(),
            force_refresh: false,
        };

        let scout = Scout::new();

        // First probe
        let bp1 = scout.probe(target.clone()).unwrap();
        assert_eq!(bp1.item_count, 2);

        // Second probe should use cache
        let bp2 = scout.probe(target).unwrap();
        assert_eq!(bp2.item_count, 2);
        assert_eq!(bp1.etag, bp2.etag);
    }

    #[test]
    fn scout_force_refresh() {
        let response = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nETag: \"v1\"\r\nContent-Length: 27\r\nConnection: close\r\n\r\n{\"data\":[{\"id\":1},{\"id\":2}]}";
        let (port, _handle) = start_test_server(response);

        let url = Url::parse(&format!("http://127.0.0.1:{port}/")).unwrap();
        let target = ScoutTarget {
            url: url.clone(),
            probe_config: Some(ProbeConfig {
                try_range: false,
                ..Default::default()
            }),
            force_refresh: false,
        };

        let scout = Scout::new();

        // First probe
        let bp1 = scout.probe(target.clone()).unwrap();

        // Force refresh
        let target_refresh = ScoutTarget {
            url,
            probe_config: Some(ProbeConfig {
                try_range: false,
                ..Default::default()
            }),
            force_refresh: true,
        };
        let bp2 = scout.probe(target_refresh).unwrap();

        // Both should succeed (cache bypassed)
        assert_eq!(bp1.item_count, bp2.item_count);
    }

    #[test]
    fn scout_invalidate() {
        let response = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nETag: \"abc\"\r\nContent-Length: 27\r\n\r\n{\"data\":[{\"id\":1},{\"id\":2}]}";
        let (port, _handle) = start_test_server(response);

        let url = Url::parse(&format!("http://127.0.0.1:{port}/")).unwrap();
        let target = ScoutTarget {
            url: url.clone(),
            probe_config: None,
            force_refresh: false,
        };

        let scout = Scout::new();
        let bp1 = scout.probe(target).unwrap();

        // Invalidate
        let key = bp1.cache_key(&url);
        scout.invalidate(&key);

        // Next probe should not use cache
        let bp2 = scout.probe(ScoutTarget {
            url,
            probe_config: None,
            force_refresh: false,
        }).unwrap();

        assert_eq!(bp1.item_count, bp2.item_count);
    }
}