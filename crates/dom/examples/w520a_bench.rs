//! KYVELIX-W520A — before/after bench for observer record sharing and
//! detached element_by_id lookup.
//! Run: CARGO_TARGET_DIR=... cargo run --release -p dom --example w520a_bench
use dom::mutation::{MutationObserver, MutationObserverInit};
use dom::node::NodeId;
use dom::{parse_html, Document, ScriptDom};
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Instant;

struct CountingAlloc;
static ENABLED: AtomicBool = AtomicBool::new(false);
static A_CALLS: AtomicU64 = AtomicU64::new(0);
static A_BYTES: AtomicU64 = AtomicU64::new(0);

unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let p = unsafe { System.alloc(layout) };
        if !p.is_null() && ENABLED.load(Ordering::Relaxed) {
            A_CALLS.fetch_add(1, Ordering::Relaxed);
            A_BYTES.fetch_add(layout.size() as u64, Ordering::Relaxed);
        }
        p
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let p = unsafe { System.alloc_zeroed(layout) };
        if !p.is_null() && ENABLED.load(Ordering::Relaxed) {
            A_CALLS.fetch_add(1, Ordering::Relaxed);
            A_BYTES.fetch_add(layout.size() as u64, Ordering::Relaxed);
        }
        p
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let p = unsafe { System.realloc(ptr, layout, new_size) };
        if !p.is_null() && ENABLED.load(Ordering::Relaxed) {
            A_CALLS.fetch_add(1, Ordering::Relaxed);
            A_BYTES.fetch_add(new_size as u64, Ordering::Relaxed);
        }
        p
    }
}
#[global_allocator]
static ALLOC: CountingAlloc = CountingAlloc;

#[repr(C)]
struct Timespec { tv_sec: i64, tv_nsec: i64 }
extern "C" { fn clock_gettime(clk_id: i32, tp: *mut Timespec) -> i32; }
fn cpu_ns() -> u64 {
    let mut ts = Timespec { tv_sec: 0, tv_nsec: 0 };
    unsafe { clock_gettime(3, &mut ts); }
    (ts.tv_sec as u64) * 1_000_000_000 + (ts.tv_nsec as u64)
}

fn rss_kb() -> u64 {
    let s = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    for line in s.lines() {
        if let Some(v) = line.strip_prefix("VmRSS:") {
            return v.split_whitespace().next().and_then(|x| x.parse().ok()).unwrap_or(0);
        }
    }
    0
}

fn build_chain(doc: &mut Document, depth: usize, tag: &str) -> NodeId {
    let root = doc.create_element(tag);
    let mut cur = root;
    for _ in 0..depth {
        let c = doc.create_element(tag);
        doc.append_child(cur, c).unwrap();
        cur = c;
    }
    root
}

fn init(subtree: bool, old_value: bool) -> MutationObserverInit {
    MutationObserverInit {
        child_list: true,
        attributes: true,
        character_data: true,
        subtree,
        attribute_old_value: old_value,
        character_data_old_value: false,
        attribute_filter: None,
    }
}

fn measure<F: FnMut()>(n: usize, mut f: F) -> (f64, f64, u64, u64) {
    // warmup
    for _ in 0..(n / 10).max(1) {
        f();
    }
    A_CALLS.store(0, Ordering::Relaxed);
    A_BYTES.store(0, Ordering::Relaxed);
    ENABLED.store(true, Ordering::Relaxed);
    let t = Instant::now();
    let c0 = cpu_ns();
    for _ in 0..n {
        f();
    }
    let cpu = cpu_ns() - c0;
    let wall = t.elapsed().as_nanos() as f64;
    ENABLED.store(false, Ordering::Relaxed);
    let calls = A_CALLS.load(Ordering::Relaxed);
    let bytes = A_BYTES.load(Ordering::Relaxed);
    (wall / n as f64, cpu as f64 / n as f64, calls, bytes)
}

