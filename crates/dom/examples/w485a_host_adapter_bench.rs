//! KYVELIX-W485A — DomHostAdapter microbenchmarks (10k ops each).
//! Run: cargo run --release -p dom --example w485a_host_adapter_bench

use dom::host_adapter::{DomHostAdapter, DomOp};
use dom::script_dom::{ScriptDom, ScriptEvent};
use dom::{parse_html, WrapperHandle};
use std::hint::black_box;
use std::sync::Arc;
use std::time::Instant;

const N: usize = 10_000;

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
fn dec_handle(buf: &[u8]) -> Option<WrapperHandle> {
    // frame: KP, ver, kind, epoch uvarint, present u8, slot+1 uvarint, gen uvarint
    let mut p = 4usize;
    while buf[p] & 0x80 != 0 {
        p += 1;
    }
    p += 1;
    let present = buf[p];
    p += 1;
    if present == 0 {
        return None;
    }
    let read = |p: &mut usize| -> u64 {
        let mut out = 0u64;
        let mut shift = 0u32;
        loop {
            let b = buf[*p];
            *p += 1;
            out |= ((b & 0x7f) as u64) << shift;
            if b & 0x80 == 0 {
                return out;
            }
            shift += 7;
        }
    };
    let slot1 = read(&mut p);
    let gen = read(&mut p);
    Some(WrapperHandle::new((slot1 - 1) as u32, gen as u32))
}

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

fn ns(elapsed: std::time::Duration, n: usize) -> f64 {
    elapsed.as_nanos() as f64 / n as f64
}

