//! KYVELIX-W197A: regression + performance tests for the dom-owned
//! `open_elements` scope walk.
//!
//! Before this wave every "has an element in scope" query rescanned the
//! whole stack of open elements, and `close_p_element` runs one on every
//! `<div>`-class start tag. A document with no scope boundary anywhere
//! (200 000 nested `<div>`s) therefore paid O(depth) per token — O(n²)
//! overall: ~260 s in the test profile, enough that the whole
//! `cargo test -p dom` suite could not finish inside a 900 s budget.
//! `perf record` put 76% of the samples in `has_in_button_scope` and
//! another 18% in `terminates_default_scope`.
//!
//! The fix keeps the same answer incrementally (see `ScopeCache` in
//! `src/html.rs`); these tests pin the *speed*, and the white-box tests in
//! `src/html.rs::w197a_scope_cache_tests` pin the *semantics* by re-deriving
//! every cached answer with the reference walk after every token.

use dom::html::parse_html;
use std::time::Instant;

fn deep_html(depth: usize) -> String {
    let mut s = String::with_capacity(depth * 12);
    s.push_str("<!DOCTYPE html><html><body>");
    for _ in 0..depth {
        s.push_str("<div>");
    }
    s.push('x');
    for _ in 0..depth {
        s.push_str("</div>");
    }
    s.push_str("</body></html>");
    s
}

fn body_inner(doc: &dom::Document) -> String {
    doc.body().map(|b| doc.inner_html(b)).unwrap_or_default()
}

fn body_kids(doc: &dom::Document) -> Vec<String> {
    doc.body()
        .and_then(|b| doc.children(b))
        .map(|c| {
            c.iter()
                .map(|&id| {
                    doc.node(id)
                        .and_then(|n| n.tag_name())
                        .unwrap_or("?")
                        .to_string()
                })
                .collect()
        })
        .unwrap_or_default()
}

// ---------------------------------------------------------------------
// Performance: the quadratic scope walk must not come back.
// ---------------------------------------------------------------------

/// The quadratic scope walk is gone: a 200 000-deep document parses in a
/// fraction of the old ~260 s. The bound is deliberately loose (it is a
/// regression guard against O(n²) returning, not a perf gate) but still
/// more than an order of magnitude below the old runtime.
#[test]
fn w197a_deep_nesting_parse_is_not_quadratic() {
    let depth = 200_000usize;
    let html = deep_html(depth);
    let start = Instant::now();
    let doc = parse_html(&html);
    let elapsed = start.elapsed();
    assert_eq!(body_kids(&doc).len(), 1, "one root <div> under <body>");
    eprintln!(
        "KYVELIX-W197A: 200k-deep parse took {:?} (was ~260s before the fix)",
        elapsed
    );
    assert!(
        elapsed.as_secs_f64() < 20.0,
        "200k-deep parse took {:?} — the O(n^2) scope walk is back",
        elapsed
    );
}

/// Doubling the depth must not quadruple the time: 400k should cost roughly
/// what 200k costs. A quadratic implementation gives a ratio near 4.
///
/// Each arm is the *minimum* of several interleaved samples. A single sample
/// is not a measurement on a shared runner: the binary runs ~14 tests in
/// parallel, so the arms must see the same contention, and one 4 ms scheduler
/// or allocator hiccup on a 25 ms baseline reads as a 16% error — which is
/// how a linear parser reported 2.64x here. Interleaving keeps both arms under
/// the same load and the minimum rejects the spikes; the warm-up parses at the
/// largest depth so arena growth is not charged to either arm.
#[test]
fn w197a_deep_nesting_scales_linearly() {
    const REPS: usize = 7;
    let t = |depth: usize| {
        let html = deep_html(depth);
        let start = Instant::now();
        let doc = parse_html(&html);
        assert_eq!(body_kids(&doc).len(), 1);
        start.elapsed().as_secs_f64()
    };
    // Warm up at the largest depth: the first parse pays for page faults and
    // arena growth, and growth at 200k must not land in the 200k sample.
    let _ = t(200_000);
    let (mut small, mut large) = (f64::INFINITY, f64::INFINITY);
    for _ in 0..REPS {
        small = small.min(t(100_000));
        large = large.min(t(200_000));
    }
    eprintln!(
        "KYVELIX-W197A: 100k={:.4}s 200k={:.4}s ratio={:.2} (min of {REPS})",
        small,
        large,
        large / small
    );
    // Generous headroom for noise; anything past ~2.5 means super-linear.
    assert!(
        large / small < 2.5,
        "parse time grew {:.2}x for 2x the depth — super-linear",
        large / small
    );
}

