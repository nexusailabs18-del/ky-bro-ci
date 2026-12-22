//! KYVELIX-W411A: scraping-mode lazy CSS + retained-string memory probe.
//!
//! Run:
//!   CARGO_TARGET_DIR=... cargo run --release -p css --example w411a_bench -- \
//!       <1mb.css> <hn.css>
//!
//! Reports, per fixture:
//!   * eager parse (full_compat) time / allocs / live bytes / retained strings
//!   * lazy shell creation time / allocs / live bytes (no tokenize)
//!   * materialization time / allocs / live bytes (source released)
//!   * rules equality lazy-materialized vs eager
//!   * string buckets: len vs capacity, tokens/unique/dup bytes, interning gain
//!   * diagnostics counters (consumer touched / deferred / materialized)

use std::alloc::{GlobalAlloc, Layout, System};
use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::time::Instant;

struct CountingAlloc;
static ALLOC_CALLS: AtomicU64 = AtomicU64::new(0);
static ALLOC_BYTES: AtomicU64 = AtomicU64::new(0);
static REALLOC_CALLS: AtomicU64 = AtomicU64::new(0);
static LIVE_BYTES: AtomicI64 = AtomicI64::new(0);

unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOC_CALLS.fetch_add(1, Ordering::Relaxed);
        ALLOC_BYTES.fetch_add(layout.size() as u64, Ordering::Relaxed);
        LIVE_BYTES.fetch_add(layout.size() as i64, Ordering::Relaxed);
        System.alloc(layout)
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE_BYTES.fetch_sub(layout.size() as i64, Ordering::Relaxed);
        System.dealloc(ptr, layout)
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        REALLOC_CALLS.fetch_add(1, Ordering::Relaxed);
        ALLOC_BYTES.fetch_add(new_size.saturating_sub(layout.size()) as u64, Ordering::Relaxed);
        LIVE_BYTES.fetch_add(new_size as i64 - layout.size() as i64, Ordering::Relaxed);
        System.realloc(ptr, layout, new_size)
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        ALLOC_CALLS.fetch_add(1, Ordering::Relaxed);
        ALLOC_BYTES.fetch_add(layout.size() as u64, Ordering::Relaxed);
        LIVE_BYTES.fetch_add(layout.size() as i64, Ordering::Relaxed);
        System.alloc_zeroed(layout)
    }
}

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc;

#[derive(Clone, Copy, Default)]
struct Snap {
    calls: u64,
    bytes: u64,
    reallocs: u64,
    live: i64,
}
fn snap() -> Snap {
    Snap {
        calls: ALLOC_CALLS.load(Ordering::Relaxed),
        bytes: ALLOC_BYTES.load(Ordering::Relaxed),
        reallocs: REALLOC_CALLS.load(Ordering::Relaxed),
        live: LIVE_BYTES.load(Ordering::Relaxed),
    }
}
fn diff(a: Snap, b: Snap) -> Snap {
    Snap {
        calls: b.calls.saturating_sub(a.calls),
        bytes: b.bytes.saturating_sub(a.bytes),
        reallocs: b.reallocs.saturating_sub(a.reallocs),
        live: b.live - a.live,
    }
}

#[derive(Default)]
struct Bucket {
    tokens: usize,
    unique: usize,
    len: usize,
    cap: usize,
    unique_bytes: usize,
    seen: HashMap<String, usize>,
}
impl Bucket {
    fn add(&mut self, s: &String) {
        self.tokens += 1;
        self.len += s.len();
        self.cap += s.capacity();
        let e = self.seen.entry(s.clone()).or_insert(0);
        if *e == 0 {
            self.unique += 1;
            self.unique_bytes += s.len();
        }
        *e += 1;
    }
    fn hit(&self) -> f64 {
        if self.tokens == 0 {
            0.0
        } else {
            1.0 - self.unique as f64 / self.tokens as f64
        }
    }
    fn dup_bytes(&self) -> usize {
        self.len.saturating_sub(self.unique_bytes)
    }
    fn print(&self, name: &str) {
        println!(
            "| {name} | {} | {} | {:.1}% | {} | {} | {} | {} | {} |",
            self.tokens,
            self.unique,
            self.hit() * 100.0,
            self.len,
            self.cap,
            self.cap - self.len,
            self.dup_bytes(),
            self.unique * 24
        );
    }
}

