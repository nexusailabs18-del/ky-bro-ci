//! KYVELIX-W459A — scan index / selector cache correctness tests.
//!
//! Verifies that the lazy tag/class/name/id indexes, selector-result caches,
//! text cache and bulk attribute-scan cache preserve document order and
//! semantics, and that every Document mutation path invalidates them via
//! `mutation_epoch`.

use dom::node::NodeId;
use dom::{parse_html, Document};

fn ids(doc: &Document, sel: &str) -> Vec<NodeId> {
    doc.query_selector_all(sel).unwrap()
}

#[test]
fn w459a_tag_class_name_id_indexes_match_selectors() {
    let doc = parse_html(
        "<html><body>\
         <div id=\"a\" class=\"x y\" name=\"n1\"><span class=\"x\">1</span></div>\
         <div id=\"b\" class=\"y x x\" name=\"n2\"><span class=\"y\">2</span></div>\
         <p id=\"c\" class=\"z\" name=\"n1\">3</p>\
         <DIV id=\"d\" class=\"X\">4</DIV>\
         </body></html>",
    );
    // tag index (case-insensitive, document order, * = all elements)
    assert_eq!(doc.get_elements_by_tag_name("div"), ids(&doc, "div"));
    assert_eq!(doc.get_elements_by_tag_name("DIV"), ids(&doc, "div"));
    assert_eq!(doc.get_elements_by_tag_name("span"), ids(&doc, "span"));
    assert_eq!(doc.get_elements_by_tag_name("nope"), Vec::<NodeId>::new());
    let all = doc.get_elements_by_tag_name("*");
    assert_eq!(all, ids(&doc, "*"));
    assert!(all.len() >= 8);

    // class index (duplicate tokens deduped, multi-token intersection)
    assert_eq!(doc.get_elements_by_class_name("x"), ids(&doc, ".x"));
    assert_eq!(doc.get_elements_by_class_name("y"), ids(&doc, ".y"));
    assert_eq!(doc.get_elements_by_class_name("x y"), ids(&doc, ".x.y"));
    assert_eq!(doc.get_elements_by_class_name("x z"), Vec::<NodeId>::new());
    assert_eq!(doc.get_elements_by_class_name(""), Vec::<NodeId>::new());
    // CSS class matching is case-sensitive.
    assert_eq!(doc.get_elements_by_class_name("X"), ids(&doc, ".X"));

    // name index (exact attribute value)
    assert_eq!(doc.get_elements_by_name("n1"), ids(&doc, "[name=\"n1\"]"));
    assert_eq!(doc.get_elements_by_name("n2"), ids(&doc, "[name=\"n2\"]"));
    assert_eq!(doc.get_elements_by_name("missing"), Vec::<NodeId>::new());

    // id index (all duplicates, document order; empty id -> empty)
    assert_eq!(doc.get_elements_by_id("a"), ids(&doc, "#a"));
    assert_eq!(doc.get_elements_by_id("b"), ids(&doc, "#b"));
    assert_eq!(doc.get_elements_by_id(""), Vec::<NodeId>::new());
    assert_eq!(doc.get_elements_by_id("missing"), Vec::<NodeId>::new());
}

#[test]
fn w459a_selector_cache_hits_and_invalidates_on_mutations() {
    let mut doc = parse_html(
        "<html><body><div id=\"root\"><p class=\"a\">one</p><p class=\"b\">two</p></div></body></html>",
    );
    let root = doc.get_element_by_id("root").unwrap();
    let first = doc.query_selector_all("p.a").unwrap();
    assert_eq!(first.len(), 1);
    let st = doc.scan_cache_stats();
    assert_eq!(st.selector_cache_entries, 1);
    assert_eq!(st.misses, 1);
    // Repeated identical selector is a cache hit and returns the same list.
    let second = doc.query_selector_all("p.a").unwrap();
    assert_eq!(first, second);
    let st = doc.scan_cache_stats();
    assert_eq!(st.hits, 1);
    assert_eq!(st.misses, 1);

    // append_child bumps epoch -> cache invalidated and rebuilt.
    let p = doc.create_element("p");
    doc.set_attribute(p, "class", "a");
    doc.append_child(root, p).unwrap();
    let after_append = doc.query_selector_all("p.a").unwrap();
    assert_eq!(after_append.len(), 2);
    assert_eq!(after_append[0], first[0]);
    assert_eq!(after_append[1], p);
    let st = doc.scan_cache_stats();
    assert!(st.invalidations >= 1);
    assert_eq!(st.selector_cache_entries, 1);

    // set_attribute changes class membership -> invalidated.
    doc.set_attribute(first[0], "class", "b");
    assert_eq!(doc.query_selector_all("p.a").unwrap(), vec![p]);
    assert_eq!(doc.query_selector_all("p.b").unwrap().len(), 2);

    // remove_attribute removes class membership -> invalidated.
    doc.remove_attribute(p, "class");
    assert_eq!(doc.query_selector_all("p.a").unwrap(), Vec::<NodeId>::new());

    // remove_child -> invalidated.
    doc.remove_child(root, first[0]).unwrap();
    assert_eq!(doc.query_selector_all("p.b").unwrap().len(), 1);

    // insert_before -> invalidated.
    let q = doc.create_element("p");
    doc.set_attribute(q, "class", "a");
    doc.insert_before(root, q, Some(p)).unwrap();
    let got = doc.query_selector_all("p.a").unwrap();
    assert_eq!(got, vec![q]);

    // free_node -> invalidated.
    doc.free_node(q);
    assert_eq!(doc.query_selector_all("p.a").unwrap(), Vec::<NodeId>::new());
}

