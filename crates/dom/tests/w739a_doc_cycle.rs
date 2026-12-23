//! KYVELIX-W739A — per-world DOM allocation retention audit.
//!
//! Engine-level evidence (W695A/W697A/W737A): sequential create → navigate →
//! close cycles in QuickJS grow ~1.2–1.45 MB/cycle with **no plateau**, while
//! `about:blank` cycles are flat, and moving the whole JS heap off glibc
//! (W737A per-world `JS_NewRuntime2` allocator) leaves the slope unchanged ⇒
//! the retainer is *host-side* per-world allocation. The DOM `Document` is the
//! largest host-side per-world allocation, so this suite proves the DOM half
//! of that accounting is clean, with a counting global allocator (no engine,
//! no CDP):
//!
//! 1. 200 create → parse → work → drop cycles of a large HN-like page return
//!    every byte (live-bytes plateau, not just RSS);
//! 2. the same through `DomHostAdapter` (the cdp native-DOM bridge surface);
//! 3. a fully populated document (scan caches, wrapper table, journal,
//!    interned `Arc<str>` values) frees everything on drop — no process-global
//!    map/static keeps the document or its interned strings alive;
//! 4. 200 streaming reuses of ONE document (`parse_html_into`, the navigation
//!    reuse path) stay bounded (retained capacity only, no growth per reuse);
//! 5. 200 documents alive at once → drop all → back to baseline (no
//!    cross-document global retention, no `Arc` cycle).
//!
//! If any of these fail, the residual is DOM-owned; if they pass, the residual
//! reported to cdp is the adapter/journal/wrapper bridge + glibc arena
//! behaviour (see the wave report for the exact hook spec).

use dom::node::NodeId;
use dom::{
    parse_and_extract, parse_html, parse_html_into, Document, DomHostAdapter, DomOp, NativeExtractOptions,
    NodeData, NodeType,
};
use std::alloc::{GlobalAlloc, Layout, System};
use std::mem::size_of;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};

// ---------------------------------------------------------------------------
// Counting global allocator (live / peak bytes, call counts)
// ---------------------------------------------------------------------------

struct CountingAlloc;

static LIVE: AtomicI64 = AtomicI64::new(0);
static PEAK: AtomicI64 = AtomicI64::new(0);
static A_CALLS: AtomicU64 = AtomicU64::new(0);
static A_BYTES: AtomicU64 = AtomicU64::new(0);
static R_CALLS: AtomicU64 = AtomicU64::new(0);

#[inline]
fn bump(delta: i64) {
    let live = LIVE.fetch_add(delta, Ordering::Relaxed) + delta;
    PEAK.fetch_max(live, Ordering::Relaxed);
}

unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let p = unsafe { System.alloc(layout) };
        if !p.is_null() {
            A_CALLS.fetch_add(1, Ordering::Relaxed);
            A_BYTES.fetch_add(layout.size() as u64, Ordering::Relaxed);
            bump(layout.size() as i64);
        }
        p
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let p = unsafe { System.alloc_zeroed(layout) };
        if !p.is_null() {
            A_CALLS.fetch_add(1, Ordering::Relaxed);
            A_BYTES.fetch_add(layout.size() as u64, Ordering::Relaxed);
            bump(layout.size() as i64);
        }
        p
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        bump(-(layout.size() as i64));
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let p = unsafe { System.realloc(ptr, layout, new_size) };
        if !p.is_null() {
            R_CALLS.fetch_add(1, Ordering::Relaxed);
            bump(new_size as i64 - layout.size() as i64);
        }
        p
    }
}

#[global_allocator]
static ALLOC: CountingAlloc = CountingAlloc;

/// The live/peak counters are process-global, so these retention tests must
/// never run concurrently (CI runs with `--test-threads=1`; this keeps a plain
/// `cargo test -p dom` honest too).
static TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn serialized() -> std::sync::MutexGuard<'static, ()> {
    TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

#[inline]
fn live() -> i64 {
    LIVE.load(Ordering::Relaxed)
}

fn rss_kb() -> u64 {
    std::fs::read_to_string("/proc/self/statm")
        .ok()
        .and_then(|s| s.split_whitespace().nth(1)?.parse::<u64>().ok())
        .map(|p| p * 4)
        .unwrap_or(0)
}

