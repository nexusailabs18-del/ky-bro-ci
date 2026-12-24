//! Quota management and spoofed estimator.
//!
//! # KYVELIX-W754A — page-visible `navigator.storage.estimate()`
//!
//! Chrome derives an origin's storage quota from the **volume** the profile
//! lives on, not from a constant: it reports `floor(0.6 × volume_bytes)`.
//! Verified against Chrome-for-Testing 131.0.6778.204 on this host
//! (`statvfs("/")` → `f_blocks × f_frsize` = 664,550,739,968 B, and Chrome's
//! `navigator.storage.estimate().quota` = 398,730,443,980 =
//! `0.6 × 664,550,739,968` exactly), with `usage` **0** on a fresh profile.
//!
//! The previous default (a fixed 100 MiB quota with 1 MiB already "used")
//! was both implausible in magnitude and wrong for a fresh profile — a
//! one-probe tell. [`default_quota_bytes`] now returns the same disk-derived
//! value Chrome would, so the number is persona-blind and host-coherent, and
//! [`QuotaManager::get_spoofed_estimate`] reports zero usage until storage is
//! actually written. A persona/profile may still pin an explicit estimate via
//! [`QuotaManager::set_spoofed_estimate`], and
//! `KYVELIX_STORAGE_QUOTA_BYTES` overrides the derivation (tests, CI pins).

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use kyvelix_core::security::origin::Origin;
use serde::{Deserialize, Serialize};

use crate::{Error, Result};

/// KYVELIX-W754A: fraction of the volume Chrome grants as a quota (3/5).
pub const CHROME_QUOTA_NUM: u64 = 3;
/// KYVELIX-W754A: denominator of [`CHROME_QUOTA_NUM`].
pub const CHROME_QUOTA_DEN: u64 = 5;

/// KYVELIX-W754A: volume size assumed when `statvfs` is unavailable
/// (1 TiB ⇒ a 644 GB quota, the shape Chrome reports on a large machine).
pub const FALLBACK_VOLUME_BYTES: u64 = 1024 * 1024 * 1024 * 1024;

/// KYVELIX-W754A: environment override for the derived quota, in bytes.
pub const QUOTA_BYTES_ENV: &str = "KYVELIX_STORAGE_QUOTA_BYTES";

/// Chrome's quota model: 60 % of the volume, floored to whole bytes.
///
/// Pinned by measurement — see the module docs: Chrome 131 reported
/// 398,730,443,980 on a 664,550,739,968 B volume.
pub fn chrome_quota_from_disk(volume_bytes: u64) -> u64 {
    ((volume_bytes as u128 * CHROME_QUOTA_NUM as u128) / CHROME_QUOTA_DEN as u128) as u64
}

/// Total size of the volume holding the storage root, in bytes.
///
/// The storage root is `KYVELIX_STORAGE_DIR` when set (the same variable
/// [`crate::resolve_storage_dir`] honours), else the process working
/// directory, else `/`. Cached: `navigator.storage.estimate()` is not a hot
/// path, but the answer cannot change for a live process.
#[cfg(unix)]
fn volume_bytes() -> Option<u64> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::path::PathBuf;

    let root = match std::env::var_os(crate::STORAGE_DIR_ENV) {
        Some(v) if !v.is_empty() => PathBuf::from(v),
        _ => std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/")),
    };
    let c = CString::new(root.as_os_str().as_bytes()).ok()?;
    // SAFETY: `c` is a valid NUL-terminated path and `st` is a plain
    // `statvfs` out-parameter fully owned by this frame.
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c.as_ptr(), &mut st) } != 0 {
        return None;
    }
    let block: u64 = if st.f_frsize > 0 {
        st.f_frsize as u64
    } else {
        st.f_bsize as u64
    };
    let total = (st.f_blocks as u64).checked_mul(block)?;
    (total > 0).then_some(total)
}

#[cfg(not(unix))]
fn volume_bytes() -> Option<u64> {
    None
}

fn cached_volume_bytes() -> Option<u64> {
    static VOLUME: OnceLock<Option<u64>> = OnceLock::new();
    *VOLUME.get_or_init(volume_bytes)
}

/// Resolve the page-visible quota from an (optional) volume size and an
/// (optional) explicit override. Pure, so it is unit-testable without env.
pub fn resolve_quota(volume_bytes: Option<u64>, override_bytes: Option<u64>) -> u64 {
    if let Some(v) = override_bytes.filter(|v| *v > 0) {
        return v;
    }
    chrome_quota_from_disk(volume_bytes.unwrap_or(FALLBACK_VOLUME_BYTES))
}

