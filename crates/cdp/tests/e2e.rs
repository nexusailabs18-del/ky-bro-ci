//! M1 hard-gate test: `/json/version` serves Chrome-identical JSON and a
//! stock CDP client can connect over WebSocket and run `Target.createTarget`.

use std::sync::Arc;

use cdp::server::CdpServer;
use jsrt::backends::quickjs::QuickJsEngine;
use jsrt::engine::JsEngine;
use kyvelix_core::browser::BrowserImpl;
use kyvelix_core::event_bus::EventBus;
use kyvelix_core::scheduler::Scheduler;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

fn pick_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

async fn http_get(port: u16, path: &str) -> (u16, String) {
    let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    s.write_all(format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n").as_bytes())
        .await
        .unwrap();
    let mut buf = String::new();
    s.read_to_string(&mut buf).await.unwrap();
    let status: u16 = buf
        .split_whitespace()
        .nth(1)
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let body = buf.split("\r\n\r\n").nth(1).unwrap_or("").to_string();
    (status, body)
}

async fn start_server() -> (u16, String) {
    let port = pick_port();
    let scheduler = Arc::new(Scheduler::new().unwrap());
    let event_bus = Arc::new(EventBus::new());
    let browser = Arc::new(BrowserImpl::new(scheduler, event_bus, 0).unwrap());
    let js_engine: Arc<dyn JsEngine> = Arc::new(QuickJsEngine);
    let server = Arc::new(CdpServer::new(
        browser,
        port,
        js_engine,
        kyvelix_fp::persona::PersonaProfile::Chrome131Win11,
    ));
    let ws_url = server.browser_ws_url();
    let _task = server.start();
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    (port, ws_url)
}

/// Read WebSocket messages until we get a response with the expected id.
async fn read_response<S>(ws: &mut tokio_tungstenite::WebSocketStream<S>, expected_id: i64) -> serde_json::Value
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    use futures::StreamExt;
    while let Some(msg) = ws.next().await {
        let msg = msg.unwrap();
        if let tungstenite::Message::Text(t) = msg {
            let v: serde_json::Value = serde_json::from_str(&t).unwrap();
            if v.get("id") == Some(&serde_json::Value::Number(expected_id.into())) {
                return v;
            }
            // Ignore events/notifications (no id or different id)
        }
    }
    panic!("WebSocket closed before receiving response for id {}", expected_id);
}

#[tokio::test]
async fn json_version_is_chrome_identical() {
    let (port, _) = start_server().await;
    let (status, body) = http_get(port, "/json/version").await;
    assert_eq!(status, 200, "body: {body}");
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert!(v["Browser"].as_str().unwrap().starts_with("Chrome/131."));
    assert_eq!(v["Protocol-Version"], "1.3");
    assert!(v["webSocketDebuggerUrl"]
        .as_str()
        .unwrap()
        .starts_with(&format!("ws://127.0.0.1:{port}/devtools/browser/")));
    assert!(v["User-Agent"].as_str().unwrap().contains("Chrome/131."));
    assert_eq!(v["WebKit-Version"], "537.36");
}

#[tokio::test]
async fn websocket_get_version_and_create_target() {
    use futures::SinkExt;
    let (_port, ws_url) = start_server().await;

    let (mut ws, _resp) = tokio_tungstenite::connect_async(&ws_url).await.unwrap();

    // Browser.getVersion
    ws.send(tungstenite::Message::Text(
        r#"{"id":1,"method":"Browser.getVersion"}"#.to_string(),
    ))
    .await
    .unwrap();
    let v = read_response(&mut ws, 1).await;
    println!("Browser.getVersion response: {}", v);
    assert_eq!(v["id"], 1);
    assert!(v["result"]["product"].as_str().unwrap().starts_with("Chrome/131."));
    assert_eq!(v["result"]["protocolVersion"], "1.3");

    // Target.createTarget — the Playwright-connect gate
    ws.send(tungstenite::Message::Text(
        r#"{"id":2,"method":"Target.createTarget","params":{"url":"about:blank"}}"#.to_string(),
    ))
    .await
    .unwrap();
    let v = read_response(&mut ws, 2).await;
    println!("Target.createTarget response: {}", v);
    assert_eq!(v["id"], 2);
    let target_id = v["result"]["targetId"].as_str().expect("targetId in response");
    assert!(!target_id.is_empty());

    // Target.attachToTarget (flattened sessions)
    ws.send(tungstenite::Message::Text(format!(
        r#"{{"id":3,"method":"Target.attachToTarget","params":{{"targetId":"{target_id}","flatten":true}}}}"#
    )))
    .await
    .unwrap();
    let v = read_response(&mut ws, 3).await;
    println!("Target.attachToTarget response: {}", v);
    assert!(!v["result"]["sessionId"].as_str().unwrap().is_empty());

    // Stub-OK domain must NOT return MethodNotFound (readme.md §9).
    ws.send(tungstenite::Message::Text(
        r#"{"id":4,"method":"Cast.enable"}"#.to_string(),
    ))
    .await
    .unwrap();
    let v = read_response(&mut ws, 4).await;
    println!("Cast.enable response: {}", v);
    assert!(v["error"].is_null(), "Cast.enable must be stub-OK: {v}");
}