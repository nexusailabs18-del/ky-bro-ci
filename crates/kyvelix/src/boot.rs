use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use anyhow::Result;
use tracing::info;

use crate::aot_baked;
use crate::build_info;
use crate::cli::Cli;
use crate::ready;
use kyvelix_core::browser::BrowserImpl;
use kyvelix_core::scheduler::Scheduler;
use kyvelix_core::event_bus::EventBus;
use cdp::dispatch::Dispatcher;
use cdp::server::CdpServer;
use jsrt::selector::{BackendMap, BackendSelector, SelectorConfigBuilder, BackendKind};

/// Boot context for the single-binary KYVELIX engine.
///
/// M1: scheduler/event-bus init, CDP listener with Chrome-identical
/// `/json/version`, WebSocket + FD 3/4 pipe transports (readme.md §4.1, §9).
pub struct BootContext {
    pub browser: Arc<BrowserImpl>,
    // TODO(M2+): scheduler/event_bus read once runtime wiring lands
    #[allow(dead_code)]
    pub scheduler: Arc<Scheduler>,
    #[allow(dead_code)]
    pub event_bus: Arc<EventBus>,
    /// Keeps the CDP listener task alive for the process lifetime.
    _cdp_task: Option<tokio::task::JoinHandle<()>>,
    start_time: Instant,
}

