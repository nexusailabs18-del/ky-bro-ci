//! KYVELIX-WKA16 — bounded, layout-free **stylesheet visibility plan** for
//! extraction mode.
//!
//! Extraction mode must know which subtrees a page's CSS hides without running
//! the cascade over every property or laying anything out (the W434 resource
//! policy forbids fetching stylesheets, and the no-render directive forbids
//! full layout). [`crate::scrape::scan_visibility_rules_with`] already finds
//! the rules that *declare* `display` / `visibility` / `content-visibility`
//! cheaply; this module is the missing second half: it evaluates those rules
//! against a real [`dom::Document`], honours specificity / source order /
//! `!important` / the inline `style` attribute, and returns the per-element
//! decisions.
//!
//! Semantics implemented (Chrome 131):
//!
//! * `display: none` — the element and its subtree generate no boxes;
//! * `visibility: hidden | collapse` — the element's own text is not rendered
//!   while a descendant `visibility: visible` still is (the plan reports the
//!   per-element winner, so a descendant resolves independently);
//! * `content-visibility: hidden` — the element's *contents* are skipped (the
//!   element's own box stays), which for text extraction is equivalent to
//!   dropping the subtree; [`HiddenPlan::apply_to_inline_style`] encodes it as
//!   `display: none` for the downstream inline-only reader;
//! * `!important` beats normal declarations regardless of order, author
//!   `!important` beats an inline normal declaration, and an inline
//!   `!important` beats everything.
//!
//! Cost shape: zero stylesheet parsing when no sheet mentions a hiding
//! property ([`sheet_may_hide`] is a single byte pass, the W423A/W467A fast
//! path), a byte-level rule scan otherwise, and one selector match per
//! *candidate* (rules are bucketed by the rightmost compound's id / class /
//! tag; attribute-only and universal rules are consulted for every element).
//!
//! Not implemented here on purpose: `.sr-only` / `clip` / off-screen
//! positioning are *rendered* by Chrome, so dropping them would diverge from
//! `innerText`; `[hidden]` and `aria-hidden` are attribute signals resolved by
//! `dom` without a stylesheet (`inline_visibility` / `extract_ua_hidden`).

use dom::node::NodeId;
use dom::Document;
use std::collections::HashMap;

use crate::scrape::{scan_visibility_rules_with, VisDecl, VisScanOptions, VisSubject};

/// Sheets considered per document.
pub const MAX_SHEETS: usize = 16;
/// Total CSS bytes considered per document.
pub const MAX_CSS_BYTES: usize = 512 * 1024;
/// Compiled rules considered per document.
pub const MAX_RULES: usize = 8_192;

/// One element's resolved hiding state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HiddenNode {
    pub node: NodeId,
    /// `display: none` won for this element.
    pub display_none: bool,
    /// `visibility: hidden | collapse` won for this element.
    pub visibility_hidden: bool,
    /// `content-visibility: hidden` won for this element.
    pub content_visibility_hidden: bool,
}

impl HiddenNode {
    /// True when the element's *subtree* must not contribute text.
    pub fn prunes_subtree(&self) -> bool {
        self.display_none || self.content_visibility_hidden
    }
}

/// Result of [`build`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HiddenPlan {
    /// One entry per element with a winning hiding declaration, in `NodeId`
    /// order. Elements that resolve visible are absent.
    pub nodes: Vec<HiddenNode>,
    /// Elements whose winning `visibility` is `visible` while some rule also
    /// sets `visibility` (the descendant-override case). Needed by
    /// [`HiddenPlan::apply_to_inline_style`], which must re-state
    /// `visibility: visible` so the inline-only reader's
    /// nearest-explicit-declaration rule keeps them visible under a hidden
    /// ancestor.
    pub visibility_visible: Vec<NodeId>,
    /// Sheets actually scanned (bounded by [`MAX_SHEETS`]).
    pub sheets_scanned: usize,
    /// CSS bytes actually scanned (bounded by [`MAX_CSS_BYTES`]).
    pub bytes_scanned: usize,
    /// Rules compiled from those sheets (bounded by [`MAX_RULES`]).
    pub rules: usize,
    /// True when no sheet could hide anything: no stylesheet was parsed at
    /// all (the fast path for pages without hiding rules).
    pub fast_path: bool,
    /// A sheet contained CSS nesting / an unknown at-rule block, so rules
    /// inside it were resolved with the full parser or skipped.
    pub nested_unresolved: bool,
    /// A bound was hit (more sheets/bytes/rules than the plan considers).
    pub capped: bool,
}

