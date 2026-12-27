//! KYVELIX-WKA42 — `kyvelix scrape --session-dir` persists the WHOLE session.
//!
//! WKA39 shipped cookies only. WKA42 wires `localStorage`, `sessionStorage` and
//! IndexedDB through the `stor` crate, per host, and `--reset-session` clears
//! every one of them. This test proves it the way the operator sees it:
//!
//! * **run 1** (`?run=r1`, empty session dir): the fixture page writes
//!   `localStorage['wka42-ls']`, `sessionStorage['wka42-ss']`, and an
//!   IndexedDB record (in response to the CLI's `kyvelix-idb-ready` event);
//! * **run 2** (a *fresh* `kyvelix scrape` process, same `--session-dir`): the
//!   page reads all three back — the values can only come from run 1, because
//!   run 2 never writes;
//! * **run 3** (`--reset-session`): the page reads `null`/`wrote` — a clean
//!   profile.
//!
//! The durable files are asserted directly too, so a "passing" run cannot hide
//! a persistence gap behind page-side caching.
//!
//! Runs `--full-compat` so page JS actually executes (extraction mode may skip
//! JS entirely on a tier-0 page) and `--js-backend quickjs` for determinism.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::Value;

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_kyvelix")
}

/// The fixture page. `?run=r1` seeds the values; every run snapshots what the
/// document sees **at load** into `#out` (so a restore that happened only
/// after the document loaded cannot fake it) and reports its IndexedDB result
/// into `#out2` in response to the CLI's `kyvelix-idb-ready` event.
const PAGE: &str = r#"<!doctype html><html><head><title>wka42 session</title></head><body>
<div id="out">pending</div><div id="out2">pending</div>
<script>
(function(){
  var out = document.getElementById('out');
  var out2 = document.getElementById('out2');
  var run = 'r0';
  try { run = new URLSearchParams(location.search).get('run') || 'r0'; } catch (e) {}
  if (run === 'r1') {
    try {
      if (localStorage.getItem('wka42-ls') === null) localStorage.setItem('wka42-ls', 'from-r1');
      if (sessionStorage.getItem('wka42-ss') === null) sessionStorage.setItem('wka42-ss', 'ss-r1');
    } catch (e) {}
  }
  // Load-time snapshot: proves the *pre-navigation* restore, because page
  // scripts run before the CLI can touch the live realm again.
  var ls = 'null', ss = 'null';
  try { ls = String(localStorage.getItem('wka42-ls')); } catch (e) {}
  try { ss = String(sessionStorage.getItem('wka42-ss')); } catch (e) {}
  out.textContent = 'ls=' + ls + ';ss=' + ss;
  out2.textContent = 'idb=pending';
  document.addEventListener('kyvelix-idb-ready', function(){
    try {
      var req = indexedDB.open('wka42', 1);
      req.onupgradeneeded = function(){};
      req.onsuccess = function(){
        try {
          var st = req.result.transaction('kv', 'readwrite').objectStore('kv');
          var g = st.get('k1');
          g.onsuccess = function(){
            if (g.result === undefined) {
              var p = st.put({n: 42}, 'k1');
              p.onsuccess = function(){ out2.textContent = 'idb=wrote'; };
            } else {
              out2.textContent = 'idb=' + JSON.stringify(g.result);
            }
          };
        } catch (e) { out2.textContent = 'idb=err'; }
      };
    } catch (e) { out2.textContent = 'idb=err'; }
  });
})();
</script></body></html>"#;

struct Fixture {
    port: u16,
    stop: Arc<AtomicBool>,
}

