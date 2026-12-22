//! Cross-context (cross-realm) feasibility probes for per-frame realms
//! (readme.md §16 SCRAPE-1 realms migration, Phase 1 go/no-go).
//!
//! quickjs-ng contexts within one runtime share the GC heap and atom table
//! but have separate globals/intrinsics. These tests verify the primitives
//! a per-frame-realm engine needs:
//!
//! 1. Handing a context-B object into context A via a host function
//!    (`contentWindow` / `contentDocument` semantics), and the reverse
//!    direction (parent objects handed into the frame).
//! 2. Cross-realm property read/write and method calls (methods must
//!    execute in their own realm — browser-accurate).
//! 3. Cross-realm identity: `instanceof` must be FALSE across realms,
//!    prototype identity must resolve against the origin's intrinsics.
//! 4. GC survival of cross-realm references (runtime-wide JS_RunGC must
//!    mark objects reachable only through the other context).
//! 5. Exception propagation across realms (B's Error caught in A).
//! 6. Frame-context drop while the parent still holds its objects
//!    (realm-after-adoption: adopted nodes outlive their frame).
//! 7. Marginal RSS cost per additional context on a live runtime
//!    (feeds the soak budget: 100 tabs x N frames, readme.md §12).

use jsrt::{Context, Runtime};
use std::sync::{Arc, Mutex, Weak};

fn setup_frame_pair() -> (Arc<Mutex<Context>>, Context) {
    let rt = Runtime::new().expect("runtime");
    let parent = Arc::new(Mutex::new(rt.new_context().expect("parent context")));
    let mut frame = rt.new_context().expect("frame context");
    let out = frame
        .eval_value(
            r#"
            globalThis.frameMarker = {
                x: 42,
                y: 7,
                getMe: function () { return this.y; },
                readFrameGlobal: function () { return frameGlobalValue; },
                thrower: function () { throw new Error("frame boom"); },
            };
            globalThis.frameGlobalValue = "frame-global-leak-check";
            globalThis.frameClass = class FrameC { constructor() { this.tag = "frame"; } };
            "ok"
            "#,
            "frame-setup.js",
        )
        .expect("frame setup eval");
    assert_eq!(out.to_display_string(), "ok");
    (parent, frame)
}

