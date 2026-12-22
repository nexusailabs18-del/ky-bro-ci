//! KYVELIX-W520A — dom internal fixes: shared observer records (Arc<str>),
//! move-into-last dispatch, dirty-flag observer index, detached
//! element_by_id lookup, early-exit query_selector_in.

use dom::mutation::{MutationObserver, MutationObserverInit, MutationType};
use dom::{parse_html, Document, ScriptDom};
use std::sync::Arc;

fn attr_init(subtree: bool, old_value: bool) -> MutationObserverInit {
    MutationObserverInit {
        child_list: false,
        attributes: true,
        character_data: false,
        subtree,
        attribute_old_value: old_value,
        character_data_old_value: false,
        attribute_filter: None,
    }
}

#[test]
fn w520a_observer_record_sharing_and_take_records() {
    let mut doc = Document::new();
    let root = doc.create_element("div");
    let leaf = doc.create_element("span");
    doc.append_child(root, leaf).unwrap();
    doc.mutation_observers.push(MutationObserver::new(root, attr_init(true, true)));
    doc.mutation_observers.push(MutationObserver::new(leaf, attr_init(false, true)));
    doc.mutation_observers.push(MutationObserver::new(root, MutationObserverInit {
        child_list: true,
        attributes: false,
        character_data: false,
        subtree: true,
        attribute_old_value: false,
        character_data_old_value: false,
        attribute_filter: None,
    }));

    doc.set_attribute(leaf, "data-x", "1");
    assert_eq!(doc.mutation_observers[0].records.len(), 1);
    assert_eq!(doc.mutation_observers[1].records.len(), 1);
    assert_eq!(doc.mutation_observers[2].records.len(), 0);
    let r0 = &doc.mutation_observers[0].records[0];
    let r1 = &doc.mutation_observers[1].records[0];
    assert!(matches!(r0.mutation_type, MutationType::Attributes));
    assert_eq!(r0.target, leaf);
    assert_eq!(r0.attribute_name.as_deref(), Some("data-x"));
    assert_eq!(r1.attribute_name.as_deref(), Some("data-x"));
    assert_eq!(r0.old_value, None);
    // Shared immutable strings: both observers' records point at the same Arc.
    assert!(Arc::ptr_eq(
        r0.attribute_name.as_ref().unwrap(),
        r1.attribute_name.as_ref().unwrap()
    ));

    // Mutating one observer's record must not affect another observer.
    doc.mutation_observers[0].records[0].attribute_name = Some(Arc::from("mutated"));
    doc.mutation_observers[0].records[0].old_value = Some(Arc::from("old"));
    assert_eq!(doc.mutation_observers[1].records[0].attribute_name.as_deref(), Some("data-x"));
    assert_eq!(doc.mutation_observers[1].records[0].old_value, None);

    // takeRecords drains only the selected observer.
    let taken = doc.mutation_observers[0].take_records();
    assert_eq!(taken.len(), 1);
    assert_eq!(taken[0].attribute_name.as_deref(), Some("mutated"));
    assert!(doc.mutation_observers[0].records.is_empty());
    assert_eq!(doc.mutation_observers[1].records.len(), 1);
    assert!(doc.mutation_observers[0].take_records().is_empty());

    // Subsequent mutations append in order to each observer independently.
    doc.set_attribute(leaf, "data-x", "2");
    assert_eq!(doc.mutation_observers[0].records.len(), 1);
    assert_eq!(doc.mutation_observers[1].records.len(), 2);
    assert_eq!(doc.mutation_observers[1].records[0].old_value, None);
    assert_eq!(doc.mutation_observers[1].records[1].old_value.as_deref(), Some("1"));
    assert_eq!(doc.mutation_observers[1].records[1].attribute_name.as_deref(), Some("data-x"));
}

