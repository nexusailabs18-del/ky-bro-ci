//! KYVELIX-W377A — lazy dom-prelude unit for the QuickJS backend.
//!
//! The W361A lazy-unit install was JavaScriptCore-only: the engine-agnostic
//! `jsrt::install_lazy_prelude_unit` wrapper answered `Err` on a QuickJS
//! world, so the default backend still compiled + executed the whole ~4 MB
//! dom prelude for every world (including script-less `about:blank` tabs).
//!
//! This module mirrors the JSC unit on QuickJS with the same fail-closed
//! contract:
//!   * the memoized W345A scan must find a monolithic `globalThis.NAME = …`
//!     initializer and its helper body must not read the deferred globals;
//!   * the small helper body evaluates eagerly (Tier-1 core);
//!   * a host fn owns the multi-megabyte initializer + the caller's extras
//!     (fp prelude, canvas repair, …) and runs them from Rust source on the
//!     first access to ANY global the initializer defines;
//!   * every gated global gets an enumerable once-getter/setter pair;
//!   * any failure rolls back the getters and returns `Err` so the caller
//!     installs the prelude eagerly.
//!
//! `KYVELIX_JSC_LAZY_PRELUDE=0` (the W334A kill switch, shared across
//! backends) forces the eager fallback without a rebuild.

use crate::engine::JsContextHandle;
use std::sync::Arc;

const LAZY_PRELUDE_ENV: &str = "KYVELIX_JSC_LAZY_PRELUDE";
const LAZY_UNIT_MIN_INITIALIZER: usize = 32_768;

fn lazy_prelude_enabled() -> bool {
    match std::env::var_os(LAZY_PRELUDE_ENV) {
        None => true,
        Some(value) => {
            let value = value.to_string_lossy();
            !(value.is_empty()
                || value == "0"
                || value.eq_ignore_ascii_case("false")
                || value.eq_ignore_ascii_case("off")
                || value.eq_ignore_ascii_case("no"))
        }
    }
}