/// Print a line that always reaches the CI log: libtest captures the
/// `print!`/`eprint!` macros per test, so the dom job (which runs without
/// `--nocapture`) would otherwise hide every number below. Writing to the
/// real stderr handle bypasses that capture.
fn report(msg: &str) {
    use std::io::Write;
    let _ = writeln!(std::io::stderr(), "{msg}");
}

// ---------------------------------------------------------------------------
// Fixture: HN-like page (long repeated class values → document interner,
// entities → text allocation, deep tables → child spill)
// ---------------------------------------------------------------------------

fn hn_like(stories: usize) -> String {
    let mut s = String::with_capacity(stories * 900);
    s.push_str(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\">\
         <title>Hacker News</title>\
         <style>.athing{display:block} .titleline>a{color:#000} .subtext{font-size:7pt}</style>\
         <script>window.__hn=1;function f(){return document.querySelectorAll('.athing').length}</script>\
         </head><body><center><table id=\"hnmain\" class=\"itemlist table-striped\"><tbody>",
    );
    for i in 0..stories {
        s.push_str(&format!(
            "<tr class=\"athing submission\" id=\"row{i}\">\
               <td class=\"title\"><span class=\"rank\">{n}</span></td>\
               <td class=\"votelinks\"><center><a id=\"up_{i}\" href=\"vote?id={i}&amp;how=up\">\
                 <div class=\"votearrow\" title=\"upvote\"></div></a></center></td>\
               <td class=\"title\"><span class=\"titleline\">\
                 <a href=\"https://example{i}.test/item?id={i}\">Story number {i} with a moderately long headline about things</a>\
               </span><span class=\"sitebit comhead\"> (<a href=\"from?site=example{i}.test\">\
                 <span class=\"sitestr\">example{i}.test</span></a>)</span></td></tr>\
             <tr><td colspan=\"2\"></td><td class=\"subtext\">\
               <span class=\"score\" id=\"score_{i}\">{score} points</span> by \
               <a href=\"user?id=u{i}\" class=\"hnuser\">user{i}</a> \
               <span class=\"age\"><a href=\"item?id={i}\">{i} hours ago</a></span> | \
               <a href=\"hide?id={i}&amp;auth=deadbeef\">hide</a> | \
               <a href=\"item?id={i}\">{comments}&nbsp;comments</a></td></tr>",
            n = i + 1,
            score = (i * 7) % 500,
            comments = (i * 3) % 90,
        ));
    }
    s.push_str("</tbody></table></center></body></html>");
    s
}

const SELECTORS: [&str; 6] = [
    "tr.athing",
    "td.title a",
    "#hnmain tbody tr",
    "span.comhead a",
    ".subtext .hnuser",
    "a[href^=\"item?id=\"]",
];

// ---------------------------------------------------------------------------
// Per-document retained (capacity) bytes — the DOM ledger
// ---------------------------------------------------------------------------

fn retained(doc: &Document) -> usize {
    let a = &doc.arena;
    let mut n = 0usize;
    n += a.node_type_array.capacity() * size_of::<NodeType>();
    n += a.parent_index_array.capacity() * 4;
    n += a.children_array.capacity() * size_of::<smallvec::SmallVec<[NodeId; 4]>>();
    n += a.prev_sibling_array.capacity() * 4;
    n += a.next_sibling_array.capacity() * 4;
    n += a.flags_array.capacity() * size_of::<u8>();
    n += a.style_version_array.capacity() * 4;
    n += a.archetype_slot_array.capacity() * 4;
    n += a.child_index_array.capacity() * 4;
    n += a.element_index_array.capacity() * 4;
    n += a.element_count_array.capacity() * 4;
    n += a.slot_generation_array.capacity() * 4;
    n += a.wrapper_slot_array.capacity() * 4;
    n += a.wrapper_version_array.capacity() * 4;
    n += a.child_head_array.capacity() * 4;
    n += a.element_base_array.capacity() * 4;
    for c in a.children_array.iter() {
        if c.spilled() {
            n += c.capacity() * size_of::<NodeId>();
        }
    }
    let payloads: [&Vec<dom::Node>; 6] = [
        &a.element_array,
        &a.text_content_array,
        &a.comment_array,
        &a.doctype_array,
        &a.fragment_array,
        &a.pi_array,
    ];
    for v in payloads {
        n += v.capacity() * size_of::<dom::Node>();
        for node in v.iter() {
            match &node.data {
                NodeData::Element(e) => {
                    n += e.tag_name.capacity();
                    if let Some(ns) = &e.namespace {
                        n += ns.capacity();
                    }
                    if e.attrs.spilled() {
                        n += e.attrs.capacity() * size_of::<dom::arena::Attr>();
                    }
                    for at in e.attrs.iter() {
                        n += at.name.capacity() + at.value.capacity();
                    }
                }
                NodeData::Text(t) => n += t.capacity(),
                NodeData::Comment(c) => n += c.capacity(),
                NodeData::Doctype { name, public_id, system_id } => {
                    n += name.capacity() + public_id.capacity() + system_id.capacity()
                }
                NodeData::ProcessingInstruction { target, data } => {
                    n += target.capacity() + data.capacity()
                }
                NodeData::DocumentFragment => {}
            }
        }
    }
    n += doc.document_children.capacity() * 4;
    n += doc.scan_cache_stats().approx_bytes;
    n += doc.wrapper_live_count() * 16;
    n
}

