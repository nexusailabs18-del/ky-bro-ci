//! KYVELIX-W767A — the global namespace must not advertise the engine.
//!
//! Two defects W763A's fingerprint gate (`globals-no-leak`) found on the
//! newest artifact, and the invariants that keep them out:
//!
//! 1. **Trusted-input hooks published by name.** The dom prelude exposed
//!    `__kyvelix_hit_test` and `__kyTrustedDispatch` on the Window prototype
//!    layer (QuickJS) or as non-configurable own props of `globalThis`
//!    (JavaScriptCore, where the prototype swap throws — W296A). One line
//!    detected the engine: `'__kyvelix_hit_test' in window`. On JSC the
//!    props cannot be deleted after the fact (measured on the `9b06a2d1`
//!    artifact: `delete` returns false, `configurable: false`), so jsrt's
//!    engine extras now *refuse* the definition: the guard in
//!    `engine_extras.js` wraps `Object.defineProperty`/`Reflect.defineProperty`
//!    while the world installs and redirects a hidden name defined on the
//!    global object (or its prototype layer) into the internal registry
//!    `globalThis[Symbol.for('kyvelix.internal')]` — the channel the hooks
//!    already use internally. The internal dispatch path is unchanged.
//!
//! 2. **A global with a `~` in its name** (`NodeIteratorNod~eList`, plus 30
//!    siblings) from the prelude's Tier-2 once-getter name table, whose
//!    line boundaries lost their `|` separator. The engine-side invariant
//!    is "never publish a global whose name is not a JS identifier"; the
//!    guard refuses and records them. The table itself is cdp-owned — see
//!    `w767a_prelude_tier2_table_names_are_identifiers` below.
//!
//! These tests install the **real** dom prelude (`include_str!`) into a bare
//! QuickJS realm, exactly like `w356a_trusted_hooks.rs`, so they fail if the
//! guard, the prelude's final sweep, or the registry contract drifts.

/// The real cdp dom prelude — the exact source the engine installs.
const DOM_PRELUDE: &str = include_str!("../../cdp/src/prelude.js");

/// Install the real prelude in a bare QuickJS realm (the W356A shape).
fn world() -> Box<dyn jsrt::engine::JsContextHandle> {
    use jsrt::engine::{JsEngine, RuntimeOptions};
    let mut ctx = jsrt::backends::quickjs::QuickJsEngine
        .new_runtime(RuntimeOptions::default())
        .expect("quickjs runtime")
        .new_context()
        .expect("quickjs context");
    ctx.eval_and_run_jobs(
        "(function () { \
         const noop = function () {}; \
         globalThis.setTimeout = noop; globalThis.clearTimeout = noop; \
         globalThis.setInterval = noop; globalThis.clearInterval = noop; \
         globalThis.requestAnimationFrame = noop; globalThis.cancelAnimationFrame = noop; \
         })();",
        "w767a-timers.js",
    )
    .expect("timer stubs");
    ctx.eval_and_run_jobs(DOM_PRELUDE, "dom-prelude.js")
        .expect("the eager dom-prelude install must succeed");
    // cdp's next step after the dom prelude install is
    // `DICT_LINK_HELPERS_JS`, which probes `typeof g.__kyDocOriginFor` (and
    // the two siblings) so their self-deleting accessors retire. Reproduce
    // it here so the realm matches the production order.
    ctx.eval_and_run_jobs(
        "(function(){var a=typeof globalThis.__kyDocOriginFor;\
         var b=typeof globalThis.__kyResolveReferrerUrl;\
         var c=typeof globalThis.__kyCspReferrerPolicy;return a+b+c;})()",
        "w767a-dict-link-probe.js",
    )
    .expect("the dict-link probe must run");
    ctx
}

fn probe(ctx: &mut dyn jsrt::engine::JsContextHandle, expr: &str) -> String {
    let code = format!("JSON.stringify(String({expr}))");
    let value = ctx
        .eval_and_run_jobs(&code, "w767a-probe.js")
        .unwrap_or_else(|e| panic!("eval failed for `{expr}`: {e}"));
    match value.to_json().as_str() {
        Some(s) => s.to_string(),
        None => panic!("no JSON string for `{expr}`"),
    }
}

