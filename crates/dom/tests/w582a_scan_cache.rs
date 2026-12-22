//! KYVELIX-W582A — incremental/selective scan-cache invalidation + detached
//! CONNECTED-flag correctness tests.

use dom::node::NodeId;
use dom::{parse_html, Document};

fn ids(doc: &Document, sel: &str) -> Vec<NodeId> {
    doc.query_selector_all(sel).unwrap()
}

fn fresh_ids(doc: &mut Document, sel: &str) -> Vec<NodeId> {
    doc.scan_cache_clear();
    doc.query_selector_all(sel).unwrap()
}

#[test]
fn w582a_selective_invalidation_preserves_unaffected_caches() {
    let mut doc = parse_html(
        "<html><body><div id='root'><p id='p1' class='old' name='n1' data-x='1' data-y='a'>one</p>\
         <p id='p2' class='old' data-x='2' data-y='b'>two</p></div></body></html>",
    );
    let root = doc.get_element_by_id("root").unwrap();
    let p1 = doc.get_element_by_id("p1").unwrap();
    // Populate every index/cache kind.
    let _ = doc.get_elements_by_tag_name("p");
    let _ = doc.get_elements_by_class_name("old");
    let _ = doc.get_elements_by_name("n1");
    let _ = doc.get_elements_by_id("p1");
    assert_eq!(ids(&doc, ".old").len(), 2);
    assert_eq!(ids(&doc, "#p1"), vec![p1]);
    let scan_y = doc.attr_scan_cached(root, "data-y");
    let _ = doc.attr_scan_cached(root, "data-x");
    let plain = doc.text_content_cached(root);
    let mut vis = String::new();
    assert_eq!(doc.collect_text_into_cached(root, &mut vis), 2);
    assert_eq!(plain, "onetwo");
    assert_eq!(vis, "onetwo");
    let parsed0 = doc.scan_cache_stats().parsed_selector_cache_entries;
    assert_eq!(parsed0, 2);

    // 1) data-x attribute mutation: only data-x attr scan + results change.
    doc.set_attribute(p1, "data-x", "9");
    let st = doc.scan_cache_stats();
    assert!(st.tag_index_built, "tag index survives attribute mutation");
    assert!(st.class_index_built, "class index survives data mutation");
    assert!(st.name_index_built, "name index survives data mutation");
    assert!(st.id_index_built, "id index survives data mutation");
    assert_eq!(st.parsed_selector_cache_entries, parsed0, "parse cache survives");
    assert_eq!(doc.attr_scan_cached(root, "data-x")[0].1, "9");
    assert!(std::sync::Arc::ptr_eq(
        &scan_y,
        &doc.attr_scan_cached(root, "data-y")
    ));
    assert_eq!(doc.text_content_cached(root), "onetwo");
    let mut vis2 = String::new();
    assert_eq!(doc.collect_text_into_cached(root, &mut vis2), 2);
    assert_eq!(vis2, "onetwo");
    assert_eq!(ids(&doc, "#p1"), vec![p1]);

    // 2) class mutation updates class index incrementally; other indexes and
    // parsed selectors stay built.
    doc.set_attribute(p1, "class", "new");
    assert_eq!(ids(&doc, ".old"), vec![doc.get_element_by_id("p2").unwrap()]);
    assert_eq!(ids(&doc, ".new"), vec![p1]);
    assert_eq!(doc.get_elements_by_class_name("old").len(), 1);
    assert_eq!(doc.get_elements_by_class_name("new"), vec![p1]);
    let st = doc.scan_cache_stats();
    assert!(st.tag_index_built && st.class_index_built && st.name_index_built && st.id_index_built);
    assert!(st.parsed_selector_cache_entries >= parsed0);
    // Plain/visible text cache unaffected by class change.
    assert_eq!(doc.text_content_cached(root), "onetwo");
    let mut vis3 = String::new();
    assert_eq!(doc.collect_text_into_cached(root, &mut vis3), 2);

    // 3) style visibility mutation invalidates visible-text cache, keeps
    // plain textContent cache and indexes.
    doc.set_attribute(p1, "style", "display:none");
    assert_eq!(doc.text_content_cached(root), "onetwo");
    let mut vis4 = String::new();
    assert_eq!(doc.collect_text_into_cached(root, &mut vis4), 1);
    assert_eq!(vis4, "two");
    let st = doc.scan_cache_stats();
    assert!(st.tag_index_built && st.class_index_built && st.name_index_built && st.id_index_built);

    // 4) id/name mutation update their indexes; tag/class survive.
    doc.set_attribute(p1, "id", "renamed");
    doc.set_attribute(p1, "name", "n2");
    assert_eq!(doc.get_elements_by_id("p1"), Vec::<NodeId>::new());
    assert_eq!(doc.get_elements_by_id("renamed"), vec![p1]);
    assert_eq!(doc.get_elements_by_name("n1"), Vec::<NodeId>::new());
    assert_eq!(doc.get_elements_by_name("n2"), vec![p1]);
    assert_eq!(ids(&doc, "#renamed"), vec![p1]);
    let st = doc.scan_cache_stats();
    assert!(st.tag_index_built && st.class_index_built && st.name_index_built && st.id_index_built);

    // 5) text mutation invalidates results/text but keeps indexes and attr
    // scan cache (same Arc).
    let scan_y2 = doc.attr_scan_cached(root, "data-y");
    assert!(std::sync::Arc::ptr_eq(&scan_y, &scan_y2));
    let txt = doc.first_child(p1).unwrap();
    doc.set_text_content(txt, "ONE");
    assert_eq!(doc.text_content_cached(root), "ONEtwo");
    assert_eq!(doc.attr_scan_cached(root, "data-y")[0].1, "a");
    assert!(std::sync::Arc::ptr_eq(
        &scan_y,
        &doc.attr_scan_cached(root, "data-y")
    ));
    let st = doc.scan_cache_stats();
    assert!(st.tag_index_built && st.class_index_built && st.name_index_built && st.id_index_built);
    assert_eq!(ids(&doc, "p"), vec![p1, doc.get_element_by_id("p2").unwrap()]);
}

