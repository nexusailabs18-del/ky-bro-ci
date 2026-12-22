//! KYVELIX-W568A — replaceChildren before/after benchmark (1k/10k children).
//!
//! Measures:
//!  * legacy O(N^2) loop (simulated pre-W568A Document::remove_child: Vec
//!    remove + child_index/element_index follower scans) followed by appends;
//!  * per-child loop over the current `Document::remove_child` (O(1) head
//!    pops via dead-prefix head + element base) + `append_child`;
//!  * bulk `Document::replace_children` / `clear_children`.
//! Also reports allocation count, peak live-byte delta and net allocation.

use dom::node::{NodeFlags, NodeId};
use dom::soa::NodeType;
use dom::{parse_html, Document};
use std::alloc::{GlobalAlloc, Layout, System};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

struct Counting;
static ALLOCS: AtomicUsize = AtomicUsize::new(0);
static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);
static BASE: AtomicUsize = AtomicUsize::new(0);

fn note_alloc(size: usize) {
    ALLOCS.fetch_add(1, Ordering::Relaxed);
    let now = LIVE.fetch_add(size, Ordering::Relaxed) + size;
    let mut p = PEAK.load(Ordering::Relaxed);
    while now > p {
        match PEAK.compare_exchange_weak(p, now, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => break,
            Err(cur) => p = cur,
        }
    }
}

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        let p = System.alloc(l);
        if !p.is_null() { note_alloc(l.size()); }
        p
    }
    unsafe fn alloc_zeroed(&self, l: Layout) -> *mut u8 {
        let p = System.alloc_zeroed(l);
        if !p.is_null() { note_alloc(l.size()); }
        p
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        LIVE.fetch_sub(l.size(), Ordering::Relaxed);
        System.dealloc(p, l);
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, new_size: usize) -> *mut u8 {
        let q = System.realloc(p, l, new_size);
        if !q.is_null() {
            ALLOCS.fetch_add(1, Ordering::Relaxed);
            let cur = LIVE.load(Ordering::Relaxed);
            let now = if new_size >= l.size() {
                cur + (new_size - l.size())
            } else {
                cur - (l.size() - new_size)
            };
            LIVE.store(now, Ordering::Relaxed);
            let mut pk = PEAK.load(Ordering::Relaxed);
            while now > pk {
                match PEAK.compare_exchange_weak(pk, now, Ordering::Relaxed, Ordering::Relaxed) {
                    Ok(_) => break,
                    Err(x) => pk = x,
                }
            }
        }
        q
    }
}

#[global_allocator]
static A: Counting = Counting;

fn rss_kib() -> usize {
    let s = std::fs::read_to_string("/proc/self/statm").unwrap_or_default();
    let pages: usize = s.split_whitespace().nth(1).and_then(|x| x.parse().ok()).unwrap_or(0);
    pages * 4
}

fn fresh_doc(n: usize) -> (Document, NodeId, Vec<NodeId>) {
    let mut doc = parse_html("<!doctype html><html><body><div id='root'></div></body></html>");
    let root = doc.get_element_by_id("root").unwrap();
    let mut kids = Vec::with_capacity(n);
    for _ in 0..n {
        let e = doc.create_element("span");
        doc.append_child(root, e).unwrap();
        kids.push(e);
    }
    (doc, root, kids)
}

fn fresh_nodes(doc: &mut Document, n: usize) -> Vec<NodeId> {
    (0..n)
        .map(|i| {
            let e = doc.create_element("b");
            doc.set_attribute(e, "data-i", &i.to_string());
            e
        })
        .collect()
}

/// Simulated pre-W568A O(N^2) clear loop: per-child `Vec::remove` plus
/// follower `child_index` / `element_index` scans (observers absent).
fn legacy_remove_all(doc: &mut Document, parent: NodeId) {
    let kids: Vec<NodeId> = doc.children(parent).unwrap_or(&[]).to_vec();
    let p = parent.0 as usize;
    for child in kids {
        let mut idx = doc.arena.child_index(child) as usize;
        {
            let ch = &doc.arena.children_array[p];
            if ch.get(idx) != Some(&child) {
                idx = ch.iter().position(|&x| x == child).unwrap_or(usize::MAX);
            }
        }
        let prev = doc.arena.prev_sibling(child);
        let next = doc.arena.next_sibling(child);
        if let Some(pr) = prev {
            doc.arena.set_next_sibling(pr, next);
        }
        if let Some(nx) = next {
            doc.arena.set_prev_sibling(nx, prev);
        }
        let shift_from = if idx != usize::MAX {
            doc.arena.children_array[p].remove(idx);
            let len = doc.arena.children_array[p].len();
            for i in idx..len {
                let c = doc.arena.children_array[p][i].0 as usize;
                doc.arena.child_index_array[c] -= 1;
            }
            doc.arena.child_index_array[child.0 as usize] = 0;
            idx
        } else {
            0
        };
        if doc.arena.node_type(child) == Some(NodeType::Element) {
            let n = doc.arena.element_count_array[p].saturating_sub(1);
            doc.arena.element_count_array[p] = n;
            let len = doc.arena.children_array[p].len();
            for j in shift_from.min(len)..len {
                let c = doc.arena.children_array[p][j];
                if doc.arena.node_type(c) == Some(NodeType::Element) {
                    let o = doc.arena.element_index_array[c.0 as usize];
                    if o > 0 {
                        doc.arena.element_index_array[c.0 as usize] = o - 1;
                    }
                }
            }
        }
        doc.arena.element_index_array[child.0 as usize] = 0;
        doc.arena.set_parent(child, None);
        doc.arena.set_prev_sibling(child, None);
        doc.arena.set_next_sibling(child, None);
        doc.arena.set_flags(
            child,
            doc.arena.flags(child) - NodeFlags::CONNECTED,
        );
        doc.arena.bump_style_version(parent);
        doc.arena.bump_style_version(child);
        doc.arena.bump_wrapper_version(parent);
        doc.arena.bump_wrapper_version(child);
    }
}

