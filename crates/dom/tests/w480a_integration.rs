//! KYVELIX-W480A — end-to-end lazy DOM stack integration tests.
//!
//! native parse -> ScriptDom ops -> journal drain -> extraction vs direct
//! baseline; semantics: identity, ordering, events, detached nodes, innerHTML,
//! selector parity, generation safety, per-document isolation, 100k retention
//! plateau, epoch invalidation with scan caches.

use dom::html::parse_html_fragment;
use dom::journal::{class_list_change, style_change, AttrChange, ClassListAction, StyleAction};
use dom::mutation::{MutationObserverInit, MutationType};
use dom::node::NodeId;
use dom::script_dom::{
    AddEventListenerOptions, ScriptDom, ScriptDomError, ScriptEvent,
};
use dom::{
    extract_document, parse_html, Document, NativeExtractOptions, NodeData,
    NodeType, WrapperHandle,
};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

// ---------------------------------------------------------------------------
// Fixtures
// ---------------------------------------------------------------------------

fn synth_hn() -> String {
    let mut s = String::from(
        "<!doctype html><html><head><title>Hacker News</title></head><body><center><table id=\"hnmain\"><tbody><tr><td><a href=\"https://news.ycombinator.com\"><img src=\"y18.svg\" alt=\"Y\"></a></td></tr>",
    );
    for i in 0..120 {
        s.push_str(&format!("<tr class=\"athing\" id=\"{i}\"><td class=\"title\"><span class=\"rank\">{i}.</span></td><td class=\"title\"><a href=\"https://example.com/{i}\" class=\"storylink\">Story {i}</a></td></tr><tr><td class=\"subtext\"><span class=\"score\">{}</span> points by <a href=\"user?id=u{i}\">u{i}</a> <a href=\"item?id={i}\">{} comments</a></td></tr>", i * 7 % 500, i * 3 % 90));
    }
    s.push_str("</tbody></table></center></body></html>");
    s
}
fn synth_next() -> String {
    let mut s = String::with_capacity(64 * 1024);
    s.push_str("<!DOCTYPE html><html lang=\"en\"><head><meta charset=\"utf-8\"><title>Next App</title><link rel=\"stylesheet\" href=\"/_next/static/css/app.css\"><style>.hidden{display:none}.card{padding:8px}</style><script id=\"__NEXT_DATA__\" type=\"application/json\">{\"props\":{\"pageProps\":{\"items\":[1,2,3]}},\"page\":\"/\",\"buildId\":\"w480a\"}</script></head><body><div id=\"__next\"><div id=\"root\" class=\"app shell\"><header class=\"nav\"><a href=\"/\" class=\"brand\">Home</a><a href=\"/docs\" class=\"nav-link\">Docs</a><a href=\"/pricing\" class=\"nav-link\">Pricing</a></header><main class=\"content\">");
    for i in 0..180 {
        s.push_str(&format!("<article class=\"card item c{}\" data-id=\"{i}\" data-kind=\"post\"><h2 class=\"title\"><a href=\"/post/{i}\" title=\"Post {i}\">Post number {i}</a></h2><p class=\"summary\">Summary text for post {i} with <span class=\"tag\">tag{i}</span> and <em>emphasis</em>.</p><div class=\"meta\"><span class=\"author\">author{i}</span><time datetime=\"2026-12-{:02}\">Dec {i}</time></div></article>", i % 5, (i % 28) + 1));
    }
    s.push_str("</main><div id=\"hidden-box\" style=\"display:none\"><p>secret hidden text</p></div><div id=\"vis-hidden\" style=\"visibility:hidden\">invisible</div><form id=\"search\" action=\"/search\"><input name=\"q\" value=\"query\"><button type=\"submit\">Go</button></form><table id=\"stats\"><tbody>");
    for i in 0..40 {
        s.push_str(&format!("<tr class=\"row\"><td class=\"c\">{i}</td><td><a href=\"/item/{i}\">item {i}</a></td></tr>"));
    }
    s.push_str("</tbody></table><footer class=\"foot\"><a href=\"/about\">About</a></footer></div></div><script src=\"/_next/static/chunks/main.js\" async></script><script>window.__NEXT_DATA__=window.__NEXT_DATA__||{};document.documentElement.setAttribute('data-hydrated','1');</script></body></html>");
    s
}
fn load_hn() -> String {
    std::fs::read_to_string("/tmp/opencode/w400a-hn.html").unwrap_or_else(|_| synth_hn())
}

// ---------------------------------------------------------------------------
// Normalized extraction + direct baseline
// ---------------------------------------------------------------------------

