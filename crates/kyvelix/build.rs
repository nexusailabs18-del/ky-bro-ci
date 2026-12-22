//! KYVELIX-W186A: deterministic build stamp for the `kyvelix` binary
//! (M12 reproducible-builds prep, bin side).
//!
//! The stamp is a small set of *constants* baked into the binary at compile
//! time and surfaced by `kyvelix --build-info` (JSON) and the boot log:
//!
//! | field              | source                                            |
//! |--------------------|---------------------------------------------------|
//! | `name`             | `CARGO_PKG_NAME` (from `Cargo.toml`)              |
//! | `version`          | `CARGO_PKG_VERSION` (from `Cargo.toml`)           |
//! | `target`           | `TARGET` (compile-time triple)                    |
//! | `profile`          | `PROFILE` (`debug` / `release`)                   |
//! | `features`         | enabled `CARGO_FEATURE_*` flags, sorted           |
//! | `git_commit`       | `git rev-parse HEAD`, else `"unknown"`            |
//! | `git_dirty`        | `git status --porcelain` non-empty, else `false`  |
//! | `source_date_epoch`| `SOURCE_DATE_EPOCH` env, else a fixed default     |
//!
//! Determinism rules (readme.md §12 / §13 M12):
//!
//! * **No build-time wall clock.** Nothing here calls `SystemTime::now()`
//!   (or any date source). The only timestamp is `SOURCE_DATE_EPOCH`, which
//!   is honoured when set and otherwise falls back to the fixed constant
//!   below — so two builds of the same tree with the same
//!   `SOURCE_DATE_EPOCH` embed byte-identical stamps.
//! * **No absolute paths.** `OUT_DIR`, `CARGO_MANIFEST_DIR` and friends are
//!   deliberately *not* embedded: they differ per machine/target-dir and
//!   would break reproducibility. The stamp reaches the crate through
//!   `cargo:rustc-env` + `env!()` (values only) rather than an
//!   `include!`d `OUT_DIR` module — the latter would put the absolute
//!   target-directory path into DWARF and make two builds in different
//!   target dirs differ (verified in W186A: the only differing bytes were
//!   the content-derived build-id note, itself a consequence of that path).
//! * **No randomness, no ordering hazards.** Feature names are sorted before
//!   joining; git output is trimmed; every emitted value is single-line.

use std::env;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Fixed fallback epoch used when `SOURCE_DATE_EPOCH` is unset or not a
/// valid `u64`: **2025-01-01T00:00:00Z**. Chosen (over `0`) so an unset
/// variable still yields a plausible, human-readable build date instead of
/// the unix epoch, and so the value is trivially recognisable in a stamp.
///
/// Mirrored as `KYVELIX_BUILD_SOURCE_DATE_EPOCH_DEFAULT` so the crate-side
/// tests can assert the fallback without re-deriving it.
const DEFAULT_SOURCE_DATE_EPOCH: u64 = 1_735_689_600;

fn main() {
    let manifest_dir = manifest_dir();

    // Re-run policy. Emitting *any* `rerun-if` instruction disables cargo's
    // default "rerun when any file in the package changes" watch, so the
    // package tree is re-declared explicitly below — that keeps the git
    // stamp fresh after a commit/checkout without ever consulting the wall
    // clock. `SOURCE_DATE_EPOCH` is an input, so it is watched too.
    println!("cargo:rerun-if-env-changed=SOURCE_DATE_EPOCH");
    emit_rerun_if_changed(&manifest_dir);

    let name = env::var("CARGO_PKG_NAME").unwrap_or_else(|_| "kyvelix".to_string());
    let version = env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "unknown".to_string());
    let target = env::var("TARGET").unwrap_or_else(|_| "unknown".to_string());
    let profile = env::var("PROFILE").unwrap_or_else(|_| "unknown".to_string());
    let features = enabled_features();

    let (git_commit, git_dirty) = git_stamp(&manifest_dir);
    let (source_date_epoch, epoch_from_env) = source_date_epoch();

    // Values only — never a path. `env!()` in `src/build_info.rs` reads these
    // back as compile-time string constants.
    for (key, value) in [
        ("KYVELIX_BUILD_NAME", name.as_str()),
        ("KYVELIX_BUILD_VERSION", version.as_str()),
        ("KYVELIX_BUILD_TARGET", target.as_str()),
        ("KYVELIX_BUILD_PROFILE", profile.as_str()),
        ("KYVELIX_BUILD_FEATURES", features.as_str()),
        ("KYVELIX_BUILD_GIT_COMMIT", git_commit.as_str()),
        ("KYVELIX_BUILD_GIT_DIRTY", if git_dirty { "true" } else { "false" }),
        ("KYVELIX_BUILD_SOURCE_DATE_EPOCH", source_date_epoch.to_string().as_str()),
        (
            "KYVELIX_BUILD_SOURCE_DATE_EPOCH_DEFAULT",
            DEFAULT_SOURCE_DATE_EPOCH.to_string().as_str(),
        ),
        (
            "KYVELIX_BUILD_SOURCE_DATE_EPOCH_FROM_ENV",
            if epoch_from_env { "true" } else { "false" },
        ),
    ] {
        assert!(
            !value.contains('\n'),
            "build-stamp value for {key} must be single-line"
        );
        println!("cargo:rustc-env={key}={value}");
    }

    // One line of build-log evidence: the exact constants that were baked in.
    println!(
        "cargo:warning=kyvelix build stamp: name={name} version={version} \
         target={target} profile={profile} features={features:?} \
         git_commit={git_commit} git_dirty={git_dirty} \
         source_date_epoch={source_date_epoch} (from_env={epoch_from_env})"
    );

    // KYVELIX-W287A: windows-gnu-only BoringSSL fiat P-256 link shim.
    build_fiat_p256_windows_shim(&manifest_dir, &target);
}

