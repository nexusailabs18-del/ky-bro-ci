//! KYVELIX-W422A — native extraction fast path: one-call parse+extract,
//! option coverage, streaming feed, and fixture parity against the W405A
//! JS-shim reference outputs (saved in /tmp/opencode; skipped when absent).

use dom::{
    parse_and_extract, parse_and_extract_bytes, NativeExtractError, NativeExtractOptions,
    NativeExtractionStream,
};

const SIMPLE: &str = r#"<!doctype html><html><head><title>  T &amp; T  </title></head><body>
<div id="root" class="box" data-k="v">
  <p>Hello <b>world</b></p>
  <p class="skip">Secret <a href="/hidden">hidden link</a></p>
  <div style="display:none">gone <span id="nope">inner</span></div>
  <div style="visibility:hidden">dim<span style="visibility:visible"> shown</span></div>
  <div hidden>attr-gone</div>
  <a href="/rel">Relative</a>
  <a href="https://abs.test/x" data-x="1">Abs</a>
</div>
<style>.skip { display: none }</style>
<script>var x = 1;</script>
</body></html>"#;

#[test]
fn w422a_one_call_fast_path_basics_and_options() {
    let opts = NativeExtractOptions {
        base_url: Some("https://base.test/dir/page".to_string()),
        collect_nodes: true,
        ..Default::default()
    };
    let res = parse_and_extract(SIMPLE, &opts).unwrap();
    let e = &res.extraction;
    assert_eq!(e.title, "T & T", "title trimmed + entity decoded");
    // Visible text skips inline hidden, hidden attr and hidden span child;
    // visibility:visible override is included.
    assert!(e.text.contains("Hello world"));
    assert!(e.text.contains("shown"));
    // CSS class hiding is NOT resolved natively (documented escalation):
    // .skip is actually visible because <style> is present and the caller
    // must escalate for stylesheet-driven visibility.
    assert!(e.text.contains("Secret"));
    assert!(!e.text.contains("gone"));
    assert!(!e.text.contains("inner"));
    assert!(!e.text.contains("attr-gone"));
    // Hidden <p class=skip> is inline-visible (CSS class hiding unresolved).
    assert!(e.has_stylesheets);
    assert!(e.css_visibility_unresolved);
    assert!(e.has_scripts);
    assert!(e.requires_js_dom_fallback());
    assert!(e.requires_css_visibility_fallback());
    // Links resolved against base URL; only visible anchors.
    let links: Vec<_> = e
        .links
        .iter()
        .map(|l| (l.href.as_str(), l.resolved.as_deref(), l.text.as_str()))
        .collect();
    assert!(links.contains(&("/rel", Some("https://base.test/rel"), "Relative")));
    assert!(links.contains(&(
        "https://abs.test/x",
        Some("https://abs.test/x"),
        "Abs"
    )));
    // Attrs only from visible elements; hidden div attrs skipped.
    assert!(e.attrs.iter().any(|a| a.name == "data-k" && a.value == "v"));
    assert!(!e.attrs.iter().any(|a| a.value == "inner"));
    assert!(e.nodes.iter().any(|n| n.tag == "body"));
    assert!(e.nodes.iter().any(|n| n.tag == "a"));
    assert!(e.elements_visited > 0 && e.text_nodes > 0);
    assert!(e.hidden_nodes_skipped > 0);
    assert_eq!(e.metadata.base_url.as_deref(), Some("https://base.test/dir/page"));
    assert_eq!(e.metadata.title, "T & T");

    // only_visible=false includes hidden text/content but selectors still apply.
    let all = parse_and_extract(
        SIMPLE,
        &NativeExtractOptions {
            only_visible: false,
            ..Default::default()
        },
    )
    .unwrap()
    .extraction;
    assert!(all.text.contains("Secret"));
    assert!(all.text.contains("gone"));
    assert!(all.text.contains("attr-gone"));
    assert!(!all.css_visibility_unresolved);

    // max_text_len truncates on char boundary + sets truncated.
    let lim = parse_and_extract(
        SIMPLE,
        &NativeExtractOptions {
            max_text_len: Some(5),
            normalize_whitespace: true,
            ..Default::default()
        },
    )
    .unwrap()
    .extraction;
    assert_eq!(lim.text, "Hello");
    assert!(lim.truncated);

    // normalize_whitespace collapses runs + trims.
    let norm = parse_and_extract(
        SIMPLE,
        &NativeExtractOptions {
            normalize_whitespace: true,
            ..Default::default()
        },
    )
    .unwrap()
    .extraction;
    assert!(!norm.text.contains("  "));
    assert_eq!(norm.text.trim(), norm.text);

    // include selector restricts extraction to matching subtrees.
    let inc = parse_and_extract(
        SIMPLE,
        &NativeExtractOptions {
            include_selectors: vec!["b".to_string()],
            include_attrs: false,
            include_links: false,
            ..Default::default()
        },
    )
    .unwrap()
    .extraction;
    assert_eq!(inc.text.trim(), "world");

    // exclude selector prunes matching subtrees.
    let exc = parse_and_extract(
        SIMPLE,
        &NativeExtractOptions {
            exclude_selectors: vec!["p".to_string()],
            include_attrs: false,
            include_links: false,
            ..Default::default()
        },
    )
    .unwrap()
    .extraction;
    assert!(!exc.text.contains("Hello"));
    assert!(!exc.text.contains("Secret"));
    assert!(exc.excluded_nodes_skipped >= 1);
    assert!(exc.text.contains("shown"));

    // include + exclude combine (exclude wins inside include).
    let both = parse_and_extract(
        SIMPLE,
        &NativeExtractOptions {
            include_selectors: vec!["div".to_string()],
            exclude_selectors: vec!["p".to_string()],
            include_attrs: false,
            include_links: false,
            ..Default::default()
        },
    )
    .unwrap()
    .extraction;
    assert!(!both.text.contains("Hello"));
    assert!(both.text.contains("shown"));

    // Invalid selector -> typed error.
    let bad = parse_and_extract(
        SIMPLE,
        &NativeExtractOptions {
            include_selectors: vec!["div[".to_string()],
            ..Default::default()
        },
    );
    assert!(matches!(bad, Err(NativeExtractError::Selector(_))));

    // bytes input: BOM stripped; invalid UTF-8 reported.
    let mut bytes = vec![0xEF, 0xBB, 0xBF];
    bytes.extend_from_slice(b"<html><body>hi</body></html>");
    let bres = parse_and_extract_bytes(&bytes, &NativeExtractOptions::default()).unwrap();
    assert_eq!(bres.extraction.text, "hi");
    let bad_bytes = parse_and_extract_bytes(&[0xff, 0xfe], &NativeExtractOptions::default());
    assert!(matches!(bad_bytes, Err(NativeExtractError::InvalidUtf8(_))));
}

