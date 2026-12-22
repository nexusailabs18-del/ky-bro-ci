//! KYVELIX-W487A — DomHostAdapter full-stack integration + final memory/startup.
//!
//! Drives the W480A lazy-DOM stack through `DomHostAdapter::dispatch` on HN +
//! Next.js-like/scripted + 1MB fixtures, compares with the direct-mutation
//! baseline, measures ms/allocs/retained bytes, adapter overhead vs direct
//! ScriptDom, error paths, event callback, journal drain sync, epoch/scan-cache
//! invalidation, 100k-op retention plateau, and W471A memory/startup numbers.
//!
//! Run: CARGO_TARGET_DIR=... cargo run --release -p dom --example w487a_adapter_integration

use dom::host_adapter::{DomHostAdapter, DomOp, DomStatus};
use dom::html::parse_html_fragment;
use dom::journal::{class_list_change, style_change, AttrChange, ClassListAction, StyleAction};
use dom::node::NodeId;
use dom::script_dom::{AddEventListenerOptions, ScriptDom, ScriptEvent};
use dom::{
    extract_document, parse_html, Document, NativeExtractOptions, NodeData, NodeType,
    WrapperHandle,
};
use std::alloc::{GlobalAlloc, Layout, System};
use std::hint::black_box;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

struct CountingAlloc;
static ENABLED: AtomicBool = AtomicBool::new(false);
static A_CALLS: AtomicU64 = AtomicU64::new(0);
static A_BYTES: AtomicU64 = AtomicU64::new(0);
static R_CALLS: AtomicU64 = AtomicU64::new(0);
static LIVE_BYTES: AtomicI64 = AtomicI64::new(0);

unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let p = unsafe { System.alloc(layout) };
        if !p.is_null() && ENABLED.load(Ordering::Relaxed) {
            A_CALLS.fetch_add(1, Ordering::Relaxed);
            A_BYTES.fetch_add(layout.size() as u64, Ordering::Relaxed);
            LIVE_BYTES.fetch_add(layout.size() as i64, Ordering::Relaxed);
        }
        p
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let p = unsafe { System.alloc_zeroed(layout) };
        if !p.is_null() && ENABLED.load(Ordering::Relaxed) {
            A_CALLS.fetch_add(1, Ordering::Relaxed);
            A_BYTES.fetch_add(layout.size() as u64, Ordering::Relaxed);
            LIVE_BYTES.fetch_add(layout.size() as i64, Ordering::Relaxed);
        }
        p
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        if ENABLED.load(Ordering::Relaxed) {
            LIVE_BYTES.fetch_sub(layout.size() as i64, Ordering::Relaxed);
        }
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let p = unsafe { System.realloc(ptr, layout, new_size) };
        if !p.is_null() && ENABLED.load(Ordering::Relaxed) {
            R_CALLS.fetch_add(1, Ordering::Relaxed);
            LIVE_BYTES.fetch_add(new_size as i64 - layout.size() as i64, Ordering::Relaxed);
        }
        p
    }
}
#[global_allocator]
static ALLOC: CountingAlloc = CountingAlloc;

#[repr(C)]
struct Timespec {
    tv_sec: i64,
    tv_nsec: i64,
}
extern "C" {
    fn clock_gettime(clk_id: i32, tp: *mut Timespec) -> i32;
}
fn cpu_ns() -> u64 {
    let mut ts = Timespec { tv_sec: 0, tv_nsec: 0 };
    unsafe {
        clock_gettime(3, &mut ts);
    }
    (ts.tv_sec as u64) * 1_000_000_000 + (ts.tv_nsec as u64)
}
fn med_min_cpu_us<F: FnMut()>(runs: usize, mut f: F) -> (f64, f64) {
    let mut v = Vec::with_capacity(runs);
    for _ in 0..runs {
        let t = cpu_ns();
        f();
        v.push((cpu_ns() - t) as f64 / 1000.0);
    }
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    (v[v.len() / 2], v[0])
}
#[derive(Default)]
struct Counts {
    calls: u64,
    bytes: u64,
    reallocs: u64,
    retained: i64,
}
fn begin() {
    A_CALLS.store(0, Ordering::Relaxed);
    A_BYTES.store(0, Ordering::Relaxed);
    R_CALLS.store(0, Ordering::Relaxed);
    LIVE_BYTES.store(0, Ordering::Relaxed);
    ENABLED.store(true, Ordering::Relaxed);
}
fn end() -> Counts {
    ENABLED.store(false, Ordering::Relaxed);
    Counts {
        calls: A_CALLS.load(Ordering::Relaxed),
        bytes: A_BYTES.load(Ordering::Relaxed),
        reallocs: R_CALLS.load(Ordering::Relaxed),
        retained: LIVE_BYTES.load(Ordering::Relaxed),
    }
}
fn rss_kb() -> u64 {
    let s = std::fs::read_to_string("/proc/self/statm").unwrap_or_default();
    let pages: u64 = s
        .split_whitespace()
        .nth(1)
        .and_then(|x| x.parse().ok())
        .unwrap_or(0);
    pages * 4
}
fn fnv(h: &mut u64, bytes: &[u8]) {
    for &b in bytes {
        *h ^= b as u64;
        *h = h.wrapping_mul(0x100000001b3);
    }
}
fn fnv_u(h: &mut u64, v: u64) {
    fnv(h, &v.to_le_bytes());
}
fn fnv_s(h: &mut u64, s: &str) {
    fnv_u(h, s.len() as u64);
    fnv(h, s.as_bytes());
}
fn digest_str(s: &str) -> u64 {
    let mut h = 0xcbf29ce484222325u64;
    fnv_s(&mut h, s);
    h
}

// ---------------------------------------------------------------------------
// Fixtures
// ---------------------------------------------------------------------------

