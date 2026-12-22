//! KYVELIX-W460A — cache-invalidation correctness for W459A scan caches.
//!
//! Every observable mutation path (Document helpers, direct `node_mut`,
//! `ElementData` setters, `DomStore` direct mutators, parser fast paths,
//! journal apply, style bumps, document_element_hint changes) must leave
//! cached queries/text/attr scans fresh.

use dom::arena::Attr;
use dom::inline_str::InlineStr;
use dom::node::NodeId;
use dom::{parse_html, parse_html_into, Document};

fn ids(doc: &Document, sel: &str) -> Vec<NodeId> {
    doc.query_selector_all(sel).unwrap()
}

fn attr_pairs(doc: &Document, root: NodeId, name: &str) -> Vec<(NodeId, String)> {
    let mut out = Vec::new();
    doc.collect_attr_values_into(root, name, &mut out);
    out
}

#[test]
fn w460a_direct_node_mut_attr_and_text_edits_invalidate() {
    let mut doc = parse_html(
        "<html><body><div id=\"root\"><span id=\"s1\" class=\"old\" name=\"old\" data-x=\"1\">a</span></div></body></html>",
    );
    let root = doc.get_element_by_id("root").unwrap();
    let s1 = doc.get_element_by_id("s1").unwrap();
    let text = doc.first_child(s1).unwrap();

    // Populate every cache kind.
    assert_eq!(ids(&doc, ".old"), vec![s1]);
    assert_eq!(doc.get_elements_by_class_name("old"), vec![s1]);
    assert_eq!(doc.get_elements_by_name("old"), vec![s1]);
    assert_eq!(doc.get_elements_by_id("s1"), vec![s1]);
    assert_eq!(doc.get_elements_by_tag_name("span"), vec![s1]);
    assert_eq!(doc.attr_scan_cached(root, "data-x").len(), 1);
    assert_eq!(doc.text_content_cached(root), "a");
    let mut vis = String::new();
    assert_eq!(doc.collect_text_into_cached(root, &mut vis), 1);

    // Node::set_attr through Document::node_mut.
    doc.node_mut(s1).unwrap().set_attr("class", "new");
    assert_eq!(ids(&doc, ".old"), Vec::<NodeId>::new());
    assert_eq!(ids(&doc, ".new"), vec![s1]);
    assert_eq!(doc.get_elements_by_class_name("new"), vec![s1]);

    // ElementData::set_attr through node_mut.
    doc.node_mut(s1)
        .unwrap()
        .data
        .as_element_mut()
        .unwrap()
        .set_attr("name", "n2");
    assert_eq!(doc.get_elements_by_name("old"), Vec::<NodeId>::new());
    assert_eq!(doc.get_elements_by_name("n2"), vec![s1]);

    // ElementData::set_attr_owned.
    doc.node_mut(s1)
        .unwrap()
        .data
        .as_element_mut()
        .unwrap()
        .set_attr_owned("data-x", "9".to_string());
    let cached = doc.attr_scan_cached(root, "data-x");
    assert_eq!(cached.len(), 1);
    assert_eq!(cached[0].1, "9");
    assert_eq!(attr_pairs(&doc, root, "data-x"), vec![(s1, "9".to_string())]);

    // ElementData::remove_attr / Node::remove_attr.
    doc.node_mut(s1)
        .unwrap()
        .data
        .as_element_mut()
        .unwrap()
        .remove_attr("id");
    assert_eq!(doc.get_elements_by_id("s1"), Vec::<NodeId>::new());
    doc.node_mut(s1).unwrap().remove_attr("class");
    assert_eq!(ids(&doc, ".new"), Vec::<NodeId>::new());

    // Direct text node data edit through node_mut.
    doc.node_mut(text)
        .unwrap()
        .data
        .as_text_mut()
        .unwrap()
        .push_str("b");
    assert_eq!(doc.text_content_cached(root), "ab");
    let mut vis2 = String::new();
    doc.collect_text_into_cached(root, &mut vis2);
    assert_eq!(vis2, "ab");
}