fn rules_equal(a: &[css::StyleRule], b: &[css::StyleRule]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b.iter()).all(|(x, y)| {
        x.order == y.order && x.selectors == y.selectors && x.declarations == y.declarations
    })
}

fn stats(sheet: &css::StyleSheet) -> (usize, usize, usize, [Bucket; 6]) {
    let mut b: [Bucket; 6] = Default::default();
    let mut selectors = 0usize;
    let mut decls = 0usize;
    for rule in sheet.rules() {
        for sel in &rule.selectors {
            selectors += 1;
            for (_, comp) in &sel.parts {
                if let Some(t) = &comp.tag {
                    b[2].add(t);
                }
                if let Some(id) = &comp.id {
                    b[5].add(id);
                }
                for c in &comp.classes {
                    b[3].add(c);
                }
                for a in &comp.attrs {
                    b[4].add(&a.name);
                    b[4].add(&a.value);
                }
            }
        }
        for d in &rule.declarations {
            decls += 1;
            b[0].add(&d.property);
            b[1].add(&d.value);
        }
    }
    (sheet.rules().len(), selectors, decls, b)
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 3 {
        eprintln!("usage: w411a_bench <1mb.css> <hn.css>");
        std::process::exit(2);
    }
    for path in &args[1..] {
        let name = std::path::Path::new(path)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(path);
        let input = std::fs::read_to_string(path).expect("read css");
        println!("## fixture {name} ({} B)", input.len());

        // ---- eager (full_compat, gate off) ----
        css::reset_css_diagnostics();
        let mut best_eager_ms = f64::MAX;
        let mut eager_alloc = Snap::default();
        let mut eager_sheet = None;
        for _ in 0..3 {
            let s0 = snap();
            let t0 = Instant::now();
            let (sheet, next) = css::StyleSheet::parse_with_order_mode(&input, 0, css::StyleMode::Eager);
            let dt = t0.elapsed().as_secs_f64() * 1000.0;
            let s1 = snap();
            if dt < best_eager_ms {
                best_eager_ms = dt;
                eager_alloc = diff(s0, s1);
            }
            let _ = next;
            eager_sheet = Some(sheet);
        }
        let eager_sheet = eager_sheet.unwrap();
        let diag_eager = css::css_diagnostics();
        let (erules, esels, edecls, ebuckets) = stats(&eager_sheet);
        let eager_live = eager_alloc.live;
        println!(
            "eager: {:.3} ms (min of 3), {} rules, {} selectors, {} declarations; alloc {} calls / {} B / {} reallocs; live +{} B; materialized={}",
            best_eager_ms, erules, esels, edecls, eager_alloc.calls, eager_alloc.bytes, eager_alloc.reallocs, eager_live, eager_sheet.is_materialized()
        );
        println!(
            "eager diagnostics: touched={} touches={} eager_parses={} deferred={} materialized={} cascades={}",
            css::css_consumer_touched(),
            diag_eager.consumer_touches,
            diag_eager.eager_sheet_parses,
            diag_eager.deferred_sheets_created,
            diag_eager.sheets_materialized,
            diag_eager.cascade_queries
        );
        let total_str_cap: usize = ebuckets.iter().map(|b| b.cap).sum();
        let total_str_len: usize = ebuckets.iter().map(|b| b.len).sum();
        println!(
            "retained strings: cap {} B (len {} B; prop {} / value {} / sel_tag {} / sel_class {} / sel_attr {} / sel_id {})",
            total_str_cap, total_str_len, ebuckets[0].cap, ebuckets[1].cap, ebuckets[2].cap, ebuckets[3].cap, ebuckets[4].cap, ebuckets[5].cap
        );
        println!("| bucket | tokens | unique | hit | len | cap | cap-len | dup B | +24B/unique |");
        println!("|---|---:|---:|---:|---:|---:|---:|---:|---:|");
        ebuckets[0].print("css property names");
        ebuckets[1].print("css values");
        ebuckets[2].print("selector tag names");
        ebuckets[3].print("selector class tokens");
        ebuckets[4].print("selector attr name/value");
        ebuckets[5].print("selector id names");

        // ---- lazy shell creation ----
        css::reset_css_diagnostics();
        let s0 = snap();
        let t0 = Instant::now();
        let (lazy, next_lazy) = css::StyleSheet::parse_with_order_mode(&input, 0, css::StyleMode::Lazy);
        let shell_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let shell_alloc = diff(s0, snap());
        let diag_shell = css::css_diagnostics();
        let peek_len = lazy.rules_if_materialized().len();
        println!(
            "lazy shell: {:.3} ms; alloc {} calls / {} B / {} reallocs; live +{} B; is_materialized={} deferred={} source_len={:?} peek_rules={} next_order={}",
            shell_ms,
            shell_alloc.calls,
            shell_alloc.bytes,
            shell_alloc.reallocs,
            shell_alloc.live,
            lazy.is_materialized(),
            lazy.is_deferred(),
            lazy.deferred_source_len(),
            peek_len,
            next_lazy
        );
        println!(
            "shell diagnostics: touched={} deferred_created={} materialized={}",
            css::css_consumer_touched(),
            diag_shell.deferred_sheets_created,
            diag_shell.sheets_materialized
        );

        // ---- materialize on first real query (rules() cached) ----
        let s0 = snap();
        let t0 = Instant::now();
        let lazy_rules = lazy.rules();
        let mat_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let mat_alloc = diff(s0, snap());
        let diag_mat = css::css_diagnostics();
        let equal = rules_equal(lazy_rules, &eager_sheet.rules);
        println!(
            "materialize: {:.3} ms; alloc {} calls / {} B / {} reallocs; live delta +{} B; rules_equal_eager={} is_materialized={} source_len_after={:?}",
            mat_ms,
            mat_alloc.calls,
            mat_alloc.bytes,
            mat_alloc.reallocs,
            mat_alloc.live,
            equal,
            lazy.is_materialized(),
            lazy.deferred_source_len()
        );
        println!(
            "materialize diagnostics: touched={} touches={} materialized={}",
            css::css_consumer_touched(),
            diag_mat.consumer_touches,
            diag_mat.sheets_materialized
        );

        // ---- repeated query is free (cached) ----
        let s0 = snap();
        let t0 = Instant::now();
        for _ in 0..100 {
            std::hint::black_box(lazy.rules());
        }
        let rep_alloc = diff(s0, snap());
        println!(
            "repeat rules() x100: {:.3} ms, {} allocs / {} B; materialized_count={}",
            t0.elapsed().as_secs_f64() * 1000.0,
            rep_alloc.calls,
            rep_alloc.bytes,
            css::css_diagnostics().sheets_materialized
        );

        // ---- ensure_materialized promotion path ----
        let mut lazy2 = css::StyleSheet::parse_with_order_mode(&input, 0, css::StyleMode::Lazy).0;
        let t0 = Instant::now();
        let did = lazy2.ensure_materialized();
        let promote_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let equal2 = rules_equal(&lazy2.rules, &eager_sheet.rules);
        println!(
            "ensure_materialized: {:.3} ms; did_parse={} is_materialized={} is_deferred={} rules_equal_eager={} rules_field={}",
            promote_ms, did, lazy2.is_materialized(), lazy2.is_deferred(), equal2, lazy2.rules.len()
        );
        // second ensure is a no-op
        println!("ensure_materialized again: did_parse={}", lazy2.ensure_materialized());

        // ---- non-triggering peek on fresh shell ----
        let lazy3 = css::StyleSheet::parse_with_order_mode(&input, 0, css::StyleMode::Lazy).0;
        let s0 = snap();
        let t0 = Instant::now();
        for _ in 0..100 {
            std::hint::black_box(lazy3.rules_if_materialized());
        }
        let peek_alloc = diff(s0, snap());
        println!(
            "peek rules_if_materialized x100: {:.4} ms, {} allocs / {} B, still_materialized={}",
            t0.elapsed().as_secs_f64() * 1000.0,
            peek_alloc.calls,
            peek_alloc.bytes,
            lazy3.is_materialized()
        );

        // ---- owned deferred constructor (zero-copy) ----
        let owned = input.clone();
        let t0 = Instant::now();
        let lazy4 = css::StyleSheet::parse_deferred(owned, 0);
        let owned_ms = t0.elapsed().as_secs_f64() * 1000.0;
        println!(
            "parse_deferred(owned String): {:.4} ms; deferred={} source_len={:?}",
            owned_ms,
            lazy4.is_deferred(),
            lazy4.deferred_source_len()
        );
        drop(lazy4);
        drop(lazy3);
        drop(lazy2);
        drop(lazy);
        drop(eager_sheet);
        println!();
    }
}