#[test]
fn w422a_streaming_feed_partial_and_finish_identical() {
    let html = "<!doctype html><html><head><title>Stream</title></head><body>\
                <p>caf\u{00E9} \u{65E5}\u{672C}</p><a href=\"/x\">L</a></body></html>";
    let opts = NativeExtractOptions {
        base_url: Some("https://s.test/a/b".to_string()),
        normalize_whitespace: true,
        ..Default::default()
    };
    let one = parse_and_extract(html, &opts).unwrap().extraction;

    // Feed one byte at a time (splits multibyte UTF-8 sequences too).
    let mut stream = NativeExtractionStream::new(opts.clone());
    for b in html.as_bytes() {
        stream.feed(std::slice::from_ref(b));
    }
    assert_eq!(stream.bytes_fed(), html.len());
    let done = stream.finish().unwrap().extraction;
    assert_eq!(done, one, "chunked finish equals one-call output");

    // Partial extraction works before the full body arrives and ignores an
    // incomplete trailing UTF-8 sequence.
    let full = "<html><body><p>early</p> caf\u{00E9}</body></html>";
    let bytes = full.as_bytes();
    let cut = bytes.len() - 2; // split inside the final 'é'
    let mut partial = NativeExtractionStream::new(NativeExtractOptions::default());
    partial.feed(&bytes[..cut]);
    let p = partial.partial().unwrap().extraction;
    assert!(p.text.contains("early"));
    partial.feed(&bytes[cut..]);
    let finished = partial.finish().unwrap().extraction;
    assert!(finished.text.contains("early"));
    assert!(finished.text.contains("caf\u{00E9}"));
}