/// The engine extras unit (the guard) must be live: without it the hooks are
/// published by name and every assertion below is meaningless.
fn assert_extras_live(ctx: &mut dyn jsrt::engine::JsContextHandle) {
    assert_eq!(
        probe(
            ctx,
            "globalThis[Symbol.for('kyvelix.internal')] && \
             globalThis[Symbol.for('kyvelix.internal')].__kyEngineExtras === 1"
        ),
        "\"true\"",
        "engine extras are not installed in this realm (KYVELIX_ENGINE_EXTRAS=0?)"
    );
}

// -------------------------------------------------------------------
// 1. the two trusted-input hooks are registry-only
// -------------------------------------------------------------------

#[test]
fn w767a_trusted_hooks_are_not_reachable_by_name() {
    let mut ctx = world();
    assert_extras_live(&mut ctx);

    for name in ["__kyvelix_hit_test", "__kyTrustedDispatch"] {
        assert_eq!(
            probe(&mut ctx, &format!("('{name}' in globalThis)")),
            "\"false\"",
            "`{name}` must not be reachable via `in` on the window (W763A globals-no-leak)"
        );
        assert_eq!(
            probe(&mut ctx, &format!("typeof globalThis['{name}']")),
            "\"undefined\"",
            "`{name}` must not resolve by name"
        );
        assert_eq!(
            probe(
                &mut ctx,
                &format!(
                    "Object.keys(globalThis).indexOf('{name}') >= 0 || \
                     Object.getOwnPropertyNames(globalThis).indexOf('{name}') >= 0"
                )
            ),
            "\"false\"",
            "`{name}` must not be an own (or enumerable) key of the window"
        );
    }
    assert_eq!(
        probe(
            &mut ctx,
            "Object.getOwnPropertyNames(globalThis).filter(function (n) { return n.indexOf('__ky') === 0; }).length"
        ),
        "\"0\"",
        "no `__ky*` own props on the window after the prelude install"
    );
    assert_eq!(
        probe(&mut ctx, "Object.keys(globalThis).filter(function (n) { return n.indexOf('__ky') === 0; }).length"),
        "\"0\"",
        "no `__ky*` enumerable keys on the window after the prelude install"
    );
    // The three W381A dict-link helpers are self-deleting accessors: they
    // exist only until cdp's `DICT_LINK_HELPERS_JS` probe reads them (the
    // probe above), and must be gone afterwards — no own prop, no `in`.
    assert_eq!(
        probe(
            &mut ctx,
            "['__kyDocOriginFor','__kyResolveReferrerUrl','__kyCspReferrerPolicy'].filter(function (n) { return n in globalThis; }).length"
        ),
        "\"0\"",
        "the dict-link helper accessors must retire after their probe"
    );
    assert_eq!(
        probe(
            &mut ctx,
            "['__kyDocOriginFor','__kyResolveReferrerUrl','__kyCspReferrerPolicy'].every(function (n) { return typeof globalThis[Symbol.for('kyvelix.internal')][n] === 'function'; })"
        ),
        "\"true\"",
        "the dict-link helpers must stay reachable through the registry"
    );
}

#[test]
fn w767a_internal_dispatch_still_works_through_the_registry() {
    let mut ctx = world();
    assert_extras_live(&mut ctx);

    // Both hooks live on the internal registry...
    assert_eq!(
        probe(
            &mut ctx,
            "(function(){var I=globalThis[Symbol.for('kyvelix.internal')];return (I && typeof I.__kyvelix_hit_test === 'function' && typeof I.__kyTrustedDispatch === 'function');})()"
        ),
        "\"true\"",
        "the trusted hooks must stay reachable through globalThis[Symbol.for('kyvelix.internal')]"
    );
    // ...and no leftover was recorded (the guard prevented every definition).
    assert_eq!(
        probe(
            &mut ctx,
            "String(globalThis[Symbol.for('kyvelix.internal')].__kyHookLeaks)"
        ),
        "\"undefined\"",
        "no hook may survive on the window chain"
    );

    // The trusted dispatch really dispatches (isTrusted === true) — this is
    // the WPT testdriver shim's path (testkit wpt_server.rs), now registry
    // based.
    let dispatched = probe(
        &mut ctx,
        "(function(){var I=globalThis[Symbol.for('kyvelix.internal')];\
          var el=document.createElement('div');var got=-1;\
          el.addEventListener('ping',function(e){got=(e&&e.isTrusted===true)?1:0;});\
          var ret=false;try{ret=I.__kyTrustedDispatch(el,new Event('ping'))===true;}catch(e){return 'ERR:'+e;}\
          return ret+'/'+got;})()",
    );
    assert_eq!(
        dispatched, "\"true/1\"",
        "the registry hook must dispatch a TRUSTED event (ret/isTrusted)"
    );

    // The hit test answers (null or an element) without throwing.
    let hit = probe(
        &mut ctx,
        "(function(){var I=globalThis[Symbol.for('kyvelix.internal')];\
          try{var el=I.__kyvelix_hit_test(3,3);return (el===null||typeof el==='object')?'ok':'bad:'+typeof el;}catch(e){return 'ERR:'+e;}})()",
    );
    assert_eq!(
        hit, "\"ok\"",
        "the registry hit test must answer without throwing"
    );
}

