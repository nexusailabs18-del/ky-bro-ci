//! KYVELIX-W400A: string-storage / UTF-conversion memory probe (dom + css).
//!
//! Run with:
//!   CARGO_TARGET_DIR=... cargo run --release -p css --example w400a_mem -- \
//!       <html-path> [css-path ...]
//!
//! Reports RSS delta, allocation count/bytes for parse and the measured ops,
//! string bytes retained by attrs/tag/text storage and by CSS rules, and the
//! duplicate-string / interning-hit-rate table. UTF-8↔UTF-16 conversion
//! counters: the dom/css Rust layers do not convert encodings (JS engine
//! string marshalling lives in jsrt/cdp); every number here is UTF-8.

use std::alloc::{GlobalAlloc, Layout, System};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};

struct CountingAlloc;
static ALLOC_CALLS: AtomicU64 = AtomicU64::new(0);
static ALLOC_BYTES: AtomicU64 = AtomicU64::new(0);
static REALLOC_CALLS: AtomicU64 = AtomicU64::new(0);

unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOC_CALLS.fetch_add(1, Ordering::Relaxed);
        ALLOC_BYTES.fetch_add(layout.size() as u64, Ordering::Relaxed);
        System.alloc(layout)
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        System.dealloc(ptr, layout)
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        REALLOC_CALLS.fetch_add(1, Ordering::Relaxed);
        ALLOC_BYTES.fetch_add(new_size.saturating_sub(layout.size()) as u64, Ordering::Relaxed);
        System.realloc(ptr, layout, new_size)
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        ALLOC_CALLS.fetch_add(1, Ordering::Relaxed);
        ALLOC_BYTES.fetch_add(layout.size() as u64, Ordering::Relaxed);
        System.alloc_zeroed(layout)
    }
}

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc;

#[derive(Clone, Copy, Default)]
struct AllocSnap {
    calls: u64,
    bytes: u64,
    reallocs: u64,
}

fn snap() -> AllocSnap {
    AllocSnap {
        calls: ALLOC_CALLS.load(Ordering::Relaxed),
        bytes: ALLOC_BYTES.load(Ordering::Relaxed),
        reallocs: REALLOC_CALLS.load(Ordering::Relaxed),
    }
}

fn diff(a: AllocSnap, b: AllocSnap) -> AllocSnap {
    AllocSnap {
        calls: b.calls.saturating_sub(a.calls),
        bytes: b.bytes.saturating_sub(a.bytes),
        reallocs: b.reallocs.saturating_sub(a.reallocs),
    }
}

fn rss_kb() -> u64 {
    let s = std::fs::read_to_string("/proc/self/statm").unwrap_or_default();
    let pages: u64 = s.split_whitespace().next().and_then(|v| v.parse().ok()).unwrap_or(0);
    pages * 4
}

#[derive(Default)]
struct DupStat {
    total: usize,
    unique: usize,
    total_bytes: usize,
    unique_bytes: usize,
}

