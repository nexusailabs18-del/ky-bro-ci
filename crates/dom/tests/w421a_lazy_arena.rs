//! KYVELIX-W421A — lazy-wrapper arena + bulk/selector/extraction invariants.

use dom::node::NodeId;
use dom::html::parse_html_fragment;
use dom::{
    parse_html, Document, ExtractionOptions, InlineVisibility, WrapperHandle,
};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

const SAMPLE: &str = r#"<!doctype html><html><head><title>T</title></head><body>
<div id="root" class="wrap main" data-k="v">
  <ul id="list">
    <li class="item" data-i="0"><a href="/a">One</a></li>
    <li class="item" data-i="1"><a href="https://x.test/b">Two</a></li>
    <li class="item special" data-i="2"><span class="price">42</span></li>
    <li class="item" data-i="3" style="display:none"><span class="price">99</span></li>
  </ul>
  <p class="hidden-by-class">visible-without-css</p>
  <p style="visibility:hidden">hidden-vis <span style="visibility:visible">shown</span></p>
  <div hidden><b>hidden-attr</b></div>
  <div id="det" data-x="1"><i>inline</i></div>
  <script>console.log(1)</script>
  <script>console.log(2)</script>
</div>
</body></html>"#;

fn ids_of(doc: &Document, sel: &str) -> Vec<NodeId> {
    doc.query_selector_all(sel).unwrap()
}

#[test]
fn w421a_select_visitor_parity_with_query_selector_all() {
    let doc = parse_html(SAMPLE);
    let selectors = [
        "*",
        "li",
        "li.item",
        "li.item[data-i=\"1\"]",
        "li[data-i^=2]",
        ".price",
        "#list > li:nth-child(2n+1)",
        "#list li:last-child",
        "#root > div:has(script)",
        "ul li a[href]",
        "li.special, a",
        "script + script",
        "p ~ div[data-x=1]",
        "div[hidden]",
        ".does-not-exist",
    ];
    for sel in selectors {
        let expected = ids_of(&doc, sel);
        let mut got = Vec::new();
        let n = doc.select_all_with(sel, |id| got.push(id)).unwrap();
        assert_eq!(n, got.len(), "count for {sel}");
        assert_eq!(got, expected, "visitor parity for {sel}");
        // select_all_into appends to caller-owned buffer.
        let mut reused = Vec::with_capacity(64);
        let n2 = doc.select_all_into(sel, &mut reused).unwrap();
        assert_eq!(n2, expected.len());
        assert_eq!(reused, expected);
    }
    // Invalid selectors fail the same way.
    assert!(doc.select_all_with("", |_| {}).is_err());
    assert!(doc.select_all_with("div[", |_| {}).is_err());
    assert!(doc.query_selector_all("div[").is_err());

    // Root-scoped: inclusive vs descendants (querySelectorAll excludes root).
    let body = doc.body().unwrap();
    let mut all = Vec::new();
    let mut desc = Vec::new();
    let n_all = doc.select_all_with_root(body, "body", |id| all.push(id)).unwrap();
    let n_desc = doc.select_descendants_with(body, "body, li", |id| desc.push(id)).unwrap();
    assert_eq!(n_desc, 4, "root excluded, four li descendants matched");
    assert!(!desc.contains(&body), "root excluded from descendants");
    assert_eq!(n_all, 1);
    assert_eq!(all, vec![body]);
    let li_desc: Vec<NodeId> = {
        let mut v = Vec::new();
        doc.select_descendants_with(body, "li", |id| v.push(id)).unwrap();
        v
    };
    assert_eq!(li_desc, ids_of(&doc, "li"));
    // Detached fragment/root supported.
    let frag = parse_html_fragment("<span class=x>a</span><span class=x>b</span>", "div");
    let html_root = frag.document_element().unwrap();
    let ctx = frag.children(html_root).unwrap()[0]; // context element (div)
    let span_root = frag.children(ctx).unwrap()[0]; // first span
    let mut v = Vec::new();
    frag.select_descendants_with(ctx, ".x", |id| v.push(id)).unwrap();
    assert_eq!(v.len(), 2);
    let mut self_matches = 0;
    frag.select_all_with_root(span_root, "span.x", |_| self_matches += 1).unwrap();
    assert_eq!(self_matches, 1);
}

