//! KYVELIX-WKA108 — the sliced eval must fire on the **full cdp lane**, not just
//! on a bare `&Context`.
//!
//! WKA55 landed `jsrt::slice`; WKA64 fixed the *borrowed-facade* hole (page
//! scripts reach the engine through the `__kyvelix_eval_script` host fn, which
//! re-enters with `Context { inner: None }`). Neither was enough for the real
//! page: `probes == 0` still. This harness reproduces the lane cdp actually
//! drives and finds the two remaining jsrt defects:
//!
//! 1. **the cadence restarted at every script boundary.** `arm_slice` (and
//!    `run_jobs_sliced`) called `SliceControl::reset()` on every OUTERMOST
//!    sliced eval, so on a lane of many short scripts the probe clock never
//!    reached one interval and the native probe was never called. Fixed: the
//!    cadence is lane-scoped (`SliceControl::begin_lane`).
//! 2. **the slice ceiling could outlive the caller's hard bound.** `arm_slice`
//!    armed its ceiling with plain `arm_deadline`, REPLACING the stricter
//!    nav-deadline / script-budget the outer load eval had armed. Fixed:
//!    `arm_deadline_at_most` (the JSC arm now restores instead of clearing).
//!
//! The lane shape mirrored here is cdp's:
//!
//! * one world held as `runtime + Arc<Mutex<Box<dyn JsContextHandle>>>` and
//!   looked up through a per-target registry (cdp's target map);
//! * ONE outer `eval_with_timeout(left)` — the `load-document` lane — whose
//!   script text loops over the page's scripts;
//! * every page script re-enters through the `__kyvelix_eval_script` host fn and
//!   is evaluated on the borrowed facade, exactly like `dispatch.rs:14856`;
//! * the probe is cdp's: it reads a NATIVE text counter (the arena), never JS.
//!
//! Numbers are written to fd 2 directly so they survive libtest's capture.
//! QuickJS only (the facade hole is QuickJS-only), so this file runs unchanged
//! in the default build and under `--features backend-jsc`.

use std::collections::HashMap;
use std::io::Write;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use jsrt::engine::{JsContextHandle, JsEngine, JsRuntimeHandle, JsValueHandle, RuntimeOptions};
use jsrt::slice::{self, SliceControl, SliceOutcome, SliceVerdict};

// ---------------------------------------------------------------- reporting

/// Uncaptured log line (`cargo test` hides passing-test output, CI needs it).
fn say(line: &str) {
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .write(true)
        .open("/proc/self/fd/2")
    {
        let _ = writeln!(f, "[WKA108] {line}");
    }
}

fn tag<T, E>(o: &SliceOutcome<T, E>) -> &'static str {
    match o {
        SliceOutcome::Completed(_) => "completed",
        SliceOutcome::PlateauStopped => "plateau",
        SliceOutcome::DeadlineStopped => "deadline",
        SliceOutcome::Exception(_) => "exception",
    }
}

fn err_name(e: &jsrt::JsError) -> &'static str {
    match e {
        jsrt::JsError::Timeout => "timeout",
        jsrt::JsError::Interrupted => "interrupted",
        jsrt::JsError::Exception { .. } => "exception",
        jsrt::JsError::Engine(_) => "engine-error",
    }
}

// ------------------------------------------------------------- cdp-shaped world

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Attach {
    /// The WKA55 attach: the host fn runs the script through
    /// `jsrt::slice::eval_sliced`.
    Sliced,
    /// Today's cdp host fn: `jsrt::function::eval_script_host` (no slicing).
    ScriptHost,
}

/// One page world, held the way cdp holds it: the runtime handle lives beside a
/// `Arc<Mutex<..>>` context that the dispatcher locks for the whole load eval.
struct World {
    _rt: Box<dyn JsRuntimeHandle>,
    ctx: Arc<Mutex<Box<dyn JsContextHandle>>>,
}

/// cdp's per-target map (`target_id -> world`): the lane asks the registry for
/// the context instead of holding a `&Context`.
type Registry = HashMap<u64, Arc<Mutex<Box<dyn JsContextHandle>>>>;

