//! KYVELIX-W503A — dom internal bottleneck + correctness fixes.
//! Covers: parsed-selector cache + Arc selector results, indexed/bounded
//! MutationObserver dispatch, element_by_id updates on dynamic id changes /
//! free_node, single-pass extraction parity, parser Text-mode regression.

use dom::mutation::{MutationObserver, MutationObserverInit, MutationType, MAX_OBSERVER_RECORDS};
use dom::node::NodeId;
use dom::{
    extract_document, extract_document_compact, extract_document_into, extract_document_ref,
    parse_html, Document, NativeExtractOptions, NativeExtractionBuffers, ScriptDom,
};

fn ids(doc: &Document, sel: &str) -> Vec<NodeId> {
    doc.query_selector_all(sel).unwrap()
}

// ---------------------------------------------------------------------------
// 1. Selector parse cache + Arc results
// ---------------------------------------------------------------------------

#[test]
fn w503a_selector_parse_cache_and_arc_results() {
    let mut doc = parse_html(
        "<html><body><div id='root'><p class='item' id='p1'>1</p>\
         <p class='item' id='p2'>2</p></div></body></html>",
    );
    let root = doc.get_element_by_id("root").unwrap();
    assert_eq!(doc.query_selector(".item").unwrap(), Some(doc.get_element_by_id("p1").unwrap()));
    assert_eq!(doc.scan_cache_stats().parsed_selector_cache_entries, 1);
    let hits0 = doc.scan_cache_stats().hits;
    for _ in 0..10 {
        assert_eq!(doc.query_selector(".item").unwrap(), Some(doc.get_element_by_id("p1").unwrap()));
    }
    let st = doc.scan_cache_stats();
    assert_eq!(st.parsed_selector_cache_entries, 1, "parsed selector cached once");
    assert!(st.hits >= hits0 + 10, "first-match cache hits");

    // Invalid selectors error and are not cached.
    assert!(doc.query_selector("div[").is_err());
    assert!(doc.query_selector_all("div[").is_err());
    assert_eq!(doc.scan_cache_stats().parsed_selector_cache_entries, 1);

    // All query entry points agree and share the cached result list.
    let all = ids(&doc, ".item");
    assert_eq!(all.len(), 2);
    let mut v = Vec::new();
    assert_eq!(doc.select_all_into(".item", &mut v).unwrap(), 2);
    assert_eq!(v, all);
    let mut seen = Vec::new();
    assert_eq!(doc.select_all_with(".item", |id| seen.push(id)).unwrap(), 2);
    assert_eq!(seen, all);
    let mut seen_root = Vec::new();
    assert_eq!(doc.select_all_with_root(root, ".item", |id| seen_root.push(id)).unwrap(), 2);
    assert_eq!(seen_root, all);
    let mut seen_desc = Vec::new();
    assert_eq!(doc.select_descendants_with(root, ".item", |id| seen_desc.push(id)).unwrap(), 2);
    assert_eq!(seen_desc, all);
    let mut out = Vec::new();
    let n = doc.payload_query_selector_all(root, ".item", false, &mut out).unwrap();
    assert_eq!(n, 2);
    assert_eq!(doc.scan_cache_stats().root_selector_cache_entries, 2);
    assert_eq!(doc.scan_cache_stats().first_cache_entries, 1);

    // Mutation invalidates result caches but keeps the parsed selector cache.
    let p3 = doc.create_element("p");
    doc.set_attribute(p3, "class", "item");
    doc.append_child(root, p3).unwrap();
    let all2 = ids(&doc, ".item");
    assert_eq!(all2.len(), 3);
    assert!(all2.contains(&p3));
    assert_eq!(doc.scan_cache_stats().parsed_selector_cache_entries, 1,
        "parse cache survives epoch invalidation");
    let mut seen_desc2 = Vec::new();
    assert_eq!(doc.select_descendants_with(root, ".item", |id| seen_desc2.push(id)).unwrap(), 3);
    assert_eq!(seen_desc2, all2);

    // clear_retain_capacity clears the parse cache too.
    doc.clear_retain_capacity();
    assert_eq!(doc.scan_cache_stats().parsed_selector_cache_entries, 0);
}

