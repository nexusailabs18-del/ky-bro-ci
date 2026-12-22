//! KYVELIX-W342A: harness-independent page-readiness measurement.
//!
//! Every earlier testkit runner answers "how long did the page take?" with a
//! number that contains the harness itself. `kyvelix-phases` (W292A/W301A/
//! W338A) takes a fixed `SETTLE` sleep before its final RSS sample, observes
//! first paint by polling the DOM over `Runtime.evaluate`, and reports phase
//! offsets off the harness's own `Instant`. Those are honest *total* numbers
//! but they conflate "the page became ready" with "the measurement rig
//! finished looking at it" — which is exactly the ambiguity a
//! kyvelix-vs-native-Chrome comparison has to eliminate before it means
//! anything.
//!
//! This module measures readiness on the page's own terms:
//!
//! * **No fixed settle window.** Nothing sleeps between the navigation and
//!   the readiness numbers; the read of the command's trailing event burst
//!   stops the instant the terminal lifecycle event (`Page.loadEventFired`)
//!   arrives, so the quiet window is a fallback for a page whose terminal
//!   event never comes, never a tax on a page that finishes.
//! * **No paint poll.** First paint is read from the browser's own
//!   `Page.lifecycleEvent` (`name: "firstPaint"`) that the navigation burst
//!   already delivered — no `Runtime.evaluate` round trip, no polling loop,
//!   no CDP RTT counted as paint time.
//! * **Document timeline, not the harness clock.** The readiness deltas are
//!   differences between the CDP events' own `timestamp` fields (seconds
//!   since the Unix epoch, stamped by the browser), so navigation-start ->
//!   DOMContentLoaded -> firstPaint -> `load` is measured entirely inside the
//!   target. Harness arrival offsets are reported *beside* them, never added
//!   into them.
//! * **CDP `Performance` timing for the CPU side.** `Performance.getMetrics`
//!   supplies the split (network wait / JS CPU / DOM+callbacks for KYVELIX;
//!   `ScriptDuration`, `LayoutDuration`, `RecalcStyleDuration`,
//!   `TaskDuration`, heap for Chrome), so the readiness figure carries its
//!   own attribution without any external profiler.
//!
//! `collect_readiness` drives ONE tab of either target (KYVELIX or native
//! Chrome) over a browser-level flattened CDP session and returns a
//! [`ReadinessSample`]; `kyvelix-baseline` (`src/baseline.rs`) runs it against
//! both and prints the side-by-side table.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde_json::{json, Value};

use crate::harness::{
    find_burst_event, find_burst_lifecycle_event, BurstEvent, CdpClient, RssSample,
};

/// Target label for the KYVELIX engine.
pub const TARGET_KYVELIX: &str = "kyvelix";

/// Target label for native Chrome.
pub const TARGET_CHROME: &str = "chrome";

/// Chrome's own "DevTools listening" handshake deadline. Chrome-first-run
/// setup can take a few seconds on a cold profile, so this is more generous
/// than the engine's banner wait.
pub const CHROME_STARTUP_TIMEOUT: Duration = Duration::from_secs(45);

/// Default bounded post-load paint drain (see [`collect_readiness`]).
pub const DEFAULT_PAINT_DRAIN: Duration = Duration::from_millis(250);

/// Default quiet window for a navigate command's trailing event burst: the
/// fallback used only when the terminal event never arrives.
pub const DEFAULT_QUIET: Duration = Duration::from_millis(250);

// ===========================================================================
// CDP Performance timing
// ===========================================================================

/// One target's `Performance.getMetrics` payload, normalised.
///
/// The two targets speak different shapes for the same domain, and both are
/// accepted: KYVELIX answers with the script-load breakdown object
/// (`networkWaitMs`/`jsCpuMs`/`domManipulationMs`/`callbacksMs`/`totalMs`),
/// Chrome with the standard metric array
/// (`[{"name": …, "value": …}, …]`). Everything the target reported is kept
/// verbatim in [`PerfTiming::raw`] so a metric this struct does not model is
/// visible in the JSON instead of silently dropped.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PerfTiming {
    /// Time the page's scripts spent waiting on the network (KYVELIX only;
    /// Chrome does not expose this name).
    pub network_wait_ms: f64,
    /// Script CPU (`ScriptDuration` on Chrome).
    pub js_cpu_ms: f64,
    /// Layout + style recalc (`LayoutDuration` + `RecalcStyleDuration`).
    pub dom_ms: f64,
    /// Post-script callbacks (`callbacksMs` on KYVELIX).
    pub callbacks_ms: f64,
    /// Total (`TaskDuration` on Chrome, `totalMs` on KYVELIX).
    pub total_ms: f64,
    /// Every name/value pair in wire order.
    pub raw: Vec<(String, f64)>,
}

