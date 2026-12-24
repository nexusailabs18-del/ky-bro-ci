//! KYVELIX-W760A — `Kyvelix.extract` wire-level regression: the DEFAULT reply
//! on a script-heavy page carries visible text only, and the option/no-option
//! paths agree.
//!
//! Before this wave the bare call on youtube.com answered **61,145 chars of
//! `<script>` source** (visible text 0); `Kyvelix.extract {include_attrs:true}`
//! answered 0, i.e. the two paths disagreed (W758A §5). Both now render through
//! the shared `dom` text rules (`crates/dom/src/inner_text.rs`), so the reply is
//! identical either way.

use serde_json::json;

const VISIBLE: &str = "Visible heading\n\nVisible paragraph.";

fn script_heavy_page() -> String {
    let mut js = String::with_capacity(210_000);
    js.push_str("(function ytBootstrapConfig(){\n");
    while js.len() < 200_000 {
        js.push_str("var ytcfg={d:function(){return window.yt&&window.yt.config_||{}}};var a='payload-xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx';\n");
    }
    js.push_str("})();\n");
    format!(
        "<!doctype html><html><head><title>YouTube</title>\
         <style>.yt{{display:none}}</style></head><body>\
         <h1>Visible heading</h1><p>Visible paragraph.</p>\
         <script nonce=\"abc\">{js}</script></body></html>"
    )
}

#[test]
fn w760a_extract_html_default_matches_include_attrs() {
    let html = script_heavy_page();
    let bare = cdp::native_fastpath::extract_html_json(&html, &json!({})).expect("bare");
    let attrs =
        cdp::native_fastpath::extract_html_json(&html, &json!({ "include_attrs": true }))
            .expect("attrs");
    let text = bare["text"].as_str().expect("text");
    assert_eq!(text, VISIBLE, "default `Kyvelix.extract` text");
    assert_eq!(bare["text"], attrs["text"], "default vs include_attrs text");
    assert!(!text.contains("ytBootstrapConfig"), "script source leaked");
    assert!(!text.contains("payload-"), "script source leaked");
    assert!(!text.contains("display:none"), "style source leaked");
    assert!(
        text.len() * 1000 < html.len(),
        "reply text ({} B) dominated by a {} B script-heavy page",
        text.len(),
        html.len()
    );
    assert_eq!(bare["has_scripts"], json!(true));
    // The wire reply is the same string the dom API produces (one text path).
    let doc = dom::parse_html(&html);
    let e = dom::extract_document(&doc, &dom::NativeExtractOptions::default()).expect("dom");
    assert_eq!(text, e.text, "wire text == dom extraction text");
}

#[test]
fn w760a_ssr_json_flags_still_signal_a_payload_dominant_page() {
    // The YouTube/BBC shape: no visible text, the content only in a hydration
    // payload. `text` stays empty (no script source), and the `json` member
    // still flags thin / payload-dominant text so a client can fall back.
    let html = format!(
        "<!doctype html><html><head><title></title></head><body><div id=\"app\"></div>\
         <script nonce=\"n\">var ytInitialData = {{\"contents\":{{\"videoRenderer\":[\
         {{\"title\":{{\"runs\":[{{\"text\":\"A very interesting video title\"}}]}}}},\
         {{\"title\":{{\"runs\":[{{\"text\":\"Second payload title here\"}}]}}}}]}}}};</script>\
         </body></html>"
    );
    let bare = cdp::native_fastpath::extract_html_json(&html, &json!({})).expect("bare");
    assert_eq!(bare["text"], json!(""), "no visible text on the page");
    let scan = cdp::ssr_json::from_html(&html);
    assert!(!scan.is_empty(), "hydration payload found");
    let visible = bare["text"].as_str().unwrap().chars().count();
    let j = scan.to_json(visible, scan.payload_bytes());
    assert_eq!(j["text_thin"], json!(true), "thin visible text");
    assert_eq!(j["payload_dominant"], json!(true), "payload is the content");
    assert!(j["chars"].as_u64().unwrap() > 0);
    assert!(j["text"].as_str().unwrap().contains("A very interesting video title"));
    // ...and the payload source never becomes page text.
    assert!(!bare["text"].as_str().unwrap().contains("ytInitialData"));
}
