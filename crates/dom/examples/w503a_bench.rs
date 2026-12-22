//! KYVELIX-W503A — before/after bench for dom internal fixes.
//! Run: CARGO_TARGET_DIR=... cargo run --release -p dom --example w503a_bench
use dom::mutation::{MutationObserver, MutationObserverInit};
use dom::node::NodeId;
use dom::{
    extract_document, extract_document_compact, parse_html, Document, NativeExtractOptions,
    ScriptDom,
};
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

fn bench_queries() {
    let html = std::fs::read_to_string("/tmp/opencode/w459a-github.html").unwrap();
    let doc = parse_html(&html);
    let _ = doc.query_selector(".Box-row").unwrap();
    let n = 20_000usize;
    let t = Instant::now();
    let c0 = cpu_ns();
    for _ in 0..n {
        let r = doc.query_selector(".Box-row").unwrap();
        std::hint::black_box(r);
    }
    let cpu = cpu_ns() - c0;
    println!("query_selector .Box-row: wall {:.1} ns/op cpu {:.1} ns/op", t.elapsed().as_nanos() as f64 / n as f64, cpu as f64 / n as f64);

    let n2 = 2_000usize;
    let t = Instant::now();
    let c0 = cpu_ns();
    for _ in 0..n2 {
        let mut c = 0usize;
        doc.select_all_with(".Box-row", |_| c += 1).unwrap();
        std::hint::black_box(c);
    }
    let cpu = cpu_ns() - c0;
    println!("select_all_with .Box-row: wall {:.2} us/op cpu {:.2} us/op", t.elapsed().as_secs_f64() * 1e6 / n2 as f64, cpu as f64 / 1e3 / n2 as f64);

    let t = Instant::now();
    for _ in 0..n2 {
        let v = doc.query_selector_all(".Box-row").unwrap();
        std::hint::black_box(v.len());
    }
    println!("query_selector_all .Box-row: {:.2} us/op", t.elapsed().as_secs_f64() * 1e6 / n2 as f64);

    let mut out = Vec::new();
    let root = doc.document_element().unwrap();
    let t = Instant::now();
    for _ in 0..n2 {
        let c = doc.payload_query_selector_all(root, ".Box-row", false, &mut out).unwrap();
        std::hint::black_box(c);
    }
    println!("payload_query_selector_all .Box-row: {:.2} us/op", t.elapsed().as_secs_f64() * 1e6 / n2 as f64);

    let st = doc.scan_cache_stats();
    println!("scan_cache approx_bytes={} selector_entries={} hits={} misses={} builds={}",
        st.approx_bytes, st.selector_cache_entries, st.hits, st.misses, st.builds);
}

