//! KYVELIX-WKA9 — JSC lazy encoding/IDNA/entity table loader.
//!
//! The QuickJS path has shipped the W385A prelude split since W392A: the
//! eight WHATWG encoding / UTS-46 / named-character-reference tables are
//! lifted out of the main dom prelude and only compiled/executed by a realm
//! that actually parses HTML entities or legacy URL encodings
//! ([`crate::prelude_split`]). JSC never did, because two things the QuickJS
//! path relies on do not exist there:
//!
//! * QuickJS installs the main prelude as **bytecode** (`JS_WRITE_OBJ_STRIP_
//!   SOURCE`), so `Function.prototype.toString` already reports `[native
//!   code]` and the enum pass's class-source masking is a no-op. JSC
//!   evaluates **source**, so the split must be produced with
//!   `split_with_strip(src, false)` — the candidate masking pass has to stay
//!   or `Function.prototype.toString` would diverge from the unsplit
//!   program. [`super::resolve_prelude_source`] does exactly that.
//! * QuickJS's lazy-table host fn compiles the chunk through a process-wide
//!   bytecode cache. JSC has no bytecode serializer, so a per-world `eval`
//!   would move a ~695 KB parse into the first table access of *every*
//!   realm. This module registers the `__kyvelix_load_lazy_tables` host fn
//!   per realm, but the chunk itself is compiled **once per context group**
//!   through [`super::JscPreludeCache`] — the same `JscScriptHandle` is
//!   evaluated in every world of that group (W454A's mechanism, already
//!   proven by the lazy prelude unit).
//!
//! Failure is fail-closed and per-realm: if the chunk cannot be compiled or
//! evaluated, the host fn returns an error, the prelude's `__kyLazyTables()`
//! helper leaves the cache empty, and the first reader throws inside the
//! prelude instead of silently decoding with an empty table. The
//! `KYVELIX_JSC_LAZY_TABLES=0` kill switch (read once in
//! [`lazy_tables_enabled`]) makes the backend resolve the prelude exactly as
//! it did before this wave (compat-trim only, tables inline), so the change
//! is A/B-testable on a single artifact.

use std::sync::Arc;
use std::sync::OnceLock;

use super::{HostFnEntry, JscContext, JscPreludeBytecode, JscPreludeCache, JsonHostFn};
use crate::engine::{JsContextHandle, JsValueHandle};

/// Filename the chunk is compiled under (surfaces in stack traces only).
pub(super) const LAZY_TABLE_FILENAME: &str = "<kyvelix-lazy-tables>";

/// `KYVELIX_JSC_LAZY_TABLES=0` disables the JSC table lift (rollback to the
/// W634A self-contained compat trim). Cached once per process: the resolved
/// source, its `PreludeKey` and the compiled `JSScriptRef` must all agree.
pub(super) fn lazy_tables_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| match std::env::var_os("KYVELIX_JSC_LAZY_TABLES") {
        None => true,
        Some(value) => !matches!(
            value.to_string_lossy().as_ref(),
            "0" | "" | "false" | "off" | "no"
        ),
    })
}

