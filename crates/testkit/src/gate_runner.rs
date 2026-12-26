//! kyvelix-gate-runner — runs the 7 final-verification gates and prints
//! PASS/FAIL for each (readme.md §13 M3/M4/M6/M9/M11).
//!
//! Each gate is orchestrated exactly the way its `make <gate>` recipe does it:
//! the engine is spawned on the CDP port the gate script expects, the Node
//! fixture server is started where the gate needs fixture pages, the gate
//! command runs, and PASS/FAIL is decided by its exit code. Every process is
//! killed by its exact PID afterwards (the engine via `exec`, so the spawned
//! child id IS the engine pid; the fixture server is a plain `node` child).
//!
//! Gates:
//!   1. m3-playwright  — tests/m3-playwright-gate.js (Runtime/Console/Page)
//!   2. puppeteer      — tests/puppeteer/puppeteer-gate.js (≥95% subset)
//!   3. selenium       — tests/selenium-gate.js (W3C WebDriver endpoint)
//!   4. har            — tests/har-gate.js (Kyvelix.harStart/harStop e2e)
//!   5. fp-gate        — tests/fingerprint/fp-gate.js (needs fp_lint example)
//!   6. ja4-gate       — cargo test -p net --test ja4_live (+ boringssl if present)
//!   7. bench-gate     — the kyvelix-bench-gate release binary
//!
//! Usage (from the workspace root):
//!   kyvelix-gate-runner [--workspace-root PATH] [--only a,b] [--list]
//!                       [--skip-missing] [--cdp-port 9333] [--fixture-port 9501]
//!                       [--engine-bin PATH] [--timeout-secs N]
//!
//! Exit codes: 0 = every selected gate passed, 1 = at least one FAIL,
//! 2 = setup error (bad args, no workspace root, engine binary missing).

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use testkit::engine_resolve;
use testkit::harness::{spawn_engine, EngineProcess};

/// A gate's identity and how to run it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GateId {
    M3Playwright,
    Puppeteer,
    Selenium,
    Har,
    Fp,
    Ja4,
    Bench,
}

impl GateId {
    pub const ALL: [GateId; 7] = [
        GateId::M3Playwright,
        GateId::Puppeteer,
        GateId::Selenium,
        GateId::Har,
        GateId::Fp,
        GateId::Ja4,
        GateId::Bench,
    ];

    /// Stable CLI/spec name (matches the `make` target where one exists).
    pub fn name(self) -> &'static str {
        match self {
            GateId::M3Playwright => "m3-playwright",
            GateId::Puppeteer => "puppeteer",
            GateId::Selenium => "selenium",
            GateId::Har => "har",
            GateId::Fp => "fp-gate",
            GateId::Ja4 => "ja4-gate",
            GateId::Bench => "bench-gate",
        }
    }

    /// One-line description for `--list`.
    pub fn description(self) -> &'static str {
        match self {
            GateId::M3Playwright => "M3: Playwright CDP gate (Runtime/Console/Page)",
            GateId::Puppeteer => "M9: Puppeteer gate (>=95% on the runnable subset)",
            GateId::Selenium => "M9: Selenium/WebDriver gate (14 checks)",
            GateId::Har => "M9: HAR export end-to-end gate",
            GateId::Fp => "M6: fingerprint consistency gate (49 linter rules)",
            GateId::Ja4 => "M4: JA4 live-path gate (net crate)",
            GateId::Bench => "M11: benchmark gates (cold start / CDP RTT / RSS)",
        }
    }

    /// Parse a `--only` list entry.
    pub fn parse(s: &str) -> Option<GateId> {
        let s = s.trim();
        GateId::ALL.iter().copied().find(|g| g.name() == s)
    }
}

/// What a gate needs from the runner beyond its own command.
#[derive(Debug, Clone, Copy, Default)]
pub struct GateNeeds {
    /// Spawn the engine on the CDP port before running the gate.
    pub engine: bool,
    /// Extra engine args (e.g. `--profile chrome131-win11` for fp-gate).
    pub engine_args: &'static [&'static str],
    /// Start the Node fixture server before running the gate.
    pub fixture_server: bool,
    /// Build the `fp_lint` example first (fp-gate only).
    pub build_fp_lint: bool,
}

