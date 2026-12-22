//! KYVELIX-W275A — real dom-prelude per-world cost probe.
//!
//! Loads the actual `crates/cdp/src/prelude.js`, installs the minimal
//! console/timer bootstrap that cdp installs ahead of it, registers stub
//! host fns on `__kyInt`, installs the prelude through the process-wide
//! bytecode cache, and reports the FULL per-world heap breakdown.
//!
//! A/B the STRIP_SOURCE default with `KYVELIX_PRELUDE_STRIP_SOURCE=0`
//! (see `jsrt::snapshot::DEFAULT_WRITE_FLAGS`).

use jsrt::runtime::{MemoryUsage, Runtime, RuntimeOptions};
use jsrt::snapshot::PreludeCache;

fn kib(b: i64) -> f64 {
    b as f64 / 1024.0
}

fn show(tag: &str, u: &MemoryUsage) {
    println!(
        "  {tag}:\n    heap={:.1}KiB malloc_count={} mem_used={:.1}KiB({})\n    atoms={:.1}KiB({}) str={:.1}KiB({}) obj={:.1}KiB({})\n    prop={:.1}KiB({}) shape={:.1}KiB({})\n    js_func={:.1}KiB({}) js_func_code={:.1}KiB({}) pc2line={:.1}KiB({}) c_func={}\n    array={} fast_array={}(elems {}) binary={:.1}KiB({})",
        kib(u.malloc_size),
        u.malloc_count,
        kib(u.memory_used_size),
        u.memory_used_count,
        kib(u.atom_size), u.atom_count,
        kib(u.str_size), u.str_count,
        kib(u.obj_size), u.obj_count,
        kib(u.prop_size), u.prop_count,
        kib(u.shape_size), u.shape_count,
        kib(u.js_func_size), u.js_func_count,
        kib(u.js_func_code_size), u.js_func_count,
        kib(u.js_func_pc2line_size), u.js_func_pc2line_count,
        u.c_func_count,
        u.array_count,
        u.fast_array_count, u.fast_array_elements,
        kib(u.binary_object_size), u.binary_object_count,
    );
}

fn delta(tag: &str, before: &MemoryUsage, after: &MemoryUsage) {
    println!(
        "  => {tag}: heap {:+.1}KiB | atoms {:+.1}KiB({}) str {:+.1}KiB({}) obj {:+.1}KiB({}) prop {:+.1}KiB({}) shape {:+.1}KiB({}) jsfunc {:+.1}KiB({}) jsfunccode {:+.1}KiB({}) pc2line {:+.1}KiB({}) cfunc {} binary {:+.1}KiB({})",
        kib(after.malloc_size - before.malloc_size),
        kib(after.atom_size - before.atom_size), after.atom_count - before.atom_count,
        kib(after.str_size - before.str_size), after.str_count - before.str_count,
        kib(after.obj_size - before.obj_size), after.obj_count - before.obj_count,
        kib(after.prop_size - before.prop_size), after.prop_count - before.prop_count,
        kib(after.shape_size - before.shape_size), after.shape_count - before.shape_count,
        kib(after.js_func_size - before.js_func_size), after.js_func_count - before.js_func_count,
        kib(after.js_func_code_size - before.js_func_code_size), after.js_func_count - before.js_func_count,
        kib(after.js_func_pc2line_size - before.js_func_pc2line_size), after.js_func_pc2line_count - before.js_func_pc2line_count,
        after.c_func_count - before.c_func_count,
        kib(after.binary_object_size - before.binary_object_size), after.binary_object_count - before.binary_object_count,
    );
}

/// Extract distinct `__kyvelix_*` identifiers from prelude source.
fn hostfn_names(src: &str) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    let bytes = src.as_bytes();
    let needle = b"__kyvelix_";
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

/// The console/timer bootstrap cdp installs ahead of the dom prelude
/// (cdp/src/dispatch.rs: "Inject console prelude (defines console.log,
/// setTimeout, etc. calling host functions)").
const CONSOLE_BOOT: &str = r#"
(function () {
  const noop = function () {};
  globalThis.setTimeout = function (cb, d) { if (typeof cb === 'function') { try { cb(); } catch (e) {} } return 1; };
  globalThis.clearTimeout = noop;
  globalThis.setInterval = function () { return 1; };
  globalThis.clearInterval = noop;
  globalThis.queueMicrotask = function (cb) { if (typeof cb === 'function') { try { cb(); } catch (e) {} } };
  globalThis.requestAnimationFrame = function (cb) { if (typeof cb === 'function') { try { cb(); } catch (e) {} } return 1; };
  globalThis.cancelAnimationFrame = noop;
  globalThis.requestIdleCallback = function (cb) { if (typeof cb === 'function') { try { cb(); } catch (e) {} } return 1; };
  globalThis.cancelIdleCallback = noop;
  const c = { log: noop, warn: noop, error: noop, info: noop, debug: noop, trace: noop, dir: noop, group: noop, groupEnd: noop, table: noop, time: noop, timeEnd: noop, timeLog: noop, assert: noop, count: noop, clear: noop };
  globalThis.console = c;
})();
"#;

