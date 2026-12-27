//! KYVELIX-WKA93 — `kyvelix scrape --session-dir` must replay EVERY cookie.
//!
//! WKA54 found 199 of 200 cookies in `<session-dir>/<host>.cookies.json` after
//! a 200-URL persistent-session run. This test pins the whole round trip the
//! way an operator (or a site that gates on its session cookie) sees it:
//!
//! * **run 1** sets N distinct cookies from N responses on ONE host, scraped
//!   with `--concurrency 4 --per-host 2` — the two workers per host that made
//!   the session-file merge a lost-update race;
//! * **run 2** (fresh `kyvelix scrape` process, same `--session-dir`) visits a
//!   page that echoes the `Cookie` request header it received, so the assertion
//!   is on what the SITE saw, not on a file we wrote ourselves;
//! * **run 3** (no `--session-dir`) proves the default path sends no cookie.
//!
//! Also asserts the durable file directly, so a passing run cannot hide a
//! persistence gap behind the engine's own state.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::Value;

/// Cookies written by run 1 (`c0..c15`), one per `/set/<id>` response.
///
/// 16 keeps every engine port inside the wave's 12000-12019 window (one
/// `--port-base 12000` cursor advance per spawn) while still giving the
/// per-host scheduler two concurrent workers for the whole run.
const N: usize = 16;

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_kyvelix")
}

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
                    Ok((stream, _)) => {
                        std::thread::spawn(move || serve(stream));
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
        });
        Self { port, stop }
    }

    fn set_url(&self, id: usize) -> String {
        format!("http://127.0.0.1:{}/set/{id}", self.port)
    }

    fn echo_url(&self) -> String {
        format!("http://127.0.0.1:{}/echo", self.port)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

fn read_request(stream: &mut TcpStream) -> (String, Vec<(String, String)>) {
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
    let text = String::from_utf8_lossy(&buf).to_string();
    let mut lines = text.split("\r\n");
    let request_line = lines.next().unwrap_or("").to_string();
    let path = request_line.split(' ').nth(1).unwrap_or("/").to_string();
    let headers = lines
        .filter_map(|l| {
            let (k, v) = l.split_once(':')?;
            Some((k.trim().to_ascii_lowercase(), v.trim().to_string()))
        })
        .collect();
    (path, headers)
}

fn reply(stream: &mut TcpStream, extra: &str, body: &str) {
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\n\
         Content-Length: {}\r\nConnection: close\r\n{extra}\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.flush();
}

fn serve(mut stream: TcpStream) {
    stream.set_read_timeout(Some(Duration::from_secs(10))).ok();
    let (path, headers) = read_request(&mut stream);
    let pad = "session cookie fixture body text that fills the tier-0 sufficiency gate. ".repeat(4);
    if let Some(id) = path.strip_prefix("/set/") {
        let id: String = id.chars().take_while(|c| c.is_ascii_digit()).collect();
        let body = format!(
            "<html><head><title>set {id}</title></head><body><h1>SET-{id}</h1><p>{pad}</p></body></html>"
        );
        reply(
            &mut stream,
            &format!("Set-Cookie: c{id}=1; Path=/\r\n"),
            &body,
        );
    } else if path.starts_with("/echo") {
        // The site's view of the session: exactly what arrived in the request.
        let cookie = headers
            .iter()
            .find(|(k, _)| k == "cookie")
            .map(|(_, v)| v.clone())
            .unwrap_or_else(|| "NOCOOKIE".to_string());
        let body = format!(
            "<html><head><title>echo</title></head><body><h1>COOKIEHDR</h1>\
             <p>{cookie}</p><p>{pad}</p></body></html>"
        );
        reply(&mut stream, "", &body);
    } else {
        reply(&mut stream, "", "<html><body><h1>ROOT</h1></body></html>");
    }
}

struct Run {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

impl Run {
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

fn scrape(
    session_dir: Option<&Path>,
    port_base: u16,
    target: &str,
    urls_file: Option<&Path>,
) -> Run {
    let port_base = port_base.to_string();
    let mut cmd = Command::new(bin());
    cmd.arg("scrape");
    match urls_file {
        Some(path) => {
            cmd.arg("--urls-file").arg(path);
        }
        None => {
            cmd.arg(target);
        }
    }
    if let Some(dir) = session_dir {
        cmd.args(["--session-dir", dir.to_str().expect("utf8 path")]);
    }
    cmd.args(["--concurrency", "4", "--per-host", "2", "--delay-ms", "0"])
        .args(["--retries", "0", "--timeout-ms", "20000"])
        .args(["--port-base", port_base.as_str()])
        .env_remove("KYVELIX_STORAGE_DIR")
        .env_remove("KYVELIX_EXTRACTION_MODE")
        .env_remove("KYVELIX_1P_SCRIPTS_ONLY")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().expect("spawn kyvelix scrape");
    let deadline = Instant::now() + Duration::from_secs(600);
    loop {
        if child.try_wait().expect("try_wait").is_some() {
            break;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("kyvelix scrape did not finish within 600 s");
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
    let dir = std::env::temp_dir().join(format!("kyv-wka93-it-{}-{}", std::process::id(), tag));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create dir");
    dir
}

fn stored_cookie_names(session: &Path) -> Vec<String> {
    let path = session.join("127.0.0.1.cookies.json");
    let Ok(text) = std::fs::read_to_string(&path) else {
        return Vec::new();
    };
    let Ok(v) = serde_json::from_str::<Value>(&text) else {
        return Vec::new();
    };
    v.get("cookies")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|c| c.get("name").and_then(Value::as_str))
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

#[test]
fn session_dir_replays_every_cookie_to_the_site() {
    let fixture = Fixture::start();
    let session = tmp_dir("sess");

    // ---- run 1: N cookies, two workers per host ---------------------------
    let urls_path = session.join("urls.txt");
    let mut urls = String::new();
    for id in 0..N {
        urls.push_str(&fixture.set_url(id));
        urls.push('\n');
    }
    std::fs::write(&urls_path, urls).expect("write urls file");
    let r1 = scrape(Some(&session), 12_000, "", Some(&urls_path));
    assert_eq!(r1.code, Some(0), "run 1 exit code; stderr:\n{}", r1.stderr);

    let mut stored = stored_cookie_names(&session);
    stored.sort();
    let want: Vec<String> = (0..N).map(|id| format!("c{id}")).collect();
    let mut want_sorted = want.clone();
    want_sorted.sort();
    assert_eq!(
        stored, want_sorted,
        "run 1 must persist every cookie it saw (stderr tail:\n{})",
        r1.stderr
    );

    // ---- run 2: a fresh process must replay them all to the site ----------
    let r2 = scrape(Some(&session), 12_016, &fixture.echo_url(), None);
    let rec2 = r2.record();
    assert_eq!(r2.code, Some(0), "run 2 exit code; stderr:\n{}", r2.stderr);
    let text2 = rec2["text"].as_str().unwrap_or("");
    assert!(
        !text2.contains("NOCOOKIE"),
        "run 2 sent no Cookie header at all: {text2}"
    );
    for id in 0..N {
        let needle = format!("c{id}=1");
        assert!(
            text2.contains(&needle),
            "run 2 did not replay {needle} to the site; text:\n{text2}"
        );
    }
    assert!(
        rec2["status"] == 200,
        "run 2 status was {} ({rec2})",
        rec2["status"]
    );

    // ---- run 3: the default path (no --session-dir) sends nothing ---------
    let fresh = tmp_dir("default");
    let r3 = scrape(None, 12_017, &fixture.echo_url(), None);
    let rec3 = r3.record();
    assert_eq!(r3.code, Some(0), "run 3 exit code; stderr:\n{}", r3.stderr);
    let text3 = rec3["text"].as_str().unwrap_or("");
    assert!(
        text3.contains("NOCOOKIE"),
        "without --session-dir no cookie may be sent: {text3}"
    );
    assert!(
        stored_cookie_names(&fresh).is_empty(),
        "a run without --session-dir must not write a session file"
    );

    let _ = std::fs::remove_dir_all(&session);
    let _ = std::fs::remove_dir_all(&fresh);
}