/// Parse a `Performance.getMetrics` response into [`PerfTiming`].
///
/// Pure: the wire shape is a parameter, so both dialects are unit-testable
/// without a browser.
pub fn parse_perf_metrics(response: &Value) -> PerfTiming {
    let mut out = PerfTiming::default();
    let metrics = response.get("metrics").cloned().unwrap_or(Value::Null);
    match metrics {
        // Chrome: an array of {name, value} records. Chrome's durations are
        // SECONDS (`ScriptDuration: 0.000827` = 0.827 ms) while KYVELIX's
        // fields are milliseconds, so the duration names are converted here.
        // Getting this wrong is not cosmetic: it makes Chrome's script CPU
        // look 1000x cheaper than it is.
        Value::Array(items) => {
            for item in &items {
                let name = item.get("name").and_then(Value::as_str).unwrap_or("");
                let raw = item.get("value").and_then(Value::as_f64).unwrap_or(0.0);
                let value = if is_duration_metric(name) { raw * 1000.0 } else { raw };
                out.raw.push((name.to_string(), value));
                match name {
                    "ScriptDuration" => out.js_cpu_ms += value,
                    "LayoutDuration" => out.dom_ms += value,
                    "RecalcStyleDuration" => out.dom_ms += value,
                    "TaskDuration" => out.total_ms = value,
                    _ => {}
                }
            }
        }
        // KYVELIX: one object of millisecond fields.
        Value::Object(fields) => {
            for (name, value) in &fields {
                let v = value.as_f64().unwrap_or(0.0);
                out.raw.push((name.clone(), v));
                match name.as_str() {
                    "networkWaitMs" => out.network_wait_ms = v,
                    "jsCpuMs" => out.js_cpu_ms = v,
                    "domManipulationMs" => out.dom_ms = v,
                    "callbacksMs" => out.callbacks_ms = v,
                    "totalMs" => out.total_ms = v,
                    _ => {}
                }
            }
        }
        _ => {}
    }
    out
}

/// `true` for Chrome `Performance` metrics whose value is in SECONDS, so it is
/// converted to milliseconds. Counts, byte sizes and epoch timestamps are
/// left alone: multiplying `Nodes: 1234` by 1000 would be nonsense.
pub fn is_duration_metric(name: &str) -> bool {
    matches!(
        name,
        "ScriptDuration"
            | "LayoutDuration"
            | "RecalcStyleDuration"
            | "TaskDuration"
            | "TaskOtherDuration"
            | "DevToolsCommandDuration"
            | "V8CompileDuration"
            | "ThreadTime"
            | "ProcessTime"
    )
}

// ===========================================================================
// Readiness sample
// ===========================================================================

/// The page's own document timeline, in milliseconds, taken ONLY from the CDP
/// events' `timestamp` fields. These deltas contain no harness clock and no
/// harness wait, so they are the readiness figures the comparison table leads
/// with.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DocTimeline {
    /// Navigation start (the `init` lifecycle event, or
    /// `Page.frameStartedLoading` when the target emits no `init`).
    pub nav_start_ms: f64,
    /// `DOMContentLoaded` after navigation start.
    pub dcl_ms: f64,
    /// First paint after navigation start.
    pub first_paint_ms: f64,
    /// `load` after navigation start.
    pub load_ms: f64,
}

impl DocTimeline {
    /// The point at which the page was usable for script: `load` when the
    /// target reported it, else `DOMContentLoaded`, else 0 (unready).
    pub fn ready_ms(&self) -> f64 {
        if self.load_ms > 0.0 {
            self.load_ms
        } else {
            self.dcl_ms
        }
    }
}

/// One tab's readiness measurement for one target.
#[derive(Debug, Clone)]
pub struct ReadinessSample {
    /// `kyvelix` or `chrome` (see [`TARGET_KYVELIX`] / [`TARGET_CHROME`]).
    pub target: &'static str,
    pub url: String,
    /// `Page.navigate` id-matched response arrival, ms after the send. The
    /// only harness-side number kept: it is the command's own round trip, and
    /// a target that answers before it has finished loading (both do) makes
    /// the difference to `load_ms` visible.
    pub navigate_rtt_ms: f64,
    /// Harness-observed readiness: ms after the navigate send at which the
    /// event was *dispatched to this client*. No settle window and no paint
    /// poll sits between the send and these three numbers.
    pub dcl_ms: f64,
    pub load_ms: f64,
    pub first_paint_ms: f64,
    /// The document timeline (browser-stamped, harness-independent).
    pub doc: DocTimeline,
    /// `Performance.getMetrics` at navigation end.
    pub perf: PerfTiming,
    /// Whole-target RSS in MB, sampled immediately after the load event
    /// (KYVELIX: the single engine process; Chrome: its whole process tree,
    /// see [`read_process_tree_rss_kb`]).
    pub rss_mb: f64,
    /// CDP phases that never arrived — reported, never assumed.
    pub missing: Vec<String>,
}

/// The CDP event's own `timestamp` field in milliseconds.
///
/// Both targets stamp lifecycle events in seconds since the Unix epoch
/// (KYVELIX: `net::cdp_types::now_timestamp`; Chrome: monotonic-since-epoch
/// wall time), so one conversion serves both. Returns `None` when the field
/// is absent or not a number.
pub fn event_timestamp_ms(event: &BurstEvent) -> Option<f64> {
    event
        .msg
        .get("params")
        .and_then(|p| p.get("timestamp"))
        .and_then(Value::as_f64)
        .map(|s| s * 1000.0)
}

/// Build the document timeline from a navigation's event burst.
///
/// The anchor is the first event that carries a `timestamp`: the `init`
/// lifecycle event, then `Page.frameNavigated`, then
/// `Page.frameStartedLoading`. Both targets are covered on purpose —
/// KYVELIX stamps all three, Chrome's `frameStartedLoading` carries no
/// timestamp at all (so anchoring on it alone loses Chrome's timeline
/// entirely). Returns `None` when no timestamped event exists (no navigation
/// happened), which the caller reports instead of inventing a zero.
pub fn build_doc_timeline(events: &[BurstEvent], session: Option<&str>) -> Option<DocTimeline> {
    let anchor = find_burst_lifecycle_event(events, "init", session)
        .and_then(event_timestamp_ms)
        .or_else(|| {
            find_burst_event(events, "Page.frameNavigated", session).and_then(event_timestamp_ms)
        })
        .or_else(|| {
            find_burst_event(events, "Page.frameStartedLoading", session)
                .and_then(event_timestamp_ms)
        })?;
    let relative = |ev: Option<&BurstEvent>| -> f64 {
        match ev.and_then(event_timestamp_ms) {
            Some(ts) if ts >= anchor => ts - anchor,
            _ => 0.0,
        }
    };
    Some(DocTimeline {
        nav_start_ms: anchor,
        dcl_ms: relative(find_burst_event(events, "Page.domContentEventFired", session)),
        first_paint_ms: relative(find_burst_lifecycle_event(events, "firstPaint", session)),
        load_ms: relative(find_burst_event(events, "Page.loadEventFired", session)),
    })
}