fn norm_snapshot(doc: &Document, root: NodeId) -> String {
    let snap = doc.extraction_snapshot(root);
    let mut out = format!(
        "text={:?}|ev={}|tn={}|hn={}\n",
        snap.text, snap.elements_visited, snap.text_nodes, snap.hidden_nodes_skipped
    );
    for a in &snap.attrs {
        out.push_str(&format!("A|{}|{}|{}\n", a.tag, a.name, a.value));
    }
    for l in &snap.links {
        out.push_str(&format!(
            "L|{}|{}|{}\n",
            l.href,
            l.resolved.as_deref().unwrap_or(""),
            l.text
        ));
    }
    out
}
fn norm_extract(doc: &Document) -> String {
    let e = extract_document(doc, &NativeExtractOptions::default()).unwrap();
    let mut out = format!(
        "title={:?}|text={:?}|ev={}|tn={}|hn={}|ex={}|tr={}|sc={}|st={}|css={}\n",
        e.title,
        e.text,
        e.elements_visited,
        e.text_nodes,
        e.hidden_nodes_skipped,
        e.excluded_nodes_skipped,
        e.truncated,
        e.has_scripts,
        e.has_stylesheets,
        e.css_visibility_unresolved
    );
    for a in &e.attrs {
        out.push_str(&format!("A|{}|{}|{}\n", a.tag, a.name, a.value));
    }
    for l in &e.links {
        out.push_str(&format!(
            "L|{}|{}|{}\n",
            l.href,
            l.resolved.as_deref().unwrap_or(""),
            l.text
        ));
    }
    for n in &e.nodes {
        out.push_str(&format!("N|{}|{}\n", n.tag, n.depth));
    }
    out
}
fn import_direct(dst: &mut Document, src: &Document, id: NodeId) -> NodeId {
    match src.arena.node_type(id).unwrap() {
        NodeType::Element => {
            let n = src.node(id).unwrap();
            let e = n.data.as_element().unwrap();
            let new = dst.create_element_ns(e.tag_name.as_str(), e.namespace.as_deref());
            for a in e.attrs.iter() {
                dst.set_attribute(new, a.name.as_str(), a.value.as_str());
            }
            if let Some(ch) = src.children(id) {
                for &c in ch {
                    let nc = import_direct(dst, src, c);
                    let _ = dst.append_child(new, nc);
                }
            }
            new
        }
        NodeType::Text => {
            let t = src.node(id).unwrap().data.as_text().unwrap_or("");
            dst.create_text(t)
        }
        NodeType::Comment => {
            let c = match &src.node(id).unwrap().data {
                NodeData::Comment(c) => c.as_str(),
                _ => "",
            };
            dst.create_comment(c)
        }
        _ => dst.create_fragment(),
    }
}
fn is_ancestor(doc: &Document, anc: NodeId, mut node: NodeId) -> bool {
    while let Some(p) = doc.parent(node) {
        if p == anc {
            return true;
        }
        node = p;
    }
    false
}
fn element_children(doc: &Document, id: NodeId) -> Vec<NodeId> {
    doc.children(id)
        .map(|c| {
            c.iter()
                .copied()
                .filter(|&n| doc.arena.node_type(n) == Some(NodeType::Element))
                .collect()
        })
        .unwrap_or_default()
}
fn apply_attr_change(doc: &mut Document, id: NodeId, name: &str, change: AttrChange) {
    match change {
        AttrChange::None => {}
        AttrChange::Remove => {
            doc.remove_attribute(id, name);
        }
        AttrChange::Set(v) => {
            doc.set_attribute(id, name, &v);
        }
    }
}

const INNER_HTML: &str = "<em class=\"ih\">inner</em><b>bold</b> tail &amp; more";

fn first_of(sd: &ScriptDom, sels: &[&str]) -> Option<WrapperHandle> {
    for sel in sels {
        if let Ok(Some(h)) = sd.query_selector(sel) {
            return Some(h);
        }
    }
    None
}
fn first_of_doc(doc: &Document, sels: &[&str]) -> Option<NodeId> {
    for sel in sels {
        if let Ok(Some(n)) = doc.query_selector(sel) {
            return Some(n);
        }
    }
    None
}

fn run_facade(html: &str) -> (String, String, String, usize) {
    let mut sd = ScriptDom::new(parse_html(html));
    let root = sd
        .get_element_by_id("root")
        .or_else(|| sd.body())
        .or_else(|| sd.document_element())
        .unwrap();
    let link = sd
        .query_selector("a[href]")
        .unwrap()
        .or_else(|| sd.query_selector("a").unwrap())
        .unwrap();
    let target = first_of(&sd, &[".item", ".athing", ".card", "p", "tr", "td", "div"])
        .unwrap_or(root);
    let inner_target = first_of(
        &sd,
        &["#hidden-box", ".meta", ".subtext", ".summary", "p", "td", "span", "a", "div"],
    )
    .unwrap_or(target);

    sd.set_attribute(link, "data-w480", "1").unwrap();
    if sd.has_attribute(link, "title") {
        sd.remove_attribute(link, "title").unwrap();
    }
    sd.class_list_add(target, "w480-cls").unwrap();
    sd.class_list_toggle(target, "w480-tog", Some(true)).unwrap();
    sd.set_style_property(target, "color", "red", None).unwrap();
    let span = sd.create_element("span").unwrap();
    sd.set_attribute(span, "class", "w480-added").unwrap();
    let txt = sd.create_text_node("added text").unwrap();
    sd.append_child(span, txt).unwrap();
    sd.append_child(root, span).unwrap();
    let kids = sd.children(root);
    if kids.len() >= 2 && kids[0] != target && !sd.contains(kids[0], target) {
        sd.append_child(root, kids[0]).unwrap();
    }
    let temp = sd.create_element("i").unwrap();
    sd.append_child(root, temp).unwrap();
    sd.drain().unwrap();
    sd.remove_child(root, temp).unwrap();
    sd.set_text_content(target, "updated text").unwrap();
    sd.drain().unwrap();
    sd.set_inner_html(inner_target, INNER_HTML).unwrap();
    let log = Arc::new(Mutex::new(Vec::<String>::new()));
    let l1 = log.clone();
    sd.add_event_listener(
        root,
        "click",
        Arc::new(move |ev: &ScriptEvent| {
            l1.lock().unwrap().push(format!("root-c:{:?}", ev.event_phase()));
        }),
        AddEventListenerOptions::capture(),
    )
    .unwrap();
    let l2 = log.clone();
    sd.add_event_listener(
        target,
        "click",
        Arc::new(move |ev: &ScriptEvent| {
            l2.lock().unwrap().push(format!("target-b:{:?}", ev.event_phase()));
        }),
        AddEventListenerOptions::default(),
    )
    .unwrap();
    let l3 = log.clone();
    sd.add_event_listener(
        target,
        "click",
        Arc::new(move |_ev: &ScriptEvent| {
            l3.lock().unwrap().push("once".to_string());
        }),
        AddEventListenerOptions::once(),
    )
    .unwrap();
    let l4 = log.clone();
    sd.add_event_listener(
        root,
        "click",
        Arc::new(move |ev: &ScriptEvent| {
            l4.lock().unwrap().push(format!("root-b:{:?}", ev.event_phase()));
        }),
        AddEventListenerOptions::default(),
    )
    .unwrap();
    sd.dispatch_event(target, ScriptEvent::new("click", true, true)).unwrap();
    sd.dispatch_event(target, ScriptEvent::new("click", true, true)).unwrap();
    let fired = log.lock().unwrap().len();
    let stats = sd.drain().unwrap();
    assert!(stats.is_clean(), "drain not clean: {:?}", stats);
    let doc = sd.into_document().unwrap();
    let body = doc.body().or_else(|| doc.document_element()).unwrap();
    (
        norm_snapshot(&doc, body),
        norm_extract(&doc),
        doc.outer_html(doc.document_element().unwrap_or(body)),
        fired,
    )
}

