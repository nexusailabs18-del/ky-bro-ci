//! W543A — ScriptDom needs_drain fast-path / journal microbenchmark (before/after).

use dom::parse_html;
use dom::script_dom::ScriptDom;
use std::hint::black_box;
use std::sync::Arc;
use std::time::Instant;

fn fixture() -> ScriptDom {
    ScriptDom::new(parse_html(
        "<!DOCTYPE html><html><head><title>T</title></head><body>\
         <div id='root' class='a b'><p id='p1'>hello</p><p id='p2'>world</p></div>\
         </body></html>",
    ))
}

fn ns_per_op(iters: u64, mut f: impl FnMut()) -> f64 {
    // warmup
    for _ in 0..(iters / 10).max(1) {
        f();
    }
    let t = Instant::now();
    for _ in 0..iters {
        f();
    }
    t.elapsed().as_nanos() as f64 / iters as f64
}

fn main() {
    println!("== W543A ScriptDom needs_drain / journal bench ==");

    // 1. hot read: needs_drain, nothing pending.
    let dom = fixture();
    let iters = 5_000_000u64;
    let empty = ns_per_op(iters, || {
        black_box(dom.needs_drain());
    });
    println!("needs_drain empty: {:.2} ns/op", empty);

    // 2. needs_drain with pending title override.
    let dom_title = fixture();
    dom_title.set_title("pending").unwrap();
    let title_pending = ns_per_op(iters, || {
        black_box(dom_title.needs_drain());
    });
    println!("needs_drain title-pending: {:.2} ns/op", title_pending);

    // 3. needs_drain with pending journal op.
    let dom_j = fixture();
    let p1 = dom_j.get_element_by_id("p1").unwrap();
    dom_j.set_attribute(p1, "data-x", "1").unwrap();
    let journal_pending = ns_per_op(iters, || {
        black_box(dom_j.needs_drain());
    });
    println!("needs_drain journal-pending: {:.2} ns/op", journal_pending);

    // 4. write: set_title (flag + string store).
    let dom_w = fixture();
    let set_title = ns_per_op(500_000, || {
        dom_w.set_title("hello").unwrap();
    });
    println!("set_title: {:.2} ns/op", set_title);

    // 5. enqueue: set_attribute (validated + journal push).
    let mut dom_e = fixture();
    dom_e.document().journal.set_cap(1_000_000);
    let p = dom_e.get_element_by_id("p1").unwrap();
    let enq_iters = 100_000u64;
    let enqueue = ns_per_op(enq_iters, || {
        dom_e.set_attribute(p, "data-k", "v").unwrap();
    });
    println!("enqueue set_attribute: {:.2} ns/op (pending={})", enqueue, dom_e.journal_pending_len());
    let drained = dom_e.drain().unwrap();
    println!("  drained ops={} applied={}", drained.ops, drained.applied);

    // 6. drain empty (needs_drain + return).
    let mut dom_d = fixture();
    let drain_empty = ns_per_op(2_000_000, || {
        black_box(dom_d.drain().unwrap());
    });
    println!("drain empty: {:.2} ns/op", drain_empty);

    // 7. full cycle: set_attribute -> needs_drain -> drain (single op).
    let mut dom_c = fixture();
    let pc = dom_c.get_element_by_id("p2").unwrap();
    let cycle_iters = 200_000u64;
    let cycle = ns_per_op(cycle_iters, || {
        dom_c.set_attribute(pc, "data-c", "1").unwrap();
        black_box(dom_c.needs_drain());
        black_box(dom_c.drain().unwrap());
    });
    println!("cycle set_attr+needs_drain+drain: {:.2} ns/op", cycle);

    // 8. title cycle: set_title -> needs_drain -> drain.
    let mut dom_tc = fixture();
    let title_cycle = ns_per_op(cycle_iters, || {
        dom_tc.set_title("cycle").unwrap();
        black_box(dom_tc.needs_drain());
        black_box(dom_tc.drain().unwrap());
    });
    println!("cycle set_title+needs_drain+drain: {:.2} ns/op", title_cycle);

    // 9. 4-thread concurrent needs_drain (empty doc).
    let shared = fixture();
    let threads = 4usize;
    let per_thread = 2_000_000u64;
    let t = Instant::now();
    let handles: Vec<_> = (0..threads)
        .map(|_| {
            let sd = shared.clone();
            std::thread::spawn(move || {
                for _ in 0..per_thread {
                    black_box(sd.needs_drain());
                }
            })
        })
        .collect();
    for h in handles {
        h.join().unwrap();
    }
    let total = threads as u64 * per_thread;
    println!(
        "4-thread needs_drain empty aggregate: {:.2} ns/op ({:.1} M ops/s)",
        t.elapsed().as_nanos() as f64 / total as f64,
        total as f64 / t.elapsed().as_secs_f64() / 1e6
    );

    // 10. 4-thread concurrent needs_drain with title pending + writer toggling.
    let shared2 = fixture();
    shared2.set_title("x").unwrap();
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let t = Instant::now();
    let handles: Vec<_> = (0..threads)
        .map(|_| {
            let sd = shared2.clone();
            let stop = stop.clone();
            std::thread::spawn(move || {
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    black_box(sd.needs_drain());
                }
            })
        })
        .collect();
    std::thread::sleep(std::time::Duration::from_millis(300));
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    for h in handles {
        h.join().unwrap();
    }
    println!("4-thread needs_drain pending: {:.1} ms wall window", t.elapsed().as_millis());
}
