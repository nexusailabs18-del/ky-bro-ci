//! CDP Page/Emulation/Overlay/HeadlessExperimental domain dispatch (M5).
//!
//! Self-contained module implementing dispatch for Page, Emulation, Overlay, and HeadlessExperimental domains.
//! Returns (result_json, notifications_to_emit) so the main dispatcher can call it with one match arm.

use serde_json::{json, Value};
use std::collections::HashMap;
use ulid::Ulid;

use crate::protocol::{CdpEvent, CdpResponse};
use kyvelix_net::cdp_types::now_timestamp;

fn uuid_session_id() -> String {
    Ulid::new().to_string().to_lowercase()
}

/// Frame information in the frame tree.
#[derive(Debug, Clone)]
pub struct FrameInfo {
    pub id: String,
    pub parent_id: Option<String>,
    pub loader_id: String,
    pub url: String,
    pub name: String,
    pub domain_and_registry: String,
    pub security_origin: String,
    pub mime_type: String,
    pub secure_context_type: String,
    pub cross_origin_isolated_context_type: String,
    pub gated_api_features: Vec<String>,
    pub child_frames: Vec<FrameInfo>,
}

impl FrameInfo {
    pub fn new_main_frame(frame_id: String, loader_id: String, url: String) -> Self {
        let security_origin = url.split("://").next().unwrap_or("").to_string();
        Self {
            id: frame_id,
            parent_id: None,
            loader_id,
            url,
            name: String::new(),
            domain_and_registry: String::new(),
            security_origin,
            mime_type: "text/html".to_string(),
            secure_context_type: "InsecureScheme".to_string(),
            cross_origin_isolated_context_type: "NotIsolated".to_string(),
            gated_api_features: Vec::new(),
            child_frames: Vec::new(),
        }
    }

    pub fn new_child_frame(
        frame_id: String,
        parent_id: String,
        loader_id: String,
        url: String,
        name: String,
    ) -> Self {
        let security_origin = url.split("://").next().unwrap_or("").to_string();
        Self {
            id: frame_id,
            parent_id: Some(parent_id),
            loader_id,
            url,
            name,
            domain_and_registry: String::new(),
            security_origin,
            mime_type: "text/html".to_string(),
            secure_context_type: "InsecureScheme".to_string(),
            cross_origin_isolated_context_type: "NotIsolated".to_string(),
            gated_api_features: Vec::new(),
            child_frames: Vec::new(),
        }
    }

    pub fn to_json(&self) -> Value {
        let mut obj = json!({
            "frame": {
                "id": self.id,
                "loaderId": self.loader_id,
                "url": self.url,
                "domainAndRegistry": self.domain_and_registry,
                "securityOrigin": self.security_origin,
                "mimeType": self.mime_type,
                "secureContextType": self.secure_context_type,
                "crossOriginIsolatedContextType": self.cross_origin_isolated_context_type,
                "gatedAPIFeatures": self.gated_api_features,
            },
            "childFrames": self.child_frames.iter().map(|c| c.to_json()).collect::<Vec<_>>(),
        });
        if let Some(parent_id) = &self.parent_id {
            obj["frame"]["parentId"] = Value::String(parent_id.clone());
        }
        if !self.name.is_empty() {
            obj["frame"]["name"] = Value::String(self.name.clone());
        }
        obj
    }
}

/// One navigation-history entry (CDP `Page.NavigationEntry`).
#[derive(Debug, Clone)]
pub struct HistoryEntry {
    pub id: i64,
    pub url: String,
}

/// Per-target page state.
#[derive(Debug, Default)]
pub struct PageState {
    /// Current URL for navigation history.
    pub url: String,
    /// Emulation overrides.
    pub device_metrics: Option<DeviceMetrics>,
    pub user_agent_override: Option<String>,
    pub timezone_id: Option<String>,
    pub locale_override: Option<String>,
    pub geolocation_override: Option<Geolocation>,
    /// Lifecycle events enabled flag.
    pub lifecycle_events_enabled: bool,
    /// Virtual time policy and budget.
    pub virtual_time_policy: Option<VirtualTimePolicy>,
    /// Web lifecycle state (Page.setWebLifecycleState): "active" | "frozen".
    pub web_lifecycle_state: Option<String>,
    /// Focus emulation state (Emulation.setFocusEmulationEnabled).
    pub focus_emulation_enabled: Option<bool>,
    /// Frame ID counter for navigation.
    pub frame_id_counter: u64,
    /// Loader ID counter for navigation.
    pub loader_id_counter: u64,
    /// Frame tree root (main frame).
    pub frame_tree: Option<FrameInfo>,
    /// Map of frame_id -> FrameInfo for quick lookup.
    pub frames: HashMap<String, FrameInfo>,
    /// Back/forward history (CDP Page.getNavigationHistory).
    pub history: Vec<HistoryEntry>,
    pub history_index: usize,
    pub history_id_counter: i64,
}

/// Device metrics override.
#[derive(Debug, Clone)]
pub struct DeviceMetrics {
    pub width: i64,
    pub height: i64,
    pub device_scale_factor: f64,
    pub mobile: bool,
    pub screen_width: Option<i64>,
    pub screen_height: Option<i64>,
    pub position_x: Option<i64>,
    pub position_y: Option<i64>,
    pub dont_set_visible_size: Option<bool>,
    pub scale: Option<f64>,
}

