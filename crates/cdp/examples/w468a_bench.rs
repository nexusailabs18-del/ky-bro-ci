//! KYVELIX-W468A — cdp startup / single-connection throughput / native / vis bench.
//!
//! Spawns the release engine binary and drives it over CDP WebSocket against a
//! tiny loopback fixture server. No repo temp files; logs go to /tmp/opencode.
//!
//! Usage:
//!   cargo run --release -p cdp --example w468a_bench -- \
//!     --binary /mnt/sharedata/tmp/opencode/target-w468a/release/kyvelix \
//!     --mode all --jobs 20

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio_tungstenite::tungstenite::Message;

// ---------------------------------------------------------------------------
// Fixture server
// ---------------------------------------------------------------------------

fn marker() -> &'static str {
    "W468A-MARKER-42"
}

fn static_html(size: usize) -> String {
    let mut s = String::new();
    s.push_str("<!doctype html><html><head><title>W468A static</title></head><body>");
    s.push_str("<div id=out>W468A-MARKER-42</div>");
    let mut i = 0;
    while s.len() < size {
        s.push_str(&format!("<p class=c{i}>row {i} <a href=/p/{i}>link {i}</a></p>", i = i));
        i += 1;
    }
    s.push_str("</body></html>");
    s
}

fn scripted_html() -> String {
    let mut s = String::new();
    s.push_str("<!doctype html><html><head><title>W468A scripted</title></head><body>");
    s.push_str("<div id=out>loading</div>");
    let mut i = 0;
    while s.len() < 45_000 {
        s.push_str(&format!("<p class=s{i}>scripted row {i} <a href=/s/{i}>s {i}</a></p>", i = i));
        i += 1;
    }
    s.push_str("<script>var M='W468A-'+'MARKER-42';setTimeout(function(){document.getElementById('out').textContent=M;},0);</script>");
    s.push_str("</body></html>");
    s
}

fn vis_media_html() -> String {
    r#"<!doctype html><html><head><title>W468A vis media</title>
<style>@media (max-width:9999px){.honeypot{display:none}}</style></head><body>
<div id="visible">VISIBLE_TOKEN</div>
<div class="honeypot">HIDDEN_MEDIA_TOKEN</div>
</body></html>"#
        .to_string()
}

fn vis_import_html() -> String {
    r#"<!doctype html><html><head><title>W468A vis import</title>
<link rel="stylesheet" href="/imp.css"></head><body>
<div id="visible">VISIBLE_TOKEN</div>
<div class="honeypot">HIDDEN_IMPORT_TOKEN</div>
</body></html>"#
        .to_string()
}

fn route(path: &str) -> (u16, &'static str, Vec<u8>) {
    let p = path.split('?').next().unwrap_or("/");
    match p {
        "/static" => (200, "text/html", static_html(12_000).into_bytes()),
        "/static20" => (200, "text/html", static_html(21_000).into_bytes()),
        "/scripted" => (200, "text/html", scripted_html().into_bytes()),
        "/vis-media" => (200, "text/html", vis_media_html().into_bytes()),
        "/vis-import" => (200, "text/html", vis_import_html().into_bytes()),
        "/imp.css" => (200, "text/css", b"@import url(\"/imp2.css\");\n".to_vec()),
        "/imp2.css" => (200, "text/css", b".honeypot{display:none}\n".to_vec()),
        _ => (404, "text/plain", b"not found".to_vec()),
    }
}

