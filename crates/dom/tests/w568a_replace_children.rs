//! KYVELIX-W568A — bulk replaceChildren / clearChildren / O(1) head removal.

use dom::host_adapter::{DomHostAdapter, DomStatus};
use dom::mutation::{MutationObserverInit, MutationRecord, MutationType};
use dom::node::{NodeFlags, NodeId};
use dom::script_dom::ScriptDom;
use dom::{parse_html, Document};

fn base_doc() -> Document {
    parse_html("<!doctype html><html><body><div id='root'></div><div id='other'></div></body></html>")
}

fn child_summary(doc: &Document, parent: NodeId) -> Vec<NodeId> {
    doc.children(parent).unwrap_or(&[]).to_vec()
}

fn assert_child_links(doc: &Document, parent: NodeId) {
    let kids = child_summary(doc, parent);
    let mut elem_ord = 0u32;
    for (i, &c) in kids.iter().enumerate() {
        assert_eq!(doc.parent(c), Some(parent), "parent of child {i}");
        assert_eq!(doc.arena.child_index(c), i as u32, "child_index {i}");
        let prev = if i == 0 { None } else { Some(kids[i - 1]) };
        let next = kids.get(i + 1).copied();
        assert_eq!(doc.prev_sibling(c), prev, "prev of child {i}");
        assert_eq!(doc.next_sibling(c), next, "next of child {i}");
        let is_elem = doc.node(c).map(|n| n.is_element()).unwrap_or(false);
        if is_elem {
            elem_ord += 1;
            assert_eq!(doc.arena.element_index(c), elem_ord, "element_index {i}");
            assert_eq!(doc.arena.child_index(c), i as u32);
        } else {
            assert_eq!(doc.arena.element_index(c), 0, "non-element ordinal {i}");
        }
    }
    assert_eq!(doc.arena.element_count(parent), elem_ord, "element_count");
    assert_eq!(doc.arena.child_count(parent), Some(kids.len()));
}