#[test]
fn w459a_indexes_invalidate_on_attribute_and_text_mutations() {
    let mut doc = parse_html(
        "<html><body><div id=\"root\"><span id=\"s1\" class=\"old\" name=\"old\">a</span></div></body></html>",
    );
    let root = doc.get_element_by_id("root").unwrap();
    let s1 = doc.get_element_by_id("s1").unwrap();
    assert_eq!(doc.get_elements_by_class_name("old"), vec![s1]);
    assert_eq!(doc.get_elements_by_name("old"), vec![s1]);
    assert_eq!(doc.get_elements_by_id("s1"), vec![s1]);
    assert_eq!(doc.get_elements_by_tag_name("span"), vec![s1]);

    // set_attribute: class/name/id changes reflected after epoch bump.
    doc.set_attribute(s1, "class", "new");
    doc.set_attribute(s1, "name", "new-name");
    doc.set_attribute(s1, "id", "s2");
    assert_eq!(doc.get_elements_by_class_name("old"), Vec::<NodeId>::new());
    assert_eq!(doc.get_elements_by_class_name("new"), vec![s1]);
    assert_eq!(doc.get_elements_by_name("old"), Vec::<NodeId>::new());
    assert_eq!(doc.get_elements_by_name("new-name"), vec![s1]);
    assert_eq!(doc.get_elements_by_id("s1"), Vec::<NodeId>::new());
    assert_eq!(doc.get_elements_by_id("s2"), vec![s1]);

    // remove_attribute: removed class/name/id disappear.
    doc.remove_attribute(s1, "class");
    doc.remove_attribute(s1, "name");
    doc.remove_attribute(s1, "id");
    assert_eq!(doc.get_elements_by_class_name("new"), Vec::<NodeId>::new());
    assert_eq!(doc.get_elements_by_name("new-name"), Vec::<NodeId>::new());
    assert_eq!(doc.get_elements_by_id("s2"), Vec::<NodeId>::new());

    // set_text_content bumps epoch and invalidates cached text.
    let before = doc.text_content_cached(root);
    assert_eq!(before, "a");
    assert!(doc.set_text_content(root, "hello"));
    assert_eq!(doc.text_content_cached(root), "hello");
    assert_eq!(doc.text_content(root), "hello");
}

#[test]
fn w459a_root_scoped_and_payload_caches() {
    let mut doc = parse_html(
        "<html><body><div id=\"r1\"><span class=\"k\">a</span><span class=\"k\">b</span></div>\
         <div id=\"r2\"><span class=\"k\">c</span></div></body></html>",
    );
    let r1 = doc.get_element_by_id("r1").unwrap();
    let r2 = doc.get_element_by_id("r2").unwrap();
    let all = doc.query_selector_all("span.k").unwrap();
    assert_eq!(all.len(), 3);

    // select_descendants_with excludes root and is root-scoped.
    let mut v = Vec::new();
    let n = doc.select_descendants_with(r1, "span.k", |id| v.push(id)).unwrap();
    assert_eq!(n, 2);
    assert_eq!(v, all[..2].to_vec());
    // repeated call hits root cache
    let mut v2 = Vec::new();
    doc.select_descendants_with(r1, "span.k", |id| v2.push(id)).unwrap();
    assert_eq!(v, v2);
    assert!(doc.scan_cache_stats().root_selector_cache_entries >= 1);

    // select_all_with_root includes root when it matches.
    let mut v3 = Vec::new();
    let n = doc.select_all_with_root(r1, "div", |id| v3.push(id)).unwrap();
    assert_eq!(n, 1);
    assert_eq!(v3, vec![r1]);

    // payload_query_selector_all / payload_query_selector use the same cache.
    let mut out = Vec::new();
    let n = doc
        .payload_query_selector_all(r1, "span.k", true, &mut out)
        .unwrap();
    assert_eq!(n, 2);
    let h = doc
        .payload_query_selector(r2, "span.k", true, &mut out)
        .unwrap()
        .expect("first match");
    assert_eq!(doc.resolve_wrapper_handle(h), Some(all[2]));

    // Mutation inside r1 invalidates root-scoped cache.
    let extra = doc.create_element("span");
    doc.set_attribute(extra, "class", "k");
    doc.append_child(r1, extra).unwrap();
    let mut v4 = Vec::new();
    let n = doc.select_descendants_with(r1, "span.k", |id| v4.push(id)).unwrap();
    assert_eq!(n, 3);
    assert_eq!(v4[2], extra);
    let n = doc
        .payload_query_selector_all(r1, "span.k", true, &mut out)
        .unwrap();
    assert_eq!(n, 3);

    // Detached fragment root works and is cached independently.
    let mut frag = Document::new();
    let froot = frag.create_fragment();
    let a = frag.create_element("i");
    frag.set_attribute(a, "class", "z");
    frag.append_child(froot, a).unwrap();
    let mut fv = Vec::new();
    let n = frag.select_descendants_with(froot, ".z", |id| fv.push(id)).unwrap();
    assert_eq!(n, 1);
    assert_eq!(fv, vec![a]);
    let b = frag.create_element("i");
    frag.set_attribute(b, "class", "z");
    frag.append_child(froot, b).unwrap();
    let mut fv2 = Vec::new();
    let n = frag.select_descendants_with(froot, ".z", |id| fv2.push(id)).unwrap();
    assert_eq!(n, 2);
    assert_eq!(fv2, vec![a, b]);
}