/// Geolocation override.
#[derive(Debug, Clone)]
pub struct Geolocation {
    pub latitude: f64,
    pub longitude: f64,
    pub accuracy: f64,
}

/// Virtual time policy.
#[derive(Debug, Clone)]
pub struct VirtualTimePolicy {
    pub policy: String, // "pause", "pauseIfNetworkFetchesPending", "advance"
    pub budget: Option<f64>,
    pub virtual_time_ticks_base: f64,
}

/// Highlight configuration.
#[derive(Debug, Clone, Default)]
pub struct HighlightConfig {
    pub show_info: Option<bool>,
    pub show_styles: Option<bool>,
    pub node_id: Option<i64>,
    pub selector: Option<String>,
    pub xpath: Option<String>,
    pub object_id: Option<String>,
    pub color: Option<String>,
    pub shape_color: Option<String>,
    pub shape_margin_color: Option<String>,
}

impl PageState {
    pub fn new() -> Self {
        Self {
            url: "about:blank".to_string(),
            frame_id_counter: 1,
            loader_id_counter: 1,
            lifecycle_events_enabled: true, // Enabled by default like Chrome
            frame_tree: None,
            frames: HashMap::new(),
            history: Vec::new(),
            history_index: 0,
            history_id_counter: 0,
            ..Default::default()
        }
    }

    /// Generate next frame ID.
    fn next_frame_id(&mut self) -> String {
        let id = self.frame_id_counter;
        self.frame_id_counter += 1;
        format!("frame_{}", id)
    }

    /// Generate next loader ID.
    pub fn next_loader_id(&mut self) -> String {
        let id = self.loader_id_counter;
        self.loader_id_counter += 1;
        format!("loader_{}", id)
    }

    /// Append a history entry for a navigation to `url` (truncates forward entries).
    pub fn push_history(&mut self, url: &str) {
        self.history.truncate(self.history_index + 1);
        self.history_id_counter += 1;
        self.history.push(HistoryEntry {
            id: self.history_id_counter,
            url: url.to_string(),
        });
        // KYVELIX-W69: Chrome caps the session history at 50 entries; the
        // Vec previously grew by one entry per navigation for the life of
        // the target (small per entry, but unbounded on a scraping session).
        const MAX_HISTORY: usize = 50;
        if self.history.len() > MAX_HISTORY {
            let drop = self.history.len() - MAX_HISTORY;
            self.history.drain(..drop);
            self.history_index = self.history_index.saturating_sub(drop);
        }
        self.history_index = self.history.len() - 1;
    }

    /// Look up a history entry by CDP entryId.
    pub fn history_entry(&self, entry_id: i64) -> Option<&HistoryEntry> {
        self.history.iter().find(|e| e.id == entry_id)
    }

    /// Initialize the frame tree with a main frame.
    pub fn init_frame_tree(&mut self, url: String) -> (String, String) {
        let frame_id = self.next_frame_id();
        self.init_frame_tree_with_id(frame_id, url)
    }

    /// Initialize the frame tree with a caller-chosen main frame id.
    ///
    /// Playwright's `CRPage._sessionForFrame` requires the main frame id to
    /// equal the target id ("Frame id equals target id"), so the dispatcher
    /// passes the target id here when creating page targets.
    pub fn init_frame_tree_with_id(&mut self, frame_id: String, url: String) -> (String, String) {
        let loader_id = self.next_loader_id();
        let frame = FrameInfo::new_main_frame(frame_id.clone(), loader_id.clone(), url.clone());
        self.frames.insert(frame_id.clone(), frame.clone());
        self.frame_tree = Some(frame);
        self.url = url.clone();
        if self.history.is_empty() {
            self.push_history(&url);
        }
        (frame_id, loader_id)
    }

    /// Get the main frame ID.
    pub fn main_frame_id(&self) -> Option<String> {
        self.frame_tree.as_ref().map(|f| f.id.clone())
    }

    /// Get a frame by ID.
    pub fn get_frame(&self, frame_id: &str) -> Option<&FrameInfo> {
        self.frames.get(frame_id)
    }

    /// Get a mutable frame by ID.
    pub fn get_frame_mut(&mut self, frame_id: &str) -> Option<&mut FrameInfo> {
        self.frames.get_mut(frame_id)
    }

    /// Navigate a frame to a new URL.
    pub fn navigate_frame(&mut self, frame_id: &str, url: String) -> Option<(String, String)> {
        let loader_id = self.next_loader_id();
        let frame = self.get_frame_mut(frame_id)?;
        frame.loader_id = loader_id.clone();
        frame.url = url.clone();
        frame.security_origin = url.split("://").next().unwrap_or("").to_string();
        self.url = url;
        Some((frame_id.to_string(), loader_id))
    }

    /// Add a child frame (for iframes).
    pub fn add_child_frame(
        &mut self,
        parent_frame_id: &str,
        url: String,
        name: String,
    ) -> Option<(String, String)> {
        let frame_id = self.next_frame_id();
        let loader_id = self.next_loader_id();
        let child_frame = FrameInfo::new_child_frame(
            frame_id.clone(),
            parent_frame_id.to_string(),
            loader_id.clone(),
            url,
            name,
        );
        // Get mutable parent frame after creating child frame to avoid borrow conflict
        let parent_frame = self.get_frame_mut(parent_frame_id)?;
        parent_frame.child_frames.push(child_frame.clone());
        self.frames.insert(frame_id.clone(), child_frame);
        Some((frame_id, loader_id))
    }

