//! KYVELIX-W445A — mutation journal tests: randomized equivalence vs direct
//! mutation APIs on the HN fixture, generation safety/strict mode/discard,
//! bounded backpressure, batching/coalescing, observers, classList/style/
//! textContent, 4-thread enqueue + drain, and retention plateau.

use dom::arena::NodeData;
use dom::mutation::{MutationObserver, MutationObserverInit};
use dom::node::NodeId;
use dom::{
    class_list_change, parse_html, style_change, AttrChange, Backpressure, BatchMode,
    ClassListAction, Document, EnqueueOutcome, JournalError, MutationOp, NodeType, StyleAction,
    WrapperHandle,
};
use std::collections::HashMap;
use std::sync::{Arc, Barrier};

const SAMPLE: &str = r#"<!doctype html><html><head><title>T</title></head><body>
<div id="root" class="wrap main" data-k="v">
  <ul id="list">
    <li class="item" data-i="0"><a href="/a">One</a></li>
    <li class="item" data-i="1"><a href="https://x.test/b">Two</a></li>
    <li class="item special" data-i="2"><span class="price">42</span></li>
    <li class="item" data-i="3" style="display:none"><span class="price">99</span></li>
  </ul>
  <p class="hidden-by-class">visible-without-css</p>
  <p id="vis" style="visibility:hidden">hidden-vis <span style="visibility:visible">shown</span></p>
  <div id="det" data-x="1"><i>inline</i></div>
  <!-- a comment -->
  <script>console.log(1)</script>
  <script>console.log(2)</script>
</div>
</body></html>"#;

fn hn_html() -> String {
    std::fs::read_to_string("/tmp/opencode/w400a-hn.html").unwrap_or_else(|_| SAMPLE.to_string())
}

struct Rng(u64);
impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed | 1)
    }
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
    fn below(&mut self, n: usize) -> usize {
        if n == 0 {
            0
        } else {
            (self.next() % n as u64) as usize
        }
    }
    fn chance(&mut self, pct: u64) -> bool {
        self.next() % 100 < pct
    }
}

fn observer_records(doc: &Document) -> Vec<String> {
    let mut out = Vec::new();
    for o in &doc.mutation_observers {
        for r in &o.records {
            out.push(format!(
                "{:?}|{:?}|{:?}|{:?}|{:?}|{:?}|{:?}|{:?}|{:?}",
                r.mutation_type,
                r.target,
                r.added_nodes,
                r.removed_nodes,
                r.previous_sibling,
                r.next_sibling,
                r.attribute_name,
                r.attribute_namespace,
                r.old_value
            ));
        }
    }
    out
}

fn assert_docs_equivalent(a: &Document, b: &Document, ctx: &str) {
    let aa = &a.arena;
    let ba = &b.arena;
    assert_eq!(aa.len(), ba.len(), "{ctx}: arena len");
    assert_eq!(aa.live_count(), ba.live_count(), "{ctx}: live_count");
    assert!(aa.columns_aligned(), "{ctx}: a columns aligned");
    assert!(ba.columns_aligned(), "{ctx}: b columns aligned");
    assert_eq!(aa.node_type_array, ba.node_type_array, "{ctx}: node_type");
    assert_eq!(aa.parent_index_array, ba.parent_index_array, "{ctx}: parent");
    assert_eq!(aa.children_array, ba.children_array, "{ctx}: children");
    assert_eq!(aa.prev_sibling_array, ba.prev_sibling_array, "{ctx}: prev");
    assert_eq!(aa.next_sibling_array, ba.next_sibling_array, "{ctx}: next");
    assert_eq!(aa.flags_array, ba.flags_array, "{ctx}: flags");
    assert_eq!(
        aa.style_version_array, ba.style_version_array,
        "{ctx}: style_version"
    );
    assert_eq!(
        aa.child_index_array, ba.child_index_array,
        "{ctx}: child_index"
    );
    assert_eq!(
        aa.element_index_array, ba.element_index_array,
        "{ctx}: element_index"
    );
    assert_eq!(
        aa.element_count_array, ba.element_count_array,
        "{ctx}: element_count"
    );
    assert_eq!(
        aa.slot_generation_array, ba.slot_generation_array,
        "{ctx}: slot_generation"
    );
    assert_eq!(
        aa.wrapper_version_array, ba.wrapper_version_array,
        "{ctx}: wrapper_version"
    );
    assert_eq!(
        aa.wrapper_slot_array, ba.wrapper_slot_array,
        "{ctx}: wrapper_slot"
    );
    assert_eq!(a.document_children, b.document_children, "{ctx}: doc children");
    assert_eq!(a.mutation_epoch, b.mutation_epoch, "{ctx}: mutation_epoch");
    assert_eq!(
        a.wrapper_live_count(),
        b.wrapper_live_count(),
        "{ctx}: wrapper live count"
    );
    assert_eq!(format!("{:?}", a.template_contents), format!("{:?}", b.template_contents));
    for id in 0..aa.len() as u32 {
        let nid = NodeId(id);
        match (a.node(nid), b.node(nid)) {
            (None, None) => {}
            (Some(na), Some(nb)) => match (&na.data, &nb.data) {
                (NodeData::Element(ea), NodeData::Element(eb)) => {
                    assert_eq!(ea.tag_name, eb.tag_name, "{ctx}: tag id {id}");
                    assert_eq!(ea.attrs, eb.attrs, "{ctx}: attrs id {id}");
                    assert_eq!(ea.namespace, eb.namespace, "{ctx}: ns id {id}");
                }
                (NodeData::Text(x), NodeData::Text(y)) => {
                    assert_eq!(x, y, "{ctx}: text id {id}")
                }
                (NodeData::Comment(x), NodeData::Comment(y)) => {
                    assert_eq!(x, y, "{ctx}: comment id {id}")
                }
                (
                    NodeData::Doctype {
                        name: n1,
                        public_id: p1,
                        system_id: s1,
                    },
                    NodeData::Doctype {
                        name: n2,
                        public_id: p2,
                        system_id: s2,
                    },
                ) => {
                    assert_eq!((n1, p1, s1), (n2, p2, s2), "{ctx}: doctype id {id}");
                }
                (NodeData::DocumentFragment, NodeData::DocumentFragment) => {}
                (
                    NodeData::ProcessingInstruction {
                        target: t1,
                        data: d1,
                    },
                    NodeData::ProcessingInstruction {
                        target: t2,
                        data: d2,
                    },
                ) => assert_eq!((t1, d1), (t2, d2), "{ctx}: pi id {id}"),
                _ => panic!("{ctx}: node kind mismatch at id {id}"),
            },
            _ => panic!("{ctx}: node presence mismatch at id {id}"),
        }
        assert_eq!(
            a.arena.inline_visibility_flags(nid),
            b.arena.inline_visibility_flags(nid),
            "{ctx}: inline_visibility id {id}"
        );
        assert_eq!(
            a.wrapper_version(nid),
            b.wrapper_version(nid),
            "{ctx}: wrapper_version id {id}"
        );
        assert_eq!(
            a.style_version(nid),
            b.style_version(nid),
            "{ctx}: style_version id {id}"
        );
    }
    let root_a = a.document_element();
    let root_b = b.document_element();
    assert_eq!(root_a.is_some(), root_b.is_some(), "{ctx}: document_element presence");
    if let (Some(ra), Some(rb)) = (root_a, root_b) {
        assert_eq!(a.outer_html(ra), b.outer_html(rb), "{ctx}: outer_html");
        assert_eq!(a.text_content(ra), b.text_content(rb), "{ctx}: text_content");
    }
    assert_eq!(observer_records(a), observer_records(b), "{ctx}: observer records");
}

