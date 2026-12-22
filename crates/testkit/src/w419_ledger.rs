//! KYVELIX-W419A — per-tab memory ledger + duplicate-representation profiling.
//!
//! Scope: crates/testkit only (read-only consumers of dom/css/jsrt/cdp; the
//! engine is driven over CDP via `testkit::harness`). Quantifies, for a
//! scraped HN-size page and a 1 MB page under the scraping default
//! (`KYVELIX_EXTRACTION_MODE=1`, QuickJS selector default):
//!
//! * native Rust DOM bytes (SoA hot columns + archetype payloads + Strings +
//!   side tables) computed structurally from `dom::parse_html` of the same
//!   fixture the engine parses in `cdp::dispatch`;
//! * JS DOM/prelude side (QuickJS `malloc_size` via `[MEMDBG]`, JS DOM
//!   wrapper/string ledger via a read-only `Runtime.evaluate` probe);
//! * CSS structures lazy vs eager vs materialized (`css::StyleSheet`);
//! * network buffers (`resp_bodies` from `[MEMDBG]` + wire bytes served);
//! * post-close retention (RSS after close, cycle-2 growth = leak check);
//! * duplicate representation (Rust DOM strings vs JS DOM strings, CSS rules
//!   retained, network bodies retained).
//!
//! No engine types leak into this module: everything crossing into the engine
//! is CDP JSON or `/proc` reads.

use std::collections::{HashMap, HashSet};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::harness::{read_rss_sample, CdpClient, EngineProcess};

// ===========================================================================
// 1. Native Rust DOM ledger (structural walk of the public SoA contract)
// ===========================================================================

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DomLedger {
    pub input_bytes: usize,
    pub slots: usize,
    pub live_nodes: usize,
    pub elements: usize,
    pub texts: usize,
    pub comments: usize,
    pub doctypes: usize,
    pub fragments: usize,
    pub pis: usize,
    pub attrs: usize,
    pub hot_columns_bytes: usize,
    pub children_spill_bytes: usize,
    pub payload_struct_bytes: usize,
    pub attr_spill_bytes: usize,
    pub tag_bytes: usize,
    pub attr_name_bytes: usize,
    pub attr_value_bytes: usize,
    pub text_bytes: usize,
    pub comment_bytes: usize,
    pub ns_bytes: usize,
    pub other_string_bytes: usize,
    pub strings_total_bytes: usize,
    pub side_tables_bytes: usize,
    pub total_bytes: usize,
    pub tag_unique_bytes: usize,
    pub tag_dup_bytes: usize,
    pub attr_name_unique_bytes: usize,
    pub attr_name_dup_bytes: usize,
    pub attr_value_unique_bytes: usize,
    pub attr_value_dup_bytes: usize,
    pub text_unique_bytes: usize,
    pub text_dup_bytes: usize,
    pub id_index_entries: usize,
}

fn cap_bytes<T>(v: &Vec<T>) -> usize {
    v.capacity() * std::mem::size_of::<T>()
}

