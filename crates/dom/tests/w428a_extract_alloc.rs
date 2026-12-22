//! KYVELIX-W428A — allocation-light extraction variants + streaming reuse:
//! parity across owned / compact / borrowed / buffered APIs, parse_html_into
//! equivalence, and throttled streaming partial/finish equivalence.

use dom::{
    extract_document_into, extract_document_ref, parse_and_extract, parse_and_extract_buffered,
    parse_and_extract_compact, parse_html, parse_html_into, ExtractionOptions,
    NativeExtractOptions, NativeExtraction, NativeExtractionBuffers, NativeExtractionStream,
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
  <a href="/multi">A <b>B</b> C</a>
</div>
<style>.skip { display: none }</style>
<script>var x = 1;</script>
</body></html>"#;

fn assert_same(a: &NativeExtraction, b: &NativeExtraction, ctx: &str) {
    assert_eq!(a.root, b.root, "{ctx}: root");
    assert_eq!(a.title, b.title, "{ctx}: title");
    assert_eq!(a.text, b.text, "{ctx}: text");
    assert_eq!(a.attrs, b.attrs, "{ctx}: attrs");
    assert_eq!(a.links, b.links, "{ctx}: links");
    assert_eq!(a.nodes, b.nodes, "{ctx}: nodes");
    assert_eq!(a.elements_visited, b.elements_visited, "{ctx}: elements_visited");
    assert_eq!(a.text_nodes, b.text_nodes, "{ctx}: text_nodes");
    assert_eq!(a.hidden_nodes_skipped, b.hidden_nodes_skipped, "{ctx}: hidden");
    assert_eq!(a.excluded_nodes_skipped, b.excluded_nodes_skipped, "{ctx}: excluded");
    assert_eq!(a.truncated, b.truncated, "{ctx}: truncated");
    assert_eq!(a.has_scripts, b.has_scripts, "{ctx}: has_scripts");
    assert_eq!(a.has_stylesheets, b.has_stylesheets, "{ctx}: has_stylesheets");
    assert_eq!(
        a.css_visibility_unresolved, b.css_visibility_unresolved,
        "{ctx}: css_visibility_unresolved"
    );
    assert_eq!(a.metadata, b.metadata, "{ctx}: metadata");
}

fn option_matrix() -> Vec<(&'static str, NativeExtractOptions)> {
    let base = NativeExtractOptions {
        base_url: Some("https://base.test/dir/page".to_string()),
        ..Default::default()
    };
    vec![
        ("default", NativeExtractOptions::default()),
        ("base_url", base.clone()),
        (
            "normalize",
            NativeExtractOptions {
                normalize_whitespace: true,
                ..base.clone()
            },
        ),
        (
            "normalize_limit",
            NativeExtractOptions {
                normalize_whitespace: true,
                max_text_len: Some(17),
                ..base.clone()
            },
        ),
        (
            "limit",
            NativeExtractOptions {
                max_text_len: Some(9),
                ..base.clone()
            },
        ),
        (
            "collect_nodes",
            NativeExtractOptions {
                collect_nodes: true,
                ..base.clone()
            },
        ),
        (
            "all_visible",
            NativeExtractOptions {
                only_visible: false,
                collect_nodes: true,
                ..base.clone()
            },
        ),
        (
            "selectors",
            NativeExtractOptions {
                include_selectors: vec!["div".to_string(), "a".to_string()],
                exclude_selectors: vec!["p".to_string()],
                collect_nodes: true,
                ..base.clone()
            },
        ),
        (
            "no_text",
            NativeExtractOptions {
                include_text: false,
                ..base.clone()
            },
        ),
        (
            "no_attrs",
            NativeExtractOptions {
                include_attrs: false,
                ..base.clone()
            },
        ),
        (
            "no_links",
            NativeExtractOptions {
                include_links: false,
                ..base.clone()
            },
        ),
    ]
}

#[test]
fn w428a_variants_parity_option_matrix() {
    for (name, opts) in option_matrix() {
        let owned = parse_and_extract(SIMPLE, &opts).unwrap();
        let want = &owned.extraction;

        // compact owned (shared string arena)
        let compact = parse_and_extract_compact(SIMPLE, &opts).unwrap();
        assert_same(&compact.extraction.to_owned_extraction(), want, &format!("{name}/compact"));
        // compact accessors/iterators agree with spans
        assert_eq!(compact.extraction.title(), want.title);
        let attrs: Vec<_> = compact
            .extraction
            .attrs_iter()
            .map(|(n, t, nm, v)| (n, t.to_string(), nm.to_string(), v.to_string()))
            .collect();
        let want_attrs: Vec<_> = want
            .attrs
            .iter()
            .map(|a| (a.node, a.tag.clone(), a.name.clone(), a.value.clone()))
            .collect();
        assert_eq!(attrs, want_attrs, "{name}/compact attrs_iter");
        let links: Vec<_> = compact
            .extraction
            .links_iter()
            .map(|(n, h, r, t)| (n, h.to_string(), r.map(str::to_string), t.to_string()))
            .collect();
        let want_links: Vec<_> = want
            .links
            .iter()
            .map(|l| (l.node, l.href.clone(), l.resolved.clone(), l.text.clone()))
            .collect();
        assert_eq!(links, want_links, "{name}/compact links_iter");
        let nodes: Vec<_> = compact
            .extraction
            .nodes_iter()
            .map(|(n, t, d)| (n, t.to_string(), d))
            .collect();
        let want_nodes: Vec<_> = want
            .nodes
            .iter()
            .map(|n| (n.node, n.tag.clone(), n.depth))
            .collect();
        assert_eq!(nodes, want_nodes, "{name}/compact nodes_iter");

        // borrowed ref (slices into the parsed document)
        let ref_ext = extract_document_ref(&owned.document, &opts).unwrap();
        assert_same(&ref_ext.to_owned_extraction(), want, &format!("{name}/ref"));

        // reusable buffers
        let mut buf = NativeExtractionBuffers::new();
        let doc = parse_and_extract_buffered(SIMPLE, &opts, &mut buf).unwrap();
        assert_same(&buf.to_owned_extraction(), want, &format!("{name}/buffered"));
        assert_eq!(doc.metadata(), owned.document.metadata(), "{name}/buffered doc");

        // extract_document_into on an already-parsed doc
        let mut buf2 = NativeExtractionBuffers::new();
        extract_document_into(&owned.document, &opts, &mut buf2).unwrap();
        assert_same(&buf2.to_owned_extraction(), want, &format!("{name}/into"));
    }
}

#[test]
fn w428a_buffers_reuse_across_docs_and_truncate() {
    let opts = NativeExtractOptions {
        collect_nodes: true,
        normalize_whitespace: true,
        ..Default::default()
    };
    let mut buf = NativeExtractionBuffers::new();
    let _d1 = parse_and_extract_buffered(SIMPLE, &opts, &mut buf).unwrap();
    let e1 = buf.to_owned_extraction();
    assert_eq!(e1, parse_and_extract(SIMPLE, &opts).unwrap().extraction);
    let cap_attrs = buf.attrs.capacity();
    let cap_links = buf.links.capacity();
    let cap_text = buf.text.capacity();
    assert!(cap_attrs > 0 && cap_links > 0 && cap_text > 0);

    // Second call with a much smaller document must truncate and reuse.
    let small = "<html><body><p>tiny</p></body></html>";
    let _d2 = parse_and_extract_buffered(small, &opts, &mut buf).unwrap();
    let e2 = buf.to_owned_extraction();
    assert_eq!(e2, parse_and_extract(small, &opts).unwrap().extraction);
    assert!(buf.attrs.is_empty() && buf.links.is_empty());
    assert!(buf.attrs.capacity() >= cap_attrs);
    assert!(buf.links.capacity() >= cap_links);
    assert!(buf.text.capacity() >= cap_text);

    // Third call back to SIMPLE still exact.
    let _d3 = parse_and_extract_buffered(SIMPLE, &opts, &mut buf).unwrap();
    assert_eq!(buf.to_owned_extraction(), e1);
}

#[test]
fn w428a_ref_snapshot_parity() {
    let doc = parse_html(SIMPLE);
    let body = doc.body().unwrap();
    let owned = doc.extraction_snapshot(body);
    let borrowed = doc.extraction_snapshot_ref(body, &ExtractionOptions::default());
    assert_eq!(borrowed.root, owned.root);
    assert_eq!(borrowed.text, owned.text);
    assert_eq!(borrowed.elements_visited, owned.elements_visited);
    assert_eq!(borrowed.text_nodes, owned.text_nodes);
    assert_eq!(borrowed.hidden_nodes_skipped, owned.hidden_nodes_skipped);
    let attrs: Vec<_> = borrowed
        .attrs
        .iter()
        .map(|a| (a.node, a.tag.to_string(), a.name.to_string(), a.value.to_string()))
        .collect();
    let want_attrs: Vec<_> = owned
        .attrs
        .iter()
        .map(|a| (a.node, a.tag.clone(), a.name.clone(), a.value.clone()))
        .collect();
    assert_eq!(attrs, want_attrs);
    let links: Vec<_> = borrowed
        .links
        .iter()
        .map(|l| {
            (
                l.node,
                l.href.to_string(),
                l.resolved.as_ref().map(|r| r.as_ref().to_string()),
                l.text.to_string(),
            )
        })
        .collect();
    let want_links: Vec<_> = owned
        .links
        .iter()
        .map(|l| (l.node, l.href.clone(), l.resolved.clone(), l.text.clone()))
        .collect();
    assert_eq!(links, want_links);
}

#[test]
fn w428a_parse_html_into_matches_parse_html() {
    let mut doc = parse_html("<html><head><title>old</title></head><body><p>old</p></body></html>");
    doc.set_title("stale");
    parse_html_into(SIMPLE, &mut doc);
    let fresh = parse_html(SIMPLE);
    assert_eq!(doc.metadata(), fresh.metadata());
    assert_eq!(doc.arena.len(), fresh.arena.len());
    assert_eq!(doc.arena.live_count(), fresh.arena.live_count());
    assert_eq!(doc.extraction_title(), fresh.extraction_title());
    assert_eq!(doc.title, fresh.title);
    let a = doc.extraction_snapshot(doc.body().unwrap());
    let b = fresh.extraction_snapshot(fresh.body().unwrap());
    assert_eq!(a, b);
    // Reuse again with a different document.
    parse_html_into("<html><body><a href=\"/x\">x</a></body></html>", &mut doc);
    let fresh2 = parse_html("<html><body><a href=\"/x\">x</a></body></html>");
    assert_eq!(doc.metadata(), fresh2.metadata());
    assert_eq!(
        doc.extraction_snapshot(doc.body().unwrap()),
        fresh2.extraction_snapshot(fresh2.body().unwrap())
    );
}

#[test]
fn w428a_streaming_finish_and_partial_equivalence() {
    let opts = NativeExtractOptions {
        base_url: Some("https://s.test/a/b".to_string()),
        normalize_whitespace: true,
        collect_nodes: true,
        ..Default::default()
    };
    let one = parse_and_extract(SIMPLE, &opts).unwrap();

    // 8KB chunks + finish == one-call exact (extraction + document state).
    let mut s = NativeExtractionStream::with_capacity(opts.clone(), SIMPLE.len());
    for c in SIMPLE.as_bytes().chunks(8192) {
        s.feed(c);
    }
    assert_eq!(s.bytes_fed(), SIMPLE.len());
    let fin = s.finish().unwrap();
    assert_eq!(fin.extraction, one.extraction);
    assert_eq!(fin.document.metadata(), one.document.metadata());
    assert_eq!(fin.document.arena.len(), one.document.arena.len());
    assert_eq!(fin.document.arena.live_count(), one.document.arena.live_count());

    // partial_extraction (reused doc capacity) == partial() (fresh parse).
    let bytes = SIMPLE.as_bytes();
    let cut = bytes.len() / 2;
    let mut s = NativeExtractionStream::new(opts.clone());
    s.feed(&bytes[..cut]);
    let p_reuse = s.partial_extraction().unwrap();
    let p_fresh = s.partial().unwrap().extraction;
    assert_eq!(p_reuse, p_fresh);
    s.feed(&bytes[cut..]);
    let fin2 = s.finish().unwrap();
    assert_eq!(fin2.extraction, one.extraction);
}

#[test]
fn w428a_streaming_partial_throttle() {
    let opts = NativeExtractOptions::default();
    let html = SIMPLE.repeat(40); // ~30KB
    let one = parse_and_extract(&html, &opts).unwrap();
    let mut s = NativeExtractionStream::new(opts.clone());
    let mut last_text = String::new();
    for c in html.as_bytes().chunks(1024) {
        s.feed(c);
        if let Some(r) = s.partial_if_ready(8192) {
            let e = r.as_ref().unwrap();
            last_text = e.text.clone();
        }
    }
    let parses = s.partial_parses();
    assert!(parses >= 1, "at least one partial parse");
    assert!(
        parses <= html.len() / 8192 + 2,
        "throttled parses {parses} for {} bytes",
        html.len()
    );
    // Calling again with no new bytes returns the cached result, no reparse.
    let before = s.partial_parses();
    let cached_text = s.partial_if_ready(8192).unwrap().as_ref().unwrap().text.clone();
    assert_eq!(s.partial_parses(), before);
    assert_eq!(cached_text, last_text);
    let fin = s.finish().unwrap();
    assert_eq!(fin.extraction, one.extraction);
}

#[test]
fn w428a_hn_fixture_parity_if_present() {
    let Ok(html) = std::fs::read_to_string("/tmp/opencode/w400a-hn.html") else {
        return;
    };
    let opts = NativeExtractOptions {
        collect_nodes: true,
        ..Default::default()
    };
    let owned = parse_and_extract(&html, &opts).unwrap();
    let want = &owned.extraction;
    let compact = parse_and_extract_compact(&html, &opts).unwrap();
    assert_same(&compact.extraction.to_owned_extraction(), want, "hn/compact");
    let ref_ext = extract_document_ref(&owned.document, &opts).unwrap();
    assert_same(&ref_ext.to_owned_extraction(), want, "hn/ref");
    let mut buf = NativeExtractionBuffers::new();
    let _doc = parse_and_extract_buffered(&html, &opts, &mut buf).unwrap();
    assert_same(&buf.to_owned_extraction(), want, "hn/buffered");
    let mut s = NativeExtractionStream::new(opts.clone());
    for c in html.as_bytes().chunks(8192) {
        s.feed(c);
    }
    let fin = s.finish().unwrap();
    assert_eq!(fin.extraction, owned.extraction);
}
