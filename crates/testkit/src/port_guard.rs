//! KYVELIX-WKA62: CDP / fixture **port lifecycle** — the shared fix for the
//! "port N is already bound" aborts that made the `dom` and `html/dom` WPT
//! subsets unrunnable on this host (WKA47).
//!
//! ## The race (measured, not guessed)
//!
//! The WPT runner starts a **fresh engine before every test** and kills it
//! after. `engine_resolve::engine_exec_command` emits
//! `ulimit -v N; exec <bin> --remote-debugging-port <port>`, so the spawned
//! `bash` *becomes* the engine (one PID, `child.kill()` reaches it, `wait()`
//! reaps it). What survives the kill is **kernel state**: the engine is the
//! *active closer* of the accepted CDP WebSocket, so its side of that
//! connection lingers in `TIME_WAIT` on the **listening port** for
//! `net.ipv4.tcp_fin_timeout` (~60 s):
//!
//! ```text
//! $ ss -tan | grep 11101
//! TIME-WAIT 0 0 127.0.0.1:51240 127.0.0.1:11101
//! TIME-WAIT 0 0 127.0.0.1:57198 127.0.0.1:11101
//! $ ss -ltn | grep 11101        # nothing is listening
//! ```
//!
//! `start_server` probed the port with a **plain `std::net::TcpListener::bind`**
//! — and `std` does **not** set `SO_REUSEADDR`, so a bind over those
//! `TIME_WAIT` sockets fails `EADDRINUSE` and the runner
//! `anyhow::bail!`-ed the *entire run* before test 1. The engine itself binds
//! through `tokio::net::TcpListener` (`cdp/src/server.rs`), which *does* set
//! `SO_REUSEADDR`, so the engine could always have rebound — only the probe
//! was strict. Hence the WKA47 symptom: "port is already bound" for every
//! artifact, with `ss -ltn` showing the port free seconds later.
//!
//! ## The fix (four parts, all in this module)
//!
//! 1. **Reuse-aware probe** ([`probe_listenable`]): bind with `SO_REUSEADDR`
//!    (exactly what the engine does). A `TIME_WAIT` residue no longer trips
//!    it; a *live listener* still does. `SO_REUSEPORT` is deliberately **not**
//!    set — it would let the probe bind alongside a live engine and silently
//!    split connections between them.
//! 2. **Bounded wait instead of a hard abort** ([`wait_listenable`] /
//!    [`wait_listenable_blocking`]): retry with exponential backoff (5 ms →
//!    640 ms, budget `WPT_PORT_RELEASE_MS`, default 5 s) so a previous engine
//!    that is still dying (SIGKILL delivery + socket teardown is not
//!    synchronous with `wait()`) is waited out rather than failed on.
//! 3. **Deterministic reap** ([`spawn_engine_in_group`] + [`reap_engine`]):
//!    the engine is spawned as its own process-group leader (`setpgid(0,0)`)
//!    and killed as a *group* by exact PGID (= child PID, never a pattern
//!    match), then `wait()`-ed. A grandchild (e.g. `bash` that did not reach
//!    `exec` because `ulimit` failed) can therefore never survive as an
//!    orphan holding the port.
//! 4. **Own-process self-heal, foreign-process loud fail**
//!    ([`wait_or_steal`]): if the port is still held after the reap + budget
//!    and the holder is *our own* previous engine (recorded PID, or its
//!    process group), kill it by exact PID and, if that still does not
//!    release, move to an atomically chosen free port ([`pick_free_port`]).
//!    Only a **foreign** listener aborts the run, with the holder's PID and
//!    `cmdline` resolved from `/proc` so the message is actionable.
//!
//! Behaviour is otherwise unchanged: the same engine binary, the same
//! per-test restart, the same pass/fail accounting.

use std::io;
use std::net::{Ipv4Addr, SocketAddrV4, TcpListener};
use std::process::Child;
use std::time::{Duration, Instant};

/// Default budget for waiting on a previous engine's port to be released.
pub const DEFAULT_RELEASE_BUDGET_MS: u64 = 5_000;
/// Environment override for the release budget (`0` = no wait, probe once).
pub const RELEASE_BUDGET_ENV: &str = "WPT_PORT_RELEASE_MS";

/// Longest backoff step. Keeps a 5 s budget at ~13 probes instead of a spin.
const MAX_BACKOFF_MS: u64 = 640;

