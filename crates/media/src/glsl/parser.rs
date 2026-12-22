//! GLSL ES recursive-descent parser (KYVELIX-W88A).

use super::ast::*;
use super::lexer::{type_from_name, Tok};

pub struct Parser {
    toks: Vec<Tok>,
    pos: usize,
    is_es3: bool,
    /// Stage the source is compiled for (`None` = stage-agnostic parse).
    stage: Option<Stage>,
    /// Set while the declarator being parsed is an ES 3.00 fragment-stage
    /// `out`, so the shader records its output variable name.
    frag_out: bool,
    /// `layout(location = N)` seen for the declarator being parsed.
    pending_loc: Option<i32>,
}

type PResult<T> = Result<T, String>;

impl Parser {
    pub fn new(src: &str) -> PResult<Self> {
        Self::new_for_stage(src, None)
    }

    /// Parse knowing the stage, so ES 3.00 `in` resolves to an attribute in
    /// the vertex stage and a varying in the fragment stage.
    pub fn new_for_stage(src: &str, stage: Option<Stage>) -> PResult<Self> {
        let toks = super::lexer::Lexer::new(src).tokenize()?;
        let is_es3 = toks
            .iter()
            .any(|t| matches!(t, Tok::VersionNum(n) if *n >= 300));
        Ok(Parser {
            toks,
            pos: 0,
            is_es3,
            stage,
            frag_out: false,
            pending_loc: None,
        })
    }

    fn tok(&self) -> &Tok {
        self.toks.get(self.pos).unwrap_or(&Tok::Eof)
    }
    fn at(&self, t: &Tok) -> bool {
        self.tok() == t
    }
    fn eat(&mut self, t: &Tok) -> bool {
        if self.at(t) {
            self.pos += 1;
            true
        } else {
            false
        }
    }
    fn expect(&mut self, t: &Tok) -> PResult<()> {
        if self.eat(t) {
            Ok(())
        } else {
            Err(format!("glsl: expected `{t:?}`, found `{:?}`", self.tok()))
        }
    }
    fn ident(&mut self) -> PResult<String> {
        match self.tok().clone() {
            Tok::Ident(s) => {
                self.pos += 1;
                Ok(s)
            }
            other => Err(format!("glsl: expected identifier, found `{other:?}`")),
        }
    }

    pub fn parse_shader(mut self) -> PResult<Shader> {
        let mut sh = Shader {
            is_es3: self.is_es3,
            ..Default::default()
        };
        while !self.at(&Tok::Eof) {
            if self.at(&Tok::Punct(";")) {
                self.pos += 1;
                continue;
            }
            // `#version 300 es` — the lexer keeps only the version number.
            if matches!(self.tok(), Tok::VersionNum(_)) {
                self.pos += 1;
                continue;
            }
            self.parse_external(&mut sh)?;
        }
        Ok(sh)
    }