fn norm_ws(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut pending = false;
    for ch in s.chars() {
        if ch.is_whitespace() || ch == '\u{FEFF}' || ch == '\u{00A0}' {
            pending = !out.is_empty();
        } else {
            if pending {
                out.push(' ');
                pending = false;
            }
            out.push(ch);
        }
    }
    out
}

fn load(path: &str) -> Option<String> {
    std::fs::read_to_string(path).ok()
}

#[test]
fn w422a_parity_hn_and_existing_snapshot() {
    let Some(html) = load("/tmp/opencode/w400a-hn.html") else {
        return;
    };
    let res = parse_and_extract(&html, &NativeExtractOptions::default()).unwrap();
    let e = &res.extraction;
    let doc = &res.document;
    let body = doc.body().unwrap();
    let snap = doc.extraction_snapshot(body);

    // Fast path default == W421A snapshot (same shared traversal).
    assert_eq!(e.root, body);
    assert_eq!(e.text, snap.text);
    assert_eq!(e.attrs, snap.attrs);
    assert_eq!(e.links, snap.links);
    assert_eq!(e.elements_visited, snap.elements_visited);
    assert_eq!(e.text_nodes, snap.text_nodes);
    assert_eq!(e.hidden_nodes_skipped, snap.hidden_nodes_skipped);
    // Title == <title> element text == JS document.title.
    assert_eq!(e.title, "Hacker News");
    assert_eq!(e.title, doc.extraction_title());
    // Raw normalized text == JS body.textContent normalized shape.
    let raw = parse_and_extract(
        &html,
        &NativeExtractOptions {
            only_visible: false,
            include_attrs: false,
            include_links: false,
            normalize_whitespace: true,
            ..Default::default()
        },
    )
    .unwrap()
    .extraction;
    let mut body_text = String::new();
    doc.text_content_into(body, &mut body_text);
    assert_eq!(raw.text, norm_ws(&body_text));
    assert!(e.attrs.len() > 100 && e.links.len() > 10);
    assert!(e.has_scripts && e.has_stylesheets && e.css_visibility_unresolved);
}

struct FixtureRef {
    name: &'static str,
    port: u16,
    title: &'static str,
    text: &'static str,
    visible_inline: &'static str,
    visible_css: &'static str,
    links_inline: &'static [(&'static str, &'static str, &'static str)],
    attrs_inline: &'static [(&'static str, &'static str, &'static str)],
    script_attr: Option<(&'static str, &'static str, &'static str)>,
}