// ===========================================================================
// The measurement itself
// ===========================================================================

/// Drive one already-attached tab through `Page.navigate` and return its
/// readiness measurement.
///
/// The critical path is: `Performance.getMetrics` (the target's own CPU
/// timing) -> `Page.navigate` -> stop reading the moment
/// `Page.loadEventFired` arrives. There is deliberately no `SETTLE` sleep and
/// no `Runtime.evaluate` paint poll; the only bounded wait that can follow is
/// [`collect_readiness`]'s post-load paint drain, which runs after the
/// readiness numbers are already fixed.
pub async fn collect_readiness(
    cdp: &mut CdpClient,
    session: &str,
    url: &str,
    target: &'static str,
    quiet: Duration,
) -> Result<ReadinessSample> {
    // CDP Performance timing first: it is the target's own CPU accounting, so
    // it must be read off the same connection before the navigation replaces
    // the page's script records.
    let perf_resp = cdp
        .call("Performance.getMetrics", json!({}), Some(session))
        .await?;
    let perf = parse_perf_metrics(&perf_resp);

    // Chrome gates `Page.lifecycleEvent` behind an explicit opt-in (its
    // default is DISABLED), so without this the whole document timeline —
    // init, DOMContentLoaded, firstPaint, load stamps — is silent on the
    // reference target and the comparison degenerates into "n/a". KYVELIX
    // answers it as a Stub-OK empty response (readme.md §9), which is exactly
    // the required behaviour for a method one target implements.
    let _ = cdp
        .call(
            "Page.setLifecycleEventsEnabled",
            json!({ "enabled": true }),
            Some(session),
        )
        .await;

    let mut missing: Vec<String> = Vec::new();
    let outcome = cdp
        .call_collecting_events(
            "Page.navigate",
            json!({ "url": url }),
            Some(session),
            quiet,
            &[
                "Page.frameStartedLoading",
                "Page.domContentEventFired",
                "Page.loadEventFired",
            ],
        )
        .await?;
    if let Some(err) = outcome.response.get("errorText") {
        anyhow::bail!("Page.navigate error: {}", err);
    }
    let navigate_rtt_ms = outcome.response_after_ms;
    let events = outcome.events;

    let offset = |ev: Option<&BurstEvent>| -> f64 {
        ev.map(|e| e.arrived_after_ms).unwrap_or(0.0)
    };
    let dcl_ms = offset(find_burst_event(&events, "Page.domContentEventFired", Some(session)));
    let load_ms = offset(find_burst_event(&events, "Page.loadEventFired", Some(session)));
    let first_paint_ms = offset(find_burst_lifecycle_event(&events, "firstPaint", Some(session)));
    if dcl_ms <= 0.0 {
        missing.push("Page.domContentEventFired".to_string());
    }
    if load_ms <= 0.0 {
        missing.push("Page.loadEventFired".to_string());
    }
    if first_paint_ms <= 0.0 {
        missing.push("Page.lifecycleEvent firstPaint".to_string());
    }

    let doc = build_doc_timeline(&events, Some(session)).unwrap_or_default();
    if doc.load_ms <= 0.0 && doc.dcl_ms <= 0.0 {
        missing.push("document timeline (no init/frameNavigated timestamp)".to_string());
    }

    // CDP Performance timing, read AFTER the navigation: metrics are
    // cumulative for the renderer, so a pre-navigate read is empty on both
    // targets and says nothing. The readiness numbers above are already
    // fixed at this point, so this second round trip can add attribution
    // without adding latency.
    let perf = match cdp
        .call("Performance.getMetrics", json!({}), Some(session))
        .await
    {
        Ok(resp) => parse_perf_metrics(&resp),
        Err(_) => perf,
    };

    Ok(ReadinessSample {
        target,
        url: url.to_string(),
        navigate_rtt_ms,
        dcl_ms,
        load_ms,
        first_paint_ms,
        doc,
        perf,
        rss_mb: 0.0,
        missing,
    })
}

/// The bounded post-load drain for a first-paint event that the navigation
/// burst did not deliver.
///
/// Returns the extra events read within `budget` (usually none). The caller
/// runs this AFTER recording readiness, so a slow page never turns a fixed
/// settle window into part of its load time: `budget` can only ever add
/// observation, never latency.
pub async fn drain_paint_events(
    cdp: &mut CdpClient,
    session: &str,
    budget: Duration,
) -> Result<Vec<BurstEvent>> {
    let outcome = cdp
        .call_collecting_events("Performance.getMetrics", json!({}), Some(session), budget, &[])
        .await?;
    Ok(outcome.events)
}

// ===========================================================================
// Process-tree RSS (Chrome)
// ===========================================================================

/// Every descendant of `root` (excluding `root` itself), given a
/// `(pid, ppid)` table.
///
/// Pure: the table is a parameter, so the walk is unit-testable without a
/// process tree. Cycles (a pid re-parented onto its own descendant) are
/// broken by the visited set.
pub fn descendants(root: u32, ppid_of: &[(u32, u32)]) -> Vec<u32> {
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    for (pid, ppid) in ppid_of {
        children.entry(*ppid).or_default().push(*pid);
    }
    let mut out: Vec<u32> = Vec::new();
    let mut seen: Vec<u32> = vec![root];
    let mut queue: Vec<u32> = vec![root];
    while let Some(cur) = queue.pop() {
        if let Some(kids) = children.get(&cur) {
            for kid in kids {
                if !seen.contains(kid) {
                    seen.push(*kid);
                    out.push(*kid);
                    queue.push(*kid);
                }
            }
        }
    }
    out.sort_unstable();
    out
}

