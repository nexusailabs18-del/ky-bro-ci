//! KYVELIX-W582A: before/after bench for incremental scan-cache invalidation.
//! Scenarios: repeated mutation + querySelectorAll / text cache on a 2k-element
//! document. Release:
//!   cargo run --release -p dom --example w582a_bench

use std::hint::black_box;
use std::time::Instant;

use dom::node::NodeId;
use dom::{parse_html, Document};

fn build_doc(n: usize) -> (Document, Vec<NodeId>) {
    let mut html = String::from("<!doctype html><html><body><div id='root'>");
    for i in 0..n {
        html.push_str(&format!(
            "<div id='id-{i}' class='{}' data-k='{i}'>text {i}</div>",
            if i % 20 == 0 { "hit row" } else { "row" }
        ));
    }
    html.push_str("</div></body></html>");
    let doc = parse_html(&html);
    let mut nodes = Vec::with_capacity(n);
    for i in 0..n {
        nodes.push(doc.get_element_by_id(&format!("id-{i}")).unwrap());
    }
    // Build caches once (query + index).
    let _ = doc.query_selector_all(".hit").unwrap();
    let _ = doc.get_elements_by_tag_name("div");
    let _ = doc.get_elements_by_class_name("row");
    let _ = doc.get_elements_by_id("id-1");
    (doc, nodes)
}

fn print_stats(tag: &str, doc: &Document, total_ns: f64, ops: usize) {
    let st = doc.scan_cache_stats();
    println!(
        "{tag}: ops={ops} total={:.3}ms per_op={:.1}ns approx_bytes={} builds={} hits={} misses={} invalidations={} parsed={} sel={} text={} attr_scan={} tag_built={} class_built={} tag_entries={} class_entries={} name_entries={} id_entries={} all_elems={}",
        total_ns / 1e6,
        total_ns / ops as f64,
        st.approx_bytes,
        st.builds,
        st.hits,
        st.misses,
        st.invalidations,
        st.parsed_selector_cache_entries,
        st.selector_cache_entries,
        st.text_cache_entries,
        st.attr_scan_cache_entries,
        st.tag_index_built,
        st.class_index_built,
        st.tag_entries,
        st.class_entries,
        st.name_entries,
        st.id_entries,
        st.all_elements,
    );
}

