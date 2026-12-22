//! KYVELIX-W186A: deterministic build stamp for the `kyvelix` binary
//! (M12 reproducible-builds prep, bin side).
//!
//! `build.rs` (next to this file) resolves the stamp — Cargo.toml version,
//! `git rev-parse HEAD` (else `"unknown"`), and `SOURCE_DATE_EPOCH` (else a
//! fixed default), with **no build-time wall clock and no absolute paths** —
//! and injects it as compile-time environment variables, read back below
//! through `env!()`. This module turns those constants into the
//! `--build-info` JSON payload and the boot-log summary line.
//!
//! Why `env!()` and not an `include!`d `OUT_DIR` module: `env!` embeds only
//! the *values*, while `include!(concat!(env!("OUT_DIR"), …))` would put the
//! absolute target-directory path into DWARF and make two builds in
//! different target dirs differ (observed in W186A — the only differing
//! bytes were the content-derived build-id note, itself a consequence of
//! that path). Values-only injection keeps the binary identical across
//! target dirs in every profile.
//!
//! Reproducibility contract: two builds of the same tree with the same
//! `SOURCE_DATE_EPOCH` embed identical stamps, so the binary is
//! byte-identical (verified in wave W186A by fixed-epoch double builds in
//! two independent target dirs).

use serde_json::json;

// The stamp, injected by build.rs as compile-time environment variables.
// Single-line values only (build.rs asserts that).
const BUILD_NAME: &str = env!("KYVELIX_BUILD_NAME");
const BUILD_VERSION: &str = env!("KYVELIX_BUILD_VERSION");
const BUILD_TARGET: &str = env!("KYVELIX_BUILD_TARGET");
const BUILD_PROFILE: &str = env!("KYVELIX_BUILD_PROFILE");
const BUILD_FEATURES: &str = env!("KYVELIX_BUILD_FEATURES");
const BUILD_GIT_COMMIT: &str = env!("KYVELIX_BUILD_GIT_COMMIT");
const BUILD_GIT_DIRTY: &str = env!("KYVELIX_BUILD_GIT_DIRTY");
const BUILD_SOURCE_DATE_EPOCH: &str = env!("KYVELIX_BUILD_SOURCE_DATE_EPOCH");
/// The fixed fallback epoch used when `SOURCE_DATE_EPOCH` was unset at build
/// time (2025-01-01T00:00:00Z). Mirrors the `build.rs` constant. Only read by
/// the unit tests (the binary itself always reports the honoured epoch), so
/// it is allowed to be unused in non-test builds.
#[allow(dead_code)]
const BUILD_SOURCE_DATE_EPOCH_DEFAULT: &str = env!("KYVELIX_BUILD_SOURCE_DATE_EPOCH_DEFAULT");
const BUILD_SOURCE_DATE_EPOCH_FROM_ENV: &str = env!("KYVELIX_BUILD_SOURCE_DATE_EPOCH_FROM_ENV");

/// Package version the binary was built from (`Cargo.toml`).
pub fn version() -> &'static str {
    BUILD_VERSION
}

/// Git commit the binary was built from, or `"unknown"` outside a repository.
pub fn git_commit() -> &'static str {
    BUILD_GIT_COMMIT
}

/// Whether the tree had uncommitted changes when the binary was built.
/// `false` whenever the commit itself is `"unknown"`.
pub fn git_dirty() -> bool {
    BUILD_GIT_DIRTY == "true"
}

/// The honoured/fixed `SOURCE_DATE_EPOCH` baked into this binary.
pub fn source_date_epoch() -> u64 {
    BUILD_SOURCE_DATE_EPOCH
        .parse()
        .expect("build.rs emits KYVELIX_BUILD_SOURCE_DATE_EPOCH as a u64 literal")
}

/// The fixed fallback epoch used when `SOURCE_DATE_EPOCH` was unset at build
/// time (2025-01-01T00:00:00Z). Mirrors the `build.rs` constant. Part of the
/// module's public surface and asserted by the unit tests; unused in the
/// plain binary path, hence the `allow`.
#[allow(dead_code)]
pub fn default_source_date_epoch() -> u64 {
    BUILD_SOURCE_DATE_EPOCH_DEFAULT
        .parse()
        .expect("build.rs emits KYVELIX_BUILD_SOURCE_DATE_EPOCH_DEFAULT as a u64 literal")
}

/// Where [`source_date_epoch`] came from: `"SOURCE_DATE_EPOCH"` (honoured
/// from the build environment) or `"default"` (the fixed fallback).
pub fn source_date_epoch_source() -> &'static str {
    if BUILD_SOURCE_DATE_EPOCH_FROM_ENV == "true" {
        "SOURCE_DATE_EPOCH"
    } else {
        "default"
    }
}

/// ISO-8601 UTC rendering (`YYYY-MM-DDTHH:MM:SSZ`) of a unix epoch second
/// count, computed with the days-from-civil algorithm (no `chrono`
/// dependency, no locale, no wall clock — pure function of the input).
pub fn iso8601_utc(epoch_secs: u64) -> String {
    let days = (epoch_secs / 86_400) as i64;
    let secs_of_day = epoch_secs % 86_400;
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        secs_of_day / 3600,
        (secs_of_day % 3600) / 60,
        secs_of_day % 60,
    )
}

/// Howard Hinnant's `civil_from_days`: days since 1970-01-01 → (year, month,
/// day). Handles leap years (proleptic Gregorian) and pre-epoch inputs.
fn civil_from_days(days_since_epoch: i64) -> (i64, u32, u32) {
    let z = days_since_epoch + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365; // [0, 399]
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32; // [1, 31]
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32; // [1, 12]
    let year = if month <= 2 { y + 1 } else { y };
    (year, month, day)
}