// ---------------------------------------------------------------------------
// 2. Indexed + bounded MutationObserver dispatch
// ---------------------------------------------------------------------------

fn attr_init(subtree: bool, child_list: bool) -> MutationObserverInit {
    MutationObserverInit {
        child_list,
        attributes: true,
        character_data: false,
        subtree,
        attribute_old_value: true,
        character_data_old_value: false,
        attribute_filter: None,
    }
}

#[test]
fn w503a_observer_indexed_dispatch() {
    let mut doc = Document::new();
    let root = doc.create_element("div");
    let a = doc.create_element("div");
    let b = doc.create_element("div");
    let leaf = doc.create_element("span");
    let sib = doc.create_element("div");
    doc.append_child(root, a).unwrap();
    doc.append_child(a, b).unwrap();
    doc.append_child(b, leaf).unwrap();
    doc.append_child(root, sib).unwrap();

    // 0: root subtree attrs+childlist; 1: a non-subtree attrs;
    // 2: b subtree childlist only; 3: sib subtree attrs.
    doc.mutation_observers.push(MutationObserver::new(root, attr_init(true, true)));
    doc.mutation_observers.push(MutationObserver::new(a, attr_init(false, false)));
    doc.mutation_observers.push(MutationObserver::new(b, MutationObserverInit {
        child_list: true,
        attributes: false,
        character_data: false,
        subtree: true,
        attribute_old_value: false,
        character_data_old_value: false,
        attribute_filter: None,
    }));
    doc.mutation_observers.push(MutationObserver::new(sib, attr_init(true, false)));

    // Mutate leaf attribute: only root subtree matches.
    doc.set_attribute(leaf, "data-x", "1");
    assert_eq!(doc.mutation_observers[0].records.len(), 1);
    assert_eq!(doc.mutation_observers[1].records.len(), 0);
    assert_eq!(doc.mutation_observers[2].records.len(), 0);
    assert_eq!(doc.mutation_observers[3].records.len(), 0);
    assert_eq!(doc.mutation_observers[0].records[0].target, leaf);
    assert!(matches!(doc.mutation_observers[0].records[0].mutation_type, MutationType::Attributes));

    // Mutate a attribute: root subtree + a non-subtree match.
    doc.set_attribute(a, "data-x", "2");
    assert_eq!(doc.mutation_observers[0].records.len(), 2);
    assert_eq!(doc.mutation_observers[1].records.len(), 1);
    assert_eq!(doc.mutation_observers[1].records[0].target, a);

    // ChildList under b: root subtree + b subtree childlist match.
    let extra = doc.create_element("i");
    doc.append_child(b, extra).unwrap();
    assert_eq!(doc.mutation_observers[0].records.len(), 3);
    assert_eq!(doc.mutation_observers[2].records.len(), 1);
    assert!(matches!(doc.mutation_observers[2].records[0].mutation_type, MutationType::ChildList));

    // Retargeting an observer directly is detected via index validation.
    doc.mutation_observers[3].target = leaf;
    doc.set_attribute(leaf, "data-x", "3");
    assert_eq!(doc.mutation_observers[3].records.len(), 1);
    assert_eq!(doc.mutation_observers[3].records[0].target, leaf);
}

