//! GLSL ES subset AST (KYVELIX-W88A).
//!
//! Covers the surface real pages and WPT tests actually use: declarations
//! with qualifiers, the ES 1.00/3.00 builtin function set, swizzles,
//! constructors, member access, indexing, arithmetic/comparison/logical
//! operators, selection, assignment ops, `if`/`for`/`while`/`do-while`,
//! `return`, `break`, `continue`, `discard`, function definitions and
//! calls (user + builtin), and `#version`/`precision`/`#extension` pragmas.

/// A GLSL type. Vectors/matrices carry their dimension so the interpreter
/// can validate constructor arity and swizzle length.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ty {
    Void,
    Bool,
    Int,
    Float,
    Vec2,
    Vec3,
    Vec4,
    IVec2,
    IVec3,
    IVec4,
    /// ES 3.00 unsigned-integer scalar / vectors. Stored as `Val::Int` /
    /// `Val::IVec` (see `value.rs`): the 32-bit wrap-around semantics of
    /// `uint` are NOT modelled, values are plain i64.
    Uint,
    UVec2,
    UVec3,
    UVec4,
    BVec2,
    BVec3,
    BVec4,
    Mat2,
    Mat3,
    Mat4,
    Sampler2D,
    SamplerCube,
    /// ES 3.00 integer samplers (`texelFetch` returns ivec4 / uvec4).
    ISampler2D,
    USampler2D,
}

impl std::fmt::Display for Ty {
    /// GLSL source spelling (`vec3`, `mat4`, …) for error messages.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            Ty::Void => "void",
            Ty::Bool => "bool",
            Ty::Int => "int",
            Ty::Float => "float",
            Ty::Vec2 => "vec2",
            Ty::Vec3 => "vec3",
            Ty::Vec4 => "vec4",
            Ty::IVec2 => "ivec2",
            Ty::IVec3 => "ivec3",
            Ty::IVec4 => "ivec4",
            Ty::Uint => "uint",
            Ty::UVec2 => "uvec2",
            Ty::UVec3 => "uvec3",
            Ty::UVec4 => "uvec4",
            Ty::BVec2 => "bvec2",
            Ty::BVec3 => "bvec3",
            Ty::BVec4 => "bvec4",
            Ty::Mat2 => "mat2",
            Ty::Mat3 => "mat3",
            Ty::Mat4 => "mat4",
            Ty::Sampler2D => "sampler2D",
            Ty::SamplerCube => "samplerCube",
            Ty::ISampler2D => "isampler2D",
            Ty::USampler2D => "usampler2D",
        };
        f.write_str(s)
    }
}

impl Ty {
    pub fn is_vec(self) -> bool {
        matches!(
            self,
            Ty::Vec2
                | Ty::Vec3
                | Ty::Vec4
                | Ty::IVec2
                | Ty::IVec3
                | Ty::IVec4
                | Ty::UVec2
                | Ty::UVec3
                | Ty::UVec4
                | Ty::BVec2
                | Ty::BVec3
                | Ty::BVec4
        )
    }
    pub fn is_scalar(self) -> bool {
        matches!(self, Ty::Bool | Ty::Int | Ty::Float | Ty::Uint)
    }
    /// Component count for vectors/matrices; 1 for scalars, 0 otherwise.
    pub fn components(self) -> usize {
        match self {
            Ty::Vec2 | Ty::IVec2 | Ty::UVec2 | Ty::BVec2 | Ty::Mat2 => 2,
            Ty::Vec3 | Ty::IVec3 | Ty::UVec3 | Ty::BVec3 | Ty::Mat3 => 3,
            Ty::Vec4 | Ty::IVec4 | Ty::UVec4 | Ty::BVec4 | Ty::Mat4 => 4,
            Ty::Bool | Ty::Int | Ty::Float | Ty::Uint => 1,
            _ => 0,
        }
    }
    pub fn is_matrix(self) -> bool {
        matches!(self, Ty::Mat2 | Ty::Mat3 | Ty::Mat4)
    }
    pub fn base_scalar(self) -> Ty {
        match self {
            Ty::Bool | Ty::BVec2 | Ty::BVec3 | Ty::BVec4 => Ty::Bool,
            Ty::Int | Ty::IVec2 | Ty::IVec3 | Ty::IVec4 => Ty::Int,
            // `uint` runs on the integer paths (bit ops, integer builtins).
            Ty::Uint | Ty::UVec2 | Ty::UVec3 | Ty::UVec4 => Ty::Int,
            _ => Ty::Float,
        }
    }
    /// True for the ES 3.00 integer samplers (`texelFetch` yields ints).
    pub fn is_int_sampler(self) -> bool {
        matches!(self, Ty::ISampler2D | Ty::USampler2D)
    }
}

