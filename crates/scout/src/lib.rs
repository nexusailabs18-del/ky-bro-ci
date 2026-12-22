//! scout — Scout service: structural probe orchestration.
//!
//! Performs a single speculative request (Range: bytes=0-262143 or early abort at 256KB)
//! to analyze the response structure and produce a Blueprint for Fan-Out extraction.

pub mod blueprint;
pub mod cache;
pub mod calibrate;
pub mod delta;
pub mod probe;
pub mod scanner;
pub mod service;

pub use blueprint::{Blueprint, BlueprintKey, BoundaryPattern, PayloadMode};
pub use cache::BlueprintCache;
pub use calibrate::Calibration;
pub use delta::DeltaCrawl;
pub use probe::{Probe, ProbeConfig, ProbeError, ProbeResult};
pub use scanner::{Scanner, ScannerConfig, ScanResult};
pub use service::{Scout, ScoutError, ScoutTarget};