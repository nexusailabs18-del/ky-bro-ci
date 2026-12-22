//! KYVELIX-W471A — DOM memory/startup profile (HN, 1MB, GitHub, TABLE, EMPTYDIV).
//! Run: CARGO_TARGET_DIR=... cargo run --release -p dom --example w471a_profile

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
    heap_attr_name: usize, heap_attr_value: usize, heap_tag: usize,
    unique_attr_values: usize, unique_attr_value_bytes: usize,
    unique_class_values: usize, unique_class_bytes: usize, class_total_bytes: usize,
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
    let mut uniq_vals: std::collections::HashSet<&str> = std::collections::HashSet::new();
    let mut uniq_cls: std::collections::HashSet<&str> = std::collections::HashSet::new();
    for v in payloads {
        for n in v.iter() {
            match &n.data {
                NodeData::Element(e) => {
                    l.elements += 1;
                    l.tags += e.tag_name.capacity();
                    if e.tag_name.capacity() > 0 { l.heap_tag += 1; }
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
                        if at.name.capacity() > 0 { l.heap_attr_name += 1; }
                        if at.value.capacity() > 0 { l.heap_attr_value += 1; }
                        uniq_vals.insert(at.value.as_str());
                        if at.name == "class" {
                            l.class_total_bytes += at.value.len();
                            for t in at.value.split_whitespace() { uniq_cls.insert(t); }
                        }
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
    l.unique_attr_values = uniq_vals.len();
    l.unique_attr_value_bytes = uniq_vals.iter().map(|s| s.len()).sum();
    l.unique_class_values = uniq_cls.len();
    l.unique_class_bytes = uniq_cls.iter().map(|s| s.len()).sum();
    l
}

fn rss_kb() -> u64 {
    let s = std::fs::read_to_string("/proc/self/statm").unwrap_or_default();
    let pages: u64 = s.split_whitespace().nth(1).and_then(|x| x.parse().ok()).unwrap_or(0);
    pages * 4
}

fn profile_fixture(name: &str, html: &str, src: &str) {
    let bytes = html.len();
    println!("\n=== {name} src={src} bytes={bytes}");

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
    println!("heap_strings: tag_heap={} attr_name_heap={} attr_value_heap={} unique_attr_values={} ({}B) unique_class_tokens={} ({}B) class_total={}B",
        l.heap_tag, l.heap_attr_name, l.heap_attr_value, l.unique_attr_values, l.unique_attr_value_bytes,
        l.unique_class_values, l.unique_class_bytes, l.class_total_bytes);

    // scan cache memory after populating all caches
    let root = doc.document_element();
    let _ = doc.get_elements_by_tag_name("div");
    let _ = doc.get_elements_by_class_name("Box-row");
    let _ = doc.get_elements_by_class_name("d-flex");
    let _ = doc.get_elements_by_name("name");
    let _ = doc.get_elements_by_id("id");
    let _ = doc.query_selector_all("div");
    let _ = doc.query_selector_all("tr.Box-row a.Link--primary");
    let _ = doc.query_selector("body");
    if let Some(b) = doc.body() {
        let _ = doc.text_content_cached(b);
        let _ = doc.attr_scan_cached(b, "href");
    }
    let st = doc.scan_cache_stats();
    println!("scan_cache: approx_bytes={} tag_entries={} class_entries={} name_entries={} id_entries={} all_elements={} sel={} root_sel={} first={} text={} attr={} builds={}",
        st.approx_bytes, st.tag_entries, st.class_entries, st.name_entries, st.id_entries, st.all_elements,
        st.selector_cache_entries, st.root_selector_cache_entries, st.first_cache_entries,
        st.text_cache_entries, st.attr_scan_cache_entries, st.builds);
    let _ = root;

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
    println!("sizeof: Document={} DomStore={} Node={} NodeData={} ElementData={} Attr={} InlineStr={} SmallVec2Attr={} ScanCache={}",
        size_of::<dom::Document>(), size_of::<dom::DomStore>(), size_of::<dom::Node>(), size_of::<NodeData>(),
        size_of::<dom::arena::ElementData>(), size_of::<dom::arena::Attr>(),
        size_of::<dom::inline_str::InlineStr>(),
        size_of::<smallvec::SmallVec<[dom::arena::Attr; 2]>>(),
        size_of::<dom::scan_cache::ScanCache>());

    // startup: empty doc + tiny parse
    let (e_med, e_min) = med_min_cpu_us(200, || { std::hint::black_box(dom::Document::new()); });
    let (t_med, t_min) = med_min_cpu_us(200, || { std::hint::black_box(parse_html("<!doctype html><html><body><p>x</p></body></html>")); });
    println!("startup: Document::new med_us={e_med:.3} min_us={e_min:.3}; tiny parse med_us={t_med:.3} min_us={t_min:.3}");

    let (hn, hn_src) = load("/tmp/opencode/w400a-hn.html", || {
        "<!doctype html><html><head><title>HN</title></head><body><a href=\"/x\">x</a></body></html>".to_string()
    });
    let (mb, mb_src) = load("/tmp/opencode/w400a-1mb.html", synth_table);
    let (gh, gh_src) = load("/tmp/opencode/w459a-github.html", || "<html><body><div class=\"a\">x</div></body></html>".to_string());
    let (tab, tab_src) = load("/tmp/opencode/w435a-table.html", synth_table);
    let (emp, emp_src) = load("/tmp/opencode/w447a-emptydiv.html", synth_empty_div);
    profile_fixture("HN", &hn, &hn_src);
    profile_fixture("1MB", &mb, &mb_src);
    profile_fixture("GITHUB", &gh, &gh_src);
    profile_fixture("TABLE", &tab, &tab_src);
    profile_fixture("EMPTYDIV", &emp, &emp_src);

    // 20-doc marginal RSS on HN and 1MB
    for (name, html) in [("HN", &hn), ("1MB", &mb), ("GITHUB", &gh)] {
        let base = rss_kb();
        let docs: Vec<dom::Document> = (0..20).map(|_| parse_html(html)).collect();
        let after = rss_kb();
        println!("rss20 {name}: base={base}KB after={after}KB delta={}KB per_doc={:.1}KB docs={}",
            after - base, (after - base) as f64 / 20.0, docs.len());
        drop(docs);
    }
}