/// Hand B's global object into A through a `register_fn_js` host fn and
/// exercise reads, writes, calls, and identity checks from A.
#[test]
fn cross_context_object_handoff() {
    let (parent, mut frame) = setup_frame_pair();
    // Weak observers: prove at teardown that neither context is kept alive
    // by a host-fn closure (an Arc cycle would silently skip both drops).
    let parent_weak: Weak<Mutex<Context>> = Arc::downgrade(&parent);

    // Parent-side marker the frame will reach across to.
    let out = parent
        .lock()
        .expect("parent lock")
        .eval_value(
            r#"
            globalThis.parentSecretValue = "parent-secret";
            globalThis.parentMarker = {
                payload: "from-parent",
                getParentSecret: function () { return parentSecretValue; },
            };
            "ok"
            "#,
            "parent-setup.js",
        )
        .expect("parent setup eval");
    assert_eq!(out.to_display_string(), "ok");
    drop(out); // release the JS handle before any context is freed below

    let p = parent.clone();
    frame
        .register_fn_js("getParentGlobal", 0, move |_ctx, _args| {
            let parent_ctx = p.lock().expect("parent lock");
            Ok(parent_ctx.global())
        })
        .expect("register reverse handoff fn");

    // Frame reads the parent's marker: reverse-direction handoff.
    let out = frame
        .eval_value(
            r#"
            var pg = getParentGlobal();
            var results = [];
            results.push(pg.parentMarker.payload);                       // cross-realm read (parent object from frame)
            results.push(pg.parentMarker.getParentSecret());              // method executes in the PARENT realm
            results.push(pg.parentMarker instanceof Object);             // false: cross-realm instanceof
            results.join("|")
            "#,
            "frame-reverse-handoff.js",
        )
        .expect("frame reverse handoff eval");
    assert_eq!(
        out.to_display_string(),
        "from-parent|parent-secret|false",
        "reverse handoff semantics mismatch"
    );
    drop(out); // release the JS handle before any context is freed below

    // Parent → frame direction: hand the frame's global into the parent.
    // Weak capture (mirrors `cross_context_frame_drop_adoption`): a strong
    // Arc here would close a cycle with the frame's `getParentGlobal`
    // closure (which holds the parent Arc), so neither context would ever
    // drop and this test would "pass" without ever exercising teardown.
    let f = Arc::new(Mutex::new(frame)); // reborrow the frame for the parent-side fn
    let frame_weak: Weak<Mutex<Context>> = Arc::downgrade(&f);
    let frame_weak2 = frame_weak.clone();
    let mut parent_ctx = parent.lock().expect("parent lock");
    parent_ctx
        .register_fn_js("getFrameGlobal", 0, move |_ctx, _args| {
            let frame_ctx = frame_weak2
                .upgrade()
                .ok_or_else(|| jsrt::HostJsError::Message("frame context dropped".into()))?;
            let guard = frame_ctx.lock().expect("frame lock");
            Ok(guard.global())
        })
        .expect("register handoff fn");

    let out = parent_ctx
        .eval_value(
            r#"
            var g = getFrameGlobal();
            var marker = g.frameMarker;
            var results = [];
            results.push(marker.x);                                              // 42: cross-realm read
            results.push(marker.getMe());                                        // 7: method runs in frame realm, `this` bound
            results.push(marker.readFrameGlobal());                              // frame global read from frame realm
            results.push(marker instanceof Object);                             // false: cross-realm instanceof
            results.push(Object.getPrototypeOf(marker) === Object.prototype);    // false: frame object, parent proto
            results.push(Object.getPrototypeOf(marker) === g.Object.prototype);  // true: via frame intrinsics
            marker.x = 99;                                                       // cross-realm write
            results.push(marker.x);                                              // 99: write visible
            var inst = new g.frameClass();                                       // cross-realm construct
            results.push(inst.tag);
            results.push(inst instanceof g.frameClass);                         // true: same-realm instanceof
            results.push(inst instanceof Object);                               // false: frame instance, parent Object
            results.join("|")
            "#,
            "parent-handoff.js",
        )
        .expect("parent handoff eval");

    let s = out.to_display_string();
    assert_eq!(
        s,
        "42|7|frame-global-leak-check|false|false|true|99|frame|true|false",
        "cross-realm handoff semantics mismatch: {s}"
    );
    drop(out); // release the JS handle before any context is freed below

    // The write from the parent must be visible inside the frame context.
    let frame_read = f
        .lock()
        .expect("frame lock")
        .eval_value("frameMarker.x", "frame-verify.js")
        .expect("frame verify eval");
    assert_eq!(frame_read.to_display_string(), "99");
    drop(frame_read); // release the JS handle before any context is freed below

    // Honest teardown: every JS handle above is already released, so the
    // contexts can be freed safely. Dropping the frame runs its registry
    // unregister, which drops the closure holding the parent Arc; dropping
    // the parent then runs its unregister, which drops the closure holding
    // only the frame Weak. This is the teardown path that deadlocked when
    // closures were dropped while the registry lock was held.
    drop(f);
    drop(parent_ctx);
    drop(parent);
    assert!(
        frame_weak.upgrade().is_none(),
        "frame context leaked: a host-fn closure still holds a strong Arc"
    );
    assert!(
        parent_weak.upgrade().is_none(),
        "parent context leaked: a host-fn closure still holds a strong Arc"
    );
}

/// Objects referenced only through the other context must survive a
/// runtime-wide GC (frame objects held by the parent must not be
/// collected when only the parent references them).
#[test]
fn cross_context_gc_survival() {
    let (parent, frame) = setup_frame_pair();
    let parent_weak: Weak<Mutex<Context>> = Arc::downgrade(&parent);
    let f = Arc::new(Mutex::new(frame));
    let frame_weak: Weak<Mutex<Context>> = Arc::downgrade(&f);
    let f2 = f.clone();

    {
        let mut parent_ctx = parent.lock().expect("parent lock");
        parent_ctx
            .register_fn_js("getFrameGlobal", 0, move |_ctx, _args| {
                let frame_ctx = f2.lock().expect("frame lock");
                Ok(frame_ctx.global())
            })
            .expect("register handoff fn");

        let out = parent_ctx
            .eval_value(
                r#"
                var g = getFrameGlobal();
                var keep = g.frameMarker;
                var orphan = { nested: g.frameClass };  // second cross-realm ref
                "held"
                "#,
                "parent-gc-setup.js",
            )
            .expect("parent gc setup eval");
        assert_eq!(out.to_display_string(), "held");
    }

    // Runtime-wide GC: marks from BOTH contexts. `keep`/`orphan` are
    // reachable only through the parent's global — the frame objects they
    // point at must not be collected.
    f.lock().expect("frame lock").gc();
    parent.lock().expect("parent lock").gc();

    let out = parent
        .lock()
        .expect("parent lock")
        .eval_value(
            r#"
            [keep.x, keep.getMe(), typeof orphan.nested, new orphan.nested().tag].join("|")
            "#,
            "parent-gc-verify.js",
        )
        .expect("parent gc verify eval");
    assert_eq!(
        out.to_display_string(),
        "42|7|function|frame",
        "cross-realm reference collected by runtime GC"
    );
    drop(out); // release the JS handle before any context is freed below

    // Honest teardown: single-direction capture (parent closure → frame),
    // so dropping the parent must cascade into the frame's registry
    // unregister and free both contexts. This is the path that hung before
    // closures were dropped outside the registry lock.
    drop(f);
    drop(parent);
    assert!(
        frame_weak.upgrade().is_none(),
        "frame context leaked: parent teardown did not cascade"
    );
    assert!(
        parent_weak.upgrade().is_none(),
        "parent context leaked: a host-fn closure still holds a strong Arc"
    );
}

