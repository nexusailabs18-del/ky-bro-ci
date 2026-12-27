//! harness — shared final-verification machinery for the testkit soak driver
//! (`kyvelix-soak`) and the gate runner (`kyvelix-gate-runner`).
//!
//! Both binaries need the same three things, and both previously would have
//! grown their own copy of each:
//!
//! 1. **Engine spawn + readiness** ([`spawn_engine`]) — the exact
//!    `engine_exec_command` line every other testkit runner uses (shared
//!    vlimit guard, WPT_ENGINE_BIN pin / fallback resolution happens in the
//!    caller), a bounded stderr tail so a dead engine is diagnosable, and the
//!    "DevTools listening on ws://…" handshake with a hard deadline.
//! 2. **A minimal id-matched CDP client** ([`CdpClient`]) — `call()` sends a
//!    command and skips interleaved events until the id-matched response
//!    arrives (the engine emits `Target.attachedToTarget`,
//!    `Runtime.executionContextCreated`, … floods on every attach), plus
//!    `wait_for_event()` for the event half of a navigation. Every read is
//!    bounded per-read AND in total, because an event flood defeats per-read
//!    timeouts alone (the same lesson as `wpt.rs`).
//! 3. **Engine RSS sampling** ([`read_rss_sample`]) — total RSS from
//!    `/proc/<pid>/smaps_rollup` (falling back to `VmRSS` in `/proc/<pid>/status`)
//!    plus the `VmHWM` high-water mark, with the parsers kept pure so they
//!    unit-test against synthetic `/proc` text.
//!
//! The soak's pure logic (mixed corpus construction, per-tab table rendering,
//! marginal per-tab attribution, the ≤2 GB budget verdict) also lives here so
//! it is unit-tested without an engine; the binaries stay thin orchestration.

use std::fs;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use futures::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::time::timeout;
use tungstenite::protocol::Message;
use tungstenite::client::IntoClientRequest;

use crate::engine_resolve::{engine_exec_command, engine_vlimit_kb};

/// CDP message stream type shared by every testkit runner (plain `ws://` to
/// 127.0.0.1, so `MaybeTlsStream` always resolves to the plain variant).
pub type WsStream =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// How long the engine gets to print "DevTools listening on" after spawn.
/// Cold start is ~2 ms (M1 verified); 30 s leaves room for a loaded host.
pub const ENGINE_STARTUP_TIMEOUT: Duration = Duration::from_secs(30);

/// KYVELIX-W301A: cap on the captured `[boot]`/`[perf]`/`[net]` line vector
/// (oldest dropped first). A 100-subresource page emits a few hundred
/// `[net]` lines, so 16 Ki lines never truncates a real run while still
/// bounding memory if an engine ever spins.
pub const PERF_LINE_CAP: usize = 16_384;

/// Per-send CDP timeout — a wedged engine fails fast instead of hanging.
pub const CDP_SEND_TIMEOUT_MS: u64 = 10_000;

/// Per-read CDP timeout — the engine answers RTT p99 ≤1.5 ms; 30 s is a
/// deliberately generous leash for a page holding the JS lane.
pub const CDP_READ_TIMEOUT_MS: u64 = 30_000;

/// Total (send + all reads) budget for ONE command, so an event flood cannot
/// string per-read timeouts along forever.
pub const CDP_TOTAL_TIMEOUT_MS: u64 = 120_000;

/// Default engine CDP port for the soak driver (distinct from the WPT
/// runner's 9443 and the bench gate's 9333 so a concurrent runner cannot
/// collide). Overridable with `--port`.
pub const DEFAULT_SOAK_CDP_PORT: u16 = 9555;

/// Default fixture-server port for the soak driver's vendored-WPT corpus.
/// `WptServer::start_on_port` also binds port+1 for the wptserve "second http
/// port" behaviour, so keep clear of the WPT runner's 9444/9445 pair.
pub const DEFAULT_SOAK_FIXTURE_PORT: u16 = 9556;

// ===========================================================================
// Engine spawn
// ===========================================================================

/// Spawn the engine and wait for its DevTools WebSocket URL.
///
/// Thin alias for [`EngineProcess::spawn`] so call sites read as
/// `spawn_engine(bin, port, &[])`.
pub fn spawn_engine(binary: &str, port: u16, extra_args: &[&str]) -> Result<EngineProcess> {
    EngineProcess::spawn(binary, port, extra_args)
}

/// A spawned engine process plus its readiness handshake results.
///
/// `Drop` kills the child (and reaps it), so an early return or panic in a
/// driver cannot orphan an engine holding the CDP port.
/// KYVELIX-W464A: where the engine's stderr goes. `Pipe` is the historical
/// harness reader thread (bounded tail + perf capture); `Null` discards it
/// (cheapest); `File` redirects the child's fd straight to a file (no harness
/// reader thread, but real kernel write cost) for precise eprintln cost
/// attribution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StderrMode {
    Pipe,
    Null,
    File(std::path::PathBuf),
}

pub struct EngineProcess {
    child: Child,
    /// The `ws://…/devtools/browser/<id>` URL from the startup banner.
    pub ws_url: String,
    /// OS pid of the engine — the process `/proc/<pid>/smaps_rollup` sampling
    /// and any `ss -ltnp`-based kill must name.
    pub pid: u32,
    /// Bounded (last 8 KiB) engine stderr tail, appended by a reader thread.
    pub stderr_tail: Arc<Mutex<String>>,
    /// UNIX-epoch microseconds stamped immediately BEFORE the spawn syscall,
    /// so a caller can subtract it from the engine's own
    /// `[boot] main_entry … @<epoch_us>` mark (KYVELIX-W277A boot profile) and
    /// measure the process-spawn → main-entry gap (bash wrapper + exec +
    /// dynamic linking) that no in-process clock can see.
    pub spawn_epoch_us: u64,
    /// KYVELIX-W301A: every engine stderr line whose prefix is `[boot] `,
    /// `[perf] ` or `[net] `, in arrival order (bounded). The raw
    /// `stderr_tail` keeps only the last 8 KiB, which a chatty page's `[net]`
    /// output rolls the early boot marks out of — the overhead attribution
    /// needs all three streams intact for the whole run.
    perf_lines: Arc<Mutex<Vec<String>>>,
    /// KYVELIX-W464A: total stderr lines/bytes observed by the harness reader
    /// (Pipe mode only; File mode is counted by the caller from the file).
    stderr_lines: Arc<AtomicU64>,
    stderr_bytes: Arc<AtomicU64>,
    /// KYVELIX-W464A: file path when spawned with StderrMode::File.
    stderr_file: Option<std::path::PathBuf>,
}

impl EngineProcess {
    /// Spawn `<binary> --remote-debugging-port <port> [extra_args…]` under the
    /// shared `engine_exec_command` line (so the vlimit guard is identical to
    /// every other runner) and wait for the DevTools WebSocket URL.
    ///
    /// `extra_args` are appended verbatim (e.g. `--profile chrome131-win11`
    /// for the fp gate).
    pub fn spawn(binary: &str, port: u16, extra_args: &[&str]) -> Result<Self> {
        Self::spawn_with_env(binary, port, extra_args, &[], &[])
    }

    /// KYVELIX-W405A: spawn with explicit per-run environment overrides.
    /// `envs` are set on the child, `unset` are removed (so a mode that wants
    /// the default behaviour is immune to variables inherited from the parent
    /// shell). Everything else is identical to [`EngineProcess::spawn`].
    pub fn spawn_with_env(
        binary: &str,
        port: u16,
        extra_args: &[&str],
        envs: &[(&str, &str)],
        unset: &[&str],
    ) -> Result<Self> {
        Self::spawn_inner(binary, port, extra_args, envs, unset, StderrMode::Pipe)
    }

    /// KYVELIX-W458A: like [`EngineProcess::spawn_with_env`] but discards the
    /// engine's stderr (Stdio::null) instead of piping it through the harness
    /// reader thread. Used to quantify the cost of hot-path debug `eprintln!`
    /// lines and the harness stderr reader under concurrent tabs.
    pub fn spawn_with_env_stderr_null(
        binary: &str,
        port: u16,
        extra_args: &[&str],
        envs: &[(&str, &str)],
        unset: &[&str],
    ) -> Result<Self> {
        Self::spawn_with_env_stderr_mode(binary, port, extra_args, envs, unset, StderrMode::Null)
    }

    /// KYVELIX-W464A: spawn with stderr redirected to a file (no harness
    /// reader thread; the child writes directly to the fd).
    pub fn spawn_with_env_stderr_file(
        binary: &str,
        port: u16,
        extra_args: &[&str],
        envs: &[(&str, &str)],
        unset: &[&str],
        path: &std::path::Path,
    ) -> Result<Self> {
        Self::spawn_with_env_stderr_mode(
            binary,
            port,
            extra_args,
            envs,
            unset,
            StderrMode::File(path.to_path_buf()),
        )
    }

    pub fn spawn_with_env_stderr_mode(
        binary: &str,
        port: u16,
        extra_args: &[&str],
        envs: &[(&str, &str)],
        unset: &[&str],
        mode: StderrMode,
    ) -> Result<Self> {
        Self::spawn_inner(binary, port, extra_args, envs, unset, mode)
    }

    fn spawn_inner(
        binary: &str,
        port: u16,
        extra_args: &[&str],
        envs: &[(&str, &str)],
        unset: &[&str],
        stderr_mode: StderrMode,
    ) -> Result<Self> {
        let mut line = engine_exec_command(binary, port, engine_vlimit_kb());
        for arg in extra_args {
            line.push(' ');
            line.push_str(arg);
        }
        // Stamped before the spawn syscall so the engine's first boot mark can
        // be placed on the harness's own timeline (see `spawn_epoch_us`).
        let spawn_epoch_us = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_micros() as u64)
            .unwrap_or(0);
        let mut cmd = Command::new("bash");
        cmd.arg("-c").arg(&line).stdout(Stdio::piped());
        let stderr_file = match &stderr_mode {
            StderrMode::File(p) => Some(p.clone()),
            _ => None,
        };
        match &stderr_mode {
            StderrMode::Null => {
                cmd.stderr(Stdio::null());
            }
            StderrMode::Pipe => {
                cmd.stderr(Stdio::piped());
            }
            StderrMode::File(p) => {
                let f = fs::File::create(p)
                    .with_context(|| format!("create stderr file {}", p.display()))?;
                cmd.stderr(Stdio::from(f));
            }
        }
        for (k, v) in envs {
            cmd.env(k, v);
        }
        for k in unset {
            cmd.env_remove(k);
        }
        let mut child = crate::port_guard::spawn_engine_in_group(&mut cmd)
            .with_context(|| format!("Failed to spawn kyvelix binary: {}", binary))?;
        let pid = child.id();
        // KYVELIX-WKA62: the child is its own group leader, so its PGID == PID
        // and `kill()` can reap the whole tree deterministically — a grandchild
        // left behind by a `bash` that never reached `exec` cannot leak and
        // hold the CDP port.

        // Bounded stderr tail: a dead engine takes the CDP socket with it,
        // and "connection reset" alone never says why (the vlimit abort
        // message lives here).
        let stderr_tail: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
        // KYVELIX-W301A: the filtered boot/perf/net capture (see the field
        // doc). Bounded at 16 Ki lines — a 100-subresource page emits a few
        // hundred `[net]` lines, so this never truncates a real run.
        let perf_lines: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let stderr_lines: Arc<AtomicU64> = Arc::new(AtomicU64::new(0));
        let stderr_bytes: Arc<AtomicU64> = Arc::new(AtomicU64::new(0));
        if let Some(stderr) = child.stderr.take() {
            let lines_sink = stderr_lines.clone();
            let bytes_sink = stderr_bytes.clone();
            let sink = stderr_tail.clone();
            let perf_sink = perf_lines.clone();
            let log_path = std::env::var("WPT_ENGINE_LOG").ok();
            std::thread::spawn(move || {
                use std::io::Read;
                let mut sr = stderr;
                let mut buf = [0u8; 4096];
                // Line carry: a read can split a line, and a `[perf]` mark cut
                // in half must not be captured as garbage.
                let mut carry = String::new();
                loop {
                    match sr.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            bytes_sink.fetch_add(n as u64, Ordering::Relaxed);
                            let chunk = String::from_utf8_lossy(&buf[..n]).into_owned();
                            if let Some(p) = &log_path {
                                use std::io::Write;
                                if let Ok(mut f) = std::fs::OpenOptions::new()
                                    .create(true)
                                    .append(true)
                                    .open(p)
                                {
                                    let _ = f.write_all(chunk.as_bytes());
                                }
                            }
                            carry.push_str(&chunk);
                            // Drain every complete line out of the carry.
                            while let Some(nl) = carry.find('\n') {
                                lines_sink.fetch_add(1, Ordering::Relaxed);
                                let line: String = carry.drain(..=nl).collect();
                                let trimmed = line.trim_end_matches(['\r', '\n']);
                                if trimmed.starts_with("[boot] ")
                                    || trimmed.starts_with("[perf] ")
                                    || trimmed.starts_with("[net] ")
                                {
                                    let mut g = match perf_sink.lock() {
                                        Ok(g) => g,
                                        Err(p) => p.into_inner(),
                                    };
                                    if g.len() >= PERF_LINE_CAP {
                                        g.remove(0);
                                    }
                                    g.push(trimmed.to_string());
                                }
                            }
                            let mut g = match sink.lock() {
                                Ok(g) => g,
                                Err(p) => p.into_inner(),
                            };
                            g.push_str(&chunk);
                            if g.len() > 8192 {
                                let cut = g.len() - 8192;
                                let _ = g.drain(..cut);
                            }
                        }
                        Err(_) => break,
                    }
                }
                // EOF: flush a trailing line that never got its newline.
                if !carry.trim().is_empty() {
                    let trimmed = carry.trim();
                    if trimmed.starts_with("[boot] ")
                        || trimmed.starts_with("[perf] ")
                        || trimmed.starts_with("[net] ")
                    {
                        let mut g = match perf_sink.lock() {
                            Ok(g) => g,
                            Err(p) => p.into_inner(),
                        };
                        if g.len() >= PERF_LINE_CAP {
                            g.remove(0);
                        }
                        g.push(trimmed.to_string());
                    }
                }
            });
        }

        // Stdout on a helper thread so the readiness wait has a hard deadline
        // even when the engine prints nothing.
        let stdout = child.stdout.take().context("engine stdout not piped")?;
        let (tx, rx) = std::sync::mpsc::channel::<std::io::Result<String>>();
        std::thread::spawn(move || {
            use std::io::BufRead;
            for line in std::io::BufReader::new(stdout).lines() {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });

        let deadline = Instant::now() + ENGINE_STARTUP_TIMEOUT;
        let ws_url = loop {
            let remaining = match deadline.checked_duration_since(Instant::now()) {
                Some(r) => r,
                None => {
                    // KYVELIX-WKA62: deterministic group reap (PGID == PID).
                    crate::port_guard::reap_engine(&mut child, Some(pid as i32));
                    anyhow::bail!(
                        "timeout ({:?}) waiting for the engine to become CDP-ready on port {}",
                        ENGINE_STARTUP_TIMEOUT,
                        port
                    );
                }
            };
            match rx.recv_timeout(remaining) {
                Ok(Ok(line)) => {
                    if line.contains("DevTools listening on") {
                        if let Some(idx) = line.find("ws://") {
                            break line[idx..].trim().to_string();
                        }
                    }
                }
                Ok(Err(e)) => {
                    // KYVELIX-WKA62: deterministic group reap (PGID == PID).
                    crate::port_guard::reap_engine(&mut child, Some(pid as i32));
                    anyhow::bail!("failed reading engine stdout: {}", e);
                }
                Err(_) => {
                    // KYVELIX-WKA62: deterministic group reap (PGID == PID).
                    crate::port_guard::reap_engine(&mut child, Some(pid as i32));
                    anyhow::bail!(
                        "timeout ({:?}) waiting for the engine to become CDP-ready on port {}",
                        ENGINE_STARTUP_TIMEOUT,
                        port
                    );
                }
            }
        };

        Ok(Self {
            child,
            ws_url,
            pid,
            stderr_tail,
            spawn_epoch_us,
            perf_lines,
            stderr_lines,
            stderr_bytes,
            stderr_file,
        })
    }

    /// The bounded stderr tail (empty when the engine stayed quiet).
    pub fn stderr_tail(&self) -> String {
        match self.stderr_tail.lock() {
            Ok(g) => g.clone(),
            Err(p) => p.into_inner().clone(),
        }
    }

    /// KYVELIX-W301A: the captured `[boot] ` / `[perf] ` / `[net] ` engine
    /// lines in arrival order (empty when the engine printed none, e.g. the
    /// profiling env vars were not set).
    pub fn perf_lines(&self) -> Vec<String> {
        match self.perf_lines.lock() {
            Ok(g) => g.clone(),
            Err(p) => p.into_inner().clone(),
        }
    }

    /// KYVELIX-W464A: total stderr lines/bytes counted by the harness reader
    /// (Pipe mode; 0 for Null/File).
    pub fn stderr_line_count(&self) -> u64 {
        self.stderr_lines.load(Ordering::Relaxed)
    }
    pub fn stderr_byte_count(&self) -> u64 {
        self.stderr_bytes.load(Ordering::Relaxed)
    }
    pub fn stderr_file_path(&self) -> Option<&std::path::Path> {
        self.stderr_file.as_deref()
    }

    /// Kill by exact pid and reap. Idempotent.
    ///
    /// KYVELIX-WKA62: kills the engine's process group by exact PGID (= the
    /// PID recorded at spawn) and `wait()`s on the PID, so no orphan can
    /// survive holding the CDP port.
    pub fn kill(&mut self) {
        crate::port_guard::reap_engine(&mut self.child, Some(self.pid as i32));
    }
}

impl Drop for EngineProcess {
    fn drop(&mut self) {
        self.kill();
    }
}

// ===========================================================================
// Minimal id-matched CDP client
// ===========================================================================

/// A single-connection CDP client: one WebSocket carries the browser-level
/// session plus every flattened per-target session (commands carry a
/// `sessionId` field). Responses are matched by `id`; interleaved events are
/// skipped.
pub struct CdpClient {
    sink: futures::stream::SplitSink<WsStream, Message>,
    stream: futures::stream::SplitStream<WsStream>,
    next_id: u64,
    /// KYVELIX-W458A: per-read and total command budgets (defaults are the
    /// module constants; a benchmark with 100 concurrent tabs can raise them
    /// so a serialized backend's queued response is not misread as a wedge).
    read_timeout_ms: u64,
    total_timeout_ms: u64,
    /// KYVELIX-W464A: optional harness-side CDP JSON serialization/parse
    /// accounting (enabled per benchmark; zero cost when disabled).
    json_stats_enabled: bool,
    json_serialize_ns: u64,
    json_parse_ns: u64,
    json_tx_bytes: u64,
    json_rx_bytes: u64,
    json_messages: u64,
}

/// KYVELIX-W464A: harness-side CDP JSON accounting.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CdpJsonStats {
    pub serialize_ns: u64,
    pub parse_ns: u64,
    pub tx_bytes: u64,
    pub rx_bytes: u64,
    pub messages: u64,
}

impl CdpJsonStats {
    pub fn serialize_ms(&self) -> f64 { self.serialize_ns as f64 / 1e6 }
    pub fn parse_ms(&self) -> f64 { self.parse_ns as f64 / 1e6 }
    pub fn total_ms(&self) -> f64 { (self.serialize_ns + self.parse_ns) as f64 / 1e6 }
    pub fn since(&self, earlier: &CdpJsonStats) -> CdpJsonStats {
        CdpJsonStats {
            serialize_ns: self.serialize_ns.saturating_sub(earlier.serialize_ns),
            parse_ns: self.parse_ns.saturating_sub(earlier.parse_ns),
            tx_bytes: self.tx_bytes.saturating_sub(earlier.tx_bytes),
            rx_bytes: self.rx_bytes.saturating_sub(earlier.rx_bytes),
            messages: self.messages.saturating_sub(earlier.messages),
        }
    }
}

impl CdpClient {
    /// Connect to the engine's browser-level WebSocket URL.
    pub async fn connect(ws_url: &str) -> Result<Self> {
        let request = ws_url.into_client_request()?;
        let (ws, _) = timeout(
            Duration::from_secs(10),
            tokio_tungstenite::connect_async(request),
        )
        .await
        .context("timeout connecting to the engine WebSocket")??;
        let (sink, stream) = ws.split();
        Ok(Self {
            sink,
            stream,
            next_id: 1,
            read_timeout_ms: CDP_READ_TIMEOUT_MS,
            total_timeout_ms: CDP_TOTAL_TIMEOUT_MS,
            json_stats_enabled: false,
            json_serialize_ns: 0,
            json_parse_ns: 0,
            json_tx_bytes: 0,
            json_rx_bytes: 0,
            json_messages: 0,
        })
    }

    /// KYVELIX-W458A: override the per-read and total command budgets.
    pub fn set_timeouts(&mut self, read: Duration, total: Duration) {
        self.read_timeout_ms = read.as_millis().max(1) as u64;
        self.total_timeout_ms = total.as_millis().max(1) as u64;
    }

    /// KYVELIX-W464A: enable/reset/read harness-side CDP JSON accounting.
    pub fn enable_json_stats(&mut self) {
        self.json_stats_enabled = true;
    }
    pub fn reset_json_stats(&mut self) {
        self.json_serialize_ns = 0;
        self.json_parse_ns = 0;
        self.json_tx_bytes = 0;
        self.json_rx_bytes = 0;
        self.json_messages = 0;
    }
    pub fn json_stats(&self) -> CdpJsonStats {
        CdpJsonStats {
            serialize_ns: self.json_serialize_ns,
            parse_ns: self.json_parse_ns,
            tx_bytes: self.json_tx_bytes,
            rx_bytes: self.json_rx_bytes,
            messages: self.json_messages,
        }
    }

    fn alloc_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    async fn send(&mut self, msg: &Value) -> Result<()> {
        let text = if self.json_stats_enabled {
            let t0 = Instant::now();
            let s = msg.to_string();
            self.json_serialize_ns += t0.elapsed().as_nanos() as u64;
            self.json_tx_bytes += s.len() as u64;
            self.json_messages += 1;
            s
        } else {
            msg.to_string()
        };
        timeout(
            Duration::from_millis(CDP_SEND_TIMEOUT_MS),
            self.sink.send(Message::Text(text)),
        )
        .await
        .context("timeout sending CDP message (engine wedged?)")?
        .context("error sending CDP message")?;
        Ok(())
    }

    /// Read the next Text frame as JSON. Ping/pong/binary frames carry no
    /// commands and are skipped in-place; `None` means the socket closed.
    async fn next_text(&mut self) -> Result<Option<Value>> {
        loop {
            match timeout(
                Duration::from_millis(self.read_timeout_ms),
                self.stream.next(),
            )
            .await
            {
                Ok(Some(Ok(Message::Text(text)))) => {
                    if self.json_stats_enabled {
                        let t0 = Instant::now();
                        let v: Value = serde_json::from_str(&text)?;
                        self.json_parse_ns += t0.elapsed().as_nanos() as u64;
                        self.json_rx_bytes += text.len() as u64;
                        return Ok(Some(v));
                    }
                    return Ok(Some(serde_json::from_str(&text)?));
                }
                Ok(Some(Ok(_))) => continue,
                Ok(Some(Err(e))) => {
                    return Err(anyhow::Error::new(e).context("CDP WebSocket read error"))
                }
                Ok(None) => return Ok(None),
                Err(_) => anyhow::bail!(
                    "timeout ({} ms) waiting for the next CDP message (engine wedged?)",
                    self.read_timeout_ms
                ),
            }
        }
    }

    /// Like [`CdpClient::next_text`], but gives up after `budget` instead of
    /// the full read timeout. `Ok(None)` means "nothing arrived within the
    /// budget" (the quiet window elapsed) — distinct from a socket error.
    async fn next_text_within(&mut self, budget: Duration) -> Result<Option<Value>> {
        loop {
            match timeout(budget, self.stream.next()).await {
                Ok(Some(Ok(Message::Text(text)))) => return Ok(Some(serde_json::from_str(&text)?)),
                Ok(Some(Ok(_))) => continue,
                Ok(Some(Err(e))) => {
                    return Err(anyhow::Error::new(e).context("CDP WebSocket read error"))
                }
                Ok(None) => return Ok(None),
                Err(_) => return Ok(None),
            }
        }
    }

    /// Send a CDP command and wait for its id-matched response, skipping
    /// interleaved events. `session` attaches the command to a flattened
    /// per-target session.
    pub async fn call(
        &mut self,
        method: &str,
        params: Value,
        session: Option<&str>,
    ) -> Result<Value> {
        let id = self.alloc_id();
        let mut msg = json!({ "id": id, "method": method, "params": params });
        if let Some(s) = session {
            msg["sessionId"] = json!(s);
        }
        self.send(&msg).await?;
        let deadline = Instant::now() + Duration::from_millis(self.total_timeout_ms);
        loop {
            if Instant::now() >= deadline {
                anyhow::bail!(
                    "total timeout ({} ms) waiting for the {} response (event flood?)",
                    self.total_timeout_ms,
                    method
                );
            }
            match self.next_text().await? {
                Some(v) => {
                    if v.get("id").and_then(|x| x.as_u64()) == Some(id) {
                        if let Some(err) = v.get("error") {
                            anyhow::bail!("CDP {} returned an error: {}", method, err);
                        }
                        return Ok(v.get("result").cloned().unwrap_or(json!({})));
                    }
                    // An event (or another session's traffic) — keep reading.
                }
                None => anyhow::bail!("WebSocket closed waiting for the {} response", method),
            }
        }
    }

