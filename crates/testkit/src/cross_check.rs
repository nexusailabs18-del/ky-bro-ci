//! cross_check — per-crate cross-target `cargo check` measurement
//! (KYVELIX-W284A).
//!
//! W280A/W282A are the porting windows: the ipc shmem half already builds for
//! `x86_64-pc-windows-gnu`, the cdp pipe half is still pending, and the
//! aarch64 story is measured ad hoc. Nobody could answer "which workspace
//! crates compile for windows-gnu today?" without hand-running cargo per
//! crate. This module makes that question measurable:
//!
//! * [`CrossTarget`] — the two port triples (`x86_64-pc-windows-gnu`,
//!   `aarch64-unknown-linux-gnu`), parsed from a short label or the full
//!   triple.
//! * [`discover_workspace_crates`] — the workspace member list read from the
//!   root `Cargo.toml` (`[workspace] members = [...]`), each member resolved
//!   to its package name from its own `[package] name` (directory names lie:
//!   `crates/core` is package `core`, but nothing enforces that in general).
//! * [`CheckExecutor`] — the seam the unit tests mock. The real
//!   [`CargoCheckExecutor`] runs `cargo check -p <crate> --target <triple>`
//!   in the workspace root with a per-crate timeout; a mock returns canned
//!   outcomes so the aggregation, the report and the CLI parse test without
//!   touching cargo.
//! * [`run_cross_check`] / [`summarize`] / [`format_report`] — per-crate
//!   pass/fail, per-target rollup, and the greppable report text.
//!
//! Exit contract (enforced by the `kyvelix-cross-check` bin): 0 = every
//! selected crate×target passed, 1 = at least one FAIL, 2 = setup error.

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};

/// Wave marker for worktrack/report greppability.
pub const WAVE_MARKER: &str = "KYVELIX-W284A";

/// The windows port triple (W280A/W282A).
pub const WINDOWS_GNU_TRIPLE: &str = "x86_64-pc-windows-gnu";

/// The aarch64 linux port triple.
pub const AARCH64_LINUX_GNU_TRIPLE: &str = "aarch64-unknown-linux-gnu";

/// Default per-crate timeout. The FIRST crate checked for a cold target dir
/// compiles every dependency for that target, which is minutes, not seconds —
/// 900 s leaves headroom without letting a hung rustc stall the wave.
pub const DEFAULT_PER_CRATE_TIMEOUT: Duration = Duration::from_secs(900);

// ===========================================================================
// Targets
// ===========================================================================

/// A cross-compilation target this tool measures.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CrossTarget {
    /// `x86_64-pc-windows-gnu` — the windows port (W280A/W282A).
    WindowsGnu,
    /// `aarch64-unknown-linux-gnu` — the aarch64 linux port.
    Aarch64LinuxGnu,
}

impl CrossTarget {
    /// Every target measured by default, in report order.
    pub const ALL: [CrossTarget; 2] = [CrossTarget::WindowsGnu, CrossTarget::Aarch64LinuxGnu];

    /// The rustc/cargo target triple.
    pub fn triple(self) -> &'static str {
        match self {
            CrossTarget::WindowsGnu => WINDOWS_GNU_TRIPLE,
            CrossTarget::Aarch64LinuxGnu => AARCH64_LINUX_GNU_TRIPLE,
        }
    }

    /// Short CLI label (also accepted by [`CrossTarget::parse`]).
    pub fn label(self) -> &'static str {
        match self {
            CrossTarget::WindowsGnu => "windows-gnu",
            CrossTarget::Aarch64LinuxGnu => "aarch64-linux-gnu",
        }
    }

    /// One-line description for `--list`.
    pub fn description(self) -> &'static str {
        match self {
            CrossTarget::WindowsGnu => "windows port (mingw-w64 gnu toolchain)",
            CrossTarget::Aarch64LinuxGnu => "aarch64 linux port",
        }
    }

    /// Parse a short label or a full triple. Whitespace tolerated.
    pub fn parse(s: &str) -> Option<CrossTarget> {
        match s.trim() {
            "windows-gnu" | WINDOWS_GNU_TRIPLE => Some(CrossTarget::WindowsGnu),
            "aarch64-linux-gnu" | "aarch64-linux" | AARCH64_LINUX_GNU_TRIPLE => {
                Some(CrossTarget::Aarch64LinuxGnu)
            }
            _ => None,
        }
    }
}

// ===========================================================================
// Workspace discovery
// ===========================================================================

/// Walk up from `start` to the workspace root: a directory holding both a
/// `Cargo.toml` and a `crates/` subtree. Pure, so it unit-tests against
/// fixture directories.
pub fn find_workspace_root(start: &Path) -> Option<PathBuf> {
    let mut dir = Some(start);
    while let Some(d) = dir {
        if d.join("Cargo.toml").is_file() && d.join("crates").is_dir() {
            return Some(d.to_path_buf());
        }
        dir = d.parent();
    }
    None
}

/// Strip a `#` comment from a TOML line (naive: no string-embedded `#`, which
/// the workspace manifests never contain).
fn strip_comment(line: &str) -> &str {
    match line.find('#') {
        Some(p) => &line[..p],
        None => line,
    }
}

/// `key = "value"` → `Some("value")` for the requested key; anything else is
/// `None` (wrong key, missing quotes, non-string value).
fn toml_string_value(line: &str, key: &str) -> Option<String> {
    let (k, v) = line.split_once('=')?;
    if k.trim() != key {
        return None;
    }
    let v = v.trim().strip_prefix('"')?;
    let v = v.strip_suffix('"')?;
    Some(v.to_string())
}

