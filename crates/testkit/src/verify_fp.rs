//! KYVELIX-W763A: **fingerprint gate** for `kyvelix-gate-runner verify`.
//!
//! Why this gate exists
//! --------------------
//! Two fingerprint regressions shipped to a pin because no gate looked at them:
//!
//! 1. **W752A:** the first `gl.getParameter()` call re-initialised the 2D
//!    rasteriser, so the canvas hash flipped *after* the page had started
//!    (`662048736` → `4015139259`), permanently, on both backends. On top of
//!    that, the pre-GL hash `662048736` was identical for every persona — a
//!    persona-blind canvas.
//! 2. **W752A #1/#3/#4:** `__ky*` names were enumerable own properties of
//!    `window`, `document.all` was a real object, `[object Object]` was the
//!    `performance` tag and the QuickJS `performance.timeOrigin` was 1970.
//!
//! Every one of those is a *page-visible* tell that a scraper target can read in
//! three lines of JS, and none of them was covered by the fp linter gate
//! (`fp-gate` checks the persona linter, not a live engine realm).
//!
//! The gate (engine-only: **no Chrome, no Node, no corpus**)
//! -------------------------------------------------------
//! For each `(engine, persona)` arm — `quickjs` and `jsc` × the persona set — the
//! gate spawns the release engine, loads the embedded probe page twice (two
//! independent targets = two "worlds") and asserts:
//!
//! * canvas hash **identical at every step** of the WebGL init sequence
//!   (`getContext` → `getParameter(VERSION)` → `getSupportedExtensions` →
//!   `getExtension` → `MAX_TEXTURE_SIZE` → viewport/clear → `drawArrays`);
//! * **top == iframe**: the same-origin child realm hashes the same canvas;
//! * **world-2 identical**: the whole canonical fingerprint is byte-stable
//!   across targets (determinism);
//! * **QJS == JSC**: the canvas hash and the WebGL identity tuple agree between
//!   backends for one persona;
//! * **per-persona distinct**: canvas hash *and* WebGL renderer differ across
//!   personas (the W752A persona-blind tell), while staying stable **within** a
//!   persona;
//! * `Object.keys(window)` / `getOwnPropertyNames(window)` / `in` expose **no
//!   `__ky*`** name;
//! * `document.all` trio: `typeof === 'undefined'`, falsy, `== null`;
//! * `Object.prototype.toString.call(performance) === '[object Performance]'`;
//! * `|Date.now() - (timeOrigin + now)| < 1000 ms`;
//! * a **Worker round trip** completes (second realm, 5 s cap);
//! * `getComputedStyle(document.body).marginTop === '8px'` (UA stylesheet).
//!
//! The verdict is a per-check table; any failing check makes `verify` exit 1.

use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde_json::{json, Value};

use crate::harness::{median_f64, CdpClient, EngineProcess};
use crate::verify::Check;
use crate::verify_probe::ProbeServer;

/// Wave tag written into the JSON.
pub const FP_WAVE: &str = "W763A";

/// Personas the full profile probes (canvas/WebGL identity differ per persona).
pub const DEFAULT_FP_PERSONAS: &[&str] =
    &["chrome131-win11", "chrome131-linux", "chrome131-android"];

/// The `--profile smoke` persona set (CI-sized: two personas still prove
/// distinctness, which a single persona cannot).
pub const SMOKE_FP_PERSONAS: &[&str] = &["chrome131-win11", "chrome131-linux"];

/// Backends every persona is measured on: the QJS/JSC agreement is a gate.
pub const DEFAULT_FP_ENGINES: &[&str] = &["quickjs", "jsc"];

/// Worlds (independent targets) per arm.
pub const DEFAULT_FP_WORLDS: usize = 2;

/// Environment a fingerprint arm must NOT inherit: extraction mode strips the
/// render/CSS surface these checks measure, and a prelude-cache override would
/// change the install path.
pub const FP_UNSET_ENVS: &[&str] = &[
    "KYVELIX_EXTRACTION_MODE",
    "KYVELIX_EXTRACTION_JSC",
    "KYVELIX_NAV_DEADLINE_MS",
    "KYVELIX_PRELUDE_CACHE",
];

/// `performance.timeOrigin` sanity bound (ms).
pub const TIME_ORIGIN_TOLERANCE_MS: f64 = 1000.0;

/// What the fingerprint gate measures.
#[derive(Debug, Clone)]
pub struct FpGateConfig {
    pub personas: Vec<String>,
    pub engines: Vec<String>,
    pub worlds: usize,
    pub quiet: bool,
}

impl FpGateConfig {
    pub fn full() -> Self {
        Self {
            personas: DEFAULT_FP_PERSONAS.iter().map(|s| s.to_string()).collect(),
            engines: DEFAULT_FP_ENGINES.iter().map(|s| s.to_string()).collect(),
            worlds: DEFAULT_FP_WORLDS,
            quiet: false,
        }
    }

    pub fn smoke() -> Self {
        Self {
            personas: SMOKE_FP_PERSONAS.iter().map(|s| s.to_string()).collect(),
            worlds: DEFAULT_FP_WORLDS,
            ..Self::full()
        }
    }
}

// ===========================================================================
// Snapshot: the normalized shape of one probe payload
// ===========================================================================

/// One probed world, normalized to strings/numbers/bools so a shape change
/// (an `undefined` serialized as `{"type":"undefined"}`, a missing field) can
/// never be silently compared as "equal".
#[derive(Debug, Clone, Default, PartialEq)]
pub struct FpSnapshot {
    pub canvas_steps: Vec<u64>,
    pub canvas_hash: u64,
    pub canvas_stable: bool,
    pub webgl_supported: bool,
    pub webgl_vendor: String,
    pub webgl_renderer: String,
    pub webgl_unmasked_renderer: String,
    pub webgl_version: String,
    pub webgl_max_texture: String,
    pub webgl_ext_count: u64,
    pub webgl_params_hash: u64,
    pub iframe_ok: bool,
    pub iframe_hash: u64,
    pub iframe_note: String,
    pub iframe_ua: String,
    pub ky_leaks: Vec<String>,
    pub in_leaks: Vec<String>,
    pub globals_keys: u64,
    pub globals_own: u64,
    pub globals_suspicious: Vec<String>,
    pub doc_all_type: String,
    pub doc_all_truthy: bool,
    pub doc_all_eq_null: bool,
    pub perf_tag: String,
    pub perf_skew_ms: f64,
    pub worker_ok: bool,
    pub worker_note: String,
    pub worker_ua: String,
    pub margin_top: String,
    pub ua: String,
    pub platform: String,
    pub hwc: f64,
    pub tz: String,
    pub errors: Vec<String>,
}

