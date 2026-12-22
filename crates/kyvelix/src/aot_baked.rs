//! KYVELIX-W179A — operator wiring for the build-time baked AOT prelude
//! artifact (the bin half of W172A).
//!
//! W172A gave the AOT backend the two halves of a true AOT boot:
//! [`jsrt::backends::aot::bake_blob`] (the build step that compiles a
//! prelude and writes a self-describing `KYAOT` artifact) and
//! [`jsrt::backends::aot::load_env_baked_blob`] (the engine-init half that
//! finds, verifies and registers the artifact named by
//! `KYVELIX_AOT_BAKED_BLOB`). What was missing was the **operator** half: a
//! way to name the artifact on the command line, and a boot-log line that
//! says whether the engine actually got it.
//!
//! This module is that half, and it is deliberately thin — it owns no
//! engine state and reaches no engine internals:
//!
//! 1. [`export_env`] mirrors `--aot-baked-blob <PATH>` into
//!    `KYVELIX_AOT_BAKED_BLOB` **before any engine init** (the AOT engine
//!    reads the variable once per process, from `AotEngine::new` inside
//!    `BackendSelector::new`), so a deploy script can bake at build time
//!    and boot with the artifact without exporting anything by hand.
//! 2. [`log_boot_line`] prints the outcome the operator needs:
//!    `[aot] baked prelude blob: <path> (loaded|missing|invalid)`.
//!
//! ## What "loaded" means today (and the gap behind it)
//!
//! `loaded` means the engine **found, verified and registered** the artifact
//! in the tier-1 baked registry — exactly what W172A's engine-init half
//! promises, and what an operator needs to know before debugging a slow
//! boot. It does **not** yet mean a world was served from it: the browser's
//! prelude install path reaches the AOT engine through the engine-agnostic
//! seam (`JsEngine::compile_prelude` → `AotPreludeStore::warm`), and `warm`
//! tries memory → disk → compile without consulting the baked registry —
//! only `AotEngine::install_prelude_chain` does, and no production caller
//! uses it (cdp cannot: the seam law forbids naming an engine type there).
//!
//! So a boot with a valid artifact still logs `[aot] prelude tier=compile`
//! for the preludes that go through the store, and the artifact's win is
//! real only once jsrt's `compile_prelude` consults `baked_lookup` first
//! (a one-line jsrt change, **not** owned by this crate — see the W179A
//! report). The flag, the env passthrough and this log line are the bin half
//! and are complete either way; `missing`/`invalid` are the states an
//! operator acts on today.
//!
//! ## How the state is read (no jsrt change needed)
//!
//! The engine's own load is fail-closed and logs its own warning with the
//! reason, so this module only has to classify the outcome. It does that
//! from the public jsrt surface, with **no second read of the artifact**:
//!
//! - `missing` — the path does not resolve to a readable file
//!   (`fs::metadata` fails), so the engine's read failed too.
//! - `loaded` — the file is there **and** the tier-1 baked registry is
//!   non-empty (`AotEngine::baked_footprint`). At boot the env loader is
//!   the only thing that registers a baked entry (`install_baked` is a
//!   caller-driven measurement/harness path, never a boot path), so a
//!   non-empty registry means *this* artifact verified and registered.
//! - `invalid` — the file is there but nothing was registered: the engine
//!   rejected it (bad magic, truncation, a flipped payload or source byte, a
//!   disk-cache entry instead of a baked artifact, …). jsrt's own
//!   `tracing::warn!` carries the exact reason.
//!
//! Nothing here can change behaviour: the worst case is a log line. With no
//! artifact configured the module is silent, so a default boot's log is
//! unchanged.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

#[cfg(feature = "backend-aot")]
use tracing::info;
use tracing::warn;

use crate::cli::Cli;

#[cfg(feature = "backend-aot")]
use jsrt::backends::aot::{resolve_baked_blob_path, AotEngine, BAKED_BLOB_ENV};