impl HiddenPlan {
    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    /// Number of elements whose subtree is pruned.
    pub fn pruned_subtrees(&self) -> usize {
        self.nodes.iter().filter(|n| n.prunes_subtree()).count()
    }

    pub fn visibility_hidden_count(&self) -> usize {
        self.nodes.iter().filter(|n| n.visibility_hidden).count()
    }

    /// Write the plan into each element's `style` attribute as synthetic
    /// declarations (`display:none` / `visibility:hidden`), the encoding the
    /// dom inline-only visibility reader (`inline_visibility`,
    /// `is_inline_hidden_subtree`) already understands. Returns the number of
    /// attributes changed.
    ///
    /// Runs as a separate phase, so the written declarations can never
    /// influence the selector matching that produced the plan.
    pub fn apply_to_inline_style(&self, doc: &mut Document) -> usize {
        let mut changed = 0usize;
        for id in &self.visibility_visible {
            let Some(node) = doc.node_mut(*id) else { continue };
            let existing = node
                .data
                .as_element()
                .and_then(|e| e.get_attr("style"))
                .unwrap_or("")
                .to_string();
            if !existing.contains("visibility:visible") {
                let style = if existing.is_empty() {
                    "visibility:visible".to_string()
                } else {
                    format!("{existing};visibility:visible")
                };
                node.set_attr("style", &style);
            }
        }
        for n in &self.nodes {
            if !(n.prunes_subtree() || n.visibility_hidden) {
                continue;
            }
            let Some(node) = doc.node(n.node) else { continue };
            let Some(el) = node.data.as_element() else {
                continue;
            };
            let existing = el.get_attr("style").unwrap_or("").to_string();
            let mut style = existing;
            // `content-visibility: hidden` keeps the element's own box but
            // drops its contents, so the text-equivalent encoding is
            // `display: none` on the element (the dom reader has no
            // content-visibility notion).
            if n.prunes_subtree() {
                style.push_str(";display:none");
            }
            if n.visibility_hidden {
                style.push_str(";visibility:hidden");
            }
            if let Some(node) = doc.node_mut(n.node) {
                node.set_attr("style", &style);
                changed += 1;
            }
        }
        changed
    }
}

/// Cheap pre-scan: could this CSS text hide anything at all?
///
/// A single case-insensitive byte pass for `display` / `visibility`
/// (`content-visibility` contains `visibility`). A sheet that fails this can
/// never contribute a hiding rule, so [`build`] skips it entirely — the fast
/// path for pages with no hiding rules.
pub fn sheet_may_hide(css: &str) -> bool {
    let b = css.as_bytes();
    if b.len() < 7 {
        return false;
    }
    let mut i = 0usize;
    while i + 7 <= b.len() {
        let c = b[i];
        if (c == b'v' || c == b'V')
            && i + 10 <= b.len()
            && b[i..i + 10].eq_ignore_ascii_case(b"visibility")
        {
            return true;
        }
        if (c == b'd' || c == b'D') && b[i..i + 7].eq_ignore_ascii_case(b"display") {
            return true;
        }
        i += 1;
    }
    false
}

/// Cascade key: `!important`, then specificity, then source order.
type Key = (bool, (u32, u32, u32), u32);

fn wins(prev: Option<&(Key, String)>, key: Key) -> bool {
    match prev {
        None => true,
        Some((p, _)) => key > *p,
    }
}

/// One selector of a hiding rule, pre-parsed.
struct Compiled<'a> {
    selector: crate::Selector,
    key: Key,
    display: Option<&'a str>,
    display_important: bool,
    visibility: Option<&'a str>,
    visibility_important: bool,
    content_visibility: Option<&'a str>,
}

impl Compiled<'_> {
    fn hides_any(&self) -> bool {
        self.display.is_some() || self.visibility.is_some() || self.content_visibility.is_some()
    }
}

