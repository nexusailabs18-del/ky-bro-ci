//! KYVELIX-W441A: CSS cascade / computed-style profile (parse, index, match,
//! cascade, per-element getComputedStyle) with allocation counters.
//!
//! Run:
//!   CARGO_TARGET_DIR=... cargo run --release -p css --example w441a_bench -- \
//!       <1mb.css> <hn.css> <1mb.html> <hn.html>

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::time::Instant;

#[repr(C)]
struct Timespec {
    tv_sec: i64,
    tv_nsec: i64,
}
extern "C" {
    fn clock_gettime(clk_id: i32, tp: *mut Timespec) -> i32;
}
/// Process CPU time (ns): excludes preemption by other waves on the host.
fn cpu_ns() -> u64 {
    let mut ts = Timespec { tv_sec: 0, tv_nsec: 0 };
    // CLOCK_PROCESS_CPUTIME_ID = 2 (Linux)
    unsafe { clock_gettime(2, &mut ts) };
    (ts.tv_sec as u64) * 1_000_000_000 + ts.tv_nsec as u64
}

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

fn best<F: FnMut()>(iters: usize, mut f: F) -> (f64, Snap) {
    let mut best_ms = f64::MAX;
    let mut first = Snap::default();
    for i in 0..iters {
        let s0 = snap();
        let t0 = cpu_ns();
        f();
        let dt = (cpu_ns() - t0) as f64 / 1_000_000.0;
        let s1 = snap();
        if i == 0 {
            first = diff(s0, s1);
        }
        if dt < best_ms {
            best_ms = dt;
        }
    }
    (best_ms, first)
}

// ---- the current RuleIndex algorithm, replicated for stage timing ----

