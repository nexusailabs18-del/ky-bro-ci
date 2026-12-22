//! KYVELIX-W435A — deterministic parser allocation regression + structure
//! check (no wall-clock thresholds, so it is CI-stable under host load).

use dom::{parse_html, NodeType};
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

struct CountingAlloc;
static ENABLED: AtomicBool = AtomicBool::new(false);
static CALLS: AtomicU64 = AtomicU64::new(0);
static REALLOCS: AtomicU64 = AtomicU64::new(0);

unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let p = unsafe { System.alloc(layout) };
        if !p.is_null() && ENABLED.load(Ordering::Relaxed) {
            CALLS.fetch_add(1, Ordering::Relaxed);
        }
        p
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let p = unsafe { System.alloc_zeroed(layout) };
        if !p.is_null() && ENABLED.load(Ordering::Relaxed) {
            CALLS.fetch_add(1, Ordering::Relaxed);
        }
        p
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let p = unsafe { System.realloc(ptr, layout, new_size) };
        if !p.is_null() && ENABLED.load(Ordering::Relaxed) {
            REALLOCS.fetch_add(1, Ordering::Relaxed);
        }
        p
    }
}
#[global_allocator]
static ALLOC: CountingAlloc = CountingAlloc;

fn fixture() -> String {
    let mut s = String::with_capacity(512 * 1024);
    s.push_str("<!doctype html><html><head><title>perf</title></head><body>");
    let row = "<div class=\"item row\" data-k=\"v\"><span class=\"t\">text &amp; more</span><a href=\"/p\">link</a></div>\n";
    for _ in 0..4096 {
        s.push_str(row);
    }
    s.push_str("</body></html>");
    s
}

#[test]
fn parse_alloc_budget_and_structure() {
    let html = fixture();
    CALLS.store(0, Ordering::Relaxed);
    REALLOCS.store(0, Ordering::Relaxed);
    ENABLED.store(true, Ordering::Relaxed);
    let doc = parse_html(&html);
    ENABLED.store(false, Ordering::Relaxed);
    let calls = CALLS.load(Ordering::Relaxed);
    let reallocs = REALLOCS.load(Ordering::Relaxed);
    eprintln!("W435A synthetic bytes={} alloc_calls={calls} reallocs={reallocs}", html.len());

    let mut elements = 0usize;
    let mut texts = 0usize;
    let mut attrs = 0usize;
    for i in 0..doc.arena.len() as u32 {
        match doc.arena.node_type(dom::node::NodeId(i)) {
            Some(NodeType::Element) => {
                elements += 1;
                attrs += doc.node(dom::node::NodeId(i)).unwrap().data.as_element().unwrap().attrs.len();
            }
            Some(NodeType::Text) => texts += 1,
            _ => {}
        }
    }
    assert_eq!(elements, 3 * 4096 + 4, "div/span/a rows + html/head/title/body");
    assert_eq!(texts, 3 * 4096 + 1, "span/link/newline text nodes + title");
    assert_eq!(attrs, 4 * 4096, "class+data-k+class+href per row");
    assert!(calls <= 60_000, "parse alloc regression: {calls} calls");
    assert!(reallocs <= 200, "parse realloc regression: {reallocs}");
    let body = doc.body().expect("body");
    let text = doc.text_content(body);
    assert_eq!(text.matches("text & more").count(), 4096);
    assert_eq!(text.matches("link").count(), 4096);
}
