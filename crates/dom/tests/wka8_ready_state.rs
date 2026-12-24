//! KYVELIX-WKA8 — `document.readyState` lifecycle contract.
//!
//! WKA7 flagged `nextjs.org` as "readyState stuck at interactive, 70 chars
//! where the DOM has 4,294". The measurement in WKA8 showed the state machine
//! is NOT the cause (the page reaches `complete`; the 70 chars are the Next.js
//! *global-error* page rendered by the client), but the lifecycle contract had
//! no dom-level pin, so a regression there would be invisible. These tests pin
//! the four shapes the wave asked for:
//!
//! 1. a plain page,
//! 2. a page with a slow external script (the driver must not advance to
//!    `interactive` while the script is still in flight),
//! 3. a page whose script never calls anything (no spontaneous transition),
//! 4. a Next.js-shaped page (`__NEXT_DATA__` + hydration script) — the
//!    lifecycle completes and the extraction text is the SSR text, never the
//!    JSON/script payload (W760A).
//!
//! The dom crate is the *state holder*: `loading → interactive → complete` is
//! driven by the embedder (DCL / load), so these tests assert the forward
//! transitions, that parsing alone never leaves `loading`, and that teardown
//! resets the state to `loading` (navigation).

use dom::script_dom::{ReadyState, ScriptDom};
use dom::{extract_document_compact, parse_html, NativeExtractOptions};

fn plain_page() -> ScriptDom {
    ScriptDom::new(parse_html(
        "<!DOCTYPE html><html><head><title>Plain</title></head>\
         <body><h1>Plain heading</h1><p>Plain paragraph.</p></body></html>",
    ))
}

fn drive_lifecycle(dom: &ScriptDom) {
    // html spec "the end": DCL (interactive) then the load task (complete).
    dom.set_ready_state(ReadyState::Interactive);
    dom.set_ready_state(ReadyState::Complete);
}

#[test]
fn wka8_plain_page_loading_interactive_complete() {
    let mut dom = plain_page();
    assert_eq!(dom.ready_state(), "loading");
    // Parsing alone must not advance the state.
    dom.drain().unwrap();
    assert_eq!(dom.ready_state(), "loading");

    dom.set_ready_state(ReadyState::Interactive);
    assert_eq!(dom.ready_state(), "interactive");
    assert!(dom.set_ready_state_str("complete"));
    assert_eq!(dom.ready_state(), "complete");
    // Unknown names are rejected and leave the state untouched.
    assert!(!dom.set_ready_state_str("bogus"));
    assert_eq!(dom.ready_state(), "complete");
}

#[test]
fn wka8_slow_external_script_keeps_loading_until_settled() {
    // A classic blocking script before the body content: the parser stops at
    // the script, so the document stays `loading` for the whole fetch. The
    // dom crate has no subresource timer of its own — the embedder owns the
    // transition — so the invariant to pin is "nothing advances it".
    let mut dom = ScriptDom::new(parse_html(
        "<!DOCTYPE html><html><head><title>Slow</title>\
         <script src=\"/slow.js\"></script></head>\
         <body><p id='after'>after the slow script</p></body></html>",
    ));
    assert_eq!(dom.ready_state(), "loading");
    // A slow script that mutates the DOM before it settles must not flip the
    // readiness: drain (the mutation journal) is not a lifecycle event.
    let after = dom.get_element_by_id("after").expect("body content parsed");
    dom.set_attribute(after, "data-slow", "1").unwrap();
    dom.drain().unwrap();
    assert_eq!(dom.ready_state(), "loading");
    // Only the DCL / load lanes advance it.
    drive_lifecycle(&dom);
    assert_eq!(dom.ready_state(), "complete");
}

#[test]
fn wka8_script_that_calls_nothing_never_advances_state() {
    // Inline script with no document.write/close and no readyState write: the
    // engine must not treat script execution as a lifecycle signal.
    let mut dom = ScriptDom::new(parse_html(
        "<!DOCTYPE html><html><head><title>Idle</title></head><body>\
         <p>idle body</p>\
         <script>var unused = 1 + 1;</script>\
         </body></html>",
    ));
    assert_eq!(dom.ready_state(), "loading");
    dom.drain().unwrap();
    assert_eq!(dom.ready_state(), "loading");
    drive_lifecycle(&dom);
    assert_eq!(dom.ready_state(), "complete");
}

#[test]
fn wka8_nextjs_shaped_page_lifecycle_and_text() {
    // The Next.js app-router shape: SSR body text + a `__NEXT_DATA__` JSON
    // script + a hydration script. The lifecycle must complete and the
    // extraction text must be the SSR text only (W760A: script source and
    // JSON payloads never leak into `text`).
    let html = "<!DOCTYPE html><html><head><title>Next.js fixture</title></head><body>\
        <div id=\"__next\"><h1>The framework for building agents</h1>\
        <p>Frameworks: Svelte, Nuxt, Nitro.</p></div>\
        <script id=\"__NEXT_DATA__\" type=\"application/json\">\
        {\"props\":{\"pageProps\":{\"marker\":\"PAYLOAD_MARKER_8\"}},\"page\":\"/\"}</script>\
        <script>self.__next_f=self.__next_f||[];self.__next_f.push([1,\"hydration\"]);\
        document.getElementById('__next').setAttribute('data-hydrated','1');</script>\
        </body></html>";
    let mut dom = ScriptDom::new(parse_html(html));
    assert_eq!(dom.ready_state(), "loading");

    // The embedder runs the page scripts (classic inline), then the DCL/load
    // lanes. The script's DOM mutation is journaled, not a lifecycle signal.
    let next = dom.get_element_by_id("__next").expect("SSR root");
    dom.set_attribute(next, "data-hydrated", "1").unwrap();
    dom.drain().unwrap();
    assert_eq!(dom.ready_state(), "loading");

    drive_lifecycle(&dom);
    assert_eq!(dom.ready_state(), "complete");

    // `__NEXT_DATA__` is present and readable through the DOM …
    let data = dom
        .get_element_by_id("__NEXT_DATA__")
        .expect("__NEXT_DATA__ script");
    let payload = dom.text_content(data).unwrap_or_default();
    assert!(payload.contains("PAYLOAD_MARKER_8"));

    // … and the extraction text is the SSR text, never the payload/script.
    let ext = extract_document_compact(dom.document(), &NativeExtractOptions::default())
        .expect("extraction")
        .to_owned_extraction();
    let text = ext.text.as_str();
    assert!(
        text.contains("The framework for building agents"),
        "SSR text missing: {text:?}"
    );
    assert!(text.contains("Svelte, Nuxt, Nitro"), "body text: {text:?}");
    assert!(
        !text.contains("PAYLOAD_MARKER_8"),
        "__NEXT_DATA__ payload leaked into text: {text:?}"
    );
    assert!(
        !text.contains("__next_f"),
        "hydration script source leaked into text: {text:?}"
    );
}

#[test]
fn wka8_navigation_teardown_resets_to_loading() {
    let dom = plain_page();
    drive_lifecycle(&dom);
    assert_eq!(dom.ready_state(), "complete");
    dom.teardown();
    assert_eq!(dom.ready_state(), "loading");
}