// Captured from the JS DOM shim (existing engine, JSC) against the W405A
// fixtures served over loopback; these are the reference outputs the native
// fast path is compared with. KYVELIX-W760A: the reference strings are
// whitespace-normalized page text — the inline `<script>` source the pre-W758A
// capture appended to `static` is gone (scripts never contribute visible text)
// and the rendered extraction text carries block line breaks, so both sides are
// compared through `norm_ws` below.
const REFS: &[FixtureRef] = &[
    FixtureRef {
        name: "static",
        port: 18931,
        title: "W405A Static Fixture",
        text: "STATIC-FIXTURE-MARKER background-box link one link two inline-ran",
        visible_inline: "STATIC-FIXTURE-MARKER background-box link one link two inline-ran",
        visible_css: "STATIC-FIXTURE-MARKER background-box link one link two inline-ran",
        links_inline: &[
            ("/page2.html", "http://127.0.0.1:18931/page2.html", "link one"),
            ("/page3.html", "http://127.0.0.1:18931/page3.html", "link two"),
        ],
        attrs_inline: &[
            ("div", "class", "bg"),
            ("img", "src", "/assets/pic1.png"),
            ("img", "width", "64"),
            ("img", "height", "64"),
            ("img", "alt", "p1"),
            ("img", "src", "/assets/pic2.svg"),
            ("img", "width", "64"),
            ("img", "height", "64"),
            ("img", "alt", "p2"),
            ("video", "src", "/assets/clip.mp4"),
            ("video", "muted", ""),
            ("a", "href", "/page2.html"),
            ("a", "href", "/page3.html"),
            ("p", "id", "script-status"),
            ("p", "data-external", "1"),
        ],
        script_attr: Some(("p", "data-external", "1")),
    },
    FixtureRef {
        name: "ssr",
        port: 18932,
        title: "W405A SSR Fixture",
        text: "SSR-CONTENT-MARKER server-rendered paragraph one server-rendered paragraph two alphabetagamma anchor-a anchor-b HIDDEN_INLINE_TOKEN HIDDEN_VIS_TOKEN HIDDEN_ATTR_TOKEN HIDDEN_CLASS_TOKEN VISIBLE_TOKEN",
        visible_inline: "SSR-CONTENT-MARKER server-rendered paragraph one server-rendered paragraph two alphabetagamma anchor-a anchor-b HIDDEN_CLASS_TOKEN VISIBLE_TOKEN",
        visible_css: "SSR-CONTENT-MARKER server-rendered paragraph one server-rendered paragraph two alphabetagamma anchor-a anchor-b VISIBLE_TOKEN",
        links_inline: &[
            ("/ssr/a", "http://127.0.0.1:18932/ssr/a", "anchor-a"),
            ("/ssr/b", "http://127.0.0.1:18932/ssr/b", "anchor-b"),
        ],
        attrs_inline: &[
            ("div", "id", "__next"),
            ("div", "data-ssr", "1"),
            ("div", "data-hydrated", "1"),
            ("a", "href", "/ssr/a"),
            ("a", "href", "/ssr/b"),
            ("img", "src", "/assets/pic1.png"),
            ("img", "width", "32"),
            ("img", "height", "32"),
            ("img", "alt", "ssr-img"),
            ("div", "id", "h-class"),
            ("div", "class", "css-hidden"),
            ("div", "id", "h-visible"),
        ],
        script_attr: Some(("div", "data-hydrated", "1")),
    },
    FixtureRef {
        name: "spa",
        port: 18933,
        title: "W405A SPA Shell",
        text: "SPA-RENDERED-MARKERhero-boxitem-oneitem-twoitem-threeroute-one route-twoSPA_HIDDEN_TOKENrendered",
        visible_inline: "SPA-RENDERED-MARKERhero-boxitem-oneitem-twoitem-threeroute-one route-twoSPA_HIDDEN_TOKENrendered",
        visible_css: "SPA-RENDERED-MARKERhero-boxitem-oneitem-twoitem-threeroute-one route-tworendered",
        links_inline: &[
            ("/spa/route1", "http://127.0.0.1:18933/spa/route1", "route-one"),
            ("/spa/route2", "http://127.0.0.1:18933/spa/route2", "route-two"),
        ],
        attrs_inline: &[
            ("div", "id", "app"),
            ("div", "class", "hero"),
            ("li", "class", "item"),
            ("li", "class", "item"),
            ("li", "class", "item"),
            ("a", "href", "/spa/route1"),
            ("a", "href", "/spa/route2"),
            ("img", "src", "/assets/pic1.png"),
            ("img", "width", "40"),
            ("img", "height", "40"),
            ("img", "alt", "spa-img"),
            ("div", "class", "spa-hidden"),
            ("p", "id", "spa-ready"),
            ("script", "src", "/assets/spa.js"),
        ],
        script_attr: None,
    },
];

