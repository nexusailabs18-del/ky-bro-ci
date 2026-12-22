//! KYVELIX-W466A — ScriptDom facade tests (events, journal, innerHTML,
//! selectors, generation safety, observers, custom elements, retention).

use dom::custom_elements::CustomElementDefinition;
use dom::events::EventPhase;
use dom::mutation::MutationObserverInit;
use dom::node::NodeFlags;
use dom::script_dom::{
    AddEventListenerOptions, ReadyState, ScriptDom, ScriptDomError, ScriptEvent,
};
use dom::shadow::ShadowMode;
use dom::{parse_html, ShadowRoot};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

fn fixture() -> ScriptDom {
    ScriptDom::new(parse_html(
        "<!DOCTYPE html><html><head><title>Test</title></head><body>\
         <div id='root' class='a b'>\
           <p id='p1' class='item'>hello <span id='s1'>world</span></p>\
           <p id='p2' class='item'>second</p>\
         </div></body></html>",
    ))
}

fn log_listener(
    log: Arc<Mutex<Vec<String>>>,
    label: &'static str,
) -> dom::script_dom::ScriptListenerFn {
    Arc::new(move |ev: &ScriptEvent| {
        log.lock().unwrap().push(format!("{}:{:?}", label, ev.event_phase()));
    })
}

#[test]
fn w466a_event_order_capture_target_bubble() {
    let dom = fixture();
    let outer = dom.get_element_by_id("outer").unwrap_or_else(|| {
        // fixture uses id=root; use root as outer
        dom.get_element_by_id("root").unwrap()
    });
    let inner = dom.get_element_by_id("s1").unwrap();
    let log = Arc::new(Mutex::new(Vec::new()));

    dom.add_event_listener(
        outer,
        "click",
        log_listener(log.clone(), "outer-capture"),
        AddEventListenerOptions::capture(),
    )
    .unwrap();
    dom.add_event_listener(
        outer,
        "click",
        log_listener(log.clone(), "outer-bubble"),
        AddEventListenerOptions::default(),
    )
    .unwrap();
    dom.add_event_listener(
        inner,
        "click",
        log_listener(log.clone(), "inner-capture"),
        AddEventListenerOptions::capture(),
    )
    .unwrap();
    dom.add_event_listener(
        inner,
        "click",
        log_listener(log.clone(), "inner-bubble"),
        AddEventListenerOptions::default(),
    )
    .unwrap();

    let ev = ScriptEvent::new("click", true, true);
    let ret = dom.dispatch_event(inner, ev).unwrap();
    assert!(ret);
    let got = log.lock().unwrap().clone();
    assert_eq!(
        got,
        vec![
            "outer-capture:Capturing",
            "inner-capture:AtTarget",
            "inner-bubble:AtTarget",
            "outer-bubble:Bubbling",
        ]
    );
}

#[test]
fn w466a_event_target_current_target_and_phases() {
    let dom = fixture();
    let root = dom.get_element_by_id("root").unwrap();
    let p1 = dom.get_element_by_id("p1").unwrap();
    let s1 = dom.get_element_by_id("s1").unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));

    let seen_c = seen.clone();
    dom.add_event_listener(
        root,
        "x",
        Arc::new(move |ev: &ScriptEvent| {
            seen_c.lock().unwrap().push((
                "root-c",
                ev.target(),
                ev.current_target(),
                ev.event_phase(),
            ));
        }),
        AddEventListenerOptions::capture(),
    )
    .unwrap();
    let seen_t = seen.clone();
    dom.add_event_listener(
        s1,
        "x",
        Arc::new(move |ev: &ScriptEvent| {
            seen_t.lock().unwrap().push((
                "s1-t",
                ev.target(),
                ev.current_target(),
                ev.event_phase(),
            ));
        }),
        AddEventListenerOptions::default(),
    )
    .unwrap();
    let seen_b = seen.clone();
    dom.add_event_listener(
        p1,
        "x",
        Arc::new(move |ev: &ScriptEvent| {
            seen_b.lock().unwrap().push((
                "p1-b",
                ev.target(),
                ev.current_target(),
                ev.event_phase(),
            ));
        }),
        AddEventListenerOptions::default(),
    )
    .unwrap();

    dom.dispatch_event(s1, ScriptEvent::new("x", true, false)).unwrap();
    let got = seen.lock().unwrap().clone();
    assert_eq!(got.len(), 3);
    assert_eq!(got[0].0, "root-c");
    assert_eq!(got[0].1, Some(s1));
    assert_eq!(got[0].2, Some(root));
    assert_eq!(got[0].3, EventPhase::Capturing);
    assert_eq!(got[1].0, "s1-t");
    assert_eq!(got[1].1, Some(s1));
    assert_eq!(got[1].2, Some(s1));
    assert_eq!(got[1].3, EventPhase::AtTarget);
    assert_eq!(got[2].0, "p1-b");
    assert_eq!(got[2].1, Some(s1));
    assert_eq!(got[2].2, Some(p1));
    assert_eq!(got[2].3, EventPhase::Bubbling);
}