    fn parse_external(&mut self, sh: &mut Shader) -> PResult<()> {
        // Optional qualifiers / precision statements.
        let mut qual = Qual::None;
        self.pending_loc = None;
        loop {
            if let Tok::Ident(w) = self.tok().clone() {
                match w.as_str() {
                    "precision" => {
                        // Skip to the terminating `;`.
                        while !self.at(&Tok::Punct(";")) && !self.at(&Tok::Eof) {
                            self.pos += 1;
                        }
                        self.expect(&Tok::Punct(";"))?;
                        sh.globals.push(Stmt::Precision);
                        return Ok(());
                    }
                    // Qualifier no-op (`invariant varying vec3 v;`).
                    "invariant" => {
                        self.pos += 1;
                        continue;
                    }
                    // `layout(location = 0) in vec3 aPos;` — consume the
                    // balanced parens, then keep reading qualifiers. (The old
                    // code skipped to `;`, which ate the whole declaration.)
                    // A `location = N` qualifier is recorded so the linker
                    // can honour explicit attribute bindings.
                    "layout" => {
                        self.pos += 1;
                        if self.eat(&Tok::Punct("(")) {
                            let mut depth = 1usize;
                            let mut quals: Vec<Tok> = Vec::new();
                            while depth > 0 && !self.at(&Tok::Eof) {
                                if self.at(&Tok::Punct("(")) {
                                    depth += 1;
                                } else if self.at(&Tok::Punct(")")) {
                                    depth -= 1;
                                    if depth == 0 {
                                        self.pos += 1;
                                        break;
                                    }
                                }
                                quals.push(self.tok().clone());
                                self.pos += 1;
                            }
                            // `location = N` (also accept `location=N`).
                            for w in quals.windows(3) {
                                if let (Tok::Ident(k), Tok::Punct("="), Tok::Int(n)) =
                                    (&w[0], &w[1], &w[2])
                                {
                                    if k == "location" {
                                        self.pending_loc = Some(*n as i32);
                                    }
                                }
                            }
                        }
                        continue;
                    }
                    "attribute" if !self.is_es3 => qual = Qual::Attribute,
                    "uniform" => qual = Qual::Uniform,
                    "varying" => qual = Qual::Varying,
                    "const" => qual = Qual::Const,
                    // ES 3.00: `in` is an attribute in the vertex stage and a
                    // varying in the fragment stage.
                    "in" if self.is_es3 => {
                        qual = if self.stage == Some(Stage::Vertex) {
                            Qual::Attribute
                        } else {
                            Qual::Varying
                        }
                    }
                    // ES 3.00 fragment output (`out vec4 fragColor;`) — the
                    // rasterizer reads it back when `gl_FragColor` is absent.
                    "out" if self.is_es3 => {
                        qual = Qual::Varying;
                        self.frag_out = true;
                    }
                    "highp" | "mediump" | "lowp" => {}
                    // ES 3.00 interpolation qualifiers (`flat in vec3 v;`).
                    "flat" | "smooth" | "centroid" | "noperspective" => {}
                    _ => break,
                }
                self.pos += 1;
                continue;
            }
            break;
        }
        // Type name.
        let ty_name = self.ident()?;
        let ty =
            type_from_name(&ty_name).ok_or_else(|| format!("glsl: unknown type `{ty_name}`"))?;
        let name = self.ident()?;
        if self.at(&Tok::Punct("(")) {
            // Function definition.
            self.pos -= 0; // (already consumed name)
            let params = self.parse_params()?;
            self.expect(&Tok::Punct("{"))?;
            let body = self.parse_block_body()?;
            sh.functions.push(FunctionDef {
                ret: ty,
                name,
                params,
                body,
            });
            return Ok(());
        }
        if self.at(&Tok::Punct("=")) {
            // Global initializer.
            self.pos += 1;
            let e = self.parse_expr()?;
            self.expect(&Tok::Punct(";"))?;
            sh.globals
                .push(Stmt::Decl(qual, ty, vec![(name.clone(), Some(e))]));
            self.note_attrib_loc(sh, qual, std::slice::from_ref(&name));
            self.note_frag_out(sh, &name);
            return Ok(());
        }
        // One or more declarators.
        let mut decls = vec![(name.clone(), None)];
        while self.eat(&Tok::Punct(",")) {
            let n = self.ident()?;
            let init = if self.eat(&Tok::Punct("=")) {
                Some(self.parse_expr()?)
            } else {
                None
            };
            decls.push((n, init));
        }
        self.expect(&Tok::Punct(";"))?;
        sh.globals.push(Stmt::Decl(qual, ty, decls.clone()));
        let names: Vec<String> = decls.iter().map(|(n, _)| n.clone()).collect();
        self.note_attrib_loc(sh, qual, &names);
        self.note_frag_out(sh, &name);
        Ok(())
    }

