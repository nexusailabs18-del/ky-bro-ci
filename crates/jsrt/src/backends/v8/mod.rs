//! V8 backend **skeleton** — feature-gated behind `backend-v8`.
//!
//! KYVELIX-W255A. This module deliberately does **not** link the real `v8`
//! crate (heavy build: a prebuilt static lib plus a C++ shim, pulled over
//! the network at build time). Instead it compiles a skeleton that:
//!
//! 1. constructs cleanly (`V8Engine::new()` succeeds — the feature is on),
//! 2. reports **not initialized** (`is_initialized() == false` — the native
//!    V8 platform cannot start without the crate),
//! 3. fails every runtime request with a clear [`JsError::Engine`] instead
//!    of panicking or silently misbehaving, and
//! 4. plugs into the selector's availability gate
//!    ([`crate::selector::BackendSelector::available`], W251A) so every
//!    automatic V8 override (WASM-heavy origins, WASM code detection,
//!    `--backend-map` rules, QuickJS→V8 runtime fallback) falls back to
//!    QuickJS with a one-time warning, and an explicit `force_backend`
//!    still hands out a working QuickJS engine rather than panicking.
//!
//! ## What lands when the real backend arrives
//!
//! The previous (never-compiled) real implementation — isolate thread,
//! command channel, `v8::Global<v8::Context>` map, value conversion — is
//! archived outside the repo at
//! `/mnt/sharedata/tmp/opencode/w255a/v8-real-impl-20261206.rs`
//! (sha256 `2c04a4b32…4135`). Landing it is a three-step move:
//!
//! 1. `Cargo.toml`: `backend-v8 = ["dep:v8"]` (the `[dependencies.v8]`
//!    block is already declared and pinned at 152; it is dormant now).
//! 2. `V8Engine::new()` runs the process-global platform init
//!    (`V8::initialize_platform` + `V8::initialize`, exactly once) and
//!    stores `initialized = true` on success — the selector gate then
//!    reports V8 available with **no selector change**.
//! 3. `new_runtime` spawns the isolate thread from the archived file.
//!
//! The capability table (`supports`) and the engine-agnostic event loop /
//! Web-API registry below are already the real ones, so they carry over
//! unchanged.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::engine::{
    EngineFeature, InstallMode, JsContextHandle, JsEngine, JsError, JsEventLoop, JsRuntimeHandle,
    PreludeBytecode, RuntimeOptions, TimerHandle, WebApiRegistry,
};

/// The one message every unavailable-path failure carries.
///
/// Kept as a `const` so the engine, the selector warnings and the tests all
/// quote the same string.
pub const V8_UNAVAILABLE: &str = "v8 backend scaffolded but not initialized: the native V8 platform is not \
     linked in this build (feature 'backend-v8' compiles the skeleton only; the real `v8` crate is not pulled yet)";

/// V8 engine implementation (skeleton).
///
/// Constructs whenever the `backend-v8` feature is compiled in, but the
/// native V8 platform is never initialized in this build — see the module
/// docs. The selector's availability gate reads [`Self::is_initialized`];
/// everything else fails cleanly through [`V8_UNAVAILABLE`].
#[derive(Debug, Default)]
pub struct V8Engine {
    /// Native V8 platform readiness. Always `false` in the skeleton: the
    /// `v8` crate is not linked, so `V8::initialize()` cannot run. The real
    /// backend sets this to `true` after a successful process-global
    /// platform init.
    initialized: bool,
}

impl V8Engine {
    /// Create a new V8 engine.
    ///
    /// Succeeds in the skeleton (the feature is compiled in); the engine
    /// then reports `is_initialized() == false` and refuses to create
    /// runtimes. The real backend keeps this signature and initializes the
    /// native platform here.
    pub fn new() -> Result<Self, JsError> {
        Ok(Self { initialized: false })
    }

    /// Is the native V8 platform initialized in this process?
    ///
    /// This is the selector's availability signal (W251A gate): `false`
    /// means every automatic V8 selection falls back to QuickJS.
    pub fn is_initialized(&self) -> bool {
        self.initialized
    }

    /// The human-readable reason the backend is unavailable (for logs and
    /// error messages).
    pub fn unavailable_reason() -> &'static str {
        V8_UNAVAILABLE
    }
}

impl JsEngine for V8Engine {
    fn name(&self) -> &'static str {
        "v8"
    }

    fn new_runtime(&self, _options: RuntimeOptions) -> Result<Box<dyn JsRuntimeHandle>, JsError> {
        // No native platform → no isolate. Clean, typed failure: callers
        // (and the selector's `engine_for`) fall back to QuickJS.
        Err(JsError::Engine(V8_UNAVAILABLE.to_string()))
    }

    /// The real V8 capability table — unchanged from the archived
    /// implementation, so the gate and any capability reporting stay
    /// honest about what V8 will support once it lands.
    fn supports(&self, feature: EngineFeature) -> bool {
        match feature {
            EngineFeature::Wasm => true,
            EngineFeature::NodeApi => false,
            EngineFeature::Inspector => true,
            EngineFeature::SharedArrayBuffer => true,
            EngineFeature::BigInt => true,
            EngineFeature::TopLevelAwait => true,
        }
    }

    fn create_event_loop(&self) -> Box<dyn JsEventLoop> {
        Box::new(V8EventLoop::new())
    }

    fn create_web_api_registry(&self) -> Box<dyn WebApiRegistry> {
        Box::new(V8WebApiRegistry::new())
    }

    fn compile_prelude(
        &self,
        _ctx: &mut dyn JsContextHandle,
        _source: &str,
        _filename: &str,
    ) -> Option<Box<dyn PreludeBytecode>> {
        // V8 has no bytecode-cache path in this implementation.
        None
    }

    fn install_prelude(
        &self,
        _ctx: &mut dyn JsContextHandle,
        _bytecode: &dyn PreludeBytecode,
        _source: &str,
    ) -> Result<InstallMode, String> {
        // No runtime exists to install into.
        Err(V8_UNAVAILABLE.to_string())
    }
}