#[test]
fn w466a_event_stop_propagation_and_immediate() {
    let dom = fixture();
    let root = dom.get_element_by_id("root").unwrap();
    let s1 = dom.get_element_by_id("s1").unwrap();
    let log = Arc::new(Mutex::new(Vec::new()));

    let l = log.clone();
    dom.add_event_listener(
        root,
        "click",
        Arc::new(move |ev: &ScriptEvent| {
            l.lock().unwrap().push("root-c".to_string());
            ev.stop_propagation();
        }),
        AddEventListenerOptions::capture(),
    )
    .unwrap();
    dom.add_event_listener(
        s1,
        "click",
        log_listener(log.clone(), "s1"),
        AddEventListenerOptions::default(),
    )
    .unwrap();
    dom.dispatch_event(s1, ScriptEvent::new("click", true, true)).unwrap();
    assert_eq!(*log.lock().unwrap(), vec!["root-c"]);

    // stopImmediatePropagation at target stops sibling listeners + bubble.
    let dom2 = fixture();
    let p12 = dom2.get_element_by_id("p1").unwrap();
    let s12 = dom2.get_element_by_id("s1").unwrap();
    let log2 = Arc::new(Mutex::new(Vec::new()));
    let l2 = log2.clone();
    dom2.add_event_listener(
        s12,
        "click",
        Arc::new(move |ev: &ScriptEvent| {
            l2.lock().unwrap().push("first".to_string());
            ev.stop_immediate_propagation();
        }),
        AddEventListenerOptions::default(),
    )
    .unwrap();
    dom2.add_event_listener(
        s12,
        "click",
        log_listener(log2.clone(), "second"),
        AddEventListenerOptions::default(),
    )
    .unwrap();
    dom2.add_event_listener(
        p12,
        "click",
        log_listener(log2.clone(), "parent"),
        AddEventListenerOptions::default(),
    )
    .unwrap();
    dom2.dispatch_event(s12, ScriptEvent::new("click", true, true)).unwrap();
    assert_eq!(*log2.lock().unwrap(), vec!["first"]);
}

#[test]
fn w466a_event_prevent_default() {
    let dom = fixture();
    let root = dom.get_element_by_id("root").unwrap();
    let fired = Arc::new(AtomicUsize::new(0));
    let f = fired.clone();
    dom.add_event_listener(
        root,
        "submit",
        Arc::new(move |ev: &ScriptEvent| {
            f.fetch_add(1, Ordering::Relaxed);
            ev.prevent_default();
        }),
        AddEventListenerOptions::default(),
    )
    .unwrap();
    let ev = ScriptEvent::new("submit", true, true);
    let ret = dom.dispatch_event(root, ev).unwrap();
    assert!(!ret);
    assert_eq!(fired.load(Ordering::Relaxed), 1);

    // Non-cancelable: preventDefault is ignored, dispatchEvent returns true.
    let ev2 = ScriptEvent::new("submit", true, false);
    let ret2 = dom.dispatch_event(root, ev2).unwrap();
    assert!(ret2);
}