impl GateId {
    pub fn needs(self) -> GateNeeds {
        match self {
            GateId::M3Playwright => GateNeeds {
                engine: true,
                ..Default::default()
            },
            GateId::Puppeteer => GateNeeds {
                engine: true,
                ..Default::default()
            },
            GateId::Selenium => GateNeeds {
                engine: true,
                fixture_server: true,
                ..Default::default()
            },
            GateId::Har => GateNeeds {
                engine: true,
                fixture_server: true,
                ..Default::default()
            },
            GateId::Fp => GateNeeds {
                engine: true,
                engine_args: &["--profile", "chrome131-win11"],
                build_fp_lint: true,
                ..Default::default()
            },
            // ja4-gate and bench-gate own their processes (cargo test / the
            // bench binary); neither needs the runner's engine.
            GateId::Ja4 | GateId::Bench => GateNeeds::default(),
        }
    }
}

/// Outcome of one gate.
#[derive(Debug, Clone)]
pub struct GateOutcome {
    pub gate: GateId,
    pub passed: bool,
    /// `true` when the gate was skipped because a prerequisite was missing
    /// (`--skip-missing`); skipped gates do not fail the run.
    pub skipped: bool,
    pub skip_reason: String,
    pub duration: Duration,
    /// Bounded tail of the gate's combined output, printed on FAIL.
    pub output_tail: String,
}

impl GateOutcome {
    pub fn status(&self) -> &'static str {
        if self.skipped {
            "SKIP"
        } else if self.passed {
            "PASS"
        } else {
            "FAIL"
        }
    }
}

#[derive(Debug, Clone)]
pub struct GateRunnerConfig {
    pub workspace_root: PathBuf,
    pub gates: Vec<GateId>,
    pub skip_missing: bool,
    pub cdp_port: u16,
    pub fixture_port: u16,
    pub engine_bin: Option<PathBuf>,
    pub timeout: Duration,
}

impl Default for GateRunnerConfig {
    fn default() -> Self {
        Self {
            workspace_root: PathBuf::from("."),
            gates: GateId::ALL.to_vec(),
            skip_missing: false,
            cdp_port: 9333,
            fixture_port: 9501,
            engine_bin: None,
            timeout: Duration::from_secs(300),
        }
    }
}

const USAGE: &str = "\
kyvelix-gate-runner — run the 7 final-verification gates (readme.md §13)

  --workspace-root PATH  repo root containing crates/ + tests/ (default: auto-detect from cwd)
  --only a,b,c           run only these gates (see --list)
  --list                 list the gates and exit
  --skip-missing         SKIP (not FAIL) gates whose prerequisites are absent
  --cdp-port P           engine CDP port for the node gates (default 9333)
  --fixture-port P       Node fixture server port (default 9501)
  --engine-bin PATH      engine binary (default: WPT_ENGINE_BIN or the newest build)
  --timeout-secs N       per-gate timeout in seconds (default 300)

Subcommands:
  verify [options]       W753A one-command release verification against
                         prebuilt bins (startup, auto engine selection, TTE,
                         retention, 100-tab soak) plus the W763A regression
                         gates: fingerprint (canvas/WebGL/realm/leak contract,
                         engine-only) and frame-realm perf (20-iframe install
                         cost). See `verify --help`.
  probe-gates [options]  W763A regression gates only (fingerprint + frame
                         realms) — the fast CI pre-check. Same options.
  w434 [options]         WKA15 extraction-resource-policy gate (W434/W442A),
                         artifact-runnable: clean / external-resource page ×
                         extraction / extraction+visual-block / render
                         (negative control), per-type table + violations +
                         exit code. Alias: `policy`. See `w434 --help`.
  hydration [options]    WKA18 hydration gate + API-surface gate,
                         artifact-runnable: React-19-shaped and Next-shaped
                         fixtures on both DOM models, asserting page-complete,
                         window.__fixtureResult === 'HYDRATED_OK', extracted
                         text length, root-not-replaced-by-error-boundary and
                         no missing-API page error, plus the curated Chrome-131
                         API surface on the native and prelude models.
                         Alias: `wka18`. See `hydration --help`.
  durability [options]   WKA88 `kyvelix scrape` durability gate,
                         artifact-runnable: eight WKA54 page shapes on an
                         in-process loopback corpus, N URLs at a chosen
                         concurrency, per-check table (exact block/redirect/
                         payload classification, RSS plateau slope, fd/thread
                         slope, orphan children, text-sha stability, wall
                         budget, optional session reset-vs-persist arm).
                         Alias: `wka88`. See `durability --help`.";