/// Shader stage a source is compiled for. The parser needs it because ES
/// 3.00 reuses `in`/`out` for both stages (`in` is an attribute in the
/// vertex stage and a varying in the fragment stage).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    Vertex,
    Fragment,
}

/// Storage qualifier of a declaration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Qual {
    #[default]
    None,
    /// `attribute` (vertex stage only).
    Attribute,
    /// `uniform`.
    Uniform,
    /// `varying` (vertex: out, fragment: in).
    Varying,
    /// `const`.
    Const,
}

#[derive(Debug, Clone)]
pub struct Param {
    pub name: String,
    pub ty: Ty,
}

#[derive(Debug, Clone)]
pub enum Expr {
    FloatLit(f64),
    IntLit(i64),
    BoolLit(bool),
    /// Bare identifier — variable, parameter, or (in a call position) a
    /// function name.
    Ident(String),
    /// `e.x` / `e.xy` / `e[i]` — component access.
    Member(Box<Expr>, String),
    Index(Box<Expr>, Box<Expr>),
    Call(String, Vec<Expr>),
    Unary(UnOp, Box<Expr>),
    Binary(BinOp, Box<Expr>, Box<Expr>),
    Ternary(Box<Expr>, Box<Expr>, Box<Expr>),
    Assign(Box<Expr>, Box<Expr>),
    /// `a op= b` — desugared by the interpreter.
    AssignOp(BinOp, Box<Expr>, Box<Expr>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnOp {
    Neg,
    Not,
    BitNot,
    /// `++x` / `--x`.
    PreInc,
    PreDec,
    /// `x++` / `x--` (evaluates to the OLD value).
    PostInc,
    PostDec,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinOp {
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Lt,
    Gt,
    Le,
    Ge,
    Eq,
    Ne,
    And,
    Or,
    Xor,
    Shl,
    Shr,
    BitAnd,
    BitOr,
}

#[derive(Debug, Clone)]
pub enum Stmt {
    /// `precision (low|medium|high) (int|float);` etc. — no runtime effect.
    Precision,
    Decl(Qual, Ty, Vec<(String, Option<Expr>)>),
    Expr(Expr),
    If(Expr, Box<Stmt>, Option<Box<Stmt>>),
    For(Option<Box<Stmt>>, Option<Expr>, Option<Expr>, Box<Stmt>),
    While(Expr, Box<Stmt>),
    DoWhile(Box<Stmt>, Expr),
    Return(Option<Expr>),
    Break,
    Continue,
    Discard,
    Block(Vec<Stmt>),
    /// Empty statement (`;`).
    Nop,
}

#[derive(Debug, Clone)]
pub struct FunctionDef {
    pub ret: Ty,
    pub name: String,
    pub params: Vec<Param>,
    pub body: Vec<Stmt>,
}

#[derive(Debug, Clone, Default)]
pub struct Shader {
    /// `#version 300 es` present.
    pub is_es3: bool,
    pub functions: Vec<FunctionDef>,
    /// Global declarations (uniforms/attributes/varyings/consts/vars).
    pub globals: Vec<Stmt>,
    /// ES 3.00 fragment-stage output variable (`out vec4 fragColor;`),
    /// when the shader declares one. ES 1.00 shaders write `gl_FragColor`.
    pub frag_out: Option<String>,
    /// Explicit `layout(location = N)` bindings recorded while parsing, so
    /// the linker can honour them instead of falling back to declaration
    /// order (ES 3.00 shaders commonly pin attribute locations).
    pub attrib_locations: std::collections::HashMap<String, i32>,
}
