//! KYVELIX-W124A: the offset-geometry bridge (cssom view + layout).
//!
//! ## Why a bridge at all
//!
//! The prelude's DOM is a **live JS object graph**; `dom::Document` is a
//! parse-time snapshot that never sees JS mutations (`appendChild`,
//! `style.cssText = …`, `insertRule`). So the Rust layout engine cannot be
//! pointed at "the document" — there is nothing to point at. The bridge
//! therefore takes a **serialized snapshot of the live JS DOM** from the
//! prelude, rebuilds an equivalent `dom::Document`, runs the real
//! css → layout → offset pipeline, and answers with the geometry.
//!
//! ## Wire format (one JSON string in, one JSON string out)
//!
//! Request:
//! ```text
//! { "vw": <viewport width>, "vh": <viewport height>,
//!   "sheets": [ "<cssText>", … ],       // document order, global cascade
//!   "nodes":  [ <flat pre-order array> ],
//!   "target": <index into nodes, or -1> }
//! ```
//! A node is `{"t":1,"n":tag,"a":{…attrs},"s":inlineStyle,"c":[childIdx]}`
//! for an element, `{"t":3,"v":text}`, `{"t":8,"v":comment}`,
//! `{"t":7,"target":…,"data":…}` (processing instruction) or
//! `{"t":10,"n":name}` (doctype). Any other type degrades to an empty
//! comment so the flat indices stay aligned.
//!
//! Response:
//! ```text
//! { "ok": true, "op": <offsetParent node index | null>,
//!   "l":…, "t":…, "w":…, "h":…,          // offsetLeft/Top/Width/Height
//!   "cl":…, "ct":…, "cw":…, "ch":…,      // clientLeft/Top/Width/Height
//!   "sw":…, "sh":…,                      // scrollWidth/Height
//!   "mx":…|null, "my":…|null,            // max scroll offsets (layout)
//!   "rx":…, "ry":…, "rw":…, "rh":… }     // getBoundingClientRect
//! ```
//! `ok:false` means "no box for the target" (detached, `display:none`, a
//! shadow subtree, or an unmodelled construct) — the caller keeps its own
//! JS-side answer in that case, which is what keeps this bridge strictly
//! additive.
//!
//! ## Cost control
//!
//! One memo entry per registration, keyed by an FNV-1a hash of the whole
//! request payload. A page that reads `offsetLeft` in a loop (or reads it
//! for many elements in one task with no DOM change in between) pays for
//! the layout once. The memo is held in an `Arc<Mutex<…>>` captured by the
//! host-fn closure — deliberately NOT a `static`, so nothing here needs
//! `dom::Document: Send`.

use dom::node::NodeId;
use dom::Document;
use serde_json::{json, Value};