fn s_of(v: &Value, k: &str) -> String {
    v.get(k)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

fn f_of(v: &Value, k: &str) -> f64 {
    v.get(k)
        .and_then(Value::as_f64)
        .or_else(|| {
            v.get(k)
                .and_then(Value::as_str)
                .and_then(|s| s.parse::<f64>().ok())
        })
        .unwrap_or(0.0)
}

fn u_of(v: &Value, k: &str) -> u64 {
    let f = f_of(v, k);
    if f <= 0.0 {
        0
    } else {
        f as u64
    }
}

fn b_of(v: &Value, k: &str) -> bool {
    v.get(k).and_then(Value::as_bool).unwrap_or(false)
}

fn list_of(v: &Value, k: &str) -> Vec<String> {
    v.get(k)
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .map(|x| {
                    x.as_str()
                        .map(str::to_string)
                        .unwrap_or_else(|| x.to_string())
                })
                .collect()
        })
        .unwrap_or_default()
}

fn nums_of(v: &Value, k: &str) -> Vec<u64> {
    v.get(k)
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .map(|x| x.as_f64().unwrap_or(0.0).max(0.0) as u64)
                .collect()
        })
        .unwrap_or_default()
}

impl FpSnapshot {
    /// Normalize one `Runtime.evaluate` payload (never fails: a missing field is
    /// a default, and the check that cares about it fails on the default).
    pub fn from_value(v: &Value) -> Self {
        let canvas = v.get("canvas").cloned().unwrap_or(Value::Null);
        let webgl = v.get("webgl").cloned().unwrap_or(Value::Null);
        let iframe = v.get("iframe").cloned().unwrap_or(Value::Null);
        let globals = v.get("globals").cloned().unwrap_or(Value::Null);
        let doc_all = v.get("docAll").cloned().unwrap_or(Value::Null);
        let perf = v.get("perf").cloned().unwrap_or(Value::Null);
        let worker = v.get("worker").cloned().unwrap_or(Value::Null);
        let css = v.get("css").cloned().unwrap_or(Value::Null);
        let meta = v.get("meta").cloned().unwrap_or(Value::Null);
        Self {
            canvas_steps: nums_of(&canvas, "steps"),
            canvas_hash: u_of(&canvas, "hash"),
            canvas_stable: b_of(&canvas, "stable"),
            webgl_supported: b_of(&webgl, "supported"),
            webgl_vendor: s_of(&webgl, "vendor"),
            webgl_renderer: s_of(&webgl, "renderer"),
            webgl_unmasked_renderer: s_of(&webgl, "unmaskedRenderer"),
            webgl_version: s_of(&webgl, "version"),
            webgl_max_texture: s_of(&webgl, "maxTexture"),
            webgl_ext_count: u_of(&webgl, "extCount"),
            webgl_params_hash: u_of(&webgl, "paramsHash"),
            iframe_ok: b_of(&iframe, "ok"),
            iframe_hash: u_of(&iframe, "hash"),
            iframe_note: s_of(&iframe, "note"),
            iframe_ua: s_of(&iframe, "ua"),
            ky_leaks: list_of(&globals, "ky"),
            in_leaks: list_of(&globals, "inLeaks"),
            globals_keys: u_of(&globals, "keys"),
            globals_own: u_of(&globals, "own"),
            globals_suspicious: list_of(&globals, "sus"),
            doc_all_type: s_of(&doc_all, "type"),
            doc_all_truthy: b_of(&doc_all, "truthy"),
            doc_all_eq_null: b_of(&doc_all, "eqNull"),
            perf_tag: s_of(&perf, "tag"),
            perf_skew_ms: f_of(&perf, "skewMs"),
            worker_ok: b_of(&worker, "ok"),
            worker_note: s_of(&worker, "note"),
            worker_ua: s_of(&worker, "ua"),
            margin_top: s_of(&css, "marginTop"),
            ua: s_of(&meta, "ua"),
            platform: s_of(&meta, "platform"),
            hwc: f_of(&meta, "hwc"),
            tz: s_of(&meta, "tz"),
            errors: list_of(v, "err"),
        }
    }

    /// The stable projection compared across worlds and engines. Volatile
    /// quantities (`performance.now`, the absolute `timeOrigin` skew) are
    /// deliberately absent.
    pub fn canonical(&self) -> Vec<(String, String)> {
        let mut out: Vec<(String, String)> = vec![
            ("canvas.hash".into(), self.canvas_hash.to_string()),
            ("canvas.steps".into(), format!("{:?}", self.canvas_steps)),
            ("canvas.stable".into(), self.canvas_stable.to_string()),
            ("webgl.supported".into(), self.webgl_supported.to_string()),
            ("webgl.vendor".into(), self.webgl_vendor.clone()),
            ("webgl.renderer".into(), self.webgl_renderer.clone()),
            (
                "webgl.unmaskedRenderer".into(),
                self.webgl_unmasked_renderer.clone(),
            ),
            ("webgl.version".into(), self.webgl_version.clone()),
            ("webgl.maxTexture".into(), self.webgl_max_texture.clone()),
            ("webgl.extCount".into(), self.webgl_ext_count.to_string()),
            (
                "webgl.paramsHash".into(),
                self.webgl_params_hash.to_string(),
            ),
            ("iframe.hash".into(), self.iframe_hash.to_string()),
            ("iframe.ok".into(), self.iframe_ok.to_string()),
            ("docAll.type".into(), self.doc_all_type.clone()),
            ("docAll.truthy".into(), self.doc_all_truthy.to_string()),
            ("docAll.eqNull".into(), self.doc_all_eq_null.to_string()),
            ("perf.tag".into(), self.perf_tag.clone()),
            ("css.marginTop".into(), self.margin_top.clone()),
            ("worker.ua".into(), self.worker_ua.clone()),
            ("nav.ua".into(), self.ua.clone()),
            ("nav.platform".into(), self.platform.clone()),
            ("nav.hwc".into(), self.hwc.to_string()),
            ("nav.tz".into(), self.tz.clone()),
            // `globals.keys` / `globals.own` are deliberately NOT part of the
            // canonical projection: the number of intrinsics differs between
            // backends, and a different key count with zero `__ky*` leaks is not
            // a fingerprint drift.
        ];
        out.sort();
        out
    }