struct Index<'a> {
    by_tag: Vec<(&'a str, u32)>,
    by_id: Vec<(&'a str, u32)>,
    by_class: Vec<(&'a str, u32)>,
    by_attr: Vec<(&'a str, u32)>,
    any: Vec<u32>,
}

fn subject_key(sel: &css::Selector) -> Subject<'_> {
    let Some((_, subject)) = sel.parts.last() else {
        return Subject::Any;
    };
    if subject.pseudo_element.is_some() || subject.parent {
        return Subject::Never;
    }
    if let Some(tag) = &subject.tag {
        Subject::Tag(tag)
    } else if let Some(id) = &subject.id {
        Subject::Id(id)
    } else if let Some(class) = subject.classes.first() {
        Subject::Class(class)
    } else if let Some(attr) = subject.attrs.first() {
        if attr.name.bytes().all(|b| !b.is_ascii_uppercase()) {
            Subject::Attr(&attr.name)
        } else {
            Subject::Any
        }
    } else {
        Subject::Any
    }
}

enum Subject<'a> {
    Tag(&'a str),
    Id(&'a str),
    Class(&'a str),
    Attr(&'a str),
    Never,
    Any,
}

impl<'a> Index<'a> {
    fn build(rules: &[&'a css::StyleRule]) -> Self {
        let mut index = Index {
            by_tag: Vec::new(),
            by_id: Vec::new(),
            by_class: Vec::new(),
            by_attr: Vec::new(),
            any: Vec::new(),
        };
        for (i, rule) in rules.iter().enumerate() {
            let i = i as u32;
            for sel in &rule.selectors {
                match subject_key(sel) {
                    Subject::Tag(t) => index.by_tag.push((t, i)),
                    Subject::Id(v) => index.by_id.push((v, i)),
                    Subject::Class(c) => index.by_class.push((c, i)),
                    Subject::Attr(n) => index.by_attr.push((n, i)),
                    Subject::Never => {}
                    Subject::Any => index.any.push(i),
                }
            }
        }
        index.by_tag.sort_unstable_by_key(|(k, _)| *k);
        index.by_id.sort_unstable_by_key(|(k, _)| *k);
        index.by_class.sort_unstable_by_key(|(k, _)| *k);
        index.by_attr.sort_unstable_by_key(|(k, _)| *k);
        index
    }

    fn candidates(&self, node: &dom::node::Node, out: &mut Vec<u32>) {
        if let Some(tag) = node.tag_name() {
            extend_key(&self.by_tag, tag, out);
        }
        if let Some(id) = node.get_attr("id") {
            extend_key(&self.by_id, id, out);
        }
        if let Some(list) = node.get_attr("class") {
            for class in list.split_whitespace() {
                extend_key(&self.by_class, class, out);
            }
        }
        if !self.by_attr.is_empty() {
            if let Some(el) = node.data.as_element() {
                for attr in &el.attrs {
                    let name = attr.name.as_str();
                    if name.bytes().all(|b| !b.is_ascii_uppercase()) {
                        extend_key(&self.by_attr, name, out);
                    } else {
                        out.extend(self.by_attr.iter().map(|(_, i)| *i));
                        break;
                    }
                }
            }
        }
        out.extend_from_slice(&self.any);
    }
}

fn extend_key(entries: &[(&str, u32)], key: &str, out: &mut Vec<u32>) {
    let lo = entries.partition_point(|(k, _)| *k < key);
    let hi = lo + entries[lo..].partition_point(|(k, _)| *k <= key);
    out.extend(entries[lo..hi].iter().map(|(_, i)| *i));
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 5 {
        eprintln!("usage: w441a_bench <1mb.css> <hn.css> <1mb.html> <hn.html>");
        std::process::exit(2);
    }
    let fixtures: [(&str, &str, &str); 2] = [
        ("1MB", &args[1], &args[3]),
        ("HN", &args[2], &args[4]),
    ];
    // ---- synthetic bloom check: `.row > *` with no .row parent ----
    {
        let mut html = String::new();
        for _ in 0..2000 {
            html.push_str("<div><span>x</span></div>");
        }
        let doc = dom::parse_html(&html);
        let sh = css::StyleSheet::parse(".row > * { color: red }").unwrap();
        let (t_sheet, _) = best(20, || {
            let v = css::compute_document_styles(&doc, std::slice::from_ref(&sh));
            std::hint::black_box(&v);
        });
        let (t_empty, _) = best(20, || {
            let v = css::compute_document_styles(&doc, &[]);
            std::hint::black_box(&v);
        });
        println!("synthetic .row > * (4000 elements, no .row): {:.4} ms vs no-sheet {:.4} ms", t_sheet, t_empty);
        let mut css88 = String::new();
        for i in 0..88 { css88.push_str(&format!(".r{} > * {{ color: red }}\n", i)); }
        let sh88 = css::StyleSheet::parse(&css88).unwrap();
        let (t88, _) = best(20, || {
            let v = css::compute_document_styles(&doc, std::slice::from_ref(&sh88));
            std::hint::black_box(&v);
        });
        println!("synthetic 88x .rN > * (4000 elements): {:.4} ms vs no-sheet {:.4} ms", t88, t_empty);
    }
    for (name, css_path, html_path) in fixtures {
        let css_text = std::fs::read_to_string(css_path).expect("css");
        let html = std::fs::read_to_string(html_path).expect("html");
        let doc = dom::parse_html(&html);
        let elements = (0..doc.arena.len())
            .filter(|&i| doc.node(dom::node::NodeId::new(i as u32)).is_some_and(|n| n.is_element()))
            .count();
        let styled = (0..doc.arena.len())
            .filter(|&i| {
                doc.node(dom::node::NodeId::new(i as u32))
                    .is_some_and(|n| n.is_element() && n.get_attr("style").is_some())
            })
            .count();
        println!("## fixture {name}: CSS {} B, HTML {} B, nodes {}, elements {}, inline-styled {}",
            css_text.len(), html.len(), doc.arena.len(), elements, styled);
        let iters = if css_text.len() > 100_000 { 3 } else { 20 };

        // parse eager
        let (parse_ms, parse_a) = best(iters, || {
            let (s, _) = css::StyleSheet::parse_with_order_mode(&css_text, 0, css::StyleMode::Eager);
            std::hint::black_box(&s);
        });
        let sheet = css::StyleSheet::parse(&css_text).expect("sheet");
        let (rules, sels, decls) = {
            let mut s = 0;
            let mut d = 0;
            for r in sheet.rules() {
                s += r.selectors.len();
                d += r.declarations.len();
            }
            (sheet.rules().len(), s, d)
        };
        println!("parse eager: {:.3} ms, {} rules / {} selectors / {} decls; alloc {} / {} B / {} re",
            parse_ms, rules, sels, decls, parse_a.calls, parse_a.bytes, parse_a.reallocs);

        // compute_document_styles cold + warm
        let (cold_ms, cold_a) = best(1, || {
            let v = css::compute_document_styles(&doc, std::slice::from_ref(&sheet));
            std::hint::black_box(&v);
        });
        let styles = css::compute_document_styles(&doc, std::slice::from_ref(&sheet));
        let (warm_ms, warm_a) = best(iters, || {
            let v = css::compute_document_styles(&doc, std::slice::from_ref(&sheet));
            std::hint::black_box(&v);
        });
        println!("compute_document_styles: cold {:.3} ms ({} alloc) / warm {:.3} ms; alloc {} / {} B / {} re",
            cold_ms, cold_a.calls, warm_ms, warm_a.calls, warm_a.bytes, warm_a.reallocs);

        // empty-sheet baseline: doc walk + ComputedStyle allocation + display
        let (empty_ms, empty_a) = best(iters, || {
            let v = css::compute_document_styles(&doc, &[]);
            std::hint::black_box(&v);
        });
        println!("  baseline (no sheets): {:.3} ms; alloc {} / {} B", empty_ms, empty_a.calls, empty_a.bytes);

        // index build (same algorithm as lib.rs)
        let flat: Vec<&css::StyleRule> = sheet.rules().iter().collect();
        let flat: Vec<&css::StyleRule> = {
            let mut f = flat;
            f.sort_by_key(|r| (*r).order);
            f
        };
        let (idx_ms, idx_a) = best(iters, || {
            let ix = Index::build(&flat);
            std::hint::black_box(&ix);
        });
        println!("  rule index build: {:.3} ms; alloc {} / {} B / {} re", idx_ms, idx_a.calls, idx_a.bytes, idx_a.reallocs);

        // candidate collection + sort/dedup over every element
        let index = Index::build(&flat);
        #[allow(unused_assignments)]
        let mut cand_counts = (0usize, 0usize);
        {
            let mut out: Vec<u32> = Vec::new();
            let mut total = 0usize;
            let mut mx = 0usize;
            for i in 0..doc.arena.len() {
                let id = dom::node::NodeId::new(i as u32);
                let Some(node) = doc.node(id) else { continue };
                if !node.is_element() {
                    continue;
                }
                out.clear();
                index.candidates(node, &mut out);
                out.sort_unstable();
                out.dedup();
                total += out.len();
                mx = mx.max(out.len());
            }
            cand_counts = (total, mx);
        }
        let (cand_ms, cand_a) = best(iters, || {
            let mut out: Vec<u32> = Vec::new();
            for i in 0..doc.arena.len() {
                let id = dom::node::NodeId::new(i as u32);
                let Some(node) = doc.node(id) else { continue };
                if !node.is_element() {
                    continue;
                }
                out.clear();
                index.candidates(node, &mut out);
                out.sort_unstable();
                out.dedup();
                std::hint::black_box(&out);
            }
        });
        println!("  candidates/element: avg {:.1}, max {}; collect+sort: {:.3} ms; alloc {} / {} B",
            cand_counts.0 as f64 / elements.max(1) as f64, cand_counts.1, cand_ms, cand_a.calls, cand_a.bytes);

        // selector matching over the candidate set only (what the cascade does)
        let (match_ms, match_a) = best(iters, || {
            let mut out: Vec<u32> = Vec::new();
            let mut hits = 0usize;
            for i in 0..doc.arena.len() {
                let id = dom::node::NodeId::new(i as u32);
                let Some(node) = doc.node(id) else { continue };
                if !node.is_element() {
                    continue;
                }
                out.clear();
                index.candidates(node, &mut out);
                out.sort_unstable();
                out.dedup();
                for &r in &out {
                    for sel in &flat[r as usize].selectors {
                        if sel.matches(&doc, id) {
                            hits += 1;
                            break;
                        }
                    }
                }
            }
            std::hint::black_box(hits);
        });
        println!("  selector match (indexed): {:.3} ms; alloc {} / {} B / {} re", match_ms, match_a.calls, match_a.bytes, match_a.reallocs);

        // ---- list any-subject selectors (shapes) ----
        if css_text.len() > 100_000 {
            let mut seen = std::collections::HashSet::new();
            let mut n = 0usize;
            for r in &flat {
                for sel in &r.selectors {
                    if !matches!(subject_key(sel), Subject::Any) { continue; }
                    let text = r.selector_text();
                    if !seen.insert(text.clone()) { continue; }
                    let last = sel.parts.len() - 1;
                    let (comb, subj) = &sel.parts[last];
                    let left_key = if last > 0 {
                        let l = &sel.parts[last - 1].1;
                        l.tag.is_some() || l.id.is_some() || !l.classes.is_empty() || !l.attrs.is_empty()
                    } else { false };
                    let t: String = text.chars().take(95).collect();
                    println!("    any#{} p={} comb={:?} leftKey={} ps={} {}", n, sel.parts.len(), comb, left_key, subj.pseudos.len(), t);
                    n += 1;
                }
            }
        }
        // ---- attribute remaining cascade cost by rule category ----
        if css_text.len() > 100_000 {
            let build_sheet = |keep: &dyn Fn(&css::StyleRule) -> bool| -> css::StyleSheet {
                let mut text = String::new();
                for r in sheet.rules() {
                    if !keep(r) { continue; }
                    text.push_str(&r.selector_text());
                    text.push('{');
                    text.push_str(&css::serialize_declaration_block(&r.declarations));
                    text.push('}');
                }
                css::StyleSheet::parse(&text).expect("filtered sheet")
            };
            let variants: Vec<(&str, css::StyleSheet)> = vec![
                ("all-rebuilt", build_sheet(&|_| true)),
                ("no-any-subject", build_sheet(&|r| {
                    !r.selectors.iter().any(|s| matches!(subject_key(s), Subject::Any))
                })),
                ("no-complex", build_sheet(&|r| {
                    r.selectors.iter().all(|s| s.parts.len() == 1)
                })),
                ("no-subject-pseudo", build_sheet(&|r| {
                    !r.selectors.iter().any(|s| s.parts.last().is_some_and(|(_, c)| !c.pseudos.is_empty()))
                })),
                ("only-simple-subject", build_sheet(&|r| {
                    r.selectors.iter().all(|s| s.parts.last().is_some_and(|(_, c)|
                        c.tag.is_some() || c.id.is_some() || !c.classes.is_empty()))
                })),
                ("no-any-universal", build_sheet(&|r| {
                    !r.selectors.iter().any(|s| matches!(subject_key(s), Subject::Any)
                        && s.parts.last().is_some_and(|(_, c)| c.pseudos.is_empty()))
                })),
                ("no-any-pseudo", build_sheet(&|r| {
                    !r.selectors.iter().any(|s| matches!(subject_key(s), Subject::Any)
                        && s.parts.last().is_some_and(|(_, c)| !c.pseudos.is_empty()))
                })),
                ("only-any", build_sheet(&|r| {
                    r.selectors.iter().any(|s| matches!(subject_key(s), Subject::Any))
                })),
                ("only-any-leftkey", build_sheet(&|r| {
                    r.selectors.iter().any(|s| matches!(subject_key(s), Subject::Any))
                        && r.selectors.iter().all(|s| {
                            if !matches!(subject_key(s), Subject::Any) { return true; }
                            let p = s.parts.len();
                            p >= 2 && {
                                let l = &s.parts[p - 2].1;
                                l.tag.is_some() || l.id.is_some() || !l.classes.is_empty() || !l.attrs.is_empty()
                            }
                        })
                })),
                ("only-any-nokey", build_sheet(&|r| {
                    r.selectors.iter().any(|s| matches!(subject_key(s), Subject::Any))
                        && r.selectors.iter().all(|s| {
                            if !matches!(subject_key(s), Subject::Any) { return true; }
                            let p = s.parts.len();
                            if p < 2 { return true; }
                            let l = &s.parts[p - 2].1;
                            l.tag.is_none() && l.id.is_none() && l.classes.is_empty() && l.attrs.is_empty()
                        })
                })),
            ];
            for (name, sh) in &variants {
                let mut best_ms = f64::MAX;
                for _ in 0..3 {
                    let t0 = cpu_ns();
                    let v = css::compute_document_styles(&doc, std::slice::from_ref(sh));
                    let dt = (cpu_ns() - t0) as f64 / 1_000_000.0;
                    std::hint::black_box(&v);
                    if dt < best_ms { best_ms = dt; }
                }
                println!("  cascade variant {:<20}: {:.3} ms (best of 3 cpu, {} rules)", name, best_ms, sh.rules().len());
            }
        }
        // ---- shape of universal/empty-subject selectors ----
        {
            let mut child = 0usize;
            let mut desc = 0usize;
            let mut sib = 0usize;
            let mut single = 0usize;
            let mut with_key = 0usize;
            let mut no_key = 0usize;
            for r in &flat {
                for sel in &r.selectors {
                    if !matches!(subject_key(sel), Subject::Any) { continue; }
                    let last = sel.parts.len() - 1;
                    let (_, subj) = &sel.parts[last];
                    if !(subj.tag.is_none() && subj.id.is_none() && subj.classes.is_empty() && subj.attrs.is_empty() && subj.pseudos.is_empty()) { continue; }
                    if last == 0 { single += 1; continue; }
                    let comb = sel.parts[last].0;
                    match comb {
                        Some(css::Combinator::Child) => child += 1,
                        Some(css::Combinator::NextSibling) | Some(css::Combinator::SubsequentSibling) => sib += 1,
                        _ => desc += 1,
                    }
                    let left = &sel.parts[last - 1].1;
                    if left.tag.is_some() || left.id.is_some() || !left.classes.is_empty() || !left.attrs.is_empty() { with_key += 1; } else { no_key += 1; }
                }
            }
            println!("  universal-subject shapes: single {} child {} desc {} sib {}; left has key {} no key {}",
                single, child, desc, sib, with_key, no_key);
        }
        // ---- cost split of the indexed match loop ----
        for mode in 0..5 {
            let mut best_ms = f64::MAX;
            let mut tests = 0usize;
            let mut hits_total = 0usize;
            for _ in 0..3 {
                let mut out: Vec<u32> = Vec::new();
                let mut hits = 0usize;
                let mut ntests = 0usize;
                let t0 = cpu_ns();
                for i in 0..doc.arena.len() {
                    let id = dom::node::NodeId::new(i as u32);
                    let Some(node) = doc.node(id) else { continue };
                    if !node.is_element() { continue; }
                    out.clear();
                    index.candidates(node, &mut out);
                    out.sort_unstable();
                    out.dedup();
                    for &r in &out {
                        let rule = flat[r as usize];
                        // mode 1: skip subject-pseudo selectors; 2: parts==1 only;
                        // 3: subject non-universal only; 4: skip any bucket rules
                        if mode == 4 && index.any.binary_search(&r).is_ok() { continue; }
                        for sel in &rule.selectors {
                            let last = sel.parts.len() - 1;
                            let subj = &sel.parts[last].1;
                            if mode == 1 && !subj.pseudos.is_empty() { continue; }
                            if mode == 2 && last > 0 { continue; }
                            if mode == 3 && subj.tag.is_none() && subj.id.is_none() && subj.classes.is_empty() && subj.attrs.is_empty() { continue; }
                            ntests += 1;
                            if sel.matches(&doc, id) { hits += 1; break; }
                        }
                    }
                }
                let dt = (cpu_ns() - t0) as f64 / 1_000_000.0;
                std::hint::black_box(hits);
                if dt < best_ms { best_ms = dt; }
                tests = ntests;
                hits_total = hits;
            }
            println!("  match split mode {}: {:.3} ms (best of 3 cpu), {} selector tests, {} hits", mode, best_ms, tests, hits_total);
        }
        // ---- A/B: left-compound prefilter (same run, same load) ----
        {
            fn prev_elem(doc: &dom::Document, id: dom::node::NodeId) -> Option<dom::node::NodeId> {
                let mut cur = doc.prev_sibling(id);
                while let Some(p) = cur {
                    if doc.node(p).map(|n| n.is_element()).unwrap_or(false) {
                        return Some(p);
                    }
                    cur = doc.prev_sibling(p);
                }
                None
            }
            fn left_ok(sel: &css::Selector, doc: &dom::Document, id: dom::node::NodeId) -> bool {
                let last = sel.parts.len() - 1;
                if last == 0 {
                    return true;
                }
                if sel.parts[last].1.pseudos.is_empty() {
                    return true;
                }
                let comb = sel.parts[last].0;
                let prev = &sel.parts[last - 1].1;
                match comb {
                    Some(css::Combinator::Child) => doc.parent(id).is_some_and(|p| prev.matches(doc, p)),
                    Some(css::Combinator::NextSibling) | Some(css::Combinator::SubsequentSibling) => {
                        let mut cur = prev_elem(doc, id);
                        while let Some(p) = cur {
                            if prev.matches(doc, p) { return true; }
                            if matches!(comb, Some(css::Combinator::NextSibling)) { return false; }
                            cur = prev_elem(doc, p);
                        }
                        false
                    }
                    _ => {
                        let mut cur = doc.parent(id);
                        while let Some(p) = cur {
                            if prev.matches(doc, p) { return true; }
                            cur = doc.parent(p);
                        }
                        false
                    }
                }
            }
            for strategy in 0..3 {
                let mut best_ms = f64::MAX;
                let mut out: Vec<u32> = Vec::new();
                for _ in 0..5 {
                    let t0 = cpu_ns();
                    let mut hits = 0usize;
                    for i in 0..doc.arena.len() {
                        let id = dom::node::NodeId::new(i as u32);
                        let Some(node) = doc.node(id) else { continue };
                        if !node.is_element() { continue; }
                        out.clear();
                        index.candidates(node, &mut out);
                        out.sort_unstable();
                        out.dedup();
                        for &r in &out {
                            for sel in &flat[r as usize].selectors {
                                let prefilter = match strategy {
                                    1 => true,
                                    2 => {
                                        sel.parts.last().is_some_and(|(_, c)| {
                                            c.pseudos.iter().any(|p| matches!(p,
                                                css::Pseudo::Not(_) | css::Pseudo::Is(_) | css::Pseudo::Where(_)
                                                | css::Pseudo::Has(_) | css::Pseudo::NthChild(..) | css::Pseudo::NthLastChild(..)))
                                        })
                                    }
                                    _ => false,
                                };
                                let ok = if prefilter && !left_ok(sel, &doc, id) { false } else { sel.matches(&doc, id) };
                                if ok { hits += 1; break; }
                            }
                        }
                    }
                    let dt = (cpu_ns() - t0) as f64 / 1_000_000.0;
                    std::hint::black_box(hits);
                    if dt < best_ms { best_ms = dt; }
                }
                println!("  A/B left-prefilter strategy {}: {:.3} ms (best of 5, cpu)", strategy, best_ms);
            }
        }
        // ---- bucket / subject diagnostics ----
        {
            let mut tag_n = 0usize;
            let mut id_n = 0usize;
            let mut class_n = 0usize;
            let mut any_n = 0usize;
            for r in &flat {
                for sel in &r.selectors {
                    match subject_key(sel) {
                        Subject::Tag(_) => tag_n += 1,
                        Subject::Id(_) => id_n += 1,
                        Subject::Class(_) => class_n += 1,
                        Subject::Attr(_) => {}
                        Subject::Never => {}
                        Subject::Any => any_n += 1,
                    }
                }
            }
            let tag_bucket_max = index
                .by_tag
                .iter()
                .fold(std::collections::HashMap::new(), |mut m, (k, _)| {
                    *m.entry(*k).or_insert(0usize) += 1;
                    m
                })
                .into_iter()
                .max_by_key(|(_, v)| *v);
            let class_bucket_max = index
                .by_class
                .iter()
                .fold(std::collections::HashMap::new(), |mut m, (k, _)| {
                    *m.entry(*k).or_insert(0usize) += 1;
                    m
                })
                .into_iter()
                .max_by_key(|(_, v)| *v);
            println!("  selectors by subject: tag {} / id {} / class {} / any {}; any bucket {} entries; largest tag bucket {:?}; largest class bucket {:?}",
                tag_n, id_n, class_n, any_n, index.any.len(), tag_bucket_max, class_bucket_max);
            let mut shown = 0;
            let mut pe = 0usize;
            let mut attr_only = 0usize;
            let mut universal = 0usize;
            let mut pseudo_only = 0usize;
            for r in &flat {
                for sel in &r.selectors {
                    let (_, c) = sel.parts.last().unwrap();
                    if c.pseudo_element.is_some() {
                        pe += 1;
                    }
                    if matches!(subject_key(sel), Subject::Any) {
                        if c.pseudo_element.is_some() {
                            // counted in pe
                        } else if !c.attrs.is_empty() {
                            attr_only += 1;
                        } else if c.universal && c.pseudos.is_empty() {
                            universal += 1;
                        } else if c.pseudos.is_empty() && !c.parent {
                            universal += 1;
                        } else {
                            pseudo_only += 1;
                        }
                    }
                }
            }
            println!("  any bucket split: pseudo_element {} / attr-only {} / universal-or-empty {} / pseudo-only {}",
                pe, attr_only, universal, pseudo_only);
            let mut shown_u = 0;
            for r in &flat {
                for sel in &r.selectors {
                    let (_, c) = sel.parts.last().unwrap();
                    if matches!(subject_key(sel), Subject::Any)
                        && c.pseudo_element.is_none()
                        && c.attrs.is_empty()
                        && c.pseudos.is_empty()
                        && shown_u < 8
                    {
                        println!("    universal? universal={} parent={} parts={} decls={:?}", c.universal, c.parent, sel.parts.len(),
                            r.declarations.iter().map(|d| d.property.as_str()).collect::<Vec<_>>());
                        shown_u += 1;
                    }
                }
            }
            for r in &flat {
                for sel in &r.selectors {
                    if matches!(subject_key(sel), Subject::Any) && shown < 24 {
                        let (_, c) = sel.parts.last().unwrap();
                        println!("    any: tag={:?} id={:?} classes={:?} attrs={:?} pseudos={} parts={}",
                            c.tag, c.id, c.classes,
                            c.attrs.iter().map(|a| a.name.as_str()).collect::<Vec<_>>(),
                            c.pseudos.len(), sel.parts.len());
                        shown += 1;
                    }
                }
            }
        }
        // ---- per-selector cost in the unconstrained bucket (diagnostic) ----
        {
            let mut costs: Vec<(f64, u32, usize)> = Vec::new();
            for &r in index.any.iter() {
                let rule = flat[r as usize];
                for (si, sel) in rule.selectors.iter().enumerate() {
                    if !matches!(subject_key(sel), Subject::Any) {
                        continue;
                    }
                    let t0 = Instant::now();
                    let mut hits = 0usize;
                    for i in 0..doc.arena.len() {
                        let id = dom::node::NodeId::new(i as u32);
                        if doc.node(id).is_some_and(|n| n.is_element()) && sel.matches(&doc, id) {
                            hits += 1;
                        }
                    }
                    let dt = t0.elapsed().as_secs_f64() * 1000.0;
                    std::hint::black_box(hits);
                    costs.push((dt, r, si));
                }
            }
            costs.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap());
            let total: f64 = costs.iter().map(|c| c.0).sum();
            println!("  any-bucket matching (all): {:.3} ms total over {} selectors", total, costs.len());
            for (ms, r, si) in costs.iter().take(8) {
                let rule = flat[*r as usize];
                let sel = &rule.selectors[*si];
                let text = rule.selector_text();
                let text: String = text.chars().take(110).collect();
                println!("    {:.3} ms: {} (parts {}, decls {})", ms, text, sel.parts.len(), rule.declarations.len());
            }
        }
        // candidate source split + subject-compound pass rate
        let mut from_tag = 0usize;
        let mut from_id = 0usize;
        let mut from_class = 0usize;
        let mut from_any = 0usize;
        let mut subject_pass = 0usize;
        let mut full_match = 0usize;
        {
            let mut out: Vec<u32> = Vec::new();
            for i in 0..doc.arena.len() {
                let id = dom::node::NodeId::new(i as u32);
                let Some(node) = doc.node(id) else { continue };
                if !node.is_element() {
                    continue;
                }
                let mut nt = 0usize;
                let mut ni = 0usize;
                let mut nc = 0usize;
                out.clear();
                if let Some(tag) = node.tag_name() {
                    let mut tmp = Vec::new();
                    extend_key(&index.by_tag, tag, &mut tmp);
                    nt = tmp.len();
                }
                if let Some(v) = node.get_attr("id") {
                    let mut tmp = Vec::new();
                    extend_key(&index.by_id, v, &mut tmp);
                    ni = tmp.len();
                }
                if let Some(list) = node.get_attr("class") {
                    for class in list.split_whitespace() {
                        let mut tmp = Vec::new();
                        extend_key(&index.by_class, class, &mut tmp);
                        nc += tmp.len();
                    }
                }
                from_tag += nt;
                from_id += ni;
                from_class += nc;
                from_any += index.any.len();
                out.clear();
                index.candidates(node, &mut out);
                out.sort_unstable();
                out.dedup();
                for &r in &out {
                    for sel in &flat[r as usize].selectors {
                        let subject_ok = sel
                            .parts
                            .last()
                            .is_some_and(|(_, c)| c.matches(&doc, id));
                        if subject_ok {
                            subject_pass += 1;
                        }
                        if sel.matches(&doc, id) {
                            full_match += 1;
                            break;
                        }
                    }
                }
            }
        }
        println!("  candidates from tag {} / id {} / class {} / any {} (pre-dedup); subject-compound pass {}; matching selector hits {}",
            from_tag, from_id, from_class, from_any, subject_pass, full_match);

        // inline declaration parse
        let inline_texts: Vec<String> = (0..doc.arena.len())
            .filter_map(|i| {
                doc.node(dom::node::NodeId::new(i as u32))
                    .and_then(|n| n.get_attr("style").map(|s| s.to_string()))
            })
            .collect();
        let (inline_ms, inline_a) = best(iters, || {
            let mut n = 0usize;
            for t in &inline_texts {
                n += css::parse_declarations(t).len();
            }
            std::hint::black_box(n);
        });
        println!("  inline parse ({} attrs): {:.3} ms; alloc {} / {} B", inline_texts.len(), inline_ms, inline_a.calls, inline_a.bytes);

        // per-element getComputedStyle: first (compute + reads) vs after cache
        let probes = ["display", "color", "background-color", "width", "height",
            "margin-top", "margin-left", "padding-top", "font-size", "font-family",
            "font-weight", "line-height", "position", "top", "left", "border-top-width",
            "border-left-color", "opacity", "text-align", "visibility"];
        let (first_ms, _first_a) = best(1, || {
            let mut acc = 0usize;
            let styles = css::compute_document_styles(&doc, std::slice::from_ref(&sheet));
            for (i, st) in styles.iter().enumerate() {
                if doc.node(dom::node::NodeId::new(i as u32)).is_some_and(|n| n.is_element()) {
                    for p in probes {
                        if st.get(p).is_some() { acc += 1; }
                    }
                }
            }
            std::hint::black_box(acc);
        });
        let (cached_ms, cached_a) = best(iters, || {
            let mut acc = 0usize;
            for (i, st) in styles.iter().enumerate() {
                if doc.node(dom::node::NodeId::new(i as u32)).is_some_and(|n| n.is_element()) {
                    for p in probes {
                        if st.get(p).is_some() { acc += 1; }
                    }
                }
            }
            std::hint::black_box(acc);
        });
        let (iter_ms, iter_a) = best(iters, || {
            let mut acc = 0usize;
            for (i, st) in styles.iter().enumerate() {
                if doc.node(dom::node::NodeId::new(i as u32)).is_some_and(|n| n.is_element()) {
                    for (_, v) in st.iter() { acc += v.len(); }
                }
            }
            std::hint::black_box(acc);
        });
        println!("  per-getComputedStyle: first {:.3} ms; cached reads ({}) {:.3} ms; iter {:.3} ms; cached alloc {} / {} B",
            first_ms, probes.len(), cached_ms, iter_ms, cached_a.calls + iter_a.calls, cached_a.bytes + iter_a.bytes);

        // re-read the fixture text is done; print style count sanity
        println!("  computed styles retained: {}", styles.len());
        println!();
    }
}