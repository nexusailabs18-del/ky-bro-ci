//! KYVELIX-W412A — QuickJS world-init phase profile on the shipped split
//! prelude artifact.
//!
//! Read-only diagnostic. It reads the checked-in W392A artifact
//! (`crates/cdp/src/prelude_split_bc.bin`), verifies its source footer, then
//! measures, per fresh context:
//!   * VM/runtime create (`JS_NewRuntime`);
//!   * context create (intrinsics + W82C engine shims);
//!   * main-prelude install: `JS_ReadObject` + `JS_EvalFunction`;
//!   * first lazy-table use: the artifact chunk `JS_ReadObject` +
//!     `JS_EvalFunction`, triggered by the first URL/entity read;
//!   * world RSS delta.
//!
//! Usage:
//!   KYVELIX_W412A_PRELUDE=... KYVELIX_W412A_ARTIFACT=... \
//!     cargo run --release -p jsrt --example w412a_world_profile
//!
//! Never writes to the repo.

use jsrt::runtime::{Runtime, RuntimeOptions};
use jsrt::snapshot::PreludeBytecode;
use std::sync::{Arc, Mutex};
use std::time::Instant;

const HEADER: usize = 24;
const FOOTER_FIXED: usize = 28;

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

fn u32_le(b: &[u8]) -> u32 {
    u32::from_le_bytes([b[0], b[1], b[2], b[3]])
}
fn u64_le(b: &[u8]) -> u64 {
    u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]])
}

fn rss_mb() -> f64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("VmRSS:"))
                .and_then(|l| l.split_whitespace().nth(1).map(str::to_string))
        })
        .and_then(|v| v.parse::<f64>().ok())
        .map(|kb| kb / 1024.0)
        .unwrap_or(0.0)
}

fn med(mut v: Vec<f64>) -> f64 {
    if v.is_empty() {
        return 0.0;
    }
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    v[v.len() / 2]
}

