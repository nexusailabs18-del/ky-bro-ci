//! GLSL ES tree-walking interpreter (KYVELIX-W88A).
//!
//! Executes one shader invocation (one vertex or one fragment). The caller
//! seeds `globals` with uniform + varying + attribute values, runs
//! [`Interp::run_main`], then reads back the stage outputs
//! (`gl_Position` / `gl_FragColor` / ES 3.00 `out` varyings).

use std::collections::HashMap;

use super::ast::*;
use super::builtins;
use super::value::Val;

pub use super::ast::Stage;

/// Flow-control signal from a statement.
enum Flow {
    Normal,
    Return,
    Break,
    Continue,
    Discard,
}

pub struct Interp<'a> {
    pub shader: &'a Shader,
    pub stage: Stage,
    /// Uniforms, varyings (in/out), consts, and global vars.
    pub globals: HashMap<String, Val>,
    /// Vertex attributes (`attribute` / ES3 `in`).
    pub attributes: HashMap<String, Val>,
    /// Bound textures for `texture2D` lookups (index 0 == TEXTURE0).
    pub textures: &'a [crate::gl::texture::Texture],
    /// Fragment coordinate of the current invocation (for dFdx/dFdy).
    pub frag_coord: (f64, f64),
    /// Window-space depth + 1/w of the current fragment invocation. Seeded
    /// by the rasterizer; `sync_frag_builtins` folds them into
    /// `gl_FragCoord` so derivative evaluation sees them move.
    pub frag_z: f64,
    pub frag_w: f64,
    /// Set by `discard`.
    pub discarded: bool,
    /// Step budget — guards against runaway loops in malformed shaders.
    pub steps: u64,
    /// Lexical scope stack for locals (innermost last).
    scopes: Vec<HashMap<String, Val>>,
}

/// Hard cap on interpreter steps per invocation. A real triangle shader
/// runs a few hundred; the cap only trips on pathological input.
pub const MAX_STEPS: u64 = 2_000_000;

impl<'a> Interp<'a> {
    pub fn new(
        shader: &'a Shader,
        stage: Stage,
        globals: HashMap<String, Val>,
        attributes: HashMap<String, Val>,
        textures: &'a [crate::gl::texture::Texture],
    ) -> Self {
        Interp {
            shader,
            stage,
            globals,
            attributes,
            textures,
            frag_coord: (0.0, 0.0),
            frag_z: 0.0,
            frag_w: 1.0,
            discarded: false,
            steps: 0,
            scopes: Vec::new(),
        }
    }

    /// Re-seed the fragment-stage builtins (`gl_FragCoord`) from
    /// `frag_coord` / `frag_z` / `frag_w`. The rasterizer calls it before
    /// each invocation; the derivative helper calls it after perturbing the
    /// coordinate so `dFdx(gl_FragCoord.x)` sees a real difference.
    pub fn sync_frag_builtins(&mut self) {
        let (x, y) = self.frag_coord;
        self.globals.insert(
            "gl_FragCoord".to_string(),
            Val::Vec(vec![x, y, self.frag_z, self.frag_w]),
        );
    }

    /// Run the shader's `main()`. Returns `Err` on a runtime error.
    pub fn run_main(&mut self) -> Result<(), String> {
        let main = self
            .shader
            .functions
            .iter()
            .find(|f| f.name == "main")
            .ok_or_else(|| "glsl: no main()".to_string())?;
        self.push_scope();
        let r = self.exec_block(&main.body);
        self.pop_scope();
        r.map(|_| ())
    }

    fn tick(&mut self) -> Result<(), String> {
        self.steps += 1;
        if self.steps > MAX_STEPS {
            return Err("glsl: step budget exceeded".to_string());
        }
        Ok(())
    }

    fn exec_block(&mut self, stmts: &[Stmt]) -> Result<Flow, String> {
        for s in stmts {
            match self.exec_stmt(s)? {
                Flow::Normal => {}
                other => return Ok(other),
            }
        }
        Ok(Flow::Normal)
    }

