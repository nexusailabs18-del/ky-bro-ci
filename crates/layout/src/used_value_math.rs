//! used_value_math — css-values-4 math-function evaluator for the used-value
//! resolution pass (`crate::used_value`).
//!
//! Handles the subset the used-value pass needs: `calc()`, `min()`, `max()`,
//! `clamp()` and `fit-content()` over `<length-percentage>` terms, with
//! font-relative and viewport units absolutized against an environment the
//! caller supplies. Percentages stay symbolic (`Percent` / `Mix`) until the
//! caller resolves them against a containing-block size, so an indefinite
//! containing block yields `None` instead of a wrong pixel value.
//!
//! This module is deliberately engine-agnostic: no jsrt/dom/css types, plain
//! `f32` + `String` (readme.md §5.0 seam).

use std::collections::VecDeque;

/// Environment used to absolutize non-percentage units and to resolve
/// percentages inside `min()`/`max()`/`clamp()`/`fit-content()`.
#[derive(Debug, Clone, Copy, Default)]
pub struct MathEnv {
    /// Containing-block size for the property's percentage axis (None = indefinite).
    pub percent_base: Option<f32>,
    /// Element font size (em/ex/ch).
    pub font_size: Option<f32>,
    /// Root font size (rem).
    pub root_font_size: Option<f32>,
    /// Viewport size (vw/vh/vi/vb/vmin/vmax).
    pub viewport: Option<(f32, f32)>,
    /// Intrinsic sizes for `fit-content()`.
    pub min_content: Option<f32>,
    pub max_content: Option<f32>,
}

/// A value inside a math expression. `Number` only appears as an operand of
/// `*` / `/` (CSS type checking rejects it in sums).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum MathValue {
    Number(f32),
    /// Absolute length in px.
    Px(f32),
    /// Percentage on the 0–100 scale (`50.0` = 50%).
    Percent(f32),
    /// Linear combination `percent% + px` (e.g. `calc(100% - 40px)`).
    Mix { percent: f32, px: f32 },
}

impl MathValue {
    fn is_length_like(&self) -> bool {
        matches!(self, MathValue::Px(_) | MathValue::Percent(_) | MathValue::Mix { .. })
    }

    /// Resolve to an absolute px length against the environment.
    pub fn to_px(&self, env: &MathEnv) -> Option<f32> {
        match *self {
            MathValue::Px(v) => Some(v),
            MathValue::Percent(p) => env.percent_base.map(|b| b * p / 100.0),
            MathValue::Mix { percent, px } => env.percent_base.map(|b| b * percent / 100.0 + px),
            MathValue::Number(_) => None,
        }
    }

    fn add(&self, other: &MathValue) -> Option<MathValue> {
        if !self.is_length_like() || !other.is_length_like() {
            return None; // <number> ± <length> is invalid
        }
        Some(MathValue::Mix {
            percent: self.percent_part() + other.percent_part(),
            px: self.px_part() + other.px_part(),
        })
    }

    fn sub(&self, other: &MathValue) -> Option<MathValue> {
        if !self.is_length_like() || !other.is_length_like() {
            return None;
        }
        Some(MathValue::Mix {
            percent: self.percent_part() - other.percent_part(),
            px: self.px_part() - other.px_part(),
        })
    }

    fn mul(&self, other: &MathValue) -> Option<MathValue> {
        match (self, other) {
            (MathValue::Number(a), MathValue::Number(b)) => Some(MathValue::Number(a * b)),
            (MathValue::Number(a), v) if v.is_length_like() => Some(v.scaled(*a)),
            (v, MathValue::Number(b)) if v.is_length_like() => Some(v.scaled(*b)),
            _ => None, // <length> * <length> is invalid
        }
    }

    fn div(&self, other: &MathValue) -> Option<MathValue> {
        let b = match other {
            MathValue::Number(b) => *b,
            _ => return None,
        };
        if b == 0.0 {
            return None;
        }
        match self {
            MathValue::Number(a) => Some(MathValue::Number(a / b)),
            v if v.is_length_like() => Some(v.scaled(1.0 / b)),
            _ => None,
        }
    }