#[test]
fn w520a_script_observer_take_records_and_sharing() {
    let mut sd = ScriptDom::new(parse_html(
        "<html><body><div id='root'><span id='s'>x</span></div></body></html>",
    ));
    let root = sd.get_element_by_id("root").unwrap();
    let s = sd.get_element_by_id("s").unwrap();
    let o_root = sd.observe_mutations(root, attr_init(true, true)).unwrap();
    let o_s = sd.observe_mutations(s, attr_init(false, true)).unwrap();

    sd.set_attribute(s, "data-a", "1").unwrap();
    sd.drain().unwrap();
    let r_root = sd.take_mutation_records(o_root);
    assert_eq!(r_root.len(), 1);
    assert_eq!(r_root[0].attribute_name.as_deref(), Some("data-a"));
    // Taking from one observer leaves the other's queue intact.
    let r_s = sd.take_mutation_records(o_s);
    assert_eq!(r_s.len(), 1);
    assert_eq!(r_s[0].attribute_name.as_deref(), Some("data-a"));
    assert!(sd.take_mutation_records(o_root).is_empty());

    sd.set_attribute(s, "data-a", "2").unwrap();
    sd.drain().unwrap();
    let all = sd.take_all_mutation_records();
    assert_eq!(all.len(), 2);
    let ids: Vec<_> = all.iter().map(|(id, _)| *id).collect();
    assert!(ids.contains(&o_root) && ids.contains(&o_s));
    for (_, recs) in &all {
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].old_value.as_deref(), Some("1"));
    }
    assert!(sd.take_all_mutation_records().is_empty());
}

#[test]
fn w520a_observer_index_dirty_flag() {
    let mut doc = Document::new();
    let root = doc.create_element("div");
    let a = doc.create_element("span");
    let b = doc.create_element("span");
    doc.append_child(root, a).unwrap();
    doc.append_child(root, b).unwrap();
    doc.mutation_observers.push(MutationObserver::new(a, attr_init(false, false)));
    doc.set_attribute(a, "data-x", "1");
    assert_eq!(doc.mutation_observers[0].records.len(), 1);

    // Direct retarget through the public list marks the index dirty.
    doc.mutation_observers[0].target = b;
    doc.set_attribute(a, "data-x", "2");
    assert_eq!(doc.mutation_observers[0].records.len(), 1, "old target no longer matches");
    doc.set_attribute(b, "data-x", "3");
    assert_eq!(doc.mutation_observers[0].records.len(), 2, "new target matches");

    // Direct push also marks dirty and is picked up.
    doc.mutation_observers.push(MutationObserver::new(a, attr_init(false, false)));
    doc.set_attribute(a, "data-x", "4");
    assert_eq!(doc.mutation_observers[1].records.len(), 1);

    // Direct clear marks dirty; no observers remain.
    doc.mutation_observers.clear();
    doc.set_attribute(a, "data-x", "5");
    assert!(doc.mutation_observers.is_empty());
}

