//! KYVELIX-W385A — world-init bench for the lazy-table split + compat trim.
//!
//! Usage: `KYVELIX_W385A_PRELUDE=<prelude.js> cargo run --release -p jsrt \
//!          --example w385a_init_bench`
//!
//! Read-only diagnostic: reads the prelude, compiles it through the engine
//! seam (so the W385A rewrite runs), reports main-blob size + fresh-world
//! deserialize/execute, then exercises the lazy IDNA + entity tables once.

use jsrt::runtime::{Runtime, RuntimeOptions};
use jsrt::snapshot::PreludeBytecode;
use std::time::Instant;

const CONSOLE_BOOT: &str = r#"
(function () {
  const noop = function () {};
  globalThis.setTimeout = function (cb, d) { return 1; };
  globalThis.clearTimeout = noop;
  globalThis.setInterval = function () { return 1; };
  globalThis.clearInterval = noop;
  globalThis.queueMicrotask = function (cb) {};
  globalThis.requestAnimationFrame = function (cb) { return 1; };
  globalThis.cancelAnimationFrame = noop;
  const c = { log: noop, warn: noop, error: noop, info: noop, debug: noop, trace: noop };
  globalThis.console = c;
})();
"#;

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
            let n = &src[i..j];
            if !names.iter().any(|x| x == n) {
                names.push(n.to_string());
            }
            i = j;
        } else {
            i += 1;
        }
    }
    names
}

fn fresh_ctx(rt: &Runtime, hostfns: &[String]) -> jsrt::Context {
    let mut ctx = rt.new_context().unwrap();
    let _ = ctx.eval_value(CONSOLE_BOOT, "console-boot.js").unwrap();
    let _ = ctx
        .eval_value(
            "globalThis[Symbol.for('kyvelix.internal')] = Object.create(null); 'ok'",
            "setup.js",
        )
        .unwrap();
    for n in hostfns {
        let _ = ctx.register_fn(n, 6, |_c, _a| Ok(serde_json::json!(null)));
    }
    let _ = ctx
        .eval_value(
            "(function(){const I = globalThis[Symbol.for('kyvelix.internal')]; const ns = Object.getOwnPropertyNames(globalThis); for (const n of ns) { if (n.indexOf('__kyvelix_') === 0) { I[n] = globalThis[n]; try { delete globalThis[n]; } catch (_) {} } } })(); 'ok'",
            "mirror.js",
        )
        .unwrap();
    ctx
}

fn main() {
    let path = std::env::var("KYVELIX_W385A_PRELUDE")
        .unwrap_or_else(|_| "crates/cdp/src/prelude.js".to_string());
    let src = std::fs::read_to_string(&path).expect("read prelude");
    let hostfns = hostfn_names(&src);
    let rt = Runtime::with_options(RuntimeOptions::default()).unwrap();
    let mut cctx = rt.new_context().unwrap();
    let t0 = Instant::now();
    let bc = PreludeBytecode::compile(&mut cctx, &src, "dom-prelude.js").expect("compile");
    let compile_ms = t0.elapsed().as_secs_f64() * 1000.0;
    println!(
        "W385A compile={:.1}ms main_blob={}B (source={}B)",
        compile_ms,
        bc.bytecode_len(),
        src.len()
    );
    let mut execs = Vec::new();
    let mut reads = Vec::new();
    let mut verify = String::new();
    for w in 0..5 {
        let mut world = fresh_ctx(&rt, &hostfns);
        let (d, e) = bc.install_timed(&mut world).expect("install");
        reads.push(d as f64 / 1000.0);
        execs.push(e as f64 / 1000.0);
        if w == 0 {
            let v = world
                .eval_value(
                    "(function(){ try { const I = globalThis[Symbol.for('kyvelix.internal')]; const diag = 'load=' + typeof I.__kyvelix_load_lazy_tables + ',gload=' + typeof globalThis.__kyvelix_load_lazy_tables + ',chunk=' + typeof I.__kyLazyTables + ',cache=' + typeof I.__kyLazyTables; return diag; } catch (e) { return 'DIAGERR:' + e; } })()",
                    "w385a-diag.js",
                )
                .map(|v| v.to_display_string())
                .unwrap_or_else(|e| format!("EVALERR:{e}"));
            let v2 = world
                .eval_value(
                    "(function(){ try { const h = new URL('http://m\\u00fcnich.example/').hostname; const p = new DOMParser().parseFromString('<p>&amp; &notin; &#65;</p>', 'text/html'); return h + '|' + (p.body ? p.body.textContent : 'nobody'); } catch (e) { return 'ERR:' + e; } })()",
                    "w385a-verify.js",
                )
                .map(|v| v.to_display_string())
                .unwrap_or_else(|e| format!("EVALERR:{e}"));
            verify = format!("{v} => {v2}");
        }
    }
    let med = |v: &mut Vec<f64>| {
        v.sort_by(|a, b| a.partial_cmp(b).unwrap());
        v[v.len() / 2]
    };
    println!(
        "W385A worlds=5 deserialize_med={:.1}ms execute_med={:.1}ms execute_all={:?} verify={}",
        med(&mut reads),
        med(&mut execs),
        execs.iter().map(|x| format!("{x:.1}")).collect::<Vec<_>>(),
        verify
    );
    
}
