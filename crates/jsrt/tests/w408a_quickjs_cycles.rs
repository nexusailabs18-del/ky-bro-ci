//! KYVELIX-W408A — QuickJS open/close retention plateau.
//!
//! QuickJS is the extraction/scraping default (selector W408A), so closed
//! tabs must release deterministically: the per-context host-fn registry,
//! wasm table and liveness generation are dropped in `Context::drop`, and
//! the runtime/prelude caches drop with the runtime. 100 sequential
//! create+close cycles must plateau rather than grow linearly.

use jsrt::Runtime;

fn rss_kib() -> u64 {
    if let Ok(text) = std::fs::read_to_string("/proc/self/smaps_rollup") {
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("Rss:") {
                if let Some(kb) = rest.trim().strip_suffix("kB") {
                    if let Ok(v) = kb.trim().parse::<u64>() {
                        return v;
                    }
                }
            }
        }
    }
    0
}

fn mb(kib: u64) -> f64 {
    kib as f64 / 1024.0
}

#[test]
fn w408a_quickjs_100_open_close_cycles_plateau() {
    let rt = Runtime::new().expect("runtime");
    // Root context keeps the runtime alive across the cycles.
    let mut root = rt.new_context().expect("root context");
    let base = rss_kib();
    let mut rss_at_10 = 0u64;
    let mut rss_at_99 = 0u64;
    for cycle in 0..100 {
        let mut ctx = rt.new_context().expect("tab context");
        for i in 0..8 {
            let name = format!("__w408a_host_{i}");
            ctx.register_fn(name.as_str(), 2, move |_c, _a| Ok(serde_json::json!(i)))
                .expect("register host fn");
        }
        let out = ctx.eval(
            "(function(){let a=[];for(let i=0;i<3000;i++){a.push({i:i,s:'x'+i,nested:{v:i}});}\
             globalThis.__w408a_keep=a;for(let j=0;j<6000;j++){({t:j});}return a.length;})()",
            "w408a-cycle.js",
        );
        let ro = out.result.expect("eval should succeed");
        assert_eq!(ro.value, Some(serde_json::json!(3000)));
        drop(ctx);
        if cycle == 10 {
            rss_at_10 = rss_kib();
        }
        if cycle == 99 {
            rss_at_99 = rss_kib();
        }
    }
    let growth = mb(rss_at_99.saturating_sub(rss_at_10));
    let total = mb(rss_at_99.saturating_sub(base));
    eprintln!(
        "W408A quickjs cycles=100 base={:.2}MB rss@10={:.2}MB rss@99={:.2}MB growth_10_99={:+.2}MB total={:+.2}MB",
        mb(base),
        mb(rss_at_10),
        mb(rss_at_99),
        growth,
        total
    );
    assert!(
        growth < 24.0,
        "QuickJS RSS grew {growth:.2}MB from cycle 10 to 99 (expected plateau <24MB)"
    );
    root.gc();
    drop(root);
    drop(rt);
    eprintln!(
        "W408A quickjs after runtime drop rss={:.2}MB (base {:.2}MB)",
        mb(rss_kib()),
        mb(base)
    );
}