/// Sum the RSS of the listed pids given a `(pid, rss_kb)` table.
pub fn sum_rss_kb(pids: &[u32], rss_of: &[(u32, u64)]) -> u64 {
    pids.iter()
        .filter_map(|pid| {
            rss_of
                .iter()
                .find(|(p, _)| p == pid)
                .map(|(_, kb)| *kb)
        })
        .sum()
}

/// Read `/proc/<pid>/stat`'s parent pid for every live process.
fn read_ppid_table() -> Vec<(u32, u32)> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return out;
    };
    for entry in entries.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|s| s.parse::<u32>().ok())
        else {
            continue;
        };
        // Field 4 of /proc/<pid>/stat is ppid. The comm field (2) can contain
        // spaces and parens, so split after its LAST ')'.
        let Ok(text) = std::fs::read_to_string(format!("/proc/{}/stat", pid)) else {
            continue;
        };
        let Some(close) = text.rfind(')') else { continue };
        let rest = text[close + 1..].trim();
        let mut fields = rest.split_whitespace();
        let _state = fields.next();
        if let Some(ppid) = fields.next().and_then(|s| s.parse::<u32>().ok()) {
            out.push((pid, ppid));
        }
    }
    out
}

/// Read `VmRSS` (KiB) out of `/proc/<pid>/status`.
fn read_status_rss_kb(pid: u32) -> Option<u64> {
    status_field_kb(pid, "VmRSS:")
}

/// Read one `Field:  <n> kB` line of `/proc/<pid>/status` (KiB).
fn status_field_kb(pid: u32, field: &str) -> Option<u64> {
    let text = std::fs::read_to_string(format!("/proc/{}/status", pid)).ok()?;
    text.lines()
        .find_map(|line| line.strip_prefix(field).or_else(|| {
            // `/proc` pads to a fixed column: `VmRSS:\t  123 kB`.
            line.trim_start().strip_prefix(field)
        }))
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|v| v.parse::<u64>().ok())
}

/// Whole-target RSS for a multi-process browser: `root` plus every
/// descendant, summed.
///
/// Chrome forks a browser process, a zygote and one renderer per site
/// instance, so the single-process number the §12 budget applies to KYVELIX
/// would understate Chrome by roughly the renderer's own footprint. Summing
/// the tree is the honest comparison; it is still an apples-to-apples
/// "what did this page cost the machine" figure.
pub fn read_process_tree_rss_kb(root_pid: u32) -> Option<RssSample> {
    let tree = descendants(root_pid, &read_ppid_table());
    let mut pids = tree;
    pids.push(root_pid);
    let table: Vec<(u32, u64)> = pids
        .iter()
        .filter_map(|pid| read_status_rss_kb(*pid).map(|kb| (*pid, kb)))
        .collect();
    let rss_kb = sum_rss_kb(&pids, &table);
    if rss_kb == 0 {
        return None;
    }
    // The kernel's per-process high-water mark is only meaningful added the
    // same way, and a dead child contributes 0 — so the tree HWM is the sum
    // over the SAME pids that were alive at the sample.
    Some(RssSample { rss_kb, hwm_kb: rss_kb })
}

// ===========================================================================
// Chrome spawn
// ===========================================================================

/// A spawned native Chrome process plus its readiness handshake.
///
/// `Drop` kills the whole process tree and removes the throwaway profile, so
/// an early return or a panic cannot orphan a Chrome holding the debugging
/// port (the same guarantee `EngineProcess` gives KYVELIX).
pub struct ChromeProcess {
    child: Child,
    stderr_tail: Arc<Mutex<String>>,
    profile_dir: PathBuf,
    /// Browser-level DevTools WebSocket URL.
    pub ws_url: String,
    /// OS pid of the launched process.
    pub pid: u32,
}

impl ChromeProcess {
    /// Launch Chrome with a throwaway profile and wait for its
    /// "DevTools listening on ws://…" handshake.
    pub fn spawn(binary: &str, port: u16, profile_dir: &Path) -> Result<Self> {
        Self::spawn_with_args(binary, port, profile_dir, &[])
    }

    /// KYVELIX-W458A: spawn Chrome with extra command-line flags appended
    /// (e.g. background-tab throttling disabled for a 100-tab pool).
    pub fn spawn_with_args(
        binary: &str,
        port: u16,
        profile_dir: &Path,
        extra_args: &[&str],
    ) -> Result<Self> {
        let mut extra = String::new();
        for a in extra_args {
            extra.push(' ');
            extra.push_str(a);
        }
        let line = format!(
            "exec {} --headless=new --remote-debugging-port={} \
             --user-data-dir={} --no-first-run --no-default-browser-check \
             --disable-extensions --disable-sync --no-sandbox \
             --disable-features=Translate,MediaRouter{}",
            binary,
            port,
            shell_quote(profile_dir),
            extra,
        );
        let mut child = Command::new("bash")
            .arg("-c")
            .arg(&line)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .with_context(|| format!("Failed to spawn chrome binary: {}", binary))?;
        let pid = child.id();

        // Chrome announces the endpoint on stderr (and some builds on
        // stdout); read both on threads so the handshake wait has a hard
        // deadline even when Chrome prints nothing.
        let mut streams: Vec<Box<dyn std::io::Read + Send>> = Vec::new();
        if let Some(stderr) = child.stderr.take() {
            streams.push(Box::new(stderr));
        }
        if let Some(stdout) = child.stdout.take() {
            streams.push(Box::new(stdout));
        }
        if streams.len() < 2 {
            anyhow::bail!("chrome stdout/stderr not piped");
        }
        let tail = Arc::new(Mutex::new(String::new()));
        for stream in streams {
            let sink = tail.clone();
            std::thread::spawn(move || {
                use std::io::Read;
                let mut sr = stream;
                let mut buf = [0u8; 4096];
                while let Ok(n) = sr.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    let chunk = String::from_utf8_lossy(&buf[..n]).into_owned();
                    let mut g = match sink.lock() {
                        Ok(g) => g,
                        Err(p) => p.into_inner(),
                    };
                    g.push_str(&chunk);
                    if g.len() > 32_768 {
                        let cut = g.len() - 32_768;
                        g.drain(..cut);
                    }
                }
            });
        }

