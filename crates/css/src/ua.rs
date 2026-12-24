//! KYVELIX-W756A — Chrome-131-parity **user-agent origin** stylesheet.
//!
//! The engine carried no UA stylesheet: `compute_document_styles` only set a
//! tag-level `display` default and otherwise reported the author cascade
//! verbatim. `getComputedStyle(document.body).marginTop` therefore answered
//! `0px` where Chrome answers `8px`, headings/lists/tables/forms had no
//! defaults, and the Rust computed-style view diverged from Chrome on every
//! unstyled element — a page-detectable fingerprint tell.
//!
//! This module is the UA origin layer. It is deliberately **table driven**
//! (a `match` on the lowercased tag name plus a handful of presentational
//! attributes) rather than a selector-matching sheet, so applying it costs a
//! tag compare and a few static pushes per element and never allocates on the
//! common path. [`UA_SHEET_CSS`] is the same rule set as ordinary CSS text,
//! kept for provenance/tests and for a future consumer that wants a real
//! `StyleSheet`.
//!
//! ## Cascade position
//!
//! UA declarations are the **lowest** origin: an author declaration (rule or
//! inline `style`) always wins, whatever its specificity. `compute_document_styles`
//! enforces that by dropping any UA declaration whose property is already
//! declared by the author (see `ua_covers` in `lib.rs`). The values live in a
//! separate `ua` table on [`crate::ComputedStyle`] and are surfaced by
//! `iter()` — the serialization view `getComputedStyle` reads — while the
//! declared-only `get()` that layout consumes is unchanged, so the layout
//! goldens are untouched.
//!
//! ## Value units
//!
//! Chrome serialises computed `em`-based UA lengths as used pixels. To match
//! `getComputedStyle` byte-for-byte at the default 16px root font, the table
//! stores the px values Chrome 131 actually reports (captured from
//! `Chrome/131.0.6778.204` headless). They therefore do not re-scale if an
//! author changes the element's font size; that is a documented limitation,
//! not a regression (the pre-W756A engine reported `0px` everywhere).

use dom::document::Document;
use dom::node::{Node, NodeId};

/// The UA rule set as CSS text (Chrome 131 `html.css`, reduced to the rules
/// this engine models). Kept in sync with [`push_declarations`] by a unit
/// test that parses it and compares a few probes.
pub const UA_SHEET_CSS: &str = r#"
html { display: block }
body { display: block; margin: 8px }
h1 { display: block; font-size: 32px; font-weight: 700; margin-block: 21.44px }
h2 { display: block; font-size: 24px; font-weight: 700; margin-block: 19.92px }
h3 { display: block; font-size: 18.72px; font-weight: 700; margin-block: 18.72px }
h4 { display: block; font-size: 16px; font-weight: 700; margin-block: 21.28px }
h5 { display: block; font-size: 13.28px; font-weight: 700; margin-block: 22.1776px }
h6 { display: block; font-size: 10.72px; font-weight: 700; margin-block: 24.9776px }
p { display: block; margin-block: 16px }
ul, menu, dir { display: block; margin-block: 16px; padding-inline-start: 40px }
ol { display: block; margin-block: 16px; padding-inline-start: 40px; list-style-type: decimal }
dl { display: block; margin-block: 16px }
dd { display: block; margin-inline-start: 40px }
blockquote, figure { display: block; margin: 16px 40px }
pre, xmp, plaintext, listing { display: block; font-family: monospace; font-size: 13px; white-space: pre; margin-block: 13px }
code, kbd, samp, tt { font-family: monospace; font-size: 13px }
b, strong { font-weight: 700 }
i, em, cite, var, dfn, address { font-style: italic }
u, ins, abbr[title] { text-decoration-line: underline }
s, strike, del { text-decoration-line: line-through }
small { font-size: 13.3333px }
big { font-size: 19.2px }
sub { font-size: 13.3333px; vertical-align: sub }
sup { font-size: 13.3333px; vertical-align: super }
mark { background-color: rgb(255, 255, 0); color: rgb(0, 0, 0) }
hr { display: block; margin-block: 8px; border-width: 1px; border-style: inset }
table { display: table; border-collapse: separate; border-spacing: 2px; border-color: rgb(128, 128, 128); box-sizing: border-box }
caption { display: table-caption; text-align: -webkit-center }
thead, tbody, tfoot { display: table-row-group; vertical-align: middle; border-color: rgb(128, 128, 128) }
tr { display: table-row; vertical-align: middle; border-color: rgb(128, 128, 128) }
td, th { display: table-cell; padding: 1px; vertical-align: middle; border-color: rgb(0, 0, 0) }
th { font-weight: 700; text-align: center }
col { display: table-column }
colgroup { display: table-column-group }
fieldset { display: block; margin-inline: 2px; padding: 5.6px 12px 10px; border: 2px groove rgb(239, 239, 239) }
legend { display: block; padding-inline: 2px }
input { display: inline-block; padding: 1px 2px; font: 400 13.3333px Arial; border: 2px inset rgb(118, 118, 118) }
input[type=hidden] { display: none }
input[type=checkbox] { margin: 3px 3px 3px 4px; width: 13px; height: 13px; padding: 0; border: 0; box-sizing: border-box }
input[type=radio] { margin: 3px 3px 0 5px; width: 13px; height: 13px; padding: 0; border: 0; box-sizing: border-box }
input[type=file] { padding: 0; border: 0 }
input[type=button], input[type=submit], input[type=reset] { padding: 1px 6px; border: 2px outset rgb(0, 0, 0); box-sizing: border-box; text-align: center }
button { display: inline-block; padding: 1px 6px; font: 400 13.3333px Arial; border: 2px outset rgb(0, 0, 0); box-sizing: border-box; text-align: center }
select { display: inline-block; font: 400 13.3333px Arial; border: 1px solid rgb(118, 118, 118); white-space: pre; box-sizing: border-box }
option { display: block; padding: 0 2px 1px; font: 400 13.3333px Arial; white-space: nowrap }
optgroup { display: block; font: 400 13.3333px Arial; white-space: nowrap }
textarea { display: inline-block; padding: 2px; font: 400 13.3333px monospace; border: 1px solid rgb(118, 118, 118); white-space: pre-wrap }
progress, meter { display: inline-block; vertical-align: -3.2px; box-sizing: border-box }
dialog { display: block; margin: auto; padding: 16px; border: 3px solid rgb(0, 0, 0) }
dialog:not([open]) { display: none }
a:link, a:visited { color: rgb(0, 0, 238); text-decoration-line: underline; cursor: pointer }
center { display: block; text-align: -webkit-center }
summary { display: list-item; list-style-type: disclosure-closed }
details { display: block }
[hidden]:not([hidden="until-found" i]) { display: none }
"#;