impl World {
    fn new(
        text: Arc<AtomicUsize>,
        ctl: SliceControl,
        ceiling: Option<Duration>,
        attach: Attach,
        reset_per_script: bool,
    ) -> World {
        Self::build(text, ctl, ceiling, attach, reset_per_script, None)
    }

    /// Same world, but the host fn substitutes a **preset** bundle for the
    /// `"__BUNDLE__"` sentinel, so a 14 MB page script never has to cross the
    /// JS string boundary (the cdp host fn gets the real source from the native
    /// side too — this is the grafana/WKA107 shape).
    fn with_bundle(
        text: Arc<AtomicUsize>,
        ctl: SliceControl,
        ceiling: Option<Duration>,
        bundle: Arc<String>,
    ) -> World {
        Self::build(
            text,
            ctl,
            ceiling,
            Attach::Sliced,
            false,
            Some(bundle),
        )
    }

    fn build(
        text: Arc<AtomicUsize>,
        ctl: SliceControl,
        ceiling: Option<Duration>,
        attach: Attach,
        reset_per_script: bool,
        bundle: Option<Arc<String>>,
    ) -> World {
        let rt = jsrt::backends::quickjs::QuickJsEngine
            .new_runtime(RuntimeOptions::default())
            .expect("quickjs runtime");
        let mut ctx = rt.new_context().expect("quickjs context");
        // `__ky_text(n)`: the page publishes its own text length to the HOST
        // (cdp's native arena). The probe reads this, never JS.
        let t = text;
        ctx.register_fn(
            "__ky_text",
            1,
            Box::new(move |_c, args| {
                let n = args
                    .first()
                    .map(|a| a.to_display_string())
                    .unwrap_or_default()
                    .parse::<usize>()
                    .unwrap_or(0);
                t.fetch_max(n, Ordering::SeqCst);
                Ok(serde_json::Value::Null)
            }),
        )
        .expect("register __ky_text");
        // cdp's `__kyvelix_eval_script` (dispatch.rs:14856) — a host fn that
        // re-enters the engine on a borrowed facade.
        let ctl_host = ctl.clone();
        let preset = bundle;
        ctx.register_fn(
            "__kyvelix_eval_script",
            1,
            Box::new(
                move |c: &mut dyn JsContextHandle, args: &[Box<dyn JsValueHandle>]| {
                    let mut code = args
                        .first()
                        .map(|a| a.to_display_string())
                        .unwrap_or_default();
                    if let Some(src) = &preset {
                        if code == "__BUNDLE__" {
                            code = (**src).clone();
                        }
                    }
                    if reset_per_script {
                        // The PRE-WKA108 shape: a per-script `reset()` restarts
                        // the probe clock at every script boundary.
                        ctl_host.reset();
                    }
                    match attach {
                        Attach::Sliced => {
                            let out =
                                slice::eval_sliced(c, &code, "frame-script.js", ceiling, &ctl_host);
                            Ok(serde_json::Value::String(tag(&out).to_string()))
                        }
                        Attach::ScriptHost => {
                            match jsrt::eval_script_host(c, &code, "frame-script.js") {
                                Ok(_) => Ok(serde_json::Value::String("completed".to_string())),
                                Err(e) => Err(e),
                            }
                        }
                    }
                },
            ),
        )
        .expect("register __kyvelix_eval_script");
        World {
            _rt: rt,
            ctx: Arc::new(Mutex::new(ctx)),
        }
    }
}

struct LaneReport {
    outer: String,
    tags: String,
    elapsed: Duration,
}

