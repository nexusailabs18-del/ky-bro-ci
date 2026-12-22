//! KYVELIX-W447A — table-heavy HTML parse profile + parity digests.
//! Run: CARGO_TARGET_DIR=... cargo run --release -p dom --example w447a_profile

use dom::html::{parse_html_profiled, ParseProfile, PROFILE_ALLOC_STAGE, PROFILE_STAGE_COUNT};
use dom::{parse_and_extract, parse_html, NativeExtractOptions, NodeType};
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};

struct CountingAlloc;
static ENABLED: AtomicBool = AtomicBool::new(false);
static STAGE_TRACK: AtomicBool = AtomicBool::new(false);
static A_CALLS: AtomicU64 = AtomicU64::new(0);
static A_BYTES: AtomicU64 = AtomicU64::new(0);
static R_CALLS: AtomicU64 = AtomicU64::new(0);
static LIVE_BYTES: AtomicI64 = AtomicI64::new(0);
static STAGE_CALLS: [AtomicU64; PROFILE_STAGE_COUNT] = [
    AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0),
    AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0),
    AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0),
];
static STAGE_BYTES: [AtomicU64; PROFILE_STAGE_COUNT] = [
    AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0),
    AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0),
    AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0),
];

#[inline]
fn note_alloc(layout: Layout) {
    if ENABLED.load(Ordering::Relaxed) {
        A_CALLS.fetch_add(1, Ordering::Relaxed);
        A_BYTES.fetch_add(layout.size() as u64, Ordering::Relaxed);
        LIVE_BYTES.fetch_add(layout.size() as i64, Ordering::Relaxed);
        if STAGE_TRACK.load(Ordering::Relaxed) {
            let s = PROFILE_ALLOC_STAGE.load(Ordering::Relaxed) as usize;
            if s < PROFILE_STAGE_COUNT {
                STAGE_CALLS[s].fetch_add(1, Ordering::Relaxed);
                STAGE_BYTES[s].fetch_add(layout.size() as u64, Ordering::Relaxed);
            }
        }
    }
}

unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let p = unsafe { System.alloc(layout) };
        if !p.is_null() { note_alloc(layout); }
        p
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let p = unsafe { System.alloc_zeroed(layout) };
        if !p.is_null() { note_alloc(layout); }
        p
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        if ENABLED.load(Ordering::Relaxed) {
            LIVE_BYTES.fetch_sub(layout.size() as i64, Ordering::Relaxed);
        }
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let p = unsafe { System.realloc(ptr, layout, new_size) };
        if !p.is_null() && ENABLED.load(Ordering::Relaxed) {
            R_CALLS.fetch_add(1, Ordering::Relaxed);
            LIVE_BYTES.fetch_add(new_size as i64 - layout.size() as i64, Ordering::Relaxed);
        }
        p
    }
}
#[global_allocator]
static ALLOC: CountingAlloc = CountingAlloc;

#[repr(C)]
struct Timespec { tv_sec: i64, tv_nsec: i64 }
extern "C" { fn clock_gettime(clk_id: i32, tp: *mut Timespec) -> i32; }
fn cpu_ns() -> u64 {
    let mut ts = Timespec { tv_sec: 0, tv_nsec: 0 };
    unsafe { clock_gettime(3, &mut ts); }
    (ts.tv_sec as u64) * 1_000_000_000 + (ts.tv_nsec as u64)
}
fn med_min_cpu_us<F: FnMut()>(runs: usize, mut f: F) -> (f64, f64) {
    let mut v = Vec::with_capacity(runs);
    for _ in 0..runs {
        let t = cpu_ns();
        f();
        v.push((cpu_ns() - t) as f64 / 1000.0);
    }
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    (v[v.len() / 2], v[0])
}
#[derive(Default)]
struct Counts { calls: u64, bytes: u64, reallocs: u64, retained: i64 }
fn begin(stage: bool) {
    A_CALLS.store(0, Ordering::Relaxed);
    A_BYTES.store(0, Ordering::Relaxed);
    R_CALLS.store(0, Ordering::Relaxed);
    LIVE_BYTES.store(0, Ordering::Relaxed);
    STAGE_TRACK.store(stage, Ordering::Relaxed);
    if stage {
        for i in 0..PROFILE_STAGE_COUNT {
            STAGE_CALLS[i].store(0, Ordering::Relaxed);
            STAGE_BYTES[i].store(0, Ordering::Relaxed);
        }
        PROFILE_ALLOC_STAGE.store(0, Ordering::Relaxed);
    }
    ENABLED.store(true, Ordering::Relaxed);
}
fn end() -> Counts {
    ENABLED.store(false, Ordering::Relaxed);
    STAGE_TRACK.store(false, Ordering::Relaxed);
    Counts {
        calls: A_CALLS.load(Ordering::Relaxed),
        bytes: A_BYTES.load(Ordering::Relaxed),
        reallocs: R_CALLS.load(Ordering::Relaxed),
        retained: LIVE_BYTES.load(Ordering::Relaxed),
    }
}

