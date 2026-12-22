//! KYVELIX-W430A — compact bridge payload benchmarks (release):
//! single-node record cost, full HN tree + 10k-node subtree payload bytes /
//! µs / allocs, common bridge builders, and a JSON-per-call estimate.
//!
//! Run:
//!   CARGO_TARGET_DIR=... cargo run --release -p dom --example w430a_payload_bench

use dom::node::NodeId;
use dom::{
    parse_html, Document, ExtractionOptions, NodeType, RECORD_ALL, RECORD_PARENT, RECORD_TAG,
};
use std::alloc::{GlobalAlloc, Layout, System};
use std::fmt::Write as _;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Instant;

struct CountingAlloc;
static ENABLED: AtomicBool = AtomicBool::new(false);
static A_CALLS: AtomicU64 = AtomicU64::new(0);
static A_BYTES: AtomicU64 = AtomicU64::new(0);
static R_CALLS: AtomicU64 = AtomicU64::new(0);

unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let p = unsafe { System.alloc(layout) };
        if ENABLED.load(Ordering::Relaxed) && !p.is_null() {
            A_CALLS.fetch_add(1, Ordering::Relaxed);
            A_BYTES.fetch_add(layout.size() as u64, Ordering::Relaxed);
        }
        p
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let p = unsafe { System.alloc_zeroed(layout) };
        if ENABLED.load(Ordering::Relaxed) && !p.is_null() {
            A_CALLS.fetch_add(1, Ordering::Relaxed);
            A_BYTES.fetch_add(layout.size() as u64, Ordering::Relaxed);
        }
        p
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let p = unsafe { System.realloc(ptr, layout, new_size) };
        if ENABLED.load(Ordering::Relaxed) && !p.is_null() {
            R_CALLS.fetch_add(1, Ordering::Relaxed);
        }
        p
    }
}

#[global_allocator]
static ALLOC: CountingAlloc = CountingAlloc;

#[allow(dead_code)]
struct AllocStat {
    calls: u64,
    bytes: u64,
    reallocs: u64,
}

fn measure_alloc<R, F: FnMut() -> R>(mut f: F) -> (R, AllocStat) {
    A_CALLS.store(0, Ordering::SeqCst);
    A_BYTES.store(0, Ordering::SeqCst);
    R_CALLS.store(0, Ordering::SeqCst);
    ENABLED.store(true, Ordering::SeqCst);
    let r = f();
    ENABLED.store(false, Ordering::SeqCst);
    (
        r,
        AllocStat {
            calls: A_CALLS.load(Ordering::SeqCst),
            bytes: A_BYTES.load(Ordering::SeqCst),
            reallocs: R_CALLS.load(Ordering::SeqCst),
        },
    )
}

fn med_us<F: FnMut()>(runs: usize, mut f: F) -> (f64, f64) {
    let mut v = Vec::with_capacity(runs);
    for _ in 0..runs {
        let t = Instant::now();
        f();
        v.push(t.elapsed().as_secs_f64() * 1e6);
    }
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    (v[v.len() / 2], v[v.len() - 1])
}

fn load_hn() -> String {
    for p in ["/tmp/opencode/w400a-hn.html", "/tmp/opencode/w391a-hn.html"] {
        if let Ok(s) = std::fs::read_to_string(p) {
            return s;
        }
    }
    let mut s = String::from(
        "<!doctype html><html><head><title>HN</title></head><body><center><table id=hnmain>",
    );
    for i in 0..200 {
        write!(
            s,
            "<tr class='athing' id='{}'><td class=title><a href='https://example.test/{}'>Story {}</a></td></tr>",
            i, i, i
        )
        .unwrap();
    }
    s.push_str("</table></center></body></html>");
    s
}

fn build_10k_html() -> String {
    // Subtree rooted at `#t`: 1 root div + 9,999 empty <i> leaves = 10,000
    // element nodes, 2 attrs per leaf (class + data-i).
    let mut s = String::with_capacity(600_000);
    s.push_str("<html><body><div id='t'>");
    for i in 0..9_999 {
        write!(s, "<i class='n' data-i='{i}'></i>").unwrap();
    }
    s.push_str("</div></body></html>");
    s
}