#[test]
fn w582a_incremental_structural_order_and_indexes() {
    let mut doc = parse_html(
        "<html><body><div id='a'>\
         <span id='a1' class='hit' name='x'></span>\
         <span id='a2' class='hit other' name='y'></span>\
         </div><div id='b'><span id='b1' class='hit'></span></div>\
         <div id='c'></div></body></html>",
    );
    let a = doc.get_element_by_id("a").unwrap();
    let b = doc.get_element_by_id("b").unwrap();
    let c = doc.get_element_by_id("c").unwrap();
    let a1 = doc.get_element_by_id("a1").unwrap();
    let a2 = doc.get_element_by_id("a2").unwrap();
    let b1 = doc.get_element_by_id("b1").unwrap();
    // Build all indexes.
    let _ = doc.get_elements_by_tag_name("span");
    let _ = doc.get_elements_by_class_name("hit");
    let _ = doc.get_elements_by_name("x");
    let _ = doc.get_elements_by_id("a1");

    // Append into middle parent 'a': must land between a1 and a2 in doc order.
    let m = doc.create_element("span");
    doc.set_attribute(m, "id", "m");
    doc.set_attribute(m, "class", "hit");
    doc.set_attribute(m, "name", "z");
    doc.append_child(a, m).unwrap();
    assert_eq!(ids(&doc, ".hit"), vec![a1, a2, m, b1]);
    assert_eq!(fresh_ids(&mut doc, ".hit"), vec![a1, a2, m, b1]);
    assert_eq!(doc.get_elements_by_tag_name("span"), vec![a1, a2, m, b1]);
    assert_eq!(doc.get_elements_by_id("m"), vec![m]);
    assert_eq!(doc.get_elements_by_name("z"), vec![m]);

    // Append nested subtree to b: all subtree elements inserted in order.
    let wrapper = doc.create_element("div");
    doc.set_attribute(wrapper, "class", "hit wrap");
    let inner = doc.create_element("span");
    doc.set_attribute(inner, "class", "hit");
    let inner2 = doc.create_element("span");
    doc.set_attribute(inner2, "id", "inner2");
    doc.append_child(wrapper, inner).unwrap();
    doc.append_child(wrapper, inner2).unwrap();
    doc.append_child(b, wrapper).unwrap();
    assert_eq!(
        ids(&doc, ".hit"),
        vec![a1, a2, m, b1, wrapper, inner]
    );
    assert_eq!(doc.get_elements_by_tag_name("span"), vec![a1, a2, m, b1, inner, inner2]);
    assert_eq!(doc.get_elements_by_id("inner2"), vec![inner2]);
    assert_eq!(fresh_ids(&mut doc, ".hit"), vec![a1, a2, m, b1, wrapper, inner]);

    // Remove middle subtree: indexes stay in document order.
    doc.remove_child(a, a2).unwrap();
    assert_eq!(ids(&doc, ".hit"), vec![a1, m, b1, wrapper, inner]);
    assert_eq!(doc.get_elements_by_class_name("other"), Vec::<NodeId>::new());
    assert_eq!(fresh_ids(&mut doc, ".hit"), vec![a1, m, b1, wrapper, inner]);
    // Reattach removed node at tail of c.
    doc.append_child(c, a2).unwrap();
    assert_eq!(ids(&doc, ".hit"), vec![a1, m, b1, wrapper, inner, a2]);
    assert_eq!(fresh_ids(&mut doc, ".hit"), vec![a1, m, b1, wrapper, inner, a2]);
    // Removing a nested subtree removes all descendant buckets too.
    doc.remove_child(b, wrapper).unwrap();
    assert_eq!(ids(&doc, ".hit"), vec![a1, m, b1, a2]);
    assert_eq!(doc.get_elements_by_tag_name("span"), vec![a1, m, b1, a2]);
    assert_eq!(doc.get_elements_by_id("inner2"), Vec::<NodeId>::new());
    assert_eq!(fresh_ids(&mut doc, ".hit"), vec![a1, m, b1, a2]);

    // insert_before (full clear path) then incremental append works again.
    let q = doc.create_element("span");
    doc.set_attribute(q, "class", "hit");
    doc.insert_before(a, q, Some(a1)).unwrap();
    assert_eq!(ids(&doc, ".hit"), vec![q, a1, m, b1, a2]);
    doc.remove_child(a, q).unwrap();
    assert_eq!(ids(&doc, ".hit"), vec![a1, m, b1, a2]);
    let tail = doc.create_element("span");
    doc.set_attribute(tail, "class", "hit");
    doc.append_child(c, tail).unwrap();
    assert_eq!(ids(&doc, ".hit"), vec![a1, m, b1, a2, tail]);

    // Detached subtree never enters document indexes until attached.
    let holder = doc.create_element("div");
    let det = doc.create_element("span");
    doc.set_attribute(det, "class", "hit det");
    doc.append_child(holder, det).unwrap();
    assert_eq!(ids(&doc, ".hit"), vec![a1, m, b1, a2, tail]);
    assert!(!doc.is_connected(holder) && !doc.is_connected(det));
    doc.append_child(c, holder).unwrap();
    assert_eq!(ids(&doc, ".hit"), vec![a1, m, b1, a2, tail, det]);
    assert_eq!(fresh_ids(&mut doc, ".hit"), vec![a1, m, b1, a2, tail, det]);
    doc.remove_child(c, holder).unwrap();
    assert_eq!(ids(&doc, ".hit"), vec![a1, m, b1, a2, tail]);

    // clear_children / replace_children correctness after incremental state.
    doc.replace_children(c, &[tail, a2]).unwrap();
    assert_eq!(ids(&doc, ".hit"), vec![a1, m, b1, tail, a2]);
    assert_eq!(fresh_ids(&mut doc, ".hit"), vec![a1, m, b1, tail, a2]);
    doc.clear_children(c).unwrap();
    assert_eq!(ids(&doc, ".hit"), vec![a1, m, b1]);
    assert_eq!(fresh_ids(&mut doc, ".hit"), vec![a1, m, b1]);
}