fn is_detached_clean(doc: &Document, n: NodeId) {
    assert_eq!(doc.parent(n), None);
    assert_eq!(doc.prev_sibling(n), None);
    assert_eq!(doc.next_sibling(n), None);
    assert_eq!(doc.arena.child_index(n), 0);
    assert_eq!(doc.arena.element_index(n), 0);
    assert!(!doc.arena.flags(n).contains(NodeFlags::CONNECTED));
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

type RecSummary = (&'static str, NodeId, Vec<NodeId>, Vec<NodeId>, Option<NodeId>, Option<NodeId>);

fn summarize(doc: &Document, obs_idx: usize) -> Vec<RecSummary> {
    doc.mutation_observers[obs_idx]
        .records
        .iter()
        .map(|r: &MutationRecord| {
            let kind = match r.mutation_type {
                MutationType::ChildList => "child",
                MutationType::Attributes => "attr",
                MutationType::CharacterData => "char",
                MutationType::Subtree => "subtree",
            };
            (
                kind,
                r.target,
                r.added_nodes.iter().copied().collect(),
                r.removed_nodes.iter().copied().collect(),
                r.previous_sibling,
                r.next_sibling,
            )
        })
        .collect()
}

#[test]
fn w568a_replace_children_many_detached_and_preinserted() {
    let mut doc = base_doc();
    let root = doc.get_element_by_id("root").unwrap();
    let other = doc.get_element_by_id("other").unwrap();
    let mut old = Vec::new();
    for i in 0..1500 {
        let e = if i % 3 == 0 {
            let t = doc.create_text(&format!("t{i}"));
            doc.append_child(root, t).unwrap();
            t
        } else {
            let e = doc.create_element("span");
            doc.set_attribute(e, "data-i", &i.to_string());
            doc.append_child(root, e).unwrap();
            e
        };
        old.push(e);
    }
    assert_child_links(&doc, root);

    // Pre-inserted nodes currently owned by `other`.
    let mut pre = Vec::new();
    for i in 0..200 {
        let e = doc.create_element("b");
        doc.set_attribute(e, "data-p", &i.to_string());
        doc.append_child(other, e).unwrap();
        pre.push(e);
    }
    // Detached nodes plus one text node.
    let mut detached = Vec::new();
    for i in 0..300 {
        let e = doc.create_element("i");
        doc.set_attribute(e, "data-d", &i.to_string());
        detached.push(e);
    }
    let text = doc.create_text("tail");

    let mut wanted: Vec<NodeId> = Vec::new();
    wanted.extend_from_slice(&pre[..50]);
    wanted.extend_from_slice(&detached[..100]);
    wanted.push(text);
    wanted.extend_from_slice(&pre[150..]);
    wanted.extend_from_slice(&detached[200..]);

    let epoch_before = doc.mutation_epoch();
    doc.replace_children(root, &wanted).unwrap();
    assert!(doc.mutation_epoch() != epoch_before);

    assert_eq!(child_summary(&doc, root), wanted);
    assert_child_links(&doc, root);
    for &k in &old {
        is_detached_clean(&doc, k);
    }
    for (i, &k) in wanted.iter().enumerate() {
        assert_eq!(doc.parent(k), Some(root), "wanted {i} parent");
        assert!(doc.is_connected(k), "wanted {i} connected");
    }
    // The remaining pre-inserted nodes stay under `other`, with intact links.
    let left: Vec<NodeId> = pre[50..150].to_vec();
    assert_eq!(child_summary(&doc, other), left);
    assert_child_links(&doc, other);
    assert_eq!(doc.arena.element_count(root), wanted.iter().filter(|&&n| doc.node(n).unwrap().is_element()).count() as u32);
}

#[test]
fn w568a_replace_children_observer_records_match_sequential() {
    let mut a = base_doc();
    let mut b = base_doc();
    let ra = a.get_element_by_id("root").unwrap();
    let rb = b.get_element_by_id("root").unwrap();
    let oa = a.get_element_by_id("other").unwrap();
    let ob = b.get_element_by_id("other").unwrap();

    let mut old_a = Vec::new();
    let mut old_b = Vec::new();
    let mut pre_a = Vec::new();
    let mut pre_b = Vec::new();
    for _ in 0..8 {
        let x = a.create_element("span");
        a.append_child(ra, x).unwrap();
        old_a.push(x);
        let y = b.create_element("span");
        b.append_child(rb, y).unwrap();
        old_b.push(y);
    }
    for _ in 0..5 {
        let x = a.create_element("b");
        a.append_child(oa, x).unwrap();
        pre_a.push(x);
        let y = b.create_element("b");
        b.append_child(ob, y).unwrap();
        pre_b.push(y);
    }
    let det_a: Vec<NodeId> = (0..4).map(|_| a.create_element("i")).collect();
    let det_b: Vec<NodeId> = (0..4).map(|_| b.create_element("i")).collect();
    let mut added_a = Vec::new();
    let mut added_b = Vec::new();
    for i in 0..4 {
        added_a.push(pre_a[i]);
        added_b.push(pre_b[i]);
        added_a.push(det_a[i]);
        added_b.push(det_b[i]);
    }
    a.mutation_observers.push(dom::mutation::MutationObserver::new(ra, obs_init()));
    a.mutation_observers.push(dom::mutation::MutationObserver::new(oa, obs_init()));
    b.mutation_observers.push(dom::mutation::MutationObserver::new(rb, obs_init()));
    b.mutation_observers.push(dom::mutation::MutationObserver::new(ob, obs_init()));
    a.replace_children(ra, &added_a).unwrap();
    // Sequential baseline: remove existing in order, then move+append each.
    for k in old_b {
        b.remove_child(rb, k).unwrap();
    }
    for k in &added_b {
        if let Some(p) = b.parent(*k) {
            b.remove_child(p, *k).unwrap();
        }
        b.append_child(rb, *k).unwrap();
    }

    assert_eq!(child_summary(&a, ra), child_summary(&b, rb));
    assert_eq!(summarize(&a, 0), summarize(&b, 0), "root records");
    assert_eq!(summarize(&a, 1), summarize(&b, 1), "old-parent records");
    let recs = &a.mutation_observers[0].records;
    // 8 existing removals, then for each of 8 distinct appended nodes a
    // record; 16 total.
    assert_eq!(recs.len(), 16);
    assert!(matches!(recs[0].mutation_type, MutationType::ChildList));
    assert_eq!(recs[0].removed_nodes.as_slice(), &[old_a[0]]);
    assert_eq!(recs[0].previous_sibling, None);
    assert_eq!(recs[0].next_sibling, Some(old_a[1]));
    assert_eq!(recs[7].next_sibling, None);
    for r in &recs[8..] {
        assert_eq!(r.removed_nodes.len(), 0);
        assert_eq!(r.added_nodes.len(), 1);
    }
    // Old parent saw 4 removals of the pre-inserted children.
    let orecs = &a.mutation_observers[1].records;
    assert_eq!(orecs.len(), 4);
    for (i, r) in orecs.iter().enumerate() {
        assert_eq!(r.target, oa);
        assert_eq!(r.removed_nodes.as_slice(), &[pre_a[i]]);
        assert_eq!(r.previous_sibling, None);
        assert_eq!(r.next_sibling, pre_a.get(i + 1).copied());
    }
}

#[test]
fn w568a_replace_children_dedup_detached_and_validation() {
    let mut doc = base_doc();
    let root = doc.get_element_by_id("root").unwrap();
    let k1 = doc.create_element("span");
    let k2 = doc.create_element("span");
    doc.append_child(root, k1).unwrap();
    doc.append_child(root, k2).unwrap();
    let a = doc.create_element("a");
    let b = doc.create_element("b");
    let c = doc.create_element("c");

    // Duplicate keeps last occurrence; pre-existing child can stay.
    doc.replace_children(root, &[a, b, a, k1]).unwrap();
    assert_eq!(child_summary(&doc, root), vec![b, a, k1]);
    assert_child_links(&doc, root);
    is_detached_clean(&doc, k2);

    // Detached nodes adopted, empty replace detaches all.
    doc.replace_children(root, &[c]).unwrap();
    assert_eq!(child_summary(&doc, root), vec![c]);
    is_detached_clean(&doc, a);
    is_detached_clean(&doc, b);
    is_detached_clean(&doc, k1);
    doc.replace_children(root, &[]).unwrap();
    assert!(child_summary(&doc, root).is_empty());
    is_detached_clean(&doc, c);
    assert_eq!(doc.arena.element_count(root), 0);
    assert_eq!(doc.arena.element_base(root), 0);

    // Validation failures leave the tree + epoch untouched.
    let keep = doc.create_element("em");
    doc.append_child(root, keep).unwrap();
    let epoch = doc.mutation_epoch();
    assert!(doc.replace_children(root, &[root]).is_err());
    assert!(doc.replace_children(root, &[doc.document_element().unwrap()]).is_err());
    assert!(doc.replace_children(root, &[keep, root]).is_err());
    assert!(doc.replace_children(NodeId(999_999), &[a]).is_err());
    assert!(doc.replace_children(root, &[NodeId(999_999)]).is_err());
    assert_eq!(child_summary(&doc, root), vec![keep]);
    assert_eq!(doc.mutation_epoch(), epoch);
    assert_eq!(doc.parent(keep), Some(root));
}

#[test]
fn w568a_head_remove_invariants_many() {
    let mut doc = base_doc();
    let root = doc.get_element_by_id("root").unwrap();
    let mut elems = Vec::new();
    let mut texts = Vec::new();
    for i in 0..400 {
        let t = doc.create_text(&format!("t{i}"));
        doc.append_child(root, t).unwrap();
        texts.push(t);
        let e = doc.create_element("span");
        doc.append_child(root, e).unwrap();
        elems.push(e);
    }
    assert_child_links(&doc, root);
    // Remove first 700 children one-by-one (mostly via the O(1) head path).
    let all: Vec<NodeId> = child_summary(&doc, root);
    for (i, &k) in all[..700].iter().enumerate() {
        doc.remove_child(root, k).unwrap();
        if i % 37 == 0 || i + 1 == 700 {
            assert_child_links(&doc, root);
        }
    }
    assert_child_links(&doc, root);
    // Append + insert_before after head pops keep absolute ordinals right.
    let tail = doc.create_element("span");
    doc.append_child(root, tail).unwrap();
    assert_child_links(&doc, root);
    let mid = doc.create_element("span");
    let refc = child_summary(&doc, root)[3];
    doc.insert_before(root, mid, Some(refc)).unwrap();
    assert_child_links(&doc, root);
    let victim = child_summary(&doc, root)[5];
    doc.remove_child(root, victim).unwrap();
    assert_child_links(&doc, root);
    assert_eq!(doc.arena.element_index(tail), doc.arena.element_count(root));
    // Repeated head-pop + append keeps the dead-prefix backing list bounded.
    let p = root.0 as usize;
    let count_before = doc.children(root).unwrap().len();
    for _ in 0..300 {
        let first = child_summary(&doc, root)[0];
        doc.remove_child(root, first).unwrap();
        let n = doc.create_element("span");
        doc.append_child(root, n).unwrap();
    }
    assert_child_links(&doc, root);
    assert_eq!(doc.children(root).unwrap().len(), count_before);
    assert!(
        doc.arena.children_array[p].len() <= count_before * 2 + 8,
        "dead prefix compacts (len {} vs live {})",
        doc.arena.children_array[p].len(),
        count_before
    );
}

#[test]
fn w568a_clear_children_journal_host_and_script_replace() {
    let mut doc = base_doc();
    let root = doc.get_element_by_id("root").unwrap();
    let mut was = Vec::new();
    for _ in 0..120 {
        let e = doc.create_element("p");
        doc.append_child(root, e).unwrap();
        was.push(e);
    }
    let mut sd = ScriptDom::new(doc);
    let rh = sd.get_element_by_id("root").unwrap();
    let obs = sd.observe_mutations(rh, obs_init()).unwrap();
    let seq = sd.clear_children(rh).unwrap();
    assert!(seq > 0);
    assert_eq!(sd.journal_pending_len(), 1, "single ClearChildren journal op");
    let stats = sd.drain().unwrap();
    assert!(stats.is_clean());
    assert_eq!(stats.applied, 1);
    assert!(sd.children(rh).is_empty());
    let recs = sd.take_mutation_records(obs);
    assert_eq!(recs.len(), 120, "per-child records preserved");
    for (i, r) in recs.iter().enumerate() {
        assert_eq!(r.removed_nodes.as_slice(), &[was[i]]);
        assert_eq!(r.previous_sibling, None);
        assert_eq!(r.next_sibling, was.get(i + 1).copied());
    }

    // Host opcode 54 (ClearChildren) via wire dispatch.
    let mut doc2 = base_doc();
    let r2 = doc2.get_element_by_id("root").unwrap();
    for _ in 0..10 {
        let e = doc2.create_element("p");
        doc2.append_child(r2, e).unwrap();
    }
    let a = DomHostAdapter::new(doc2);
    let h = a
        .with_document_mut(|d| d.ensure_wrapper_handle(r2))
        .unwrap()
        .unwrap();
    let mut payload = Vec::new();
    // put_handle wire form: slot+1 uvarint, generation uvarint
    let put_uv = |out: &mut Vec<u8>, mut v: u64| {
        while v >= 0x80 {
            out.push((v as u8) | 0x80);
            v >>= 7;
        }
        out.push(v as u8);
    };
    put_uv(&mut payload, h.slot() as u64 + 1);
    put_uv(&mut payload, h.generation() as u64);
    let mut out = Vec::new();
    assert_eq!(a.dispatch_code(54, &payload, &mut out), DomStatus::Ok);
    assert_eq!(a.dispatch(dom::host_adapter::DomOp::Drain, &[], &mut out), DomStatus::Ok);
    a.with_document(|d| {
        assert!(d.children(r2).unwrap_or(&[]).is_empty());
        assert_eq!(d.arena.element_count(r2), 0);
    });
    assert_eq!(a.dispatch_code(54, &[], &mut out), DomStatus::InvalidPayload);

    // ScriptDom exclusive bulk replace_children.
    let mut doc3 = base_doc();
    let r3 = doc3.get_element_by_id("root").unwrap();
    let old = doc3.create_element("span");
    doc3.append_child(r3, old).unwrap();
    let mut sd3 = ScriptDom::new(doc3);
    let rh3 = sd3.get_element_by_id("root").unwrap();
    let h1 = sd3.create_element("b").unwrap();
    let h2 = sd3.create_element("i").unwrap();
    sd3.replace_children(rh3, &[h1, h2]).unwrap();
    assert_eq!(sd3.children(rh3), vec![h1, h2]);
    {
        let doc = sd3.try_document_mut().unwrap();
        let r3n = doc.resolve_wrapper_handle(rh3).unwrap();
        assert_eq!(doc.children(r3n).unwrap().len(), 2);
        assert_eq!(doc.parent(old), None);
    }
}
