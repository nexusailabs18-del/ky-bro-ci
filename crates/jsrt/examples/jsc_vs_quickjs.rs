//! KYVELIX-W279A-FU — QuickJS vs JavaScriptCore micro-benchmark.
//!
//! Runs the same four workloads through the engine-agnostic seam
//! (`JsEngine` → `JsRuntimeHandle` → `JsContextHandle`) on both backends
//! and prints a side-by-side table. This is the evidence behind the
//! "JSC is an integration-verification backend, not the scale backend"
//! claim in the direction-change notes: it shows where JSC wins (parse,
//! regex, object churn) and where QuickJS wins (tight numeric loops).
//!
//! Run with:
//! ```text
//! RUSTFLAGS="-C link-arg=-fuse-ld=lld -C target-feature=+sse2,+sse3,+ssse3,+sse4.1,+sse4.2,+avx,+avx2" \
//!   cargo run -p jsrt --release --features backend-jsc --example jsc_vs_quickjs
//! ```
//!
//! (`+crt-static` must be dropped: a shared system library cannot be
//! linked into a fully static binary — see `build.rs`.)

use std::time::Instant;

use jsrt::engine::{JsContextHandle, JsEngine, JsRuntimeHandle};

/// One benchmark row. `code` is a function body that must `return` a
/// number (a bare trailing expression is *not* a function's return value
/// in any engine).
struct Row {
    name: &'static str,
    code: String,
    iterations: usize,
}

fn rows() -> Vec<Row> {
    // A ~180 KB JSON document, rebuilt deterministically each iteration so
    // the parse cost is paid every time (no result caching in either engine).
    let mut doc = String::from("{\"items\":[");
    for i in 0..4000 {
        if i > 0 {
            doc.push(',');
        }
        doc.push_str(&format!(
            "{{\"id\":{i},\"name\":\"item-{i}\",\"tags\":[\"a\",\"b\",\"c\"],\
             \"score\":{}.{},\"ok\":{}}}",
            i % 97,
            i % 13,
            i % 2 == 0
        ));
    }
    doc.push_str("]}");
    let doc_literal = serde_json::to_string(&doc).expect("doc is valid JSON");

    vec![
        Row {
            name: "json.parse (180 KB doc)",
            code: format!("return JSON.parse({doc_literal}).items.length;"),
            iterations: 60,
        },
        Row {
            name: "tight loop (5M adds)",
            code: "let s = 0; for (let i = 0; i < 5000000; i++) { s += i; } return s;".to_string(),
            iterations: 3,
        },
        Row {
            name: "regex scan (1 MB text)",
            code: r#"
                let text = "";
                for (let i = 0; i < 20000; i++) text += "row-" + i + "-" + (i * 7) + "\n";
                const re = /(\d+)-(\d+)/g;
                let n = 0, m;
                while ((m = re.exec(text)) !== null) { n += m[1].length + m[2].length; }
                return n;
            "#
            .to_string(),
            iterations: 5,
        },
        Row {
            name: "object churn (200K allocs)",
            code: r#"
                function mk(i) {
                    return { id: i, name: "n" + i, tags: [i, i + 1], nested: { a: i, b: i * 2 } };
                }
                let acc = 0;
                for (let i = 0; i < 200000; i++) { const o = mk(i); acc += o.nested.b; }
                return acc;
            "#
            .to_string(),
            iterations: 5,
        },
    ]
}

/// Run every row on one backend; returns `(name, per_iteration_seconds)`.
fn run_backend(engine: &dyn JsEngine, rows: &[Row]) -> Vec<(&'static str, f64)> {
    let runtime = engine
        .new_runtime(Default::default())
        .expect("new_runtime for benchmark backend");
    let mut ctx = runtime.new_context().expect("new_context for benchmark");
    // Warm up: first-eval cost includes lazy internal initialization.
    ctx.eval("1 + 1", "warmup.js").expect("warmup eval");

    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        // Each row is wrapped in an IIFE so its `let`/`function` bindings
        // are fresh per iteration (top-level `let` would redeclare).
        let code = format!("(function() {{\n{}\n}})()", row.code);
        // One correctness check so a silently-broken workload cannot win.
        let probe = ctx
            .eval(&code, "bench.js")
            .unwrap_or_else(|e| panic!("{}: first eval failed: {e}", row.name));
        let value = probe.to_json().as_f64().unwrap_or(f64::NAN);
        assert!(
            value.is_finite() && value != 0.0,
            "{}: workload returned a non-numeric/zero result ({value})",
            row.name
        );

        let start = Instant::now();
        for _ in 0..row.iterations {
            let v = ctx
                .eval(&code, "bench.js")
                .unwrap_or_else(|e| panic!("{}: eval failed: {e}", row.name));
            std::hint::black_box(v.to_json());
        }
        let elapsed = start.elapsed().as_secs_f64();
        out.push((row.name, elapsed / row.iterations as f64));
    }
    out
}

fn main() {
    let rows = rows();

    let quickjs = jsrt::backends::quickjs::QuickJsEngine;
    let jsc = jsrt::backends::jsc::JscEngine::new()
        .expect("JscEngine::new — system JavaScriptCore must be present");

    let q = run_backend(&quickjs, &rows);
    let j = run_backend(&jsc, &rows);

    println!();
    println!("KYVELIX-W279A-FU — QuickJS vs JavaScriptCore (per-iteration, lower is better)");
    println!("{}", "=".repeat(78));
    println!(
        "{:<26} {:>13} {:>13} {:>11}",
        "workload", "quickjs (ms)", "jsc (ms)", "jsc/qjs"
    );
    println!("{}", "-".repeat(78));
    for ((name, qs), (_, js)) in q.iter().zip(j.iter()) {
        println!(
            "{:<26} {:>13.4} {:>13.4} {:>10.2}x",
            name,
            qs * 1e3,
            js * 1e3,
            js / qs
        );
    }
    println!("{}", "=".repeat(78));
    println!(
        "quickjs {} / jsc {} — per-iteration mean over the iteration counts above",
        quickjs.name(),
        jsc.name()
    );
}