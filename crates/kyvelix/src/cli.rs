use clap::Parser;
use std::path::PathBuf;

use crate::scrape::ScrapeCommand;

#[derive(Parser, Debug, Clone)]
#[command(name = "kyvelix", version, about = "KYVELIX Browser Engine")]
pub struct Cli {
    /// KYVELIX-WKA39: optional operator subcommand. With no subcommand the
    /// binary boots the CDP engine exactly as before; `kyvelix scrape …`
    /// runs the first-class scrape loop and never starts the server.
    #[command(subcommand)]
    pub command: Option<ScrapeCommand>,

    #[arg(long, short = 'p', default_value = "9222")]
    pub remote_debugging_port: u16,

    #[arg(long, value_name = "PATH")]
    pub remote_debugging_pipe: Option<PathBuf>,

    /// KYVELIX-W244A/W245A: fingerprint persona profile selected at boot
    /// (G6). Every new target derives its fp prelude, TLS identity and
    /// entropy seeds from this persona; the `Kyvelix.setPersona` CDP method
    /// (W241A) switches the active persona at runtime and re-injects the
    /// prelude into live targets. The name is resolved through
    /// `fp::persona::PersonaProfile` and the boot profile is registered as
    /// the active persona in the process-global fp registry.
    ///
    /// Valid values are enforced by clap (fail-fast at parse time with the
    /// list below); the boot path keeps its own check as defense in depth.
    #[arg(
        long,
        default_value = "chrome131-win11",
        value_parser = [
            "chrome131-win11",
            "chrome131-macos",
            "chrome131-linux",
            "chrome131-headless-linux",
            "chrome131-android",
            "firefox-linux",
        ]
    )]
    pub profile: String,

    /// Profile directory: engine-side profile root. The engine reads exactly
    /// one thing from it — the per-origin JS backend map, loaded from
    /// `<profile-dir>/backend-map.json` when `--backend-map` is omitted
    /// (KYVELIX-W72A/W251A).
    ///
    /// KYVELIX-WKA153: this is **not** a session store. Page cookies live in
    /// the per-target network cookie jar (`cdp`'s `NetState`) and are never
    /// written back here, so an engine restarted on the same `--profile-dir`
    /// starts with an empty jar — WKA145 §6.2 measured **0 cookies restored**
    /// and a directory left **empty**. Durable per-host sessions (cookies,
    /// `localStorage`, `sessionStorage`, IndexedDB) are
    /// `kyvelix scrape --session-dir DIR`: its child engine is handed
    /// `KYVELIX_STORAGE_DIR` and the CLI writes the cookie jar itself.
    #[arg(long, value_name = "DIR")]
    pub profile_dir: Option<PathBuf>,

    #[arg(long, default_value = "info")]
    pub log_level: String,

    #[arg(long)]
    pub headless: bool,

    #[arg(long)]
    pub headful_lie: bool,

    #[arg(long)]
    pub process_per_tab: bool,

    #[arg(long)]
    pub process_per_origin: bool,

    #[arg(long)]
    pub deterministic: bool,

    #[arg(long, default_value = "2")]
    pub cold_pool_size: usize,

    #[arg(long)]
    pub proxy: Option<String>,

    #[arg(long)]
    pub proxy_chain: Vec<String>,

    #[arg(long)]
    pub accept_insecure_certs: bool,

    #[arg(long)]
    pub disable_javascript: bool,

    #[arg(long)]
    pub offline: bool,

    /// JS runtime engine. `auto` = per-origin selection: the `--backend-map`
    /// origin patterns decide (e.g. Bun for matching origins when
    /// `backend-bun` is compiled in); with no matching rule the selector's
    /// build default applies.
    ///
    /// KYVELIX-W295A (user directive 2026-12-11): **JavaScriptCore is the
    /// DEFAULT engine.** `auto` resolves to `jsc` whenever the binary was
    /// built with the `backend-jsc` feature (part of this crate's default
    /// feature set) and the linked system `libjavascriptcoregtk-4.1` works;
    /// QuickJS — always built — is the fallback, selected explicitly with
    /// `--js-backend quickjs` (or a `quickjs` backend-map rule) and
    /// automatically whenever JSC is not compiled in or not working. The
    /// clap default stays `auto` (not `"jsc"`) on purpose: forcing jsc
    /// process-wide would outrank `--backend-map` routing and the
    /// WASM→V8/Node hints and would warn "forced but not compiled" on a
    /// QuickJS-only build; `auto` lets the selector apply the same
    /// precedence rules to the default as to every other decision.
    ///
    /// KYVELIX-W156A: `aot` selects the AOT engine (bytecode-first prelude
    /// tiers over the shared-world QuickJS runtime). It is only accepted
    /// when the binary was built with `--features backend-aot`; without the
    /// feature the selector logs "AOT backend forced but not compiled" and
    /// falls back to the build default.
    ///
    /// KYVELIX-W281A: `jsc` forces the real JavaScriptCore backend
    /// explicitly — the **speed** role of the two-engine split (and, since
    /// KYVELIX-W295A, the process default). Only honoured when the binary
    /// was built with `--features backend-jsc` (it links the system
    /// `libjavascriptcoregtk-4.1`; the default build is dynamic for that
    /// reason — see `crates/kyvelix/Cargo.toml`); without the feature the
    /// selector logs "JSC backend forced but not compiled" and falls back
    /// to QuickJS. The same routing is available as the `speed` workload
    /// preset (`jsrt::selector::WorkloadProfile::Speed`).
    #[arg(long, default_value = "auto", value_parser = ["auto", "quickjs", "v8", "node", "bun", "aot", "jsc"])]
    pub js_backend: String,

    /// KYVELIX-W72A: JSON file mapping origin patterns to JS backends
    /// (`{"rules": [{"pattern": "*.bun-app.test", "backend": "bun"}]}`;
    /// see docs/backend-map.example.json). Consulted per URL at target
    /// creation/navigation via `BackendSelector::for_url`. When omitted,
    /// `<profile-dir>/backend-map.json` is used if it exists.
    #[arg(long, value_name = "FILE")]
    pub backend_map: Option<PathBuf>,

    /// KYVELIX-W179A: build-time baked AOT prelude artifact (the `KYAOT`
    /// file `jsrt::backends::aot::bake_blob` writes at build time).
    ///
    /// The path is mirrored into `KYVELIX_AOT_BAKED_BLOB` **before engine
    /// init**, so a binary built with `--features backend-aot` boots with the
    /// tier-1 blob: the engine finds, verifies and registers it (W172A), and
    /// every world that asks for that source installs it from bytecode with
    /// zero compile and zero hashing instead of paying the parse+compile (or
    /// the disk-cache read). Omit the flag to fall back to the
    /// `KYVELIX_AOT_BAKED_BLOB` environment variable; `0` (or an empty
    /// value) disables the tier, the shared `KYVELIX_*` "off" convention.
    ///
    /// Fail-closed and behaviour-neutral: a missing, stale, truncated or
    /// tampered artifact is a warning and a no-op — the boot continues down
    /// the ordinary prelude chain (store → disk → compile). The boot log
    /// reports the outcome as
    /// `[aot] baked prelude blob: <path> (loaded|missing|invalid)`.
    ///
    /// Ignored (with a `not-compiled` log line) unless the binary was built
    /// with `--features backend-aot`; the default build is unchanged.
    #[arg(long, value_name = "PATH")]
    pub aot_baked_blob: Option<PathBuf>,

    /// KYVELIX-W186A: print the deterministic build stamp as JSON and exit.
    ///
    /// The stamp is compiled in by `build.rs` (no wall clock, no absolute
    /// paths): `version` from Cargo.toml, `git_commit` (`"unknown"` outside a
    /// repository), and `source_date_epoch` — the honoured `SOURCE_DATE_EPOCH`
    /// or a fixed default — rendered as `build_timestamp`. Two builds of the
    /// same tree with the same `SOURCE_DATE_EPOCH` print the identical stamp
    /// (M12 reproducible-builds prep).
    #[arg(long)]
    pub build_info: bool,

    /// KYVELIX-W277A: event-driven CDP readiness signal. When set, the engine
    /// writes a small JSON file (`{"ready": true, "port": ..., ...}`,
    /// atomically via tmp+rename) the moment the CDP listener accepts TCP
    /// connections — replacing a launcher's 0–50 ms-per-attempt
    /// `/json/version` poll with a file event. Falls back to
    /// `$KYVELIX_READY_FILE`; unset means no file is written (default boot
    /// unchanged).
    #[arg(long, value_name = "PATH")]
    pub ready_file: Option<PathBuf>,

    /// KYVELIX-W771A: process memory watchdog limit in MiB. `0` (the default)
    /// disables the guard, so existing runs are unchanged. Overrides
    /// `$KYVELIX_MAX_RSS_MB`. Recommended for an extraction fleet: **4096**.
    ///
    /// When RSS crosses the limit the engine logs a `[memguard]` line,
    /// closes the browser (failing every in-flight navigation/target with
    /// the normal "browser closed" error) and, if memory is still over the
    /// limit 2 s later — or at 125 % of the limit immediately — exits with
    /// code **75** (`EX_TEMPFAIL`) instead of letting the kernel OOM-killer
    /// pick a victim. A single pathological page can then never take down
    /// the host. Only this process is ever affected.
    #[arg(long, value_name = "MB")]
    pub mem_limit_mb: Option<u64>,

    /// KYVELIX-W771A: internal watchdog self-check. Allocates `MB` MiB,
    /// touches every page and waits (bounded by
    /// `$KYVELIX_MEMGUARD_SELFTEST_MS`, default 20 s) for the guard to end
    /// the process with exit code 75. Used by the bounded integration test;
    /// never part of a normal boot.
    #[arg(long, hide = true, value_name = "MB")]
    pub memguard_selftest: Option<u64>,
}

