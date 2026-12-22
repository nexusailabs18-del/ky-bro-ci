#![cfg(feature = "backend-jsc")]
//! KYVELIX-W408A — closed-tab retention + memory ledger probe (crates/jsrt only).
//!
//! Modes (`W408A_MODE`):
//!   probe   one cycle: live-context count + heap/RSS after drop, after root.gc
//!   cycles  N sequential create+close, ledger columns (RSS / heap / capacity /
//!           extra / live objects / glibc) with/without the dom prelude
//!
//! Env:
//!   W408A_TABS=<n>        number of create+close cycles (default 20)
//!   W408A_PRELUDE=0|1     install console+dom prelude per world (default 1)
//!   W408A_KEEP_ROOT=0|1   keep a root world alongside cycles (default 1)
//!   KYVELIX_JSC_SHARED_GROUP=0|1 (backend switch, default 1)

use std::path::PathBuf;
use std::time::Instant;

use jsrt::backends::jsc::{live_context_count, JscContext, JscEngine, JscRuntime};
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
    0
}

fn mb(kib: i64) -> f64 {
    kib as f64 / 1024.0
}
fn mb_bytes(bytes: i64) -> f64 {
    bytes as f64 / (1024.0 * 1024.0)
}

#[derive(Default, Clone, Copy)]
struct Snap {
    rss: u64,
    heap: u64,
    cap: u64,
    extra: u64,
    objs: u64,
    uord: u64,
    ford: u64,
    arena: u64,
    live_ctx: usize,
}

