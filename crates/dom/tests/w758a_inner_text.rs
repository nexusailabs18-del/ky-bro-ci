//! KYVELIX-W758A — `innerText` (rendered text collection) parity with Chrome
//! 131 on the W748A fixture corpus, plus the extraction-text (no `<script>`)
//! contract.
//!
//! Every expected string below was captured from Chrome 131.0.6778.204
//! (`document.body.innerText` on the same markup), so these are Chrome-exact
//! assertions, not "our own current output" snapshots.

use dom::{parse_html, Document};

fn body_it(doc: &Document) -> String {
    let body = doc.body().expect("body");
    doc.inner_text(body)
}

#[test]
fn w758a_hydrated_blocks_are_chrome_exact() {
    // /tmp/opencode/w748a/fx/c1_textcontent_clear.html after hydration:
    // Chrome 131 => 65 chars, `h1` + `p` separated by a blank line (the `p`
    // two-line-break rule wins the adjacent run), then the trailing `p`.
    let doc = parse_html(
        "<html><body><div id='app'><h1>HYDRATED-HEADING</h1><p>HYDRATED-PARA</p></div>\
         <p>c1-textContent-clear-then-append</p><div id='report'></div></body></html>",
    );
    let it = body_it(&doc);
    assert_eq!(
        it, "HYDRATED-HEADING\n\nHYDRATED-PARA\n\nc1-textContent-clear-then-append",
        "Chrome 131 innerText for the c1 hydration fixture"
    );
    assert_eq!(it.chars().count(), 65);
    // The pre-W758A answer was the textContent-like 59-char glued string.
    assert!(!it.contains("HYDRATED-HEADINGHYDRATED-PARA"));
}

#[test]
fn w758a_script_and_style_text_is_not_visible_text() {
    // Chrome 131 => "News\n\nHeadline one\n\nFooter" (the `<style>` in head and
    // both `<script>` bodies contribute nothing).
    let mut html = String::from(
        "<html><head><style>.a{color:red}</style><script>var q='QQQ';</script></head>\
         <body><h1>News</h1><p>Headline one</p><script>",
    );
    // YouTube-shaped: a bundle-sized inline script in the body.
    for i in 0..4000 {
        html.push_str(&format!("var v{i}=0;"));
    }
    html.push_str("</script><p>Footer</p></body></html>");
    let doc = parse_html(&html);
    let it = body_it(&doc);
    assert_eq!(it, "News\n\nHeadline one\n\nFooter");
    // ...and the extraction snapshot (the `Kyvelix.extract` text) agrees: no
    // script/style source, no 60 KB of bundle text.
    let snap = doc.extraction_snapshot(doc.body().unwrap());
    assert!(!snap.text.contains("var v0=0"), "script source leaked into extract text");
    assert!(!snap.text.contains("color:red"), "style source leaked into extract text");
    let pos = |needle: &str| snap.text.find(needle).unwrap_or_else(|| panic!("missing {needle}"));
    assert!(pos("News") < pos("Headline one") && pos("Headline one") < pos("Footer"));
}

#[test]
fn w758a_deep_ssr_rows_get_one_newline_each() {
    // Chrome 131: `DEEP-0\nDEEP-1\nDEEP-2\n\ntail` (div = 1 LF, `<p>` = 2).
    let doc = parse_html(
        "<html><body><div id='app'><div><span>DEEP-0</span></div>\
         <div><span>DEEP-1</span></div><div><span>DEEP-2</span></div></div>\
         <p>tail</p></body></html>",
    );
    assert_eq!(body_it(&doc), "DEEP-0\nDEEP-1\nDEEP-2\n\ntail");
}

#[test]
fn w758a_pre_preserves_whitespace_and_br_forces_a_line() {
    let doc = parse_html("<html><body><pre>  a\n  b</pre><p>x</p></body></html>");
    assert_eq!(body_it(&doc), "  a\n  b\n\nx");
    let doc = parse_html("<html><body><div>a<br>b</div><p>c</p></body></html>");
    assert_eq!(body_it(&doc), "a\nb\n\nc");
}

#[test]
fn w758a_table_cells_tab_rows_newline() {
    // Chrome 131: cells are TAB separated, rows LF separated.
    let doc = parse_html(
        "<html><body><table><tr><td>a</td><td>b</td></tr>\
         <tr><td>c</td><td>d</td></tr></table><p>z</p></body></html>",
    );
    assert_eq!(body_it(&doc), "a\tb\nc\td\n\nz");
}