// ---------------------------------------------------------------------------
// Per-cycle work: what the cdp native-DOM bridge does to a document
// ---------------------------------------------------------------------------

fn work(doc: &mut Document, html: &str) -> usize {
    // scan-cache population (tag/class/id indexes, selector + text caches)
    for sel in SELECTORS {
        let _ = doc.query_selector_all(sel);
        let _ = doc.query_selector(sel);
    }
    if let Some(root) = doc.document_element() {
        let _ = doc.text_content(root);
    }
    let _ = doc.get_element_by_id("row3");
    // wrapper minting + resolve (bridge handle path)
    let els = doc.query_selector_all("tr,td,a,span").unwrap_or_default();
    let mut handles = 0usize;
    for &e in els.iter().take(1024) {
        if doc.ensure_wrapper_handle(e).is_some() {
            handles += 1;
        }
    }
    // journal: enqueue attribute mutations, then drain (apply)
    if let Some(&e) = els.first() {
        if let Some(h) = doc.ensure_wrapper_handle(e) {
            for i in 0..128u32 {
                let _ = doc.enqueue_set_attribute(h, "data-w739", &format!("v{i}"));
            }
            let _ = doc.journal_drain_apply();
        }
    }
    let _ = doc.prune_wrapper_handles();
    // native extraction (the cdp fast path) — separate parse + extract
    let _ = parse_and_extract(html, &NativeExtractOptions::default());
    handles
}

fn cycle(html: &str) -> usize {
    let mut doc = parse_html(html);
    let h = work(&mut doc, html);
    let _retained = retained(&doc);
    drop(doc);
    h
}

// ---------------------------------------------------------------------------
// 1. 200 create → parse → work → drop cycles: live-bytes plateau
// ---------------------------------------------------------------------------

