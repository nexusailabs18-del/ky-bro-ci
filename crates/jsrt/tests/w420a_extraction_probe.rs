//! KYVELIX-W420A — extraction-mode fp prelude trim anti-detection identity.
//!
//! Runs the W413A scrape consistency probe and the W396A fp identity probe
//! (150+ properties/descriptors/toString/shape checks) through the REAL
//! jsrt prelude compile/install path (`compile_prelude` -> `PreludeBytecode`
//! -> `install_prelude`, which applies the W412A extraction-mode source trim
//! on QuickJS) under:
//!
//!   * full_compat (`KYVELIX_PRELUDE_TRIM_FP_LAZY=0`) vs extraction
//!     (`KYVELIX_EXTRACTION_MODE=1`, trim on), and
//!   * QuickJS (default) and JSC (`--features backend-jsc`).
//!
//! The trim flag is cached once per process, so the parent test spawns this
//! same test binary as a child per (engine, flag) configuration and compares
//! the JSON byte-for-byte. DIFF 0 is the required contract (AGENTS.md hard
//! constraint #3: fingerprint profile-consistent everywhere).

use std::process::Command;

const W413_PROBE_JS: &str = include_str!("../../fp/tests/assets/scrape_consistency_probe.js");
const W396_PROBE_JS: &str = include_str!("assets/w420a_w396a_probe.js");

const W396_MOCK: &str = r#"
(function(){
  if (typeof window === 'undefined') globalThis.window = globalThis;
  if (typeof navigator === 'undefined') globalThis.navigator = { userAgent: 'mock', platform: 'Linux', language: 'en-US', languages: ['en-US'], permissions: { query: async () => ({state:'prompt'}) }, mediaDevices: { enumerateDevices: async () => [] }, connection: { downlink: 1, effectiveType: '4g', rtt: 50, saveData: false } };
  if (typeof screen === 'undefined') globalThis.screen = {};
  if (typeof document === 'undefined') globalThis.document = { fonts: undefined };
  if (typeof HTMLCanvasElement === 'undefined') { globalThis.HTMLCanvasElement = class HTMLCanvasElement { constructor(){ this.width=300; this.height=150; } getContext(id){ id=String(id).toLowerCase(); if (id==='2d') { if(!this._c2) this._c2=new globalThis.CanvasRenderingContext2D(this); return this._c2; } if (id==='webgl'||id==='experimental-webgl') { if(!this._gl) this._gl=new globalThis.WebGLRenderingContext(this); return this._gl; } if (id==='webgl2') { if(!this._gl2) this._gl2=new globalThis.WebGL2RenderingContext(this); return this._gl2; } return null; } toDataURL(){ return 'data:,'; } toBlob(cb){ cb && cb(null); } }; }
  if (typeof CanvasRenderingContext2D === 'undefined') globalThis.CanvasRenderingContext2D = class CanvasRenderingContext2D { constructor(canvas){ this.canvas=canvas; } };
  if (typeof WebGLRenderingContext === 'undefined') globalThis.WebGLRenderingContext = class WebGLRenderingContext { constructor(canvas){ this.canvas=canvas; } getParameter(){ return null; } getExtension(){ return null; } getSupportedExtensions(){ return []; } clearColor(){} readPixels(x,y,w,h,f,t,p){ if (p && p.fill) p.fill(0); } };
  if (typeof WebGL2RenderingContext === 'undefined') globalThis.WebGL2RenderingContext = class WebGL2RenderingContext extends globalThis.WebGLRenderingContext {};
  if (typeof AudioContext === 'undefined') globalThis.AudioContext = class AudioContext {};
  if (typeof OfflineAudioContext === 'undefined') globalThis.OfflineAudioContext = class OfflineAudioContext { startRendering(){ return Promise.resolve({numberOfChannels:0, getChannelData(){return new Float32Array(0)}}); } };
  if (typeof RTCPeerConnection === 'undefined') globalThis.RTCPeerConnection = class RTCPeerConnection {};
  if (typeof performance === 'undefined') globalThis.performance = { now: () => 0 };
})();
"#;

