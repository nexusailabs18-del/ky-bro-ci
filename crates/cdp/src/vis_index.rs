//! KYVELIX-W423A: visibility-only CSS resolution for the no-render scrape path.
//!
//! Extraction/scraping mode parses stylesheets as W411A deferred shells and
//! answers geometry from the W409A/W415A stub provider. Inline visibility
//! (W410A: inline `style`, the `hidden` attribute, `<input type=hidden>`) is
//! answered without CSS, but class/id/tag/attribute rules that set
//! `display:none` or `visibility:hidden` are invisible to it until the full
//! cascade is materialized.
//!
//! This module closes that gap **without** running a full cascade or layout:
//!
//! * the raw CSS texts of the deferred sheets are supplied by the prelude
//!   (`sheets` payload field, bounded there);
//! * a cheap byte scan skips sheets that mention neither `display` nor
//!   `visibility` (0 parse cost when there is no CSS-hidden case);
//! * the remaining sheets are parsed ONCE through the W411A lazy API
//!   (`StyleSheet::parse_with_order_mode(..., Lazy)` then `rules()`), which
//!   materializes them (bounded by sheet/byte/rule caps) — at-rules `@media`,
//!   `@font-face`, `@keyframes`, `@import` are skipped by the css parser;
//! * only rules carrying `display`/`visibility` declarations are indexed by
//!   the rightmost selector compound (class / id / tag / attr name /
//!   universal); the CSS crate's real selector matcher verifies each
//!   candidate on the rebuilt `dom::Document`, and the winner is chosen with
//!   CSS importance → specificity → source order;
//! * [`VisibilityIndex::apply_to_document`] folds the winning `display:none`
//!   / `visibility` into the ephemeral Rust snapshot's inline `style`
//!   attribute (never into the live JS DOM), so the existing W410A
//!   inline-visibility consumers — `layout::stub` geometry and the
//!   `__kyvelix_inline_vis(_batch)` host fns used by innerText — see
//!   class-hidden elements with no changes to dom/css/layout.
//!
//! Escalation is unchanged: `getComputedStyle` (or a Blueprint honeypot flag
//! via `__kyCssEscalate`/`__kyCssHoneypot`) still calls `__kyCssEnsure()`,
//! rebuilds the sheets eagerly and runs the full cascade. This index never
//! clears the lazy gate.

use dom::node::NodeId;
use dom::Document;
use smallvec::SmallVec;
use std::cell::RefCell;
use std::collections::HashMap;

/// Hard caps so a pathological stylesheet cannot stall a visibility query.
pub const MAX_SHEETS: usize = 12;
pub const MAX_CSS_BYTES: usize = 512 * 1024;
pub const MAX_RULES: usize = 8_192;

/// Resolved visibility-relevant declarations for one element.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResolvedVisibility {
    /// Winning `display` value (lowercased first token), if any rule sets it.
    pub display: Option<String>,
    /// Winning `visibility` value (lowercased first token), if any rule sets it.
    pub visibility: Option<String>,
    /// The winning `display` declaration carried `!important`.
    pub display_important: bool,
    /// The winning `visibility` declaration carried `!important`.
    pub visibility_important: bool,
}

impl ResolvedVisibility {
    pub fn is_display_none(&self) -> bool {
        self.display.as_deref() == Some("none")
    }
    pub fn is_visibility_hidden(&self) -> bool {
        matches!(self.visibility.as_deref(), Some("hidden") | Some("collapse"))
    }
}

struct VisRule {
    selector: css::Selector,
    display: Option<String>,
    display_important: bool,
    visibility: Option<String>,
    visibility_important: bool,
    specificity: (u32, u32, u32),
    order: usize,
    /// KYVELIX-W775A: compiled match filter — see [`CompiledFilter`].
    filter: CompiledFilter,
}

/// KYVELIX-W775A: an interned, per-rule pre-filter for the visibility matcher.
///
/// WHY: the cold `innerText`/extraction read on a large page spent ~7 s of a
/// 9.6 s read inside `Selector::matches` — 8,192 indexed rules × every element
/// meant ~4 M full matches (each one an attribute lookup + `split_whitespace`
/// per compound, plus the descendant walk). The selector language gives a
/// cheap *necessary* condition for any match, so it can prune almost all of
/// them before the real matcher runs:
///
/// * every compound left of the subject must match an **ancestor** of the
///   element (descendant / child combinators) → its tag / id / class /
///   attribute names must occur somewhere on the ancestor chain;
/// * the subject compound's own tokens must occur on the element itself
///   (the class/id/tag/attr bucket proves one of them, not all of them).
///
/// Tokens are interned to `u32` on a single namespace, so a tag named `a` and
/// a class named `a` are indistinguishable — that only *over*-approximates
/// (a rule may survive the filter and then fail the real match), never
/// under-approximates, so results are byte-identical.
///
/// Combinators that need facts this filter does not model (previous-sibling
/// runs for `+`/`~`, descendants for `:has`) mark the rule `opaque`: it is
/// always handed to the real matcher.
#[derive(Debug, Clone, Default)]
struct CompiledFilter {
    /// Subject-compound tokens (must be on the element itself).
    self_req: SmallVec<[u32; 4]>,
    /// Tokens of the compounds left of the subject (must be on an ancestor).
    ctx_req: SmallVec<[u32; 4]>,
    /// Skip pruning entirely (`:has`, `+`, `~`).
    opaque: bool,
}

impl CompiledFilter {
    /// True when the element's own tokens satisfy the subject compound.
    #[inline]
    fn self_ok(&self, own: &[u32]) -> bool {
        self.self_req.iter().all(|t| own.contains(t))
    }
    /// True when the ancestor chain may satisfy the left-hand compounds.
    #[inline]
    fn ctx_ok(&self, ctx: &[u32]) -> bool {
        self.ctx_req.iter().all(|t| ctx.binary_search(t).is_ok())
    }
}

/// KYVELIX-W775A: per-element scratch for [`VisibilityIndex::resolve_with`].
///
/// One instance serves a whole `apply_to_document` pass, so the extraction hot
/// path performs no allocation per element once the buffers have grown (the
/// pre-W775A resolver allocated a `Vec` of candidates plus a `Vec<&str>` class
/// list for every element).
#[derive(Default)]
struct ResolveScratch {
    /// Bucket candidates for the current element (indices into `rules`).
    cands: Vec<u32>,
    /// Interned tokens of the element itself (subject-compound requirements).
    own: Vec<u32>,
    /// Sorted, deduped interned tokens of the ancestor chain.
    ctx: Vec<u32>,
    /// Rules dropped by the compiled filter (profile counter).
    pruned: u64,
    /// Rules still handed to the real selector matcher (profile counter).
    matched: u64,
    /// KYVELIX-W775A: rules that can never match anything in *this* document
    /// (a required token appears nowhere in it) — computed once per
    /// `apply_to_document` pass, empty for the single-element `resolve`.
    dead: Vec<bool>,
}

/// KYVELIX-W775A: `KYVELIX_VIS_PROFILE=1` logs the visibility-index cost
/// breakdown to stderr (build vs apply, candidates, pruned, real matches).
fn vis_profile_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var("KYVELIX_VIS_PROFILE")
            .map(|v| !matches!(v.trim(), "" | "0" | "false" | "off"))
            .unwrap_or(false)
    })
}

impl ResolveScratch {
    #[inline]
    fn tok_ci(&self, index: &VisibilityIndex, name: &str, lower: bool) -> Option<u32> {
        if let Some(v) = index.tokens.get(name) {
            return Some(*v);
        }
        if lower {
            return index.tokens.get(name.to_ascii_lowercase().as_str()).copied();
        }
        None
    }