    /// Wait for a named CDP *event* (no id), skipping everything else.
    /// Returns the event params. Used for `Page.domContentEventFired`.
    pub async fn wait_for_event(&mut self, method: &str, budget: Duration) -> Result<Value> {
        let deadline = Instant::now() + budget;
        loop {
            if Instant::now() >= deadline {
                anyhow::bail!("timeout ({:?}) waiting for the {} event", budget, method);
            }
            match self.next_text().await? {
                Some(v) => {
                    if v.get("method").and_then(|m| m.as_str()) == Some(method) {
                        return Ok(v.get("params").cloned().unwrap_or(json!({})));
                    }
                }
                None => anyhow::bail!("WebSocket closed waiting for the {} event", method),
            }
        }
    }

    /// Send a command and collect BOTH its id-matched response and the
    /// engine's trailing event burst, with per-event arrival offsets from
    /// the send.
    ///
    /// This engine delivers events only as the post-event tail of the
    /// command that produced them (there is no background event push, and
    /// `handle_with_events` clears events queued between commands), so a
    /// plain `call()` would silently discard the whole navigation
    /// lifecycle. The burst is read until either every method in `until`
    /// has arrived (early stop — the common case) or the `quiet` window
    /// elapses with no further frame (the fallback for a page whose
    /// terminal events never come).
    ///
    /// Arrival offsets are measured from the send, so a caller that stamps
    /// `Instant::now()` immediately before the call can place every phase
    /// on one timeline.
    pub async fn call_collecting_events(
        &mut self,
        method: &str,
        params: Value,
        session: Option<&str>,
        quiet: Duration,
        until: &[&str],
    ) -> Result<CallOutcome> {
        let sent = Instant::now();
        let id = self.alloc_id();
        let mut msg = json!({ "id": id, "method": method, "params": params });
        if let Some(s) = session {
            msg["sessionId"] = json!(s);
        }
        self.send(&msg).await?;
        let mut response: Option<Value> = None;
        // KYVELIX-W375A: stamp the response arrival when it is READ. The old
        // code stamped `sent.elapsed()` on return, which folded the trailing
        // quiet window (up to 250 ms when an `until` event never arrived)
        // into `Page.navigate`'s "RTT" and shifted every downstream phase.
        let mut response_after_ms: f64 = 0.0;
        let mut events: Vec<BurstEvent> = Vec::new();
        loop {
            if response.is_some() && burst_complete(&events, until) {
                break;
            }
            match self.next_text_within(quiet).await? {
                Some(v) => {
                    if v.get("id").and_then(|x| x.as_u64()) == Some(id) {
                        if let Some(err) = v.get("error") {
                            anyhow::bail!("CDP {} returned an error: {}", method, err);
                        }
                        response_after_ms = sent.elapsed().as_secs_f64() * 1000.0;
                        response = Some(v.get("result").cloned().unwrap_or(json!({})));
                        // The response is not part of the burst; keep reading
                        // for the trailing events.
                        continue;
                    }
                    events.push(BurstEvent {
                        msg: v,
                        arrived_after_ms: sent.elapsed().as_secs_f64() * 1000.0,
                    });
                }
                None => {
                    if response.is_none() {
                        anyhow::bail!(
                            "quiet window ({:?}) elapsed before the {} response arrived",
                            quiet,
                            method
                        );
                    }
                    break;
                }
            }
        }
        let response = response.context("command stream ended before the response")?;
        Ok(CallOutcome {
            response,
            response_after_ms,
            events,
        })
    }

    /// Like [`CdpClient::call_collecting_events`], but with DIFFERENT budgets
    /// for waiting for the id-matched response and for the trailing event
    /// burst. KYVELIX can hold a `Page.navigate` response until load (seconds),
    /// while a missing `loadEventFired` under concurrent tabs must not stall
    /// the caller for the whole navigation timeout: the response is already
    /// in hand and extraction can proceed. Chrome answers `Page.navigate`
    /// immediately and streams events, so an event-quiet window is enough.
    pub async fn call_collecting_events_split(
        &mut self,
        method: &str,
        params: Value,
        session: Option<&str>,
        response_timeout: Duration,
        event_quiet: Duration,
        until: &[&str],
    ) -> Result<CallOutcome> {
        let sent = Instant::now();
        let id = self.alloc_id();
        let mut msg = json!({ "id": id, "method": method, "params": params });
        if let Some(s) = session {
            msg["sessionId"] = json!(s);
        }
        self.send(&msg).await?;
        let mut response: Option<Value> = None;
        let mut response_after_ms: f64 = 0.0;
        let mut events: Vec<BurstEvent> = Vec::new();
        loop {
            if response.is_some() && burst_complete(&events, until) {
                break;
            }
            let budget = if response.is_some() {
                event_quiet
            } else {
                response_timeout
            };
            match self.next_text_within(budget).await? {
                Some(v) => {
                    if v.get("id").and_then(|x| x.as_u64()) == Some(id) {
                        if let Some(err) = v.get("error") {
                            anyhow::bail!("CDP {} returned an error: {}", method, err);
                        }
                        response_after_ms = sent.elapsed().as_secs_f64() * 1000.0;
                        response = Some(v.get("result").cloned().unwrap_or(json!({})));
                        continue;
                    }
                    events.push(BurstEvent {
                        msg: v,
                        arrived_after_ms: sent.elapsed().as_secs_f64() * 1000.0,
                    });
                }
                None => {
                    if response.is_none() {
                        anyhow::bail!(
                            "timeout ({:?}) waiting for the {} response",
                            response_timeout,
                            method
                        );
                    }
                    break;
                }
            }
        }
        let response = response.context("command stream ended before the response")?;
        Ok(CallOutcome {
            response,
            response_after_ms,
            events,
        })
    }
}

/// The result of [`CdpClient::call_collecting_events`]: the id-matched
/// response (with its arrival offset) plus the trailing event burst.
#[derive(Debug, Clone)]
pub struct CallOutcome {
    pub response: Value,
    /// Arrival offset of the id-matched response from the send (ms).
    pub response_after_ms: f64,
    /// The trailing event burst, in arrival order.
    pub events: Vec<BurstEvent>,
}

/// KYVELIX-W469A: navigate and wait for the page's load event. Works with
/// both the legacy blocking `Page.navigate` and the W468A non-blocking
/// (Chrome-semantics) navigation: the response arrives immediately and the
/// lifecycle events stream afterwards. `response_after_ms` is the navigate
/// RTT; the load event arrival is in `events` (see [`load_event_ms`]).
pub async fn navigate_wait_load(
    cdp: &mut CdpClient,
    session: &str,
    url: &str,
    timeout: Duration,
) -> Result<CallOutcome> {
    cdp.call_collecting_events(
        "Page.navigate",
        json!({ "url": url }),
        Some(session),
        timeout,
        &["Page.loadEventFired"],
    )
    .await
}

/// Arrival offset (ms from the navigate send) of `Page.loadEventFired`.
pub fn load_event_ms(outcome: &CallOutcome) -> Option<f64> {
    outcome
        .events
        .iter()
        .find(|e| e.method() == "Page.loadEventFired")
        .map(|e| e.arrived_after_ms)
}

// ===========================================================================
// Engine RSS sampling (/proc)
// ===========================================================================

/// One engine memory sample: current RSS and the kernel's high-water mark,
/// both in KiB.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RssSample {
    pub rss_kb: u64,
    pub hwm_kb: u64,
}

impl RssSample {
    pub fn rss_mb(&self) -> f64 {
        self.rss_kb as f64 / 1024.0
    }
    pub fn hwm_mb(&self) -> f64 {
        self.hwm_kb as f64 / 1024.0
    }
}

/// Parse the `Rss:` line out of `/proc/<pid>/smaps_rollup` (KiB).
///
/// Pure: unit-tested against synthetic rollup text. The rollup aggregates
/// every mapping of the process, so its `Rss:` is the whole-process RSS —
/// exactly the number the §12 "100 tabs ≤ 2 GB" budget applies to.
pub fn parse_smaps_rollup_rss_kb(text: &str) -> Option<u64> {
    for line in text.lines() {
        if let Some(rest) = line.trim().strip_prefix("Rss:") {
            let rest = rest.trim();
            let num = rest.strip_suffix("kB").unwrap_or(rest).trim();
            return num.parse::<u64>().ok();
        }
    }
    None
}

/// Parse a `VmRSS:` / `VmHWM:` style field out of `/proc/<pid>/status` (KiB).
pub fn parse_status_field_kb(text: &str, field: &str) -> Option<u64> {
    let prefix = format!("{}:", field);
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix(prefix.as_str()) {
            let rest = rest.trim();
            let num = rest.strip_suffix("kB").unwrap_or(rest).trim();
            return num.parse::<u64>().ok();
        }
    }
    None
}

/// Sample the engine's RSS (smaps_rollup, falling back to `VmRSS`) plus the
/// `VmHWM` high-water mark. `None` when the process is gone or unreadable.
pub fn read_rss_sample(pid: u32) -> Option<RssSample> {
    let rollup = fs::read_to_string(format!("/proc/{}/smaps_rollup", pid)).ok();
    let status = fs::read_to_string(format!("/proc/{}/status", pid)).ok();
    let rss_kb = rollup
        .as_deref()
        .and_then(parse_smaps_rollup_rss_kb)
        .or_else(|| status.as_deref().and_then(|s| parse_status_field_kb(s, "VmRSS")))?;
    let hwm_kb = status
        .as_deref()
        .and_then(|s| parse_status_field_kb(s, "VmHWM"))
        .unwrap_or(rss_kb);
    Some(RssSample { rss_kb, hwm_kb })
}

// ===========================================================================
// Engine CPU sampling (/proc/<pid>/stat)
// ===========================================================================

/// The kernel's USER_HZ: `/proc/<pid>/stat` reports `utime`/`stime` in ticks
/// of this many per second. USER_HZ is an ABI constant Linux pins at 100 on
/// every supported architecture (it is not a kernel config option), so the
/// sampler pins it here and the parser takes it as an argument.
pub const CLK_TCK_HZ: u64 = 100;

/// KYVELIX-W338A: the CPU tracer's sample interval. 500 µs resolves a 5–30 ms
/// commit window into 10–60 samples while costing well under 1 % of one core
/// (one tiny `/proc` read per tick). It is also the error bound of every
/// attributed CPU number: a delta is known only to have happened inside the
/// interval between two samples.
pub const CPU_SAMPLE_INTERVAL: Duration = Duration::from_micros(500);

/// KYVELIX-W338A: bound on the tracer series (oldest dropped first). A 4 s
/// real-site run at 500 µs is ~8 000 points (~256 KB); the bound only bites on
/// a pathological multi-minute page, where dropping the oldest samples honestly
/// turns the boot window into "unattributable" instead of growing without end.
pub const CPU_SERIES_CAP: usize = 262_144;

/// UNIX-epoch microseconds now (a vDSO clock read, ~20 ns).
pub fn epoch_us_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_micros() as u64)
        .unwrap_or(0)
}

/// One engine-process CPU read: user + system CPU time in milliseconds.
///
/// The engine is one process (the runner spawns `bash -c 'exec <engine>'`,
/// so the pid it holds IS the engine), so `utime + stime` is the whole
/// engine's CPU — Rust CDP/parse/layout time and JS-engine time together.
/// Separating the two needs the engine's own `[perf]` marks (see
/// [`OverheadBucket::JsEngineCpu`]); this measures what the process actually
/// burned.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct CpuSample {
    pub user_ms: f64,
    pub system_ms: f64,
}

impl CpuSample {
    pub fn total_ms(&self) -> f64 {
        self.user_ms + self.system_ms
    }

    /// `self - earlier`, saturating at zero: a pid reused by a different
    /// process can report a smaller counter, and negative CPU time is
    /// nonsense.
    pub fn since(&self, earlier: &CpuSample) -> CpuSample {
        CpuSample {
            user_ms: (self.user_ms - earlier.user_ms).max(0.0),
            system_ms: (self.system_ms - earlier.system_ms).max(0.0),
        }
    }
}

/// Parse `utime` (field 14) and `stime` (field 15) out of a
/// `/proc/<pid>/stat` text, converting ticks to ms at `clk_hz` Hz.
///
/// Field 2 (`comm`) is parenthesised and may itself contain spaces or
/// parentheses, so the line is split after the LAST `)`: everything before
/// it is the fixed fields 1–2, and every token after it is one field in
/// order (`fields[0]` is field 3, so field N is `fields[N - 3]`).
pub fn parse_stat_cpu_ms(text: &str, clk_hz: u64) -> Option<CpuSample> {
    let close = text.rfind(')')?;
    let fields: Vec<&str> = text[close + 1..].split_whitespace().collect();
    let utime = fields.get(11)?.parse::<u64>().ok()?;
    let stime = fields.get(12)?.parse::<u64>().ok()?;
    let to_ms = |ticks: u64| ticks as f64 * 1000.0 / clk_hz.max(1) as f64;
    Some(CpuSample {
        user_ms: to_ms(utime),
        system_ms: to_ms(stime),
    })
}

/// Read the engine's CPU counters from `/proc/<pid>/stat`. `None` when the
/// process is gone or the text is not parseable — never a guessed 0.
pub fn read_cpu_sample(pid: u32) -> Option<CpuSample> {
    let text = fs::read_to_string(format!("/proc/{}/stat", pid)).ok()?;
    parse_stat_cpu_ms(&text, CLK_TCK_HZ)
}

/// One tracer sample: the engine's cumulative CPU counters and the
/// UNIX-epoch µs they were read at.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CpuPoint {
    pub epoch_us: u64,
    pub cpu: CpuSample,
}

/// A background `/proc/<pid>/stat` sampler.
///
/// The harness is a single-threaded tokio runtime blocked on the engine's
/// CDP round trips, so the only way to see the engine's CPU INSIDE a window
/// (e.g. the document fetch vs the commit inside one `Page.navigate` RTT) is
/// a second thread reading the counters on its own clock. `Drop` stops the
/// thread, so an early return cannot leak a sampler.
pub struct CpuTracer {
    samples: Arc<Mutex<Vec<CpuPoint>>>,
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl CpuTracer {
    /// Start sampling `pid`'s CPU counters every `interval`. Only changes
    /// are recorded, so an idle engine produces nothing rather than a long
    /// run of identical points.
    pub fn start(pid: u32, interval: Duration) -> Self {
        let samples: Arc<Mutex<Vec<CpuPoint>>> = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let handle = {
            let samples = samples.clone();
            let stop = stop.clone();
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    let epoch_us = epoch_us_now();
                    // EVERY tick is recorded, not only the ticks where the
                    // counter moved: the attribution credits a window from the
                    // sample PAIRS that cover it, so an idle stretch with no
                    // samples in it would read as "unmeasurable" rather than
                    // the 0 ms of CPU it actually is.
                    if let Some(cpu) = read_cpu_sample(pid) {
                        let mut g = match samples.lock() {
                            Ok(g) => g,
                            Err(p) => p.into_inner(),
                        };
                        if g.len() >= CPU_SERIES_CAP {
                            g.remove(0);
                        }
                        g.push(CpuPoint { epoch_us, cpu });
                    }
                    std::thread::sleep(interval);
                }
            })
        };
        Self {
            samples,
            stop,
            handle: Some(handle),
        }
    }

    /// Stop sampling and return the series in arrival order. A process that
    /// died mid-run simply stops yielding samples: the caller sees the gap
    /// as windows whose CPU cannot be measured.
    pub fn stop(mut self) -> Vec<CpuPoint> {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
        let g = match self.samples.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        g.clone()
    }
}

impl Drop for CpuTracer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// Engine CPU (user+system) consumed inside `[from_us, to_us]`
/// (UNIX-epoch µs) from a sampled series, split by user/system time.
/// See [`cpu_ms_in_series`] for the attribution rule.
pub fn cpu_delta_in_series(series: &[CpuPoint], from_us: u64, to_us: u64) -> Option<CpuSample> {
    // A zero-width window (two identical commit marks, e.g. `htmlParse` on a
    // self-contained fixture) consumes no CPU by definition.
    if to_us <= from_us {
        return Some(CpuSample::default());
    }
    if series.len() < 2 {
        return None;
    }
    let mut acc = CpuSample::default();
    let mut covered = false;
    for pair in series.windows(2) {
        let (a, b) = (pair[0], pair[1]);
        if b.epoch_us <= a.epoch_us {
            continue;
        }
        let lo = from_us.max(a.epoch_us) as f64;
        let hi = to_us.min(b.epoch_us) as f64;
        let overlap = hi - lo;
        if overlap <= 0.0 {
            continue;
        }
        covered = true;
        let frac = overlap / (b.epoch_us - a.epoch_us) as f64;
        let d = b.cpu.since(&a.cpu);
        acc.user_ms += d.user_ms * frac;
        acc.system_ms += d.system_ms * frac;
    }
    if covered {
        Some(acc)
    } else {
        None
    }
}

/// Engine CPU consumed inside `[from_us, to_us]` from a sampled series.
///
/// A sample records a CUMULATIVE counter at one instant, so a delta is known
/// only to have happened somewhere between two consecutive samples. It is
/// credited to a window in proportion to the time the pair's interval
/// overlaps the window — the standard time-proportional attribution, whose
/// error is bounded by one sample interval per crossing.
///
/// `None` when the series says nothing about the window (no sample pair
/// covers any of it), so an unmeasurable window stays visibly unmeasured
/// instead of being reported as a free 0.
pub fn cpu_ms_in_series(series: &[CpuPoint], from_us: u64, to_us: u64) -> Option<f64> {
    cpu_delta_in_series(series, from_us, to_us).map(|d| d.total_ms())
}

// ===========================================================================
// Soak corpus (mixed, no external network)
// ===========================================================================

/// What kind of page a corpus entry is — drives the per-tab table's `kind`
/// column and keeps the fixture/data split visible in the report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CorpusKind {
    Blank,
    Data,
    Fixture,
}

impl std::fmt::Display for CorpusKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CorpusKind::Blank => f.write_str("blank"),
            CorpusKind::Data => f.write_str("data"),
            CorpusKind::Fixture => f.write_str("fixture"),
        }
    }
}

/// One navigable corpus entry.
#[derive(Debug, Clone)]
pub struct CorpusEntry {
    pub kind: CorpusKind,
    pub url: String,
}

/// Percent-encode an HTML payload for a `data:text/html,` URL.
///
/// The engine's URL parser is stricter than a desktop browser's about
/// unescaped `<`/`"` in the query-less tail of a data URL, so the payload is
/// fully encoded (unreserved characters kept readable for the log).
pub fn data_url(html: &str) -> String {
    let mut out = String::from("data:text/html,");
    for b in html.bytes() {
        let c = b as char;
        if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '~') {
            out.push(c);
        } else {
            out.push('%');
            out.push_str(&format!("{:02X}", b));
        }
    }
    out
}

/// Vendored WPT fixtures exercised by the soak (all small, all present in
/// third_party/wpt). They load `/resources/testharness.js` from the local
/// fixture server, so each tab also pays the prelude + harness install cost.
pub const SOAK_FIXTURE_PATHS: &[&str] = &[
    "dom/attributes-are-nodes.html",
    "dom/historical.html",
    "dom/ranges/Range-attributes.html",
    "dom/ranges/Range-intersectsNode.html",
    "dom/slot-recalc-ref.html",
    "dom/xpath-result-single-node-value-nullable.html",
];

/// Inline (data:) pages: DOM construction, script churn, canvas, listeners.
/// Each is deliberately small but exercises a different engine subsystem.
pub fn data_corpus() -> Vec<CorpusEntry> {
    let pages = [
        // 1000-object script churn.
        "<html><body><h1>soak-script</h1><script>var a=[];for(var i=0;i<1000;i++){a.push({i:i,s:'x'+i});}window.__n=a.length;</script></body></html>",
        // 500-element DOM build.
        "<html><body><div id=root></div><script>var r=document.getElementById('root');for(var i=0;i<500;i++){var d=document.createElement('div');d.textContent='row '+i;r.appendChild(d);}</script></body></html>",
        // Canvas 2D context + draws.
        "<html><body><canvas id=c width=64 height=64></canvas><script>var c=document.getElementById('c').getContext('2d');for(var i=0;i<50;i++){c.fillStyle='rgb('+(i*5)+',80,120)';c.fillRect(i,i,32,32);}</script></body></html>",
        // 200 event listeners on one node.
        "<html><body><button id=b>go</button><script>var b=document.getElementById('b');for(var i=0;i<200;i++){b.addEventListener('click',function(){});}</script></body></html>",
        // Table build + querySelectorAll.
        "<html><body><table id=t></table><script>var t=document.getElementById('t');for(var i=0;i<100;i++){var tr=document.createElement('tr');for(var j=0;j<5;j++){var td=document.createElement('td');td.textContent=i+'-'+j;tr.appendChild(td);}t.appendChild(tr);}window.__cells=document.querySelectorAll('td').length;</script></body></html>",
    ];
    pages
        .iter()
        .map(|html| CorpusEntry {
            kind: CorpusKind::Data,
            url: data_url(html),
        })
        .collect()
}

/// The default mixed corpus: one blank page, the inline data: pages, then the
/// vendored WPT fixtures served by the local fixture server on
/// `fixture_port`. When `fixture_port` is `None` the fixture entries are
/// dropped (no server), leaving the offline-only corpus.
pub fn default_corpus(fixture_port: Option<u16>) -> Vec<CorpusEntry> {
    let mut corpus = vec![CorpusEntry {
        kind: CorpusKind::Blank,
        url: "about:blank".to_string(),
    }];
    corpus.extend(data_corpus());
    if let Some(port) = fixture_port {
        for path in SOAK_FIXTURE_PATHS {
            corpus.push(CorpusEntry {
                kind: CorpusKind::Fixture,
                url: format!("http://127.0.0.1:{}/{}", port, path),
            });
        }
    }
    corpus
}

// ===========================================================================
// Soak per-tab table + budget verdict
// ===========================================================================

/// One row of the per-tab soak table.
#[derive(Debug, Clone)]
pub struct TabRow {
    /// 1-based tab index.
    pub idx: usize,
    /// Short target id (first 12 chars — enough to correlate with CDP logs
    /// while staying unique across a 100-tab fleet).
    pub target: String,
    pub kind: CorpusKind,
    /// Truncated-for-display URL.
    pub url: String,
    /// Whole-engine RSS (KiB) sampled right after this tab finished loading.
    pub rss_kb: u64,
    /// Marginal attribution: RSS delta vs the previous sample (the engine is
    /// ONE process, so per-tab cost is the delta, not an isolated number).
    pub delta_kb: u64,
    /// Per-tab DOM footprint from CDP `Memory.getDOMCounters`.
    pub nodes: u64,
    /// Navigation wall time (ms), 0 when the tab is still blank.
    pub nav_ms: u64,
    /// `true` when the page never reached domContentEventFired in budget.
    pub nav_timeout: bool,
}