#[test]
fn w582a_connected_flag_detached_and_reattach() {
    let mut doc = parse_html("<html><body><div id='dst'></div></body></html>");
    let dst = doc.get_element_by_id("dst").unwrap();
    let parent = doc.create_element("div");
    let child = doc.create_element("span");
    let grand = doc.create_element("i");
    let before = doc.create_element("b");
    let after = doc.create_element("u");
    // Detached tree: every node stays disconnected with no CONNECTED flag.
    doc.append_child(parent, child).unwrap();
    doc.append_child(child, grand).unwrap();
    for n in [parent, child, grand] {
        assert!(!doc.is_connected(n), "detached node must not be connected");
        assert!(
            !doc.arena.flags(n).contains(dom::node::NodeFlags::CONNECTED),
            "CONNECTED flag must be clear on detached subtree"
        );
    }
    // insert_before on a detached parent also keeps flags clear.
    doc.insert_before(parent, before, Some(child)).unwrap();
    assert!(!doc.is_connected(before));
    assert!(!doc.arena.flags(before).contains(dom::node::NodeFlags::CONNECTED));
    // Attach to the connected document: whole subtree becomes connected.
    doc.append_child(dst, parent).unwrap();
    for n in [parent, before, child, grand] {
        assert!(doc.is_connected(n));
        assert!(doc.arena.flags(n).contains(dom::node::NodeFlags::CONNECTED));
    }
    // Insert a new node before a connected ref: connected too.
    doc.insert_before(parent, after, Some(child)).unwrap();
    assert!(doc.is_connected(after));
    assert!(doc.arena.flags(after).contains(dom::node::NodeFlags::CONNECTED));
    // Detach: entire subtree flags cleared (element_by_id hidden too).
    doc.set_attribute(grand, "id", "g1");
    assert_eq!(doc.get_element_by_id("g1"), Some(grand));
    doc.remove_child(dst, parent).unwrap();
    for n in [parent, before, after, child, grand] {
        assert!(!doc.is_connected(n));
        assert!(!doc.arena.flags(n).contains(dom::node::NodeFlags::CONNECTED));
    }
    assert_eq!(doc.get_element_by_id("g1"), None);
    // Append text child to detached parent stays disconnected.
    let t = doc.create_text("x");
    doc.append_child(parent, t).unwrap();
    assert!(!doc.is_connected(t));
    assert!(!doc.arena.flags(t).contains(dom::node::NodeFlags::CONNECTED));
    // Reattach whole subtree restores connected flags.
    doc.append_child(dst, parent).unwrap();
    assert!(doc.is_connected(t));
    assert_eq!(doc.get_element_by_id("g1"), Some(grand));
}