    /// Push one element's selector-relevant tokens: tag name, id value, class
    /// values and attribute names. Superset of what any compound can require on
    /// this element, so it can only over-approximate.
    fn push_node_tokens(
        &mut self,
        index: &VisibilityIndex,
        doc: &Document,
        id: NodeId,
        out_self: bool,
    ) {
        let Some(n) = doc.node(id) else { return };
        if let Some(tag) = n.tag_name() {
            if let Some(t) = self.tok_ci(index, tag, true) {
                if out_self {
                    self.own.push(t)
                } else {
                    self.ctx.push(t)
                }
            }
        }
        if let Some(el) = n.data.as_element() {
            for a in &el.attrs {
                let name = a.name.as_str();
                // Attribute NAME (e.g. `data-hide`).
                if let Some(t) = index.tokens.get(name).copied().or_else(|| {
                    if name.bytes().any(|b| b.is_ascii_uppercase()) {
                        index.tokens.get(name.to_ascii_lowercase().as_str()).copied()
                    } else {
                        None
                    }
                }) {
                    if out_self {
                        self.own.push(t)
                    } else {
                        self.ctx.push(t)
                    }
                }
                // Class / id VALUES.
                let lower = name.eq_ignore_ascii_case("class");
                if lower || name.eq_ignore_ascii_case("id") {
                    for v in a.value.split_whitespace() {
                        if let Some(t) = index.tokens.get(v).copied() {
                            if out_self {
                                self.own.push(t)
                            } else {
                                self.ctx.push(t)
                            }
                        }
                    }
                }
            }
        }
    }

    /// Reset for one element: gather candidate rules and the element's own +
    /// ancestor token sets.
    fn begin(
        &mut self,
        index: &VisibilityIndex,
        doc: &Document,
        node: NodeId,
        n: &dom::node::Node,
    ) {
        self.cands.clear();
        self.own.clear();
        self.ctx.clear();
        self.cands.extend_from_slice(&index.universal);
        if let Some(tag) = n.tag_name() {
            if let Some(v) = index.by_tag.get(tag) {
                self.cands.extend_from_slice(v);
            }
        }
        if let Some(id) = n.get_attr("id") {
            if let Some(v) = index.by_id.get(id) {
                self.cands.extend_from_slice(v);
            }
        }
        if let Some(list) = n.get_attr("class") {
            for cls in list.split_whitespace() {
                if let Some(v) = index.by_class.get(cls) {
                    self.cands.extend_from_slice(v);
                }
            }
        }
        if let Some(el) = n.data.as_element() {
            for a in &el.attrs {
                let name = a.name.as_str();
                if let Some(v) = index.by_attr.get(name).or_else(|| {
                    if name.bytes().any(|b| b.is_ascii_uppercase()) {
                        index.by_attr.get(name.to_ascii_lowercase().as_str())
                    } else {
                        None
                    }
                }) {
                    self.cands.extend_from_slice(v);
                }
            }
        }
        if self.cands.len() > 1 {
            self.cands.sort_unstable();
            self.cands.dedup();
        }
        // Only tokens that appear in some rule's filter are worth resolving.
        self.push_node_tokens(index, doc, node, true);
        self.own.dedup();
        let mut cur = doc.parent(node);
        while let Some(p) = cur {
            self.push_node_tokens(index, doc, p, false);
            cur = doc.parent(p);
        }
        self.ctx.sort_unstable();
        self.ctx.dedup();
    }
}

/// Class/id/tag/attr index over the visibility-relevant rules of the
/// materials supplied to [`VisibilityIndex::build`].
pub struct VisibilityIndex {
    rules: Vec<VisRule>,
    by_class: HashMap<String, Vec<u32>>,
    by_id: HashMap<String, Vec<u32>>,
    by_tag: HashMap<String, Vec<u32>>,
    by_attr: HashMap<String, Vec<u32>>,
    universal: Vec<u32>,
    /// KYVELIX-W775A: selector-token interner used by [`CompiledFilter`].
    tokens: HashMap<Box<str>, u32>,
    /// Number of sheets actually handed to the css parser.
    pub sheets_parsed: usize,
    /// Number of rules retained (with a display/visibility declaration).
    pub rules_indexed: usize,
}

impl std::fmt::Debug for VisibilityIndex {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VisibilityIndex")
            .field("rules", &self.rules.len())
            .field("sheets_parsed", &self.sheets_parsed)
            .field("rules_indexed", &self.rules_indexed)
            .finish()
    }
}

/// Case-insensitive ASCII substring scan (no allocation).
fn contains_ci(hay: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() || hay.len() < needle.len() {
        return false;
    }
    let first = needle[0];
    let first_upper = first.to_ascii_uppercase();
    let mut i = 0;
    while i + needle.len() <= hay.len() {
        let b = hay[i];
        if b == first || b == first_upper {
            if hay[i..i + needle.len()]
                .iter()
                .zip(needle)
                .all(|(a, n)| a.eq_ignore_ascii_case(n))
            {
                return true;
            }
        }
        i += 1;
    }
    false
}

/// Cheap pre-scan: does this CSS text mention a visibility-relevant property
/// or an `@import` (whose target may carry one)?
fn mentions_visibility_property(css: &str) -> bool {
    let b = css.as_bytes();
    contains_ci(b, b"display") || contains_ci(b, b"visibility") || contains_ci(b, b"@import")
}

fn first_token_lower(v: &str) -> String {
    v.split_whitespace()
        .next()
        .unwrap_or("")
        .to_ascii_lowercase()
}

/// KYVELIX-W442A (W437A hook): true when a sheet contains a nested style rule
/// inside a top-level style rule (CSS nesting), where the fast
/// `scan_visibility_rules` helper skips nested blocks and the full parser
/// desugars them. Top-level at-rule blocks (`@media`/`@supports`/…) are
/// skipped by both paths and do not trigger the fallback.
fn has_nested_style_rules(css: &str) -> bool {
    let b = css.as_bytes();
    let n = b.len();
    let mut i = 0usize;
    let mut depth = 0usize;
    let mut quote = 0u8;
    let mut prelude_start = 0usize;
    let mut top_is_at = false;
    while i < n {
        let c = b[i];
        if quote != 0 {
            if c == b'\\' {
                i += 2;
            } else {
                if c == quote {
                    quote = 0;
                }
                i += 1;
            }
            continue;
        }
        match c {
            b'/' if i + 1 < n && b[i + 1] == b'*' => {
                i += 2;
                while i + 1 < n && !(b[i] == b'*' && b[i + 1] == b'/') {
                    i += 1;
                }
                i = (i + 2).min(n);
            }
            b'"' | b'\'' => {
                quote = c;
                i += 1;
            }
            b'\\' => i += 2,
            b'{' => {
                if depth == 0 {
                    top_is_at = css[prelude_start..i.min(n)]
                        .trim_start()
                        .starts_with('@');
                } else if !top_is_at {
                    return true;
                }
                depth += 1;
                i += 1;
            }
            b'}' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    top_is_at = false;
                    prelude_start = i + 1;
                }
                i += 1;
            }
            b';' if depth == 0 => {
                prelude_start = i + 1;
                i += 1;
            }
            _ => i += 1,
        }
    }
    false
}

enum BucketKey {
    Id(String),
    Class(String),
    Tag(String),
    Attr(String),
    Universal,
}

