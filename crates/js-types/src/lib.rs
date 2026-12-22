//! Engine-agnostic JS backend types (§5.0).
//!
//! These types define the seam between the browser engine and JS backends.
//! No QuickJS/V8/Node types may leak past this boundary.

pub mod host;

pub use host::{DomError, HostEnvironment, MockHostEnvironment, NodeKind};

/// Engine-agnostic JS value handle.
/// Backends wrap their native value type; the browser only sees this opaque handle.
pub trait JsValueHandle: Send + Sync + 'static {
    /// Convert to a JSON-serializable representation for CDP RemoteObject.
    fn to_json(&self) -> serde_json::Value;
    /// Human-readable description for debugging.
    fn to_display_string(&self) -> String;
    /// Type tag for CDP (undefined, null, boolean, number, string, symbol, bigint, object, function).
    fn type_tag(&self) -> &'static str;
    /// Subtype for objects (array, error, promise, regexp, date, arraybuffer, etc.).
    fn subtype(&self) -> Option<&'static str>;
    /// Convert to a CDP RemoteObject (V8-shaped).
    fn to_remote_object(&self) -> RemoteObject;
    /// Downcast hook for backend-internal value round-trips: the QuickJS
    /// backend recovers its native value from a handle returned by a
    /// `register_fn_js` closure (per-frame realms, readme.md §16).
    fn as_any(&self) -> &dyn std::any::Any;
}

/// Engine-agnostic JS context handle.
pub trait JsContextHandle: Send + Sync + 'static {
    /// Evaluate a script and return the result.
    fn eval(&mut self, code: &str, filename: &str) -> Result<Box<dyn JsValueHandle>, JsError>;
    /// Evaluate a script, then drain the microtask queue.
    fn eval_and_run_jobs(&mut self, code: &str, filename: &str) -> Result<Box<dyn JsValueHandle>, JsError>;
    /// Evaluate with a timeout (interrupts execution if exceeded).
    fn eval_with_timeout(
        &mut self,
        code: &str,
        filename: &str,
        timeout: std::time::Duration,
    ) -> Result<Box<dyn JsValueHandle>, JsError>;
    /// Evaluate PRE-COMPILED engine bytecode (qjsc-style) instead of a
    /// source string, returning the same outcome as [`Self::eval`].
    ///
    /// `bytecode` is a blob produced by the backend's own compiler
    /// (QuickJS: `JS_Eval(JS_EVAL_FLAG_COMPILE_ONLY)` + `JS_WriteObject`);
    /// `filename` names the script for stack traces when the blob does not
    /// carry one. Backends without a bytecode path keep this default,
    /// which fails closed with an engine error so the caller can fall back
    /// to compiling and evaluating the original source.
    fn eval_bytecode(
        &mut self,
        _bytecode: &[u8],
        _filename: &str,
    ) -> Result<Box<dyn JsValueHandle>, JsError> {
        Err(JsError::Engine(
            "eval_bytecode: this backend cannot run pre-compiled bytecode; compile and eval the source instead"
                .to_string(),
        ))
    }
    /// Drain pending microtasks/promise jobs.
    fn run_jobs(&mut self) -> Result<usize, JsError>;
    /// Collect garbage now. Engine-agnostic hook used by the host after a
    /// document commit (parser temporaries are dead by then). Backends
    /// without a controllable collector keep the no-op default.
    fn gc(&mut self) {}
    /// Register a host function callable from JS.
    fn register_fn(
        &mut self,
        name: &str,
        length: i32,
        f: Box<dyn Fn(&mut dyn JsContextHandle, &[Box<dyn JsValueHandle>]) -> Result<serde_json::Value, String> + Send + Sync + 'static>,
    ) -> Result<(), String>;
    /// Register a host function that returns a LIVE JS value (not JSON).
    /// Used for cross-realm object handoff (per-frame realms, readme.md
    /// §16): the closure returns a `JsValueHandle` produced by this or
    /// another context on the same runtime, and the backend hands it to JS
    /// as-is. Backends that cannot do a live handoff return an error.
    fn register_fn_js(
        &mut self,
        _name: &str,
        _length: i32,
        _f: Box<
            dyn Fn(&mut dyn JsContextHandle, &[Box<dyn JsValueHandle>]) -> Result<Box<dyn JsValueHandle>, String>
                + Send
                + Sync
                + 'static,
        >,
    ) -> Result<(), String> {
        Err("register_fn_js: live-JS handoff not supported by this backend".to_string())
    }
    /// Get the global object.
    fn global(&self) -> Box<dyn JsValueHandle>;
    /// Downcast hook: recover the concrete backend context from the trait
    /// object (e.g. `JscContext` for JSC-specific methods like
    /// `install_lazy_global`). Mirrors `JsValueHandle::as_any`.
    fn as_any(&self) -> &dyn std::any::Any;
}

