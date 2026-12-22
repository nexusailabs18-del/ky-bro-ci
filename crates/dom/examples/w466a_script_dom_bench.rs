//! KYVELIX-W466A — ScriptDom facade microbenchmarks (10k ops each).
//!
//! Run: cargo run --release -p dom --example w466a_script_dom_bench

use dom::events::Event;
use dom::script_dom::{AddEventListenerOptions, ScriptDom, ScriptEvent};
use dom::parse_html;
use std::hint::black_box;
use std::sync::Arc;
use std::time::Instant;

const N: usize = 10_000;

fn build_html() -> String {
    let mut s = String::with_capacity(128 * 1024);
    s.push_str("<!DOCTYPE html><html><head><title>bench</title></head><body><div id='root'>");
    for i in 0..1000 {
        s.push_str(&format!(
            "<div id='n{i}' class='item c{}' data-i='{i}'><span>text {i}</span></div>",
            i % 7
        ));
    }
    s.push_str("<div id='target' class='item target'>target</div></div></body></html>");
    s
}

fn ns_per_op(elapsed_ns: u128, n: usize) -> f64 {
    elapsed_ns as f64 / n as f64
}

fn main() {
    let html = build_html();
    let mut dom = ScriptDom::new(parse_html(&html));
    let root = dom.get_element_by_id("root").unwrap();
    let target = dom.get_element_by_id("target").unwrap();
    let noop: dom::script_dom::ScriptListenerFn = Arc::new(|_| {});

    // Warmup caches.
    for _ in 0..100 {
        black_box(dom.get_element_by_id("target"));
        black_box(dom.query_selector(".item").unwrap());
        black_box(dom.query_selector("#target").unwrap());
    }

    // --- getElementById ---
    let t = Instant::now();
    for _ in 0..N {
        black_box(dom.get_element_by_id("target"));
    }
    let get_by_id_ns = ns_per_op(t.elapsed().as_nanos(), N);

    // --- querySelector ---
    let t = Instant::now();
    for _ in 0..N {
        black_box(dom.query_selector(".item").unwrap());
    }
    let qs_class_ns = ns_per_op(t.elapsed().as_nanos(), N);

    let t = Instant::now();
    for _ in 0..N {
        black_box(dom.query_selector("#target").unwrap());
    }
    let qs_id_ns = ns_per_op(t.elapsed().as_nanos(), N);

    // --- setAttribute (journal enqueue) + drain ---
    dom.document().journal.set_cap(20_000);
    let t = Instant::now();
    for i in 0..N {
        dom.set_attribute(target, "data-bench", &format!("v{i}")).unwrap();
    }
    let set_attr_ns = ns_per_op(t.elapsed().as_nanos(), N);
    let t = Instant::now();
    let stats = dom.drain().unwrap();
    let drain_attr_ns = ns_per_op(t.elapsed().as_nanos(), N);
    assert!(stats.applied >= N);

    // --- appendChild (journal enqueue) + drain ---
    let mut children = Vec::with_capacity(N);
    for _ in 0..N {
        children.push(dom.create_element("span").unwrap());
    }
    dom.document().journal.set_cap(20_000);
    let t = Instant::now();
    for &c in &children {
        dom.append_child(root, c).unwrap();
    }
    let append_ns = ns_per_op(t.elapsed().as_nanos(), N);
    let t = Instant::now();
    let stats = dom.drain().unwrap();
    let drain_append_ns = ns_per_op(t.elapsed().as_nanos(), N);
    assert!(stats.applied >= N);

    // --- addEventListener + dispatch + remove ---
    let t = Instant::now();
    for _ in 0..N {
        let id = dom
            .add_event_listener(
                target,
                "click",
                noop.clone(),
                AddEventListenerOptions::default(),
            )
            .unwrap();
        black_box(dom.dispatch_event_simple(target, "click", false, false).unwrap());
        dom.remove_event_listener(target, "click", id);
    }
    let add_dispatch_ns = ns_per_op(t.elapsed().as_nanos(), N);

    // addEventListener alone (add + remove, no dispatch)
    let t = Instant::now();
    for _ in 0..N {
        let id = dom
            .add_event_listener(
                target,
                "click",
                noop.clone(),
                AddEventListenerOptions::default(),
            )
            .unwrap();
        dom.remove_event_listener(target, "click", id);
    }
    let add_remove_ns = ns_per_op(t.elapsed().as_nanos(), N);

    // dispatch alone with one listener
    let id = dom
        .add_event_listener(
            target,
            "click",
            noop.clone(),
            AddEventListenerOptions::default(),
        )
        .unwrap();
    let t = Instant::now();
    for _ in 0..N {
        black_box(dom.dispatch_event_simple(target, "click", false, false).unwrap());
    }
    let dispatch_ns = ns_per_op(t.elapsed().as_nanos(), N);
    dom.remove_event_listener(target, "click", id);

    // --- direct Document baselines ---
    let mut direct = parse_html(&html);
    let d_root = direct.get_element_by_id("root").unwrap();
    let d_target = direct.get_element_by_id("target").unwrap();
    for _ in 0..100 {
        black_box(direct.get_element_by_id("target"));
        black_box(direct.query_selector(".item").unwrap());
    }
    let t = Instant::now();
    for _ in 0..N {
        black_box(direct.get_element_by_id("target"));
    }
    let d_get_by_id_ns = ns_per_op(t.elapsed().as_nanos(), N);

    let t = Instant::now();
    for _ in 0..N {
        black_box(direct.query_selector(".item").unwrap());
    }
    let d_qs_ns = ns_per_op(t.elapsed().as_nanos(), N);

    let t = Instant::now();
    for i in 0..N {
        direct.set_attribute(d_target, "data-bench", &format!("v{i}"));
    }
    let d_set_attr_ns = ns_per_op(t.elapsed().as_nanos(), N);

    let mut d_children = Vec::with_capacity(N);
    for _ in 0..N {
        d_children.push(direct.create_element("span"));
    }
    let t = Instant::now();
    for &c in &d_children {
        direct.append_child(d_root, c).unwrap();
    }
    let d_append_ns = ns_per_op(t.elapsed().as_nanos(), N);

    let t = Instant::now();
    for _ in 0..N {
        direct.add_event_listener(d_target, "click", Box::new(|_: &Event| {}));
        black_box(direct.dispatch_event(d_target, Event::new("click", false, false)));
        direct.remove_event_listener(d_target, "click");
    }
    let d_add_dispatch_ns = ns_per_op(t.elapsed().as_nanos(), N);

    println!("W466A ScriptDom facade benchmark (N={N}, release)");
    println!("| op | facade ns/op | direct dom ns/op |");
    println!("|---|---:|---:|");
    println!("| getElementById | {:.1} | {:.1} |", get_by_id_ns, d_get_by_id_ns);
    println!("| querySelector(.item) | {:.1} | {:.1} |", qs_class_ns, d_qs_ns);
    println!("| querySelector(#target) | {:.1} | - |", qs_id_ns);
    println!("| setAttribute (enqueue) | {:.1} | {:.1} |", set_attr_ns, d_set_attr_ns);
    println!("| setAttribute drain | {:.1} | - |", drain_attr_ns);
    println!("| appendChild (enqueue) | {:.1} | {:.1} |", append_ns, d_append_ns);
    println!("| appendChild drain | {:.1} | - |", drain_append_ns);
    println!("| addEventListener+dispatch+remove | {:.1} | {:.1} |", add_dispatch_ns, d_add_dispatch_ns);
    println!("| addEventListener+remove | {:.1} | - |", add_remove_ns);
    println!("| dispatch (1 listener) | {:.1} | - |", dispatch_ns);
    println!("W386A engine DOM bridge reference: ~12000 ns/op; native dom 100-400 ns/op");
    let _ = ScriptEvent::new("click", false, false);
}