/// Which bucket a rule is filed under: the rightmost compound's strongest
/// necessary condition (`id > class > tag > attr/universal`).
enum Bucket<'a> {
    Id(&'a str),
    Class(&'a str),
    Tag(&'a str),
    Any,
}

fn bucket_of<'a>(sel: VisSubject<'a>) -> Bucket<'a> {
    match sel {
        VisSubject::Id(v) => Bucket::Id(v),
        VisSubject::Class(v) => Bucket::Class(v),
        VisSubject::Tag(v) => Bucket::Tag(v),
        VisSubject::Attr { .. } | VisSubject::Any => Bucket::Any,
    }
}

fn decl<'a>(d: &Option<VisDecl<'a>>) -> (Option<&'a str>, bool) {
    match d {
        Some(d) => (Some(d.value), d.important),
        None => (None, false),
    }
}

/// Build the visibility plan for `doc` from `sheets` under `opts`.
///
/// `sheets` are same-document sheet texts: `<style>` contents and any sheet an
/// earlier phase already fetched. External sheets that were **not** fetched
/// cannot be represented — the caller keeps its "CSS visibility unresolved"
/// flag for those (W431A `css_visibility_unresolved`).
pub fn build(doc: &Document, sheets: &[String], opts: &VisScanOptions<'_>) -> HiddenPlan {
    let mut plan = HiddenPlan::default();
    let mut compiled: Vec<Compiled<'_>> = Vec::new();
    let mut by_id: HashMap<&str, Vec<u32>> = HashMap::new();
    let mut by_class: HashMap<&str, Vec<u32>> = HashMap::new();
    let mut by_tag: HashMap<&str, Vec<u32>> = HashMap::new();
    let mut any_rules: Vec<u32> = Vec::new();
    let mut order = 0u32;
    let mut any_scanned = false;

    for raw in sheets {
        if plan.sheets_scanned >= MAX_SHEETS || plan.bytes_scanned >= MAX_CSS_BYTES {
            plan.capped = true;
            break;
        }
        if raw.is_empty() || !sheet_may_hide(raw) {
            continue;
        }
        plan.sheets_scanned += 1;
        plan.bytes_scanned += raw.len();
        any_scanned = true;
        let res = scan_visibility_rules_with(raw, opts);
        if res.nested_unresolved {
            plan.nested_unresolved = true;
        }
        for rule in &res.rules {
            for sel in &rule.selectors {
                if compiled.len() >= MAX_RULES {
                    plan.capped = true;
                    break;
                }
                let Ok(parsed) = crate::parse_selector(sel.selector) else {
                    continue;
                };
                let (display, display_important) = decl(&rule.display);
                let (visibility, visibility_important) = decl(&rule.visibility);
                let (content_visibility, _) = decl(&rule.content_visibility);
                let entry = Compiled {
                    key: (false, parsed.specificity(), order),
                    selector: parsed,
                    display,
                    display_important,
                    visibility,
                    visibility_important,
                    content_visibility,
                };
                order = order.wrapping_add(1);
                if !entry.hides_any() {
                    continue;
                }
                let idx = compiled.len() as u32;
                match bucket_of(sel.subject) {
                    Bucket::Id(v) => by_id.entry(v).or_default().push(idx),
                    Bucket::Class(v) => by_class.entry(v).or_default().push(idx),
                    Bucket::Tag(v) => by_tag.entry(v).or_default().push(idx),
                    Bucket::Any => any_rules.push(idx),
                }
                compiled.push(entry);
            }
        }
    }
    plan.rules = compiled.len();
    if !any_scanned {
        plan.fast_path = true;
        return plan;
    }
    if compiled.is_empty() {
        return plan;
    }

    let mut cands: Vec<u32> = Vec::new();
    let mut auth: HashMap<u8, (Key, String)> = HashMap::new();
    let len = doc.arena.len();
    plan.nodes.reserve(len.min(1024));
    for i in 0..len {
        let id = NodeId::new(i as u32);
        let Some(node) = doc.node(id) else { continue };
        if !node.is_element() {
            continue;
        }
        let Some(el) = node.data.as_element() else {
            continue;
        };
        cands.clear();
        cands.extend_from_slice(&any_rules);
        if let Some(v) = el.get_attr("id") {
            if let Some(list) = by_id.get(v) {
                cands.extend_from_slice(list);
            }
        }
        let tag = el.tag_name.as_str();
        if let Some(list) = by_tag.get(tag) {
            cands.extend_from_slice(list);
        }
        if let Some(cls) = el.get_attr("class") {
            for c in cls.split_whitespace() {
                if let Some(list) = by_class.get(c) {
                    cands.extend_from_slice(list);
                }
            }
        }
        if cands.is_empty() {
            continue;
        }
        cands.sort_unstable();
        cands.dedup();
        auth.clear();
        for &ci in cands.iter() {
            let r = &compiled[ci as usize];
            if !r.selector.matches(doc, id) {
                continue;
            }
            let spec = r.key.1;
            let ord = r.key.2;
            if let Some(v) = r.display {
                let key = (r.display_important, spec, ord);
                if wins(auth.get(&0), key) {
                    auth.insert(0, (key, v.to_string()));
                }
            }
            if let Some(v) = r.visibility {
                let key = (r.visibility_important, spec, ord);
                if wins(auth.get(&1), key) {
                    auth.insert(1, (key, v.to_string()));
                }
            }
            if let Some(v) = r.content_visibility {
                let key = (false, spec, ord);
                if wins(auth.get(&2), key) {
                    auth.insert(2, (key, v.to_string()));
                }
            }
        }
        if auth.is_empty() {
            continue;
        }
        // Inline `style` overlay: a normal inline declaration beats an author
        // normal declaration but loses to an author `!important`; an inline
        // `!important` beats everything.
        if let Some(style) = el.get_attr("style") {
            if !style.is_empty() {
                for d in crate::parse_declarations(style) {
                    let prop = d.property.trim();
                    let slot = if prop.eq_ignore_ascii_case("display") {
                        0u8
                    } else if prop.eq_ignore_ascii_case("visibility") {
                        1u8
                    } else if prop.eq_ignore_ascii_case("content-visibility") {
                        2u8
                    } else {
                        continue;
                    };
                    let key: Key = (d.important, (u32::MAX, u32::MAX, u32::MAX), u32::MAX);
                    let applies = match (d.important, auth.get(&slot)) {
                        (true, _) => true,
                        (false, Some((k, _))) => !k.0,
                        (false, None) => true,
                    };
                    if applies {
                        auth.insert(slot, (key, d.value.trim().to_string()));
                    }
                }
            }
        }
        let display_none = auth
            .get(&0)
            .is_some_and(|(_, v)| v.eq_ignore_ascii_case("none"));
        let visibility_hidden = auth.get(&1).is_some_and(|(_, v)| {
            v.eq_ignore_ascii_case("hidden") || v.eq_ignore_ascii_case("collapse")
        });
        let content_visibility_hidden = auth
            .get(&2)
            .is_some_and(|(_, v)| v.eq_ignore_ascii_case("hidden"));
        if !visibility_hidden {
            if auth
                .get(&1)
                .is_some_and(|(_, v)| v.eq_ignore_ascii_case("visible"))
            {
                plan.visibility_visible.push(id);
            }
        }
        if !(display_none || visibility_hidden || content_visibility_hidden) {
            continue;
        }
        plan.nodes.push(HiddenNode {
            node: id,
            display_none,
            visibility_hidden,
            content_visibility_hidden,
        });
    }
    plan
}

