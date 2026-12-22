//! net — M4/M5/M10 network core: HTTP/1.1, HTTP/2, HTTP/3, WebSocket, TLS, proxies, cookies, cache, redirects, CSP/CORS/CORB/SRI/COOP/COEP/sandbox.
//!
//! Synchronous/blocking by design (no async runtime). The CDP `Network`/`Fetch`
//! domains are expected to call into [`client::Client`] and map results onto the
//! plain serializable structs in [`cdp_types`].
//!
//! M5 adds: HTTP/2 (frames, HPACK, streams, flow control, fingerprint), WebSocket client.
//! M10 adds: HTTP/3 (QUIC, QPACK), CSP/CORS/CORB/SRI/COOP/COEP/sandbox enforcement.
//! W139A adds: identity-partitioned TLS session resumption — the cache is
//! process-global, so it is keyed by `(origin, identity)` and a connector only
//! ever offers sessions harvested under its own [`tls::TlsConfig::identity`].
//!
//! W142A adds: [`dns`] — a TTL-respecting DNS cache (positive and negative,
//! behind an injectable resolver) and Happy Eyeballs (RFC 8305) in the TCP
//! connect path, so repeated requests to one origin skip `getaddrinfo` and a
//! black-holed address family no longer stalls the connect.
//!
//! W175A adds: [`content_encoding`] — `Accept-Encoding` negotiation
//! (`gzip, deflate, br, zstd`, Chrome 131's value) on every ordinary request
//! and `Content-Encoding` decoding of the response body, so compressed
//! origins no longer deliver DEFLATE garbage to the page.
//!
//! W181A adds: [`early_hints`] — interim (1xx) response handling. HTTP/2
//! HEADERS frames and HTTP/1.1 heads carrying a 1xx status (103 Early Hints,
//! RFC 8297) are parsed as interim responses: their headers — above all the
//! `Link: rel=preload` hints — are recorded per request stream instead of
//! being mistaken for the final response, and the reader continues to the
//! final head.
//!
//! W190A adds: [`fetch_later`] — the FetchLater deferred-request model.
//! [`Client::defer`] queues a request that must not touch the wire until its
//! activation point (`pageshow` / `DOMContentLoaded` / `load`, or an explicit
//! [`Client::activate`]); the queue is FIFO per client, and an activated
//! request travels the ordinary [`Client::fetch`] path, so pooling, CORB/ORB,
//! cookies, the cache and the persona-molded ClientHello all still apply.
//!
//! W221A adds: [`charset`] — the Encoding Standard's "decode" and the label
//! lookups Fetch and HTML layer on top of it (BOM sniff, `get an encoding`,
//! `get an output encoding`, the `Content-Type` `charset` parameter, and
//! HTML's classic-script priority chain). Until now every consumer that
//! needed text reached for `String::from_utf8_lossy`, which silently
//! corrupted any body that was not UTF-8 — a BOM-less UTF-16 `<script
//! charset="utf-16">` decoded to NUL-interleaved mojibake and threw before
//! it ran.
//!
//! W234A adds: [`ping`] — hyperlink auditing (`<a ping>`, HTML §4.6.7).
//! [`ping::ping_request`] builds the spec's `POST`/`text/ping`/`PING`
//! request with the `Ping-To`/`Ping-From`/`Ping-User-Agent` headers, and
//! [`Client::send_ping`](crate::client::Client::send_ping) sends it with
//! fire-and-forget ("keepalive") semantics: the response is discarded and an
//! ORB block of it is not an error.
//!
//! W247A adds: [`dictionary`] — the Compression Dictionary Transport
//! (draft-ietf-httpbis-compression-dictionary) transport half. A
//! `Use-As-Dictionary` response header now registers the response body in a
//! per-client store keyed by its SHA-256, a matching request carries the
//! `Available-Dictionary` header offering it, and a `Content-Encoding:
//! dcb`/`dcz` response is decoded against the dictionary its framing names
//! (see [`content_encoding::decode_with_dictionary`]). Before this wave the
//! header was ignored, nothing was ever offered, and a dictionary-coded body
//! reached the page as raw bytes.
//!
//! The remaining half of the feature is NOT here: the `<link
//! rel=compression-dictionary>` element that lets a document register a
//! dictionary without a fetch, and the `fetch()` plumbing that asks the store
//! for a dictionary before sending a request, live in `dom`/`cdp`. This crate
//! owns the wire format only — see the W247A report for the split.
//!
//! W339A adds: [`timing`] — per-request phase timing (`t_queued`,
//! `t_connect`, `t_tls`, `t_first_byte`, `t_total`) recorded on a bounded ring
//! per client, plus a [`timing::wait_breakdown`] table that names the phase
//! where the wait goes (queue drain vs connect vs TLS vs server think time).
//! Observation only: no request behaviour depends on it.
//!
//! W343A adds: [`hn_timeline`] — the HN resource critical path. W339A prices
//! each *phase* of a hop; this module records the wall-clock arrival of each
//! request of one navigation against a single anchor, classifies every
//! discovered subresource by what it blocks (document / render-blocking
//! stylesheet / parser-blocking script / icon / image), and derives the two
//! numbers a page-level `Page.domContentEventFired` clock must agree with:
//! [`hn_timeline::Timeline::dcl_gate_ms`] and
//! [`hn_timeline::Timeline::load_gate_ms`]. The stylesheet → DCL edge is
//! computed transitively (a later parser-blocking request may not execute
//! until the CSSOM is built), which is the only reason a stylesheet finish
//! time bounds DCL at all. Observation only, same as [`timing`].