/// Drive one cdp lane: ONE outer `eval_with_timeout(left)` (the load document)
/// that loops over the page's scripts, each re-entering through the host fn.
fn run_lane(reg: &Registry, target: u64, scripts: &[String], left: Duration) -> LaneReport {
    let arr: Vec<serde_json::Value> = scripts
        .iter()
        .map(|s| serde_json::Value::String(s.clone()))
        .collect();
    let driver = format!(
        "(function(){{ var __s={arr}; var __r=[]; \
         globalThis.__ky_text_total=0; \
         for (var i=0;i<__s.length;i++) {{ \
           var t=String(__kyvelix_eval_script(__s[i])); __r.push(t); \
           if (t!=='completed') break; }} \
         return __r.join(','); }})()",
        arr = serde_json::Value::Array(arr)
    );
    let ctx = reg.get(&target).expect("target in registry");
    let t = Instant::now();
    let mut g = ctx.lock().expect("ctx lock");
    let r = g.eval_with_timeout(&driver, "load-document.js", left);
    let elapsed = t.elapsed();
    match r {
        Ok(v) => LaneReport {
            outer: "completed".to_string(),
            tags: v.to_display_string(),
            elapsed,
        },
        Err(e) => LaneReport {
            outer: err_name(&e).to_string(),
            tags: String::new(),
            elapsed,
        },
    }
}

// ---------------------------------------------------------------- page fixtures

/// A page bundle: `ms` of page JS. While `grow_ms` has not elapsed it publishes
/// a growing native text length — a hydrating bundle whose DOM text grows as it
/// runs (`grow_ms == ms` never plateaus; `grow_ms < ms` plateaus afterwards).
fn bundle(ms: u64, grow_ms: u64) -> String {
    format!(
        "var __b=(globalThis.__ky_text_total|0), __t0=Date.now(), __n=0; \
         while(true){{ var __e=Date.now()-__t0; if(__e>={ms}) break; \
           if(__e<{grow} && ((__n++ & 63)===0)) __ky_text(__b+__n); }} \
         globalThis.__ky_text_total=__b+__n; 'ok'",
        ms = ms,
        grow = grow_ms
    )
}

/// cdp's plateau probe, in miniature: read the NATIVE text counter and stop the
/// lane when the text has not grown across TWO consecutive probes (WKA27's
/// `KYVELIX_TEXT_PLATEAU_MS` window policy, at the slice cadence — one stalled
/// sample is not a plateau, which also keeps a script boundary from looking
/// like one).
fn plateau_control(text: Arc<AtomicUsize>, cadence: Duration) -> SliceControl {
    let last = Arc::new(AtomicUsize::new(0));
    let stall = Arc::new(AtomicUsize::new(0));
    SliceControl::with_slice(
        Arc::new(move || {
            let chars = text.load(Ordering::Relaxed);
            let prev = last.swap(chars, Ordering::Relaxed);
            if chars > prev {
                stall.store(0, Ordering::Relaxed);
                return SliceVerdict::Continue;
            }
            if stall.fetch_add(1, Ordering::Relaxed) >= 1 {
                SliceVerdict::Plateau
            } else {
                SliceVerdict::Continue
            }
        }),
        cadence,
    )
}

/// Grafana-shaped acceptance fixture (WKA107 measured a single **14.4 MB**
/// `frame-script.js` holding the VM for 21,659 ms): `data_mb` MB of data plus
/// `funcs` function declarations, then a `ms`-long executable tail that
/// publishes native text while `grow_ms` has not elapsed.
///
/// `ms == 0` measures the **uninterruptible** compile/parse share only (QuickJS
/// polls the interrupt handler in the bytecode loop, not while parsing).
fn huge_bundle(data_mb: usize, funcs: usize, ms: u64, grow_ms: u64) -> String {
    let mut s = String::with_capacity(data_mb * 1_000_000 + funcs * 40 + 512);
    s.push_str("var __big=\"");
    s.push_str(&"A".repeat(data_mb * 1_000_000));
    s.push_str("\";\n");
    for i in 0..funcs {
        s.push_str("function __f");
        s.push_str(&i.to_string());
        s.push_str("(a){return a+1;}\n");
    }
    s.push_str(&format!(
        "var __b=(globalThis.__ky_text_total|0), __t0=Date.now(), __n=0, __acc=0; \
         while(true){{ var __e=Date.now()-__t0; if(__e>={ms}) break; \
           if(__e<{grow} && ((__n++ & 63)===0)) __ky_text(__b+__n); \
           __acc=__f0(__acc); }} \
         globalThis.__ky_text_total=__b+__n; 'ok'",
        ms = ms,
        grow = grow_ms
    ));
    s
}