fn run_baseline(html: &str) -> (String, String, String, usize) {
    let mut doc = parse_html(html);
    let root = doc
        .get_element_by_id("root")
        .or_else(|| doc.body())
        .or_else(|| doc.document_element())
        .unwrap();
    let link = doc
        .query_selector("a[href]")
        .unwrap()
        .or_else(|| doc.query_selector("a").unwrap())
        .unwrap();
    let target = first_of_doc(&doc, &[".item", ".athing", ".card", "p", "tr", "td", "div"])
        .unwrap_or(root);
    let inner_target = first_of_doc(
        &doc,
        &["#hidden-box", ".meta", ".subtext", ".summary", "p", "td", "span", "a", "div"],
    )
    .unwrap_or(target);

    doc.set_attribute(link, "data-w480", "1");
    if doc.node(link).and_then(|n| n.get_attr("title")).is_some() {
        doc.remove_attribute(link, "title");
    }
    let existing = doc.node(target).and_then(|n| n.get_attr("class")).map(|s| s.to_string());
    let ch = class_list_change(existing.as_deref(), &ClassListAction::Add("w480-cls".into())).unwrap();
    apply_attr_change(&mut doc, target, "class", ch);
    let existing = doc.node(target).and_then(|n| n.get_attr("class")).map(|s| s.to_string());
    let ch = class_list_change(
        existing.as_deref(),
        &ClassListAction::Toggle { token: "w480-tog".into(), force: Some(true) },
    )
    .unwrap();
    apply_attr_change(&mut doc, target, "class", ch);
    let existing = doc.node(target).and_then(|n| n.get_attr("style")).map(|s| s.to_string());
    let ch = style_change(
        existing.as_deref(),
        &StyleAction::SetProperty {
            property: "color".into(),
            value: "red".into(),
            priority: None,
        },
    )
    .unwrap();
    apply_attr_change(&mut doc, target, "style", ch);
    let span = doc.create_element("span");
    doc.set_attribute(span, "class", "w480-added");
    let txt = doc.create_text("added text");
    doc.append_child(span, txt).unwrap();
    doc.append_child(root, span).unwrap();
    let kids = element_children(&doc, root);
    if kids.len() >= 2 && kids[0] != target && !is_ancestor(&doc, kids[0], target) {
        let first = kids[0];
        doc.remove_child(root, first).unwrap();
        doc.append_child(root, first).unwrap();
    }
    let temp = doc.create_element("i");
    doc.append_child(root, temp).unwrap();
    doc.remove_child(root, temp).unwrap();
    doc.set_text_content(target, "updated text");
    let context = doc.node(inner_target).and_then(|n| n.tag_name()).unwrap_or("div").to_string();
    let frag = parse_html_fragment(INNER_HTML, &context);
    let existing_kids: Vec<NodeId> = doc.children(inner_target).map(|c| c.to_vec()).unwrap_or_default();
    for k in existing_kids {
        let _ = doc.remove_child(inner_target, k);
    }
    let src_html = frag.document_element().unwrap_or(NodeId(0));
    let src_ctx = frag.children(src_html).and_then(|c| c.first().copied()).unwrap_or(NodeId(0));
    let src_kids: Vec<NodeId> = frag.children(src_ctx).map(|c| c.to_vec()).unwrap_or_default();
    for c in src_kids {
        let nc = import_direct(&mut doc, &frag, c);
        doc.append_child(inner_target, nc).unwrap();
    }
    let log = Arc::new(Mutex::new(Vec::<String>::new()));
    let l1 = log.clone();
    doc.add_event_listener_with_options(
        root,
        "click",
        Box::new(move |ev: &dom::Event| {
            l1.lock().unwrap().push(format!("root-c:{:?}", ev.event_phase));
        }),
        true,
    );
    let l2 = log.clone();
    doc.add_event_listener_with_options(
        target,
        "click",
        Box::new(move |ev: &dom::Event| {
            l2.lock().unwrap().push(format!("target-b:{:?}", ev.event_phase));
        }),
        false,
    );
    let l3 = log.clone();
    doc.add_event_listener_with_options(
        target,
        "click",
        Box::new(move |_ev: &dom::Event| {
            l3.lock().unwrap().push("once".to_string());
        }),
        false,
    );
    let l4 = log.clone();
    doc.add_event_listener_with_options(
        root,
        "click",
        Box::new(move |ev: &dom::Event| {
            l4.lock().unwrap().push(format!("root-b:{:?}", ev.event_phase));
        }),
        false,
    );
    doc.dispatch_event(target, dom::Event::new("click", true, true));
    doc.dispatch_event(target, dom::Event::new("click", true, true));
    let fired = log.lock().unwrap().len();
    let body = doc.body().or_else(|| doc.document_element()).unwrap();
    (
        norm_snapshot(&doc, body),
        norm_extract(&doc),
        doc.outer_html(doc.document_element().unwrap_or(body)),
        fired,
    )
}

fn assert_stack_equivalence(html: &str) {
    let (fsnap, fext, fouter, ffired) = run_facade(html);
    let (bsnap, bext, bouter, bfired) = run_baseline(html);
    assert_eq!(fsnap, bsnap, "extraction_snapshot differs from direct baseline");
    assert_eq!(fext, bext, "extract_document differs from direct baseline");
    assert_eq!(fouter, bouter, "outerHTML differs from direct baseline");
    assert_eq!(ffired, 7, "facade event count (once fires once)");
    assert_eq!(bfired, 8, "direct Document has no once semantics");
}

// ---------------------------------------------------------------------------
// 1/2. Full stack equivalence on HN + Next.js-like scripted fixture
// ---------------------------------------------------------------------------

#[test]
fn w480a_full_stack_hn_equivalence() {
    let html = load_hn();
    assert!(html.len() > 10_000);
    assert_stack_equivalence(&html);
}

#[test]
fn w480a_full_stack_nextjs_equivalence() {
    let html = synth_next();
    assert!(html.contains("__NEXT_DATA__"));
    assert!(html.contains("<script"));
    assert_stack_equivalence(&html);
}

// ---------------------------------------------------------------------------
// 3. Node identity + detached nodes
// ---------------------------------------------------------------------------

