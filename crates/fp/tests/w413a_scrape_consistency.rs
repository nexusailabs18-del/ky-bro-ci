//! KYVELIX-W413A — scrape-mode stub geometry/visibility anti-detection
//! consistency corpus (fp-owned).
//!
//! The JS probe asset (`tests/assets/scrape_consistency_probe.js`) checks the
//! cross-surface invariants bot detectors use: offsetWidth/offsetHeight vs
//! getBoundingClientRect/clientWidth, inline display:none/visibility:hidden,
//! window.inner*/outer* vs screen/devicePixelRatio, matchMedia viewport +
//! device queries, documentElement.clientWidth, elementFromPoint,
//! getComputedStyle, ResizeObserver/IntersectionObserver entries and
//! scrollTo/scrollY.
//!
//! It runs in a real JS engine (QuickJS by default, JSC with
//! `--features backend-jsc`) against the actual `fingerprint_prelude` output
//! and the actual W409A `layout::stub` geometry for a fixed DOM snapshot.

use fp::persona::{Persona, PersonaGenerator, PersonaProfile};
use fp::prelude::fingerprint_prelude;
use fp::scrape::ScrapeViewport;
use serde_json::{json, Value};

const PROBE_JS: &str = include_str!("assets/scrape_consistency_probe.js");

/// Four personas: the default Chrome131Win11 plus three generated personas.
fn corpus_personas() -> Vec<(&'static str, Persona)> {
    let default = Persona::from_profile(PersonaProfile::Chrome131Win11, 0xDEAD_BEEF_1234_5678);
    let mac = PersonaGenerator::new(PersonaProfile::Chrome131MacOS, 0x1111_2222_3333_4444).generate();
    let linux = PersonaGenerator::new(PersonaProfile::Chrome131Linux, 0x5555_6666_7777_8888).generate();
    let android = PersonaGenerator::new(PersonaProfile::Chrome131Android, 0x9999_AAAA_BBBB_CCCC).generate();
    vec![
        ("Chrome131Win11(default)", default),
        ("Chrome131MacOS(gen)", mac),
        ("Chrome131Linux(gen)", linux),
        ("Chrome131Android(gen)", android),
    ]
}