#[test]
fn w466a_event_listener_identity_removal_once() {
    let dom = fixture();
    let root = dom.get_element_by_id("root").unwrap();
    let count = Arc::new(AtomicUsize::new(0));
    let c = count.clone();
    let cb: dom::script_dom::ScriptListenerFn = Arc::new(move |_| {
        c.fetch_add(1, Ordering::Relaxed);
    });

    // Same key + capture twice -> same id, fires once.
    let id1 = dom
        .add_event_listener_with_key(root, "click", 7, cb.clone(), AddEventListenerOptions::default())
        .unwrap();
    let id2 = dom
        .add_event_listener_with_key(root, "click", 7, cb.clone(), AddEventListenerOptions::default())
        .unwrap();
    assert_eq!(id1, id2);
    dom.dispatch_event_simple(root, "click", false, false).unwrap();
    assert_eq!(count.load(Ordering::Relaxed), 1);

    // Remove by id.
    assert!(dom.remove_event_listener(root, "click", id1));
    dom.dispatch_event_simple(root, "click", false, false).unwrap();
    assert_eq!(count.load(Ordering::Relaxed), 1);

    // once listener fires once then is removed.
    let once_count = Arc::new(AtomicUsize::new(0));
    let oc = once_count.clone();
    dom.add_event_listener(
        root,
        "once",
        Arc::new(move |_| {
            oc.fetch_add(1, Ordering::Relaxed);
        }),
        AddEventListenerOptions::once(),
    )
    .unwrap();
    dom.dispatch_event_simple(root, "once", false, false).unwrap();
    dom.dispatch_event_simple(root, "once", false, false).unwrap();
    assert_eq!(once_count.load(Ordering::Relaxed), 1);

    // Remove by key.
    let key_count = Arc::new(AtomicUsize::new(0));
    let kc = key_count.clone();
    dom.add_event_listener_with_key(
        root,
        "key",
        99,
        Arc::new(move |_| {
            kc.fetch_add(1, Ordering::Relaxed);
        }),
        AddEventListenerOptions::default(),
    )
    .unwrap();
    assert!(dom.remove_event_listener_by_key(root, "key", 99, false));
    dom.dispatch_event_simple(root, "key", false, false).unwrap();
    assert_eq!(key_count.load(Ordering::Relaxed), 0);
}

#[test]
fn w466a_event_removed_during_dispatch_and_added_during_dispatch() {
    let dom = fixture();
    let root = dom.get_element_by_id("root").unwrap();
    let log = Arc::new(Mutex::new(Vec::new()));
    let second_id = Arc::new(Mutex::new(None::<dom::script_dom::ListenerId>));

    // First listener removes the second listener and adds a third during
    // dispatch. The second must not fire; the third must not fire in this
    // dispatch (snapshot) but fires on the next dispatch.
    let l = log.clone();
    let sid = second_id.clone();
    let dom_c = dom.clone();
    dom.add_event_listener(
        root,
        "click",
        Arc::new(move |_| {
            l.lock().unwrap().push("first".to_string());
            if let Some(id) = *sid.lock().unwrap() {
                dom_c.remove_event_listener(root, "click", id);
            }
            let l3 = l.clone();
            let _ = dom_c.add_event_listener(
                root,
                "click",
                Arc::new(move |_| {
                    l3.lock().unwrap().push("third".to_string());
                }),
                AddEventListenerOptions::default(),
            );
        }),
        AddEventListenerOptions::default(),
    )
    .unwrap();
    let l2 = log.clone();
    let id2 = dom
        .add_event_listener(
            root,
            "click",
            Arc::new(move |_| {
                l2.lock().unwrap().push("second".to_string());
            }),
            AddEventListenerOptions::default(),
        )
        .unwrap();
    *second_id.lock().unwrap() = Some(id2);

    dom.dispatch_event_simple(root, "click", false, false).unwrap();
    assert_eq!(*log.lock().unwrap(), vec!["first"]);
    dom.dispatch_event_simple(root, "click", false, false).unwrap();
    assert_eq!(*log.lock().unwrap(), vec!["first", "first", "third"]);

    // Self-removal during dispatch: listener still fires once, then is gone.
    let dom3 = fixture();
    let root3 = dom3.get_element_by_id("root").unwrap();
    let count = Arc::new(AtomicUsize::new(0));
    let c = count.clone();
    let id_holder = Arc::new(Mutex::new(None::<dom::script_dom::ListenerId>));
    let ih = id_holder.clone();
    let dom3_c = dom3.clone();
    let id = dom3
        .add_event_listener(
            root3,
            "click",
            Arc::new(move |_| {
                c.fetch_add(1, Ordering::Relaxed);
                if let Some(id) = *ih.lock().unwrap() {
                    dom3_c.remove_event_listener(root3, "click", id);
                }
            }),
            AddEventListenerOptions::default(),
        )
        .unwrap();
    *id_holder.lock().unwrap() = Some(id);
    dom3.dispatch_event_simple(root3, "click", false, false).unwrap();
    dom3.dispatch_event_simple(root3, "click", false, false).unwrap();
    assert_eq!(count.load(Ordering::Relaxed), 1);
}