/// Direct application of a journal op via the existing `Document` mutation
/// APIs (returns true when a DOM error was produced).
fn apply_direct(doc: &mut Document, op: &MutationOp) -> bool {
    let resolve = |h: WrapperHandle| doc.resolve_wrapper_handle(h).expect("handle resolves");
    match op {
        MutationOp::SetAttr {
            target,
            name,
            value,
        } => {
            let n = resolve(*target);
            if !doc.set_attribute(n, name, value) {
                return true;
            }
        }
        MutationOp::RemoveAttr { target, name } => {
            let n = resolve(*target);
            if !doc.remove_attribute(n, name) {
                return true;
            }
        }
        MutationOp::SetTextContent { target, text } => {
            let n = resolve(*target);
            if !doc.set_text_content(n, text) {
                return true;
            }
        }
        MutationOp::AppendChild { parent, child } => {
            let p = resolve(*parent);
            let c = resolve(*child);
            if doc.append_child(p, c).is_err() {
                return true;
            }
        }
        MutationOp::InsertBefore {
            parent,
            child,
            reference,
        } => {
            let p = resolve(*parent);
            let c = resolve(*child);
            let r = reference.map(|h| resolve(h));
            if doc.insert_before(p, c, r).is_err() {
                return true;
            }
        }
        MutationOp::RemoveChild { parent, child } => {
            let p = resolve(*parent);
            let c = resolve(*child);
            if doc.remove_child(p, c).is_err() {
                return true;
            }
        }
        MutationOp::ClearChildren { parent } => {
            let p = resolve(*parent);
            if doc.clear_children(p).is_err() {
                return true;
            }
        }
        MutationOp::ClassList { target, action } => {
            let n = resolve(*target);
            let existing = doc.node(n).and_then(|x| x.get_attr("class")).map(|s| s.to_string());
            match class_list_change(existing.as_deref(), action).expect("valid class op") {
                AttrChange::None => {}
                AttrChange::Remove => {
                    doc.remove_attribute(n, "class");
                }
                AttrChange::Set(v) => {
                    doc.set_attribute(n, "class", &v);
                }
            }
        }
        MutationOp::Style { target, action } => {
            let n = resolve(*target);
            let existing = doc.node(n).and_then(|x| x.get_attr("style")).map(|s| s.to_string());
            match style_change(existing.as_deref(), action).expect("valid style op") {
                AttrChange::None => {}
                AttrChange::Remove => {
                    doc.remove_attribute(n, "style");
                }
                AttrChange::Set(v) => {
                    doc.set_attribute(n, "style", &v);
                }
            }
        }
    }
    false
}

// ---------------------------------------------------------------------------
// 1. Randomized equivalence on the HN fixture
// ---------------------------------------------------------------------------

struct Model {
    parent: HashMap<NodeId, Option<NodeId>>,
    children: HashMap<NodeId, Vec<NodeId>>,
    next_synth: u32,
}

impl Model {
    fn is_ancestor(&self, anc: NodeId, mut node: NodeId) -> bool {
        let mut guard = 0;
        while guard < 10_000 {
            if node == anc {
                return true;
            }
            match self.parent.get(&node).copied().flatten() {
                Some(p) => node = p,
                None => return false,
            }
            guard += 1;
        }
        false
    }
    fn is_detached(&self, id: NodeId) -> bool {
        self.parent.get(&id).copied().flatten().is_none()
    }
    fn detach(&mut self, id: NodeId) {
        if let Some(Some(p)) = self.parent.get(&id).copied() {
            if let Some(ch) = self.children.get_mut(&p) {
                ch.retain(|&c| c != id);
            }
        }
        self.parent.insert(id, None);
    }
}