#[test]
fn w520a_detached_element_by_id_lookup() {
    let mut doc = parse_html(
        "<html><body><div id='a'><span id='child'>x</span></div><div id='b'>y</div></body></html>",
    );
    let body = doc.body().unwrap();
    let a = doc.get_element_by_id("a").unwrap();
    let child = doc.get_element_by_id("child").unwrap();
    let b = doc.get_element_by_id("b").unwrap();
    assert_eq!(doc.get_element_by_id("a"), Some(a));

    // Detach subtree: neither the root nor its descendants are found.
    doc.remove_child(body, a).unwrap();
    assert_eq!(doc.get_element_by_id("a"), None);
    assert_eq!(doc.get_element_by_id("child"), None);
    assert_eq!(doc.get_element_by_id("b"), Some(b));
    // Detached subtree is still queryable when rooted explicitly.
    assert_eq!(doc.query_selector_in(a, "span").unwrap(), Some(child));

    // Re-attach restores lookup for the whole subtree.
    doc.append_child(body, a).unwrap();
    assert_eq!(doc.get_element_by_id("a"), Some(a));
    assert_eq!(doc.get_element_by_id("child"), Some(child));

    // Detach only the child.
    doc.remove_child(a, child).unwrap();
    assert_eq!(doc.get_element_by_id("child"), None);
    assert_eq!(doc.get_element_by_id("a"), Some(a));
    doc.append_child(a, child).unwrap();
    assert_eq!(doc.get_element_by_id("child"), Some(child));

    // Freshly created detached element with an id is not found until attached.
    let det = doc.create_element("div");
    assert!(doc.set_attribute(det, "id", "det"));
    assert_eq!(doc.get_element_by_id("det"), None);
    doc.append_child(body, det).unwrap();
    assert_eq!(doc.get_element_by_id("det"), Some(det));
    assert!(doc.free_node(det) > 0);
    assert_eq!(doc.get_element_by_id("det"), None);

    // W503A id-change behavior preserved.
    assert!(doc.set_attribute(a, "id", "renamed"));
    assert_eq!(doc.get_element_by_id("a"), None);
    assert_eq!(doc.get_element_by_id("renamed"), Some(a));

    // Hand-built document (no parser): document element counts as connected.
    let mut h = Document::new();
    let html = h.create_element("html");
    h.document_children.push(html);
    let body2 = h.create_element("body");
    h.append_child(html, body2).unwrap();
    let d2 = h.create_element("div");
    assert!(h.set_attribute(d2, "id", "hand"));
    h.append_child(body2, d2).unwrap();
    assert_eq!(h.get_element_by_id("hand"), Some(d2));
    h.remove_child(body2, d2).unwrap();
    assert_eq!(h.get_element_by_id("hand"), None);
}

#[test]
fn w520a_detached_duplicate_id_semantics() {
    let mut doc = parse_html(
        "<html><body><div id='dup'>1</div><div id='dup'>2</div></body></html>",
    );
    let body = doc.body().unwrap();
    let dups = doc.get_elements_by_id("dup");
    assert_eq!(dups.len(), 2);
    let mapped = doc.get_element_by_id("dup").unwrap();
    assert_eq!(mapped, dups[1], "last insert wins (W503A)");

    // Detaching the non-mapped duplicate leaves the mapped one visible.
    doc.remove_child(body, dups[0]).unwrap();
    assert_eq!(doc.get_element_by_id("dup"), Some(mapped));
    // Detaching the mapped duplicate hides it; re-attaching restores it.
    doc.remove_child(body, mapped).unwrap();
    assert_eq!(doc.get_element_by_id("dup"), None);
    doc.append_child(body, mapped).unwrap();
    assert_eq!(doc.get_element_by_id("dup"), Some(mapped));
}

#[test]
fn w520a_query_selector_in_early_exit() {
    let mut sd = ScriptDom::new(parse_html(
        "<html><body><div id='root'><p class='item' id='p1'>1</p>\
         <p class='item' id='p2'>2</p></div></body></html>",
    ));
    let root = sd.get_element_by_id("root").unwrap();
    let p1 = sd.get_element_by_id("p1").unwrap();
    let p2 = sd.get_element_by_id("p2").unwrap();
    assert_eq!(sd.query_selector_in(root, ".item").unwrap(), Some(p1));
    assert_eq!(sd.query_selector_in(root, "#p2").unwrap(), Some(p2));
    assert_eq!(sd.query_selector_in(root, "div").unwrap(), None, "root excluded");
    assert_eq!(sd.query_selector_all_in(root, ".item").unwrap(), vec![p1, p2]);

    let p3 = sd.create_element("p").unwrap();
    sd.set_attribute(p3, "class", "item").unwrap();
    sd.append_child(root, p3).unwrap();
    sd.drain().unwrap();
    assert_eq!(sd.query_selector_in(root, ".item").unwrap(), Some(p1));
    assert_eq!(sd.query_selector_all_in(root, ".item").unwrap().len(), 3);
}
