//! KYVELIX-W440A — DOM payload memory composition + parse/alloc/parity profile.
//! Run: CARGO_TARGET_DIR=... cargo run --release -p dom --example w440a_profile

use dom::{parse_and_extract, parse_html, NativeExtractOptions, NodeData, NodeType};
use std::alloc::{GlobalAlloc, Layout, System};
use std::mem::size_of;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};

struct CountingAlloc;
static ENABLED: AtomicBool = AtomicBool::new(false);
static A_CALLS: AtomicU64 = AtomicU64::new(0);
static A_BYTES: AtomicU64 = AtomicU64::new(0);
static R_CALLS: AtomicU64 = AtomicU64::new(0);
static LIVE_BYTES: AtomicI64 = AtomicI64::new(0);

unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let p = unsafe { System.alloc(layout) };
        if !p.is_null() && ENABLED.load(Ordering::Relaxed) {
            A_CALLS.fetch_add(1, Ordering::Relaxed);
            A_BYTES.fetch_add(layout.size() as u64, Ordering::Relaxed);
            LIVE_BYTES.fetch_add(layout.size() as i64, Ordering::Relaxed);
        }
        p
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let p = unsafe { System.alloc_zeroed(layout) };
        if !p.is_null() && ENABLED.load(Ordering::Relaxed) {
            A_CALLS.fetch_add(1, Ordering::Relaxed);
            A_BYTES.fetch_add(layout.size() as u64, Ordering::Relaxed);
            LIVE_BYTES.fetch_add(layout.size() as i64, Ordering::Relaxed);
        }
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
fn begin() {
    A_CALLS.store(0, Ordering::Relaxed);
    A_BYTES.store(0, Ordering::Relaxed);
    R_CALLS.store(0, Ordering::Relaxed);
    LIVE_BYTES.store(0, Ordering::Relaxed);
    ENABLED.store(true, Ordering::Relaxed);
}
fn end() -> Counts {
    ENABLED.store(false, Ordering::Relaxed);
    Counts {
        calls: A_CALLS.load(Ordering::Relaxed),
        bytes: A_BYTES.load(Ordering::Relaxed),
        reallocs: R_CALLS.load(Ordering::Relaxed),
        retained: LIVE_BYTES.load(Ordering::Relaxed),
    }
}

fn synth_table() -> String {
    let mut s = String::from("<!doctype html><html><head><title>table heavy</title></head><body><table><tbody>");
    let mut i = 0;
    while s.len() < 1_000_000 {
        s.push_str(&format!("<tr class=\"row\" data-id=\"{i}\"><td class=\"c\">{i}</td><td class=\"c\"><span>item &amp; {i}</span></td><td class=\"num\">{}</td><td><a href=\"/item/{i}\" title=\"t{i}\">link {i}</a></td></tr>\n", i * 37 % 1000));
        i += 1;
    }
    s.push_str("</tbody></table></body></html>");
    s
}
fn synth_script() -> String {
    let mut s = String::from("<!doctype html><html><head><title>script style heavy</title>");
    for _ in 0..200 { s.push_str("<style>.a{color:red;margin:0 auto;padding:4px 8px}.b>.c{display:none}</style>"); }
    s.push_str("</head><body>");
    let mut k = 0;
    while s.len() < 700_000 {
        s.push_str(&format!("<div class=\"a b\" id=\"d{k}\"><style>.x{k}{{font-size:12px}}</style><script>var x{k} = {{a:1,b:\"str & <tag>\"}}; function f{k}(v){{return v+{k};}}</script><p>text {k} &amp; more</p></div>\n"));
        k += 1;
    }
    s.push_str("</body></html>");
    s
}
fn synth_empty_div() -> String {
    let mut s = String::with_capacity(1_100_000);
    s.push_str("<!doctype html><html><head><title>empty divs</title></head><body>");
    while s.len() < 1_000_000 { s.push_str("<div></div>"); }
    s.push_str("</body></html>");
    s
}
fn load(path: &str, fb: impl FnOnce() -> String) -> (String, String) {
    match std::fs::read_to_string(path) {
        Ok(s) => (s, path.to_string()),
        Err(_) => (fb(), "synthetic".to_string()),
    }
}
fn fnv(h: &mut u64, bytes: &[u8]) {
    for &b in bytes { *h ^= b as u64; *h = h.wrapping_mul(0x100000001b3); }
}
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
            Some(NodeType::Text) => {
                fnv(&mut h, b"T");
                fnv_s(&mut h, doc.node(id).unwrap().data.as_text().unwrap_or(""));
            }
            Some(NodeType::Comment) => {
                fnv(&mut h, b"C");
                if let Some(dom::NodeData::Comment(c)) = doc.node(id).map(|n| &n.data) { fnv_s(&mut h, c); }
            }
            Some(NodeType::Doctype) => { fnv(&mut h, b"D"); }
            Some(NodeType::DocumentFragment) => { fnv(&mut h, b"F"); }
            Some(NodeType::ProcessingInstruction) => {
                fnv(&mut h, b"P");
                if let Some(n) = doc.node(id) {
                    if let Some((t, d)) = n.data.as_processing_instruction() { fnv_s(&mut h, t); fnv_s(&mut h, d); }
                }
            }
            _ => { fnv(&mut h, b"_"); }
        }
    }
    h
}
fn digest_extract(e: &dom::NativeExtraction) -> u64 {
    let mut h = 0xcbf29ce484222325u64;
    fnv_s(&mut h, &e.title);
    fnv_s(&mut h, &e.text);
    fnv_u(&mut h, e.attrs.len() as u64);
    for a in &e.attrs { fnv_u(&mut h, a.node.0 as u64); fnv_s(&mut h, &a.tag); fnv_s(&mut h, &a.name); fnv_s(&mut h, &a.value); }
    fnv_u(&mut h, e.links.len() as u64);
    for l in &e.links { fnv_u(&mut h, l.node.0 as u64); fnv_s(&mut h, &l.href); fnv_s(&mut h, l.resolved.as_deref().unwrap_or("")); fnv_s(&mut h, &l.text); }
    fnv_u(&mut h, e.nodes.len() as u64);
    for n in &e.nodes { fnv_u(&mut h, n.node.0 as u64); fnv_s(&mut h, &n.tag); fnv_u(&mut h, n.depth as u64); }
    fnv_u(&mut h, e.elements_visited as u64);
    fnv_u(&mut h, e.text_nodes as u64);
    fnv_u(&mut h, e.hidden_nodes_skipped as u64);
    fnv_u(&mut h, e.excluded_nodes_skipped as u64);
    fnv_u(&mut h, e.truncated as u64);
    fnv_u(&mut h, e.has_scripts as u64);
    fnv_u(&mut h, e.has_stylesheets as u64);
    fnv_u(&mut h, e.css_visibility_unresolved as u64);
    fnv_s(&mut h, &e.metadata.title);
    fnv_u(&mut h, e.metadata.slots as u64);
    fnv_u(&mut h, e.metadata.live_nodes as u64);
    fnv_u(&mut h, e.metadata.quirks_mode as u64);
    h
}