    fn exec_stmt(&mut self, s: &Stmt) -> Result<Flow, String> {
        self.tick()?;
        match s {
            Stmt::Precision | Stmt::Nop => Ok(Flow::Normal),
            Stmt::Decl(_, ty, decls) => {
                for (name, init) in decls {
                    let v = match init {
                        Some(e) => self.eval(e)?.coerce_to(*ty),
                        None => Val::zero(*ty),
                    };
                    self.set_local(name.clone(), v);
                }
                Ok(Flow::Normal)
            }
            Stmt::Expr(e) => {
                self.eval(e)?;
                Ok(Flow::Normal)
            }
            Stmt::Block(b) => self.exec_block(b),
            Stmt::If(c, t, e) => {
                if self.eval(c)?.as_bool() {
                    self.exec_stmt(t)
                } else if let Some(e) = e {
                    self.exec_stmt(e)
                } else {
                    Ok(Flow::Normal)
                }
            }
            Stmt::For(init, cond, step, body) => {
                if let Some(i) = init {
                    self.exec_stmt(i)?;
                }
                let mut guard: u64 = 0;
                loop {
                    if let Some(c) = cond {
                        if !self.eval(c)?.as_bool() {
                            break;
                        }
                    }
                    match self.exec_stmt(body)? {
                        Flow::Normal => {}
                        Flow::Break => break,
                        Flow::Return | Flow::Discard => return Ok(Flow::Return),
                        Flow::Continue => {}
                    }
                    if let Some(s) = step {
                        self.eval(s)?;
                    }
                    guard += 1;
                    if guard > 1_000_000 {
                        return Err("glsl: loop iteration cap".to_string());
                    }
                }
                Ok(Flow::Normal)
            }
            Stmt::While(c, body) => {
                let mut guard: u64 = 0;
                while self.eval(c)?.as_bool() {
                    match self.exec_stmt(body)? {
                        Flow::Normal => {}
                        Flow::Break => break,
                        Flow::Return | Flow::Discard => return Ok(Flow::Return),
                        Flow::Continue => {}
                    }
                    guard += 1;
                    if guard > 1_000_000 {
                        return Err("glsl: loop iteration cap".to_string());
                    }
                }
                Ok(Flow::Normal)
            }
            Stmt::DoWhile(body, c) => {
                let mut guard: u64 = 0;
                loop {
                    match self.exec_stmt(body)? {
                        Flow::Normal => {}
                        Flow::Break => break,
                        Flow::Return | Flow::Discard => return Ok(Flow::Return),
                        Flow::Continue => {}
                    }
                    if !self.eval(c)?.as_bool() {
                        break;
                    }
                    guard += 1;
                    if guard > 1_000_000 {
                        return Err("glsl: loop iteration cap".to_string());
                    }
                }
                Ok(Flow::Normal)
            }
            Stmt::Return(e) => {
                if let Some(e) = e {
                    let v = self.eval(e)?;
                    self.set_local("$ret".to_string(), v);
                }
                Ok(Flow::Return)
            }
            Stmt::Break => Ok(Flow::Break),
            Stmt::Continue => Ok(Flow::Continue),
            Stmt::Discard => {
                self.discarded = true;
                Ok(Flow::Discard)
            }
        }
    }

    // ---- variable scopes ----

    /// Enter a new lexical scope (function body / block).
    pub fn push_scope(&mut self) {
        self.scopes.push(HashMap::new());
    }

    pub fn pop_scope(&mut self) {
        self.scopes.pop();
    }

    fn set_local(&mut self, name: String, v: Val) {
        if let Some(top) = self.scopes.last_mut() {
            top.insert(name, v);
        } else {
            self.globals.insert(name, v);
        }
    }

    /// Assign to an existing variable in the innermost scope that has it.
    fn assign_existing(&mut self, name: &str, v: Val) -> bool {
        for scope in self.scopes.iter_mut().rev() {
            if let Some(slot) = scope.get_mut(name) {
                *slot = v;
                return true;
            }
        }
        if let Some(slot) = self.globals.get_mut(name) {
            *slot = v;
            return true;
        }
        false
    }

    fn lookup(&self, name: &str) -> Option<Val> {
        for scope in self.scopes.iter().rev() {
            if let Some(v) = scope.get(name) {
                return Some(v.clone());
            }
        }
        if let Some(v) = self.globals.get(name) {
            return Some(v.clone());
        }
        // Vertex attributes are read-only bindings, not globals — a bare
        // `aPos` in the vertex stage must resolve here.
        if let Some(v) = self.attributes.get(name) {
            return Some(v.clone());
        }
        None
    }

