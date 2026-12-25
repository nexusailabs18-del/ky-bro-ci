//! CDP server (M1): HTTP endpoints (`/json/version`, `/json/list`, …) and the
//! primary WebSocket transport on the same socket, exactly like Chrome's
//! remote-debugging listener. FD 3/4 pipe lives in `pipe.rs`.

use std::collections::VecDeque;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use anyhow::Result;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};

use kyvelix_core::browser::BrowserImpl;
use jsrt::engine::JsEngine;

use crate::dispatch::Dispatcher;
use crate::protocol::{CdpEvent, CdpRequest};

pub struct CdpServer {
    dispatcher: Arc<Dispatcher>,
    /// KYVELIX-WEBDRIVER (M9): W3C WebDriver endpoint on the same port.
    webdriver: Arc<crate::webdriver::WebDriverHub>,
    port: u16,
    /// KYVELIX-W62: per-WS-connection id source (sessions track their owner).
    next_conn: std::sync::atomic::AtomicU64,
}

/// KYVELIX-W69-MEM-V3: one-time glibc allocator tuning (Linux only).
/// glibc's default arena count is 8×ncores (96 on this box), so the engine's
/// ~39 threads each get their own arena; freed pages then stay trapped in
/// fragmented per-thread arenas and `malloc_trim(0)` cannot return them —
/// measured: RSS climbed ~5 MB per navigation on same-site github navs
/// (103 MB after 8 navs) while the JS heap stayed flat at 19 MB. Capping
/// the arena count and pinning the trim threshold (disabling glibc's
/// dynamic threshold growth) makes free() hand memory back promptly —
/// measured with the env equivalents: the same probe ends at 63 MB,
/// oscillating ≤ 80 MB. Env-overridable: KYVELIX_MALLOC_ARENA_MAX (0 =
/// leave glibc defaults), KYVELIX_MALLOC_TRIM_KB.
#[cfg(target_os = "linux")]
pub(crate) fn tune_glibc_allocator() {
    use std::sync::Once;
    static TUNE: Once = Once::new();
    TUNE.call_once(|| unsafe {
        let arena_max: i32 = std::env::var("KYVELIX_MALLOC_ARENA_MAX")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(4);
        if arena_max > 0 {
            libc::mallopt(libc::M_ARENA_MAX, arena_max);
        }
        let trim_kb: i32 = std::env::var("KYVELIX_MALLOC_TRIM_KB")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(128);
        if trim_kb > 0 {
            libc::mallopt(libc::M_TRIM_THRESHOLD, trim_kb * 1024);
            libc::mallopt(libc::M_TOP_PAD, trim_kb * 2048);
        }
    });
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn tune_glibc_allocator() {}

impl CdpServer {
    pub fn new(
        browser: Arc<BrowserImpl>,
        port: u16,
        js_engine: Arc<dyn JsEngine>,
        persona_profile: kyvelix_fp::persona::PersonaProfile,
    ) -> Self {
        // KYVELIX-W69-MEM-V3: tune before the listener/worker threads spawn
        // so their arenas are created under the capped count.
        tune_glibc_allocator();
        // KYVELIX-WKA41: resolve the process's outbound proxy once, from its
        // own `--proxy` / `--proxy-server` flag or `KYVELIX_PROXY`, so the
        // scrape CLI's per-child rotation reaches the net clients. Inert
        // (direct) when no flag/env is present — the no-proxy path is
        // byte-identical.
        let _ = crate::proxy_wire::init_from_process();
        let dispatcher = Arc::new(Dispatcher::new(browser, js_engine, persona_profile));
        // KYVELIX-W468A: weak self handle for background navigation tasks.
        dispatcher.set_self_weak();
        let webdriver = Arc::new(crate::webdriver::WebDriverHub::new(dispatcher.clone(), port));
        Self {
            dispatcher,
            webdriver,
            port,
            next_conn: std::sync::atomic::AtomicU64::new(1),
        }
    }

    /// `ws://127.0.0.1:{port}/devtools/browser/{id}` — matches Chrome's format.
    pub fn browser_ws_url(&self) -> String {
        format!(
            "ws://127.0.0.1:{}/devtools/browser/{}",
            self.port,
            self.dispatcher.browser_target_id()
        )
    }

    /// KYVELIX-W697A: the dispatcher behind this server (in-process tests
    /// assert per-target map plateau on it without going through CDP).
    #[doc(hidden)]
    pub fn dispatcher(&self) -> Arc<Dispatcher> {
        Arc::clone(&self.dispatcher)
    }

    /// Spawn the listener; returns a handle kept alive by the caller.
    pub fn start(self: Arc<Self>) -> JoinHandle<()> {
        tokio::spawn(async move {
            if let Err(e) = self.run().await {
                warn!("CDP server exited with error: {e:#}");
            }
        })
    }

    async fn run(self: Arc<Self>) -> Result<()> {
        let listener = TcpListener::bind(("127.0.0.1", self.port)).await?;
        info!("CDP listening on 127.0.0.1:{}", self.port);
        // Chrome prints this line; Playwright/Puppeteer launchers scan for it.
        println!("DevTools listening on {}", self.browser_ws_url());
        loop {
            let (stream, _peer) = listener.accept().await?;
            // KYVELIX-W60: CDP is a request/response protocol over looping
            // small frames; Nagle + delayed ACK adds up to 40 ms stalls on
            // localhost. Chrome sets TCP_NODELAY on its DevTools socket too.
            let _ = stream.set_nodelay(true);
            let server = self.clone();
            tokio::spawn(async move {
                if let Err(e) = server.serve_conn(stream).await {
                    debug!("CDP connection closed: {e:#}");
                }
            });
        }
    }

    async fn serve_conn(self: Arc<Self>, mut stream: TcpStream) -> Result<()> {
        // Read the HTTP request head (bounded; Chrome's requests are tiny).
        let mut buf = vec![0u8; 8192];
        let mut filled = 0;
        let head_len;
        loop {
            let n = stream.read(&mut buf[filled..]).await?;
            if n == 0 {
                return Ok(());
            }
            filled += n;
            if let Some(pos) = find_subslice(&buf[..filled], b"\r\n\r\n") {
                head_len = pos + 4;
                break;
            }
            if filled >= buf.len() {
                anyhow::bail!("request head too large");
            }
        }
        let head = std::str::from_utf8(&buf[..head_len])?.to_string();
        let mut lines = head.split("\r\n");
        let request_line = lines.next().unwrap_or_default();
        let mut parts = request_line.split_whitespace();
        let (method, path) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));

        let is_ws_upgrade = head.to_ascii_lowercase().contains("upgrade: websocket");
        if is_ws_upgrade {
            // tungstenite reads the handshake itself; replay everything we
            // already consumed in front of the live socket.
            let replay: VecDeque<u8> = buf[..filled].to_vec().into();
            self.serve_websocket(BufferedStream { inner: stream, prebuffer: replay }).await
        } else {
            // KYVELIX-WEBDRIVER (M9): read the request body (WebDriver POSTs
            // carry JSON command payloads) before dispatching.
            let mut content_length = 0usize;
            for line in head.split("\r\n").skip(1) {
                let lower = line.to_ascii_lowercase();
                if let Some(v) = lower.strip_prefix("content-length:") {
                    content_length = v.trim().parse().unwrap_or(0);
                }
            }
            if content_length > 16 * 1024 * 1024 {
                anyhow::bail!("request body too large");
            }
            let mut body = buf[head_len..filled].to_vec();
            while body.len() < content_length {
                let mut chunk = [0u8; 65536];
                let n = stream.read(&mut chunk).await?;
                if n == 0 {
                    break;
                }
                body.extend_from_slice(&chunk[..n]);
            }
            body.truncate(content_length);
            self.serve_http(stream, method, path, &body).await
        }
    }

    /// Chrome-identical JSON discovery endpoints + KYVELIX-WEBDRIVER (M9)
    /// W3C WebDriver routes on the same port.
    async fn serve_http(self: Arc<Self>, mut stream: TcpStream, method: &str, path: &str, body: &[u8]) -> Result<()> {
        // KYVELIX-WEBDRIVER: /status, /session/..., /wd/hub/session/... are
        // WebDriver, not CDP — route them to the WebDriver hub. /json/* below
        // is untouched.
        let path_only = path.split('?').next().unwrap_or("");
        if path_only == "/status"
            || path_only == "/session"
            || path_only.starts_with("/session/")
            || path_only.starts_with("/wd/hub")
        {
            let (status, val) = self.webdriver.handle(method, path, body).await;
            return write_http_json(&mut stream, status, &val).await;
        }
        let body: Option<serde_json::Value> = match (method, path) {
            ("GET", "/json/version") | ("GET", "/json/version/") => {
                Some(self.dispatcher.version_json(self.port))
            }
            ("GET", "/json") | ("GET", "/json/list") | ("GET", "/json/list/") => {
                let mut out: Vec<serde_json::Value> = Vec::new();
                // Add browser target first (Chrome includes it)
                let browser_tid = self.dispatcher.browser_target_id();
                out.push(serde_json::json!({
                    "targetId": browser_tid,
                    "type": "browser",
                    "title": "",
                    "url": "",
                    "attached": true,
                    "canAccessOpener": false,
                    "browserContextId": "",
                    "devtoolsFrontendUrl": format!(
                        "/devtools/inspector.html?ws=127.0.0.1:{}/devtools/browser/{}",
                        self.port, browser_tid
                    ),
                    "webSocketDebuggerUrl": format!(
                        "ws://127.0.0.1:{}/devtools/browser/{}",
                        self.port, browser_tid
                    ),
                }));
                // Add page targets
                for mut t in self.dispatcher.list_targets().await {
                    let tid = t.get("targetId").and_then(|v| v.as_str()).map(str::to_string);
                    if let (Some(obj), Some(tid)) = (t.as_object_mut(), tid) {
                        obj.insert(
                            "devtoolsFrontendUrl".to_string(),
                            serde_json::Value::String(format!(
                                "/devtools/inspector.html?ws=127.0.0.1:{}/devtools/page/{}",
                                self.port, tid
                            )),
                        );
                        obj.insert(
                            "webSocketDebuggerUrl".to_string(),
                            serde_json::Value::String(format!(
                                "ws://127.0.0.1:{}/devtools/page/{}",
                                self.port, tid
                            )),
                        );
                    }
                    out.push(t);
                }
                Some(serde_json::Value::Array(out))
            }
            ("PUT", p) | ("GET", p) if p.starts_with("/json/new") => {
                // Create a real page target (Chrome semantics: PUT since M111).
                let url = p
                    .split('?')
                    .nth(1)
                    .map(|q| urlencoding_decode(q))
                    .filter(|u| !u.is_empty())
                    .unwrap_or_else(|| "about:blank".to_string());
                match self.dispatcher.create_target_for_http(url).await {
                    Ok(v) => Some(v),
                    Err(e) => {
                        return write_http_json(&mut stream, 500, &serde_json::json!({ "error": e })).await;
                    }
                }
            }
            ("GET", "/favicon.ico") => {
                let body = b"";
                return write_raw(&mut stream, 204, "image/x-icon", body).await;
            }
            _ => None,
        };

        match body {
            Some(v) => write_http_json(&mut stream, 200, &v).await,
            None => write_http_json(&mut stream, 404, &serde_json::json!({ "error": "not found" })).await,
        }
    }

    async fn serve_websocket(self: Arc<Self>, stream: BufferedStream) -> Result<()> {
        use futures::{SinkExt, StreamExt};
        let ws = tokio_tungstenite::accept_async(stream).await?;
        let (mut sink, mut rx) = ws.split();
        let dispatcher = self.dispatcher.clone();
        // KYVELIX-W62: per-connection id; sessions created on this connection
        // are dropped when it closes so a NEW connection's setAutoAttach
        // re-attaches existing targets (Chrome semantics).
        let conn = self.next_conn.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        // KYVELIX-W468A: single writer task + async event sink so background
        // navigation events stream to this connection while the read loop
        // keeps dispatching commands (non-blocking Page.navigate).
        let (out_tx, mut out_rx) = tokio::sync::mpsc::unbounded_channel::<tungstenite::Message>();
        let (ev_tx, mut ev_rx) = tokio::sync::mpsc::unbounded_channel::<CdpEvent>();
        dispatcher.register_conn_sink(conn, ev_tx);
        // Forward async events into the SAME FIFO channel as responses so a
        // response queued before a trigger is always written before the
        // background navigation's events.
        let out_tx_fwd = out_tx.clone();
        let fwd = tokio::spawn(async move {
            while let Some(ev) = ev_rx.recv().await {
                if let Ok(out) = serde_json::to_string(&ev) {
                    if out_tx_fwd.send(tungstenite::Message::Text(out)).is_err() {
                        break;
                    }
                }
            }
        });
        let writer = tokio::spawn(async move {
            while let Some(msg) = out_rx.recv().await {
                if sink.send(msg).await.is_err() {
                    break;
                }
            }
        });
        let mut req_conn = conn;
        let result = loop {
            let msg = match rx.next().await {
                Some(Ok(m)) => m,
                Some(Err(e)) => break Err(e.into()),
                None => break Ok(()),
            };
            match msg {
                tungstenite::Message::Text(text) => {
                    match serde_json::from_str::<CdpRequest>(&text) {
                        Ok(mut req) => {
                            req.conn = req_conn; // KYVELIX-W62
                            let (pre, resp, events, triggers) = dispatcher.handle_with_events(&req).await;
                            for ev in pre {
                                let out = serde_json::to_string(&ev)?;
                                let _ = out_tx.send(tungstenite::Message::Text(out));
                            }
                            let out = serde_json::to_string(&resp)?;
                            let _ = out_tx.send(tungstenite::Message::Text(out));
                            for ev in events {
                                let out = serde_json::to_string(&ev)?;
                                let _ = out_tx.send(tungstenite::Message::Text(out));
                            }
                            // KYVELIX-W468A: release background navigations
                            // only AFTER the response is queued.
                            for t in triggers {
                                let _ = t.send(());
                            }
                        }
                        Err(e) => {
                            debug!("invalid CDP message: {e}");
                            let _ = out_tx.send(tungstenite::Message::Text(format!(
                                "{{\"id\":0,\"error\":{{\"code\":-32700,\"message\":\"Parse error: {e}\"}}}}"
                            )));
                        }
                    }
                }
                tungstenite::Message::Ping(p) => {
                    let _ = out_tx.send(tungstenite::Message::Pong(p));
                }
                tungstenite::Message::Close(_) => break Ok(()),
                _ => {}
            }
        };
        dispatcher.unregister_conn_sink(conn);
        drop(out_tx);
        let _ = tokio::time::timeout(std::time::Duration::from_millis(500), writer).await;
        fwd.abort();
        dispatcher.drop_sessions_of_conn(conn).await;
        result
    }
}