struct Fixture {
    doc: dom::Document,
    nodes: Vec<(
        &'static str,
        dom::node::NodeId,
        &'static str,
        bool,
        bool,
        &'static str,
    )>,
}

fn build_fixture() -> Fixture {
    let mut doc = dom::Document::new();
    let html = doc.create_element("html");
    let body = doc.create_element("body");
    doc.append_child(html, body).unwrap();
    let mut nodes: Vec<(
        &'static str,
        dom::node::NodeId,
        &'static str,
        bool,
        bool,
        &'static str,
    )> = Vec::new();
    nodes.push(("html", html, "html", false, false, ""));
    nodes.push(("body", body, "body", false, false, ""));

    let block = doc.create_element("div");
    doc.node_mut(block).unwrap().set_attr("id", "visible-block");
    doc.node_mut(block)
        .unwrap()
        .set_attr("style", "width:300px;height:120px");
    doc.append_child(body, block).unwrap();
    nodes.push((
        "visible-block",
        block,
        "div",
        false,
        false,
        "width:300px;height:120px",
    ));

    let span = doc.create_element("span");
    doc.node_mut(span).unwrap().set_attr("id", "visible-inline");
    doc.append_child(body, span).unwrap();
    nodes.push(("visible-inline", span, "span", false, false, ""));

    let hidden_inline = doc.create_element("div");
    doc.node_mut(hidden_inline)
        .unwrap()
        .set_attr("id", "hidden-inline");
    doc.node_mut(hidden_inline)
        .unwrap()
        .set_attr("style", "display:none");
    doc.append_child(body, hidden_inline).unwrap();
    nodes.push((
        "hidden-inline",
        hidden_inline,
        "div",
        true,
        false,
        "display:none",
    ));

    let hidden_attr = doc.create_element("div");
    doc.node_mut(hidden_attr)
        .unwrap()
        .set_attr("id", "hidden-attr");
    doc.node_mut(hidden_attr).unwrap().set_attr("hidden", "");
    doc.append_child(body, hidden_attr).unwrap();
    nodes.push(("hidden-attr", hidden_attr, "div", true, false, ""));

    let hidden_parent = doc.create_element("div");
    doc.node_mut(hidden_parent)
        .unwrap()
        .set_attr("id", "hidden-parent");
    doc.node_mut(hidden_parent)
        .unwrap()
        .set_attr("style", "display:none");
    doc.append_child(body, hidden_parent).unwrap();
    nodes.push((
        "hidden-parent",
        hidden_parent,
        "div",
        true,
        false,
        "display:none",
    ));

    let hidden_child = doc.create_element("div");
    doc.node_mut(hidden_child)
        .unwrap()
        .set_attr("id", "hidden-ancestor");
    doc.node_mut(hidden_child)
        .unwrap()
        .set_attr("style", "width:200px;height:40px");
    doc.append_child(hidden_parent, hidden_child).unwrap();
    nodes.push((
        "hidden-ancestor",
        hidden_child,
        "div",
        false,
        true,
        "width:200px;height:40px",
    ));

    let vis_hidden = doc.create_element("div");
    doc.node_mut(vis_hidden)
        .unwrap()
        .set_attr("id", "visibility-hidden");
    doc.node_mut(vis_hidden)
        .unwrap()
        .set_attr("style", "visibility:hidden;width:120px;height:30px");
    doc.append_child(body, vis_hidden).unwrap();
    nodes.push((
        "visibility-hidden",
        vis_hidden,
        "div",
        false,
        false,
        "visibility:hidden;width:120px;height:30px",
    ));

    Fixture { doc, nodes }
}