    /// Field-level differences between two worlds (`[]` = identical).
    pub fn canonical_diff(&self, other: &Self) -> Vec<String> {
        let a = self.canonical();
        let b = other.canonical();
        let mut diffs = Vec::new();
        for ((ka, va), (kb, vb)) in a.iter().zip(b.iter()) {
            if ka != kb || va != vb {
                diffs.push(format!("{}={} vs {}", ka, va, vb));
            }
        }
        diffs
    }
}

// ===========================================================================
// Arms
// ===========================================================================

/// One `(engine, persona)` arm: N worlds of the same probe page.
#[derive(Debug, Clone)]
pub struct FpArm {
    pub persona: String,
    pub engine: String,
    pub worlds: Vec<FpSnapshot>,
    pub world_ms: Vec<f64>,
    pub error: Option<String>,
}

impl FpArm {
    pub fn label(&self) -> String {
        format!("{}/{}", self.engine, persona_short(&self.persona))
    }

    /// The world every per-arm check reads (world 0).
    pub fn first(&self) -> Option<&FpSnapshot> {
        self.worlds.first()
    }

    pub fn usable(&self) -> bool {
        self.error.is_none() && !self.worlds.is_empty()
    }
}

/// `chrome131-win11` → `win11` (table width).
pub fn persona_short(persona: &str) -> String {
    persona
        .strip_prefix("chrome131-")
        .unwrap_or(persona)
        .to_string()
}

// ===========================================================================
// Report
// ===========================================================================

#[derive(Debug, Clone)]
pub struct FpGateReport {
    pub personas: Vec<String>,
    pub engines: Vec<String>,
    pub worlds: usize,
    pub arms: Vec<FpArm>,
    pub checks: Vec<Check>,
}

impl FpGateReport {
    pub fn pass(&self) -> bool {
        !self.checks.is_empty() && self.checks.iter().all(|c| c.pass)
    }

    pub fn failures(&self) -> Vec<String> {
        self.checks
            .iter()
            .filter(|c| !c.pass)
            .map(|c| format!("fingerprint {}: {}", c.name, c.detail))
            .collect()
    }
}

fn chk(name: &str, pass: bool, detail: String) -> Check {
    Check {
        name: name.to_string(),
        pass,
        detail,
    }
}

fn join_names(names: &[String]) -> String {
    if names.is_empty() {
        "none".to_string()
    } else {
        names.join(",")
    }
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let t: String = s.chars().take(max.saturating_sub(1)).collect();
        format!("{}…", t)
    }
}