fn bucket_key(subject: &css::scrape::VisSubject<'_>) -> BucketKey {
    use css::scrape::VisSubject as S;
    match subject {
        S::Id(v) => BucketKey::Id((*v).to_string()),
        S::Class(v) => BucketKey::Class((*v).to_string()),
        S::Tag(v) => BucketKey::Tag(v.to_ascii_lowercase()),
        S::Attr { name, .. } => BucketKey::Attr(name.to_ascii_lowercase()),
        S::Any => BucketKey::Universal,
    }
}

fn selector_matchable(sel: &css::Selector) -> bool {
    if sel.parts.is_empty() {
        return false;
    }
    let right = &sel.parts[sel.parts.len() - 1].1;
    if right.pseudo_element.is_some() || right.parent || right.scope {
        return false;
    }
    sel.parts
        .iter()
        .all(|(_, c)| c.pseudo_element.is_none() && !c.parent)
}

/// KYVELIX-W775A: intern a selector-relevant name (tag / class / id / attribute
/// name) to a small integer. One namespace for all four kinds — see
/// [`CompiledFilter`] for why the aliasing is sound.
fn intern_token(tokens: &mut HashMap<Box<str>, u32>, name: &str) -> u32 {
    if name.is_empty() {
        return u32::MAX;
    }
    if let Some(v) = tokens.get(name) {
        return *v;
    }
    let id = tokens.len() as u32;
    tokens.insert(name.into(), id);
    id
}

/// True when a compound (or anything inside its pseudo-class arguments) can
/// depend on descendants (`:has()`), which the ancestor filter cannot model.
fn compound_needs_descendants(c: &css::Compound) -> bool {
    fn sel_has(s: &css::Selector) -> bool {
        s.parts.iter().any(|(comb, c)| {
            matches!(comb, Some(css::Combinator::NextSibling | css::Combinator::SubsequentSibling))
                || compound_needs_descendants(c)
        })
    }
    c.pseudos.iter().any(|p| match p {
        css::Pseudo::Has(_) => true,
        css::Pseudo::Is(l) | css::Pseudo::Where(l) | css::Pseudo::Not(l) => l.iter().any(sel_has),
        _ => false,
    })
}

/// Push one compound's simple tokens (tag, id, classes, attribute names).
fn push_compound_tokens(
    tokens: &mut HashMap<Box<str>, u32>,
    c: &css::Compound,
    out: &mut SmallVec<[u32; 4]>,
) {
    if let Some(t) = &c.tag {
        let t = t.to_ascii_lowercase();
        let id = intern_token(tokens, &t);
        if id != u32::MAX && !out.contains(&id) {
            out.push(id);
        }
    }
    if let Some(i) = &c.id {
        let id = intern_token(tokens, i);
        if id != u32::MAX && !out.contains(&id) {
            out.push(id);
        }
    }
    for cls in &c.classes {
        let id = intern_token(tokens, cls);
        if id != u32::MAX && !out.contains(&id) {
            out.push(id);
        }
    }
    for a in &c.attrs {
        let n = a.name.to_ascii_lowercase();
        let id = intern_token(tokens, &n);
        if id != u32::MAX && !out.contains(&id) {
            out.push(id);
        }
    }
}

/// KYVELIX-W775A: build the per-rule pre-filter for one parsed selector.
fn compile_filter(tokens: &mut HashMap<Box<str>, u32>, sel: &css::Selector) -> CompiledFilter {
    let mut f = CompiledFilter::default();
    let n = sel.parts.len();
    if n == 0 {
        f.opaque = true;
        return f;
    }
    // `+` / `~` need previous-sibling facts; `:has()` needs descendants.
    let sibling = sel.parts.iter().any(|(comb, _)| {
        matches!(
            comb,
            Some(css::Combinator::NextSibling | css::Combinator::SubsequentSibling)
        )
    });
    let descendants = sel.parts.iter().any(|(_, c)| compound_needs_descendants(c));
    if sibling || descendants {
        f.opaque = true;
        return f;
    }
    let right = &sel.parts[n - 1].1;
    let mut self_req: SmallVec<[u32; 4]> = SmallVec::new();
    push_compound_tokens(tokens, right, &mut self_req);
    f.self_req = self_req;
    if n == 1 {
        return f;
    }
    let mut ctx: SmallVec<[u32; 4]> = SmallVec::new();
    for (_, c) in &sel.parts[..n - 1] {
        push_compound_tokens(tokens, c, &mut ctx);
    }
    ctx.sort_unstable();
    ctx.dedup();
    f.ctx_req = ctx;
    f
}


struct ScannedRule {
    selector: css::Selector,
    bucket: BucketKey,
    display: Option<String>,
    display_important: bool,
    visibility: Option<String>,
    visibility_important: bool,
    specificity: (u32, u32, u32),
    order: usize,
    filter: CompiledFilter,
}

impl VisibilityIndex {
    /// Build an index from raw CSS texts (document order). Returns `None` when
    /// no sheet mentions `display`/`visibility` — the 0-cost "no CSS-hidden
    /// case" path: the css parser is never called.
    pub fn build(texts: &[String]) -> Option<VisibilityIndex> {
        Self::build_with(texts, &css::scrape::VisScanOptions::default(), None)
    }