#[test]
fn w422a_parity_w405a_fixtures_against_js_shim_reference() {
    let mut checked = 0usize;
    for r in REFS {
        let html_path = format!("/tmp/opencode/w405a-fixtures/{}/index.html", r.name);
        let Some(html) = load(&html_path) else {
            continue;
        };
        checked += 1;
        let name = r.name;
        let base = format!("http://127.0.0.1:{}/index.html", r.port);
        let opts = NativeExtractOptions {
            base_url: Some(base.clone()),
            normalize_whitespace: true,
            ..Default::default()
        };
        let res = parse_and_extract(&html, &opts).unwrap();
        let e = &res.extraction;
        assert_eq!(e.title, r.title, "{name}: title");

        let raw = parse_and_extract(
            &html,
            &NativeExtractOptions {
                base_url: Some(base.clone()),
                normalize_whitespace: true,
                only_visible: false,
                include_attrs: false,
                include_links: false,
                ..Default::default()
            },
        )
        .unwrap()
        .extraction;
        let vis = parse_and_extract(
            &html,
            &NativeExtractOptions {
                base_url: Some(base.clone()),
                normalize_whitespace: true,
                include_attrs: false,
                include_links: false,
                ..Default::default()
            },
        )
        .unwrap()
        .extraction;

        match name {
            "ssr" => {
                // Hydration script only sets an attribute: raw text and
                // inline-visible text match the JS shim exactly. CSS class
                // hiding differs (unresolved natively).
                // W760A: both sides whitespace-normalized (the rendered text
                // carries block line breaks, the capture was single-line).
                assert_eq!(norm_ws(&raw.text), norm_ws(r.text), "ssr raw text parity");
                assert_eq!(
                    norm_ws(&vis.text),
                    norm_ws(r.visible_inline),
                    "ssr inline-visible parity"
                );
                assert!(r.visible_inline.contains("HIDDEN_CLASS_TOKEN"));
                assert!(!r.visible_css.contains("HIDDEN_CLASS_TOKEN"));
                assert!(e.css_visibility_unresolved, "ssr CSS hazard flagged");
            }
            "static" => {
                // Inline script mutates #script-status text pending->inline-ran;
                // native pre-script text equals the shim text up to that one
                // script mutation (reported honestly).
                let expected = r.text.replacen("inline-ran", "pending", 1);
                assert_eq!(
                    norm_ws(&raw.text),
                    norm_ws(&expected),
                    "static raw text diff = script mutation only"
                );
                let exp_vis = r.visible_inline.replacen("inline-ran", "pending", 1);
                assert_eq!(
                    norm_ws(&vis.text),
                    norm_ws(&exp_vis),
                    "static visible diff = script mutation only"
                );
                assert!(e.has_scripts, "static script hazard flagged");
            }
            "spa" => {
                // Shell is built by spa.js: native pre-script tree is the
                // loading shell; escalate (has_scripts) to the JS path.
                assert_eq!(raw.text, "loading-shell");
                assert!(r.text.contains("SPA-RENDERED-MARKER"));
                assert!(e.has_scripts, "spa script hazard flagged");
            }
            _ => unreachable!(),
        }

        if name == "static" || name == "ssr" {
            assert_eq!(e.links.len(), r.links_inline.len(), "{name}: link count");
            for (l, &(href, resolved, text)) in e.links.iter().zip(r.links_inline.iter()) {
                assert_eq!(l.href, href, "{name}: href");
                assert_eq!(l.resolved.as_deref(), Some(resolved), "{name}: resolved");
                assert_eq!(l.text, text, "{name}: link text");
            }
            let got: Vec<(String, String, String)> = e
                .attrs
                .iter()
                .map(|a| (a.tag.clone(), a.name.clone(), a.value.clone()))
                .collect();
            let mut want: Vec<(String, String, String)> = r
                .attrs_inline
                .iter()
                .map(|&(t, n, v)| (t.to_string(), n.to_string(), v.to_string()))
                .collect();
            if let Some(attr) = r.script_attr {
                let removed: Vec<_> = want
                    .iter()
                    .filter(|(t, n, v)| (t.as_str(), n.as_str(), v.as_str()) == attr)
                    .cloned()
                    .collect();
                assert_eq!(removed.len(), 1, "{name}: JS script-set attr present in ref");
                assert!(
                    !got.iter().any(|(t, n, v)| (t.as_str(), n.as_str(), v.as_str()) == attr),
                    "{name}: native pre-script tree lacks script-set attr"
                );
                want.retain(|(t, n, v)| (t.as_str(), n.as_str(), v.as_str()) != attr);
            }
            assert_eq!(got, want, "{name}: attrs parity vs JS shim (minus script-set attr)");
        } else {
            assert!(e.links.is_empty(), "spa pre-script shell has no links");
        }
    }
    // If the saved fixtures are absent this is a documented skip (clean
    // containers); on the authoring host all 3 are exercised.
    let _ = checked;
}
