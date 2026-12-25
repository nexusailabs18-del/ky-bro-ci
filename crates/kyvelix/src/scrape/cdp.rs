//! Minimal id-matched CDP client for `kyvelix scrape`.
//!
//! One WebSocket carries the browser-level session plus every flattened
//! per-target session (commands carry a `sessionId` field). Responses are
//! matched by `id`; interleaved events are skipped. Every read is bounded by
//! the per-command budget, so a wedged engine fails an attempt instead of
//! hanging the scrape loop.
//!
//! Deliberately a small copy of the testkit runner client (same engine
//! semantics) rather than a dependency: the shipped `kyvelix` binary must not
//! link the test harness (criterion, the JSC-forcing `jsrt` feature set) and
//! the static QuickJS-only build must stay buildable.

use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use futures::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::protocol::Message;

/// Plain `ws://127.0.0.1` stream type (the engine's CDP endpoint is always
/// loopback, so the TLS variant is never constructed).
pub type WsStream =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

const SEND_TIMEOUT_MS: u64 = 10_000;

pub struct CdpClient {
    sink: futures::stream::SplitSink<WsStream, Message>,
    stream: futures::stream::SplitStream<WsStream>,
    next_id: u64,
    read_timeout_ms: u64,
    total_timeout_ms: u64,
}

impl CdpClient {
    /// Connect to the engine's browser-level WebSocket URL.
    pub async fn connect(ws_url: &str) -> Result<Self> {
        let request = ws_url.into_client_request()?;
        let (ws, _) = tokio::time::timeout(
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
            read_timeout_ms: 30_000,
            total_timeout_ms: 120_000,
        })
    }

    /// Override the per-read and total command budgets.
    pub fn set_timeouts(&mut self, read: Duration, total: Duration) {
        self.read_timeout_ms = read.as_millis().max(1) as u64;
        self.total_timeout_ms = total.as_millis().max(1) as u64;
    }

    fn alloc_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    async fn send(&mut self, msg: &Value) -> Result<()> {
        let text = msg.to_string();
        tokio::time::timeout(
            Duration::from_millis(SEND_TIMEOUT_MS),
            self.sink.send(Message::Text(text)),
        )
        .await
        .context("timeout sending CDP message (engine wedged?)")?
        .context("error sending CDP message")?;
        Ok(())
    }

    async fn next_text(&mut self) -> Result<Option<Value>> {
        loop {
            match tokio::time::timeout(
                Duration::from_millis(self.read_timeout_ms),
                self.stream.next(),
            )
            .await
            {
                Ok(Some(Ok(Message::Text(text)))) => return Ok(Some(serde_json::from_str(&text)?)),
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

    async fn next_text_within(&mut self, budget: Duration) -> Result<Option<Value>> {
        loop {
            match tokio::time::timeout(budget, self.stream.next()).await {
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

    /// Send a command, keep its trailing event burst, and stop once every
    /// `until` event has arrived (or the post-response quiet window elapses).
    /// The navigation burst carries `Network.responseReceived`, which is how
    /// `kyvelix scrape` reads the HTTP status and `Retry-After` without a JS
    /// probe (a probe would materialize the DOM a tier-0 page avoids).
    pub async fn call_collecting(
        &mut self,
        method: &str,
        params: Value,
        session: Option<&str>,
        response_timeout: Duration,
        quiet: Duration,
        until: &[&str],
    ) -> Result<CallOutcome> {
        let id = self.alloc_id();
        let mut msg = json!({ "id": id, "method": method, "params": params });
        if let Some(s) = session {
            msg["sessionId"] = json!(s);
        }
        self.send(&msg).await?;
        let mut response: Option<Value> = None;
        let mut events: Vec<Value> = Vec::new();
        loop {
            if response.is_some()
                && until
                    .iter()
                    .all(|m| events.iter().any(|e| event_method(e) == Some(*m)))
            {
                break;
            }
            let budget = if response.is_some() {
                quiet
            } else {
                response_timeout
            };
            match self.next_text_within(budget).await? {
                Some(v) => {
                    if v.get("id").and_then(Value::as_u64) == Some(id) {
                        if let Some(err) = v.get("error") {
                            anyhow::bail!("CDP {} returned an error: {}", method, err);
                        }
                        response = Some(v.get("result").cloned().unwrap_or_else(|| json!({})));
                        continue;
                    }
                    events.push(v);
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
        Ok(CallOutcome { response, events })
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
                    if v.get("id").and_then(Value::as_u64) == Some(id) {
                        if let Some(err) = v.get("error") {
                            anyhow::bail!("CDP {} returned an error: {}", method, err);
                        }
                        return Ok(v.get("result").cloned().unwrap_or_else(|| json!({})));
                    }
                    // An event (or another session's traffic) — keep reading.
                }
                None => anyhow::bail!("WebSocket closed waiting for the {} response", method),
            }
        }
    }
}

/// One command's id-matched response plus the trailing event burst.
#[derive(Debug, Clone)]
pub struct CallOutcome {
    pub response: Value,
    pub events: Vec<Value>,
}

/// The `method` of an event message, if any.
pub fn event_method(v: &Value) -> Option<&str> {
    v.get("method").and_then(Value::as_str)
}

/// Final document HTTP status and `Retry-After` (ms) from a navigation burst.
/// Redirect hops are skipped: the last non-3xx `Document` response wins.
pub fn document_status(events: &[Value]) -> (u16, Option<u64>) {
    let mut status = 0u16;
    let mut retry_after = None;
    for event in events {
        if event_method(event) != Some("Network.responseReceived") {
            continue;
        }
        let Some(params) = event.get("params") else {
            continue;
        };
        if params.get("type").and_then(Value::as_str) != Some("Document") {
            continue;
        }
        let Some(response) = params.get("response") else {
            continue;
        };
        let Some(code) = response.get("status").and_then(Value::as_u64) else {
            continue;
        };
        let code = code.min(u16::MAX as u64) as u16;
        if (300..400).contains(&code) && status != 0 {
            continue;
        }
        status = code;
        retry_after = None;
        if let Some(headers) = response.get("headers").and_then(Value::as_object) {
            for (name, value) in headers {
                if !name.eq_ignore_ascii_case("retry-after") {
                    continue;
                }
                let secs = value
                    .as_u64()
                    .or_else(|| value.as_str().and_then(|s| s.trim().parse::<u64>().ok()));
                if let Some(secs) = secs {
                    retry_after = Some(secs.saturating_mul(1000));
                }
            }
        }
    }
    (status, retry_after)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn document_status_reads_the_final_response_and_retry_after() {
        let events = vec![
            json!({"method":"Network.responseReceived","params":{"type":"Document","response":{"status":302,"headers":{}}}}),
            json!({"method":"Network.responseReceived","params":{"type":"Document","response":{"status":429,"headers":{"Retry-After":"7"}}}}),
            json!({"method":"Network.responseReceived","params":{"type":"Image","response":{"status":200,"headers":{}}}}),
        ];
        assert_eq!(document_status(&events), (429, Some(7000)));
        assert_eq!(document_status(&[]), (0, None));
        assert_eq!(event_method(&events[0]), Some("Network.responseReceived"));
        assert_eq!(event_method(&json!({"id": 1})), None);
    }
}
