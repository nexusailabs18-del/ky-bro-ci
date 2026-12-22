//! KYVELIX-W424A — on-demand JS wrappers over the Rust DOM arena.
//!
//! W421A added a generation-checked, integer-only `WrapperHandle` table to
//! `dom`: `(slot: u32, generation: u32)`, 8 bytes, no JS references on the
//! Rust side. This module is the **JavaScript side** of that contract,
//! behind the readme.md §5.0 seam:
//!
//! * [`DomWrapperBridge`] is a small engine-agnostic trait (primitive
//!   arguments only — `u64` node ids, `u32` slot/generation, strings). The
//!   browser host (cdp) implements it over its per-document
//!   `dom::Document` arena and registers it on a context with
//!   [`install_dom_wrapper_bridge`]. No `dom`, QuickJS or JSC type crosses
//!   the seam.
//! * Installation registers a fixed set of host functions
//!   (`__kyvelix_dom_*`) **and** evaluates a small JS runtime that owns the
//!   per-context identity map. That runtime keeps:
//!   - `WeakMap<wrapper, {slot, generation}>` (the wrapper holds only the
//!     handle; no node pointer, no engine value),
//!   - `Map<slot, Map<generation, WeakRef<wrapper>>>` for object identity,
//!   - a `FinalizationRegistry` that calls `__kyvelix_dom_release` when a
//!     wrapper is collected (explicit `release`/`prune`/context teardown
//!     remain the deterministic fallbacks; `__kyvelix_dom_bridge.sweep()`
//!     releases dead WeakRefs on engines whose C API does not deliver FR
//!     callbacks, e.g. JSC without a run loop, and
//!     `__kyvelix_dom_bridge.releaseAll()` is the context-teardown call).
//! * Wrappers are created **only on first JS access** (`wrap(node)`); there
//!   is no eager wrapper graph. `wrap` calls `ensure_handle`, which is O(1)
//!   and idempotent in W421A, so `wrap(a) === wrap(a)`.
//! * Every wrapper accessor resolves `(slot, generation)` back through the
//!   bridge (`resolve_handle`); a stale handle (released wrapper, freed
//!   arena slot) resolves to `null`, so a wrapper never aliases a reused
//!   node. Mutation is observed live (no cached node data in JS); the
//!   per-node `wrapper_version` is exposed for callers that cache.
//!
//! ## Isolation
//!
//! Every installation gets a fresh monotonically increasing `install_id`
//! (returned in [`DomWrapperInstall`]) and its own JS runtime + host-fn
//! closures. Host functions validate the token as their first argument and
//! fail closed (`null`) on a mismatch, so a handle minted in one context is
//! not reusable through another context's host functions — important on a
//! `backend-jsc` build where tabs share one `JSContextGroup` (and thus one
//! GC heap) but must not share DOM handles. cdp registers a **per-document**
//! bridge; the `dom::WrapperTable` itself is per-document, so cross-tab
//! aliasing is impossible even when slot/generation numbers coincide.
//!
//! ## Additive / unchanged path
//!
//! Nothing installs this unless the host calls
//! [`install_dom_wrapper_bridge`]. The existing eager JS DOM shim keeps
//! working byte-for-byte. If `WeakRef` is missing the install fails closed
//! before touching the context's globals; without `FinalizationRegistry`
//! the bridge still works, but handles are released only by explicit
//! `release`/`prune` (the deterministic path cdp's teardown uses).
//!
//! ## cdp registration hook (exact)
//!
//! In `crates/cdp/src/offset_bridge.rs`, add a tiny adapter:
//!
//! ```text
//! struct DocBridge { doc: std::sync::Mutex<dom::Document> /* or shared arena */ }
//! impl jsrt::dom_wrapper::DomWrapperBridge for DocBridge { /* delegate */ }
//!
//! pub fn register_dom_wrapper_bridge(
//!     ctx: &mut dyn jsrt::engine::JsContextHandle,
//!     doc: std::sync::Arc<DocBridge>,
//! ) -> Result<jsrt::dom_wrapper::DomWrapperInstall, String> {
//!     jsrt::dom_wrapper::install_dom_wrapper_bridge(ctx, doc)
//! }
//! ```
//!
//! Call it in `crates/cdp/src/dispatch.rs` immediately after
//! `register_offset_host_fn` / `register_inline_visibility_host_fns`
//! (around the world-build host-fn block and again in the Runtime.enable
//! re-register block), **before** the following `KY_SWEEP_JS` eval. The JS
//! runtime captures the host functions in closure variables and removes
//! their `__kyvelix_dom_*` globals itself, so the sweep sees no new
//! `__ky*` surface. The wrapper API is published under
//! `globalThis[Symbol.for('kyvelix.internal')].__kyvelix_dom_bridge`
//! (the existing private registry, not a page-visible global):
//!
//! ```text
//! // cdp's prelude / extraction fast path (W421A §6 plan):
//! const WB = globalThis[Symbol.for('kyvelix.internal')].__kyvelix_dom_bridge;
//! const el = WB.wrap(nodeIndex);            // lazy, identity-stable
//! el.getAttribute('href');                  // host fn per access
//! const snap = el.bulkRead(WB.BULK_TEXT | WB.BULK_ATTRS);
//! ```
//!
//! See [`DOM_WRAPPER_BRIDGE_KEY`] and the host-fn list in
//! [`install_dom_wrapper_bridge`].

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use serde_json::{json, Value};

use crate::engine::{JsContextHandle, JsValueHandle};

/// Key of the wrapper API inside `globalThis[Symbol.for('kyvelix.internal')]`.
pub const DOM_WRAPPER_BRIDGE_KEY: &str = "__kyvelix_dom_bridge";