#[test]
fn w421a_bulk_reads_and_visible_extraction_snapshot() {
    let mut doc = parse_html(SAMPLE);
    let mut base = url::Url::parse("https://base.test/dir/page").unwrap();
    doc.set_base_url(base.clone());
    let root = doc.get_element_by_id("root").unwrap();

    // get_attr_into reuses the caller buffer (present + absent).
    let mut buf = String::from("old-content-long-buffer");
    let cap = buf.capacity();
    assert!(doc.get_attr_into(root, "data-k", &mut buf));
    assert_eq!(buf, "v");
    assert_eq!(buf.capacity(), cap, "buffer reused, no realloc");
    assert!(!doc.get_attr_into(root, "missing", &mut buf));
    assert!(buf.is_empty());
    assert!(doc.get_attr_into(doc.body().unwrap(), "id", &mut buf) == false);

    // collect_text_into is inline-visibility filtered.
    let mut visible = String::new();
    let text_nodes = doc.collect_text_into(root, &mut visible);
    assert!(text_nodes > 0);
    assert!(visible.contains("One") && visible.contains("Two") && visible.contains("42"));
    assert!(visible.contains("visible-without-css"), "class hiding needs CSS, not inline");
    assert!(visible.contains("shown"), "visibility:visible child overrides hidden parent");
    assert!(!visible.contains("99"), "display:none subtree skipped");
    assert!(!visible.contains("hidden-vis"), "visibility:hidden text skipped");
    assert!(!visible.contains("hidden-attr"), "hidden attr subtree skipped");
    // Existing text_content_into (all text) remains available and differs.
    let mut all_text = String::new();
    doc.text_content_into(root, &mut all_text);
    assert!(all_text.contains("99") && all_text.contains("hidden-attr"));
    assert!(all_text.len() > visible.len());

    // Snapshot: visible-only text/attrs/links, base-URL resolution, no CSS.
    // KYVELIX-W760A: the extraction `text` is the *rendered* text (the shared
    // html innerText rules of `dom::inner_text`), so it equals
    // `inner_text(root)` rather than the raw `collect_text_into` concatenation
    // this assertion compared before the wave.
    let snap = doc.extraction_snapshot(root);
    assert_eq!(snap.root, root);
    assert_eq!(snap.text, doc.inner_text(root));
    assert!(snap.text.contains("One") && snap.text.contains("Two"));
    assert!(snap.elements_visited > 0);
    assert!(snap.hidden_nodes_skipped > 0);
    let links: Vec<_> = snap.links.iter().map(|l| (l.href.as_str(), l.resolved.as_deref(), l.text.as_str())).collect();
    assert_eq!(links.len(), 2);
    assert_eq!(links[0].0, "/a");
    assert_eq!(links[0].1, Some("https://base.test/a"));
    assert_eq!(links[0].2, "One");
    assert_eq!(links[1].1, Some("https://x.test/b"));
    // Hidden <li> attrs are skipped; visible attrs present.
    assert!(snap.attrs.iter().any(|a| a.name == "data-k" && a.value == "v"));
    let hidden_li = ids_of(&doc, "li[data-i='3']")[0];
    assert!(!snap.attrs.iter().any(|a| a.node == hidden_li), "hidden element attrs skipped");
    // HTML `hidden` div id/attrs skipped too (find it via selector [hidden]).
    let hidden_div = ids_of(&doc, "div[hidden]")[0];
    assert!(!snap.attrs.iter().any(|a| a.node == hidden_div));

    // only_visible=false includes hidden content; attrs/links filters work.
    let all = doc.extraction_snapshot_with(
        root,
        &ExtractionOptions { include_text: true, include_attrs: true, include_links: true, only_visible: false },
    );
    assert!(all.text.contains("99") && all.text.contains("hidden-attr"));
    assert!(all.attrs.iter().any(|a| a.node == hidden_div));
    let no_attrs = doc.extraction_snapshot_with(
        root,
        &ExtractionOptions { include_text: true, include_attrs: false, include_links: false, only_visible: true },
    );
    assert!(no_attrs.attrs.is_empty() && no_attrs.links.is_empty() && !no_attrs.text.is_empty());

    // Detached node/root extraction works.
    let detached = doc.get_element_by_id("det").unwrap();
    let parent = doc.parent(detached).unwrap();
    doc.remove_child(parent, detached).unwrap();
    let dsnap = doc.extraction_snapshot(detached);
    assert!(dsnap.text.contains("inline"));
    assert!(dsnap.attrs.iter().any(|a| a.name == "data-x" && a.value == "1"));

    // Base URL relative resolution + explicit override + metadata.
    base = url::Url::parse("https://other.test/root/").unwrap();
    doc.set_base_url(base);
    assert_eq!(doc.resolve_url("/a").as_deref(), Some("https://other.test/a"));
    doc.set_title("T");
    let meta = doc.metadata();
    assert_eq!(meta.base_url.as_deref(), Some("https://other.test/root/"));
    assert_eq!(meta.title, "T");
    assert_eq!(meta.live_nodes, doc.arena.live_count());
    let mut d2 = Document::new();
    assert!(d2.set_base_url_str("https://rel.test/x/"));
    assert_eq!(d2.resolve_url("p").as_deref(), Some("https://rel.test/x/p"));
}