    // ---- expression evaluation ----

    pub fn eval(&mut self, e: &Expr) -> Result<Val, String> {
        self.tick()?;
        match e {
            Expr::FloatLit(f) => Ok(Val::Float(*f)),
            Expr::IntLit(i) => Ok(Val::Int(*i)),
            Expr::BoolLit(b) => Ok(Val::Bool(*b)),
            Expr::Ident(name) => self
                .lookup(name)
                .ok_or_else(|| format!("glsl: undeclared identifier `{name}`")),
            Expr::Member(base, field) => {
                let v = self.eval(base)?;
                self.swizzle(&v, field)
            }
            Expr::Index(base, idx) => {
                let bv = self.eval(base)?;
                let iv = self.eval(idx)?;
                let i = iv.as_i64();
                if i < 0 {
                    return Err("glsl: negative index".to_string());
                }
                let i = i as usize;
                match &bv {
                    Val::Vec(v) => v
                        .get(i)
                        .map(|x| Val::Float(*x))
                        .ok_or_else(|| "glsl: index out of range".to_string()),
                    Val::IVec(v) => v
                        .get(i)
                        .map(|x| Val::Int(*x))
                        .ok_or_else(|| "glsl: index out of range".to_string()),
                    Val::BVec(v) => v
                        .get(i)
                        .map(|x| Val::Bool(*x))
                        .ok_or_else(|| "glsl: index out of range".to_string()),
                    // Matrices are column-major: `m[i]` is column i.
                    Val::Mat(m) => {
                        let n = (m.len() as f64).sqrt() as usize;
                        let start = i * n;
                        m.get(start..start + n)
                            .map(|c| Val::Vec(c.to_vec()))
                            .ok_or_else(|| "glsl: matrix index out of range".to_string())
                    }
                    other => Err(format!("glsl: cannot index {}", other.ty())),
                }
            }
            Expr::Call(name, args) => {
                // Derivatives need the ARGUMENT EXPRESSION (they re-evaluate
                // it at neighbouring pixels), so they are handled here rather
                // than in the builtins table.
                if matches!(name.as_str(), "dFdx" | "dFdy" | "fwidth") && args.len() == 1 {
                    return self.derivative(name, &args[0]);
                }
                self.call(name, args)
            }
            Expr::Unary(op, e) => {
                let v = self.eval(e)?;
                self.unary(*op, v, e)
            }
            Expr::Binary(op, a, b) => {
                let av = self.eval(a)?;
                let bv = self.eval(b)?;
                self.binary(*op, av, bv)
            }
            Expr::Ternary(c, a, b) => {
                let cv = self.eval(c)?;
                if cv.as_bool() {
                    self.eval(a)
                } else {
                    self.eval(b)
                }
            }
            Expr::Assign(lhs, rhs) => {
                let rv = self.eval(rhs)?;
                self.store(lhs, rv)?;
                self.eval(lhs)
            }
            Expr::AssignOp(op, lhs, rhs) => {
                let cur = self.eval(lhs)?;
                let rv = self.eval(rhs)?;
                let out = self.binary(*op, cur, rv)?;
                self.store(lhs, out.clone())?;
                Ok(out)
            }
        }
    }