//! W351A made the whole discovered group issue at once. W354A removes the
//! remaining wait: [`preload`]'s streaming document reader
//! ([`preload::PreloadScanner`]) scans the document AS IT ARRIVES and its
//! loader half ([`preload::SpeculativePrefetch`]) starts those fetches during
//! the download, so by the time the document completes the head's
//! subresources are already in flight or done — Chrome's preload scanner,
//! net-side. [`hn_timeline::trace_navigation_speculative`] is the driver, and
//! [`hn_timeline::Timeline::speculation`] is the measurement.
//!
pub mod alt_svc;
pub mod cache;
pub mod cdp_types;
pub mod charset;
pub mod client;
pub mod content_encoding;
pub mod cookies;
pub mod corb;
pub mod csp;
pub mod dictionary;
pub mod dns;
pub mod early_hints;
pub mod error;
pub mod fetch_later;
pub mod fetch_metadata;
pub mod h1;
pub mod h2;
pub mod h3;
pub mod headers;
pub mod hn_timeline;
pub mod lna;
pub mod md5;
pub mod partition;
pub mod ping;
pub mod preload;
pub mod preconnect_cache;
mod envcfg;
mod preconnect_pool;
#[doc(hidden)]
pub use envcfg::reset_env_config_for_tests;
pub mod prewarm;
pub mod proxy;
pub mod referrer;
mod scope_map;
mod shared_pool;
pub mod timing;
pub mod tls;
pub mod url;
pub mod websocket;

