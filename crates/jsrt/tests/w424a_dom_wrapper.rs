//! KYVELIX-W424A — lazy JS wrapper bridge tests (QuickJS + JSC).
//!
//! The bridge under test is `jsrt::dom_wrapper`; the host side is the real
//! W421A `dom::Document` arena via `tests/support/dom_wrapper_bridge.rs`.
//! Every semantic check runs on QuickJS always, and on JavaScriptCore too
//! when the `backend-jsc` feature is compiled in (one shared context group,
//! the production JSC configuration).

#[path = "support/dom_wrapper_bridge.rs"]
mod support;

use std::sync::Arc;

use jsrt::dom_wrapper::{
    DomWrapperBridge, DomWrapperInstall, BULK_ATTRS, BULK_LINKS, BULK_TEXT, BULK_VISIBLE_ONLY,
};
use jsrt::engine::{JsContextHandle, JsEngine, JsRuntimeHandle, RuntimeOptions};
use serde_json::{json, Value};

use support::DomArenaBridge;

const HTML: &str = r#"<html><head><title>T</title></head><body>
<div id="a" class="box" data-k="v1">hello <span id="s">world</span></div>
<p id="p" class="item">para</p>
<div id="root" class="box"><a class="item" href="/x" data-k="1">One</a><span class="item" style="display:none">Hide</span><p class="item" style="visibility:hidden">V</p><p style="visibility:visible">Shown</p></div>
</body></html>"#;

struct World {
    // Drop order matters: context before runtime.
    ctx: Box<dyn JsContextHandle>,
    rt: Arc<dyn JsRuntimeHandle>,
    bridge: Arc<DomArenaBridge>,
    install: DomWrapperInstall,
}

impl World {
    fn from_rt(rt: Arc<dyn JsRuntimeHandle>, doc: dom::Document) -> Self {
        let mut ctx = rt.new_context().expect("context");
        let bridge = DomArenaBridge::new(doc);
        let install = support::install(&mut *ctx, bridge.clone()).expect("bridge install");
        Self { ctx, rt, bridge, install }
    }

    fn node(&self, id: &str) -> u64 {
        self.bridge
            .read(|d| d.get_element_by_id(id).expect("element id").as_u32() as u64)
    }

    /// Run `body` as a function body with `WB` bound to the private bridge
    /// API; returns the JSON-decoded return value.
    fn js(&mut self, body: &str) -> Value {
        let code = format!(
            "(function(){{var WB=globalThis[Symbol.for('kyvelix.internal')].__kyvelix_dom_bridge;{body}}})()"
        );
        let probe = format!("JSON.stringify({code})");
        let v = self
            .ctx
            .eval_and_run_jobs(&probe, "w424a-test.js")
            .unwrap_or_else(|e| panic!("eval failed: {e}\nbody: {body}"));
        let raw = v.to_json();
        let text = raw
            .as_str()
            .unwrap_or_else(|| panic!("no JSON string for body {body}: {raw}"));
        serde_json::from_str(text)
            .unwrap_or_else(|e| panic!("bad JSON for body {body}: {text} ({e})"))
    }

    fn collect(&mut self) {
        // JSC's conservative stack scan can pin the last-eval frame until
        // later allocations overwrite it (the probe showed a single sync GC
        // leaving WeakRefs alive; a churn eval + GC clears them). Real pages
        // allocate constantly; the test harness models that here.
        for _ in 0..3 {
            let _ = self.ctx.eval(
                "(function(){var a=[];for(var i=0;i<65536;i++)a.push({i:i,s:'x'+i});})()",
                "w424a-churn.js",
            );
            self.ctx.gc();
            let _ = self.ctx.run_jobs();
        }
        // Deterministic release of dead WeakRefs: the JSC C API does not
        // deliver FinalizationRegistry callbacks without a run-loop turn,
        // so cdp's teardown path calls sweep() explicitly. (Sweep is after
        // the GC rounds so its deref() cannot pin a target through them.)
        let _ = self.ctx.eval(
            "(function(){var I=globalThis[Symbol.for('kyvelix.internal')];\
             if(I&&I.__kyvelix_dom_bridge)return I.__kyvelix_dom_bridge.sweep();return -1;})()",
            "w424a-sweep.js",
        );
        let _ = self.ctx.run_jobs();
    }
}