    /// Component selection (`.x`, `.xy`, `.rgba`, `.stpq`, …).
    fn swizzle(&self, v: &Val, field: &str) -> Result<Val, String> {
        if field.len() == 1 {
            let i = match field {
                "x" | "r" | "s" => 0,
                "y" | "g" | "t" => 1,
                "z" | "b" | "p" => 2,
                "w" | "a" | "q" => 3,
                _ => return Err(format!("glsl: bad swizzle `.{field}`")),
            };
            return match v {
                Val::Vec(x) => x
                    .get(i)
                    .map(|c| Val::Float(*c))
                    .ok_or_else(|| "glsl: swizzle out of range".to_string()),
                Val::IVec(x) => x
                    .get(i)
                    .map(|c| Val::Int(*c))
                    .ok_or_else(|| "glsl: swizzle out of range".to_string()),
                Val::BVec(x) => x
                    .get(i)
                    .map(|c| Val::Bool(*c))
                    .ok_or_else(|| "glsl: swizzle out of range".to_string()),
                Val::Float(f) if i == 0 => Ok(Val::Float(*f)),
                Val::Int(n) if i == 0 => Ok(Val::Int(*n)),
                Val::Bool(b) if i == 0 => Ok(Val::Bool(*b)),
                other => Err(format!("glsl: cannot swizzle {}", other.ty())),
            };
        }
        let mut idxs = Vec::with_capacity(field.len());
        for ch in field.chars() {
            let i = match ch {
                'x' | 'r' | 's' => 0,
                'y' | 'g' | 't' => 1,
                'z' | 'b' | 'p' => 2,
                'w' | 'a' | 'q' => 3,
                _ => return Err(format!("glsl: bad swizzle `.{field}`")),
            };
            idxs.push(i);
        }
        match v {
            Val::Vec(x) => {
                let mut out = Vec::with_capacity(idxs.len());
                for i in idxs {
                    out.push(
                        *x.get(i)
                            .ok_or_else(|| "glsl: swizzle out of range".to_string())?,
                    );
                }
                Ok(Val::Vec(out))
            }
            Val::IVec(x) => {
                let mut out = Vec::with_capacity(idxs.len());
                for i in idxs {
                    out.push(
                        *x.get(i)
                            .ok_or_else(|| "glsl: swizzle out of range".to_string())?,
                    );
                }
                Ok(Val::IVec(out))
            }
            Val::BVec(x) => {
                let mut out = Vec::with_capacity(idxs.len());
                for i in idxs {
                    out.push(
                        *x.get(i)
                            .ok_or_else(|| "glsl: swizzle out of range".to_string())?,
                    );
                }
                Ok(Val::BVec(out))
            }
            other => Err(format!("glsl: cannot swizzle {}", other.ty())),
        }
    }

    /// Assign `v` into the lvalue `lhs` (identifier, swizzle, or index).
    fn store(&mut self, lhs: &Expr, v: Val) -> Result<(), String> {
        match lhs {
            Expr::Ident(name) => {
                if !self.assign_existing(name, v.clone()) {
                    return Err(format!("glsl: assignment to undeclared `{name}`"));
                }
                Ok(())
            }
            Expr::Member(base, field) => {
                let cur = self.eval(base)?;
                let updated = self.write_swizzle(&cur, field, v)?;
                self.store(base, updated)
            }
            Expr::Index(base, idx) => {
                let cur = self.eval(base)?;
                let iv = self.eval(idx)?;
                let i = iv.as_i64();
                if i < 0 {
                    return Err("glsl: negative index".to_string());
                }
                let i = i as usize;
                let updated = match cur {
                    Val::Vec(mut x) => {
                        let slot = x
                            .get_mut(i)
                            .ok_or_else(|| "glsl: index out of range".to_string())?;
                        *slot = v.as_f64();
                        Val::Vec(x)
                    }
                    Val::IVec(mut x) => {
                        let slot = x
                            .get_mut(i)
                            .ok_or_else(|| "glsl: index out of range".to_string())?;
                        *slot = v.as_i64();
                        Val::IVec(x)
                    }
                    Val::BVec(mut x) => {
                        let slot = x
                            .get_mut(i)
                            .ok_or_else(|| "glsl: index out of range".to_string())?;
                        *slot = v.as_bool();
                        Val::BVec(x)
                    }
                    Val::Mat(mut m) => {
                        let n = (m.len() as f64).sqrt() as usize;
                        let col = v.floats();
                        if col.len() != n {
                            return Err("glsl: matrix column size mismatch".to_string());
                        }
                        let start = i * n;
                        let dst = m
                            .get_mut(start..start + n)
                            .ok_or_else(|| "glsl: matrix index out of range".to_string())?;
                        dst.copy_from_slice(&col);
                        Val::Mat(m)
                    }
                    other => return Err(format!("glsl: cannot index-assign {}", other.ty())),
                };
                self.store(base, updated)
            }
            _ => Err("glsl: invalid assignment target".to_string()),
        }
    }

