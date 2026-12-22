//! KYVELIX-W389A — JSC memory attribution probe (crates/jsrt only).
//!
//! Modes (`W389A_MODE`):
//!   first      one fresh JSC tab, staged RSS + JSC heap deltas
//!   tabs       N worlds alive in one shared group (`W389A_TABS`, default 20)
//!   retention  create/close N worlds sequentially, RSS + heap reclaimed
//!
//! Inputs: `KYVELIX_W389A_PRELUDE` (dom prelude, default
//! `../cdp/src/prelude.js`), `KYVELIX_W389A_FP` (fingerprint prelude,
//! default `/tmp/opencode/w389a-fp.js`), `KYVELIX_W389A_NODES` (first
//! document node count, default 100). The console prelude is extracted
//! from `../cdp/src/dispatch.rs` so the measured surface matches cdp.
//!
//! Read-only diagnostic: no repo writes, no new dependencies. `mallinfo2`
//! and `malloc_trim` are glibc symbols declared locally; JSC heap counters
//! come from the system `JSGetMemoryUsageStatistics` (the existing JSC
//! introspection hook).

use std::path::PathBuf;
use std::time::Instant;

use jsrt::backends::jsc::{JscContext, JscEngine, JscRuntime};
use jsrt::engine::{JsContextHandle, JsEngine};

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct Mallinfo2 {
    arena: usize,
    ordblks: usize,
    smblks: usize,
    hblks: usize,
    hblkhd: usize,
    usmblks: usize,
    fsmblks: usize,
    uordblks: usize,
    fordblks: usize,
    keepcost: usize,
}

extern "C" {
    fn mallinfo2() -> Mallinfo2;
    fn malloc_trim(pad: usize) -> i32;
}

fn rss_kib() -> u64 {
    if let Ok(text) = std::fs::read_to_string("/proc/self/smaps_rollup") {
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("Rss:") {
                if let Some(kb) = rest.trim().strip_suffix("kB") {
                    if let Ok(v) = kb.trim().parse::<u64>() {
                        return v;
                    }
                }
            }
        }
    }
    if let Ok(text) = std::fs::read_to_string("/proc/self/status") {
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("VmRSS:") {
                if let Some(kb) = rest.trim().strip_suffix("kB") {
                    return kb.trim().parse().unwrap_or(0);
                }
            }
        }
    }
    0
}

fn uordblks() -> u64 {
    unsafe { mallinfo2().uordblks as u64 }
}