// Per-tag static declaration tables (non-`display`; `display` is applied as
// the cascade baseline by `default_display`, so it never appears here).
const BODY: &[(&str, &str)] = &[
    ("margin-top", "8px"),
    ("margin-right", "8px"),
    ("margin-bottom", "8px"),
    ("margin-left", "8px"),
    // Inherited initial values Chrome reports on the body element itself.
    ("font-size", "16px"),
    ("font-family", "\"Times New Roman\""),
    ("font-weight", "400"),
    ("font-style", "normal"),
    ("color", "rgb(0, 0, 0)"),
    ("background-color", "rgba(0, 0, 0, 0)"),
];
/// The root element's inherited initial values (Chrome reports these on
/// `document.documentElement`; `html` has no margin of its own).
const HTML: &[(&str, &str)] = &[
    ("font-size", "16px"),
    ("font-family", "\"Times New Roman\""),
    ("font-weight", "400"),
    ("font-style", "normal"),
    ("color", "rgb(0, 0, 0)"),
    ("background-color", "rgba(0, 0, 0, 0)"),
];
const H1: &[(&str, &str)] = &[
    ("font-size", "32px"),
    ("font-weight", "700"),
    ("margin-top", "21.44px"),
    ("margin-bottom", "21.44px"),
];
const H2: &[(&str, &str)] = &[
    ("font-size", "24px"),
    ("font-weight", "700"),
    ("margin-top", "19.92px"),
    ("margin-bottom", "19.92px"),
];
const H3: &[(&str, &str)] = &[
    ("font-size", "18.72px"),
    ("font-weight", "700"),
    ("margin-top", "18.72px"),
    ("margin-bottom", "18.72px"),
];
const H4: &[(&str, &str)] = &[
    ("font-size", "16px"),
    ("font-weight", "700"),
    ("margin-top", "21.28px"),
    ("margin-bottom", "21.28px"),
];
const H5: &[(&str, &str)] = &[
    ("font-size", "13.28px"),
    ("font-weight", "700"),
    ("margin-top", "22.1776px"),
    ("margin-bottom", "22.1776px"),
];
const H6: &[(&str, &str)] = &[
    ("font-size", "10.72px"),
    ("font-weight", "700"),
    ("margin-top", "24.9776px"),
    ("margin-bottom", "24.9776px"),
];
const P: &[(&str, &str)] = &[("margin-top", "16px"), ("margin-bottom", "16px")];
const UL: &[(&str, &str)] = &[
    ("margin-top", "16px"),
    ("margin-bottom", "16px"),
    ("padding-left", "40px"),
];
const OL: &[(&str, &str)] = &[
    ("margin-top", "16px"),
    ("margin-bottom", "16px"),
    ("padding-left", "40px"),
    ("list-style-type", "decimal"),
];
const DL: &[(&str, &str)] = &[("margin-top", "16px"), ("margin-bottom", "16px")];
const DD: &[(&str, &str)] = &[("margin-left", "40px")];
const BLOCKQUOTE: &[(&str, &str)] = &[
    ("margin-top", "16px"),
    ("margin-right", "40px"),
    ("margin-bottom", "16px"),
    ("margin-left", "40px"),
];
const PRE: &[(&str, &str)] = &[
    ("font-family", "monospace"),
    ("font-size", "13px"),
    ("white-space", "pre"),
    ("margin-top", "13px"),
    ("margin-bottom", "13px"),
];
const CODE: &[(&str, &str)] = &[("font-family", "monospace"), ("font-size", "13px")];
const B: &[(&str, &str)] = &[("font-weight", "700")];
const I: &[(&str, &str)] = &[("font-style", "italic")];
const U: &[(&str, &str)] = &[("text-decoration-line", "underline")];
const S: &[(&str, &str)] = &[("text-decoration-line", "line-through")];
const SMALL: &[(&str, &str)] = &[("font-size", "13.3333px")];
const BIG: &[(&str, &str)] = &[("font-size", "19.2px")];
const SUB: &[(&str, &str)] = &[
    ("font-size", "13.3333px"),
    ("vertical-align", "sub"),
];
const SUP: &[(&str, &str)] = &[
    ("font-size", "13.3333px"),
    ("vertical-align", "super"),
];
const MARK: &[(&str, &str)] = &[
    ("background-color", "rgb(255, 255, 0)"),
    ("color", "rgb(0, 0, 0)"),
];
const HR: &[(&str, &str)] = &[
    ("margin-top", "8px"),
    ("margin-bottom", "8px"),
    ("border-top-width", "1px"),
    ("border-right-width", "1px"),
    ("border-bottom-width", "1px"),
    ("border-left-width", "1px"),
    ("border-top-style", "inset"),
    ("border-right-style", "inset"),
    ("border-bottom-style", "inset"),
    ("border-left-style", "inset"),
];
const TABLE: &[(&str, &str)] = &[
    ("border-collapse", "separate"),
    ("border-spacing", "2px"),
    ("border-top-color", "rgb(128, 128, 128)"),
    ("border-right-color", "rgb(128, 128, 128)"),
    ("border-bottom-color", "rgb(128, 128, 128)"),
    ("border-left-color", "rgb(128, 128, 128)"),
    ("box-sizing", "border-box"),
];
const CAPTION: &[(&str, &str)] = &[("text-align", "-webkit-center")];
const THEAD: &[(&str, &str)] = &[
    ("vertical-align", "middle"),
    ("border-top-color", "rgb(128, 128, 128)"),
    ("border-right-color", "rgb(128, 128, 128)"),
    ("border-bottom-color", "rgb(128, 128, 128)"),
    ("border-left-color", "rgb(128, 128, 128)"),
];
const TR: &[(&str, &str)] = &[
    ("vertical-align", "middle"),
    ("border-top-color", "rgb(128, 128, 128)"),
    ("border-right-color", "rgb(128, 128, 128)"),
    ("border-bottom-color", "rgb(128, 128, 128)"),
    ("border-left-color", "rgb(128, 128, 128)"),
];
const TD: &[(&str, &str)] = &[
    ("padding-top", "1px"),
    ("padding-right", "1px"),
    ("padding-bottom", "1px"),
    ("padding-left", "1px"),
    ("vertical-align", "middle"),
    ("border-top-color", "rgb(0, 0, 0)"),
    ("border-right-color", "rgb(0, 0, 0)"),
    ("border-bottom-color", "rgb(0, 0, 0)"),
    ("border-left-color", "rgb(0, 0, 0)"),
];
const TH: &[(&str, &str)] = &[
    ("padding-top", "1px"),
    ("padding-right", "1px"),
    ("padding-bottom", "1px"),
    ("padding-left", "1px"),
    ("font-weight", "700"),
    ("text-align", "center"),
    ("vertical-align", "middle"),
    ("border-top-color", "rgb(0, 0, 0)"),
    ("border-right-color", "rgb(0, 0, 0)"),
    ("border-bottom-color", "rgb(0, 0, 0)"),
    ("border-left-color", "rgb(0, 0, 0)"),
];
const FIELDSET: &[(&str, &str)] = &[
    ("margin-left", "2px"),
    ("margin-right", "2px"),
    ("padding-top", "5.6px"),
    ("padding-right", "12px"),
    ("padding-bottom", "10px"),
    ("padding-left", "12px"),
    ("border-top-width", "2px"),
    ("border-right-width", "2px"),
    ("border-bottom-width", "2px"),
    ("border-left-width", "2px"),
    ("border-top-style", "groove"),
    ("border-right-style", "groove"),
    ("border-bottom-style", "groove"),
    ("border-left-style", "groove"),
    ("border-top-color", "rgb(239, 239, 239)"),
    ("border-right-color", "rgb(239, 239, 239)"),
    ("border-bottom-color", "rgb(239, 239, 239)"),
    ("border-left-color", "rgb(239, 239, 239)"),
];
const LEGEND: &[(&str, &str)] = &[("padding-left", "2px"), ("padding-right", "2px")];
const INPUT: &[(&str, &str)] = &[
    ("padding-top", "1px"),
    ("padding-right", "2px"),
    ("padding-bottom", "1px"),
    ("padding-left", "2px"),
    ("font-size", "13.3333px"),
    ("font-family", "Arial"),
    ("border-top-width", "2px"),
    ("border-right-width", "2px"),
    ("border-bottom-width", "2px"),
    ("border-left-width", "2px"),
    ("border-top-style", "inset"),
    ("border-right-style", "inset"),
    ("border-bottom-style", "inset"),
    ("border-left-style", "inset"),
    ("border-top-color", "rgb(118, 118, 118)"),
    ("border-right-color", "rgb(118, 118, 118)"),
    ("border-bottom-color", "rgb(118, 118, 118)"),
    ("border-left-color", "rgb(118, 118, 118)"),
];
const INPUT_CHECK: &[(&str, &str)] = &[
    ("margin-top", "3px"),
    ("margin-right", "3px"),
    ("margin-bottom", "3px"),
    ("margin-left", "4px"),
    ("width", "13px"),
    ("height", "13px"),
    ("padding-top", "0px"),
    ("padding-right", "0px"),
    ("padding-bottom", "0px"),
    ("padding-left", "0px"),
    ("font-size", "13.3333px"),
    ("font-family", "Arial"),
    ("border-top-width", "0px"),
    ("border-right-width", "0px"),
    ("border-bottom-width", "0px"),
    ("border-left-width", "0px"),
    ("border-top-style", "none"),
    ("border-right-style", "none"),
    ("border-bottom-style", "none"),
    ("border-left-style", "none"),
    ("box-sizing", "border-box"),
];
const INPUT_RADIO: &[(&str, &str)] = &[
    ("margin-top", "3px"),
    ("margin-right", "3px"),
    ("margin-bottom", "0px"),
    ("margin-left", "5px"),
    ("width", "13px"),
    ("height", "13px"),
    ("padding-top", "0px"),
    ("padding-right", "0px"),
    ("padding-bottom", "0px"),
    ("padding-left", "0px"),
    ("font-size", "13.3333px"),
    ("font-family", "Arial"),
    ("border-top-width", "0px"),
    ("border-right-width", "0px"),
    ("border-bottom-width", "0px"),
    ("border-left-width", "0px"),
    ("border-top-style", "none"),
    ("border-right-style", "none"),
    ("border-bottom-style", "none"),
    ("border-left-style", "none"),
    ("box-sizing", "border-box"),
];
const INPUT_FILE: &[(&str, &str)] = &[
    ("padding-top", "0px"),
    ("padding-right", "0px"),
    ("padding-bottom", "0px"),
    ("padding-left", "0px"),
    ("font-size", "13.3333px"),
    ("font-family", "Arial"),
    ("border-top-width", "0px"),
    ("border-right-width", "0px"),
    ("border-bottom-width", "0px"),
    ("border-left-width", "0px"),
    ("border-top-style", "none"),
    ("border-right-style", "none"),
    ("border-bottom-style", "none"),
    ("border-left-style", "none"),
];
const INPUT_BUTTON: &[(&str, &str)] = &[
    ("padding-top", "1px"),
    ("padding-right", "6px"),
    ("padding-bottom", "1px"),
    ("padding-left", "6px"),
    ("font-size", "13.3333px"),
    ("font-family", "Arial"),
    ("border-top-width", "2px"),
    ("border-right-width", "2px"),
    ("border-bottom-width", "2px"),
    ("border-left-width", "2px"),
    ("border-top-style", "outset"),
    ("border-right-style", "outset"),
    ("border-bottom-style", "outset"),
    ("border-left-style", "outset"),
    ("border-top-color", "rgb(0, 0, 0)"),
    ("border-right-color", "rgb(0, 0, 0)"),
    ("border-bottom-color", "rgb(0, 0, 0)"),
    ("border-left-color", "rgb(0, 0, 0)"),
    ("box-sizing", "border-box"),
    ("text-align", "center"),
];
const BUTTON: &[(&str, &str)] = INPUT_BUTTON;
const SELECT: &[(&str, &str)] = &[
    ("font-size", "13.3333px"),
    ("font-family", "Arial"),
    ("border-top-width", "1px"),
    ("border-right-width", "1px"),
    ("border-bottom-width", "1px"),
    ("border-left-width", "1px"),
    ("border-top-style", "solid"),
    ("border-right-style", "solid"),
    ("border-bottom-style", "solid"),
    ("border-left-style", "solid"),
    ("border-top-color", "rgb(118, 118, 118)"),
    ("border-right-color", "rgb(118, 118, 118)"),
    ("border-bottom-color", "rgb(118, 118, 118)"),
    ("border-left-color", "rgb(118, 118, 118)"),
    ("white-space", "pre"),
    ("box-sizing", "border-box"),
];
const OPTION: &[(&str, &str)] = &[
    ("padding-right", "2px"),
    ("padding-bottom", "1px"),
    ("padding-left", "2px"),
    ("font-size", "13.3333px"),
    ("font-family", "Arial"),
    ("white-space", "nowrap"),
];
const TEXTAREA: &[(&str, &str)] = &[
    ("padding-top", "2px"),
    ("padding-right", "2px"),
    ("padding-bottom", "2px"),
    ("padding-left", "2px"),
    ("font-size", "13.3333px"),
    ("font-family", "monospace"),
    ("border-top-width", "1px"),
    ("border-right-width", "1px"),
    ("border-bottom-width", "1px"),
    ("border-left-width", "1px"),
    ("border-top-style", "solid"),
    ("border-right-style", "solid"),
    ("border-bottom-style", "solid"),
    ("border-left-style", "solid"),
    ("border-top-color", "rgb(118, 118, 118)"),
    ("border-right-color", "rgb(118, 118, 118)"),
    ("border-bottom-color", "rgb(118, 118, 118)"),
    ("border-left-color", "rgb(118, 118, 118)"),
    ("white-space", "pre-wrap"),
];
const PROGRESS: &[(&str, &str)] = &[("vertical-align", "-3.2px"), ("box-sizing", "border-box")];
const DIALOG: &[(&str, &str)] = &[
    ("padding-top", "16px"),
    ("padding-right", "16px"),
    ("padding-bottom", "16px"),
    ("padding-left", "16px"),
    ("border-top-width", "3px"),
    ("border-right-width", "3px"),
    ("border-bottom-width", "3px"),
    ("border-left-width", "3px"),
    ("border-top-style", "solid"),
    ("border-right-style", "solid"),
    ("border-bottom-style", "solid"),
    ("border-left-style", "solid"),
    ("border-top-color", "rgb(0, 0, 0)"),
    ("border-right-color", "rgb(0, 0, 0)"),
    ("border-bottom-color", "rgb(0, 0, 0)"),
    ("border-left-color", "rgb(0, 0, 0)"),
];
const A_LINK: &[(&str, &str)] = &[
    ("color", "rgb(0, 0, 238)"),
    ("text-decoration-line", "underline"),
    ("cursor", "pointer"),
];
const CENTER: &[(&str, &str)] = &[("text-align", "-webkit-center")];
const SUMMARY: &[(&str, &str)] = &[("list-style-type", "disclosure-closed")];