// -------------------------------------------------------------------
// 2. the namespace carries no non-identifier name
// -------------------------------------------------------------------

#[test]
fn w767a_window_namespace_has_no_junk_identifiers() {
    let mut ctx = world();
    assert_extras_live(&mut ctx);

    let junk = probe(
        &mut ctx,
        "(function(){var re=/^[A-Za-z_$][A-Za-z0-9_$]*$/;\
          var names=Object.getOwnPropertyNames(globalThis).concat(Object.keys(globalThis));\
          var bad=[];for(var i=0;i<names.length;i++){if(typeof names[i]==='string'&&!re.test(names[i])&&bad.indexOf(names[i])<0)bad.push(names[i]);}\
          return bad.join(',');})()",
    );
    assert_eq!(
        junk, "\"\"",
        "the window must not expose a global whose name is not a JS identifier"
    );

    // The guard refuses such a name even when it is defined later (the exact
    // shape of the prelude's broken Tier-2 table), and it is observable.
    assert_eq!(
        probe(
            &mut ctx,
            "(function(){Object.defineProperty(globalThis,'Evil~Name',{value:1,enumerable:true,configurable:true});\
              return ('Evil~Name' in globalThis) + '/' + Object.getOwnPropertyNames(globalThis).indexOf('Evil~Name');})()"
        ),
        "\"false/-1\"",
        "a non-identifier global must be refused"
    );
    assert_eq!(
        probe(
            &mut ctx,
            "String((globalThis[Symbol.for('kyvelix.internal')].__kyBadGlobalNames||[]).indexOf('Evil~Name') >= 0)"
        ),
        "\"true\"",
        "refused global names must be recorded for diagnostics"
    );

    // ...and ordinary definitions are untouched: an odd name on a plain
    // object is legal (Chrome allows it), a normal window global works, and a
    // non-ASCII (Unicode) identifier is still an identifier.
    assert_eq!(
        probe(
            &mut ctx,
            "(function(){var o={};Object.defineProperty(o,'a-b',{value:7,enumerable:true});\
              Object.defineProperty(globalThis,'w767aLegitGlobal',{value:5,enumerable:true,configurable:true});\
              Object.defineProperty(globalThis,'w767aCaf\\u00e9',{value:9,enumerable:true,configurable:true});\
              return o['a-b']+'/'+globalThis.w767aLegitGlobal+'/'+globalThis['w767aCaf\\u00e9'];})()"
        ),
        "\"7/5/9\"",
        "the guard must not block legal definitions outside the global namespace"
    );
}