/// Evaluate every fingerprint check over the collected arms. Pure (no I/O) so
/// the W752A/W757A regressions can be replayed in unit tests.
pub fn build_fp_report(
    personas: Vec<String>,
    engines: Vec<String>,
    worlds: usize,
    arms: Vec<FpArm>,
) -> FpGateReport {
    let mut checks: Vec<Check> = Vec::new();
    let live: Vec<&FpArm> = arms.iter().filter(|a| a.usable()).collect();

    // ---- 1. every arm produced a payload -------------------------------
    let broken: Vec<String> = arms
        .iter()
        .filter(|a| !a.usable())
        .map(|a| {
            format!(
                "{}: {}",
                a.label(),
                a.error
                    .clone()
                    .unwrap_or_else(|| "no world payload".to_string())
            )
        })
        .collect();
    checks.push(chk(
        "arms",
        broken.is_empty() && !arms.is_empty(),
        format!(
            "{}/{} arms probed{}",
            live.len(),
            arms.len(),
            if broken.is_empty() {
                String::new()
            } else {
                format!(" — {}", truncate(&broken.join("; "), 160))
            }
        ),
    ));

    // ---- 2. WebGL present ----------------------------------------------
    let no_gl: Vec<String> = live
        .iter()
        .filter(|a| a.worlds.iter().any(|w| !w.webgl_supported))
        .map(|a| a.label())
        .collect();
    checks.push(chk(
        "webgl-present",
        no_gl.is_empty() && !live.is_empty(),
        format!(
            "{} arm(s) expose a WebGL context{}",
            live.len(),
            if no_gl.is_empty() {
                String::new()
            } else {
                format!(" — missing on {}", join_names(&no_gl))
            }
        ),
    ));

    // ---- 3. canvas stability across the GL init sequence (W752A #2) ----
    let mut flip: Vec<String> = Vec::new();
    for a in &live {
        for (wi, w) in a.worlds.iter().enumerate() {
            if !w.canvas_stable || w.canvas_steps.len() < 5 {
                flip.push(format!(
                    "{}[w{}] {} steps {:?}",
                    a.label(),
                    wi + 1,
                    w.canvas_steps.len(),
                    w.canvas_steps
                        .iter()
                        .map(|h| h.to_string())
                        .collect::<Vec<_>>()
                        .join("/")
                ));
            }
        }
    }
    checks.push(chk(
        "canvas-step-stability",
        flip.is_empty() && !live.is_empty(),
        if flip.is_empty() {
            format!(
                "{}/{} worlds identical from getContext through drawArrays",
                live.iter().map(|a| a.worlds.len()).sum::<usize>(),
                live.iter().map(|a| a.worlds.len()).sum::<usize>()
            )
        } else {
            format!("flip: {}", truncate(&flip.join("; "), 200))
        },
    ));

    // ---- 4. top == iframe ----------------------------------------------
    let mut iframe_bad: Vec<String> = Vec::new();
    for a in &live {
        for w in &a.worlds {
            if !w.iframe_ok || w.iframe_hash != w.canvas_hash {
                iframe_bad.push(format!(
                    "{}: top {} vs iframe {} ({})",
                    a.label(),
                    w.canvas_hash,
                    w.iframe_hash,
                    if w.iframe_note.is_empty() {
                        "no note"
                    } else {
                        w.iframe_note.as_str()
                    }
                ));
            }
        }
    }
    checks.push(chk(
        "canvas-iframe-parity",
        iframe_bad.is_empty() && !live.is_empty(),
        if iframe_bad.is_empty() {
            "top == same-origin child realm on every world".to_string()
        } else {
            format!("mismatch: {}", truncate(&iframe_bad.join("; "), 200))
        },
    ));

    // ---- 5. world-2 identical (determinism) ----------------------------
    let mut w2_bad: Vec<String> = Vec::new();
    for a in &live {
        if a.worlds.len() < 2 {
            continue;
        }
        let diffs = a.worlds[0].canonical_diff(&a.worlds[1]);
        if !diffs.is_empty() {
            w2_bad.push(format!(
                "{}: {}",
                a.label(),
                truncate(&diffs.join(","), 120)
            ));
        }
    }
    checks.push(chk(
        "canvas-world2",
        w2_bad.is_empty() && !live.is_empty(),
        if w2_bad.is_empty() {
            format!(
                "{} arm(s) byte-stable across {} worlds",
                live.len(),
                worlds.max(1)
            )
        } else {
            format!("diff: {}", truncate(&w2_bad.join("; "), 200))
        },
    ));

    // ---- 6. QJS == JSC -------------------------------------------------
    let mut engine_bad: Vec<String> = Vec::new();
    let mut engine_pairs = 0usize;
    for persona in &personas {
        let arms_p: Vec<&FpArm> = live
            .iter()
            .filter(|a| &a.persona == persona)
            .copied()
            .collect();
        if arms_p.len() < 2 {
            continue;
        }
        engine_pairs += 1;
        let (base_engine, base) = (arms_p[0].engine.clone(), arms_p[0].worlds[0].clone());
        for other in arms_p.iter().skip(1) {
            let o = &other.worlds[0];
            if o.canvas_hash != base.canvas_hash {
                engine_bad.push(format!(
                    "{} canvas {}({}) vs {}({})",
                    persona_short(persona),
                    base_engine,
                    base.canvas_hash,
                    other.engine,
                    o.canvas_hash
                ));
            }
            if o.webgl_params_hash != base.webgl_params_hash {
                engine_bad.push(format!(
                    "{} webgl {}({}) vs {}({})",
                    persona_short(persona),
                    base_engine,
                    truncate(&base.webgl_unmasked_renderer, 28),
                    other.engine,
                    truncate(&o.webgl_unmasked_renderer, 28)
                ));
            }
        }
    }
    checks.push(chk(
        "engine-parity",
        engine_bad.is_empty() && engine_pairs > 0,
        if engine_pairs == 0 {
            "no persona was measured on two backends — parity unproven".to_string()
        } else if engine_bad.is_empty() {
            format!(
                "{} persona(s): QJS == JSC (canvas + WebGL identity)",
                engine_pairs
            )
        } else {
            format!("diff: {}", truncate(&engine_bad.join("; "), 200))
        },
    ));

    // ---- 7. per-persona distinct (canvas + WebGL) ----------------------
    let mut dup_canvas: Vec<String> = Vec::new();
    let mut dup_gl: Vec<String> = Vec::new();
    for engine in &engines {
        let mut by_hash: Vec<(u64, String)> = Vec::new();
        let mut by_gl: Vec<(u64, String)> = Vec::new();
        for a in live.iter().filter(|a| &a.engine == engine) {
            let w = &a.worlds[0];
            if let Some((_, other)) = by_hash.iter().find(|(h, _)| *h == w.canvas_hash) {
                dup_canvas.push(format!(
                    "{} {} == {}",
                    engine,
                    persona_short(&a.persona),
                    other
                ));
            } else {
                by_hash.push((w.canvas_hash, persona_short(&a.persona)));
            }
            if w.webgl_supported {
                if let Some((_, other)) = by_gl.iter().find(|(h, _)| *h == w.webgl_params_hash) {
                    dup_gl.push(format!(
                        "{} {} == {}",
                        engine,
                        persona_short(&a.persona),
                        other
                    ));
                } else {
                    by_gl.push((w.webgl_params_hash, persona_short(&a.persona)));
                }
            }
        }
    }
    checks.push(chk(
        "persona-distinct",
        dup_canvas.is_empty() && dup_gl.is_empty() && !live.is_empty(),
        if dup_canvas.is_empty() && dup_gl.is_empty() {
            format!(
                "{}/{} personas have distinct canvas hashes and WebGL identities",
                personas.len(),
                personas.len()
            )
        } else {
            format!(
                "collisions: {}{}",
                truncate(&dup_canvas.join("; "), 120),
                if dup_gl.is_empty() {
                    String::new()
                } else {
                    format!(" | webgl {}", truncate(&dup_gl.join("; "), 120))
                }
            )
        },
    ));

    // ---- 8. stable within a persona ------------------------------------
    let mut unstable: Vec<String> = Vec::new();
    for persona in &personas {
        let arms_p: Vec<&FpArm> = live
            .iter()
            .filter(|a| &a.persona == persona)
            .copied()
            .collect();
        if arms_p.is_empty() {
            unstable.push(format!("{} not measured", persona_short(persona)));
            continue;
        }
        let reference = arms_p[0].worlds.clone();
        for a in &arms_p {
            for (wi, w) in a.worlds.iter().enumerate() {
                let diffs = w.canonical_diff(&reference[0]);
                if !diffs.is_empty() {
                    unstable.push(format!(
                        "{}[{} w{}]: {}",
                        persona_short(persona),
                        a.engine,
                        wi + 1,
                        truncate(&diffs.join(","), 100)
                    ));
                }
            }
        }
    }
    checks.push(chk(
        "persona-stable",
        unstable.is_empty(),
        if unstable.is_empty() {
            format!(
                "{} persona(s) identical within the persona across worlds and backends",
                personas.len()
            )
        } else {
            format!("drift: {}", truncate(&unstable.join("; "), 200))
        },
    ));

    // ---- 9. `__ky*` globals leak (W752A #1) ----------------------------
    let mut leaks: Vec<String> = Vec::new();
    for a in &live {
        for w in &a.worlds {
            if !w.ky_leaks.is_empty() {
                leaks.push(format!("{}: keys {}", a.label(), join_names(&w.ky_leaks)));
            }
            if !w.in_leaks.is_empty() {
                leaks.push(format!("{}: in {}", a.label(), join_names(&w.in_leaks)));
            }
            if w.globals_keys == 0 {
                leaks.push(format!("{}: empty window key list", a.label()));
            }
        }
    }
    checks.push(chk(
        "globals-no-leak",
        leaks.is_empty() && !live.is_empty(),
        if leaks.is_empty() {
            let sus: usize = live
                .iter()
                .map(|a| a.worlds[0].globals_suspicious.len())
                .sum();
            format!(
                "0 __ky* names via keys/getOwnPropertyNames/in ({} other suspicious name(s) reported)",
                sus
            )
        } else {
            format!("leak: {}", truncate(&leaks.join("; "), 220))
        },
    ));

    // ---- 10. document.all trio (W752A #5) ------------------------------
    let mut doc_all_bad: Vec<String> = Vec::new();
    for a in &live {
        for w in &a.worlds {
            if !(w.doc_all_type == "undefined" && !w.doc_all_truthy && w.doc_all_eq_null) {
                doc_all_bad.push(format!(
                    "{}: typeof={} truthy={} ==null={}",
                    a.label(),
                    if w.doc_all_type.is_empty() {
                        "?"
                    } else {
                        w.doc_all_type.as_str()
                    },
                    w.doc_all_truthy,
                    w.doc_all_eq_null
                ));
            }
        }
    }
    checks.push(chk(
        "document-all",
        doc_all_bad.is_empty() && !live.is_empty(),
        if doc_all_bad.is_empty() {
            "typeof undefined · falsy · == null on every world".to_string()
        } else {
            format!("tell: {}", truncate(&doc_all_bad.join("; "), 200))
        },
    ));

    // ---- 11. [object Performance] --------------------------------------
    let mut perf_bad: Vec<String> = Vec::new();
    for a in &live {
        for w in &a.worlds {
            if w.perf_tag != "[object Performance]" {
                perf_bad.push(format!("{}: {}", a.label(), truncate(&w.perf_tag, 40)));
            }
        }
    }
    checks.push(chk(
        "performance-tostring",
        perf_bad.is_empty() && !live.is_empty(),
        if perf_bad.is_empty() {
            "[object Performance] on every world".to_string()
        } else {
            format!("tag: {}", truncate(&perf_bad.join("; "), 200))
        },
    ));

    // ---- 12. performance.timeOrigin sanity (W752A #4) ------------------
    let mut origin_bad: Vec<String> = Vec::new();
    for a in &live {
        for w in &a.worlds {
            if !(w.perf_skew_ms.abs() < TIME_ORIGIN_TOLERANCE_MS) {
                origin_bad.push(format!(
                    "{}: |Date.now()-(origin+now)| = {:.0} ms",
                    a.label(),
                    w.perf_skew_ms
                ));
            }
        }
    }
    checks.push(chk(
        "time-origin",
        origin_bad.is_empty() && !live.is_empty(),
        if origin_bad.is_empty() {
            format!("skew < {:.0} ms on every world", TIME_ORIGIN_TOLERANCE_MS)
        } else {
            format!("skew: {}", truncate(&origin_bad.join("; "), 200))
        },
    ));

    // ---- 13. Worker round trip (W752A #6) ------------------------------
    let mut worker_bad: Vec<String> = Vec::new();
    for a in &live {
        for w in &a.worlds {
            if !w.worker_ok || w.worker_ua.is_empty() {
                worker_bad.push(format!(
                    "{}: {}",
                    a.label(),
                    if w.worker_note.is_empty() {
                        "no reply"
                    } else {
                        w.worker_note.as_str()
                    }
                ));
            }
        }
    }
    checks.push(chk(
        "worker-roundtrip",
        worker_bad.is_empty() && !live.is_empty(),
        if worker_bad.is_empty() {
            "dedicated worker replied on every world".to_string()
        } else {
            format!("dead: {}", truncate(&worker_bad.join("; "), 200))
        },
    ));

    // ---- 14. UA stylesheet body margin (W752A #12) ---------------------
    let mut css_bad: Vec<String> = Vec::new();
    for a in &live {
        for w in &a.worlds {
            if w.margin_top != "8px" {
                css_bad.push(format!("{}: {}", a.label(), truncate(&w.margin_top, 24)));
            }
        }
    }
    checks.push(chk(
        "computed-style-margin",
        css_bad.is_empty() && !live.is_empty(),
        if css_bad.is_empty() {
            "getComputedStyle(document.body).marginTop == 8px".to_string()
        } else {
            format!("value: {}", truncate(&css_bad.join("; "), 200))
        },
    ));

    FpGateReport {
        personas,
        engines,
        worlds,
        arms,
        checks,
    }
}