    /// Get the frame tree as JSON. Builds the tree live from `self.frames`
    /// (keyed by frame id, linked via `parent_id`) so child frames added
    /// after `init_frame_tree_with_id` (e.g. iframes registered during
    /// `commit_navigation`) are included. Puppeteer's `frame.childFrames()`
    /// depends on `Page.getFrameTree` returning them.
    pub fn frame_tree_json(&self) -> Option<Value> {
        let root_id = self.frame_tree.as_ref()?.id.clone();
        Some(self.frame_to_json_recursive(&root_id))
    }

    /// Recursively build a `Page.getFrameTree` frame-tree node for `frame_id`
    /// and all its descendants, looked up in `self.frames`.
    fn frame_to_json_recursive(&self, frame_id: &str) -> Value {
        let Some(frame) = self.frames.get(frame_id) else {
            return json!({});
        };
        let mut obj = json!({
            "frame": {
                "id": frame.id,
                "loaderId": frame.loader_id,
                "url": frame.url,
                "domainAndRegistry": frame.domain_and_registry,
                "securityOrigin": frame.security_origin,
                "mimeType": frame.mime_type,
                "secureContextType": frame.secure_context_type,
                "crossOriginIsolatedContextType": frame.cross_origin_isolated_context_type,
                "gatedAPIFeatures": frame.gated_api_features,
            },
            "childFrames": [],
        });
        if let Some(parent_id) = &frame.parent_id {
            obj["frame"]["parentId"] = Value::String(parent_id.clone());
        }
        if !frame.name.is_empty() {
            obj["frame"]["name"] = Value::String(frame.name.clone());
        }
        let children: Vec<Value> = self
            .frames
            .values()
            .filter(|f| f.parent_id.as_deref() == Some(frame_id))
            .map(|f| self.frame_to_json_recursive(&f.id))
            .collect();
        obj["childFrames"] = Value::Array(children);
        obj
    }
}