fn cap_bytes<T>(v: &Vec<T>) -> usize { v.capacity() * size_of::<T>() }

#[derive(Default)]
struct Ledger {
    slots: usize, live: usize, elements: usize, texts: usize,
    hot_cols: usize, hot_detail: String,
    children_spill: usize,
    payload_structs: usize, payload_used: usize,
    attr_spill: usize, attr_headers: usize, tags: usize, ns: usize,
    attr_name: usize, attr_value: usize, text_bytes: usize, comment_bytes: usize, other_str: usize,
    attr_hist: [usize; 6],
}

fn ledger(doc: &dom::Document) -> Ledger {
    let a = &doc.arena;
    let mut l = Ledger { slots: a.node_type_array.len(), live: a.live_count(), ..Default::default() };
    let parts: Vec<(&str, usize)> = vec![
        ("type", cap_bytes(&a.node_type_array)),
        ("parent", cap_bytes(&a.parent_index_array)),
        ("children", cap_bytes(&a.children_array)),
        ("prev", cap_bytes(&a.prev_sibling_array)),
        ("next", cap_bytes(&a.next_sibling_array)),
        ("flags", cap_bytes(&a.flags_array)),
        ("stylev", cap_bytes(&a.style_version_array)),
        ("archslot", cap_bytes(&a.archetype_slot_array)),
        ("childidx", cap_bytes(&a.child_index_array)),
        ("elemidx", cap_bytes(&a.element_index_array)),
        ("elemcnt", cap_bytes(&a.element_count_array)),
        ("gen", cap_bytes(&a.slot_generation_array)),
        ("wslot", cap_bytes(&a.wrapper_slot_array)),
        ("wver", cap_bytes(&a.wrapper_version_array)),
    ];
    for (n, b) in &parts {
        l.hot_cols += *b;
        if *b > 0 { l.hot_detail.push_str(&format!("{n}={b} ")); }
    }
    for c in a.children_array.iter() {
        if c.spilled() { l.children_spill += c.capacity() * size_of::<dom::node::NodeId>(); }
    }
    let payloads: [&Vec<dom::Node>; 6] = [
        &a.element_array, &a.text_content_array, &a.comment_array,
        &a.doctype_array, &a.fragment_array, &a.pi_array,
    ];
    for v in payloads {
        l.payload_structs += cap_bytes(v);
        l.payload_used += v.len() * size_of::<dom::Node>();
    }
    for v in payloads {
        for n in v.iter() {
            match &n.data {
                NodeData::Element(e) => {
                    l.elements += 1;
                    l.tags += e.tag_name.capacity();
                    if let Some(ns) = &e.namespace { l.ns += ns.capacity(); }
                    let al = e.attrs.len();
                    l.attr_hist[al.min(5)] += 1;
                    l.attr_headers += al * size_of::<dom::arena::Attr>();
                    if e.attrs.spilled() {
                        l.attr_spill += e.attrs.capacity() * size_of::<dom::arena::Attr>();
                    }
                    for at in e.attrs.iter() {
                        l.attr_name += at.name.capacity();
                        l.attr_value += at.value.capacity();
                    }
                }
                NodeData::Text(t) => { l.texts += 1; l.text_bytes += t.capacity(); }
                NodeData::Comment(c) => { l.comment_bytes += c.capacity(); }
                NodeData::Doctype { name, public_id, system_id } => {
                    l.other_str += name.capacity() + public_id.capacity() + system_id.capacity();
                }
                NodeData::ProcessingInstruction { target, data } => {
                    l.other_str += target.capacity() + data.capacity();
                }
                NodeData::DocumentFragment => {}
            }
        }
    }
    l
}