/// The `--build-info` payload: a stable, pretty-printed JSON object.
///
/// Key set is part of the contract (tests assert it): `name`, `version`,
/// `git_commit`, `git_dirty`, `source_date_epoch`, `build_timestamp`,
/// `target`, `profile`, `features`.
pub fn json() -> String {
    let value = json!({
        "name": BUILD_NAME,
        "version": version(),
        "git_commit": git_commit(),
        "git_dirty": git_dirty(),
        "source_date_epoch": source_date_epoch(),
        "build_timestamp": iso8601_utc(source_date_epoch()),
        "target": BUILD_TARGET,
        "profile": BUILD_PROFILE,
        "features": BUILD_FEATURES,
    });
    serde_json::to_string_pretty(&value).expect("build-info payload is always serializable")
}

/// One-line human-readable stamp for the boot log.
pub fn summary() -> String {
    format!(
        "{} {} (commit {}{}, built for {} [{}], source_date_epoch {} = {} from {})",
        BUILD_NAME,
        BUILD_VERSION,
        BUILD_GIT_COMMIT,
        if git_dirty() { "-dirty" } else { "" },
        BUILD_TARGET,
        BUILD_PROFILE,
        source_date_epoch(),
        iso8601_utc(source_date_epoch()),
        source_date_epoch_source(),
    )
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    use super::*;

    #[test]
    fn iso8601_utc_renders_known_epochs() {
        assert_eq!(iso8601_utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(iso8601_utc(951_782_400), "2000-02-29T00:00:00Z"); // leap day
        assert_eq!(iso8601_utc(1_735_689_600), "2025-01-01T00:00:00Z");
        assert_eq!(iso8601_utc(1_735_690_123), "2025-01-01T00:08:43Z");
        assert_eq!(iso8601_utc(1_735_689_600 + 86_399), "2025-01-01T23:59:59Z");
        assert_eq!(iso8601_utc(1_577_836_800), "2020-01-01T00:00:00Z");
        assert_eq!(iso8601_utc(86_399), "1970-01-01T23:59:59Z"); // last second of day 0
    }

    #[test]
    fn build_info_json_shape_is_stable() {
        let text = json();
        let value: Value = serde_json::from_str(&text).expect("build-info payload is valid JSON");
        let object = value.as_object().expect("build-info payload is a JSON object");

        for key in [
            "name",
            "version",
            "git_commit",
            "git_dirty",
            "source_date_epoch",
            "build_timestamp",
            "target",
            "profile",
            "features",
        ] {
            assert!(object.contains_key(key), "build-info JSON missing key {key:?}");
        }

        assert_eq!(object["name"], "kyvelix");
        assert_eq!(object["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(object["version"], BUILD_VERSION);
        assert!(object["git_commit"].is_string());
        assert!(
            !object["git_commit"].as_str().expect("string").is_empty(),
            "git_commit must never be empty (\"unknown\" outside a repo)"
        );
        assert!(object["git_dirty"].is_boolean());
        assert!(object["source_date_epoch"].is_number());
        assert_eq!(
            object["source_date_epoch"].as_u64().expect("u64"),
            source_date_epoch()
        );
        assert_eq!(
            object["build_timestamp"],
            iso8601_utc(source_date_epoch())
        );
        // `TARGET` is a build-script variable (not a compile-time `env!`
        // one), so the stamp's triple is checked structurally instead.
        let target = object["target"].as_str().expect("string");
        assert_eq!(target, BUILD_TARGET);
        assert!(!target.is_empty() && target.contains('-'), "target triple looks wrong: {target}");
        assert_eq!(object["profile"], BUILD_PROFILE);
        assert!(object["features"].is_string());

        // Deterministic within a process: a stamp must not drift.
        assert_eq!(text, json());
    }

    #[test]
    fn source_date_epoch_is_fixed_never_a_wall_clock() {
        // Either the honoured SOURCE_DATE_EPOCH from the build environment
        // (the test process inherits the build environment) or the
        // compiled-in fixed default — never `now()`.
        let epoch = source_date_epoch();
        if BUILD_SOURCE_DATE_EPOCH_FROM_ENV == "true" {
            let raw = std::env::var("SOURCE_DATE_EPOCH")
                .expect("build.rs honoured SOURCE_DATE_EPOCH; the test process must inherit it");
            assert_eq!(epoch, raw.trim().parse::<u64>().unwrap());
        } else {
            assert_eq!(epoch, default_source_date_epoch());
            assert_eq!(default_source_date_epoch(), 1_735_689_600);
            assert_eq!(iso8601_utc(epoch), "2025-01-01T00:00:00Z");
        }
        // Sanity: the stamp is a plausible post-2000 epoch, not 0/1.
        assert!(epoch >= 946_684_800);
    }

    #[test]
    fn git_commit_is_a_sha_or_unknown() {
        let commit = BUILD_GIT_COMMIT;
        assert!(
            commit == "unknown"
                || (commit.len() == 40 && commit.bytes().all(|b| b.is_ascii_hexdigit())),
            "unexpected git commit stamp {commit:?}"
        );
        assert_eq!(git_commit(), commit);
        // `dirty` is only meaningful with a real commit.
        assert_eq!(git_dirty(), BUILD_GIT_DIRTY == "true");
        if commit == "unknown" {
            assert!(!git_dirty());
        }
    }

    #[test]
    fn summary_mentions_version_and_commit() {
        let line = summary();
        assert!(line.contains(BUILD_VERSION), "summary missing version: {line}");
        assert!(line.contains(BUILD_GIT_COMMIT), "summary missing commit: {line}");
        assert!(
            line.contains(&source_date_epoch().to_string()),
            "summary missing epoch: {line}"
        );
    }
}