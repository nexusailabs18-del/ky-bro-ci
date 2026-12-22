//! KYVELIX-W575A — dom residuals: dead-prefix clear after reattach, O(k)
//! replaceChildren dedupe/moves, bulk removal observer/order.

use dom::mutation::{MutationObserver, MutationObserverInit, MutationRecord, MutationType};
use dom::node::{NodeFlags, NodeId};
use dom::{parse_html, Document};

fn base_doc() -> Document {
    parse_html("<!doctype html><html><body><div id='root'></div><div id='other'></div><div id='third'></div></body></html>")
}

fn kids(doc: &Document, p: NodeId) -> Vec<NodeId> {
    doc.children(p).unwrap_or(&[]).to_vec()
}

fn obs_init() -> MutationObserverInit {
    MutationObserverInit {
        child_list: true,
        attributes: false,
        character_data: false,
        subtree: false,
        attribute_old_value: false,
        character_data_old_value: false,
        attribute_filter: None,
    }
}

fn assert_links(doc: &Document, parent: NodeId) {
    let ks = kids(doc, parent);
    let mut ord = 0u32;
    for (i, &c) in ks.iter().enumerate() {
        assert_eq!(doc.parent(c), Some(parent), "parent {i}");
        assert_eq!(doc.arena.child_index(c), i as u32, "child_index {i}");
        assert_eq!(doc.prev_sibling(c), if i == 0 { None } else { Some(ks[i - 1]) }, "prev {i}");
        assert_eq!(doc.next_sibling(c), ks.get(i + 1).copied(), "next {i}");
        if doc.node(c).map(|n| n.is_element()).unwrap_or(false) {
            ord += 1;
            assert_eq!(doc.arena.element_index(c), ord, "elem_index {i}");
        } else {
            assert_eq!(doc.arena.element_index(c), 0, "non-element elem_index {i}");
        }
    }
    assert_eq!(doc.arena.element_count(parent), ord);
    assert_eq!(doc.arena.child_count(parent), Some(ks.len()));
}

fn detach_clean(doc: &Document, n: NodeId) {
    assert_eq!(doc.parent(n), None);
    assert_eq!(doc.prev_sibling(n), None);
    assert_eq!(doc.next_sibling(n), None);
    assert_eq!(doc.arena.child_index(n), 0);
    assert_eq!(doc.arena.element_index(n), 0);
    assert!(!doc.arena.flags(n).contains(NodeFlags::CONNECTED));
}

#[test]
fn w575a_head_pop_reattach_other_parent_clear_old() {
    let mut doc = base_doc();
    let root = doc.get_element_by_id("root").unwrap();
    let other = doc.get_element_by_id("other").unwrap();
    let cs: Vec<NodeId> = (0..5).map(|_| doc.create_element("span")).collect();
    for &c in &cs {
        doc.append_child(root, c).unwrap();
    }
    // Head pops leave a dead prefix in root's backing child vec.
    doc.remove_child(root, cs[0]).unwrap();
    doc.remove_child(root, cs[1]).unwrap();
    assert_eq!(kids(&doc, root), vec![cs[2], cs[3], cs[4]]);
    // Reattach one of root's remaining children to `other` (now owned by
    // another parent with its own child_index).
    doc.remove_child(root, cs[2]).unwrap();
    doc.append_child(other, cs[2]).unwrap();
    assert_eq!(kids(&doc, other), vec![cs[2]]);
    assert_eq!(doc.arena.child_index(cs[2]), 0);
    // Clearing root must only touch root's live slice — cs[2]'s link into
    // `other` and its child_index must remain intact.
    doc.clear_children(root).unwrap();
    assert!(kids(&doc, root).is_empty());
    assert_eq!(kids(&doc, other), vec![cs[2]]);
    assert_eq!(doc.parent(cs[2]), Some(other));
    assert!(doc.is_connected(cs[2]));
    assert_links(&doc, other);
    assert_eq!(doc.arena.child_index(cs[2]), 0);
    // Append after reattach maintains other's index.
    let extra = doc.create_element("b");
    doc.append_child(other, extra).unwrap();
    assert_eq!(doc.arena.child_index(cs[2]), 0);
    assert_eq!(doc.arena.child_index(extra), 1);
    assert_links(&doc, other);
    detach_clean(&doc, cs[3]);
    detach_clean(&doc, cs[4]);
    // Clearing again / clearing fresh empty parent is a no-op.
    doc.clear_children(root).unwrap();
    doc.clear_children(root).unwrap();
    assert_eq!(doc.arena.element_count(root), 0);
    assert_eq!(doc.arena.element_base(root), 0);
}