/// DOM `Node.nodeType` values the bridge reports (not the `dom` crate's
/// internal `NodeType` discriminants — this is the web-visible numbering).
pub const NODE_TYPE_ELEMENT: u8 = 1;
pub const NODE_TYPE_TEXT: u8 = 3;
pub const NODE_TYPE_PROCESSING_INSTRUCTION: u8 = 7;
pub const NODE_TYPE_COMMENT: u8 = 8;
pub const NODE_TYPE_DOCUMENT_TYPE: u8 = 10;
pub const NODE_TYPE_DOCUMENT_FRAGMENT: u8 = 11;

/// `bulk_read` option bits (mirror `dom::ExtractionOptions`).
pub const BULK_TEXT: u32 = 1 << 0;
pub const BULK_ATTRS: u32 = 1 << 1;
pub const BULK_LINKS: u32 = 1 << 2;
pub const BULK_VISIBLE_ONLY: u32 = 1 << 3;

/// Engine-agnostic lazy DOM wrapper bridge (readme.md §5.0 seam).
///
/// Implemented by the browser host over its per-document Rust arena. All
/// node ids are `u64` (a `dom::NodeId = u32` widened); handles are the
/// W421A `(slot, generation)` pair. The host owns any interior mutability
/// the arena needs — the trait takes `&self` so it can be shared with the
/// host-fn closures.
///
/// `ensure_handle` must be idempotent per node (same node → same handle
/// while alive), `resolve_handle` must fail closed for stale handles, and
/// `node_*` reads must be coherent with the host's live arena (detached
/// nodes stay readable; freed nodes return `None`).
pub trait DomWrapperBridge: Send + Sync + 'static {
    /// Node → handle, creating the handle on first use. `None` for a
    /// vacant/out-of-range node.
    fn ensure_handle(&self, node: u64) -> Option<(u32, u32)>;
    /// Handle → node, validating handle generation + arena slot generation.
    fn resolve_handle(&self, slot: u32, generation: u32) -> Option<u64>;
    /// Release a wrapper handle; `false` if already stale.
    fn release_handle(&self, slot: u32, generation: u32) -> bool;
    /// Reclaim handles whose arena node was freed. Returns the count.
    fn prune_handles(&self) -> usize {
        0
    }
    /// Number of live handles (diagnostics / retention accounting).
    fn live_handles(&self) -> usize {
        0
    }

    /// W421A per-node wrapper version (bumped on structural/attribute
    /// mutation). `None` for a freed node.
    fn wrapper_version(&self, node: u64) -> Option<u32>;
    /// DOM `nodeType` (one of the `NODE_TYPE_*` constants).
    fn node_type(&self, node: u64) -> Option<u8>;
    /// Lowercase element tag name; `None` for non-elements/freed nodes.
    fn node_tag(&self, node: u64) -> Option<String>;
    /// Attribute value by (case-sensitive, as stored) name.
    fn node_attr(&self, node: u64, name: &str) -> Option<String>;
    /// All attributes in insertion order.
    fn node_attrs(&self, node: u64) -> Vec<(String, String)>;
    /// Text: element subtree text (`textContent`), or the data of a
    /// text/comment/PI node. `visible_only` selects inline-visibility
    /// filtered text (`innerText`) for elements.
    fn node_text(&self, node: u64, visible_only: bool) -> Option<String>;

    fn node_parent(&self, node: u64) -> Option<u64>;
    fn node_first_child(&self, node: u64) -> Option<u64>;
    fn node_last_child(&self, node: u64) -> Option<u64>;
    fn node_next_sibling(&self, node: u64) -> Option<u64>;
    fn node_prev_sibling(&self, node: u64) -> Option<u64>;
    /// All child nodes in order (empty for leaves/freed nodes).
    fn node_children(&self, node: u64) -> Vec<u64>;
    /// Document element, when the host has one.
    fn document_root(&self) -> Option<u64> {
        None
    }

    /// Zero-result-Vec selector visitor (W421A `select_all_with_root` /
    /// `select_descendants_with`). `exclude_root` selects the latter.
    fn select_all(&self, root: u64, selector: &str, exclude_root: bool) -> Result<Vec<u64>, String>;

    /// Bulk read (W421A `extraction_snapshot_with`): `flags` is a mask of
    /// the `BULK_*` constants. The JSON shape is host-defined; the test
    /// bridge returns `{ ok, text, attrs, links, elements_visited,
    /// text_nodes, hidden_nodes_skipped }`.
    fn bulk_read(&self, root: u64, flags: u32) -> Result<Value, String>;
}

/// Result of installing the bridge on a context.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DomWrapperInstall {
    /// Monotonic per-installation token; host fns validate it as arg 0.
    pub install_id: u64,
}

static NEXT_INSTALL_ID: AtomicU64 = AtomicU64::new(1);