fn synth_hn() -> String {
    let mut s = String::from(
        "<!doctype html><html><head><title>Hacker News</title></head><body><center><table id=\"hnmain\"><tbody><tr><td><a href=\"https://news.ycombinator.com\"><img src=\"y18.svg\" alt=\"Y\"></a></td></tr>",
    );
    for i in 0..120 {
        s.push_str(&format!("<tr class=\"athing\" id=\"{i}\"><td class=\"title\"><span class=\"rank\">{i}.</span></td><td class=\"title\"><a href=\"https://example.com/{i}\" class=\"storylink\">Story {i}</a></td></tr><tr><td class=\"subtext\"><span class=\"score\">{}</span> points by <a href=\"user?id=u{i}\">u{i}</a> <a href=\"item?id={i}\">{} comments</a></td></tr>", i * 7 % 500, i * 3 % 90));
    }
    s.push_str("</tbody></table></center></body></html>");
    s
}
fn synth_next() -> String {
    let mut s = String::with_capacity(64 * 1024);
    s.push_str("<!DOCTYPE html><html lang=\"en\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width\"><title>Next App</title><link rel=\"stylesheet\" href=\"/_next/static/css/app.css\"><style>.hidden{display:none}.card{padding:8px}</style><script id=\"__NEXT_DATA__\" type=\"application/json\">{\"props\":{\"pageProps\":{\"items\":[1,2,3]}},\"page\":\"/\",\"buildId\":\"w480a\"}</script></head><body><div id=\"__next\"><div id=\"root\" class=\"app shell\"><header class=\"nav\"><a href=\"/\" class=\"brand\">Home</a><a href=\"/docs\" class=\"nav-link\">Docs</a><a href=\"/pricing\" class=\"nav-link\">Pricing</a></header><main class=\"content\">");
    for i in 0..180 {
        s.push_str(&format!("<article class=\"card item c{}\" data-id=\"{i}\" data-kind=\"post\"><h2 class=\"title\"><a href=\"/post/{i}\" title=\"Post {i}\">Post number {i}</a></h2><p class=\"summary\">Summary text for post {i} with <span class=\"tag\">tag{i}</span> and <em>emphasis</em>.</p><div class=\"meta\"><span class=\"author\">author{i}</span><time datetime=\"2026-12-{:02}\">Dec {i}</time></div></article>", i % 5, (i % 28) + 1));
    }
    s.push_str("</main><div id=\"hidden-box\" style=\"display:none\"><p>secret hidden text</p></div><div id=\"vis-hidden\" style=\"visibility:hidden\">invisible</div><form id=\"search\" action=\"/search\"><input name=\"q\" value=\"query\"><button type=\"submit\">Go</button></form><table id=\"stats\"><tbody>");
    for i in 0..40 {
        s.push_str(&format!("<tr class=\"row\"><td class=\"c\">{i}</td><td><a href=\"/item/{i}\">item {i}</a></td></tr>"));
    }
    s.push_str("</tbody></table><footer class=\"foot\"><a href=\"/about\">About</a></footer></div></div><script src=\"/_next/static/chunks/main.js\" async></script><script>window.__NEXT_DATA__=window.__NEXT_DATA__||{};document.documentElement.setAttribute('data-hydrated','1');</script></body></html>");
    s
}
fn synth_table() -> String {
    let mut s = String::from(
        "<!doctype html><html><head><title>table heavy</title></head><body><table><tbody>",
    );
    let mut i = 0;
    while s.len() < 1_000_000 {
        s.push_str(&format!("<tr class=\"row\" data-id=\"{i}\"><td class=\"c\">{i}</td><td class=\"c\"><span>item &amp; {i}</span></td><td class=\"num\">{}</td><td><a href=\"/item/{i}\" title=\"t{i}\">link {i}</a></td></tr>\n", i * 37 % 1000));
        i += 1;
    }
    s.push_str("</tbody></table></body></html>");
    s
}
fn synth_empty_div() -> String {
    let mut s = String::with_capacity(1_100_000);
    s.push_str("<!doctype html><html><head><title>empty divs</title></head><body>");
    while s.len() < 1_000_000 {
        s.push_str("<div></div>");
    }
    s.push_str("</body></html>");
    s
}
fn load(path: &str, fb: impl FnOnce() -> String) -> (String, String) {
    match std::fs::read_to_string(path) {
        Ok(s) => (s, path.to_string()),
        Err(_) => (fb(), "synthetic".to_string()),
    }
}