/// A probe that always continues (used to prove the hard ceiling).
fn continue_control(cadence: Duration) -> SliceControl {
    SliceControl::with_slice(Arc::new(|| SliceVerdict::Continue), cadence)
}

/// A probe that plateaus once it has been called `n` times.
fn plateau_after(n: u64, cadence: Duration) -> SliceControl {
    let seen = Arc::new(AtomicUsize::new(0));
    SliceControl::with_slice(
        Arc::new(move || {
            let k = seen.fetch_add(1, Ordering::SeqCst) as u64 + 1;
            if k >= n {
                SliceVerdict::Plateau
            } else {
                SliceVerdict::Continue
            }
        }),
        cadence,
    )
}

fn world_registry(w: World) -> (Registry, u64) {
    let mut reg: Registry = HashMap::new();
    reg.insert(1, w.ctx.clone());
    (reg, 1)
}

// --------------------------------------------------------------------- tests

/// (1) A single 6 s bundle on the cdp lane is sampled at the cadence, and a
/// `Continue` probe lets the SAME evaluation run to completion (the unsliced
/// global state). This is the case WKA53 reported as `plateau_probes == 0`.
#[test]
fn cdp_lane_probes_a_single_bundle() {
    let text = Arc::new(AtomicUsize::new(0));
    let ctl = plateau_control(text.clone(), Duration::from_millis(2000));
    let w = World::new(
        text,
        ctl.clone(),
        Some(Duration::from_secs(30)),
        Attach::Sliced,
        false,
    );
    let (reg, id) = world_registry(w);
    let r = run_lane(&reg, id, &[bundle(6000, 6000)], Duration::from_secs(20));
    say(&format!(
        "T1 lane/single-6s: outer={} tags={} probes={} verdict={:?} elapsed={}ms",
        r.outer,
        r.tags,
        ctl.probe_count(),
        ctl.verdict(),
        r.elapsed.as_millis()
    ));
    assert_eq!(r.outer, "completed", "6 s bundle must complete");
    assert_eq!(r.tags, "completed", "Continue must not stop the eval");
    assert!(
        ctl.probe_count() >= 2,
        "the probe must fire at the cadence, got {}",
        ctl.probe_count()
    );
    assert!(ctl.verdict().is_none(), "no stop verdict expected");
}

/// (2) An 18 s bundle whose text plateaus after 1 s is cut at the SECOND probe
/// (~2 cadences), i.e. at the configured cadence, not at the ceiling — and the
/// rest of the lane is abandoned.
#[test]
fn cdp_lane_plateau_cuts_an_18s_bundle() {
    let text = Arc::new(AtomicUsize::new(0));
    let ctl = plateau_control(text.clone(), Duration::from_millis(2000));
    let w = World::new(
        text,
        ctl.clone(),
        Some(Duration::from_secs(30)),
        Attach::Sliced,
        false,
    );
    let (reg, id) = world_registry(w);
    let r = run_lane(
        &reg,
        id,
        &[bundle(18000, 1000), bundle(5000, 5000)],
        Duration::from_secs(25),
    );
    say(&format!(
        "T2 lane/18s-plateau: outer={} tags={} probes={} verdict={:?} elapsed={}ms",
        r.outer,
        r.tags,
        ctl.probe_count(),
        ctl.verdict(),
        r.elapsed.as_millis()
    ));
    assert_eq!(r.tags, "plateau", "the lane must report the plateau stop");
    assert_eq!(ctl.verdict(), Some(SliceVerdict::Plateau));
    assert!(
        ctl.probe_count() >= 2,
        "plateau must arrive at the cadence, probes={}",
        ctl.probe_count()
    );
    assert!(
        r.elapsed < Duration::from_secs(10),
        "the 18 s bundle must be cut at the probe, elapsed={:?}",
        r.elapsed
    );
}