/// Install the lazy-wrapper JS runtime + host functions on `ctx`.
///
/// Additive: the existing prelude/DOM shim is not touched. Fails closed
/// (returns `Err`, no globals installed) if host-fn registration or the JS
/// runtime eval fails — including on an engine without `WeakRef`.
///
/// Registered host functions (all take `token` — the install id — as the
/// first argument, and fail closed with `null` on a mismatch):
///
/// | name | args | returns |
/// |---|---|---|
/// | `__kyvelix_dom_ensure` | `token, node` | `[slot, generation] \| null` |
/// | `__kyvelix_dom_resolve` | `token, slot, generation` | `node \| null` |
/// | `__kyvelix_dom_release` | `token, slot, generation` | `boolean` |
/// | `__kyvelix_dom_prune` | `token` | `number` |
/// | `__kyvelix_dom_live` | `token` | `number` |
/// | `__kyvelix_dom_version` | `token, slot, generation` | `number \| null` |
/// | `__kyvelix_dom_type` | `token, slot, generation` | `nodeType \| null` |
/// | `__kyvelix_dom_tag` | `token, slot, generation` | `string \| null` |
/// | `__kyvelix_dom_attr` | `token, slot, generation, name` | `string \| null` |
/// | `__kyvelix_dom_attrs` | `token, slot, generation` | `[[name,value],…] \| null` |
/// | `__kyvelix_dom_text` | `token, slot, generation, visibleOnly` | `string \| null` |
/// | `__kyvelix_dom_parent` | `token, slot, generation` | `node \| null` |
/// | `__kyvelix_dom_first_child` | `token, slot, generation` | `node \| null` |
/// | `__kyvelix_dom_last_child` | `token, slot, generation` | `node \| null` |
/// | `__kyvelix_dom_next_sibling` | `token, slot, generation` | `node \| null` |
/// | `__kyvelix_dom_prev_sibling` | `token, slot, generation` | `node \| null` |
/// | `__kyvelix_dom_children` | `token, slot, generation` | `[node,…]` |
/// | `__kyvelix_dom_select` | `token, slot, generation, selector, excludeRoot` | `[node,…]` |
/// | `__kyvelix_dom_bulk` | `token, slot, generation, flags` | `object \| null` |
/// | `__kyvelix_dom_root` | `token` | `node \| null` |
pub fn install_dom_wrapper_bridge(
    ctx: &mut dyn JsContextHandle,
    bridge: Arc<dyn DomWrapperBridge>,
) -> Result<DomWrapperInstall, String> {
    // Fail closed BEFORE registering anything: both supported engines have
    // WeakRef, but if a context lacks it (or the probe itself errors) we
    // must leave the context's globals untouched.
    let probe = ctx
        .eval(
            "typeof WeakRef === 'function' && typeof FinalizationRegistry === 'function'",
            "kyvelix-dom-wrapper-probe.js",
        )
        .map_err(|e| format!("dom wrapper bridge preflight failed: {e}"))?;
    if probe.to_json().as_bool() != Some(true) {
        return Err(
            "DomWrapperBridge: context lacks WeakRef/FinalizationRegistry; refusing to install"
                .to_string(),
        );
    }

    let install_id = NEXT_INSTALL_ID.fetch_add(1, Ordering::Relaxed);

    // ---- host functions -------------------------------------------------
    register_ensure(ctx, bridge.clone(), install_id)?;
    register_resolve(ctx, bridge.clone(), install_id)?;
    register_release(ctx, bridge.clone(), install_id)?;
    register_prune(ctx, bridge.clone(), install_id)?;
    register_live(ctx, bridge.clone(), install_id)?;
    register_version(ctx, bridge.clone(), install_id)?;
    register_type(ctx, bridge.clone(), install_id)?;
    register_tag(ctx, bridge.clone(), install_id)?;
    register_attr(ctx, bridge.clone(), install_id)?;
    register_attrs(ctx, bridge.clone(), install_id)?;
    register_text(ctx, bridge.clone(), install_id)?;
    register_parent(ctx, bridge.clone(), install_id)?;
    register_first_child(ctx, bridge.clone(), install_id)?;
    register_last_child(ctx, bridge.clone(), install_id)?;
    register_next_sibling(ctx, bridge.clone(), install_id)?;
    register_prev_sibling(ctx, bridge.clone(), install_id)?;
    register_children(ctx, bridge.clone(), install_id)?;
    register_select(ctx, bridge.clone(), install_id)?;
    register_bulk(ctx, bridge.clone(), install_id)?;
    register_root(ctx, bridge, install_id)?;

    // ---- JS identity map + wrapper prototype ----------------------------
    let source = wrapper_runtime_source(install_id);
    if let Err(e) = ctx.eval(&source, "kyvelix-dom-wrapper.js") {
        // Best-effort rollback of the raw host-fn globals so a failed
        // install leaves no half-registered surface on the context.
        let _ = ctx.eval(RUNTIME_ROLLBACK_JS, "kyvelix-dom-wrapper-rollback.js");
        return Err(format!("dom wrapper runtime install failed: {e}"));
    }

    Ok(DomWrapperInstall { install_id })
}

/// Deletes any raw `__kyvelix_dom_*` globals left behind by a failed
/// runtime install (the JS runtime itself removes them on the happy path).
const RUNTIME_ROLLBACK_JS: &str = r#"(function () {
  var g = globalThis;
  var raw = ['ensure','resolve','release','prune','live','version','type',
    'tag','attr','attrs','text','parent','first_child','last_child',
    'next_sibling','prev_sibling','children','select','bulk','root'];
  for (var i = 0; i < raw.length; i++) {
    try { delete g['__kyvelix_dom_' + raw[i]]; } catch (e) {}
  }
})();"#;

// ---------------------------------------------------------------------
// Argument helpers
// ---------------------------------------------------------------------

#[inline]
fn arg_u64(args: &[Box<dyn JsValueHandle>], i: usize) -> Option<u64> {
    let v = args.get(i)?.to_json();
    if let Some(n) = v.as_u64() {
        return Some(n);
    }
    let f = v.as_f64()?;
    if f.is_finite() && f >= 0.0 && f.fract() == 0.0 {
        Some(f as u64)
    } else {
        None
    }
}

#[inline]
fn arg_u32(args: &[Box<dyn JsValueHandle>], i: usize) -> Option<u32> {
    arg_u64(args, i).and_then(|n| u32::try_from(n).ok())
}