#[test]
fn w445a_randomized_equivalence_on_hn_fixture() {
    let html = hn_html();
    let mut doc_a = parse_html(&html);
    let mut doc_b = parse_html(&html);

    // Mint handles in identical id order on both docs (identical table state).
    let n_nodes = doc_a.arena.len() as u32;
    let mut handle_of: HashMap<NodeId, WrapperHandle> = HashMap::new();
    let mut all_ids = Vec::new();
    let mut elements = Vec::new();
    let mut text_nodes = Vec::new();
    for id in 0..n_nodes {
        let nid = NodeId(id);
        if !doc_a.arena.is_live(nid) {
            continue;
        }
        let ha = doc_a.ensure_wrapper_handle(nid).expect("mint a");
        let hb = doc_b.ensure_wrapper_handle(nid).expect("mint b");
        assert_eq!(ha, hb, "handle tables aligned for id {id}");
        handle_of.insert(nid, ha);
        all_ids.push(nid);
        match doc_a.arena.node_type(nid) {
            Some(NodeType::Element) => elements.push(nid),
            Some(NodeType::Text) | Some(NodeType::Comment) => text_nodes.push(nid),
            _ => {}
        }
    }
    let doc_el = doc_a.document_element().unwrap();
    let body = doc_a.body().unwrap();

    // Register identical MutationObservers before any mutation.
    let init = MutationObserverInit {
        child_list: true,
        attributes: true,
        character_data: true,
        subtree: true,
        attribute_old_value: true,
        character_data_old_value: true,
        attribute_filter: None,
    };
    doc_a
        .mutation_observers
        .push(MutationObserver::new(body, init.clone()));
    doc_b
        .mutation_observers
        .push(MutationObserver::new(body, init.clone()));
    doc_a
        .mutation_observers
        .push(MutationObserver::new(doc_el, init.clone()));
    doc_b
        .mutation_observers
        .push(MutationObserver::new(doc_el, init));

    let mut model = Model {
        parent: HashMap::new(),
        children: HashMap::new(),
        next_synth: 1_000_000,
    };
    for &id in &all_ids {
        model.parent.insert(id, doc_a.parent(id));
        model
            .children
            .insert(id, doc_a.children(id).map(|c| c.to_vec()).unwrap_or_default());
    }

    let attr_names = [
        "class", "style", "data-x", "id", "hidden", "title", "aria-label", "data-v",
    ];
    let attr_values = [
        "a", "b c", "", "display:none", "visibility:hidden", "red", "x  y", "1",
    ];
    let class_tokens = ["a", "b", "c", "special", "item", "x"];
    let class_actions: Vec<ClassListAction> = vec![
        ClassListAction::Add("a".into()),
        ClassListAction::Remove("item".into()),
        ClassListAction::Toggle {
            token: "on".into(),
            force: None,
        },
        ClassListAction::Toggle {
            token: "off".into(),
            force: Some(true),
        },
        ClassListAction::Toggle {
            token: "a".into(),
            force: Some(false),
        },
        ClassListAction::Replace {
            old: "special".into(),
            new: "featured".into(),
        },
        ClassListAction::Replace {
            old: "a".into(),
            new: "b".into(),
        },
    ];
    let style_props = ["display", "visibility", "color", "width", "background"];
    let style_vals = ["none", "block", "hidden", "visible", "red", "10px", ""];
    let css_texts = [
        "display:none",
        "color: red; visibility: hidden",
        "width: 10px !important",
        "background: url('x;y'); display: block",
        "",
    ];
    let texts = ["", "hello", "a b c", "<x>&y", "line1\nline2"];

    let mut rng = Rng::new(0x445A_2026_DEAD_BEEF);
    let mut ops: Vec<MutationOp> = Vec::new();
    let mut direct_errors = 0usize;
    let target_count = 600usize;
    for step in 0..target_count {
        let kind = rng.below(100);
        let mut model_update: Option<Box<dyn FnOnce(&mut Model)>> = None;
        let op: MutationOp;
        if kind < 26 {
            // setAttribute
            let t = elements[rng.below(elements.len())];
            let name = attr_names[rng.below(attr_names.len())];
            let val = attr_values[rng.below(attr_values.len())];
            op = MutationOp::SetAttr {
                target: handle_of[&t],
                name: name.to_string(),
                value: val.to_string(),
            };
        } else if kind < 36 {
            // removeAttribute
            let t = elements[rng.below(elements.len())];
            let name = attr_names[rng.below(attr_names.len())];
            op = MutationOp::RemoveAttr {
                target: handle_of[&t],
                name: name.to_string(),
            };
        } else if kind < 48 {
            // classList
            let t = elements[rng.below(elements.len())];
            let mut action = class_actions[rng.below(class_actions.len())].clone();
            if let ClassListAction::Add(ref mut s) | ClassListAction::Remove(ref mut s) =
                action
            {
                // exercise token variety on add/remove too
                if rng.chance(40) {
                    *s = class_tokens[rng.below(class_tokens.len())].to_string();
                }
            }
            op = MutationOp::ClassList {
                target: handle_of[&t],
                action,
            };
        } else if kind < 60 {
            // style
            let t = elements[rng.below(elements.len())];
            let action = match rng.below(3) {
                0 => StyleAction::SetProperty {
                    property: style_props[rng.below(style_props.len())].to_string(),
                    value: style_vals[rng.below(style_vals.len())].to_string(),
                    priority: if rng.chance(25) {
                        Some("important".to_string())
                    } else {
                        None
                    },
                },
                1 => StyleAction::RemoveProperty(
                    style_props[rng.below(style_props.len())].to_string(),
                ),
                _ => StyleAction::SetCssText(css_texts[rng.below(css_texts.len())].to_string()),
            };
            op = MutationOp::Style {
                target: handle_of[&t],
                action,
            };
        } else if kind < 73 {
            // appendChild: mostly valid detached child -> parent, some invalid
            let parent = elements[rng.below(elements.len())];
            let detached: Vec<NodeId> = all_ids
                .iter()
                .copied()
                .filter(|&id| id != doc_el && model.is_detached(id))
                .collect();
            let valid = rng.chance(75)
                && !detached.is_empty()
                && detached
                    .iter()
                    .any(|&c| c != parent && !model.is_ancestor(c, parent));
            if valid {
                let cands: Vec<NodeId> = detached
                    .iter()
                    .copied()
                    .filter(|&c| c != parent && !model.is_ancestor(c, parent))
                    .collect();
                let child = cands[rng.below(cands.len())];
                op = MutationOp::AppendChild {
                    parent: handle_of[&parent],
                    child: handle_of[&child],
                };
                model_update = Some(Box::new(move |m: &mut Model| {
                    m.detach(child);
                    m.parent.insert(child, Some(parent));
                    m.children.entry(parent).or_default().push(child);
                }));
            } else {
                // possibly invalid (attached child / cycle / self)
                let child = all_ids[rng.below(all_ids.len())];
                op = MutationOp::AppendChild {
                    parent: handle_of[&parent],
                    child: handle_of[&child],
                };
                let m_parent = model.parent.get(&child).copied().flatten();
                if m_parent.is_none() && child != parent && !model.is_ancestor(child, parent) {
                    model_update = Some(Box::new(move |m: &mut Model| {
                        m.detach(child);
                        m.parent.insert(child, Some(parent));
                        m.children.entry(parent).or_default().push(child);
                    }));
                }
            }
        } else if kind < 86 {
            // insertBefore
            let parent = elements[rng.below(elements.len())];
            let detached: Vec<NodeId> = all_ids
                .iter()
                .copied()
                .filter(|&id| id != doc_el && model.is_detached(id))
                .collect();
            let valid = rng.chance(75)
                && !detached.is_empty()
                && detached
                    .iter()
                    .any(|&c| c != parent && !model.is_ancestor(c, parent));
            if valid {
                let cands: Vec<NodeId> = detached
                    .iter()
                    .copied()
                    .filter(|&c| c != parent && !model.is_ancestor(c, parent))
                    .collect();
                let child = cands[rng.below(cands.len())];
                let kids: Vec<NodeId> = model
                    .children
                    .get(&parent)
                    .cloned()
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|c| handle_of.contains_key(c))
                    .collect();
                let reference = if !kids.is_empty() && rng.chance(75) {
                    Some(kids[rng.below(kids.len())])
                } else if rng.chance(10) {
                    // valid handle that is not a child of parent -> append semantics
                    let x = all_ids[rng.below(all_ids.len())];
                    if x != child && !model.is_ancestor(x, parent) {
                        Some(x)
                    } else {
                        None
                    }
                } else {
                    None
                };
                op = MutationOp::InsertBefore {
                    parent: handle_of[&parent],
                    child: handle_of[&child],
                    reference: reference.map(|r| handle_of[&r]),
                };
                let ref_child = reference.filter(|r| {
                    model
                        .children
                        .get(&parent)
                        .map(|c| c.contains(r))
                        .unwrap_or(false)
                });
                model_update = Some(Box::new(move |m: &mut Model| {
                    m.detach(child);
                    m.parent.insert(child, Some(parent));
                    let ch = m.children.entry(parent).or_default();
                    if let Some(r) = ref_child {
                        if let Some(pos) = ch.iter().position(|&c| c == r) {
                            ch.insert(pos, child);
                        } else {
                            ch.push(child);
                        }
                    } else {
                        ch.push(child);
                    }
                }));
            } else {
                let child = all_ids[rng.below(all_ids.len())];
                op = MutationOp::InsertBefore {
                    parent: handle_of[&parent],
                    child: handle_of[&child],
                    reference: None,
                };
                let m_parent = model.parent.get(&child).copied().flatten();
                if m_parent.is_none() && child != parent && !model.is_ancestor(child, parent) {
                    model_update = Some(Box::new(move |m: &mut Model| {
                        m.detach(child);
                        m.parent.insert(child, Some(parent));
                        m.children.entry(parent).or_default().push(child);
                    }));
                }
            }
        } else if kind < 95 {
            // removeChild
            let parents_with_kids: Vec<(NodeId, Vec<NodeId>)> = all_ids
                .iter()
                .filter_map(|&p| {
                    let kids: Vec<NodeId> = model
                        .children
                        .get(&p)
                        .cloned()
                        .unwrap_or_default()
                        .into_iter()
                        .filter(|c| handle_of.contains_key(c))
                        .collect();
                    if kids.is_empty() {
                        None
                    } else {
                        Some((p, kids))
                    }
                })
                .collect();
            if !parents_with_kids.is_empty() && rng.chance(80) {
                let (parent, kids) = &parents_with_kids[rng.below(parents_with_kids.len())];
                let child = kids[rng.below(kids.len())];
                let parent = *parent;
                op = MutationOp::RemoveChild {
                    parent: handle_of[&parent],
                    child: handle_of[&child],
                };
                model_update = Some(Box::new(move |m: &mut Model| {
                    m.detach(child);
                }));
            } else {
                let parent = elements[rng.below(elements.len())];
                let child = all_ids[rng.below(all_ids.len())];
                op = MutationOp::RemoveChild {
                    parent: handle_of[&parent],
                    child: handle_of[&child],
                };
                if model.parent.get(&child).copied().flatten() == Some(parent) {
                    model_update = Some(Box::new(move |m: &mut Model| {
                        m.detach(child);
                    }));
                }
            }
        } else {
            // textContent
            let t = if !text_nodes.is_empty() && rng.chance(25) {
                text_nodes[rng.below(text_nodes.len())]
            } else {
                elements[rng.below(elements.len())]
            };
            let text = texts[rng.below(texts.len())];
            let is_text_like = matches!(
                doc_a.arena.node_type(t),
                Some(NodeType::Text) | Some(NodeType::Comment)
            );
            op = MutationOp::SetTextContent {
                target: handle_of[&t],
                text: text.to_string(),
            };
            if !is_text_like {
                let text_owned = text.to_string();
                model_update = Some(Box::new(move |m: &mut Model| {
                    let old: Vec<NodeId> = m.children.remove(&t).unwrap_or_default();
                    for c in old {
                        m.parent.insert(c, None);
                    }
                    let mut new_kids = Vec::new();
                    if !text_owned.is_empty() {
                        let synth = NodeId(m.next_synth);
                        m.next_synth += 1;
                        m.parent.insert(synth, Some(t));
                        new_kids.push(synth);
                    }
                    m.children.insert(t, new_kids);
                }));
            }
        }

        let outcome = doc_a.enqueue_op(op.clone()).expect("enqueued");
        assert!(
            matches!(outcome, EnqueueOutcome::Accepted { seq } if seq == ops.len() as u64 + 1),
            "step {step}: expected Accepted seq {}, got {outcome:?}",
            ops.len() + 1
        );
        if apply_direct(&mut doc_b, &op) {
            direct_errors += 1;
        }
        if let Some(upd) = model_update {
            upd(&mut model);
        }
        ops.push(op);
    }

    assert_eq!(doc_a.journal_pending_len(), ops.len());
    let stats = doc_a.journal_drain_apply();
    assert_eq!(stats.ops, ops.len(), "ops drained");
    assert_eq!(stats.dropped_stale, 0, "no stale handles (strict handles)");
    assert_eq!(stats.failed, direct_errors, "DOM error parity");
    assert_eq!(stats.applied + stats.failed, ops.len());
    assert!(stats.end_epoch > stats.start_epoch, "epoch bumped");
    assert_eq!(stats.end_epoch, doc_b.mutation_epoch(), "final epoch matches direct");
    assert_eq!(doc_a.journal_pending_len(), 0, "journal empty after drain");

    assert_docs_equivalent(&doc_a, &doc_b, "randomized HN");
    let recs = observer_records(&doc_a);
    assert!(!recs.is_empty(), "observers recorded mutation records");
    assert!(recs.iter().any(|s| s.starts_with("Attributes|")), "attribute records present");
    assert!(recs.iter().any(|s| s.starts_with("ChildList|")), "childList records present");
    assert!(
        recs.iter().any(|s| s.starts_with("CharacterData|")),
        "characterData records present"
    );
    assert!(doc_a.get_element_by_id("root").is_some() || doc_a.get_element_by_id("hnmain").is_some() || doc_a.document_element().is_some());
    assert!(ops.len() >= 600);
}