/// (3) THE LANE DEFECT: a lane of short scripts (asos shape).
/// With the pre-WKA108 per-script `reset()` the cadence restarts before one
/// interval ever elapses ⇒ **0 probes**; with the lane-scoped cadence the same
/// lane is sampled.
#[test]
fn cdp_lane_of_short_scripts_is_sampled() {
    let scripts: Vec<String> = (0..20).map(|_| bundle(100, 100)).collect();

    // (3a) pre-WKA108 shape: reset per script ⇒ cadence never reached.
    let text_a = Arc::new(AtomicUsize::new(0));
    let ctl_a = plateau_control(text_a.clone(), Duration::from_millis(250));
    let w_a = World::new(
        text_a,
        ctl_a.clone(),
        Some(Duration::from_secs(30)),
        Attach::Sliced,
        true,
    );
    let (reg_a, id_a) = world_registry(w_a);
    let a = run_lane(&reg_a, id_a, &scripts, Duration::from_secs(20));

    // (3b) lane-scoped cadence (WKA108).
    let text_b = Arc::new(AtomicUsize::new(0));
    let ctl_b = plateau_control(text_b.clone(), Duration::from_millis(250));
    let w_b = World::new(
        text_b,
        ctl_b.clone(),
        Some(Duration::from_secs(30)),
        Attach::Sliced,
        false,
    );
    let (reg_b, id_b) = world_registry(w_b);
    let b = run_lane(&reg_b, id_b, &scripts, Duration::from_secs(20));
    say(&format!(
        "T3 lane/20x100ms: pre-fix probes={} (outer={} tags={}) | lane-cadence probes={} verdict={:?} elapsed={}ms",
        ctl_a.probe_count(),
        a.outer,
        a.tags,
        ctl_b.probe_count(),
        ctl_b.verdict(),
        b.elapsed.as_millis()
    ));
    assert_eq!(
        ctl_a.probe_count(),
        0,
        "pre-WKA108 per-script reset must show 0 probes (the reported symptom)"
    );
    assert!(
        ctl_b.probe_count() >= 3,
        "lane-scoped cadence must sample a lane of short scripts, got {}",
        ctl_b.probe_count()
    );
}

/// (4) A plateau that happens BETWEEN scripts stops the rest of the lane.
#[test]
fn cdp_lane_plateau_between_short_scripts_abandons_the_lane() {
    // Nothing is published to the native text counter (`grow_ms == 0`), so the
    // first probe already sees a stalled text and stops the lane.
    let scripts: Vec<String> = (0..30).map(|_| bundle(100, 0)).collect();
    let text = Arc::new(AtomicUsize::new(0));
    let ctl = plateau_control(text.clone(), Duration::from_millis(120));
    let w = World::new(
        text,
        ctl.clone(),
        Some(Duration::from_secs(30)),
        Attach::Sliced,
        false,
    );
    let (reg, id) = world_registry(w);
    let r = run_lane(&reg, id, &scripts, Duration::from_secs(20));
    say(&format!(
        "T4 lane/30x100ms-plateau: outer={} tags={} probes={} verdict={:?} elapsed={}ms",
        r.outer,
        r.tags,
        ctl.probe_count(),
        ctl.verdict(),
        r.elapsed.as_millis()
    ));
    assert!(
        r.tags.ends_with("plateau"),
        "the lane must stop on the plateau, tags={}",
        r.tags
    );
    assert_eq!(ctl.verdict(), Some(SliceVerdict::Plateau));
    assert!(
        r.elapsed < Duration::from_secs(6),
        "the lane must be abandoned early, elapsed={:?}",
        r.elapsed
    );
}