fn main() {
    let html = build_html();
    let a = DomHostAdapter::new(parse_html(&html))
        .with_callback(Arc::new(|_key: u64, _ev: &ScriptEvent| {}));
    let mut out = Vec::with_capacity(4096);

    // Resolve handles through the adapter.
    let mut p = enc_str("target");
    a.dispatch(DomOp::GetElementById, &p, &mut out);
    let target = dec_handle(&out).unwrap();
    p = enc_str("root");
    a.dispatch(DomOp::GetElementById, &p, &mut out);
    let root = dec_handle(&out).unwrap();

    let p_get = enc_str("target");
    let p_qs = enc_str(".item");
    let p_attr = enc_handle_str(target, "data-i");
    let p_text = {
        let mut v = enc_handle(target);
        v.push(0);
        v
    };
    let p_children = enc_handle(root);
    let p_set = enc_handle_str_str(target, "data-bench", "v");
    let p_add = enc_listener(target, "click", 1, 0);
    let p_disp = enc_dispatch(target, "click", 0);
    let p_rm = {
        let mut v = enc_handle(target);
        put_str(&mut v, "click");
        put_uvarint(&mut v, 1);
        v.push(0);
        v
    };

    // Warmup.
    for _ in 0..100 {
        a.dispatch(DomOp::GetElementById, &p_get, &mut out);
        a.dispatch(DomOp::QuerySelector, &p_qs, &mut out);
        a.dispatch(DomOp::Attr, &p_attr, &mut out);
        a.dispatch(DomOp::Text, &p_text, &mut out);
    }

    let t = Instant::now();
    for _ in 0..N {
        black_box(a.dispatch(DomOp::GetElementById, &p_get, &mut out));
    }
    let get_by_id = ns(t.elapsed(), N);

    let t = Instant::now();
    for _ in 0..N {
        black_box(a.dispatch(DomOp::QuerySelector, &p_qs, &mut out));
    }
    let qs = ns(t.elapsed(), N);

    let t = Instant::now();
    for _ in 0..N {
        black_box(a.dispatch(DomOp::Attr, &p_attr, &mut out));
    }
    let attr = ns(t.elapsed(), N);

    let t = Instant::now();
    for _ in 0..N {
        black_box(a.dispatch(DomOp::Text, &p_text, &mut out));
    }
    let text = ns(t.elapsed(), N);

    let t = Instant::now();
    for _ in 0..N {
        black_box(a.dispatch(DomOp::Children, &p_children, &mut out));
    }
    let children = ns(t.elapsed(), N);

    // setAttribute enqueue + drain
    a.with_document(|doc| doc.journal.set_cap(20_000));
    let t = Instant::now();
    for _ in 0..N {
        black_box(a.dispatch(DomOp::SetAttr, &p_set, &mut out));
    }
    let set_attr = ns(t.elapsed(), N);
    let t = Instant::now();
    black_box(a.dispatch(DomOp::Drain, &[], &mut out));
    let drain_attr = ns(t.elapsed(), N);

    // createElement + appendChild enqueue + drain
    let p_create = enc_str("span");
    let mut kids = Vec::with_capacity(N);
    for _ in 0..N {
        a.dispatch(DomOp::CreateElement, &p_create, &mut out);
        kids.push(dec_handle(&out).unwrap());
    }
    let mut p_app = Vec::with_capacity(N);
    for &k in &kids {
        let mut v = enc_handle(root);
        put_handle(&mut v, Some(k));
        p_app.push(v);
    }
    a.with_document(|doc| doc.journal.set_cap(20_000));
    let t = Instant::now();
    for v in &p_app {
        black_box(a.dispatch(DomOp::AppendChild, v, &mut out));
    }
    let append = ns(t.elapsed(), N);
    let t = Instant::now();
    black_box(a.dispatch(DomOp::Drain, &[], &mut out));
    let drain_append = ns(t.elapsed(), N);

    // addEventListener + dispatch + remove
    let t = Instant::now();
    for _ in 0..N {
        black_box(a.dispatch(DomOp::AddEventListener, &p_add, &mut out));
        black_box(a.dispatch(DomOp::DispatchEvent, &p_disp, &mut out));
        black_box(a.dispatch(DomOp::RemoveEventListenerByKey, &p_rm, &mut out));
    }
    let add_dispatch_remove = ns(t.elapsed(), N);

    // dispatch alone with one listener
    a.dispatch(DomOp::AddEventListener, &p_add, &mut out);
    let t = Instant::now();
    for _ in 0..N {
        black_box(a.dispatch(DomOp::DispatchEvent, &p_disp, &mut out));
    }
    let dispatch = ns(t.elapsed(), N);
    a.dispatch(DomOp::RemoveEventListenerByKey, &p_rm, &mut out);

    // Direct ScriptDom comparison (same fixture).
    let mut sd = ScriptDom::new(parse_html(&html));
    let d_target = sd.get_element_by_id("target").unwrap();
    let d_root = sd.get_element_by_id("root").unwrap();
    for _ in 0..100 {
        black_box(sd.get_element_by_id("target"));
        black_box(sd.query_selector(".item").unwrap());
    }
    let t = Instant::now();
    for _ in 0..N {
        black_box(sd.get_element_by_id("target"));
    }
    let d_get_by_id = ns(t.elapsed(), N);
    let t = Instant::now();
    for _ in 0..N {
        black_box(sd.query_selector(".item").unwrap());
    }
    let d_qs = ns(t.elapsed(), N);
    let t = Instant::now();
    for _ in 0..N {
        black_box(sd.get_attribute(d_target, "data-i"));
    }
    let d_attr = ns(t.elapsed(), N);
    let t = Instant::now();
    for _ in 0..N {
        black_box(sd.text_content(d_target));
    }
    let d_text = ns(t.elapsed(), N);
    let t = Instant::now();
    for _ in 0..N {
        black_box(sd.children(d_root));
    }
    let d_children = ns(t.elapsed(), N);
    sd.document().journal.set_cap(20_000);
    let t = Instant::now();
    for _ in 0..N {
        black_box(sd.set_attribute(d_target, "data-bench", "v").unwrap());
    }
    let d_set_attr = ns(t.elapsed(), N);
    let t = Instant::now();
    black_box(sd.drain().unwrap());
    let d_drain_attr = ns(t.elapsed(), N);
    let mut d_kids = Vec::with_capacity(N);
    for _ in 0..N {
        d_kids.push(sd.create_element("span").unwrap());
    }
    sd.document().journal.set_cap(20_000);
    let t = Instant::now();
    for &k in &d_kids {
        black_box(sd.append_child(d_root, k).unwrap());
    }
    let d_append = ns(t.elapsed(), N);
    let t = Instant::now();
    black_box(sd.drain().unwrap());
    let d_drain_append = ns(t.elapsed(), N);
    let noop: dom::script_dom::ScriptListenerFn = Arc::new(|_| {});
    let t = Instant::now();
    for _ in 0..N {
        let id = sd
            .add_event_listener(d_target, "click", noop.clone(), Default::default())
            .unwrap();
        black_box(sd.dispatch_event_simple(d_target, "click", false, false).unwrap());
        sd.remove_event_listener(d_target, "click", id);
    }
    let d_add_dispatch_remove = ns(t.elapsed(), N);
    let id = sd
        .add_event_listener(d_target, "click", noop.clone(), Default::default())
        .unwrap();
    let t = Instant::now();
    for _ in 0..N {
        black_box(sd.dispatch_event_simple(d_target, "click", false, false).unwrap());
    }
    let d_dispatch = ns(t.elapsed(), N);
    sd.remove_event_listener(d_target, "click", id);

    println!("W485A DomHostAdapter benchmark (N={N}, release)");
    println!("| op | adapter ns/op | ScriptDom ns/op |");
    println!("|---|---:|---:|");
    println!("| getElementById | {:.1} | {:.1} |", get_by_id, d_get_by_id);
    println!("| querySelector(.item) | {:.1} | {:.1} |", qs, d_qs);
    println!("| getAttribute | {:.1} | {:.1} |", attr, d_attr);
    println!("| textContent | {:.1} | {:.1} |", text, d_text);
    println!("| children | {:.1} | {:.1} |", children, d_children);
    println!("| setAttribute enqueue | {:.1} | {:.1} |", set_attr, d_set_attr);
    println!("| drain (attrs) | {:.1} | {:.1} |", drain_attr, d_drain_attr);
    println!("| appendChild enqueue | {:.1} | {:.1} |", append, d_append);
    println!("| drain (append) | {:.1} | {:.1} |", drain_append, d_drain_append);
    println!("| add+dispatch+remove | {:.1} | {:.1} |", add_dispatch_remove, d_add_dispatch_remove);
    println!("| dispatch (1 listener) | {:.1} | {:.1} |", dispatch, d_dispatch);
}