// ---------------------------------------------------------------------------
// Wire helpers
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
            assert!(shift < 64);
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
}
struct Frame<'a> {
    kind: u8,
    epoch: u32,
    body: &'a [u8],
}
fn frame(buf: &[u8]) -> Frame<'_> {
    assert!(buf.len() >= 5 && &buf[0..2] == b"KP" && buf[2] == 1);
    let kind = buf[3];
    let mut r = R::new(&buf[4..]);
    let epoch = r.uvarint() as u32;
    Frame { kind, epoch, body: &buf[4 + r.p..] }
}
fn dec_bool(f: &Frame<'_>) -> bool {
    assert_eq!(f.kind, 9);
    let mut r = R::new(f.body);
    r.u8() != 0
}
fn dec_number(f: &Frame<'_>) -> u64 {
    assert_eq!(f.kind, 10);
    R::new(f.body).uvarint()
}
fn dec_node_id(f: &Frame<'_>) -> Option<u32> {
    assert_eq!(f.kind, 13);
    let mut r = R::new(f.body);
    let present = r.u8() != 0;
    let n = r.uvarint() as u32;
    if present { Some(n) } else { None }
}
fn dec_handle(f: &Frame<'_>) -> Option<WrapperHandle> {
    assert_eq!(f.kind, 5);
    let mut r = R::new(f.body);
    let present = r.u8() != 0;
    if present { r.opt_handle() } else { None }
}
fn dec_handle_list(f: &Frame<'_>) -> Vec<WrapperHandle> {
    assert_eq!(f.kind, 6);
    let mut r = R::new(f.body);
    let n = r.u32le() as usize;
    let mut out = Vec::with_capacity(n);
    for _ in 0..n {
        out.push(r.handle());
    }
    out
}
fn dec_attr(f: &Frame<'_>) -> Option<String> {
    assert_eq!(f.kind, 3);
    let mut r = R::new(f.body);
    let present = r.u8() != 0;
    let s = r.str();
    if present { Some(s) } else { None }
}
fn dec_drain(f: &Frame<'_>) -> (bool, u64, u64, u64, u64, u64, u32, u32) {
    assert_eq!(f.kind, 12);
    let mut r = R::new(f.body);
    let clean = r.u8() != 0;
    let ops = r.uvarint();
    let applied = r.uvarint();
    let dropped = r.uvarint();
    let failed = r.uvarint();
    let noop = r.uvarint();
    let start = r.uvarint() as u32;
    let end = r.uvarint() as u32;
    (clean, ops, applied, dropped, failed, noop, start, end)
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
fn enc_pair(a: WrapperHandle, b: WrapperHandle) -> Vec<u8> {
    let mut p = enc_handle(a);
    put_handle(&mut p, Some(b));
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
fn by_id(a: &DomHostAdapter, id: &str) -> Option<WrapperHandle> {
    dec_handle(&frame(&ok(a, DomOp::GetElementById, &enc_str(id))))
}
fn qs(a: &DomHostAdapter, sel: &str) -> Option<WrapperHandle> {
    dec_handle(&frame(&ok(a, DomOp::QuerySelector, &enc_str(sel))))
}
fn first_of_adapter(a: &DomHostAdapter, sels: &[&str]) -> Option<WrapperHandle> {
    for sel in sels {
        if let Some(h) = qs(a, sel) {
            return Some(h);
        }
    }
    None
}
fn children_of(a: &DomHostAdapter, h: WrapperHandle) -> Vec<WrapperHandle> {
    dec_handle_list(&frame(&ok(a, DomOp::Children, &enc_handle(h))))
}
fn element_children_of(a: &DomHostAdapter, h: WrapperHandle) -> Vec<WrapperHandle> {
    children_of(a, h)
        .into_iter()
        .filter(|&c| dec_number(&frame(&ok(a, DomOp::NodeType, &enc_handle(c)))) == 1)
        .collect()
}
fn contains(a: &DomHostAdapter, anc: WrapperHandle, node: WrapperHandle) -> bool {
    dec_bool(&frame(&ok(a, DomOp::Contains, &enc_pair(anc, node))))
}
fn drain(a: &DomHostAdapter) -> (bool, u64, u64, u64, u64, u64, u32, u32) {
    dec_drain(&frame(&ok(a, DomOp::Drain, &[])))
}

// ---------------------------------------------------------------------------
// Normalized extraction + direct baseline
// ---------------------------------------------------------------------------

const INNER_HTML: &str = "<em class=\"ih\">inner</em><b>bold</b> tail &amp; more";

fn norm_snapshot(doc: &Document, root: NodeId) -> String {
    let snap = doc.extraction_snapshot(root);
    let mut out = format!(
        "text={:?}|ev={}|tn={}|hn={}\n",
        snap.text, snap.elements_visited, snap.text_nodes, snap.hidden_nodes_skipped
    );
    for a in &snap.attrs {
        out.push_str(&format!("A|{}|{}|{}\n", a.tag, a.name, a.value));
    }
    for l in &snap.links {
        out.push_str(&format!(
            "L|{}|{}|{}\n",
            l.href,
            l.resolved.as_deref().unwrap_or(""),
            l.text
        ));
    }
    out
}
fn norm_extract(doc: &Document) -> String {
    let e = extract_document(doc, &NativeExtractOptions::default()).unwrap();
    let mut out = format!(
        "title={:?}|text={:?}|ev={}|tn={}|hn={}|ex={}|tr={}|sc={}|st={}|css={}\n",
        e.title,
        e.text,
        e.elements_visited,
        e.text_nodes,
        e.hidden_nodes_skipped,
        e.excluded_nodes_skipped,
        e.truncated,
        e.has_scripts,
        e.has_stylesheets,
        e.css_visibility_unresolved
    );
    for a in &e.attrs {
        out.push_str(&format!("A|{}|{}|{}\n", a.tag, a.name, a.value));
    }
    for l in &e.links {
        out.push_str(&format!(
            "L|{}|{}|{}\n",
            l.href,
            l.resolved.as_deref().unwrap_or(""),
            l.text
        ));
    }
    for n in &e.nodes {
        out.push_str(&format!("N|{}|{}\n", n.tag, n.depth));
    }
    out
}
fn import_direct(dst: &mut Document, src: &Document, id: NodeId) -> NodeId {
    match src.arena.node_type(id).unwrap() {
        NodeType::Element => {
            let n = src.node(id).unwrap();
            let e = n.data.as_element().unwrap();
            let new = dst.create_element_ns(e.tag_name.as_str(), e.namespace.as_deref());
            for a in e.attrs.iter() {
                dst.set_attribute(new, a.name.as_str(), a.value.as_str());
            }
            if let Some(ch) = src.children(id) {
                for &c in ch {
                    let nc = import_direct(dst, src, c);
                    let _ = dst.append_child(new, nc);
                }
            }
            new
        }
        NodeType::Text => {
            let t = src.node(id).unwrap().data.as_text().unwrap_or("");
            dst.create_text(t)
        }
        NodeType::Comment => {
            let c = match &src.node(id).unwrap().data {
                NodeData::Comment(c) => c.as_str(),
                _ => "",
            };
            dst.create_comment(c)
        }
        _ => dst.create_fragment(),
    }
}
fn is_ancestor(doc: &Document, anc: NodeId, mut node: NodeId) -> bool {
    while let Some(p) = doc.parent(node) {
        if p == anc {
            return true;
        }
        node = p;
    }
    false
}
fn element_children(doc: &Document, id: NodeId) -> Vec<NodeId> {
    doc.children(id)
        .map(|c| {
            c.iter()
                .copied()
                .filter(|&n| doc.arena.node_type(n) == Some(NodeType::Element))
                .collect()
        })
        .unwrap_or_default()
}
fn first_of_doc(doc: &Document, sels: &[&str]) -> Option<NodeId> {
    for sel in sels {
        if let Ok(Some(n)) = doc.query_selector(sel) {
            return Some(n);
        }
    }
    None
}
fn apply_attr_change(doc: &mut Document, id: NodeId, name: &str, change: AttrChange) {
    match change {
        AttrChange::None => {}
        AttrChange::Remove => {
            doc.remove_attribute(id, name);
        }
        AttrChange::Set(v) => {
            doc.set_attribute(id, name, &v);
        }
    }
}

fn run_baseline(html: &str) -> (String, String, String, usize) {
    let mut doc = parse_html(html);
    let root = doc
        .get_element_by_id("root")
        .or_else(|| doc.body())
        .or_else(|| doc.document_element())
        .unwrap();
    let link = doc
        .query_selector("a[href]")
        .unwrap()
        .or_else(|| doc.query_selector("a").unwrap())
        .unwrap();
    let target = first_of_doc(&doc, &[".item", ".athing", ".card", "p", "tr", "td", "div"])
        .unwrap_or(root);
    let inner_target = first_of_doc(
        &doc,
        &["#hidden-box", ".meta", ".subtext", ".summary", "p", "td", "span", "a", "div"],
    )
    .unwrap_or(target);

    doc.set_attribute(link, "data-w480", "1");
    if doc.node(link).and_then(|n| n.get_attr("title")).is_some() {
        doc.remove_attribute(link, "title");
    }
    let existing = doc.node(target).and_then(|n| n.get_attr("class")).map(|s| s.to_string());
    let ch = class_list_change(existing.as_deref(), &ClassListAction::Add("w480-cls".into())).unwrap();
    apply_attr_change(&mut doc, target, "class", ch);
    let existing = doc.node(target).and_then(|n| n.get_attr("class")).map(|s| s.to_string());
    let ch = class_list_change(
        existing.as_deref(),
        &ClassListAction::Toggle { token: "w480-tog".into(), force: Some(true) },
    )
    .unwrap();
    apply_attr_change(&mut doc, target, "class", ch);
    let existing = doc.node(target).and_then(|n| n.get_attr("style")).map(|s| s.to_string());
    let ch = style_change(
        existing.as_deref(),
        &StyleAction::SetProperty {
            property: "color".into(),
            value: "red".into(),
            priority: None,
        },
    )
    .unwrap();
    apply_attr_change(&mut doc, target, "style", ch);
    let span = doc.create_element("span");
    doc.set_attribute(span, "class", "w480-added");
    let txt = doc.create_text("added text");
    doc.append_child(span, txt).unwrap();
    doc.append_child(root, span).unwrap();
    let kids = element_children(&doc, root);
    if kids.len() >= 2 && kids[0] != target && !is_ancestor(&doc, kids[0], target) {
        let first = kids[0];
        doc.remove_child(root, first).unwrap();
        doc.append_child(root, first).unwrap();
    }
    let temp = doc.create_element("i");
    doc.append_child(root, temp).unwrap();
    doc.remove_child(root, temp).unwrap();
    doc.set_text_content(target, "updated text");
    let context = doc.node(inner_target).and_then(|n| n.tag_name()).unwrap_or("div").to_string();
    let frag = parse_html_fragment(INNER_HTML, &context);
    let existing_kids: Vec<NodeId> = doc.children(inner_target).map(|c| c.to_vec()).unwrap_or_default();
    for k in existing_kids {
        let _ = doc.remove_child(inner_target, k);
    }
    let src_html = frag.document_element().unwrap_or(NodeId(0));
    let src_ctx = frag.children(src_html).and_then(|c| c.first().copied()).unwrap_or(NodeId(0));
    let src_kids: Vec<NodeId> = frag.children(src_ctx).map(|c| c.to_vec()).unwrap_or_default();
    for c in src_kids {
        let nc = import_direct(&mut doc, &frag, c);
        doc.append_child(inner_target, nc).unwrap();
    }
    let log = Arc::new(Mutex::new(Vec::<String>::new()));
    let l1 = log.clone();
    doc.add_event_listener_with_options(
        root,
        "click",
        Box::new(move |ev: &dom::Event| {
            l1.lock().unwrap().push(format!("root-c:{:?}", ev.event_phase));
        }),
        true,
    );
    let l2 = log.clone();
    doc.add_event_listener_with_options(
        target,
        "click",
        Box::new(move |ev: &dom::Event| {
            l2.lock().unwrap().push(format!("target-b:{:?}", ev.event_phase));
        }),
        false,
    );
    let l3 = log.clone();
    doc.add_event_listener_with_options(
        target,
        "click",
        Box::new(move |_ev: &dom::Event| {
            l3.lock().unwrap().push("once".to_string());
        }),
        false,
    );
    let l4 = log.clone();
    doc.add_event_listener_with_options(
        root,
        "click",
        Box::new(move |ev: &dom::Event| {
            l4.lock().unwrap().push(format!("root-b:{:?}", ev.event_phase));
        }),
        false,
    );
    doc.dispatch_event(target, dom::Event::new("click", true, true));
    doc.dispatch_event(target, dom::Event::new("click", true, true));
    let fired = log.lock().unwrap().len();
    let body = doc.body().or_else(|| doc.document_element()).unwrap();
    (
        norm_snapshot(&doc, body),
        norm_extract(&doc),
        doc.outer_html(doc.document_element().unwrap_or(body)),
        fired,
    )
}

fn make_adapter(html: &str, log: &Arc<Mutex<Vec<(u64, String)>>>) -> DomHostAdapter {
    let l = log.clone();
    DomHostAdapter::new(parse_html(html)).with_callback(Arc::new(
        move |key: u64, ev: &ScriptEvent| {
            l.lock().unwrap().push((key, format!("{:?}", ev.event_phase())));
        },
    ))
}

/// Full W480A mutation script through `DomHostAdapter::dispatch`.
fn run_adapter_script(a: &DomHostAdapter) -> usize {
    let mut ops = 0usize;
    let root = by_id(a, "root")
        .or_else(|| dec_handle(&frame(&ok(a, DomOp::Body, &[]))))
        .or_else(|| dec_handle(&frame(&ok(a, DomOp::DocumentElement, &[]))))
        .unwrap();
    let link = qs(a, "a[href]").or_else(|| qs(a, "a")).unwrap();
    let target = first_of_adapter(a, &[".item", ".athing", ".card", "p", "tr", "td", "div"])
        .unwrap_or(root);
    let inner_target = first_of_adapter(
        a,
        &["#hidden-box", ".meta", ".subtext", ".summary", "p", "td", "span", "a", "div"],
    )
    .unwrap_or(target);
    ops += 8;

    ok(a, DomOp::SetAttr, &enc_handle_str_str(link, "data-w480", "1"));
    ops += 1;
    if dec_attr(&frame(&ok(a, DomOp::Attr, &enc_handle_str(link, "title")))).is_some() {
        ok(a, DomOp::RemoveAttr, &enc_handle_str(link, "title"));
        ops += 1;
    }
    ok(a, DomOp::ClassListAdd, &enc_handle_str(target, "w480-cls"));
    ops += 1;
    {
        let mut p = enc_handle(target);
        put_str(&mut p, "w480-tog");
        p.push(1);
        p.push(1);
        ok(a, DomOp::ClassListToggle, &p);
        ops += 1;
    }
    {
        let mut p = enc_handle_str_str(target, "color", "red");
        put_opt_str(&mut p, None);
        ok(a, DomOp::StyleSetProperty, &p);
        ops += 1;
    }
    let span = dec_handle(&frame(&ok(a, DomOp::CreateElement, &enc_str("span")))).unwrap();
    ok(a, DomOp::SetAttr, &enc_handle_str_str(span, "class", "w480-added"));
    ops += 1;
    let txt = dec_handle(&frame(&ok(a, DomOp::CreateTextNode, &enc_str("added text")))).unwrap();
    ok(a, DomOp::AppendChild, &enc_pair(span, txt));
    ops += 1;
    ok(a, DomOp::AppendChild, &enc_pair(root, span));
    ops += 1;
    let kids = element_children_of(a, root);
    if kids.len() >= 2 && kids[0] != target && !contains(a, kids[0], target) {
        ok(a, DomOp::AppendChild, &enc_pair(root, kids[0]));
        ops += 1;
    }
    let temp = dec_handle(&frame(&ok(a, DomOp::CreateElement, &enc_str("i")))).unwrap();
    ok(a, DomOp::AppendChild, &enc_pair(root, temp));
    ops += 1;
    let (clean, ..) = drain(a);
    assert!(clean);
    ok(a, DomOp::RemoveChild, &enc_pair(root, temp));
    ops += 1;
    ok(a, DomOp::SetTextContent, &enc_handle_str(target, "updated text"));
    ops += 1;
    let (clean, ..) = drain(a);
    assert!(clean);
    ok(a, DomOp::SetInnerHtml, &enc_handle_str(inner_target, INNER_HTML));
    ops += 1;
    ok(a, DomOp::AddEventListener, &enc_listener(root, "click", 1, 1));
    ok(a, DomOp::AddEventListener, &enc_listener(target, "click", 2, 0));
    ok(a, DomOp::AddEventListener, &enc_listener(target, "click", 3, 2));
    ok(a, DomOp::AddEventListener, &enc_listener(root, "click", 4, 0));
    ops += 4;
    ok(a, DomOp::DispatchEvent, &enc_dispatch(target, "click", 1 | 2));
    ok(a, DomOp::DispatchEvent, &enc_dispatch(target, "click", 1 | 2));
    ops += 2;
    let (clean, ..) = drain(a);
    assert!(clean);
    ops += 1;
    ops
}

fn run_adapter(html: &str) -> (String, String, String, usize, usize) {
    let log = Arc::new(Mutex::new(Vec::<(u64, String)>::new()));
    let a = make_adapter(html, &log);
    let ops = run_adapter_script(&a);
    let fired = log.lock().unwrap().len();
    let (snap, ext, outer) = a.with_document(|doc| {
        let body = doc.body().or_else(|| doc.document_element()).unwrap();
        (
            norm_snapshot(doc, body),
            norm_extract(doc),
            doc.outer_html(doc.document_element().unwrap_or(body)),
        )
    });
    (snap, ext, outer, fired, ops)
}

/// Same script via direct ScriptDom calls (W480A facade path) for overhead.
fn run_scriptdom_script(sd: &mut ScriptDom) -> usize {
    let mut ops = 0usize;
    let root = sd
        .get_element_by_id("root")
        .or_else(|| sd.body())
        .or_else(|| sd.document_element())
        .unwrap();
    let link = sd
        .query_selector("a[href]")
        .unwrap()
        .or_else(|| sd.query_selector("a").unwrap())
        .unwrap();
    let target = {
        let mut found = None;
        for sel in [".item", ".athing", ".card", "p", "tr", "td", "div"] {
            if let Ok(Some(h)) = sd.query_selector(sel) {
                found = Some(h);
                break;
            }
        }
        found.unwrap_or(root)
    };
    let inner_target = {
        let mut found = None;
        for sel in ["#hidden-box", ".meta", ".subtext", ".summary", "p", "td", "span", "a", "div"] {
            if let Ok(Some(h)) = sd.query_selector(sel) {
                found = Some(h);
                break;
            }
        }
        found.unwrap_or(target)
    };
    ops += 8;
    sd.set_attribute(link, "data-w480", "1").unwrap();
    ops += 1;
    if sd.has_attribute(link, "title") {
        sd.remove_attribute(link, "title").unwrap();
        ops += 1;
    }
    sd.class_list_add(target, "w480-cls").unwrap();
    ops += 1;
    sd.class_list_toggle(target, "w480-tog", Some(true)).unwrap();
    ops += 1;
    sd.set_style_property(target, "color", "red", None).unwrap();
    ops += 1;
    let span = sd.create_element("span").unwrap();
    sd.set_attribute(span, "class", "w480-added").unwrap();
    ops += 1;
    let txt = sd.create_text_node("added text").unwrap();
    sd.append_child(span, txt).unwrap();
    ops += 1;
    sd.append_child(root, span).unwrap();
    ops += 1;
    let kids = sd.children(root);
    if kids.len() >= 2 && kids[0] != target && !sd.contains(kids[0], target) {
        sd.append_child(root, kids[0]).unwrap();
        ops += 1;
    }
    let temp = sd.create_element("i").unwrap();
    sd.append_child(root, temp).unwrap();
    ops += 1;
    sd.drain().unwrap();
    sd.remove_child(root, temp).unwrap();
    ops += 1;
    sd.set_text_content(target, "updated text").unwrap();
    ops += 1;
    sd.drain().unwrap();
    sd.set_inner_html(inner_target, INNER_HTML).unwrap();
    ops += 1;
    let log = Arc::new(Mutex::new(Vec::<String>::new()));
    let l1 = log.clone();
    sd.add_event_listener(
        root,
        "click",
        Arc::new(move |ev: &ScriptEvent| {
            l1.lock().unwrap().push(format!("root-c:{:?}", ev.event_phase()));
        }),
        AddEventListenerOptions::capture(),
    )
    .unwrap();
    let l2 = log.clone();
    sd.add_event_listener(
        target,
        "click",
        Arc::new(move |ev: &ScriptEvent| {
            l2.lock().unwrap().push(format!("target-b:{:?}", ev.event_phase()));
        }),
        AddEventListenerOptions::default(),
    )
    .unwrap();
    let l3 = log.clone();
    sd.add_event_listener(
        target,
        "click",
        Arc::new(move |_ev: &ScriptEvent| {
            l3.lock().unwrap().push("once".to_string());
        }),
        AddEventListenerOptions::once(),
    )
    .unwrap();
    let l4 = log.clone();
    sd.add_event_listener(
        root,
        "click",
        Arc::new(move |ev: &ScriptEvent| {
            l4.lock().unwrap().push(format!("root-b:{:?}", ev.event_phase()));
        }),
        AddEventListenerOptions::default(),
    )
    .unwrap();
    ops += 4;
    sd.dispatch_event(target, ScriptEvent::new("click", true, true)).unwrap();
    sd.dispatch_event(target, ScriptEvent::new("click", true, true)).unwrap();
    ops += 2;
    sd.drain().unwrap();
    ops += 1;
    ops
}

fn profile_stack(name: &str, html: &str) {
    let bytes = html.len();
    let (p_med, p_min) = med_min_cpu_us(15, || {
        black_box(parse_html(html));
    });
    begin();
    let doc = parse_html(html);
    let pc = end();
    drop(doc);

    // Whole adapter stack: parse + adapter script + extraction (allocs + digests).
    begin();
    let log = Arc::new(Mutex::new(Vec::<(u64, String)>::new()));
    let a = make_adapter(html, &log);
    let ops = run_adapter_script(&a);
    let fired = log.lock().unwrap().len();
    let (snap_digest, ext_digest, outer_digest) = a.with_document(|doc| {
        let body = doc.body().or_else(|| doc.document_element()).unwrap();
        let snap = norm_snapshot(doc, body);
        let ext = norm_extract(doc);
        let outer = doc.outer_html(doc.document_element().unwrap_or(body));
        (digest_str(&snap), digest_str(&ext), digest_str(&outer))
    });
    let sc = end();
    drop(a);
    // Wall ms (no alloc counting): median of 3 runs.
    let mut stack_v = Vec::new();
    for _ in 0..3 {
        let t = Instant::now();
        let log = Arc::new(Mutex::new(Vec::<(u64, String)>::new()));
        let a = make_adapter(html, &log);
        let _ = run_adapter_script(&a);
        let _ = a.with_document(|doc| {
            let body = doc.body().or_else(|| doc.document_element()).unwrap();
            let _ = norm_snapshot(doc, body);
            let _ = norm_extract(doc);
            let _ = doc.outer_html(doc.document_element().unwrap_or(body));
        });
        stack_v.push(t.elapsed().as_secs_f64() * 1000.0);
    }
    stack_v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let stack_ms = stack_v[1];

    // Retained bytes of the whole adapter stack (parse + script, no extraction).
    begin();
    let log2 = Arc::new(Mutex::new(Vec::<(u64, String)>::new()));
    let a2 = make_adapter(html, &log2);
    let _ = run_adapter_script(&a2);
    let retained = end().retained;
    drop(a2);

    // Equivalence vs direct-mutation baseline.
    let (bsnap, bext, bouter, bfired) = run_baseline(html);
    let (asnap, aext, aouter, afired, _) = run_adapter(html);
    let eq_snap = asnap == bsnap;
    let eq_ext = aext == bext;
    let eq_outer = aouter == bouter;
    let eq_fired = afired == 7 && bfired == 8;

    // Direct ScriptDom stack (parse + script + extraction), median of 3.
    let mut sd_v = Vec::new();
    for _ in 0..3 {
        let t2 = Instant::now();
        let mut sd = ScriptDom::new(parse_html(html));
        let _ = run_scriptdom_script(&mut sd);
        let doc2 = sd.into_document().unwrap();
        let body2 = doc2.body().or_else(|| doc2.document_element()).unwrap();
        let _ = norm_snapshot(&doc2, body2);
        let _ = norm_extract(&doc2);
        let _ = doc2.outer_html(doc2.document_element().unwrap_or(body2));
        sd_v.push(t2.elapsed().as_secs_f64() * 1000.0);
    }
    sd_v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let sd_stack_ms = sd_v[1];

    // Script-only timing (parse + script, no extraction), 5 runs median.
    let mut av = Vec::new();
    let mut sv = Vec::new();
    for _ in 0..5 {
        let t = Instant::now();
        let log = Arc::new(Mutex::new(Vec::<(u64, String)>::new()));
        let a = make_adapter(html, &log);
        let _ = run_adapter_script(&a);
        av.push(t.elapsed().as_secs_f64() * 1000.0);
        let t = Instant::now();
        let mut sd = ScriptDom::new(parse_html(html));
        let _ = run_scriptdom_script(&mut sd);
        sv.push(t.elapsed().as_secs_f64() * 1000.0);
    }
    av.sort_by(|a, b| a.partial_cmp(b).unwrap());
    sv.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let a_med = av[2];
    let s_med = sv[2];

    println!(
        "STACK {name} bytes={bytes} parse_med_us={p_med:.1} parse_min_us={p_min:.1} parse_allocs={} parse_retained={} adapter_stack_ms={stack_ms:.3} adapter_allocs={} adapter_alloc_bytes={} adapter_reallocs={} adapter_retained={retained} scriptdom_stack_ms={sd_stack_ms:.3} adapter_script_med_ms={a_med:.3} scriptdom_script_med_ms={s_med:.3} script_ratio={:.2} ops={ops} fired={fired} snap_digest={snap_digest:016x} ext_digest={ext_digest:016x} outer_digest={outer_digest:016x} eq_snap={eq_snap} eq_ext={eq_ext} eq_outer={eq_outer} eq_fired={eq_fired}",
        pc.calls,
        pc.retained,
        sc.calls,
        sc.bytes,
        sc.reallocs,
        a_med / s_med
    );
    if !(eq_snap && eq_ext && eq_outer && eq_fired) {
        println!("MISMATCH {name}: snap={eq_snap} ext={eq_ext} outer={eq_outer} fired={eq_fired}");
    }
}

const OPS_HTML: &str = "<!DOCTYPE html><html><head><title>Ops</title></head><body>\
<div id='root' class='wrap main' data-k='v'>\
  <p id='p1' class='item'>hello <span id='s1'>world</span></p>\
  <p id='p2' class='item special'>second</p>\
  <a id='link' href='/a'>One</a>\
  <input id='input' name='q' value='x'>\
</div></body></html>";

fn check_errors() {
    let a = DomHostAdapter::new(parse_html(OPS_HTML));
    let tmp = dec_handle(&frame(&ok(&a, DomOp::CreateElement, &enc_str("i")))).unwrap();
    ok(&a, DomOp::Release, &enc_handle(tmp));
    let stale = call(&a, DomOp::Tag, &enc_handle(tmp)).0;
    let mut out = Vec::new();
    let invalid_op = a.dispatch_code(9999, &[], &mut out);
    let invalid_payload = a.dispatch(DomOp::Live, &[1], &mut out);
    let doc = Arc::new(parse_html(OPS_HTML));
    let shared = DomHostAdapter::from_arc(doc.clone());
    let shared_st = call(&shared, DomOp::CreateElement, &enc_str("b")).0;
    drop(doc);
    let p1 = by_id(&a, "p1").unwrap();
    a.with_document(|d| d.journal.set_cap(1));
    ok(&a, DomOp::SetAttr, &enc_handle_str_str(p1, "data-a", "1"));
    let journal_full = call(&a, DomOp::SetAttr, &enc_handle_str_str(p1, "data-b", "2")).0;
    a.with_document(|d| d.journal.set_cap(8192));
    ok(&a, DomOp::Drain, &[]);
    println!(
        "ERRORS stale={:?} invalid_op={:?} invalid_payload={:?} shared={:?} journal_full={:?}",
        stale, invalid_op, invalid_payload, shared_st, journal_full
    );
}

fn check_events_and_journal() {
    let log = Arc::new(Mutex::new(Vec::<(u64, String)>::new()));
    let l = log.clone();
    let a = DomHostAdapter::new(parse_html(OPS_HTML)).with_callback(Arc::new(
        move |key: u64, ev: &ScriptEvent| {
            l.lock().unwrap().push((key, format!("{:?}", ev.event_phase())));
        },
    ));
    let div = by_id(&a, "root").unwrap();
    let p1 = by_id(&a, "p1").unwrap();
    let s1 = by_id(&a, "s1").unwrap();
    for (target, key, flags) in [
        (div, 1u64, 1u8),
        (div, 2, 0),
        (p1, 3, 1),
        (p1, 4, 0),
        (s1, 5, 1),
        (s1, 6, 0),
    ] {
        ok(&a, DomOp::AddEventListener, &enc_listener(target, "click", key, flags));
    }
    ok(&a, DomOp::AddEventListener, &enc_listener(s1, "click", 7, 2));
    ok(&a, DomOp::DispatchEvent, &enc_dispatch(s1, "click", 1 | 2));
    ok(&a, DomOp::DispatchEvent, &enc_dispatch(s1, "click", 1 | 2));
    let ev_log = log.lock().unwrap().clone();
    let keys: Vec<u64> = ev_log.iter().map(|e| e.0).collect();
    let phases: Vec<&str> = ev_log.iter().map(|e| e.1.as_str()).collect();
    println!(
        "EVENTS fired={} keys={:?} phases={:?}",
        ev_log.len(),
        keys,
        phases
    );

    // journal drain sync + epoch/scan-cache invalidation
    let b = DomHostAdapter::new(parse_html(OPS_HTML));
    let bp1 = by_id(&b, "p1").unwrap();
    let epoch0 = frame(&ok(&b, DomOp::Live, &[])).epoch;
    ok(&b, DomOp::SetAttr, &enc_handle_str_str(bp1, "data-x", "1"));
    ok(&b, DomOp::ClassListAdd, &enc_handle_str(bp1, "fresh"));
    let pending_before = dec_number(&frame(&ok(&b, DomOp::JournalPending, &[])));
    let needs_before = dec_bool(&frame(&ok(&b, DomOp::NeedsDrain, &[])));
    let attr_before = dec_attr(&frame(&ok(&b, DomOp::Attr, &enc_handle_str(bp1, "data-x"))));
    let q_before = dec_handle_list(&frame(&ok(&b, DomOp::QuerySelectorAll, &enc_str(".fresh")))).len();
    let (clean, ops, applied, dropped, failed, noop, start, end) = drain(&b);
    let attr_after = dec_attr(&frame(&ok(&b, DomOp::Attr, &enc_handle_str(bp1, "data-x"))));
    let q_after = dec_handle_list(&frame(&ok(&b, DomOp::QuerySelectorAll, &enc_str(".fresh")))).len();
    let _ = ok(&b, DomOp::QuerySelectorAll, &enc_str(".fresh"));
    let st1 = b.with_document(|d| d.scan_cache_stats());
    ok(&b, DomOp::ClassListRemove, &enc_handle_str(bp1, "fresh"));
    drain(&b);
    let q_removed = dec_handle_list(&frame(&ok(&b, DomOp::QuerySelectorAll, &enc_str(".fresh")))).len();
    let st2 = b.with_document(|d| d.scan_cache_stats());
    println!(
        "JOURNAL pending_before={pending_before} needs_before={needs_before} attr_before={attr_before:?} q_before={q_before} drain_clean={clean} ops={ops} applied={applied} dropped={dropped} failed={failed} noop={noop} epoch={epoch0}->{start}->{end} attr_after={attr_after:?} q_after={q_after} q_removed={q_removed} cache_hits={} cache_invalidations={}->{} cache_epoch={}->{}",
        st1.hits, st1.invalidations, st2.invalidations, st1.epoch, st2.epoch
    );
}

fn plateau_100k(hn: &str) {
    let a = DomHostAdapter::new(parse_html(
        "<html><body><div id='root'><p id='p1' class='a'>one</p><p id='p2'>two</p></div></body></html>",
    ));
    let root = by_id(&a, "root").unwrap();
    let p1 = by_id(&a, "p1").unwrap();
    let churn = dec_handle(&frame(&ok(&a, DomOp::CreateElement, &enc_str("span")))).unwrap();
    let hnode = dec_handle(&frame(&ok(&a, DomOp::CreateElement, &enc_str("u")))).unwrap();
    let hnode_id = dec_node_id(&frame(&ok(&a, DomOp::Resolve, &enc_handle(hnode)))).unwrap();
    for _ in 0..3 {
        let id = dec_number(&frame(&ok(&a, DomOp::AddEventListener, &enc_listener(root, "click", 1, 0))));
        ok(&a, DomOp::DispatchEvent, &enc_dispatch(root, "click", 0));
        let mut rm = enc_handle(root);
        put_str(&mut rm, "click");
        put_uvarint(&mut rm, id);
        ok(&a, DomOp::RemoveEventListener, &rm);
        ok(&a, DomOp::SetAttr, &enc_handle_str_str(p1, "data-r", "x"));
        ok(&a, DomOp::AppendChild, &enc_pair(root, churn));
        drain(&a);
        ok(&a, DomOp::RemoveChild, &enc_pair(root, churn));
        drain(&a);
    }
    let cap_warm = a.with_document(|d| d.journal_snapshot().capacity_entries);
    let live_warm = dec_number(&frame(&ok(&a, DomOp::Live, &[])));
    let rss_before = rss_kb();
    let t = Instant::now();
    let mut total_ops = 0usize;
    for round in 0..50 {
        for i in 0..1000 {
            let id = dec_number(&frame(&ok(&a, DomOp::AddEventListener, &enc_listener(root, "click", 1, 0))));
            ok(&a, DomOp::DispatchEvent, &enc_dispatch(root, "click", 0));
            let mut rm = enc_handle(root);
            put_str(&mut rm, "click");
            put_uvarint(&mut rm, id);
            ok(&a, DomOp::RemoveEventListener, &rm);
            ok(&a, DomOp::SetAttr, &enc_handle_str_str(p1, "data-r", &format!("{round}-{i}")));
            total_ops += 4;
        }
        for _ in 0..500 {
            ok(&a, DomOp::AppendChild, &enc_pair(root, churn));
            drain(&a);
            ok(&a, DomOp::RemoveChild, &enc_pair(root, churn));
            drain(&a);
            total_ops += 2;
        }
        for _ in 0..500 {
            let h = dec_handle(&frame(&ok(&a, DomOp::Ensure, &enc_u64(hnode_id as u64)))).unwrap();
            ok(&a, DomOp::Release, &enc_handle(h));
            total_ops += 2;
        }
        let _ = dec_handle(&frame(&ok(&a, DomOp::Ensure, &enc_u64(hnode_id as u64))));
    }
    let ms = t.elapsed().as_secs_f64() * 1000.0;
    let cap_after = a.with_document(|d| d.journal_snapshot().capacity_entries);
    let listeners = dec_number(&frame(&ok(&a, DomOp::ListenerCount, &[])));
    let pending = dec_number(&frame(&ok(&a, DomOp::JournalPending, &[])));
    let live_after = dec_number(&frame(&ok(&a, DomOp::Live, &[])));
    let rss_after = rss_kb();
    let _ = ok(&a, DomOp::QuerySelectorAll, &enc_str(".a"));
    let st = a.with_document(|d| d.scan_cache_stats());
    println!(
        "PLATEAU100K ops={total_ops} ms={ms:.1} ns_per_op={:.1} journal_cap_warm={cap_warm} journal_cap_after={cap_after} listeners={listeners} pending={pending} live_warm={live_warm} live_after={live_after} rss_before={rss_before}KB rss_after={rss_after}KB delta={}KB scan_cache_bytes={}",
        ms * 1e6 / total_ops as f64,
        rss_after as i64 - rss_before as i64,
        st.approx_bytes
    );
    let _ = hn;
}

fn main() {
    let (hn, hn_src) = load("/tmp/opencode/w400a-hn.html", synth_hn);
    let (mb, mb_src) = load("/tmp/opencode/w400a-1mb.html", synth_table);
    let (gh, gh_src) = load("/tmp/opencode/w459a-github.html", || {
        "<html><body><div class=\"a\">x</div></body></html>".to_string()
    });
    let (tab, tab_src) = load("/tmp/opencode/w435a-table.html", synth_table);
    let (emp, emp_src) = load("/tmp/opencode/w447a-emptydiv.html", synth_empty_div);
    let next = synth_next();
    println!(
        "fixtures: HN={} ({hn_src}) 1MB={} ({mb_src}) GITHUB={} ({gh_src}) TABLE={} ({tab_src}) EMPTYDIV={} ({emp_src}) NEXT={} (synthetic)",
        hn.len(), mb.len(), gh.len(), tab.len(), emp.len(), next.len()
    );

    // Startup: Document::new + tiny parse.
    let (e_med, e_min) = med_min_cpu_us(200, || {
        black_box(Document::new());
    });
    let (t_med, t_min) = med_min_cpu_us(200, || {
        black_box(parse_html("<!doctype html><html><body><p>x</p></body></html>"));
    });
    println!(
        "startup: Document::new med_us={e_med:.3} min_us={e_min:.3}; tiny parse med_us={t_med:.3} min_us={t_min:.3}"
    );

    // Parse CPU med/min + retained bytes per fixture (W471A comparison).
    let w471a = [
        ("HN", 269_303i64),
        ("1MB", 4_727_127),
        ("GITHUB", 6_491_259),
        ("TABLE", 12_950_716),
        ("EMPTYDIV", 18_870_796),
    ];
    for (name, html) in [
        ("HN", &hn),
        ("1MB", &mb),
        ("GITHUB", &gh),
        ("TABLE", &tab),
        ("EMPTYDIV", &emp),
        ("NEXT", &next),
    ] {
        let (med, min) = med_min_cpu_us(15, || {
            black_box(parse_html(html));
        });
        begin();
        let doc = parse_html(html);
        let c = end();
        drop(doc);
        let exp = w471a.iter().find(|(n, _)| *n == name).map(|(_, v)| *v);
        match exp {
            Some(e) => println!(
                "PARSE {name} bytes={} med_us={med:.1} min_us={min:.1} allocs={} retained={} w471a_retained={e} delta={}",
                html.len(),
                c.calls,
                c.retained,
                c.retained - e
            ),
            None => println!(
                "PARSE {name} bytes={} med_us={med:.1} min_us={min:.1} allocs={} retained={}",
                html.len(),
                c.calls,
                c.retained
            ),
        }
    }

    // Full adapter stack on HN + Next.js-like scripted fixture + 1MB.
    profile_stack("HN", &hn);
    profile_stack("NEXT", &next);
    profile_stack("1MB", &mb);

    check_errors();
    check_events_and_journal();
    plateau_100k(&hn);

    // 20-doc marginal RSS.
    for (name, html) in [("HN", &hn), ("1MB", &mb), ("GITHUB", &gh), ("NEXT", &next)] {
        let base = rss_kb();
        let docs: Vec<Document> = (0..20).map(|_| parse_html(html)).collect();
        let after = rss_kb();
        println!(
            "rss20 {name}: base={base}KB after={after}KB delta={}KB per_doc={:.1}KB docs={}",
            after - base,
            (after - base) as f64 / 20.0,
            docs.len()
        );
        drop(docs);
    }
}