impl BootContext {
    pub async fn new(cli: Cli, aot_baked_blob: Option<PathBuf>) -> Result<Self> {
        let start_time = Instant::now();
        info!("Starting KYVELIX boot sequence");

        // KYVELIX-W186A: log the deterministic build stamp (version, git
        // commit, SOURCE_DATE_EPOCH-derived timestamp) once at boot so any
        // running engine can be traced back to the exact source state.
        // KYVELIX-W277A: `summary()` allocates a String — only pay for it
        // when the INFO level is actually enabled (a `--log-level warn` boot
        // must not allocate for a line nobody reads).
        if tracing::enabled!(tracing::Level::INFO) {
            info!("Build: {}", build_info::summary());
        }

        let scheduler = Arc::new(Scheduler::new()?);
        info!("Scheduler initialized ({:?})", start_time.elapsed());
        crate::boot_mark(start_time, "scheduler_init");

        let event_bus = Arc::new(EventBus::new());
        info!("Event bus initialized ({:?})", start_time.elapsed());
        crate::boot_mark(start_time, "event_bus_init");

        let browser = Arc::new(BrowserImpl::new(
            scheduler.clone(),
            event_bus.clone(),
            cli.cold_pool_size,
        )?);
        info!("Browser core initialized ({:?})", start_time.elapsed());
        crate::boot_mark(start_time, "browser_core_init");

        // Build selector config from CLI (Task 2: --js-backend becomes force_backend).
        // KYVELIX-W72A (wave-72 directive): `--js-backend auto` no longer forces
        // a process-wide engine — per-origin selection is driven by the backend
        // map (`--backend-map` / `<profile-dir>/backend-map.json`), consulted
        // per URL via `BackendSelector::for_url` at target creation/navigation.
        // A map rule naming e.g. Bun only wins when the `backend-bun` feature
        // is compiled in; otherwise the selector falls back to the build
        // default with a warning.
        // KYVELIX-W295A (user directive 2026-12-11): with no map rule and no
        // hint the build default is **JavaScriptCore** (the `backend-jsc`
        // feature is in this crate's default feature set); QuickJS remains the
        // always-built scale/soak backend and the automatic fallback —
        // `--js-backend quickjs` (or a `quickjs` map rule) selects it
        // explicitly.
        // `--js-backend quickjs|v8|node|bun|aot|jsc` still forces one backend
        // process-wide.
        let force_backend = force_backend_from(&cli.js_backend);

        // KYVELIX-W72A: load the per-origin backend map. `--backend-map FILE`
        // wins; otherwise `<profile-dir>/backend-map.json` when present.
        let backend_map = if let Some(path) = &cli.backend_map {
            BackendMap::load_file(path)
                .map_err(|e| anyhow::anyhow!("Failed to load backend map: {e}"))?
        } else if let Some(dir) = &cli.profile_dir {
            let candidate = dir.join("backend-map.json");
            if candidate.is_file() {
                BackendMap::load_file(&candidate)
                    .map_err(|e| anyhow::anyhow!("Failed to load backend map: {e}"))?
            } else {
                BackendMap::default()
            }
        } else {
            BackendMap::default()
        };
        if !backend_map.is_empty() {
            info!(
                "Backend map loaded: {} rule(s){}",
                backend_map.rules.len(),
                cli.backend_map
                    .as_ref()
                    .map(|p| format!(" from {}", p.display()))
                    .unwrap_or_else(|| " from <profile-dir>/backend-map.json".to_string())
            );
        }

        // KYVELIX-WKA153: `--profile-dir` is not a session store, and an
        // operator must not be left believing it is one. The engine reads only
        // `<profile-dir>/backend-map.json` from it; page cookies live in the
        // per-target network cookie jar (`cdp`'s `NetState`) and are never
        // written back, so a restart on the same directory restores nothing
        // (WKA145 §6.2: 0 cookies restored, directory left empty). The durable
        // path is `kyvelix scrape --session-dir`, whose child engine is handed
        // `KYVELIX_STORAGE_DIR` — so the note is suppressed exactly when that
        // variable is present (i.e. this process is a session-run child).
        if let Some(dir) = profile_dir_without_session(
            cli.profile_dir.as_deref(),
            std::env::var_os(stor::STORAGE_DIR_ENV).as_deref(),
        ) {
            tracing::warn!(
                "--profile-dir {} is not a session store: page cookies are NOT persisted \
                 across restarts (WKA145 §6.2 measured 0 restored and an empty directory). \
                 Durable per-host sessions use `kyvelix scrape --session-dir DIR`.",
                dir.display()
            );
        }

        let selector_config = SelectorConfigBuilder::new()
            .force_backend(force_backend)
            .backend_map(backend_map)
            .enable_fallback(true)
            .detect_wasm(true)
            .detect_node_api(true)
            .build();

        let selector = Arc::new(
            BackendSelector::new(selector_config)
                .map_err(|e| anyhow::anyhow!("Failed to create backend selector: {}", e))?,
        );
        // KYVELIX-W72A: publish the selector process-wide so the CDP dispatch
        // hook can call `BackendSelector::global().for_url(url)` at target
        // creation/navigation without any dispatcher signature change.
        BackendSelector::install_global(selector.clone());
        crate::boot_mark(start_time, "selector_init");

        // KYVELIX-W179A: report the build-time baked AOT artifact. This is
        // the first point where the answer exists: `BackendSelector::new`
        // above constructs the AOT engine, and `AotEngine::new` is where the
        // `KYVELIX_AOT_BAKED_BLOB` load (verify + register, fail-closed)
        // happened. Silent when no artifact is configured.
        aot_baked::log_boot_line(aot_baked_blob.as_deref());

        // Select default engine (used for CDP server initialization); with
        // `auto` this is QuickJS unless the map has a catch-all rule.
        let (default_decision, js_engine) = selector.select_for_url("about:blank");
        info!(
            "JS engine selected: {} (reason: {:?})",
            default_decision.backend.as_str(),
            default_decision.reason
        );
        // KYVELIX-W277A: the per-rule backend-map self-check (which resolves
        // each pattern's representative URL through `for_url` so the log shows
        // e.g. `JS engine selected: bun (reason: BackendMap) for
        // https://*.bun.test/`) moved off the boot path — see the deferred
        // task below. No engine state depends on it.

        // G6: `--profile <name>` selects the fingerprint persona at boot.
        let persona_profile = resolve_persona_profile(&cli.profile)
            .map_err(|e| anyhow::anyhow!(e))?;
        info!("Persona profile: {}", persona_profile.name());
        crate::boot_mark(start_time, "persona_resolve");

        // KYVELIX-W277A: the backend-map rule self-check below resolves one
        // representative URL per rule purely for the boot log — no engine
        // state depends on it. Defer it off the boot path (it only runs when
        // a map is configured at all; the default boot has zero rules).
        if !selector.backend_map().rules.is_empty() {
            let selector_bg = selector.clone();
            tokio::spawn(async move {
                for rule in &selector_bg.backend_map().rules {
                    let example = BackendMap::example_url(&rule.pattern);
                    let d = selector_bg.for_url_decision(&example);
                    info!(
                        "JS engine selected: {} (reason: {:?}) for {} [backend-map rule '{}' -> {}]",
                        d.backend.as_str(),
                        d.reason,
                        example,
                        rule.pattern,
                        rule.backend.as_str()
                    );
                }
            });
        }

        let mut cdp_task = None;
        if cli.remote_debugging_port > 0 {
            let server = CdpServer::new(browser.clone(), cli.remote_debugging_port, js_engine.clone(), persona_profile);
            cdp_task = Some(Arc::new(server).start());
            // KYVELIX-W277A: log the port directly — `cli.cdp_endpoint()`
            // allocates a String for a line the boot path does not need.
            info!("CDP server started at 127.0.0.1:{} ({:?})", cli.remote_debugging_port, start_time.elapsed());
            crate::boot_mark(start_time, "cdp_server_start");

            // KYVELIX-W277A: event-driven readiness. The listener binds
            // inside the spawned CDP task, so the bin cannot know the exact
            // bind instant without touching cdp — the ready task awaits the
            // KYVELIX-W564A `CdpListeningLayer` notification from cdp's
            // "CDP listening on" event, confirms the port accepts a
            // connection, and publishes the ready file. A launcher watching
            // the file replaces its 0–50 ms-per-attempt `/json/version`
            // poll with a single event.
            if let Some(path) = ready::resolve_path(&cli) {
                let port = cli.remote_debugging_port;
                tokio::spawn(async move {
                    ready::wait_and_signal(port, path).await;
                });
            }
        }
        if cli.remote_debugging_pipe.is_some() {
            cdp::pipe::start(Arc::new(Dispatcher::new(browser.clone(), js_engine.clone(), persona_profile)));
            info!("CDP pipe transport started ({:?})", start_time.elapsed());
            crate::boot_mark(start_time, "cdp_pipe_start");
            // The FD 3/4 pipe is usable as soon as `start` returns — no port
            // to probe, so the signal is immediate.
            if let Some(path) = ready::resolve_path(&cli) {
                if let Err(e) = ready::write_atomic(&path, &ready::pipe_payload()) {
                    tracing::warn!("ready-file: failed to write {}: {e}", path.display());
                } else {
                    info!("CDP ready signal written: {} (pipe transport)", path.display());
                }
            }
        }

        let elapsed = start_time.elapsed();
        info!("Boot complete in {:?} (target: <=500ms for M1)", elapsed);
        crate::boot_mark(start_time, "boot_complete");
        if elapsed > Duration::from_millis(500) {
            tracing::warn!("Cold start exceeded 500ms budget: {:?}", elapsed);
        }

        Ok(Self {
            browser,
            scheduler,
            event_bus,
            _cdp_task: cdp_task,
            start_time,
        })
    }