/// Compute the retained-byte ledger of a parsed `dom::Document`.
pub fn dom_ledger(doc: &dom::Document, input_bytes: usize) -> DomLedger {
    let a = &doc.arena;
    let mut l = DomLedger {
        input_bytes,
        slots: a.node_type_array.len(),
        live_nodes: a.live_count(),
        ..Default::default()
    };

    // Hot structural columns (capacity-based: retained, not just used).
    let mut hot = 0usize;
    hot += cap_bytes(&a.node_type_array);
    hot += cap_bytes(&a.parent_index_array);
    hot += cap_bytes(&a.children_array);
    hot += cap_bytes(&a.prev_sibling_array);
    hot += cap_bytes(&a.next_sibling_array);
    hot += cap_bytes(&a.flags_array);
    hot += cap_bytes(&a.style_version_array);
    hot += cap_bytes(&a.archetype_slot_array);
    hot += cap_bytes(&a.child_index_array);
    hot += cap_bytes(&a.element_index_array);
    hot += cap_bytes(&a.element_count_array);
    l.hot_columns_bytes = hot;

    // Spilled children SmallVec buffers (inline slot is inside the column).
    for c in a.children_array.iter() {
        if c.spilled() {
            l.children_spill_bytes += c.capacity() * std::mem::size_of::<dom::node::NodeId>();
        }
    }

    // Archetype payload columns.
    let payloads: [&Vec<dom::Node>; 6] = [
        &a.element_array,
        &a.text_content_array,
        &a.comment_array,
        &a.doctype_array,
        &a.fragment_array,
        &a.pi_array,
    ];
    for v in payloads {
        l.payload_struct_bytes += cap_bytes(v);
    }

    // Per-payload string / attr accounting (retained payload entries, which
    // includes freed-but-not-reused dense slots until reused).
    let mut uniq_tags: HashSet<&str> = HashSet::new();
    let mut uniq_an: HashSet<&str> = HashSet::new();
    let mut uniq_av: HashSet<&str> = HashSet::new();
    let mut uniq_tx: HashSet<&str> = HashSet::new();

    for v in payloads {
        for n in v.iter() {
            match &n.data {
                dom::NodeData::Element(e) => {
                    l.elements += 1;
                    l.tag_bytes += e.tag_name.capacity();
                    // W447A: InlineStr <=16 B lives inside the payload struct
                    // (already in payload_struct_bytes) and reports heap
                    // capacity 0; only heap-backed strings participate in the
                    // heap unique/dup accounting so unique <= total holds.
                    if e.tag_name.capacity() > 0 {
                        uniq_tags.insert(e.tag_name.as_str());
                    }
                    if let Some(ns) = &e.namespace {
                        l.ns_bytes += ns.capacity();
                    }
                    if e.attrs.spilled() {
                        l.attr_spill_bytes +=
                            e.attrs.capacity() * std::mem::size_of::<dom::arena::Attr>();
                    }
                    for at in e.attrs.iter() {
                        l.attrs += 1;
                        l.attr_name_bytes += at.name.capacity();
                        l.attr_value_bytes += at.value.capacity();
                        if at.name.capacity() > 0 {
                            uniq_an.insert(at.name.as_str());
                        }
                        if at.value.capacity() > 0 {
                            uniq_av.insert(at.value.as_str());
                        }
                    }
                }
                dom::NodeData::Text(s) => {
                    l.texts += 1;
                    l.text_bytes += s.capacity();
                    // W471A: text payloads are `InlineStr` (inline <=12 B
                    // stored inside the payload struct, heap capacity 0);
                    // only heap-backed text participates in unique/dup.
                    if s.capacity() > 0 {
                        uniq_tx.insert(s.as_str());
                    }
                }
                dom::NodeData::Comment(s) => {
                    l.comments += 1;
                    l.comment_bytes += s.capacity();
                }
                dom::NodeData::Doctype { name, public_id, system_id } => {
                    l.doctypes += 1;
                    l.other_string_bytes +=
                        name.capacity() + public_id.capacity() + system_id.capacity();
                }
                dom::NodeData::DocumentFragment => {
                    l.fragments += 1;
                }
                dom::NodeData::ProcessingInstruction { target, data } => {
                    l.pis += 1;
                    l.other_string_bytes += target.capacity() + data.capacity();
                }
            }
        }
    }
    l.tag_unique_bytes = uniq_tags.iter().map(|s| s.len()).sum();
    l.attr_name_unique_bytes = uniq_an.iter().map(|s| s.len()).sum();
    l.attr_value_unique_bytes = uniq_av.iter().map(|s| s.len()).sum();
    l.text_unique_bytes = uniq_tx.iter().map(|s| s.len()).sum();
    l.tag_dup_bytes = l.tag_bytes.saturating_sub(l.tag_unique_bytes);
    l.attr_name_dup_bytes = l.attr_name_bytes.saturating_sub(l.attr_name_unique_bytes);
    l.attr_value_dup_bytes = l.attr_value_bytes.saturating_sub(l.attr_value_unique_bytes);
    l.text_dup_bytes = l.text_bytes.saturating_sub(l.text_unique_bytes);

    l.strings_total_bytes = l.tag_bytes
        + l.attr_name_bytes
        + l.attr_value_bytes
        + l.text_bytes
        + l.comment_bytes
        + l.ns_bytes
        + l.other_string_bytes;

    // Side tables: id index (entries + hash control approx), document
    // children, template map, title.
    let mut side = 0usize;
    l.id_index_entries = doc.element_by_id.len();
    // KYVELIX-W434A: dom::document::ElementIdIndex is now a byte-arena
    // open-addressing map with PRIVATE fields (W43xA dom refactor); the old
    // IndexMap-style `.capacity()`/`.iter()` API is gone, so estimate from the
    // public `len()` only: entries vector (IdEntry = offset/len/hash u32 +
    // NodeId), a power-of-two bucket array (~1.43x load, u32 slots), and the
    // id byte arena (~16 B average id). The W419A ledger is an approximation.
    let idn = l.id_index_entries;
    let entry_sz = 3 * std::mem::size_of::<u32>() + std::mem::size_of::<dom::node::NodeId>();
    let bucket_slots = (idn.saturating_mul(10) / 7 + 8).next_power_of_two().max(64);
    side += idn * entry_sz; // entries vec
    side += bucket_slots * std::mem::size_of::<u32>(); // open-addressed buckets
    side += idn * 16; // id byte arena (approx)
    side += doc.document_children.capacity() * std::mem::size_of::<dom::node::NodeId>();
    side += doc.template_contents.capacity()
        * std::mem::size_of::<(dom::node::NodeId, dom::node::NodeId)>()
        * 2;
    side += doc.title.capacity();
    if let Some(u) = &doc.url {
        side += u.as_str().len();
    }
    l.side_tables_bytes = side;

    l.total_bytes = l.hot_columns_bytes
        + l.children_spill_bytes
        + l.payload_struct_bytes
        + l.attr_spill_bytes
        + l.strings_total_bytes
        + l.side_tables_bytes;
    l
}

/// Parse `html` with the engine's own parser and return its DOM ledger.
pub fn dom_ledger_for_html(html: &str) -> DomLedger {
    let doc = dom::parse_html(html);
    dom_ledger(&doc, html.len())
}

// ===========================================================================
// 2. CSS ledger (eager / lazy shell / materialized)
// ===========================================================================

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CssLedger {
    pub input_bytes: usize,
    pub state: String,
    pub rule_count: usize,
    pub selector_count: usize,
    pub decl_count: usize,
    pub struct_bytes: usize,
    pub string_bytes: usize,
    pub source_bytes: usize,
    pub total_bytes: usize,
    pub is_deferred: bool,
    pub is_materialized: bool,
    pub deferred_source_len: Option<usize>,
    pub diag_deferred_shells: u64,
    pub diag_sheets_materialized: u64,
    pub diag_eager_parses: u64,
}

fn sel_strings(sel: &css::Selector, sbytes: &mut usize, st: &mut usize) {
    *st += cap_bytes(&sel.parts);
    for (_, c) in sel.parts.iter() {
        compound_strings(c, sbytes, st);
    }
}

