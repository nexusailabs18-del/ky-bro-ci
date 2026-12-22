//! KYVELIX-W467A: lightweight media-query evaluator for the visibility scan.
//!
//! Evaluates `@media` preludes against [`VisScanOptions`] without allocating
//! (except a small stack `SmallVec` of tokens). Known features: width/height
//! (min/max/range), device-width/height, orientation, aspect-ratio,
//! resolution, color, prefers-color-scheme, prefers-reduced-motion, media
//! types (all/screen/print/speech), `not`/`only`/`and`/`or`. Unknown features
//! follow [`VisUnknownMedia`] (default conservative include).

use crate::scrape::{VisColorScheme, VisMediaType, VisScanOptions, VisUnknownMedia};
use smallvec::SmallVec;

#[inline]
fn eq_ic(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
}

#[inline]
fn starts_with_ic(s: &str, prefix: &str) -> bool {
    s.len() >= prefix.len() && s.as_bytes()[..prefix.len()].eq_ignore_ascii_case(prefix.as_bytes())
}

fn starts_with_word_ic(s: &str, w: &str) -> bool {
    s.len() >= w.len()
        && s.as_bytes()[..w.len()].eq_ignore_ascii_case(w.as_bytes())
        && s[w.len()..]
            .chars()
            .next()
            .map_or(true, |c| c.is_whitespace() || c == '(')
}

#[inline]
fn unknown_media(opts: &VisScanOptions<'_>) -> bool {
    matches!(opts.unknown_media, VisUnknownMedia::Include)
}

fn find_top_level_comma(s: &str, start: usize) -> usize {
    let b = s.as_bytes();
    let n = b.len();
    let mut quote = 0u8;
    let mut depth = 0usize;
    let mut i = start;
    while i < n {
        let c = b[i];
        if quote != 0 {
            if c == b'\\' {
                i += 2;
                continue;
            }
            if c == quote {
                quote = 0;
            }
            i += 1;
            continue;
        }
        match c {
            b'"' | b'\'' => {
                quote = c;
                i += 1;
            }
            b'\\' => i += 2,
            b'(' | b'[' => {
                depth += 1;
                i += 1;
            }
            b')' | b']' => {
                depth = depth.saturating_sub(1);
                i += 1;
            }
            b',' if depth == 0 => return i,
            _ => i += 1,
        }
    }
    n
}

/// Evaluate a comma-separated media query list (empty → matches all).
pub(crate) fn media_list_matches(prelude: &str, opts: &VisScanOptions<'_>) -> bool {
    let p = prelude.trim();
    if p.is_empty() {
        return true;
    }
    let mut from = 0usize;
    let mut any = false;
    loop {
        let end = find_top_level_comma(p, from);
        let q = p[from..end].trim();
        if !q.is_empty() {
            any = true;
            if media_query_matches(q, opts) {
                return true;
            }
        }
        if end >= p.len() {
            break;
        }
        from = end + 1;
    }
    !any
}

#[derive(Clone, Copy)]
enum MqTok<'a> {
    Word(&'a str),
    Paren(&'a str),
}

fn next_mq_tok<'a>(s: &'a str, i: &mut usize) -> Option<MqTok<'a>> {
    let b = s.as_bytes();
    let n = b.len();
    while *i < n && b[*i].is_ascii_whitespace() {
        *i += 1;
    }
    if *i >= n {
        return None;
    }
    if b[*i] == b'(' {
        let start = *i + 1;
        let mut depth = 1usize;
        let mut j = start;
        let mut quote = 0u8;
        while j < n {
            let c = b[j];
            if quote != 0 {
                if c == b'\\' {
                    j += 2;
                    continue;
                }
                if c == quote {
                    quote = 0;
                }
                j += 1;
                continue;
            }
            match c {
                b'"' | b'\'' => {
                    quote = c;
                    j += 1;
                }
                b'\\' => j += 2,
                b'(' => {
                    depth += 1;
                    j += 1;
                }
                b')' => {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                    j += 1;
                }
                _ => j += 1,
            }
        }
        let inner = &s[start..j.min(n)];
        *i = (j + 1).min(n);
        Some(MqTok::Paren(inner))
    } else {
        let start = *i;
        while *i < n && !b[*i].is_ascii_whitespace() && b[*i] != b'(' {
            *i += 1;
        }
        Some(MqTok::Word(&s[start..*i]))
    }
}