/// (5) With a `Continue` probe the eval is cut at the hard ceiling, exactly like
/// `eval_with_timeout` — the probe never loosens the bound.
#[test]
fn cdp_lane_ceiling_cuts_when_probe_says_continue() {
    let text = Arc::new(AtomicUsize::new(0));
    let ctl = continue_control(Duration::from_millis(250));
    let w = World::new(
        text,
        ctl.clone(),
        Some(Duration::from_millis(1200)),
        Attach::Sliced,
        false,
    );
    let (reg, id) = world_registry(w);
    let r = run_lane(&reg, id, &[bundle(18000, 18000)], Duration::from_secs(25));
    say(&format!(
        "T5 lane/ceiling-1200ms: outer={} tags={} probes={} verdict={:?} elapsed={}ms",
        r.outer,
        r.tags,
        ctl.probe_count(),
        ctl.verdict(),
        r.elapsed.as_millis()
    ));
    assert_eq!(r.tags, "deadline", "the ceiling must cut the eval");
    assert!(
        r.elapsed < Duration::from_secs(4),
        "cut must be at the ceiling, elapsed={:?}",
        r.elapsed
    );
    assert!(
        ctl.probe_count() >= 1,
        "the probe ran before the ceiling, got {}",
        ctl.probe_count()
    );
}

/// (6) THE DEADLINE DEFECT: a 30 s slice ceiling inside a lane whose caller
/// armed a 700 ms navigation deadline must be cut at the OUTER bound. Before
/// WKA108 the slice replaced that deadline with `now + ceiling` and ran on.
#[test]
fn cdp_lane_slice_never_loosens_the_navigation_deadline() {
    let text = Arc::new(AtomicUsize::new(0));
    let ctl = continue_control(Duration::from_millis(250));
    let w = World::new(
        text,
        ctl.clone(),
        Some(Duration::from_secs(30)),
        Attach::Sliced,
        false,
    );
    let (reg, id) = world_registry(w);
    let r = run_lane(&reg, id, &[bundle(18000, 0)], Duration::from_millis(700));
    say(&format!(
        "T6 lane/nav-deadline-700ms: outer={} tags={:?} probes={} elapsed={}ms",
        r.outer,
        r.tags,
        ctl.probe_count(),
        r.elapsed.as_millis()
    ));
    assert!(
        r.elapsed < Duration::from_secs(4),
        "the W723A deadline must stay armed through the slice, elapsed={:?}",
        r.elapsed
    );
}

/// (7) No new hangs: a genuinely infinite bundle is still cut, and a
/// self-feeding promise chain is still cut by the job pump probe.
#[test]
fn cdp_lane_infinite_and_promise_chain_still_cut() {
    let text = Arc::new(AtomicUsize::new(0));
    let ctl = continue_control(Duration::from_millis(100));
    let w = World::new(
        text,
        ctl.clone(),
        Some(Duration::from_millis(400)),
        Attach::Sliced,
        false,
    );
    let (reg, id) = world_registry(w);
    let r = run_lane(
        &reg,
        id,
        &["while(true){}".to_string()],
        Duration::from_secs(10),
    );
    assert_eq!(r.tags, "deadline", "infinite bundle must be cut");
    assert!(r.elapsed < Duration::from_secs(3), "cut must be prompt");

    // Self-feeding promise chain through the sliced job pump.
    let text2 = Arc::new(AtomicUsize::new(0));
    let pump_ctl = plateau_after(3, Duration::from_millis(20));
    let w2 = World::new(
        text2,
        pump_ctl.clone(),
        Some(Duration::from_secs(30)),
        Attach::Sliced,
        false,
    );
    let t = Instant::now();
    {
        let mut g = w2.ctx.lock().expect("ctx lock");
        let _ = jsrt::eval_script_host(
            &mut **g,
            "(function f(){ Promise.resolve().then(f); })(); 0",
            "wka108-promise.js",
        );
        let n = slice::run_jobs_sliced(&mut **g, &pump_ctl);
        assert!(n.is_ok(), "the drain must fail open, got {n:?}");
    }
    let pump_el = t.elapsed();
    say(&format!(
        "T7 infinite-cut elapsed={}ms | promise-pump ok probes={} verdict={:?} in {}ms",
        r.elapsed.as_millis(),
        pump_ctl.probe_count(),
        pump_ctl.verdict(),
        pump_el.as_millis()
    ));
    assert!(pump_el < Duration::from_secs(10), "must not hang");
    assert!(
        pump_ctl.probe_count() >= 1,
        "the job pump must be sampled, got {}",
        pump_ctl.probe_count()
    );
}