fn compound_strings(c: &css::Compound, sbytes: &mut usize, st: &mut usize) {
    if let Some(t) = &c.tag {
        *sbytes += t.capacity();
    }
    if let Some(i) = &c.id {
        *sbytes += i.capacity();
    }
    if let Some(pe) = &c.pseudo_element {
        *sbytes += pe.capacity();
    }
    *st += cap_bytes(&c.classes);
    for cl in c.classes.iter() {
        *sbytes += cl.capacity();
    }
    *st += cap_bytes(&c.attrs);
    for a in c.attrs.iter() {
        *sbytes += a.name.capacity() + a.value.capacity();
    }
    *st += cap_bytes(&c.pseudos);
    for p in c.pseudos.iter() {
        pseudo_strings(p, sbytes, st);
    }
}

fn pseudo_strings(p: &css::Pseudo, sbytes: &mut usize, st: &mut usize) {
    match p {
        css::Pseudo::Is(v) | css::Pseudo::Where(v) | css::Pseudo::Not(v) => {
            *st += cap_bytes(v);
            for s in v.iter() {
                sel_strings(s, sbytes, st);
            }
        }
        css::Pseudo::Has(v) => {
            *st += cap_bytes(v);
            for s in v.iter() {
                sel_strings(s, sbytes, st);
            }
        }
        css::Pseudo::Dynamic(s) => {
            *sbytes += s.capacity();
        }
        _ => {}
    }
}

/// Full structural CSS measurement, including Vec capacities via a closure
/// that supplies the rule-slice capacity (public `rules` field for eager /
/// `ensure_materialized`, or the private cache after `rules()`).
pub fn measure_css_full(
    sheet: &css::StyleSheet,
    rules: &[css::StyleRule],
    rules_cap: usize,
    input_bytes: usize,
    state: &str,
) -> CssLedger {
    let mut l = CssLedger {
        input_bytes,
        state: state.to_string(),
        is_deferred: sheet.is_deferred(),
        is_materialized: sheet.is_materialized(),
        deferred_source_len: sheet.deferred_source_len(),
        ..Default::default()
    };
    let mut st = std::mem::size_of::<css::StyleSheet>();
    st += rules_cap * std::mem::size_of::<css::StyleRule>();
    let mut sbytes = 0usize;
    let mut sel_n = 0usize;
    let mut decl_n = 0usize;
    for r in rules {
        st += r.selectors.capacity() * std::mem::size_of::<css::Selector>();
        st += r.declarations.capacity() * std::mem::size_of::<css::Declaration>();
        sel_n += r.selectors.len();
        decl_n += r.declarations.len();
        for s in r.selectors.iter() {
            sel_strings(s, &mut sbytes, &mut st);
        }
        for d in r.declarations.iter() {
            sbytes += d.property.capacity() + d.value.capacity();
        }
    }
    l.rule_count = rules.len();
    l.selector_count = sel_n;
    l.decl_count = decl_n;
    l.struct_bytes = st;
    l.string_bytes = sbytes;
    l.source_bytes = l.deferred_source_len.unwrap_or(0);
    l.total_bytes = l.struct_bytes + l.string_bytes + l.source_bytes;
    l
}

/// Parse `css_text` in Eager, Lazy (shell), and Lazy→materialized states and
/// return the three ledgers.
pub fn css_ledger_for_text(css_text: &str) -> Vec<CssLedger> {
    let mut out = Vec::new();

    // Eager.
    let eager = css::StyleSheet::parse_with_mode(css_text, css::StyleMode::Eager)
        .expect("css parse cannot fail");
    let e = measure_css_full(
        &eager,
        &eager.rules,
        eager.rules.capacity(),
        css_text.len(),
        "eager",
    );
    let diag = css::scrape::css_diagnostics();
    out.push(CssLedger {
        diag_eager_parses: diag.eager_sheet_parses,
        diag_deferred_shells: diag.deferred_sheets_created,
        diag_sheets_materialized: diag.sheets_materialized,
        ..e
    });

    // Lazy shell (unmaterialized).
    let lazy = css::StyleSheet::parse_with_mode(css_text, css::StyleMode::Lazy)
        .expect("css parse cannot fail");
    let probe_peek = lazy.rules_if_materialized().len();
    let l_sh = measure_css_full(
        &lazy,
        lazy.rules_if_materialized(),
        0,
        css_text.len(),
        "lazy-shell",
    );
    let diag = css::scrape::css_diagnostics();
    out.push(CssLedger {
        diag_eager_parses: diag.eager_sheet_parses,
        diag_deferred_shells: diag.deferred_sheets_created,
        diag_sheets_materialized: diag.sheets_materialized,
        ..l_sh
    });
    let _ = probe_peek;

    // Lazy → materialized via rules() (private OnceLock cache; source freed).
    let rules = lazy.rules();
    let l_rm = measure_css_full(&lazy, rules, rules.len(), css_text.len(), "lazy-materialized");
    let diag = css::scrape::css_diagnostics();
    out.push(CssLedger {
        diag_eager_parses: diag.eager_sheet_parses,
        diag_deferred_shells: diag.deferred_sheets_created,
        diag_sheets_materialized: diag.sheets_materialized,
        ..l_rm
    });

    // Lazy shell built via parse_deferred(owned) — the cdp path for <style>.
    let owned = css::StyleSheet::parse_deferred(css_text.to_string(), 0);
    let l_own = measure_css_full(
        &owned,
        owned.rules_if_materialized(),
        0,
        css_text.len(),
        "lazy-shell-owned",
    );
    out.push(l_own);

    out
}