#[test]
fn w739a_200_document_cycles_live_bytes_plateau() {
    let _serial = serialized();
    let html = hn_like(120);
    assert!(html.len() > 60_000, "fixture must be large: {}", html.len());

    // warm-up (lazy statics, allocator size classes, fixture temporaries)
    for _ in 0..10 {
        let _ = cycle(&html);
    }

    // One instrumented cycle: per-document DOM footprint (report number).
    let (one_retained, one_slots) = {
        let mut d = parse_html(&html);
        let _ = work(&mut d, &html);
        (retained(&d), d.arena.len())
    };
    report(&format!(
        "w739a fixture: {} B html -> {} nodes / {} B retained DOM per document",
        html.len(),
        one_slots,
        one_retained
    ));

    let base = live();
    let rss0 = rss_kb();
    let calls0 = A_CALLS.load(Ordering::Relaxed);
    let mut samples: Vec<i64> = Vec::with_capacity(200);
    let mut handles = 0usize;
    for i in 0..200 {
        handles += cycle(&html);
        samples.push(live() - base);
        if i % 50 == 49 {
            report(&format!(
                "w739a cycle {:3}: live_delta {:>8} B  rss {:>7} KiB  calls {:>9}",
                i + 1,
                samples[i],
                rss_kb(),
                A_CALLS.load(Ordering::Relaxed) - calls0
            ));
        }
    }
    let rss1 = rss_kb();
    let calls = A_CALLS.load(Ordering::Relaxed) - calls0;
    let min = *samples.iter().min().unwrap();
    let max = *samples.iter().max().unwrap();
    let first = samples[0];
    let last = samples[samples.len() - 1];
    report(&format!(
        "w739a: 200 cycles  live drift min {min} max {max} (spread {} B)  first {first} last {last}  \
         rss {} -> {} KiB (delta {} KiB)  alloc calls/cycle {}  wrapper handles/cycle {}",
        max - min,
        rss0,
        rss1,
        rss1 as i64 - rss0 as i64,
        calls / 200,
        handles / 200,
    ));

    // STRICT: every byte a document allocates comes back when it is dropped.
    assert!(
        max - min <= 32 * 1024,
        "dom live-bytes must plateau over 200 document cycles (spread {} B, samples min {min} max {max})",
        max - min
    );
    assert!(
        (last - first).abs() <= 8 * 1024,
        "dom live-bytes must return to the cycle-1 baseline (first {first} last {last})"
    );
    // Secondary: RSS envelope well under the engine-side 1.2 MB/cycle leak.
    assert!(
        rss1 <= rss0 + 32 * 1024,
        "dom RSS growth over 200 cycles must stay < 32 MiB (got {} KiB)",
        rss1 as i64 - rss0 as i64
    );
}

// ---------------------------------------------------------------------------
// 2. Same cycles through the DomHostAdapter (cdp bridge surface)
// ---------------------------------------------------------------------------

#[test]
fn w739a_adapter_bridge_cycles_plateau() {
    let _serial = serialized();
    let html = hn_like(60);
    // No-argument ops only (payload-free arms of `dispatch`): Root/Live/Prune,
    // document basics, listener counts, lifecycle + drain.
    let ops = [
        DomOp::Root,
        DomOp::Live,
        DomOp::Prune,
        DomOp::Title,
        DomOp::ReadyState,
        DomOp::Url,
        DomOp::DocumentElement,
        DomOp::Head,
        DomOp::Body,
        DomOp::ListenerCount,
        DomOp::JournalPending,
        DomOp::NeedsDrain,
        DomOp::Drain,
        DomOp::Teardown,
    ];

    // cdp keeps its per-op reply buffer in a thread-local that never shrinks:
    // model that by reusing ONE `out` buffer across all cycles.
    let mut out: Vec<u8> = Vec::new();
    let run = |html: &str, out: &mut Vec<u8>| {
        let doc = parse_html(html);
        let ad = DomHostAdapter::new(doc);
        for &op in ops.iter() {
            let st = ad.dispatch(op, &[], out);
            assert!(st.is_ok(), "adapter op {op:?} failed: {st:?}");
        }
        let nodes = ad.with_document(|d| d.arena.len());
        let drain = ad.with_script_dom(|sd| sd.needs_drain());
        let _ = (nodes, drain);
        drop(ad);
    };

    for _ in 0..10 {
        run(&html, &mut out);
    }
    let base = live();
    let rss0 = rss_kb();
    let mut samples: Vec<i64> = Vec::with_capacity(200);
    for i in 0..200 {
        run(&html, &mut out);
        samples.push(live() - base);
        if i % 50 == 49 {
            report(&format!(
                "w739a adapter cycle {:3}: live_delta {:>8} B  out_cap {} B  rss {:>7} KiB",
                i + 1,
                samples[i],
                out.capacity(),
                rss_kb()
            ));
        }
    }
    let min = *samples.iter().min().unwrap();
    let max = *samples.iter().max().unwrap();
    let rss1 = rss_kb();
    report(&format!(
        "w739a adapter: 200 cycles live drift min {min} max {max} (spread {} B) rss {} -> {} KiB \
         (delta {} KiB) shared_out_cap {} B",
        max - min,
        rss0,
        rss1,
        rss1 as i64 - rss0 as i64,
        out.capacity()
    ));
    assert!(
        max - min <= 32 * 1024,
        "adapter cycles must plateau (spread {} B, min {min} max {max})",
        max - min
    );
    assert!(
        rss1 <= rss0 + 32 * 1024,
        "adapter RSS growth over 200 cycles must stay < 32 MiB (got {} KiB)",
        rss1 as i64 - rss0 as i64
    );
}