struct Fixture {
    doc: dom::Document,
    nodes: Vec<(&'static str, dom::node::NodeId, &'static str, bool, bool, &'static str)>,
    // (id, node, tag, own_hidden, hidden_by_ancestor, style)
}

fn build_fixture() -> Fixture {
    let mut doc = dom::Document::new();
    let html = doc.create_element("html");
    let body = doc.create_element("body");
    doc.append_child(html, body).unwrap();

    let mut nodes: Vec<(&'static str, dom::node::NodeId, &'static str, bool, bool, &'static str)> = Vec::new();
    nodes.push(("html", html, "html", false, false, ""));
    nodes.push(("body", body, "body", false, false, ""));

    let block = doc.create_element("div");
    doc.node_mut(block).unwrap().set_attr("id", "visible-block");
    doc.node_mut(block).unwrap().set_attr("style", "width:300px;height:120px");
    doc.append_child(body, block).unwrap();
    nodes.push(("visible-block", block, "div", false, false, "width:300px;height:120px"));

    let span = doc.create_element("span");
    doc.node_mut(span).unwrap().set_attr("id", "visible-inline");
    doc.append_child(body, span).unwrap();
    nodes.push(("visible-inline", span, "span", false, false, ""));

    let hidden_inline = doc.create_element("div");
    doc.node_mut(hidden_inline).unwrap().set_attr("id", "hidden-inline");
    doc.node_mut(hidden_inline).unwrap().set_attr("style", "display:none");
    doc.append_child(body, hidden_inline).unwrap();
    nodes.push(("hidden-inline", hidden_inline, "div", true, false, "display:none"));

    let hidden_attr = doc.create_element("div");
    doc.node_mut(hidden_attr).unwrap().set_attr("id", "hidden-attr");
    doc.node_mut(hidden_attr).unwrap().set_attr("hidden", "");
    doc.append_child(body, hidden_attr).unwrap();
    nodes.push(("hidden-attr", hidden_attr, "div", true, false, ""));

    let hidden_parent = doc.create_element("div");
    doc.node_mut(hidden_parent).unwrap().set_attr("id", "hidden-parent");
    doc.node_mut(hidden_parent).unwrap().set_attr("style", "display:none");
    doc.append_child(body, hidden_parent).unwrap();
    nodes.push(("hidden-parent", hidden_parent, "div", true, false, "display:none"));

    let hidden_child = doc.create_element("div");
    doc.node_mut(hidden_child).unwrap().set_attr("id", "hidden-ancestor");
    doc.node_mut(hidden_child).unwrap().set_attr("style", "width:200px;height:40px");
    doc.append_child(hidden_parent, hidden_child).unwrap();
    nodes.push(("hidden-ancestor", hidden_child, "div", false, true, "width:200px;height:40px"));

    let vis_hidden = doc.create_element("div");
    doc.node_mut(vis_hidden).unwrap().set_attr("id", "visibility-hidden");
    doc.node_mut(vis_hidden).unwrap().set_attr("style", "visibility:hidden;width:120px;height:30px");
    doc.append_child(body, vis_hidden).unwrap();
    nodes.push(("visibility-hidden", vis_hidden, "div", false, false, "visibility:hidden;width:120px;height:30px"));

    Fixture { doc, nodes }
}

/// Build the mock-DOM spec the probe setup consumes from the actual W409A
/// layout stub geometry.
#[allow(dead_code)]
fn build_spec(persona: &Persona, use_persona_config: bool) -> Value {
    let fixture = build_fixture();
    let cfg = if use_persona_config {
        let v = ScrapeViewport::from_persona(persona);
        layout::stub::StubGeometryConfig {
            viewport_width: v.inner_width as f32,
            viewport_height: v.inner_height as f32,
            persona_seed: v.persona_seed,
        }
    } else {
        layout::stub::StubGeometryConfig::default()
    };

    let mut id_by_node = std::collections::HashMap::new();
    for (id, node, _, _, _, _) in &fixture.nodes {
        id_by_node.insert(*node, *id);
    }

    let mut elements = Vec::new();
    for (id, node, tag, _own_hidden, hidden_by_ancestor, style) in &fixture.nodes {
        let sg = layout::stub::stub_geometry_for_node(&fixture.doc, *node, &cfg)
            .unwrap_or_else(|| panic!("stub geometry for {id}"));
        let parent_id = fixture.doc.parent(*node).and_then(|p| id_by_node.get(&p).copied());
        let offset_parent = sg
            .geom
            .offset_parent_node
            .and_then(|p| id_by_node.get(&p).copied());
        let display = match tag {
            &"span" => "inline",
            _ => "block",
        };
        elements.push(json!({
            "id": id,
            "tag": tag,
            "style": style,
            "hiddenAttr": *id == "hidden-attr",
            "inputHidden": false,
            "className": "",
            "display": if sg.display_none { "none" } else { display },
            "visHidden": sg.visibility_hidden,
            "hidden": sg.display_none && !*hidden_by_ancestor,
            "hiddenByAncestor": *hidden_by_ancestor,
            "rect": {
                "x": sg.rect.x, "y": sg.rect.y,
                "width": sg.rect.width, "height": sg.rect.height
            },
            "offset": {
                "l": sg.geom.offset_left, "t": sg.geom.offset_top,
                "w": sg.geom.offset_width, "h": sg.geom.offset_height
            },
            "client": {
                "l": sg.geom.client_left, "t": sg.geom.client_top,
                "w": sg.geom.client_width, "h": sg.geom.client_height
            },
            "scroll": { "w": sg.geom.scroll_width, "h": sg.geom.scroll_height },
            "offsetParent": offset_parent,
            "parent": parent_id,
        }));
    }

    json!({
        "elements": elements,
        "stubViewport": {
            "width": cfg.effective_viewport().0,
            "height": cfg.effective_viewport().1,
            "seed": cfg.persona_seed
        }
    })
}

fn persona_prelude(persona: &Persona) -> String {
    fingerprint_prelude(persona)
}

#[test]
fn w413a_scrape_viewport_env_bridge_and_registry_persistence() {
    use fp::registry::PersonaRegistry;

    // Guard process env. W561A: fp publication no longer mutates process env
    // (the old set_var raced with concurrent getenv in layout/libc); the hot
    // path hands the viewport/seed to layout explicitly. Cold env vars still
    // feed layout's OnceLock snapshot / uncached parser.
    let keys = [
        fp::scrape::ENV_STUB_GEOMETRY,
        fp::scrape::ENV_VIEWPORT_WIDTH,
        fp::scrape::ENV_VIEWPORT_HEIGHT,
        fp::scrape::ENV_PERSONA_SEED,
        fp::scrape::ENV_VIEWPORT_SPEC,
    ];
    let saved: Vec<Option<String>> = keys.iter().map(|k| std::env::var(k).ok()).collect();

    std::env::set_var(fp::scrape::ENV_STUB_GEOMETRY, "1");
    std::env::set_var(fp::scrape::ENV_VIEWPORT_WIDTH, "111");
    std::env::set_var(fp::scrape::ENV_VIEWPORT_HEIGHT, "222");
    std::env::set_var(fp::scrape::ENV_PERSONA_SEED, "0x33");
    std::env::set_var(fp::scrape::ENV_VIEWPORT_SPEC, "444,555,0x66");
    let sentinel: Vec<Option<String>> = keys.iter().map(|k| std::env::var(k).ok()).collect();
    let assert_env_unchanged = |ctx: &str| {
        let now: Vec<Option<String>> = keys.iter().map(|k| std::env::var(k).ok()).collect();
        assert_eq!(now, sentinel, "W561A: process env mutated on hot path ({ctx})");
    };

    let p = Persona::from_profile(PersonaProfile::Chrome131Win11, 0xABCD_1234_5678_9EF0);
    let v = p.scrape_viewport();
    assert!(v.is_consistent().is_ok());
    assert_eq!(v.inner_width, 1920);
    assert_eq!(v.inner_height, 1040);
    assert_eq!(v.outer_height, 1080, "outerHeight must clamp to screen height");
    assert!(v.outer_height <= v.screen_height && v.outer_height >= v.inner_height);

    let mut reg = PersonaRegistry::new();
    reg.register(p.clone());
    assert!(reg.set_active(&p.id));
    assert_eq!(fp::scrape::active_scrape_viewport(), Some(v));
    assert_eq!(fp::scrape::active_scrape_viewport_global(), Some(v));
    assert_env_unchanged("register/set_active");

    // Explicit viewport/seed handoff to layout (no env read/write).
    let layout_cfg = layout::stub::StubGeometryConfig {
        viewport_width: v.inner_width as f32,
        viewport_height: v.inner_height as f32,
        persona_seed: v.persona_seed,
    };
    assert_eq!(layout_cfg.viewport_width, 1920.0);
    assert_eq!(layout_cfg.viewport_height, 1040.0);
    assert_eq!(layout_cfg.persona_seed, p.seed);
    assert_eq!(reg.sync_scrape_env(), Some(v));
    assert_eq!(fp::scrape::active_scrape_viewport_global(), Some(v));
    assert_env_unchanged("sync_scrape_env");

    // Rotation publishes the new persona's viewport into the in-process slot.
    let p2 = Persona::from_profile(PersonaProfile::Chrome131Android, 0x2222_3333_4444_5555);
    reg.register(p2.clone());
    reg.set_active(&p2.id);
    let v2 = p2.scrape_viewport();
    assert_eq!(fp::scrape::active_scrape_viewport(), Some(v2));
    assert_env_unchanged("rotation");

    // W542A packed spec remains usable for cold env configuration.
    std::env::set_var(fp::scrape::ENV_VIEWPORT_SPEC, v.packed_spec());
    let cold = layout::stub::StubGeometryConfig::from_env_uncached();
    assert_eq!(cold.effective_viewport(), (v.inner_width as f32, v.inner_height as f32));
    assert_eq!(cold.persona_seed, v.persona_seed);

    // Clearing the active slot does not touch process env.
    fp::scrape::clear_scrape_env();
    assert_eq!(fp::scrape::active_scrape_viewport_global(), None);
    for (k, val) in keys.iter().zip(saved.iter()) {
        match val {
            Some(s) => std::env::set_var(k, s),
            None => std::env::remove_var(k),
        }
    }
}

#[test]
fn w413a_layout_stub_consumes_persona_viewport_and_visibility() {
    let fixture = build_fixture();
    for (name, p) in corpus_personas() {
        let v = p.scrape_viewport();
        let cfg = layout::stub::StubGeometryConfig {
            viewport_width: v.inner_width as f32,
            viewport_height: v.inner_height as f32,
            persona_seed: v.persona_seed,
        };
        for (id, node, _, own_hidden, hidden_by_ancestor, _) in &fixture.nodes {
            let sg = layout::stub::stub_geometry_for_node(&fixture.doc, *node, &cfg).unwrap();
            let should_hide = *own_hidden || *hidden_by_ancestor;
            if should_hide {
                assert!(sg.display_none, "{name}/{id}: expected display_none");
                assert_eq!(sg.geom.offset_width, 0.0, "{name}/{id}: hidden width");
                assert_eq!(sg.geom.offset_height, 0.0, "{name}/{id}: hidden height");
                assert!(sg.geom.offset_parent_node.is_none(), "{name}/{id}: hidden offsetParent");
            } else {
                assert!(!sg.display_none, "{name}/{id}: visible");
                assert!(sg.geom.offset_width > 0.0, "{name}/{id}: visible width");
                assert!(sg.geom.offset_height > 0.0, "{name}/{id}: visible height");
                assert_eq!(sg.rect.width, sg.geom.offset_width, "{name}/{id}: gBCR==offset");
                assert_eq!(sg.rect.height, sg.geom.offset_height, "{name}/{id}: gBCR==offset");
            }
        }
        // Root box uses the persona viewport, not the 1024x768 stub default.
        let root = fixture.nodes[0].1;
        let sg = layout::stub::stub_geometry_for_node(&fixture.doc, root, &cfg).unwrap();
        assert_eq!(sg.rect.width, v.inner_width as f32, "{name}: root width");
        assert_eq!(
            sg.rect.height,
            (v.inner_height as f32).max(200.0 + 4.0 * fixture.doc.node_count() as f32),
            "{name}: root height floor"
        );
    }
}

#[test]
fn w413a_probe_asset_present_and_prelude_surfaces_fixed() {
    for needle in [
        "__kyScrapeSetup",
        "__kyScrapeProbe",
        "documentElement.clientWidth matches innerWidth",
        "outerHeight<=screen.height",
        "matchMedia(orientation: portrait) matches viewport",
        "ResizeObserver",
        "IntersectionObserver",
        "elementFromPoint(visible center)",
        "getComputedStyle",
        "scrollTo(0,32) -> scrollY==32",
    ] {
        assert!(PROBE_JS.contains(needle), "probe asset missing {needle}");
    }
    for (name, p) in corpus_personas() {
        let prelude = persona_prelude(&p);
        let v = p.scrape_viewport();
        // Persona viewport drives the cdp DOM viewport (set_viewport sync).
        assert!(
            prelude.contains("__kyvelix_set_viewport"),
            "{name}: prelude must sync the cdp DOM viewport"
        );
        // Outer height is clamped to the screen (never > screen.height).
        assert!(
            prelude.contains("Math.min("),
            "{name}: outer box must be clamped to the screen"
        );
        // Viewport-family media queries are evaluated from the persona.
        assert!(
            prelude.contains("'width'") || prelude.contains("width|height"),
            "{name}: matchMedia viewport family must be persona-driven"
        );
        // Layout env bridge matches the prelude viewport.
        let env = v.env_pairs();
        assert_eq!(env[0].1, v.inner_width.to_string());
        assert_eq!(env[1].1, v.inner_height.to_string());
    }
}

// ---------------------------------------------------------------------------
// Real-engine probe harness (feature `probe-engine`; JSC with `backend-jsc`)
// ---------------------------------------------------------------------------

#[cfg(feature = "probe-engine")]
mod engine_probe {
    use super::*;
    use jsrt::engine::JsContextHandle;

    #[derive(Debug, Clone)]
    pub struct Mismatch {
        pub persona: String,
        pub engine: &'static str,
        pub surface: String,
        pub expected: String,
        pub actual: String,
    }

    fn bootstrap(eager: bool) -> String {
        let eager_line = if eager { "globalThis.__kyvelix_fp_eager = true;" } else { "" };
        format!(
            "globalThis[Symbol.for('kyvelix.internal')] = Object.create(null); \
             globalThis.__kyvelix_fp_eager = {}; {} 'ok'",
            if eager { "true" } else { "false" },
            eager_line
        )
    }

    fn run_ctx(
        ctx: &mut dyn JsContextHandle,
        persona_name: &str,
        engine: &'static str,
        mode: &'static str,
        persona: &Persona,
        use_persona_config: bool,
        eager: bool,
    ) -> Vec<Mismatch> {
        let spec = build_spec(persona, use_persona_config);
        let eval = |ctx: &mut dyn JsContextHandle, code: &str, file: &str| -> String {
            ctx.eval_and_run_jobs(code, file)
                .unwrap_or_else(|e| panic!("{engine}/{persona_name}/{mode}: {file}: {e}"))
                .to_json()
                .as_str()
                .unwrap_or_default()
                .to_string()
        };
        let _ = eval(ctx, &bootstrap(eager), "w413a-boot.js");
        let _ = eval(ctx, PROBE_JS, "scrape_consistency_probe.js");
        let setup = format!("String(__kyScrapeSetup({}))", spec);
        let r = eval(ctx, &setup, "w413a-setup.js");
        assert_eq!(r, "true", "{engine}/{persona_name}/{mode}: setup failed");
        let prelude = persona_prelude(persona);
        let _ = eval(ctx, &prelude, "fp-prelude.js");
        let results_json = eval(ctx, "JSON.stringify(__kyScrapeProbe())", "w413a-probe.js");
        let results: Vec<Value> = serde_json::from_str(&results_json)
            .unwrap_or_else(|e| panic!("{engine}/{persona_name}/{mode}: bad probe json: {e}: {results_json}"));
        let mut mismatches = Vec::new();
        for r in results {
            if r.get("ok").and_then(|v| v.as_bool()) != Some(true) {
                mismatches.push(Mismatch {
                    persona: persona_name.to_string(),
                    engine,
                    surface: r.get("surface").and_then(|v| v.as_str()).unwrap_or("?").to_string(),
                    expected: r.get("expected").and_then(|v| v.as_str()).unwrap_or("?").to_string(),
                    actual: r.get("actual").and_then(|v| v.as_str()).unwrap_or("?").to_string(),
                });
            }
        }
        mismatches
    }

    #[cfg(feature = "probe-engine")]
    fn quickjs_world() -> Box<dyn JsContextHandle> {
        use jsrt::backends::quickjs::QuickJsEngine;
        use jsrt::engine::{JsEngine, RuntimeOptions};
        QuickJsEngine
            .new_runtime(RuntimeOptions::default())
            .expect("quickjs runtime")
            .new_context()
            .expect("quickjs context")
    }

    #[cfg(feature = "probe-engine")]
    fn run_quickjs(persona_name: &str, persona: &Persona, mode: &'static str, use_persona_config: bool) -> Vec<Mismatch> {
        let mut ctx = quickjs_world();
        run_ctx(&mut *ctx, persona_name, "quickjs", mode, persona, use_persona_config, false)
    }

    #[cfg(feature = "backend-jsc")]
    fn run_jsc(persona_name: &str, persona: &Persona, mode: &'static str, use_persona_config: bool) -> Vec<Mismatch> {
        use jsrt::backends::jsc::{JscEngine, JscRuntime};
        let _engine = JscEngine::new().expect("jsc engine");
        let mut ctx = JscRuntime::new().new_context_concrete().expect("jsc context");
        run_ctx(&mut ctx, persona_name, "jsc", mode, persona, use_persona_config, false)
    }

    #[test]
    fn w413a_probe_corpus_across_personas_and_engines() {
        let report_only = std::env::var("W413A_REPORT_ONLY").ok().as_deref() == Some("1");
        let mut all_fixed = Vec::new();
        let mut all_legacy = Vec::new();
        for (name, persona) in corpus_personas() {
            // Fixed integration: persona viewport config drives the layout stub
            // (via fp ScrapeViewport -> layout env / StubGeometryConfig).
            all_legacy.extend(run_quickjs(name, &persona, "legacy", false));
            all_fixed.extend(run_quickjs(name, &persona, "fixed", true));
            #[cfg(feature = "backend-jsc")]
            {
                all_legacy.extend(run_jsc(name, &persona, "legacy", false));
                all_fixed.extend(run_jsc(name, &persona, "fixed", true));
            }
        }
        eprintln!("=== W413A scrape consistency mismatches: legacy={} fixed={} ===", all_legacy.len(), all_fixed.len());
        for m in all_legacy.iter().take(40) {
            eprintln!("LEGACY | {} | {} | {} | expected={} | actual={}", m.persona, m.engine, m.surface, m.expected, m.actual);
        }
        for m in all_fixed.iter().take(40) {
            eprintln!("FIXED | {} | {} | {} | expected={} | actual={}", m.persona, m.engine, m.surface, m.expected, m.actual);
        }
        if !report_only {
            assert!(
                all_fixed.is_empty(),
                "fixed scrape-mode consistency mismatches: {:#?}",
                all_fixed
            );
        }
    }

    fn fallback_check(ctx: &mut dyn JsContextHandle, engine: &str) {
        let (_, persona) = &corpus_personas()[0];
        let eval = |ctx: &mut dyn JsContextHandle, code: &str, file: &str| -> String {
            ctx.eval_and_run_jobs(code, file)
                .unwrap_or_else(|e| panic!("{engine}/{file}: {e}"))
                .to_json()
                .as_str()
                .unwrap_or_default()
                .to_string()
        };
        let _ = eval(ctx, "globalThis[Symbol.for('kyvelix.internal')] = Object.create(null); globalThis.window = globalThis; globalThis.screen = {}; globalThis.navigator = {}; 'ok'", "boot.js");
        let _ = eval(ctx, &persona_prelude(persona), "fp-prelude.js");
        let out = eval(ctx, r#"(function(){
            var w = window.innerWidth, h = window.innerHeight, d = window.devicePixelRatio;
            return JSON.stringify({
                mw: window.matchMedia('(min-width: ' + w + 'px)').matches,
                mw1: window.matchMedia('(min-width: ' + (w + 1) + 'px)').matches,
                mh: window.matchMedia('(min-height: ' + h + 'px)').matches,
                res: window.matchMedia('(resolution: ' + d + 'dppx)').matches,
                dev: window.matchMedia('(device-width: ' + screen.width + 'px)').matches,
                orient: window.matchMedia('(orientation: ' + (w < h ? 'portrait' : 'landscape') + ')').matches
            });
        })()"#, "fallback.js");
        let v: Value = serde_json::from_str(&out).expect("fallback json");
        for k in ["mw", "mh", "res", "dev", "orient"] {
            assert_eq!(v.get(k).and_then(|x| x.as_bool()), Some(true), "{engine}: fallback matchMedia {k} = {out}");
        }
        assert_eq!(v.get("mw1").and_then(|x| x.as_bool()), Some(false), "{engine}: fallback min-width+1 = {out}");
    }

    #[test]
    fn w413a_matchmedia_fallback_without_engine_matchmedia() {
        let mut q = quickjs_world();
        fallback_check(&mut *q, "quickjs");
        #[cfg(feature = "backend-jsc")]
        {
            use jsrt::backends::jsc::{JscEngine, JscRuntime};
            let _engine = JscEngine::new().expect("jsc engine");
            let mut c = JscRuntime::new().new_context_concrete().expect("jsc ctx");
            fallback_check(&mut c, "jsc");
        }
    }

    /// W396A lazy-unit identity: eager prelude vs lazy first-touch prelude
    /// must produce byte-identical probe results (DIFF 0).
    #[test]
    fn w413a_lazy_identity_diff0() {
        let (_, persona) = &corpus_personas()[0];
        let spec = build_spec(persona, true);
        let run = |eager: bool, ctx: &mut dyn JsContextHandle| -> String {
            let eval = |ctx: &mut dyn JsContextHandle, code: &str, file: &str| -> String {
                ctx.eval_and_run_jobs(code, file)
                    .unwrap_or_else(|e| panic!("{file}: {e}"))
                    .to_json()
                    .as_str()
                    .unwrap_or_default()
                    .to_string()
            };
            let _ = eval(ctx, &bootstrap(eager), "boot.js");
            let _ = eval(ctx, PROBE_JS, "probe.js");
            let _ = eval(ctx, &format!("String(__kyScrapeSetup({}))", spec), "setup.js");
            let _ = eval(ctx, &persona_prelude(persona), "fp-prelude.js");
            let probe = eval(ctx, "JSON.stringify(__kyScrapeProbe())", "run.js");
            // W396A shape identity: descriptor shapes of the geometry/media
            // surfaces must match between eager and lazy first-touch.
            let shape = eval(ctx, r#"(function(){
                function d(o, k) {
                    var x = Object.getOwnPropertyDescriptor(o, k);
                    if (!x) return null;
                    return { get: typeof x.get, set: typeof x.set, w: !!x.writable,
                             e: !!x.enumerable, c: !!x.configurable, t: typeof x.value };
                }
                var out = { win: {}, scr: {} };
                ['innerWidth','innerHeight','outerWidth','outerHeight','devicePixelRatio','screenX','screenY','matchMedia']
                    .forEach(function(k){ out.win[k] = d(globalThis, k); });
                ['width','height','availWidth','availHeight','colorDepth','pixelDepth','orientation']
                    .forEach(function(k){ out.scr[k] = d(screen, k); });
                out.mm = window.matchMedia('(min-width: 1px)').matches;
                return JSON.stringify(out);
            })()"#, "shape.js");
            format!("{probe}\n{shape}")
        };
        let mut q_lazy = quickjs_world();
        let lazy_q = run(false, &mut *q_lazy);
        let mut q_eager = quickjs_world();
        let eager_q = run(true, &mut *q_eager);
        assert_eq!(lazy_q, eager_q, "QuickJS lazy vs eager probe identity DIFF");
        #[cfg(feature = "backend-jsc")]
        {
            use jsrt::backends::jsc::{JscEngine, JscRuntime};
            let _engine = JscEngine::new().expect("jsc engine");
            let mut c1 = JscRuntime::new().new_context_concrete().expect("jsc ctx");
            let lazy_j = run(false, &mut c1);
            let _engine2 = JscEngine::new().expect("jsc engine");
            let mut c2 = JscRuntime::new().new_context_concrete().expect("jsc ctx");
            let eager_j = run(true, &mut c2);
            assert_eq!(lazy_j, eager_j, "JSC lazy vs eager probe identity DIFF");
        }
    }
}