impl DupStat {
    fn add(&mut self, seen: &mut HashMap<String, usize>, s: &str) {
        self.total += 1;
        self.total_bytes += s.len();
        let entry = seen.entry(s.to_string()).or_insert(0);
        if *entry == 0 {
            self.unique += 1;
            self.unique_bytes += s.len();
        }
        *entry += 1;
    }
    fn hit_rate(&self) -> f64 {
        if self.total == 0 {
            0.0
        } else {
            1.0 - self.unique as f64 / self.total as f64
        }
    }
    fn line(&self, name: &str, string_overhead: usize) {
        let saved = self.total_bytes.saturating_sub(self.unique_bytes);
        let overhead_saved = self.total.saturating_sub(self.unique) * string_overhead;
        println!(
            "| {name} | {} | {} | {:.1}% | {} | {} |",
            self.total,
            self.unique,
            self.hit_rate() * 100.0,
            saved,
            overhead_saved
        );
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let html_path = args.get(1).expect("usage: w400a_mem <html> [css ...]");
    let css_paths: Vec<&String> = args.iter().skip(2).collect();
    let html = std::fs::read_to_string(html_path).expect("html");
    let html_name = std::path::Path::new(html_path)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(html_path);

    let rss0 = rss_kb();
    let a0 = snap();
    let doc = dom::parse_html(&html);
    let a_parse = diff(a0, snap());
    let rss1 = rss_kb();

    // ---- retained DOM string storage ----
    let nodes = doc.arena.len();
    let mut elems = 0usize;
    let mut tag_bytes = 0usize;
    let mut attr_name_bytes = 0usize;
    let mut attr_value_bytes = 0usize;
    let mut ns_bytes = 0usize;
    let mut text_bytes = 0usize;
    let mut comment_bytes = 0usize;
    let mut other_bytes = 0usize;
    let mut tags = DupStat::default();
    let mut attr_names = DupStat::default();
    let mut class_tokens = DupStat::default();
    let mut tag_seen: HashMap<String, usize> = HashMap::new();
    let mut attr_seen: HashMap<String, usize> = HashMap::new();
    let mut class_seen: HashMap<String, usize> = HashMap::new();
    let mut attr_count = 0usize;

    for i in 0..nodes as u32 {
        let n = dom::node::NodeId(i);
        let Some(node) = doc.node(n) else { continue };
        match &node.data {
            dom::NodeData::Element(e) => {
                elems += 1;
                tag_bytes += e.tag_name.capacity();
                tags.add(&mut tag_seen, &e.tag_name);
                if let Some(ns) = &e.namespace {
                    ns_bytes += ns.capacity();
                }
                for a in &e.attrs {
                    attr_count += 1;
                    attr_name_bytes += a.name.capacity();
                    attr_value_bytes += a.value.capacity();
                    attr_names.add(&mut attr_seen, &a.name);
                    if a.name == "class" {
                        for tok in a.value.split_whitespace() {
                            class_tokens.add(&mut class_seen, tok);
                        }
                    }
                }
            }
            dom::NodeData::Text(t) => text_bytes += t.capacity(),
            dom::NodeData::Comment(c) => comment_bytes += c.capacity(),
            dom::NodeData::Doctype { name, public_id, system_id } => {
                other_bytes += name.capacity() + public_id.capacity() + system_id.capacity()
            }
            dom::NodeData::ProcessingInstruction { target, data } => {
                other_bytes += target.capacity() + data.capacity()
            }
            dom::NodeData::DocumentFragment => {}
        }
    }
    let dom_strings = tag_bytes + attr_name_bytes + attr_value_bytes + ns_bytes + text_bytes
        + comment_bytes + other_bytes;
    println!(
        "## DOM {html_name} ({} B input, {nodes} slots, {elems} elems, {attr_count} attrs)",
        html.len()
    );
    println!(
        "rss before/after parse: {rss0} -> {rss1} KB ({:+} KB); parse allocs: {} calls / {} B / {} reallocs",
        rss1 as i64 - rss0 as i64,
        a_parse.calls,
        a_parse.bytes,
        a_parse.reallocs
    );
    println!(
        "string bytes retained: {dom_strings} total ({:.1} B/node, {:.1} B/elem) | tag {tag_bytes} attr_name {attr_name_bytes} attr_value {attr_value_bytes} ns {ns_bytes} text {text_bytes} comment {comment_bytes} other {other_bytes}",
        dom_strings as f64 / nodes.max(1) as f64,
        dom_strings as f64 / elems.max(1) as f64
    );
    println!("| bucket | tokens | unique | hit rate | dup bytes | +24B/unique header |");
    println!("|---|---:|---:|---:|---:|---:|");
    tags.line("tag names", 24);
    attr_names.line("attribute names", 24);
    class_tokens.line("class tokens", 24);

    // ---- measured ops (allocations per call) ----
    let body = doc.body().unwrap_or(dom::node::NodeId(0));
    let element_ids: Vec<dom::node::NodeId> = (0..nodes as u32)
        .map(dom::node::NodeId)
        .filter(|&id| doc.node(id).is_some_and(|n| n.is_element()))
        .collect();

    let t0 = snap();
    let text = doc.text_content(body);
    let t_text = diff(t0, snap());
    println!(
        "op text_content(body): {} B out, {} allocs / {} B / {} reallocs",
        text.len(),
        t_text.calls,
        t_text.bytes,
        t_text.reallocs
    );

    let t0 = snap();
    let mut found = 0usize;
    for &id in &element_ids {
        let n = doc.node(id).unwrap();
        if n.get_attr("class").is_some() {
            found += 1;
        }
        if let Some(a) = n.data.as_element().and_then(|e| e.attrs.first()) {
            std::hint::black_box(a);
        }
    }
    let t_attr = diff(t0, snap());
    println!(
        "op getAttribute x{}: {found} hits, {} allocs / {} B (UTF-16 conversions: 0)",
        element_ids.len(),
        t_attr.calls,
        t_attr.bytes
    );

    let t0 = snap();
    let inner = doc.inner_html(body);
    let t_inner = diff(t0, snap());
    println!(
        "op inner_html(body): {} B out, {} allocs / {} B / {} reallocs",
        inner.len(),
        t_inner.calls,
        t_inner.bytes,
        t_inner.reallocs
    );

    let t0 = snap();
    let mut classes = 0usize;
    for &id in &element_ids {
        let n = doc.node(id).unwrap();
        classes += n.class_list().len();
    }
    let t_class = diff(t0, snap());
    println!(
        "op classList x{}: {classes} tokens, {} allocs / {} B (UTF-16 conversions: 0)",
        element_ids.len(),
        t_class.calls,
        t_class.bytes
    );

    // ---- CSS stylesheet retention ----
    let mut css_text = String::new();
    for p in &css_paths {
        css_text.push_str(&std::fs::read_to_string(p).unwrap_or_default());
        css_text.push('\n');
    }
    // Inline <style> blocks of the page are real author CSS too.
    let mut rest = html.as_str();
    while let Some(i) = rest.find("<style") {
        let after = &rest[i..];
        let Some(open_end) = after.find('>') else { break };
        let body_start = i + open_end + 1;
        let Some(close) = rest[body_start..].find("</style>") else { break };
        css_text.push_str(&rest[body_start..body_start + close]);
        css_text.push('\n');
        rest = &rest[body_start + close + 8..];
    }
    let c0 = snap();
    let sheet = css::StyleSheet::parse(&css_text).expect("css");
    let c_parse = diff(c0, snap());
    let c_rss0 = rss_kb();

    let mut decl_prop = DupStat::default();
    let mut decl_value_bytes = 0usize;
    let mut decl_count = 0usize;
    let mut sel_tag_bytes = 0usize;
    let mut sel_id_bytes = 0usize;
    let mut sel_class_bytes = 0usize;
    let mut sel_attr_bytes = 0usize;
    let mut sel_tags = DupStat::default();
    let mut sel_classes = DupStat::default();
    let mut prop_seen: HashMap<String, usize> = HashMap::new();
    let mut sel_tag_seen: HashMap<String, usize> = HashMap::new();
    let mut sel_class_seen: HashMap<String, usize> = HashMap::new();
    let mut sel_count = 0usize;
    for rule in &sheet.rules {
        for sel in &rule.selectors {
            sel_count += 1;
            for (_, comp) in &sel.parts {
                if let Some(t) = &comp.tag {
                    sel_tag_bytes += t.capacity();
                    sel_tags.add(&mut sel_tag_seen, t);
                }
                if let Some(id) = &comp.id {
                    sel_id_bytes += id.capacity();
                }
                for c in &comp.classes {
                    sel_class_bytes += c.capacity();
                    sel_classes.add(&mut sel_class_seen, c);
                }
                for a in &comp.attrs {
                    sel_attr_bytes += a.name.capacity() + a.value.capacity();
                }
            }
        }
        for d in &rule.declarations {
            decl_count += 1;
            decl_prop.add(&mut prop_seen, &d.property);
            decl_value_bytes += d.value.capacity();
        }
    }
    let css_strings = decl_prop.total_bytes
        + decl_value_bytes
        + sel_tag_bytes
        + sel_id_bytes
        + sel_class_bytes
        + sel_attr_bytes;
    println!(
        "## CSS {} B in, {} rules, {sel_count} selectors, {decl_count} declarations",
        css_text.len(),
        sheet.rules.len()
    );
    println!(
        "parse allocs: {} calls / {} B / {} reallocs; string bytes retained: {css_strings} (prop {} value {} sel_tag {} sel_id {} sel_class {} sel_attr {})",
        c_parse.calls,
        c_parse.bytes,
        c_parse.reallocs,
        decl_prop.total_bytes,
        decl_value_bytes,
        sel_tag_bytes,
        sel_id_bytes,
        sel_class_bytes,
        sel_attr_bytes
    );
    println!("| bucket | tokens | unique | hit rate | dup bytes | +24B/unique header |");
    println!("|---|---:|---:|---:|---:|---:|");
    decl_prop.line("css property names", 24);
    sel_tags.line("selector tag names", 24);
    sel_classes.line("selector class tokens", 24);
    let _ = c_rss0;
}