fn parse_args() -> Result<GateRunnerConfig> {
    let mut cfg = GateRunnerConfig::default();
    let args: Vec<String> = std::env::args().collect();
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--workspace-root" => {
                i += 1;
                cfg.workspace_root = PathBuf::from(
                    args.get(i).context("--workspace-root needs a path")?.as_str(),
                );
            }
            "--only" => {
                i += 1;
                let list = args.get(i).context("--only needs a gate list")?;
                let mut gates = Vec::new();
                for name in list.split(',') {
                    let name = name.trim();
                    if name.is_empty() {
                        continue;
                    }
                    match GateId::parse(name) {
                        Some(g) => gates.push(g),
                        None => anyhow::bail!("unknown gate '{}' (see --list)", name),
                    }
                }
                if gates.is_empty() {
                    anyhow::bail!("--only needs at least one gate name");
                }
                cfg.gates = gates;
            }
            "--list" => {
                for g in GateId::ALL {
                    println!("{:<12} {}", g.name(), g.description());
                }
                std::process::exit(0);
            }
            "--skip-missing" => cfg.skip_missing = true,
            "--cdp-port" => {
                i += 1;
                cfg.cdp_port = args
                    .get(i)
                    .and_then(|s| s.parse().ok())
                    .context("--cdp-port needs a port number")?;
            }
            "--fixture-port" => {
                i += 1;
                cfg.fixture_port = args
                    .get(i)
                    .and_then(|s| s.parse().ok())
                    .context("--fixture-port needs a port number")?;
            }
            "--engine-bin" => {
                i += 1;
                cfg.engine_bin = Some(PathBuf::from(
                    args.get(i).context("--engine-bin needs a path")?.as_str(),
                ));
            }
            "--timeout-secs" => {
                i += 1;
                let secs: u64 = args
                    .get(i)
                    .and_then(|s| s.parse().ok())
                    .context("--timeout-secs needs seconds")?;
                cfg.timeout = Duration::from_secs(secs);
            }
            "--help" | "-h" => {
                println!("{}", USAGE);
                std::process::exit(0);
            }
            other => anyhow::bail!("unknown argument: {} ({})", other, USAGE),
        }
        i += 1;
    }
    Ok(cfg)
}

/// Walk up from `start` looking for a directory that holds both `crates/` and
/// `tests/` (the workspace root). Pure so the search is unit-testable.
pub fn find_workspace_root(start: &Path) -> Option<PathBuf> {
    let mut dir = Some(start);
    while let Some(d) = dir {
        if d.join("crates").is_dir() && d.join("tests").is_dir() {
            return Some(d.to_path_buf());
        }
        dir = d.parent();
    }
    None
}

/// Resolve the engine binary: explicit `--engine-bin` wins, then the shared
/// `engine_resolve` search (WPT_ENGINE_BIN pin → newest build candidate).
fn resolve_engine(cfg: &GateRunnerConfig) -> Result<PathBuf> {
    if let Some(bin) = &cfg.engine_bin {
        if !bin.exists() {
            anyhow::bail!("--engine-bin {} does not exist", bin.display());
        }
        return Ok(bin.clone());
    }
    let resolution = engine_resolve::resolve_engine_binary(
        engine_resolve::engine_env_pin().as_deref(),
        &engine_resolve::engine_candidate_paths(),
        Some(Path::new(engine_resolve::ENGINE_SOURCE_ROOT)),
        false,
    )?;
    engine_resolve::announce(&resolution, "gate-runner");
    Ok(PathBuf::from(resolution.path))
}

/// The release binary path for a testkit bin (`kyvelix-bench-gate`), honouring
/// CARGO_TARGET_DIR exactly like the Makefile's `TARGET_DIR`.
pub fn release_bin_path(target_dir: &Path, bin: &str) -> PathBuf {
    target_dir
        .join("x86_64-unknown-linux-gnu")
        .join("release")
        .join(bin)
}

/// The cargo target dir the same way the Makefile resolves `TARGET_DIR`.
pub fn cargo_target_dir() -> PathBuf {
    std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("target"))
}