    fn scaled(&self, k: f32) -> MathValue {
        match *self {
            MathValue::Px(v) => MathValue::Px(v * k),
            MathValue::Percent(p) => MathValue::Percent(p * k),
            MathValue::Mix { percent, px } => MathValue::Mix { percent: percent * k, px: px * k },
            MathValue::Number(v) => MathValue::Number(v * k),
        }
    }

    fn percent_part(&self) -> f32 {
        match *self {
            MathValue::Percent(p) => p,
            MathValue::Mix { percent, .. } => percent,
            _ => 0.0,
        }
    }

    fn px_part(&self) -> f32 {
        match *self {
            MathValue::Px(v) => v,
            MathValue::Mix { px, .. } => px,
            _ => 0.0,
        }
    }
}

/// True when `value` starts with a math function this module understands.
pub fn is_math_function(value: &str) -> bool {
    let v = value.trim_start().to_ascii_lowercase();
    for f in ["calc", "min", "max", "clamp", "fit-content"] {
        if v.starts_with(f) {
            let rest = v[f.len()..].trim_start();
            if rest.starts_with('(') {
                return true;
            }
        }
    }
    false
}

/// Evaluate a math function to an absolute px length.
///
/// Returns `None` when the expression is malformed, uses an unsupported
/// unit without the matching environment entry, or still depends on a
/// percentage whose base is indefinite.
pub fn eval_to_px(value: &str, env: &MathEnv) -> Option<f32> {
    let tokens = tokenize(value)?;
    let mut p = Parser { tokens: tokens.into(), pos: 0, env: *env };
    let ast = p.parse_expr()?;
    if p.pos != p.tokens.len() {
        return None; // trailing garbage
    }
    let v = eval(&ast, env)?;
    v.to_px(env)
}

// ---------------------------------------------------------------------------
// Tokenizer
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    Num { value: f32, unit: String },
    Ident(String),
    Op(char),
    LParen,
    RParen,
    Comma,
}

fn tokenize(input: &str) -> Option<Vec<Tok>> {
    let b = input.as_bytes();
    let mut i = 0usize;
    let mut out = Vec::new();
    while i < b.len() {
        let c = b[i] as char;
        if c.is_whitespace() {
            i += 1;
            continue;
        }
        match c {
            '(' => {
                out.push(Tok::LParen);
                i += 1;
            }
            ')' => {
                out.push(Tok::RParen);
                i += 1;
            }
            ',' => {
                out.push(Tok::Comma);
                i += 1;
            }
            '+' | '-' | '*' | '/' => {
                out.push(Tok::Op(c));
                i += 1;
            }
            '0'..='9' | '.' => {
                let start = i;
                while i < b.len() && (b[i].is_ascii_digit() || b[i] == b'.') {
                    i += 1;
                }
                // Optional exponent (calc allows scientific notation).
                if i < b.len() && (b[i] == b'e' || b[i] == b'E') {
                    let save = i;
                    i += 1;
                    if i < b.len() && (b[i] == b'+' || b[i] == b'-') {
                        i += 1;
                    }
                    if i < b.len() && b[i].is_ascii_digit() {
                        while i < b.len() && b[i].is_ascii_digit() {
                            i += 1;
                        }
                    } else {
                        i = save; // not an exponent after all
                    }
                }
                let num: f32 = input[start..i].parse().ok()?;
                // Unit: '%' or an identifier immediately following the number.
                let unit = if i < b.len() && b[i] == b'%' {
                    i += 1;
                    "%".to_string()
                } else {
                    let ustart = i;
                    while i < b.len() && (b[i].is_ascii_alphabetic() || b[i] == b'_') {
                        i += 1;
                    }
                    input[ustart..i].to_ascii_lowercase()
                };
                out.push(Tok::Num { value: num, unit });
            }
            'a'..='z' | 'A'..='Z' | '_' => {
                let start = i;
                while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_' || b[i] == b'-') {
                    i += 1;
                }
                out.push(Tok::Ident(input[start..i].to_ascii_lowercase()));
            }
            _ => return None,
        }
    }
    Some(out)
}