#[test]
fn w503a_observer_record_bounds() {
    let mut doc = Document::new();
    let root = doc.create_element("div");
    let leaf = doc.create_element("span");
    doc.append_child(root, leaf).unwrap();
    doc.mutation_observers.push(MutationObserver::new(root, attr_init(true, false)));
    let total = MAX_OBSERVER_RECORDS + 500;
    for i in 0..total {
        doc.set_attribute(leaf, "data-k", &format!("v{i}"));
    }
    let recs = &doc.mutation_observers[0].records;
    assert!(recs.len() <= MAX_OBSERVER_RECORDS, "bounded: {}", recs.len());
    assert!(recs.len() >= MAX_OBSERVER_RECORDS / 2, "keeps recent window: {}", recs.len());
    let last = recs.last().unwrap();
    assert_eq!(last.old_value.as_deref(), Some(format!("v{}", total - 2).as_str()));

    // Script observer registry has the same bound.
    let mut sd = ScriptDom::new(parse_html("<html><body><div id='r'><span id='s'>x</span></div></body></html>"));
    let r = sd.get_element_by_id("r").unwrap();
    let s = sd.get_element_by_id("s").unwrap();
    let obs = sd.observe_mutations(r, attr_init(true, false)).unwrap();
    for i in 0..total {
        sd.set_attribute(s, "data-k", &format!("v{i}")).unwrap();
        sd.drain().unwrap();
    }
    let recs = sd.take_mutation_records(obs);
    assert!(recs.len() <= MAX_OBSERVER_RECORDS, "script bounded: {}", recs.len());
    assert!(recs.len() >= MAX_OBSERVER_RECORDS / 2);
    assert_eq!(recs.last().unwrap().old_value.as_deref(), Some(format!("v{}", total - 2).as_str()));
}

#[test]
fn w503a_script_observer_indexed_dispatch() {
    let mut sd = ScriptDom::new(parse_html(
        "<html><body><div id='root'><div id='a'><span id='leaf'>x</span></div>\
         <div id='sib'>y</div></div></body></html>",
    ));
    let root = sd.get_element_by_id("root").unwrap();
    let a = sd.get_element_by_id("a").unwrap();
    let leaf = sd.get_element_by_id("leaf").unwrap();
    let sib = sd.get_element_by_id("sib").unwrap();
    let o_root = sd.observe_mutations(root, attr_init(true, false)).unwrap();
    let o_a = sd.observe_mutations(a, attr_init(false, false)).unwrap();
    let o_sib = sd.observe_mutations(sib, attr_init(true, false)).unwrap();
    sd.set_attribute(leaf, "data-x", "1").unwrap();
    sd.drain().unwrap();
    assert_eq!(sd.take_mutation_records(o_root).len(), 1);
    assert_eq!(sd.take_mutation_records(o_a).len(), 0);
    assert_eq!(sd.take_mutation_records(o_sib).len(), 0);
    sd.set_attribute(a, "data-x", "2").unwrap();
    sd.drain().unwrap();
    assert_eq!(sd.take_mutation_records(o_root).len(), 1);
    assert_eq!(sd.take_mutation_records(o_a).len(), 1);
    assert_eq!(sd.take_mutation_records(o_sib).len(), 0);
    // disconnect removes from the target index
    assert!(sd.disconnect_observer(o_root));
    sd.set_attribute(leaf, "data-x", "3").unwrap();
    sd.drain().unwrap();
    assert!(sd.take_mutation_records(o_root).is_empty());
}

// ---------------------------------------------------------------------------
// 3. element_by_id index updates
// ---------------------------------------------------------------------------