    /// Record an explicit `layout(location = N)` binding for attribute
    /// declarators (consumed once per declaration).
    fn note_attrib_loc(&mut self, sh: &mut Shader, qual: Qual, names: &[String]) {
        if qual == Qual::Attribute {
            if let Some(loc) = self.pending_loc.take() {
                for n in names {
                    sh.attrib_locations.insert(n.clone(), loc);
                }
            }
        }
        self.pending_loc = None;
    }

    /// Record the ES 3.00 fragment output variable (first declarator of an
    /// `out` declaration in the fragment stage).
    fn note_frag_out(&mut self, sh: &mut Shader, name: &str) {
        if self.frag_out && self.stage == Some(Stage::Fragment) && sh.frag_out.is_none() {
            sh.frag_out = Some(name.to_string());
        }
        self.frag_out = false;
    }

    fn parse_params(&mut self) -> PResult<Vec<Param>> {
        self.expect(&Tok::Punct("("))?;
        let mut out = Vec::new();
        if self.eat(&Tok::Punct(")")) {
            return Ok(out);
        }
        loop {
            // Skip parameter qualifiers (`in`, `out`, `inout`, `const`,
            // precision qualifiers).
            loop {
                if let Tok::Ident(w) = self.tok().clone() {
                    if matches!(
                        w.as_str(),
                        "in" | "out" | "inout" | "const" | "highp" | "mediump" | "lowp"
                    ) {
                        self.pos += 1;
                        continue;
                    }
                }
                break;
            }
            let ty_name = self.ident()?;
            let ty = type_from_name(&ty_name)
                .ok_or_else(|| format!("glsl: unknown param type `{ty_name}`"))?;
            let name = self.ident()?;
            // Array parameter: `float x[2]`.
            if self.eat(&Tok::Punct("[")) {
                self.expect(&Tok::Punct("]"))?;
            }
            out.push(Param { name, ty });
            if self.eat(&Tok::Punct(",")) {
                continue;
            }
            break;
        }
        self.expect(&Tok::Punct(")"))?;
        Ok(out)
    }

    fn parse_block_body(&mut self) -> PResult<Vec<Stmt>> {
        let mut out = Vec::new();
        while !self.at(&Tok::Punct("}")) && !self.at(&Tok::Eof) {
            out.push(self.parse_stmt()?);
        }
        self.expect(&Tok::Punct("}"))?;
        Ok(out)
    }