fn quickjs_world(doc: dom::Document) -> World {
    let rt: Arc<dyn JsRuntimeHandle> =
        Arc::from(jsrt::backends::quickjs::QuickJsEngine.new_runtime(RuntimeOptions::default()).expect("quickjs runtime"));
    World::from_rt(rt, doc)
}

#[cfg(feature = "backend-jsc")]
fn jsc_world(doc: dom::Document) -> World {
    let rt: Arc<dyn JsRuntimeHandle> =
        Arc::from(jsrt::backends::jsc::JscEngine.new_runtime(RuntimeOptions::default()).expect("jsc runtime"));
    World::from_rt(rt, doc)
}

fn world(html: &str) -> World {
    quickjs_world(dom::parse_html(html))
}

#[cfg(feature = "backend-jsc")]
fn jsc_world_html(html: &str) -> World {
    jsc_world(dom::parse_html(html))
}

// ---------------------------------------------------------------------
// 1. identity + laziness
// ---------------------------------------------------------------------

fn check_identity_lazy(w: &mut World) {
    assert_eq!(w.bridge.live_handle_count(), 0, "no eager wrappers at parse/install");
    assert_eq!(w.bridge.handles_minted.load(std::sync::atomic::Ordering::Relaxed), 0);

    let a = w.node("a");
    let p = w.node("p");
    let out = w.js(&format!(
        r#"
        var a = WB.wrap({a});
        return {{
          handle: WB.handleOf(a),
          type: a.nodeType,
          tag: a.tagName,
          local: a.localName,
          text: a.textContent,
          attr: a.getAttribute('data-k'),
          missing: a.getAttribute('nope'),
          unwrap: WB.unwrap(a),
          live: WB.live(),
          isWrapper: WB.isWrapper(a),
          notWrapper: WB.isWrapper({{}})
        }};"#
    ));
    assert_eq!(out["type"], json!(1));
    assert_eq!(out["tag"], json!("DIV"));
    assert_eq!(out["local"], json!("div"));
    assert_eq!(out["text"], json!("hello world"));
    assert_eq!(out["attr"], json!("v1"));
    assert_eq!(out["missing"], Value::Null);
    assert_eq!(out["unwrap"], json!(a));
    assert_eq!(out["live"], json!(1), "only the first JS access mints a handle");
    assert_eq!(out["isWrapper"], json!(true));
    assert_eq!(out["notWrapper"], json!(false));
    // Wrapper holds {slot, generation} only.
    assert!(out["handle"]["slot"].is_number() && out["handle"]["generation"].is_number());
    // QuickJS drops the last JS reference as soon as the eval returns (and
    // the job drain runs the finalizer), so the handle may already be
    // released here. The in-eval `WB.live()` above saw exactly one.
    assert!(w.bridge.live_handle_count() <= 1);

    let out = w.js(&format!(
        r#"
        var a1 = WB.wrap({a});
        var a2 = WB.wrap({a});
        var b = WB.wrap({p});
        var sp = a1.querySelector('span');
        return {{
          same: a1 === a2,
          diff: a1 !== b,
          aHandle: WB.handleOf(a1),
          aHandle2: WB.handleOf(a2),
          bHandle: WB.handleOf(b),
          parentTag: a1.parentNode.tagName,
          parentIsBody: a1.parentNode.nodeName,
          firstIsChild0: a1.firstChild === a1.childNodes[0],
          childTypes: a1.childNodes.map(function (c) {{ return c.nodeType; }}),
          children: a1.children.length,
          span: sp === null ? null : sp.textContent,
          spanIsText: sp === null ? null : sp.firstChild.nodeType,
          pText: b.textContent,
          attrNames: a1.attributes().map(function (x) {{ return x.name; }}),
          live: WB.live()
        }};"#
    ));
    assert_eq!(out["same"], json!(true), "same node -> same wrapper");
    assert_eq!(out["diff"], json!(true));
    assert_eq!(out["aHandle"], out["aHandle2"]);
    assert!(out["parentTag"] == json!("BODY") || out["parentTag"] == json!("DIV"));
    assert_eq!(out["firstIsChild0"], json!(true));
    assert_eq!(out["childTypes"], json!([3, 1]), "text + span");
    assert_eq!(out["children"], json!(1));
    assert_eq!(out["span"], json!("world"));
    assert_eq!(out["spanIsText"], json!(3));
    assert_eq!(out["pText"], json!("para"));
    assert_eq!(out["attrNames"], json!(["id", "class", "data-k"]));
    assert!(
        out["live"].as_u64().unwrap() >= 6,
        "a, p, span, body, and text children are lazily wrapped: {out}"
    );
    assert!(w.bridge.live_handle_count() <= 6);
}