// ===========================================================================
// 3. [MEMDBG] log parsing (engine stderr tee via WPT_ENGINE_LOG)
// ===========================================================================

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MemdbgWorld {
    pub target: String,
    pub heap_before_kb: u64,
    pub rss_before_kb: u64,
    pub heap_after_kb: u64,
    pub rss_after_kb: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MemdbgCommit {
    pub url: String,
    pub js_heap_kb: u64,
    pub rss_kb: u64,
    pub shim_cache_kb: u64,
    pub shim_cache_n: u64,
    pub resp_bodies_kb: u64,
    pub resp_bodies_n: u64,
    pub har: u64,
    pub idle_conns: u64,
    pub jobs_n: u64,
    pub jobs_kb: u64,
    pub frames: u64,
    pub handles: u64,
    pub docs: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MemdbgLog {
    pub worlds: Vec<MemdbgWorld>,
    pub commits: Vec<MemdbgCommit>,
}

fn kv_u64(rest: &str, key: &str) -> u64 {
    // Matches `key=NNN` or `key=NNNKB` / `key=NNN/N`.
    let pat = format!("{}=", key);
    let Some(pos) = rest.find(&pat) else { return 0 };
    let tail = &rest[pos + pat.len()..];
    let num: String = tail.chars().take_while(|c| c.is_ascii_digit()).collect();
    num.parse::<u64>().unwrap_or(0)
}

fn kv_pair(rest: &str, key: &str) -> (u64, u64) {
    // `key=AAA/BBB` or `key=AAAKB/BBB` (the KB suffix sits between the first
    // number and the `/count`).
    let pat = format!("{}=", key);
    let Some(pos) = rest.find(&pat) else { return (0, 0) };
    let tail = &rest[pos + pat.len()..];
    let num: String = tail.chars().take_while(|c| c.is_ascii_digit()).collect();
    let a = num.parse::<u64>().unwrap_or(0);
    let after = &tail[num.len()..];
    let after = after.strip_prefix("KB").unwrap_or(after);
    let b = after
        .strip_prefix('/')
        .map(|t| {
            t.chars()
                .take_while(|c| c.is_ascii_digit())
                .collect::<String>()
        })
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0);
    (a, b)
}

/// Parse all `[MEMDBG]` lines from an engine stderr log.
pub fn parse_memdbg_log(text: &str) -> MemdbgLog {
    let mut out = MemdbgLog::default();
    for line in text.lines() {
        let Some(idx) = line.find("[MEMDBG]") else { continue };
        let l = &line[idx..];
        if l.starts_with("[MEMDBG] world-settle") {
            let target = l
                .split_whitespace()
                .find_map(|t| t.strip_prefix("target="))
                .unwrap_or("")
                .to_string();
            // The engine emits two lines per target (before / after); merge
            // them into one record keyed by target id.
            let w = match out.worlds.iter_mut().find(|w| w.target == target) {
                Some(w) => w,
                None => {
                    out.worlds.push(MemdbgWorld {
                        target: target.clone(),
                        ..Default::default()
                    });
                    out.worlds.last_mut().unwrap()
                }
            };
            if l.contains("heap_before=") {
                w.heap_before_kb = kv_u64(l, "heap_before");
                w.rss_before_kb = kv_u64(l, "rss_before");
            }
            if l.contains("heap_after=") {
                w.heap_after_kb = kv_u64(l, "heap_after");
                w.rss_after_kb = kv_u64(l, "rss_after");
            }
        } else if l.starts_with("[MEMDBG] commit-end") {
            let url = l
                .split_whitespace()
                .find_map(|t| t.strip_prefix("url="))
                .unwrap_or("")
                .to_string();
            let (rb_kb, rb_n) = kv_pair(l, "resp_bodies");
            let (sh_kb, sh_n) = kv_pair(l, "shim_cache");
            let (jobs_n, jobs_kb) = kv_pair(l, "jobs");
            out.commits.push(MemdbgCommit {
                url,
                js_heap_kb: kv_u64(l, "js_heap"),
                rss_kb: kv_u64(l, "rss"),
                shim_cache_kb: sh_kb,
                shim_cache_n: sh_n,
                resp_bodies_kb: rb_kb,
                resp_bodies_n: rb_n,
                har: kv_u64(l, "har"),
                idle_conns: kv_u64(l, "idle_conns"),
                jobs_n,
                jobs_kb,
                frames: kv_u64(l, "frames"),
                handles: kv_u64(l, "handles"),
                docs: kv_u64(l, "docs"),
            });
        }
    }
    out
}

// ===========================================================================
// 4. JS DOM probe (read-only Runtime.evaluate expression)
// ===========================================================================

/// Read-only JS probe of the shim DOM. Never calls getComputedStyle / the
/// styleSheets getter (which would escalate the lazy-CSS gate); walks raw
/// `_kyKids` / `_text` / `_attrs` slots and reports lengths only.
pub const JS_DOM_PROBE: &str = r#"(() => {
  try {
    const d = document;
    let nodes = 0, els = 0, texts = 0, comments = 0, doctypes = 0, attrs = 0;
    let textUnits = 0, attrNameUnits = 0, attrValUnits = 0, commentUnits = 0, localNameUnits = 0;
    let lazySheets = 0, matSheets = 0, sheetRuleCount = 0, sheetCssTextUnits = 0;
    let styleEls = 0, linkSheetEls = 0;
    let styleSheetDeclared = 0;
    const uniqN = Object.create(null);
    const uniqV = Object.create(null);
    const stack = [d];
    while (stack.length) {
      const n = stack.pop();
      if (!n || typeof n !== 'object') continue;
      nodes++;
      if (n.nodeType === 1) {
        els++;
        const ln = n.localName;
        if (typeof ln === 'string') localNameUnits += ln.length;
        const a = n._attrs;
        if (a) {
          const ks = Object.keys(a);
          for (let i = 0; i < ks.length; i++) {
            const k = ks[i];
            const v = String(a[k]);
            attrs++;
            attrNameUnits += k.length;
            attrValUnits += v.length;
            uniqN[k] = 1;
            uniqV[v] = 1;
          }
        }
        if (ln === 'style') {
          styleEls++; styleSheetDeclared++;
          const s = n._kySheet;
          if (s) {
            if (s._kyLazyCss === true) lazySheets++; else matSheets++;
            if (typeof s._cssText === 'string') sheetCssTextUnits += s._cssText.length;
            if (s._rules) sheetRuleCount += s._rules.length;
          }
        } else if (ln === 'link') {
          const rel = String((a && a.rel) || '').toLowerCase();
          if (rel.split(/\s+/).indexOf('stylesheet') >= 0) {
            linkSheetEls++; styleSheetDeclared++;
            const s = n._kySheet;
            if (s) {
              if (s._kyLazyCss === true) lazySheets++; else matSheets++;
              if (typeof s._cssText === 'string') sheetCssTextUnits += s._cssText.length;
              if (s._rules) sheetRuleCount += s._rules.length;
            }
          }
        }
      } else if (n.nodeType === 3 || n.nodeType === 4) {
        texts++;
        const t = n._text;
        if (typeof t === 'string') textUnits += t.length;
      } else if (n.nodeType === 8) {
        comments++;
        const c = n._text;
        if (typeof c === 'string') commentUnits += c.length;
      } else if (n.nodeType === 10) {
        doctypes++;
      }
      const kids = n._kyKids !== undefined ? n._kyKids : n.childNodes;
      if (kids && typeof kids.length === 'number') {
        for (let j = kids.length - 1; j >= 0; j--) stack.push(kids[j]);
      }
    }
    return JSON.stringify({
      nodes, elements: els, texts, comments, doctypes, attrs,
      textUnits, attrNameUnits, attrValUnits, commentUnits, localNameUnits,
      lazySheets, matSheets, sheetRuleCount, sheetCssTextUnits,
      styleEls, linkSheetEls, styleSheetDeclared,
      uniqAttrNames: Object.keys(uniqN).length,
      uniqAttrValues: Object.keys(uniqV).length
    });
  } catch (e) {
    return JSON.stringify({ error: String(e) });
  }
})()"#;