// ---------------------------------------------------------------------------
// 3. Fully populated document (caches + interned Arc values) frees on drop
// ---------------------------------------------------------------------------

#[test]
fn w739a_populated_document_releases_everything_on_drop() {
    let _serial = serialized();
    let html = hn_like(80);
    let base = live();
    let rss0 = rss_kb();

    let mut doc = parse_html(&html);
    let _ = work(&mut doc, &html);
    // Populate every per-document cache class hard: many distinct selectors,
    // many text/attr scans, many interned long class values.
    for i in 0..400 {
        let _ = doc.query_selector_all(&format!(".class-{i}, [data-k=\"{i}\"]"));
        let _ = doc.query_selector(&format!("#row{}", i % 80));
    }
    let stats = doc.scan_cache_stats();
    let retained_live = retained(&doc);
    let live_with_doc = live() - base;
    let peak = PEAK.load(Ordering::Relaxed);
    assert!(retained_live > 0, "ledger must see the document");
    assert!(
        live_with_doc > 0 && (live_with_doc as usize) * 2 >= retained_live,
        "live ({live_with_doc} B) must be the same order as the retained ledger ({retained_live} B)"
    );
    assert!(
        stats.approx_bytes < 8 * 1024 * 1024,
        "scan cache must stay bounded, got {} B",
        stats.approx_bytes
    );

    drop(doc);
    let after = live() - base;
    let rss1 = rss_kb();
    report(&format!(
        "w739a populated: retained ledger {retained_live} B (scan cache {} B, selector entries {}), \
         live with doc {live_with_doc} B, peak {} B; after drop {after} B; rss {} -> {} KiB",
        stats.approx_bytes,
        stats.selector_cache_entries,
        peak,
        rss0,
        rss1
    ));
    // Interned `Arc<str>` values, wrapper slots, journal buffers, scan caches
    // and the arena must all be gone: nothing may survive the drop.
    assert!(
        after.abs() <= 16 * 1024,
        "dropping a fully populated document must return every byte (residual {after} B)"
    );
}

// ---------------------------------------------------------------------------
// 4. Streaming reuse of ONE document (navigation path) stays bounded
// ---------------------------------------------------------------------------

#[test]
fn w739a_streaming_reuse_is_bounded() {
    let _serial = serialized();
    let html = hn_like(100);
    let mut doc = Document::new();

    let batch = |doc: &mut Document, html: &str| {
        for _ in 0..100 {
            parse_html_into(html, doc);
            let _ = work(doc, html);
        }
    };
    batch(&mut doc, &html); // warm: establishes peak retained capacity
    let warm_live = live();
    let warm_retained = retained(&doc);
    let rss0 = rss_kb();
    batch(&mut doc, &html);
    let after_live = live();
    let after_retained = retained(&doc);
    let rss1 = rss_kb();
    report(&format!(
        "w739a reuse: retained {} -> {} B over 100 reuses (delta {} B), live delta {} B, rss {} -> {} KiB",
        warm_retained,
        after_retained,
        after_retained as i64 - warm_retained as i64,
        after_live - warm_live,
        rss0,
        rss1
    ));
    assert!(
        after_retained <= warm_retained + 256 * 1024,
        "retained capacity must not grow per reuse ({} -> {})",
        warm_retained,
        after_retained
    );
    assert!(
        (after_live - warm_live).abs() <= 256 * 1024,
        "live bytes must not grow per reuse (delta {} B)",
        after_live - warm_live
    );
}

// ---------------------------------------------------------------------------
// 5. 200 documents alive at once → drop all → back to baseline
// ---------------------------------------------------------------------------

