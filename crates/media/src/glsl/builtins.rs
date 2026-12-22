//! GLSL ES builtin functions (KYVELIX-W88A).
//!
//! Covers the ES 1.00 builtin set plus the ES 3.00 additions real pages use
//! (integer builtins, `transpose`/`inverse`/`determinant`, relational
//! builtins, `texelFetch`-free texture lookups). Constructors (`vec3(...)`,
//! `mat4(...)`) arrive here too — the parser lowers them to calls.
//!
//! Component-wise builtins broadcast a scalar operand against a vector one
//! and keep the vector arity, matching the GLSL genType rules.

use super::ast::{BinOp, Ty};
use super::interp::Interp;
use super::value::Val;

/// Float components of every argument (scalars become 1-element vecs).
fn fv(args: &[Val]) -> Vec<Vec<f64>> {
    args.iter().map(|a| a.floats()).collect()
}

/// Result arity for a component-wise call: the widest vector operand, or 1.
fn arity(args: &[Val]) -> usize {
    args.iter()
        .map(|a| a.floats().len())
        .max()
        .unwrap_or(1)
        .max(1)
}

/// Wrap a component-wise result: `Vec` when the call is vector-typed.
fn wrap(out: Vec<f64>, n: usize) -> Val {
    if n == 1 {
        Val::Float(out[0])
    } else {
        Val::Vec(out)
    }
}

/// Low `bits` bits of a 32-bit word (bitfieldExtract / bitfieldInsert).
fn bit_mask(bits: u32) -> u32 {
    match bits {
        0 => 0,
        32 => u32::MAX,
        n => (1u32 << n) - 1,
    }
}

/// ES 3.00 `texelFetch(sampler, ivec2 coords, lod)` — unfiltered integer
/// texel read. `int_sampler` selects the ivec4 result for `isampler2D` /
/// `usampler2D`; the caller resolves the declared sampler type because a
/// `Val::Sampler` handle cannot carry it.
pub fn texel_fetch(
    it: &mut Interp,
    unit: u32,
    x: i64,
    y: i64,
    int_sampler: bool,
) -> Result<Val, String> {
    let tex = it
        .textures
        .get(unit as usize)
        .ok_or_else(|| "glsl: sampler unit out of range".to_string())?;
    let rgba = tex.fetch(x.max(0) as u32, y.max(0) as u32);
    if int_sampler {
        Ok(Val::IVec(rgba.iter().map(|c| *c as i64).collect()))
    } else {
        Ok(Val::Vec(rgba.iter().map(|c| *c as f64 / 255.0).collect()))
    }
}

/// Component-wise unary float builtin.
fn map1(args: &[Val], f: impl Fn(f64) -> f64) -> Val {
    let n = arity(args);
    let a = fv(args);
    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        let x = a[0].get(i).copied().unwrap_or(*a[0].last().unwrap_or(&0.0));
        out.push(f(x));
    }
    wrap(out, n)
}

/// Component-wise binary float builtin.
fn map2(args: &[Val], f: impl Fn(f64, f64) -> f64) -> Val {
    let n = arity(args);
    let a = fv(args);
    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        let x = a[0].get(i).copied().unwrap_or(*a[0].last().unwrap_or(&0.0));
        let y = a[1].get(i).copied().unwrap_or(*a[1].last().unwrap_or(&0.0));
        out.push(f(x, y));
    }
    wrap(out, n)
}

/// Component-wise ternary float builtin.
fn map3(args: &[Val], f: impl Fn(f64, f64, f64) -> f64) -> Val {
    let n = arity(args);
    let a = fv(args);
    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        let pick = |v: &Vec<f64>| v.get(i).copied().unwrap_or(*v.last().unwrap_or(&0.0));
        out.push(f(pick(&a[0]), pick(&a[1]), pick(&a[2])));
    }
    wrap(out, n)
}