fn trim() {
    unsafe {
        malloc_trim(0);
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct Snap {
    rss: u64,
    heap: u64,
    cap: u64,
    extra: u64,
    objs: u64,
    glibc: u64,
}

fn stat(ctx: Option<&JscContext>) -> Snap {
    let h = ctx.and_then(|c| c.heap_stats()).unwrap_or_default();
    Snap {
        rss: rss_kib(),
        heap: h.heap_size,
        cap: h.heap_capacity,
        extra: h.extra_memory_size,
        objs: h.object_count,
        glibc: uordblks(),
    }
}

fn mb(kib: i64) -> f64 {
    kib as f64 / 1024.0
}

/// JSC heap counters (`JSGetMemoryUsageStatistics`) are in bytes.
fn mb_bytes(bytes: i64) -> f64 {
    bytes as f64 / (1024.0 * 1024.0)
}

fn delta(a: Snap, b: Snap, label: &str, ms: f64) {
    let heap_kib = (b.heap as i64 - a.heap as i64) / 1024;
    let extra_kib = (b.extra as i64 - a.extra as i64) / 1024;
    let native_kib = (b.rss as i64 - a.rss as i64) - heap_kib;
    println!(
        "  {label:<24} rss={:+8.2}MB jsc_heap={:+8.2}MB extra={:+7.2}MB native={:+8.2}MB glibc={:+7.2}MB obj={:+} ms={:.1}",
        mb(b.rss as i64 - a.rss as i64),
        mb(heap_kib),
        mb(extra_kib),
        mb(native_kib),
        mb((b.glibc as i64 - a.glibc as i64) / 1024),
        b.objs as i64 - a.objs as i64,
        ms,
    );
}

fn crate_path(rel: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(rel)
}

fn extract_raw_const(src: &str, name: &str) -> Option<String> {
    let needle = format!("const {name}: &str = r#\"");
    let start = src.find(&needle)? + needle.len();
    let rest = &src[start..];
    let end = rest.find("\"#;")?;
    Some(rest[..end].to_string())
}

fn hostfn_names(src: &str) -> Vec<String> {
    let bytes = src.as_bytes();
    let needle = b"__kyvelix_";
    let mut names: Vec<String> = Vec::new();
    let mut i = 0;
    while i + needle.len() <= bytes.len() {
        if &bytes[i..i + needle.len()] == needle {
            let mut j = i + needle.len();
            while j < bytes.len() && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_') {
                j += 1;
            }
            let name = &src[i..j];
            if !names.iter().any(|n| n == name) {
                names.push(name.to_string());
            }
            i = j;
        } else {
            i += 1;
        }
    }
    names
}

struct Sources {
    console: String,
    dom: String,
    fp: String,
    names: Vec<String>,
    doc: String,
}

fn load_sources() -> Sources {
    let dom_path = std::env::var_os("KYVELIX_W389A_PRELUDE")
        .map(PathBuf::from)
        .unwrap_or_else(|| crate_path("../cdp/src/prelude.js"));
    let dom = std::fs::read_to_string(&dom_path)
        .unwrap_or_else(|e| panic!("read {}: {e}", dom_path.display()));
    let dispatch = std::fs::read_to_string(crate_path("../cdp/src/dispatch.rs"))
        .expect("read cdp dispatch.rs");
    let console = extract_raw_const(&dispatch, "CONSOLE_PRELUDE_SRC")
        .expect("extract CONSOLE_PRELUDE_SRC");
    let fp_path = std::env::var_os("KYVELIX_W389A_FP")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp/opencode/w389a-fp.js"));
    let fp = std::fs::read_to_string(&fp_path).unwrap_or_default();
    let nodes = std::env::var("KYVELIX_W389A_NODES")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(100);
    // Synthetic first-document workload: create the element forest the
    // parser would hand the shim (the Rust-side document load itself is
    // cdp-owned). Appending through the shim's Node surface is avoided so
    // this probe measures element/attribute allocation only.
    let doc = format!(
        r#"(function(){{
  try {{
    const d = document;
    const nodes = [];
    for (let i = 0; i < {nodes}; i++) {{
      const el = d.createElement(i % 3 === 0 ? 'p' : 'span');
      el.className = 'n' + (i % 7);
      el.setAttribute('data-i', String(i));
      el.textContent = 'node ' + i;
      nodes.push(el);
    }}
    globalThis.__w389a_first_doc_nodes = nodes;
    return 'ok:' + nodes.length;
  }} catch (e) {{ return 'ERR:' + e; }}
}})()"#
    );
    let names = hostfn_names(&dom);
    Sources {
        console,
        dom,
        fp,
        names,
        doc,
    }
}

fn install_prelude(
    engine: &JscEngine,
    ctx: &mut JscContext,
    src: &str,
    name: &str,
) -> Result<(), String> {
    let bc = engine
        .compile_prelude(ctx, src, name)
        .ok_or_else(|| format!("compile_prelude({name}) returned None"))?;
    engine.install_prelude(ctx, bc.as_ref(), src)?;
    Ok(())
}