/// KYVELIX-WKA2 — a non-identifier global name is a legal Window property.
///
/// Two families are installed by the dom prelude through
/// `Object.defineProperty(globalThis, …)` and both are observable in Chrome:
///
/// * **array indices** — the window's own indexed properties are its child
///   browsing contexts (`window[0] === frames[0]`, `0 in window` is true;
///   `__kyDefineNamedProp`). The W767A guard refused them, so `window[0]` /
///   `window[1]` were `undefined` on every page with frames and
///   `__kyBadGlobalNames` recorded `["0","1"]` (measured on the `08539618`
///   artifact, extras ON vs OFF). WPT
///   `dom/nodes/insertion-removing-steps/frame-post-connection-steps` failed
///   on `assert_equals(win[0], frame.contentWindow)` because of it.
/// * **named access** — `window['a-b']` / `window['x.y']` / `window['n:m']`
///   resolve to the element with that `id`/`name` (`'a-b' in window` is true
///   in Chrome). The same guard refused them too (measured: extras ON
///   answered `'a-b' in window` = false and recorded `["a-b","x.y","n:m"]`,
///   extras OFF answered true/true/true).
///
/// Only the W763A lost-separator signature (a `~` in the name) stays refused
/// — see `w767a_window_namespace_has_no_junk_identifiers`.
#[test]
fn wka2_indexed_and_named_access_globals_are_not_refused() {
    let mut ctx = world();
    assert_extras_live(&mut ctx);

    // An array index lands as a real own property and reads back.
    assert_eq!(
        probe(
            &mut ctx,
            "(function(){Object.defineProperty(globalThis,'0',{configurable:true,enumerable:true,\
             get:function(){return 7;}});\
             var d=Object.getOwnPropertyDescriptor(globalThis,'0');\
             return ('0' in globalThis)+'/'+globalThis[0]+'/'+(typeof d.get==='function')+'/'+d.enumerable;})()"
        ),
        "\"true/7/true/true\"",
        "an array-index global must be installed like any other own property"
    );
    // ...and `delete` still works, so the dom prelude can retire it when the
    // frame goes away (`assert_false(0 in win)` in the WPT test).
    assert_eq!(
        probe(
            &mut ctx,
            "(function(){var ok=delete globalThis[0];return ok+'/'+('0' in globalThis);})()"
        ),
        "\"true/false\"",
        "an array-index global must be deletable (frame removal retires it)"
    );
    // Named-access names (hyphen / dot / colon / leading zero) are legal too.
    assert_eq!(
        probe(
            &mut ctx,
            "(function(){['a-b','x.y','n:m','01','4294967295'].forEach(function(n){\
             Object.defineProperty(globalThis,n,{configurable:true,enumerable:true,\
             get:function(){return n;},set:function(v){}});});\
             return ['a-b','x.y','n:m','01','4294967295'].filter(function(n){return n in globalThis;}).length;})()"
        ),
        "\"5\"",
        "named-access global names must not be refused"
    );
    // The `~` signature is still refused and recorded.
    assert_eq!(
        probe(
            &mut ctx,
            "(function(){Object.defineProperty(globalThis,'Evil~Name',{value:1,configurable:true});\
             return ('Evil~Name' in globalThis)+'/'+\
             String((globalThis[Symbol.for('kyvelix.internal')].__kyBadGlobalNames||[]).indexOf('Evil~Name') >= 0);})()"
        ),
        "\"false/true\"",
        "the W763A lost-separator signature must stay refused and recorded"
    );
}

/// The 31 junk names come from one cdp-owned defect (see the ignored test
/// below): the prelude's Tier-2 name table lost the `|` at every line
/// boundary, so `NodeIt~erator` + `Nod~eList` becomes one token and
/// `replace('~','')` leaves `NodeIteratorNod~eList`. The guard refuses them
/// (so the window is clean), and this pins the count so the defect cannot
/// grow silently — it must drop to 0 when cdp fixes the table.
#[test]
fn w767a_refused_junk_globals_are_the_known_prelude_table_defect() {
    let mut ctx = world();
    assert_extras_live(&mut ctx);
    let bad = probe(
        &mut ctx,
        "String((globalThis[Symbol.for('kyvelix.internal')].__kyBadGlobalNames||[]).length)",
    );
    assert!(
        bad == "\"0\"" || bad == "\"31\"",
        "expected 0 (cdp table fixed) or the known 31 (crates/cdp/src/prelude.js:59080 \
         missing `|` between 'NodeIt~erator' and 'Nod~eList' — 32 line boundaries), got {bad}"
    );
    assert_eq!(
        probe(
            &mut ctx,
            "String((globalThis[Symbol.for('kyvelix.internal')].__kyBadGlobalNames||[]).every(function (n) { return n.indexOf('~') >= 0; }))"
        ),
        "\"true\"",
        "every refused name must be a `~`-bearing table token"
    );
}

// -------------------------------------------------------------------
// 3. the JSC arm — the backend where the publication cannot be undone
// -------------------------------------------------------------------

#[cfg(feature = "backend-jsc")]
mod jsc_arm {
    use jsrt::backends::jsc::{JscContext, JscEngine, JscRuntime};
    use jsrt::engine::{JsContextHandle, JsEngine};

