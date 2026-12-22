//! KYVELIX-W377A — precise dom-prelude init profile (QuickJS).
//!
//! Splits the real `crates/cdp/src/prelude.js` carrier into its top-level
//! section statements (the mini-DOM `if` body expanded), then attributes:
//!   * parse+compile (JS_Eval COMPILE_ONLY + JS_WriteObject) per section
//!     via prefix delta, and the whole-prelude total;
//!   * install (`JS_ReadObject` deserialize + `JS_EvalFunction` execute)
//!     per section via injected microsecond probes;
//!   * world-init RSS delta (VmRSS) for the eager install.
//!
//! Usage: `KYVELIX_W377A_PRELUDE=<prelude.js> cargo run --
//!          --example w377a_dom_init_profile`
//!
//! Read-only diagnostic: never modifies the prelude or writes repo files.

use jsrt::engine::{JsContextHandle, JsEngine, RuntimeOptions as EngineRuntimeOptions};
use jsrt::runtime::{Runtime, RuntimeOptions};
use jsrt::snapshot::PreludeBytecode;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum K {
    OpenParen,
    CloseParen,
    OpenBracket,
    CloseBracket,
    OpenBrace,
    CloseBrace,
    Semi,
    Id,
    Other,
}

#[derive(Clone, Copy, Debug)]
struct Tok {
    k: K,
    start: usize,
    end: usize,
    is_block: bool,
}

fn is_id_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_' || b == b'$'
}
fn is_id_part(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$'
}

fn regex_allowed(prev: &str) -> bool {
    if prev.is_empty() {
        return true;
    }
    if prev.len() == 1 {
        return "([{,;:?!&|=+-*%<>".contains(prev);
    }
    matches!(
        prev,
        "return" | "typeof" | "case" | "delete" | "void" | "in" | "of" | "new" | "instanceof" | "yield" | "await" | "throw"
    )
}