// ===========================================================================
// 5. Mini loopback fixture server with precompressed (.gz) support
// ===========================================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReqLog {
    pub path: String,
    pub wire_bytes: u64,
    pub raw_bytes: u64,
    pub encoding: String,
}

pub struct MiniServer {
    pub port: u16,
    log: Arc<Mutex<Vec<ReqLog>>>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

fn content_type(path: &str) -> &'static str {
    match path.rsplit('.').next().unwrap_or("") {
        "html" | "htm" => "text/html; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "svg" => "image/svg+xml",
        "gif" => "image/gif",
        "js" => "application/javascript",
        "png" => "image/png",
        _ => "application/octet-stream",
    }
}

impl MiniServer {
    pub fn start(dir: &Path) -> std::io::Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", 0))?;
        listener.set_nonblocking(true)?;
        let port = listener.local_addr()?.port();
        let log: Arc<Mutex<Vec<ReqLog>>> = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let root = dir.to_path_buf();
        let log_t = Arc::clone(&log);
        let stop_t = Arc::clone(&stop);
        let handle = std::thread::spawn(move || {
            while !stop_t.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = handle_conn(stream, &root, &log_t);
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    Err(_) => break,
                }
            }
        });
        Ok(Self {
            port,
            log,
            stop,
            handle: Some(handle),
        })
    }

    pub fn url(&self, suffix: &str) -> String {
        format!("http://127.0.0.1:{}/{}", self.port, suffix)
    }

    pub fn reset(&self) {
        if let Ok(mut l) = self.log.lock() {
            l.clear();
        }
    }

    pub fn snapshot(&self) -> Vec<ReqLog> {
        self.log.lock().map(|l| l.clone()).unwrap_or_default()
    }
}