    pub async fn run(self) -> Result<()> {
        tokio::signal::ctrl_c().await?;
        info!("Ctrl-C received after {:?} uptime, initiating shutdown", self.start_time.elapsed());
        Ok(())
    }
}

/// KYVELIX-W251A: map `--js-backend` onto the selector's `force_backend`.
///
/// `auto` (the default) forces nothing — the per-origin backend map, the
/// workload preset and the WASM/Node/Bun hints decide per URL, and with no
/// rule at all the decision lands on the build default (KYVELIX-W295A:
/// JavaScriptCore on a `backend-jsc` build, QuickJS otherwise). An explicit
/// value maps to its [`BackendKind`]; anything unrecognised forces nothing
/// rather than failing the boot (clap's `value_parser` already rejects
/// typos, this is defense in depth for programmatic callers).
fn force_backend_from(js_backend: &str) -> Option<BackendKind> {
    if js_backend == "auto" {
        None
    } else {
        BackendKind::from_str(js_backend)
    }
}

/// KYVELIX-WKA153: the `--profile-dir` given *without* a durable session
/// storage root — the case that deserves a startup note.
///
/// Returns the directory to warn about, or `None` when there is nothing to say:
/// no `--profile-dir` at all (default boot), or `KYVELIX_STORAGE_DIR` is set,
/// which is exactly what `kyvelix scrape --session-dir` hands its child engine
/// (`scrape::engine::Launch::storage_dir`) so that run *is* durable. The empty
/// value is treated as unset, matching `stor`'s own `env_storage_dir`.
fn profile_dir_without_session<'a>(
    profile_dir: Option<&'a Path>,
    storage_dir_env: Option<&OsStr>,
) -> Option<&'a Path> {
    let dir = profile_dir?;
    match storage_dir_env {
        Some(v) if !v.is_empty() => None,
        _ => Some(dir),
    }
}