pub use alt_svc::{AltService, AltSvc, AltSvcCache};
pub use cache::HttpCache;
pub use charset::{
    bom_len, bom_sniff, charset_parameter, decode_body, decode_for_validation,
    decode_response_body, get_encoding, get_output_encoding, legacy_extract_an_encoding,
    trim_http_whitespace, Encoding,
};
pub use client::{Client, ClientConfig, RedirectInfo};
pub use preconnect_pool::PreconnectTask;
pub use content_encoding::{
    decode_response, parse_content_encoding, ContentCoding, ACCEPT_ENCODING, MAX_DECODED_BYTES,
    StreamingDecoder,
};
pub use cookies::{Cookie, CookieJar, CookieRequest, CredentialsMode, SameSite};
pub use corb::{
    audio_video_type_match, corb_decision, corb_empty_response, determine_nosniff,
    enforce_corb_orb, extract_mime_type, image_type_match, is_hls_playlist_mime_type,
    is_html_mime_type, is_javascript_mime_type, is_json_mime_type, is_media_dest,
    is_never_sniffable_protected, is_opaque_blocklisted, is_opaque_safelisted,
    is_orb_never_sniffed, is_script_like, is_sniffable_protected, is_xml_mime_type,
    nosniff_decision, orb_decision, orb_decision_with_status, parses_as_javascript, parses_as_json,
    sniffs_as_html, sniffs_as_json, sniffs_as_protected, sniffs_as_xml, CorbAction, CorbRequest,
    MimeType, ResponseEnforcement,
};
pub use csp::{
    check_corb, check_cors, check_csp, parse_coep, parse_coop, parse_sandbox, verify_sri,
    CoepPolicy, CoopPolicy, CorbPolicy, CorsPolicy, CspDirective, CspPolicy, SandboxPolicy,
    SriPolicy,
};
pub use dns::{
    connect_happy_eyeballs, dns_cache_enabled, for_scope as dns_cache_for_scope, order_addrs,
    race_attempts, scope_key as dns_scope_key, DnsCache, DnsConfig, DnsFailure, DnsRecord,
    DnsResolver, DnsStats, SystemResolver, CONNECTION_ATTEMPT_DELAY,
};
pub use early_hints::{
    is_interim, parse_link_header, EarlyHint, LinkHint, MAX_EARLY_HINTS_PER_CONN,
    MAX_EARLY_HINTS_PER_STREAM,
};
pub use error::NetError;
pub use fetch_later::{
    ActivationTrigger, DeferredHandle, DeferredQueue, DeferredRequest, DeferredState,
    LifecycleEvent, LifecycleHook, DEFAULT_MAX_PENDING, DEFAULT_MAX_RETAINED,
};
pub use fetch_metadata::{
    is_potentially_trustworthy, FetchDest, FetchMetadata, FetchMode, FetchSite, Origin,
    StorageAccess,
};
pub use h1::{Request, Response};
pub use h2::{
    build_client_preface, ConnectionFlowControl, Decoder, Encoder, ErrorCode, FlowControl, Frame,
    FrameHeader, FramePayload, FrameType, H2Conn, H2Profile, Setting, SettingId, Stream, StreamId,
    StreamManager, StreamState, CHROME_SETTINGS, CONNECTION_PREFACE, DEFAULT_SETTINGS,
};
pub use h3::{
    H3Error, H3Outcome, H3Request, H3Response, H3Session, H3StreamType, QpackDecoder, QpackEncoder,
    QpackHeaderTable, QpackStaticTable, QuicConfig, QuicTransport, SettingId as H3SettingId,
    Settings, TransportParams, QUINN_REMOTE_CID_LIMIT,
};
pub use headers::Headers;
pub use lna::{
    classify_host, classify_ip, initiator_address_space, is_local_host, preflight_request,
    preflight_required, preflight_response_allows, serialize_origin, AddressClass,
};
pub use partition::{key_for_request, site_of, site_of_url};
pub use ping::{is_pingable, ping_from, ping_request, ping_to, PING_BODY, PING_CONTENT_TYPE};
pub use referrer::{
    compute_referrer, parse_header_value, parse_header_values, parse_meta, policy_from_response,
    strip_url, wire_value, ReferrerPolicy,
};
pub use prewarm::{
    prewarm, prewarm_enabled, prewarm_with_config, PrewarmHandle, PrewarmKind, PrewarmResult,
    PrewarmScope, PREWARM_IDLE_TIMEOUT,
};
pub use preload::{
    auto_preconnect_concurrency, auto_preconnect_enabled, clear_scan_origin_hints_cache,
    preconnect_enabled, scan_origin_hints, scan_origin_hints_stats, OriginHint, OriginHintKind,
    ScanHintsStats,
};
pub use preconnect_cache::{
    cached_preconnect_client, clear_preconnect_cache, evict_preconnect_client,
    preconnect_cache_len, preconnect_cache_stats, prune_preconnect_cache, spawn_preconnect_cached,
    PreconnectCacheStats,
};
#[cfg(feature = "m4-tls")]
pub use tls::session::{
    cache_key, normalize_identity, session_store, CacheKey, SessionReusePolicy, SessionStore,
};
pub use tls::{TlsConfig, TlsConnector};
pub use websocket::{WsClient, WsConfig, WsFrame, WsOpcode};

pub use timing::{wait_breakdown, HopTiming, RequestTiming, WaitBreakdown, TIMING_RING_CAPACITY};
pub use hn_timeline::{
    discover_subresources, trace_navigation, trace_navigation_speculative, BlockingDep,
    BlockingRole, DiscoveredResource, HopRecord, Speculation, Timeline,
};