#[test]
fn w460a_domstore_direct_mutators_invalidate() {
    let mut doc = parse_html(
        "<html><body><div id=\"root\"><span id=\"s1\" class=\"old\">a</span></div></body></html>",
    );
    let root = doc.get_element_by_id("root").unwrap();
    let s1 = doc.get_element_by_id("s1").unwrap();
    let text = doc.first_child(s1).unwrap();

    // Direct DomStore::node_mut attr edit.
    assert_eq!(ids(&doc, ".old"), vec![s1]);
    doc.arena.node_mut(s1).unwrap().set_attr("class", "arena");
    assert_eq!(ids(&doc, ".old"), Vec::<NodeId>::new());
    assert_eq!(ids(&doc, ".arena"), vec![s1]);

    // Direct ElementData edit through the public element_array column.
    let dense = doc.arena.archetype_slot_array[s1.0 as usize] as usize;
    doc.arena.element_array[dense]
        .data
        .as_element_mut()
        .unwrap()
        .set_attr("class", "raw");
    assert_eq!(ids(&doc, ".arena"), Vec::<NodeId>::new());
    assert_eq!(ids(&doc, ".raw"), vec![s1]);

    // Direct DomStore::node_mut text edit.
    assert_eq!(doc.text_content_cached(root), "a");
    doc.arena
        .node_mut(text)
        .unwrap()
        .data
        .as_text_mut()
        .unwrap()
        .push_str("Z");
    assert_eq!(doc.text_content_cached(root), "aZ");

    // Direct structural mutators: push_child / remove_child_at / set_parent.
    let extra = doc.create_element("span");
    doc.arena.node_mut(extra).unwrap().set_attr("class", "k");
    assert_eq!(ids(&doc, "span").len(), 1);
    doc.arena.push_child(root, extra);
    assert_eq!(ids(&doc, "span").len(), 2);
    assert_eq!(ids(&doc, "span.k"), vec![extra]);
    let idx = doc.arena.child_index(extra) as usize;
    doc.arena.remove_child_at(root, idx);
    assert_eq!(ids(&doc, "span").len(), 1);
    assert_eq!(ids(&doc, "span.k"), Vec::<NodeId>::new());

    // set_parent changes combinator matching.
    assert_eq!(ids(&doc, "div > span"), vec![s1]);
    doc.arena.set_parent(s1, None);
    assert_eq!(ids(&doc, "div > span"), Vec::<NodeId>::new());
    doc.arena.set_parent(s1, Some(root));
    assert_eq!(ids(&doc, "div > span"), vec![s1]);

    // Direct free removes the node from cached scans.
    let extra2 = doc.create_element("span");
    doc.arena.node_mut(extra2).unwrap().set_attr("class", "z");
    doc.arena.push_child(root, extra2);
    assert_eq!(ids(&doc, "span.z"), vec![extra2]);
    doc.arena.free(extra2);
    assert_eq!(ids(&doc, "span.z"), Vec::<NodeId>::new());
}