/// TCP stream that replays already-consumed bytes before socket reads, so a
/// pre-read WebSocket handshake can be handed to `tokio_tungstenite`.
struct BufferedStream {
    inner: TcpStream,
    prebuffer: VecDeque<u8>,
}

impl AsyncRead for BufferedStream {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<std::io::Result<()>> {
        if !self.prebuffer.is_empty() {
            let n = self.prebuffer.len().min(buf.remaining());
            for _ in 0..n {
                if let Some(b) = self.prebuffer.pop_front() {
                    buf.put_slice(&[b]);
                }
            }
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for BufferedStream {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, data: &[u8]) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, data)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// Minimal URL decoding for `/json/new?about%3Ablank`.
fn urlencoding_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = hex_val(bytes[i + 1]);
            let lo = hex_val(bytes[i + 2]);
            if let (Some(h), Some(l)) = (hi, lo) {
                out.push(h << 4 | l);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

async fn write_http_json(stream: &mut TcpStream, status: u16, v: &serde_json::Value) -> Result<()> {
    let body = serde_json::to_string(v)?;
    write_raw(stream, status, "application/json; charset=utf-8", body.as_bytes()).await
}

async fn write_raw(stream: &mut TcpStream, status: u16, content_type: &str, body: &[u8]) -> Result<()> {
    let reason = match status {
        200 => "OK",
        204 => "No Content",
        404 => "Not Found",
        _ => "Internal Server Error",
    };
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(body).await?;
    stream.flush().await?;
    Ok(())
}