fn main() {
    let _ = FOOTER_FIXED;
    let prelude_path = std::env::var("KYVELIX_W412A_PRELUDE")
        .unwrap_or_else(|_| "crates/cdp/src/prelude.js".to_string());
    let artifact_path = std::env::var("KYVELIX_W412A_ARTIFACT")
        .unwrap_or_else(|_| "crates/cdp/src/prelude_split_bc.bin".to_string());
    let worlds: usize = std::env::var("KYVELIX_W412A_WORLDS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(5);
    let source = std::fs::read_to_string(&prelude_path).expect("read prelude source");
    let artifact = std::fs::read(&artifact_path).expect("read split artifact");
    assert_eq!(&artifact[..8], b"KYSB392A", "artifact magic");
    assert_eq!(u32_le(&artifact[8..12]), 2, "artifact version");
    let main_len = u32_le(&artifact[12..16]) as usize;
    let chunk_len = u32_le(&artifact[16..20]) as usize;
    let main_end = HEADER + main_len;
    let chunk_end = main_end + chunk_len;
    let source_len = u64_le(&artifact[chunk_end..chunk_end + 8]);
    let source_hash = u64_le(&artifact[chunk_end + 8..chunk_end + 16]);
    let split_flags = u32_le(&artifact[chunk_end + 16..chunk_end + 20]);
    let write_flags = u32_le(&artifact[chunk_end + 20..chunk_end + 24]);
    let engine_len = u32_le(&artifact[chunk_end + 24..chunk_end + 28]) as usize;
    let engine = String::from_utf8_lossy(&artifact[chunk_end + 28..chunk_end + 28 + engine_len]);
    assert_eq!(source_len as usize, source.len(), "artifact source length");
    assert_eq!(source_hash, jsrt::prelude_source_hash(&source), "artifact source hash");
    let main = artifact[HEADER..main_end].to_vec();
    let chunk = Arc::new(artifact[main_end..chunk_end].to_vec());
    println!(
        "W412A artifact main={main_len}B chunk={chunk_len}B split_flags=0x{split_flags:x} write_flags=0x{write_flags:x} engine={engine} source={}B",
        source.len()
    );

    let t_vm = Instant::now();
    let rt = Runtime::with_options(RuntimeOptions::default()).expect("runtime");
    let vm_ms = t_vm.elapsed().as_secs_f64() * 1000.0;
    let rss0 = rss_mb();

    let mut ctx_ms_v = Vec::new();
    let mut read_v = Vec::new();
    let mut total_v = Vec::new();
    let mut first_use_v = Vec::new();
    let mut chunk_host_v = Vec::new();
    let mut rss_world_v = Vec::new();
    let mut verify = String::new();

    for w in 0..worlds {
        let rss_before = rss_mb();
        let t_ctx = Instant::now();
        let mut world = rt.new_context().expect("context");
        ctx_ms_v.push(t_ctx.elapsed().as_secs_f64() * 1000.0);
        let _ = world.eval_value(CONSOLE_BOOT, "console-boot.js").expect("console boot");
        let _ = world
            .eval_value(
                "globalThis[Symbol.for('kyvelix.internal')] = Object.create(null); 'ok'",
                "setup.js",
            )
            .expect("registry setup");

        // cdp's artifact path registers this host fn before the main blob;
        // it installs the precompiled lazy chunk on first table access.
        let chunk_for_fn = Arc::clone(&chunk);
        let chunk_times = Arc::new(Mutex::new(Vec::<u128>::new()));
        let chunk_times_for_fn = Arc::clone(&chunk_times);
        world
            .register_fn(
                "__kyvelix_load_lazy_tables",
                0,
                move |c, _args| {
                    let t = Instant::now();
                    c.eval_bytecode(&chunk_for_fn, "<kyvelix-lazy-tables>")
                        .map_err(|e| e.to_string())?;
                    chunk_times_for_fn
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(t.elapsed().as_micros());
                    Ok(serde_json::Value::Null)
                },
            )
            .expect("register lazy host");

        let blob = PreludeBytecode::from_blob(main.clone(), "dom-prelude.js");
        // Split attribution: `deserialize_only` isolates `JS_ReadObject`.
        let read_us = blob.deserialize_only(&mut world).expect("deserialize main");
        read_v.push(read_us as f64 / 1000.0);
        // Actual production path: `Context::eval_bytecode` (affinity +
        // install GC-threshold guard + JS_ReadObject + JS_EvalFunction).
        let t_total = Instant::now();
        let _ = world
            .eval_bytecode(&main, "dom-prelude.js")
            .expect("install main");
        total_v.push(t_total.elapsed().as_secs_f64() * 1000.0);

        let absent = world
            .eval_value(
                "(function(){try{const I=globalThis[Symbol.for('kyvelix.internal')];return typeof (I&&I.__kyLazyTables);}catch(e){return 'ERR:'+e}})()",
                "w412a-absent.js",
            )
            .map(|v| v.to_display_string())
            .unwrap_or_else(|e| format!("EVALERR:{e}"));
        let t_use = Instant::now();
        let out = world
            .eval_value(
                "(function(){try{const h=new URL('http://m\\u00fcnich.example/').hostname;const p=new DOMParser().parseFromString('<p>&amp; &notin; &#65;</p>','text/html');return h+'|'+(p.body?p.body.textContent:'nobody');}catch(e){return 'ERR:'+e}})()",
                "w412a-first-use.js",
            )
            .map(|v| v.to_display_string())
            .unwrap_or_else(|e| format!("EVALERR:{e}"));
        first_use_v.push(t_use.elapsed().as_secs_f64() * 1000.0);
        if w == 0 {
            verify = format!("absent_before={absent} result={out}");
        }
        let host = chunk_times
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .first()
            .copied()
            .unwrap_or(0) as f64
            / 1000.0;
        chunk_host_v.push(host);
        rss_world_v.push(rss_mb() - rss_before);
        drop(world);
    }

    println!(
        "W412A vm_create={vm_ms:.2}ms context_create_med={:.2}ms (first={:.2}) main_deserialize_med={:.2}ms main_total_med={:.2}ms main_exec_est={:.2}ms first_use_chunk_med={:.2}ms chunk_host_med={:.2}ms rss/world_med={:.2}MB rss_total={:.2}MB",
        med(ctx_ms_v.clone()),
        ctx_ms_v.first().copied().unwrap_or(0.0),
        med(read_v.clone()),
        med(total_v.clone()),
        (med(total_v.clone()) - med(read_v.clone())).max(0.0),
        med(first_use_v.clone()),
        med(chunk_host_v.clone()),
        med(rss_world_v.clone()),
        rss_mb() - rss0
    );
    println!("W412A per-world context={ctx_ms_v:?} read={read_v:?} total={total_v:?} first_use={first_use_v:?} chunk_host={chunk_host_v:?}");
    println!("W412A verify {verify}");
}