//! Runtime values for the GLSL interpreter (KYVELIX-W88A).

use super::ast::Ty;

/// A GLSL value. Scalars and vectors are stored flat; matrices are
/// COLUMN-major (GL convention), so `m[i]` is column `i` and `m[i][j]` is
/// row `j` of column `i`.
#[derive(Debug, Clone)]
pub enum Val {
    Bool(bool),
    Int(i64),
    Float(f64),
    /// Flat component storage for vecN/ivecN/bvecN (length == Ty::components).
    Vec(Vec<f64>),
    /// Flat storage for bool vectors.
    BVec(Vec<bool>),
    /// Flat storage for int vectors.
    IVec(Vec<i64>),
    /// Column-major matrix, `cols * cols` floats.
    Mat(Vec<f64>),
    /// Opaque sampler handle (index into the context's texture table).
    Sampler(u32),
}

impl Val {
    pub fn ty(&self) -> Ty {
        match self {
            Val::Bool(_) => Ty::Bool,
            Val::Int(_) => Ty::Int,
            Val::Float(_) => Ty::Float,
            Val::Vec(v) => match v.len() {
                2 => Ty::Vec2,
                3 => Ty::Vec3,
                _ => Ty::Vec4,
            },
            Val::BVec(v) => match v.len() {
                2 => Ty::BVec2,
                3 => Ty::BVec3,
                _ => Ty::BVec4,
            },
            Val::IVec(v) => match v.len() {
                2 => Ty::IVec2,
                3 => Ty::IVec3,
                _ => Ty::IVec4,
            },
            Val::Mat(m) => match (m.len() as f64).sqrt() as usize {
                2 => Ty::Mat2,
                3 => Ty::Mat3,
                _ => Ty::Mat4,
            },
            Val::Sampler(_) => Ty::Sampler2D,
        }
    }

    pub fn as_f64(&self) -> f64 {
        match self {
            Val::Bool(b) => {
                if *b {
                    1.0
                } else {
                    0.0
                }
            }
            Val::Int(i) => *i as f64,
            Val::Float(f) => *f,
            Val::Vec(v) => v.first().copied().unwrap_or(0.0),
            Val::IVec(v) => v.first().copied().unwrap_or(0) as f64,
            Val::BVec(v) => {
                if v.first().copied().unwrap_or(false) {
                    1.0
                } else {
                    0.0
                }
            }
            Val::Mat(m) => m.first().copied().unwrap_or(0.0),
            Val::Sampler(_) => 0.0,
        }
    }

    pub fn as_i64(&self) -> i64 {
        match self {
            Val::Bool(b) => *b as i64,
            Val::Int(i) => *i,
            Val::Float(f) => f.round() as i64,
            Val::Vec(v) => v.first().copied().unwrap_or(0.0).round() as i64,
            Val::IVec(v) => v.first().copied().unwrap_or(0),
            Val::BVec(v) => *v.first().unwrap_or(&false) as i64,
            Val::Mat(m) => m.first().copied().unwrap_or(0.0).round() as i64,
            Val::Sampler(_) => 0,
        }
    }

    pub fn as_bool(&self) -> bool {
        match self {
            Val::Bool(b) => *b,
            Val::Int(i) => *i != 0,
            Val::Float(f) => *f != 0.0,
            Val::Vec(v) => v.first().copied().unwrap_or(0.0) != 0.0,
            Val::IVec(v) => v.first().copied().unwrap_or(0) != 0,
            Val::BVec(v) => v.first().copied().unwrap_or(false),
            Val::Mat(m) => m.first().copied().unwrap_or(0.0) != 0.0,
            Val::Sampler(_) => false,
        }
    }

    /// Float components (for vecN / matN / scalars).
    pub fn floats(&self) -> Vec<f64> {
        match self {
            Val::Bool(b) => vec![if *b { 1.0 } else { 0.0 }],
            Val::Int(i) => vec![*i as f64],
            Val::Float(f) => vec![*f],
            Val::Vec(v) => v.clone(),
            Val::IVec(v) => v.iter().map(|x| *x as f64).collect(),
            Val::BVec(v) => v.iter().map(|x| if *x { 1.0 } else { 0.0 }).collect(),
            Val::Mat(m) => m.clone(),
            Val::Sampler(_) => vec![0.0],
        }
    }

