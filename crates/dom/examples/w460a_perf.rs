//! KYVELIX-W460A — parse perf + epoch bump + cache hit/miss measurements.
use dom::{parse_html, Document};
use std::time::Instant;

fn median_ms(path: &str, iters: usize) -> (f64, f64, usize) {
    let html = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("read {path}: {e}"));
    // warmup
    let d = parse_html(&html);
    std::hint::black_box(d.arena.len());
    let mut times = Vec::with_capacity(iters);
    for _ in 0..iters {
        let t = Instant::now();
        let d = parse_html(&html);
        let ns = t.elapsed().as_nanos() as f64;
        std::hint::black_box(d.arena.len());
        times.push(ns / 1e6);
    }
    times.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let med = times[times.len() / 2];
    let min = times[0];
    (med, min, html.len())
}

fn main() {
    let fixtures = [
        ("HN", "/tmp/opencode/w400a-hn.html"),
        ("1MB", "/tmp/opencode/w400a-1mb.html"),
        ("TABLE", "/tmp/opencode/w435a-table.html"),
    ];
    println!("## parse_html (release, median/min ms over 31 iters)");
    for (name, path) in fixtures {
        let (med, min, bytes) = median_ms(path, 31);
        println!("{name} bytes={bytes} median={med:.3}ms min={min:.3}ms");
    }

    // Epoch bump cost: Document::set_attribute vs direct node_mut.
    let mut doc = parse_html("<html><body><div id=\"r\"><span id=\"s\">x</span></div></body></html>");
    let s = doc.get_element_by_id("s").unwrap();
    let n = 200_000usize;
    let t = Instant::now();
    for i in 0..n {
        doc.set_attribute(s, "data-k", if i & 1 == 0 { "a" } else { "b" });
    }
    let ns = t.elapsed().as_nanos() as f64 / n as f64;
    println!("set_attribute (incl. epoch+seq bumps): {ns:.1} ns/op");

    let t = Instant::now();
    for _ in 0..n {
        let _ = doc.node_mut(s);
    }
    let ns = t.elapsed().as_nanos() as f64 / n as f64;
    println!("Document::node_mut (epoch+seq bump): {ns:.1} ns/op");

    let t = Instant::now();
    for _ in 0..n {
        let _ = doc.arena.node_mut(s);
    }
    let ns = t.elapsed().as_nanos() as f64 / n as f64;
    println!("DomStore::node_mut (seq bump): {ns:.1} ns/op");

    // Cache hit/miss on GitHub fixture.
    let html = std::fs::read_to_string("/tmp/opencode/w459a-github.html").unwrap();
    let mut gdoc = parse_html(&html);
    let root = gdoc.document_element().unwrap();
    let _ = gdoc.query_selector_all(".Box-row").unwrap();
    let t = Instant::now();
    for _ in 0..1000 {
        let v = gdoc.query_selector_all(".Box-row").unwrap();
        std::hint::black_box(v.len());
    }
    println!("qsa .Box-row cache hit: {:.3} us/op", t.elapsed().as_secs_f64() * 1e6 / 1000.0);
    let row = gdoc.query_selector(".Box-row").unwrap().unwrap();
    let t = Instant::now();
    for i in 0..1000 {
        gdoc.set_attribute(row, "data-w460", if i & 1 == 0 { "a" } else { "b" });
        let v = gdoc.query_selector_all(".Box-row").unwrap();
        std::hint::black_box(v.len());
    }
    println!("mutate+rebuild qsa .Box-row: {:.3} us/op", t.elapsed().as_secs_f64() * 1e6 / 1000.0);
    let _ = gdoc.text_content_cached(root);
    let t = Instant::now();
    for _ in 0..1000 {
        let s = gdoc.text_content_cached(root);
        std::hint::black_box(s.len());
    }
    println!("text_content_cached hit: {:.3} us/op", t.elapsed().as_secs_f64() * 1e6 / 1000.0);
    let _ = gdoc.attr_scan_cached(root, "href");
    let t = Instant::now();
    for _ in 0..1000 {
        let v = gdoc.attr_scan_cached(root, "href");
        std::hint::black_box(v.len());
    }
    println!("attr_scan_cached hit: {:.3} us/op", t.elapsed().as_secs_f64() * 1e6 / 1000.0);
    let st = gdoc.scan_cache_stats();
    println!("cache stats: hits={} misses={} builds={} invalidations={} bytes={}", st.hits, st.misses, st.builds, st.invalidations, st.approx_bytes);
    let _ = Document::new();
}
