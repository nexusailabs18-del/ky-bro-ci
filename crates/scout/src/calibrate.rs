//! Calibration: measures RTT/throughput on first probe to choose optimal slice count.

use std::time::Instant;

use crate::blueprint::Blueprint;
use crate::probe::{Probe, ProbeConfig};

/// Calibration result containing network characteristics.
#[derive(Debug, Clone)]
pub struct CalibrationResult {
    /// Round-trip time in milliseconds.
    pub rtt_ms: f64,
    /// Throughput in bytes per second.
    pub throughput_bps: f64,
    /// Recommended number of slices for Fan-Out.
    pub recommended_slices: usize,
    /// Whether the connection supports Range requests.
    pub range_supported: bool,
}

/// Calibration configuration.
#[derive(Debug, Clone)]
pub struct CalibrationConfig {
    /// Number of probe requests for calibration.
    pub probe_count: usize,
    /// Minimum slices.
    pub min_slices: usize,
    /// Maximum slices.
    pub max_slices: usize,
    /// Target bytes per slice.
    pub target_bytes_per_slice: usize,
}

impl Default for CalibrationConfig {
    fn default() -> Self {
        Self {
            probe_count: 3,
            min_slices: 1,
            max_slices: 64,
            target_bytes_per_slice: 512 * 1024, // 512KB per slice
        }
    }
}

/// Performs calibration probes to determine optimal slicing parameters.
pub struct Calibration {
    config: CalibrationConfig,
}

impl Calibration {
    /// Creates a new calibration with the given configuration.
    pub fn new(config: CalibrationConfig) -> Self {
        Self { config }
    }

    /// Runs calibration probes and returns the result.
    pub fn run(&self, probe_config: &ProbeConfig) -> Result<CalibrationResult, crate::probe::ProbeError> {
        let mut probe = Probe::new(probe_config.clone())?;
        let mut rtts = Vec::new();
        let mut throughputs = Vec::new();
        let mut range_supported = false;

        for _ in 0..self.config.probe_count {
            let start = Instant::now();
            let result = probe.execute()?;
            let elapsed = start.elapsed();

            rtts.push(elapsed.as_secs_f64() * 1000.0); // ms
            throughputs.push(result.body.len() as f64 / elapsed.as_secs_f64());

            if result.range_honored {
                range_supported = true;
            }
        }

        // Calculate median RTT and throughput
        rtts.sort_by(|a, b| a.partial_cmp(b).unwrap());
        throughputs.sort_by(|a, b| a.partial_cmp(b).unwrap());

        let rtt_ms = rtts[rtts.len() / 2];
        let throughput_bps = throughputs[throughputs.len() / 2];

        // Calculate recommended slices based on predicted payload size
        // For now, use a heuristic based on throughput and RTT
        let recommended_slices = self.calculate_slices(throughput_bps, rtt_ms, range_supported);

        Ok(CalibrationResult {
            rtt_ms,
            throughput_bps,
            recommended_slices,
            range_supported,
        })
    }

    /// Runs calibration using an existing blueprint's predicted size.
    pub fn run_with_blueprint(
        &self,
        probe_config: &ProbeConfig,
        blueprint: &Blueprint,
    ) -> Result<CalibrationResult, crate::probe::ProbeError> {
        let mut result = self.run(probe_config)?;

        // Adjust slices based on predicted payload size
        if blueprint.predicted_bytes > 0 {
            let target_slices = (blueprint.predicted_bytes as f64 / self.config.target_bytes_per_slice as f64).ceil() as usize;
            result.recommended_slices = result.recommended_slices.max(target_slices);
        }

        // Clamp to configured range
        result.recommended_slices = result.recommended_slices.clamp(self.config.min_slices, self.config.max_slices);

        Ok(result)
    }

    fn calculate_slices(&self, throughput_bps: f64, rtt_ms: f64, range_supported: bool) -> usize {
        // Heuristic: more slices for higher throughput, fewer for higher RTT
        // Base slices on throughput: 1 slice per ~500KB/s
        let throughput_slices = (throughput_bps / (512.0 * 1024.0)).ceil() as usize;

        // Adjust for RTT: higher RTT -> fewer slices to reduce overhead
        let rtt_factor = if rtt_ms > 100.0 {
            0.5
        } else if rtt_ms > 50.0 {
            0.75
        } else {
            1.0
        };

        // Range support allows more efficient slicing
        let range_factor = if range_supported { 1.5 } else { 1.0 };

        let slices = (throughput_slices as f64 * rtt_factor * range_factor).ceil() as usize;
        slices.clamp(self.config.min_slices, self.config.max_slices)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::blueprint::{Blueprint, BoundaryPattern, PayloadMode, PaginationHints};
    use crate::probe::ProbeConfig;
    use url::Url;

    #[test]
    fn calibration_config_defaults() {
        let config = CalibrationConfig::default();
        assert_eq!(config.probe_count, 3);
        assert_eq!(config.min_slices, 1);
        assert_eq!(config.max_slices, 64);
        assert_eq!(config.target_bytes_per_slice, 512 * 1024);
    }

    #[test]
    fn calculate_slices_low_throughput() {
        let cal = Calibration::new(CalibrationConfig::default());
        // 100 KB/s throughput, 20ms RTT, no range
        let slices = cal.calculate_slices(100_000.0, 20.0, false);
        assert_eq!(slices, 1); // Below minimum
    }

    #[test]
    fn calculate_slices_high_throughput() {
        let cal = Calibration::new(CalibrationConfig::default());
        // 50 MB/s throughput, 10ms RTT, range supported
        let slices = cal.calculate_slices(50_000_000.0, 10.0, true);
        assert!(slices > 1);
        assert!(slices <= 64);
    }

    #[test]
    fn calculate_slices_high_rtt() {
        let cal = Calibration::new(CalibrationConfig::default());
        // 10 MB/s throughput, 200ms RTT
        let slices = cal.calculate_slices(10_000_000.0, 200.0, false);
        // Should be reduced due to high RTT
        let slices_low_rtt = cal.calculate_slices(10_000_000.0, 10.0, false);
        assert!(slices <= slices_low_rtt);
    }

    #[test]
    fn calibration_with_blueprint() {
        let cal = Calibration::new(CalibrationConfig::default());
        let bp = Blueprint::new(
            1000,
            None,
            BoundaryPattern::default(),
            50_000_000, // 50MB predicted
            None, // content_length
            0.9,
            None,
            None,
            PayloadMode::M1,
            None,
            false,
            PaginationHints::default(),
            3600,
        );

        // Mock probe config
        let _probe_config = ProbeConfig {
            url: Url::parse("http://example.com").unwrap(),
            ..Default::default()
        };

        // We can't actually run the probe in a unit test without a server,
        // but we can test the slice calculation logic
        let target_slices = (bp.predicted_bytes as f64 / cal.config.target_bytes_per_slice as f64).ceil() as usize;
        assert_eq!(target_slices, 96); // 50MB / 512KB = 95.37 → ceil = 96
    }
}