/// Engine-agnostic JS runtime handle.
pub trait JsRuntimeHandle: Send + Sync + 'static {
    /// Create a new context in this runtime.
    fn new_context(&self) -> Result<Box<dyn JsContextHandle>, JsError>;
    /// Set an interrupt handler (for timeouts, resource limits).
    fn set_interrupt_handler(&self, handler: Box<dyn Fn() -> bool + Send + Sync>);

    /// Engine heap bytes currently allocated on this runtime, when the
    /// backend can report it. Used by the host's memory diagnostics
    /// (`KYVELIX_MEM_DEBUG=1`) to separate JS-heap retention from Rust-side
    /// retention; backends without introspection keep the `None` default.
    fn heap_bytes(&self) -> Option<u64> {
        None
    }
}

/// Error type for JS engine operations.
#[derive(Debug, thiserror::Error)]
pub enum JsError {
    #[error("JS exception: {name}: {message}")]
    Exception {
        name: String,
        message: String,
        stack: Vec<StackFrame>,
        raw_stack: String,
    },
    #[error("Engine error: {0}")]
    Engine(String),
    #[error("Timeout")]
    Timeout,
    #[error("Interrupted")]
    Interrupted,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct StackFrame {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub function_name: Option<String>,
    pub url: String,
    pub line: u32,
    pub column: u32,
}

/// Trait for pluggable JS engines (QuickJS, V8, Node, AOT).
/// Implementations are feature-gated and loaded only when selected.
pub trait JsEngine: Send + Sync + 'static {
    /// Engine identifier (e.g., "quickjs", "v8", "node").
    fn name(&self) -> &'static str;
    /// Create a new runtime with the given options.
    fn new_runtime(&self, options: RuntimeOptions) -> Result<Box<dyn JsRuntimeHandle>, JsError>;
    /// Check if this engine supports a given feature (WASM, Node APIs, etc.).
    fn supports(&self, feature: EngineFeature) -> bool;
    /// Create an event loop for this engine.
    fn create_event_loop(&self) -> Box<dyn JsEventLoop>;
    /// Create a Web API registry for this engine.
    fn create_web_api_registry(&self) -> Box<dyn WebApiRegistry>;
    /// Compile a prelude script to engine-specific bytecode (for caching).
    /// Returns None if the engine doesn't support bytecode caching.
    fn compile_prelude(
        &self,
        ctx: &mut dyn JsContextHandle,
        source: &str,
        filename: &str,
    ) -> Option<Box<dyn PreludeBytecode>>;
    /// Install a compiled prelude into a context.
    /// Returns the install mode (bytecode, fallback, direct).
    fn install_prelude(
        &self,
        ctx: &mut dyn JsContextHandle,
        bytecode: &dyn PreludeBytecode,
        source: &str,
    ) -> Result<InstallMode, String>;
    /// Evaluate pre-compiled bytecode in `ctx` — the engine-level sibling
    /// of [`Self::compile_prelude`], for call sites that hold an engine
    /// handle rather than a context. The default forwards to the context,
    /// so a backend implements the path once, on `JsContextHandle`.
    fn eval_bytecode(
        &self,
        ctx: &mut dyn JsContextHandle,
        bytecode: &[u8],
        filename: &str,
    ) -> Result<Box<dyn JsValueHandle>, JsError> {
        ctx.eval_bytecode(bytecode, filename)
    }
    /// Is this engine's prelude bytecode cache enabled?
    ///
    /// Backends that own a bytecode cache (QuickJS, Node) read their escape
    /// hatch here — the `KYVELIX_PRELUDE_CACHE=0` env flag stays inside the
    /// `jsrt` crate, so no engine detail crosses the seam. Backends without
    /// a cache return `false`, which sends callers down the direct-eval
    /// path (identical behaviour, just without the compile-once win).
    fn prelude_cache_enabled(&self) -> bool {
        false
    }
    /// Snapshot of this engine's prelude bytecode cache counters, when it
    /// has one. Diagnostics only (`None` for cacheless backends), so a
    /// caller can log cache behaviour without naming an engine type.
    fn prelude_cache_stats(&self) -> Option<PreludeCacheStats> {
        None
    }
}