#[test]
fn w480a_semantics_node_identity_and_detached() {
    let mut sd = ScriptDom::new(parse_html(
        "<html><body><div id='root'><p id='p1' class='a'>one</p><p id='p2'>two</p></div></body></html>",
    ));
    let root = sd.get_element_by_id("root").unwrap();
    let p1 = sd.get_element_by_id("p1").unwrap();
    let p2 = sd.get_element_by_id("p2").unwrap();
    let n1 = sd.node_id(p1).unwrap();
    assert_eq!(sd.handle_for_node(n1), Some(p1), "handle identity is stable");
    assert_eq!(sd.get_element_by_id("p1"), Some(p1));

    // Journal mutation keeps identity.
    sd.set_attribute(p1, "data-x", "1").unwrap();
    sd.drain().unwrap();
    assert_eq!(sd.get_element_by_id("p1"), Some(p1));
    assert_eq!(sd.node_id(p1), Some(n1));

    // Detach: handle still resolves, parent None, not connected.
    sd.remove_child(root, p1).unwrap();
    sd.drain().unwrap();
    assert_eq!(sd.node_id(p1), Some(n1));
    assert_eq!(sd.parent_node(p1), None);
    assert!(!sd.is_connected(p1));
    assert!(sd.is_connected(p2));
    assert_eq!(sd.text_content(p1).as_deref(), Some("one"));

    // Detached node dispatches on itself only (former ancestor not reached).
    let hits = Arc::new(AtomicUsize::new(0));
    let h_root = hits.clone();
    sd.add_event_listener(
        root,
        "ping",
        Arc::new(move |_| {
            h_root.fetch_add(1, Ordering::Relaxed);
        }),
        AddEventListenerOptions::default(),
    )
    .unwrap();
    let h_self = hits.clone();
    sd.add_event_listener(
        p1,
        "ping",
        Arc::new(move |_| {
            h_self.fetch_add(1, Ordering::Relaxed);
        }),
        AddEventListenerOptions::default(),
    )
    .unwrap();
    sd.dispatch_event(p1, ScriptEvent::new("ping", true, false)).unwrap();
    assert_eq!(hits.load(Ordering::Relaxed), 1, "only detached node listener fires");

    // Reattach: same identity, connected again.
    sd.append_child(root, p1).unwrap();
    sd.drain().unwrap();
    assert_eq!(sd.parent_node(p1), Some(root));
    assert!(sd.is_connected(p1));
    assert_eq!(sd.get_element_by_id("p1"), Some(p1));
    sd.dispatch_event(p1, ScriptEvent::new("ping", true, false)).unwrap();
    assert_eq!(hits.load(Ordering::Relaxed), 3, "self + former ancestor now fire");

    // Free + recycle: stale handle fails closed, new handle works.
    let doc = sd.try_document_mut().unwrap();
    let freed = doc.free_node(n1);
    assert!(freed >= 1);
    assert!(matches!(sd.resolve(p1), Err(ScriptDomError::StaleHandle(_))));
    let new_h = sd.create_element("em").unwrap();
    let new_n = sd.node_id(new_h).unwrap();
    assert_eq!(new_n, n1, "arena slot recycled");
    assert!(matches!(sd.resolve(p1), Err(ScriptDomError::StaleHandle(_))));
    assert_eq!(sd.node_id(new_h), Some(new_n));
}

// ---------------------------------------------------------------------------
// 4. Mutation ordering + observers + coalescing
// ---------------------------------------------------------------------------

#[test]
fn w480a_semantics_mutation_ordering() {
    let mut sd = ScriptDom::new(parse_html(
        "<html><body><div id='root'><span id='s'>old</span></div></body></html>",
    ));
    let root = sd.get_element_by_id("root").unwrap();
    let s = sd.get_element_by_id("s").unwrap();
    let obs = sd
        .observe_mutations(
            root,
            MutationObserverInit {
                child_list: true,
                attributes: true,
                character_data: true,
                subtree: true,
                attribute_old_value: true,
                character_data_old_value: false,
                attribute_filter: None,
            },
        )
        .unwrap();

    // Enqueue in order; reads are stale until drain.
    sd.set_attribute(s, "data-a", "1").unwrap();
    sd.set_attribute(s, "data-a", "2").unwrap();
    sd.set_text_content(s, "new").unwrap();
    let extra = sd.create_element("b").unwrap();
    sd.append_child(root, extra).unwrap();
    assert_eq!(sd.get_attribute(s, "data-a"), None, "stale before drain");
    assert_eq!(sd.journal_pending_len(), 4);

    let stats = sd.drain().unwrap();
    assert!(stats.is_clean());
    assert_eq!(stats.applied, 4);
    assert_eq!(sd.get_attribute(s, "data-a").as_deref(), Some("2"));
    assert_eq!(sd.text_content(s).as_deref(), Some("new"));
    assert_eq!(sd.children(root).len(), 2);
    // Dependent structural op requires a drain (arena parent check).
    sd.remove_child(root, extra).unwrap();
    let stats = sd.drain().unwrap();
    assert!(stats.is_clean());
    assert_eq!(stats.applied, 1);
    assert_eq!(sd.children(root).len(), 1);

    let recs = sd.take_mutation_records(obs);
    let kinds: Vec<&MutationType> = recs.iter().map(|r| &r.mutation_type).collect();
    assert_eq!(recs.len(), 6);
    assert!(matches!(kinds[0], MutationType::Attributes));
    assert!(matches!(kinds[1], MutationType::Attributes));
    // element textContent = remove old children + append fresh text node
    assert!(matches!(kinds[2], MutationType::ChildList));
    assert!(matches!(kinds[3], MutationType::ChildList));
    assert!(matches!(kinds[4], MutationType::ChildList));
    assert!(matches!(kinds[5], MutationType::ChildList));
    assert_eq!(recs[0].attribute_name.as_deref(), Some("data-a"));
    assert_eq!(recs[0].old_value, None);
    assert_eq!(recs[1].old_value.as_deref(), Some("1"));
    assert_eq!(recs[2].removed_nodes.len(), 1);
    assert_eq!(recs[3].added_nodes.len(), 1);
    assert_eq!(recs[4].added_nodes.len(), 1);
    assert_eq!(recs[5].removed_nodes.len(), 1);

    // Text-node textContent queues CharacterData.
    let text_child = sd.first_child(s).unwrap();
    sd.set_text_content(text_child, "newer").unwrap();
    sd.drain().unwrap();
    let recs = sd.take_mutation_records(obs);
    assert_eq!(recs.len(), 1);
    assert!(matches!(recs[0].mutation_type, MutationType::CharacterData));
    assert_eq!(sd.text_content(s).as_deref(), Some("newer"));

    // Coalesced batch collapses adjacent same-target attr writes.
    let ops = vec![
        dom::MutationOp::SetAttr {
            target: s,
            name: "data-b".into(),
            value: "x".into(),
        },
        dom::MutationOp::SetAttr {
            target: s,
            name: "data-b".into(),
            value: "y".into(),
        },
    ];
    let out = sd
        .document()
        .journal
        .enqueue_batch(&sd.document(), &ops, dom::BatchMode::Coalesce)
        .unwrap();
    assert_eq!(out.accepted, 1);
    sd.drain().unwrap();
    assert_eq!(sd.get_attribute(s, "data-b").as_deref(), Some("y"));
}