/// Run a command with a timeout, capturing combined output. Returns
/// `(exit_code, output_tail)`. A timeout reports exit code 124 (the shell
/// convention `timeout(1)` uses) so gates fail rather than hang.
pub fn run_command(mut cmd: Command, timeout: Duration) -> Result<(i32, String)> {
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    let mut child = cmd
        .spawn()
        .context("spawning the gate command")?;
    // Drain both pipes on threads so a chatty gate cannot fill the pipe
    // buffer and deadlock against the timeout wait.
    let mut handles = Vec::new();
    if let Some(p) = child.stdout.take() {
        handles.push(std::thread::spawn(move || drain_to_string(p)));
    }
    if let Some(p) = child.stderr.take() {
        handles.push(std::thread::spawn(move || drain_to_string(p)));
    }
    let started = Instant::now();
    let mut timed_out = false;
    let mut status: Option<std::process::ExitStatus> = None;
    loop {
        match child.try_wait() {
            Ok(Some(s)) => {
                status = Some(s);
                break;
            }
            Ok(None) => {
                if started.elapsed() >= timeout {
                    timed_out = true;
                    let _ = child.kill();
                    let _ = child.wait();
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) => return Err(anyhow::Error::new(e).context("waiting on the gate command")),
        }
    }
    let mut output = String::new();
    for h in handles {
        if let Ok(s) = h.join() {
            output.push_str(&s);
        }
    }
    if timed_out {
        output.push_str(&format!(
            "\n[gate-runner] TIMEOUT after {:?}\n",
            timeout
        ));
    }
    let code = if timed_out {
        124
    } else {
        status.and_then(|s| s.code()).unwrap_or(-1)
    };
    Ok((code, tail(&output, 4000)))
}

/// Read a child pipe to EOF on a helper thread (lossy UTF-8).
fn drain_to_string<R: std::io::Read>(mut pipe: R) -> String {
    let mut buf = Vec::new();
    let _ = pipe.read_to_end(&mut buf);
    String::from_utf8_lossy(&buf).into_owned()
}

/// Keep the last `max` bytes of a text blob, cut on a char boundary.
pub fn tail(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_string();
    }
    let start = text.len() - max;
    // Advance to a char boundary so the slice never panics.
    let mut s = start;
    while s < text.len() && !text.is_char_boundary(s) {
        s += 1;
    }
    text[s..].to_string()
}

/// A running fixture server (plain `node` child, killed by exact pid).
struct FixtureServer {
    child: std::process::Child,
    port: u16,
}

impl FixtureServer {
    fn start(root: &Path, port: u16) -> Result<Self> {
        let script = root.join("tests/chrome-reference/fixture-server.js");
        if !script.exists() {
            anyhow::bail!("fixture server script not found: {}", script.display());
        }
        let mut child = Command::new("node")
            .arg(&script)
            .arg("--port")
            .arg(port.to_string())
            .current_dir(root)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .context("starting the Node fixture server")?;
        // Wait for the port to accept connections (the server prints nothing
        // on startup, so poll the socket).
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            match std::net::TcpStream::connect(("127.0.0.1", port)) {
                Ok(_) => break,
                Err(_) => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        anyhow::bail!("fixture server did not open port {} in 15 s", port);
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        }
        Ok(Self { child, port })
    }