impl Cli {
    pub fn cdp_endpoint(&self) -> String {
        if let Some(pipe) = &self.remote_debugging_pipe {
            format!("pipe:{}", pipe.display())
        } else {
            format!("ws://127.0.0.1:{}", self.remote_debugging_port)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::{CommandFactory, Parser};
    use std::path::Path;

    /// Every built-in persona profile name (kept in sync with
    /// `fp::persona::PersonaProfile::all` by the help-documentation test
    /// below, which asserts each name is a clap `possible value`).
    const PROFILES: &[&str] = &[
        "chrome131-win11",
        "chrome131-macos",
        "chrome131-linux",
        "chrome131-headless-linux",
        "chrome131-android",
        "firefox-linux",
    ];

    fn parse(args: &[&str]) -> Cli {
        Cli::parse_from(std::iter::once("kyvelix").chain(args.iter().copied()))
    }

    #[test]
    fn defaults_are_backward_compatible() {
        let cli = parse(&[]);
        assert_eq!(cli.remote_debugging_port, 9222);
        assert_eq!(cli.log_level, "info");
        // W251A: `auto` is the default — no process-wide forced backend.
        assert_eq!(cli.js_backend, "auto");
        // G6/W244A: the default persona profile.
        assert_eq!(cli.profile, "chrome131-win11");
        assert!(cli.backend_map.is_none());
        assert!(cli.aot_baked_blob.is_none());
        assert!(cli.profile_dir.is_none());
        assert!(!cli.headless);
        assert!(!cli.build_info);
    }

    #[test]
    fn every_built_in_persona_profile_is_accepted() {
        for name in PROFILES {
            assert_eq!(parse(&["--profile", name]).profile, *name);
        }
    }

    #[test]
    fn an_unknown_persona_profile_is_rejected_at_parse_time() {
        // Fail-fast: clap rejects it with the possible-values list instead
        // of letting the boot path error after engine init.
        let err = Cli::try_parse_from(["kyvelix", "--profile", "safari17-macos"])
            .expect_err("unknown profile must be rejected");
        assert!(err.to_string().contains("chrome131-win11"));
    }

    #[test]
    fn backend_selection_flags_parse() {
        let cli = parse(&[
            "--js-backend",
            "quickjs",
            "--backend-map",
            "/etc/kyvelix/backend-map.json",
            "--aot-baked-blob",
            "/etc/kyvelix/dom-prelude.kyaot",
            "--profile-dir",
            "/var/lib/kyvelix/profile",
            "--profile",
            "firefox-linux",
        ]);
        assert_eq!(cli.js_backend, "quickjs");
        assert_eq!(cli.profile, "firefox-linux");
        assert_eq!(
            cli.backend_map.as_deref(),
            Some(Path::new("/etc/kyvelix/backend-map.json"))
        );
        assert_eq!(
            cli.aot_baked_blob.as_deref(),
            Some(Path::new("/etc/kyvelix/dom-prelude.kyaot"))
        );
        assert_eq!(
            cli.profile_dir.as_deref(),
            Some(Path::new("/var/lib/kyvelix/profile"))
        );
    }

    #[test]
    fn an_unknown_js_backend_is_rejected() {
        assert!(Cli::try_parse_from(["kyvelix", "--js-backend", "spidermonkey"]).is_err());
    }

    #[test]
    fn jsc_is_an_accepted_js_backend() {
        // KYVELIX-W281A: `jsc` (the speed backend) is a valid
        // `--js-backend` value; unknown names are still rejected.
        assert_eq!(parse(&["--js-backend", "jsc"]).js_backend, "jsc");
        let help = Cli::command().render_help().to_string();
        assert!(help.contains("jsc"), "--help must list the jsc backend");
    }

    #[test]
    fn w295a_js_backend_default_is_auto_not_forced_jsc() {
        // KYVELIX-W295A (user directive 2026-12-11): JavaScriptCore is the
        // DEFAULT engine, but the clap default stays `auto` — forcing `jsc`
        // process-wide would outrank `--backend-map` routing and the
        // WASM→V8/Node hints (and would warn "forced but not compiled" on a
        // QuickJS-only build). `auto` lets the selector apply its precedence
        // rules to the default decision; `quickjs` remains the explicit
        // fallback value. (The selector-side default assertion lives in
        // `jsrt::selector::tests::test_jsc_is_the_default_engine`.)
        let cli = parse(&[]);
        assert_eq!(cli.js_backend, "auto");
        assert_eq!(parse(&["--js-backend", "quickjs"]).js_backend, "quickjs");
        assert_eq!(parse(&["--js-backend", "jsc"]).js_backend, "jsc");
    }

    #[test]
    fn help_documents_the_backend_and_persona_flags() {
        // KYVELIX-W256A: the audit guarantee — `--help` must document the
        // backend-selection map, the forced backend, the AOT blob and the
        // persona profile selection, including every valid profile name.
        let help = Cli::command().render_help().to_string();
        for needle in [
            "--js-backend",
            "--backend-map",
            "--aot-baked-blob",
            "--profile",
            "--profile-dir",
        ] {
            assert!(help.contains(needle), "--help missing {needle}");
        }
        for name in PROFILES {
            assert!(help.contains(name), "--help missing persona {name}");
        }
    }

    #[test]
    fn cdp_endpoint_formats_ws_and_pipe() {
        let cli = parse(&[]);
        assert_eq!(cli.cdp_endpoint(), "ws://127.0.0.1:9222");
        let cli = parse(&["--remote-debugging-port", "9333"]);
        assert_eq!(cli.cdp_endpoint(), "ws://127.0.0.1:9333");
        let cli = parse(&["--remote-debugging-pipe", "/dev/fd/3"]);
        assert_eq!(cli.cdp_endpoint(), "pipe:/dev/fd/3");
    }

    #[test]
    fn ready_file_flag_parses_and_defaults_to_none() {
        // KYVELIX-W277A: the readiness signal is opt-in; the default boot
        // must not write anything.
        assert_eq!(parse(&[]).ready_file, None);
        let cli = parse(&["--ready-file", "/run/kyvelix.ready"]);
        assert_eq!(
            cli.ready_file.as_deref(),
            Some(Path::new("/run/kyvelix.ready"))
        );
    }

    #[test]
    fn w771a_mem_limit_flag_parses_and_defaults_to_off() {
        // KYVELIX-W771A: the memory watchdog is off by default so every
        // existing WPT/soak/gate run is unchanged; `--mem-limit-mb 0` is an
        // explicit "off" and a positive value arms the guard.
        assert_eq!(parse(&[]).mem_limit_mb, None);
        assert_eq!(parse(&["--mem-limit-mb", "0"]).mem_limit_mb, Some(0));
        assert_eq!(parse(&["--mem-limit-mb", "4096"]).mem_limit_mb, Some(4096));
        assert_eq!(parse(&[]).memguard_selftest, None);
        assert_eq!(
            parse(&["--memguard-selftest", "64"]).memguard_selftest,
            Some(64)
        );
        // A non-numeric limit is rejected at parse time.
        assert!(Cli::try_parse_from(["kyvelix", "--mem-limit-mb", "lots"]).is_err());
        // The public flag is documented in --help; the self-check is hidden.
        let help = Cli::command().render_help().to_string();
        assert!(help.contains("--mem-limit-mb"), "--help missing --mem-limit-mb");
        assert!(
            !help.contains("--memguard-selftest"),
            "the internal self-check must stay out of --help"
        );
    }
}