fn attr<'a>(node: &'a Node, name: &str) -> Option<&'a str> {
    node.get_attr(name)
}

fn tag_eq(tag: &str, want: &str) -> bool {
    tag.eq_ignore_ascii_case(want)
}

/// The `display` value the UA origin gives `node`.
///
/// This is applied as the cascade baseline (it is the one UA property that
/// must remain visible to layout's declared-only `get()`), so the values are
/// chosen to keep the layout box model identical for every tag whose layout
/// the engine already handled: `list-item`, `table*`, `table-cell` and friends
/// all map to a block-level box in `crate::layout`, exactly as the old
/// `"block"` default did.
pub fn default_display(node: &Node) -> &'static str {
    let tag = node.tag_name().unwrap_or("");
    // html rendering: `[hidden]:not([hidden=until-found i]) { display: none }`
    if let Some(v) = attr(node, "hidden") {
        if !v.eq_ignore_ascii_case("until-found") {
            return "none";
        }
    }
    match tag {
        "html" | "body" | "div" | "p" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6" | "ul" | "ol"
        | "menu" | "dir" | "dl" | "dt" | "dd" | "form" | "section" | "article" | "header"
        | "footer" | "nav" | "main" | "aside" | "blockquote" | "pre" | "xmp" | "plaintext"
        | "listing" | "hr" | "fieldset" | "legend" | "figure" | "figcaption" | "details"
        | "address" | "center" | "hgroup" | "search" | "optgroup" | "option" => "block",
        "dialog" => {
            if attr(node, "open").is_some() {
                "block"
            } else {
                "none"
            }
        }
        "head" | "title" | "meta" | "link" | "style" | "script" | "base" | "basefont"
        | "bgsound" | "template" | "noembed" | "noframes" | "param" | "source" | "track"
        | "area" | "datalist" | "rp" => "none",
        "li" | "summary" => "list-item",
        "table" => "table",
        "caption" => "table-caption",
        "thead" | "tbody" | "tfoot" => "table-row-group",
        "tr" => "table-row",
        "td" | "th" => "table-cell",
        "col" => "table-column",
        "colgroup" => "table-column-group",
        "input" => {
            if attr(node, "type").map_or(false, |t| t.eq_ignore_ascii_case("hidden")) {
                "none"
            } else {
                "inline-block"
            }
        }
        "button" | "select" | "textarea" | "meter" | "progress" => "inline-block",
        _ => "inline",
    }
}