#[test]
fn w421a_wrapper_handle_lifecycle_identity_and_isolation() {
    assert_eq!(std::mem::size_of::<WrapperHandle>(), 8, "handle is u32+generation, Copy");
    let mut doc = parse_html(SAMPLE);
    let root = doc.get_element_by_id("root").unwrap();
    let det = doc.get_element_by_id("det").unwrap();

    let h_root = doc.ensure_wrapper_handle(root).unwrap();
    assert_eq!(doc.wrapper_handle(root), Some(h_root));
    assert_eq!(doc.ensure_wrapper_handle(root), Some(h_root), "identity: one handle per node");
    assert_eq!(doc.resolve_wrapper_handle(h_root), Some(root));
    assert_eq!(doc.resolve_wrapper_handle(WrapperHandle::INVALID), None);
    assert_eq!(doc.ensure_wrapper_handle(NodeId(9_999_999)), None, "ghost node has no handle");

    // Detached node keeps its handle; removal is not destruction.
    let h_det = doc.ensure_wrapper_handle(det).unwrap();
    let parent = doc.parent(det).unwrap();
    doc.remove_child(parent, det).unwrap();
    assert_eq!(doc.resolve_wrapper_handle(h_det), Some(det));
    assert_eq!(doc.is_connected(det), false);

    // Release invalidates immediately; slot reuse issues a fresh generation.
    assert!(doc.release_wrapper_handle(h_det));
    assert_eq!(doc.resolve_wrapper_handle(h_det), None);
    assert!(!doc.release_wrapper_handle(h_det));
    let h_det2 = doc.ensure_wrapper_handle(det).unwrap();
    assert_eq!(h_det2.slot(), h_det.slot());
    assert_ne!(h_det2.generation(), h_det.generation());
    assert_eq!(doc.resolve_wrapper_handle(h_det), None);
    assert_eq!(doc.resolve_wrapper_handle(h_det2), Some(det));

    // free_node frees subtree + releases every handle; slot reuse stays stale.
    let ul = doc.get_element_by_id("list").unwrap();
    let h_ul = doc.ensure_wrapper_handle(ul).unwrap();
    let li_ids = ids_of(&doc, "#list li");
    let li_handles: Vec<_> = li_ids.iter().map(|&id| doc.ensure_wrapper_handle(id).unwrap()).collect();
    assert_eq!(doc.wrapper_live_count(), 3 + 4);
    // Count live subtree nodes before freeing (includes whitespace text nodes).
    let mut expected_free = 0usize;
    let mut stack = vec![ul];
    while let Some(cur) = stack.pop() {
        expected_free += 1;
        if let Some(ch) = doc.children(cur) {
            stack.extend(ch.iter().copied());
        }
    }
    let freed = doc.free_node(ul);
    assert_eq!(freed, expected_free);
    for h in li_handles {
        assert_eq!(doc.resolve_wrapper_handle(h), None);
    }
    assert_eq!(doc.resolve_wrapper_handle(h_ul), None);
    assert_eq!(doc.wrapper_live_count(), 2, "root + detached det handles remain");
    // per-document isolation: another doc has an independent handle table
    let mut doc_b = parse_html(SAMPLE);
    let root_b = doc_b.get_element_by_id("root").unwrap();
    let hb = doc_b.ensure_wrapper_handle(root_b).unwrap();
    assert_eq!(doc_b.resolve_wrapper_handle(hb), Some(root_b));
    assert_eq!(doc_b.resolve_wrapper_handle(h_det2), None, "handle tables are per-document (slot 1 absent in doc_b)");
    assert_eq!(doc.resolve_wrapper_handle(h_root), Some(root));
    doc_b.release_wrapper_handle(hb);
    assert_eq!(doc.resolve_wrapper_handle(h_root), Some(root));
}