    /// A concrete JSC world with the Web API registry installed (the CDP call
    /// order, copied from `w356a_trusted_hooks.rs`).
    fn mk() -> JscContext {
        let engine = JscEngine::new().expect("JscEngine::new");
        let mut ctx = JscRuntime::new()
            .new_context_concrete()
            .expect("new_context_concrete");
        engine.create_web_api_registry().register_all(&mut ctx);
        ctx.eval_and_run_jobs(
            "(function () { \
             const noop = function () {}; \
             globalThis.setTimeout = noop; globalThis.clearTimeout = noop; \
             globalThis.setInterval = noop; globalThis.clearInterval = noop; \
             globalThis.requestAnimationFrame = noop; globalThis.cancelAnimationFrame = noop; \
             })();",
            "w767a-timers.js",
        )
        .expect("timer stubs");
        ctx
    }

    fn p(ctx: &mut dyn JsContextHandle, expr: &str) -> String {
        let code = format!("JSON.stringify(String({expr}))");
        let value = ctx
            .eval_and_run_jobs(&code, "w767a-probe.js")
            .unwrap_or_else(|e| panic!("eval failed for `{expr}`: {e}"));
        match value.to_json().as_str() {
            Some(s) => s.to_string(),
            None => panic!("no JSON string for `{expr}`"),
        }
    }

    /// JavaScriptCore refuses to re-parent the global object (W296A), so
    /// before W767A the two hooks became **non-configurable own props** of
    /// `globalThis` there — permanently page-detectable (`delete` returns
    /// false). The engine-extras guard prevents the definition, so the JSC
    /// world must be as clean as the QuickJS one, and the internal dispatch
    /// must still work through the registry.
    #[test]
    fn w767a_jsc_world_hides_the_trusted_hooks() {
        let mut ctx = mk();
        assert_eq!(
            p(
                &mut ctx,
                "globalThis[Symbol.for('kyvelix.internal')] && \
                         globalThis[Symbol.for('kyvelix.internal')].__kyEngineExtras === 1"
            ),
            "\"true\"",
            "engine extras (the W767A guard) must be installed on JSC"
        );
        ctx.eval_and_run_jobs(super::DOM_PRELUDE, "dom-prelude.js")
            .expect("the eager dom-prelude install must succeed on JSC");
        ctx.eval_and_run_jobs(
            "(function(){var a=typeof globalThis.__kyDocOriginFor;\
             var b=typeof globalThis.__kyResolveReferrerUrl;\
             var c=typeof globalThis.__kyCspReferrerPolicy;return a+b+c;})()",
            "w767a-dict-link-probe.js",
        )
        .expect("the dict-link probe must run");

        assert_eq!(
            p(&mut ctx, "('__kyvelix_hit_test' in globalThis) + '/' + ('__kyTrustedDispatch' in globalThis)"),
            "\"false/false\"",
            "the hooks must not be reachable via `in` on JSC (where they used to be \
             non-configurable own props)"
        );
        assert_eq!(
            p(
                &mut ctx,
                "Object.getOwnPropertyNames(globalThis).filter(function (n) { return n.indexOf('__ky') === 0; }).length"
            ),
            "\"0\"",
            "no `__ky*` own props on the JSC window"
        );
        assert_eq!(
            p(&mut ctx, "typeof globalThis.__kyvelix_hit_test + '/' + typeof globalThis.__kyTrustedDispatch"),
            "\"undefined/undefined\"",
            "the hooks must not resolve by name on JSC"
        );
        assert_eq!(
            p(
                &mut ctx,
                "(function(){var I=globalThis[Symbol.for('kyvelix.internal')];\
                  return (I && typeof I.__kyvelix_hit_test === 'function' && typeof I.__kyTrustedDispatch === 'function');})()"
            ),
            "\"true\"",
            "the registry must carry both hooks on JSC"
        );
        assert_eq!(
            p(
                &mut ctx,
                "String(globalThis[Symbol.for('kyvelix.internal')].__kyHookLeaks)"
            ),
            "\"undefined\"",
            "no hook may survive on the JSC window chain"
        );
        assert_eq!(
            p(
                &mut ctx,
                "(function(){var re=/^[A-Za-z_$][A-Za-z0-9_$]*$/;\
                  var names=Object.getOwnPropertyNames(globalThis).concat(Object.keys(globalThis));\
                  var bad=[];for(var i=0;i<names.length;i++){if(typeof names[i]==='string'&&!re.test(names[i])&&bad.indexOf(names[i])<0)bad.push(names[i]);}\
                  return bad.join(',');})()"
            ),
            "\"\"",
            "the JSC window must not expose a non-identifier global"
        );
    }
}