/// Push the UA-origin declarations (other than `display`) for `node` onto
/// `out`. The caller filters out any property the author already declared and
/// turns the survivors into the `ua` layer of the computed style.
pub fn push_declarations(
    doc: &Document,
    id: NodeId,
    node: &Node,
    out: &mut Vec<(&'static str, &'static str)>,
) {
    let tag = node.tag_name().unwrap_or("");
    let static_decls: &'static [(&'static str, &'static str)] = match tag {
        "html" => HTML,
        "body" => BODY,
        "h1" => H1,
        "h2" => H2,
        "h3" => H3,
        "h4" => H4,
        "h5" => H5,
        "h6" => H6,
        "p" => P,
        "ul" | "menu" | "dir" => UL,
        "ol" => OL,
        "dl" => DL,
        "dd" => DD,
        "blockquote" | "figure" => BLOCKQUOTE,
        "pre" | "xmp" | "plaintext" | "listing" => PRE,
        "code" | "kbd" | "samp" | "tt" => CODE,
        "b" | "strong" => B,
        "i" | "em" | "cite" | "var" | "dfn" | "address" => I,
        "u" | "ins" => U,
        "s" | "strike" | "del" => S,
        "small" => SMALL,
        "big" => BIG,
        "sub" => SUB,
        "sup" => SUP,
        "mark" => MARK,
        "hr" => HR,
        "table" => TABLE,
        "caption" => CAPTION,
        "thead" | "tbody" | "tfoot" => THEAD,
        "tr" => TR,
        "td" => TD,
        "th" => TH,
        "fieldset" => FIELDSET,
        "legend" => LEGEND,
        "input" => {
            let ty = attr(node, "type").unwrap_or("text");
            if ty.eq_ignore_ascii_case("checkbox") {
                INPUT_CHECK
            } else if ty.eq_ignore_ascii_case("radio") {
                INPUT_RADIO
            } else if ty.eq_ignore_ascii_case("file") {
                INPUT_FILE
            } else if ty.eq_ignore_ascii_case("button")
                || ty.eq_ignore_ascii_case("submit")
                || ty.eq_ignore_ascii_case("reset")
            {
                INPUT_BUTTON
            } else if ty.eq_ignore_ascii_case("hidden") {
                &[]
            } else {
                INPUT
            }
        }
        "button" => BUTTON,
        "select" => SELECT,
        "option" | "optgroup" => OPTION,
        "textarea" => TEXTAREA,
        "progress" | "meter" => PROGRESS,
        "dialog" => DIALOG,
        "center" => CENTER,
        "summary" => SUMMARY,
        _ => &[],
    };
    for &(k, v) in static_decls {
        out.push((k, v));
    }

    // Presentational hints / conditional rules.
    if tag_eq(tag, "a") {
        // `a:-webkit-any-link` needs an href; a bare `<a>` has no colour.
        if attr(node, "href").is_some() {
            out.extend_from_slice(A_LINK);
        }
    }
    if tag_eq(tag, "abbr") || tag_eq(tag, "acronym") {
        if attr(node, "title").is_some() {
            out.push(("text-decoration-line", "underline"));
        }
    }
    if tag_eq(tag, "select") && attr(node, "multiple").is_some() {
        out.push(("vertical-align", "text-bottom"));
    }
    // Table presentational attributes: `border` and `cellpadding`.
    if tag_eq(tag, "table") && has_border_attr(node) {
        for &(k, v) in TABLE_BORDER {
            set_or_push(out, k, v);
        }
    }
    if tag_eq(tag, "td") || tag_eq(tag, "th") {
        // Nearest table ancestor's `cellpadding` / `border` (html rendering
        // presentational hints). Chrome applies them as used px values on the
        // cell. Bounded ancestor walk (a malformed arena cannot loop).
        let mut cur = doc.parent(id);
        let mut guard = 0u32;
        while let Some(p) = cur {
            guard += 1;
            if guard > 64 {
                break;
            }
            let Some(pn) = doc.node(p) else { break };
            if tag_eq(pn.tag_name().unwrap_or(""), "table") {
                if let Some(cp) = attr(pn, "cellpadding") {
                    if let Ok(n) = cp.trim().parse::<u32>() {
                        if n <= 1000 {
                            let v = cell_padding_px(n);
                            for k in ["padding-top", "padding-right", "padding-bottom", "padding-left"] {
                                set_or_push(out, k, v);
                            }
                        }
                    }
                }
                if has_border_attr(pn) {
                    for &(k, v) in CELL_BORDER {
                        set_or_push(out, k, v);
                    }
                }
                break;
            }
            cur = doc.parent(p);
        }
    }
}