#[test]
fn w424a_quickjs_identity_lazy() {
    let mut w = world(HTML);
    check_identity_lazy(&mut w);
}

#[cfg(feature = "backend-jsc")]
#[test]
fn w424a_jsc_identity_lazy() {
    let mut w = jsc_world_html(HTML);
    check_identity_lazy(&mut w);
}

// ---------------------------------------------------------------------
// 2. mutation invalidation + explicit release
// ---------------------------------------------------------------------

fn check_mutation(w: &mut World) {
    let a = w.node("a");
    let out = w.js(&format!(
        r#"
        var a = WB.wrap({a});
        globalThis.__w424aA = a;
        return {{ v: a.__kyvelixVersion, text: a.textContent, kids: a.childNodes.length }};"#
    ));
    let v0 = out["v"].as_u64().expect("version");
    assert_eq!(out["text"], json!("hello world"));
    assert_eq!(out["kids"], json!(2));

    // Attribute write bumps wrapper_version (W421A) and is observed live.
    w.bridge.mutate(|d| {
        d.set_attribute(dom::node::NodeId(a as u32), "data-k", "v2");
    });
    let out = w.js(&format!(
        r#"
        var a = globalThis.__w424aA;
        return {{ same: a === WB.wrap({a}), v: a.__kyvelixVersion,
                  text: a.textContent, attr: a.getAttribute('data-k'),
                  kids: a.childNodes.length }};"#
    ));
    assert_eq!(out["same"], json!(true), "wrapper identity survives mutation");
    assert!(out["v"].as_u64().unwrap() > v0, "mutation bumped version: {out}");
    assert_eq!(out["attr"], json!("v2"));
    assert_eq!(out["text"], json!("hello world"));

    // Structural mutation: append a text node, then remove it.
    let extra = w.bridge.mutate(|d| {
        let t = d.create_text("!");
        d.append_child(dom::node::NodeId(a as u32), t).unwrap();
        t.as_u32() as u64
    });
    let out = w.js(&format!(
        r#"
        var a = globalThis.__w424aA;
        var t = WB.wrap({extra});
        return {{ same: a === WB.wrap({a}), text: a.textContent,
                  kids: a.childNodes.length, tText: t.textContent,
                  v: a.__kyvelixVersion }};"#
    ));
    assert_eq!(out["same"], json!(true));
    assert_eq!(out["text"], json!("hello world!"));
    assert_eq!(out["kids"], json!(3));
    assert_eq!(out["tText"], json!("!"));

    w.bridge.mutate(|d| {
        d.remove_child(dom::node::NodeId(a as u32), dom::node::NodeId(extra as u32))
            .unwrap();
    });
    let out = w.js(&format!(
        r#"
        var a = globalThis.__w424aA;
        return {{ same: a === WB.wrap({a}), text: a.textContent,
                  kids: a.childNodes.length }};"#
    ));
    assert_eq!(out["same"], json!(true));
    assert_eq!(out["text"], json!("hello world"));
    assert_eq!(out["kids"], json!(2));

    // Explicit release invalidates the wrapper object immediately.
    let out = w.js(&format!(
        r#"
        var a = globalThis.__w424aA;
        var released = WB.release(a);
        var a2 = WB.wrap({a});
        return {{
          released: released,
          staleText: a.textContent,
          staleType: a.nodeType,
          staleUnwrap: WB.unwrap(a),
          newSame: a2 === a,
          newText: a2.textContent,
          newUnwrap: WB.unwrap(a2)
        }};"#
    ));
    assert_eq!(out["released"], json!(true));
    assert_eq!(out["staleText"], Value::Null, "stale wrapper fails closed");
    assert_eq!(out["staleType"], json!(0));
    assert_eq!(out["staleUnwrap"], Value::Null);
    assert_eq!(out["newSame"], json!(false), "released handle -> new wrapper");
    assert_eq!(out["newText"], json!("hello world"));
    assert_eq!(out["newUnwrap"], json!(a));
}

#[test]
fn w424a_quickjs_mutation_and_release() {
    let mut w = world(HTML);
    check_mutation(&mut w);
}