    fn parse_stmt(&mut self) -> PResult<Stmt> {
        if self.eat(&Tok::Punct("{")) {
            return Ok(Stmt::Block(self.parse_block_body()?));
        }
        if self.eat(&Tok::Punct(";")) {
            return Ok(Stmt::Nop);
        }
        if let Tok::Ident(w) = self.tok().clone() {
            match w.as_str() {
                "if" => return self.parse_if(),
                "for" => return self.parse_for(),
                "while" => return self.parse_while(),
                "do" => return self.parse_do(),
                "precision" | "invariant" => {
                    while !self.at(&Tok::Punct(";")) && !self.at(&Tok::Eof) {
                        self.pos += 1;
                    }
                    self.expect(&Tok::Punct(";"))?;
                    return Ok(Stmt::Precision);
                }
                _ => {}
            }
            // `const` local declaration.
            if w == "const" {
                self.pos += 1;
                if let Tok::Ident(t) = self.tok().clone() {
                    if let Some(ty) = type_from_name(&t) {
                        self.pos += 1;
                        let mut decls = Vec::new();
                        loop {
                            let name = self.ident()?;
                            let init = if self.eat(&Tok::Punct("=")) {
                                Some(self.parse_expr()?)
                            } else {
                                None
                            };
                            decls.push((name, init));
                            if self.eat(&Tok::Punct(",")) {
                                continue;
                            }
                            break;
                        }
                        self.expect(&Tok::Punct(";"))?;
                        return Ok(Stmt::Decl(Qual::Const, ty, decls));
                    }
                }
                return Err("glsl: expected a type after `const`".to_string());
            }
            if type_from_name(&w).is_some() {
                // Declaration.
                self.pos += 1;
                let ty = type_from_name(&w).unwrap();
                let mut decls = Vec::new();
                loop {
                    let name = self.ident()?;
                    let init = if self.eat(&Tok::Punct("=")) {
                        Some(self.parse_expr()?)
                    } else {
                        None
                    };
                    decls.push((name, init));
                    if self.eat(&Tok::Punct(",")) {
                        continue;
                    }
                    break;
                }
                self.expect(&Tok::Punct(";"))?;
                return Ok(Stmt::Decl(Qual::None, ty, decls));
            }
            match w.as_str() {
                "return" => {
                    self.pos += 1;
                    if self.eat(&Tok::Punct(";")) {
                        return Ok(Stmt::Return(None));
                    }
                    let e = self.parse_expr()?;
                    self.expect(&Tok::Punct(";"))?;
                    return Ok(Stmt::Return(Some(e)));
                }
                "break" => {
                    self.pos += 1;
                    self.expect(&Tok::Punct(";"))?;
                    return Ok(Stmt::Break);
                }
                "continue" => {
                    self.pos += 1;
                    self.expect(&Tok::Punct(";"))?;
                    return Ok(Stmt::Continue);
                }
                "discard" => {
                    self.pos += 1;
                    self.expect(&Tok::Punct(";"))?;
                    return Ok(Stmt::Discard);
                }
                _ => {}
            }
        }
        let e = self.parse_expr()?;
        self.expect(&Tok::Punct(";"))?;
        Ok(Stmt::Expr(e))
    }

    fn parse_if(&mut self) -> PResult<Stmt> {
        self.pos += 1; // `if`
        self.expect(&Tok::Punct("("))?;
        let cond = self.parse_expr()?;
        self.expect(&Tok::Punct(")"))?;
        let then = Box::new(self.parse_stmt()?);
        let els = if let Tok::Ident(w) = self.tok().clone() {
            if w == "else" {
                self.pos += 1;
                Some(Box::new(self.parse_stmt()?))
            } else {
                None
            }
        } else {
            None
        };
        Ok(Stmt::If(cond, then, els))
    }

    fn parse_for(&mut self) -> PResult<Stmt> {
        self.pos += 1; // `for`
        self.expect(&Tok::Punct("("))?;
        // Init: declaration or expression (possibly empty).
        let init: Option<Box<Stmt>> = if self.at(&Tok::Punct(";")) {
            self.pos += 1;
            None
        } else if let Tok::Ident(w) = self.tok().clone() {
            if type_from_name(&w).is_some() {
                self.pos += 1;
                let ty = type_from_name(&w).unwrap();
                let name = self.ident()?;
                let e = if self.eat(&Tok::Punct("=")) {
                    Some(self.parse_expr()?)
                } else {
                    None
                };
                self.expect(&Tok::Punct(";"))?;
                Some(Box::new(Stmt::Decl(Qual::None, ty, vec![(name, e)])))
            } else {
                let e = self.parse_expr()?;
                self.expect(&Tok::Punct(";"))?;
                Some(Box::new(Stmt::Expr(e)))
            }
        } else {
            let e = self.parse_expr()?;
            self.expect(&Tok::Punct(";"))?;
            Some(Box::new(Stmt::Expr(e)))
        };
        let cond = if self.at(&Tok::Punct(";")) {
            None
        } else {
            Some(self.parse_expr()?)
        };
        self.expect(&Tok::Punct(";"))?;
        let step = if self.at(&Tok::Punct(")")) {
            None
        } else {
            Some(self.parse_expr()?)
        };
        self.expect(&Tok::Punct(")"))?;
        let body = Box::new(self.parse_stmt()?);
        Ok(Stmt::For(init, cond, step, body))
    }