fn manifest_dir() -> PathBuf {
    PathBuf::from(
        env::var_os("CARGO_MANIFEST_DIR").expect("cargo always sets CARGO_MANIFEST_DIR"),
    )
}

/// KYVELIX-W287A — compile and link `fiat_p256_coff_shim.c` for MinGW targets.
///
/// **Root cause (verified this wave, source-pinned).** The vendored BoringSSL
/// (`third_party/boringssl`, byte-identical to upstream chromium-stable
/// @ed22bbb42a36 per `PATCHES.md`) builds its fipsmodule `bcm` target from
/// `third_party/fiat/p256_64.h`, whose `fiat_p256_mul` / `fiat_p256_square`
/// fast paths call `fiat_p256_adx_mul` / `fiat_p256_adx_sqr` whenever
/// `!defined(OPENSSL_NO_ASM) && defined(__GNUC__) && defined(__x86_64__)` —
/// all true under MinGW GCC, guarded by a runtime BMI1/BMI2/ADX CPU check.
/// The definitions live in `third_party/fiat/asm/fiat_p256_adx_{mul,sqr}.S`,
/// which are (a) self-gated to `defined(__APPLE__) || defined(__ELF__)` (empty
/// translation units on COFF) and (b) only listed in CMake's GNU-as branch
/// (`BCM_SOURCES_ASM` in `gen/sources.cmake`); the Windows build takes the
/// NASM branch (`CMakeLists.txt`: `if(WIN32 AND CMAKE_SYSTEM_PROCESSOR
/// MATCHES ...)` → `OPENSSL_NASM` → `BCM_SOURCES_NASM`). The symbols are
/// therefore never defined and the final link fails with
/// `undefined symbol: fiat_p256_adx_mul` / `fiat_p256_adx_sqr` referenced by
/// `bcm.c.obj`. Upstream's Windows path is MSVC/clang-cl, where `__GNUC__` is
/// undefined and the fast path is compiled out — i.e. this is an upstream
/// MinGW gap, not a kyvelix regression. The proper fix belongs in
/// `third_party/boringssl` (gate the header's fast path on
/// `defined(__ELF__) || defined(__APPLE__)` to match the `.S` files' own gate,
/// or add COFF assembly); it is out of W287A's owned scope
/// (`crates/kyvelix` + `Makefile`), so the bin crate provides the symbols
/// instead.
///
/// The shim forwards to the header's own reference C implementation (the code
/// that runs on CPUs without BMI1/BMI2/ADX), selected by defining
/// `OPENSSL_NO_ASM` around the include — results are identical to the ADX
/// assembly, only instruction selection differs. It was verified on the host
/// against independently computed NIST P-256 Montgomery multiplication vectors
/// (random + edge cases `1`, `p-1`, `R mod p`): 18/18 lines identical.
///
/// The symbol names must stay **unprefixed**: `third_party/boringssl/build.rs`
/// rewrites every global symbol found via `nm` to `kyv_bsl_*`, but COFF `nm`
/// prints undefined symbols without an address column, so its
/// two-fields-per-line parser skips them and `bcm.c.obj` keeps referencing the
/// bare names (verified with `nm` on the built archive: `U fiat_p256_adx_mul`).
///
/// Gated to `*-windows-gnu` targets only: on ELF/Mach-O targets the real
/// assembly defines these symbols and a second definition would be a
/// duplicate-symbol link error. A compile failure panics — a silently missing
/// shim would only surface as an obscure link error later.
fn build_fiat_p256_windows_shim(manifest_dir: &Path, target: &str) {
    if !target.contains("windows-gnu") {
        return;
    }
    let boringssl = manifest_dir.join("../../third_party/boringssl");
    let src = manifest_dir.join("fiat_p256_coff_shim.c");
    let out_dir = PathBuf::from(env::var_os("OUT_DIR").expect("cargo sets OUT_DIR"));
    let obj = out_dir.join("fiat_p256_coff_shim.o");

    // `CC_<triple>` is the cc-crate convention the Makefile's cross recipes
    // already export (`CC_x86_64_pc_windows_gnu=...`); fall back to the
    // conventional mingw driver name so a bare `cargo build --target
    // x86_64-pc-windows-gnu` also works.
    let cc = env::var_os(format!("CC_{}", target.replace('-', "_")))
        .or_else(|| env::var_os("CC"))
        .unwrap_or_else(|| "x86_64-w64-mingw32-gcc".into());

    let status = Command::new(&cc)
        .arg("-c")
        .arg(&src)
        .arg("-o")
        .arg(&obj)
        .arg("-O2")
        .arg(format!("-I{}", boringssl.display()))
        .arg(format!("-I{}", boringssl.join("include").display()))
        .status()
        .unwrap_or_else(|e| {
            panic!(
                "KYVELIX-W287A: cannot run the C compiler {:?} for the fiat P-256 \
                 COFF shim: {e}",
                cc
            )
        });
    assert!(
        status.success(),
        "KYVELIX-W287A: compiling {} with {:?} failed — the windows link would \
         die on undefined fiat_p256_adx_* symbols",
        src.display(),
        cc
    );

    // Appended after the crate's rlibs on the linker line, so it satisfies
    // BoringSSL's undefined references (verified: the object defines exactly
    // `fiat_p256_adx_mul` / `fiat_p256_adx_sqr` and references nothing).
    println!("cargo:rustc-link-arg={}", obj.display());
    println!(
        "cargo:warning=kyvelix W287A fiat P-256 COFF shim: {} -> {}",
        src.display(),
        obj.display()
    );
}