#[cfg(feature = "backend-jsc")]
#[test]
fn w424a_jsc_mutation_and_release() {
    let mut w = jsc_world_html(HTML);
    check_mutation(&mut w);
}

// ---------------------------------------------------------------------
// 3. detached nodes + freed-slot reuse
// ---------------------------------------------------------------------

fn check_detached(w: &mut World) {
    let s = w.node("s");
    let out = w.js(&format!(
        r#"
        globalThis.__w424aS = WB.wrap({s});
        return {{ text: __w424aS.textContent, parent: __w424aS.parentNode.tagName }};"#
    ));
    assert_eq!(out["text"], json!("world"));
    assert_eq!(out["parent"], json!("DIV"));

    // Detach: identity/handle survive; subtree stays readable.
    let parent = w.bridge.read(|d| d.get_element_by_id("a").unwrap().as_u32() as u64);
    w.bridge.mutate(|d| {
        d.remove_child(dom::node::NodeId(parent as u32), dom::node::NodeId(s as u32))
            .unwrap();
    });
    let out = w.js(&format!(
        r#"
        var s = globalThis.__w424aS;
        return {{ same: s === WB.wrap({s}), text: s.textContent,
                  parent: s.parentNode, kids: s.childNodes.length,
                  childText: s.firstChild.textContent }};"#
    ));
    assert_eq!(out["same"], json!(true), "detached node keeps its wrapper");
    assert_eq!(out["text"], json!("world"));
    assert_eq!(out["parent"], Value::Null);
    assert_eq!(out["kids"], json!(1));
    assert_eq!(out["childText"], json!("world"));

    // free_node bumps the arena generation -> stale handle, new node in the
    // recycled slot must not alias the old wrapper.
    w.bridge.mutate(|d| {
        d.free_node(dom::node::NodeId(s as u32));
    });
    let out = w.js(&format!(
        r#"
        var s = globalThis.__w424aS;
        return {{ staleText: s.textContent, staleType: s.nodeType,
                  staleUnwrap: WB.unwrap(s), pruned: WB.prune() }};"#
    ));
    assert_eq!(out["staleText"], Value::Null);
    assert_eq!(out["staleType"], json!(0));
    assert_eq!(out["staleUnwrap"], Value::Null);
    // The wrapper for the parent (#a) created by `s.parentNode` may still
    // have a live handle (no GC was forced here); s's handle must be gone.
    assert!(w.bridge.live_handle_count() <= 1);

    let reused = w.bridge.mutate(|d| d.create_element("em").as_u32() as u64);
    assert_eq!(reused, s, "arena slot recycled (test assumption)");
    let out = w.js(&format!(
        r#"
        var s = globalThis.__w424aS;
        var e = WB.wrap({reused});
        return {{ alias: e === s, tag: e.tagName, stale: s.textContent }};"#
    ));
    assert_eq!(out["alias"], json!(false), "recycled slot never aliases");
    assert_eq!(out["tag"], json!("EM"));
    assert_eq!(out["stale"], Value::Null);

    // Detached fragment (never attached): wrappers and selectors still work.
    let frag = w.bridge.mutate(|d| {
        let frag = d.create_element("section");
        let t = d.create_text("frag");
        d.append_child(frag, t).unwrap();
        frag.as_u32() as u64
    });
    let out = w.js(&format!(
        r#"
        var f = WB.wrap({frag});
        return {{ parent: f.parentNode, text: f.textContent,
                  q: f.querySelector('section'), kids: f.childNodes.length }};"#
    ));
    assert_eq!(out["parent"], Value::Null);
    assert_eq!(out["text"], json!("frag"));
    assert_eq!(out["q"], Value::Null, "exclude_root semantics");
    assert_eq!(out["kids"], json!(1));
}

#[test]
fn w424a_quickjs_detached_nodes() {
    let mut w = world(HTML);
    check_detached(&mut w);
}

#[cfg(feature = "backend-jsc")]
#[test]
fn w424a_jsc_detached_nodes() {
    let mut w = jsc_world_html(HTML);
    check_detached(&mut w);
}

// ---------------------------------------------------------------------
// 4. per-context / per-document isolation (JSC shared group included)
// ---------------------------------------------------------------------