// ---------------------------------------------------------------------
// Semantics: the scope predicates the cache serves must behave exactly as
// the html spec's scope rules say. These outputs were captured from the
// parser and are pinned here so a cache regression shows up as a diff.
// ---------------------------------------------------------------------

/// `<div>` closes an open `p` (button scope) — the query the cache exists
/// for. A `button` ABOVE the `p` is a button-scope boundary, so the `p`
/// survives; a `p` above the `button` does not.
#[test]
fn w197a_button_scope_semantics_preserved() {
    // p is the topmost element when <div> arrives -> closed.
    let doc = parse_html("<body><p>a<div>b</div>c");
    assert_eq!(body_inner(&doc), "<p>a</p><div>b</div>c");

    // <button> sits ABOVE the <p>: the p is not in button scope, so <div>
    // must NOT close it.
    let doc = parse_html("<body><p>a<button><div>b</div></button>");
    assert_eq!(body_inner(&doc), "<p>a<button><div>b</div></button></p>");

    // A <p> opened INSIDE the button is above the button again, so it is
    // back in button scope and gets closed.
    let doc = parse_html("<body><p>a<button><p>b<div>c</div></button>");
    assert_eq!(body_inner(&doc), "<p>a<button><p>b</p><div>c</div></button></p>");
}

/// List-item scope adds `ol`/`ul` to the boundary set, so a nested list
/// does not steal its parent's `<li>`.
#[test]
fn w197a_list_item_scope_semantics_preserved() {
    let doc = parse_html("<body><ul><li>a<li>b</ul><ol><li>c</ol>");
    assert_eq!(
        body_inner(&doc),
        "<ul><li>a</li><li>b</li></ul><ol><li>c</li></ol>"
    );

    // The inner <ol> is a list-item boundary for the outer <li>, so the
    // second <li> of the inner list stays inside it and the outer list gets
    // its own second <li>.
    let doc = parse_html("<body><ul><li>a<ol><li>b</ol><li>c</ul>");
    assert_eq!(
        body_inner(&doc),
        "<ul><li>a<ol><li>b</li></ol></li><li>c</li></ul>"
    );
}

/// Table scope only stops at html/table/template — NOT at the default
/// boundary list. A `<td>` inside `<svg><desc>` must still close the open
/// cell (WPT tables01.dat case 16 / pending-spec-changes.dat case 2), and a
/// nested `<table>` must close the cell it is in.
#[test]
fn w197a_table_scope_semantics_preserved() {
    let doc = parse_html("<body><table><tr><td>a<svg><desc><td>b</desc></svg></table>");
    assert_eq!(
        body_inner(&doc),
        "<table><tbody><tr><td>a<svg><desc></desc></svg></td><td>b</td></tr></tbody></table>"
    );

    let doc = parse_html("<body><table><tr><td>a<table><tr><td>b</table></table>");
    assert_eq!(
        body_inner(&doc),
        "<table><tbody><tr><td>a<table><tbody><tr><td>b</td></tr></tbody></table></td></tr></tbody></table>"
    );

    // <caption> is in table scope, so it closes the open row.
    let doc = parse_html("<body><table><caption>a<tr><td>b</table>");
    assert_eq!(
        body_inner(&doc),
        "<table><caption>a</caption><tbody><tr><td>b</td></tr></tbody></table>"
    );
}