/// KYVELIX-W754A: the quota `navigator.storage.estimate()` reports when no
/// persona/profile estimate is pinned — disk-derived, as Chrome's is.
pub fn default_quota_bytes() -> u64 {
    let override_bytes = std::env::var(QUOTA_BYTES_ENV)
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok());
    resolve_quota(cached_volume_bytes(), override_bytes)
}

/// Storage types for quota tracking.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum StorageType {
    LocalStorage,
    SessionStorage,
    IndexedDB,
    CacheStorage,
    Cookies,
    ServiceWorker,
    FileSystem,
}

/// Bitmask for storage types (for clear operations).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StorageMask(pub u32);

impl StorageMask {
    pub const LOCAL_STORAGE: Self = Self(1 << 0);
    pub const SESSION_STORAGE: Self = Self(1 << 1);
    pub const INDEXED_DB: Self = Self(1 << 2);
    pub const CACHE_STORAGE: Self = Self(1 << 3);
    pub const COOKIES: Self = Self(1 << 4);
    pub const SERVICE_WORKER: Self = Self(1 << 5);
    pub const FILE_SYSTEM: Self = Self(1 << 6);
    pub const ALL: Self = Self(0xFF);

    pub fn contains(&self, ty: StorageType) -> bool {
        let bit = match ty {
            StorageType::LocalStorage => 0,
            StorageType::SessionStorage => 1,
            StorageType::IndexedDB => 2,
            StorageType::CacheStorage => 3,
            StorageType::Cookies => 4,
            StorageType::ServiceWorker => 5,
            StorageType::FileSystem => 6,
        };
        (self.0 & (1 << bit)) != 0
    }
}

impl std::ops::BitOr for StorageMask {
    type Output = Self;
    fn bitor(self, rhs: Self) -> Self::Output {
        Self(self.0 | rhs.0)
    }
}

impl std::ops::BitOrAssign for StorageMask {
    fn bitor_assign(&mut self, rhs: Self) {
        self.0 |= rhs.0;
    }
}

/// Quota report for an origin.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OriginQuota {
    pub origin: String,
    pub usage: HashMap<StorageType, u64>,
    pub quota: HashMap<StorageType, u64>,
}

/// Global quota report.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QuotaReport {
    pub origins: Vec<OriginQuota>,
    pub total_usage: u64,
    pub total_quota: u64,
}

impl Default for QuotaReport {
    fn default() -> Self {
        Self {
            origins: Vec::new(),
            total_usage: 0,
            total_quota: 0,
        }
    }
}

/// Quota manager with per-origin tracking and spoofed estimator.
pub struct QuotaManager {
    // Per-origin, per-storage-type usage in bytes
    usage: Mutex<HashMap<String, HashMap<StorageType, u64>>>,
    // Per-origin, per-storage-type quota limits
    quotas: Mutex<HashMap<String, HashMap<StorageType, u64>>>,
    // Persona-coherent spoofed values
    spoofed_estimate: Mutex<Option<SpoofedEstimate>>,
}

#[derive(Debug, Clone)]
struct SpoofedEstimate {
    quota: u64,
    usage: u64,
    usage_details: HashMap<StorageType, u64>,
}

impl QuotaManager {
    pub fn new() -> Self {
        Self {
            usage: Mutex::new(HashMap::new()),
            quotas: Mutex::new(HashMap::new()),
            spoofed_estimate: Mutex::new(None),
        }
    }

    /// Set spoofed quota estimate (persona-coherent).
    pub fn set_spoofed_estimate(&self, quota: u64, usage: u64, details: HashMap<StorageType, u64>) {
        *self.spoofed_estimate.lock().unwrap() = Some(SpoofedEstimate {
            quota,
            usage,
            usage_details: details,
        });
    }

    /// Get spoofed estimate for navigator.storage.estimate().
    ///
    /// KYVELIX-W754A: when nothing is pinned the answer is host-coherent
    /// rather than a fixed 100 MiB / 1 MiB: quota = [`default_quota_bytes`]
    /// (60 % of the storage volume, what Chrome reports) and usage = 0, which
    /// is what Chrome reports on a fresh profile.
    pub fn get_spoofed_estimate(&self) -> (u64, u64) {
        self.spoofed_estimate
            .lock()
            .unwrap()
            .as_ref()
            .map(|s| (s.quota, s.usage))
            .unwrap_or((default_quota_bytes(), 0))
    }

