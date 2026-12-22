//! KYVELIX-W440A — DOM payload memory/layout regression + attr-spill and
//! inline-visibility cache semantics (deterministic, no wall-clock asserts).

use dom::arena::{Attr, ElementData};
use dom::{parse_html, Document, Node, NodeData, NodeType};
use std::mem::size_of;

fn ledger(doc: &Document) -> (usize, usize, usize, usize, usize, usize) {
    // (slots, structural_bytes, payload_cap_bytes, attr_spill_bytes, spilled_elems, elements)
    let a = &doc.arena;
    let mut hot = 0usize;
    hot += a.node_type_array.capacity() * size_of::<NodeType>();
    hot += a.parent_index_array.capacity() * 4;
    hot += a.children_array.capacity() * size_of::<smallvec::SmallVec<[dom::node::NodeId; 4]>>();
    hot += a.prev_sibling_array.capacity() * 4;
    hot += a.next_sibling_array.capacity() * 4;
    hot += a.flags_array.capacity() * size_of::<u8>();
    hot += a.style_version_array.capacity() * 4;
    hot += a.archetype_slot_array.capacity() * 4;
    hot += a.child_index_array.capacity() * 4;
    hot += a.element_index_array.capacity() * 4;
    hot += a.element_count_array.capacity() * 4;
    hot += a.slot_generation_array.capacity() * 4;
    hot += a.wrapper_slot_array.capacity() * 4;
    hot += a.wrapper_version_array.capacity() * 4;
    let mut spill = 0usize;
    for c in a.children_array.iter() {
        if c.spilled() {
            spill += c.capacity() * size_of::<dom::node::NodeId>();
        }
    }
    let payloads: [&Vec<Node>; 6] = [
        &a.element_array, &a.text_content_array, &a.comment_array,
        &a.doctype_array, &a.fragment_array, &a.pi_array,
    ];
    let mut payload_cap = 0usize;
    let mut strings = 0usize;
    let mut attr_spill = 0usize;
    let mut spilled_elems = 0usize;
    let mut elements = 0usize;
    for v in payloads {
        payload_cap += v.capacity() * size_of::<Node>();
        for n in v.iter() {
            match &n.data {
                NodeData::Element(e) => {
                    elements += 1;
                    strings += e.tag_name.capacity();
                    if let Some(ns) = &e.namespace { strings += ns.capacity(); }
                    if e.attrs.spilled() {
                        spilled_elems += 1;
                        attr_spill += e.attrs.capacity() * size_of::<Attr>();
                    }
                    for at in e.attrs.iter() {
                        strings += at.name.capacity() + at.value.capacity();
                    }
                }
                NodeData::Text(t) => strings += t.capacity(),
                NodeData::Comment(c) => strings += c.capacity(),
                NodeData::Doctype { name, public_id, system_id } =>
                    strings += name.capacity() + public_id.capacity() + system_id.capacity(),
                NodeData::ProcessingInstruction { target, data } =>
                    strings += target.capacity() + data.capacity(),
                NodeData::DocumentFragment => {}
            }
        }
    }
    let slots = a.node_type_array.len();
    let structural = hot + spill + payload_cap + strings + attr_spill;
    (slots, structural, payload_cap, attr_spill, spilled_elems, elements)
}

#[test]
fn w440a_payload_struct_sizes_bounded() {
    assert!(size_of::<Node>() <= 120, "Node payload grew to {} B", size_of::<Node>());
    assert!(size_of::<NodeData>() <= 120, "NodeData grew to {} B", size_of::<NodeData>());
    assert!(size_of::<ElementData>() <= 120, "ElementData grew to {} B", size_of::<ElementData>());
    assert_eq!(size_of::<Attr>(), 32, "Attr compact name+value layout");
    // 2 inline attr slots = 96 B; a 5-attr spill must be one buffer, not
    // inline-4's 192 B tax on every node (including text/comment payloads).
    assert!(size_of::<smallvec::SmallVec<[Attr; 2]>>() <= 80);
}

#[test]
fn w440a_empty_divs_payload_bytes_per_node() {
    let mut html = String::with_capacity(64 * 1024);
    html.push_str("<!doctype html><html><head><title>empty</title></head><body>");
    for _ in 0..4096 { html.push_str("<div></div>"); }
    html.push_str("</body></html>");
    let doc = parse_html(&html);
    let (slots, structural, payload_cap, attr_spill, spilled, elements) = ledger(&doc);
    assert_eq!(elements, 4096 + 4, "divs + html/head/title/body");
    assert!(spilled == 0 && attr_spill == 0, "no attribute spills on empty divs");
    assert_eq!(slots, 4096 + 6, "slots incl doctype/html/head/title/body");
    // W435A inline-4 was ~362 B/slot; inline-2 is ~258 B/slot.
    let bpn = structural as f64 / slots as f64;
    assert!(bpn < 300.0, "empty-div structural bytes/node regressed: {bpn:.1}");
    assert!(
        payload_cap <= (slots + 128) * size_of::<Node>(),
        "payload columns over-reserved: cap {payload_cap} for {slots} slots"
    );
}