/// `SOURCE_DATE_EPOCH` (the reproducible-builds standard) when it parses as a
/// `u64`, else the fixed [`DEFAULT_SOURCE_DATE_EPOCH`]. Returns whether the
/// environment value was honoured so the stamp can record the provenance.
fn source_date_epoch() -> (u64, bool) {
    match env::var("SOURCE_DATE_EPOCH") {
        Ok(raw) => match raw.trim().parse::<u64>() {
            Ok(epoch) => (epoch, true),
            Err(_) => {
                println!(
                    "cargo:warning=SOURCE_DATE_EPOCH={raw:?} is not a u64; \
                     using the fixed default {DEFAULT_SOURCE_DATE_EPOCH}"
                );
                (DEFAULT_SOURCE_DATE_EPOCH, false)
            }
        },
        Err(_) => (DEFAULT_SOURCE_DATE_EPOCH, false),
    }
}

/// Git identity of the tree being built: `(commit, dirty)`.
///
/// `git` searches parent directories on its own, so running it with the
/// crate directory as the working directory finds the workspace repository
/// whenever one exists. Any failure — no git binary, no repository, no
/// commits yet — degrades to `("unknown", false)`; a build stamp must never
/// fail a build. `dirty` is only computed for a real commit (it is
/// meaningless without one).
fn git_stamp(manifest_dir: &Path) -> (String, bool) {
    let commit = Command::new("git")
        .arg("-C")
        .arg(manifest_dir)
        .args(["rev-parse", "HEAD"])
        .output();
    let commit = match commit {
        Ok(output) if output.status.success() => {
            String::from_utf8_lossy(&output.stdout).trim().to_string()
        }
        _ => "unknown".to_string(),
    };
    let dirty = if commit == "unknown" {
        false
    } else {
        Command::new("git")
            .arg("-C")
            .arg(manifest_dir)
            .args(["status", "--porcelain", "--untracked-files=no"])
            .output()
            .map(|output| output.status.success() && !output.stdout.is_empty())
            .unwrap_or(false)
    };
    (commit, dirty)
}

/// Enabled cargo features (`CARGO_FEATURE_<NAME>` env vars), mapped back to
/// their kebab-case names and **sorted** so the stamp is order-stable.
fn enabled_features() -> String {
    let mut names: Vec<String> = env::vars()
        .filter_map(|(key, _)| {
            key.strip_prefix("CARGO_FEATURE_")
                .map(|name| name.to_lowercase().replace('_', "-"))
        })
        .collect();
    names.sort();
    names.join(",")
}

/// Emit `cargo:rerun-if-changed` for every file under `root`.
///
/// Mirrors the vendored-C pattern in `third_party/boringssl/build.rs`.
/// Hidden VCS directories are skipped: `.git` mtimes churn on ordinary git
/// plumbing (index refreshes, gc) and would cause pointless rebuilds.
fn emit_rerun_if_changed(root: &Path) {
    let mut stack = vec![root.to_path_buf()];
    let mut count = 0usize;
    while let Some(dir) = stack.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(_) => continue,
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name == ".git" || name == "target" {
                continue;
            }
            if path.is_dir() {
                stack.push(path);
            } else {
                println!("cargo:rerun-if-changed={}", path.display());
                count += 1;
            }
        }
    }
    println!("cargo:warning=kyvelix build.rs: {count} package file(s) tracked for rerun");
}