/// Truncate a URL for table display (ASCII-safe, char-boundary aware).
pub fn truncate_url(url: &str, max: usize) -> String {
    if url.chars().count() <= max {
        return url.to_string();
    }
    let mut out: String = url.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// Render the per-tab table (fixed-width columns, KiB/MB in the header).
pub fn render_tab_table(rows: &[TabRow]) -> String {
    let mut out = String::new();
    out.push_str(
        "  # | target       | kind    | nodes |   Δ RSS |    RSS | nav ms | url\n",
    );
    out.push_str(
        "---+--------------+---------+-------+---------+--------+--------+---------------------------------\n",
    );
    for r in rows {
        out.push_str(&format!(
            "{:>3} | {:<12} | {:<7} | {:>5} | {:>6}k | {:>5}M | {:>6} | {}{}\n",
            r.idx,
            r.target,
            r.kind,
            r.nodes,
            r.delta_kb,
            r.rss_kb / 1024,
            r.nav_ms,
            truncate_url(&r.url, 48),
            if r.nav_timeout { "  [NAV TIMEOUT]" } else { "" },
        ));
    }
    out
}

/// The soak verdict against the §12 budget.
#[derive(Debug, Clone)]
pub struct SoakVerdict {
    pub pass: bool,
    pub high_water_kb: u64,
    pub budget_kb: u64,
    pub tabs_opened: usize,
    pub nav_timeouts: usize,
    /// Why the verdict is what it is (empty on pass).
    pub reasons: Vec<String>,
}

impl SoakVerdict {
    pub fn high_water_mb(&self) -> f64 {
        self.high_water_kb as f64 / 1024.0
    }
    pub fn budget_mb(&self) -> f64 {
        self.budget_kb as f64 / 1024.0
    }
}

/// KiB in `gb` GiB.
pub fn gib_to_kb(gb: f64) -> u64 {
    (gb * 1024.0 * 1024.0) as u64
}

/// Evaluate the soak: every requested tab must have opened, no navigation may
/// have timed out, and the engine high-water mark must fit the budget.
pub fn evaluate_soak(
    rows: &[TabRow],
    tabs_requested: usize,
    budget_gb: f64,
    final_hwm_kb: u64,
) -> SoakVerdict {
    let budget_kb = gib_to_kb(budget_gb);
    let mut reasons = Vec::new();
    let tabs_opened = rows.len();
    let nav_timeouts = rows.iter().filter(|r| r.nav_timeout).count();
    let high_water_kb = rows
        .iter()
        .map(|r| r.rss_kb)
        .max()
        .unwrap_or(0)
        .max(final_hwm_kb);
    if tabs_opened != tabs_requested {
        reasons.push(format!(
            "expected {} tabs, opened {}",
            tabs_requested, tabs_opened
        ));
    }
    if nav_timeouts > 0 {
        reasons.push(format!("{} tab(s) hit the navigation budget", nav_timeouts));
    }
    if high_water_kb > budget_kb {
        reasons.push(format!(
            "high-water {:.1} MB > {:.1} MB budget",
            high_water_kb as f64 / 1024.0,
            budget_kb as f64 / 1024.0
        ));
    }
    SoakVerdict {
        pass: reasons.is_empty(),
        high_water_kb,
        budget_kb,
        tabs_opened,
        nav_timeouts,
        reasons,
    }
}

/// Marginal per-tab attribution: each row's delta vs the previous row's RSS
/// (first row deltas against `baseline_kb`). Saturating, so a GC reclaim that
/// lowers RSS reports 0 rather than wrapping.
pub fn attribute_deltas(rows: &mut [TabRow], baseline_kb: u64) {
    let mut prev = baseline_kb;
    for r in rows.iter_mut() {
        r.delta_kb = r.rss_kb.saturating_sub(prev);
        prev = r.rss_kb;
    }
}

// ===========================================================================
// KYVELIX-W292A: per-phase tab timing (kyvelix-phases)
// ===========================================================================

/// The paint-poll expression: body child-node count, `0` before `<body>`
/// exists. Evaluated over CDP `Runtime.evaluate` with `returnByValue`, so
/// the response carries `result.value` as a JSON number on every backend.
pub const PAINT_POLL_EXPR: &str = "(document.body ? document.body.childNodes.length : 0)";

/// The engine-fingerprint probe: one caught property read whose stack shape
/// names the JS backend that actually served the page. QuickJS-ng formats
/// frames V8-style (`    at fn (url:line:col)`); the real JavaScriptCore
/// backend formats them `fn@url:line:col`. Persona-consistent because it
/// reads only the engine's own stack formatting, never page content.
pub const ENGINE_PROBE_EXPR: &str =
    "(() => { try { null.x } catch (e) { return String(e.stack) } })()";

/// One observed phase of a single tab's lifecycle.
#[derive(Debug, Clone)]
pub struct PhaseSample {
    /// Stable phase name (`boot`, `createTarget`, `firstPaint`, …).
    pub phase: &'static str,
    /// Milliseconds since the measurement epoch (engine spawn).
    pub elapsed_ms: f64,
    /// Milliseconds since the previous sample (filled by
    /// [`attribute_phase_deltas`]).
    pub delta_ms: f64,
    /// Whole-engine RSS (KiB) sampled when the phase was observed.
    pub rss_kb: u64,
    /// KYVELIX-W338A: whole-engine CPU (user+system, ms) sampled when the
    /// phase was observed, read from `/proc/<pid>/stat` right next to the
    /// RSS. Cumulative from process start, so a phase's CPU COST is the
    /// difference to the previous sample — [`render_phase_table`] prints it
    /// and the W338A CPU attribution measures it per wall window with the
    /// tracer instead.
    pub cpu_ms: f64,
}

/// Fill each sample's `delta_ms` from the previous sample (the first sample
/// deltas against `0`, i.e. its delta is its elapsed time).
pub fn attribute_phase_deltas(samples: &mut [PhaseSample]) {
    let mut prev = 0.0f64;
    for s in samples.iter_mut() {
        s.delta_ms = (s.elapsed_ms - prev).max(0.0);
        prev = s.elapsed_ms;
    }
}

/// Render the phase table (fixed-width columns, elapsed + delta in ms with
/// one decimal, engine CPU in ms with one decimal, RSS in MB with one
/// decimal). The `cpu ms` column is the engine's OWN CPU burned between the
/// previous sample and this one, so a phase with a big delta and a small
/// cpu is a wait, not compute.
pub fn render_phase_table(samples: &[PhaseSample]) -> String {
    let mut out = String::new();
    out.push_str(
        "phase               |    ms |   Δ ms |  cpu ms |  RSS MB\n",
    );
    out.push_str(
        "--------------------+-------+--------+---------+---------\n",
    );
    let mut prev_cpu = 0.0f64;
    for s in samples {
        let cpu_ms = (s.cpu_ms - prev_cpu).max(0.0);
        prev_cpu = s.cpu_ms;
        out.push_str(&format!(
            "{:<19} | {:>5.1} | {:>6.1} | {:>7.1} | {:>7.1}\n",
            s.phase,
            s.elapsed_ms,
            s.delta_ms,
            cpu_ms,
            s.rss_kb as f64 / 1024.0,
        ));
    }
    out
}

/// Extract the numeric `result.value` of a `Runtime.evaluate` response
/// (`returnByValue`). `None` for a missing/non-number result, so a poll
/// never mistakes an error shape for a paint.
pub fn evaluate_number(resp: &Value) -> Option<f64> {
    resp.get("result")
        .and_then(|r| r.get("value"))
        .and_then(Value::as_f64)
}

/// `true` when a paint-poll response reports a non-empty body.
pub fn is_painted(resp: &Value) -> bool {
    evaluate_number(resp).unwrap_or(0.0) > 0.0
}

/// Classify a JS stack string by engine family. QuickJS-ng (the default
/// backend) emits V8-style `    at fn (url:line:col)` frames; JavaScriptCore
/// emits `fn@url:line:col`. Anything else is `unknown` — the classifier
/// never guesses.
pub fn classify_engine_stack(stack: &str) -> &'static str {
    let trimmed = stack.trim_start();
    if trimmed.contains("    at ") || trimmed.starts_with("at ") {
        "quickjs"
    } else if trimmed.contains('@') {
        "jsc"
    } else {
        "unknown"
    }
}

/// One event from a command's trailing burst, with its arrival offset from
/// the send (milliseconds).
#[derive(Debug, Clone)]
pub struct BurstEvent {
    /// The full CDP message (`method`, `params`, optional `sessionId`).
    pub msg: Value,
    /// Arrival offset from the command send, in milliseconds.
    pub arrived_after_ms: f64,
}

impl BurstEvent {
    /// The event's CDP method name (empty when absent).
    pub fn method(&self) -> &str {
        self.msg.get("method").and_then(Value::as_str).unwrap_or("")
    }

    /// The event's flattened session id, when it carries one.
    pub fn session(&self) -> Option<&str> {
        self.msg.get("sessionId").and_then(Value::as_str)
    }
}

/// Find the first burst event by CDP method name.
///
/// `session` narrows the match to one flattened session: an event matches
/// when its `sessionId` equals it, or when it carries no `sessionId` at all
/// (browser-level broadcast). `None` matches the first event with the name
/// regardless of session.
pub fn find_burst_event<'a>(
    events: &'a [BurstEvent],
    method: &str,
    session: Option<&str>,
) -> Option<&'a BurstEvent> {
    events.iter().find(|ev| {
        if ev.method() != method {
            return false;
        }
        match session {
            None => true,
            Some(s) => match ev.session() {
                Some(sid) => sid == s,
                None => true,
            },
        }
    })
}

/// `true` when every method in `until` has been seen in the burst — the
/// early-stop condition for [`CdpClient::call_collecting_events`], so a
/// navigation whose terminal events already arrived does not pay the quiet
/// window. An empty `until` never completes early (quiet window only).
pub fn burst_complete(events: &[BurstEvent], until: &[&str]) -> bool {
    !until.is_empty() && until.iter().all(|m| find_burst_event(events, m, None).is_some())
}

/// Find the first burst event that is a `Page.lifecycleEvent` with the given
/// `name` (e.g. `"firstPaint"`). The browser fires several `Page.lifecycleEvent`
/// notifications per navigation (`init`, `DOMContentLoaded`, `firstPaint`,
/// `load`, `networkIdle`), so matching by method name alone is insufficient —
/// the caller must also match `params.name`.
///
/// `session` narrows the match like [`find_burst_event`]: an event matches
/// when its `sessionId` equals it, or when it carries no `sessionId` at all
/// (browser-level broadcast). `None` matches the first event with the name
/// regardless of session.
pub fn find_burst_lifecycle_event<'a>(
    events: &'a [BurstEvent],
    name: &str,
    session: Option<&str>,
) -> Option<&'a BurstEvent> {
    events.iter().find(|ev| {
        if ev.method() != "Page.lifecycleEvent" {
            return false;
        }
        let params_name = ev
            .msg
            .get("params")
            .and_then(|p| p.get("name"))
            .and_then(|n| n.as_str());
        if params_name != Some(name) {
            return false;
        }
        match session {
            None => true,
            Some(s) => match ev.session() {
                Some(sid) => sid == s,
                None => true,
            },
        }
    })
}

// ===========================================================================
// KYVELIX-W294A: corpus aggregation (kyvelix-phases --corpus)
// ===========================================================================

/// The default vendored-WPT corpus for `kyvelix-phases --corpus`: small
/// fixture pages across the DOM / Range / CSSOM / HTML-reflection
/// subsystems, all present in `third_party/wpt`. Every page carries
/// body-level content, so the paint probe
/// (`document.body.childNodes.length`) can actually observe a first paint —
/// a pure testharness page with no `<body>` content would report a
/// permanently missing phase. The order is stable, so `--pages N` selects a
/// deterministic prefix and wave-over-wave diffs line up page by page.
pub const PHASES_CORPUS_PATHS: &[&str] = &[
    "dom/historical.html",
    "dom/ranges/Range-attributes.html",
    "dom/ranges/Range-intersectsNode.html",
    "dom/ranges/Range-constructor.html",
    "dom/ranges/Range-cloneRange.html",
    "dom/slot-recalc-ref.html",
    "dom/xpath-result-single-node-value-nullable.html",
    "css/cssom/stylesheet-title.html",
    "css/cssom/computed-style-001.html",
    "css/cssom/getComputedStyle-margins-roundtrip.html",
    "html/dom/directionality/bdi-element-invalid-dir.html",
    "html/dom/historical.html",
];

/// One corpus page's phase run: the per-phase samples of ITS OWN engine
/// (corpus mode spawns a fresh engine per page, so every page pays its own
/// cold boot and its RSS is measured on its own process — a shared engine
/// would accumulate RSS across pages and make the per-phase medians
/// meaningless), the settled whole-engine RSS, and the lifecycle phases that
/// never arrived.
#[derive(Debug, Clone)]
pub struct PagePhases {
    /// Corpus-relative fixture path (`dom/historical.html`) — the stable
    /// wave-over-wave key.
    pub path: String,
    /// OS pid of the engine that served this page (diagnostic correlation
    /// with `ss -ltnp` / engine logs; the process is already gone).
    pub pid: u32,
    /// The JS backend that actually served the page (stack probe verdict).
    pub detected: &'static str,
    pub samples: Vec<PhaseSample>,
    /// Whole-engine RSS (KiB) sampled after the settle window.
    pub final_rss_kb: u64,
    /// Kernel high-water mark (KiB) for this page's engine.
    pub hwm_kb: u64,
    /// Lifecycle phases that never arrived (empty = complete page).
    pub missing: Vec<&'static str>,
}

impl PagePhases {
    /// Total lifecycle time: the last sample's elapsed offset (0 when the
    /// page never got past the engine spawn).
    pub fn total_ms(&self) -> f64 {
        self.samples.last().map(|s| s.elapsed_ms).unwrap_or(0.0)
    }

    /// `true` when every lifecycle phase was observed for this page.
    pub fn complete(&self) -> bool {
        self.missing.is_empty()
    }
}

/// Per-phase aggregate across the corpus: how many pages reached the phase,
/// the median/p95 of its elapsed offset and of the RSS sampled there, and
/// how many pages never reached it.
#[derive(Debug, Clone)]
pub struct PhaseAggregate {
    pub phase: &'static str,
    pub n: usize,
    pub median_ms: f64,
    pub p95_ms: f64,
    pub median_rss_kb: u64,
    pub p95_rss_kb: u64,
    /// Pages that never observed this phase.
    pub missing_pages: usize,
}

/// Corpus-wide totals: the per-page lifecycle time (last sample's elapsed
/// offset) and the settled whole-engine RSS / high-water mark.
#[derive(Debug, Clone, Copy, Default)]
pub struct CorpusTotals {
    pub pages: usize,
    pub complete_pages: usize,
    pub median_total_ms: f64,
    pub p95_total_ms: f64,
    pub median_rss_kb: u64,
    pub p95_rss_kb: u64,
    pub median_hwm_kb: u64,
}

/// Linear-interpolated percentile (numpy `linear` / R type-7) over a sorted
/// copy of `values`. `p` is clamped to 0..=100; an empty list is 0.0 and a
/// single value is itself at every percentile.
pub fn percentile_f64(values: &[f64], p: f64) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    let mut sorted: Vec<f64> = values.to_vec();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    if sorted.len() == 1 {
        return sorted[0];
    }
    let rank = (p.clamp(0.0, 100.0) / 100.0) * (sorted.len() - 1) as f64;
    let lo = rank.floor() as usize;
    let hi = rank.ceil() as usize;
    sorted[lo] + (sorted[hi] - sorted[lo]) * (rank - lo as f64)
}

/// Median (p50) of a value list (0.0 for empty).
pub fn median_f64(values: &[f64]) -> f64 {
    percentile_f64(values, 50.0)
}

/// The same interpolation over KiB integers (exact in f64 up to 2^53 KiB),
/// rounded to a whole KiB.
pub fn percentile_u64(values: &[u64], p: f64) -> u64 {
    let floats: Vec<f64> = values.iter().map(|v| *v as f64).collect();
    percentile_f64(&floats, p).round() as u64
}

/// Median (p50) of a KiB list.
pub fn median_u64(values: &[u64]) -> u64 {
    percentile_u64(values, 50.0)
}

/// Aggregate per-phase stats across corpus pages. Phase order follows
/// first-seen order (the lifecycle order of the first page); a phase only
/// some pages reached still aggregates over the pages that reached it, and
/// `missing_pages` counts the rest.
pub fn aggregate_corpus(pages: &[PagePhases]) -> Vec<PhaseAggregate> {
    let mut order: Vec<&'static str> = Vec::new();
    let mut times: Vec<Vec<f64>> = Vec::new();
    let mut rss: Vec<Vec<u64>> = Vec::new();
    for page in pages {
        for s in &page.samples {
            let idx = match order.iter().position(|p| *p == s.phase) {
                Some(i) => i,
                None => {
                    order.push(s.phase);
                    times.push(Vec::new());
                    rss.push(Vec::new());
                    order.len() - 1
                }
            };
            times[idx].push(s.elapsed_ms);
            rss[idx].push(s.rss_kb);
        }
    }
    order
        .into_iter()
        .enumerate()
        .map(|(i, phase)| PhaseAggregate {
            phase,
            n: times[i].len(),
            median_ms: median_f64(&times[i]),
            p95_ms: percentile_f64(&times[i], 95.0),
            median_rss_kb: median_u64(&rss[i]),
            p95_rss_kb: percentile_u64(&rss[i], 95.0),
            missing_pages: pages.len().saturating_sub(times[i].len()),
        })
        .collect()
}

/// Corpus-wide totals over the per-page lifecycle time and settled RSS.
pub fn corpus_totals(pages: &[PagePhases]) -> CorpusTotals {
    let totals: Vec<f64> = pages.iter().map(|p| p.total_ms()).collect();
    let rss: Vec<u64> = pages.iter().map(|p| p.final_rss_kb).collect();
    let hwm: Vec<u64> = pages.iter().map(|p| p.hwm_kb).collect();
    CorpusTotals {
        pages: pages.len(),
        complete_pages: pages.iter().filter(|p| p.complete()).count(),
        median_total_ms: median_f64(&totals),
        p95_total_ms: percentile_f64(&totals, 95.0),
        median_rss_kb: median_u64(&rss),
        p95_rss_kb: percentile_u64(&rss, 95.0),
        median_hwm_kb: median_u64(&hwm),
    }
}

/// Corpus verdict: every page must have observed every lifecycle phase.
/// Returns the pass flag plus one reason per incomplete page.
pub fn evaluate_corpus(pages: &[PagePhases]) -> (bool, Vec<String>) {
    let mut reasons = Vec::new();
    for p in pages.iter().filter(|p| !p.complete()) {
        reasons.push(format!("{}: missing {}", p.path, p.missing.join(", ")));
    }
    (reasons.is_empty(), reasons)
}

/// Render the per-phase aggregate table (median/p95 elapsed + RSS, MB).
pub fn render_corpus_table(aggs: &[PhaseAggregate]) -> String {
    let mut out = String::new();
    out.push_str(
        "phase               |   n | median ms |    p95 ms | median RSS MB |  p95 RSS MB\n",
    );
    out.push_str(
        "--------------------+-----+-----------+-----------+---------------+------------\n",
    );
    for a in aggs {
        out.push_str(&format!(
            "{:<19} | {:>3} | {:>9.1} | {:>9.1} | {:>13.1} | {:>11.1}{}\n",
            a.phase,
            a.n,
            a.median_ms,
            a.p95_ms,
            a.median_rss_kb as f64 / 1024.0,
            a.p95_rss_kb as f64 / 1024.0,
            if a.missing_pages > 0 {
                format!("  [{} missing]", a.missing_pages)
            } else {
                String::new()
            },
        ));
    }
    out
}

/// Render the per-page summary table (lifecycle total, settled RSS, HWM,
/// missing phases) — the wave-over-wave diff granularity.
pub fn render_corpus_page_table(pages: &[PagePhases]) -> String {
    let mut out = String::new();
    out.push_str(
        "page                                    |  total ms |   RSS MB |  HWM MB | missing\n",
    );
    out.push_str(
        "----------------------------------------+-----------+----------+---------+--------\n",
    );
    for p in pages {
        out.push_str(&format!(
            "{:<40} | {:>9.1} | {:>8.1} | {:>7.1} | {}\n",
            truncate_url(&p.path, 40),
            p.total_ms(),
            p.final_rss_kb as f64 / 1024.0,
            p.hwm_kb as f64 / 1024.0,
            if p.missing.is_empty() {
                "-".to_string()
            } else {
                p.missing.join(",")
            },
        ));
    }
    out
}

/// Round to 3 decimals so the JSON stays readable wave over wave.
fn round3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}

/// The machine-readable aggregate: label, totals, per-phase stats and the
/// raw per-page rows, so a wave-over-wave diff can be computed from two
/// files without re-running the corpus.
pub fn corpus_json(
    label: &str,
    pages: &[PagePhases],
    aggs: &[PhaseAggregate],
    totals: &CorpusTotals,
) -> Value {
    json!({
        "label": label,
        "mode": "corpus",
        "pages_total": totals.pages,
        "pages_complete": totals.complete_pages,
        "totals": {
            "median_total_ms": round3(totals.median_total_ms),
            "p95_total_ms": round3(totals.p95_total_ms),
            "median_rss_kb": totals.median_rss_kb,
            "p95_rss_kb": totals.p95_rss_kb,
            "median_hwm_kb": totals.median_hwm_kb,
        },
        "phases": aggs.iter().map(|a| json!({
            "phase": a.phase,
            "n": a.n,
            "median_ms": round3(a.median_ms),
            "p95_ms": round3(a.p95_ms),
            "median_rss_kb": a.median_rss_kb,
            "p95_rss_kb": a.p95_rss_kb,
            "missing_pages": a.missing_pages,
        })).collect::<Vec<_>>(),
        "pages": pages.iter().map(|p| json!({
            "path": p.path,
            "pid": p.pid,
            "detected": p.detected,
            "total_ms": round3(p.total_ms()),
            "final_rss_kb": p.final_rss_kb,
            "hwm_kb": p.hwm_kb,
            "missing": p.missing,
            "samples": p.samples.iter().map(|s| json!({
                "phase": s.phase,
                "elapsed_ms": round3(s.elapsed_ms),
                "delta_ms": round3(s.delta_ms),
                "rss_kb": s.rss_kb,
            })).collect::<Vec<_>>(),
        })).collect::<Vec<_>>(),
    })
}

// ===========================================================================
// KYVELIX-W301A: A-to-Z overhead attribution (kyvelix-phases --overhead)
// ===========================================================================

/// Which side of the engine a layer's cost lives on — the category column of
/// the overhead table, so the next integration wave can rank Rust-side work
/// without re-deriving it from the raw timeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverheadLayer {
    /// Wall time in the network stack / remote server (DNS, TCP, TLS, HTTP
    /// fetch). Not Rust CPU time — a slow server shows up here.
    Network,
    /// Rust-side engine work: process boot, HTML parse, CDP event synthesis,
    /// paint polling, GC.
    Rust,
    /// Time inside the JS engine (script compile + eval + microtask pump),
    /// as reported by the engine's own `[perf]` commit marks.
    JsEngine,
    /// CDP protocol round trips (WebSocket connect + command dispatch).
    Cdp,
}

impl OverheadLayer {
    /// The stable lowercase label used in tables and JSON.
    pub fn label(self) -> &'static str {
        match self {
            OverheadLayer::Network => "network",
            OverheadLayer::Rust => "rust",
            OverheadLayer::JsEngine => "js-engine",
            OverheadLayer::Cdp => "cdp",
        }
    }
}

impl std::fmt::Display for OverheadLayer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.label())
    }
}

/// One attributed layer of a single page run: its name, cost in ms, the
/// whole-engine RSS in MB when the layer completed, the category, and HOW
/// the number was obtained — so a derived, lumped or not-executed number is
/// visible in the table instead of being assumed.
#[derive(Debug, Clone)]
pub struct OverheadRow {
    pub layer: &'static str,
    pub ms: f64,
    pub rss_mb: f64,
    pub category: OverheadLayer,
    pub source: &'static str,
}

/// One `[boot] <phase> <ms>ms [@<epoch_us>]` mark from the engine's
/// KYVELIX-W277A boot profile. `epoch_us` is present only under
/// `KYVELIX_BOOT_PROFILE=1`; `ms` is cumulative from the engine's own
/// main-entry instant.
#[derive(Debug, Clone, PartialEq)]
pub struct BootMark {
    pub phase: String,
    pub ms: f64,
    pub epoch_us: Option<u64>,
}

/// Parse every `[boot]` line out of an engine stderr capture. Lines that do
/// not start with the prefix, or whose numeric fields are garbage, are
/// skipped — the parser never guesses.
pub fn parse_boot_marks(text: &str) -> Vec<BootMark> {
    let mut out = Vec::new();
    for line in text.lines() {
        let Some(rest) = line.strip_prefix("[boot] ") else {
            continue;
        };
        let mut tokens = rest.split_whitespace();
        let Some(phase) = tokens.next() else { continue };
        let Some(ms_tok) = tokens.next() else { continue };
        let Some(ms_str) = ms_tok.strip_suffix("ms") else {
            continue;
        };
        let Ok(ms) = ms_str.parse::<f64>() else { continue };
        let epoch_us = tokens
            .find_map(|t| t.strip_prefix('@'))
            .and_then(|v| v.parse::<u64>().ok());
        out.push(BootMark {
            phase: phase.to_string(),
            ms,
            epoch_us,
        });
    }
    out
}

/// One parsed `[perf] commit` line: the URL, HTML size, total commit time,
/// every `name=ms/MB` phase mark in order, and the `net=Nfetches/Mms`
/// subresource-fetch counters.
#[derive(Debug, Clone, PartialEq)]
pub struct PerfCommit {
    pub url: String,
    pub html_bytes: usize,
    pub total_ms: f64,
    /// `(mark name, cumulative ms from commit start, engine RSS in MB)`.
    pub marks: Vec<(String, f64, f64)>,
    pub net_fetches: u64,
    pub net_ms: u64,
}

impl PerfCommit {
    /// A mark's cumulative ms by name (0.0 when the engine never emitted it).
    pub fn mark_ms(&self, name: &str) -> f64 {
        self.marks
            .iter()
            .find(|(n, _, _)| n == name)
            .map(|(_, ms, _)| *ms)
            .unwrap_or(0.0)
    }

    /// A mark's engine-RSS MB by name (0.0 when absent).
    pub fn mark_rss_mb(&self, name: &str) -> f64 {
        self.marks
            .iter()
            .find(|(n, _, _)| n == name)
            .map(|(_, _, mb)| *mb)
            .unwrap_or(0.0)
    }
}

/// Parse one `[perf] commit url=… html=123B total=4.5ms parse=1.0ms/3.0MB …
/// net=3fetches/12ms` line. `None` for anything else.
pub fn parse_perf_commit(line: &str) -> Option<PerfCommit> {
    let rest = line.strip_prefix("[perf] commit ")?;
    let mut url = String::new();
    let mut html_bytes = 0usize;
    let mut total_ms = 0.0f64;
    let mut marks: Vec<(String, f64, f64)> = Vec::new();
    let mut net_fetches = 0u64;
    let mut net_ms = 0u64;
    for tok in rest.split_whitespace() {
        let (key, value) = tok.split_once('=')?;
        match key {
            "url" => url = value.to_string(),
            "html" => {
                html_bytes = value.strip_suffix('B')?.parse::<usize>().ok()?;
            }
            "total" => {
                total_ms = value.strip_suffix("ms")?.parse::<f64>().ok()?;
            }
            "net" => {
                // `3fetches/12ms`
                let (f, ms) = value.split_once("fetches/")?;
                net_fetches = f.parse::<u64>().ok()?;
                net_ms = ms.strip_suffix("ms")?.parse::<u64>().ok()?;
            }
            name => {
                // A phase mark: `1.0ms/3.0MB`. Anything else (a future field)
                // is ignored rather than mis-parsed.
                let Some((ms_str, mb_str)) = value.split_once("ms/") else {
                    continue;
                };
                let Ok(ms) = ms_str.parse::<f64>() else { continue };
                let Ok(mb) = mb_str.strip_suffix("MB").unwrap_or(mb_str).parse::<f64>() else {
                    continue;
                };
                marks.push((name.to_string(), ms, mb));
            }
        }
    }
    Some(PerfCommit {
        url,
        html_bytes,
        total_ms,
        marks,
        net_fetches,
        net_ms,
    })
}