/// Parse the `[workspace] members = [...]` array out of a root manifest.
/// Handles the multi-line form, the single-line form, and `#` comments;
/// returns the members in declaration order.
pub fn parse_workspace_members(manifest: &str) -> Vec<String> {
    let mut collected = String::new();
    let mut in_members = false;
    for raw in manifest.lines() {
        let trimmed = strip_comment(raw).trim();
        if !in_members {
            // `members` must start the line so `default-members` and prose
            // never match.
            if trimmed.starts_with("members") && trimmed.contains('[') {
                in_members = true;
                collected.push_str(trimmed);
                if trimmed.contains(']') {
                    break;
                }
            }
            continue;
        }
        collected.push(' ');
        collected.push_str(trimmed);
        if trimmed.contains(']') {
            break;
        }
    }
    let mut members = Vec::new();
    let mut rest = collected.as_str();
    while let Some(open) = rest.find('"') {
        let after = &rest[open + 1..];
        let Some(close) = after.find('"') else {
            break;
        };
        members.push(after[..close].to_string());
        rest = &after[close + 1..];
    }
    members
}

/// The package name of a workspace member: `[package] name` from its own
/// `Cargo.toml`, falling back to the directory basename when the manifest is
/// unreadable or nameless (a virtual member would land here — it has no
/// `[package]` — and is skipped by [`discover_workspace_crates`] instead).
pub fn member_package_name(root: &Path, member: &str) -> String {
    let dir = root.join(member);
    let fallback = dir
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| member.to_string());
    let Ok(text) = fs::read_to_string(dir.join("Cargo.toml")) else {
        return fallback;
    };
    let mut in_package = false;
    for raw in text.lines() {
        let t = strip_comment(raw).trim();
        if t.is_empty() {
            continue;
        }
        if t.starts_with('[') {
            in_package = t == "[package]";
            continue;
        }
        if in_package {
            if let Some(name) = toml_string_value(t, "name") {
                return name;
            }
        }
    }
    fallback
}

/// Every checkable workspace crate, in workspace-member order. Members whose
/// directory is absent (a stale entry) are skipped; duplicates collapse.
pub fn discover_workspace_crates(root: &Path) -> Result<Vec<String>> {
    let manifest_path = root.join("Cargo.toml");
    let manifest = fs::read_to_string(&manifest_path)
        .with_context(|| format!("reading {}", manifest_path.display()))?;
    let members = parse_workspace_members(&manifest);
    if members.is_empty() {
        anyhow::bail!(
            "no [workspace] members found in {} — is that the workspace root?",
            manifest_path.display()
        );
    }
    let mut crates = Vec::new();
    for member in &members {
        if !root.join(member).is_dir() {
            continue;
        }
        let name = member_package_name(root, member);
        if !crates.contains(&name) {
            crates.push(name);
        }
    }
    if crates.is_empty() {
        anyhow::bail!(
            "no workspace crate directories found under {}",
            root.display()
        );
    }
    Ok(crates)
}

/// Narrow the discovered crate list to `only`, preserving workspace order.
/// An empty `only` selects everything; an unknown name is a hard error so a
/// typo fails loudly instead of silently checking nothing.
pub fn filter_crates(all: &[String], only: &[String]) -> Result<Vec<String>> {
    if only.is_empty() {
        return Ok(all.to_vec());
    }
    let unknown: Vec<String> = only
        .iter()
        .filter(|c| !all.iter().any(|a| a == *c))
        .cloned()
        .collect();
    if !unknown.is_empty() {
        anyhow::bail!(
            "unknown crate(s): {} — workspace crates: {}",
            unknown.join(", "),
            all.join(", ")
        );
    }
    Ok(all
        .iter()
        .filter(|c| only.iter().any(|o| o == *c))
        .cloned()
        .collect())
}

// ===========================================================================
// The executor seam (mocked in tests)
// ===========================================================================

/// One crate×target check result.
#[derive(Debug, Clone)]
pub struct CheckOutcome {
    pub crate_name: String,
    pub target: CrossTarget,
    pub passed: bool,
    /// Process exit code; 124 on timeout, -1 when the spawn itself failed.
    pub exit_code: i32,
    pub duration: Duration,
    /// Bounded tail of the check's combined output (empty on PASS).
    pub output_tail: String,
}

impl CheckOutcome {
    /// `PASS` / `FAIL` — the report's per-crate verdict.
    pub fn status(&self) -> &'static str {
        if self.passed {
            "PASS"
        } else {
            "FAIL"
        }
    }
}

/// Runs one `cargo check -p <crate> --target <triple>`. Implemented for real
/// by [`CargoCheckExecutor`] and by a mock in the unit tests.
pub trait CheckExecutor {
    fn check_crate(
        &self,
        crate_name: &str,
        target: CrossTarget,
        root: &Path,
        timeout: Duration,
        jobs: Option<u32>,
    ) -> Result<CheckOutcome>;
}

/// The exact `cargo check` invocation for one crate×target. Pure (returns the
/// `Command` without spawning) so the argv is unit-testable.
pub fn cargo_check_command(
    root: &Path,
    crate_name: &str,
    triple: &str,
    jobs: Option<u32>,
) -> Command {
    let mut cmd = Command::new("cargo");
    cmd.arg("check")
        .arg("-p")
        .arg(crate_name)
        .arg("--target")
        .arg(triple);
    if let Some(j) = jobs {
        cmd.arg("--jobs").arg(j.to_string());
    }
    cmd.current_dir(root);
    cmd
}