/// One-call entry point for extraction mode: build the plan from `sheets`
/// and write it into the document's `style` attributes so the existing
/// inline-only visibility readers (`dom::Document::inline_visibility`,
/// `is_inline_hidden_subtree`, the W410A extraction walk) exclude the hidden
/// subtrees. Returns the plan (for telemetry: `fast_path`, `capped`, counts).
///
/// This is deliberately the only mutating helper here: [`build`] never writes,
/// so a caller that wants to keep the DOM pristine can use the decision list
/// directly.
pub fn apply_visibility(
    doc: &mut Document,
    sheets: &[String],
    opts: &VisScanOptions<'_>,
) -> HiddenPlan {
    let plan = build(doc, sheets, opts);
    if !plan.nodes.is_empty() {
        plan.apply_to_inline_style(doc);
    }
    plan
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan_for(html: &str, sheets: &[&str]) -> (Document, HiddenPlan) {
        let doc = dom::parse_html(html);
        let owned: Vec<String> = sheets.iter().map(|s| s.to_string()).collect();
        let plan = build(&doc, &owned, &VisScanOptions::default());
        (doc, plan)
    }

    fn hidden(doc: &Document, plan: &HiddenPlan) -> Vec<(String, bool, bool, bool)> {
        plan.nodes
            .iter()
            .map(|n| {
                let id = doc
                    .node(n.node)
                    .and_then(|nd| nd.data.as_element().and_then(|e| e.get_attr("id")))
                    .unwrap_or("?")
                    .to_string();
                (id, n.display_none, n.visibility_hidden, n.content_visibility_hidden)
            })
            .collect()
    }

    const HTML: &str = r##"<html><body>
        <div id="a" class="gone">A</div>
        <div id="b" class="vh">B</div>
        <div id="c" class="cv">C</div>
        <div id="d" class="a">D</div>
        <div id="e" class="a">E</div>
        <div id="f" class="vh"><span id="g" class="ok">G</span></div>
        <div id="h" class="m">H</div>
        <div id="i" class="n">I</div>
        <div id="j" style="display:none">J</div>
        <div id="k" class="imp">K</div>
        <div id="l" class="imp" style="display:block">L</div>
        <div id="m" class="imp" style="display:block !important">M</div>
    </body></html>"##;

    #[test]
    fn wka16_display_visibility_and_content_visibility() {
        let (doc, plan) = plan_for(
            HTML,
            &["\
               .gone{display:none} .vh{visibility:hidden} .cv{content-visibility:hidden}\
               .vh .ok{visibility:visible} .m{display:none} .n{display:block}\
               .imp{display:none!important} #l{display:block} #m{display:block}\
              "],
        );
        let got = hidden(&doc, &plan);
        assert!(got.contains(&("a".into(), true, false, false)), "{got:?}");
        assert!(got.contains(&("b".into(), false, true, false)), "{got:?}");
        assert!(got.contains(&("c".into(), false, false, true)), "{got:?}");
        // descendant visibility:visible is its own winner
        assert!(got.contains(&("f".into(), false, true, false)), "{got:?}");
        assert!(!got.iter().any(|g| g.0 == "g"), "child visible: {got:?}");
        assert!(got.contains(&("h".into(), true, false, false)), "{got:?}");
        assert!(!got.iter().any(|g| g.0 == "i"), "display:block wins: {got:?}");
        // a purely inline `display:none` is dom's own inline answer, not the
        // plan's (the plan only reports elements a *sheet* rule hides)
        assert!(!got.iter().any(|g| g.0 == "j"), "inline-only is dom's job: {got:?}");
        // !important author rule beats normal inline, loses to inline !important
        assert!(got.contains(&("k".into(), true, false, false)), "{got:?}");
        assert!(got.contains(&("l".into(), true, false, false)), "{got:?}");
        assert!(!got.iter().any(|g| g.0 == "m"), "inline !important wins: {got:?}");
        assert!(!plan.fast_path);
        assert_eq!(plan.sheets_scanned, 1);
    }

    #[test]
    fn wka16_specificity_decides() {
        let (doc, plan) = plan_for(
            r##"<html><body><div id="x" class="a">X</div><p id="y" class="a">Y</p></body></html>"##,
            &[".a{display:none} div.a{display:block} p.a{display:inline}"],
        );
        let got = hidden(&doc, &plan);
        assert!(!got.iter().any(|g| g.0 == "x"), "div.a wins: {got:?}");
        assert!(!got.iter().any(|g| g.0 == "y"), "p.a wins: {got:?}");
    }

    #[test]
    fn wka16_media_queries_are_evaluated() {
        let sheets = ["@media (max-width:600px){.w{display:none}}"];
        let (_, wide) = plan_for(r##"<html><body><div id="w" class="w">W</div></body></html>"##, &sheets);
        assert!(wide.is_empty(), "1280px viewport keeps it visible");
        let doc = dom::parse_html(r##"<html><body><div id="w" class="w">W</div></body></html>"##);
        let owned: Vec<String> = sheets.iter().map(|s| s.to_string()).collect();
        let opts = VisScanOptions {
            viewport_w: 400.0,
            ..Default::default()
        };
        let narrow = build(&doc, &owned, &opts);
        assert_eq!(hidden(&doc, &narrow).len(), 1);
    }

    #[test]
    fn wka16_fast_path_skips_sheets_without_hiding_properties() {
        let (_, plan) = plan_for(
            r##"<html><body><div id="a" class="a">A</div></body></html>"##,
            &[".a{color:red;margin:0} .b{font-weight:700}"],
        );
        assert!(plan.fast_path, "no hiding declaration => nothing parsed");
        assert_eq!(plan.sheets_scanned, 0);
        assert!(plan.is_empty());
        assert!(!sheet_may_hide(".a{color:red}"));
        assert!(sheet_may_hide(".a{DISPLAY: none}"));
        assert!(sheet_may_hide(".a{content-visibility:hidden}"));
        assert!(sheet_may_hide(".a{visibility:hidden}"));
    }

    #[test]
    fn wka16_apply_to_inline_style_is_seen_by_dom_reader() {
        let (mut doc, plan) = plan_for(
            HTML,
            &["\
              .gone{display:none} .vh{visibility:hidden} .cv{content-visibility:hidden}\
              .vh .ok{visibility:visible}\
             "],
        );
        let changed = plan.apply_to_inline_style(&mut doc);
        assert!(changed >= 3, "changed={changed}");
        for id in ["a", "b", "c"] {
            let n = doc.query_selector(&format!("#{id}")).unwrap().unwrap();
            let iv = doc.inline_visibility(n);
            assert!(!iv.visible, "#{id} should be hidden: {iv:?}");
        }
        // the descendant `visibility: visible` override survives the plan
        let g = doc.query_selector("#g").unwrap().unwrap();
        assert!(doc.inline_visibility(g).visible, "explicit visible child");
        assert!(
            !doc.is_inline_hidden_subtree(g),
            "child of a hidden ancestor stays visible after apply"
        );
        assert_eq!(plan.visibility_visible.len(), 1, "one visible-override node");
        // and a second apply is idempotent in effect (append-only style)
        let again = plan.apply_to_inline_style(&mut doc);
        assert_eq!(again, changed);
        let n = doc.query_selector("#a").unwrap().unwrap();
        assert!(!doc.inline_visibility(n).visible);
    }

    #[test]
    fn wka16_apply_visibility_end_to_end() {
        let mut doc = dom::parse_html(
            r##"<html><body><p>keep me</p><div class="gone">SECRET</div></body></html>"##,
        );
        let sheets = vec![".gone{display:none}".to_string()];
        let plan = apply_visibility(&mut doc, &sheets, &VisScanOptions::default());
        assert_eq!(plan.nodes.len(), 1);
        let opts = dom::NativeExtractOptions::default();
        let ext = dom::extract_document_compact(&doc, &opts).expect("extract");
        let text = ext.text.clone();
        assert!(text.contains("keep me"), "{text}");
        assert!(!text.contains("SECRET"), "{text}");
    }

    #[test]
    fn wka16_bounds_are_enforced() {
        let mut sheets: Vec<String> = Vec::new();
        for i in 0..(MAX_SHEETS + 4) {
            sheets.push(format!(".c{i}{{display:none}}"));
        }
        let doc = dom::parse_html(r##"<html><body><div id="a" class="c0">A</div></body></html>"##);
        let plan = build(&doc, &sheets, &VisScanOptions::default());
        assert!(plan.capped, "sheet cap reached");
        assert_eq!(plan.sheets_scanned, MAX_SHEETS);
    }

    #[test]
    fn wka16_attribute_and_universal_rules_are_consulted() {
        let (doc, plan) = plan_for(
            r##"<html><body><div id="a" data-x="1">A</div><div id="b">B</div></body></html>"##,
            &["[data-x]{display:none} *{visibility:visible}"],
        );
        let got = hidden(&doc, &plan);
        assert!(got.contains(&("a".into(), true, false, false)), "{got:?}");
        assert!(!got.iter().any(|g| g.0 == "b"), "{got:?}");
    }
}