#[test]
fn w466a_event_detached_and_shadow_boundary() {
    let mut dom = fixture();
    let detached = dom.create_element("div").unwrap();
    let fired = Arc::new(AtomicUsize::new(0));
    let f = fired.clone();
    dom.add_event_listener(
        detached,
        "click",
        Arc::new(move |_| {
            f.fetch_add(1, Ordering::Relaxed);
        }),
        AddEventListenerOptions::default(),
    )
    .unwrap();
    dom.dispatch_event_simple(detached, "click", true, true).unwrap();
    assert_eq!(fired.load(Ordering::Relaxed), 1);

    // Shadow boundary stub: non-composed event stops at SHADOW_HOST node.
    let host = dom.get_element_by_id("root").unwrap();
    let host_node = dom.node_id(host).unwrap();
    let shadow_node = {
        let doc = dom.try_document_mut().unwrap();
        let mut sr = ShadowRoot::new(host_node, ShadowMode::Open);
        sr.attach_shadow(doc, host_node)
    };
    let shadow_handle = dom.handle_for_node(shadow_node).unwrap();
    let inner = dom.create_element("span").unwrap();
    dom.append_child(shadow_handle, inner).unwrap();
    dom.drain().unwrap();

    let host_hits = Arc::new(AtomicUsize::new(0));
    let hh = host_hits.clone();
    dom.add_event_listener(
        host,
        "click",
        Arc::new(move |_| {
            hh.fetch_add(1, Ordering::Relaxed);
        }),
        AddEventListenerOptions::default(),
    )
    .unwrap();
    // non-composed: host must not see it
    dom.dispatch_event(inner, ScriptEvent::new("click", true, true))
        .unwrap();
    assert_eq!(host_hits.load(Ordering::Relaxed), 0);
    // composed: host sees it
    dom.dispatch_event(
        inner,
        ScriptEvent::new("click", true, true).with_composed(true),
    )
    .unwrap();
    assert_eq!(host_hits.load(Ordering::Relaxed), 1);
}

#[test]
fn w466a_event_per_document_isolation_and_teardown() {
    let dom1 = fixture();
    let dom2 = fixture();
    let root1 = dom1.get_element_by_id("root").unwrap();
    let root2 = dom2.get_element_by_id("root").unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let h = hits.clone();
    dom1.add_event_listener(
        root1,
        "click",
        Arc::new(move |_| {
            h.fetch_add(1, Ordering::Relaxed);
        }),
        AddEventListenerOptions::default(),
    )
    .unwrap();
    dom2.dispatch_event_simple(root2, "click", false, false).unwrap();
    assert_eq!(hits.load(Ordering::Relaxed), 0);
    dom1.dispatch_event_simple(root1, "click", false, false).unwrap();
    assert_eq!(hits.load(Ordering::Relaxed), 1);
    assert_eq!(dom1.listener_count(), 1);
    assert_eq!(dom2.listener_count(), 0);

    dom1.teardown();
    assert_eq!(dom1.listener_count(), 0);
    dom1.dispatch_event_simple(root1, "click", false, false).unwrap();
    assert_eq!(hits.load(Ordering::Relaxed), 1);
}

#[test]
fn w466a_event_handler_properties() {
    let dom = fixture();
    let root = dom.get_element_by_id("root").unwrap();
    let log = Arc::new(Mutex::new(Vec::new()));
    let l = log.clone();
    let id = dom
        .set_event_handler_property(
            root,
            "onclick",
            Some(Arc::new(move |_| {
                l.lock().unwrap().push("handler1".to_string());
            })),
        )
        .unwrap();
    assert!(id.is_some());
    assert_eq!(dom.event_handler_property(root, "onclick"), id);
    dom.dispatch_event_simple(root, "click", false, false).unwrap();
    assert_eq!(*log.lock().unwrap(), vec!["handler1"]);

    // Replace handler in place (same id, new callback).
    let l2 = log.clone();
    let id2 = dom
        .set_event_handler_property(
            root,
            "onclick",
            Some(Arc::new(move |_| {
                l2.lock().unwrap().push("handler2".to_string());
            })),
        )
        .unwrap();
    assert_eq!(id, id2);
    dom.dispatch_event_simple(root, "click", false, false).unwrap();
    assert_eq!(*log.lock().unwrap(), vec!["handler1", "handler2"]);

    // Clear handler.
    let cleared = dom.set_event_handler_property(root, "onclick", None).unwrap();
    assert!(cleared.is_none());
    assert!(dom.event_handler_property(root, "onclick").is_none());
    dom.dispatch_event_simple(root, "click", false, false).unwrap();
    assert_eq!(*log.lock().unwrap(), vec!["handler1", "handler2"]);
}

