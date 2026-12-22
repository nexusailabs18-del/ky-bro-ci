use std::sync::{Arc, OnceLock};
use async_trait::async_trait;
use ulid::Ulid;
use url::Url;

use crate::scheduler::Scheduler;
use crate::event_bus::EventBus;
use js_types::{JsValueHandle, JsError};

// ---------------------------------------------------------------------------
// Placeholder types for types that will live in other crates (cdp, dom)
// These will be replaced with real types during integration (Phase M2+)
// ---------------------------------------------------------------------------

/// Placeholder for CDP session handle — will be replaced by cdp::CdpSession
pub struct CdpSessionPlaceholder;

/// Placeholder for CDP RemoteId — will be replaced by cdp::RemoteId
#[derive(Debug, Clone)]
pub struct RemoteId(pub String);

/// Placeholder for DOM Document reference — will be replaced by dom::DocumentRef
#[derive(Debug, Clone)]
pub struct DocumentRef;

/// Placeholder for DOM NodeId — will be replaced by dom::NodeId
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct NodeId(pub u32);

// ---------------------------------------------------------------------------
// Core types
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct FrameId(pub Ulid);

impl FrameId {
    pub fn new() -> Self {
        Self(Ulid::new())
    }
}

impl Default for FrameId {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone, Default)]
pub struct EvalOpts {
    pub return_by_value: bool,
    pub await_promise: bool,
    pub repl_mode: bool,
    pub timeout: Option<std::time::Duration>,
    pub throw_on_side_effect: bool,
    pub unique_context_id: bool,
    pub context_id: Option<u64>,
    pub silent: bool,
    pub user_gesture: bool,
    pub object_group: Option<String>,
}

#[derive(Debug, Clone)]
pub struct CallArg {
    pub value: Option<serde_json::Value>,
    pub object_id: Option<String>,
    pub unserializable_value: Option<String>,
}

pub type EvalFuture = std::pin::Pin<Box<dyn std::future::Future<Output = Result<Box<dyn JsValueHandle>, JsError>> + Send>>;

#[derive(Debug, Clone, Default)]
pub struct SetContentOpts {
    pub wait_for_load: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct WorldId(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct ScriptId(pub u64);

#[async_trait]
pub trait Frame: Send + Sync {
    fn id(&self) -> FrameId;
    fn url(&self) -> Url;
    fn document(&self) -> Option<DocumentRef>;
    async fn evaluate(&self, src: &str, opts: EvalOpts) -> Result<Box<dyn JsValueHandle>, JsError>;
    async fn call_function(&self, decl: &str, args: Vec<CallArg>, obj: Option<RemoteId>) -> Result<Box<dyn JsValueHandle>, JsError>;
    fn create_isolated_world(&self, name: &str, grant_universal: bool) -> Result<WorldId, JsError>;
    fn add_init_script(&self, source: &str) -> Result<ScriptId, JsError>;
    async fn set_content(&self, html: &str, opts: SetContentOpts) -> Result<(), JsError>;
    async fn content(&self) -> Result<String, JsError>;
    fn owner_node(&self) -> Option<NodeId>;
}

pub struct FrameImpl {
    id: FrameId,
    // KYVELIX-W379A: `Url::parse("about:blank")` was ~520 ns per frame (the
    // single largest create cost in the tab cycle). The default URL is
    // produced lazily on the first `url()` call; until navigation touches it,
    // a blank tab pays nothing.
    url: OnceLock<Url>,
    // TODO(M3+): wired when frame tree / scripts / worlds land
    #[allow(dead_code)]
    parent: Option<FrameId>,
    #[allow(dead_code)]
    scheduler: Arc<Scheduler>,
    #[allow(dead_code)]
    event_bus: Arc<EventBus>,
    document: Option<DocumentRef>,
    #[allow(dead_code)]
    init_scripts: Vec<String>,
    #[allow(dead_code)]
    isolated_worlds: Vec<WorldId>,
}

impl FrameImpl {
    pub fn new(
        id: FrameId,
        parent: Option<FrameId>,
        scheduler: Arc<Scheduler>,
        event_bus: Arc<EventBus>,
    ) -> Result<Self, JsError> {
        Ok(Self {
            id,
            url: OnceLock::new(),
            parent,
            scheduler,
            event_bus,
            document: None,
            init_scripts: Vec::new(),
            isolated_worlds: Vec::new(),
        })
    }
}

#[async_trait]
impl Frame for FrameImpl {
    fn id(&self) -> FrameId {
        self.id
    }

    fn url(&self) -> Url {
        self.url
            .get_or_init(|| Url::parse("about:blank").expect("about:blank is a valid URL"))
            .clone()
    }

    fn document(&self) -> Option<DocumentRef> {
        self.document.clone()
    }

    async fn evaluate(&self, _src: &str, _opts: EvalOpts) -> Result<Box<dyn JsValueHandle>, JsError> {
        Err(JsError::Engine("Not implemented".to_string()))
    }

    async fn call_function(&self, _decl: &str, _args: Vec<CallArg>, _obj: Option<RemoteId>) -> Result<Box<dyn JsValueHandle>, JsError> {
        Err(JsError::Engine("Not implemented".to_string()))
    }

    fn create_isolated_world(&self, _name: &str, _grant_universal: bool) -> Result<WorldId, JsError> {
        Err(JsError::Engine("Not implemented".to_string()))
    }

    fn add_init_script(&self, _source: &str) -> Result<ScriptId, JsError> {
        Err(JsError::Engine("Not implemented".to_string()))
    }

    async fn set_content(&self, _html: &str, _opts: SetContentOpts) -> Result<(), JsError> {
        Err(JsError::Engine("Not implemented".to_string()))
    }

    async fn content(&self) -> Result<String, JsError> {
        Err(JsError::Engine("Not implemented".to_string()))
    }

    fn owner_node(&self) -> Option<NodeId> {
        None
    }
}