#[test]
fn w440a_two_attr_no_spill_three_plus_exact_spill() {
    for n in 0..=6usize {
        let mut html = String::from("<div");
        for i in 0..n {
            html.push_str(&format!(" a{i}=\"v{i}\""));
        }
        html.push_str("></div>");
        let doc = parse_html(&html);
        let id = doc.body().unwrap();
        let div = doc.children(id).unwrap()[0];
        let e = doc.node(div).unwrap().data.as_element().unwrap();
        assert_eq!(e.attrs.len(), n);
        assert_eq!(e.attrs.spilled(), n > 2, "inline capacity 2 for n={n}");
        if n > 2 {
            assert!(e.attrs.capacity() >= n);
            assert!(e.attrs.capacity() <= n + 3, "spill over-reserved cap {}", e.attrs.capacity());
        }
        for i in 0..n {
            assert_eq!(e.attrs[i].name, format!("a{i}"));
            assert_eq!(e.attrs[i].value, format!("v{i}"));
        }
    }

    // Duplicate first-wins + spill order preserved.
    let doc = parse_html("<p a=1 a=2 b=3 c=4 d=5></p>");
    let body = doc.body().unwrap();
    let p = doc.children(body).unwrap()[0];
    let e = doc.node(p).unwrap().data.as_element().unwrap();
    assert_eq!(e.attrs.len(), 4);
    assert!(e.attrs.spilled());
    assert_eq!(e.attrs.iter().map(|a| (a.name.as_str(), a.value.as_str())).collect::<Vec<_>>(),
        vec![("a", "1"), ("b", "3"), ("c", "4"), ("d", "5")]);

    // Spill transition: push to 3, remove back to 2, add again.
    let mut doc = parse_html("<div a=1 b=2></div>");
    let div = doc.children(doc.body().unwrap()).unwrap()[0];
    assert!(!doc.node(div).unwrap().data.as_element().unwrap().attrs.spilled());
    doc.set_attribute(div, "a", "1");
    doc.set_attribute(div, "c", "3");
    {
        let e = doc.node(div).unwrap().data.as_element().unwrap();
        assert!(e.attrs.spilled());
        assert_eq!(e.attrs.len(), 3);
        assert_eq!(e.get_attr("c"), Some("3"));
    }
    doc.remove_attribute(div, "b");
    {
        let e = doc.node(div).unwrap().data.as_element().unwrap();
        assert_eq!(e.attrs.len(), 2);
        assert_eq!(e.get_attr("a"), Some("1"));
        assert_eq!(e.get_attr("c"), Some("3"));
        assert_eq!(e.get_attr("b"), None);
    }
    doc.set_attribute(div, "d", "4");
    assert_eq!(doc.node(div).unwrap().get_attr("d"), Some("4"));
}

#[test]
fn w440a_table_like_no_spill_and_bounded_bytes_per_node() {
    let mut html = String::from("<!doctype html><html><body><table><tbody>");
    for i in 0..3000 {
        html.push_str(&format!(
            "<tr class=\"row\" data-id=\"{i}\"><td class=\"c\">{i}</td><td><span>item &amp; {i}</span></td><td><a href=\"/i/{i}\" title=\"t\">link</a></td></tr>\n"
        ));
    }
    html.push_str("</tbody></table></body></html>");
    let doc = parse_html(&html);
    let (slots, structural, _payload_cap, attr_spill, spilled, _elements) = ledger(&doc);
    assert_eq!(spilled, 0, "all table fixture elements have <=2 attrs");
    assert_eq!(attr_spill, 0);
    let bpn = structural as f64 / slots as f64;
    assert!(bpn < 290.0, "table structural bytes/node regressed: {bpn:.1}");
    let body = doc.body().unwrap();
    let text = doc.text_content(body);
    assert_eq!(text.matches("link").count(), 3000);
}

#[test]
fn w440a_inline_visibility_cache_invalidation() {
    let mut doc = parse_html("<div id=v style=\"display:none\"></div>");
    let id = doc.get_element_by_id("v").unwrap();
    let vis = doc.inline_visibility(id);
    assert!(vis.display_none && !vis.visible, "initial display:none cached");
    doc.set_attribute(id, "style", "display:block");
    let vis = doc.inline_visibility(id);
    assert!(vis.visible && !vis.display_none, "attr mutation invalidates cache");
    doc.set_attribute(id, "style", "visibility:hidden");
    let vis = doc.inline_visibility(id);
    assert!(vis.visibility_hidden && !vis.visible, "visibility:hidden cached");
    doc.remove_attribute(id, "style");
    assert!(doc.inline_visibility(id).visible, "removing style invalidates cache");
    doc.set_attribute(id, "hidden", "");
    let vis = doc.inline_visibility(id);
    assert!(!vis.visible && vis.display_none, "hidden attr invalidates cache");
    doc.remove_attribute(id, "hidden");
    assert!(doc.inline_visibility(id).visible, "removing hidden invalidates cache");
    // Style-version bump also invalidates through the same cache slot: mutate
    // attrs directly (bypassing attr-epoch invalidation), confirm the stale
    // cache is served, then bump style version and confirm recomputation.
    doc.node_mut(id)
        .unwrap()
        .data
        .as_element_mut()
        .unwrap()
        .attrs
        .push(Attr {
            name: dom::name_str::NameStr::from_str("style"),
            value: dom::inline_str::InlineStr::from_str("display:none"),
        });
    assert!(doc.inline_visibility(id).visible, "cache still valid before bump");
    doc.arena.bump_style_version(id);
    assert!(doc.inline_visibility(id).display_none, "style bump invalidates cache");
}