#[test]
fn w460a_parser_journal_style_and_hint_paths() {
    // parse_html_into clears caches and resets epoch.
    let mut doc = parse_html(
        "<html><body><div id=\"root\"><span class=\"old\" data-x=\"1\">a</span></div></body></html>",
    );
    let root = doc.get_element_by_id("root").unwrap();
    assert_eq!(ids(&doc, ".old").len(), 1);
    assert_eq!(doc.text_content_cached(root), "a");
    assert_eq!(doc.attr_scan_cached(root, "data-x").len(), 1);
    parse_html_into(
        "<html><body><p class=\"new\" data-x=\"2\">fresh</p></body></html>",
        &mut doc,
    );
    assert_eq!(ids(&doc, ".old"), Vec::<NodeId>::new());
    assert_eq!(ids(&doc, ".new").len(), 1);
    let body = doc.body().unwrap();
    assert_eq!(doc.text_content_cached(body), "fresh");
    assert_eq!(doc.attr_scan_cached(body, "data-x").len(), 1);
    assert_eq!(doc.attr_scan_cached(body, "data-x")[0].1, "2");

    // clear_retain_capacity resets epoch and cache.
    doc.clear_retain_capacity();
    assert_eq!(doc.mutation_epoch(), 0);
    let st = doc.scan_cache_stats();
    assert_eq!(st.selector_cache_entries, 0);
    assert_eq!(st.tag_index_built, false);
    let html = doc.create_element("html");
    let body2 = doc.create_element("body");
    doc.append_child(html, body2).unwrap();
    let p = doc.create_element("p");
    doc.set_attribute(p, "class", "after");
    doc.append_child(body2, p).unwrap();
    assert_eq!(ids(&doc, ".after"), vec![p]);

    // Journal apply invalidates caches.
    let mut jdoc = parse_html(
        "<html><body><div id=\"root\"><span id=\"s1\" class=\"old\" data-x=\"1\">a</span></div></body></html>",
    );
    let jroot = jdoc.get_element_by_id("root").unwrap();
    let js1 = jdoc.get_element_by_id("s1").unwrap();
    let extra = jdoc.create_element("p");
    jdoc.set_attribute(extra, "class", "j");
    let hroot = jdoc.ensure_wrapper_handle(jroot).unwrap();
    let hs1 = jdoc.ensure_wrapper_handle(js1).unwrap();
    let hextra = jdoc.ensure_wrapper_handle(extra).unwrap();
    // Populate caches after setup.
    assert_eq!(ids(&jdoc, ".old"), vec![js1]);
    assert_eq!(ids(&jdoc, ".j"), Vec::<NodeId>::new());
    assert_eq!(jdoc.text_content_cached(jroot), "a");
    assert_eq!(jdoc.attr_scan_cached(jroot, "data-x").len(), 1);
    jdoc.enqueue_set_attribute(hs1, "class", "new").unwrap();
    jdoc.enqueue_set_attribute(hs1, "data-x", "7").unwrap();
    jdoc.enqueue_set_text_content(hs1, "journal").unwrap();
    jdoc.enqueue_append_child(hroot, hextra).unwrap();
    let stats = jdoc.journal_drain_apply();
    assert!(stats.applied >= 4, "stats={stats:?}");
    assert_eq!(ids(&jdoc, ".old"), Vec::<NodeId>::new());
    assert_eq!(ids(&jdoc, ".new"), vec![js1]);
    assert_eq!(ids(&jdoc, ".j"), vec![extra]);
    assert_eq!(jdoc.text_content_cached(jroot), "journal");
    let cached = jdoc.attr_scan_cached(jroot, "data-x");
    assert_eq!(cached.len(), 1);
    assert_eq!(cached[0].1, "7");

    // bump_style_version invalidates visible-text cache after a raw attr edit.
    let mut sdoc = parse_html(
        "<html><body><div id=\"root\"><span id=\"s1\">visible</span></div></body></html>",
    );
    let sroot = sdoc.get_element_by_id("root").unwrap();
    let ss1 = sdoc.get_element_by_id("s1").unwrap();
    let mut vis = String::new();
    assert_eq!(sdoc.collect_text_into_cached(sroot, &mut vis), 1);
    assert_eq!(vis, "visible");
    let dense = sdoc.arena.archetype_slot_array[ss1.0 as usize] as usize;
    sdoc.arena.element_array[dense]
        .data
        .as_element_mut()
        .unwrap()
        .attrs
        .push(Attr {
            name: dom::name_str::NameStr::from_str("style"),
            value: InlineStr::from_str("display:none"),
        });
    let e0 = sdoc.mutation_epoch();
    let _ = sdoc.bump_style_version(ss1);
    assert_eq!(sdoc.mutation_epoch(), e0 + 1);
    let mut vis2 = String::new();
    assert_eq!(sdoc.collect_text_into_cached(sroot, &mut vis2), 0);
    assert_eq!(vis2, "");

    // document_element_hint change invalidates document-root caches.
    let mut hdoc = Document::new();
    assert!(hdoc.query_selector_all("html").unwrap().is_empty());
    let html = hdoc.create_element("html");
    assert_eq!(hdoc.query_selector_all("html").unwrap(), vec![html]);
    assert_eq!(hdoc.get_elements_by_tag_name("html"), vec![html]);
}

#[test]
fn w460a_epoch_wrap_and_clear() {
    let mut doc = parse_html(
        "<html><body><div id=\"root\"><span id=\"s1\" class=\"old\">a</span></div></body></html>",
    );
    let s1 = doc.get_element_by_id("s1").unwrap();
    assert_eq!(ids(&doc, ".old"), vec![s1]);
    assert_eq!(doc.text_content_cached(doc.get_element_by_id("root").unwrap()), "a");
    doc.mutation_epoch = u32::MAX;
    doc.set_attribute(s1, "class", "wrapped");
    assert_eq!(doc.mutation_epoch(), 1);
    assert_eq!(ids(&doc, ".old"), Vec::<NodeId>::new());
    assert_eq!(ids(&doc, ".wrapped"), vec![s1]);
    assert_eq!(doc.scan_cache_stats().epoch, 1);
    // Cache still works after wrap.
    assert_eq!(ids(&doc, ".wrapped"), vec![s1]);
    assert!(doc.scan_cache_stats().hits >= 1);
}

