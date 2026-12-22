use std::sync::{Arc, OnceLock};
use async_trait::async_trait;
use smallvec::SmallVec;
use thiserror::Error;
use tokio::sync::RwLock;
use ulid::Ulid;

use crate::frame::{Frame, FrameImpl, FrameId};
use crate::scheduler::Scheduler;
use crate::event_bus::EventBus;
use crate::navigation::{Navigation, NavigationImpl, NavError, NavFuture};
use crate::session_history::SessionHistory;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct TabId(pub Ulid);

impl TabId {
    pub fn new() -> Self {
        Self(Ulid::new())
    }
}

impl Default for TabId {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone, Default)]
pub struct TabOpts {
    pub url: Option<String>,
    pub background: bool,
    pub enable_begin_frame_control: bool,
}

#[derive(Debug, Clone)]
pub struct TabSnapshot {
    pub tab_id: TabId,
    pub frame_tree: Vec<FrameSnapshot>,
    pub session_history: Vec<String>,
    pub timestamp: std::time::SystemTime,
}

#[derive(Debug, Clone)]
pub struct FrameSnapshot {
    pub frame_id: FrameId,
    pub url: String,
    pub document_state: String,
}

#[derive(Debug, Clone)]
pub enum TabEvent {
    Created(TabId),
    Destroyed(TabId),
    Navigated(TabId, String),
    DomContentLoaded(TabId),
    LoadEventFired(TabId),
    ConsoleMessage(TabId, String),
    JavaScriptDialogOpening(TabId, String),
    Crashed(TabId),
}

#[async_trait]
pub trait Tab: Send + Sync {
    fn id(&self) -> TabId;
    fn main_frame(&self) -> Arc<dyn Frame>;
    fn frames(&self) -> Vec<FrameId>;
    fn navigate(&self, url: url::Url, opts: NavOpts) -> NavFuture;
    fn reload(&self, ignore_cache: bool) -> NavFuture;
    fn stop_loading(&self);
    fn activate(&self);
    fn deactivate(&self);
    async fn suspend(&self) -> Result<TabSnapshot, CoreError>;
    async fn resume(&self, snap: TabSnapshot) -> Result<TabId, CoreError>;
    async fn close(self: Arc<Self>) -> Result<(), CoreError>;
    async fn crash_recover(&self) -> Result<TabId, CoreError>;
    fn renderer(&self) -> Arc<dyn crate::Renderer>;
    fn events(&self) -> tokio::sync::broadcast::Receiver<TabEvent>;
}

#[derive(Debug, Clone, Default)]
pub struct NavOpts {
    pub referrer: Option<String>,
    pub frame_id: Option<FrameId>,
    pub transition_type: Option<String>,
}

#[derive(Debug, Error)]
pub enum CoreError {
    #[error("Tab creation failed: {0}")]
    TabCreationFailed(String),
    #[error("Network error: {0}")]
    NetworkError(String),
    #[error("Internal error: {0}")]
    Internal(String),
}

impl From<js_types::JsError> for CoreError {
    fn from(e: js_types::JsError) -> Self {
        CoreError::Internal(e.to_string())
    }
}

impl From<crate::renderer::RendererError> for CoreError {
    fn from(e: crate::renderer::RendererError) -> Self {
        CoreError::Internal(e.to_string())
    }
}

impl From<NavError> for CoreError {
    fn from(e: NavError) -> Self {
        CoreError::NetworkError(e.to_string())
    }
}

pub struct TabImpl {
    id: TabId,
    // KYVELIX-W379A: per-tab setup/teardown used to allocate ~10 heap objects
    // (event ring, Url, renderer, navigation, 3x SessionHistory Arcs, frames
    // HashMap + its outer Arc, plus the Arc<dyn Tab> itself). The fields below
    // keep only what a newly created tab actually needs:
    //  * `frames` is an inline single-entry `SmallVec` (no outer Arc, no hash
    //    table) — a tab has its main frame until subframes are added;
    //  * navigation, renderer and the per-tab broadcast channel are created
    //    lazily on first use (`OnceLock`), so a scraping tab that never
    //    subscribes / renders pays nothing for them;
    //  * `session_history` is held by value (its inner Arcs are gone).
    // Declaration order is also drop order: the main frame is dropped last so
    // `frames`/`navigation` releases are refcount-only until then.
    frames: RwLock<SmallVec<[(FrameId, Arc<FrameImpl>); 1]>>,
    #[allow(dead_code)]
    scheduler: Arc<Scheduler>,
    #[allow(dead_code)]
    event_bus: Arc<EventBus>,
    navigation: OnceLock<Arc<NavigationImpl>>,
    #[allow(dead_code)]
    session_history: SessionHistory,
    renderer: OnceLock<Arc<dyn crate::Renderer>>,
    event_tx: OnceLock<tokio::sync::broadcast::Sender<TabEvent>>,
    main_frame: Arc<FrameImpl>,
    throttle_tier: std::sync::atomic::AtomicU8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThrottleTier {
    Foreground,
    Background,
    Hidden,
    Frozen,
}

impl TabImpl {
    pub async fn new(
        id: TabId,
        opts: TabOpts,
        scheduler: Arc<Scheduler>,
        event_bus: Arc<EventBus>,
    ) -> Result<Self, CoreError> {
        let main_frame = Arc::new(FrameImpl::new(
            FrameId::new(),
            None,
            scheduler.clone(),
            event_bus.clone(),
        )?);

        let mut frames: SmallVec<[(FrameId, Arc<FrameImpl>); 1]> = SmallVec::new();
        frames.push((main_frame.id(), main_frame.clone()));

        let tab = Self {
            id,
            frames: RwLock::new(frames),
            scheduler,
            event_bus,
            navigation: OnceLock::new(),
            session_history: SessionHistory::new(),
            renderer: OnceLock::new(),
            event_tx: OnceLock::new(),
            main_frame,
            throttle_tier: std::sync::atomic::AtomicU8::new(ThrottleTier::Foreground as u8),
        };

        if let Some(url) = opts.url {
            let parsed = url::Url::parse(&url).map_err(|e| CoreError::TabCreationFailed(e.to_string()))?;
            tab.navigate(parsed, NavOpts::default()).await?;
        }

        // No subscriber can exist yet (the tab is not visible until the
        // caller receives it), and `broadcast::send` with zero receivers
        // stores nothing — so with the channel still lazy this is a no-op,
        // exactly as before.
        tab.send_event(TabEvent::Created(id));
        Ok(tab)
    }