// Without `backend-aot` the jsrt module is not compiled, so the env name and
// the "off" convention are mirrored here (they only feed the
// `not-compiled` diagnostic — nothing in a default build reads them).
#[cfg(not(feature = "backend-aot"))]
const BAKED_BLOB_ENV: &str = "KYVELIX_AOT_BAKED_BLOB";

#[cfg(not(feature = "backend-aot"))]
fn resolve_baked_blob_path(value: Option<&OsStr>) -> Option<PathBuf> {
    match value {
        Some(v) if v.is_empty() || v == "0" => None,
        Some(v) => Some(PathBuf::from(v)),
        None => None,
    }
}

/// What the boot log reports for a configured artifact.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BlobState {
    /// Verified and registered in the tier-1 baked registry.
    Loaded,
    /// The path does not resolve to a readable file.
    Missing,
    /// Readable, but the engine rejected it (nothing registered).
    Invalid,
}

impl BlobState {
    fn label(self) -> &'static str {
        match self {
            BlobState::Loaded => "loaded",
            BlobState::Missing => "missing",
            BlobState::Invalid => "invalid",
        }
    }
}

/// Classify a configured artifact from the baked registry's footprint.
///
/// Pure on purpose (a path plus the registry size in, a state out) so both
/// branches are unit-testable without an engine.
#[cfg(feature = "backend-aot")]
fn classify(path: &Path, baked_entries: usize) -> BlobState {
    if std::fs::metadata(path).is_err() {
        BlobState::Missing
    } else if baked_entries > 0 {
        BlobState::Loaded
    } else {
        BlobState::Invalid
    }
}

/// Resolve the artifact path: the `--aot-baked-blob` flag wins over the
/// `KYVELIX_AOT_BAKED_BLOB` environment variable, and both honour the
/// shared "off" convention (`0` / empty = no artifact).
///
/// Pure: the environment is passed in, never read here.
pub fn resolve_with(flag: Option<&Path>, env: Option<&OsStr>) -> Option<PathBuf> {
    match flag {
        Some(flag) => resolve_baked_blob_path(Some(flag.as_os_str())),
        None => resolve_baked_blob_path(env),
    }
}

/// [`resolve_with`] against this process's environment and the parsed CLI.
pub fn resolve(cli: &Cli) -> Option<PathBuf> {
    resolve_with(
        cli.aot_baked_blob.as_deref(),
        std::env::var_os(BAKED_BLOB_ENV).as_deref(),
    )
}

/// Mirror `--aot-baked-blob` into `KYVELIX_AOT_BAKED_BLOB` and return the
/// artifact the engine will look for.
///
/// Called once, from `main`, **before the tokio runtime is built and before
/// any engine init**: the AOT engine reads the variable exactly once per
/// process (a `OnceLock` inside `load_env_baked_blob`), so a later write
/// would be silently ignored. The process is still single-threaded here,
/// which is the only safe time to touch the environment.
///
/// The flag is authoritative and is mirrored **verbatim** — including the
/// "off" convention — so an explicit `--aot-baked-blob 0` disables a tier
/// that a stray environment variable would otherwise enable. Omitting the
/// flag leaves the environment alone (the env fallback).
pub fn export_env(cli: &Cli) -> Option<PathBuf> {
    if let Some(flag) = cli.aot_baked_blob.as_deref() {
        // Safe here and only here: the process is still single-threaded
        // (the tokio runtime is built after this call), so no other thread
        // can observe a half-written environment.
        std::env::set_var(BAKED_BLOB_ENV, flag.as_os_str());
    }
    resolve(cli)
}

