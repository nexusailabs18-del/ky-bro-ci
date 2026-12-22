//! KYVELIX-W430A — compact bridge payload encoding + lossless round-trip
//! (test-only decoder), handle cursor/traversal API, mutation epoch tests.

use dom::html::parse_html_fragment;
use dom::node::NodeId;
use dom::{
    parse_html, Document, ExtractedAttr, ExtractedLink, ExtractionOptions, ExtractionSnapshot,
    WrapperHandle, PAYLOAD_MAGIC, PAYLOAD_VERSION, RECORD_ALL, RECORD_ATTRS, RECORD_CHILDREN,
    RECORD_NEXT_SIBLING, RECORD_PARENT, RECORD_PREV_SIBLING, RECORD_TAG, RECORD_TEXT,
    VIS_EFFECTIVE_HIDDEN,
};

const SAMPLE: &str = r#"<!doctype html><html><head><title>T</title></head><body>
<div id="root" class="wrap main" data-k="v">
  <ul id="list">
    <li class="item" data-i="0"><a href="/a">One</a></li>
    <li class="item" data-i="1"><a href="https://x.test/b">Two</a></li>
    <li class="item special" data-i="2"><span class="price">42</span></li>
    <li class="item" data-i="3" style="display:none"><span class="price">99</span></li>
  </ul>
  <p class="hidden-by-class">visible-without-css</p>
  <p style="visibility:hidden">hidden-vis <span style="visibility:visible">shown</span></p>
  <div hidden><b>hidden-attr</b></div>
  <div id="det" data-x="1"><i>inline</i></div>
  <!-- a comment -->
  <script>console.log(1)</script>
  <script>console.log(2)</script>
</div>
</body></html>"#;

// ---------------------------------------------------------------------------
// Test-only decoder
// ---------------------------------------------------------------------------

struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }
    fn remaining(&self) -> usize {
        self.buf.len().saturating_sub(self.pos)
    }
    fn u8(&mut self) -> u8 {
        let b = *self.buf.get(self.pos).expect("eof u8");
        self.pos += 1;
        b
    }
    fn u32le(&mut self) -> u32 {
        let b = self.buf.get(self.pos..self.pos + 4).expect("eof u32");
        self.pos += 4;
        u32::from_le_bytes([b[0], b[1], b[2], b[3]])
    }
    fn uvarint(&mut self) -> u64 {
        let mut out = 0u64;
        let mut shift = 0u32;
        loop {
            let b = self.u8();
            out |= ((b & 0x7f) as u64) << shift;
            if b & 0x80 == 0 {
                return out;
            }
            shift += 7;
            assert!(shift < 64, "varint overflow");
        }
    }
    fn string(&mut self) -> String {
        let len = self.uvarint() as usize;
        let bytes = self.buf.get(self.pos..self.pos + len).expect("eof str");
        self.pos += len;
        String::from_utf8(bytes.to_vec()).expect("utf8")
    }
    fn opt_handle(&mut self) -> Option<DecHandle> {
        let slot1 = self.uvarint();
        if slot1 == 0 {
            return None;
        }
        let gen = self.uvarint();
        Some(DecHandle {
            slot: (slot1 - 1) as u32,
            generation: gen as u32,
        })
    }
    fn handle_yes(&mut self) -> bool {
        self.u8() != 0
    }
    fn finish(&self) {
        assert_eq!(self.remaining(), 0, "trailing bytes in payload");
    }
}

#[derive(Clone, Copy)]
struct DecFrame<'a> {
    version: u8,
    kind: u8,
    epoch: u32,
    body: &'a [u8],
}