/// A function from the frame that throws must propagate its (frame-realm)
/// Error into the parent's catch block with correct cross-realm identity.
#[test]
fn cross_context_exception_propagation() {
    let (parent, frame) = setup_frame_pair();
    let parent_weak: Weak<Mutex<Context>> = Arc::downgrade(&parent);
    let f = Arc::new(Mutex::new(frame));
    let frame_weak: Weak<Mutex<Context>> = Arc::downgrade(&f);
    let f2 = f.clone();

    let mut parent_ctx = parent.lock().expect("parent lock");
    parent_ctx
        .register_fn_js("getFrameGlobal", 0, move |_ctx, _args| {
            let frame_ctx = f2.lock().expect("frame lock");
            Ok(frame_ctx.global())
        })
        .expect("register handoff fn");

    let out = parent_ctx
        .eval_value(
            r#"
            var g = getFrameGlobal();
            var caught = null;
            try {
                g.frameMarker.thrower();
            } catch (e) {
                caught = e;
            }
            var results = [];
            results.push(caught !== null);
            results.push(caught.message);
            results.push(caught instanceof Error);            // false: frame-realm Error
            results.push(caught instanceof g.Error);          // true: frame's Error
            results.push(String(caught.stack).indexOf("thrower") !== -1);
            results.join("|")
            "#,
            "parent-exception.js",
        )
        .expect("parent exception eval");

    let s = out.to_display_string();
    assert_eq!(
        s,
        "true|frame boom|false|true|true",
        "cross-realm exception semantics mismatch: {s}"
    );
    drop(out); // release the JS handle before any context is freed below

    // Honest teardown: single-direction capture (parent closure → frame),
    // so both contexts must really drop here. The parent's unregister drops
    // the closure holding the last frame Arc, which re-enters the registry
    // lock from the frame's own unregister — the exact deadlock this fixes.
    drop(parent_ctx);
    drop(f);
    drop(parent);
    assert!(
        frame_weak.upgrade().is_none(),
        "frame context leaked: parent teardown did not cascade"
    );
    assert!(
        parent_weak.upgrade().is_none(),
        "parent context leaked: a host-fn closure still holds a strong Arc"
    );
}

/// Dropping a frame context while the parent still holds its objects
/// must keep those objects alive (realm-after-adoption: the frame's
/// document outlives the frame when adopted into the parent tree).
#[test]
fn cross_context_frame_drop_adoption() {
    let (parent, frame) = setup_frame_pair();
    let parent_weak: Weak<Mutex<Context>> = Arc::downgrade(&parent);
    let f: Arc<Mutex<Context>> = Arc::new(Mutex::new(frame));
    let weak: Weak<Mutex<Context>> = Arc::downgrade(&f);
    let weak2 = weak.clone();

    let mut parent_ctx = parent.lock().expect("parent lock");
    parent_ctx
        .register_fn_js("getFrameGlobal", 0, move |_ctx, _args| {
            // Weak capture: once the test drops its strong Arc the frame
            // context is really freed (the registry must not keep it alive).
            let frame_ctx = weak2
                .upgrade()
                .ok_or_else(|| jsrt::HostJsError::Message("frame context dropped".into()))?;
            let guard = frame_ctx.lock().expect("frame lock");
            Ok(guard.global())
        })
        .expect("register handoff fn");

    let out = parent_ctx
        .eval_value(
            r#"
            var g = getFrameGlobal();
            var adopted = g.frameMarker;   // parent holds a frame-realm object
            "adopted"
            "#,
            "parent-adopt.js",
        )
        .expect("parent adopt eval");
    assert_eq!(out.to_display_string(), "adopted");

    // Drop the frame context entirely (last strong reference).
    drop(f);
    drop(parent_ctx);
    assert!(weak.upgrade().is_none(), "frame context still alive");

    // The adopted object must still be readable (its realm's intrinsics
    // are kept alive by the reference chain from the parent).
    let post = parent
        .lock()
        .expect("parent lock")
        .eval_value(
            r#"
            [adopted.x, adopted.getMe(), Object.getPrototypeOf(adopted) === Object.prototype].join("|")
            "#,
            "parent-post-drop.js",
        )
        .expect("parent post-drop eval");
    assert_eq!(
        post.to_display_string(),
        "42|7|false",
        "adopted frame object died with its context"
    );

    // Mirror direction: the frame registered no host fns here, so nothing
    // can hold the parent alive — it must be freed too. Both JS handles are
    // released first (a `JsValue` outliving its context would call
    // `JS_FreeValue` on freed memory).
    drop(post);
    drop(out);
    drop(parent);
    assert!(
        parent_weak.upgrade().is_none(),
        "parent context leaked: a host-fn closure still holds a strong Arc"
    );
}