// -------------------------------------------------------------------
// 4. the cdp-owned Tier-2 table (fixed in cdp, pinned here)
// -------------------------------------------------------------------

/// Every name in the prelude's Tier-2 once-getter table must be a JS
/// identifier. **Fixed in cdp** (W772A restored the 32 missing `|` line
/// separators at `crates/cdp/src/prelude.js` 59067–59100, and W777A
/// regenerated both bytecode blobs), so this is no longer `#[ignore]`d:
/// a fused token such as `NodeIteratorNod~eList` would mean the table shape
/// regressed. The parser joins `__KY_T2_A` and `__KY_T2_B` with the same
/// explicit `'|'` the runtime uses (W777A) — without it the A/B boundary
/// (`Ra~nge` + `Readabl~eStream`) fuses into one bogus token.
#[test]
fn w767a_prelude_tier2_table_names_are_identifiers() {
    let bad = tier2_table_bad_names(DOM_PRELUDE);
    assert!(
        bad.is_empty(),
        "the Tier-2 table must only carry identifier names, got {}: {}",
        bad.len(),
        bad.join(", ")
    );
}

/// Concatenate every single-quoted literal in `region` (the table chunks are
/// `'…'` runs joined with `+`; a `|` inside a chunk is a name separator, the
/// chunk boundaries carry no separator of their own).
fn quoted_literals(region: &str) -> String {
    let mut out = String::new();
    let mut in_str = false;
    for ch in region.chars() {
        match ch {
            '\'' => in_str = !in_str,
            c if in_str => out.push(c),
            _ => {}
        }
    }
    out
}

/// Parse the `__KY_T2_A` / `__KY_T2_B` tables out of the prelude source and
/// return the installed names that are not JS identifiers.
fn tier2_table_bad_names(src: &str) -> Vec<String> {
    let start = match src.find("const __KY_T2_A") {
        Some(i) => i,
        None => return vec!["<__KY_T2_A not found>".to_string()],
    };
    let end = match src[start..].find("(function __kyTier2Once") {
        Some(i) => start + i,
        None => return vec!["<__kyTier2Once not found>".to_string()],
    };
    let region = &src[start..end];
    // Collect the single-quoted literals of the two concatenations.
    //
    // KYVELIX-W777A: the runtime joins the two tables with an explicit `'|'`
    // — `const __parts = (__KY_T2_A + '|' + __KY_T2_B).split('|')` — so the
    // parser must join them the same way. Concatenating the literals of both
    // tables verbatim fused the A/B boundary into one bogus token
    // (`Ra~nge` + `Readabl~eStream` → `RangeReadabl~eStream`) and made this
    // test fail on a table that is correct.
    let (a_part, b_part) = match region.find("const __KY_T2_B") {
        Some(i) => (&region[..i], &region[i..]),
        None => (region, ""),
    };
    let mut table = quoted_literals(a_part);
    if !b_part.is_empty() {
        table.push('|');
        table.push_str(&quoted_literals(b_part));
    }
    let mut bad = Vec::new();
    for token in table.split('|') {
        let name = token.replacen('~', "", 1);
        if name.is_empty() {
            continue;
        }
        let mut chars = name.chars();
        let head_ok = chars
            .next()
            .map(|c| c.is_ascii_alphabetic() || c == '_' || c == '$')
            .unwrap_or(false);
        let rest_ok = name
            .chars()
            .skip(1)
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$');
        if !head_ok || !rest_ok {
            bad.push(name);
        }
    }
    bad
}

/// The parser above must be able to see the table at all (guards against a
/// rename making the ignored test vacuous).
#[test]
fn w767a_tier2_table_is_parsable() {
    let start = DOM_PRELUDE.find("const __KY_T2_A");
    assert!(
        start.is_some(),
        "the Tier-2 name table must stay in the prelude"
    );
    let region_start = start.unwrap();
    assert!(
        DOM_PRELUDE[region_start..].contains("(function __kyTier2Once"),
        "the Tier-2 once-getter loop must stay next to its table"
    );
    let bad = tier2_table_bad_names(DOM_PRELUDE);
    // 0 = fixed, 32 = the known missing-separator defect (see the ignored
    // test). Anything else means the table shape changed.
    assert!(
        bad.is_empty() || bad.len() == 32,
        "unexpected Tier-2 table shape: {} bad name(s): {}",
        bad.len(),
        bad.join(", ")
    );
}