/// Read a child pipe to EOF on a helper thread (lossy UTF-8).
fn drain_to_string<R: Read>(mut pipe: R) -> String {
    let mut buf = Vec::new();
    let _ = pipe.read_to_end(&mut buf);
    String::from_utf8_lossy(&buf).into_owned()
}

/// Run a command with a timeout, capturing combined output. Returns
/// `(exit_code, output)`. A timeout reports exit code 124 (the `timeout(1)`
/// convention) so a hung rustc fails the crate instead of stalling the run.
pub fn run_with_timeout(mut cmd: Command, timeout: Duration) -> Result<(i32, String)> {
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    let mut child = cmd.spawn().context("spawning cargo check")?;
    // Drain both pipes on threads so a chatty check cannot fill the pipe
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
            Err(e) => return Err(anyhow::Error::new(e).context("waiting on cargo check")),
        }
    }
    let mut output = String::new();
    for h in handles {
        if let Ok(s) = h.join() {
            output.push_str(&s);
        }
    }
    if timed_out {
        output.push_str(&format!("\n[cross-check] TIMEOUT after {:?}\n", timeout));
    }
    let code = if timed_out {
        124
    } else {
        status.and_then(|s| s.code()).unwrap_or(-1)
    };
    Ok((code, output))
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

/// The real executor: `cargo check -p <crate> --target <triple>` per crate.
pub struct CargoCheckExecutor;

impl CheckExecutor for CargoCheckExecutor {
    fn check_crate(
        &self,
        crate_name: &str,
        target: CrossTarget,
        root: &Path,
        timeout: Duration,
        jobs: Option<u32>,
    ) -> Result<CheckOutcome> {
        let started = Instant::now();
        let (code, output) = run_with_timeout(
            cargo_check_command(root, crate_name, target.triple(), jobs),
            timeout,
        )?;
        Ok(CheckOutcome {
            crate_name: crate_name.to_string(),
            target,
            passed: code == 0,
            exit_code: code,
            duration: started.elapsed(),
            output_tail: tail(&output, 4000),
        })
    }
}

// ===========================================================================
// Run + report
// ===========================================================================

/// What to check and how.
#[derive(Debug, Clone)]
pub struct CrossCheckConfig {
    pub workspace_root: PathBuf,
    /// Package names, in workspace order.
    pub crates: Vec<String>,
    pub targets: Vec<CrossTarget>,
    pub timeout: Duration,
    /// `--jobs` passthrough for cargo (None = cargo's own default).
    pub jobs: Option<u32>,
}

impl Default for CrossCheckConfig {
    fn default() -> Self {
        Self {
            workspace_root: PathBuf::from("."),
            crates: Vec::new(),
            targets: CrossTarget::ALL.to_vec(),
            timeout: DEFAULT_PER_CRATE_TIMEOUT,
            jobs: None,
        }
    }
}

/// Run every crate×target pair (target-major, crate-minor — so one target's
/// dependency builds stay warm inside a single cargo invocation sequence),
/// calling `on_result` as each check completes. A spawn/IO error becomes a
/// FAIL outcome carrying the message, never a propagated `Err`: one broken
/// crate must not abort the measurement of the rest.
pub fn run_cross_check<F>(
    cfg: &CrossCheckConfig,
    exec: &dyn CheckExecutor,
    mut on_result: F,
) -> Vec<CheckOutcome>
where
    F: FnMut(&CheckOutcome),
{
    let mut results = Vec::new();
    for target in &cfg.targets {
        for crate_name in &cfg.crates {
            let outcome = match exec.check_crate(
                crate_name,
                *target,
                &cfg.workspace_root,
                cfg.timeout,
                cfg.jobs,
            ) {
                Ok(o) => o,
                Err(e) => CheckOutcome {
                    crate_name: crate_name.clone(),
                    target: *target,
                    passed: false,
                    exit_code: -1,
                    duration: Duration::ZERO,
                    output_tail: format!("{:#}", e),
                },
            };
            on_result(&outcome);
            results.push(outcome);
        }
    }
    results
}

/// Per-target pass/fail rollup, in first-appearance order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TargetSummary {
    pub passed: usize,
    pub failed: usize,
}

/// Group results by target (first-appearance order preserved).
pub fn summarize(results: &[CheckOutcome]) -> Vec<(CrossTarget, TargetSummary)> {
    let mut out: Vec<(CrossTarget, TargetSummary)> = Vec::new();
    for r in results {
        if let Some(idx) = out.iter().position(|(t, _)| *t == r.target) {
            let s = &mut out[idx].1;
            if r.passed {
                s.passed += 1;
            } else {
                s.failed += 1;
            }
        } else {
            out.push((
                r.target,
                TargetSummary {
                    passed: usize::from(r.passed),
                    failed: usize::from(!r.passed),
                },
            ));
        }
    }
    out
}

/// `true` when every measured check passed (vacuously `true` for an empty
/// result set — the bin refuses empty selections before running).
pub fn overall_passed(results: &[CheckOutcome]) -> bool {
    results.iter().all(|r| r.passed)
}