    fn write_swizzle(&self, cur: &Val, field: &str, v: Val) -> Result<Val, String> {
        let idxs: Vec<usize> = field
            .chars()
            .map(|ch| match ch {
                'x' | 'r' | 's' => Ok(0),
                'y' | 'g' | 't' => Ok(1),
                'z' | 'b' | 'p' => Ok(2),
                'w' | 'a' | 'q' => Ok(3),
                _ => Err(format!("glsl: bad swizzle `.{field}`")),
            })
            .collect::<Result<_, String>>()?;
        match cur {
            Val::Vec(x) => {
                let mut out = x.clone();
                let src = v.floats();
                for (k, i) in idxs.iter().enumerate() {
                    let slot = out
                        .get_mut(*i)
                        .ok_or_else(|| "glsl: swizzle out of range".to_string())?;
                    *slot = src.get(k).copied().unwrap_or(0.0);
                }
                Ok(Val::Vec(out))
            }
            Val::IVec(x) => {
                let mut out = x.clone();
                let src = v.ints();
                for (k, i) in idxs.iter().enumerate() {
                    let slot = out
                        .get_mut(*i)
                        .ok_or_else(|| "glsl: swizzle out of range".to_string())?;
                    *slot = src.get(k).copied().unwrap_or(0);
                }
                Ok(Val::IVec(out))
            }
            Val::BVec(x) => {
                let mut out = x.clone();
                let src = v.bools();
                for (k, i) in idxs.iter().enumerate() {
                    let slot = out
                        .get_mut(*i)
                        .ok_or_else(|| "glsl: swizzle out of range".to_string())?;
                    *slot = src.get(k).copied().unwrap_or(false);
                }
                Ok(Val::BVec(out))
            }
            other => Err(format!("glsl: cannot swizzle-assign {}", other.ty())),
        }
    }

    fn unary(&mut self, op: UnOp, v: Val, lhs: &Expr) -> Result<Val, String> {
        let out = match op {
            UnOp::Neg => match v.ty() {
                Ty::Float => Val::Float(-v.as_f64()),
                Ty::Int => Val::Int(-v.as_i64()),
                Ty::Vec2 | Ty::Vec3 | Ty::Vec4 => Val::Vec(v.floats().iter().map(|x| -x).collect()),
                Ty::IVec2 | Ty::IVec3 | Ty::IVec4 => {
                    Val::IVec(v.ints().iter().map(|x| -x).collect())
                }
                t => return Err(format!("glsl: cannot negate {t:?}")),
            },
            UnOp::Not => Val::Bool(!v.as_bool()),
            UnOp::BitNot => match v.ty() {
                Ty::Int => Val::Int(!v.as_i64()),
                Ty::IVec2 | Ty::IVec3 | Ty::IVec4 => {
                    Val::IVec(v.ints().iter().map(|x| !x).collect())
                }
                t => return Err(format!("glsl: cannot ~ {t:?}")),
            },
            UnOp::PreInc => {
                let n = self.binary(BinOp::Add, v, Val::Int(1))?;
                self.store(lhs, n.clone())?;
                n
            }
            UnOp::PreDec => {
                let n = self.binary(BinOp::Sub, v, Val::Int(1))?;
                self.store(lhs, n.clone())?;
                n
            }
            UnOp::PostInc => {
                let old = v.clone();
                let n = self.binary(BinOp::Add, v, Val::Int(1))?;
                self.store(lhs, n)?;
                old
            }
            UnOp::PostDec => {
                let old = v.clone();
                let n = self.binary(BinOp::Sub, v, Val::Int(1))?;
                self.store(lhs, n)?;
                old
            }
        };
        Ok(out)
    }

