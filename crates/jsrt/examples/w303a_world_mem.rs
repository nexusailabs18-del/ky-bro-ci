//! KYVELIX-W303A — per-world (JS world creation) memory probe for the JSC
//! backend.
//!
//! Replicates the CDP dispatcher's main-world creation path step by step
//! (runtime → context → Web API registry → host fns → console/dom/fp
//! preludes → canvas repair → a 20k-node page workload) and prints the RSS
//! delta of every step, so the per-world cost breakdown is visible and
//! before/after numbers are comparable.
//!
//! The prelude sources are read from `$W303A_PRELUDE_DIR` (default
//! `/tmp/opencode/w303a_preludes`): `console.js`, `dom.js`, `fp.js`,
//! `canvas.js` — the real files the browser installs per world.
//!
//! Run with:
//! ```text
//! cargo run -p jsrt --release --features backend-jsc --example w303a_world_mem -- [worlds] [host_fns]
//! ```

use std::path::PathBuf;

use jsrt::engine::{JsContextHandle, JsEngine, JsRuntimeHandle, WebApiRegistry};
use jsrt::backends::jsc::JscRuntime;

/// One extracted `globalThis.NAME = EXPR` assignment from the dom prelude.
struct DomAssignment {
    name: String,
    /// The RHS initializer expression (without `globalThis.NAME = `).
    initializer: String,
}

/// Extract all `globalThis.NAME = EXPR` assignments from the dom prelude
/// source, returning (eager_source, assignments).
///
/// The eager source has each assignment replaced by `globalThis.NAME = void 0;`
/// so the helper functions and other top-level code still evaluate, but the
/// initializer expressions are not compiled/evaluated. The assignments are
/// returned so the caller can install them as lazy getters via
/// [`JscContext::install_lazy_global`].
///
/// Handles:
///   * `if (typeof globalThis.NAME === 'undefined') { globalThis.NAME = EXPR; }`
///   * `globalThis.NAME = EXPR;`
///   * Multi-line EXPR with nested braces (classes, functions, object literals)
///
/// Strings, template literals, and regex literals are tracked so braces
/// inside them don't confuse the brace counter.
fn extract_dom_assignments(src: &str) -> (String, Vec<DomAssignment>) {
    let bytes = src.as_bytes();
    let mut assignments: Vec<DomAssignment> = Vec::new();
    let mut eager_parts: Vec<String> = Vec::new();
    let mut last_copy = 0usize;

    let mut i = 0;
    while i < bytes.len() {
        // Look for `globalThis.`
        if bytes[i..].starts_with(b"globalThis.") {
            let name_start = i + "globalThis.".len();
            // Read the property name.
            let mut name_end = name_start;
            while name_end < bytes.len()
                && (bytes[name_end].is_ascii_alphanumeric() || bytes[name_end] == b'_')
            {
                name_end += 1;
            }
            let name = std::str::from_utf8(&bytes[name_start..name_end]).unwrap_or("").to_string();

            // Scan forward for `=` (assignment) vs `.` (property access) vs
            // `===`/`==`/`+=`/etc. (comparison or compound assignment).
            let mut j = name_end;
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            // Must be a plain `=` followed by a non-`=` character (not `==`,
            // `===`, `+=`, etc.).
            if j < bytes.len() && bytes[j] == b'=' && (j + 1 >= bytes.len() || bytes[j + 1] != b'=') {
                // Copy everything before `globalThis.` into eager.
                eager_parts.push(src[last_copy..i].to_string());

                // Found an assignment. Find the end of the initializer
                // expression using brace counting.
                let mut k = j + 1;
                while k < bytes.len() && bytes[k].is_ascii_whitespace() {
                    k += 1;
                }
                let expr_start = k;

                // Brace-count to find the end of the expression (semicolon
                // at depth 0, not inside strings/comments/regex).
                let mut depth: i32 = 0;
                let mut paren_depth: i32 = 0;
                let mut in_single_str = false;
                let mut in_double_str = false;
                let mut in_template = false;
                let mut in_regex = false;
                let mut backslash = false;
                let mut expr_end = bytes.len();

                while k < bytes.len() {
                    let b = bytes[k];
                    if backslash {
                        backslash = false;
                        k += 1;
                        continue;
                    }
                    if in_single_str {
                        if b == b'\\' { backslash = true; }
                        else if b == b'\'' { in_single_str = false; }
                        k += 1;
                        continue;
                    }
                    if in_double_str {
                        if b == b'\\' { backslash = true; }
                        else if b == b'"' { in_double_str = false; }
                        k += 1;
                        continue;
                    }
                    if in_template {
                        if b == b'\\' { backslash = true; }
                        else if b == b'`' { in_template = false; }
                        else if b == b'$' && k + 1 < bytes.len() && bytes[k + 1] == b'{' {
                            depth += 1;
                            k += 2;
                            continue;
                        }
                        k += 1;
                        continue;
                    }
                    if in_regex {
                        if b == b'\\' { backslash = true; }
                        else if b == b'/' { in_regex = false; }
                        k += 1;
                        continue;
                    }
                    match b {
                        b'{' => { depth += 1; }
                        b'}' => { depth -= 1; if depth < 0 { depth = 0; } }
                        b'(' => { paren_depth += 1; }
                        b')' => { paren_depth -= 1; if paren_depth < 0 { paren_depth = 0; } }
                        b'\'' => { in_single_str = true; }
                        b'"' => { in_double_str = true; }
                        b'`' => { in_template = true; }
                        b'/' => {
                            // Possible regex start: only if at expression start
                            // or after an operator/brace.
                            if k == expr_start || bytes[k-1] == b'(' || bytes[k-1] == b',' ||
                               bytes[k-1] == b'=' || bytes[k-1] == b':' || bytes[k-1] == b'{' {
                                in_regex = true;
                            }
                        }
                        b';' => {
                            if depth == 0 && paren_depth == 0 {
                                expr_end = k + 1; // include the semicolon
                                break;
                            }
                        }
                        _ => {}
                    }
                    k += 1;
                }

                let initializer = src[expr_start..expr_end].trim().to_string();

                // Replace the assignment with `globalThis.NAME = void 0;` so
                // the guard structure is preserved but the initializer is not
                // evaluated. The lazy getter will install the real value later.
                eager_parts.push("globalThis.".to_string());
                eager_parts.push(name.clone());
                eager_parts.push(" = void 0;".to_string());

                assignments.push(DomAssignment { name: name.clone(), initializer });
                last_copy = expr_end;
                i = expr_end;
                continue;
            }
        }
        i += 1;
    }
    // Copy the tail.
    if last_copy < bytes.len() {
        eager_parts.push(src[last_copy..].to_string());
    }

    (eager_parts.concat(), assignments)
}

