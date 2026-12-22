//! KYVELIX-W452A — QuickJS navigation serialization breakdown (crates/jsrt only).
//!
//! Testkit-free micro-benchmark of every jsrt-owned serialization stage on the
//! navigation path:
//!   * Rust JSON-escape of the HTML payload (`serde_json::to_string`)
//!   * QuickJS eval of the `__kyvelix_load_document`-shaped source (HTML
//!     embedded as a JSON string literal)
//!   * host-fn JSON string round-trip (JS `JSON.stringify` -> arg copy ->
//!     `serde_json::from_str` -> reply `json_to_js`)
//!   * `JsValue::to_json` on large strings / objects
//!   * `json_to_js` on large JSON objects (host-fn reply)
//!
//! Fixtures: HN 32 KB, GitHub 130 KB, large 1 MB (from /tmp/opencode/w425a-fixtures
//! when present, else synthetic). Read-only; no repo temp files.

use std::time::Instant;

use jsrt::runtime::Runtime;

fn fixture(path: &str, fallback: &str) -> String {
    std::fs::read_to_string(path).unwrap_or_else(|_| fallback.to_string())
}

fn synth_html(bytes: usize) -> String {
    let mut s = String::with_capacity(bytes + 256);
    s.push_str("<!doctype html><html><head><title>w452a</title></head><body>");
    let mut i = 0usize;
    while s.len() < bytes {
        s.push_str(&format!(
            "<div class=\"row item-{i}\" data-id=\"{i}\" style=\"display:block\"><a href=\"/item/{i}?q=\\\"x\\\"\">Item {i}</a><span>text {i}</span></div>"
        ));
        i += 1;
    }
    s.push_str("</body></html>");
    s
}

fn dom_json(nodes: usize) -> String {
    let mut s = String::with_capacity(nodes * 96);
    s.push_str("{\"nodes\":[");
    for i in 0..nodes {
        if i > 0 {
            s.push(',');
        }
        s.push_str(&format!(
            "{{\"t\":1,\"n\":\"div\",\"a\":{{\"class\":\"c{i}\",\"id\":\"n{i}\"}},\"c\":[]}}"
        ));
    }
    s.push_str("],\"targets\":[0]}");
    s
}