/// Dispatch a Page/Emulation/Overlay/HeadlessExperimental method.
/// Returns (result_json, notifications_to_emit).
pub async fn handle_page_method(
    state: &mut PageState,
    method: &str,
    params: &Value,
) -> Option<CdpResponse> {
    match method {
        // ---- Page domain ----
        "Page.enable" => {
            Some(CdpResponse::ok(0, json!({}), None))
        }
        "Page.disable" => {
            Some(CdpResponse::ok(0, json!({}), None))
        }
        "Page.setLifecycleEventsEnabled" => {
            state.lifecycle_events_enabled = params
                .get("enabled")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            Some(CdpResponse::ok(0, json!({}), None))
        }
        "Page.setWebLifecycleState" => {
            let target_state = params
                .get("state")
                .and_then(|v| v.as_str())
                .unwrap_or("active");
            // Store the web lifecycle state for this page
            state.web_lifecycle_state = Some(target_state.to_string());
            Some(CdpResponse::ok(0, json!({}), None))
        }
        "Page.getNavigationHistory" => {
            let entries: Vec<Value> = state
                .history
                .iter()
                .map(|e| {
                    json!({
                        "id": e.id,
                        "url": e.url,
                        "title": "",
                        "transitionType": "link",
                    })
                })
                .collect();
            Some(CdpResponse::ok(
                0,
                json!({ "currentIndex": state.history_index, "entries": entries }),
                None,
            ))
        }
        "Page.getFrameTree" => {
            if let Some(tree) = state.frame_tree_json() {
                Some(CdpResponse::ok(0, json!({ "frameTree": tree }), None))
            } else {
                Some(CdpResponse::ok(0, json!({ "frameTree": {} }), None))
            }
        }
        "Page.navigate" => {
            let url = params
                .get("url")
                .and_then(|v| v.as_str())
                .unwrap_or("about:blank");
            let frame_id = params
                .get("frameId")
                .and_then(|v| v.as_str());
            
            let target_frame_id = if let Some(fid) = frame_id {
                fid.to_string()
            } else if let Some(main_id) = state.main_frame_id() {
                main_id
            } else {
                // Initialize frame tree if not exists
                let (fid, _) = state.init_frame_tree(url.to_string());
                fid
            };
            
            if let Some((nav_frame_id, loader_id)) = state.navigate_frame(&target_frame_id, url.to_string()) {
                Some(CdpResponse::ok(0, json!({ "frameId": nav_frame_id, "loaderId": loader_id }), None))
            } else {
                // Frame not found, initialize new frame tree
                let (fid, loader_id) = state.init_frame_tree(url.to_string());
                Some(CdpResponse::ok(0, json!({ "frameId": fid, "loaderId": loader_id }), None))
            }
        }
        "Page.createIsolatedWorld" => {
            Some(CdpResponse::ok(0, json!({ "executionContextId": 1 }), None))
        }
        "Page.captureScreenshot" => {
            let data = capture_screenshot(state);
            Some(CdpResponse::ok(0, json!({ "data": data }), None))
        }
        "Page.printToPDF" => {
            let data = base64_encode(&build_pdf());
            Some(CdpResponse::ok(0, json!({ "data": data }), None))
        }
        "Page.addScriptToEvaluateOnNewDocument" => {
            Some(CdpResponse::ok(0, json!({ "identifier": uuid_session_id() }), None))
        }
        "Page.removeScriptToEvaluateOnNewDocument"
        | "Page.setInterceptFileChooserDialog" => Some(CdpResponse::ok(0, json!({}), None)),

        // ---- Emulation domain ----
        "Emulation.setDeviceMetricsOverride" => {
            let width = params.get("width").and_then(Value::as_i64).unwrap_or(0);
            let height = params.get("height").and_then(Value::as_i64).unwrap_or(0);
            let device_scale_factor = params.get("deviceScaleFactor").and_then(Value::as_f64).unwrap_or(1.0);
            let mobile = params.get("mobile").and_then(Value::as_bool).unwrap_or(false);
            let screen_width = params.get("screenWidth").and_then(Value::as_i64);
            let screen_height = params.get("screenHeight").and_then(Value::as_i64);
            let position_x = params.get("positionX").and_then(Value::as_i64);
            let position_y = params.get("positionY").and_then(Value::as_i64);
            let dont_set_visible_size = params.get("dontSetVisibleSize").and_then(Value::as_bool);
            let scale = params.get("scale").and_then(Value::as_f64);
            state.device_metrics = Some(DeviceMetrics {
                width,
                height,
                device_scale_factor,
                mobile,
                screen_width,
                screen_height,
                position_x,
                position_y,
                dont_set_visible_size,
                scale,
            });
            Some(CdpResponse::ok(0, json!({}), None))
        }
        "Emulation.clearDeviceMetricsOverride" => {
            state.device_metrics = None;
            Some(CdpResponse::ok(0, json!({}), None))
        }
        "Emulation.setUserAgentOverride" => {
            let user_agent = params.get("userAgent").and_then(Value::as_str).unwrap_or("").to_string();
            state.user_agent_override = Some(user_agent);
            Some(CdpResponse::ok(0, json!({}), None))
        }
        "Emulation.setTimezoneOverride" => {
            let timezone_id = params.get("timezoneId").and_then(Value::as_str).unwrap_or("").to_string();
            state.timezone_id = Some(timezone_id);
            Some(CdpResponse::ok(0, json!({}), None))
        }
        "Emulation.setLocaleOverride" => {
            let locale = params.get("locale").and_then(Value::as_str).unwrap_or("").to_string();
            state.locale_override = Some(locale);
            Some(CdpResponse::ok(0, json!({}), None))
        }
        "Emulation.setGeolocationOverride" => {
            let latitude = params.get("latitude").and_then(Value::as_f64).unwrap_or(0.0);
            let longitude = params.get("longitude").and_then(Value::as_f64).unwrap_or(0.0);
            let accuracy = params.get("accuracy").and_then(Value::as_f64).unwrap_or(0.0);
            state.geolocation_override = Some(Geolocation { latitude, longitude, accuracy });
            Some(CdpResponse::ok(0, json!({}), None))
        }
        "Emulation.clearGeolocationOverride" => {
            state.geolocation_override = None;
            Some(CdpResponse::ok(0, json!({}), None))
        }
        "Emulation.setVirtualTimePolicy" => {
            let policy = params.get("policy").and_then(Value::as_str).unwrap_or("pause").to_string();
            let budget = params.get("budget").and_then(Value::as_f64);
            let virtual_time_ticks_base = params.get("virtualTimeTicksBase").and_then(Value::as_f64).unwrap_or(0.0);
            state.virtual_time_policy = Some(VirtualTimePolicy { policy, budget, virtual_time_ticks_base });
            Some(CdpResponse::ok(0, json!({ "virtualTimeTicksBase": virtual_time_ticks_base }), None))
        }
        "Emulation.setFocusEmulationEnabled" => {
            let enabled = params.get("enabled").and_then(|v| v.as_bool()).unwrap_or(false);
            state.focus_emulation_enabled = Some(enabled);
            Some(CdpResponse::ok(0, json!({}), None))
        }

        // ---- Overlay domain ----
        "Overlay.highlightNode" => Some(CdpResponse::ok(0, json!({}), None)),
        "Overlay.clearHighlight" => Some(CdpResponse::ok(0, json!({}), None)),
        "Overlay.getHighlightObjectForTest" => Some(CdpResponse::ok(0, json!({ "highlightConfig": {} }), None)),

        // ---- HeadlessExperimental domain ----
        "HeadlessExperimental.beginFrame" => Some(CdpResponse::ok(0, json!({}), None)),

        _ => None,
    }
}

/// Generate lifecycle events for a frame navigation.
pub fn lifecycle_events(state: &PageState, target_id: &str, frame_id: &str, loader_id: &str, url: &str) -> Vec<CdpEvent> {
    if !state.lifecycle_events_enabled {
        return vec![];
    }

    let mut events = vec![];

    // Page.frameNavigated
    events.push(CdpEvent {
        method: "Page.frameNavigated".to_string(),
        params: json!({
            "frame": {
                "id": frame_id,
                "loaderId": loader_id,
                "url": url,
                "securityOrigin": url.split("://").next().unwrap_or(""),
                "mimeType": "text/html"
            }
        }),
        session_id: Some(target_id.to_string()),
    });

    // Page.lifecycleEvent: init
    events.push(CdpEvent {
        method: "Page.lifecycleEvent".to_string(),
        params: json!({
            "frameId": frame_id,
            "loaderId": loader_id,
            "name": "init",
            "timestamp": now_timestamp()
        }),
        session_id: Some(target_id.to_string()),
    });

    // Page.lifecycleEvent: DOMContentLoaded
    events.push(CdpEvent {
        method: "Page.lifecycleEvent".to_string(),
        params: json!({
            "frameId": frame_id,
            "loaderId": loader_id,
            "name": "DOMContentLoaded",
            "timestamp": now_timestamp()
        }),
        session_id: Some(target_id.to_string()),
    });

    // Page.lifecycleEvent: load
    events.push(CdpEvent {
        method: "Page.lifecycleEvent".to_string(),
        params: json!({
            "frameId": frame_id,
            "loaderId": loader_id,
            "name": "load",
            "timestamp": now_timestamp()
        }),
        session_id: Some(target_id.to_string()),
    });

    // Page.lifecycleEvent: networkIdle
    events.push(CdpEvent {
        method: "Page.lifecycleEvent".to_string(),
        params: json!({
            "frameId": frame_id,
            "loaderId": loader_id,
            "name": "networkIdle",
            "timestamp": now_timestamp()
        }),
        session_id: Some(target_id.to_string()),
    });

    events
}