fn start_fixture() -> (u16, Arc<AtomicBool>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let stop = Arc::new(AtomicBool::new(false));
    let stop2 = stop.clone();
    std::thread::spawn(move || {
        listener.set_nonblocking(true).ok();
        while !stop2.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    // One thread per connection: prewarm/preconnect sockets
                    // sit idle until the navigation reuses them.
                    std::thread::spawn(move || {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                        let mut buf = [0u8; 4096];
                        let n = stream.read(&mut buf).unwrap_or(0);
                        if n == 0 {
                            return;
                        }
                        let req = String::from_utf8_lossy(&buf[..n]);
                        let path = req
                            .lines()
                            .next()
                            .and_then(|l| l.split_whitespace().nth(1))
                            .unwrap_or("/");
                        let (status, ct, body) = route(path);
                        let head = format!(
                            "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            status,
                            if status == 200 { "OK" } else { "Not Found" },
                            ct,
                            body.len()
                        );
                        let _ = stream.write_all(head.as_bytes());
                        let _ = stream.write_all(&body);
                        let _ = stream.flush();
                    });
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

// ---------------------------------------------------------------------------
// Engine process + CDP client
// ---------------------------------------------------------------------------

struct Engine {
    child: Child,
    port: u16,
    boot_ms: f64,
    stderr_path: Option<String>,
}

fn http_get(port: u16, path: &str) -> Option<String> {
    let mut s = TcpStream::connect(("127.0.0.1", port)).ok()?;
    s.set_read_timeout(Some(Duration::from_millis(500))).ok()?;
    let req = format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n");
    s.write_all(req.as_bytes()).ok()?;
    let mut out = String::new();
    s.read_to_string(&mut out).ok()?;
    Some(out)
}

fn spawn_engine(binary: &str, port: u16, envs: &[(String, String)], stderr: &str) -> Engine {
    let t0 = Instant::now();
    let mut cmd = Command::new(binary);
    cmd.arg("--remote-debugging-port").arg(port.to_string());
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let stderr_path = match stderr {
        "null" => {
            cmd.stderr(Stdio::null());
            None
        }
        "file" => {
            let p = format!("/tmp/opencode/w468a-stderr-{port}.log");
            let f = std::fs::File::create(&p).unwrap();
            cmd.stderr(Stdio::from(f));
            Some(p)
        }
        _ => {
            cmd.stderr(Stdio::piped());
            None
        }
    };
    cmd.stdout(Stdio::null());
    let mut child = cmd.spawn().expect("spawn engine");
    // Drain stderr in a thread when piped so the child never blocks.
    if let Some(err) = child.stderr.take() {
        std::thread::spawn(move || {
            let mut r = err;
            let mut buf = [0u8; 8192];
            let mut total: u64 = 0;
            loop {
                match r.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => total += n as u64,
                }
            }
            let _ = total;
        });
    }
    let mut boot_ms = -1.0;
    for _ in 0..2000 {
        if let Some(resp) = http_get(port, "/json/version") {
            if resp.contains("Browser") {
                boot_ms = t0.elapsed().as_secs_f64() * 1000.0;
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    Engine { child, port, boot_ms, stderr_path }
}

impl Engine {
    fn rss_mb(&self) -> f64 {
        let pid = self.child.id();
        let s = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap_or_default();
        for line in s.lines() {
            if let Some(v) = line.strip_prefix("VmRSS:") {
                let kb: f64 = v.split_whitespace().next().unwrap_or("0").parse().unwrap_or(0.0);
                return kb / 1024.0;
            }
        }
        0.0
    }
    fn kill(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct Cdp {
    ws: tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    next_id: i64,
    events: Vec<Value>,
}

impl Cdp {
    async fn connect(port: u16) -> Self {
        let url = format!("ws://127.0.0.1:{port}/devtools/browser/w468a");
        let (ws, _) = tokio_tungstenite::connect_async(&url).await.expect("ws connect");
        Cdp { ws, next_id: 1, events: Vec::new() }
    }

    async fn send(&mut self, method: &str, params: Value, session: Option<&str>) -> i64 {
        let id = self.next_id;
        self.next_id += 1;
        let mut msg = json!({ "id": id, "method": method, "params": params });
        if let Some(s) = session {
            msg["sessionId"] = json!(s);
        }
        self.ws
            .send(Message::Text(msg.to_string()))
            .await
            .expect("ws send");
        id
    }

    async fn read_one(&mut self, timeout: Duration) -> Option<Value> {
        match tokio::time::timeout(timeout, self.ws.next()).await {
            Ok(Some(Ok(Message::Text(t)))) => serde_json::from_str(&t).ok(),
            Ok(Some(Ok(Message::Ping(p)))) => {
                let _ = self.ws.send(Message::Pong(p)).await;
                None
            }
            _ => None,
        }
    }

    async fn wait_resp(&mut self, id: i64, timeout: Duration) -> Value {
        let deadline = Instant::now() + timeout;
        loop {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                panic!("timeout waiting for response id {id}");
            }
            let Some(v) = self.read_one(rem).await else { continue };
            if v.get("id").and_then(Value::as_i64) == Some(id) {
                return v;
            }
            if v.get("method").is_some() {
                self.events.push(v);
            }
        }
    }

    async fn call(&mut self, method: &str, params: Value, session: Option<&str>) -> Value {
        let id = self.send(method, params, session).await;
        self.wait_resp(id, Duration::from_secs(30)).await
    }

    async fn wait_event(&mut self, method: &str, timeout: Duration) -> Option<Value> {
        if let Some(pos) = self.events.iter().position(|e| e["method"] == method) {
            return Some(self.events.remove(pos));
        }
        let deadline = Instant::now() + timeout;
        loop {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return None;
            }
            let Some(v) = self.read_one(rem).await else { continue };
            if v.get("method").and_then(Value::as_str) == Some(method) {
                return Some(v);
            }
            if v.get("method").is_some() {
                self.events.push(v);
            }
        }
    }

    /// Wait for Page.loadEventFired on `sid` (works with non-blocking
    /// Page.navigate: the event streams after the response).
    async fn wait_load(&mut self, sid: &str, timeout: Duration) -> bool {
        let matches = |e: &Value| {
            e["method"] == "Page.loadEventFired"
                && e.get("sessionId").and_then(Value::as_str) == Some(sid)
        };
        if let Some(pos) = self.events.iter().position(matches) {
            self.events.remove(pos);
            return true;
        }
        let deadline = Instant::now() + timeout;
        loop {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return false;
            }
            let Some(v) = self.read_one(rem).await else { continue };
            if matches(&v) {
                return true;
            }
            if v.get("method").is_some() {
                self.events.push(v);
            }
        }
    }

    async fn open_tab(&mut self, url: &str) -> (String, String) {
        let v = self
            .call("Target.createTarget", json!({ "url": url }), None)
            .await;
        let tid = v["result"]["targetId"].as_str().expect("targetId").to_string();
        let v = self
            .call(
                "Target.attachToTarget",
                json!({ "targetId": tid, "flatten": true }),
                None,
            )
            .await;
        let sid = v["result"]["sessionId"].as_str().expect("sessionId").to_string();
        let _ = self.call("Runtime.enable", json!({}), Some(&sid)).await;
        let _ = self.call("Page.enable", json!({}), Some(&sid)).await;
        (tid, sid)
    }

    async fn eval(&mut self, sid: &str, expr: &str) -> Value {
        let v = self
            .call(
                "Runtime.evaluate",
                json!({ "expression": expr, "returnByValue": true, "awaitPromise": false }),
                Some(sid),
            )
            .await;
        v["result"]["result"]["value"].clone()
    }

    async fn extract(&mut self, sid: &str) -> Value {
        let v = self.call("Kyvelix.extract", json!({}), Some(sid)).await;
        v["result"].clone()
    }

    async fn wait_ready(&mut self, sid: &str, marker: &str, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            let ex = self.extract(sid).await;
            if ex.get("ok").and_then(Value::as_bool) == Some(true)
                && ex.get("has_scripts").and_then(Value::as_bool) == Some(false)
            {
                let title = ex.get("title").and_then(Value::as_str).unwrap_or("");
                let text = ex.get("text").and_then(Value::as_str).unwrap_or("");
                if title.contains(marker) || text.contains(marker) {
                    return true;
                }
            } else {
                let expr = format!(
                    "(function(){{try{{var e=document.getElementById('out');var t=(e?e.textContent:((document.body&&document.body.innerText)||''))||'';var ti=document.title||'';return (t.indexOf({m})>=0||ti.indexOf({m})>=0)&&document.readyState==='complete';}}catch(e){{return false;}}}})()",
                    m = serde_json::to_string(marker).unwrap()
                );
                if self.eval(sid, &expr).await.as_bool() == Some(true) {
                    return true;
                }
            }
            if Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
}

fn median(v: &mut Vec<f64>) -> f64 {
    if v.is_empty() {
        return 0.0;
    }
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    v[v.len() / 2]
}

// ---------------------------------------------------------------------------
// Modes
// ---------------------------------------------------------------------------

async fn mode_boot(binary: &str, port: u16, envs: &[(String, String)], live: bool, stderr: &str) {
    let mut eng = spawn_engine(binary, port, envs, stderr);
    println!("[boot] boot_to_cdp_ready_ms={:.2} rss_mb={:.1}", eng.boot_ms, eng.rss_mb());
    let mut cdp = Cdp::connect(port).await;
    let t0 = Instant::now();
    let (tid, sid) = cdp
        .open_tab("data:text/html,<html><head><title>first</title></head><body>hi</body></html>")
        .await;
    let mut rs = cdp.eval(&sid, "document.readyState").await;
    let deadline = Instant::now() + Duration::from_secs(5);
    while rs.as_str() != Some("complete") && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(2)).await;
        rs = cdp.eval(&sid, "document.readyState").await;
    }
    println!(
        "[boot] first_tab createTarget_to_readyState_ms={:.2} readyState={} rss_mb={:.1}",
        t0.elapsed().as_secs_f64() * 1000.0,
        rs,
        eng.rss_mb()
    );
    let _ = tid;
    if live {
        for url in ["https://example.com/", "https://news.ycombinator.com/"] {
            let t0 = Instant::now();
            let nav = cdp.call("Page.navigate", json!({ "url": url }), Some(&sid)).await;
            let nav_ms = t0.elapsed().as_secs_f64() * 1000.0;
            let _ = cdp.wait_event("Page.loadEventFired", Duration::from_secs(20)).await;
            let tte = t0.elapsed().as_secs_f64() * 1000.0;
            let title = cdp.eval(&sid, "document.title").await;
            println!(
                "[boot] live url={} nav_resp_ms={:.1} tte_ms={:.1} title={:?} err={}",
                url,
                nav_ms,
                tte,
                title.as_str().unwrap_or(""),
                nav.get("error").is_some()
            );
        }
        // createTarget{url}: prewarm starts before the world build, so the
        // handshake overlaps target setup.
        for url in ["https://example.com/", "https://news.ycombinator.com/"] {
            let t0 = Instant::now();
            let v = cdp.call("Target.createTarget", json!({ "url": url }), None).await;
            let ms = t0.elapsed().as_secs_f64() * 1000.0;
            let tid = v["result"]["targetId"].as_str().unwrap_or("").to_string();
            let v = cdp
                .call(
                    "Target.attachToTarget",
                    json!({ "targetId": tid, "flatten": true }),
                    None,
                )
                .await;
            let sid2 = v["result"]["sessionId"].as_str().unwrap_or("").to_string();
            let _ = cdp.call("Runtime.enable", json!({}), Some(&sid2)).await;
            let title = cdp.eval(&sid2, "document.title").await;
            println!(
                "[boot] createTarget_url url={} ms={:.1} title={:?}",
                url,
                ms,
                title.as_str().unwrap_or("")
            );
        }
    }
    println!("[boot] rss_end_mb={:.1}", eng.rss_mb());
    eng.kill();
}

async fn mode_single(binary: &str, port: u16, envs: &[(String, String)], jobs: usize, stderr: &str) {
    let mut eng = spawn_engine(binary, port, envs, stderr);
    let mut cdp = Cdp::connect(port).await;
    let (tid, sid) = cdp.open_tab("about:blank").await;
    let _ = tid;
    let base = format!("http://127.0.0.1:{}", fixture_port());
    let fixtures = ["/static", "/scripted"];
    let mut nav_ms = Vec::new();
    let mut load_ms = Vec::new();
    let mut rdy_ms = Vec::new();
    let mut ext_ms = Vec::new();
    let mut ok = 0usize;
    let t_all = Instant::now();
    for i in 0..jobs {
        let path = fixtures[i % fixtures.len()];
        let url = format!("{base}{path}");
        let t0 = Instant::now();
        let _ = cdp.call("Page.navigate", json!({ "url": url }), Some(&sid)).await;
        let t_nav = Instant::now();
        let _ = cdp.wait_load(&sid, Duration::from_secs(20)).await;
        let t1 = Instant::now();
        let ready = cdp.wait_ready(&sid, marker(), Duration::from_secs(20)).await;
        let t2 = Instant::now();
        let ex = cdp.extract(&sid).await;
        let t3 = Instant::now();
        if ready && ex.get("ok").and_then(Value::as_bool) == Some(true) {
            ok += 1;
        }
        nav_ms.push((t_nav - t0).as_secs_f64() * 1000.0);
        load_ms.push((t1 - t_nav).as_secs_f64() * 1000.0);
        rdy_ms.push((t2 - t1).as_secs_f64() * 1000.0);
        ext_ms.push((t3 - t2).as_secs_f64() * 1000.0);
    }
    let wall = t_all.elapsed().as_secs_f64();
    let stderr_bytes = eng
        .stderr_path
        .as_ref()
        .and_then(|p| std::fs::metadata(p).ok())
        .map(|m| m.len())
        .unwrap_or(0);
    println!(
        "[single] stderr={} jobs={} ok={} wall_ms={:.1} jobs_s={:.2} nav_resp_med={:.1} load_med={:.1} ready_med={:.1} ext_med={:.1} rss_mb={:.1} stderr_bytes={}",
        stderr,
        jobs,
        ok,
        wall * 1000.0,
        jobs as f64 / wall,
        median(&mut nav_ms),
        median(&mut load_ms),
        median(&mut rdy_ms),
        median(&mut ext_ms),
        eng.rss_mb(),
        stderr_bytes
    );
    eng.kill();
}

async fn mode_pipeline(binary: &str, port: u16, envs: &[(String, String)], tabs: usize, rounds: usize) {
    let mut eng = spawn_engine(binary, port, envs, "null");
    let mut cdp = Cdp::connect(port).await;
    let base = format!("http://127.0.0.1:{}", fixture_port());
    let mut sessions = Vec::new();
    for _ in 0..tabs {
        let (_tid, sid) = cdp.open_tab("about:blank").await;
        sessions.push(sid);
    }
    let fixtures = ["/static", "/scripted"];
    let total = tabs * rounds;
    let t_all = Instant::now();
    let mut ok = 0usize;
    for r in 0..rounds {
        // Pipeline: send all navigations on the one connection without waiting.
        let mut ids = Vec::new();
        for (t, sid) in sessions.iter().enumerate() {
            let path = fixtures[(t + r) % fixtures.len()];
            let url = format!("{base}{path}");
            let id = cdp.send("Page.navigate", json!({ "url": url }), Some(sid)).await;
            ids.push((id, sid.clone()));
        }
        for (id, _sid) in &ids {
            let _ = cdp.wait_resp(*id, Duration::from_secs(30)).await;
        }
        for (_id, sid) in &ids {
            let _ = cdp.wait_load(sid, Duration::from_secs(30)).await;
            if cdp.wait_ready(sid, marker(), Duration::from_secs(30)).await {
                let ex = cdp.extract(sid).await;
                if ex.get("ok").and_then(Value::as_bool) == Some(true) {
                    ok += 1;
                }
            }
        }
    }
    let wall = t_all.elapsed().as_secs_f64();
    println!(
        "[pipeline] tabs={} rounds={} jobs={} ok={} wall_ms={:.1} jobs_s={:.2} rss_mb={:.1}",
        tabs,
        rounds,
        total,
        ok,
        wall * 1000.0,
        total as f64 / wall,
        eng.rss_mb()
    );
    eng.kill();
}

async fn mode_native(binary: &str, port: u16, envs: &[(String, String)], jobs: usize) {
    let mut eng = spawn_engine(binary, port, envs, "null");
    let mut cdp = Cdp::connect(port).await;
    let (tid, sid) = cdp.open_tab("about:blank").await;
    let _ = tid;
    let url = format!("http://127.0.0.1:{}/static20", fixture_port());
    let mut job_ms = Vec::new();
    let mut deferred_before = 0usize;
    let mut deferred_after = 0usize;
    let mut ok = 0usize;
    let t_all = Instant::now();
    for _ in 0..jobs {
        let t0 = Instant::now();
        let _ = cdp.call("Page.navigate", json!({ "url": url }), Some(&sid)).await;
        let _ = cdp.wait_load(&sid, Duration::from_secs(20)).await;
        let ex0 = cdp.extract(&sid).await;
        if ex0.get("deferred_js_dom").and_then(Value::as_bool) == Some(true) {
            deferred_before += 1;
        }
        let ready = cdp.wait_ready(&sid, marker(), Duration::from_secs(20)).await;
        let ex = cdp.extract(&sid).await;
        if ex.get("deferred_js_dom").and_then(Value::as_bool) == Some(true) {
            deferred_after += 1;
        }
        if ready && ex.get("ok").and_then(Value::as_bool) == Some(true) {
            ok += 1;
        }
        job_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
    }
    let wall = t_all.elapsed().as_secs_f64();
    println!(
        "[native] jobs={} ok={} deferred_before={} deferred_after={} wall_ms={:.1} jobs_s={:.2} job_med={:.1} rss_mb={:.1}",
        jobs,
        ok,
        deferred_before,
        deferred_after,
        wall * 1000.0,
        jobs as f64 / wall,
        median(&mut job_ms),
        eng.rss_mb()
    );
    eng.kill();
}

async fn mode_vis(binary: &str, port: u16, envs: &[(String, String)]) {
    let mut eng = spawn_engine(binary, port, envs, "null");
    let mut cdp = Cdp::connect(port).await;
    let (tid, sid) = cdp.open_tab("about:blank").await;
    let _ = tid;
    for (path, hidden) in [
        ("/vis-media", "HIDDEN_MEDIA_TOKEN"),
        ("/vis-import", "HIDDEN_IMPORT_TOKEN"),
    ] {
        let url = format!("http://127.0.0.1:{}{}", fixture_port(), path);
        let _ = cdp.call("Page.navigate", json!({ "url": url }), Some(&sid)).await;
        let _ = cdp.wait_event("Page.loadEventFired", Duration::from_secs(10)).await;
        let it = cdp
            .eval(
                &sid,
                "(function(){try{return document.body.innerText||'';}catch(e){return '';}})()",
            )
            .await;
        let s = it.as_str().unwrap_or("");
        println!(
            "[vis] path={} visible={} hidden_leaked={} text_len={}",
            path,
            s.contains("VISIBLE_TOKEN"),
            s.contains(hidden),
            s.len()
        );
    }
    eng.kill();
}

static FIXTURE_PORT: std::sync::OnceLock<u16> = std::sync::OnceLock::new();
fn fixture_port() -> u16 {
    *FIXTURE_PORT.get_or_init(|| {
        let (p, stop) = start_fixture();
        // Leak the stop flag: fixture lives for the process.
        std::mem::forget(stop);
        p
    })
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mut binary =
        "/mnt/sharedata/tmp/opencode/target-w468a/x86_64-unknown-linux-gnu/release/kyvelix"
            .to_string();
    let mut port: u16 = 19222;
    let mut mode = "all".to_string();
    let mut jobs: usize = 20;
    let mut tabs: usize = 8;
    let mut rounds: usize = 2;
    let mut stderr = "null".to_string();
    let mut live = false;
    let mut envs: Vec<(String, String)> = vec![("KYVELIX_EXTRACTION_MODE".into(), "1".into())];
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--binary" => {
                i += 1;
                binary = args[i].clone();
            }
            "--port" => {
                i += 1;
                port = args[i].parse().unwrap();
            }
            "--mode" => {
                i += 1;
                mode = args[i].clone();
            }
            "--jobs" => {
                i += 1;
                jobs = args[i].parse().unwrap();
            }
            "--tabs" => {
                i += 1;
                tabs = args[i].parse().unwrap();
            }
            "--rounds" => {
                i += 1;
                rounds = args[i].parse().unwrap();
            }
            "--stderr" => {
                i += 1;
                stderr = args[i].clone();
            }
            "--live" => live = true,
            "--env" => {
                i += 1;
                if let Some((k, v)) = args[i].split_once('=') {
                    envs.push((k.to_string(), v.to_string()));
                }
            }
            _ => {}
        }
        i += 1;
    }
    let _ = fixture_port();
    match mode.as_str() {
        "boot" => mode_boot(&binary, port, &envs, live, &stderr).await,
        "single" => mode_single(&binary, port, &envs, jobs, &stderr).await,
        "pipeline" => mode_pipeline(&binary, port, &envs, tabs, rounds).await,
        "native" => mode_native(&binary, port, &envs, jobs).await,
        "vis" => mode_vis(&binary, port, &envs).await,
        _ => {
            mode_boot(&binary, port, &envs, live, &stderr).await;
            mode_single(&binary, port + 1, &envs, jobs, "null").await;
            mode_single(&binary, port + 2, &envs, jobs, "file").await;
            mode_pipeline(&binary, port + 3, &envs, tabs, rounds).await;
            mode_native(&binary, port + 4, &envs, jobs).await;
            mode_vis(&binary, port + 5, &envs).await;
        }
    }
}