// ---------------------------------------------------------------------------
// 5. Events: capture/bubble/once/stopPropagation/stopImmediate/preventDefault
// ---------------------------------------------------------------------------

#[test]
fn w480a_semantics_events_full() {
    let sd = ScriptDom::new(parse_html(
        "<html><body><div id='root'><div id='mid'><span id='leaf'>x</span></div></div></body></html>",
    ));
    let root = sd.get_element_by_id("root").unwrap();
    let mid = sd.get_element_by_id("mid").unwrap();
    let leaf = sd.get_element_by_id("leaf").unwrap();
    let log = Arc::new(Mutex::new(Vec::<String>::new()));

    let add = |target: WrapperHandle, label: &'static str, opts: AddEventListenerOptions| {
        let l = log.clone();
        sd.add_event_listener(
            target,
            "click",
            Arc::new(move |ev: &ScriptEvent| {
                l.lock().unwrap().push(format!("{label}:{:?}", ev.event_phase()));
            }),
            opts,
        )
        .unwrap()
    };
    add(root, "root-c", AddEventListenerOptions::capture());
    add(mid, "mid-c", AddEventListenerOptions::capture());
    add(leaf, "leaf-b", AddEventListenerOptions::default());
    add(leaf, "leaf-once", AddEventListenerOptions::once());
    add(mid, "mid-b", AddEventListenerOptions::default());
    add(root, "root-b", AddEventListenerOptions::default());

    sd.dispatch_event(leaf, ScriptEvent::new("click", true, true)).unwrap();
    sd.dispatch_event(leaf, ScriptEvent::new("click", true, true)).unwrap();
    let got = log.lock().unwrap().clone();
    assert_eq!(
        got,
        vec![
            "root-c:Capturing",
            "mid-c:Capturing",
            "leaf-b:AtTarget",
            "leaf-once:AtTarget",
            "mid-b:Bubbling",
            "root-b:Bubbling",
            "root-c:Capturing",
            "mid-c:Capturing",
            "leaf-b:AtTarget",
            "mid-b:Bubbling",
            "root-b:Bubbling",
        ]
    );

    // stopPropagation at target: remaining same-node listeners fire, ancestors don't.
    let sd2 = ScriptDom::new(parse_html(
        "<html><body><div id='root'><span id='leaf'>x</span></div></body></html>",
    ));
    let r2 = sd2.get_element_by_id("root").unwrap();
    let l2 = sd2.get_element_by_id("leaf").unwrap();
    let log2 = Arc::new(Mutex::new(Vec::<String>::new()));
    let a = log2.clone();
    sd2.add_event_listener(
        l2,
        "x",
        Arc::new(move |ev: &ScriptEvent| {
            a.lock().unwrap().push("first".into());
            ev.stop_propagation();
        }),
        AddEventListenerOptions::default(),
    )
    .unwrap();
    let b = log2.clone();
    sd2.add_event_listener(
        l2,
        "x",
        Arc::new(move |_ev: &ScriptEvent| {
            b.lock().unwrap().push("second".into());
        }),
        AddEventListenerOptions::default(),
    )
    .unwrap();
    let c = log2.clone();
    sd2.add_event_listener(
        r2,
        "x",
        Arc::new(move |_ev: &ScriptEvent| {
            c.lock().unwrap().push("ancestor".into());
        }),
        AddEventListenerOptions::default(),
    )
    .unwrap();
    sd2.dispatch_event(l2, ScriptEvent::new("x", true, false)).unwrap();
    assert_eq!(*log2.lock().unwrap(), vec!["first", "second"]);

    // stopImmediatePropagation stops remaining same-node listeners.
    let sd3 = ScriptDom::new(parse_html("<html><body><div id='d'>x</div></body></html>"));
    let d = sd3.get_element_by_id("d").unwrap();
    let log3 = Arc::new(Mutex::new(Vec::<String>::new()));
    let a = log3.clone();
    sd3.add_event_listener(
        d,
        "y",
        Arc::new(move |ev: &ScriptEvent| {
            a.lock().unwrap().push("first".into());
            ev.stop_immediate_propagation();
        }),
        AddEventListenerOptions::default(),
    )
    .unwrap();
    let b = log3.clone();
    sd3.add_event_listener(
        d,
        "y",
        Arc::new(move |_ev: &ScriptEvent| {
            b.lock().unwrap().push("second".into());
        }),
        AddEventListenerOptions::default(),
    )
    .unwrap();
    sd3.dispatch_event(d, ScriptEvent::new("y", true, false)).unwrap();
    assert_eq!(*log3.lock().unwrap(), vec!["first"]);

    // preventDefault: cancelable -> false; non-cancelable -> true.
    let ev = ScriptEvent::new("z", true, true);
    ev.prevent_default();
    assert!(ev.default_prevented());
    let ev2 = ScriptEvent::new("z", true, false);
    ev2.prevent_default();
    assert!(!ev2.default_prevented());
    // Non-bubbling event does not reach ancestors.
    let log4 = Arc::new(Mutex::new(Vec::<String>::new()));
    let a = log4.clone();
    sd2.add_event_listener(
        r2,
        "nb",
        Arc::new(move |_ev: &ScriptEvent| {
            a.lock().unwrap().push("ancestor".into());
        }),
        AddEventListenerOptions::default(),
    )
    .unwrap();
    let b = log4.clone();
    sd2.add_event_listener(
        l2,
        "nb",
        Arc::new(move |_ev: &ScriptEvent| {
            b.lock().unwrap().push("leaf".into());
        }),
        AddEventListenerOptions::default(),
    )
    .unwrap();
    sd2.dispatch_event(l2, ScriptEvent::new("nb", false, false)).unwrap();
    assert_eq!(*log4.lock().unwrap(), vec!["leaf"]);
}