#[test]
fn w758a_collapses_whitespace_like_chrome() {
    let doc = parse_html("<html><body><div>  a  <span> b </span>  c  </div><p>d</p></body></html>");
    assert_eq!(body_it(&doc), "a b c\n\nd");
    // `&nbsp;` is NOT collapsible.
    let doc = parse_html("<html><body><div>a&nbsp;b</div></body></html>");
    assert_eq!(body_it(&doc), "a\u{00a0}b");
    // Adjacent blocks of different kinds: 1 LF for div/h1, 2 for `<p>`.
    let doc = parse_html("<html><body><h1>A</h1><h2>B</h2><div>C</div><span>D</span></body></html>");
    assert_eq!(body_it(&doc), "A\nB\nC\nD");
    let doc = parse_html("<html><body><ul><li>one</li><li>two</li></ul><p>x</p></body></html>");
    assert_eq!(body_it(&doc), "one\ntwo\n\nx");
    // An inline-block box is a barrier, not a line break.
    let doc = parse_html(
        "<html><body><div>a<span style='display:inline-block'>q</span>b</div></body></html>",
    );
    assert_eq!(body_it(&doc), "aqb");
}

#[test]
fn w758a_not_rendered_root_answers_text_content() {
    // Chrome 131: `document.getElementById('t').innerText` on a
    // `display:none` element returns its textContent verbatim.
    let doc = parse_html(
        "<html><body><div id='t' style='display:none'> hx <span>y</span> </div><p>vis</p></body></html>",
    );
    let t = doc.get_element_by_id("t").unwrap();
    assert_eq!(doc.inner_text(t), " hx y ");
    assert_eq!(body_it(&doc), "vis");
    // `hidden` attribute = `display:none`; `visibility:hidden` keeps the box
    // (its text is not rendered either).
    let doc = parse_html("<html><body><div hidden>gone</div><p>seen</p></body></html>");
    assert_eq!(body_it(&doc), "seen");
    let doc = parse_html(
        "<html><body><div style='visibility:hidden'>gone<span style='visibility:visible'>ok</span></div><p>seen</p></body></html>",
    );
    assert_eq!(body_it(&doc), "ok\n\nseen");
    // A detached element is not being rendered either => textContent.
    let mut doc = parse_html("<html><body><p>x</p></body></html>");
    let detached = doc.create_element("div");
    let txt = doc.create_text("loose");
    doc.append_child(detached, txt).unwrap();
    assert_eq!(doc.inner_text(detached), "loose");
}

#[test]
fn w758a_script_only_page_has_no_visible_text() {
    // The YouTube shape: an SSR shell with a big bundle and no rendered text.
    let doc = parse_html(
        "<html><head><script>var a=1;</script></head><body><div id='app'></div>\
         <script>var b=2;</script></body></html>",
    );
    let body = doc.body().unwrap();
    let mut out = String::new();
    assert_eq!(doc.inner_text_into(body, &mut out), 0);
    assert_eq!(out, "");
}

#[test]
fn w758a_replaced_fallback_content_is_not_visible_text() {
    // Chrome 131: the children of a rendered replaced box (`canvas`, `video`,
    // `audio[controls]`, `iframe`) are fallback content — they generate no box,
    // so they are not part of innerText. The box itself *is* rendered, so
    // `element.innerText` on it is "" and not its textContent (only a
    // non-rendered element answers textContent, spec step 1).
    let doc = parse_html(
        "<html><body><canvas id='cv'>CANVAS-FALLBACK</canvas>\
         <video id='vd'>VIDEO-FALLBACK</video>\
         <audio id='ad' controls>AUDIO-FALLBACK</audio>\
         <iframe id='if'>IFRAME-FALLBACK</iframe>\
         <p>seen</p></body></html>",
    );
    assert_eq!(body_it(&doc), "seen");
    for id in ["cv", "vd", "ad", "if"] {
        let node = doc.get_element_by_id(id).unwrap_or_else(|| panic!("missing #{id}"));
        assert_eq!(doc.inner_text(node), "", "#{id}.innerText is empty");
    }
    // The extraction `text` contract renders the same way: no fallback junk.
    let snap = doc.extraction_snapshot(doc.body().unwrap());
    for junk in ["CANVAS-FALLBACK", "VIDEO-FALLBACK", "AUDIO-FALLBACK", "IFRAME-FALLBACK"] {
        assert!(!snap.text.contains(junk), "{junk} leaked into extract text: {:?}", snap.text);
    }
    assert!(snap.text.contains("seen"));

    // `audio:not([controls])` is `display: none` in the UA sheet, i.e. not
    // rendered at all — its innerText is the textContent (spec step 1) and its
    // subtree stays out of the page text.
    let doc = parse_html("<html><body><audio id='a2'>AUDIO-SRC</audio><p>x</p></body></html>");
    let audio = doc.get_element_by_id("a2").unwrap();
    assert_eq!(doc.inner_text(audio), "AUDIO-SRC");
    assert_eq!(body_it(&doc), "x");
    // An inline `display:none` on the replaced box still wins.
    let doc =
        parse_html("<html><body><canvas style='display:none'>GONE</canvas><p>x</p></body></html>");
    assert_eq!(body_it(&doc), "x");
}