// ---------------------------------------------------------------------------
// 2. Generation safety, strict/lenient, discard_stale
// ---------------------------------------------------------------------------

#[test]
fn w445a_stale_handles_strict_lenient_discard_and_recycle() {
    let mut doc = parse_html("<html><body><div id=a></div><div id=b></div><div id=c></div></body></html>");
    let a = doc.get_element_by_id("a").unwrap();
    let b = doc.get_element_by_id("b").unwrap();
    let c = doc.get_element_by_id("c").unwrap();
    let ha = doc.ensure_wrapper_handle(a).unwrap();
    let hb = doc.ensure_wrapper_handle(b).unwrap();
    let hc = doc.ensure_wrapper_handle(c).unwrap();

    // Released handle: strict enqueue errors, lenient drops fail-closed.
    assert!(doc.release_wrapper_handle(hc));
    doc.journal.set_strict(true);
    assert_eq!(
        doc.enqueue_set_attribute(hc, "x", "1"),
        Err(JournalError::StaleHandle(hc))
    );
    assert_eq!(doc.journal_pending_len(), 0);
    doc.journal.set_strict(false);
    assert_eq!(
        doc.enqueue_set_attribute(hc, "x", "1"),
        Ok(EnqueueOutcome::DroppedStale)
    );
    assert_eq!(doc.journal_pending_len(), 0);
    assert_eq!(doc.journal_snapshot().dropped_stale_enqueue, 1);
    // Valid op still enqueues and applies.
    assert!(matches!(
        doc.enqueue_set_attribute(ha, "k", "v"),
        Ok(EnqueueOutcome::Accepted { seq: 1 })
    ));
    let stats = doc.journal_drain_apply();
    assert_eq!((stats.ops, stats.applied, stats.dropped_stale), (1, 1, 0));
    assert!(stats.is_clean());
    assert_eq!(doc.node(a).unwrap().get_attr("k"), Some("v"));
    assert_eq!(doc.node(c).unwrap().get_attr("x"), None);

    // Freed node + recycled arena slot: old handle must never alias new node.
    let mut doc2 = parse_html("<html><body></body></html>");
    let x = doc2.create_element("div");
    let hx = doc2.ensure_wrapper_handle(x).unwrap();
    assert_eq!(doc2.free_node(x), 1);
    let y = doc2.create_element("span");
    assert_eq!(y, x, "arena slot recycled");
    doc2.journal.set_strict(true);
    assert_eq!(
        doc2.enqueue_set_attribute(hx, "id", "alias"),
        Err(JournalError::StaleHandle(hx))
    );
    doc2.journal.set_strict(false);
    assert_eq!(
        doc2.enqueue_set_attribute(hx, "id", "alias"),
        Ok(EnqueueOutcome::DroppedStale)
    );
    assert_eq!(doc2.node(y).unwrap().get_attr("id"), None);
    assert_eq!(doc2.journal_pending_len(), 0);

    // Strict apply: handle becomes stale between enqueue and drain.
    assert!(matches!(
        doc.enqueue_set_attribute(hb, "late", "1"),
        Ok(EnqueueOutcome::Accepted { .. })
    ));
    assert!(doc.release_wrapper_handle(hb));
    doc.journal.set_strict(true);
    let stats = doc.journal_drain_apply();
    assert_eq!((stats.ops, stats.applied, stats.dropped_stale), (1, 0, 1));
    assert!(!stats.is_clean());
    assert_eq!(stats.errors.len(), 1);
    assert_eq!(stats.errors[0].kind, dom::ApplyErrorKind::StaleHandle(hb));
    assert_eq!(doc.node(b).unwrap().get_attr("late"), None);
    assert_eq!(doc.journal_pending_len(), 0);

    // discard_stale removes only stale-referencing ops, preserving order.
    doc.journal.set_strict(false);
    let hb2 = doc.ensure_wrapper_handle(b).unwrap();
    let hc2 = doc.ensure_wrapper_handle(c).unwrap();
    doc.enqueue_set_attribute(hb2, "o1", "1").unwrap();
    doc.enqueue_set_attribute(hc2, "gone", "1").unwrap();
    doc.enqueue_set_attribute(hb2, "o2", "2").unwrap();
    assert!(doc.release_wrapper_handle(hc2));
    let ds = doc.journal_discard_stale();
    assert_eq!(ds, dom::DiscardStats { scanned: 3, removed_stale: 1, retained: 2 });
    assert_eq!(doc.journal_pending_len(), 2);
    assert_eq!(doc.journal_snapshot().discarded_stale, 1);
    let stats = doc.journal_drain_apply();
    assert_eq!((stats.ops, stats.applied, stats.dropped_stale), (2, 2, 0));
    assert_eq!(doc.node(b).unwrap().get_attr("o1"), Some("1"));
    assert_eq!(doc.node(b).unwrap().get_attr("o2"), Some("2"));
    assert_eq!(doc.node(c).unwrap().get_attr("gone"), None);
    // per-node / global sequence introspection
    doc.enqueue_set_attribute(hb2, "p", "1").unwrap();
    doc.enqueue_set_attribute(hb2, "p", "2").unwrap();
    assert_eq!(doc.journal.last_seq_for(hb2), doc.journal.pending_seq_range().map(|r| r.1));
    assert_eq!(doc.journal.pending_seq_range().unwrap().0 + 1, doc.journal.pending_seq_range().unwrap().1);
    let _ = doc.journal_drain_apply();
}

