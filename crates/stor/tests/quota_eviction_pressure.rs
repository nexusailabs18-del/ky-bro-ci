//! KYVELIX-W259A: quota enforcement + CacheStorage eviction under pressure.
//!
//! Public-API only. Two layers of "under pressure":
//!
//! 1. `QuotaManager` — the accounting layer: writes that would cross a
//!    per-(origin, storage-type) limit are rejected with `QuotaExceeded`,
//!    deletions restore headroom (saturating), `clear(mask)` drops usage
//!    selectively, and defaults/reports stay per-type.
//! 2. `CacheStorage` — the actual eviction: the per-origin 64MB byte cap
//!    evicts oldest-created-first ACROSS caches, never evicts the
//!    just-inserted entry, drops caches that become empty, and the survivors
//!    are byte-identical across a persist → reload cycle.

use bytes::Bytes;
use http::{Request, Response, StatusCode};
use kyvelix_core::security::origin::Origin;
use stor::cache_storage::CacheStorage;
use stor::quota::{QuotaManager, StorageMask, StorageType};
use stor::Error;
use url::Url;

fn origin(s: &str) -> Origin {
    Origin::from_url(&Url::parse(s).unwrap()).unwrap()
}

const MB: u64 = 1024 * 1024;

// KYVELIX-W259A: a write that would cross the limit is rejected with the
// QuotaExceeded diagnostic; exactly-the-remaining-headroom is allowed; the
// check itself does not mutate usage.
#[test]
fn quota_check_rejects_writes_that_cross_the_limit() {
    let qm = QuotaManager::new();
    let o = origin("https://example.com");
    qm.set_quota(&o, StorageType::LocalStorage, 5_000);

    qm.add_usage(&o, StorageType::LocalStorage, 3_000);
    assert_eq!(qm.get_usage(&o, StorageType::LocalStorage), 3_000);

    // Exactly the remaining headroom: allowed.
    assert!(qm.check_quota(&o, StorageType::LocalStorage, 2_000).is_ok());
    // One byte more: rejected.
    let err = qm
        .check_quota(&o, StorageType::LocalStorage, 2_001)
        .unwrap_err();
    match err {
        Error::QuotaExceeded {
            origin: origin_name,
            used,
            limit,
        } => {
            assert_eq!(origin_name, o.serialize());
            assert_eq!(used, 5_001);
            assert_eq!(limit, 5_000);
        }
        other => panic!("expected QuotaExceeded, got {other:?}"),
    }

    // check_quota is a pure check: usage is unchanged.
    assert_eq!(qm.get_usage(&o, StorageType::LocalStorage), 3_000);
    // Each storage type has its own budget.
    assert!(qm.check_quota(&o, StorageType::IndexedDB, 5_000).is_ok());
    assert!(qm.check_quota(&o, StorageType::CacheStorage, 5_000).is_ok());
}

// KYVELIX-W259A: subtracting usage restores headroom, saturates at zero
// (deleting more than was recorded must not underflow), and subtracting from
// an untouched (origin, type) pair is a no-op.
#[test]
fn subtract_usage_restores_headroom_and_saturates_at_zero() {
    let qm = QuotaManager::new();
    let o = origin("https://example.com");
    qm.set_quota(&o, StorageType::IndexedDB, 10_000);
    qm.add_usage(&o, StorageType::IndexedDB, 9_000);
    assert!(
        qm.check_quota(&o, StorageType::IndexedDB, 1_001).is_err(),
        "over the limit before the delete"
    );

    qm.subtract_usage(&o, StorageType::IndexedDB, 4_000);
    assert_eq!(qm.get_usage(&o, StorageType::IndexedDB), 5_000);
    assert!(
        qm.check_quota(&o, StorageType::IndexedDB, 5_000).is_ok(),
        "headroom must be restored after the delete"
    );

    // Deleting more than recorded saturates at 0.
    qm.subtract_usage(&o, StorageType::IndexedDB, 100_000);
    assert_eq!(qm.get_usage(&o, StorageType::IndexedDB), 0);

    // Untouched pair: no-op, no panic.
    qm.subtract_usage(&o, StorageType::CacheStorage, 10);
    assert_eq!(qm.get_usage(&o, StorageType::CacheStorage), 0);
    let other = origin("https://other.test");
    qm.subtract_usage(&other, StorageType::LocalStorage, 10);
    assert_eq!(qm.get_usage(&other, StorageType::LocalStorage), 0);
}