    /// KYVELIX-W468A: W467A visibility scan with viewport/base_url options,
    /// `@media` evaluation, `@import` chain resolution (via `fetch_import`)
    /// and `nested_unresolved` fallback to the full W411A lazy parser.
    pub fn build_with(
        texts: &[String],
        opts: &css::scrape::VisScanOptions<'_>,
        mut fetch_import: Option<&mut dyn FnMut(&str) -> Option<String>>,
    ) -> Option<VisibilityIndex> {
        let t_build = std::time::Instant::now();
        let mut index = VisibilityIndex {
            rules: Vec::new(),
            by_class: HashMap::new(),
            by_id: HashMap::new(),
            by_tag: HashMap::new(),
            by_attr: HashMap::new(),
            universal: Vec::new(),
            tokens: HashMap::new(),
            sheets_parsed: 0,
            rules_indexed: 0,
        };
        let mut bytes = 0usize;
        let mut order = 0usize;
        let mut sheets = 0usize;
        let mut seen_imports: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut queue: std::collections::VecDeque<(String, usize)> =
            texts.iter().map(|t| (t.clone(), 0usize)).collect();
        while let Some((raw, depth)) = queue.pop_front() {
            if sheets >= MAX_SHEETS || bytes >= MAX_CSS_BYTES {
                break;
            }
            if raw.trim().is_empty() {
                continue;
            }
            if !mentions_visibility_property(&raw) {
                continue;
            }
            let room = MAX_CSS_BYTES - bytes;
            let slice: &str = if raw.len() > room {
                // Truncate at a char boundary; the parser recovers from a
                // cut rule.
                let mut end = room;
                while end > 0 && !raw.is_char_boundary(end) {
                    end -= 1;
                }
                &raw[..end]
            } else {
                raw.as_str()
            };
            if slice.trim().is_empty() {
                continue;
            }
            bytes += slice.len();
            sheets += 1;
            index.sheets_parsed = sheets;
            let scan = css::scrape::scan_visibility_rules_with(slice, opts);
            // KYVELIX-W468A: resolve @import chains (bounded depth 4, deduped
            // URLs, same MAX_SHEETS/MAX_CSS_BYTES/MAX_RULES caps). The
            // import's media/supports conditions are re-wrapped so the
            // recursive scan evaluates them with the same options.
            if depth < 4 {
                if let Some(fetch) = fetch_import.as_deref_mut() {
                    for imp in &scan.imports {
                        if !imp.media_matches || imp.resolved.is_empty() {
                            continue;
                        }
                        if !seen_imports.insert(imp.resolved.clone()) {
                            continue;
                        }
                        if let Some(css) = fetch(&imp.resolved) {
                            if css.trim().is_empty() {
                                continue;
                            }
                            let mut wrapped = css;
                            if let Some(sup) = imp.supports {
                                if !sup.trim().is_empty() {
                                    wrapped = format!("@supports {} {{ {} }}", sup, wrapped);
                                }
                            }
                            if !imp.media.trim().is_empty() {
                                wrapped = format!("@media {} {{ {} }}", imp.media, wrapped);
                            }
                            queue.push_back((wrapped, depth + 1));
                        }
                    }
                }
            }
            // KYVELIX-W442A (W437A hook): fast byte-level visibility scan
            // (2.57 ms/1MB vs 21.5 ms materialize+rules). The scanner honors
            // comments/strings itself, so the comment-strip pass is only paid
            // on the fallback path. Nested CSS (or a selector/value the fast
            // path cannot parse) falls back to the full W411A lazy path.
            if !scan.nested_unresolved && !has_nested_style_rules(slice) {
                let mut local_order = order;
                let mut scanned: Vec<ScannedRule> = Vec::new();
                let mut scan_ok = true;
                'scan: for rule in scan.rules {
                    if index.rules.len() + scanned.len() >= MAX_RULES {
                        break;
                    }
                    let display = rule
                        .display
                        .map(|d| (first_token_lower(d.value), d.important))
                        .filter(|(v, _)| !v.is_empty());
                    let visibility = rule
                        .visibility
                        .map(|d| (first_token_lower(d.value), d.important))
                        .filter(|(v, _)| !v.is_empty());
                    if display.as_ref().is_some_and(|(v, _)| v.contains("/*"))
                        || visibility.as_ref().is_some_and(|(v, _)| v.contains("/*"))
                    {
                        scan_ok = false;
                        break;
                    }
                    if display.is_none() && visibility.is_none() {
                        continue;
                    }
                    let rule_order = local_order;
                    local_order += 1;
                    for s in rule.selectors {
                        match css::parse_selector(s.selector) {
                            Ok(sel) => {
                                if !selector_matchable(&sel) {
                                    continue;
                                }
                                let spec = sel.specificity();
                                let filter = compile_filter(&mut index.tokens, &sel);
                                scanned.push(ScannedRule {
                                    selector: sel,
                                    bucket: bucket_key(&s.subject),
                                    display: display.as_ref().map(|(v, _)| v.clone()),
                                    display_important: display
                                        .as_ref()
                                        .map(|(_, i)| *i)
                                        .unwrap_or(false),
                                    visibility: visibility.as_ref().map(|(v, _)| v.clone()),
                                    visibility_important: visibility
                                        .as_ref()
                                        .map(|(_, i)| *i)
                                        .unwrap_or(false),
                                    specificity: spec,
                                    order: rule_order,
                                    filter,
                                });
                                if index.rules.len() + scanned.len() >= MAX_RULES {
                                    break 'scan;
                                }
                            }
                            Err(_) => {
                                scan_ok = false;
                                break 'scan;
                            }
                        }
                    }
                }
                if scan_ok {
                    order = local_order;
                    for r in scanned {
                        let idx = index.rules.len() as u32;
                        match r.bucket {
                            BucketKey::Id(v) => index.by_id.entry(v).or_default().push(idx),
                            BucketKey::Class(v) => {
                                index.by_class.entry(v).or_default().push(idx)
                            }
                            BucketKey::Tag(v) => index.by_tag.entry(v).or_default().push(idx),
                            BucketKey::Attr(v) => index.by_attr.entry(v).or_default().push(idx),
                            BucketKey::Universal => index.universal.push(idx),
                        }
                        index.rules.push(VisRule {
                            selector: r.selector,
                            display: r.display,
                            display_important: r.display_important,
                            visibility: r.visibility,
                            visibility_important: r.visibility_important,
                            specificity: r.specificity,
                            order: r.order,
                            filter: r.filter,
                        });
                        index.rules_indexed += 1;
                    }
                    continue;
                }
            }
            // Comment-stripped, matching the rest of the Rust CSS bridge
            // (crates/css does not model /* … */).
            let stripped = crate::offset_bridge::strip_css_comments(slice);
            // W411A lazy API: deferred shell then materialize once.
            let (sheet, _next) = css::StyleSheet::parse_with_order_mode(
                &stripped,
                order,
                css::scrape::StyleMode::Lazy,
            );
            let rules = sheet.rules();
            for rule in rules {
                if index.rules.len() >= MAX_RULES {
                    break;
                }
                let mut display: Option<String> = None;
                let mut display_imp = false;
                let mut visibility: Option<String> = None;
                let mut visibility_imp = false;
                for d in &rule.declarations {
                    let p = d.property.as_str();
                    if p.eq_ignore_ascii_case("display") {
                        if display_imp && !d.important {
                            continue;
                        }
                        let v = first_token_lower(&d.value);
                        if !v.is_empty() {
                            display = Some(v);
                            display_imp = d.important;
                        }
                    } else if p.eq_ignore_ascii_case("visibility") {
                        if visibility_imp && !d.important {
                            continue;
                        }
                        let v = first_token_lower(&d.value);
                        if !v.is_empty() {
                            visibility = Some(v);
                            visibility_imp = d.important;
                        }
                    }
                }
                if display.is_none() && visibility.is_none() {
                    continue;
                }
                let rule_order = order;
                order += 1;
                for sel in &rule.selectors {
                    if sel.parts.is_empty() {
                        continue;
                    }
                    let right = &sel.parts[sel.parts.len() - 1].1;
                    // Pseudo-element rules never match an element; `&` / scope
                    // anchors are not produced by the parser here.
                    if right.pseudo_element.is_some()
                        || right.parent
                        || right.scope
                        || sel
                            .parts
                            .iter()
                            .any(|(_, c)| c.pseudo_element.is_some() || c.parent)
                    {
                        continue;
                    }
                    let idx = index.rules.len() as u32;
                    let spec = sel.specificity();
                    let filter = compile_filter(&mut index.tokens, sel);
                    index.rules.push(VisRule {
                        selector: sel.clone(),
                        display: display.clone(),
                        display_important: display_imp,
                        visibility: visibility.clone(),
                        visibility_important: visibility_imp,
                        specificity: spec,
                        order: rule_order,
                        filter,
                    });
                    index.rules_indexed += 1;
                    if let Some(id) = &right.id {
                        index.by_id.entry(id.clone()).or_default().push(idx);
                    } else if let Some(cls) = right.classes.first() {
                        index.by_class.entry(cls.clone()).or_default().push(idx);
                    } else if let Some(tag) = &right.tag {
                        index
                            .by_tag
                            .entry(tag.to_ascii_lowercase())
                            .or_default()
                            .push(idx);
                    } else if let Some(attr) = right.attrs.first() {
                        index
                            .by_attr
                            .entry(attr.name.to_ascii_lowercase())
                            .or_default()
                            .push(idx);
                    } else {
                        index.universal.push(idx);
                    }
                }
            }
        }
        if index.rules.is_empty() {
            return None;
        }
        if vis_profile_on() {
            eprintln!(
                "vis_index: built rules={} tokens={} sheets={} bytes_cap={} build_ms={:.3}",
                index.rules.len(),
                index.tokens.len(),
                index.sheets_parsed,
                MAX_CSS_BYTES,
                t_build.elapsed().as_secs_f64() * 1e3
            );
        }
        Some(index)
    }

    /// Resolve the winning `display`/`visibility` for one element using the
    /// real selector matcher on the rebuilt snapshot.
    pub fn resolve(&self, doc: &Document, node: NodeId) -> ResolvedVisibility {
        let mut scratch = ResolveScratch::default();
        self.resolve_with(doc, node, &mut scratch)
    }

    /// KYVELIX-W775A: `resolve` with a reusable scratch buffer, so a whole
    /// document pass allocates nothing after the first element.
    fn resolve_with(
        &self,
        doc: &Document,
        node: NodeId,
        scratch: &mut ResolveScratch,
    ) -> ResolvedVisibility {
        let mut out = ResolvedVisibility::default();
        let Some(n) = doc.node(node) else {
            return out;
        };
        if !n.is_element() {
            return out;
        }
        scratch.begin(self, doc, node, n);
        if scratch.cands.is_empty() {
            return out;
        }
        let mut pruned = 0u64;
        let mut matched = 0u64;
        let mut best_disp: Option<(bool, (u32, u32, u32), usize)> = None;
        let mut best_vis: Option<(bool, (u32, u32, u32), usize)> = None;
        for &ci in scratch.cands.iter() {
            let r = &self.rules[ci as usize];
            // KYVELIX-W775A: document-level dead rule (a token it needs appears
            // nowhere in this document).
            if let Some(is_dead) = scratch.dead.get(ci as usize) {
                if *is_dead {
                    pruned += 1;
                    continue;
                }
            }
            // KYVELIX-W775A: prune with the compiled filter before paying for
            // the real matcher. Both checks are necessary conditions of a
            // match, so a pruned rule can never have won.
            if !r.filter.opaque && !(r.filter.self_ok(&scratch.own) && r.filter.ctx_ok(&scratch.ctx))
            {
                pruned += 1;
                continue;
            }
            matched += 1;
            if !r.selector.matches(doc, node) {
                continue;
            }
            if let Some(v) = &r.display {
                let key = (r.display_important, r.specificity, r.order);
                if best_disp.is_none_or(|b| key > b) {
                    best_disp = Some(key);
                    out.display = Some(v.clone());
                    out.display_important = r.display_important;
                }
            }
            if let Some(v) = &r.visibility {
                let key = (r.visibility_important, r.specificity, r.order);
                if best_vis.is_none_or(|b| key > b) {
                    best_vis = Some(key);
                    out.visibility = Some(v.clone());
                    out.visibility_important = r.visibility_important;
                }
            }
        }
        scratch.pruned += pruned;
        scratch.matched += matched;
        out
    }

    /// KYVELIX-W775A: document-level pre-filter. A rule whose subject or
    /// ancestor requirement names a token that appears NOWHERE in this document
    /// can never match any element, so mark it dead for the pass — one bool
    /// test in the candidate loop instead of a full selector match. Real sheets
    /// carry thousands of classes the page does not use (an Amazon dp ships
    /// ~7.5k rules for 6.7k elements), so this removes most of the index
    /// outright; on a synthetic page where every class is used it costs one
    /// linear pass and marks nothing dead.
    fn mark_dead(&self, doc: &Document) -> Vec<bool> {
        let mut present = vec![false; self.tokens.len()];
        let mut scratch = ResolveScratch::default();
        for i in 0..doc.arena.len() {
            let id = NodeId::new(i as u32);
            let Some(n) = doc.node(id) else { continue };
            if !n.is_element() {
                continue;
            }
            scratch.own.clear();
            scratch.push_node_tokens(self, doc, id, true);
            for t in &scratch.own {
                if let Some(slot) = present.get_mut(*t as usize) {
                    *slot = true;
                }
            }
        }
        self.rules
            .iter()
            .map(|r| {
                if r.filter.opaque {
                    return false;
                }
                r.filter
                    .self_req
                    .iter()
                    .chain(r.filter.ctx_req.iter())
                    .any(|t| !present.get(*t as usize).copied().unwrap_or(true))
            })
            .collect()
    }

    /// Fold the index into the ephemeral `doc` snapshot as inline-style
    /// declarations so the W410A inline visibility / W415A stub geometry see
    /// class-hidden elements. Elements that already declare the property
    /// inline are left untouched (inline wins). Returns the number of nodes
    /// annotated.
    pub fn apply_to_document(&self, doc: &mut Document) -> usize {
        let t_start = std::time::Instant::now();
        let mut elements = 0usize;
        let len = doc.arena.len();
        // Two-phase: resolve against the untouched doc, then mutate, so the
        // synthetic `style` attrs can never influence selector matching.
        let mut updates: Vec<(NodeId, String)> = Vec::new();
        let mut scratch = ResolveScratch::default();
        scratch.dead = self.mark_dead(doc);
        for i in 0..len {
            let id = NodeId::new(i as u32);
            let Some(n) = doc.node(id) else { continue };
            if !n.is_element() {
                continue;
            }
            elements += 1;
            let res = self.resolve_with(doc, id, &mut scratch);
            if res.display.is_none() && res.visibility.is_none() {
                continue;
            }
            let inline = n.get_attr("style").unwrap_or("").to_string();
            let decls = css::parse_declarations(&inline);
            let inline_disp = decls
                .iter()
                .filter(|d| d.property.eq_ignore_ascii_case("display"))
                .last();
            let inline_vis = decls
                .iter()
                .filter(|d| d.property.eq_ignore_ascii_case("visibility"))
                .last();
            let has_display = inline_disp.is_some();
            let has_vis = inline_vis.is_some();
            // css-cascade: an author `!important` declaration beats an inline
            // normal declaration; inline `!important` beats everything.
            let disp_rule_wins = !has_display
                || (res.display_important
                    && !inline_disp.is_some_and(|d| d.important));
            let vis_rule_wins = !has_vis
                || (res.visibility_important
                    && !inline_vis.is_some_and(|d| d.important));
            let mut append = String::new();
            if disp_rule_wins {
                if let Some(v) = &res.display {
                    if v == "none" || (has_display && v != "none") {
                        append.push_str(";display:");
                        append.push_str(v);
                    }
                }
            }
            if vis_rule_wins {
                if let Some(v) = &res.visibility {
                    if matches!(v.as_str(), "visible" | "hidden" | "collapse") {
                        append.push_str(";visibility:");
                        append.push_str(v);
                    }
                }
            }
            if append.is_empty() {
                continue;
            }
            let new_style = if inline.is_empty() {
                append.trim_start_matches(';').to_string()
            } else {
                format!("{inline}{append}")
            };
            updates.push((id, new_style));
        }
        let mut changed = 0usize;
        for (id, style) in updates {
            if let Some(n) = doc.node_mut(id) {
                n.set_attr("style", &style);
                changed += 1;
            }
        }
        if vis_profile_on() {
            eprintln!(
                "vis_index: elements={elements} rules={} dead={} cands={} pruned={} matched={} updates={changed} apply_ms={:.3}",
                self.rules.len(),
                scratch.dead.iter().filter(|d| **d).count(),
                scratch.pruned + scratch.matched,
                scratch.pruned,
                scratch.matched,
                t_start.elapsed().as_secs_f64() * 1e3
            );
        }
        changed
    }
}

