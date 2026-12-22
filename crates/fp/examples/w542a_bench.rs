//! KYVELIX-W542A — layout env reader / stub lookup microbench.
//!
//! Measures `StubGeometryConfig::from_env()` and the layout stub entry lookup
//! with a published persona viewport so before/after runs compare.
//!
//! Run: cargo run -p fp --example w542a_bench --release

use fp::persona::{Persona, PersonaProfile};
use fp::scrape;
use layout::stub::{stub_geometry_for_node, StubGeometryConfig};
use std::hint::black_box;
use std::time::Instant;

fn bench<F: FnMut()>(name: &str, iters: u32, mut f: F) {
    for _ in 0..(iters / 10).max(1) {
        f();
    }
    let t = Instant::now();
    for _ in 0..iters {
        f();
    }
    let ns = t.elapsed().as_nanos() as f64 / iters as f64;
    println!("{name}: {ns:.1} ns/op ({iters} iters)");
}

fn main() {
    std::env::set_var(scrape::ENV_STUB_GEOMETRY, "1");
    let p = Persona::from_profile(PersonaProfile::Chrome131Win11, 0xDEAD_BEEF_1234_5678);
    // W561A: fp publication no longer writes env; install the same cold
    // packed spec explicitly before layout's first OnceLock read so this
    // benchmark measures the cached cold snapshot (and ignores live publish).
    std::env::set_var(
        scrape::ENV_VIEWPORT_SPEC,
        p.scrape_viewport().packed_spec(),
    );
    scrape::publish_active_viewport(Some(p.scrape_viewport()));

    let html = r#"<!doctype html><html><body><main id="app"><div class="row"><span>hello</span><p>world</p></div></main></body></html>"#;
    let doc = dom::parse_html(html);
    let root = doc.document_element().expect("root");
    let target = doc
        .query_selector("main")
        .ok()
        .flatten()
        .unwrap_or(root);
    let cfg = StubGeometryConfig::from_env();

    bench("StubGeometryConfig::from_env", 1_000_000, || {
        black_box(StubGeometryConfig::from_env());
    });
    bench("stub_geometry_for_node(warm)", 1_000_000, || {
        black_box(stub_geometry_for_node(&doc, target, &cfg));
    });
    bench("stub_geometry_for_node_env", 200_000, || {
        black_box(layout::stub::stub_geometry_for_node_env(&doc, root, 1920.0, 1040.0));
    });
    let cfg2 = StubGeometryConfig::from_env();
    println!(
        "W542A_CFG w={} h={} seed={:#x}",
        cfg2.effective_viewport().0,
        cfg2.effective_viewport().1,
        cfg2.persona_seed
    );
    scrape::clear_scrape_env();
}