    /// Get spoofed usage details.
    pub fn get_spoofed_usage_details(&self) -> HashMap<StorageType, u64> {
        self.spoofed_estimate.lock().unwrap()
            .as_ref()
            .map(|s| s.usage_details.clone())
            .unwrap_or_default()
    }

    /// Record usage for an origin and storage type.
    pub fn add_usage(&self, origin: &Origin, ty: StorageType, bytes: u64) {
        self.add_usage_str(&origin.serialize(), ty, bytes);
    }

    /// W559A: string-keyed variant (CacheStorage handles carry the origin key).
    pub fn add_usage_str(&self, origin: &str, ty: StorageType, bytes: u64) {
        if bytes == 0 {
            return;
        }
        let mut usage = self.usage.lock().unwrap();
        let origin_usage = usage.entry(origin.to_string()).or_default();
        *origin_usage.entry(ty).or_default() += bytes;
    }

    /// Subtract usage (e.g., on deletion).
    pub fn subtract_usage(&self, origin: &Origin, ty: StorageType, bytes: u64) {
        self.subtract_usage_str(&origin.serialize(), ty, bytes);
    }

    /// W559A: string-keyed variant.
    pub fn subtract_usage_str(&self, origin: &str, ty: StorageType, bytes: u64) {
        if bytes == 0 {
            return;
        }
        let mut usage = self.usage.lock().unwrap();
        let prune = if let Some(origin_usage) = usage.get_mut(origin) {
            if let Some(current) = origin_usage.get_mut(&ty) {
                *current = current.saturating_sub(bytes);
            }
            origin_usage.values().all(|v| *v == 0)
        } else {
            false
        };
        if prune {
            usage.remove(origin);
        }
    }

    /// Get current usage for an origin and storage type.
    pub fn get_usage(&self, origin: &Origin, ty: StorageType) -> u64 {
        self.usage.lock().unwrap()
            .get(&origin.serialize())
            .and_then(|u| u.get(&ty).copied())
            .unwrap_or(0)
    }

    /// Set quota limit for an origin and storage type.
    pub fn set_quota(&self, origin: &Origin, ty: StorageType, bytes: u64) {
        let mut quotas = self.quotas.lock().unwrap();
        let origin_quotas = quotas.entry(origin.serialize()).or_default();
        origin_quotas.insert(ty, bytes);
    }

    /// Get quota limit for an origin and storage type.
    pub fn get_quota(&self, origin: &Origin, ty: StorageType) -> u64 {
        self.quotas.lock().unwrap()
            .get(&origin.serialize())
            .and_then(|q| q.get(&ty).copied())
            .unwrap_or(match ty {
                StorageType::LocalStorage => 10 * 1024 * 1024, // 10MB
                StorageType::IndexedDB => 50 * 1024 * 1024,   // 50MB
                StorageType::CacheStorage => 100 * 1024 * 1024, // 100MB
                _ => 5 * 1024 * 1024, // 5MB default
            })
    }

    /// Check if adding bytes would exceed quota.
    pub fn check_quota(&self, origin: &Origin, ty: StorageType, additional_bytes: u64) -> Result<()> {
        let current = self.get_usage(origin, ty);
        let limit = self.get_quota(origin, ty);
        if current + additional_bytes > limit {
            return Err(Error::QuotaExceeded {
                origin: origin.serialize(),
                used: (current + additional_bytes) as usize,
                limit: limit as usize,
            });
        }
        Ok(())
    }

    /// Clear storage for an origin based on mask.
    pub fn clear(&self, mask: StorageMask) -> Result<()> {
        let mut usage = self.usage.lock().unwrap();
        for origin_usage in usage.values_mut() {
            for ty in [
                StorageType::LocalStorage,
                StorageType::SessionStorage,
                StorageType::IndexedDB,
                StorageType::CacheStorage,
                StorageType::Cookies,
                StorageType::ServiceWorker,
                StorageType::FileSystem,
            ] {
                if mask.contains(ty) {
                    origin_usage.remove(&ty);
                }
            }
        }
        // W559A: don't keep empty origin buckets around forever.
        usage.retain(|_, origin_usage| origin_usage.values().any(|v| *v > 0));
        Ok(())
    }

    /// W559A: clear masked storage types for ONE origin (CDP
    /// Storage.clearDataForOrigin) and prune the origin entry when empty.
    pub fn clear_origin(&self, origin: &Origin, mask: StorageMask) {
        let key = origin.serialize();
        let mut usage = self.usage.lock().unwrap();
        if let Some(origin_usage) = usage.get_mut(&key) {
            for ty in [
                StorageType::LocalStorage,
                StorageType::SessionStorage,
                StorageType::IndexedDB,
                StorageType::CacheStorage,
                StorageType::Cookies,
                StorageType::ServiceWorker,
                StorageType::FileSystem,
            ] {
                if mask.contains(ty) {
                    origin_usage.remove(&ty);
                }
            }
            if origin_usage.values().all(|v| *v == 0) {
                usage.remove(&key);
            }
        }
    }