#[test]
fn w575a_replace_children_dedupe_moves_order() {
    let mut doc = base_doc();
    let root = doc.get_element_by_id("root").unwrap();
    let other = doc.get_element_by_id("other").unwrap();
    let third = doc.get_element_by_id("third").unwrap();
    // Inflate the arena so arena-sized per-call allocations are easy to spot
    // (and ensure dedupe doesn't depend on arena slot bounds).
    let _junk: Vec<NodeId> = (0..2000).map(|_| doc.create_element("x")).collect();
    let mk = |d: &mut Document, p: NodeId, tag: &str, n: usize| -> Vec<NodeId> {
        let mut v = Vec::new();
        for _ in 0..n {
            let e = d.create_element(tag);
            d.append_child(p, e).unwrap();
            v.push(e);
        }
        v
    };
    let old = mk(&mut doc, root, "span", 4); // o1..o4
    let pre = mk(&mut doc, other, "b", 5); // p1..p5
    let q = mk(&mut doc, third, "i", 2); // q1,q2
    let d1 = doc.create_element("u");
    let d2 = doc.create_element("u");

    doc.mutation_observers.push(MutationObserver::new(root, obs_init()));
    doc.mutation_observers.push(MutationObserver::new(other, obs_init()));
    doc.mutation_observers.push(MutationObserver::new(third, obs_init()));

    // Duplicates keep the LAST occurrence:
    // positions: 0 p2, 1 d1, 2 p1, 3 p2, 4 q1, 5 o2, 6 d1, 7 p3, 8 o1,
    //            9 q1, 10 p4, 11 o3, 12 d2, 13 q2
    // -> kept order: p1, p2, o2, d1, p3, o1, q1, p4, o3, d2, q2
    let wanted = [
        pre[1], d1, pre[0], pre[1], q[0], old[1], d1, pre[2], old[0], q[0], pre[3], old[2], d2, q[1],
    ];
    doc.replace_children(root, &wanted).unwrap();
    let expected = vec![pre[0], pre[1], old[1], d1, pre[2], old[0], q[0], pre[3], old[2], d2, q[1]];
    assert_eq!(kids(&doc, root), expected);
    assert_links(&doc, root);
    for &n in &expected {
        assert_eq!(doc.parent(n), Some(root));
        assert!(doc.is_connected(n));
    }
    // old[3] (o4) dropped, detached clean.
    detach_clean(&doc, old[3]);
    // Leftover pre[4] stays under `other`; `third` is empty.
    assert_eq!(kids(&doc, other), vec![pre[4]]);
    assert_links(&doc, other);
    assert!(kids(&doc, third).is_empty());

    // Observer order: root clears 4 old removals, then additions for each of
    // the 11 appended nodes; old parent sees 4 removals in wanted order; third
    // sees 2 removals in wanted order (q1 then q2).
    let root_recs: &[MutationRecord] = &doc.mutation_observers[0].records;
    assert_eq!(root_recs.len(), 4 + expected.len());
    for (i, r) in root_recs[..4].iter().enumerate() {
        assert!(matches!(r.mutation_type, MutationType::ChildList));
        assert_eq!(r.target, root);
        assert_eq!(r.removed_nodes.as_slice(), &[old[i]]);
        assert_eq!(r.previous_sibling, None);
        assert_eq!(r.next_sibling, old.get(i + 1).copied());
    }
    for (i, r) in root_recs[4..].iter().enumerate() {
        assert_eq!(r.added_nodes.as_slice(), &[expected[i]]);
        assert_eq!(r.previous_sibling, if i == 0 { None } else { Some(expected[i - 1]) });
        assert_eq!(r.next_sibling, None);
    }
    let other_recs: &[MutationRecord] = &doc.mutation_observers[1].records;
    assert_eq!(other_recs.len(), 4);
    for (i, r) in other_recs.iter().enumerate() {
        assert_eq!(r.target, other);
        assert_eq!(r.removed_nodes.as_slice(), &[pre[i]]);
    }
    let third_recs: &[MutationRecord] = &doc.mutation_observers[2].records;
    assert_eq!(third_recs.len(), 2);
    assert_eq!(third_recs[0].removed_nodes.as_slice(), &[q[0]]);
    assert_eq!(third_recs[1].removed_nodes.as_slice(), &[q[1]]);
}

#[test]
fn w575a_replace_children_atomic_and_dupes() {
    let mut doc = base_doc();
    let root = doc.get_element_by_id("root").unwrap();
    let other = doc.get_element_by_id("other").unwrap();
    let keep = doc.create_element("em");
    let a = doc.create_element("a");
    let child_of_a = doc.create_element("span");
    doc.append_child(root, keep).unwrap();
    doc.append_child(a, child_of_a).unwrap();
    doc.append_child(other, a).unwrap();

    // Validation failure (ancestor of parent included last) leaves tree,
    // parent links and mutation epoch completely untouched.
    let epoch0 = doc.mutation_epoch();
    let html = doc.document_element().unwrap();
    assert!(doc.replace_children(root, &[keep, a, html]).is_err());
    assert!(doc.replace_children(root, &[keep, root]).is_err());
    assert!(doc.replace_children(root, &[NodeId(999_999)]).is_err());
    assert!(doc.replace_children(NodeId(999_999), &[keep]).is_err());
    assert_eq!(kids(&doc, root), vec![keep]);
    assert_eq!(kids(&doc, other), vec![a]);
    assert_eq!(kids(&doc, a), vec![child_of_a]);
    assert_eq!(doc.mutation_epoch(), epoch0);
    assert_eq!(doc.parent(keep), Some(root));

    // Ancestor + its descendant in the same replacement list is allowed and
    // leaves the descendant re-parented under root in list order.
    doc.replace_children(root, &[a, child_of_a, a]).unwrap();
    assert_eq!(kids(&doc, root), vec![child_of_a, a]);
    assert!(kids(&doc, a).is_empty());
    assert_links(&doc, root);
    assert_links(&doc, a);
    detach_clean(&doc, keep);

    // All-duplicate list collapses to one node; empty list detaches all.
    doc.replace_children(root, &[a, a, a, a]).unwrap();
    assert_eq!(kids(&doc, root), vec![a]);
    assert_links(&doc, root);
    detach_clean(&doc, child_of_a);
    doc.replace_children(root, &[]).unwrap();
    assert!(kids(&doc, root).is_empty());
    detach_clean(&doc, a);
    assert_eq!(doc.arena.element_count(root), 0);
}