/// Resident set size of this process, in KiB (matches the W301A metric).
fn rss_kib() -> i64 {
    let statm = std::fs::read_to_string("/proc/self/statm").unwrap_or_default();
    let resident: i64 = statm
        .split_whitespace()
        .nth(1)
        .and_then(|f| f.parse().ok())
        .unwrap_or(0);
    resident * 4 // 4 KiB pages on x86_64
}

/// Eval with a generous timeout so a stub-host-fn loop in the prelude
/// surfaces as `Timeout` instead of hanging the probe.
fn eval_stage(
    ctx: &mut dyn JsContextHandle,
    code: &str,
    filename: &str,
    secs: u64,
) -> Result<Box<dyn jsrt::engine::JsValueHandle>, jsrt::engine::JsError> {
    let out = ctx.eval_with_timeout(code, filename, std::time::Duration::from_secs(secs));
    let _ = ctx.run_jobs();
    out
}

/// Which stages to run (`W303A_STAGES=console,dom,fp,canvas,page`).
fn stage_enabled(name: &str) -> bool {
    match std::env::var_os("W303A_STAGES") {
        Some(list) => list
            .to_string_lossy()
            .split(',')
            .any(|s| s.trim() == name),
        None => true,
    }
}

fn prelude_dir() -> PathBuf {
    std::env::var_os("W303A_PRELUDE_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp/opencode/w303a_preludes"))
}

fn read_prelude(name: &str) -> String {
    let path = prelude_dir().join(name);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()))
}