    fn binary(&mut self, op: BinOp, a: Val, b: Val) -> Result<Val, String> {
        use BinOp::*;
        let at = a.ty();
        let bt = b.ty();
        // Comparison + logical ops are componentwise, returning bvecN.
        match op {
            Lt | Gt | Le | Ge | Eq | Ne => {
                let (x, y) = (a.floats(), b.floats());
                let n = x.len().max(y.len()).max(1);
                let mut out = Vec::with_capacity(n);
                for i in 0..n {
                    let xi = x.get(i).copied().unwrap_or(*x.last().unwrap_or(&0.0));
                    let yi = y.get(i).copied().unwrap_or(*y.last().unwrap_or(&0.0));
                    out.push(match op {
                        Lt => xi < yi,
                        Gt => xi > yi,
                        Le => xi <= yi,
                        Ge => xi >= yi,
                        Eq => xi == yi,
                        Ne => xi != yi,
                        _ => unreachable!(),
                    });
                }
                return Ok(match n {
                    1 => Val::Bool(out[0]),
                    _ => Val::BVec(out),
                });
            }
            And | Or => {
                let (x, y) = (a.bools(), b.bools());
                let n = x.len().max(y.len()).max(1);
                let mut out = Vec::with_capacity(n);
                for i in 0..n {
                    let xi = x.get(i).copied().unwrap_or(*x.last().unwrap_or(&false));
                    let yi = y.get(i).copied().unwrap_or(*y.last().unwrap_or(&false));
                    out.push(match op {
                        And => xi && yi,
                        Or => xi || yi,
                        _ => unreachable!(),
                    });
                }
                return Ok(match n {
                    1 => Val::Bool(out[0]),
                    _ => Val::BVec(out),
                });
            }
            _ => {}
        }
        // Matrix * matrix / matrix * vector.
        if at.is_matrix() || bt.is_matrix() {
            return builtins::mat_mul(op, a, b);
        }
        // Integer-only ops.
        let int_mode = matches!(op, BitAnd | BitOr | Xor | Shl | Shr)
            || (op == Mod && at.base_scalar() == Ty::Int && bt.base_scalar() == Ty::Int);
        if int_mode {
            let (x, y) = (a.ints(), b.ints());
            let n = x.len().max(y.len()).max(1);
            let mut out = Vec::with_capacity(n);
            for i in 0..n {
                let xi = x.get(i).copied().unwrap_or(*x.last().unwrap_or(&0));
                let yi = y.get(i).copied().unwrap_or(*y.last().unwrap_or(&0));
                let r = match op {
                    Mod => {
                        if yi == 0 {
                            0
                        } else {
                            xi % yi
                        }
                    }
                    BitAnd => xi & yi,
                    BitOr => xi | yi,
                    Xor => xi ^ yi,
                    Shl => xi.wrapping_shl(yi as u32),
                    Shr => xi.wrapping_shr(yi as u32),
                    _ => unreachable!(),
                };
                out.push(r);
            }
            return Ok(match n {
                1 => Val::Int(out[0]),
                _ => Val::IVec(out),
            });
        }
        // Float arithmetic (componentwise, GLSL broadcast rules).
        let (x, y) = (a.floats(), b.floats());
        let n = x.len().max(y.len()).max(1);
        let mut out = Vec::with_capacity(n);
        for i in 0..n {
            let xi = x.get(i).copied().unwrap_or(*x.last().unwrap_or(&0.0));
            let yi = y.get(i).copied().unwrap_or(*y.last().unwrap_or(&0.0));
            out.push(match op {
                Add => xi + yi,
                Sub => xi - yi,
                Mul => xi * yi,
                Div => {
                    if yi == 0.0 {
                        0.0
                    } else {
                        xi / yi
                    }
                }
                Mod => {
                    if yi == 0.0 {
                        0.0
                    } else {
                        xi - yi * (xi / yi).floor()
                    }
                }
                _ => unreachable!(),
            });
        }
        // Preserve int-ness when both operands are int-typed scalars.
        if at == Ty::Int && bt == Ty::Int {
            return Ok(Val::Int(out[0] as i64));
        }
        Ok(match n {
            1 => Val::Float(out[0]),
            _ => Val::Vec(out),
        })
    }

    /// `dFdx` / `dFdy` / `fwidth` — finite differences over the argument
    /// EXPRESSION at ±1 pixel. The global/scope state is snapshotted around
    /// the two extra evaluations so side effects (assignments inside the
    /// argument, e.g. `dFdx(p = v)`) do not leak.
    fn derivative(&mut self, name: &str, arg: &Expr) -> Result<Val, String> {
        let (dx, dy) = match name {
            "dFdx" => (1.0, 0.0),
            "dFdy" => (0.0, 1.0),
            // fwidth = |dFdx| + |dFdy| (approximated with the diagonal).
            _ => (1.0, 1.0),
        };
        let snap_globals = self.globals.clone();
        let snap_scopes = self.scopes.clone();
        let (x0, y0) = self.frag_coord;
        self.frag_coord = (x0 + dx, y0 + dy);
        self.sync_frag_builtins();
        let plus = self.eval(arg);
        self.frag_coord = (x0 - dx, y0 - dy);
        self.sync_frag_builtins();
        let minus = self.eval(arg);
        self.frag_coord = (x0, y0);
        self.sync_frag_builtins();
        self.globals = snap_globals;
        self.scopes = snap_scopes;
        let (p, m) = (plus?, minus?);
        let (pv, mv) = (p.floats(), m.floats());
        let n = pv.len().max(mv.len()).max(1);
        let mut out = Vec::with_capacity(n);
        for i in 0..n {
            let a = pv.get(i).copied().unwrap_or(*pv.last().unwrap_or(&0.0));
            let b = mv.get(i).copied().unwrap_or(*mv.last().unwrap_or(&0.0));
            out.push(if name == "fwidth" {
                (a - b).abs()
            } else {
                a - b
            });
        }
        Ok(match n {
            1 => Val::Float(out[0]),
            _ => Val::Vec(out),
        })
    }