fn w413_spec(persona: &fp::persona::Persona) -> serde_json::Value {
    use serde_json::json;
    let fixture = build_fixture();
    let v = fp::scrape::ScrapeViewport::from_persona(persona);
    let cfg = layout::stub::StubGeometryConfig {
        viewport_width: v.inner_width as f32,
        viewport_height: v.inner_height as f32,
        persona_seed: v.persona_seed,
    };
    let mut id_by_node = std::collections::HashMap::new();
    for (id, node, _, _, _, _) in &fixture.nodes {
        id_by_node.insert(*node, *id);
    }
    let mut elements = Vec::new();
    for (id, node, tag, _own_hidden, hidden_by_ancestor, style) in &fixture.nodes {
        let sg = layout::stub::stub_geometry_for_node(&fixture.doc, *node, &cfg)
            .unwrap_or_else(|| panic!("stub geometry for {id}"));
        let parent_id = fixture
            .doc
            .parent(*node)
            .and_then(|p| id_by_node.get(&p).copied());
        let offset_parent = sg
            .geom
            .offset_parent_node
            .and_then(|p| id_by_node.get(&p).copied());
        let display = match tag {
            &"span" => "inline",
            _ => "block",
        };
        elements.push(json!({
            "id": id, "tag": tag, "style": style,
            "hiddenAttr": *id == "hidden-attr", "inputHidden": false, "className": "",
            "display": if sg.display_none { "none" } else { display },
            "visHidden": sg.visibility_hidden,
            "hidden": sg.display_none && !*hidden_by_ancestor,
            "hiddenByAncestor": *hidden_by_ancestor,
            "rect": {"x": sg.rect.x, "y": sg.rect.y, "width": sg.rect.width, "height": sg.rect.height},
            "offset": {"l": sg.geom.offset_left, "t": sg.geom.offset_top, "w": sg.geom.offset_width, "h": sg.geom.offset_height},
            "client": {"l": sg.geom.client_left, "t": sg.geom.client_top, "w": sg.geom.client_width, "h": sg.geom.client_height},
            "scroll": {"w": sg.geom.scroll_width, "h": sg.geom.scroll_height},
            "offsetParent": offset_parent, "parent": parent_id,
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

fn new_engine_ctx(
    engine: &str,
) -> (
    Box<dyn jsrt::engine::JsContextHandle>,
    Box<dyn jsrt::engine::JsEngine>,
) {
    use jsrt::engine::{JsEngine, JsRuntimeHandle, RuntimeOptions};
    match engine {
        "quickjs" => {
            let e = jsrt::backends::quickjs::QuickJsEngine;
            let rt = e
                .new_runtime(RuntimeOptions::default())
                .expect("qjs runtime");
            let ctx = rt.new_context().expect("qjs context");
            (ctx, Box::new(e))
        }
        "jsc" => {
            #[cfg(feature = "backend-jsc")]
            {
                let e = jsrt::backends::jsc::JscEngine::new().expect("jsc engine");
                let rt = e
                    .new_runtime(RuntimeOptions::default())
                    .expect("jsc runtime");
                let ctx = rt.new_context().expect("jsc context");
                (ctx, Box::new(e))
            }
            #[cfg(not(feature = "backend-jsc"))]
            {
                panic!("jsc probe requires --features backend-jsc");
            }
        }
        other => panic!("unknown engine {other}"),
    }
}

fn eval_json(ctx: &mut dyn jsrt::engine::JsContextHandle, code: &str, file: &str) -> String {
    let v = ctx
        .eval_and_run_jobs(code, file)
        .unwrap_or_else(|e| panic!("{file}: {e}"));
    v.to_json().as_str().unwrap_or_default().to_string()
}

fn install_fp_prelude(
    engine: &dyn jsrt::engine::JsEngine,
    ctx: &mut dyn jsrt::engine::JsContextHandle,
    source: &str,
) {
    let bc = engine
        .compile_prelude(ctx, source, "fingerprint-prelude.js")
        .expect("engine prelude compile must go through the bytecode path");
    engine
        .install_prelude(ctx, bc.as_ref(), source)
        .expect("prelude install");
}

fn run_w396(engine_name: &str, source: &str) -> String {
    let (mut ctx, engine) = new_engine_ctx(engine_name);
    let _ = eval_json(&mut ctx, W396_MOCK, "mock.js");
    install_fp_prelude(engine.as_ref(), &mut *ctx, source);
    let _ = eval_json(&mut ctx, W396_PROBE_JS, "w420a_w396a_probe.js");
    eval_json(
        &mut ctx,
        "JSON.stringify(globalThis.__w396_probe_out)",
        "probe-out.js",
    )
}

fn w413_personas() -> Vec<(&'static str, fp::persona::Persona)> {
    use fp::persona::{Persona, PersonaGenerator, PersonaProfile};
    vec![
        (
            "Chrome131Win11(default)",
            Persona::from_profile(PersonaProfile::Chrome131Win11, 0xDEAD_BEEF_1234_5678),
        ),
        (
            "Chrome131MacOS(gen)",
            PersonaGenerator::new(PersonaProfile::Chrome131MacOS, 0x1111_2222_3333_4444).generate(),
        ),
        (
            "Chrome131Linux(gen)",
            PersonaGenerator::new(PersonaProfile::Chrome131Linux, 0x5555_6666_7777_8888).generate(),
        ),
        (
            "Chrome131Android(gen)",
            PersonaGenerator::new(PersonaProfile::Chrome131Android, 0x9999_AAAA_BBBB_CCCC)
                .generate(),
        ),
    ]
}

fn run_w413(engine_name: &str, _source: &str) -> String {
    let mut out = serde_json::Map::new();
    for (name, persona) in w413_personas() {
        let source = fp::prelude::fingerprint_prelude(&persona);
        let spec = w413_spec(&persona);
        let (mut ctx, engine) = new_engine_ctx(engine_name);
        let _ = eval_json(
            &mut ctx,
            "globalThis[Symbol.for('kyvelix.internal')] = Object.create(null); globalThis.__kyvelix_fp_eager = false; 'ok'",
            "w413-boot.js",
        );
        let _ = eval_json(&mut ctx, W413_PROBE_JS, "scrape_consistency_probe.js");
        let r = eval_json(
            &mut ctx,
            &format!("String(__kyScrapeSetup({}))", spec),
            "w413-setup.js",
        );
        assert_eq!(r, "true", "W413A setup failed");
        install_fp_prelude(engine.as_ref(), &mut *ctx, &source);
        let probe = eval_json(
            &mut ctx,
            "JSON.stringify(__kyScrapeProbe())",
            "w413-probe.js",
        );
        let v: serde_json::Value = serde_json::from_str(&probe).expect("w413 probe json");
        out.insert(name.to_string(), v);
    }
    serde_json::Value::Object(out).to_string()
}

fn diff_json(prefix: &str, a: &serde_json::Value, b: &serde_json::Value, out: &mut Vec<String>) {
    use serde_json::Value;
    if a == b {
        return;
    }
    match (a, b) {
        (Value::Object(ma), Value::Object(mb)) => {
            let mut keys: Vec<&String> = ma.keys().chain(mb.keys()).collect();
            keys.sort();
            keys.dedup();
            for k in keys {
                let p = format!("{prefix}.{k}");
                match (ma.get(k), mb.get(k)) {
                    (Some(x), Some(y)) => diff_json(&p, x, y, out),
                    (Some(x), None) => out.push(format!(
                        "{p}: full_compat={} | extraction=<absent>",
                        trunc(x)
                    )),
                    (None, Some(y)) => out.push(format!(
                        "{p}: full_compat=<absent> | extraction={}",
                        trunc(y)
                    )),
                    (None, None) => {}
                }
            }
        }
        (Value::Array(ma), Value::Array(mb)) => {
            if ma.len() != mb.len() {
                out.push(format!(
                    "{prefix}: full_compat len={} [{}] | extraction len={} [{}]",
                    ma.len(),
                    trunc(a),
                    mb.len(),
                    trunc(b)
                ));
                return;
            }
            for (i, (x, y)) in ma.iter().zip(mb.iter()).enumerate() {
                diff_json(&format!("{prefix}[{i}]"), x, y, out);
            }
        }
        _ => out.push(format!(
            "{prefix}: full_compat={} | extraction={}",
            trunc(a),
            trunc(b)
        )),
    }
}

fn trunc(v: &serde_json::Value) -> String {
    let s = v.to_string();
    if s.len() > 160 {
        format!("{}…({}B)", &s[..160], s.len())
    } else {
        s
    }
}

/// Child entry: emits the probe JSON with markers for one (engine, mode).
#[test]
fn w420a_child_probe() {
    if std::env::var_os("W420A_CHILD").is_none() {
        return;
    }
    let engine = std::env::var("W420A_ENGINE").unwrap_or_else(|_| "quickjs".into());
    let probe = std::env::var("W420A_PROBE").unwrap_or_else(|_| "w396".into());
    let persona = fp::persona::Persona::from_profile(
        fp::persona::PersonaProfile::Chrome131Win11,
        0xDEADBEEFDEADBEEF,
    );
    let source = fp::prelude::fingerprint_prelude(&persona);
    let out = match probe.as_str() {
        "w396" => run_w396(&engine, &source),
        "w413" => run_w413(&engine, &source),
        other => panic!("unknown probe {other}"),
    };
    println!("<<<W420A_JSON>>>{out}<<<END_W420A_JSON>>>");
}

fn spawn_child(engine: &str, probe: &str, extraction: bool) -> String {
    let exe = std::env::current_exe().expect("current_exe");
    let mut cmd = Command::new(exe);
    cmd.args(["--exact", "w420a_child_probe", "--nocapture"]);
    cmd.env("W420A_CHILD", "1");
    cmd.env("W420A_ENGINE", engine);
    cmd.env("W420A_PROBE", probe);
    // Always disable disk cache: memory cache is enough for one compile and
    // the split rewrite key includes the trim flag.
    cmd.env("KYVELIX_PRELUDE_DISK_CACHE", "0");
    if extraction {
        cmd.env("KYVELIX_EXTRACTION_MODE", "1");
        cmd.env("KYVELIX_PRELUDE_TRIM_FP_LAZY", "1");
        cmd.env_remove("KYVELIX_EXTRACTION_JSC");
    } else {
        cmd.env_remove("KYVELIX_EXTRACTION_MODE");
        cmd.env("KYVELIX_PRELUDE_TRIM_FP_LAZY", "0");
    }
    let out = cmd.output().expect("spawn child");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "child {engine}/{probe}/extraction={extraction} failed:\nstdout={stdout}\nstderr={stderr}"
    );
    let start = "<<<W420A_JSON>>>";
    let end = "<<<END_W420A_JSON>>>";
    let i = stdout
        .find(start)
        .unwrap_or_else(|| panic!("no JSON marker in child stdout:\n{stdout}\n{stderr}"));
    let j = stdout[i + start.len()..]
        .find(end)
        .unwrap_or_else(|| panic!("no end marker"));
    stdout[i + start.len()..i + start.len() + j]
        .trim()
        .to_string()
}

#[test]
fn w420a_extraction_probe_identity_diff0() {
    let engines: &[&str] = if cfg!(feature = "backend-jsc") {
        &["quickjs", "jsc"]
    } else {
        &["quickjs"]
    };
    let report = std::env::var_os("W420A_REPORT").is_some();
    let mut diffs = 0usize;
    for engine in engines {
        for probe in ["w396", "w413"] {
            let full_raw = spawn_child(engine, probe, false);
            let ext_raw = spawn_child(engine, probe, true);
            let full: serde_json::Value = serde_json::from_str(&full_raw)
                .unwrap_or_else(|e| panic!("{engine}/{probe} full json: {e}: {full_raw}"));
            let ext: serde_json::Value = serde_json::from_str(&ext_raw)
                .unwrap_or_else(|e| panic!("{engine}/{probe} ext json: {e}: {ext_raw}"));
            let mut d = Vec::new();
            diff_json("", &full, &ext, &mut d);
            eprintln!(
                "W420A | {engine} | {probe} | full_bytes={} ext_bytes={} | DIFF={}",
                full_raw.len(),
                ext_raw.len(),
                d.len()
            );
            // KYVELIX-W755A: always print the diff lines when there are any —
            // the assert message points at this table, and a run without
            // W420A_REPORT used to print nothing at all.
            if report || !d.is_empty() {
                for line in d.iter().take(400) {
                    eprintln!("DIFF | {engine} | {probe} | {line}");
                }
            }
            diffs += d.len();
        }
    }
    assert_eq!(
        diffs, 0,
        "extraction-mode fp prelude probe identity DIFF (see table above)"
    );
}
