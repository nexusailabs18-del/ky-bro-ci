//! KYVELIX-W485A — DomHostAdapter tests: every op, stale handles, event
//! dispatch order, journal drain, parity with direct ScriptDom calls.

use dom::host_adapter::{DomHostAdapter, DomOp, DomStatus};
use dom::script_dom::{ScriptDom, ScriptEvent};
use dom::{parse_html, WrapperHandle};
use std::sync::{Arc, Mutex};

// ---------------------------------------------------------------------------
// Request encoder / reply decoder (mirrors W430A wire format)
// ---------------------------------------------------------------------------

fn put_uvarint(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push((v as u8) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}
fn put_str(out: &mut Vec<u8>, s: &str) {
    put_uvarint(out, s.len() as u64);
    out.extend_from_slice(s.as_bytes());
}
fn put_handle(out: &mut Vec<u8>, h: Option<WrapperHandle>) {
    match h {
        Some(h) if h.is_valid() => {
            put_uvarint(out, h.slot() as u64 + 1);
            put_uvarint(out, h.generation() as u64);
        }
        _ => out.push(0),
    }
}
fn put_opt_str(out: &mut Vec<u8>, s: Option<&str>) {
    match s {
        Some(s) => {
            out.push(1);
            put_str(out, s);
        }
        None => {
            out.push(0);
            put_str(out, "");
        }
    }
}

struct R<'a> {
    b: &'a [u8],
    p: usize,
}
impl<'a> R<'a> {
    fn new(b: &'a [u8]) -> Self {
        Self { b, p: 0 }
    }
    fn rem(&self) -> usize {
        self.b.len().saturating_sub(self.p)
    }
    fn u8(&mut self) -> u8 {
        let v = *self.b.get(self.p).expect("eof u8");
        self.p += 1;
        v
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
    fn u32le(&mut self) -> u32 {
        let b = self.b.get(self.p..self.p + 4).expect("eof u32");
        self.p += 4;
        u32::from_le_bytes([b[0], b[1], b[2], b[3]])
    }
    fn str(&mut self) -> String {
        let len = self.uvarint() as usize;
        let bytes = self.b.get(self.p..self.p + len).expect("eof str");
        self.p += len;
        String::from_utf8(bytes.to_vec()).expect("utf8")
    }
    fn opt_handle(&mut self) -> Option<WrapperHandle> {
        let slot1 = self.uvarint();
        if slot1 == 0 {
            return None;
        }
        let gen = self.uvarint();
        Some(WrapperHandle::new((slot1 - 1) as u32, gen as u32))
    }
    fn handle(&mut self) -> WrapperHandle {
        self.opt_handle().expect("handle present")
    }
    fn finish(&self) {
        assert_eq!(self.rem(), 0, "trailing bytes");
    }
}

struct Frame<'a> {
    kind: u8,
    epoch: u32,
    body: &'a [u8],
}
fn frame(buf: &[u8]) -> Frame<'_> {
    assert!(buf.len() >= 5, "short frame");
    assert_eq!(&buf[0..2], b"KP", "magic");
    assert_eq!(buf[2], 1, "version");
    let kind = buf[3];
    let mut r = R::new(&buf[4..]);
    let epoch = r.uvarint() as u32;
    Frame {
        kind,
        epoch,
        body: &buf[4 + r.p..],
    }
}
fn dec_bool(f: &Frame<'_>) -> bool {
    assert_eq!(f.kind, 9, "Bool kind");
    let mut r = R::new(f.body);
    let v = r.u8() != 0;
    r.finish();
    v
}
fn dec_number(f: &Frame<'_>) -> u64 {
    assert_eq!(f.kind, 10, "Number kind");
    let mut r = R::new(f.body);
    let v = r.uvarint();
    r.finish();
    v
}
fn dec_string(f: &Frame<'_>) -> Option<String> {
    assert_eq!(f.kind, 11, "String kind");
    let mut r = R::new(f.body);
    let present = r.u8() != 0;
    let s = r.str();
    r.finish();
    if present {
        Some(s)
    } else {
        None
    }
}
fn dec_status(f: &Frame<'_>) -> (bool, u64) {
    assert_eq!(f.kind, 12, "Status kind");
    let mut r = R::new(f.body);
    let ok = r.u8() != 0;
    let detail = r.uvarint();
    r.finish();
    (ok, detail)
}
fn dec_node_id(f: &Frame<'_>) -> Option<u32> {
    assert_eq!(f.kind, 13, "NodeId kind");
    let mut r = R::new(f.body);
    let present = r.u8() != 0;
    let n = r.uvarint() as u32;
    r.finish();
    if present {
        Some(n)
    } else {
        None
    }
}
fn dec_handle(f: &Frame<'_>) -> Option<WrapperHandle> {
    assert_eq!(f.kind, 5, "Handle kind");
    let mut r = R::new(f.body);
    let present = r.u8() != 0;
    let h = if present { r.opt_handle() } else { None };
    r.finish();
    h
}
fn dec_handle_list(f: &Frame<'_>) -> Vec<WrapperHandle> {
    assert_eq!(f.kind, 6, "HandleList kind");
    let mut r = R::new(f.body);
    let n = r.u32le() as usize;
    let mut out = Vec::with_capacity(n);
    for _ in 0..n {
        out.push(r.handle());
    }
    r.finish();
    out
}
fn dec_attr(f: &Frame<'_>) -> Option<String> {
    assert_eq!(f.kind, 3, "Attr kind");
    let mut r = R::new(f.body);
    let present = r.u8() != 0;
    let s = r.str();
    r.finish();
    if present {
        Some(s)
    } else {
        None
    }
}
fn dec_text(f: &Frame<'_>) -> (bool, String) {
    assert_eq!(f.kind, 7, "Text kind");
    let mut r = R::new(f.body);
    let vis = r.u8() != 0;
    let len = r.u32le() as usize;
    let bytes = r.b.get(r.p..r.p + len).expect("text bytes");
    r.p += len;
    r.finish();
    (vis, String::from_utf8(bytes.to_vec()).unwrap())
}
fn dec_drain(f: &Frame<'_>) -> (bool, u64, u64, u64, u64, u64, u32, u32) {
    assert_eq!(f.kind, 12, "Status kind");
    let mut r = R::new(f.body);
    let clean = r.u8() != 0;
    let ops = r.uvarint();
    let applied = r.uvarint();
    let dropped = r.uvarint();
    let failed = r.uvarint();
    let noop = r.uvarint();
    let start = r.uvarint() as u32;
    let end = r.uvarint() as u32;
    r.finish();
    (clean, ops, applied, dropped, failed, noop, start, end)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Rec {
    flags: u8,
    node_type: u8,
    version: u64,
    handle: WrapperHandle,
    tag: Option<String>,
    text: Option<String>,
    attrs: Vec<(String, String)>,
    parent: Option<WrapperHandle>,
    prev: Option<WrapperHandle>,
    next: Option<WrapperHandle>,
    children: Vec<WrapperHandle>,
}
fn dec_record(r: &mut R<'_>) -> Rec {
    let flags = r.u8();
    let node_type = r.u8();
    let _node_flags = r.u8();
    let _vis = r.u8();
    let version = r.uvarint();
    let handle = r.handle();
    let tag = if flags & 1 != 0 { Some(r.str()) } else { None };
    let text = if flags & 2 != 0 { Some(r.str()) } else { None };
    let mut attrs = Vec::new();
    if flags & 4 != 0 {
        let n = r.uvarint() as usize;
        for _ in 0..n {
            attrs.push((r.str(), r.str()));
        }
    }
    let parent = if flags & 8 != 0 { r.opt_handle() } else { None };
    let prev = if flags & 16 != 0 { r.opt_handle() } else { None };
    let next = if flags & 32 != 0 { r.opt_handle() } else { None };
    let mut children = Vec::new();
    if flags & 64 != 0 {
        let n = r.uvarint() as usize;
        for _ in 0..n {
            children.push(r.handle());
        }
    }
    Rec {
        flags,
        node_type,
        version,
        handle,
        tag,
        text,
        attrs,
        parent,
        prev,
        next,
        children,
    }
}
fn dec_node(f: &Frame<'_>) -> Rec {
    assert_eq!(f.kind, 1, "Node kind");
    let mut r = R::new(f.body);
    let rec = dec_record(&mut r);
    r.finish();
    rec
}
fn dec_node_batch(f: &Frame<'_>) -> Vec<Rec> {
    assert_eq!(f.kind, 2, "NodeBatch kind");
    let mut r = R::new(f.body);
    let n = r.u32le() as usize;
    let mut out = Vec::with_capacity(n);
    for _ in 0..n {
        out.push(dec_record(&mut r));
    }
    r.finish();
    out
}

// ---------------------------------------------------------------------------
// Fixture + dispatch helpers
// ---------------------------------------------------------------------------

const HTML: &str = "<!DOCTYPE html><html><head><title>W485A</title></head><body>\
<div id='root' class='wrap main' data-k='v'>\
  <p id='p1' class='item'>hello <span id='s1'>world</span></p>\
  <p id='p2' class='item special'>second</p>\
  <a id='link' href='/a'>One</a>\
  <input id='input' name='q' value='x'>\
</div></body></html>";

fn adapter() -> DomHostAdapter {
    DomHostAdapter::new(parse_html(HTML))
}

fn call(a: &DomHostAdapter, op: DomOp, payload: &[u8]) -> (DomStatus, Vec<u8>) {
    let mut out = Vec::new();
    let st = a.dispatch(op, payload, &mut out);
    (st, out)
}
fn ok(a: &DomHostAdapter, op: DomOp, payload: &[u8]) -> Vec<u8> {
    let (st, out) = call(a, op, payload);
    assert_eq!(st, DomStatus::Ok, "op {:?} failed: {:?}", op, st);
    out
}
fn enc_handle(h: WrapperHandle) -> Vec<u8> {
    let mut p = Vec::new();
    put_handle(&mut p, Some(h));
    p
}
fn enc_handle_str(h: WrapperHandle, s: &str) -> Vec<u8> {
    let mut p = enc_handle(h);
    put_str(&mut p, s);
    p
}
fn enc_handle_str_str(h: WrapperHandle, a: &str, b: &str) -> Vec<u8> {
    let mut p = enc_handle(h);
    put_str(&mut p, a);
    put_str(&mut p, b);
    p
}
fn enc_str(s: &str) -> Vec<u8> {
    let mut p = Vec::new();
    put_str(&mut p, s);
    p
}
fn enc_u64(v: u64) -> Vec<u8> {
    let mut p = Vec::new();
    put_uvarint(&mut p, v);
    p
}
fn ensure(a: &DomHostAdapter, node: u32) -> WrapperHandle {
    let out = ok(a, DomOp::Ensure, &enc_u64(node as u64));
    dec_handle(&frame(&out)).expect("handle")
}
fn by_id(a: &DomHostAdapter, id: &str) -> WrapperHandle {
    let out = ok(a, DomOp::GetElementById, &enc_str(id));
    dec_handle(&frame(&out)).expect("element")
}

// ---------------------------------------------------------------------------
// 1. W424A bridge read ops
// ---------------------------------------------------------------------------

#[test]
fn w485a_bridge_read_ops() {
    let a = adapter();
    let root_out = ok(&a, DomOp::Root, &[]);
    let root = dec_handle(&frame(&root_out)).expect("root handle");
    let root_node = dec_node_id(&frame(&ok(&a, DomOp::Resolve, &enc_handle(root)))).unwrap();
    assert_eq!(ensure(&a, root_node), root, "ensure is idempotent");
    assert!(dec_number(&frame(&ok(&a, DomOp::Live, &[]))) >= 1);
    assert_eq!(dec_number(&frame(&ok(&a, DomOp::Version, &enc_handle(root)))), 0);
    assert_eq!(dec_number(&frame(&ok(&a, DomOp::NodeType, &enc_handle(root)))), 1);
    assert_eq!(
        dec_string(&frame(&ok(&a, DomOp::Tag, &enc_handle(root)))).as_deref(),
        Some("html")
    );

    let div = by_id(&a, "root");
    assert_eq!(
        dec_string(&frame(&ok(&a, DomOp::LocalName, &enc_handle(div)))).as_deref(),
        Some("div")
    );
    assert_eq!(
        dec_string(&frame(&ok(&a, DomOp::NodeName, &enc_handle(div)))).as_deref(),
        Some("DIV")
    );
    assert_eq!(
        dec_attr(&frame(&ok(&a, DomOp::Attr, &enc_handle_str(div, "data-k")))).as_deref(),
        Some("v")
    );
    assert_eq!(
        dec_attr(&frame(&ok(&a, DomOp::Attr, &enc_handle_str(div, "missing")))),
        None
    );
    let attrs = dec_node(&frame(&ok(&a, DomOp::Attrs, &enc_handle(div))));
    assert_eq!(attrs.node_type, 1);
    assert!(attrs.attrs.contains(&("id".to_string(), "root".to_string())));
    assert!(attrs.attrs.contains(&("class".to_string(), "wrap main".to_string())));
    assert!(attrs.attrs.contains(&("data-k".to_string(), "v".to_string())));

    let p1 = by_id(&a, "p1");
    let p2 = by_id(&a, "p2");
    let link = by_id(&a, "link");
    let input = by_id(&a, "input");
    assert_eq!(dec_handle(&frame(&ok(&a, DomOp::Parent, &enc_handle(p1)))), Some(div));
    assert_eq!(dec_handle(&frame(&ok(&a, DomOp::FirstChild, &enc_handle(div)))), Some(p1));
    assert_eq!(dec_handle(&frame(&ok(&a, DomOp::LastChild, &enc_handle(div)))), Some(input));
    assert_eq!(dec_handle(&frame(&ok(&a, DomOp::NextSibling, &enc_handle(p1)))), Some(p2));
    assert_eq!(dec_handle(&frame(&ok(&a, DomOp::PrevSibling, &enc_handle(p2)))), Some(p1));
    let kids = dec_handle_list(&frame(&ok(&a, DomOp::Children, &enc_handle(div))));
    assert_eq!(kids, vec![p1, p2, link, input]);

    let mut sel = enc_handle(div);
    put_str(&mut sel, "p.item");
    sel.push(0);
    let hits = dec_handle_list(&frame(&ok(&a, DomOp::Select, &sel)));
    assert_eq!(hits, vec![p1, p2]);
    let mut sel_root = enc_handle(div);
    put_str(&mut sel_root, "div");
    sel_root.push(0);
    assert_eq!(dec_handle_list(&frame(&ok(&a, DomOp::Select, &sel_root))), vec![div]);
    let mut sel_desc = enc_handle(div);
    put_str(&mut sel_desc, "div");
    sel_desc.push(1);
    assert!(dec_handle_list(&frame(&ok(&a, DomOp::Select, &sel_desc))).is_empty());

    // Text (textContent vs innerText) parity with direct ScriptDom.
    let direct = ScriptDom::new(parse_html(HTML));
    let d_div = direct.get_element_by_id("root").unwrap();
    let (vis, text) = dec_text(&frame(&ok(&a, DomOp::Text, &{
        let mut p = enc_handle(div);
        p.push(0);
        p
    })));
    assert!(!vis);
    assert_eq!(text, direct.text_content(d_div).unwrap());
    let (vis2, text2) = dec_text(&frame(&ok(&a, DomOp::Text, &{
        let mut p = enc_handle(div);
        p.push(1);
        p
    })));
    assert!(vis2);
    // KYVELIX-W758A: the `Text` payload's visible variant is the
    // *inline-visible concatenation* (`collect_text_into`, unchanged
    // contract), while `innerText` is now the Chrome rendered-text
    // collection (block line breaks, `<script>`/`<style>` excluded). The two
    // intentionally differ, so the bridge is pinned to the payload contract.
    assert_eq!(text2, "hello worldsecondOne");
    assert_eq!(direct.inner_text(d_div).unwrap(), "hello world\n\nsecond\n\nOne");

    // WrapMetadata / Subtree.
    let body = dec_handle(&frame(&ok(&a, DomOp::Body, &[]))).unwrap();
    let meta = dec_node(&frame(&ok(&a, DomOp::WrapMetadata, &enc_handle(div))));
    assert_eq!(meta.flags, 127);
    assert_eq!(meta.tag.as_deref(), Some("div"));
    assert_eq!(meta.parent, Some(body));
    assert_eq!(meta.children, vec![p1, p2, link, input]);
    let mut sub = enc_handle(div);
    sub.push(127);
    let batch = dec_node_batch(&frame(&ok(&a, DomOp::Subtree, &sub)));
    assert!(batch.len() > 4);
    assert_eq!(batch[0].handle, div);

    // Bulk extraction parity with direct payload_extraction.
    let mut bulk = enc_handle(div);
    bulk.extend_from_slice(&(1u32 | 2 | 4 | 8).to_le_bytes());
    let out = ok(&a, DomOp::Bulk, &bulk);
    let f = frame(&out);
    assert_eq!(f.kind, 8, "Extraction kind");
    let mut direct_buf = Vec::new();
    let opts = dom::ExtractionOptions {
        include_text: true,
        include_attrs: true,
        include_links: true,
        only_visible: true,
    };
    direct
        .document()
        .payload_extraction(direct.resolve(d_div).unwrap(), &opts, &mut direct_buf);
    assert_eq!(out, direct_buf);

    // Release / prune / live.
    let live_before = dec_number(&frame(&ok(&a, DomOp::Live, &[])));
    assert!(dec_bool(&frame(&ok(&a, DomOp::Release, &enc_handle(p2)))));
    assert!(!dec_bool(&frame(&ok(&a, DomOp::Release, &enc_handle(p2)))));
    assert_eq!(dec_number(&frame(&ok(&a, DomOp::Live, &[]))), live_before - 1);
    assert_eq!(dec_node_id(&frame(&ok(&a, DomOp::Resolve, &enc_handle(p2)))), None);
    let _ = dec_number(&frame(&ok(&a, DomOp::Prune, &[])));
}

// ---------------------------------------------------------------------------
// 2. Journal mutations + drain
// ---------------------------------------------------------------------------

#[test]
fn w485a_mutations_and_drain() {
    let a = adapter();
    let div = by_id(&a, "root");
    let p1 = by_id(&a, "p1");
    let p2 = by_id(&a, "p2");

    // set/remove attr
    let seq = dec_number(&frame(&ok(&a, DomOp::SetAttr, &enc_handle_str_str(p1, "data-x", "1"))));
    assert!(seq >= 1);
    assert_eq!(dec_number(&frame(&ok(&a, DomOp::JournalPending, &[]))), 1);
    assert!(dec_bool(&frame(&ok(&a, DomOp::NeedsDrain, &[]))));
    assert_eq!(dec_attr(&frame(&ok(&a, DomOp::Attr, &enc_handle_str(p1, "data-x")))), None);
    let drain = ok(&a, DomOp::Drain, &[]);
    assert!(frame(&drain).epoch >= 1);
    let (clean, ops, applied, dropped, failed, _noop, _s, _e) = dec_drain(&frame(&drain));
    assert!(clean && ops >= 1 && applied >= 1 && dropped == 0 && failed == 0);
    assert_eq!(
        dec_attr(&frame(&ok(&a, DomOp::Attr, &enc_handle_str(p1, "data-x")))).as_deref(),
        Some("1")
    );
    ok(&a, DomOp::RemoveAttr, &enc_handle_str(p1, "data-x"));
    ok(&a, DomOp::Drain, &[]);
    assert_eq!(dec_attr(&frame(&ok(&a, DomOp::Attr, &enc_handle_str(p1, "data-x")))), None);

    // textContent / innerText / nodeValue
    ok(&a, DomOp::SetTextContent, &enc_handle_str(p2, "changed"));
    ok(&a, DomOp::Drain, &[]);
    assert_eq!(
        dec_text(&frame(&ok(&a, DomOp::Text, &{
            let mut p = enc_handle(p2);
            p.push(0);
            p
        })))
        .1,
        "changed"
    );
    ok(&a, DomOp::SetInnerText, &enc_handle_str(p2, "inner"));
    ok(&a, DomOp::Drain, &[]);
    assert_eq!(
        dec_text(&frame(&ok(&a, DomOp::Text, &{
            let mut p = enc_handle(p2);
            p.push(1);
            p
        })))
        .1,
        "inner"
    );
    let text_node = dec_handle(&frame(&ok(&a, DomOp::FirstChild, &enc_handle(p1)))).unwrap();
    assert_eq!(dec_number(&frame(&ok(&a, DomOp::NodeType, &enc_handle(text_node)))), 3);
    ok(&a, DomOp::SetNodeValue, &enc_handle_str(text_node, "hi "));
    ok(&a, DomOp::Drain, &[]);
    assert_eq!(
        dec_string(&frame(&ok(&a, DomOp::NodeValue, &enc_handle(text_node)))).as_deref(),
        Some("hi ")
    );

    // classList
    ok(&a, DomOp::ClassListAdd, &enc_handle_str(p2, "new"));
    ok(&a, DomOp::Drain, &[]);
    assert!(dec_bool(&frame(&ok(&a, DomOp::ClassListContains, &enc_handle_str(p2, "new")))));
    assert_eq!(
        dec_string(&frame(&ok(&a, DomOp::ClassListValue, &enc_handle(p2)))).as_deref(),
        Some("item special new")
    );
    assert_eq!(dec_number(&frame(&ok(&a, DomOp::ClassListLength, &enc_handle(p2)))), 3);
    assert_eq!(
        dec_string(&frame(&ok(&a, DomOp::ClassListItem, &{
            let mut p = enc_handle(p2);
            put_uvarint(&mut p, 1);
            p
        })))
        .as_deref(),
        Some("special")
    );
    ok(&a, DomOp::ClassListRemove, &enc_handle_str(p2, "special"));
    ok(&a, DomOp::Drain, &[]);
    let mut toggle_on = enc_handle_str(p2, "t");
    toggle_on.push(0);
    toggle_on.push(0);
    ok(&a, DomOp::ClassListToggle, &toggle_on);
    ok(&a, DomOp::Drain, &[]);
    assert!(dec_bool(&frame(&ok(&a, DomOp::ClassListContains, &enc_handle_str(p2, "t")))));
    let mut toggle_off = enc_handle_str(p2, "t");
    toggle_off.push(1);
    toggle_off.push(0);
    ok(&a, DomOp::ClassListToggle, &toggle_off);
    ok(&a, DomOp::Drain, &[]);
    assert!(!dec_bool(&frame(&ok(&a, DomOp::ClassListContains, &enc_handle_str(p2, "t")))));
    ok(&a, DomOp::ClassListReplace, &enc_handle_str_str(p2, "new", "renamed"));
    ok(&a, DomOp::Drain, &[]);
    assert!(dec_bool(&frame(&ok(&a, DomOp::ClassListContains, &enc_handle_str(p2, "renamed")))));
    ok(&a, DomOp::SetClassListValue, &enc_handle_str(p2, "a b"));
    ok(&a, DomOp::Drain, &[]);
    assert_eq!(
        dec_string(&frame(&ok(&a, DomOp::ClassListValue, &enc_handle(p2)))).as_deref(),
        Some("a b")
    );

    // style
    let mut sp = enc_handle_str_str(p1, "color", "red");
    put_opt_str(&mut sp, None);
    ok(&a, DomOp::StyleSetProperty, &sp);
    ok(&a, DomOp::Drain, &[]);
    assert_eq!(
        dec_string(&frame(&ok(&a, DomOp::StyleGetProperty, &enc_handle_str(p1, "color")))).as_deref(),
        Some("red")
    );
    assert!(dec_string(&frame(&ok(&a, DomOp::StyleGetCssText, &enc_handle(p1))))
        .unwrap()
        .contains("color: red"));
    ok(&a, DomOp::StyleSetCssText, &enc_handle_str(p1, "margin: 0px"));
    ok(&a, DomOp::Drain, &[]);
    assert_eq!(
        dec_string(&frame(&ok(&a, DomOp::StyleGetCssText, &enc_handle(p1)))).as_deref(),
        Some("margin: 0px;")
    );
    ok(&a, DomOp::StyleRemoveProperty, &enc_handle_str(p1, "margin"));
    ok(&a, DomOp::Drain, &[]);
    assert_eq!(
        dec_string(&frame(&ok(&a, DomOp::StyleGetProperty, &enc_handle_str(p1, "margin")))),
        None
    );

    // tree mutations
    let span = dec_handle(&frame(&ok(&a, DomOp::CreateElement, &enc_str("span")))).unwrap();
    ok(&a, DomOp::AppendChild, &{
        let mut p = enc_handle(div);
        put_handle(&mut p, Some(span));
        p
    });
    ok(&a, DomOp::Drain, &[]);
    assert!(dec_handle_list(&frame(&ok(&a, DomOp::Children, &enc_handle(div)))).contains(&span));
    ok(&a, DomOp::InsertBefore, &{
        let mut p = enc_handle(div);
        put_handle(&mut p, Some(span));
        put_handle(&mut p, Some(p1));
        p
    });
    ok(&a, DomOp::Drain, &[]);
    assert_eq!(dec_handle(&frame(&ok(&a, DomOp::FirstChild, &enc_handle(div)))), Some(span));
    ok(&a, DomOp::RemoveChild, &{
        let mut p = enc_handle(div);
        put_handle(&mut p, Some(span));
        p
    });
    ok(&a, DomOp::Drain, &[]);
    assert!(!dec_handle_list(&frame(&ok(&a, DomOp::Children, &enc_handle(div)))).contains(&span));
    let em = dec_handle(&frame(&ok(&a, DomOp::CreateElement, &enc_str("em")))).unwrap();
    ok(&a, DomOp::AppendChild, &{
        let mut p = enc_handle(div);
        put_handle(&mut p, Some(em));
        p
    });
    ok(&a, DomOp::Drain, &[]);
    ok(&a, DomOp::ReplaceChild, &{
        let mut p = enc_handle(div);
        put_handle(&mut p, Some(em));
        put_handle(&mut p, Some(p1));
        p
    });
    ok(&a, DomOp::Drain, &[]);
    assert_eq!(dec_handle(&frame(&ok(&a, DomOp::Parent, &enc_handle(p1)))), None);
    assert_eq!(dec_handle(&frame(&ok(&a, DomOp::Parent, &enc_handle(em)))), Some(div));
    ok(&a, DomOp::Remove, &enc_handle(em));
    ok(&a, DomOp::Drain, &[]);
    assert_eq!(dec_handle(&frame(&ok(&a, DomOp::Parent, &enc_handle(em)))), None);
}

// ---------------------------------------------------------------------------
// 3. Exclusive ops + SharedDocument
// ---------------------------------------------------------------------------

#[test]
fn w485a_exclusive_ops() {
    let a = adapter();
    let p2 = by_id(&a, "p2");
    let p1 = by_id(&a, "p1");

    let el = dec_handle(&frame(&ok(&a, DomOp::CreateElement, &enc_str("section")))).unwrap();
    assert_eq!(dec_string(&frame(&ok(&a, DomOp::Tag, &enc_handle(el)))).as_deref(), Some("section"));
    let mut ns = enc_str("svg");
    put_opt_str(&mut ns, Some("http://www.w3.org/2000/svg"));
    let svg = dec_handle(&frame(&ok(&a, DomOp::CreateElementNs, &ns))).unwrap();
    assert_eq!(dec_string(&frame(&ok(&a, DomOp::Tag, &enc_handle(svg)))).as_deref(), Some("svg"));
    let txt = dec_handle(&frame(&ok(&a, DomOp::CreateTextNode, &enc_str("txt")))).unwrap();
    assert_eq!(dec_number(&frame(&ok(&a, DomOp::NodeType, &enc_handle(txt)))), 3);
    let com = dec_handle(&frame(&ok(&a, DomOp::CreateComment, &enc_str("c")))).unwrap();
    assert_eq!(dec_number(&frame(&ok(&a, DomOp::NodeType, &enc_handle(com)))), 8);
    let frag = dec_handle(&frame(&ok(&a, DomOp::CreateDocumentFragment, &[]))).unwrap();
    assert_eq!(dec_number(&frame(&ok(&a, DomOp::NodeType, &enc_handle(frag)))), 11);

    let st = ok(&a, DomOp::SetInnerHtml, &enc_handle_str(p2, "<b>bold</b>"));
    assert!(dec_status(&frame(&st)).0);
    assert!(dec_string(&frame(&ok(&a, DomOp::InnerHtml, &enc_handle(p2))))
        .unwrap()
        .contains("<b>bold</b>"));
    assert!(dec_string(&frame(&ok(&a, DomOp::OuterHtml, &enc_handle(p2))))
        .unwrap()
        .contains("<p id=\"p2\""));
    let st = ok(&a, DomOp::SetOuterHtml, &enc_handle_str(p2, "<p id='p2'>replaced</p>"));
    assert!(dec_status(&frame(&st)).0);
    let p2_new = by_id(&a, "p2");
    assert_ne!(p2_new, p2, "outerHTML replaces the node");
    assert_eq!(
        dec_text(&frame(&ok(&a, DomOp::Text, &{
            let mut p = enc_handle(p2_new);
            p.push(0);
            p
        })))
        .1,
        "replaced"
    );

    let st = ok(&a, DomOp::SetUrl, &enc_str("https://example.com/path"));
    assert!(dec_status(&frame(&st)).0);
    assert_eq!(
        dec_string(&frame(&ok(&a, DomOp::Url, &[]))).as_deref(),
        Some("https://example.com/path")
    );
    assert_eq!(
        dec_string(&frame(&ok(&a, DomOp::ResolveUrl, &enc_str("/x")))).as_deref(),
        Some("https://example.com/x")
    );

    let ack = ok(&a, DomOp::SetAttrDirect, &enc_handle_str_str(p1, "data-direct", "yes"));
    assert_eq!(frame(&ack).kind, 4, "MutationAck");
    assert_eq!(
        dec_attr(&frame(&ok(&a, DomOp::Attr, &enc_handle_str(p1, "data-direct")))).as_deref(),
        Some("yes")
    );
    let ack = ok(&a, DomOp::RemoveAttrDirect, &enc_handle_str(p1, "data-direct"));
    assert_eq!(frame(&ack).kind, 4, "MutationAck");
    assert_eq!(
        dec_attr(&frame(&ok(&a, DomOp::Attr, &enc_handle_str(p1, "data-direct")))),
        None
    );

    // Shared Arc: exclusive ops fail closed, reads/journal still work.
    let arc = Arc::new(parse_html(HTML));
    let shared = DomHostAdapter::from_arc(arc.clone());
    let sp1 = by_id(&shared, "p1");
    let (st, _) = call(&shared, DomOp::CreateElement, &enc_str("div"));
    assert_eq!(st, DomStatus::SharedDocument);
    let (st, _) = call(&shared, DomOp::SetInnerHtml, &enc_handle_str(sp1, "<i>x</i>"));
    assert_eq!(st, DomStatus::SharedDocument);
    ok(&shared, DomOp::SetAttr, &enc_handle_str_str(sp1, "data-s", "1"));
    let (st, _) = call(&shared, DomOp::Drain, &[]);
    assert_eq!(st, DomStatus::SharedDocument);
    assert_eq!(
        dec_attr(&frame(&ok(&shared, DomOp::Attr, &enc_handle_str(sp1, "data-s")))),
        None
    );
}

// ---------------------------------------------------------------------------
// 4. Events: order, once, stopPropagation, preventDefault, removal, handler
// ---------------------------------------------------------------------------

fn enc_listener(target: WrapperHandle, ty: &str, key: u64, flags: u8) -> Vec<u8> {
    let mut p = enc_handle(target);
    put_str(&mut p, ty);
    put_uvarint(&mut p, key);
    p.push(flags);
    p
}
fn enc_dispatch(target: WrapperHandle, ty: &str, flags: u8) -> Vec<u8> {
    let mut p = enc_handle(target);
    put_str(&mut p, ty);
    p.push(flags);
    p
}

#[test]
fn w485a_events_order_and_hooks() {
    let log: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let log_cb = log.clone();
    let a = DomHostAdapter::new(parse_html(HTML)).with_callback(Arc::new(
        move |key: u64, ev: &ScriptEvent| {
            log_cb
                .lock()
                .unwrap()
                .push(format!("{}:{:?}", key, ev.event_phase()));
            if key == 90 {
                ev.stop_propagation();
            }
            if key == 91 {
                ev.prevent_default();
            }
        },
    ));
    let div = by_id(&a, "root");
    let p1 = by_id(&a, "p1");
    let s1 = by_id(&a, "s1");

    // capture/bubble registration order
    for (target, key, flags) in [
        (div, 1u64, 1u8), // root capture
        (div, 2, 0),      // root bubble
        (p1, 3, 1),       // p1 capture
        (p1, 4, 0),       // p1 bubble
        (s1, 5, 1),       // s1 capture
        (s1, 6, 0),       // s1 bubble
    ] {
        let out = ok(&a, DomOp::AddEventListener, &enc_listener(target, "click", key, flags));
        assert!(dec_number(&frame(&out)) >= 1);
    }
    assert_eq!(dec_number(&frame(&ok(&a, DomOp::ListenerCount, &[]))), 6);
    let out = ok(&a, DomOp::DispatchEvent, &enc_dispatch(s1, "click", 1 | 2));
    assert!(dec_bool(&frame(&out)));
    assert_eq!(
        *log.lock().unwrap(),
        vec![
            "1:Capturing",
            "3:Capturing",
            "5:AtTarget",
            "6:AtTarget",
            "4:Bubbling",
            "2:Bubbling"
        ]
    );

    // once (flags bit1)
    log.lock().unwrap().clear();
    ok(&a, DomOp::AddEventListener, &enc_listener(s1, "once", 7, 2));
    ok(&a, DomOp::DispatchEvent, &enc_dispatch(s1, "once", 0));
    ok(&a, DomOp::DispatchEvent, &enc_dispatch(s1, "once", 0));
    assert_eq!(*log.lock().unwrap(), vec!["7:AtTarget"]);

    // stopPropagation at target: ancestors skipped, remaining same-node fire
    log.lock().unwrap().clear();
    ok(&a, DomOp::AddEventListener, &enc_listener(s1, "stop", 90, 0));
    ok(&a, DomOp::AddEventListener, &enc_listener(s1, "stop", 92, 0));
    ok(&a, DomOp::AddEventListener, &enc_listener(div, "stop", 93, 0));
    ok(&a, DomOp::DispatchEvent, &enc_dispatch(s1, "stop", 1));
    assert_eq!(*log.lock().unwrap(), vec!["90:AtTarget", "92:AtTarget"]);

    // preventDefault -> dispatch returns false
    log.lock().unwrap().clear();
    ok(&a, DomOp::AddEventListener, &enc_listener(s1, "cancel", 91, 0));
    let out = ok(&a, DomOp::DispatchEvent, &enc_dispatch(s1, "cancel", 2));
    assert!(!dec_bool(&frame(&out)));
    assert_eq!(*log.lock().unwrap(), vec!["91:AtTarget"]);

    // remove by id / by key / all
    let id = dec_number(&frame(&ok(
        &a,
        DomOp::AddEventListener,
        &enc_listener(s1, "rm", 20, 0),
    )));
    let mut rm = enc_handle(s1);
    put_str(&mut rm, "rm");
    put_uvarint(&mut rm, id);
    assert!(dec_bool(&frame(&ok(&a, DomOp::RemoveEventListener, &rm))));
    let mut rm2 = enc_handle(s1);
    put_str(&mut rm2, "rm");
    put_uvarint(&mut rm2, 20);
    rm2.push(0);
    assert!(!dec_bool(&frame(&ok(&a, DomOp::RemoveEventListenerByKey, &rm2))));
    ok(&a, DomOp::AddEventListener, &enc_listener(s1, "rm", 21, 0));
    let mut rm3 = enc_handle(s1);
    put_str(&mut rm3, "rm");
    put_uvarint(&mut rm3, 21);
    rm3.push(0);
    assert!(dec_bool(&frame(&ok(&a, DomOp::RemoveEventListenerByKey, &rm3))));
    let n = dec_number(&frame(&ok(&a, DomOp::RemoveAllEventListeners, &enc_handle(s1))));
    assert!(n >= 1);
    assert_eq!(dec_number(&frame(&ok(&a, DomOp::ListenerCount, &[]))), 5);

    // handler property
    log.lock().unwrap().clear();
    let mut sh = enc_handle(s1);
    put_str(&mut sh, "onclick");
    sh.push(1);
    put_uvarint(&mut sh, 30);
    let hid = dec_number(&frame(&ok(&a, DomOp::SetEventHandler, &sh)));
    assert!(hid >= 1);
    ok(&a, DomOp::DispatchEvent, &enc_dispatch(s1, "click", 0));
    assert_eq!(*log.lock().unwrap(), vec!["1:Capturing", "3:Capturing", "30:AtTarget"]);
    let mut sh2 = enc_handle(s1);
    put_str(&mut sh2, "onclick");
    sh2.push(0);
    put_uvarint(&mut sh2, 0);
    assert_eq!(dec_number(&frame(&ok(&a, DomOp::SetEventHandler, &sh2))), 0);

    // prune stale listeners after freeing the target node
    let p2 = by_id(&a, "p2");
    let p2_node = dec_node_id(&frame(&ok(&a, DomOp::Resolve, &enc_handle(p2)))).unwrap();
    ok(&a, DomOp::AddEventListener, &enc_listener(p2, "x", 40, 0));
    a.with_document_mut(|doc| {
        doc.free_node(dom::node::NodeId(p2_node));
    })
    .unwrap();
    assert!(dec_number(&frame(&ok(&a, DomOp::PruneStaleListeners, &[]))) >= 1);
}

// ---------------------------------------------------------------------------
// 5. Document basics + lifecycle
// ---------------------------------------------------------------------------

#[test]
fn w485a_document_basics() {
    let a = adapter();
    assert_eq!(
        dec_string(&frame(&ok(&a, DomOp::Title, &[]))).as_deref(),
        Some("W485A")
    );
    assert!(dec_bool(&frame(&ok(&a, DomOp::SetTitle, &enc_str("New Title")))));
    assert_eq!(
        dec_string(&frame(&ok(&a, DomOp::Title, &[]))).as_deref(),
        Some("New Title")
    );
    ok(&a, DomOp::Drain, &[]);
    assert_eq!(
        dec_string(&frame(&ok(&a, DomOp::Title, &[]))).as_deref(),
        Some("New Title")
    );

    assert_eq!(
        dec_string(&frame(&ok(&a, DomOp::ReadyState, &[]))).as_deref(),
        Some("loading")
    );
    assert!(dec_bool(&frame(&ok(&a, DomOp::SetReadyState, &enc_str("complete")))));
    assert_eq!(
        dec_string(&frame(&ok(&a, DomOp::ReadyState, &[]))).as_deref(),
        Some("complete")
    );
    assert!(!dec_bool(&frame(&ok(&a, DomOp::SetReadyState, &enc_str("bogus")))));

    assert_eq!(
        dec_string(&frame(&ok(&a, DomOp::Url, &[]))).as_deref(),
        Some("")
    );
    assert_eq!(dec_string(&frame(&ok(&a, DomOp::BaseUrl, &[]))), None);
    ok(&a, DomOp::SetUrl, &enc_str("https://example.com/path"));
    assert_eq!(
        dec_string(&frame(&ok(&a, DomOp::Url, &[]))).as_deref(),
        Some("https://example.com/path")
    );
    assert_eq!(
        dec_string(&frame(&ok(&a, DomOp::BaseUrl, &[]))).as_deref(),
        Some("https://example.com/path")
    );
    a.with_document_mut(|doc| {
        doc.set_base_url_str("https://base.test/dir/");
    })
    .unwrap();
    assert_eq!(
        dec_string(&frame(&ok(&a, DomOp::BaseUrl, &[]))).as_deref(),
        Some("https://base.test/dir/")
    );
    assert_eq!(
        dec_string(&frame(&ok(&a, DomOp::ResolveUrl, &enc_str("x")))).as_deref(),
        Some("https://base.test/dir/x")
    );

    assert_eq!(
        dec_string(&frame(&ok(&a, DomOp::Cookie, &[]))).as_deref(),
        Some("")
    );
    assert!(dec_bool(&frame(&ok(&a, DomOp::SetCookie, &enc_str("a=1")))));
    assert!(dec_bool(&frame(&ok(&a, DomOp::SetCookie, &enc_str("b=2")))));
    assert_eq!(
        dec_string(&frame(&ok(&a, DomOp::Cookie, &[]))).as_deref(),
        Some("a=1; b=2")
    );
    ok(&a, DomOp::ClearCookies, &[]);
    assert_eq!(
        dec_string(&frame(&ok(&a, DomOp::Cookie, &[]))).as_deref(),
        Some("")
    );

    let p1 = by_id(&a, "p1");
    ok(&a, DomOp::SetAttr, &enc_handle_str_str(p1, "data-j", "1"));
    assert_eq!(dec_number(&frame(&ok(&a, DomOp::JournalPending, &[]))), 1);
    assert!(dec_bool(&frame(&ok(&a, DomOp::NeedsDrain, &[]))));
    ok(&a, DomOp::Drain, &[]);
    assert_eq!(dec_number(&frame(&ok(&a, DomOp::JournalPending, &[]))), 0);
    assert!(!dec_bool(&frame(&ok(&a, DomOp::NeedsDrain, &[]))));

    ok(&a, DomOp::AddEventListener, &enc_listener(p1, "click", 1, 0));
    assert_eq!(dec_number(&frame(&ok(&a, DomOp::ListenerCount, &[]))), 1);
    ok(&a, DomOp::ClearEventListeners, &[]);
    assert_eq!(dec_number(&frame(&ok(&a, DomOp::ListenerCount, &[]))), 0);

    ok(&a, DomOp::AddEventListener, &enc_listener(p1, "click", 2, 0));
    ok(&a, DomOp::SetCookie, &enc_str("c=3"));
    ok(&a, DomOp::SetReadyState, &enc_str("interactive"));
    ok(&a, DomOp::Teardown, &[]);
    assert_eq!(dec_number(&frame(&ok(&a, DomOp::ListenerCount, &[]))), 0);
    assert_eq!(
        dec_string(&frame(&ok(&a, DomOp::Cookie, &[]))).as_deref(),
        Some("")
    );
    assert_eq!(
        dec_string(&frame(&ok(&a, DomOp::ReadyState, &[]))).as_deref(),
        Some("loading")
    );
}

// ---------------------------------------------------------------------------
// 6. Queries
// ---------------------------------------------------------------------------

#[test]
fn w485a_queries() {
    let a = adapter();
    let div = by_id(&a, "root");
    let p1 = by_id(&a, "p1");
    let p2 = by_id(&a, "p2");
    let input = by_id(&a, "input");

    let missing = ok(&a, DomOp::GetElementById, &enc_str("missing"));
    assert_eq!(dec_handle(&frame(&missing)), None);
    assert_eq!(
        dec_handle(&frame(&ok(&a, DomOp::QuerySelector, &enc_str("p.item")))),
        Some(p1)
    );
    assert_eq!(
        dec_handle_list(&frame(&ok(&a, DomOp::QuerySelectorAll, &enc_str("p.item")))),
        vec![p1, p2]
    );
    let (st, _) = call(&a, DomOp::QuerySelector, &enc_str("["));
    assert_eq!(st, DomStatus::SelectorError);
    let (st, _) = call(&a, DomOp::QuerySelectorAll, &enc_str("["));
    assert_eq!(st, DomStatus::SelectorError);

    assert_eq!(
        dec_handle(&frame(&ok(&a, DomOp::QuerySelectorIn, &enc_handle_str(div, "p.item")))),
        Some(p1)
    );
    assert_eq!(
        dec_handle_list(&frame(&ok(&a, DomOp::QuerySelectorAllIn, &enc_handle_str(div, "p.item")))),
        vec![p1, p2]
    );
    assert_eq!(
        dec_handle(&frame(&ok(&a, DomOp::QuerySelectorIn, &enc_handle_str(p1, "p")))),
        None
    );

    assert_eq!(
        dec_handle_list(&frame(&ok(&a, DomOp::GetElementsByTagName, &enc_str("p")))),
        vec![p1, p2]
    );
    assert_eq!(
        dec_handle_list(&frame(&ok(&a, DomOp::GetElementsByClassName, &enc_str("item")))),
        vec![p1, p2]
    );
    assert_eq!(
        dec_handle_list(&frame(&ok(&a, DomOp::GetElementsByName, &enc_str("q")))),
        vec![input]
    );
    assert_eq!(
        dec_handle_list(&frame(&ok(&a, DomOp::GetElementsById, &enc_str("p1")))),
        vec![p1]
    );
    assert_eq!(
        dec_handle_list(&frame(&ok(&a, DomOp::GetElementsByTagNameIn, &enc_handle_str(div, "p")))),
        vec![p1, p2]
    );
    assert_eq!(
        dec_handle_list(&frame(&ok(&a, DomOp::GetElementsByClassNameIn, &enc_handle_str(div, "item")))),
        vec![p1, p2]
    );
    assert_eq!(
        dec_handle_list(&frame(&ok(&a, DomOp::GetElementsByNameIn, &enc_handle_str(div, "q")))),
        vec![input]
    );
    assert_eq!(
        dec_handle_list(&frame(&ok(&a, DomOp::GetElementsByIdIn, &enc_handle_str(div, "p1")))),
        vec![p1]
    );

    let html = dec_handle(&frame(&ok(&a, DomOp::DocumentElement, &[]))).unwrap();
    let head = dec_handle(&frame(&ok(&a, DomOp::Head, &[]))).unwrap();
    let body = dec_handle(&frame(&ok(&a, DomOp::Body, &[]))).unwrap();
    assert_eq!(dec_string(&frame(&ok(&a, DomOp::Tag, &enc_handle(html)))).as_deref(), Some("html"));
    assert_eq!(dec_string(&frame(&ok(&a, DomOp::Tag, &enc_handle(head)))).as_deref(), Some("head"));
    assert_eq!(dec_string(&frame(&ok(&a, DomOp::Tag, &enc_handle(body)))).as_deref(), Some("body"));

    let mut c = enc_handle(div);
    put_handle(&mut c, Some(p1));
    assert!(dec_bool(&frame(&ok(&a, DomOp::Contains, &c))));
    let mut c2 = enc_handle(p1);
    put_handle(&mut c2, Some(div));
    assert!(!dec_bool(&frame(&ok(&a, DomOp::Contains, &c2))));
    assert!(dec_bool(&frame(&ok(&a, DomOp::IsConnected, &enc_handle(p1)))));
    let detached = dec_handle(&frame(&ok(&a, DomOp::CreateElement, &enc_str("div")))).unwrap();
    assert!(!dec_bool(&frame(&ok(&a, DomOp::IsConnected, &enc_handle(detached)))));
}

// ---------------------------------------------------------------------------
// 7. Error codes: stale handles, invalid op/payload, DOM errors, journal
// ---------------------------------------------------------------------------

#[test]
fn w485a_error_codes() {
    let a = adapter();
    let div = by_id(&a, "root");
    let p1 = by_id(&a, "p1");
    let p2 = by_id(&a, "p2");
    let stale = dec_handle(&frame(&ok(&a, DomOp::CreateElement, &enc_str("i")))).unwrap();
    ok(&a, DomOp::Release, &enc_handle(stale));

    let mut cases: Vec<(DomOp, Vec<u8>)> = Vec::new();
    cases.push((DomOp::Attr, enc_handle_str(stale, "x")));
    cases.push((DomOp::Attrs, enc_handle(stale)));
    cases.push((DomOp::Text, {
        let mut p = enc_handle(stale);
        p.push(0);
        p
    }));
    cases.push((DomOp::Parent, enc_handle(stale)));
    cases.push((DomOp::FirstChild, enc_handle(stale)));
    cases.push((DomOp::LastChild, enc_handle(stale)));
    cases.push((DomOp::NextSibling, enc_handle(stale)));
    cases.push((DomOp::PrevSibling, enc_handle(stale)));
    cases.push((DomOp::Children, enc_handle(stale)));
    cases.push((DomOp::Version, enc_handle(stale)));
    cases.push((DomOp::NodeType, enc_handle(stale)));
    cases.push((DomOp::Tag, enc_handle(stale)));
    cases.push((DomOp::WrapMetadata, enc_handle(stale)));
    cases.push((DomOp::Subtree, {
        let mut p = enc_handle(stale);
        p.push(0);
        p
    }));
    cases.push((DomOp::Select, {
        let mut p = enc_handle(stale);
        put_str(&mut p, "p");
        p.push(0);
        p
    }));
    cases.push((DomOp::Bulk, {
        let mut p = enc_handle(stale);
        p.extend_from_slice(&1u32.to_le_bytes());
        p
    }));
    cases.push((DomOp::SetAttr, enc_handle_str_str(stale, "a", "b")));
    cases.push((DomOp::RemoveAttr, enc_handle_str(stale, "a")));
    cases.push((DomOp::SetTextContent, enc_handle_str(stale, "t")));
    cases.push((DomOp::SetInnerText, enc_handle_str(stale, "t")));
    cases.push((DomOp::SetNodeValue, enc_handle_str(stale, "t")));
    cases.push((DomOp::ClassListAdd, enc_handle_str(stale, "c")));
    cases.push((DomOp::ClassListRemove, enc_handle_str(stale, "c")));
    cases.push((DomOp::ClassListContains, enc_handle_str(stale, "c")));
    cases.push((DomOp::ClassListValue, enc_handle(stale)));
    cases.push((DomOp::ClassListLength, enc_handle(stale)));
    cases.push((DomOp::StyleSetProperty, {
        let mut p = enc_handle_str_str(stale, "color", "red");
        put_opt_str(&mut p, None);
        p
    }));
    cases.push((DomOp::StyleGetProperty, enc_handle_str(stale, "color")));
    cases.push((DomOp::StyleGetCssText, enc_handle(stale)));
    cases.push((DomOp::AppendChild, {
        let mut p = enc_handle(div);
        put_handle(&mut p, Some(stale));
        p
    }));
    cases.push((DomOp::InsertBefore, {
        let mut p = enc_handle(div);
        put_handle(&mut p, Some(stale));
        put_handle(&mut p, None);
        p
    }));
    cases.push((DomOp::RemoveChild, {
        let mut p = enc_handle(div);
        put_handle(&mut p, Some(stale));
        p
    }));
    cases.push((DomOp::ReplaceChild, {
        let mut p = enc_handle(div);
        put_handle(&mut p, Some(stale));
        put_handle(&mut p, Some(p1));
        p
    }));
    cases.push((DomOp::Remove, enc_handle(stale)));
    cases.push((DomOp::InnerHtml, enc_handle(stale)));
    cases.push((DomOp::OuterHtml, enc_handle(stale)));
    cases.push((DomOp::InnerText, enc_handle(stale)));
    cases.push((DomOp::NodeName, enc_handle(stale)));
    cases.push((DomOp::NodeValue, enc_handle(stale)));
    cases.push((DomOp::LocalName, enc_handle(stale)));
    cases.push((DomOp::QuerySelectorIn, enc_handle_str(stale, "p")));
    cases.push((DomOp::QuerySelectorAllIn, enc_handle_str(stale, "p")));
    cases.push((DomOp::GetElementsByTagNameIn, enc_handle_str(stale, "p")));
    cases.push((DomOp::GetElementsByClassNameIn, enc_handle_str(stale, "p")));
    cases.push((DomOp::GetElementsByNameIn, enc_handle_str(stale, "p")));
    cases.push((DomOp::GetElementsByIdIn, enc_handle_str(stale, "p")));
    cases.push((DomOp::Contains, {
        let mut p = enc_handle(div);
        put_handle(&mut p, Some(stale));
        p
    }));
    cases.push((DomOp::IsConnected, enc_handle(stale)));
    cases.push((DomOp::AddEventListener, enc_listener(stale, "click", 1, 0)));
    cases.push((DomOp::DispatchEvent, enc_dispatch(stale, "click", 0)));
    cases.push((DomOp::SetEventHandler, {
        let mut p = enc_handle(stale);
        put_str(&mut p, "onclick");
        p.push(1);
        put_uvarint(&mut p, 1);
        p
    }));
    for (op, payload) in cases {
        let (st, out) = call(&a, op, &payload);
        assert_eq!(st, DomStatus::StaleHandle, "op {:?} should be StaleHandle", op);
        assert!(out.is_empty(), "out cleared on error for {:?}", op);
    }

    // invalid op code / payload
    let mut out = Vec::new();
    assert_eq!(a.dispatch_code(9999, &[], &mut out), DomStatus::InvalidOp);
    assert!(out.is_empty());
    assert_eq!(a.dispatch(DomOp::Attr, &[0xff], &mut out), DomStatus::InvalidPayload);
    assert_eq!(a.dispatch(DomOp::Live, &[1], &mut out), DomStatus::InvalidPayload);
    assert_eq!(a.dispatch(DomOp::Ensure, &enc_u64(u32::MAX as u64 + 1), &mut out), DomStatus::InvalidPayload);

    // DOM errors
    assert_eq!(
        call(&a, DomOp::SetNodeValue, &enc_handle_str(p1, "x")).0,
        DomStatus::WrongNodeType
    );
    let mut cyc = enc_handle(p1);
    put_handle(&mut cyc, Some(div));
    assert_eq!(call(&a, DomOp::AppendChild, &cyc).0, DomStatus::HierarchyRequest);
    let mut nf = enc_handle(p1);
    put_handle(&mut nf, Some(p2));
    assert_eq!(call(&a, DomOp::RemoveChild, &nf).0, DomStatus::NotFound);
    assert_eq!(
        call(&a, DomOp::ClassListAdd, &enc_handle_str(p1, "bad token")).0,
        DomStatus::InvalidToken
    );
    let mut bad_style = enc_handle_str_str(p1, "bad name", "x");
    put_opt_str(&mut bad_style, None);
    assert_eq!(call(&a, DomOp::StyleSetProperty, &bad_style).0, DomStatus::InvalidStyle);

    // journal full (cap 1, Reject)
    a.with_document(|doc| doc.journal.set_cap(1));
    ok(&a, DomOp::SetAttr, &enc_handle_str_str(p1, "data-a", "1"));
    assert_eq!(
        call(&a, DomOp::SetAttr, &enc_handle_str_str(p1, "data-b", "2")).0,
        DomStatus::JournalFull
    );
    a.with_document(|doc| doc.journal.set_cap(8192));
    ok(&a, DomOp::Drain, &[]);
}

// ---------------------------------------------------------------------------
// 8. Parity with direct ScriptDom calls + dispatch_mut
// ---------------------------------------------------------------------------

#[test]
fn w485a_parity_with_direct_script_dom() {
    let a = adapter();
    let mut direct = ScriptDom::new(parse_html(HTML));

    let a_div = by_id(&a, "root");
    let a_p1 = by_id(&a, "p1");
    let a_p2 = by_id(&a, "p2");
    let d_div = direct.get_element_by_id("root").unwrap();
    let d_p1 = direct.get_element_by_id("p1").unwrap();
    let d_p2 = direct.get_element_by_id("p2").unwrap();

    // same mutation sequence through both
    ok(&a, DomOp::SetAttr, &enc_handle_str_str(a_p1, "data-p", "1"));
    direct.set_attribute(d_p1, "data-p", "1").unwrap();
    ok(&a, DomOp::ClassListAdd, &enc_handle_str(a_p2, "added"));
    direct.class_list_add(d_p2, "added").unwrap();
    let mut sp = enc_handle_str_str(a_p1, "color", "blue");
    put_opt_str(&mut sp, None);
    ok(&a, DomOp::StyleSetProperty, &sp);
    direct.set_style_property(d_p1, "color", "blue", None).unwrap();
    ok(&a, DomOp::SetTextContent, &enc_handle_str(a_p2, "parity"));
    direct.set_text_content(d_p2, "parity").unwrap();
    let a_new = dec_handle(&frame(&ok(&a, DomOp::CreateElement, &enc_str("b")))).unwrap();
    let d_new = direct.create_element("b").unwrap();
    ok(&a, DomOp::AppendChild, &{
        let mut p = enc_handle(a_div);
        put_handle(&mut p, Some(a_new));
        p
    });
    direct.append_child(d_div, d_new).unwrap();
    ok(&a, DomOp::Drain, &[]);
    direct.drain().unwrap();

    let a_html = a.with_document(|doc| doc.outer_html(doc.document_element().unwrap()));
    let d_html = direct.document().outer_html(direct.document().document_element().unwrap());
    assert_eq!(a_html, d_html);
    let a_text = a.with_document(|doc| doc.text_content_cached(doc.body().unwrap()));
    let d_text = direct.document().text_content_cached(direct.document().body().unwrap());
    assert_eq!(a_text, d_text);
    let a_sel = dec_handle_list(&frame(&ok(&a, DomOp::QuerySelectorAll, &enc_str("p.item"))));
    let d_sel = direct.query_selector_all("p.item").unwrap();
    assert_eq!(a_sel, d_sel);
    let a_ext = ok(&a, DomOp::Bulk, &{
        let mut p = enc_handle(a_div);
        p.extend_from_slice(&(1u32 | 2 | 4 | 8).to_le_bytes());
        p
    });
    let mut d_ext = Vec::new();
    let opts = dom::ExtractionOptions {
        include_text: true,
        include_attrs: true,
        include_links: true,
        only_visible: true,
    };
    direct
        .document()
        .payload_extraction(direct.resolve(d_div).unwrap(), &opts, &mut d_ext);
    assert_eq!(a_ext, d_ext);

    // dispatch_mut works without locking and handles exclusive ops.
    let mut a2 = adapter();
    let mut out = Vec::new();
    let st = a2.dispatch_mut(DomOp::CreateElement, &enc_str("u"), &mut out);
    assert_eq!(st, DomStatus::Ok);
    assert!(dec_handle(&frame(&out)).is_some());
    let st = a2.dispatch_mut(DomOp::Live, &[], &mut out);
    assert_eq!(st, DomStatus::Ok);
    assert!(dec_number(&frame(&out)) >= 1);
}