    /// Function call: user-defined first, then builtins.
    fn call(&mut self, name: &str, args: &[Expr]) -> Result<Val, String> {
        let argv: Vec<Val> = args
            .iter()
            .map(|a| self.eval(a))
            .collect::<Result<_, String>>()?;
        if let Some(f) = self.shader.functions.iter().find(|f| f.name == name) {
            let f = f.clone();
            if f.params.len() != argv.len() {
                return Err(format!(
                    "glsl: `{name}` expects {} args, got {}",
                    f.params.len(),
                    argv.len()
                ));
            }
            self.push_scope();
            for (p, v) in f.params.iter().zip(argv) {
                self.set_local(p.name.clone(), v.coerce_to(p.ty));
            }
            let flow = self.exec_block(&f.body);
            let ret = match flow? {
                Flow::Return => self.lookup("$ret").unwrap_or(Val::zero(f.ret)),
                _ => Val::zero(f.ret),
            };
            self.pop_scope();
            return Ok(ret.coerce_to(f.ret));
        }
        // ES 3.00 texture entry points: the result type depends on the
        // sampler's DECLARED type (float vs integer), which a `Val::Sampler`
        // handle does not carry, so they are resolved here rather than in
        // `builtins`. ES 1.00 names (`texture2D`, `textureCube`, …) stay in
        // `builtins` untouched.
        match (name, argv.len()) {
            ("texture", 2) => {
                let unit = match &argv[0] {
                    Val::Sampler(u) => *u,
                    other => {
                        return Err(format!(
                            "glsl: `texture` needs a sampler, got {:?}",
                            other.ty()
                        ))
                    }
                };
                let int_samp = self.sampler_is_int(&args[0]);
                let c = argv[1].floats();
                let (s, t) = (*c.first().unwrap_or(&0.0), *c.get(1).unwrap_or(&0.0));
                let tex = self
                    .textures
                    .get(unit as usize)
                    .ok_or_else(|| "glsl: sampler unit out of range".to_string())?;
                let v = tex.sample(s, t);
                // Integer samplers return the stored bytes; RGBA8 storage
                // makes the normalized round-trip exact.
                return Ok(if int_samp {
                    Val::IVec(
                        v.floats()
                            .iter()
                            .map(|x| (*x * 255.0).round() as i64)
                            .collect(),
                    )
                } else {
                    v
                });
            }
            ("texelFetch", 3) => {
                let unit = match &argv[0] {
                    Val::Sampler(u) => *u,
                    other => {
                        return Err(format!(
                            "glsl: `texelFetch` needs a sampler, got {:?}",
                            other.ty()
                        ))
                    }
                };
                let c = argv[1].ints();
                let x = c.first().copied().unwrap_or(0);
                let y = c.get(1).copied().unwrap_or(0);
                // Only the base level is modelled; `lod` is validated and
                // dropped.
                if argv[2].as_i64() != 0 {
                    return Err("glsl: `texelFetch` on a non-zero LOD".to_string());
                }
                return builtins::texel_fetch(self, unit, x, y, self.sampler_is_int(&args[0]));
            }
            _ => {}
        }
        builtins::call(self, name, argv)
    }

    /// True when `e` names a uniform declared with an ES 3.00 integer
    /// sampler type (`isampler2D` / `usampler2D`).
    fn sampler_is_int(&self, e: &Expr) -> bool {
        match e {
            Expr::Ident(name) => self.shader.globals.iter().any(|s| match s {
                Stmt::Decl(Qual::Uniform, ty, decls) => {
                    ty.is_int_sampler() && decls.iter().any(|(n, _)| n == name)
                }
                _ => false,
            }),
            _ => false,
        }
    }
}