#[inline]
fn arg_str(args: &[Box<dyn JsValueHandle>], i: usize) -> Option<String> {
    let v = args.get(i)?.to_json();
    v.as_str().map(|s| s.to_owned())
}

#[inline]
fn arg_bool(args: &[Box<dyn JsValueHandle>], i: usize) -> bool {
    match args.get(i).map(|a| a.to_json()) {
        Some(Value::Bool(b)) => b,
        Some(Value::Number(n)) => n.as_f64().map(|f| f != 0.0).unwrap_or(false),
        _ => false,
    }
}

/// Register one host fn with the install-token guard in front.
fn reg<F>(
    ctx: &mut dyn JsContextHandle,
    name: &'static str,
    length: i32,
    bridge: Arc<dyn DomWrapperBridge>,
    install_id: u64,
    f: F,
) -> Result<(), String>
where
    F: Fn(&dyn DomWrapperBridge, &[Box<dyn JsValueHandle>]) -> Result<Value, String>
        + Send
        + Sync
        + 'static,
{
    ctx.register_fn(
        name,
        length,
        Box::new(move |_ctx, args| {
            if arg_u64(args, 0) != Some(install_id) {
                // Wrong context / stale installation: fail closed.
                return Ok(Value::Null);
            }
            f(&*bridge, args)
        }),
    )
}

/// (slot, generation) of args 1/2, already resolved to a node id, or None.
#[inline]
fn resolve_args(bridge: &dyn DomWrapperBridge, args: &[Box<dyn JsValueHandle>]) -> Option<u64> {
    let slot = arg_u32(args, 1)?;
    let generation = arg_u32(args, 2)?;
    bridge.resolve_handle(slot, generation)
}

fn node_or_null(v: Option<u64>) -> Value {
    v.map(|n| json!(n)).unwrap_or(Value::Null)
}

fn register_ensure(
    ctx: &mut dyn JsContextHandle,
    bridge: Arc<dyn DomWrapperBridge>,
    id: u64,
) -> Result<(), String> {
    reg(ctx, "__kyvelix_dom_ensure", 2, bridge, id, |bridge, args| {
        let node = arg_u64(args, 1).ok_or("ensure: node id required")?;
        Ok(match bridge.ensure_handle(node) {
            Some((slot, generation)) => json!([slot, generation]),
            None => Value::Null,
        })
    })
}

fn register_resolve(
    ctx: &mut dyn JsContextHandle,
    bridge: Arc<dyn DomWrapperBridge>,
    id: u64,
) -> Result<(), String> {
    reg(ctx, "__kyvelix_dom_resolve", 3, bridge, id, |bridge, args| {
        Ok(node_or_null(resolve_args(bridge, args)))
    })
}

fn register_release(
    ctx: &mut dyn JsContextHandle,
    bridge: Arc<dyn DomWrapperBridge>,
    id: u64,
) -> Result<(), String> {
    reg(ctx, "__kyvelix_dom_release", 3, bridge, id, |bridge, args| {
        let (Some(slot), Some(generation)) = (arg_u32(args, 1), arg_u32(args, 2)) else {
            return Ok(json!(false));
        };
        Ok(json!(bridge.release_handle(slot, generation)))
    })
}

fn register_prune(
    ctx: &mut dyn JsContextHandle,
    bridge: Arc<dyn DomWrapperBridge>,
    id: u64,
) -> Result<(), String> {
    reg(ctx, "__kyvelix_dom_prune", 1, bridge, id, |bridge, _args| {
        Ok(json!(bridge.prune_handles()))
    })
}

fn register_live(
    ctx: &mut dyn JsContextHandle,
    bridge: Arc<dyn DomWrapperBridge>,
    id: u64,
) -> Result<(), String> {
    reg(ctx, "__kyvelix_dom_live", 1, bridge, id, |bridge, _args| {
        Ok(json!(bridge.live_handles()))
    })
}

fn register_version(
    ctx: &mut dyn JsContextHandle,
    bridge: Arc<dyn DomWrapperBridge>,
    id: u64,
) -> Result<(), String> {
    reg(ctx, "__kyvelix_dom_version", 3, bridge, id, |bridge, args| {
        Ok(match resolve_args(bridge, args).and_then(|n| bridge.wrapper_version(n)) {
            Some(v) => json!(v),
            None => Value::Null,
        })
    })
}

fn register_type(
    ctx: &mut dyn JsContextHandle,
    bridge: Arc<dyn DomWrapperBridge>,
    id: u64,
) -> Result<(), String> {
    reg(ctx, "__kyvelix_dom_type", 3, bridge, id, |bridge, args| {
        Ok(match resolve_args(bridge, args).and_then(|n| bridge.node_type(n)) {
            Some(v) => json!(v),
            None => Value::Null,
        })
    })
}

fn register_tag(
    ctx: &mut dyn JsContextHandle,
    bridge: Arc<dyn DomWrapperBridge>,
    id: u64,
) -> Result<(), String> {
    reg(ctx, "__kyvelix_dom_tag", 3, bridge, id, |bridge, args| {
        Ok(match resolve_args(bridge, args).and_then(|n| bridge.node_tag(n)) {
            Some(v) => Value::String(v),
            None => Value::Null,
        })
    })
}

fn register_attr(
    ctx: &mut dyn JsContextHandle,
    bridge: Arc<dyn DomWrapperBridge>,
    id: u64,
) -> Result<(), String> {
    reg(ctx, "__kyvelix_dom_attr", 4, bridge, id, |bridge, args| {
        let Some(name) = arg_str(args, 3) else {
            return Ok(Value::Null);
        };
        Ok(match resolve_args(bridge, args).and_then(|n| bridge.node_attr(n, &name)) {
            Some(v) => Value::String(v),
            None => Value::Null,
        })
    })
}