#[test]
fn w575a_bulk_remove_order_and_observers() {
    // Front removal loop (dom-side of replaceChildren's removeChild loop):
    // O(k) head pops, exact per-child observer order.
    let mut doc = base_doc();
    let root = doc.get_element_by_id("root").unwrap();
    let mut ks = Vec::new();
    for i in 0..200 {
        let n = if i % 2 == 0 {
            doc.create_element("span")
        } else {
            doc.create_text(&format!("t{i}"))
        };
        doc.append_child(root, n).unwrap();
        ks.push(n);
    }
    doc.mutation_observers.push(MutationObserver::new(root, obs_init()));
    for &k in &ks {
        doc.remove_child(root, k).unwrap();
    }
    assert!(kids(&doc, root).is_empty());
    assert_eq!(doc.arena.element_count(root), 0);
    assert_eq!(doc.arena.element_base(root), 0);
    for &k in &ks {
        detach_clean(&doc, k);
    }
    let recs: &[MutationRecord] = &doc.mutation_observers[0].records;
    assert_eq!(recs.len(), ks.len());
    for (i, r) in recs.iter().enumerate() {
        assert!(matches!(r.mutation_type, MutationType::ChildList));
        assert_eq!(r.target, root);
        assert_eq!(r.removed_nodes.as_slice(), &[ks[i]]);
        assert_eq!(r.previous_sibling, None);
        assert_eq!(r.next_sibling, ks.get(i + 1).copied());
    }

    // Tail removal loop: prev/next sibling records are the live neighbours.
    let mut d2 = base_doc();
    let r2 = d2.get_element_by_id("root").unwrap();
    let k2: Vec<NodeId> = (0..64).map(|_| d2.create_element("b")).collect();
    for &k in &k2 {
        d2.append_child(r2, k).unwrap();
    }
    d2.mutation_observers.push(MutationObserver::new(r2, obs_init()));
    for &k in k2.iter().rev() {
        d2.remove_child(r2, k).unwrap();
    }
    assert!(kids(&d2, r2).is_empty());
    let recs2: &[MutationRecord] = &d2.mutation_observers[0].records;
    assert_eq!(recs2.len(), k2.len());
    for (j, r) in recs2.iter().enumerate() {
        let idx = k2.len() - 1 - j;
        assert_eq!(r.removed_nodes.as_slice(), &[k2[idx]]);
        assert_eq!(r.next_sibling, None);
        assert_eq!(r.previous_sibling, if idx == 0 { None } else { Some(k2[idx - 1]) });
    }

    // clear_children after a partial head-pop sequence matches sequential
    // removal records and leaves all links clean.
    let mut a = base_doc();
    let mut b = base_doc();
    let ra = a.get_element_by_id("root").unwrap();
    let rb = b.get_element_by_id("root").unwrap();
    let ka: Vec<NodeId> = (0..120).map(|_| a.create_element("p")).collect();
    let kb: Vec<NodeId> = (0..120).map(|_| b.create_element("p")).collect();
    for i in 0..120 {
        a.append_child(ra, ka[i]).unwrap();
        b.append_child(rb, kb[i]).unwrap();
    }
    a.mutation_observers.push(MutationObserver::new(ra, obs_init()));
    b.mutation_observers.push(MutationObserver::new(rb, obs_init()));
    for i in 0..37 {
        a.remove_child(ra, ka[i]).unwrap();
        b.remove_child(rb, kb[i]).unwrap();
    }
    a.clear_children(ra).unwrap();
    for i in 37..120 {
        b.remove_child(rb, kb[i]).unwrap();
    }
    assert!(kids(&a, ra).is_empty());
    assert!(kids(&b, rb).is_empty());
    let ar: &[MutationRecord] = &a.mutation_observers[0].records;
    let br: &[MutationRecord] = &b.mutation_observers[0].records;
    assert_eq!(ar.len(), 120);
    assert_eq!(ar.len(), br.len());
    for i in 0..120 {
        assert_eq!(ar[i].removed_nodes.as_slice(), &[ka[i]]);
        assert_eq!(ar[i].removed_nodes, br[i].removed_nodes);
        assert_eq!(ar[i].previous_sibling, br[i].previous_sibling);
    }
    for &k in &ka {
        detach_clean(&a, k);
    }
    assert_links(&a, ra);
}