/// Engine-agnostic compiled prelude bytecode.
/// Backends wrap their native bytecode type; the browser only sees this opaque handle.
pub trait PreludeBytecode: Send + Sync + 'static {
    /// Cache key (hash of the source it was compiled from).
    fn key(&self) -> PreludeKey;
    /// Serialized bytecode length in bytes.
    fn bytecode_len(&self) -> usize;
    /// Filename baked into the bytecode (surfaces in stack traces).
    fn filename(&self) -> &str;
    /// Downcast hook for backend-internal bytecode round-trips.
    fn as_any(&self) -> &dyn std::any::Any;
}

/// How a prelude reached a world.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallMode {
    /// Installed by deserializing + running cached bytecode.
    Bytecode,
    /// Bytecode was available but unusable; evaluated from source.
    Fallback,
    /// Cache disabled, or the backend has no bytecode support.
    Direct,
}

impl InstallMode {
    /// Short label for logs.
    pub fn label(self) -> &'static str {
        match self {
            Self::Bytecode => "bytecode",
            Self::Fallback => "fallback",
            Self::Direct => "direct",
        }
    }
}

/// Engine-agnostic prelude bytecode cache counters (diagnostics only).
///
/// Backends that own a process-wide bytecode cache (QuickJS, Node) report
/// theirs through [`JsEngine::prelude_cache_stats`]; cacheless backends
/// report `None`. The browser never sees the cache itself — only these
/// numbers, for logs and measurement.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct PreludeCacheStats {
    /// Distinct preludes held in memory.
    pub entries: usize,
    /// Total serialized bytecode bytes held in memory.
    pub bytes: usize,
    /// Blobs served from the in-memory map.
    pub memory_hits: u64,
    /// Blobs loaded from the on-disk cache.
    pub disk_hits: u64,
    /// KYVELIX-W180A: warm lookups served from the tier-1 ahead-of-time
    /// (baked) registry — worlds that took a build-time blob with zero
    /// compile and zero hashing. Backends without a baked tier report 0,
    /// so a caller can log the AOT tier as a number without naming an
    /// engine type.
    pub baked_hits: u64,
    /// Blobs compiled from source (memory + disk both missed).
    pub compiles: u64,
}

/// Cache key for prelude bytecode (hash of source).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PreludeKey {
    pub hash: [u8; 16],
    pub source_len: u64,
}

impl PreludeKey {
    pub fn of(source: &str) -> Self {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        source.hash(&mut hasher);
        let hash = hasher.finish();
        let mut bytes = [0u8; 16];
        bytes[..8].copy_from_slice(&hash.to_le_bytes());
        Self {
            hash: bytes,
            source_len: source.len() as u64,
        }
    }
    pub fn hex(&self) -> String {
        self.hash.iter().map(|b| format!("{:02x}", b)).collect()
    }
}

/// Runtime creation options.
#[derive(Debug, Clone, Default)]
pub struct RuntimeOptions {
    pub memory_limit: Option<usize>,
    pub max_stack_size: Option<usize>,
    pub enable_wasm: bool,
    pub enable_modules: bool,
}

/// Engine capability features.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EngineFeature {
    Wasm,
    NodeApi,
    Inspector,
    SharedArrayBuffer,
    BigInt,
    TopLevelAwait,
}

/// Engine-agnostic event loop pump.
/// The browser scheduler calls this to drive JS execution.
pub trait JsEventLoop: Send + Sync + 'static {
    /// Pump the event loop: run ready timers, microtasks, I/O callbacks.
    /// Returns true if work was done, false if idle.
    fn pump(&mut self) -> bool;
    /// Schedule a timer callback.
    fn schedule_timer(&mut self, delay: std::time::Duration, callback: Box<dyn FnOnce() + Send + 'static>);
    /// Cancel a scheduled timer (by opaque handle).
    fn cancel_timer(&mut self, handle: TimerHandle);
    /// Wake the event loop from idle (e.g., I/O completion).
    fn wake(&self);
}

/// Opaque timer handle returned by `schedule_timer`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TimerHandle(pub u64);