/// FNV-1a 64-bit over the payload — the memo key.
fn fnv1a(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// One memoized answer: the payload hash it was computed from and the
/// reply (already in prelude-index space, so it is `Send`).
type Memo = std::sync::Arc<std::sync::Mutex<Option<(u64, Value)>>>;

/// A node allocated during the rebuild, plus the flat indices it parents.
struct FlatNode {
    id: NodeId,
    children: Vec<usize>,
}

/// Rebuild a `dom::Document` from the prelude's flat pre-order array.
///
/// Returns the document and the `index -> NodeId` map. Two passes: allocate
/// every node first (so a child can be linked to a parent allocated later in
/// the array), then wire the tree. Used directly by the W416A inline-visibility
/// batch hook (which has no single target).
fn build_document_arena(payload: &Value) -> Option<(Document, Vec<Option<NodeId>>)> {
    let nodes = payload.get("nodes")?.as_array()?;
    // Viewport-relative lengths are rewritten in inline styles too, so the
    // rebuild needs the same viewport the sheet pass uses.
    let vw = payload
        .get("vw")
        .and_then(|v| v.as_f64())
        .filter(|v| v.is_finite() && *v > 0.0)
        .unwrap_or(1280.0) as f32;
    let vh = payload
        .get("vh")
        .and_then(|v| v.as_f64())
        .filter(|v| v.is_finite() && *v > 0.0)
        .unwrap_or(0.0) as f32;
    let mut doc = Document::new();
    let mut ids: Vec<Option<NodeId>> = Vec::with_capacity(nodes.len());
    let mut flat: Vec<FlatNode> = Vec::with_capacity(nodes.len());

    for n in nodes {
        let t = n.get("t").and_then(|v| v.as_u64()).unwrap_or(0);
        let id = match t {
            1 => {
                let tag = n.get("n").and_then(|v| v.as_str()).unwrap_or("div");
                let id = doc.create_element(tag);
                // Attributes (the `style` attribute is what
                // `compute_document_styles` reads as the inline style).
                if let Some(attrs) = n.get("a").and_then(|v| v.as_object()) {
                    if let Some(node) = doc.node_mut(id) {
                        for (k, v) in attrs {
                            let val = match v {
                                Value::String(s) => s.clone(),
                                Value::Null => String::new(),
                                other => other.to_string(),
                            };
                            // Only the `style` attribute carries lengths.
                            let val = if k.eq_ignore_ascii_case("style") {
                                resolve_viewport_units(&strip_css_comments(&val), vw, vh)
                            } else {
                                val
                            };
                            node.set_attr(k, &val);
                        }
                    }
                }
                // An explicit inline-style field wins over the attribute
                // (the prelude keeps them separate when the attribute was
                // never written).
                if let Some(s) = n.get("s").and_then(|v| v.as_str()) {
                    if !s.is_empty() {
                        let s = resolve_viewport_units(&strip_css_comments(s), vw, vh);
                        if let Some(node) = doc.node_mut(id) {
                            node.set_attr("style", &s);
                        }
                    }
                }
                if let Some(idv) = n.get("i").and_then(|v| v.as_str()) {
                    doc.register_id(idv, id);
                }
                id
            }
            3 => {
                let v = n.get("v").and_then(|v| v.as_str()).unwrap_or("");
                doc.create_text(v)
            }
            8 => {
                let v = n.get("v").and_then(|v| v.as_str()).unwrap_or("");
                doc.create_comment(v)
            }
            7 => {
                let tgt = n.get("target").and_then(|v| v.as_str()).unwrap_or("");
                let d = n.get("data").and_then(|v| v.as_str()).unwrap_or("");
                doc.create_processing_instruction(tgt, d)
            }
            10 => {
                let name = n.get("n").and_then(|v| v.as_str()).unwrap_or("html");
                doc.create_doctype(name, "", "")
            }
            // Unknown / document node: an empty comment keeps the flat
            // indices aligned without inventing structure.
            _ => doc.create_comment(""),
        };
        ids.push(Some(id));
        let children: Vec<usize> = n
            .get("c")
            .and_then(|v| v.as_array())
            .map(|a| a.iter().filter_map(|x| x.as_u64().map(|u| u as usize)).collect())
            .unwrap_or_default();
        flat.push(FlatNode { id, children });
    }

    // Pass 2: link. A parentless node is a document-level child.
    for (idx, f) in flat.iter().enumerate() {
        if f.children.is_empty() {
            continue;
        }
        for &c in &f.children {
            if let Some(cid) = ids.get(c).copied().flatten() {
                let _ = doc.append_child(f.id, cid);
            }
        }
        let _ = idx;
    }
    for f in &flat {
        if doc.arena.parent(f.id).is_none() {
            doc.document_children.push(f.id);
        }
    }

    Some((doc, ids))
}

/// Rebuild a `dom::Document` and resolve the request's target node.
fn build_document(payload: &Value) -> Option<(Document, Vec<Option<NodeId>>, NodeId)> {
    let (doc, ids) = build_document_arena(payload)?;
    let target_idx = payload.get("target").and_then(|v| v.as_i64()).unwrap_or(-1);
    let target = if target_idx < 0 {
        return None;
    } else {
        match ids.get(target_idx as usize).copied().flatten() {
            Some(id) => id,
            None => return None,
        }
    };
    Some((doc, ids, target))
}

/// Compute the offset geometry for one serialized snapshot.
///
/// `Ok(reply)` is always a valid JSON object; `ok:false` inside it means
/// "no box — keep the JS-side answer".
/// True when every geometry field the prelude consumes is finite.
///
/// A layout feature the Rust engine does not model (e.g. a vertical writing
/// mode) can yield NaN/Inf; reporting `ok:true` with those would poison the
/// JS-side arithmetic (`200 - (NaN + 30)`), so the prelude falls back to its
/// flow model instead.
fn geometry_is_finite(geom: &layout::offset::OffsetGeom, rect: &layout::Rect) -> bool {
    [
        geom.offset_left, geom.offset_top, geom.offset_width, geom.offset_height,
        geom.client_left, geom.client_top, geom.client_width, geom.client_height,
        geom.scroll_width, geom.scroll_height,
        rect.x, rect.y, rect.width, rect.height,
    ]
    .iter()
    .all(|v| v.is_finite())
}

/// Rewrite viewport-relative dimensions to absolute `px`, so the Rust layout
/// engine — which never resolves `vh`/`vw`/… — sees a length it understands.
///
/// Nothing in `crates/layout` ever sets `UsedValueContext::viewport`, so a
/// `100vh` dimension reaches the box tree unresolved and lays out as 0. The
/// bridge knows the real viewport size (the prelude sends it), so it is the
/// right place to do the arithmetic.
///
/// The rewrite is deliberately conservative: it only touches a number
/// immediately followed by a viewport unit, and it copies CSS strings,
/// comments and `url()` tokens verbatim, where such a sequence is data rather
/// than a dimension. A unit whose base is unknown (viewport size 0) is left
/// alone, which reproduces the engine's own "unresolved" behaviour.
///
/// `vi`/`vb` are mapped to the horizontal-tb axes (inline = width, block =
/// height); a vertical writing mode would swap them, which this bridge does
/// not model.
/// Remove CSS comments from a stylesheet before it reaches the Rust parser.
///
/// `crates/css` does not model `/* … */`. Measured on the live engine: a
/// comment before a selector makes the parser drop the whole rule
/// (`/* lead */ #b { width: 200px; height: 100px; }` lays out 1024×0), and a
/// comment inside a block makes it drop the declaration that follows — which
/// is exactly the shape of WPT `css/cssom/support/getComputedStyle-insets.js`,
/// whose `/* Content area: 100px tall, 200px wide */` sits between `#container-
/// for-inflow {` and `height: 100px`, so the container laid out 0 tall and
/// every percentage in the insets tests resolved against the wrong box.
///
/// Comments are semantically inert, so removing them cannot change the
/// cascade. A naive scan would still corrupt `content: "/*"`, so strings are
/// copied verbatim (as in `resolve_viewport_units`) and each comment becomes a
/// single space so that `a/*x*/b` cannot glue into `ab`.
pub(crate) fn strip_css_comments(css: &str) -> String {
    if !css.contains("/*") {
        return css.to_string();
    }
    let b = css.as_bytes();
    let mut out = String::with_capacity(css.len());
    let mut i = 0usize;
    while i < b.len() {
        if b[i] == b'"' || b[i] == b'\'' {
            let quote = b[i];
            let start = i;
            i += 1;
            while i < b.len() {
                let c = b[i];
                i += 1;
                if c == b'\\' && i < b.len() {
                    i += 1;
                } else if c == quote {
                    break;
                }
            }
            out.push_str(&css[start..i]);
            continue;
        }
        if b[i] == b'/' && i + 1 < b.len() && b[i + 1] == b'*' {
            i += 2;
            while i < b.len() {
                if b[i] == b'*' && i + 1 < b.len() && b[i + 1] == b'/' {
                    i += 2;
                    break;
                }
                i += 1;
            }
            out.push(' ');
            continue;
        }
        let len = utf8_char_len(b[i]);
        out.push_str(&css[i..i + len]);
        i += len;
    }
    out
}

fn resolve_viewport_units(css: &str, vw: f32, vh: f32) -> String {
    if vw <= 0.0 && vh <= 0.0 {
        return css.to_string();
    }
    let b = css.as_bytes();
    let mut out = String::with_capacity(css.len());
    let mut i = 0usize;
    while i < b.len() {
        // Strings: copy the whole token verbatim (byte-exact, so multi-byte
        // UTF-8 inside a string survives), honouring backslash escapes.
        if b[i] == b'"' || b[i] == b'\'' {
            let quote = b[i];
            let start = i;
            i += 1;
            while i < b.len() {
                let c = b[i];
                i += 1;
                if c == b'\\' && i < b.len() {
                    i += 1;
                } else if c == quote {
                    break;
                }
            }
            out.push_str(&css[start..i]);
            continue;
        }
        // Comments: copy verbatim.
        if b[i] == b'/' && i + 1 < b.len() && b[i + 1] == b'*' {
            let start = i;
            i += 2;
            while i < b.len() {
                if b[i] == b'*' && i + 1 < b.len() && b[i + 1] == b'/' {
                    i += 2;
                    break;
                }
                i += 1;
            }
            out.push_str(&css[start..i]);
            continue;
        }
        // url(...): copy verbatim up to the closing paren, so an unquoted URL
        // such as `img100vh.png` is not turned into `img768px.png`.
        if starts_with_ci(b, i, b"url(") {
            let start = i;
            while i < b.len() && b[i] != b')' {
                i += 1;
            }
            if i < b.len() {
                i += 1;
            }
            out.push_str(&css[start..i]);
            continue;
        }
        // A dimension: [sign] digits [. digits] followed by a unit. The number
        // must not be glued to an identifier (`--foo-100vh`, `a100vh`), and it
        // must not be preceded by one either.
        if is_dim_start(b, i) && !preceded_by_ident(b, i) {
            let num_start = i;
            let mut j = i;
            if b[j] == b'+' || b[j] == b'-' {
                j += 1;
            }
            let mut digits = false;
            while j < b.len() && b[j].is_ascii_digit() {
                digits = true;
                j += 1;
            }
            if j < b.len() && b[j] == b'.' {
                j += 1;
                while j < b.len() && b[j].is_ascii_digit() {
                    digits = true;
                    j += 1;
                }
            }
            if digits {
                let unit_start = j;
                let mut k = j;
                while k < b.len() && b[k].is_ascii_alphabetic() {
                    k += 1;
                }
                let unit = css[unit_start..k].to_ascii_lowercase();
                let base = match unit.as_str() {
                    "vw" | "vi" => Some(vw),
                    "vh" | "vb" => Some(vh),
                    "vmin" => Some(vw.min(vh)),
                    "vmax" => Some(vw.max(vh)),
                    _ => None,
                };
                if let Some(base) = base.filter(|v| *v > 0.0) {
                    if let Ok(n) = css[num_start..unit_start].parse::<f64>() {
                        // `100vh` is 100% of the viewport height.
                        out.push_str(&format!("{}px", n * f64::from(base) / 100.0));
                        i = k;
                        continue;
                    }
                }
                // Not a viewport unit (or an unknown base): copy the number and
                // let the unit be copied by the next iteration.
                out.push_str(&css[num_start..unit_start]);
                i = unit_start;
                continue;
            }
        }
        // Anything else: copy one whole UTF-8 character.
        let len = utf8_char_len(b[i]);
        out.push_str(&css[i..i + len]);
        i += len;
    }
    out
}

fn starts_with_ci(b: &[u8], i: usize, pat: &[u8]) -> bool {
    i + pat.len() <= b.len()
        && b[i..i + pat.len()]
            .iter()
            .zip(pat)
            .all(|(a, p)| a.to_ascii_lowercase() == *p)
}

fn is_dim_start(b: &[u8], i: usize) -> bool {
    let c = b[i];
    if c.is_ascii_digit() {
        return true;
    }
    if c == b'.' {
        return i + 1 < b.len() && b[i + 1].is_ascii_digit();
    }
    if c == b'+' || c == b'-' {
        if i + 1 >= b.len() {
            return false;
        }
        let d = b[i + 1];
        return d.is_ascii_digit()
            || (d == b'.' && i + 2 < b.len() && b[i + 2].is_ascii_digit());
    }
    false
}

fn preceded_by_ident(b: &[u8], i: usize) -> bool {
    i > 0 && (b[i - 1].is_ascii_alphanumeric() || b[i - 1] == b'_' || b[i - 1] == b'-')
}

fn utf8_char_len(first: u8) -> usize {
    if first < 0x80 {
        1
    } else if first >> 5 == 0b110 {
        2
    } else if first >> 4 == 0b1110 {
        3
    } else if first >> 3 == 0b11110 {
        4
    } else {
        1
    }
}

pub fn offset_geometry_reply(payload: &str) -> Value {
    let parsed: Value = match serde_json::from_str(payload) {
        Ok(v) => v,
        Err(_) => return json!({ "ok": false }),
    };
    let Some((mut doc, ids, target)) = build_document(&parsed) else {
        return json!({ "ok": false });
    };

    // The prelude sends the real viewport size. Both halves matter:
    //
    // * `layout_with_viewport` makes the initial containing block (and so the
    //   `position: fixed` containing block) the real viewport instead of the
    //   document height.
    // * Rust layout never resolves viewport-relative *lengths* — nothing in
    //   `crates/layout` ever sets `UsedValueContext::viewport`, so `100vh`
    //   reaches the box tree unresolved and lays out as 0. The bridge therefore
    //   rewrites `vh`/`vw`/`vmin`/`vmax`/`vi`/`vb` dimensions to `px` before
    //   the sheets are parsed (`resolve_viewport_units`). Without that, WPT
    //   dom/events/scrolling/scrollend-event-not-fired-on-no-scroll — whose
    //   only tall element is a `100vh` spacer — sees the root element's
    //   delegated `scrollHeight` collapse and fails its
    //   `scrollHeight > clientHeight` guard.
    //
    // A missing/non-positive height keeps the "unknown" behaviour.
    let vw = parsed
        .get("vw")
        .and_then(|v| v.as_f64())
        .filter(|v| v.is_finite() && *v > 0.0)
        .unwrap_or(1280.0) as f32;
    let vh = parsed
        .get("vh")
        .and_then(|v| v.as_f64())
        .filter(|v| v.is_finite() && *v > 0.0)
        .unwrap_or(0.0) as f32;

    // KYVELIX-W416A: scrape mode answers geometry from the W409A/W415A stub
    // provider — BEFORE any cascade runs or the layout engine sees the
    // document. This is the no-render scraping path: the fixed stub numbers
    // are deterministic per persona and consistent with the prelude's
    // window/screen surface (W413A). KYVELIX-W423A: when lazy CSS is on, the
    // visibility-only index (display/visibility rules only, bounded, cached)
    // is folded into the ephemeral snapshot first so class-hidden boxes are
    // zero — still no full cascade / no layout.
    let flags = crate::scrape_wire::scrape_flags();
    if flags.stub_geometry {
        if flags.lazy_css {
            crate::vis_index::apply_payload_sheets(&parsed, &mut doc);
        }
        let cfg = crate::scrape_wire::stub_config(vw, vh);
        if let Some(sg) = layout::stub::stub_geometry_for_node(&doc, target, &cfg) {
            let op_index = sg
                .geom
                .offset_parent_node
                .and_then(|pn| ids.iter().position(|&c| c == Some(pn)));
            return json!({
                "ok": true,
                "op": op_index,
                "l": sg.geom.offset_left,
                "t": sg.geom.offset_top,
                "w": sg.geom.offset_width,
                "h": sg.geom.offset_height,
                "cl": sg.geom.client_left,
                "ct": sg.geom.client_top,
                "cw": sg.geom.client_width,
                "ch": sg.geom.client_height,
                "sw": sg.geom.scroll_width,
                "sh": sg.geom.scroll_height,
                "rx": sg.rect.x,
                "ry": sg.rect.y,
                "rw": sg.rect.width,
                "rh": sg.rect.height,
                "mx": Value::Null,
                "my": Value::Null,
            });
        }
        // The stub provider only declines for non-elements / out-of-range
        // targets: keep the JS-side answer rather than falling through to a
        // full cascade+layout the scraping path must not run.
        return json!({ "ok": false });
    }

    // Stylesheets: `parse_with_order_mode` hands back the next cascade order
    // so several sheets keep one global order (author order, not per-sheet).
    // KYVELIX-W411A: under the lazy gate the sheet is a deferred shell; the
    // cascade below (`compute_document_styles`) materializes it because real
    // layout needs the rules — scraping mode never reaches this branch.
    let style_mode = crate::scrape_wire::style_mode(&flags);
    let mut sheets = Vec::new();
    let mut order = 0usize;
    if let Some(list) = parsed.get("sheets").and_then(|v| v.as_array()) {
        for s in list {
            let text = match s {
                Value::String(t) => t.as_str(),
                _ => continue,
            };
            let rewritten = resolve_viewport_units(&strip_css_comments(text), vw, vh);
            let (sheet, next) =
                css::StyleSheet::parse_with_order_mode(&rewritten, order, style_mode);
            order = next;
            sheets.push(sheet);
        }
    }

    // KYVELIX-W771A: real full-compat `@container` geometry. The two-pass
    // entry point cascades, lays out, re-cascades against each element's
    // nearest eligible query-container ancestor's measured content box, then
    // re-lays out. The gate inside returns exactly the single pass above (same
    // styles, same tree, no second pass) on a page without `@container` rules,
    // and in stub-geometry (extraction) mode.
    let (_, tree) = layout::layout_with_container_queries(&doc, &sheets, vw, vh);

    let Some(geom) = layout::offset::offset_geometry_for_node(target, &tree) else {
        return json!({ "ok": false });
    };
    let Some(rect) = layout::offset::bounding_client_rect_for_node(target, &tree) else {
        return json!({ "ok": false });
    };

    // KYVELIX-W124A: a layout feature the Rust engine does not model (e.g. a
    // vertical writing mode) can yield non-finite values. Reporting `ok:true`
    // with NaN would poison the JS-side arithmetic (`200 - (NaN + 30)`), so
    // fall back to the flow model instead.
    if !geometry_is_finite(&geom, &rect) {
        return json!({ "ok": false });
    }

    // The offsetParent as a flat prelude index (None → null).
    let op_index = geom
        .offset_parent_node
        .and_then(|pn| ids.iter().position(|&c| c == Some(pn)));

    // KYVELIX-W173A: the maximum scroll offsets. The prelude's JS flow model
    // answers `scrollWidth - clientWidth`, which is right for a block box but
    // wrong for a scroller whose content is absolutely positioned, floated or
    // in a nested scroll container — the layout engine knows the real
    // scrollable overflow, so report it and let the JS side prefer it (it
    // keeps its own answer when the bridge is silent, so this stays additive).
    // `None` (no box / inline box) falls back to `null`, which the prelude
    // treats as "use the JS flow model".
    let (mx, my) = layout::offset::max_scroll_offset_for_node(target, &tree)
        .map(|(x, y)| (Some(x), Some(y)))
        .unwrap_or((None, None));

    json!({
        "ok": true,
        "op": op_index,
        "l": geom.offset_left,
        "t": geom.offset_top,
        "w": geom.offset_width,
        "h": geom.offset_height,
        "cl": geom.client_left,
        "ct": geom.client_top,
        "cw": geom.client_width,
        "ch": geom.client_height,
        "sw": geom.scroll_width,
        "sh": geom.scroll_height,
        "rx": rect.x,
        "ry": rect.y,
        "rw": rect.width,
        "rh": rect.height,
        "mx": mx,
        "my": my,
    })
}

// ---------------------------------------------------------------------------
// KYVELIX-W134A: the computed-style bridge (cssom view).
//
// `CSS.getComputedStyleForNode` used to answer with three hardcoded
// properties (`display: block`, `color: rgb(0, 0, 0)`, `font-size: 16px`)
// no matter which node was asked about, so every DevTools consumer — and any
// CDP client that inspects a page's computed style — read fiction. The real
// path is the same cascade the layout bridge already runs
// (`css::compute_document_styles`); only the serialization differs.
//
// Two things the offset bridge does not need had to be solved here:
//
// * **Where the author cascade lives.** `compute_document_styles` takes the
//   sheets as an argument, and the CDP handler only holds a `dom::Document`.
//   `<style>` element text is the one place the author rules survive in that
//   snapshot, so `document_sheets` walks the arena and collects it (comments
//   stripped, exactly as the offset bridge does, because `crates/css` does
//   not model `/* … */`).
//
// * **Which properties to report.** `ComputedStyle` exposes lookups but no
//   iterator, and a hardcoded list is what the stub was. The property set is
//   therefore *derived*: the union of the declarations the matched rules
//   carry, the declarations the inline `style` attribute carries, and the UA
//   `display` default. That is precisely the set this engine computes a value
//   for, so the reply grows with the cascade instead of being pinned.
// ---------------------------------------------------------------------------

/// Every author stylesheet embedded in `doc`, in document order, sharing one
/// global cascade order (author order, not per-sheet).
///
/// `<style>` text is the only author CSS a `dom::Document` retains — `<link>`
/// stylesheets are fetched by `net` and never reach the snapshot — so this is
/// the complete author cascade available to a CDP handler.
fn document_sheets(doc: &Document) -> std::sync::Arc<Vec<css::StyleSheet>> {
    document_sheets_with_extra(doc, &[])
}

/// KYVELIX-W589A: bounded content-addressed cache of parsed `<style>` /
/// external sheets. A `css::StyleSheet` is not `Clone` (deferred shells own
/// interior-mutable state) but is `Sync`, so the parsed vec is shared behind
/// an `Arc` and passed to the cascade as `&[StyleSheet]`. The key is the
/// ordered sequence of (fnv1a hash, byte length) of every raw sheet text plus
/// the style mode; base orders are a pure function of that sequence, so a hit
/// is exactly equivalent to re-parsing. Unchanged `<style>` elements across
/// mutation epochs (and repeat computed-style misses) reparse zero CSS.
struct SheetParseEntry {
    mode_lazy: bool,
    sigs: Vec<(u64, u64)>,
    sheets: std::sync::Arc<Vec<css::StyleSheet>>,
    /// KYVELIX-W615A: total raw text bytes this entry retains (byte budget).
    bytes: usize,
}

static SHEET_PARSE_CACHE: std::sync::OnceLock<std::sync::Mutex<Vec<SheetParseEntry>>> =
    std::sync::OnceLock::new();
// KYVELIX-W611A: 6 -> 12. A heavy page routinely has more than six distinct
// <style> text sets across mutation epochs; the old cap evicted and re-parsed
// CSS on every miss. Bounded and content-addressed, so a hit stays exact.
const SHEET_PARSE_CACHE_MAX: usize = 12;
// KYVELIX-W615A: W614A #12 — the cache was process-global and NEVER cleared,
// so a heavy page retained tens of MB across navigations/tabs. Bound the total
// retained sheet bytes AND clear it on target close (`clear_sheet_parse_cache`).
const SHEET_PARSE_CACHE_BYTES: usize = 8 * 1024 * 1024;

/// KYVELIX-W615A: drop every cached parsed sheet (called on target close).
pub fn clear_sheet_parse_cache() {
    if let Some(cache) = SHEET_PARSE_CACHE.get() {
        let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
        guard.clear();
    }
}

/// KYVELIX-W615A: collect the non-empty `<style>` text bodies in document
/// order (O(arena)). Split out of [`document_sheets_with_extra`] so the
/// computed-style host fn can memoize the result by (generation, epoch) and
/// skip the arena walk on a repeat miss (W614A #11).
pub fn collect_style_texts(doc: &Document) -> Vec<String> {
    let mut texts: Vec<String> = Vec::new();
    for idx in 0..doc.arena.len() {
        let id = NodeId::new(idx as u32);
        let Some(node) = doc.node(id) else {
            continue;
        };
        if !node.tag_name().is_some_and(|t| t.eq_ignore_ascii_case("style")) {
            continue;
        }
        let text = doc.text_content(id);
        if text.trim().is_empty() {
            continue;
        }
        texts.push(text);
    }
    texts
}

/// KYVELIX-W615A: build (or fetch from the content-addressed cache) the parsed
/// sheets from pre-collected `<style>` texts + external bodies.
fn sheets_from_style_and_extra(
    style_texts: &[String],
    extra_css: &[String],
) -> std::sync::Arc<Vec<css::StyleSheet>> {
    // KYVELIX-W411A/W416A: the scrape lazy gate parses <style> text into
    // deferred shells (zero-copy `parse_deferred`); the cascade/computed-style
    // query below is a real CSS consumer and materializes them.
    let style_mode = crate::scrape_wire::style_mode(&crate::scrape_wire::scrape_flags());
    let lazy = style_mode.is_lazy();
    let mut sigs: Vec<(u64, u64)> = Vec::new();
    let mut bytes: usize = 0;
    for text in style_texts {
        sigs.push((fnv1a(text.as_bytes()), text.len() as u64));
        bytes += text.len();
    }
    for css_text in extra_css {
        if css_text.trim().is_empty() {
            continue;
        }
        sigs.push((fnv1a(css_text.as_bytes()), css_text.len() as u64));
        bytes += css_text.len();
    }
    let cache = SHEET_PARSE_CACHE.get_or_init(|| std::sync::Mutex::new(Vec::new()));
    {
        let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pos) = guard
            .iter()
            .position(|e| e.mode_lazy == lazy && e.sigs == sigs)
        {
            let hit = guard.swap_remove(pos);
            let sheets = hit.sheets.clone();
            // MRU: re-insert at the front.
            guard.insert(0, hit);
            return sheets;
        }
    }
    let mut sheets = Vec::with_capacity(style_texts.len() + extra_css.len());
    let mut order = 0usize;
    for text in style_texts.iter().chain(extra_css.iter()) {
        if text.trim().is_empty() {
            continue;
        }
        let stripped = strip_css_comments(text);
        if lazy {
            let sheet = css::StyleSheet::parse_deferred(stripped, order);
            sheets.push(sheet);
        } else {
            let (sheet, next) =
                css::StyleSheet::parse_with_order_mode(&stripped, order, style_mode);
            order = next;
            sheets.push(sheet);
        }
    }
    let sheets = std::sync::Arc::new(sheets);
    {
        let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
        guard.insert(
            0,
            SheetParseEntry {
                mode_lazy: lazy,
                sigs,
                sheets: sheets.clone(),
                bytes,
            },
        );
        // Entry cap + byte budget: drop LRU (back) entries until within bounds.
        let mut total: usize = guard.iter().map(|e| e.bytes).sum();
        while guard.len() > 1
            && (guard.len() > SHEET_PARSE_CACHE_MAX || total > SHEET_PARSE_CACHE_BYTES)
        {
            match guard.pop() {
                Some(removed) => total = total.saturating_sub(removed.bytes),
                None => break,
            }
        }
    }
    sheets
}