/// KYVELIX-W244A: resolve `--profile` to a [`fp::persona::PersonaProfile`].
///
/// The error message lists every valid profile so a typo is self-correcting.
/// clap validates the flag's value first; this stays as the boot-path
/// guarantee for any caller that constructs a [`Cli`] directly.
fn resolve_persona_profile(name: &str) -> Result<fp::persona::PersonaProfile, String> {
    fp::persona::PersonaProfile::from_name(name).ok_or_else(|| {
        let valid = fp::persona::PersonaProfile::all()
            .iter()
            .map(|p| p.name())
            .collect::<Vec<_>>()
            .join(", ");
        format!("Unknown profile '{name}'. Valid profiles: {valid}")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    // KYVELIX-WKA153: `--profile-dir` is not a persistence mechanism, so the
    // startup note must fire exactly when an operator could believe otherwise.
    #[test]
    fn a_profile_dir_alone_gets_the_not_a_session_note() {
        let dir = Path::new("/var/lib/kyvelix/profile");
        assert_eq!(profile_dir_without_session(Some(dir), None), Some(dir));
        // An empty value is "unset" (stor treats it the same way).
        assert_eq!(
            profile_dir_without_session(Some(dir), Some(OsStr::new(""))),
            Some(dir)
        );
    }

    #[test]
    fn the_note_is_suppressed_when_a_session_storage_root_is_present() {
        let dir = Path::new("/var/lib/kyvelix/profile");
        assert_eq!(
            profile_dir_without_session(
                Some(dir),
                Some(OsStr::new("/srv/sessions/example.com/storage"))
            ),
            None
        );
    }

    #[test]
    fn a_default_boot_has_nothing_to_say() {
        assert_eq!(profile_dir_without_session(None, None), None);
        assert_eq!(
            profile_dir_without_session(None, Some(OsStr::new("/srv/sessions/x/storage"))),
            None
        );
    }

    #[test]
    fn auto_forces_no_backend() {
        // W251A: the default keeps per-origin selection (map + hints).
        assert_eq!(force_backend_from("auto"), None);
    }

    #[test]
    fn explicit_backends_map_to_their_kind() {
        assert_eq!(force_backend_from("quickjs"), Some(BackendKind::QuickJS));
        assert_eq!(force_backend_from("v8"), Some(BackendKind::V8));
        assert_eq!(force_backend_from("node"), Some(BackendKind::Node));
        assert_eq!(force_backend_from("bun"), Some(BackendKind::Bun));
        assert_eq!(force_backend_from("aot"), Some(BackendKind::Aot));
    }

    #[test]
    fn an_unrecognised_backend_forces_nothing() {
        assert_eq!(force_backend_from("spidermonkey"), None);
        assert_eq!(force_backend_from(""), None);
    }

    #[test]
    fn every_built_in_profile_resolves() {
        for profile in fp::persona::PersonaProfile::all() {
            assert_eq!(resolve_persona_profile(profile.name()), Ok(*profile));
        }
    }

    #[test]
    fn an_unknown_profile_error_lists_the_valid_ones() {
        let err = resolve_persona_profile("safari17-macos")
            .expect_err("unknown profile must not resolve");
        assert!(err.contains("safari17-macos"), "error names the input: {err}");
        for name in fp::persona::PersonaProfile::all()
            .iter()
            .map(|p| p.name())
        {
            assert!(err.contains(name), "error lists {name}: {err}");
        }
    }
}