/// Why a port could not be taken.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PortBusy {
    /// `EADDRINUSE`: something is bound (or mid-teardown) on the port.
    InUse,
    /// Any other bind error (permissions, address family, …).
    Other(String),
}

impl std::fmt::Display for PortBusy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PortBusy::InUse => write!(f, "address already in use"),
            PortBusy::Other(e) => write!(f, "{}", e),
        }
    }
}

fn classify(err: &io::Error) -> PortBusy {
    match err.kind() {
        io::ErrorKind::AddrInUse => PortBusy::InUse,
        _ => PortBusy::Other(err.to_string()),
    }
}

/// The process currently holding a port, resolved from `/proc`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Holder {
    pub pid: u32,
    pub cmdline: String,
}

impl Holder {
    /// One-line, copy-pasteable description (`pid 1234: /path/kyvelix …`).
    pub fn describe(&self) -> String {
        if self.cmdline.is_empty() {
            format!("pid {}", self.pid)
        } else {
            format!("pid {}: {}", self.pid, self.cmdline)
        }
    }
}

/// Resolve the release budget from [`RELEASE_BUDGET_ENV`], falling back to
/// [`DEFAULT_RELEASE_BUDGET_MS`]. Unparseable values fall back (never to 0 by
/// accident); an explicit `0` disables waiting.
pub fn release_budget_from(raw: Option<&str>) -> Duration {
    let ms = raw
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_RELEASE_BUDGET_MS);
    Duration::from_millis(ms)
}

/// [`release_budget_from`] applied to the process environment.
pub fn release_budget() -> Duration {
    release_budget_from(std::env::var(RELEASE_BUDGET_ENV).ok().as_deref())
}

/// Can a *listening* socket be bound on `127.0.0.1:port` right now?
///
/// This is the reuse-aware probe: `SO_REUSEADDR` is set exactly like the
/// engine's `tokio::net::TcpListener` bind, so a `TIME_WAIT` residue of a
/// previous engine is **not** reported as busy (that was the WKA47 abort),
/// while a live listener still is. `SO_REUSEPORT` is intentionally absent:
/// with it a probe could bind next to a live engine and hijack its
/// connections instead of diagnosing the collision.
pub fn probe_listenable(port: u16) -> Result<(), PortBusy> {
    let socket = socket2::Socket::new(
        socket2::Domain::IPV4,
        socket2::Type::STREAM,
        Some(socket2::Protocol::TCP),
    )
    .map_err(|e| PortBusy::Other(e.to_string()))?;
    // Best-effort: on Unix this is what tokio does; on failure keep going so
    // the probe still reports the real bind error.
    let _ = socket.set_reuse_address(true);
    socket
        .bind(&socket2::SockAddr::from(SocketAddrV4::new(
            Ipv4Addr::LOCALHOST,
            port,
        )))
        .map_err(|e| classify(&e))?;
    // `listen` is what distinguishes "port taken by a listener" from
    // "TIME_WAIT residue" on kernels that also need the state transition.
    socket.listen(1).map_err(|e| classify(&e))?;
    Ok(())
}

/// The pre-WKA62 probe (`std::net::TcpListener::bind`, **no** `SO_REUSEADDR`).
///
/// Kept only so the regression test can prove the old behaviour still fails
/// over `TIME_WAIT` and that [`probe_listenable`] is what fixes it. Runners
/// must use [`probe_listenable`].
pub fn probe_listenable_strict_std(port: u16) -> Result<(), PortBusy> {
    match TcpListener::bind(("127.0.0.1", port)) {
        Ok(l) => {
            drop(l);
            Ok(())
        }
        Err(e) => Err(classify(&e)),
    }
}

/// Wait (async) until the port is listenable, retrying with exponential
/// backoff up to `budget`. Returns the time waited and the probe count.
pub async fn wait_listenable(port: u16, budget: Duration) -> Result<(Duration, u32), PortBusy> {
    let start = Instant::now();
    let mut attempt: u32 = 0;
    let mut backoff_ms: u64 = 5;
    loop {
        attempt += 1;
        match probe_listenable(port) {
            Ok(()) => return Ok((start.elapsed(), attempt)),
            // Any non-EADDRINUSE error is not something waiting can fix.
            Err(e @ PortBusy::Other(_)) => return Err(e),
            Err(PortBusy::InUse) => {
                if start.elapsed() >= budget {
                    return Err(PortBusy::InUse);
                }
                let remaining = budget.saturating_sub(start.elapsed());
                let sleep = Duration::from_millis(backoff_ms).min(remaining);
                tokio::time::sleep(sleep).await;
                backoff_ms = (backoff_ms * 2).min(MAX_BACKOFF_MS);
            }
        }
    }
}