fn register_attrs(
    ctx: &mut dyn JsContextHandle,
    bridge: Arc<dyn DomWrapperBridge>,
    id: u64,
) -> Result<(), String> {
    reg(ctx, "__kyvelix_dom_attrs", 3, bridge, id, |bridge, args| {
        let Some(node) = resolve_args(bridge, args) else {
            return Ok(Value::Null);
        };
        let attrs = bridge.node_attrs(node);
        Ok(json!(attrs))
    })
}

fn register_text(
    ctx: &mut dyn JsContextHandle,
    bridge: Arc<dyn DomWrapperBridge>,
    id: u64,
) -> Result<(), String> {
    reg(ctx, "__kyvelix_dom_text", 4, bridge, id, |bridge, args| {
        let visible = arg_bool(args, 3);
        Ok(match resolve_args(bridge, args).and_then(|n| bridge.node_text(n, visible)) {
            Some(v) => Value::String(v),
            None => Value::Null,
        })
    })
}

fn register_parent(
    ctx: &mut dyn JsContextHandle,
    bridge: Arc<dyn DomWrapperBridge>,
    id: u64,
) -> Result<(), String> {
    reg(ctx, "__kyvelix_dom_parent", 3, bridge, id, |bridge, args| {
        Ok(match resolve_args(bridge, args).and_then(|n| bridge.node_parent(n)) {
            Some(v) => json!(v),
            None => Value::Null,
        })
    })
}

fn register_first_child(
    ctx: &mut dyn JsContextHandle,
    bridge: Arc<dyn DomWrapperBridge>,
    id: u64,
) -> Result<(), String> {
    reg(ctx, "__kyvelix_dom_first_child", 3, bridge, id, |bridge, args| {
        Ok(match resolve_args(bridge, args).and_then(|n| bridge.node_first_child(n)) {
            Some(v) => json!(v),
            None => Value::Null,
        })
    })
}

fn register_last_child(
    ctx: &mut dyn JsContextHandle,
    bridge: Arc<dyn DomWrapperBridge>,
    id: u64,
) -> Result<(), String> {
    reg(ctx, "__kyvelix_dom_last_child", 3, bridge, id, |bridge, args| {
        Ok(match resolve_args(bridge, args).and_then(|n| bridge.node_last_child(n)) {
            Some(v) => json!(v),
            None => Value::Null,
        })
    })
}

fn register_next_sibling(
    ctx: &mut dyn JsContextHandle,
    bridge: Arc<dyn DomWrapperBridge>,
    id: u64,
) -> Result<(), String> {
    reg(ctx, "__kyvelix_dom_next_sibling", 3, bridge, id, |bridge, args| {
        Ok(match resolve_args(bridge, args).and_then(|n| bridge.node_next_sibling(n)) {
            Some(v) => json!(v),
            None => Value::Null,
        })
    })
}

fn register_prev_sibling(
    ctx: &mut dyn JsContextHandle,
    bridge: Arc<dyn DomWrapperBridge>,
    id: u64,
) -> Result<(), String> {
    reg(ctx, "__kyvelix_dom_prev_sibling", 3, bridge, id, |bridge, args| {
        Ok(match resolve_args(bridge, args).and_then(|n| bridge.node_prev_sibling(n)) {
            Some(v) => json!(v),
            None => Value::Null,
        })
    })
}

fn register_children(
    ctx: &mut dyn JsContextHandle,
    bridge: Arc<dyn DomWrapperBridge>,
    id: u64,
) -> Result<(), String> {
    reg(ctx, "__kyvelix_dom_children", 3, bridge, id, |bridge, args| {
        Ok(match resolve_args(bridge, args) {
            Some(node) => json!(bridge.node_children(node)),
            None => json!([]),
        })
    })
}

fn register_select(
    ctx: &mut dyn JsContextHandle,
    bridge: Arc<dyn DomWrapperBridge>,
    id: u64,
) -> Result<(), String> {
    reg(ctx, "__kyvelix_dom_select", 5, bridge, id, |bridge, args| {
        let Some(node) = resolve_args(bridge, args) else {
            return Ok(json!([]));
        };
        let selector = arg_str(args, 3).unwrap_or_default();
        let exclude_root = arg_bool(args, 4);
        match bridge.select_all(node, &selector, exclude_root) {
            Ok(nodes) => Ok(json!(nodes)),
            // Surfaced to JS as a thrown Error by both backends.
            Err(e) => Err(format!("querySelector: {e}")),
        }
    })
}

fn register_bulk(
    ctx: &mut dyn JsContextHandle,
    bridge: Arc<dyn DomWrapperBridge>,
    id: u64,
) -> Result<(), String> {
    reg(ctx, "__kyvelix_dom_bulk", 4, bridge, id, |bridge, args| {
        let Some(node) = resolve_args(bridge, args) else {
            return Ok(Value::Null);
        };
        let flags = arg_u64(args, 3).unwrap_or(0) as u32;
        bridge.bulk_read(node, flags)
    })
}

fn register_root(
    ctx: &mut dyn JsContextHandle,
    bridge: Arc<dyn DomWrapperBridge>,
    id: u64,
) -> Result<(), String> {
    reg(ctx, "__kyvelix_dom_root", 1, bridge, id, |bridge, _args| {
        Ok(node_or_null(bridge.document_root()))
    })
}