#[test]
fn w503a_element_by_id_index_updates() {
    let mut doc = parse_html(
        "<html><body><div id='a'>1</div><div id='b'>2</div>\
         <div id='dup'>3</div><div id='dup'>4</div></body></html>",
    );
    let a = doc.get_element_by_id("a").unwrap();
    let b = doc.get_element_by_id("b").unwrap();
    assert_eq!(doc.get_element_by_id("a"), Some(a));

    // id change: old removed, new registered.
    assert!(doc.set_attribute(a, "id", "c"));
    assert_eq!(doc.get_element_by_id("a"), None);
    assert_eq!(doc.get_element_by_id("c"), Some(a));
    // same value is a no-op for the index.
    assert!(doc.set_attribute(a, "id", "c"));
    assert_eq!(doc.get_element_by_id("c"), Some(a));
    // empty id removes mapping and is not registered.
    assert!(doc.set_attribute(a, "id", ""));
    assert_eq!(doc.get_element_by_id("c"), None);
    assert_eq!(doc.get_element_by_id(""), None);
    // non-id attribute does not disturb the index.
    assert!(doc.set_attribute(a, "data-x", "v"));
    assert_eq!(doc.get_element_by_id("a"), None);
    // remove_attribute("id") unregisters.
    assert!(doc.set_attribute(a, "id", "d"));
    assert_eq!(doc.get_element_by_id("d"), Some(a));
    assert!(doc.remove_attribute(a, "id"));
    assert_eq!(doc.get_element_by_id("d"), None);
    // free_node unregisters.
    assert!(doc.set_attribute(a, "id", "e"));
    assert_eq!(doc.get_element_by_id("e"), Some(a));
    assert!(doc.free_node(a) > 0);
    assert_eq!(doc.get_element_by_id("e"), None);

    // Duplicate ids: last insert wins (existing semantics); changing the
    // non-mapped duplicate must not evict the mapped one.
    let dups = doc.get_elements_by_id("dup");
    assert_eq!(dups.len(), 2);
    let mapped = doc.get_element_by_id("dup").unwrap();
    assert_eq!(mapped, dups[1]);
    let other = dups[0];
    assert!(doc.set_attribute(other, "id", "x"));
    assert_eq!(doc.get_element_by_id("dup"), Some(mapped));
    assert_eq!(doc.get_element_by_id("x"), Some(other));
    assert!(doc.remove_attribute(mapped, "id"));
    assert_eq!(doc.get_element_by_id("dup"), None);
    // scan-cache id index agrees after mutations.
    assert_eq!(doc.get_elements_by_id("x"), vec![other]);
    assert_eq!(doc.get_elements_by_id("b"), vec![b]);

    // Non-element node cannot register an id.
    let t = doc.create_text("txt");
    assert!(doc.set_attribute(t, "id", "textid"));
    assert_eq!(doc.get_element_by_id("textid"), None);
}

// ---------------------------------------------------------------------------
// 4. Extraction parity + merged title/hazards walk
// ---------------------------------------------------------------------------

fn assert_extraction_parity(doc: &Document, opts: &NativeExtractOptions) {
    let owned = extract_document(doc, opts).unwrap();
    let refr = extract_document_ref(doc, opts).unwrap().to_owned_extraction();
    let compact = extract_document_compact(doc, opts).unwrap().to_owned_extraction();
    let mut buf = NativeExtractionBuffers::default();
    extract_document_into(doc, opts, &mut buf).unwrap();
    let buffered = buf.to_owned_extraction();
    assert_eq!(owned, refr, "owned vs ref");
    assert_eq!(owned, compact, "owned vs compact");
    assert_eq!(owned, buffered, "owned vs buffered");
}