    fn kill(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for FixtureServer {
    fn drop(&mut self) {
        self.kill();
    }
}

/// Build the `fp_lint` example the fp gate shells out to.
fn build_fp_lint(root: &Path) -> Result<()> {
    let mut cmd = Command::new("cargo");
    cmd.args(["build", "--release", "-p", "fp", "--examples"]);
    cmd.current_dir(root);
    // Use the same CARGO_TARGET_DIR as the main build.
    if let Ok(target_dir) = std::env::var("CARGO_TARGET_DIR") {
        cmd.env("CARGO_TARGET_DIR", target_dir);
    }
    // Ensure SIMD target features are enabled (required by simd-json).
    // These mirror the [build] rustflags in .cargo/config.toml.
    cmd.env("RUSTFLAGS", "-C link-arg=-fuse-ld=lld -C target-feature=+sse2,+sse3,+ssse3,+sse4.1,+sse4.2,+avx,+avx2");
    let status = cmd
        .status()
        .context("running cargo build for fp_lint")?;
    if !status.success() {
        anyhow::bail!("cargo build --release -p fp --examples failed");
    }
    Ok(())
}

/// The node gate command for a gate id (None for the cargo-native gates).
fn node_gate_command(gate: GateId, root: &Path, cdp_port: u16, fixture_port: u16) -> Option<Command> {
    let mut cmd = Command::new("node");
    match gate {
        GateId::M3Playwright => {
            cmd.arg(root.join("tests/m3-playwright-gate.js"));
            cmd.env("KYVELIX_CDP_PORT", cdp_port.to_string());
        }
        GateId::Puppeteer => {
            cmd.arg(root.join("tests/puppeteer/puppeteer-gate.js"));
            cmd.env("KYVELIX_CDP_PORT", cdp_port.to_string());
        }
        GateId::Selenium => {
            cmd.arg(root.join("tests/selenium-gate.js"));
            cmd.arg("--port");
            cmd.arg(fixture_port.to_string());
            cmd.env("KYVELIX_CDP_PORT", cdp_port.to_string());
        }
        GateId::Har => {
            cmd.arg(root.join("tests/har-gate.js"));
            cmd.arg("--port");
            cmd.arg(fixture_port.to_string());
            cmd.env("KYVELIX_CDP_PORT", cdp_port.to_string());
        }
        GateId::Fp => {
            cmd.arg(root.join("tests/fingerprint/fp-gate.js"));
            cmd.env("KYVELIX_CDP_PORT", cdp_port.to_string());
        }
        GateId::Ja4 | GateId::Bench => return None,
    }
    cmd.current_dir(root);
    Some(cmd)
}

/// Run one gate end-to-end: prerequisites, then the command, then teardown.
/// Never propagates an `Err` for a gate failure — that is a FAIL outcome.
fn run_gate(gate: GateId, cfg: &GateRunnerConfig, engine_bin: &Path) -> GateOutcome {
    let started = Instant::now();
    let needs = gate.needs();
    let root = &cfg.workspace_root;

    // ---- prerequisites ----------------------------------------------------
    if needs.build_fp_lint {
        println!("[{}] building the fp_lint example…", gate.name());
        if let Err(e) = build_fp_lint(root) {
            return GateOutcome {
                gate,
                passed: false,
                skipped: false,
                skip_reason: String::new(),
                duration: started.elapsed(),
                output_tail: format!("{:#}", e),
            };
        }
    }

    // ---- engine + fixture server (killed by exact pid on every path) -------
    let mut engine: Option<EngineProcess> = None;
    if needs.engine {
        match spawn_engine(
            &engine_bin.to_string_lossy(),
            cfg.cdp_port,
            needs.engine_args,
        ) {
            Ok(e) => {
                println!(
                    "[{}] engine pid {} ready on port {}",
                    gate.name(),
                    e.pid,
                    cfg.cdp_port
                );
                engine = Some(e);
            }
            Err(e) => {
                return GateOutcome {
                    gate,
                    passed: false,
                    skipped: false,
                    skip_reason: String::new(),
                    duration: started.elapsed(),
                    output_tail: format!("{:#}", e),
                };
            }
        }
    }
    let mut fixture: Option<FixtureServer> = None;
    if needs.fixture_server {
        match FixtureServer::start(root, cfg.fixture_port) {
            Ok(f) => {
                println!("[{}] fixture server on port {}", gate.name(), f.port);
                fixture = Some(f);
            }
            Err(e) => {
                let msg = format!("{:#}", e);
                if cfg.skip_missing {
                    if let Some(mut e) = engine {
                        e.kill();
                    }
                    return GateOutcome {
                        gate,
                        passed: false,
                        skipped: true,
                        skip_reason: msg,
                        duration: started.elapsed(),
                        output_tail: String::new(),
                    };
                }
                return GateOutcome {
                    gate,
                    passed: false,
                    skipped: false,
                    skip_reason: String::new(),
                    duration: started.elapsed(),
                    output_tail: msg,
                };
            }
        }
    }

    // ---- the gate command ---------------------------------------------------
    let (code, output_tail) = match gate {
        GateId::Ja4 => {
            // The Makefile also runs `cargo test -p boringssl`, but boringssl
            // is vendored (third_party/boringssl), not a workspace member —
            // that half is reported, not silently dropped.
            let mut out = String::new();
            let boringssl_member = root.join("crates/boringssl").is_dir();
            if !boringssl_member {
                out.push_str(
                    "[gate-runner] note: no crates/boringssl workspace member — \
                     running the net crate ja4_live test only\n",
                );
            }
            let cmd = {
                let mut c = Command::new("cargo");
                c.args(["test", "-p", "net", "--test", "ja4_live", "--", "--test-threads=1"]);
                c.current_dir(root);
                // Use the same CARGO_TARGET_DIR as the main build (honours env var
                // like the Makefile's TARGET_DIR) so we reuse built artifacts and
                // avoid simd-json CPU feature mismatches in clean builds.
                if let Ok(target_dir) = std::env::var("CARGO_TARGET_DIR") {
                    c.env("CARGO_TARGET_DIR", target_dir);
                }
                // Ensure SIMD target features are enabled (required by simd-json).
                // These mirror the [build] rustflags in .cargo/config.toml.
                c.env("RUSTFLAGS", "-C link-arg=-fuse-ld=lld -C target-feature=+sse2,+sse3,+ssse3,+sse4.1,+sse4.2,+avx,+avx2");
                c
            };
            match run_command(cmd, cfg.timeout) {
                Ok((c, o)) => {
                    out.push_str(&o);
                    (c, out)
                }
                Err(e) => (-1, format!("{:#}", e)),
            }
        }
        GateId::Bench => {
            let bin = release_bin_path(&cargo_target_dir(), "kyvelix-bench-gate");
            if !bin.exists() {
                let msg = format!(
                    "bench-gate binary not found: {} (run `cargo build --release -p testkit --bins`)",
                    bin.display()
                );
                if cfg.skip_missing {
                    if let Some(mut e) = engine {
                        e.kill();
                    }
                    return GateOutcome {
                        gate,
                        passed: false,
                        skipped: true,
                        skip_reason: msg,
                        duration: started.elapsed(),
                        output_tail: String::new(),
                    };
                }
                (-1, msg)
            } else {
                let mut c = Command::new(&bin);
                c.current_dir(root);
                match run_command(c, cfg.timeout) {
                    Ok((code, o)) => (code, o),
                    Err(e) => (-1, format!("{:#}", e)),
                }
            }
        }
        _ => match node_gate_command(gate, root, cfg.cdp_port, cfg.fixture_port) {
            Some(cmd) => match run_command(cmd, cfg.timeout) {
                Ok((code, o)) => (code, o),
                Err(e) => (-1, format!("{:#}", e)),
            },
            None => (-1, "no command for gate".to_string()),
        },
    };

    // ---- teardown (exact pids) ----------------------------------------------
    // Kill through `as_mut()` so the handles stay owned and their `Drop`
    // impls remain the idempotent second line of defence.
    if let Some(f) = fixture.as_mut() {
        f.kill();
    }
    if let Some(e) = engine.as_mut() {
        e.kill();
    }

    let passed = code == 0;
    GateOutcome {
        gate,
        passed,
        skipped: false,
        skip_reason: String::new(),
        duration: started.elapsed(),
        output_tail,
    }
}

fn main() {
    // KYVELIX-W753A: `kyvelix-gate-runner verify …` is the one-command release
    // verification harness (testkit::verify). It needs no workspace source and
    // runs against prebuilt artifact bins, so dispatch it before any of the
    // gate-runner's workspace-root / engine resolution.
    let argv: Vec<String> = std::env::args().collect();
    if argv.get(1).map(|s| s.as_str()) == Some("verify") {
        std::process::exit(testkit::verify::verify_main(&argv[2..]));
    }
    // KYVELIX-W763A: `probe-gates` runs only the two regression gates
    // (fingerprint + frame realms) against the same prebuilt bins.
    if argv.get(1).map(|s| s.as_str()) == Some("probe-gates") {
        std::process::exit(testkit::verify::gates_main(&argv[2..]));
    }
    // KYVELIX-WKA15: `w434` / `policy` is the W434 extraction-resource-policy
    // gate. It embeds its own fixture corpus and drives the shipped engine, so
    // the "0 violations" claim is verifiable from a release artifact instead
    // of only from the unshipped `kyvelix-w434` testkit binary.
    if let Some(sub) = argv.get(1).map(|s| s.as_str()) {
        if sub == "w434" || sub == "policy" {
            std::process::exit(testkit::policy_gate::policy_main(&argv[2..]));
        }
        // KYVELIX-WKA18: `hydration` (alias `wka18`) is the hydration +
        // API-surface gate. It embeds its corpus and drives the shipped engine,
        // so a reviewer can re-derive the verdict from a release artifact.
        if sub == "hydration" || sub == "wka18" {
            std::process::exit(testkit::hydration_gate::hydration_main(&argv[2..]));
        }
        // KYVELIX-WKA88: `durability` (alias `wka88`) is the `kyvelix scrape`
        // durability gate. It embeds the eight WKA54 page shapes, drives the
        // shipped engine's own `scrape` subcommand and prints a per-check
        // table, so the WKA54 durability claim can be re-derived from a
        // release artifact instead of a hand-rolled measurement.
        if sub == "durability" || sub == "wka88" {
            std::process::exit(testkit::durability_gate::durability_main(&argv[2..]));
        }
    }
    let cfg = match parse_args() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("[gate-runner] argument error: {}\n{}", e, USAGE);
            std::process::exit(2);
        }
    };
    // Resolve the workspace root when the caller left the default.
    let mut cfg = cfg;
    if cfg.workspace_root == PathBuf::from(".") {
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        match find_workspace_root(&cwd) {
            Some(root) => cfg.workspace_root = root,
            None => {
                eprintln!(
                    "[gate-runner] ERROR: could not find the workspace root from {} \
                     (expected a directory containing crates/ and tests/) — pass --workspace-root",
                    cwd.display()
                );
                std::process::exit(2);
            }
        }
    }
    if !cfg.workspace_root.join("crates").is_dir() {
        eprintln!(
            "[gate-runner] ERROR: {} is not the workspace root (no crates/)",
            cfg.workspace_root.display()
        );
        std::process::exit(2);
    }
    let engine_bin = match resolve_engine(&cfg) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("[gate-runner] ERROR resolving the engine binary: {:#}", e);
            std::process::exit(2);
        }
    };
    println!(
        "[gate-runner] workspace: {}",
        cfg.workspace_root.display()
    );
    println!("[gate-runner] engine:    {}", engine_bin.display());
    println!(
        "[gate-runner] gates:     {}",
        cfg.gates
            .iter()
            .map(|g| g.name())
            .collect::<Vec<_>>()
            .join(", ")
    );
    println!();

    let mut outcomes = Vec::new();
    for gate in &cfg.gates {
        println!("===== {} =====", gate.name());
        let outcome = run_gate(*gate, &cfg, &engine_bin);
        println!(
            "----- {}: {} ({:.1} s) -----",
            gate.name(),
            outcome.status(),
            outcome.duration.as_secs_f64()
        );
        if outcome.skipped {
            println!("  skipped: {}", outcome.skip_reason);
        } else if !outcome.passed {
            // The bounded tail carries the failing assertion for the report.
            let lines: Vec<&str> = outcome.output_tail.lines().collect();
            let start = lines.len().saturating_sub(25);
            for line in &lines[start..] {
                println!("  | {}", line);
            }
        }
        println!();
        outcomes.push(outcome);
    }

    // ---- summary -------------------------------------------------------------
    println!("===== GATE SUMMARY =====");
    let mut failed = 0usize;
    let mut skipped = 0usize;
    for o in &outcomes {
        println!(
            "{:<12} {:<4} {:>6.1} s{}",
            o.gate.name(),
            o.status(),
            o.duration.as_secs_f64(),
            if o.skipped {
                format!("  ({})", o.skip_reason)
            } else {
                String::new()
            }
        );
        if o.skipped {
            skipped += 1;
        } else if !o.passed {
            failed += 1;
        }
    }
    let passed = outcomes.len() - failed - skipped;
    println!(
        "\n{} passed, {} failed, {} skipped (of {} gates)",
        passed,
        failed,
        skipped,
        outcomes.len()
    );
    if failed > 0 {
        println!("GATES: FAIL");
        std::process::exit(1);
    }
    println!("GATES: PASS");
}