struct Stat {
    med_ms: f64,
    allocs: usize,
    peak_delta: isize,
    net_delta: isize,
}

fn measure<F: FnMut()>(mut f: F, runs: usize) -> Stat {
    // warm-up
    f();
    let mut times = Vec::with_capacity(runs);
    let mut allocs = 0usize;
    let mut peak_delta = 0isize;
    let mut net_delta = 0isize;
    for _ in 0..runs {
        let base = LIVE.load(Ordering::Relaxed);
        BASE.store(base, Ordering::Relaxed);
        PEAK.store(base, Ordering::Relaxed);
        ALLOCS.store(0, Ordering::Relaxed);
        let t = Instant::now();
        f();
        let dt = t.elapsed();
        let peak = PEAK.load(Ordering::Relaxed) as isize - base as isize;
        let net = LIVE.load(Ordering::Relaxed) as isize - base as isize;
        times.push(dt);
        allocs += ALLOCS.load(Ordering::Relaxed);
        peak_delta = peak_delta.max(peak);
        net_delta = net_delta.max(net);
    }
    times.sort();
    let med = times[times.len() / 2].as_secs_f64() * 1000.0;
    Stat {
        med_ms: med,
        allocs: allocs / runs,
        peak_delta,
        net_delta,
    }
}

fn run_size(n: usize, runs: usize) {
    // Pre-build one fresh doc per measured + warm-up run; consume from the
    // front (FIFO) so every timed call runs on a distinct document with n
    // existing children and n prepared new nodes.
    let make_pool = || -> VecDeque<(Document, NodeId, Vec<NodeId>)> {
        (0..runs + 1)
            .map(|_| {
                let (mut d, r, _) = fresh_doc(n);
                let new = fresh_nodes(&mut d, n);
                (d, r, new)
            })
            .collect()
    };

    let mut pool_legacy = make_pool();
    let st_legacy = measure(
        || {
            let (mut doc, root, new) = pool_legacy.pop_front().unwrap();
            legacy_remove_all(&mut doc, root);
            for m in new {
                doc.append_child(root, m).unwrap();
            }
            pool_legacy.push_back((doc, root, Vec::new()));
        },
        runs,
    );

    let mut pool_loop = make_pool();
    let st_loop = measure(
        || {
            let (mut doc, root, new) = pool_loop.pop_front().unwrap();
            let old: Vec<NodeId> = doc.children(root).unwrap_or(&[]).to_vec();
            for k in old {
                doc.remove_child(root, k).unwrap();
            }
            for m in new {
                doc.append_child(root, m).unwrap();
            }
            pool_loop.push_back((doc, root, Vec::new()));
        },
        runs,
    );

    let mut pool_bulk = make_pool();
    let st_bulk = measure(
        || {
            let (mut doc, root, new) = pool_bulk.pop_front().unwrap();
            doc.replace_children(root, &new).unwrap();
            pool_bulk.push_back((doc, root, Vec::new()));
        },
        runs,
    );

    let mut pool_clear = make_pool();
    let st_clear = measure(
        || {
            let (mut doc, root, new) = pool_clear.pop_front().unwrap();
            let _ = doc.clear_children(root).unwrap();
            for m in new {
                doc.append_child(root, m).unwrap();
            }
            pool_clear.push_back((doc, root, Vec::new()));
        },
        runs,
    );

    let rss = rss_kib();
    println!(
        "n={n:5} runs={runs:2} | legacy O(N^2): {:8.3} ms | remove_child loop: {:8.3} ms | clear+append: {:8.3} ms | replace_children: {:8.3} ms | allocs legacy/loop/clear/bulk = {}/{}/{}/{} | peak_delta legacy/loop/clear/bulk = {}/{}/{}/{} B | rss={} KiB",
        st_legacy.med_ms, st_loop.med_ms, st_clear.med_ms, st_bulk.med_ms,
        st_legacy.allocs, st_loop.allocs, st_clear.allocs, st_bulk.allocs,
        st_legacy.peak_delta, st_loop.peak_delta, st_clear.peak_delta, st_bulk.peak_delta,
        rss
    );
    let _ = (st_legacy.net_delta, st_loop.net_delta, st_clear.net_delta, st_bulk.net_delta);
}

fn main() {
    let t = Instant::now();
    run_size(1000, 11);
    run_size(10_000, 5);
    println!("bench wall {:.2} s", t.elapsed().as_secs_f64());
    let _ = Duration::from_millis(0);
}
