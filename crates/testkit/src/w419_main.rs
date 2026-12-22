//! kyvelix-w419 — per-tab memory ledger + duplicate-representation profiler.
//!
//! Usage:
//!   kyvelix-w419 [--engine BIN] [--fixtures ROOT] [--tabs 1,5,20]
//!                [--cases blank:1,hn:1,hn:5,hn:20,big:1,big:5,big:20]
//!                [--out /tmp/opencode/w419a-ledger.json] [--static-only]
//!
//! Static part: native Rust DOM ledger (`dom::parse_html` structural walk of
//! the SoA columns/payloads/strings) + CSS ledger (eager / lazy shell /
//! materialized / owned-shell) on the exact fixtures served to the engine.
//! Engine part: fresh engine process per (fixture, tabs) case under the
//! scraping default (`KYVELIX_EXTRACTION_MODE=1`, no `--js-backend` →
//! selector default QuickJS), reading `[MEMDBG]` lines (WPT_ENGINE_LOG) and
//! probing the JS DOM via CDP.

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result};
use serde_json::json;

use testkit::w419_ledger::*;

struct Cfg {
    engine: Option<String>,
    fixtures: PathBuf,
    hn_html: PathBuf,
    hn_css: PathBuf,
    big_html: PathBuf,
    big_css: PathBuf,
    cases: Vec<(String, usize, usize, Duration)>, // fixture, tabs, cycles, nav timeout
    out: PathBuf,
    log_dir: PathBuf,
    static_only: bool,
}

impl Default for Cfg {
    fn default() -> Self {
        let d = |n: u64| Duration::from_secs(n);
        Self {
            engine: None,
            fixtures: PathBuf::from("/tmp/opencode/w419a-fixtures"),
            hn_html: PathBuf::from("/tmp/opencode/w400a-hn.html"),
            hn_css: PathBuf::from("/tmp/opencode/w400a-hn.css"),
            big_html: PathBuf::from("/tmp/opencode/w400a-1mb.html"),
            big_css: PathBuf::from("/tmp/opencode/w419a-1mb.css"),
            cases: vec![
                ("blank".into(), 1, 1, d(30)),
                ("hn".into(), 1, 2, d(45)),
                ("hn".into(), 5, 2, d(45)),
                ("hn".into(), 20, 2, d(45)),
                ("big".into(), 1, 2, d(120)),
                ("big".into(), 5, 1, d(120)),
                ("big".into(), 20, 1, d(120)),
            ],
            out: PathBuf::from("/tmp/opencode/w419a-ledger.json"),
            log_dir: PathBuf::from("/tmp/opencode"),
            static_only: false,
        }
    }
}

const USAGE: &str = "\
kyvelix-w419 — per-tab memory ledger + duplicate-representation profiler

  --engine PATH      kyvelix engine binary (default: resolved like other runners)
  --fixtures DIR     fixture root (blank/, hn/, big/) (default /tmp/opencode/w419a-fixtures)
  --cases LIST       comma list of fixture:tabs[:cycles] (default blank:1,hn:1,hn:5,hn:20,big:1,big:5,big:20)
  --out PATH         JSON ledger output (default /tmp/opencode/w419a-ledger.json)
  --static-only      skip the engine runs
  -h, --help";

fn parse_args() -> Result<Cfg> {
    let mut cfg = Cfg::default();
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        let need = |it: &mut std::iter::Skip<std::env::Args>| -> Result<String> {
            it.next().with_context(|| format!("{} needs a value", a))
        };
        match a.as_str() {
            "--engine" => cfg.engine = Some(need(&mut args)?),
            "--fixtures" => cfg.fixtures = PathBuf::from(need(&mut args)?),
            "--out" => cfg.out = PathBuf::from(need(&mut args)?),
            "--static-only" => cfg.static_only = true,
            "--cases" => {
                let spec = need(&mut args)?;
                let mut cases = Vec::new();
                for part in spec.split(',') {
                    let f: Vec<&str> = part.split(':').collect();
                    if f.is_empty() || f[0].is_empty() {
                        continue;
                    }
                    let tabs: usize = f.get(1).and_then(|s| s.parse().ok()).unwrap_or(1);
                    let cycles: usize = f.get(2).and_then(|s| s.parse().ok()).unwrap_or(2);
                    let secs: u64 = match f[0] {
                        "big" => 120,
                        "blank" => 30,
                        _ => 45,
                    };
                    cases.push((f[0].to_string(), tabs, cycles, Duration::from_secs(secs)));
                }
                cfg.cases = cases;
            }
            "-h" | "--help" => {
                println!("{}", USAGE);
                std::process::exit(0);
            }
            other => anyhow::bail!("unknown argument {} (--help)", other),
        }
    }
    Ok(cfg)
}