/// Marginal RSS cost of one additional JS context on a live runtime:
/// 10 contexts each evaluating a ~2KB script (classes + objects), then a
/// runtime-wide gc, measured via `/proc/self/statm`. A warmup context
/// absorbs one-time runtime costs so the delta is the per-context cost.
#[test]
fn cross_context_memory_cost() {
    fn rss_kb() -> u64 {
        let statm = std::fs::read_to_string("/proc/self/statm").expect("read statm");
        let resident_pages: u64 = statm
            .split_whitespace()
            .nth(1)
            .expect("statm resident field")
            .parse()
            .expect("parse resident pages");
        resident_pages * 4
    }

    let script = r#"
    globalThis.__mem = (function () {
        function Point(x, y) { this.x = x; this.y = y; }
        Point.prototype.norm = function () { return Math.sqrt(this.x * this.x + this.y * this.y); };
        function Widget(id, label) { this.id = id; this.label = label; this.children = []; }
        Widget.prototype.add = function (child) { this.children.push(child); return this; };
        Widget.prototype.render = function () { return "<w id=\"" + this.id + "\">" + this.label + "</w>"; };
        function TreeNode(name) { this.name = name; this.kids = []; }
        TreeNode.prototype.walk = function (out) { out.push(this.name); for (var i = 0; i < this.kids.length; i++) this.kids[i].walk(out); return out; };
        class Vec2 { constructor(a, b) { this.a = a; this.b = b; } add(o) { return new Vec2(this.a + o.a, this.b + o.b); } dot(o) { return this.a * o.a + this.b * o.b; } }
        var points = [];
        for (var i = 0; i < 24; i++) points.push(new Point(i, i * 2));
        var root = new TreeNode("root");
        for (var i = 0; i < 12; i++) { var n = new TreeNode("node" + i); root.kids.push(n); for (var j = 0; j < 4; j++) n.kids.push(new TreeNode("leaf" + i + "_" + j)); }
        var widgets = [];
        for (var i = 0; i < 10; i++) widgets.push(new Widget(i, "widget-" + i).add(new Widget(i * 100, "child")));
        var vecs = [];
        for (var i = 0; i < 16; i++) vecs.push(new Vec2(i, -i));
        var strings = [];
        for (var i = 0; i < 32; i++) strings.push("mem-probe-string-" + i + "-" + "x".repeat(8));
        return {
            pointCount: points.length,
            walked: root.walk([]).length,
            widgetHtml: widgets[3].render(),
            vecDot: vecs[5].dot(vecs[6]),
            stringCount: strings.length,
            norm: points[7].norm(),
        };
    })();
    "mem-loaded"
    "#;

    let rt = Runtime::new().expect("runtime");
    let baseline_kb = rss_kb();
    {
        let mut warm = rt.new_context().expect("warmup context");
        warm.eval_value(script, "mem-warmup.js")
            .expect("warmup eval");
        warm.gc();
    }
    let after_warmup_kb = rss_kb();

    let before_kb = rss_kb();
    let mut contexts = Vec::new();
    for _ in 0..10 {
        let mut ctx = rt.new_context().expect("context");
        let out = ctx.eval_value(script, "mem.js").expect("mem eval");
        assert_eq!(out.to_display_string(), "mem-loaded");
        contexts.push(ctx);
    }
    for ctx in &contexts {
        ctx.gc();
    }
    let after_kb = rss_kb();

    let delta_kb = after_kb.saturating_sub(before_kb);
    let per_context_bytes = delta_kb * 1024 / 10;
    eprintln!(
        "MEMORY-PER-CONTEXT: script_bytes={} baseline_kb={} after_warmup_kb={} before_kb={} after_kb={} delta_kb={} per_context_bytes={}",
        script.len(),
        baseline_kb,
        after_warmup_kb,
        before_kb,
        after_kb,
        delta_kb,
        per_context_bytes
    );
    assert!(
        delta_kb > 0,
        "RSS delta must be positive to measure per-context cost"
    );

    let probe = contexts[9]
        .eval_value(
            "__mem.pointCount + '/' + __mem.walked + '/' + __mem.stringCount",
            "probe.js",
        )
        .expect("probe eval");
    assert_eq!(probe.to_display_string(), "24/61/32");
    // KYVELIX-W272A: release the JS handle before the contexts it reads.
    drop(probe);
    drop(contexts);
}
