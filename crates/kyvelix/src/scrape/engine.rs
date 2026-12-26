//! Child engine process management for `kyvelix scrape`.
//!
//! One engine per attempt: a fresh browser process means deterministic state
//! (no cookie/cache bleed between URLs), a clean memory footprint after each
//! URL, and a per-attempt proxy/persona. The child prints
//! `DevTools listening on ws://…` (Chrome-compatible banner) and
//! `JS engine selected: <kind>` (boot log), both of which are read from its
//! stdout; stderr is drained into a bounded tail so a dead engine is
//! diagnosable instead of a bare timeout.

use std::io::{BufRead, Read};
use std::path::PathBuf;
use std::process::{Child, Stdio};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};

/// How long a child gets to print its CDP banner.
pub const STARTUP_TIMEOUT: Duration = Duration::from_secs(30);

/// Bounded stderr tail kept per engine (bytes).
const STDERR_TAIL_BYTES: usize = 8192;

/// Everything needed to launch one engine.
#[derive(Clone, Debug)]
pub struct Launch {
    pub bin: PathBuf,
    pub port: u16,
    pub persona: String,
    pub js_backend: String,
    pub profile_dir: Option<PathBuf>,
    /// KYVELIX-WKA42: durable `stor` root for this host, exported to the child
    /// as `KYVELIX_STORAGE_DIR`. `stor::StorageContext::new_isolated(None)`
    /// (how cdp builds it) resolves that variable first, so localStorage,
    /// CacheStorage and the IndexedDB file store land under the session
    /// directory and are restored by the next run's engine.
    pub storage_dir: Option<PathBuf>,
    pub proxy: Option<String>,
    pub extraction: bool,
}

pub struct EngineProc {
    pub child: Child,
    pub pid: u32,
    pub ws_url: String,
    /// The boot-log backend decision (`quickjs` / `jsc` / …).
    pub boot_engine: Arc<Mutex<Option<String>>>,
}