/// (8) The current cdp host fn (`eval_script_host`, no slicing) is the
/// `probes == 0` control: same lane, same probe, nothing ever sampled.
#[test]
fn cdp_lane_without_the_attach_never_probes() {
    let text = Arc::new(AtomicUsize::new(0));
    let ctl = plateau_control(text.clone(), Duration::from_millis(100));
    let w = World::new(text, ctl.clone(), None, Attach::ScriptHost, false);
    let (reg, id) = world_registry(w);
    let r = run_lane(&reg, id, &[bundle(500, 500)], Duration::from_secs(20));
    say(&format!(
        "T8 lane/no-attach: outer={} tags={} probes={}",
        r.outer,
        r.tags,
        ctl.probe_count()
    ));
    assert_eq!(r.outer, "completed");
    assert_eq!(
        ctl.probe_count(),
        0,
        "without the attach the probe cannot fire — this is the reported control"
    );
}

/// (9) ACCEPTANCE (WKA107): one **14.4 MB** `frame-script.js` — grafana-play's
/// single script that held the VM for 21,659 ms — is cut at the plateau cadence
/// instead of running to completion. Arm A measures the uninterruptible
/// compile/parse share so the projection is honest.
#[test]
fn cdp_lane_huge_14mb_bundle_is_cut() {
    // (A) compile/parse cost only (`ms == 0`): the part no probe can cut.
    let src_a = Arc::new(huge_bundle(13, 40_000, 0, 0));
    let src_len = src_a.len();
    let text_a = Arc::new(AtomicUsize::new(0));
    let ctl_a = continue_control(Duration::from_millis(200));
    let w_a = World::with_bundle(
        text_a,
        ctl_a.clone(),
        Some(Duration::from_secs(60)),
        src_a.clone(),
    );
    let (reg_a, id_a) = world_registry(w_a);
    let a = run_lane(
        &reg_a,
        id_a,
        &["__BUNDLE__".to_string()],
        Duration::from_secs(90),
    );
    drop(reg_a);

    // (B) the same bundle with a 21 s executable tail (grafana's 21,659 ms).
    let src_b = Arc::new(huge_bundle(13, 40_000, 21_000, 800));
    let text_b = Arc::new(AtomicUsize::new(0));
    let ctl_b = plateau_control(text_b.clone(), Duration::from_millis(1500));
    let w_b = World::with_bundle(
        text_b,
        ctl_b.clone(),
        Some(Duration::from_secs(60)),
        src_b,
    );
    let (reg_b, id_b) = world_registry(w_b);
    let b = run_lane(
        &reg_b,
        id_b,
        &["__BUNDLE__".to_string()],
        Duration::from_secs(90),
    );
    say(&format!(
        "T9 grafana-shape/{src_len}B: compile-only outer={} probes={} elapsed={}ms | 21s-tail tags={} probes={} verdict={:?} elapsed={}ms",
        a.outer,
        ctl_a.probe_count(),
        a.elapsed.as_millis(),
        b.tags,
        ctl_b.probe_count(),
        ctl_b.verdict(),
        b.elapsed.as_millis()
    ));
    assert_eq!(a.outer, "completed", "the 14.4 MB bundle must compile");
    assert_eq!(
        b.tags, "plateau",
        "the 14.4 MB bundle must be cut at the plateau probe"
    );
    assert!(
        ctl_b.probe_count() >= 2,
        "probes must fire inside a 14.4 MB eval, got {}",
        ctl_b.probe_count()
    );
    assert!(
        b.elapsed < Duration::from_secs(10),
        "the 21 s bundle must be cut at the cadence, elapsed={:?}",
        b.elapsed
    );
}
