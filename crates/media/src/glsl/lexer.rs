//! GLSL ES lexer (KYVELIX-W88A).

use super::ast::Ty;

#[derive(Debug, Clone, PartialEq)]
pub enum Tok {
    Ident(String),
    /// Float literal (always f64; int-ness tracked via `IntLit`).
    Float(f64),
    Int(i64),
    /// `300` in `#version 300 es` — lexed as an identifier-ish token so the
    /// preprocessor can pick it up without float coercion.
    VersionNum(i64),
    Punct(&'static str),
    Eof,
}

pub struct Lexer<'a> {
    src: &'a [u8],
    pos: usize,
}

impl<'a> Lexer<'a> {
    pub fn new(src: &'a str) -> Self {
        Lexer {
            src: src.as_bytes(),
            pos: 0,
        }
    }

    fn peek(&self) -> u8 {
        if self.pos < self.src.len() {
            self.src[self.pos]
        } else {
            0
        }
    }
    fn peek2(&self) -> u8 {
        if self.pos + 1 < self.src.len() {
            self.src[self.pos + 1]
        } else {
            0
        }
    }
    fn bump(&mut self) -> u8 {
        let c = self.peek();
        self.pos += 1;
        c
    }

    fn skip_trivia(&mut self) {
        loop {
            let c = self.peek();
            if c == b' ' || c == b'\t' || c == b'\r' || c == b'\n' {
                self.pos += 1;
            } else if c == b'/' && self.peek2() == b'/' {
                while self.pos < self.src.len() && self.peek() != b'\n' {
                    self.pos += 1;
                }
            } else if c == b'/' && self.peek2() == b'*' {
                self.pos += 2;
                while self.pos < self.src.len() && !(self.peek() == b'*' && self.peek2() == b'/') {
                    self.pos += 1;
                }
                if self.pos < self.src.len() {
                    self.pos += 2;
                }
            } else {
                return;
            }
        }
    }

    /// Tokenize the whole source. `Err` on an unterminated construct or an
    /// unknown character.
    pub fn tokenize(mut self) -> Result<Vec<Tok>, String> {
        let mut out = Vec::new();
        loop {
            self.skip_trivia();
            if self.pos >= self.src.len() {
                out.push(Tok::Eof);
                return Ok(out);
            }
            // Preprocessor lines: `#version`, `#extension`, `#define`-less
            // subset — we only care about `#version` and skip the rest.
            if self.peek() == b'#' {
                let line_start = self.pos;
                while self.pos < self.src.len() && self.peek() != b'\n' {
                    self.pos += 1;
                }
                let line = String::from_utf8_lossy(&self.src[line_start..self.pos])
                    .trim()
                    .to_string();
                if let Some(rest) = line.strip_prefix("#version") {
                    let rest = rest.trim();
                    let num: i64 = rest
                        .split_whitespace()
                        .next()
                        .and_then(|s| s.parse().ok())
                        .unwrap_or(100);
                    out.push(Tok::VersionNum(num));
                    continue;
                }
                // `#extension`, `#line`, `#pragma` — consume silently.
                continue;
            }
            let c = self.peek();
            if c.is_ascii_digit() || (c == b'.' && self.peek2().is_ascii_digit()) {
                out.push(self.lex_number()?);
                continue;
            }
            if c == b'_' || c.is_ascii_alphabetic() {
                let start = self.pos;
                while self.pos < self.src.len()
                    && (self.peek() == b'_' || self.peek().is_ascii_alphanumeric())
                {
                    self.pos += 1;
                }
                let word = String::from_utf8_lossy(&self.src[start..self.pos]).into_owned();
                out.push(Tok::Ident(word));
                continue;
            }
            if c == b'"' {
                // Strings do not appear in valid ES shaders; be lenient and
                // skip them (some drivers accept them in extensions).
                self.pos += 1;
                while self.pos < self.src.len() && self.peek() != b'"' {
                    self.pos += 1;
                }
                if self.pos < self.src.len() {
                    self.pos += 1;
                }
                continue;
            }
            out.push(self.lex_punct());
        }
    }