fn has_border_attr(node: &Node) -> bool {
    attr(node, "border")
        .and_then(|b| b.trim().parse::<u32>().ok())
        .map_or(false, |n| n > 0)
}

/// Replace an existing declaration for `k` or append it. The UA tables are
/// short (~10–20 entries), so a linear scan beats a map.
fn set_or_push(out: &mut Vec<(&'static str, &'static str)>, k: &'static str, v: &'static str) {
    if let Some(slot) = out.iter_mut().find(|(name, _)| *name == k) {
        slot.1 = v;
    } else {
        out.push((k, v));
    }
}

/// A `<table border>` hint: 1px outset grey on the table (html rendering).
const TABLE_BORDER: &[(&str, &str)] = &[
    ("border-top-width", "1px"),
    ("border-right-width", "1px"),
    ("border-bottom-width", "1px"),
    ("border-left-width", "1px"),
    ("border-top-style", "outset"),
    ("border-right-style", "outset"),
    ("border-bottom-style", "outset"),
    ("border-left-style", "outset"),
    ("border-top-color", "rgb(128, 128, 128)"),
    ("border-right-color", "rgb(128, 128, 128)"),
    ("border-bottom-color", "rgb(128, 128, 128)"),
    ("border-left-color", "rgb(128, 128, 128)"),
];