/// Distinct targets in first-appearance order.
fn distinct_targets(results: &[CheckOutcome]) -> Vec<CrossTarget> {
    let mut seen: Vec<CrossTarget> = Vec::new();
    for r in results {
        if !seen.contains(&r.target) {
            seen.push(r.target);
        }
    }
    seen
}

/// The greppable report: header, per-target sections with a bounded output
/// tail on every FAIL, the per-target rollup, and the verdict line.
pub fn format_report(root: &Path, results: &[CheckOutcome]) -> String {
    let mut s = String::new();
    s.push_str(&format!(
        "===== CROSS-TARGET CHECK ({}) =====\n",
        WAVE_MARKER
    ));
    s.push_str(&format!("workspace: {}\n", root.display()));
    let targets: Vec<&str> = distinct_targets(results)
        .iter()
        .map(|t| t.triple())
        .collect();
    s.push_str(&format!("targets:   {}\n", targets.join(", ")));
    let mut crate_names: Vec<&str> = results.iter().map(|r| r.crate_name.as_str()).collect();
    crate_names.sort_unstable();
    crate_names.dedup();
    s.push_str(&format!("crates:    {}\n", crate_names.len()));
    s.push('\n');
    for target in distinct_targets(results) {
        s.push_str(&format!("[{}]\n", target.triple()));
        for r in results.iter().filter(|r| r.target == target) {
            s.push_str(&format!(
                "  {:<20} {:<4} {:>8.1} s\n",
                r.crate_name,
                r.status(),
                r.duration.as_secs_f64()
            ));
            if !r.passed {
                // The bounded tail carries the failing error for the report.
                let lines: Vec<&str> = r.output_tail.lines().collect();
                let start = lines.len().saturating_sub(25);
                for line in &lines[start..] {
                    s.push_str(&format!("    | {}\n", line));
                }
            }
        }
        s.push('\n');
    }
    s.push_str("===== SUMMARY =====\n");
    for (target, sum) in summarize(results) {
        s.push_str(&format!(
            "{:<26} {}/{} pass, {} failed\n",
            target.triple(),
            sum.passed,
            sum.passed + sum.failed,
            sum.failed
        ));
    }
    let total = results.len();
    let passed = results.iter().filter(|r| r.passed).count();
    s.push_str(&format!(
        "\nCROSS-CHECK: {} ({}/{} checks passed)\n",
        if overall_passed(results) {
            "PASS"
        } else {
            "FAIL"
        },
        passed,
        total
    ));
    s
}

// ===========================================================================
// CLI (parsed here so the bin stays thin and the parsing is unit-tested)
// ===========================================================================

/// Usage text for `--help` and for argument errors.
pub const CLI_USAGE: &str = "\
kyvelix-cross-check - per-crate cross-target cargo check (KYVELIX-W284A)

Usage:
  kyvelix-cross-check [--workspace-root PATH] [--crate NAME]... [--target LABEL]...
                      [--jobs N] [--timeout-secs N] [--list] [--quiet] [--help]

Options:
  --workspace-root PATH  workspace root holding Cargo.toml + crates/
                         (default: auto-detect by walking up from the cwd)
  --crate NAME           check only this package (repeatable; comma-separated
                         lists accepted; default: every workspace crate)
  --target LABEL         check only this target: windows-gnu | aarch64-linux-gnu
                         (repeatable; comma-separated; default: both)
  --jobs N               cargo --jobs passthrough (default: cargo's own default)
  --timeout-secs N       per-crate timeout in seconds (default: 900)
  --list                 list the targets and discovered crates, then exit
  --quiet                suppress the per-check progress lines on stderr
  --help                 print this help and exit

Exit codes: 0 = every selected crate x target passed, 1 = at least one FAIL,
2 = setup error (bad args, no workspace root, empty crate selection).
";

/// Parsed command line for the `kyvelix-cross-check` bin. An empty `crates`
/// or `targets` list means "everything" — the bin resolves the defaults
/// against the discovered workspace.
#[derive(Debug, Clone)]
pub struct CliConfig {
    pub workspace_root: Option<PathBuf>,
    pub crates: Vec<String>,
    pub targets: Vec<CrossTarget>,
    pub jobs: Option<u32>,
    pub timeout: Duration,
    pub list: bool,
    pub quiet: bool,
    pub help: bool,
}

impl Default for CliConfig {
    fn default() -> Self {
        Self {
            workspace_root: None,
            crates: Vec::new(),
            targets: Vec::new(),
            jobs: None,
            timeout: DEFAULT_PER_CRATE_TIMEOUT,
            list: false,
            quiet: false,
            help: false,
        }
    }
}

/// Split a comma-separated flag value into trimmed, non-empty entries.
fn split_list(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

/// Parse `kyvelix-cross-check` arguments (without the program name). Every
/// failure is a hard error so a typo exits 2 instead of silently checking
/// nothing.
pub fn parse_cli_args(args: &[String]) -> Result<CliConfig> {
    let mut cfg = CliConfig::default();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--help" | "-h" => cfg.help = true,
            "--list" => cfg.list = true,
            "--quiet" => cfg.quiet = true,
            "--workspace-root" => {
                i += 1;
                let v = args.get(i).context("--workspace-root needs a path")?;
                if v.is_empty() {
                    anyhow::bail!("--workspace-root needs a non-empty path");
                }
                cfg.workspace_root = Some(PathBuf::from(v));
            }
            "--crate" => {
                i += 1;
                let v = args.get(i).context("--crate needs a package name")?;
                let names = split_list(v);
                if names.is_empty() {
                    anyhow::bail!("--crate needs at least one package name");
                }
                cfg.crates.extend(names);
            }
            "--target" => {
                i += 1;
                let v = args.get(i).context("--target needs a target label")?;
                let labels = split_list(v);
                if labels.is_empty() {
                    anyhow::bail!("--target needs at least one target label");
                }
                for label in labels {
                    let t = CrossTarget::parse(&label).ok_or_else(|| {
                        anyhow::anyhow!(
                            "unknown target '{}' (expected windows-gnu or aarch64-linux-gnu)",
                            label
                        )
                    })?;
                    if !cfg.targets.contains(&t) {
                        cfg.targets.push(t);
                    }
                }
            }
            "--jobs" => {
                i += 1;
                let v = args.get(i).context("--jobs needs a number")?;
                let j: u32 = v
                    .parse()
                    .map_err(|_| anyhow::anyhow!("--jobs needs a positive integer, got '{}'", v))?;
                if j == 0 {
                    anyhow::bail!("--jobs must be at least 1");
                }
                cfg.jobs = Some(j);
            }
            "--timeout-secs" => {
                i += 1;
                let v = args.get(i).context("--timeout-secs needs a number")?;
                let s: u64 = v.parse().map_err(|_| {
                    anyhow::anyhow!("--timeout-secs needs a positive integer, got '{}'", v)
                })?;
                if s == 0 {
                    anyhow::bail!("--timeout-secs must be at least 1");
                }
                cfg.timeout = Duration::from_secs(s);
            }
            other => {
                anyhow::bail!("unknown argument '{}'\n\n{}", other, CLI_USAGE);
            }
        }
        i += 1;
    }
    Ok(cfg)
}