/// KYVELIX-W498A: `<style>` sheets plus caller-supplied external stylesheet
/// bodies (fetched by the native-DOM computed-style host fn). External sheets
/// are appended after the embedded ones (author order approximation).
fn document_sheets_with_extra(
    doc: &Document,
    extra_css: &[String],
) -> std::sync::Arc<Vec<css::StyleSheet>> {
    let style_texts = collect_style_texts(doc);
    sheets_from_style_and_extra(&style_texts, extra_css)
}

/// The full computed declaration set for one node, as CDP `computedStyle`
/// entries (`{"name":…,"value":…}`), sorted by property name the way Chrome
/// orders the reply.
///
/// An empty vec means "not an element" (a text node, a comment, or an id the
/// arena does not hold) — the caller keeps its own answer in that case, which
/// is what keeps this bridge strictly additive.
pub fn computed_style_for_document(doc: &Document, node: NodeId) -> Vec<Value> {
    computed_style_for_document_with_css(doc, node, &[])
}

/// KYVELIX-W498A: full computed-style table for the whole document (cached
/// per mutation epoch by the native-DOM `getComputedStyle` host fn).
pub fn computed_styles_with_css(
    doc: &Document,
    extra_css: &[String],
) -> Vec<css::ComputedStyle> {
    let sheets = document_sheets_with_extra(doc, extra_css);
    css::compute_document_styles(doc, sheets.as_slice())
}