// ---------------------------------------------------------------------
// JS runtime (per-context identity map; no Rust->JS references)
// ---------------------------------------------------------------------

/// The JS runtime installed by [`install_dom_wrapper_bridge`].
///
/// `__KY_INSTALL_ID__` is substituted with the numeric install token.
/// Exposed for tests/diagnostics; the source is otherwise an implementation
/// detail.
pub const DOM_WRAPPER_RUNTIME_JS: &str = r#"(function () {
  'use strict';
  var g = globalThis;
  var tok = __KY_INSTALL_ID__;
  var H = {
    ensure: g.__kyvelix_dom_ensure,
    resolve: g.__kyvelix_dom_resolve,
    release: g.__kyvelix_dom_release,
    prune: g.__kyvelix_dom_prune,
    live: g.__kyvelix_dom_live,
    version: g.__kyvelix_dom_version,
    type: g.__kyvelix_dom_type,
    tag: g.__kyvelix_dom_tag,
    attr: g.__kyvelix_dom_attr,
    attrs: g.__kyvelix_dom_attrs,
    text: g.__kyvelix_dom_text,
    parent: g.__kyvelix_dom_parent,
    firstChild: g.__kyvelix_dom_first_child,
    lastChild: g.__kyvelix_dom_last_child,
    nextSibling: g.__kyvelix_dom_next_sibling,
    prevSibling: g.__kyvelix_dom_prev_sibling,
    children: g.__kyvelix_dom_children,
    select: g.__kyvelix_dom_select,
    bulk: g.__kyvelix_dom_bulk,
    root: g.__kyvelix_dom_root
  };
  // The host fns were global `__kyvelix_dom_*` properties; the closure keeps
  // them alive and the page-visible names are removed here (before cdp's
  // KY_SWEEP_JS, which would otherwise move them into its private registry).
  var raw = ['ensure','resolve','release','prune','live','version','type',
    'tag','attr','attrs','text','parent','first_child','last_child',
    'next_sibling','prev_sibling','children','select','bulk','root'];
  for (var i = 0; i < raw.length; i++) {
    try { delete g['__kyvelix_dom_' + raw[i]]; } catch (e) {}
  }
  for (var k in H) {
    if (typeof H[k] !== 'function') {
      throw new Error('DomWrapperBridge: missing host function ' + k);
    }
  }
  var WeakRefCtor = typeof WeakRef === 'function' ? WeakRef : null;
  if (!WeakRefCtor) {
    throw new Error('DomWrapperBridge: this engine has no WeakRef');
  }
  var FinalizationCtor =
    typeof FinalizationRegistry === 'function' ? FinalizationRegistry : null;

  // Wrapper identity metadata: WeakMap keyed by the wrapper object.
  var handleOf = new WeakMap();
  // Identity map: slot -> (generation -> WeakRef(wrapper)).
  var bySlot = new Map();

  function lookup(slot, gen) {
    var m = bySlot.get(slot);
    if (!m) return undefined;
    var entry = m.get(gen);
    if (!entry) return undefined;
    var w = entry.ref.deref();
    if (w === undefined) {
      if (registry) { try { registry.unregister(entry.meta); } catch (e) {} }
      m.delete(gen);
      if (m.size === 0) bySlot.delete(slot);
      return undefined;
    }
    return w;
  }

  function forget(slot, gen, w) {
    var m = bySlot.get(slot);
    if (!m) return;
    var entry = m.get(gen);
    if (!entry) return;
    if (w === undefined || entry.ref.deref() === w) {
      if (registry) { try { registry.unregister(entry.meta); } catch (e) {} }
      m.delete(gen);
      if (m.size === 0) bySlot.delete(slot);
    }
  }

  function onFinalize(meta) {
    var slot = meta.slot;
    var gen = meta.generation;
    var m = bySlot.get(slot);
    if (m) {
      var entry = m.get(gen);
      if (entry) {
        // A newer live wrapper may own the same handle key (the old wrapper
        // died before its cleanup ran); never release under it.
        if (entry.ref.deref() !== undefined) return;
        m.delete(gen);
        if (m.size === 0) bySlot.delete(slot);
      }
    }
    try { registry.unregister(meta); } catch (e) {}
    try { H.release(tok, slot, gen); } catch (e) {}
  }
  var registry = FinalizationCtor ? new FinalizationCtor(onFinalize) : null;

  function wrap(node) {
    if (typeof node !== 'number' || node < 0 || (node >>> 0) !== node) return null;
    var h = H.ensure(tok, node);
    if (h === null || h === undefined) return null;
    var slot = h[0];
    var gen = h[1];
    var existing = lookup(slot, gen);
    if (existing !== undefined) return existing;
    var w = Object.create(proto);
    // The wrapper holds only {slot, generation} (WeakMap keyed by wrapper).
    var meta = { slot: slot, generation: gen };
    handleOf.set(w, meta);
    var m = bySlot.get(slot);
    if (!m) { m = new Map(); bySlot.set(slot, m); }
    m.set(gen, { ref: new WeakRefCtor(w), meta: meta });
    if (registry) {
      // Token = the same small metadata object (NOT the wrapper): QuickJS's
      // FinalizationRegistry strongly marks its unregister token, and a
      // wrapper token would retain the wrapper. A metadata token also lets
      // sweep()/releaseAll() call unregister() to drop entries immediately
      // on engines whose C API never delivers the FR callback (JSC).
      try { registry.register(w, meta, meta); } catch (e) {}
    }
    return w;
  }

  function unwrap(w) {
    var h = handleOf.get(w);
    if (!h) return null;
    return H.resolve(tok, h.slot, h.generation);
  }

  function handleCopy(w) {
    var h = handleOf.get(w);
    return h ? { slot: h.slot, generation: h.generation } : null;
  }

  function release(w) {
    var h = handleOf.get(w);
    if (!h) return false;
    var ok = H.release(tok, h.slot, h.generation);
    if (ok) {
      forget(h.slot, h.generation, w);
    }
    return ok;
  }

  // Deterministic reclamation of handles whose wrapper was collected but
  // whose engine did not deliver a FinalizationRegistry callback (JSC's C
  // API only drains those on a run-loop turn). Safe to call any time; only
  // dead WeakRefs are released. cdp calls this on context teardown and may
  // call it periodically (W424A retention path).
  function sweep() {
    var released = 0;
    var slots = [];
    bySlot.forEach(function (_m, s) { slots.push(s); });
    for (var i = 0; i < slots.length; i++) {
      var s = slots[i];
      var m = bySlot.get(s);
      if (!m) continue;
      var gens = [];
      m.forEach(function (entry, gen) {
        if (entry.ref.deref() === undefined) gens.push(gen);
      });
      for (var j = 0; j < gens.length; j++) {
        var gen = gens[j];
        var entry = m.get(gen);
        if (entry && registry) { try { registry.unregister(entry.meta); } catch (e) {} }
        m.delete(gen);
        try { if (H.release(tok, s, gen)) released++; } catch (e) {}
      }
      if (m.size === 0) bySlot.delete(s);
    }
    return released;
  }

  // Context-teardown path: release every handle this installation minted,
  // WITHOUT calling deref() (a live WeakRef deref can extend the target's
  // lifetime by one GC on JSC). Wrappers become stale; only call this when
  // the realm/document is going away.
  function releaseAll() {
    var released = 0;
    var slots = [];
    bySlot.forEach(function (_m, s) { slots.push(s); });
    for (var i = 0; i < slots.length; i++) {
      var s = slots[i];
      var m = bySlot.get(s);
      if (!m) continue;
      m.forEach(function (entry, gen) {
        if (registry) { try { registry.unregister(entry.meta); } catch (e) {} }
        try { if (H.release(tok, s, gen)) released++; } catch (e) {}
      });
      bySlot.delete(s);
    }
    return released;
  }

  function hOf(w) { return handleOf.get(w) || null; }

  function nodeTypeOf(w) {
    var h = hOf(w);
    if (!h) return 0;
    var t = H.type(tok, h.slot, h.generation);
    return t === null ? 0 : t;
  }

  function sibling(w, primary, fallback) {
    var h = hOf(w);
    if (!h) return null;
    var n = primary(tok, h.slot, h.generation);
    if (n === null && fallback) n = fallback(tok, h.slot, h.generation);
    return n === null ? null : wrap(n);
  }

  var proto = {};
  Object.defineProperties(proto, {
    nodeType: { get: function () { return nodeTypeOf(this); }, enumerable: false },
    nodeName: { get: function () {
      var t = nodeTypeOf(this);
      if (t === 1) {
        var tag = this.localName;
        return tag === null ? '' : String(tag).toUpperCase();
      }
      if (t === 3) return '#text';
      if (t === 7) return 'processinginstruction';
      if (t === 8) return '#comment';
      if (t === 10) {
        var h = hOf(this);
        var name = h ? H.tag(tok, h.slot, h.generation) : null;
        return name === null ? '' : String(name);
      }
      if (t === 11) return '#document-fragment';
      return '';
    }, enumerable: false },
    tagName: { get: function () {
      if (nodeTypeOf(this) !== 1) return null;
      var tag = this.localName;
      return tag === null ? null : String(tag).toUpperCase();
    }, enumerable: false },
    localName: { get: function () {
      var h = hOf(this);
      if (!h) return null;
      var tag = H.tag(tok, h.slot, h.generation);
      return tag === null ? null : String(tag);
    }, enumerable: false },
    nodeValue: { get: function () {
      var t = nodeTypeOf(this);
      if (t !== 3 && t !== 7 && t !== 8) return null;
      var h = hOf(this);
      if (!h) return null;
      var v = H.text(tok, h.slot, h.generation, false);
      return v === null ? null : String(v);
    }, enumerable: false },
    textContent: { get: function () {
      var h = hOf(this);
      if (!h) return null;
      var v = H.text(tok, h.slot, h.generation, false);
      return v === null ? null : String(v);
    }, enumerable: false },
    innerText: { get: function () {
      var h = hOf(this);
      if (!h) return null;
      var v = H.text(tok, h.slot, h.generation, true);
      return v === null ? null : String(v);
    }, enumerable: false },
    parentNode: { get: function () {
      var h = hOf(this);
      if (!h) return null;
      var n = H.parent(tok, h.slot, h.generation);
      return n === null ? null : wrap(n);
    }, enumerable: false },
    parentElement: { get: function () {
      var p = this.parentNode;
      return p !== null && p.nodeType === 1 ? p : null;
    }, enumerable: false },
    firstChild: { get: function () {
      var h = hOf(this);
      if (!h) return null;
      var n = H.firstChild(tok, h.slot, h.generation);
      return n === null ? null : wrap(n);
    }, enumerable: false },
    lastChild: { get: function () {
      var h = hOf(this);
      if (!h) return null;
      var n = H.lastChild(tok, h.slot, h.generation);
      return n === null ? null : wrap(n);
    }, enumerable: false },
    nextSibling: { get: function () { return sibling(this, H.nextSibling, null); }, enumerable: false },
    previousSibling: { get: function () { return sibling(this, H.prevSibling, null); }, enumerable: false },
    childNodes: { get: function () {
      var h = hOf(this);
      if (!h) return [];
      var ids = H.children(tok, h.slot, h.generation);
      if (!ids || ids.length === 0) return [];
      var out = new Array(ids.length);
      for (var i = 0; i < ids.length; i++) out[i] = wrap(ids[i]);
      return out;
    }, enumerable: false },
    children: { get: function () {
      var all = this.childNodes;
      var out = [];
      for (var i = 0; i < all.length; i++) {
        var w = all[i];
        if (w !== null && w.nodeType === 1) out.push(w);
      }
      return out;
    }, enumerable: false },
    firstElementChild: { get: function () {
      var all = this.children;
      return all.length ? all[0] : null;
    }, enumerable: false },
    lastElementChild: { get: function () {
      var all = this.children;
      return all.length ? all[all.length - 1] : null;
    }, enumerable: false },
    nextElementSibling: { get: function () {
      var s = this.nextSibling;
      while (s !== null && s.nodeType !== 1) s = s.nextSibling;
      return s;
    }, enumerable: false },
    previousElementSibling: { get: function () {
      var s = this.previousSibling;
      while (s !== null && s.nodeType !== 1) s = s.previousSibling;
      return s;
    }, enumerable: false },
    __kyvelixVersion: { get: function () {
      var h = hOf(this);
      if (!h) return null;
      var v = H.version(tok, h.slot, h.generation);
      return v === null ? null : v;
    }, enumerable: false }
  });

  proto.getAttribute = function (name) {
    var h = hOf(this);
    if (!h) return null;
    var v = H.attr(tok, h.slot, h.generation, String(name));
    return v === null ? null : String(v);
  };
  proto.hasAttribute = function (name) {
    return this.getAttribute(name) !== null;
  };
  proto.attributes = function () {
    var h = hOf(this);
    if (!h) return [];
    var a = H.attrs(tok, h.slot, h.generation);
    if (!a) return [];
    var out = new Array(a.length);
    for (var i = 0; i < a.length; i++) {
      out[i] = { name: a[i][0], value: a[i][1] };
    }
    return out;
  };
  proto.querySelector = function (selector) {
    var h = hOf(this);
    if (!h) return null;
    var ids = H.select(tok, h.slot, h.generation, String(selector), true);
    return ids && ids.length ? wrap(ids[0]) : null;
  };
  proto.querySelectorAll = function (selector) {
    var h = hOf(this);
    if (!h) return [];
    var ids = H.select(tok, h.slot, h.generation, String(selector), true);
    if (!ids || ids.length === 0) return [];
    var out = new Array(ids.length);
    for (var i = 0; i < ids.length; i++) out[i] = wrap(ids[i]);
    return out;
  };
  proto.bulkRead = function (flags) {
    var h = hOf(this);
    if (!h) return null;
    return H.bulk(tok, h.slot, h.generation, flags | 0);
  };

  var api = {
    installId: tok,
    wrap: wrap,
    unwrap: unwrap,
    handleOf: handleCopy,
    release: release,
    sweep: sweep,
    releaseAll: releaseAll,
    prune: function () { return H.prune(tok); },
    live: function () { return H.live(tok); },
    root: function () {
      var r = H.root(tok);
      return r === null ? null : wrap(r);
    },
    isWrapper: function (w) { return handleOf.has(w); },
    stats: function () {
      var slots = 0;
      bySlot.forEach(function () { slots++; });
      return {
        installId: tok,
        slots: slots,
        live: H.live(tok),
        weakRef: true,
        finalization: registry !== null
      };
    },
    nodeType: {
      ELEMENT: 1, TEXT: 3, PROCESSING_INSTRUCTION: 7, COMMENT: 8,
      DOCUMENT_TYPE: 10, DOCUMENT_FRAGMENT: 11
    },
    BULK_TEXT: 1, BULK_ATTRS: 2, BULK_LINKS: 4, BULK_VISIBLE_ONLY: 8,
    wrapperPrototype: proto
  };
  Object.freeze(api);

  var I = g[Symbol.for('kyvelix.internal')];
  if (!I) { I = Object.create(null); g[Symbol.for('kyvelix.internal')] = I; }
  Object.defineProperty(I, '__kyvelix_dom_bridge', {
    value: api, writable: false, configurable: true, enumerable: false
  });
})();"#;

