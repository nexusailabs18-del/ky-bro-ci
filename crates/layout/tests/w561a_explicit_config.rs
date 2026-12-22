//! KYVELIX-W561A — explicit viewport/seed configuration across threads.
//!
//! Hot layout callers pass `StubGeometryConfig` explicitly; concurrent threads
//! with distinct configs must get their own geometry without any process env
//! reads/writes. Covers `stub_geometry_for_node`, `stub_geometry_for_node_fast`,
//! `layout_with_viewport_config`, `layout_with_viewport_arc_config` and
//! `with_layout_with_viewport_config`.

use layout::stub::{
    stub_geometry_for_node, stub_geometry_for_node_fast, LayoutMode, StubGeometryConfig,
    ENV_PERSONA_SEED, ENV_VIEWPORT_HEIGHT, ENV_VIEWPORT_SPEC, ENV_VIEWPORT_WIDTH,
};
use layout::{
    layout_with_viewport_arc_config, layout_with_viewport_config, with_layout_with_viewport_config,
    QueryKind,
};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

const HTML: &str = r#"<!DOCTYPE html><html><body>
<div id="box" style="width:200px;height:40px">x</div>
</body></html>"#;

struct ModeGuard(Option<LayoutMode>);

impl ModeGuard {
    fn set(mode: Option<LayoutMode>) -> Self {
        let old = layout::stub::stub_mode_override();
        layout::stub::set_stub_mode_override(mode);
        Self(old)
    }
}

impl Drop for ModeGuard {
    fn drop(&mut self) {
        layout::stub::set_stub_mode_override(self.0);
    }
}

#[test]
fn w561a_explicit_config_concurrent_threads_no_env_io() {
    let _m = ModeGuard::set(Some(LayoutMode::StubGeometry));
    let keys = [ENV_VIEWPORT_WIDTH, ENV_VIEWPORT_HEIGHT, ENV_PERSONA_SEED, ENV_VIEWPORT_SPEC];
    let saved: Vec<Option<String>> = keys.iter().map(|k| std::env::var(k).ok()).collect();
    std::env::set_var(ENV_VIEWPORT_WIDTH, "123");
    std::env::set_var(ENV_VIEWPORT_HEIGHT, "456");
    std::env::set_var(ENV_PERSONA_SEED, "0x789");
    std::env::set_var(ENV_VIEWPORT_SPEC, "123,456,0x789");
    let sentinel: Vec<Option<String>> = keys.iter().map(|k| std::env::var(k).ok()).collect();

    let configs: Vec<StubGeometryConfig> = vec![
        StubGeometryConfig { viewport_width: 1280.0, viewport_height: 720.0, persona_seed: 0x1111 },
        StubGeometryConfig { viewport_width: 1920.0, viewport_height: 1040.0, persona_seed: 0x2222_3333 },
        StubGeometryConfig { viewport_width: 390.0, viewport_height: 844.0, persona_seed: 0x4444_5555_6666 },
        StubGeometryConfig { viewport_width: 800.0, viewport_height: 600.0, persona_seed: 0x7777 },
    ];
    let configs = Arc::new(configs);
    let stop = Arc::new(AtomicBool::new(false));
    let ops = Arc::new(AtomicU64::new(0));
    let errors = Arc::new(AtomicU64::new(0));

    let mut handles = Vec::new();
    for i in 0..configs.len() {
        let configs = Arc::clone(&configs);
        let stop = Arc::clone(&stop);
        let ops = Arc::clone(&ops);
        let errors = Arc::clone(&errors);
        handles.push(std::thread::spawn(move || {
            let doc = dom::parse_html(HTML);
            let root = doc.document_element().unwrap();
            let cfg = configs[i];
            while !stop.load(Ordering::Relaxed) {
                let sg = stub_geometry_for_node(&doc, root, &cfg);
                let fast = stub_geometry_for_node_fast(
                    &doc,
                    root,
                    (cfg.viewport_width, cfg.viewport_height),
                    cfg.persona_seed,
                );
                let ok_direct = sg
                    .map(|g| {
                        g.viewport_width == cfg.viewport_width
                            && g.viewport_height == cfg.viewport_height
                            && g.persona_seed == cfg.persona_seed
                            && g.rect.width == cfg.viewport_width
                    })
                    .unwrap_or(false)
                    && fast == sg;
                let tree = layout_with_viewport_config(&doc, &[], &cfg);
                let arc = layout_with_viewport_arc_config(&doc, &[], &cfg);
                let ok_tree = tree.boxes.len() == arc.boxes.len()
                    && with_layout_with_viewport_config(&doc, &[], &cfg, |t| {
                        t.boxes.len() == tree.boxes.len()
                    });
                // Unrelated legacy API using cold env must compile/run too.
                let _ = layout::LayoutCache::new().query(QueryKind::Geometry, &doc, &[], 1024.0, 768.0, 1);
                ops.fetch_add(1, Ordering::Relaxed);
                if !ok_direct || !ok_tree {
                    errors.fetch_add(1, Ordering::Relaxed);
                }
            }
        }));
    }
    // Let threads churn briefly, then stop.
    std::thread::sleep(std::time::Duration::from_millis(120));
    stop.store(true, Ordering::Relaxed);
    for h in handles {
        h.join().unwrap();
    }
    assert!(ops.load(Ordering::Relaxed) > 0);
    assert_eq!(errors.load(Ordering::Relaxed), 0, "explicit config mismatch across threads");

    let after: Vec<Option<String>> = keys.iter().map(|k| std::env::var(k).ok()).collect();
    assert_eq!(after, sentinel, "explicit config path must not mutate process env");

    for (k, v) in keys.iter().zip(saved.iter()) {
        match v {
            Some(s) => std::env::set_var(k, s),
            None => std::env::remove_var(k),
        }
    }
}