#[test]
fn w460a_randomized_mutation_query_fuzz() {
    let mut doc = parse_html(
        "<html><body><div id=\"root\"><span class=\"a\" data-k=\"0\">x</span><p class=\"b\">y</p></div></body></html>",
    );
    let root = doc.get_element_by_id("root").unwrap();
    let mut elems: Vec<NodeId> = vec![
        doc.get_element_by_id("root").unwrap(),
        doc.query_selector("span.a").unwrap().unwrap(),
        doc.query_selector("p.b").unwrap().unwrap(),
    ];
    let selectors = [".a", ".b", ".c", "span", "p", "span.a", "p.b", "[data-k]", "#id0", "#id1"];
    let classes = ["a", "b", "c"];
    let mut seed: u64 = 0x9E3779B97F4A7C15;
    let mut next = || {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (seed >> 33) as usize
    };
    let mut arena_attached: Vec<NodeId> = Vec::new();

    for iter in 0..250 {
        // Populate caches before mutation.
        for sel in selectors {
            let _ = doc.query_selector_all(sel).unwrap();
        }
        let _ = doc.text_content_cached(root);
        let _ = doc.attr_scan_cached(root, "data-k");

        let live: Vec<NodeId> = elems
            .iter()
            .copied()
            .filter(|&id| doc.arena.is_live(id))
            .collect();
        let el = live[next() % live.len()];
        let cls = classes[next() % classes.len()];
        match next() % 12 {
            0 => {
                doc.set_attribute(el, "class", cls);
            }
            1 => {
                doc.remove_attribute(el, "class");
            }
            2 => {
                doc.node_mut(el).unwrap().set_attr("data-k", &(iter % 7).to_string());
            }
            3 => {
                doc.node_mut(el)
                    .unwrap()
                    .data
                    .as_element_mut()
                    .unwrap()
                    .set_attr("name", &format!("n{}", iter % 5));
            }
            4 => {
                doc.arena
                    .node_mut(el)
                    .unwrap()
                    .set_attr("id", &format!("id{}", iter % 2));
            }
            5 => {
                let dense = doc.arena.archetype_slot_array[el.0 as usize] as usize;
                doc.arena.element_array[dense]
                    .data
                    .as_element_mut()
                    .unwrap()
                    .set_attr("class", cls);
            }
            6 => {
                let new = doc.create_element("span");
                doc.set_attribute(new, "class", cls);
                doc.set_attribute(new, "data-k", &(iter % 9).to_string());
                if doc.append_child(root, new).is_ok() {
                    elems.push(new);
                }
            }
            7 => {
                if let Some(child) = doc.children(root).and_then(|c| c.last().copied()) {
                    let _ = doc.remove_child(root, child);
                }
            }
            8 => {
                doc.set_text_content(el, &format!("t{}", iter % 4));
            }
            9 => {
                if let Some(h) = doc.ensure_wrapper_handle(el) {
                    let _ = doc.enqueue_set_attribute(h, "class", cls);
                    let _ = doc.enqueue_set_attribute(h, "data-k", &(iter % 5).to_string());
                    let _ = doc.journal_drain_apply();
                }
            }
            10 => {
                // Direct DomStore structural insert (bypasses Document epoch).
                let extra = doc.create_element("span");
                doc.arena.node_mut(extra).unwrap().set_attr("class", cls);
                doc.arena.push_child(root, extra);
                elems.push(extra);
                arena_attached.push(extra);
            }
            _ => {
                if let Some(extra) = arena_attached.pop() {
                    if doc.arena.is_live(extra) {
                        let idx = doc.arena.child_index(extra) as usize;
                        doc.arena.remove_child_at(root, idx);
                    }
                }
            }
        }

        // Cached results must equal a fresh rebuild after clearing the cache.
        for sel in selectors {
            let cached = doc.query_selector_all(sel).unwrap();
            doc.scan_cache_clear();
            let fresh = doc.query_selector_all(sel).unwrap();
            assert_eq!(cached, fresh, "iter {iter} selector {sel}");
        }
        let cached_text = doc.text_content_cached(root);
        let fresh_text = doc.text_content(root);
        assert_eq!(cached_text, fresh_text, "iter {iter} text");
        let cached_attrs = doc.attr_scan_cached(root, "data-k");
        let fresh_attrs = attr_pairs(&doc, root, "data-k");
        assert_eq!(&*cached_attrs, &fresh_attrs, "iter {iter} attrs");
    }
}