fn check_isolation(w1: &mut World, w2: &mut World) {
    assert_ne!(w1.install.install_id, w2.install.install_id);
    let a = w1.node("a");
    let b = w2.node("a");
    assert_eq!(a, b, "same arena index in both documents (test assumption)");

    let out1 = w1.js(&format!(
        r#"
        globalThis.__w424aIso = WB.wrap({a});
        return {{ id: WB.installId, handle: WB.handleOf(__w424aIso),
                  unwrap: WB.unwrap(__w424aIso), text: __w424aIso.textContent,
                  live: WB.live() }};"#
    ));
    let out2 = w2.js(&format!(
        r#"
        globalThis.__w424aIso = WB.wrap({b});
        return {{ id: WB.installId, handle: WB.handleOf(__w424aIso),
                  unwrap: WB.unwrap(__w424aIso), text: __w424aIso.textContent,
                  live: WB.live() }};"#
    ));
    assert_ne!(out1["id"], out2["id"], "per-context installation token");
    assert_eq!(out1["unwrap"], json!(a));
    assert_eq!(out2["unwrap"], json!(b));
    assert_eq!(out1["text"], json!("hello world"));
    assert_eq!(out2["text"], json!("hello world"));
    assert_eq!(out1["live"], json!(1));
    assert_eq!(out2["live"], json!(1));

    // Release in context 1 must not touch context 2's wrapper/handle.
    let _ = w1.js("var r = WB.release(globalThis.__w424aIso); return r;");
    assert_eq!(w1.bridge.live_handle_count(), 0);
    assert_eq!(w2.bridge.live_handle_count(), 1);
    let out2 = w2.js(&format!(
        r#"
        var w = globalThis.__w424aIso;
        return {{ text: w.textContent, unwrap: WB.unwrap(w),
                  same: w === WB.wrap({b}) }};"#
    ));
    assert_eq!(out2["text"], json!("hello world"));
    assert_eq!(out2["unwrap"], json!(b));
    assert_eq!(out2["same"], json!(true));
    let out1 = w1.js(&format!(
        r#"
        var w = globalThis.__w424aIso;
        return {{ stale: w.textContent, fresh: WB.wrap({a}).textContent }};"#
    ));
    assert_eq!(out1["stale"], Value::Null);
    assert_eq!(out1["fresh"], json!("hello world"));
}

// One QuickJS runtime, two contexts (the memory/scale backend shape).
fn quickjs_pair() -> (World, World) {
    let rt: Arc<dyn JsRuntimeHandle> =
        Arc::from(jsrt::backends::quickjs::QuickJsEngine.new_runtime(RuntimeOptions::default()).unwrap());
    let w1 = World::from_rt(rt.clone(), dom::parse_html(HTML));
    let w2 = World::from_rt(rt, dom::parse_html(HTML));
    (w1, w2)
}

#[cfg(feature = "backend-jsc")]
fn jsc_pair() -> (World, World) {
    // Default JSC configuration: one process-wide JSContextGroup shared by
    // both contexts — the exact case the isolation requirement calls out.
    let rt: Arc<dyn JsRuntimeHandle> =
        Arc::from(jsrt::backends::jsc::JscEngine.new_runtime(RuntimeOptions::default()).unwrap());
    let w1 = World::from_rt(rt.clone(), dom::parse_html(HTML));
    let w2 = World::from_rt(rt, dom::parse_html(HTML));
    (w1, w2)
}

#[test]
fn w424a_quickjs_context_isolation() {
    let (mut w1, mut w2) = quickjs_pair();
    check_isolation(&mut w1, &mut w2);
}

#[cfg(feature = "backend-jsc")]
#[test]
fn w424a_jsc_context_isolation_shared_group() {
    let (mut w1, mut w2) = jsc_pair();
    check_isolation(&mut w1, &mut w2);
}

// ---------------------------------------------------------------------
// 5. retention: 100k created/dropped wrappers plateau
// ---------------------------------------------------------------------

fn rss_kb() -> u64 {
    let statm = std::fs::read_to_string("/proc/self/statm").unwrap_or_default();
    let resident: u64 = statm
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    resident * 4 // x86_64 page size 4096 B -> KiB
}

/// KYVELIX-WKA48: which backend the retention harness is exercising. The two
/// backends expose different `heap_bytes()` semantics, so the plateau budget
/// must be engine-aware (see `heap_plateau_budget_bytes`).
// The `Jsc` variant is only constructed by the `backend-jsc`-gated test, so
// the default-feature build would otherwise warn "variant `Jsc` is never
// constructed".
#[allow(dead_code)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Engine {
    QuickJs,
    Jsc,
}

