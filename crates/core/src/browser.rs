use std::sync::Arc;
use std::collections::HashMap;
use async_trait::async_trait;
use thiserror::Error;
use tokio::sync::RwLock;
use tracing::info;
use ulid::Ulid;

use crate::context::{BrowserContextImpl, ContextId};
use crate::tab::TabId;
use crate::scheduler::Scheduler;
use crate::event_bus::EventBus;
use crate::coldpool::ColdPoolImpl;
// use net::context::NetworkContext;
// use fp::Persona;

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct BrowserVersion {
    pub product: String,
    pub protocol_version: String,
    pub user_agent: String,
    pub js_version: String,
    pub webkit_version: String,
}

impl Default for BrowserVersion {
    fn default() -> Self {
        // Pinned to Chrome-for-Testing bundled with Playwright 1.49.x (readme.md PART 0).
        //
        // KYVELIX-WKA42: `user_agent` is the **reduced** UA Chrome 131 actually
        // sends and exposes. `/json/version`'s `User-Agent` and
        // `Browser.getVersion().userAgent` are built from this field, so it must
        // match `fp`'s persona UA (`Chrome/131.0.0.0`, WKA33) and the wire /
        // `navigator.userAgent` — otherwise CDP discovery advertised the full
        // build version that no other surface carried (WKA33 residual, fixed
        // here). `product` stays the FULL build version: measured Chrome 131
        // returns `"Browser": "Chrome/131.0.6778.204"`, and the full version is
        // otherwise exposed only through UA-CH high-entropy values
        // (`fp::persona::UaClientHints::full_version`).
        Self {
            product: "Chrome/131.0.6778.33".to_string(),
            protocol_version: "1.3".to_string(),
            user_agent: "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36".to_string(),
            js_version: "13.1.201".to_string(),
            webkit_version: "537.36".to_string(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ContextOpts {
    pub proxy: Option<crate::proxy::ProxyChain>,
    pub persona: Option<PersonaId>,
    pub storage_dir: Option<std::path::PathBuf>,
    pub offline: bool,
    pub java_script_enabled: bool,
    pub accept_insecure_certs: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct PersonaId(pub Ulid);

impl PersonaId {
    pub fn new() -> Self {
        Self(Ulid::new())
    }
}

impl Default for PersonaId {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Error)]
pub enum BrowserError {
    #[error("No such context: {0:?}")]
    NoSuchContext(ContextId),
    #[error("Context creation failed: {0}")]
    ContextCreationFailed(String),
    #[error("Invalid proxy configuration: {0}")]
    InvalidProxy(String),
    #[error("Persona not found: {0:?}")]
    PersonaNotFound(PersonaId),
    #[error("Storage error: {0}")]
    StorageError(String),
    #[error("Internal error: {0}")]
    Internal(String),
}

impl From<crate::tab::CoreError> for BrowserError {
    fn from(e: crate::tab::CoreError) -> Self {
        BrowserError::Internal(e.to_string())
    }
}

#[derive(Debug, Clone)]
pub enum BrowserEvent {
    ContextCreated(ContextId),
    ContextDestroyed(ContextId),
    TargetCreated(TabId),
    TargetDestroyed(TabId),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DownloadBehavior {
    Allow,
    AllowAndName,
    Deny,
}

pub type ShutdownFuture = std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), BrowserError>> + Send>>;

#[async_trait]
pub trait Browser: Send + Sync {
    fn version(&self) -> &BrowserVersion;
    async fn create_context(&self, opts: ContextOpts) -> Result<ContextId, BrowserError>;
    async fn dispose_context(&self, id: ContextId) -> Result<(), BrowserError>;
    fn contexts(&self) -> Vec<ContextId>;
    fn close(self: Arc<Self>) -> ShutdownFuture;
    async fn set_download_behavior(&self, ctx: ContextId, b: DownloadBehavior) -> Result<(), BrowserError>;
    fn events(&self) -> tokio::sync::broadcast::Receiver<BrowserEvent>;
}

pub struct BrowserImpl {
    version: BrowserVersion,
    contexts: Arc<RwLock<HashMap<ContextId, Arc<BrowserContextImpl>>>>,
    scheduler: Arc<Scheduler>,
    event_bus: Arc<EventBus>,
    cold_pool: Arc<ColdPoolImpl>,
    event_tx: tokio::sync::broadcast::Sender<BrowserEvent>,
}

impl BrowserImpl {
    pub fn new(
        scheduler: Arc<Scheduler>,
        event_bus: Arc<EventBus>,
        cold_pool_size: usize,
    ) -> Result<Self, BrowserError> {
        let cold_pool = Arc::new(ColdPoolImpl::new(cold_pool_size).map_err(|e| BrowserError::Internal(e.to_string()))?);
        let (event_tx, _) = tokio::sync::broadcast::channel(64);

        Ok(Self {
            version: BrowserVersion::default(),
            contexts: Arc::new(RwLock::new(HashMap::new())),
            scheduler,
            event_bus,
            cold_pool,
            event_tx,
        })
    }

    pub fn cold_pool(&self) -> Arc<ColdPoolImpl> {
        self.cold_pool.clone()
    }
}

#[async_trait]
impl Browser for BrowserImpl {
    fn version(&self) -> &BrowserVersion {
        &self.version
    }

    async fn create_context(&self, opts: ContextOpts) -> Result<ContextId, BrowserError> {
        let id = ContextId::new();
        let ctx = BrowserContextImpl::new(
            id,
            opts,
            self.scheduler.clone(),
            self.event_bus.clone(),
            self.cold_pool.clone(),
        ).await?;

        self.contexts.write().await.insert(id, Arc::new(ctx));
        let _ = self.event_tx.send(BrowserEvent::ContextCreated(id));
        Ok(id)
    }

    async fn dispose_context(&self, id: ContextId) -> Result<(), BrowserError> {
        if self.contexts.write().await.remove(&id).is_some() {
            let _ = self.event_tx.send(BrowserEvent::ContextDestroyed(id));
            Ok(())
        } else {
            Err(BrowserError::NoSuchContext(id))
        }
    }

    fn contexts(&self) -> Vec<ContextId> {
        crate::sync_read::read(&self.contexts).keys().copied().collect()
    }

    fn close(self: Arc<Self>) -> ShutdownFuture {
        Box::pin(async move {
            info!("Browser shutting down");
            let contexts = self.contexts.read().await.keys().cloned().collect::<Vec<_>>();
            for id in contexts {
                let _ = self.dispose_context(id).await;
            }
            info!("All contexts disposed");
            Ok(())
        })
    }

    async fn set_download_behavior(&self, _ctx: ContextId, _b: DownloadBehavior) -> Result<(), BrowserError> {
        Ok(())
    }

    fn events(&self) -> tokio::sync::broadcast::Receiver<BrowserEvent> {
        self.event_tx.subscribe()
    }
}