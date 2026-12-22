use crate::arena::NodeData;
use crate::document::Document;
use crate::inline_str::InlineStr;
use crate::node::NodeId;
use smallvec::SmallVec;
use std::time::Instant;

/// KYVELIX-W89B: namespaces (html spec "foreign content").
const NS_HTML: &str = "http://www.w3.org/1999/xhtml";
const NS_SVG: &str = "http://www.w3.org/2000/svg";
const NS_MATH: &str = "http://www.w3.org/1998/Math/MathML";
/// KYVELIX-W89B: the XML namespace — only reachable as a fragment *context*
/// element (`#document-fragment xml xml`), never from a start tag.
const NS_XML: &str = "http://www.w3.org/XML/1998/namespace";

/// KYVELIX-W89B: html spec "adjust SVG attributes" — the attribute names
/// that keep a non-lowercase spelling inside SVG content.
const SVG_ATTR_ADJUST: &[(&str, &str)] = &[
    ("attributename", "attributeName"),
    ("attributetype", "attributeType"),
    ("basefrequency", "baseFrequency"),
    ("baseprofile", "baseProfile"),
    ("calcmode", "calcMode"),
    ("clippathunits", "clipPathUnits"),
    ("diffuseconstant", "diffuseConstant"),
    ("edgemode", "edgeMode"),
    ("filterunits", "filterUnits"),
    ("glyphref", "glyphRef"),
    ("gradienttransform", "gradientTransform"),
    ("gradientunits", "gradientUnits"),
    ("kernelmatrix", "kernelMatrix"),
    ("kernelunitlength", "kernelUnitLength"),
    ("keypoints", "keyPoints"),
    ("keysplines", "keySplines"),
    ("keytimes", "keyTimes"),
    ("lengthadjust", "lengthAdjust"),
    ("limitingconeangle", "limitingConeAngle"),
    ("markerheight", "markerHeight"),
    ("markerunits", "markerUnits"),
    ("markerwidth", "markerWidth"),
    ("maskcontentunits", "maskContentUnits"),
    ("maskunits", "maskUnits"),
    ("numoctaves", "numOctaves"),
    ("pathlength", "pathLength"),
    ("patterncontentunits", "patternContentUnits"),
    ("patterntransform", "patternTransform"),
    ("patternunits", "patternUnits"),
    ("pointsatx", "pointsAtX"),
    ("pointsaty", "pointsAtY"),
    ("pointsatz", "pointsAtZ"),
    ("preservealpha", "preserveAlpha"),
    ("preserveaspectratio", "preserveAspectRatio"),
    ("primitiveunits", "primitiveUnits"),
    ("refx", "refX"),
    ("refy", "refY"),
    ("repeatcount", "repeatCount"),
    ("repeatdur", "repeatDur"),
    ("requiredextensions", "requiredExtensions"),
    ("requiredfeatures", "requiredFeatures"),
    ("specularconstant", "specularConstant"),
    ("specularexponent", "specularExponent"),
    ("spreadmethod", "spreadMethod"),
    ("startoffset", "startOffset"),
    ("stddeviation", "stdDeviation"),
    ("stitchtiles", "stitchTiles"),
    ("surfacescale", "surfaceScale"),
    ("systemlanguage", "systemLanguage"),
    ("tablevalues", "tableValues"),
    ("targetx", "targetX"),
    ("targety", "targetY"),
    ("textlength", "textLength"),
    ("viewbox", "viewBox"),
    ("viewtarget", "viewTarget"),
    ("xchannelselector", "xChannelSelector"),
    ("ychannelselector", "yChannelSelector"),
    ("zoomandpan", "zoomAndPan"),
    // KYVELIX-W89B: html spec "adjust SVG attributes" — the xml:* attributes
    // are renamed to their space-separated form; any other xml:* attribute
    // (xml:baaah, xml:base) is left alone (WPT webkit02.dat case 22).
    ("xml:lang", "xml lang"),
    ("xml:space", "xml space"),
];

/// KYVELIX-W89B: html spec "adjust SVG tag names" — the SVG element names
/// that keep a camelCase spelling (the tokenizer lowercases tag names).
const SVG_TAG_ADJUST: &[(&str, &str)] = &[
    ("altglyph", "altGlyph"),
    ("altglyphdef", "altGlyphDef"),
    ("altglyphitem", "altGlyphItem"),
    ("animatecolor", "animateColor"),
    ("animatemotion", "animateMotion"),
    ("animatetransform", "animateTransform"),
    ("clippath", "clipPath"),
    ("feblend", "feBlend"),
    ("fecolormatrix", "feColorMatrix"),
    ("fecomponenttransfer", "feComponentTransfer"),
    ("fecomposite", "feComposite"),
    ("feconvolvematrix", "feConvolveMatrix"),
    ("fediffuselighting", "feDiffuseLighting"),
    ("fedisplacementmap", "feDisplacementMap"),
    ("fedistantlight", "feDistantLight"),
    ("fedropshadow", "feDropShadow"),
    ("feflood", "feFlood"),
    ("fefunca", "feFuncA"),
    ("fefuncb", "feFuncB"),
    ("fefuncg", "feFuncG"),
    ("fefuncr", "feFuncR"),
    ("fegaussianblur", "feGaussianBlur"),
    ("feimage", "feImage"),
    ("femerge", "feMerge"),
    ("femergenode", "feMergeNode"),
    ("femorphology", "feMorphology"),
    ("feoffset", "feOffset"),
    ("fepointlight", "fePointLight"),
    ("fespecularlighting", "feSpecularLighting"),
    ("fespotlight", "feSpotLight"),
    ("fetile", "feTile"),
    ("feturbulence", "feTurbulence"),
    ("foreignobject", "foreignObject"),
    ("glyphref", "glyphRef"),
    ("lineargradient", "linearGradient"),
    ("radialgradient", "radialGradient"),
    ("textpath", "textPath"),
];

/// KYVELIX-W89B: html spec "adjust MathML attributes".
const MATHML_ATTR_ADJUST: &[(&str, &str)] = &[
    ("definitionurl", "definitionURL"),
    // KYVELIX-W89B: html spec "adjust foreign attributes" — the xml:lang /
    // xml:space entries apply to MathML as well as SVG (WPT tests9.dat
    // cases 24-26: `<math><mi xml:lang=en>` → `xml lang`).
    ("xml:lang", "xml lang"),
    ("xml:space", "xml space"),
];

/// KYVELIX-W421A: native Rust parser phase profile (only populated by
/// `parse_html_profiled` / `parse_html_fragment_profiled`; zero overhead in
/// the normal path). Times are nanoseconds; counts are exact for instrumented
/// call sites (`create_element_with_attrs` element create + attr loop, and
/// parser `append_child`/`insert_before` helpers).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ParseProfile {
    pub total_ns: u64,
    /// KYVELIX-W435A: preprocessing (`\r` normalization scan) time.
    pub preprocess_ns: u64,
    /// KYVELIX-W435A: capacity pre-reserve scan time.
    pub reserve_ns: u64,
    pub tokenize_ns: u64,
    /// KYVELIX-W435A: tokenizer breakdown (subset of `tokenize_ns`).
    pub tok_data_ns: u64,
    pub tok_start_ns: u64,
    pub tok_end_ns: u64,
    pub tok_rawtext_ns: u64,
    pub tok_comment_ns: u64,
    pub tok_doctype_ns: u64,
    pub tok_eof_ns: u64,
    /// KYVELIX-W435A: tag-name scan and attribute-value decode inside start tags.
    pub tag_name_scan_ns: u64,
    pub attr_value_ns: u64,
    /// KYVELIX-W435A: tree-builder breakdown by token class.
    pub tree_start_ns: u64,
    pub tree_end_ns: u64,
    pub tree_text_ns: u64,
    pub tree_other_ns: u64,
    pub tree_ns: u64,
    /// Element creation inside `create_element_with_attrs`.
    pub alloc_ns: u64,
    /// Attribute loop (lookup + set_attr) inside `create_element_with_attrs`.
    pub attr_ns: u64,
    /// Insertion (`Document::append_child` / `insert_before`) via parser helpers.
    pub insert_ns: u64,
    pub tokens: u64,
    /// KYVELIX-W435A: scope-cache activity.
    pub scope_queries: u64,
    pub scope_rebuilds: u64,
    pub scope_push_checks: u64,
    pub start_tags: u64,
    pub end_tags: u64,
    pub text_tokens: u64,
    pub char_tokens: u64,
    pub comment_tokens: u64,
    pub doctype_tokens: u64,
    /// Sum of attributes seen on start-tag tokens.
    pub attrs: u64,
    pub elements_created: u64,
    pub insertions: u64,
}


/// KYVELIX-W435A: current stage for allocation attribution while a profiled
/// parse is running (0 when not profiling). Updated only on the
/// `profiling == true` path; the normal parser never writes it.
pub const PROFILE_STAGE_OTHER: u8 = 0;
pub const PROFILE_STAGE_TOKEN_DATA: u8 = 1;
pub const PROFILE_STAGE_TOKEN_TAG: u8 = 2;
pub const PROFILE_STAGE_TOKEN_ATTR: u8 = 3;
pub const PROFILE_STAGE_TOKEN_ATTR_VALUE: u8 = 4;
pub const PROFILE_STAGE_TOKEN_RAWTEXT: u8 = 5;
pub const PROFILE_STAGE_TOKEN_COMMENT: u8 = 6;
pub const PROFILE_STAGE_TREE_CREATE: u8 = 7;
pub const PROFILE_STAGE_TREE_ATTR: u8 = 8;
pub const PROFILE_STAGE_TREE_INSERT: u8 = 9;
pub const PROFILE_STAGE_TREE_TEXT: u8 = 10;
pub const PROFILE_STAGE_TREE_OTHER: u8 = 11;
pub const PROFILE_STAGE_COUNT: usize = 12;
pub static PROFILE_ALLOC_STAGE: std::sync::atomic::AtomicU8 =
    std::sync::atomic::AtomicU8::new(PROFILE_STAGE_OTHER);

#[inline]
fn profile_stage(on: bool, stage: u8) {
    if on {
        PROFILE_ALLOC_STAGE.store(stage, std::sync::atomic::Ordering::Relaxed);
    }
}

pub fn parse_html(html: &str) -> Document {
    // KYVELIX-W89B: html spec "preprocessing the input stream" — U+000D
    // CARRIAGE RETURN and U+000D U+000A pairs are replaced by a single
    // U+000A LINE FEED before tokenization (WPT domjs-unsafe.dat expects
    // `<svg><![CDATA[foo\rbar]]>` to serialize as `"foo\nbar"`).
    let normalized;
    let input: &str = if contains_byte(html.as_bytes(), b'\r') {
        normalized = html.replace("\r\n", "\n").replace('\r', "\n");
        &normalized
    } else {
        html
    };
    let parser = HtmlParser::new(input);
    parser.parse()
}

/// KYVELIX-W428A: parse `html` into an existing `Document`, clearing it
/// first while retaining the SoA column/payload capacities. Output is
/// identical to [`parse_html`] (same parser, same EOF synthesis); used by
/// the streaming fast path to avoid re-growing the arena on every partial
/// reparse and on `finish`.
pub fn parse_html_into(html: &str, doc: &mut Document) {
    let normalized;
    let input: &str = if contains_byte(html.as_bytes(), b'\r') {
        normalized = html.replace("\r\n", "\n").replace('\r', "\n");
        &normalized
    } else {
        html
    };
    doc.clear_retain_capacity();
    let parser = HtmlParser::new_with_doc(input, std::mem::take(doc));
    *doc = parser.parse();
}

/// KYVELIX-W421A: instrumented full-document parse (see [`ParseProfile`]).
pub fn parse_html_profiled(html: &str) -> (Document, ParseProfile) {
    let t0 = Instant::now();
    let normalized;
    let input: &str = if contains_byte(html.as_bytes(), b'\r') {
        normalized = html.replace("\r\n", "\n").replace('\r', "\n");
        &normalized
    } else {
        html
    };
    let preprocess_ns = t0.elapsed().as_nanos() as u64;
    let mut parser = HtmlParser::new(input);
    parser.profiling = true;
    let (doc, mut profile) = parser.parse_impl();
    profile.preprocess_ns = preprocess_ns;
    profile.total_ns = t0.elapsed().as_nanos() as u64;
    (doc, profile)
}

/// KYVELIX-W421A: instrumented fragment parse (innerHTML-style context).
pub fn parse_html_fragment_profiled(html: &str, context: &str) -> (Document, ParseProfile) {
    let t0 = Instant::now();
    let normalized;
    let input: &str = if contains_byte(html.as_bytes(), b'\r') {
        normalized = html.replace("\r\n", "\n").replace('\r', "\n");
        &normalized
    } else {
        html
    };
    let mut parser = HtmlParser::new(input);
    parser.setup_fragment(context);
    parser.profiling = true;
    let (doc, mut profile) = parser.parse_fragment_impl();
    profile.total_ns = t0.elapsed().as_nanos() as u64;
    (doc, profile)
}

/// KYVELIX-W89B: html spec "the HTML fragment parsing algorithm" — parse
/// `html` as a fragment whose context element is `context`.
///
/// `context` is the `.dat` `#document-fragment` line: either a bare tag name
/// (`"div"`, `"title"`, `"plaintext"`, …) or `"<ns> <tag>"` for a foreign
/// context (`"svg path"`, `"math mi"`, `"svg foreignObject"`, `"xml xml"`).
///
/// The returned `Document` holds a synthetic `html` root whose only child is
/// the context element; **the fragment's nodes are the context element's
/// children** (mirroring `element.innerHTML = …` and the WPT
/// `resources/test.js` innerHTML runner, which serializes the container).
pub fn parse_html_fragment(html: &str, context: &str) -> Document {
    let normalized;
    let input: &str = if contains_byte(html.as_bytes(), b'\r') {
        normalized = html.replace("\r\n", "\n").replace('\r', "\n");
        &normalized
    } else {
        html
    };
    let mut parser = HtmlParser::new(input);
    parser.setup_fragment(context);
    parser.parse_fragment()
}

/// KYVELIX-W89B: the namespace of a foreign fragment context element
/// (`svg`/`math`/`xml` prefix from the `.dat` `#document-fragment` line).
fn fragment_ns(prefix: &str) -> Option<&'static str> {
    if prefix.eq_ignore_ascii_case("svg") {
        Some(NS_SVG)
    } else if prefix.eq_ignore_ascii_case("math") || prefix.eq_ignore_ascii_case("mathml") {
        Some(NS_MATH)
    } else if prefix.eq_ignore_ascii_case("xml") {
        Some(NS_XML)
    } else {
        None
    }
}


/// KYVELIX-W400A: interned HTML name carried by start-tag tokens. A bounded,
/// compile-time table covers the HTML/SVG/MathML tag and attribute names that
/// actually repeat in documents; anything else is owned. The table is the
/// "crate-scoped interner with no unbounded growth": no runtime map and no
/// per-name leak.
/// KYVELIX-W435A: interned/inline token name. Unknown tag/attribute names
/// up to 24 bytes are stored inline (lowercased) instead of allocating a
/// String for the token lifetime; longer/edge names fall back to `Owned`.
#[derive(Clone)]
pub(crate) enum IName {
    Borrowed(&'static str),
    Inline { len: u8, buf: [u8; 16] },
    Owned(String),
}

impl IName {
    #[inline]
    fn as_str(&self) -> &str {
        match self {
            IName::Borrowed(s) => s,
            IName::Owned(s) => s.as_str(),
            IName::Inline { len, buf } => {
                // SAFETY: Inline is only constructed from a valid `&str`
                // slice with ASCII-only lowercasing, which preserves UTF-8.
                unsafe { std::str::from_utf8_unchecked(&buf[..*len as usize]) }
            }
        }
    }
    #[inline]
    fn is_empty(&self) -> bool {
        self.as_str().is_empty()
    }

    /// KYVELIX-W471A: convert to the compact DOM name type. Known table
    /// names stay `&'static str` (zero allocation); unknown long names go
    /// through the document interner.
    #[inline]
    fn to_name_str(&self, interner: &mut crate::name_str::StrInterner) -> crate::name_str::NameStr {
        match self {
            IName::Borrowed(s) => crate::name_str::NameStr::from_static(s),
            IName::Inline { .. } => crate::name_str::NameStr::from_str_interned(self.as_str(), interner),
            IName::Owned(s) => crate::name_str::NameStr::from_str_interned(s.as_str(), interner),
        }
    }
}
impl std::ops::Deref for IName {
    type Target = str;
    #[inline]
    fn deref(&self) -> &str { self.as_str() }
}
impl AsRef<str> for IName {
    #[inline]
    fn as_ref(&self) -> &str { self.as_str() }
}
impl std::fmt::Debug for IName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(self.as_str(), f)
    }
}
impl PartialEq<str> for IName {
    #[inline]
    fn eq(&self, other: &str) -> bool { self.as_str() == other }
}
impl PartialEq<&str> for IName {
    #[inline]
    fn eq(&self, other: &&str) -> bool { self.as_str() == *other }
}
impl PartialEq for IName {
    #[inline]
    fn eq(&self, other: &Self) -> bool { self.as_str() == other.as_str() }
}
impl PartialEq<String> for IName {
    #[inline]
    fn eq(&self, other: &String) -> bool { self.as_str() == other.as_str() }
}

static KNOWN_TAGS: &[&str] = &[
    "a",
    "abbr",
    "address",
    "altglyph",
    "altglyphdef",
    "altglyphitem",
    "animatecolor",
    "animatemotion",
    "animatetransform",
    "annotation-xml",
    "applet",
    "area",
    "article",
    "aside",
    "audio",
    "b",
    "base",
    "basefont",
    "bdi",
    "bdo",
    "bgsound",
    "big",
    "blockquote",
    "body",
    "br",
    "button",
    "canvas",
    "caption",
    "center",
    "circle",
    "cite",
    "clippath",
    "code",
    "col",
    "colgroup",
    "data",
    "datalist",
    "dd",
    "defs",
    "del",
    "desc",
    "details",
    "dfn",
    "dialog",
    "dir",
    "div",
    "dl",
    "dt",
    "em",
    "embed",
    "feblend",
    "fecolormatrix",
    "fecomponenttransfer",
    "fecomposite",
    "feconvolvematrix",
    "fediffuselighting",
    "fedisplacementmap",
    "fedistantlight",
    "fedropshadow",
    "feflood",
    "fefunca",
    "fefuncb",
    "fefuncg",
    "fefuncr",
    "fegaussianblur",
    "feimage",
    "femerge",
    "femergenode",
    "femorphology",
    "feoffset",
    "fepointlight",
    "fespecularlighting",
    "fespotlight",
    "fetile",
    "feturbulence",
    "fieldset",
    "figcaption",
    "figure",
    "font",
    "footer",
    "foreignobject",
    "form",
    "frame",
    "frameset",
    "g",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "head",
    "header",
    "hgroup",
    "hr",
    "html",
    "i",
    "iframe",
    "image",
    "img",
    "input",
    "ins",
    "kbd",
    "label",
    "legend",
    "li",
    "line",
    "lineargradient",
    "link",
    "listing",
    "main",
    "malignmark",
    "map",
    "mark",
    "marquee",
    "math",
    "menu",
    "meta",
    "meter",
    "mglyph",
    "mi",
    "mn",
    "mo",
    "ms",
    "mtext",
    "nav",
    "nobr",
    "noembed",
    "noframes",
    "noscript",
    "object",
    "ol",
    "optgroup",
    "option",
    "output",
    "p",
    "param",
    "path",
    "picture",
    "plaintext",
    "polygon",
    "polyline",
    "pre",
    "progress",
    "q",
    "radialgradient",
    "rb",
    "rect",
    "rp",
    "rt",
    "rtc",
    "ruby",
    "s",
    "samp",
    "script",
    "search",
    "section",
    "select",
    "slot",
    "small",
    "source",
    "span",
    "stop",
    "strike",
    "strong",
    "style",
    "sub",
    "summary",
    "sup",
    "svg",
    "symbol",
    "table",
    "tbody",
    "td",
    "template",
    "text",
    "textarea",
    "tfoot",
    "th",
    "thead",
    "time",
    "title",
    "tr",
    "track",
    "tspan",
    "tt",
    "u",
    "ul",
    "use",
    "var",
    "video",
    "wbr",
    "xmp",
];

static KNOWN_ATTRS: &[&str] = &[
    "accept",
    "accept-charset",
    "accesskey",
    "action",
    "align",
    "alt",
    "aria-controls",
    "aria-describedby",
    "aria-expanded",
    "aria-hidden",
    "aria-label",
    "aria-labelledby",
    "aria-valuenow",
    "async",
    "autocomplete",
    "autofocus",
    "autoplay",
    "bgcolor",
    "border",
    "cellpadding",
    "cellspacing",
    "charset",
    "checked",
    "cite",
    "class",
    "clip-rule",
    "color",
    "cols",
    "colspan",
    "content",
    "contenteditable",
    "controls",
    "coords",
    "crossorigin",
    "cx",
    "cy",
    "d",
    "data",
    "datetime",
    "decoding",
    "default",
    "defer",
    "dir",
    "disabled",
    "download",
    "draggable",
    "enctype",
    "face",
    "fill",
    "fill-rule",
    "for",
    "form",
    "formaction",
    "headers",
    "height",
    "hidden",
    "href",
    "hreflang",
    "http-equiv",
    "id",
    "integrity",
    "is",
    "itemid",
    "itemprop",
    "itemref",
    "itemscope",
    "itemtype",
    "kind",
    "lang",
    "loading",
    "loop",
    "max",
    "maxlength",
    "media",
    "method",
    "min",
    "minlength",
    "multiple",
    "muted",
    "name",
    "nonce",
    "novalidate",
    "opacity",
    "open",
    "pattern",
    "placeholder",
    "playsinline",
    "points",
    "poster",
    "preload",
    "r",
    "readonly",
    "rel",
    "required",
    "reversed",
    "role",
    "rows",
    "rowspan",
    "rx",
    "ry",
    "sandbox",
    "scope",
    "selected",
    "shape",
    "size",
    "sizes",
    "slot",
    "span",
    "spellcheck",
    "src",
    "srcdoc",
    "srclang",
    "srcset",
    "start",
    "step",
    "stroke",
    "stroke-width",
    "style",
    "tabindex",
    "target",
    "title",
    "transform",
    "translate",
    "type",
    "usemap",
    "value",
    "viewbox",
    "width",
    "wrap",
    "x",
    "xlink:href",
    "xml:lang",
    "xml:space",
    "xmlns",
    "y",
];

/// ASCII-case-insensitive byte comparison (no allocation).
fn cmp_ascii_ci(a: &str, b: &str) -> std::cmp::Ordering {
    let mut ai = a.bytes();
    let mut bi = b.bytes();
    loop {
        match (ai.next(), bi.next()) {
            (None, None) => return std::cmp::Ordering::Equal,
            (None, Some(_)) => return std::cmp::Ordering::Less,
            (Some(_), None) => return std::cmp::Ordering::Greater,
            (Some(x), Some(y)) => {
                let x = x.to_ascii_lowercase();
                let y = y.to_ascii_lowercase();
                if x != y {
                    return x.cmp(&y);
                }
            }
        }
    }
}

/// KYVELIX-W435A: lowercase an unknown name, inline when it fits.
#[inline]
fn lower_inline_or_owned(raw: &str) -> IName {
    let b = raw.as_bytes();
    if b.len() <= 16 {
        let mut buf = [0u8; 16];
        buf[..b.len()].copy_from_slice(b);
        for x in &mut buf[..b.len()] {
            x.make_ascii_lowercase();
        }
        IName::Inline { len: b.len() as u8, buf }
    } else if b.iter().any(|c| c.is_ascii_uppercase()) {
        IName::Owned(raw.to_ascii_lowercase())
    } else {
        IName::Owned(raw.to_string())
    }
}

/// Intern a token name against `table`, lowercasing unknown names.
fn intern_name(raw: &str, table: &[&'static str]) -> IName {
    // KYVELIX-W435A: hot-name fast paths (exact lowercase match avoids the
    // binary search + case-insensitive comparison loop for common tags and
    // attributes).
    let is_tags = std::ptr::eq(table.as_ptr(), KNOWN_TAGS.as_ptr());
    if is_tags {
        match raw {
            "a" => return IName::Borrowed("a"),
            "span" => return IName::Borrowed("span"),
            "div" => return IName::Borrowed("div"),
            "p" => return IName::Borrowed("p"),
            "td" => return IName::Borrowed("td"),
            "tr" => return IName::Borrowed("tr"),
            "li" => return IName::Borrowed("li"),
            "i" => return IName::Borrowed("i"),
            "b" => return IName::Borrowed("b"),
            "code" => return IName::Borrowed("code"),
            "script" => return IName::Borrowed("script"),
            "style" => return IName::Borrowed("style"),
            "link" => return IName::Borrowed("link"),
            "table" => return IName::Borrowed("table"),
            "tbody" => return IName::Borrowed("tbody"),
            "thead" => return IName::Borrowed("thead"),
            "tfoot" => return IName::Borrowed("tfoot"),
            "th" => return IName::Borrowed("th"),
            "caption" => return IName::Borrowed("caption"),
            "colgroup" => return IName::Borrowed("colgroup"),
            "col" => return IName::Borrowed("col"),
            "center" => return IName::Borrowed("center"),
            "br" => return IName::Borrowed("br"),
            "img" => return IName::Borrowed("img"),
            "meta" => return IName::Borrowed("meta"),
            "title" => return IName::Borrowed("title"),
            "head" => return IName::Borrowed("head"),
            "body" => return IName::Borrowed("body"),
            "html" => return IName::Borrowed("html"),
            _ => {}
        }
    } else {
        match raw {
            "class" => return IName::Borrowed("class"),
            "data-id" => return IName::Borrowed("data-id"),
            "href" => return IName::Borrowed("href"),
            "title" => return IName::Borrowed("title"),
            "id" => return IName::Borrowed("id"),
            "src" => return IName::Borrowed("src"),
            "style" => return IName::Borrowed("style"),
            "rel" => return IName::Borrowed("rel"),
            "type" => return IName::Borrowed("type"),
            "name" => return IName::Borrowed("name"),
            "value" => return IName::Borrowed("value"),
            "alt" => return IName::Borrowed("alt"),
            "width" => return IName::Borrowed("width"),
            "height" => return IName::Borrowed("height"),
            "target" => return IName::Borrowed("target"),
            "valign" => return IName::Borrowed("valign"),
            "bgcolor" => return IName::Borrowed("bgcolor"),
            "colspan" => return IName::Borrowed("colspan"),
            "align" => return IName::Borrowed("align"),
            "cellpadding" => return IName::Borrowed("cellpadding"),
            "cellspacing" => return IName::Borrowed("cellspacing"),
            "border" => return IName::Borrowed("border"),
            "rowspan" => return IName::Borrowed("rowspan"),
            _ => {}
        }
    }
    let lower_raw = !raw.bytes().any(|b| b.is_ascii_uppercase());
    let mut lo = 0usize;
    let mut hi = table.len();
    while lo < hi {
        let mid = (lo + hi) / 2;
        let ord = if lower_raw {
            raw.as_bytes().cmp(table[mid].as_bytes())
        } else {
            cmp_ascii_ci(raw, table[mid])
        };
        match ord {
            std::cmp::Ordering::Less => hi = mid,
            std::cmp::Ordering::Greater => lo = mid + 1,
            std::cmp::Ordering::Equal => return IName::Borrowed(table[mid]),
        }
    }
    lower_inline_or_owned(raw)
}

/// KYVELIX-W422A: start-tag attribute list. Two inline slots cover the
/// overwhelmingly common `id`/`class`/`href`/`src` cases without a heap
/// alloc per start tag; larger lists spill once.
pub(crate) type AttrList = SmallVec<[(IName, crate::inline_str::InlineStr); 2]>;

/// The owned-string fallback for a name that contained NUL (U+FFFD).
fn owned_name_lower(raw: &str) -> IName {
    let mut s = String::with_capacity(raw.len());
    for c in raw.chars() {
        s.push(if c == '\0' { '\u{FFFD}' } else { c });
    }
    s.make_ascii_lowercase();
    IName::Owned(s)
}

pub struct HtmlParser<'a> {
    input: &'a str,
    pos: usize,
    doc: Document,
    state: TokenizerState,
    _current_token: Option<Token>,
    _pending_chars: String,
    _in_foreign_content: bool,
    /// KYVELIX-W435A: count of open elements in the SVG/MathML namespaces;
    /// lets the HTML fast path skip the foreign-content stack walk.
    foreign_open: usize,
    foster_parenting: bool,
    _form_element: Option<NodeId>,
    open_elements: Vec<NodeId>,
    /// KYVELIX-W447A: parallel compact tag codes for `open_elements` (bit 15
    /// = foreign namespace) so table/scope/implied-end-tag stack checks no
    /// longer re-read the DOM payload for every probe.
    open_tags: Vec<u16>,
    /// KYVELIX-W197A: incremental answers for the scope-walk family. Kept in
    /// sync by the `stack_*` helpers — every `open_elements` mutation goes
    /// through one of them.
    scope_cache: ScopeCache,
    active_formatting: Vec<ActiveFormatEntry>,
    template_insertion_modes: Vec<InsertionMode>,
    /// KYVELIX-W89B: the live insertion mode. `template_insertion_modes`
    /// is now purely the "stack of template insertion modes" the spec
    /// describes (pushed on `<template>`, popped on `</template>`); the
    /// current mode used to be read off that stack, which made it
    /// impossible to save/restore modes around templates.
    mode: InsertionMode,
    /// KYVELIX-W152A: bumped by every `set_insertion_mode` call. html5lib
    /// implements "process the token using the rules for the 'in table'
    /// insertion mode" by *calling* the "in table" phase's method without
    /// reassigning `parser.phase`, so the insertion mode survives the
    /// dispatch untouched unless the "in table" rules themselves change it.
    /// This parser dispatches on `self.mode`, so the "in row"/"in table
    /// body" fallbacks temporarily switch the mode and restore it afterwards
    /// — the epoch is what tells them whether the sub-rules changed it (a
    /// mode that merely happens to still read `InTable` afterwards, as after
    /// a nested `<table>`, must NOT be restored).
    mode_epoch: u64,
    /// KYVELIX-W152A: the insertion mode the "in row"/"in table body"
    /// fallbacks were dispatched FROM, while such a dispatch is running.
    /// html5lib never reassigns `parser.phase` for those fallbacks, so a
    /// rawtext element opened by the dispatched token (`<script>`/`<style>`
    /// in a row) records *that* phase as its "original insertion mode" and
    /// returns to it when the run ends. This parser dispatches on
    /// `self.mode`, so the origin has to be carried explicitly — otherwise
    /// `<table><tr><script>x</script><td>` re-enters "in table" and the
    /// `<td>` opens a second row instead of filling the first one.
    dispatch_origin: Option<InsertionMode>,
    /// KYVELIX-W79A: the insertion mode to return to when the Text
    /// (rawtext/script) mode ends — previously Text never reset, so
    /// everything after `</script>` was swallowed.
    text_return_mode: Option<InsertionMode>,
    /// KYVELIX-W89B: the tag name whose end tag closes the current
    /// rawtext/rcdata run (`style`, `title`, …). Empty when not in one.
    rawtext_tag: String,
    /// KYVELIX-W89B: the frameset-ok flag (html spec): "not ok" once the
    /// body has received content, which makes a later `<frameset>` a no-op.
    frameset_ok: bool,
    /// KYVELIX-W89B: a U+000A immediately after `<pre>`/`<listing>`/
    /// `<textarea>` must be dropped (html spec "in body").
    skip_newline: bool,
    /// KYVELIX-W89B: the form element pointer (html spec) — set by `<form>`,
    /// cleared by `</form>`; a second `<form>` while one is open is ignored.
    form_pointer: Option<NodeId>,
    /// KYVELIX-W89B: the "in table text" buffer (html spec 13.2.9.5):
    /// consecutive character tokens in "in table"/"in table body"/"in row"
    /// are buffered and flushed as ONE unit — a run containing any
    /// non-whitespace character is foster-parented in its entirety, an
    /// all-whitespace run is inserted into the current node. The previous
    /// per-character handling split `" x"` into a space inside the table and
    /// a foster-parented `x` (WPT tests15.dat).
    table_text: String,
    /// KYVELIX-W89B: characters the tokenizer owes the tree builder after a
    /// multi-character emission (html spec "end tag open state" at EOF emits
    /// BOTH a `<` and a `/` character token — WPT tests1.dat case 37 `</`).
    pending_text: std::collections::VecDeque<char>,
    /// KYVELIX-W89B: a token the tokenizer owes the tree builder after the
    /// current one (the rawtext run's text must be emitted BEFORE the end
    /// tag that closed it — WPT tests16.dat cases 72-76).
    pending_token: Option<Token>,
    /// KYVELIX-W89B: the context element of a fragment parse (html spec "the
    /// HTML fragment parsing algorithm"). `None` for a full-document parse.
    /// The fragment's nodes are this element's children; the synthetic `html`
    /// root that carries it is never part of the output.
    fragment_context: Option<NodeId>,
    /// KYVELIX-W421A: optional profiling accumulator (false on normal path).
    profiling: bool,
    /// KYVELIX-W447A: cached W89B_TRACE flag (read once per parse).
    trace: bool,
    /// KYVELIX-W447A: (node, code, term_mask, foreign) for the element just
    /// created by `create_element_with_attrs` (HTML fast path), consumed by
    /// `insert_element` to skip the DOM payload lookup in `stack_push`.
    pending_insert: Option<(NodeId, u16, u8, bool)>,
    profile: ParseProfile,
    /// KYVELIX-W89B: the RCDATA/RAWTEXT/script-data run opened by the
    /// fragment's CONTEXT element has no "appropriate end tag token" (html
    /// spec: in the fragment case no start tag token was emitted for the
    /// context element), so it runs to EOF (WPT tests4.dat cases 3/7/8 — a
    /// `title` context keeps a literal `<title>` as text).
    rawtext_no_end_tag: bool,
    /// KYVELIX-W89B: html spec "in foreign content" breakout step 3 — the
    /// token is "reprocess[ed] according to the rules given in the section
    /// corresponding to the current insertion mode in HTML content", i.e. it
    /// BYPASSES the tree construction dispatcher. Without this flag the
    /// reprocessed token would be routed to foreign content again (the
    /// adjusted current node is still the foreign context element) and the
    /// parser would recurse forever. Cleared for every fresh token.
    reprocess_in_html_content: bool,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TokenizerState {
    Data,
    TagOpen,
    EndTagOpen,
    TagName,
    BeforeAttrName,
    AttrName,
    AfterAttrName,
    BeforeAttrValue,
    AttrValueDouble,
    AttrValueSingle,
    AttrValueUnquoted,
    AfterAttrValueQuoted,
    SelfClosingStart,
    CommentStart,
    Comment,
    CommentEnd,
    CommentEndBang,
    Doctype,
    CdataSection,
    Rawtext,
    /// KYVELIX-W89B: RCDATA (title, textarea) — character references ARE
    /// decoded and the element ends at its matching end tag.
    Rcdata,
    ScriptData,
    /// KYVELIX-W89B: PLAINTEXT — the rest of the input is one text run
    /// (html spec "plaintext" state; the fragment context element
    /// `<plaintext>` switches the tokenizer here).
    Plaintext,
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
enum Token {
    StartTag { name: IName, attrs: AttrList, self_closing: bool },
    EndTag { name: IName },
    Comment(String),
    /// KYVELIX-W124A: a well-formed `<?target data?>` processing instruction.
    /// The html5lib reference tree builder emits these as nodeType-7 nodes
    /// (WPT processing-instructions.dat expects `<?something ?>`), so the
    /// Rust parser must stop modelling them as comments.
    ProcessingInstruction { target: String, data: String },
    Doctype { name: String, public_id: String, system_id: String, quirks: bool, system_present: bool },
    Char(char),
    /// A run of character data (rawtext/script content, entity-decoded text).
    /// KYVELIX-W471A: compact InlineStr (inline <=16 bytes) so short text
    /// tokens no longer allocate on the heap.
    Text(InlineStr),
    Eof,
}

/// Outcome of scanning a `<?…>` token (KYVELIX-W124A, port of the shim's
/// `__kyScanPI` in prelude.js).
enum PiScan {
    /// A well-formed processing instruction.
    Pi { target: String, data: String },
    /// A bogus comment — the `?` stays part of the comment data.
    Comment,
    /// The token is dropped entirely (EOF before `>` with a valid target, or
    /// a bare `<?` at EOF).
    Drop,
}

/// Decide whether the body of a `<?…>` token (everything between `<?` and the
/// terminating `>`, or the EOF-truncated tail) is a processing instruction.
///
/// This mirrors `__kyScanPI` byte-for-byte so the Rust parser and the JS shim
/// parser agree on the same corpus:
///
/// * the target is `[a-zA-Z_][a-zA-Z0-9_-]*`;
/// * an `xml`/`xml-*` target is a bogus comment;
/// * the target must be followed by whitespace, `?` or the end of the token;
/// * EOF before `>` drops a valid target;
/// * the data is the remainder with leading `[\t\n\f\r ]` stripped and one
///   trailing `?` (the `?>` terminator) removed.
fn scan_processing_instruction(body: &str, had_gt: bool) -> PiScan {
    let mut chars = body.char_indices();
    let Some((first_at, first)) = chars.next() else {
        return PiScan::Drop;
    };
    if !(first.is_ascii_alphabetic() || first == '_') {
        return PiScan::Comment;
    }
    let mut end = first_at + first.len_utf8();
    for (at, c) in chars {
        if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
            end = at + c.len_utf8();
        } else {
            break;
        }
    }
    let target = &body[..end];
    // KYVELIX-W400A: ASCII-case checks without allocating a lowercase copy.
    if target.eq_ignore_ascii_case("xml")
        || (target.len() >= 4 && target[..4].eq_ignore_ascii_case("xml-"))
    {
        return PiScan::Comment;
    }
    let rest = &body[end..];
    if let Some(c) = rest.chars().next() {
        if !matches!(c, '\t' | '\n' | '\u{0C}' | '\r' | ' ' | '?') {
            return PiScan::Comment;
        }
    }
    if !had_gt {
        return PiScan::Drop;
    }
    let data = rest.trim_start_matches(['\t', '\n', '\u{0C}', '\r', ' ']);
    let data = data.strip_suffix('?').unwrap_or(data);
    PiScan::Pi { target: target.to_string(), data: data.to_string() }
}

#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InsertionMode {
    Initial,
    BeforeHtml,
    BeforeHead,
    InHead,
    AfterHead,
    InBody,
    Text,
    InTable,
    InTableText,
    InCaption,
    InColumnGroup,
    InTableBody,
    InRow,
    InCell,
    /// KYVELIX-W89B: frameset mode — after a `<frameset>` replaced the body.
    InFrameset,
    /// KYVELIX-W89B: "after frameset" — after `</frameset>` closed the last
    /// open frameset (html spec 13.2.7).
    AfterFrameset,
    /// KYVELIX-W89B: "in template" — inside a `<template>`'s content
    /// DocumentFragment (html spec 13.2.6).
    InTemplate,
    AfterBody,
    AfterAfterBody,
    AfterAfterFrameset,
}

#[derive(Debug, Clone)]
struct ActiveFormatEntry {
    element: NodeId,
    /// KYVELIX-W89B: the "marker" entries the adoption agency algorithm and
    /// `</template>` use as a boundary.
    marker: bool,
    /// KYVELIX-W447A: compact tag id of the formatting element (0 for
    /// markers) so `element_in_afe` avoids a DOM payload lookup.
    code: u16,
}

/// KYVELIX-W89B: html spec "special" category. Used by the adoption agency
/// algorithm to find the "furthest block" and by "any other end tag" to
/// decide whether an unmatched end tag is a parse error.
/// KYVELIX-W89B: html spec "whitespace" — the tokenizer and the tree
/// builder both mean exactly U+0009, U+000A, U+000C, U+000D and U+0020.
/// `char::is_whitespace` is the Unicode White_Space property, which also
/// covers U+00A0, U+2028, U+205F, U+3000…, so it must not be used here:
/// `&ThickSpace;` (U+205F U+200A) is NOT ignorable whitespace in the
/// "initial" insertion mode (WPT tests24.dat).
/// KYVELIX-W435A: cached debug-trace flag (was a getenv per start/end tag).
#[inline]
fn w89b_trace() -> bool {
    static TRACE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *TRACE.get_or_init(|| std::env::var_os("W89B_TRACE").is_some())
}

#[inline]
fn is_html_whitespace(c: char) -> bool {
    matches!(c, '\t' | '\n' | '\u{0C}' | '\r' | ' ')
}

/// KYVELIX-W435A: ASCII tests for byte-level scanning.
const fn make_ws_table() -> [bool; 256] {
    let mut t = [false; 256];
    t[b'\t' as usize] = true;
    t[b'\n' as usize] = true;
    t[0x0C] = true;
    t[b'\r' as usize] = true;
    t[b' ' as usize] = true;
    t
}
static WS_TABLE: [bool; 256] = make_ws_table();

const fn make_attr_end_table() -> [bool; 256] {
    let mut t = make_ws_table();
    t[b'=' as usize] = true;
    t[b'>' as usize] = true;
    t[b'/' as usize] = true;
    t
}
static ATTR_NAME_END: [bool; 256] = make_attr_end_table();

const fn make_tag_end_table() -> [bool; 256] {
    let mut t = make_ws_table();
    t[b'/' as usize] = true;
    t[b'>' as usize] = true;
    t
}
static TAG_NAME_END: [bool; 256] = make_tag_end_table();

#[inline]
fn is_html_ws_byte(b: u8) -> bool {
    WS_TABLE[b as usize]
}
#[inline]
fn has_non_html_ws_bytes(bytes: &[u8]) -> bool {
    for &b in bytes {
        if !is_html_ws_byte(b) {
            return true;
        }
    }
    false
}

/// KYVELIX-W447A: one pass for the two text-token predicates the tree
/// builder needs (NUL fallback + non-whitespace/frameset/foster check).
#[inline]
fn scan_text_flags(bytes: &[u8]) -> (bool, bool) {
    let mut has_nul = false;
    let mut has_non_ws = false;
    for &b in bytes {
        if b == 0 {
            has_nul = true;
        } else if !is_html_ws_byte(b) {
            has_non_ws = true;
        }
    }
    (has_nul, has_non_ws)
}

const SWAR_LO: u64 = 0x0101_0101_0101_0101;
const SWAR_HI: u64 = 0x8080_8080_8080_8080;

#[inline]
fn swar_hasbyte(w: u64, b: u8) -> bool {
    let x = w ^ (SWAR_LO.wrapping_mul(b as u64));
    (x.wrapping_sub(SWAR_LO) & !x & SWAR_HI) != 0
}

#[inline]
fn scan1(bytes: &[u8], mut i: usize, a: u8) -> usize {
    let len = bytes.len();
    let scalar_end = (i + 16).min(len);
    while i < scalar_end {
        if bytes[i] == a { return i; }
        i += 1;
    }
    while i + 8 <= len {
        let w = u64::from_ne_bytes([
            bytes[i], bytes[i + 1], bytes[i + 2], bytes[i + 3],
            bytes[i + 4], bytes[i + 5], bytes[i + 6], bytes[i + 7],
        ]);
        if swar_hasbyte(w, a) { break; }
        i += 8;
    }
    while i < len {
        if bytes[i] == a { break; }
        i += 1;
    }
    i
}

#[inline]
fn scan2(bytes: &[u8], mut i: usize, a: u8, b: u8) -> usize {
    let len = bytes.len();
    let scalar_end = (i + 16).min(len);
    while i < scalar_end {
        let x = bytes[i];
        if x == a || x == b { return i; }
        i += 1;
    }
    while i + 8 <= len {
        let w = u64::from_ne_bytes([
            bytes[i], bytes[i + 1], bytes[i + 2], bytes[i + 3],
            bytes[i + 4], bytes[i + 5], bytes[i + 6], bytes[i + 7],
        ]);
        if swar_hasbyte(w, a) || swar_hasbyte(w, b) { break; }
        i += 8;
    }
    while i < len {
        let x = bytes[i];
        if x == a || x == b { break; }
        i += 1;
    }
    i
}

#[inline]
fn contains_byte(bytes: &[u8], needle: u8) -> bool {
    scan1(bytes, 0, needle) < bytes.len()
}

/// KYVELIX-W435A: SWAR scan for the first byte equal to any of `a`,`b`,`c`
/// (no SIMD dependency; 8-byte chunks), returning `bytes.len()` when absent.
#[inline]
fn scan3(bytes: &[u8], mut i: usize, a: u8, b: u8, c: u8) -> usize {
    let len = bytes.len();
    // KYVELIX-W447A: HTML text runs and attribute values are usually short
    // (table fixture: text avg 6.3 B, attr values avg 3.8 B, max 15 B).
    // A scalar prefix avoids paying three SWAR probes for runs that end in
    // the first 16 bytes; long runs still switch to 8-byte SWAR chunks.
    let scalar_end = (i + 16).min(len);
    while i < scalar_end {
        let x = bytes[i];
        if x == a || x == b || x == c {
            return i;
        }
        i += 1;
    }
    while i + 8 <= len {
        let w = u64::from_ne_bytes([
            bytes[i], bytes[i + 1], bytes[i + 2], bytes[i + 3],
            bytes[i + 4], bytes[i + 5], bytes[i + 6], bytes[i + 7],
        ]);
        if swar_hasbyte(w, a) || swar_hasbyte(w, b) || swar_hasbyte(w, c) {
            break;
        }
        i += 8;
    }
    while i < len {
        let x = bytes[i];
        if x == a || x == b || x == c {
            break;
        }
        i += 1;
    }
    i
}

#[inline]
fn scan_lt(bytes: &[u8], i: usize) -> usize {
    scan1(bytes, i, b'<')
}

/// KYVELIX-W440A: rawtext/RCDATA element names whose contents the HTML
/// tokenizer treats as text (so `<` inside them is NOT a start tag). Used by
/// the capacity pre-reserve heuristic only; a miss merely changes the
/// reserve estimate, never parse semantics.
#[inline]
fn is_rawtext_like_tag(name: &[u8]) -> bool {
    matches!(
        name.len(),
        5..=9
    ) && (name.eq_ignore_ascii_case(b"script")
        || name.eq_ignore_ascii_case(b"style")
        || name.eq_ignore_ascii_case(b"textarea")
        || name.eq_ignore_ascii_case(b"title")
        || name.eq_ignore_ascii_case(b"xmp")
        || name.eq_ignore_ascii_case(b"iframe")
        || name.eq_ignore_ascii_case(b"noembed")
        || name.eq_ignore_ascii_case(b"noframes")
        || name.eq_ignore_ascii_case(b"plaintext"))
}

/// Find `</name` (case-insensitive) at/after `from`; returns its byte index.
fn find_rawtext_end(bytes: &[u8], from: usize, name: &[u8]) -> Option<usize> {
    let len = bytes.len();
    let mut i = from;
    while i < len {
        let p = scan_lt(bytes, i);
        if p + 2 + name.len() > len {
            return None;
        }
        if bytes[p + 1] == b'/' && bytes[p + 2..p + 2 + name.len()].eq_ignore_ascii_case(name) {
            let after = p + 2 + name.len();
            let b = bytes.get(after).copied().unwrap_or(b'>');
            if b == b'>' || b == b'/' || is_html_ws_byte(b) {
                return Some(p);
            }
        }
        i = p + 1;
    }
    None
}

#[inline]
fn scan_unquoted(bytes: &[u8], mut i: usize) -> usize {
    let len = bytes.len();
    while i < len {
        let b = bytes[i];
        if b == b'&' || b == 0 || b == b'>' || is_html_ws_byte(b) {
            break;
        }
        i += 1;
    }
    i
}

/// KYVELIX-W447A: compact tag ids for the stack-of-open-elements parallel
/// tag column. `TAG_UNKNOWN` falls back to a DOM payload lookup; bit 15 of
/// the stored stack entry marks a foreign-namespace element.
const TAG_UNKNOWN: u16 = 0;
const TAG_FOREIGN: u16 = 0x8000;
const TAG_MASK: u16 = 0x7fff;
const TAG_HTML: u16 = 1;
const TAG_HEAD: u16 = 2;
const TAG_BODY: u16 = 3;
const TAG_TABLE: u16 = 4;
const TAG_TBODY: u16 = 5;
const TAG_THEAD: u16 = 6;
const TAG_TFOOT: u16 = 7;
const TAG_TR: u16 = 8;
const TAG_TD: u16 = 9;
const TAG_TH: u16 = 10;
const TAG_CAPTION: u16 = 11;
const TAG_COLGROUP: u16 = 12;
const TAG_COL: u16 = 13;
const TAG_TEMPLATE: u16 = 14;
const TAG_SPAN: u16 = 15;
const TAG_A: u16 = 16;
const TAG_P: u16 = 17;
const TAG_DIV: u16 = 18;
const TAG_LI: u16 = 19;
const TAG_DD: u16 = 20;
const TAG_DT: u16 = 21;
const TAG_UL: u16 = 22;
const TAG_OL: u16 = 23;
const TAG_FORM: u16 = 24;
const TAG_SELECT: u16 = 25;
const TAG_BUTTON: u16 = 26;
const TAG_OPTION: u16 = 27;
const TAG_OPTGROUP: u16 = 28;
const TAG_RB: u16 = 29;
const TAG_RP: u16 = 30;
const TAG_RT: u16 = 31;
const TAG_RTC: u16 = 32;
const TAG_SVG: u16 = 33;
const TAG_MATH: u16 = 34;
const TAG_SCRIPT: u16 = 35;
const TAG_STYLE: u16 = 36;
const TAG_TITLE: u16 = 37;
const TAG_TEXTAREA: u16 = 38;
const TAG_PRE: u16 = 39;
const TAG_LISTING: u16 = 40;
const TAG_XMP: u16 = 41;
const TAG_PLAINTEXT: u16 = 42;
const TAG_IFRAME: u16 = 43;
const TAG_NOEMBED: u16 = 44;
const TAG_NOFRAMES: u16 = 45;
const TAG_NOSCRIPT: u16 = 46;
const TAG_BR: u16 = 47;
const TAG_IMG: u16 = 48;
const TAG_IMAGE: u16 = 49;
const TAG_INPUT: u16 = 50;
const TAG_HR: u16 = 51;
const TAG_META: u16 = 52;
const TAG_LINK: u16 = 53;
const TAG_BASE: u16 = 54;
const TAG_BASEFONT: u16 = 55;
const TAG_BGSOUND: u16 = 56;
const TAG_ADDRESS: u16 = 57;
const TAG_APPLET: u16 = 58;
const TAG_AREA: u16 = 59;
const TAG_ARTICLE: u16 = 60;
const TAG_ASIDE: u16 = 61;
const TAG_BLOCKQUOTE: u16 = 62;
const TAG_CENTER: u16 = 63;
const TAG_DETAILS: u16 = 64;
const TAG_DL: u16 = 65;
const TAG_DIR: u16 = 72;
const TAG_EMBED: u16 = 73;
const TAG_FIELDSET: u16 = 74;
const TAG_FIGURE: u16 = 75;
const TAG_FOOTER: u16 = 76;
const TAG_FRAME: u16 = 77;
const TAG_FRAMESET: u16 = 78;
const TAG_H1: u16 = 79;
const TAG_H2: u16 = 80;
const TAG_H3: u16 = 81;
const TAG_H4: u16 = 82;
const TAG_H5: u16 = 83;
const TAG_H6: u16 = 84;
const TAG_HEADER: u16 = 85;
const TAG_HGROUP: u16 = 86;
const TAG_ISINDEX: u16 = 87;
const TAG_MARQUEE: u16 = 88;
const TAG_MENU: u16 = 89;
const TAG_NAV: u16 = 90;
const TAG_NOBR: u16 = 91;
const TAG_OBJECT: u16 = 92;
const TAG_PARAM: u16 = 93;
const TAG_SEARCH: u16 = 94;
const TAG_SECTION: u16 = 95;
const TAG_SUMMARY: u16 = 96;
const TAG_WBR: u16 = 97;
const TAG_MGLYPH: u16 = 98;
const TAG_MALIGNMARK: u16 = 99;
const TAG_FOREIGNOBJECT: u16 = 100;
const TAG_DESC: u16 = 101;

#[inline]
fn tag_code(tag: &str) -> u16 {
    match tag {
        "html" => TAG_HTML,
        "head" => TAG_HEAD,
        "body" => TAG_BODY,
        "table" => TAG_TABLE,
        "tbody" => TAG_TBODY,
        "thead" => TAG_THEAD,
        "tfoot" => TAG_TFOOT,
        "tr" => TAG_TR,
        "td" => TAG_TD,
        "th" => TAG_TH,
        "caption" => TAG_CAPTION,
        "colgroup" => TAG_COLGROUP,
        "col" => TAG_COL,
        "template" => TAG_TEMPLATE,
        "span" => TAG_SPAN,
        "a" => TAG_A,
        "p" => TAG_P,
        "div" => TAG_DIV,
        "li" => TAG_LI,
        "dd" => TAG_DD,
        "dt" => TAG_DT,
        "ul" => TAG_UL,
        "ol" => TAG_OL,
        "form" => TAG_FORM,
        "select" => TAG_SELECT,
        "button" => TAG_BUTTON,
        "option" => TAG_OPTION,
        "optgroup" => TAG_OPTGROUP,
        "rb" => TAG_RB,
        "rp" => TAG_RP,
        "rt" => TAG_RT,
        "rtc" => TAG_RTC,
        "svg" => TAG_SVG,
        "math" => TAG_MATH,
        "script" => TAG_SCRIPT,
        "style" => TAG_STYLE,
        "title" => TAG_TITLE,
        "textarea" => TAG_TEXTAREA,
        "pre" => TAG_PRE,
        "listing" => TAG_LISTING,
        "xmp" => TAG_XMP,
        "plaintext" => TAG_PLAINTEXT,
        "iframe" => TAG_IFRAME,
        "noembed" => TAG_NOEMBED,
        "noframes" => TAG_NOFRAMES,
        "noscript" => TAG_NOSCRIPT,
        "br" => TAG_BR,
        "img" => TAG_IMG,
        "image" => TAG_IMAGE,
        "input" => TAG_INPUT,
        "hr" => TAG_HR,
        "meta" => TAG_META,
        "link" => TAG_LINK,
        "base" => TAG_BASE,
        "basefont" => TAG_BASEFONT,
        "bgsound" => TAG_BGSOUND,
        "address" => TAG_ADDRESS,
        "applet" => TAG_APPLET,
        "area" => TAG_AREA,
        "article" => TAG_ARTICLE,
        "aside" => TAG_ASIDE,
        "blockquote" => TAG_BLOCKQUOTE,
        "center" => TAG_CENTER,
        "details" => TAG_DETAILS,
        "dl" => TAG_DL,
        "dir" => TAG_DIR,
        "embed" => TAG_EMBED,
        "fieldset" => TAG_FIELDSET,
        "figure" => TAG_FIGURE,
        "footer" => TAG_FOOTER,
        "frame" => TAG_FRAME,
        "frameset" => TAG_FRAMESET,
        "h1" => TAG_H1,
        "h2" => TAG_H2,
        "h3" => TAG_H3,
        "h4" => TAG_H4,
        "h5" => TAG_H5,
        "h6" => TAG_H6,
        "header" => TAG_HEADER,
        "hgroup" => TAG_HGROUP,
        "isindex" => TAG_ISINDEX,
        "marquee" => TAG_MARQUEE,
        "menu" => TAG_MENU,
        "nav" => TAG_NAV,
        "nobr" => TAG_NOBR,
        "object" => TAG_OBJECT,
        "param" => TAG_PARAM,
        "search" => TAG_SEARCH,
        "section" => TAG_SECTION,
        "summary" => TAG_SUMMARY,
        "wbr" => TAG_WBR,
        "mglyph" => TAG_MGLYPH,
        "malignmark" => TAG_MALIGNMARK,
        "foreignobject" => TAG_FOREIGNOBJECT,
        "desc" => TAG_DESC,
        _ => TAG_UNKNOWN,
    }
}

#[inline]
fn is_special_code(code: u16) -> bool {
    matches!(
        code,
        TAG_ADDRESS | TAG_APPLET | TAG_AREA | TAG_ARTICLE | TAG_ASIDE
            | TAG_BASE | TAG_BASEFONT | TAG_BGSOUND | TAG_BLOCKQUOTE | TAG_BODY
            | TAG_BR | TAG_BUTTON | TAG_CAPTION | TAG_CENTER | TAG_COL
            | TAG_COLGROUP | TAG_DD | TAG_DETAILS | TAG_DIR | TAG_DIV | TAG_DL
            | TAG_DT | TAG_EMBED | TAG_FIELDSET | TAG_FIGURE | TAG_FOOTER
            | TAG_FORM | TAG_FRAME | TAG_FRAMESET | TAG_H1 | TAG_H2 | TAG_H3
            | TAG_H4 | TAG_H5 | TAG_H6 | TAG_HEAD | TAG_HEADER | TAG_HR
            | TAG_HTML | TAG_IFRAME | TAG_IMG | TAG_IMAGE | TAG_INPUT
            | TAG_ISINDEX | TAG_LI | TAG_LINK | TAG_LISTING | TAG_MARQUEE
            | TAG_MENU | TAG_META | TAG_NAV | TAG_NOEMBED | TAG_NOFRAMES
            | TAG_NOSCRIPT | TAG_OBJECT | TAG_OL | TAG_P | TAG_PARAM
            | TAG_PLAINTEXT | TAG_PRE | TAG_SCRIPT | TAG_SEARCH | TAG_SECTION
            | TAG_SELECT | TAG_STYLE | TAG_TABLE | TAG_TBODY | TAG_TD
            | TAG_TEXTAREA | TAG_TFOOT | TAG_TH | TAG_THEAD | TAG_TITLE
            | TAG_TR | TAG_UL | TAG_WBR | TAG_XMP | TAG_FOREIGNOBJECT
    )
}

fn special_element(tag: &str) -> bool {
    matches!(
        tag,
        "address"
            | "applet"
            | "area"
            | "article"
            | "aside"
            | "base"
            | "basefont"
            | "bgsound"
            | "blockquote"
            | "body"
            | "br"
            | "button"
            | "caption"
            | "center"
            | "col"
            | "colgroup"
            | "dd"
            | "details"
            | "dir"
            | "div"
            | "dl"
            | "dt"
            | "embed"
            | "fieldset"
            | "figure"
            | "footer"
            | "form"
            | "frame"
            | "frameset"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "head"
            | "header"
            | "hr"
            | "html"
            | "iframe"
            | "img"
            | "image"
            | "input"
            | "isindex"
            | "li"
            | "link"
            | "listing"
            | "marquee"
            | "menu"
            | "meta"
            | "nav"
            | "noembed"
            | "noframes"
            | "noscript"
            | "object"
            | "ol"
            | "p"
            | "param"
            | "plaintext"
            | "pre"
            | "script"
            | "search"
            | "section"
            | "select"
            | "style"
            | "table"
            | "tbody"
            | "td"
            | "textarea"
            | "tfoot"
            | "th"
            | "thead"
            | "title"
            | "tr"
            | "ul"
            | "wbr"
            | "xmp"
            | "foreignobject"
    )
}

/// KYVELIX-W89B: the elements that terminate the default scope walk.
/// html spec "has an element in scope" — the default scope boundary set.
/// The list is namespace-qualified: the HTML entries only bound HTML
/// elements, and the MathML/SVG entries only bound foreign ones. SVG tag
/// names keep their camelCase spelling (`foreignObject`), so the comparison
/// is ASCII case-insensitive.
fn terminates_default_scope(ns: Option<&str>, tag: &str) -> bool {
    // KYVELIX-W89B: allocation-free. The old `tag.to_ascii_lowercase()`
    // allocated a String for EVERY stack entry visited by a scope walk, and
    // "has a p element in button scope" runs on every `<div>`-class start
    // tag — so a deeply nested document (200k `<div>`s) spent minutes in
    // malloc/free and never finished. `eq_ignore_ascii_case` is the same
    // comparison without the allocation (SVG tag names are stored camelCase,
    // e.g. "foreignObject", which is exactly what this handles).
    if ns == Some(NS_MATH) {
        return tag.eq_ignore_ascii_case("mi")
            || tag.eq_ignore_ascii_case("mo")
            || tag.eq_ignore_ascii_case("mn")
            || tag.eq_ignore_ascii_case("ms")
            || tag.eq_ignore_ascii_case("mtext")
            || tag.eq_ignore_ascii_case("annotation-xml");
    }
    if ns == Some(NS_SVG) {
        return tag.eq_ignore_ascii_case("foreignobject")
            || tag.eq_ignore_ascii_case("desc")
            || tag.eq_ignore_ascii_case("title");
    }
    tag.eq_ignore_ascii_case("applet")
        || tag.eq_ignore_ascii_case("caption")
        || tag.eq_ignore_ascii_case("html")
        || tag.eq_ignore_ascii_case("marquee")
        || tag.eq_ignore_ascii_case("object")
        || tag.eq_ignore_ascii_case("table")
        || tag.eq_ignore_ascii_case("td")
        || tag.eq_ignore_ascii_case("th")
        || tag.eq_ignore_ascii_case("template")
}

/// KYVELIX-W197A: which boundary set a "has an element in scope" walk uses.
/// The four variants the parser actually asks for (html spec's default,
/// button and list-item scopes, plus html5lib's table scope).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ScopeKind {
    /// html spec "has an element in scope" — the default boundary set.
    Default,
    /// html spec "has an element in button scope" — default + `button`.
    Button,
    /// html spec "has an element in list-item scope" — default + `ol`/`ul`.
    List,
    /// html5lib `variant="table"` — only html/table/template bound the walk.
    Table,
}

impl ScopeKind {
    #[inline]
    fn bit(self) -> u8 {
        match self {
            ScopeKind::Default => 1,
            ScopeKind::Button => 2,
            ScopeKind::List => 4,
            ScopeKind::Table => 8,
        }
    }
    /// Every variant — used by the test-only cache audit.
    #[cfg(test)]
    const ALL: [ScopeKind; 4] = [
        ScopeKind::Default,
        ScopeKind::Button,
        ScopeKind::List,
        ScopeKind::Table,
    ];
}

/// KYVELIX-W197A: the boundary predicate for one [`ScopeKind`]. This is the
/// single source of truth shared by the reference walk (`scope_walk`) and the
/// incremental cache, so the two can never disagree about what terminates a
/// walk.
fn scope_terminates(kind: ScopeKind, ns: Option<&str>, tag: &str) -> bool {
    match kind {
        ScopeKind::Default => terminates_default_scope(ns, tag),
        ScopeKind::Button => {
            terminates_default_scope(ns, tag)
                || (ns != Some(NS_SVG) && ns != Some(NS_MATH) && tag == "button")
        }
        ScopeKind::List => {
            terminates_default_scope(ns, tag)
                || (ns != Some(NS_SVG) && ns != Some(NS_MATH) && matches!(tag, "ol" | "ul"))
        }
        ScopeKind::Table => {
            ns != Some(NS_SVG) && ns != Some(NS_MATH) && matches!(tag, "html" | "table" | "template")
        }
    }
}

/// KYVELIX-W197A: what one stack entry means to a scope walk — the target we
/// are looking for, a boundary that stops the walk, or nothing at all.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ScopeRole {
    Target,
    Terminator,
    Neither,
}

/// KYVELIX-W197A: what a scope walk is looking for.
#[derive(Clone, Copy)]
enum ScopeTarget<'a> {
    /// An HTML-namespace element with this tag name (the common case).
    Tag(&'a str),
    /// This exact node — html spec "has a *specific* element in scope", used
    /// by `</form>` via the form pointer.
    Node(NodeId),
}

/// KYVELIX-W435A: per-node scope inputs computed once (one arena lookup)
/// and reused across every cached scope query on stack push/pop.
#[derive(Clone, Copy)]
struct ScopeNodeInfo<'a> {
    html_ns: bool,
    foreign: bool,
    name: &'a str,
    /// KYVELIX-W447A: compact tag id (TAG_UNKNOWN for custom/foreign names).
    code: u16,
    /// Bitmask of ScopeKind::bit() values for which this node terminates.
    term_mask: u8,
}

#[inline]
fn scope_mask_for(ns: Option<&str>, name: &str, html_ns: bool) -> u8 {
    let mut mask = 0u8;
    if terminates_default_scope(ns, name) {
        mask |= 1 | 2 | 4;
    }
    if html_ns {
        if name == "button" {
            mask |= 2;
        }
        if matches!(name, "ol" | "ul") {
            mask |= 4;
        }
        if matches!(name, "html" | "table" | "template") {
            mask |= 8;
        }
    }
    mask
}

/// KYVELIX-W447A: HTML-namespace scope terminator mask for a compact tag id.
#[inline]
fn html_term_mask(code: u16) -> u8 {
    let mut mask = 0u8;
    if matches!(
        code,
        TAG_APPLET | TAG_CAPTION | TAG_HTML | TAG_MARQUEE | TAG_OBJECT | TAG_TABLE
            | TAG_TD | TAG_TH | TAG_TEMPLATE
    ) {
        mask |= 1 | 2 | 4;
    }
    if code == TAG_BUTTON {
        mask |= 2;
    }
    if matches!(code, TAG_OL | TAG_UL) {
        mask |= 4;
    }
    if matches!(code, TAG_HTML | TAG_TABLE | TAG_TEMPLATE) {
        mask |= 8;
    }
    mask
}

#[inline]
fn scope_node_info(doc: &Document, id: NodeId) -> Option<ScopeNodeInfo<'_>> {
    let node = doc.node(id)?;
    if matches!(node.data, crate::arena::NodeData::DocumentFragment) {
        let mut mask = 0u8;
        for kind in [ScopeKind::Default, ScopeKind::Button, ScopeKind::List, ScopeKind::Table] {
            if scope_terminates(kind, Some(NS_HTML), "template") {
                mask |= kind.bit();
            }
        }
        return Some(ScopeNodeInfo {
            html_ns: true,
            foreign: false,
            name: "template",
            code: TAG_TEMPLATE,
            term_mask: mask,
        });
    }
    let el = node.data.as_element()?;
    let ns = el.namespace.as_deref();
    let html_ns = ns.is_none() || ns == Some(NS_HTML);
    let foreign = ns == Some(NS_SVG) || ns == Some(NS_MATH);
    let name = el.tag_name.as_str();
    let code = tag_code(name);
    let term_mask = if html_ns && code != TAG_UNKNOWN {
        html_term_mask(code)
    } else {
        scope_mask_for(ns, name, html_ns)
    };
    Some(ScopeNodeInfo { html_ns, foreign, name, code, term_mask })
}

#[inline]
fn scope_role_info(
    kind: ScopeKind,
    target: ScopeTarget<'_>,
    id: NodeId,
    info: Option<ScopeNodeInfo<'_>>,
) -> ScopeRole {
    if let ScopeTarget::Node(node) = target {
        if id == node {
            return ScopeRole::Target;
        }
    }
    let Some(info) = info else {
        return ScopeRole::Neither;
    };
    if let ScopeTarget::Tag(tag) = target {
        if info.html_ns && info.name == tag {
            return ScopeRole::Target;
        }
    }
    if info.term_mask & kind.bit() != 0 {
        return ScopeRole::Terminator;
    }
    ScopeRole::Neither
}

/// KYVELIX-W197A: classify one node exactly the way `scope_walk` does.
/// Free function so the cache can borrow `doc` and its own entries at the
/// same time (they are disjoint fields of the parser).
fn scope_node_role(doc: &Document, kind: ScopeKind, target: ScopeTarget<'_>, id: NodeId) -> ScopeRole {
    let info = scope_node_info(doc, id);
    scope_role_info(kind, target, id, info)
}

/// KYVELIX-W197A: one cached "has an element in scope" answer.
struct ScopeEntry {
    kind: ScopeKind,
    target: String,
    /// KYVELIX-W447A: compact id of `target` (TAG_UNKNOWN falls back to the
    /// string compare) for the stack-push update loop.
    target_code: u16,
    /// `ScopeCache::epoch` this entry was synchronized against.
    epoch: u64,
    /// The walk's answer for the current stack.
    answer: bool,
    /// `(depth pushed at, answer before that push)` for every push that
    /// FLIPPED the answer. Strictly increasing in depth, so at most one mark
    /// per depth and the last one is always the most recent.
    ///
    /// Pushes that leave the answer alone record nothing — which is what
    /// makes a long run of neutral elements (200k `<div>`s: no `p`, no
    /// boundary) cost O(1) time AND O(1) memory per token.
    marks: Vec<(usize, bool)>,
}

/// KYVELIX-W197A: incremental answer cache for the scope-walk family.
///
/// Every "has an element in scope" walk used to rescan the whole stack of
/// open elements, and `close_p_element` runs one on every `<div>`-class start
/// tag — so a 200 000-deep document spent ~260 s (test profile) inside
/// `scope_walk` (`perf`: 76% `has_in_button_scope`, 18%
/// `terminates_default_scope`). The walk is quadratic in the nesting depth
/// for exactly the documents that have no boundary to stop it.
///
/// The answer is a pure function of the stack and is *stable* under a push
/// that is neither the target nor a boundary, so it can be maintained
/// incrementally: remember the answer as of each depth and undo it when that
/// depth is popped again. Non-LIFO stack edits (mid-stack remove, in-place
/// replace, `retain`) invalidate the recorded depths, so they bump `epoch`
/// and the affected entries are rebuilt from scratch on the next query.
#[derive(Default)]
struct ScopeCache {
    entries: Vec<ScopeEntry>,
    epoch: u64,
    /// KYVELIX-W435A: bloom bits of cached target tag names; lets pushes of
    /// neutral, non-target elements skip the per-entry update loop.
    target_mask: u64,
}

#[inline]
fn tag_bloom_bit(name: &str) -> u64 {
    let b = name.as_bytes();
    if b.is_empty() {
        return 1;
    }
    let h = (b.len().wrapping_mul(31)
        ^ (b[0] as usize).wrapping_mul(7)
        ^ (*b.last().unwrap() as usize).wrapping_mul(13))
        & 63;
    1u64 << h
}

/// KYVELIX-W197A: bound on live cache entries. The set is keyed by
/// (kind, target tag) and only grows for tags a document actually asks
/// about; past this many entries the cache is dropped rather than scanned
/// linearly forever.
const SCOPE_CACHE_MAX_ENTRIES: usize = 24;

/// KYVELIX-W197A: when set, `process_token` re-derives every cached scope
/// answer with the reference walk and panics on any disagreement. Off by
/// default (the audit is O(depth) per token, which would make the
/// deep-nesting regression tests quadratic again); the differential test in
/// `crates/dom/tests/w197a_scope_walk_perf.rs` turns it on for a small
/// corpus.
#[cfg(test)]
static SCOPE_AUDIT_ENABLED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// KYVELIX-W197A: recompute one query from scratch, returning the answer plus
/// the mark list that lets it be maintained incrementally afterwards.
fn scope_rebuild(
    doc: &Document,
    kind: ScopeKind,
    target: &str,
    stack: &[NodeId],
) -> (bool, Vec<(usize, bool)>) {
    let target = ScopeTarget::Tag(target);
    let mut answer = false;
    let mut marks: Vec<(usize, bool)> = Vec::new();
    for (depth, &id) in stack.iter().enumerate() {
        let after = match scope_node_role(doc, kind, target, id) {
            ScopeRole::Target => true,
            ScopeRole::Terminator => false,
            ScopeRole::Neither => answer,
        };
        if after != answer {
            marks.push((depth, answer));
            answer = after;
        }
    }
    (answer, marks)
}

impl<'a> HtmlParser<'a> {
    fn new(input: &'a str) -> Self {
        Self::new_with_doc(input, Document::new())
    }

    /// KYVELIX-W428A: construct a parser around an existing (cleared)
    /// document so its arena capacities are reused.
    fn new_with_doc(input: &'a str, doc: Document) -> Self {
        Self {
            input,
            pos: 0,
            doc,
            state: TokenizerState::Data,
            _current_token: None,
            _pending_chars: String::new(),
            _in_foreign_content: false,
            foreign_open: 0,
            foster_parenting: false,
            _form_element: None,
            open_elements: Vec::new(),
            open_tags: Vec::new(),
            scope_cache: ScopeCache::default(),
            active_formatting: Vec::new(),
            template_insertion_modes: Vec::new(),
            mode: InsertionMode::Initial,
            mode_epoch: 0,
            dispatch_origin: None,
            text_return_mode: None,
            rawtext_tag: String::new(),
            frameset_ok: true,
            skip_newline: false,
            form_pointer: None,
            table_text: String::new(),
            pending_text: std::collections::VecDeque::new(),
            pending_token: None,
            fragment_context: None,
            profiling: false,
            trace: w89b_trace(),
            pending_insert: None,
            profile: ParseProfile::default(),
            rawtext_no_end_tag: false,
            reprocess_in_html_content: false,
        }
    }

    /// KYVELIX-W421A: tokenize + count one token (timed only when profiling).
    fn profiled_next_token(&mut self) -> Token {
        if self.profiling {
            let st_before = self.state;
            let stage = match st_before {
                TokenizerState::Data => PROFILE_STAGE_TOKEN_DATA,
                TokenizerState::TagOpen | TokenizerState::EndTagOpen => PROFILE_STAGE_TOKEN_TAG,
                TokenizerState::Rawtext | TokenizerState::Rcdata | TokenizerState::ScriptData
                | TokenizerState::Plaintext => PROFILE_STAGE_TOKEN_RAWTEXT,
                TokenizerState::CommentStart => PROFILE_STAGE_TOKEN_COMMENT,
                TokenizerState::Doctype | TokenizerState::CdataSection => PROFILE_STAGE_TOKEN_COMMENT,
                _ => PROFILE_STAGE_OTHER,
            };
            PROFILE_ALLOC_STAGE.store(stage, std::sync::atomic::Ordering::Relaxed);
            let t = Instant::now();
            let tok = self.next_token();
            let ns = t.elapsed().as_nanos() as u64;
            self.profile.tokenize_ns += ns;
            match &tok {
                Token::StartTag { .. } => self.profile.tok_start_ns += ns,
                Token::EndTag { .. } => self.profile.tok_end_ns += ns,
                Token::Text(_) | Token::Char(_) => match st_before {
                    TokenizerState::Rawtext | TokenizerState::Rcdata
                    | TokenizerState::ScriptData | TokenizerState::Plaintext => {
                        self.profile.tok_rawtext_ns += ns
                    }
                    _ => self.profile.tok_data_ns += ns,
                },
                Token::Comment(_) | Token::ProcessingInstruction { .. } => {
                    self.profile.tok_comment_ns += ns
                }
                Token::Doctype { .. } => self.profile.tok_doctype_ns += ns,
                Token::Eof => self.profile.tok_eof_ns += ns,
            }
            tok
        } else {
            self.next_token()
        }
    }

    /// KYVELIX-W421A: process one token with counters + tree timing.
    fn profiled_process_token(&mut self, token: Token) {
        if !self.profiling {
            self.process_token(token);
            return;
        }
        self.profile.tokens += 1;
        match &token {
            Token::StartTag { attrs, .. } => {
                self.profile.start_tags += 1;
                self.profile.attrs += attrs.len() as u64;
            }
            Token::EndTag { .. } => self.profile.end_tags += 1,
            Token::Text(_) => self.profile.text_tokens += 1,
            Token::Char(_) => self.profile.char_tokens += 1,
            Token::Comment(_) => self.profile.comment_tokens += 1,
            Token::Doctype { .. } => self.profile.doctype_tokens += 1,
            _ => {}
        }
        let kind: u8 = match &token {
            Token::StartTag { .. } => 1,
            Token::EndTag { .. } => 2,
            Token::Text(_) | Token::Char(_) => 3,
            _ => 4,
        };
        if self.profiling {
            PROFILE_ALLOC_STAGE.store(PROFILE_STAGE_TREE_OTHER, std::sync::atomic::Ordering::Relaxed);
        }
        let t = Instant::now();
        self.process_token(token);
        if self.profiling {
            let ns = t.elapsed().as_nanos() as u64;
            self.profile.tree_ns += ns;
            match kind {
                1 => self.profile.tree_start_ns += ns,
                2 => self.profile.tree_end_ns += ns,
                3 => self.profile.tree_text_ns += ns,
                _ => self.profile.tree_other_ns += ns,
            }
        }
    }

    fn parse(self) -> Document {
        let (doc, _) = self.parse_impl();
        doc
    }

    /// KYVELIX-W422A: estimate node/archetype counts from the input bytes
    /// (one cheap `<` scan) and pre-reserve the SoA columns/payload vectors.
    fn reserve_from_input(&mut self) {
        // KYVELIX-W422A/W435A: estimate node/archetype counts from the input
        // bytes (SWAR `<`/`>` jumps) and pre-reserve the SoA columns.
        if self.input.len() < 16 * 1024 {
            return;
        }
        let bytes = self.input.as_bytes();
        let len = bytes.len();
        let mut lt = 0usize;
        let mut end_tags = 0usize;
        let mut comments = 0usize;
        let mut text_runs = 0usize;
        let mut in_tag = false;
        let mut i = 0usize;
        while i < len {
            if in_tag {
                let j = scan2(bytes, i, b'<', b'>');
                if j >= len {
                    break;
                }
                if bytes[j] == b'<' {
                    lt += 1;
                    if j + 1 < len && bytes[j + 1] == b'/' {
                        end_tags += 1;
                    } else if j + 3 < len
                        && bytes[j + 1] == b'!'
                        && bytes[j + 2] == b'-'
                        && bytes[j + 3] == b'-'
                    {
                        comments += 1;
                    }
                } else {
                    in_tag = false;
                }
                i = j + 1;
            } else {
                let j = scan_lt(bytes, i);
                if j > i {
                    text_runs += 1;
                }
                if j >= len {
                    break;
                }
                lt += 1;
                if j + 1 < len && bytes[j + 1] == b'/' {
                    end_tags += 1;
                } else if j + 3 < len
                    && bytes[j + 1] == b'!'
                    && bytes[j + 2] == b'-'
                    && bytes[j + 3] == b'-'
                {
                    comments += 1;
                } else if j + 1 < len && bytes[j + 1].is_ascii_alphabetic() {
                    // KYVELIX-W440A: skip rawtext/RCDATA element contents so
                    // `<` bytes inside <script>/<style> text do not inflate
                    // the payload-column reserve (SCRIPT fixture: -25% cap).
                    let mut ne = j + 1;
                    while ne < len && bytes[ne].is_ascii_alphabetic() {
                        ne += 1;
                    }
                    let name = &bytes[j + 1..ne];
                    if is_rawtext_like_tag(name) {
                        let gt = scan1(bytes, ne, b'>');
                        if gt < len {
                            text_runs += 1;
                            if name.eq_ignore_ascii_case(b"plaintext") {
                                break;
                            }
                            if let Some(endp) = find_rawtext_end(bytes, gt + 1, name) {
                                // count the matching end tag
                                lt += 1;
                                end_tags += 1;
                                let close_gt = scan1(bytes, endp + 2 + name.len(), b'>');
                                i = if close_gt < len { close_gt + 1 } else { len };
                                continue;
                            } else {
                                break;
                            }
                        }
                    }
                }
                in_tag = true;
                i = j + 1;
            }
        }
        let elements = lt.saturating_sub(end_tags) + 8;
        let texts = text_runs + 16;
        let slots = elements + texts + 16;
        self.doc
            .reserve_parse_capacity(slots, elements, texts, comments + 2);
    }

    fn parse_impl(mut self) -> (Document, ParseProfile) {
        let t_res = if self.profiling { Some(Instant::now()) } else { None };
        self.reserve_from_input();
        if let Some(t) = t_res {
            self.profile.reserve_ns += t.elapsed().as_nanos() as u64;
        }
        // KYVELIX-W89B: a full-document parse starts in QUIRKS mode — a
        // missing DOCTYPE leaves it there (html spec "the initial insertion
        // mode"; WPT tests3.dat `<p><table>` keeps the table inside the p,
        // tests20.dat, quirks01.dat). The first DOCTYPE token sets the real
        // mode. It used to start no-quirks, so every doctype-less document
        // closed its <p> before a <table>.
        self.doc.quirks_mode = true;
        loop {
            let token = self.profiled_next_token();
            if matches!(token, Token::Eof) {
                // KYVELIX-W89B: html spec "in table text" — the character
                // buffer is flushed at EOF too.
                self.flush_table_text();
                break;
            }
            self.profiled_process_token(token);
        }
        // KYVELIX-W79A: EOF synthesis — a document always ends with
        // html > head + body even when the input never mentioned them
        // (html spec "the end": if no html element, create the chain).
        if self.doc.document_element().is_none() {
            let html = self.doc.create_element("html");
            self.doc.document_children.push(html);
            self.stack_push(html);
        }
        if self.doc.head().is_none() {
            let head = self.doc.create_element("head");
            if let Some(html) = self.doc.document_element() {
                let _ = self.doc.append_child(html, head);
            }
        }
        if self.doc.body().is_none() {
            // KYVELIX-W89B: a document whose body was replaced by a
            // `<frameset>` must not grow a new body at EOF (html spec "the
            // end" only synthesizes the body when the frameset-ok flag was
            // still "ok").
            let has_frameset = self
                .doc
                .document_element()
                .and_then(|html| self.doc.children(html))
                .map(|ch| {
                    ch.iter().any(|&id| {
                        self.doc.node(id).map(|n| n.tag_name() == Some("frameset")).unwrap_or(false)
                    })
                })
                .unwrap_or(false);
            if !has_frameset {
                let body = self.doc.create_element("body");
                if let Some(html) = self.doc.document_element() {
                    let _ = self.doc.append_child(html, body);
                }
            }
        }
        // KYVELIX-W89B: html spec "update a selectedcontent" — at EOF every
        // option's "children parsed steps" run, so each select's descendant
        // selectedcontent elements are refreshed to reflect the currently
        // selected option's children (cloned, minus script/frame/iframe/
        // embed/object) (WPT webkit02.dat cases 43-46).
        self.update_selectedcontents();
        (self.doc, self.profile)
    }

    /// KYVELIX-W89B: html spec "the HTML fragment parsing algorithm" — the
    /// setup half. Mirrors html5lib `HTMLParser.reset()`'s innerHTML branch
    /// plus the spec's own steps:
    ///
    /// 1. the fragment case starts in NO-quirks mode;
    /// 2. a synthetic `html` root is created, appended to the Document and
    ///    pushed on the stack of open elements — it is the ONLY element on
    ///    the stack (html spec "initialize an HTML fragment parser");
    /// 3. the context element is created (in the right namespace for
    ///    `svg`/`math`/`xml` contexts) and appended to the root, but it is
    ///    NOT pushed on the stack: it lives on as the parser's "fragment
    ///    context element", which is what the adjusted current node, the
    ///    adjusted insertion location and the insertion-mode reset consult;
    /// 4. the tokenizer is switched to RCDATA/RAWTEXT/PLAINTEXT for the
    ///    cdata-ish context elements;
    /// 5. the insertion mode is reset with the context element's name.
    fn setup_fragment(&mut self, context: &str) {
        // html5lib `HTMLParser.reset()`: `self.compatMode = "no quirks"`.
        self.doc.quirks_mode = false;

        let mut parts = context.split_whitespace();
        let head = parts.next().unwrap_or("div");
        let (ns, tag) = match parts.next() {
            Some(tag) => (fragment_ns(head), tag),
            None => (None, head),
        };
        let tag = tag.to_ascii_lowercase();
        // The spec's tokenizer switch matches the HTML title/textarea/style/
        // xmp/iframe/noembed/noframes/script/plaintext elements; a FOREIGN
        // context element is "any other element" and stays in the data state
        // (which is why `svg title` drops its NUL characters through the "in
        // body" rules instead of turning them into U+FFFD in RCDATA — WPT
        // plain-text-unsafe.dat case 43).
        let html_context = ns.is_none();

        // (2) the synthetic `html` root — `insert_element` appends it to the
        // document's children (the stack is still empty) and pushes it.
        let html = self.doc.create_element("html");
        self.insert_element(html);

        // (3) the context element.
        let ctx = match ns {
            Some(ns) => {
                let adjusted = adjust_foreign_tag_name(Some(ns), &tag);
                let id = self.doc.create_element_ns(&adjusted, Some(ns));
                // `Node::element` lowercases the tag name, which would undo
                // the spec's "adjust SVG tag names" table.
                if let Some(el) = self.doc.arena.node_mut(id).and_then(|n| n.data.as_element_mut()) {
                    el.tag_name = crate::name_str::NameStr::from_str(&adjusted);
                }
                id
            }
            None => self.doc.create_element(&tag),
        };
        let _ = self.doc.append_child(html, ctx);
        self.fragment_context = Some(ctx);

        // html spec: a template context element pushes "in template" onto the
        // stack of template insertion modes, so that "reset the insertion mode
        // appropriately" lands there.
        if html_context && tag == "template" {
            self.template_insertion_modes.push(InsertionMode::InTemplate);
        }

        // (5) the insertion mode first, so the rawtext run returns to it.
        self.reset_insertion_mode_fragment(&tag, ns);

        // (4) the tokenizer state.
        if html_context {
            match tag.as_str() {
                "title" | "textarea" => {
                    self.rawtext_tag = tag.clone();
                    self.rawtext_no_end_tag = true;
                    self.text_return_mode = Some(self.mode);
                    self.state = TokenizerState::Rcdata;
                }
                "style" | "script" | "xmp" | "iframe" | "noembed" | "noframes" | "noscript" => {
                    self.rawtext_tag = tag.clone();
                    self.rawtext_no_end_tag = true;
                    self.text_return_mode = Some(self.mode);
                    self.state = TokenizerState::Rawtext;
                }
                "plaintext" => {
                    self.state = TokenizerState::Plaintext;
                }
                _ => {}
            }
        }
    }

    /// KYVELIX-W89B: html spec "reset the insertion mode appropriately" in
    /// the fragment case — html5lib `HTMLParser.resetInsertionMode()`. The
    /// stack of open elements holds only the synthetic `html` root, so the
    /// bottommost entry's name is replaced by the context element's name and
    /// `last` is always true. html5lib maps `td`/`th` to "in cell"
    /// UNCONDITIONALLY (it does not implement the spec's `last is false`
    /// guard), and the vendored `.dat` expectations encode that behavior
    /// (math.dat case 0: a `td` context keeps `<math><tr><td><mo>` and drops
    /// the trailing `<tr>`).
    fn reset_insertion_mode_fragment(&mut self, context_tag: &str, context_ns: Option<&str>) {
        let _ = context_ns;
        let new_mode = match context_tag {
            // html5lib has an "in select" phase; this parser deliberately
            // handles `select` inside "in body" (see `in_select_mode`), so a
            // `select` context maps to "in body" here.
            "select" => InsertionMode::InBody,
            "td" | "th" => InsertionMode::InCell,
            "tr" => InsertionMode::InRow,
            "tbody" | "thead" | "tfoot" => InsertionMode::InTableBody,
            "caption" => InsertionMode::InCaption,
            "colgroup" => InsertionMode::InColumnGroup,
            "table" => InsertionMode::InTable,
            // html5lib maps `head`/`body` to inBody in the fragment case.
            "head" | "body" => InsertionMode::InBody,
            "frameset" => InsertionMode::InFrameset,
            "html" => InsertionMode::BeforeHead,
            // html spec: a template context element switches to the current
            // template insertion mode ("in template", pushed by
            // `setup_fragment`).
            "template" => self
                .template_insertion_modes
                .last()
                .copied()
                .unwrap_or(InsertionMode::InBody),
            _ => InsertionMode::InBody,
        };
        self.set_insertion_mode(new_mode);
    }

    /// KYVELIX-W89B: the fragment half of the parse — the same token loop as
    /// `parse()`, but with NO end-of-file synthesis: html5lib
    /// `InBodyPhase.processEOF()` only reports a parse error and stops, so a
    /// fragment never grows a `head`/`body` (WPT tests_innerHTML_1.dat case 1
    /// `<body><span>` in a `body` context yields exactly `<span>`).
    fn parse_fragment(self) -> Document {
        let (doc, _) = self.parse_fragment_impl();
        doc
    }

    fn parse_fragment_impl(mut self) -> (Document, ParseProfile) {
        self.reserve_from_input();
        loop {
            let token = self.profiled_next_token();
            if matches!(token, Token::Eof) {
                self.flush_table_text();
                break;
            }
            self.profiled_process_token(token);
        }
        // KYVELIX-W89B: the end-of-file handling is per insertion mode, and
        // the fragment case is no different — "before head"/"in head"/"after
        // head" still synthesize the head/body chain (html5lib
        // `BeforeHeadPhase.processEOF` → `anythingElse()` → … → "in body";
        // WPT tests_innerHTML_1.dat case 80: an `html` context with empty
        // input yields `<head><body>`). "in body" and every later mode stop
        // without synthesizing anything.
        self.finish_fragment();
        self.update_selectedcontents();
        (self.doc, self.profile)
    }

    /// KYVELIX-W89B: the end-of-file insertion-mode walk for a fragment
    /// parse. Only the three pre-body modes synthesize anything; every other
    /// mode (including "in body", where html5lib just reports a parse error)
    /// stops the parse.
    fn finish_fragment(&mut self) {
        loop {
            match self.current_insertion_mode() {
                InsertionMode::BeforeHead => {
                    let head = self.doc.create_element("head");
                    self.insert_element(head);
                    self.set_insertion_mode(InsertionMode::InHead);
                }
                InsertionMode::InHead => {
                    if let Some(&head) = self.open_elements.last() {
                        self.pop_element(head);
                    }
                    self.set_insertion_mode(InsertionMode::AfterHead);
                }
                InsertionMode::AfterHead => {
                    let body = self.doc.create_element("body");
                    self.insert_element(body);
                    self.set_insertion_mode(InsertionMode::InBody);
                }
                _ => return,
            }
        }
    }

    /// KYVELIX-W89B: the body element the "in body" `<body>`/`<frameset>` rules
    /// merge attributes onto / replace. In the fragment case that is the
    /// SECOND element on the stack of open elements: the arena-wide
    /// `doc.body()` scan cannot see a body that the insertion target
    /// redirection map moved under the context element (WPT
    /// tests_innerHTML_1.dat case 3: `<body><span>` in an `html` context
    /// yields `<head><body><span>`, not a second body).
    fn current_body_element(&self) -> Option<NodeId> {
        if self.fragment_context.is_some()
            && self.open_elements.len() >= 2
            && self.stack_tag_is(self.open_elements[1], "body")
        {
            return Some(self.open_elements[1]);
        }
        self.doc.body()
    }

    /// KYVELIX-W89B: html spec "in body" `<body>`/`<frameset>` fragment case
    /// — the token is only honoured when the SECOND element on the stack of
    /// open elements is a `body`. The context element never rides the stack,
    /// so a fragment that has not opened a body yet always fails this check.
    fn fragment_body_on_stack(&self) -> bool {
        self.open_elements.len() >= 2 && self.stack_tag_is(self.open_elements[1], "body")
    }

    /// KYVELIX-W89B: html spec "update a selectedcontent" — walk the whole
    /// document (template contents included) and refresh every
    /// `selectedcontent` descendant of a `select` without a `multiple`
    /// attribute.
    fn update_selectedcontents(&mut self) {
        let mut stack: Vec<NodeId> = self.doc.document_children.clone();
        while let Some(id) = stack.pop() {
            let is_select = self
                .doc
                .node(id)
                .map(|n| {
                    n.tag_name() == Some("select")
                        && n.data
                            .as_element()
                            .map(|e| e.namespace.as_deref().unwrap_or(NS_HTML) == NS_HTML)
                            .unwrap_or(false)
                        && !n.has_attr("multiple")
                })
                .unwrap_or(false);
            if is_select {
                self.update_one_selectedcontent(id);
            }
            if let Some(ch) = self.doc.children(id) {
                stack.extend_from_slice(ch);
            }
            if let Some(content) = self.doc.template_content(id) {
                stack.push(content);
            }
        }
    }

    /// Refresh the `selectedcontent` descendants of one `select` element.
    fn update_one_selectedcontent(&mut self, select: NodeId) {
        // Pre-order walk of the select's subtree (children in document order,
        // a template's content walked after its children).
        let mut order: Vec<NodeId> = Vec::new();
        let mut stack = vec![select];
        while let Some(id) = stack.pop() {
            order.push(id);
            let mut kids: Vec<NodeId> = self.doc.children(id).unwrap_or(&[]).to_vec();
            if let Some(content) = self.doc.template_content(id) {
                kids.push(content);
            }
            for k in kids.into_iter().rev() {
                stack.push(k);
            }
        }
        let is_html_named = |id: NodeId, tag: &str| -> bool {
            self.doc
                .node(id)
                .map(|n| {
                    n.tag_name() == Some(tag)
                        && n.data
                            .as_element()
                            .map(|e| e.namespace.as_deref().unwrap_or(NS_HTML) == NS_HTML)
                            .unwrap_or(false)
                })
                .unwrap_or(false)
        };
        let options: Vec<NodeId> =
            order.iter().copied().filter(|&id| is_html_named(id, "option")).collect();
        let scs: Vec<NodeId> = order
            .iter()
            .copied()
            .filter(|&id| {
                is_html_named(id, "selectedcontent")
                    && !self.doc.node(id).map(|n| n.has_attr("disabled")).unwrap_or(false)
            })
            .collect();
        // The selected option: the first one carrying a `selected`
        // attribute, else the first option in tree order.
        let selected = options
            .iter()
            .copied()
            .find(|&o| self.doc.node(o).map(|n| n.has_attr("selected")).unwrap_or(false))
            .or_else(|| options.first().copied());
        for sc in scs {
            // KYVELIX-W568A: O(children) bulk detach.
            let _ = self.doc.clear_children(sc);
            let Some(sel) = selected else { continue };
            let kids: Vec<NodeId> = self.doc.children(sel).unwrap_or(&[]).to_vec();
            for k in kids {
                let skip = self
                    .doc
                    .node(k)
                    .map(|n| {
                        matches!(n.tag_name(), Some("script" | "frame" | "iframe" | "embed" | "object"))
                    })
                    .unwrap_or(false);
                if skip {
                    continue;
                }
                if let Some(clone) = self.deep_clone_node(k) {
                    let _ = self.doc.append_child(sc, clone);
                }
            }
        }
    }

    /// KYVELIX-W89B: deep clone of a node (elements with attributes and
    /// children, text and comment nodes). Used by "update a
    /// selectedcontent".
    fn deep_clone_node(&mut self, id: NodeId) -> Option<NodeId> {
        let data = self.doc.node(id).map(|n| n.data.clone())?;
        match data {
            NodeData::Text(t) => Some(self.doc.create_text(t.as_str())),
            NodeData::Comment(c) => Some(self.doc.create_comment(c.as_str())),
            NodeData::Element(e) => {
                let new = self.doc.create_element_ns(&e.tag_name, e.namespace.as_deref());
                // `create_element_ns` lowercases the tag name — restore the
                // camelCase foreign spelling (foreignObject, linearGradient).
                if let Some(el) = self.doc.arena.node_mut(new).and_then(|n| n.data.as_element_mut()) {
                    el.tag_name = e.tag_name.duplicate();
                }
                for a in &e.attrs {
                    if let Some(n) = self.doc.arena.node_mut(new) {
                        n.set_attr(&a.name, &a.value);
                    }
                }
                let kids: Vec<NodeId> = self.doc.children(id).unwrap_or(&[]).to_vec();
                for k in kids {
                    if let Some(c) = self.deep_clone_node(k) {
                        let _ = self.doc.append_child(new, c);
                    }
                }
                Some(new)
            }
            _ => None,
        }
    }

    fn next_token(&mut self) -> Token {
        loop {
            // KYVELIX-W89B: drain characters owed from a previous emission
            // before tokenizing anything new.
            if let Some(c) = self.pending_text.pop_front() {
                return Token::Char(c);
            }
            if let Some(t) = self.pending_token.take() {
                return t;
            }
            match self.state {
                TokenizerState::Data => {
                    let bytes = self.input.as_bytes();
                    let len = bytes.len();
                    let pos = self.pos;
                    if pos >= len {
                        return Token::Eof;
                    }
                    if bytes[pos] == b'<' {
                        if pos + 1 < len {
                            let b1 = bytes[pos + 1];
                            if b1.is_ascii_alphabetic() {
                                // KYVELIX-W447A: exact lowercase no-attribute
                                // start tags common in table-heavy markup.
                                let rest = &bytes[pos..];
                                let fast: Option<&'static str> = match b1 {
                                    b's' => if rest.starts_with(b"<span>") { Some("span") } else { None },
                                    b't' => {
                                        if rest.starts_with(b"<tbody>") { Some("tbody") }
                                        else if rest.starts_with(b"<thead>") { Some("thead") }
                                        else if rest.starts_with(b"<tr>") { Some("tr") }
                                        else if rest.starts_with(b"<td>") { Some("td") }
                                        else if rest.starts_with(b"<th>") { Some("th") }
                                        else if rest.starts_with(b"<table>") { Some("table") }
                                        else { None }
                                    }
                                    b'a' => if rest.starts_with(b"<a>") { Some("a") } else { None },
                                    b'b' => if rest.starts_with(b"<body>") { Some("body") } else { None },
                                    b'h' => {
                                        if rest.starts_with(b"<html>") { Some("html") }
                                        else if rest.starts_with(b"<head>") { Some("head") }
                                        else { None }
                                    }
                                    _ => None,
                                };
                                if let Some(tag) = fast {
                                    self.pos = pos + 1 + tag.len() + 1;
                                    self.state = TokenizerState::Data;
                                    return Token::StartTag {
                                        name: IName::Borrowed(tag),
                                        attrs: SmallVec::new(),
                                        self_closing: false,
                                    };
                                }
                                self.pos = pos + 1;
                                self.state = TokenizerState::Data;
                                return self.parse_tag(false);
                            }
                            if b1 == b'/' && pos + 2 < len && bytes[pos + 2].is_ascii_alphabetic() {
                                // KYVELIX-W447A: exact lowercase end tags.
                                let rest = &bytes[pos..];
                                let fast: Option<&'static str> = match bytes[pos + 2] {
                                    b't' => {
                                        if rest.starts_with(b"</td>") { Some("td") }
                                        else if rest.starts_with(b"</tr>") { Some("tr") }
                                        else if rest.starts_with(b"</tbody>") { Some("tbody") }
                                        else if rest.starts_with(b"</thead>") { Some("thead") }
                                        else if rest.starts_with(b"</tfoot>") { Some("tfoot") }
                                        else if rest.starts_with(b"</table>") { Some("table") }
                                        else if rest.starts_with(b"</th>") { Some("th") }
                                        else if rest.starts_with(b"</title>") { Some("title") }
                                        else { None }
                                    }
                                    b's' => if rest.starts_with(b"</span>") { Some("span") } else { None },
                                    b'a' => if rest.starts_with(b"</a>") { Some("a") } else { None },
                                    b'b' => if rest.starts_with(b"</body>") { Some("body") } else { None },
                                    b'h' => {
                                        if rest.starts_with(b"</html>") { Some("html") }
                                        else if rest.starts_with(b"</head>") { Some("head") }
                                        else { None }
                                    }
                                    b'd' => if rest.starts_with(b"</div>") { Some("div") } else { None },
                                    b'p' => if rest.starts_with(b"</p>") { Some("p") } else { None },
                                    b'l' => if rest.starts_with(b"</li>") { Some("li") } else { None },
                                    _ => None,
                                };
                                if let Some(tag) = fast {
                                    self.pos = pos + 2 + tag.len() + 1;
                                    self.state = TokenizerState::Data;
                                    return Token::EndTag { name: IName::Borrowed(tag) };
                                }
                                self.pos = pos + 2;
                                self.state = TokenizerState::Data;
                                return self.parse_tag(true);
                            }
                        }
                        self.pos = pos + 1;
                        self.state = TokenizerState::TagOpen;
                        continue;
                    }
                    // KYVELIX-W435A: SWAR scan for the next '<', '&' or NUL.
                    let i = scan3(bytes, pos, b'<', b'&', 0);
                    if i >= len || bytes[i] != b'&' {
                        if i > pos {
                            self.pos = i;
                            return Token::Text(InlineStr::from_str(&self.input[pos..i]));
                        }
                        // NUL in the data state: emit as a character token.
                        let c = self.consume_char();
                        return Token::Char(c);
                    }
                    // '&' found: build one combined text run (plain slices +
                    // decoded references) so entities don't create separate
                    // tokens/allocations; stop at '<', NUL or EOF.
                    let mut out = String::with_capacity((i - pos) + 16);
                    out.push_str(&self.input[pos..i]);
                    let mut p = i;
                    loop {
                        self.pos = p;
                        if !self.consume_char_ref_into(false, &mut out) {
                            out.push('&');
                            self.pos = p + 1;
                        }
                        p = self.pos;
                        if p >= len {
                            break;
                        }
                        if bytes[p] == b'<' || bytes[p] == 0 {
                            break;
                        }
                        let j = scan3(bytes, p, b'<', b'&', 0);
                        if j > p {
                            out.push_str(&self.input[p..j]);
                        }
                        p = j;
                        if p >= len || bytes[p] != b'&' {
                            break;
                        }
                    }
                    self.pos = p;
                    return Token::Text(InlineStr::from_string(out));
                }
                TokenizerState::TagOpen => {
                    if self.consume_if("!") {
                        if self.consume_if("--") {
                            self.state = TokenizerState::CommentStart;
                        } else if self.consume_if("[CDATA[") {
                            self.state = TokenizerState::CdataSection;
                        } else if self.input[self.pos..].len() >= 7
                            && self.input[self.pos..self.pos + 7].eq_ignore_ascii_case("doctype")
                        {
                            self.pos += 7;
                            self.state = TokenizerState::Doctype;
                        } else {
                            // KYVELIX-W89B: NUL inside a bogus comment is
                            // U+FFFD (html spec "bogus comment state").
                            let mut bogus = String::new();
                            while let Some(c) = self.peek() {
                                self.consume_char();
                                if c == '>' { break; }
                                bogus.push(if c == '\0' { '\u{FFFD}' } else { c });
                            }
                            self.state = TokenizerState::Data;
                            return Token::Comment(bogus);
                        }
                        continue;
                    }
                    if self.consume_if("/") {
                        self.state = TokenizerState::EndTagOpen;
                        continue;
                    }
                    if self.peek() == Some('?') {
                        self.consume_char(); // the '?'
                        // KYVELIX-W124A: `<?` is a bogus comment (html spec
                        // "incorrectly-opened-comment"), but a well-formed
                        // `<?target data?>` is a real processing instruction
                        // (nodeType 7) — the html5lib reference serializer
                        // prints `<?something ?>`, which is what WPT
                        // processing-instructions.dat expects. The scan is a
                        // port of the shim's `__kyScanPI` so both parsers
                        // agree; anything that is not a PI keeps the `?` in
                        // its comment data.
                        let mut body = String::new();
                        let mut had_gt = false;
                        while let Some(c) = self.peek() {
                            self.consume_char();
                            if c == '>' {
                                had_gt = true;
                                break;
                            }
                            // NUL inside a bogus comment is U+FFFD (html spec
                            // "bogus comment state").
                            body.push(if c == '\0' { '\u{FFFD}' } else { c });
                        }
                        self.state = TokenizerState::Data;
                        match scan_processing_instruction(&body, had_gt) {
                            PiScan::Pi { target, data } => {
                                return Token::ProcessingInstruction { target, data };
                            }
                            PiScan::Comment => return Token::Comment(format!("?{body}")),
                            PiScan::Drop => continue,
                        }
                    }
                    if self.peek().map(|c| c.is_ascii_alphabetic()).unwrap_or(false) {
                        self.state = TokenizerState::Data;
                        return self.parse_tag(false);
                    }
                    self.state = TokenizerState::Data;
                    return Token::Char('<');
                }
                TokenizerState::EndTagOpen => {
                    if self.peek().map(|c| c.is_ascii_alphabetic()).unwrap_or(false) {
                        self.state = TokenizerState::Data;
                        return self.parse_tag(true);
                    }
                    // KYVELIX-W89B: html spec "end tag open state" at EOF —
                    // emit a `<` character token followed by a `/` character
                    // token and reconsume in the data state (WPT tests1.dat
                    // case 37: `</` must become the text `</`, not a comment).
                    if self.eof() {
                        self.state = TokenizerState::Data;
                        self.pending_text.push_back('/');
                        return Token::Char('<');
                    }
                    // KYVELIX-W79A: `</` + non-letter is a bogus comment
                    // (html spec "end-tag-open state"): comment with the
                    // chars up to `>`, not silently dropped.
                    let mut bogus = String::new();
                    while let Some(c) = self.peek() {
                        self.consume_char();
                        if c == '>' { break; }
                        bogus.push(if c == '\0' { '\u{FFFD}' } else { c });
                    }
                    self.state = TokenizerState::Data;
                    return Token::Comment(bogus);
                }
                TokenizerState::CommentStart => {
                    // KYVELIX-W435A: byte-based port of the comment states
                    // (same state machine as before; ordinary comment text is
                    // copied in slices).
                    let bytes = self.input.as_bytes();
                    let len = bytes.len();
                    let mut comment = String::new();
                    // 0 = comment start, 1 = comment start dash,
                    // 2 = comment, 3 = comment end dash, 4 = comment end,
                    // 5 = comment end bang.
                    let mut st = 0u8;
                    loop {
                        if self.pos >= len {
                            self.state = TokenizerState::Data;
                            return Token::Comment(comment);
                        }
                        let b = bytes[self.pos];
                        match st {
                            0 => {
                                if b == b'-' {
                                    self.pos += 1;
                                    st = 1;
                                } else if b == b'>' {
                                    self.pos += 1;
                                    self.state = TokenizerState::Data;
                                    return Token::Comment(comment);
                                } else if b == 0 {
                                    self.pos += 1;
                                    comment.push('\u{FFFD}');
                                    st = 2;
                                } else {
                                    // first normal char: copy it then treat the
                                    // rest as comment data.
                                    let i = scan3(bytes, self.pos, b'-', 0, 0);
                                    comment.push_str(&self.input[self.pos..i]);
                                    self.pos = i;
                                    st = 2;
                                }
                            }
                            1 => {
                                if b == b'-' {
                                    self.pos += 1;
                                    st = 4;
                                } else if b == b'>' {
                                    self.pos += 1;
                                    self.state = TokenizerState::Data;
                                    return Token::Comment(comment);
                                } else if b == 0 {
                                    self.pos += 1;
                                    comment.push('-');
                                    comment.push('\u{FFFD}');
                                    st = 2;
                                } else {
                                    comment.push('-');
                                    let i = scan3(bytes, self.pos, b'-', 0, 0);
                                    comment.push_str(&self.input[self.pos..i]);
                                    self.pos = i;
                                    st = 2;
                                }
                            }
                            2 => {
                                let i = scan3(bytes, self.pos, b'-', 0, 0);
                                if i > self.pos {
                                    comment.push_str(&self.input[self.pos..i]);
                                    self.pos = i;
                                }
                                if self.pos < len {
                                    if bytes[self.pos] == b'-' {
                                        self.pos += 1;
                                        st = 3;
                                    } else {
                                        self.pos += 1;
                                        comment.push('\u{FFFD}');
                                    }
                                }
                            }
                            3 => {
                                if b == b'-' {
                                    self.pos += 1;
                                    st = 4;
                                } else if b == 0 {
                                    self.pos += 1;
                                    comment.push('-');
                                    comment.push('\u{FFFD}');
                                    st = 2;
                                } else {
                                    // append '-' and reconsume in comment state
                                    comment.push('-');
                                    st = 2;
                                }
                            }
                            4 => {
                                if b == b'>' {
                                    self.pos += 1;
                                    self.state = TokenizerState::Data;
                                    return Token::Comment(comment);
                                } else if b == b'!' {
                                    self.pos += 1;
                                    st = 5;
                                } else if b == b'-' {
                                    self.pos += 1;
                                    comment.push('-');
                                } else if b == 0 {
                                    self.pos += 1;
                                    comment.push_str("--");
                                    comment.push('\u{FFFD}');
                                    st = 2;
                                } else {
                                    comment.push_str("--");
                                    st = 2;
                                }
                            }
                            _ => {
                                if b == b'>' {
                                    self.pos += 1;
                                    self.state = TokenizerState::Data;
                                    return Token::Comment(comment);
                                } else if b == b'-' {
                                    self.pos += 1;
                                    comment.push_str("--!");
                                    st = 3;
                                } else if b == 0 {
                                    self.pos += 1;
                                    comment.push_str("--!");
                                    comment.push('\u{FFFD}');
                                    st = 2;
                                } else {
                                    comment.push_str("--!");
                                    st = 2;
                                }
                            }
                        }
                    }
                }
                TokenizerState::Doctype => {
                    // KYVELIX-W89B: faithful port of the html spec DOCTYPE
                    // tokenizer states (before name / name / after name /
                    // after keyword / before identifier / identifier /
                    // between public and system / after identifier /
                    // bogus). The previous ad-hoc loop swallowed the rest of
                    // the input whenever a keyword was not followed by a
                    // quoted id (WPT doctype01 cases 9/10/18/19) and dropped
                    // the public/system ids when no whitespace separated the
                    // keyword from the quote (cases 35/36). `consume_word()`
                    // also ate the whole `SYSTEMtaco` run, so case 16 lost the
                    // bogus-doctype transition entirely.
                    while self.peek().map(|c| is_html_whitespace(c)).unwrap_or(false) {
                        self.consume_char();
                    }
                    let mut name = String::new();
                    // DOCTYPE name state.
                    loop {
                        match self.peek() {
                            None => break,
                            Some('>') => break,
                            Some(c) if is_html_whitespace(c) => {
                                self.consume_char();
                                break;
                            }
                            Some(c) => {
                                name.push(if c == '\0' {
                                    '\u{FFFD}'
                                } else {
                                    c.to_ascii_lowercase()
                                });
                                self.consume_char();
                            }
                        }
                    }
                    let mut public_id = String::new();
                    let mut system_id = String::new();
                    let mut system_present = false;
                    let mut force_quirks = false;
                    'outer: loop {
                        // after DOCTYPE name state / between public and
                        // system identifiers state / after identifier state.
                        while self.peek().map(|c| is_html_whitespace(c)).unwrap_or(false) {
                            self.consume_char();
                        }
                        let Some(c) = self.peek() else { break };
                        if c == '>' {
                            self.consume_char();
                            break;
                        }
                        // PUBLIC / SYSTEM keywords (ASCII case-insensitive).
                        let keyword = if self.matches_word_ci("public") {
                            Some("public")
                        } else if self.matches_word_ci("system") {
                            Some("system")
                        } else {
                            None
                        };
                        let Some(keyword) = keyword else {
                            // Bogus DOCTYPE state: consume to `>` (or EOF).
                            force_quirks = true;
                            self.bogus_doctype_to_end();
                            break;
                        };
                        self.pos += keyword.len();
                        // after DOCTYPE (public|system) keyword state.
                        while self.peek().map(|c| is_html_whitespace(c)).unwrap_or(false) {
                            self.consume_char();
                        }
                        match self.peek() {
                            None => break 'outer,
                            Some('>') => {
                                self.consume_char();
                                break 'outer;
                            }
                            Some('"' | '\'') => {
                                let id = self.consume_quoted();
                                if keyword == "public" {
                                    public_id = id;
                                    // between DOCTYPE public and system
                                    // identifiers state.
                                    loop {
                                        while self
                                            .peek()
                                            .map(|c| is_html_whitespace(c))
                                            .unwrap_or(false)
                                        {
                                            self.consume_char();
                                        }
                                        match self.peek() {
                                            None => break 'outer,
                                            Some('>') => {
                                                self.consume_char();
                                                break 'outer;
                                            }
                                            Some('"' | '\'') => {
                                                system_id = self.consume_quoted();
                                                system_present = true;
                                                // after DOCTYPE system
                                                // identifier state.
                                                while self
                                                    .peek()
                                                    .map(|c| is_html_whitespace(c))
                                                    .unwrap_or(false)
                                                {
                                                    self.consume_char();
                                                }
                                                match self.peek() {
                                                    None => break 'outer,
                                                    Some('>') => {
                                                        self.consume_char();
                                                        break 'outer;
                                                    }
                                                    Some(_) => {
                                                        force_quirks = true;
                                                        self.bogus_doctype_to_end();
                                                        break 'outer;
                                                    }
                                                }
                                            }
                                            Some(_) => {
                                                force_quirks = true;
                                                self.bogus_doctype_to_end();
                                                break 'outer;
                                            }
                                        }
                                    }
                                } else {
                                    system_id = id;
                                    system_present = true;
                                    // after DOCTYPE system identifier state.
                                    while self
                                        .peek()
                                        .map(|c| is_html_whitespace(c))
                                        .unwrap_or(false)
                                    {
                                        self.consume_char();
                                    }
                                    match self.peek() {
                                        None => break 'outer,
                                        Some('>') => {
                                            self.consume_char();
                                            break 'outer;
                                        }
                                        Some(_) => {
                                            force_quirks = true;
                                            self.bogus_doctype_to_end();
                                            break 'outer;
                                        }
                                    }
                                }
                            }
                            Some(_) => {
                                // Missing quote before the identifier: bogus.
                                force_quirks = true;
                                self.bogus_doctype_to_end();
                                break 'outer;
                            }
                        }
                    }
                    self.state = TokenizerState::Data;
                    return Token::Doctype { name, public_id, system_id, quirks: force_quirks, system_present };
                }
                TokenizerState::CdataSection => {
                    let mut data = String::new();
                    while let Some(_c) = self.peek() {
                        if self.consume_if("]]>") { break; }
                        data.push(self.consume_char());
                    }
                    self.state = TokenizerState::Data;
                    // KYVELIX-W89B: in foreign content a CDATA section is
                    // character data (html spec); in HTML content it is a
                    // bogus comment whose data is `[CDATA[…]]` (WPT tests21:
                    // `<svg><![CDATA[<!--svg-->]]>` → text `<!--svg-->`).
                    if self.current_foreign_ns().is_some() {
                        return Token::Text(InlineStr::from_string(data));
                    }
                    return Token::Comment(format!("[CDATA[{}]]", data));
                }
                TokenizerState::Rawtext | TokenizerState::Rcdata | TokenizerState::ScriptData => {
                    // KYVELIX-W435A: byte-slice scan. Only '<' can open the
                    // appropriate end tag; RCDATA also decodes '&' and NUL
                    // maps to U+FFFD. A clean run is copied with one exact
                    // allocation.
                    let bytes = self.input.as_bytes();
                    let len = bytes.len();
                    let start = self.pos;
                    let amp_stop = if self.state == TokenizerState::Rcdata { b'&' } else { b'<' };
                    let mut p = start;
                    let mut buf: Option<String> = None;
                    loop {
                        let i = scan3(bytes, p, b'<', amp_stop, 0);
                        if i >= len {
                            self.pos = len;
                            self.state = TokenizerState::Data;
                            self.rawtext_no_end_tag = false;
                            let text = match buf {
                                None => InlineStr::from_str(&self.input[start..len]),
                                Some(mut b) => {
                                    b.push_str(&self.input[p..len]);
                                    InlineStr::from_string(b)
                                }
                            };
                            return Token::Text(text);
                        }
                        let byte = bytes[i];
                        if byte == b'<' && self.rawtext_ends_at_pos(i) {
                            self.pos = i + 2;
                            self.state = TokenizerState::Data;
                            self.rawtext_no_end_tag = false;
                            let end_tag = self.parse_tag(true);
                            let text = match buf {
                                None => InlineStr::from_str(&self.input[start..i]),
                                Some(mut b) => {
                                    b.push_str(&self.input[p..i]);
                                    InlineStr::from_string(b)
                                }
                            };
                            if text.is_empty() {
                                return end_tag;
                            }
                            self.pending_token = Some(end_tag);
                            return Token::Text(text);
                        }
                        if buf.is_none() {
                            let mut b = String::with_capacity((i - start) + 32);
                            b.push_str(&self.input[start..i]);
                            buf = Some(b);
                        } else if i > p {
                            buf.as_mut().unwrap().push_str(&self.input[p..i]);
                        }
                        if byte == 0 {
                            buf.as_mut().unwrap().push('\u{FFFD}');
                            p = i + 1;
                            self.pos = p;
                        } else if byte == b'&' {
                            self.pos = i;
                            let out = buf.as_mut().unwrap();
                            if !self.consume_char_ref_into(false, out) {
                                out.push('&');
                                self.pos = i + 1;
                            }
                            p = self.pos;
                        } else {
                            // '<' that does not start the appropriate end tag
                            buf.as_mut().unwrap().push('<');
                            p = i + 1;
                            self.pos = p;
                        }
                    }
                }
                TokenizerState::Comment => {
                    // Should not reach here - CommentStart handles comments
                    self.state = TokenizerState::Data;
                    continue;
                }
                TokenizerState::CommentEnd => {
                    // Should not reach here
                    self.state = TokenizerState::Data;
                    continue;
                }
                TokenizerState::CommentEndBang => {
                    // Should not reach here
                    self.state = TokenizerState::Data;
                    continue;
                }
                // KYVELIX-W89B: html spec "plaintext" state — everything
                // after the context element is one text run, tags included.
                // html5lib's `plaintextState` turns U+0000 into U+FFFD (WPT
                // plain-text-unsafe.dat case 51).
                TokenizerState::Plaintext => {
                    if self.eof() {
                        return Token::Eof;
                    }
                    let rest = &self.input[self.pos..];
                    self.pos = self.input.len();
                    if rest.is_empty() {
                        return Token::Eof;
                    }
                    if rest.as_bytes().contains(&0) {
                        let converted: String = rest
                            .chars()
                            .map(|c| if c == '\0' { '\u{FFFD}' } else { c })
                            .collect();
                        return Token::Text(InlineStr::from_string(converted));
                    }
                    return Token::Text(InlineStr::from_str(rest));
                }
                // Tag internals are consumed atomically by parse_tag; these
                // states are never entered, but recover to Data if reached.
                _ => {
                    self.state = TokenizerState::Data;
                    continue;
                }
            }
        }
    }

    /// Parse a whole tag (name + attributes through '>') in one shot.
    /// The tokenizer state is reset to Data by the caller.
    fn parse_tag(&mut self, is_end: bool) -> Token {
        // KYVELIX-W435A: byte-level scanner (SWAR slice scans + ASCII
        // delimiter loops) instead of char-by-char peek/consume_char.
        // Semantics are identical to the previous state-machine port.
        let profiling = self.profiling;
        if profiling {
            PROFILE_ALLOC_STAGE.store(PROFILE_STAGE_TOKEN_TAG, std::sync::atomic::Ordering::Relaxed);
        }
        let t_name = if profiling { Some(Instant::now()) } else { None };
        let bytes = self.input.as_bytes();
        let len = bytes.len();
        let mut eof_in_tag = false;

        // Tag name state: runs until whitespace, '/' or '>'.
        let name_start = self.pos;
        let mut name_has_nul = false;
        let mut i = name_start;
        while i < len {
            let b = bytes[i];
            if TAG_NAME_END[b as usize] {
                break;
            }
            if b == 0 {
                name_has_nul = true;
            }
            i += 1;
        }
        self.pos = i;
        if i >= len {
            eof_in_tag = true;
        }
        if let Some(t) = t_name {
            self.profile.tag_name_scan_ns += t.elapsed().as_nanos() as u64;
            PROFILE_ALLOC_STAGE.store(PROFILE_STAGE_TOKEN_ATTR, std::sync::atomic::Ordering::Relaxed);
        }
        let raw_name = &self.input[name_start..i];
        let name: IName = if name_has_nul {
            owned_name_lower(raw_name)
        } else {
            intern_name(raw_name, KNOWN_TAGS)
        };

        if is_end {
            // End tags carry no attributes; skip to '>'.
            let mut j = self.pos;
            if j < len && bytes[j] == b'>' {
                j += 1;
            } else {
                while j < len && bytes[j] != b'>' {
                    j += 1;
                }
                if j < len {
                    j += 1;
                }
            }
            self.pos = if j <= len { j } else { len };
            if eof_in_tag {
                return Token::Eof;
            }
            return Token::EndTag { name };
        }

        let mut attrs: AttrList = SmallVec::new();
        let mut self_closing = false;
        loop {
            let mut p = self.pos;
            while p < len && is_html_ws_byte(bytes[p]) {
                p += 1;
            }
            self.pos = p;
            if p >= len {
                eof_in_tag = true;
                break;
            }
            let b = bytes[p];
            if b == b'>' {
                self.pos = p + 1;
                break;
            }
            if b == b'/' {
                self.pos = p + 1;
                if self.pos < len && bytes[self.pos] == b'>' {
                    self.pos += 1;
                    self_closing = true;
                    break;
                }
                continue;
            }
            // Attribute name.
            let attr_start = self.pos;
            let mut attr_has_nul = false;
            let mut j = attr_start;
            if bytes[j] == b'=' {
                j += 1;
            }
            while j < len {
                let c = bytes[j];
                if ATTR_NAME_END[c as usize] {
                    break;
                }
                if c == 0 {
                    attr_has_nul = true;
                }
                j += 1;
            }
            self.pos = j;
            let raw_attr = &self.input[attr_start..j];
            let attr_name: IName = if raw_attr.is_empty() {
                IName::Borrowed("")
            } else if attr_has_nul {
                owned_name_lower(raw_attr)
            } else {
                intern_name(raw_attr, KNOWN_ATTRS)
            };
            // KYVELIX-W471A: only intern long values of attributes that
            // actually repeat (class lists, rel/typeof/datetime tokens,
            // inline style); unique long values (hrefs, ids, data-*) keep
            // the compact Vec layout without interner/Arc overhead.
            let intern_val = matches!(
                attr_name.as_str(),
                "class" | "rel" | "typeof" | "datetime" | "style"
            );
            let mut k = j;
            while k < len && is_html_ws_byte(bytes[k]) {
                k += 1;
            }
            self.pos = k;
            let mut attr_value = crate::inline_str::InlineStr::new();
            let t_val = if profiling { Some(Instant::now()) } else { None };
            if self.pos < len && bytes[self.pos] == b'=' {
                if profiling {
                    PROFILE_ALLOC_STAGE.store(PROFILE_STAGE_TOKEN_ATTR_VALUE, std::sync::atomic::Ordering::Relaxed);
                }
                self.pos += 1;
                let mut w = self.pos;
                while w < len && is_html_ws_byte(bytes[w]) {
                    w += 1;
                }
                self.pos = w;
                if w < len {
                    let q = bytes[w];
                    if q == b'"' || q == b'\'' {
                        self.pos = w + 1;
                        let start = self.pos;
                        let cut = scan3(bytes, start, q, b'&', 0);
                        if cut < len && bytes[cut] == q {
                            // KYVELIX-W447A: plain attribute values copy
                            // straight into the inline string (no String
                            // heap alloc for <=16 bytes).
                            attr_value = if intern_val {
                                crate::inline_str::InlineStr::from_str_interned(&self.input[start..cut], &mut self.doc.interner)
                            } else {
                                crate::inline_str::InlineStr::from_str(&self.input[start..cut])
                            };
                            self.pos = cut + 1;
                        } else {
                            let mut buf = String::new();
                            if cut > start {
                                buf.push_str(&self.input[start..cut]);
                            }
                            let mut r = cut;
                            self.pos = cut;
                            loop {
                                if r >= len {
                                    self.pos = len;
                                    break;
                                }
                                let c = bytes[r];
                                if c == q {
                                    self.pos = r + 1;
                                    break;
                                } else if c == b'&' {
                                    self.pos = r;
                                    if !self.consume_char_ref_into(true, &mut buf) {
                                        buf.push('&');
                                        self.pos = r + 1;
                                    }
                                    r = self.pos;
                                } else if c == 0 {
                                    buf.push('\u{FFFD}');
                                    r += 1;
                                    self.pos = r;
                                } else {
                                    let e = scan3(bytes, r, q, b'&', 0);
                                    buf.push_str(&self.input[r..e]);
                                    r = e;
                                    self.pos = r;
                                }
                            }
                            attr_value = if intern_val {
                                crate::inline_str::InlineStr::from_string_interned(buf, &self.doc.interner)
                            } else {
                                crate::inline_str::InlineStr::from_string(buf)
                            };
                        }
                    } else {
                        // Unquoted value.
                        let start = self.pos;
                        let cut = scan_unquoted(bytes, start);
                        self.pos = cut;
                        if cut >= len || (bytes[cut] != b'&' && bytes[cut] != 0) {
                            attr_value = if intern_val {
                                crate::inline_str::InlineStr::from_str_interned(&self.input[start..cut], &mut self.doc.interner)
                            } else {
                                crate::inline_str::InlineStr::from_str(&self.input[start..cut])
                            };
                        } else {
                            let mut buf = String::new();
                            if cut > start {
                                buf.push_str(&self.input[start..cut]);
                            }
                            let mut r = cut;
                            self.pos = cut;
                            loop {
                                if r >= len {
                                    self.pos = len;
                                    break;
                                }
                                let c = bytes[r];
                                if is_html_ws_byte(c) || c == b'>' {
                                    self.pos = r;
                                    break;
                                }
                                if c == b'&' {
                                    self.pos = r;
                                    if !self.consume_char_ref_into(true, &mut buf) {
                                        buf.push('&');
                                        self.pos = r + 1;
                                    }
                                    r = self.pos;
                                } else if c == 0 {
                                    buf.push('\u{FFFD}');
                                    r += 1;
                                    self.pos = r;
                                } else {
                                    let e = scan_unquoted(bytes, r);
                                    buf.push_str(&self.input[r..e]);
                                    r = e;
                                    self.pos = r;
                                }
                            }
                            attr_value = if intern_val {
                                crate::inline_str::InlineStr::from_string_interned(buf, &self.doc.interner)
                            } else {
                                crate::inline_str::InlineStr::from_string(buf)
                            };
                        }
                    }
                }
            }
            if let Some(t) = t_val {
                self.profile.attr_value_ns += t.elapsed().as_nanos() as u64;
                PROFILE_ALLOC_STAGE.store(PROFILE_STAGE_TOKEN_ATTR, std::sync::atomic::Ordering::Relaxed);
            }
            // An unterminated attribute value runs to EOF: the tag is
            // dropped (html spec).
            if self.pos >= len {
                eof_in_tag = true;
            }
            if !attr_name.is_empty() {
                attrs.push((attr_name, attr_value));
            }
        }
        if eof_in_tag {
            return Token::Eof;
        }
        Token::StartTag { name, attrs, self_closing }
    }

    fn process_token(&mut self, mut token: Token) {
        // KYVELIX-W197A: test-only differential audit of the incremental
        // scope cache against the reference walk (see
        // `SCOPE_AUDIT_ENABLED`). Off by default so the deep-nesting
        // regression tests keep their linear runtime.
        #[cfg(test)]
        if SCOPE_AUDIT_ENABLED.load(std::sync::atomic::Ordering::Relaxed) {
            self.scope_cache_audit();
        }
        // A fresh token goes through the tree construction dispatcher (the
        // foreign-content routing included); only a token that a breakout
        // rule is reprocessing stays in HTML content.
        self.reprocess_in_html_content = false;
        // KYVELIX-W89B: html spec "in table text" — consecutive character
        // tokens in "in table"/"in table body"/"in row" are buffered and
        // flushed as one unit when any other token (or EOF) arrives.
        if matches!(
            self.current_insertion_mode(),
            InsertionMode::InTable | InsertionMode::InTableBody | InsertionMode::InRow
        ) {
            match token {
                Token::Char(c) => {
                    self.table_text.push(c);
                    return;
                }
                Token::Text(s) => {
                    // KYVELIX-W447A: a complete whitespace text run with no
                    // buffered prefix is inserted directly into the current
                    // node; a non-whitespace run is foster-parented as a
                    // whole. Both move the tokenizer's owned String into the
                    // text node (no table_text buffer copy + no per-char
                    // text node allocation).
                    let (has_nul, has_non_ws) = scan_text_flags(s.as_bytes());
                    if self.table_text.is_empty() && !has_nul {
                        if has_non_ws {
                            self.foster_parenting = true;
                            self.reconstruct_active_formatting_elements();
                            self.frameset_ok = false;
                            self.append_text_current(s);
                            self.foster_parenting = false;
                        } else {
                            self.append_text_current(s);
                        }
                        return;
                    }
                    self.table_text.push_str(&s);
                    return;
                }
                other => {
                    self.flush_table_text();
                    token = other;
                }
            }
        } else {
            self.flush_table_text();
        }
        // KYVELIX-W89B: html spec "in body" — a single U+000A LINE FEED that
        // immediately follows `<pre>`/`<listing>`/`<textarea>` is ignored;
        // any other token clears the pending flag. The tokenizer batches
        // rawtext content into one Text token, so the leading LF is stripped
        // from that run instead of arriving as its own Char token (WPT
        // tests3.dat cases 16/17: `<textarea>\nfoo` → "foo").
        if self.skip_newline {
            self.skip_newline = false;
            match token {
                Token::Char('\n') => return,
                Token::Text(s) if s.starts_with('\n') => {
                    let rest = &s[1..];
                    if rest.is_empty() {
                        return;
                    }
                    self.process_token(Token::Text(InlineStr::from_str(rest)));
                    return;
                }
                other => token = other,
            }
        }
        match token {
            Token::StartTag { name, attrs, self_closing } => self.handle_start_tag(name, attrs, self_closing),
            Token::EndTag { name } => self.handle_end_tag(name),
            Token::Comment(text) => self.handle_comment(text),
            // KYVELIX-W124A: a processing instruction is inserted exactly like
            // a comment (same insertion-mode table), just as a nodeType-7 node.
            Token::ProcessingInstruction { target, data } => {
                self.handle_processing_instruction(target, data)
            }
            Token::Doctype { name, public_id, system_id, quirks, system_present } => self.handle_doctype(name, public_id, system_id, quirks, system_present),
            Token::Char(c) => self.handle_char(c),
            // KYVELIX-W79A: rawtext/script content arrives as Text.
            Token::Text(s) => self.handle_text(s),
            Token::Eof => {
                // KYVELIX-W89B: html spec "in table text" — the buffer is
                // flushed at EOF too.
                self.flush_table_text();
            }
        }
    }

    /// KYVELIX-W89B: html spec "in table text" `flushCharacters` — a run that
    /// contains any non-whitespace character is foster-parented in its
    /// entirety through the "in body" rules; an all-whitespace run is
    /// inserted into the current node.
    fn flush_table_text(&mut self) {
        if self.table_text.is_empty() {
            return;
        }
        let data = std::mem::take(&mut self.table_text);
        let foster = has_non_html_ws_bytes(data.as_bytes());
        if foster {
            // html spec "in table" anything else: foster parenting is enabled
            // BEFORE the token is processed with the "in body" rules, so the
            // reconstructed formatting elements are themselves foster-parented
            // (WPT adoption01.dat case 10).
            self.foster_parenting = true;
            self.reconstruct_active_formatting_elements();
            self.frameset_ok = false;
        }
        // KYVELIX-W447A: a NUL-free run is inserted as one bulk text node
        // (equivalent to the per-char coalescing loop, which walked the
        // sibling list for every character).
        if !data.as_bytes().contains(&0) {
            self.append_text_current(InlineStr::from_string(data));
        } else {
            for c in data.chars() {
                // html5lib's "in table text" drops a lone U+0000 token.
                if c == '\0' {
                    continue;
                }
                self.append_char_current(c);
            }
        }
        if foster {
            self.foster_parenting = false;
        }
    }

    /// KYVELIX-W447A: bulk text insertion honouring foster parenting and
    /// fragment insertion-target redirection.
    fn append_text_current(&mut self, s: InlineStr) {
        if s.is_empty() {
            return;
        }
        if self.foster_parenting {
            if let Some((parent, ref_child)) = self.foster_target() {
                self.append_text_before(parent, ref_child, s);
                return;
            }
        }
        if let Some(&last) = self.open_elements.last() {
            self.append_text(last, s);
        }
    }

    /// Bulk variant of `append_char_before`: coalesce the whole run into the
    /// text node immediately before `ref_child`, or move it into a new text
    /// node inserted there.
    fn append_text_before(&mut self, parent: NodeId, ref_child: Option<NodeId>, s: InlineStr) {
        if s.is_empty() {
            return;
        }
        let children = self.doc.children(parent).unwrap_or(&[]);
        let idx = match ref_child {
            Some(r) => children.iter().position(|&id| id == r).unwrap_or(children.len()),
            None => children.len(),
        };
        if idx > 0 {
            let prev = children[idx - 1];
            let is_text = self.doc.node(prev).map(|n| n.is_text()).unwrap_or(false);
            if is_text {
                if let Some(node) = self.doc.arena.node_mut(prev) {
                    if let Some(text) = node.data.as_text_mut() {
                        text.push_str(&s);
                        return;
                    }
                }
            }
        }
        let text_node = self.doc.create_text_inline_parse(s);
        self.insert_before_doc(parent, text_node, ref_child);
    }

    /// KYVELIX-W89B: enter the tokenizer state for a rawtext/rcdata element.
    /// `title`/`textarea` are RCDATA (character references decoded, ends at
    /// the matching end tag); `style`/`script`/`xmp`/`iframe`/`noembed`/
    /// `noframes`/`noscript` (scripting on) are RAWTEXT (no decoding, ends
    /// at any `</`); `plaintext` swallows the rest of the input.
    ///
    /// The insertion mode to return to is the mode in effect when the run
    /// STARTS (html spec "set the original insertion mode to the current
    /// insertion mode"), not a hardcoded "in body"/"in head": a `<style>`
    /// opened inside a table cell must return to "in cell", and one opened
    /// inside `<table><tr>` must return to "in row" (WPT tests18.dat cases
    /// 23 and 33).
    fn enter_rawtext(&mut self, name: &str) {
        self.rawtext_tag = name.to_string();
        // KYVELIX-W89B: record the insertion mode in effect when the run
        // starts so the end tag returns there (html spec "set the original
        // insertion mode to the current insertion mode").
        // KYVELIX-W152A: when the run was opened by a token dispatched from
        // "in row"/"in table body", the original mode is that dispatch's
        // origin, not the temporarily switched "in table".
        self.text_return_mode = Some(self.dispatch_origin.unwrap_or(self.mode));
        self.state = match name {
            "title" | "textarea" => TokenizerState::Rcdata,
            _ => TokenizerState::Rawtext,
        };
    }

    /// True when the rawtext/rcdata run for `self.rawtext_tag` ends here.
    fn rawtext_ends_at_pos(&self, pos: usize) -> bool {
        // KYVELIX-W89B: the fragment case has no "appropriate end tag token"
        // — no start tag token was emitted for the context element, so the
        // RCDATA/RAWTEXT/script-data run it opened continues to EOF (html
        // spec's fragment-parsing note; WPT tests4.dat cases 3/7/8 — a
        // `title` context keeps a literal `<title>` as text).
        if self.rawtext_no_end_tag {
            return false;
        }
        let rest = &self.input[pos..];
        if !rest.starts_with("</") {
            return false;
        }
        let after = &rest[2..];
        let tag = self.rawtext_tag.as_str();
        if self.state == TokenizerState::Rcdata {
            // RCDATA ends only at the matching end tag.
            if after.len() < tag.len() || !after[..tag.len()].eq_ignore_ascii_case(tag) {
                return false;
            }
            return match after.as_bytes().get(tag.len()) {
                // KYVELIX-W89B: EOF right after the tag name does NOT end the
                // run — the buffered `</script` characters are emitted as
                // text (html spec "RAWTEXT end tag name state" at EOF; WPT
                // tests16.dat case 9 `</SCRIPT`, tests2.dat case 18
                // `</SCRipt`).
                Some(b'>') | Some(b'/') => true,
                Some(&b) => b.is_ascii_whitespace(),
                None => false,
            };
        }
        if tag == "plaintext" {
            // plaintext never ends.
            return false;
        }
        // KYVELIX-W89B: RAWTEXT/script data only end at an APPROPRIATE end
        // tag — the tag name must match the element that opened the run
        // (html spec "RAWTEXT end tag name state": a non-matching name is
        // emitted as characters and the run continues). `</script>` inside
        // `<style>` is therefore text, not an end tag (WPT tests18.dat
        // cases 23/25/26).
        if after.len() < tag.len() || !after[..tag.len()].eq_ignore_ascii_case(tag) {
            return false;
        }
        match after.as_bytes().get(tag.len()) {
            // KYVELIX-W89B: EOF right after the tag name does NOT end the run
            // (see the RCDATA branch above; WPT tests16.dat case 9).
            Some(b'>') | Some(b'/') => true,
            Some(&b) => b.is_ascii_whitespace(),
            None => false,
        }
    }

    /// Create an element, apply attributes, and register its id (if any).
    ///
    /// KYVELIX-W89B: namespace-aware — inside foreign content (SVG/MathML)
    /// elements are created in the current foreign namespace, and their
    /// attribute names go through the spec's "adjust foreign attributes"
    /// tables. Previously every element was HTML-namespaced, so the corpus
    /// serialized `<svg>` instead of `<svg svg>` (211 failures).
    fn create_element_with_attrs(&mut self, name: &str, attrs: &mut [(IName, crate::inline_str::InlineStr)]) -> NodeId {
        let profiling = self.profiling;
        profile_stage(profiling, PROFILE_STAGE_TREE_CREATE);
        let t_alloc = if profiling { Some(Instant::now()) } else { None };
        let ns = if self.foreign_open == 0
            && self.fragment_context.is_none()
            && !self.reprocess_in_html_content
            && name != "svg"
            && name != "math"
        {
            None
        } else {
            self.namespace_for_tag(name, attrs)
        };
        if ns.is_none() {
            // KYVELIX-W447A: HTML fast path — build the element payload
            // (tag + attributes) before allocating the node, avoiding the
            // second node_mut lookup and per-attribute cache invalidation
            // (a fresh element's inline-visibility cache is already invalid).
            if attrs.is_empty() {
                let tag_name = crate::name_str::NameStr::from_str_interned(name, &mut self.doc.interner);
                let elem = crate::arena::ElementData::from_tag_name_str(tag_name);
                if let Some(t) = t_alloc {
                    self.profile.alloc_ns += t.elapsed().as_nanos() as u64;
                    self.profile.elements_created += 1;
                }
                let element = self.doc.create_element_data(elem);
                let code = tag_code(name);
                if code != TAG_UNKNOWN {
                    self.pending_insert = Some((element, code, html_term_mask(code), false));
                } else {
                    self.pending_insert = None;
                }
                return element;
            }
            let tag_name = crate::name_str::NameStr::from_str_interned(name, &mut self.doc.interner);
            let mut elem = crate::arena::ElementData::from_tag_name_str(tag_name);
            if let Some(t) = t_alloc {
                self.profile.alloc_ns += t.elapsed().as_nanos() as u64;
                self.profile.elements_created += 1;
            }
            profile_stage(profiling, PROFILE_STAGE_TREE_ATTR);
            let t_attr = if profiling { Some(Instant::now()) } else { None };
            if attrs.len() > 2 {
                elem.attrs.reserve_exact(attrs.len());
            }
            let mut has_id_attr = false;
            match attrs.len() {
                0 => {}
                1 => {
                    let (k, v) = &mut attrs[0];
                    let name = k.to_name_str(&mut self.doc.interner);
                    let key = k.as_ref();
                    if key == "id" && !v.is_empty() {
                        has_id_attr = true;
                    }
                    elem.attrs.push(crate::arena::Attr {
                        name,
                        value: std::mem::take(v),
                    });
                }
                2 => {
                    let (k0, v0) = &mut attrs[0];
                    let name0 = k0.to_name_str(&mut self.doc.interner);
                    let key0 = k0.as_ref();
                    if key0 == "id" && !v0.is_empty() {
                        has_id_attr = true;
                    }
                    elem.attrs.push(crate::arena::Attr {
                        name: name0,
                        value: std::mem::take(v0),
                    });
                    let (k1, v1) = &mut attrs[1];
                    let name1 = k1.to_name_str(&mut self.doc.interner);
                    let key1 = k1.as_ref();
                    if key1 == "id" && !v1.is_empty() {
                        has_id_attr = true;
                    }
                    if elem.attrs[0].name != key1 {
                        elem.attrs.push(crate::arena::Attr {
                            name: name1,
                            value: std::mem::take(v1),
                        });
                    }
                }
                _ => {
                    for (k, v) in attrs.iter_mut() {
                        let name = k.to_name_str(&mut self.doc.interner);
                        let key = k.as_ref();
                        if key == "id" && !v.is_empty() {
                            has_id_attr = true;
                        }
                        if !elem.attrs.iter().any(|a| a.name == key) {
                            elem.attrs.push(crate::arena::Attr {
                                name,
                                value: std::mem::take(v),
                            });
                        }
                    }
                }
            }
            if let Some(t) = t_attr {
                self.profile.attr_ns += t.elapsed().as_nanos() as u64;
                profile_stage(profiling, PROFILE_STAGE_TREE_OTHER);
            }
            let element = self.doc.create_element_data(elem);
            let code = tag_code(name);
            if code != TAG_UNKNOWN {
                self.pending_insert = Some((element, code, html_term_mask(code), false));
            } else {
                self.pending_insert = None;
            }
            if has_id_attr {
                self.doc.register_id_of_element(element);
            }
            return element;
        }
        let ns = ns.unwrap();
        self.pending_insert = None;
        let tag = adjust_foreign_tag_name(Some(ns), name);
        let id = self.doc.create_element_ns(&tag, Some(ns));
        // KYVELIX-W89B: `Node::element` lowercases the tag name, which
        // would undo the spec's "adjust SVG tag names" table — restore
        // the camelCase spelling (foreignObject, linearGradient, …).
        if let Some(el) = self.doc.arena.node_mut(id).and_then(|n| n.data.as_element_mut()) {
            el.tag_name = crate::name_str::NameStr::from_str(&tag);
        }
        if let Some(t) = t_alloc {
            self.profile.alloc_ns += t.elapsed().as_nanos() as u64;
            self.profile.elements_created += 1;
        }
        profile_stage(profiling, PROFILE_STAGE_TREE_ATTR);
        let t_attr = if profiling { Some(Instant::now()) } else { None };
        let mut has_id_attr = false;
        if let Some(elem) = self.doc.arena.node_mut(id).and_then(|n| n.data.as_element_mut()) {
            if attrs.len() > 2 {
                elem.attrs.reserve_exact(attrs.len());
            }
            for (k, v) in attrs.iter_mut() {
                let key = adjust_foreign_attr_name(Some(ns), k.as_ref());
                let key = key.as_ref();
                if key == "id" && !v.is_empty() {
                    has_id_attr = true;
                }
                elem.add_attr_if_absent_owned(key, std::mem::take(v));
            }
        }
        if let Some(t) = t_attr {
            self.profile.attr_ns += t.elapsed().as_nanos() as u64;
            profile_stage(profiling, PROFILE_STAGE_TREE_OTHER);
        }
        if has_id_attr {
            self.doc.register_id_of_element(id);
        }
        id
    }

    /// The namespace a start tag's element is created in (html spec "the
    /// rules for parsing tokens in foreign content"). `None` = HTML.
    fn namespace_for_tag(&self, name: &str, _attrs: &[(IName, crate::inline_str::InlineStr)]) -> Option<&'static str> {
        // `<svg>`/`<math>` always switch namespace, even inside foreign
        // content (WPT tests10: `<svg>` inside MathML is `<svg svg>`).
        if name == "svg" {
            return Some(NS_SVG);
        }
        if name == "math" {
            return Some(NS_MATH);
        }
        // KYVELIX-W435A: HTML-only fast path (no open foreign elements).
        if !self.reprocess_in_html_content && self.foreign_open == 0 && self.fragment_context.is_none() {
            return None;
        }
        // A token that a foreign-content breakout is reprocessing is handled
        // "according to the rules given in the section corresponding to the
        // current insertion mode in HTML content" — and those rules create
        // HTML-namespace elements, even though the adjusted current node is
        // still the foreign context element (WPT foreign-fragment.dat case 0:
        // `<nobr>` in an `svg path` context is an HTML `<nobr>`).
        if self.reprocess_in_html_content || !self.foreign_routing(name, false) {
            return None;
        }
        let current = self.current_foreign_ns()?;
        // The current (adjusted) node decides whether we are still in foreign
        // content: an HTML integration point parses its children as HTML, and
        // a MathML text integration point parses everything but mglyph/
        // malignmark as HTML.
        let top = self.open_elements.iter().rev().find_map(|&id| {
            let node = self.doc.node(id)?;
            if matches!(node.data, crate::arena::NodeData::DocumentFragment) {
                return None;
            }
            Some(node)
        });
        let Some(top) = top else { return Some(current) };
        if is_html_integration_point(top) {
            return None;
        }
        if current == NS_MATH
            && is_mathml_text_integration_point(top)
            && !matches!(name, "mglyph" | "malignmark")
        {
            return None;
        }
        Some(current)
    }

    /// The foreign namespace of the adjusted current node, if any.
    fn current_foreign_ns(&self) -> Option<&'static str> {
        if self.open_elements.len() == 1 {
            if let Some(ctx) = self.fragment_context {
                return match self
                    .doc
                    .node(ctx)
                    .and_then(|n| n.data.as_element())
                    .and_then(|e| e.namespace.as_deref())
                {
                    Some(NS_SVG) => Some(NS_SVG),
                    Some(NS_MATH) => Some(NS_MATH),
                    _ => None,
                };
            }
        }
        if self.foreign_open == 0 {
            return None;
        }
        let top = self.adjusted_current_node()?;
        match self
            .doc
            .node(top)
            .and_then(|n| n.data.as_element())
            .and_then(|e| e.namespace.as_deref())
        {
            Some(NS_SVG) => Some(NS_SVG),
            Some(NS_MATH) => Some(NS_MATH),
            _ => None,
        }
    }

    /// KYVELIX-W89B: the "adjusted current node" (html spec "the stack of
    /// open elements"): in the fragment case, while the stack of open
    /// elements still holds only the synthetic `html` root, it is the
    /// parser's fragment context element — that is what makes the
    /// foreign-content rules (and the HTML/MathML integration-point checks)
    /// apply to the fragment's very first tokens. Otherwise it is the
    /// topmost node on the stack that is not a template's contents fragment.
    fn adjusted_current_node(&self) -> Option<NodeId> {
        if self.fragment_context.is_some() && self.open_elements.len() == 1 {
            return self.fragment_context;
        }
        self.open_elements
            .iter()
            .rev()
            .copied()
            .find(|&id| {
                self.doc
                    .node(id)
                    .map(|n| !matches!(n.data, crate::arena::NodeData::DocumentFragment))
                    .unwrap_or(false)
            })
    }

    /// KYVELIX-W89B: html spec "compute the adjusted insertion location" —
    /// the insertion target redirection map sends every insertion into the
    /// synthetic `html` root to the fragment's context element instead, so
    /// the parsed nodes become the context element's children (which is what
    /// `innerHTML` produces). `None` when no redirection applies.
    fn redirect_insertion_target(&self, target: NodeId) -> Option<NodeId> {
        let ctx = self.fragment_context?;
        // Only the synthetic root is redirected — a real `<html>` element
        // created by the fragment itself is not.
        if self.open_elements.first().copied() == Some(target) && self.stack_tag_is(target, "html") {
            return Some(ctx);
        }
        None
    }

    /// The real parent for an insertion aimed at `target` (the redirection
    /// map applied).
    fn insertion_parent(&self, target: NodeId) -> NodeId {
        self.redirect_insertion_target(target).unwrap_or(target)
    }

    /// KYVELIX-W89B: html spec "the rules for parsing tokens in foreign
    /// content" routing — `true` when the token must be handled by the
    /// foreign-content rules instead of the current insertion mode.
    fn foreign_routing(&self, name: &str, is_end_tag: bool) -> bool {
        // A token that a foreign-content breakout is reprocessing never goes
        // back through the dispatcher (html spec "in foreign content").
        if self.reprocess_in_html_content {
            return false;
        }
        if self.foreign_open == 0 && self.fragment_context.is_none() {
            return false;
        }
        if self.current_foreign_ns().is_none() {
            return false;
        }
        let Some(top) = self.adjusted_current_node() else { return false };
        let Some(node) = self.doc.node(top) else { return false };
        // An HTML integration point handles start tags and characters with
        // the HTML rules; end tags still go to foreign content.
        if is_html_integration_point(node) {
            return is_end_tag;
        }
        // A MathML text integration point handles characters and every start
        // tag except mglyph/malignmark.
        if is_mathml_text_integration_point(node) {
            if is_end_tag {
                return true;
            }
            return matches!(name, "mglyph" | "malignmark");
        }
        true
    }

    /// KYVELIX-W89B: html spec "in foreign content" breakout — "While the
    /// current node is not a MathML text integration point, an HTML
    /// integration point, or an element in the HTML namespace, pop the
    /// current node off the stack of open elements." The current node is the
    /// ADJUSTED current node, which in the fragment case is the context
    /// element — an element that is not on the stack at all. The synthetic
    /// `html` root is therefore the floor: it is never popped, and the
    /// reprocessed token is inserted into it and redirected to the context
    /// element by the insertion target redirection map (WPT
    /// foreign-fragment.dat cases 0/1/38/40/47/48/58/61-65).
    fn foreign_breakout_pop(&mut self) {
        loop {
            let pop = match self.adjusted_current_node().and_then(|id| self.doc.node(id)) {
                None => false,
                Some(node) => {
                    if matches!(node.data, crate::arena::NodeData::DocumentFragment) {
                        false
                    } else {
                        let ns = node.data.as_element().and_then(|e| e.namespace.as_deref());
                        !(ns.is_none()
                            || ns == Some(NS_HTML)
                            || is_html_integration_point(node)
                            || is_mathml_text_integration_point(node))
                            // The fragment-case floor: the synthetic root is
                            // the only element left and must stay.
                            && self.open_elements.len() > 1
                    }
                }
            };
            if !pop {
                return;
            }
            self.stack_pop();
        }
    }

    /// KYVELIX-W89B: html spec "in foreign content" — the start tags that
    /// make the parser pop out of foreign content and reprocess the token
    /// with the rules of the current insertion mode.
    fn foreign_breakout(name: &str, attrs: &[(IName, crate::inline_str::InlineStr)]) -> bool {
        matches!(
            name,
            "b" | "big"
                | "blockquote"
                | "body"
                | "br"
                | "center"
                | "code"
                | "dd"
                | "div"
                | "dl"
                | "dt"
                | "em"
                | "embed"
                | "h1"
                | "h2"
                | "h3"
                | "h4"
                | "h5"
                | "h6"
                | "head"
                | "hr"
                | "i"
                | "img"
                | "li"
                | "listing"
                | "menu"
                | "meta"
                | "nobr"
                | "ol"
                | "p"
                | "pre"
                | "ruby"
                | "s"
                | "small"
                | "span"
                | "strong"
                | "strike"
                | "sub"
                | "sup"
                | "table"
                | "tt"
                | "u"
                | "ul"
                | "var"
        ) || (name == "font"
            && attrs
                .iter()
                .any(|(k, _)| matches!(k.as_ref(), "color" | "face" | "size")))
    }

    /// KYVELIX-W89B: whether character tokens are handled by the foreign-content
    /// rules (the adjusted current node is in a foreign namespace and is not
    /// an integration point). html5lib's `InForeignContentPhase.
    /// processCharacters` converts U+0000 to U+FFFD and does not reconstruct
    /// the active formatting elements.
    fn foreign_chars(&self) -> bool {
        if self.foreign_open == 0 && self.fragment_context.is_none() {
            return false;
        }
        if self.current_foreign_ns().is_none() {
            return false;
        }
        let Some(top) = self.adjusted_current_node() else { return false };
        let Some(node) = self.doc.node(top) else { return false };
        !is_html_integration_point(node) && !is_mathml_text_integration_point(node)
    }

    /// KYVELIX-W89B: html spec "in foreign content" start-tag rules — a
    /// breakout element pops the foreign elements off the stack and the token
    /// is reprocessed; anything else is inserted in the current foreign
    /// namespace (and popped again when self-closing).
    fn handle_foreign_start_tag(
        &mut self,
        name: IName,
        mut attrs: AttrList,
        self_closing: bool,
    ) {
        if Self::foreign_breakout(&name, &attrs) {
            self.foreign_breakout_pop();
            // html spec: reprocess in HTML content, bypassing the dispatcher.
            self.reprocess_in_html_content = true;
            self.handle_start_tag(name, attrs, self_closing);
            return;
        }
        let element = self.create_element_with_attrs(&name, &mut attrs);
        self.insert_element(element);
        if self_closing {
            self.pop_element(element);
        }
    }

    /// KYVELIX-W89B: html spec "in head"/"in body"/"in table" `<template>`
    /// — insert the template element, allocate its `content`
    /// DocumentFragment, make the fragment the current insertion point and
    /// push the "appropriate insertion mode" onto the stack of template
    /// insertion modes. Previously `<template>` was an ordinary element, so
    /// its children landed directly inside it and the `content` line never
    /// appeared (WPT template.dat, 119 cases).
    fn handle_template_start_tag(&mut self, attrs: &mut [(IName, crate::inline_str::InlineStr)]) {
        let element = self.create_element_with_attrs("template", attrs);
        self.insert_element(element);
        // KYVELIX-W89B: the template's children live in a DocumentFragment
        // (the "content"), and that fragment — not the template element
        // itself — stands for the template on the stack of open elements.
        // Pushing both would make every scope walk terminate one level too
        // early (WPT template.dat: `<template><td>` recursed forever).
        self.stack_retain(|&id| id != element);
        let fragment = self.doc.create_fragment();
        self.doc.template_contents.insert(element, fragment);
        self.stack_push(fragment);
        // KYVELIX-W89B: html spec — a marker goes on the list of active
        // formatting elements, the frameset-ok flag is cleared, the current
        // insertion mode is saved on the stack of template insertion modes
        // and the mode becomes "in template".
        self.active_formatting.push(ActiveFormatEntry {
            element,
            marker: true,
            code: 0,
        });
        self.frameset_ok = false;
        // html spec "in head" `<template>`: "in template" itself is pushed on
        // the stack of template insertion modes (NOT the current mode) — the
        // "in template" rules pop/push it as they switch modes, and
        // "reset the insertion mode appropriately" reads it back when the
        // stack of open elements still holds a template (WPT template.dat
        // cases 37/75).
        self.template_insertion_modes.push(InsertionMode::InTemplate);
        self.set_insertion_mode(InsertionMode::InTemplate);
    }

    /// KYVELIX-W89B: html spec "in template" `</template>` — pop everything
    /// up to and including the template element (and its content fragment),
    /// clear the active formatting elements up to the last marker, and
    /// restore the saved insertion mode.
    fn handle_template_end_tag(&mut self) {
        // html spec "in head" `</template>`: "If there is no template element
        // on the stack of open elements, then this is a parse error; ignore
        // the token." — a plain stack check, NOT "in scope" (a `<td>` on top
        // of the template is in the default scope list and would abort the
        // walk: WPT template.dat cases 103/104/106).
        // KYVELIX-W89B: the template element itself never rides the stack
        // here — its content fragment does — so the boundary is the INNERMOST
        // fragment, not "the first node named template". A FOREIGN element
        // named "template" (an SVG `<template>` inside `<svg><foo>`) is an
        // ordinary foreign element: popping up to and including IT would leave
        // the enclosing HTML template open, and the following tokens would
        // land inside its content instead of the body (WPT template.dat case
        // 106 `<template><svg><foo><template><foreignObject><div></template>
        // <div>`).
        let Some(frag_idx) = self.open_elements.iter().rposition(|&id| {
            self.doc
                .node(id)
                .map(|n| matches!(n.data, crate::arena::NodeData::DocumentFragment))
                .unwrap_or(false)
        }) else {
            return;
        };
        self.generate_implied_end_tags(None);
        // Truncating drops the fragment and everything above it in one
        // amortized-O(1) step (a `pop_element` loop would be quadratic in the
        // number of open elements inside the template).
        self.stack_truncate(frag_idx);
        // Clear the list of active formatting elements up to the last marker.
        while let Some(entry) = self.active_formatting.last() {
            if entry.marker {
                self.active_formatting.pop();
                break;
            }
            self.active_formatting.pop();
        }
        self.template_insertion_modes.pop();
        self.reset_insertion_mode();
    }

    fn handle_start_tag(&mut self, name: IName, mut attrs: AttrList, self_closing: bool) {
        // KYVELIX-W447A: well-formed table-content fast paths (HTML content
        // only; foreign/fragment/reprocess tokens take the generic path).
        if self.foreign_open == 0
            && self.fragment_context.is_none()
            && !self.reprocess_in_html_content
        {
            match self.mode {
                InsertionMode::InCell => match name.as_ref() {
                    "span" => {
                        if !self.active_formatting.is_empty()
                            && !self.active_formatting.last().map(|e| e.marker).unwrap_or(true)
                        {
                            self.reconstruct_active_formatting_elements();
                        }
                        let element = self.create_element_with_attrs("span", &mut attrs);
                        self.insert_element(element);
                        return;
                    }
                    "a" => {
                        if self.active_formatting.last().map(|e| e.marker).unwrap_or(false) {
                            let element = self.create_element_with_attrs("a", &mut attrs);
                            self.insert_element(element);
                            self.active_formatting.push(ActiveFormatEntry {
                                element,
                                marker: false,
                                code: TAG_A,
                            });
                            return;
                        }
                    }
                    _ => {}
                },
                InsertionMode::InRow => match name.as_ref() {
                    "td" | "th" => {
                        if !matches!(self.top_code(), TAG_TR | TAG_HTML | TAG_TEMPLATE) {
                            self.clear_stack_to_table_row_context();
                        }
                        let element = self.create_element_with_attrs(&name, &mut attrs);
                        self.active_formatting.push(ActiveFormatEntry {
                            element,
                            marker: true,
                            code: 0,
                        });
                        self.insert_element(element);
                        self.set_insertion_mode(InsertionMode::InCell);
                        return;
                    }
                    _ => {}
                },
                InsertionMode::InTableBody => {
                    if name.as_ref() == "tr" {
                        if !matches!(
                            self.top_code(),
                            TAG_TBODY | TAG_THEAD | TAG_TFOOT | TAG_HTML | TAG_TEMPLATE
                        ) {
                            self.clear_stack_to_table_body_context();
                        }
                        let element = self.create_element_with_attrs("tr", &mut attrs);
                        self.insert_element(element);
                        self.set_insertion_mode(InsertionMode::InRow);
                        return;
                    }
                }
                _ => {}
            }
        }
        let current_mode = self.current_insertion_mode();
        if self.trace {
            eprintln!("START {:?} mode={:?} stack={:?}", name, current_mode, self.open_elements.iter().map(|&id| self.stack_tag_ref(id)).collect::<Vec<_>>());
        }
        // KYVELIX-W89B: html spec "the rules for parsing tokens in foreign
        // content" — while the adjusted current node is in a foreign
        // namespace (and is not an integration point) the token is handled by
        // the foreign-content rules, which is where the "breakout" elements
        // pop back out to HTML.
        if (self.foreign_open != 0 || self.fragment_context.is_some() || self.reprocess_in_html_content)
            && self.foreign_routing(&name, false)
        {
            self.handle_foreign_start_tag(name, attrs, self_closing);
            return;
        }
        match current_mode {
            InsertionMode::Initial => {
                if name == "html" {
                    let element = self.create_element_with_attrs(&name, &mut attrs);
                    self.insert_element(element);
                    self.set_insertion_mode(InsertionMode::BeforeHtml);
                } else {
                    self.insert_html_element();
                    self.handle_start_tag(name, attrs, self_closing);
                }
            }
            InsertionMode::BeforeHtml => {
                if name == "html" {
                    // KYVELIX-W89B: html spec "before html" — create the html
                    // element (or merge attributes into an existing one) and
                    // push it on the stack of open elements. Previously the
                    // element was never created here, so every
                    // `<!DOCTYPE html><html>…` document parsed with an EMPTY
                    // stack: head/body/content landed on orphan nodes and the
                    // EOF synthesis built a second, empty html/head/body chain
                    // (WPT tests3, template.dat, …).
                    if let Some(html) = self.doc.document_element() {
                        if !self.open_elements.contains(&html) {
                            self.stack_push(html);
                        }
                        // KYVELIX-W89B: html5lib `startTagHtml` merges the
                        // attributes WITHOUT overwriting an existing one (WPT
                        // tests14.dat case 3, webkit01.dat case 16).
                        for attr in attrs {
                            let node = self.doc.arena.node_mut(html).unwrap();
                            if !node.has_attr(&attr.0) {
                                node.set_attr(&attr.0, &attr.1);
                            }
                        }
                    } else {
                        let element = self.create_element_with_attrs(&name, &mut attrs);
                        self.insert_element(element);
                    }
                    self.set_insertion_mode(InsertionMode::BeforeHead);
                } else {
                    self.insert_html_element();
                    self.handle_start_tag(name, attrs, self_closing);
                }
            }
            InsertionMode::BeforeHead => {
                if name == "head" {
                    // KYVELIX-W79A: actually create the head element (was
                    // assumed to exist — it didn't, so head children were
                    // dropped).
                    self.insert_head_element();
                    self.set_insertion_mode(InsertionMode::InHead);
                } else {
                    self.insert_head_element();
                    self.handle_start_tag(name, attrs, self_closing);
                }
            }
            InsertionMode::InHead => {
                self.handle_in_head_start_tag(name, attrs, self_closing);
            }
            InsertionMode::AfterHead => {
                if name == "body" {
                    // KYVELIX-W89B: html spec "after head" `<body>` — "Insert
                    // an html element for a 'body' start tag token with no
                    // attributes. Switch the insertion mode to 'in body'.
                    // Reprocess the current token." This is NOT the "in body"
                    // `<body>` rule (which carries the fragment-case guard), so
                    // a fragment with an `html` context grows a head/body pair
                    // and the reprocessed token then merges its attributes onto
                    // the new body (WPT tests_innerHTML_1.dat case 3, tests6.dat
                    // case 44, tests7.dat case 27).
                    self.insert_body_element();
                    self.handle_start_tag(name, attrs, self_closing);
                } else if name == "html" {
                    self.handle_in_body_start_tag(name, attrs, self_closing);
                } else if name == "frameset" {
                    let element = self.create_element_with_attrs("frameset", &mut attrs);
                    self.insert_element(element);
                    self.set_insertion_mode(InsertionMode::InFrameset);
                } else if matches!(
                    name.as_ref(),
                    "base" | "basefont" | "bgsound" | "link" | "meta" | "noframes" | "script"
                        | "style" | "template" | "title"
                ) {
                    // KYVELIX-W89B: html spec "after head" — a head-element
                    // start tag re-opens the head, is processed "in head",
                    // and the head is popped again (WPT tests7 case 2:
                    // `<head></head><title>X</title>` keeps the title in the
                    // head).
                    let head = self.doc.head();
                    if let Some(head) = head {
                        self.stack_push(head);
                    }
                    self.handle_in_head_start_tag(name, attrs, self_closing);
                    if let Some(head) = head {
                        self.stack_retain(|&id| id != head);
                    }
                } else {
                    // KYVELIX-W89B: html5lib `AfterHeadPhase.anythingElse`
                    // inserts the body, switches to "in body" AND sets the
                    // frameset-ok flag back to "ok" — a `<frameset>` after
                    // ordinary body content therefore still replaces the body
                    // (WPT template.dat cases 43-45, plain-text-unsafe).
                    self.insert_body_element();
                    self.frameset_ok = true;
                    self.handle_start_tag(name, attrs, self_closing);
                }
            }
            InsertionMode::InBody => {
                self.handle_in_body_start_tag(name, attrs, self_closing);
            }
            // KYVELIX-W89B: html spec "in frameset" — only `<frameset>` and
            // `<frame>` are honoured; everything else (including `<html>`)
            // is ignored, so a frameset document never grows a body.
            InsertionMode::InFrameset => {
                match name.as_ref() {
                    "frameset" => {
                        let element = self.create_element_with_attrs("frameset", &mut attrs);
                        self.insert_element(element);
                    }
                    // KYVELIX-W89B: html5lib `InFramesetPhase.startTagFrame`
                    // inserts the frame and immediately pops it (void).
                    "frame" => {
                        let element = self.create_element_with_attrs("frame", &mut attrs);
                        self.insert_element(element);
                        self.pop_element_last();
                    }
                    // KYVELIX-W89B: html5lib `InFramesetPhase.startTagNoframes`
                    // hands the token to the "in head" rules, which treat
                    // `<noframes>` as RAWTEXT (WPT tests18 case 30).
                    "noframes" => self.handle_in_head_start_tag(name, attrs, self_closing),
                    _ => {}
                }
            }
            // KYVELIX-W89B: html spec "after frameset" — only `<noframes>`
            // (processed "in head", i.e. RAWTEXT) and `<html>` are honoured;
            // every other token is ignored, so nothing is ever appended to a
            // frameset document after the frameset is closed.
            InsertionMode::AfterFrameset => match name.as_ref() {
                "noframes" => self.handle_in_head_start_tag(name, attrs, self_closing),
                "html" => self.handle_in_body_start_tag(name, attrs, self_closing),
                _ => {}
            },
            // KYVELIX-W89B: html spec "in template" — the mode is switched
            // per token (table start tags switch to the matching table mode,
            // everything else to "in body") and the token is reprocessed.
            InsertionMode::InTemplate => {
                match name.as_ref() {
                    "caption" | "colgroup" | "tbody" | "tfoot" | "thead" => {
                        self.template_insertion_modes.pop();
                        self.template_insertion_modes.push(InsertionMode::InTable);
                        self.set_insertion_mode(InsertionMode::InTable);
                        self.handle_start_tag(name, attrs, self_closing);
                    }
                    "col" => {
                        self.template_insertion_modes.pop();
                        self.template_insertion_modes.push(InsertionMode::InColumnGroup);
                        self.set_insertion_mode(InsertionMode::InColumnGroup);
                        self.handle_start_tag(name, attrs, self_closing);
                    }
                    "tr" => {
                        self.template_insertion_modes.pop();
                        self.template_insertion_modes.push(InsertionMode::InTableBody);
                        self.set_insertion_mode(InsertionMode::InTableBody);
                        self.handle_start_tag(name, attrs, self_closing);
                    }
                    "td" | "th" => {
                        self.template_insertion_modes.pop();
                        self.template_insertion_modes.push(InsertionMode::InRow);
                        self.set_insertion_mode(InsertionMode::InRow);
                        self.handle_start_tag(name, attrs, self_closing);
                    }
                    "base" | "basefont" | "bgsound" | "link" | "meta" | "noframes" | "script"
                    | "style" | "template" | "title" => {
                        self.handle_in_head_start_tag(name, attrs, self_closing);
                    }
                    _ => {
                        self.template_insertion_modes.pop();
                        self.template_insertion_modes.push(InsertionMode::InBody);
                        self.set_insertion_mode(InsertionMode::InBody);
                        self.handle_start_tag(name, attrs, self_closing);
                    }
                }
            }
            InsertionMode::Text => {
                if name == "script" || name == "style" {
                    let element = self.create_element_with_attrs(&name, &mut attrs);
                    self.insert_element(element);
                }
            }
            // KYVELIX-W89B: html spec "clear the stack back to a table
            // context" — pop until the current node is `table` or `html`
            // (html5lib `clearStackToTableContext`).
            InsertionMode::InTable => {
                match name.as_ref() {
                    "template" => self.handle_template_start_tag(&mut attrs),
                    "caption" => {
                        self.clear_stack_to_table_context();
                        let element = self.create_element_with_attrs("caption", &mut attrs);
                        self.active_formatting.push(ActiveFormatEntry {
                            element,
                            marker: true,
                            code: 0,
                        });
                        self.insert_element(element);
                        self.set_insertion_mode(InsertionMode::InCaption);
                    }
                    "colgroup" => {
                        self.clear_stack_to_table_context();
                        let element = self.create_element_with_attrs("colgroup", &mut attrs);
                        self.insert_element(element);
                        self.set_insertion_mode(InsertionMode::InColumnGroup);
                    }
                    "col" => {
                        // KYVELIX-W89B: html spec "in table" — a `<col>` with
                        // no open colgroup implies one, then reprocesses.
                        self.clear_stack_to_table_context();
                        let cg = self.create_element_with_attrs("colgroup", &mut []);
                        self.insert_element(cg);
                        self.set_insertion_mode(InsertionMode::InColumnGroup);
                        self.handle_start_tag(name, attrs, self_closing);
                    }
                    "tbody" | "thead" | "tfoot" => {
                        self.clear_stack_to_table_context();
                        let element = self.create_element_with_attrs(&name, &mut attrs);
                        self.insert_element(element);
                        self.set_insertion_mode(InsertionMode::InTableBody);
                    }
                    "tr" => {
                        // KYVELIX-W89B: html spec "in table" — a `<tr>` with
                        // no open tbody/thead/tfoot implies a tbody, then
                        // reprocesses in "in table body".
                        self.clear_stack_to_table_context();
                        let tbody = self.create_element_with_attrs("tbody", &mut []);
                        self.insert_element(tbody);
                        self.set_insertion_mode(InsertionMode::InTableBody);
                        self.handle_start_tag(name, attrs, self_closing);
                    }
                    "td" | "th" => {
                        // KYVELIX-W89B: html spec "in table" — a cell implies
                        // tbody + tr, then reprocesses in "in row".
                        self.clear_stack_to_table_context();
                        let tbody = self.create_element_with_attrs("tbody", &mut []);
                        self.insert_element(tbody);
                        self.set_insertion_mode(InsertionMode::InTableBody);
                        let tr = self.create_element_with_attrs("tr", &mut []);
                        self.insert_element(tr);
                        self.set_insertion_mode(InsertionMode::InRow);
                        self.handle_start_tag(name, attrs, self_closing);
                    }
                    "table" => {
                        // html spec "in table" — a nested `<table>` closes the
                        // open one first, then reprocesses. Without the table
                        // -scope guard the token is reprocessed forever
                        // (WPT tricky01 case 7).
                        if self.has_in_table_scope("table") {
                            self.handle_end_tag(IName::Borrowed("table"));
                            self.handle_start_tag(name, attrs, self_closing);
                        }
                    }
                    "style" | "script" => self.handle_in_head_start_tag(name, attrs, self_closing),
                    "input" => {
                        // html spec "in table" — only `<input type=hidden>`
                        // stays inside the table; every other input is
                        // foster-parented (WPT tests7 case 18).
                        let hidden = attrs
                            .iter()
                            .any(|(k, v)| k == "type" && v.eq_ignore_ascii_case("hidden"));
                        if hidden {
                            let element = self.create_element_with_attrs("input", &mut attrs);
                            self.insert_void_element(element);
                        } else {
                            self.table_voodoo_start_tag(name, attrs, self_closing);
                        }
                    }
                    "form" => {
                        // html spec "in table" — a `<form>` with no open form
                        // element pointer is inserted and immediately popped.
                        // A template on the stack of open elements makes the
                        // parser "parse template contents", so the pointer is
                        // neither consulted nor set.
                        let in_template = self.has_template_on_stack();
                        if self.form_pointer.is_some() && !in_template {
                            return;
                        }
                        let element = self.create_element_with_attrs("form", &mut attrs);
                        self.insert_element(element);
                        if !in_template {
                            self.form_pointer = Some(element);
                        }
                        self.pop_element(element);
                    }
                    _ => self.table_voodoo_start_tag(name, attrs, self_closing),
                }
            }
            // KYVELIX-W89B: the remaining table modes used to fall through to
            // "in body", which lost the implied tbody/tr/cell structure.
            InsertionMode::InTableBody => {
                match name.as_ref() {
                    "html" => self.handle_in_body_start_tag(name, attrs, self_closing),
                    "tr" => {
                        if !matches!(
                            self.top_code(),
                            TAG_TBODY | TAG_THEAD | TAG_TFOOT | TAG_HTML | TAG_TEMPLATE
                        ) {
                            self.clear_stack_to_table_body_context();
                        }
                        let element = self.create_element_with_attrs("tr", &mut attrs);
                        self.insert_element(element);
                        self.set_insertion_mode(InsertionMode::InRow);
                    }
                    "td" | "th" => {
                        // html spec "in table body": a cell implies a tr.
                        self.clear_stack_to_table_body_context();
                        let tr = self.create_element_with_attrs("tr", &mut []);
                        self.insert_element(tr);
                        self.set_insertion_mode(InsertionMode::InRow);
                        self.handle_start_tag(name, attrs, self_closing);
                    }
                    "caption" | "col" | "colgroup" | "tbody" | "tfoot" | "thead" => {
                        // html spec "in table body" — close the current
                        // section, switch back to "in table" and reprocess.
                        if self.has_in_table_scope("tbody")
                            || self.has_in_table_scope("thead")
                            || self.has_in_table_scope("tfoot")
                        {
                            self.clear_stack_to_table_body_context();
                            let current = self
                                .open_elements
                                .last()
                                .copied()
                                .and_then(|id| self.doc.node(id).and_then(|n| n.tag_name()))
                                .map(|t| intern_name(t, KNOWN_TAGS))
                                .unwrap_or(IName::Borrowed(""));
                            self.handle_end_tag(current);
                            self.handle_start_tag(name, attrs, self_closing);
                        }
                    }
                    _ => {
                        // html spec "in table body" — anything else is
                        // processed with the "in table" rules WITHOUT changing
                        // the insertion mode (WPT tests17.dat case 0:
                        // `<table><tbody><select><tr>` puts the `<tr>` back
                        // inside the tbody). A sub-rule that switches the mode
                        // itself (a `<template>` → "in template") wins.
                        let saved = self.mode;
                        self.dispatch_in_table(saved, |me| {
                            me.handle_start_tag(name, attrs, self_closing)
                        });
                    }
                }
            }
            InsertionMode::InRow => {
                match name.as_ref() {
                    "html" => self.handle_in_body_start_tag(name, attrs, self_closing),
                    "td" | "th" => {
                        if !matches!(self.top_code(), TAG_TR | TAG_HTML | TAG_TEMPLATE) {
                            self.clear_stack_to_table_row_context();
                        }
                        let element = self.create_element_with_attrs(&name, &mut attrs);
                        self.active_formatting.push(ActiveFormatEntry {
                            element,
                            marker: true,
                            code: 0,
                        });
                        self.insert_element(element);
                        self.set_insertion_mode(InsertionMode::InCell);
                    }
                    "caption" | "col" | "colgroup" | "tbody" | "tfoot" | "thead" | "tr" => {
                        // html spec "in row" — close the open `<tr>`, switch
                        // back to "in table body" and reprocess. The guard
                        // matters: inside a `<template>` there is no tbody in
                        // table scope, so the token is ignored instead of
                        // looping forever (WPT template.dat case 54).
                        if self.has_in_table_scope("tbody")
                            || self.has_in_table_scope("thead")
                            || self.has_in_table_scope("tfoot")
                        {
                            self.clear_stack_to_table_row_context();
                            self.pop_element_last();
                            self.set_insertion_mode(InsertionMode::InTableBody);
                            self.handle_start_tag(name, attrs, self_closing);
                        }
                    }
                    _ => {
                        // html spec "in row" — anything else is processed with
                        // the "in table" rules WITHOUT changing the insertion
                        // mode (a sub-rule that switches the mode itself wins).
                        // KYVELIX-W152A: see the "in table body" note — the
                        // mode epoch decides, not the resulting mode.
                        let saved = self.mode;
                        self.dispatch_in_table(saved, |me| {
                            me.handle_start_tag(name, attrs, self_closing)
                        });
                    }
                }
            }
            InsertionMode::InCell => {
                match name.as_ref() {
                    "html" => self.handle_in_body_start_tag(name, attrs, self_closing),
                    "caption" | "colgroup" | "col" | "tbody" | "thead" | "tfoot" | "tr" | "td"
                    | "th" => {
                        // html spec "in cell" — close the cell, switch back to
                        // "in row" and reprocess.
                        if self.has_in_table_scope("td") || self.has_in_table_scope("th") {
                            self.pop_until_cell();
                            self.set_insertion_mode(InsertionMode::InRow);
                            self.handle_start_tag(name, attrs, self_closing);
                        }
                    }
                    // KYVELIX-W447A: inline the common cell-content fast paths
                    // (same rules as `handle_in_body_start_tag`).
                    "span" => {
                        if !self.active_formatting.is_empty()
                            && !self.active_formatting.last().map(|e| e.marker).unwrap_or(true)
                        {
                            self.reconstruct_active_formatting_elements();
                        }
                        let element = self.create_element_with_attrs("span", &mut attrs);
                        self.insert_element(element);
                    }
                    "a" => {
                        if self.active_formatting.last().map(|e| e.marker).unwrap_or(false) {
                            let element = self.create_element_with_attrs("a", &mut attrs);
                            self.insert_element(element);
                            self.active_formatting.push(ActiveFormatEntry {
                                element,
                                marker: false,
                                code: TAG_A,
                            });
                        } else {
                            self.handle_in_body_start_tag(name, attrs, self_closing);
                        }
                    }
                    _ => self.handle_in_body_start_tag(name, attrs, self_closing),
                }
            }
            InsertionMode::InCaption => {
                match name.as_ref() {
                    "html" => self.handle_in_body_start_tag(name, attrs, self_closing),
                    "caption" | "colgroup" | "col" | "tbody" | "thead" | "tfoot" | "tr" | "td"
                    | "th" => {
                        // html spec "in caption" — close the caption, switch
                        // back to "in table" and reprocess.
                        if self.has_in_table_scope("caption") {
                            self.handle_end_tag(IName::Borrowed("caption"));
                            self.handle_start_tag(name, attrs, self_closing);
                        }
                    }
                    _ => self.handle_in_body_start_tag(name, attrs, self_closing),
                }
            }
            InsertionMode::InColumnGroup => {
                match name.as_ref() {
                    "html" => self.handle_in_body_start_tag(name, attrs, self_closing),
                    "col" => {
                        let element = self.create_element_with_attrs("col", &mut attrs);
                        self.insert_void_element(element);
                    }
                    "template" => self.handle_template_start_tag(&mut attrs),
                    _ => {
                        // html spec "in column group" — anything else: if the
                        // current node is not a colgroup element the token is
                        // ignored (a `<col>` is inserted and immediately
                        // popped, so inside a `<template>` nothing is left to
                        // pop — WPT template.dat cases 77/79/80). Otherwise
                        // pop the colgroup, switch to "in table" and reprocess.
                        if self.current_is("colgroup") {
                            self.pop_until("colgroup");
                            self.set_insertion_mode(InsertionMode::InTable);
                            self.handle_start_tag(name, attrs, self_closing);
                        }
                    }
                }
            }
            // KYVELIX-W89B: html spec "after body"/"after after body" — a start tag
            // switches back to "in body" and is reprocessed (html5lib
            // `AfterBodyPhase.startTagOther`/`AfterAfterBodyPhase`).
            InsertionMode::AfterBody | InsertionMode::AfterAfterBody => {
                self.set_insertion_mode(InsertionMode::InBody);
                self.handle_start_tag(name, attrs, self_closing);
            }
            // KYVELIX-W89B: html spec "after after frameset" — `<html>` is
            // processed "in body", `<noframes>` "in head", everything else is
            // a parse error and is DROPPED (html5lib
            // `AfterAfterFramesetPhase.startTagOther`).
            InsertionMode::AfterAfterFrameset => match name.as_ref() {
                "html" => {
                    self.set_insertion_mode(InsertionMode::InBody);
                    self.handle_start_tag(name, attrs, self_closing);
                }
                "noframes" => self.handle_in_head_start_tag(name, attrs, self_closing),
                _ => {}
            },
            _ => {
                self.handle_in_body_start_tag(name, attrs, self_closing);
            }
        }
    }

    /// KYVELIX-W89B: html spec "in body" `</h1>`-`</h6>` — pop elements from the
/// stack of open elements until a heading element (h1-h6) has been popped
/// (html5lib `endTagHeading`).
fn pop_until_heading(&mut self) {
        while let Some(&last) = self.open_elements.last() {
            let is_heading = matches!(self.stack_tag_ref(last), "h1" | "h2" | "h3" | "h4" | "h5" | "h6");
            self.pop_element(last);
            if is_heading {
                return;
            }
        }
    }

    /// KYVELIX-W89B: close the current td/th cell.
    fn pop_until_cell(&mut self) {
        while let Some(&last) = self.open_elements.last() {
            let tag = self.doc.node(last).and_then(|n| n.tag_name()).unwrap_or("");
            let done = matches!(tag, "td" | "th" | "table" | "html");
            self.pop_element(last);
            if done {
                break;
            }
        }
    }

    /// KYVELIX-W89B: html spec "in head" start-tag rules (also used by
    /// "in template" for the head-only tags).
    fn handle_in_head_start_tag(&mut self, name: IName, mut attrs: AttrList, self_closing: bool) {
        match name.as_ref() {
            "html" => self.handle_in_body_start_tag(name, attrs, self_closing),
            "head" => {}
            // KYVELIX-W89B: a `<template>` in the head stays in the head
            // (html spec "in head"); it used to fall through to the body.
            "template" => self.handle_template_start_tag(&mut attrs),
            "title" | "style" | "script" | "noscript" | "noframes" => {
                let element = self.create_element_with_attrs(&name, &mut attrs);
                self.insert_element(element);
                // KYVELIX-W89B: switch the TOKENIZER into the rawtext/rcdata
                // state — it used to stay in Data, so `<style>` bodies were
                // parsed as markup (WPT tests16). `enter_rawtext` also records
                // the insertion mode to return to.
                self.enter_rawtext(&name);
                self.set_insertion_mode(InsertionMode::Text);
            }
            // KYVELIX-W89B: html spec "in head" — basefont/bgsound are void
            // elements like base/link/meta (they used to fall through to
            // "anything else", which re-opened the head and recursed
            // forever on `<basefont>` in "after head").
            "base" | "basefont" | "bgsound" | "link" | "meta" => {
                let element = self.create_element_with_attrs(&name, &mut attrs);
                self.insert_void_element(element);
            }
            _ => {
                self.pop_until("head");
                self.set_insertion_mode(InsertionMode::AfterHead);
                self.handle_start_tag(name, attrs, self_closing);
            }
        }
    }

    fn handle_in_body_start_tag(&mut self, name: IName, mut attrs: AttrList, _self_closing: bool) {
        // KYVELIX-W435A: hot inline/formatting fast paths. `span` is the
        // "any other start tag" rule (does not close p); a formatting tag
        // with an empty AFE list needs no prior-entry checks / Noah's Ark
        // scan / reconstruction.
        let namestr = name.as_str();
        if namestr == "span" {
            if !self.active_formatting.is_empty()
                && !self.active_formatting.last().map(|e| e.marker).unwrap_or(true)
            {
                self.reconstruct_active_formatting_elements();
            }
            let element = self.create_element_with_attrs("span", &mut attrs);
            self.insert_element(element);
            return;
        }
        if self.active_formatting.is_empty()
            && matches!(namestr, "a" | "b" | "big" | "code" | "em" | "font" | "i" | "s" | "small" | "strike" | "strong" | "tt" | "u")
        {
            let element = self.create_element_with_attrs(namestr, &mut attrs);
            self.insert_element(element);
            self.active_formatting.push(ActiveFormatEntry {
                element,
                marker: false,
                code: tag_code(namestr),
            });
            return;
        }
        // KYVELIX-W447A: formatting scope with only a marker (e.g. a fresh
        // table cell): no prior entry to close/reconstruct and no Noah's Ark
        // candidate before the marker.
        if namestr == "a"
            && self.active_formatting.last().map(|e| e.marker).unwrap_or(false)
        {
            let element = self.create_element_with_attrs("a", &mut attrs);
            self.insert_element(element);
            self.active_formatting.push(ActiveFormatEntry {
                element,
                marker: false,
                code: TAG_A,
            });
            return;
        }
        // KYVELIX-W89B: html spec "in body" — the frameset-ok flag is cleared
        // by the specific handlers below (html5lib semantics: a bare
        // `<div>`/`<span>`/`<meta>` does NOT clear it, only the tags whose
        // spec entry says "set the frameset-ok flag to 'not ok'").
        // KYVELIX-W89B: an open `p` is closed by these tags (html spec).
        if Self::closes_p(&name) {
            self.close_p_element();
        }
        match name.as_ref() {
            // KYVELIX-W89B: template contents go into the element's
            // DocumentFragment, not directly inside the element.
            "template" => self.handle_template_start_tag(&mut attrs),
            "frameset" => {
                // KYVELIX-W89B: html spec "in body" — a `<frameset>` replaces
                // the body only while the frameset-ok flag is still "ok" (no
                // body content yet); otherwise it is ignored.
                // KYVELIX-W89B: html5lib `InBodyPhase.startTagFrameset`
                // fragment case — "If the stack of open elements has only one
                // element in it, or if the second element on the stack is not
                // a body element, then this is a parse error; ignore the
                // token." The context element is NOT on the stack, so a
                // `<frameset>` in a `body`/`div`/… context is dropped (WPT
                // tests_innerHTML_1.dat cases 4/5).
                if self.frameset_ok && self.fragment_body_on_stack() {
                    // html spec "in body" `<frameset>` — "Remove the body
                    // element from its parent node, if it has one."
                    if let Some(body) = self.current_body_element() {
                        if let Some(parent) = self.doc.parent(body) {
                            let _ = self.doc.remove_child(parent, body);
                        }
                    }
                    // "Pop elements until a body element has been popped" —
                    // everything above the body goes too (a stray `<p>`, open
                    // foreign content, …), so the frameset lands at the html
                    // level (WPT tests19.dat cases 45/51/78/83).
                    while let Some(&last) = self.open_elements.last() {
                        let is_body = self.stack_tag_is(last, "body");
                        self.pop_element(last);
                        if is_body {
                            break;
                        }
                    }
                    let element = self.create_element_with_attrs("frameset", &mut attrs);
                    self.insert_element(element);
                    self.set_insertion_mode(InsertionMode::InFrameset);
                }
            }
            "html" => {
                // html spec "in body": a template on the stack of open
                // elements makes the token be ignored (WPT template.dat cases
                // 71-73 — the attributes must not be merged).
                if self.has_template_on_stack() {
                    return;
                }
                // KYVELIX-W89B: html5lib `startTagHtml`/`startTagBody` merge
                // the attributes WITHOUT overwriting an existing one (WPT
                // tests14.dat case 3, webkit01.dat case 16).
                for attr in attrs {
                    if let Some(html) = self.doc.document_element() {
                        let node = self.doc.arena.node_mut(html).unwrap();
                        if !node.has_attr(&attr.0) {
                            node.set_attr(&attr.0, &attr.1);
                        }
                    }
                }
            }
            "body" => {
                // html spec "in body": a template on the stack of open
                // elements makes the token be ignored (WPT template.dat case
                // 70 — the attributes must not be merged).
                if self.has_template_on_stack() {
                    return;
                }
                // KYVELIX-W89B: html spec "in body" `<body>` fragment case —
                // "If the stack of open elements has only one element in it,
                // or if the second element on the stack is not a body element,
                // then this is a parse error; ignore the token." The context
                // element is NOT on the stack, so `len == 1` is the "only the
                // synthetic root" case (WPT tests_innerHTML_1.dat case 1:
                // `<body><span>` in a `body` context yields just `<span>`).
                if self.fragment_context.is_some() && !self.fragment_body_on_stack() {
                    return;
                }
                if let Some(body) = self.current_body_element() {
                    // KYVELIX-W89B: merge without overwriting (webkit01.dat 16:
                    // `<body foo='bar'><body foo='baz' yo='mama'>` keeps foo=bar).
                    for attr in attrs {
                        let node = self.doc.arena.node_mut(body).unwrap();
                        if !node.has_attr(&attr.0) {
                            node.set_attr(&attr.0, &attr.1);
                        }
                    }
                } else {
                    let element = self.create_element_with_attrs("body", &mut attrs);
                    self.insert_element(element);
                    self.set_insertion_mode(InsertionMode::InBody);
                }
                // KYVELIX-W89B: html5lib `startTagBody` ALWAYS clears the
                // frameset-ok flag — including the branch that creates the
                // body element. Without it `<body><frameset>` grew a frameset
                // (WPT tests19.dat case 44).
                self.frameset_ok = false;
            }
            "p" => {
                self.close_p_element();
                let element = self.create_element_with_attrs("p", &mut attrs);
                self.insert_element(element);
            }
            // KYVELIX-W89B: the formatting elements go on the "list of active
            // formatting elements" (html spec), which the adoption agency
            // algorithm and "reconstruct the active formatting elements" use
            // to re-open misnested tags.
            "a" | "b" | "big" | "code" | "em" | "font" | "i" | "nobr" | "s" | "small"
            | "strike" | "strong" | "tt" | "u" => {
                // html5lib `startTagA`: an `<a>` while another `<a>` is still
                // on the list of active formatting elements runs the adoption
                // agency for `a` first and then drops the stale entry from
                // both the stack and the list.
                if name == "a" {
                    if let Some(prior) = self.element_in_afe("a") {
                        self.adoption_agency("a");
                        self.stack_retain(|&id| id != prior);
                        self.active_formatting.retain(|e| e.element != prior);
                    }
                }
                self.reconstruct_active_formatting_elements();
                // html5lib `startTagNobr`: a `<nobr>` while a `nobr` is in
                // scope runs the adoption agency for `nobr` first, then
                // reconstructs the list again.
                if name == "nobr" && self.has_in_scope("nobr") {
                    self.adoption_agency("nobr");
                    self.reconstruct_active_formatting_elements();
                }
                self.add_formatting_element(&name, &mut attrs);
                // KYVELIX-W89B: html5lib `startTagFormatting`/`startTagA`/
                // `startTagNobr` do NOT clear the frameset-ok flag (only the
                // handlers whose spec entry says so do).
            }
            // KYVELIX-W89B: html spec "in body" — object/marquee/applet push a
            // marker on the list of active formatting elements so formatting
            // does not leak out of them.
            "object" | "marquee" | "applet" => {
                // KYVELIX-W89B: html spec "in body" — these reconstruct the
                // active formatting elements first, then insert a marker on
                // the list so formatting does not leak out of them (WPT
                // tests1.dat case 25).
                self.reconstruct_active_formatting_elements();
                let element = self.create_element_with_attrs(&name, &mut attrs);
                self.insert_element(element);
                self.active_formatting.push(ActiveFormatEntry {
                    element,
                    marker: true,
                    code: 0,
                });
                self.frameset_ok = false;
            }
            // KYVELIX-W89B: html spec "in body" — a single U+000A LINE FEED
            // immediately after `<pre>`/`<listing>` is dropped. `<textarea>`
            // does NOT close an open `p` (html spec "in body").
            "pre" | "listing" => {
                self.close_p_element();
                let element = self.create_element_with_attrs(&name, &mut attrs);
                self.insert_element(element);
                self.skip_newline = true;
                self.frameset_ok = false;
            }
            "textarea" => {
                let element = self.create_element_with_attrs(&name, &mut attrs);
                self.insert_element(element);
                self.skip_newline = true;
                self.enter_rawtext(&name);
                self.set_insertion_mode(InsertionMode::Text);
                self.frameset_ok = false;
            }
            // KYVELIX-W89B: html spec "in body" — li/dd/dt first close an open
            // list item of the same kind (walking the stack in list-item
            // scope), then close an open `p`.
            "li" | "dd" | "dt" => {
                let stops: &[&str] = if name == "li" { &["li"] } else { &["dt", "dd"] };
                for i in (0..self.open_elements.len()).rev() {
                    let tag = self
                        .doc
                        .node(self.open_elements[i])
                        .and_then(|n| n.tag_name())
                        .unwrap_or("");
                    if stops.contains(&tag) {
                        let tag = intern_name(tag, KNOWN_TAGS);
                        self.handle_end_tag(tag);
                        break;
                    }
                    if special_element(tag) && !matches!(tag, "address" | "div" | "p") {
                        break;
                    }
                }
                self.close_p_element();
                let element = self.create_element_with_attrs(&name, &mut attrs);
                self.insert_element(element);
                self.frameset_ok = false;
            }
            // KYVELIX-W89B: html spec "in body" — a heading start tag closes an
            // open `p` and an already-open heading element.
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                self.close_p_element();
                if let Some(&last) = self.open_elements.last() {
                    let tag = self.doc.node(last).and_then(|n| n.tag_name()).unwrap_or("");
                    if matches!(tag, "h1" | "h2" | "h3" | "h4" | "h5" | "h6") {
                        self.pop_element(last);
                    }
                }
                let element = self.create_element_with_attrs(&name, &mut attrs);
                self.insert_element(element);
                // KYVELIX-W89B: html5lib `startTagHeading` does NOT clear the
                // frameset-ok flag.
            }
            // KYVELIX-W89B: html spec "in body" — `<hr>` closes an open `p`.
            "hr" => {
                self.close_p_element();
                if self.has_in_scope("select") {
                    // KYVELIX-W89B: html spec "in body" — an `<hr>` inside a
                    // `<select>` generates implied end tags (closing the open
                    // option/optgroup) and is inserted + popped immediately
                    // (WPT webkit02.dat cases 25-34).
                    self.generate_implied_end_tags(None);
                    let element = self.create_element_with_attrs("hr", &mut attrs);
                    self.insert_void_element(element);
                    self.frameset_ok = false;
                    return;
                }
                let element = self.create_element_with_attrs("hr", &mut attrs);
                self.insert_void_element(element);
                self.frameset_ok = false;
            }
            // KYVELIX-W89B: html spec "in body" — `<button>` closes an open
            // button (and everything inside it) instead of nesting.
            "button" => {
                if self.has_in_scope("button") {
                    self.handle_end_tag(IName::Borrowed("button"));
                    // html5lib `startTagButton` returns the token so the main
                    // loop reprocesses it in the (possibly new) insertion mode.
                    self.handle_start_tag(name, attrs, _self_closing);
                    return;
                }
                self.reconstruct_active_formatting_elements();
                let element = self.create_element_with_attrs("button", &mut attrs);
                self.insert_element(element);
                self.frameset_ok = false;
            }
            // KYVELIX-W89B: html spec "in body" — the form element pointer: a
            // second `<form>` while one is open is ignored.
            "form" => {
                // html spec "in body" `<form>` — "If the form element pointer
                // is not null, and the parser is not parsing template
                // contents, then this is a parse error; ignore the token."
                // …"Insert an HTML element for the token, and, if the parser is
                // not parsing template contents, set the form element pointer
                // to point to the element created."
                if self.form_pointer.is_some() && !self.parsing_template_contents() {
                    return;
                }
                self.close_p_element();
                let element = self.create_element_with_attrs("form", &mut attrs);
                self.insert_element(element);
                if !self.parsing_template_contents() {
                    self.form_pointer = Some(element);
                }
                // KYVELIX-W89B: html5lib `startTagForm` does NOT clear the
                // frameset-ok flag.
            }
            // KYVELIX-W89B: html spec "in body" — `<option>`/`<optgroup>`.
            // When a `<select>` is in scope the implied end tags close the open
            // option/optgroup; otherwise only a directly-enclosing option is
            // popped. The current WHATWG spec has no "in select" insertion
            // mode at all — select handling lives here (WPT tests10.dat
            // cases 3/4/16/17, tests18.dat 13/14).
            "option" => {
                if self.has_in_scope("select") {
                    self.generate_implied_end_tags(Some("optgroup"));
                } else if self.current_is("option") {
                    self.pop_element_last();
                }
                self.reconstruct_active_formatting_elements();
                let element = self.create_element_with_attrs("option", &mut attrs);
                self.insert_element(element);
            }
            "optgroup" => {
                if self.has_in_scope("select") {
                    self.generate_implied_end_tags(None);
                } else if self.current_is("option") {
                    self.pop_element_last();
                }
                self.reconstruct_active_formatting_elements();
                let element = self.create_element_with_attrs("optgroup", &mut attrs);
                self.insert_element(element);
            }
            // KYVELIX-W89B: html spec "in body" — `<select>`: a select already
            // in scope is closed (and the token dropped); otherwise the element
            // is inserted and the frameset-ok flag cleared. There is no
            // separate "in select" insertion mode in the current spec.
            "select" => {
                if self.has_in_scope("select") {
                    self.pop_until("select");
                    self.reset_insertion_mode();
                    return;
                }
                self.reconstruct_active_formatting_elements();
                let element = self.create_element_with_attrs("select", &mut attrs);
                self.insert_element(element);
                self.frameset_ok = false;
            }
            // KYVELIX-W89B: html spec "in body" ruby rules — an `<rt>`/`<rp>`
            // generates implied end tags first, so `<rt>` closes an open
            // `<rb>` (they are siblings inside `<ruby>`, not nested). The
            // spec excludes `rtc` from that generation, so `<rt>` nests inside
            // an open `<rtc>` (WPT ruby.dat cases 11/13).
            "rt" | "rp" => {
                if self.has_in_scope("ruby") {
                    self.generate_implied_end_tags(Some("rtc"));
                }
                let element = self.create_element_with_attrs(&name, &mut attrs);
                self.insert_element(element);
            }
            "rb" | "rtc" => {
                if self.has_in_scope("ruby") {
                    self.generate_implied_end_tags(None);
                }
                let element = self.create_element_with_attrs(&name, &mut attrs);
                self.insert_element(element);
            }
            // KYVELIX-W89B: html spec "in body" — a `<table>` switches the
            // insertion mode to "in table" (the implied tbody/tr/cell rules
            // live there); it used to stay in "in body", so `<table><tr>`
            // produced `<table><tr>` with no tbody.
            "table" => {
                // KYVELIX-W89B: html5lib `startTagTable` closes an open `p`
                // only when the document is NOT in quirks mode (WPT
                // quirks01 case 1).
                if !self.doc.quirks_mode {
                    self.close_p_element();
                }
                let element = self.create_element_with_attrs("table", &mut attrs);
                self.insert_element(element);
                self.set_insertion_mode(InsertionMode::InTable);
                self.frameset_ok = false;
            }
            // KYVELIX-W89B: html spec "in body" — these table start tags are
            // ignored outside a table (they only mean something in the table
            // insertion modes).
            "caption" | "colgroup" | "col" | "tbody" | "thead" | "tfoot" | "tr" | "td" | "th"
            | "frame" | "head" => {}
            "math" | "svg" => {
                self.reconstruct_active_formatting_elements();
                let element = self.create_element_with_attrs(&name, &mut attrs);
                self.insert_element(element);
                // KYVELIX-W89B: html5lib `startTagMath`/`startTagSvg` do NOT
                // clear the frameset-ok flag.
                if _self_closing {
                    self.pop_element(element);
                }
            }
            // KYVELIX-W89B: html spec "in body" — `<xmp>` closes an open `p`
            // and reconstructs the active formatting elements.
            "xmp" => {
                self.close_p_element();
                self.reconstruct_active_formatting_elements();
                let element = self.create_element_with_attrs("xmp", &mut attrs);
                self.insert_element(element);
                self.enter_rawtext("xmp");
                self.set_insertion_mode(InsertionMode::Text);
                self.frameset_ok = false;
            }
            "iframe" | "noembed" | "noframes" | "noscript" => {
                let element = self.create_element_with_attrs(&name, &mut attrs);
                self.insert_element(element);
                self.enter_rawtext(&name);
                self.set_insertion_mode(InsertionMode::Text);
                self.frameset_ok = false;
            }
            "plaintext" => {
                self.close_p_element();
                let element = self.create_element_with_attrs("plaintext", &mut attrs);
                self.insert_element(element);
                self.enter_rawtext("plaintext");
                // KYVELIX-W89B: html5lib `startTagPlaintext` switches the
                // TOKENIZER to the plaintext state but leaves the insertion
                // mode alone, so the characters that follow are processed "in
                // body" — which reconstructs the active formatting elements
                // (WPT tests19.dat case 105: `<p><a><plaintext>b` re-opens the
                // `<a>` inside the plaintext element).
                self.frameset_ok = false;
            }
            // KYVELIX-W89B: html spec "in body" — these block elements close an open
            // `p` (handled by `closes_p` above) and are then inserted WITHOUT
            // reconstructing the active formatting elements. html5lib's
            // `startTagOther` reconstructs, but the current spec does not:
            // `<p><b><div>` must put the `<div>` in the body and leave the
            // `<b>` for a later reconstruction (WPT tests1.dat case 25).
            // NOTE: `span` is deliberately absent — it is not in this list, so
            // it falls through to the "any other start tag" rule below, which
            // does reconstruct.
            "div" | "ul" | "ol" | "blockquote" | "section" | "article" | "aside" | "nav" | "header" | "footer" | "main" | "address" | "details" | "summary" | "menu" | "dir" | "center" | "dialog" | "figcaption" | "figure" | "fieldset" | "dl" | "hgroup" => {
                let element = self.create_element_with_attrs(&name, &mut attrs);
                self.insert_element(element);
            }
            "br" | "img" | "wbr" | "area" | "embed" | "keygen" => {
                // KYVELIX-W89B: html spec "in body" — these void elements
                // reconstruct the active formatting elements first.
                self.reconstruct_active_formatting_elements();
                let element = self.create_element_with_attrs(&name, &mut attrs);
                self.insert_void_element(element);
                self.frameset_ok = false;
            }
            "input" => {
                // KYVELIX-W89B: html spec "in body" `<input>` — "If the
                // parser's fragment context element is a select element
                // (fragment case): parse error; ignore the token; return."
                // (WPT tests_innerHTML_1.dat case 75, ctx=select.)
                if self.fragment_context_is("select") {
                    return;
                }
                // KYVELIX-W89B: html spec "in body" — an `<input>` inside a
                // `<select>` closes the select, reconstructs the active
                // formatting elements and is inserted + popped immediately.
                if self.has_in_scope("select") {
                    let hidden = attrs
                        .iter()
                        .any(|(k, v)| k == "type" && v.eq_ignore_ascii_case("hidden"));
                    self.pop_until("select");
                    self.reset_insertion_mode();
                    self.reconstruct_active_formatting_elements();
                    let element = self.create_element_with_attrs("input", &mut attrs);
                    self.insert_void_element(element);
                    if !hidden {
                        self.frameset_ok = false;
                    }
                    return;
                }
                // KYVELIX-W89B: html spec "in body" — `<input type=hidden>`
                // does NOT clear the frameset-ok flag (WPT
                // pending-spec-changes case 0), every other input does.
                let saved = self.frameset_ok;
                let hidden = attrs
                    .iter()
                    .any(|(k, v)| k == "type" && v.eq_ignore_ascii_case("hidden"));
                self.reconstruct_active_formatting_elements();
                let element = self.create_element_with_attrs("input", &mut attrs);
                self.insert_void_element(element);
                self.frameset_ok = false;
                if hidden {
                    self.frameset_ok = saved;
                }
            }
            "image" => {
                // KYVELIX-W89B: html spec "in body" — `<image>` is an alias
                // for `<img>` (and `<img>` clears the frameset-ok flag).
                self.reconstruct_active_formatting_elements();
                let element = self.create_element_with_attrs("img", &mut attrs);
                self.insert_void_element(element);
                self.frameset_ok = false;
            }
            "param" | "source" | "track" => {
                let element = self.create_element_with_attrs(&name, &mut attrs);
                self.insert_void_element(element);
            }
            // KYVELIX-W89B: `command` is NOT a void element (it was dropped from the
            // spec's void list when it became obsolete) — `<command>A` keeps
            // the text inside the element (WPT tests25.dat case 7).
            "meta" | "link" | "base" | "basefont" | "bgsound" => {
                let element = self.create_element_with_attrs(&name, &mut attrs);
                self.insert_void_element(element);
            }
            "script" | "style" | "title" => {
                let element = self.create_element_with_attrs(&name, &mut attrs);
                self.insert_element(element);
                // KYVELIX-W79A: save the mode to return to on close.
                // KYVELIX-W89B: switch the tokenizer into rawtext/rcdata.
                self.enter_rawtext(&name);
                self.set_insertion_mode(InsertionMode::Text);
            }
            _ => {
                // KYVELIX-W89B: html spec "in body" — any other start tag
                // reconstructs the active formatting elements first, so text
                // after an implied end tag keeps its formatting.
                self.reconstruct_active_formatting_elements();
                let element = self.create_element_with_attrs(&name, &mut attrs);
                self.insert_element(element);
            }
        }
    }

    /// KYVELIX-W89B: html spec "in body" end-tag rules. Extracted from
    /// `handle_end_tag` so the table insertion modes can run the same rules
    /// for their "table voodoo" fallthrough.
    fn handle_in_body_end_tag(&mut self, name: IName) {
        match name.as_ref() {
                    "body" => {
                        // html spec "in body" `</body>`: if there is a body
                        // element in scope, switch to "after body" (the stack
                        // is NOT unwound).
                        if self.has_in_scope("body") {
                            self.set_insertion_mode(InsertionMode::AfterBody);
                        }
                    }
                    "html" => {
                        // html spec "in body" `</html>`: process `</body>`
                        // first, then reprocess the token in "after body".
                        if self.has_in_scope("body") {
                            self.handle_end_tag(IName::Borrowed("body"));
                            self.set_insertion_mode(InsertionMode::AfterAfterBody);
                        }
                    }
                    "p" => self.end_tag_p(),
                    // KYVELIX-W89B: html spec "in body" — the formatting
                    // elements use the adoption agency algorithm.
                    "a" | "b" | "big" | "code" | "em" | "font" | "i" | "nobr" | "s" | "small"
                    | "strike" | "strong" | "tt" | "u" => {
                        // KYVELIX-W89B: html spec "in select" — a formatting
                        // end tag is ignored while the parser is in the "in
                        // select" insertion mode, so the adoption agency
                        // algorithm never re-inserts a clone INSIDE the
                        // <select> (WPT webkit02.dat case 48:
                        // `<font><select><option>a</option></font></select>`
                        // keeps the <font> outside the <select>).
                        if self.in_select_mode() {
                            return;
                        }
                        self.adoption_agency(&name);
                    }
                    // KYVELIX-W89B: html spec "in body" — closing an
                    // object/marquee/applet clears the list of active
                    // formatting elements up to the last marker.
                    "object" | "marquee" | "applet" => {
                        if self.has_in_scope(&name) {
                            self.generate_implied_end_tags(None);
                            self.pop_until(&name);
                            self.clear_active_formatting_elements();
                        }
                    }
                    // KYVELIX-W89B: html spec "in body" `</form>` — two branches, selected by
                    // "parsing template contents":
                    //
                    //  * NOT parsing template contents: the form element
                    //    pointer names the node, and it is REMOVED from the
                    //    stack (elements opened inside the form stay open) —
                    //    WPT tests6.dat case 1 (`<form><div></form><div>` keeps
                    //    the div open).
                    //  * parsing template contents: there is no form pointer, so
                    //    the token pops through until a form element has been
                    //    popped — WPT template.dat case 123
                    //    (`<form>D<div>E</form>F` closes the div too).
                    "form" => {
                        if self.parsing_template_contents() {
                            if !self.has_in_scope("form") {
                                return;
                            }
                            self.generate_implied_end_tags(None);
                            self.pop_until("form");
                        } else {
                            let node = self.form_pointer.take();
                            match node {
                                Some(node) if self.has_in_scope_node(node) => {
                                    self.generate_implied_end_tags(None);
                                    self.stack_retain(|&id| id != node);
                                }
                                _ => {}
                            }
                        }
                    }
                    // KYVELIX-W89B: html spec "in body" `</li>`/`</dd>`/`</dt>`
                    // — list-item scope (li also stops at ol/ul).
                    "li" => {
                        if self.has_in_list_scope("li") {
                            self.generate_implied_end_tags(Some("li"));
                            self.pop_until("li");
                        }
                    }
                    "dd" | "dt" => {
                        if self.has_in_scope(&name) {
                            self.generate_implied_end_tags(Some(&name));
                            self.pop_until(&name);
                        }
                    }
                    // KYVELIX-W89B: html spec "in body" `</h1>`-`</h6>` — any
                    // open heading closes. html5lib `endTagHeading` pops ONE
                    // element and then keeps popping until a HEADING (any of
                    // h1-h6) has been popped — it does NOT pop all the way to
                    // the matching tag name (WPT tests19.dat case 21:
                    // `<h1><div><h3><span></h1>foo` leaves `foo` in the div).
                    "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                        let open = ["h1", "h2", "h3", "h4", "h5", "h6"]
                            .iter()
                            .any(|h| self.has_in_scope(h));
                        if open {
                            self.generate_implied_end_tags(None);
                            self.pop_until_heading();
                        }
                    }
                    // KYVELIX-W89B: html spec "in body" `</br>` is treated as
                    // `<br>`.
                    "br" => {
                        self.reconstruct_active_formatting_elements();
                        let element = self.create_element_with_attrs("br", &mut []);
                        self.insert_void_element(element);
                    }
                    // KYVELIX-W89B: html spec "in body" `</table>` — generate implied end
                    // tags, pop until a table element has been popped, then
                    // clear the list of active formatting elements up to the
                    // last marker (WPT tests1.dat cases 20/30/101: a
                    // formatting element opened inside a cell must not be
                    // reconstructed once the table is closed).
                    "table" => {
                        if self.has_in_table_scope("table") {
                            self.generate_implied_end_tags(None);
                            self.pop_until_html("table");
                            self.clear_active_formatting_elements();
                        }
                    }
                    // KYVELIX-W89B: html spec "in body" — the block elements
                    // generate implied end tags before popping.
                    "address" | "article" | "aside" | "blockquote" | "button" | "center"
                    | "details" | "dialog" | "dir" | "div" | "dl" | "fieldset" | "figcaption"
                    | "figure" | "footer" | "header" | "hgroup" | "listing" | "main" | "menu"
                    | "nav" | "ol" | "pre" | "search" | "section" | "select" | "summary" | "ul" => {
                        if self.has_in_scope(&name) {
                            self.generate_implied_end_tags(None);
                            self.pop_until(&name);
                        }
                    }
                    _ => {
                        // html spec "in body" — "any other end tag": walk the
                        // stack for a matching element and pop up to and
                        // including it; stop at a special element.
                        self.end_tag_other(&name);
                    }
        }
    }

    fn handle_end_tag(&mut self, name: IName) {
        // KYVELIX-W447A: well-formed table-content end-tag fast paths.
        if self.foreign_open == 0
            && self.fragment_context.is_none()
            && !self.reprocess_in_html_content
        {
            match self.mode {
                InsertionMode::InCell => match name.as_ref() {
                    "td" | "th" => {
                        let cell_code = if matches!(name.as_ref(), "td") { TAG_TD } else { TAG_TH };
                        if self.top_is_html_code(cell_code) {
                            self.stack_pop();
                            if self.active_formatting.last().map(|e| e.marker).unwrap_or(false) {
                                self.active_formatting.pop();
                            } else {
                                self.clear_active_formatting_elements();
                            }
                            self.set_insertion_mode(InsertionMode::InRow);
                            return;
                        }
                    }
                    "span" => {
                        if self.top_is_html_code(TAG_SPAN) {
                            self.stack_pop();
                            return;
                        }
                    }
                    "a" => {
                        if self.top_is_html_code(TAG_A)
                            && self
                                .active_formatting
                                .last()
                                .map(|e| {
                                    !e.marker
                                        && e.code == TAG_A
                                        && Some(e.element) == self.open_elements.last().copied()
                                })
                                .unwrap_or(false)
                        {
                            self.stack_pop();
                            self.active_formatting.pop();
                            return;
                        }
                    }
                    _ => {}
                },
                InsertionMode::InRow => {
                    if name.as_ref() == "tr" && self.top_is_html_code(TAG_TR) {
                        self.stack_pop();
                        self.set_insertion_mode(InsertionMode::InTableBody);
                        return;
                    }
                }
                _ => {}
            }
        }
        let current_mode = self.current_insertion_mode();
        if self.trace {
            eprintln!("END   {:?} mode={:?} stack={:?}", name, current_mode, self.open_elements.iter().map(|&id| self.stack_tag_ref(id)).collect::<Vec<_>>());
        }
        // KYVELIX-W89B: `</template>` is handled in every insertion mode
        // (html spec "in template" rules) — it pops the template element and
        // restores the saved insertion mode.
        if name == "template" {
            self.handle_template_end_tag();
            return;
        }
        // KYVELIX-W89B: html spec "in template" — any other end tag is
        // ignored (a `</div>` inside a template must not close the
        // template: WPT template.dat case 6).
        if current_mode == InsertionMode::InTemplate {
            return;
        }
        // KYVELIX-W89B: html spec "any other end tag" in foreign content —
        // walk the stack of open elements for a matching name and pop up to
        // and including it; the walk stops at the first HTML-namespace
        // element, where the token is reprocessed with the rules of the
        // current insertion mode (html spec "in foreign content").
        if (self.foreign_open != 0 || self.fragment_context.is_some() || self.reprocess_in_html_content)
            && self.foreign_routing(&name, true)
        {
            if matches!(name.as_ref(), "br" | "p") {
                // html spec "in foreign content" — `</br>`/`</p>` pop the
                // foreign elements until the current node is an HTML-namespace
                // element or an integration point, then reprocess the token
                // with the HTML rules (WPT tests26.dat cases 16-19).
                self.foreign_breakout_pop();
                self.reprocess_in_html_content = true;
                self.handle_end_tag(name);
                return;
            }
            let mut idx = self.open_elements.len();
            loop {
                if idx == 0 {
                    // Ran off the top of the stack without a match: the
                    // topmost element is the `html` element, which is
                    // HTML-namespace, so the token is reprocessed below.
                    break;
                }
                idx -= 1;
                let id = self.open_elements[idx];
                // SVG tag names keep their camelCase spelling (foreignObject),
                // so the comparison must be ASCII case-insensitive (WPT
                // tests10.dat cases 52/53).
                if self.stack_tag_is_ci(id, name.as_str()) {
                    while self.open_elements.len() > idx {
                        let last = self.open_elements[self.open_elements.len() - 1];
                        self.pop_element(last);
                    }
                    return;
                }
                if idx == 0 {
                    // html spec "in foreign content" — the walk stops at the
                    // topmost element of the stack (the fragment-case guard).
                    return;
                }
                // html spec order: the name of the *previous* node is checked
                // only after its namespace, so an HTML element below a run of
                // foreign ones never matches here — the token is reprocessed
                // with the HTML rules instead (WPT tests10.dat case 14).
                let ns = self
                    .doc
                    .node(self.open_elements[idx - 1])
                    .and_then(|n| n.data.as_element())
                    .and_then(|e| e.namespace.as_deref());
                if ns.is_none() || ns == Some(NS_HTML) {
                    break;
                }
            }
        }
        match current_mode {
            // KYVELIX-W89B: html spec "initial" end tags — `</head>` is
            // ignored; everything else switches to "before html" and is
            // reprocessed there. Without this a document made of end tags
            // only (`</strong></b>…</body></br></p>`) never left "initial",
            // so the body stayed empty (WPT tests1.dat case 109).
            InsertionMode::Initial => {
                if name != "head" {
                    self.set_insertion_mode(InsertionMode::BeforeHtml);
                    self.handle_end_tag(name);
                }
            }
            InsertionMode::InBody => {
                self.handle_in_body_end_tag(name);
            }
            // KYVELIX-W79A: Text mode ends at the matching end tag — pop
            // the rawtext element and restore the saved insertion mode
            // (previously Text never reset, swallowing the rest of the doc).
            InsertionMode::Text => {
                if let Some(&last) = self.open_elements.last() {
                    let tag = self.doc.node(last).and_then(|n| n.tag_name()).unwrap_or("");
                    if name.as_str() == tag {
                        self.pop_element(last);
                        self.rawtext_tag.clear();
                        if let Some(m) = self.text_return_mode.take() {
                            self.set_insertion_mode(m);
                        } else {
                            self.set_insertion_mode(InsertionMode::InBody);
                        }
                        return;
                    }
                }
                // A non-matching end tag inside rawtext is a parse error and
                // is ignored (the run continues).
            }
            InsertionMode::InHead => {
                // KYVELIX-W89B: `</head>` pops the head and moves to AfterHead
                // (it used to be ignored, so the head stayed the current node
                // and later comments/body content landed inside it).
                match name.as_ref() {
                    "head" => {
                        self.pop_until("head");
                        self.set_insertion_mode(InsertionMode::AfterHead);
                    }
                    // KYVELIX-W89B: html5lib `InHeadPhase.endTagHtmlBodyBr`
                    // runs `anythingElse()` (pop the head, switch to "after
                    // head") and RETURNS the token, so it is reprocessed in
                    // "after head" — which inserts the body and switches to
                    // "in body" (WPT tests15.dat cases 2-5: content after
                    // `</html>`/`</body>` must land in the body, not the head).
                    "body" | "html" | "br" => {
                        self.pop_until("head");
                        self.set_insertion_mode(InsertionMode::AfterHead);
                        self.handle_end_tag(name);
                    }
                    _ => {}
                }
            }
            // KYVELIX-W89B: html spec "before html" — only head/body/html/br
            // end tags imply the html element; everything else is ignored
            // (html5lib `BeforeHtmlPhase.processEndTag`).
            InsertionMode::BeforeHtml => {
                if matches!(name.as_ref(), "head" | "body" | "html" | "br") {
                    self.insert_html_element();
                    self.handle_end_tag(name);
                }
            }
            // KYVELIX-W89B: html spec "before head" — head/body/html/br end
            // tags imply the head element and are reprocessed; everything else
            // is ignored (html5lib `BeforeHeadPhase.endTagImplyHead`).
            InsertionMode::BeforeHead => {
                if matches!(name.as_ref(), "head" | "body" | "html" | "br") {
                    self.insert_head_element();
                    self.handle_end_tag(name);
                }
            }
            // KYVELIX-W89B: html spec "after head" — body/html/br end tags
            // insert the body, switch to "in body" and are reprocessed;
            // everything else is ignored (html5lib `AfterHeadPhase`).
            InsertionMode::AfterHead => {
                if matches!(name.as_ref(), "body" | "html" | "br") {
                    self.insert_body_element();
                    self.set_insertion_mode(InsertionMode::InBody);
                    // html5lib `anythingElse` also restores the frameset-ok
                    // flag to "ok".
                    self.frameset_ok = true;
                    self.handle_end_tag(name);
                }
            }
            // KYVELIX-W89B: html spec "after body" — `</html>` moves to "after
            // after body"; every other end tag switches back to "in body" and
            // is reprocessed (html5lib `AfterBodyPhase`).
            InsertionMode::AfterBody => {
                if name == "html" {
                    self.set_insertion_mode(InsertionMode::AfterAfterBody);
                } else {
                    self.set_insertion_mode(InsertionMode::InBody);
                    self.handle_end_tag(name);
                }
            }
            // KYVELIX-W89B: html spec "after after body" — every end tag
            // switches back to "in body" and is reprocessed (html5lib
            // `AfterAfterBodyPhase.processEndTag`).
            InsertionMode::AfterAfterBody => {
                self.set_insertion_mode(InsertionMode::InBody);
                self.handle_end_tag(name);
            }
            // KYVELIX-W89B: html spec "after after frameset" — every end tag is
            // a parse error and is IGNORED (html5lib
            // `AfterAfterFramesetPhase.processEndTag`).
            InsertionMode::AfterAfterFrameset => {}
            // KYVELIX-W89B: html spec "in frameset" `</frameset>` — pop the
            // frameset; when the new current node is not itself a frameset the
            // insertion mode becomes "after frameset" (WPT tests18 case 30:
            // `<frameset></frameset><noframes>abc`).
            // html5lib `InFramesetPhase.endTagFrameset` guards the mode switch
            // with `not self.parser.innerHTML`: in the fragment case the
            // frameset context element is NOT on the stack of open elements, so
            // the synthetic root is the current node, nothing is popped and the
            // mode stays "in frameset" — which is what lets a later `<frame>`
            // land in the context element (WPT tests_innerHTML_1.dat case 79,
            // tests6.dat case 29: ctx=frameset `</frameset><frame>`).
            InsertionMode::InFrameset => match name.as_ref() {
                "frameset" => {
                    // html5lib `endTagFrameset`: when the current node is the
                    // synthetic `html` root (the fragment case with nothing but
                    // the root on the stack) the token is a parse error and
                    // nothing is popped.
                    let top_is_root =
                        self.fragment_context.is_some() && self.open_elements.len() == 1;
                    if !top_is_root {
                        self.pop_until("frameset");
                    }
                    // The mode switch is guarded by `not innerHTML`: a fragment
                    // stays "in frameset", which is what lets a later `<frame>`
                    // land in the context element (WPT tests_innerHTML_1.dat
                    // case 79, tests6.dat case 29: ctx=frameset
                    // `</frameset><frame>`).
                    if self.fragment_context.is_none() {
                        let current = self
                            .open_elements
                            .last()
                            .copied()
                            .and_then(|id| self.doc.node(id).and_then(|n| n.tag_name()))
                            .unwrap_or("")
                            .to_string();
                        if current != "frameset" {
                            self.set_insertion_mode(InsertionMode::AfterFrameset);
                        }
                    }
                }
                _ => {}
            },
            // KYVELIX-W89B: html spec "after frameset" `</html>` → "after
            // after frameset"; every other end tag is ignored.
            InsertionMode::AfterFrameset => {
                if name == "html" {
                    self.set_insertion_mode(InsertionMode::AfterAfterFrameset);
                }
            }
            InsertionMode::InTable => {
                match name.as_ref() {
                    "table" => {
                        // html spec "in table" `</table>`: generate implied end
                        // tags, pop to the table, pop it and reset the mode.
                        if self.has_in_table_scope("table") {
                            self.generate_implied_end_tags(None);
                            self.pop_until("table");
                            self.reset_insertion_mode();
                        }
                    }
                    // html spec "in table" — these end tags are ignored.
                    "body" | "caption" | "col" | "colgroup" | "html" | "tbody" | "td"
                    | "tfoot" | "th" | "thead" | "tr" => {}
                    // KYVELIX-W89B: html spec "in table" — any other end tag
                    // is processed "in body" (the table voodoo that lets
                    // `</p>`/`</div>` close elements opened inside a cell).
                    _ => {
                        let saved = self.foster_parenting;
                        self.foster_parenting = true;
                        self.handle_in_body_end_tag(name);
                        self.foster_parenting = saved;
                    }
                }
            }
            // KYVELIX-W89B: html spec "in table body" end tags.
            InsertionMode::InTableBody => {
                match name.as_ref() {
                    "tbody" | "thead" | "tfoot" => {
                        if self.has_in_table_scope(&name) {
                            self.clear_stack_to_table_body_context();
                            self.pop_element_last();
                            self.set_insertion_mode(InsertionMode::InTable);
                        }
                    }
                    "table" => {
                        if self.has_in_table_scope("tbody")
                            || self.has_in_table_scope("thead")
                            || self.has_in_table_scope("tfoot")
                        {
                            self.clear_stack_to_table_body_context();
                            let current = self
                                .open_elements
                                .last()
                                .copied()
                                .and_then(|id| self.doc.node(id).and_then(|n| n.tag_name()))
                                .map(|t| intern_name(t, KNOWN_TAGS))
                                .unwrap_or(IName::Borrowed(""));
                            self.handle_end_tag(current);
                            self.handle_end_tag(name);
                        }
                    }
                    "body" | "caption" | "col" | "colgroup" | "html" | "td" | "th" | "tr" => {}
                    _ => {
                        // KYVELIX-W152A: html spec "in table body" — anything
                        // else is processed with the "in table" rules; the mode
                        // is only kept when those rules left it alone (the
                        // epoch check), exactly like html5lib's
                        // `InTableBodyPhase.endTagOther`.
                        let saved = self.mode;
                        self.dispatch_in_table(saved, |me| me.handle_end_tag(name));
                    }
                }
            }
            // KYVELIX-W89B: html spec "in row" end tags.
            InsertionMode::InRow => {
                match name.as_ref() {
                    "tr" => {
                        // KYVELIX-W447A: well-formed row close — the current
                        // node is the HTML <tr> itself.
                        if self.top_is_html_code(TAG_TR) {
                            self.stack_pop();
                            self.set_insertion_mode(InsertionMode::InTableBody);
                            return;
                        }
                        if self.has_in_table_scope("tr") {
                            self.clear_stack_to_table_row_context();
                            self.pop_element_last();
                            self.set_insertion_mode(InsertionMode::InTableBody);
                        }
                    }
                    "table" => {
                        if self.has_in_table_scope("tr") {
                            self.handle_end_tag(IName::Borrowed("tr"));
                            self.handle_end_tag(name);
                        }
                    }
                    "tbody" | "tfoot" | "thead" => {
                        if self.has_in_table_scope(&name) {
                            self.handle_end_tag(IName::Borrowed("tr"));
                            self.handle_end_tag(name);
                        }
                    }
                    "body" | "caption" | "col" | "colgroup" | "html" | "td" | "th" => {}
                    _ => {
                        // KYVELIX-W152A: html spec "in row" — anything else is
                        // processed with the "in table" rules; the mode is only
                        // kept when those rules left it alone (the epoch
                        // check), exactly like html5lib's
                        // `InRowPhase.endTagOther`.
                        let saved = self.mode;
                        self.dispatch_in_table(saved, |me| me.handle_end_tag(name));
                    }
                }
            }
            // KYVELIX-W89B: html spec "in cell" end tags.
            InsertionMode::InCell => {
                match name.as_ref() {
                    "td" | "th" => {
                        // KYVELIX-W447A: well-formed cell close — the current
                        // node is the matching HTML cell, so the scope query,
                        // implied-end-tag scan and pop walk are all no-ops
                        // except popping the cell and clearing its AFE marker.
                        let cell_code = if matches!(name.as_ref(), "td") { TAG_TD } else { TAG_TH };
                        if self.top_is_html_code(cell_code) {
                            self.stack_pop();
                            if self.active_formatting.last().map(|e| e.marker).unwrap_or(false) {
                                self.active_formatting.pop();
                            } else {
                                self.clear_active_formatting_elements();
                            }
                            self.set_insertion_mode(InsertionMode::InRow);
                            return;
                        }
                        if self.has_in_table_scope(&name) {
                            self.generate_implied_end_tags(Some(&name));
                            // html spec: pop until an *HTML* element with the
                            // same tag name has been popped — a foreign element
                            // sharing the name (an SVG `td`) does not stop the
                            // walk (WPT namespace-sensitivity.dat case 0).
                            self.pop_until_html(&name);
                            self.clear_active_formatting_elements();
                            self.set_insertion_mode(InsertionMode::InRow);
                        }
                    }
                    "table" | "tbody" | "tfoot" | "thead" | "tr" => {
                        if self.has_in_table_scope(&name) {
                            // html spec "close the cell" — the cell is popped
                            // AND the list of active formatting elements is
                            // cleared up to the last marker, so a formatting
                            // element opened inside the cell is not
                            // reconstructed after the table closes (WPT
                            // tests1.dat cases 20/30/101).
                            self.pop_until_cell();
                            self.clear_active_formatting_elements();
                            self.set_insertion_mode(InsertionMode::InRow);
                            self.handle_end_tag(name);
                        }
                    }
                    "body" | "caption" | "col" | "colgroup" | "html" => {}
                    "span" => {
                        if self.top_is_html_code(TAG_SPAN) {
                            self.stack_pop();
                            return;
                        }
                        self.handle_in_body_end_tag(name);
                    }
                    "a" => {
                        if self.top_is_html_code(TAG_A)
                            && self
                                .active_formatting
                                .last()
                                .map(|e| !e.marker && e.code == TAG_A && Some(e.element) == self.open_elements.last().copied())
                                .unwrap_or(false)
                        {
                            self.stack_pop();
                            self.active_formatting.pop();
                            return;
                        }
                        self.handle_in_body_end_tag(name);
                    }
                    _ => self.handle_in_body_end_tag(name),
                }
            }
            // KYVELIX-W89B: html spec "in caption" end tags.
            InsertionMode::InCaption => {
                match name.as_ref() {
                    "caption" => {
                        if self.has_in_table_scope("caption") {
                            self.generate_implied_end_tags(None);
                            self.pop_until("caption");
                            self.clear_active_formatting_elements();
                            self.set_insertion_mode(InsertionMode::InTable);
                        }
                    }
                    "table" => {
                        if self.has_in_table_scope("caption") {
                            self.handle_end_tag(IName::Borrowed("caption"));
                            self.handle_end_tag(name);
                        }
                    }
                    "body" | "col" | "colgroup" | "html" | "tbody" | "td" | "tfoot" | "th"
                    | "thead" | "tr" => {}
                    _ => self.handle_in_body_end_tag(name),
                }
            }
            // KYVELIX-W89B: html spec "in column group" end tags.
            InsertionMode::InColumnGroup => {
                match name.as_ref() {
                    "colgroup" => {
                        if !self.current_is("html") {
                            self.pop_until("colgroup");
                            self.set_insertion_mode(InsertionMode::InTable);
                        }
                    }
                    "col" => {}
                    _ => {
                        if !self.current_is("html") {
                            self.pop_until("colgroup");
                            self.set_insertion_mode(InsertionMode::InTable);
                            self.handle_end_tag(name);
                        }
                    }
                }
            }
            _ => {}
        }
    }

    /// KYVELIX-W400A: bulk character-data insertion. Modes whose per-char
    /// handling is stateless across the run (the common in-body/text/foreign
    /// paths) append the whole run in one step; modes with per-character state
    /// transitions (table/foster/initial reprocessing) keep the char loop.
    /// NUL-containing runs also fall back so U+FFFD/ignore semantics are
    /// bit-for-bit preserved.
    fn handle_text(&mut self, s: InlineStr) {
        if s.is_empty() {
            return;
        }
        profile_stage(self.profiling, PROFILE_STAGE_TREE_TEXT);
        let mode = self.current_insertion_mode();
        if matches!(
            mode,
            InsertionMode::InCell | InsertionMode::InCaption | InsertionMode::InBody
                | InsertionMode::InTemplate
        ) && self.foreign_open == 0
            && self.fragment_context.is_none()
        {
            let (has_nul, has_non_ws) = scan_text_flags(s.as_bytes());
            if !has_nul {
                if !self.active_formatting.is_empty()
                    && !self.active_formatting.last().map(|e| e.marker).unwrap_or(true)
                {
                    self.reconstruct_active_formatting_elements();
                }
                if has_non_ws {
                    self.frameset_ok = false;
                }
                if let Some(&last) = self.open_elements.last() {
                    self.append_text(last, s);
                }
                return;
            }
        }
        let (has_nul, has_non_ws) = scan_text_flags(s.as_bytes());
        if has_nul {
            for c in s.chars() {
                self.handle_char(c);
            }
            return;
        }
        if self.foreign_chars() {
            if has_non_ws {
                self.frameset_ok = false;
            }
            if let Some(&last) = self.open_elements.last() {
                let parent = self.insertion_parent(last);
                self.append_text(parent, s);
            }
            return;
        }
        match self.current_insertion_mode() {
            InsertionMode::Text => {
                if let Some(&last) = self.open_elements.last() {
                    self.append_text(last, s);
                }
            }
            InsertionMode::InCell | InsertionMode::InCaption | InsertionMode::InBody
            | InsertionMode::InTemplate => {
                if !self.active_formatting.is_empty()
                    && !self.active_formatting.last().map(|e| e.marker).unwrap_or(true)
                {
                    self.reconstruct_active_formatting_elements();
                }
                if has_non_ws {
                    self.frameset_ok = false;
                }
                if let Some(&last) = self.open_elements.last() {
                    self.append_text(last, s);
                }
            }
            _ => {
                for c in s.chars() {
                    self.handle_char(c);
                }
            }
        }
    }

    /// Append a whole run to `parent`, coalescing into the last text child
    /// when present or moving the owned buffer into a new text node.
    fn append_text(&mut self, parent: NodeId, s: InlineStr) {
        let parent = if self.fragment_context.is_some() {
            self.insertion_parent(parent)
        } else {
            parent
        };
        let children = self.doc.children(parent);
        if let Some(ch) = children {
            if let Some(&lc) = ch.last() {
                let is_text = self.doc.node(lc).map(|n| n.is_text()).unwrap_or(false);
                if is_text {
                    if let Some(node) = self.doc.arena.node_mut(lc) {
                        if let Some(text) = node.data.as_text_mut() {
                            text.push_str(&s);
                            return;
                        }
                    }
                }
            }
        }
        let text_node = self.doc.create_text_inline_parse(s);
        if self.profiling {
            self.append_child(parent, text_node);
        } else {
            self.doc.append_child_fresh_text(parent, text_node);
        }
    }

    fn handle_char(&mut self, c: char) {
        let current_mode = self.current_insertion_mode();
        // KYVELIX-W89B: html5lib emits a lone U+0000 character token; "in
        // body"/"in select"/"in table text" ignore it, while RCDATA/RAWTEXT/
        // PLAINTEXT (the tokenizer states) and foreign content turn it into
        // U+FFFD (WPT plain-text-unsafe.dat).
        if c == '\0' {
            if current_mode == InsertionMode::Text || self.foreign_chars() {
                if let Some(&last) = self.open_elements.last() {
                    let parent = self.insertion_parent(last);
                    self.append_char(parent, '\u{FFFD}');
                }
            }
            return;
        }
        // KYVELIX-W89B: html spec "the rules for parsing tokens in foreign
        // content" — characters at a foreign (non-integration-point) node are
        // inserted without reconstructing the active formatting elements.
        if self.foreign_chars() {
            if !is_html_whitespace(c) {
                self.frameset_ok = false;
            }
            if let Some(&last) = self.open_elements.last() {
                // The synthetic `html` root is redirected to the fragment's
                // context element (WPT foreign-fragment.dat cases 4-17: the
                // text after an ignored `</path>` lands in the context
                // element).
                let parent = self.insertion_parent(last);
                self.append_char(parent, c);
            }
            return;
        }
        match current_mode {
            InsertionMode::Text => {
                // RCDATA/RAWTEXT text is inserted verbatim (no AFE
                // reconstruction, no frameset-ok handling).
                if let Some(&last) = self.open_elements.last() {
                    self.append_char(last, c);
                }
            }
            // KYVELIX-W89B: html spec "in table"/"in table body"/"in row" —
            // whitespace stays inside the table, everything else is
            // foster-parented before it.
            InsertionMode::InTable | InsertionMode::InTableBody | InsertionMode::InRow => {
                if !is_html_whitespace(c) {
                    self.foster_parenting = true;
                    self.append_char_current(c);
                    self.foster_parenting = false;
                    return;
                }
                if let Some(&last) = self.open_elements.last() {
                    self.append_char(last, c);
                }
            }
            // KYVELIX-W89B: html spec "in cell"/"in caption" — characters are
            // processed with the "in body" rules (no foster parenting).
            InsertionMode::InCell | InsertionMode::InCaption | InsertionMode::InBody
            | InsertionMode::InTemplate => {
                // KYVELIX-W89B: html spec "in body" — character tokens
                // reconstruct the active formatting elements first, and any
                // non-whitespace character clears the frameset-ok flag.
                self.reconstruct_active_formatting_elements();
                if !is_html_whitespace(c) {
                    self.frameset_ok = false;
                }
                if let Some(&last) = self.open_elements.last() {
                    self.append_char(last, c);
                }
            }
            // KYVELIX-W89B: html spec "in column group" — a character closes
            // the colgroup and is reprocessed "in table".
            InsertionMode::InColumnGroup => {
                if is_html_whitespace(c) {
                    if let Some(&last) = self.open_elements.last() {
                        self.append_char(last, c);
                    }
                    return;
                }
                // html spec "in column group" — a non-whitespace character
                // closes the colgroup and is reprocessed "in table" (which
                // foster-parents it); if the current node is not a colgroup
                // element the token is ignored instead (WPT template.dat case
                // 82: `<template><col>Hello` drops the text).
                if self.current_is("colgroup") {
                    self.pop_until("colgroup");
                    self.set_insertion_mode(InsertionMode::InTable);
                    self.handle_char(c);
                }
            }
            // KYVELIX-W89B: html spec "in frameset" — whitespace characters
            // are inserted into the current node (the frameset element) and
            // everything else is ignored (WPT tests2.dat case 6
            // `<!DOCTYPE html><frameset> te st` → frameset > "  ").
            InsertionMode::InFrameset => {
                if is_html_whitespace(c) {
                    if let Some(&last) = self.open_elements.last() {
                        self.append_char(last, c);
                    }
                }
            }
            // KYVELIX-W89B: html spec "after frameset" — a whitespace-only
            // run is inserted into the current node (the tokenizer emits it as
            // a separate "space characters" token, which the base phase
            // inserts); anything else is dropped (WPT tests6.dat).
            InsertionMode::AfterFrameset => {
                if is_html_whitespace(c) {
                    if let Some(&last) = self.open_elements.last() {
                        self.append_char(last, c);
                    }
                }
            }
            // KYVELIX-W89B: html spec "after after frameset" — whitespace is
            // inserted into the <html> element and everything else is ignored
            // (WPT tests19.dat case 40: `…</frameset></html>abc` drops "abc";
            // the mode never falls back to "in body").
            InsertionMode::AfterAfterFrameset => {
                if is_html_whitespace(c) {
                    if let Some(&last) = self.open_elements.last() {
                        self.append_char(last, c);
                    }
                }
            }
            // KYVELIX-W89B: html spec "after body"/"after after body" — a
            // NON-whitespace character switches back to "in body" and is
            // reprocessed; whitespace is inserted with the "in body" rules
            // but the insertion mode is left alone, so a comment that follows
            // still lands in <html>/the Document (WPT webkit01.dat cases
            // 26/27: `<body></body>\n   <!-- Hi there -->` → comment in
            // <html>).
            InsertionMode::AfterBody | InsertionMode::AfterAfterBody => {
                if is_html_whitespace(c) {
                    if let Some(&last) = self.open_elements.last() {
                        self.append_char(last, c);
                    }
                    return;
                }
                self.set_insertion_mode(InsertionMode::InBody);
                self.handle_char(c);
            }
            // KYVELIX-W89B: character tokens before the body element advance
            // the insertion mode and are reprocessed (html spec: Initial →
            // BeforeHtml, BeforeHtml → create html, BeforeHead → create head,
            // AfterHead → create body). Whitespace is ignored in the first
            // three; previously ALL of these characters were dropped, so
            // `Test` parsed to an empty body.
            InsertionMode::Initial => {
                if is_html_whitespace(c) {
                    return;
                }
                self.set_insertion_mode(InsertionMode::BeforeHtml);
                self.handle_char(c);
            }
            InsertionMode::BeforeHtml => {
                if is_html_whitespace(c) {
                    return;
                }
                self.insert_html_element();
                self.handle_char(c);
            }
            InsertionMode::BeforeHead => {
                if is_html_whitespace(c) {
                    return;
                }
                self.insert_head_element();
                self.handle_char(c);
            }
            InsertionMode::InHead => {
                if is_html_whitespace(c) {
                    if let Some(&last) = self.open_elements.last() {
                        self.append_char(last, c);
                    }
                    return;
                }
                self.pop_until("head");
                self.set_insertion_mode(InsertionMode::AfterHead);
                self.handle_char(c);
            }
            InsertionMode::AfterHead => {
                if is_html_whitespace(c) {
                    if let Some(&last) = self.open_elements.last() {
                        self.append_char(last, c);
                    }
                    return;
                }
                self.insert_body_element();
                self.handle_char(c);
            }
            _ => {}
        }
    }

    /// Insert one character per HTML5 rules: coalesce into the last child
    /// when it is a text node, otherwise create a new text node.
    fn append_char(&mut self, parent: NodeId, c: char) {
        // KYVELIX-W89B: in the fragment case the synthetic `html` root is
        // never a real insertion target — the insertion target redirection
        // map sends it to the context element (WPT foreign-fragment.dat
        // cases 13-17: the text after an ignored `</mtext>` lands in the
        // context element).
        let parent = self.insertion_parent(parent);
        let last_child = self.doc.children(parent).and_then(|ch| ch.last().copied());
        if let Some(lc) = last_child {
            let is_text = self.doc.node(lc).map(|n| n.is_text()).unwrap_or(false);
            if is_text {
                if let Some(node) = self.doc.arena.node_mut(lc) {
                    if let Some(text) = node.data.as_text_mut() {
                        text.push(c);
                        return;
                    }
                }
            }
        }
        let text_node = self.doc.create_text_char_parse(c);
        self.append_child(parent, text_node);
    }

    /// KYVELIX-W89B: append a character, honouring foster parenting (html
    /// spec "in table": a non-whitespace character token is foster-parented).
    fn append_char_current(&mut self, c: char) {
        if self.foster_parenting {
            if let Some((parent, ref_child)) = self.foster_target() {
                self.append_char_before(parent, ref_child, c);
                return;
            }
        }
        if let Some(&last) = self.open_elements.last() {
            // KYVELIX-W89B: the fragment case redirects insertions into the
            // synthetic `html` root to the context element.
            let parent = self.insertion_parent(last);
            self.append_char(parent, c);
        }
    }

    /// Append `c` to the text node immediately preceding `ref_child` in
    /// `parent`, creating one when needed (foster parenting).
    fn append_char_before(&mut self, parent: NodeId, ref_child: Option<NodeId>, c: char) {
        let children = self.doc.children(parent).unwrap_or(&[]);
        let idx = match ref_child {
            Some(r) => children.iter().position(|&id| id == r).unwrap_or(children.len()),
            None => children.len(),
        };
        if idx > 0 {
            let prev = children[idx - 1];
            let is_text = self.doc.node(prev).map(|n| n.is_text()).unwrap_or(false);
            if is_text {
                if let Some(node) = self.doc.arena.node_mut(prev) {
                    if let Some(text) = node.data.as_text_mut() {
                        text.push(c);
                        return;
                    }
                }
            }
        }
        let text_node = self.doc.create_text_char_parse(c);
        self.insert_before_doc(parent, text_node, ref_child);
    }

    fn handle_comment(&mut self, text: String) {
        let comment_node = self.doc.create_comment_owned(text);
        // KYVELIX-W89B: a comment before the html element is a child of the
        // Document (html spec: Initial/BeforeHtml/BeforeHead "insert a
        // comment" into the Document), not of the html element.
        // KYVELIX-W89B: html5lib `insertComment(token, parent)` —
        // "after body"/"after frameset" pass `openElements[0]` (the html
        // element) and "after after body"/"after after frameset" pass the
        // Document, so a comment after `</body>` is a sibling of the body
        // rather than a child of it (WPT tests19.dat cases 20/38, webkit01).
        let mode = self.current_insertion_mode();
        let target: Option<Option<NodeId>> = match mode {
            // KYVELIX-W89B: html5lib `InitialPhase.processComment` inserts
            // into the Document; every other phase uses the base
            // `Phase.processComment`, which inserts into
            // `openElements[-1]` — so a comment in "before head" lands in the
            // html element, not the Document (WPT comments01.dat case 15).
            InsertionMode::Initial | InsertionMode::AfterAfterBody
            | InsertionMode::AfterAfterFrameset => Some(None),
            InsertionMode::AfterBody | InsertionMode::AfterFrameset => {
                Some(self.open_elements.first().copied())
            }
            _ => Some(self.open_elements.last().copied()),
        };
        match target {
            Some(Some(parent)) => {
                // KYVELIX-W89B: the fragment case redirects insertions into
                // the synthetic `html` root to the context element (html spec
                // "insert a comment" runs at the adjusted insertion location).
                let parent = self.insertion_parent(parent);
                self.append_child(parent, comment_node)
            }
            Some(None) | None => {
                // KYVELIX-W89B: a Document-level insertion in the fragment
                // case is redirected the same way — the synthetic root is the
                // only thing standing in for the Document (WPT
                // tests_innerHTML_1.dat case 78: `</html><!--abc-->` in an
                // `html` context keeps the comment inside the fragment).
                if let Some(ctx) = self.fragment_context {
                    self.append_child(ctx, comment_node);
                } else {
                    self.doc.document_children.push(comment_node);
                }
            }
        }
    }

    /// KYVELIX-W124A: insert a processing instruction node. The insertion-mode
/// table is identical to `handle_comment` (the shim treats a PI exactly like a
/// comment for placement purposes).
fn handle_processing_instruction(&mut self, target: String, data: String) {
    let pi = self.doc.create_processing_instruction_owned(target, data);
    let mode = self.current_insertion_mode();
    let parent: Option<Option<NodeId>> = match mode {
        InsertionMode::Initial | InsertionMode::AfterAfterBody
        | InsertionMode::AfterAfterFrameset => Some(None),
        InsertionMode::AfterBody | InsertionMode::AfterFrameset => {
            Some(self.open_elements.first().copied())
        }
        _ => Some(self.open_elements.last().copied()),
    };
    match parent {
        Some(Some(parent)) => {
            let parent = self.insertion_parent(parent);
            self.append_child(parent, pi);
        }
        Some(None) | None => {
            if let Some(ctx) = self.fragment_context {
                self.append_child(ctx, pi);
            } else {
                self.doc.document_children.push(pi);
            }
        }
    }
}

fn handle_doctype(
        &mut self,
        name: String,
        public_id: String,
        system_id: String,
        quirks: bool,
        system_present: bool,
    ) {
        // KYVELIX-W89B: html spec — a DOCTYPE token is only honoured in the
        // "initial" insertion mode; in every other mode it is a parse error
        // and is ignored (WPT domjs-unsafe cases 26/27/28).
        if self.current_insertion_mode() != InsertionMode::Initial {
            return;
        }
        // KYVELIX-W89B: port of html5lib `InitialPhase.processDoctype` — the
        // quirks / limited-quirks determination. `quirks_mode` is a single
        // bool, so "limited quirks" is recorded as no-quirks (the only
        // consumer is the "in body" `<table>` rule, which treats limited
        // quirks as "not quirks": WPT quirks01.dat case 0).
        let public_lower = if public_id.is_empty() {
            String::new()
        } else {
            public_id.to_ascii_lowercase()
        };
        let system_lower = if system_id.is_empty() {
            String::new()
        } else {
            system_id.to_ascii_lowercase()
        };
        let quirks_mode = quirks
            || name != "html"
            || public_lower.starts_with(
                "+//silmaril//dtd html pro v0r11 19970101//",
            )
            || public_lower.starts_with("-//advasoft ltd//dtd html 3.0 aswedit + extensions//")
            || public_lower.starts_with("-//as//dtd html 3.0 aswedit + extensions//")
            || public_lower.starts_with("-//ietf//dtd html 2.0 level 1//")
            || public_lower.starts_with("-//ietf//dtd html 2.0 level 2//")
            || public_lower.starts_with("-//ietf//dtd html 2.0 strict level 1//")
            || public_lower.starts_with("-//ietf//dtd html 2.0 strict level 2//")
            || public_lower.starts_with("-//ietf//dtd html 2.0 strict//")
            || public_lower.starts_with("-//ietf//dtd html 2.0//")
            || public_lower.starts_with("-//ietf//dtd html 2.1e//")
            || public_lower.starts_with("-//ietf//dtd html 3.0//")
            || public_lower.starts_with("-//ietf//dtd html 3.2 final//")
            || public_lower.starts_with("-//ietf//dtd html 3.2//")
            || public_lower.starts_with("-//ietf//dtd html 3//")
            || public_lower.starts_with("-//ietf//dtd html level 0//")
            || public_lower.starts_with("-//ietf//dtd html level 1//")
            || public_lower.starts_with("-//ietf//dtd html level 2//")
            || public_lower.starts_with("-//ietf//dtd html level 3//")
            || public_lower.starts_with("-//ietf//dtd html strict level 0//")
            || public_lower.starts_with("-//ietf//dtd html strict level 1//")
            || public_lower.starts_with("-//ietf//dtd html strict level 2//")
            || public_lower.starts_with("-//ietf//dtd html strict level 3//")
            || public_lower.starts_with("-//ietf//dtd html strict//")
            || public_lower.starts_with("-//ietf//dtd html//")
            || public_lower.starts_with("-//metrius//dtd metrius presentational//")
            || public_lower.starts_with("-//microsoft//dtd internet explorer 2.0 html strict//")
            || public_lower.starts_with("-//microsoft//dtd internet explorer 2.0 html//")
            || public_lower.starts_with("-//microsoft//dtd internet explorer 3.0 html strict//")
            || public_lower.starts_with("-//microsoft//dtd internet explorer 3.0 html//")
            || public_lower.starts_with("-//microsoft//dtd internet explorer 3.0 tables//")
            || public_lower.starts_with("-//netscape comm. corp.//dtd html//")
            || public_lower.starts_with("-//netscape comm. corp.//dtd strict html//")
            || public_lower.starts_with("-//o'reilly and associates//dtd html 2.0//")
            || public_lower.starts_with("-//o'reilly and associates//dtd html extended 1.0//")
            || public_lower.starts_with("-//o'reilly and associates//dtd html extended relaxed 1.0//")
            || public_lower.starts_with("-//softquad software//dtd hotmetal pro 6.0::19990601::extensions to html 4.0//")
            || public_lower.starts_with("-//softquad//dtd hotmetal pro 4.0::19971010::extensions to html 4.0//")
            || public_lower.starts_with("-//spyglass//dtd html 2.0 extended//")
            || public_lower.starts_with("-//sq//dtd html 2.0 hotmetal + extensions//")
            || public_lower.starts_with("-//sun microsystems corp.//dtd hotjava html//")
            || public_lower.starts_with("-//sun microsystems corp.//dtd hotjava strict html//")
            || public_lower.starts_with("-//webtechs//dtd mozilla html 2.0//")
            || public_lower.starts_with("-//webtechs//dtd mozilla html//")
            || public_lower.starts_with("-//w3c//dtd html 3 1995-03-24//")
            || public_lower.starts_with("-//w3c//dtd html 3.2 draft//")
            || public_lower.starts_with("-//w3c//dtd html 3.2 final//")
            || public_lower.starts_with("-//w3c//dtd html 3.2//")
            || public_lower.starts_with("-//w3c//dtd html 3.2s draft//")
            || public_lower.starts_with("-//w3c//dtd html 4.0 frameset//")
            || public_lower.starts_with("-//w3c//dtd html 4.0 transitional//")
            || public_lower.starts_with("-//w3c//dtd html experimental 19960712//")
            || public_lower.starts_with("-//w3c//dtd html experimental 970421//")
            || public_lower.starts_with("-//w3c//dtd w3 html//")
            || public_lower.starts_with("-//w3o//dtd w3 html 3.0//")
            || public_lower == "-//w3o//dtd w3 html strict 3.0//en//"
            || public_lower == "-/w3c/dtd html 4.0 transitional/en"
            || public_lower == "html"
            || ((public_lower.starts_with("-//w3c//dtd html 4.01 frameset//")
                || public_lower.starts_with("-//w3c//dtd html 4.01 transitional//"))
                && !system_present)
            || (system_present
                && system_lower == "http://www.ibm.com/data/dtd/v11/ibmxhtml1-transitional.dtd");
        self.doc.quirks_mode = quirks_mode;
        let doctype = self.doc.create_doctype_owned(name, public_id, system_id);
        // KYVELIX-W89B: a doctype before any element is a document-level
        // child (was dropped when the open-elements stack was empty).
        if let Some(&parent) = self.open_elements.last() {
            self.append_child(parent, doctype);
        } else {
            self.doc.document_children.push(doctype);
        }
        // KYVELIX-W89B: html spec "initial" insertion mode — a doctype
        // switches the mode to BeforeHtml (it used to stay Initial, so the
        // following `<html>`/`<head>` were re-created).
        self.set_insertion_mode(InsertionMode::BeforeHtml);
    }

    fn insert_element(&mut self, element: NodeId) {
        // KYVELIX-W447A: common non-fragment, non-foster insert fast path.
        if !self.foster_parenting && self.fragment_context.is_none() {
            if let Some(&parent) = self.open_elements.last() {
                if self.profiling {
                    self.append_child(parent, element);
                } else {
                    self.doc.append_child_fresh_element(parent, element);
                }
                let pending = self.pending_insert.take();
                match pending {
                    Some((pid, code, term, foreign)) if pid == element => {
                        self.stack_push_known(element, code, term, foreign);
                    }
                    other => {
                        self.pending_insert = other;
                        self.stack_push(element);
                    }
                }
                return;
            }
        }
        if let Some((parent, ref_child)) = self.foster_target() {
            self.insert_before_doc(parent, element, ref_child);
            self.stack_push(element);
            return;
        }
        if let Some(&parent) = self.open_elements.last() {
            // KYVELIX-W89B: the fragment case redirects insertions into the
            // synthetic `html` root to the context element.
            self.append_child(self.insertion_parent(parent), element);
        } else {
            // KYVELIX-W89B: nothing is open yet, so this is the html element
            // (html spec: it is appended to the Document). It used to be
            // allocated but never attached, leaving `document_children`
            // without the root element.
            let is_html = self.doc.node(element).and_then(|n| n.tag_name()) == Some("html");
            if is_html && !self.doc.document_children.contains(&element) {
                self.doc.document_children.push(element);
            }
        }
        self.stack_push(element);
    }

    fn insert_void_element(&mut self, element: NodeId) {
        if let Some((parent, ref_child)) = self.foster_target() {
            self.insert_before_doc(parent, element, ref_child);
            return;
        }
        if let Some(&parent) = self.open_elements.last() {
            self.append_child(self.insertion_parent(parent), element);
        }
    }

    /// KYVELIX-W89B: html spec "foster parenting" — when the flag is set and the
    /// CURRENT node is a table-insertion-mode element (table/tbody/tfoot/
    /// thead/tr), the node is inserted into the table's parent, immediately
    /// before the table. Returns `(parent, ref_child)` for `insert_before`,
    /// or `None` when the flag is off / the current node is not one of those
    /// elements / no table is open.
    ///
    /// html5lib `TreeBuilder.insertElementTable` gates the magic on
    /// `openElements[-1].name in tableInsertModeElements` — without that gate
    /// every child of a foster-parented foreign element (`<table><svg><g>`)
    /// was itself foster-parented as a sibling instead of a child (WPT
    /// tests10/tests9/tests11).
    /// KYVELIX-W89B: whether a `template` element is on the stack of open
    /// elements. The template's content DocumentFragment stands in for the
    /// template element on the stack, so a fragment entry means "template".
    fn has_template_on_stack(&self) -> bool {
        self.open_elements
            .iter()
            .enumerate()
            .any(|(i, &id)| {
                // The synthetic `html` root of a fragment parse is itself a
                // DocumentFragment node — it is NOT a template (html spec: the
                // stack of open elements is initialized to contain an html
                // element; the context element never rides the stack).
                if i == 0 && self.fragment_context.is_some() {
                    return false;
                }
                self.doc
                    .node(id)
                    .map(|n| matches!(n.data, crate::arena::NodeData::DocumentFragment))
                    .unwrap_or(false)
            })
    }

    /// KYVELIX-W89B: true when the parser is a fragment parser whose context
    /// element has the given tag name (html spec "fragment case" guards).
    fn fragment_context_is(&self, tag: &str) -> bool {
        self.fragment_context
            .and_then(|c| self.doc.node(c))
            .map(|n| n.tag_name() == Some(tag))
            .unwrap_or(false)
    }

    /// html spec "parsing template contents" — "there is a `template` element
    /// on the stack of open elements, or the parser's fragment context element
    /// is a `template` element". The `<form>` start/end-tag rules and the
    /// form element pointer branch on this flag (WPT template.dat cases
    /// 115/119/123).
    fn parsing_template_contents(&self) -> bool {
        self.has_template_on_stack() || self.fragment_context_is("template")
    }

    /// html spec "the appropriate place for inserting a node" — takes the
    /// intended parent (`target`) and returns the real (parent, refChild) pair.
    ///
    /// Foster parenting only applies when `target` itself is one of the
    /// table-insertion-mode elements; the LAST template OR table element in
    /// the stack of open elements then decides where the node really goes. A
    /// template wins over an enclosing table, which is why
    /// `<table><template><tr><div>` puts the `<div>` back inside the
    /// template's content instead of before the table (WPT template.dat
    /// cases 50/51/97).
    fn appropriate_insertion_location(&self, target: NodeId) -> Option<(NodeId, Option<NodeId>)> {
        if !self.foster_parenting {
            return Some((target, None));
        }
        let target_tag = self.doc.node(target).and_then(|n| n.tag_name())?;
        if !matches!(target_tag, "table" | "tbody" | "tfoot" | "thead" | "tr") {
            return Some((target, None));
        }
        let last = self.open_elements.iter().rev().find(|&&id| {
            let Some(n) = self.doc.node(id) else { return false };
            matches!(n.data, crate::arena::NodeData::DocumentFragment)
                || n.tag_name() == Some("table")
        });
        match last.copied() {
            None => {
                // No template/table on the stack (fragment parsing): the html
                // element is the target — and in the fragment case the
                // insertion target redirection map sends it to the context
                // element (html spec "compute the adjusted insertion
                // location"; html5lib `getTableMisnestedNodePosition` falls
                // back to `openElements[0]` the same way).
                let root = self.open_elements.first().copied()?;
                Some((self.insertion_parent(root), None))
            }
            Some(id) => {
                if matches!(
                    self.doc.node(id).map(|n| &n.data),
                    Some(crate::arena::NodeData::DocumentFragment)
                ) {
                    // A template: the insertion goes into its content, which
                    // is the fragment itself.
                    Some((id, None))
                } else {
                    // A table: insert immediately before it in its parent.
                    let parent = self.doc.parent(id)?;
                    Some((parent, Some(id)))
                }
            }
        }
    }

    /// Foster-parenting target for the CURRENT node (the common case: an
    /// element or text node inserted while a table is open).
    fn foster_target(&self) -> Option<(NodeId, Option<NodeId>)> {
        // KYVELIX-W435A: foster parenting is off for almost every insert.
        if !self.foster_parenting {
            return None;
        }
        // The current node must be one of the table-insertion-mode elements.
        let current = self.open_elements.last().copied()?;
        let current_tag = self.doc.node(current).and_then(|n| n.tag_name())?;
        if !matches!(current_tag, "table" | "tbody" | "tfoot" | "thead" | "tr") {
            return None;
        }
        self.appropriate_insertion_location(current)
    }

    fn append_child(&mut self, parent: NodeId, child: NodeId) {
        let profiling = self.profiling;
        profile_stage(profiling, PROFILE_STAGE_TREE_INSERT);
        let t = if profiling { Some(Instant::now()) } else { None };
        self.doc.append_child_fresh(parent, child);
        if let Some(t) = t {
            self.profile.insert_ns += t.elapsed().as_nanos() as u64;
            self.profile.insertions += 1;
            profile_stage(profiling, PROFILE_STAGE_TREE_OTHER);
        }
    }

    fn insert_before_doc(&mut self, parent: NodeId, child: NodeId, ref_child: Option<NodeId>) {
        let profiling = self.profiling;
        profile_stage(profiling, PROFILE_STAGE_TREE_INSERT);
        let t = if profiling { Some(Instant::now()) } else { None };
        let _ = self.doc.insert_before(parent, child, ref_child);
        if let Some(t) = t {
            self.profile.insert_ns += t.elapsed().as_nanos() as u64;
            self.profile.insertions += 1;
            profile_stage(profiling, PROFILE_STAGE_TREE_OTHER);
        }
    }

    fn pop_element(&mut self, element: NodeId) {
        // KYVELIX-W89B: popping the stack of open elements must NOT drop the
        // entry from the list of active formatting elements — that is the
        // whole point of "reconstruct the active formatting elements" (html
        // spec). Only the adoption agency removes AFE entries.
        //
        // The element being popped is the bottommost (most recently added)
        // entry in every call site, so the old `retain` — which scans the
        // WHOLE vector — made deeply nested documents quadratic: 200k nested
        // `<div>`s took ~11 minutes to parse (32k already took 17s). Remove
        // by position from the end instead: O(1) for the common case.
        if self.open_elements.last() == Some(&element) {
            self.stack_pop();
            return;
        }
        if let Some(idx) = self.open_elements.iter().rposition(|&id| id == element) {
            self.stack_remove_at(idx);
        }
    }

    fn pop_until(&mut self, tag: &str) {
        let target = tag_code(tag);
        while let Some(&last) = self.open_elements.last() {
            let code = self.open_tags.last().copied().unwrap_or(TAG_UNKNOWN) & TAG_MASK;
            let matched = if target != TAG_UNKNOWN && code != TAG_UNKNOWN {
                code == target
            } else {
                self.stack_tag_is(last, tag)
            };
            if matched {
                self.pop_element(last);
                break;
            }
            // Never pop out of a template's content: the template element is
            // a hard boundary on the stack of open elements.
            if code == TAG_TEMPLATE {
                break;
            }
            self.pop_element(last);
        }
    }

    /// html spec "pop until an HTML element with the given tag name has been
    /// popped" — foreign elements that share the tag name (an SVG `td`) are
    /// transparent, and the walk still stops at a template boundary.
    fn pop_until_html(&mut self, tag: &str) {
        let target = tag_code(tag);
        while let Some(&last) = self.open_elements.last() {
            let raw = self.open_tags.last().copied().unwrap_or(TAG_UNKNOWN);
            let code = raw & TAG_MASK;
            let current_is_tag = if target != TAG_UNKNOWN && code != TAG_UNKNOWN {
                code == target
            } else {
                self.stack_tag_is(last, tag)
            };
            let current_is_template = code == TAG_TEMPLATE;
            // TAG_FOREIGN is set only for SVG/MathML namespace elements;
            // HTML-namespace elements and DocumentFragment roots have it clear.
            let html_ns = raw & TAG_FOREIGN == 0;
            let matched = html_ns && current_is_tag;
            self.pop_element(last);
            if matched {
                break;
            }
            if current_is_template {
                break;
            }
        }
    }

    // ---------------------------------------------------------------------
    // KYVELIX-W197A: stack-of-open-elements mutation helpers.
    //
    // Every mutation of `open_elements` goes through one of these so the
    // incremental scope cache can never drift. The LIFO ones (`stack_push`,
    // `stack_pop`, `stack_truncate`) update the cache in O(1); the non-LIFO
    // ones bump `ScopeCache::epoch`, which drops the stale entries.
    // ---------------------------------------------------------------------

    /// KYVELIX-W447A: push with precomputed tag code/term mask (HTML fast
    /// path from `create_element_with_attrs`; no DOM payload lookup).
    fn stack_push_known(&mut self, id: NodeId, code: u16, term_mask: u8, foreign: bool) {
        self.open_elements.push(id);
        let depth = self.open_elements.len() - 1;
        let mut raw = code;
        if foreign {
            self.foreign_open += 1;
            raw |= TAG_FOREIGN;
        }
        self.open_tags.push(raw);
        if self.scope_cache.entries.is_empty() {
            return;
        }
        if term_mask == 0
            && (self.scope_cache.target_mask & (1u64 << (code & 63))) == 0
        {
            return;
        }
        if self.profiling {
            self.profile.scope_push_checks += self.scope_cache.entries.len() as u64;
        }
        for entry in &mut self.scope_cache.entries {
            let before = entry.answer;
            let is_target = code == entry.target_code && entry.target_code != TAG_UNKNOWN;
            let is_terminator = term_mask & entry.kind.bit() != 0;
            let after = if is_target {
                true
            } else if is_terminator {
                false
            } else {
                before
            };
            if after != before {
                entry.marks.push((depth, before));
                entry.answer = after;
            }
        }
    }

    fn stack_push(&mut self, id: NodeId) {
        self.open_elements.push(id);
        let depth = self.open_elements.len() - 1;
        let info = scope_node_info(&self.doc, id);
        let mut code = match &info {
            Some(info) => info.code,
            None => TAG_UNKNOWN,
        };
        if let Some(info) = &info {
            if info.foreign {
                self.foreign_open += 1;
                code |= TAG_FOREIGN;
            }
        }
        self.open_tags.push(code);
        if self.scope_cache.entries.is_empty() {
            return;
        }
        let plain_code = code & TAG_MASK;
        if let Some(info) = &info {
            if info.term_mask == 0
                && (plain_code == TAG_UNKNOWN
                    || (self.scope_cache.target_mask & (1u64 << (plain_code & 63))) == 0)
                && (self.scope_cache.target_mask & tag_bloom_bit(info.name)) == 0
            {
                return;
            }
        }
        if self.profiling {
            self.profile.scope_push_checks += self.scope_cache.entries.len() as u64;
        }
        for entry in &mut self.scope_cache.entries {
            let before = entry.answer;
            let is_target = match &info {
                Some(info) => {
                    if info.html_ns
                        && plain_code != TAG_UNKNOWN
                        && entry.target_code != TAG_UNKNOWN
                    {
                        plain_code == entry.target_code
                    } else {
                        info.html_ns && info.name == entry.target.as_str()
                    }
                }
                None => false,
            };
            let is_terminator = info
                .as_ref()
                .map(|i| i.term_mask & entry.kind.bit() != 0)
                .unwrap_or(false);
            let after = if is_target {
                true
            } else if is_terminator {
                false
            } else {
                before
            };
            if after != before {
                entry.marks.push((depth, before));
                entry.answer = after;
            }
        }
    }

    /// Pop the stack of open elements (LIFO).
    fn stack_pop(&mut self) -> Option<NodeId> {
        let id = self.open_elements.pop()?;
        if let Some(raw) = self.open_tags.pop() {
            if raw & TAG_FOREIGN != 0 {
                self.foreign_open = self.foreign_open.saturating_sub(1);
            }
        }
        let depth = self.open_elements.len();
        // No scope query needs a re-classification on pop: marks already
        // record every answer flip; only depth bookkeeping runs.
        for entry in &mut self.scope_cache.entries {
            if let Some(&(mark_depth, prev)) = entry.marks.last() {
                if mark_depth == depth {
                    entry.answer = prev;
                    entry.marks.pop();
                }
            }
        }
        Some(id)
    }

    /// Drop everything above `len` (amortized LIFO — equivalent to popping
    /// `open_elements.len() - len` times).
    fn stack_truncate(&mut self, len: usize) {
        let mut removed_foreign = 0usize;
        for &raw in self.open_tags.iter().skip(len) {
            if raw & TAG_FOREIGN != 0 {
                removed_foreign += 1;
            }
        }
        self.foreign_open = self.foreign_open.saturating_sub(removed_foreign);
        self.open_elements.truncate(len);
        self.open_tags.truncate(len);
        for entry in &mut self.scope_cache.entries {
            while let Some(&(mark_depth, prev)) = entry.marks.last() {
                if mark_depth >= len {
                    entry.answer = prev;
                    entry.marks.pop();
                } else {
                    break;
                }
            }
        }
    }

    /// Remove one entry from the middle of the stack (non-LIFO).
    fn stack_remove_at(&mut self, idx: usize) -> NodeId {
        let id = self.open_elements.remove(idx);
        if idx < self.open_tags.len() {
            let raw = self.open_tags.remove(idx);
            if raw & TAG_FOREIGN != 0 {
                self.foreign_open = self.foreign_open.saturating_sub(1);
            }
        }
        self.scope_cache.epoch += 1;
        id
    }

    /// Insert one entry into the middle of the stack (non-LIFO).
    fn stack_insert_at(&mut self, idx: usize, id: NodeId) {
        let raw = self.stack_entry_code(id);
        if raw & TAG_FOREIGN != 0 {
            self.foreign_open += 1;
        }
        self.open_elements.insert(idx, id);
        if idx <= self.open_tags.len() {
            self.open_tags.insert(idx, raw);
        } else {
            self.open_tags.push(raw);
        }
        self.scope_cache.epoch += 1;
    }

    /// Overwrite one stack position with a different node (non-LIFO, and
    /// length-preserving — the epoch bump is the only thing that catches it).
    fn stack_replace_at(&mut self, idx: usize, id: NodeId) {
        let old_raw = self.open_tags.get(idx).copied().unwrap_or(0);
        let old_f = old_raw & TAG_FOREIGN != 0;
        let raw = self.stack_entry_code(id);
        let new_f = raw & TAG_FOREIGN != 0;
        if old_f && !new_f {
            self.foreign_open = self.foreign_open.saturating_sub(1);
        } else if !old_f && new_f {
            self.foreign_open += 1;
        }
        self.open_elements[idx] = id;
        if idx < self.open_tags.len() {
            self.open_tags[idx] = raw;
        } else {
            self.open_tags.push(raw);
        }
        self.scope_cache.epoch += 1;
    }

    /// Keep only the entries matching `pred` (non-LIFO).
    fn stack_retain<F: FnMut(&NodeId) -> bool>(&mut self, pred: F) {
        self.open_elements.retain(pred);
        self.open_tags.clear();
        let mut count = 0usize;
        for &id in &self.open_elements {
            let raw = self.stack_entry_code(id);
            if raw & TAG_FOREIGN != 0 {
                count += 1;
            }
            self.open_tags.push(raw);
        }
        self.foreign_open = count;
        self.scope_cache.epoch += 1;
    }

    /// Compact stack-entry tag code (plus the foreign flag) for `id`.
    fn stack_entry_code(&self, id: NodeId) -> u16 {
        let Some(node) = self.doc.node(id) else { return TAG_UNKNOWN };
        if matches!(node.data, crate::arena::NodeData::DocumentFragment) {
            return TAG_TEMPLATE;
        }
        let Some(el) = node.data.as_element() else { return TAG_UNKNOWN };
        let ns = el.namespace.as_deref();
        let mut code = tag_code(el.tag_name.as_str());
        if ns == Some(NS_SVG) || ns == Some(NS_MATH) {
            code |= TAG_FOREIGN;
        }
        code
    }

    /// KYVELIX-W197A: test-only. Re-derive every live cache entry with the
    /// reference walk and panic on disagreement. Also exercises the
    /// incremental update path by asking for a tag that is NOT yet cached
    /// (so the entry is built by a full walk) and then asking again.
    #[cfg(test)]
    fn scope_cache_audit(&mut self) {
        const TAGS: [&str; 22] = [
            "p", "li", "dd", "dt", "td", "th", "tr", "tbody", "thead", "tfoot", "caption", "table",
            "button", "select", "nobr", "form", "body", "ruby", "html", "template", "ol", "ul",
        ];
        for kind in ScopeKind::ALL {
            for tag in TAGS {
                let cached = self.scope_query(kind, tag);
                let walked = self.scope_walk(kind, ScopeTarget::Tag(tag));
                assert_eq!(
                    cached, walked,
                    "KYVELIX-W197A scope cache drift: kind={:?} tag={:?} depth={}",
                    kind,
                    tag,
                    self.open_elements.len()
                );
            }
        }
        // Every entry must still agree after the round of queries above.
        for entry in &self.scope_cache.entries {
            let walked = self.scope_walk(entry.kind, ScopeTarget::Tag(&entry.target));
            assert_eq!(
                entry.answer, walked,
                "KYVELIX-W197A scope cache drift (live entry): kind={:?} tag={:?} depth={}",
                entry.kind, entry.target, self.open_elements.len()
            );
        }
    }

    /// html spec "has an element in scope" (default scope: the terminators
    /// are applet/caption/html/table/td/th/marquee/object/template +
    /// MathML mi/mo/mn/ms/mtext/annotation-xml + SVG foreignObject/desc/title).
    fn has_in_scope(&mut self, tag: &str) -> bool {
        self.scope_query(ScopeKind::Default, tag)
    }

    /// KYVELIX-W89B: html spec "in select" insertion mode — the current node
    /// is a `<select>`, or an `<option>`/`<optgroup>` whose nearest enclosing
    /// context is that `<select>` (only option/optgroup may sit above a
    /// select in this mode). Used to route end tags: in "in select" a
    /// formatting end tag must NOT run the adoption agency (WPT webkit02
    /// `<font><select><option>a</option></font></select>` — the `<font>`
    /// stays outside the `<select>`).
    fn in_select_mode(&self) -> bool {
        if self.open_elements.len() < 2 {
            return false;
        }
        for &id in self.open_elements[1..].iter().rev() {
            let Some(node) = self.doc.node(id) else { continue };
            let tag = node.tag_name().unwrap_or("");
            if tag == "option" || tag == "optgroup" {
                continue;
            }
            return tag == "select";
        }
        false
    }

    /// html spec "has an element in button scope" (default scope + button).
    fn has_in_button_scope(&mut self, tag: &str) -> bool {
        self.scope_query(ScopeKind::Button, tag)
    }

    /// html spec "has a *specific* element in scope" (used by `</form>`).
    fn has_in_scope_node(&self, target: NodeId) -> bool {
        self.scope_walk(ScopeKind::Default, ScopeTarget::Node(target))
    }

    /// html spec "has an element in list-item scope" (default scope + ol/ul).
    fn has_in_list_scope(&mut self, tag: &str) -> bool {
        self.scope_query(ScopeKind::List, tag)
    }

    /// KYVELIX-W197A: cached "has an element in scope" for `kind`/`target`.
    ///
    /// Returns the incrementally maintained answer when the entry is current
    /// (same epoch, same stack depth) and otherwise rebuilds it — which costs
    /// one full walk, i.e. exactly what the uncached code did. The depth and
    /// epoch checks make a missed invalidation degrade to "slow" instead of
    /// "wrong".
    fn scope_query(&mut self, kind: ScopeKind, target: &str) -> bool {
        let self_profiling = self.profiling;
        let Self { doc, open_elements, scope_cache, profile, .. } = self;
        if self_profiling {
            profile.scope_queries += 1;
        }
        let profiling_scope = self_profiling;
        let epoch = scope_cache.epoch;
        let tcode = tag_code(target);
        if let Some(entry) = scope_cache.entries.iter_mut().find(|e| {
            e.kind == kind
                && if tcode != TAG_UNKNOWN && e.target_code != TAG_UNKNOWN {
                    e.target_code == tcode
                } else {
                    e.target == target
                }
        }) {
            if entry.epoch == epoch {
                return entry.answer;
            }
            let (answer, marks) = scope_rebuild(doc, kind, target, open_elements);
            if profiling_scope {
                profile.scope_rebuilds += 1;
            }
            entry.epoch = epoch;
            entry.answer = answer;
            entry.marks = marks;
            return answer;
        }
        let (answer, marks) = scope_rebuild(doc, kind, target, open_elements);
        if profiling_scope {
            profile.scope_rebuilds += 1;
        }
        if scope_cache.entries.len() >= SCOPE_CACHE_MAX_ENTRIES {
            scope_cache.entries.clear();
            scope_cache.target_mask = 0;
        }
        scope_cache.target_mask |= tag_bloom_bit(target);
        if tcode != TAG_UNKNOWN {
            scope_cache.target_mask |= 1u64 << (tcode & 63);
        }
        scope_cache.entries.push(ScopeEntry {
            kind,
            target: target.to_string(),
            target_code: tcode,
            epoch,
            answer,
            marks,
        });
        answer
    }

    /// Walk the stack of open elements from the top, looking for `target`.
    /// Returns false as soon as a scope terminator is reached. Template
    /// contents (pushed as DocumentFragment nodes) stand in for the
    /// `template` element, which is itself a scope terminator — so they are
    /// NOT transparent (WPT template.dat).
    ///
    /// html spec: the target match only counts for elements in the HTML
    /// namespace, and the boundary set is namespace-qualified — an SVG
    /// `foreignObject`/`desc`/`title` (or a MathML text integration point)
    /// terminates the walk even though its tag name is spelled in camelCase
    /// (WPT namespace-sensitivity.dat case 0).
    ///
    /// KYVELIX-W197A: this is the REFERENCE implementation. The hot queries
    /// go through [`Self::scope_query`], which keeps the same answer
    /// incrementally; this walk stays as the definition the cache is checked
    /// against (and for the rare node-identity query below).
    fn scope_walk(&self, kind: ScopeKind, target: ScopeTarget<'_>) -> bool {
        for &id in self.open_elements.iter().rev() {
            match scope_node_role(&self.doc, kind, target, id) {
                ScopeRole::Target => return true,
                ScopeRole::Terminator => return false,
                ScopeRole::Neither => {}
            }
        }
        false
    }

    /// KYVELIX-W89B: html spec "generate implied end tags" — pop dd/dt/li/
    /// option/optgroup/p/rp/rt from the top of the stack (except `exclude`).
    fn generate_implied_end_tags(&mut self, exclude: Option<&str>) {
        let exclude_code = exclude.map(tag_code).unwrap_or(TAG_UNKNOWN);
        loop {
            let Some(&last) = self.open_elements.last() else { return };
            let code = self.open_tags.last().copied().unwrap_or(TAG_UNKNOWN) & TAG_MASK;
            let implied = matches!(
                code,
                TAG_DD | TAG_DT | TAG_LI | TAG_OPTION | TAG_OPTGROUP | TAG_P | TAG_RB | TAG_RP
                    | TAG_RT | TAG_RTC
            );
            if implied && code != exclude_code {
                self.stack_pop();
            } else if code == TAG_UNKNOWN {
                // Custom/unknown tag name: consult the payload (never implied).
                let tag = self.doc.node(last).and_then(|n| n.tag_name()).unwrap_or("");
                let implied_str = matches!(
                    tag,
                    "dd" | "dt" | "li" | "option" | "optgroup" | "p" | "rb" | "rp" | "rt" | "rtc"
                );
                if implied_str && Some(tag) != exclude {
                    self.stack_pop();
                    continue;
                }
                return;
            } else {
                return;
            }
        }
    }

    /// KYVELIX-W89B: html spec "close a p element" — used by the start tags
    /// that imply `</p>`. When no `p` is in button scope nothing happens
    /// (html5lib `startTagCloseP`); only the `</p>` *end tag* synthesises an
    /// empty `<p>` first (see `end_tag_p`).
    fn close_p_element(&mut self) {
        if self.has_p_in_button_scope() {
            self.generate_implied_end_tags(Some("p"));
            self.pop_until("p");
        }
    }

    /// KYVELIX-W89B: html spec "in body" `</p>` — with no `p` in button scope
    /// an empty `<p>` is inserted first and then closed, so a bare `</p>`
    /// yields `<p></p>` (WPT tests1 case 70).
    fn end_tag_p(&mut self) {
        if !self.has_p_in_button_scope() {
            let element = self.create_element_with_attrs("p", &mut []);
            self.insert_element(element);
            self.pop_until("p");
        } else {
            self.close_p_element();
        }
    }

    fn has_p_in_button_scope(&mut self) -> bool {
        self.has_in_button_scope("p")
    }

    /// KYVELIX-W89B: shallow clone of an element node (same tag name —
    /// preserving the camelCase foreign spelling —, namespace and
    /// attributes, no children). Used by the adoption agency algorithm and
    /// by "reconstruct the active formatting elements".
    fn clone_element(&mut self, id: NodeId) -> Option<NodeId> {
        let node = self.doc.node(id)?;
        let el = node.data.as_element()?;
        let tag = el.tag_name.clone();
        let ns = el.namespace.clone();
        let attrs: Vec<(IName, crate::inline_str::InlineStr)> = el
            .attrs
            .iter()
            .map(|a| (IName::Owned(a.name.clone()), a.value.duplicate()))
            .collect();
        let new = self.doc.create_element_ns(&tag, ns.as_deref());
        if let Some(e) = self.doc.arena.node_mut(new).and_then(|n| n.data.as_element_mut()) {
            e.tag_name = crate::name_str::NameStr::from_str(&tag);
        }
        for (k, v) in attrs {
            self.doc.arena.node_mut(new).unwrap().set_attr(&k, &v);
        }
        Some(new)
    }

    /// KYVELIX-W89B: html spec "reconstruct the active formatting elements" —
    /// re-create the formatting elements that are on the list but no longer
    /// on the stack of open elements (after an implied end tag closed them).
    fn reconstruct_active_formatting_elements(&mut self) {
        if self.active_formatting.is_empty() {
            return;
        }
        let n = self.active_formatting.len();
        {
            let last = &self.active_formatting[n - 1];
            if last.marker || self.open_elements.contains(&last.element) {
                return;
            }
        }
        // Walk backwards to the last marker / still-open entry.
        let mut i: isize = n as isize - 1;
        loop {
            let entry = &self.active_formatting[i as usize];
            if entry.marker || self.open_elements.contains(&entry.element) {
                break;
            }
            if i == 0 {
                i = -1;
                break;
            }
            i -= 1;
        }
        // Re-create forward from there.
        loop {
            i += 1;
            if i as usize >= n {
                break;
            }
            let src = self.active_formatting[i as usize].element;
            let Some(clone) = self.clone_element(src) else { continue };
            self.insert_element(clone);
            self.active_formatting[i as usize].element = clone;
            if i as usize == n - 1 {
                break;
            }
        }
    }

    /// KYVELIX-W89B: html spec "add a formatting element" — insert the
    /// element and push it on the list of active formatting elements,
    /// honouring the "Noah's Ark" clause (at most three entries with the
    /// same tag name and attributes after the last marker).
    fn add_formatting_element(&mut self, name: &str, attrs: &mut [(IName, crate::inline_str::InlineStr)]) {
        let element = self.create_element_with_attrs(name, attrs);
        self.insert_element(element);
        let mut equal_count = 0usize;
        let mut remove_at: Option<usize> = None;
        for i in (0..self.active_formatting.len()).rev() {
            if self.active_formatting[i].marker {
                break;
            }
            if self.afe_entry_matches(i, element) {
                equal_count += 1;
                if equal_count == 3 {
                    remove_at = Some(i);
                    break;
                }
            }
        }
        if let Some(i) = remove_at {
            self.active_formatting.remove(i);
        }
        self.active_formatting.push(ActiveFormatEntry {
            element,
            marker: false,
            code: tag_code(name),
        });
    }

    /// Do AFE entry `i` and `other` have the same tag name, namespace and
    /// attributes? (html spec "the list of active formatting elements"
    /// equality used by the Noah's Ark clause.)
    fn afe_entry_matches(&self, i: usize, other: NodeId) -> bool {
        let (Some(a), Some(b)) = (self.doc.node(self.active_formatting[i].element), self.doc.node(other))
        else {
            return false;
        };
        let (Some(ea), Some(eb)) = (a.data.as_element(), b.data.as_element()) else {
            return false;
        };
        if ea.tag_name != eb.tag_name || ea.namespace != eb.namespace {
            return false;
        }
        if ea.attrs.len() != eb.attrs.len() {
            return false;
        }
        ea.attrs
            .iter()
            .all(|at| eb.attrs.iter().any(|bt| bt.name == at.name && bt.value == at.value))
    }

    /// The last entry in the list of active formatting elements (before the
    /// last marker) whose tag name is `name`.
    fn element_in_afe(&self, name: &str) -> Option<NodeId> {
        let target = tag_code(name);
        for entry in self.active_formatting.iter().rev() {
            if entry.marker {
                return None;
            }
            let matched = if target != TAG_UNKNOWN && entry.code != TAG_UNKNOWN {
                entry.code == target
            } else {
                self.doc.node(entry.element).and_then(|n| n.tag_name()) == Some(name)
            };
            if matched {
                return Some(entry.element);
            }
        }
        None
    }

    /// KYVELIX-W447A: drop one element from the AFE list (O(1) when it is
    /// the most recent entry, which is the well-nested case).
    #[inline]
    fn remove_afe_element(&mut self, element: NodeId) {
        if self.active_formatting.last().map(|e| e.element) == Some(element) {
            self.active_formatting.pop();
        } else {
            self.active_formatting.retain(|e| e.element != element);
        }
    }

    /// KYVELIX-W89B: html spec "clear the list of active formatting elements
    /// up to the last marker".
    fn clear_active_formatting_elements(&mut self) {
        while let Some(entry) = self.active_formatting.pop() {
            if entry.marker {
                break;
            }
        }
    }

    /// KYVELIX-W89B: html spec "any other end tag" — walk the stack for a
    /// matching element and pop up to and including it; stop (and do
    /// nothing) when a special element is reached first.
    ///
    /// html spec: only elements in the HTML namespace can match the token or
    /// count as "special" — a foreign element that happens to share the tag
    /// name (an SVG `g` below an HTML element) is transparent.
    fn end_tag_other(&mut self, name: &str) {
        let name_code = tag_code(name);
        // KYVELIX-W435A/W447A: well-nested fast path — the current node is
        // the matching HTML element (generate_implied_end_tags is a no-op
        // when the top IS the excluded target).
        if let Some(&last) = self.open_elements.last() {
            let raw = self.open_tags.last().copied().unwrap_or(TAG_UNKNOWN);
            let code = raw & TAG_MASK;
            let matched_html = if raw & TAG_FOREIGN == 0
                && code != TAG_UNKNOWN
                && name_code != TAG_UNKNOWN
            {
                code == name_code
            } else {
                self.doc.node(last).map(|node| {
                    let html_ns = raw & TAG_FOREIGN == 0;
                    html_ns && node.tag_name() == Some(name)
                }).unwrap_or(false)
            };
            if matched_html {
                self.stack_pop();
                return;
            }
        }
        for i in (0..self.open_elements.len()).rev() {
            let id = self.open_elements[i];
            let raw = self.open_tags.get(i).copied().unwrap_or(TAG_UNKNOWN);
            let html_ns = raw & TAG_FOREIGN == 0;
            if !html_ns {
                continue;
            }
            let code = raw & TAG_MASK;
            let tag_matches = if code != TAG_UNKNOWN && name_code != TAG_UNKNOWN {
                code == name_code
            } else {
                match self.doc.node(id) {
                    Some(node) => {
                        let is_fragment =
                            matches!(node.data, crate::arena::NodeData::DocumentFragment);
                        let tag = if is_fragment {
                            "template"
                        } else {
                            node.tag_name().unwrap_or("")
                        };
                        tag == name
                    }
                    None => continue,
                }
            };
            if tag_matches {
                let target = id;
                self.generate_implied_end_tags(Some(name));
                while let Some(&last) = self.open_elements.last() {
                    let done = last == target;
                    self.stack_pop();
                    if done {
                        break;
                    }
                }
                return;
            }
            let is_special = if code != TAG_UNKNOWN {
                is_special_code(code)
            } else {
                match self.doc.node(id) {
                    Some(node) => {
                        let is_fragment =
                            matches!(node.data, crate::arena::NodeData::DocumentFragment);
                        let tag = if is_fragment {
                            "template"
                        } else {
                            node.tag_name().unwrap_or("")
                        };
                        special_element(tag)
                    }
                    None => false,
                }
            };
            if is_special {
                return;
            }
        }
    }

    /// KYVELIX-W89B: the adoption agency algorithm (html spec 13.2.6.3) —
    /// the "much-feared" misnested-tag fixup that moves content out of
    /// formatting elements closed by a different tag.
    fn adoption_agency(&mut self, name: &str) {
        let mut outer_loop = 0usize;
        while outer_loop < 8 {
            outer_loop += 1;
            // Step 4: the formatting element is the last matching entry on
            // the list of active formatting elements.
            let Some(formatting_element) = self.element_in_afe(name) else {
                self.end_tag_other(name);
                return;
            };
            // KYVELIX-W447A: check the current node before scanning the whole
            // stack — the well-nested case is the common one.
            if self.open_elements.last() == Some(&formatting_element) {
                self.stack_pop();
                self.remove_afe_element(formatting_element);
                return;
            }
            if !self.open_elements.contains(&formatting_element) {
                self.active_formatting.retain(|e| e.element != formatting_element);
                return;
            }
            if !self.has_in_scope(name) {
                return;
            }
            // Step 5: the furthest block is the topmost element below the
            // formatting element that is in the "special" category.
            let afe_index = self
                .open_elements
                .iter()
                .position(|&id| id == formatting_element)
                .unwrap_or(0);
            let mut furthest_block = None;
            for &id in &self.open_elements[afe_index..] {
                let Some(node) = self.doc.node(id) else { continue };
                // html spec: only HTML-namespace elements count as "special".
                // A foreign element sharing a special tag name (an SVG `tr`)
                // is transparent, so the agency takes the "no furthest block"
                // branch (WPT adoption01.dat case 12).
                let html_ns = matches!(node.data, crate::arena::NodeData::DocumentFragment)
                    || node
                        .data
                        .as_element()
                        .map(|e| {
                            e.namespace.as_deref().is_none() || e.namespace.as_deref() == Some(NS_HTML)
                        })
                        .unwrap_or(false);
                let tag = node.tag_name().unwrap_or("");
                if html_ns && special_element(tag) {
                    furthest_block = Some(id);
                    break;
                }
            }
            let Some(furthest_block) = furthest_block else {
                // Step 6: no furthest block — pop up to and including the
                // formatting element and drop it from the list.
                while let Some(last) = self.stack_pop() {
                    if last == formatting_element {
                        break;
                    }
                }
                self.active_formatting.retain(|e| e.element != formatting_element);
                return;
            };
            // Step 7: common ancestor.
            let common_ancestor = self.open_elements[afe_index - 1];
            // Step 8: bookmark.
            let mut bookmark = self
                .active_formatting
                .iter()
                .position(|e| e.element == formatting_element)
                .unwrap_or(0);
            // Step 9: inner loop — clone the formatting elements between the
            // furthest block and the formatting element.
            //
            // html spec: the loop is unbounded; `innerLoopCounter` only guards
            // the list-of-active-formatting-elements cleanup (an entry that
            // survives more than three iterations is dropped so the algorithm
            // always terminates).
            let mut last_node = furthest_block;
            let mut node = furthest_block;
            let mut index = self.open_elements.iter().position(|&id| id == node).unwrap_or(0);
            let mut inner_loop = 0usize;
            let mut bookmark_moved = false;
            loop {
                inner_loop += 1;
                if inner_loop > 64 || index == 0 {
                    break;
                }
                index -= 1;
                node = self.open_elements[index];
                // html spec order: the formatting element check comes first.
                if node == formatting_element {
                    break;
                }
                if inner_loop > 3 {
                    self.active_formatting.retain(|e| e.element != node);
                }
                let in_afe = self.active_formatting.iter().any(|e| e.element == node);
                if !in_afe {
                    self.stack_remove_at(index);
                    continue;
                }
                if !bookmark_moved {
                    bookmark = self
                        .active_formatting
                        .iter()
                        .position(|e| e.element == node)
                        .unwrap_or(0)
                        + 1;
                    bookmark_moved = true;
                }
                let Some(clone) = self.clone_element(node) else { break };
                if let Some(p) = self.active_formatting.iter().position(|e| e.element == node) {
                    self.active_formatting[p].element = clone;
                }
                self.stack_replace_at(index, clone);
                node = clone;
                if let Some(p) = self.doc.parent(last_node) {
                    let _ = self.doc.remove_child(p, last_node);
                }
                let _ = self.doc.append_child(node, last_node);
                last_node = node;
            }
            // Step 10: insert the last node at the appropriate place for the
            // common ancestor — foster-parented when the ancestor is a table
            // element. NOTE: the current node at this point is the furthest
            // block, NOT a table element, so the foster-parenting decision must
            // be driven by the common ancestor itself (WPT adoption01.dat
            // cases 5/10).
            if let Some(p) = self.doc.parent(last_node) {
                let _ = self.doc.remove_child(p, last_node);
            }
            // KYVELIX-W89B: html spec "Let insertionLocation be the appropriate
            // place for inserting a node given commonAncestor. Let (target,
            // refNode) be the ADJUSTED insertion location given
            // insertionLocation." — the adjusted location applies the insertion
            // target redirection map, so in the fragment case the furthest
            // block lands in the context element, not on the synthetic `html`
            // root (WPT adoption01.dat case 17, webkit02.dat cases 11/16/17).
            let adjusted_ancestor = self.insertion_parent(common_ancestor);
            if let Some((parent, ref_child)) = self.appropriate_insertion_location(adjusted_ancestor)
            {
                match ref_child {
                    Some(rc) => {
                        let _ = self.doc.insert_before(parent, last_node, Some(rc));
                    }
                    None => {
                        let _ = self.doc.append_child(parent, last_node);
                    }
                }
            } else {
                let _ = self.doc.append_child(common_ancestor, last_node);
            }
            // Steps 11-13: clone the formatting element and move the furthest
            // block's children into the clone.
            let Some(clone) = self.clone_element(formatting_element) else { return };
            let children: Vec<NodeId> = self
                .doc
                .children(furthest_block)
                .map(|c| c.to_vec())
                .unwrap_or_default();
            for child in children {
                let _ = self.doc.remove_child(furthest_block, child);
                let _ = self.doc.append_child(clone, child);
            }
            let _ = self.doc.append_child(furthest_block, clone);
            // Step 14: replace the formatting element on the list.
            if let Some(p) = self
                .active_formatting
                .iter()
                .position(|e| e.element == formatting_element)
            {
                self.active_formatting.remove(p);
                let at = bookmark.min(self.active_formatting.len());
                self.active_formatting.insert(
                    at,
                    ActiveFormatEntry {
                        element: clone,
                        marker: false,
                        code: tag_code(name),
                    },
                );
            }
            // Step 15: replace the formatting element on the stack.
            if let Some(p) = self.open_elements.iter().position(|&id| id == formatting_element) {
                self.stack_remove_at(p);
            }
            if let Some(p) = self.open_elements.iter().position(|&id| id == furthest_block) {
                self.stack_insert_at(p + 1, clone);
            }
        }
    }

    /// KYVELIX-W89B: html spec "in body" — these start tags close an open
    /// `p` element first (button scope).
    fn closes_p(name: &str) -> bool {
        matches!(
            name,
            "address"
                | "article"
                | "aside"
                | "blockquote"
                | "center"
                | "details"
                | "dir"
                | "div"
                | "dl"
                // KYVELIX-W89B: html spec "in body" — `<dialog>` closes an
                // open `p` (WPT blocks.dat case 12).
                | "dialog"
                | "fieldset"
                | "figcaption"
                | "figure"
                | "footer"
                | "header"
                | "hgroup"
                | "main"
                | "menu"
                | "nav"
                | "ol"
                | "p"
                | "section"
                | "summary"
                | "ul"
                // KYVELIX-W89B: html spec "in body" — `<search>` closes an
                // open `p` (WPT search-element.dat).
                | "search"
                | "h1"
                | "h2"
                | "h3"
                | "h4"
                | "h5"
                | "h6"
                | "pre"
                | "listing"
                | "form"
                | "plaintext"
                | "xmp"
                | "hr"
                | "li"
                | "dd"
                | "dt"
        )
    }

    fn insert_html_element(&mut self) {
        // Only create html element if it doesn't exist
        if self.doc.document_element().is_none() {
            let html = self.doc.create_element("html");
            self.insert_element(html);
        }
        self.set_insertion_mode(InsertionMode::BeforeHead);
    }

    fn insert_head_element(&mut self) {
        // Only create head element if it doesn't exist
        if self.doc.head().is_none() {
            let head = self.doc.create_element("head");
            self.insert_element(head);
        }
        self.set_insertion_mode(InsertionMode::InHead);
    }

    fn insert_body_element(&mut self) {
        // Only create body element if it doesn't exist
        if self.doc.body().is_none() {
            let body = self.doc.create_element("body");
            self.insert_element(body);
        }
        self.set_insertion_mode(InsertionMode::InBody);
    }

    /// KYVELIX-W89B: html spec "reset the insertion mode appropriately" — used
    /// by `</table>`/`</select>`: walk the stack of open elements backwards
    /// and pick the mode implied by the first matching element.
    fn reset_insertion_mode(&mut self) {
        // html spec "reset the insertion mode appropriately". The walk starts
        // at the bottom of the stack and stops at the first element that maps
        // to an insertion mode; `html` maps to "before head" when no head
        // element has been created yet and to "after head" otherwise.
        let mut last = false;
        let mut idx = match self.open_elements.len().checked_sub(1) {
            Some(i) => i,
            None => {
                self.set_insertion_mode(InsertionMode::InBody);
                return;
            }
        };
        loop {
            if idx == 0 {
                last = true;
            }
            let id = self.open_elements[idx];
            // KYVELIX-W89B: html spec "reset the insertion mode appropriately"
            // — in the fragment case the bottommost entry of the stack is the
            // synthetic `html` root, and its name is replaced by the context
            // element's name (the same substitution
            // `reset_insertion_mode_fragment` makes at parse start). Without
            // it a `</table>` inside a `caption`/`table`/`td` context would
            // reset to "before head" and the end-of-file walk would
            // synthesize a head/body pair inside the fragment (WPT
            // tests_innerHTML_1.dat case 19, template.dat cases 115/117).
            if last && self.fragment_context.is_some() {
                let ctx_name = self
                    .fragment_context
                    .and_then(|c| self.doc.node(c))
                    .and_then(|n| n.tag_name())
                    .unwrap_or("div")
                    .to_string();
                self.reset_insertion_mode_fragment(&ctx_name, None);
                return;
            }
            let (is_html_tag, new_mode) = {
                let name = self.stack_tag_ref(id);
                let is_html = name == "html";
                let mode = match name {
                    "td" | "th" if !last => Some(InsertionMode::InCell),
                    "tr" => Some(InsertionMode::InRow),
                    "tbody" | "thead" | "tfoot" => Some(InsertionMode::InTableBody),
                    "caption" => Some(InsertionMode::InCaption),
                    "colgroup" => Some(InsertionMode::InColumnGroup),
                    "table" => Some(InsertionMode::InTable),
                    "template" => self.template_insertion_modes.last().copied(),
                    "head" if !last => Some(InsertionMode::InHead),
                    "body" => Some(InsertionMode::InBody),
                    "frameset" => Some(InsertionMode::InFrameset),
                    _ => None,
                };
                (is_html, mode)
            };
            if is_html_tag {
                return if self.doc.head().is_some() {
                    self.set_insertion_mode(InsertionMode::AfterHead)
                } else {
                    self.set_insertion_mode(InsertionMode::BeforeHead)
                };
            }
            if let Some(mode) = new_mode {
                self.set_insertion_mode(mode);
                return;
            }
            if last {
                self.set_insertion_mode(InsertionMode::InBody);
                return;
            }
            idx -= 1;
        }
    }

    /// KYVELIX-W89B: pop the current node off the stack of open elements.
    fn pop_element_last(&mut self) {
        if self.open_elements.last().is_some() {
            self.stack_pop();
        }
    }

    /// KYVELIX-W89B: whether the current node has the given tag name.
    fn current_is(&self, tag: &str) -> bool {
        if let Some(&raw) = self.open_tags.last() {
            let code = raw & TAG_MASK;
            let target = tag_code(tag);
            if code != TAG_UNKNOWN && target != TAG_UNKNOWN {
                return code == target;
            }
        }
        self.open_elements
            .last()
            .and_then(|&id| self.doc.node(id).and_then(|n| n.tag_name()))
            == Some(tag)
    }

    /// KYVELIX-W447A: true when the current node is an HTML-namespace (or
    /// fragment-root) element with the given compact tag code.
    #[inline]
    fn top_is_html_code(&self, target: u16) -> bool {
        match self.open_tags.last() {
            Some(&raw) => {
                raw & TAG_FOREIGN == 0
                    && raw & TAG_MASK == target
                    && target != TAG_UNKNOWN
            }
            None => false,
        }
    }

    /// KYVELIX-W447A: current stack entry's compact code.
    #[inline]
    fn top_code(&self) -> u16 {
        self.open_tags.last().copied().unwrap_or(TAG_UNKNOWN) & TAG_MASK
    }

    /// KYVELIX-W89B: the tag name of a stack-of-open-elements entry. Template
    /// contents are pushed as DocumentFragment nodes; every scope/table
    /// walk must treat them as the `template` boundary element, otherwise
    /// the walks pop straight through the template (WPT template.dat).
    #[inline]
    fn stack_tag_ref(&self, id: NodeId) -> &str {
        match self.doc.node(id) {
            Some(node) => {
                if matches!(node.data, crate::arena::NodeData::DocumentFragment) {
                    "template"
                } else {
                    node.tag_name().unwrap_or("")
                }
            }
            None => "",
        }
    }
    #[inline]
    fn stack_tag_is(&self, id: NodeId, tag: &str) -> bool {
        self.stack_tag_ref(id) == tag
    }
    #[inline]
    fn stack_tag_is_ci(&self, id: NodeId, tag: &str) -> bool {
        self.stack_tag_ref(id).eq_ignore_ascii_case(tag)
    }
    fn clear_stack_to_table_context(&mut self) {
        while let Some(&last) = self.open_elements.last() {
            let code = self.top_code();
            if matches!(code, TAG_TABLE | TAG_HTML | TAG_TEMPLATE) {
                break;
            }
            self.pop_element(last);
        }
    }

    /// KYVELIX-W89B: html spec "clear the stack back to a table body
    /// context" — pop until the current node is tbody/thead/tfoot/html.
    fn clear_stack_to_table_body_context(&mut self) {
        while let Some(&last) = self.open_elements.last() {
            let code = self.top_code();
            if matches!(code, TAG_TBODY | TAG_THEAD | TAG_TFOOT | TAG_HTML | TAG_TEMPLATE) {
                break;
            }
            self.pop_element(last);
        }
    }

    /// KYVELIX-W89B: html spec "clear the stack back to a table row
    /// context" — pop until the current node is tr/html (or a template).
    fn clear_stack_to_table_row_context(&mut self) {
        while let Some(&last) = self.open_elements.last() {
            let code = self.top_code();
            if matches!(code, TAG_TR | TAG_HTML | TAG_TEMPLATE) {
                break;
            }
            self.pop_element(last);
        }
    }

    /// KYVELIX-W89B: html spec "has an element in table scope" — like the
    /// default scope but the boundary set also contains
    /// table/tbody/tfoot/thead/tr (html5lib `variant="table"`).
    /// KYVELIX-W89B: html spec "has an element in table scope" — the scope is
    /// ONLY html/table/template (NOT the default scope list). Using the
    /// default scope here made every MathML/SVG integration point (desc,
    /// title, foreignObject, mi, …) terminate the walk, so `<td>` inside
    /// `<svg><desc>` no longer closed the open cell (WPT tables01.dat case 16,
    /// pending-spec-changes.dat case 2).
    fn has_in_table_scope(&mut self, tag: &str) -> bool {
        // html spec "has an element in table scope": the boundary set is
        // html/table/template in the HTML namespace only.
        self.scope_query(ScopeKind::Table, tag)
    }

    /// KYVELIX-W89B: html spec "in table" — the "table voodoo": process the
    /// token with the "in body" rules while foster parenting is enabled, so
    /// the element lands immediately BEFORE the table instead of inside it.
    /// KYVELIX-W152A: html spec "process the token using the rules for the 'in
/// table' insertion mode", as reached from "in row"/"in table body".
///
/// html5lib implements this by calling the "in table" phase's method without
/// reassigning `parser.phase`, so the insertion mode survives the dispatch
/// unless the "in table" rules themselves change it. This parser dispatches
/// on `self.mode`, so the mode is switched for the duration of `f` and
/// restored afterwards — but only when the epoch proves the "in table" rules
/// left it alone. A nested `<table>` legitimately ends back in "in table"
/// (the "in table" `<table>` rule pops to the table context and the "in
/// body" `<table>` rule re-enters "in table"), so comparing the resulting
/// mode is not enough (WPT tricky01.dat case 7).
fn dispatch_in_table<T>(&mut self, origin: InsertionMode, f: impl FnOnce(&mut Self) -> T) -> T {
        let saved_origin = self.dispatch_origin;
        if self.dispatch_origin.is_none() {
            self.dispatch_origin = Some(origin);
        }
        self.set_insertion_mode(InsertionMode::InTable);
        let epoch = self.mode_epoch;
        let out = f(self);
        if self.mode_epoch == epoch {
            self.set_insertion_mode(origin);
        }
        self.dispatch_origin = saved_origin;
        out
    }

    fn table_voodoo_start_tag(&mut self, name: IName, attrs: AttrList, self_closing: bool) {
        let saved = self.foster_parenting;
        self.foster_parenting = true;
        self.handle_in_body_start_tag(name, attrs, self_closing);
        self.foster_parenting = saved;
    }

    fn current_insertion_mode(&self) -> InsertionMode {
        self.mode
    }

    fn set_insertion_mode(&mut self, mode: InsertionMode) {
        self.mode = mode;
        self.mode_epoch = self.mode_epoch.wrapping_add(1);
    }

    fn consume_char(&mut self) -> char {
        let c = self.input[self.pos..].chars().next().unwrap_or('\0');
        self.pos += c.len_utf8();
        c
    }

    fn peek(&self) -> Option<char> {
        self.input[self.pos..].chars().next()
    }

    fn consume_if(&mut self, s: &str) -> bool {
        if self.input[self.pos..].starts_with(s) {
            self.pos += s.len();
            true
        } else {
            false
        }
    }

    /// KYVELIX-W89A: whether the next `word.len()` characters of the input are
    /// an ASCII case-insensitive match for `word` (html spec "ASCII
    /// case-insensitive match for the word ...").
    fn matches_word_ci(&self, word: &str) -> bool {
        let bytes = word.as_bytes();
        if self.pos + bytes.len() > self.input.len() {
            return false;
        }
        self.input[self.pos..self.pos + bytes.len()]
            .eq_ignore_ascii_case(word)
    }

    /// KYVELIX-W89B: html spec "bogus DOCTYPE state" — consume everything up
    /// to and including the `>` that ends the DOCTYPE (or EOF).
    fn bogus_doctype_to_end(&mut self) {
        while let Some(c) = self.peek() {
            self.consume_char();
            if c == '>' {
                break;
            }
        }
    }

    /// KYVELIX-W89B: consume a quoted string (doctype identifiers).
    fn consume_quoted(&mut self) -> String {
        let q = self.peek();
        if q == Some('"') || q == Some('\'') {
            self.consume_char();
        }
        let mut s = String::new();
        while let Some(c) = self.peek() {
            if Some(c) == q && q.is_some() {
                self.consume_char();
                break;
            }
            if c == '>' && q.is_none() {
                break;
            }
            s.push(self.consume_char());
        }
        s
    }

    fn eof(&self) -> bool {
        self.pos >= self.input.len()
    }

    /// KYVELIX-W435A: consume a character reference at the current position
    /// (which must be `&`) and append its decoded characters to `out`.
    /// Returns false (position restored) when the `&` stays literal.
    /// Allocation-free except for the caller's output buffer.
    fn consume_char_ref_into(&mut self, in_attribute: bool, out: &mut String) -> bool {
        let bytes = self.input.as_bytes();
        let len = bytes.len();
        let save = self.pos;
        if save >= len || bytes[save] != b'&' {
            return false;
        }
        let mut p = save + 1;
        if p < len && bytes[p] == b'#' {
            p += 1;
            let hex = p < len && (bytes[p] == b'x' || bytes[p] == b'X');
            if hex {
                p += 1;
            }
            let digits_start = p;
            let mut code: u32 = 0;
            let mut overflow = false;
            while p < len {
                let b = bytes[p];
                let d = if hex {
                    match b {
                        b'0'..=b'9' => Some((b - b'0') as u32),
                        b'a'..=b'f' => Some((b - b'a' + 10) as u32),
                        b'A'..=b'F' => Some((b - b'A' + 10) as u32),
                        _ => None,
                    }
                } else if b.is_ascii_digit() {
                    Some((b - b'0') as u32)
                } else {
                    None
                };
                let Some(d) = d else { break };
                let radix = if hex { 16 } else { 10 };
                match code.checked_mul(radix).and_then(|v| v.checked_add(d)) {
                    Some(v) => code = v,
                    None => overflow = true,
                }
                p += 1;
            }
            if p == digits_start {
                self.pos = save;
                return false;
            }
            if p < len && bytes[p] == b';' {
                p += 1;
            }
            self.pos = p;
            if overflow {
                out.push('\u{FFFD}');
            } else {
                out.push(numeric_ref_char(code));
            }
            return true;
        }
        // Named reference: longest match over the spec table.
        let start = p;
        let mut run_len = 0usize;
        while p < len && run_len < 32 && bytes[p].is_ascii_alphanumeric() {
            p += 1;
            run_len += 1;
        }
        if run_len == 0 {
            self.pos = save;
            return false;
        }
        let run = &self.input[start..start + run_len];
        let mut buf = [0u8; 36];
        for i in (1..=run_len).rev() {
            let prefix = &run[..i];
            if start + i < len && bytes[start + i] == b';' {
                buf[..i].copy_from_slice(&prefix.as_bytes()[..i]);
                buf[i] = b';';
                // SAFETY: ASCII alphanumeric bytes + ';'.
                let key = unsafe { std::str::from_utf8_unchecked(&buf[..i + 1]) };
                if let Some(v) = lookup_named_entity(key) {
                    self.pos = start + i + 1;
                    out.push_str(v);
                    return true;
                }
            }
            if let Some(v) = lookup_named_entity(prefix) {
                if in_attribute {
                    let next = bytes.get(start + i).copied();
                    if matches!(next, Some(b'='))
                        || next.map(|c| c.is_ascii_alphanumeric()).unwrap_or(false)
                    {
                        continue;
                    }
                }
                self.pos = start + i;
                out.push_str(v);
                return true;
            }
        }
        self.pos = save;
        false
    }
}

/// KYVELIX-W89B: html spec "adjust SVG tag names" — re-case the element
/// names the spec table lists, for elements created in `ns`.
fn adjust_foreign_tag_name(ns: Option<&str>, name: &str) -> String {
    let Some(ns) = ns else { return name.to_string() };
    let table = match ns {
        NS_SVG => SVG_TAG_ADJUST,
        _ => return name.to_string(),
    };
    if let Some((_, fixed)) = table.iter().find(|(k, _)| *k == name) {
        return (*fixed).to_string();
    }
    name.to_string()
}

/// KYVELIX-W89B: html spec "adjust foreign attributes" — re-case the
/// attribute names the spec tables list, for elements created in `ns`.
fn adjust_foreign_attr_name<'a>(ns: Option<&str>, name: &'a str) -> std::borrow::Cow<'a, str> {
    use std::borrow::Cow;
    let Some(ns) = ns else { return Cow::Borrowed(name) };
    let table = match ns {
        NS_SVG => SVG_ATTR_ADJUST,
        NS_MATH => MATHML_ATTR_ADJUST,
        _ => return Cow::Borrowed(name),
    };
    if let Some((_, fixed)) = table.iter().find(|(k, _)| *k == name) {
        return Cow::Borrowed(fixed);
    }
    Cow::Borrowed(name)
}

/// KYVELIX-W89B: true when an element is an HTML integration point (html spec
/// "the rules for parsing tokens in foreign content"): MathML
/// `annotation-xml` whose `encoding` attribute is `text/html` or
/// `application/xhtml+xml`, or SVG `foreignObject`/`desc`/`title`.
fn is_html_integration_point(node: &crate::node::Node) -> bool {
    let Some(el) = node.data.as_element() else { return false };
    match el.namespace.as_deref() {
        Some(NS_MATH) => {
            if node.tag_name() != Some("annotation-xml") {
                return false;
            }
            match node.get_attr("encoding") {
                Some(v) => {
                    // KYVELIX-W400A: no lowercase allocation on every check.
                    v.eq_ignore_ascii_case("text/html")
                        || v.eq_ignore_ascii_case("application/xhtml+xml")
                }
                None => false,
            }
        }
        // SVG tags keep their camelCase spelling (foreignObject), so the
        // comparison must use the adjusted name.
        Some(NS_SVG) => matches!(node.tag_name(), Some("foreignObject") | Some("desc") | Some("title")),
        _ => false,
    }
}

/// KYVELIX-W89B: true when an element is a MathML text integration point
/// (mi/mo/mn/ms/mtext).
fn is_mathml_text_integration_point(node: &crate::node::Node) -> bool {
    node.data.as_element().and_then(|e| e.namespace.as_deref()) == Some(NS_MATH)
        && matches!(
            node.tag_name(),
            Some("mi") | Some("mo") | Some("mn") | Some("ms") | Some("mtext")
        )
}

/// KYVELIX-W89B: look up a named character reference (name without the
/// leading `&`, trailing `;` included when the table entry has one).
fn lookup_named_entity(name: &str) -> Option<&'static str> {
    crate::entities::NAMED_ENTITIES_FULL
        .binary_search_by(|(k, _)| (*k).cmp(name))
        .ok()
        .map(|i| crate::entities::NAMED_ENTITIES_FULL[i].1)
}

/// KYVELIX-W89B: resolve a numeric character reference code per html spec
/// "character reference code": NUL, surrogates and out-of-range become
/// U+FFFD; 0x80-0x9F map through the Windows-1252 table.
fn numeric_ref_char(code: u32) -> char {
    if code == 0 || code > 0x10_FFFF || (0xD800..=0xDFFF).contains(&code) {
        return '\u{FFFD}';
    }
    let win1252 = match code {
        0x80 => Some('\u{20AC}'), 0x82 => Some('\u{201A}'), 0x83 => Some('\u{0192}'),
        0x84 => Some('\u{201E}'), 0x85 => Some('\u{2026}'), 0x86 => Some('\u{2020}'),
        0x87 => Some('\u{2021}'), 0x88 => Some('\u{02C6}'), 0x89 => Some('\u{2030}'),
        0x8A => Some('\u{0160}'), 0x8B => Some('\u{2039}'), 0x8C => Some('\u{0152}'),
        0x8E => Some('\u{017D}'), 0x91 => Some('\u{2018}'), 0x92 => Some('\u{2019}'),
        0x93 => Some('\u{201C}'), 0x94 => Some('\u{201D}'), 0x95 => Some('\u{2022}'),
        0x96 => Some('\u{2013}'), 0x97 => Some('\u{2014}'), 0x98 => Some('\u{02DC}'),
        0x99 => Some('\u{2122}'), 0x9A => Some('\u{0161}'), 0x9B => Some('\u{203A}'),
        0x9C => Some('\u{0153}'), 0x9E => Some('\u{017E}'), 0x9F => Some('\u{0178}'),
        _ => None,
    };
    if let Some(c) = win1252 {
        return c;
    }
    char::from_u32(code).unwrap_or('\u{FFFD}')
}

// ---------------------------------------------------------------------
// KYVELIX-W197A: white-box tests for the incremental scope cache.
//
// `SCOPE_AUDIT_ENABLED` makes `process_token` re-derive every cached scope
// answer with the reference walk after EVERY token, so any drift between the
// incremental cache and the walk panics at the exact token that caused it.
// That is the safety net for the O(1) update rules in `stack_push` /
// `stack_pop` / `stack_truncate` and for the epoch bump on the non-LIFO
// stack edits.
// ---------------------------------------------------------------------
#[cfg(test)]
mod w197a_scope_cache_tests {
    use super::*;

    /// Corpus chosen to hit every scope predicate, every boundary element in
    /// every boundary set, and every non-LIFO `open_elements` mutation site
    /// (template contents, `</form>` via the form pointer, the adoption
    /// agency's mid-stack remove/replace/insert, `<head>` re-open).
    fn corpus() -> Vec<&'static str> {
        vec![
            "",
            "<p>a",
            "<div>a</div>",
            "<p><div>a",
            "<p><div><p>b",
            "<ul><li>a<li>b</ul>",
            "<ol><li>a</ol>",
            "<dl><dt>a<dd>b</dl>",
            "<table><tr><td>a<td>b</table>",
            "<table><tbody><tr><td>a</table>",
            "<table><caption>a<tr><td>b</table>",
            "<table><td>a",
            "<select><option>a<option>b</select>",
            "<button>a<div>b",
            "<ruby>a<rt>b</ruby>",
            "<template><td>a</template>",
            "<template><div><td>a</template>",
            "<form><div></form>",
            "<form><table><tr><td></form>",
            "<svg><desc><td>a</desc></svg>",
            "<svg><foreignObject><div>a</foreignObject></svg>",
            "<math><mi><td>a</mi></math>",
            "<math><annotation-xml><td>a</annotation-xml></math>",
            "<a><div><a>b",
            "<nobr><div><nobr>b",
            "<b><i><div><b>x</i></b>",
            "<font><table><td><font>x",
            "<body><table><tbody><tr><td><table><td>x",
            "<p><table><td>a",
            "<li><table><td>a",
            "<td><table><td>a",
            "<html><head></head><body><p>x",
            "<!doctype html><html><head><title>t</title><body><p>a<div>b",
            "<pre>a</pre><p>b",
            "<textarea>a</textarea><p>b",
            "<object><param><p>a",
            "<marquee><p>a",
            "<applet><p>a",
            "<caption><p>a",
            "<h1><h2><p>a",
            "<address><p>a",
            "<div><span><b><p>a",
            "<template><template><td>a</template></template>",
            "<table><template><td>a</template></table>",
        ]
    }

    #[test]
    fn w197a_scope_cache_matches_reference_walk_on_corpus() {
        SCOPE_AUDIT_ENABLED.store(true, std::sync::atomic::Ordering::Relaxed);
        let mut ok = 0usize;
        for html in corpus() {
            // A panic inside the audit names the document, so re-run each
            // snippet with its own assertion frame.
            let result = std::panic::catch_unwind(|| {
                let _ = parse_html(html);
                let _ = parse_html_fragment(html, "div");
            });
            assert!(result.is_ok(), "KYVELIX-W197A audit failed on {:?}", html);
            ok += 1;
        }
        SCOPE_AUDIT_ENABLED.store(false, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(ok, corpus().len());
    }

    /// Same corpus, but the audit is driven through the FRAGMENT parser too,
    /// where the stack starts with a synthetic `html` root and every
    /// insertion is redirected to the context element.
    #[test]
    fn w197a_scope_cache_matches_reference_walk_fragment_contexts() {
        SCOPE_AUDIT_ENABLED.store(true, std::sync::atomic::Ordering::Relaxed);
        for ctx in ["div", "td", "template", "table", "p", "select"] {
            for html in corpus() {
                let result = std::panic::catch_unwind(|| {
                    let _ = parse_html_fragment(html, ctx);
                });
                assert!(
                    result.is_ok(),
                    "KYVELIX-W197A audit failed on ctx={} html={:?}",
                    ctx,
                    html
                );
            }
        }
        SCOPE_AUDIT_ENABLED.store(false, std::sync::atomic::Ordering::Relaxed);
    }

    /// The cache must survive a stack that grows and shrinks around every
    /// boundary element, so drive push/pop/remove/insert directly and check
    /// the answer after each step against the reference walk.
    #[test]
    fn w197a_scope_cache_survives_manual_stack_edits() {
        let mut p = HtmlParser::new("");
        // Build a stack: html > body > table > tbody > tr > td > p > div
        let tags = [
            "html",
            "body",
            "table",
            "tbody",
            "tr",
            "td",
            "p",
            "div",
            "button",
            "svg",
            "desc",
            "li",
            "ul",
        ];
        let mut ids = Vec::new();
        for t in tags {
            let id = p.doc.create_element(t);
            ids.push(id);
            p.stack_push(id);
        }
        for kind in ScopeKind::ALL {
            for tag in ["p", "td", "li", "button", "table", "div", "tr", "html"] {
                assert_eq!(
                    p.scope_query(kind, tag),
                    p.scope_walk(kind, ScopeTarget::Tag(tag)),
                    "after full push: kind={:?} tag={}",
                    kind,
                    tag
                );
            }
        }
        // Pop everything one at a time, checking after each pop.
        while p.stack_pop().is_some() {
            for kind in ScopeKind::ALL {
                for tag in ["p", "td", "li", "button", "table", "div"] {
                    assert_eq!(
                        p.scope_query(kind, tag),
                        p.scope_walk(kind, ScopeTarget::Tag(tag)),
                        "after pop to depth {}: kind={:?} tag={}",
                        p.open_elements.len(),
                        kind,
                        tag
                    );
                }
            }
        }
        // Re-push, then do non-LIFO edits (mid-stack remove, in-place
        // replace, mid-stack insert) and check after each one.
        for t in tags {
            let id = p.doc.create_element(t);
            ids.push(id);
            p.stack_push(id);
        }
        let mid = p.open_elements.len() / 2;
        let removed = p.stack_remove_at(mid);
        assert!(!p.open_elements.contains(&removed));
        for kind in ScopeKind::ALL {
            for tag in ["p", "td", "li", "button", "table", "div"] {
                assert_eq!(
                    p.scope_query(kind, tag),
                    p.scope_walk(kind, ScopeTarget::Tag(tag)),
                    "after mid-stack remove: kind={:?} tag={}",
                    kind,
                    tag
                );
            }
        }
        let fresh = p.doc.create_element("caption");
        p.stack_replace_at(2, fresh);
        for kind in ScopeKind::ALL {
            for tag in ["p", "caption", "td", "table"] {
                assert_eq!(
                    p.scope_query(kind, tag),
                    p.scope_walk(kind, ScopeTarget::Tag(tag)),
                    "after in-place replace: kind={:?} tag={}",
                    kind,
                    tag
                );
            }
        }
        let ins = p.doc.create_element("object");
        p.stack_insert_at(3, ins);
        for kind in ScopeKind::ALL {
            for tag in ["p", "object", "td", "table"] {
                assert_eq!(
                    p.scope_query(kind, tag),
                    p.scope_walk(kind, ScopeTarget::Tag(tag)),
                    "after mid-stack insert: kind={:?} tag={}",
                    kind,
                    tag
                );
            }
        }
        // Truncate back down.
        p.stack_truncate(4);
        for kind in ScopeKind::ALL {
            for tag in ["p", "td", "table", "html"] {
                assert_eq!(
                    p.scope_query(kind, tag),
                    p.scope_walk(kind, ScopeTarget::Tag(tag)),
                    "after truncate: kind={:?} tag={}",
                    kind,
                    tag
                );
            }
        }
    }

    /// The node-identity walk (`</form>`) must agree with the tag walk for
    /// the same element while nothing boundaries them, and must stop at a
    /// boundary just like the tag walk does.
    #[test]
    fn w197a_scope_node_target_matches_tag_target() {
        let mut p = HtmlParser::new("");
        let html = p.doc.create_element("html");
        let body = p.doc.create_element("body");
        let table = p.doc.create_element("table");
        let form = p.doc.create_element("form");
        let div = p.doc.create_element("div");

        // html > body > table > form > div — the form sits ABOVE the
        // boundary, so both walks find it.
        for id in [html, body, table, form, div] {
            p.stack_push(id);
        }
        assert!(p.has_in_scope_node(form));
        assert!(p.has_in_scope("form"));

        // html > body > form > table > div — the boundary is above the form,
        // so BOTH walks miss it (the node-identity check only wins when the
        // node is reached before a boundary).
        p.stack_truncate(0);
        for id in [html, body, form, table, div] {
            p.stack_push(id);
        }
        assert!(!p.has_in_scope("form"));
        assert!(!p.has_in_scope_node(form));

        // Topmost entry: always findable, whatever sits above it.
        p.stack_truncate(0);
        for id in [html, body, form] {
            p.stack_push(id);
        }
        assert!(p.has_in_scope_node(form));
        assert!(p.has_in_scope("form"));

        // A template's contents fragment is a boundary for both.
        let frag = p.doc.create_fragment();
        p.stack_push(frag);
        assert!(!p.has_in_scope_node(form));
        assert!(!p.has_in_scope("form"));
    }
}