/// Template contents are a DocumentFragment on the stack and stand in for
/// the `template` element — a boundary for every scope variant, so a `<td>`
/// inside a template cannot escape it.
#[test]
fn w197a_template_contents_are_a_scope_boundary() {
    let doc = parse_html("<body><template><div>a<td>b</template>");
    // The <td> never leaves the template: the body has exactly one child.
    assert_eq!(body_kids(&doc), vec!["template"]);

    // Same for a table inside a template.
    let doc = parse_html("<body><table><template><td>a</template><tr><td>b</table>");
    assert_eq!(body_kids(&doc), vec!["table"]);
}

/// `</form>` uses the node-identity walk (the form pointer), which stops at
/// the default boundaries just like the tag walk.
#[test]
fn w197a_form_pointer_scope_preserved() {
    let doc = parse_html("<body><form><div>a</form>b");
    // The form pointer is above the <div>, so </form> finds it.
    assert_eq!(body_inner(&doc), "<form><div>ab</div></form>");

    // A <table> between the form and the </form> hides it: the </form> is
    // ignored and the table stays inside the form.
    let doc = parse_html("<body><form><table><tr><td>a</table></form>");
    assert_eq!(body_kids(&doc), vec!["form"]);
    assert!(body_inner(&doc).contains("<table>"), "table stays inside the form");
}

/// Foreign-content boundaries: MathML text integration points and SVG
/// `foreignObject`/`desc`/`title` terminate the default walk, so a `<div>`
/// inside them does not close a `<p>`.
#[test]
fn w197a_foreign_content_boundaries_preserved() {
    let doc = parse_html("<body><svg><desc><p>a<div>b</desc></svg>");
    assert_eq!(
        body_inner(&doc),
        "<svg><desc><p>a</p><div>b</div></desc></svg>"
    );

    let doc = parse_html("<body><math><mi><p>a<div>b</mi></math>");
    assert_eq!(body_inner(&doc), "<math><mi><p>a</p><div>b</div></mi></math>");
}

/// The adoption agency does mid-stack removes, in-place replaces and
/// mid-stack inserts on `open_elements` — the non-LIFO edits that
/// invalidate the cache. Its output must be unchanged.
#[test]
fn w197a_adoption_agency_output_preserved() {
    let doc = parse_html("<body><b><p>1</b>2</p>3");
    assert_eq!(body_inner(&doc), "<b></b><p><b>1</b>2</p>3");

    let doc = parse_html("<body><a><b><p>1</a>2</b>3</p>4");
    assert_eq!(
        body_inner(&doc),
        "<a><b></b></a><b></b><p><b><a>1</a>2</b>3</p>4"
    );

    // <nobr> runs the adoption agency from a START tag.
    let doc = parse_html("<body><nobr>a<nobr>b");
    assert_eq!(body_inner(&doc), "<nobr>a</nobr><nobr>b</nobr>");

    let doc = parse_html("<body><nobr><div><nobr>x</div>");
    assert_eq!(
        body_inner(&doc),
        "<nobr></nobr><div><nobr></nobr><nobr>x</nobr></div>"
    );

    let doc = parse_html("<body><a><div><a>x</div>");
    assert_eq!(body_inner(&doc), "<a></a><div><a></a><a>x</a></div>");
}

/// Ruby, select and the implied-end-tag family all lean on scope queries.
#[test]
fn w197a_implied_end_tag_scopes_preserved() {
    let doc = parse_html("<body><ruby>a<rt>b</rt></ruby>");
    assert_eq!(body_inner(&doc), "<ruby>a<rt>b</rt></ruby>");

    let doc = parse_html("<body><select><option>a<option>b</select>");
    assert_eq!(
        body_inner(&doc),
        "<select><option>a</option><option>b</option></select>"
    );

    let doc = parse_html("<body><dl><dt>a<dd>b</dl>");
    assert_eq!(body_inner(&doc), "<dl><dt>a</dt><dd>b</dd></dl>");
}