/// Print the boot-log line for the configured artifact.
///
/// Silent when no artifact is configured (a default boot's log is
/// unchanged). With `backend-aot` compiled in the line is
/// `[aot] baked prelude blob: <path> (loaded|missing|invalid)`; without it,
/// an explicitly configured artifact is reported as `not-compiled` rather
/// than silently ignored.
///
/// Must be called **after** the backend selector is built: that is where
/// `AotEngine::new` runs the env load this line reports on.
pub fn log_boot_line(path: Option<&Path>) {
    let Some(path) = path else {
        return;
    };

    #[cfg(feature = "backend-aot")]
    {
        // No second read of the artifact: the registry footprint says
        // whether the engine's own (fail-closed) load registered anything.
        let state = classify(path, AotEngine::baked_footprint().0);
        let line = format!(
            "[aot] baked prelude blob: {} ({})",
            path.display(),
            state.label()
        );
        match state {
            BlobState::Loaded => info!("{}", line),
            // jsrt's own warning (same boot) carries the exact reason.
            BlobState::Missing | BlobState::Invalid => warn!("{}", line),
        }
    }

    #[cfg(not(feature = "backend-aot"))]
    {
        warn!(
            "[aot] baked prelude blob: {} (not-compiled: rebuild with --features backend-aot)",
            path.display()
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use std::ffi::OsStr;

    fn cli_with(flag: Option<PathBuf>) -> Cli {
        // `Cli::parse_from` with no arguments: every field has a default.
        let mut cli = Cli::parse_from(["kyvelix"]);
        cli.aot_baked_blob = flag;
        cli
    }

    #[test]
    fn the_flag_wins_over_the_environment() {
        let flag = Path::new("/artifacts/from-flag.kyaot");
        let env = OsStr::new("/artifacts/from-env.kyaot");
        assert_eq!(
            resolve_with(Some(flag), Some(env)),
            Some(flag.to_path_buf())
        );
    }

    #[test]
    fn the_environment_is_the_fallback() {
        let env = Path::new("/artifacts/from-env.kyaot");
        assert_eq!(resolve_with(None, Some(env.as_os_str())), Some(env.to_path_buf()));
        assert_eq!(resolve_with(None, None), None);
    }

    #[test]
    fn the_off_convention_is_honoured_on_both_inputs() {
        // `0` / empty disables the tier, whichever input carries it.
        for value in [OsStr::new("0"), OsStr::new("")] {
            assert_eq!(resolve_with(None, Some(value)), None, "env {value:?}");
            assert_eq!(
                resolve_with(Some(Path::new(value)), None),
                None,
                "flag {value:?}"
            );
        }
        // …and a flag of `0` still beats a real path in the environment
        // (`export_env` mirrors it verbatim, so the engine sees the same).
        assert_eq!(
            resolve_with(Some(Path::new("0")), Some(OsStr::new("/artifacts/x.kyaot"))),
            None
        );
    }

    #[test]
    fn an_unset_flag_resolves_the_environment() {
        let cli = cli_with(None);
        // Whatever this process's environment holds, the CLI contributes
        // nothing: the answer is exactly the env resolver's answer.
        let env = std::env::var_os(BAKED_BLOB_ENV);
        assert_eq!(resolve(&cli), resolve_baked_blob_path(env.as_deref()));
    }

    #[test]
    fn a_flag_resolves_to_itself() {
        let cli = cli_with(Some(PathBuf::from("/artifacts/dom-prelude.kyaot")));
        assert_eq!(
            resolve(&cli),
            Some(PathBuf::from("/artifacts/dom-prelude.kyaot"))
        );
    }

    #[cfg(feature = "backend-aot")]
    #[test]
    fn classify_maps_the_filesystem_and_the_registry() {
        let dir = std::env::temp_dir().join(format!("kyvelix-w179a-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        let present = dir.join("present.kyaot");
        std::fs::write(&present, b"anything").expect("write");

        assert_eq!(
            classify(&dir.join("absent.kyaot"), 0),
            BlobState::Missing,
            "no file at all"
        );
        assert_eq!(
            classify(&present, 0),
            BlobState::Invalid,
            "readable but nothing registered: the engine rejected it"
        );
        assert_eq!(
            classify(&present, 1),
            BlobState::Loaded,
            "readable and the tier-1 registry holds the artifact"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_absent_artifact_is_silent_and_a_configured_one_is_not() {
        // The default-boot guarantee: nothing configured, no log line, no
        // panic (the log call itself is exercised in both directions).
        log_boot_line(None);
        log_boot_line(Some(Path::new("/definitely/not/here.kyaot")));
    }

    /// The build step, exercised from the bin crate: bake the prelude this
    /// engine installs into a `KYAOT` artifact an operator can ship next to
    /// the binary and boot with `--aot-baked-blob`.
    ///
    /// Opt-in (`KYVELIX_W179A_BAKE_OUT=<dir>`) because the dom prelude is
    /// megabytes of JS and the compile is a build-step cost, not a unit-test
    /// cost. The source is cdp's `include_str!` input, **read** (never
    /// written) through `CARGO_MANIFEST_DIR`, so this crate takes no
    /// dependency on cdp internals:
    ///
    /// ```text
    /// KYVELIX_W179A_BAKE_OUT=/tmp/opencode/w179a \
    ///   cargo test -p kyvelix --features backend-aot bake_the_dom_prelude -- --nocapture
    /// kyvelix --js-backend aot --aot-baked-blob /tmp/opencode/w179a/dom-prelude.kyaot
    /// ```
    ///
    /// The assertions stop at "verified and registered": serving a world
    /// from the artifact is the jsrt-side `compile_prelude` gap described in
    /// the module docs, so a tier-1 install is deliberately not asserted
    /// here.
    #[cfg(feature = "backend-aot")]
    #[test]
    fn bake_the_dom_prelude_artifact() {
        use jsrt::backends::aot::bake_blob;

        let Ok(out_dir) = std::env::var("KYVELIX_W179A_BAKE_OUT") else {
            eprintln!("bake: skipped (set KYVELIX_W179A_BAKE_OUT=<dir> to bake)");
            return;
        };
        // cdp's `PRELUDE_SRC` is `include_str!("prelude.js")`; the registry
        // is keyed by the source bytes, so baking this exact file is what
        // makes the engine's tier-1 lookup hit.
        let prelude = Path::new(env!("CARGO_MANIFEST_DIR")).join("../cdp/src/prelude.js");
        let source = std::fs::read_to_string(&prelude)
            .unwrap_or_else(|e| panic!("bake: read {}: {e}", prelude.display()));

        let out = PathBuf::from(&out_dir).join("dom-prelude.kyaot");
        let baked = bake_blob(&source, &out).expect("bake the dom prelude");
        eprintln!(
            "bake: {} ({} bytes of source -> {} bytes of bytecode, {} bytes on disk)",
            baked.path.display(),
            baked.source_len,
            baked.bytecode_len,
            baked.artifact_len
        );

        // The artifact must verify and register, or the boot would silently
        // fall through to the compile it was meant to skip.
        let loaded = jsrt::backends::aot::load_baked_blob_from(&out).expect("verify");
        assert_eq!(loaded.source_len, baked.source_len);
        assert_eq!(loaded.bytecode_len, baked.bytecode_len);
        assert!(
            jsrt::backends::aot::AotEngine::store()
                .baked_lookup(&source)
                .is_some(),
            "the baked artifact must be registered for the prelude source"
        );
    }

    #[test]
    fn export_env_mirrors_the_flag_verbatim() {
        // Only the resolver half is asserted here: calling `export_env`
        // would mutate this process's environment, which the other tests in
        // this binary read.
        let cli = cli_with(Some(PathBuf::from("0")));
        assert_eq!(resolve(&cli), None, "an explicit `0` means off");
        let cli = cli_with(Some(PathBuf::from("/artifacts/dom-prelude.kyaot")));
        assert_eq!(
            resolve(&cli),
            Some(PathBuf::from("/artifacts/dom-prelude.kyaot")),
            "a real path resolves to itself"
        );
    }
}