// KYVELIX-W259A: `clear(mask)` drops only the masked storage types, across
// every origin; `ALL` drops everything.
#[test]
fn clear_mask_selectively_drops_usage() {
    let qm = QuotaManager::new();
    let a = origin("https://a.test");
    let b = origin("https://b.test");
    for o in [&a, &b] {
        qm.add_usage(o, StorageType::LocalStorage, 100);
        qm.add_usage(o, StorageType::SessionStorage, 200);
        qm.add_usage(o, StorageType::IndexedDB, 300);
        qm.add_usage(o, StorageType::CacheStorage, 400);
        qm.add_usage(o, StorageType::Cookies, 500);
    }

    qm.clear(StorageMask::LOCAL_STORAGE | StorageMask::CACHE_STORAGE)
        .unwrap();

    for o in [&a, &b] {
        assert_eq!(qm.get_usage(o, StorageType::LocalStorage), 0);
        assert_eq!(qm.get_usage(o, StorageType::CacheStorage), 0);
        assert_eq!(qm.get_usage(o, StorageType::SessionStorage), 200);
        assert_eq!(qm.get_usage(o, StorageType::IndexedDB), 300);
        assert_eq!(qm.get_usage(o, StorageType::Cookies), 500);
    }

    qm.clear(StorageMask::ALL).unwrap();
    for o in [&a, &b] {
        for ty in [
            StorageType::LocalStorage,
            StorageType::SessionStorage,
            StorageType::IndexedDB,
            StorageType::CacheStorage,
            StorageType::Cookies,
            StorageType::ServiceWorker,
            StorageType::FileSystem,
        ] {
            assert_eq!(qm.get_usage(o, ty), 0, "{ty:?} not cleared");
        }
        assert_eq!(qm.get_origin_quota(o).0, 0);
    }
}

// KYVELIX-W259A: default quotas are per storage type (10/5/50/100/5/5/5 MB)
// and `get_origin_quota` sums them; a per-type override moves only that
// type's budget.
#[test]
fn default_quotas_per_storage_type_and_origin_totals() {
    let qm = QuotaManager::new();
    let o = origin("https://example.com");

    assert_eq!(qm.get_quota(&o, StorageType::LocalStorage), 10 * MB);
    assert_eq!(qm.get_quota(&o, StorageType::SessionStorage), 5 * MB);
    assert_eq!(qm.get_quota(&o, StorageType::IndexedDB), 50 * MB);
    assert_eq!(qm.get_quota(&o, StorageType::CacheStorage), 100 * MB);
    assert_eq!(qm.get_quota(&o, StorageType::Cookies), 5 * MB);
    assert_eq!(qm.get_quota(&o, StorageType::ServiceWorker), 5 * MB);
    assert_eq!(qm.get_quota(&o, StorageType::FileSystem), 5 * MB);

    // 10 + 5 + 50 + 100 + 5 + 5 + 5 = 180MB across the seven types.
    let (usage, quota) = qm.get_origin_quota(&o);
    assert_eq!(usage, 0);
    assert_eq!(quota, 180 * MB);

    qm.set_quota(&o, StorageType::LocalStorage, 1);
    assert_eq!(qm.get_quota(&o, StorageType::LocalStorage), 1);
    let (_, quota2) = qm.get_origin_quota(&o);
    assert_eq!(quota2, 180 * MB - 10 * MB + 1);
}