thread_local! {
    /// One-entry cache of the last built index (keyed by an FNV-1a hash of the
    /// concatenated sheets + sheet count). Geometry probes rebuild a fresh
    /// dom::Document per call with the same CSS, so the parse happens once per
    /// document/CSS rather than once per probe.
    ///
    /// KYVELIX-W745A: the entry also carries the epoch it was built under.
    /// W739A/W740A measured that this one-entry cache kept the **last closed
    /// page's** CSS index (its sheets + parsed rules) alive for the life of the
    /// process; a close of the last live target bumps the epoch and the entry
    /// is dropped on next use.
    static INDEX_CACHE: RefCell<Option<(u64, u64, Option<std::sync::Arc<VisibilityIndex>>)>> =
        const { RefCell::new(None) };
}

/// KYVELIX-W745A: bumped when the last live target closes (see
/// `note_last_target_closed`); an index built under an older epoch is dropped
/// instead of reused.
static INDEX_EPOCH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// KYVELIX-W745A: drop this thread's cached CSS index now; every other
/// thread's is dropped on its next lookup (called from `Target.closeTarget`
/// when the last live page target went away).
pub fn note_last_target_closed() {
    INDEX_EPOCH.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    INDEX_CACHE.with(|c| {
        *c.borrow_mut() = None;
    });
}