/// Install the dom prelude as a lazy unit on a QuickJS world.
///
/// Returns the number of gated globals on success; fails closed (after
/// rolling back every getter it installed) on a non-lazy shape, a rejected
/// scan, a disabled kill switch, or any eval failure.
pub fn install_lazy_prelude_unit(
    ctx: &mut dyn JsContextHandle,
    source: &str,
    extras: &[&str],
) -> Result<usize, String> {
    if !lazy_prelude_enabled() {
        return Err(format!(
            "quickjs: lazy prelude unit disabled by {LAZY_PRELUDE_ENV}=0 \
             (fail closed — install the prelude eagerly)"
        ));
    }
    let scan = crate::lazy_prelude_scan(source);
    if scan.assignments.is_empty() {
        return Err(
            "quickjs: no `globalThis.NAME = EXPR` assignments found — source is not a \
             lazy-prelude shape (fail closed — install the prelude eagerly)"
                .to_string(),
        );
    }
    if let Some(reason) = &scan.reject_reason {
        return Err(reason.clone());
    }
    // KYVELIX-W697A: names only — the unit SOURCE is memoized process-wide
    // (one `Arc<str>`, built on first world) instead of a per-world 4 MB
    // initializer clone + a fresh `String` grown by repeated `realloc`.
    let large_names: Vec<String> = scan
        .large_assignments()
        .map(|(name, _)| name.to_string())
        .collect();
    if large_names.is_empty() {
        return Err(format!(
            "quickjs: no lazy unit — every initializer is smaller than {LAZY_UNIT_MIN_INITIALIZER} B \
             (use the per-assignment path)"
        ));
    }

    // 1. Tier-1 helper body first: the initializer references its top-level
    // helpers at runtime and the gated getters must not be installed onto a
    // half-built realm.
    if !scan.body.trim().is_empty() {
        ctx.eval_and_run_jobs(&scan.body, "<quickjs-lazy-unit-body>")
            .map_err(|e| {
                format!(
                    "quickjs: lazy prelude unit helper body failed to evaluate: {e} \
                     (fail closed — install the prelude eagerly)"
                )
            })?;
    }

    // 2. Gate every global the deferred initializer defines plus the large
    // assignments' own names.
    let mut names: Vec<String> = scan.triggers.clone();
    for name in &large_names {
        if !names.iter().any(|n| n == name) {
            names.push(name.clone());
        }
    }
    if names.is_empty() {
        return Err(
            "quickjs: lazy prelude unit has no gated globals (fail closed — install the \
             prelude eagerly)"
                .to_string(),
        );
    }

    // 3. Deferred unit behind a host fn: the multi-megabyte initializer and
    // the post-surface extras are never compiled at install time.
    let seq = NEXT_SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let host_name = format!("__kyvelix_lazy_unit_{seq}");
    let flag_key = format!("__kyLazyUnit{seq}");
    let settle_key = format!("__kySettle{seq}");
    let settle_for_fn = settle_key.clone();
    let owned_extras: Vec<String> = extras.iter().map(|s| (*s).to_string()).collect();
    // KYVELIX-W697A: the deferred-unit source is an `Arc<str>` shared by
    // every world in the process (memoized on the W345A scan), so the unit
    // host fn no longer rebuilds ~4 MB of source per world.
    let unit_source: std::sync::Arc<str> = scan.lazy_unit_source();
    let unit_fn = move |c: &mut dyn JsContextHandle,
                        _args: &[Box<dyn crate::engine::JsValueHandle>]|
          -> Result<serde_json::Value, String> {
        // KYVELIX-W377A: install the deferred unit from the process-wide
        // bytecode cache (compile once per persona/process, then
        // `JS_ReadObject` + `JS_EvalFunction`).
        crate::snapshot::install_cached(c, &unit_source, "<quickjs-lazy-unit>")
            .map_err(|e| format!("quickjs: lazy prelude unit evaluation failed: {e}"))?;
        // KYVELIX-W394A: settle gated names before extras (fp wraps getter
        // globals; settle to pre-lazy descriptors first).
        let settle_js = format!(
            "(function(){{var I=globalThis[Symbol.for('kyvelix.internal')];var f=I&&I[{}];if(typeof f==='function')f.call(globalThis);}})()",
            serde_json::to_string(&settle_for_fn).unwrap_or_else(|_| "\"\"".to_string())
        );
        c.eval_and_run_jobs(&settle_js, "<quickjs-lazy-unit-settle>")
            .map_err(|e| format!("quickjs: lazy prelude unit settle failed: {e}"))?;
        let mut extras_unit = String::with_capacity(1 << 16);
        for extra in &owned_extras {
            extras_unit.push_str(extra);
            extras_unit.push_str(";\n");
        }
        if !extras_unit.is_empty() {
            crate::snapshot::install_cached(c, &extras_unit, "<quickjs-lazy-unit-extras>")
                .map_err(|e| format!("quickjs: lazy prelude unit extras failed: {e}"))?;
        }
        Ok(serde_json::Value::Null)
    };
    ctx.register_fn(&host_name, 0, Box::new(unit_fn))
        .map_err(|e| format!("quickjs: lazy unit host fn install failed: {e}"))?;

    // 4. One install script gates every name. The W356A regression guard:
    // cdp calls `__kyInt.__kyvelix_load_document` during navigation, and on
    // the eager path it exists because the prelude just ran. With the prelude
    // deferred, forward the call to the unit first so the real function (and
    // the document it builds) exists before cdp reads its entries.
    let names_json = serde_json::to_string(&names).unwrap_or_else(|_| "[]".to_string());
    let host_json = serde_json::to_string(&host_name).unwrap_or_else(|_| "\"\"".to_string());
    let key_json = serde_json::to_string(&flag_key).unwrap_or_else(|_| "\"\"".to_string());
    let settle_json = serde_json::to_string(&settle_key).unwrap_or_else(|_| "\"\"".to_string());
    let snippet = format!(
        "(function (names, hostName, flagKey, settleKey) {{\
         const SYM = Symbol.for('kyvelix.internal');\
         const reg = this[SYM] || (this[SYM] = Object.create(null));\
         const unit = this[hostName];\
         try {{ delete this[hostName]; }} catch (e) {{}}\
         const runUnit = function () {{\
           unit();\
           try {{ delete reg[settleKey]; }} catch (_) {{}}\
           try {{\
             const b = reg.__kyGlobalBaseline;\
             if (Array.isArray(b)) {{\
               const have = Object.create(null);\
               for (let i = 0; i < b.length; i++) have[b[i]] = 1;\
               const ns = Object.getOwnPropertyNames(globalThis);\
               for (let i = 0; i < ns.length; i++) {{\
                 const k = ns[i];\
                 if (!have[k] && k !== '__kyGlobalBaseline' && k.indexOf('__ky') !== 0) b.push(k);\
               }}\
             }}\
           }} catch (_) {{}}\
         }};\
         if (typeof reg.__kyvelix_load_document !== 'function') {{\
           const fwd = function () {{\
             if (!reg[flagKey]) {{ reg[flagKey] = true; runUnit(); }}\
             const fn = reg.__kyvelix_load_document;\
             if (typeof fn === 'function' && fn !== fwd) return fn.apply(this, arguments);\
             return '[]';\
           }};\
           reg.__kyvelix_load_document = fwd;\
         }}\
         const saved = Object.create(null);\
         const getters = Object.create(null);\
         for (const n of names) {{\
           const prev = Object.getOwnPropertyDescriptor(this, n);\
           if (prev) saved[n] = prev;\
           const getter = function () {{\
             const r = this[SYM] || (this[SYM] = Object.create(null));\
             if (!r[flagKey]) {{\
               r[flagKey] = true;\
               try {{ runUnit(); }} catch (e) {{ r[flagKey] = false; throw e; }}\
             }}\
             const p = saved[n];\
             const d = Object.getOwnPropertyDescriptor(this, n);\
             if (d && 'value' in d) return d.value;\
             if (d && d.get === getter) {{\
               if (p) Object.defineProperty(this, n, p);\
               else Object.defineProperty(this, n, {{ value: undefined, writable: true, enumerable: true, configurable: true }});\
               if (p) {{\
                 if ('value' in p) return p.value;\
                 if (typeof p.get === 'function') return p.get.call(this);\
               }}\
               return undefined;\
             }}\
             if (p) {{\
               if ('value' in p) return p.value;\
               if (typeof p.get === 'function') return p.get.call(this);\
             }}\
             return undefined;\
           }};\
           getters[n] = getter;\
           Object.defineProperty(this, n, {{\
             configurable: true, enumerable: true,\
             get: getter,\
             set: function (v) {{\
               Object.defineProperty(this, n, {{ value: v, writable: true, enumerable: true, configurable: true }});\
             }}\
           }});\
         }}\
         reg[settleKey] = function () {{\
           for (const n of names) {{\
             const g = getters[n];\
             const d = Object.getOwnPropertyDescriptor(this, n);\
             if (d && d.get === g) {{\
               const p = saved[n];\
               if (p) Object.defineProperty(this, n, p);\
               else {{\
                 try {{ delete this[n]; }} catch (_) {{\
                   Object.defineProperty(this, n, {{ value: undefined, writable: true, enumerable: true, configurable: true }});\
                 }}\
               }}\
             }}\
           }}\
         }};\
       }}).call(this, {names}, {host}, {key}, {settle});",
        names = names_json,
        host = host_json,
        key = key_json,
        settle = settle_json,
    );
    if let Err(e) = ctx.eval_and_run_jobs(&snippet, "<quickjs-lazy-unit-install>") {
        // Roll back: no half-lazy prelude.
        let mut delete_js = String::from("(function(){");
        for name in &names {
            let nj = serde_json::to_string(name).unwrap_or_else(|_| "\"\"".to_string());
            delete_js.push_str("try{delete this[");
            delete_js.push_str(&nj);
            delete_js.push_str("];}catch(_){}");
        }
        let hj = serde_json::to_string(&host_name).unwrap_or_else(|_| "\"\"".to_string());
        delete_js.push_str("try{delete this[");
        delete_js.push_str(&hj);
        delete_js.push_str("];}catch(_){}");
        delete_js.push_str("}).call(this);");
        let _ = ctx.eval_and_run_jobs(&delete_js, "<quickjs-lazy-unit-rollback>");
        return Err(format!(
            "quickjs: lazy prelude unit install failed ({e}; rolled back {} getters) — \
             fail closed, install the prelude eagerly",
            names.len()
        ));
    }
    Ok(names.len())
}

static NEXT_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Debug helper: the env kill switch, shared with the JSC installer.
pub fn lazy_unit_enabled() -> bool {
    lazy_prelude_enabled()
}

#[allow(dead_code)]
fn _assert_send_sync() {
    fn check<T: Send + Sync>() {}
    check::<Arc<()>>();
}