fn ms(d: std::time::Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

/// Process CPU time (ns resolution) — stable under concurrent host load.
fn cpu_ms() -> f64 {
    #[cfg(unix)]
    unsafe {
        let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
        libc::clock_gettime(libc::CLOCK_PROCESS_CPUTIME_ID, &mut ts);
        ts.tv_sec as f64 * 1000.0 + ts.tv_nsec as f64 / 1e6
    }
    #[cfg(not(unix))]
    {
        use std::sync::OnceLock;
        static T0: OnceLock<std::time::Instant> = OnceLock::new();
        T0.get_or_init(std::time::Instant::now).elapsed().as_secs_f64() * 1000.0
    }
}

fn main() {
    let hn = fixture("/tmp/opencode/w425a-fixtures/hn/index.html", "<html><body>hn</body></html>");
    let gh = fixture("/tmp/opencode/w425a-fixtures/github/index.html", "<html><body>gh</body></html>");
    let large = fixture("/tmp/opencode/w425a-fixtures/large/index.html", "");
    let large = if large.len() > 200_000 { large } else { synth_html(1_015_704) };
    let fixtures: [(&str, &str); 3] = [("hn", &hn), ("github", &gh), ("large", &large)];

    println!("== W452A serialization breakdown (QuickJS, release) ==");
    println!("fixture | html_bytes | json_escape_ms | eval_load_doc_ms | eval_plain_ms | json_parse_ms");

    let rt = Runtime::new().expect("runtime");
    let mut ctx = rt.new_context().expect("context");

    // Host fns mirroring the cdp bridge shapes.
    let _ = ctx.register_fn(
        "__bench_echo_str",
        1,
        Box::new(|_c: &mut jsrt::Context, args: &[jsrt::JsValue]| {
            let s = args.first().map(|a| a.to_display_string()).unwrap_or_default();
            Ok(serde_json::Value::String(s))
        }),
    );
    let _ = ctx.register_fn(
        "__bench_echo_json",
        1,
        Box::new(|_c: &mut jsrt::Context, args: &[jsrt::JsValue]| {
            let s = args.first().map(|a| a.to_display_string()).unwrap_or_default();
            let v: serde_json::Value = serde_json::from_str(&s).unwrap_or(serde_json::Value::Null);
            Ok(v)
        }),
    );
    let _ = ctx.register_fn(
        "__bench_echo_json_str",
        1,
        Box::new(|_c: &mut jsrt::Context, args: &[jsrt::JsValue]| {
            let s = args.first().map(|a| a.to_display_string()).unwrap_or_default();
            let v: serde_json::Value = serde_json::from_str(&s).unwrap_or(serde_json::Value::Null);
            Ok(serde_json::Value::String(serde_json::to_string(&v).unwrap_or_default()))
        }),
    );
    let big_obj: serde_json::Value = serde_json::from_str(&dom_json(10_000)).unwrap();
    let big_obj2 = big_obj.clone();
    let _ = ctx.register_fn(
        "__bench_big_obj",
        0,
        Box::new(move |_c: &mut jsrt::Context, _args: &[jsrt::JsValue]| Ok(big_obj2.clone())),
    );

    for (name, html) in fixtures {
        let t0 = Instant::now();
        let js = serde_json::to_string(html).unwrap();
        let escape_ms = ms(t0.elapsed());

        // load_document_eval shape: HTML embedded as a JSON string literal.
        let code = format!(
            "(function(h){{ return h.length; }})({})",
            js
        );
        let t1 = Instant::now();
        let r = ctx.eval_value(&code, "load-document-shape").expect("eval");
        let eval_ms = ms(t1.elapsed());
        let _ = r.to_json();

        // Plain eval of a same-size script (no giant string literal) for baseline.
        let plain = format!("(function(){{ var s = '{}'; return s.length; }})()", "x".repeat(html.len()));
        let t2 = Instant::now();
        let _ = ctx.eval_value(&plain, "plain-shape").expect("eval plain");
        let plain_ms = ms(t2.elapsed());

        // JSON.parse of the same payload inside JS.
        let parse_code = format!("JSON.parse(JSON.stringify({})).length", js);
        let t3 = Instant::now();
        let _ = ctx.eval_value(&parse_code, "json-parse").expect("parse");
        let parse_ms = ms(t3.elapsed());

        println!(
            "{name} | {} | {:.2} | {:.2} | {:.2} | {:.2}",
            html.len(),
            escape_ms,
            eval_ms,
            plain_ms,
            parse_ms
        );
    }

    // Host-fn JSON round-trip on a 10k-node DOM payload.
    let payload = dom_json(10_000);
    println!("\n== host-fn round-trip (10k nodes, payload {} B) ==", payload.len());
    let js_payload = serde_json::to_string(&payload).unwrap();
    let cases: [(&str, &str); 3] = [
        ("echo_str", "__bench_echo_str"),
        ("echo_json_str", "__bench_echo_json_str"),
        ("echo_json_obj", "__bench_echo_json"),
    ];
    for (label, fname) in cases {
        let code = format!(
            "(function(){{ var p = {js_payload}; var t0 = performance.now(); var r = {fname}(p); return performance.now() - t0; }})()"
        );
        let mut totals = Vec::new();
        let mut inners = Vec::new();
        for _ in 0..5 {
            let t0 = cpu_ms();
            let v = ctx.eval_value(&code, "host-roundtrip").expect("host");
            totals.push(cpu_ms() - t0);
            inners.push(v.to_json().as_f64().unwrap_or(-1.0));
        }
        totals.sort_by(|a, b| a.partial_cmp(b).unwrap());
        inners.sort_by(|a, b| a.partial_cmp(b).unwrap());
        println!("{label} | total_ms_min={:.2} med={:.2} | js_inner_min={:.2} med={:.2}", totals[0], totals[2], inners[0], inners[2]);
    }

    // JS JSON.stringify of a 10k-node object (prelude-side cost).
    let obj_code = format!(
        "(function(){{ var o = JSON.parse({js_payload}); var t0 = performance.now(); var s = JSON.stringify(o); return [performance.now() - t0, s.length]; }})()"
    );
    let t0 = Instant::now();
    let v = ctx.eval_value(&obj_code, "stringify").expect("stringify");
    let total = ms(t0.elapsed());
    println!("js_stringify_10k | total_ms={total:.2} | result={}", v.to_display_string());

    // to_json on a large JS string (1 MB) and on a large JS object.
    let big_str_code = format!("'{}'", "a".repeat(1_000_000));
    let t0 = Instant::now();
    let v = ctx.eval_value(&big_str_code, "big-str").expect("big str");
    let eval_ms = ms(t0.elapsed());
    let t1 = Instant::now();
    let j = v.to_json();
    let to_json_ms = ms(t1.elapsed());
    println!(
        "to_json_1mb_string | eval_ms={eval_ms:.2} | to_json_ms={to_json_ms:.2} | len={}",
        j.as_str().map(|s| s.len()).unwrap_or(0)
    );

    let obj_eval = format!("JSON.parse({js_payload})");
    let mut tj = Vec::new();
    let mut nodes = 0usize;
    for _ in 0..5 {
        let v = ctx.eval_value(&obj_eval, "big-obj").expect("big obj");
        let t1 = cpu_ms();
        let j = v.to_json();
        tj.push(cpu_ms() - t1);
        nodes = j.get("nodes").and_then(|n| n.as_array()).map(|a| a.len()).unwrap_or(0);
    }
    tj.sort_by(|a, b| a.partial_cmp(b).unwrap());
    println!("to_json_10k_object | to_json_ms_min={:.2} med={:.2} | nodes={nodes}", tj[0], tj[2]);

    // json_to_js on a large JSON object returned from a host fn.
    let mut hc = Vec::new();
    let mut tj2 = Vec::new();
    let mut nodes2 = 0usize;
    for _ in 0..5 {
        let t0 = cpu_ms();
        let v = ctx.eval_value("__bench_big_obj()", "big-obj-return").expect("big obj return");
        hc.push(cpu_ms() - t0);
        let t1 = cpu_ms();
        let j = v.to_json();
        tj2.push(cpu_ms() - t1);
        nodes2 = j.get("nodes").and_then(|n| n.as_array()).map(|a| a.len()).unwrap_or(0);
    }
    hc.sort_by(|a, b| a.partial_cmp(b).unwrap());
    tj2.sort_by(|a, b| a.partial_cmp(b).unwrap());
    println!("json_to_js_10k_object | host_call_ms_min={:.2} med={:.2} | to_json_ms_min={:.2} med={:.2} | nodes={nodes2}", hc[0], hc[2], tj2[0], tj2[2]);
}