/// Blocking twin of [`wait_listenable`] for the sync engine-spawn paths
/// (`wpt_dat`), which are not inside a `tokio` current-thread runtime.
pub fn wait_listenable_blocking(port: u16, budget: Duration) -> Result<(Duration, u32), PortBusy> {
    let start = Instant::now();
    let mut attempt: u32 = 0;
    let mut backoff_ms: u64 = 5;
    loop {
        attempt += 1;
        match probe_listenable(port) {
            Ok(()) => return Ok((start.elapsed(), attempt)),
            // Any non-EADDRINUSE error is not something waiting can fix.
            Err(e @ PortBusy::Other(_)) => return Err(e),
            Err(PortBusy::InUse) => {
                if start.elapsed() >= budget {
                    return Err(PortBusy::InUse);
                }
                let remaining = budget.saturating_sub(start.elapsed());
                std::thread::sleep(Duration::from_millis(backoff_ms).min(remaining));
                backoff_ms = (backoff_ms * 2).min(MAX_BACKOFF_MS);
            }
        }
    }
}

/// Single-shot convenience for the one-engine runners (`soak`, `phases`,
/// `replay`, `baseline`, `scrape`, `breakdown`): wait (blocking) for `port`
/// to become listenable and return a loud, holder-naming error if it does
/// not.
///
/// `label` names the runner in the message (`"kyvelix-soak"`, …). This keeps
/// their old "fail fast on a stale engine" behaviour for a *live* foreign
/// engine while no longer failing on a `TIME_WAIT` residue or on a previous
/// run's engine that is still being torn down (the WKA47 class of abort).
pub fn ensure_listenable_blocking(port: u16, label: &str) -> Result<(), String> {
    let budget = release_budget();
    match wait_listenable_blocking(port, budget) {
        Ok(_) => Ok(()),
        Err(PortBusy::InUse) => {
            let who = find_listener(port)
                .map(|h| h.describe())
                .unwrap_or_else(|| "an unidentified process (no LISTEN entry)".to_string());
            Err(format!(
                "port {} is still bound after {} ms by {} — a stale kyvelix engine is likely \
                 still running; free the port (or pass a different --port) and re-run {}",
                port,
                budget.as_millis(),
                who,
                label
            ))
        }
        Err(PortBusy::Other(e)) => Err(format!("port {} unusable for {}: {}", port, label, e)),
    }
}

/// Spawn `cmd` as its own process-group leader so the whole engine tree can be
/// killed by exact PGID later.
///
/// `pre_exec` runs `setpgid(0, 0)` in the child between fork and exec: the
/// child's PGID becomes its own PID, which is what [`reap_engine`] passes to
/// `kill(-pgid, SIGKILL)`. `engine_exec_command` ends in `exec`, so the group
/// normally has exactly one member; the group kill is what makes a
/// non-`exec`-ed grandchild (failed `ulimit`) impossible to leak.
pub fn spawn_engine_in_group(cmd: &mut std::process::Command) -> io::Result<Child> {
    use std::os::unix::process::CommandExt;
    // SAFETY: `setpgid` is async-signal-safe and the only call in the child
    // between fork and exec; it touches no allocator state.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setpgid(0, 0) != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    cmd.spawn()
}

/// Deterministically reap an engine: SIGKILL its process group (exact PGID =
/// the child PID recorded at spawn — never a pattern match), then `wait()` on
/// the PID so no zombie survives and the PID cannot be recycled underneath us.
///
/// Returns the reaped PID (for the own-process self-heal in [`wait_or_steal`]).
pub fn reap_engine(child: &mut Child, pgid: Option<i32>) -> u32 {
    let pid = child.id();
    if let Some(pgid) = pgid {
        // Only ever signal a group we created ourselves (PGID == child PID).
        if pgid > 1 && pgid as u32 == pid {
            // SAFETY: plain syscall, no memory access.
            unsafe {
                libc::kill(-pgid, libc::SIGKILL);
            }
        }
    }
    let _ = child.kill();
    let _ = child.wait();
    pid
}