    /// Generate quota report.
    pub fn report(&self) -> QuotaReport {
        let usage = self.usage.lock().unwrap();
        let quotas = self.quotas.lock().unwrap();

        let mut origins = Vec::new();
        let mut total_usage = 0u64;
        let mut total_quota = 0u64;

        for (origin_str, origin_usage) in usage.iter() {
            let mut usage_map = HashMap::new();
            let mut quota_map = HashMap::new();
            let mut origin_total_usage = 0u64;
            let mut origin_total_quota = 0u64;

            for ty in [
                StorageType::LocalStorage,
                StorageType::SessionStorage,
                StorageType::IndexedDB,
                StorageType::CacheStorage,
                StorageType::Cookies,
                StorageType::ServiceWorker,
                StorageType::FileSystem,
            ] {
                let u = origin_usage.get(&ty).copied().unwrap_or(0);
                let q = quotas.get(origin_str).and_then(|q| q.get(&ty).copied()).unwrap_or_else(|| match ty {
                    StorageType::LocalStorage => 10 * 1024 * 1024,
                    StorageType::IndexedDB => 50 * 1024 * 1024,
                    StorageType::CacheStorage => 100 * 1024 * 1024,
                    _ => 5 * 1024 * 1024,
                });
                if u > 0 || q > 0 {
                    usage_map.insert(ty, u);
                    quota_map.insert(ty, q);
                    origin_total_usage += u;
                    origin_total_quota += q;
                }
            }

            if origin_total_usage > 0 || origin_total_quota > 0 {
                origins.push(OriginQuota {
                    origin: origin_str.clone(),
                    usage: usage_map,
                    quota: quota_map,
                });
                total_usage += origin_total_usage;
                total_quota += origin_total_quota;
            }
        }

        QuotaReport {
            origins,
            total_usage,
            total_quota,
        }
    }

    /// Get quota for a specific origin (for CDP Storage.getUsageAndQuota).
    pub fn get_origin_quota(&self, origin: &Origin) -> (u64, u64) {
        let usage = self.usage.lock().unwrap();
        let quotas = self.quotas.lock().unwrap();

        let origin_usage = usage.get(&origin.serialize());
        let origin_quotas = quotas.get(&origin.serialize());

        let mut total_usage = 0u64;
        let mut total_quota = 0u64;

        for ty in [
            StorageType::LocalStorage,
            StorageType::SessionStorage,
            StorageType::IndexedDB,
            StorageType::CacheStorage,
            StorageType::Cookies,
            StorageType::ServiceWorker,
            StorageType::FileSystem,
        ] {
            total_usage += origin_usage.and_then(|u| u.get(&ty).copied()).unwrap_or(0);
            total_quota += origin_quotas.and_then(|q| q.get(&ty).copied()).unwrap_or_else(|| match ty {
                StorageType::LocalStorage => 10 * 1024 * 1024,
                StorageType::IndexedDB => 50 * 1024 * 1024,
                StorageType::CacheStorage => 100 * 1024 * 1024,
                _ => 5 * 1024 * 1024,
            });
        }

        (total_usage, total_quota)
    }
}

impl Default for QuotaManager {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kyvelix_core::security::origin::Origin;
    use url::Url;

    fn test_origin() -> Origin {
        Origin::from_url(&Url::parse("https://example.com").unwrap()).unwrap()
    }

    #[test]
    fn quota_manager_basic() {
        let qm = QuotaManager::new();
        let origin = test_origin();

        qm.add_usage(&origin, StorageType::LocalStorage, 1000);
        qm.add_usage(&origin, StorageType::IndexedDB, 5000);

        assert_eq!(qm.get_usage(&origin, StorageType::LocalStorage), 1000);
        assert_eq!(qm.get_usage(&origin, StorageType::IndexedDB), 5000);
        assert_eq!(qm.get_usage(&origin, StorageType::CacheStorage), 0);
    }

    #[test]
    fn quota_manager_quota_check() {
        let qm = QuotaManager::new();
        let origin = test_origin();

        qm.set_quota(&origin, StorageType::LocalStorage, 5000);
        qm.add_usage(&origin, StorageType::LocalStorage, 3000);

        assert!(qm.check_quota(&origin, StorageType::LocalStorage, 1000).is_ok());
        assert!(qm.check_quota(&origin, StorageType::LocalStorage, 3000).is_err());
    }