/// KYVELIX-W615A: same as [`computed_styles_with_css`] but takes the already
/// collected `<style>` texts so the caller can memoize them by
/// (generation, mutation_epoch) and skip the O(arena) walk on a repeat miss
/// (W614A #11).
pub fn computed_styles_with_style_texts(
    doc: &Document,
    style_texts: &[String],
    extra_css: &[String],
) -> Vec<css::ComputedStyle> {
    let sheets = sheets_from_style_and_extra(style_texts, extra_css);
    css::compute_document_styles(doc, sheets.as_slice())
}

/// KYVELIX-W498A: computed style with extra external stylesheet bodies (used
/// by the native-DOM `getComputedStyle` host fn).
pub fn computed_style_for_document_with_css(
    doc: &Document,
    node: NodeId,
    extra_css: &[String],
) -> Vec<Value> {
    let Some(n) = doc.node(node) else {
        return Vec::new();
    };
    if !n.is_element() {
        return Vec::new();
    }
    let sheets = document_sheets_with_extra(doc, extra_css);
    let styles = css::compute_document_styles(doc, sheets.as_slice());
    let Some(style) = styles.get(node.as_u32() as usize) else {
        return Vec::new();
    };

    // Derived property set: what the cascade actually declares for this node.
    // Owned strings because the inline-style declarations are a temporary.
    let mut names: Vec<String> = Vec::new();
    let mut push = |p: &str| {
        if !names.iter().any(|x| x == p) {
            names.push(p.to_string());
        }
    };
    for sheet in sheets.iter() {
        // KYVELIX-W411A/W416A: a deferred shell's public `rules` field is
        // empty until materialized — use the real query accessor so the
        // derived property set is correct under the lazy gate too (no-op for
        // eager sheets and for shells the cascade already materialized).
        for rule in sheet.rules() {
            for sel in &rule.selectors {
                if sel.matches(doc, node) {
                    for d in &rule.declarations {
                        push(&d.property);
                    }
                    break; // one matching selector per rule is enough
                }
            }
        }
    }
    if let Some(inline) = n.get_attr("style") {
        for d in css::parse_declarations(inline) {
            push(&d.property);
        }
    }
    // `display` always has a value: the UA default when nothing declares it.
    push("display");

    names.sort_unstable();
    names
        .iter()
        .filter_map(|p| style.get(p).map(|v| json!({ "name": p, "value": v })))
        .collect()
}

/// Computed style for one serialized snapshot (the offset bridge's wire
/// format), so a JS caller can reach the same engine.
///
/// `Ok` is always a valid JSON object; `ok:false` inside it means "no
/// computed style for the target".
pub fn computed_style_reply(payload: &str) -> Value {
    let parsed: Value = match serde_json::from_str(payload) {
        Ok(v) => v,
        Err(_) => return json!({ "ok": false }),
    };
    let Some((doc, _ids, target)) = build_document(&parsed) else {
        return json!({ "ok": false });
    };
    let props = computed_style_for_document(&doc, target);
    if props.is_empty() {
        return json!({ "ok": false });
    }
    json!({ "ok": true, "props": props })
}

/// Register `__kyvelix_computed_style` on a context.
///
/// Same one-entry memo discipline as `register_offset_host_fn`: the closure
/// owns its memo, so two realms never share an entry.
pub fn register_computed_style_host_fn(ctx: &mut dyn jsrt::engine::JsContextHandle) {
    let memo: Memo = std::sync::Arc::new(std::sync::Mutex::new(None));
    let _ = ctx.register_fn(
        "__kyvelix_computed_style",
        1,
        Box::new(move |_ctx, args: &[Box<dyn jsrt::engine::JsValueHandle>]| {
            let payload = match args.first() {
                Some(a) => a.to_display_string(),
                None => return Ok(json!({ "ok": false })),
            };
            let key = fnv1a(payload.as_bytes());
            {
                let guard = memo.lock().unwrap();
                if let Some((k, v)) = guard.as_ref() {
                    if *k == key {
                        return Ok(v.clone());
                    }
                }
            }
            let reply = computed_style_reply(&payload);
            {
                let mut guard = memo.lock().unwrap();
                *guard = Some((key, reply.clone()));
            }
            Ok(reply)
        }),
    );
}

/// Register `__kyvelix_offset_geom` on a context.
///
/// The closure owns its own one-entry memo, so two realms (main + a frame)
/// never share a cache entry and can never observe each other's DOM.
pub fn register_offset_host_fn(
    ctx: &mut dyn jsrt::engine::JsContextHandle,
    persona_store: std::sync::Arc<stor::PersonaStore>,
) {
    let memo: Memo = std::sync::Arc::new(std::sync::Mutex::new(None));
    let _ = ctx.register_fn(
        "__kyvelix_offset_geom",
        1,
        Box::new(move |_ctx, args: &[Box<dyn jsrt::engine::JsValueHandle>]| {
            let payload = match args.first() {
                Some(a) => a.to_display_string(),
                None => return Ok(json!({ "ok": false })),
            };
            // KYVELIX-W537A: run the geometry bridge under this tab's active
            // persona viewport (thread-local override wins over the global
            // env mirror) and include the viewport in the memo key so a
            // persona rotation cannot serve stale geometry.
            let persona = persona_store.active_persona();
            let vp = persona
                .as_ref()
                .map(|p| p.scrape_viewport())
                .or_else(kyvelix_fp::scrape::active_scrape_viewport);
            let key = fnv1a(payload.as_bytes())
                ^ vp.map(|v| {
                    let (w, h, seed) = v.layout_values();
                    (w.to_bits() as u64).rotate_left(17)
                        ^ (h.to_bits() as u64).rotate_left(33)
                        ^ seed
                })
                .unwrap_or(0);
            {
                let guard = memo.lock().unwrap();
                if let Some((k, v)) = guard.as_ref() {
                    if *k == key {
                        return Ok(v.clone());
                    }
                }
            }
            let reply = match persona.as_ref() {
                Some(p) => kyvelix_fp::scrape::with_persona_viewport(p, || {
                    offset_geometry_reply(&payload)
                }),
                None => offset_geometry_reply(&payload),
            };
            {
                let mut guard = memo.lock().unwrap();
                *guard = Some((key, reply.clone()));
            }
            Ok(reply)
        }),
    );
}

// ---------------------------------------------------------------------------
// KYVELIX-W410A/W416A: DOM-only inline visibility (no CSS engine).
//
// The scraping path must answer "is this element hidden?" without parsing
// stylesheets: `dom::Document::inline_visibility` reads the inline `style`
// attribute, the `hidden` attribute and `<input type=hidden>` (W410A). The
// prelude reaches it through these host fns while the lazy-CSS gate is
// pending; a real `getComputedStyle` full cascade is the escalation that
// materializes the deferred stylesheets instead.
// ---------------------------------------------------------------------------

/// One inline-visibility answer: `{ok, visible, display_none,
/// visibility_hidden, hidden_subtree}`.
pub fn inline_visibility_reply(payload: &str) -> Value {
    let parsed: Value = match serde_json::from_str(payload) {
        Ok(v) => v,
        Err(_) => return json!({ "ok": false }),
    };
    let Some((mut doc, _ids, target)) = build_document(&parsed) else {
        return json!({ "ok": false });
    };
    // KYVELIX-W423A: fold visibility-only CSS (display/visibility rules from
    // the deferred sheets) into the ephemeral snapshot as inline declarations
    // before the W410A inline-visibility answer.
    if crate::scrape_wire::scrape_flags().lazy_css {
        crate::vis_index::apply_payload_sheets(&parsed, &mut doc);
    }
    let iv = doc.inline_visibility(target);
    let hidden_subtree = doc.is_inline_hidden_subtree(target);
    json!({
        "ok": true,
        "visible": iv.visible,
        "display_none": iv.display_none,
        "visibility_hidden": iv.visibility_hidden,
        "hidden_subtree": hidden_subtree,
    })
}