/// Generate Page.frameAttached event for a new frame.
pub fn frame_attached_event(target_id: &str, frame_id: &str, parent_frame_id: Option<&str>) -> CdpEvent {
    let mut params = json!({
        "frameId": frame_id,
    });
    if let Some(parent_id) = parent_frame_id {
        params["parentFrameId"] = Value::String(parent_id.to_string());
    }
    CdpEvent {
        method: "Page.frameAttached".to_string(),
        params,
        session_id: Some(target_id.to_string()),
    }
}

/// Generate Page.frameDetached event.
pub fn frame_detached_event(target_id: &str, frame_id: &str) -> CdpEvent {
    CdpEvent {
        method: "Page.frameDetached".to_string(),
        params: json!({
            "frameId": frame_id,
        }),
        session_id: Some(target_id.to_string()),
    }
}

/// `Page.frameStartedLoading` notification.
pub fn frame_started_loading_event(session: &Option<String>, frame_id: &str) -> CdpEvent {
    CdpEvent {
        method: "Page.frameStartedLoading".to_string(),
        params: json!({ "frameId": frame_id }),
        session_id: session.clone(),
    }
}

/// `Page.frameStoppedLoading` notification.
pub fn frame_stopped_loading_event(session: &Option<String>, frame_id: &str) -> CdpEvent {
    CdpEvent {
        method: "Page.frameStoppedLoading".to_string(),
        params: json!({ "frameId": frame_id }),
        session_id: session.clone(),
    }
}

/// `Page.frameNavigated` notification with a Chrome-131-shaped frame payload.
pub fn frame_navigated_event(
    session: &Option<String>,
    frame_id: &str,
    loader_id: &str,
    url: &str,
    mime_type: &str,
) -> CdpEvent {
    let security_origin = url
        .split("://")
        .nth(1)
        .and_then(|rest| rest.split('/').next())
        .unwrap_or("")
        .to_string();
    CdpEvent {
        method: "Page.frameNavigated".to_string(),
        params: json!({
            "frame": {
                "id": frame_id,
                "loaderId": loader_id,
                "url": url,
                "domainAndRegistry": security_origin,
                "securityOrigin": format!("{}://{}", url.split("://").next().unwrap_or(""), security_origin),
                "mimeType": mime_type,
                "secureContextType": if url.starts_with("https://") { "Secure" } else { "InsecureScheme" },
                "crossOriginIsolatedContextType": "NotIsolated",
                "gatedAPIFeatures": [],
            },
        }),
        session_id: session.clone(),
    }
}

/// `Page.lifecycleEvent` notification (single event).
pub fn lifecycle_event(
    session: &Option<String>,
    frame_id: &str,
    loader_id: &str,
    name: &str,
) -> CdpEvent {
    CdpEvent {
        method: "Page.lifecycleEvent".to_string(),
        params: json!({
            "frameId": frame_id,
            "loaderId": loader_id,
            "name": name,
            "timestamp": now_timestamp(),
        }),
        session_id: session.clone(),
    }
}

/// `Page.navigatedWithinDocument` notification (same-document navigation).
pub fn navigated_within_document_event(session: &Option<String>, frame_id: &str, url: &str) -> CdpEvent {
    CdpEvent {
        method: "Page.navigatedWithinDocument".to_string(),
        params: json!({
            "frameId": frame_id,
            "url": url,
        }),
        session_id: session.clone(),
    }
}

/// Minimal single-page PDF 1.4 document (valid xref table).
pub fn build_pdf() -> Vec<u8> {
    let objects: Vec<String> = vec![
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_string(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 595 842] /Resources << /Font << /F1 5 0 R >> >> /Contents 4 0 R >>".to_string(),
        "BT /F1 12 Tf 72 770 Td (KYVELIX PDF) Tj ET".to_string(),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_string(),
    ];
    let mut out = Vec::new();
    out.extend_from_slice(b"%PDF-1.4\n");
    let mut offsets = Vec::new();
    for (i, obj) in objects.iter().enumerate() {
        offsets.push(out.len());
        out.extend_from_slice(format!("{} 0 obj\n{}\nendobj\n", i + 1, obj).as_bytes());
    }
    let xref_pos = out.len();
    out.extend_from_slice(format!("xref\n0 {}\n", objects.len() + 1).as_bytes());
    out.extend_from_slice(b"0000000000 65535 f \n");
    for off in &offsets {
        out.extend_from_slice(format!("{:010} 00000 n \n", off).as_bytes());
    }
    out.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref {}\n%%EOF\n",
            objects.len() + 1,
            xref_pos
        )
        .as_bytes(),
    );
    out
}