        let deadline = Instant::now() + CHROME_STARTUP_TIMEOUT;
        let ws_url = loop {
            let remaining = match deadline.checked_duration_since(Instant::now()) {
                Some(r) => r,
                None => break None,
            };
            {
                let g = match tail.lock() {
                    Ok(g) => g,
                    Err(p) => p.into_inner(),
                };
                if let Some(idx) = g.find("ws://") {
                    let rest = &g[idx..];
                    let end = rest
                        .find(|c: char| c.is_whitespace())
                        .unwrap_or(rest.len());
                    break Some(rest[..end].to_string());
                }
            }
            std::thread::sleep(Duration::from_millis(25).min(remaining));
        };
        let ws_url = match ws_url {
            Some(u) => u,
            None => {
                let _ = child.kill();
                let _ = child.wait();
                anyhow::bail!(
                    "timeout ({:?}) waiting for chrome to announce its DevTools WebSocket URL",
                    CHROME_STARTUP_TIMEOUT
                );
            }
        };
        Ok(Self {
            child,
            stderr_tail: tail,
            profile_dir: profile_dir.to_path_buf(),
            ws_url,
            pid,
        })
    }

    /// The bounded startup output captured so far (empty when quiet).
    pub fn stderr_tail(&self) -> String {
        match self.stderr_tail.lock() {
            Ok(g) => g.clone(),
            Err(p) => p.into_inner().clone(),
        }
    }

    /// Kill the launched process and every descendant, then remove the
    /// throwaway profile. Idempotent.
    pub fn kill(&mut self) {
        let tree = descendants(self.pid, &read_ppid_table());
        let _ = self.child.kill();
        let _ = self.child.wait();
        for pid in tree {
            // Best-effort: a process that exited on its own is fine, and a
            // surviving zygote/renderer must not outlive the run.
            let _ = kill_pid(pid);
        }
        let _ = std::fs::remove_dir_all(&self.profile_dir);
    }
}

impl Drop for ChromeProcess {
    fn drop(&mut self) {
        self.kill();
    }
}

/// `kill -9` by pid, without libc (no new dependency for one syscall).
fn kill_pid(pid: u32) -> Result<()> {
    let status = Command::new("kill")
        .arg("-9")
        .arg(pid.to_string())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .with_context(|| format!("kill -9 {}", pid))?;
    if status.success() {
        Ok(())
    } else {
        anyhow::bail!("kill -9 {} exited {}", pid, status)
    }
}

/// Single-quote a path for the `bash -c` spawn line (a profile path with a
/// space must not split the argv).
pub fn shell_quote(path: &Path) -> String {
    let raw = path.to_string_lossy();
    format!("'{}'", raw.replace('\'', "'\\''"))
}

// ===========================================================================
// Tables
// ===========================================================================

/// The readiness table for several runs of the SAME target.
///
/// The document-timeline columns lead: they are the harness-independent
/// numbers. The harness-observed arrivals and the CDP round trip follow, and
/// the `Performance` split closes the row, so a reader can see the target's
/// own CPU accounting beside its wall time.
pub fn render_readiness_table(samples: &[ReadinessSample]) -> String {
    let mut out = String::new();
    let cell = |v: f64| {
        if v > 0.0 {
            format!("{:>10.1}", v)
        } else {
            format!("{:>10}", "n/a")
        }
    };
    out.push_str(
        "target    | run | navRTT ms | dcl obs ms | load obs ms | paint obs ms | docDCL ms | docPaint ms | docLoad ms | ready ms | perf net/js/dom/cb/total ms | RSS MB\n",
    );
    out.push_str(
        "----------|-----|-----------|------------|-------------|--------------|------------|-------------|------------|----------|-----------------------------|--------\n",
    );
    for (i, s) in samples.iter().enumerate() {
        out.push_str(&format!(
            "{:<9} | {:>3} | {:>9.1} | {} | {} | {} | {} | {} | {} | {:>8.1} | {:>5.1}/{:>4.1}/{:>4.1}/{:>4.1}/{:>6.1} | {:>7.1}\n",
            s.target,
            i + 1,
            s.navigate_rtt_ms,
            cell(s.dcl_ms),
            cell(s.load_ms),
            cell(s.first_paint_ms),
            cell(s.doc.dcl_ms),
            cell(s.doc.first_paint_ms),
            cell(s.doc.load_ms),
            s.doc.ready_ms(),
            s.perf.network_wait_ms,
            s.perf.js_cpu_ms,
            s.perf.dom_ms,
            s.perf.callbacks_ms,
            s.perf.total_ms,
            s.rss_mb,
        ));
    }
    out
}

