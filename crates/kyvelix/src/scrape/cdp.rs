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

    /// Send a command, keep its trailing event burst, and stop once the
    /// navigation is **done**, not once a fixed quiet window expires.
    ///
    /// KYVELIX-WKA42: the previous version stopped a fixed `quiet` window
    /// (150 ms) after the *command response*, which silently dropped
    /// `Network.responseReceived` on any document whose headers took longer
    /// than that to arrive (slow https/h2 TTFB). Tier-0 pages then reported
    /// `status: 0` while a directly-driven engine reported `200` (WKA41: HN
    /// needed a 250 ms settle). The loop is now event-driven in three phases:
    ///
    /// 1. wait for the id-matched response (`response_timeout`);
    /// 2. wait for the main document's `Network.responseReceived` — the status
    ///    source — up to `document_wait`, in short slices so a terminal event
    ///    (`Page.loadEventFired`, `Page.domContentEventFired`,
    ///    `Network.loadingFailed`) still ends the wait early;
    /// 3. drain the burst with the `quiet` window (or stop as soon as every
    ///    `until` event has been seen).
    ///
    /// A navigation whose response carries a non-empty `errorText` (or that
    /// fails to load) ends immediately, so a genuine failure still reports
    /// `status: 0` + an error instead of hanging for `document_wait`.
    pub async fn call_collecting(
        &mut self,
        method: &str,
        params: Value,
        session: Option<&str>,
        response_timeout: Duration,
        quiet: Duration,
        document_wait: Duration,
        until: &[&str],
    ) -> Result<CallOutcome> {
        let id = self.alloc_id();
        let mut msg = json!({ "id": id, "method": method, "params": params });
        if let Some(s) = session {
            msg["sessionId"] = json!(s);
        }
        self.send(&msg).await?;
        let mut response: Option<Value> = None;
        let mut response_at: Option<Instant> = None;
        let mut events: Vec<Value> = Vec::new();
        let mut doc_seen = false;
        let mut terminal = false;
        loop {
            let until_ok = until
                .iter()
                .all(|m| events.iter().any(|e| event_method(e) == Some(*m)));
            if response.is_some()
                && should_stop_collecting(
                    doc_seen,
                    terminal,
                    until_ok,
                    response_at.map(|a| a.elapsed()),
                    document_wait,
                )
            {
                break;
            }
            let budget = collect_budget(
                response.is_some(),
                doc_seen,
                response_at,
                response_timeout,
                quiet,
                document_wait,
            );
            match self.next_text_within(budget).await? {
                Some(v) => {
                    if v.get("id").and_then(Value::as_u64) == Some(id) {
                        if let Some(err) = v.get("error") {
                            anyhow::bail!("CDP {} returned an error: {}", method, err);
                        }
                        let result = v.get("result").cloned().unwrap_or_else(|| json!({}));
                        if result
                            .get("errorText")
                            .and_then(Value::as_str)
                            .map(|e| !e.is_empty())
                            .unwrap_or(false)
                        {
                            terminal = true;
                        }
                        response = Some(result);
                        response_at = Some(Instant::now());
                        continue;
                    }
                    if is_document_response(&v) {
                        doc_seen = true;
                    }
                    if is_navigation_terminal(&v) {
                        terminal = true;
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
                    // Phase 2: the document wait is capped by the loop's
                    // `should_stop_collecting` check, so keep going. Phase 3
                    // (or a terminal/failed navigation): the burst is done.
                    if doc_seen || terminal {
                        break;
                    }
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

/// Is this a `Network.responseReceived` for the main document (the event that
/// carries the page's HTTP status)?
pub fn is_document_response(v: &Value) -> bool {
    event_method(v) == Some("Network.responseReceived")
        && v.get("params")
            .and_then(|p| p.get("type"))
            .and_then(Value::as_str)
            == Some("Document")
}

/// Events that mean the navigation burst is over even if no document response
/// ever arrives (a load failure, or a page served from memory).
///
/// `Network.loadingFailed` only counts for the **main document**: a failed
/// subresource (favicon, tracker) must never cut the burst short before the
/// document's own `Network.responseReceived` — that is exactly the class of
/// bug this wave fixes.
pub fn is_navigation_terminal(v: &Value) -> bool {
    match event_method(v) {
        Some("Page.loadEventFired")
        | Some("Page.domContentEventFired")
        | Some("Page.frameStoppedLoading") => true,
        Some("Network.loadingFailed") => {
            v.get("params")
                .and_then(|p| p.get("type"))
                .and_then(Value::as_str)
                == Some("Document")
        }
        _ => false,
    }
}

/// KYVELIX-WKA42: the collection loop's stop decision, isolated so the
/// slow-TTFB regression is unit-testable without a socket. `since_response` is
/// the time elapsed since the command response arrived.
///
/// Stop when the burst cannot tell us anything more:
/// * every `until` event has been seen (`until_ok`) — normal page;
/// * a terminal event was seen (`Page.loadEventFired` / a load failure) — the
///   burst is over whether or not a document response arrived;
/// * the document-response wait (`document_wait`) elapsed without one — the
///   page produced no document response, so `status` stays 0 and the caller
///   classifies it (error, not a silent zero).
pub fn should_stop_collecting(
    doc_seen: bool,
    terminal: bool,
    until_ok: bool,
    since_response: Option<Duration>,
    document_wait: Duration,
) -> bool {
    if terminal {
        return true;
    }
    if doc_seen && until_ok {
        return true;
    }
    if doc_seen {
        // Document response in hand, waiting only for the `until` events: the
        // caller's quiet window decides (return false → phase-3 budget).
        return false;
    }
    match since_response {
        Some(elapsed) => elapsed >= document_wait,
        None => false,
    }
}

/// The next read budget for the collection loop, by phase.
pub fn collect_budget(
    have_response: bool,
    doc_seen: bool,
    response_at: Option<Instant>,
    response_timeout: Duration,
    quiet: Duration,
    document_wait: Duration,
) -> Duration {
    if !have_response {
        // Phase 1: the command's own response (same budget as before WKA42).
        return response_timeout;
    }
    if doc_seen {
        return quiet;
    }
    // Phase 2: slice the document wait so a terminal event can still cut it
    // short; never slice below a few ms (a 0-length read would spin).
    let elapsed = response_at.map(|a| a.elapsed()).unwrap_or_default();
    document_wait
        .saturating_sub(elapsed)
        .min(Duration::from_millis(250))
        .max(Duration::from_millis(10))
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

    #[test]
    fn document_response_and_terminal_classification() {
        assert!(is_document_response(&json!({
            "method":"Network.responseReceived",
            "params":{"type":"Document","response":{"status":200}}
        })));
        // A subresource response is not the page status.
        assert!(!is_document_response(&json!({
            "method":"Network.responseReceived",
            "params":{"type":"Script","response":{"status":200}}
        })));
        assert!(!is_document_response(
            &json!({"method":"Page.loadEventFired"})
        ));
        for m in [
            "Page.loadEventFired",
            "Page.domContentEventFired",
            "Page.frameStoppedLoading",
        ] {
            assert!(
                is_navigation_terminal(&json!({ "method": m })),
                "{m} must end the burst"
            );
        }
        // A main-document load failure ends the burst; a *subresource* failure
        // must not (it would cut the document response off — the WKA42 bug).
        assert!(is_navigation_terminal(&json!({
            "method":"Network.loadingFailed","params":{"type":"Document"}
        })));
        assert!(!is_navigation_terminal(&json!({
            "method":"Network.loadingFailed","params":{"type":"Image"}
        })));
        assert!(!is_navigation_terminal(&json!({
            "method":"Network.responseReceived",
            "params":{"type":"Document"}
        })));
    }

    /// KYVELIX-WKA42 regression, at the policy level: a document whose
    /// `Network.responseReceived` arrives ~400 ms after the `Page.navigate`
    /// response must NOT end the collection loop (the old fixed 150 ms quiet
    /// window did exactly that, and HN reported `status: 0` through the CLI
    /// while a directly-driven engine saw `200`).
    #[test]
    fn slow_ttfb_document_response_is_still_awaited() {
        let document_wait = Duration::from_millis(2_000);
        // 400 ms after the command response, no document response yet: keep
        // reading (this is precisely the old bug).
        assert!(!should_stop_collecting(
            false,
            false,
            false,
            Some(Duration::from_millis(400)),
            document_wait
        ));
        // Just short of the cap: still waiting.
        assert!(!should_stop_collecting(
            false,
            false,
            false,
            Some(Duration::from_millis(1_999)),
            document_wait
        ));
        // Cap reached without a document response: stop with status 0 (the
        // caller turns that into an error, never a silent zero).
        assert!(should_stop_collecting(
            false,
            false,
            false,
            Some(document_wait),
            document_wait
        ));
        // Document response seen + load event: stop immediately.
        assert!(should_stop_collecting(
            true,
            true,
            true,
            Some(Duration::from_millis(1)),
            document_wait
        ));
        // Document response seen, load event missing: keep draining under the
        // phase-3 quiet window (not an infinite wait).
        assert!(!should_stop_collecting(
            true,
            false,
            false,
            Some(Duration::from_millis(5)),
            document_wait
        ));
        // Phase budgets: response wait → phase-2 slices ≤ 250 ms → quiet.
        assert_eq!(
            collect_budget(
                false,
                false,
                None,
                Duration::from_secs(30),
                Duration::from_millis(150),
                document_wait
            ),
            Duration::from_secs(30)
        );
        assert_eq!(
            collect_budget(
                true,
                false,
                Some(Instant::now()),
                Duration::from_secs(30),
                Duration::from_millis(150),
                document_wait
            ),
            Duration::from_millis(250)
        );
        assert_eq!(
            collect_budget(
                true,
                true,
                Some(Instant::now()),
                Duration::from_secs(30),
                Duration::from_millis(150),
                document_wait
            ),
            Duration::from_millis(150)
        );
    }
}