// ---------------------------------------------------------------------------
// 6. innerHTML / outerHTML parsing
// ---------------------------------------------------------------------------

#[test]
fn w480a_semantics_inner_html_parsing() {
    let mut sd = ScriptDom::new(parse_html(
        "<html><body><div id='root'><p id='p'>old <b>bold</b></p><div id='box'></div></div></body></html>",
    ));
    let box_el = sd.get_element_by_id("box").unwrap();
    let p = sd.get_element_by_id("p").unwrap();
    let old_child = sd.first_child(p).unwrap();

    sd.set_inner_html(
        box_el,
        "<span class='x' data-k='v'>hi &amp; bye</span><!--c--><ul><li>1</li><li>2</li></ul>",
    )
    .unwrap();
    assert_eq!(
        sd.inner_html(box_el).as_deref(),
        Some("<span class=\"x\" data-k=\"v\">hi &amp; bye</span><!--c--><ul><li>1</li><li>2</li></ul>")
    );
    assert_eq!(sd.text_content(box_el).as_deref(), Some("hi & bye12"));
    let span = sd.query_selector_in(box_el, "span.x").unwrap().unwrap();
    assert_eq!(sd.get_attribute(span, "data-k").as_deref(), Some("v"));
    assert_eq!(sd.query_selector_all_in(box_el, "li").unwrap().len(), 2);

    // Replacing innerHTML removes old children (old handle stays detached).
    sd.set_inner_html(box_el, "<em>new</em>").unwrap();
    assert_eq!(sd.inner_html(box_el).as_deref(), Some("<em>new</em>"));
    assert_eq!(sd.parent_node(span), None);
    assert_eq!(sd.text_content(box_el).as_deref(), Some("new"));

    // outerHTML replaces the node in its parent.
    let em = sd.query_selector_in(box_el, "em").unwrap().unwrap();
    sd.set_outer_html(em, "<strong id='rep'>replaced</strong>").unwrap();
    assert_eq!(sd.inner_html(box_el).as_deref(), Some("<strong id=\"rep\">replaced</strong>"));
    assert_eq!(sd.parent_node(em), None);
    let rep = sd.get_element_by_id("rep").unwrap();
    assert_eq!(sd.text_content(rep).as_deref(), Some("replaced"));

    // Wrong node type fails closed.
    let text = sd.first_child(rep).unwrap();
    assert!(matches!(
        sd.set_inner_html(text, "<b>x</b>"),
        Err(ScriptDomError::WrongNodeType)
    ));

    // Detached element innerHTML works.
    let detached = sd.create_element("div").unwrap();
    sd.set_inner_html(detached, "<i>detached</i>").unwrap();
    assert_eq!(sd.text_content(detached).as_deref(), Some("detached"));
    assert!(!sd.is_connected(detached));

    // Old child of p still detached and resolvable.
    assert_eq!(sd.parent_node(old_child), Some(p));
}

// ---------------------------------------------------------------------------
// 7. Selector parity
// ---------------------------------------------------------------------------

#[test]
fn w480a_semantics_selector_parity() {
    let html = synth_next();
    let mut sd = ScriptDom::new(parse_html(&html));
    let doc = sd.document();

    let sels = [
        "a[href]",
        ".item",
        ".card.item",
        "article.card",
        "#root",
        "div#root.app.shell",
        "main.content > article",
        "article h2 a",
        "tr.row td.c",
        "input[name=q]",
        "a[href^='/post/']",
        "a[href$='/about']",
        "article:nth-child(2n)",
        "article:first-child",
        "span.tag, em",
        "script#__NEXT_DATA__",
    ];
    for sel in sels {
        let via_sd: Vec<NodeId> = sd
            .query_selector_all(sel)
            .unwrap()
            .into_iter()
            .map(|h| sd.node_id(h).unwrap())
            .collect();
        let direct = doc.query_selector_all(sel).unwrap();
        assert_eq!(via_sd, direct, "querySelectorAll parity for {sel}");
        let first_sd = sd.query_selector(sel).unwrap().map(|h| sd.node_id(h).unwrap());
        let first_direct = doc.query_selector(sel).unwrap();
        assert_eq!(first_sd, first_direct, "querySelector parity for {sel}");
    }
    // getElementsBy* parity.
    let tag_sd: Vec<NodeId> = sd
        .get_elements_by_tag_name("article")
        .into_iter()
        .map(|h| sd.node_id(h).unwrap())
        .collect();
    assert_eq!(tag_sd, doc.get_elements_by_tag_name("article"));
    let cls_sd: Vec<NodeId> = sd
        .get_elements_by_class_name("item")
        .into_iter()
        .map(|h| sd.node_id(h).unwrap())
        .collect();
    assert_eq!(cls_sd, doc.get_elements_by_class_name("item"));
    let name_sd: Vec<NodeId> = sd
        .get_elements_by_name("q")
        .into_iter()
        .map(|h| sd.node_id(h).unwrap())
        .collect();
    assert_eq!(name_sd, doc.get_elements_by_name("q"));
    let id_sd: Vec<NodeId> = sd
        .get_elements_by_id("root")
        .into_iter()
        .map(|h| sd.node_id(h).unwrap())
        .collect();
    assert_eq!(id_sd, doc.get_elements_by_id("root"));

    // Element-scoped query.
    let main = sd.query_selector("main.content").unwrap().unwrap();
    let scoped: Vec<NodeId> = sd
        .query_selector_all_in(main, "article")
        .unwrap()
        .into_iter()
        .map(|h| sd.node_id(h).unwrap())
        .collect();
    assert_eq!(scoped.len(), 180);
    assert!(sd.query_selector_in(main, "footer").unwrap().is_none());

    // After journal mutation + drain, parity holds and id index updates.
    let first_article = sd.query_selector("article").unwrap().unwrap();
    sd.set_attribute(first_article, "class", "card renamed").unwrap();
    sd.set_id(first_article, "renamed-id").unwrap();
    sd.drain().unwrap();
    assert_eq!(sd.get_element_by_id("renamed-id"), Some(first_article));
    assert_eq!(sd.query_selector_all(".renamed").unwrap().len(), 1);
    assert_eq!(sd.query_selector_all(".item").unwrap().len(), 179);
    let via_sd: Vec<NodeId> = sd
        .query_selector_all(".renamed")
        .unwrap()
        .into_iter()
        .map(|h| sd.node_id(h).unwrap())
        .collect();
    assert_eq!(via_sd, sd.document().query_selector_all(".renamed").unwrap());
}