fn fnv(h: &mut u64, bytes: &[u8]) { for &b in bytes { *h ^= b as u64; *h = h.wrapping_mul(0x100000001b3); } }
fn fnv_u(h: &mut u64, v: u64) { fnv(h, &v.to_le_bytes()); }
fn fnv_s(h: &mut u64, s: &str) { fnv_u(h, s.len() as u64); fnv(h, s.as_bytes()); }
fn digest_doc(doc: &dom::Document) -> u64 {
    let mut h = 0xcbf29ce484222325u64;
    fnv_u(&mut h, doc.arena.len() as u64);
    fnv_u(&mut h, doc.document_children.len() as u64);
    for &id in &doc.document_children { fnv_u(&mut h, id.0 as u64); }
    for i in 0..doc.arena.len() as u32 {
        let id = dom::node::NodeId(i);
        match doc.arena.node_type(id) {
            Some(NodeType::Element) => {
                let n = doc.node(id).unwrap();
                fnv(&mut h, b"E");
                if let Some(e) = n.data.as_element() {
                    fnv_s(&mut h, &e.tag_name);
                    fnv_s(&mut h, e.namespace.as_deref().unwrap_or(""));
                    fnv_u(&mut h, e.attrs.len() as u64);
                    for a in e.attrs.iter() { fnv_s(&mut h, &a.name); fnv_s(&mut h, &a.value); }
                }
                fnv_u(&mut h, doc.parent(id).map(|p| p.0 as u64).unwrap_or(u64::MAX));
                let ch = doc.children(id).unwrap_or(&[]);
                fnv_u(&mut h, ch.len() as u64);
                for &c in ch { fnv_u(&mut h, c.0 as u64); }
            }
            Some(NodeType::Text) => { fnv(&mut h, b"T"); fnv_s(&mut h, doc.node(id).unwrap().data.as_text().unwrap_or("")); }
            Some(NodeType::Comment) => { fnv(&mut h, b"C"); if let Some(dom::NodeData::Comment(c)) = doc.node(id).map(|n| &n.data) { fnv_s(&mut h, c); } }
            Some(NodeType::Doctype) => { fnv(&mut h, b"D"); }
            Some(NodeType::DocumentFragment) => { fnv(&mut h, b"F"); }
            Some(NodeType::ProcessingInstruction) => { fnv(&mut h, b"P"); if let Some(n) = doc.node(id) { if let Some((t, d)) = n.data.as_processing_instruction() { fnv_s(&mut h, t); fnv_s(&mut h, d); } } }
            _ => { fnv(&mut h, b"_"); }
        }
    }
    h
}
fn digest_extract(e: &dom::NativeExtraction) -> u64 {
    let mut h = 0xcbf29ce484222325u64;
    fnv_s(&mut h, &e.title); fnv_s(&mut h, &e.text);
    fnv_u(&mut h, e.attrs.len() as u64);
    for a in &e.attrs { fnv_u(&mut h, a.node.0 as u64); fnv_s(&mut h, &a.tag); fnv_s(&mut h, &a.name); fnv_s(&mut h, &a.value); }
    fnv_u(&mut h, e.links.len() as u64);
    for l in &e.links { fnv_u(&mut h, l.node.0 as u64); fnv_s(&mut h, &l.href); fnv_s(&mut h, l.resolved.as_deref().unwrap_or("")); fnv_s(&mut h, &l.text); }
    fnv_u(&mut h, e.nodes.len() as u64);
    for n in &e.nodes { fnv_u(&mut h, n.node.0 as u64); fnv_s(&mut h, &n.tag); fnv_u(&mut h, n.depth as u64); }
    fnv_u(&mut h, e.elements_visited as u64); fnv_u(&mut h, e.text_nodes as u64);
    fnv_u(&mut h, e.hidden_nodes_skipped as u64); fnv_u(&mut h, e.excluded_nodes_skipped as u64);
    fnv_u(&mut h, e.truncated as u64); fnv_u(&mut h, e.has_scripts as u64);
    fnv_u(&mut h, e.has_stylesheets as u64); fnv_u(&mut h, e.css_visibility_unresolved as u64);
    fnv_s(&mut h, &e.metadata.title); fnv_u(&mut h, e.metadata.slots as u64);
    fnv_u(&mut h, e.metadata.live_nodes as u64); fnv_u(&mut h, e.metadata.quirks_mode as u64);
    h
}

const STAGE_NAMES: [&str; PROFILE_STAGE_COUNT] = [
    "other", "tok_data", "tok_tag", "tok_attr", "tok_attr_val", "tok_rawtext",
    "tok_comment", "tree_create", "tree_attr", "tree_insert", "tree_text", "tree_other",
];

