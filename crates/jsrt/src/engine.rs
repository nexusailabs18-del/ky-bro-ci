//! Engine-agnostic JS backend traits (§5.0).
//!
//! These traits define the seam between the browser engine and JS backends.
//! No QuickJS/V8/Node types may leak past this boundary.
//!
//! Re-exported from `js-types` crate to maintain a single source of truth.

pub use js_types::{
    EngineFeature, InstallMode, JsContextHandle, JsEngine, JsError, JsEventLoop, JsRuntimeHandle, JsValueHandle,
    PreludeBytecode, PreludeCacheStats, PreludeKey, RemoteObject, RuntimeOptions, StackFrame, TimerHandle,
    WebApiRegistry,
};