/// The 20k-node page workload: builds a real DOM tree through the dom
/// prelude's `document` surface when it works, and falls back to an
/// equivalent pure-JS object tree otherwise (so the probe still measures a
/// 20k-node heap either way).
const PAGE_20K: &str = r#"
(function(){
  try {
    const root = document.createElement('div');
    root.id = 'ky-w303a-root';
    for (let i = 0; i < 20000; i++) {
      const el = document.createElement('div');
      el.className = 'node n' + (i % 50);
      el.setAttribute('data-i', String(i));
      el.textContent = 'node ' + i;
      root.appendChild(el);
    }
    const host = document.body || document.documentElement;
    host.appendChild(root);
    return 'dom:' + document.querySelectorAll('.node').length;
  } catch (e) {
    const nodes = new Array(20000);
    for (let i = 0; i < 20000; i++) {
      nodes[i] = { tag: 'div', attrs: { 'class': 'node n' + (i % 50), 'data-i': String(i) },
                   children: [], text: 'node ' + i };
    }
    return 'js:' + nodes.length;
  }
})()
"#;

/// Every `__kyvelix_*` name the dom prelude references — registered as a
/// no-op stub so the prelude's top-level code runs as far as it can (the
/// real browser registers ~86 host fns per world).
fn prelude_host_fn_names(dom_src: &str) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    const PREFIX: &str = "__kyvelix_";
    let bytes = dom_src.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'_' && dom_src[i..].starts_with(PREFIX) {
            let rest = &dom_src[i + PREFIX.len()..];
            let end = rest
                .find(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                .unwrap_or(rest.len());
            let name = format!("{PREFIX}{}", &rest[..end]);
            if !names.contains(&name) {
                names.push(name);
            }
            // Always advance past the whole match (end can be 0 when the
            // prefix is followed by a non-identifier character).
            i += PREFIX.len() + end;
        } else {
            i += 1;
        }
    }
    names
}