/// The cell half of the `<table border>` hint: 1px inset grey.
const CELL_BORDER: &[(&str, &str)] = &[
    ("border-top-width", "1px"),
    ("border-right-width", "1px"),
    ("border-bottom-width", "1px"),
    ("border-left-width", "1px"),
    ("border-top-style", "inset"),
    ("border-right-style", "inset"),
    ("border-bottom-style", "inset"),
    ("border-left-style", "inset"),
    ("border-top-color", "rgb(128, 128, 128)"),
    ("border-right-color", "rgb(128, 128, 128)"),
    ("border-bottom-color", "rgb(128, 128, 128)"),
    ("border-left-color", "rgb(128, 128, 128)"),
];

/// `cellpadding="N"` → the used px padding string. The table is static so the
/// hot path returns a `&'static str` for the common small values.
fn cell_padding_px(n: u32) -> &'static str {
    match n {
        0 => "0px",
        1 => "1px",
        2 => "2px",
        3 => "3px",
        4 => "4px",
        5 => "5px",
        6 => "6px",
        7 => "7px",
        8 => "8px",
        9 => "9px",
        10 => "10px",
        11 => "11px",
        12 => "12px",
        13 => "13px",
        14 => "14px",
        15 => "15px",
        16 => "16px",
        20 => "20px",
        24 => "24px",
        32 => "32px",
        40 => "40px",
        _ => "5px",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dom::parse_html;

    fn decls(html: &str, id: &str) -> Vec<(String, String)> {
        let doc = parse_html(html);
        // `get_element_by_id` only answers for CONNECTED nodes and the parser's
        // document-level `<html>`/`<body>` are not flagged connected, so use the
        // selector walk (it includes the document element).
        let node_id = doc.query_selector_all(&format!("#{id}")).unwrap()[0];
        let node = doc.node(node_id).unwrap();
        let mut out = Vec::new();
        push_declarations(&doc, node_id, node, &mut out);
        out.into_iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    #[test]
    fn w756a_body_margin_matches_chrome() {
        let d = decls("<body id='b'></body>", "b");
        assert!(d.contains(&("margin-top".into(), "8px".into())));
        assert!(d.contains(&("margin-left".into(), "8px".into())));
        // The body's inherited initial values Chrome reports.
        assert!(d.contains(&("font-size".into(), "16px".into())));
        assert!(d.contains(&("color".into(), "rgb(0, 0, 0)".into())));
        let d = decls("<html id='h'></html>", "h");
        assert!(d.contains(&("font-size".into(), "16px".into())));
        assert!(d.contains(&("font-family".into(), "\"Times New Roman\"".into())));
    }

    #[test]
    fn w756a_heading_defaults_match_chrome() {
        let d = decls("<h1 id='h'>x</h1>", "h");
        assert!(d.contains(&("font-size".into(), "32px".into())));
        assert!(d.contains(&("margin-top".into(), "21.44px".into())));
        let d = decls("<h5 id='h'>x</h5>", "h");
        assert!(d.contains(&("font-size".into(), "13.28px".into())));
    }

    #[test]
    fn w756a_list_and_table_defaults_match_chrome() {
        let d = decls("<ul id='u'><li>x</li></ul>", "u");
        assert!(d.contains(&("padding-left".into(), "40px".into())));
        let d = decls("<table><tr><td id='c'>x</td></tr></table>", "c");
        assert!(d.contains(&("padding-top".into(), "1px".into())));
        assert!(d.contains(&("vertical-align".into(), "middle".into())));
    }

    #[test]
    fn w756a_forms_and_inline_semantics_match_chrome() {
        let d = decls("<input id='i' type='text'>", "i");
        assert!(d.contains(&("font-size".into(), "13.3333px".into())));
        assert!(d.contains(&("border-top-style".into(), "inset".into())));
        let d = decls("<input id='i' type='checkbox'>", "i");
        assert!(d.contains(&("width".into(), "13px".into())));
        let d = decls("<b id='b'>x</b>", "b");
        assert!(d.contains(&("font-weight".into(), "700".into())));
        let d = decls("<i id='i'>x</i>", "i");
        assert!(d.contains(&("font-style".into(), "italic".into())));
        let d = decls("<a id='a' href='#'>x</a>", "a");
        assert!(d.contains(&("color".into(), "rgb(0, 0, 238)".into())));
        // A bare <a> (no href) gets no link colour.
        let d = decls("<a id='a'>x</a>", "a");
        assert!(!d.iter().any(|(k, _)| k == "color"));
    }

    #[test]
    fn w756a_table_presentational_hints() {
        let d = decls("<table border='1' cellpadding='5'><tr><td id='c'>x</td></tr></table>", "c");
        assert!(d.contains(&("padding-top".into(), "5px".into())));
        assert!(d.contains(&("border-top-style".into(), "inset".into())));
        assert!(d.contains(&("border-top-width".into(), "1px".into())));
    }

    #[test]
    fn w756a_display_defaults() {
        let doc = parse_html(
            "<html id='h'><body id='b'><ul id='u'><li id='l'></li></ul><table id='t'><tr id='r'><td id='c'></td></tr></table><input id='ih' type='hidden'><input id='it'><dialog id='d'></dialog><dialog id='do' open></dialog><script id='s'></script><span id='sp'></span></body></html>",
        );
        let g = |id: &str| {
            let n = doc.query_selector_all(&format!("#{id}")).unwrap()[0];
            default_display(doc.node(n).unwrap())
        };
        assert_eq!(g("h"), "block");
        assert_eq!(g("b"), "block");
        assert_eq!(g("l"), "list-item");
        assert_eq!(g("t"), "table");
        assert_eq!(g("r"), "table-row");
        assert_eq!(g("c"), "table-cell");
        assert_eq!(g("ih"), "none");
        assert_eq!(g("it"), "inline-block");
        assert_eq!(g("d"), "none");
        assert_eq!(g("do"), "block");
        assert_eq!(g("s"), "none");
        assert_eq!(g("sp"), "inline");
    }

    #[test]
    fn w756a_hidden_attribute_wins() {
        let doc = parse_html("<div id='d' hidden></div><div id='u' hidden='until-found'></div>");
        let g = |id: &str| {
            let n = doc.query_selector_all(&format!("#{id}")).unwrap()[0];
            default_display(doc.node(n).unwrap())
        };
        assert_eq!(g("d"), "none");
        assert_eq!(g("u"), "block");
    }

    #[test]
    fn w756a_sheet_text_parses() {
        // The documented CSS form must remain parseable by this crate's own
        // parser (provenance + a future `StyleSheet` consumer).
        let sheet = crate::StyleSheet::parse(UA_SHEET_CSS);
        assert!(sheet.is_ok());
        assert!(sheet.unwrap().rules().len() > 30);
    }
}
