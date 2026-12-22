//! Shorthand ↔ longhand expansion & serialization (CSSOM + per-property specs).
//!
//! KYVELIX-W154A: the numeric `PropertyRegistry` in `properties.rs` maps each
//! shorthand to its longhand `PropertyId`s, but that module is unwired draft
//! code and nothing ever expanded a shorthand *value* into longhand values or
//! re-serialized a longhand set back into a shorthand. This module adds that as
//! a name-keyed **data table** so the CSSOM layer can decompose `margin: 1px
//! 2px` into its four longhands (and recombine them), matching the WPT
//! css/cssom expectations for `getComputedStyle` / `cssText`.
//!
//! The table is pure data (`SHORTHANDS`); the per-family expansion and
//! serialization logic is centralized in [`expand`] / [`serialize`], dispatched
//! on each entry's [`Strategy`]. `expand` produces [`Declaration`]s (so callers
//! get CSSOM `to_css()` for free); `serialize` recombines a longhand set back
//! into the canonical shorthand value for the families where that is
//! well-defined (box, pair, border, grid, flex/list-style/text-decoration).

use crate::Declaration;

/// How a shorthand's component value list maps onto its longhands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Strategy {
    /// 1–4 box values replicated to top/right/bottom/left (`margin`, `padding`,
    /// `inset`, `border-width`, `border-style`, `border-color`,
    /// `scroll-margin`, `scroll-padding`, `border-radius`).
    Sides4,
    /// 1–2 values replicated across two axes/edges (`overflow`,
    /// `overscroll-behavior`, `gap`, `place-content`, `place-items`,
    /// `place-self`).
    Pair2,
    /// `<line-width> || <line-style> || <color>` for one physical/logical
    /// border side (`border-top`, `border-block-start`, …).
    BorderSide,
    /// `<line-width> || <line-style> || <color>` applied to all four sides
    /// (`border`).
    BorderAll,
    /// `<grid-line>[/<grid-line>]` (`grid-column`, `grid-row`).
    GridPair,
    /// `<grid-line>[/<grid-line>]{0,3}` (`grid-area`).
    GridArea,
    /// `font` — `[style || variant || weight || stretch]? size[/lh]? family`.
    Font,
    /// `flex` — `none | [<grow> <shrink>? || <basis>]`.
    Flex,
    /// `list-style` — `[<type> || <position> || <image>]`.
    ListStyle,
    /// `text-decoration` — `[<line> || <thickness> || <style> || <color>]`.
    TextDecoration,
    /// `background` — `<bg-layer># , <final-bg-layer>`.
    Background,
}

/// One shorthand: its name, the ordered longhands it sets, and how its value
/// maps onto them.
#[derive(Debug, Clone, Copy)]
pub struct ShorthandDef {
    pub name: &'static str,
    pub longhands: &'static [&'static str],
    pub strategy: Strategy,
}