/// Minimal PNG encoder using zlib stored (uncompressed) blocks + Adler-32 + PNG CRC32.
/// Generates a solid-color PNG of the given dimensions.
fn encode_png(width: u32, height: u32, color: [u8; 3]) -> Vec<u8> {
    // PNG signature
    let mut png = vec![0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];

    // IHDR chunk
    let ihdr_data = {
        let mut data = Vec::new();
        data.extend_from_slice(&width.to_be_bytes());
        data.extend_from_slice(&height.to_be_bytes());
        data.push(8); // bit depth
        data.push(2); // color type: truecolor (RGB)
        data.push(0); // compression method
        data.push(0); // filter method
        data.push(0); // interlace method
        data
    };
    png.extend_from_slice(&encode_chunk(b"IHDR", &ihdr_data));

    // IDAT chunk (uncompressed zlib stored blocks)
    let idat_data = {
        let mut raw = Vec::new();
        // For each scanline: filter type 0 (none) + RGB pixels
        for _ in 0..height {
            raw.push(0); // filter type 0
            for _ in 0..width {
                raw.extend_from_slice(&color);
            }
        }
        // zlib wrapper: CMF=0x78 (deflate, 32K window), FLG=0x01 (no dict, level 1)
        // Stored blocks: each block has 5-byte header (00 + len + nlen) + data
        // We'll use a single stored block for simplicity (max 65535 bytes per block)
        let mut zlib = vec![0x78, 0x01]; // CMF, FLG
        let mut remaining = raw.len();
        let mut offset = 0;
        while remaining > 0 {
            let block_len = remaining.min(65535);
            let is_final = if remaining <= 65535 { 1 } else { 0 };
            zlib.push(is_final); // BFINAL + BTYPE (00 = stored)
            zlib.extend_from_slice(&(block_len as u16).to_le_bytes());
            zlib.extend_from_slice(&(!(block_len as u16)).to_le_bytes());
            zlib.extend_from_slice(&raw[offset..offset + block_len]);
            offset += block_len;
            remaining -= block_len;
        }
        // Adler-32 checksum
        let adler = adler32(&raw);
        zlib.extend_from_slice(&adler.to_be_bytes());
        zlib
    };
    png.extend_from_slice(&encode_chunk(b"IDAT", &idat_data));

    // IEND chunk
    png.extend_from_slice(&encode_chunk(b"IEND", &[]));

    png
}

/// Encode a PNG chunk: length (4 bytes) + type (4 bytes) + data + CRC32 (4 bytes).
fn encode_chunk(chunk_type: &[u8; 4], data: &[u8]) -> Vec<u8> {
    let mut chunk = Vec::new();
    chunk.extend_from_slice(&(data.len() as u32).to_be_bytes());
    chunk.extend_from_slice(chunk_type);
    chunk.extend_from_slice(data);
    let crc = crc32(chunk_type, data);
    chunk.extend_from_slice(&crc.to_be_bytes());
    chunk
}

/// CRC32 (IEEE 802.3 polynomial 0xEDB88320).
fn crc32(chunk_type: &[u8; 4], data: &[u8]) -> u32 {
    const POLY: u32 = 0xEDB88320;
    let mut crc = 0xFFFFFFFFu32;
    for &b in chunk_type {
        crc ^= b as u32;
        for _ in 0..8 {
            crc = if crc & 1 != 0 { (crc >> 1) ^ POLY } else { crc >> 1 };
        }
    }
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            crc = if crc & 1 != 0 { (crc >> 1) ^ POLY } else { crc >> 1 };
        }
    }
    crc ^ 0xFFFFFFFF
}

/// Adler-32 checksum.
fn adler32(data: &[u8]) -> u32 {
    const MOD: u32 = 65521;
    let mut a = 1u32;
    let mut b = 0u32;
    for &byte in data {
        a = (a + byte as u32) % MOD;
        b = (b + a) % MOD;
    }
    (b << 16) | a
}

/// Capture screenshot - returns base64-encoded PNG of the emulated viewport.
pub fn capture_screenshot(state: &PageState) -> String {
    let width = state.device_metrics.as_ref().map(|d| d.width).unwrap_or(800) as u32;
    let height = state.device_metrics.as_ref().map(|d| d.height).unwrap_or(600) as u32;
    // Solid gray color
    let png = encode_png(width, height, [128, 128, 128]);
    base64_encode(&png)
}