fn count_stats(doc: &Document, root: NodeId) -> (usize, usize, usize) {
    let mut nodes = 0usize;
    let mut elements = 0usize;
    let mut attrs = 0usize;
    let mut stack = vec![root];
    while let Some(id) = stack.pop() {
        if !doc.arena.is_live(id) {
            continue;
        }
        nodes += 1;
        if let Some(node) = doc.node(id) {
            if let Some(e) = node.data.as_element() {
                elements += 1;
                attrs += e.attrs.len();
            }
        }
        if let Some(children) = doc.children(id) {
            for &c in children.iter().rev() {
                stack.push(c);
            }
        }
    }
    (nodes, elements, attrs)
}

fn preorder_ids(doc: &Document, root: NodeId, out: &mut Vec<NodeId>) {
    out.push(root);
    if let Some(children) = doc.children(root) {
        for &c in children {
            preorder_ids(doc, c, out);
        }
    }
}

fn json_escape(out: &mut String, s: &str) {
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
}

/// One node serialized the way the current JSON-per-call bridge does
/// (node ids as numbers; same logical fields as a payload node record).
fn json_node_estimate(doc: &Document, id: NodeId, out: &mut String) {
    out.clear();
    out.push('{');
    let nt = match doc.arena.node_type(id) {
        Some(NodeType::Element) => 1,
        Some(NodeType::Text) => 3,
        Some(NodeType::ProcessingInstruction) => 7,
        Some(NodeType::Comment) => 8,
        Some(NodeType::Doctype) => 10,
        Some(NodeType::DocumentFragment) => 11,
        _ => 0,
    };
    let _ = write!(
        out,
        "\"t\":{},\"f\":{},\"v\":{},\"h\":{}",
        nt,
        doc.arena.flags(id).bits(),
        doc.wrapper_version(id),
        id.0
    );
    let tag = doc
        .node(id)
        .and_then(|n| n.data.as_element().map(|e| e.tag_name.as_str()))
        .unwrap_or("");
    out.push_str(",\"tag\":\"");
    json_escape(out, tag);
    out.push_str("\",\"attrs\":[");
    if let Some(e) = doc.node(id).and_then(|n| n.data.as_element()) {
        for (i, a) in e.attrs.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str("[\"");
            json_escape(out, &a.name);
            out.push_str("\",\"");
            json_escape(out, &a.value);
            out.push_str("\"]");
        }
    }
    out.push_str("],\"parent\":");
    let _ = write!(
        out,
        "{},\"prev\":{},\"next\":{},\"children\":[",
        doc.parent(id).map(|p| p.0).map(|v| v.to_string()).unwrap_or_else(|| "null".into()),
        doc.prev_sibling(id).map(|p| p.0).map(|v| v.to_string()).unwrap_or_else(|| "null".into()),
        doc.next_sibling(id).map(|p| p.0).map(|v| v.to_string()).unwrap_or_else(|| "null".into()),
    );
    if let Some(children) = doc.children(id) {
        for (i, c) in children.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            let _ = write!(out, "{}", c.0);
        }
    }
    out.push_str("]}");
}

#[allow(dead_code)]
struct TreeResult {
    bytes: usize,
    cold_allocs: u64,
    warm_us: f64,
    warm_allocs: u64,
    nodes: usize,
    live_handles: usize,
}

fn bench_tree(name: &str, doc: &mut Document, root: NodeId) -> TreeResult {
    let mut buf = Vec::new();
    let (n, cold) = measure_alloc(|| doc.payload_subtree(root, RECORD_ALL, &mut buf));
    let bytes = buf.len();
    let live_handles = doc.wrapper_live_count();
    let (warm_us, _) = med_us(50, || {
        let _ = doc.payload_subtree(root, RECORD_ALL, &mut buf);
    });
    let (_, warm_stat) = measure_alloc(|| {
        let _ = doc.payload_subtree(root, RECORD_ALL, &mut buf);
    });
    println!("TREE|{name}|nodes={n}|bytes={bytes}|cold_allocs={}|warm_us={warm_us:.1}|warm_allocs={}|live_handles={live_handles}|node_avg_bytes={:.1}",
        cold.calls, warm_stat.calls, bytes as f64 / n.max(1) as f64);
    TreeResult {
        bytes,
        cold_allocs: cold.calls,
        warm_us,
        warm_allocs: warm_stat.calls,
        nodes: n,
        live_handles,
    }
}