/// Relational builtins (`lessThan` …) return bvecN.
fn relational(args: &[Val], f: impl Fn(f64, f64) -> bool) -> Val {
    let n = arity(args);
    let a = fv(args);
    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        let x = a[0].get(i).copied().unwrap_or(*a[0].last().unwrap_or(&0.0));
        let y = a[1].get(i).copied().unwrap_or(*a[1].last().unwrap_or(&0.0));
        out.push(f(x, y));
    }
    if n == 1 {
        Val::Bool(out[0])
    } else {
        Val::BVec(out)
    }
}

/// Component-wise integer builtin.
fn mapi1(args: &[Val], f: impl Fn(i64) -> i64) -> Val {
    let n = arity(args);
    let a: Vec<Vec<i64>> = args.iter().map(|v| v.ints()).collect();
    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        let x = a[0].get(i).copied().unwrap_or(*a[0].last().unwrap_or(&0));
        out.push(f(x));
    }
    if n == 1 {
        Val::Int(out[0])
    } else {
        Val::IVec(out)
    }
}

/// Build a vector from constructor arguments (GLSL constructor rules:
/// scalars/vectors are consumed in order, a single scalar broadcasts).
fn ctor_vec(name: &str, args: &[Val]) -> Result<Val, String> {
    let n = match name {
        "vec2" | "ivec2" | "bvec2" | "uvec2" => 2,
        "vec3" | "ivec3" | "bvec3" | "uvec3" => 3,
        "vec4" | "ivec4" | "bvec4" | "uvec4" => 4,
        _ => 1, // `uint`
    };
    let is_int = name.starts_with("ivec") || name.starts_with("uvec") || name == "uint";
    let is_bool = name.starts_with("bvec");
    let mut out_f = Vec::with_capacity(n);
    let mut out_i = Vec::with_capacity(n);
    let mut out_b = Vec::with_capacity(n);
    if args.len() == 1 && args[0].floats().len() == 1 {
        // Scalar broadcast.
        for _ in 0..n {
            out_f.push(args[0].as_f64());
            out_i.push(args[0].as_i64());
            out_b.push(args[0].as_bool());
        }
    } else {
        let mut pool_f = Vec::new();
        let mut pool_i = Vec::new();
        let mut pool_b = Vec::new();
        for a in args {
            pool_f.extend(a.floats());
            pool_i.extend(a.ints());
            pool_b.extend(a.bools());
        }
        if pool_f.len() < n {
            return Err(format!(
                "glsl: `{name}` needs {n} components, got {}",
                pool_f.len()
            ));
        }
        out_f.extend_from_slice(&pool_f[..n]);
        out_i.extend_from_slice(&pool_i[..n]);
        out_b.extend_from_slice(&pool_b[..n]);
    }
    if is_int {
        // A scalar `uint(...)` is a scalar, not a 1-vector.
        if n == 1 {
            Ok(Val::Int(out_i[0]))
        } else {
            Ok(Val::IVec(out_i))
        }
    } else if is_bool {
        Ok(Val::BVec(out_b))
    } else {
        Ok(Val::Vec(out_f))
    }
}

/// Build a matrix from constructor arguments (column-major).
fn ctor_mat(name: &str, args: &[Val]) -> Result<Val, String> {
    let n = match name {
        "mat2" => 2,
        "mat3" => 3,
        _ => 4,
    };
    let mut m = vec![0.0f64; n * n];
    if args.len() == 1 {
        let a = &args[0];
        match a.ty() {
            Ty::Float | Ty::Int | Ty::Bool => {
                // Diagonal.
                for i in 0..n {
                    m[i * n + i] = a.as_f64();
                }
            }
            t if t.is_matrix() => {
                // Embed / truncate the smaller matrix.
                let src = a.floats();
                let sn = (src.len() as f64).sqrt() as usize;
                for c in 0..n.min(sn) {
                    for r in 0..n.min(sn) {
                        m[c * n + r] = src[c * sn + r];
                    }
                }
            }
            _ => return Err(format!("glsl: bad `{name}` argument")),
        }
    } else {
        // Column vectors (or scalars) in order.
        let mut pool = Vec::new();
        for a in args {
            pool.extend(a.floats());
        }
        if pool.len() != n * n {
            return Err(format!(
                "glsl: `{name}` expects {} components, got {}",
                n * n,
                pool.len()
            ));
        }
        m = pool;
    }
    Ok(Val::Mat(m))
}