fn register_bindings(ctx: &mut JscContext, sources: &Sources) {
    for name in &sources.names {
        let _ = ctx.register_fn(name, 6, Box::new(|_c, _a| Ok(serde_json::json!(null))));
    }
    let _ = ctx.eval(
        "(function(){const I = globalThis[Symbol.for('kyvelix.internal')]; const ns = Object.getOwnPropertyNames(globalThis); for (const n of ns) { if (n.indexOf('__kyvelix_') === 0) { I[n] = globalThis[n]; try { delete globalThis[n]; } catch (_) {} } } })(); 'ok'",
        "mirror.js",
    );
}

fn default_doc(_sources: &Sources) -> bool {
    true
}

fn first_mode(sources: &Sources) {
    println!(
        "W389A first-tab: dom={}B console={}B fp={}B host_fns={}",
        sources.dom.len(),
        sources.console.len(),
        sources.fp.len(),
        sources.names.len()
    );
    let base = stat(None);
    let engine = JscEngine::new().expect("jsc engine");
    let t = Instant::now();
    let rt = JscRuntime::new();
    let mut prev = base;
    let mut now = stat(None);
    delta(prev, now, "vm-create", t.elapsed().as_secs_f64() * 1000.0);
    prev = now;

    let _ = engine;
    let mut ctx = rt.new_context_concrete().expect("context");
    let t = Instant::now();
    now = stat(Some(&ctx));
    delta(prev, now, "world-context", t.elapsed().as_secs_f64() * 1000.0);
    prev = now;

    let t = Instant::now();
    let registry = JscEngine::new().unwrap().create_web_api_registry();
    registry.register_all(&mut ctx as &mut dyn JsContextHandle);
    now = stat(Some(&ctx));
    delta(prev, now, "api-registry", t.elapsed().as_secs_f64() * 1000.0);
    prev = now;

    // cdp registers the performance anchor before the dom prelude; the
    // dom prelude reads it through __kyInt when present.
    let _ = ctx.register_fn(
        "__kyvelix_perf_anchor",
        3,
        Box::new(|_c, _a| Ok(serde_json::json!(null))),
    );

    for (label, src, name) in [
        ("console", sources.console.as_str(), "console-prelude.js"),
        ("dom", sources.dom.as_str(), "dom-prelude.js"),
        ("fp", sources.fp.as_str(), "fingerprint-prelude.js"),
    ] {
        if src.is_empty() {
            continue;
        }
        let t = Instant::now();
        let bc = engine
            .compile_prelude(&mut ctx, src, name)
            .unwrap_or_else(|| panic!("compile {label}"));
        now = stat(Some(&ctx));
        delta(
            prev,
            now,
            &format!("{label}-compile"),
            t.elapsed().as_secs_f64() * 1000.0,
        );
        prev = now;
        let t = Instant::now();
        engine.install_prelude(&mut ctx, bc.as_ref(), src).expect("install");
        now = stat(Some(&ctx));
        delta(
            prev,
            now,
            &format!("{label}-execute"),
            t.elapsed().as_secs_f64() * 1000.0,
        );
        prev = now;
    }

    let t = Instant::now();
    register_bindings(&mut ctx, sources);
    now = stat(Some(&ctx));
    delta(prev, now, "bindings-install", t.elapsed().as_secs_f64() * 1000.0);
    prev = now;

    if default_doc(sources) {
        let t = Instant::now();
        let out = ctx.eval(&sources.doc, "first-document.js");
        now = stat(Some(&ctx));
        delta(prev, now, "first-document", t.elapsed().as_secs_f64() * 1000.0);
        prev = now;
        println!(
            "  first-document result: {}",
            out.map(|v| v.to_display_string()).unwrap_or_else(|e| format!("ERR:{e}"))
        );
    }

    let t = Instant::now();
    ctx.gc();
    now = stat(Some(&ctx));
    delta(prev, now, "gc", t.elapsed().as_secs_f64() * 1000.0);
    prev = now;
    let t = Instant::now();
    trim();
    now = stat(Some(&ctx));
    delta(prev, now, "malloc-trim", t.elapsed().as_secs_f64() * 1000.0);
    println!(
        "  final: rss={:.2}MB jsc_heap={:.2}MB cap={:.2}MB extra={:.2}MB objs={}",
        mb(now.rss as i64),
        mb_bytes(now.heap as i64),
        mb_bytes(now.cap as i64),
        mb_bytes(now.extra as i64),
        now.objs
    );
    let types = ctx.heap_type_counts();
    let mut types = types;
    types.sort_by(|a, b| b.1.cmp(&a.1));
    println!(
        "  heap type counts: {}",
        types
            .iter()
            .take(8)
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join(", ")
    );
}