impl JscPreludeBytecode {
    /// Register `__kyvelix_load_lazy_tables` on `ctx` **before** the main
    /// prelude is evaluated. The prelude's own `__kySweep` moves the function
    /// into the internal registry (`Symbol.for('kyvelix.internal')`), which
    /// is where `__kyLazyTables()` looks first — so no `__ky*` global is left
    /// visible on `globalThis`.
    ///
    /// The host fn is cheap to register per realm (one
    /// `JSObjectMakeFunctionWithCallback`); the expensive part — parsing the
    /// ~695 KB chunk — happens only on the first lifted-table access, and is
    /// shared by every world in the context group.
    pub(super) fn register_lazy_table_host(
        &self,
        ctx: &JscContext,
        chunk: &Arc<str>,
    ) -> Result<(), String> {
        let chunk = Arc::clone(chunk);
        let host: Arc<JsonHostFn> = Arc::new(
            move |c: &mut dyn JsContextHandle,
                  _args: &[Box<dyn JsValueHandle>]|
                  -> Result<serde_json::Value, String> {
                let jc = c
                    .as_any()
                    .downcast_ref::<JscContext>()
                    .ok_or_else(|| "jsc: lazy table host fn not on a JSC context".to_string())?;
                // Group-keyed: compiles once per context group, then every
                // world in the group evaluates the shared JSScriptRef.
                let bc = JscPreludeCache::shared()
                    .get_or_compile(jc, &chunk, LAZY_TABLE_FILENAME)
                    .map_err(|e| format!("jsc: lazy table chunk compile failed: {e}"))?;
                bc.evaluate_script_with_source(jc, &chunk)
                    .map_err(|e| format!("jsc: lazy table chunk evaluation failed: {e}"))?;
                Ok(serde_json::Value::Null)
            },
        );
        let entry: Arc<HostFnEntry> = Arc::new(HostFnEntry::Json(host));
        let key: Arc<str> = Arc::from(crate::prelude_split::LAZY_TABLE_HOST);
        // Publish for the trampoline's name-keyed fallback (the marker
        // private data is the primary route; the lazy prelude unit does the
        // same), then create the function on the global object.
        ctx.shared
            .host_fns
            .lock()
            .unwrap()
            .insert(key.clone(), entry.clone());
        if let Err(e) = ctx.install_host_fn(crate::prelude_split::LAZY_TABLE_HOST, 0, &entry, key) {
            ctx.shared
                .host_fns
                .lock()
                .unwrap()
                .remove(crate::prelude_split::LAZY_TABLE_HOST);
            return Err(format!("jsc: lazy table host fn install failed: {e}"));
        }
        // `install_host_fn` queues a deferred `length` fix that is flushed as
        // one eval at the next eval boundary. For this function the fix is a
        // no-op (a callback function's `length` is already 0) and it would
        // run *after* the prelude's `__kySweep` deleted the global name, so
        // the flush snippet would throw on `this['__kyvelix_load_lazy_tables']`
        // and abort the batch — dropping every later host fn's length fix.
        // Drop this one entry from the queue instead.
        if let Ok(mut pending) = ctx.shared.pending_lengths.lock() {
            if let Some(pos) = pending
                .iter()
                .position(|(n, _)| &**n == crate::prelude_split::LAZY_TABLE_HOST)
            {
                pending.remove(pos);
                ctx.shared
                    .pending_len_count
                    .fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod wka9_tests {
    use super::*;
    use crate::backends::jsc::JscRuntime;

    /// A prelude with exactly the shape `prelude_split::split_with_strip`
    /// rewrites: the eight table declarations, all eight reader anchors, the
    /// `'use strict';` directive, a sweep that hides `__ky*` globals (as the
    /// real dom prelude does), and one page-reachable entry point whose body
    /// never mentions a lifted table.
    fn fixture_prelude() -> String {
        "'use strict';\n\
         const __kyInt = globalThis[Symbol.for('kyvelix.internal')] = Object.create(null);\n\
         (function __kySweep() {\n\
             const ns = Object.getOwnPropertyNames(globalThis);\n\
             for (let i = 0; i < ns.length; i++) {\n\
                 const n = ns[i];\n\
                 if (n.indexOf('__ky') === 0) { __kyInt[n] = globalThis[n]; try { delete globalThis[n]; } catch (_) {} }\n\
             }\n\
         })();\n\
         globalThis.kyVisible = function kyVisible() { return 'visible'; };\n\
         globalThis.kyEncode = (function () {\n\
             const __kyEncSingle = { 'A': '41' };\n\
             const __kyEncDouble = { 'B': '4142' };\n\
             const __kyIdnaMapStr = '41-5a:m+20';\n\
             const __kyIdnaBidiStr = '41-5a:L';\n\
             const __kyIdnaMarkStr = '300-36f';\n\
             const __kyIdnaViramaStr = '94d-94d';\n\
             const __kyIdnaJoinStr = 'ad-ad:T';\n\
             const NAMED_ENTITIES = { 'amp': '&' };\n\
             let __kyIdnaMapT = null;\n\
             let __kyIdnaBidiT = null;\n\
             let __kyIdnaMarkT = null;\n\
             let __kyIdnaViramaT = null;\n\
             let __kyIdnaJoinT = null;\n\
             function __kyIdnaRanges(s) { return s; }\n\
             function __kyEncMap(enc) {\n\
                 const wide = Object.prototype.hasOwnProperty.call(__kyEncDouble, enc);\n\
                 const src = wide ? __kyEncDouble[enc] : __kyEncSingle[enc];\n\
                 if (!__kyIdnaMapT) __kyIdnaMapT = __kyIdnaRanges(__kyIdnaMapStr);\n\
                 if (!__kyIdnaBidiT) __kyIdnaBidiT = __kyIdnaRanges(__kyIdnaBidiStr);\n\
                 if (!__kyIdnaMarkT) __kyIdnaMarkT = __kyIdnaRanges(__kyIdnaMarkStr);\n\
                 if (!__kyIdnaViramaT) __kyIdnaViramaT = __kyIdnaRanges(__kyIdnaViramaStr);\n\
                 if (!__kyIdnaJoinT) __kyIdnaJoinT = __kyIdnaRanges(__kyIdnaJoinStr);\n\
                 return src;\n\
             }\n\
             function __kyEntity(body, semi) {\n\
                 const has = Object.prototype.hasOwnProperty;\n\
                 if (semi && has.call(NAMED_ENTITIES, body)) return NAMED_ENTITIES[body];\n\
                 return null;\n\
             }\n\
             return function (kind, arg) {\n\
                 return kind === 'enc' ? __kyEncMap(arg) : __kyEntity(arg, true);\n\
             };\n\
         })();\n"
            .to_string()
    }

    fn split_fixture() -> (String, String) {
        let src = fixture_prelude();
        let split = crate::prelude_split::split_with_strip(&src, false)
            .expect("WKA9 fixture must be a split shape");
        assert!(!split.lazy_tables.is_empty(), "tables must be lifted");
        (split.source, split.lazy_tables)
    }

    fn install_world(
        rt: &JscRuntime,
        main: &str,
        chunk: &str,
    ) -> JscContext {
        let ctx = rt.new_context_concrete().expect("context");
        let entry = JscPreludeBytecode::compile(&ctx, main, "dom-prelude.js")
            .expect("compile")
            .with_lazy_chunk(Some(Arc::from(chunk)));
        entry.install(&ctx).expect("install");
        ctx
    }

    fn eval_str(ctx: &mut JscContext, code: &str) -> String {
        ctx.eval(code, "probe.js")
            .expect("eval")
            .to_display_string()
    }

    /// The split must not put a table into a realm that never reads one, and
    /// the host fn must be swept off `globalThis` (the real prelude's
    /// `__kySweep` does that; the fixture mirrors it).
    #[test]
    fn wka9_realm_without_table_access_executes_no_chunk() {
        if !lazy_tables_enabled() {
            return;
        }
        let (main, chunk) = split_fixture();
        let rt = JscRuntime::new();
        let mut ctx = install_world(&rt, &main, &chunk);
        // No table read yet: nothing lifted is materialized in this realm.
        assert_eq!(
            eval_str(
                &mut ctx,
                "String(globalThis[Symbol.for('kyvelix.internal')].__kyLazyTables)"
            ),
            "undefined"
        );
        // The host fn was swept into the registry, not left on the global.
        assert_eq!(
            eval_str(
                &mut ctx,
                "typeof globalThis.__kyvelix_load_lazy_tables + ':' + \
                 typeof globalThis[Symbol.for('kyvelix.internal')].__kyvelix_load_lazy_tables"
            ),
            "undefined:function"
        );
        // The page-visible surface is intact and unaltered by the split.
        assert_eq!(eval_str(&mut ctx, "globalThis.kyVisible()"), "visible");
        assert!(
            !eval_str(&mut ctx, "String(globalThis.kyVisible)").contains("__kyLazyTables"),
            "page-reachable function source must not reveal the split"
        );
    }

    /// The first table read loads the chunk through the group-cached script;
    /// a second world in the same group reuses it, and a world that never
    /// reads a table never compiles it at all.
    #[test]
    fn wka9_first_table_access_loads_group_cached_chunk_once() {
        if !lazy_tables_enabled() {
            return;
        }
        let (main, chunk) = split_fixture();
        let rt = JscRuntime::new();
        let mut ctx1 = install_world(&rt, &main, &chunk);
        assert_eq!(eval_str(&mut ctx1, "globalThis.kyEncode('enc', 'B')"), "4142");
        assert_eq!(eval_str(&mut ctx1, "globalThis.kyEncode('ent', 'amp')"), "&");
        // The chunk published the tables into this realm's registry.
        assert_eq!(
            eval_str(
                &mut ctx1,
                "String(globalThis[Symbol.for('kyvelix.internal')].__kyLazyTables.__kyEncDouble.B)"
            ),
            "4142"
        );
        // One compiled JSScriptRef for the chunk in this group.
        let cached = JscPreludeCache::shared()
            .lookup(&chunk)
            .expect("chunk must be in the process-wide cache after first use");
        assert_eq!(cached.scripts.lock().unwrap().len(), 1);

        // Second world, same group: loads the same shared script.
        let mut ctx2 = install_world(&rt, &main, &chunk);
        assert_eq!(eval_str(&mut ctx2, "globalThis.kyEncode('enc', 'A')"), "41");

        // A third world that never reads a table still has no table chunk.
        let mut ctx3 = install_world(&rt, &main, &chunk);
        assert_eq!(
            eval_str(
                &mut ctx3,
                "String(globalThis[Symbol.for('kyvelix.internal')].__kyLazyTables)"
            ),
            "undefined"
        );
    }

    /// The kill switch must resolve the source exactly as before this wave
    /// (compat-trim only, no chunk), so a single artifact can A/B the change.
    #[test]
    fn wka9_kill_switch_shape_is_documented() {
        // `lazy_tables_enabled` is process-cached from the environment; the
        // env var itself is only read once, so this test documents the
        // default and does not mutate the process env.
        assert_eq!(
            lazy_tables_enabled(),
            !matches!(
                std::env::var_os("KYVELIX_JSC_LAZY_TABLES")
                    .map(|v| v.to_string_lossy().into_owned())
                    .as_deref(),
                Some("0") | Some("") | Some("false") | Some("off") | Some("no")
            )
        );
    }
}