    fn parse_while(&mut self) -> PResult<Stmt> {
        self.pos += 1; // `while`
        self.expect(&Tok::Punct("("))?;
        let cond = self.parse_expr()?;
        self.expect(&Tok::Punct(")"))?;
        let body = Box::new(self.parse_stmt()?);
        Ok(Stmt::While(cond, body))
    }

    fn parse_do(&mut self) -> PResult<Stmt> {
        self.pos += 1; // `do`
        let body = Box::new(self.parse_stmt()?);
        match self.tok().clone() {
            Tok::Ident(w) if w == "while" => self.pos += 1,
            other => return Err(format!("glsl: expected `while`, found `{other:?}`")),
        }
        self.expect(&Tok::Punct("("))?;
        let cond = self.parse_expr()?;
        self.expect(&Tok::Punct(")"))?;
        self.expect(&Tok::Punct(";"))?;
        Ok(Stmt::DoWhile(body, cond))
    }

    // ---- expressions (precedence climbing) ----

    pub fn parse_expr(&mut self) -> PResult<Expr> {
        self.parse_assign()
    }

    fn parse_assign(&mut self) -> PResult<Expr> {
        let lhs = self.parse_ternary()?;
        let op = match self.tok() {
            Tok::Punct("=") => None,
            Tok::Punct("+=") => Some(BinOp::Add),
            Tok::Punct("-=") => Some(BinOp::Sub),
            Tok::Punct("*=") => Some(BinOp::Mul),
            Tok::Punct("/=") => Some(BinOp::Div),
            Tok::Punct("%=") => Some(BinOp::Mod),
            Tok::Punct("&=") => Some(BinOp::BitAnd),
            Tok::Punct("|=") => Some(BinOp::BitOr),
            Tok::Punct("^=") => Some(BinOp::Xor),
            Tok::Punct("<<=") => Some(BinOp::Shl),
            Tok::Punct(">>=") => Some(BinOp::Shr),
            _ => return Ok(lhs),
        };
        self.pos += 1;
        let rhs = self.parse_assign()?;
        let lhs = Box::new(lhs);
        let rhs = Box::new(rhs);
        Ok(match op {
            None => Expr::Assign(lhs, rhs),
            Some(o) => Expr::AssignOp(o, lhs, rhs),
        })
    }

    fn parse_ternary(&mut self) -> PResult<Expr> {
        let cond = self.parse_bin(0)?;
        if self.eat(&Tok::Punct("?")) {
            let a = self.parse_assign()?;
            self.expect(&Tok::Punct(":"))?;
            let b = self.parse_assign()?;
            return Ok(Expr::Ternary(Box::new(cond), Box::new(a), Box::new(b)));
        }
        Ok(cond)
    }

    /// Binary precedence table (higher binds tighter).
    fn prec(op: &BinOp) -> u8 {
        match op {
            BinOp::Or => 1,
            BinOp::Xor => 2,
            BinOp::And => 3,
            BinOp::Shl | BinOp::Shr => 4,
            BinOp::Lt | BinOp::Gt | BinOp::Le | BinOp::Ge => 5,
            BinOp::Eq | BinOp::Ne => 6,
            BinOp::BitAnd => 7,
            BinOp::BitOr => 8,
            BinOp::Add | BinOp::Sub => 9,
            BinOp::Mul | BinOp::Div | BinOp::Mod => 10,
        }
    }