fn build_tab(
    engine: &JscEngine,
    rt: &JscRuntime,
    sources: &Sources,
) -> JscContext {
    let mut ctx = rt.new_context_concrete().expect("context");
    let registry = engine.create_web_api_registry();
    registry.register_all(&mut ctx as &mut dyn JsContextHandle);
    let _ = ctx.register_fn(
        "__kyvelix_perf_anchor",
        3,
        Box::new(|_c, _a| Ok(serde_json::json!(null))),
    );
    if !sources.console.is_empty() {
        install_prelude(engine, &mut ctx, &sources.console, "console-prelude.js").expect("console");
    }
    install_prelude(engine, &mut ctx, &sources.dom, "dom-prelude.js").expect("dom");
    if !sources.fp.is_empty() {
        install_prelude(engine, &mut ctx, &sources.fp, "fingerprint-prelude.js").expect("fp");
    }
    register_bindings(&mut ctx, sources);
    let _ = ctx.eval(&sources.doc, "first-document.js");
    ctx
}

fn tabs_mode(sources: &Sources) {
    let n: usize = std::env::var("W389A_TABS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(20);
    println!(
        "W389A tabs={n} mode=shared-group base_rss={:.2}MB",
        mb(stat(None).rss as i64)
    );
    let base = stat(None);
    let engine = JscEngine::new().expect("engine");
    let rt = JscRuntime::new();
    let vm = stat(None);
    delta(base, vm, "vm-create", 0.0);
    let mut prev = vm;
    let mut keep: Vec<JscContext> = Vec::with_capacity(n);
    let mut first: Option<Snap> = None;
    for t in 0..n {
        let t0 = Instant::now();
        let mut ctx = build_tab(&engine, &rt, sources);
        // JSC's heap counters refresh on collection; collect so the heap
        // column is the tab's *retained* live heap, not stale counters.
        ctx.gc();
        let now = stat(Some(&ctx));
        // prev is the VM snapshot for tab 0 (heap 0), then the previous
        // tab's snapshot: each row is the true marginal of that world.
        let d = now;
        println!(
            "  tab {t:<3} rss={:.2}MB (+{:.2}) jsc_heap={:.2}MB (+{:.2}) extra={:.2}MB (+{:.2}) objs={} (+{}) ms={:.1}",
            mb(d.rss as i64),
            mb(d.rss as i64 - prev.rss as i64),
            mb_bytes(d.heap as i64),
            mb_bytes(d.heap as i64 - prev.heap as i64),
            mb_bytes(d.extra as i64),
            mb_bytes(d.extra as i64 - prev.extra as i64),
            d.objs,
            d.objs as i64 - prev.objs as i64,
            t0.elapsed().as_secs_f64() * 1000.0,
        );
        if t == 0 || t == 1 {
            let mut types = ctx.heap_type_counts();
            types.sort_by(|a, b| b.1.cmp(&a.1));
            println!(
                "        tab{t} types: {}",
                types.iter().take(5).map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join(", ")
            );
        }
        if t == 0 {
            first = Some(now);
        }
        prev = now;
        keep.push(ctx);
    }
    // Let JSC's incremental sweeper finish so the final heap counters are
    // the retained live heap of all n tabs (not a mid-sweep snapshot).
    if let Some(last) = keep.last_mut() {
        last.gc();
        std::thread::sleep(std::time::Duration::from_millis(150));
        last.gc();
    }
    let fin = keep
        .last()
        .map(|c| stat(Some(c)))
        .unwrap_or(prev);
    println!(
        "  final_after_gc: rss={:.2}MB heap={:.2}MB cap={:.2}MB extra={:.2}MB objs={}",
        mb(fin.rss as i64),
        mb_bytes(fin.heap as i64),
        mb_bytes(fin.cap as i64),
        mb_bytes(fin.extra as i64),
        fin.objs
    );
    let f = first.unwrap_or(prev);
    let margin = if n > 1 {
        (fin.rss as i64 - f.rss as i64) / (n as i64 - 1)
    } else {
        0
    };
    println!(
        "  totals: n={n} rss={:.2}MB from_base=+{:.2}MB from_vm=+{:.2}MB per_tab={:.2}MB; after_first_marginal={:.2}MB/tab",
        mb(fin.rss as i64),
        mb(fin.rss as i64 - base.rss as i64),
        mb(fin.rss as i64 - vm.rss as i64),
        mb((fin.rss as i64 - base.rss as i64) / n as i64),
        mb(margin)
    );
}

fn stages_mode(sources: &Sources) {
    // One full world alive (tab 0), then a second tab built stage by stage
    // with a group-wide GC + stats read after each stage. Shows the
    // retained allocation split of a *new* tab in the shared group.
    let engine = JscEngine::new().expect("engine");
    let rt = JscRuntime::new();
    let mut root = build_tab(&engine, &rt, sources);
    root.gc();
    let start = stat(Some(&root));
    let mut prev = start;
    println!(
        "W389A stages: tab0 alive rss={:.2}MB heap={:.2}MB extra={:.2}MB objs={}",
        mb(prev.rss as i64),
        mb_bytes(prev.heap as i64),
        mb_bytes(prev.extra as i64),
        prev.objs
    );
    let before_types: std::collections::HashMap<String, u64> =
        root.heap_type_counts().into_iter().collect();

    let mut ctx = rt.new_context_concrete().expect("second context");
    let registry = engine.create_web_api_registry();
    registry.register_all(&mut ctx as &mut dyn JsContextHandle);
    let _ = ctx.register_fn(
        "__kyvelix_perf_anchor",
        3,
        Box::new(|_c, _a| Ok(serde_json::json!(null))),
    );
    ctx.gc();
    let mut now = stat(Some(&root));
    delta(prev, now, "context+api", 0.0);
    prev = now;

    let t = Instant::now();
    if !sources.console.is_empty() {
        install_prelude(&engine, &mut ctx, &sources.console, "console-prelude.js").expect("console");
    }
    ctx.gc();
    now = stat(Some(&root));
    delta(prev, now, "console-execute", t.elapsed().as_secs_f64() * 1000.0);
    prev = now;

    let t = Instant::now();
    install_prelude(&engine, &mut ctx, &sources.dom, "dom-prelude.js").expect("dom");
    ctx.gc();
    now = stat(Some(&root));
    delta(prev, now, "dom-execute", t.elapsed().as_secs_f64() * 1000.0);
    prev = now;

    let t = Instant::now();
    if !sources.fp.is_empty() {
        install_prelude(&engine, &mut ctx, &sources.fp, "fingerprint-prelude.js").expect("fp");
    }
    ctx.gc();
    now = stat(Some(&root));
    delta(prev, now, "fp-execute", t.elapsed().as_secs_f64() * 1000.0);
    prev = now;

    let t = Instant::now();
    register_bindings(&mut ctx, sources);
    ctx.gc();
    now = stat(Some(&root));
    delta(prev, now, "bindings", t.elapsed().as_secs_f64() * 1000.0);
    prev = now;

    let t = Instant::now();
    let _ = ctx.eval(&sources.doc, "first-document.js");
    ctx.gc();
    now = stat(Some(&root));
    delta(prev, now, "first-document", t.elapsed().as_secs_f64() * 1000.0);
    prev = now;

    let after_types: std::collections::HashMap<String, u64> =
        root.heap_type_counts().into_iter().collect();
    let mut diffs: Vec<(String, i64)> = Vec::new();
    for (k, v) in &after_types {
        let old = before_types.get(k).copied().unwrap_or(0) as i64;
        let d = *v as i64 - old;
        if d != 0 {
            diffs.push((k.clone(), d));
        }
    }
    diffs.sort_by(|a, b| b.1.cmp(&a.1));
    println!(
        "  new-tab type count deltas: {}",
        diffs
            .iter()
            .take(8)
            .map(|(k, v)| format!("{k}={v:+}"))
            .collect::<Vec<_>>()
            .join(", ")
    );
    println!(
        "  tab1 totals: rss={:+.2}MB heap={:+.2}MB extra={:+.2}MB objs={:+}",
        mb(prev.rss as i64 - start.rss as i64),
        mb_bytes(prev.heap as i64 - start.heap as i64),
        mb_bytes(prev.extra as i64 - start.extra as i64),
        prev.objs as i64 - start.objs as i64
    );
}

fn gcprobe_mode() {
    let rt = JscRuntime::new();
    let mut ctx = rt.new_context_concrete().expect("ctx");
    let base = stat(Some(&ctx));
    for cycle in 0..5 {
        let r = ctx
            .eval(
                "(function(){ let g = []; for (let i = 0; i < 300000; i++) g.push({a:i, b:'x' + i}); return g.length; })()",
                "garbage.js",
            )
            .map(|v| v.to_display_string())
            .unwrap_or_else(|e| format!("ERR:{e}"));
        let alloc = stat(Some(&ctx));
        let r2 = ctx
            .eval(
                "(function(){ let probe = typeof globalThis.__w389a_g; globalThis.__w389a_g = null; delete globalThis.__w389a_g; return probe + '|' + typeof globalThis.__w389a_g; })()",
                "drop-ref.js",
            )
            .map(|v| v.to_display_string())
            .unwrap_or_else(|e| format!("ERR:{e}"));
        let dropped = stat(Some(&ctx));
        ctx.gc();
        std::thread::sleep(std::time::Duration::from_millis(150));
        ctx.gc();
        let after = stat(Some(&ctx));
        println!(
            "  cycle {cycle}: alloc={} drop={} alloc_rss_delta={:+.2}MB alloc_heap_delta={:+.2}MB after_gc rss={:.2}MB heap={:.2}MB cap={:.2}MB extra={:.2}MB objs={}",
            r,
            r2,
            mb(alloc.rss as i64 - dropped.rss as i64),
            mb_bytes(alloc.heap as i64 - dropped.heap as i64),
            mb(after.rss as i64),
            mb_bytes(after.heap as i64),
            mb_bytes(after.cap as i64),
            mb_bytes(after.extra as i64),
            after.objs
        );
    }
    // ArrayBuffer cycles isolate external memory from object-cell pinning.
    for cycle in 0..3 {
        let _ = ctx.eval(
            "(function(){ let b = new ArrayBuffer(64 * 1024 * 1024); let u = new Uint8Array(b); u[0] = 1; return u[0]; })()",
            "ab-garbage.js",
        );
        ctx.gc();
        std::thread::sleep(std::time::Duration::from_millis(150));
        ctx.gc();
        let s = stat(Some(&ctx));
        println!(
            "  ab cycle {cycle}: rss={:.2}MB heap={:.2}MB cap={:.2}MB extra={:.2}MB objs={}",
            mb(s.rss as i64),
            mb_bytes(s.heap as i64),
            mb_bytes(s.cap as i64),
            mb_bytes(s.extra as i64),
            s.objs
        );
    }
    let after = stat(Some(&ctx));
    delta(base, after, "gcprobe-final", 0.0);
}

fn retention_mode(sources: &Sources) {
    let n: usize = std::env::var("W389A_TABS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(20);
    println!(
        "W389A retention n={n} gc_on_teardown={} forced_gc={} trim={}",
        std::env::var("KYVELIX_JSC_GC_ON_TEARDOWN").unwrap_or_else(|_| "default(on)".into()),
        std::env::var("W389A_FORCE_GC").unwrap_or_else(|_| "0".into()),
        std::env::var("W389A_TRIM").unwrap_or_else(|_| "0".into()),
    );
    let engine = JscEngine::new().expect("engine");
    let rt = JscRuntime::new();
    let mut root = rt.new_context_concrete().expect("root");
    let base = stat(Some(&root));
    println!(
        "  base rss={:.2}MB heap={:.2}MB cap={:.2}MB extra={:.2}MB glibc={:.2}MB",
        mb(base.rss as i64),
        mb_bytes(base.heap as i64),
        mb_bytes(base.cap as i64),
        mb_bytes(base.extra as i64),
        mb_bytes(base.glibc as i64)
    );
    let mut prev_close = base;
    let mut peak_rss = base.rss;
    for i in 0..n {
        let t = Instant::now();
        let ctx = build_tab(&engine, &rt, sources);
        let opened = stat(Some(&root));
        drop(ctx);
        let mut closed = stat(Some(&root));
        if std::env::var_os("W389A_FORCE_GC").is_some() {
            root.gc();
            closed = stat(Some(&root));
        }
        if std::env::var_os("W389A_TRIM").is_some() {
            trim();
            closed = stat(Some(&root));
        }
        if closed.rss > peak_rss {
            peak_rss = closed.rss;
        }
        println!(
            "  cycle {i:<3} open_heap={:.2}MB closed_heap={:.2}MB retained_heap={:+.2}MB rss={:.2}MB retained_rss={:+.2}MB glibc={:.2}MB ms={:.1}",
            mb_bytes(opened.heap as i64),
            mb_bytes(closed.heap as i64),
            mb_bytes(closed.heap as i64 - base.heap as i64),
            mb(closed.rss as i64),
            mb(closed.rss as i64 - base.rss as i64),
            mb_bytes(closed.glibc as i64),
            t.elapsed().as_secs_f64() * 1000.0,
        );
        prev_close = closed;
    }
    let pre_gc = stat(Some(&root));
    let t = Instant::now();
    root.gc();
    std::thread::sleep(std::time::Duration::from_millis(150));
    root.gc();
    let after_gc = stat(Some(&root));
    delta(pre_gc, after_gc, "final-forced-gc", t.elapsed().as_secs_f64() * 1000.0);
    let t = Instant::now();
    trim();
    let after_trim = stat(Some(&root));
    delta(after_gc, after_trim, "final-malloc-trim", t.elapsed().as_secs_f64() * 1000.0);
    println!(
        "  retained-after-close: rss={:.2}MB (+{:.2}) heap={:.2}MB (+{:.2}) cap={:.2}MB extra={:.2}MB peak_rss={:.2}MB",
        mb(after_trim.rss as i64),
        mb(after_trim.rss as i64 - base.rss as i64),
        mb_bytes(after_trim.heap as i64),
        mb_bytes(after_trim.heap as i64 - base.heap as i64),
        mb_bytes(after_trim.cap as i64),
        mb_bytes(after_trim.extra as i64),
        mb(peak_rss as i64)
    );
    let _ = prev_close;
}

fn main() {
    let mode = std::env::var("W389A_MODE").unwrap_or_else(|_| "first".to_string());
    let sources = load_sources();
    match mode.as_str() {
        "first" => first_mode(&sources),
        "tabs" => tabs_mode(&sources),
        "stages" => stages_mode(&sources),
        "gcprobe" => gcprobe_mode(),
        "retention" => retention_mode(&sources),
        other => panic!("unknown W389A_MODE={other}"),
    }
}