// ---------------------------------------------------------------------------
// 8. Generation safety + per-document isolation
// ---------------------------------------------------------------------------

#[test]
fn w480a_semantics_generation_and_isolation() {
    let html = "<html><body><div id='root'><p id='p'>x</p></div></body></html>";
    let mut a = ScriptDom::new(parse_html(html));
    let b = ScriptDom::new(parse_html(html));
    let ha = a.get_element_by_id("p").unwrap();
    let hb = b.get_element_by_id("p").unwrap();
    assert_eq!(ha, hb, "same slot/gen in separate documents");

    // Handles are per-document numeric (slot, generation): a handle minted
    // for a node that exists only in A fails closed in B; releasing in A
    // never affects B's table.
    let extra_a = a.create_element("span").unwrap();
    assert!(matches!(b.resolve(extra_a), Err(ScriptDomError::StaleHandle(_))));
    assert!(a.resolve(extra_a).is_ok());
    assert!(a.document().release_wrapper_handle(ha));
    assert!(b.resolve(hb).is_ok(), "release in A leaves B live");
    let ha = a.get_element_by_id("p").unwrap();

    // Journal isolation.
    a.set_attribute(ha, "data-a", "1").unwrap();
    assert_eq!(a.journal_pending_len(), 1);
    assert_eq!(b.journal_pending_len(), 0);
    a.drain().unwrap();
    assert_eq!(a.get_attribute(ha, "data-a").as_deref(), Some("1"));
    assert_eq!(b.get_attribute(hb, "data-a"), None);

    // Event isolation.
    let hits_a = Arc::new(AtomicUsize::new(0));
    let hits_b = Arc::new(AtomicUsize::new(0));
    let ca = hits_a.clone();
    a.add_event_listener(
        ha,
        "click",
        Arc::new(move |_| {
            ca.fetch_add(1, Ordering::Relaxed);
        }),
        AddEventListenerOptions::default(),
    )
    .unwrap();
    let cb = hits_b.clone();
    b.add_event_listener(
        hb,
        "click",
        Arc::new(move |_| {
            cb.fetch_add(1, Ordering::Relaxed);
        }),
        AddEventListenerOptions::default(),
    )
    .unwrap();
    a.dispatch_event_simple(ha, "click", false, false).unwrap();
    assert_eq!(hits_a.load(Ordering::Relaxed), 1);
    assert_eq!(hits_b.load(Ordering::Relaxed), 0);

    // Teardown A clears A only.
    a.teardown();
    assert_eq!(a.listener_count(), 0);
    assert_eq!(b.listener_count(), 1);
    b.dispatch_event_simple(hb, "click", false, false).unwrap();
    assert_eq!(hits_b.load(Ordering::Relaxed), 1);

    // Stale handle after release + slot reuse.
    let doc_a = a.try_document_mut().unwrap();
    let node = doc_a.resolve_wrapper_handle(ha).unwrap();
    assert!(doc_a.release_wrapper_handle(ha));
    assert!(matches!(a.resolve(ha), Err(ScriptDomError::StaleHandle(_))));
    let new_h = a.create_element("span").unwrap();
    assert_ne!(new_h, ha);
    assert!(matches!(a.resolve(ha), Err(ScriptDomError::StaleHandle(_))));
    assert!(a.resolve(new_h).is_ok());
    let _ = node;
}

// ---------------------------------------------------------------------------
// 9. Epoch invalidation with scan caches
// ---------------------------------------------------------------------------

