//! KYVELIX-W459A — repeated DOM scan profile on a GitHub-like fixture.
//!
//! Run:
//!   CARGO_TARGET_DIR=... cargo run --release -p dom --example w459a_profile
//!
//! Fixture: /tmp/opencode/w459a-github.html (1.08 MB, ~14k elements / ~25k
//! nodes, many classes/ids/attrs). Every row is 1000 repeated calls.

use dom::node::NodeId;
use dom::{parse_html, Document};
use std::time::Instant;

const ITERS: usize = 1000;

fn bench<F: FnMut()>(name: &str, iters: usize, mut f: F) {
    // warmup
    f();
    let t = Instant::now();
    for _ in 0..iters {
        f();
    }
    let total_ms = t.elapsed().as_secs_f64() * 1e3;
    let us_op = total_ms * 1e3 / iters as f64;
    println!("| {name} | {iters} | {total_ms:.2} | {us_op:.2} |");
}

fn main() {
    let path = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "/tmp/opencode/w459a-github.html".to_string());
    let html = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {path}: {e}"));
    let doc = parse_html(&html);
    let mut elements = 0usize;
    let mut texts = 0usize;
    let mut attrs = 0usize;
    let mut class_tokens = 0usize;
    for i in 0..doc.arena.len() as u32 {
        let id = NodeId(i);
        match doc.arena.node_type(id) {
            Some(dom::NodeType::Element) => {
                elements += 1;
                if let Some(n) = doc.node(id) {
                    if let Some(el) = n.data.as_element() {
                        attrs += el.attrs.len();
                        if let Some(c) = el.get_attr("class") {
                            class_tokens += c.split_whitespace().count();
                        }
                    }
                }
            }
            Some(dom::NodeType::Text) => texts += 1,
            _ => {}
        }
    }
    let root = doc.document_element().expect("html");
    let body = doc.body().expect("body");
    let tbody = doc
        .query_selector_all("tbody")
        .ok()
        .and_then(|v| v.first().copied())
        .expect("tbody");
    let sample = doc
        .query_selector_all("tr.Box-row")
        .ok()
        .and_then(|v| v.first().copied())
        .expect("row");
    println!(
        "# fixture {} bytes={} slots={} elements={} texts={} attrs={} class_tokens={}",
        path,
        html.len(),
        doc.arena.len(),
        elements,
        texts,
        attrs,
        class_tokens
    );
    println!("| op | iters | total_ms | us/op |");
    println!("|---|---:|---:|---:|");

    bench("qsa_tag_div", ITERS, || {
        let v = doc.query_selector_all("div").unwrap();
        std::hint::black_box(v.len());
    });
    bench("qsa_class_Box-row", ITERS, || {
        let v = doc.query_selector_all(".Box-row").unwrap();
        std::hint::black_box(v.len());
    });
    bench("qsa_class_d-flex", ITERS, || {
        let v = doc.query_selector_all(".d-flex").unwrap();
        std::hint::black_box(v.len());
    });
    bench("qsa_attr_a_href", ITERS, || {
        let v = doc.query_selector_all("a[href]").unwrap();
        std::hint::black_box(v.len());
    });
    bench("qsa_attr_data-testid", ITERS, || {
        let v = doc.query_selector_all("[data-testid]").unwrap();
        std::hint::black_box(v.len());
    });
    bench("qsa_id", ITERS, || {
        let v = doc.query_selector_all("#repo-content-pjax-container").unwrap();
        std::hint::black_box(v.len());
    });
    bench("qsa_complex_desc", ITERS, || {
        let v = doc.query_selector_all("tr.Box-row a.Link--primary").unwrap();
        std::hint::black_box(v.len());
    });
    bench("qsa_complex_child", ITERS, || {
        let v = doc.query_selector_all("div > span").unwrap();
        std::hint::black_box(v.len());
    });
    bench("qsa_complex_nth", ITERS, || {
        let v = doc.query_selector_all("tr.Box-row:nth-child(2n+1)").unwrap();
        std::hint::black_box(v.len());
    });
    bench("qsa_selector_list", ITERS, || {
        let v = doc.query_selector_all("tr.Box-row, a.Link--primary").unwrap();
        std::hint::black_box(v.len());
    });
    bench("get_element_by_id_hit", ITERS, || {
        std::hint::black_box(doc.get_element_by_id("repo-content-pjax-container"));
    });
    bench("get_element_by_id_miss", ITERS, || {
        std::hint::black_box(doc.get_element_by_id("does-not-exist"));
    });
    bench("children_iter_tbody", ITERS, || {
        let mut n = 0usize;
        for &c in doc.children(tbody).unwrap_or(&[]) {
            n += c.0 as usize & 1;
        }
        std::hint::black_box(n);
    });
    bench("tree_walk_children", ITERS, || {
        let mut stack = vec![root];
        let mut n = 0usize;
        while let Some(id) = stack.pop() {
            n += 1;
            if let Some(ch) = doc.children(id) {
                stack.extend(ch.iter().rev().copied());
            }
        }
        std::hint::black_box(n);
    });
    bench("text_content_body", ITERS, || {
        let s = doc.text_content(body);
        std::hint::black_box(s.len());
    });
    let mut text_buf = String::new();
    bench("text_content_into_body", ITERS, || {
        text_buf.clear();
        doc.text_content_into(body, &mut text_buf);
        std::hint::black_box(text_buf.len());
    });
    bench("get_attr_class_single", ITERS, || {
        let v = doc.node(sample).and_then(|n| n.get_attr("class"));
        std::hint::black_box(v.map(|s| s.len()));
    });
    bench("get_attr_bulk_class", ITERS, || {
        let mut n = 0usize;
        for i in 0..doc.arena.len() as u32 {
            let id = NodeId(i);
            if doc.arena.node_type(id) == Some(dom::NodeType::Element) {
                if let Some(v) = doc.node(id).and_then(|n| n.get_attr("class")) {
                    n += v.len();
                }
            }
        }
        std::hint::black_box(n);
    });
    bench("select_all_with_tr_Box-row", ITERS, || {
        let mut n = 0usize;
        doc.select_all_with("tr.Box-row", |_| n += 1).unwrap();
        std::hint::black_box(n);
    });
    let mut out = Vec::new();
    bench("payload_qsa_tr_Box-row", ITERS, || {
        out.clear();
        let n = doc
            .payload_query_selector_all(root, "tr.Box-row", false, &mut out)
            .unwrap();
        std::hint::black_box(n);
    });
    bench("payload_text_body", ITERS, || {
        out.clear();
        doc.payload_text_content(body, false, &mut out);
        std::hint::black_box(out.len());
    });

    // KYVELIX-W459A new indexed/cached APIs (after implementation).
    bench("get_elements_by_tag_name_div", ITERS, || {
        let v = doc.get_elements_by_tag_name("div");
        std::hint::black_box(v.len());
    });
    bench("get_elements_by_class_name_Box-row", ITERS, || {
        let v = doc.get_elements_by_class_name("Box-row");
        std::hint::black_box(v.len());
    });
    bench("get_elements_by_name_topic-0", ITERS, || {
        let v = doc.get_elements_by_name("topic-0");
        std::hint::black_box(v.len());
    });
    bench("get_elements_by_id_file-row-0", ITERS, || {
        let v = doc.get_elements_by_id("file-row-0");
        std::hint::black_box(v.len());
    });
    bench("query_selector_tr_Box-row", ITERS, || {
        std::hint::black_box(doc.query_selector("tr.Box-row").unwrap());
    });
    bench("text_content_cached_body", ITERS, || {
        let s = doc.text_content_cached(body);
        std::hint::black_box(s.len());
    });
    let mut vis_buf = String::new();
    bench("collect_text_into_cached_body", ITERS, || {
        vis_buf.clear();
        let n = doc.collect_text_into_cached(body, &mut vis_buf);
        std::hint::black_box(n);
    });
    let mut attr_out: Vec<(NodeId, String)> = Vec::new();
    bench("collect_attr_values_body_class", ITERS, || {
        let n = doc.collect_attr_values_into(body, "class", &mut attr_out);
        std::hint::black_box(n);
    });
    bench("attr_scan_cached_body_class", ITERS, || {
        let v = doc.attr_scan_cached(body, "class");
        std::hint::black_box(v.len());
    });

    // Build costs on fresh documents (first scan of each kind).
    println!("# build costs (fresh doc, ms)");
    println!("| kind | ms |");
    println!("|---|---:|");
    let build_row = |name: &str, f: &mut dyn FnMut(&Document)| {
        let mut times = Vec::with_capacity(5);
        for _ in 0..5 {
            let d = parse_html(&html);
            let t = Instant::now();
            f(&d);
            times.push(t.elapsed().as_secs_f64() * 1e3);
        }
        times.sort_by(|a, b| a.partial_cmp(b).unwrap());
        println!("| {name} | {:.3} |", times[2]);
    };
    build_row("tag_index", &mut |d| {
        std::hint::black_box(d.get_elements_by_tag_name("div").len());
    });
    build_row("class_index", &mut |d| {
        std::hint::black_box(d.get_elements_by_class_name("Box-row").len());
    });
    build_row("name_index", &mut |d| {
        std::hint::black_box(d.get_elements_by_name("topic-0").len());
    });
    build_row("id_index", &mut |d| {
        std::hint::black_box(d.get_elements_by_id("file-row-0").len());
    });
    build_row("selector_cache_complex", &mut |d| {
        std::hint::black_box(d.query_selector_all("tr.Box-row a.Link--primary").unwrap().len());
    });
    build_row("text_cache_body", &mut |d| {
        let b = d.body().unwrap();
        std::hint::black_box(d.text_content_cached(b).len());
    });
    build_row("attr_scan_body_class", &mut |d| {
        let b = d.body().unwrap();
        std::hint::black_box(d.attr_scan_cached(b, "class").len());
    });

    // Memory overhead: populate every cache on a fresh doc and compare RSS.
    let mem_doc = parse_html(&html);
    let rss_before = rss_kb();
    let _ = mem_doc.get_elements_by_tag_name("div");
    let _ = mem_doc.get_elements_by_class_name("Box-row");
    let _ = mem_doc.get_elements_by_name("topic-0");
    let _ = mem_doc.get_elements_by_id("file-row-0");
    let _ = mem_doc.query_selector_all("tr.Box-row a.Link--primary");
    let _ = mem_doc.query_selector("tr.Box-row");
    let mb = mem_doc.body().unwrap();
    let _ = mem_doc.text_content_cached(mb);
    let _ = mem_doc.attr_scan_cached(mb, "class");
    let rss_after = rss_kb();
    let st = mem_doc.scan_cache_stats();
    println!("# memory overhead (fresh doc, all caches populated)");
    println!(
        "approx_bytes={} rss_delta_kb={} tag_entries={} class_entries={} name_entries={} id_entries={} selector_entries={} root_selector_entries={} first_entries={} text_entries={} attr_scan_entries={} builds={} hits={} misses={} invalidations={}",
        st.approx_bytes,
        rss_after.saturating_sub(rss_before),
        st.tag_entries,
        st.class_entries,
        st.name_entries,
        st.id_entries,
        st.selector_cache_entries,
        st.root_selector_cache_entries,
        st.first_cache_entries,
        st.text_cache_entries,
        st.attr_scan_cache_entries,
        st.builds,
        st.hits,
        st.misses,
        st.invalidations
    );

    // Invalidation cost: epoch bump alone vs bump + rebuild.
    println!("# invalidation cost (main doc)");
    println!("| op | iters | total_ms | us/op |");
    println!("|---|---:|---:|---:|");
    let mut doc = doc;
    bench("set_attribute_epoch_bump_only", 1000, || {
        doc.set_attribute(sample, "data-x", "1");
    });
    let mut cycles = 0usize;
    let t = Instant::now();
    for i in 0..100 {
        doc.set_attribute(sample, "data-x", &i.to_string());
        let v = doc.query_selector_all(".Box-row").unwrap();
        cycles += v.len();
    }
    let total_ms = t.elapsed().as_secs_f64() * 1e3;
    println!(
        "| mutation_plus_rebuild_class | 100 | {total_ms:.2} | {:.2} |",
        total_ms * 1e3 / 100.0
    );
    std::hint::black_box(cycles);
    let mut cycles = 0usize;
    let t = Instant::now();
    for i in 0..100 {
        doc.set_attribute(sample, "data-x", &i.to_string());
        let v = doc.query_selector_all("tr.Box-row a.Link--primary").unwrap();
        cycles += v.len();
    }
    let total_ms = t.elapsed().as_secs_f64() * 1e3;
    println!(
        "| mutation_plus_rebuild_complex | 100 | {total_ms:.2} | {:.2} |",
        total_ms * 1e3 / 100.0
    );
    std::hint::black_box(cycles);
    let mut cycles = 0usize;
    let t = Instant::now();
    for i in 0..100 {
        doc.set_attribute(sample, "data-x", &i.to_string());
        let s = doc.text_content_cached(body);
        cycles += s.len();
    }
    let total_ms = t.elapsed().as_secs_f64() * 1e3;
    println!(
        "| mutation_plus_rebuild_text | 100 | {total_ms:.2} | {:.2} |",
        total_ms * 1e3 / 100.0
    );
    std::hint::black_box(cycles);
}

fn rss_kb() -> u64 {
    std::fs::read_to_string("/proc/self/statm")
        .ok()
        .and_then(|s| s.split_whitespace().nth(1)?.parse().ok())
        .map(|pages: u64| pages * 4)
        .unwrap_or(0)
}