/// `/proc` scan: which process is listening on `127.0.0.1:port`?
///
/// Reads `/proc/net/tcp` for the LISTEN entry (state `0A`) whose local address
/// is `0100007F:<port>`, takes its socket inode, then scans
/// `/proc/<pid>/fd` for `socket:[<inode>]`. Pure std so no new dependency is
/// needed and the diagnosis works in a stripped container without `ss`.
pub fn find_listener(port: u16) -> Option<Holder> {
    let inode = listening_inode(port)?;
    let needle = format!("socket:[{}]", inode);
    let entries = std::fs::read_dir("/proc").ok()?;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let pid: u32 = match name.to_str().and_then(|s| s.parse().ok()) {
            Some(p) => p,
            None => continue,
        };
        let fd_dir = format!("/proc/{}/fd", pid);
        let fds = match std::fs::read_dir(&fd_dir) {
            Ok(f) => f,
            Err(_) => continue, // not ours / gone
        };
        for fd in fds.flatten() {
            if let Ok(target) = std::fs::read_link(fd.path()) {
                if target.to_string_lossy() == needle {
                    return Some(Holder {
                        pid,
                        cmdline: read_cmdline(pid),
                    });
                }
            }
        }
    }
    None
}

/// The socket inode of the LISTEN entry for `127.0.0.1:port` in
/// `/proc/net/tcp` (IPv4 loopback is little-endian hex `0100007F`).
///
/// Field layout of a `/proc/net/tcp` row (0-based, after the header line):
/// `0:sl 1:local_address 2:rem_address 3:st 4:tx:rx 5:tr:tm 6:retrnsmt
///  7:uid 8:timeout 9:inode` — the `sl` column is part of the row, which is
/// why this parses by index instead of by `split_whitespace` cursor.
fn listening_inode(port: u16) -> Option<u64> {
    let table = std::fs::read_to_string("/proc/net/tcp").ok()?;
    let want_local = format!("0100007F:{:04X}", port);
    for line in table.lines().skip(1) {
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.len() < 10 {
            continue;
        }
        // f[3] == "0A" is TCP_LISTEN; "06" would be TIME_WAIT (not a holder).
        if f[1] == want_local && f[3] == "0A" {
            return f[9].parse::<u64>().ok();
        }
    }
    None
}

fn read_cmdline(pid: u32) -> String {
    std::fs::read(format!("/proc/{}/cmdline", pid))
        .map(|b| {
            b.split(|&c| c == 0)
                .filter(|s| !s.is_empty())
                .map(|s| String::from_utf8_lossy(s).into_owned())
                .collect::<Vec<_>>()
                .join(" ")
        })
        .unwrap_or_default()
}

/// Atomically choose a free loopback port (bind `:0`, read the port, drop).
///
/// Only used when the *configured* port is held by our own previous engine
/// and killing it did not release the port. The residual TOCTOU window
/// (drop → the engine's own bind) is bounded by retrying the spawn with a
/// fresh port on failure.
pub fn pick_free_port() -> io::Result<u16> {
    let socket = socket2::Socket::new(
        socket2::Domain::IPV4,
        socket2::Type::STREAM,
        Some(socket2::Protocol::TCP),
    )?;
    let _ = socket.set_reuse_address(true);
    socket.bind(&socket2::SockAddr::from(SocketAddrV4::new(
        Ipv4Addr::LOCALHOST,
        0,
    )))?;
    let addr = socket.local_addr()?;
    let port = addr.as_socket_ipv4().map(|s| s.port()).unwrap_or(0);
    drop(socket);
    if port == 0 {
        return Err(io::Error::new(
            io::ErrorKind::AddrNotAvailable,
            "ephemeral bind returned port 0",
        ));
    }
    Ok(port)
}

/// What [`wait_or_steal`] concluded about a busy port.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PortOutcome {
    /// The port became listenable (immediately or after waiting).
    Ready {
        port: u16,
        waited: Duration,
        probes: u32,
    },
    /// Our own previous engine held it, was killed, and the port was taken
    /// over — the run continues on `port`.
    Stolen {
        port: u16,
        previous: Option<u32>,
        waited: Duration,
    },
}