impl Drop for EngineProc {
    fn drop(&mut self) {
        // SIGKILL + reap. The engine holds no state worth a graceful close on
        // the scrape path, and a wedged engine must never outlive its attempt.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Spawn one engine and wait for its CDP banner. Blocking — callers run this
/// on `spawn_blocking`.
pub fn spawn(launch: &Launch) -> Result<EngineProc> {
    let mut cmd = std::process::Command::new(&launch.bin);
    cmd.arg("--remote-debugging-port")
        .arg(launch.port.to_string())
        .arg("--log-level")
        .arg("info")
        .arg("--profile")
        .arg(&launch.persona)
        .arg("--js-backend")
        .arg(&launch.js_backend);
    if let Some(dir) = &launch.profile_dir {
        // The engine only reads `<profile-dir>/backend-map.json`; create the
        // per-host directory so any engine-side profile write has a home.
        let _ = std::fs::create_dir_all(dir);
        cmd.arg("--profile-dir").arg(dir);
    }
    if let Some(proxy) = &launch.proxy {
        cmd.arg("--proxy").arg(proxy);
    }
    if let Some(dir) = &launch.storage_dir {
        // KYVELIX-WKA42: the child's stor root. Created here so the first
        // write cannot fail on a missing parent.
        let _ = std::fs::create_dir_all(dir);
        cmd.env("KYVELIX_STORAGE_DIR", dir);
    }
    if launch.extraction {
        cmd.env("KYVELIX_EXTRACTION_MODE", "1");
    } else {
        // `--full-compat` must win even if the operator exported extraction
        // mode in the parent environment.
        cmd.env_remove("KYVELIX_EXTRACTION_MODE");
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().with_context(|| {
        format!(
            "spawning the engine {} (port {})",
            launch.bin.display(),
            launch.port
        )
    })?;
    let pid = child.id();

    let stderr_tail = Arc::new(Mutex::new(String::new()));
    if let Some(mut err) = child.stderr.take() {
        let sink = Arc::clone(&stderr_tail);
        std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            loop {
                match err.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        if let Ok(mut g) = sink.lock() {
                            g.push_str(&String::from_utf8_lossy(&buf[..n]));
                            if g.len() > STDERR_TAIL_BYTES {
                                let cut = g.len() - STDERR_TAIL_BYTES;
                                let _ = g.drain(..cut);
                            }
                        }
                    }
                    Err(_) => break,
                }
            }
        });
    }

    let boot_engine = Arc::new(Mutex::new(None));
    let stdout = child.stdout.take().context("engine stdout not piped")?;
    let (tx, rx) = std::sync::mpsc::channel::<Option<String>>();
    let be = Arc::clone(&boot_engine);
    std::thread::spawn(move || {
        for line in std::io::BufReader::new(stdout).lines() {
            let Ok(line) = line else { break };
            if let Some(rest) = line.split("JS engine selected: ").nth(1) {
                let name = rest.split_whitespace().next().unwrap_or("");
                if !name.is_empty() {
                    if let Ok(mut g) = be.lock() {
                        *g = Some(name.to_string());
                    }
                }
            }
            if line.contains("DevTools listening on") {
                if let Some(idx) = line.find("ws://") {
                    let _ = tx.send(Some(line[idx..].trim().to_string()));
                }
            }
        }
        // EOF: tell the waiter the engine is gone.
        let _ = tx.send(None);
    });

    let deadline = Instant::now() + STARTUP_TIMEOUT;
    let ws_url = loop {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            let _ = child.kill();
            let _ = child.wait();
            anyhow::bail!(
                "timeout ({} ms) waiting for the engine CDP banner on port {}; stderr: {}",
                STARTUP_TIMEOUT.as_millis(),
                launch.port,
                tail(&stderr_tail)
            );
        };
        match rx.recv_timeout(remaining) {
            Ok(Some(ws)) => break ws,
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                anyhow::bail!(
                    "engine exited before CDP was ready on port {}; stderr: {}",
                    launch.port,
                    tail(&stderr_tail)
                );
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                anyhow::bail!(
                    "timeout ({} ms) waiting for the engine CDP banner on port {}; stderr: {}",
                    STARTUP_TIMEOUT.as_millis(),
                    launch.port,
                    tail(&stderr_tail)
                );
            }
        }
    };

    Ok(EngineProc {
        child,
        pid,
        ws_url,
        boot_engine,
    })
}

fn tail(tail: &Arc<Mutex<String>>) -> String {
    match tail.lock() {
        Ok(g) => g.trim().to_string(),
        Err(p) => p.into_inner().trim().to_string(),
    }
}

static PORT_CURSOR: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// Next candidate CDP port near `base`. The returned port was free at probe
/// time; a racing bind fails the attempt (and is retried), never the run.
pub fn pick_port(base: u16) -> u16 {
    let start = base.max(1024);
    for _ in 0..400 {
        let off = (PORT_CURSOR.fetch_add(1, Ordering::Relaxed) % 400) as u16;
        let port = start.saturating_add(off);
        if port < 1024 {
            continue;
        }
        if std::net::TcpListener::bind(("127.0.0.1", port)).is_ok() {
            return port;
        }
    }
    start
}

/// `VmHWM` (peak RSS) of a process, in KiB.
pub fn vm_hwm_kb(pid: u32) -> Option<u64> {
    let text = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("VmHWM:") {
            let kb = rest
                .trim()
                .trim_end_matches("kB")
                .trim()
                .parse::<u64>()
                .ok()?;
            return Some(kb);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pick_port_is_in_range() {
        let a = pick_port(9700);
        let b = pick_port(9700);
        assert!(a >= 1024);
        assert!(b >= 1024);
    }

    #[test]
    fn vm_hwm_of_this_process_is_readable() {
        let kb = vm_hwm_kb(std::process::id()).expect("VmHWM of self");
        assert!(kb > 0);
    }
}