    fn lex_number(&mut self) -> Result<Tok, String> {
        let start = self.pos;
        let mut is_float = false;
        // Hex literal (`0x1Fu`) — ES 3.00 integer literals. `x` is not a
        // hex digit, so the prefix must be consumed explicitly.
        let mut hex = false;
        if self.peek() == b'0'
            && self.pos + 1 < self.src.len()
            && (self.src[self.pos + 1] == b'x' || self.src[self.pos + 1] == b'X')
        {
            hex = true;
            self.pos += 2;
            while self.pos < self.src.len() && self.peek().is_ascii_hexdigit() {
                self.pos += 1;
            }
        } else {
            while self.pos < self.src.len() && self.peek().is_ascii_hexdigit() {
                self.pos += 1;
            }
        }
        if !hex {
            if self.peek() == b'.' {
                is_float = true;
                self.pos += 1;
                while self.pos < self.src.len() && self.peek().is_ascii_digit() {
                    self.pos += 1;
                }
            }
            // Exponent.
            if self.peek() == b'e' || self.peek() == b'E' {
                let save = self.pos;
                self.pos += 1;
                if self.peek() == b'+' || self.peek() == b'-' {
                    self.pos += 1;
                }
                if self.peek().is_ascii_digit() {
                    is_float = true;
                    while self.pos < self.src.len() && self.peek().is_ascii_digit() {
                        self.pos += 1;
                    }
                } else {
                    self.pos = save;
                }
            }
            // Float suffix `f`/`F`.
            if self.peek() == b'f' || self.peek() == b'F' {
                is_float = true;
                self.pos += 1;
            }
        }
        // Unsigned suffix `u`/`U` (ES 3.00).
        let mut is_uint = false;
        if self.peek() == b'u' || self.peek() == b'U' {
            is_uint = true;
            self.pos += 1;
        }
        let text = String::from_utf8_lossy(&self.src[start..self.pos]).into_owned();
        if is_float {
            let v: f64 = text
                .trim_end_matches(['f', 'F'])
                .parse()
                .map_err(|_| format!("glsl: bad float literal `{text}`"))?;
            Ok(Tok::Float(v))
        } else if is_uint {
            let t = text.trim_end_matches(['u', 'U']);
            let v: i64 = if let Some(hex) = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
                i64::from_str_radix(hex, 16).unwrap_or(0)
            } else {
                t.parse().unwrap_or(0)
            };
            Ok(Tok::Int(v))
        } else {
            let t = text.as_str();
            let v: i64 = if let Some(hex) = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
                i64::from_str_radix(hex, 16).unwrap_or(0)
            } else {
                t.parse()
                    .map_err(|_| format!("glsl: bad int literal `{text}`"))?
            };
            Ok(Tok::Int(v))
        }
    }

    fn lex_punct(&mut self) -> Tok {
        // Longest-match over the operator set.
        const OPS: &[&str] = &[
            "<<=", ">>=", "++", "--", "<<", ">>", "<=", ">=", "==", "!=", "&&", "||", "^^", "+=",
            "-=", "*=", "/=", "%=", "&=", "|=", "^=", "->",
        ];
        for op in OPS {
            let b = op.as_bytes();
            if self.pos + b.len() <= self.src.len() && &self.src[self.pos..self.pos + b.len()] == b
            {
                self.pos += b.len();
                return Tok::Punct(op);
            }
        }
        let c = self.bump();
        let s: &'static str = match c {
            b'+' => "+",
            b'-' => "-",
            b'*' => "*",
            b'/' => "/",
            b'%' => "%",
            // Member access (`v.x`, `v.xy`). Without this arm the catch-all
            // below turns every `.` into `?`, which the parser reads as the
            // ternary operator.
            b'.' => ".",
            b'=' => "=",
            b'<' => "<",
            b'>' => ">",
            b'!' => "!",
            b'~' => "~",
            b'&' => "&",
            b'|' => "|",
            b'^' => "^",
            b'?' => "?",
            b':' => ":",
            b';' => ";",
            b',' => ",",
            b'(' => "(",
            b')' => ")",
            b'{' => "{",
            b'}' => "}",
            b'[' => "[",
            b']' => "]",
            _ => return Tok::Punct("?"),
        };
        Tok::Punct(s)
    }
}

/// Map a type keyword to its `Ty`. Returns `None` for non-type identifiers.
pub fn type_from_name(name: &str) -> Option<Ty> {
    Some(match name {
        "void" => Ty::Void,
        "bool" => Ty::Bool,
        "int" => Ty::Int,
        "float" => Ty::Float,
        "vec2" => Ty::Vec2,
        "vec3" => Ty::Vec3,
        "vec4" => Ty::Vec4,
        "ivec2" => Ty::IVec2,
        "ivec3" => Ty::IVec3,
        "ivec4" => Ty::IVec4,
        "uint" => Ty::Uint,
        "uvec2" => Ty::UVec2,
        "uvec3" => Ty::UVec3,
        "uvec4" => Ty::UVec4,
        "bvec2" => Ty::BVec2,
        "bvec3" => Ty::BVec3,
        "bvec4" => Ty::BVec4,
        "mat2" => Ty::Mat2,
        "mat3" => Ty::Mat3,
        "mat4" => Ty::Mat4,
        "sampler2D" => Ty::Sampler2D,
        "samplerCube" => Ty::SamplerCube,
        "isampler2D" => Ty::ISampler2D,
        "usampler2D" => Ty::USampler2D,
        _ => return None,
    })
}