fn main() {
    let path = std::env::var("KYVELIX_W275A_PRELUDE_PATH")
        .unwrap_or_else(|_| "crates/cdp/src/prelude.js".to_string());
    let src = match std::fs::read_to_string(&path) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("cannot read prelude at {path}: {e}");
            std::process::exit(2);
        }
    };
    let names = hostfn_names(&src);
    println!("# real prelude: {path} ({} bytes, {} host-fn names)", src.len(), names.len());

    let rt = Runtime::with_options(RuntimeOptions {
        memory_limit: 0,
        ..RuntimeOptions::default()
    })
    .unwrap();
    rt.set_prop_source_loc(true);

    let base = rt.used_memory();
    show("baseline (runtime)", &base);

    let mut ctx = rt.new_context().unwrap();
    let after_ctx = rt.used_memory();
    show("+new_context (intrinsics+shims)", &after_ctx);
    delta("new_context", &base, &after_ctx);

    // console/timer bootstrap first (as cdp does)
    let boot = ctx.eval_value(CONSOLE_BOOT, "console-boot.js").unwrap();
    drop(boot);
    let after_boot = rt.used_memory();
    delta("console bootstrap", &after_ctx, &after_boot);

    // Register the host fns the prelude reaches through `__kyInt`.
    let setup = format!(
        "globalThis[Symbol.for('kyvelix.internal')] = Object.create(null); 'ok'"
    );
    let s = ctx.eval_value(&setup, "setup.js").unwrap();
    drop(s);
    for n in &names {
        let _ = ctx.register_fn(n, 6, |_c, _a| Ok(serde_json::json!(null)));
    }
    // Mirror them onto __kyInt the way cdp's host-fn registration does.
    let mirror = format!(
        "(function(){{const I = globalThis[Symbol.for('kyvelix.internal')]; const ns = Object.getOwnPropertyNames(globalThis); for (const n of ns) {{ if (n.indexOf('__kyvelix_') === 0) {{ I[n] = globalThis[n]; try {{ delete globalThis[n]; }} catch (_) {{}} }} }} }})(); 'ok'"
    );
    let m = ctx.eval_value(&mirror, "mirror.js").unwrap();
    drop(m);
    let after_host = rt.used_memory();
    delta(&format!("+{} host fns", names.len()), &after_boot, &after_host);

    // Compile once through the process-wide cache, then install.
    let bc = {
        let mut compiler = rt.new_context().unwrap();
        match PreludeCache::shared().get_or_compile(&mut compiler, &src, "dom-prelude.js") {
            Ok(bc) => bc,
            Err(e) => {
                eprintln!("compile failed: {e}");
                std::process::exit(3);
            }
        }
    };
    println!("  compiled bytecode: {} KiB", bc.bytecode_len() / 1024);
    match bc.install(&mut ctx) {
        Ok(()) => {}
        Err(e) => {
            eprintln!("INSTALL FAILED: {e}");
            std::process::exit(4);
        }
    }
    let after_prelude = rt.used_memory();
    show("+prelude install", &after_prelude);
    delta("prelude install", &after_host, &after_prelude);

    // A 20k-node page.
    let page = r#"(function(){function mk(i){return {nodeType:1,id:'n'+i,className:'c'+(i%13),children:[],attrs:{'data-i':i},style:{color:'red'},listener:function(){return i;}};}const roots=[];for(let r=0;r<20;r++){const root=mk(r);let cur=root;for(let i=1;i<1000;i++){const c=mk(i);cur.children.push(c);cur=c;}roots.push(root);}globalThis.__page=roots;return 20000;})()"#;
    let out = ctx.eval_value(page, "page.js").unwrap();
    println!("  page -> {}", out.to_display_string());
    drop(out);
    let after_page = rt.used_memory();
    delta("page", &after_prelude, &after_page);

    println!(
        "\n  TOTAL world: {:.1}KiB | ctx+shims {:.1}KiB | console {:.1}KiB | hostfns {:.1}KiB | prelude {:.1}KiB | page {:.1}KiB",
        kib(after_page.malloc_size - base.malloc_size),
        kib(after_ctx.malloc_size - base.malloc_size),
        kib(after_boot.malloc_size - after_ctx.malloc_size),
        kib(after_host.malloc_size - after_boot.malloc_size),
        kib(after_prelude.malloc_size - after_host.malloc_size),
        kib(after_page.malloc_size - after_prelude.malloc_size),
    );
}