    #[test]
    fn quota_manager_spoofed_estimate() {
        let qm = QuotaManager::new();

        // KYVELIX-W754A: unpinned estimate is disk-derived with zero usage.
        let (quota, usage) = qm.get_spoofed_estimate();
        assert_eq!(usage, 0);
        assert_eq!(quota, default_quota_bytes());
        assert_ne!(quota, 100 * 1024 * 1024, "fixed 100 MiB quota is a tell");

        let mut details = HashMap::new();
        details.insert(StorageType::LocalStorage, 5000);
        details.insert(StorageType::IndexedDB, 10000);
        qm.set_spoofed_estimate(200 * 1024 * 1024, 50 * 1024 * 1024, details);

        let (quota, usage) = qm.get_spoofed_estimate();
        assert_eq!(quota, 200 * 1024 * 1024);
        assert_eq!(usage, 50 * 1024 * 1024);

        let loaded_details = qm.get_spoofed_usage_details();
        assert_eq!(loaded_details.get(&StorageType::LocalStorage), Some(&5000));
    }

    // KYVELIX-W754A: Chrome's quota model, pinned to a measured value —
    // Chrome-for-Testing 131.0.6778.204 reported `quota = 398730443980` and
    // `usage = 0` on this host, where `statvfs("/")` gives
    // `f_blocks * f_frsize = 664550739968`.
    #[test]
    fn chrome_quota_formula_matches_chrome131_measurement() {
        assert_eq!(chrome_quota_from_disk(664_550_739_968), 398_730_443_980);
        // Never a round, artificial 100 MiB, and monotonically volume-scaled.
        assert!(chrome_quota_from_disk(1 << 40) > 600 * 1024 * 1024 * 1024);
        assert_eq!(chrome_quota_from_disk(0), 0);
    }

    #[test]
    fn resolve_quota_prefers_override_then_volume() {
        assert_eq!(resolve_quota(Some(1_000), Some(7_000)), 7_000);
        assert_eq!(resolve_quota(Some(1_000), None), 600);
        // A zero/absent override falls through to the volume-derived value.
        assert_eq!(resolve_quota(Some(1_000), Some(0)), 600);
        // No volume information ⇒ the documented 1 TiB fallback volume.
        assert_eq!(resolve_quota(None, None), chrome_quota_from_disk(FALLBACK_VOLUME_BYTES));
    }

    #[test]
    fn default_quota_is_plausible_and_zero_usage_on_fresh_profile() {
        let q = default_quota_bytes();
        assert!(q >= 64 * 1024 * 1024, "quota {q} implausibly small");
        // On a Unix host with a real volume the quota is volume-derived; the
        // only way to see the fallback is an unreadable storage root.
        #[cfg(unix)]
        if let Some(v) = cached_volume_bytes() {
            assert_eq!(q, chrome_quota_from_disk(v));
        }
        let qm = QuotaManager::new();
        assert_eq!(qm.get_spoofed_estimate().1, 0);
        assert!(qm.get_spoofed_usage_details().is_empty());
    }

    #[test]
    fn quota_manager_clear() {
        let qm = QuotaManager::new();
        let origin = test_origin();

        qm.add_usage(&origin, StorageType::LocalStorage, 1000);
        qm.add_usage(&origin, StorageType::IndexedDB, 5000);
        qm.add_usage(&origin, StorageType::CacheStorage, 2000);

        qm.clear(StorageMask::LOCAL_STORAGE | StorageMask::INDEXED_DB).unwrap();

        assert_eq!(qm.get_usage(&origin, StorageType::LocalStorage), 0);
        assert_eq!(qm.get_usage(&origin, StorageType::IndexedDB), 0);
        assert_eq!(qm.get_usage(&origin, StorageType::CacheStorage), 2000);
    }

    #[test]
    fn quota_manager_report() {
        let qm = QuotaManager::new();
        let origin = test_origin();

        qm.add_usage(&origin, StorageType::LocalStorage, 1000);
        qm.set_quota(&origin, StorageType::LocalStorage, 10000);

        let report = qm.report();
        assert_eq!(report.origins.len(), 1);
        assert_eq!(report.origins[0].origin, origin.serialize());
        assert_eq!(report.origins[0].usage.get(&StorageType::LocalStorage), Some(&1000));
        assert_eq!(report.origins[0].quota.get(&StorageType::LocalStorage), Some(&10000));
    }
}