#[test]
fn w503a_extraction_parity_and_metadata() {
    let html = "<!DOCTYPE html><html><head><title>  Hello &amp; World  </title>\
        <style>.h{display:none}</style>\
        <link rel='icon' href='/i.png'>\
        <link rel='alternate StyleSheet' href='/s.css'>\
        <script>var x = 1;</script></head>\
        <body><div id='root' class='wrap'>\
        <p class='item' data-k='v'>One <a href='/a'>link</a></p>\
        <p class='item' style='display:none'>Hidden</p>\
        <div class='skip'><p class='item'>Skipped</p></div>\
        <span class='item'>Two</span></div></body></html>";
    let mut doc = parse_html(html);
    let opts = NativeExtractOptions::default();
    assert_extraction_parity(&doc, &opts);
    let ex = extract_document(&doc, &opts).unwrap();
    assert_eq!(ex.title, "Hello & World");
    assert!(ex.has_scripts);
    assert!(ex.has_stylesheets);
    assert!(ex.css_visibility_unresolved);
    assert!(ex.text.contains("One"));
    assert!(!ex.text.contains("Hidden"));
    assert!(ex.text.contains("Skipped"), "class-only hiding is not resolved natively");
    assert_eq!(ex.links.len(), 1);
    assert_eq!(ex.links[0].href, "/a");

    // include/exclude selectors parity
    let mut sel_opts = NativeExtractOptions::default();
    sel_opts.include_selectors = vec!["#root".into()];
    sel_opts.exclude_selectors = vec![".skip".into()];
    sel_opts.collect_nodes = true;
    sel_opts.normalize_whitespace = true;
    assert_extraction_parity(&doc, &sel_opts);
    let ex2 = extract_document(&doc, &sel_opts).unwrap();
    assert!(!ex2.text.contains("Skipped"));
    assert!(!ex2.nodes.is_empty());

    // explicit title override still reports hazards
    doc.set_title("Override");
    assert_extraction_parity(&doc, &opts);
    let ex3 = extract_document(&doc, &opts).unwrap();
    assert_eq!(ex3.title, "Override");
    assert!(ex3.has_scripts && ex3.has_stylesheets);

    // no title / no hazards
    let plain = parse_html("<html><body><p>plain</p></body></html>");
    assert_extraction_parity(&plain, &opts);
    let ex4 = extract_document(&plain, &opts).unwrap();
    assert_eq!(ex4.title, "");
    assert!(!ex4.has_scripts && !ex4.has_stylesheets);

    // svg <title> is not the HTML document title
    let svg = parse_html(
        "<html><head><svg><title>svg</title></svg><title>real</title></head>\
         <body><p>x</p></body></html>",
    );
    assert_extraction_parity(&svg, &opts);
    assert_eq!(extract_document(&svg, &opts).unwrap().title, "real");

    // style-only / script-only hazards
    let style_only = parse_html("<html><head><style>p{}</style></head><body><p>x</p></body></html>");
    let e = extract_document(&style_only, &opts).unwrap();
    assert!(!e.has_scripts && e.has_stylesheets);
    let script_only = parse_html("<html><body><script>1</script><p>x</p></body></html>");
    let e = extract_document(&script_only, &opts).unwrap();
    assert!(e.has_scripts && !e.has_stylesheets);
}

// ---------------------------------------------------------------------------
// 5. Parser Text insertion mode regression (stale dispatch.rs warning)
// ---------------------------------------------------------------------------

#[test]
fn w503a_parser_text_mode_returns_after_rawtext() {
    let doc = parse_html(
        "<!DOCTYPE html><html><head><style>p{color:red}</style>\
         <title>T</title></head><body>\
         <script>var a = 1 < 2;</script><p id='p1'>one</p>\
         <textarea><b>not-an-element</b></textarea><p id='p2'>two</p>\
         <style>.x{}</style><div id='d1'>three</div>\
         <script>var b = 3 > 2;</script><span id='s1'>four</span>\
         </body></html>",
    );
    for id in ["p1", "p2", "d1", "s1"] {
        assert!(doc.get_element_by_id(id).is_some(), "missing #{id} after rawtext");
    }
    assert!(doc.get_elements_by_tag_name("b").is_empty(), "textarea content is rawtext");
    assert_eq!(doc.get_elements_by_tag_name("script").len(), 2);
    assert_eq!(doc.get_elements_by_tag_name("style").len(), 2);
    assert_eq!(doc.extraction_title(), "T");

    // script inside a table row must return to the row/table mode.
    let table = parse_html(
        "<html><body><table><tr><script>x</script><td id='c1'>1</td>\
         <td id='c2'>2</td></tr></table><p id='after'>after</p></body></html>",
    );
    assert!(table.get_element_by_id("c1").is_some());
    assert!(table.get_element_by_id("c2").is_some());
    assert!(table.get_element_by_id("after").is_some());
    assert_eq!(table.get_elements_by_tag_name("tr").len(), 1);
    assert_eq!(table.get_elements_by_tag_name("td").len(), 2);
}