/// `mat * mat`, `mat * vec`, `vec * mat` (column-major storage).
pub fn mat_mul(op: BinOp, a: Val, b: Val) -> Result<Val, String> {
    let (am, bm) = (a.ty().is_matrix(), b.ty().is_matrix());
    if op != BinOp::Mul {
        // Component-wise add/sub on matrices.
        let (x, y) = (a.floats(), b.floats());
        let n = x.len().max(y.len());
        let mut out = Vec::with_capacity(n);
        for i in 0..n {
            let xi = x.get(i).copied().unwrap_or(0.0);
            let yi = y.get(i).copied().unwrap_or(0.0);
            out.push(if op == BinOp::Add { xi + yi } else { xi - yi });
        }
        return Ok(Val::Mat(out));
    }
    match (am, bm) {
        (true, true) => {
            let (x, y) = (a.floats(), b.floats());
            let n = (x.len() as f64).sqrt() as usize;
            let m = (y.len() as f64).sqrt() as usize;
            let mut out = vec![0.0; n * n];
            for c in 0..n {
                for r in 0..n {
                    let mut acc = 0.0;
                    for k in 0..m.min(n) {
                        acc += x[k * n + r] * y[c * m + k];
                    }
                    out[c * n + r] = acc;
                }
            }
            Ok(Val::Mat(out))
        }
        (true, false) => {
            // matrix * vector
            let x = a.floats();
            let n = (x.len() as f64).sqrt() as usize;
            let v = b.floats();
            let mut out = vec![0.0; n];
            for r in 0..n {
                let mut acc = 0.0;
                for k in 0..n {
                    acc += x[k * n + r] * v.get(k).copied().unwrap_or(0.0);
                }
                out[r] = acc;
            }
            Ok(wrap(out, n))
        }
        (false, true) => {
            // vector * matrix
            let y = b.floats();
            let n = (y.len() as f64).sqrt() as usize;
            let v = a.floats();
            let mut out = vec![0.0; n];
            for c in 0..n {
                let mut acc = 0.0;
                for k in 0..n {
                    acc += v.get(k).copied().unwrap_or(0.0) * y[c * n + k];
                }
                out[c] = acc;
            }
            Ok(wrap(out, n))
        }
        (false, false) => Err("glsl: mat_mul on non-matrix operands".to_string()),
    }
}

/// Determinant / inverse helpers (cofactor expansion — small matrices only).
fn mat_det(m: &[f64]) -> f64 {
    let n = (m.len() as f64).sqrt() as usize;
    match n {
        2 => m[0] * m[3] - m[1] * m[2],
        3 => {
            let a = |c: usize, r: usize| m[c * 3 + r];
            a(0, 0) * (a(1, 1) * a(2, 2) - a(1, 2) * a(2, 1))
                - a(0, 1) * (a(1, 0) * a(2, 2) - a(1, 2) * a(2, 0))
                + a(0, 2) * (a(1, 0) * a(2, 1) - a(1, 1) * a(2, 0))
        }
        _ => {
            // 4x4 via 3x3 cofactors along the first column.
            let minor = |skip: usize| -> f64 {
                let mut idx = Vec::new();
                for c in 0..4 {
                    if c == skip {
                        continue;
                    }
                    for r in 1..4 {
                        idx.push(m[c * 4 + r]);
                    }
                }
                let a = |i: usize| idx[i];
                a(0) * (a(4) * a(8) - a(5) * a(7)) - a(1) * (a(3) * a(8) - a(5) * a(6))
                    + a(2) * (a(3) * a(7) - a(4) * a(6))
            };
            let mut det = 0.0;
            for c in 0..4 {
                let sign = if c % 2 == 0 { 1.0 } else { -1.0 };
                det += sign * m[c * 4] * minor(c);
            }
            det
        }
    }
}