fn profile_fixture(name: &str, html: &str, iters: usize, stage: bool) {
    let (p_med, p_min) = med_min_cpu_us(15, || { std::hint::black_box(parse_html(html)); });
    begin(false);
    let doc = parse_html(html);
    let pc = end();
    let doc_digest = digest_doc(&doc);
    let opts = NativeExtractOptions::default();
    let (f_med, f_min) = med_min_cpu_us(11, || { std::hint::black_box(parse_and_extract(html, &opts).unwrap()); });
    begin(false);
    let res = parse_and_extract(html, &opts).unwrap();
    let fc = end();
    let ext_digest = digest_extract(&res.extraction);
    println!("{name} bytes={} parse_med_us={p_med:.1} parse_min_us={p_min:.1} alloc_calls={} alloc_bytes={} reallocs={} retained={} doc_digest={doc_digest:016x} extract_med_us={f_med:.1} extract_min_us={f_min:.1} extract_allocs={} extract_reallocs={} extract_retained={} extract_digest={ext_digest:016x}",
        html.len(), pc.calls, pc.bytes, pc.reallocs, pc.retained, fc.calls, fc.reallocs, fc.retained);
    drop(res);
    if stage {
        begin(true);
        let (_d, p): (dom::Document, ParseProfile) = parse_html_profiled(html);
        let c = end();
        println!("{name} profile_total_ms={:.3} preprocess={:.3} reserve={:.3} tokenize={:.3} tree={:.3} alloc={:.3} attr={:.3} insert={:.3} tok_data={:.3} tok_start={:.3} tok_end={:.3} tree_start={:.3} tree_end={:.3} tree_text={:.3} scope_q={} scope_rebuild={} push_checks={}",
            p.total_ns as f64/1e6, p.preprocess_ns as f64/1e6, p.reserve_ns as f64/1e6,
            p.tokenize_ns as f64/1e6, p.tree_ns as f64/1e6, p.alloc_ns as f64/1e6,
            p.attr_ns as f64/1e6, p.insert_ns as f64/1e6, p.tok_data_ns as f64/1e6,
            p.tok_start_ns as f64/1e6, p.tok_end_ns as f64/1e6, p.tree_start_ns as f64/1e6,
            p.tree_end_ns as f64/1e6, p.tree_text_ns as f64/1e6,
            p.scope_queries, p.scope_rebuilds, p.scope_push_checks);
        let mut line = format!("{name} stage_allocs total={} reallocs={}", c.calls, c.reallocs);
        for i in 0..PROFILE_STAGE_COUNT {
            let n = STAGE_CALLS[i].load(Ordering::Relaxed);
            if n > 0 { line.push_str(&format!(" {}={}/{}B", STAGE_NAMES[i], n, STAGE_BYTES[i].load(Ordering::Relaxed))); }
        }
        println!("{line}");
    }
    if iters > 0 {
        let c0 = cpu_ns();
        let mut acc = 0usize;
        for _ in 0..iters { let d = parse_html(html); acc += d.arena.live_count(); }
        let cpu = (cpu_ns() - c0) as f64 / 1e9;
        std::hint::black_box(acc);
        println!("{name} throughput_parse_{iters} cpu_ms={:.1} ms_per_iter={:.3} iters_per_sec={:.1}", cpu*1000.0, cpu*1000.0/iters as f64, iters as f64/cpu);
    }
}

fn main() {
    let fixtures = [
        ("HN", "/tmp/opencode/w400a-hn.html", 1000usize, false),
        ("1MB", "/tmp/opencode/w400a-1mb.html", 1000, false),
        ("TABLE", "/tmp/opencode/w435a-table.html", 1000, true),
        ("NESTED", "/tmp/opencode/w447a-nested.html", 1000, true),
        ("100K", "/tmp/opencode/w447a-100k.html", 100, true),
    ];
    let only = std::env::var("W447A_ONLY").ok();
    let quick = std::env::var_os("W447A_QUICK").is_some();
    for (name, path, iters, stage) in fixtures {
        if let Some(o) = &only {
            if !o.split(',').any(|x| x == name) { continue; }
        }
        let html = std::fs::read_to_string(path).unwrap();
        profile_fixture(name, &html, if quick { 0 } else { iters }, stage);
    }
    if let Ok(extra) = std::env::var("W447A_EXTRA") {
        for spec in extra.split(',') {
            let mut parts = spec.splitn(2, ':');
            let name = parts.next().unwrap_or("EXTRA");
            let path = parts.next().unwrap_or("");
            if let Ok(html) = std::fs::read_to_string(path) {
                profile_fixture(name, &html, 0, false);
            }
        }
    }
}