#[test]
fn w739a_many_live_documents_drop_to_baseline() {
    let _serial = serialized();
    let html = hn_like(20);
    let base = live();
    let single = {
        let mut d = parse_html(&html);
        let _ = work(&mut d, &html);
        retained(&d)
    };

    let mut docs: Vec<Document> = Vec::with_capacity(200);
    for _ in 0..200 {
        let mut d = parse_html(&html);
        let _ = work(&mut d, &html);
        docs.push(d);
    }
    let with_docs = live() - base;
    let per_doc = with_docs as usize / 200;
    // Linear in the number of live documents (no shared/global state) …
    assert!(
        (per_doc as f64) <= (single as f64 * 1.6 + 32.0 * 1024.0),
        "per-document live bytes must be linear in the ledger ({per_doc} B/doc vs ledger {single} B)"
    );
    // … and nothing survives the drop.
    drop(docs);
    let after = live() - base;
    report(&format!(
        "w739a many: 200 live docs {} B ({per_doc} B/doc, ledger {single} B), after drop {after} B",
        with_docs
    ));
    assert!(
        after.abs() <= 32 * 1024,
        "dropping 200 documents must return every byte (residual {after} B)"
    );
}

// ---------------------------------------------------------------------------
// 6. Per-document string interner is hard-bounded (W739A fix) and a page full
//    of unique long class values still drops cleanly
// ---------------------------------------------------------------------------

#[test]
fn w739a_interner_bounded_and_unique_value_page_drops_clean() {
    let _serial = serialized();
    let base = live();

    // (a) table cap: 20 000 distinct long values cannot grow the table.
    let mut interner = dom::name_str::StrInterner::default();
    for i in 0..20_000u32 {
        let v = format!("css-js-unique-class-name-number-{i}-padding-to-make-it-long");
        let s = dom::inline_str::InlineStr::from_str_interned(&v, &mut interner);
        assert!(s.starts_with("css-js"), "value round-trips");
    }
    let entries = interner.len();
    let bytes = interner.bytes();
    report(&format!(
        "w739a interner: 20000 distinct long values -> table {} entries / {} B (caps {} / {})",
        entries,
        bytes,
        dom::name_str::INTERNER_MAX_ENTRIES,
        dom::name_str::INTERNER_MAX_BYTES
    ));
    assert_eq!(
        entries,
        dom::name_str::INTERNER_MAX_ENTRIES,
        "interner table must stop growing at the entry cap"
    );
    assert!(
        bytes <= dom::name_str::INTERNER_MAX_BYTES,
        "interner payload bytes must respect the byte cap"
    );
    // repeated values are still shared, even past the cap
    let a = dom::inline_str::InlineStr::from_str_interned("css-js-unique-class-name-number-7-padding-to-make-it-long", &mut interner);
    let b = dom::inline_str::InlineStr::from_str_interned("css-js-unique-class-name-number-7-padding-to-make-it-long", &mut interner);
    assert_eq!(a.as_str(), b.as_str());
    drop(a);
    drop(b);
    drop(interner);

    // (b) a page whose every element carries a unique long class value parses
    // and drops with nothing retained (the cap keeps the interner bounded).
    let mut html = String::with_capacity(400_000);
    html.push_str("<!doctype html><html><body>");
    for i in 0..6000u32 {
        html.push_str(&format!(
            "<div class=\"unique-class-value-{i}-long-enough\" style=\"color:#{:03x}\">row {i}</div>",
            i % 4096
        ));
    }
    html.push_str("</body></html>");
    let before = live();
    let doc = parse_html(&html);
    let retained_live = retained(&doc);
    let nodes = doc.arena.len();
    let with_doc = live() - before;
    drop(doc);
    // `before` is taken with the fixture String already alive, so this measures
    // the document only (the fixture capacity must not count as a residual).
    let after = live() - before;
    report(&format!(
        "w739a unique-class page: {} nodes, ledger {} B, live {} B, after drop {} B (fixture baseline)",
        nodes, retained_live, with_doc, after
    ));
    assert!(nodes > 6000, "page parsed ({nodes} nodes)");
    assert!(
        after.abs() <= 32 * 1024,
        "unique-class page must drop clean (residual {after} B)"
    );
    // part (a) + (b) + the fixture together leave nothing behind (measured
    // against the very start of the test, after dropping the fixture String).
    drop(html);
    let total = live() - base;
    report(&format!("w739a interner+page total residual vs test start: {total} B"));
    assert!(
        total.abs() <= 64 * 1024,
        "interner + unique-class page must leave no process residual (got {total} B)"
    );
}