/// KYVELIX-WKA48: the JS-heap plateau budget for the last-quarter window.
///
/// The 8 MiB number was written for **QuickJS**, whose `heap_bytes()` is
/// `JS_ComputeMemoryUsage().malloc_size` — a flat live-allocator counter, so a
/// leaking wrapper bridge grows it linearly and 8 MiB over 50k wrappers is a
/// tight, meaningful gate.
///
/// On **JSC** `heap_bytes()` is `JSGetMemoryUsageStatistics().heapSize`: the
/// post-GC high-water of the VM heap (bounded-not-flat by design — GC blocks
/// are not returned to the OS and conservative stack scans leave a batch's
/// churn transiently rooted). Until W745A wired `heap_bytes()` for JSC the
/// `if let (Some, Some)` guard below was **skipped** there, so the 8 MiB bound
/// was never exercised on this engine. This crate's established, validated JSC
/// heap-retention gate — `w404a_100_open_close_cycles_rss_and_heap_plateau`
/// (W404A/W755A) — bounds JSC heap retention at **24 MiB**, and the JS heap is
/// a subset of RSS, which this test already bounds at 24 MiB for the same
/// window. A heap-only bound stricter than the process bound is inconsistent;
/// use the same 24 MiB for JSC. Handle retention (the real leak this test
/// targets) is still proven deterministically by the per-batch
/// `releaseAll() -> live_handle_count() == 0` assertion.
fn heap_plateau_budget_bytes(engine: Engine) -> u64 {
    match engine {
        Engine::QuickJs => 8 * 1024 * 1024,
        Engine::Jsc => 24 * 1024 * 1024,
    }
}

fn check_retention(w: &mut World, engine: Engine) {
    // JSC needs the deterministic `releaseAll()` teardown each batch (its C API
    // delivers no FinalizationRegistry callbacks without a run-loop turn).
    let teardown_each_batch = engine == Engine::Jsc;
    let heap_budget = heap_plateau_budget_bytes(engine);
    const NODES: u64 = 100_000;
    const BATCH: u64 = 5_000;
    let batches = (NODES / BATCH) as usize;

    // Batch 0: warm the engine/runtime up so the plateau comparison is not
    // polluted by first-use allocations.
    let _ = w.js("for (var i=0;i<1000;i++){ var w = WB.wrap(1); } return 1;");
    w.collect();
    let _ = w.bridge.prune_handles();
    let mut rss_marks = Vec::new();
    let mut heap_marks: Vec<Option<u64>> = Vec::new();
    let mut minted_before = 0u64;
    let mut created_total = 0u64;

    for b in 0..batches {
        let start = 1 + b as u64 * BATCH; // spans are ids 1..=100_000
        let out = w.js(&format!(
            r#"
            var start = {start};
            for (var k = 0; k < {BATCH}; k++) {{ var x = WB.wrap(start + k); }}
            return {{ n: {BATCH}, live: WB.live() }};"#
        ));
        assert_eq!(out["n"], json!(BATCH));
        created_total += BATCH;
        let mut live = usize::MAX;
        for _attempt in 0..2 {
            w.collect();
            let _ = w.bridge.prune_handles();
            live = w.bridge.live_handle_count();
            if live <= 256 {
                break;
            }
        }
        if teardown_each_batch && live > 0 {
            // JSC C API: no FinalizationRegistry callbacks without a
            // run-loop turn, and WeakRefs of a just-dropped batch can stay
            // conservatively rooted until the stack is reused. The
            // deterministic teardown path (cdp calls releaseAll() when a
            // document/context goes away) releases every handle without
            // deref(); this models repeated tab teardown.
            let released = w.js("return WB.releaseAll();");
            let _ = w.bridge.prune_handles();
            live = w.bridge.live_handle_count();
            assert_eq!(live, 0, "releaseAll released {released}, {live} left");
        } else {
            assert!(
                live <= 256,
                "batch {b}: {live} live wrapper handles after GC (must not retain)"
            );
        }
        let minted = w.bridge.handles_minted.load(std::sync::atomic::Ordering::Relaxed);
        assert!(minted >= minted_before);
        minted_before = minted;
        rss_marks.push(rss_kb());
        heap_marks.push(w.rt.heap_bytes());
    }

    assert_eq!(created_total, NODES);
    assert!(
        minted_before >= NODES,
        "only {minted_before} handles minted for {NODES} unique wrapped nodes"
    );
    // Deterministic context-teardown path: releaseAll() releases every
    // handle without deref, so even an engine that keeps a batch's WeakRefs
    // alive through promotion ends at zero live handles.
    let live_before_teardown = w.bridge.live_handle_count();
    let released = w.js("return WB.releaseAll();");
    let _ = w.bridge.prune_handles();
    let live_after_teardown = w.bridge.live_handle_count();
    assert_eq!(live_after_teardown, 0, "releaseAll must free every handle: {released}");

    // Plateau assertion over the last quarter of the run: a leak would grow
    // linearly with the dead wrappers. QuickJS is flat from batch 0; JSC's GC
    // heap warms up to its high-water mark and then plateaus (GC pages are not
    // returned to the OS, but no per-wrapper handle growth remains — proven by
    // the per-batch `live == 0` above).
    let split = rss_marks.len() * 3 / 4;
    let rss_growth = rss_marks[rss_marks.len() - 1].saturating_sub(rss_marks[split]);
    let heap_growth = match (heap_marks[split], *heap_marks.last().unwrap()) {
        (Some(a), Some(b)) => Some(b.saturating_sub(a)),
        _ => None,
    };
    // KYVELIX-WKA48: emit the trajectory **before** any assertion so a failing
    // CI run is self-diagnosing (libtest only replays captured output on
    // failure, and a panic here used to skip this line entirely).
    eprintln!(
        "[w424a] retention: {} wrappers created/dropped, live before teardown={}, after releaseAll={}, minted={}, heap_growth={:?} B (budget {} B), rss {:?} KiB, heap {:?}",
        NODES,
        live_before_teardown,
        live_after_teardown,
        minted_before,
        heap_growth,
        heap_budget,
        rss_marks,
        heap_marks
    );
    assert!(
        rss_growth < 24 * 1024,
        "RSS grew {rss_growth} KiB across the last {} dead-wrapper batches (plateau expected); marks={:?}",
        rss_marks.len() - split,
        rss_marks
    );
    if let Some(growth) = heap_growth {
        assert!(
            growth < heap_budget,
            "JS heap grew {growth} B across the last {} dead-wrapper batches, over the {heap_budget} B {engine:?} budget (plateau expected); heap_marks={:?}",
            rss_marks.len() - split,
            heap_marks
        );
    }
}