fn profile_fixture(name: &str, html: &str, src: &str) {
    let bytes = html.len();
    println!("\n=== {name} src={src} bytes={bytes}");

    // parse timing (CPU-time med/min)
    let (p_med, p_min) = med_min_cpu_us(15, || { std::hint::black_box(parse_html(html)); });
    begin();
    let doc = parse_html(html);
    let pc = end();
    let l = ledger(&doc);
    let total = l.hot_cols + l.children_spill + l.payload_structs + l.attr_spill
        + l.tags + l.ns + l.attr_name + l.attr_value + l.text_bytes + l.comment_bytes + l.other_str;
    println!("parse_only med_us={p_med:.1} min_us={p_min:.1} alloc_calls={} alloc_bytes={} reallocs={} retained={} slots={} live={} digest={:016x}",
        pc.calls, pc.bytes, pc.reallocs, pc.retained, l.slots, l.live, digest_doc(&doc));
    println!("ledger total={total} ({:.1} B/slot, {:.1} B/live) hot_cols={} children_spill={} payload_structs={} (cap={} used={}) attr_spill={} tags={} ns={} attr_name={} attr_value={} text={} comment={} other={}",
        total as f64 / l.slots.max(1) as f64, total as f64 / l.live.max(1) as f64,
        l.hot_cols, l.children_spill, l.payload_structs, l.payload_structs, l.payload_used,
        l.attr_spill, l.tags, l.ns, l.attr_name, l.attr_value, l.text_bytes, l.comment_bytes, l.other_str);
    println!("hot_detail: {}", l.hot_detail);
    println!("elements={} texts={} avg_attrs={:.2} zero_attr_el={} hist(0,1,2,3,4,5+)={:?} attr_headers={}",
        l.elements, l.texts,
        if l.elements > 0 { (l.attr_hist.iter().enumerate().map(|(i, c)| i * c).sum::<usize>() as f64) / l.elements as f64 } else { 0.0 },
        l.attr_hist[0], l.attr_hist, l.attr_headers);
    let sizes = format!("sizeof Node={} NodeData={} ElementData={} Attr={} SmallVec2Attr={} SmallVec4Attr={} ColumnChildren={}",
        size_of::<dom::Node>(), size_of::<NodeData>(), size_of::<dom::arena::ElementData>(),
        size_of::<dom::arena::Attr>(),
        size_of::<smallvec::SmallVec<[dom::arena::Attr; 2]>>(),
        size_of::<smallvec::SmallVec<[dom::arena::Attr; 4]>>(),
        size_of::<smallvec::SmallVec<[dom::node::NodeId; 4]>>());
    println!("{sizes}");

    // parse+extract
    let opts = NativeExtractOptions::default();
    let (f_med, f_min) = med_min_cpu_us(11, || {
        std::hint::black_box(parse_and_extract(html, &opts).unwrap());
    });
    begin();
    let res = parse_and_extract(html, &opts).unwrap();
    let fc = end();
    println!("parse_extract med_us={f_med:.1} min_us={f_min:.1} alloc_calls={} alloc_bytes={} reallocs={} retained={} doc_digest={:016x} extract_digest={:016x} title={:?} text_bytes={} attrs={} links={}",
        fc.calls, fc.bytes, fc.reallocs, fc.retained, digest_doc(&res.document), digest_extract(&res.extraction),
        res.extraction.title, res.extraction.text.len(), res.extraction.attrs.len(), res.extraction.links.len());
}

fn main() {
    let (hn, hn_src) = load("/tmp/opencode/w400a-hn.html", || {
        "<!doctype html><html><head><title>HN</title></head><body><a href=\"/x\">x</a></body></html>".to_string()
    });
    let (mb, mb_src) = load("/tmp/opencode/w400a-1mb.html", synth_table);
    let (tab, tab_src) = load("/tmp/opencode/w435a-table.html", synth_table);
    let (scr, scr_src) = load("/tmp/opencode/w435a-script.html", synth_script);
    let emp = synth_empty_div();
    println!("sizeof sizes: Node={} NodeData={} ElementData={} Attr={}",
        size_of::<dom::Node>(), size_of::<NodeData>(), size_of::<dom::arena::ElementData>(), size_of::<dom::arena::Attr>());
    profile_fixture("HN", &hn, &hn_src);
    profile_fixture("1MB", &mb, &mb_src);
    profile_fixture("TABLE", &tab, &tab_src);
    profile_fixture("SCRIPT", &scr, &scr_src);
    profile_fixture("EMPTYDIV", &emp, "synthetic");
}