// ---------------------------------------------------------------------------
// Parser (recursive descent)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
enum Ast {
    Value(MathValue),
    Bin(char, Box<Ast>, Box<Ast>),
    Neg(Box<Ast>),
    Call(String, Vec<Ast>),
}

struct Parser {
    tokens: VecDeque<Tok>,
    pos: usize,
    /// Environment for absolutizing font-relative and viewport units at
    /// token-conversion time.
    env: MathEnv,
}

impl Parser {
    fn peek(&self) -> Option<&Tok> {
        self.tokens.get(self.pos)
    }

    /// The operator at the cursor when it is one of `a`/`b` (copied out so the
    /// borrow of `self` ends before `next()`).
    fn peek_op(&self, a: char, b: char) -> Option<char> {
        match self.peek() {
            Some(Tok::Op(c)) if *c == a || *c == b => Some(*c),
            _ => None,
        }
    }

    fn next(&mut self) -> Option<Tok> {
        let t = self.tokens.get(self.pos).cloned();
        if t.is_some() {
            self.pos += 1;
        }
        t
    }

    fn parse_expr(&mut self) -> Option<Ast> {
        let mut left = self.parse_term()?;
        while let Some(op) = self.peek_op('+', '-') {
            self.next();
            let right = self.parse_term()?;
            left = Ast::Bin(op, Box::new(left), Box::new(right));
        }
        Some(left)
    }

    fn parse_term(&mut self) -> Option<Ast> {
        let mut left = self.parse_unary()?;
        while let Some(op) = self.peek_op('*', '/') {
            self.next();
            let right = self.parse_unary()?;
            left = Ast::Bin(op, Box::new(left), Box::new(right));
        }
        Some(left)
    }

    fn parse_unary(&mut self) -> Option<Ast> {
        if let Some(op) = self.peek_op('+', '-') {
            self.next();
            let inner = self.parse_unary()?;
            return Some(if op == '-' { Ast::Neg(Box::new(inner)) } else { inner });
        }
        self.parse_primary()
    }

    fn parse_primary(&mut self) -> Option<Ast> {
        match self.next()? {
            Tok::Num { value, unit } => Some(Ast::Value(number_to_value(value, &unit, &self.env)?)),
            Tok::LParen => {
                let inner = self.parse_expr()?;
                match self.next()? {
                    Tok::RParen => Some(inner),
                    _ => None,
                }
            }
            Tok::Ident(name) => {
                if !matches!(self.peek(), Some(Tok::LParen)) {
                    // Bare identifier: only the math constants are valid.
                    return if matches!(name.as_str(), "e" | "pi" | "infinity" | "nan") {
                        Some(Ast::Call(name, Vec::new()))
                    } else {
                        None
                    };
                }
                self.next(); // consume '('
                let mut args = Vec::new();
                if !matches!(self.peek(), Some(Tok::RParen)) {
                    loop {
                        args.push(self.parse_expr()?);
                        match self.next()? {
                            Tok::Comma => continue,
                            Tok::RParen => break,
                            _ => return None,
                        }
                    }
                } else {
                    self.next(); // consume ')'
                }
                Some(Ast::Call(name, args))
            }
            _ => None,
        }
    }
}

/// Convert a numeric token + unit into a `MathValue`. Unitless numbers become
/// `Number` (only valid as a `*`/`/` operand); font-relative and viewport
/// units absolutize against the environment, and unsupported units fail.
fn number_to_value(value: f32, unit: &str, env: &MathEnv) -> Option<MathValue> {
    match unit {
        "" => Some(MathValue::Number(value)),
        "%" => Some(MathValue::Percent(value)),
        "px" => Some(MathValue::Px(value)),
        "em" => env.font_size.map(|fs| MathValue::Px(value * fs)),
        "rem" => env.root_font_size.map(|fs| MathValue::Px(value * fs)),
        "vw" => env.viewport.map(|(w, _)| MathValue::Px(value * w / 100.0)),
        "vh" => env.viewport.map(|(_, h)| MathValue::Px(value * h / 100.0)),
        "vmin" => env.viewport.map(|(w, h)| MathValue::Px(value * w.min(h) / 100.0)),
        "vmax" => env.viewport.map(|(w, h)| MathValue::Px(value * w.max(h) / 100.0)),
        _ => unit_to_px_factor(unit).map(|f| MathValue::Px(value * f)),
    }
}