#[test]
fn w466a_mutation_journal_apply_and_read_your_writes() {
    let mut dom = fixture();
    let root = dom.get_element_by_id("root").unwrap();
    let p1 = dom.get_element_by_id("p1").unwrap();
    let p2 = dom.get_element_by_id("p2").unwrap();
    let new_child = dom.create_element("em").unwrap();
    let new_child2 = dom.create_element("strong").unwrap();

    dom.set_attribute(p1, "data-x", "1").unwrap();
    dom.remove_attribute(p1, "class").unwrap();
    dom.set_text_content(p2, "changed").unwrap();
    dom.class_list_add(p1, "c").unwrap();
    dom.class_list_remove(p1, "a").unwrap();
    dom.set_style_property(p1, "color", "red", None).unwrap();
    dom.set_style_property(p1, "margin", "1px", Some("important")).unwrap();
    dom.append_child(root, new_child).unwrap();
    dom.insert_before(root, new_child2, Some(p2)).unwrap();
    dom.remove_child(root, p1).unwrap();

    assert!(dom.journal_pending_len() > 0);
    // Before drain, arena reads are stale (journal not applied yet).
    assert_eq!(dom.get_attribute(p1, "data-x"), None);
    assert_eq!(dom.text_content(p2).unwrap(), "second");

    let stats = dom.drain().unwrap();
    assert!(stats.applied > 0);
    assert_eq!(dom.journal_pending_len(), 0);
    assert_eq!(dom.get_attribute(p1, "data-x").as_deref(), Some("1"));
    assert_eq!(dom.class_name(p1), "c");
    assert_eq!(dom.text_content(p2).as_deref(), Some("changed"));
    assert_eq!(dom.get_style_property(p1, "color").as_deref(), Some("red"));
    assert_eq!(dom.get_style_property(p1, "margin").as_deref(), Some("1px"));
    assert_eq!(dom.parent_node(p1), None);
    let kids = dom.children(root);
    assert_eq!(kids.len(), 3);
    assert_eq!(kids[0], new_child2);
    assert_eq!(kids[1], p2);
    assert_eq!(kids[2], new_child);

    // replaceChild: replace p2 with new_child (already child -> move).
    dom.replace_child(root, new_child, p2).unwrap();
    dom.drain().unwrap();
    let kids = dom.children(root);
    assert_eq!(kids.len(), 2);
    assert_eq!(kids[0], new_child2);
    assert_eq!(kids[1], new_child);
    assert_eq!(dom.parent_node(p2), None);

    // Shared Arc: drain returns SharedDocument; static drain_document works.
    let arc = Arc::new(parse_html("<html><body><div id='x'></div></body></html>"));
    let shared = ScriptDom::from_arc(arc.clone());
    let x = shared.get_element_by_id("x").unwrap();
    shared.set_attribute(x, "data-y", "2").unwrap();
    let mut shared_mut = shared.clone();
    assert_eq!(shared_mut.drain(), Err(ScriptDomError::SharedDocument));
    drop(shared);
    drop(shared_mut);
    let mut arc_mut = arc;
    let doc_mut = Arc::get_mut(&mut arc_mut).unwrap();
    let stats = ScriptDom::drain_document(doc_mut);
    assert!(stats.applied >= 1);
    assert_eq!(
        doc_mut
            .node(doc_mut.get_element_by_id("x").unwrap())
            .unwrap()
            .get_attr("data-y"),
        Some("2")
    );
}