fn bench_json_estimate(name: &str, doc: &Document, root: NodeId, payload: &TreeResult) {
    let mut ids = Vec::new();
    preorder_ids(doc, root, &mut ids);
    let mut scratch = String::with_capacity(256);
    let mut bytes_total = 0usize;
    let (_, stat) = measure_alloc(|| {
        bytes_total = 0;
        for &id in &ids {
            json_node_estimate(doc, id, &mut scratch);
            bytes_total += scratch.len();
        }
    });
    let (json_us, _) = med_us(50, || {
        let mut total = 0usize;
        for &id in &ids {
            json_node_estimate(doc, id, &mut scratch);
            total += scratch.len();
        }
        std::hint::black_box(total);
    });
    let n = ids.len();
    // W386A: JSON-per-call host tax ~3 µs + DOM bridge ~12 µs/op = ~15 µs/op
    // if each node is fetched by its own host call.
    let per_call_est_us = n as f64 * 15.0;
    println!(
        "JSON|{name}|nodes={n}|json_bytes={bytes_total}|payload_bytes={}|ratio={:.2}x|json_build_us={json_us:.1}|json_allocs={}|payload_warm_us={:.1}|per_call_15us_est={per_call_est_us:.1}us",
        payload.bytes,
        bytes_total as f64 / payload.bytes.max(1) as f64,
        stat.calls,
        payload.warm_us,
    );
}