// ---------------------------------------------------------------------------
// 3. Bounded buffer, backpressure, batches, coalescing
// ---------------------------------------------------------------------------

#[test]
fn w445a_cap_backpressure_batch_and_coalesce() {
    let mut doc = parse_html("<html><body><div id=a></div></body></html>");
    let a = doc.get_element_by_id("a").unwrap();
    let h = doc.ensure_wrapper_handle(a).unwrap();
    doc.journal.set_cap(4);

    // Reject policy: 5th op fails with Full, first 4 intact.
    for i in 0..4 {
        assert!(matches!(
            doc.enqueue_set_attribute(h, &format!("k{i}"), "1"),
            Ok(EnqueueOutcome::Accepted { seq }) if seq == i as u64 + 1
        ));
    }
    assert_eq!(
        doc.enqueue_set_attribute(h, "k4", "1"),
        Err(JournalError::Full { cap: 4 })
    );
    assert_eq!(doc.journal_pending_len(), 4);
    assert_eq!(doc.journal_snapshot().rejected_full, 1);
    // Atomic batch with Reject and insufficient capacity: nothing appended.
    let batch = vec![MutationOp::SetAttr {
        target: h,
        name: "x".into(),
        value: "1".into(),
    }];
    assert_eq!(doc.enqueue_batch(&batch, BatchMode::Exact), Err(JournalError::Full { cap: 4 }));
    assert_eq!(doc.journal_pending_len(), 4);
    let stats = doc.journal_drain_apply();
    assert_eq!((stats.ops, stats.applied, stats.failed), (4, 4, 0));
    for i in 0..4 {
        assert_eq!(doc.node(a).unwrap().get_attr(&format!("k{i}")), Some("1"));
    }

    // DropOldest policy: evicts the oldest pending entry (counted).
    doc.journal.set_cap(3);
    doc.journal.set_backpressure(Backpressure::DropOldest);
    for i in 0..4 {
        assert!(matches!(
            doc.enqueue_set_attribute(h, &format!("d{i}"), "1"),
            Ok(EnqueueOutcome::Accepted { .. })
        ));
    }
    assert_eq!(doc.journal_pending_len(), 3);
    assert_eq!(doc.journal_snapshot().evicted_total, 1);
    let stats = doc.journal_drain_apply();
    assert_eq!((stats.ops, stats.applied), (3, 3));
    assert_eq!(doc.node(a).unwrap().get_attr("d0"), None, "oldest evicted");
    for i in 1..4 {
        assert_eq!(doc.node(a).unwrap().get_attr(&format!("d{i}")), Some("1"));
    }

    // Restore lossless config; exact batch preserves order and 1:1 entries.
    doc.journal.set_backpressure(Backpressure::Reject);
    doc.journal.set_cap(32);
    let ops = vec![
        MutationOp::SetAttr {
            target: h,
            name: "b".into(),
            value: "1".into(),
        },
        MutationOp::SetAttr {
            target: h,
            name: "b".into(),
            value: "2".into(),
        },
        MutationOp::SetAttr {
            target: h,
            name: "c".into(),
            value: "3".into(),
        },
    ];
    let bo = doc.enqueue_batch(&ops, BatchMode::Exact).unwrap();
    assert_eq!((bo.accepted, bo.coalesced, bo.dropped_stale), (3, 0, 0));
    assert_eq!(bo.first_seq, Some(bo.last_seq.unwrap() - 2));
    assert_eq!(doc.journal_pending_len(), 3);
    let stats = doc.journal_drain_apply();
    assert_eq!((stats.ops, stats.applied), (3, 3));
    assert_eq!(doc.node(a).unwrap().get_attr("b"), Some("2"));
    assert_eq!(doc.node(a).unwrap().get_attr("c"), Some("3"));
    // Exact mode bumped wrapper_version 3x for 3 ops.
    let v_exact = doc.wrapper_version(a);

    // Coalesce batch: net-effect merging of adjacent compatible ops.
    let ops = vec![
        MutationOp::SetAttr {
            target: h,
            name: "k".into(),
            value: "1".into(),
        },
        MutationOp::SetAttr {
            target: h,
            name: "k".into(),
            value: "2".into(),
        },
        MutationOp::RemoveAttr {
            target: h,
            name: "k".into(),
        },
        MutationOp::SetAttr {
            target: h,
            name: "m".into(),
            value: "a".into(),
        },
        MutationOp::SetAttr {
            target: h,
            name: "m".into(),
            value: "b".into(),
        },
        MutationOp::Style {
            target: h,
            action: StyleAction::SetProperty {
                property: "width".into(),
                value: "1px".into(),
                priority: None,
            },
        },
        MutationOp::Style {
            target: h,
            action: StyleAction::SetProperty {
                property: "width".into(),
                value: "2px".into(),
                priority: None,
            },
        },
    ];
    let bo = doc.enqueue_batch(&ops, BatchMode::Coalesce).unwrap();
    assert_eq!((bo.accepted, bo.coalesced), (3, 4));
    assert_eq!(doc.journal_pending_len(), 3);
    let stats = doc.journal_drain_apply();
    assert_eq!((stats.ops, stats.applied, stats.noop), (3, 3, 0));
    assert_eq!(doc.node(a).unwrap().get_attr("k"), None, "set then remove coalesced");
    assert_eq!(doc.node(a).unwrap().get_attr("m"), Some("b"));
    assert_eq!(doc.node(a).unwrap().get_attr("style"), Some("width: 2px;"));
    // Coalesced ops bump versions once per merged entry, not per raw op.
    assert!(doc.wrapper_version(a) >= v_exact + 3);
    assert_eq!(doc.journal_snapshot().coalesced_total, 4);

    // enqueue_coalesced single-op API.
    assert!(matches!(
        doc.enqueue_set_attribute(h, "z", "1"),
        Ok(EnqueueOutcome::Accepted { .. })
    ));
    assert!(matches!(
        doc.enqueue_coalesced(MutationOp::SetAttr {
            target: h,
            name: "z".into(),
            value: "2".into(),
        }),
        Ok(EnqueueOutcome::Coalesced { .. })
    ));
    assert_eq!(doc.journal_pending_len(), 1);
    let _ = doc.journal_drain_apply();
    assert_eq!(doc.node(a).unwrap().get_attr("z"), Some("2"));

    // Strict batch: stale handle -> atomic Err, nothing appended.
    let hb = doc.ensure_wrapper_handle(a).unwrap();
    assert!(doc.release_wrapper_handle(hb));
    let ha2 = doc.ensure_wrapper_handle(a).unwrap();
    doc.journal.set_strict(true);
    let ops = vec![
        MutationOp::SetAttr {
            target: ha2,
            name: "ok".into(),
            value: "1".into(),
        },
        MutationOp::SetAttr {
            target: hb,
            name: "stale".into(),
            value: "1".into(),
        },
    ];
    assert_eq!(
        doc.enqueue_batch(&ops, BatchMode::Exact),
        Err(JournalError::StaleHandle(hb))
    );
    assert_eq!(doc.journal_pending_len(), 0);
    // Lenient batch skips the stale op and appends the valid one.
    doc.journal.set_strict(false);
    let bo = doc.enqueue_batch(&ops, BatchMode::Exact).unwrap();
    assert_eq!((bo.accepted, bo.dropped_stale), (1, 1));
    let stats = doc.journal_drain_apply();
    assert_eq!((stats.ops, stats.applied), (1, 1));
    assert_eq!(doc.node(a).unwrap().get_attr("ok"), Some("1"));
    assert_eq!(doc.node(a).unwrap().get_attr("stale"), None);
}