#[test]
fn w466a_inner_html_outer_html_and_visibility() {
    let mut dom = fixture();
    let root = dom.get_element_by_id("root").unwrap();
    dom.set_inner_html(
        root,
        "<p class='x'>hi <b>bold</b></p><!--c--><span data-a='1'>s</span>",
    )
    .unwrap();
    let html = dom.inner_html(root).unwrap();
    assert!(html.contains("<p class=\"x\">hi <b>bold</b></p>"), "{html}");
    assert!(html.contains("<!--c-->"), "{html}");
    assert!(html.contains("<span data-a=\"1\">s</span>"), "{html}");
    assert_eq!(dom.text_content(root).as_deref(), Some("hi bolds"));
    let p = dom.query_selector(".x").unwrap().unwrap();
    assert_eq!(dom.tag_name(p).as_deref(), Some("P"));
    assert_eq!(dom.local_name(p).as_deref(), Some("p"));
    assert_eq!(dom.node_type(p), Some(1));
    let span = dom.query_selector("span").unwrap().unwrap();
    assert_eq!(dom.get_attribute(span, "data-a").as_deref(), Some("1"));

    // outerHTML replaces the node in its parent; old handle stays detached.
    dom.set_outer_html(p, "<em>replaced</em>").unwrap();
    assert_eq!(dom.parent_node(p), None);
    assert_eq!(dom.text_content(p).as_deref(), Some("hi bold"));
    let em = dom.query_selector("em").unwrap().unwrap();
    assert_eq!(dom.text_content(em).as_deref(), Some("replaced"));
    assert!(dom.outer_html(em).unwrap().contains("<em>replaced</em>"));

    // innerText (visible-only) vs textContent (all text).
    dom.set_inner_html(
        root,
        "<span style='display:none'>hidden</span><span>visible</span>",
    )
    .unwrap();
    assert_eq!(dom.text_content(root).as_deref(), Some("hiddenvisible"));
    assert_eq!(dom.inner_text(root).as_deref(), Some("visible"));

    // innerText setter goes through the journal.
    dom.set_inner_text(root, "plain").unwrap();
    dom.drain().unwrap();
    assert_eq!(dom.text_content(root).as_deref(), Some("plain"));
}

#[test]
fn w466a_selector_parity_and_element_scoped() {
    let mut dom = fixture();
    let doc = dom.document();
    let selectors = [
        "p",
        ".item",
        "#p1",
        "div > p",
        "p span",
        "p:first-child",
        "[data-x]",
        "p, span",
    ];
    for sel in selectors {
        let expected: Vec<dom::WrapperHandle> = doc
            .query_selector_all(sel)
            .unwrap()
            .into_iter()
            .map(|n| doc.ensure_wrapper_handle(n).unwrap())
            .collect();
        let got = dom.query_selector_all(sel).unwrap();
        assert_eq!(got, expected, "selector {sel}");
        let first = doc
            .query_selector(sel)
            .unwrap()
            .and_then(|n| doc.ensure_wrapper_handle(n));
        assert_eq!(dom.query_selector(sel).unwrap(), first, "first {sel}");
    }
    assert!(matches!(
        dom.query_selector("["),
        Err(ScriptDomError::Selector(_))
    ));

    // getElementsBy* parity.
    for tag in ["p", "span", "div", "*"] {
        let expected: Vec<dom::WrapperHandle> = doc
            .get_elements_by_tag_name(tag)
            .into_iter()
            .map(|n| doc.ensure_wrapper_handle(n).unwrap())
            .collect();
        assert_eq!(dom.get_elements_by_tag_name(tag), expected, "tag {tag}");
    }
    let expected: Vec<dom::WrapperHandle> = doc
        .get_elements_by_class_name("item")
        .into_iter()
        .map(|n| doc.ensure_wrapper_handle(n).unwrap())
        .collect();
    assert_eq!(dom.get_elements_by_class_name("item"), expected);
    assert_eq!(dom.get_elements_by_id("p1").len(), 1);
    assert_eq!(dom.get_element_by_id("p1"), Some(dom.get_elements_by_id("p1")[0]));

    // Element-scoped queries exclude the root itself.
    let root = dom.get_element_by_id("root").unwrap();
    let scoped = dom.query_selector_all_in(root, "p").unwrap();
    assert_eq!(scoped.len(), 2);
    assert_eq!(dom.query_selector_in(root, "span").unwrap(), dom.get_element_by_id("s1"));
    assert_eq!(dom.get_elements_by_tag_name_in(root, "p").len(), 2);
    assert_eq!(dom.get_elements_by_class_name_in(root, "item").len(), 2);
    assert_eq!(dom.get_elements_by_id_in(root, "p1").len(), 1);

    // getElementById reflects id mutations after drain (scan index).
    let p2 = dom.get_element_by_id("p2").unwrap();
    dom.set_attribute(p2, "id", "renamed").unwrap();
    dom.drain().unwrap();
    assert_eq!(dom.get_element_by_id("renamed"), Some(p2));
    assert_eq!(dom.get_element_by_id("p2"), None);
}

