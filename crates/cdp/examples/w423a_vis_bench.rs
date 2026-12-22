//! KYVELIX-W423A — visibility-only CSS index cost bench (no repo fixtures).
//!
//! Reads the W405A/W400A/W411A fixtures from `/tmp/opencode` when present.
//! Prints CSV-ish rows: case, css bytes, sheets parsed, rules indexed, build
//! ms, cached-hit us, apply ms, nodes annotated, doc bytes.
//!
//! Run: cd crates/cdp && cargo run --example w423a_vis_bench

use std::fs;
use std::time::Instant;

use cdp::vis_index::{cached_index, VisibilityIndex};

fn read(p: &str) -> Option<String> {
    fs::read_to_string(p).ok()
}

fn main() {
    let hn_html = read("/tmp/opencode/w400a-hn.html");
    let big_css = read("/tmp/opencode/w411a-1mb.css");
    let extra_css = read("/tmp/opencode/w405a-fixtures/static/assets/extra.css");
    let site_css = read("/tmp/opencode/w405a-fixtures/static/assets/site.css");
    let ssr_css = read("/tmp/opencode/w405a-fixtures/ssr/assets/ssr.css");
    let spa_css = read("/tmp/opencode/w405a-fixtures/spa/assets/spa.css");

    if let Some(h) = &hn_html {
        let t = Instant::now();
        let doc = dom::parse_html(h);
        println!(
            "doc,hn,bytes={},parse_ms={:.3},slots={}",
            h.len(),
            t.elapsed().as_secs_f64() * 1e3,
            doc.arena.len()
        );
    }

    let run = |case: &str, texts: &[String]| {
        let bytes: usize = texts.iter().map(|t| t.len()).sum();
        let t = Instant::now();
        let built = VisibilityIndex::build(texts);
        let build_ms = t.elapsed().as_secs_f64() * 1e3;
        let (sheets, rules) = built
            .as_ref()
            .map(|i| (i.sheets_parsed, i.rules_indexed))
            .unwrap_or((0, 0));
        let cached = if built.is_some() {
            let t = Instant::now();
            let _ = cached_index(texts);
            // First cached call may build; second is the hit.
            let _ = cached_index(texts);
            t.elapsed().as_secs_f64() * 1e6 / 2.0
        } else {
            0.0
        };
        print!(
            "index,{case},css_bytes={bytes},sheets={sheets},rules={rules},\
             build_ms={build_ms:.3},cached_us={cached:.1}"
        );
        if let (Some(h), Some(idx)) = (hn_html.as_ref(), built.as_ref()) {
            let t = Instant::now();
            let mut doc = dom::parse_html(h);
            let parse_ms = t.elapsed().as_secs_f64() * 1e3;
            let t = Instant::now();
            let n = idx.apply_to_document(&mut doc);
            let apply_ms = t.elapsed().as_secs_f64() * 1e3;
            print!(",apply_ms={apply_ms:.3},annotated={n},reparse_ms={parse_ms:.3}");
        }
        println!();
        built
    };

    if let Some(c) = &extra_css {
        run("no-visibility", std::slice::from_ref(c));
    }
    if let Some(c) = &ssr_css {
        run("ssr-208B", std::slice::from_ref(c));
    }
    if let (Some(a), Some(b), Some(c)) = (&site_css, &ssr_css, &spa_css) {
        run(
            "fixtures-3",
            &[a.to_string(), b.to_string(), c.to_string()],
        );
    }
    if let Some(c) = &big_css {
        run("1mb", std::slice::from_ref(c));
        // Multiple small sheets around the big one (sheet cap 12).
        let mut mixed = vec![
            ssr_css.clone().unwrap_or_default(),
            spa_css.clone().unwrap_or_default(),
        ];
        mixed.push(c.clone());
        run("mixed-1mb", &mixed);
    }

    // End-to-end stub geometry reply on a tiny document with a class-hidden
    // target: first probe (build) vs repeated probe (cached) cost.
    if let Some(c) = &ssr_css {
        let nodes = r#"[
            {"t":1,"n":"html","a":{},"c":[1]},
            {"t":1,"n":"body","a":{},"c":[2,3]},
            {"t":1,"n":"div","a":{"id":"h","class":"css-hidden"},"c":[]},
            {"t":1,"n":"div","a":{"id":"v"},"c":[]}
        ]"#;
        let sheet = serde_json::to_string(c).unwrap();
        let payload = format!(
            r#"{{"vw":1024,"vh":768,"sheets":[{sheet}],"nodes":{nodes},"target":2}}"#
        );
        std::env::set_var("KYVELIX_EXTRACTION_MODE", "1");
        std::env::set_var("KYVELIX_SCRAPE_LAZY_CSS", "1");
        std::env::set_var("KYVELIX_SCRAPE_STUB_GEOMETRY", "0");
        let t = Instant::now();
        let a = cdp::offset_bridge::inline_visibility_batch_reply(&format!(
            r#"{{"nodes":{nodes},"targets":[2],"sheets":[{sheet}]}}"#
        ));
        let cold = t.elapsed().as_secs_f64() * 1e3;
        let t = Instant::now();
        let b = cdp::offset_bridge::inline_visibility_batch_reply(&format!(
            r#"{{"nodes":{nodes},"targets":[2],"sheets":[{sheet}]}}"#
        ));
        let warm = t.elapsed().as_secs_f64() * 1e3;
        let _ = payload;
        println!(
            "batch,cold_ms={cold:.3},warm_ms={warm:.3},hidden={},warm_hidden={}",
            a["results"][0]["display_none"], b["results"][0]["display_none"]
        );
    }
}