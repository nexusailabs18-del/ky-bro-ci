//! KYVELIX-W452A — QuickJS navigation serialization end-to-end probe (crates/jsrt only).
//!
//! Serves the W425A local fixtures over loopback, drives the real release
//! `kyvelix` binary over the FD 3/4 CDP pipe in extraction mode, and measures:
//!   * TTE (nav send -> `Kyvelix.extract` text contains marker)
//!   * `Kyvelix.extract` steady-state call time
//!   * `document.documentElement.outerHTML` serialization time (the
//!     `sync_document_mirror` path) and its byte length
//!   * `Runtime.evaluate` of a large JSON.stringify (DOM payload serialization)
//!
//! Usage:
//!   cargo run -p jsrt --example w452a_nav_bench -- --bin <kyvelix> \
//!       [--engine quickjs|jsc] [--fixture hn|github|large|static] [--runs 3]

#[cfg(unix)]
fn main() {
    imp::run();
}

#[cfg(not(unix))]
fn main() {
    eprintln!("w452a_nav_bench: POSIX FD 3/4 pipe transport only (unix)");
}

#[cfg(unix)]
mod imp {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::os::unix::io::FromRawFd;
    use std::os::unix::process::CommandExt;
    use std::process::{Child, Command, Stdio};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    const ROOT: &str = "/tmp/opencode/w425a-fixtures";

