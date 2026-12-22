pub mod browser;
pub mod context;
pub mod tab;
pub mod frame;
pub mod navigation;
pub mod session_history;
pub mod scheduler;
pub mod timer_wheel;
pub mod event_bus;
pub mod throttle;
pub mod coldpool;
pub mod crash;
pub mod renderer;
pub mod proxy;
#[cfg(test)]
mod w465a_bench;
// KYVELIX-W302A: sync accessors over tokio locks without the
// `block_on` coop-budget livelock (see the module docs).
mod sync_read;

pub mod security {
    pub mod origin;
    pub mod sop;
    pub mod csp;
    pub mod cors;
    pub mod sandbox;
    pub mod coop_coep;
}

pub mod policy {
    pub mod referrer;
    pub mod permissions;
    pub mod mixed;
}

pub use browser::{Browser, BrowserImpl, BrowserVersion, ContextOpts, BrowserError, BrowserEvent, DownloadBehavior};
pub use context::{BrowserCtx, BrowserContextImpl, ContextId};
pub use tab::{Tab, TabImpl, TabId, TabOpts, TabSnapshot, TabEvent, NavOpts};
pub use frame::{Frame, FrameImpl, FrameId, EvalOpts, EvalFuture, CallArg, WorldId, SetContentOpts};
pub use navigation::{Navigation, NavigationImpl, NavigationState, NavError, NavFuture};
pub use scheduler::{Scheduler, SchedulerImpl, TaskPriority, JsTask, JsOutcome};
pub use timer_wheel::{TimerWheel, TimerWheelImpl, TimerHandle};
pub use event_bus::{EventBus, Topic, Subscription, Filter, BrowserEvent as CoreBrowserEvent, TabEvent as CoreTabEvent};
pub use throttle::{ThrottlePolicy, ThrottleTier};
pub use coldpool::{ColdPool, ColdPoolImpl};
pub use crash::{CrashHandler, CrashInfo, ForensicsRing};

pub use security::origin::{Origin, Site, OpaqueOrigin};
pub use security::sop::{SameOriginPolicy, SameOriginError};
pub use security::csp::{CspPolicy, CspDirective, CspViolation};
pub use security::cors::{CorsEngine, CorsError};
pub use security::sandbox::{SandboxFlags, SandboxViolation};
pub use security::coop_coep::{CoopCoep, CrossOriginIsolation, CoopValue, CoepValue};

pub use policy::referrer::{ReferrerPolicy, Referrer};
pub use policy::permissions::{PermissionsPolicy, PermissionState, PermissionFlags};
pub use policy::mixed::{MixedContent, MixedContentClassification};

pub use renderer::{Renderer, RendererImpl, VirtualClock, DamageSet, LayoutStats, GeometryQuery, GeometryResult, Point, Rect, ImgFmt, Viewport, RendererError};
pub use proxy::{ProxyChain, ProxyServer, ProxyType, ProxyConfig, ProxyMode};