    /// Lazily create the tab's broadcast channel. The channel (64-slot ring)
    /// is only allocated once someone actually subscribes via `Tab::events()`;
    /// `send_event` is a no-op until then, matching `broadcast::send`'s
    /// zero-receiver behaviour (KYVELIX-W379A).
    fn send_event(&self, event: TabEvent) {
        if let Some(tx) = self.event_tx.get() {
            let _ = tx.send(event);
        }
    }

    /// Lazily create the navigation state machine on first use.
    fn navigation(&self) -> Arc<NavigationImpl> {
        self.navigation
            .get_or_init(|| {
                Arc::new(NavigationImpl::new(
                    self.main_frame.clone(),
                    self.scheduler.clone(),
                ))
            })
            .clone()
    }

    // KYVELIX-W530A: removed the dead `run_worker_loop` method. It was an
    // infinite 100 ms sleep loop with zero callers anywhere in the workspace
    // (no worker state to wait on, no notify source), so it only existed as
    // dead code / a latent busy-wakeup trap. No behavior change.
}

#[async_trait]
impl Tab for TabImpl {
    fn id(&self) -> TabId {
        self.id
    }

    fn main_frame(&self) -> Arc<dyn Frame> {
        self.main_frame.clone()
    }

    fn frames(&self) -> Vec<FrameId> {
        crate::sync_read::read(&self.frames)
            .iter()
            .map(|(id, _)| *id)
            .collect()
    }

    fn navigate(&self, url: url::Url, opts: NavOpts) -> NavFuture {
        let navigation = self.navigation();
        Box::pin(async move {
            navigation.navigate(url, opts).await
        })
    }

    fn reload(&self, ignore_cache: bool) -> NavFuture {
        let navigation = self.navigation();
        Box::pin(async move {
            navigation.reload(ignore_cache).await
        })
    }

    fn stop_loading(&self) {
        self.navigation().stop();
    }

    fn activate(&self) {
        self.throttle_tier.store(ThrottleTier::Foreground as u8, std::sync::atomic::Ordering::SeqCst);
    }

    fn deactivate(&self) {
        self.throttle_tier.store(ThrottleTier::Background as u8, std::sync::atomic::Ordering::SeqCst);
    }

    async fn suspend(&self) -> Result<TabSnapshot, CoreError> {
        Ok(TabSnapshot {
            tab_id: self.id,
            frame_tree: vec![],
            session_history: vec![],
            timestamp: std::time::SystemTime::now(),
        })
    }

    async fn resume(&self, _snap: TabSnapshot) -> Result<TabId, CoreError> {
        Err(CoreError::TabCreationFailed("Resume not implemented".to_string()))
    }

    async fn close(self: Arc<Self>) -> Result<(), CoreError> {
        self.send_event(TabEvent::Destroyed(self.id));
        Ok(())
    }

    async fn crash_recover(&self) -> Result<TabId, CoreError> {
        Err(CoreError::TabCreationFailed("Crash recovery not implemented".to_string()))
    }

    fn renderer(&self) -> Arc<dyn crate::Renderer> {
        self.renderer
            .get_or_init(|| {
                let r: Arc<dyn crate::Renderer> = Arc::new(
                    crate::renderer::RendererImpl::new(self.scheduler.clone())
                        .expect("RendererImpl::new is infallible"),
                );
                r
            })
            .clone()
    }

    fn events(&self) -> tokio::sync::broadcast::Receiver<TabEvent> {
        self.event_tx
            .get_or_init(|| tokio::sync::broadcast::channel(64).0)
            .subscribe()
    }
}