/// One parsed `[perf] eval scripts=3 total=12.5ms bytes=42` line.
#[derive(Debug, Clone, PartialEq)]
pub struct PerfEval {
    pub scripts: usize,
    pub total_ms: f64,
    pub bytes_kb: u64,
}

/// Parse one `[perf] eval` line. `None` for anything else.
pub fn parse_perf_eval(line: &str) -> Option<PerfEval> {
    let rest = line.strip_prefix("[perf] eval ")?;
    let mut scripts = 0usize;
    let mut total_ms = 0.0f64;
    let mut bytes_kb = 0u64;
    for tok in rest.split_whitespace() {
        let (key, value) = tok.split_once('=')?;
        match key {
            "scripts" => scripts = value.parse::<usize>().ok()?,
            "total" => total_ms = value.strip_suffix("ms")?.parse::<f64>().ok()?,
            "bytes" => bytes_kb = value.strip_suffix("KB")?.parse::<u64>().ok()?,
            _ => {}
        }
    }
    Some(PerfEval {
        scripts,
        total_ms,
        bytes_kb,
    })
}

/// One parsed `[net] 12ms fg https://example.com/app.js` line: the real
/// wall time of ONE subresource fetch, measured inside the engine's pooled
/// client (KYVELIX-W301A reads what `KYVELIX_NET_TIMING=1` prints).
#[derive(Debug, Clone, PartialEq)]
pub struct NetFetch {
    pub ms: f64,
    /// `true` for a background (prefetch/deferred) fetch, `false` foreground.
    pub background: bool,
    pub url: String,
}

/// Parse one `[net]` line. `None` for anything else.
pub fn parse_net_fetch(line: &str) -> Option<NetFetch> {
    let rest = line.strip_prefix("[net] ")?;
    let mut tokens = rest.split_whitespace();
    let ms_tok = tokens.next()?;
    let ms = ms_tok.strip_suffix("ms")?.parse::<f64>().ok()?;
    let kind = tokens.next()?;
    let background = match kind {
        "bg" => true,
        "fg" => false,
        _ => return None,
    };
    let url = tokens.next()?.to_string();
    Some(NetFetch {
        ms,
        background,
        url,
    })
}

/// Per-request network facts extracted from a CDP event burst. The engine
/// stamps every event of one request at report time (after the fetch), so
/// the burst gives the request COUNT, TYPE and BYTES — the per-request
/// DURATIONS come from the `[net]` lines instead.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct NetRequestSummary {
    /// Distinct requestIds seen in `Network.requestWillBeSent`.
    pub requests: usize,
    /// Requests that ended in `Network.loadingFailed`.
    pub failed: usize,
    /// Sum of `loadingFinished.encodedDataLength` (KiB-accurate wire bytes).
    pub encoded_bytes: i64,
    /// `(resource type, count)` in first-seen order.
    pub by_type: Vec<(String, usize)>,
}

/// Summarize the `Network.*` events of one burst. Duplicate requestIds
/// (redirect hops reuse one id, Chrome semantics) count once.
pub fn summarize_net_requests(events: &[BurstEvent]) -> NetRequestSummary {
    let mut ids: Vec<String> = Vec::new();
    let mut failed_ids: Vec<String> = Vec::new();
    let mut finished_ids: Vec<String> = Vec::new();
    let mut encoded_bytes = 0i64;
    let mut by_type: Vec<(String, usize)> = Vec::new();
    for ev in events {
        let params = ev.msg.get("params");
        match ev.method() {
            "Network.requestWillBeSent" => {
                let Some(id) = params.and_then(|p| p.get("requestId")).and_then(Value::as_str)
                else {
                    continue;
                };
                if !ids.iter().any(|i| i == id) {
                    ids.push(id.to_string());
                }
                let rtype = params
                    .and_then(|p| p.get("type"))
                    .and_then(Value::as_str)
                    .unwrap_or("Other")
                    .to_string();
                match by_type.iter_mut().find(|(t, _)| *t == rtype) {
                    Some((_, n)) => *n += 1,
                    None => by_type.push((rtype, 1)),
                }
            }
            "Network.loadingFinished" => {
                let Some(id) = params.and_then(|p| p.get("requestId")).and_then(Value::as_str)
                else {
                    continue;
                };
                if !finished_ids.iter().any(|i| i == id) {
                    finished_ids.push(id.to_string());
                    encoded_bytes += params
                        .and_then(|p| p.get("encodedDataLength"))
                        .and_then(Value::as_i64)
                        .unwrap_or(0);
                }
            }
            "Network.loadingFailed" => {
                if let Some(id) = params.and_then(|p| p.get("requestId")).and_then(Value::as_str) {
                    if !failed_ids.iter().any(|i| i == id) {
                        failed_ids.push(id.to_string());
                    }
                }
            }
            _ => {}
        }
    }
    NetRequestSummary {
        requests: ids.len(),
        failed: failed_ids.len(),
        encoded_bytes,
        by_type,
    }
}

/// Render the per-layer overhead table: one row per attributed layer with
/// its ms, the engine RSS in MB at completion, the category and the
/// measurement source, followed by the per-category totals.
pub fn render_overhead_table(rows: &[OverheadRow]) -> String {
    let mut out = String::new();
    out.push_str(
        "layer                  |      ms |  RSS MB | category  | source\n",
    );
    out.push_str(
        "-----------------------+---------+---------+-----------+---------------------------------\n",
    );
    for r in rows {
        out.push_str(&format!(
            "{:<22} | {:>7.1} | {:>7.1} | {:<9} | {}\n",
            r.layer,
            r.ms,
            r.rss_mb,
            r.category.label(),
            r.source,
        ));
    }
    out.push_str(
        "-----------------------+---------+---------+-----------+---------------------------------\n",
    );
    for (layer, ms, _) in overhead_category_totals(rows) {
        out.push_str(&format!(
            "{:<22} | {:>7.1} | {:>7} | {:<9} |\n",
            format!("TOTAL {}", layer.label()),
            ms,
            "",
            layer.label(),
        ));
    }
    out
}

/// Render the per-site comparison across several `--overhead --url` runs:
/// one row per site with its total ms, the per-category ms split, the whole
/// engine process CPU the run actually consumed, the final RSS and the
/// layers that could not be attributed.
pub fn render_overhead_site_table(pages: &[PageOverhead]) -> String {
    let mut out = String::new();
    out.push_str(
        "site                     |  total ms |   net ms |  rust ms |   js ms |  cdp ms | engCPU ms |  RSS MB | missing\n",
    );
    out.push_str(
        "-------------------------+-----------+----------+----------+---------+---------+-----------+---------+--------\n",
    );
    for p in pages {
        let totals = overhead_category_totals(&p.rows);
        let cat_ms = |cat: OverheadLayer| {
            totals
                .iter()
                .find(|(c, _, _)| *c == cat)
                .map(|(_, ms, _)| *ms)
                .unwrap_or(0.0)
        };
        out.push_str(&format!(
            "{:<24} | {:>9.1} | {:>8.1} | {:>8.1} | {:>7.1} | {:>7.1} | {:>9.1} | {:>7.1} | {}\n",
            truncate_url(&p.label, 24),
            p.total_ms(),
            cat_ms(OverheadLayer::Network),
            cat_ms(OverheadLayer::Rust),
            cat_ms(OverheadLayer::JsEngine),
            cat_ms(OverheadLayer::Cdp),
            p.engine_cpu_ms(),
            p.final_rss_kb as f64 / 1024.0,
            if p.missing.is_empty() {
                "-".to_string()
            } else {
                p.missing.join(",")
            },
        ));
    }
    out
}

/// One page's measured timeline, in milliseconds, as seen from the harness
/// (spawn = 0). The CDP-side segments and the engine's own commit marks live
/// on different clocks, so they are kept apart here and only combined in
/// [`attribute_overhead_rows`], where the split is explicit.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct OverheadTimeline {
    /// spawn → the engine's "DevTools listening" banner (process boot, bash
    /// wrapper, exec, dynamic linking, tokio runtime).
    pub boot_ms: f64,
    /// banner → CDP WebSocket connected.
    pub cdp_connect_ms: f64,
    /// connected → browser-level domains enabled.
    pub cdp_enable_ms: f64,
    /// enabled → `Target.createTarget` response.
    pub cdp_create_ms: f64,
    /// createTarget → `Target.attachToTarget` response.
    pub cdp_attach_ms: f64,
    /// attachToTarget → engine fingerprint-probe response.
    pub cdp_probe_ms: f64,
    /// `Page.navigate` round trip: document fetch + commit + CDP dispatch.
    pub navigate_rtt_ms: f64,
    /// The engine's own commit total from its `[perf] commit` line (0 when
    /// the line is absent, e.g. an engine built without the timing marks).
    pub commit_ms: f64,
    /// `Page.loadEventFired`, elapsed from spawn.
    pub load_event_ms: f64,
    /// First non-empty paint, elapsed from spawn.
    pub first_paint_ms: f64,
    /// Settled sample, elapsed from spawn.
    pub settled_ms: f64,
}

/// Build the non-overlapping per-layer rows for one page.
///
/// The timeline splits as:
/// `boot + cdp segments + navigate RTT + (paint − navigate end) + settle`,
/// and the navigate RTT itself splits into the document fetch (network) and
/// the engine's commit (parse/synth/JS/subresources/DCL/frames/GC). DNS, TCP
/// and TLS cannot be segmented per request — the CDP `timing` object is all
/// `-1` and the net crate exposes no per-phase timings — so they are an
/// explicit zero row folded into the document fetch rather than silently
/// assumed away.
pub fn attribute_overhead_rows(
    t: &OverheadTimeline,
    commit: Option<&PerfCommit>,
    rss_at: impl Fn(&str) -> f64,
) -> Vec<OverheadRow> {
    overhead_segments(t, commit, rss_at)
        .into_iter()
        .map(|s| OverheadRow {
            layer: s.layer,
            ms: s.ms,
            rss_mb: s.rss_mb,
            category: s.category,
            source: s.source,
        })
        .collect()
}

/// One non-overlapping slice of a page's wall timeline, in HARNESS-relative
/// milliseconds (engine spawn = 0). Both the wall attribution
/// ([`attribute_overhead_rows`]) and the KYVELIX-W338A time-vs-CPU
/// attribution ([`attribute_traffic_rows`]) are built from the SAME segments,
/// so the two tables tile the timeline identically and can be diffed row by
/// row.
#[derive(Debug, Clone, PartialEq)]
pub struct OverheadSegment {
    pub layer: &'static str,
    /// Window start on the harness clock (ms since spawn).
    pub from_ms: f64,
    /// Window end on the harness clock (ms since spawn).
    pub to_ms: f64,
    pub ms: f64,
    pub rss_mb: f64,
    pub category: OverheadLayer,
    pub source: &'static str,
}

impl OverheadSegment {
    /// The window's width on the harness clock (never negative: a mark that
    /// never landed yields a zero-width window, not a negative one).
    pub fn window_ms(&self) -> f64 {
        (self.to_ms - self.from_ms).max(0.0)
    }
}

/// Build the non-overlapping timeline segments for one page. Shared by the
/// wall attribution and the W338A traffic/CPU attribution.
///
/// The timeline splits as
/// `boot + cdp segments + navigate RTT + (paint − navigate end) + settle`,
/// and the navigate RTT itself splits into the document fetch (network) and
/// the engine's commit (parse/synth/JS/subresources/DCL/frames/GC). DNS, TCP
/// and TLS cannot be segmented per request — the CDP `timing` object is all
/// `-1` and the net crate exposes no per-phase timings — so they are an
/// explicit zero row folded into the document fetch rather than silently
/// assumed away.
pub fn overhead_segments(
    t: &OverheadTimeline,
    commit: Option<&PerfCommit>,
    rss_at: impl Fn(&str) -> f64,
) -> Vec<OverheadSegment> {
    let mut rows: Vec<OverheadSegment> = Vec::new();
    let mut push = |layer: &'static str,
                    from_ms: f64,
                    to_ms: f64,
                    ms: f64,
                    rss_mb: f64,
                    cat: OverheadLayer,
                    source: &'static str| {
        let from_ms = from_ms.max(0.0);
        rows.push(OverheadSegment {
            layer,
            from_ms,
            to_ms: to_ms.max(from_ms),
            ms: if ms.is_finite() && ms > 0.0 { ms } else { 0.0 },
            rss_mb,
            category: cat,
            source,
        });
    };

    // ---- engine boot + CDP round trips --------------------------------------
    let mut cursor = 0.0f64;
    push("engineBoot", cursor, t.boot_ms, t.boot_ms, rss_at("createTarget"), OverheadLayer::Rust, "spawn→DevTools banner");
    cursor = t.boot_ms;
    push("cdp:connect", cursor, cursor + t.cdp_connect_ms, t.cdp_connect_ms, rss_at("createTarget"), OverheadLayer::Cdp, "banner→ws connect");
    cursor += t.cdp_connect_ms;
    push("cdp:enableDomains", cursor, cursor + t.cdp_enable_ms, t.cdp_enable_ms, rss_at("createTarget"), OverheadLayer::Cdp, "Runtime/Page/Log.enable");
    cursor += t.cdp_enable_ms;
    push("cdp:createTarget", cursor, cursor + t.cdp_create_ms, t.cdp_create_ms, rss_at("createTarget"), OverheadLayer::Cdp, "Target.createTarget rtt");
    cursor += t.cdp_create_ms;
    push("cdp:attachToTarget", cursor, cursor + t.cdp_attach_ms, t.cdp_attach_ms, rss_at("attachToTarget"), OverheadLayer::Cdp, "Target.attachToTarget rtt");
    cursor += t.cdp_attach_ms;
    push("cdp:engineProbe", cursor, cursor + t.cdp_probe_ms, t.cdp_probe_ms, rss_at("engineProbe"), OverheadLayer::Cdp, "Runtime.evaluate stack probe");
    cursor += t.cdp_probe_ms;
    let nav_start_ms = cursor;

    // ---- document fetch (network) -------------------------------------------
    // The navigate window minus the engine's own commit time. The CDP
    // `timing` object is all -1, so DNS/TCP/TLS stay inside this lump.
    let fetch_ms = (t.navigate_rtt_ms - t.commit_ms).max(0.0);
    push("net:documentFetch", nav_start_ms, nav_start_ms + fetch_ms, fetch_ms, rss_at("navigate"), OverheadLayer::Network, "navigate rtt − [perf] commit");
    push(
        "net:dnsTcpTls",
        nav_start_ms,
        nav_start_ms,
        0.0,
        rss_at("navigate"),
        OverheadLayer::Network,
        "unsegmented (CDP timing all -1) — folded into net:documentFetch",
    );
    let commit_start_ms = (nav_start_ms + fetch_ms).max(0.0);
    let commit_end_ms = (commit_start_ms + t.commit_ms).max(commit_start_ms);

    // ---- commit phases (engine marks) ---------------------------------------
    // Every mark is cumulative from commit start, so each layer is the delta
    // to the previous mark. A missing mark contributes 0 rather than a guess.
    let mark = |name: &str| commit.map(|c| c.mark_ms(name)).unwrap_or(0.0);
    let mark_rss = |name: &str| commit.map(|c| c.mark_rss_mb(name)).unwrap_or(0.0);
    let parse = mark("parse");
    let synth = mark("synth");
    let prejs = mark("prejs");
    let js_load = mark("js_load");
    let prefetch = mark("prefetch");
    let fetched = mark("fetched");
    let scripts = mark("scripts");
    let dcl = mark("dcl");
    let frames = mark("frames");
    let gc = mark("gc");
    // Subresource fetches sit between the script load and the execution; the
    // `fetched` mark is their completion (absent when the page has no
    // external scripts, in which case `prefetch` is absent too).
    let subres_end = if fetched > 0.0 {
        fetched
    } else if prefetch > 0.0 {
        // The prefetch started but its completion mark never landed (every
        // external script fetch failed) — attribute up to the prefetch mark
        // rather than inventing a duration.
        prefetch
    } else {
        js_load
    };

    // `at` maps a cumulative commit mark onto the harness clock: the commit
    // starts once the document fetch is done inside the navigate window.
    let at = |cumulative_ms: f64| (commit_start_ms + cumulative_ms).clamp(commit_start_ms, commit_end_ms);
    let mut seg = |layer: &'static str, from: f64, to: f64, rss_name: &'static str, cat: OverheadLayer, source: &'static str| {
        let (from_ms, to_ms) = (at(from), at(to));
        push(layer, from_ms, to_ms, to_ms - from_ms, mark_rss(rss_name), cat, source);
    };
    seg("rust:htmlParse", 0.0, parse, "parse", OverheadLayer::Rust, "[perf] parse");
    seg("rust:domSynth", parse, synth, "synth", OverheadLayer::Rust, "[perf] synth−parse");
    seg("js:preludeEval", synth, prejs, "prejs", OverheadLayer::JsEngine, "[perf] prejs−synth (fp prelude)");
    seg("js:inlineScriptLoad", prejs, js_load, "js_load", OverheadLayer::JsEngine, "[perf] js_load−prejs");
    seg("net:subresourceFetch", js_load, subres_end, "fetched", OverheadLayer::Network, "[perf] fetched−js_load");
    seg("js:scriptExec", subres_end, scripts, "scripts", OverheadLayer::JsEngine, "[perf] scripts−fetched");
    // The DCL segment is the prelude's `__kyvelix_dcl()` chain plus two timer
    // pumps, all `eval_and_run_jobs` — JS-engine time, not Rust.
    seg("js:dclPump", scripts, dcl, "dcl", OverheadLayer::JsEngine, "[perf] dcl−scripts (prelude DCL chain)");
    seg("rust:iframeRegister", dcl, frames, "frames", OverheadLayer::Rust, "[perf] frames−dcl (frame-wait poll)");
    seg("rust:loadEventTail", frames, gc, "gc", OverheadLayer::Rust, "[perf] gc−frames (force-load + pump + gc)");
    // The commit line's own total runs past the last mark (the CDP event
    // synthesis and the counter read happen after `gc`), so the tail is its
    // own segment — otherwise the layers would not tile the timeline exactly.
    let commit_ms = commit.map(|c| c.total_ms).unwrap_or(0.0);
    seg(
        "rust:commitTail",
        gc,
        commit_ms,
        "gc",
        OverheadLayer::Rust,
        "[perf] total−gc (event synthesis)",
    );

    // ---- post-commit CDP-side work ------------------------------------------
    let nav_end_ms = (nav_start_ms + t.navigate_rtt_ms).max(commit_end_ms);
    // KYVELIX-W375A: these two legacy harness-wait rows (paint poll after
    // navigate, fixed settle window before final RSS) are the overhead the
    // scraping benchmark removes. The clean scraping path
    // (`kyvelix-scrape`, `kyvelix-phases` without `--legacy-waits`) stops
    // when the requested extraction predicate is true and never sleeps a
    // settle window; it passes the extraction-ready instant as `first_paint_ms`
    // (and the immediate RSS sample as `settled_ms`), so both rows are 0 ms.
    // `--legacy-waits` reproduces the original waits as a reference.
    push("rust:firstPaint", nav_end_ms, t.first_paint_ms.max(nav_end_ms), t.first_paint_ms - nav_end_ms, rss_at("firstPaint"), OverheadLayer::Rust, "legacy paint poll after navigate (W375A: replaced by extraction-ready)");
    push("rust:settle", t.first_paint_ms.max(nav_end_ms), t.settled_ms.max(t.first_paint_ms), t.settled_ms - t.first_paint_ms, rss_at("settled"), OverheadLayer::Rust, "legacy settle window before final RSS (W375A: removed in clean mode)");

    rows
}

// ===========================================================================
// KYVELIX-W338A: time vs CPU attribution (wall ms split by what the engine
// was actually doing — network wait, Rust CPU, JS-engine CPU, lifecycle wait,
// harness settle)
// ===========================================================================

/// What a slice of the wall timeline WAS, as opposed to which crate it lives
/// in. [`OverheadLayer`] answers "who wrote the code"; this answers "was the
/// engine computing, waiting on the network, or idling?" — the question a
/// 4 s page load with 1.3 s of CPU raises, and the one the previous
/// `net/rust/js-engine/cdp` split could not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverheadClass {
    /// (a) Wall time spent waiting for the network: the document fetch, the
    /// subresource fetches, and the unsegmented DNS/TCP/TLS lump.
    NetworkWait,
    /// (b) The engine's own Rust-side CPU: process boot, HTML parse, DOM
    /// synthesis, event synthesis — measured as `/proc/<pid>/stat` utime
    /// deltas, not as wall time.
    RustCpu,
    /// (c) Time inside the JS engine (script compile + eval + microtask
    /// pump), as reported by the engine's own `[perf]` commit marks.
    JsEngineCpu,
    /// (d) Wall time spent waiting on a lifecycle/timer event: the iframe
    /// frame-wait poll, the load-event tail, and the wait for first paint.
    LifecycleWait,
    /// (e) The harness's own settle window before the final RSS sample.
    HarnessSettle,
    /// (f) CDP protocol round trips on the harness side (kept as its own
    /// bucket so the five requested buckets plus this one tile the timeline
    /// exactly instead of being folded into "rust").
    HarnessProtocol,
}

impl OverheadClass {
    /// The stable lowercase label used in tables and JSON.
    pub fn label(self) -> &'static str {
        match self {
            OverheadClass::NetworkWait => "network-wait",
            OverheadClass::RustCpu => "rust-cpu",
            OverheadClass::JsEngineCpu => "js-engine-cpu",
            OverheadClass::LifecycleWait => "lifecycle-wait",
            OverheadClass::HarnessSettle => "harness-settle",
            OverheadClass::HarnessProtocol => "harness-protocol",
        }
    }

    /// The five buckets W338A asked to separate, in the order they are
    /// reported (the harness-protocol bucket is appended so the total is
    /// complete without being one of the requested five).
    pub const ORDER: [OverheadClass; 6] = [
        OverheadClass::NetworkWait,
        OverheadClass::RustCpu,
        OverheadClass::JsEngineCpu,
        OverheadClass::LifecycleWait,
        OverheadClass::HarnessSettle,
        OverheadClass::HarnessProtocol,
    ];
}

impl std::fmt::Display for OverheadClass {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.label())
    }
}

/// Which [`OverheadClass`] a wall-attribution layer belongs to.
///
/// The mapping is by layer name (stable, asserted by the unit tests) and
/// falls back to the layer's [`OverheadLayer`] so a NEW layer is classified
/// rather than dropped.
pub fn class_for_layer(layer: &str, category: OverheadLayer) -> OverheadClass {
    match layer {
        "net:documentFetch" | "net:subresourceFetch" | "net:dnsTcpTls" => OverheadClass::NetworkWait,
        "js:preludeEval" | "js:inlineScriptLoad" | "js:scriptExec" | "js:dclPump" => {
            OverheadClass::JsEngineCpu
        }
        "rust:iframeRegister" | "rust:loadEventTail" | "rust:firstPaint" => OverheadClass::LifecycleWait,
        "rust:settle" => OverheadClass::HarnessSettle,
        "engineBoot" | "rust:htmlParse" | "rust:domSynth" | "rust:commitTail" => OverheadClass::RustCpu,
        _ if layer.starts_with("cdp:") => OverheadClass::HarnessProtocol,
        _ => match category {
            OverheadLayer::Network => OverheadClass::NetworkWait,
            OverheadLayer::JsEngine => OverheadClass::JsEngineCpu,
            OverheadLayer::Cdp => OverheadClass::HarnessProtocol,
            OverheadLayer::Rust => OverheadClass::RustCpu,
        },
    }
}

/// The engine CPU counters sampled over one page run, plus the harness's own
/// spawn stamp so wall-window boundaries can be placed on the absolute
/// clock the tracer used.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CpuAttribution {
    /// The tracer series in arrival order (only changes recorded).
    pub series: Vec<CpuPoint>,
    /// UNIX-epoch µs stamped immediately BEFORE the engine spawn syscall —
    /// the same instant the wall timeline's 0 ms.
    pub spawn_epoch_us: u64,
}

impl CpuAttribution {
    pub fn new(series: Vec<CpuPoint>, spawn_epoch_us: u64) -> Self {
        Self {
            series,
            spawn_epoch_us,
        }
    }

    /// The total engine CPU (user+system ms) the whole run consumed.
    pub fn total_ms(&self) -> f64 {
        self.series
            .last()
            .map(|p| p.cpu.total_ms())
            .unwrap_or(0.0)
    }

    /// The engine CPU (user+system ms) burned inside a wall window given in
    /// HARNESS-relative ms (`[from_ms, to_ms]`, spawn = 0). `None` when no
    /// tracer sample covers the window.
    pub fn cpu_ms(&self, from_ms: f64, to_ms: f64) -> Option<f64> {
        self.cpu_delta(from_ms, to_ms).map(|c| c.total_ms())
    }

    /// [`CpuAttribution::cpu_ms`] split into user and system time.
    pub fn cpu_delta(&self, from_ms: f64, to_ms: f64) -> Option<CpuSample> {
        let (lo, hi) = (from_ms.min(to_ms), from_ms.max(to_ms));
        let from_us = self.spawn_epoch_us.saturating_add((lo * 1000.0) as u64);
        let to_us = self.spawn_epoch_us.saturating_add((hi * 1000.0) as u64);
        cpu_delta_in_series(&self.series, from_us, to_us)
    }

    /// The engine CPU burned in `[from_ms, to_ms]` as a fraction of the
    /// window's wall width (0 when the window has no width).
    pub fn cpu_fraction(&self, from_ms: f64, to_ms: f64) -> f64 {
        let width = (to_ms - from_ms).max(0.0);
        if width <= 0.0 {
            return 0.0;
        }
        self.cpu_ms(from_ms, to_ms).unwrap_or(0.0) / width
    }
}

