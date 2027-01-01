//! KYVELIX-W781A — the extraction title strips and collapses ASCII whitespace.
//!
//! `<title>` is RCDATA, so a pretty-printed `<head>` puts its indentation and
//! newlines *into* the title's text content:
//!
//! ```html
//! <head>
//!   <title>
//!     Example Domain —
//!     Example
//!   </title>
//! </head>
//! ```
//!
//! Chrome 131's `document.title` for that markup is `"Example Domain —
//! Example"` (the html spec's `document.title` getter is *strip and collapse
//! ASCII whitespace*), while the extraction API used to trim only, handing
//! scrapers values with embedded newlines and indentation. Every entry point
//! (owned, compact, buffered, streaming, snapshot and
//! `Document::extraction_title`) must return the collapsed title, and must
//! still decode character references, keep non-ASCII whitespace and keep a
//! plain single-spaced title untouched.

use dom::{
    extract_document, extract_document_compact, parse_and_extract, parse_and_extract_buffered,
    parse_html, NativeExtractOptions, NativeExtractionBuffers, NativeExtractionStream,
};

/// The `document.title` string Chrome 131 reports for `multiline_head()`.
const WANT: &str = "Example Domain — Example & Co";

fn multiline_head() -> String {
    "<!doctype html>\n<html>\n  <head>\n    <title>\n      Example Domain —\n      Example &amp;\n      Co\n    </title>\n  </head>\n  <body><p>Visible body text.</p></body>\n</html>\n".to_string()
}

#[test]
fn w781a_multiline_title_is_stripped_and_collapsed() {
    let html = multiline_head();
    let doc = parse_html(&html);
    let e = extract_document(&doc, &NativeExtractOptions::default()).expect("extract");

    assert_eq!(e.title, WANT, "title is stripped and collapsed");
    assert!(!e.title.contains('\n'), "no newline survives in the title");
    assert!(!e.title.contains("  "), "no whitespace run survives");
    // Character references are still decoded (RCDATA), and the collapse does
    // not eat the em dash or the ampersand it was decoded from.
    assert!(e.title.contains('—') && e.title.contains("& Co"));

    // `document.title` parity: the DOM getter and the extraction agree.
    assert_eq!(e.title, doc.extraction_title(), "extraction_title parity");
    assert_eq!(
        e.title,
        doc.extraction_title_cow().as_ref(),
        "extraction_title_cow parity"
    );
    // The explicit-field override still wins verbatim.
    let mut overridden = parse_html(&html);
    overridden.set_title("Set By Caller");
    assert_eq!(overridden.extraction_title(), "Set By Caller");
}

#[test]
fn w781a_every_entry_point_agrees_on_the_title() {
    let html = multiline_head();
    let doc = parse_html(&html);
    let opts = NativeExtractOptions::default();
    let owned = extract_document(&doc, &opts).expect("owned");

    let compact = extract_document_compact(&doc, &opts).expect("compact");
    assert_eq!(compact.title(), WANT, "compact title");

    let mut buf = NativeExtractionBuffers::new();
    let doc2 = parse_and_extract_buffered(&html, &opts, &mut buf).expect("buffered");
    assert_eq!(buf.title, WANT, "buffered title");
    assert_eq!(
        doc2.title(),
        WANT,
        "the parsed document title is seeded from the extraction"
    );

    let res = parse_and_extract(&html, &opts).expect("one-call");
    assert_eq!(res.extraction.title, WANT, "one-call title");
    assert_eq!(
        res.document.metadata().title,
        WANT,
        "the parsed document metadata title is seeded from the extraction"
    );

    let mut stream = NativeExtractionStream::new(opts.clone());
    stream.feed(html.as_bytes());
    let finished = stream.finish().expect("stream finish");
    assert_eq!(finished.extraction.title, WANT, "streaming title");

    let snap = doc.extraction_snapshot(doc.body().unwrap());
    assert_eq!(snap.text, owned.text, "text contract unchanged");
}

#[test]
fn w781a_plain_and_whitespace_only_titles() {
    // A plain single-spaced title is untouched (the collapse is a no-op).
    let doc = parse_html("<html><head><title>Plain Title</title></head><body>x</body></html>");
    assert_eq!(doc.extraction_title(), "Plain Title");

    // An all-whitespace title collapses to the empty string, like Chrome.
    let doc = parse_html("<html><head><title> \n\t </title></head><body>x</body></html>");
    assert_eq!(doc.extraction_title(), "");

    // A no-break space is NOT ASCII whitespace: it survives.
    let doc = parse_html(
        "<html><head><title>a\u{00A0}\u{00A0}b</title></head><body>x</body></html>",
    );
    assert_eq!(doc.extraction_title(), "a\u{00A0}\u{00A0}b");

    // Absent `<title>` stays empty.
    let doc = parse_html("<html><body>x</body></html>");
    assert_eq!(doc.extraction_title(), "");
}