fn main() {
    // --- HN fixture ---
    let hn_html = load_hn();
    let mut hn = parse_html(&hn_html);
    let hn_root = hn.document_element().unwrap();
    let (hn_nodes_all, hn_el_all, hn_attrs_all) = {
        // Whole-arena counts (matches W421A 1208/785/1013 reporting).
        let mut n = 0;
        let mut e = 0;
        let mut a = 0;
        for i in 0..hn.arena.len() {
            let id = NodeId(i as u32);
            if !hn.arena.is_live(id) {
                continue;
            }
            n += 1;
            if let Some(node) = hn.node(id) {
                if let Some(el) = node.data.as_element() {
                    e += 1;
                    a += el.attrs.len();
                }
            }
        }
        (n, e, a)
    };
    let (hn_tree_nodes, hn_tree_el, hn_tree_attrs) = count_stats(&hn, hn_root);
    println!("HN|html_bytes={}|arena_nodes={hn_nodes_all}|elements={hn_el_all}|attrs={hn_attrs_all}|doc_element_subtree={hn_tree_nodes}/{hn_tree_el}/{hn_tree_attrs}",
        hn_html.len());

    // Single-node record encode cost (warm, reused buffer, zero alloc target).
    let sample = hn.query_selector_all("a").unwrap()[0];
    let mut single = Vec::new();
    assert!(hn.payload_wrap_metadata(sample, &mut single));
    let single_bytes = single.len();
    let iters = 100_000usize;
    let (_, single_alloc) = measure_alloc(|| {
        for _ in 0..iters {
            std::hint::black_box(hn.payload_wrap_metadata(sample, &mut single));
        }
    });
    let mut single_ns = Vec::with_capacity(7);
    for _ in 0..7 {
        let t = Instant::now();
        for _ in 0..iters {
            std::hint::black_box(hn.payload_wrap_metadata(sample, &mut single));
        }
        single_ns.push(t.elapsed().as_secs_f64() * 1e9 / iters as f64);
    }
    single_ns.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let single_ns_med = single_ns[single_ns.len() / 2];
    let mut json_s = String::with_capacity(256);
    json_node_estimate(&hn, sample, &mut json_s);
    let json_single_bytes = json_s.len();
    println!(
        "SINGLE|bytes={single_bytes}|ns_per_encode={single_ns_med:.1}|allocs={}|json_bytes={json_single_bytes}|json_per_call_est_us=3.0",
        single_alloc.calls
    );

    // Common bridge builders on HN
    let mut buf = Vec::new();
    hn.payload_wrap_metadata(sample, &mut buf);
    let wrap_bytes = buf.len();
    let (wrap_us, _) = med_us(200, || {
        let _ = hn.payload_wrap_metadata(sample, &mut buf);
    });
    let (attr_us, _) = med_us(200, || {
        let _ = hn.payload_get_attr(sample, "href", &mut buf);
    });
    hn.payload_get_attr(sample, "href", &mut buf);
    let attr_bytes = buf.len();
    let body = hn.body().unwrap();
    let (children_us, _) = med_us(200, || {
        let _ = hn.payload_children(body, &mut buf);
    });
    let children_n = hn.payload_children(body, &mut buf);
    let children_bytes = buf.len();
    let (parent_us, _) = med_us(200, || {
        let _ = hn.payload_parent(sample, &mut buf);
    });
    let (qs_n, _) = med_us(200, || {
        let _ = hn.payload_query_selector_all(hn_root, "a", false, &mut buf);
    });
    let qsa_count = hn.payload_query_selector_all(hn_root, "a", false, &mut buf).unwrap();
    let qsa_bytes = buf.len();
    let (text_us, _) = med_us(200, || {
        let _ = hn.payload_text_content(body, true, &mut buf);
    });
    let text_bytes = buf.len();
    let opts = ExtractionOptions::default();
    let (ext_cold, ext_stat) = measure_alloc(|| {
        let ok = hn.payload_extraction(hn_root, &opts, &mut buf);
        (ok, buf.len())
    });
    let ext_bytes = ext_cold.1;
    let (ext_us, _) = med_us(50, || {
        let _ = hn.payload_extraction(hn_root, &opts, &mut buf);
    });
    let (_, ext_warm_stat) = measure_alloc(|| {
        let _ = hn.payload_extraction(hn_root, &opts, &mut buf);
    });
    println!("BUILDERS|wrap_meta_b={wrap_bytes}|wrap_meta_us={wrap_us:.2}|get_attr_b={attr_bytes}|get_attr_us={attr_us:.2}|children_n={children_n}|children_b={children_bytes}|children_us={children_us:.2}|parent_us={parent_us:.2}|qsa_a_n={qsa_count}|qsa_a_b={qsa_bytes}|qsa_us={qs_n:.2}|text_vis_b={text_bytes}|text_vis_us={text_us:.2}|extract_b={ext_bytes}|extract_cold_allocs={}|extract_us={ext_us:.1}|extract_warm_allocs={}",
        ext_stat.calls, ext_warm_stat.calls);

    // Full HN tree payload
    let hn_tree = bench_tree("HN", &mut hn, hn_root);
    bench_json_estimate("HN", &hn, hn_root, &hn_tree);
    // Also body subtree (W424A bulk_read typically rooted at body)
    let hn_body = bench_tree("HN_body", &mut hn, body);
    bench_json_estimate("HN_body", &hn, body, &hn_body);

    // 10k-node subtree
    let tenk_html = build_10k_html();
    let mut tenk = parse_html(&tenk_html);
    let tenk_root = tenk.get_element_by_id("t").unwrap();
    let (tn, te, ta) = count_stats(&tenk, tenk_root);
    println!("TENK|html_bytes={}|subtree_nodes={tn}|elements={te}|attrs={ta}",
        tenk_html.len());
    // single node on 10k subtree
    let leaf = tenk.children(tenk_root).unwrap()[0];
    let (_, _) = measure_alloc(|| tenk.payload_wrap_metadata(leaf, &mut buf));
    let t = Instant::now();
    for _ in 0..iters {
        std::hint::black_box(tenk.payload_wrap_metadata(leaf, &mut buf));
    }
    let tenk_single_ns = t.elapsed().as_secs_f64() * 1e9 / iters as f64;
    let (_, tenk_single_alloc) = measure_alloc(|| {
        for _ in 0..iters {
            std::hint::black_box(tenk.payload_wrap_metadata(leaf, &mut buf));
        }
    });
    println!(
        "TENK_SINGLE|bytes={}|ns_per_encode={tenk_single_ns:.1}|allocs={}",
        buf.len(),
        tenk_single_alloc.calls
    );
    let tenk_tree = bench_tree("10k", &mut tenk, tenk_root);
    bench_json_estimate("10k", &tenk, tenk_root, &tenk_tree);

    // Sanity: RECORD_PARENT | RECORD_TAG subset encode cost/length
    let mut sub = Vec::new();
    tenk.payload_node_record(leaf, RECORD_PARENT | RECORD_TAG, &mut sub);
    println!("SUBSET|parent_tag_bytes={}", sub.len());
}