fn bench_extraction() {
    let opts = NativeExtractOptions::default();
    for (name, path) in [
        ("HN", "/tmp/opencode/w391a-hn.html"),
        ("GITHUB", "/tmp/opencode/w459a-github.html"),
        ("1MB", "/tmp/opencode/w400a-1mb.html"),
    ] {
        let html = std::fs::read_to_string(path).unwrap();
        let doc = parse_html(&html);
        // warmup
        let _ = extract_document(&doc, &opts).unwrap();
        let _ = extract_document_compact(&doc, &opts).unwrap();
        let mut times = Vec::new();
        let mut ctimes = Vec::new();
        for _ in 0..15 {
            let t = Instant::now();
            let c0 = cpu_ns();
            let r = extract_document(&doc, &opts).unwrap();
            ctimes.push((cpu_ns() - c0) as f64 / 1e6);
            times.push(t.elapsed().as_secs_f64() * 1e3);
            std::hint::black_box(r.text.len());
        }
        times.sort_by(|a, b| a.partial_cmp(b).unwrap());
        ctimes.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let med = times[times.len() / 2];
        let cmed = ctimes[ctimes.len() / 2];
        // allocs (owned extract_document)
        A_CALLS.store(0, Ordering::Relaxed);
        A_BYTES.store(0, Ordering::Relaxed);
        ENABLED.store(true, Ordering::Relaxed);
        let r = extract_document(&doc, &opts).unwrap();
        ENABLED.store(false, Ordering::Relaxed);
        let calls = A_CALLS.load(Ordering::Relaxed);
        let bytes = A_BYTES.load(Ordering::Relaxed);
        std::hint::black_box(r.text.len());
        // compact allocs
        A_CALLS.store(0, Ordering::Relaxed);
        A_BYTES.store(0, Ordering::Relaxed);
        ENABLED.store(true, Ordering::Relaxed);
        let rc = extract_document_compact(&doc, &opts).unwrap();
        ENABLED.store(false, Ordering::Relaxed);
        let ccalls = A_CALLS.load(Ordering::Relaxed);
        let cbytes = A_BYTES.load(Ordering::Relaxed);
        std::hint::black_box(rc.text.len());
        println!("extract {name}: owned wall_med={med:.3}ms cpu_med={cmed:.3}ms allocs={calls} bytes={bytes} | compact allocs={ccalls} bytes={cbytes}");
    }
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

fn bench_observers() {
    let depth = 60usize;
    let n_obs = 100usize;
    let mut doc = Document::new();
    let chain_a = build_chain(&mut doc, depth, "div");
    let chain_b = build_chain(&mut doc, depth, "div");
    // leaf of chain_b
    let mut leaf_b = chain_b;
    while let Some(c) = doc.first_child(leaf_b) {
        leaf_b = c;
    }
    // 100 non-matching subtree observers on chain_a nodes (deep)
    let mut a_nodes = Vec::new();
    let mut cur = chain_a;
    while let Some(c) = doc.first_child(cur) {
        a_nodes.push(cur);
        cur = c;
    }
    a_nodes.push(cur);
    let init = MutationObserverInit {
        child_list: true,
        attributes: true,
        character_data: true,
        subtree: true,
        attribute_old_value: false,
        character_data_old_value: false,
        attribute_filter: None,
    };
    for i in 0..n_obs {
        let target = a_nodes[i % a_nodes.len()];
        doc.mutation_observers.push(MutationObserver::new(target, init.clone()));
    }
    let n = 20_000usize;
    let t = Instant::now();
    let c0 = cpu_ns();
    for i in 0..n {
        doc.set_attribute(leaf_b, "data-k", if i & 1 == 0 { "a" } else { "b" });
    }
    let cpu = cpu_ns() - c0;
    println!("observer dispatch non-matching (100 subtree obs, depth {depth}): wall {:.1} ns/mutation cpu {:.1} ns/mutation",
        t.elapsed().as_nanos() as f64 / n as f64, cpu as f64 / n as f64);

    // matching: 100 subtree observers on chain_b ancestors
    let mut doc2 = Document::new();
    let chain = build_chain(&mut doc2, depth, "div");
    let mut nodes = Vec::new();
    let mut cur = chain;
    while let Some(c) = doc2.first_child(cur) {
        nodes.push(cur);
        cur = c;
    }
    nodes.push(cur);
    let leaf = *nodes.last().unwrap();
    for i in 0..n_obs {
        let target = nodes[i % nodes.len()];
        doc2.mutation_observers.push(MutationObserver::new(target, init.clone()));
    }
    let n2 = 5_000usize;
    let t = Instant::now();
    let c0 = cpu_ns();
    for i in 0..n2 {
        doc2.set_attribute(leaf, "data-k", if i & 1 == 0 { "a" } else { "b" });
    }
    let cpu = cpu_ns() - c0;
    println!("observer dispatch matching (100 subtree obs, depth {depth}): wall {:.1} ns/mutation cpu {:.1} ns/mutation",
        t.elapsed().as_nanos() as f64 / n2 as f64, cpu as f64 / n2 as f64);
    let total: usize = doc2.mutation_observers.iter().map(|o| o.records.len()).sum();
    println!("observer records total={total} per_obs={}", total / n_obs);

    // script observers (non-matching, 100 subtree observers)
    let mut sdoc = Document::new();
    let root_a = build_chain(&mut sdoc, depth, "div");
    let root_b = build_chain(&mut sdoc, depth, "div");
    let mut a_nodes = Vec::new();
    let mut cur = root_a;
    while let Some(c) = sdoc.first_child(cur) {
        a_nodes.push(cur);
        cur = c;
    }
    a_nodes.push(cur);
    let mut leaf_b = root_b;
    while let Some(c) = sdoc.first_child(leaf_b) {
        leaf_b = c;
    }
    let mut sd = ScriptDom::new(sdoc);
    let h_leaf = sd.handle_for_node(leaf_b).unwrap();
    for i in 0..n_obs {
        let h = sd.handle_for_node(a_nodes[i % a_nodes.len()]).unwrap();
        sd.observe_mutations(h, init.clone()).unwrap();
    }
    let n3 = 5_000usize;
    let t = Instant::now();
    let c0 = cpu_ns();
    for i in 0..n3 {
        sd.set_attribute(h_leaf, "data-k", if i & 1 == 0 { "a" } else { "b" }).unwrap();
        sd.drain().unwrap();
    }
    let cpu = cpu_ns() - c0;
    println!("script observer dispatch non-matching (100 subtree obs, depth {depth}): wall {:.1} ns/mutation cpu {:.1} ns/mutation",
        t.elapsed().as_nanos() as f64 / n3 as f64, cpu as f64 / n3 as f64);
}

fn bench_id_index() {
    let mut doc = parse_html("<html><body><div id='a'>x</div><div id='b'>y</div></body></html>");
    let a = doc.get_element_by_id("a").unwrap();
    let n = 100_000usize;
    let t = Instant::now();
    for _ in 0..n {
        std::hint::black_box(doc.get_element_by_id("a"));
    }
    println!("get_element_by_id hit: {:.1} ns/op", t.elapsed().as_nanos() as f64 / n as f64);
    // dynamic id change correctness
    doc.set_attribute(a, "id", "c");
    let old = doc.get_element_by_id("a");
    let new = doc.get_element_by_id("c");
    println!("id change a->c: old={:?} new={:?}", old, new);
    doc.remove_attribute(a, "id");
    println!("id removed: c={:?}", doc.get_element_by_id("c"));
    let n2 = 20_000usize;
    let t = Instant::now();
    let c0 = cpu_ns();
    for i in 0..n2 {
        doc.set_attribute(a, "id", if i & 1 == 0 { "x" } else { "y" });
    }
    let cpu = cpu_ns() - c0;
    println!("set_attribute id toggle: wall {:.1} ns/op cpu {:.1} ns/op", t.elapsed().as_nanos() as f64 / n2 as f64, cpu as f64 / n2 as f64);
    let freed = doc.free_node(a);
    println!("free_node freed={freed} id_after_free={:?}", doc.get_element_by_id("y"));
}

fn main() {
    println!("rss_start_kb={}", rss_kb());
    bench_queries();
    bench_extraction();
    bench_observers();
    bench_id_index();
    println!("rss_end_kb={}", rss_kb());
}