/// One attributed slice of a page's timeline: its wall time, the engine's
/// OWN CPU burned inside it, the class of work it was, and the evidence the
/// wall number came from.
#[derive(Debug, Clone, PartialEq)]
pub struct TrafficRow {
    pub layer: &'static str,
    /// Wall time in the window (identical to the matching
    /// [`OverheadRow`] — the two tables tile the same timeline).
    pub wall_ms: f64,
    /// Engine user+system CPU inside the window; `None` when no tracer
    /// sample covers it (never a guessed 0).
    pub cpu_ms: Option<f64>,
    /// Engine user-mode CPU only (`utime` delta) — the kernel time is in
    /// [`TrafficRow::stime_ms`].
    pub utime_ms: Option<f64>,
    pub stime_ms: Option<f64>,
    pub class: OverheadClass,
    pub rss_mb: f64,
    pub source: &'static str,
}

impl TrafficRow {
    /// Wall time the engine did NOT spend on CPU inside this window
    /// (network wait, IPC wait, idle). `None` when the CPU is unknown.
    pub fn wait_ms(&self) -> Option<f64> {
        self.cpu_ms.map(|c| (self.wall_ms - c).max(0.0))
    }
}

/// Build the time-vs-CPU attribution for one page from the SAME segments the
/// wall attribution uses, attaching the tracer's CPU to each window.
///
/// The result answers "of the wall time in this layer, how much was the
/// engine's own CPU?" — so a 970 ms `net:documentFetch` with 2 ms of CPU is
/// a network wait, and a 12 ms `js:scriptExec` with 9 ms of CPU is JS
/// compute.
pub fn attribute_traffic_rows(
    t: &OverheadTimeline,
    commit: Option<&PerfCommit>,
    rss_at: impl Fn(&str) -> f64,
    cpu: &CpuAttribution,
) -> Vec<TrafficRow> {
    overhead_segments(t, commit, rss_at)
        .into_iter()
        .map(|s| {
            let delta = cpu.cpu_delta(s.from_ms, s.to_ms);
            TrafficRow {
                layer: s.layer,
                wall_ms: s.ms,
                cpu_ms: delta.map(|d| d.total_ms()),
                utime_ms: delta.map(|d| d.user_ms),
                stime_ms: delta.map(|d| d.system_ms),
                class: class_for_layer(s.layer, s.category),
                rss_mb: s.rss_mb,
                source: s.source,
            }
        })
        .collect()
}

/// One class-total row for the per-site traffic summary.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TrafficTotal {
    pub class: OverheadClass,
    pub wall_ms: f64,
    pub cpu_ms: f64,
    /// Wall time in the class's windows that was NOT engine CPU.
    pub wait_ms: f64,
    /// The class's peak engine RSS (MB) — the max over its rows.
    pub rss_mb: f64,
}

/// Sum the traffic rows per class: wall ms, engine CPU ms, the non-CPU wait,
/// and the peak RSS. `cpu_ms` only counts rows whose CPU was measurable, so
/// an unmeasurable window inflates `wait_ms` and never invents CPU.
pub fn traffic_class_totals(rows: &[TrafficRow]) -> Vec<TrafficTotal> {
    OverheadClass::ORDER
        .into_iter()
        .map(|class| {
            let mut wall = 0.0f64;
            let mut cpu = 0.0f64;
            let mut rss = 0.0f64;
            for r in rows.iter().filter(|r| r.class == class) {
                wall += r.wall_ms;
                cpu += r.cpu_ms.unwrap_or(0.0);
                rss = rss.max(r.rss_mb);
            }
            TrafficTotal {
                class,
                wall_ms: wall,
                cpu_ms: cpu,
                wait_ms: (wall - cpu).max(0.0),
                rss_mb: rss,
            }
        })
        .collect()
}

/// Render the detailed time-vs-CPU table: one row per timeline slice with
/// its wall time, the engine's utime/stime/CPU delta, the wait (wall − CPU),
/// the class and the evidence.
pub fn render_traffic_table(rows: &[TrafficRow]) -> String {
    let mut out = String::new();
    out.push_str(
        "layer                  |  wall ms |  utime ms |  stime ms |    cpu ms |   wait ms | class           | source\n",
    );
    out.push_str(
        "-----------------------+----------+-----------+-----------+-----------+-----------+-----------------+--------\n",
    );
    let cell = |v: Option<f64>| match v {
        Some(x) => format!("{:>9.1}", x),
        None => format!("{:>9}", "-"),
    };
    for r in rows {
        out.push_str(&format!(
            "{:<22} | {:>8.1} | {} | {} | {} | {} | {:<15} | {}\n",
            r.layer,
            r.wall_ms,
            cell(r.utime_ms),
            cell(r.stime_ms),
            cell(r.cpu_ms),
            cell(r.wait_ms()),
            r.class.label(),
            r.source,
        ));
    }
    out.push_str(
        "-----------------------+----------+-----------+-----------+-----------+-----------+-----------------+--------\n",
    );
    for t in traffic_class_totals(rows) {
        out.push_str(&format!(
            "{:<22} | {:>8.1} | {:>9} | {:>9} | {:>9.1} | {:>9.1} | {:<15} | class total\n",
            format!("TOTAL {}", t.class.label()),
            t.wall_ms,
            "",
            "",
            t.cpu_ms,
            t.wait_ms,
            t.class.label(),
        ));
    }
    out
}

/// Render the per-site traffic summary: one row per site with the five
/// requested buckets (network wait, Rust CPU, JS-engine CPU, lifecycle wait,
/// harness settle) plus the harness-protocol column, and the engine CPU each
/// site's process actually consumed.
pub fn render_traffic_site_table(pages: &[PageTraffic]) -> String {
    let mut out = String::new();
    out.push_str(
        "site                     |  wall ms | netwait ms | rustcpu ms |  jscpu ms | lifewait | settle ms | proto ms | engCPU ms\n",
    );
    out.push_str(
        "-------------------------+----------+------------+------------+-----------+----------+-----------+----------+----------\n",
    );
    for p in pages {
        let totals = traffic_class_totals(&p.rows);
        let ms = |class: OverheadClass| {
            totals
                .iter()
                .find(|t| t.class == class)
                .map(|t| t.wall_ms)
                .unwrap_or(0.0)
        };
        let cpu = |class: OverheadClass| {
            totals
                .iter()
                .find(|t| t.class == class)
                .map(|t| t.cpu_ms)
                .unwrap_or(0.0)
        };
        out.push_str(&format!(
            "{:<24} | {:>8.1} | {:>10.1} | {:>10.1} | {:>9.1} | {:>8.1} | {:>9.1} | {:>8.1} | {:>9.1}\n",
            truncate_url(&p.label, 24),
            p.wall_total_ms(),
            ms(OverheadClass::NetworkWait),
            cpu(OverheadClass::RustCpu),
            cpu(OverheadClass::JsEngineCpu),
            ms(OverheadClass::LifecycleWait),
            ms(OverheadClass::HarnessSettle),
            ms(OverheadClass::HarnessProtocol),
            p.engine_cpu_ms(),
        ));
    }
    out
}

/// One site's time-vs-CPU attribution (the row vector plus the evidence it
/// was built from, so the report can state the sample interval that bounds
/// every CPU number).
#[derive(Debug, Clone)]
pub struct PageTraffic {
    pub label: String,
    pub rows: Vec<TrafficRow>,
    /// The tracer's sample interval in ms — the error bound of every CPU
    /// number in `rows` (a delta is known only to have happened inside one
    /// interval between two samples).
    pub sample_interval_ms: f64,
    /// Whole-run engine CPU (user+system ms), independent of the tile
    /// arithmetic, as a cross-check on the class totals.
    pub run_cpu_ms: f64,
    /// Whole-run engine user-mode CPU (`utime`) — the Rust+JS user-side
    /// share, excluding kernel time.
    pub run_utime_ms: f64,
    pub final_rss_kb: u64,
    pub hwm_kb: u64,
    pub missing: Vec<&'static str>,
    /// The engine stack-probe verdict (which JS engine actually served the
    /// page), so a silently-fallen-back backend is visible.
    pub detected: &'static str,
}

impl PageTraffic {
    /// The whole run's wall total: the sum of the attributed slices (the
    /// timeline is non-overlapping by construction).
    pub fn wall_total_ms(&self) -> f64 {
        self.rows.iter().map(|r| r.wall_ms).sum()
    }

    /// Whole-run engine CPU (user+system ms).
    pub fn engine_cpu_ms(&self) -> f64 {
        self.run_cpu_ms
    }

    /// Engine CPU as a fraction of the run's wall time.
    pub fn cpu_fraction(&self) -> f64 {
        let wall = self.wall_total_ms();
        if wall <= 0.0 {
            return 0.0;
        }
        self.run_cpu_ms / wall
    }
}

/// Serialize one or more sites' traffic attribution to the wave-over-wave
/// JSON shape: the per-layer rows with CPU + class + evidence, the per-class
/// totals and the tracer's sample interval.
pub fn traffic_json(label: &str, pages: &[PageTraffic]) -> Value {
    json!({
        "label": label,
        "kind": "kyvelix-traffic",
        "wave": "KYVELIX-W338A",
        "pages": pages.iter().map(|p| json!({
            "label": p.label,
            "wall_total_ms": p.wall_total_ms(),
            "engine_cpu_ms": p.engine_cpu_ms(),
            "engine_utime_ms": p.run_utime_ms,
            "cpu_fraction": p.cpu_fraction(),
            "sample_interval_ms": p.sample_interval_ms,
            "final_rss_kb": p.final_rss_kb,
            "hwm_kb": p.hwm_kb,
            "missing": p.missing,
            "detected": p.detected,
            "rows": p.rows.iter().map(|r| json!({
                "layer": r.layer,
                "wall_ms": r.wall_ms,
                "cpu_ms": r.cpu_ms,
                "utime_ms": r.utime_ms,
                "stime_ms": r.stime_ms,
                "wait_ms": r.wait_ms(),
                "class": r.class.label(),
                "rss_mb": r.rss_mb,
                "source": r.source,
            })).collect::<Vec<_>>(),
            "class_totals": traffic_class_totals(&p.rows).iter()
                .map(|t| json!({
                    "class": t.class.label(),
                    "wall_ms": t.wall_ms,
                    "cpu_ms": t.cpu_ms,
                    "wait_ms": t.wait_ms,
                    "rss_mb": t.rss_mb,
                })).collect::<Vec<_>>(),
        })).collect::<Vec<_>>(),
    })
}

/// Serialize an overhead run (one or more sites, or a corpus) to the
/// wave-over-wave JSON shape: the per-layer rows with category + source, the
/// per-category totals, the boot marks, the engine's own commit/eval lines,
/// the per-request fetch table and the network summary.
pub fn overhead_json(label: &str, pages: &[PageOverhead]) -> Value {
    let site = |p: &PageOverhead| {
        json!({
            "label": p.label,
            "total_ms": p.total_ms(),
            "final_rss_kb": p.final_rss_kb,
            "hwm_kb": p.hwm_kb,
            "missing": p.missing,
            "rows": p.rows.iter().map(|r| json!({
                "layer": r.layer,
                "ms": r.ms,
                "rss_mb": r.rss_mb,
                "category": r.category.label(),
                "source": r.source,
            })).collect::<Vec<_>>(),
            "category_totals": overhead_category_totals(&p.rows).iter()
                .map(|(c, ms, rss)| json!({
                    "category": c.label(), "ms": ms, "rss_mb": rss,
                })).collect::<Vec<_>>(),
            "milestones": p.milestones.iter()
                .map(|(m, ms)| json!({ "milestone": m, "ms": ms })).collect::<Vec<_>>(),
            "spawn_epoch_us": p.spawn_epoch_us,
            "boot_marks": p.boot_marks.iter().map(|m| json!({
                "phase": m.phase, "ms": m.ms, "epoch_us": m.epoch_us,
            })).collect::<Vec<_>>(),
            "commit": p.commit.as_ref().map(|c| json!({
                "url": c.url,
                "html_bytes": c.html_bytes,
                "total_ms": c.total_ms,
                "net_fetches": c.net_fetches,
                "net_ms": c.net_ms,
                "marks": c.marks.iter().map(|(n, ms, mb)| json!({
                    "name": n, "ms": ms, "rss_mb": mb,
                })).collect::<Vec<_>>(),
            })),
            "eval": p.eval_line.as_ref().map(|e| json!({
                "scripts": e.scripts, "total_ms": e.total_ms, "bytes_kb": e.bytes_kb,
            })),
            "net_fetches": p.net_fetches.iter().map(|f| json!({
                "ms": f.ms, "background": f.background, "url": f.url,
            })).collect::<Vec<_>>(),
            "engine_cpu_ms": p.engine_cpu_ms(),
            "engine_utime_ms": p.engine_utime_ms(),
            "cpu_sample_interval_ms": p.cpu_sample_interval_ms,
            "traffic": p.traffic.iter().map(|r| json!({
                "layer": r.layer,
                "wall_ms": r.wall_ms,
                "cpu_ms": r.cpu_ms,
                "utime_ms": r.utime_ms,
                "stime_ms": r.stime_ms,
                "wait_ms": r.wait_ms(),
                "class": r.class.label(),
                "rss_mb": r.rss_mb,
                "source": r.source,
            })).collect::<Vec<_>>(),
            "traffic_class_totals": traffic_class_totals(&p.traffic).iter()
                .map(|t| json!({
                    "class": t.class.label(),
                    "wall_ms": t.wall_ms,
                    "cpu_ms": t.cpu_ms,
                    "wait_ms": t.wait_ms,
                    "rss_mb": t.rss_mb,
                })).collect::<Vec<_>>(),
            "net_summary": {
                "requests": p.net_summary.requests,
                "failed": p.net_summary.failed,
                "encoded_bytes": p.net_summary.encoded_bytes,
                "by_type": p.net_summary.by_type.iter()
                    .map(|(t, n)| json!({ "type": t, "count": n })).collect::<Vec<_>>(),
            },
        })
    };
    json!({
        "label": label,
        "kind": "kyvelix-overhead",
        "wave": "KYVELIX-W301A",
        "pages": pages.iter().map(site).collect::<Vec<_>>(),
        "aggregate": aggregate_overhead(pages).iter().map(|a| json!({
            "layer": a.layer,
            "category": a.category.label(),
            "n": a.n,
            "median_ms": a.median_ms,
            "p95_ms": a.p95_ms,
            "median_rss_mb": a.median_rss_mb,
            "p95_rss_mb": a.p95_rss_mb,
        })).collect::<Vec<_>>(),
    })
}

/// Per-category (ms, peak RSS MB) totals over the rows, in a fixed category
/// order so two runs diff line by line.
pub fn overhead_category_totals(rows: &[OverheadRow]) -> Vec<(OverheadLayer, f64, f64)> {
    const ORDER: [OverheadLayer; 4] = [
        OverheadLayer::Network,
        OverheadLayer::Rust,
        OverheadLayer::JsEngine,
        OverheadLayer::Cdp,
    ];
    ORDER
        .into_iter()
        .map(|cat| {
            let ms = rows
                .iter()
                .filter(|r| r.category == cat)
                .map(|r| r.ms)
                .sum();
            let rss = rows
                .iter()
                .filter(|r| r.category == cat)
                .map(|r| r.rss_mb)
                .fold(0.0f64, f64::max);
            (cat, ms, rss)
        })
        .collect()
}

/// The whole-run total: the sum of every attributed layer (the timeline is
/// non-overlapping by construction, so this is the spawn→settled wall time).
pub fn overhead_total_ms(rows: &[OverheadRow]) -> f64 {
    rows.iter().map(|r| r.ms).sum()
}

/// One page's overhead attribution (the row vector plus the raw evidence it
/// was built from, so the report can print the boot breakdown, the
/// per-request fetch table and the engine's own commit line verbatim).
#[derive(Debug, Clone)]
pub struct PageOverhead {
    pub label: String,
    pub rows: Vec<OverheadRow>,
    /// KYVELIX-W338A: the same timeline as `rows` but with the engine's own
    /// CPU per slice (network wait / Rust CPU / JS-engine CPU / lifecycle
    /// wait / harness settle).
    pub traffic: Vec<TrafficRow>,
    /// The CPU tracer's series for this run (empty when the process could
    /// not be sampled at all).
    pub cpu_series: Vec<CpuPoint>,
    /// The tracer's sample interval in ms — the error bound of every CPU
    /// number in `traffic`.
    pub cpu_sample_interval_ms: f64,
    pub boot_marks: Vec<BootMark>,
    pub commit: Option<PerfCommit>,
    pub eval_line: Option<PerfEval>,
    pub net_fetches: Vec<NetFetch>,
    pub net_summary: NetRequestSummary,
    /// `(milestone, elapsed ms since spawn)` for the lifecycle events.
    pub milestones: Vec<(&'static str, f64)>,
    /// The harness's own spawn stamp (UNIX-epoch µs), so the boot table can
    /// show the spawn → main-entry gap the engine's own clock cannot see.
    pub spawn_epoch_us: u64,
    pub final_rss_kb: u64,
    pub hwm_kb: u64,
    pub missing: Vec<&'static str>,
    /// The stack-probe verdict: which JS engine actually served the page.
    pub detected: &'static str,
}

impl PageOverhead {
    pub fn total_ms(&self) -> f64 {
        overhead_total_ms(&self.rows)
    }

    /// Whole-run engine CPU (user+system ms) read straight off the tracer
    /// series, NOT summed from the per-slice attributions: the two agree
    /// only when the series is complete, so keeping them apart makes a
    /// sampling gap visible.
    pub fn engine_cpu_ms(&self) -> f64 {
        self.cpu_series
            .last()
            .map(|p| p.cpu.total_ms())
            .unwrap_or(0.0)
    }

    /// Whole-run engine user-mode CPU (`utime`) — the user-side share of the
    /// process, excluding kernel time.
    pub fn engine_utime_ms(&self) -> f64 {
        self.cpu_series
            .last()
            .map(|p| p.cpu.user_ms)
            .unwrap_or(0.0)
    }