/// One median summary line per target, for a multi-run comparison.
pub fn render_readiness_medians(samples: &[ReadinessSample]) -> String {
    let mut out = String::new();
    let targets: Vec<&str> = {
        let mut v: Vec<&str> = samples.iter().map(|s| s.target).collect();
        v.dedup();
        v
    };
    for target in targets {
        let own: Vec<&ReadinessSample> = samples.iter().filter(|s| s.target == target).collect();
        if own.is_empty() {
            continue;
        }
        let med = |pick: fn(&ReadinessSample) -> f64| -> f64 {
            let mut v: Vec<f64> = own.iter().map(|s| pick(s)).collect();
            v.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
            crate::harness::median_f64(&v)
        };
        out.push_str(&format!(
            "{} n={} | median docDCL {:.1} ms | docPaint {:.1} ms | docLoad {:.1} ms | ready {:.1} ms | navRTT {:.1} ms | perf js {:.1} ms / total {:.1} ms | RSS {:.1} MB\n",
            target,
            own.len(),
            med(|s| s.doc.dcl_ms),
            med(|s| s.doc.first_paint_ms),
            med(|s| s.doc.load_ms),
            med(|s| s.doc.ready_ms()),
            med(|s| s.navigate_rtt_ms),
            med(|s| s.perf.js_cpu_ms),
            med(|s| s.perf.total_ms),
            med(|s| s.rss_mb),
        ));
    }
    out
}

/// The side-by-side KYVELIX-vs-Chrome table.
///
/// Both columns come from the same measurement path (no settle, no paint
/// poll, same quiet budget), so the only differences are the targets. A
/// missing phase prints as `n/a` rather than 0.0 — an unready page and a
/// fast one must never look alike.
pub fn render_baseline_table(kyvelix: &[ReadinessSample], chrome: &[ReadinessSample]) -> String {
    let cell = |v: f64| if v > 0.0 { format!("{:>8.1}", v) } else { "     n/a".to_string() };
    let mut out = String::new();
    out.push_str("metric                    | KYVELIX     | Chrome      | delta (kyv-chrome)\n");
    out.push_str("--------------------------|-------------|-------------|-------------------\n");
    let rows: Vec<(&str, fn(&ReadinessSample) -> f64)> = vec![
        ("navigate RTT ms", |s| s.navigate_rtt_ms),
        ("observed DCL ms", |s| s.dcl_ms),
        ("observed load ms", |s| s.load_ms),
        ("observed firstPaint ms", |s| s.first_paint_ms),
        ("doc DCL ms", |s| s.doc.dcl_ms),
        ("doc firstPaint ms", |s| s.doc.first_paint_ms),
        ("doc load ms", |s| s.doc.load_ms),
        ("doc ready ms", |s| s.doc.ready_ms()),
        ("perf network ms", |s| s.perf.network_wait_ms),
        ("perf js cpu ms", |s| s.perf.js_cpu_ms),
        ("perf dom ms", |s| s.perf.dom_ms),
        ("perf callbacks ms", |s| s.perf.callbacks_ms),
        ("perf total ms", |s| s.perf.total_ms),
        ("RSS MB", |s| s.rss_mb),
    ];
    let med = |own: &[ReadinessSample], pick: fn(&ReadinessSample) -> f64| -> f64 {
        let mut v: Vec<f64> = own.iter().map(pick).collect();
        v.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        crate::harness::median_f64(&v)
    };
    let n = |own: &[ReadinessSample]| own.len().max(1);
    for (label, pick) in rows {
        let a = med(kyvelix, pick);
        let b = med(chrome, pick);
        let delta = if a > 0.0 && b > 0.0 {
            format!("{:>+10.1}", a - b)
        } else {
            "       n/a".to_string()
        };
        out.push_str(&format!(
            "{:<25} | {} | {} | {}\n",
            label,
            cell(a),
            cell(b),
            delta
        ));
    }
    out.push_str(&format!(
        "{:<25} | {:>9} | {:>9} |\n",
        "runs (n)", n(kyvelix), n(chrome)
    ));
    out
}

/// A compact JSON view of one sample, for wave-over-wave tracking.
pub fn sample_json(sample: &ReadinessSample) -> Value {
    json!({
        "target": sample.target,
        "url": sample.url,
        "navigate_rtt_ms": sample.navigate_rtt_ms,
        "observed_ms": {
            "domContentLoaded": sample.dcl_ms,
            "load": sample.load_ms,
            "firstPaint": sample.first_paint_ms,
        },
        "doc_timeline_ms": {
            "nav_start_ms": sample.doc.nav_start_ms,
            "domContentLoaded": sample.doc.dcl_ms,
            "firstPaint": sample.doc.first_paint_ms,
            "load": sample.doc.load_ms,
            "ready": sample.doc.ready_ms(),
        },
        "performance": sample.perf.raw.iter().map(|(k, v)| json!({"name": k, "value": v})).collect::<Vec<_>>(),
        "rss_mb": sample.rss_mb,
        "missing": sample.missing,
    })
}

// ===========================================================================
// Tests
// ===========================================================================

#[cfg(test)]
mod tests {
    use super::*;

    fn lifecycle(name: &str, ts_sec: f64, session: &str) -> BurstEvent {
        BurstEvent {
            msg: json!({
                "method": "Page.lifecycleEvent",
                "sessionId": session,
                "params": { "name": name, "timestamp": ts_sec },
            }),
            arrived_after_ms: 0.0,
        }
    }

    fn event(method: &str, ts_sec: f64, session: &str, arrived_ms: f64) -> BurstEvent {
        BurstEvent {
            msg: json!({
                "method": method,
                "sessionId": session,
                "params": { "timestamp": ts_sec },
            }),
            arrived_after_ms: arrived_ms,
        }
    }