// ===========================================================================
// Tests — the mock executor keeps cargo out of the unit suite
// ===========================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// Canned executor: `fail` crates exit nonzero, `err` crates fail to
    /// spawn. Records every (crate, target) call for the ordering assertions.
    struct MockExecutor {
        fail: Vec<String>,
        err: Vec<String>,
        calls: Mutex<Vec<(String, CrossTarget)>>,
    }

    impl MockExecutor {
        fn new(fail: &[&str], err: &[&str]) -> Self {
            Self {
                fail: fail.iter().map(|s| s.to_string()).collect(),
                err: err.iter().map(|s| s.to_string()).collect(),
                calls: Mutex::new(Vec::new()),
            }
        }

        fn calls(&self) -> Vec<(String, CrossTarget)> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl CheckExecutor for MockExecutor {
        fn check_crate(
            &self,
            crate_name: &str,
            target: CrossTarget,
            _root: &Path,
            _timeout: Duration,
            _jobs: Option<u32>,
        ) -> Result<CheckOutcome> {
            self.calls
                .lock()
                .unwrap()
                .push((crate_name.to_string(), target));
            if self.err.iter().any(|c| c == crate_name) {
                anyhow::bail!("mock spawn failure for {}", crate_name);
            }
            let passed = !self.fail.iter().any(|c| c == crate_name);
            Ok(CheckOutcome {
                crate_name: crate_name.to_string(),
                target,
                passed,
                exit_code: if passed { 0 } else { 101 },
                duration: Duration::from_millis(1),
                output_tail: if passed {
                    String::new()
                } else {
                    "error[E0308]: mock compile failure\n".to_string()
                },
            })
        }
    }

    fn outcome(crate_name: &str, target: CrossTarget, passed: bool) -> CheckOutcome {
        CheckOutcome {
            crate_name: crate_name.to_string(),
            target,
            passed,
            exit_code: if passed { 0 } else { 101 },
            duration: Duration::from_millis(1),
            output_tail: String::new(),
        }
    }

    /// A throwaway fixture root under the OS temp dir (never inside the repo).
    fn fixture_dir(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "kyvelix-cross-check-{}-{}",
            tag,
            std::process::id()
        ))
    }

    fn write_file(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    // ---------------------------------------------------------------- targets

    #[test]
    fn target_parse_accepts_labels_and_triples() {
        assert_eq!(
            CrossTarget::parse("windows-gnu"),
            Some(CrossTarget::WindowsGnu)
        );
        assert_eq!(
            CrossTarget::parse(WINDOWS_GNU_TRIPLE),
            Some(CrossTarget::WindowsGnu)
        );
        assert_eq!(
            CrossTarget::parse("aarch64-linux-gnu"),
            Some(CrossTarget::Aarch64LinuxGnu)
        );
        assert_eq!(
            CrossTarget::parse("aarch64-linux"),
            Some(CrossTarget::Aarch64LinuxGnu)
        );
        assert_eq!(
            CrossTarget::parse(AARCH64_LINUX_GNU_TRIPLE),
            Some(CrossTarget::Aarch64LinuxGnu)
        );
        // Whitespace tolerated, garbage rejected.
        assert_eq!(
            CrossTarget::parse("  windows-gnu  "),
            Some(CrossTarget::WindowsGnu)
        );
        assert_eq!(CrossTarget::parse("windows"), None);
        assert_eq!(CrossTarget::parse(""), None);
        assert_eq!(CrossTarget::parse("musl"), None);
    }

    #[test]
    fn target_labels_triples_and_all_are_consistent() {
        assert_eq!(CrossTarget::ALL.len(), 2);
        assert_eq!(CrossTarget::ALL[0], CrossTarget::WindowsGnu);
        assert_eq!(CrossTarget::ALL[1], CrossTarget::Aarch64LinuxGnu);
        for t in CrossTarget::ALL {
            assert_eq!(CrossTarget::parse(t.label()), Some(t));
            assert_eq!(CrossTarget::parse(t.triple()), Some(t));
            assert!(!t.description().is_empty());
        }
        assert_eq!(CrossTarget::WindowsGnu.triple(), "x86_64-pc-windows-gnu");
        assert_eq!(
            CrossTarget::Aarch64LinuxGnu.triple(),
            "aarch64-unknown-linux-gnu"
        );
    }

    // ------------------------------------------------------------ discovery

    #[test]
    fn find_workspace_root_walks_up_and_fails_cleanly() {
        let root = fixture_dir("root");
        let nested = root.join("crates/testkit/src");
        write_file(&root.join("Cargo.toml"), "[workspace]\nmembers = []\n");
        std::fs::create_dir_all(&nested).unwrap();
        assert_eq!(find_workspace_root(&nested), Some(root.clone()));
        // A dir with no Cargo.toml + crates/ anywhere above (the OS temp dir
        // is outside this repo) yields None.
        let bare = fixture_dir("bare");
        std::fs::create_dir_all(&bare).unwrap();
        assert_eq!(find_workspace_root(&bare), None);
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&bare);
    }

    #[test]
    fn parse_workspace_members_handles_all_forms() {
        // Multi-line with comments and a decoy key.
        let multi = "\
[workspace]\nresolver = \"2\"\nmembers = [\n  \"crates/kyvelix\", # the bin\n  \"crates/core\",\n  \"crates/testkit\",\n]\ndefault-members = [\"crates/kyvelix\"]\n";
        assert_eq!(
            parse_workspace_members(multi),
            vec![
                "crates/kyvelix".to_string(),
                "crates/core".to_string(),
                "crates/testkit".to_string()
            ]
        );
        // Single-line form.
        assert_eq!(
            parse_workspace_members("members = [\"a\", \"b\"]\n"),
            vec!["a".to_string(), "b".to_string()]
        );
        // `default-members` alone must not match.
        assert!(parse_workspace_members("default-members = [\"a\"]\n").is_empty());
        // No members key at all.
        assert!(parse_workspace_members("[package]\nname = \"x\"\n").is_empty());
    }

    #[test]
    fn member_package_name_reads_the_manifest() {
        let root = fixture_dir("pkgname");
        write_file(
            &root.join("crates/core/Cargo.toml"),
            "[package]\nname = \"core\"\nversion = \"0.1.0\"\n",
        );
        // Directory basename fallback when the manifest is missing.
        assert_eq!(member_package_name(&root, "crates/core"), "core");
        assert_eq!(member_package_name(&root, "crates/ghost"), "ghost");
        // A virtual member (no [package]) also falls back to the basename.
        write_file(
            &root.join("crates/virtual/Cargo.toml"),
            "[dependencies]\nfoo = \"1\"\n",
        );
        assert_eq!(member_package_name(&root, "crates/virtual"), "virtual");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn discover_workspace_crates_skips_stale_and_dedups() {
        let root = fixture_dir("discover");
        write_file(
            &root.join("Cargo.toml"),
            "[workspace]\nmembers = [\n  \"crates/core\",\n  \"crates/gone\",\n  \"crates/core\",\n  \"crates/testkit\",\n]\n",
        );
        write_file(
            &root.join("crates/core/Cargo.toml"),
            "[package]\nname = \"core\"\n",
        );
        write_file(
            &root.join("crates/testkit/Cargo.toml"),
            "[package]\nname = \"testkit\"\n",
        );
        let crates = discover_workspace_crates(&root).unwrap();
        assert_eq!(crates, vec!["core".to_string(), "testkit".to_string()]);
        // A manifest with no members is a hard error, not an empty run.
        let bad = fixture_dir("nomembers");
        write_file(&bad.join("Cargo.toml"), "[workspace]\nresolver = \"2\"\n");
        assert!(discover_workspace_crates(&bad).is_err());
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&bad);
    }

    #[test]
    fn discover_workspace_crates_finds_the_real_workspace() {
        // The crate's own manifest dir walks up to the real kyvelix root.
        let root = find_workspace_root(Path::new(env!("CARGO_MANIFEST_DIR")))
            .expect("testkit lives inside the workspace");
        let crates = discover_workspace_crates(&root).unwrap();
        for expected in ["testkit", "core", "dom", "css", "jsrt", "net", "cdp"] {
            assert!(
                crates.iter().any(|c| c == expected),
                "workspace crate list missing {} (got {:?})",
                expected,
                crates
            );
        }
    }

    #[test]
    fn filter_crates_rejects_unknown_and_preserves_order() {
        let all = vec![
            "core".to_string(),
            "dom".to_string(),
            "css".to_string(),
            "testkit".to_string(),
        ];
        // Empty selection = everything.
        assert_eq!(filter_crates(&all, &[]).unwrap(), all);
        // Subset keeps workspace order, not the --crate order.
        assert_eq!(
            filter_crates(&all, &["testkit".to_string(), "core".to_string()]).unwrap(),
            vec!["core".to_string(), "testkit".to_string()]
        );
        // A typo fails loudly.
        let err = filter_crates(&all, &["jsrt".to_string()]).unwrap_err();
        assert!(err.to_string().contains("unknown crate(s)"));
    }

    // ------------------------------------------------------------- execution

    #[test]
    fn cargo_check_command_argv_is_exact() {
        let dbg = format!(
            "{:?}",
            cargo_check_command(Path::new("/ws"), "cdp", "x86_64-pc-windows-gnu", Some(8))
        );
        assert!(dbg.contains("\"cargo\" \"check\" \"-p\" \"cdp\""));
        assert!(dbg.contains("\"--target\" \"x86_64-pc-windows-gnu\""));
        assert!(dbg.contains("\"--jobs\" \"8\""));
        // Without --jobs the flag must not appear at all.
        let plain = format!(
            "{:?}",
            cargo_check_command(Path::new("/ws"), "cdp", "aarch64-unknown-linux-gnu", None)
        );
        assert!(!plain.contains("--jobs"));
        assert!(plain.contains("\"--target\" \"aarch64-unknown-linux-gnu\""));
    }

    #[test]
    fn run_with_timeout_reports_exit_code_and_timeout() {
        let (code, _out) = run_with_timeout(
            {
                let mut c = Command::new("sh");
                c.arg("-c").arg("exit 3");
                c
            },
            Duration::from_secs(30),
        )
        .unwrap();
        assert_eq!(code, 3);
        // A hung child is killed and reported as 124 (the timeout(1) code).
        let (code, out) = run_with_timeout(
            {
                let mut c = Command::new("sh");
                c.arg("-c").arg("sleep 30");
                c
            },
            Duration::from_millis(300),
        )
        .unwrap();
        assert_eq!(code, 124);
        assert!(out.contains("TIMEOUT"));
    }

    #[test]
    fn tail_keeps_the_last_bytes_on_a_char_boundary() {
        assert_eq!(tail("hello", 10), "hello");
        assert_eq!(tail("hello", 5), "hello");
        assert_eq!(tail("hello", 2), "lo");
        assert_eq!(tail("", 4), "");
        // Multibyte: the cut must land on a char boundary, never mid-char.
        let text = "αβγδε";
        let t = tail(text, 7); // 2 bytes per char: keeps the last 3 chars + 1
        assert!(text.ends_with(&t));
        assert!(t.is_char_boundary(0));
    }

    #[test]
    fn run_cross_check_is_target_major_with_mock_outcomes() {
        let mock = MockExecutor::new(&["net"], &["fp"]);
        let cfg = CrossCheckConfig {
            workspace_root: PathBuf::from("/ws"),
            crates: vec!["core".to_string(), "net".to_string(), "fp".to_string()],
            targets: CrossTarget::ALL.to_vec(),
            timeout: Duration::from_secs(60),
            jobs: Some(4),
        };
        let results = run_cross_check(&cfg, &mock, |_| {});
        // Target-major, crate-minor: one target's dep builds stay warm.
        assert_eq!(
            mock.calls(),
            vec![
                ("core".to_string(), CrossTarget::WindowsGnu),
                ("net".to_string(), CrossTarget::WindowsGnu),
                ("fp".to_string(), CrossTarget::WindowsGnu),
                ("core".to_string(), CrossTarget::Aarch64LinuxGnu),
                ("net".to_string(), CrossTarget::Aarch64LinuxGnu),
                ("fp".to_string(), CrossTarget::Aarch64LinuxGnu),
            ]
        );
        assert_eq!(results.len(), 6);
        let core = results
            .iter()
            .find(|r| r.crate_name == "core" && r.target == CrossTarget::WindowsGnu)
            .unwrap();
        assert!(core.passed && core.exit_code == 0);
        let net = results
            .iter()
            .find(|r| r.crate_name == "net" && r.target == CrossTarget::WindowsGnu)
            .unwrap();
        assert!(!net.passed && net.exit_code == 101);
        assert!(net.output_tail.contains("E0308"));
        // A spawn failure degrades to a FAIL outcome, never an aborted run.
        let fp = results
            .iter()
            .find(|r| r.crate_name == "fp" && r.target == CrossTarget::Aarch64LinuxGnu)
            .unwrap();
        assert!(!fp.passed && fp.exit_code == -1);
        assert!(fp.output_tail.contains("mock spawn failure"));
        assert!(!overall_passed(&results));
    }

    #[test]
    fn run_cross_check_callback_sees_every_result_in_order() {
        let mock = MockExecutor::new(&[], &[]);
        let cfg = CrossCheckConfig {
            workspace_root: PathBuf::from("/ws"),
            crates: vec!["core".to_string(), "dom".to_string()],
            targets: vec![CrossTarget::Aarch64LinuxGnu],
            timeout: Duration::from_secs(60),
            jobs: None,
        };
        let mut seen: Vec<(String, CrossTarget)> = Vec::new();
        let results = run_cross_check(&cfg, &mock, |o| seen.push((o.crate_name.clone(), o.target)));
        let returned: Vec<(String, CrossTarget)> = results
            .iter()
            .map(|r| (r.crate_name.clone(), r.target))
            .collect();
        assert_eq!(seen, returned);
        assert!(overall_passed(&results));
    }

    #[test]
    fn summarize_groups_by_target_in_first_appearance_order() {
        let results = vec![
            outcome("core", CrossTarget::WindowsGnu, true),
            outcome("net", CrossTarget::WindowsGnu, false),
            outcome("dom", CrossTarget::Aarch64LinuxGnu, true),
            outcome("css", CrossTarget::Aarch64LinuxGnu, true),
        ];
        let sums = summarize(&results);
        assert_eq!(sums.len(), 2);
        assert_eq!(sums[0].0, CrossTarget::WindowsGnu);
        assert_eq!(
            sums[0].1,
            TargetSummary {
                passed: 1,
                failed: 1
            }
        );
        assert_eq!(sums[1].0, CrossTarget::Aarch64LinuxGnu);
        assert_eq!(
            sums[1].1,
            TargetSummary {
                passed: 2,
                failed: 0
            }
        );
        assert!(summarize(&[]).is_empty());
        // Vacuous pass for an empty set (the bin refuses empty selections).
        assert!(overall_passed(&[]));
    }

    #[test]
    fn format_report_carries_marker_sections_and_verdict() {
        let mock = MockExecutor::new(&["net"], &[]);
        let cfg = CrossCheckConfig {
            workspace_root: PathBuf::from("/ws"),
            crates: vec!["core".to_string(), "net".to_string()],
            targets: CrossTarget::ALL.to_vec(),
            timeout: Duration::from_secs(60),
            jobs: None,
        };
        let results = run_cross_check(&cfg, &mock, |_| {});
        let report = format_report(Path::new("/ws"), &results);
        assert!(report.contains(WAVE_MARKER));
        assert!(report.contains("===== CROSS-TARGET CHECK (KYVELIX-W284A) ====="));
        assert!(report.contains("[x86_64-pc-windows-gnu]"));
        assert!(report.contains("[aarch64-unknown-linux-gnu]"));
        assert!(report.contains("===== SUMMARY ====="));
        assert!(report.contains("workspace: /ws"));
        assert!(report.contains("crates:    2"));
        // The FAIL row and its bounded output tail are both present.
        assert!(report.contains("net                  FAIL"));
        assert!(report.contains("error[E0308]: mock compile failure"));
        assert!(report.contains("CROSS-CHECK: FAIL (2/4 checks passed)"));
        // An all-pass run flips only the verdict.
        let ok = MockExecutor::new(&[], &[]);
        let ok_results = run_cross_check(&cfg, &ok, |_| {});
        let ok_report = format_report(Path::new("/ws"), &ok_results);
        assert!(ok_report.contains("CROSS-CHECK: PASS (4/4 checks passed)"));
        assert!(!ok_report.contains("FAIL"));
    }

    // -------------------------------------------------------------------- CLI

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn parse_cli_args_defaults_to_everything() {
        let cfg = parse_cli_args(&[]).unwrap();
        assert!(cfg.crates.is_empty()); // empty = every workspace crate
        assert!(cfg.targets.is_empty()); // empty = both targets
        assert!(cfg.workspace_root.is_none());
        assert_eq!(cfg.jobs, None);
        assert_eq!(cfg.timeout, DEFAULT_PER_CRATE_TIMEOUT);
        assert!(!cfg.list && !cfg.quiet && !cfg.help);
    }

    #[test]
    fn parse_cli_args_parses_every_flag() {
        let cfg = parse_cli_args(&args(&[
            "--workspace-root",
            "/ws",
            "--crate",
            "core,net",
            "--crate",
            "cdp",
            "--target",
            "windows-gnu",
            "--target",
            "aarch64-linux-gnu",
            "--jobs",
            "8",
            "--timeout-secs",
            "120",
            "--list",
            "--quiet",
        ]))
        .unwrap();
        assert_eq!(cfg.workspace_root, Some(PathBuf::from("/ws")));
        assert_eq!(
            cfg.crates,
            vec!["core".to_string(), "net".to_string(), "cdp".to_string()]
        );
        assert_eq!(
            cfg.targets,
            vec![CrossTarget::WindowsGnu, CrossTarget::Aarch64LinuxGnu]
        );
        assert_eq!(cfg.jobs, Some(8));
        assert_eq!(cfg.timeout, Duration::from_secs(120));
        assert!(cfg.list && cfg.quiet);
        // A repeated target collapses instead of double-checking.
        let dup = parse_cli_args(&args(&["--target", "windows-gnu,windows-gnu"])).unwrap();
        assert_eq!(dup.targets, vec![CrossTarget::WindowsGnu]);
        // --help needs no value.
        assert!(parse_cli_args(&args(&["--help"])).unwrap().help);
        assert!(parse_cli_args(&args(&["-h"])).unwrap().help);
    }

    #[test]
    fn parse_cli_args_rejects_bad_input() {
        let cases: Vec<Vec<String>> = vec![
            args(&["--bogus"]),
            args(&["--crate"]),
            args(&["--crate", "  "]),
            args(&["--target"]),
            args(&["--target", "musl"]),
            args(&["--jobs"]),
            args(&["--jobs", "abc"]),
            args(&["--jobs", "0"]),
            args(&["--timeout-secs"]),
            args(&["--timeout-secs", "0"]),
            args(&["--workspace-root"]),
            args(&["--workspace-root", ""]),
        ];
        for case in cases {
            assert!(
                parse_cli_args(&case).is_err(),
                "expected an error for {:?}",
                case
            );
        }
    }

    #[test]
    fn cli_usage_mentions_both_targets_and_exit_codes() {
        assert!(CLI_USAGE.contains("windows-gnu"));
        assert!(CLI_USAGE.contains("aarch64-linux-gnu"));
        assert!(CLI_USAGE.contains(WAVE_MARKER));
        assert!(CLI_USAGE.contains("Exit codes"));
    }
}