fn tokenize(src: &[u8], lo: usize, hi: usize) -> Vec<Tok> {
    let mut toks = Vec::with_capacity(hi.saturating_sub(lo) / 4);
    let mut i = lo;
    let mut prev = String::new();
    while i < hi {
        let c = src[i];
        if c.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if c == b'/' && i + 1 < hi && src[i + 1] == b'/' {
            while i < hi && src[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if c == b'/' && i + 1 < hi && src[i + 1] == b'*' {
            i += 2;
            while i + 1 < hi && !(src[i] == b'*' && src[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(hi);
            continue;
        }
        if c == b'\'' || c == b'"' {
            let q = c;
            let mut k = i + 1;
            while k < hi {
                if src[k] == b'\\' {
                    k += 2;
                    continue;
                }
                if src[k] == q {
                    k += 1;
                    break;
                }
                if src[k] == b'\n' {
                    break;
                }
                k += 1;
            }
            toks.push(Tok { k: K::Other, start: i, end: k, is_block: false });
            prev.clear();
            prev.push('s');
            i = k.min(hi);
            continue;
        }
        if c == b'`' {
            let mut k = i + 1;
            while k < hi {
                if src[k] == b'\\' {
                    k += 2;
                    continue;
                }
                if src[k] == b'`' {
                    k += 1;
                    break;
                }
                if src[k] == b'$' && k + 1 < hi && src[k + 1] == b'{' {
                    // naive ${...} skip (string-aware)
                    let mut d = 1usize;
                    k += 2;
                    while k < hi && d > 0 {
                        let dch = src[k];
                        if dch == b'\'' || dch == b'"' {
                            let qq = dch;
                            k += 1;
                            while k < hi && src[k] != qq {
                                if src[k] == b'\\' {
                                    k += 1;
                                }
                                k += 1;
                            }
                        } else if dch == b'{' {
                            d += 1;
                        } else if dch == b'}' {
                            d -= 1;
                        }
                        k += 1;
                    }
                    continue;
                }
                k += 1;
            }
            toks.push(Tok { k: K::Other, start: i, end: k.min(hi), is_block: false });
            prev.clear();
            prev.push('s');
            i = k.min(hi);
            continue;
        }
        if c == b'/' && regex_allowed(&prev) {
            let mut k = i + 1;
            let mut cls = false;
            let mut ok = false;
            while k < hi {
                let d = src[k];
                if d == b'\\' {
                    k += 2;
                    continue;
                }
                if d == b'\n' {
                    break;
                }
                if d == b'[' {
                    cls = true;
                } else if d == b']' {
                    cls = false;
                } else if d == b'/' && !cls {
                    ok = true;
                    k += 1;
                    break;
                }
                k += 1;
            }
            if ok {
                while k < hi && src[k].is_ascii_alphabetic() {
                    k += 1;
                }
                toks.push(Tok { k: K::Other, start: i, end: k, is_block: false });
                prev.clear();
                prev.push('r');
                i = k;
                continue;
            }
        }
        if is_id_start(c) {
            let mut k = i + 1;
            while k < hi && is_id_part(src[k]) {
                k += 1;
            }
            prev = String::from_utf8_lossy(&src[i..k]).into_owned();
            toks.push(Tok { k: K::Id, start: i, end: k, is_block: false });
            i = k;
            continue;
        }
        if c == b'{' {
            let is_block = prev == ")" || prev == "}" || prev == ";" || prev.is_empty()
                || matches!(prev.as_str(), "else" | "try" | "finally" | "do");
            toks.push(Tok { k: K::OpenBrace, start: i, end: i + 1, is_block });
            prev.clear();
            prev.push('{');
            i += 1;
            continue;
        }
        let kind = match c {
            b'(' => K::OpenParen,
            b')' => K::CloseParen,
            b'[' => K::OpenBracket,
            b']' => K::CloseBracket,
            b'}' => K::CloseBrace,
            b';' => K::Semi,
            _ => K::Other,
        };
        toks.push(Tok { k: kind, start: i, end: i + 1, is_block: false });
        prev.clear();
        prev.push(c as char);
        i += 1;
    }
    toks
}

fn line_of(src: &[u8], off: usize) -> usize {
    src[..off.min(src.len())].iter().filter(|&&b| b == b'\n').count() + 1
}

/// Direct statements of a token slice (depth relative 0).
fn collect_stmts(src: &[u8], toks: &[Tok], _lo: usize, hi: usize) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut depth = [0i32; 3]; // paren, bracket, brace
    let mut kinds: Vec<bool> = Vec::new();
    let mut cur: Option<usize> = None;
    for (idx, t) in toks.iter().enumerate() {
        let continue_from_cur = |cur: &mut Option<usize>, t: &Tok| {
            if cur.is_none()
                && !matches!(t.k, K::CloseParen | K::CloseBracket | K::CloseBrace | K::Semi)
            {
                *cur = Some(t.start);
            }
        };
        continue_from_cur(&mut cur, t);
        match t.k {
            K::OpenBrace => {
                depth[2] += 1;
                kinds.push(t.is_block);
            }
            K::OpenParen => depth[0] += 1,
            K::OpenBracket => depth[1] += 1,
            K::CloseParen => depth[0] -= 1,
            K::CloseBracket => depth[1] -= 1,
            K::CloseBrace => {
                depth[2] -= 1;
                let bk = kinds.pop().unwrap_or(true);
                if depth == [0, 0, 0] && bk {
                    let nxt = toks.get(idx + 1);
                    let cont = match nxt {
                        Some(n) if n.k == K::Id => {
                            let txt = &src[n.start..n.end];
                            matches!(txt, b"else" | b"catch" | b"finally" | b"while")
                        }
                        Some(n) => matches!(
                            n.k,
                            K::Other
                        ) && {
                            let ch = src[n.start];
                            matches!(
                                ch,
                                b'.' | b'(' | b'[' | b',' | b'=' | b'+' | b'-' | b'*' | b'/' | b'%'
                                    | b'&' | b'|' | b'^' | b'?' | b':'
                            )
                        },
                        None => false,
                    };
                    if !cont {
                        if let Some(st) = cur.take() {
                            if t.end > st {
                                out.push((st, t.end));
                            }
                        }
                    }
                }
            }
            K::Semi => {
                if depth == [0, 0, 0] {
                    if let Some(st) = cur.take() {
                        out.push((st, t.end));
                    }
                }
            }
            _ => {}
        }
    }
    if let Some(st) = cur {
        if hi > st {
            out.push((st, hi));
        }
    }
    out.into_iter().filter(|(a, b)| b - a > 3).collect()
}

fn lead_of(src: &[u8], a: usize, b: usize) -> String {
    let t = String::from_utf8_lossy(&src[a..b.min(a + 200)]).trim_start().to_string();
    if let Some(rest) = t.strip_prefix("function ") {
        let name: String = rest.chars().take_while(|c| c.is_alphanumeric() || *c == '_' || *c == '$').collect();
        return format!("function {name}");
    }
    if let Some(rest) = t.strip_prefix("const ") {
        let name: String = rest.chars().take_while(|c| c.is_alphanumeric() || *c == '_' || *c == '$').collect();
        return format!("const {name}");
    }
    if let Some(rest) = t.strip_prefix("class ") {
        let name: String = rest.chars().take_while(|c| c.is_alphanumeric() || *c == '_' || *c == '$').collect();
        return format!("class {name}");
    }
    if let Some(rest) = t.strip_prefix("let ") {
        let name: String = rest.chars().take_while(|c| c.is_alphanumeric() || *c == '_' || *c == '$').collect();
        return format!("let {name}");
    }
    if t.starts_with("if") {
        let head: String = t.chars().take(46).collect();
        return head.replace('\n', " ");
    }
    if t.starts_with("globalThis.") {
        let name: String = t["globalThis.".len()..].chars().take_while(|c| c.is_alphanumeric() || *c == '_' || *c == '$').collect();
        return format!("globalThis.{name}");
    }
    if t.starts_with("(function") {
        return "(function IIFE)".into();
    }
    format!("expr: {}", t.chars().take(36).collect::<String>().replace('\n', " "))
}

fn vm_rss_kb() -> u64 {
    let Ok(s) = std::fs::read_to_string("/proc/self/status") else { return 0 };
    for line in s.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            if let Some(v) = rest.split_whitespace().next() {
                return v.parse().unwrap_or(0);
            }
        }
    }
    0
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

fn fresh_ctx(rt: &Runtime, hostfns: &[String]) -> jsrt::Context {
    let mut ctx = rt.new_context().unwrap();
    let _ = ctx.eval_value(CONSOLE_BOOT, "console-boot.js").unwrap();
    let _ = ctx.eval_value(
        "globalThis[Symbol.for('kyvelix.internal')] = Object.create(null); 'ok'",
        "setup.js",
    ).unwrap();
    for n in hostfns {
        let _ = ctx.register_fn(n, 6, |_c, _a| Ok(serde_json::json!(null)));
    }
    let _ = ctx.eval_value(
        "(function(){const I = globalThis[Symbol.for('kyvelix.internal')]; const ns = Object.getOwnPropertyNames(globalThis); for (const n of ns) { if (n.indexOf('__kyvelix_') === 0) { I[n] = globalThis[n]; try { delete globalThis[n]; } catch (_) {} } } })(); 'ok'",
        "mirror.js",
    ).unwrap();
    ctx
}

static CLOCK: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
static NOW_US: AtomicU64 = AtomicU64::new(0);

fn probe_install(rt: &Runtime, hostfns: &[String], instrumented: &str, marks_expected: usize) -> (f64, Vec<u64>) {
    let _ = CLOCK.get_or_init(Instant::now);
    let mut ctx = fresh_ctx(rt, hostfns);
    let _ = ctx.eval_value("globalThis.__w377aMarks = [];", "marks-init").unwrap();
    let _ = ctx.register_fn("__w377a_now", 0, |_c, _a| {
        let t = CLOCK.get().unwrap().elapsed().as_micros() as u64;
        NOW_US.store(t, Ordering::Relaxed);
        Ok(serde_json::json!(t))
    });
    let t0 = Instant::now();
    let out = ctx.eval_value(instrumented, "dom-prelude-instrumented.js").unwrap();
    drop(out);
    let total_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let s = ctx
        .eval_value("JSON.stringify(__w377aMarks)", "marks-read")
        .unwrap()
        .to_display_string();
    let mut marks: Vec<u64> = serde_json::from_str(&s).unwrap_or_default();
    if marks.len() < marks_expected {
        eprintln!("warning: expected {marks_expected} marks, got {}", marks.len());
    }
    marks.sort_unstable();
    // convert absolute us to deltas relative to first mark
    let first = marks.first().copied().unwrap_or(0);
    let deltas: Vec<u64> = marks.windows(2).map(|w| w[1] - w[0]).collect();
    let _ = first;
    (total_ms, deltas)
}

/// World-init A/B bench (fresh process per mode): 10 worlds through the
/// engine seam. `mode="eager"` installs the dom prelude bytecode in every
/// world; `mode="lazy"` calls `install_lazy_prelude_unit` (no extras) and
/// optionally touches `document` on world 0 to measure the unit fire.
fn bench_mode(mode: &str, src: &str) {
    let hostfns = hostfn_names(src);
    let engine = jsrt::backends::quickjs::QuickJsEngine;
    let worlds = 10usize;
    let rss0 = vm_rss_kb();
    let mut init_us: Vec<u128> = Vec::new();
    let mut fire_us: u128 = 0;
    let mut heap_last = 0u64;
    let mut kept: Vec<Box<dyn JsContextHandle>> = Vec::new();
    let mut rts = Vec::new();
    for w in 0..worlds {
        let rt = engine.new_runtime(EngineRuntimeOptions::default()).expect("runtime");
        let mut ctx = rt.new_context().expect("context");
        let _ = ctx.eval_and_run_jobs(CONSOLE_BOOT, "console-boot.js");
        let _ = ctx.eval_and_run_jobs(
            "globalThis[Symbol.for('kyvelix.internal')] = Object.create(null); 'ok'",
            "setup.js",
        );
        for n in &hostfns {
            let _ = ctx.register_fn(n, 6, Box::new(|_c, _a| Ok(serde_json::json!(null))));
        }
        let _ = ctx.eval_and_run_jobs(
            "(function(){const I = globalThis[Symbol.for('kyvelix.internal')]; const ns = Object.getOwnPropertyNames(globalThis); for (const n of ns) { if (n.indexOf('__kyvelix_') === 0) { I[n] = globalThis[n]; try { delete globalThis[n]; } catch (_) {} } } })(); 'ok'",
            "mirror.js",
        );
        let t0 = Instant::now();
        if mode == "lazy" {
            let n = jsrt::install_lazy_prelude_unit(&mut *ctx, src, &[])
                .expect("lazy unit install on quickjs");
            if w == 0 {
                eprintln!("# lazy unit gated globals: {n}");
            }
        } else {
            jsrt::snapshot::install_cached(&mut *ctx, src, "dom-prelude.js")
                .expect("cached install");
        }
        let dt = t0.elapsed().as_micros();
        init_us.push(dt);
        if mode == "lazy" && w == 0 {
            let t1 = Instant::now();
            let _ = ctx.eval_and_run_jobs("String(typeof document)", "fire");
            fire_us = t1.elapsed().as_micros();
        }
        heap_last = rt.heap_bytes().unwrap_or(0);
        kept.push(ctx);
        rts.push(rt);
    }
    let rss1 = vm_rss_kb();
    let total_ms: f64 = init_us.iter().map(|u| *u as f64 / 1000.0).sum();
    let max_ms = init_us.iter().max().copied().unwrap_or(0) as f64 / 1000.0;
    let min_ms = init_us.iter().min().copied().unwrap_or(0) as f64 / 1000.0;
    println!(
        "BENCH mode={mode} worlds={worlds} init_total={:.1}ms avg={:.2}ms min={:.2}ms max={:.2}ms first={:.1}ms fire_w0={:.1}ms rss={}KB->{}KB (delta {}KB) heap_last={}KB",
        total_ms, total_ms / worlds as f64, min_ms, max_ms,
        init_us[0] as f64 / 1000.0, fire_us as f64 / 1000.0,
        rss0, rss1, rss1 as i64 - rss0 as i64, heap_last / 1024
    );
    drop(kept);
    drop(rts);
}

fn main() {
    let path = std::env::var("KYVELIX_W377A_PRELUDE")
        .unwrap_or_else(|_| "crates/cdp/src/prelude.js".to_string());
    let src = match std::fs::read_to_string(&path) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("cannot read prelude {path}: {e}");
            std::process::exit(2);
        }
    };
    if let Ok(mode) = std::env::var("KYVELIX_W377A_BENCH") {
        bench_mode(&mode, &src);
        return;
    }
    let bytes = src.as_bytes();
    let n = bytes.len();
    let carrier_open = {
        let ev = src.find("globalThis.Event").unwrap_or(0);
        src[ev..].find("(function () {").map(|x| ev + x + "(function () {".len()).unwrap_or(0)
    };
    let carrier_close = src[carrier_open..].find("\n})();").map(|x| carrier_open + x).unwrap_or(n);
    let toks = tokenize(bytes, carrier_open, carrier_close);
    let top = collect_stmts(bytes, &toks, carrier_open, carrier_close);

    // Expand the big mini-DOM if statement into its direct child statements.
    let mut sections: Vec<(usize, usize)> = Vec::new();
    let big_threshold = n / 2;
    for (a, b) in top.clone() {
        if b - a > big_threshold {
            // find first '{' token in [a,b) and its matching '}'
            let inner_lo_idx = toks.iter().position(|t| t.start >= a && t.k == K::OpenBrace);
            if let Some(bi) = inner_lo_idx {
                let mut dep = 0i32;
                let mut ei = bi;
                for (j, t) in toks.iter().enumerate().skip(bi) {
                    if t.k == K::OpenBrace {
                        dep += 1;
                    } else if t.k == K::CloseBrace {
                        dep -= 1;
                        if dep == 0 {
                            ei = j;
                            break;
                        }
                    }
                }
                let body_lo = toks[bi].end;
                let body_hi = toks[ei].start;
                let inner_toks: Vec<Tok> = toks
                    .iter()
                    .copied()
                    .filter(|t| t.start >= body_lo && t.end <= body_hi)
                    .collect();
                let inner = collect_stmts(bytes, &inner_toks, body_lo, body_hi);
                sections.extend(inner);
                continue;
            }
        }
        sections.push((a, b));
    }
    sections.sort_by_key(|s| s.0);
    println!("# W377A dom-prelude init profile: {path}");
    println!("# source={} B  carrier=[{}..{}]  sections={}  sum={} B",
        n, line_of(bytes, carrier_open), line_of(bytes, carrier_close), sections.len(),
        sections.iter().map(|(a, b)| b - a).sum::<usize>());

    // Top individual sections by bytes
    let mut by_size = sections.clone();
    by_size.sort_by_key(|(a, b)| std::cmp::Reverse(b - a));
    println!("\n== largest sections (source bytes) ==");
    for (a, b) in by_size.iter().take(18) {
        println!("  L{:<6} {:>8} B  {}", line_of(bytes, *a), b - a, lead_of(bytes, *a, *b));
    }

    // Group into ~24 compile groups by cumulative bytes.
    let target = (sections.iter().map(|(a, b)| b - a).sum::<usize>() / 24).max(1);
    struct Group { start: usize, bytes: usize, label: String, inside_big: bool }
    let mut groups: Vec<Group> = Vec::new();
    let mut cur_start = sections.first().map(|s| s.0).unwrap_or(carrier_open);
    let mut cur_bytes = 0usize;
    let mut cur_label = String::new();
    let mut cur_inside = true;
    let big_a = top.iter().find(|(a, b)| b - a > big_threshold).map(|s| s.0).unwrap_or(usize::MAX);
    let big_b = top.iter().find(|(a, b)| b - a > big_threshold).map(|s| s.1).unwrap_or(0);
    for (a, b) in &sections {
        if cur_bytes == 0 {
            cur_start = *a;
            cur_label = format!("L{} {}", line_of(bytes, *a), lead_of(bytes, *a, *b));
            cur_inside = *a > big_a && *b <= big_b;
        }
        cur_bytes += b - a;
        if cur_bytes >= target {
            groups.push(Group { start: cur_start, bytes: cur_bytes, label: cur_label.clone(), inside_big: cur_inside });
            cur_bytes = 0;
        }
    }
    if cur_bytes > 0 {
        groups.push(Group { start: cur_start, bytes: cur_bytes, label: cur_label, inside_big: cur_inside });
    }
    println!("\n== {} compile/execute groups ==", groups.len());

    let hostfns = hostfn_names(&src);
    let rt = Runtime::with_options(RuntimeOptions::default()).unwrap();

    // Whole-prelude compile
    let compiler_rt = Runtime::with_options(RuntimeOptions::default()).unwrap();
    let mut cctx = compiler_rt.new_context().unwrap();
    let t0 = Instant::now();
    let bc = PreludeBytecode::compile(&mut cctx, &src, "dom-prelude.js").expect("whole compile failed");
    let whole_compile_ms = t0.elapsed().as_secs_f64() * 1000.0;
    println!("\n== whole prelude ==");
    println!("  compile (COMPILE_ONLY+WriteObject): {:.1} ms  blob={} B", whole_compile_ms, bc.bytecode_len());

    // Prefix compile attribution
    let close_suffix_big = "\n        }\n        return globalThis.Event;\n    })();\n";
    let close_suffix_top = "\n        return globalThis.Event;\n    })();\n";
    let mut prev_ms = 0.0f64;
    let mut prev_blob = 0usize;
    let mut group_data: Vec<(usize, f64, usize, usize)> = Vec::new(); // group idx, compile ms, blob delta, bytes
    for (gi, g) in groups.iter().enumerate() {
        let mut prefix = String::with_capacity(g.start + 128);
        prefix.push_str(&src[..g.start]);
        prefix.push_str(if g.inside_big { close_suffix_big } else { close_suffix_top });
        // 3 repetitions, min — prefix compiles vary ±tens of % run to run
        // (allocator/GC state), and a negative delta is meaningless.
        let mut best_ms = f64::INFINITY;
        let mut best_blob = 0usize;
        let mut ok = false;
        for _ in 0..3 {
            let prt = Runtime::with_options(RuntimeOptions::default()).unwrap();
            let mut pctx = prt.new_context().unwrap();
            let t0 = Instant::now();
            if let Ok(pbc) = PreludeBytecode::compile(&mut pctx, &prefix, "dom-prefix.js") {
                let ms = t0.elapsed().as_secs_f64() * 1000.0;
                if ms < best_ms {
                    best_ms = ms;
                    best_blob = pbc.bytecode_len();
                }
                ok = true;
            }
        }
        if ok {
            group_data.push((gi, (best_ms - prev_ms).max(0.0), best_blob.saturating_sub(prev_blob), g.bytes));
        } else {
            eprintln!("  [group {gi} prefix compile failed]");
            group_data.push((gi, 0.0, 0, g.bytes));
        }
        prev_ms = best_ms;
        prev_blob = best_blob;
    }

    // Execute attribution: instrument probes at each group start + end.
    let mut instrumented = String::with_capacity(n + groups.len() * 80);
    let mut cursor = 0usize;
    for g in &groups {
        instrumented.push_str(&src[cursor..g.start]);
        instrumented.push_str("\nglobalThis.__w377aMarks.push(__w377a_now());\n");
        cursor = g.start;
    }
    instrumented.push_str(&src[cursor..]);
    // final mark before the carrier's return
    if let Some(pos) = instrumented.rfind("return globalThis.Event;") {
        instrumented.insert_str(pos, "globalThis.__w377aMarks.push(__w377a_now());\n        ");
    }
    let (exec_total_ms, deltas) = probe_install(&rt, &hostfns, &instrumented, groups.len() + 1);

    // Plain eager install in a fresh world (uninstrumented bytecode)
    let rss_before = vm_rss_kb();
    let mut wctx = fresh_ctx(&rt, &hostfns);
    let rss_after_ctx = vm_rss_kb();
    let (deser_us, exec_us) = bc.install_timed(&mut wctx).expect("install_timed failed");
    let rss_after = vm_rss_kb();
    println!("  install fresh world: deserialize={:.1} ms  execute={:.1} ms  total={:.1} ms",
        deser_us as f64 / 1000.0, exec_us as f64 / 1000.0, (deser_us + exec_us) as f64 / 1000.0);
    println!("  RSS: before={} KB  +ctx={} KB  +prelude={} KB  (prelude delta {} KB)",
        rss_before, rss_after_ctx, rss_after, rss_after as i64 - rss_after_ctx as i64);
    let probes_ms: f64 = deltas.iter().map(|d| *d as f64 / 1000.0).sum();
    let _ = exec_total_ms;
    println!("  instrumented execute (sum of probe deltas): {:.2} ms", probes_ms);

    println!("\n== per-group attribution (compile≈ ms | exec ms | bytes | blobΔ) ==");
    let sum_c: f64 = group_data.iter().map(|(_, c, _, _)| *c).sum();
    let scale = if sum_c > 0.0 { whole_compile_ms / sum_c } else { 0.0 };
    for (gi, g) in groups.iter().enumerate() {
        let (cms, bdelta) = group_data
            .iter()
            .find(|(i, _, _, _)| *i == gi)
            .map(|(_, c, b, _)| (*c * scale, *b))
            .unwrap_or((0.0, 0));
        let ems = deltas.get(gi).map(|d| *d as f64 / 1000.0).unwrap_or(0.0);
        println!("  {:>2} L{:<6} {:>7} B  compile≈{:>6.1}ms blobΔ={:>7}B  exec={:>5.2}ms  {}",
            gi, line_of(bytes, g.start), g.bytes, cms, bdelta, ems, g.label);
    }

    // Subsystem byte shares from the section list (named assignments)
    let needles = [
        "WebGLRenderingContext", "HTMLDialogElement", "URLSearchParams", "DOMParser",
        "XMLHttpRequest", "scrollTo", "caches", "CSSStyleSheet", "Worker", "MessageChannel",
        "__kyEncDouble", "__kyEncSingle", "NAMED_ENTITIES", "__kyIdnaMapStr", "parseFragment",
        "KEl", "makeDocument", "fetch", "Observable", "URL",
    ];
    println!("\n== section byte share audit (defining statement bytes) ==");
    for name in needles {
        let mut total = 0usize;
        let mut cnt = 0usize;
        for (a, b) in &sections {
            let st = String::from_utf8_lossy(&bytes[*a..(*b).min(*a + 4096)]);
            if st.contains(name) {
                // defining-ish: name assigned to globalThis or declared
                let pat_assign = format!("globalThis.{name} =");
                let pat_decl = format!(" {name} =");
                let pat_fn = format!("function {name}(");
                if st.contains(&pat_assign) || st.contains(&pat_decl) || st.contains(&pat_fn) {
                    total += b - a;
                    cnt += 1;
                }
            }
        }
        println!("  {:<24} defs={:<2} bytes={:>8} ({:.1}% of source)", name, cnt, total, 100.0 * total as f64 / n as f64);
    }
}