/// Wait for `port`, and if it stays busy decide between *self-heal* and a loud
/// foreign-holder error.
///
/// `own_pids` are the engine PIDs this runner spawned (most recent last); a
/// holder in that set is *our own* leftover and may be killed by exact PID.
/// Anything else is foreign: the error names it and the run aborts, which is
/// the only case that should ever stop a WPT run.
pub async fn wait_or_steal(
    port: u16,
    budget: Duration,
    own_pids: &[u32],
) -> Result<PortOutcome, String> {
    let start = Instant::now();
    match wait_listenable(port, budget).await {
        Ok((waited, probes)) => {
            return Ok(PortOutcome::Ready {
                port,
                waited,
                probes,
            })
        }
        Err(PortBusy::Other(e)) => return Err(format!("cannot bind port {}: {}", port, e)),
        Err(PortBusy::InUse) => {}
    }

    // Still busy after the budget. Is it ours?
    let holder = find_listener(port);
    let own = holder
        .as_ref()
        .map(|h| own_pids.contains(&h.pid))
        .unwrap_or(false);
    if own {
        let pid = holder.as_ref().map(|h| h.pid).unwrap_or(0);
        // Exact-PID kill of our own leftover engine, then a short wait.
        // SAFETY: plain syscall; the PID was just read from /proc as the
        // listener and is in our own recorded set.
        unsafe {
            libc::kill(pid as i32, libc::SIGKILL);
        }
        if let Ok((waited, _)) = wait_listenable(port, Duration::from_millis(1_000)).await {
            return Ok(PortOutcome::Stolen {
                port,
                previous: Some(pid),
                waited: start.elapsed() + waited,
            });
        }
        // Kill did not release it (e.g. stuck in the kernel). Move to a fresh
        // port instead of failing the run.
        match pick_free_port() {
            Ok(alt) => {
                return Ok(PortOutcome::Stolen {
                    port: alt,
                    previous: Some(pid),
                    waited: start.elapsed(),
                })
            }
            Err(e) => {
                return Err(format!(
                    "port {} held by our own engine pid {} and no free port could be chosen: {}",
                    port, pid, e
                ))
            }
        }
    }

    let who = match holder {
        Some(h) => h.describe(),
        None => "an unidentified process (no LISTEN entry — mid-teardown?)".to_string(),
    };
    Err(format!(
        "port {} is held by a FOREIGN process after {} ms: {}\n  \
         this runner never kills foreign processes — free the port (or set \
         KYVELIX_WPT_CDP_PORT / KYVELIX_WPT_PORT to a free one) and re-run",
        port,
        start.elapsed().as_millis(),
        who
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bind a listener and return (listener, port).
    fn bound() -> (TcpListener, u16) {
        let l = TcpListener::bind(("127.0.0.1", 0)).expect("bind ephemeral");
        let port = l.local_addr().unwrap().port();
        (l, port)
    }

    #[test]
    fn probe_reports_a_live_listener_as_busy() {
        let (_l, port) = bound();
        assert_eq!(probe_listenable(port), Err(PortBusy::InUse));
    }

    #[test]
    fn probe_accepts_a_free_port() {
        let (l, port) = bound();
        drop(l);
        assert_eq!(probe_listenable(port), Ok(()));
    }

    /// The WKA47 regression: a socket in `TIME_WAIT` on the listening port.
    ///
    /// Created deterministically: the *server* side closes first (active
    /// close ⇒ TIME_WAIT on the server's local port), which is exactly the
    /// engine-as-active-closer shape observed in `ss -tan`. The kernel
    /// transition is asynchronous, so the check polls for up to 2 s.
    ///
    /// The **contract** assertion is unconditional: the reuse-aware probe —
    /// the one the runner and the engine both use — must rebind over
    /// `TIME_WAIT`. The *contrast* half (a plain `std` bind is refused) is
    /// kernel policy (`net.ipv4.tcp_tw_reuse`): this host (tw_reuse=2) refuses
    /// it — that refusal was the WKA47 abort — while the GitHub runner kernel
    /// permits the rebind, so there it is reported rather than asserted. The
    /// old behaviour is preserved as a documented comparison, not as a
    /// kernel-dependent flake.
    #[test]
    fn reuse_probe_survives_time_wait_where_std_bind_fails() {
        let (listener, port) = bound();
        let client = std::net::TcpStream::connect(("127.0.0.1", port)).expect("connect");
        let (server_side, _) = listener.accept().expect("accept");
        drop(listener); // stop listening; the accepted socket is what matters
        drop(server_side); // server closes FIRST ⇒ TIME_WAIT on `port`
        drop(client);
        let needle = format!("0100007F:{:04X}", port);
        let in_time_wait = || {
            std::fs::read_to_string("/proc/net/tcp")
                .map(|t| {
                    t.lines().skip(1).any(|l| {
                        let f: Vec<&str> = l.split_whitespace().collect();
                        // 0:sl 1:local 2:remote 3:st … (see `listening_inode`)
                        f.len() >= 4 && f[1] == needle && f[3] == "06" // 06 = TIME_WAIT
                    })
                })
                .unwrap_or(false)
        };
        let deadline = Instant::now() + Duration::from_secs(2);
        while !in_time_wait() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        let parked = in_time_wait();
        // The reuse-aware probe (what the engine and now the runner use) is
        // always fine: nothing is listening.
        assert_eq!(
            probe_listenable(port),
            Ok(()),
            "SO_REUSEADDR probe must rebind over TIME_WAIT"
        );
        if parked {
            // …and this is the pre-WKA62 bug, preserved as evidence. Whether a
            // *plain* `bind` is refused over `TIME_WAIT` is kernel policy
            // (`net.ipv4.tcp_tw_reuse`): on this host (tw_reuse=2) it is
            // refused — the WKA47 abort — while the GitHub runner kernel
            // permits the rebind. So the strict half is asserted only where the
            // kernel enforces it, and reported (never failed) elsewhere; the
            // reuse-aware half above is the unconditional guarantee.
            match probe_listenable_strict_std(port) {
                Err(PortBusy::InUse) => {
                    // The regression, proven on this kernel: a plain std bind is
                    // refused while our probe is accepted — same port, same
                    // instant.
                    assert_eq!(
                        probe_listenable(port),
                        Ok(()),
                        "reuse probe must win where a plain bind loses"
                    );
                }
                other => {
                    eprintln!(
                        "note: this kernel allows a plain bind over TIME_WAIT on \
                         127.0.0.1:{} ({:?}; tcp_tw_reuse={}) — strict-bind half is \
                         diagnostic here, the reuse probe is the contract",
                        port,
                        other,
                        std::fs::read_to_string("/proc/sys/net/ipv4/tcp_tw_reuse")
                            .map(|s| s.trim().to_string())
                            .unwrap_or_else(|_| "?".into())
                    );
                }
            }
        } else {
            eprintln!(
                "warning: kernel did not park 127.0.0.1:{} in TIME_WAIT; \
                 strict-bind half skipped",
                port
            );
        }
    }

    #[tokio::test]
    async fn wait_returns_immediately_when_free() {
        let (l, port) = bound();
        drop(l);
        let (waited, probes) = wait_listenable(port, Duration::from_millis(200))
            .await
            .expect("free port");
        assert_eq!(probes, 1);
        assert!(waited < Duration::from_millis(100));
    }

    #[tokio::test]
    async fn wait_times_out_on_a_live_listener_and_names_it_foreign() {
        let (_l, port) = bound();
        let budget = Duration::from_millis(150);
        let started = Instant::now();
        let err = wait_or_steal(port, budget, &[])
            .await
            .expect_err("a live listener must be reported");
        assert!(started.elapsed() >= budget, "must honour the budget");
        assert!(err.contains("FOREIGN"), "message must say foreign: {}", err);
        assert!(err.contains(&port.to_string()));
        // The holder is us (the test process) — /proc resolution must find it.
        let holder = find_listener(port).expect("our own listener must be resolvable");
        assert_eq!(holder.pid, std::process::id());
        assert!(!holder.cmdline.is_empty(), "cmdline must be readable");
    }

    /// Not a test when run normally (the env var is unset): the helper body
    /// only executes when [`own_leftover_engine_is_stolen_not_failed`]
    /// re-executes this binary to stand in for "our own previous engine"
    /// holding a port. Dependency-free on purpose — no `python`/`socat`.
    #[test]
    fn wka62_hold_port_helper() {
        if let Ok(raw) = std::env::var("WKA62_HOLD_PORT") {
            if let Ok(port) = raw.parse::<u16>() {
                let _hold = TcpListener::bind(("127.0.0.1", port)).expect("hold port");
                std::thread::sleep(Duration::from_secs(30));
            }
        }
    }

    #[tokio::test]
    async fn own_leftover_engine_is_stolen_not_failed() {
        // Stand in for "our own previous engine": a process-group leader that
        // really listens on the port. Because its PID is in the runner's
        // `own_pids` set, the guard must kill it and take the port over
        // instead of aborting the run.
        let port = pick_free_port().expect("free port");
        let exe = std::env::current_exe().expect("current exe");
        let mut cmd = std::process::Command::new(exe);
        cmd.args([
            "--exact",
            "port_guard::tests::wka62_hold_port_helper",
            "--nocapture",
        ])
        .env("WKA62_HOLD_PORT", port.to_string())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
        let mut child = spawn_engine_in_group(&mut cmd).expect("spawn holder");
        let own = child.id();
        // Wait until the holder really listens (otherwise the test is vacuous).
        let deadline = Instant::now() + Duration::from_secs(10);
        while probe_listenable(port).is_ok() {
            assert!(
                Instant::now() < deadline,
                "holder never bound port {}",
                port
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        let outcome = wait_or_steal(port, Duration::from_millis(50), &[own]).await;
        match outcome {
            Ok(PortOutcome::Stolen {
                port: taken,
                previous,
                ..
            }) => {
                assert_eq!(previous, Some(own));
                assert_eq!(taken, port, "same port must be reusable after the kill");
            }
            other => panic!("expected Stolen, got {:?}", other),
        }
        assert_eq!(
            probe_listenable(port),
            Ok(()),
            "port must be free after the steal"
        );
        reap_engine(&mut child, Some(own as i32));
    }

    #[test]
    fn reap_kills_the_whole_group_including_grandchildren() {
        // `bash` without `exec` ⇒ a grandchild that a plain `child.kill()`
        // would orphan. The group kill must take both.
        let mut cmd = std::process::Command::new("bash");
        cmd.arg("-c").arg("sleep 30 & sleep 30");
        let mut child = spawn_engine_in_group(&mut cmd).expect("spawn");
        let pid = child.id() as i32;
        std::thread::sleep(Duration::from_millis(150));
        // Count the group members by scanning `pid=,pgid=` pairs (procps'
        // `-g` selects by *session*, not by PGID, so it cannot be used here).
        let members = || -> usize {
            let out = std::process::Command::new("ps")
                .args(["-eo", "pid=,pgid=,stat="])
                .output()
                .expect("ps");
            String::from_utf8_lossy(&out.stdout)
                .lines()
                .filter(|l| {
                    let mut c = l.split_whitespace();
                    let _pid = c.next();
                    let pgid = c.next().and_then(|g| g.parse::<i32>().ok());
                    let stat = c.next().unwrap_or("");
                    // A zombie holds no resources and is reaped by init — it
                    // must not make the assertion flaky.
                    pgid == Some(pid) && !stat.starts_with('Z')
                })
                .count()
        };
        let before = members();
        let reaped = reap_engine(&mut child, Some(pid));
        assert_eq!(reaped as i32, pid);
        std::thread::sleep(Duration::from_millis(150));
        assert_eq!(members(), 0, "no group member may survive (was {})", before);
        assert!(before >= 1, "group should have had members before the kill");
    }

    #[test]
    fn budget_parsing_fails_safe() {
        assert_eq!(
            release_budget_from(None),
            Duration::from_millis(DEFAULT_RELEASE_BUDGET_MS)
        );
        assert_eq!(
            release_budget_from(Some(" 250 ")),
            Duration::from_millis(250)
        );
        assert_eq!(release_budget_from(Some("0")), Duration::ZERO);
        // Garbage must not silently disable the wait.
        assert_eq!(
            release_budget_from(Some("soon")),
            Duration::from_millis(DEFAULT_RELEASE_BUDGET_MS)
        );
    }

    #[test]
    fn free_port_is_actually_bindable() {
        let p = pick_free_port().expect("pick");
        assert!(p > 1024);
        let l = TcpListener::bind(("127.0.0.1", p)).expect("bind chosen port");
        drop(l);
    }
}