/// Batch form for an innerText/extraction visibility walk: one document
/// rebuild, one visibility parse per listed target.
///
/// Request: `{"nodes":[…], "targets":[idx,…]}`. Response:
/// `{"ok":true,"results":[{visible,display_none,visibility_hidden,
/// hidden_subtree}|null,…]}` (a `null` entry means the index is not a node).
pub fn inline_visibility_batch_reply(payload: &str) -> Value {
    let parsed: Value = match serde_json::from_str(payload) {
        Ok(v) => v,
        Err(_) => return json!({ "ok": false }),
    };
    let Some((mut doc, ids)) = build_document_arena(&parsed) else {
        return json!({ "ok": false });
    };
    if crate::scrape_wire::scrape_flags().lazy_css {
        crate::vis_index::apply_payload_sheets(&parsed, &mut doc);
    }
    let Some(targets) = parsed.get("targets").and_then(|v| v.as_array()) else {
        return json!({ "ok": false });
    };
    let mut results = Vec::with_capacity(targets.len());
    for t in targets {
        let entry = t
            .as_u64()
            .and_then(|i| ids.get(i as usize).copied().flatten())
            .map(|id| {
                let iv = doc.inline_visibility(id);
                json!({
                    "visible": iv.visible,
                    "display_none": iv.display_none,
                    "visibility_hidden": iv.visibility_hidden,
                    "hidden_subtree": doc.is_inline_hidden_subtree(id),
                })
            })
            .unwrap_or(Value::Null);
        results.push(entry);
    }
    json!({ "ok": true, "results": results })
}

/// Register `__kyvelix_inline_vis` (single target) and
/// `__kyvelix_inline_vis_batch` (extraction walk) on a realm.
///
/// A stale one-entry memo is unnecessary here: the DOM inline-visibility
/// parse is O(attrs + style bytes) and cached per element by W410A, so the
/// host fns stay allocation-light without a payload cache.
/// KYVELIX-W431A: native extraction host fn (W422A hook spec).
///
/// `__kyvelix_dom_native_extract(payload)` — one JSON string in, one JSON
/// string out. Request:
/// `{"html": "...", "base_url"?, "include_text"?, "include_attrs"?,
///   "include_links"?, "only_visible"?, "max_text_len"?, "include_selectors"?,
///   "exclude_selectors"?, "collect_nodes"?, "normalize_whitespace"?}`.
/// Runs `dom::parse_html` + `dom::extract_document_compact` (W428A arena
/// extraction) with NO JS DOM shim, so a caller can extract from a raw HTML
/// string without building wrapper objects. `text`/`title`/`attrs`/`links`
/// are the same values the W421A snapshot returns for the same document.
pub fn native_extract_reply(payload: &str) -> Value {
    let v: Value = match serde_json::from_str(payload) {
        Ok(v) => v,
        Err(e) => return json!({ "ok": false, "error": format!("bad json: {e}") }),
    };
    let Some(html) = v.get("html").and_then(Value::as_str) else {
        return json!({ "ok": false, "error": "missing html" });
    };
    match crate::native_fastpath::extract_html_json(html, &v) {
        Ok(out) => out,
        Err(e) => json!({ "ok": false, "error": e }),
    }
}

/// Register `__kyvelix_dom_native_extract` on a realm (W431A / W422A hook).
pub fn register_native_extract_host_fn(ctx: &mut dyn jsrt::engine::JsContextHandle) {
    let _ = ctx.register_fn(
        "__kyvelix_dom_native_extract",
        1,
        Box::new(|_ctx, args: &[Box<dyn jsrt::engine::JsValueHandle>]| {
            let payload = match args.first() {
                Some(a) => a.to_display_string(),
                None => return Ok(json!({ "ok": false, "error": "missing payload" })),
            };
            Ok(native_extract_reply(&payload))
        }),
    );
}