/// Registry for Web API bindings (DOM, fetch, console, etc.).
/// Bindings register themselves here; the engine calls `register_all` during context init.
pub trait WebApiRegistry: Send + Sync + 'static {
    /// Register all Web APIs into the given context.
    fn register_all(&self, ctx: &mut dyn JsContextHandle);
    /// Register a single API by name (for isolated worlds, worker contexts).
    fn register(&self, ctx: &mut dyn JsContextHandle, api_name: &str) -> Result<(), String>;
    /// List available API names.
    fn api_names(&self) -> Vec<&'static str>;
}

/// V8-shaped CDP `Runtime.RemoteObject` (subset; no `objectId` yet).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RemoteObject {
    /// "undefined" | "object" | "function" | "boolean" | "number" | "string"
    /// | "symbol" | "bigint"
    #[serde(rename = "type")]
    pub object_type: String,
    /// e.g. "null" | "array" | "error" | "promise" | "regexp" | "date" | ...
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subtype: Option<String>,
    /// Human-readable description (V8 `description` field).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// JSON value for primitives (and inlined JSON for plain objects/arrays).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<serde_json::Value>,
    /// Optional objectId for debugger references (not yet implemented).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub object_id: Option<String>,
}

impl RemoteObject {
    /// Create a RemoteObject for undefined.
    pub fn undefined() -> Self {
        Self {
            object_type: "undefined".to_string(),
            subtype: None,
            description: Some("undefined".to_string()),
            value: None,
            object_id: None,
        }
    }

    /// Create a RemoteObject for null.
    pub fn null() -> Self {
        Self {
            object_type: "object".to_string(),
            subtype: Some("null".to_string()),
            description: Some("null".to_string()),
            value: Some(serde_json::Value::Null),
            object_id: None,
        }
    }
}

/// Blanket implementation for boxed trait objects.
impl JsValueHandle for Box<dyn JsValueHandle> {
    fn to_json(&self) -> serde_json::Value {
        (**self).to_json()
    }
    fn to_display_string(&self) -> String {
        (**self).to_display_string()
    }
    fn type_tag(&self) -> &'static str {
        (**self).type_tag()
    }
    fn subtype(&self) -> Option<&'static str> {
        (**self).subtype()
    }
    fn to_remote_object(&self) -> RemoteObject {
        (**self).to_remote_object()
    }
    fn as_any(&self) -> &dyn std::any::Any {
        (**self).as_any()
    }
}

impl JsContextHandle for Box<dyn JsContextHandle> {
    fn eval(&mut self, code: &str, filename: &str) -> Result<Box<dyn JsValueHandle>, JsError> {
        (**self).eval(code, filename)
    }
    fn eval_and_run_jobs(&mut self, code: &str, filename: &str) -> Result<Box<dyn JsValueHandle>, JsError> {
        (**self).eval_and_run_jobs(code, filename)
    }
    fn eval_with_timeout(
        &mut self,
        code: &str,
        filename: &str,
        timeout: std::time::Duration,
    ) -> Result<Box<dyn JsValueHandle>, JsError> {
        (**self).eval_with_timeout(code, filename, timeout)
    }
    fn eval_bytecode(
        &mut self,
        bytecode: &[u8],
        filename: &str,
    ) -> Result<Box<dyn JsValueHandle>, JsError> {
        (**self).eval_bytecode(bytecode, filename)
    }
    fn run_jobs(&mut self) -> Result<usize, JsError> {
        (**self).run_jobs()
    }
    fn register_fn(
        &mut self,
        name: &str,
        length: i32,
        f: Box<dyn Fn(&mut dyn JsContextHandle, &[Box<dyn JsValueHandle>]) -> Result<serde_json::Value, String> + Send + Sync + 'static>,
    ) -> Result<(), String> {
        (**self).register_fn(name, length, f)
    }
    fn register_fn_js(
        &mut self,
        name: &str,
        length: i32,
        f: Box<
            dyn Fn(&mut dyn JsContextHandle, &[Box<dyn JsValueHandle>]) -> Result<Box<dyn JsValueHandle>, String>
                + Send
                + Sync
                + 'static,
        >,
    ) -> Result<(), String> {
        (**self).register_fn_js(name, length, f)
    }
    fn global(&self) -> Box<dyn JsValueHandle> {
        (**self).global()
    }
    fn as_any(&self) -> &dyn std::any::Any {
        (**self).as_any()
    }
}

