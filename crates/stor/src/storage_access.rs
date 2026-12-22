//! Storage Access API grant state + storage partition keys (readme.md §17.1
//! P0 "Storage Access"). KYVELIX-W84C.
//!
//! The engine has no permission-prompt UI (headless automation), so
//! `document.requestStorageAccess()` / `requestStorageAccessFor(origin)`
//! AUTO-GRANT: the grant is recorded here (keyed by top-level site ×
//! requesting origin) and `hasStorageAccess()` reports it afterwards.
//! First-party documents (document origin == top-level origin) always have
//! storage access and need no grant. Third-party storage is partitioned by
//! the top-level site (CHIPS-style); `partition_key` exposes that key so the
//! storage partitioning stays consistent with the grant state.

use std::collections::HashMap;
use std::sync::Mutex;

use kyvelix_core::security::origin::{Origin, Site};

/// Grant store: (top-level site, requesting origin) -> grant unix ms.
#[derive(Debug, Default)]
pub struct StorageAccessStore {
    grants: Mutex<HashMap<(String, String), u64>>,
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// W559A: grant TTL + cap (previously grants accumulated forever).
const GRANT_TTL_MS: u64 = 24 * 60 * 60 * 1000;
const MAX_GRANTS: usize = 4096;

impl StorageAccessStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// First-party: the document origin IS the top-level origin (same-origin
    /// ⇒ unpartitioned storage, access always granted).
    pub fn first_party(top: &Origin, doc: &Origin) -> bool {
        !top.is_opaque() && !doc.is_opaque() && top.same_origin(doc)
    }

    /// Same-site check (scheme + registrable domain, per core's Site).
    pub fn same_site(a: &Origin, b: &Origin) -> bool {
        if a.is_opaque() || b.is_opaque() {
            return false;
        }
        Site::from_origin(a).same_site(&Site::from_origin(b))
    }

    /// Site key used as the grant/partition key (scheme://registrable-domain).
    pub fn site_key(origin: &Origin) -> String {
        let s = Site::from_origin(origin);
        format!("{}://{}", s.scheme, s.registrable_domain)
    }

    /// Has storage access for `origin` embedded in a top-level page of
    /// `top_site` — either first-party (origin's site == top site AND same
    /// origin handled by caller) or an explicit grant exists.
    pub fn has_access(&self, top_site: &str, origin: &str) -> bool {
        let now = now_ms();
        match self.grants.lock() {
            Ok(mut g) => {
                let key = (top_site.to_string(), origin.to_string());
                match g.get(&key).copied() {
                    Some(ts) if now.saturating_sub(ts) <= GRANT_TTL_MS => true,
                    Some(_) => {
                        g.remove(&key);
                        false
                    }
                    None => false,
                }
            }
            Err(_) => false,
        }
    }

    /// Record a grant (auto-approve path of requestStorageAccess*).
    pub fn grant(&self, top_site: &str, origin: &str) {
        if let Ok(mut g) = self.grants.lock() {
            let now = now_ms();
            g.retain(|_, ts| now.saturating_sub(*ts) <= GRANT_TTL_MS);
            let key = (top_site.to_string(), origin.to_string());
            if !g.contains_key(&key) && g.len() >= MAX_GRANTS {
                if let Some(oldest) = g.iter().min_by_key(|(_, ts)| **ts).map(|(k, _)| k.clone()) {
                    g.remove(&oldest);
                }
            }
            g.insert(key, now);
        }
    }

    /// CHIPS-style partition key for `origin`'s storage when embedded under
    /// top-level `top`: `None` when first-party (unpartitioned), otherwise
    /// `Some(top_site)` (partitioned by top-level site).
    pub fn partition_key(top: &Origin, origin: &Origin) -> Option<String> {
        if Self::first_party(top, origin) {
            None
        } else {
            Some(Self::site_key(top))
        }
    }

    /// Drop all grants (storage clear / new profile).
    pub fn clear(&self) {
        if let Ok(mut g) = self.grants.lock() {
            g.clear();
        }
    }

    /// Number of recorded grants (tests / diagnostics).
    pub fn len(&self) -> usize {
        self.grants.lock().map(|g| g.len()).unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use url::Url;

    fn origin_of(u: &str) -> Origin {
        Origin::from_url(&Url::parse(u).unwrap()).unwrap()
    }

    #[test]
    fn first_party_same_origin() {
        let top = origin_of("https://example.com/page");
        let doc = origin_of("https://example.com/other");
        assert!(StorageAccessStore::first_party(&top, &doc));
        assert!(StorageAccessStore::same_site(&top, &doc));
        assert_eq!(StorageAccessStore::partition_key(&top, &doc), None);
    }

    #[test]
    fn third_party_partitioned() {
        let top = origin_of("https://a.example.com/");
        let doc = origin_of("https://cdn.other.org/frame");
        assert!(!StorageAccessStore::first_party(&top, &doc));
        assert!(!StorageAccessStore::same_site(&top, &doc));
        assert_eq!(
            StorageAccessStore::partition_key(&top, &doc),
            Some("https://a.example.com".to_string())
        );
    }

    #[test]
    fn grant_then_has_access() {
        let store = StorageAccessStore::new();
        let top = origin_of("https://top.example/");
        let doc = origin_of("https://frame.other/");
        let ts = StorageAccessStore::site_key(&top);
        let ds = doc.serialize();
        assert!(!store.has_access(&ts, &ds));
        store.grant(&ts, &ds);
        assert!(store.has_access(&ts, &ds));
        assert_eq!(store.len(), 1);
        store.clear();
        assert!(!store.has_access(&ts, &ds));
    }

    #[test]
    fn opaque_never_first_party() {
        let top = Origin::opaque();
        let doc = origin_of("https://x.example/");
        assert!(!StorageAccessStore::first_party(&top, &doc));
        assert_eq!(
            StorageAccessStore::partition_key(&top, &doc),
            Some("null://".to_string())
        );
    }
}