fn wrapper_runtime_source(install_id: u64) -> String {
    DOM_WRAPPER_RUNTIME_JS.replace("__KY_INSTALL_ID__", &install_id.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runtime_template_carries_the_install_id() {
        let src = wrapper_runtime_source(42);
        assert!(src.contains("var tok = 42;"));
        assert!(!src.contains("__KY_INSTALL_ID__"));
    }

    #[test]
    fn arg_helpers_accept_js_shaped_numbers() {
        // Argument parsing is exercised end-to-end through both backends in
        // tests/w424a_dom_wrapper.rs; here we pin the numeric tolerance for
        // engines that hand numbers back as f64.
        assert_eq!(arg_u64_inner(&Value::from(7u64)), Some(7));
        assert_eq!(arg_u64_inner(&Value::from(7.0f64)), Some(7));
        assert_eq!(arg_u64_inner(&Value::from(7.5f64)), None);
        assert_eq!(arg_u64_inner(&Value::from(-1.0f64)), None);
    }

    fn arg_u64_inner(v: &Value) -> Option<u64> {
        if let Some(n) = v.as_u64() {
            return Some(n);
        }
        let f = v.as_f64()?;
        if f.is_finite() && f >= 0.0 && f.fract() == 0.0 {
            Some(f as u64)
        } else {
            None
        }
    }
}