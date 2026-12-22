//! JS backend implementations (feature-gated).
//!
//! Each backend lives in its own module and is only compiled when its
//! feature flag is enabled. The QuickJS backend is always available — the
//! always-built fallback (KYVELIX-W295A: the plain default is JSC on a
//! `backend-jsc` build).

pub mod quickjs;

#[cfg(feature = "backend-v8")]
pub mod v8;

#[cfg(feature = "backend-node")]
pub mod node;

#[cfg(feature = "backend-bun")]
pub mod bun;

// KYVELIX-W88B: AOT engine prototype (bytecode-first prelude path over the
// QuickJS machinery). The production AOT engine (V8 frontend, QuickJS-class
// low memory) lands here; see worktrack/w88b-aot-design.md.
#[cfg(feature = "backend-aot")]
pub mod aot;

// KYVELIX-W279A-FU: real JavaScriptCore backend over the system
// `libjavascriptcoregtk-4.1` (linked by `build.rs` through pkg-config).
// Compiled only when the `backend-jsc` feature is selected; the default
// engine stays QuickJS.
#[cfg(feature = "backend-jsc")]
pub mod jsc;