// KYVELIX-W259A: the spoofed estimator (persona-coherent `estimate()` values)
// has Chrome-like defaults and round-trips an override, and the quota report
// aggregates per-origin usage against per-type default quotas.
#[test]
fn report_and_spoofed_estimate() {
    let qm = QuotaManager::new();

    // KYVELIX-W754A: defaults before anything is set are disk-derived
    // (60 % of the storage volume) with ZERO usage, matching Chrome 131 on a
    // fresh profile (`398730443980` / `0` on this host). The old fixed
    // `(100 MiB, 1 MiB)` pair was itself the tell.
    let (default_quota, default_usage) = qm.get_spoofed_estimate();
    assert_eq!(default_usage, 0, "fresh profile must report zero usage");
    assert_eq!(default_quota, stor::default_quota_bytes());
    assert_ne!(default_quota, 100 * MB, "100 MiB fixed quota is a tell");
    assert!(qm.get_spoofed_usage_details().is_empty());

    let mut details = std::collections::HashMap::new();
    details.insert(StorageType::LocalStorage, 7);
    details.insert(StorageType::IndexedDB, 9);
    qm.set_spoofed_estimate(64 * MB, 4_096, details);
    assert_eq!(qm.get_spoofed_estimate(), (64 * MB, 4_096));
    let loaded = qm.get_spoofed_usage_details();
    assert_eq!(loaded[&StorageType::LocalStorage], 7);
    assert_eq!(loaded[&StorageType::IndexedDB], 9);

    let a = origin("https://a.test");
    qm.add_usage(&a, StorageType::LocalStorage, 11);
    qm.add_usage(&a, StorageType::CacheStorage, 22);

    let report = qm.report();
    assert_eq!(report.origins.len(), 1);
    let entry = &report.origins[0];
    assert_eq!(entry.origin, a.serialize());
    assert_eq!(entry.usage[&StorageType::LocalStorage], 11);
    assert_eq!(entry.usage[&StorageType::CacheStorage], 22);
    assert_eq!(entry.usage[&StorageType::Cookies], 0);
    assert_eq!(report.total_usage, 33);
    // Every type carries a (default) quota, so the origin total is the full
    // 180MB regardless of which types have usage.
    assert_eq!(entry.quota.len(), 7);
    assert_eq!(entry.quota[&StorageType::LocalStorage], 10 * MB);
    assert_eq!(entry.quota[&StorageType::CacheStorage], 100 * MB);
    assert_eq!(report.total_quota, 180 * MB);
}