#[test]
fn w466a_generation_safety_and_detached_nodes() {
    let mut dom = fixture();
    let root = dom.get_element_by_id("root").unwrap();
    let p1 = dom.get_element_by_id("p1").unwrap();

    // Detached node keeps handle identity.
    dom.remove_child(root, p1).unwrap();
    dom.drain().unwrap();
    assert_eq!(dom.parent_node(p1), None);
    assert_eq!(dom.text_content(p1).as_deref(), Some("hello world"));
    assert!(dom.set_attribute(p1, "data-d", "1").is_ok());
    dom.drain().unwrap();
    assert_eq!(dom.get_attribute(p1, "data-d").as_deref(), Some("1"));

    // Released handle fails closed.
    let doc = dom.document();
    assert!(doc.release_wrapper_handle(p1));
    assert_eq!(dom.node_id(p1), None);
    assert_eq!(dom.get_attribute(p1, "data-d"), None);
    assert!(matches!(
        dom.set_attribute(p1, "x", "y"),
        Err(ScriptDomError::StaleHandle(_))
    ));
    assert!(matches!(
        dom.dispatch_event_simple(p1, "click", false, false),
        Err(ScriptDomError::StaleHandle(_))
    ));

    // free_node bumps arena generation; recycled slot yields a new handle.
    let temp = dom.create_element("div").unwrap();
    let temp_node = dom.node_id(temp).unwrap();
    {
        let doc_mut = dom.try_document_mut().unwrap();
        doc_mut.free_node(temp_node);
    }
    assert_eq!(dom.node_id(temp), None);
    let recycled = dom.create_element("div").unwrap();
    assert_ne!(recycled, temp);
    assert_eq!(dom.node_id(temp), None);
    assert!(dom.node_id(recycled).is_some());
    assert!(dom.set_attribute(recycled, "ok", "1").is_ok());
}

#[test]
fn w466a_mutation_observer_hooks() {
    let mut dom = fixture();
    let root = dom.get_element_by_id("root").unwrap();
    let p1 = dom.get_element_by_id("p1").unwrap();
    let opts = MutationObserverInit {
        child_list: true,
        attributes: true,
        character_data: true,
        subtree: true,
        attribute_old_value: true,
        character_data_old_value: true,
        attribute_filter: None,
    };
    let obs = dom.observe_mutations(root, opts).unwrap();
    assert_eq!(dom.observer_count(), 1);

    dom.set_attribute(p1, "data-o", "v").unwrap();
    let child = dom.create_element("i").unwrap();
    dom.append_child(root, child).unwrap();
    let s1 = dom.get_element_by_id("s1").unwrap();
    let text_node = dom.first_child(s1).unwrap();
    dom.set_text_content(text_node, "new-text").unwrap();
    dom.set_text_content(p1, "new").unwrap();
    dom.drain().unwrap();

    let records = dom.take_mutation_records(obs);
    assert!(records.iter().any(|r| matches!(
        r.mutation_type,
        dom::mutation::MutationType::Attributes
    )));
    assert!(records.iter().any(|r| matches!(
        r.mutation_type,
        dom::mutation::MutationType::ChildList
    )));
    assert!(records.iter().any(|r| matches!(
        r.mutation_type,
        dom::mutation::MutationType::CharacterData
    )));
    let attr_rec = records
        .iter()
        .find(|r| matches!(r.mutation_type, dom::mutation::MutationType::Attributes))
        .unwrap();
    assert_eq!(attr_rec.attribute_name.as_deref(), Some("data-o"));
    assert_eq!(attr_rec.old_value, None);

    assert!(dom.disconnect_observer(obs));
    assert_eq!(dom.observer_count(), 0);
    dom.set_attribute(p1, "data-o", "v2").unwrap();
    dom.drain().unwrap();
    assert!(dom.take_mutation_records(obs).is_empty());
}

#[test]
fn w466a_custom_element_stub() {
    let mut dom = fixture();
    let def = CustomElementDefinition {
        name: "my-el".to_string(),
        constructor: "MyEl".to_string(),
        extends: None,
        observed_attributes: vec!["data-x".to_string()],
        disabled: false,
    };
    dom.define_custom_element("my-el", def.clone()).unwrap();
    assert!(dom.define_custom_element("my-el", def).is_err());
    assert!(dom.custom_element_definition("my-el").is_some());
    let el = dom.create_element("my-el").unwrap();
    assert_eq!(dom.pending_custom_element_upgrades(), 1);
    let n = dom.process_custom_element_upgrades().unwrap();
    assert_eq!(n, 1);
    assert_eq!(dom.pending_custom_element_upgrades(), 0);
    let node = dom.node_id(el).unwrap();
    assert!(dom
        .document()
        .arena
        .flags(node)
        .contains(NodeFlags::CUSTOM_ELEMENT));
    // Invalid name (no dash) rejected.
    let bad = CustomElementDefinition {
        name: "bad".to_string(),
        constructor: "Bad".to_string(),
        extends: None,
        observed_attributes: Vec::new(),
        disabled: false,
    };
    assert!(dom.define_custom_element("bad", bad).is_err());
}