impl Fixture {
    fn start() -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind fixture");
        listener.set_nonblocking(true).expect("nonblocking");
        let port = listener.local_addr().expect("addr").port();
        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        std::thread::spawn(move || {
            while !flag.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        stream.set_read_timeout(Some(Duration::from_secs(5))).ok();
                        let mut buf = Vec::new();
                        let mut chunk = [0u8; 1024];
                        loop {
                            match stream.read(&mut chunk) {
                                Ok(0) => break,
                                Ok(n) => {
                                    buf.extend_from_slice(&chunk[..n]);
                                    if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                                        break;
                                    }
                                }
                                Err(_) => break,
                            }
                        }
                        let response = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\n\
                             Content-Length: {}\r\nConnection: close\r\n\r\n{}",
                            PAGE.len(),
                            PAGE
                        );
                        let _ = stream.write_all(response.as_bytes());
                        let _ = stream.flush();
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Self { port, stop }
    }

    fn url(&self, run: &str) -> String {
        format!("http://127.0.0.1:{}/fixture?run={run}", self.port)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

struct Run {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

impl Run {
    /// The first JSONL record (one per URL), parsed.
    fn record(&self) -> Value {
        for line in self.stdout.lines() {
            let line = line.trim();
            if !line.starts_with('{') {
                continue;
            }
            if let Ok(v) = serde_json::from_str::<Value>(line) {
                if v.get("url").is_some() {
                    return v;
                }
            }
        }
        panic!("no per-URL JSON record on stdout:\n{}", self.stdout);
    }
}

fn scrape(session_dir: &Path, port_base: u16, url: &str, reset: bool) -> Run {
    let port_base = port_base.to_string();
    let mut cmd = Command::new(bin());
    cmd.args(["scrape", url])
        .args(["--session-dir", session_dir.to_str().expect("utf8 path")])
        .args(["--full-compat", "--js-backend", "quickjs"])
        .args(["--concurrency", "1", "--per-host", "1", "--retries", "0"])
        .args(["--timeout-ms", "20000"])
        .args(["--port-base", port_base.as_str()])
        // The scrape CLI is the subject under test; never let an inherited
        // storage root from the test environment shadow the session dir.
        .env_remove("KYVELIX_STORAGE_DIR")
        .env_remove("KYVELIX_EXTRACTION_MODE")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if reset {
        cmd.arg("--reset-session");
    }
    let mut child = cmd.spawn().expect("spawn kyvelix scrape");
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        if child.try_wait().expect("try_wait").is_some() {
            break;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("kyvelix scrape did not finish within 120 s");
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    let out = child.wait_with_output().expect("wait_with_output");
    Run {
        code: out.status.code(),
        stdout: String::from_utf8_lossy(&out.stdout).to_string(),
        stderr: String::from_utf8_lossy(&out.stderr).to_string(),
    }
}

fn tmp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("kyv-wka42-it-{}-{}", std::process::id(), tag));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create session dir");
    dir
}

/// Deepest set of regular files under `root` whose contents contain `needle`.
fn files_containing(root: &Path, needle: &str) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(read) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in read.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if let Ok(text) = std::fs::read_to_string(&path) {
                if text.contains(needle) {
                    found.push(path);
                }
            }
        }
    }
    found
}

#[test]
fn session_dir_persists_local_session_and_indexeddb_across_processes_and_resets_clean() {
    let fixture = Fixture::start();
    let session = tmp_dir("sess");

    // ---- run 1: write (fresh process, empty session dir) -------------------
    let r1 = scrape(&session, 9750, &fixture.url("r1"), false);
    let rec1 = r1.record();
    assert_eq!(r1.code, Some(0), "run 1 exit code; stderr:\n{}", r1.stderr);
    assert_eq!(rec1["status"], 200, "run 1 status; record: {rec1}");
    let text1 = rec1["text"].as_str().unwrap_or("");
    assert!(
        text1.contains("ls=from-r1;ss=ss-r1"),
        "run 1 must write and see its own localStorage/sessionStorage: {text1}"
    );
    assert!(text1.contains("idb=wrote"), "run 1 IndexedDB write missing: {text1}");

    // The durable files exist for this host, under the session directory.
    assert!(
        !files_containing(&session, "from-r1").is_empty(),
        "no durable localStorage file under {}",
        session.display()
    );
    assert!(
        !files_containing(&session, "ss-r1").is_empty(),
        "no durable sessionStorage file under {}",
        session.display()
    );
    assert!(
        !files_containing(&session, "\"k1\"").is_empty(),
        "no durable IndexedDB record under {}",
        session.display()
    );

    // ---- run 2: read back (fresh process, same session dir) ---------------
    let r2 = scrape(&session, 9760, &fixture.url("r2"), false);
    let rec2 = r2.record();
    assert_eq!(r2.code, Some(0), "run 2 exit code; stderr:\n{}", r2.stderr);
    assert_eq!(rec2["status"], 200, "run 2 status; record: {rec2}");
    let text2 = rec2["text"].as_str().unwrap_or("");
    assert!(
        text2.contains("ls=from-r1;ss=ss-r1"),
        "run 2 must restore localStorage AND sessionStorage before page scripts ran: {text2}"
    );
    assert!(
        text2.contains("idb={\"n\":42}"),
        "run 2 did not restore the IndexedDB record: {text2}"
    );
    assert!(
        r2.stderr.contains("[session]") && r2.stderr.contains("idb restored=1"),
        "run 2 must report the restored IndexedDB record; stderr:\n{}",
        r2.stderr
    );

    // ---- run 3: --reset-session is a clean profile ------------------------
    let r3 = scrape(&session, 9770, &fixture.url("r3"), true);
    let rec3 = r3.record();
    assert_eq!(r3.code, Some(0), "run 3 exit code; stderr:\n{}", r3.stderr);
    let text3 = rec3["text"].as_str().unwrap_or("");
    assert!(
        text3.contains("ls=null;ss=null"),
        "run 3 must start with an empty profile (no localStorage/sessionStorage): {text3}"
    );
    assert!(
        text3.contains("idb=wrote"),
        "run 3 must start with no IndexedDB record: {text3}"
    );

    let _ = std::fs::remove_dir_all(&session);
}