fn bench_observers() {
    let depth = 60usize;
    let n_obs = 100usize;
    // 100 matching subtree observers on chain ancestors, old_value=false.
    let mut doc = Document::new();
    let chain = build_chain(&mut doc, depth, "div");
    let mut nodes = Vec::new();
    let mut cur = chain;
    while let Some(c) = doc.first_child(cur) {
        nodes.push(cur);
        cur = c;
    }
    nodes.push(cur);
    let leaf = *nodes.last().unwrap();
    for i in 0..n_obs {
        doc.mutation_observers.push(MutationObserver::new(nodes[i % nodes.len()], init(true, false)));
    }
    let n = 5_000usize;
    let mut i = 0usize;
    let (wall, cpu, calls, bytes) = measure(n, || {
        i += 1;
        doc.set_attribute(leaf, "data-k", if i & 1 == 0 { "a" } else { "b" });
    });
    let total: usize = doc.mutation_observers.iter().map(|o| o.records.len()).sum();
    println!("observer matching 100 obs old_value=false: wall {:.1} ns/mut cpu {:.1} ns/mut allocs {:.2}/mut bytes {:.1}/mut records_total={}",
        wall, cpu, calls as f64 / n as f64, bytes as f64 / n as f64, total);

    // 100 matching subtree observers, old_value=true.
    let mut doc2 = Document::new();
    let chain2 = build_chain(&mut doc2, depth, "div");
    let mut nodes2 = Vec::new();
    let mut cur = chain2;
    while let Some(c) = doc2.first_child(cur) {
        nodes2.push(cur);
        cur = c;
    }
    nodes2.push(cur);
    let leaf2 = *nodes2.last().unwrap();
    for i in 0..n_obs {
        doc2.mutation_observers.push(MutationObserver::new(nodes2[i % nodes2.len()], init(true, true)));
    }
    let mut j = 0usize;
    let (wall, cpu, calls, bytes) = measure(n, || {
        j += 1;
        doc2.set_attribute(leaf2, "data-k", if j & 1 == 0 { "a" } else { "b" });
    });
    let total2: usize = doc2.mutation_observers.iter().map(|o| o.records.len()).sum();
    println!("observer matching 100 obs old_value=true: wall {:.1} ns/mut cpu {:.1} ns/mut allocs {:.2}/mut bytes {:.1}/mut records_total={}",
        wall, cpu, calls as f64 / n as f64, bytes as f64 / n as f64, total2);

    // Single observer (common case).
    let mut doc3 = Document::new();
    let root3 = doc3.create_element("div");
    let leaf3 = doc3.create_element("span");
    doc3.append_child(root3, leaf3).unwrap();
    doc3.mutation_observers.push(MutationObserver::new(root3, init(true, false)));
    let mut k = 0usize;
    let (wall, cpu, calls, bytes) = measure(20_000, || {
        k += 1;
        doc3.set_attribute(leaf3, "data-k", if k & 1 == 0 { "a" } else { "b" });
    });
    println!("observer matching 1 obs old_value=false: wall {:.1} ns/mut cpu {:.1} ns/mut allocs {:.2}/mut bytes {:.1}/mut",
        wall, cpu, calls as f64 / 20_000.0, bytes as f64 / 20_000.0);

    // Script observers (100 matching subtree observers).
    let mut sdoc = Document::new();
    let schain = build_chain(&mut sdoc, depth, "div");
    let mut snodes = Vec::new();
    let mut cur = schain;
    while let Some(c) = sdoc.first_child(cur) {
        snodes.push(cur);
        cur = c;
    }
    snodes.push(cur);
    let sleaf = *snodes.last().unwrap();
    let mut sd = ScriptDom::new(sdoc);
    let h_leaf = sd.handle_for_node(sleaf).unwrap();
    for i in 0..n_obs {
        let h = sd.handle_for_node(snodes[i % snodes.len()]).unwrap();
        sd.observe_mutations(h, init(true, false)).unwrap();
    }
    let mut m = 0usize;
    let (wall, cpu, calls, bytes) = measure(5_000, || {
        m += 1;
        sd.set_attribute(h_leaf, "data-k", if m & 1 == 0 { "a" } else { "b" }).unwrap();
        sd.drain().unwrap();
    });
    println!("script observer matching 100 obs old_value=false: wall {:.1} ns/mut cpu {:.1} ns/mut allocs {:.2}/mut bytes {:.1}/mut",
        wall, cpu, calls as f64 / 5_000.0, bytes as f64 / 5_000.0);
}

fn bench_id_index() {
    let mut doc = parse_html(
        "<html><body><div id='a'><span id='child'>x</span></div><div id='b'>y</div></body></html>",
    );
    let a = doc.get_element_by_id("a").unwrap();
    let body = doc.body().unwrap();
    let n = 100_000usize;
    let t = Instant::now();
    for _ in 0..n {
        std::hint::black_box(doc.get_element_by_id("a"));
    }
    println!("get_element_by_id hit: {:.1} ns/op", t.elapsed().as_nanos() as f64 / n as f64);

    let rss0 = rss_kb();
    let idx_len0 = doc.element_by_id.len();
    doc.remove_child(body, a).unwrap();
    let rss1 = rss_kb();
    let idx_len1 = doc.element_by_id.len();
    let t = Instant::now();
    for _ in 0..n {
        std::hint::black_box(doc.get_element_by_id("a"));
    }
    let det_ns = t.elapsed().as_nanos() as f64 / n as f64;
    let t = Instant::now();
    for _ in 0..n {
        std::hint::black_box(doc.get_element_by_id("child"));
    }
    let child_ns = t.elapsed().as_nanos() as f64 / n as f64;
    println!("get_element_by_id detached: a={:?} child={:?} a_ns={:.1} child_ns={:.1} idx_len {}->{} rss {}->{}KB",
        doc.get_element_by_id("a"), doc.get_element_by_id("child"), det_ns, child_ns, idx_len0, idx_len1, rss0, rss1);
    doc.append_child(body, a).unwrap();
    let t = Instant::now();
    for _ in 0..n {
        std::hint::black_box(doc.get_element_by_id("a"));
    }
    println!("get_element_by_id reattached: a={:?} ns={:.1}", doc.get_element_by_id("a"), t.elapsed().as_nanos() as f64 / n as f64);
}

fn main() {
    println!("rss_start_kb={}", rss_kb());
    bench_observers();
    bench_id_index();
    println!("rss_end_kb={}", rss_kb());
}