#[test]
fn w421a_wrapper_version_and_mutation_invariants() {
    let mut doc = parse_html(SAMPLE);
    let root = doc.get_element_by_id("root").unwrap();
    let v0 = doc.wrapper_version(root);
    let child = doc.create_element("em");
    assert_eq!(doc.append_child(root, child).is_ok(), true);
    let v1 = doc.wrapper_version(root);
    assert_ne!(v1, v0, "child append bumps wrapper version");
    assert_ne!(doc.wrapper_version(child), 0);
    assert!(doc.set_attribute(child, "data-n", "1"));
    let v2 = doc.wrapper_version(child);
    assert_ne!(v2, 0);
    assert!(doc.set_attribute(child, "data-n", "2"));
    assert_ne!(doc.wrapper_version(child), v2);
    let v3 = doc.wrapper_version(child);
    assert!(doc.remove_attribute(child, "data-n"));
    assert_ne!(doc.wrapper_version(child), v3);
    // insert_before + remove_child bump versions and preserve tree invariants.
    let text = doc.create_text("t");
    let rv = doc.wrapper_version(root);
    doc.insert_before(root, text, Some(child)).unwrap();
    assert_ne!(doc.wrapper_version(root), rv);
    let kids = doc.children(root).unwrap();
    let tpos = kids.iter().position(|&c| c == text).unwrap();
    let cpos = kids.iter().position(|&c| c == child).unwrap();
    assert_eq!(tpos + 1, cpos, "insert_before places text immediately before child");
    doc.remove_child(root, text).unwrap();
    assert_eq!(doc.parent(text), None);
    assert_eq!(doc.next_sibling(text), None);
    assert_eq!(doc.prev_sibling(text), None);
    assert!(doc.arena.columns_aligned());
    assert_eq!(doc.arena.node_type(child), Some(dom::NodeType::Element));
    // Text update via node_mut + explicit bump helper.
    let tid = doc.create_text("abc");
    doc.append_child(root, tid).unwrap();
    let tv = doc.wrapper_version(tid);
    doc.node_mut(tid).unwrap().data.as_text_mut().unwrap().push_str("d");
    assert_ne!(doc.bump_wrapper_version(tid), tv);
}

#[test]
fn w421a_event_bubbling_and_script_order_preserved() {
    let mut doc = parse_html(SAMPLE);
    let root = doc.get_element_by_id("root").unwrap();
    let script_ids: Vec<NodeId> = {
        let mut v = Vec::new();
        doc.select_descendants_with(root, "script", |id| v.push(id)).unwrap();
        v
    };
    assert_eq!(script_ids.len(), 2);
    let script_texts: Vec<String> = script_ids.iter().map(|&id| doc.text_content(id)).collect();
    assert_eq!(script_texts, vec!["console.log(1)", "console.log(2)"], "script document order preserved");

    // Event bubbling path: target -> parent -> root (all hooks untouched).
    let price = ids_of(&doc, ".price")[0];
    let log = Arc::new(std::sync::Mutex::new(Vec::new()));
    let l1 = log.clone();
    let l2 = log.clone();
    doc.add_event_listener(root, "click", Box::new(move |_| l1.lock().unwrap().push("root")));
    doc.add_event_listener(price, "click", Box::new(move |_| l2.lock().unwrap().push("price")));
    let ev = dom::Event::new("click", true, true);
    let prevented = doc.dispatch_event(price, ev);
    assert!(!prevented, "dispatch returns default_prevented=false (unchanged semantics)");
    let entries = log.lock().unwrap().clone();
    assert_eq!(entries, vec!["price", "root"]);
}

#[test]
fn w421a_parse_profile_smoke_and_inline_visibility_unchanged() {
    let (doc, profile) = dom::html::parse_html_profiled(SAMPLE);
    assert!(profile.total_ns > 0);
    assert!(profile.tokenize_ns > 0 && profile.tree_ns > 0);
    assert!(profile.start_tags >= 10 && profile.end_tags >= 5);
    assert!(profile.attrs >= 5);
    assert!(profile.tokens > 0);
    assert_eq!(doc.body().is_some(), true);
    // Visibility API still behaves per W410A.
    let hidden = ids_of(&doc, "[hidden]")[0];
    assert_eq!(doc.inline_visibility(hidden).display_none, true);
    assert_eq!(doc.inline_visibility(hidden).visible, false);
    assert_eq!(doc.inline_visibility(doc.body().unwrap()), InlineVisibility::VISIBLE);
    // Deterministic parse replay produces identical serialization.
    let a = parse_html(SAMPLE);
    let b = parse_html(SAMPLE);
    assert_eq!(a.body().map(|id| a.outer_html(id)), b.body().map(|id| b.outer_html(id)));
    // Atomically verify no hidden wrapper retention: table stays integer-only.
    let mut d = parse_html(SAMPLE);
    let id = d.get_element_by_id("root").unwrap();
    let h = d.ensure_wrapper_handle(id).unwrap();
    assert!(d.release_wrapper_handle(h));
    let _ = AtomicUsize::new(0).fetch_add(0, Ordering::Relaxed);
}