fn snap(ctx: Option<&JscContext>) -> Snap {
    let h = ctx.and_then(|c| c.heap_stats()).unwrap_or_default();
    let m = unsafe { mallinfo2() };
    Snap {
        rss: rss_kib(),
        heap: h.heap_size,
        cap: h.heap_capacity,
        extra: h.extra_memory_size,
        objs: h.object_count,
        uord: m.uordblks as u64,
        ford: m.fordblks as u64,
        arena: m.arena as u64,
        live_ctx: live_context_count(),
    }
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

fn load_dom() -> String {
    let path = crate_path("../cdp/src/prelude.js");
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
}

fn load_console() -> String {
    let path = crate_path("../cdp/src/dispatch.rs");
    let src = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    extract_raw_const(&src, "CONSOLE_PRELUDE_SRC").expect("extract CONSOLE_PRELUDE_SRC")
}

fn install(engine: &JscEngine, ctx: &mut JscContext, src: &str, name: &str) {
    let bc = engine
        .compile_prelude(ctx, src, name)
        .unwrap_or_else(|| panic!("compile_prelude({name}) returned None"));
    engine
        .install_prelude(ctx, bc.as_ref(), src)
        .unwrap_or_else(|e| panic!("install_prelude({name}): {e}"));
}

fn build_tab(engine: &JscEngine, rt: &JscRuntime, preludes: Option<(&str, &str)>) -> JscContext {
    let mut ctx = rt.new_context_concrete().expect("context");
    if let Some((console, dom)) = preludes {
        let registry = engine.create_web_api_registry();
        registry.register_all(&mut ctx as &mut dyn JsContextHandle);
        install(engine, &mut ctx, console, "console-prelude.js");
        install(engine, &mut ctx, dom, "dom-prelude.js");
    }
    let _ = ctx.eval(
        "(function(){let a=[];for(let i=0;i<2000;i++){a.push({i:i,s:'x'+i,nested:{v:i}});}\
         globalThis.__w408a_keep=a;return a.length;})()",
        "w408a-page.js",
    );
    ctx
}

fn print_row(label: &str, s: Snap) {
    println!(
        "  {label:<22} rss={:7.2}MB heap={:6.2}MB cap={:6.2}MB extra={:5.2}MB objs={:>7} \
         uord={:6.2}MB ford={:6.2}MB arena={:6.2}MB live_ctx={}",
        mb(s.rss as i64),
        mb_bytes(s.heap as i64),
        mb_bytes(s.cap as i64),
        mb_bytes(s.extra as i64),
        s.objs,
        mb_bytes(s.uord as i64),
        mb_bytes(s.ford as i64),
        mb_bytes(s.arena as i64),
        s.live_ctx
    );
}

fn main() {
    let mode = std::env::var("W408A_MODE").unwrap_or_else(|_| "cycles".into());
    let n: usize = std::env::var("W408A_TABS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(20);
    let use_prelude = std::env::var("W408A_PRELUDE").map(|v| v != "0").unwrap_or(true);
    let keep_root = std::env::var("W408A_KEEP_ROOT").map(|v| v != "0").unwrap_or(true);
    let dom = use_prelude.then(load_dom);
    let console = use_prelude.then(load_console);
    let preludes = console.as_deref().zip(dom.as_deref());
    let shared = std::env::var("KYVELIX_JSC_SHARED_GROUP").unwrap_or_else(|_| "1".into());
    println!(
        "W408A mode={mode} n={n} prelude={} keep_root={keep_root} shared_group={shared} \
         sync_gc={} gc_on_teardown={}",
        if use_prelude { 1 } else { 0 },
        std::env::var("KYVELIX_JSC_SYNC_GC").unwrap_or_else(|_| "default(on)".into()),
        std::env::var("KYVELIX_JSC_GC_ON_TEARDOWN").unwrap_or_else(|_| "default(on)".into()),
    );
    let engine = JscEngine::new().expect("engine");
    let rt = JscRuntime::new();
    let base = snap(None);
    print_row("base", base);
    let mut root = keep_root.then(|| rt.new_context_concrete().expect("root"));
    let after_vm = snap(root.as_ref());
    print_row("vm+root", after_vm);

    if mode == "probe" {
        let mut ctx = build_tab(&engine, &rt, preludes);
        print_row("open", snap(Some(&ctx)));
        drop(ctx);
        print_row("after_drop", snap(root.as_ref()));
        if let Some(root) = root.as_mut() {
            root.gc();
            print_row("after_root_gc", snap(Some(root)));
        }
        if let Some(root) = root.take() {
            drop(root);
        }
        print_row("after_root_drop", snap(None));
        unsafe { malloc_trim(0) };
        print_row("after_trim", snap(None));
        return;
    }

    let mut rss_at_10 = 0u64;
    let mut first_close: Option<Snap> = None;
    let mut last_close = after_vm;
    let t0 = Instant::now();
    for i in 0..n {
        let mut ctx = build_tab(&engine, &rt, preludes);
        let opened = snap(Some(&ctx));
        // The root world yields the group heap counters even without root.
        let counters_ctx = root.as_ref();
        drop(ctx);
        let closed = snap(counters_ctx);
        if first_close.is_none() {
            first_close = Some(closed);
        }
        if i == 9 || i + 1 == n {
            println!(
                "  cycle {:<3} open_rss={:7.2}MB open_heap={:6.2}MB open_objs={:>7} closed_heap={:6.2}MB closed_objs={:>7} rss={:7.2}MB live_ctx={}",
                i,
                mb(opened.rss as i64),
                mb_bytes(opened.heap as i64),
                opened.objs,
                mb_bytes(closed.heap as i64),
                closed.objs,
                mb(closed.rss as i64),
                closed.live_ctx
            );
        }
        if i == 9 {
            rss_at_10 = closed.rss;
        }
        last_close = closed;
    }
    println!("  elapsed={:.1}ms", t0.elapsed().as_secs_f64() * 1000.0);
    print_row("last_close", last_close);
    let pre_final = snap(root.as_ref());
    if let Some(root) = root.as_mut() {
        root.gc();
        print_row("root_gc", snap(Some(root)));
    }
    if let Some(root) = root.take() {
        drop(root);
    }
    let after_all = snap(None);
    print_row("all_dropped", after_all);
    unsafe { malloc_trim(0) };
    let after_trim = snap(None);
    print_row("after_trim", after_trim);
    let f = first_close.unwrap_or(last_close);
    println!(
        "  summary: cycles={n} rss_10_to_last={:+.2}MB first_close_to_last={:+.2}MB \
         heap_retained_vs_base={:+.2}MB baseline_rss={:.2}MB final_rss={:.2}MB \
         residual_vs_base={:+.2}MB cap_headroom={:.2}MB glibc_free={:.2}MB",
        mb(last_close.rss as i64 - rss_at_10 as i64),
        mb(last_close.rss as i64 - f.rss as i64),
        mb_bytes(last_close.heap as i64 - base.heap as i64),
        mb(base.rss as i64),
        mb(after_trim.rss as i64),
        mb(after_trim.rss as i64 - base.rss as i64),
        mb_bytes(last_close.cap as i64 - last_close.heap as i64),
        mb_bytes(after_trim.ford as i64),
    );
}