impl Drop for MiniServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn handle_conn(
    mut stream: TcpStream,
    root: &Path,
    log: &Arc<Mutex<Vec<ReqLog>>>,
) -> std::io::Result<()> {
    use std::io::{Read, Write};
    let _ = stream.set_read_timeout(Some(Duration::from_millis(1000)));
    let mut buf = [0u8; 4096];
    let mut req = Vec::new();
    loop {
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                req.extend_from_slice(&buf[..n]);
                if req.windows(4).any(|w| w == b"\r\n\r\n") || req.len() > 8192 {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    let text = String::from_utf8_lossy(&req);
    let mut lines = text.lines();
    let target = lines
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .unwrap_or("/");
    let accept_gzip = lines.any(|l| {
        l.to_ascii_lowercase().starts_with("accept-encoding:")
            && l.to_ascii_lowercase().contains("gzip")
    });
    let path_only = target.split('#').next().unwrap_or(target);
    let path_only = path_only.split('?').next().unwrap_or(path_only);
    let rel = path_only.trim_start_matches('/');
    let rel = if rel.is_empty() { "index.html" } else { rel };
    let mut full = root.to_path_buf();
    for comp in rel.split('/') {
        if comp == ".." || comp.is_empty() || comp == "." {
            continue;
        }
        full.push(comp);
    }
    let raw = std::fs::read(&full).ok().filter(|_| full.starts_with(root));
    let gz_path = {
        let mut p = full.clone().into_os_string();
        p.push(".gz");
        PathBuf::from(p)
    };
    let gz = if accept_gzip {
        std::fs::read(&gz_path).ok()
    } else {
        None
    };
    let (status, body, encoding, raw_len) = match (raw, gz) {
        (Some(r), Some(g)) => (
            "200 OK",
            g,
            "gzip",
            r.len(),
        ),
        (Some(r), None) => {
            let n = r.len();
            ("200 OK", r, "identity", n)
        }
        _ => (
            "404 Not Found",
            b"not found".to_vec(),
            "identity",
            9,
        ),
    };
    if let Ok(mut l) = log.lock() {
        l.push(ReqLog {
            path: path_only.to_string(),
            wire_bytes: body.len() as u64,
            raw_bytes: raw_len as u64,
            encoding: encoding.to_string(),
        });
    }
    let ct = content_type(path_only);
    let mut head = format!(
        "HTTP/1.1 {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n",
        status,
        ct,
        body.len()
    );
    if encoding != "identity" {
        head.push_str("Content-Encoding: gzip\r\nVary: Accept-Encoding\r\n");
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes())?;
    stream.write_all(&body)?;
    let _ = stream.flush();
    Ok(())
}

// ===========================================================================
// 6. Engine driver (fresh process per case)
// ===========================================================================

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct EngineCase {
    pub fixture: String,
    pub tabs: usize,
    pub nav_ms_total: f64,
    pub boot_rss_kb: u64,
    pub after_rss_kb: u64,
    pub after_pss_kb: u64,
    pub after_hwm_kb: u64,
    pub post_close_rss_kb: u64,
    pub cycle2_post_close_rss_kb: u64,
    pub world_settle_heap_after_kb: u64,
    pub world_settle_heap_before_kb: u64,
    pub world_settle_rss_after_kb: u64,
    pub memdbg: MemdbgLog,
    pub probe: Value,
    pub dom_counters: Value,
    pub requests: Vec<ReqLog>,
    pub log_path: String,
}

fn smaps_field_kb(pid: u32, field: &str) -> Option<u64> {
    let txt = std::fs::read_to_string(format!("/proc/{}/smaps_rollup", pid)).ok()?;
    for l in txt.lines() {
        if let Some(rest) = l.strip_prefix(field) {
            let n = rest.trim().trim_end_matches("kB").trim().parse::<u64>().ok()?;
            return Some(n);
        }
    }
    None
}

fn free_port(start: u16) -> u16 {
    for p in start..start + 200 {
        if TcpListener::bind(("127.0.0.1", p)).is_ok() {
            return p;
        }
    }
    start
}

pub struct EngineRunCfg {
    pub binary: String,
    pub fixtures_root: PathBuf,
    pub fixture: String, // "blank" | "hn" | "big"
    pub tabs: usize,
    pub cycles: usize,
    pub nav_timeout: Duration,
    pub cdp_port: u16,
    pub log_dir: PathBuf,
    pub run_tag: String,
}

pub async fn run_engine_case(cfg: &EngineRunCfg) -> anyhow::Result<EngineCase> {
    let dir = cfg.fixtures_root.join(&cfg.fixture);
    let server = MiniServer::start(&dir)?;
    let url = server.url("index.html");
    let cdp_port = free_port(cfg.cdp_port);
    let log_path = cfg.log_dir.join(format!("w419a-{}.log", cfg.run_tag));
    let _ = std::fs::remove_file(&log_path);
    let log_s = log_path.to_string_lossy().to_string();
    // `EngineProcess`'s stderr-tee thread reads WPT_ENGINE_LOG from THIS
    // process's environment (a child-only var would be invisible to it).
    std::env::set_var("WPT_ENGINE_LOG", &log_s);
    let envs: Vec<(&str, &str)> = vec![
        ("KYVELIX_EXTRACTION_MODE", "1"),
        ("KYVELIX_MEM_DEBUG", "1"),
    ];
    let unset: Vec<&str> = vec![
        "KYVELIX_EXTRACTION_JSC",
        "KYVELIX_SCRAPE_LAZY_CSS",
        "KYVELIX_SCRAPE_STUB_GEOMETRY",
        "KYVELIX_JS_BACKEND",
    ];
    let mut proc: EngineProcess =
        EngineProcess::spawn_with_env(&cfg.binary, cdp_port, &[], &envs, &unset)?;
    let pid = proc.pid;
    let ws_url = proc.ws_url.clone();
    let mut out = EngineCase {
        fixture: cfg.fixture.clone(),
        tabs: cfg.tabs,
        log_path: log_s.clone(),
        ..Default::default()
    };
    out.boot_rss_kb = read_rss_sample(pid).map(|s| s.rss_kb).unwrap_or(0);

    let res: anyhow::Result<()> = async {
        let mut cdp = CdpClient::connect(&ws_url).await?;
        for m in ["Runtime.enable", "Page.enable"] {
            cdp.call(m, json!({}), None).await?;
        }
        #[allow(unused_assignments)]
        let mut sessions: Vec<(String, String)> = Vec::new();
        let mut nav_total = 0.0f64;
        for _cycle in 0..cfg.cycles {
            server.reset();
            let mut cycle_sessions: Vec<(String, String)> = Vec::new();
            for _ in 0..cfg.tabs {
                let target: String = cdp
                    .call("Target.createTarget", json!({ "url": "about:blank" }), None)
                    .await?
                    .get("targetId")
                    .and_then(|t| t.as_str())
                    .unwrap_or("")
                    .to_string();
                let session: String = cdp
                    .call(
                        "Target.attachToTarget",
                        json!({ "targetId": target, "flatten": true }),
                        None,
                    )
                    .await?
                    .get("sessionId")
                    .and_then(|s| s.as_str())
                    .unwrap_or("")
                    .to_string();
                cdp.call("Runtime.enable", json!({}), Some(&session)).await?;
                cdp.call("Page.enable", json!({}), Some(&session)).await?;
                let t0 = std::time::Instant::now();
                let nav = cdp
                    .call_collecting_events_split(
                        "Page.navigate",
                        json!({ "url": url.clone() }),
                        Some(&session),
                        cfg.nav_timeout,
                        Duration::from_millis(350),
                        &["Page.loadEventFired"],
                    )
                    .await?;
                if let Some(err) = nav.response.get("errorText") {
                    anyhow::bail!("Page.navigate error: {}", err);
                }
                nav_total += t0.elapsed().as_secs_f64() * 1000.0;
                cycle_sessions.push((target, session));
                tokio::time::sleep(Duration::from_millis(60)).await;
            }
            if _cycle == 0 {
                sessions = cycle_sessions.clone();
                tokio::time::sleep(Duration::from_millis(250)).await;
                // Probe the first tab while it is live.
                if let Some((_, sess)) = sessions.first() {
                    let ev = cdp
                        .call(
                            "Runtime.evaluate",
                            json!({ "expression": JS_DOM_PROBE, "returnByValue": true }),
                            Some(sess),
                        )
                        .await?;
                    let raw = ev
                        .get("result")
                        .and_then(|r| r.get("value"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("{}");
                    out.probe = serde_json::from_str::<Value>(raw).unwrap_or_else(|_| json!({"raw": raw}));
                    let dc = cdp
                        .call("Memory.getDOMCounters", json!({}), Some(sess))
                        .await?;
                    out.dom_counters = dc;
                }
                let rs = read_rss_sample(pid).unwrap_or_default();
                out.after_rss_kb = rs.rss_kb;
                out.after_hwm_kb = rs.hwm_kb;
                out.after_pss_kb = smaps_field_kb(pid, "Pss:").unwrap_or(0);
                out.requests = server.snapshot();
            }
            // Close every tab of this cycle.
            for (target, _) in cycle_sessions.iter() {
                let _ = cdp
                    .call("Target.closeTarget", json!({ "targetId": target }), None)
                    .await;
            }
            tokio::time::sleep(Duration::from_millis(450)).await;
            let rs = read_rss_sample(pid).unwrap_or_default();
            if _cycle == 0 {
                out.post_close_rss_kb = rs.rss_kb;
            } else {
                out.cycle2_post_close_rss_kb = rs.rss_kb;
            }
        }
        out.nav_ms_total = nav_total;
        Ok(())
    }
    .await;

    // Give the log a moment, then kill.
    tokio::time::sleep(Duration::from_millis(120)).await;
    proc.kill();
    drop(server);
    res?;

    if let Ok(text) = std::fs::read_to_string(&log_path) {
        out.memdbg = parse_memdbg_log(&text);
        if let Some(w) = out.memdbg.worlds.first() {
            out.world_settle_heap_after_kb = w.heap_after_kb;
            out.world_settle_heap_before_kb = w.heap_before_kb;
            out.world_settle_rss_after_kb = w.rss_after_kb;
        }
    }
    Ok(out)
}

// ===========================================================================
// 7. Duplicate-representation summary helpers + tests
// ===========================================================================

/// Cross-language duplicate summary: Rust DOM string bytes vs JS DOM string
/// units (UTF-16 code units) and counts.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DuplicateSummary {
    pub rust_text_bytes: usize,
    pub js_text_units: u64,
    pub rust_attr_name_bytes: usize,
    pub js_attr_name_units: u64,
    pub rust_attr_value_bytes: usize,
    pub js_attr_value_units: u64,
    pub rust_nodes: usize,
    pub js_nodes: u64,
    pub rust_elements: usize,
    pub js_elements: u64,
    pub rust_attrs: usize,
    pub js_attrs: u64,
    pub js_lazy_sheets: u64,
    pub js_css_text_units: u64,
    pub js_sheet_rules: u64,
}

pub fn summarize_duplicates(d: &DomLedger, probe: &Value) -> DuplicateSummary {
    let g = |k: &str| probe.get(k).and_then(|v| v.as_u64()).unwrap_or(0);
    DuplicateSummary {
        rust_text_bytes: d.text_bytes,
        js_text_units: g("textUnits"),
        rust_attr_name_bytes: d.attr_name_bytes,
        js_attr_name_units: g("attrNameUnits"),
        rust_attr_value_bytes: d.attr_value_bytes,
        js_attr_value_units: g("attrValUnits"),
        rust_nodes: d.live_nodes,
        js_nodes: g("nodes"),
        rust_elements: d.elements,
        js_elements: g("elements"),
        rust_attrs: d.attrs,
        js_attrs: g("attrs"),
        js_lazy_sheets: g("lazySheets"),
        js_css_text_units: g("sheetCssTextUnits"),
        js_sheet_rules: g("sheetRuleCount"),
    }
}

/// Marginal bytes per tab between two cumulative totals.
pub fn marginal_per_tab(total_a_kb: u64, tabs_a: usize, total_b_kb: u64, tabs_b: usize) -> f64 {
    if tabs_b <= tabs_a {
        return 0.0;
    }
    (total_b_kb as f64 - total_a_kb as f64) / (tabs_b - tabs_a) as f64
}

/// Aggregate per-byte-kb map helper for ranking (name → MB).
pub fn top_consumers(pairs: &[(&str, f64)]) -> Vec<(String, f64)> {
    let mut v: Vec<(String, f64)> = pairs.iter().map(|(n, b)| (n.to_string(), *b)).collect();
    v.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    v
}

/// Memory MB from KiB.
pub fn kb_to_mb(kb: u64) -> f64 {
    kb as f64 / 1024.0
}

/// Group request logs by path with counts/bytes.
pub fn request_totals(reqs: &[ReqLog]) -> HashMap<String, (u64, u64, u64)> {
    let mut m: HashMap<String, (u64, u64, u64)> = HashMap::new();
    for r in reqs {
        let e = m.entry(r.path.clone()).or_insert((0, 0, 0));
        e.0 += 1;
        e.1 += r.wire_bytes;
        e.2 += r.raw_bytes;
    }
    m
}

// ===========================================================================
// Tests (pure, fast, no engine spawn)
// ===========================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn w419a_dom_ledger_counts_and_strings() {
        // W447A: tag names / attr names / attr values are `InlineStr` (<=16 B
        // stored inline inside the 24-byte struct, already counted in
        // payload_struct_bytes; heap capacity is 0). Include one long tag,
        // attr name and attr value so the heap-string accounting is exercised
        // alongside the inline path.
        // W471A: text payloads are `InlineStr` (inline <=12 B, heap capacity
        // 0); use a long text node so the heap text accounting is exercised.
        let html = "<!DOCTYPE html><html><head><title>t</title></head><body><p id=\"x\" class=\"a b\">hello world long text node</p><my-very-long-custom-element data-very-long-attribute-name=\"a-very-long-attribute-value-here\">z</my-very-long-custom-element></body></html>";
        let l = dom_ledger_for_html(html);
        assert_eq!(l.input_bytes, html.len());
        assert!(l.hot_columns_bytes > 0);
        assert!(l.payload_struct_bytes > 0);
        assert!(l.elements >= 4, "elements {}", l.elements);
        assert!(l.attrs >= 2, "attrs {}", l.attrs);
        assert!(l.text_bytes >= 5, "text bytes {}", l.text_bytes);
        assert_eq!(l.total_bytes, l.hot_columns_bytes + l.children_spill_bytes
            + l.payload_struct_bytes + l.attr_spill_bytes + l.strings_total_bytes + l.side_tables_bytes);
        assert!(l.tag_bytes > 0 && l.attr_name_bytes > 0 && l.attr_value_bytes > 0);
        // Unique bytes never exceed total bytes; dup = total - unique.
        assert!(l.tag_unique_bytes <= l.tag_bytes);
        assert!(l.attr_value_unique_bytes <= l.attr_value_bytes);
        // Short (<=16 B) strings are inline: zero heap bytes, struct bytes > 0.
        let short = dom_ledger_for_html(
            "<!DOCTYPE html><html><body><p id=\"x\">hi</p></body></html>",
        );
        assert_eq!(short.tag_bytes, 0);
        assert_eq!(short.attr_name_bytes, 0);
        assert_eq!(short.attr_value_bytes, 0);
        assert_eq!(short.text_bytes, 0);
        assert!(short.payload_struct_bytes > 0);
    }

    #[test]
    fn w419a_css_lazy_shell_zero_parsed_strings() {
        let css_text = "body{margin:0;color:black} .a,.b{display:none!important} #x{padding:4px}";
        css::scrape::reset_css_diagnostics();
        let rows = css_ledger_for_text(css_text);
        let eager = &rows[0];
        let shell = &rows[1];
        let mat = &rows[2];
        let owned = &rows[3];
        assert_eq!(eager.state, "eager");
        assert_eq!(eager.rule_count, 3);
        assert!(eager.string_bytes > 0);
        assert_eq!(shell.state, "lazy-shell");
        assert_eq!(shell.rule_count, 0);
        assert_eq!(shell.string_bytes, 0);
        assert_eq!(shell.deferred_source_len, Some(css_text.len()));
        assert_eq!(shell.source_bytes, css_text.len());
        assert!(shell.is_deferred && !shell.is_materialized);
        assert_eq!(mat.state, "lazy-materialized");
        assert_eq!(mat.rule_count, 3);
        assert!(mat.string_bytes > 0);
        assert_eq!(mat.deferred_source_len, None);
        assert!(mat.is_materialized);
        assert_eq!(owned.state, "lazy-shell-owned");
        assert_eq!(owned.rule_count, 0);
        assert_eq!(owned.deferred_source_len, Some(css_text.len()));
    }

    #[test]
    fn w419a_parse_memdbg_lines() {
        let log = "\
noise
[MEMDBG] world-settle target=TD1 heap_before=120KB rss_before=5000KB
[MEMDBG] world-settle target=TD1 heap_after=900KB rss_after=6200KB
[MEMDBG] commit-end url=http://127.0.0.1:9/index.html js_heap=1500KB rss=9000KB shim_cache=0KB/0 resp_bodies=32KB/1 har=0 idle_conns=2 jobs=1/5KB frames=0 handles=12 docs=1
";
        let m = parse_memdbg_log(log);
        assert_eq!(m.worlds.len(), 1);
        assert_eq!(m.worlds[0].target, "TD1");
        assert_eq!(m.worlds[0].heap_before_kb, 120);
        assert_eq!(m.worlds[0].heap_after_kb, 900);
        assert_eq!(m.worlds[0].rss_after_kb, 6200);
        assert_eq!(m.commits.len(), 1);
        let c = &m.commits[0];
        assert_eq!(c.js_heap_kb, 1500);
        assert_eq!(c.resp_bodies_kb, 32);
        assert_eq!(c.resp_bodies_n, 1);
        assert_eq!(c.docs, 1);
        assert_eq!(c.handles, 12);
        assert_eq!(c.jobs_n, 1);
        assert_eq!(c.jobs_kb, 5);
    }
}