#[test]
fn w466a_document_basics() {
    let mut dom = fixture();
    assert_eq!(dom.title(), "Test");
    dom.set_title("New Title").unwrap();
    assert_eq!(dom.title(), "New Title");
    dom.drain().unwrap();
    assert_eq!(dom.document().title(), "New Title");
    let title_el = dom
        .query_selector("title")
        .unwrap()
        .expect("title element");
    assert_eq!(dom.text_content(title_el).as_deref(), Some("New Title"));

    assert_eq!(dom.ready_state(), "loading");
    dom.set_ready_state(ReadyState::Interactive);
    assert_eq!(dom.ready_state(), "interactive");
    assert!(dom.set_ready_state_str("complete"));
    assert_eq!(dom.ready_state(), "complete");
    assert!(!dom.set_ready_state_str("bogus"));

    dom.set_url("https://example.com/a/b").unwrap();
    assert_eq!(dom.url(), "https://example.com/a/b");
    assert_eq!(
        dom.resolve_url("../c").as_deref(),
        Some("https://example.com/c")
    );

    assert_eq!(dom.cookie(), "");
    dom.set_cookie("a=1; Path=/").unwrap();
    dom.set_cookie("b=2").unwrap();
    assert_eq!(dom.cookie(), "a=1; b=2");
    dom.set_cookie("a=3").unwrap();
    assert_eq!(dom.cookie(), "a=3; b=2");
    assert!(dom.set_cookie("noequals").is_err());
    dom.clear_cookies();
    assert_eq!(dom.cookie(), "");
}

#[test]
fn w466a_retention_plateau() {
    let mut dom = fixture();
    let root = dom.get_element_by_id("root").unwrap();
    let p1 = dom.get_element_by_id("p1").unwrap();
    let cb: dom::script_dom::ScriptListenerFn = Arc::new(|_| {});

    // Warmup.
    for _ in 0..3 {
        let id = dom
            .add_event_listener(root, "click", cb.clone(), AddEventListenerOptions::default())
            .unwrap();
        dom.dispatch_event_simple(root, "click", false, false).unwrap();
        dom.remove_event_listener(root, "click", id);
        dom.set_attribute(p1, "data-r", "x").unwrap();
        dom.drain().unwrap();
    }
    let cap_after_warm = dom.document().journal_snapshot().capacity_entries;
    let rss_before = rss_kib();

    for round in 0..50 {
        for i in 0..1000 {
            let id = dom
                .add_event_listener(
                    root,
                    "click",
                    cb.clone(),
                    AddEventListenerOptions::default(),
                )
                .unwrap();
            dom.dispatch_event_simple(root, "click", false, false).unwrap();
            dom.remove_event_listener(root, "click", id);
            dom.set_attribute(p1, "data-r", &format!("{round}-{i}")).unwrap();
        }
        dom.drain().unwrap();
        assert_eq!(dom.listener_count(), 0);
        assert_eq!(dom.journal_pending_len(), 0);
    }
    let cap_after = dom.document().journal_snapshot().capacity_entries;
    assert!(cap_after <= cap_after_warm.max(2048), "journal cap {cap_after} vs {cap_after_warm}");
    let rss_after = rss_kib();
    if rss_before > 0 && rss_after > rss_before {
        assert!(
            rss_after - rss_before < 8 * 1024,
            "RSS grew {} KiB",
            rss_after - rss_before
        );
    }

    // Wrapper handle churn plateaus (live count returns to baseline).
    let churn_handle = dom.create_element("div").unwrap();
    let churn_node = dom.node_id(churn_handle).unwrap();
    let doc = dom.document();
    doc.release_wrapper_handle(churn_handle);
    let baseline = doc.wrapper_live_count();
    for _ in 0..100 {
        for _ in 0..1000 {
            let h = doc.ensure_wrapper_handle(churn_node).unwrap();
            doc.release_wrapper_handle(h);
        }
    }
    assert_eq!(doc.wrapper_live_count(), baseline);
}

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