    fn serve() -> (u16, Arc<AtomicBool>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().unwrap().port();
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = Arc::clone(&stop);
        std::thread::spawn(move || {
            listener.set_nonblocking(true).ok();
            while !stop2.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut s, _)) => {
                        let mut buf = [0u8; 4096];
                        let n = s.read(&mut buf).unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]);
                        let path = req
                            .lines()
                            .next()
                            .and_then(|l| l.split_whitespace().nth(1))
                            .unwrap_or("/");
                        let rel = path.trim_start_matches('/');
                        let rel = if rel.is_empty() { "index.html" } else { rel };
                        let file = format!("{ROOT}/{rel}");
                        let (body, ct) = match std::fs::read(&file) {
                            Ok(b) => {
                                let ct = if file.ends_with(".css") {
                                    "text/css"
                                } else if file.ends_with(".js") {
                                    "application/javascript"
                                } else if file.ends_with(".svg") {
                                    "image/svg+xml"
                                } else if file.ends_with(".html") {
                                    "text/html; charset=utf-8"
                                } else {
                                    "application/octet-stream"
                                };
                                (b, ct)
                            }
                            Err(_) => (b"not found".to_vec(), "text/plain"),
                        };
                        let head = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = s.write_all(head.as_bytes());
                        let _ = s.write_all(&body);
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
        });
        (port, stop)
    }

    fn make_pipe() -> (i32, i32) {
        let mut fds = [0i32; 2];
        let rc = unsafe { libc::pipe(fds.as_mut_ptr()) };
        assert_eq!(rc, 0, "pipe(2) failed");
        (fds[0], fds[1])
    }

    struct Engine {
        child: Child,
        tx: std::fs::File,
        rx: std::fs::File,
        next_id: i64,
        spawned: Instant,
        log_path: String,
        buf: Vec<u8>,
    }

    impl Engine {
        fn spawn(bin: &str, engine: &str, env: &[(String, String)], profile_dir: &str, log: &str) -> Engine {
            let (child_read, parent_write) = make_pipe();
            let (parent_read, child_write) = make_pipe();
            let stderr = std::fs::File::create(log).expect("log file");
            let mut cmd = Command::new(bin);
            cmd.args([
                "--headless",
                "--remote-debugging-port",
                "0",
                "--remote-debugging-pipe",
                "/dev/fd/3",
                "--log-level",
                "info",
                "--js-backend",
                engine,
                "--profile",
                "chrome131-win11",
                "--profile-dir",
                profile_dir,
            ]);
            for (k, v) in env {
                cmd.env(k, v);
            }
            cmd.env("KYVELIX_PRELUDE_DISK_CACHE", "0");
            unsafe {
                cmd.pre_exec(move || {
                    if libc::dup2(child_read, 3) < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    if libc::dup2(child_write, 4) < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    if child_read != 3 && child_read != 4 {
                        libc::close(child_read);
                    }
                    if child_write != 3 && child_write != 4 {
                        libc::close(child_write);
                    }
                    Ok(())
                });
            }
            cmd.stdin(Stdio::null());
            cmd.stdout(Stdio::null());
            cmd.stderr(stderr);
            let child = cmd.spawn().expect("spawn kyvelix");
            let spawned = Instant::now();
            Engine {
                child,
                tx: unsafe { std::fs::File::from_raw_fd(parent_write) },
                rx: unsafe { std::fs::File::from_raw_fd(parent_read) },
                next_id: 1,
                spawned,
                log_path: log.to_string(),
                buf: Vec::with_capacity(8192),
            }
        }

        fn send(&mut self, v: &serde_json::Value) {
            let mut buf = serde_json::to_vec(v).expect("json");
            buf.push(0);
            self.tx.write_all(&buf).expect("pipe write");
            self.tx.flush().ok();
        }

        fn read_frame(&mut self, timeout: Duration) -> Option<serde_json::Value> {
            let fd = std::os::unix::io::AsRawFd::as_raw_fd(&self.rx);
            let deadline = Instant::now() + timeout;
            loop {
                if let Some(pos) = self.buf.iter().position(|&b| b == 0) {
                    let frame: Vec<u8> = self.buf.drain(..=pos).collect();
                    let text = String::from_utf8_lossy(&frame[..frame.len() - 1]).into_owned();
                    return serde_json::from_str(&text).ok();
                }
                let now = Instant::now();
                if now >= deadline {
                    return None;
                }
                let ms = (deadline - now).as_millis().min(50) as i32;
                let mut pfd = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
                let rc = unsafe { libc::poll(&mut pfd, 1, ms) };
                if rc == 0 {
                    continue;
                }
                if rc < 0 {
                    return None;
                }
                let mut chunk = [0u8; 65536];
                match self.rx.read(&mut chunk) {
                    Ok(0) => return None,
                    Ok(n) => self.buf.extend_from_slice(&chunk[..n]),
                    Err(_) => return None,
                }
            }
        }

        fn call(
            &mut self,
            method: &str,
            params: serde_json::Value,
            session: Option<&str>,
        ) -> Result<serde_json::Value, String> {
            let id = self.next_id;
            self.next_id += 1;
            let mut req = serde_json::json!({ "id": id, "method": method, "params": params });
            if let Some(s) = session {
                req["sessionId"] = serde_json::Value::String(s.to_string());
            }
            self.send(&req);
            let deadline = Instant::now() + Duration::from_secs(120);
            loop {
                if Instant::now() >= deadline {
                    return Err(format!("{method}: timeout"));
                }
                let v = match self.read_frame(Duration::from_secs(60)) {
                    Some(v) => v,
                    None => return Err(format!("{method}: pipe closed (log {})", self.log_path)),
                };
                if v.get("id").and_then(|x| x.as_i64()) != Some(id) {
                    continue;
                }
                if let Some(err) = v.get("error") {
                    return Err(format!("{method}: {err}"));
                }
                return Ok(v.get("result").cloned().unwrap_or(serde_json::Value::Null));
            }
        }

        fn evaluate(&mut self, session: &str, expr: &str) -> Result<serde_json::Value, String> {
            let r = self.call(
                "Runtime.evaluate",
                serde_json::json!({ "expression": expr, "returnByValue": true, "awaitPromise": true }),
                Some(session),
            )?;
            if let Some(ex) = r.get("exceptionDetails") {
                return Err(format!("evaluate exception: {ex}"));
            }
            Ok(r.get("result").and_then(|v| v.get("value")).cloned().unwrap_or(serde_json::Value::Null))
        }

        fn kill(mut self) {
            let pid = self.child.id() as i32;
            let _ = self.child.kill();
            unsafe {
                libc::kill(pid, libc::SIGTERM);
            }
            let _ = self.child.wait();
        }
    }

    fn run_one(bin: &str, engine: &str, fixture: &str, port: u16, run_id: usize, url_override: Option<&str>) -> Result<(), String> {
        let env: Vec<(String, String)> = vec![
            ("KYVELIX_EXTRACTION_MODE".into(), "1".into()),
            ("KYVELIX_EXTRACTION_JSC".into(), if engine == "jsc" { "1".into() } else { "0".into() }),
            ("KYVELIX_LOG_FORMAT".into(), "compact".into()),
            ("KYVELIX_PERF_TIMING".into(), "1".into()),
        ];
        let profile_dir = format!("/tmp/opencode/w452a-prof-{}-{run_id}", std::process::id());
        std::fs::create_dir_all(&profile_dir).ok();
        let log = format!("/tmp/opencode/w452a-engine-{engine}-{fixture}-{run_id}.log");
        let mut e = Engine::spawn(bin, engine, &env, &profile_dir, &log);
        let spawned = e.spawned;
        loop {
            match e.call("Browser.getVersion", serde_json::json!({}), None) {
                Ok(_) => break,
                Err(_) => {
                    if spawned.elapsed() > Duration::from_secs(20) {
                        e.kill();
                        return Err("handshake timeout".into());
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
            }
        }
        let t = e.call("Target.createTarget", serde_json::json!({ "url": "about:blank" }), None)?;
        let tid = t.get("targetId").and_then(|v| v.as_str()).ok_or("no targetId")?.to_string();
        let a = e.call("Target.attachToTarget", serde_json::json!({ "targetId": tid, "flatten": true }), None)?;
        let sid = a.get("sessionId").and_then(|v| v.as_str()).ok_or("no sessionId")?.to_string();
        e.call("Page.enable", serde_json::json!({}), Some(&sid))?;
        e.call("Runtime.enable", serde_json::json!({}), Some(&sid))?;

        let url = match url_override {
            Some(u) => u.to_string(),
            None => format!("http://127.0.0.1:{port}/{fixture}/index.html"),
        };
        let nav0 = Instant::now();
        e.call("Page.navigate", serde_json::json!({ "url": url }), Some(&sid))?;
        let mut tte = -1.0f64;
        let mut extract_ms = -1.0f64;
        let mut text_len = 0usize;
        for _ in 0..600 {
            let t0 = Instant::now();
            let r = e.call("Kyvelix.extract", serde_json::json!({}), Some(&sid));
            let dt = t0.elapsed().as_secs_f64() * 1000.0;
            if let Ok(v) = r {
                let text = v.get("text").and_then(|x| x.as_str()).unwrap_or("");
                if !text.is_empty() {
                    tte = nav0.elapsed().as_secs_f64() * 1000.0;
                    extract_ms = dt;
                    text_len = text.len();
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        // outerHTML serialization (sync_document_mirror path) — only for
        // materialized (script) documents; deferred targets materialize here.
        let t0 = Instant::now();
        let outer = e.evaluate(&sid, "document.documentElement.outerHTML.length").unwrap_or(serde_json::Value::Null);
        let outer_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let outer_len = outer.as_u64().unwrap_or(0);
        // JSON.stringify of the whole DOM (prelude payload serialization).
        let t0 = Instant::now();
        let js = e
            .evaluate(&sid, "(function(){try{return JSON.stringify(document.documentElement.outerHTML).length}catch(e){return -1}})()")
            .unwrap_or(serde_json::Value::Null);
        let stringify_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let js_len = js.as_i64().unwrap_or(-1);
        // Second extract (steady state).
        let t0 = Instant::now();
        let _ = e.call("Kyvelix.extract", serde_json::json!({}), Some(&sid));
        let extract2_ms = t0.elapsed().as_secs_f64() * 1000.0;

        println!(
            "{engine} {fixture} run{run_id} | tte_ms={tte:.1} | extract_ms={extract_ms:.1} | extract2_ms={extract2_ms:.1} | text_len={text_len} | outerHTML_ms={outer_ms:.1} len={outer_len} | stringify_ms={stringify_ms:.1} len={js_len}"
        );
        e.kill();
        std::fs::remove_dir_all(&profile_dir).ok();
        Ok(())
    }

    pub fn run() {
        let args: Vec<String> = std::env::args().collect();
        let mut bin = String::new();
        let mut engine = "quickjs".to_string();
        let mut fixtures = vec!["hn".to_string(), "github".to_string(), "large".to_string()];
        let mut runs = 1usize;
        let mut url_override: Option<String> = None;
        let mut i = 1;
        while i < args.len() {
            match args[i].as_str() {
                "--bin" => {
                    bin = args[i + 1].clone();
                    i += 2;
                }
                "--engine" => {
                    engine = args[i + 1].clone();
                    i += 2;
                }
                "--fixture" => {
                    fixtures = args[i + 1].split(',').map(str::to_string).collect();
                    i += 2;
                }
                "--runs" => {
                    runs = args[i + 1].parse().unwrap_or(1);
                    i += 2;
                }
                "--url" => {
                    url_override = Some(args[i + 1].clone());
                    i += 2;
                }
                _ => i += 1,
            }
        }
        if bin.is_empty() {
            eprintln!("--bin <kyvelix> required");
            std::process::exit(2);
        }
        let (port, stop) = serve();
        for r in 0..runs {
            for f in &fixtures {
                if let Err(e) = run_one(&bin, &engine, f, port, r, url_override.as_deref()) {
                    println!("{engine} {f} run{r} | ERROR {e}");
                }
            }
        }
        stop.store(true, Ordering::Relaxed);
    }
}
