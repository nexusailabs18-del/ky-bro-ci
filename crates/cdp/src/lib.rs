//! cdp — Chrome DevTools Protocol (pinned to Chrome 131 / Playwright 1.49.x).
//!
//! M1: HTTP discovery endpoints (`/json/version` Chrome-identical), WebSocket
//! transport (primary), FD 3/4 pipe transport, and dispatch for the
//! Browser/Target/Schema/IO/Inspector domains. Everything else follows the
//! stub-OK contract (readme.md §9): valid empty responses, never
//! `MethodNotFound`. Bindings codegen from `browser_protocol.json` lands with
//! `make cdp-gen` before the full domain matrix.
//!
//! M3: Runtime/Console/Log domain dispatch in `dispatch`.
//! M4: Network/Fetch/Input domain dispatch in `net_dispatch`.
//! M5: Page/Emulation/Overlay/HeadlessExperimental domain dispatch in `page_dispatch`.
//! M9: Storage domains (DOMStorage, Storage, IndexedDB, CacheStorage, DOMSnapshot,
//! Accessibility, CSS, Profiler, HeapProfiler, Tracing, Memory, WebAuthn) in `stor_dispatch`.

pub mod dispatch;
pub mod native_dom;
pub mod native_fastpath;
pub mod net_dispatch;
pub mod offset_bridge;
pub mod page_dispatch;
pub mod pipe;
pub mod props;
pub mod protocol;
pub mod proxy_wire;
pub mod runtime_dispatch;
pub mod scrape_wire;
pub mod ssr_json;
pub mod vis_index;
pub mod server;
pub mod webdriver;

#[cfg(feature = "stor")]
pub mod stor_dispatch;

pub use dispatch::Dispatcher;
pub use net_dispatch::{build_loading_failed, build_loading_finished, build_request_will_be_sent, build_response_received, NetState};
pub use offset_bridge::{
    computed_style_for_document, computed_style_reply, inline_visibility_batch_reply,
    inline_visibility_reply, native_extract_reply, offset_geometry_reply,
    register_computed_style_host_fn, register_inline_visibility_host_fns,
    register_native_extract_host_fn, register_offset_host_fn,
};
pub use page_dispatch::{PageState, handle_page_method, lifecycle_events, capture_screenshot};
pub use server::CdpServer;

#[cfg(feature = "stor")]
pub use stor_dispatch::{StorState, handle_stor_method, har};

/// A3 + §9 stub-OK domains: return valid empty responses, never MethodNotFound.
/// After codegen these are generated from `browser_protocol.json`; for M1 this
/// table is handwritten.
const STUB_OK_DOMAINS: &[&str] = &[
    "Accessibility", "Audio", "BluetoothEmulation", "BluetoothManualChooser",
    "Cast", "FedCm", "FileSystem", "HeapProfiler", "IndexedDB", "Media",
    "Memory", "NetworkData", "PWA", "Profiler", "PWATranslation",
    "ReadingMode", "ScreenOrientation", "Tethering", "Translation", "Tracing",
    "WebAudio", "AccessKeyEvents",
];

pub fn is_stub_ok(method: &str) -> bool {
    let domain = method.split('.').next().unwrap_or("");
    STUB_OK_DOMAINS.contains(&domain)
}