fn tokenize(s: &str) -> SmallVec<[MqTok<'_>; 8]> {
    let mut toks = SmallVec::new();
    let mut i = 0usize;
    while let Some(t) = next_mq_tok(s, &mut i) {
        toks.push(t);
    }
    toks
}

fn media_type_matches(w: &str, opts: &VisScanOptions<'_>) -> bool {
    if eq_ic(w, "all") {
        true
    } else if eq_ic(w, "screen") {
        opts.media_type == VisMediaType::Screen
    } else if eq_ic(w, "print") {
        opts.media_type == VisMediaType::Print
    } else if eq_ic(w, "speech") {
        opts.media_type == VisMediaType::Speech
    } else {
        // Unknown media type never matches (standard CSS behaviour).
        false
    }
}

fn media_query_matches(q: &str, opts: &VisScanOptions<'_>) -> bool {
    let toks = tokenize(q);
    if toks.is_empty() {
        return true;
    }
    let mut idx = 0usize;
    let mut negate = false;
    if let Some(MqTok::Word(w)) = toks.get(idx) {
        if eq_ic(w, "not") {
            negate = true;
            idx += 1;
        } else if eq_ic(w, "only") {
            idx += 1;
        }
    }
    let mut result = true;
    if let Some(MqTok::Word(w)) = toks.get(idx) {
        if !eq_ic(w, "and") && !eq_ic(w, "or") && !eq_ic(w, "not") {
            result = media_type_matches(w, opts);
            idx += 1;
        }
    }
    let cond = if idx < toks.len() {
        eval_mq_chain_opt(&toks[idx..], opts)
    } else {
        Some(true)
    };
    let combined = match cond {
        Some(c) => Some(result && c),
        None if !result => Some(false),
        None => None,
    };
    match combined {
        Some(v) => {
            if negate {
                !v
            } else {
                v
            }
        }
        // Unknown feature: conservative policy applies regardless of `not`.
        None => unknown_media(opts),
    }
}

fn opt_and(a: Option<bool>, b: Option<bool>) -> Option<bool> {
    match (a, b) {
        (Some(false), _) | (_, Some(false)) => Some(false),
        (Some(true), Some(true)) => Some(true),
        _ => None,
    }
}

fn opt_or(a: Option<bool>, b: Option<bool>) -> Option<bool> {
    match (a, b) {
        (Some(true), _) | (_, Some(true)) => Some(true),
        (Some(false), Some(false)) => Some(false),
        _ => None,
    }
}