#[test]
fn w480a_semantics_epoch_scan_cache_invalidation() {
    let mut sd = ScriptDom::new(parse_html(
        "<html><body><div id='root'><p id='p1' class='old' name='n1' data-x='1'>alpha</p><p id='p2' class='old'>beta</p></div></body></html>",
    ));
    let root = sd.get_element_by_id("root").unwrap();
    let p1 = sd.get_element_by_id("p1").unwrap();
    let p2 = sd.get_element_by_id("p2").unwrap();

    // Populate every cache kind.
    assert_eq!(sd.query_selector_all(".old").unwrap().len(), 2);
    assert_eq!(sd.get_elements_by_tag_name("p").len(), 2);
    assert_eq!(sd.get_elements_by_class_name("old").len(), 2);
    assert_eq!(sd.get_elements_by_name("n1").len(), 1);
    assert_eq!(sd.get_elements_by_id("p1").len(), 1);
    let doc = sd.document();
    let root_node = sd.node_id(root).unwrap();
    assert_eq!(doc.text_content_cached(root_node), "alphabeta");
    assert_eq!(doc.attr_scan_cached(root_node, "data-x").len(), 1);
    let st0 = doc.scan_cache_stats();
    let epoch0 = doc.mutation_epoch();
    assert!(st0.builds > 0);
    assert!(st0.selector_cache_entries > 0);

    // Repeated query hits cache (no new build).
    let _ = sd.query_selector_all(".old").unwrap();
    let st1 = sd.document().scan_cache_stats();
    assert_eq!(st1.builds, st0.builds, "repeat query hits cache");
    assert!(st1.hits > st0.hits);

    // Journal mutation + drain bumps epoch and invalidates caches.
    sd.set_attribute(p1, "class", "new").unwrap();
    sd.set_attribute(p1, "data-x", "2").unwrap();
    sd.drain().unwrap();
    let epoch1 = sd.document().mutation_epoch();
    assert_ne!(epoch1, epoch0, "drain bumps mutation_epoch");
    assert_eq!(sd.query_selector_all(".old").unwrap().len(), 1);
    assert_eq!(sd.query_selector_all(".new").unwrap().len(), 1);
    assert_eq!(sd.get_elements_by_class_name("old").len(), 1);
    assert_eq!(sd.get_elements_by_class_name("new").len(), 1);
    let st2 = sd.document().scan_cache_stats();
    assert!(st2.invalidations > st0.invalidations, "cache invalidated on epoch change");
    assert_eq!(st2.epoch, epoch1);

    // Text cache invalidation.
    sd.set_text_content(p2, "gamma").unwrap();
    sd.drain().unwrap();
    assert_eq!(sd.document().text_content_cached(root_node), "alphagamma");
    assert_eq!(sd.text_content(root).as_deref(), Some("alphagamma"));

    // Structural mutation invalidation.
    let extra = sd.create_element("p").unwrap();
    sd.set_attribute(extra, "class", "new").unwrap();
    sd.append_child(root, extra).unwrap();
    sd.drain().unwrap();
    assert_eq!(sd.query_selector_all(".new").unwrap().len(), 2);
    assert_eq!(sd.get_elements_by_tag_name("p").len(), 3);

    // Attr scan cache invalidation.
    let doc = sd.document();
    assert_eq!(doc.attr_scan_cached(root_node, "data-x").len(), 1);
    let vals: Vec<String> = doc
        .attr_scan_cached(root_node, "data-x")
        .iter()
        .map(|(_, v)| v.clone())
        .collect();
    assert_eq!(vals, vec!["2".to_string()]);

    // Direct Document mutation also invalidates (W460A path).
    let p2_node = sd.node_id(p2).unwrap();
    sd.try_document_mut().unwrap().set_attribute(p2_node, "class", "direct");
    assert_eq!(sd.query_selector_all(".direct").unwrap().len(), 1);
    assert_eq!(sd.get_elements_by_class_name("direct").len(), 1);
}

// ---------------------------------------------------------------------------
// 10. No retention plateau over 100k ops
// ---------------------------------------------------------------------------

fn rss_kib() -> u64 {
    let Ok(s) = std::fs::read_to_string("/proc/self/statm") else {
        return 0;
    };
    let pages: u64 = s
        .split_whitespace()
        .nth(1)
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    pages * 4
}

#[test]
fn w480a_retention_plateau_100k() {
    let mut sd = ScriptDom::new(parse_html(
        "<html><body><div id='root'><p id='p1' class='a'>one</p><p id='p2'>two</p></div></body></html>",
    ));
    let root = sd.get_element_by_id("root").unwrap();
    let p1 = sd.get_element_by_id("p1").unwrap();
    let cb: dom::script_dom::ScriptListenerFn = Arc::new(|_| {});
    let churn = sd.create_element("span").unwrap();
    let hnode = sd.create_element("u").unwrap();
    let hnode_id = sd.node_id(hnode).unwrap();

    // Warmup.
    for _ in 0..3 {
        let id = sd
            .add_event_listener(root, "click", cb.clone(), AddEventListenerOptions::default())
            .unwrap();
        sd.dispatch_event_simple(root, "click", false, false).unwrap();
        sd.remove_event_listener(root, "click", id);
        sd.set_attribute(p1, "data-r", "x").unwrap();
        sd.append_child(root, churn).unwrap();
        sd.drain().unwrap();
        sd.remove_child(root, churn).unwrap();
        sd.drain().unwrap();
    }
    let cap_warm = sd.document().journal_snapshot().capacity_entries;
    let live_warm = sd.document().wrapper_live_count();
    let rss_before = rss_kib();

    // 100k ops: 50 rounds x 2000 ops (listener add/dispatch/remove + attr +
    // structural append/remove + handle mint/release).
    let mut total_ops = 0usize;
    for round in 0..50 {
        for i in 0..1000 {
            let id = sd
                .add_event_listener(root, "click", cb.clone(), AddEventListenerOptions::default())
                .unwrap();
            sd.dispatch_event_simple(root, "click", false, false).unwrap();
            sd.remove_event_listener(root, "click", id);
            sd.set_attribute(p1, "data-r", &format!("{round}-{i}")).unwrap();
            total_ops += 4;
        }
        for _ in 0..500 {
            sd.append_child(root, churn).unwrap();
            sd.drain().unwrap();
            sd.remove_child(root, churn).unwrap();
            sd.drain().unwrap();
            total_ops += 2;
        }
        assert_eq!(sd.listener_count(), 0);
        assert_eq!(sd.journal_pending_len(), 0);
        // Handle churn on a dedicated node (not a handle used elsewhere).
        let doc = sd.document();
        for _ in 0..500 {
            let h = doc.ensure_wrapper_handle(hnode_id).unwrap();
            doc.release_wrapper_handle(h);
            total_ops += 2;
        }
        // Restore the dedicated node's handle so live count matches warmup.
        let _ = doc.ensure_wrapper_handle(hnode_id);
    }
    assert!(total_ops >= 100_000, "ran {total_ops} ops");
    let cap_after = sd.document().journal_snapshot().capacity_entries;
    assert!(
        cap_after <= cap_warm.max(2048),
        "journal cap grew {cap_warm} -> {cap_after}"
    );
    assert_eq!(sd.listener_count(), 0);
    assert_eq!(sd.journal_pending_len(), 0);
    assert_eq!(sd.document().wrapper_live_count(), live_warm);
    assert_eq!(sd.children(root).len(), 2, "churn node detached at end");
    let rss_after = rss_kib();
    if rss_before > 0 && rss_after > rss_before {
        assert!(
            rss_after - rss_before < 8 * 1024,
            "RSS grew {} KiB over 100k ops",
            rss_after - rss_before
        );
    }
    // Scan cache stays bounded after churn.
    let _ = sd.query_selector_all(".a").unwrap();
    let st = sd.document().scan_cache_stats();
    assert!(st.approx_bytes < 256 * 1024, "scan cache {} B", st.approx_bytes);
}