fn frame(buf: &[u8]) -> DecFrame<'_> {
    assert!(buf.len() >= 5, "short frame");
    assert_eq!(&buf[0..2], &PAYLOAD_MAGIC, "magic");
    let version = buf[2];
    let kind = buf[3];
    let mut r = Reader::new(&buf[4..]);
    let epoch = r.uvarint() as u32;
    let body = &buf[4 + r.pos..];
    DecFrame {
        version,
        kind,
        epoch,
        body,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DecHandle {
    slot: u32,
    generation: u32,
}

impl DecHandle {
    fn wrapper(self) -> WrapperHandle {
        WrapperHandle::new(self.slot, self.generation)
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
struct DecNode {
    fields: u8,
    node_type: u8,
    node_flags: u8,
    vis: u8,
    wrapper_version: u32,
    handle: Option<DecHandle>,
    tag: Option<String>,
    text: Option<String>,
    attrs: Option<Vec<(String, String)>>,
    parent: Option<Option<DecHandle>>,
    prev: Option<Option<DecHandle>>,
    next: Option<Option<DecHandle>>,
    children: Option<Vec<Option<DecHandle>>>,
}

fn decode_node(r: &mut Reader<'_>) -> DecNode {
    let fields = r.u8();
    let node_type = r.u8();
    let node_flags = r.u8();
    let vis = r.u8();
    let wrapper_version = r.uvarint() as u32;
    let handle = r.opt_handle();
    let mut n = DecNode {
        fields,
        node_type,
        node_flags,
        vis,
        wrapper_version,
        handle,
        ..Default::default()
    };
    if fields & RECORD_TAG != 0 {
        n.tag = Some(r.string());
    }
    if fields & RECORD_TEXT != 0 {
        n.text = Some(r.string());
    }
    if fields & RECORD_ATTRS != 0 {
        let count = r.uvarint() as usize;
        let mut attrs = Vec::with_capacity(count);
        for _ in 0..count {
            attrs.push((r.string(), r.string()));
        }
        n.attrs = Some(attrs);
    }
    if fields & RECORD_PARENT != 0 {
        n.parent = Some(r.opt_handle());
    }
    if fields & RECORD_PREV_SIBLING != 0 {
        n.prev = Some(r.opt_handle());
    }
    if fields & RECORD_NEXT_SIBLING != 0 {
        n.next = Some(r.opt_handle());
    }
    if fields & RECORD_CHILDREN != 0 {
        let count = r.uvarint() as usize;
        let mut children = Vec::with_capacity(count);
        for _ in 0..count {
            children.push(r.opt_handle());
        }
        n.children = Some(children);
    }
    n
}

fn decode_nodes(frame: DecFrame<'_>) -> Vec<DecNode> {
    let mut r = Reader::new(frame.body);
    if frame.kind == 2 {
        let count = r.u32le() as usize;
        let mut v = Vec::with_capacity(count);
        for _ in 0..count {
            v.push(decode_node(&mut r));
        }
        r.finish();
        v
    } else {
        let n = decode_node(&mut r);
        r.finish();
        vec![n]
    }
}

fn decode_handle_list(frame: DecFrame<'_>) -> Vec<Option<DecHandle>> {
    assert_eq!(frame.kind, 6, "HandleList kind");
    let mut r = Reader::new(frame.body);
    let count = r.u32le() as usize;
    let mut v = Vec::with_capacity(count);
    for _ in 0..count {
        v.push(r.opt_handle());
    }
    r.finish();
    v
}

fn decode_handle(frame: DecFrame<'_>) -> Option<DecHandle> {
    assert_eq!(frame.kind, 5, "Handle kind");
    let mut r = Reader::new(frame.body);
    let h = if r.handle_yes() {
        let h = r.opt_handle();
        assert!(h.is_some(), "present handle must decode");
        h
    } else {
        None
    };
    r.finish();
    h
}

fn decode_attr(frame: DecFrame<'_>) -> (bool, String) {
    assert_eq!(frame.kind, 3, "Attr kind");
    let mut r = Reader::new(frame.body);
    let present = r.u8() != 0;
    let value = r.string();
    r.finish();
    (present, value)
}

fn decode_mutation_ack(frame: DecFrame<'_>) -> (bool, u32) {
    assert_eq!(frame.kind, 4, "MutationAck kind");
    let mut r = Reader::new(frame.body);
    let ok = r.u8() != 0;
    let version = r.uvarint() as u32;
    r.finish();
    (ok, version)
}

fn decode_text(frame: DecFrame<'_>) -> (bool, String) {
    assert_eq!(frame.kind, 7, "Text kind");
    let mut r = Reader::new(frame.body);
    let visible_only = r.u8() != 0;
    let len = r.u32le() as usize;
    let start = r.pos;
    assert!(r.remaining() >= len, "text len");
    let s = String::from_utf8(frame.body[start..start + len].to_vec()).expect("utf8");
    r.pos += len;
    r.finish();
    (visible_only, s)
}

fn decode_extraction(frame: DecFrame<'_>) -> ExtractionSnapshot {
    assert_eq!(frame.kind, 8, "Extraction kind");
    let mut r = Reader::new(frame.body);
    let root = NodeId(r.u32le());
    let elements_visited = r.u32le() as usize;
    let text_nodes = r.u32le() as usize;
    let hidden_nodes_skipped = r.u32le() as usize;
    let facts = r.u32le() as usize;
    let mut attrs = Vec::new();
    let mut links = Vec::new();
    for _ in 0..facts {
        match r.u8() {
            0 => attrs.push(ExtractedAttr {
                node: NodeId(r.uvarint() as u32),
                tag: r.string(),
                name: r.string(),
                value: r.string(),
            }),
            1 => {
                let node = NodeId(r.uvarint() as u32);
                let href = r.string();
                let resolved = if r.u8() != 0 {
                    Some(r.string())
                } else {
                    None
                };
                let text = r.string();
                links.push(ExtractedLink {
                    node,
                    href,
                    resolved,
                    text,
                });
            }
            other => panic!("bad extraction fact kind {other}"),
        }
    }
    let text = r.string();
    r.finish();
    ExtractionSnapshot {
        root,
        text,
        attrs,
        links,
        elements_visited,
        text_nodes,
        hidden_nodes_skipped,
    }
}

fn resolve_opt(doc: &Document, h: Option<DecHandle>) -> Option<NodeId> {
    h.map(|h| {
        doc.resolve_wrapper_handle(h.wrapper())
            .expect("decoded handle must resolve")
    })
}

fn expected_own_text(doc: &Document, id: NodeId) -> String {
    match &doc.node(id).expect("node").data {
        dom::NodeData::Text(s) | dom::NodeData::Comment(s) => s.clone(),
        dom::NodeData::ProcessingInstruction { data, .. } => data.clone(),
        dom::NodeData::Doctype { name, .. } => name.clone(),
        _ => String::new(),
    }
}

fn expected_tag(doc: &Document, id: NodeId) -> String {
    match &doc.node(id).expect("node").data {
        dom::NodeData::Element(e) => e.tag_name.clone(),
        dom::NodeData::ProcessingInstruction { target, .. } => target.clone(),
        _ => String::new(),
    }
}

fn expected_attrs(doc: &Document, id: NodeId) -> Vec<(String, String)> {
    match &doc.node(id).expect("node").data {
        dom::NodeData::Element(e) => e
            .attrs
            .iter()
            .map(|a| (a.name.clone(), a.value.clone()))
            .collect(),
        _ => Vec::new(),
    }
}

fn expected_dom_type(doc: &Document, id: NodeId) -> u8 {
    use dom::NodeType::*;
    match doc.arena.node_type(id).expect("type") {
        Element => 1,
        Text => 3,
        ProcessingInstruction => 7,
        Comment => 8,
        Doctype => 10,
        DocumentFragment => 11,
        Vacant => 0,
    }
}

fn preorder_collect(doc: &Document, root: NodeId, out: &mut Vec<NodeId>) {
    out.push(root);
    let mut c = doc.first_child(root);
    while let Some(n) = c {
        preorder_collect(doc, n, out);
        c = doc.next_sibling(n);
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[test]
fn w430a_node_record_roundtrip_all_nodes() {
    let mut doc = parse_html(SAMPLE);
    let n = doc.arena.len();
    let mut buf = Vec::new();
    for i in 0..n {
        let id = NodeId(i as u32);
        if !doc.arena.is_live(id) {
            continue;
        }
        let ok = doc.payload_wrap_metadata(id, &mut buf);
        assert!(ok, "live node encodes");
        let f = frame(&buf);
        assert_eq!(f.version, PAYLOAD_VERSION);
        assert_eq!(f.kind, 1);
        assert_eq!(f.epoch, doc.mutation_epoch());
        let rec = &decode_nodes(DecFrame { body: f.body, ..f })[0];
        assert_eq!(rec.fields, RECORD_ALL);
        assert_eq!(rec.node_type, expected_dom_type(&doc, id), "node_type {id:?}");
        assert_eq!(rec.node_flags, doc.arena.flags(id).bits() as u8);
        assert_eq!(rec.wrapper_version, doc.wrapper_version(id));
        let h = rec.handle.expect("self handle");
        assert_eq!(resolve_opt(&doc, Some(h)), Some(id));
        assert_eq!(rec.tag.as_deref(), Some(expected_tag(&doc, id).as_str()));
        assert_eq!(
            rec.text.as_deref(),
            Some(expected_own_text(&doc, id).as_str())
        );
        assert_eq!(rec.attrs.as_ref().unwrap(), &expected_attrs(&doc, id));

        let parent = resolve_opt(&doc, rec.parent.unwrap());
        assert_eq!(parent, doc.parent(id), "parent of {id:?}");
        let prev = resolve_opt(&doc, rec.prev.unwrap());
        assert_eq!(prev, doc.prev_sibling(id), "prev of {id:?}");
        let next = resolve_opt(&doc, rec.next.unwrap());
        assert_eq!(next, doc.next_sibling(id), "next of {id:?}");
        let kids: Vec<NodeId> = rec
            .children
            .as_ref()
            .unwrap()
            .iter()
            .map(|&h| resolve_opt(&doc, h).expect("child handle"))
            .collect();
        assert_eq!(kids.as_slice(), doc.children(id).unwrap_or(&[]), "children of {id:?}");

        // Visibility flags: own inline bits + effective hidden subtree bit.
        let own = doc.arena.inline_visibility_flags(id) & 0x07;
        assert_eq!(rec.vis & 0x07, own, "own vis of {id:?}");
        assert_eq!(
            rec.vis & VIS_EFFECTIVE_HIDDEN != 0,
            doc.arena.is_inline_hidden_subtree(id),
            "effective hidden of {id:?}"
        );
    }
    // Handle minting is idempotent: a second pass produces identical bytes
    // for the same node when the document is unchanged.
    let a = doc.get_element_by_id("root").unwrap();
    doc.payload_wrap_metadata(a, &mut buf);
    let first = buf.clone();
    doc.payload_wrap_metadata(a, &mut buf);
    assert_eq!(first, buf, "deterministic encoding + idempotent handles");
}

#[test]
fn w430a_attr_and_mutation_epoch() {
    let mut doc = parse_html(SAMPLE);
    let root_el = doc.get_element_by_id("root").unwrap();
    let e0 = doc.mutation_epoch();
    let v0 = doc.wrapper_version(root_el);

    let mut buf = Vec::new();
    assert!(doc.payload_get_attr(root_el, "data-k", &mut buf));
    let f = frame(&buf);
    assert_eq!(f.kind, 3);
    assert_eq!(decode_attr(f), (true, "v".to_string()));
    assert!(!doc.payload_get_attr(root_el, "nope", &mut buf));
    assert_eq!(decode_attr(frame(&buf)), (false, String::new()));

    assert!(doc.payload_set_attr(root_el, "data-k", "v2", &mut buf));
    let f = frame(&buf);
    let (ok, ver) = decode_mutation_ack(f);
    assert!(ok);
    assert_eq!(ver, v0 + 1);
    assert_eq!(f.epoch, e0 + 1);
    assert_eq!(doc.mutation_epoch(), e0 + 1);
    assert_eq!(doc.wrapper_version(root_el), v0 + 1);

    assert!(doc.payload_get_attr(root_el, "data-k", &mut buf));
    assert_eq!(decode_attr(frame(&buf)), (true, "v2".to_string()));

    // Node record carries the bumped version and the new epoch.
    assert!(doc.payload_node_record(root_el, RECORD_ATTRS, &mut buf));
    let f = frame(&buf);
    assert_eq!(f.epoch, e0 + 1);
    let rec = decode_nodes(DecFrame { body: f.body, ..f }).remove(0);
    assert_eq!(rec.wrapper_version, v0 + 1);
    assert!(rec
        .attrs
        .unwrap()
        .iter()
        .any(|(k, v)| k == "data-k" && v == "v2"));

    assert!(doc.payload_remove_attr(root_el, "data-k", &mut buf));
    let f = frame(&buf);
    let (ok, ver2) = decode_mutation_ack(f);
    assert!(ok);
    assert_eq!(ver2, v0 + 2);
    assert_eq!(f.epoch, e0 + 2);
    assert!(!doc.payload_get_attr(root_el, "data-k", &mut buf));

    // Structural mutations bump the document epoch.
    let before = doc.mutation_epoch();
    let span = doc.create_element("span");
    doc.append_child(root_el, span).unwrap();
    assert_eq!(doc.mutation_epoch(), before + 1);
    let em = doc.create_element("em");
    doc.insert_before(root_el, em, Some(span)).unwrap();
    assert_eq!(doc.mutation_epoch(), before + 2);
    doc.remove_child(root_el, span).unwrap();
    assert_eq!(doc.mutation_epoch(), before + 3);

    // Failed mutation (dead node) writes ok=0 and leaves epoch unchanged.
    let epoch_before = doc.mutation_epoch();
    assert!(!doc.payload_set_attr(NodeId(9999), "x", "y", &mut buf));
    let f = frame(&buf);
    assert_eq!(decode_mutation_ack(f), (false, 0));
    assert_eq!(f.epoch, epoch_before);

    // Detached nodes keep handles; parent becomes null; free_node invalidates.
    let det = doc.get_element_by_id("det").unwrap();
    let h = doc.ensure_wrapper_handle(det).unwrap();
    doc.remove_child(root_el, det).unwrap();
    assert_eq!(doc.resolve_wrapper_handle(h), Some(det));
    assert!(doc.payload_wrap_metadata(det, &mut buf));
    let f2 = frame(&buf);
    let rec = decode_nodes(f2).remove(0);
    assert_eq!(rec.parent.unwrap(), None);
    assert_eq!(resolve_opt(&doc, rec.handle), Some(det));
    let new_epoch = doc.mutation_epoch();
    // det subtree = div#det > i > "inline" (3 slots).
    assert_eq!(doc.free_node(det), 3);
    assert_eq!(doc.resolve_wrapper_handle(h), None);
    assert!(doc.mutation_epoch() > new_epoch);
    assert!(!doc.payload_node_record(det, RECORD_ALL, &mut buf));
    assert!(buf.is_empty(), "dead node leaves buffer cleared");
    // Reused arena slot must not alias the old handle.
    let fresh = doc.create_element("section");
    assert_eq!(fresh, det, "arena slot recycled");
    let h2 = doc.ensure_wrapper_handle(fresh).unwrap();
    assert_ne!(h, h2);
    assert_eq!(doc.resolve_wrapper_handle(h), None);
    assert_eq!(doc.resolve_wrapper_handle(h2), Some(fresh));
}

#[test]
fn w430a_builders_parity_with_document_api() {
    let mut doc = parse_html(SAMPLE);
    doc.set_base_url_str("https://example.test/dir/page");
    let root_el = doc.document_element().unwrap();
    let body = doc.body().unwrap();
    let mut buf = Vec::new();

    // children slice
    assert!(doc.payload_children(body, &mut buf) >= 1);
    let f = frame(&buf);
    let hs = decode_handle_list(f);
    let kids: Vec<NodeId> = hs
        .iter()
        .map(|&h| resolve_opt(&doc, h).expect("child"))
        .collect();
    assert_eq!(kids.as_slice(), doc.children(body).unwrap());

    // parent / siblings / first / last (document siblings include whitespace
    // text nodes, so compare against the Document API directly)
    let first_li = doc.query_selector_all("li").unwrap()[0];
    let second_li = doc.query_selector_all("li").unwrap()[1];
    let ul = doc.parent(first_li).unwrap();
    let next1 = doc.next_sibling(first_li).unwrap();
    let prev2 = doc.prev_sibling(second_li).unwrap();
    let first_child = doc.first_child(ul).unwrap();
    let last_child = doc.last_child(ul).unwrap();
    assert!(doc.payload_parent(first_li, &mut buf).is_some());
    assert_eq!(resolve_opt(&doc, decode_handle(frame(&buf))), Some(ul));
    assert!(doc.payload_next_sibling(first_li, &mut buf).is_some());
    assert_eq!(resolve_opt(&doc, decode_handle(frame(&buf))), Some(next1));
    assert!(doc.payload_prev_sibling(second_li, &mut buf).is_some());
    assert_eq!(resolve_opt(&doc, decode_handle(frame(&buf))), Some(prev2));
    assert!(doc.payload_first_child(ul, &mut buf).is_some());
    assert_eq!(resolve_opt(&doc, decode_handle(frame(&buf))), Some(first_child));
    assert!(doc.payload_last_child(ul, &mut buf).is_some());
    assert_eq!(resolve_opt(&doc, decode_handle(frame(&buf))), Some(last_child));

    // ensure handle frame
    assert!(doc.payload_ensure_handle(ul, &mut buf).is_some());
    assert_eq!(resolve_opt(&doc, decode_handle(frame(&buf))), Some(ul));

    // selectors: all + first, inclusive and descendants-only, vs document API
    for sel in ["*", "li", "li.item", ".price", "a[href]", "div[hidden]", ".missing"] {
        let want: Vec<NodeId> = doc.query_selector_all(sel).unwrap();
        let n = doc
            .payload_query_selector_all(root_el, sel, false, &mut buf)
            .unwrap();
        assert_eq!(n, want.len(), "all count {sel}");
        let f = frame(&buf);
        assert_eq!(f.kind, 6);
        let got: Vec<NodeId> = decode_handle_list(f)
            .iter()
            .map(|&h| resolve_opt(&doc, h).expect("match"))
            .collect();
        assert_eq!(got, want, "all parity {sel}");

        let mut want_desc = Vec::new();
        doc.select_descendants_with(root_el, sel, |id| want_desc.push(id))
            .unwrap();
        let n2 = doc
            .payload_query_selector_all(root_el, sel, true, &mut buf)
            .unwrap();
        assert_eq!(n2, want_desc.len());
        let got2: Vec<NodeId> = decode_handle_list(frame(&buf))
            .iter()
            .map(|&h| resolve_opt(&doc, h).expect("match"))
            .collect();
        assert_eq!(got2, want_desc, "desc parity {sel}");

        let first = doc
            .payload_query_selector(root_el, sel, false, &mut buf)
            .unwrap()
            .map(|h| doc.resolve_wrapper_handle(h).unwrap());
        assert_eq!(first, want.first().copied(), "first parity {sel}");
        let f = frame(&buf);
        assert_eq!(f.kind, 5);
        assert_eq!(
            decode_handle(f).map(|h| doc.resolve_wrapper_handle(h.wrapper()).unwrap()),
            want.first().copied()
        );
    }
    assert!(doc
        .payload_query_selector_all(root_el, "div[", false, &mut buf)
        .is_err());
    assert!(buf.is_empty(), "selector error clears output");

    // text content: visible vs all
    for target in [body, ul, doc.query_selector_all("div[hidden]").unwrap()[0]] {
        let mut all = String::new();
        doc.text_content_into(target, &mut all);
        assert!(doc.payload_text_content(target, false, &mut buf));
        let f = frame(&buf);
        assert_eq!(f.kind, 7);
        let (vis_flag, s) = decode_text(f);
        assert!(!vis_flag);
        assert_eq!(s, all, "all text {target:?}");

        let mut vis = String::new();
        doc.collect_text_into(target, &mut vis);
        assert!(doc.payload_text_content(target, true, &mut buf));
        let (vis_flag, s) = decode_text(frame(&buf));
        assert!(vis_flag);
        assert_eq!(s, vis, "visible text {target:?}");
    }

    // subtree batch: count + pre-order parity + per-record equality
    for root in [body, root_el] {
        let mut want = Vec::new();
        preorder_collect(&doc, root, &mut want);
        let n = doc.payload_subtree(root, RECORD_ALL, &mut buf);
        assert_eq!(n, want.len());
        let f = frame(&buf);
        assert_eq!(f.kind, 2);
        let recs = decode_nodes(f);
        assert_eq!(recs.len(), want.len());
        for (rec, &id) in recs.iter().zip(want.iter()) {
            assert_eq!(resolve_opt(&doc, rec.handle), Some(id));
            assert_eq!(rec.node_type, expected_dom_type(&doc, id));
            assert_eq!(rec.wrapper_version, doc.wrapper_version(id));
            // compare against single-node record (same fields/bytes after header)
            let mut single = Vec::new();
            assert!(doc.payload_node_record(id, RECORD_ALL, &mut single));
            let sf = frame(&single);
            let srec = decode_nodes(DecFrame { body: sf.body, ..sf }).remove(0);
            assert_eq!(rec, &srec, "batch record equals single record for {id:?}");
        }
        // detached subtree support
        let frag = doc.create_fragment();
        let a = doc.create_element("x");
        let b = doc.create_text("fragtext");
        doc.append_child(frag, a).unwrap();
        doc.append_child(frag, b).unwrap();
        let n = doc.payload_subtree(frag, RECORD_ALL, &mut buf);
        assert_eq!(n, 3);
        let recs = decode_nodes(frame(&buf));
        assert_eq!(recs.len(), 3);
        assert_eq!(recs[2].text.as_deref(), Some("fragtext"));
    }
}

#[test]
fn w430a_extraction_roundtrip_lossless() {
    let mut doc = parse_html(SAMPLE);
    doc.set_base_url_str("https://example.test/dir/page");
    let body = doc.body().unwrap();
    let root_el = doc.document_element().unwrap();
    let hidden = doc.query_selector_all("div[hidden]").unwrap()[0];
    let mut buf = Vec::new();

    let option_matrix = [
        ExtractionOptions::default(),
        ExtractionOptions {
            include_text: false,
            ..Default::default()
        },
        ExtractionOptions {
            include_attrs: false,
            ..Default::default()
        },
        ExtractionOptions {
            include_links: false,
            ..Default::default()
        },
        ExtractionOptions {
            only_visible: false,
            ..Default::default()
        },
        ExtractionOptions {
            include_text: true,
            include_attrs: true,
            include_links: false,
            only_visible: false,
        },
        ExtractionOptions {
            include_text: false,
            include_attrs: false,
            include_links: true,
            only_visible: true,
        },
    ];
    for opts in option_matrix {
        for root in [root_el, body, hidden] {
            let want = doc.extraction_snapshot_with(root, &opts);
            assert!(doc.payload_extraction(root, &opts, &mut buf));
            let f = frame(&buf);
            assert_eq!(f.version, PAYLOAD_VERSION);
            assert_eq!(f.epoch, doc.mutation_epoch());
            let got = decode_extraction(f);
            assert_eq!(got, want, "lossless extraction root={root:?} opts={opts:?}");
        }
    }

    // Detached fragment extraction
    let frag = doc.create_fragment();
    let a = doc.create_element("a");
    assert!(doc.set_attribute(a, "href", "/rel"));
    let t = doc.create_text("link text");
    doc.append_child(a, t).unwrap();
    doc.append_child(frag, a).unwrap();
    let opts = ExtractionOptions::default();
    let want = doc.extraction_snapshot_with(frag, &opts);
    assert!(doc.payload_extraction(frag, &opts, &mut buf));
    assert_eq!(decode_extraction(frame(&buf)), want);

    // Dead root
    let dead = NodeId(99999);
    assert!(!doc.payload_extraction(dead, &opts, &mut buf));
    assert!(buf.is_empty());
}

#[test]
fn w430a_traversal_cursors_and_handle_safety() {
    let mut doc = parse_html(SAMPLE);
    let body = doc.body().unwrap();
    let root_el = doc.document_element().unwrap();

    // Lazy: children_existing_handles_into must not mint handles.
    let mut existing = Vec::new();
    let before = doc.wrapper_live_count();
    let n = doc.children_existing_handles_into(body, &mut existing);
    assert_eq!(n, 0, "no handles minted yet");
    assert_eq!(doc.wrapper_live_count(), before);
    assert!(existing.is_empty());

    // children_handles_into appends, reuses caller Vec, mints idempotently.
    let mut hs: Vec<WrapperHandle> = Vec::new();
    let n1 = doc.children_handles_into(body, &mut hs);
    assert_eq!(n1, doc.children(body).unwrap().len());
    let resolved: Vec<NodeId> = hs
        .iter()
        .map(|&h| doc.resolve_wrapper_handle(h).unwrap())
        .collect();
    assert_eq!(resolved.as_slice(), doc.children(body).unwrap());
    let cap = hs.capacity();
    hs.clear();
    let n2 = doc.children_handles_into(body, &mut hs);
    assert_eq!(n2, n1);
    assert!(hs.capacity() >= cap);
    // existing now sees the minted handles without new ones.
    let mut existing2 = Vec::new();
    let n3 = doc.children_existing_handles_into(body, &mut existing2);
    assert_eq!(n3, n1);
    assert_eq!(existing2, hs);

    // Only minted nodes have handles: a fresh doc mints one on demand.
    let mut doc2 = parse_html(SAMPLE);
    let li = doc2.query_selector_all("li").unwrap()[0];
    let want_sib = doc2.next_sibling(li).unwrap();
    let h = doc2.next_sibling_handle(li).unwrap();
    assert_eq!(doc2.resolve_wrapper_handle(h), Some(want_sib));
    assert_eq!(doc2.wrapper_live_count(), 1);

    // Iterators (children, siblings forward/reverse, preorder): collect
    // handles first (iterator mutably borrows the doc), then resolve.
    let chs: Vec<WrapperHandle> = doc.children_handle_iter(body).collect();
    let child_iter: Vec<NodeId> = chs
        .iter()
        .map(|&h| doc.resolve_wrapper_handle(h).unwrap())
        .collect();
    assert_eq!(child_iter.as_slice(), doc.children(body).unwrap());

    let lis = doc.query_selector_all("li").unwrap();
    let first_li = lis[0];
    let last_li = *lis.last().unwrap();
    let mut want_fwd = Vec::new();
    let mut c = doc.next_sibling(first_li);
    while let Some(n) = c {
        want_fwd.push(n);
        c = doc.next_sibling(n);
    }
    let mut want_rev = Vec::new();
    let mut c = doc.prev_sibling(last_li);
    while let Some(n) = c {
        want_rev.push(n);
        c = doc.prev_sibling(n);
    }
    let fhs: Vec<WrapperHandle> = doc.next_sibling_handle_iter(first_li).collect();
    let fwd: Vec<NodeId> = fhs
        .iter()
        .map(|&h| doc.resolve_wrapper_handle(h).unwrap())
        .collect();
    assert_eq!(fwd, want_fwd);
    let rhs: Vec<WrapperHandle> = doc.prev_sibling_handle_iter(last_li).collect();
    let rev: Vec<NodeId> = rhs
        .iter()
        .map(|&h| doc.resolve_wrapper_handle(h).unwrap())
        .collect();
    assert_eq!(rev, want_rev);
    // Manual chain via next_sibling_handle matches the iterator.
    let mut chain = Vec::new();
    let mut cur = doc.next_sibling_handle(first_li);
    while let Some(h) = cur {
        let id = doc.resolve_wrapper_handle(h).unwrap();
        chain.push(id);
        cur = doc.next_sibling_handle(id);
    }
    assert_eq!(chain, want_fwd);

    let phs: Vec<WrapperHandle> = doc.preorder_handle_iter(body).collect();
    let pre: Vec<NodeId> = phs
        .iter()
        .map(|&h| doc.resolve_wrapper_handle(h).unwrap())
        .collect();
    let mut want_pre = Vec::new();
    preorder_collect(&doc, body, &mut want_pre);
    assert_eq!(pre, want_pre);

    // Generation safety through the traversal API: release/retire a child and
    // ensure the old handle is stale while the iterator yields a fresh one.
    let a = doc.create_element("div");
    doc.append_child(root_el, a).unwrap();
    let h_old = doc.ensure_wrapper_handle(a).unwrap();
    assert!(doc.release_wrapper_handle(h_old));
    let h_new = doc.ensure_wrapper_handle(a).unwrap();
    assert_eq!(h_new.slot(), h_old.slot());
    assert_ne!(h_new.generation(), h_old.generation());
    assert_eq!(doc.resolve_wrapper_handle(h_old), None);
    assert_eq!(doc.resolve_wrapper_handle(h_new), Some(a));
    // Detach then free: iterator over remaining children skips nothing stale.
    doc.remove_child(root_el, a).unwrap();
    assert_eq!(doc.resolve_wrapper_handle(h_new), Some(a));
    assert_eq!(doc.free_node(a), 1);
    assert_eq!(doc.resolve_wrapper_handle(h_new), None);
    let khs: Vec<WrapperHandle> = doc.children_handle_iter(root_el).collect();
    let kids_after: Vec<NodeId> = khs
        .iter()
        .map(|&h| doc.resolve_wrapper_handle(h).unwrap())
        .collect();
    assert!(!kids_after.contains(&a));

    // parse_html_fragment helper sanity for detached fragment traversal
    let mut frag_doc = parse_html_fragment("<p>a</p><p>b</p>", "div");
    let mut iterated = 0usize;
    for i in 0..frag_doc.arena.len() {
        let id = NodeId(i as u32);
        if frag_doc.arena.is_live(id) {
            iterated = frag_doc.preorder_handle_iter(id).count();
            break;
        }
    }
    assert!(iterated > 0, "fragment traversal yields handles");
}

#[test]
fn w430a_buffer_reuse_and_dead_nodes() {
    let mut doc = parse_html(SAMPLE);
    let body = doc.body().unwrap();
    let mut buf = Vec::with_capacity(4096);
    assert!(doc.payload_wrap_metadata(body, &mut buf));
    let first = buf.clone();
    let cap = buf.capacity();
    assert!(doc.payload_wrap_metadata(body, &mut buf));
    assert_eq!(buf, first);
    assert_eq!(buf.capacity(), cap, "warm encode reuses buffer capacity");

    // Subtree encode into the same buffer also reuses capacity.
    let n = doc.payload_subtree(body, RECORD_ALL, &mut buf);
    assert!(n > 0);
    let cap2 = buf.capacity();
    let sub1 = buf.clone();
    let n2 = doc.payload_subtree(body, RECORD_ALL, &mut buf);
    assert_eq!(n, n2);
    assert_eq!(buf, sub1);
    assert_eq!(buf.capacity(), cap2);

    // Dead node builders
    assert!(!doc.payload_wrap_metadata(NodeId(123456), &mut buf));
    assert!(buf.is_empty());
    assert!(!doc.payload_text_content(NodeId(123456), false, &mut buf));
    let f = frame(&buf);
    assert_eq!(decode_text(DecFrame { body: f.body, ..f }), (false, String::new()));
    assert_eq!(doc.payload_children(NodeId(123456), &mut buf), 0);
    assert!(decode_handle_list(frame(&buf)).is_empty());
    assert_eq!(doc.payload_parent(NodeId(123456), &mut buf), None);
    assert_eq!(decode_handle(frame(&buf)), None);
    assert!(doc.payload_ensure_handle(NodeId(123456), &mut buf).is_none());
    assert_eq!(decode_handle(frame(&buf)), None);
}

#[test]
fn w430a_hn_fixture_roundtrip_if_present() {
    let Ok(html) = std::fs::read_to_string("/tmp/opencode/w400a-hn.html") else {
        return;
    };
    let mut doc = parse_html(&html);
    let root = doc.document_element().unwrap();
    let body = doc.body().unwrap();
    let opts = ExtractionOptions::default();
    let want = doc.extraction_snapshot_with(root, &opts);
    let mut buf = Vec::new();
    assert!(doc.payload_extraction(root, &opts, &mut buf));
    assert_eq!(decode_extraction(frame(&buf)), want);

    let n = doc.payload_subtree(body, RECORD_ALL, &mut buf);
    let recs = decode_nodes(frame(&buf));
    assert_eq!(n, recs.len());
    // Every decoded handle resolves back to its node (no stale handles).
    let mut live_seen = 0usize;
    for rec in &recs {
        if let Some(h) = rec.handle {
            assert!(doc.resolve_wrapper_handle(h.wrapper()).is_some());
            live_seen += 1;
        }
    }
    assert_eq!(live_seen, recs.len());
}