/// The shorthand → longhand data table.
pub const SHORTHANDS: &[ShorthandDef] = &[
    // --- box shorthands (top/right/bottom/left) ---
    ShorthandDef {
        name: "margin",
        longhands: &["margin-top", "margin-right", "margin-bottom", "margin-left"],
        strategy: Strategy::Sides4,
    },
    ShorthandDef {
        name: "padding",
        longhands: &[
            "padding-top",
            "padding-right",
            "padding-bottom",
            "padding-left",
        ],
        strategy: Strategy::Sides4,
    },
    ShorthandDef {
        name: "inset",
        longhands: &["top", "right", "bottom", "left"],
        strategy: Strategy::Sides4,
    },
    ShorthandDef {
        name: "border-width",
        longhands: &[
            "border-top-width",
            "border-right-width",
            "border-bottom-width",
            "border-left-width",
        ],
        strategy: Strategy::Sides4,
    },
    ShorthandDef {
        name: "border-style",
        longhands: &[
            "border-top-style",
            "border-right-style",
            "border-bottom-style",
            "border-left-style",
        ],
        strategy: Strategy::Sides4,
    },
    ShorthandDef {
        name: "border-color",
        longhands: &[
            "border-top-color",
            "border-right-color",
            "border-bottom-color",
            "border-left-color",
        ],
        strategy: Strategy::Sides4,
    },
    ShorthandDef {
        name: "scroll-margin",
        longhands: &[
            "scroll-margin-top",
            "scroll-margin-right",
            "scroll-margin-bottom",
            "scroll-margin-left",
        ],
        strategy: Strategy::Sides4,
    },
    ShorthandDef {
        name: "scroll-padding",
        longhands: &[
            "scroll-padding-top",
            "scroll-padding-right",
            "scroll-padding-bottom",
            "scroll-padding-left",
        ],
        strategy: Strategy::Sides4,
    },
    // border-radius corners are TL/TR/BR/BL — same positional replication.
    ShorthandDef {
        name: "border-radius",
        longhands: &[
            "border-top-left-radius",
            "border-top-right-radius",
            "border-bottom-right-radius",
            "border-bottom-left-radius",
        ],
        strategy: Strategy::Sides4,
    },
    // --- two-axis / two-edge shorthands ---
    ShorthandDef {
        name: "overflow",
        longhands: &["overflow-x", "overflow-y"],
        strategy: Strategy::Pair2,
    },
    ShorthandDef {
        name: "overscroll-behavior",
        longhands: &["overscroll-behavior-x", "overscroll-behavior-y"],
        strategy: Strategy::Pair2,
    },
    ShorthandDef {
        name: "gap",
        longhands: &["row-gap", "column-gap"],
        strategy: Strategy::Pair2,
    },
    ShorthandDef {
        name: "place-content",
        longhands: &["align-content", "justify-content"],
        strategy: Strategy::Pair2,
    },
    ShorthandDef {
        name: "place-items",
        longhands: &["align-items", "justify-items"],
        strategy: Strategy::Pair2,
    },
    ShorthandDef {
        name: "place-self",
        longhands: &["align-self", "justify-self"],
        strategy: Strategy::Pair2,
    },
    // --- per-side border (width || style || color) ---
    ShorthandDef {
        name: "border-top",
        longhands: &["border-top-width", "border-top-style", "border-top-color"],
        strategy: Strategy::BorderSide,
    },
    ShorthandDef {
        name: "border-right",
        longhands: &[
            "border-right-width",
            "border-right-style",
            "border-right-color",
        ],
        strategy: Strategy::BorderSide,
    },
    ShorthandDef {
        name: "border-bottom",
        longhands: &[
            "border-bottom-width",
            "border-bottom-style",
            "border-bottom-color",
        ],
        strategy: Strategy::BorderSide,
    },
    ShorthandDef {
        name: "border-left",
        longhands: &[
            "border-left-width",
            "border-left-style",
            "border-left-color",
        ],
        strategy: Strategy::BorderSide,
    },
    ShorthandDef {
        name: "border-block-start",
        longhands: &[
            "border-block-start-width",
            "border-block-start-style",
            "border-block-start-color",
        ],
        strategy: Strategy::BorderSide,
    },
    ShorthandDef {
        name: "border-block-end",
        longhands: &[
            "border-block-end-width",
            "border-block-end-style",
            "border-block-end-color",
        ],
        strategy: Strategy::BorderSide,
    },
    ShorthandDef {
        name: "border-inline-start",
        longhands: &[
            "border-inline-start-width",
            "border-inline-start-style",
            "border-inline-start-color",
        ],
        strategy: Strategy::BorderSide,
    },
    ShorthandDef {
        name: "border-inline-end",
        longhands: &[
            "border-inline-end-width",
            "border-inline-end-style",
            "border-inline-end-color",
        ],
        strategy: Strategy::BorderSide,
    },
    // --- all-sides border ---
    ShorthandDef {
        name: "border",
        longhands: &[
            "border-top-width",
            "border-top-style",
            "border-top-color",
            "border-right-width",
            "border-right-style",
            "border-right-color",
            "border-bottom-width",
            "border-bottom-style",
            "border-bottom-color",
            "border-left-width",
            "border-left-style",
            "border-left-color",
        ],
        strategy: Strategy::BorderAll,
    },
    // --- grid placement ---
    ShorthandDef {
        name: "grid-column",
        longhands: &["grid-column-start", "grid-column-end"],
        strategy: Strategy::GridPair,
    },
    ShorthandDef {
        name: "grid-row",
        longhands: &["grid-row-start", "grid-row-end"],
        strategy: Strategy::GridPair,
    },
    ShorthandDef {
        name: "grid-area",
        longhands: &[
            "grid-row-start",
            "grid-column-start",
            "grid-row-end",
            "grid-column-end",
        ],
        strategy: Strategy::GridArea,
    },
    // --- component shorthands ---
    ShorthandDef {
        name: "font",
        longhands: &[
            "font-style",
            "font-variant",
            "font-weight",
            "font-stretch",
            "font-size",
            "line-height",
            "font-family",
        ],
        strategy: Strategy::Font,
    },
    ShorthandDef {
        name: "flex",
        longhands: &["flex-grow", "flex-shrink", "flex-basis"],
        strategy: Strategy::Flex,
    },
    ShorthandDef {
        name: "list-style",
        longhands: &["list-style-type", "list-style-position", "list-style-image"],
        strategy: Strategy::ListStyle,
    },
    ShorthandDef {
        name: "text-decoration",
        longhands: &[
            "text-decoration-line",
            "text-decoration-thickness",
            "text-decoration-style",
            "text-decoration-color",
        ],
        strategy: Strategy::TextDecoration,
    },
    ShorthandDef {
        name: "background",
        longhands: &[
            "background-image",
            "background-position",
            "background-size",
            "background-repeat",
            "background-attachment",
            "background-origin",
            "background-clip",
            "background-color",
        ],
        strategy: Strategy::Background,
    },
];

/// Is `name` a shorthand this table can decompose?
pub fn is_shorthand(name: &str) -> bool {
    SHORTHANDS.iter().any(|d| d.name == name)
}

/// The ordered longhands `name` sets, or `None` if it is not a known shorthand.
pub fn longhands_of(name: &str) -> Option<&'static [&'static str]> {
    SHORTHANDS
        .iter()
        .find(|d| d.name == name)
        .map(|d| d.longhands)
}

fn def_of(name: &str) -> Option<&'static ShorthandDef> {
    SHORTHANDS.iter().find(|d| d.name == name)
}

/// Expand a shorthand declaration into its longhand [`Declaration`]s.
///
/// Returns `None` when `name` is not a known shorthand or the value cannot be
/// decomposed (the caller then keeps the declaration verbatim). The `important`
/// flag is copied onto every produced longhand.
pub fn expand(name: &str, value: &str, important: bool) -> Option<Vec<Declaration>> {
    let def = def_of(name)?;
    let pairs: Vec<(String, String)> = match def.strategy {
        Strategy::Sides4 => {
            // Elliptical `border-radius: a / b` is not decomposed.
            if has_slash(value) {
                return None;
            }
            expand_sides4(def.longhands, value)
        }
        Strategy::Pair2 => expand_pair2(def.longhands, value),
        Strategy::BorderSide => expand_border_side(def.longhands, value),
        Strategy::BorderAll => expand_border_all(value),
        Strategy::GridPair => expand_grid_pair(def.longhands, value),
        Strategy::GridArea => expand_grid_area(def.longhands, value),
        Strategy::Font => expand_font(value),
        Strategy::Flex => expand_flex(value),
        Strategy::ListStyle => expand_list_style(value),
        Strategy::TextDecoration => expand_text_decoration(value),
        Strategy::Background => expand_background(value),
    };
    if pairs.is_empty() {
        return None;
    }
    Some(
        pairs
            .into_iter()
            .map(|(property, value)| Declaration {
                property,
                value,
                important,
            })
            .collect(),
    )
}