    /// Fold this page into the compact per-site traffic shape used by
    /// [`render_traffic_site_table`] and [`traffic_json`].
    pub fn traffic_summary(&self) -> PageTraffic {
        PageTraffic {
            label: self.label.clone(),
            rows: self.traffic.clone(),
            sample_interval_ms: self.cpu_sample_interval_ms,
            run_cpu_ms: self.engine_cpu_ms(),
            run_utime_ms: self.engine_utime_ms(),
            final_rss_kb: self.final_rss_kb,
            hwm_kb: self.hwm_kb,
            missing: self.missing.clone(),
            detected: self.detected,
        }
    }
}

/// Per-layer aggregate across overhead pages: how many pages produced the
/// layer, the median/p95 of its ms and of the RSS sampled there. Layer order
/// follows first-seen order (the first page's row order).
#[derive(Debug, Clone)]
pub struct OverheadAggregate {
    pub layer: &'static str,
    pub category: OverheadLayer,
    pub n: usize,
    pub median_ms: f64,
    pub p95_ms: f64,
    pub median_rss_mb: f64,
    pub p95_rss_mb: f64,
}

/// Aggregate per-layer stats across `--overhead --corpus` pages.
pub fn aggregate_overhead(pages: &[PageOverhead]) -> Vec<OverheadAggregate> {
    let mut order: Vec<(&'static str, OverheadLayer)> = Vec::new();
    let mut times: Vec<Vec<f64>> = Vec::new();
    let mut rss: Vec<Vec<f64>> = Vec::new();
    for page in pages {
        for r in &page.rows {
            let idx = match order.iter().position(|(l, _)| *l == r.layer) {
                Some(i) => i,
                None => {
                    order.push((r.layer, r.category));
                    times.push(Vec::new());
                    rss.push(Vec::new());
                    order.len() - 1
                }
            };
            times[idx].push(r.ms);
            rss[idx].push(r.rss_mb);
        }
    }
    order
        .into_iter()
        .enumerate()
        .map(|(i, (layer, category))| OverheadAggregate {
            layer,
            category,
            n: times[i].len(),
            median_ms: median_f64(&times[i]),
            p95_ms: percentile_f64(&times[i], 95.0),
            median_rss_mb: median_f64(&rss[i]),
            p95_rss_mb: percentile_f64(&rss[i], 95.0),
        })
        .collect()
}

/// Render the per-layer corpus aggregate (median/p95 ms + RSS MB, category).
pub fn render_overhead_corpus_table(aggs: &[OverheadAggregate]) -> String {
    let mut out = String::new();
    out.push_str(
        "layer                  |   n | median ms |    p95 ms | median RSS MB | category\n",
    );
    out.push_str(
        "-----------------------+-----+-----------+-----------+---------------+---------\n",
    );
    for a in aggs {
        out.push_str(&format!(
            "{:<22} | {:>3} | {:>9.1} | {:>9.1} | {:>13.1} | {}\n",
            a.layer,
            a.n,
            a.median_ms,
            a.p95_ms,
            a.median_rss_mb,
            a.category.label(),
        ));
    }
    out
}

/// Render the per-request fetch detail (`[net]` lines): every fetch with its
/// measured ms, foreground/background flag and URL — the per-request HTTP
/// attribution the task asks for.
pub fn render_net_fetch_table(fetches: &[NetFetch]) -> String {
    let mut out = String::new();
    out.push_str("  ms | mode | url\n");
    out.push_str("-----+------+-----------------------------------------\n");
    let mut sorted: Vec<&NetFetch> = fetches.iter().collect();
    sorted.sort_by(|a, b| {
        b.ms
            .partial_cmp(&a.ms)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    for f in sorted {
        out.push_str(&format!(
            "{:>4.0} | {:<4} | {}\n",
            f.ms,
            if f.background { "bg" } else { "fg" },
            truncate_url(&f.url, 60),
        ));
    }
    out
}

/// Render the boot-mark breakdown: each engine boot phase with its
/// cumulative ms and the spawn→main-entry gap computed from the epoch stamp.
pub fn render_boot_mark_table(marks: &[BootMark], spawn_epoch_us: u64) -> String {
    let mut out = String::new();
    out.push_str("boot phase         |      ms |  note\n");
    out.push_str("-------------------+---------+-------------------------\n");
    if let Some(first) = marks.first() {
        if let Some(epoch_us) = first.epoch_us {
            let gap_ms = epoch_us.saturating_sub(spawn_epoch_us) as f64 / 1000.0;
            out.push_str(&format!(
                "{:<18} | {:>7.1} | bash -c + exec + dyn-link\n",
                "spawn→mainEntry", gap_ms
            ));
        }
    }
    let mut prev_ms = 0.0f64;
    for m in marks {
        out.push_str(&format!(
            "{:<18} | {:>7.1} | (+{:.1} ms, cumulative)\n",
            truncate_url(&m.phase, 18),
            m.ms,
            m.ms - prev_ms
        ));
        prev_ms = m.ms;
    }
    out
}

// ===========================================================================
// Tests
// ===========================================================================

#[cfg(test)]
mod tests {
    use super::*;

    // ---- /proc parsers -------------------------------------------------

    /// smaps_rollup parsing: the real file's shape (ONE aggregated `Rss:`
    /// line with a kB suffix) and the aggregate semantics that make it the
    /// right source for a whole-process budget.
    #[test]
    fn parse_smaps_rollup_reads_the_rss_line() {
        let text = "\
55cbb04a5000-55cbb1a4e000 rw-p 00000000 08:01 1234 /usr/bin/kyvelix
Size:             365000 kB
Rss:               20480 kB
Pss:               10240 kB
";
        assert_eq!(parse_smaps_rollup_rss_kb(text), Some(20480));
        // First match wins: a stray per-mapping Rss line before the rollup's
        // own must not be summed or overwritten.
        assert_eq!(parse_smaps_rollup_rss_kb("Rss:   6 kB\nRss: 120 kB\n"), Some(6));
        // No Rss line at all → None (the caller falls back to VmRSS).
        assert_eq!(parse_smaps_rollup_rss_kb("Size: 8 kB\nPss: 3 kB\n"), None);
        // Garbage value → None, never a panic.
        assert_eq!(parse_smaps_rollup_rss_kb("Rss:   not-a-number kB\n"), None);
    }

    /// /proc/<pid>/status field parsing for VmRSS/VmHWM.
    #[test]
    fn parse_status_field_reads_vmrss_and_vmhwm() {
        let text = "\
Name:\tkyvelix
State:\tS (sleeping)
VmSize:\t  365000 kB
VmRSS:\t   20480 kB
VmHWM:\t   30720 kB
Threads:\t12
";
        assert_eq!(parse_status_field_kb(text, "VmRSS"), Some(20480));
        assert_eq!(parse_status_field_kb(text, "VmHWM"), Some(30720));
        assert_eq!(parse_status_field_kb(text, "VmSwap"), None);
        // A prefix collision must not match: VmRSS is not VmRSSfoo.
        assert_eq!(parse_status_field_kb(text, "VmR"), None);
    }

    /// The live sampler works against THIS process (a real /proc read).
    #[test]
    fn read_rss_sample_works_on_the_current_process() {
        let sample = read_rss_sample(std::process::id()).expect("self /proc read");
        assert!(sample.rss_kb > 0, "rss: {}", sample.rss_kb);
        assert!(
            sample.hwm_kb >= sample.rss_kb,
            "hwm {} < rss {}",
            sample.hwm_kb,
            sample.rss_kb
        );
        // A dead pid yields None instead of an error.
        assert!(read_rss_sample(u32::MAX - 1).is_none());
    }

    // ---- data URL encoding ----------------------------------------------

    /// Every byte that is not unreserved is percent-encoded, so the engine's
    /// URL parser sees a clean data URL.
    #[test]
    fn data_url_percent_encodes_html_punctuation() {
        let url = data_url("<html><body>x</body></html>");
        assert!(url.starts_with("data:text/html,"));
        assert!(!url.contains('<'), "raw < leaked: {}", url);
        assert!(!url.contains('>'), "raw > leaked: {}", url);
        assert!(url.contains("%3C"), "expected %3C: {}", url);
        // Unreserved characters stay readable.
        assert!(url.contains("html"), "unreserved chars must survive: {}", url);
        // A quote and a space are encoded.
        let q = data_url("a b\"c");
        assert!(q.contains("%20") && q.contains("%22"), "{}", q);
    }

    // ---- corpus ----------------------------------------------------------

    /// The default corpus is mixed: blank + data + fixture, and the fixture
    /// URLs point at the local fixture server port.
    #[test]
    fn default_corpus_is_mixed_and_uses_the_fixture_port() {
        let corpus = default_corpus(Some(9556));
        assert!(corpus.len() > SOAK_FIXTURE_PATHS.len());
        assert_eq!(corpus[0].kind, CorpusKind::Blank);
        assert_eq!(corpus[0].url, "about:blank");
        assert!(corpus.iter().any(|c| c.kind == CorpusKind::Data));
        let fixtures: Vec<_> = corpus
            .iter()
            .filter(|c| c.kind == CorpusKind::Fixture)
            .collect();
        assert_eq!(fixtures.len(), SOAK_FIXTURE_PATHS.len());
        for f in &fixtures {
            assert!(
                f.url.starts_with("http://127.0.0.1:9556/"),
                "fixture url: {}",
                f.url
            );
        }
        // Without a fixture server the corpus degrades to offline-only.
        let offline = default_corpus(None);
        assert!(offline.iter().all(|c| c.kind != CorpusKind::Fixture));
        assert_eq!(offline.len(), 1 + data_corpus().len());
    }

    /// Every fixture path in the corpus must exist in the vendored WPT tree —
    /// a typo here would silently soak against 404s.
    #[test]
    fn soak_fixture_paths_exist_in_the_vendored_wpt_tree() {
        // KYVELIX-WKA105: the root is DERIVED (binary ascent / build tree), not
        // read from the CWD. The old `Path::new("third_party/wpt")` + silent
        // early `return` meant this assertion simply did not run whenever the
        // test binary's CWD was not the workspace root.
        let root_buf = crate::wpt_paths::derive_wpt_root_lossy();
        let root = root_buf.as_path();
        assert!(
            root.join("resources").is_dir(),
            "cannot derive the vendored WPT corpus root (got {})",
            root.display()
        );
        if !root.exists() {
            // Unreachable now that the root is asserted above; kept as a guard
            // for a build tree that was moved after compilation.
            return;
        }
        for path in SOAK_FIXTURE_PATHS {
            assert!(
                root.join(path).exists(),
                "soak fixture missing from third_party/wpt: {}",
                path
            );
        }
    }

    // ---- table + verdict -------------------------------------------------

    fn row(idx: usize, rss_kb: u64, nodes: u64, timeout: bool) -> TabRow {
        TabRow {
            idx,
            target: format!("TGT{:05}", idx),
            kind: if idx % 3 == 0 {
                CorpusKind::Fixture
            } else {
                CorpusKind::Data
            },
            url: "http://127.0.0.1:9556/dom/attributes-are-nodes.html".to_string(),
            rss_kb,
            delta_kb: 0,
            nodes,
            nav_ms: 42,
            nav_timeout: timeout,
        }
    }

    /// The table renders one line per tab plus the two header lines, and
    /// marks navigation timeouts inline.
    #[test]
    fn render_tab_table_has_a_line_per_tab_and_marks_timeouts() {
        let mut rows = vec![row(1, 1024, 10, false), row(2, 2048, 20, true)];
        // Attribute first: the table renders the marginal deltas.
        attribute_deltas(&mut rows, 1024);
        let table = render_tab_table(&rows);
        let lines: Vec<&str> = table.lines().collect();
        assert_eq!(lines.len(), 2 + rows.len(), "table:\n{}", table);
        assert!(table.contains("TGT00001"));
        assert!(table.contains("TGT00002"));
        assert!(table.contains("[NAV TIMEOUT]"));
        // RSS renders in MB, delta in kB (row 2 is +1024 kB over row 1).
        assert!(table.contains("1M"), "table:\n{}", table);
        assert!(table.contains("2M"), "table:\n{}", table);
        assert!(table.contains("1024k"), "table:\n{}", table);
    }

    /// URL truncation is char-safe and marks the cut.
    #[test]
    fn truncate_url_is_char_safe_and_marks_the_cut() {
        assert_eq!(truncate_url("short", 10), "short");
        let long = truncate_url(&"x".repeat(100), 10);
        assert_eq!(long.chars().count(), 10);
        assert!(long.ends_with('…'));
        // Multi-byte characters must not panic on the cut.
        let uni = truncate_url(&"日".repeat(100), 10);
        assert_eq!(uni.chars().count(), 10);
    }

    /// Marginal attribution: first row deltas against the baseline, later
    /// rows against the previous row, and a GC reclaim saturates at 0.
    #[test]
    fn attribute_deltas_computes_marginal_cost() {
        let mut rows = vec![row(1, 10_000, 5, false), row(2, 10_500, 6, false)];
        attribute_deltas(&mut rows, 9_800);
        assert_eq!(rows[0].delta_kb, 200);
        assert_eq!(rows[1].delta_kb, 500);
        // RSS went DOWN (GC): delta saturates at 0 instead of wrapping.
        let mut shrinking = vec![row(1, 10_000, 5, false), row(2, 9_000, 4, false)];
        attribute_deltas(&mut shrinking, 9_000);
        assert_eq!(shrinking[1].delta_kb, 0);
    }

    /// The budget verdict: pass at/under budget, fail over it, fail on
    /// missing tabs or navigation timeouts, and take the max of sampled RSS
    /// and the kernel high-water mark.
    #[test]
    fn evaluate_soak_applies_the_two_gb_budget() {
        let budget_gb = 2.0;
        let budget_kb = gib_to_kb(budget_gb);
        assert_eq!(budget_kb, 2 * 1024 * 1024);

        // Exactly at budget → pass (the gate is ≤, not <).
        let at = vec![row(1, budget_kb, 5, false)];
        let v = evaluate_soak(&at, 1, budget_gb, budget_kb);
        assert!(v.pass, "reasons: {:?}", v.reasons);
        assert_eq!(v.high_water_kb, budget_kb);

        // Over budget → fail with the MB numbers in the reason.
        let over = vec![row(1, budget_kb + 1024, 5, false)];
        let v = evaluate_soak(&over, 1, budget_gb, budget_kb + 1024);
        assert!(!v.pass);
        assert!(v.reasons[0].contains("high-water"), "{:?}", v.reasons);

        // A navigation timeout fails the soak even under budget.
        let t = vec![row(1, 1024, 5, true)];
        let v = evaluate_soak(&t, 1, budget_gb, 1024);
        assert!(!v.pass);
        assert_eq!(v.nav_timeouts, 1);

        // Fewer tabs than requested fails.
        let v = evaluate_soak(&[row(1, 1024, 5, false)], 100, budget_gb, 1024);
        assert!(!v.pass);
        assert_eq!(v.tabs_opened, 1);

        // The kernel high-water mark wins when it exceeds the last sample.
        let rows = vec![row(1, 1024, 5, false), row(2, 2048, 6, false)];
        let v = evaluate_soak(&rows, 2, budget_gb, 4096);
        assert_eq!(v.high_water_kb, 4096);
    }

    /// GiB → KiB conversion is exact for the §12 numbers.
    #[test]
    fn gib_to_kb_is_exact() {
        assert_eq!(gib_to_kb(2.0), 2_097_152);
        assert_eq!(gib_to_kb(0.5), 524_288);
    }

    // ---- KYVELIX-W292A: phase-timing helpers ------------------------------

    fn sample(phase: &'static str, elapsed_ms: f64, rss_kb: u64) -> PhaseSample {
        PhaseSample {
            phase,
            elapsed_ms,
            delta_ms: 0.0,
            rss_kb,
            cpu_ms: 0.0,
        }
    }

    /// Deltas chain off the previous sample; the first deltas against 0 and a
    /// non-monotonic clock reading saturates at 0 instead of going negative.
    #[test]
    fn attribute_phase_deltas_chains_and_saturates() {
        let mut samples = vec![
            sample("boot", 12.0, 1024),
            sample("createTarget", 20.0, 2048),
            sample("navigate", 35.0, 4096),
        ];
        attribute_phase_deltas(&mut samples);
        assert_eq!(samples[0].delta_ms, 12.0);
        assert_eq!(samples[1].delta_ms, 8.0);
        assert_eq!(samples[2].delta_ms, 15.0);

        let mut backwards = vec![sample("a", 10.0, 1), sample("b", 4.0, 1)];
        attribute_phase_deltas(&mut backwards);
        assert_eq!(backwards[1].delta_ms, 0.0);
    }

    /// The table renders one fixed-width line per sample with ms, delta and
    /// MB columns.
    #[test]
    fn render_phase_table_has_a_header_and_one_row_per_sample() {
        let mut samples = vec![sample("boot", 1_637.0, 3_145_728), sample("firstPaint", 2_621.0, 3_670_016)];
        attribute_phase_deltas(&mut samples);
        let table = render_phase_table(&samples);
        let lines: Vec<&str> = table.lines().collect();
        assert_eq!(lines.len(), 4, "header + rule + 2 rows: {:?}", lines);
        assert!(lines[0].contains("phase"), "{:?}", lines[0]);
        assert!(lines[0].contains("RSS MB"), "{:?}", lines[0]);
        assert!(lines[2].contains("boot"));
        assert!(lines[2].contains("1637.0"), "{:?}", lines[2]);
        assert!(lines[2].contains("3072.0"), "RSS in MB: {:?}", lines[2]);
        assert!(lines[3].contains("firstPaint"));
        assert!(lines[3].contains("984.0"), "delta in ms: {:?}", lines[3]);
    }

    /// The paint-poll reader takes `result.value` as a number and rejects
    /// every other shape (error, missing result, non-number value) so a
    /// failed evaluate can never look like a paint.
    #[test]
    fn evaluate_number_and_is_painted_read_result_value() {
        let painted = json!({ "result": { "type": "number", "value": 3 } });
        assert_eq!(evaluate_number(&painted), Some(3.0));
        assert!(is_painted(&painted));

        let empty = json!({ "result": { "type": "number", "value": 0 } });
        assert!(!is_painted(&empty));

        // An error response (no `result`) is not a paint.
        assert_eq!(evaluate_number(&json!({ "error": { "code": -32603 } })), None);
        assert!(!is_painted(&json!({ "error": { "code": -32603 } })));

        // A non-number result value is not a paint either.
        let weird = json!({ "result": { "type": "string", "value": "3" } });
        assert_eq!(evaluate_number(&weird), None);
        assert!(!is_painted(&weird));

        // A missing `value` (undefined) is not a paint.
        assert!(!is_painted(&json!({ "result": { "type": "undefined" } })));
    }

    /// Stack classification names the engine family from its frame format:
    /// QuickJS-ng formats V8-style, JavaScriptCore uses `fn@url:line`.
    #[test]
    fn classify_engine_stack_names_the_backend() {
        assert_eq!(
            classify_engine_stack("TypeError: Cannot read property 'x' of null\n    at <anonymous>:1:9"),
            "quickjs"
        );
        assert_eq!(
            classify_engine_stack("TypeError: undefined is not an object\nglobal code@http://127.0.0.1:8000/:1:9"),
            "jsc"
        );
        assert_eq!(classify_engine_stack("some other error text"), "unknown");
        assert_eq!(classify_engine_stack(""), "unknown");
    }

    /// Burst lookup: by method, narrowed to a session (an event with no
    /// sessionId counts as a browser-level broadcast and matches any).
    #[test]
    fn find_burst_event_matches_method_and_session() {
        let ev = |method: &str, session: Option<&str>| BurstEvent {
            msg: json!({ "method": method, "sessionId": session }),
            arrived_after_ms: 0.0,
        };
        let events = vec![
            ev("Target.attachedToTarget", None),
            ev("Page.frameStartedLoading", Some("S1")),
            ev("Page.loadEventFired", Some("S2")),
        ];
        assert!(find_burst_event(&events, "Page.frameStartedLoading", None).is_some());
        assert!(find_burst_event(&events, "Page.frameStartedLoading", Some("S1")).is_some());
        assert!(find_burst_event(&events, "Page.frameStartedLoading", Some("S2")).is_none());
        // No sessionId on the event → matches any requested session.
        assert!(find_burst_event(&events, "Target.attachedToTarget", Some("S9")).is_some());
        assert!(find_burst_event(&events, "Page.nope", None).is_none());
    }

    /// Early stop: complete only when every requested method has arrived;
    /// an empty `until` never completes (quiet window only).
    #[test]
    fn burst_complete_requires_every_method() {
        let ev = |method: &str| BurstEvent {
            msg: json!({ "method": method }),
            arrived_after_ms: 0.0,
        };
        let partial = vec![ev("Page.frameStartedLoading")];
        assert!(!burst_complete(&partial, &["Page.frameStartedLoading", "Page.loadEventFired"]));
        assert!(!burst_complete(&partial, &[]));

        let full = vec![
            ev("Page.frameStartedLoading"),
            ev("Page.domContentEventFired"),
            ev("Page.loadEventFired"),
        ];
        assert!(burst_complete(&full, &["Page.frameStartedLoading", "Page.loadEventFired"]));
        assert!(burst_complete(&full, &["Page.domContentEventFired"]));
    }

    // ---- KYVELIX-W294A: corpus aggregation --------------------------------

    fn w294a_page(
        path: &str,
        samples: Vec<PhaseSample>,
        final_rss_kb: u64,
        missing: Vec<&'static str>,
    ) -> PagePhases {
        PagePhases {
            path: path.to_string(),
            pid: 4242,
            detected: "quickjs",
            samples,
            final_rss_kb,
            hwm_kb: final_rss_kb + 512,
            missing,
        }
    }

    /// Linear interpolation (numpy `linear`): p50 of 1..=5 is 3, p95 sits
    /// 80% of the way from 4 to 5, the ends are the extremes, an empty list
    /// is 0, and out-of-range percentiles clamp.
    #[test]
    fn percentile_f64_interpolates_linearly() {
        assert_eq!(percentile_f64(&[], 50.0), 0.0);
        assert_eq!(percentile_f64(&[7.0], 95.0), 7.0);
        let v = [1.0, 2.0, 3.0, 4.0, 5.0];
        assert_eq!(percentile_f64(&v, 0.0), 1.0);
        assert_eq!(percentile_f64(&v, 50.0), 3.0);
        assert_eq!(percentile_f64(&v, 100.0), 5.0);
        // rank = 0.95 * 4 = 3.8 → 4 + 0.8 * (5 - 4) = 4.8.
        assert!((percentile_f64(&v, 95.0) - 4.8).abs() < 1e-9);
        // Unsorted input is sorted first.
        let u = [5.0, 1.0, 4.0, 2.0, 3.0];
        assert_eq!(percentile_f64(&u, 50.0), 3.0);
        // Out-of-range p clamps instead of wrapping.
        assert_eq!(percentile_f64(&v, -10.0), 1.0);
        assert_eq!(percentile_f64(&v, 150.0), 5.0);
        // median IS p50.
        assert_eq!(median_f64(&v), 3.0);
        assert_eq!(median_f64(&[]), 0.0);
    }

    /// KiB integers interpolate the same way and round to a whole KiB.
    #[test]
    fn percentile_u64_rounds_to_whole_kib() {
        let v = [1024u64, 2048, 3072];
        assert_eq!(median_u64(&v), 2048);
        assert_eq!(percentile_u64(&v, 0.0), 1024);
        assert_eq!(percentile_u64(&v, 100.0), 3072);
        assert_eq!(median_u64(&[]), 0);
        // rank 0.75 → 1.75 KiB rounds to 2.
        assert_eq!(percentile_u64(&[1, 2], 75.0), 2);
    }

    /// Per-phase aggregation: lifecycle phase order, median/p95 over the
    /// pages that reached the phase, and a missing-phase count for the rest.
    #[test]
    fn aggregate_corpus_collects_per_phase_median_and_p95() {
        let mk = |path: &str, boot_ms: f64, rss: u64, painted: bool| {
            let mut samples = vec![
                sample("boot", boot_ms, rss),
                sample("createTarget", boot_ms + 5.0, rss + 1024),
            ];
            if painted {
                samples.push(sample("firstPaint", boot_ms + 20.0, rss + 4096));
            }
            let missing: Vec<&'static str> = if painted {
                vec![]
            } else {
                vec!["firstPaint"]
            };
            w294a_page(path, samples, rss + 4096, missing)
        };
        let pages = vec![
            mk("a.html", 2.0, 3072, true),
            mk("b.html", 4.0, 3584, true),
            mk("c.html", 6.0, 4096, false),
        ];
        let aggs = aggregate_corpus(&pages);
        let names: Vec<&str> = aggs.iter().map(|a| a.phase).collect();
        assert_eq!(names, vec!["boot", "createTarget", "firstPaint"]);

        let boot = &aggs[0];
        assert_eq!(boot.n, 3);
        assert_eq!(boot.median_ms, 4.0);
        // p95 of [2, 4, 6]: rank 1.9 → 4 + 0.9 * 2 = 5.8.
        assert!((boot.p95_ms - 5.8).abs() < 1e-9);
        assert_eq!(boot.median_rss_kb, 3584);
        assert_eq!(boot.missing_pages, 0);

        let paint = &aggs[2];
        assert_eq!(paint.n, 2);
        assert_eq!(paint.missing_pages, 1);
        // Only a (22.0) and b (24.0) painted.
        assert_eq!(paint.median_ms, 23.0);

        // An empty corpus aggregates to nothing instead of panicking.
        assert!(aggregate_corpus(&[]).is_empty());
    }

    /// Corpus totals: lifecycle time and settled RSS medians, plus the
    /// complete-page count and the zero-total edge case.
    #[test]
    fn corpus_totals_aggregate_lifecycle_and_rss() {
        let pages = vec![
            w294a_page(
                "a.html",
                vec![sample("boot", 2.0, 3072), sample("settled", 18.0, 8192)],
                8192,
                vec![],
            ),
            w294a_page(
                "b.html",
                vec![sample("boot", 4.0, 3584), sample("settled", 22.0, 9216)],
                9216,
                vec![],
            ),
        ];
        let t = corpus_totals(&pages);
        assert_eq!(t.pages, 2);
        assert_eq!(t.complete_pages, 2);
        assert_eq!(t.median_total_ms, 20.0);
        assert_eq!(t.p95_total_ms, 21.8);
        assert_eq!(t.median_rss_kb, 8704);
        assert_eq!(t.median_hwm_kb, 9216);

        // A page with no samples at all totals 0 and counts as incomplete.
        let broken = w294a_page("c.html", vec![], 0, vec!["boot"]);
        let t2 = corpus_totals(&[broken]);
        assert_eq!(t2.pages, 1);
        assert_eq!(t2.complete_pages, 0);
        assert_eq!(t2.median_total_ms, 0.0);
    }

    /// PagePhases helpers: total is the last sample's offset, complete is
    /// "no missing phases".
    #[test]
    fn page_phases_total_and_complete() {
        let empty = w294a_page("x.html", vec![], 0, vec!["boot"]);
        assert_eq!(empty.total_ms(), 0.0);
        assert!(!empty.complete());
        let full = w294a_page(
            "y.html",
            vec![sample("boot", 2.0, 1), sample("settled", 9.5, 2)],
            2,
            vec![],
        );
        assert_eq!(full.total_ms(), 9.5);
        assert!(full.complete());
    }

    /// The verdict passes only when every page observed every phase, and
    /// names the missing phases per page otherwise.
    #[test]
    fn evaluate_corpus_passes_only_when_every_page_is_complete() {
        let ok = w294a_page("a.html", vec![sample("boot", 1.0, 1)], 1, vec![]);
        let (pass, reasons) = evaluate_corpus(std::slice::from_ref(&ok));
        assert!(pass, "{:?}", reasons);
        assert!(reasons.is_empty());

        let bad = w294a_page(
            "b.html",
            vec![sample("boot", 1.0, 1)],
            1,
            vec!["firstPaint", "loadEventFired"],
        );
        let (pass, reasons) = evaluate_corpus(&[ok.clone(), bad]);
        assert!(!pass);
        assert_eq!(reasons.len(), 1);
        assert!(reasons[0].contains("b.html"), "{:?}", reasons);
        assert!(reasons[0].contains("firstPaint"), "{:?}", reasons);
    }

    /// Both corpus tables render one row per phase / per page, mark the
    /// pages that missed a phase, and show RSS in MB.
    #[test]
    fn render_corpus_tables_have_one_row_per_phase_and_page() {
        let pages = vec![
            w294a_page(
                "dom/a.html",
                vec![
                    sample("boot", 2.0, 3072),
                    sample("firstPaint", 18.0, 8192),
                ],
                8192,
                vec![],
            ),
            w294a_page(
                "dom/b.html",
                vec![sample("boot", 4.0, 3584)],
                9216,
                vec!["firstPaint"],
            ),
        ];
        let aggs = aggregate_corpus(&pages);

        let table = render_corpus_table(&aggs);
        let lines: Vec<&str> = table.lines().collect();
        assert_eq!(lines.len(), 2 + aggs.len(), "table:\n{}", table);
        assert!(lines[0].contains("median ms"), "{:?}", lines[0]);
        assert!(lines[0].contains("p95 RSS MB"), "{:?}", lines[0]);
        // firstPaint arrived on one page only → n=1 and a missing marker.
        let paint = lines
            .iter()
            .find(|l| l.contains("firstPaint"))
            .expect("firstPaint row");
        assert!(paint.contains("[1 missing]"), "{}", paint);
        // boot reached both pages → no marker.
        let boot = lines.iter().find(|l| l.contains("boot")).expect("boot row");
        assert!(!boot.contains("missing"), "{}", boot);

        let page_table = render_corpus_page_table(&pages);
        let plines: Vec<&str> = page_table.lines().collect();
        assert_eq!(plines.len(), 2 + pages.len(), "table:\n{}", page_table);
        assert!(page_table.contains("dom/a.html"));
        assert!(page_table.contains("dom/b.html"));
        // The incomplete page names its missing phase; the complete one
        // shows the placeholder.
        assert!(page_table.contains("firstPaint"), "{}", page_table);
        assert!(page_table.contains(" | -"), "{}", page_table);
        // RSS renders in MB (8192 KiB = 8.0 MB).
        assert!(page_table.contains("8.0"), "{}", page_table);
    }

    /// The JSON carries the label, the totals, the per-phase stats and the
    /// raw per-page rows — everything a wave-over-wave diff needs.
    #[test]
    fn corpus_json_carries_label_totals_phases_and_pages() {
        let pages = vec![w294a_page(
            "dom/a.html",
            vec![sample("boot", 2.0, 3072), sample("settled", 18.0, 8192)],
            8192,
            vec![],
        )];
        let aggs = aggregate_corpus(&pages);
        let totals = corpus_totals(&pages);
        let doc = corpus_json("wave-42", &pages, &aggs, &totals);

        assert_eq!(doc["label"].as_str(), Some("wave-42"));
        assert_eq!(doc["mode"].as_str(), Some("corpus"));
        assert_eq!(doc["pages_total"].as_u64(), Some(1));
        assert_eq!(doc["pages_complete"].as_u64(), Some(1));
        assert_eq!(doc["totals"]["median_total_ms"].as_f64(), Some(18.0));
        assert_eq!(doc["totals"]["median_rss_kb"].as_u64(), Some(8192));

        let phases = doc["phases"].as_array().expect("phases array");
        assert_eq!(phases.len(), 2);
        assert_eq!(phases[0]["phase"].as_str(), Some("boot"));
        assert_eq!(phases[0]["median_ms"].as_f64(), Some(2.0));
        assert_eq!(phases[0]["n"].as_u64(), Some(1));

        let pages_json = doc["pages"].as_array().expect("pages array");
        assert_eq!(pages_json.len(), 1);
        assert_eq!(pages_json[0]["path"].as_str(), Some("dom/a.html"));
        assert_eq!(pages_json[0]["final_rss_kb"].as_u64(), Some(8192));
        let samples = pages_json[0]["samples"].as_array().expect("samples array");
        assert_eq!(samples.len(), 2);
        assert_eq!(samples[1]["phase"].as_str(), Some("settled"));
        assert_eq!(samples[1]["elapsed_ms"].as_f64(), Some(18.0));
    }

    /// Every default corpus path must exist in the vendored WPT tree — a
    /// typo here would silently corpus-run against 404s.
    #[test]
    fn phases_corpus_paths_exist_in_the_vendored_wpt_tree() {
        // KYVELIX-WKA105: derived root (see the soak counterpart above) — the
        // old CWD-relative path plus silent `return` skipped the assertion.
        let root_buf = crate::wpt_paths::derive_wpt_root_lossy();
        let root = root_buf.as_path();
        assert!(
            root.join("resources").is_dir(),
            "cannot derive the vendored WPT corpus root (got {})",
            root.display()
        );
        for path in PHASES_CORPUS_PATHS {
            assert!(
                root.join(path).exists(),
                "phases corpus fixture missing from third_party/wpt: {}",
                path
            );
        }
        // No duplicates: a repeated page would double-count in the medians.
        let mut sorted: Vec<&str> = PHASES_CORPUS_PATHS.to_vec();
        let before = sorted.len();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(sorted.len(), before, "duplicate corpus path");
    }

    // ---- KYVELIX-W301A: overhead attribution --------------------------------

    /// Boot-mark parsing: cumulative ms, the optional epoch stamp, and the
    /// skip-everything-else rule (a `[perf]` line is not a boot mark).
    #[test]
    fn parse_boot_marks_reads_phase_ms_and_epoch() {
        let text = "\
[perf] create_target url=about:blank total=1.2ms
[boot] main_entry 0.512ms @1763000000000000
[boot] clap_parse 1.204ms @1763000000001204
[boot] tracing_init 3.900ms
garbage line
[boot] tokio_runtime_build 9.876ms @1763000000009876
";
        let marks = parse_boot_marks(text);
        assert_eq!(marks.len(), 4, "{:?}", marks);
        assert_eq!(marks[0].phase, "main_entry");
        assert_eq!(marks[0].ms, 0.512);
        assert_eq!(marks[0].epoch_us, Some(1763000000000000));
        assert_eq!(marks[1].phase, "clap_parse");
        assert_eq!(marks[1].epoch_us, Some(1763000000001204));
        // No epoch stamp → None, still parsed.
        assert_eq!(marks[2].phase, "tracing_init");
        assert_eq!(marks[2].epoch_us, None);
        assert_eq!(marks[3].phase, "tokio_runtime_build");
        // A line with a non-numeric ms field is skipped, never guessed.
        let bad = parse_boot_marks("[boot] main_entry notams\n");
        assert!(bad.is_empty());
        // Empty input → empty.
        assert!(parse_boot_marks("").is_empty());
    }

    /// Commit-line parsing: url/html/total, every phase mark in order, and
    /// the net counters — the exact shape the engine prints.
    #[test]
    fn parse_perf_commit_reads_marks_and_net_counters() {
        let line = "[perf] commit url=https://example.com/ html=1234B total=18.5ms parse=2.1ms/8.0MB synth=2.4ms/8.1MB prejs=2.6ms/8.1MB js_load=9.9ms/9.3MB scripts=14.2ms/9.4MB dcl=15.0ms/9.4MB frames=15.1ms/9.4MB gc=15.3ms/9.4MB net=3fetches/12ms";
        let c = parse_perf_commit(line).expect("commit line");
        assert_eq!(c.url, "https://example.com/");
        assert_eq!(c.html_bytes, 1234);
        assert_eq!(c.total_ms, 18.5);
        assert_eq!(c.net_fetches, 3);
        assert_eq!(c.net_ms, 12);
        let names: Vec<&str> = c.marks.iter().map(|(n, _, _)| n.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "parse", "synth", "prejs", "js_load", "scripts", "dcl", "frames", "gc"
            ]
        );
        assert_eq!(c.mark_ms("parse"), 2.1);
        assert_eq!(c.mark_rss_mb("parse"), 8.0);
        assert_eq!(c.mark_ms("js_load"), 9.9);
        // A mark the engine never printed reads 0.0 rather than panicking.
        assert_eq!(c.mark_ms("nope"), 0.0);
        assert_eq!(c.mark_rss_mb("nope"), 0.0);
        // Non-commit lines are None.
        assert!(parse_perf_commit("[perf] eval scripts=1 total=2.0ms bytes=1").is_none());
        assert!(parse_perf_commit("[net] 3ms fg https://x/").is_none());
        // A garbage numeric field is None, never a partial parse.
        assert!(parse_perf_commit("[perf] commit url=x html=notaB total=1ms").is_none());
    }

    /// Eval-line and net-line parsing.
    #[test]
    fn parse_perf_eval_and_net_fetch() {
        let e = parse_perf_eval("[perf] eval scripts=4 total=31.5ms bytes=128KB").expect("eval");
        assert_eq!(e.scripts, 4);
        assert_eq!(e.total_ms, 31.5);
        assert_eq!(e.bytes_kb, 128);
        assert!(parse_perf_eval("[perf] commit url=x total=1ms").is_none());

        let f = parse_net_fetch("[net]   12ms fg https://example.com/app.js").expect("net");
        assert_eq!(f.ms, 12.0);
        assert!(!f.background);
        assert_eq!(f.url, "https://example.com/app.js");
        let bg = parse_net_fetch("[net]  340ms bg https://example.com/heavy.js").expect("bg");
        assert!(bg.background);
        assert_eq!(bg.ms, 340.0);
        // An unknown mode or a missing URL is None.
        assert!(parse_net_fetch("[net] 5ms xx https://x/").is_none());
        assert!(parse_net_fetch("[net] 5ms fg").is_none());
        assert!(parse_net_fetch("[boot] main_entry 1ms").is_none());
    }

    /// Burst → per-request summary: distinct requestIds (redirect hops reuse
    /// one id), encoded bytes summed once per request, failed counted, types
    /// grouped in first-seen order.
    #[test]
    fn summarize_net_requests_counts_types_bytes_and_failures() {
        let ev = |method: &str, params: Value| BurstEvent {
            msg: json!({ "method": method, "params": params }),
            arrived_after_ms: 0.0,
        };
        let events = vec![
            ev(
                "Network.requestWillBeSent",
                json!({ "requestId": "L1", "type": "Document", "request": { "url": "https://x/" } }),
            ),
            // A redirect hop reuses the requestId (Chrome semantics).
            ev(
                "Network.requestWillBeSent",
                json!({ "requestId": "L1", "type": "Document", "request": { "url": "https://x/next" } }),
            ),
            ev(
                "Network.responseReceived",
                json!({ "requestId": "L1", "type": "Document" }),
            ),
            ev(
                "Network.dataReceived",
                json!({ "requestId": "L1", "dataLength": 1200, "encodedDataLength": 300 }),
            ),
            ev(
                "Network.loadingFinished",
                json!({ "requestId": "L1", "encodedDataLength": 1300 }),
            ),
            ev(
                "Network.requestWillBeSent",
                json!({ "requestId": "S1", "type": "Script", "request": { "url": "https://x/a.js" } }),
            ),
            ev(
                "Network.requestWillBeSent",
                json!({ "requestId": "S2", "type": "Script", "request": { "url": "https://x/b.js" } }),
            ),
            ev(
                "Network.loadingFailed",
                json!({ "requestId": "S2", "errorText": "net::ERR_CONNECTION_REFUSED" }),
            ),
            // A non-network event in the same burst is ignored.
            ev("Page.loadEventFired", json!({})),
        ];
        let s = summarize_net_requests(&events);
        assert_eq!(s.requests, 3, "L1 counted once across the redirect hop");
        assert_eq!(s.failed, 1);
        assert_eq!(s.encoded_bytes, 1300);
        assert_eq!(
            s.by_type,
            vec![("Document".to_string(), 2), ("Script".to_string(), 2)]
        );
        // An empty burst summarizes to zeroes.
        assert_eq!(summarize_net_requests(&[]), NetRequestSummary::default());
    }

    /// The overhead table renders one row per layer plus per-category totals,
    /// and the totals sum the rows' ms per category.
    #[test]
    fn render_overhead_table_has_rows_and_category_totals() {
        let rows = vec![
            OverheadRow {
                layer: "engineBoot",
                ms: 12.3,
                rss_mb: 3.2,
                category: OverheadLayer::Rust,
                source: "spawn→cdpReady",
            },
            OverheadRow {
                layer: "cdp:createTarget",
                ms: 0.4,
                rss_mb: 3.4,
                category: OverheadLayer::Cdp,
                source: "cdp round trip",
            },
            OverheadRow {
                layer: "net:documentFetch",
                ms: 41.0,
                rss_mb: 3.6,
                category: OverheadLayer::Network,
                source: "navigate rtt − commit",
            },
            OverheadRow {
                layer: "js:scriptEval",
                ms: 7.7,
                rss_mb: 4.1,
                category: OverheadLayer::JsEngine,
                source: "[perf] scripts−js_load",
            },
        ];
        let table = render_overhead_table(&rows);
        let lines: Vec<&str> = table.lines().collect();
        // header + rule + 4 rows + rule + 4 totals.
        assert_eq!(lines.len(), 2 + rows.len() + 1 + 4, "table:\n{}", table);
        assert!(lines[0].contains("category"), "{:?}", lines[0]);
        assert!(lines[0].contains("source"), "{:?}", lines[0]);
        assert!(table.contains("engineBoot"));
        assert!(table.contains("TOTAL rust"));
        assert!(table.contains("TOTAL network"));
        assert!(table.contains("TOTAL js-engine"));
        assert!(table.contains("TOTAL cdp"));

        let totals = overhead_category_totals(&rows);
        assert_eq!(totals.len(), 4);
        let rust = totals.iter().find(|(c, _, _)| *c == OverheadLayer::Rust).unwrap();
        assert_eq!(rust.1, 12.3);
        let net = totals.iter().find(|(c, _, _)| *c == OverheadLayer::Network).unwrap();
        assert_eq!(net.1, 41.0);
        // Peak RSS per category, not the sum.
        assert_eq!(rust.2, 3.2);
        // Whole-run total is the non-overlapping sum.
        assert_eq!(overhead_total_ms(&rows), 12.3 + 0.4 + 41.0 + 7.7);
        // Category labels are the stable strings the report keys on.
        assert_eq!(OverheadLayer::JsEngine.label(), "js-engine");
        assert_eq!(format!("{}", OverheadLayer::Cdp), "cdp");
    }

    /// Corpus aggregation over overhead pages: layer order from the first
    /// page, median/p95 over the pages that produced the layer.
    #[test]
    fn aggregate_overhead_collects_median_and_p95_per_layer() {
        let page = |label: &str, boot_ms: f64| PageOverhead {
            label: label.to_string(),
            rows: vec![
                OverheadRow {
                    layer: "engineBoot",
                    ms: boot_ms,
                    rss_mb: 3.0,
                    category: OverheadLayer::Rust,
                    source: "spawn→cdpReady",
                },
                OverheadRow {
                    layer: "net:documentFetch",
                    ms: boot_ms * 2.0,
                    rss_mb: 3.5,
                    category: OverheadLayer::Network,
                    source: "derived",
                },
            ],
            traffic: Vec::new(),
            cpu_series: Vec::new(),
            cpu_sample_interval_ms: 0.0,
            boot_marks: Vec::new(),
            commit: None,
            eval_line: None,
            net_fetches: Vec::new(),
            net_summary: NetRequestSummary::default(),
            milestones: Vec::new(),
            spawn_epoch_us: 1_700_000_000_000_000,
            final_rss_kb: 3584,
            hwm_kb: 4096,
            missing: Vec::new(),
            detected: "jsc",
        };
        let pages = vec![page("a", 10.0), page("b", 20.0), page("c", 30.0)];
        let aggs = aggregate_overhead(&pages);
        assert_eq!(aggs.len(), 2);
        assert_eq!(aggs[0].layer, "engineBoot");
        assert_eq!(aggs[0].n, 3);
        assert_eq!(aggs[0].median_ms, 20.0);
        // p95 of [10,20,30]: rank 1.9 → 20 + 0.9*10 = 29.
        assert!((aggs[0].p95_ms - 29.0).abs() < 1e-9);
        assert_eq!(aggs[1].category, OverheadLayer::Network);
        assert_eq!(aggs[1].median_ms, 40.0);

        let table = render_overhead_corpus_table(&aggs);
        assert!(table.contains("engineBoot"));
        assert!(table.contains("median ms"));
        assert!(table.contains("net:documentFetch"));
        // An empty corpus aggregates to nothing.
        assert!(aggregate_overhead(&[]).is_empty());
    }

    /// The boot-mark table shows the spawn→main-entry gap from the epoch
    /// stamp and each phase's cumulative + incremental cost.
    #[test]
    fn render_boot_mark_table_shows_the_spawn_gap() {
        let marks = vec![
            BootMark {
                phase: "main_entry".to_string(),
                ms: 0.5,
                epoch_us: Some(1_000_500),
            },
            BootMark {
                phase: "clap_parse".to_string(),
                ms: 1.2,
                epoch_us: Some(1_001_200),
            },
        ];
        let table = render_boot_mark_table(&marks, 1_000_000);
        assert!(table.contains("spawn→mainEntry"), "{}", table);
        // 1_000_500 − 1_000_000 µs = 0.5 ms.
        assert!(table.contains("0.5"), "{}", table);
        assert!(table.contains("main_entry"));
        assert!(table.contains("(+0.7"), "{}", table);
        // Without epoch stamps there is no gap row, and no panic.
        let no_epoch = render_boot_mark_table(
            &[BootMark {
                phase: "main_entry".to_string(),
                ms: 1.0,
                epoch_us: None,
            }],
            0,
        );
        assert!(!no_epoch.contains("spawn→mainEntry"));
    }

    /// A row's ms by layer name (panics when the layer is absent, so a
    /// renamed layer fails the test instead of silently reading 0).
    fn bare_row(rows: &[OverheadRow], layer: &str) -> f64 {
        rows.iter()
            .find(|r| r.layer == layer)
            .map(|r| r.ms)
            .unwrap_or_else(|| panic!("no row named {}", layer))
    }

    /// Row attribution: the CDP-side segments, the document-fetch lump and
    /// every commit-phase delta, non-overlapping and summing to the settled
    /// time. A missing commit line contributes zeros, never guesses.
    #[test]
    fn attribute_overhead_rows_splits_the_timeline_without_overlap() {
        let commit = parse_perf_commit(
            "[perf] commit url=https://x/ html=100B total=20.0ms parse=1.0ms/8.0MB synth=3.0ms/8.1MB prejs=4.0ms/8.1MB js_load=6.0ms/9.0MB prefetch=6.0ms/9.0MB fetched=14.0ms/9.2MB scripts=17.0ms/9.3MB dcl=18.0ms/9.3MB frames=18.5ms/9.3MB gc=19.0ms/9.3MB net=2fetches/8ms",
        )
        .expect("commit");
        let t = OverheadTimeline {
            boot_ms: 10.0,
            cdp_connect_ms: 1.0,
            cdp_enable_ms: 2.0,
            cdp_create_ms: 0.5,
            cdp_attach_ms: 0.4,
            cdp_probe_ms: 0.6,
            navigate_rtt_ms: 30.0, // 10 ms document fetch + 20 ms commit
            commit_ms: 20.0,
            load_event_ms: 44.0,
            first_paint_ms: 45.0,
            settled_ms: 145.0,
        };
        let rows = attribute_overhead_rows(&t, Some(&commit), |_| 3.0);
        let get = |layer: &str| {
            rows.iter()
                .find(|r| r.layer == layer)
                .map(|r| r.ms)
                .unwrap_or_else(|| panic!("no row {}", layer))
        };
        // CDP-side segments are the raw measured values.
        assert_eq!(get("engineBoot"), 10.0);
        assert_eq!(get("cdp:connect"), 1.0);
        assert_eq!(get("cdp:createTarget"), 0.5);
        // The navigate window splits into fetch + commit.
        assert_eq!(get("net:documentFetch"), 10.0);
        // DNS/TCP/TLS is an explicit zero row, not a hidden assumption.
        let dns = rows.iter().find(|r| r.layer == "net:dnsTcpTls").unwrap();
        assert_eq!(dns.ms, 0.0);
        assert_eq!(dns.category, OverheadLayer::Network);
        assert!(dns.source.contains("unsegmented"), "{}", dns.source);
        // Commit phases are mark-to-mark deltas.
        assert_eq!(get("rust:htmlParse"), 1.0);
        assert_eq!(get("rust:domSynth"), 2.0);
        assert_eq!(get("js:preludeEval"), 1.0);
        assert_eq!(get("js:inlineScriptLoad"), 2.0);
        assert_eq!(get("net:subresourceFetch"), 8.0);
        assert_eq!(get("js:scriptExec"), 3.0);
        assert_eq!(get("js:dclPump"), 1.0);
        assert_eq!(get("rust:iframeRegister"), 0.5);
        assert_eq!(get("rust:loadEventTail"), 0.5);
        // The commit line's total runs 1 ms past the last mark.
        assert_eq!(get("rust:commitTail"), 1.0);
        // Post-commit CDP-side work: the navigate window ends at
        // 10+1+2+0.5+0.4+0.6+30 = 44.5 ms, so paint at 45.0 is +0.5 ms.
        assert_eq!(get("rust:firstPaint"), 0.5);
        assert_eq!(get("rust:settle"), 100.0);
        // The rows tile the whole timeline exactly (load_event lands inside
        // the navigate window, so it is not a row of its own).
        let sum = overhead_total_ms(&rows);
        assert!((sum - t.settled_ms).abs() < 1e-9, "sum was {}", sum);
        // Categories: the network rows are the fetch lump + subresources.
        let totals = overhead_category_totals(&rows);
        let net = totals.iter().find(|(c, _, _)| *c == OverheadLayer::Network).unwrap();
        assert_eq!(net.1, 10.0 + 8.0);
        // The commit mark's own RSS is carried onto its row.
        assert_eq!(
            rows.iter().find(|r| r.layer == "rust:htmlParse").unwrap().rss_mb,
            8.0
        );
        // No commit line at all → every commit-phase row is 0, no panic.
        let bare = attribute_overhead_rows(
            &OverheadTimeline {
                boot_ms: 5.0,
                navigate_rtt_ms: 7.0,
                commit_ms: 0.0,
                first_paint_ms: 8.0,
                settled_ms: 108.0,
                ..OverheadTimeline::default()
            },
            None,
            |_| 2.0,
        );
        assert_eq!(bare_row(&bare, "net:documentFetch"), 7.0);
        assert_eq!(bare_row(&bare, "rust:htmlParse"), 0.0);
        assert_eq!(bare_row(&bare, "rust:settle"), 100.0);
    }

    /// The per-site table has one row per site with the per-category split.
    #[test]
    fn render_overhead_site_table_splits_categories_per_site() {
        let page = |label: &str, net_ms: f64, rust_ms: f64| PageOverhead {
            label: label.to_string(),
            rows: vec![
                OverheadRow {
                    layer: "net:documentFetch",
                    ms: net_ms,
                    rss_mb: 3.0,
                    category: OverheadLayer::Network,
                    source: "derived",
                },
                OverheadRow {
                    layer: "engineBoot",
                    ms: rust_ms,
                    rss_mb: 3.2,
                    category: OverheadLayer::Rust,
                    source: "spawn→banner",
                },
            ],
            traffic: Vec::new(),
            cpu_series: Vec::new(),
            cpu_sample_interval_ms: 0.0,
            boot_marks: Vec::new(),
            commit: None,
            eval_line: None,
            net_fetches: Vec::new(),
            net_summary: NetRequestSummary::default(),
            milestones: Vec::new(),
            spawn_epoch_us: 1_700_000_000_000_000,
            final_rss_kb: 4096,
            hwm_kb: 4096,
            missing: vec!["firstPaint"],
            detected: "jsc",
        };
        let pages = vec![page("https://a/", 40.0, 10.0), page("https://b/", 12.0, 9.0)];
        let table = render_overhead_site_table(&pages);
        let lines: Vec<&str> = table.lines().collect();
        assert_eq!(lines.len(), 2 + pages.len(), "{}", table);
        assert!(lines[0].contains("total ms"), "{:?}", lines[0]);
        assert!(lines[0].contains("net ms"), "{:?}", lines[0]);
        assert!(lines[0].contains("js ms"), "{:?}", lines[0]);
        // Site A: 40 net + 10 rust = 50 total, RSS 4.0 MB, missing firstPaint.
        assert!(lines[2].contains("https://a/"));
        assert!(lines[2].contains("50.0"), "{}", lines[2]);
        assert!(lines[2].contains("4.0"), "{}", lines[2]);
        assert!(lines[2].contains("firstPaint"), "{}", lines[2]);
        // A complete site shows "-" in the missing column.
        let mut complete = page("https://c/", 1.0, 1.0);
        complete.missing.clear();
        let t2 = render_overhead_site_table(&[complete]);
        assert!(t2.lines().last().unwrap().ends_with('-'), "{}", t2);
    }

    /// The overhead JSON carries the rows, the category totals, the boot
    /// marks, the commit line and the per-request fetch table.
    #[test]
    fn overhead_json_carries_rows_marks_and_fetches() {
        let page = PageOverhead {
            label: "https://x/".to_string(),
            rows: vec![OverheadRow {
                layer: "engineBoot",
                ms: 9.0,
                rss_mb: 3.0,
                category: OverheadLayer::Rust,
                source: "spawn→banner",
            }],
            boot_marks: vec![BootMark {
                phase: "main_entry".to_string(),
                ms: 0.5,
                epoch_us: Some(42),
            }],
            commit: parse_perf_commit("[perf] commit url=https://x/ html=7B total=1.0ms parse=0.5ms/3.0MB net=0fetches/0ms"),
            eval_line: parse_perf_eval("[perf] eval scripts=1 total=0.4ms bytes=1KB"),
            net_fetches: vec![NetFetch {
                ms: 3.0,
                background: false,
                url: "https://x/a.js".to_string(),
            }],
            net_summary: NetRequestSummary {
                requests: 2,
                failed: 0,
                encoded_bytes: 700,
                by_type: vec![("Document".to_string(), 1), ("Script".to_string(), 1)],
            },
            traffic: Vec::new(),
            cpu_series: Vec::new(),
            cpu_sample_interval_ms: 0.0,
            milestones: vec![("createTarget", 12.0)],
            spawn_epoch_us: 1_700_000_000_000_000,
            final_rss_kb: 3072,
            hwm_kb: 3072,
            missing: Vec::new(),
            detected: "jsc",
        };
        let doc = overhead_json("w301a", &[page]);
        assert_eq!(doc["kind"], "kyvelix-overhead");
        assert_eq!(doc["wave"], "KYVELIX-W301A");
        let p = &doc["pages"][0];
        assert_eq!(p["label"], "https://x/");
        assert_eq!(p["rows"][0]["layer"], "engineBoot");
        assert_eq!(p["rows"][0]["category"], "rust");
        assert_eq!(p["rows"][0]["source"], "spawn→banner");
        assert_eq!(p["category_totals"][1]["category"], "rust");
        assert_eq!(p["boot_marks"][0]["phase"], "main_entry");
        assert_eq!(p["boot_marks"][0]["epoch_us"], 42);
        assert_eq!(p["commit"]["html_bytes"], 7);
        assert_eq!(p["commit"]["marks"][0]["name"], "parse");
        assert_eq!(p["eval"]["scripts"], 1);
        assert_eq!(p["net_fetches"][0]["url"], "https://x/a.js");
        assert_eq!(p["net_summary"]["requests"], 2);
        assert_eq!(p["net_summary"]["by_type"][1]["count"], 1);
        assert_eq!(p["milestones"][0]["ms"], 12.0);
        assert_eq!(doc["aggregate"][0]["layer"], "engineBoot");
        assert_eq!(doc["aggregate"][0]["n"], 1);
    }

    /// The per-request fetch table sorts by ms (slowest first) and marks the
    /// background fetches.
    #[test]
    fn render_net_fetch_table_sorts_by_ms() {
        let fetches = vec![
            NetFetch {
                ms: 5.0,
                background: false,
                url: "https://x/fast.js".to_string(),
            },
            NetFetch {
                ms: 90.0,
                background: true,
                url: "https://x/slow.js".to_string(),
            },
        ];
        let table = render_net_fetch_table(&fetches);
        let lines: Vec<&str> = table.lines().collect();
        assert_eq!(lines.len(), 2 + fetches.len());
        let slow_line = lines.iter().position(|l| l.contains("slow.js")).unwrap();
        let fast_line = lines.iter().position(|l| l.contains("fast.js")).unwrap();
        assert!(slow_line < fast_line, "slowest first: {}", table);
        assert!(lines[slow_line].contains("bg"));
        assert!(lines[fast_line].contains("fg"));
    }
    // ---- KYVELIX-W338A: /proc CPU sampling --------------------------------

    /// /proc/<pid>/stat CPU parsing: `utime`/`stime` at fields 14/15, ticks
    /// converted at the caller's HZ, and the `comm` parenthesis trick (a
    /// comm containing a `)` must not shift the field split).
    #[test]
    fn parse_stat_cpu_ms_reads_utime_and_stime() {
        // pid 1234, comm "kyvelix", then state ppid pgrp session tty tpgid
        // flags minflt cminflt majflt cmajflt utime stime ...
        let text = "1234 (kyvelix) S 1 1234 1234 0 -1 4194560 100 0 0 0 42 17 0 0 0 0 0";
        let cpu = parse_stat_cpu_ms(text, CLK_TCK_HZ).expect("cpu parse");
        assert_eq!(cpu.user_ms, 420.0); // 42 ticks at 100 Hz
        assert_eq!(cpu.system_ms, 170.0);
        assert_eq!(cpu.total_ms(), 590.0);
        // A comm with a space AND a closing paren: the split must use the
        // LAST ')', so the field numbering still lines up.
        let spaced = "9 (weird ) name) R 2 9 9 0 -1 0 1 0 0 0 10 20 0 0 0 0 0";
        let cpu2 = parse_stat_cpu_ms(spaced, CLK_TCK_HZ).expect("spaced comm");
        assert_eq!(cpu2.user_ms, 100.0);
        assert_eq!(cpu2.system_ms, 200.0);
        // A different HZ is honoured (the parser takes it, never assumes).
        let at_1k = parse_stat_cpu_ms(text, 1000).expect("hz arg");
        assert_eq!(at_1k.user_ms, 42.0);
        // No ')', a truncated tail or garbage ticks → None, never a panic.
        assert!(parse_stat_cpu_ms("1234 kyvelix S 1", CLK_TCK_HZ).is_none());
        assert!(parse_stat_cpu_ms("1234 (k) S 1 2 3 4 5 6 7 8 9 x y", CLK_TCK_HZ).is_none());
    }

    /// The live sampler works against THIS process (a real /proc read), and a
    /// dead pid yields None instead of an error.
    #[test]
    fn read_cpu_sample_works_on_the_current_process() {
        let before = read_cpu_sample(std::process::id()).expect("self /proc read");
        // Burn user CPU by WALL TIME, not iteration count: /proc accounts
        // CPU in 10 ms ticks (USER_HZ=100), so a loop that finishes in under
        // one tick moves no counter at all — which is exactly how this test
        // first failed.
        let burn_start = Instant::now();
        let mut acc = 0u64;
        let mut i = 0u64;
        while burn_start.elapsed() < Duration::from_millis(80) {
            for _ in 0..1_000_000u64 {
                i = i.wrapping_add(1);
                acc = acc.wrapping_add(i.wrapping_mul(31));
            }
        }
        std::hint::black_box(acc);
        let after = read_cpu_sample(std::process::id()).expect("self /proc read");
        // The DELTA is what the attribution uses, so that is what has to be
        // positive (an absolute read can legitimately still be 0 ticks).
        let delta = after.since(&before);
        assert!(
            delta.total_ms() > 0.0,
            "busy loop produced no CPU: before {:?} after {:?}",
            before,
            after
        );
        assert!(
            after.total_ms() >= delta.total_ms(),
            "delta {:?} exceeded the total {:?}",
            delta,
            after
        );
        // A reused/absent pid never reports negative CPU: a self-delta is 0,
        // a zero baseline reproduces the reading, and a counter that went
        // BACKWARDS (pid reuse) saturates at 0 instead of going negative.
        let zero = CpuSample::default();
        assert_eq!(after.since(&after).total_ms(), 0.0);
        assert_eq!(after.since(&zero).total_ms(), after.total_ms());
        assert_eq!(zero.since(&after).total_ms(), 0.0);
        assert!(read_cpu_sample(u32::MAX - 1).is_none());
    }

    /// CPU-in-window attribution: a delta is credited to the window in
    /// proportion to the sampled interval the window covers; an uncovered
    /// window stays `None` rather than becoming a free 0.
    #[test]
    fn cpu_ms_in_series_credits_the_overlapping_share() {
        let base = 1_700_000_000_000_000u64;
        let pt = |ms: u64, user: f64, sys: f64| CpuPoint {
            epoch_us: base + ms * 1000,
            cpu: CpuSample {
                user_ms: user,
                system_ms: sys,
            },
        };
        // Two samples 10 ms apart with 10 ms of CPU between them.
        let series = vec![pt(0, 0.0, 0.0), pt(10, 10.0, 0.0), pt(20, 10.0, 0.0)];
        // The whole interval is credited.
        assert_eq!(cpu_ms_in_series(&series, base, base + 10_000), Some(10.0));
        // Half the interval gets half the CPU (time-proportional).
        let half = cpu_ms_in_series(&series, base, base + 5_000).expect("half");
        assert!((half - 5.0).abs() < 1e-9, "half was {}", half);
        // A window with no sample pair inside it is unmeasurable, not 0
        // (this one starts AFTER the last sample interval, at 20 ms).
        assert_eq!(cpu_ms_in_series(&series, base + 20_000, base + 90_000), None);
        // A zero-width window consumes no CPU by definition.
        assert_eq!(cpu_ms_in_series(&series, base, base), Some(0.0));
        // A single sample cannot bound any delta.
        assert_eq!(cpu_ms_in_series(&[pt(0, 1.0, 0.0)], base, base + 1000), None);
        // Split fields: the user/system share is kept, not collapsed.
        let split = cpu_delta_in_series(&series, base, base + 5_000).expect("split");
        assert_eq!(split.user_ms, 5.0);
        assert_eq!(split.system_ms, 0.0);
    }

    /// The tracer samples a live process, records only changes, and stops
    /// cleanly (a leaked sampler thread would hold the test binary open).
    #[test]
    fn cpu_tracer_samples_and_stops() {
        let tracer = CpuTracer::start(std::process::id(), Duration::from_micros(200));
        // 80 ms of wall time, not of iterations: the tracer records only
        // CHANGES, and a sub-tick CPU burst would leave it with nothing.
        let start = Instant::now();
        let mut acc = 0u64;
        let mut i = 0u64;
        while start.elapsed() < Duration::from_millis(80) {
            for _ in 0..1_000_000u64 {
                i = i.wrapping_add(1);
                acc = acc.wrapping_add(i.wrapping_mul(31));
            }
        }
        std::hint::black_box(acc);
        let series = tracer.stop();
        assert!(!series.is_empty(), "the tracer recorded nothing");
        // Cumulative, monotonic, and non-zero (this process burned CPU).
        let mut prev = 0.0f64;
        for p in &series {
            assert!(p.cpu.total_ms() >= prev, "counters went backwards");
            prev = p.cpu.total_ms();
            assert!(p.epoch_us > 0);
        }
        assert!(prev > 0.0, "no CPU sampled: {}", prev);
    }

    // ---- KYVELIX-W338A: time vs CPU attribution ---------------------------

    /// The class mapping: the five requested buckets plus the CDP bucket,
    /// asserted per layer so a rename fails here instead of silently landing
    /// in the wrong bucket.
    #[test]
    fn class_for_layer_maps_the_five_buckets() {
        let net = OverheadLayer::Network;
        let rust = OverheadLayer::Rust;
        let js = OverheadLayer::JsEngine;
        let cdp = OverheadLayer::Cdp;
        for layer in ["net:documentFetch", "net:subresourceFetch", "net:dnsTcpTls"] {
            assert_eq!(class_for_layer(layer, net), OverheadClass::NetworkWait, "{}", layer);
        }
        for layer in ["js:preludeEval", "js:inlineScriptLoad", "js:scriptExec", "js:dclPump"] {
            assert_eq!(class_for_layer(layer, js), OverheadClass::JsEngineCpu, "{}", layer);
        }
        for layer in ["rust:iframeRegister", "rust:loadEventTail", "rust:firstPaint"] {
            assert_eq!(class_for_layer(layer, rust), OverheadClass::LifecycleWait, "{}", layer);
        }
        assert_eq!(class_for_layer("rust:settle", rust), OverheadClass::HarnessSettle);
        for layer in ["engineBoot", "rust:htmlParse", "rust:domSynth", "rust:commitTail"] {
            assert_eq!(class_for_layer(layer, rust), OverheadClass::RustCpu, "{}", layer);
        }
        for layer in ["cdp:connect", "cdp:createTarget"] {
            assert_eq!(class_for_layer(layer, cdp), OverheadClass::HarnessProtocol, "{}", layer);
        }
        // An unknown layer falls back to its category rather than vanishing.
        assert_eq!(class_for_layer("net:somethingNew", net), OverheadClass::NetworkWait);
        assert_eq!(class_for_layer("js:somethingNew", js), OverheadClass::JsEngineCpu);
        assert_eq!(class_for_layer("rust:somethingNew", rust), OverheadClass::RustCpu);
        assert_eq!(class_for_layer("cdp:somethingNew", cdp), OverheadClass::HarnessProtocol);
        // The labels are stable identifiers in the JSON.
        assert_eq!(OverheadClass::NetworkWait.label(), "network-wait");
        assert_eq!(OverheadClass::JsEngineCpu.label(), "js-engine-cpu");
        assert_eq!(OverheadClass::HarnessSettle.label(), "harness-settle");
        assert_eq!(OverheadClass::ORDER.len(), 6);
    }

    /// A synthetic timeline + CPU series for the W338A tests: the document
    /// fetch burns NO engine CPU, the commit burns some, and the harness
    /// settle burns none — exactly the shape the attribution exists to show.
    fn w338a_timeline() -> (OverheadTimeline, PerfCommit, CpuAttribution) {
        let t = OverheadTimeline {
            boot_ms: 1.0,
            cdp_connect_ms: 1.0,
            cdp_enable_ms: 1.0,
            cdp_create_ms: 0.5,
            cdp_attach_ms: 0.5,
            cdp_probe_ms: 0.5,
            // 30 ms RTT: 10 ms of document fetch + the 20 ms commit.
            navigate_rtt_ms: 30.0,
            commit_ms: 20.0,
            load_event_ms: 34.0,
            first_paint_ms: 35.5,
            settled_ms: 135.0,
        };
        let commit = parse_perf_commit(
            "[perf] commit url=https://x/ html=100B total=20.0ms parse=1.0ms/8.0MB synth=3.0ms/8.1MB prejs=4.0ms/8.1MB js_load=6.0ms/9.0MB prefetch=6.0ms/9.0MB fetched=14.0ms/9.2MB scripts=17.0ms/9.3MB dcl=18.0ms/9.3MB frames=18.5ms/9.3MB gc=19.0ms/9.3MB net=2fetches/8ms",
        )
        .expect("commit");
        let base = 1_700_000_000_000_000u64;
        let pt = |us: u64, user: f64, sys: f64| CpuPoint {
            epoch_us: base + us,
            cpu: CpuSample {
                user_ms: user,
                system_ms: sys,
            },
        };
        // The commit window is [14.5, 34.5] ms on the harness clock
        // (nav_start 4.5 + the 10 ms document fetch, then the 20 ms commit).
        // The samples sit ON the window boundaries the marks imply, so every
        // bucket gets an unambiguous share:
        //   [0, 14.5]     boot + CDP + the document fetch → no CPU at all
        //   [14.5, 20.5]  parse/synth/prelude/js_load     → 3 ms of CPU
        //   [20.5, 28.5]  the subresource fetch wait     → no CPU
        //   [28.5, 31.5]  js:scriptExec                  → 3 ms of CPU
        //   [31.5, 135]   dcl/timers/commit tail/paint/settle → no CPU
        let cpu = CpuAttribution::new(
            vec![
                pt(0, 0.0, 0.0),
                pt(14_500, 0.0, 0.0),
                pt(20_500, 3.0, 0.0),
                pt(28_500, 3.0, 0.0),
                pt(31_500, 6.0, 1.0),
                pt(35_000, 6.0, 1.0),
                pt(135_000, 6.0, 1.0),
            ],
            base,
        );
        (t, commit, cpu)
    }

    /// Row attribution and the windows agree, and tile the timeline exactly:
    /// the W338A traffic table is the same partition as the W301A wall table,
    /// so the two can be diffed row by row.
    #[test]
    fn overhead_segments_tile_the_same_timeline_as_the_rows() {
        let (t, commit, _) = w338a_timeline();
        let rows = attribute_overhead_rows(&t, Some(&commit), |_| 3.0);
        let segments = overhead_segments(&t, Some(&commit), |_| 3.0);
        assert_eq!(rows.len(), segments.len());
        let mut cursor = 0.0f64;
        for (r, s) in rows.iter().zip(segments.iter()) {
            assert_eq!(r.layer, s.layer);
            // The row's ms is the window's width, and the POSITIVE-width
            // windows chain exactly from 0 to the settled sample. A
            // zero-width row (`net:dnsTcpTls`, the unsegmented DNS/TCP/TLS
            // lump) carries no time and so does not advance the cursor.
            assert!(
                (s.window_ms() - r.ms).abs() < 1e-9,
                "{}: window {} vs row {}",
                s.layer,
                s.window_ms(),
                r.ms
            );
            if s.ms > 0.0 {
                assert!((s.from_ms - cursor).abs() < 1e-9, "{} starts at {}", s.layer, s.from_ms);
                cursor = s.to_ms;
            } else {
                assert!(s.to_ms >= s.from_ms - 1e-9, "{} went backwards", s.layer);
            }
        }
        assert!((cursor - t.settled_ms).abs() < 1e-9, "tiled to {}", cursor);
        assert!((overhead_total_ms(&rows) - t.settled_ms).abs() < 1e-9);
    }

    /// Time vs CPU: the network wait carries (almost) no engine CPU while the
    /// JS-execution window carries the CPU the process actually burned, and
    /// every unmeasurable window is reported as such instead of 0.
    #[test]
    fn attribute_traffic_rows_separate_wait_from_cpu() {
        let (t, commit, cpu) = w338a_timeline();
        let rows = attribute_traffic_rows(&t, Some(&commit), |_| 3.0, &cpu);
        let get = |layer: &str| -> &TrafficRow {
            rows.iter().find(|r| r.layer == layer).unwrap_or_else(|| panic!("no row {}", layer))
        };
        // The document fetch is a pure network wait (samples cover it, CPU 0).
        let fetch = get("net:documentFetch");
        assert_eq!(fetch.wall_ms, 10.0);
        assert_eq!(fetch.cpu_ms, Some(0.0));
        assert_eq!(fetch.wait_ms(), Some(10.0));
        assert_eq!(fetch.class, OverheadClass::NetworkWait);
        // The subresource fetch window is also a wait.
        let subres = get("net:subresourceFetch");
        assert_eq!(subres.class, OverheadClass::NetworkWait);
        assert_eq!(subres.cpu_ms, Some(0.0));
        // The commit's JS-execution window carries real CPU.
        let script = get("js:scriptExec");
        assert_eq!(script.class, OverheadClass::JsEngineCpu);
        assert!(
            script.cpu_ms.unwrap_or(0.0) > 1.0,
            "js:scriptExec CPU: {:?}",
            script.cpu_ms
        );
        assert!(script.wait_ms().unwrap() < script.wall_ms);
        // The Rust parse window carries part of the CPU too (it is compute,
        // not a wait) — that is the whole point of the measurement.
        let parse = get("rust:htmlParse");
        assert_eq!(parse.class, OverheadClass::RustCpu);
        assert!(parse.cpu_ms.unwrap_or(0.0) > 0.0);
        // Engine boot is Rust CPU with measurable work in it.
        assert_eq!(get("engineBoot").class, OverheadClass::RustCpu);
        // The harness settle is a wait by construction (no CPU between the
        // last two samples).
        let settle = get("rust:settle");
        assert_eq!(settle.class, OverheadClass::HarnessSettle);
        assert_eq!(settle.wall_ms, 99.5);
        assert_eq!(settle.cpu_ms, Some(0.0));
        assert_eq!(settle.wait_ms(), Some(99.5));
        // The lifecycle/timer wait bucket is the frame-wait + load tail.
        assert_eq!(get("rust:iframeRegister").class, OverheadClass::LifecycleWait);
        assert_eq!(get("rust:loadEventTail").class, OverheadClass::LifecycleWait);
        // Class totals: wall, CPU, wait, RSS.
        let totals = traffic_class_totals(&rows);
        let ms = |class: OverheadClass| totals.iter().find(|t| t.class == class).unwrap();
        // The network wait is the document fetch (10 ms) + the subresource
        // fetch (8 ms), and it carries NO engine CPU — that is the point.
        assert_eq!(ms(OverheadClass::NetworkWait).wall_ms, 10.0 + 8.0);
        assert_eq!(ms(OverheadClass::NetworkWait).cpu_ms, 0.0);
        assert_eq!(ms(OverheadClass::NetworkWait).wait_ms, 18.0);
        assert_eq!(ms(OverheadClass::HarnessSettle).wall_ms, 99.5);
        assert_eq!(ms(OverheadClass::HarnessSettle).cpu_ms, 0.0);
        // The JS bucket holds the script-exec CPU (3 user + 1 system) plus
        // the share of the parse window the prelude/js_load marks overlap.
        let js_cpu = ms(OverheadClass::JsEngineCpu).cpu_ms;
        assert!(
            js_cpu > 4.0 && (js_cpu - 5.5).abs() < 1e-9,
            "js-engine-cpu was {}",
            js_cpu
        );
        assert!(ms(OverheadClass::RustCpu).cpu_ms > 0.0);
        // The lifecycle/timer wait bucket carries no CPU either (the frame
        // wait and the load tail are waits, and here they hold no compute).
        assert_eq!(ms(OverheadClass::LifecycleWait).cpu_ms, 0.0);
        // The user/system split survives the attribution.
        assert_eq!(get("js:scriptExec").utime_ms, Some(3.0));
        assert_eq!(get("js:scriptExec").stime_ms, Some(1.0));
        // The buckets partition the whole timeline, and the CPU totals are
        // bounded by the whole run's CPU (6 user + 1 system = 7 ms).
        let wall: f64 = totals.iter().map(|t| t.wall_ms).sum();
        assert!((wall - t.settled_ms).abs() < 1e-9, "wall {}", wall);
        let cpu_ms_total: f64 = totals.iter().map(|t| t.cpu_ms).sum();
        assert!(cpu_ms_total <= 7.0 + 1e-9, "cpu {} exceeded the run", cpu_ms_total);
        // Unmeasurable windows are reported as `None`, not 0: a series that
        // stops before the settle leaves the settle CPU unknown.
        let sparse = CpuAttribution::new(
            cpu.series.iter().take(2).cloned().collect::<Vec<_>>(),
            1_700_000_000_000_000,
        );
        let sparse_rows = attribute_traffic_rows(&t, Some(&commit), |_| 3.0, &sparse);
        let sparse_settle = sparse_rows
            .iter()
            .find(|r| r.layer == "rust:settle")
            .expect("settle row");
        assert_eq!(sparse_settle.wall_ms, 99.5);
        assert_eq!(sparse_settle.cpu_ms, None);
        assert_eq!(sparse_settle.wait_ms(), None);
    }

    /// The traffic table renders one row per slice with utime/stime/CPU and
    /// per-class totals, marking an unmeasurable window with `-`.
    #[test]
    fn render_traffic_table_has_rows_and_class_totals() {
        let (t, commit, cpu) = w338a_timeline();
        let rows = attribute_traffic_rows(&t, Some(&commit), |_| 3.0, &cpu);
        let table = render_traffic_table(&rows);
        let lines: Vec<&str> = table.lines().collect();
        assert!(lines[0].contains("wall ms"), "{:?}", lines[0]);
        assert!(lines[0].contains("cpu ms"), "{:?}", lines[0]);
        assert!(lines[0].contains("class"), "{:?}", lines[0]);
        assert!(lines.iter().any(|l| l.contains("net:documentFetch")));
        // One TOTAL line per class (6).
        let totals: Vec<&&str> = lines.iter().filter(|l| l.contains("TOTAL ")).collect();
        assert_eq!(totals.len(), 6, "{:?}", totals);
        assert!(totals[0].contains("network-wait"), "{:?}", totals[0]);
        // A dash marks a window the tracer could not cover.
        let mut sparse = rows.clone();
        sparse[0].cpu_ms = None;
        sparse[0].utime_ms = None;
        sparse[0].stime_ms = None;
        let dashed = render_traffic_table(&sparse);
        assert!(dashed.lines().any(|l| l.contains("engineBoot") && l.contains('-')), "{}", dashed);
    }

    /// The per-site traffic table: one row per site, the five requested
    /// buckets as columns, plus the whole-run engine CPU.
    #[test]
    fn render_traffic_site_table_has_the_five_buckets() {
        let (t, commit, cpu) = w338a_timeline();
        let rows = attribute_traffic_rows(&t, Some(&commit), |_| 3.0, &cpu);
        let page = PageTraffic {
            label: "https://example.com".to_string(),
            rows,
            sample_interval_ms: 0.5,
            run_cpu_ms: 7.0,
            run_utime_ms: 6.0,
            final_rss_kb: 4096,
            hwm_kb: 4096,
            missing: Vec::new(),
            detected: "jsc",
        };
        let table = render_traffic_site_table(&[page.clone()]);
        let lines: Vec<&str> = table.lines().collect();
        assert_eq!(lines.len(), 3, "header + rule + 1 row: {}", table);
        for col in ["netwait", "rustcpu", "jscpu", "lifewait", "settle", "engCPU"] {
            assert!(lines[0].contains(col), "missing column {}: {:?}", col, lines[0]);
        }
        assert!(lines[2].contains("example.com"));
        assert!(lines[2].contains("135.0"), "wall total: {}", lines[2]);
        assert!(lines[2].contains("7.0"), "engine CPU: {}", lines[2]);
        // Helpers on the page shape.
        assert!((page.wall_total_ms() - 135.0).abs() < 1e-9);
        assert!((page.cpu_fraction() - 7.0 / 135.0).abs() < 1e-9);
        // Two sites get two rows.
        let two = render_traffic_site_table(&[page.clone(), page]);
        assert_eq!(two.lines().count(), 4);
    }

    /// The traffic JSON carries the rows, the class totals and the tracer's
    /// sample interval (the uncertainty bound of every CPU number).
    #[test]
    fn traffic_json_carries_rows_class_totals_and_interval() {
        let (t, commit, cpu) = w338a_timeline();
        let rows = attribute_traffic_rows(&t, Some(&commit), |_| 3.0, &cpu);
        let page = PageTraffic {
            label: "https://example.com".to_string(),
            rows,
            sample_interval_ms: 0.5,
            run_cpu_ms: 7.0,
            run_utime_ms: 6.0,
            final_rss_kb: 4096,
            hwm_kb: 4096,
            missing: vec!["engine CPU tracer produced no samples"],
            detected: "jsc",
        };
        let doc = traffic_json("w338a", &[page]);
        assert_eq!(doc["kind"], "kyvelix-traffic");
        assert_eq!(doc["wave"], "KYVELIX-W338A");
        let p = &doc["pages"][0];
        assert_eq!(p["label"], "https://example.com");
        assert_eq!(p["sample_interval_ms"], 0.5);
        assert_eq!(p["engine_cpu_ms"], 7.0);
        assert_eq!(p["engine_utime_ms"], 6.0);
        assert_eq!(p["missing"][0], "engine CPU tracer produced no samples");
        assert_eq!(p["detected"], "jsc");
        assert!(p["rows"].as_array().unwrap().len() > 10);
        let fetch = p["rows"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["layer"] == "net:documentFetch")
            .expect("fetch row");
        assert_eq!(fetch["wall_ms"], 10.0);
        assert_eq!(fetch["cpu_ms"], 0.0);
        assert_eq!(fetch["wait_ms"], 10.0);
        assert_eq!(fetch["class"], "network-wait");
        assert_eq!(p["class_totals"][0]["class"], "network-wait");
        assert_eq!(p["class_totals"][0]["wall_ms"], 18.0);
    }

    /// The phase table's new CPU column reports the engine CPU burned between
    /// one phase and the next (a wait shows a delta without CPU).
    #[test]
    fn render_phase_table_shows_the_cpu_column() {
        let samples = vec![
            PhaseSample {
                phase: "createTarget",
                elapsed_ms: 10.0,
                delta_ms: 0.0,
                rss_kb: 1024,
                cpu_ms: 2.0,
            },
            PhaseSample {
                phase: "navigate",
                elapsed_ms: 40.0,
                delta_ms: 0.0,
                rss_kb: 2048,
                cpu_ms: 5.0,
            },
        ];
        let table = render_phase_table(&samples);
        assert!(table.contains("cpu ms"), "{}", table);
        let lines: Vec<&str> = table.lines().collect();
        assert_eq!(lines.len(), 4);
        // First row: the whole 2.0 ms is the boot→createTarget CPU.
        assert!(lines[2].contains("2.0"), "{}", lines[2]);
        // Second row: 5.0 − 2.0 = 3.0 ms of CPU for a 30 ms wall wait.
        assert!(lines[3].contains("3.0"), "{}", lines[3]);
        // A non-monotonic CPU reading saturates at 0 rather than going
        // negative (a pid reuse must not produce negative compute).
        let backwards = vec![
            PhaseSample {
                phase: "a",
                elapsed_ms: 1.0,
                delta_ms: 0.0,
                rss_kb: 1,
                cpu_ms: 5.0,
            },
            PhaseSample {
                phase: "b",
                elapsed_ms: 2.0,
                delta_ms: 0.0,
                rss_kb: 1,
                cpu_ms: 1.0,
            },
        ];
        assert!(render_phase_table(&backwards).contains("0.0"));
    }
    // ---- KYVELIX-W338A: the boot window + idle windows ----------------------

    /// The boot window is the ONLY one that starts before the first tracer
    /// reading, so the caller seeds the series with a zero point at the spawn
    /// epoch. Without it the boot CPU reads as unmeasurable — the exact bug
    /// this pins down.
    #[test]
    fn cpu_attribution_measures_the_boot_window_from_the_spawn_zero_point() {
        let spawn = 1_700_000_000_000_000u64;
        // A series as `drive_page` builds it: spawn with a zero counter, then
        // the boot-window reading 5 ms later, then steady ticks.
        let cpu = CpuAttribution::new(
            vec![
                CpuPoint {
                    epoch_us: spawn,
                    cpu: CpuSample::default(),
                },
                CpuPoint {
                    epoch_us: spawn + 5_000,
                    cpu: CpuSample {
                        user_ms: 4.0,
                        system_ms: 2.0,
                    },
                },
                CpuPoint {
                    epoch_us: spawn + 5_500,
                    cpu: CpuSample {
                        user_ms: 4.0,
                        system_ms: 2.0,
                    },
                },
            ],
            spawn,
        );
        // The boot window [0, 5] ms carries the engine's whole boot CPU.
        assert_eq!(cpu.cpu_ms(0.0, 5.0), Some(6.0));
        assert_eq!(cpu.cpu_delta(0.0, 5.0).map(|d| d.user_ms), Some(4.0));
        // An idle stretch (5.0 → 5.5 ms) is covered and reads 0, not None.
        assert_eq!(cpu.cpu_ms(5.0, 5.5), Some(0.0));
        assert_eq!(cpu.cpu_fraction(5.0, 5.5), 0.0);
        // A window past the last sample stays unmeasurable.
        assert_eq!(cpu.cpu_ms(5.5, 9.0), None);
        // The whole-run total is the last point's cumulative value.
        assert_eq!(cpu.total_ms(), 6.0);
        // A zero-width window never needs a sample pair.
        assert_eq!(cpu.cpu_ms(1.0, 1.0), Some(0.0));
        // An empty series reports nothing rather than inventing CPU.
        let empty = CpuAttribution::new(Vec::new(), spawn);
        assert_eq!(empty.cpu_ms(0.0, 5.0), None);
        assert_eq!(empty.total_ms(), 0.0);
    }
}