/// V8 event loop (skeleton).
///
/// The real backend drives its loop from the isolate thread
/// (`pump_message_loop`). The skeleton has no isolate thread, so this is a
/// self-contained timer wheel: `schedule_timer` stores the callback and
/// `pump` fires everything that came due. It is unreachable through the
/// selector (no V8 runtime can be created), but it stays functional so a
/// direct `create_event_loop()` caller gets sane behaviour instead of a
/// silently dropped timer.
///
/// (`Debug` is not derivable: the timer callbacks are `FnOnce` boxes.)
pub struct V8EventLoop {
    timers: Mutex<HashMap<u64, (Instant, Box<dyn FnOnce() + Send + 'static>)>>,
    next_timer_id: Mutex<u64>,
}

impl V8EventLoop {
    pub fn new() -> Self {
        Self {
            timers: Mutex::new(HashMap::new()),
            next_timer_id: Mutex::new(1),
        }
    }
}

impl JsEventLoop for V8EventLoop {
    fn pump(&mut self) -> bool {
        let now = Instant::now();
        let mut due: Vec<Box<dyn FnOnce() + Send + 'static>> = Vec::new();
        {
            let mut timers = self.timers.lock().unwrap();
            let due_ids: Vec<u64> = timers
                .iter()
                .filter(|(_, (deadline, _))| *deadline <= now)
                .map(|(id, _)| *id)
                .collect();
            for id in due_ids {
                if let Some((_, callback)) = timers.remove(&id) {
                    due.push(callback);
                }
            }
        }
        let fired = !due.is_empty();
        for callback in due {
            callback();
        }
        fired
    }

    fn schedule_timer(&mut self, delay: Duration, callback: Box<dyn FnOnce() + Send + 'static>) {
        let id = {
            let mut next = self.next_timer_id.lock().unwrap();
            let id = *next;
            *next = next.wrapping_add(1);
            id
        };
        self.timers
            .lock()
            .unwrap()
            .insert(id, (Instant::now() + delay, callback));
    }

    fn cancel_timer(&mut self, handle: TimerHandle) {
        self.timers.lock().unwrap().remove(&handle.0);
    }

    fn wake(&self) {
        // No isolate thread to wake; `pump` is polled by the host.
    }
}

/// V8 Web API registry (skeleton).
///
/// Engine-agnostic: registers the same host functions the QuickJS registry
/// does, through the `JsContextHandle` seam. Carried over unchanged from
/// the archived implementation — it needs no `v8` crate symbols.
#[derive(Debug, Default)]
pub struct V8WebApiRegistry;

impl V8WebApiRegistry {
    pub fn new() -> Self {
        Self
    }
}

impl WebApiRegistry for V8WebApiRegistry {
    fn register_all(&self, ctx: &mut dyn JsContextHandle) {
        let _ = ctx.register_fn(
            "__kyvelix_console_log",
            2,
            Box::new(|_ctx, _args| Ok(serde_json::json!(null))),
        );
        let _ = ctx.register_fn(
            "__kyvelix_timer_now",
            0,
            Box::new(|_ctx, _args| Ok(serde_json::json!(now_ms()))),
        );
        let _ = ctx.register_fn(
            "__kyvelix_pump_timers",
            0,
            Box::new(|_ctx, _args| Ok(serde_json::json!(null))),
        );
    }

    fn register(&self, ctx: &mut dyn JsContextHandle, api_name: &str) -> Result<(), String> {
        match api_name {
            "console" => {
                ctx.register_fn(
                    "__kyvelix_console_log",
                    2,
                    Box::new(|_ctx, _args| Ok(serde_json::json!(null))),
                )?;
            }
            "timers" => {
                ctx.register_fn(
                    "__kyvelix_timer_now",
                    0,
                    Box::new(|_ctx, _args| Ok(serde_json::json!(now_ms()))),
                )?;
                ctx.register_fn(
                    "__kyvelix_pump_timers",
                    0,
                    Box::new(|_ctx, _args| Ok(serde_json::json!(null))),
                )?;
            }
            _ => return Err(format!("Unknown API: {}", api_name)),
        }
        Ok(())
    }

    fn api_names(&self) -> Vec<&'static str> {
        vec!["console", "timers", "fetch", "dom", "crypto", "webcrypto"]
    }
}

/// Current time in milliseconds since the UNIX epoch (the `timer_now` host
/// function's payload).
fn now_ms() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as f64
}
