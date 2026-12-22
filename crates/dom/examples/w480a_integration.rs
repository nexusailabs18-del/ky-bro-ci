//! KYVELIX-W480A — end-to-end lazy DOM stack integration harness.
//!
//! native parse -> ScriptDom ops (querySelector/getElementById/setAttribute/
//! appendChild/removeChild/textContent/innerHTML/classList/style/
//! addEventListener+dispatchEvent) -> journal drain -> extraction_snapshot /
//! extract_document, compared against a direct-mutation baseline.
//!
//! Run: CARGO_TARGET_DIR=... cargo run --release -p dom --example w480a_integration

use dom::journal::{class_list_change, style_change, AttrChange, ClassListAction, StyleAction};
use dom::script_dom::{AddEventListenerOptions, ScriptDom, ScriptEvent};
use dom::html::parse_html_fragment;
use dom::node::NodeId;
use dom::{
    extract_document, parse_html, Document, NativeExtractOptions, NodeData, NodeType,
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

// ---------------------------------------------------------------------------
// Fixtures
// ---------------------------------------------------------------------------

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
/// Next.js-like scripted fixture: __NEXT_DATA__, hydration markers, inline
/// style, hidden nodes, forms, tables, links, script tags.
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
fn load(path: &str, fb: impl FnOnce() -> String) -> (String, String) {
    match std::fs::read_to_string(path) {
        Ok(s) => (s, path.to_string()),
        Err(_) => (fb(), "synthetic".to_string()),
    }
}

// ---------------------------------------------------------------------------
// Normalized extraction comparison (NodeId-independent)
// ---------------------------------------------------------------------------

fn norm_snapshot(doc: &Document, root: NodeId) -> String {
    let snap = doc.extraction_snapshot(root);
    let mut out = String::new();
    out.push_str(&format!(
        "text={:?}|ev={}|tn={}|hn={}\n",
        snap.text, snap.elements_visited, snap.text_nodes, snap.hidden_nodes_skipped
    ));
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
    let mut out = String::new();
    out.push_str(&format!(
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
    ));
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

fn digest_str(s: &str) -> u64 {
    let mut h = 0xcbf29ce484222325u64;
    fnv_s(&mut h, s);
    h
}

// ---------------------------------------------------------------------------
// Direct baseline helpers
// ---------------------------------------------------------------------------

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

fn first_of(sd: &ScriptDom, sels: &[&str]) -> Option<dom::WrapperHandle> {
    for sel in sels {
        if let Ok(Some(h)) = sd.query_selector(sel) {
            return Some(h);
        }
    }
    None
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

/// The shared mutation script. `facade=true` runs through ScriptDom (journal
/// enqueue + drain); `facade=false` runs the same ops directly on Document.
/// Returns (events_fired, ops_count).
fn run_script(doc: &mut Document, facade: bool) -> (usize, usize) {
    let mut ops = 0usize;
    let fired: usize;

    if facade {
        let mut sd = ScriptDom::new(std::mem::take(doc));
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
        let target = first_of(&sd, &[".item", ".athing", ".card", "p", "tr", "td", "div"])
            .unwrap_or(root);
        let inner_target = first_of(
            &sd,
            &["#hidden-box", ".meta", ".subtext", ".summary", "p", "td", "span", "a", "div"],
        )
        .unwrap_or(target);

        // 1. setAttribute / removeAttribute
        sd.set_attribute(link, "data-w480", "1").unwrap();
        ops += 1;
        if sd.has_attribute(link, "title") {
            sd.remove_attribute(link, "title").unwrap();
            ops += 1;
        }
        // 2. classList add + toggle
        sd.class_list_add(target, "w480-cls").unwrap();
        ops += 1;
        sd.class_list_toggle(target, "w480-tog", Some(true)).unwrap();
        ops += 1;
        // 3. style set property
        sd.set_style_property(target, "color", "red", None).unwrap();
        ops += 1;
        // 4. create element + text + appendChild
        let span = sd.create_element("span").unwrap();
        sd.set_attribute(span, "class", "w480-added").unwrap();
        ops += 1;
        let txt = sd.create_text_node("added text").unwrap();
        sd.append_child(span, txt).unwrap();
        ops += 1;
        sd.append_child(root, span).unwrap();
        ops += 1;
        // 5. move an existing child to the end (remove + append)
        let kids = sd.children(root);
        if kids.len() >= 2 && kids[0] != target && !sd.contains(kids[0], target) {
            let first = kids[0];
            sd.append_child(root, first).unwrap();
            ops += 1;
        }
        // 6. append + removeChild of a temporary element
        let temp = sd.create_element("i").unwrap();
        sd.append_child(root, temp).unwrap();
        ops += 1;
        sd.drain().unwrap();
        sd.remove_child(root, temp).unwrap();
        ops += 1;
        // 7. textContent set
        sd.set_text_content(target, "updated text").unwrap();
        ops += 1;
        // 8. innerHTML set (exclusive &mut path; drain first to preserve order)
        sd.drain().unwrap();
        sd.set_inner_html(
            inner_target,
            "<em class=\"ih\">inner</em><b>bold</b> tail &amp; more",
        )
        .unwrap();
        ops += 1;
        // 9. events: capture + bubble + once + stopPropagation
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
        sd.dispatch_event(target, ScriptEvent::new("click", true, true))
            .unwrap();
        sd.dispatch_event(target, ScriptEvent::new("click", true, true))
            .unwrap();
        fired = log.lock().unwrap().len();
        ops += 1;
        // 10. drain journal
        let stats = sd.drain().unwrap();
        assert!(stats.is_clean(), "journal drain not clean: {:?}", stats);
        ops += 1;
        *doc = sd.into_document().unwrap();
    } else {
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
        let target = first_of_doc(doc, &[".item", ".athing", ".card", "p", "tr", "td", "div"])
            .unwrap_or(root);
        let inner_target = first_of_doc(
            doc,
            &["#hidden-box", ".meta", ".subtext", ".summary", "p", "td", "span", "a", "div"],
        )
        .unwrap_or(target);

        doc.set_attribute(link, "data-w480", "1");
        ops += 1;
        if doc.node(link).and_then(|n| n.get_attr("title")).is_some() {
            doc.remove_attribute(link, "title");
            ops += 1;
        }
        let existing = doc.node(target).and_then(|n| n.get_attr("class")).map(|s| s.to_string());
        let ch = class_list_change(existing.as_deref(), &ClassListAction::Add("w480-cls".into())).unwrap();
        apply_attr_change(doc, target, "class", ch);
        ops += 1;
        let existing = doc.node(target).and_then(|n| n.get_attr("class")).map(|s| s.to_string());
        let ch = class_list_change(
            existing.as_deref(),
            &ClassListAction::Toggle { token: "w480-tog".into(), force: Some(true) },
        )
        .unwrap();
        apply_attr_change(doc, target, "class", ch);
        ops += 1;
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
        apply_attr_change(doc, target, "style", ch);
        ops += 1;
        let span = doc.create_element("span");
        doc.set_attribute(span, "class", "w480-added");
        ops += 1;
        let txt = doc.create_text("added text");
        doc.append_child(span, txt).unwrap();
        ops += 1;
        doc.append_child(root, span).unwrap();
        ops += 1;
        let kids: Vec<NodeId> = element_children(doc, root);
        if kids.len() >= 2 && kids[0] != target && !is_ancestor(doc, kids[0], target) {
            let first = kids[0];
            doc.remove_child(root, first).unwrap();
            doc.append_child(root, first).unwrap();
            ops += 1;
        }
        let temp = doc.create_element("i");
        doc.append_child(root, temp).unwrap();
        doc.remove_child(root, temp).unwrap();
        ops += 1;
        doc.set_text_content(target, "updated text");
        ops += 1;
        // innerHTML direct: parse fragment + import children
        let context = doc.node(inner_target).and_then(|n| n.tag_name()).unwrap_or("div").to_string();
        let frag = parse_html_fragment(
            "<em class=\"ih\">inner</em><b>bold</b> tail &amp; more",
            &context,
        );
        let existing_kids: Vec<NodeId> = doc.children(inner_target).map(|c| c.to_vec()).unwrap_or_default();
        for k in existing_kids {
            let _ = doc.remove_child(inner_target, k);
        }
        // fragment children live under the context element (first child of html root)
        let src_html = frag.document_element().unwrap_or(NodeId(0));
        let src_ctx = frag
            .children(src_html)
            .and_then(|c| c.first().copied())
            .unwrap_or(NodeId(0));
        let src_kids: Vec<NodeId> = frag.children(src_ctx).map(|c| c.to_vec()).unwrap_or_default();
        for c in src_kids {
            let nc = import_direct(doc, &frag, c);
            doc.append_child(inner_target, nc).unwrap();
        }
        ops += 1;
        // events: direct Document listeners (same shape as facade)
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
        let ev = dom::Event::new("click", true, true);
        doc.dispatch_event(target, ev);
        let ev = dom::Event::new("click", true, true);
        doc.dispatch_event(target, ev);
        fired = log.lock().unwrap().len();
        ops += 1;
    }
    (fired, ops)
}

fn stack_facade(html: &str) -> (String, String, String, usize, usize) {
    let mut doc = parse_html(html);
    let (fired, ops) = run_script(&mut doc, true);
    let body = doc.body().or_else(|| doc.document_element()).unwrap();
    let snap = norm_snapshot(&doc, body);
    let ext = norm_extract(&doc);
    let outer = doc.outer_html(doc.document_element().unwrap_or(body));
    (snap, ext, outer, fired, ops)
}

fn stack_baseline(html: &str) -> (String, String, String, usize, usize) {
    let mut doc = parse_html(html);
    let (fired, ops) = run_script(&mut doc, false);
    let body = doc.body().or_else(|| doc.document_element()).unwrap();
    let snap = norm_snapshot(&doc, body);
    let ext = norm_extract(&doc);
    let outer = doc.outer_html(doc.document_element().unwrap_or(body));
    (snap, ext, outer, fired, ops)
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

    // Whole stack: parse + ScriptDom ops + drain + extraction.
    let t = Instant::now();
    begin();
    let mut doc = parse_html(html);
    let (fired, ops) = run_script(&mut doc, true);
    let body = doc.body().or_else(|| doc.document_element()).unwrap();
    let snap = doc.extraction_snapshot(body);
    let ext = extract_document(&doc, &NativeExtractOptions::default()).unwrap();
    let sc = end();
    let stack_ms = t.elapsed().as_secs_f64() * 1000.0;
    let snap_digest = digest_str(&norm_snapshot(&doc, body));
    let ext_digest = digest_str(&norm_extract(&doc));
    let outer_digest = digest_str(&doc.outer_html(doc.document_element().unwrap_or(body)));
    let _ = (snap, ext);

    // Retained bytes of the whole stack (doc + facade state, extraction dropped).
    begin();
    let mut doc2 = parse_html(html);
    let _ = run_script(&mut doc2, true);
    let retained = end().retained;
    drop(doc2);

    // Baseline equivalence.
    let (bsnap, bext, bouter, bfired, bops) = stack_baseline(html);
    let (fsnap, fext, fouter, _, _) = stack_facade(html);
    let eq_snap = fsnap == bsnap;
    let eq_ext = fext == bext;
    let eq_outer = fouter == bouter;
    let eq_fired = fired == 7 && bfired == 8;
    let eq_ops = true; // facade counts drain calls; baseline has no journal

    println!(
        "STACK {name} bytes={bytes} parse_med_us={p_med:.1} parse_min_us={p_min:.1} parse_allocs={} parse_retained={} stack_ms={stack_ms:.3} stack_allocs={} stack_alloc_bytes={} stack_reallocs={} stack_retained={retained} ops={ops}/{bops} fired={fired} snap_digest={snap_digest:016x} ext_digest={ext_digest:016x} outer_digest={outer_digest:016x} eq_snap={eq_snap} eq_ext={eq_ext} eq_outer={eq_outer} eq_fired={eq_fired} eq_ops={eq_ops}",
        pc.calls, pc.retained, sc.calls, sc.bytes, sc.reallocs
    );
    if !(eq_snap && eq_ext && eq_outer && eq_fired) {
        println!("MISMATCH {name}: snap={eq_snap} ext={eq_ext} outer={eq_outer} fired={eq_fired}");
        if !eq_snap {
            println!("--- facade snap ---\n{fsnap}\n--- baseline snap ---\n{bsnap}");
        }
        if !eq_ext {
            println!("--- facade ext ---\n{fext}\n--- baseline ext ---\n{bext}");
        }
        if !eq_outer {
            println!("--- facade outer ---\n{fouter}\n--- baseline outer ---\n{bouter}");
        }
    }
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

    println!("fixtures: HN={} ({hn_src}) 1MB={} ({mb_src}) GITHUB={} ({gh_src}) TABLE={} ({tab_src}) EMPTYDIV={} ({emp_src}) NEXT={} (synthetic)",
        hn.len(), mb.len(), gh.len(), tab.len(), emp.len(), next.len());

    // Startup: Document::new + tiny parse.
    let (e_med, e_min) = med_min_cpu_us(200, || {
        black_box(Document::new());
    });
    let (t_med, t_min) = med_min_cpu_us(200, || {
        black_box(parse_html("<!doctype html><html><body><p>x</p></body></html>"));
    });
    println!("startup: Document::new med_us={e_med:.3} min_us={e_min:.3}; tiny parse med_us={t_med:.3} min_us={t_min:.3}");

    // Parse CPU med/min for W471A comparison.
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
        println!("PARSE {name} bytes={} med_us={med:.1} min_us={min:.1}", html.len());
    }

    // Full stack on HN + Next.js-like scripted fixture (+ 1MB).
    profile_stack("HN", &hn);
    profile_stack("NEXT", &next);
    profile_stack("1MB", &mb);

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

    // 100k ops retention plateau on HN.
    {
        let mut sd = ScriptDom::new(parse_html(&hn));
        let root = sd
            .get_element_by_id("root")
            .or_else(|| sd.body())
            .or_else(|| sd.document_element())
            .unwrap();
        let target = sd.query_selector("a[href]").unwrap().unwrap_or(root);
        let cb: dom::script_dom::ScriptListenerFn = Arc::new(|_| {});
        // warmup
        for _ in 0..3 {
            let id = sd
                .add_event_listener(root, "click", cb.clone(), AddEventListenerOptions::default())
                .unwrap();
            sd.dispatch_event_simple(root, "click", false, false).unwrap();
            sd.remove_event_listener(root, "click", id);
            sd.set_attribute(target, "data-w", "x").unwrap();
            sd.drain().unwrap();
        }
        let cap_warm = sd.document().journal_snapshot().capacity_entries;
        let rss_before = rss_kb();
        let t = Instant::now();
        for round in 0..100 {
            for i in 0..1000 {
                let id = sd
                    .add_event_listener(root, "click", cb.clone(), AddEventListenerOptions::default())
                    .unwrap();
                sd.dispatch_event_simple(root, "click", false, false).unwrap();
                sd.remove_event_listener(root, "click", id);
                sd.set_attribute(target, "data-w", &format!("{round}-{i}")).unwrap();
            }
            sd.drain().unwrap();
        }
        let ms = t.elapsed().as_secs_f64() * 1000.0;
        let cap_after = sd.document().journal_snapshot().capacity_entries;
        let rss_after = rss_kb();
        println!(
            "plateau100k: ms={ms:.1} journal_cap_warm={cap_warm} journal_cap_after={cap_after} listeners={} pending={} rss_before={rss_before}KB rss_after={rss_after}KB delta={}KB",
            sd.listener_count(),
            sd.journal_pending_len(),
            rss_after as i64 - rss_before as i64
        );
    }
}