    fn parse_bin(&mut self, min_prec: u8) -> PResult<Expr> {
        let mut lhs = self.parse_unary()?;
        loop {
            let op = match self.tok() {
                Tok::Punct("||") => BinOp::Or,
                Tok::Punct("^^") => BinOp::Xor,
                Tok::Punct("&&") => BinOp::And,
                Tok::Punct("|") => BinOp::BitOr,
                Tok::Punct("^") => BinOp::Xor,
                Tok::Punct("&") => BinOp::BitAnd,
                Tok::Punct("==") => BinOp::Eq,
                Tok::Punct("!=") => BinOp::Ne,
                Tok::Punct("<") => BinOp::Lt,
                Tok::Punct(">") => BinOp::Gt,
                Tok::Punct("<=") => BinOp::Le,
                Tok::Punct(">=") => BinOp::Ge,
                Tok::Punct("<<") => BinOp::Shl,
                Tok::Punct(">>") => BinOp::Shr,
                Tok::Punct("+") => BinOp::Add,
                Tok::Punct("-") => BinOp::Sub,
                Tok::Punct("*") => BinOp::Mul,
                Tok::Punct("/") => BinOp::Div,
                Tok::Punct("%") => BinOp::Mod,
                _ => break,
            };
            let p = Self::prec(&op);
            if p < min_prec {
                break;
            }
            self.pos += 1;
            let rhs = self.parse_bin(p + 1)?;
            lhs = Expr::Binary(op, Box::new(lhs), Box::new(rhs));
        }
        Ok(lhs)
    }

    fn parse_unary(&mut self) -> PResult<Expr> {
        let op = match self.tok() {
            Tok::Punct("-") => Some(UnOp::Neg),
            Tok::Punct("!") => Some(UnOp::Not),
            Tok::Punct("~") => Some(UnOp::BitNot),
            Tok::Punct("++") => Some(UnOp::PreInc),
            Tok::Punct("--") => Some(UnOp::PreDec),
            _ => None,
        };
        if let Some(o) = op {
            self.pos += 1;
            let e = self.parse_unary()?;
            return Ok(Expr::Unary(o, Box::new(e)));
        }
        self.parse_postfix()
    }

    fn parse_postfix(&mut self) -> PResult<Expr> {
        let mut e = self.parse_primary()?;
        loop {
            if self.eat(&Tok::Punct(".")) {
                let field = self.ident()?;
                e = Expr::Member(Box::new(e), field);
            } else if self.eat(&Tok::Punct("[")) {
                let idx = self.parse_expr()?;
                self.expect(&Tok::Punct("]"))?;
                e = Expr::Index(Box::new(e), Box::new(idx));
            } else if self.at(&Tok::Punct("++")) {
                self.pos += 1;
                e = Expr::Unary(UnOp::PostInc, Box::new(e));
            } else if self.at(&Tok::Punct("--")) {
                self.pos += 1;
                e = Expr::Unary(UnOp::PostDec, Box::new(e));
            } else {
                break;
            }
        }
        Ok(e)
    }

    fn parse_primary(&mut self) -> PResult<Expr> {
        match self.tok().clone() {
            Tok::Int(v) => {
                self.pos += 1;
                Ok(Expr::IntLit(v))
            }
            Tok::Float(v) => {
                self.pos += 1;
                Ok(Expr::FloatLit(v))
            }
            Tok::Punct("(") => {
                self.pos += 1;
                let e = self.parse_expr()?;
                self.expect(&Tok::Punct(")"))?;
                Ok(e)
            }
            Tok::Ident(name) => {
                self.pos += 1;
                // `true`/`false` are identifiers in GLSL, not keywords.
                match name.as_str() {
                    "true" => return Ok(Expr::BoolLit(true)),
                    "false" => return Ok(Expr::BoolLit(false)),
                    _ => {}
                }
                if self.at(&Tok::Punct("(")) {
                    self.pos += 1;
                    let mut args = Vec::new();
                    if !self.at(&Tok::Punct(")")) {
                        loop {
                            args.push(self.parse_assign()?);
                            if self.eat(&Tok::Punct(",")) {
                                continue;
                            }
                            break;
                        }
                    }
                    self.expect(&Tok::Punct(")"))?;
                    return Ok(Expr::Call(name, args));
                }
                Ok(Expr::Ident(name))
            }
            other => Err(format!("glsl: unexpected token `{other:?}`")),
        }
    }
}