fn print_dom(label: &str, l: &DomLedger) {
    println!(
        "[dom:{}] total={}B ({:.2}MB) hot={} payload={} child_spill={} attr_spill={} strings={} side={} | nodes={} els={} text={} attrs={} | str tag={} attrN={} attrV={} text={} comment={} ns={} | dup tag={} attrN={} attrV={} text={}",
        label,
        l.total_bytes,
        l.total_bytes as f64 / (1024.0 * 1024.0),
        l.hot_columns_bytes,
        l.payload_struct_bytes,
        l.children_spill_bytes,
        l.attr_spill_bytes,
        l.strings_total_bytes,
        l.side_tables_bytes,
        l.live_nodes,
        l.elements,
        l.texts,
        l.attrs,
        l.tag_bytes,
        l.attr_name_bytes,
        l.attr_value_bytes,
        l.text_bytes,
        l.comment_bytes,
        l.ns_bytes,
        l.tag_dup_bytes,
        l.attr_name_dup_bytes,
        l.attr_value_dup_bytes,
        l.text_dup_bytes
    );
}

fn print_css(label: &str, rows: &[CssLedger]) {
    for r in rows {
        println!(
            "[css:{}:{}] total={}B struct={} strings={} src={} rules={} sel={} decl={} deferred={} mat={} deferred_len={:?} diag(dshells={},mat={},eager={})",
            label,
            r.state,
            r.total_bytes,
            r.struct_bytes,
            r.string_bytes,
            r.source_bytes,
            r.rule_count,
            r.selector_count,
            r.decl_count,
            r.is_deferred,
            r.is_materialized,
            r.deferred_source_len,
            r.diag_deferred_shells,
            r.diag_sheets_materialized,
            r.diag_eager_parses
        );
    }
}

fn print_engine(c: &EngineCase) {
    let commits: Vec<String> = c
        .memdbg
        .commits
        .iter()
        .map(|x| {
            format!(
                "heap={}KB rb={}KB/{}",
                x.js_heap_kb, x.resp_bodies_kb, x.resp_bodies_n
            )
        })
        .collect();
    println!(
        "[engine:{}:{}] boot_rss={:.2}MB after_rss={:.2}MB pss={:.2}MB hwm={:.2}MB post_close={:.2}MB cycle2_close={:.2}MB | world_settle heap_before={}KB heap_after={}KB rss_after={:.2}MB | commits={} nav_total_ms={:.0}",
        c.fixture,
        c.tabs,
        kb_to_mb(c.boot_rss_kb),
        kb_to_mb(c.after_rss_kb),
        kb_to_mb(c.after_pss_kb),
        kb_to_mb(c.after_hwm_kb),
        kb_to_mb(c.post_close_rss_kb),
        kb_to_mb(c.cycle2_post_close_rss_kb),
        c.world_settle_heap_before_kb,
        c.world_settle_heap_after_kb,
        kb_to_mb(c.world_settle_rss_after_kb),
        commits.len(),
        c.nav_ms_total
    );
    if let Some(last) = c.memdbg.commits.last() {
        println!(
            "[engine:{}:{}] last_commit url={} js_heap={}KB ({:.2}MB) resp_bodies={}KB/{} shim_cache={}KB/{} jobs={}/{}KB har={} idle={} frames={} handles={} docs={}",
            c.fixture,
            c.tabs,
            last.url,
            last.js_heap_kb,
            kb_to_mb(last.js_heap_kb),
            last.resp_bodies_kb,
            last.resp_bodies_n,
            last.shim_cache_kb,
            last.shim_cache_n,
            last.jobs_n,
            last.jobs_kb,
            last.har,
            last.idle_conns,
            last.frames,
            last.handles,
            last.docs
        );
    }
    println!(
        "[engine:{}:{}] probe={} dom_counters={}",
        c.fixture,
        c.tabs,
        serde_json::to_string(&c.probe).unwrap_or_default(),
        serde_json::to_string(&c.dom_counters).unwrap_or_default()
    );
    let mut reqs = request_totals(&c.requests);
    let mut keys: Vec<String> = reqs.keys().cloned().collect();
    keys.sort();
    let rs: Vec<String> = keys
        .iter()
        .map(|k| {
            let (n, wire, raw) = reqs.remove(k).unwrap();
            format!("{} x{} wire={}B raw={}B", k, n, wire, raw)
        })
        .collect();
    println!("[engine:{}:{}] requests={}", c.fixture, c.tabs, rs.join("; "));
}