pub fn register_inline_visibility_host_fns(ctx: &mut dyn jsrt::engine::JsContextHandle) {
    let _ = ctx.register_fn(
        "__kyvelix_inline_vis",
        1,
        Box::new(|_ctx, args: &[Box<dyn jsrt::engine::JsValueHandle>]| {
            let payload = match args.first() {
                Some(a) => a.to_display_string(),
                None => return Ok(json!({ "ok": false })),
            };
            Ok(inline_visibility_reply(&payload))
        }),
    );
    let _ = ctx.register_fn(
        "__kyvelix_inline_vis_batch",
        1,
        Box::new(|_ctx, args: &[Box<dyn jsrt::engine::JsValueHandle>]| {
            let payload = match args.first() {
                Some(a) => a.to_display_string(),
                None => return Ok(json!({ "ok": false })),
            };
            Ok(inline_visibility_batch_reply(&payload))
        }),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn payload(nodes: &str, target: i64, sheets: &str, vw: f64) -> String {
        payload_with_vh(nodes, target, sheets, vw, 0.0)
    }

    /// Same as [`payload`] but with a known viewport height, so `vh` units
    /// resolve (a height of 0 means "unknown", the pre-W124A behaviour).
    fn payload_with_vh(nodes: &str, target: i64, sheets: &str, vw: f64, vh: f64) -> String {
        format!(
            r#"{{"vw":{vw},"vh":{vh},"sheets":[{sheets}],"nodes":{nodes},"target":{target}}}"#
        )
    }

    #[test]
    fn w124a_offset_geometry_for_a_simple_box() {
        // html > body > div#a (100x50, margin 10) inside a 200px body.
        let nodes = r#"[
            {"t":1,"n":"html","a":{},"c":[1]},
            {"t":1,"n":"body","a":{},"c":[2]},
            {"t":1,"n":"div","a":{"id":"a","style":"width:100px;height:50px;margin:10px"},"c":[]}
        ]"#;
        let p = payload(nodes, 2, r#""body{width:200px}""#, 800.0);
        let v = offset_geometry_reply(&p);
        assert_eq!(v["ok"], json!(true), "{v}");
        // offsetWidth/Height are the border box.
        assert_eq!(v["w"], json!(100.0), "{v}");
        assert_eq!(v["h"], json!(50.0), "{v}");
        // The div is the first in-flow box; offsetLeft/Top are the border
        // edge relative to the offsetParent's padding edge, so the 10px
        // margin IS included (Chrome behaves the same).
        assert_eq!(v["l"], json!(10.0), "{v}");
        assert_eq!(v["t"], json!(10.0), "{v}");
        // clientWidth == padding box == border box here (no border/padding).
        assert_eq!(v["cw"], json!(100.0), "{v}");
        assert_eq!(v["ch"], json!(50.0), "{v}");
        // getBoundingClientRect agrees with the border box.
        assert_eq!(v["rw"], json!(100.0), "{v}");
        assert_eq!(v["rh"], json!(50.0), "{v}");
    }

    #[test]
    fn w124a_geometry_finiteness_guard() {
        let zero = || layout::offset::OffsetGeom {
            offset_parent: None,
            offset_parent_node: None,
            offset_left: 0.0,
            offset_top: 0.0,
            offset_width: 0.0,
            offset_height: 0.0,
            client_left: 0.0,
            client_top: 0.0,
            client_width: 0.0,
            client_height: 0.0,
            scroll_width: 0.0,
            scroll_height: 0.0,
        };
        let mut g = zero();
        let mut r = layout::Rect { x: 0.0, y: 0.0, width: 1.0, height: 1.0 };
        assert!(geometry_is_finite(&g, &r));
        // Any single non-finite field poisons the JS-side arithmetic.
        g.offset_left = f32::NAN;
        assert!(!geometry_is_finite(&g, &r));
        g.offset_left = 0.0;
        r.width = f32::INFINITY;
        assert!(!geometry_is_finite(&g, &r));
    }

    #[test]
    fn w124a_detached_target_answers_not_ok() {
        let nodes = r#"[{"t":1,"n":"div","a":{},"c":[]}]"#;
        let p = payload(nodes, 5, "", 800.0);
        let v = offset_geometry_reply(&p);
        assert_eq!(v["ok"], json!(false), "{v}");
    }

    #[test]
    fn w124a_display_none_target_has_no_box() {
        let nodes = r#"[
            {"t":1,"n":"html","a":{},"c":[1]},
            {"t":1,"n":"body","a":{},"c":[2]},
            {"t":1,"n":"div","a":{"style":"display:none"},"c":[]}
        ]"#;
        let p = payload(nodes, 2, "", 800.0);
        let v = offset_geometry_reply(&p);
        assert_eq!(v["ok"], json!(false), "{v}");
    }

    // KYVELIX-W134A: the computed-style bridge replaces the hardcoded
    // three-property `CSS.getComputedStyleForNode` stub. The property set is
    // derived from the cascade, so these tests pin both halves: that the
    // values come from the real cascade and that the set is not a fixed list.
    #[test]
    fn w134a_computed_style_comes_from_the_real_cascade() {
        let nodes = r##"[
            {"t":1,"n":"html","a":{},"c":[1]},
            {"t":1,"n":"head","a":{},"c":[2]},
            {"t":1,"n":"style","a":{},"c":[3]},
            {"t":3,"v":"#a{color:red;width:10px}"},
            {"t":1,"n":"body","a":{},"c":[5]},
            {"t":1,"n":"div","a":{"id":"a","class":"k","style":"height:20px"},"c":[]}
        ]"##;
        let p = payload(nodes, 5, "", 800.0);
        let v = computed_style_reply(&p);
        assert_eq!(v["ok"], json!(true), "{v}");
        let props: Vec<(String, String)> = v["props"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| {
                (
                    e["name"].as_str().unwrap().to_string(),
                    e["value"].as_str().unwrap().to_string(),
                )
            })
            .collect();
        // The matched rule, the inline attribute and the UA default all land.
        assert!(props.contains(&("color".to_string(), "red".to_string())), "{props:?}");
        assert!(props.contains(&("width".to_string(), "10px".to_string())), "{props:?}");
        assert!(props.contains(&("height".to_string(), "20px".to_string())), "{props:?}");
        assert!(props.contains(&("display".to_string(), "block".to_string())), "{props:?}");
        // Sorted by property name, the way Chrome orders the CDP reply.
        let names: Vec<&str> = props.iter().map(|(n, _)| n.as_str()).collect();
        let mut sorted = names.clone();
        sorted.sort_unstable();
        assert_eq!(names, sorted, "{props:?}");
    }

    #[test]
    fn w134a_computed_style_is_not_a_fixed_property_list() {
        // A property the stub never mentioned must appear once declared.
        let nodes = r##"[
            {"t":1,"n":"html","a":{},"c":[1]},
            {"t":1,"n":"head","a":{},"c":[2]},
            {"t":1,"n":"style","a":{},"c":[3]},
            {"t":3,"v":"#z{letter-spacing:3px;text-transform:uppercase}"},
            {"t":1,"n":"body","a":{},"c":[5]},
            {"t":1,"n":"p","a":{"id":"z"},"c":[]}
        ]"##;
        let v = computed_style_reply(&payload(nodes, 5, "", 800.0));
        let names: Vec<&str> = v["props"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["name"].as_str().unwrap())
            .collect();
        assert!(names.contains(&"letter-spacing"), "{names:?}");
        assert!(names.contains(&"text-transform"), "{names:?}");
        // ... and the answer is not the stub's fixed triple: nothing here
        // declares `color` or `font-size`, so neither may appear.
        assert!(!names.contains(&"color"), "{names:?}");
        assert!(!names.contains(&"font-size"), "{names:?}");
    }

    #[test]
    fn w134a_computed_style_skips_non_elements_and_bad_payloads() {
        let nodes = r##"[
            {"t":1,"n":"html","a":{},"c":[1]},
            {"t":1,"n":"body","a":{},"c":[2,3]},
            {"t":1,"n":"div","a":{"style":"color:blue"},"c":[]},
            {"t":3,"v":"text"}
        ]"##;
        // A text node has no computed style.
        assert_eq!(computed_style_reply(&payload(nodes, 3, "", 800.0))["ok"], json!(false));
        // An out-of-range target is not ok either.
        assert_eq!(computed_style_reply(&payload(nodes, 99, "", 800.0))["ok"], json!(false));
        assert_eq!(computed_style_reply("not json")["ok"], json!(false));
        assert_eq!(computed_style_reply("{}")["ok"], json!(false));
    }

    #[test]
    fn w134a_computed_style_for_document_reads_style_elements() {
        // The `dom::Document` half: `<style>` text is the only author CSS a
        // snapshot retains, and comments must be stripped before `crates/css`
        // sees them (it drops the rule otherwise).
        let doc = dom::parse_html(
            r##"<html><head><style>
            /* lead */ #b { width: 200px; height: 100px; }
            </style></head><body><div id="b" style="color:red"></div></body></html>"##,
        );
        let target = doc
            .arena
            .iter()
            .enumerate()
            .find(|(_, n)| n.id() == Some("b"))
            .map(|(i, _)| NodeId::new(i as u32))
            .expect("div#b");
        let props = computed_style_for_document(&doc, target);
        let get = |p: &str| {
            props
                .iter()
                .find(|e| e["name"] == p)
                .and_then(|e| e["value"].as_str())
                .map(str::to_string)
        };
        assert_eq!(get("width").as_deref(), Some("200px"), "{props:?}");
        assert_eq!(get("height").as_deref(), Some("100px"), "{props:?}");
        assert_eq!(get("color").as_deref(), Some("red"), "{props:?}");
        assert_eq!(get("display").as_deref(), Some("block"), "{props:?}");
    }

    #[test]
    fn w589a_style_sheet_parse_cache_tracks_content_and_extra_css() {
        let mut doc = dom::parse_html(
            r##"<html><head><style>#b{width:200px}</style></head><body><div id="b"></div></body></html>"##,
        );
        let target = doc
            .arena
            .iter()
            .enumerate()
            .find(|(_, n)| n.id() == Some("b"))
            .map(|(i, _)| NodeId::new(i as u32))
            .expect("div#b");
        let style_node = doc
            .arena
            .iter()
            .enumerate()
            .find(|(_, n)| n.tag_name().is_some_and(|t| t.eq_ignore_ascii_case("style")))
            .map(|(i, _)| NodeId::new(i as u32))
            .expect("style");
        let width = |props: &[Value]| {
            props
                .iter()
                .find(|e| e["name"] == "width")
                .and_then(|e| e["value"].as_str())
                .map(str::to_string)
        };
        let p1 = computed_style_for_document(&doc, target);
        assert_eq!(width(&p1).as_deref(), Some("200px"), "{p1:?}");
        // Repeat call hits the content-addressed sheet cache with the same answer.
        let p2 = computed_style_for_document(&doc, target);
        assert_eq!(p1, p2);
        // Editing the <style> text changes the key and the computed result.
        assert!(doc.set_text_content(style_node, "#b{width:300px}"));
        let p3 = computed_style_for_document(&doc, target);
        assert_eq!(width(&p3).as_deref(), Some("300px"), "{p3:?}");
        // External (fetched <link>) bodies participate in the key too.
        let extra = vec!["#b{height:77px}".to_string()];
        let p4 = computed_style_for_document_with_css(&doc, target, &extra);
        assert!(p4.iter().any(|e| e["name"] == "height" && e["value"] == "77px"), "{p4:?}");
        let p5 = computed_style_for_document_with_css(&doc, target, &[]);
        assert_eq!(width(&p5).as_deref(), Some("300px"), "{p5:?}");
        assert!(!p5.iter().any(|e| e["name"] == "height"), "{p5:?}");
    }

    #[test]
    fn w124a_malformed_payload_is_not_ok() {
        assert_eq!(offset_geometry_reply("not json")["ok"], json!(false));
        assert_eq!(offset_geometry_reply("{}")["ok"], json!(false));
    }

    #[test]
    fn w124a_stylesheet_cascade_reaches_the_box() {
        let nodes = r#"[
            {"t":1,"n":"html","a":{},"c":[1]},
            {"t":1,"n":"body","a":{},"c":[2]},
            {"t":1,"n":"div","a":{"class":"x"},"c":[]}
        ]"#;
        let p = payload(nodes, 2, r#""div{width:10px}",".x{width:123px;height:7px}""#, 800.0);
        let v = offset_geometry_reply(&p);
        assert_eq!(v["ok"], json!(true), "{v}");
        assert_eq!(v["w"], json!(123.0), "{v}");
        assert_eq!(v["h"], json!(7.0), "{v}");
    }

    #[test]
    fn w771a_container_query_uses_real_geometry() {
        // KYVELIX-W771A: the full-compat geometry bridge evaluates `@container`
        // against the measured content box of the nearest eligible ancestor.
        // The card is 700px wide ⇒ `min-width: 600px` applies and `.x` is
        // 120px; at 400px the query is false and `.x` keeps its 10px.
        let nodes = r#"[
            {"t":1,"n":"html","a":{},"c":[1]},
            {"t":1,"n":"body","a":{},"c":[2]},
            {"t":1,"n":"div","a":{"class":"card"},"c":[3]},
            {"t":1,"n":"div","a":{"class":"x"},"c":[]}
        ]"#;
        let sheets = r#"".card{container-type:inline-size;width:700px}",".x{width:10px}","@container (min-width: 600px){.x{width:120px}}""#;
        let wide = offset_geometry_reply(&payload(nodes, 3, sheets, 1280.0));
        assert_eq!(wide["ok"], json!(true), "{wide}");
        assert_eq!(wide["w"], json!(120.0), "{wide}");

        let narrow_sheets = r#"".card{container-type:inline-size;width:400px}",".x{width:10px}","@container (min-width: 600px){.x{width:120px}}""#;
        let narrow = offset_geometry_reply(&payload(nodes, 3, narrow_sheets, 1280.0));
        assert_eq!(narrow["ok"], json!(true), "{narrow}");
        assert_eq!(narrow["w"], json!(10.0), "{narrow}");
    }

    #[test]
    fn w124a_processing_instruction_node_survives_the_rebuild() {
        // A PI between two elements must not shift the flat indices.
        let nodes = r#"[
            {"t":1,"n":"html","a":{},"c":[1]},
            {"t":1,"n":"body","a":{},"c":[2,3]},
            {"t":7,"target":"xml","data":"version=\"1.0\""},
            {"t":1,"n":"div","a":{"style":"width:40px;height:9px"},"c":[]}
        ]"#;
        let p = payload(nodes, 3, "", 800.0);
        let v = offset_geometry_reply(&p);
        assert_eq!(v["ok"], json!(true), "{v}");
        assert_eq!(v["w"], json!(40.0), "{v}");
        assert_eq!(v["h"], json!(9.0), "{v}");
    }
    // KYVELIX-W124A: the bridge answers with the LAID-OUT box, so the root
    // element of an empty document reports its laid-out height (one empty
    // line box), NOT the viewport height. cssom-view says the root element's
    // clientWidth/clientHeight ARE the viewport dimensions, so the prelude
    // special-cases the root element (`__kyRootViewportSize`) before it
    // consults the bridge. This test pins the confound so the special case
    // cannot be dropped silently: WPT css/cssom/caretPositionFromPoint and
    // caretRangeFromPoint.tentative derive their "outside the viewport"
    // coordinates from `documentElement.clientWidth * 2`.
    #[test]
    fn w124a_root_element_reports_laid_out_size_not_viewport() {
        let nodes = r#"[
            {"t":1,"n":"html","a":{},"c":[1,2]},
            {"t":1,"n":"head","a":{},"c":[]},
            {"t":1,"n":"body","a":{},"c":[3]},
            {"t":1,"n":"div","a":{"id":"container"},"c":[4]},
            {"t":1,"n":"div","a":{"id":"textDiv"},"c":[5]},
            {"t":3,"v":"aaa"}
        ]"#;
        let p = format!(r#"{{"vw":1024,"sheets":[],"nodes":{nodes},"target":0}}"#);
        let v = offset_geometry_reply(&p);
        assert_eq!(v["ok"], json!(true), "{v}");
        // The width is the viewport width (a block box fills it) ...
        assert_eq!(v["cw"], json!(1024.0), "{v}");
        assert_eq!(v["w"], json!(1024.0), "{v}");
        // ... but the height is one empty line box, far below the viewport.
        assert!(v["ch"].as_f64().unwrap() > 0.0, "{v}");
        assert!(v["ch"].as_f64().unwrap() < 100.0, "laid-out height, not viewport: {v}");
        // The root element has no offsetParent.
        assert_eq!(v["op"], json!(null), "{v}");
    }

    // KYVELIX-W124A: the payload carries the real viewport height and the
    // bridge must hand it to `layout_with_viewport`. Without it `height:100vh`
    // lays out as 0 and the document's scrollable height collapses — WPT
    // dom/events/scrolling/scrollend-event-not-fired-on-no-scroll asserts
    // `documentElement.scrollHeight > clientHeight` on a page whose only
    // scroller is a `100vh` spacer.
    #[test]
    fn w124a_viewport_height_reaches_the_layout() {
        let nodes = r#"[
            {"t":1,"n":"html","a":{},"c":[1]},
            {"t":1,"n":"body","a":{},"c":[2]},
            {"t":1,"n":"div","a":{"id":"spacer","style":"height:100vh"},"c":[]}
        ]"#;
        // Known viewport height: the spacer is exactly as tall as the viewport.
        let known = payload_with_vh(nodes, 2, "", 1024.0, 768.0);
        let v = offset_geometry_reply(&known);
        assert_eq!(v["ok"], json!(true), "{v}");
        assert_eq!(v["h"], json!(768.0), "{v}");
        // Unknown viewport height (the pre-W124A behaviour): `vh` collapses.
        let unknown = payload_with_vh(nodes, 2, "", 1024.0, 0.0);
        let u = offset_geometry_reply(&unknown);
        assert_eq!(u["ok"], json!(true), "{u}");
        assert!(
            u["h"].as_f64().unwrap() < 1.0,
            "100vh must collapse without a viewport height: {u}"
        );
    }

    #[test]
    fn w134a_comments_are_stripped_before_the_rust_parser() {
        // The shapes that broke the live engine: a comment before a selector
        // and a comment between a selector and its first declaration.
        assert_eq!(
            strip_css_comments("/* lead */ #b { width: 200px; height: 100px; } /* trail */"),
            "  #b { width: 200px; height: 100px; }  "
        );
        assert_eq!(
            strip_css_comments("#e {\n  /* Content area: 100px tall, 200px wide */\n  height: 100px;\n}"),
            "#e {\n   \n  height: 100px;\n}"
        );
        // No comment: the fast path returns the input untouched (same pointer
        // content, no reallocation semantics to observe).
        let plain = "#a { width: 200px; }";
        assert_eq!(strip_css_comments(plain), plain);
        // A comment marker inside a string is data, not a comment.
        assert_eq!(
            strip_css_comments("a{content:\"/* not a comment */\"}"),
            "a{content:\"/* not a comment */\"}"
        );
        // Tokens must not glue together across a removed comment.
        assert_eq!(strip_css_comments("a/*x*/b"), "a b");
        // An unterminated comment eats the rest of the sheet (as CSS does).
        assert_eq!(strip_css_comments("a{color:red}/* oops"), "a{color:red} ");
    }

    #[test]
    fn w124a_viewport_units_are_rewritten_to_px() {
        assert_eq!(
            resolve_viewport_units(
                "a{height:100vh;width:50vw;min-height:10vmin;max-width:25vmax;margin:0 0 0 12.5vh}",
                1280.0,
                768.0,
            ),
            "a{height:768px;width:640px;min-height:76.8px;max-width:320px;margin:0 0 0 96px}"
        );
        // calc() and negative values survive the rewrite.
        assert_eq!(
            resolve_viewport_units("a{height:calc(100vh - 10px);top:-25vh}", 1000.0, 500.0),
            "a{height:calc(500px - 10px);top:-125px}"
        );
        // An unknown viewport height leaves `vh` alone (the engine's own
        // "unresolved" behaviour), while `vw` still resolves.
        assert_eq!(
            resolve_viewport_units("a{height:100vh;width:50vw}", 1280.0, 0.0),
            "a{height:100vh;width:640px}"
        );
    }

    #[test]
    fn w124a_viewport_units_leave_data_alone() {
        // Strings, comments and unquoted URLs are data, not dimensions.
        let css = "a{content:\"100vh\";background:url(img100vh.png)}/* 100vh */";
        assert_eq!(resolve_viewport_units(css, 1280.0, 768.0), css);
        // Identifiers that merely contain the unit are untouched.
        assert_eq!(
            resolve_viewport_units("--foo-100vh:1px;a{color:#abc;width:10px}", 1280.0, 768.0),
            "--foo-100vh:1px;a{color:#abc;width:10px}"
        );
        // Multi-byte UTF-8 survives byte-for-byte.
        assert_eq!(
            resolve_viewport_units("a{content:\"é\";height:100vh}", 1000.0, 500.0),
            "a{content:\"é\";height:500px}"
        );
    }

    // ---- KYVELIX-W416A: scraping wiring (cdp side) -------------------------

    struct EnvGuard(Vec<(String, Option<String>)>);
    impl EnvGuard {
        fn set(vars: &[(&str, Option<&str>)]) -> Self {
            let saved = vars
                .iter()
                .map(|(k, _)| (k.to_string(), std::env::var(k).ok()))
                .collect();
            for (k, v) in vars {
                match v {
                    Some(val) => std::env::set_var(k, val),
                    None => std::env::remove_var(k),
                }
            }
            EnvGuard(saved)
        }
    }
    impl Drop for EnvGuard {
        fn drop(&mut self) {
            for (k, v) in self.0.drain(..) {
                match v {
                    Some(val) => std::env::set_var(&k, val),
                    None => std::env::remove_var(&k),
                }
            }
        }
    }

    fn scrape_env_on() -> EnvGuard {
        EnvGuard::set(&[
            ("KYVELIX_EXTRACTION_MODE", None),
            ("KYVELIX_SCRAPE_STUB_GEOMETRY", Some("1")),
            ("KYVELIX_SCRAPE_LAZY_CSS", None),
            ("KYVELIX_SCRAPE_VIEWPORT_WIDTH", Some("1024")),
            ("KYVELIX_SCRAPE_VIEWPORT_HEIGHT", Some("768")),
            ("KYVELIX_SCRAPE_PERSONA_SEED", Some("0x1234")),
        ])
    }

    #[test]
    fn w416a_stub_geometry_answers_without_parsing_sheets() {
        let _g = scrape_env_on();
        css::scrape::reset_css_diagnostics();
        let nodes = r#"[
            {"t":1,"n":"html","a":{},"c":[1]},
            {"t":1,"n":"body","a":{},"c":[2,3]},
            {"t":1,"n":"div","a":{"id":"a","style":"width:100px;height:50px"},"c":[]},
            {"t":1,"n":"div","a":{"id":"h","style":"display:none"},"c":[]}
        ]"#;
        // A huge stylesheet the stub path must never tokenize.
        let big: String = (0..2000)
            .map(|i| format!("#x{i}{{width:{}px;color:red}}", i))
            .collect::<Vec<_>>()
            .join("\n");
        let p = payload_with_vh_extra(nodes, 2, &[big.as_str()], 800.0, 600.0);
        let v = offset_geometry_reply(&p);
        assert_eq!(v["ok"], json!(true), "{v}");
        // Stub box: deterministic non-zero width/height for a visible div.
        assert!(v["w"].as_f64().unwrap() > 0.0, "{v}");
        assert!(v["h"].as_f64().unwrap() > 0.0, "{v}");
        assert_eq!(v["mx"], json!(null), "{v}");
        // display:none -> ok:true zero box with null offsetParent (probe shape).
        let ph = payload_with_vh(nodes, 3, "", 800.0, 600.0);
        let vh = offset_geometry_reply(&ph);
        assert_eq!(vh["ok"], json!(true), "{vh}");
        assert_eq!(vh["w"], json!(0.0), "{vh}");
        assert_eq!(vh["op"], json!(null), "{vh}");
        // Zero CSS consumer work in the scraping geometry path.
        let d = css::scrape::css_diagnostics();
        assert_eq!(d.eager_sheet_parses, 0, "{d:?}");
        assert_eq!(d.deferred_sheets_created, 0, "{d:?}");
        assert_eq!(d.sheets_materialized, 0, "{d:?}");
        assert_eq!(d.cascade_queries, 0, "{d:?}");
        assert!(!css::scrape::css_consumer_touched(), "{d:?}");
    }

    #[test]
    fn w416a_lazy_css_computed_style_materializes_shells() {
        // Extraction default turns lazy CSS on; stub geometry off here so the
        // real cascade is exercised.
        let _g = EnvGuard::set(&[
            ("KYVELIX_EXTRACTION_MODE", Some("1")),
            ("KYVELIX_SCRAPE_STUB_GEOMETRY", Some("0")),
            ("KYVELIX_SCRAPE_LAZY_CSS", None),
            ("KYVELIX_SCRAPE_VIEWPORT_WIDTH", None),
            ("KYVELIX_SCRAPE_VIEWPORT_HEIGHT", None),
            ("KYVELIX_SCRAPE_PERSONA_SEED", None),
        ]);
        let doc = dom::parse_html(
            r##"<html><head><style>#b{width:200px;height:100px;color:red}</style></head><body><div id="b" style="height:20px"></div></body></html>"##,
        );
        let target = doc
            .arena
            .iter()
            .enumerate()
            .find(|(_, n)| n.id() == Some("b"))
            .map(|(i, _)| NodeId::new(i as u32))
            .expect("div#b");
        css::scrape::reset_css_diagnostics();
        let props = computed_style_for_document(&doc, target);
        let get = |p: &str| {
            props
                .iter()
                .find(|e| e["name"] == p)
                .and_then(|e| e["value"].as_str())
                .map(str::to_string)
        };
        assert_eq!(get("width").as_deref(), Some("200px"), "{props:?}");
        assert_eq!(get("height").as_deref(), Some("20px"), "{props:?}");
        assert_eq!(get("color").as_deref(), Some("red"), "{props:?}");
        let d = css::scrape::css_diagnostics();
        assert!(d.deferred_sheets_created >= 1, "{d:?}");
        assert!(d.sheets_materialized >= 1, "{d:?}");
        // The geometry bridge under lazy CSS (stub off) still lays out: the
        // cascade materializes the deferred sheet before layout.
        let nodes = r#"[
            {"t":1,"n":"html","a":{},"c":[1]},
            {"t":1,"n":"body","a":{},"c":[2]},
            {"t":1,"n":"div","a":{"class":"x"},"c":[]}
        ]"#;
        let p = payload(nodes, 2, r#"".x{width:123px;height:7px}""#, 800.0);
        let v = offset_geometry_reply(&p);
        assert_eq!(v["ok"], json!(true), "{v}");
        assert_eq!(v["w"], json!(123.0), "{v}");
        assert_eq!(v["h"], json!(7.0), "{v}");
    }

    #[test]
    fn w416a_inline_visibility_reply_and_batch() {
        let nodes = r#"[
            {"t":1,"n":"html","a":{},"c":[1]},
            {"t":1,"n":"body","a":{},"c":[2,3,4]},
            {"t":1,"n":"div","a":{"id":"vis"},"c":[5]},
            {"t":1,"n":"div","a":{"id":"hid","style":"display:none"},"c":[6]},
            {"t":1,"n":"span","a":{"hidden":""},"c":[]},
            {"t":1,"n":"span","a":{"style":"visibility: hidden"},"c":[]},
            {"t":1,"n":"b","a":{},"c":[]}
        ]"#;
        // Target 2: visible; target 3: inline display:none; target 4: hidden.
        let v2 = inline_visibility_reply(&payload(nodes, 2, "", 800.0));
        assert_eq!(v2["ok"], json!(true), "{v2}");
        assert_eq!(v2["visible"], json!(true), "{v2}");
        assert_eq!(v2["display_none"], json!(false), "{v2}");
        assert_eq!(v2["hidden_subtree"], json!(false), "{v2}");
        let v3 = inline_visibility_reply(&payload(nodes, 3, "", 800.0));
        assert_eq!(v3["display_none"], json!(true), "{v3}");
        assert_eq!(v3["hidden_subtree"], json!(true), "{v3}");
        // Child of a display:none subtree is hidden_subtree even though the
        // child's own inline style is empty.
        let v6 = inline_visibility_reply(&payload(nodes, 6, "", 800.0));
        assert_eq!(v6["display_none"], json!(false), "{v6}");
        assert_eq!(v6["hidden_subtree"], json!(true), "{v6}");
        let v4 = inline_visibility_reply(&payload(nodes, 4, "", 800.0));
        assert_eq!(v4["display_none"], json!(true), "{v4}");
        // span visibility:hidden keeps its box (not display:none).
        let v5 = inline_visibility_reply(&payload(nodes, 5, "", 800.0));
        assert_eq!(v5["visibility_hidden"], json!(true), "{v5}");
        assert_eq!(v5["display_none"], json!(false), "{v5}");

        let batch = format!(r#"{{"nodes":{nodes},"targets":[2,3,5,99]}}"#);
        let b = inline_visibility_batch_reply(&batch);
        assert_eq!(b["ok"], json!(true), "{b}");
        let r = b["results"].as_array().unwrap();
        assert_eq!(r.len(), 4);
        assert_eq!(r[0]["visible"], json!(true));
        assert_eq!(r[1]["display_none"], json!(true));
        assert_eq!(r[2]["visibility_hidden"], json!(true));
        assert_eq!(r[3], json!(null));
    }

    #[test]
    fn w423a_class_visibility_in_stub_geometry_and_inline_vis() {
        // Extraction mode turns lazy_css + stub_geometry on; sheets are sent
        // on the wire by the prelude from the deferred stylesheets.
        let _g = EnvGuard::set(&[
            ("KYVELIX_EXTRACTION_MODE", Some("1")),
            ("KYVELIX_SCRAPE_STUB_GEOMETRY", Some("1")),
            ("KYVELIX_SCRAPE_LAZY_CSS", None),
            ("KYVELIX_SCRAPE_VIEWPORT_WIDTH", Some("1024")),
            ("KYVELIX_SCRAPE_VIEWPORT_HEIGHT", Some("768")),
            ("KYVELIX_SCRAPE_PERSONA_SEED", Some("0x1234")),
        ]);
        let nodes = r#"[
            {"t":1,"n":"html","a":{},"c":[1]},
            {"t":1,"n":"body","a":{},"c":[2,3,4,5,6,7]},
            {"t":1,"n":"div","a":{"id":"h-class","class":"css-hidden"},"c":[]},
            {"t":1,"n":"div","a":{"id":"v-class","class":"v-hidden"},"c":[]},
            {"t":1,"n":"div","a":{"id":"in-win","class":"css-hidden","style":"display:block"},"c":[]},
            {"t":1,"n":"div","a":{"id":"wrap","class":"anc-hidden"},"c":[8]},
            {"t":1,"n":"div","a":{"id":"media","class":"media-hidden"},"c":[]},
            {"t":1,"n":"div","a":{"id":"vis","class":"shown"},"c":[]},
            {"t":1,"n":"span","a":{"id":"anc-child"},"c":[]}
        ]"#;
        let sheets = r#".css-hidden{display:none} .v-hidden{visibility:hidden} .anc-hidden{display:none} @media screen{.media-hidden{display:none}} .shown{display:block}"#;
        let p = payload_with_vh_extra(nodes, 2, &[sheets], 800.0, 600.0);
        let v = offset_geometry_reply(&p);
        assert_eq!(v["ok"], json!(true), "{v}");
        assert_eq!(v["op"], json!(null), "{v}");
        assert_eq!(v["w"], json!(0.0), "{v}");
        assert_eq!(v["h"], json!(0.0), "{v}");

        // Ancestor class display:none hides the child's stub box.
        let pchild = payload_with_vh_extra(nodes, 8, &[sheets], 800.0, 600.0);
        let vc = offset_geometry_reply(&pchild);
        assert_eq!(vc["ok"], json!(true), "{vc}");
        assert_eq!(vc["w"], json!(0.0), "{vc}");

        // Inline display beats the class rule -> still a real (non-zero) box.
        let pin = payload_with_vh_extra(nodes, 4, &[sheets], 800.0, 600.0);
        let vin = offset_geometry_reply(&pin);
        assert_eq!(vin["ok"], json!(true), "{vin}");
        assert!(vin["w"].as_f64().unwrap() > 0.0, "{vin}");

        // visibility:hidden keeps its box (probe shape: non-zero box).
        let pvis = payload_with_vh_extra(nodes, 3, &[sheets], 800.0, 600.0);
        let vvis = offset_geometry_reply(&pvis);
        assert_eq!(vvis["ok"], json!(true), "{vvis}");
        assert!(vvis["w"].as_f64().unwrap() > 0.0, "{vvis}");

        // W467A: `@media screen` matches the default screen options, so the
        // .media-hidden rule applies and the stub box is zeroed.
        let pmed = payload_with_vh_extra(nodes, 6, &[sheets], 800.0, 600.0);
        let vmed = offset_geometry_reply(&pmed);
        assert_eq!(vmed["ok"], json!(true), "{vmed}");
        assert_eq!(vmed["w"], json!(0.0), "{vmed}");

        // Visible control unchanged.
        let pv = payload_with_vh_extra(nodes, 7, &[sheets], 800.0, 600.0);
        let vv = offset_geometry_reply(&pv);
        assert_eq!(vv["ok"], json!(true), "{vv}");
        assert!(vv["w"].as_f64().unwrap() > 0.0, "{vv}");

        // innerText/extraction batch path: class-hidden + ancestor-hidden
        // excluded; visibility:hidden flagged; visible unchanged.
        let batch = format!(
            r#"{{"nodes":{nodes},"targets":[2,3,5,8,7],"sheets":[{}]}}"#,
            serde_json::to_string(sheets).unwrap()
        );
        let b = inline_visibility_batch_reply(&batch);
        assert_eq!(b["ok"], json!(true), "{b}");
        let r = b["results"].as_array().unwrap();
        assert_eq!(r[0]["display_none"], json!(true), "{b}");
        assert_eq!(r[0]["hidden_subtree"], json!(true), "{b}");
        assert_eq!(r[1]["visibility_hidden"], json!(true), "{b}");
        assert_eq!(r[1]["display_none"], json!(false), "{b}");
        assert_eq!(r[2]["display_none"], json!(true), "{b}");
        assert_eq!(r[3]["hidden_subtree"], json!(true), "{b}");
        assert_eq!(r[4]["visible"], json!(true), "{b}");
        assert_eq!(r[4]["display_none"], json!(false), "{b}");
        let d = css::scrape::css_diagnostics();
        // KYVELIX-W442A: the W437A byte scan indexes these visibility rules
        // without materializing any deferred stylesheet shell.
        assert_eq!(d.sheets_materialized, 0, "{d:?}");
    }

    fn payload_with_vh_extra(nodes: &str, target: i64, sheets: &[&str], vw: f64, vh: f64) -> String {
        let joined = sheets
            .iter()
            .map(|s| serde_json::to_string(s).unwrap())
            .collect::<Vec<_>>()
            .join(",");
        format!(r#"{{"vw":{vw},"vh":{vh},"sheets":[{joined}],"nodes":{nodes},"target":{target}}}"#)
    }
}
