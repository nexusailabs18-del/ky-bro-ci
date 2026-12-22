//! `--remote-debugging-pipe` transport (readme.md PART 0 A5):
//! NUL-delimited JSON over FD 3 (read) / FD 4 (write).
//!
//! KYVELIX-W280A/W282A: POSIX only — the transport takes ownership of raw
//! FD 3/4, which has no Windows equivalent. Non-unix builds compile a no-op
//! stub (WebSocket stays the primary transport, readme.md §9).

#[cfg(unix)]
use std::os::unix::io::FromRawFd;
use std::sync::Arc;

#[cfg(unix)]
use anyhow::Result;
#[cfg(unix)]
use tokio::io::{AsyncReadExt, AsyncWriteExt};
#[cfg(unix)]
use tracing::{debug, info};

use crate::dispatch::Dispatcher;
#[cfg(unix)]
use crate::protocol::CdpRequest;

/// Spawn the FD 3/4 pipe loop. One pipe instance per browser (Chrome semantics).
///
/// KYVELIX-W280A/W282A: the transport is POSIX-only — it takes ownership of
/// raw FD 3/4 (`std::os::unix::io::FromRawFd` plus
/// `tokio::fs::File::from_raw_fd`), neither of which exists on Windows.
/// WebSocket remains the primary transport there (readme.md §9), so non-unix
/// builds get a no-op stub: `--remote-debugging-pipe` logs one warning
/// instead of leaving a launcher waiting on FD 3/4 traffic that never comes.
#[cfg(unix)]
pub fn start(dispatcher: Arc<Dispatcher>) {
    tokio::spawn(async move {
        if let Err(e) = run(dispatcher).await {
            debug!("CDP pipe transport ended: {e:#}");
        }
    });
}

#[cfg(not(unix))]
pub fn start(_dispatcher: Arc<Dispatcher>) {
    tracing::warn!(
        "CDP pipe transport is unavailable on this platform (POSIX FD 3/4 only) \
         — use the WebSocket transport (readme.md §9)"
    );
}

#[cfg(unix)]
async fn run(dispatcher: Arc<Dispatcher>) -> Result<()> {
    info!("CDP pipe transport active on FD 3/4");
    // SAFETY: Chrome's launcher contract guarantees FD 3/4 are open pipes when
    // --remote-debugging-pipe is passed. We take ownership to poll with tokio.
    let mut reader = unsafe { tokio::fs::File::from_raw_fd(3) };
    let mut writer = unsafe { tokio::fs::File::from_raw_fd(4) };

    // KYVELIX-W468A: pipe gets its own connection id + async event sink so
    // non-blocking Page.navigate streams events while the read loop keeps
    // dispatching (Playwright launches Chromium with --remote-debugging-pipe).
    const PIPE_CONN: u64 = u64::MAX;
    let (out_tx, mut out_rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    let (ev_tx, mut ev_rx) = tokio::sync::mpsc::unbounded_channel::<crate::protocol::CdpEvent>();
    dispatcher.register_conn_sink(PIPE_CONN, ev_tx);
    // Forward async events into the same FIFO channel as responses.
    let out_tx_fwd = out_tx.clone();
    let fwd = tokio::spawn(async move {
        while let Some(ev) = ev_rx.recv().await {
            if let Ok(bytes) = serde_json::to_vec(&ev) {
                if out_tx_fwd.send(bytes).is_err() {
                    break;
                }
            }
        }
    });
    let writer_task = tokio::spawn(async move {
        while let Some(mut bytes) = out_rx.recv().await {
            bytes.push(0);
            if writer.write_all(&bytes).await.is_err() {
                break;
            }
            let _ = writer.flush().await;
        }
    });

    let mut frame = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];
    loop {
        let n = reader.read(&mut chunk).await?;
        if n == 0 {
            break;
        }
        for &b in &chunk[..n] {
            if b == 0 {
                let text = String::from_utf8_lossy(&frame).into_owned();
                frame.clear();
                if let Ok(mut req) = serde_json::from_str::<CdpRequest>(&text) {
                    req.conn = PIPE_CONN;
                    let (pre, resp, events, triggers) = dispatcher.handle_with_events(&req).await;
                    for ev in pre {
                        if let Ok(bytes) = serde_json::to_vec(&ev) {
                            let _ = out_tx.send(bytes);
                        }
                    }
                    if let Ok(bytes) = serde_json::to_vec(&resp) {
                        let _ = out_tx.send(bytes);
                    }
                    for ev in events {
                        if let Ok(bytes) = serde_json::to_vec(&ev) {
                            let _ = out_tx.send(bytes);
                        }
                    }
                    for t in triggers {
                        let _ = t.send(());
                    }
                }
            } else {
                frame.push(b);
            }
        }
    }
    dispatcher.unregister_conn_sink(PIPE_CONN);
    drop(out_tx);
    let _ = tokio::time::timeout(std::time::Duration::from_millis(500), writer_task).await;
    fwd.abort();
    Ok(())
}