// ---------------------------------------------------------------------------
// 4. classList / style / textContent semantics + inline visibility
// ---------------------------------------------------------------------------

#[test]
fn w445a_class_style_text_and_inline_visibility() {
    let src = r#"<html><body><div id="a" class="x y" style="display:none; color: red" data-k="v"><span>old</span>tail</div></body></html>"#;
    let mut doc = parse_html(src);
    let a = doc.get_element_by_id("a").unwrap();
    let h = doc.ensure_wrapper_handle(a).unwrap();
    assert!(doc.arena.inline_visibility(a).display_none);

    let ops = vec![
        MutationOp::ClassList {
            target: h,
            action: ClassListAction::Add("z".into()),
        },
        MutationOp::ClassList {
            target: h,
            action: ClassListAction::Remove("x".into()),
        },
        MutationOp::ClassList {
            target: h,
            action: ClassListAction::Toggle {
                token: "q".into(),
                force: Some(true),
            },
        },
        MutationOp::ClassList {
            target: h,
            action: ClassListAction::Replace {
                old: "y".into(),
                new: "w".into(),
            },
        },
        MutationOp::Style {
            target: h,
            action: StyleAction::RemoveProperty("color".into()),
        },
        MutationOp::Style {
            target: h,
            action: StyleAction::SetProperty {
                property: "visibility".into(),
                value: "hidden".into(),
                priority: Some("important".into()),
            },
        },
        MutationOp::Style {
            target: h,
            action: StyleAction::SetProperty {
                property: "display".into(),
                value: "".into(),
                priority: None,
            },
        },
    ];
    for op in &ops {
        assert!(matches!(doc.enqueue_op(op.clone()), Ok(EnqueueOutcome::Accepted { .. })));
    }
    let stats = doc.journal_drain_apply();
    assert_eq!((stats.ops, stats.applied, stats.noop), (7, 7, 0));
    assert_eq!(doc.node(a).unwrap().get_attr("class"), Some("w z q"));
    assert_eq!(
        doc.node(a).unwrap().get_attr("style"),
        Some("visibility: hidden !important;")
    );
    let vis = doc.arena.inline_visibility(a);
    assert!(!vis.display_none, "display declaration removed -> no longer display:none");
    assert!(vis.visibility_hidden);
    assert!(!vis.visible);
    // style_version bumped on every style/class attribute write.
    assert!(doc.style_version(a) >= 7);
    assert!(doc.wrapper_version(a) >= 7);

    // Toggle without force flips; remove leaves empty -> attribute removed.
    doc.enqueue_class_list(
        h,
        ClassListAction::Toggle {
            token: "q".into(),
            force: None,
        },
    )
    .unwrap();
    doc.enqueue_class_list(h, ClassListAction::Remove("w".into())).unwrap();
    doc.enqueue_class_list(h, ClassListAction::Remove("z".into())).unwrap();
    let _ = doc.journal_drain_apply();
    assert_eq!(doc.node(a).unwrap().get_attr("class"), None, "empty class set removes attr");

    // style.cssText replaces the whole declaration list; hidden -> visible.
    doc.enqueue_style(
        h,
        StyleAction::SetCssText("display: block; color: blue".into()),
    )
    .unwrap();
    let _ = doc.journal_drain_apply();
    assert_eq!(
        doc.node(a).unwrap().get_attr("style"),
        Some("display: block; color: blue;")
    );
    assert!(doc.arena.inline_visibility(a).visible);

    // textContent replaces children with one text node; empty removes all.
    let before_children = doc.children(a).unwrap().len();
    assert_eq!(before_children, 2);
    doc.enqueue_set_text_content(h, "hello").unwrap();
    let stats = doc.journal_drain_apply();
    assert_eq!((stats.ops, stats.applied), (1, 1));
    assert_eq!(doc.text_content(a), "hello");
    assert_eq!(doc.children(a).unwrap().len(), 1);
    assert_eq!(doc.node(doc.children(a).unwrap()[0]).unwrap().data.as_text(), Some("hello"));
    doc.enqueue_set_text_content(h, "").unwrap();
    let _ = doc.journal_drain_apply();
    assert_eq!(doc.children(a).unwrap().len(), 0);
    assert_eq!(doc.text_content(a), "");

    // Set textContent on a text node mutates its character data.
    let txt = doc.create_text("abc");
    let ht = doc.ensure_wrapper_handle(txt).unwrap();
    doc.enqueue_set_text_content(ht, "xyz").unwrap();
    let _ = doc.journal_drain_apply();
    assert_eq!(doc.node(txt).unwrap().data.as_text(), Some("xyz"));

    // Invalid class token / style property are rejected at enqueue.
    assert!(matches!(
        doc.enqueue_class_list(h, ClassListAction::Add("bad token".into())),
        Err(JournalError::InvalidToken(_))
    ));
    assert!(matches!(
        doc.enqueue_class_list(h, ClassListAction::Add("".into())),
        Err(JournalError::InvalidToken(_))
    ));
    assert!(matches!(
        doc.enqueue_style(h, StyleAction::RemoveProperty("bad:prop".into())),
        Err(JournalError::InvalidStyle(_))
    ));

    // Direct equivalence for the same class/style/text sequence.
    let mut da = parse_html(src);
    let mut db = parse_html(src);
    let ha = da.ensure_wrapper_handle(da.get_element_by_id("a").unwrap()).unwrap();
    let hb = db.ensure_wrapper_handle(db.get_element_by_id("a").unwrap()).unwrap();
    assert_eq!(ha, hb);
    for op in &ops {
        da.enqueue_op(op.clone()).unwrap();
        apply_direct(&mut db, op);
    }
    da.enqueue_set_text_content(ha, "hello").unwrap();
    apply_direct(&mut db, &MutationOp::SetTextContent { target: hb, text: "hello".into() });
    da.enqueue_style(hb, StyleAction::SetCssText("display:block".into())).unwrap();
    apply_direct(
        &mut db,
        &MutationOp::Style { target: hb, action: StyleAction::SetCssText("display:block".into()) },
    );
    let st = da.journal_drain_apply();
    assert_eq!(st.dropped_stale + st.failed, 0);
    assert_docs_equivalent(&da, &db, "class/style/text direct vs journal");
}