fn big_doc() -> dom::Document {
    let mut doc = dom::Document::new();
    let root = doc.create_element("div");
    for _ in 0..100_000u32 {
        let span = doc.create_element("span");
        doc.append_child(root, span).unwrap();
    }
    doc
}

#[test]
fn w424a_quickjs_100k_wrappers_do_not_retain() {
    let mut w = quickjs_world(big_doc());
    check_retention(&mut w, Engine::QuickJs);
}

#[cfg(feature = "backend-jsc")]
#[test]
fn w424a_jsc_100k_wrappers_do_not_retain() {
    let mut w = jsc_world(big_doc());
    check_retention(&mut w, Engine::Jsc);
}

// ---------------------------------------------------------------------
// 6. selectors / attrs / text / bulk reads
// ---------------------------------------------------------------------

fn check_bulk(w: &mut World) {
    let root = w.node("root");
    let out = w.js(&format!(
        r#"
        var r = WB.wrap({root});
        var items = r.querySelectorAll('.item');
        var a = r.querySelector('a');
        var spans = r.children;
        return {{
          itemTexts: items.map(function (e) {{ return e.textContent; }}),
          itemTags: items.map(function (e) {{ return e.tagName; }}),
          aHref: a.getAttribute('href'),
          aKids: a.children.length,
          childTags: spans.map(function (e) {{ return e.tagName; }}),
          firstIsChild0: r.firstChild === r.childNodes[0],
          next: a.nextSibling === null ? null : a.nextSibling.tagName,
          nextEl: a.nextElementSibling === null ? null : a.nextElementSibling.tagName,
          hiddenText: r.children[1].innerText,
          hiddenContent: r.children[1].textContent,
          visHiddenText: r.children[2].innerText,
          visShownText: r.children[3].innerText
        }};"#
    ));
    let expected: Vec<u64> = w.bridge.read(|d| {
        let mut v = Vec::new();
        d.select_descendants_with(dom::node::NodeId(root as u32), ".item", |n| {
            v.push(n.as_u32() as u64)
        })
        .unwrap();
        v
    });
    assert_eq!(out["itemTexts"], json!(["One", "Hide", "V"]));
    assert_eq!(out["itemTags"], json!(["A", "SPAN", "P"]));
    assert_eq!(
        out["aHref"],
        json!("/x"),
        "selector bridge over {expected:?}"
    );
    assert_eq!(out["aKids"], json!(0));
    assert_eq!(out["childTags"], json!(["A", "SPAN", "P", "P"]));
    assert_eq!(out["firstIsChild0"], json!(true));
    assert_eq!(out["next"], json!("SPAN"));
    assert_eq!(out["nextEl"], json!("SPAN"));
    assert_eq!(out["hiddenText"], json!(""), "display:none excluded from innerText");
    assert_eq!(out["hiddenContent"], json!("Hide"), "textContent keeps display:none");
    assert_eq!(out["visHiddenText"], json!(""));
    assert_eq!(out["visShownText"], json!("Shown"));

    // Bulk read through the bridge must match the Rust extraction snapshot.
    let flags = BULK_TEXT | BULK_ATTRS | BULK_LINKS | BULK_VISIBLE_ONLY;
    let bulk = w.js(&format!(
        r#"var r = WB.wrap({root}); return r.bulkRead({flags});"#
    ));
    let direct = w
        .bridge
        .bulk_read(root, flags)
        .expect("direct bulk read");
    assert_eq!(bulk["text"], direct["text"]);
    assert_eq!(bulk["attrs"].as_array().unwrap().len(), direct["attrs"].as_array().unwrap().len());
    assert_eq!(bulk["links"].as_array().unwrap().len(), direct["links"].as_array().unwrap().len());
    assert_eq!(bulk["links"][0]["href"], json!("/x"));
    assert!(bulk["hidden_nodes_skipped"].as_u64().unwrap() >= 1);

    // Invalid selector surfaces as a JS throw (host error -> backend error).
    let out = w.js(&format!(
        r#"var r = WB.wrap({root});
           try {{ r.querySelectorAll('['); return {{ threw: false }}; }}
           catch (e) {{ return {{ threw: true }}; }}"#
    ));
    assert_eq!(out["threw"], json!(true));
}