// ===========================================================================
// Tests
// ===========================================================================

#[cfg(test)]
mod tests {
    use super::*;

    /// Every gate name parses back to its gate — the `--only` list and the
    /// summary table cannot drift apart.
    #[test]
    fn gate_names_round_trip() {
        for g in GateId::ALL {
            assert_eq!(GateId::parse(g.name()), Some(g), "name: {}", g.name());
        }
        assert_eq!(GateId::ALL.len(), 7);
        assert!(GateId::parse("nope").is_none());
        assert!(GateId::parse("").is_none());
        // Whitespace around a list entry is tolerated.
        assert_eq!(GateId::parse("  har  "), Some(GateId::Har));
    }

    /// Prerequisites per gate: the node gates need the engine, the cargo-native
    /// gates do not, and only fp-gate needs the persona flag + fp_lint build.
    #[test]
    fn gate_needs_match_the_make_recipes() {
        let m3 = GateId::M3Playwright.needs();
        assert!(m3.engine && !m3.fixture_server && !m3.build_fp_lint);
        assert!(GateId::Selenium.needs().fixture_server);
        assert!(GateId::Har.needs().fixture_server);
        let fp = GateId::Fp.needs();
        assert!(fp.engine && fp.build_fp_lint);
        assert_eq!(fp.engine_args, &["--profile", "chrome131-win11"]);
        // ja4-gate and bench-gate own their processes.
        assert!(!GateId::Ja4.needs().engine);
        assert!(!GateId::Bench.needs().engine);
    }