    /// Int components (for ivecN / scalars).
    pub fn ints(&self) -> Vec<i64> {
        match self {
            Val::Bool(b) => vec![*b as i64],
            Val::Int(i) => vec![*i],
            Val::Float(f) => vec![f.round() as i64],
            Val::Vec(v) => v.iter().map(|x| x.round() as i64).collect(),
            Val::IVec(v) => v.clone(),
            Val::BVec(v) => v.iter().map(|x| *x as i64).collect(),
            Val::Mat(m) => m.iter().map(|x| x.round() as i64).collect(),
            Val::Sampler(_) => vec![0],
        }
    }

    /// Bool components (for bvecN / scalars).
    pub fn bools(&self) -> Vec<bool> {
        match self {
            Val::Bool(b) => vec![*b],
            Val::Int(i) => vec![*i != 0],
            Val::Float(f) => vec![*f != 0.0],
            Val::Vec(v) => v.iter().map(|x| *x != 0.0).collect(),
            Val::IVec(v) => v.iter().map(|x| *x != 0).collect(),
            Val::BVec(v) => v.clone(),
            Val::Mat(m) => m.iter().map(|x| *x != 0.0).collect(),
            Val::Sampler(_) => vec![false],
        }
    }

    pub fn zero(ty: Ty) -> Val {
        match ty {
            Ty::Bool => Val::Bool(false),
            Ty::Int => Val::Int(0),
            Ty::Float => Val::Float(0.0),
            Ty::Vec2 | Ty::Vec3 | Ty::Vec4 => Val::Vec(vec![0.0; ty.components()]),
            Ty::IVec2 | Ty::IVec3 | Ty::IVec4 => Val::IVec(vec![0; ty.components()]),
            Ty::Uint => Val::Int(0),
            Ty::UVec2 | Ty::UVec3 | Ty::UVec4 => Val::IVec(vec![0; ty.components()]),
            Ty::BVec2 | Ty::BVec3 | Ty::BVec4 => Val::BVec(vec![false; ty.components()]),
            Ty::Mat2 | Ty::Mat3 | Ty::Mat4 => {
                Val::Mat(vec![0.0; ty.components() * ty.components()])
            }
            Ty::Void | Ty::Sampler2D | Ty::SamplerCube | Ty::ISampler2D | Ty::USampler2D => {
                Val::Float(0.0)
            }
        }
    }

    /// Coerce to `ty` using GLSL conversion rules (truncating float→int,
    /// nonzero→true). Vector widening follows constructor semantics: missing
    /// components are 0, except `w`, which becomes 1 (`vec4(vec3)`).
    pub fn coerce_to(self, ty: Ty) -> Val {
        if ty == self.ty() {
            return self;
        }
        match ty {
            Ty::Bool => Val::Bool(self.as_bool()),
            Ty::Int => Val::Int(self.as_i64()),
            Ty::Uint => Val::Int(self.as_i64()),
            Ty::Float => Val::Float(self.as_f64()),
            Ty::Vec2 | Ty::Vec3 | Ty::Vec4 => {
                let f = self.floats();
                let n = ty.components();
                let out: Vec<f64> = (0..n)
                    .map(|i| match f.get(i) {
                        Some(x) => *x,
                        // `vec4(vec3)` fills w with 1, everything else 0.
                        None if i == 3 && f.len() == 3 => 1.0,
                        None => f.last().copied().unwrap_or(0.0),
                    })
                    .collect();
                Val::Vec(out)
            }
            Ty::IVec2 | Ty::IVec3 | Ty::IVec4 => {
                let f = self.ints();
                let n = ty.components();
                let out: Vec<i64> = (0..n)
                    .map(|i| f.get(i).copied().unwrap_or(*f.last().unwrap_or(&0)))
                    .collect();
                Val::IVec(out)
            }
            // `uvecN` shares `Val::IVec` storage with `ivecN` (no u32 wrap).
            Ty::UVec2 | Ty::UVec3 | Ty::UVec4 => {
                let f = self.ints();
                let n = ty.components();
                let out: Vec<i64> = (0..n)
                    .map(|i| f.get(i).copied().unwrap_or(*f.last().unwrap_or(&0)))
                    .collect();
                Val::IVec(out)
            }
            // Samplers are opaque handles: pass the value through.
            Ty::Sampler2D | Ty::SamplerCube | Ty::ISampler2D | Ty::USampler2D => self,
            Ty::BVec2 | Ty::BVec3 | Ty::BVec4 => {
                let f = self.bools();
                let n = ty.components();
                let out: Vec<bool> = (0..n)
                    .map(|i| f.get(i).copied().unwrap_or(*f.last().unwrap_or(&false)))
                    .collect();
                Val::BVec(out)
            }
            _ => self,
        }
    }
}
