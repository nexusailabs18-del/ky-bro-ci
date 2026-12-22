//! KYVELIX-W437A: CSS parse/materialize speed + stage profile + visibility scan.
//!
//! Run:
//!   CARGO_TARGET_DIR=... cargo run --release -p css --example w437a_bench -- \
//!       <1mb.css> <hn.css>

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::time::Instant;

struct CountingAlloc;
static ALLOC_CALLS: AtomicU64 = AtomicU64::new(0);
static ALLOC_BYTES: AtomicU64 = AtomicU64::new(0);
static REALLOC_CALLS: AtomicU64 = AtomicU64::new(0);
static LIVE_BYTES: AtomicI64 = AtomicI64::new(0);

unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOC_CALLS.fetch_add(1, Ordering::Relaxed);
        ALLOC_BYTES.fetch_add(layout.size() as u64, Ordering::Relaxed);
        LIVE_BYTES.fetch_add(layout.size() as i64, Ordering::Relaxed);
        System.alloc(layout)
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE_BYTES.fetch_sub(layout.size() as i64, Ordering::Relaxed);
        System.dealloc(ptr, layout)
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        REALLOC_CALLS.fetch_add(1, Ordering::Relaxed);
        ALLOC_BYTES.fetch_add(new_size.saturating_sub(layout.size()) as u64, Ordering::Relaxed);
        LIVE_BYTES.fetch_add(new_size as i64 - layout.size() as i64, Ordering::Relaxed);
        System.realloc(ptr, layout, new_size)
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        ALLOC_CALLS.fetch_add(1, Ordering::Relaxed);
        ALLOC_BYTES.fetch_add(layout.size() as u64, Ordering::Relaxed);
        LIVE_BYTES.fetch_add(layout.size() as i64, Ordering::Relaxed);
        System.alloc_zeroed(layout)
    }
}

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc;

#[derive(Clone, Copy, Default)]
struct Snap {
    calls: u64,
    bytes: u64,
    reallocs: u64,
    live: i64,
}
fn snap() -> Snap {
    Snap {
        calls: ALLOC_CALLS.load(Ordering::Relaxed),
        bytes: ALLOC_BYTES.load(Ordering::Relaxed),
        reallocs: REALLOC_CALLS.load(Ordering::Relaxed),
        live: LIVE_BYTES.load(Ordering::Relaxed),
    }
}
fn diff(a: Snap, b: Snap) -> Snap {
    Snap {
        calls: b.calls.saturating_sub(a.calls),
        bytes: b.bytes.saturating_sub(a.bytes),
        reallocs: b.reallocs.saturating_sub(a.reallocs),
        live: b.live - a.live,
    }
}

fn rules_equal(a: &[css::StyleRule], b: &[css::StyleRule]) -> bool {
    a.len() == b.len()
        && a.iter().zip(b.iter()).all(|(x, y)| {
            x.order == y.order && x.selectors == y.selectors && x.declarations == y.declarations
        })
}

fn retained_string_bytes(sheet: &css::StyleSheet) -> (usize, usize, usize, usize, usize, usize) {
    let mut prop = 0;
    let mut value = 0;
    let mut tag = 0;
    let mut class = 0;
    let mut attr = 0;
    let mut id = 0;
    let add = |s: &String| s.capacity();
    for rule in sheet.rules() {
        for sel in &rule.selectors {
            for (_, comp) in &sel.parts {
                if let Some(t) = &comp.tag {
                    tag += add(t);
                }
                if let Some(i) = &comp.id {
                    id += add(i);
                }
                for c in &comp.classes {
                    class += add(c);
                }
                for a in &comp.attrs {
                    attr += add(&a.name);
                    attr += add(&a.value);
                }
            }
        }
        for d in &rule.declarations {
            prop += add(&d.property);
            value += add(&d.value);
        }
    }
    (prop + value + tag + class + attr + id, prop, value, tag, class, attr + id)
}