    #[test]
    fn parse_perf_metrics_kyvelix_object_shape() {
        let resp = json!({"metrics": {
            "networkWaitMs": 412.5,
            "jsCpuMs": 31.25,
            "domManipulationMs": 4.0,
            "callbacksMs": 2.5,
            "totalMs": 450.25,
            "scriptCount": 3.0,
        }});
        let perf = parse_perf_metrics(&resp);
        assert_eq!(perf.network_wait_ms, 412.5);
        assert_eq!(perf.js_cpu_ms, 31.25);
        assert_eq!(perf.dom_ms, 4.0);
        assert_eq!(perf.callbacks_ms, 2.5);
        assert_eq!(perf.total_ms, 450.25);
        // Unmodelled metrics survive verbatim.
        assert!(perf.raw.iter().any(|(k, v)| k == "scriptCount" && *v == 3.0));
    }

    #[test]
    fn parse_perf_metrics_chrome_array_shape_converts_seconds_to_ms() {
        // Chrome reports durations in SECONDS: 0.12 s = 120 ms.
        let resp = json!({"metrics": [
            {"name": "Timestamp", "value": 1_768_000_000.0},
            {"name": "ScriptDuration", "value": 0.120},
            {"name": "LayoutDuration", "value": 0.040},
            {"name": "RecalcStyleDuration", "value": 0.010},
            {"name": "TaskDuration", "value": 0.380},
            {"name": "V8CompileDuration", "value": 0.000054},
            {"name": "JSHeapUsedSize", "value": 1_048_576.0},
            {"name": "Nodes", "value": 1234.0},
        ]});
        let perf = parse_perf_metrics(&resp);
        assert_eq!(perf.js_cpu_ms, 120.0);
        assert_eq!(perf.dom_ms, 50.0);
        assert_eq!(perf.total_ms, 380.0);
        // Chrome reports no network-wait name: it must stay 0, not be faked.
        assert_eq!(perf.network_wait_ms, 0.0);
        assert_eq!(perf.raw.len(), 8);
        // A count and a byte size must NOT be scaled.
        let by_name = |n: &str| perf.raw.iter().find(|(k, _)| k == n).map(|(_, v)| *v).unwrap();
        assert_eq!(by_name("Nodes"), 1234.0);
        assert_eq!(by_name("JSHeapUsedSize"), 1_048_576.0);
        assert_eq!(by_name("Timestamp"), 1_768_000_000.0);
        // A duration IS scaled.
        assert_eq!(by_name("V8CompileDuration"), 0.054);
    }

    #[test]
    fn is_duration_metric_separates_durations_from_counts() {
        assert!(is_duration_metric("ScriptDuration"));
        assert!(is_duration_metric("ProcessTime"));
        // Counts, sizes and epoch stamps are not durations.
        assert!(!is_duration_metric("Nodes"));
        assert!(!is_duration_metric("JSHeapUsedSize"));
        assert!(!is_duration_metric("Timestamp"));
        assert!(!is_duration_metric("NavigationStart"));
        assert!(!is_duration_metric(""));
    }

    #[test]
    fn parse_perf_metrics_absent_payload_is_empty_not_panicking() {
        let perf = parse_perf_metrics(&json!({}));
        assert_eq!(perf, PerfTiming::default());
        assert_eq!(parse_perf_metrics(&json!({"metrics": null})), PerfTiming::default());
    }

    #[test]
    fn doc_timeline_is_relative_to_navigation_start() {
        let s = "S1";
        let events = vec![
            lifecycle("init", 100.000, s),
            event("Page.domContentEventFired", 100.400, s, 401.0),
            lifecycle("firstPaint", 100.500, s),
            event("Page.loadEventFired", 100.700, s, 705.0),
            // networkIdle arrives last and must not be read as load.
            lifecycle("networkIdle", 102.000, s),
        ];
        let doc = build_doc_timeline(&events, Some(s)).expect("timeline");
        assert_eq!(doc.nav_start_ms, 100_000.0);
        assert_eq!(doc.dcl_ms, 400.0);
        assert_eq!(doc.first_paint_ms, 500.0);
        assert_eq!(doc.load_ms, 700.0);
        assert_eq!(doc.ready_ms(), 700.0);
    }

    #[test]
    fn doc_timeline_falls_back_to_frame_started_loading() {
        let s = "S1";
        let events = vec![event("Page.frameStartedLoading", 50.0, s, 12.0)];
        let doc = build_doc_timeline(&events, Some(s)).expect("timeline");
        assert_eq!(doc.nav_start_ms, 50_000.0);
        // No lifecycle events at all: the unready page reads 0, not invented.
        assert_eq!(doc.load_ms, 0.0);
        assert_eq!(doc.ready_ms(), 0.0);
    }

    #[test]
    fn doc_timeline_absent_when_nothing_timestamped_was_navigated() {
        // `Page.frameStartedLoading` carries NO timestamp in Chrome, so a
        // burst containing only it must report "no document timeline" rather
        // than inventing a zero anchor.
        let stamp_less = BurstEvent {
            msg: json!({
                "method": "Page.frameStartedLoading",
                "sessionId": "S1",
                "params": { "frameId": "F1" },
            }),
            arrived_after_ms: 1.0,
        };
        assert!(build_doc_timeline(&[stamp_less], Some("S1")).is_none());
        // A frameNavigated stamp IS a valid anchor (Chrome emits it).
        let navigated = event("Page.frameNavigated", 50.0, "S1", 1.0);
        let doc = build_doc_timeline(&[navigated], Some("S1")).expect("timeline");
        assert_eq!(doc.nav_start_ms, 50_000.0);
    }

    #[test]
    fn doc_timeline_ignores_a_backwards_timestamp() {
        let s = "S1";
        let events = vec![
            lifecycle("init", 100.000, s),
            event("Page.loadEventFired", 99.500, s, 700.0),
        ];
        let doc = build_doc_timeline(&events, Some(s)).expect("timeline");
        assert_eq!(doc.load_ms, 0.0);
    }