/// Recombine a longhand set back into the canonical shorthand value.
///
/// `longhands` is a list of `(longhand-name, value)` pairs (order-independent).
/// Returns `None` when `name` is not a known shorthand, a required longhand is
/// missing, or the family has no well-defined shorthand serialization (`font`,
/// `background` — kept as longhands).
pub fn serialize(name: &str, longhands: &[(&str, &str)]) -> Option<String> {
    let def = def_of(name)?;
    match def.strategy {
        Strategy::Sides4 => serialize_sides4(def.longhands, longhands),
        Strategy::Pair2 => serialize_pair2(def.longhands, longhands),
        Strategy::BorderSide => serialize_border_side(def.longhands, longhands),
        Strategy::BorderAll => serialize_border_all(longhands),
        Strategy::GridPair => serialize_grid_pair(def.longhands, longhands),
        Strategy::GridArea => serialize_grid_area(def.longhands, longhands),
        Strategy::Flex | Strategy::ListStyle | Strategy::TextDecoration => {
            serialize_join_all(def.longhands, longhands)
        }
        // No well-defined single-value shorthand serialization.
        Strategy::Font | Strategy::Background => None,
    }
}

// ---------------------------------------------------------------------------
// value tokenization helpers
// ---------------------------------------------------------------------------

/// Split a component value list on top-level whitespace, honoring `()`, `[]`
/// and quoted strings (with `\` escapes). Empty input yields no components.
fn split_ws(value: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut depth = 0usize;
    let mut quote: Option<char> = None;
    let mut escaped = false;
    let mut cur = String::new();
    for c in value.chars() {
        if escaped {
            cur.push(c);
            escaped = false;
            continue;
        }
        if let Some(q) = quote {
            cur.push(c);
            if c == '\\' {
                escaped = true;
            } else if c == q {
                quote = None;
            }
            continue;
        }
        match c {
            '"' | '\'' => {
                quote = Some(c);
                cur.push(c);
            }
            '(' | '[' => {
                depth += 1;
                cur.push(c);
            }
            ')' | ']' => {
                depth = depth.saturating_sub(1);
                cur.push(c);
            }
            '\\' => {
                escaped = true;
                cur.push(c);
            }
            c if c.is_whitespace() && depth == 0 => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            c => cur.push(c),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// Does `value` contain a top-level `/` (e.g. elliptical `border-radius`)?
fn has_slash(value: &str) -> bool {
    crate::split_top_level(value, '/').len() > 1
}

/// Slash-separated, trimmed, non-empty parts of `value`.
fn slash_parts(value: &str) -> Vec<String> {
    crate::split_top_level(value, '/')
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

fn looks_like_length(s: &str) -> bool {
    let s = s.strip_prefix(['+', '-']).unwrap_or(s);
    s.starts_with(|c: char| c.is_ascii_digit() || c == '.')
}

fn is_number(s: &str) -> bool {
    !s.is_empty() && s.parse::<f64>().is_ok()
}

fn is_ident(s: &str) -> bool {
    s.chars()
        .next()
        .map(|c| c.is_ascii_alphabetic() || c == '-' || c == '_')
        .unwrap_or(false)
}

/// A `<custom-ident>`: a single ident that is not `auto`/`span`.
fn is_custom_ident(s: &str) -> bool {
    is_ident(s)
        && !s.contains(' ')
        && !s.eq_ignore_ascii_case("auto")
        && !s.eq_ignore_ascii_case("span")
}

fn is_image(t: &str) -> bool {
    let lc = t.to_ascii_lowercase();
    lc == "none"
        || lc.starts_with("url(")
        || lc.contains("gradient(")
        || lc.starts_with("image-set(")
        || lc.starts_with("image(")
        || lc.starts_with("cross-fade(")
        || lc.starts_with("paint(")
}

// ---------------------------------------------------------------------------
// expansion
// ---------------------------------------------------------------------------

fn expand_sides4(longhands: &[&str], value: &str) -> Vec<(String, String)> {
    let parts = split_ws(value);
    let quad = match parts.len() {
        1 => (
            parts[0].clone(),
            parts[0].clone(),
            parts[0].clone(),
            parts[0].clone(),
        ),
        2 => (
            parts[0].clone(),
            parts[1].clone(),
            parts[0].clone(),
            parts[1].clone(),
        ),
        3 => (
            parts[0].clone(),
            parts[1].clone(),
            parts[2].clone(),
            parts[1].clone(),
        ),
        4 => (
            parts[0].clone(),
            parts[1].clone(),
            parts[2].clone(),
            parts[3].clone(),
        ),
        _ => return Vec::new(),
    };
    vec![
        (longhands[0].to_string(), quad.0),
        (longhands[1].to_string(), quad.1),
        (longhands[2].to_string(), quad.2),
        (longhands[3].to_string(), quad.3),
    ]
}

fn expand_pair2(longhands: &[&str], value: &str) -> Vec<(String, String)> {
    let parts = split_ws(value);
    let (a, b) = match parts.len() {
        1 => (parts[0].clone(), parts[0].clone()),
        2 => (parts[0].clone(), parts[1].clone()),
        _ => return Vec::new(),
    };
    vec![(longhands[0].to_string(), a), (longhands[1].to_string(), b)]
}

enum BorderPart {
    Width,
    Style,
    Color,
}

fn classify_border_component(c: &str) -> BorderPart {
    let lc = c.to_ascii_lowercase();
    if matches!(
        lc.as_str(),
        "none"
            | "hidden"
            | "dotted"
            | "dashed"
            | "solid"
            | "double"
            | "groove"
            | "ridge"
            | "inset"
            | "outset"
    ) {
        BorderPart::Style
    } else if matches!(lc.as_str(), "thin" | "medium" | "thick") || looks_like_length(&lc) {
        BorderPart::Width
    } else {
        BorderPart::Color
    }
}

fn expand_border_side(longhands: &[&str], value: &str) -> Vec<(String, String)> {
    let mut width = None;
    let mut style = None;
    let mut color = None;
    for p in split_ws(value) {
        match classify_border_component(&p) {
            BorderPart::Width => width = Some(p),
            BorderPart::Style => style = Some(p),
            BorderPart::Color => color = Some(p),
        }
    }
    vec![
        (
            longhands[0].to_string(),
            width.unwrap_or_else(|| "medium".into()),
        ),
        (
            longhands[1].to_string(),
            style.unwrap_or_else(|| "none".into()),
        ),
        (
            longhands[2].to_string(),
            color.unwrap_or_else(|| "currentcolor".into()),
        ),
    ]
}

fn expand_border_all(value: &str) -> Vec<(String, String)> {
    let mut width = String::from("medium");
    let mut style = String::from("none");
    let mut color = String::from("currentcolor");
    for p in split_ws(value) {
        match classify_border_component(&p) {
            BorderPart::Width => width = p,
            BorderPart::Style => style = p,
            BorderPart::Color => color = p,
        }
    }
    let mut out = Vec::with_capacity(12);
    for side in ["top", "right", "bottom", "left"] {
        out.push((format!("border-{side}-width"), width.clone()));
        out.push((format!("border-{side}-style"), style.clone()));
        out.push((format!("border-{side}-color"), color.clone()));
    }
    out
}

fn expand_grid_pair(longhands: &[&str], value: &str) -> Vec<(String, String)> {
    let parts = slash_parts(value);
    let start = parts.first().cloned().unwrap_or_else(|| "auto".into());
    let end = match parts.get(1) {
        Some(e) => e.clone(),
        None => {
            if is_custom_ident(&start) {
                start.clone()
            } else {
                "auto".into()
            }
        }
    };
    vec![
        (longhands[0].to_string(), start),
        (longhands[1].to_string(), end),
    ]
}

fn expand_grid_area(longhands: &[&str], value: &str) -> Vec<(String, String)> {
    let parts = slash_parts(value);
    let rs = parts.first().cloned().unwrap_or_else(|| "auto".into());
    let cs = parts.get(1).cloned().unwrap_or_else(|| "auto".into());
    let re = parts.get(2).cloned().unwrap_or_else(|| {
        if is_custom_ident(&cs) {
            cs.clone()
        } else {
            "auto".into()
        }
    });
    let ce = parts.get(3).cloned().unwrap_or_else(|| {
        if is_custom_ident(&rs) {
            rs.clone()
        } else {
            "auto".into()
        }
    });
    vec![
        (longhands[0].to_string(), rs),
        (longhands[1].to_string(), cs),
        (longhands[2].to_string(), re),
        (longhands[3].to_string(), ce),
    ]
}

fn is_font_size(s: &str) -> bool {
    if looks_like_length(s) {
        return true;
    }
    matches!(
        s.to_ascii_lowercase().as_str(),
        "xx-small"
            | "x-small"
            | "small"
            | "medium"
            | "large"
            | "x-large"
            | "xx-large"
            | "xxx-large"
            | "larger"
            | "smaller"
    )
}

#[allow(clippy::too_many_arguments)]
fn classify_font_prelude(
    t: &str,
    style: &mut Option<String>,
    variant: &mut Option<String>,
    weight: &mut Option<String>,
    stretch: &mut Option<String>,
) {
    let lc = t.to_ascii_lowercase();
    match lc.as_str() {
        "italic" | "oblique" => *style = Some(t.to_string()),
        "small-caps" => *variant = Some(t.to_string()),
        "bold" | "bolder" | "lighter" => *weight = Some(t.to_string()),
        "ultra-condensed" | "extra-condensed" | "condensed" | "semi-condensed"
        | "semi-expanded" | "expanded" | "extra-expanded" | "ultra-expanded" => {
            *stretch = Some(t.to_string())
        }
        _ => {
            if is_number(t) {
                *weight = Some(t.to_string());
            }
            // `normal` and unknown tokens are ignored (they reset to initial).
        }
    }
}

fn expand_font(value: &str) -> Vec<(String, String)> {
    let slash = crate::split_top_level(value, '/');
    let mut style = None;
    let mut variant = None;
    let mut weight = None;
    let mut stretch = None;
    let size;
    let line_height;
    let family;
    match slash.len() {
        1 => {
            let toks = split_ws(slash[0]);
            let idx = match toks.iter().position(|t| is_font_size(t)) {
                Some(i) => i,
                None => return Vec::new(),
            };
            for t in &toks[..idx] {
                classify_font_prelude(t, &mut style, &mut variant, &mut weight, &mut stretch);
            }
            size = toks[idx].clone();
            line_height = "normal".to_string();
            let fam = toks[idx + 1..].join(" ");
            if fam.is_empty() {
                return Vec::new();
            }
            family = fam;
        }
        2 => {
            let head = split_ws(slash[0]);
            if head.is_empty() {
                return Vec::new();
            }
            let sz = head.last().unwrap().clone();
            for t in &head[..head.len() - 1] {
                classify_font_prelude(t, &mut style, &mut variant, &mut weight, &mut stretch);
            }
            size = sz;
            let tail = split_ws(slash[1]);
            if tail.len() < 2 {
                return Vec::new();
            }
            line_height = tail[0].clone();
            let fam = tail[1..].join(" ");
            if fam.is_empty() {
                return Vec::new();
            }
            family = fam;
        }
        _ => return Vec::new(),
    }
    vec![
        (
            "font-style".into(),
            style.unwrap_or_else(|| "normal".into()),
        ),
        (
            "font-variant".into(),
            variant.unwrap_or_else(|| "normal".into()),
        ),
        (
            "font-weight".into(),
            weight.unwrap_or_else(|| "normal".into()),
        ),
        (
            "font-stretch".into(),
            stretch.unwrap_or_else(|| "normal".into()),
        ),
        ("font-size".into(), size),
        ("line-height".into(), line_height),
        ("font-family".into(), family),
    ]
}

fn expand_flex(value: &str) -> Vec<(String, String)> {
    let v = value.trim();
    if v.eq_ignore_ascii_case("none") {
        return vec![
            ("flex-grow".into(), "0".into()),
            ("flex-shrink".into(), "0".into()),
            ("flex-basis".into(), "auto".into()),
        ];
    }
    let mut numbers: Vec<String> = Vec::new();
    let mut basis: Option<String> = None;
    for t in split_ws(v) {
        if basis.is_none() && numbers.len() < 2 && is_number(&t) {
            numbers.push(t);
        } else {
            basis = Some(t);
        }
    }
    let grow = numbers.first().cloned().unwrap_or_else(|| "1".into());
    let shrink = numbers.get(1).cloned().unwrap_or_else(|| "1".into());
    let basis = basis.unwrap_or_else(|| "0%".into());
    vec![
        ("flex-grow".into(), grow),
        ("flex-shrink".into(), shrink),
        ("flex-basis".into(), basis),
    ]
}

fn expand_list_style(value: &str) -> Vec<(String, String)> {
    let mut typ = None;
    let mut pos = None;
    let mut img = None;
    for t in split_ws(value) {
        let lc = t.to_ascii_lowercase();
        if lc == "inside" || lc == "outside" {
            pos = Some(t);
        } else if is_image(&t) && lc != "none" {
            img = Some(t);
        } else if lc == "none" && typ.is_some() {
            // A second `none` (a type is already given) is the image, so
            // `square inside none` keeps type=square and sets image=none.
            img = Some(t);
        } else {
            typ = Some(t);
        }
    }
    vec![
        (
            "list-style-type".into(),
            typ.unwrap_or_else(|| "disc".into()),
        ),
        (
            "list-style-position".into(),
            pos.unwrap_or_else(|| "outside".into()),
        ),
        (
            "list-style-image".into(),
            img.unwrap_or_else(|| "none".into()),
        ),
    ]
}

fn expand_text_decoration(value: &str) -> Vec<(String, String)> {
    let mut lines: Vec<String> = Vec::new();
    let mut thickness = None;
    let mut style = None;
    let mut color = None;
    for t in split_ws(value) {
        let lc = t.to_ascii_lowercase();
        if matches!(
            lc.as_str(),
            "underline" | "overline" | "line-through" | "blink" | "none"
        ) {
            lines.push(t);
        } else if matches!(
            lc.as_str(),
            "solid" | "double" | "dotted" | "dashed" | "wavy"
        ) {
            style = Some(t);
        } else if matches!(lc.as_str(), "auto" | "from-font") || looks_like_length(&lc) {
            thickness = Some(t);
        } else {
            color = Some(t);
        }
    }
    let line = if lines.is_empty() {
        "none".to_string()
    } else {
        lines.join(" ")
    };
    vec![
        ("text-decoration-line".into(), line),
        (
            "text-decoration-thickness".into(),
            thickness.unwrap_or_else(|| "auto".into()),
        ),
        (
            "text-decoration-style".into(),
            style.unwrap_or_else(|| "solid".into()),
        ),
        (
            "text-decoration-color".into(),
            color.unwrap_or_else(|| "currentcolor".into()),
        ),
    ]
}

enum BgPart {
    Image,
    Position,
    Repeat,
    Attachment,
    Box,
    Color,
}

fn classify_bg(t: &str) -> BgPart {
    let lc = t.to_ascii_lowercase();
    if is_image(&lc) {
        BgPart::Image
    } else if matches!(
        lc.as_str(),
        "repeat" | "repeat-x" | "repeat-y" | "no-repeat" | "space" | "round"
    ) {
        BgPart::Repeat
    } else if matches!(lc.as_str(), "scroll" | "fixed" | "local") {
        BgPart::Attachment
    } else if matches!(
        lc.as_str(),
        "border-box" | "padding-box" | "content-box" | "text"
    ) {
        BgPart::Box
    } else if matches!(lc.as_str(), "left" | "center" | "right" | "top" | "bottom")
        || looks_like_length(&lc)
    {
        BgPart::Position
    } else {
        BgPart::Color
    }
}

fn is_bg_size(t: &str) -> bool {
    let lc = t.to_ascii_lowercase();
    matches!(lc.as_str(), "auto" | "cover" | "contain") || looks_like_length(&lc)
}

#[allow(clippy::type_complexity)]
fn parse_bg_layer(
    layer: &str,
    is_final: bool,
) -> (
    String,
    String,
    String,
    String,
    String,
    String,
    String,
    Option<String>,
) {
    let slash = crate::split_top_level(layer, '/');
    let (main_toks, size_tokens) = if slash.len() >= 2 {
        let after = split_ws(slash[1]);
        let mut sz = Vec::new();
        let mut rest = Vec::new();
        let mut taking = true;
        for t in after {
            if taking && sz.len() < 2 && is_bg_size(&t) {
                sz.push(t);
            } else {
                taking = false;
                rest.push(t);
            }
        }
        let mut main = split_ws(slash[0]);
        main.extend(rest);
        (main, sz)
    } else {
        (split_ws(layer), Vec::new())
    };

    let mut image = String::new();
    let mut position: Vec<String> = Vec::new();
    let mut repeat: Vec<String> = Vec::new();
    let mut attachment = String::new();
    let mut boxes: Vec<String> = Vec::new();
    let mut color: Option<String> = None;
    for t in &main_toks {
        match classify_bg(t) {
            BgPart::Image => {
                if image.is_empty() {
                    image = t.clone();
                }
            }
            BgPart::Position => position.push(t.clone()),
            BgPart::Repeat => repeat.push(t.clone()),
            BgPart::Attachment => attachment = t.clone(),
            BgPart::Box => boxes.push(t.clone()),
            BgPart::Color => {
                if is_final {
                    color = Some(t.clone());
                }
            }
        }
    }
    let size = if size_tokens.is_empty() {
        "auto".to_string()
    } else {
        size_tokens.join(" ")
    };
    let origin = boxes
        .first()
        .cloned()
        .unwrap_or_else(|| "padding-box".into());
    let clip = boxes.get(1).cloned().unwrap_or_else(|| origin.clone());
    (
        if image.is_empty() {
            "none".into()
        } else {
            image
        },
        if position.is_empty() {
            "0% 0%".into()
        } else {
            position.join(" ")
        },
        size,
        if repeat.is_empty() {
            "repeat".into()
        } else {
            repeat.join(" ")
        },
        if attachment.is_empty() {
            "scroll".into()
        } else {
            attachment
        },
        origin,
        clip,
        color,
    )
}

fn expand_background(value: &str) -> Vec<(String, String)> {
    let layers: Vec<&str> = crate::split_top_level(value, ',');
    let n = layers.len();
    let mut images = Vec::new();
    let mut positions = Vec::new();
    let mut sizes = Vec::new();
    let mut repeats = Vec::new();
    let mut attachments = Vec::new();
    let mut origins = Vec::new();
    let mut clips = Vec::new();
    let mut color = String::from("transparent");
    for (i, layer) in layers.iter().enumerate() {
        let (img, pos, size, rep, att, ori, cli, col) = parse_bg_layer(layer, i + 1 == n);
        images.push(img);
        positions.push(pos);
        sizes.push(size);
        repeats.push(rep);
        attachments.push(att);
        origins.push(ori);
        clips.push(cli);
        if let Some(c) = col {
            color = c;
        }
    }
    vec![
        ("background-image".into(), images.join(", ")),
        ("background-position".into(), positions.join(", ")),
        ("background-size".into(), sizes.join(", ")),
        ("background-repeat".into(), repeats.join(", ")),
        ("background-attachment".into(), attachments.join(", ")),
        ("background-origin".into(), origins.join(", ")),
        ("background-clip".into(), clips.join(", ")),
        ("background-color".into(), color),
    ]
}

// ---------------------------------------------------------------------------
// serialization (longhands → shorthand value)
// ---------------------------------------------------------------------------

fn lookup<'a>(pairs: &[(&'a str, &'a str)], name: &str) -> Option<&'a str> {
    pairs.iter().find(|(n, _)| *n == name).map(|(_, v)| *v)
}

fn serialize_sides4(longhands: &[&str], pairs: &[(&str, &str)]) -> Option<String> {
    let t = lookup(pairs, longhands[0])?;
    let r = lookup(pairs, longhands[1])?;
    let b = lookup(pairs, longhands[2])?;
    let l = lookup(pairs, longhands[3])?;
    let vals: Vec<&str> = if l == r {
        if b == t {
            if r == t {
                vec![t]
            } else {
                vec![t, r]
            }
        } else {
            vec![t, r, b]
        }
    } else {
        vec![t, r, b, l]
    };
    Some(vals.join(" "))
}

fn serialize_pair2(longhands: &[&str], pairs: &[(&str, &str)]) -> Option<String> {
    let a = lookup(pairs, longhands[0])?;
    let b = lookup(pairs, longhands[1])?;
    Some(if a == b {
        a.to_string()
    } else {
        format!("{a} {b}")
    })
}

fn serialize_border_side(longhands: &[&str], pairs: &[(&str, &str)]) -> Option<String> {
    let w = lookup(pairs, longhands[0])?;
    let s = lookup(pairs, longhands[1])?;
    let c = lookup(pairs, longhands[2])?;
    let mut out: Vec<&str> = Vec::new();
    if w != "medium" {
        out.push(w);
    }
    if s != "none" {
        out.push(s);
    }
    if c != "currentcolor" {
        out.push(c);
    }
    Some(out.join(" "))
}

fn serialize_border_all(pairs: &[(&str, &str)]) -> Option<String> {
    let mut first: Option<(String, String, String)> = None;
    for side in ["top", "right", "bottom", "left"] {
        let w = lookup(pairs, &format!("border-{side}-width"))?.to_string();
        let s = lookup(pairs, &format!("border-{side}-style"))?.to_string();
        let c = lookup(pairs, &format!("border-{side}-color"))?.to_string();
        match &first {
            None => first = Some((w, s, c)),
            Some((fw, fs, fc)) => {
                if *fw != w || *fs != s || *fc != c {
                    return None;
                }
            }
        }
    }
    let (w, s, c) = first?;
    let mut out: Vec<&str> = Vec::new();
    if w != "medium" {
        out.push(&w);
    }
    if s != "none" {
        out.push(&s);
    }
    if c != "currentcolor" {
        out.push(&c);
    }
    Some(out.join(" "))
}

fn serialize_grid_pair(longhands: &[&str], pairs: &[(&str, &str)]) -> Option<String> {
    let start = lookup(pairs, longhands[0])?;
    let end = lookup(pairs, longhands[1])?;
    if end == "auto" || (end == start && is_custom_ident(start)) {
        Some(start.to_string())
    } else {
        Some(format!("{start} / {end}"))
    }
}

fn serialize_grid_area(longhands: &[&str], pairs: &[(&str, &str)]) -> Option<String> {
    let rs = lookup(pairs, longhands[0])?.to_string();
    let cs = lookup(pairs, longhands[1])?.to_string();
    let re = lookup(pairs, longhands[2])?.to_string();
    let ce = lookup(pairs, longhands[3])?.to_string();
    let re_default = if is_custom_ident(&cs) {
        cs.clone()
    } else {
        "auto".to_string()
    };
    let ce_default = if is_custom_ident(&rs) {
        rs.clone()
    } else {
        "auto".to_string()
    };
    let mut out = vec![rs, cs];
    let re_needed = re != re_default;
    let ce_needed = ce != ce_default;
    if re_needed || ce_needed {
        out.push(re);
        if ce_needed {
            out.push(ce);
        }
    }
    if out.len() == 2 && out[0] == out[1] && is_custom_ident(&out[0]) {
        out.truncate(1);
    }
    Some(out.join(" / "))
}

fn serialize_join_all(longhands: &[&str], pairs: &[(&str, &str)]) -> Option<String> {
    let mut out: Vec<&str> = Vec::with_capacity(longhands.len());
    for lh in longhands {
        out.push(lookup(pairs, lh)?);
    }
    Some(out.join(" "))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vals(decls: &[Declaration]) -> Vec<(String, String)> {
        decls
            .iter()
            .map(|d| (d.property.clone(), d.value.clone()))
            .collect()
    }

    fn pairs_of(decls: &[Declaration]) -> Vec<(&str, &str)> {
        decls
            .iter()
            .map(|d| (d.property.as_str(), d.value.as_str()))
            .collect()
    }

    #[test]
    fn w154a_margin_box_replication() {
        let d = expand("margin", "1px 2px", false).unwrap();
        assert_eq!(
            vals(&d),
            vec![
                ("margin-top".into(), "1px".into()),
                ("margin-right".into(), "2px".into()),
                ("margin-bottom".into(), "1px".into()),
                ("margin-left".into(), "2px".into()),
            ]
        );
        assert_eq!(d[0].to_css(), "margin-top: 1px");
        assert_eq!(d[3].to_css(), "margin-left: 2px");
    }

    #[test]
    fn w154a_padding_three_and_four_values() {
        let d = expand("padding", "1px 2px 3px", false).unwrap();
        assert_eq!(
            vals(&d),
            vec![
                ("padding-top".into(), "1px".into()),
                ("padding-right".into(), "2px".into()),
                ("padding-bottom".into(), "3px".into()),
                ("padding-left".into(), "2px".into()),
            ]
        );
        let d = expand("padding", "1px 2px 3px 4px", false).unwrap();
        assert_eq!(d[3].value, "4px");
        let d = expand("padding", "5px", false).unwrap();
        assert!(d.iter().all(|x| x.value == "5px"));
    }

    #[test]
    fn w154a_inset_and_overflow_and_gap_pairs() {
        let d = expand("inset", "0", false).unwrap();
        assert_eq!(
            vals(&d),
            vec![
                ("top".into(), "0".into()),
                ("right".into(), "0".into()),
                ("bottom".into(), "0".into()),
                ("left".into(), "0".into()),
            ]
        );
        let d = expand("overflow", "hidden", false).unwrap();
        assert_eq!(
            vals(&d),
            vec![
                ("overflow-x".into(), "hidden".into()),
                ("overflow-y".into(), "hidden".into())
            ]
        );
        let d = expand("overflow", "hidden auto", false).unwrap();
        assert_eq!(d[1].value, "auto");
        let d = expand("gap", "10px 20px", false).unwrap();
        assert_eq!(
            vals(&d),
            vec![
                ("row-gap".into(), "10px".into()),
                ("column-gap".into(), "20px".into())
            ]
        );
        let d = expand("place-items", "center start", false).unwrap();
        assert_eq!(
            vals(&d),
            vec![
                ("align-items".into(), "center".into()),
                ("justify-items".into(), "start".into())
            ]
        );
    }

    #[test]
    fn w154a_border_side_and_all() {
        let d = expand("border-top", "solid blue", false).unwrap();
        assert_eq!(
            vals(&d),
            vec![
                ("border-top-width".into(), "medium".into()),
                ("border-top-style".into(), "solid".into()),
                ("border-top-color".into(), "blue".into()),
            ]
        );
        let d = expand("border", "1px solid red", false).unwrap();
        assert_eq!(d.len(), 12);
        assert_eq!(d[0].to_css(), "border-top-width: 1px");
        assert_eq!(d[1].to_css(), "border-top-style: solid");
        assert_eq!(d[2].to_css(), "border-top-color: red");
        assert_eq!(d[9].to_css(), "border-left-width: 1px");
    }

    #[test]
    fn w154a_grid_pair_and_area() {
        let d = expand("grid-column", "1 / 3", false).unwrap();
        assert_eq!(
            vals(&d),
            vec![
                ("grid-column-start".into(), "1".into()),
                ("grid-column-end".into(), "3".into())
            ]
        );
        let d = expand("grid-column", "span 2", false).unwrap();
        assert_eq!(
            vals(&d),
            vec![
                ("grid-column-start".into(), "span 2".into()),
                ("grid-column-end".into(), "auto".into())
            ]
        );
        let d = expand("grid-area", "1 / 2 / 3 / 4", false).unwrap();
        assert_eq!(
            vals(&d),
            vec![
                ("grid-row-start".into(), "1".into()),
                ("grid-column-start".into(), "2".into()),
                ("grid-row-end".into(), "3".into()),
                ("grid-column-end".into(), "4".into()),
            ]
        );
    }

    #[test]
    fn w154a_flex_variants() {
        let d = expand("flex", "none", false).unwrap();
        assert_eq!(
            vals(&d),
            vec![
                ("flex-grow".into(), "0".into()),
                ("flex-shrink".into(), "0".into()),
                ("flex-basis".into(), "auto".into())
            ]
        );
        let d = expand("flex", "2 3 30px", false).unwrap();
        assert_eq!(
            vals(&d),
            vec![
                ("flex-grow".into(), "2".into()),
                ("flex-shrink".into(), "3".into()),
                ("flex-basis".into(), "30px".into())
            ]
        );
        let d = expand("flex", "1", false).unwrap();
        assert_eq!(
            vals(&d),
            vec![
                ("flex-grow".into(), "1".into()),
                ("flex-shrink".into(), "1".into()),
                ("flex-basis".into(), "0%".into())
            ]
        );
    }

    #[test]
    fn w154a_list_style_and_text_decoration() {
        let d = expand("list-style", "square inside", false).unwrap();
        assert_eq!(
            vals(&d),
            vec![
                ("list-style-type".into(), "square".into()),
                ("list-style-position".into(), "inside".into()),
                ("list-style-image".into(), "none".into()),
            ]
        );
        let d = expand("list-style", "none", false).unwrap();
        assert_eq!(d[0].value, "none");
        assert_eq!(d[2].value, "none");
        let d = expand("text-decoration", "underline wavy red", false).unwrap();
        assert_eq!(
            vals(&d),
            vec![
                ("text-decoration-line".into(), "underline".into()),
                ("text-decoration-thickness".into(), "auto".into()),
                ("text-decoration-style".into(), "wavy".into()),
                ("text-decoration-color".into(), "red".into()),
            ]
        );
    }

    #[test]
    fn w154a_font_expansion() {
        let d = expand("font", "italic bold 12px/1.5 serif", false).unwrap();
        assert_eq!(
            vals(&d),
            vec![
                ("font-style".into(), "italic".into()),
                ("font-variant".into(), "normal".into()),
                ("font-weight".into(), "bold".into()),
                ("font-stretch".into(), "normal".into()),
                ("font-size".into(), "12px".into()),
                ("line-height".into(), "1.5".into()),
                ("font-family".into(), "serif".into()),
            ]
        );
        let d = expand("font", "16px sans-serif", false).unwrap();
        assert_eq!(d[4].value, "16px");
        assert_eq!(d[5].value, "normal");
        assert_eq!(d[6].value, "sans-serif");
    }

    #[test]
    fn w154a_background_expansion() {
        let d = expand("background", "red", false).unwrap();
        let v = vals(&d);
        assert_eq!(
            v.iter().find(|(n, _)| n == "background-color").unwrap().1,
            "red"
        );
        assert_eq!(
            v.iter().find(|(n, _)| n == "background-image").unwrap().1,
            "none"
        );
        let d = expand("background", "url(x.png) no-repeat", false).unwrap();
        let v = vals(&d);
        assert_eq!(
            v.iter().find(|(n, _)| n == "background-image").unwrap().1,
            "url(x.png)"
        );
        assert_eq!(
            v.iter().find(|(n, _)| n == "background-repeat").unwrap().1,
            "no-repeat"
        );
        let d = expand(
            "background",
            "#fff url(x.png) center / cover no-repeat",
            false,
        )
        .unwrap();
        let v = vals(&d);
        assert_eq!(
            v.iter().find(|(n, _)| n == "background-size").unwrap().1,
            "cover"
        );
        assert_eq!(
            v.iter()
                .find(|(n, _)| n == "background-position")
                .unwrap()
                .1,
            "center"
        );
        assert_eq!(
            v.iter().find(|(n, _)| n == "background-color").unwrap().1,
            "#fff"
        );
    }

    #[test]
    fn w154a_serialize_sides4_collapses() {
        let d = expand("margin", "1px 2px", false).unwrap();
        assert_eq!(serialize("margin", &pairs_of(&d)).unwrap(), "1px 2px");
        let d = expand("padding", "1px 2px 3px", false).unwrap();
        assert_eq!(serialize("padding", &pairs_of(&d)).unwrap(), "1px 2px 3px");
        let d = expand("inset", "0", false).unwrap();
        assert_eq!(serialize("inset", &pairs_of(&d)).unwrap(), "0");
        let d = expand("margin", "1px 2px 3px 4px", false).unwrap();
        assert_eq!(
            serialize("margin", &pairs_of(&d)).unwrap(),
            "1px 2px 3px 4px"
        );
    }

    #[test]
    fn w154a_serialize_pair2_and_border_and_grid() {
        let d = expand("overflow", "hidden", false).unwrap();
        assert_eq!(serialize("overflow", &pairs_of(&d)).unwrap(), "hidden");
        let d = expand("gap", "10px 20px", false).unwrap();
        assert_eq!(serialize("gap", &pairs_of(&d)).unwrap(), "10px 20px");
        let d = expand("border", "1px solid red", false).unwrap();
        assert_eq!(serialize("border", &pairs_of(&d)).unwrap(), "1px solid red");
        let d = expand("border-top", "solid blue", false).unwrap();
        assert_eq!(
            serialize("border-top", &pairs_of(&d)).unwrap(),
            "solid blue"
        );
        let d = expand("grid-column", "1 / 3", false).unwrap();
        assert_eq!(serialize("grid-column", &pairs_of(&d)).unwrap(), "1 / 3");
        let d = expand("grid-area", "1 / 2 / 3 / 4", false).unwrap();
        assert_eq!(
            serialize("grid-area", &pairs_of(&d)).unwrap(),
            "1 / 2 / 3 / 4"
        );
    }

    #[test]
    fn w154a_roundtrip_idempotent() {
        let cases = [
            ("margin", "1px 2px"),
            ("padding", "1px 2px 3px 4px"),
            ("inset", "0 auto"),
            ("overflow", "hidden auto"),
            ("gap", "10px"),
            ("place-self", "center end"),
            ("border", "2px dashed green"),
            ("border-left", "thick"),
            ("grid-column", "1 / 3"),
            ("grid-row", "span 2 / 4"),
            ("grid-area", "a"),
            ("flex", "2 3 30px"),
            ("flex", "none"),
            ("list-style", "square inside"),
            ("text-decoration", "underline overline wavy blue"),
        ];
        for (name, value) in cases {
            let first = expand(name, value, false).expect(name);
            let ser = serialize(name, &pairs_of(&first)).expect(name);
            let second = expand(name, &ser, false).expect(name);
            assert_eq!(
                vals(&first),
                vals(&second),
                "round-trip drifted for {name}: {value} -> {ser}"
            );
        }
    }

    #[test]
    fn w154a_important_propagates_and_unknown_none() {
        let d = expand("margin", "1px", true).unwrap();
        assert!(d.iter().all(|x| x.important));
        assert_eq!(d[0].to_css(), "margin-top: 1px !important");
        assert!(expand("color", "red", false).is_none());
        assert!(expand("not-a-prop", "x", false).is_none());
        // Elliptical border-radius is left undecomposed.
        assert!(expand("border-radius", "10px / 20px", false).is_none());
        assert!(expand("border-radius", "10px", false).is_some());
    }

    #[test]
    fn w154a_is_shorthand_and_longhands() {
        assert!(is_shorthand("margin"));
        assert!(is_shorthand("background"));
        assert!(is_shorthand("place-content"));
        assert!(!is_shorthand("color"));
        assert_eq!(longhands_of("gap"), Some(&["row-gap", "column-gap"][..]));
        assert_eq!(longhands_of("color"), None);
    }
}