/// Extract top-level style rule (prelude, body) pairs the same way `parse_rules`
/// does (string/nesting aware), for stage timing.
fn extract_rules(input: &str) -> Vec<(&str, &str)> {
    let mut out = Vec::new();
    let mut rest = input;
    while let Some(open) = rest.find('{') {
        let prelude = rest[..open].trim();
        rest = &rest[open + 1..];
        if prelude.starts_with('@') {
            let mut depth = 1usize;
            let mut end = None;
            for (i, c) in rest.char_indices() {
                match c {
                    '{' => depth += 1,
                    '}' => {
                        depth -= 1;
                        if depth == 0 {
                            end = Some(i);
                            break;
                        }
                    }
                    _ => {}
                }
            }
            match end {
                Some(e) => {
                    rest = &rest[e + 1..];
                    continue;
                }
                None => break,
            }
        }
        let mut depth = 1usize;
        let mut q: Option<char> = None;
        let mut close = None;
        let mut chars = rest.char_indices();
        while let Some((bi, c)) = chars.next() {
            if let Some(qq) = q {
                if c == '\\' {
                    chars.next();
                } else if c == qq {
                    q = None;
                }
            } else {
                match c {
                    '"' | '\'' => q = Some(c),
                    '{' => depth += 1,
                    '}' => {
                        depth -= 1;
                        if depth == 0 {
                            close = Some(bi);
                            break;
                        }
                    }
                    _ => {}
                }
            }
        }
        let Some(close) = close else { break };
        let body = &rest[..close];
        rest = &rest[close + 1..];
        if !prelude.is_empty() {
            out.push((prelude, body));
        }
    }
    out
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 3 {
        eprintln!("usage: w437a_bench <1mb.css> <hn.css>");
        std::process::exit(2);
    }
    for path in &args[1..] {
        let name = std::path::Path::new(path)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(path);
        let input = std::fs::read_to_string(path).expect("read css");
        println!("## fixture {name} ({} B)", input.len());

        // ---- eager parse (best of 5) ----
        let iters = if input.len() > 100_000 { 5 } else { 30 };
        let mut best_ms = f64::MAX;
        let mut first_alloc = Snap::default();
        let mut eager_sheet = None;
        for i in 0..iters {
            let s0 = snap();
            let t0 = Instant::now();
            let (sheet, _next) = css::StyleSheet::parse_with_order_mode(
                &input, 0, css::StyleMode::Eager,
            );
            let dt = t0.elapsed().as_secs_f64() * 1000.0;
            let s1 = snap();
            if i == 0 {
                first_alloc = diff(s0, s1);
            }
            if dt < best_ms {
                best_ms = dt;
            }
            eager_sheet = Some(sheet);
        }
        let eager_sheet = eager_sheet.unwrap();
        let (rules, sels, decls) = {
            let mut sels = 0;
            let mut decls = 0;
            for r in eager_sheet.rules() {
                sels += r.selectors.len();
                decls += r.declarations.len();
            }
            (eager_sheet.rules().len(), sels, decls)
        };
        let (str_total, prop, value, tag, class, attr) = retained_string_bytes(&eager_sheet);
        println!(
            "eager: {:.3} ms (best of {}), {} rules, {} selectors, {} declarations; alloc {} calls / {} B / {} reallocs; live delta {} B",
            best_ms, iters, rules, sels, decls, first_alloc.calls, first_alloc.bytes, first_alloc.reallocs, first_alloc.live
        );
        println!(
            "retained strings: {} B (prop {} / value {} / tag {} / class {} / attr+id {})",
            str_total, prop, value, tag, class, attr
        );
        let parsed_vis = eager_sheet
            .rules()
            .iter()
            .filter(|r| {
                r.declarations.iter().any(|d| {
                    d.property.eq_ignore_ascii_case("display")
                        || d.property.eq_ignore_ascii_case("visibility")
                })
            })
            .count();
        println!("rules with display/visibility (full parser): {parsed_vis}");

        // ---- lazy shell + materialize (best of 5) ----
        let mut best_mat = f64::MAX;
        let mut mat_alloc = Snap::default();
        let mut eq = false;
        for i in 0..iters.min(5) {
            let lazy_shell =
                css::StyleSheet::parse_with_order_mode(&input, 0, css::StyleMode::Lazy).0;
            let s0 = snap();
            let t0 = Instant::now();
            let rr = lazy_shell.rules();
            let dt = t0.elapsed().as_secs_f64() * 1000.0;
            let s1 = snap();
            if i == 0 {
                mat_alloc = diff(s0, s1);
                eq = rules_equal(rr, eager_sheet.rules());
            }
            if dt < best_mat {
                best_mat = dt;
            }
            drop(lazy_shell);
        }
        println!(
            "materialize: {:.3} ms (best), alloc {} calls / {} B / {} reallocs / live delta {} B; equal_eager={}",
            best_mat, mat_alloc.calls, mat_alloc.bytes, mat_alloc.reallocs, mat_alloc.live, eq
        );

        // ---- warm repeat x100 on materialized sheet ----
        let lazy = css::StyleSheet::parse_with_order_mode(&input, 0, css::StyleMode::Lazy).0;
        let _ = lazy.rules();
        let s0 = snap();
        let t0 = Instant::now();
        for _ in 0..100 {
            std::hint::black_box(lazy.rules());
        }
        let rep = diff(s0, snap());
        println!(
            "repeat rules() x100: {:.4} ms, {} allocs / {} B",
            t0.elapsed().as_secs_f64() * 1000.0,
            rep.calls,
            rep.bytes
        );
        drop(lazy);

        // ---- stage profile: selector parse vs declaration parse vs rule scan/construct ----
        let extracted = extract_rules(&input);
        let prelude_parts: Vec<&str> = extracted
            .iter()
            .flat_map(|(p, _)| p.split(','))
            .collect();
        let bodies: Vec<&str> = extracted.iter().map(|(_, b)| *b).collect();

        let mut best_sel = f64::MAX;
        let mut sel_alloc = Snap::default();
        for i in 0..iters {
            let s0 = snap();
            let t0 = Instant::now();
            let mut n = 0usize;
            for p in &prelude_parts {
                if css::parse_selector(p).is_ok() {
                    n += 1;
                }
            }
            let dt = t0.elapsed().as_secs_f64() * 1000.0;
            let s1 = snap();
            if i == 0 {
                sel_alloc = diff(s0, s1);
            }
            if dt < best_sel {
                best_sel = dt;
            }
            std::hint::black_box(n);
        }
        let mut best_decl = f64::MAX;
        let mut decl_alloc = Snap::default();
        for i in 0..iters {
            let s0 = snap();
            let t0 = Instant::now();
            let mut n = 0usize;
            for b in &bodies {
                n += css::parse_declarations(b).len();
            }
            let dt = t0.elapsed().as_secs_f64() * 1000.0;
            let s1 = snap();
            if i == 0 {
                decl_alloc = diff(s0, s1);
            }
            if dt < best_decl {
                best_decl = dt;
            }
            std::hint::black_box(n);
        }
        println!(
            "stage selector-parse ({} selectors): {:.3} ms, alloc {} / {} B / {} reallocs",
            prelude_parts.len(), best_sel, sel_alloc.calls, sel_alloc.bytes, sel_alloc.reallocs
        );
        println!(
            "stage decl-parse ({} bodies, {} decls): {:.3} ms, alloc {} / {} B / {} reallocs",
            bodies.len(), decls, best_decl, decl_alloc.calls, decl_alloc.bytes, decl_alloc.reallocs
        );
        println!(
            "stage rule-scan+construct (total - sel - decl): ~{:.3} ms",
            (best_ms - best_sel - best_decl).max(0.0)
        );

        // ---- visibility-only scan helper ----
        let mut best_vis = f64::MAX;
        let mut vis_alloc = Snap::default();
        let mut vis_rules = 0usize;
        let mut vis_sels = 0usize;
        for i in 0..iters {
            let s0 = snap();
            let t0 = Instant::now();
            let vr = css::scrape::scan_visibility_rules(&input);
            let dt = t0.elapsed().as_secs_f64() * 1000.0;
            let s1 = snap();
            if i == 0 {
                vis_alloc = diff(s0, s1);
                vis_rules = vr.len();
                vis_sels = vr.iter().map(|r| r.selectors.len()).sum();
            }
            if dt < best_vis {
                best_vis = dt;
            }
            std::hint::black_box(vr);
        }
        println!(
            "visibility scan: {:.3} ms (best of {}), {} rules / {} selectors, alloc {} calls / {} B",
            best_vis, iters, vis_rules, vis_sels, vis_alloc.calls, vis_alloc.bytes
        );
        println!();
    }
}