/// Evaluate an `and`/`or` chain (`and` binds tighter than `or`) with
/// three-valued logic (`None` = unknown feature).
fn eval_mq_chain_opt(toks: &[MqTok<'_>], opts: &VisScanOptions<'_>) -> Option<bool> {
    let mut or_val: Option<bool> = Some(false);
    let mut and_val: Option<bool> = Some(true);
    let mut pending_not = false;
    let mut i = 0usize;
    while i < toks.len() {
        match toks[i] {
            MqTok::Word(w) if eq_ic(w, "and") => {
                i += 1;
            }
            MqTok::Word(w) if eq_ic(w, "or") => {
                or_val = opt_or(or_val, and_val);
                and_val = Some(true);
                i += 1;
            }
            MqTok::Word(w) if eq_ic(w, "not") => {
                pending_not = !pending_not;
                i += 1;
            }
            MqTok::Paren(inner) => {
                let mut v = eval_mq_paren_opt(inner, opts);
                if pending_not {
                    v = v.map(|b| !b);
                    pending_not = false;
                }
                and_val = opt_and(and_val, v);
                i += 1;
            }
            MqTok::Word(_) => {
                let mut v: Option<bool> = None;
                if pending_not {
                    v = v.map(|b: bool| !b);
                    pending_not = false;
                }
                and_val = opt_and(and_val, v);
                i += 1;
            }
        }
    }
    opt_or(or_val, and_val)
}

fn eval_mq_paren_opt(inner: &str, opts: &VisScanOptions<'_>) -> Option<bool> {
    let t = inner.trim();
    if t.is_empty() {
        return None;
    }
    if t.starts_with('(') || starts_with_word_ic(t, "not") {
        let toks = tokenize(t);
        return eval_mq_chain_opt(&toks, opts);
    }
    eval_mq_feature_opt(t, opts)
}

fn find_top_level_colon(s: &str) -> Option<usize> {
    let b = s.as_bytes();
    let mut quote = 0u8;
    let mut depth = 0usize;
    let mut i = 0usize;
    while i < b.len() {
        let c = b[i];
        if quote != 0 {
            if c == b'\\' {
                i += 2;
                continue;
            }
            if c == quote {
                quote = 0;
            }
            i += 1;
            continue;
        }
        match c {
            b'"' | b'\'' => {
                quote = c;
                i += 1;
            }
            b'\\' => i += 2,
            b'(' | b'[' => {
                depth += 1;
                i += 1;
            }
            b')' | b']' => {
                depth = depth.saturating_sub(1);
                i += 1;
            }
            b':' if depth == 0 => return Some(i),
            _ => i += 1,
        }
    }
    None
}

fn eval_mq_feature_opt(t: &str, opts: &VisScanOptions<'_>) -> Option<bool> {
    if let Some(colon) = find_top_level_colon(t) {
        let name = t[..colon].trim();
        let value = t[colon + 1..].trim();
        return eval_feature_kv_opt(name, value, opts);
    }
    if t.as_bytes()
        .iter()
        .any(|c| matches!(c, b'<' | b'>' | b'='))
    {
        return eval_feature_range_opt(t, opts);
    }
    eval_feature_bool_opt(t.trim(), opts)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Cmp {
    Eq,
    Min,
    Max,
}

fn cmp_f32(actual: f32, expected: f32, cmp: Cmp) -> bool {
    match cmp {
        Cmp::Eq => (actual - expected).abs() < 0.01,
        Cmp::Min => actual >= expected - 0.001,
        Cmp::Max => actual <= expected + 0.001,
    }
}

fn eval_feature_kv_opt(name: &str, value: &str, opts: &VisScanOptions<'_>) -> Option<bool> {
    let (base, cmp) = if starts_with_ic(name, "min-") {
        (&name[4..], Cmp::Min)
    } else if starts_with_ic(name, "max-") {
        (&name[4..], Cmp::Max)
    } else {
        (name, Cmp::Eq)
    };
    if eq_ic(base, "width") || eq_ic(base, "device-width") {
        let v = parse_length_px(value)?;
        return Some(cmp_f32(opts.viewport_w, v, cmp));
    }
    if eq_ic(base, "height") || eq_ic(base, "device-height") {
        let v = parse_length_px(value)?;
        return Some(cmp_f32(opts.viewport_h, v, cmp));
    }
    if eq_ic(base, "aspect-ratio") || eq_ic(base, "device-aspect-ratio") {
        let v = parse_ratio(value)?;
        if opts.viewport_h <= 0.0 {
            return None;
        }
        return Some(cmp_f32(opts.viewport_w / opts.viewport_h, v, cmp));
    }
    if eq_ic(base, "resolution") {
        let v = parse_resolution_dppx(value)?;
        return Some(cmp_f32(opts.device_pixel_ratio, v, cmp));
    }
    if eq_ic(base, "color") {
        let v = parse_number(value)?;
        return Some(cmp_f32(opts.color_depth as f32, v, cmp));
    }
    if cmp != Cmp::Eq {
        return None;
    }
    if eq_ic(base, "orientation") {
        let landscape = opts.viewport_w >= opts.viewport_h;
        if eq_ic(value, "landscape") {
            return Some(landscape);
        }
        if eq_ic(value, "portrait") {
            return Some(!landscape);
        }
        return None;
    }
    if eq_ic(base, "prefers-color-scheme") {
        if eq_ic(value, "light") {
            return Some(opts.prefers_color_scheme == VisColorScheme::Light);
        }
        if eq_ic(value, "dark") {
            return Some(opts.prefers_color_scheme == VisColorScheme::Dark);
        }
        return None;
    }
    if eq_ic(base, "prefers-reduced-motion") {
        if eq_ic(value, "reduce") {
            return Some(opts.prefers_reduced_motion);
        }
        if eq_ic(value, "no-preference") {
            return Some(!opts.prefers_reduced_motion);
        }
        return None;
    }
    None
}

fn eval_feature_bool_opt(name: &str, opts: &VisScanOptions<'_>) -> Option<bool> {
    if eq_ic(name, "width")
        || eq_ic(name, "height")
        || eq_ic(name, "device-width")
        || eq_ic(name, "device-height")
        || eq_ic(name, "orientation")
        || eq_ic(name, "aspect-ratio")
        || eq_ic(name, "resolution")
        || eq_ic(name, "color")
        || eq_ic(name, "prefers-color-scheme")
    {
        return Some(true);
    }
    if eq_ic(name, "prefers-reduced-motion") {
        return Some(opts.prefers_reduced_motion);
    }
    None
}

fn parse_number(s: &str) -> Option<f32> {
    let t = s.trim();
    if t.is_empty() {
        return None;
    }
    t.parse::<f32>().ok()
}

fn parse_length_px(s: &str) -> Option<f32> {
    let t = s.trim();
    let b = t.as_bytes();
    let mut i = 0usize;
    if i < b.len() && (b[i] == b'+' || b[i] == b'-') {
        i += 1;
    }
    let mut digits = false;
    while i < b.len() && (b[i].is_ascii_digit() || b[i] == b'.') {
        if b[i].is_ascii_digit() {
            digits = true;
        }
        i += 1;
    }
    if !digits {
        return None;
    }
    let num: f32 = t[..i].parse().ok()?;
    let unit = t[i..].trim();
    let factor = if unit.is_empty() || eq_ic(unit, "px") {
        1.0
    } else if eq_ic(unit, "em") || eq_ic(unit, "rem") {
        16.0
    } else if eq_ic(unit, "pt") {
        96.0 / 72.0
    } else if eq_ic(unit, "pc") {
        16.0
    } else if eq_ic(unit, "in") {
        96.0
    } else if eq_ic(unit, "cm") {
        96.0 / 2.54
    } else if eq_ic(unit, "mm") {
        96.0 / 25.4
    } else if eq_ic(unit, "q") {
        96.0 / 101.6
    } else if eq_ic(unit, "ex") || eq_ic(unit, "ch") {
        8.0
    } else {
        return None;
    };
    Some(num * factor)
}

fn parse_ratio(s: &str) -> Option<f32> {
    let t = s.trim();
    if let Some(slash) = t.find('/') {
        let a = parse_number(&t[..slash])?;
        let b = parse_number(&t[slash + 1..])?;
        if b == 0.0 {
            return None;
        }
        Some(a / b)
    } else {
        parse_number(t)
    }
}

fn parse_resolution_dppx(s: &str) -> Option<f32> {
    let t = s.trim();
    let b = t.as_bytes();
    let mut i = 0usize;
    while i < b.len() && (b[i].is_ascii_digit() || b[i] == b'.') {
        i += 1;
    }
    if i == 0 {
        return None;
    }
    let num: f32 = t[..i].parse().ok()?;
    let unit = t[i..].trim();
    if unit.is_empty() || eq_ic(unit, "dppx") || eq_ic(unit, "x") {
        Some(num)
    } else if eq_ic(unit, "dpi") {
        Some(num / 96.0)
    } else if eq_ic(unit, "dpcm") {
        Some(num / 37.795_276)
    } else {
        None
    }
}

fn feature_actual(name: &str, opts: &VisScanOptions<'_>) -> Option<f32> {
    if eq_ic(name, "width") || eq_ic(name, "device-width") {
        Some(opts.viewport_w)
    } else if eq_ic(name, "height") || eq_ic(name, "device-height") {
        Some(opts.viewport_h)
    } else if eq_ic(name, "aspect-ratio") || eq_ic(name, "device-aspect-ratio") {
        if opts.viewport_h > 0.0 {
            Some(opts.viewport_w / opts.viewport_h)
        } else {
            None
        }
    } else if eq_ic(name, "resolution") {
        Some(opts.device_pixel_ratio)
    } else if eq_ic(name, "color") {
        Some(opts.color_depth as f32)
    } else {
        None
    }
}

fn feature_value(name: &str, value: &str) -> Option<f32> {
    if eq_ic(name, "width")
        || eq_ic(name, "device-width")
        || eq_ic(name, "height")
        || eq_ic(name, "device-height")
    {
        parse_length_px(value)
    } else if eq_ic(name, "aspect-ratio") || eq_ic(name, "device-aspect-ratio") {
        parse_ratio(value)
    } else if eq_ic(name, "resolution") {
        parse_resolution_dppx(value)
    } else if eq_ic(name, "color") {
        parse_number(value)
    } else {
        None
    }
}

fn compare_op(actual: f32, expected: f32, op: &str) -> bool {
    match op {
        "<" => actual < expected,
        "<=" => actual <= expected + 0.001,
        ">" => actual > expected,
        ">=" => actual >= expected - 0.001,
        "=" => (actual - expected).abs() < 0.01,
        _ => false,
    }
}

fn invert_op(op: &str) -> &'static str {
    match op {
        "<" => ">",
        "<=" => ">=",
        ">" => "<",
        ">=" => "<=",
        _ => "=",
    }
}

/// Range syntax: `width >= 600px`, `600px <= width`, `600px <= width <= 1000px`.
fn eval_feature_range_opt(t: &str, opts: &VisScanOptions<'_>) -> Option<bool> {
    let b = t.as_bytes();
    let mut segs: SmallVec<[&str; 3]> = SmallVec::new();
    let mut ops: SmallVec<[&str; 2]> = SmallVec::new();
    let mut start = 0usize;
    let mut i = 0usize;
    while i < b.len() {
        let c = b[i];
        if c == b'<' || c == b'>' || c == b'=' {
            let op_start = i;
            if i + 1 < b.len() && b[i + 1] == b'=' {
                i += 2;
            } else {
                i += 1;
            }
            segs.push(t[start..op_start].trim());
            ops.push(&t[op_start..i]);
            start = i;
        } else {
            i += 1;
        }
    }
    segs.push(t[start..].trim());
    if segs.len() < 2 || ops.is_empty() {
        return None;
    }
    // Identify the feature-name segment.
    let mut feat_idx = None;
    for (k, seg) in segs.iter().enumerate() {
        if feature_actual(seg, opts).is_some() {
            feat_idx = Some(k);
            break;
        }
    }
    let fi = feat_idx?;
    let name = segs[fi];
    let actual = feature_actual(name, opts)?;
    if segs.len() == 2 {
        let op = ops[0];
        if fi == 0 {
            let v = feature_value(name, segs[1])?;
            Some(compare_op(actual, v, op))
        } else {
            let v = feature_value(name, segs[0])?;
            Some(compare_op(actual, v, invert_op(op)))
        }
    } else if segs.len() == 3 && fi == 1 {
        let l = feature_value(name, segs[0])?;
        let r = feature_value(name, segs[2])?;
        Some(compare_op(actual, l, invert_op(ops[0])) && compare_op(actual, r, ops[1]))
    } else {
        None
    }
}
