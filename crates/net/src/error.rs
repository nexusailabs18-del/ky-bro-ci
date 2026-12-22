//! Error type for the net crate.
//
//! All fallible net operations funnel into this. Keep variants coarse;
//! CDP mapping (errorText like `net::ERR_CONNECTION_RESET`) happens in `cdp`.
#[derive(Debug, thiserror::Error)]
pub enum NetError {
    #[error("invalid url: {0}")]
    InvalidUrl(String),

    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    #[error("tls error: {0}")]
    Tls(String),

    #[error("malformed http: {0}")]
    MalformedHttp(String),

    #[error("h2 flow control error")]
    FlowControlError,

    #[error("proxy error: {0}")]
    Proxy(String),

    #[error("too many redirects (>{0})")]
    TooManyRedirects(u32),

    #[error("unsupported scheme: {0}")]
    UnsupportedScheme(String),

    #[error("quic error: {0}")]
    Quic(String),

    /// KYVELIX-W166A: ORB (Opaque Response Blocking) blocked a cross-origin
    /// `no-cors` response. This is the *network error* flavour of a block —
    /// the page observes a failed load (`<script>` fires `error`, `fetch()`
    /// rejects) rather than an empty body, which is what CORB injects.
    #[error("blocked by orb (opaque response blocking)")]
    BlockedByOrb,

    #[error("invalid host: {0}")]
    InvalidHost(String),

    /// KYVELIX-W175A: the response body could not be content-decoded
    /// (RFC 9110 §8.4) — an unsupported `Content-Encoding` coding, a corrupt
    /// or truncated compressed stream, or a decoded body past the size cap.
    /// Chrome's wire error for the same condition is
    /// `net::ERR_CONTENT_DECODING_FAILED`.
    #[error("content decoding failed: {0}")]
    ContentDecoding(String),

    /// KYVELIX-W190A: the client's deferred-fetch (FetchLater) queue is already
    /// at its pending quota, so the request was refused instead of queued.
    /// Chrome's FetchLater has the same per-document quota; the page observes a
    /// failed `fetchLater()` rather than an unbounded queue.
    #[error("deferred fetch queue is full ({0} pending)")]
    DeferredQueueFull(usize),

    /// KYVELIX-W190A: the deferred request named by a [`crate::fetch_later::DeferredHandle`]
    /// is no longer pending — it was already activated, cancelled, expired, or
    /// the entry has been trimmed. Activation is exactly-once, so this is the
    /// "nothing left to send" answer rather than a transport failure.
    #[error("deferred fetch {0} is no longer pending")]
    DeferredNotPending(u64),

    /// KYVELIX-W188A: Local Network Access blocked the request — a public
    /// initiator asked for a resource in a local address space and the target
    /// either did not answer the LNA preflight or answered it without
    /// `Access-Control-Allow-Local-Network: true`.
    ///
    /// This is the network-error flavour of a block (like
    /// [`NetError::BlockedByOrb`]): the page observes a failed load, which is
    /// what Chrome reports as `net::ERR_BLOCKED_BY_PRIVATE_NETWORK_ACCESS`.
    #[error("blocked by local network access")]
    BlockedByLna,
}