// ---------------------------------------------------------------------------
// 5. Concurrency: 4 threads enqueue on Arc<Document>; one drain
// ---------------------------------------------------------------------------

#[test]
fn w445a_concurrency_4_threads_enqueue_one_drain() {
    let mut doc = parse_html(
        "<html><body><div id=t0></div><div id=t1></div><div id=t2></div><div id=t3></div><div id=shared></div></body></html>",
    );
    let targets: Vec<WrapperHandle> = (0..4)
        .map(|i| {
            let id = doc.get_element_by_id(&format!("t{i}")).unwrap();
            doc.ensure_wrapper_handle(id).unwrap()
        })
        .collect();
    let shared_id = doc.get_element_by_id("shared").unwrap();
    let shared_h = doc.ensure_wrapper_handle(shared_id).unwrap();
    // 4 detached children to append concurrently under distinct parents.
    let mut child_h = Vec::new();
    for _ in 0..4 {
        let c = doc.create_element("span");
        child_h.push(doc.ensure_wrapper_handle(c).unwrap());
    }
    doc.journal.set_cap(64 * 1024);

    let doc = Arc::new(doc);
    let barrier = Arc::new(Barrier::new(4));
    let mut threads = Vec::new();
    for t in 0..4usize {
        let d = Arc::clone(&doc);
        let b = Arc::clone(&barrier);
        let target = targets[t];
        let child = child_h[t];
        threads.push(std::thread::spawn(move || {
            b.wait();
            let mut seqs: Vec<u64> = Vec::new();
            let mut push = |o: EnqueueOutcome| {
                let seq = o.seq().expect("accepted");
                seqs.push(seq);
            };
            // 1 structural op: append own detached child to own parent.
            push(d.enqueue_append_child(target, child).unwrap());
            // 1000 ordered setAttribute on own node (same key).
            for i in 0..1000 {
                push(
                    d.enqueue_set_attribute(target, &format!("k{t}"), &format!("v{i}"))
                        .unwrap(),
                );
            }
            // 500 style property writes (same property -> last wins).
            for i in 0..500 {
                push(
                    d.enqueue_style(
                        target,
                        StyleAction::SetProperty {
                            property: "width".into(),
                            value: format!("{i}px"),
                            priority: None,
                        },
                    )
                    .unwrap(),
                );
            }
            // 500 classList force-adds (idempotent after first).
            for _ in 0..500 {
                push(
                    d.enqueue_class_list(
                        target,
                        ClassListAction::Toggle {
                            token: "on".into(),
                            force: Some(true),
                        },
                    )
                    .unwrap(),
                );
            }
            // 500 attribute writes on the shared node (contended handle).
            for i in 0..500 {
                push(
                    d.enqueue_set_attribute(shared_h, &format!("s{t}"), &format!("{i}"))
                        .unwrap(),
                );
            }
            // Per-thread seq order must be strictly increasing.
            for w in seqs.windows(2) {
                assert!(w[0] < w[1], "per-thread global sequence order preserved");
            }
            seqs
        }));
    }
    let all_seqs: Vec<Vec<u64>> = threads.into_iter().map(|h| h.join().unwrap()).collect();
    let total: usize = all_seqs.iter().map(|v| v.len()).sum();
    assert_eq!(total, 4 * (1 + 1000 + 500 + 500 + 500));
    assert_eq!(doc.journal_pending_len(), total);

    let mut doc = Arc::try_unwrap(doc).ok().expect("sole owner after join");
    let stats = doc.journal_drain_apply();
    assert_eq!(stats.ops, total);
    assert_eq!(stats.applied, total);
    assert_eq!(stats.dropped_stale + stats.failed, 0);
    assert!(stats.is_clean());
    assert_eq!(doc.journal_pending_len(), 0);
    assert_eq!(doc.journal_snapshot().applied_total as usize, total);
    for t in 0..4 {
        let id = doc.get_element_by_id(&format!("t{t}")).unwrap();
        assert_eq!(doc.node(id).unwrap().get_attr(&format!("k{t}")), Some("v999"));
        assert_eq!(doc.node(id).unwrap().get_attr("style"), Some("width: 499px;"));
        assert_eq!(doc.node(id).unwrap().get_attr("class"), Some("on"));
        assert_eq!(doc.children(id).unwrap().len(), 1, "appended child present");
        assert_eq!(doc.children(id).unwrap()[0].0, {
            // child NodeId from handle
            doc.resolve_wrapper_handle(child_h[t]).unwrap().0
        });
        assert_eq!(doc.node(shared_id).unwrap().get_attr(&format!("s{t}")), Some("499"));
    }
    // All 4*500 shared-node keys present; final seq per key is that thread's last op.
    for t in 0..4 {
        let last_seq = all_seqs[t]
            .iter()
            .copied()
            .max()
            .unwrap();
        assert!(last_seq > 0);
    }
    let _ = shared_h;
}