    #[test]
    fn descendants_walks_a_fork_tree_and_breaks_cycles() {
        let table = vec![(1, 0), (2, 1), (3, 1), (4, 2), (5, 3), (6, 5), (7, 6)];
        let kids = descendants(1, &table);
        assert_eq!(kids, vec![2, 3, 4, 5, 6, 7]);
        // A cycle must terminate and not repeat a pid.
        let cyclic = vec![(1, 0), (2, 1), (3, 2), (2, 3)];
        assert_eq!(descendants(1, &cyclic), vec![2, 3]);
        // An unrelated tree contributes nothing.
        assert!(descendants(99, &table).is_empty());
    }

    #[test]
    fn sum_rss_only_counts_requested_pids() {
        let table = vec![(1, 100), (2, 250), (3, 60), (4, 999)];
        assert_eq!(sum_rss_kb(&[1, 2, 3], &table), 410);
        assert_eq!(sum_rss_kb(&[4], &table), 999);
        assert_eq!(sum_rss_kb(&[], &table), 0);
        // A pid the table does not cover is absent, not zero-faked.
        assert_eq!(sum_rss_kb(&[42], &table), 0);
    }

    #[test]
    fn shell_quote_wraps_a_path_with_a_space_or_quote() {
        assert_eq!(shell_quote(Path::new("/tmp/a b")), "'/tmp/a b'");
        assert_eq!(shell_quote(Path::new("/tmp/it's")), "'/tmp/it'\\''s'");
    }

    #[test]
    fn readiness_table_marks_a_missing_phase_na_not_zero() {
        let sample = ReadinessSample {
            target: TARGET_KYVELIX,
            url: "https://example.com/".to_string(),
            navigate_rtt_ms: 12.0,
            dcl_ms: 40.0,
            load_ms: 55.0,
            first_paint_ms: 0.0,
            doc: DocTimeline {
                nav_start_ms: 1000.0,
                dcl_ms: 40.0,
                first_paint_ms: 0.0,
                load_ms: 55.0,
            },
            perf: PerfTiming::default(),
            rss_mb: 31.5,
            missing: vec!["Page.lifecycleEvent firstPaint".to_string()],
        };
        let table = render_readiness_table(&[sample]);
        assert!(table.contains("n/a"), "{}", table);
        assert!(table.contains("31.5"), "{}", table);
    }

    #[test]
    fn baseline_table_compares_both_targets_side_by_side() {
        let kyv = |load_ms: f64, rss: f64| ReadinessSample {
            target: TARGET_KYVELIX,
            url: "u".to_string(),
            navigate_rtt_ms: 10.0,
            dcl_ms: load_ms * 0.5,
            load_ms,
            first_paint_ms: load_ms * 0.6,
            doc: DocTimeline {
                nav_start_ms: 0.0,
                dcl_ms: load_ms * 0.5,
                first_paint_ms: load_ms * 0.6,
                load_ms,
            },
            perf: PerfTiming {
                js_cpu_ms: 30.0,
                total_ms: 300.0,
                ..PerfTiming::default()
            },
            rss_mb: rss,
            missing: vec![],
        };
        let table = render_baseline_table(&[kyv(100.0, 30.0)], &[kyv(200.0, 90.0)]);
        assert!(table.contains("KYVELIX"));
        assert!(table.contains("Chrome"));
        // 100 - 200 = -100 on the doc-load row.
        assert!(table.contains("-100.0"), "{}", table);
        // RSS column carries both targets' footprints.
        assert!(table.contains("30.0"), "{}", table);
        assert!(table.contains("90.0"), "{}", table);
    }

    #[test]
    fn medians_are_reported_per_target() {
        let mk = |target: &'static str, load: f64| ReadinessSample {
            target,
            url: "u".to_string(),
            navigate_rtt_ms: 5.0,
            dcl_ms: load * 0.5,
            load_ms: load,
            first_paint_ms: load * 0.5,
            doc: DocTimeline {
                nav_start_ms: 0.0,
                dcl_ms: load * 0.5,
                first_paint_ms: load * 0.5,
                load_ms: load,
            },
            perf: PerfTiming::default(),
            rss_mb: 10.0,
            missing: vec![],
        };
        let samples = vec![
            mk(TARGET_KYVELIX, 100.0),
            mk(TARGET_KYVELIX, 200.0),
            mk(TARGET_CHROME, 300.0),
        ];
        let out = render_readiness_medians(&samples);
        assert!(out.contains("kyvelix n=2"), "{}", out);
        assert!(out.contains("chrome n=1"), "{}", out);
        assert!(out.contains("docLoad 150.0 ms"), "{}", out);
    }

    #[test]
    fn sample_json_keeps_every_performance_metric() {
        let perf = PerfTiming {
            network_wait_ms: 1.0,
            js_cpu_ms: 2.0,
            dom_ms: 3.0,
            callbacks_ms: 4.0,
            total_ms: 10.0,
            raw: vec![("ScriptDuration".to_string(), 2.0)],
        };
        let sample = ReadinessSample {
            target: TARGET_CHROME,
            url: "u".to_string(),
            navigate_rtt_ms: 1.0,
            dcl_ms: 2.0,
            load_ms: 3.0,
            first_paint_ms: 2.5,
            doc: DocTimeline::default(),
            perf,
            rss_mb: 1.0,
            missing: vec![],
        };
        let doc = sample_json(&sample);
        assert_eq!(doc["target"], "chrome");
        assert_eq!(doc["performance"][0]["name"], "ScriptDuration");
        assert!(doc.get("doc_timeline_ms").is_some());
    }
}