impl JsRuntimeHandle for Box<dyn JsRuntimeHandle> {
    fn new_context(&self) -> Result<Box<dyn JsContextHandle>, JsError> {
        (**self).new_context()
    }
    fn set_interrupt_handler(&self, handler: Box<dyn Fn() -> bool + Send + Sync>) {
        (**self).set_interrupt_handler(handler)
    }
    // KYVELIX-W72A: forward `heap_bytes` too — without this, calling it on a
    // `Box<dyn JsRuntimeHandle>` (exactly what the Node/Bun runtime wrappers
    // hold) hit the trait default (`None`) instead of the inner QuickJS
    // runtime, so the Bun backend's heap introspection silently reported
    // `None` (caught by `bun_backend::heap_bytes_delegates_to_quickjs`).
    fn heap_bytes(&self) -> Option<u64> {
        (**self).heap_bytes()
    }
}

impl JsEngine for Box<dyn JsEngine> {
    fn name(&self) -> &'static str {
        (**self).name()
    }
    fn new_runtime(&self, options: RuntimeOptions) -> Result<Box<dyn JsRuntimeHandle>, JsError> {
        (**self).new_runtime(options)
    }
    fn supports(&self, feature: EngineFeature) -> bool {
        (**self).supports(feature)
    }
    fn create_event_loop(&self) -> Box<dyn JsEventLoop> {
        (**self).create_event_loop()
    }
    fn create_web_api_registry(&self) -> Box<dyn WebApiRegistry> {
        (**self).create_web_api_registry()
    }
    fn compile_prelude(
        &self,
        ctx: &mut dyn JsContextHandle,
        source: &str,
        filename: &str,
    ) -> Option<Box<dyn PreludeBytecode>> {
        (**self).compile_prelude(ctx, source, filename)
    }
    fn install_prelude(
        &self,
        ctx: &mut dyn JsContextHandle,
        bytecode: &dyn PreludeBytecode,
        source: &str,
    ) -> Result<InstallMode, String> {
        (**self).install_prelude(ctx, bytecode, source)
    }
    fn eval_bytecode(
        &self,
        ctx: &mut dyn JsContextHandle,
        bytecode: &[u8],
        filename: &str,
    ) -> Result<Box<dyn JsValueHandle>, JsError> {
        (**self).eval_bytecode(ctx, bytecode, filename)
    }
    fn prelude_cache_enabled(&self) -> bool {
        (**self).prelude_cache_enabled()
    }
    fn prelude_cache_stats(&self) -> Option<PreludeCacheStats> {
        (**self).prelude_cache_stats()
    }
}

impl JsEventLoop for Box<dyn JsEventLoop> {
    fn pump(&mut self) -> bool {
        (**self).pump()
    }
    fn schedule_timer(&mut self, delay: std::time::Duration, callback: Box<dyn FnOnce() + Send + 'static>) {
        (**self).schedule_timer(delay, callback)
    }
    fn cancel_timer(&mut self, handle: TimerHandle) {
        (**self).cancel_timer(handle)
    }
    fn wake(&self) {
        (**self).wake()
    }
}

impl WebApiRegistry for Box<dyn WebApiRegistry> {
    fn register_all(&self, ctx: &mut dyn JsContextHandle) {
        (**self).register_all(ctx)
    }
    fn register(&self, ctx: &mut dyn JsContextHandle, api_name: &str) -> Result<(), String> {
        (**self).register(ctx, api_name)
    }
    fn api_names(&self) -> Vec<&'static str> {
        (**self).api_names()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prelude_cache_stats_default_is_all_zeros() {
        // KYVELIX-W180A: a cacheless backend (or an absent one) reports
        // zeros — including the baked tier, which is now a number a caller
        // can log without naming an engine type.
        let s = PreludeCacheStats::default();
        assert_eq!(
            s,
            PreludeCacheStats {
                entries: 0,
                bytes: 0,
                memory_hits: 0,
                disk_hits: 0,
                baked_hits: 0,
                compiles: 0,
            }
        );
    }

    #[test]
    fn prelude_cache_stats_carries_the_baked_tier() {
        // The seam struct must be able to express the AOT tier-1 count
        // alongside the memory / disk / compile tiers.
        let s = PreludeCacheStats {
            entries: 2,
            bytes: 4096,
            memory_hits: 3,
            disk_hits: 1,
            baked_hits: 7,
            compiles: 1,
        };
        assert_eq!(s.baked_hits, 7);
        // Copy/Clone/PartialEq still hold for the widened struct.
        assert_eq!(s, s.clone());
    }
}