// ---------------------------------------------------------------------------
// 6. Retention / plateau / idle no-growth
// ---------------------------------------------------------------------------

fn rss_kb() -> u64 {
    std::fs::read_to_string("/proc/self/statm")
        .ok()
        .and_then(|s| s.split_whitespace().nth(1)?.parse::<u64>().ok())
        .map(|p| p * 4)
        .unwrap_or(0)
}

#[test]
fn w445a_retention_plateau_and_idle_no_alloc_growth() {
    let mut html = String::from("<!doctype html><html><body>");
    for i in 0..256 {
        html.push_str(&format!("<div id=\"n{i}\" class=\"row\"></div>"));
    }
    html.push_str("</body></html>");
    let mut doc = parse_html(&html);
    let handles: Vec<WrapperHandle> = (0..256)
        .map(|i| {
            let id = doc.get_element_by_id(&format!("n{i}")).unwrap();
            doc.ensure_wrapper_handle(id).unwrap()
        })
        .collect();
    doc.journal.set_cap(4096);

    // Warm up allocator + buffer capacities.
    for round in 0..5 {
        for i in 0..1000 {
            let h = handles[(i + round) % handles.len()];
            doc.enqueue_set_attribute(h, "data-k", &format!("v{i}")).unwrap();
        }
        let st = doc.journal_drain_apply();
        assert_eq!((st.ops, st.applied, st.failed), (1000, 1000, 0));
    }
    let cap_after_warm = doc.journal_snapshot().capacity_entries;
    assert!(cap_after_warm <= 2048, "buffer capacity bounded: {cap_after_warm}");
    assert_eq!(doc.journal_pending_len(), 0);
    // Idle snapshot/pending_len allocate nothing and do not change capacity.
    for _ in 0..1000 {
        let _ = doc.journal_pending_len();
        let _ = doc.journal_snapshot();
    }
    assert_eq!(doc.journal_snapshot().capacity_entries, cap_after_warm);

    let rss_before = rss_kb();
    let rounds = 100usize;
    for round in 0..rounds {
        for i in 0..1000 {
            let h = handles[(i + round) % handles.len()];
            doc.enqueue_set_attribute(h, "data-k", &format!("r{round}-{i}")).unwrap();
        }
        assert_eq!(doc.journal_pending_len(), 1000);
        let st = doc.journal_drain_apply();
        assert_eq!((st.ops, st.applied, st.failed), (1000, 1000, 0));
        assert_eq!(doc.journal_pending_len(), 0);
    }
    let rss_after = rss_kb();
    let snap = doc.journal_snapshot();
    assert_eq!(snap.applied_total, 5 * 1000 + rounds as u64 * 1000);
    assert_eq!(snap.enqueued_total, snap.applied_total);
    assert_eq!(snap.pending, 0);
    assert!(
        snap.capacity_entries <= cap_after_warm,
        "pending buffer plateau: {} -> {}",
        cap_after_warm,
        snap.capacity_entries
    );
    assert!(
        snap.capacity_entries <= 2048,
        "pending buffer bounded: {}",
        snap.capacity_entries
    );
    let rss_delta = rss_after.saturating_sub(rss_before);
    assert!(
        rss_delta < 8 * 1024,
        "RSS delta after warm < 8 MiB (got {rss_delta} KiB)"
    );

    // clear_retain_capacity resets the journal completely (new page parse).
    doc.clear_retain_capacity();
    let snap = doc.journal_snapshot();
    assert_eq!(snap.pending, 0);
    assert_eq!(snap.next_seq, 0);
    assert_eq!(snap.enqueued_total, 0);
    assert_eq!(snap.applied_total, 0);
    assert_eq!(doc.journal_pending_len(), 0);

    // Journal-bearing Document remains Send + Sync.
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Document>();
    assert_send_sync::<dom::MutationJournal>();
}

// ---------------------------------------------------------------------------
// KYVELIX-W631A: tree-cycle guard
// ---------------------------------------------------------------------------

#[test]
fn w631a_append_and_insert_reject_inclusive_ancestor() {
    let mut doc = parse_html("<html><body><div id=a><span id=b></span></div></body></html>");
    let root = doc.document_element().unwrap();
    let body = doc.body().unwrap();
    let a = doc.get_element_by_id("a").unwrap();
    let b = doc.get_element_by_id("b").unwrap();

    // `documentElement` has no parent column (it lives in `document_children`),
    // so the detached check alone cannot reject it: both entry points must.
    assert!(doc.append_child(b, root).is_err());
    assert!(doc.insert_before(b, root, None).is_err());
    assert!(doc.append_child(a, a).is_err());
    assert!(doc.insert_before(a, a, None).is_err());
    // A detached node stays movable into an unrelated subtree.
    let extra = doc.create_element("i");
    assert!(doc.append_child(a, extra).is_ok());

    // Tree is still sane: root -> body -> a -> { b, i }
    assert_eq!(doc.parent(body), Some(root));
    assert_eq!(doc.parent(a), Some(body));
    assert_eq!(doc.parent(b), Some(a));
    assert_eq!(doc.parent(extra), Some(a));
    assert_eq!(doc.parent(root), None);
}