fn main() {
    let n = 2000usize;
    let cycles = 1000usize;

    // A: class attribute mutation + qsa(.hit)
    {
        let (mut doc, nodes) = build_doc(n);
        let t = Instant::now();
        for i in 0..cycles {
            let node = nodes[(i * 7) % nodes.len()];
            let cls = if i & 1 == 0 { "hit row" } else { "row" };
            doc.set_attribute(node, "class", cls);
            let r = doc.query_selector_all(".hit").unwrap();
            black_box(r.len());
        }
        print_stats("A_class_mut_qsa", &doc, t.elapsed().as_nanos() as f64, cycles);
    }

    // B: data attribute mutation + qsa(.hit) (class index unaffected)
    {
        let (mut doc, nodes) = build_doc(n);
        let t = Instant::now();
        for i in 0..cycles {
            let node = nodes[(i * 7) % nodes.len()];
            doc.set_attribute(node, "data-k", &i.to_string());
            let r = doc.query_selector_all(".hit").unwrap();
            black_box(r.len());
        }
        print_stats("B_data_mut_qsa", &doc, t.elapsed().as_nanos() as f64, cycles);
    }

    // C: text node mutation + qsa(.hit) (index stays valid)
    {
        let (mut doc, nodes) = build_doc(n);
        let texts: Vec<NodeId> = nodes
            .iter()
            .filter_map(|&id| doc.first_child(id))
            .collect();
        let t = Instant::now();
        for i in 0..cycles {
            let txt = texts[(i * 3) % texts.len()];
            doc.set_text_content(txt, &format!("t{i}"));
            let r = doc.query_selector_all(".hit").unwrap();
            black_box(r.len());
        }
        print_stats("C_text_mut_qsa", &doc, t.elapsed().as_nanos() as f64, cycles);
    }

    // D: append connected element + qsa(.hit)
    {
        let (mut doc, _nodes) = build_doc(n);
        let root = doc.get_element_by_id("root").unwrap();
        let t = Instant::now();
        let mut added = Vec::with_capacity(cycles / 2);
        for i in 0..cycles {
            let e = doc.create_element("div");
            doc.set_attribute(e, "class", if i % 2 == 0 { "hit" } else { "miss" });
            doc.append_child(root, e).unwrap();
            added.push(e);
            let r = doc.query_selector_all(".hit").unwrap();
            black_box(r.len());
        }
        print_stats("D_append_qsa", &doc, t.elapsed().as_nanos() as f64, cycles);
    }

    // E: remove tail child + qsa(.hit)
    {
        let (mut doc, _nodes) = build_doc(n);
        let root = doc.get_element_by_id("root").unwrap();
        let mut extra = Vec::with_capacity(cycles / 2);
        for i in 0..cycles / 2 {
            let e = doc.create_element("div");
            doc.set_attribute(e, "class", if i % 2 == 0 { "hit" } else { "miss" });
            doc.append_child(root, e).unwrap();
            extra.push(e);
        }
        let _ = doc.query_selector_all(".hit").unwrap();
        let t = Instant::now();
        let mut removed = 0usize;
        for _ in 0..cycles {
            if let Some(e) = extra.pop() {
                doc.remove_child(root, e).unwrap();
                removed += 1;
                let r = doc.query_selector_all(".hit").unwrap();
                black_box(r.len());
            }
        }
        print_stats("E_remove_qsa", &doc, t.elapsed().as_nanos() as f64, removed);
    }

    // F: mixed attr/text mutations + qsa(.hit)
    {
        let (mut doc, nodes) = build_doc(n);
        let texts: Vec<NodeId> = nodes
            .iter()
            .filter_map(|&id| doc.first_child(id))
            .collect();
        let t = Instant::now();
        for i in 0..cycles {
            let node = nodes[(i * 7) % nodes.len()];
            match i % 4 {
                0 => {
                    doc.set_attribute(node, "class", if i % 8 == 0 { "hit row" } else { "row" });
                }
                1 => {
                    doc.set_attribute(node, "data-k", &i.to_string());
                }
                2 => {
                    let txt = texts[(i * 3) % texts.len()];
                    doc.set_text_content(txt, &format!("m{i}"));
                }
                _ => {
                    doc.set_attribute(node, "id", &format!("id-{}", (i * 7) % nodes.len()));
                }
            }
            let r = doc.query_selector_all(".hit").unwrap();
            black_box(r.len());
        }
        print_stats("F_mixed_qsa", &doc, t.elapsed().as_nanos() as f64, cycles);
    }

    // G: text cache repeated across data attr mutation (text unaffected)
    {
        let (mut doc, nodes) = build_doc(n);
        let t = Instant::now();
        for i in 0..cycles {
            let node = nodes[(i * 7) % nodes.len()];
            doc.set_attribute(node, "data-k", &i.to_string());
            let s = doc.text_content_cached(node);
            black_box(s.len());
        }
        print_stats("G_data_mut_textcache", &doc, t.elapsed().as_nanos() as f64, cycles);
    }

    // H: attr scan cache across text mutation (attrs unaffected)
    {
        let (mut doc, nodes) = build_doc(n);
        let root = doc.get_element_by_id("root").unwrap();
        let texts: Vec<NodeId> = nodes
            .iter()
            .filter_map(|&id| doc.first_child(id))
            .collect();
        let t = Instant::now();
        for i in 0..cycles {
            let txt = texts[(i * 3) % texts.len()];
            doc.set_text_content(txt, &format!("h{i}"));
            let v = doc.attr_scan_cached(root, "data-k");
            black_box(v.len());
        }
        print_stats("H_text_mut_attrscan", &doc, t.elapsed().as_nanos() as f64, cycles);
    }

    let load = std::fs::read_to_string("/proc/loadavg").unwrap_or_default();
    println!("loadavg: {}", load.trim());
}