fn main() {
    let worlds: usize = std::env::args()
        .nth(1)
        .and_then(|a| a.parse().ok())
        .unwrap_or(1);
    let host_fns: usize = std::env::args()
        .nth(2)
        .and_then(|a| a.parse().ok())
        .unwrap_or(86);
    let lazy_mode = std::env::var("W303A_LAZY").is_ok();

    let console_src = read_prelude("console.js");
    let dom_src = read_prelude("dom.js");
    let fp_src = read_prelude("fp.js");
    let canvas_src = read_prelude("canvas.js");
    let stub_names = prelude_host_fn_names(&dom_src);

    println!("KYVELIX-W303A — per-world memory probe (jsc backend)");
    println!("preludes: console={}B dom={}B fp={}B canvas={}B, {} stub host fns referenced",
             console_src.len(), dom_src.len(), fp_src.len(), canvas_src.len(), stub_names.len());
    println!("worlds={worlds} simulated_host_fns={host_fns} lazy_mode={lazy_mode}");

    let engine = jsrt::backends::jsc::JscEngine::new().expect("system JavaScriptCore");
    let mut prev = rss_kib();

    // Keep every world's runtime + context alive so the numbers are true
    // per-world costs, not allocator-recycling artifacts.
    let mut live_runtimes: Vec<Box<dyn jsrt::engine::JsRuntimeHandle>> = Vec::new();
    let mut live_contexts: Vec<Box<dyn JsContextHandle>> = Vec::new();

    for world in 0..worlds {
        let runtime = engine
            .new_runtime(Default::default())
            .expect("new_runtime");

        if lazy_mode {
            // Lazy mode: use concrete JscRuntime/JscContext to install lazy globals.
            // The dom prelude is NOT evaluated eagerly. Instead, a few commonly-used
            // globals are installed as lazy getters — they compile+allocate only on
            // first access. This demonstrates the per-world memory savings of lazy
            // init: the ~37 MB dom prelude step is avoided entirely until a page
            // actually touches a DOM global.
            let jsc_rt = JscRuntime::new();
            let mut ctx = jsc_rt.new_context_concrete().expect("new_context");

            // Web API registry (console/timer host fns), exactly like cdp.
            let registry = engine.create_web_api_registry();
            registry.register_all(&mut ctx);

            // Simulated host fns.
            for i in 0..host_fns {
                let name = format!("__kyvelix_sim_{i}");
                let _ = ctx.register_fn(&name, 1, Box::new(|_ctx, _args| Ok(serde_json::Value::Null)));
            }
            for name in &stub_names {
                let _ = ctx.register_fn(name, 1, Box::new(|_ctx, _args| Ok(serde_json::Value::Null)));
            }

            let console_out = if stage_enabled("console") {
                eval_stage(&mut ctx, &console_src, "console-prelude.js", 30)
            } else {
                Ok(dummy_handle())
            };
            eprintln!("[w303a] console done: {}", tag(&console_out));

            // No dom prelude evaluation — globals are lazy.
            let dom_lazy_mark = rss_kib();
            eprintln!("[w303a] dom-lazy (no prelude eval) rss={dom_lazy_mark}KiB");

            let lazy_result = ctx.install_lazy_globals_from_source(&dom_src);
            match &lazy_result {
                Ok(n) => eprintln!("[w303a] lazy globals installed: {n}"),
                Err(e) => eprintln!("[w303a] lazy globals ERROR: {e}"),
            }
            let lazy_installed = lazy_result.unwrap_or(0);

            let fp_out = if stage_enabled("fp") {
                eval_stage(&mut ctx, &fp_src, "fingerprint-prelude.js", 30)
            } else {
                Ok(dummy_handle())
            };
            eprintln!("[w303a] fp done: {}", tag(&fp_out));
            let canvas_out = if stage_enabled("canvas") {
                eval_stage(&mut ctx, &canvas_src, "ky-canvas-repair.js", 10)
            } else {
                Ok(dummy_handle())
            };
            eprintln!("[w303a] canvas done: {}", tag(&canvas_out));
            let page_out = if stage_enabled("page") {
                eval_stage(&mut ctx, PAGE_20K, "page-20k.js", 60)
            } else {
                Ok(dummy_handle())
            };
            eprintln!("[w303a] page done: {}", tag(&page_out));

            // Touch lazy globals to measure lazy-init cost (compile+allocate on first access).
            if stage_enabled("dom") {
                let _ = ctx.eval("globalThis.EventTarget; globalThis.Event; globalThis.Node; globalThis.document; globalThis.window;", "touch-lazy.js");
            }

            let now = rss_kib();
            println!(
                "world {}: console={} dom-lazy-installed={} fp={} canvas={} page={} | rss={}KiB (+{} since prev world)",
                world,
                tag(&console_out),
                lazy_installed,
                tag(&fp_out),
                tag(&canvas_out),
                tag(&page_out),
                now,
                now - prev,
            );
            prev = now;

            live_runtimes.push(Box::new(jsc_rt) as Box<dyn JsRuntimeHandle>);
            // Box the concrete context as a trait object for storage.
            live_contexts.push(Box::new(ctx) as Box<dyn JsContextHandle>);
        } else {
            let mut ctx = runtime.new_context().expect("new_context");

            // Web API registry (console/timer host fns), exactly like cdp.
            let registry = engine.create_web_api_registry();
            registry.register_all(&mut *ctx);

            // The rest of cdp's per-world host fns (perf, storage, canvas, gl,
            // media, frame, …) — simulated with trivial closures.
            for i in 0..host_fns {
                let name = format!("__kyvelix_sim_{i}");
                let _ = ctx.register_fn(&name, 1, Box::new(|_ctx, _args| Ok(serde_json::Value::Null)));
            }
            // Stubs for the names the dom prelude actually calls.
            for name in &stub_names {
                let _ = ctx.register_fn(name, 1, Box::new(|_ctx, _args| Ok(serde_json::Value::Null)));
            }

            let console_out = if stage_enabled("console") {
                eval_stage(&mut *ctx, &console_src, "console-prelude.js", 30)
            } else {
                Ok(dummy_handle())
            };
            eprintln!("[w303a] console done: {}", tag(&console_out));
            let dom_out = if stage_enabled("dom") {
                eval_stage(&mut *ctx, &dom_src, "src/prelude.js", 60)
            } else {
                Ok(dummy_handle())
            };
            eprintln!("[w303a] dom done: {}", tag(&dom_out));
            let fp_out = if stage_enabled("fp") {
                eval_stage(&mut *ctx, &fp_src, "fingerprint-prelude.js", 30)
            } else {
                Ok(dummy_handle())
            };
            eprintln!("[w303a] fp done: {}", tag(&fp_out));
            let canvas_out = if stage_enabled("canvas") {
                eval_stage(&mut *ctx, &canvas_src, "ky-canvas-repair.js", 10)
            } else {
                Ok(dummy_handle())
            };
            eprintln!("[w303a] canvas done: {}", tag(&canvas_out));
            let page_out = if stage_enabled("page") {
                eval_stage(&mut *ctx, PAGE_20K, "page-20k.js", 60)
            } else {
                Ok(dummy_handle())
            };
            eprintln!("[w303a] page done: {}", tag(&page_out));

            let now = rss_kib();
            println!(
                "world {}: console={} dom={} fp={} canvas={} page={} | rss={}KiB (+{} since prev world)",
                world,
                tag(&console_out),
                tag(&dom_out),
                tag(&fp_out),
                tag(&canvas_out),
                tag(&page_out),
                now,
                now - prev,
            );
            prev = now;

            live_runtimes.push(runtime);
            live_contexts.push(ctx);
        }
    }

    // First-world attribution: rebuild a second, instrumented world that
    // measures each step (the numbers match world 0 within allocator noise).
    // Skipped under `W303A_ONLY_REALMS` so the realms arm below can be
    // measured from a cold process.
    if std::env::var_os("W303A_ONLY_REALMS").is_none() {
    println!();
    println!("--- step attribution (fresh world, same path) ---");
    let runtime = engine.new_runtime(Default::default()).expect("new_runtime");
    let mut ctx = runtime.new_context().expect("new_context");
    let mut prev = rss_kib();
    let mut mark = |label: &'static str| {
        use std::io::Write;
        let now = rss_kib();
        println!("  {label:<22} rss={now:>8} KiB  delta={:+8} KiB", now - prev);
        let _ = std::io::stdout().flush();
        prev = now;
    };
    mark("baseline");
    let registry = engine.create_web_api_registry();
    registry.register_all(&mut *ctx);
    mark("api-registry");
    for i in 0..host_fns {
        let name = format!("__kyvelix_sim_{i}");
        let _ = ctx.register_fn(&name, 1, Box::new(|_ctx, _args| Ok(serde_json::Value::Null)));
    }
    for name in &stub_names {
        let _ = ctx.register_fn(name, 1, Box::new(|_ctx, _args| Ok(serde_json::Value::Null)));
    }
    mark("host-fns");
    if stage_enabled("console") {
        let _ = eval_stage(&mut *ctx, &console_src, "console-prelude.js", 30);
    }
    mark("console-prelude");
    if stage_enabled("dom") {
        let _ = eval_stage(&mut *ctx, &dom_src, "src/prelude.js", 60);
    }
    mark("dom-prelude");
    if stage_enabled("fp") {
        let _ = eval_stage(&mut *ctx, &fp_src, "fingerprint-prelude.js", 30);
    }
    mark("fp-prelude");
    if stage_enabled("canvas") {
        let _ = eval_stage(&mut *ctx, &canvas_src, "ky-canvas-repair.js", 10);
    }
    mark("canvas-repair");
    let page = if stage_enabled("page") {
        eval_stage(&mut *ctx, PAGE_20K, "page-20k.js", 60)
    } else {
        Ok(dummy_handle())
    };
    mark("page-20k");
    ctx.gc();
    mark("gc");
    println!("  page workload result: {}", tag(&page));
    }

    println!();
    println!("--- all worlds alive ---");
    println!("  {} live contexts, RSS {} KiB", live_contexts.len() + 1, rss_kib());

    // Realms in ONE runtime — models iframe realms, which share the
    // parent's runtime (`shared.runtime.upgrade()` in cdp's
    // `create_frame_context`) and therefore its context group. Structural
    // cost only (registry + a tiny eval, no prelude), directly comparable
    // to the C probe's shared-group arm. `W303A_REALMS=<n>`.
    if let Some(n) = std::env::var_os("W303A_REALMS")
        .and_then(|s| s.to_str().and_then(|s| s.parse::<usize>().ok()))
        .filter(|n| *n > 0)
    {
        let with_prelude = std::env::var_os("W303A_REALM_PRELUDE").is_some();
        let label = if with_prelude {
            "with preludes"
        } else {
            "no prelude"
        };
        // Each arm can run alone (`W303A_REALM_MODE=shared|separate`) so a
        // cold process measures it — running both in one process lets the
        // second arm recycle the first arm's freed pages and under-reports.
        let mode = std::env::var("W303A_REALM_MODE").unwrap_or_else(|_| "both".to_string());

        // Shared group (AFTER): one runtime, N contexts — models iframe
        // realms, which share the parent's runtime and therefore its group.
        if mode != "separate" {
        println!();
        println!("--- {n} realms in ONE runtime (shared group, {label}) ---");
        let runtime = engine.new_runtime(Default::default()).expect("new_runtime");
        let base = rss_kib();
        let mut prev = base;
        let mut keep: Vec<Box<dyn JsContextHandle>> = Vec::new();
        for r in 0..n {
            let mut ctx = runtime.new_context().expect("new_context");
            install_realm(
                &engine,
                &mut *ctx,
                with_prelude,
                &console_src,
                &dom_src,
                &fp_src,
                &canvas_src,
            );
            let now = rss_kib();
            println!("  realm {r}: rss={now:>8} KiB  marginal={:+8} KiB", now - prev);
            prev = now;
            keep.push(ctx);
        }
        let total = rss_kib() - base;
        println!(
            "  total {total:+} KiB for {n} realms (avg {:+} KiB/realm)",
            total / n as i64
        );
        // Keep every realm alive until here so the numbers are true
        // marginal costs, not allocator-recycling artifacts.
        drop(keep);
        drop(runtime);
        }

        // The "before" arm: one runtime (→ one context group) per realm,
        // which is what the pre-W303A code did (`JSGlobalContextCreate`
        // gives every context its own group). Same workload, so the
        // difference is purely the shared group.
        if mode != "shared" {
        println!();
        println!("--- {n} realms in SEPARATE runtimes (own group each, {label}) ---");
        let base = rss_kib();
        let mut prev = base;
        let mut keep_rt: Vec<Box<dyn jsrt::engine::JsRuntimeHandle>> = Vec::new();
        let mut keep_ctx: Vec<Box<dyn JsContextHandle>> = Vec::new();
        for r in 0..n {
            let runtime = engine.new_runtime(Default::default()).expect("new_runtime");
            let mut ctx = runtime.new_context().expect("new_context");
            install_realm(
                &engine,
                &mut *ctx,
                with_prelude,
                &console_src,
                &dom_src,
                &fp_src,
                &canvas_src,
            );
            let now = rss_kib();
            println!("  realm {r}: rss={now:>8} KiB  marginal={:+8} KiB", now - prev);
            prev = now;
            keep_rt.push(runtime);
            keep_ctx.push(ctx);
        }
        let total = rss_kib() - base;
        println!(
            "  total {total:+} KiB for {n} realms (avg {:+} KiB/realm)",
            total / n as i64
        );
        drop(keep_ctx);
        drop(keep_rt);
        }
    }
}