// ===========================================================================
// Runner
// ===========================================================================

/// Navigate a fresh target and evaluate `expr`, returning the `returnByValue`
/// payload plus the wall time of the evaluate round trip.
async fn probe_once(cdp: &mut CdpClient, url: &str, expr: &str) -> Result<(Value, f64)> {
    let target: String = cdp
        .call("Target.createTarget", json!({ "url": "about:blank" }), None)
        .await?
        .get("targetId")
        .and_then(|v| v.as_str())
        .context("Target.createTarget returned no targetId")?
        .to_string();
    let session: String = cdp
        .call(
            "Target.attachToTarget",
            json!({ "targetId": target.clone(), "flatten": true }),
            None,
        )
        .await?
        .get("sessionId")
        .and_then(|v| v.as_str())
        .context("Target.attachToTarget returned no sessionId")?
        .to_string();
    for method in ["Runtime.enable", "Page.enable"] {
        let _ = cdp.call(method, json!({}), Some(&session)).await;
    }
    let nav = cdp
        .call("Page.navigate", json!({ "url": url }), Some(&session))
        .await?;
    if let Some(err) = nav.get("errorText") {
        let _ = cdp
            .call("Target.closeTarget", json!({ "targetId": target }), None)
            .await;
        anyhow::bail!("Page.navigate failed: {}", err);
    }
    let mut complete = false;
    for _ in 0..200 {
        if let Ok(v) = cdp
            .call(
                "Runtime.evaluate",
                json!({ "expression": "String(document.readyState)", "returnByValue": true }),
                Some(&session),
            )
            .await
        {
            let state = v
                .get("result")
                .and_then(|r| r.get("value"))
                .and_then(|x| x.as_str())
                .unwrap_or("");
            if state == "complete" {
                complete = true;
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    if !complete {
        let _ = cdp
            .call("Target.closeTarget", json!({ "targetId": target }), None)
            .await;
        anyhow::bail!("page {} never reached readyState=complete", url);
    }
    let t0 = Instant::now();
    let resp = cdp
        .call(
            "Runtime.evaluate",
            json!({
                "expression": expr,
                "awaitPromise": true,
                "returnByValue": true
            }),
            Some(&session),
        )
        .await;
    let ms = t0.elapsed().as_secs_f64() * 1000.0;
    let _ = cdp
        .call("Target.closeTarget", json!({ "targetId": target }), None)
        .await;
    let resp = resp?;
    if let Some(ex) = resp.get("exceptionDetails") {
        anyhow::bail!("probe threw: {}", ex);
    }
    let value = resp
        .get("result")
        .and_then(|r| r.get("value"))
        .cloned()
        .context("probe returned no value (returnByValue)")?;
    Ok((value, ms))
}

/// Probe one `(engine, persona)` arm: spawn the engine, load the probe page in
/// `worlds` independent targets, kill the engine.
async fn run_arm(
    cfg: &FpGateConfig,
    bin: &str,
    port: u16,
    persona: &str,
    engine: &str,
    server: &ProbeServer,
) -> FpArm {
    let mut arm = FpArm {
        persona: persona.to_string(),
        engine: engine.to_string(),
        worlds: Vec::new(),
        world_ms: Vec::new(),
        error: None,
    };
    let args = [
        "--profile",
        persona,
        "--js-backend",
        engine,
        "--log-level",
        "warn",
    ];
    let mut proc = match EngineProcess::spawn_with_env(bin, port, &args, &[], FP_UNSET_ENVS) {
        Ok(p) => p,
        Err(e) => {
            arm.error = Some(format!("spawn failed: {:#}", e));
            return arm;
        }
    };
    let mut cdp = match CdpClient::connect(&proc.ws_url).await {
        Ok(c) => c,
        Err(e) => {
            arm.error = Some(format!("connect failed: {:#}", e));
            proc.kill();
            return arm;
        }
    };
    cdp.set_timeouts(Duration::from_secs(20), Duration::from_secs(45));
    let url = server.url("/probe.html");
    for w in 0..cfg.worlds.max(1) {
        match probe_once(&mut cdp, &url, "fpGateProbe()").await {
            Ok((value, ms)) => {
                arm.worlds.push(FpSnapshot::from_value(&value));
                arm.world_ms.push(ms);
                if !cfg.quiet {
                    println!(
                        "[verify] fingerprint {} world {}: {:.0} ms",
                        arm.label(),
                        w + 1,
                        ms
                    );
                }
            }
            Err(e) => {
                arm.error = Some(format!("world {}: {:#}", w + 1, e));
                break;
            }
        }
    }
    proc.kill();
    arm
}

/// Run the whole fingerprint gate (every engine × persona arm).
pub async fn run_fp_gate(
    cfg: FpGateConfig,
    bin: &str,
    port: u16,
    server: &ProbeServer,
) -> Result<FpGateReport> {
    let mut arms: Vec<FpArm> = Vec::new();
    for engine in &cfg.engines {
        for persona in &cfg.personas {
            if !cfg.quiet {
                println!("[verify] fingerprint arm {}/{}", engine, persona);
            }
            let arm = run_arm(&cfg, bin, port, persona, engine, server).await;
            if let Some(e) = &arm.error {
                eprintln!("[verify] fingerprint {}/{}: {}", engine, persona, e);
            }
            arms.push(arm);
        }
    }
    Ok(build_fp_report(
        cfg.personas.clone(),
        cfg.engines.clone(),
        cfg.worlds,
        arms,
    ))
}

// ===========================================================================
// Rendering
// ===========================================================================

/// The `[2] FINGERPRINT GATE` table section.
pub fn render_fp_section(rep: &FpGateReport) -> String {
    let mut out = String::new();
    out.push_str("\n[2] FINGERPRINT GATE (engine-only: canvas/WebGL/realm/leak contract)\n");
    out.push_str(&format!(
        "    personas {} · engines {} · {} world(s) each\n",
        rep.personas
            .iter()
            .map(|p| persona_short(p))
            .collect::<Vec<_>>()
            .join(","),
        rep.engines.join(","),
        rep.worlds
    ));
    out.push_str(
        "    arm               canvas      stable  iframe  webgl(unmasked)                    worker  margin\n",
    );
    for a in &rep.arms {
        match a.first() {
            Some(w) => out.push_str(&format!(
                "    {:<17} {:<11} {:<7} {:<7} {:<32} {:<7} {}\n",
                a.label(),
                w.canvas_hash,
                if w.canvas_stable { "yes" } else { "FLIP" },
                if w.iframe_hash == w.canvas_hash {
                    "same"
                } else {
                    "DIFF"
                },
                truncate(
                    if w.webgl_unmasked_renderer.is_empty() {
                        &w.webgl_renderer
                    } else {
                        &w.webgl_unmasked_renderer
                    },
                    32
                ),
                if w.worker_ok { "ok" } else { "DEAD" },
                truncate(&w.margin_top, 8)
            )),
            None => out.push_str(&format!(
                "    {:<17} {}\n",
                a.label(),
                truncate(a.error.as_deref().unwrap_or("no payload"), 90)
            )),
        }
    }
    out.push_str(&format!(
        "\n    eval ms (med): {}\n",
        rep.arms
            .iter()
            .map(|a| format!("{}={:.0}", a.label(), median_f64(&a.world_ms)))
            .collect::<Vec<_>>()
            .join(" · ")
    ));
    out.push_str("\n    check                    result  detail\n");
    for c in &rep.checks {
        out.push_str(&format!(
            "    {:<24} {:<7} {}\n",
            c.name,
            if c.pass { "PASS" } else { "FAIL" },
            truncate(&c.detail, 132)
        ));
    }
    out
}

/// Machine form of the gate (embedded under `fingerprint` in the verify JSON).
pub fn fp_json(rep: &FpGateReport) -> Value {
    let arms: Vec<Value> = rep
        .arms
        .iter()
        .map(|a| {
            let worlds: Vec<Value> = a
                .worlds
                .iter()
                .map(|w| {
                    json!({
                        "canvas_hash": w.canvas_hash,
                        "canvas_steps": w.canvas_steps,
                        "canvas_stable": w.canvas_stable,
                        "webgl": {
                            "supported": w.webgl_supported,
                            "vendor": w.webgl_vendor,
                            "renderer": w.webgl_renderer,
                            "unmasked_renderer": w.webgl_unmasked_renderer,
                            "version": w.webgl_version,
                            "max_texture": w.webgl_max_texture,
                            "ext_count": w.webgl_ext_count,
                            "params_hash": w.webgl_params_hash,
                        },
                        "iframe": {
                            "ok": w.iframe_ok,
                            "hash": w.iframe_hash,
                            "note": w.iframe_note,
                            "ua": w.iframe_ua,
                        },
                        "globals": {
                            "keys": w.globals_keys,
                            "own": w.globals_own,
                            "ky_leaks": w.ky_leaks,
                            "in_leaks": w.in_leaks,
                            "suspicious": w.globals_suspicious,
                        },
                        "document_all": {
                            "type": w.doc_all_type,
                            "truthy": w.doc_all_truthy,
                            "eq_null": w.doc_all_eq_null,
                        },
                        "performance": { "tag": w.perf_tag, "skew_ms": w.perf_skew_ms },
                        "worker": { "ok": w.worker_ok, "note": w.worker_note, "ua": w.worker_ua },
                        "css": { "margin_top": w.margin_top },
                        "meta": {
                            "ua": w.ua, "platform": w.platform,
                            "hardware_concurrency": w.hwc, "timezone": w.tz,
                        },
                        "errors": w.errors,
                    })
                })
                .collect();
            json!({
                "persona": a.persona,
                "engine": a.engine,
                "world_ms": a.world_ms,
                "error": a.error,
                "worlds": worlds,
            })
        })
        .collect();
    let checks: Vec<Value> = rep
        .checks
        .iter()
        .map(|c| json!({ "name": c.name, "pass": c.pass, "detail": c.detail }))
        .collect();
    json!({
        "wave": FP_WAVE,
        "personas": rep.personas,
        "engines": rep.engines,
        "worlds": rep.worlds,
        "arms": arms,
        "checks": checks,
        "pass": rep.pass(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snap(hash: u64, stable: bool) -> FpSnapshot {
        FpSnapshot {
            canvas_steps: vec![hash; 8],
            canvas_hash: hash,
            canvas_stable: stable,
            webgl_supported: true,
            webgl_vendor: "Google Inc. (NVIDIA)".into(),
            webgl_renderer: format!("ANGLE ({})", hash),
            webgl_unmasked_renderer: format!("ANGLE ({})", hash),
            webgl_version: "WebGL 1.0".into(),
            webgl_max_texture: "16384".into(),
            webgl_ext_count: 34,
            webgl_params_hash: hash,
            iframe_ok: true,
            iframe_hash: hash,
            iframe_note: "loaded".into(),
            iframe_ua: "Mozilla/5.0 Chrome/131".into(),
            ky_leaks: vec![],
            in_leaks: vec![],
            globals_keys: 128,
            globals_own: 940,
            globals_suspicious: vec![],
            doc_all_type: "undefined".into(),
            doc_all_truthy: false,
            doc_all_eq_null: true,
            perf_tag: "[object Performance]".into(),
            perf_skew_ms: 0.7,
            worker_ok: true,
            worker_note: "w763a".into(),
            worker_ua: "Mozilla/5.0 Chrome/131".into(),
            margin_top: "8px".into(),
            ua: "Mozilla/5.0 Chrome/131".into(),
            platform: "Win32".into(),
            hwc: 8.0,
            tz: "America/Los_Angeles".into(),
            errors: vec![],
        }
    }

    fn arm(engine: &str, persona: &str, hashes: &[u64]) -> FpArm {
        FpArm {
            persona: persona.to_string(),
            engine: engine.to_string(),
            worlds: hashes
                .iter()
                .map(|h| FpSnapshot {
                    webgl_renderer: format!("ANGLE ({})", h),
                    webgl_unmasked_renderer: format!("ANGLE ({})", h),
                    webgl_params_hash: *h,
                    ..snap(*h, true)
                })
                .collect(),
            world_ms: hashes.iter().map(|_| 12.0).collect(),
            error: None,
        }
    }

    fn healthy_arms() -> Vec<FpArm> {
        vec![
            arm("quickjs", "chrome131-win11", &[111, 111]),
            arm("jsc", "chrome131-win11", &[111, 111]),
            arm("quickjs", "chrome131-linux", &[222, 222]),
            arm("jsc", "chrome131-linux", &[222, 222]),
        ]
    }

    fn personas() -> Vec<String> {
        vec!["chrome131-win11".into(), "chrome131-linux".into()]
    }

    fn engines() -> Vec<String> {
        vec!["quickjs".into(), "jsc".into()]
    }

    fn report(arms: Vec<FpArm>) -> FpGateReport {
        build_fp_report(personas(), engines(), 2, arms)
    }

    fn status(rep: &FpGateReport, name: &str) -> bool {
        rep.checks
            .iter()
            .find(|c| c.name == name)
            .unwrap_or_else(|| {
                panic!(
                    "no check {} in {:?}",
                    name,
                    rep.checks.iter().map(|c| &c.name).collect::<Vec<_>>()
                )
            })
            .pass
    }

    #[test]
    fn healthy_arms_pass_every_check() {
        let rep = report(healthy_arms());
        assert!(rep.pass(), "failed: {:?}", rep.failures());
        assert_eq!(rep.checks.len(), 14);
    }

    #[test]
    fn canvas_flip_is_caught_the_w752a_way() {
        // W752A: hash 662048736 → 4015139259 on the first getParameter.
        let mut arms = healthy_arms();
        let flipped = &mut arms[0].worlds[0];
        flipped.canvas_steps = vec![
            662048736, 662048736, 4015139259, 4015139259, 4015139259, 4015139259, 4015139259,
            4015139259,
        ];
        flipped.canvas_hash = 662048736;
        flipped.canvas_stable = false;
        flipped.iframe_hash = 662048736;
        let rep = report(arms);
        assert!(!rep.pass());
        assert!(!status(&rep, "canvas-step-stability"));
        assert!(rep
            .failures()
            .iter()
            .any(|f| f.contains("canvas-step-stability")));
    }

    #[test]
    fn iframe_realm_mismatch_is_caught() {
        let mut arms = healthy_arms();
        arms[0].worlds[0].iframe_hash = 999;
        let rep = report(arms);
        assert!(!status(&rep, "canvas-iframe-parity"));
    }

    #[test]
    fn world2_drift_is_caught() {
        let mut arms = healthy_arms();
        arms[0].worlds[1] = snap(424242, true);
        let rep = report(arms);
        assert!(!status(&rep, "canvas-world2"));
        assert!(!status(&rep, "persona-stable"));
    }

    #[test]
    fn engine_mismatch_is_caught() {
        let mut arms = healthy_arms();
        arms[1].worlds[0].canvas_hash = 777;
        arms[1].worlds[1].canvas_hash = 777;
        let rep = report(arms);
        assert!(!status(&rep, "engine-parity"));
    }

    #[test]
    fn persona_blind_canvas_is_caught() {
        // The W752A tell: every persona shared 662048736.
        let arms = vec![
            arm("quickjs", "chrome131-win11", &[662048736, 662048736]),
            arm("jsc", "chrome131-win11", &[662048736, 662048736]),
            arm("quickjs", "chrome131-linux", &[662048736, 662048736]),
            arm("jsc", "chrome131-linux", &[662048736, 662048736]),
        ];
        let rep = report(arms);
        assert!(!status(&rep, "persona-distinct"));
    }

    #[test]
    fn ky_global_leaks_are_caught() {
        let mut arms = healthy_arms();
        arms[2].worlds[0].ky_leaks = vec!["__kyScriptMark".into(), "__kyI".into()];
        let rep = report(arms);
        assert!(!status(&rep, "globals-no-leak"));
        assert!(rep.failures().iter().any(|f| f.contains("__kyScriptMark")));

        let mut arms = healthy_arms();
        arms[0].worlds[0].in_leaks = vec!["__kyvelix_hit_test".into()];
        assert!(!status(&report(arms), "globals-no-leak"));
    }

    #[test]
    fn document_all_trio_failures_are_caught() {
        for (ty, truthy, eq_null) in [
            ("object", true, false),
            ("undefined", true, false),
            ("undefined", false, false),
        ] {
            let mut arms = healthy_arms();
            arms[0].worlds[0].doc_all_type = ty.into();
            arms[0].worlds[0].doc_all_truthy = truthy;
            arms[0].worlds[0].doc_all_eq_null = eq_null;
            assert!(
                !status(&report(arms), "document-all"),
                "{} {} {}",
                ty,
                truthy,
                eq_null
            );
        }
    }

    #[test]
    fn performance_tag_is_gated() {
        let mut arms = healthy_arms();
        arms[1].worlds[1].perf_tag = "[object Object]".into();
        assert!(!status(&report(arms), "performance-tostring"));
    }

    #[test]
    fn time_origin_tolerance_is_exact() {
        let mut arms = healthy_arms();
        arms[0].worlds[0].perf_skew_ms = 999.0;
        assert!(status(&report(arms), "time-origin"));
        // W752A measured 1,797,475,652,170 ms on the QJS lane.
        let mut arms = healthy_arms();
        arms[0].worlds[0].perf_skew_ms = 1_797_475_652_170.0;
        arms[0].worlds[1].perf_skew_ms = 1_797_475_652_170.0;
        let rep = report(arms);
        assert!(!status(&rep, "time-origin"));
        assert!(rep.failures().iter().any(|f| f.contains("1797475652170")));
    }

    #[test]
    fn worker_and_css_are_gated() {
        let mut arms = healthy_arms();
        arms[0].worlds[0].worker_ok = false;
        arms[0].worlds[0].worker_note = "worker-timeout".into();
        assert!(!status(&report(arms), "worker-roundtrip"));

        let mut arms = healthy_arms();
        arms[3].worlds[0].margin_top = "0px".into();
        assert!(!status(&report(arms), "computed-style-margin"));
    }

    #[test]
    fn missing_arm_fails_the_gate() {
        let mut arms = healthy_arms();
        arms.pop();
        let rep = report(arms);
        assert!(!status(&rep, "arms"));
        assert!(!status(&rep, "engine-parity"));
    }

    #[test]
    fn spawn_error_is_reported_not_panicked() {
        let arms = vec![FpArm {
            persona: "chrome131-win11".into(),
            engine: "quickjs".into(),
            worlds: Vec::new(),
            world_ms: Vec::new(),
            error: Some("spawn failed: port busy".into()),
        }];
        let rep = build_fp_report(personas(), engines(), 2, arms);
        assert!(!rep.pass());
        assert!(rep.failures().iter().any(|f| f.contains("port busy")));
    }

    #[test]
    fn snapshot_normalizes_the_probe_payload() {
        let v = json!({
            "ok": true,
            "err": [],
            "canvas": { "steps": [1, 2, 3], "hash": 1, "stable": false },
            "webgl": {
                "supported": true, "vendor": "v", "renderer": "r",
                "unmaskedRenderer": "u", "version": "1.0", "maxTexture": "16384",
                "extCount": 3, "paramsHash": 42
            },
            "iframe": { "ok": true, "hash": 1, "note": "loaded", "ua": "ua" },
            "globals": {
                "keys": 10, "own": 20, "ky": ["__kyI"], "inLeaks": [], "sus": []
            },
            "docAll": { "type": "undefined", "truthy": false, "eqNull": true },
            "perf": { "tag": "[object Performance]", "skewMs": 3.5 },
            "worker": { "ok": true, "note": "w763a", "ua": "ua" },
            "css": { "marginTop": "8px" },
            "meta": { "ua": "ua", "platform": "Win32", "hwc": 8, "tz": "UTC" }
        });
        let s = FpSnapshot::from_value(&v);
        assert_eq!(s.canvas_steps, vec![1, 2, 3]);
        assert!(!s.canvas_stable);
        assert_eq!(s.webgl_params_hash, 42);
        assert_eq!(s.ky_leaks, vec!["__kyI".to_string()]);
        assert_eq!(s.margin_top, "8px");
        assert_eq!(s.hwc, 8.0);
    }

    #[test]
    fn canonical_diff_is_order_independent_and_complete() {
        let a = snap(5, true);
        let mut b = a.clone();
        assert!(a.canonical_diff(&b).is_empty());
        b.hwc = 4.0;
        let diffs = a.canonical_diff(&b);
        assert_eq!(diffs.len(), 1);
        assert!(diffs[0].contains("nav.hwc"));
    }

    #[test]
    fn persona_short_strips_the_chrome_prefix() {
        assert_eq!(persona_short("chrome131-win11"), "win11");
        assert_eq!(persona_short("firefox-linux"), "firefox-linux");
    }
}