#[inline]
fn current_epoch() -> u64 {
    INDEX_EPOCH.load(std::sync::atomic::Ordering::Acquire)
}

fn fnv1a_parts(texts: &[String]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in &(texts.len() as u64).to_le_bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    for t in texts {
        for &b in &(t.len() as u64).to_le_bytes() {
            h ^= b as u64;
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
        for &b in t.as_bytes() {
            h ^= b as u64;
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    h
}

/// Cached [`VisibilityIndex::build`]. `None` means "no visibility-relevant
/// CSS — do not parse" (also cached, so repeated probes re-scan nothing).
pub fn cached_index(texts: &[String]) -> Option<std::sync::Arc<VisibilityIndex>> {
    cached_index_with(texts, 1280.0, 720.0, None)
}

/// KYVELIX-W468A: cached build with the real viewport + document base URL
/// (W467A `@media` evaluation). The cache key mixes the options so a
/// viewport change never reuses a stale index.
pub fn cached_index_with(
    texts: &[String],
    vw: f32,
    vh: f32,
    base_url: Option<&str>,
) -> Option<std::sync::Arc<VisibilityIndex>> {
    if texts.is_empty() {
        return None;
    }
    let mut key = fnv1a_parts(texts);
    for b in vw.to_bits().to_le_bytes().iter().chain(vh.to_bits().to_le_bytes().iter()) {
        key ^= *b as u64;
        key = key.wrapping_mul(0x0000_0100_0000_01b3);
    }
    if let Some(bu) = base_url {
        for &b in bu.as_bytes() {
            key ^= b as u64;
            key = key.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    let epoch = current_epoch();
    let hit = INDEX_CACHE.with(|c| {
        let mut slot = c.borrow_mut();
        match slot.as_ref() {
            // KYVELIX-W745A: an entry built before the last target close is
            // stale (it pins that page's sheets + parsed rules) - drop it.
            Some((e, _, _)) if *e != epoch => {
                *slot = None;
                None
            }
            Some((_, k, v)) if *k == key => Some(v.clone()),
            _ => None,
        }
    });
    if let Some(hit) = hit {
        return hit;
    }
    let opts = css::scrape::VisScanOptions {
        viewport_w: vw,
        viewport_h: vh,
        base_url,
        ..Default::default()
    };
    let built = VisibilityIndex::build_with(texts, &opts, None).map(std::sync::Arc::new);
    INDEX_CACHE.with(|c| {
        *c.borrow_mut() = Some((epoch, key, built.clone()));
    });
    built
}

/// KYVELIX-W468A: conservative "could this CSS hide anything?" check for the
/// native fast path. True when any sheet carries a visibility rule (including
/// matching `@media`), an `@import` (unresolved without a fetch), nested CSS,
/// or an unknown at-rule block.
pub fn css_may_hide(texts: &[String]) -> bool {
    let opts = css::scrape::VisScanOptions::default();
    for raw in texts {
        if raw.trim().is_empty() || !mentions_visibility_property(raw) {
            continue;
        }
        let res = css::scrape::scan_visibility_rules_with(raw, &opts);
        if !res.rules.is_empty() || !res.imports.is_empty() || res.nested_unresolved {
            return true;
        }
        if has_nested_style_rules(raw) {
            return true;
        }
    }
    false
}

/// Extract the `sheets` string array from a bridge payload (bounded).
pub fn payload_sheets(parsed: &serde_json::Value) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(list) = parsed.get("sheets").and_then(|v| v.as_array()) {
        let mut bytes = 0usize;
        for s in list {
            if out.len() >= MAX_SHEETS || bytes >= MAX_CSS_BYTES {
                break;
            }
            if let Some(t) = s.as_str() {
                if t.is_empty() {
                    continue;
                }
                bytes += t.len();
                out.push(t.to_string());
            }
        }
    }
    out
}

/// Build (cached) the index from a bridge payload and apply it to `doc`.
/// Returns the number of nodes annotated (0 when no visibility-relevant CSS).
pub fn apply_payload_sheets(parsed: &serde_json::Value, doc: &mut Document) -> usize {
    let texts = payload_sheets(parsed);
    if texts.is_empty() {
        return 0;
    }
    let vw = parsed
        .get("vw")
        .and_then(|v| v.as_f64())
        .filter(|v| v.is_finite() && *v > 0.0)
        .unwrap_or(1280.0) as f32;
    let vh = parsed
        .get("vh")
        .and_then(|v| v.as_f64())
        .filter(|v| v.is_finite() && *v > 0.0)
        .unwrap_or(720.0) as f32;
    let base_url = parsed
        .get("base_url")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty());
    match cached_index_with(&texts, vw, vh, base_url) {
        Some(index) => index.apply_to_document(doc),
        None => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc_with(html: &str) -> (Document, HashMap<String, NodeId>) {
        let doc = dom::parse_html(html);
        let mut map = HashMap::new();
        for i in 0..doc.arena.len() {
            let id = NodeId::new(i as u32);
            if let Some(n) = doc.node(id) {
                if let Some(v) = n.id() {
                    map.insert(v.to_string(), id);
                }
            }
        }
        (doc, map)
    }

    #[test]
    fn w423a_visibility_index_skips_irrelevant_css() {
        css::scrape::reset_css_diagnostics();
        let texts = vec!["#a{width:10px;color:red}\n.b{height:2px}".to_string()];
        assert!(VisibilityIndex::build(&texts).is_none());
        // Zero css parse / materialize / consumer touches for the no-op case.
        let d = css::scrape::css_diagnostics();
        assert_eq!(d.deferred_sheets_created, 0, "{d:?}");
        assert_eq!(d.sheets_materialized, 0, "{d:?}");
        assert_eq!(d.eager_sheet_parses, 0, "{d:?}");
        assert!(!css::scrape::css_consumer_touched(), "{d:?}");
    }

    #[test]
    fn w423a_class_id_tag_attr_display_and_visibility() {
        let css = r#"
            @media (max-width: 10px) { .media-hidden { display: none; } }
            @font-face { font-family: X; src: url(x.woff2); }
            @keyframes k { from { display: none; } to { display: none; } }
            .h-class { display: none; }
            #h-id { display: none; }
            span.tagged { display: none; }
            [data-hide] { display: none; }
            .v-hidden { visibility: hidden; }
            .anc.hidden-parent { display: none; }
            .imp { display: block; }
            .imp.on { display: none !important; }
            .winner-a { display: none; }
            .winner-b { display: block; }
            .inline-wins { display: none; }
            .vis-override { visibility: hidden; }
        "#;
        let html = r##"<html><body>
            <div id="h-class" class="h-class">A</div>
            <div id="h-id">B</div>
            <span id="h-tag" class="tagged">C</span>
            <div id="h-attr" data-hide="1">D</div>
            <div id="h-vis" class="v-hidden"><span id="child-vis-fix" style="visibility:visible">E</span></div>
            <div id="anc-wrap" class="anc hidden-parent"><div id="anc-child">F</div></div>
            <div id="h-imp" class="imp on">G</div>
            <div id="h-imp-ok" class="imp">H</div>
            <div id="h-order" class="winner-a winner-b">I</div>
            <div id="h-inline" class="inline-wins" style="display:block">J</div>
            <div id="h-media" class="media-hidden">K</div>
            <div id="plain">L</div>
        </body></html>"##;
        let texts = vec![css.to_string()];
        let (mut doc, ids) = doc_with(html);
        let index = VisibilityIndex::build(&texts).expect("index");
        // @media/@font-face/@keyframes skipped by the css parser: the only
        // .media-hidden rule is inside @media, which this engine drops.
        let media_id = ids["h-media"];
        assert_eq!(index.resolve(&doc, media_id).display, None);
        let changed = index.apply_to_document(&mut doc);
        assert!(changed >= 6, "{changed}");
        let dn = |id: NodeId| doc.inline_visibility(id).display_none;
        let vh = |id: NodeId| doc.inline_visibility(id).visibility_hidden;
        assert!(dn(ids["h-class"]));
        assert!(dn(ids["h-id"]));
        assert!(dn(ids["h-tag"]));
        assert!(dn(ids["h-attr"]));
        assert!(dn(ids["anc-wrap"]));
        assert!(doc.is_inline_hidden_subtree(ids["anc-child"]));
        assert!(dn(ids["h-imp"]));
        assert!(!dn(ids["h-imp-ok"]));
        assert!(!dn(ids["h-order"]), "later .winner-b display:block wins");
        assert!(!dn(ids["h-inline"]), "inline style wins over class");
        assert!(vh(ids["h-vis"]));
        // visibility:hidden keeps its box and a child visibility:visible
        // overrides the inherited hidden.
        assert!(!dn(ids["h-vis"]));
        assert!(!vh(ids["child-vis-fix"]));
        assert!(!dn(ids["plain"]));
        // Media rule ignored.
        assert!(!dn(ids["h-media"]));
    }

    #[test]
    fn w423a_important_beats_specificity_and_inline_presence() {
        let css = r#"
            #a { display: none; }
            .a { display: block !important; }
            .v { visibility: hidden; }
            .v.v { visibility: visible; }
            .force-hide { display: none !important; }
            .force-show { display: block !important; }
        "#;
        let html = r##"<html><body>
            <div id="a" class="a">x</div>
            <div id="v" class="v">y</div>
            <div id="fh" class="force-hide" style="display:block">z</div>
            <div id="fs" class="force-show" style="display:none">w</div>
        </body></html>"##;
        let (mut doc, ids) = doc_with(html);
        let index = VisibilityIndex::build(&[css.to_string()]).expect("index");
        index.apply_to_document(&mut doc);
        assert!(!doc.inline_visibility(ids["a"]).display_none);
        assert!(!doc.inline_visibility(ids["v"]).visibility_hidden);
        // Author !important beats inline normal; inline !important wins.
        assert!(doc.inline_visibility(ids["fh"]).display_none);
        assert!(!doc.inline_visibility(ids["fs"]).display_none);
    }

    #[test]
    fn w423a_cost_profile() {
        // Cost profile used by the wave report (run with --nocapture). Reads
        // the shared fixtures; silently no-ops when they are absent.
        let read = |p: &str| std::fs::read_to_string(p).ok();
        let hn = read("/tmp/opencode/w400a-hn.html");
        let big = read("/tmp/opencode/w411a-1mb.css");
        let extra = read("/tmp/opencode/w405a-fixtures/static/assets/extra.css");
        let ssr = read("/tmp/opencode/w405a-fixtures/ssr/assets/ssr.css");
        let spa = read("/tmp/opencode/w405a-fixtures/spa/assets/spa.css");
        let prof = |case: &str, texts: &[String]| {
            let bytes: usize = texts.iter().map(|t| t.len()).sum();
            let t = std::time::Instant::now();
            let built = VisibilityIndex::build(texts);
            let build_ms = t.elapsed().as_secs_f64() * 1e3;
            let (sheets, rules) = built
                .as_ref()
                .map(|i| (i.sheets_parsed, i.rules_indexed))
                .unwrap_or((0, 0));
            let mut line = format!(
                "index {case}: css_bytes={bytes} sheets={sheets} rules={rules} build_ms={build_ms:.3}"
            );
            if let (Some(h), Some(idx)) = (hn.as_ref(), built.as_ref()) {
                let mut doc = dom::parse_html(h);
                let t = std::time::Instant::now();
                let n = idx.apply_to_document(&mut doc);
                line.push_str(&format!(
                    " apply_ms={:.3} annotated={n}",
                    t.elapsed().as_secs_f64() * 1e3
                ));
            }
            eprintln!("{line}");
        };
        if let Some(c) = &extra {
            prof("no-visibility", std::slice::from_ref(c));
        }
        if let Some(c) = &ssr {
            prof("ssr-208B", std::slice::from_ref(c));
        }
        if let (Some(a), Some(b)) = (&ssr, &spa) {
            prof("fixtures-2", &[a.to_string(), b.to_string()]);
        }
        if let Some(c) = &big {
            prof("1mb", std::slice::from_ref(c));
        }
        // Cold vs cached batch reply (the second call hits the index cache).
        if let Some(c) = &ssr {
            std::env::set_var("KYVELIX_EXTRACTION_MODE", "1");
            std::env::set_var("KYVELIX_SCRAPE_LAZY_CSS", "1");
            std::env::set_var("KYVELIX_SCRAPE_STUB_GEOMETRY", "0");
            let nodes = r#"[
                {"t":1,"n":"html","a":{},"c":[1]},
                {"t":1,"n":"body","a":{},"c":[2,3]},
                {"t":1,"n":"div","a":{"id":"h","class":"css-hidden"},"c":[]},
                {"t":1,"n":"div","a":{"id":"v"},"c":[]}
            ]"#;
            let sheet = serde_json::to_string(c).unwrap();
            let req = format!(r#"{{"nodes":{nodes},"targets":[2,3],"sheets":[{sheet}]}}"#);
            let t = std::time::Instant::now();
            let a = crate::offset_bridge::inline_visibility_batch_reply(&req);
            let cold = t.elapsed().as_secs_f64() * 1e3;
            let t = std::time::Instant::now();
            let b = crate::offset_bridge::inline_visibility_batch_reply(&req);
            let warm = t.elapsed().as_secs_f64() * 1e3;
            eprintln!(
                "batch cold_ms={cold:.3} warm_ms={warm:.3} hidden={} warm_hidden={} visible={}",
                a["results"][0]["display_none"], b["results"][0]["display_none"], b["results"][1]["visible"]
            );
            // Annotation on a real fixture document (class-hidden element).
            if let (Some(h), Some(idx)) = (
                read("/tmp/opencode/w405a-fixtures/ssr/index.html"),
                VisibilityIndex::build(std::slice::from_ref(c)),
            ) {
                let mut doc = dom::parse_html(&h);
                let t = std::time::Instant::now();
                let n = idx.apply_to_document(&mut doc);
                eprintln!(
                    "apply ssr_fixture: annotated={n} ms={:.3}",
                    t.elapsed().as_secs_f64() * 1e3
                );
            }
            std::env::remove_var("KYVELIX_EXTRACTION_MODE");
            std::env::remove_var("KYVELIX_SCRAPE_LAZY_CSS");
            std::env::remove_var("KYVELIX_SCRAPE_STUB_GEOMETRY");
        }
    }

    #[test]
    fn w423a_payload_cap_is_bounded() {
        // More than MAX_SHEETS sheets: only the first MAX_SHEETS considered.
        let mut texts: Vec<String> = (0..(MAX_SHEETS + 4))
            .map(|i| format!(".c{i}{{display:none}}"))
            .collect();
        // Put the relevant rule first so it is not cut.
        texts.insert(0, ".keep{display:none}".to_string());
        let idx = VisibilityIndex::build(&texts).expect("index");
        assert_eq!(idx.sheets_parsed, MAX_SHEETS);
        // A sheet larger than MAX_CSS_BYTES is truncated at the cap.
        let mut big = String::from(".hidden{display:none}\n");
        while big.len() < MAX_CSS_BYTES + 4096 {
            big.push_str(".pad{color:red}\n");
        }
        let idx2 = VisibilityIndex::build(&[big]).expect("index2");
        assert_eq!(idx2.sheets_parsed, 1);
        assert!(idx2.rules_indexed >= 1);
    }

    #[test]
    fn w442a_scan_path_and_nested_fallback() {
        // Top-level scan path: no stylesheet materialization, same winners.
        css::scrape::reset_css_diagnostics();
        let flat = vec![
            ".h{display:none} .v{visibility:hidden} .h.on{display:block!important}".to_string(),
        ];
        let idx = VisibilityIndex::build(&flat).expect("scan index");
        assert_eq!(idx.rules_indexed, 3);
        assert_eq!(css::scrape::css_diagnostics().sheets_materialized, 0);
        let (doc, ids) = doc_with(
            r##"<html><body><div id="a" class="h on">A</div><div id="b" class="h">B</div><div id="c" class="v">C</div></body></html>"##,
        );
        assert!(!idx.resolve(&doc, ids["a"]).is_display_none());
        assert!(idx.resolve(&doc, ids["b"]).is_display_none());
        assert!(idx.resolve(&doc, ids["c"]).is_visibility_hidden());

        // Nested CSS takes the full materialize path (desugared rule).
        css::scrape::reset_css_diagnostics();
        let nested = vec![".parent{ .child{display:none} color:red }".to_string()];
        let idx = VisibilityIndex::build(&nested).expect("nested index");
        assert!(css::scrape::css_diagnostics().sheets_materialized >= 1);
        let (doc2, ids2) = doc_with(
            r##"<html><body><div class="parent"><span id="k" class="child">K</span></div></body></html>"##,
        );
        assert!(idx.resolve(&doc2, ids2["k"]).is_display_none());
    }

    /// KYVELIX-W775A: the compiled filter may only *prune* rules that the real
    /// matcher would have rejected. Brute-force every rule against every
    /// element and require `resolve` to agree, across the selector shapes the
    /// filter treats specially (`:has`, `+`, `~`, `:not`/`:is`, attributes,
    /// child vs descendant, duplicate compounds).
    #[test]
    fn w775a_compiled_filter_is_sound() {
        let css = r#"
            .p1 .c1 { display: none; }
            .p2 > .c1 { display: block; }
            .p3 { visibility: hidden; }
            .c2 + .c3 { display: none; }
            .c4 ~ .c5 { display: none; }
            .q:has(.inner) .c6 { display: none; }
            div.c7 .c8 { display: none; }
            [data-x] .c9 { display: none; }
            .nosuchclass .c1 { display: none; }
            #hid { display: none; }
            .c1.alt { display: block; }
            .inner .c9 { visibility: hidden; }
        "#;
        let html = r##"<html><body>
            <div class="p1"><span id="a" class="c1">A</span></div>
            <div class="p2"><span id="b" class="c1">B</span></div>
            <div class="p3"><span id="c">C</span></div>
            <div><p class="c2">P</p><p id="d" class="c3">D</p><p id="e" class="c5">E</p><p class="c4">F</p></div>
            <div class="q"><i class="inner">i</i><b id="f" class="c6">F</b></div>
            <div class="q"><b id="g" class="c6">G</b></div>
            <div class="c7"><i id="h" class="c8">H</i></div>
            <div><i id="j" class="c9">J</i></div>
            <div data-x="1"><i id="k" class="c9">K</i></div>
            <div id="hid">Z</div>
            <span id="l" class="c1 alt">L</span>
            <div class="inner"><i id="m" class="c9">M</i></div>
        </body></html>"##;
        let (doc, _ids) = doc_with(html);
        let idx = VisibilityIndex::build(&[css.to_string()]).expect("index");
        assert!(idx.rules_indexed >= 10, "{}", idx.rules_indexed);
        let check_all = |doc: &Document, scratch: &mut ResolveScratch| {
            for i in 0..doc.arena.len() {
                let id = NodeId::new(i as u32);
                let Some(n) = doc.node(id) else { continue };
                if !n.is_element() {
                    continue;
                }
                // Brute force: every indexed rule through the real matcher.
                let mut bd: Option<((bool, (u32, u32, u32), usize), Option<String>)> = None;
                let mut bv: Option<((bool, (u32, u32, u32), usize), Option<String>)> = None;
                for r in &idx.rules {
                    if !r.selector.matches(doc, id) {
                        continue;
                    }
                    if let Some(v) = &r.display {
                        let key = (r.display_important, r.specificity, r.order);
                        if bd.as_ref().is_none_or(|(b, _)| key > *b) {
                            bd = Some((key, Some(v.clone())));
                        }
                    }
                    if let Some(v) = &r.visibility {
                        let key = (r.visibility_important, r.specificity, r.order);
                        if bv.as_ref().is_none_or(|(b, _)| key > *b) {
                            bv = Some((key, Some(v.clone())));
                        }
                    }
                }
                let got = idx.resolve_with(doc, id, scratch);
                assert_eq!(got.display, bd.and_then(|(_, v)| v), "display @{i}");
                assert_eq!(got.visibility, bv.and_then(|(_, v)| v), "visibility @{i}");
            }
        };
        // Pass 1: per-element filter only.
        let mut scratch = ResolveScratch::default();
        check_all(&doc, &mut scratch);
        assert!(scratch.pruned > 0, "pruned={} matched={}", scratch.pruned, scratch.matched);
        // Pass 2: with the document-level dead-rule pre-filter armed.
        let mut scratch2 = ResolveScratch {
            dead: idx.mark_dead(&doc),
            ..Default::default()
        };
        assert!(scratch2.dead.iter().any(|d| *d), "no rule should be dead here");
        check_all(&doc, &mut scratch2);
        assert!(scratch2.pruned > 0);
        let checked = scratch.pruned as usize + scratch.matched as usize;
        assert!(checked > 10, "{checked}");

        // Pass 3: a document that uses almost none of the sheet's classes —
        // the dead-rule pre-filter must prune everything and change nothing.
        let (doc3, ids3) = doc_with(
            r##"<html><body><div class="p1"><span id="a" class="c1">A</span></div><div id="hid">Z</div></body></html>"##,
        );
        let mut scratch3 = ResolveScratch {
            dead: idx.mark_dead(&doc3),
            ..Default::default()
        };
        assert!(scratch3.dead.iter().filter(|d| **d).count() >= 6);
        check_all(&doc3, &mut scratch3);
        assert!(doc3.inline_visibility(ids3["hid"]).display_none
            || idx.resolve(&doc3, ids3["hid"]).is_display_none());
    }
}