/// Base64 encoding (no external crate).
pub fn base64_encode(input: &[u8]) -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    let mut i = 0;
    while i + 2 < input.len() {
        let b1 = input[i];
        let b2 = input[i + 1];
        let b3 = input[i + 2];
        out.push(ALPHABET[(b1 >> 2) as usize] as char);
        out.push(ALPHABET[((b1 & 0x03) << 4 | b2 >> 4) as usize] as char);
        out.push(ALPHABET[((b2 & 0x0F) << 2 | b3 >> 6) as usize] as char);
        out.push(ALPHABET[(b3 & 0x3F) as usize] as char);
        i += 3;
    }
    let remaining = input.len() - i;
    if remaining == 1 {
        let b1 = input[i];
        out.push(ALPHABET[(b1 >> 2) as usize] as char);
        out.push(ALPHABET[((b1 & 0x03) << 4) as usize] as char);
        out.push('=');
        out.push('=');
    } else if remaining == 2 {
        let b1 = input[i];
        let b2 = input[i + 1];
        out.push(ALPHABET[(b1 >> 2) as usize] as char);
        out.push(ALPHABET[((b1 & 0x03) << 4 | b2 >> 4) as usize] as char);
        out.push(ALPHABET[((b2 & 0x0F) << 2) as usize] as char);
        out.push('=');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_state_default() {
        let state = PageState::new();
        assert_eq!(state.url, "about:blank");
        assert!(state.lifecycle_events_enabled); // Enabled by default like Chrome
        assert!(state.device_metrics.is_none());
    }

    #[test]
    fn page_navigate_updates_url() {
        let mut state = PageState::new();
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let resp = handle_page_method(&mut state, "Page.navigate", &json!({ "url": "http://example.com/" })).await.unwrap();
            assert_eq!(resp.result.unwrap(), json!({ "frameId": "frame_1", "loaderId": "loader_2" }));
            assert_eq!(state.url, "http://example.com/");
        });
    }

    #[test]
    fn page_get_navigation_history() {
        let mut state = PageState::new();
        let (frame_id, _) = state.init_frame_tree("http://example.com/".to_string());
        assert!(!frame_id.is_empty());
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let resp = handle_page_method(&mut state, "Page.getNavigationHistory", &json!({})).await.unwrap();
            let entries = resp.result.as_ref().unwrap().get("entries").and_then(|v| v.as_array()).unwrap();
            assert_eq!(entries.len(), 1);
            assert_eq!(entries[0]["url"], "http://example.com/");
        });
    }

    #[test]
    fn emulation_device_metrics() {
        let mut state = PageState::new();
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let resp = handle_page_method(&mut state, "Emulation.setDeviceMetricsOverride", &json!({
                "width": 1024,
                "height": 768,
                "deviceScaleFactor": 2.0,
                "mobile": true
            })).await.unwrap();
            assert_eq!(resp.result.unwrap(), json!({}));
            assert!(state.device_metrics.is_some());
            let dm = state.device_metrics.as_ref().unwrap();
            assert_eq!(dm.width, 1024);
            assert_eq!(dm.height, 768);
            assert_eq!(dm.device_scale_factor, 2.0);
            assert!(dm.mobile);
        });
    }

    #[test]
    fn emulation_clear_device_metrics() {
        let mut state = PageState::new();
        state.device_metrics = Some(DeviceMetrics { width: 800, height: 600, device_scale_factor: 1.0, mobile: false, screen_width: None, screen_height: None, position_x: None, position_y: None, dont_set_visible_size: None, scale: None });
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let resp = handle_page_method(&mut state, "Emulation.clearDeviceMetricsOverride", &json!({})).await.unwrap();
            assert_eq!(resp.result.unwrap(), json!({}));
            assert!(state.device_metrics.is_none());
        });
    }

    #[test]
    fn emulation_user_agent_override() {
        let mut state = PageState::new();
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let resp = handle_page_method(&mut state, "Emulation.setUserAgentOverride", &json!({ "userAgent": "CustomUA/1.0" })).await.unwrap();
            assert_eq!(resp.result.unwrap(), json!({}));
            assert_eq!(state.user_agent_override, Some("CustomUA/1.0".to_string()));
        });
    }

    #[test]
    fn emulation_timezone_override() {
        let mut state = PageState::new();
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let resp = handle_page_method(&mut state, "Emulation.setTimezoneOverride", &json!({ "timezoneId": "America/Los_Angeles" })).await.unwrap();
            assert_eq!(resp.result.unwrap(), json!({}));
            assert_eq!(state.timezone_id, Some("America/Los_Angeles".to_string()));
        });
    }

    #[test]
    fn emulation_locale_override() {
        let mut state = PageState::new();
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let resp = handle_page_method(&mut state, "Emulation.setLocaleOverride", &json!({ "locale": "de-DE" })).await.unwrap();
            assert_eq!(resp.result.unwrap(), json!({}));
            assert_eq!(state.locale_override, Some("de-DE".to_string()));
        });
    }

    #[test]
    fn emulation_geolocation_override() {
        let mut state = PageState::new();
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let resp = handle_page_method(&mut state, "Emulation.setGeolocationOverride", &json!({
                "latitude": 37.7749,
                "longitude": -122.4194,
                "accuracy": 100.0
            })).await.unwrap();
            assert_eq!(resp.result.unwrap(), json!({}));
            let geo = state.geolocation_override.as_ref().unwrap();
            assert_eq!(geo.latitude, 37.7749);
            assert_eq!(geo.longitude, -122.4194);
            assert_eq!(geo.accuracy, 100.0);
        });
    }

    #[test]
    fn emulation_clear_geolocation() {
        let mut state = PageState::new();
        state.geolocation_override = Some(Geolocation { latitude: 0.0, longitude: 0.0, accuracy: 0.0 });
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let resp = handle_page_method(&mut state, "Emulation.clearGeolocationOverride", &json!({})).await.unwrap();
            assert_eq!(resp.result.unwrap(), json!({}));
            assert!(state.geolocation_override.is_none());
        });
    }

    #[test]
    fn emulation_virtual_time_policy() {
        let mut state = PageState::new();
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let resp = handle_page_method(&mut state, "Emulation.setVirtualTimePolicy", &json!({
                "policy": "pause",
                "budget": 1000.0,
                "virtualTimeTicksBase": 12345.0
            })).await.unwrap();
            assert_eq!(resp.result.unwrap(), json!({ "virtualTimeTicksBase": 12345.0 }));
            let vtp = state.virtual_time_policy.as_ref().unwrap();
            assert_eq!(vtp.policy, "pause");
            assert_eq!(vtp.budget, Some(1000.0));
            assert_eq!(vtp.virtual_time_ticks_base, 12345.0);
        });
    }

    #[test]
    fn overlay_highlight_node() {
        let mut state = PageState::new();
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let resp = handle_page_method(&mut state, "Overlay.highlightNode", &json!({
                "nodeId": 42,
                "selector": "div.foo",
                "color": "rgba(255,0,0,0.5)"
            })).await.unwrap();
            assert_eq!(resp.result.unwrap(), json!({}));
        });
    }

    #[test]
    fn overlay_clear_highlight() {
        let mut state = PageState::new();
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let resp = handle_page_method(&mut state, "Overlay.clearHighlight", &json!({})).await.unwrap();
            assert_eq!(resp.result.unwrap(), json!({}));
        });
    }

    #[test]
    fn overlay_get_highlight_object_for_test() {
        let mut state = PageState::new();
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let resp = handle_page_method(&mut state, "Overlay.getHighlightObjectForTest", &json!({})).await.unwrap();
            assert_eq!(resp.result.unwrap(), json!({ "highlightConfig": {} }));
        });
    }

    #[test]
    fn headless_begin_frame() {
        let mut state = PageState::new();
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let resp = handle_page_method(&mut state, "HeadlessExperimental.beginFrame", &json!({})).await.unwrap();
            assert_eq!(resp.result.unwrap(), json!({}));
        });
    }

    #[test]
    fn lifecycle_events_generation() {
        let mut state = PageState::new();
        state.url = "http://example.com/".to_string();
        state.lifecycle_events_enabled = true;
        let events = lifecycle_events(&state, "target_1", "frame_1", "loader_1", "http://example.com/");
        assert_eq!(events.len(), 5); // frameNavigated + 4 lifecycle events
        assert_eq!(events[0].method, "Page.frameNavigated");
        assert_eq!(events[1].method, "Page.lifecycleEvent");
        assert_eq!(events[1].params["name"], "init");
        assert_eq!(events[2].params["name"], "DOMContentLoaded");
        assert_eq!(events[3].params["name"], "load");
        assert_eq!(events[4].params["name"], "networkIdle");
    }

    #[test]
    fn lifecycle_events_disabled() {
        let mut state = PageState::new();
        state.lifecycle_events_enabled = false;
        let events = lifecycle_events(&state, "target_1", "frame_1", "loader_1", "http://example.com/");
        assert!(events.is_empty());
    }

    #[test]
    fn png_encoder_basic() {
        let png = encode_png(10, 10, [255, 0, 0]);
        // Check PNG signature
        assert_eq!(&png[0..8], &[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A]);
        // Check IHDR chunk
        assert_eq!(&png[8..12], &[0, 0, 0, 13]); // length 13
        assert_eq!(&png[12..16], b"IHDR");
        // Check IEND chunk at end
        let iend_pos = png.len() - 12;
        assert_eq!(&png[iend_pos..iend_pos+4], &[0, 0, 0, 0]); // length 0
        assert_eq!(&png[iend_pos+4..iend_pos+8], b"IEND");
    }

    #[test]
    fn png_encoder_crc32() {
        // Test CRC32 with known values
        let crc = crc32(b"IHDR", &[0, 0, 0, 10, 0, 0, 0, 10, 8, 2, 0, 0, 0]);
        // Computed by our implementation
        assert_eq!(crc, 38820074);
    }

    #[test]
    fn adler32_test() {
        assert_eq!(adler32(b""), 1);
        assert_eq!(adler32(b"a"), 0x00620062);
        assert_eq!(adler32(b"abc"), 0x024D0127);
    }

    #[test]
    fn base64_encode_test() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foob"), "Zm9vYg==");
        assert_eq!(base64_encode(b"fooba"), "Zm9vYmE=");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn capture_screenshot_returns_base64() {
        let mut state = PageState::new();
        state.device_metrics = Some(DeviceMetrics { width: 100, height: 50, device_scale_factor: 1.0, mobile: false, screen_width: None, screen_height: None, position_x: None, position_y: None, dont_set_visible_size: None, scale: None });
        let b64 = capture_screenshot(&state);
        assert!(!b64.is_empty());
        // Verify it's valid base64 by decoding with our own function
        let decoded = base64_decode(&b64).unwrap();
        assert_eq!(&decoded[0..8], &[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A]);
    }

    /// Base64 decoding for test verification.
    fn base64_decode(input: &str) -> Option<Vec<u8>> {
        const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = Vec::new();
        let mut i = 0;
        let bytes = input.as_bytes();
        while i + 3 < bytes.len() {
            let c1 = bytes[i];
            let c2 = bytes[i + 1];
            let c3 = bytes[i + 2];
            let c4 = bytes[i + 3];
            if c1 == b'=' || c2 == b'=' || c3 == b'=' || c4 == b'=' {
                break;
            }
            let v1 = ALPHABET.iter().position(|&x| x == c1)?;
            let v2 = ALPHABET.iter().position(|&x| x == c2)?;
            let v3 = ALPHABET.iter().position(|&x| x == c3)?;
            let v4 = ALPHABET.iter().position(|&x| x == c4)?;
            out.push((v1 << 2 | v2 >> 4) as u8);
            out.push((v2 << 4 | v3 >> 2) as u8);
            out.push((v3 << 6 | v4) as u8);
            i += 4;
        }
        Some(out)
    }
}