// KYVELIX-W259A: the per-origin byte cap evicts oldest-created-first ACROSS
// the origin's caches, never evicts the just-inserted entry, and drops a
// cache that becomes empty. Entries are written 1.1s apart so `created_at`
// (1s granularity) is distinct and the victim choice is deterministic.
//
// Timeline (8MB bodies; cap 64MB; each entry costs 8MB + 256B):
//   c1: r0 r1 | c2: r2 r3 r4 r5 r6 r7 r8 r9
//   after r7 → evict r0; after r8 → evict r1 (c1 becomes empty); after r9 →
//   evict r2. Survivors: c2 = {r3..r9} (7 entries), c1 gone.
#[test]
fn cache_storage_byte_cap_evicts_oldest_first_across_caches() {
    let dir = tempfile::tempdir().unwrap();
    let cs = CacheStorage::new(dir.path()).unwrap();
    let handle = cs.get_handle("https://example.com");

    let mk = |url: &str, body: &[u8]| {
        let req = Request::builder()
            .uri(url)
            .method("GET")
            .body(Bytes::new())
            .unwrap();
        let resp = Response::builder()
            .status(StatusCode::OK)
            .body(Bytes::from(body.to_vec()))
            .unwrap();
        (req, resp)
    };
    let big = vec![b'x'; 8 * 1024 * 1024];

    let plan: [(&str, &str); 10] = [
        ("c1", "https://example.com/r0"),
        ("c1", "https://example.com/r1"),
        ("c2", "https://example.com/r2"),
        ("c2", "https://example.com/r3"),
        ("c2", "https://example.com/r4"),
        ("c2", "https://example.com/r5"),
        ("c2", "https://example.com/r6"),
        ("c2", "https://example.com/r7"),
        ("c2", "https://example.com/r8"),
        ("c2", "https://example.com/r9"),
    ];
    for (i, (cache, url)) in plan.iter().enumerate() {
        let (req, resp) = mk(url, &big);
        handle.put(cache, &req, &resp).unwrap();
        if i + 1 < plan.len() {
            std::thread::sleep(std::time::Duration::from_millis(1_100));
        }
    }

    // c1 lost both entries and was dropped from the origin's cache map.
    let mut caches = handle.list_caches();
    caches.sort();
    assert_eq!(caches, vec!["c2".to_string()], "empty cache must be dropped");
    assert!(handle.keys("c1").is_empty());

    // Exactly the 7 newest entries survive, oldest-first evicted.
    let mut survivors: Vec<String> = handle
        .keys("c2")
        .iter()
        .map(|k| k.url().to_string())
        .collect();
    survivors.sort();
    let expected: Vec<String> = (3..10)
        .map(|i| format!("https://example.com/r{i}"))
        .collect();
    assert_eq!(survivors, expected);

    // Survivors are byte-identical to what was put; evicted entries are gone.
    for i in 3..10 {
        let url = format!("https://example.com/r{i}");
        let (req, _) = mk(&url, b"");
        let got = handle.match_request("c2", &req).expect("survivor must match");
        assert_eq!(got.status(), StatusCode::OK);
        assert_eq!(&got.body()[..], &big[..], "survivor body must be intact");
    }
    for i in 0..3 {
        let url = format!("https://example.com/r{i}");
        let (req, _) = mk(&url, b"");
        assert!(
            handle.match_request("c2", &req).is_none(),
            "evicted entry r{i} must not match"
        );
    }

    // The eviction is durable: persist → reload keeps exactly the survivors.
    handle.persist_all().unwrap();
    let cs2 = CacheStorage::new(dir.path()).unwrap();
    let handle2 = cs2.get_handle("https://example.com");
    let mut caches2 = handle2.list_caches();
    caches2.sort();
    assert_eq!(caches2, vec!["c2".to_string()]);
    let mut survivors2: Vec<String> = handle2
        .keys("c2")
        .iter()
        .map(|k| k.url().to_string())
        .collect();
    survivors2.sort();
    assert_eq!(survivors2, expected);
    let (req3, _) = mk("https://example.com/r3", b"");
    let got3 = handle2.match_request("c2", &req3).expect("survivor must survive reload");
    assert_eq!(&got3.body()[..], &big[..]);
    let (req0, _) = mk("https://example.com/r0", b"");
    assert!(handle2.match_request("c2", &req0).is_none());
}

// KYVELIX-W259A: sustained pressure (40 × 8MB = 320MB of puts against the
// 64MB cap) must keep the store bounded — the steady state is at most 7
// entries (7 × (8MB + 256B) ≤ 64MB < 8 × (8MB + 256B)) — and the
// just-inserted entry is never the victim.
#[test]
fn cache_storage_stays_under_cap_under_sustained_pressure() {
    let dir = tempfile::tempdir().unwrap();
    let cs = CacheStorage::new(dir.path()).unwrap();
    let handle = cs.get_handle("https://example.com");

    let mk = |url: &str, body: &[u8]| {
        let req = Request::builder()
            .uri(url)
            .method("GET")
            .body(Bytes::new())
            .unwrap();
        let resp = Response::builder()
            .status(StatusCode::OK)
            .body(Bytes::from(body.to_vec()))
            .unwrap();
        (req, resp)
    };
    let big = vec![b'y'; 8 * 1024 * 1024];

    for i in 0..40 {
        let (req, resp) = mk(&format!("https://example.com/p{i}"), &big);
        handle.put("c", &req, &resp).unwrap();
    }

    let keys = handle.keys("c");
    assert!(
        keys.len() <= 7,
        "store grew past the cap: {} entries survive 320MB of puts",
        keys.len()
    );
    assert!(!keys.is_empty(), "the newest entry must survive");

    // The just-inserted entry is never evicted.
    let (req_last, _) = mk("https://example.com/p39", b"");
    let last = handle
        .match_request("c", &req_last)
        .expect("newest entry must survive");
    assert_eq!(&last.body()[..], &big[..]);

    // Every survivor is intact (no torn/partial entries).
    for k in &keys {
        let (req, _) = mk(k.url(), b"");
        let got = handle.match_request("c", &req).expect("survivor must match");
        assert_eq!(got.status(), StatusCode::OK);
        assert_eq!(&got.body()[..], &big[..]);
    }
}