/// The per-realm workload for the realms arms: the Web API registry plus,
/// when `with_prelude` is set, the full prelude set a real iframe realm
/// installs (`install_shim_into_context` → `install_preludes`); otherwise
/// just a tiny eval (the structural-only measurement).
#[allow(clippy::too_many_arguments)]
fn install_realm(
    engine: &jsrt::backends::jsc::JscEngine,
    ctx: &mut dyn JsContextHandle,
    with_prelude: bool,
    console_src: &str,
    dom_src: &str,
    fp_src: &str,
    canvas_src: &str,
) {
    let registry = engine.create_web_api_registry();
    registry.register_all(&mut *ctx);
    if with_prelude {
        let _ = eval_stage(ctx, console_src, "console-prelude.js", 30);
        let _ = eval_stage(ctx, dom_src, "src/prelude.js", 60);
        let _ = eval_stage(ctx, fp_src, "fingerprint-prelude.js", 30);
        let _ = eval_stage(ctx, canvas_src, "ky-canvas-repair.js", 10);
    } else {
        let _ = ctx.eval("var w = 1;", "tiny.js");
    }
}

fn tag(
    r: &Result<Box<dyn jsrt::engine::JsValueHandle>, jsrt::engine::JsError>,
) -> String {
    match r {
        Ok(v) => v.to_display_string(),
        Err(e) => format!("ERR({e})"),
    }
}

/// A placeholder "undefined" result for skipped stages.
fn dummy_handle() -> Box<dyn jsrt::engine::JsValueHandle> {
    struct Undefined;
    impl jsrt::engine::JsValueHandle for Undefined {
        fn to_json(&self) -> serde_json::Value {
            serde_json::Value::Null
        }
        fn to_display_string(&self) -> String {
            "skipped".to_string()
        }
        fn type_tag(&self) -> &'static str {
            "undefined"
        }
        fn subtype(&self) -> Option<&'static str> {
            None
        }
        fn to_remote_object(&self) -> jsrt::protocol::RemoteObject {
            jsrt::protocol::RemoteObject {
                object_type: "undefined".to_string(),
                subtype: None,
                description: Some("skipped".to_string()),
                value: None,
                object_id: None,
            }
        }
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }
    Box::new(Undefined)
}