async fn run(cfg: Cfg) -> Result<()> {
    let hn_html = std::fs::read_to_string(&cfg.hn_html)
        .with_context(|| format!("read {}", cfg.hn_html.display()))?;
    let hn_css = std::fs::read_to_string(&cfg.hn_css)
        .with_context(|| format!("read {}", cfg.hn_css.display()))?;
    let big_html = std::fs::read_to_string(&cfg.big_html)
        .with_context(|| format!("read {}", cfg.big_html.display()))?;
    let big_css = std::fs::read_to_string(&cfg.big_css).unwrap_or_default();

    // ---- static ledgers ----
    css::scrape::reset_css_diagnostics();
    let hn_dom = dom_ledger_for_html(&hn_html);
    let big_dom = dom_ledger_for_html(&big_html);
    print_dom("hn", &hn_dom);
    print_dom("big", &big_dom);
    let hn_css_rows = css_ledger_for_text(&hn_css);
    let big_css_rows = css_ledger_for_text(&big_css);
    print_css("hn", &hn_css_rows);
    print_css("big", &big_css_rows);
    let env_lazy = css::StyleMode::from_env().is_lazy();
    println!(
        "[css:env] KYVELIX_SCRAPE_LAZY_CSS set={} lazy={} (engine extraction default turns lazy ON via cdp::scrape_wire)",
        std::env::var("KYVELIX_SCRAPE_LAZY_CSS").is_ok(),
        env_lazy
    );

    // ---- engine cases ----
    let mut engine_cases: Vec<EngineCase> = Vec::new();
    if !cfg.static_only {
        let engine = cfg
            .engine
            .clone()
            .or_else(|| std::env::var("WPT_ENGINE_BIN").ok())
            .unwrap_or_else(|| "target/x86_64-unknown-linux-gnu/release/kyvelix".to_string());
        println!("[engine] binary={}", engine);
        let mut port = 9711u16;
        for (idx, (fixture, tabs, cycles, timeout)) in cfg.cases.iter().enumerate() {
            let tag = format!("{}-{}-c{}", fixture, tabs, cycles);
            let ecfg = EngineRunCfg {
                binary: engine.clone(),
                fixtures_root: cfg.fixtures.clone(),
                fixture: fixture.clone(),
                tabs: *tabs,
                cycles: *cycles,
                nav_timeout: *timeout,
                cdp_port: port,
                log_dir: cfg.log_dir.clone(),
                run_tag: tag.clone(),
            };
            port += 7;
            eprintln!("[run] case {} (#{})", tag, idx);
            let res = run_engine_case(&ecfg).await;
            match res {
                Ok(c) => {
                    print_engine(&c);
                    engine_cases.push(c);
                }
                Err(e) => {
                    eprintln!("[run] case {} FAILED: {:#}", tag, e);
                }
            }
        }
    }

    // ---- composed ledger JSON ----
    let find = |fixture: &str, tabs: usize| -> Option<&EngineCase> {
        engine_cases.iter().find(|c| c.fixture == fixture && c.tabs == tabs)
    };
    let blank = find("blank", 1);
    let mut combined = json!({
        "dom": {"hn": hn_dom, "big": big_dom},
        "css": {"hn": hn_css_rows, "big": big_css_rows, "env_lazy": env_lazy},
        "engine": engine_cases,
    });
    let blank_heap = blank
        .and_then(|b| b.memdbg.commits.last())
        .map(|c| c.js_heap_kb)
        .unwrap_or(0);
    let blank_world = blank.map(|b| b.world_settle_heap_after_kb).unwrap_or(0);
    for (fx, dom) in [("hn", &hn_dom), ("big", &big_dom)] {
        let Some(c1) = find(fx, 1) else { continue };
        let hheap = c1.memdbg.commits.last().map(|c| c.js_heap_kb).unwrap_or(0);
        let dup = summarize_duplicates(dom, &c1.probe);
        let js_dom_delta_kb = hheap.saturating_sub(blank_heap);
        combined[format!("per_tab_{}", fx)] = json!({
            "blank_js_heap_kb": blank_heap,
            "blank_world_settle_kb": blank_world,
            "js_heap_kb": hheap,
            "js_dom_delta_kb": js_dom_delta_kb,
            "world_settle_heap_kb": c1.world_settle_heap_after_kb,
            "native_dom_bytes": dom.total_bytes,
            "duplicate": dup,
            "boot_rss_kb": c1.boot_rss_kb,
            "after_rss_kb": c1.after_rss_kb,
            "post_close_rss_kb": c1.post_close_rss_kb,
            "cycle2_post_close_rss_kb": c1.cycle2_post_close_rss_kb,
            "rss_minus_boot_kb": c1.after_rss_kb.saturating_sub(c1.boot_rss_kb),
        });
        println!(
            "[compose:{}] blank_js_heap={}KB blank_world={}KB js_heap={}KB js_dom_delta={}KB ({:.2}MB) | native_dom={}B ({:.2}MB) | dup rust_text={}B js_text_units={} rust_attrs={} js_attrs={} rust_nodes={} js_nodes={} js_lazy_sheets={} js_css_units={} js_rules={}",
            fx, blank_heap, blank_world, hheap, js_dom_delta_kb, js_dom_delta_kb as f64 / 1024.0,
            dom.total_bytes, dom.total_bytes as f64 / (1024.0 * 1024.0),
            dup.rust_text_bytes, dup.js_text_units,
            dup.rust_attrs, dup.js_attrs,
            dup.rust_nodes, dup.js_nodes,
            dup.js_lazy_sheets, dup.js_css_text_units, dup.js_sheet_rules
        );
    }
    // marginal RSS table
    for fixture in ["hn", "big"] {
        let mut rows: Vec<(usize, u64, u64)> = engine_cases
            .iter()
            .filter(|c| c.fixture == fixture)
            .map(|c| (c.tabs, c.after_rss_kb, c.boot_rss_kb))
            .collect();
        rows.sort_by_key(|r| r.0);
        for w in rows.windows(2) {
            let (ta, ra, _) = w[0];
            let (tb, rb, _) = w[1];
            println!(
                "[marginal:{}] {}->{} tabs: {:.2} KB/tab ({:.3} MB/tab)",
                fixture,
                ta,
                tb,
                marginal_per_tab(ra, ta, rb, tb),
                marginal_per_tab(ra, ta, rb, tb) / 1024.0
            );
        }
        for (t, r, boot) in rows.iter() {
            println!(
                "[marginal:{}] boot->{} tabs: {:.2} MB/tab (boot={:.2}MB after={:.2}MB)",
                fixture,
                t,
                (kb_to_mb(*r) - kb_to_mb(*boot)) / (*t as f64),
                kb_to_mb(*boot),
                kb_to_mb(*r)
            );
        }
    }

    let _ = top_consumers(&[("a", 1.0)]);
    std::fs::write(&cfg.out, serde_json::to_string_pretty(&combined)?)
        .with_context(|| format!("write {}", cfg.out.display()))?;
    println!("[out] {}", cfg.out.display());
    Ok(())
}

fn main() {
    let cfg = match parse_args() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("[w419] argument error: {}\n{}", e, USAGE);
            std::process::exit(2);
        }
    };
    let rt = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("[w419] tokio runtime: {}", e);
            std::process::exit(2);
        }
    };
    if let Err(e) = rt.block_on(run(cfg)) {
        eprintln!("[w419] ERROR: {:#}", e);
        std::process::exit(1);
    }
}
