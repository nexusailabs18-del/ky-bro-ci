//! KYVELIX-W471A — DOM memory footprint regression tests (compact names,
//! inline text, interning, scan-cache keys, flags column).

use dom::arena::{Attr, ElementData};
use dom::inline_str::InlineStr;
use dom::name_str::{NameStr, StrInterner};
use dom::node::NodeFlags;
use dom::{parse_html, Document, Node, NodeData, NodeType};
use std::mem::size_of;

fn ledger(doc: &Document) -> (usize, usize, usize) {
    // (slots, structural_bytes, payload_cap_bytes)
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
    for v in payloads {
        payload_cap += v.capacity() * size_of::<Node>();
        for n in v.iter() {
            match &n.data {
                NodeData::Element(e) => {
                    strings += e.tag_name.capacity();
                    if let Some(ns) = &e.namespace { strings += ns.capacity(); }
                    if e.attrs.spilled() {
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
    (slots, hot + spill + payload_cap + strings + attr_spill, payload_cap)
}

#[test]
fn w471a_struct_sizes_compact() {
    assert!(size_of::<Node>() <= 120, "Node grew to {}", size_of::<Node>());
    assert!(size_of::<NodeData>() <= 120, "NodeData grew to {}", size_of::<NodeData>());
    assert!(size_of::<ElementData>() <= 120, "ElementData grew to {}", size_of::<ElementData>());
    assert_eq!(size_of::<Attr>(), 32, "Attr name(16)+value(16)");
    assert_eq!(size_of::<InlineStr>(), 16);
    assert_eq!(size_of::<NameStr>(), 16);
    assert_eq!(size_of::<Option<NameStr>>(), 16, "NameStr niche keeps Option 16 B");
    assert!(size_of::<smallvec::SmallVec<[Attr; 2]>>() <= 80);
    assert_eq!(size_of::<u8>(), 1);
}

#[test]
fn w471a_inline_str_roundtrip_and_interner() {
    for s in ["", "a", "123456789012", "1234567890123", "a much longer attribute value string"] {
        let v = InlineStr::from_str(s);
        assert_eq!(v.as_str(), s);
        assert_eq!(v.len(), s.len());
        assert_eq!(v.clone(), s);
        let d = v.duplicate();
        assert_eq!(d.as_str(), s);
        if s.len() <= 12 {
            assert_eq!(v.capacity(), 0, "short string must be inline: {s:?}");
        } else {
            assert!(v.capacity() >= s.len());
        }
    }
    let mut interner = StrInterner::default();
    let long = "d-flex flex-row flex-justify-between flex-items-center";
    let a = InlineStr::from_str_interned(long, &mut interner);
    let b = InlineStr::from_str_interned(long, &mut interner);
    assert_eq!(a.as_str(), long);
    assert_eq!(b.as_str(), long);
    assert_eq!(interner.len(), 1, "repeated long value interned once");
    let c = a.duplicate();
    assert_eq!(c.as_str(), long);
    drop(a);
    drop(b);
    assert_eq!(c.as_str(), long, "Arc survives other drops");
    interner.clear();
    assert_eq!(c.as_str(), long, "Arc survives interner clear");
}

#[test]
fn w471a_name_str_static_inline_arc() {
    let inline = NameStr::from_str("div");
    assert_eq!(inline.as_str(), "div");
    assert_eq!(inline.capacity(), 0);
    let stat = NameStr::from_static("blockquote");
    assert_eq!(stat.as_str(), "blockquote");
    assert_eq!(stat.capacity(), 0);
    let mut interner = StrInterner::default();
    let long = "custom-element-name";
    let a = NameStr::from_str_interned(long, &mut interner);
    let b = NameStr::from_str_interned(long, &mut interner);
    assert_eq!(a.as_str(), long);
    assert_eq!(b.as_str(), long);
    assert_eq!(interner.len(), 1);
    let d = a.duplicate();
    drop(a);
    drop(b);
    assert_eq!(d.as_str(), long);
    assert_eq!(NameStr::from_str_lower("DIV"), "div");
    assert_eq!(NameStr::from_str_lower("BLOCKQUOTE"), "blockquote");
    assert_eq!(NameStr::from_str_lower_interned("CUSTOM-ELEMENT-NAME", &mut interner), long);
}

#[test]
fn w471a_short_text_and_comment_inline() {
    let mut doc = Document::new();
    let t = doc.create_text("hello");
    let c = doc.create_comment("note");
    let long = doc.create_text("this text is definitely longer than twelve bytes");
    let e = doc.node(t).unwrap().data.as_text().unwrap();
    assert_eq!(e, "hello");
    match &doc.node(t).unwrap().data {
        NodeData::Text(s) => assert_eq!(s.capacity(), 0, "short text inline"),
        _ => panic!("text"),
    }
    match &doc.node(c).unwrap().data {
        NodeData::Comment(s) => assert_eq!(s.capacity(), 0, "short comment inline"),
        _ => panic!("comment"),
    }
    match &doc.node(long).unwrap().data {
        NodeData::Text(s) => assert!(s.capacity() >= 48),
        _ => panic!("text"),
    }
    // CharacterData insert/delete still work on the compact payload.
    let mut n = Node::text("abc");
    dom::CharacterData::insert_data(&mut n, 1, "XY");
    assert_eq!(n.data.as_text().unwrap(), "aXYbc");
    dom::CharacterData::delete_data(&mut n, 1, 2);
    assert_eq!(n.data.as_text().unwrap(), "abc");
    dom::CharacterData::append_data(&mut n, "defghijklmnop");
    assert_eq!(n.data.as_text().unwrap(), "abcdefghijklmnop");
}

#[test]
fn w471a_parse_memory_bounds() {
    // Empty divs: payload 120 B/node + hot columns ~81 B/slot.
    let mut html = String::with_capacity(64 * 1024);
    html.push_str("<!doctype html><html><head><title>empty</title></head><body>");
    for _ in 0..4096 { html.push_str("<div></div>"); }
    html.push_str("</body></html>");
    let doc = parse_html(&html);
    let (slots, structural, payload_cap) = ledger(&doc);
    let bpn = structural as f64 / slots as f64;
    assert!(bpn < 230.0, "empty-div bytes/node regressed: {bpn:.1}");
    assert!(payload_cap <= (slots + 128) * size_of::<Node>());

    // Table-like fixture with repeated long class values: interning keeps
    // bytes/node bounded and short text inline.
    let mut t = String::from("<!doctype html><html><head><title>t</title></head><body><table><tbody>");
    let mut i = 0;
    while t.len() < 200_000 {
        t.push_str(&format!(
            "<tr class=\"d-flex flex-row flex-justify-between flex-items-center\" data-id=\"{i}\"><td class=\"c\">{i}</td><td><span>item &amp; {i}</span></td><td><a href=\"/item/{i}\" title=\"t{i}\">link {i}</a></td></tr>\n"
        ));
        i += 1;
    }
    t.push_str("</tbody></table></body></html>");
    let doc = parse_html(&t);
    let (slots, structural, _) = ledger(&doc);
    let bpn = structural as f64 / slots as f64;
    assert!(bpn < 300.0, "table bytes/node regressed: {bpn:.1}");
    // Short text nodes must not retain heap capacity.
    let mut short_texts = 0usize;
    for n in doc.arena.iter() {
        if let NodeData::Text(s) = &n.data {
            if s.len() <= 12 {
                assert_eq!(s.capacity(), 0, "short text allocated: {s:?}");
                short_texts += 1;
            }
        }
    }
    assert!(short_texts > 100, "expected inline short text nodes, got {short_texts}");
}

#[test]
fn w471a_flags_column_u8_roundtrip() {
    let mut doc = Document::new();
    let id = doc.create_element("div");
    let all = NodeFlags::CONNECTED | NodeFlags::SHADOW_HOST | NodeFlags::SLOT
        | NodeFlags::TEMPLATE | NodeFlags::CUSTOM_ELEMENT | NodeFlags::FORM_ASSOCIATED
        | NodeFlags::FOCUSABLE | NodeFlags::EDITABLE;
    doc.arena.set_flags(id, all);
    assert_eq!(doc.arena.flags(id), all);
    doc.arena.set_flags(id, NodeFlags::CONNECTED);
    assert_eq!(doc.arena.flags(id), NodeFlags::CONNECTED);
    assert_eq!(doc.arena.flags_array.len(), doc.arena.node_type_array.len());
}

#[test]
fn w471a_scan_cache_keys_compact() {
    let mut html = String::from("<!doctype html><html><body>");
    for i in 0..200 {
        html.push_str(&format!("<div id=\"id-{i}\" class=\"row item\">x</div>"));
    }
    html.push_str("</body></html>");
    let doc = parse_html(&html);
    let _ = doc.get_elements_by_tag_name("div");
    let _ = doc.get_elements_by_class_name("row");
    let _ = doc.get_elements_by_id("id-1");
    let _ = doc.query_selector_all("div.row");
    let st = doc.scan_cache_stats();
    assert!((201..=204).contains(&st.tag_entries), "tag entries {}", st.tag_entries);
    assert_eq!(st.class_entries, 400);
    assert_eq!(st.id_entries, 200);
    assert!(st.approx_bytes < 60_000, "scan cache too large: {}", st.approx_bytes);
}