#[test]
fn w582a_randomized_mutation_query_fuzz() {
    let mut doc = parse_html(
        "<html><body><div id='root'><span class='a' data-k='0'>x</span>\
         <p class='b' name='n'>y</p></div></body></html>",
    );
    let root = doc.get_element_by_id("root").unwrap();
    let mut elems: Vec<NodeId> = vec![
        root,
        doc.query_selector("span.a").unwrap().unwrap(),
        doc.query_selector("p.b").unwrap().unwrap(),
    ];
    let selectors = [
        ".a",
        ".b",
        ".c",
        "span",
        "p",
        "div",
        "span.a",
        "p.b",
        "[data-k]",
        "#id0",
        "#id1",
        "div > span",
    ];
    let classes = ["a", "b", "c"];
    let mut seed: u64 = 0xD1B54A32D192ED03;
    let mut next = || {
        seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (seed >> 33) as usize
    };
    for iter in 0..300 {
        // Populate caches before mutation.
        for sel in selectors {
            let _ = doc.query_selector_all(sel).unwrap();
        }
        let _ = doc.get_elements_by_tag_name("span");
        let _ = doc.get_elements_by_class_name("a");
        let _ = doc.get_elements_by_id("id0");
        let _ = doc.get_elements_by_name("n");
        let _ = doc.text_content_cached(root);
        let _ = doc.attr_scan_cached(root, "data-k");
        let mut vis = String::new();
        let _ = doc.collect_text_into_cached(root, &mut vis);
        let live: Vec<NodeId> = elems
            .iter()
            .copied()
            .filter(|&id| doc.arena.is_live(id))
            .collect();
        let el = live[next() % live.len()];
        let cls = classes[next() % classes.len()];
        match next() % 14 {
            0 => {
                doc.set_attribute(el, "class", cls);
            }
            1 => {
                doc.remove_attribute(el, "class");
            }
            2 => {
                doc.set_attribute(el, "data-k", &(iter % 7).to_string());
            }
            3 => {
                doc.set_attribute(el, "id", &format!("id{}", iter % 2));
            }
            4 => {
                doc.set_attribute(el, "name", &format!("n{}", iter % 3));
            }
            5 => {
                doc.set_attribute(el, "style", if iter % 2 == 0 { "display:none" } else { "display:block" });
            }
            6 => {
                doc.set_text_content(el, &format!("t{}", iter % 4));
            }
            7 => {
                let new = doc.create_element("span");
                doc.set_attribute(new, "class", cls);
                doc.set_attribute(new, "data-k", &(iter % 9).to_string());
                if doc.append_child(root, new).is_ok() {
                    elems.push(new);
                }
            }
            8 => {
                // Append into a mid-document parent sometimes.
                let new = doc.create_element("span");
                doc.set_attribute(new, "class", cls);
                if let Some(&first) = doc.children(root).and_then(|c| c.first()) {
                    if doc.append_child(first, new).is_ok() {
                        elems.push(new);
                    }
                }
            }
            9 => {
                if let Some(child) = doc.children(root).and_then(|c| c.last().copied()) {
                    let _ = doc.remove_child(root, child);
                }
            }
            10 => {
                let new = doc.create_element("p");
                doc.set_attribute(new, "class", cls);
                let refc = doc.children(root).and_then(|c| c.first().copied());
                if doc.insert_before(root, new, refc).is_ok() {
                    elems.push(new);
                }
            }
            11 => {
                if let Some(h) = doc.ensure_wrapper_handle(el) {
                    let _ = doc.enqueue_set_attribute(h, "class", cls);
                    let _ = doc.enqueue_set_attribute(h, "data-k", &(iter % 5).to_string());
                    let _ = doc.journal_drain_apply();
                }
            }
            12 => {
                // Move an existing element to the end of root.
                if el != root {
                    let _ = doc.append_child(root, el);
                }
            }
            _ => {
                // Detached parent child creation (should not pollute indexes).
                let detp = doc.create_element("div");
                let d = doc.create_element("span");
                doc.set_attribute(d, "class", "a");
                let _ = doc.append_child(detp, d);
                assert_eq!(doc.query_selector_all(".a").unwrap().contains(&d), false);
                let _ = doc.remove_child(detp, d);
            }
        }

        // Cached results must match a freshly rebuilt cache (scan_cache_clear
        // also resets order_rank/order_valid, forcing a full rebuild).
        for sel in selectors {
            let cached = doc.query_selector_all(sel).unwrap();
            let fresh = fresh_ids(&mut doc, sel);
            assert_eq!(cached, fresh, "iter {iter} selector {sel}");
            let tag = doc.get_elements_by_tag_name("span");
            let fresh_span = fresh_ids(&mut doc, "span");
            assert_eq!(tag, fresh_span, "iter {iter} tag index order");
            let cls_a = doc.get_elements_by_class_name("a");
            let fresh_a = fresh_ids(&mut doc, ".a");
            assert_eq!(cls_a, fresh_a, "iter {iter} class index order");
            let by_id = doc.get_elements_by_id("id0");
            let fresh_id = fresh_ids(&mut doc, "#id0");
            assert_eq!(by_id, fresh_id, "iter {iter} id index order");
            let by_name = doc.get_elements_by_name("n");
            let fresh_n = fresh_ids(&mut doc, "[name='n']");
            assert_eq!(by_name, fresh_n, "iter {iter} name index order");
            // Re-populate after the full clear before next iteration.
            let _ = doc.query_selector_all(sel).unwrap();
        }
        let cached_text = doc.text_content_cached(root);
        let fresh_text = doc.text_content(root);
        assert_eq!(cached_text, fresh_text, "iter {iter} text");
        let cached_attrs = doc.attr_scan_cached(root, "data-k");
        let mut fresh_attrs = Vec::new();
        doc.collect_attr_values_into(root, "data-k", &mut fresh_attrs);
        assert_eq!(&*cached_attrs, &fresh_attrs, "iter {iter} attrs");
        let mut cached_vis = String::new();
        doc.collect_text_into_cached(root, &mut cached_vis);
        let mut fresh_vis = String::new();
        doc.collect_text_into(root, &mut fresh_vis);
        assert_eq!(cached_vis, fresh_vis, "iter {iter} visible text");
    }
}