    /// Outcome status strings are exactly PASS/FAIL/SKIP.
    #[test]
    fn outcome_status_strings() {
        let mk = |passed: bool, skipped: bool| GateOutcome {
            gate: GateId::Har,
            passed,
            skipped,
            skip_reason: String::new(),
            duration: Duration::ZERO,
            output_tail: String::new(),
        };
        assert_eq!(mk(true, false).status(), "PASS");
        assert_eq!(mk(false, false).status(), "FAIL");
        // A skipped gate reports SKIP even when `passed` is false.
        assert_eq!(mk(false, true).status(), "SKIP");
    }

    /// `tail` keeps the last N bytes and never panics on a multi-byte cut.
    #[test]
    fn tail_keeps_the_end_and_is_char_safe() {
        assert_eq!(tail("short", 100), "short");
        assert_eq!(tail("abcdef", 3), "def");
        // The cut lands mid-character; the slice must advance to a boundary.
        let uni = "日".repeat(50);
        let t = tail(&uni, 10);
        assert!(t.chars().count() <= 4, "tail: {:?}", t);
        assert!(uni.ends_with(&t), "tail must be a suffix");
    }

    /// The workspace-root search walks up until it finds crates/ + tests/.
    #[test]
    fn find_workspace_root_walks_up() {
        let base = std::env::temp_dir().join(format!(
            "kyvelix-gate-runner-root-{}",
            std::process::id()
        ));
        let nested = base.join("crates/testkit/src");
        std::fs::create_dir_all(&nested).expect("create nested dirs");
        std::fs::create_dir_all(base.join("tests")).expect("create tests dir");
        let found = find_workspace_root(&nested).expect("root found");
        assert_eq!(found, base);
        // A tree without tests/ is not a workspace root.
        let bare = std::env::temp_dir().join(format!("kyvelix-gate-runner-bare-{}", std::process::id()));
        let deep = bare.join("a/b/c");
        std::fs::create_dir_all(&deep).expect("create bare dirs");
        std::fs::create_dir_all(bare.join("crates")).expect("create crates dir");
        assert!(find_workspace_root(&deep).is_none());
        let _ = std::fs::remove_dir_all(&base);
        let _ = std::fs::remove_dir_all(&bare);
    }