/// px per unit for the absolute units. `None` for units that need the
/// environment (em/rem/vw/…) — those are resolved in `number_to_value`.
fn unit_to_px_factor(unit: &str) -> Option<f32> {
    match unit {
        "in" => Some(96.0),
        "cm" => Some(96.0 / 2.54),
        "mm" => Some(96.0 / 25.4),
        "q" => Some(96.0 / 101.6),
        "pt" => Some(96.0 / 72.0),
        "pc" => Some(16.0),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Evaluation
// ---------------------------------------------------------------------------

fn eval(ast: &Ast, env: &MathEnv) -> Option<MathValue> {
    match ast {
        Ast::Value(v) => Some(*v),
        Ast::Neg(inner) => {
            let v = eval(inner, env)?;
            Some(v.scaled(-1.0))
        }
        Ast::Bin(op, a, b) => {
            let a = eval(a, env)?;
            let b = eval(b, env)?;
            match op {
                '+' => a.add(&b),
                '-' => a.sub(&b),
                '*' => a.mul(&b),
                '/' => a.div(&b),
                _ => None,
            }
        }
        Ast::Call(name, args) => eval_call(name, args, env),
    }
}

fn eval_call(name: &str, args: &[Ast], env: &MathEnv) -> Option<MathValue> {
    match name {
        "calc" => {
            if args.len() != 1 {
                return None;
            }
            eval(&args[0], env)
        }
        "min" | "max" => {
            if args.is_empty() {
                return None;
            }
            let mut best = eval(&args[0], env)?.to_px(env)?;
            for a in &args[1..] {
                let v = eval(a, env)?.to_px(env)?;
                best = if name == "min" { best.min(v) } else { best.max(v) };
            }
            Some(MathValue::Px(best))
        }
        "clamp" => {
            if args.len() != 3 {
                return None;
            }
            let lo = eval(&args[0], env)?.to_px(env)?;
            let val = eval(&args[1], env)?.to_px(env)?;
            let hi = eval(&args[2], env)?.to_px(env)?;
            Some(MathValue::Px(val.max(lo).min(hi)))
        }
        // css-sizing §5.2: fit-content(x) = min(max-content, max(min-content, x))
        "fit-content" => {
            if args.len() != 1 {
                return None;
            }
            let x = eval(&args[0], env)?.to_px(env)?;
            let min_content = env.min_content?;
            let max_content = env.max_content?;
            Some(MathValue::Px(max_content.min(x.max(min_content))))
        }
        // Constants and unsupported functions (var()/env() are substituted by
        // the cascade before this pass runs).
        "e" if args.is_empty() => Some(MathValue::Number(std::f32::consts::E)),
        "pi" if args.is_empty() => Some(MathValue::Number(std::f32::consts::PI)),
        "infinity" if args.is_empty() => Some(MathValue::Number(f32::INFINITY)),
        "nan" if args.is_empty() => Some(MathValue::Number(f32::NAN)),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pct: Option<f32>) -> MathEnv {
        MathEnv { percent_base: pct, ..Default::default() }
    }

    #[test]
    fn calc_percentage_minus_length() {
        let e = env(Some(200.0));
        assert_eq!(eval_to_px("calc(100% - 40px)", &e), Some(160.0));
    }

    #[test]
    fn calc_rem_absolutized() {
        let e = MathEnv { root_font_size: Some(16.0), ..env(Some(200.0)) };
        assert_eq!(eval_to_px("calc(2rem + 8px)", &e), Some(40.0));
    }

    #[test]
    fn calc_em_uses_font_size() {
        let e = MathEnv { font_size: Some(20.0), ..env(Some(200.0)) };
        assert_eq!(eval_to_px("calc(1em + 5px)", &e), Some(25.0));
    }

    #[test]
    fn calc_multiplication_and_division() {
        let e = env(Some(200.0));
        assert_eq!(eval_to_px("calc(8px * 2)", &e), Some(16.0));
        assert_eq!(eval_to_px("calc(-1 * 8px)", &e), Some(-8.0));
        assert_eq!(eval_to_px("calc(16px / 2)", &e), Some(8.0));
    }

    #[test]
    fn min_max_percentage_base() {
        let e = MathEnv { root_font_size: Some(16.0), ..env(Some(200.0)) };
        assert_eq!(eval_to_px("min(20rem, 100%)", &e), Some(200.0));
        assert_eq!(eval_to_px("max(20rem, 100%)", &e), Some(320.0));
    }

    #[test]
    fn clamp_three_args() {
        let e = MathEnv { root_font_size: Some(16.0), ..env(Some(200.0)) };
        // clamp(160px, 100px, 320px) -> 160px
        assert_eq!(eval_to_px("clamp(10rem, 50%, 20rem)", &e), Some(160.0));
    }

    #[test]
    fn nested_functions() {
        let e = env(Some(200.0));
        assert_eq!(eval_to_px("calc(min(50%, 100px) + 10px)", &e), Some(110.0));
    }

    #[test]
    fn viewport_units() {
        let e = MathEnv { viewport: Some((1000.0, 800.0)), ..env(Some(200.0)) };
        assert_eq!(eval_to_px("calc(50vw + 10px)", &e), Some(510.0));
        assert_eq!(eval_to_px("calc(50vh)", &e), Some(400.0));
    }

    #[test]
    fn indefinite_percentage_base_is_none() {
        let e = env(None);
        assert_eq!(eval_to_px("calc(100% - 40px)", &e), None);
        assert_eq!(eval_to_px("min(20rem, 100%)", &e), None);
    }

    #[test]
    fn missing_font_context_is_none() {
        let e = env(Some(200.0));
        assert_eq!(eval_to_px("calc(1em + 5px)", &e), None);
        assert_eq!(eval_to_px("calc(1rem + 5px)", &e), None);
    }

    #[test]
    fn fit_content_uses_intrinsics() {
        let e = MathEnv { min_content: Some(80.0), max_content: Some(300.0), ..env(Some(200.0)) };
        assert_eq!(eval_to_px("fit-content(200px)", &e), Some(200.0));
        assert_eq!(eval_to_px("fit-content(400px)", &e), Some(300.0));
        assert_eq!(eval_to_px("fit-content(10px)", &e), Some(80.0));
    }

    #[test]
    fn invalid_expressions_are_none() {
        let e = env(Some(200.0));
        assert_eq!(eval_to_px("calc(1px + 2)", &e), None); // number + length
        assert_eq!(eval_to_px("calc(1px * 1px)", &e), None); // length * length
        assert_eq!(eval_to_px("calc(1px / 1px)", &e), None);
        assert_eq!(eval_to_px("calc(10px", &e), None); // unbalanced
        assert_eq!(eval_to_px("calc()", &e), None);
        assert_eq!(eval_to_px("calc(10px) junk", &e), None);
        assert_eq!(eval_to_px("var(--x)", &e), None);
        assert_eq!(eval_to_px("calc(10px / 0)", &e), None);
    }

    #[test]
    fn is_math_function_detection() {
        assert!(is_math_function("calc(100% - 40px)"));
        assert!(is_math_function("  MIN(1px, 2px)"));
        assert!(is_math_function("fit-content(200px)"));
        assert!(!is_math_function("50%"));
        assert!(!is_math_function("auto"));
        assert!(!is_math_function("calculation(1px)")); // not a math fn
    }

    #[test]
    fn absolute_units() {
        let e = env(Some(200.0));
        assert_eq!(eval_to_px("calc(1in)", &e), Some(96.0));
        assert_eq!(eval_to_px("calc(1pt + 1pc)", &e), Some(96.0 / 72.0 + 16.0));
    }

    #[test]
    fn unitless_zero_and_negative_percent() {
        let e = env(Some(200.0));
        assert_eq!(eval_to_px("calc(0px)", &e), Some(0.0));
        assert_eq!(eval_to_px("calc(-50% + 100px)", &e), Some(0.0));
    }
}