fn mat_inverse(m: &[f64]) -> Option<Vec<f64>> {
    let n = (m.len() as f64).sqrt() as usize;
    let det = mat_det(m);
    if det.abs() < 1e-12 {
        return None;
    }
    let inv_det = 1.0 / det;
    let mut out = vec![0.0; n * n];
    if n == 2 {
        out[0] = m[3] * inv_det;
        out[1] = -m[1] * inv_det;
        out[2] = -m[2] * inv_det;
        out[3] = m[0] * inv_det;
        return Some(out);
    }
    // Adjugate method: out[row][col] = cofactor(col,row) / det.
    for c in 0..n {
        for r in 0..n {
            // Minor of (col=c, row=r): drop column c and row r.
            let mut sub = Vec::with_capacity((n - 1) * (n - 1));
            for cc in 0..n {
                if cc == c {
                    continue;
                }
                for rr in 0..n {
                    if rr == r {
                        continue;
                    }
                    sub.push(m[cc * n + rr]);
                }
            }
            let sign = if (c + r) % 2 == 0 { 1.0 } else { -1.0 };
            out[r * n + c] = sign * mat_det(&sub) * inv_det;
        }
    }
    Some(out)
}

/// Builtin dispatch. User functions are tried first by the interpreter, so
/// everything here is a name a shader cannot shadow.
pub fn call(it: &mut Interp, name: &str, args: Vec<Val>) -> Result<Val, String> {
    let nargs = args.len();
    // ---- constructors ----
    match name {
        "float" if nargs == 1 => return Ok(Val::Float(args[0].as_f64())),
        "int" if nargs == 1 => return Ok(Val::Int(args[0].as_i64())),
        "bool" if nargs == 1 => return Ok(Val::Bool(args[0].as_bool())),
        "vec2" | "vec3" | "vec4" | "ivec2" | "ivec3" | "ivec4" | "bvec2" | "bvec3" | "bvec4"
        | "uint" | "uvec2" | "uvec3" | "uvec4" => return ctor_vec(name, &args),
        "mat2" | "mat3" | "mat4" => return ctor_mat(name, &args),
        _ => {}
    }

    // ---- texture lookups ----
    match name {
        "texture2D" | "textureCube" if nargs == 2 => {
            let unit = match &args[0] {
                Val::Sampler(u) => *u as usize,
                other => {
                    return Err(format!(
                        "glsl: `{name}` needs a sampler, got {:?}",
                        other.ty()
                    ))
                }
            };
            let c = args[1].floats();
            let (s, t) = (*c.first().unwrap_or(&0.0), *c.get(1).unwrap_or(&0.0));
            let tex = it
                .textures
                .get(unit)
                .ok_or_else(|| "glsl: sampler unit out of range".to_string())?;
            return Ok(tex.sample(s, t));
        }
        // `texture2DProj(sampler, vec3)` — divide by the last component.
        "texture2DProj" if nargs == 2 => {
            let unit = match &args[0] {
                Val::Sampler(u) => *u as usize,
                other => {
                    return Err(format!(
                        "glsl: `texture2DProj` needs a sampler, got {:?}",
                        other.ty()
                    ))
                }
            };
            let c = args[1].floats();
            let q = c.last().copied().unwrap_or(1.0);
            if q == 0.0 {
                return Ok(Val::Vec(vec![0.0, 0.0, 0.0, 1.0]));
            }
            let (s, t) = (c[0] / q, *c.get(1).unwrap_or(&0.0) / q);
            let tex = it
                .textures
                .get(unit)
                .ok_or_else(|| "glsl: sampler unit out of range".to_string())?;
            return Ok(tex.sample(s, t));
        }
        // ES 3.00 `textureSize(sampler, lod)` → ivec2(width, height).
        "textureSize" if nargs == 2 => {
            let unit = match &args[0] {
                Val::Sampler(u) => *u as usize,
                other => {
                    return Err(format!(
                        "glsl: `textureSize` needs a sampler, got {:?}",
                        other.ty()
                    ))
                }
            };
            let tex = it
                .textures
                .get(unit)
                .ok_or_else(|| "glsl: sampler unit out of range".to_string())?;
            return Ok(Val::IVec(vec![tex.width as i64, tex.height as i64]));
        }
        _ => {}
    }

    // ---- ES 3.00 integer bit operations (uint / uvecN operands) ----
    match name {
        "bitCount" => return Ok(mapi1(&args, |x| (x as u32).count_ones() as i64)),
        "findLSB" => {
            return Ok(mapi1(&args, |x| {
                let u = x as u32;
                if u == 0 {
                    -1
                } else {
                    u.trailing_zeros() as i64
                }
            }))
        }
        "findMSB" => {
            return Ok(mapi1(&args, |x| {
                let u = x as u32;
                if u == 0 {
                    -1
                } else {
                    (31 - u.leading_zeros()) as i64
                }
            }))
        }
        "bitfieldReverse" => return Ok(mapi1(&args, |x| (x as u32).reverse_bits() as i64)),
        "bitfieldExtract" if nargs == 3 => {
            let (v, o, b) = (args[0].ints(), args[1].ints(), args[2].ints());
            let n = v.len().max(o.len()).max(b.len()).max(1);
            let mut out = Vec::with_capacity(n);
            for i in 0..n {
                let vi = v.get(i).copied().unwrap_or(*v.last().unwrap_or(&0));
                let oi = o
                    .get(i)
                    .copied()
                    .unwrap_or(*o.last().unwrap_or(&0))
                    .clamp(0, 31) as u32;
                let bi = b
                    .get(i)
                    .copied()
                    .unwrap_or(*b.last().unwrap_or(&0))
                    .clamp(0, 32) as u32;
                let mask = bit_mask(bi);
                out.push((((vi as u32) >> oi) & mask) as i32 as i64);
            }
            return Ok(if n == 1 {
                Val::Int(out[0])
            } else {
                Val::IVec(out)
            });
        }
        "bitfieldInsert" if nargs == 4 => {
            let (v, ins, o, b) = (
                args[0].ints(),
                args[1].ints(),
                args[2].ints(),
                args[3].ints(),
            );
            let n = v.len().max(ins.len()).max(o.len()).max(b.len()).max(1);
            let mut out = Vec::with_capacity(n);
            for i in 0..n {
                let vi = v.get(i).copied().unwrap_or(*v.last().unwrap_or(&0)) as u32;
                let si = ins.get(i).copied().unwrap_or(*ins.last().unwrap_or(&0)) as u32;
                let oi = o
                    .get(i)
                    .copied()
                    .unwrap_or(*o.last().unwrap_or(&0))
                    .clamp(0, 31) as u32;
                let bi = b
                    .get(i)
                    .copied()
                    .unwrap_or(*b.last().unwrap_or(&0))
                    .clamp(0, 32) as u32;
                let mask = bit_mask(bi);
                out.push(((vi & !mask) | ((si << oi) & mask)) as i32 as i64);
            }
            return Ok(if n == 1 {
                Val::Int(out[0])
            } else {
                Val::IVec(out)
            });
        }
        "uaddCarry" if nargs == 2 => {
            let (x, y) = (args[0].ints(), args[1].ints());
            let n = x.len().max(y.len()).max(1);
            let mut out = Vec::with_capacity(n * 2);
            for i in 0..n {
                let xi = x.get(i).copied().unwrap_or(*x.last().unwrap_or(&0)) as u32;
                let yi = y.get(i).copied().unwrap_or(*y.last().unwrap_or(&0)) as u32;
                let (s, c) = xi.overflowing_add(yi);
                out.push(s as i64);
                out.push(c as i64);
            }
            return Ok(Val::IVec(out));
        }
        "usubBorrow" if nargs == 2 => {
            let (x, y) = (args[0].ints(), args[1].ints());
            let n = x.len().max(y.len()).max(1);
            let mut out = Vec::with_capacity(n * 2);
            for i in 0..n {
                let xi = x.get(i).copied().unwrap_or(*x.last().unwrap_or(&0)) as u32;
                let yi = y.get(i).copied().unwrap_or(*y.last().unwrap_or(&0)) as u32;
                let (d, b) = xi.overflowing_sub(yi);
                out.push(d as i64);
                out.push(b as i64);
            }
            return Ok(Val::IVec(out));
        }
        _ => {}
    }

    // ---- angle / exponential / common ----
    match name {
        "radians" => return Ok(map1(&args, |x| x.to_radians())),
        "degrees" => return Ok(map1(&args, |x| x.to_degrees())),
        "sin" => return Ok(map1(&args, f64::sin)),
        "cos" => return Ok(map1(&args, f64::cos)),
        "tan" => return Ok(map1(&args, f64::tan)),
        "asin" => return Ok(map1(&args, f64::asin)),
        "acos" => return Ok(map1(&args, f64::acos)),
        "atan" if nargs == 1 => return Ok(map1(&args, f64::atan)),
        "atan" if nargs == 2 => return Ok(map2(&args, |y, x| y.atan2(x))),
        "sinh" => return Ok(map1(&args, f64::sinh)),
        "cosh" => return Ok(map1(&args, f64::cosh)),
        "tanh" => return Ok(map1(&args, f64::tanh)),
        "pow" => return Ok(map2(&args, |x, y| x.powf(y))),
        "exp" => return Ok(map1(&args, f64::exp)),
        "log" => return Ok(map1(&args, f64::ln)),
        "exp2" => return Ok(map1(&args, |x| x.exp2())),
        "log2" => return Ok(map1(&args, |x| x.log2())),
        "sqrt" => return Ok(map1(&args, f64::sqrt)),
        "inversesqrt" => return Ok(map1(&args, |x| 1.0 / x.sqrt())),
        "abs" if args[0].ty().base_scalar() == Ty::Int => return Ok(mapi1(&args, |x| x.abs())),
        "abs" => return Ok(map1(&args, |x| x.abs())),
        "sign" if args[0].ty().base_scalar() == Ty::Int => return Ok(mapi1(&args, |x| x.signum())),
        "sign" => {
            return Ok(map1(&args, |x| {
                if x > 0.0 {
                    1.0
                } else if x < 0.0 {
                    -1.0
                } else {
                    0.0
                }
            }))
        }
        "floor" => return Ok(map1(&args, f64::floor)),
        "trunc" => return Ok(map1(&args, f64::trunc)),
        "ceil" => return Ok(map1(&args, f64::ceil)),
        "fract" => return Ok(map1(&args, |x| x - x.floor())),
        "round" => return Ok(map1(&args, |x| x.round())),
        "roundEven" => {
            return Ok(map1(&args, |x| {
                let r = x.round();
                if (x - x.floor() - 0.5).abs() < f64::EPSILON && (r as i64) % 2 != 0 {
                    r - 1.0
                } else {
                    r
                }
            }))
        }
        "mod" if nargs == 2 && args[0].ty().base_scalar() == Ty::Float => {
            return Ok(map2(&args, |x, y| x - y * (x / y).floor()))
        }
        "mod" if nargs == 2 => {
            let (x, y) = (args[0].ints(), args[1].ints());
            let n = x.len().max(y.len()).max(1);
            let mut out = Vec::with_capacity(n);
            for i in 0..n {
                let xi = x.get(i).copied().unwrap_or(0);
                let yi = y.get(i).copied().unwrap_or(1);
                out.push(if yi == 0 { 0 } else { xi % yi });
            }
            return Ok(if n == 1 {
                Val::Int(out[0])
            } else {
                Val::IVec(out)
            });
        }
        "min" if args[0].ty().base_scalar() == Ty::Int => {
            let (x, y) = (args[0].ints(), args[1].ints());
            let n = x.len().max(y.len()).max(1);
            let mut out = Vec::with_capacity(n);
            for i in 0..n {
                out.push(
                    x.get(i)
                        .copied()
                        .unwrap_or(0)
                        .min(y.get(i).copied().unwrap_or(0)),
                );
            }
            return Ok(if n == 1 {
                Val::Int(out[0])
            } else {
                Val::IVec(out)
            });
        }
        "min" => return Ok(map2(&args, f64::min)),
        "max" if args[0].ty().base_scalar() == Ty::Int => {
            let (x, y) = (args[0].ints(), args[1].ints());
            let n = x.len().max(y.len()).max(1);
            let mut out = Vec::with_capacity(n);
            for i in 0..n {
                out.push(
                    x.get(i)
                        .copied()
                        .unwrap_or(0)
                        .max(y.get(i).copied().unwrap_or(0)),
                );
            }
            return Ok(if n == 1 {
                Val::Int(out[0])
            } else {
                Val::IVec(out)
            });
        }
        "max" => return Ok(map2(&args, f64::max)),
        "clamp" => return Ok(map3(&args, |x, lo, hi| x.clamp(lo, hi))),
        "mix" => return Ok(map3(&args, |x, y, a| x * (1.0 - a) + y * a)),
        "step" => return Ok(map2(&args, |edge, x| if x < edge { 0.0 } else { 1.0 })),
        "smoothstep" => {
            return Ok(map3(&args, |e0, e1, x| {
                let t = ((x - e0) / (e1 - e0)).clamp(0.0, 1.0);
                t * t * (3.0 - 2.0 * t)
            }))
        }
        "isnan" => return Ok(map1(&args, |x| x.is_nan() as i64 as f64)),
        "isinf" => return Ok(map1(&args, |x| x.is_infinite() as i64 as f64)),
        _ => {}
    }

    // ---- geometric ----
    match name {
        "length" if nargs == 1 => {
            let v = args[0].floats();
            return Ok(Val::Float(v.iter().map(|x| x * x).sum::<f64>().sqrt()));
        }
        "distance" if nargs == 2 => {
            let (x, y) = (args[0].floats(), args[1].floats());
            let n = x.len().max(y.len());
            let mut acc = 0.0;
            for i in 0..n {
                let d = x.get(i).copied().unwrap_or(0.0) - y.get(i).copied().unwrap_or(0.0);
                acc += d * d;
            }
            return Ok(Val::Float(acc.sqrt()));
        }
        "dot" if nargs == 2 => {
            let (x, y) = (args[0].floats(), args[1].floats());
            let n = x.len().max(y.len());
            let mut acc = 0.0;
            for i in 0..n {
                acc += x.get(i).copied().unwrap_or(0.0) * y.get(i).copied().unwrap_or(0.0);
            }
            return Ok(Val::Float(acc));
        }
        "cross" if nargs == 2 => {
            let (x, y) = (args[0].floats(), args[1].floats());
            if x.len() != 3 || y.len() != 3 {
                return Err("glsl: `cross` needs vec3 operands".to_string());
            }
            return Ok(Val::Vec(vec![
                x[1] * y[2] - x[2] * y[1],
                x[2] * y[0] - x[0] * y[2],
                x[0] * y[1] - x[1] * y[0],
            ]));
        }
        "normalize" if nargs == 1 => {
            let v = args[0].floats();
            let len = v.iter().map(|x| x * x).sum::<f64>().sqrt();
            if len == 0.0 {
                return Ok(Val::Vec(vec![0.0; v.len()]));
            }
            return Ok(Val::Vec(v.iter().map(|x| x / len).collect()));
        }
        "faceforward" if nargs == 3 => {
            let (n, i, _nref) = (args[0].floats(), args[1].floats(), args[2].floats());
            let d: f64 = (0..n.len()).map(|k| n[k] * i.get(k).unwrap_or(&0.0)).sum();
            let sign = if d < 0.0 { 1.0 } else { -1.0 };
            return Ok(Val::Vec((0..n.len()).map(|k| n[k] * sign).collect()));
        }
        "reflect" if nargs == 2 => {
            let (i, n) = (args[0].floats(), args[1].floats());
            let d: f64 = (0..i.len()).map(|k| i[k] * n.get(k).unwrap_or(&0.0)).sum();
            return Ok(Val::Vec(
                (0..i.len())
                    .map(|k| i[k] - 2.0 * d * n.get(k).unwrap_or(&0.0))
                    .collect(),
            ));
        }
        "refract" if nargs == 3 => {
            let (i, n) = (args[0].floats(), args[1].floats());
            let eta = args[2].as_f64();
            let d: f64 = (0..i.len()).map(|k| i[k] * n.get(k).unwrap_or(&0.0)).sum();
            let k = 1.0 - eta * eta * (1.0 - d * d);
            if k < 0.0 {
                return Ok(Val::Vec(vec![0.0; i.len()]));
            }
            return Ok(Val::Vec(
                (0..i.len())
                    .map(|j| eta * i[j] - (eta * d + k.sqrt()) * n.get(j).unwrap_or(&0.0))
                    .collect(),
            ));
        }
        _ => {}
    }

    // ---- matrix functions ----
    match name {
        "matrixCompMult" if nargs == 2 => {
            let (x, y) = (args[0].floats(), args[1].floats());
            let n = x.len().max(y.len());
            let mut out = Vec::with_capacity(n);
            for i in 0..n {
                out.push(x.get(i).copied().unwrap_or(0.0) * y.get(i).copied().unwrap_or(0.0));
            }
            return Ok(Val::Mat(out));
        }
        "outerProduct" if nargs == 2 => {
            let (c, r) = (args[0].floats(), args[1].floats());
            let n = c.len();
            let mut out = vec![0.0; n * n];
            for col in 0..n {
                for row in 0..n {
                    out[col * n + row] = c[col] * r[row];
                }
            }
            return Ok(Val::Mat(out));
        }
        "transpose" if nargs == 1 => {
            let m = args[0].floats();
            let n = (m.len() as f64).sqrt() as usize;
            let mut out = vec![0.0; n * n];
            for c in 0..n {
                for r in 0..n {
                    out[r * n + c] = m[c * n + r];
                }
            }
            return Ok(Val::Mat(out));
        }
        "determinant" if nargs == 1 => return Ok(Val::Float(mat_det(&args[0].floats()))),
        "inverse" if nargs == 1 => {
            let m = args[0].floats();
            return match mat_inverse(&m) {
                Some(inv) => Ok(Val::Mat(inv)),
                None => Ok(Val::Mat(vec![0.0; m.len()])),
            };
        }
        _ => {}
    }

    // ---- relational / logical ----
    match name {
        "lessThan" => return Ok(relational(&args, |a, b| a < b)),
        "lessThanEqual" => return Ok(relational(&args, |a, b| a <= b)),
        "greaterThan" => return Ok(relational(&args, |a, b| a > b)),
        "greaterThanEqual" => return Ok(relational(&args, |a, b| a >= b)),
        "equal" => return Ok(relational(&args, |a, b| a == b)),
        "notEqual" => return Ok(relational(&args, |a, b| a != b)),
        "any" if nargs == 1 => return Ok(Val::Bool(args[0].bools().iter().any(|b| *b))),
        "all" if nargs == 1 => return Ok(Val::Bool(args[0].bools().iter().all(|b| *b))),
        "not" if nargs == 1 => {
            let b = args[0].bools();
            if b.len() == 1 {
                return Ok(Val::Bool(!b[0]));
            }
            return Ok(Val::BVec(b.iter().map(|x| !x).collect()));
        }
        _ => {}
    }

    Err(format!("glsl: unknown builtin `{name}`"))
}