    /// The bench-gate binary path mirrors the Makefile's TARGET_DIR layout.
    #[test]
    fn release_bin_path_matches_the_makefile_layout() {
        let p = release_bin_path(Path::new("/tmp/target"), "kyvelix-bench-gate");
        assert_eq!(
            p,
            Path::new("/tmp/target/x86_64-unknown-linux-gnu/release/kyvelix-bench-gate")
        );
    }

    /// `run_command` reports real exit codes and captures output.
    #[test]
    fn run_command_reports_exit_codes_and_output() {
        let ok = run_command({
            let mut c = Command::new("sh");
            c.args(["-c", "printf gate-output-ok"]);
            c
        }, Duration::from_secs(30));
        let (code, out) = ok.expect("run ok");
        assert_eq!(code, 0);
        assert!(out.contains("gate-output-ok"), "out: {}", out);

        let fail = run_command({
            let mut c = Command::new("sh");
            c.args(["-c", "echo boom >&2; exit 3"]);
            c
        }, Duration::from_secs(30));
        let (code, out) = fail.expect("run fail");
        assert_eq!(code, 3);
        assert!(out.contains("boom"), "out: {}", out);

        // A command that does not exist is an Err, not a panic.
        let missing = run_command(Command::new("kyvelix-no-such-binary-xyz"), Duration::from_secs(5));
        assert!(missing.is_err());
    }
}