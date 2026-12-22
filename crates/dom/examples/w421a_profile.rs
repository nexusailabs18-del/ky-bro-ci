//! KYVELIX-W421A — native DOM arena profile (release):
//! parse phases, allocation counts, wrapper-free extraction, selector/bulk
//! read costs, handle-table costs on HN + 1MB fixtures.
//!
//! Run:
//!   CARGO_TARGET_DIR=... cargo run --release -p dom --example w421a_profile

use dom::html::{parse_html_fragment_profiled, parse_html_profiled};
use dom::node::NodeId;
use dom::{parse_html, Document, ExtractionOptions};
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Instant;

struct CountingAlloc;
static ENABLED: AtomicBool = AtomicBool::new(false);
static A_CALLS: AtomicU64 = AtomicU64::new(0);
static A_BYTES: AtomicU64 = AtomicU64::new(0);
static R_CALLS: AtomicU64 = AtomicU64::new(0);
static D_CALLS: AtomicU64 = AtomicU64::new(0);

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
        if ENABLED.load(Ordering::Relaxed) {
            D_CALLS.fetch_add(1, Ordering::Relaxed);
        }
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

fn load_fixture(paths: &[&str], fallback: impl Fn() -> String) -> (String, String) {
    for p in paths {
        if let Ok(s) = std::fs::read_to_string(p) {
            return (s, p.to_string());
        }
    }
    (fallback(), "synthetic".to_string())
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

fn best_ns<F: FnMut()>(runs: usize, mut f: F) -> f64 {
    let mut best = f64::INFINITY;
    for _ in 0..runs {
        let t = Instant::now();
        f();
        let ns = t.elapsed().as_secs_f64() * 1e9;
        if ns < best {
            best = ns;
        }
    }
    best
}

fn synthetic_1mb() -> String {
    let row = "<div class=\"item row\" data-k=\"v\"><span class=\"t\">text &amp; more</span><a href=\"/p\">link</a></div>\n";
    let mut s = String::with_capacity(1_100_000);
    s.push_str("<!doctype html><html><head><title>synthetic</title></head><body>");
    while s.len() < 1_030_000 {
        s.push_str(row);
    }
    s.push_str("</body></html>");
    s
}

fn count_allocs<F: FnOnce()>(f: F) -> (u64, u64) {
    // Reset, enable, run, disable. Counts alloc calls and bytes.
    A_CALLS.store(0, Ordering::Relaxed);
    A_BYTES.store(0, Ordering::Relaxed);
    R_CALLS.store(0, Ordering::Relaxed);
    ENABLED.store(true, Ordering::Relaxed);
    f();
    ENABLED.store(false, Ordering::Relaxed);
    (A_CALLS.load(Ordering::Relaxed), A_BYTES.load(Ordering::Relaxed))
}

fn count_kinds(doc: &Document) -> (usize, usize, usize, usize) {
    let mut elements = 0usize;
    let mut texts = 0usize;
    let mut comments = 0usize;
    let mut attrs = 0usize;
    for i in 0..doc.arena.len() as u32 {
        let id = NodeId(i);
        match doc.arena.node_type(id) {
            Some(dom::NodeType::Element) => {
                elements += 1;
                attrs += doc.node(id).and_then(|n| n.data.as_element()).map(|e| e.attrs.len()).unwrap_or(0);
            }
            Some(dom::NodeType::Text) => texts += 1,
            Some(dom::NodeType::Comment) => comments += 1,
            _ => {}
        }
    }
    (elements, texts, comments, attrs)
}

fn profile_fixture(name: &str, html: &str, src: &str) {
    let bytes = html.len();
    println!("\n=== {name} src={src} bytes={bytes}");

    // Normal-path timing (best/median of 7).
    let (med, max) = med_us(7, || {
        std::hint::black_box(parse_html(html));
    });
    println!("parse_html_med_us={med:.1} parse_html_max_us={max:.1}");

    // Instrumented phase profile (median of 3 runs).
    let (doc, p) = parse_html_profiled(html);
    let (elements, texts, comments, attrs) = count_kinds(&doc);
    let (pmed, _) = (p.total_ns as f64 / 1e6, 0.0);
    println!(
        "profile_med_ms total={pmed:.2} tokenize={:.2} tree={:.2} alloc={:.2} attr={:.2} insert={:.2}",
        p.tokenize_ns as f64 / 1e6,
        p.tree_ns as f64 / 1e6,
        p.alloc_ns as f64 / 1e6,
        p.attr_ns as f64 / 1e6,
        p.insert_ns as f64 / 1e6
    );
    println!(
        "counts slots={} live={} elements={elements} texts={texts} comments={comments} attrs={attrs} tokens={} start={} end={} texttok={} chartok={} attrs_tok={} els_created={} insertions={}",
        doc.arena.len(),
        doc.arena.live_count(),
        p.tokens, p.start_tags, p.end_tags, p.text_tokens, p.char_tokens, p.attrs, p.elements_created, p.insertions
    );
    assert_eq!(attrs as u64, p.attrs, "attribute count parity tokenizer vs DOM");

    // Allocation counts for one parse (instrumented allocator).
    A_CALLS.store(0, Ordering::Relaxed);
    A_BYTES.store(0, Ordering::Relaxed);
    R_CALLS.store(0, Ordering::Relaxed);
    D_CALLS.store(0, Ordering::Relaxed);
    ENABLED.store(true, Ordering::Relaxed);
    let doc2 = parse_html(html);
    ENABLED.store(false, Ordering::Relaxed);
    println!(
        "alloc_calls={} alloc_bytes={} reallocs={} deallocs_during_parse={} bytes_per_live_node={:.1}",
        A_CALLS.load(Ordering::Relaxed),
        A_BYTES.load(Ordering::Relaxed),
        R_CALLS.load(Ordering::Relaxed),
        D_CALLS.load(Ordering::Relaxed),
        A_BYTES.load(Ordering::Relaxed) as f64 / doc2.arena.live_count().max(1) as f64
    );

    // Fragment profile (innerHTML context "div") for comparison.
    let (frag_doc, fp) = parse_html_fragment_profiled(html, "div");
    println!(
        "fragment_div_ms total={:.2} tokenize={:.2} tree={:.2} attr={:.2} insert={:.2} slots={} tokens={}",
        fp.total_ns as f64 / 1e6,
        fp.tokenize_ns as f64 / 1e6,
        fp.tree_ns as f64 / 1e6,
        fp.attr_ns as f64 / 1e6,
        fp.insert_ns as f64 / 1e6,
        frag_doc.arena.len(),
        fp.tokens
    );

    // Wrapper-free reads (root = body or document element).
    let root = doc.body().or_else(|| doc.document_element()).unwrap();
    let mut tbuf = String::new();
    let (tc_med, _) = med_us(5, || {
        tbuf.clear();
        let s = doc.text_content(root);
        std::hint::black_box(s);
    });
    let mut cbuf = String::new();
    let (ct_med, _) = med_us(5, || {
        cbuf.clear();
        std::hint::black_box(doc.collect_text_into(root, &mut cbuf));
    });
    println!(
        "wrapper_free_us text_content={tc_med:.1} collect_text_visible={ct_med:.1} all_text_bytes={} visible_text_bytes={}",
        doc.text_content(root).len(),
        cbuf.len()
    );
    let (snap_med, _) = med_us(5, || {
        let s = doc.extraction_snapshot(root);
        std::hint::black_box((s.elements_visited, s.attrs.len(), s.links.len(), s.hidden_nodes_skipped));
    });
    let snap = doc.extraction_snapshot(root);
    let (snap_allocs, snap_bytes) = count_allocs(|| {
        std::hint::black_box(doc.extraction_snapshot(root));
    });
    let mut sbuf = String::with_capacity(65536);
    let (ct_allocs, ct_bytes) = count_allocs(|| {
        std::hint::black_box(doc.collect_text_into(root, &mut sbuf));
    });
    println!("extraction_alloc_calls snapshot={snap_allocs} snapshot_bytes={snap_bytes} collect_text_calls={ct_allocs} collect_text_bytes={ct_bytes}");
    let (snap_all_med, _) = med_us(5, || {
        let s = doc.extraction_snapshot_with(root, &ExtractionOptions { only_visible: false, ..Default::default() });
        std::hint::black_box(s.attrs.len());
    });
    println!(
        "extraction_speed_us snapshot_visible={snap_med:.1} snapshot_all={snap_all_med:.1} snap_text_bytes={} snap_attrs={} snap_links={} els_visited={} text_nodes={} hidden_skipped={}",
        snap.text.len(), snap.attrs.len(), snap.links.len(), snap.elements_visited, snap.text_nodes, snap.hidden_nodes_skipped
    );

    // Selector: existing Vec path vs zero-Vec visitor.
    for sel in ["a", "div", "span", "*", "div a"] {
        let (q_med, _) = med_us(5, || {
            std::hint::black_box(doc.query_selector_all(sel).unwrap());
        });
        let mut count = 0usize;
        let (s_med, _) = med_us(5, || {
            count = 0;
            std::hint::black_box(doc.select_all_with(sel, |_| count += 1).unwrap());
        });
        let q_len = doc.query_selector_all(sel).unwrap().len();
        assert_eq!(q_len, count, "selector parity {sel}");
        let (q_alloc_calls, q_alloc_bytes) = count_allocs(|| {
            std::hint::black_box(doc.query_selector_all(sel).unwrap());
        });
        let (s_alloc_calls, s_alloc_bytes) = count_allocs(|| {
            std::hint::black_box(doc.select_all_with(sel, |_| {}).unwrap());
        });
        println!("selector `{sel}` matches={q_len} query_selector_all_us={q_med:.1} select_all_with_us={s_med:.1} q_allocs={q_alloc_calls}/{q_alloc_bytes}B visitor_allocs={s_alloc_calls}/{s_alloc_bytes}B");
    }

    // Handle table costs: ensure/resolve/release over live elements.
    let mut doc3 = parse_html(html);
    let ids: Vec<NodeId> = (0..doc3.arena.len() as u32)
        .map(NodeId)
        .filter(|&id| doc3.arena.node_type(id) == Some(dom::NodeType::Element))
        .collect();
    let ns_ensure = best_ns(5, || {
        for &id in &ids {
            std::hint::black_box(doc3.ensure_wrapper_handle(id));
        }
    }) / ids.len().max(1) as f64;
    let handles: Vec<_> = ids.iter().filter_map(|&id| doc3.wrapper_handle(id)).collect();
    let ns_resolve = best_ns(5, || {
        for &h in &handles {
            std::hint::black_box(doc3.resolve_wrapper_handle(h));
        }
    }) / handles.len().max(1) as f64;
    let mut released = 0usize;
    let t = Instant::now();
    for &h in &handles {
        if doc3.release_wrapper_handle(h) {
            released += 1;
        }
    }
    let ns_release = t.elapsed().as_secs_f64() * 1e9 / handles.len().max(1) as f64;
    println!(
        "handles n={} ensure_ns={ns_ensure:.1} resolve_ns={ns_resolve:.1} release_ns={ns_release:.1} released={released} live_after={} handle_size={}",
        handles.len(), doc3.wrapper_live_count(), std::mem::size_of::<dom::WrapperHandle>()
    );
}

fn main() {
    let (hn, hn_src) = load_fixture(
        &["/tmp/opencode/w400a-hn.html", "/tmp/opencode/w391a-hn.html"],
        || {
            let mut s = String::from("<!doctype html><html><head><title>HN</title></head><body><center><table id=hnmain><tr><td class=title><a href=\"https://news.ycombinator.com/\">Hacker News</a></td></tr>");
            for i in 0..100 {
                s.push_str(&format!("<tr class=\"athing\" id=\"{i}\"><td class=title><span class=rank>{i}.</span><a href=\"/item?id={i}\">Story {i}</a><span class=sitebit>(site)</span></td><td class=subtext><span class=score>{i} points</span><a href=\"user?id=u{i}\">{i} comments</a></td></tr>"));
            }
            s.push_str("</table></center></body></html>");
            s
        },
    );
    let (mb, mb_src) = load_fixture(&["/tmp/opencode/w400a-1mb.html"], synthetic_1mb);
    profile_fixture("HN", &hn, &hn_src);
    profile_fixture("1MB", &mb, &mb_src);
}
