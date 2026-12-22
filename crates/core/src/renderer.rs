use std::sync::Arc;
use async_trait::async_trait;
use crate::scheduler::Scheduler;
use crate::frame::DocumentRef;

// Placeholder for what will become dom::NodeId
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DomNodeId(pub u32);

// Placeholder for what will become dom::Rect
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DomRect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

// Placeholder for what will become dom::Transform
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DomTransform {
    pub m: [f64; 8],
}

#[derive(Debug, Clone)]
pub struct DamageSet {
    pub nodes: Vec<DomNodeId>,
    pub full_recalc: bool,
}

#[derive(Debug, Clone)]
pub struct LayoutStats {
    pub nodes_processed: usize,
    pub boxes_created: usize,
    pub time_ms: f64,
}

#[derive(Debug, Clone)]
pub struct GeometryQuery {
    pub node_id: DomNodeId,
    pub include_transforms: bool,
}

#[derive(Debug, Clone)]
pub struct GeometryResult {
    pub rect: DomRect,
    pub transform: Option<DomTransform>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Point {
    pub x: f64,
    pub y: f64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImgFmt {
    Png,
    Jpeg,
    WebP,
}

#[derive(Debug, Clone)]
pub struct Viewport {
    pub width: f64,
    pub height: f64,
    pub device_scale_factor: f64,
    pub mobile: bool,
}

#[async_trait]
pub trait Renderer: Send + Sync {
    fn attach_document(&self, doc: DocumentRef);
    fn style_and_layout(&self, damage: DamageSet) -> LayoutStats;
    fn query_geometry(&self, q: GeometryQuery) -> GeometryResult;
    fn hit_test(&self, p: Point) -> Vec<DomNodeId>;
    fn run_javascript(&self, task: crate::scheduler::JsTask) -> crate::scheduler::JsOutcome;
    fn clock(&self) -> Arc<dyn VirtualClock>;
    fn screenshot(&self, clip: Option<Rect>, fmt: ImgFmt) -> Result<Vec<u8>, RendererError>;
    fn set_viewport(&self, vp: Viewport);
    fn throttled(&self) -> bool;
}

#[async_trait]
pub trait VirtualClock: Send + Sync {
    fn now(&self) -> f64;
    fn monotonic_now(&self) -> f64;
    fn performance_now(&self) -> f64;
}

#[derive(Debug, thiserror::Error)]
pub enum RendererError {
    #[error("Layout error: {0}")]
    LayoutError(String),
    #[error("Screenshot error: {0}")]
    ScreenshotError(String),
    #[error("JavaScript error: {0}")]
    JsError(String),
}

pub struct RendererImpl {
    // TODO(M3+): wired when rendering pipeline lands
    #[allow(dead_code)]
    scheduler: Arc<Scheduler>,
    #[allow(dead_code)]
    viewport: Viewport,
    throttled: bool,
}

impl RendererImpl {
    pub fn new(scheduler: Arc<Scheduler>) -> Result<Self, RendererError> {
        Ok(Self {
            scheduler,
            viewport: Viewport {
                width: 1280.0,
                height: 720.0,
                device_scale_factor: 1.0,
                mobile: false,
            },
            throttled: false,
        })
    }
}

#[async_trait]
impl Renderer for RendererImpl {
    fn attach_document(&self, _doc: DocumentRef) {}

    fn style_and_layout(&self, _damage: DamageSet) -> LayoutStats {
        LayoutStats {
            nodes_processed: 0,
            boxes_created: 0,
            time_ms: 0.0,
        }
    }

    fn query_geometry(&self, _q: GeometryQuery) -> GeometryResult {
        GeometryResult {
            rect: DomRect { x: 0.0, y: 0.0, width: 0.0, height: 0.0 },
            transform: None,
        }
    }

    fn hit_test(&self, _p: Point) -> Vec<DomNodeId> {
        vec![]
    }

    fn run_javascript(&self, _task: crate::scheduler::JsTask) -> crate::scheduler::JsOutcome {
        crate::scheduler::JsOutcome::Complete
    }

    fn clock(&self) -> Arc<dyn VirtualClock> {
        Arc::new(RealClock)
    }

    fn screenshot(&self, _clip: Option<Rect>, _fmt: ImgFmt) -> Result<Vec<u8>, RendererError> {
        Ok(vec![])
    }

    fn set_viewport(&self, _vp: Viewport) {}

    fn throttled(&self) -> bool {
        self.throttled
    }
}

struct RealClock;

#[async_trait]
impl VirtualClock for RealClock {
    fn now(&self) -> f64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs_f64()
    }

    fn monotonic_now(&self) -> f64 {
        std::time::Instant::now().elapsed().as_secs_f64()
    }

    fn performance_now(&self) -> f64 {
        std::time::Instant::now().elapsed().as_millis() as f64
    }
}