#[test]
fn w459a_text_and_bulk_attr_caches() {
    let mut doc = parse_html(
        "<html><body><div id=\"root\"><p class=\"c\" data-x=\"1\">a</p>\
         <p class=\"c\" data-x=\"2\">b</p><p class=\"d\">c</p></div></body></html>",
    );
    let root = doc.get_element_by_id("root").unwrap();
    let body = doc.body().unwrap();

    // text cache: all text and visible text, repeated hits.
    assert_eq!(doc.text_content_cached(root), "abc");
    assert_eq!(doc.text_content_cached(root), "abc");
    let mut vis = String::new();
    let cnt = doc.collect_text_into_cached(root, &mut vis);
    assert_eq!(vis, "abc");
    assert_eq!(cnt, 3);
    let mut out = Vec::new();
    assert!(doc.payload_text_content(root, false, &mut out));
    assert!(doc.payload_text_content(root, true, &mut out));
    let st = doc.scan_cache_stats();
    assert!(st.text_cache_entries >= 2);
    assert!(st.hits >= 2);

    // bulk attribute scan: document order, cached, invalidated on mutation.
    let mut attrs = Vec::new();
    let n = doc.collect_attr_values_into(root, "data-x", &mut attrs);
    assert_eq!(n, 2);
    assert_eq!(attrs.iter().map(|(_, v)| v.as_str()).collect::<Vec<_>>(), vec!["1", "2"]);
    let cached = doc.attr_scan_cached(root, "data-x");
    assert_eq!(cached.len(), 2);
    let cached2 = doc.attr_scan_cached(root, "data-x");
    assert!(std::sync::Arc::ptr_eq(&cached, &cached2));
    assert!(doc.scan_cache_stats().attr_scan_cache_entries >= 1);

    // set_attribute invalidates bulk attr cache and text cache.
    let first = attrs[0].0;
    doc.set_attribute(first, "data-x", "9");
    let cached3 = doc.attr_scan_cached(root, "data-x");
    assert_eq!(cached3.len(), 2);
    assert_eq!(cached3[0].1, "9");
    assert!(!std::sync::Arc::ptr_eq(&cached, &cached3));

    // set_text_content invalidates cached text.
    doc.set_text_content(root, "xyz");
    assert_eq!(doc.text_content_cached(root), "xyz");
    let mut vis2 = String::new();
    let cnt2 = doc.collect_text_into_cached(root, &mut vis2);
    assert_eq!(vis2, "xyz");
    assert_eq!(cnt2, 1);

    // body text cache also invalidates on append_child.
    let _ = doc.text_content_cached(body);
    let t = doc.create_text("!");
    doc.append_child(body, t).unwrap();
    assert!(doc.text_content_cached(body).ends_with('!'));
}

#[test]
fn w459a_errors_and_cache_stats_clear() {
    let doc = parse_html("<html><body><div class=\"a\"></div></body></html>");
    assert!(doc.query_selector_all("div[").is_err());
    assert!(doc.query_selector("div[").is_err());
    assert!(doc.select_all_with("div[", |_| {}).is_err());
    // Invalid selectors must not poison the cache.
    assert_eq!(doc.query_selector_all("div.a").unwrap().len(), 1);
    let st = doc.scan_cache_stats();
    assert!(st.approx_bytes > 0);
    assert!(st.tag_index_built || st.class_index_built);
    doc.scan_cache_clear();
    let st2 = doc.scan_cache_stats();
    assert_eq!(st2.selector_cache_entries, 0);
    assert_eq!(st2.tag_index_built, false);
    assert_eq!(st2.class_index_built, false);
    // Queries still work after clear.
    assert_eq!(doc.query_selector_all("div.a").unwrap().len(), 1);
}