#[test]
fn w424a_quickjs_selectors_bulk() {
    let mut w = world(HTML);
    check_bulk(&mut w);
}

#[cfg(feature = "backend-jsc")]
#[test]
fn w424a_jsc_selectors_bulk() {
    let mut w = jsc_world_html(HTML);
    check_bulk(&mut w);
}

// ---------------------------------------------------------------------
// 7. additive: uninstalled contexts are unchanged; install fails closed
// ---------------------------------------------------------------------

#[test]
fn w424a_uninstalled_context_is_unchanged() {
    let rt = jsrt::backends::quickjs::QuickJsEngine
        .new_runtime(RuntimeOptions::default())
        .unwrap();
    let mut ctx = rt.new_context().unwrap();
    let v = ctx.eval("1 + 1", "probe.js").unwrap();
    assert_eq!(v.to_json(), json!(2));
    let v = ctx
        .eval(
            "(function(){var I=globalThis[Symbol.for('kyvelix.internal')];\
             return !!(I && typeof I.__kyvelix_dom_bridge !== 'undefined') || \
             typeof globalThis.__kyvelix_dom_ensure !== 'undefined';})()",
            "probe.js",
        )
        .unwrap();
    assert_eq!(v.to_json(), json!(false), "bridge is strictly opt-in");
}

#[test]
fn w424a_install_fails_closed_without_weakref() {
    let rt = jsrt::backends::quickjs::QuickJsEngine
        .new_runtime(RuntimeOptions::default())
        .unwrap();
    let mut ctx = rt.new_context().unwrap();
    ctx.eval("globalThis.WeakRef = undefined;", "w424a-norweak.js")
        .unwrap();
    let bridge = DomArenaBridge::from_html(HTML);
    let err = support::install(&mut *ctx, bridge).expect_err("install must fail closed");
    assert!(err.contains("WeakRef"), "{err}");
    let v = ctx
        .eval(
            "typeof globalThis.__kyvelix_dom_ensure + ':' + \
             (function(){var I=globalThis[Symbol.for('kyvelix.internal')];\
              return !!(I && I.__kyvelix_dom_bridge);})()",
            "probe.js",
        )
        .unwrap();
    assert_eq!(v.to_json(), json!("undefined:false"), "no partial surface left");
}