//! Software GL context — state machine + rasterizer (KYVELIX-W88A).
//!
//! One `GlContext` is a WebGL drawing buffer plus the object/binding state a
//! page drives through the prelude's `WebGLRenderingContext`. The JS surface
//! calls the single host fn `__kyvelix_gl(op, json)`; [`GlManager`] fans the
//! op out to the right context. [`crate::glsl`] supplies the shader front-end
//! and interpreter; this module supplies everything else: buffer / texture /
//! program objects, attribute assembly, primitive assembly, the viewport
//! transform, a barycentric rasterizer with perspective-correct varyings, and
//! the fixed-function tests (scissor, stencil, depth, blend, cull).
//!
//! Budgets: every draw is capped at [`MAX_VERTS_PER_DRAW`] vertices and
//! [`MAX_FRAGS_PER_DRAW`] fragments so one pathological `drawArrays` cannot
//! become an OOM or an unbounded CPU burn. The interpreter's own step budget
//! (`glsl::interp::MAX_STEPS`) bounds each shader invocation.
//!
//! Known limitations (probe-grade, not a GPU): no frustum clipping (a
//! primitive with any vertex at `w <= 0` is dropped), no mipmaps, no
//! compressed textures, framebuffer depth attachments are tracked but not
//! allocated, and array uniforms (`uniform vec4 u[4];`) are rejected by the
//! GLSL front-end.

use std::collections::HashMap;

use serde_json::{json, Value};

use crate::gl::b64;
use crate::gl::texture::Texture;
use crate::glsl::ast::{Qual, Shader, Stage, Stmt, Ty};
use crate::glsl::value::Val;
use crate::glsl::Interp;

// ---- GL enums used by the state machine ----
/// Context generation. `V1` is the ES 2.00 surface and stays byte-identical
/// to the pre-WebGL2 engine; `V2` adds the ES 3.00 entry points (VAOs,
/// instanced draws, integer samplers, `#version 300 es` reporting).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum GlVersion {
    /// WebGL 1.0 / GLSL ES 1.00.
    #[default]
    V1,
    /// WebGL 2.0 / GLSL ES 3.00.
    V2,
}

impl GlVersion {
    /// The `getParameter(VERSION)` string a context reports.
    pub fn version_string(self) -> &'static str {
        match self {
            GlVersion::V1 => "WebGL 1.0 (OpenGL ES 2.0 Chromium)",
            GlVersion::V2 => "WebGL 2.0 (OpenGL ES 3.0 Chromium)",
        }
    }
    /// The `getParameter(SHADING_LANGUAGE_VERSION)` string.
    pub fn glsl_version_string(self) -> &'static str {
        match self {
            GlVersion::V1 => "WebGL GLSL ES 1.0 (OpenGL ES GLSL ES 1.0 Chromium)",
            GlVersion::V2 => "WebGL GLSL ES 3.0 (OpenGL ES GLSL ES 3.0 Chromium)",
        }
    }
}

pub const NO_ERROR: u32 = 0;
pub const INVALID_ENUM: u32 = 0x0500;
pub const INVALID_VALUE: u32 = 0x0501;
pub const INVALID_OPERATION: u32 = 0x0502;
pub const INVALID_FRAMEBUFFER_OPERATION: u32 = 0x0506;
pub const OUT_OF_MEMORY: u32 = 0x0505;

pub const ARRAY_BUFFER: u32 = 0x8892;
pub const ELEMENT_ARRAY_BUFFER: u32 = 0x8893;

pub const COMPILE_STATUS: u32 = 0x8B81;
pub const LINK_STATUS: u32 = 0x8B82;
pub const VALIDATE_STATUS: u32 = 0x8B83;
pub const DELETE_STATUS: u32 = 0x8B80;
pub const ATTACHED_SHADERS: u32 = 0x8B85;
pub const ACTIVE_ATTRIBUTES: u32 = 0x8B89;
pub const ACTIVE_UNIFORMS: u32 = 0x8B86;

pub const VERTEX_SHADER: u32 = 0x8B31;
pub const FRAGMENT_SHADER: u32 = 0x8B30;

pub const FLOAT: u32 = 0x1406;
pub const INT: u32 = 0x1404;
pub const UNSIGNED_BYTE: u32 = 0x1401;
pub const BYTE: u32 = 0x1400;
pub const UNSIGNED_SHORT: u32 = 0x1403;
pub const SHORT: u32 = 0x1402;
pub const UNSIGNED_INT: u32 = 0x1405;

pub const POINTS: u32 = 0x0000;
pub const LINES: u32 = 0x0001;
pub const LINE_LOOP: u32 = 0x0002;
pub const LINE_STRIP: u32 = 0x0003;
pub const TRIANGLES: u32 = 0x0004;
pub const TRIANGLE_STRIP: u32 = 0x0005;
pub const TRIANGLE_FAN: u32 = 0x0006;

pub const DEPTH_TEST: u32 = 0x0B71;
pub const BLEND: u32 = 0x0BE2;
pub const SCISSOR_TEST: u32 = 0x0C11;
pub const CULL_FACE: u32 = 0x0B44;
pub const STENCIL_TEST: u32 = 0x0B90;
pub const DITHER: u32 = 0x0BD0;

pub const NEVER: u32 = 0x0200;
pub const LESS: u32 = 0x0201;
pub const EQUAL: u32 = 0x0202;
pub const LEQUAL: u32 = 0x0203;
pub const GREATER: u32 = 0x0204;
pub const NOTEQUAL: u32 = 0x0205;
pub const GEQUAL: u32 = 0x0206;
pub const ALWAYS: u32 = 0x0207;

pub const ZERO: u32 = 0;
pub const ONE: u32 = 1;
pub const SRC_COLOR: u32 = 0x0300;
pub const ONE_MINUS_SRC_COLOR: u32 = 0x0301;
pub const DST_COLOR: u32 = 0x0306;
pub const ONE_MINUS_DST_COLOR: u32 = 0x0307;
pub const SRC_ALPHA: u32 = 0x0302;
pub const ONE_MINUS_SRC_ALPHA: u32 = 0x0303;
pub const DST_ALPHA: u32 = 0x0304;
pub const ONE_MINUS_DST_ALPHA: u32 = 0x0305;
pub const CONSTANT_COLOR: u32 = 0x8001;
pub const ONE_MINUS_CONSTANT_COLOR: u32 = 0x8002;
pub const CONSTANT_ALPHA: u32 = 0x8003;
pub const ONE_MINUS_CONSTANT_ALPHA: u32 = 0x8004;
pub const SRC_ALPHA_SATURATE: u32 = 0x0308;

pub const FUNC_ADD: u32 = 0x8006;
pub const FUNC_SUBTRACT: u32 = 0x800A;
pub const FUNC_REVERSE_SUBTRACT: u32 = 0x800B;
pub const MIN: u32 = 0x8007;
pub const MAX: u32 = 0x8008;

pub const KEEP: u32 = 0x1E00;
pub const STENCIL_REPLACE: u32 = 0x1E01;
pub const INCR: u32 = 0x1E02;
pub const DECR: u32 = 0x1E03;
pub const INVERT: u32 = 0x150A;
pub const ZERO_STENCIL: u32 = 0;

pub const FRONT: u32 = 0x0404;
pub const BACK: u32 = 0x0405;
pub const CCW: u32 = 0x0901;
pub const CW: u32 = 0x0900;

pub const COLOR_BUFFER_BIT: u32 = 0x4000;
pub const DEPTH_BUFFER_BIT: u32 = 0x0100;
pub const STENCIL_BUFFER_BIT: u32 = 0x0400;

pub const RGBA: u32 = 0x1908;
pub const FRAMEBUFFER: u32 = 0x8D40;
pub const RENDERBUFFER: u32 = 0x8D41;
pub const TEXTURE_2D: u32 = 0x0DE1;
pub const TEXTURE_CUBE_MAP: u32 = 0x8513;
pub const TEXTURE0: u32 = 0x84C0;

pub const FRAMEBUFFER_COMPLETE: u32 = 0x8CD5;
pub const FRAMEBUFFER_INCOMPLETE_ATTACHMENT: u32 = 0x8CD6;

pub const TEXTURE_MAG_FILTER: u32 = 0x2800;
pub const TEXTURE_MIN_FILTER: u32 = 0x2801;
pub const TEXTURE_WRAP_S: u32 = 0x2802;
pub const TEXTURE_WRAP_T: u32 = 0x2803;
/// Filter / wrap values shared by `texParameteri` and `samplerParameteri`.
pub const NEAREST: u32 = 0x2600;
pub const LINEAR: u32 = 0x2601;
pub const CLAMP_TO_EDGE: u32 = 0x812F;

pub const UNPACK_FLIP_Y_WEBGL: u32 = 0x9240;
pub const UNPACK_PREMULTIPLY_ALPHA_WEBGL: u32 = 0x9241;

pub const BUFFER_SIZE: u32 = 0x8764;
pub const FRAMEBUFFER_ATTACHMENT_OBJECT_TYPE: u32 = 0x8CD0;
pub const FRAMEBUFFER_ATTACHMENT_OBJECT_NAME: u32 = 0x8CD1;

// ---- WebGL 2.0 (GL ES 3.0) enums ----
/// `getParameter` limits only a V2 context answers.
pub const MAX_3D_TEXTURE_SIZE: u32 = 0x8073;
pub const MAX_ARRAY_TEXTURE_LAYERS: u32 = 0x88FF;
pub const MAX_COLOR_ATTACHMENTS: u32 = 0x8CDF;
pub const MAX_DRAW_BUFFERS: u32 = 0x8824;
pub const MAX_ELEMENTS_VERTICES: u32 = 0x80E8;
pub const MAX_ELEMENTS_INDICES: u32 = 0x80E9;
pub const MAX_TEXTURE_LOD_BIAS: u32 = 0x84FD;
pub const MIN_PROGRAM_TEXEL_OFFSET: u32 = 0x8904;
pub const MAX_PROGRAM_TEXEL_OFFSET: u32 = 0x8905;
pub const MAX_VARYING_COMPONENTS: u32 = 0x8B4B;
pub const MAX_VERTEX_UNIFORM_COMPONENTS: u32 = 0x8B4A;
pub const MAX_VERTEX_OUTPUT_COMPONENTS: u32 = 0x9122;
pub const MAX_FRAGMENT_INPUT_COMPONENTS: u32 = 0x9125;
pub const MAX_SAMPLES: u32 = 0x8D57;
/// `drawBuffers` "no output" token.
pub const NONE: u32 = 0x0000;
/// First MRT colour attachment (`COLOR_ATTACHMENT0 + i` for i in 0..16).
pub const COLOR_ATTACHMENT0: u32 = 0x8CE0;
/// Second MRT colour attachment.
pub const COLOR_ATTACHMENT1: u32 = 0x8CE1;
/// Last MRT colour attachment.
pub const COLOR_ATTACHMENT15: u32 = 0x8CEF;
/// ES 3.00 sized / integer internal formats accepted by `texImage2D`.
pub const R8: u32 = 0x8229;
pub const RG8: u32 = 0x822B;
pub const R8I: u32 = 0x8231;
pub const R8UI: u32 = 0x8232;
pub const R32I: u32 = 0x8235;
pub const R32UI: u32 = 0x8236;
pub const RG8I: u32 = 0x8237;
pub const RG8UI: u32 = 0x8238;
pub const RGBA8: u32 = 0x8058;
pub const RGBA8I: u32 = 0x8D8E;
pub const RGBA8UI: u32 = 0x8D7C;
pub const RED_INTEGER: u32 = 0x8D94;
pub const RG_INTEGER: u32 = 0x8228;
pub const RGB_INTEGER: u32 = 0x8D98;
pub const RGBA_INTEGER: u32 = 0x8D99;

// ---- WebGL 2.0 (GL ES 3.0) enums: uniform buffer objects ----
pub const UNIFORM_BUFFER: u32 = 0x8A11;
pub const UNIFORM_BUFFER_BINDING: u32 = 0x8A28;
pub const UNIFORM_BUFFER_START: u32 = 0x8A29;
pub const UNIFORM_BUFFER_SIZE: u32 = 0x8A2A;
pub const MAX_VERTEX_UNIFORM_BLOCKS: u32 = 0x8A2B;
pub const MAX_FRAGMENT_UNIFORM_BLOCKS: u32 = 0x8A2D;
pub const MAX_COMBINED_UNIFORM_BLOCKS: u32 = 0x8A2E;
pub const MAX_UNIFORM_BUFFER_BINDINGS: u32 = 0x8A2F;
pub const MAX_UNIFORM_BLOCK_SIZE: u32 = 0x8A30;
pub const UNIFORM_BLOCK_BINDING: u32 = 0x8A3F;
pub const UNIFORM_BLOCK_DATA_SIZE: u32 = 0x8A40;
pub const UNIFORM_BLOCK_ACTIVE_UNIFORMS: u32 = 0x8A42;
pub const UNIFORM_BLOCK_ACTIVE_UNIFORM_INDICES: u32 = 0x8A43;
pub const UNIFORM_BLOCK_REFERENCED_BY_VERTEX_SHADER: u32 = 0x8A44;
pub const UNIFORM_BLOCK_REFERENCED_BY_FRAGMENT_SHADER: u32 = 0x8A46;
pub const UNIFORM_BUFFER_OFFSET_ALIGNMENT: u32 = 0x8A34;
/// Sync-object wait timeouts (0 = no server-side timeout is modelled).
pub const MAX_CLIENT_WAIT_TIMEOUT_WEBGL: u32 = 0x911F;
pub const MAX_SERVER_WAIT_TIMEOUT: u32 = 0x911E;
/// The "no such index" answer for `getUniformBlockIndex` / `getUniformIndices`.
pub const INVALID_INDEX: u32 = 0xFFFF_FFFF;

// ---- WebGL 2.0 (GL ES 3.0) enums: transform feedback ----
pub const TRANSFORM_FEEDBACK: u32 = 0x8E22;
pub const TRANSFORM_FEEDBACK_BUFFER: u32 = 0x8C8C;
pub const TRANSFORM_FEEDBACK_BUFFER_MODE: u32 = 0x8C7F;
pub const TRANSFORM_FEEDBACK_BUFFER_START: u32 = 0x8C84;
pub const TRANSFORM_FEEDBACK_BUFFER_SIZE: u32 = 0x8C85;
pub const TRANSFORM_FEEDBACK_BUFFER_BINDING: u32 = 0x8C8F;
pub const TRANSFORM_FEEDBACK_PAUSED: u32 = 0x8E23;
pub const TRANSFORM_FEEDBACK_ACTIVE: u32 = 0x8E24;
pub const TRANSFORM_FEEDBACK_PRIMITIVES_WRITTEN: u32 = 0x8C88;
pub const MAX_TRANSFORM_FEEDBACK_SEPARATE_ATTRIBS: u32 = 0x8C8B;
pub const MAX_TRANSFORM_FEEDBACK_SEPARATE_COMPONENTS: u32 = 0x8C80;
pub const MAX_TRANSFORM_FEEDBACK_INTERLEAVED_COMPONENTS: u32 = 0x8C8A;
pub const INTERLEAVED_ATTRIBS: u32 = 0x8C8C;
pub const SEPARATE_ATTRIBS: u32 = 0x8C8D;

// ---- WebGL 2.0 (GL ES 3.0) enums: query objects ----
pub const ANY_SAMPLES_PASSED: u32 = 0x8C2F;
pub const ANY_SAMPLES_PASSED_CONSERVATIVE: u32 = 0x8D6A;
pub const CURRENT_QUERY: u32 = 0x8865;
pub const QUERY_RESULT: u32 = 0x8866;
pub const QUERY_RESULT_AVAILABLE: u32 = 0x8867;

// ---- WebGL 2.0 (GL ES 3.0) enums: sync objects ----
pub const SYNC_CONDITION: u32 = 0x9113;
pub const SYNC_STATUS: u32 = 0x9114;
pub const SYNC_FLAGS: u32 = 0x9115;
pub const SYNC_GPU_COMMANDS_COMPLETE: u32 = 0x9117;
pub const ALREADY_SIGNALED: u32 = 0x911A;
pub const TIMEOUT_EXPIRED: u32 = 0x911B;
pub const CONDITION_SATISFIED: u32 = 0x911C;
pub const WAIT_FAILED: u32 = 0x911D;
pub const SYNC_FLUSH_COMMANDS_BIT: u32 = 0x0000_0001;

// ---- WebGL 2.0 (GL ES 3.0) enums: sampler objects ----
pub const SAMPLER_BINDING: u32 = 0x8919;

// ---- WebGL 2.0 (GL ES 3.0) enums: texture params shared with samplers ----
pub const TEXTURE_COMPARE_MODE: u32 = 0x884C;
pub const TEXTURE_COMPARE_FUNC: u32 = 0x884D;
pub const COMPARE_REF_TO_TEXTURE: u32 = 0x884E;
pub const TEXTURE_MIN_LOD: u32 = 0x813A;
pub const TEXTURE_MAX_LOD: u32 = 0x813B;
pub const TEXTURE_WRAP_R: u32 = 0x8072;

/// `getInternalformatParameter(SAMPLES)` pname (also `getParameter(SAMPLES)`).
pub const SAMPLES: u32 = 0x80A9;

/// Texture units (GL ES 2.0 guarantees 8; 32 covers every desktop driver).
pub const MAX_UNITS: usize = 32;
/// Vertex attribute slots (GL ES 2.0 guarantees 8; 16 is the WebGL floor).
pub const MAX_ATTRIBS: usize = 16;
/// Vertices processed per draw call.
pub const MAX_VERTS_PER_DRAW: u64 = 1 << 20;
/// Fragments shaded per draw call.
pub const MAX_FRAGS_PER_DRAW: u64 = 1 << 20;
/// Largest drawing-buffer dimension.
pub const MAX_DIM: u32 = 4096;
/// Largest drawing-buffer area (4M px ≈ 16 MB colour + 16 MB depth).
pub const MAX_PIXELS: u64 = 4_194_304;
/// Uniform-buffer binding points (WebGL 2.0 guarantees ≥ 24).
pub const MAX_UBO_BINDINGS: usize = 24;
/// Transform-feedback separate-attribute buffers (WebGL 2.0 guarantees ≥ 4).
pub const MAX_TF_BUFFERS: usize = 4;
/// KYVELIX-W553A: largest number of live contexts one [`GlManager`] retains.
pub const MAX_CONTEXTS: usize = 64;
/// Largest total drawing-buffer/object bytes retained across all contexts
/// in one [`GlManager`] (128 MiB). Oldest contexts are evicted first.
pub const MAX_CONTEXT_BYTES: usize = 128 * 1024 * 1024;
/// Per-context object-table caps (oldest object evicted on overflow).
pub const MAX_OBJECTS: usize = 1024;
/// Per-context texture / buffer table caps.
pub const MAX_TEXTURES: usize = 512;
pub const MAX_BUFFERS: usize = 512;
/// Largest single buffer upload accepted (32 MiB).
pub const MAX_BUFFER_BYTES: usize = 32 * 1024 * 1024;
/// Largest total texture + buffer bytes retained by one context (128 MiB).
pub const MAX_RESOURCE_BYTES: usize = 128 * 1024 * 1024;

// ---------- JSON arg helpers ----------

fn arg_i(a: &Value, k: &str, d: i64) -> i64 {
    a.get(k).and_then(|v| v.as_i64()).unwrap_or(d)
}
fn arg_u(a: &Value, k: &str, d: u32) -> u32 {
    a.get(k)
        .and_then(|v| v.as_u64())
        .map(|v| v as u32)
        .unwrap_or(d)
}
fn arg_f(a: &Value, k: &str, d: f64) -> f64 {
    a.get(k).and_then(|v| v.as_f64()).unwrap_or(d)
}
fn arg_b(a: &Value, k: &str, d: bool) -> bool {
    a.get(k).and_then(|v| v.as_bool()).unwrap_or(d)
}
fn arg_str(a: &Value, k: &str) -> String {
    a.get(k).and_then(|v| v.as_str()).unwrap_or("").to_string()
}
fn arg_fvec(a: &Value, k: &str) -> Vec<f64> {
    a.get(k)
        .and_then(|v| v.as_array())
        .map(|a| a.iter().map(|x| x.as_f64().unwrap_or(0.0)).collect())
        .unwrap_or_default()
}
fn arg_ivec(a: &Value, k: &str) -> Vec<i64> {
    a.get(k)
        .and_then(|v| v.as_array())
        .map(|a| a.iter().map(|x| x.as_i64().unwrap_or(0)).collect())
        .unwrap_or_default()
}
fn arg_strvec(a: &Value, k: &str) -> Vec<String> {
    a.get(k)
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .map(|x| x.as_str().unwrap_or("").to_string())
                .collect()
        })
        .unwrap_or_default()
}
fn arg_b64(a: &Value, k: &str) -> Vec<u8> {
    a.get(k)
        .and_then(|v| v.as_str())
        .map(b64::decode)
        .unwrap_or_default()
}
/// Height — the JS surface spells it `height`, the GL spelling `h` is
/// accepted too.
fn arg_h(a: &Value, d: i64) -> i64 {
    a.get("h")
        .or_else(|| a.get("height"))
        .and_then(|v| v.as_i64())
        .unwrap_or(d)
}

// ---------- object tables ----------

/// A VBO/EBO. `data` is the raw byte payload; interpretation is the attrib
/// pointer's job.
#[derive(Clone, Default)]
struct BufferObj {
    data: Vec<u8>,
}

/// A compiled-or-not shader stage.
#[derive(Clone, Default)]
struct ShaderObj {
    stage: Option<Stage>,
    src: String,
    compiled: bool,
    log: String,
    shader: Option<Shader>,
}

/// A uniform value. Arrays are flat; matrices are column-major (GL order).
#[derive(Clone, Debug)]
enum UVal {
    I(i64),
    F(f64),
    Is(Vec<i64>),
    Fs(Vec<f64>),
}

impl UVal {
    fn first_f(&self) -> f64 {
        match self {
            UVal::F(f) => *f,
            UVal::I(i) => *i as f64,
            UVal::Fs(v) => v.first().copied().unwrap_or(0.0),
            UVal::Is(v) => v.first().copied().unwrap_or(0) as f64,
        }
    }
    fn first_i(&self) -> i64 {
        match self {
            UVal::I(i) => *i,
            UVal::F(f) => *f as i64,
            UVal::Is(v) => v.first().copied().unwrap_or(0),
            UVal::Fs(v) => v.first().copied().unwrap_or(0.0) as i64,
        }
    }
    fn floats(&self) -> Vec<f64> {
        match self {
            UVal::Fs(v) => v.clone(),
            UVal::Is(v) => v.iter().map(|x| *x as f64).collect(),
            UVal::F(f) => vec![*f],
            UVal::I(i) => vec![*i as f64],
        }
    }
}

/// A linked (or link-attempted) program object.
#[derive(Clone, Default)]
struct Program {
    shaders: Vec<u32>,
    vs: Option<Shader>,
    fs: Option<Shader>,
    /// Vertex attributes: (name, type, location).
    attribs: Vec<(String, Ty, i32)>,
    /// Active uniforms in declaration order (vertex stage first).
    uniforms: Vec<(String, Ty)>,
    /// Vertex-stage varyings (ES1 `varying`, ES3 `out`).
    vs_varyings: Vec<(String, Ty)>,
    /// Fragment-stage varying inputs (excludes the ES3 `out`).
    fs_varyings: Vec<(String, Ty)>,
    uniform_vals: HashMap<String, UVal>,
    uniform_locs: HashMap<String, u32>,
    /// Explicit `bindAttribLocation` bindings (name → index), applied at
    /// link time; they override declaration order but not an in-source
    /// `layout(location = N)`.
    attrib_binds: HashMap<String, i32>,
    /// Uniform-block binding points (block index → binding point), set by
    /// `uniformBlockBinding`.
    block_bindings: HashMap<u32, u32>,
    linked: bool,
    log: String,
}

/// Vertex attribute array configuration.
#[derive(Clone, Copy)]
struct AttribState {
    enabled: bool,
    buffer: Option<u32>,
    size: u8,
    ty: u32,
    normalized: bool,
    stride: u32,
    offset: u64,
    /// ES 3.00 instancing divisor: 0 = per-vertex, N = advance once every
    /// N instances.
    divisor: u32,
}

impl Default for AttribState {
    fn default() -> Self {
        AttribState {
            enabled: false,
            buffer: None,
            size: 4,
            ty: FLOAT,
            normalized: false,
            stride: 0,
            offset: 0,
            divisor: 0,
        }
    }
}

impl AttribState {
    fn type_size(&self) -> u64 {
        match self.ty {
            BYTE | UNSIGNED_BYTE => 1,
            SHORT | UNSIGNED_SHORT => 2,
            INT | UNSIGNED_INT | FLOAT => 4,
            _ => 4,
        }
    }
}

/// A framebuffer object's attachment set.
#[derive(Clone, Default)]
struct Framebuffer {
    color_tex: Option<u32>,
    depth_tex: Option<u32>,
    depth_rb: Option<u32>,
    stencil_rb: Option<u32>,
}

/// A renderbuffer object.
#[derive(Clone, Default)]
struct Renderbuffer {
    internalformat: u32,
    width: u32,
    height: u32,
}

/// A query object (occlusion / primitive query). The software rasterizer
/// does not run a real occlusion counter, so `result` is a synthetic
/// "samples passed" value (1) once the query has been ended; `done` gates
/// `QUERY_RESULT_AVAILABLE`.
#[derive(Clone, Default)]
struct QueryObj {
    target: u32,
    active: bool,
    done: bool,
    result: i64,
}

/// A fence sync object. A software rasterizer signals every fence
/// immediately, so `signaled` is always true once created.
#[derive(Clone, Copy, Default)]
struct SyncObj {
    condition: u32,
    signaled: bool,
}

/// A sampler object's parameter set (supersedes the bound texture's own
/// sampling state on the units the sampler is bound to).
#[derive(Clone)]
struct SamplerObj {
    min_filter: u32,
    mag_filter: u32,
    wrap_s: u32,
    wrap_t: u32,
    wrap_r: u32,
    min_lod: f64,
    max_lod: f64,
    compare_mode: u32,
    compare_func: u32,
}

impl Default for SamplerObj {
    fn default() -> Self {
        SamplerObj {
            min_filter: 0x2702, // NEAREST_MIPMAP_LINEAR
            mag_filter: 0x2601, // LINEAR
            wrap_s: 0x2901,     // REPEAT
            wrap_t: 0x2901,     // REPEAT
            wrap_r: 0x2901,     // REPEAT
            min_lod: -1000.0,
            max_lod: 1000.0,
            compare_mode: 0, // NONE
            compare_func: LEQUAL,
        }
    }
}

// ---------- uniform-block introspection (source-level) ----------
//
// The GLSL front-end has no `uniform Name { ... }` grammar, so uniform-block
// introspection is a textual scan of the attached shader sources. That is
// enough for the answers detectors compare (`getUniformBlockIndex`,
// `getActiveUniformBlockParameter`, `getUniformIndices`) and never touches
// the interpreter.

/// One member of a uniform block.
#[derive(Clone)]
struct BlockMember {
    name: String,
    ty: Ty,
}

/// A uniform block found by scanning shader source.
#[derive(Clone)]
struct BlockInfo {
    /// Block name — the identifier after `uniform`.
    name: String,
    /// Instance name for `uniform B { ... } inst;` (`None` for the
    /// non-instanced `uniform B { ... };` form).
    instance: Option<String>,
    members: Vec<BlockMember>,
    stage: Stage,
}

/// Blank out `//` and `/* */` comments, preserving byte offsets and newlines
/// so the block scanner never trips over commented-out declarations.
fn strip_comments(src: &str) -> String {
    let b = src.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(b.len());
    let mut i = 0usize;
    while i < b.len() {
        if b[i] == b'/' && i + 1 < b.len() && b[i + 1] == b'/' {
            while i < b.len() && b[i] != b'\n' {
                out.push(b' ');
                i += 1;
            }
        } else if b[i] == b'/' && i + 1 < b.len() && b[i + 1] == b'*' {
            out.push(b' ');
            out.push(b' ');
            i += 2;
            while i < b.len() {
                if b[i] == b'*' && i + 1 < b.len() && b[i + 1] == b'/' {
                    out.push(b' ');
                    out.push(b' ');
                    i += 2;
                    break;
                }
                out.push(if b[i] == b'\n' { b'\n' } else { b' ' });
                i += 1;
            }
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    // Only ASCII comment bytes were replaced by ASCII spaces; every other
    // byte was copied verbatim, so the result is still valid UTF-8.
    String::from_utf8(out).unwrap_or_default()
}

fn is_ident_byte(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_'
}

/// Read one identifier starting at `*i` (leading whitespace skipped).
fn read_ident(b: &[u8], i: &mut usize) -> Option<String> {
    while *i < b.len() && (b[*i] as char).is_ascii_whitespace() {
        *i += 1;
    }
    let start = *i;
    while *i < b.len() && is_ident_byte(b[*i]) {
        *i += 1;
    }
    if *i > start {
        Some(String::from_utf8_lossy(&b[start..*i]).into_owned())
    } else {
        None
    }
}

/// Map a GLSL type name onto the front-end's `Ty` (matNxM collapse onto the
/// square matrix of the same column count).
fn ty_from_name(s: &str) -> Option<Ty> {
    Some(match s {
        "float" => Ty::Float,
        "int" => Ty::Int,
        "uint" => Ty::Uint,
        "bool" => Ty::Bool,
        "vec2" => Ty::Vec2,
        "vec3" => Ty::Vec3,
        "vec4" => Ty::Vec4,
        "ivec2" => Ty::IVec2,
        "ivec3" => Ty::IVec3,
        "ivec4" => Ty::IVec4,
        "uvec2" => Ty::UVec2,
        "uvec3" => Ty::UVec3,
        "uvec4" => Ty::UVec4,
        "bvec2" => Ty::BVec2,
        "bvec3" => Ty::BVec3,
        "bvec4" => Ty::BVec4,
        "mat2" | "mat2x2" | "mat2x3" | "mat2x4" => Ty::Mat2,
        "mat3" | "mat3x3" | "mat3x2" | "mat3x4" => Ty::Mat3,
        "mat4" | "mat4x4" | "mat4x2" | "mat4x3" => Ty::Mat4,
        _ => return None,
    })
}

/// Parse the `{ ... }` body of a uniform block into its members.
fn parse_block_members(body: &str) -> Vec<BlockMember> {
    let mut out: Vec<BlockMember> = Vec::new();
    for decl in body.split(';') {
        let mut it = decl.split_whitespace();
        let ty_name = match it.next() {
            Some(x) => x,
            None => continue,
        };
        let ty = match ty_from_name(ty_name) {
            Some(t) => t,
            None => continue,
        };
        // Declarators may be comma-separated and may carry an array size
        // (`a[2]`); only the leading identifier of each is the name.
        let joined = it.collect::<Vec<_>>().join(" ");
        for part in joined.split(',') {
            let name: String = part
                .trim()
                .chars()
                .take_while(|c| c.is_alphanumeric() || *c == '_')
                .collect();
            if name.is_empty() {
                continue;
            }
            out.push(BlockMember { name, ty });
        }
    }
    out
}

/// Scan one shader source for uniform blocks.
fn scan_blocks(src: &str, stage: Stage) -> Vec<BlockInfo> {
    let clean = strip_comments(src);
    let b = clean.as_bytes();
    let mut out: Vec<BlockInfo> = Vec::new();
    let mut i = 0usize;
    while i < b.len() {
        let at_uniform = b[i] == b'u'
            && (i == 0 || !is_ident_byte(b[i - 1]))
            && clean[i..].starts_with("uniform")
            && (i + 7 >= b.len() || !is_ident_byte(b[i + 7]));
        if !at_uniform {
            i += 1;
            continue;
        }
        let mut j = i + 7;
        let name = match read_ident(b, &mut j) {
            Some(n) => n,
            None => {
                i += 7;
                continue;
            }
        };
        while j < b.len() && (b[j] as char).is_ascii_whitespace() {
            j += 1;
        }
        if j >= b.len() || b[j] != b'{' {
            // A plain `uniform sampler2D x;` declaration, not a block.
            i = j.max(i + 7);
            continue;
        }
        // Find the matching close brace.
        let body_start = j + 1;
        let mut depth = 1usize;
        let mut k = body_start;
        while k < b.len() {
            match b[k] {
                b'{' => depth += 1,
                b'}' => {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
                _ => {}
            }
            k += 1;
        }
        if depth != 0 {
            break; // unbalanced source — stop scanning
        }
        let members = parse_block_members(&clean[body_start..k]);
        let mut m = k + 1;
        let instance = read_ident(b, &mut m);
        out.push(BlockInfo {
            name,
            instance,
            members,
            stage,
        });
        i = m.max(k + 1);
    }
    out
}

/// std140 byte size of a uniform block (vec3 / mat3 round up to 16-byte
/// strides, matching the desktop-GL answers detectors compare against).
fn std140_block_size(b: &BlockInfo) -> u64 {
    let mut off = 0u64;
    for m in &b.members {
        let sz = match m.ty {
            Ty::Float | Ty::Int | Ty::Uint | Ty::Bool => 4,
            Ty::Vec2 | Ty::IVec2 | Ty::UVec2 | Ty::BVec2 => 8,
            Ty::Vec3 | Ty::IVec3 | Ty::UVec3 | Ty::BVec3 => 16,
            Ty::Vec4 | Ty::IVec4 | Ty::UVec4 | Ty::BVec4 => 16,
            Ty::Mat2 => 32,
            Ty::Mat3 => 48,
            Ty::Mat4 => 64,
            _ => 16,
        };
        off = ((off + 15) & !15) + sz;
    }
    (off + 15) & !15
}

/// Vertex-array-object state. GL folds the attribute-array table and the
/// ELEMENT_ARRAY_BUFFER binding into the VAO (the ARRAY_BUFFER binding is
/// NOT part of it, matching the spec).
#[derive(Clone)]
struct VaoState {
    attribs: [AttribState; MAX_ATTRIBS],
    element_buffer: u32,
}

impl Default for VaoState {
    fn default() -> Self {
        VaoState {
            attribs: [AttribState::default(); MAX_ATTRIBS],
            element_buffer: 0,
        }
    }
}

/// Where a draw/read resolves its pixel storage.
enum Target {
    /// The context's own drawing buffer.
    Default,
    /// A framebuffer's colour texture (id).
    Texture(u32),
    /// An incomplete framebuffer — draws are dropped.
    Scratch,
}

/// A rasterization target: colour (RGBA8, row 0 == GL y 0 == bottom) plus
/// optional depth/stencil planes.
struct Surface {
    w: u32,
    h: u32,
    color: Vec<u8>,
    depth: Option<Vec<f32>>,
    stencil: Option<Vec<u8>>,
}

/// One WebGL context: drawing buffer + full object/binding state.
pub struct GlContext {
    version: GlVersion,
    width: u32,
    height: u32,
    color: Vec<u8>,
    depth: Option<Vec<f32>>,
    stencil: Option<Vec<u8>>,

    clear_color: [f64; 4],
    clear_depth: f64,
    clear_stencil: i32,

    viewport: [i32; 4],
    scissor: [i32; 4],

    depth_test: bool,
    depth_func: u32,
    depth_mask: bool,
    blend: bool,
    blend_src_rgb: u32,
    blend_dst_rgb: u32,
    blend_src_a: u32,
    blend_dst_a: u32,
    blend_eq_rgb: u32,
    blend_eq_a: u32,
    blend_color: [f64; 4],
    stencil_test: bool,
    stencil_func: u32,
    stencil_ref: i32,
    stencil_mask: u32,
    stencil_fail: u32,
    stencil_zfail: u32,
    stencil_zpass: u32,
    stencil_wmask: u32,
    scissor_test: bool,
    cull: bool,
    cull_mode: u32,
    front_face: u32,

    buffers: HashMap<u32, BufferObj>,
    shaders: HashMap<u32, ShaderObj>,
    programs: HashMap<u32, Program>,
    textures: HashMap<u32, Texture>,
    framebuffers: HashMap<u32, Framebuffer>,
    renderbuffers: HashMap<u32, Renderbuffer>,
    /// WebGL 2.0 vertex array objects (id != 0); id 0 is the default VAO,
    /// held in `default_vao`.
    vaos: HashMap<u32, VaoState>,
    default_vao: VaoState,
    bound_vao: u32,
    next_id: u32,

    bound_array_buffer: u32,
    bound_element_buffer: u32,
    active_unit: u32,
    bound_tex: [u32; MAX_UNITS],
    bound_fb: u32,
    bound_rb: u32,
    current_program: u32,
    attribs: [AttribState; MAX_ATTRIBS],
    generic_attrib: [[f64; 4]; MAX_ATTRIBS],

    flip_y: bool,
    premultiply: bool,
    line_width: f64,
    error: u32,

    /// WebGL 2.0 query objects (occlusion / primitive queries).
    queries: HashMap<u32, QueryObj>,
    /// The active query per target (`beginQuery` set it; `getQuery`
    /// CURRENT_QUERY reads it back).
    active_query: HashMap<u32, u32>,
    /// WebGL 2.0 fence sync objects.
    syncs: HashMap<u32, SyncObj>,
    /// WebGL 2.0 sampler objects.
    samplers: HashMap<u32, SamplerObj>,
    /// Sampler bound to each texture unit (0 = none).
    bound_samplers: [u32; MAX_UNITS],
    /// Indexed uniform-buffer bindings: (buffer id, offset, size).
    ubo_bindings: [Option<(u32, u64, u64)>; MAX_UBO_BINDINGS],
    /// Indexed transform-feedback buffer bindings.
    tf_bindings: [Option<(u32, u64, u64)>; MAX_TF_BUFFERS],
    /// MRT draw-buffer list (COLOR_ATTACHMENT enums / NONE).
    draw_bufs: Vec<u32>,
    /// Bound transform-feedback object (0 = default).
    bound_tf: u32,
    /// Transform-feedback objects (id != 0).
    tfs: HashMap<u32, ()>,
}

impl GlContext {
    /// A context with a `w` x `h` drawing buffer (clamped to
    /// [`MAX_DIM`] / [`MAX_PIXELS`]). WebGL 1.0 (ES 2.00) generation.
    pub fn new(w: u32, h: u32) -> Self {
        Self::with_version(w, h, GlVersion::V1)
    }

    /// A WebGL 2.0 (ES 3.00) context: same rasterizer, plus VAOs, instanced
    /// draws, integer samplers and the ES 3.00 `getParameter` strings.
    pub fn new_v2(w: u32, h: u32) -> Self {
        Self::with_version(w, h, GlVersion::V2)
    }

    fn with_version(w: u32, h: u32, version: GlVersion) -> Self {
        let (w, h) = clamp_dims(w, h);
        let mut ctx = GlContext {
            version,
            width: w,
            height: h,
            color: vec![0u8; (w as u64 * h as u64 * 4) as usize],
            depth: None,
            stencil: None,
            clear_color: [0.0, 0.0, 0.0, 0.0],
            clear_depth: 1.0,
            clear_stencil: 0,
            viewport: [0, 0, w as i32, h as i32],
            scissor: [0, 0, w as i32, h as i32],
            depth_test: false,
            depth_func: LESS,
            depth_mask: true,
            blend: false,
            blend_src_rgb: SRC_ALPHA,
            blend_dst_rgb: ONE_MINUS_SRC_ALPHA,
            blend_src_a: SRC_ALPHA,
            blend_dst_a: ONE_MINUS_SRC_ALPHA,
            blend_eq_rgb: FUNC_ADD,
            blend_eq_a: FUNC_ADD,
            blend_color: [0.0, 0.0, 0.0, 0.0],
            stencil_test: false,
            stencil_func: ALWAYS,
            stencil_ref: 0,
            stencil_mask: 0xFFFF_FFFF,
            stencil_fail: KEEP,
            stencil_zfail: KEEP,
            stencil_zpass: KEEP,
            stencil_wmask: 0xFFFF_FFFF,
            scissor_test: false,
            cull: false,
            cull_mode: BACK,
            front_face: CCW,
            buffers: HashMap::new(),
            shaders: HashMap::new(),
            programs: HashMap::new(),
            textures: HashMap::new(),
            framebuffers: HashMap::new(),
            renderbuffers: HashMap::new(),
            vaos: HashMap::new(),
            default_vao: VaoState::default(),
            bound_vao: 0,
            next_id: 1,
            bound_array_buffer: 0,
            bound_element_buffer: 0,
            active_unit: 0,
            bound_tex: [0; MAX_UNITS],
            bound_fb: 0,
            bound_rb: 0,
            current_program: 0,
            attribs: [AttribState::default(); MAX_ATTRIBS],
            generic_attrib: [[0.0, 0.0, 0.0, 1.0]; MAX_ATTRIBS],
            flip_y: false,
            premultiply: false,
            line_width: 1.0,
            error: NO_ERROR,
            queries: HashMap::new(),
            active_query: HashMap::new(),
            syncs: HashMap::new(),
            samplers: HashMap::new(),
            bound_samplers: [0; MAX_UNITS],
            ubo_bindings: [None; MAX_UBO_BINDINGS],
            tf_bindings: [None; MAX_TF_BUFFERS],
            draw_bufs: vec![0x8CE0], // COLOR_ATTACHMENT0
            bound_tf: 0,
            tfs: HashMap::new(),
        };
        ctx.error = NO_ERROR;
        ctx
    }

    pub fn width(&self) -> u32 {
        self.width
    }
    pub fn height(&self) -> u32 {
        self.height
    }

    /// Exact bytes held by the drawing buffer + depth/stencil planes.
    pub fn memory_bytes(&self) -> usize {
        self.color.len()
            + self.depth.as_ref().map_or(0, |d| d.len() * 4)
            + self.stencil.as_ref().map_or(0, |s| s.len())
    }

    /// Total bytes held by texture + buffer objects.
    pub fn resource_bytes(&self) -> usize {
        self.textures.values().map(|t| t.data.len()).sum::<usize>()
            + self.buffers.values().map(|b| b.data.len()).sum::<usize>()
    }

    /// Object-table sizes (buffers, textures, programs, misc) for bounds tests.
    pub fn object_counts(&self) -> (usize, usize, usize) {
        (self.buffers.len(), self.textures.len(), self.programs.len())
    }
    /// The context generation (`V1` = WebGL 1.0, `V2` = WebGL 2.0).
    pub fn version(&self) -> GlVersion {
        self.version
    }

    fn err(&mut self, e: u32) {
        // GL keeps the FIRST error until it is queried.
        if self.error == NO_ERROR {
            self.error = e;
        }
    }

    /// Gate an ES 3.00 entry point: a WebGL 1.0 context has no such method,
    /// so the call is an `INVALID_OPERATION`. Returns true on a V2 context.
    fn require_v2(&mut self) -> bool {
        if self.version != GlVersion::V2 {
            self.err(INVALID_OPERATION);
            false
        } else {
            true
        }
    }

    /// Uniform blocks of a program, in shader-attachment order (vertex stage
    /// first), discovered by scanning the attached shader sources.
    fn scan_blocks(&self, prog: u32) -> Vec<BlockInfo> {
        let mut out: Vec<BlockInfo> = Vec::new();
        if let Some(p) = self.programs.get(&prog) {
            for sid in &p.shaders {
                if let Some(sh) = self.shaders.get(sid) {
                    if let Some(stage) = sh.stage {
                        out.extend(scan_blocks(&sh.src, stage));
                    }
                }
            }
        }
        out
    }

    /// The program's active-uniform index space: plain uniforms in
    /// declaration order, then every uniform-block member (block order,
    /// member order). `getUniformIndices` addresses this list.
    fn active_uniform_names(&self, prog: u32) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        if let Some(p) = self.programs.get(&prog) {
            for (n, _) in &p.uniforms {
                out.push(n.clone());
            }
        }
        for b in self.scan_blocks(prog) {
            for m in b.members {
                out.push(m.name);
            }
        }
        out
    }

    fn alloc_id(&mut self) -> u32 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    fn cur_program(&self) -> Option<&Program> {
        if self.current_program == 0 {
            return None;
        }
        self.programs.get(&self.current_program)
    }

    /// Snapshot of the 32 sampler units (sentinel for unbound units) — the
    /// interpreter reads textures through this slice.
    fn texture_snapshot(&self) -> Vec<Texture> {
        let mut out = Vec::with_capacity(MAX_UNITS);
        for u in 0..MAX_UNITS {
            let id = self.bound_tex[u];
            match if id == 0 {
                None
            } else {
                self.textures.get(&id)
            } {
                Some(t) if t.is_complete() => out.push(t.clone()),
                _ => out.push(Texture::sentinel()),
            }
        }
        out
    }

    /// Move the active pixel storage into an owned [`Surface`].
    fn take_surface(&mut self) -> (Surface, Target) {
        if self.bound_fb != 0 {
            let tex = self
                .framebuffers
                .get(&self.bound_fb)
                .and_then(|fb| fb.color_tex)
                .filter(|id| *id != 0);
            if let Some(id) = tex {
                if let Some(t) = self.textures.get_mut(&id) {
                    let surf = Surface {
                        w: t.width,
                        h: t.height,
                        color: std::mem::take(&mut t.data),
                        depth: None,
                        stencil: None,
                    };
                    return (surf, Target::Texture(id));
                }
            }
            // Incomplete FBO: render into a throwaway 1x1 surface.
            return (
                Surface {
                    w: 1,
                    h: 1,
                    color: vec![0, 0, 0, 0],
                    depth: None,
                    stencil: None,
                },
                Target::Scratch,
            );
        }
        let surf = Surface {
            w: self.width,
            h: self.height,
            color: std::mem::take(&mut self.color),
            depth: std::mem::take(&mut self.depth),
            stencil: std::mem::take(&mut self.stencil),
        };
        (surf, Target::Default)
    }

    /// Write a surface back where it came from.
    fn put_surface(&mut self, surf: Surface, target: Target) {
        match target {
            Target::Default => {
                self.color = surf.color;
                self.depth = surf.depth;
                self.stencil = surf.stencil;
            }
            Target::Texture(id) => {
                if let Some(t) = self.textures.get_mut(&id) {
                    if t.width == surf.w && t.height == surf.h {
                        t.data = surf.color;
                    }
                }
            }
            Target::Scratch => {}
        }
    }

    fn ensure_depth(&mut self) {
        if self.depth.is_none() {
            self.depth = Some(vec![
                1.0f32;
                (self.width as u64 * self.height as u64) as usize
            ]);
        }
    }

    fn ensure_stencil(&mut self) {
        if self.stencil.is_none() {
            self.stencil = Some(vec![0u8; (self.width as u64 * self.height as u64) as usize]);
        }
    }

    /// Snapshot the live attribute table + element binding into the VAO
    /// that is currently bound.
    fn save_vao(&mut self) {
        let st = VaoState {
            attribs: self.attribs,
            element_buffer: self.bound_element_buffer,
        };
        if self.bound_vao == 0 {
            self.default_vao = st;
        } else if let Some(v) = self.vaos.get_mut(&self.bound_vao) {
            *v = st;
        }
    }

    /// Restore the attribute table + element binding of the bound VAO.
    fn load_vao(&mut self) {
        let st: &VaoState = if self.bound_vao == 0 {
            &self.default_vao
        } else {
            match self.vaos.get(&self.bound_vao) {
                Some(v) => v,
                None => &self.default_vao,
            }
        };
        self.attribs = st.attribs;
        self.bound_element_buffer = st.element_buffer;
    }
}

impl GlContext {
    /// Dispatch one host-fn op. `a` is the JSON payload; the return value is
    /// whatever the JS surface needs (handles as `{"id": N}`, bulk data as
    /// base64, errors as the `getError` code).
    pub fn call(&mut self, op: &str, a: &Value) -> Value {
        match op {
            // ---- lifecycle ----
            "resize" => {
                let (w, h) = clamp_dims(arg_u(a, "w", self.width), arg_u(a, "h", self.height));
                if w != self.width || h != self.height {
                    self.width = w;
                    self.height = h;
                    self.color = vec![0u8; (w as u64 * h as u64 * 4) as usize];
                    self.depth = None;
                    self.stencil = None;
                    self.viewport = [0, 0, w as i32, h as i32];
                    self.scissor = [0, 0, w as i32, h as i32];
                }
                Value::Null
            }
            "delete" => {
                let id = arg_u(a, "id", 0);
                if id != 0 {
                    match arg_str(a, "kind").as_str() {
                        "buffer" => {
                            self.buffers.remove(&id);
                            // GL unbinds a deleted buffer from every VAO's
                            // element binding and attribute array.
                            if self.bound_element_buffer == id {
                                self.bound_element_buffer = 0;
                            }
                            if self.bound_array_buffer == id {
                                self.bound_array_buffer = 0;
                            }
                            for st in self.attribs.iter_mut() {
                                if st.buffer == Some(id) {
                                    st.buffer = None;
                                    st.enabled = false;
                                }
                            }
                            for v in self.vaos.values_mut() {
                                if v.element_buffer == id {
                                    v.element_buffer = 0;
                                }
                                for st in v.attribs.iter_mut() {
                                    if st.buffer == Some(id) {
                                        st.buffer = None;
                                        st.enabled = false;
                                    }
                                }
                            }
                        }
                        "shader" => {
                            self.shaders.remove(&id);
                        }
                        "program" => {
                            self.programs.remove(&id);
                            if self.current_program == id {
                                self.current_program = 0;
                            }
                        }
                        "texture" => {
                            self.textures.remove(&id);
                            for u in self.bound_tex.iter_mut() {
                                if *u == id {
                                    *u = 0;
                                }
                            }
                        }
                        "framebuffer" => {
                            self.framebuffers.remove(&id);
                            if self.bound_fb == id {
                                self.bound_fb = 0;
                            }
                        }
                        "renderbuffer" => {
                            self.renderbuffers.remove(&id);
                            if self.bound_rb == id {
                                self.bound_rb = 0;
                            }
                        }
                        _ => self.err(INVALID_ENUM),
                    }
                }
                Value::Null
            }

            // ---- binding ----
            "bindBuffer" => {
                let target = arg_u(a, "target", 0);
                let id = arg_u(a, "id", 0);
                match target {
                    ARRAY_BUFFER => self.bound_array_buffer = id,
                    ELEMENT_ARRAY_BUFFER => self.bound_element_buffer = id,
                    _ => self.err(INVALID_ENUM),
                }
                Value::Null
            }
            "bindTexture" => {
                let target = arg_u(a, "target", 0);
                let id = arg_u(a, "id", 0);
                if target != TEXTURE_2D && target != TEXTURE_CUBE_MAP {
                    self.err(INVALID_ENUM);
                    return Value::Null;
                }
                if id != 0 && !self.textures.contains_key(&id) {
                    self.err(INVALID_OPERATION);
                    return Value::Null;
                }
                self.bound_tex[self.active_unit as usize % MAX_UNITS] = id;
                Value::Null
            }
            "activeTexture" => {
                let unit = arg_u(a, "unit", TEXTURE0);
                if unit < TEXTURE0 || unit >= TEXTURE0 + MAX_UNITS as u32 {
                    self.err(INVALID_ENUM);
                    return Value::Null;
                }
                self.active_unit = unit - TEXTURE0;
                Value::Null
            }
            "bindFramebuffer" => {
                let id = arg_u(a, "id", 0);
                if id != 0 && !self.framebuffers.contains_key(&id) {
                    self.err(INVALID_OPERATION);
                    return Value::Null;
                }
                self.bound_fb = id;
                Value::Null
            }
            "bindRenderbuffer" => {
                let id = arg_u(a, "id", 0);
                if id != 0 && !self.renderbuffers.contains_key(&id) {
                    self.err(INVALID_OPERATION);
                    return Value::Null;
                }
                self.bound_rb = id;
                Value::Null
            }
            "useProgram" => {
                let id = arg_u(a, "id", 0);
                if id != 0 && !self.programs.contains_key(&id) {
                    self.err(INVALID_OPERATION);
                    return Value::Null;
                }
                self.current_program = id;
                Value::Null
            }

            // ---- buffers ----
            "bufferData" => {
                let target = arg_u(a, "target", 0);
                let data = arg_b64(a, "data");
                let slot = match target {
                    ARRAY_BUFFER => Some(&mut self.bound_array_buffer),
                    ELEMENT_ARRAY_BUFFER => Some(&mut self.bound_element_buffer),
                    _ => None,
                };
                match slot {
                    Some(b) => {
                        let id = *b;
                        if id == 0 {
                            self.err(INVALID_OPERATION);
                        } else if self.buffers.contains_key(&id) {
                            let old = self
                                .buffers
                                .get(&id)
                                .map(|buf| buf.data.len())
                                .unwrap_or(0);
                            let other = self.resource_bytes().saturating_sub(old);
                            if data.len() > MAX_BUFFER_BYTES
                                || other.saturating_add(data.len()) > MAX_RESOURCE_BYTES
                            {
                                self.err(OUT_OF_MEMORY);
                            } else if let Some(buf) = self.buffers.get_mut(&id) {
                                buf.data = data;
                            }
                        }
                    }
                    None => self.err(INVALID_ENUM),
                }
                Value::Null
            }
            "bufferSubData" => {
                let target = arg_u(a, "target", 0);
                let offset = arg_i(a, "offset", 0).max(0) as usize;
                let data = arg_b64(a, "data");
                let id = match target {
                    ARRAY_BUFFER => self.bound_array_buffer,
                    ELEMENT_ARRAY_BUFFER => self.bound_element_buffer,
                    _ => {
                        self.err(INVALID_ENUM);
                        return Value::Null;
                    }
                };
                if id == 0 {
                    self.err(INVALID_OPERATION);
                    return Value::Null;
                }
                if let Some(buf) = self.buffers.get_mut(&id) {
                    if offset + data.len() <= buf.data.len() {
                        buf.data[offset..offset + data.len()].copy_from_slice(&data);
                    } else {
                        self.err(INVALID_VALUE);
                    }
                }
                Value::Null
            }

            // ---- shaders / programs ----
            "shaderSource" => {
                let id = arg_u(a, "id", 0);
                let src = arg_str(a, "src");
                if let Some(sh) = self.shaders.get_mut(&id) {
                    sh.src = src;
                    sh.compiled = false;
                    sh.shader = None;
                    sh.log.clear();
                } else {
                    self.err(INVALID_VALUE);
                }
                Value::Null
            }
            "compileShader" => {
                let id = arg_u(a, "id", 0);
                let stage = match self.shaders.get(&id) {
                    Some(s) => s.stage,
                    None => {
                        self.err(INVALID_VALUE);
                        return Value::Null;
                    }
                };
                let stage = match stage {
                    Some(s) => s,
                    None => {
                        // shaderSource was never called: nothing to compile.
                        if let Some(sh) = self.shaders.get_mut(&id) {
                            sh.compiled = false;
                            sh.log = "shader source not set".to_string();
                        }
                        return Value::Null;
                    }
                };
                let src = self
                    .shaders
                    .get(&id)
                    .map(|s| s.src.clone())
                    .unwrap_or_default();
                match crate::glsl::compile(&src, stage) {
                    Ok(shader) => {
                        // A `#version 300 es` shader is a compile error in a
                        // WebGL 1.0 context (and vice versa never happens:
                        // ES 1.00 shaders stay valid in a WebGL 2.0 context).
                        if shader.is_es3 && self.version != GlVersion::V2 {
                            if let Some(sh) = self.shaders.get_mut(&id) {
                                sh.shader = None;
                                sh.compiled = false;
                                sh.log = "GLSL ES 3.00 shader in a WebGL 1.0 context".to_string();
                            }
                            return Value::Null;
                        }
                        if let Some(sh) = self.shaders.get_mut(&id) {
                            sh.shader = Some(shader);
                            sh.compiled = true;
                            sh.log.clear();
                        }
                    }
                    Err(e) => {
                        if let Some(sh) = self.shaders.get_mut(&id) {
                            sh.shader = None;
                            sh.compiled = false;
                            sh.log = e;
                        }
                    }
                }
                Value::Null
            }
            "attachShader" => {
                let prog = arg_u(a, "program", 0);
                let sh = arg_u(a, "shader", 0);
                let ok = self.programs.contains_key(&prog) && self.shaders.contains_key(&sh);
                if !ok {
                    self.err(INVALID_VALUE);
                    return Value::Null;
                }
                if let Some(p) = self.programs.get_mut(&prog) {
                    if !p.shaders.contains(&sh) {
                        p.shaders.push(sh);
                    }
                    p.linked = false;
                }
                Value::Null
            }
            "linkProgram" => {
                let id = arg_u(a, "id", 0);
                self.op_link_program(id);
                Value::Null
            }
            "getShaderParameter" => {
                let id = arg_u(a, "id", 0);
                let pname = arg_u(a, "pname", 0);
                let sh = match self.shaders.get(&id) {
                    Some(s) => s,
                    None => return json!(null),
                };
                match pname {
                    COMPILE_STATUS | DELETE_STATUS => json!(sh.compiled),
                    _ => json!(null),
                }
            }
            "getProgramParameter" => {
                let id = arg_u(a, "id", 0);
                let pname = arg_u(a, "pname", 0);
                let p = match self.programs.get(&id) {
                    Some(p) => p,
                    None => return json!(null),
                };
                match pname {
                    LINK_STATUS | VALIDATE_STATUS => json!(p.linked),
                    DELETE_STATUS => json!(false),
                    ATTACHED_SHADERS => json!(p.shaders.len()),
                    ACTIVE_ATTRIBUTES => json!(p.attribs.len()),
                    ACTIVE_UNIFORMS => json!(p.uniforms.len()),
                    _ => json!(null),
                }
            }
            "getShaderInfoLog" => {
                let id = arg_u(a, "id", 0);
                json!(self
                    .shaders
                    .get(&id)
                    .map(|s| s.log.clone())
                    .unwrap_or_default())
            }
            "getProgramInfoLog" => {
                let id = arg_u(a, "id", 0);
                json!(self
                    .programs
                    .get(&id)
                    .map(|p| p.log.clone())
                    .unwrap_or_default())
            }
            "getActiveAttrib" => {
                let prog = arg_u(a, "program", 0);
                let idx = arg_i(a, "index", 0);
                match self.programs.get(&prog) {
                    Some(p) if idx >= 0 && (idx as usize) < p.attribs.len() => {
                        let (name, ty, _loc) = &p.attribs[idx as usize];
                        json!({ "name": name, "size": 1, "type": gl_type_enum(*ty) })
                    }
                    _ => json!(null),
                }
            }
            "getActiveUniform" => {
                let prog = arg_u(a, "program", 0);
                let idx = arg_i(a, "index", 0);
                match self.programs.get(&prog) {
                    Some(p) if idx >= 0 && (idx as usize) < p.uniforms.len() => {
                        let (name, ty) = &p.uniforms[idx as usize];
                        json!({ "name": name, "size": 1, "type": gl_type_enum(*ty) })
                    }
                    _ => json!(null),
                }
            }
            "getUniformLocation" => {
                let prog = arg_u(a, "program", 0);
                let name = arg_str(a, "name");
                let loc = self.programs.get(&prog).and_then(|p| {
                    p.uniform_locs.get(&name).or_else(|| {
                        // "name[0]" addresses element 0 of an array uniform
                        // (or, harmlessly, a non-array uniform). The GLSL
                        // front-end rejects arrays, so only the base-name
                        // fallback can hit; an inactive uniform stays null.
                        name.strip_suffix("[0]")
                            .and_then(|base| p.uniform_locs.get(base))
                    })
                });
                match loc {
                    Some(l) => json!({ "loc": l }),
                    None => json!(null),
                }
            }
            "getAttribLocation" => {
                let prog = arg_u(a, "program", 0);
                let name = arg_str(a, "name");
                let loc = self
                    .programs
                    .get(&prog)
                    .and_then(|p| p.attribs.iter().find(|(n, _, _)| *n == name))
                    .map(|(_, _, l)| *l)
                    .unwrap_or(-1);
                json!(loc)
            }
            "bindAttribLocation" => {
                // Record an explicit attribute binding; it is applied the
                // next time the program is linked (overriding declaration
                // order, but not an in-source layout(location = N)).
                let prog = arg_u(a, "program", 0);
                let index = arg_i(a, "index", 0);
                let name = arg_str(a, "name");
                if !self.programs.contains_key(&prog) {
                    self.err(INVALID_VALUE);
                    return Value::Null;
                }
                if index < 0 || index as usize >= MAX_ATTRIBS {
                    self.err(INVALID_VALUE);
                    return Value::Null;
                }
                if let Some(p) = self.programs.get_mut(&prog) {
                    p.attrib_binds.insert(name, index as i32);
                }
                Value::Null
            }
            "validateProgram" => Value::Null,

            // ---- vertex attributes ----
            "vertexAttribPointer" => {
                let idx = arg_i(a, "index", 0);
                if idx < 0 || idx as usize >= MAX_ATTRIBS {
                    self.err(INVALID_VALUE);
                    return Value::Null;
                }
                let size = arg_u(a, "size", 4).clamp(1, 4) as u8;
                let ty = arg_u(a, "type", FLOAT);
                let normalized = arg_b(a, "normalized", false);
                let stride = arg_u(a, "stride", 0);
                let offset = arg_i(a, "offset", 0).max(0) as u64;
                let buffer = if self.bound_array_buffer == 0 {
                    None
                } else {
                    Some(self.bound_array_buffer)
                };
                self.attribs[idx as usize] = AttribState {
                    enabled: self.attribs[idx as usize].enabled,
                    buffer,
                    size,
                    ty,
                    normalized,
                    stride,
                    offset,
                    divisor: self.attribs[idx as usize].divisor,
                };
                Value::Null
            }
            "vertexAttrib4f" => {
                let idx = arg_i(a, "index", 0);
                if idx < 0 || idx as usize >= MAX_ATTRIBS {
                    self.err(INVALID_VALUE);
                    return Value::Null;
                }
                let v = arg_fvec(a, "v");
                let mut g = [0.0f64; 4];
                g[3] = 1.0;
                for (i, x) in v.iter().take(4).enumerate() {
                    g[i] = *x;
                }
                self.generic_attrib[idx as usize] = g;
                Value::Null
            }
            "enableVertexAttribArray" => {
                let idx = arg_i(a, "index", 0);
                if idx < 0 || idx as usize >= MAX_ATTRIBS {
                    self.err(INVALID_VALUE);
                    return Value::Null;
                }
                self.attribs[idx as usize].enabled = true;
                Value::Null
            }
            "disableVertexAttribArray" => {
                let idx = arg_i(a, "index", 0);
                if idx < 0 || idx as usize >= MAX_ATTRIBS {
                    self.err(INVALID_VALUE);
                    return Value::Null;
                }
                self.attribs[idx as usize].enabled = false;
                Value::Null
            }

            // ---- draws ----
            "drawArrays" => self.op_draw_arrays(a),
            "drawElements" => self.op_draw_elements(a),
            "drawArraysInstanced" => self.op_draw_arrays_instanced(a),
            "drawElementsInstanced" => self.op_draw_elements_instanced(a),

            // ---- vertex array objects (ES 3.00) ----
            "createVertexArray" => {
                cap_map(&mut self.vaos, MAX_OBJECTS);
                let id = self.alloc_id();
                self.vaos.insert(id, VaoState::default());
                json!({ "id": id })
            }
            "bindVertexArray" => {
                let id = arg_u(a, "id", 0);
                if id != 0 && !self.vaos.contains_key(&id) {
                    self.err(INVALID_OPERATION);
                    return Value::Null;
                }
                if id != self.bound_vao {
                    self.save_vao();
                    self.bound_vao = id;
                    self.load_vao();
                }
                Value::Null
            }
            "deleteVertexArray" => {
                let id = arg_u(a, "id", 0);
                if id != 0 {
                    self.vaos.remove(&id);
                    if self.bound_vao == id {
                        self.bound_vao = 0;
                        self.load_vao();
                    }
                }
                Value::Null
            }
            "isVertexArray" => {
                json!(self.vaos.contains_key(&arg_u(a, "id", 0)))
            }
            "vertexAttribDivisor" => {
                let idx = arg_i(a, "index", 0);
                if idx < 0 || idx as usize >= MAX_ATTRIBS {
                    self.err(INVALID_VALUE);
                    return Value::Null;
                }
                self.attribs[idx as usize].divisor = arg_u(a, "divisor", 0);
                Value::Null
            }

            // ---- uniforms ----
            "uniform1i" | "uniform1f" => self.op_uniform_scalar(a),
            "uniform2f" | "uniform3f" | "uniform4f" | "uniform1iv" | "uniform2iv"
            | "uniform3iv" | "uniform4iv" => self.op_uniform_vec(a),
            "uniformMatrix2fv" | "uniformMatrix3fv" | "uniformMatrix4fv" => self.op_uniform_mat(a),

            // ---- textures ----
            "texImage2D" => self.op_tex_image(a, false),
            "texSubImage2D" => self.op_tex_image(a, true),
            "texParameteri" | "texParameterf" => {
                let target = arg_u(a, "target", 0);
                let pname = arg_u(a, "pname", 0);
                let value = arg_i(a, "value", 0) as u32;
                let id = self.bound_tex[self.active_unit as usize % MAX_UNITS];
                if target != TEXTURE_2D {
                    self.err(INVALID_ENUM);
                    return Value::Null;
                }
                if id == 0 {
                    self.err(INVALID_OPERATION);
                    return Value::Null;
                }
                if let Some(t) = self.textures.get_mut(&id) {
                    match pname {
                        TEXTURE_MAG_FILTER => t.mag_filter = value,
                        TEXTURE_MIN_FILTER => t.min_filter = value,
                        TEXTURE_WRAP_S => t.wrap_s = value,
                        TEXTURE_WRAP_T => t.wrap_t = value,
                        _ => {}
                    }
                }
                Value::Null
            }
            "generateMipmap" => Value::Null,
            "compressedTexImage2D" | "compressedTexSubImage2D" => {
                // No compressed-texture support: the upload is a no-op.
                Value::Null
            }

            // ---- queries ----
            "readPixels" => self.op_read_pixels(a),
            "getParameter" => self.op_get_parameter(a),
            "getError" => {
                let e = self.error;
                self.error = NO_ERROR;
                json!(e)
            }
            "isBuffer" => {
                json!(arg_u(a, "id", 0) != 0 && self.buffers.contains_key(&arg_u(a, "id", 0)))
            }
            "isShader" => {
                json!(arg_u(a, "id", 0) != 0 && self.shaders.contains_key(&arg_u(a, "id", 0)))
            }
            "isProgram" => {
                json!(arg_u(a, "id", 0) != 0 && self.programs.contains_key(&arg_u(a, "id", 0)))
            }
            "isTexture" => {
                json!(arg_u(a, "id", 0) != 0 && self.textures.contains_key(&arg_u(a, "id", 0)))
            }
            "isFramebuffer" => {
                json!(arg_u(a, "id", 0) != 0 && self.framebuffers.contains_key(&arg_u(a, "id", 0)))
            }
            "isRenderbuffer" => {
                json!(arg_u(a, "id", 0) != 0 && self.renderbuffers.contains_key(&arg_u(a, "id", 0)))
            }
            "getBufferParameter" => {
                let target = arg_u(a, "target", 0);
                let pname = arg_u(a, "pname", 0);
                let id = match target {
                    ARRAY_BUFFER => self.bound_array_buffer,
                    ELEMENT_ARRAY_BUFFER => self.bound_element_buffer,
                    _ => return json!(null),
                };
                match self.buffers.get(&id) {
                    Some(b) if pname == BUFFER_SIZE => json!(b.data.len()),
                    _ => json!(null),
                }
            }
            "getTexParameter" => {
                let target = arg_u(a, "target", 0);
                let pname = arg_u(a, "pname", 0);
                let id = self.bound_tex[self.active_unit as usize % MAX_UNITS];
                if target != TEXTURE_2D || id == 0 {
                    return json!(null);
                }
                match self.textures.get(&id) {
                    Some(t) => match pname {
                        TEXTURE_MAG_FILTER => json!(t.mag_filter),
                        TEXTURE_MIN_FILTER => json!(t.min_filter),
                        TEXTURE_WRAP_S => json!(t.wrap_s),
                        TEXTURE_WRAP_T => json!(t.wrap_t),
                        _ => json!(null),
                    },
                    None => json!(null),
                }
            }
            "getFramebufferAttachmentParameter" => {
                let target = arg_u(a, "target", 0);
                let attachment = arg_u(a, "attachment", 0);
                let pname = arg_u(a, "pname", 0);
                if target != FRAMEBUFFER {
                    return json!(null);
                }
                let fb = if self.bound_fb == 0 {
                    None
                } else {
                    self.framebuffers.get(&self.bound_fb)
                };
                let obj = fb.and_then(|f| match attachment {
                    0x8CE0 => f.color_tex,
                    _ => f.depth_tex.or(f.depth_rb).or(f.stencil_rb),
                });
                match pname {
                    FRAMEBUFFER_ATTACHMENT_OBJECT_TYPE => json!(match obj {
                        Some(_) => 0x0CD5, // TEXTURE
                        None => 0,
                    }),
                    FRAMEBUFFER_ATTACHMENT_OBJECT_NAME => json!(obj.unwrap_or(0)),
                    _ => json!(null),
                }
            }
            "getRenderbufferParameter" => {
                let target = arg_u(a, "target", 0);
                let pname = arg_u(a, "pname", 0);
                if target != RENDERBUFFER || self.bound_rb == 0 {
                    return json!(null);
                }
                match self.renderbuffers.get(&self.bound_rb) {
                    Some(r) => match pname {
                        0x8D42 => json!(r.width),  // RENDERBUFFER_WIDTH
                        0x8D43 => json!(r.height), // RENDERBUFFER_HEIGHT
                        0x8D44 => json!(r.internalformat),
                        _ => json!(null),
                    },
                    None => json!(null),
                }
            }
            "checkFramebufferStatus" => {
                let target = arg_u(a, "target", 0);
                if target != FRAMEBUFFER {
                    self.err(INVALID_ENUM);
                    return json!(FRAMEBUFFER_INCOMPLETE_ATTACHMENT);
                }
                if self.bound_fb == 0 {
                    return json!(FRAMEBUFFER_COMPLETE);
                }
                let complete = self
                    .framebuffers
                    .get(&self.bound_fb)
                    .map(|f| {
                        f.color_tex.is_some()
                            || f.depth_tex.is_some()
                            || f.depth_rb.is_some()
                            || f.stencil_rb.is_some()
                    })
                    .unwrap_or(false);
                json!(if complete {
                    FRAMEBUFFER_COMPLETE
                } else {
                    FRAMEBUFFER_INCOMPLETE_ATTACHMENT
                })
            }
            "framebufferTexture2D" => {
                let target = arg_u(a, "target", 0);
                let attachment = arg_u(a, "attachment", 0);
                let texture = arg_u(a, "texture", 0);
                if target != FRAMEBUFFER {
                    self.err(INVALID_ENUM);
                    return Value::Null;
                }
                if self.bound_fb == 0 {
                    self.err(INVALID_OPERATION);
                    return Value::Null;
                }
                if let Some(f) = self.framebuffers.get_mut(&self.bound_fb) {
                    match attachment {
                        0x8CE0 => f.color_tex = if texture == 0 { None } else { Some(texture) },
                        _ => f.depth_tex = if texture == 0 { None } else { Some(texture) },
                    }
                }
                Value::Null
            }
            "framebufferRenderbuffer" => {
                let target = arg_u(a, "target", 0);
                let attachment = arg_u(a, "attachment", 0);
                let rb = arg_u(a, "renderbuffer", 0);
                if target != FRAMEBUFFER {
                    self.err(INVALID_ENUM);
                    return Value::Null;
                }
                if self.bound_fb == 0 {
                    self.err(INVALID_OPERATION);
                    return Value::Null;
                }
                if let Some(f) = self.framebuffers.get_mut(&self.bound_fb) {
                    match attachment {
                        0x8CE0 => f.color_tex = None,
                        0x8D00 => f.stencil_rb = if rb == 0 { None } else { Some(rb) },
                        _ => f.depth_rb = if rb == 0 { None } else { Some(rb) },
                    }
                }
                Value::Null
            }
            "renderbufferStorage" => {
                let target = arg_u(a, "target", 0);
                let internalformat = arg_u(a, "internalformat", 0);
                let w = arg_u(a, "width", 0);
                let h = arg_u(a, "height", arg_u(a, "h", 0));
                if target != RENDERBUFFER {
                    self.err(INVALID_ENUM);
                    return Value::Null;
                }
                if self.bound_rb == 0 {
                    self.err(INVALID_OPERATION);
                    return Value::Null;
                }
                if let Some(r) = self.renderbuffers.get_mut(&self.bound_rb) {
                    r.internalformat = internalformat;
                    r.width = w;
                    r.height = h;
                }
                Value::Null
            }

            // ---- fixed-function state ----
            "enable" => {
                match arg_u(a, "cap", 0) {
                    DEPTH_TEST => self.depth_test = true,
                    BLEND => self.blend = true,
                    SCISSOR_TEST => self.scissor_test = true,
                    CULL_FACE => self.cull = true,
                    STENCIL_TEST => self.stencil_test = true,
                    DITHER => {}
                    _ => self.err(INVALID_ENUM),
                }
                Value::Null
            }
            "disable" => {
                match arg_u(a, "cap", 0) {
                    DEPTH_TEST => self.depth_test = false,
                    BLEND => self.blend = false,
                    SCISSOR_TEST => self.scissor_test = false,
                    CULL_FACE => self.cull = false,
                    STENCIL_TEST => self.stencil_test = false,
                    DITHER => {}
                    _ => self.err(INVALID_ENUM),
                }
                Value::Null
            }
            "clear" => {
                let mask = arg_u(a, "mask", 0);
                self.op_clear(mask);
                Value::Null
            }
            "clearColor" => {
                let v = arg_fvec(a, "v");
                self.clear_color = [
                    v.first().copied().unwrap_or(0.0),
                    v.get(1).copied().unwrap_or(0.0),
                    v.get(2).copied().unwrap_or(0.0),
                    v.get(3).copied().unwrap_or(1.0),
                ];
                Value::Null
            }
            "clearDepth" => {
                self.clear_depth = arg_f(a, "d", 1.0).clamp(0.0, 1.0);
                Value::Null
            }
            "clearStencil" => {
                self.clear_stencil = arg_i(a, "s", 0) as i32;
                Value::Null
            }
            "viewport" => {
                let x = arg_i(a, "x", 0);
                let y = arg_i(a, "y", 0);
                let w = arg_i(a, "width", 0);
                let h = arg_h(a, 0);
                if w < 0 || h < 0 {
                    self.err(INVALID_VALUE);
                    return Value::Null;
                }
                self.viewport = [x as i32, y as i32, w as i32, h as i32];
                Value::Null
            }
            "scissor" => {
                let x = arg_i(a, "x", 0);
                let y = arg_i(a, "y", 0);
                let w = arg_i(a, "width", 0);
                let h = arg_h(a, 0);
                if w < 0 || h < 0 {
                    self.err(INVALID_VALUE);
                    return Value::Null;
                }
                self.scissor = [x as i32, y as i32, w as i32, h as i32];
                Value::Null
            }
            "blendFunc" => {
                self.blend_src_rgb = arg_u(a, "src", SRC_ALPHA);
                self.blend_dst_rgb = arg_u(a, "dst", ONE_MINUS_SRC_ALPHA);
                self.blend_src_a = self.blend_src_rgb;
                self.blend_dst_a = self.blend_dst_rgb;
                Value::Null
            }
            "blendFuncSeparate" => {
                self.blend_src_rgb = arg_u(a, "srcRGB", SRC_ALPHA);
                self.blend_dst_rgb = arg_u(a, "dstRGB", ONE_MINUS_SRC_ALPHA);
                self.blend_src_a = arg_u(a, "srcA", SRC_ALPHA);
                self.blend_dst_a = arg_u(a, "dstA", ONE_MINUS_SRC_ALPHA);
                Value::Null
            }
            "blendEquation" => {
                self.blend_eq_rgb = arg_u(a, "mode", FUNC_ADD);
                self.blend_eq_a = self.blend_eq_rgb;
                Value::Null
            }
            "blendEquationSeparate" => {
                self.blend_eq_rgb = arg_u(a, "modeRGB", FUNC_ADD);
                self.blend_eq_a = arg_u(a, "modeA", FUNC_ADD);
                Value::Null
            }
            "blendColor" => {
                let v = arg_fvec(a, "v");
                self.blend_color = [
                    v.first().copied().unwrap_or(0.0),
                    v.get(1).copied().unwrap_or(0.0),
                    v.get(2).copied().unwrap_or(0.0),
                    v.get(3).copied().unwrap_or(0.0),
                ];
                Value::Null
            }
            "depthFunc" => {
                self.depth_func = arg_u(a, "fn", LESS);
                Value::Null
            }
            "depthMask" => {
                self.depth_mask = arg_b(a, "flag", true);
                Value::Null
            }
            "depthRange" => Value::Null,
            "stencilFunc" => {
                self.stencil_func = arg_u(a, "fn", ALWAYS);
                self.stencil_ref = arg_i(a, "ref", 0) as i32;
                self.stencil_mask = arg_u(a, "mask", 0xFFFF_FFFF);
                Value::Null
            }
            "stencilMask" => {
                self.stencil_wmask = arg_u(a, "mask", 0xFFFF_FFFF);
                Value::Null
            }
            "stencilOp" => {
                self.stencil_fail = arg_u(a, "fail", KEEP);
                self.stencil_zfail = arg_u(a, "zfail", KEEP);
                self.stencil_zpass = arg_u(a, "zpass", KEEP);
                Value::Null
            }
            "cullFace" => {
                self.cull_mode = arg_u(a, "mode", BACK);
                Value::Null
            }
            "frontFace" => {
                self.front_face = arg_u(a, "mode", CCW);
                Value::Null
            }
            "lineWidth" => {
                self.line_width = arg_f(a, "width", 1.0).clamp(0.1, 64.0);
                Value::Null
            }
            "hint" | "pixelStorei" => {
                if op == "pixelStorei" {
                    match arg_u(a, "pname", 0) {
                        UNPACK_FLIP_Y_WEBGL => self.flip_y = arg_i(a, "value", 0) != 0,
                        UNPACK_PREMULTIPLY_ALPHA_WEBGL => {
                            self.premultiply = arg_i(a, "value", 0) != 0
                        }
                        _ => {}
                    }
                }
                Value::Null
            }
            "flush" | "finish" | "generateMipmapHint" => Value::Null,

            // ---- object creation ----
            "createBuffer" => json!({ "id": self.alloc_buffer() }),
            "createShader" => {
                let ty = arg_u(a, "type", VERTEX_SHADER);
                let stage = match ty {
                    VERTEX_SHADER => Some(Stage::Vertex),
                    FRAGMENT_SHADER => Some(Stage::Fragment),
                    _ => {
                        self.err(INVALID_ENUM);
                        return json!(null);
                    }
                };
                cap_map(&mut self.shaders, MAX_OBJECTS);
                let id = self.alloc_id();
                self.shaders.insert(
                    id,
                    ShaderObj {
                        stage,
                        ..Default::default()
                    },
                );
                json!({ "id": id })
            }
            "createProgram" => {
                cap_map(&mut self.programs, MAX_OBJECTS);
                let id = self.alloc_id();
                self.programs.insert(id, Program::default());
                json!({ "id": id })
            }
            "createTexture" => {
                cap_map(&mut self.textures, MAX_TEXTURES);
                let id = self.alloc_id();
                self.textures.insert(id, Texture::default());
                json!({ "id": id })
            }
            "createFramebuffer" => {
                cap_map(&mut self.framebuffers, MAX_OBJECTS);
                let id = self.alloc_id();
                self.framebuffers.insert(id, Framebuffer::default());
                json!({ "id": id })
            }
            "createRenderbuffer" => {
                cap_map(&mut self.renderbuffers, MAX_OBJECTS);
                let id = self.alloc_id();
                self.renderbuffers.insert(id, Renderbuffer::default());
                json!({ "id": id })
            }

            // ---- WebGL 2.0 (ES 3.00): indexed / internalformat queries ----
            "getIndexedParameter" => {
                if !self.require_v2() {
                    return Value::Null;
                }
                let target = arg_u(a, "target", 0);
                let index = arg_u(a, "index", 0) as usize;
                match target {
                    UNIFORM_BUFFER_BINDING | UNIFORM_BUFFER_START | UNIFORM_BUFFER_SIZE => {
                        if index >= MAX_UBO_BINDINGS {
                            self.err(INVALID_VALUE);
                            return Value::Null;
                        }
                        let slot = self.ubo_bindings[index];
                        match target {
                            // An unbound point reports null, not 0.
                            UNIFORM_BUFFER_BINDING => match slot {
                                Some((id, _, _)) => json!(id),
                                None => json!(null),
                            },
                            UNIFORM_BUFFER_START => json!(slot.map(|s| s.1).unwrap_or(0)),
                            _ => json!(slot.map(|s| s.2).unwrap_or(0)),
                        }
                    }
                    TRANSFORM_FEEDBACK_BUFFER_BINDING
                    | TRANSFORM_FEEDBACK_BUFFER_START
                    | TRANSFORM_FEEDBACK_BUFFER_SIZE => {
                        if index >= MAX_TF_BUFFERS {
                            self.err(INVALID_VALUE);
                            return Value::Null;
                        }
                        let slot = self.tf_bindings[index];
                        match target {
                            TRANSFORM_FEEDBACK_BUFFER_BINDING => match slot {
                                Some((id, _, _)) => json!(id),
                                None => json!(null),
                            },
                            TRANSFORM_FEEDBACK_BUFFER_START => {
                                json!(slot.map(|s| s.1).unwrap_or(0))
                            }
                            _ => json!(slot.map(|s| s.2).unwrap_or(0)),
                        }
                    }
                    _ => {
                        self.err(INVALID_ENUM);
                        Value::Null
                    }
                }
            }
            "getInternalformatParameter" => {
                if !self.require_v2() {
                    return Value::Null;
                }
                let pname = arg_u(a, "pname", 0);
                match pname {
                    // The software rasterizer never multisamples: every
                    // format reports the single-sample count 0.
                    SAMPLES => json!([0]),
                    _ => {
                        self.err(INVALID_ENUM);
                        Value::Null
                    }
                }
            }

            // ---- WebGL 2.0 (ES 3.00): query objects ----
            "createQuery" => {
                if !self.require_v2() {
                    return Value::Null;
                }
                cap_map(&mut self.queries, MAX_OBJECTS);
                let id = self.alloc_id();
                self.queries.insert(id, QueryObj::default());
                json!({ "id": id })
            }
            "deleteQuery" => {
                if !self.require_v2() {
                    return Value::Null;
                }
                let id = arg_u(a, "id", arg_u(a, "query", 0));
                if id != 0 {
                    self.queries.remove(&id);
                    // Deleting an in-flight query implicitly ends it.
                    self.active_query.retain(|_, v| *v != id);
                }
                Value::Null
            }
            "isQuery" => {
                if !self.require_v2() {
                    return json!(false);
                }
                let id = arg_u(a, "id", arg_u(a, "query", 0));
                json!(self.queries.contains_key(&id))
            }
            "beginQuery" => {
                if !self.require_v2() {
                    return Value::Null;
                }
                let target = arg_u(a, "target", 0);
                let id = arg_u(a, "query", arg_u(a, "id", 0));
                if !matches!(
                    target,
                    ANY_SAMPLES_PASSED
                        | ANY_SAMPLES_PASSED_CONSERVATIVE
                        | TRANSFORM_FEEDBACK_PRIMITIVES_WRITTEN
                ) {
                    self.err(INVALID_ENUM);
                    return Value::Null;
                }
                if !self.queries.contains_key(&id) {
                    self.err(INVALID_VALUE);
                    return Value::Null;
                }
                if self.active_query.contains_key(&target) {
                    self.err(INVALID_OPERATION);
                    return Value::Null;
                }
                if let Some(q) = self.queries.get_mut(&id) {
                    if q.active {
                        // Already begun on another target.
                        self.err(INVALID_OPERATION);
                        return Value::Null;
                    }
                    q.active = true;
                    q.target = target;
                    q.done = false;
                    q.result = 0;
                }
                self.active_query.insert(target, id);
                Value::Null
            }
            "endQuery" => {
                if !self.require_v2() {
                    return Value::Null;
                }
                let target = arg_u(a, "target", 0);
                if !matches!(
                    target,
                    ANY_SAMPLES_PASSED
                        | ANY_SAMPLES_PASSED_CONSERVATIVE
                        | TRANSFORM_FEEDBACK_PRIMITIVES_WRITTEN
                ) {
                    self.err(INVALID_ENUM);
                    return Value::Null;
                }
                match self.active_query.remove(&target) {
                    Some(id) => {
                        if let Some(q) = self.queries.get_mut(&id) {
                            q.active = false;
                            q.done = true;
                            // Synthetic answer: the software rasterizer has no
                            // occlusion counter, so "some samples passed".
                            q.result = 1;
                        }
                        Value::Null
                    }
                    None => {
                        self.err(INVALID_OPERATION);
                        Value::Null
                    }
                }
            }
            "getQuery" => {
                if !self.require_v2() {
                    return Value::Null;
                }
                let target = arg_u(a, "target", 0);
                let pname = arg_u(a, "pname", 0);
                if pname != CURRENT_QUERY {
                    self.err(INVALID_ENUM);
                    return Value::Null;
                }
                json!(self.active_query.get(&target).copied().unwrap_or(0))
            }
            "getQueryParameter" | "getQueryObject" => {
                if !self.require_v2() {
                    return Value::Null;
                }
                let id = arg_u(a, "query", arg_u(a, "id", 0));
                let pname = arg_u(a, "pname", 0);
                let q = match self.queries.get(&id) {
                    Some(q) => q,
                    None => {
                        self.err(INVALID_VALUE);
                        return Value::Null;
                    }
                };
                match pname {
                    QUERY_RESULT => json!(q.result),
                    QUERY_RESULT_AVAILABLE => json!(q.done),
                    _ => {
                        self.err(INVALID_ENUM);
                        Value::Null
                    }
                }
            }

            // ---- WebGL 2.0 (ES 3.00): sync objects ----
            "fenceSync" => {
                if !self.require_v2() {
                    return Value::Null;
                }
                let condition = arg_u(a, "condition", SYNC_GPU_COMMANDS_COMPLETE);
                cap_map(&mut self.syncs, MAX_OBJECTS);
                let id = self.alloc_id();
                // A software rasterizer has no async command stream, so every
                // fence is born signaled.
                self.syncs.insert(
                    id,
                    SyncObj {
                        condition,
                        signaled: true,
                    },
                );
                json!({ "id": id })
            }
            "deleteSync" => {
                if !self.require_v2() {
                    return Value::Null;
                }
                let id = arg_u(a, "sync", arg_u(a, "id", 0));
                if id != 0 {
                    self.syncs.remove(&id);
                }
                Value::Null
            }
            "isSync" => {
                if !self.require_v2() {
                    return json!(false);
                }
                let id = arg_u(a, "sync", arg_u(a, "id", 0));
                json!(self.syncs.contains_key(&id))
            }
            "clientWaitSync" => {
                if !self.require_v2() {
                    return Value::Null;
                }
                let id = arg_u(a, "sync", arg_u(a, "id", 0));
                match self.syncs.get(&id) {
                    // Only a GPU-commands-complete fence is satisfied by a
                    // wait; any other condition reports "already signaled".
                    Some(s) if s.signaled && s.condition == SYNC_GPU_COMMANDS_COMPLETE => {
                        json!(CONDITION_SATISFIED)
                    }
                    Some(_) => json!(ALREADY_SIGNALED),
                    None => {
                        self.err(INVALID_OPERATION);
                        json!(WAIT_FAILED)
                    }
                }
            }
            "waitSync" => {
                if !self.require_v2() {
                    return Value::Null;
                }
                let id = arg_u(a, "sync", arg_u(a, "id", 0));
                if !self.syncs.contains_key(&id) {
                    self.err(INVALID_OPERATION);
                }
                Value::Null
            }

            // ---- WebGL 2.0 (ES 3.00): indexed buffer bindings ----
            "bindBufferBase" | "bindBufferRange" => {
                if !self.require_v2() {
                    return Value::Null;
                }
                let is_range = op == "bindBufferRange";
                let target = arg_u(a, "target", 0);
                let index = arg_u(a, "index", 0) as usize;
                let buffer = arg_u(a, "buffer", 0);
                let (offset, size) = if is_range {
                    (arg_u(a, "offset", 0) as u64, arg_u(a, "size", 0) as u64)
                } else {
                    (0, 0)
                };
                let (max, is_ubo) = match target {
                    UNIFORM_BUFFER => (MAX_UBO_BINDINGS, true),
                    TRANSFORM_FEEDBACK_BUFFER => (MAX_TF_BUFFERS, false),
                    _ => {
                        self.err(INVALID_ENUM);
                        return Value::Null;
                    }
                };
                if index >= max {
                    self.err(INVALID_VALUE);
                    return Value::Null;
                }
                if buffer != 0 && !self.buffers.contains_key(&buffer) {
                    self.err(INVALID_VALUE);
                    return Value::Null;
                }
                let span = if is_range {
                    size
                } else {
                    self.buffers
                        .get(&buffer)
                        .map(|b| b.data.len() as u64)
                        .unwrap_or(0)
                };
                let slot = if buffer == 0 {
                    None
                } else {
                    Some((buffer, offset, span))
                };
                if is_ubo {
                    self.ubo_bindings[index] = slot;
                } else {
                    self.tf_bindings[index] = slot;
                }
                Value::Null
            }

            // ---- WebGL 2.0 (ES 3.00): multiple render targets ----
            "drawBuffers" => {
                if !self.require_v2() {
                    return Value::Null;
                }
                let bufs = arg_ivec(a, "buffers");
                if bufs.is_empty() {
                    self.err(INVALID_VALUE);
                    return Value::Null;
                }
                if bufs.len() > MAX_DRAW_BUFFERS as usize {
                    self.err(INVALID_VALUE);
                    return Value::Null;
                }
                let mut out: Vec<u32> = Vec::with_capacity(bufs.len());
                for b in bufs {
                    let e = b as u32;
                    if e != NONE && !((COLOR_ATTACHMENT0..=COLOR_ATTACHMENT15).contains(&e)) {
                        self.err(INVALID_VALUE);
                        return Value::Null;
                    }
                    out.push(e);
                }
                self.draw_bufs = out;
                Value::Null
            }

            // ---- WebGL 2.0 (ES 3.00): immutable texture storage ----
            "texStorage2D" | "texStorage3D" => {
                if !self.require_v2() {
                    return Value::Null;
                }
                let target = arg_u(a, "target", 0);
                if target != TEXTURE_2D {
                    self.err(INVALID_ENUM);
                    return Value::Null;
                }
                let id = self.bound_tex[self.active_unit as usize % MAX_UNITS];
                if id == 0 {
                    self.err(INVALID_OPERATION);
                    return Value::Null;
                }
                let w = arg_u(a, "width", 0);
                let h = arg_u(a, "height", arg_u(a, "h", 0));
                if w == 0 || h == 0 || w > MAX_DIM || h > MAX_DIM {
                    self.err(INVALID_VALUE);
                    return Value::Null;
                }
                if (w as u64) * (h as u64) > MAX_PIXELS {
                    self.err(INVALID_VALUE);
                    return Value::Null;
                }
                let need = (w as usize) * (h as usize) * 4;
                if self.resource_bytes().saturating_add(need) > MAX_RESOURCE_BYTES {
                    self.err(OUT_OF_MEMORY);
                    return Value::Null;
                }
                let mut px = vec![0u8; need];
                for i in (3..need).step_by(4) {
                    px[i] = 255;
                }
                if let Some(t) = self.textures.get_mut(&id) {
                    t.width = w;
                    t.height = h;
                    t.data = px;
                    t.immutable = true;
                }
                Value::Null
            }

            // ---- WebGL 2.0 (ES 3.00): sampler objects ----
            "createSampler" => {
                if !self.require_v2() {
                    return Value::Null;
                }
                cap_map(&mut self.samplers, MAX_OBJECTS);
                let id = self.alloc_id();
                self.samplers.insert(id, SamplerObj::default());
                json!({ "id": id })
            }
            "deleteSampler" => {
                if !self.require_v2() {
                    return Value::Null;
                }
                let id = arg_u(a, "sampler", arg_u(a, "id", 0));
                if id != 0 {
                    self.samplers.remove(&id);
                    for s in self.bound_samplers.iter_mut() {
                        if *s == id {
                            *s = 0;
                        }
                    }
                }
                Value::Null
            }
            "isSampler" => {
                if !self.require_v2() {
                    return json!(false);
                }
                let id = arg_u(a, "sampler", arg_u(a, "id", 0));
                json!(self.samplers.contains_key(&id))
            }
            "bindSampler" => {
                if !self.require_v2() {
                    return Value::Null;
                }
                let unit = arg_u(a, "unit", 0) as usize;
                let sampler = arg_u(a, "sampler", 0);
                if unit >= MAX_UNITS {
                    self.err(INVALID_VALUE);
                    return Value::Null;
                }
                if sampler != 0 && !self.samplers.contains_key(&sampler) {
                    self.err(INVALID_VALUE);
                    return Value::Null;
                }
                self.bound_samplers[unit] = sampler;
                Value::Null
            }
            "samplerParameteri" | "samplerParameterf" => {
                if !self.require_v2() {
                    return Value::Null;
                }
                let id = arg_u(a, "sampler", arg_u(a, "id", 0));
                let pname = arg_u(a, "pname", 0);
                let s = match self.samplers.get_mut(&id) {
                    Some(s) => s,
                    None => {
                        self.err(INVALID_VALUE);
                        return Value::Null;
                    }
                };
                match pname {
                    TEXTURE_MIN_FILTER => s.min_filter = arg_u(a, "value", 0),
                    TEXTURE_MAG_FILTER => s.mag_filter = arg_u(a, "value", 0),
                    TEXTURE_WRAP_S => s.wrap_s = arg_u(a, "value", 0),
                    TEXTURE_WRAP_T => s.wrap_t = arg_u(a, "value", 0),
                    TEXTURE_WRAP_R => s.wrap_r = arg_u(a, "value", 0),
                    TEXTURE_MIN_LOD => s.min_lod = arg_f(a, "value", 0.0),
                    TEXTURE_MAX_LOD => s.max_lod = arg_f(a, "value", 0.0),
                    TEXTURE_COMPARE_MODE => s.compare_mode = arg_u(a, "value", 0),
                    TEXTURE_COMPARE_FUNC => s.compare_func = arg_u(a, "value", 0),
                    _ => {
                        self.err(INVALID_ENUM);
                        return Value::Null;
                    }
                }
                Value::Null
            }
            "getSamplerParameter" => {
                if !self.require_v2() {
                    return Value::Null;
                }
                let id = arg_u(a, "sampler", arg_u(a, "id", 0));
                let pname = arg_u(a, "pname", 0);
                let s = match self.samplers.get(&id) {
                    Some(s) => s,
                    None => {
                        self.err(INVALID_VALUE);
                        return Value::Null;
                    }
                };
                match pname {
                    TEXTURE_MIN_FILTER => json!(s.min_filter),
                    TEXTURE_MAG_FILTER => json!(s.mag_filter),
                    TEXTURE_WRAP_S => json!(s.wrap_s),
                    TEXTURE_WRAP_T => json!(s.wrap_t),
                    TEXTURE_WRAP_R => json!(s.wrap_r),
                    TEXTURE_MIN_LOD => json!(s.min_lod),
                    TEXTURE_MAX_LOD => json!(s.max_lod),
                    TEXTURE_COMPARE_MODE => json!(s.compare_mode),
                    TEXTURE_COMPARE_FUNC => json!(s.compare_func),
                    _ => {
                        self.err(INVALID_ENUM);
                        Value::Null
                    }
                }
            }

            // ---- WebGL 2.0 (ES 3.00): transform feedback objects ----
            "createTransformFeedback" => {
                if !self.require_v2() {
                    return Value::Null;
                }
                cap_map(&mut self.tfs, MAX_OBJECTS);
                let id = self.alloc_id();
                self.tfs.insert(id, ());
                json!({ "id": id })
            }
            "deleteTransformFeedback" => {
                if !self.require_v2() {
                    return Value::Null;
                }
                let id = arg_u(a, "tf", arg_u(a, "id", 0));
                if id != 0 {
                    self.tfs.remove(&id);
                    if self.bound_tf == id {
                        self.bound_tf = 0;
                    }
                }
                Value::Null
            }
            "bindTransformFeedback" => {
                if !self.require_v2() {
                    return Value::Null;
                }
                let target = arg_u(a, "target", 0);
                if target != TRANSFORM_FEEDBACK {
                    self.err(INVALID_ENUM);
                    return Value::Null;
                }
                let id = arg_u(a, "tf", arg_u(a, "id", 0));
                if id != 0 && !self.tfs.contains_key(&id) {
                    self.err(INVALID_VALUE);
                    return Value::Null;
                }
                self.bound_tf = id;
                Value::Null
            }
            "isTransformFeedback" => {
                if !self.require_v2() {
                    return json!(false);
                }
                let id = arg_u(a, "tf", arg_u(a, "id", 0));
                json!(self.tfs.contains_key(&id))
            }
            "beginTransformFeedback" => {
                if !self.require_v2() {
                    return Value::Null;
                }
                let mode = arg_u(a, "mode", arg_u(a, "primitiveMode", 0));
                if !matches!(mode, POINTS | LINES | TRIANGLES) {
                    self.err(INVALID_ENUM);
                    return Value::Null;
                }
                // Capture into the default (unnamed) object is illegal.
                if self.bound_tf == 0 {
                    self.err(INVALID_OPERATION);
                }
                Value::Null
            }
            "pauseTransformFeedback" | "resumeTransformFeedback" | "endTransformFeedback" => {
                if !self.require_v2() {
                    return Value::Null;
                }
                Value::Null
            }
            "transformFeedbackVaryings" => {
                // No capture is modelled, so the varyings are only validated.
                if !self.require_v2() {
                    return Value::Null;
                }
                let prog = arg_u(a, "program", 0);
                let mode = arg_u(a, "bufferMode", INTERLEAVED_ATTRIBS);
                if !self.programs.contains_key(&prog) {
                    self.err(INVALID_VALUE);
                    return Value::Null;
                }
                if !matches!(mode, INTERLEAVED_ATTRIBS | SEPARATE_ATTRIBS) {
                    self.err(INVALID_ENUM);
                }
                Value::Null
            }
            "getTransformFeedbackVarying" => {
                if !self.require_v2() {
                    return Value::Null;
                }
                let prog = arg_u(a, "program", 0);
                let index = arg_u(a, "index", 0) as usize;
                if !self.programs.contains_key(&prog) {
                    self.err(INVALID_VALUE);
                    return Value::Null;
                }
                if index >= MAX_TF_BUFFERS * 4 {
                    self.err(INVALID_VALUE);
                    return Value::Null;
                }
                // Nothing is ever captured, so no varying is active.
                json!(null)
            }

            // ---- WebGL 2.0 (ES 3.00): uniform block introspection ----
            "getUniformBlockIndex" => {
                if !self.require_v2() {
                    return Value::Null;
                }
                let prog = arg_u(a, "program", 0);
                let name = arg_str(a, "name");
                if !self.programs.contains_key(&prog) {
                    self.err(INVALID_VALUE);
                    return Value::Null;
                }
                let blocks = self.scan_blocks(prog);
                let hit = blocks
                    .iter()
                    .position(|b| b.name == name || b.instance.as_deref() == Some(name.as_str()));
                match hit {
                    Some(i) => json!(i as u32),
                    None => json!(INVALID_INDEX),
                }
            }
            "getActiveUniformBlockName" => {
                if !self.require_v2() {
                    return Value::Null;
                }
                let prog = arg_u(a, "program", 0);
                let index = arg_u(a, "index", 0) as usize;
                if !self.programs.contains_key(&prog) {
                    self.err(INVALID_VALUE);
                    return Value::Null;
                }
                let blocks = self.scan_blocks(prog);
                match blocks.get(index) {
                    Some(b) => json!(b.name),
                    None => {
                        self.err(INVALID_VALUE);
                        Value::Null
                    }
                }
            }
            "getActiveUniformBlockParameter" => {
                if !self.require_v2() {
                    return Value::Null;
                }
                let prog = arg_u(a, "program", 0);
                let index = arg_u(a, "index", 0) as usize;
                let pname = arg_u(a, "pname", 0);
                if !self.programs.contains_key(&prog) {
                    self.err(INVALID_VALUE);
                    return Value::Null;
                }
                let blocks = self.scan_blocks(prog);
                let b = match blocks.get(index) {
                    Some(b) => b,
                    None => {
                        self.err(INVALID_VALUE);
                        return Value::Null;
                    }
                };
                match pname {
                    UNIFORM_BLOCK_BINDING => {
                        let point = self
                            .programs
                            .get(&prog)
                            .and_then(|p| p.block_bindings.get(&(index as u32)).copied())
                            .unwrap_or(0);
                        json!(point)
                    }
                    UNIFORM_BLOCK_DATA_SIZE => json!(std140_block_size(b)),
                    UNIFORM_BLOCK_ACTIVE_UNIFORMS => json!(b.members.len() as u32),
                    UNIFORM_BLOCK_ACTIVE_UNIFORM_INDICES => {
                        // Block members live after the plain uniforms in the
                        // program's active-uniform index space.
                        let base = self
                            .programs
                            .get(&prog)
                            .map(|p| p.uniforms.len())
                            .unwrap_or(0);
                        let mut off = base;
                        for blk in &blocks[..index] {
                            off += blk.members.len();
                        }
                        let idx: Vec<u32> =
                            (off..off + b.members.len()).map(|i| i as u32).collect();
                        json!(idx)
                    }
                    UNIFORM_BLOCK_REFERENCED_BY_VERTEX_SHADER => {
                        json!(b.stage == Stage::Vertex)
                    }
                    UNIFORM_BLOCK_REFERENCED_BY_FRAGMENT_SHADER => {
                        json!(b.stage == Stage::Fragment)
                    }
                    _ => {
                        self.err(INVALID_ENUM);
                        Value::Null
                    }
                }
            }
            "getUniformIndices" => {
                if !self.require_v2() {
                    return Value::Null;
                }
                let prog = arg_u(a, "program", 0);
                let names = arg_strvec(a, "names");
                if !self.programs.contains_key(&prog) {
                    self.err(INVALID_VALUE);
                    return Value::Null;
                }
                let active = self.active_uniform_names(prog);
                let out: Vec<u32> = names
                    .iter()
                    .map(|n| {
                        active
                            .iter()
                            .position(|a| a == n)
                            .map(|i| i as u32)
                            .unwrap_or(INVALID_INDEX)
                    })
                    .collect();
                json!(out)
            }
            "uniformBlockBinding" => {
                if !self.require_v2() {
                    return Value::Null;
                }
                let prog = arg_u(a, "program", 0);
                let index = arg_u(a, "index", 0);
                let binding = arg_u(a, "binding", 0);
                if !self.programs.contains_key(&prog) {
                    self.err(INVALID_VALUE);
                    return Value::Null;
                }
                if index as usize >= self.scan_blocks(prog).len() {
                    self.err(INVALID_VALUE);
                    return Value::Null;
                }
                if let Some(p) = self.programs.get_mut(&prog) {
                    p.block_bindings.insert(index, binding);
                }
                Value::Null
            }

            _ => {
                self.err(INVALID_ENUM);
                Value::Null
            }
        }
    }

    fn alloc_buffer(&mut self) -> u32 {
        cap_map(&mut self.buffers, MAX_BUFFERS);
        let id = self.alloc_id();
        self.buffers.insert(id, BufferObj::default());
        id
    }
}

/// Evict the oldest (smallest-id) entry when `map` is at `cap`.
fn cap_map<K: std::hash::Hash + Eq + Ord + Copy, V>(map: &mut HashMap<K, V>, cap: usize) {
    while map.len() >= cap {
        let Some(oldest) = map.keys().min().copied() else {
            break;
        };
        map.remove(&oldest);
    }
}

/// Clamp a requested drawing-buffer size into the supported envelope.
fn clamp_dims(w: u32, h: u32) -> (u32, u32) {
    let w = w.clamp(1, MAX_DIM);
    let h = h.clamp(1, MAX_DIM);
    let px = w as u64 * h as u64;
    if px <= MAX_PIXELS {
        return (w, h);
    }
    let h = ((MAX_PIXELS / w as u64) as u32).clamp(1, MAX_DIM);
    (w, h)
}

/// GL type enum for a GLSL type (getActiveUniform / getActiveAttrib).
fn gl_type_enum(ty: Ty) -> u32 {
    match ty {
        Ty::Float => FLOAT,
        Ty::Int => INT,
        Ty::Bool => 0x8B56,
        Ty::Vec2 => 0x8B50,
        Ty::Vec3 => 0x8B51,
        Ty::Vec4 => 0x8B52,
        Ty::IVec2 => 0x8B53,
        Ty::IVec3 => 0x8B54,
        Ty::IVec4 => 0x8B55,
        Ty::BVec2 => 0x8B57,
        Ty::BVec3 => 0x8B58,
        Ty::BVec4 => 0x8B59,
        Ty::Mat2 => 0x8B5A,
        Ty::Mat3 => 0x8B5B,
        Ty::Mat4 => 0x8B5C,
        Ty::Sampler2D => 0x8B5E,
        Ty::SamplerCube => 0x8B5F,
        Ty::Uint => 0x1405,
        Ty::UVec2 => 0x8DD6,
        Ty::UVec3 => 0x8DD7,
        Ty::UVec4 => 0x8DD8,
        Ty::ISampler2D => 0x8DD9,
        Ty::USampler2D => 0x8DDA,
        Ty::Void => FLOAT,
    }
}

/// Build a `Val` of `ty` from a float slice (zero-padded, truncated).
fn pad_vec(v: &[f64], ty: Ty) -> Val {
    let n = ty.components().max(1);
    let mut out = vec![0.0f64; n];
    for (i, x) in v.iter().take(n).enumerate() {
        out[i] = *x;
    }
    match ty.base_scalar() {
        Ty::Int => Val::IVec(out.iter().map(|x| *x as i64).collect()),
        Ty::Bool => Val::BVec(out.iter().map(|x| *x != 0.0).collect()),
        _ => Val::Vec(out),
    }
}

/// Convert a stored uniform value to the `Val` the interpreter wants.
fn uval_to_val(v: Option<&UVal>, ty: Ty) -> Val {
    match ty {
        Ty::Float => Val::Float(v.map(|x| x.first_f()).unwrap_or(0.0)),
        Ty::Int => Val::Int(v.map(|x| x.first_i()).unwrap_or(0)),
        Ty::Bool => Val::Bool(v.map(|x| x.first_i()).unwrap_or(0) != 0),
        Ty::Vec2 | Ty::Vec3 | Ty::Vec4 => {
            let f = v.map(|x| x.floats()).unwrap_or_default();
            pad_vec(&f, ty)
        }
        Ty::IVec2 | Ty::IVec3 | Ty::IVec4 => {
            let n = ty.components();
            let f = v.map(|x| x.floats()).unwrap_or_default();
            let mut out = vec![0i64; n];
            for (i, x) in f.iter().take(n).enumerate() {
                out[i] = *x as i64;
            }
            Val::IVec(out)
        }
        Ty::BVec2 | Ty::BVec3 | Ty::BVec4 => {
            let n = ty.components();
            let f = v.map(|x| x.floats()).unwrap_or_default();
            let mut out = vec![false; n];
            for (i, x) in f.iter().take(n).enumerate() {
                out[i] = *x != 0.0;
            }
            Val::BVec(out)
        }
        Ty::Mat2 | Ty::Mat3 | Ty::Mat4 => {
            let n = ty.components();
            let need = n * n;
            let f = v.map(|x| x.floats()).unwrap_or_default();
            let mut out = vec![0.0f64; need];
            for (i, x) in f.iter().take(need).enumerate() {
                out[i] = *x;
            }
            Val::Mat(out)
        }
        Ty::Sampler2D | Ty::SamplerCube => Val::Sampler(v.map(|x| x.first_i()).unwrap_or(0) as u32),
        Ty::ISampler2D | Ty::USampler2D => Val::Sampler(v.map(|x| x.first_i()).unwrap_or(0) as u32),
        Ty::Uint => Val::Int(v.map(|x| x.first_i()).unwrap_or(0)),
        Ty::UVec2 | Ty::UVec3 | Ty::UVec4 => {
            let n = ty.components();
            let f = v.map(|x| x.floats()).unwrap_or_default();
            let mut out = vec![0i64; n];
            for (i, x) in f.iter().take(n).enumerate() {
                out[i] = *x as i64;
            }
            Val::IVec(out)
        }
        Ty::Void => Val::Float(0.0),
    }
}

/// Seed the interpreter globals for one shader stage.
///
/// Uniforms come from the program's stored values, varyings from the
/// interpolated map (fragment stage), everything else from zero — the
/// interpreter rejects assignment to undeclared identifiers, so every
/// declared global (and the stage builtins) must exist before `main` runs.
/// `const` initializers are evaluated afterwards by [`eval_consts`].
fn seed_stage_globals(
    sh: &Shader,
    stage: Stage,
    uniforms: &HashMap<String, UVal>,
    vary: Option<&HashMap<String, Vec<f64>>>,
) -> HashMap<String, Val> {
    let mut g: HashMap<String, Val> = HashMap::new();
    for s in &sh.globals {
        if let Stmt::Decl(qual, ty, decls) = s {
            for (name, _init) in decls {
                match qual {
                    Qual::Uniform => {
                        g.insert(name.clone(), uval_to_val(uniforms.get(name), *ty));
                    }
                    Qual::Varying => {
                        // The ES3 fragment `out` is an output, not an input.
                        if stage == Stage::Fragment && sh.frag_out.as_deref() == Some(name.as_str())
                        {
                            g.insert(name.clone(), Val::zero(*ty));
                        } else if let Some(vv) = vary.and_then(|m| m.get(name)) {
                            g.insert(name.clone(), pad_vec(vv, *ty));
                        } else {
                            g.insert(name.clone(), Val::zero(*ty));
                        }
                    }
                    // Consts get their initializer evaluated below. Vertex
                    // attributes must NOT be seeded here: `lookup` checks
                    // globals before `attributes`, so a zero entry would
                    // shadow the real per-vertex value.
                    Qual::Const | Qual::None => {
                        g.insert(name.clone(), Val::zero(*ty));
                    }
                    Qual::Attribute => {}
                }
            }
        }
    }
    match stage {
        Stage::Vertex => {
            g.entry("gl_Position".to_string())
                .or_insert(Val::Vec(vec![0.0, 0.0, 0.0, 1.0]));
            g.entry("gl_PointSize".to_string())
                .or_insert(Val::Float(1.0));
        }
        Stage::Fragment => {
            g.entry("gl_FragColor".to_string())
                .or_insert(Val::Vec(vec![0.0, 0.0, 0.0, 1.0]));
            g.entry("gl_PointCoord".to_string())
                .or_insert(Val::Vec(vec![0.0, 0.0]));
        }
    }
    g
}

/// Evaluate `const` global initializers in declaration order (later consts
/// may reference earlier ones).
fn eval_consts(it: &mut Interp, sh: &Shader) {
    for s in &sh.globals {
        if let Stmt::Decl(Qual::Const, ty, decls) = s {
            for (name, init) in decls {
                let v = match init {
                    Some(e) => match it.eval(e) {
                        Ok(v) => v.coerce_to(*ty),
                        Err(_) => Val::zero(*ty),
                    },
                    None => Val::zero(*ty),
                };
                it.globals.insert(name.clone(), v);
            }
        }
    }
}

impl GlContext {
    /// Link a program: collect attributes / uniforms / varyings from both
    /// attached stages. A link with a missing or uncompiled stage fails with
    /// an info log, exactly like a real driver.
    fn op_link_program(&mut self, id: u32) {
        let p = match self.programs.get_mut(&id) {
            Some(p) => p,
            None => {
                self.err(INVALID_VALUE);
                return;
            }
        };
        // Snapshot the explicit bindAttribLocation bindings before the
        // (vs, fs) scan below re-borrows `p`.
        let attrib_binds = p.attrib_binds.clone();
        let (vs, fs) = {
            let mut vs: Option<Shader> = None;
            let mut fs: Option<Shader> = None;
            for sid in &p.shaders {
                if let Some(sh) = self.shaders.get(sid) {
                    if !sh.compiled {
                        continue;
                    }
                    match sh.stage {
                        Some(Stage::Vertex) => vs = sh.shader.clone(),
                        Some(Stage::Fragment) => fs = sh.shader.clone(),
                        None => {}
                    }
                }
            }
            (vs, fs)
        };
        let mut attribs: Vec<(String, Ty, i32)> = Vec::new();
        let mut uniforms: Vec<(String, Ty)> = Vec::new();
        let mut vs_varyings: Vec<(String, Ty)> = Vec::new();
        let mut fs_varyings: Vec<(String, Ty)> = Vec::new();
        let mut log = String::new();

        match (&vs, &fs) {
            (Some(v), Some(f)) => {
                // Attributes: an in-source layout(location = N) wins, then an
                // explicit bindAttribLocation binding, else declaration order
                // (skipping slots already claimed so a pinned location never
                // collides with an auto-assigned one).
                let mut attr_decls: Vec<(String, Ty)> = Vec::new();
                for s in &v.globals {
                    if let Stmt::Decl(Qual::Attribute, ty, decls) = s {
                        for (name, _) in decls {
                            attr_decls.push((name.clone(), *ty));
                        }
                    }
                }
                let mut locs: HashMap<String, i32> = HashMap::new();
                let mut used: [bool; MAX_ATTRIBS] = [false; MAX_ATTRIBS];
                // Pass 1: in-source layout(location = N).
                for (name, _) in &attr_decls {
                    if let Some(&l) = v.attrib_locations.get(name) {
                        if (0..MAX_ATTRIBS as i32).contains(&l) {
                            locs.insert(name.clone(), l);
                            used[l as usize] = true;
                        }
                    }
                }
                // Pass 2: bindAttribLocation bindings (skip already-pinned).
                for (name, _) in &attr_decls {
                    if locs.contains_key(name) {
                        continue;
                    }
                    if let Some(&l) = attrib_binds.get(name) {
                        if (0..MAX_ATTRIBS as i32).contains(&l) && !used[l as usize] {
                            locs.insert(name.clone(), l);
                            used[l as usize] = true;
                        }
                    }
                }
                // Pass 3: declaration order for the rest.
                let mut next: i32 = 0;
                for (name, ty) in &attr_decls {
                    if !locs.contains_key(name) {
                        while (next as usize) < MAX_ATTRIBS && used[next as usize] {
                            next += 1;
                        }
                        let l = next.min(MAX_ATTRIBS as i32 - 1);
                        locs.insert(name.clone(), l);
                        used[l as usize] = true;
                        next += 1;
                    }
                    attribs.push((name.clone(), *ty, locs[name]));
                }
                // Uniforms: shared across stages, vertex declaration order
                // first, then fragment-only uniforms.
                let mut seen: Vec<String> = Vec::new();
                for sh in [v, f] {
                    for s in &sh.globals {
                        if let Stmt::Decl(Qual::Uniform, ty, decls) = s {
                            for (name, _) in decls {
                                if !seen.contains(name) {
                                    seen.push(name.clone());
                                    uniforms.push((name.clone(), *ty));
                                }
                            }
                        }
                    }
                }
                for s in &v.globals {
                    if let Stmt::Decl(Qual::Varying, ty, decls) = s {
                        for (name, _) in decls {
                            vs_varyings.push((name.clone(), *ty));
                        }
                    }
                }
                for s in &f.globals {
                    if let Stmt::Decl(Qual::Varying, ty, decls) = s {
                        for (name, _) in decls {
                            if f.frag_out.as_deref() == Some(name.as_str()) {
                                continue;
                            }
                            fs_varyings.push((name.clone(), *ty));
                        }
                    }
                }
            }
            _ => {
                log = if vs.is_none() && fs.is_none() {
                    "link failed: no shaders attached".to_string()
                } else if vs.is_none() {
                    "link failed: missing vertex shader".to_string()
                } else {
                    "link failed: missing fragment shader".to_string()
                };
            }
        }

        let linked = vs.is_some() && fs.is_some();
        let mut uniform_locs: HashMap<String, u32> = HashMap::new();
        for (i, (name, _ty)) in uniforms.iter().enumerate() {
            uniform_locs.insert(name.clone(), i as u32);
        }
        if let Some(p) = self.programs.get_mut(&id) {
            p.vs = vs;
            p.fs = fs;
            p.attribs = attribs;
            p.uniforms = uniforms;
            p.vs_varyings = vs_varyings;
            p.fs_varyings = fs_varyings;
            p.uniform_locs = uniform_locs;
            p.linked = linked;
            p.log = log;
        }
    }

    /// `clear(mask)` — fill the colour / depth / stencil planes, honouring
    /// the scissor rectangle when SCISSOR_TEST is on.
    fn op_clear(&mut self, mask: u32) {
        if mask & COLOR_BUFFER_BIT != 0 {
            let c = [
                clamp_u8(self.clear_color[0]),
                clamp_u8(self.clear_color[1]),
                clamp_u8(self.clear_color[2]),
                clamp_u8(self.clear_color[3]),
            ];
            let (x0, y0, x1, y1) = self.clear_rect();
            for py in y0..y1 {
                let row = (py * self.width) as usize;
                for px in x0..x1 {
                    let o = (row + px as usize) * 4;
                    if o + 3 < self.color.len() {
                        self.color[o..o + 4].copy_from_slice(&c);
                    }
                }
            }
        }
        if mask & DEPTH_BUFFER_BIT != 0 {
            self.ensure_depth();
            let (x0, y0, x1, y1) = self.clear_rect();
            if let Some(d) = self.depth.as_mut() {
                let dv = self.clear_depth as f32;
                for py in y0..y1 {
                    let row = (py * self.width) as usize;
                    for px in x0..x1 {
                        let i = row + px as usize;
                        if i < d.len() {
                            d[i] = dv;
                        }
                    }
                }
            }
        }
        if mask & STENCIL_BUFFER_BIT != 0 {
            self.ensure_stencil();
            let (x0, y0, x1, y1) = self.clear_rect();
            if let Some(s) = self.stencil.as_mut() {
                let sv = self.clear_stencil as u8;
                for py in y0..y1 {
                    let row = (py * self.width) as usize;
                    for px in x0..x1 {
                        let i = row + px as usize;
                        if i < s.len() {
                            s[i] = sv;
                        }
                    }
                }
            }
        }
    }

    /// The clear/read rectangle in pixels: the scissor box when enabled,
    /// else the whole buffer.
    fn clear_rect(&self) -> (u32, u32, u32, u32) {
        if !self.scissor_test {
            return (0, 0, self.width, self.height);
        }
        let x0 = self.scissor[0].max(0) as u32;
        let y0 = self.scissor[1].max(0) as u32;
        let x1 =
            (self.scissor[0] as i64 + self.scissor[2] as i64).clamp(0, self.width as i64) as u32;
        let y1 =
            (self.scissor[1] as i64 + self.scissor[3] as i64).clamp(0, self.height as i64) as u32;
        (x0.min(self.width), y0.min(self.height), x1, y1)
    }

    /// `getParameter` for the pnames the fp prelude does NOT spoof (it owns
    /// VENDOR / RENDERER / VERSION / SHADING_LANGUAGE_VERSION / UNMASKED_*).
    fn op_get_parameter(&self, a: &Value) -> Value {
        let p = arg_u(a, "pname", 0);
        match p {
            // The fp prelude spoofs these for a V1 context; a V2 context
            // reports the ES 3.00 generation.
            0x1F02 => json!(self.version.version_string()),
            0x1F00 | 0x1F01 => json!("WebKit WebGL"),
            0x8B8C => json!(self.version.glsl_version_string()),
            0x0D33 | 0x851C | 0x84E8 => json!(16384), // MAX_TEXTURE_SIZE / CUBE / RENDERBUFFER
            0x0D3A => json!([16384, 16384]),          // MAX_VIEWPORT_DIMS
            0x8869 => json!(MAX_ATTRIBS),             // MAX_VERTEX_ATTRIBS
            0x8DFB | 0x8DFD => json!(1024),           // MAX_*_UNIFORM_VECTORS
            0x8DFC => json!(32),                      // MAX_VARYING_VECTORS
            0x8872 | 0x8B4C => json!(16),             // MAX_*_TEXTURE_IMAGE_UNITS
            0x8B4D => json!(32),                      // MAX_COMBINED_TEXTURE_IMAGE_UNITS
            0x846D | 0x846E => json!([1.0, 1023.0]),  // ALIASED_POINT_SIZE / LINE_WIDTH_RANGE
            0x0D52..=0x0D55 => json!(8),              // RGBA bits
            0x0D56 => json!(24),                      // DEPTH_BITS
            0x0D57 => json!(8),                       // STENCIL_BITS
            0x0D50 => json!(4),                       // SUBPIXEL_BITS
            0x80A8 => json!(1),                       // SAMPLE_BUFFERS
            0x80A9 => json!(4),                       // SAMPLES
            0x86A3 => json!([]),                      // COMPRESSED_TEXTURE_FORMATS
            0x8192 => json!(0x2602),                  // GENERATE_MIPMAP_HINT = NICEST
            0x9245 => json!("NONE"),                  // UNPACK_COLORSPACE_CONVERSION
            // ---- ES 3.00 limits (a V1 context answers null) ----
            MAX_3D_TEXTURE_SIZE | MAX_ARRAY_TEXTURE_LAYERS if self.version == GlVersion::V2 => {
                json!(256)
            }
            MAX_COLOR_ATTACHMENTS | MAX_DRAW_BUFFERS if self.version == GlVersion::V2 => json!(8),
            MAX_ELEMENTS_VERTICES | MAX_ELEMENTS_INDICES if self.version == GlVersion::V2 => {
                json!(1 << 24)
            }
            MAX_TEXTURE_LOD_BIAS if self.version == GlVersion::V2 => json!(2.0),
            MIN_PROGRAM_TEXEL_OFFSET if self.version == GlVersion::V2 => json!(-8),
            MAX_PROGRAM_TEXEL_OFFSET if self.version == GlVersion::V2 => json!(7),
            MAX_VARYING_COMPONENTS if self.version == GlVersion::V2 => json!(64),
            MAX_VERTEX_UNIFORM_COMPONENTS | MAX_VERTEX_OUTPUT_COMPONENTS
                if self.version == GlVersion::V2 =>
            {
                json!(1024)
            }
            MAX_FRAGMENT_INPUT_COMPONENTS if self.version == GlVersion::V2 => json!(60),
            MAX_SAMPLES if self.version == GlVersion::V2 => json!(4),
            // ES 3.00 uniform-buffer / transform-feedback / sync limits.
            // Values are the WebGL 2.0 minimums (what a detector compares
            // against), answered only by a V2 context.
            MAX_VERTEX_UNIFORM_BLOCKS | MAX_FRAGMENT_UNIFORM_BLOCKS
                if self.version == GlVersion::V2 =>
            {
                json!(12)
            }
            MAX_COMBINED_UNIFORM_BLOCKS if self.version == GlVersion::V2 => json!(24),
            MAX_UNIFORM_BUFFER_BINDINGS if self.version == GlVersion::V2 => {
                json!(MAX_UBO_BINDINGS as u64)
            }
            MAX_UNIFORM_BLOCK_SIZE if self.version == GlVersion::V2 => json!(16384),
            UNIFORM_BUFFER_OFFSET_ALIGNMENT if self.version == GlVersion::V2 => json!(256),
            MAX_TRANSFORM_FEEDBACK_SEPARATE_ATTRIBS if self.version == GlVersion::V2 => {
                json!(4)
            }
            MAX_TRANSFORM_FEEDBACK_SEPARATE_COMPONENTS
            | MAX_TRANSFORM_FEEDBACK_INTERLEAVED_COMPONENTS
                if self.version == GlVersion::V2 =>
            {
                json!(64)
            }
            MAX_CLIENT_WAIT_TIMEOUT_WEBGL | MAX_SERVER_WAIT_TIMEOUT
                if self.version == GlVersion::V2 =>
            {
                json!(0)
            }
            _ => json!(null),
        }
    }

    /// `readPixels` — RGBA8, bottom-up rows (GL convention), from the bound
    /// framebuffer's colour texture when one is attached. Reads from the
    /// default drawing buffer honour the premultiplied-storage invariant
    /// (`a == 0 ⇒ rgb == 0`); user-FBO reads pass storage through untouched.
    fn op_read_pixels(&self, a: &Value) -> Value {
        let x = arg_i(a, "x", 0);
        let y = arg_i(a, "y", 0);
        let w = arg_i(a, "width", 0);
        let h = arg_h(a, 0);
        if w <= 0 || h <= 0 {
            return json!({ "data": "" });
        }
        // The default drawing buffer is premultiplied storage — WebGL
        // `premultipliedAlpha` defaults to true and the prelude advertises
        // it — so its straight-alpha readback must honour
        // `a == 0 ⇒ rgb == 0`. User-FBO colour textures hold straight values
        // (or premultiplied-by-upload values that already satisfy the
        // invariant), so they pass through untouched (KYVELIX-W147A).
        let (src, sw, sh, premultiplied): (&[u8], u32, u32, bool) = if self.bound_fb != 0 {
            match self
                .framebuffers
                .get(&self.bound_fb)
                .and_then(|f| f.color_tex)
                .and_then(|id| self.textures.get(&id))
            {
                Some(t) if t.is_complete() => (&t.data, t.width, t.height, false),
                _ => return json!({ "data": "" }),
            }
        } else {
            (&self.color, self.width, self.height, true)
        };
        let x0 = x.max(0) as u32;
        let y0 = y.max(0) as u32;
        let x1 = ((x + w) as u32).min(sw);
        let y1 = ((y + h) as u32).min(sh);
        let mut out = Vec::with_capacity((w as usize) * (h as usize) * 4);
        for py in y0..y1 {
            for px in x0..x1 {
                let o = ((py * sw + px) * 4) as usize;
                if o + 3 < src.len() {
                    if premultiplied && src[o + 3] == 0 {
                        // Premultiplied storage guarantees a == 0 ⇒ rgb == 0:
                        // drop stale colour bytes on the way out.
                        out.extend_from_slice(&[0, 0, 0, 0]);
                    } else {
                        out.extend_from_slice(&src[o..o + 4]);
                    }
                } else {
                    out.extend_from_slice(&[0, 0, 0, 0]);
                }
            }
        }
        json!({ "data": b64::encode(&out) })
    }

    /// `texImage2D` / `texSubImage2D`. Payload carries either base64 RGBA
    /// bytes (`data`), base64-encoded image bytes (`image`, KYVELIX-W115A:
    /// PNG/JPEG/GIF/BMP/ICO decoded here), or nothing (`data: null`) for
    /// image/canvas sources, which become opaque black of the given size.
    fn op_tex_image(&mut self, a: &Value, sub: bool) -> Value {
        let target = arg_u(a, "target", 0);
        if target != TEXTURE_2D {
            self.err(INVALID_ENUM);
            return Value::Null;
        }
        let id = self.bound_tex[self.active_unit as usize % MAX_UNITS];
        if id == 0 {
            self.err(INVALID_OPERATION);
            return Value::Null;
        }
        let level = arg_i(a, "level", 0);
        if level != 0 {
            // Only the base level is modelled.
            return Value::Null;
        }
        let w_in = arg_u(a, "width", 0);
        let h_in = arg_u(a, "height", arg_u(a, "h", 0));
        let data = arg_b64(a, "data");
        let image = arg_b64(a, "image");
        if w_in == 0 && h_in == 0 && image.is_empty() {
            return Value::Null;
        }
        if !sub
            && (w_in > MAX_DIM
                || h_in > MAX_DIM
                || (w_in as u64) * (h_in as u64) > MAX_PIXELS)
        {
            self.err(INVALID_VALUE);
            return Value::Null;
        }

        // An encoded image source carries its own dimensions.
        let decoded = if image.is_empty() {
            None
        } else {
            crate::image::decode(&image).ok()
        };
        let (w, h, mut px) = if let Some(img) = decoded {
            (img.width, img.height, img.into_rgba())
        } else if w_in == 0 || h_in == 0 {
            return Value::Null;
        } else {
            let need = (w_in as u64 * h_in as u64 * 4) as usize;
            if data.len() == need {
                (w_in, h_in, data)
            } else if data.is_empty() {
                // Image / canvas / null source: opaque black.
                let mut v = vec![0u8; need];
                for i in (3..v.len()).step_by(4) {
                    v[i] = 255;
                }
                (w_in, h_in, v)
            } else {
                self.err(INVALID_VALUE);
                return Value::Null;
            }
        };
        if self.premultiply {
            for i in (0..px.len()).step_by(4) {
                let af = px[i + 3] as f64 / 255.0;
                px[i] = clamp_u8(px[i] as f64 / 255.0 * af);
                px[i + 1] = clamp_u8(px[i + 1] as f64 / 255.0 * af);
                px[i + 2] = clamp_u8(px[i + 2] as f64 / 255.0 * af);
            }
        }
        if self.flip_y {
            let stride = (w * 4) as usize;
            for row in 0..(h / 2) as usize {
                let a = row * stride;
                let b = (h as usize - 1 - row) * stride;
                for i in 0..stride {
                    px.swap(a + i, b + i);
                }
            }
        }
        let x = arg_i(a, "x", 0).max(0) as u32;
        let y = arg_i(a, "y", 0).max(0) as u32;
        if !sub && self.textures.get(&id).map(|t| t.immutable).unwrap_or(false) {
            // texStorage2D/3D fixed the level-0 image: only texSubImage2D
            // may write into it.
            self.err(INVALID_OPERATION);
            return Value::Null;
        }
        if !sub {
            let old = self
                .textures
                .get(&id)
                .map(|t| t.data.len())
                .unwrap_or(0);
            let other = self.resource_bytes().saturating_sub(old);
            if px.len() > MAX_RESOURCE_BYTES
                || other.saturating_add(px.len()) > MAX_RESOURCE_BYTES
            {
                self.err(OUT_OF_MEMORY);
                return Value::Null;
            }
        }
        if let Some(t) = self.textures.get_mut(&id) {
            if !sub {
                t.width = w;
                t.height = h;
                t.data = px;
            } else if t.is_complete() && x < t.width && y < t.height {
                let cw = w.min(t.width - x);
                let ch = h.min(t.height - y);
                for row in 0..ch {
                    let src_o = (row * w * 4) as usize;
                    let dst_o = (((y + row) * t.width + x) * 4) as usize;
                    let n = (cw * 4) as usize;
                    if src_o + n <= px.len() && dst_o + n <= t.data.len() {
                        t.data[dst_o..dst_o + n].copy_from_slice(&px[src_o..src_o + n]);
                    }
                }
            }
        }
        Value::Null
    }

    /// `uniform1i` / `uniform1f`.
    fn op_uniform_scalar(&mut self, a: &Value) -> Value {
        let loc = arg_u(a, "loc", 0);
        let v = arg_f(a, "v", 0.0);
        let int_mode = arg_b(a, "int", false);
        let prog = match self.cur_program() {
            Some(p) => p,
            None => {
                self.err(INVALID_OPERATION);
                return Value::Null;
            }
        };
        let name = match prog.uniforms.get(loc as usize) {
            Some((n, _)) => n.clone(),
            None => {
                self.err(INVALID_OPERATION);
                return Value::Null;
            }
        };
        let val = if int_mode {
            UVal::I(v as i64)
        } else {
            UVal::F(v)
        };
        if let Some(p) = self.programs.get_mut(&self.current_program) {
            p.uniform_vals.insert(name, val);
        }
        Value::Null
    }

    /// `uniform{2,3,4}f` / `uniform{1,2,3,4}iv` — `v` is a flat array.
    fn op_uniform_vec(&mut self, a: &Value) -> Value {
        let loc = arg_u(a, "loc", 0);
        let int_mode = arg_b(a, "int", false);
        let v = if int_mode {
            arg_ivec(a, "v")
        } else {
            Vec::new()
        };
        let f = if !int_mode {
            arg_fvec(a, "v")
        } else {
            Vec::new()
        };
        let prog = match self.cur_program() {
            Some(p) => p,
            None => {
                self.err(INVALID_OPERATION);
                return Value::Null;
            }
        };
        let name = match prog.uniforms.get(loc as usize) {
            Some((n, _)) => n.clone(),
            None => {
                self.err(INVALID_OPERATION);
                return Value::Null;
            }
        };
        let val = if int_mode { UVal::Is(v) } else { UVal::Fs(f) };
        if let Some(p) = self.programs.get_mut(&self.current_program) {
            p.uniform_vals.insert(name, val);
        }
        Value::Null
    }

    /// `uniformMatrix{2,3,4}fv` — `v` is column-major, matching `Val::Mat`.
    fn op_uniform_mat(&mut self, a: &Value) -> Value {
        let loc = arg_u(a, "loc", 0);
        let v = arg_fvec(a, "v");
        let prog = match self.cur_program() {
            Some(p) => p,
            None => {
                self.err(INVALID_OPERATION);
                return Value::Null;
            }
        };
        let name = match prog.uniforms.get(loc as usize) {
            Some((n, _)) => n.clone(),
            None => {
                self.err(INVALID_OPERATION);
                return Value::Null;
            }
        };
        if let Some(p) = self.programs.get_mut(&self.current_program) {
            p.uniform_vals.insert(name, UVal::Fs(v));
        }
        Value::Null
    }
}

/// Round-and-clamp a [0,1] colour component to a byte.
fn clamp_u8(v: f64) -> u8 {
    if v.is_nan() || v <= 0.0 {
        0
    } else if v >= 1.0 {
        255
    } else {
        (v * 255.0 + 0.5) as u8
    }
}

/// A post-vertex-shader vertex: clip-space position, point size, and the
/// flat varyings in `Program::vs_varyings` order.
struct VOut {
    clip: [f64; 4],
    point_size: f64,
    vary: Vec<f64>,
}

impl GlContext {
    fn op_draw_arrays(&mut self, a: &Value) -> Value {
        self.draw_arrays_instanced(a, 1)
    }

    /// ES 3.00 `drawArraysInstanced(mode, first, count, instancecount)`.
    fn op_draw_arrays_instanced(&mut self, a: &Value) -> Value {
        let n = arg_i(a, "instancecount", 1);
        self.draw_arrays_instanced(a, n.max(1))
    }

    fn draw_arrays_instanced(&mut self, a: &Value, instances: i64) -> Value {
        let mode = arg_u(a, "mode", 0);
        let first = arg_i(a, "first", 0).max(0) as u64;
        let count = arg_i(a, "count", 0);
        if count <= 0 || instances <= 0 {
            return Value::Null;
        }
        if !self.program_ready() {
            self.err(INVALID_OPERATION);
            return Value::Null;
        }
        let count = (count as u64).min(MAX_VERTS_PER_DRAW);
        let instances = (instances as u64).min(MAX_VERTS_PER_DRAW / count.max(1));
        let mut all: Vec<VOut> = Vec::with_capacity((count * instances) as usize);
        for inst in 0..instances {
            match self.run_vertices(None, first, count, inst) {
                Ok(v) => all.extend(v),
                Err(_) => {
                    self.err(INVALID_OPERATION);
                    return Value::Null;
                }
            }
        }
        let (mut surf, target) = self.take_surface();
        draw_primitives(self, &mut surf, mode, &all);
        self.put_surface(surf, target);
        Value::Null
    }

    fn op_draw_elements(&mut self, a: &Value) -> Value {
        self.draw_elements_instanced(a, 1)
    }

    /// ES 3.00 `drawElementsInstanced(mode, count, type, offset, instancecount)`.
    fn op_draw_elements_instanced(&mut self, a: &Value) -> Value {
        let n = arg_i(a, "instancecount", 1);
        self.draw_elements_instanced(a, n.max(1))
    }

    fn draw_elements_instanced(&mut self, a: &Value, instances: i64) -> Value {
        let mode = arg_u(a, "mode", 0);
        let count = arg_i(a, "count", 0);
        let ty = arg_u(a, "type", UNSIGNED_SHORT);
        let offset = arg_i(a, "offset", 0).max(0) as u64;
        if count <= 0 || instances <= 0 {
            return Value::Null;
        }
        if !self.program_ready() {
            self.err(INVALID_OPERATION);
            return Value::Null;
        }
        let count = (count as u64).min(MAX_VERTS_PER_DRAW);
        let instances = (instances as u64).min(MAX_VERTS_PER_DRAW / count.max(1));
        let indices = match self.element_indices(count, ty, offset) {
            Some(ix) => ix,
            None => {
                self.err(INVALID_OPERATION);
                return Value::Null;
            }
        };
        let mut all: Vec<VOut> = Vec::with_capacity((count * instances) as usize);
        for inst in 0..instances {
            match self.run_vertices(Some(&indices), 0, count, inst) {
                Ok(v) => all.extend(v),
                Err(_) => {
                    self.err(INVALID_OPERATION);
                    return Value::Null;
                }
            }
        }
        let (mut surf, target) = self.take_surface();
        draw_primitives(self, &mut surf, mode, &all);
        self.put_surface(surf, target);
        Value::Null
    }

    /// A draw needs a linked program with both stages.
    fn program_ready(&self) -> bool {
        self.cur_program()
            .map(|p| p.linked && p.vs.is_some() && p.fs.is_some())
            .unwrap_or(false)
    }

    /// Read `count` indices from the bound ELEMENT_ARRAY_BUFFER.
    fn element_indices(&self, count: u64, ty: u32, offset: u64) -> Option<Vec<u32>> {
        let id = self.bound_element_buffer;
        if id == 0 {
            return None;
        }
        let buf = self.buffers.get(&id)?;
        let size = match ty {
            UNSIGNED_BYTE => 1usize,
            UNSIGNED_SHORT => 2,
            UNSIGNED_INT => 4,
            _ => return None,
        };
        let mut out = Vec::with_capacity(count as usize);
        for i in 0..count as usize {
            let o = offset as usize + i * size;
            let v = match ty {
                UNSIGNED_BYTE => *buf.data.get(o)? as u32,
                UNSIGNED_SHORT => {
                    let b = buf.data.get(o..o + 2)?;
                    u16::from_le_bytes([b[0], b[1]]) as u32
                }
                _ => {
                    let b = buf.data.get(o..o + 4)?;
                    u32::from_le_bytes([b[0], b[1], b[2], b[3]])
                }
            };
            out.push(v);
        }
        Some(out)
    }

    /// Run the vertex shader for `count` vertices (explicit indices, or
    /// `first..first+count` for drawArrays).
    fn run_vertices(
        &self,
        indices: Option<&[u32]>,
        first: u64,
        count: u64,
        instance: u64,
    ) -> Result<Vec<VOut>, String> {
        let prog = self
            .cur_program()
            .ok_or_else(|| "gl: no program".to_string())?;
        let vs = prog
            .vs
            .as_ref()
            .ok_or_else(|| "gl: no vertex shader".to_string())?;
        let texs = self.texture_snapshot();
        let mut it = Interp::new(
            vs,
            Stage::Vertex,
            seed_stage_globals(vs, Stage::Vertex, &prog.uniform_vals, None),
            HashMap::new(),
            &texs,
        );
        eval_consts(&mut it, vs);
        let mut out = Vec::with_capacity(count as usize);
        for i in 0..count {
            let vi = match indices {
                Some(ix) => ix.get(i as usize).copied().unwrap_or(0) as u64,
                None => first + i,
            };
            it.attributes.clear();
            for (name, ty, loc) in &prog.attribs {
                let v = self.fetch_attrib(*loc as usize, vi, instance, *ty);
                it.attributes.insert(name.clone(), v);
            }
            it.globals.insert(
                "gl_Position".to_string(),
                Val::Vec(vec![0.0, 0.0, 0.0, 1.0]),
            );
            // ES 3.00 per-instance counter (always present; ES 1.00 shaders
            // simply never read it).
            it.globals
                .insert("gl_InstanceID".to_string(), Val::Int(instance as i64));
            // Reset the varyings so a conditional write in one invocation
            // cannot leak into the next vertex.
            for (name, ty) in &prog.vs_varyings {
                it.globals.insert(name.clone(), Val::zero(*ty));
            }
            it.discarded = false;
            it.steps = 0;
            it.run_main()?;
            let pos = it
                .globals
                .get("gl_Position")
                .map(|v| v.floats())
                .unwrap_or_default();
            let clip = [
                pos.first().copied().unwrap_or(0.0),
                pos.get(1).copied().unwrap_or(0.0),
                pos.get(2).copied().unwrap_or(0.0),
                pos.get(3).copied().unwrap_or(1.0),
            ];
            let point_size = it
                .globals
                .get("gl_PointSize")
                .map(|v| v.as_f64())
                .unwrap_or(1.0);
            let mut vary = Vec::with_capacity(prog.vs_varyings.len());
            for (name, _ty) in &prog.vs_varyings {
                vary.extend(it.globals.get(name).map(|v| v.floats()).unwrap_or_default());
            }
            out.push(VOut {
                clip,
                point_size,
                vary,
            });
        }
        Ok(out)
    }

    /// Fetch vertex attribute `loc` for vertex `vi` from its bound buffer.
    /// Disabled arrays (and unbound buffers) read the generic value, which
    /// defaults to (0, 0, 0, 1).
    fn fetch_attrib(&self, loc: usize, vi: u64, inst: u64, ty: Ty) -> Val {
        let n = ty.components().max(1);
        let st = &self.attribs[loc];
        let generic = &self.generic_attrib[loc];
        if !st.enabled {
            return pad_vec(generic, ty);
        }
        let buf = match st.buffer.and_then(|id| self.buffers.get(&id)) {
            Some(b) => b,
            None => return pad_vec(generic, ty),
        };
        let comp_size = st.type_size();
        let stride = if st.stride == 0 {
            st.size as u64 * comp_size
        } else {
            st.stride as u64
        };
        // ES 3.00 divisor: a per-instance attribute advances once every
        // `divisor` instances instead of per vertex.
        let vi = if st.divisor == 0 {
            vi
        } else {
            inst / st.divisor as u64
        };
        let base = st.offset + vi * stride;
        // Integer attributes (`vertexAttribIPointer`) read raw ints; float
        // attributes keep the normalize/convert path.
        let int_attrib = matches!(
            st.ty,
            INT | UNSIGNED_INT | BYTE | UNSIGNED_BYTE | SHORT | UNSIGNED_SHORT
        ) && !st.normalized
            && ty.base_scalar() == Ty::Int;
        let mut vals: Vec<f64> = Vec::with_capacity(st.size as usize);
        for c in 0..st.size as u64 {
            let o = base + c * comp_size;
            let raw: f64 = match st.ty {
                BYTE => i8::from_le_bytes([*buf.data.get(o as usize).unwrap_or(&0)]) as f64,
                UNSIGNED_BYTE => *buf.data.get(o as usize).unwrap_or(&0) as f64,
                SHORT => {
                    let b = buf.data.get(o as usize..o as usize + 2).unwrap_or(&[0, 0]);
                    i16::from_le_bytes([b[0], b[1]]) as f64
                }
                UNSIGNED_SHORT => {
                    let b = buf.data.get(o as usize..o as usize + 2).unwrap_or(&[0, 0]);
                    u16::from_le_bytes([b[0], b[1]]) as f64
                }
                INT => {
                    let b = buf
                        .data
                        .get(o as usize..o as usize + 4)
                        .unwrap_or(&[0, 0, 0, 0]);
                    i32::from_le_bytes([b[0], b[1], b[2], b[3]]) as f64
                }
                UNSIGNED_INT => {
                    let b = buf
                        .data
                        .get(o as usize..o as usize + 4)
                        .unwrap_or(&[0, 0, 0, 0]);
                    u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as f64
                }
                _ => {
                    let b = buf
                        .data
                        .get(o as usize..o as usize + 4)
                        .unwrap_or(&[0, 0, 0, 0]);
                    f32::from_le_bytes([b[0], b[1], b[2], b[3]]) as f64
                }
            };
            let v = if st.normalized {
                match st.ty {
                    UNSIGNED_BYTE => raw / 255.0,
                    BYTE => (raw / 127.0).clamp(-1.0, 1.0),
                    UNSIGNED_SHORT => raw / 65535.0,
                    SHORT => (raw / 32767.0).clamp(-1.0, 1.0),
                    UNSIGNED_INT => raw / 4294967295.0,
                    INT => (raw / 2147483647.0).clamp(-1.0, 1.0),
                    _ => raw,
                }
            } else {
                raw
            };
            vals.push(v);
        }
        // GL pads short reads with (0, 0, 0, 1).
        while vals.len() < 4 {
            vals.push(if vals.len() == 3 { 1.0 } else { 0.0 });
        }
        if int_attrib {
            let iv: Vec<i64> = vals[..n.min(4)].iter().map(|v| *v as i64).collect();
            return Val::IVec(iv);
        }
        pad_vec(&vals[..n.min(4)], ty)
    }
}

/// A vertex in window space: pixel centre coordinates, clip w (for the
/// perspective correction) and window depth in [0, 1].
#[derive(Clone, Copy)]
struct SW {
    x: f64,
    y: f64,
    w: f64,
    z: f64,
}

/// Assemble primitives per `mode` and rasterize them.
fn draw_primitives(ctx: &GlContext, surf: &mut Surface, mode: u32, verts: &[VOut]) {
    let prog = match ctx.cur_program() {
        Some(p) if p.linked => p,
        _ => return,
    };
    let fs = match prog.fs.as_ref() {
        Some(f) => f,
        None => return,
    };
    // Window-space transform; a vertex at w <= 0 is behind the eye — there is
    // no clipper, so primitives touching one are dropped.
    let mut sw: Vec<Option<SW>> = Vec::with_capacity(verts.len());
    for v in verts {
        sw.push(window_xform(&v.clip, &ctx.viewport));
    }
    let texs = ctx.texture_snapshot();
    let fg = seed_stage_globals(fs, Stage::Fragment, &prog.uniform_vals, None);
    let mut it = Interp::new(fs, Stage::Fragment, fg, HashMap::new(), &texs);
    eval_consts(&mut it, fs);
    let out_name = fs
        .frag_out
        .clone()
        .unwrap_or_else(|| "gl_FragColor".to_string());
    let nvary: usize = prog
        .fs_varyings
        .iter()
        .map(|(_, t)| t.components().max(1))
        .sum();
    let mut budget: u64 = 0;

    match mode {
        POINTS => {
            for (i, v) in verts.iter().enumerate() {
                if let Some(s) = sw[i] {
                    rast_point(
                        ctx,
                        surf,
                        prog,
                        &mut it,
                        &out_name,
                        s,
                        v.point_size,
                        &v.vary,
                        nvary,
                    );
                }
            }
        }
        LINES | LINE_STRIP | LINE_LOOP => {
            let n = verts.len();
            if n < 2 {
                return;
            }
            let mut pairs: Vec<(usize, usize)> =
                (0..n.saturating_sub(1)).map(|i| (i, i + 1)).collect();
            if mode == LINE_LOOP {
                pairs.push((n - 1, 0));
            }
            for (i, j) in pairs {
                if let (Some(a), Some(b)) = (sw[i], sw[j]) {
                    rast_line(
                        ctx,
                        surf,
                        prog,
                        &mut it,
                        &out_name,
                        a,
                        b,
                        &verts[i].vary,
                        &verts[j].vary,
                        nvary,
                    );
                }
            }
        }
        TRIANGLES | TRIANGLE_STRIP | TRIANGLE_FAN => {
            let tris = tri_indices(mode, verts.len());
            for t in tris {
                let (a, b, c) = match (sw[t[0]], sw[t[1]], sw[t[2]]) {
                    (Some(a), Some(b), Some(c)) => (a, b, c),
                    _ => continue,
                };
                rast_triangle(
                    ctx,
                    surf,
                    prog,
                    &mut it,
                    &out_name,
                    [a, b, c],
                    [&verts[t[0]].vary, &verts[t[1]].vary, &verts[t[2]].vary],
                    nvary,
                    &mut budget,
                );
            }
        }
        _ => {}
    }
}

/// Clip-space → window space. `None` when the vertex is at/behind the eye.
fn window_xform(clip: &[f64; 4], vp: &[i32; 4]) -> Option<SW> {
    let w = clip[3];
    if !w.is_finite() || w <= 0.0 {
        return None;
    }
    let inv = 1.0 / w;
    let ndc_x = clip[0] * inv;
    let ndc_y = clip[1] * inv;
    let ndc_z = clip[2] * inv;
    let x = vp[0] as f64 + (ndc_x + 1.0) * 0.5 * vp[2] as f64;
    let y = vp[1] as f64 + (ndc_y + 1.0) * 0.5 * vp[3] as f64;
    let z = (ndc_z + 1.0) * 0.5;
    if !x.is_finite() || !y.is_finite() {
        return None;
    }
    Some(SW {
        x,
        y,
        w,
        z: z.clamp(0.0, 1.0),
    })
}

/// Triangle index triples for the three triangle modes.
fn tri_indices(mode: u32, n: usize) -> Vec<[usize; 3]> {
    let mut out = Vec::new();
    match mode {
        TRIANGLES => {
            let mut i = 0;
            while i + 2 < n {
                out.push([i, i + 1, i + 2]);
                i += 3;
            }
        }
        TRIANGLE_STRIP => {
            let mut i = 0;
            while i + 2 < n {
                if i % 2 == 0 {
                    out.push([i, i + 1, i + 2]);
                } else {
                    out.push([i + 1, i, i + 2]);
                }
                i += 1;
            }
        }
        TRIANGLE_FAN if n >= 3 => {
            for i in 1..n - 1 {
                out.push([0, i, i + 1]);
            }
        }
        _ => {}
    }
    out
}

/// Perspective-correct interpolation weights for a point inside a triangle.
fn barycentric(p0: SW, p1: SW, p2: SW, fx: f64, fy: f64) -> Option<(f64, f64, f64)> {
    let area = (p1.x - p0.x) * (p2.y - p0.y) - (p2.x - p0.x) * (p1.y - p0.y);
    if area.abs() < 1e-12 {
        return None;
    }
    let l0 = (p1.x - fx) * (p2.y - fy) - (p2.x - fx) * (p1.y - fy);
    let l1 = (p2.x - fx) * (p0.y - fy) - (p0.x - fx) * (p2.y - fy);
    let l2 = (p0.x - fx) * (p1.y - fy) - (p1.x - fx) * (p0.y - fy);
    let eps = -1e-9 * area.abs();
    if l0 < eps || l1 < eps || l2 < eps {
        return None;
    }
    Some((l0 / area, l1 / area, l2 / area))
}

/// Rasterize one triangle: bounding-box scan with perspective-correct
/// varyings, then the fixed-function tests per fragment.
#[allow(clippy::too_many_arguments)]
fn rast_triangle(
    ctx: &GlContext,
    surf: &mut Surface,
    prog: &Program,
    it: &mut Interp,
    out_name: &str,
    p: [SW; 3],
    vary: [&[f64]; 3],
    nvary: usize,
    budget: &mut u64,
) {
    if ctx.cull && !is_front(&ctx.front_face, p) {
        return;
    }
    let min_x = p[0].x.min(p[1].x).min(p[2].x).floor().max(0.0) as i64;
    let max_x = p[0].x.max(p[1].x).max(p[2].x).ceil().min(surf.w as f64) as i64;
    let min_y = p[0].y.min(p[1].y).min(p[2].y).floor().max(0.0) as i64;
    let max_y = p[0].y.max(p[1].y).max(p[2].y).ceil().min(surf.h as f64) as i64;
    let (sx0, sy0, sx1, sy1) = ctx.scissor_px(surf);
    let x0 = min_x.max(sx0 as i64);
    let x1 = max_x.min(sx1 as i64);
    let y0 = min_y.max(sy0 as i64);
    let y1 = max_y.min(sy1 as i64);
    let iw = [1.0 / p[0].w, 1.0 / p[1].w, 1.0 / p[2].w];

    for py in y0..y1 {
        for px in x0..x1 {
            let fx = px as f64 + 0.5;
            let fy = py as f64 + 0.5;
            let (l0, l1, l2) = match barycentric(p[0], p[1], p[2], fx, fy) {
                Some(b) => b,
                None => continue,
            };
            *budget += 1;
            if *budget > MAX_FRAGS_PER_DRAW {
                return;
            }
            let d = l0 * iw[0] + l1 * iw[1] + l2 * iw[2];
            if d.abs() < 1e-12 {
                continue;
            }
            let c0 = l0 * iw[0] / d;
            let c1 = l1 * iw[1] / d;
            let c2 = l2 * iw[2] / d;
            let z = l0 * p[0].z + l1 * p[1].z + l2 * p[2].z;
            let iv: Vec<f64> = (0..nvary)
                .map(|k| {
                    c0 * vary[0].get(k).copied().unwrap_or(0.0)
                        + c1 * vary[1].get(k).copied().unwrap_or(0.0)
                        + c2 * vary[2].get(k).copied().unwrap_or(0.0)
                })
                .collect();
            shade_fragment(
                ctx,
                surf,
                prog,
                it,
                out_name,
                &iv,
                px as u32,
                py as u32,
                fx,
                fy,
                z,
                1.0 / d,
            );
        }
    }
}

/// Rasterize a line as the set of pixels within half a width of the segment.
#[allow(clippy::too_many_arguments)]
fn rast_line(
    ctx: &GlContext,
    surf: &mut Surface,
    prog: &Program,
    it: &mut Interp,
    out_name: &str,
    a: SW,
    b: SW,
    va: &[f64],
    vb: &[f64],
    nvary: usize,
) {
    let half = (ctx.line_width / 2.0).max(0.5);
    let min_x = a.x.min(b.x).floor().max(0.0) as i64 - half.ceil() as i64;
    let max_x = a.x.max(b.x).ceil().min(surf.w as f64) as i64 + half.ceil() as i64;
    let min_y = a.y.min(b.y).floor().max(0.0) as i64 - half.ceil() as i64;
    let max_y = a.y.max(b.y).ceil().min(surf.h as f64) as i64 + half.ceil() as i64;
    let (sx0, sy0, sx1, sy1) = ctx.scissor_px(surf);
    let dx = b.x - a.x;
    let dy = b.y - a.y;
    let len2 = dx * dx + dy * dy;
    let mut budget: u64 = 0;
    for py in (min_y.max(sy0 as i64))..(max_y.min(sy1 as i64)) {
        for px in (min_x.max(sx0 as i64))..(max_x.min(sx1 as i64)) {
            let fx = px as f64 + 0.5;
            let fy = py as f64 + 0.5;
            let t = if len2 <= 1e-12 {
                0.0
            } else {
                (((fx - a.x) * dx + (fy - a.y) * dy) / len2).clamp(0.0, 1.0)
            };
            let cx = a.x + t * dx;
            let cy = a.y + t * dy;
            let dist2 = (fx - cx) * (fx - cx) + (fy - cy) * (fy - cy);
            if dist2 > half * half {
                continue;
            }
            budget += 1;
            if budget > MAX_FRAGS_PER_DRAW {
                return;
            }
            // Perspective-correct along the segment.
            let wa = 1.0 / a.w;
            let wb = 1.0 / b.w;
            let d = wa * (1.0 - t) + wb * t;
            if d.abs() < 1e-12 {
                continue;
            }
            let ca = wa * (1.0 - t) / d;
            let cb = wb * t / d;
            let z = (1.0 - t) * a.z + t * b.z;
            let iv: Vec<f64> = (0..nvary)
                .map(|k| {
                    ca * va.get(k).copied().unwrap_or(0.0) + cb * vb.get(k).copied().unwrap_or(0.0)
                })
                .collect();
            shade_fragment(
                ctx,
                surf,
                prog,
                it,
                out_name,
                &iv,
                px as u32,
                py as u32,
                fx,
                fy,
                z,
                1.0 / d,
            );
        }
    }
}

/// Rasterize a point as a `point_size` square centred on the vertex.
#[allow(clippy::too_many_arguments)]
fn rast_point(
    ctx: &GlContext,
    surf: &mut Surface,
    prog: &Program,
    it: &mut Interp,
    out_name: &str,
    s: SW,
    point_size: f64,
    vary: &[f64],
    nvary: usize,
) {
    // gl_PointSize is the side of the square, in pixels.
    let half = (point_size.max(1.0) * 0.5).min(64.0);
    let (sx0, sy0, sx1, sy1) = ctx.scissor_px(surf);
    let x0 = (s.x - half).floor().max(0.0).max(sx0 as f64) as i64;
    let x1 = (s.x + half).ceil().min(surf.w as f64).min(sx1 as f64) as i64;
    let y0 = (s.y - half).floor().max(0.0).max(sy0 as f64) as i64;
    let y1 = (s.y + half).ceil().min(surf.h as f64).min(sy1 as f64) as i64;
    let mut budget: u64 = 0;
    for py in y0..y1 {
        for px in x0..x1 {
            budget += 1;
            if budget > MAX_FRAGS_PER_DRAW {
                return;
            }
            let iv = vary.to_vec();
            let _ = nvary;
            shade_fragment(
                ctx,
                surf,
                prog,
                it,
                out_name,
                &iv,
                px as u32,
                py as u32,
                px as f64 + 0.5,
                py as f64 + 0.5,
                s.z,
                1.0 / s.w,
            );
        }
    }
}

/// Front-face test: signed window area vs the `frontFace` orientation.
fn is_front(front_face: &u32, p: [SW; 3]) -> bool {
    let area = (p[1].x - p[0].x) * (p[2].y - p[0].y) - (p[2].x - p[0].x) * (p[1].y - p[0].y);
    let ccw = area > 0.0;
    ccw == (*front_face == CCW)
}

impl GlContext {
    /// The scissor rectangle in pixels, clamped to the surface. Returns
    /// `(x0, y0, x1, y1)` — half-open.
    fn scissor_px(&self, surf: &Surface) -> (u32, u32, u32, u32) {
        if !self.scissor_test {
            return (0, 0, surf.w, surf.h);
        }
        let x0 = self.scissor[0].max(0) as u32;
        let y0 = self.scissor[1].max(0) as u32;
        let x1 = (self.scissor[0] as i64 + self.scissor[2] as i64).clamp(0, surf.w as i64) as u32;
        let y1 = (self.scissor[1] as i64 + self.scissor[3] as i64).clamp(0, surf.h as i64) as u32;
        (x0.min(surf.w), y0.min(surf.h), x1, y1)
    }
}

/// Shade one fragment and run it through the per-fragment tests.
#[allow(clippy::too_many_arguments)]
fn shade_fragment(
    ctx: &GlContext,
    surf: &mut Surface,
    prog: &Program,
    it: &mut Interp,
    out_name: &str,
    iv: &[f64],
    px: u32,
    py: u32,
    fx: f64,
    fy: f64,
    z: f64,
    w: f64,
) {
    if px >= surf.w || py >= surf.h {
        return;
    }
    // Seed the interpolated varyings (flat, in fs_varyings order).
    let mut off = 0usize;
    for (name, ty) in &prog.fs_varyings {
        let n = ty.components().max(1);
        let end = (off + n).min(iv.len());
        let slice = if off < iv.len() {
            &iv[off..end]
        } else {
            &[][..0]
        };
        it.globals.insert(name.clone(), pad_vec(slice, *ty));
        off += n;
    }
    it.frag_coord = (fx, fy);
    it.frag_z = z;
    it.frag_w = w;
    it.discarded = false;
    it.steps = 0;
    it.sync_frag_builtins();
    if it.run_main().is_err() || it.discarded {
        return;
    }
    let col = it
        .globals
        .get(out_name)
        .map(|v| v.floats())
        .unwrap_or_default();
    let mut rgba = [0.0f64; 4];
    for (i, slot) in rgba.iter_mut().enumerate() {
        *slot = col
            .get(i)
            .copied()
            .unwrap_or(if i == 3 { 1.0 } else { 0.0 });
    }

    let n = (surf.w * surf.h) as usize;
    let idx = (py * surf.w + px) as usize;

    // ---- stencil test ----
    let mut zfail_op: Option<u32> = None;
    if ctx.stencil_test {
        if surf.stencil.is_none() {
            surf.stencil = Some(vec![0u8; n]);
        }
        let s = surf.stencil.as_mut().unwrap();
        let sv = s[idx] as u32;
        if !test_fn(
            ctx.stencil_func,
            (ctx.stencil_ref as u32 & ctx.stencil_mask) as f64,
            (sv & ctx.stencil_mask) as f64,
        ) {
            s[idx] = stencil_op(
                ctx.stencil_fail,
                sv,
                ctx.stencil_ref as u32,
                ctx.stencil_wmask,
            ) as u8;
            return;
        }
        zfail_op = Some(ctx.stencil_zfail);
    }

    // ---- depth test ----
    let mut depth_ok = true;
    if ctx.depth_test {
        if surf.depth.is_none() {
            surf.depth = Some(vec![1.0f32; n]);
        }
        let d = surf.depth.as_mut().unwrap();
        depth_ok = test_fn(ctx.depth_func, z, d[idx] as f64);
        if depth_ok && ctx.depth_mask {
            d[idx] = z as f32;
        }
    }
    if !depth_ok {
        if let Some(op) = zfail_op {
            let s = surf.stencil.as_mut().unwrap();
            let sv = s[idx] as u32;
            s[idx] = stencil_op(op, sv, ctx.stencil_ref as u32, ctx.stencil_wmask) as u8;
        }
        return;
    }
    if ctx.stencil_test {
        let s = surf.stencil.as_mut().unwrap();
        let sv = s[idx] as u32;
        s[idx] = stencil_op(
            ctx.stencil_zpass,
            sv,
            ctx.stencil_ref as u32,
            ctx.stencil_wmask,
        ) as u8;
    }

    // ---- blend + write ----
    let o = idx * 4;
    let mut out = rgba;
    if ctx.blend && o + 3 < surf.color.len() {
        let dstc = [
            surf.color[o] as f64 / 255.0,
            surf.color[o + 1] as f64 / 255.0,
            surf.color[o + 2] as f64 / 255.0,
            surf.color[o + 3] as f64 / 255.0,
        ];
        let sf = blend_factor(ctx.blend_src_rgb, rgba, dstc, ctx.blend_color);
        let df = blend_factor(ctx.blend_dst_rgb, rgba, dstc, ctx.blend_color);
        let sfa = blend_factor(ctx.blend_src_a, rgba, dstc, ctx.blend_color);
        let dfa = blend_factor(ctx.blend_dst_a, rgba, dstc, ctx.blend_color);
        for c in 0..3 {
            out[c] = blend_eq(ctx.blend_eq_rgb, rgba[c] * sf[c], dstc[c] * df[c]);
        }
        out[3] = blend_eq(ctx.blend_eq_a, rgba[3] * sfa[3], dstc[3] * dfa[3]);
    }
    if o + 3 < surf.color.len() {
        surf.color[o] = clamp_u8(out[0]);
        surf.color[o + 1] = clamp_u8(out[1]);
        surf.color[o + 2] = clamp_u8(out[2]);
        surf.color[o + 3] = clamp_u8(out[3]);
    }
}

/// Depth / stencil comparison.
fn test_fn(func: u32, a: f64, b: f64) -> bool {
    match func {
        NEVER => false,
        LESS => a < b,
        EQUAL => (a - b).abs() < 1e-9,
        LEQUAL => a <= b,
        GREATER => a > b,
        NOTEQUAL => (a - b).abs() >= 1e-9,
        GEQUAL => a >= b,
        _ => true, // ALWAYS
    }
}

/// Stencil-buffer update op.
fn stencil_op(op: u32, cur: u32, refv: u32, mask: u32) -> u32 {
    let m = mask & 0xFF;
    match op {
        ZERO_STENCIL => 0,
        STENCIL_REPLACE => refv & m,
        INCR => (cur & m) + 1,
        DECR => (cur & m).saturating_sub(1),
        INVERT => !cur & m,
        _ => cur, // KEEP
    }
}

/// Blend factor for one channel group.
fn blend_factor(f: u32, src: [f64; 4], dst: [f64; 4], cc: [f64; 4]) -> [f64; 4] {
    match f {
        ZERO => [0.0; 4],
        ONE => [1.0; 4],
        SRC_COLOR => src,
        ONE_MINUS_SRC_COLOR => [1.0 - src[0], 1.0 - src[1], 1.0 - src[2], 1.0 - src[3]],
        DST_COLOR => dst,
        ONE_MINUS_DST_COLOR => [1.0 - dst[0], 1.0 - dst[1], 1.0 - dst[2], 1.0 - dst[3]],
        SRC_ALPHA => [src[3]; 4],
        ONE_MINUS_SRC_ALPHA => [1.0 - src[3]; 4],
        DST_ALPHA => [dst[3]; 4],
        ONE_MINUS_DST_ALPHA => [1.0 - dst[3]; 4],
        CONSTANT_COLOR => cc,
        ONE_MINUS_CONSTANT_COLOR => [1.0 - cc[0], 1.0 - cc[1], 1.0 - cc[2], 1.0 - cc[3]],
        CONSTANT_ALPHA => [cc[3]; 4],
        ONE_MINUS_CONSTANT_ALPHA => [1.0 - cc[3]; 4],
        SRC_ALPHA_SATURATE => {
            let a = src[3].min(1.0 - dst[3]);
            [a, a, a, 1.0]
        }
        _ => [1.0; 4],
    }
}

/// Blend equation.
fn blend_eq(mode: u32, s: f64, d: f64) -> f64 {
    let v = match mode {
        FUNC_SUBTRACT => s - d,
        FUNC_REVERSE_SUBTRACT => d - s,
        MIN => s.min(d),
        MAX => s.max(d),
        _ => s + d, // FUNC_ADD
    };
    v.clamp(0.0, 1.0)
}

/// Owns every live [`GlContext`] for one process. The CDP host fn
/// `__kyvelix_gl(ctx, op, json)` addresses a context by the id `create`
/// handed back to JS.
///
/// KYVELIX-W553A: contexts are tagged with an `owner` (tab/context
/// generation); [`close_owner`](Self::close_owner) drops all contexts of a
/// closed tab, [`clear`](Self::clear) drops everything, and creation is
/// bounded by [`MAX_CONTEXTS`] / [`MAX_CONTEXT_BYTES`] (oldest contexts are
/// evicted) so a page leaking `WebGLRenderingContext`s cannot grow forever.
pub struct GlManager {
    ctxs: HashMap<u32, GlContext>,
    owners: HashMap<u32, u64>,
    next: u32,
}

impl Default for GlManager {
    fn default() -> Self {
        GlManager::new()
    }
}

impl GlManager {
    pub fn new() -> Self {
        GlManager {
            ctxs: HashMap::new(),
            owners: HashMap::new(),
            next: 1,
        }
    }

    /// Create a context with a `w` x `h` drawing buffer; returns its id.
    pub fn create(&mut self, w: u32, h: u32) -> u32 {
        self.create_for(0, w, h)
    }

    /// Create a WebGL 2.0 (ES 3.00) context.
    pub fn create_v2(&mut self, w: u32, h: u32) -> u32 {
        self.create_v2_for(0, w, h)
    }

    /// Create a context owned by `owner` (a tab/context generation).
    pub fn create_for(&mut self, owner: u64, w: u32, h: u32) -> u32 {
        self.create_version(owner, w, h, GlVersion::V1)
    }

    /// Create a WebGL 2.0 context owned by `owner`.
    pub fn create_v2_for(&mut self, owner: u64, w: u32, h: u32) -> u32 {
        self.create_version(owner, w, h, GlVersion::V2)
    }

    fn create_version(&mut self, owner: u64, w: u32, h: u32, version: GlVersion) -> u32 {
        let ctx = GlContext::with_version(w, h, version);
        let add = ctx.memory_bytes();
        while !self.ctxs.is_empty()
            && (self.ctxs.len() >= MAX_CONTEXTS
                || self.total_bytes().saturating_add(add) > MAX_CONTEXT_BYTES)
        {
            let Some(oldest) = self.ctxs.keys().min().copied() else {
                break;
            };
            self.ctxs.remove(&oldest);
            self.owners.remove(&oldest);
        }
        let id = self.next;
        self.next += 1;
        self.ctxs.insert(id, ctx);
        self.owners.insert(id, owner);
        id
    }

    /// Drop a context (its WebGL object was garbage-collected / lost).
    pub fn destroy(&mut self, id: u32) {
        self.ctxs.remove(&id);
        self.owners.remove(&id);
    }

    /// Drop every context owned by `owner` (tab/context close).
    pub fn close_owner(&mut self, owner: u64) -> usize {
        let ids: Vec<u32> = self
            .owners
            .iter()
            .filter_map(|(id, o)| (*o == owner).then_some(*id))
            .collect();
        for id in &ids {
            self.ctxs.remove(id);
            self.owners.remove(id);
        }
        ids.len()
    }

    /// Drop every context and release map capacity.
    pub fn clear(&mut self) -> usize {
        let n = self.ctxs.len();
        self.ctxs.clear();
        self.ctxs.shrink_to_fit();
        self.owners.clear();
        self.owners.shrink_to_fit();
        n
    }

    /// Number of live contexts.
    pub fn len(&self) -> usize {
        self.ctxs.len()
    }

    pub fn owner_len(&self, owner: u64) -> usize {
        self.owners.values().filter(|o| **o == owner).count()
    }

    /// Total drawing-buffer bytes across all retained contexts.
    pub fn total_bytes(&self) -> usize {
        self.ctxs.values().map(GlContext::memory_bytes).sum()
    }

    pub fn get(&self, id: u32) -> Option<&GlContext> {
        self.ctxs.get(&id)
    }

    pub fn is_empty(&self) -> bool {
        self.ctxs.is_empty()
    }

    /// Dispatch one op to context `id`. Unknown ids are a no-op that
    /// reports an error rather than panicking.
    ///
    /// `create` / `destroy` are MANAGER-level ops: JS addresses the manager
    /// with context id 0 (it has no context id yet), so they are answered
    /// here instead of being looked up in `ctxs`.
    pub fn call(&mut self, id: u32, op: &str, a: &Value) -> Value {
        match op {
            "create" => {
                let w = arg_u(a, "w", 300);
                let h = arg_u(a, "h", arg_u(a, "height", 150));
                // `version: 2` (or `webgl2: true`) selects the ES 3.00
                // context generation; anything else is WebGL 1.0.
                let v2 = arg_u(a, "version", 0) == 2 || arg_b(a, "webgl2", false);
                let owner = arg_u(a, "owner", 0) as u64;
                let id = if v2 {
                    self.create_v2_for(owner, w, h)
                } else {
                    self.create_for(owner, w, h)
                };
                return json!({ "id": id });
            }
            "destroy" => {
                // The payload id wins (JS may address the manager with 0),
                // falling back to the addressing id.
                let target = arg_u(a, "id", id);
                if target != 0 {
                    self.destroy(target);
                }
                return json!({ "ok": true });
            }
            "closeOwner" => {
                let owner = arg_u(a, "owner", 0) as u64;
                return json!({ "freed": self.close_owner(owner) });
            }
            // NOTE: manager ops must not shadow GL entry points (`clear` is
            // the drawing-buffer clear); teardown-everything is `clearAll`.
            "clearAll" => return json!({ "freed": self.clear() }),
            "stats" => {
                return json!({
                    "len": self.ctxs.len(),
                    "bytes": self.total_bytes(),
                    "owners": self.owners.len(),
                });
            }
            "len" => return json!(self.ctxs.len()),
            _ => {}
        }
        match self.ctxs.get_mut(&id) {
            Some(c) => c.call(op, a),
            None => json!({ "err": "no gl context" }),
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    const VS_TRI: &str = r#"
attribute vec2 aPos;
void main() {
    gl_Position = vec4(aPos, 0.0, 1.0);
}
"#;

    const FS_RED: &str = r#"
precision mediump float;
void main() {
    gl_FragColor = vec4(1.0, 0.0, 0.0, 1.0);
}
"#;

    fn id_of(v: &Value) -> u32 {
        v.get("id").and_then(|x| x.as_u64()).unwrap_or(0) as u32
    }

    fn make_program(c: &mut GlContext, vs_src: &str, fs_src: &str) -> u32 {
        let vs = id_of(&c.call("createShader", &json!({ "type": VERTEX_SHADER })));
        c.call("shaderSource", &json!({ "id": vs, "src": vs_src }));
        c.call("compileShader", &json!({ "id": vs }));
        let fs = id_of(&c.call("createShader", &json!({ "type": FRAGMENT_SHADER })));
        c.call("shaderSource", &json!({ "id": fs, "src": fs_src }));
        c.call("compileShader", &json!({ "id": fs }));
        let p = id_of(&c.call("createProgram", &json!({})));
        c.call("attachShader", &json!({ "program": p, "shader": vs }));
        c.call("attachShader", &json!({ "program": p, "shader": fs }));
        c.call("linkProgram", &json!({ "id": p }));
        p
    }

    /// Upload `verts` (flat f32 pairs) and point attribute 0 at it.
    fn upload_attr(c: &mut GlContext, verts: &[f32]) {
        let mut bytes = Vec::with_capacity(verts.len() * 4);
        for v in verts {
            bytes.extend_from_slice(&v.to_le_bytes());
        }
        let buf = id_of(&c.call("createBuffer", &json!({})));
        c.call("bindBuffer", &json!({ "target": ARRAY_BUFFER, "id": buf }));
        c.call(
            "bufferData",
            &json!({ "target": ARRAY_BUFFER, "data": b64::encode(&bytes) }),
        );
        c.call(
            "vertexAttribPointer",
            &json!({ "index": 0, "size": 2, "type": FLOAT, "normalized": false, "stride": 0, "offset": 0 }),
        );
        c.call("enableVertexAttribArray", &json!({ "index": 0 }));
    }

    /// readPixels the whole buffer, returning tightly packed RGBA8.
    fn read_all(c: &mut GlContext) -> Vec<u8> {
        let r = c.call(
            "readPixels",
            &json!({ "x": 0, "y": 0, "width": c.width(), "height": c.height() }),
        );
        let s = r.get("data").and_then(|v| v.as_str()).unwrap_or("");
        b64::decode(s)
    }

    fn px(data: &[u8], w: u32, x: u32, y: u32) -> [u8; 4] {
        let o = ((y * w + x) * 4) as usize;
        [data[o], data[o + 1], data[o + 2], data[o + 3]]
    }

    /// Clear the colour buffer and draw a 3-vertex triangle with whatever
    /// VAO/attribute state is currently bound. Used by the VAO tests, where
    /// the point is to observe *only* the state under test.
    fn clear_and_draw(c: &mut GlContext) {
        c.call("clear", &json!({ "mask": COLOR_BUFFER_BIT }));
        c.call(
            "drawArrays",
            &json!({ "mode": TRIANGLES, "first": 0, "count": 3 }),
        );
    }

    /// The permanent W88A test: a real GLSL program draws a triangle and
    /// readPixels returns real shaded pixels, not the clear colour.
    #[test]
    fn triangle_draw_lands_shaded_pixels() {
        let mut c = GlContext::new(64, 64);
        let p = make_program(&mut c, VS_TRI, FS_RED);
        c.call("useProgram", &json!({ "id": p }));
        // A triangle centred on the viewport: covers the middle, leaves the
        // top-right corner empty.
        upload_attr(&mut c, &[-0.5, -0.5, 1.5, -0.5, -0.5, 1.5]);
        c.call(
            "drawArrays",
            &json!({ "mode": TRIANGLES, "first": 0, "count": 3 }),
        );

        let data = read_all(&mut c);
        assert_eq!(data.len(), 64 * 64 * 4);
        let centre = px(&data, 64, 32, 32);
        assert_eq!(centre, [255, 0, 0, 255], "centre pixel must be shaded red");
        assert_eq!(px(&data, 64, 20, 20), [255, 0, 0, 255]);
        assert_eq!(
            px(&data, 64, 62, 62),
            [0, 0, 0, 0],
            "top-right corner is outside"
        );
        assert_eq!(c.call("getError", &json!({})), json!(0));
    }

    /// KYVELIX-W147A: the default drawing buffer is premultiplied storage
    /// (`premultipliedAlpha` defaults true and the prelude advertises it),
    /// so `readPixels` — straight-alpha output — must drop stale colour
    /// bytes when alpha is 0. A `clearColor` with alpha 0 but non-zero
    /// colour reads back transparent black, never the stale colour.
    #[test]
    fn read_pixels_default_fb_zeroes_rgb_at_zero_alpha() {
        let mut c = GlContext::new(8, 8);
        c.call("clearColor", &json!({ "v": [1.0, 0.0, 0.0, 0.0] }));
        c.call("clear", &json!({ "mask": COLOR_BUFFER_BIT }));
        let data = read_all(&mut c);
        assert_eq!(data.len(), 8 * 8 * 4);
        assert!(
            data.chunks(4).all(|p| p == [0, 0, 0, 0]),
            "clear(1,0,0,0) must read back transparent black, got {:?}",
            &data[0..4]
        );
        // Sanity: an opaque clear still reads back its colour.
        c.call("clearColor", &json!({ "v": [0.0, 0.5, 1.0, 1.0] }));
        c.call("clear", &json!({ "mask": COLOR_BUFFER_BIT }));
        let data = read_all(&mut c);
        assert!(
            data.chunks(4).all(|p| p == [0, 128, 255, 255]),
            "opaque clear is untouched"
        );
    }

    /// Same invariant through the rasterizer: a fragment shader outputting
    /// `(1,1,1,0)` must read back transparent black, not stale white.
    #[test]
    fn read_pixels_default_fb_zeroes_rgb_from_fragment_output() {
        const FS_ALPHA0: &str = r#"
precision mediump float;
void main() {
    gl_FragColor = vec4(1.0, 1.0, 1.0, 0.0);
}
"#;
        let mut c = GlContext::new(16, 16);
        let p = make_program(&mut c, VS_TRI, FS_ALPHA0);
        c.call("useProgram", &json!({ "id": p }));
        upload_attr(&mut c, &[-0.5, -0.5, 1.5, -0.5, -0.5, 1.5]);
        c.call(
            "drawArrays",
            &json!({ "mode": TRIANGLES, "first": 0, "count": 3 }),
        );
        let data = read_all(&mut c);
        assert_eq!(
            px(&data, 16, 8, 8),
            [0, 0, 0, 0],
            "fragment (1,1,1,0) must read back transparent black"
        );
    }

    /// KYVELIX-W147A: user-FBO colour textures are NOT the premultiplied
    /// drawing buffer — they hold straight values (or premultiplied-by-
    /// upload values that already satisfy the invariant), so `readPixels`
    /// passes them through untouched.
    #[test]
    fn read_pixels_fbo_keeps_straight_storage() {
        let mut c = GlContext::new(4, 4);
        let tex = id_of(&c.call("createTexture", &json!({})));
        c.call("bindTexture", &json!({ "target": TEXTURE_2D, "id": tex }));
        // Straight upload (UNPACK_PREMULTIPLY_ALPHA_WEBGL is false by
        // default): transparent red stays transparent red in storage.
        let texels: Vec<u8> = vec![255, 0, 0, 0, 0, 0, 0, 0];
        c.call(
            "texImage2D",
            &json!({ "target": TEXTURE_2D, "level": 0, "width": 2, "height": 1,
                     "data": b64::encode(&texels) }),
        );
        let fb = id_of(&c.call("createFramebuffer", &json!({})));
        c.call(
            "bindFramebuffer",
            &json!({ "target": FRAMEBUFFER, "id": fb }),
        );
        c.call(
            "framebufferTexture2D",
            &json!({ "target": FRAMEBUFFER, "attachment": COLOR_ATTACHMENT0, "texture": tex }),
        );
        let r = c.call(
            "readPixels",
            &json!({ "x": 0, "y": 0, "width": 2, "height": 1 }),
        );
        let data = b64::decode(r.get("data").and_then(|v| v.as_str()).unwrap_or(""));
        assert_eq!(data.len(), 8);
        assert_eq!(
            &data[0..4],
            &[255, 0, 0, 0],
            "straight FBO storage passes through readPixels untouched"
        );
        assert_eq!(&data[4..8], &[0, 0, 0, 0]);
    }

    /// KYVELIX-W147A: `texImage2D` with `UNPACK_PREMULTIPLY_ALPHA_WEBGL`
    /// true writes premultiplied storage — `a == 0` texels must land as
    /// transparent black, and half-alpha rounds exactly like
    /// `premultiply_pixel`.
    #[test]
    fn tex_image_premultiply_zeroes_rgb_at_zero_alpha() {
        let mut c = GlContext::new(4, 4);
        c.call(
            "pixelStorei",
            &json!({ "pname": UNPACK_PREMULTIPLY_ALPHA_WEBGL, "value": 1 }),
        );
        let tex = id_of(&c.call("createTexture", &json!({})));
        c.call("bindTexture", &json!({ "target": TEXTURE_2D, "id": tex }));
        // 2x1: left texel fully transparent white, right texel 50% white.
        let texels: Vec<u8> = vec![255, 255, 255, 0, 255, 255, 255, 128];
        c.call(
            "texImage2D",
            &json!({ "target": TEXTURE_2D, "level": 0, "width": 2, "height": 1,
                     "data": b64::encode(&texels) }),
        );
        let fb = id_of(&c.call("createFramebuffer", &json!({})));
        c.call(
            "bindFramebuffer",
            &json!({ "target": FRAMEBUFFER, "id": fb }),
        );
        c.call(
            "framebufferTexture2D",
            &json!({ "target": FRAMEBUFFER, "attachment": COLOR_ATTACHMENT0, "texture": tex }),
        );
        let r = c.call(
            "readPixels",
            &json!({ "x": 0, "y": 0, "width": 2, "height": 1 }),
        );
        let data = b64::decode(r.get("data").and_then(|v| v.as_str()).unwrap_or(""));
        assert_eq!(data.len(), 8);
        assert_eq!(
            &data[0..4],
            &[0, 0, 0, 0],
            "a == 0 must premultiply to transparent black"
        );
        assert_eq!(
            &data[4..8],
            &[128, 128, 128, 128],
            "50% white must premultiply to 128 (round-half-up)"
        );
        assert_eq!(c.call("getError", &json!({})), json!(0));
    }

    /// Varyings survive the vertex→fragment hand-off (perspective-correct
    /// interpolation is exact for a screen-aligned triangle).
    #[test]
    fn varyings_interpolate() {
        let vs = r#"
attribute vec2 aPos;
attribute vec3 aColor;
varying vec3 vColor;
void main() {
    gl_Position = vec4(aPos, 0.0, 1.0);
    vColor = aColor;
}
"#;
        let fs = r#"
precision mediump float;
varying vec3 vColor;
void main() {
    gl_FragColor = vec4(vColor, 1.0);
}
"#;
        let mut c = GlContext::new(32, 32);
        let p = make_program(&mut c, vs, fs);
        c.call("useProgram", &json!({ "id": p }));
        // Interleaved vec2 pos + vec3 colour, stride 20.
        let verts: [f32; 15] = [
            -1.0, -1.0, 1.0, 0.0, 0.0, //
            3.0, -1.0, 0.0, 1.0, 0.0, //
            -1.0, 3.0, 0.0, 0.0, 1.0,
        ];
        let mut bytes = Vec::new();
        for v in verts {
            bytes.extend_from_slice(&v.to_le_bytes());
        }
        let buf = id_of(&c.call("createBuffer", &json!({})));
        c.call("bindBuffer", &json!({ "target": ARRAY_BUFFER, "id": buf }));
        c.call(
            "bufferData",
            &json!({ "target": ARRAY_BUFFER, "data": b64::encode(&bytes) }),
        );
        c.call(
            "vertexAttribPointer",
            &json!({ "index": 0, "size": 2, "type": FLOAT, "normalized": false, "stride": 20, "offset": 0 }),
        );
        c.call("enableVertexAttribArray", &json!({ "index": 0 }));
        c.call(
            "vertexAttribPointer",
            &json!({ "index": 1, "size": 3, "type": FLOAT, "normalized": false, "stride": 20, "offset": 8 }),
        );
        c.call("enableVertexAttribArray", &json!({ "index": 1 }));
        c.call(
            "drawArrays",
            &json!({ "mode": TRIANGLES, "first": 0, "count": 3 }),
        );

        let data = read_all(&mut c);
        // Near the bottom-left vertex the colour is dominated by red.
        let near = px(&data, 32, 2, 2);
        assert!(
            near[0] > 200 && near[1] < 60,
            "expected red-dominant, got {near:?}"
        );
        // The centroid of the triangle is the (1/3, 1/3, 1/3) mix.
        let mid = px(&data, 32, 21, 21);
        assert!(
            mid[0].abs_diff(85) <= 2 && mid[1].abs_diff(85) <= 2 && mid[2].abs_diff(85) <= 2,
            "expected ~(85,85,85), got {mid:?}"
        );
    }

    /// A broken shader fails to compile with a non-empty info log, and a
    /// program missing a stage fails to link.
    #[test]
    fn compile_and_link_errors_surface() {
        let mut c = GlContext::new(8, 8);
        let vs = id_of(&c.call("createShader", &json!({ "type": VERTEX_SHADER })));
        c.call(
            "shaderSource",
            &json!({ "id": vs, "src": "this is not glsl {{{" }),
        );
        c.call("compileShader", &json!({ "id": vs }));
        assert_eq!(
            c.call(
                "getShaderParameter",
                &json!({ "id": vs, "pname": COMPILE_STATUS })
            ),
            json!(false)
        );
        let log = c
            .call("getShaderInfoLog", &json!({ "id": vs }))
            .as_str()
            .unwrap_or("")
            .to_string();
        assert!(!log.is_empty(), "compile failure must produce an info log");

        let p = id_of(&c.call("createProgram", &json!({})));
        c.call("linkProgram", &json!({ "id": p }));
        assert_eq!(
            c.call(
                "getProgramParameter",
                &json!({ "id": p, "pname": LINK_STATUS })
            ),
            json!(false)
        );
        let plog = c
            .call("getProgramInfoLog", &json!({ "id": p }))
            .as_str()
            .unwrap_or("")
            .to_string();
        assert!(!plog.is_empty(), "link failure must produce an info log");
    }

    /// The scissor box clips rasterization; the viewport maps NDC.
    #[test]
    fn scissor_and_viewport_clip() {
        let mut c = GlContext::new(32, 32);
        let p = make_program(&mut c, VS_TRI, FS_RED);
        c.call("useProgram", &json!({ "id": p }));
        upload_attr(&mut c, &[-1.0, -1.0, 3.0, -1.0, -1.0, 3.0]);
        c.call("enable", &json!({ "cap": SCISSOR_TEST }));
        c.call("scissor", &json!({ "x": 4, "y": 4, "width": 8, "h": 8 }));
        c.call(
            "drawArrays",
            &json!({ "mode": TRIANGLES, "first": 0, "count": 3 }),
        );
        let data = read_all(&mut c);
        assert_eq!(px(&data, 32, 8, 8), [255, 0, 0, 255]);
        assert_eq!(
            px(&data, 32, 20, 20),
            [0, 0, 0, 0],
            "outside the scissor box"
        );
        assert_eq!(
            px(&data, 32, 12, 8),
            [0, 0, 0, 0],
            "right edge is exclusive"
        );
    }

    /// Alpha blending against the cleared colour.
    #[test]
    fn blend_uses_clear_colour() {
        let mut c = GlContext::new(16, 16);
        c.call("clearColor", &json!({ "v": [0.0, 0.0, 0.0, 1.0] }));
        c.call("clear", &json!({ "mask": COLOR_BUFFER_BIT }));
        let fs = r#"
precision mediump float;
void main() { gl_FragColor = vec4(1.0, 1.0, 1.0, 0.5); }
"#;
        let p = make_program(&mut c, VS_TRI, fs);
        c.call("useProgram", &json!({ "id": p }));
        upload_attr(&mut c, &[-1.0, -1.0, 3.0, -1.0, -1.0, 3.0]);
        c.call("enable", &json!({ "cap": BLEND }));
        c.call(
            "drawArrays",
            &json!({ "mode": TRIANGLES, "first": 0, "count": 3 }),
        );
        let data = read_all(&mut c);
        let mid = px(&data, 16, 8, 8);
        // 0.5 white over black.
        assert!((127..=129).contains(&mid[0]), "expected ~128, got {mid:?}");
        // Alpha blends the same way: 0.5 * 0.5 + 1.0 * 0.5 = 0.75.
        assert_eq!(mid[3], 191);
    }

    /// drawElements indexes into the bound element buffer.
    #[test]
    fn draw_elements_uses_index_buffer() {
        let mut c = GlContext::new(32, 32);
        let p = make_program(&mut c, VS_TRI, FS_RED);
        c.call("useProgram", &json!({ "id": p }));
        // Four vertices; the element buffer picks the covered triangle.
        upload_attr(&mut c, &[-0.5, -0.5, 1.5, -0.5, -0.5, 1.5, 1.5, 1.5]);
        let idx: [u16; 3] = [0, 1, 2];
        let mut ib = Vec::new();
        for i in idx {
            ib.extend_from_slice(&i.to_le_bytes());
        }
        let ebo = id_of(&c.call("createBuffer", &json!({})));
        c.call(
            "bindBuffer",
            &json!({ "target": ELEMENT_ARRAY_BUFFER, "id": ebo }),
        );
        c.call(
            "bufferData",
            &json!({ "target": ELEMENT_ARRAY_BUFFER, "data": b64::encode(&ib) }),
        );
        c.call(
            "drawElements",
            &json!({ "mode": TRIANGLES, "count": 3, "type": UNSIGNED_SHORT, "offset": 0 }),
        );
        let data = read_all(&mut c);
        assert_eq!(px(&data, 32, 16, 16), [255, 0, 0, 255]);
        assert_eq!(px(&data, 32, 30, 30), [0, 0, 0, 0]);
    }

    /// The fp-critical surface: getParameter answers the non-spoofed pnames
    /// with plausible driver values.
    #[test]
    fn get_parameter_answers_driver_queries() {
        let mut c = GlContext::new(8, 8);
        assert_eq!(
            c.call("getParameter", &json!({ "pname": 0x1F02 })),
            json!("WebGL 1.0 (OpenGL ES 2.0 Chromium)")
        );
        assert_eq!(
            c.call("getParameter", &json!({ "pname": 0x0D33 })),
            json!(16384)
        );
        assert_eq!(
            c.call("getParameter", &json!({ "pname": 0x8869 })),
            json!(16)
        );
        assert_eq!(
            c.call("getParameter", &json!({ "pname": 0x0D3A })),
            json!([16384, 16384])
        );
    }

    /// The manager fans ops out by context id and survives unknown ids.
    #[test]
    fn manager_fans_out_by_context() {
        let mut m = GlManager::new();
        let a = m.create(16, 16);
        let b = m.create(16, 16);
        assert_ne!(a, b);
        assert_eq!(m.len(), 2);
        m.call(a, "clearColor", &json!({ "v": [1.0, 0.0, 0.0, 1.0] }));
        m.call(a, "clear", &json!({ "mask": COLOR_BUFFER_BIT }));
        let ra = m.call(
            a,
            "readPixels",
            &json!({ "x": 0, "y": 0, "width": 16, "height": 16 }),
        );
        let rb = m.call(
            b,
            "readPixels",
            &json!({ "x": 0, "y": 0, "width": 16, "height": 16 }),
        );
        assert_ne!(ra, rb, "contexts must be independent");
        assert!(m
            .call(9999, "clear", &json!({ "mask": 1 }))
            .get("err")
            .is_some());
        m.destroy(a);
        assert_eq!(m.len(), 1);
    }

    /// `create` is a manager-level op (JS addresses the manager with id 0
    /// before it owns a context).
    #[test]
    fn manager_create_is_manager_level() {
        let mut m = GlManager::new();
        let r = m.call(0, "create", &json!({ "w": 8, "h": 4 }));
        let id = id_of(&r);
        assert!(id > 0, "create must hand back an id, got {r}");
        assert_eq!(m.len(), 1);
        // The new context really is 8x4.
        let px = m.call(
            id,
            "readPixels",
            &json!({ "x": 0, "y": 0, "width": 8, "height": 4 }),
        );
        assert!(px.get("data").is_some(), "readPixels on a fresh ctx: {px}");
        assert_eq!(m.call(0, "len", &json!({})), json!(1));
        m.call(0, "destroy", &json!({ "id": id }));
        assert_eq!(m.len(), 0);
    }

    // ---------------- WebGL 2.0 / GLSL ES 3.00 ----------------

    const VS_ES3_TRI: &str = r#"
#version 300 es
layout(location = 0) in vec2 aPos;
out vec3 vColor;
void main() {
    gl_Position = vec4(aPos, 0.0, 1.0);
    vColor = vec3(1.0, 0.0, 0.0);
}
"#;

    const FS_ES3: &str = r#"
#version 300 es
precision mediump float;
in vec3 vColor;
out vec4 fragColor;
void main() {
    fragColor = vec4(vColor, 1.0);
}
"#;

    const FS_ES3_RED: &str = r#"
#version 300 es
precision mediump float;
out vec4 fragColor;
void main() {
    fragColor = vec4(1.0, 0.0, 0.0, 1.0);
}
"#;

    /// A V2 context reports the ES 3.00 generation strings and answers the
    /// ES 3.00-only limits; a V1 context answers null for them.
    #[test]
    fn webgl2_reports_es3_generation() {
        let mut v2 = GlContext::new_v2(8, 8);
        assert_eq!(v2.version(), GlVersion::V2);
        assert_eq!(
            v2.call("getParameter", &json!({ "pname": 0x1F02 })),
            json!("WebGL 2.0 (OpenGL ES 3.0 Chromium)")
        );
        assert_eq!(
            v2.call("getParameter", &json!({ "pname": 0x8B8C })),
            json!("WebGL GLSL ES 3.0 (OpenGL ES GLSL ES 3.0 Chromium)")
        );
        assert_eq!(
            v2.call("getParameter", &json!({ "pname": MAX_SAMPLES })),
            json!(4)
        );
        assert_eq!(
            v2.call("getParameter", &json!({ "pname": MAX_ELEMENTS_INDICES })),
            json!(1 << 24)
        );
        assert_eq!(
            v2.call(
                "getParameter",
                &json!({ "pname": MAX_PROGRAM_TEXEL_OFFSET })
            ),
            json!(7)
        );
        let mut v1 = GlContext::new(8, 8);
        assert_eq!(v1.version(), GlVersion::V1);
        assert_eq!(
            v1.call("getParameter", &json!({ "pname": 0x1F02 })),
            json!("WebGL 1.0 (OpenGL ES 2.0 Chromium)")
        );
        assert_eq!(
            v1.call("getParameter", &json!({ "pname": MAX_SAMPLES })),
            json!(null),
            "a WebGL 1.0 context must not answer ES 3.00 limits"
        );
    }

    /// `#version 300 es` shaders compile, link and draw the same pixels as
    /// their ES 1.00 equivalents.
    #[test]
    fn es3_shader_compiles_links_and_draws() {
        let mut c = GlContext::new_v2(64, 64);
        let p = make_program(&mut c, VS_ES3_TRI, FS_ES3);
        assert_eq!(
            c.call(
                "getProgramParameter",
                &json!({ "id": p, "pname": LINK_STATUS })
            ),
            json!(true)
        );
        c.call("useProgram", &json!({ "id": p }));
        upload_attr(&mut c, &[-0.5, -0.5, 1.5, -0.5, -0.5, 1.5]);
        c.call(
            "drawArrays",
            &json!({ "mode": TRIANGLES, "first": 0, "count": 3 }),
        );
        let data = read_all(&mut c);
        assert_eq!(px(&data, 64, 32, 32), [255, 0, 0, 255]);
        assert_eq!(px(&data, 64, 62, 62), [0, 0, 0, 0]);
        assert_eq!(c.call("getError", &json!({})), json!(0));
    }

    /// An ES 1.00 shader stays valid in a WebGL 2.0 context.
    #[test]
    fn es1_shader_still_compiles_in_webgl2() {
        let mut c = GlContext::new_v2(32, 32);
        let p = make_program(&mut c, VS_TRI, FS_RED);
        assert_eq!(
            c.call(
                "getProgramParameter",
                &json!({ "id": p, "pname": LINK_STATUS })
            ),
            json!(true)
        );
        c.call("useProgram", &json!({ "id": p }));
        upload_attr(&mut c, &[-1.0, -1.0, 3.0, -1.0, -1.0, 3.0]);
        c.call(
            "drawArrays",
            &json!({ "mode": TRIANGLES, "first": 0, "count": 3 }),
        );
        assert_eq!(px(&read_all(&mut c), 32, 16, 16), [255, 0, 0, 255]);
    }

    /// A `#version 300 es` shader is a compile error in a WebGL 1.0 context.
    #[test]
    fn es3_shader_rejected_in_webgl1_context() {
        let mut c = GlContext::new(8, 8);
        let vs = id_of(&c.call("createShader", &json!({ "type": VERTEX_SHADER })));
        c.call("shaderSource", &json!({ "id": vs, "src": VS_ES3_TRI }));
        c.call("compileShader", &json!({ "id": vs }));
        assert_eq!(
            c.call(
                "getShaderParameter",
                &json!({ "id": vs, "pname": COMPILE_STATUS })
            ),
            json!(false)
        );
        let log = c
            .call("getShaderInfoLog", &json!({ "id": vs }))
            .as_str()
            .unwrap_or("")
            .to_string();
        assert!(!log.is_empty(), "the info log must explain the rejection");
    }

    /// VAOs capture the attribute table and the element binding; binding 0
    /// restores the default VAO, a fresh VAO starts empty.
    #[test]
    fn vao_saves_and_restores_state() {
        let mut c = GlContext::new_v2(32, 32);
        let p = make_program(&mut c, VS_TRI, FS_RED);
        c.call("useProgram", &json!({ "id": p }));
        // Default VAO: a triangle covering the centre.
        upload_attr(&mut c, &[-0.5, -0.5, 1.5, -0.5, -0.5, 1.5]);

        let vao = id_of(&c.call("createVertexArray", &json!({})));
        assert!(vao > 0);
        assert_eq!(c.call("isVertexArray", &json!({ "id": vao })), json!(true));
        assert_eq!(c.call("isVertexArray", &json!({ "id": 0 })), json!(false));
        assert_eq!(
            c.call("isVertexArray", &json!({ "id": 4242 })),
            json!(false)
        );

        // A fresh VAO has no attribute arrays enabled: the draw degenerates
        // to the generic attribute value and writes nothing.
        c.call("bindVertexArray", &json!({ "id": vao }));
        clear_and_draw(&mut c);
        assert_eq!(
            px(&read_all(&mut c), 32, 16, 16),
            [0, 0, 0, 0],
            "an empty VAO must not inherit the default VAO's attributes"
        );

        // Configure the VAO with a triangle covering the top-right half.
        upload_attr(&mut c, &[0.0, 0.0, 2.0, 0.0, 0.0, 2.0]);
        clear_and_draw(&mut c);
        assert_eq!(px(&read_all(&mut c), 32, 24, 24), [255, 0, 0, 255]);
        assert_eq!(px(&read_all(&mut c), 32, 8, 8), [0, 0, 0, 0]);

        // Back to the default VAO: the centre triangle comes back and the
        // top-right half is empty again.
        c.call("bindVertexArray", &json!({ "id": 0 }));
        clear_and_draw(&mut c);
        assert_eq!(px(&read_all(&mut c), 32, 16, 16), [255, 0, 0, 255]);
        assert_eq!(px(&read_all(&mut c), 32, 24, 24), [0, 0, 0, 0]);

        // And forward again: the VAO still holds its own state.
        c.call("bindVertexArray", &json!({ "id": vao }));
        clear_and_draw(&mut c);
        assert_eq!(px(&read_all(&mut c), 32, 24, 24), [255, 0, 0, 255]);

        // Deleting the bound VAO rebinds the default one.
        c.call("deleteVertexArray", &json!({ "id": vao }));
        assert_eq!(c.call("isVertexArray", &json!({ "id": vao })), json!(false));
        c.call(
            "drawArrays",
            &json!({ "mode": TRIANGLES, "first": 0, "count": 3 }),
        );
        assert_eq!(px(&read_all(&mut c), 32, 16, 16), [255, 0, 0, 255]);
        // Binding a deleted VAO is an error, not a panic.
        c.call("bindVertexArray", &json!({ "id": vao }));
        assert_eq!(c.call("getError", &json!({})), json!(INVALID_OPERATION));
    }

    /// The element-array binding is part of VAO state.
    #[test]
    fn vao_captures_element_buffer_binding() {
        let mut c = GlContext::new_v2(32, 32);
        let p = make_program(&mut c, VS_TRI, FS_RED);
        c.call("useProgram", &json!({ "id": p }));
        upload_attr(&mut c, &[-0.5, -0.5, 1.5, -0.5, -0.5, 1.5, 1.5, 1.5]);
        let idx: [u16; 3] = [0, 1, 2];
        let mut ib = Vec::new();
        for i in idx {
            ib.extend_from_slice(&i.to_le_bytes());
        }
        let ebo = id_of(&c.call("createBuffer", &json!({})));
        c.call(
            "bindBuffer",
            &json!({ "target": ELEMENT_ARRAY_BUFFER, "id": ebo }),
        );
        c.call(
            "bufferData",
            &json!({ "target": ELEMENT_ARRAY_BUFFER, "data": b64::encode(&ib) }),
        );

        let vao = id_of(&c.call("createVertexArray", &json!({})));
        c.call("bindVertexArray", &json!({ "id": vao }));
        // The VAO has no element buffer: drawElements is an error.
        c.call(
            "drawElements",
            &json!({ "mode": TRIANGLES, "count": 3, "type": UNSIGNED_SHORT, "offset": 0 }),
        );
        assert_eq!(c.call("getError", &json!({})), json!(INVALID_OPERATION));
        // The default VAO still has it.
        c.call("bindVertexArray", &json!({ "id": 0 }));
        c.call(
            "drawElements",
            &json!({ "mode": TRIANGLES, "count": 3, "type": UNSIGNED_SHORT, "offset": 0 }),
        );
        assert_eq!(px(&read_all(&mut c), 32, 16, 16), [255, 0, 0, 255]);
        assert_eq!(c.call("getError", &json!({})), json!(0));
    }

    /// `drawArraysInstanced` runs the vertex shader once per instance with
    /// `gl_InstanceID` advancing.
    #[test]
    fn draw_arrays_instanced_draws_n_copies() {
        let vs = r#"
#version 300 es
in vec2 aPos;
uniform vec2 uOffset;
out vec3 vColor;
void main() {
    float i = float(gl_InstanceID);
    gl_Position = vec4(aPos + uOffset * i, 0.0, 1.0);
    vColor = vec3(i * 0.25, 1.0 - i * 0.25, 0.0);
}
"#;
        let fs = r#"
#version 300 es
precision mediump float;
in vec3 vColor;
out vec4 fragColor;
void main() { fragColor = vec4(vColor, 1.0); }
"#;
        let mut c = GlContext::new_v2(64, 64);
        let p = make_program(&mut c, vs, fs);
        c.call("useProgram", &json!({ "id": p }));
        // uOffset is uniform 0 (the only uniform in the program).
        c.call("uniform2f", &json!({ "loc": 0, "v": [0.4, 0.4] }));
        // A small triangle in the bottom-left corner.
        upload_attr(&mut c, &[-0.95, -0.95, -0.75, -0.95, -0.95, -0.75]);
        c.call(
            "drawArraysInstanced",
            &json!({ "mode": TRIANGLES, "first": 0, "count": 3, "instancecount": 4 }),
        );
        let data = read_all(&mut c);
        // Four copies at NDC [-0.95,-0.75] + 0.4*i on both axes; each is
        // sampled at its lower-left corner.
        for (i, (x, y)) in [(2, 2), (14, 14), (27, 27), (40, 40)].iter().enumerate() {
            let want = [
                (i as f64 * 0.25 * 255.0) as u8,
                (255.0 - i as f64 * 0.25 * 255.0) as u8,
                0,
                255,
            ];
            let got = px(&data, 64, *x, *y);
            assert!(
                got[0].abs_diff(want[0]) <= 2
                    && got[1].abs_diff(want[1]) <= 2
                    && got[2] == 0
                    && got[3] == 255,
                "instance {i} at ({x},{y}): expected {want:?}, got {got:?}"
            );
        }
        // The gaps between the copies stay clear.
        for (x, y) in [(8, 8), (20, 20), (33, 33)] {
            assert_eq!(px(&data, 64, x, y), [0, 0, 0, 0], "gap at ({x},{y})");
        }
        assert_eq!(c.call("getError", &json!({})), json!(0));
    }

    /// `drawElementsInstanced` instantiates indexed draws too.
    #[test]
    fn draw_elements_instanced_draws_n_copies() {
        let vs = r#"
#version 300 es
in vec2 aPos;
uniform vec2 uOffset;
void main() {
    gl_Position = vec4(aPos + uOffset * float(gl_InstanceID), 0.0, 1.0);
}
"#;
        let mut c = GlContext::new_v2(64, 64);
        let p = make_program(&mut c, vs, FS_ES3_RED);
        c.call("useProgram", &json!({ "id": p }));
        c.call("uniform2f", &json!({ "loc": 0, "v": [0.4, 0.4] }));
        upload_attr(&mut c, &[-0.95, -0.95, -0.75, -0.95, -0.95, -0.75]);
        let idx: [u16; 3] = [0, 1, 2];
        let mut ib = Vec::new();
        for i in idx {
            ib.extend_from_slice(&i.to_le_bytes());
        }
        let ebo = id_of(&c.call("createBuffer", &json!({})));
        c.call(
            "bindBuffer",
            &json!({ "target": ELEMENT_ARRAY_BUFFER, "id": ebo }),
        );
        c.call(
            "bufferData",
            &json!({ "target": ELEMENT_ARRAY_BUFFER, "data": b64::encode(&ib) }),
        );
        c.call(
            "drawElementsInstanced",
            &json!({ "mode": TRIANGLES, "count": 3, "type": UNSIGNED_SHORT, "offset": 0, "instancecount": 4 }),
        );
        let data = read_all(&mut c);
        for (x, y) in [(2, 2), (14, 14), (27, 27), (40, 40)] {
            assert_eq!(px(&data, 64, x, y), [255, 0, 0, 255], "copy at ({x},{y})");
        }
        assert_eq!(px(&data, 64, 8, 8), [0, 0, 0, 0]);
        assert_eq!(c.call("getError", &json!({})), json!(0));
    }

    /// `texImage2D` from *encoded* image bytes (KYVELIX-W115A): the payload's
    /// `image` key carries a real PNG/JPEG/GIF/BMP/ICO, decoded here.
    #[test]
    fn tex_image_from_encoded_bytes() {
        let vs = r#"
attribute vec2 aPos;
void main() {
    gl_Position = vec4(aPos, 0.0, 1.0);
}
"#;
        let fs = r#"
precision mediump float;
void main() {
    gl_FragColor = vec4(1.0, 0.0, 0.0, 1.0);
}
"#;
        let mut c = GlContext::new_v2(8, 8);
        let p = make_program(&mut c, vs, fs);
        c.call("useProgram", &json!({ "id": p }));
        let tex = id_of(&c.call("createTexture", &json!({})));
        c.call("bindTexture", &json!({ "target": TEXTURE_2D, "id": tex }));
        // A real 2x2 PNG: red, green / blue, white@50%.
        c.call(
            "texImage2D",
            &json!({ "target": TEXTURE_2D, "level": 0,
                     "image": b64::encode(crate::image::vectors::PNG_2X2_RGBA) }),
        );
        let tex_obj = c.textures.get(&tex).expect("texture exists");
        assert_eq!((tex_obj.width, tex_obj.height), (2, 2));
        assert_eq!(&tex_obj.data[0..4], &[255, 0, 0, 255]);
        assert_eq!(&tex_obj.data[4..8], &[0, 255, 0, 255]);
        assert_eq!(&tex_obj.data[8..12], &[0, 0, 255, 255]);
        assert_eq!(&tex_obj.data[12..16], &[255, 255, 255, 128]);
        assert_eq!(c.call("getError", &json!({})), json!(0));
    }

    /// ES 3.00 texture entry points: `texture()`, `textureSize`,
    /// `texelFetch`.
    #[test]
    fn es3_texture_entry_points() {
        let vs = r#"
#version 300 es
layout(location = 0) in vec2 aPos;
out vec2 vUv;
void main() {
    gl_Position = vec4(aPos, 0.0, 1.0);
    vUv = aPos * 0.5 + 0.5;
}
"#;
        let fs = r#"
#version 300 es
precision mediump float;
uniform sampler2D uTex;
in vec2 vUv;
out vec4 fragColor;
void main() {
    ivec2 sz = textureSize(uTex, 0);
    vec4 t = texture(uTex, vUv);
    vec4 f = texelFetch(uTex, ivec2(0, 0), 0);
    fragColor = vec4(float(sz.x) / 8.0, t.g, f.r, 1.0);
}
"#;
        let mut c = GlContext::new_v2(32, 32);
        let p = make_program(&mut c, vs, fs);
        c.call("useProgram", &json!({ "id": p }));
        // uTex is uniform 0.
        c.call("uniform1i", &json!({ "loc": 0, "v": 0, "int": true }));
        // A 8x4 texture: left half red, right half green, alpha 255.
        let (tw, th) = (8u32, 4u32);
        let mut texels = vec![0u8; (tw * th * 4) as usize];
        for y in 0..th {
            for x in 0..tw {
                let o = ((y * tw + x) * 4) as usize;
                if x < tw / 2 {
                    texels[o] = 255;
                } else {
                    texels[o + 1] = 255;
                }
                texels[o + 3] = 255;
            }
        }
        let tex = id_of(&c.call("createTexture", &json!({})));
        c.call("bindTexture", &json!({ "target": TEXTURE_2D, "id": tex }));
        c.call(
            "texImage2D",
            &json!({ "target": TEXTURE_2D, "level": 0, "width": tw, "height": th,
                     "data": b64::encode(&texels) }),
        );
        upload_attr(&mut c, &[-1.0, -1.0, 3.0, -1.0, -1.0, 3.0]);
        c.call(
            "drawArrays",
            &json!({ "mode": TRIANGLES, "first": 0, "count": 3 }),
        );
        let data = read_all(&mut c);
        // Bottom-left quadrant: vUv ~ (0.25, 0.25) → red texel → t.g = 0.
        let bl = px(&data, 32, 8, 8);
        assert_eq!(bl[0], 255, "textureSize.x = 8 → 1.0, got {bl:?}");
        assert_eq!(bl[1], 0, "left half is red, got {bl:?}");
        assert_eq!(bl[2], 255, "texelFetch(0,0).r = 1.0, got {bl:?}");
        // Right half: vUv.x > 0.5 → green texel → t.g = 1.
        let tr = px(&data, 32, 24, 24);
        assert_eq!(tr[0], 255);
        assert_eq!(tr[1], 255, "right half is green, got {tr:?}");
        assert_eq!(c.call("getError", &json!({})), json!(0));
    }

    /// ES 3.00 integer bit builtins.
    #[test]
    fn es3_integer_bit_builtins() {
        let fs = r#"
#version 300 es
precision mediump float;
out vec4 fragColor;
void main() {
    uint v = 0x00FF00FFu;
    int ones = bitCount(v);
    int lsb = findLSB(v);
    int msb = findMSB(v);
    int ext = bitfieldExtract(v, 16, 8);
    int ins = bitfieldInsert(v, 1u, 0, 1);
    fragColor = vec4(float(ones) / 16.0, float(ext) / 255.0,
                     float(msb) / 32.0, float(ins));
}
"#;
        let vs = r#"
#version 300 es
in vec2 aPos;
void main() { gl_Position = vec4(aPos, 0.0, 1.0); }
"#;
        let mut c = GlContext::new_v2(16, 16);
        let p = make_program(&mut c, vs, fs);
        c.call("useProgram", &json!({ "id": p }));
        upload_attr(&mut c, &[-1.0, -1.0, 3.0, -1.0, -1.0, 3.0]);
        c.call(
            "drawArrays",
            &json!({ "mode": TRIANGLES, "first": 0, "count": 3 }),
        );
        let mid = px(&read_all(&mut c), 16, 8, 8);
        // bitCount(0x00FF00FF) = 16 → 1.0
        assert_eq!(mid[0], 255, "bitCount, got {mid:?}");
        // bitfieldExtract(v, 16, 8) = 0xFF → 1.0
        assert_eq!(mid[1], 255, "bitfieldExtract, got {mid:?}");
        // findMSB(0x00FF00FF) = 23 → 23/32
        assert!((178..=188).contains(&mid[2]), "findMSB, got {mid:?}");
        // bitfieldInsert(v, 1, 0, 1) sets bit 0 (already set) → 1.0
        assert_eq!(mid[3], 255, "bitfieldInsert, got {mid:?}");
        assert_eq!(c.call("getError", &json!({})), json!(0));
    }

    /// The manager creates WebGL 2.0 contexts from the op payload.
    #[test]
    fn manager_creates_webgl2_contexts() {
        let mut m = GlManager::new();
        let id = id_of(&m.call(0, "create", &json!({ "w": 8, "h": 8, "version": 2 })));
        assert!(id > 0);
        assert_eq!(
            m.call(id, "getParameter", &json!({ "pname": 0x1F02 })),
            json!("WebGL 2.0 (OpenGL ES 3.0 Chromium)")
        );
        let v1 = id_of(&m.call(0, "create", &json!({ "w": 8, "h": 8 })));
        assert_eq!(
            m.call(v1, "getParameter", &json!({ "pname": 0x1F02 })),
            json!("WebGL 1.0 (OpenGL ES 2.0 Chromium)")
        );
        // A WebGL 2.0 context accepts the ES 3.00 entry points.
        assert!(m
            .call(id, "createVertexArray", &json!({}))
            .get("id")
            .is_some());
    }

    // ---- KYVELIX-W125A: bindAttribLocation / location queries ----

    /// `bindAttribLocation` pins an attribute to a slot that overrides
    /// declaration order (an in-source `layout(location = N)` still wins),
    /// and the draw actually reads the attribute from the pinned slot.
    #[test]
    fn bind_attrib_location_overrides_declaration_order() {
        let mut c = GlContext::new(8, 8);
        let vs = r#"
attribute vec2 aPos;
attribute vec3 aColor;
void main() { gl_Position = vec4(aPos, 0.0, 1.0); }
"#;
        let vsid = id_of(&c.call("createShader", &json!({ "type": VERTEX_SHADER })));
        c.call("shaderSource", &json!({ "id": vsid, "src": vs }));
        c.call("compileShader", &json!({ "id": vsid }));
        let fsid = id_of(&c.call("createShader", &json!({ "type": FRAGMENT_SHADER })));
        c.call("shaderSource", &json!({ "id": fsid, "src": FS_RED }));
        c.call("compileShader", &json!({ "id": fsid }));
        let p = id_of(&c.call("createProgram", &json!({})));
        c.call("attachShader", &json!({ "program": p, "shader": vsid }));
        c.call("attachShader", &json!({ "program": p, "shader": fsid }));
        c.call(
            "bindAttribLocation",
            &json!({ "program": p, "index": 2, "name": "aPos" }),
        );
        c.call("linkProgram", &json!({ "id": p }));

        assert_eq!(
            c.call(
                "getAttribLocation",
                &json!({ "program": p, "name": "aPos" })
            ),
            json!(2),
            "the pinned slot wins over declaration order"
        );
        assert_eq!(
            c.call(
                "getAttribLocation",
                &json!({ "program": p, "name": "aColor" })
            ),
            json!(0),
            "the unpinned attribute takes the first free slot"
        );
        assert_eq!(
            c.call(
                "getAttribLocation",
                &json!({ "program": p, "name": "nope" })
            ),
            json!(-1),
            "an unknown attribute answers -1, never null"
        );
        // Bad index / unknown program are INVALID_VALUE.
        c.call(
            "bindAttribLocation",
            &json!({ "program": p, "index": -1, "name": "aPos" }),
        );
        assert_eq!(c.call("getError", &json!({})), json!(INVALID_VALUE));
        c.call(
            "bindAttribLocation",
            &json!({ "program": 9999, "index": 0, "name": "aPos" }),
        );
        assert_eq!(c.call("getError", &json!({})), json!(INVALID_VALUE));
    }

    /// The pinned slot is what the rasterizer reads: feeding the triangle
    /// through attribute 1 (and only attribute 1) still shades the triangle.
    #[test]
    fn bind_attrib_location_drives_the_draw() {
        let mut c = GlContext::new(64, 64);
        let vsid = id_of(&c.call("createShader", &json!({ "type": VERTEX_SHADER })));
        c.call("shaderSource", &json!({ "id": vsid, "src": VS_TRI }));
        c.call("compileShader", &json!({ "id": vsid }));
        let fsid = id_of(&c.call("createShader", &json!({ "type": FRAGMENT_SHADER })));
        c.call("shaderSource", &json!({ "id": fsid, "src": FS_RED }));
        c.call("compileShader", &json!({ "id": fsid }));
        let p = id_of(&c.call("createProgram", &json!({})));
        c.call("attachShader", &json!({ "program": p, "shader": vsid }));
        c.call("attachShader", &json!({ "program": p, "shader": fsid }));
        c.call(
            "bindAttribLocation",
            &json!({ "program": p, "index": 1, "name": "aPos" }),
        );
        c.call("linkProgram", &json!({ "id": p }));
        c.call("useProgram", &json!({ "id": p }));
        assert_eq!(
            c.call(
                "getAttribLocation",
                &json!({ "program": p, "name": "aPos" })
            ),
            json!(1)
        );

        let mut bytes = Vec::new();
        for v in [-0.5f32, -0.5, 1.5, -0.5, -0.5, 1.5] {
            bytes.extend_from_slice(&v.to_le_bytes());
        }
        let buf = id_of(&c.call("createBuffer", &json!({})));
        c.call("bindBuffer", &json!({ "target": ARRAY_BUFFER, "id": buf }));
        c.call(
            "bufferData",
            &json!({ "target": ARRAY_BUFFER, "data": b64::encode(&bytes) }),
        );
        c.call(
            "vertexAttribPointer",
            &json!({ "index": 1, "size": 2, "type": FLOAT, "normalized": false, "stride": 0, "offset": 0 }),
        );
        c.call("enableVertexAttribArray", &json!({ "index": 1 }));
        c.call(
            "drawArrays",
            &json!({ "mode": TRIANGLES, "first": 0, "count": 3 }),
        );

        let data = read_all(&mut c);
        assert_eq!(px(&data, 64, 32, 32), [255, 0, 0, 255]);
        assert_eq!(px(&data, 64, 62, 62), [0, 0, 0, 0]);
        assert_eq!(c.call("getError", &json!({})), json!(0));
    }

    /// `getUniformLocation` answers the `name[0]` spelling of an array (or
    /// plain) uniform and null for an inactive / unknown name.
    #[test]
    fn get_uniform_location_array_name_and_inactive() {
        let mut c = GlContext::new(8, 8);
        let vs = r#"
attribute vec2 aPos;
uniform vec4 uColor;
void main() { gl_Position = vec4(aPos + uColor.xy, 0.0, 1.0); }
"#;
        let p = make_program(&mut c, vs, FS_RED);
        let loc = c.call(
            "getUniformLocation",
            &json!({ "program": p, "name": "uColor" }),
        );
        assert!(loc.get("loc").and_then(|v| v.as_u64()).is_some());
        assert_eq!(
            c.call(
                "getUniformLocation",
                &json!({ "program": p, "name": "uColor[0]" })
            ),
            loc,
            "the [0] spelling addresses element 0 of the same uniform"
        );
        assert_eq!(
            c.call(
                "getUniformLocation",
                &json!({ "program": p, "name": "uMissing" })
            ),
            json!(null)
        );
        assert_eq!(c.call("getError", &json!({})), json!(0));
    }

    // ---- KYVELIX-W125A: ES 3.00 query objects ----

    #[test]
    fn es3_query_object_lifecycle() {
        let mut c = GlContext::new_v2(8, 8);
        let q = id_of(&c.call("createQuery", &json!({})));
        assert!(q > 0);
        assert_eq!(
            c.call("isQuery", &json!({ "id": q })),
            json!(true),
            "a live query object answers true"
        );

        // Before beginQuery the result is unavailable.
        assert_eq!(
            c.call(
                "getQueryParameter",
                &json!({ "query": q, "pname": QUERY_RESULT_AVAILABLE })
            ),
            json!(false)
        );
        assert_eq!(
            c.call(
                "getQueryParameter",
                &json!({ "query": q, "pname": QUERY_RESULT })
            ),
            json!(0)
        );

        c.call(
            "beginQuery",
            &json!({ "target": ANY_SAMPLES_PASSED, "query": q }),
        );
        assert_eq!(
            c.call(
                "getQuery",
                &json!({ "target": ANY_SAMPLES_PASSED, "pname": CURRENT_QUERY })
            ),
            json!(q),
            "CURRENT_QUERY reports the in-flight query"
        );
        // A second begin on the same target is an INVALID_OPERATION.
        c.call(
            "beginQuery",
            &json!({ "target": ANY_SAMPLES_PASSED, "query": q }),
        );
        assert_eq!(c.call("getError", &json!({})), json!(INVALID_OPERATION));

        c.call("endQuery", &json!({ "target": ANY_SAMPLES_PASSED }));
        assert_eq!(
            c.call(
                "getQueryParameter",
                &json!({ "query": q, "pname": QUERY_RESULT_AVAILABLE })
            ),
            json!(true)
        );
        assert_eq!(
            c.call(
                "getQueryParameter",
                &json!({ "query": q, "pname": QUERY_RESULT })
            ),
            json!(1),
            "the software rasterizer reports a synthetic non-zero result"
        );
        assert_eq!(
            c.call(
                "getQuery",
                &json!({ "target": ANY_SAMPLES_PASSED, "pname": CURRENT_QUERY })
            ),
            json!(0)
        );

        // endQuery with nothing in flight, and a bad target.
        c.call("endQuery", &json!({ "target": ANY_SAMPLES_PASSED }));
        assert_eq!(c.call("getError", &json!({})), json!(INVALID_OPERATION));
        c.call("beginQuery", &json!({ "target": 0xDEAD, "query": q }));
        assert_eq!(c.call("getError", &json!({})), json!(INVALID_ENUM));

        c.call("deleteQuery", &json!({ "id": q }));
        assert_eq!(c.call("isQuery", &json!({ "id": q })), json!(false));
        c.call(
            "getQueryParameter",
            &json!({ "query": q, "pname": QUERY_RESULT }),
        );
        assert_eq!(c.call("getError", &json!({})), json!(INVALID_VALUE));
    }

    // ---- KYVELIX-W125A: ES 3.00 sync objects ----

    #[test]
    fn es3_sync_object_lifecycle() {
        let mut c = GlContext::new_v2(8, 8);
        let s = id_of(&c.call(
            "fenceSync",
            &json!({ "condition": SYNC_GPU_COMMANDS_COMPLETE, "flags": 0 }),
        ));
        assert!(s > 0);
        assert_eq!(c.call("isSync", &json!({ "id": s })), json!(true));
        assert_eq!(
            c.call(
                "clientWaitSync",
                &json!({ "sync": s, "flags": 0, "timeout": 0 })
            ),
            json!(CONDITION_SATISFIED),
            "a software rasterizer signals every fence immediately"
        );
        // waitSync is fire-and-forget.
        c.call("waitSync", &json!({ "sync": s, "flags": 0, "timeout": -1 }));
        assert_eq!(c.call("getError", &json!({})), json!(0));

        c.call("deleteSync", &json!({ "id": s }));
        assert_eq!(c.call("isSync", &json!({ "id": s })), json!(false));
        c.call(
            "clientWaitSync",
            &json!({ "sync": s, "flags": 0, "timeout": 0 }),
        );
        assert_eq!(c.call("getError", &json!({})), json!(INVALID_OPERATION));
        assert_eq!(
            c.call(
                "clientWaitSync",
                &json!({ "sync": s, "flags": 0, "timeout": 0 })
            ),
            json!(WAIT_FAILED)
        );
    }

    // ---- KYVELIX-W125A: ES 3.00 sampler objects ----

    #[test]
    fn es3_sampler_object_lifecycle() {
        let mut c = GlContext::new_v2(8, 8);
        let s = id_of(&c.call("createSampler", &json!({})));
        assert!(s > 0);
        assert_eq!(c.call("isSampler", &json!({ "id": s })), json!(true));

        c.call(
            "samplerParameteri",
            &json!({ "sampler": s, "pname": TEXTURE_MIN_FILTER, "value": LINEAR }),
        );
        c.call(
            "samplerParameteri",
            &json!({ "sampler": s, "pname": TEXTURE_WRAP_T, "value": CLAMP_TO_EDGE }),
        );
        c.call(
            "samplerParameterf",
            &json!({ "sampler": s, "pname": TEXTURE_MIN_LOD, "value": -2.5 }),
        );
        assert_eq!(
            c.call(
                "getSamplerParameter",
                &json!({ "sampler": s, "pname": TEXTURE_MIN_FILTER })
            ),
            json!(LINEAR)
        );
        assert_eq!(
            c.call(
                "getSamplerParameter",
                &json!({ "sampler": s, "pname": TEXTURE_WRAP_T })
            ),
            json!(CLAMP_TO_EDGE)
        );
        assert_eq!(
            c.call(
                "getSamplerParameter",
                &json!({ "sampler": s, "pname": TEXTURE_MIN_LOD })
            ),
            json!(-2.5)
        );

        c.call("bindSampler", &json!({ "unit": 3, "sampler": s }));
        assert_eq!(c.call("getError", &json!({})), json!(0));
        // Deleting a bound sampler unbinds it from every unit.
        c.call("deleteSampler", &json!({ "id": s }));
        assert_eq!(c.call("isSampler", &json!({ "id": s })), json!(false));
        assert_eq!(c.bound_samplers[3], 0);

        // Unknown sampler / out-of-range unit / bad pname.
        c.call("bindSampler", &json!({ "unit": 0, "sampler": s }));
        assert_eq!(c.call("getError", &json!({})), json!(INVALID_VALUE));
        c.call("bindSampler", &json!({ "unit": 9999, "sampler": 0 }));
        assert_eq!(c.call("getError", &json!({})), json!(INVALID_VALUE));
        c.call(
            "samplerParameteri",
            &json!({ "sampler": 9999, "pname": TEXTURE_MIN_FILTER, "value": LINEAR }),
        );
        assert_eq!(c.call("getError", &json!({})), json!(INVALID_VALUE));
    }

    // ---- KYVELIX-W125A: ES 3.00 indexed buffer bindings ----

    #[test]
    fn es3_indexed_buffer_bindings() {
        let mut c = GlContext::new_v2(8, 8);
        let buf = id_of(&c.call("createBuffer", &json!({})));
        c.call("bindBuffer", &json!({ "target": ARRAY_BUFFER, "id": buf }));
        let bytes: Vec<u8> = (0..16u8).collect();
        c.call(
            "bufferData",
            &json!({ "target": ARRAY_BUFFER, "data": b64::encode(&bytes) }),
        );

        c.call(
            "bindBufferBase",
            &json!({ "target": UNIFORM_BUFFER, "index": 0, "buffer": buf }),
        );
        assert_eq!(
            c.call(
                "getIndexedParameter",
                &json!({ "target": UNIFORM_BUFFER_BINDING, "index": 0 })
            ),
            json!(buf)
        );
        assert_eq!(
            c.call(
                "getIndexedParameter",
                &json!({ "target": UNIFORM_BUFFER_START, "index": 0 })
            ),
            json!(0)
        );
        assert_eq!(
            c.call(
                "getIndexedParameter",
                &json!({ "target": UNIFORM_BUFFER_SIZE, "index": 0 })
            ),
            json!(16),
            "bindBufferBase binds the whole buffer"
        );

        c.call(
            "bindBufferRange",
            &json!({ "target": TRANSFORM_FEEDBACK_BUFFER, "index": 1, "buffer": buf, "offset": 4, "size": 8 }),
        );
        assert_eq!(
            c.call(
                "getIndexedParameter",
                &json!({ "target": TRANSFORM_FEEDBACK_BUFFER_BINDING, "index": 1 })
            ),
            json!(buf)
        );
        assert_eq!(
            c.call(
                "getIndexedParameter",
                &json!({ "target": TRANSFORM_FEEDBACK_BUFFER_START, "index": 1 })
            ),
            json!(4)
        );
        assert_eq!(
            c.call(
                "getIndexedParameter",
                &json!({ "target": TRANSFORM_FEEDBACK_BUFFER_SIZE, "index": 1 })
            ),
            json!(8)
        );

        // Unbinding answers null for the binding, 0 for start/size.
        c.call(
            "bindBufferBase",
            &json!({ "target": UNIFORM_BUFFER, "index": 0, "buffer": 0 }),
        );
        assert_eq!(
            c.call(
                "getIndexedParameter",
                &json!({ "target": UNIFORM_BUFFER_BINDING, "index": 0 })
            ),
            json!(null)
        );

        // Out-of-range index and unknown target.
        c.call(
            "getIndexedParameter",
            &json!({ "target": UNIFORM_BUFFER_BINDING, "index": MAX_UBO_BINDINGS as u32 }),
        );
        assert_eq!(c.call("getError", &json!({})), json!(INVALID_VALUE));
        c.call(
            "getIndexedParameter",
            &json!({ "target": TEXTURE_2D, "index": 0 }),
        );
        assert_eq!(c.call("getError", &json!({})), json!(INVALID_ENUM));
        c.call(
            "bindBufferBase",
            &json!({ "target": TEXTURE_2D, "index": 0, "buffer": buf }),
        );
        assert_eq!(c.call("getError", &json!({})), json!(INVALID_ENUM));
        c.call(
            "bindBufferBase",
            &json!({ "target": UNIFORM_BUFFER, "index": 0, "buffer": 9999 }),
        );
        assert_eq!(c.call("getError", &json!({})), json!(INVALID_VALUE));
    }

    // ---- KYVELIX-W125A: ES 3.00 immutable texture storage ----

    #[test]
    fn es3_tex_storage_makes_level_zero_immutable() {
        let mut c = GlContext::new_v2(8, 8);
        let t = id_of(&c.call("createTexture", &json!({})));
        c.call("bindTexture", &json!({ "target": TEXTURE_2D, "id": t }));
        c.call(
            "texStorage2D",
            &json!({ "target": TEXTURE_2D, "levels": 1, "internalformat": RGBA8, "width": 4, "height": 4 }),
        );
        assert_eq!(c.call("getError", &json!({})), json!(0));
        let tex = c.textures.get(&t).expect("texture exists");
        assert_eq!((tex.width, tex.height), (4, 4));
        assert!(tex.immutable, "texStorage2D fixes the level-0 image");
        assert_eq!(tex.data.len(), 4 * 4 * 4);

        // A full redefinition is illegal; a subimage update still works.
        c.call(
            "texImage2D",
            &json!({ "target": TEXTURE_2D, "level": 0, "width": 2, "height": 2,
                     "data": b64::encode(&[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16]) }),
        );
        assert_eq!(c.call("getError", &json!({})), json!(INVALID_OPERATION));
        c.call(
            "texSubImage2D",
            &json!({ "target": TEXTURE_2D, "level": 0, "x": 0, "y": 0, "width": 1, "height": 1,
                     "data": b64::encode(&[9, 9, 9, 9]) }),
        );
        assert_eq!(c.call("getError", &json!({})), json!(0));
        assert_eq!(&c.textures.get(&t).unwrap().data[0..4], &[9, 9, 9, 9]);

        // Bad dimensions / target.
        c.call(
            "texStorage2D",
            &json!({ "target": TEXTURE_2D, "levels": 1, "internalformat": RGBA8, "width": 0, "height": 4 }),
        );
        assert_eq!(c.call("getError", &json!({})), json!(INVALID_VALUE));
        c.call(
            "texStorage2D",
            &json!({ "target": 0xDEAD, "levels": 1, "internalformat": RGBA8, "width": 4, "height": 4 }),
        );
        assert_eq!(c.call("getError", &json!({})), json!(INVALID_ENUM));

        // A WebGL 1.0 context has no texStorage2D at all.
        let mut v1 = GlContext::new(8, 8);
        v1.call(
            "texStorage2D",
            &json!({ "target": TEXTURE_2D, "levels": 1, "internalformat": RGBA8, "width": 4, "height": 4 }),
        );
        assert_eq!(v1.call("getError", &json!({})), json!(INVALID_OPERATION));
    }

    // ---- KYVELIX-W125A: ES 3.00 uniform-block introspection ----

    /// Vertex shader carrying a uniform block; the block members are found by
    /// scanning the source (the GLSL front-end has no block grammar).
    const VS_UBO: &str = r#"
#version 300 es
layout(std140) uniform Matrices {
    mat4 uProj;
    vec3 uTint;
};
in vec2 aPos;
void main() { gl_Position = uProj * vec4(aPos, 0.0, 1.0); }
"#;

    #[test]
    fn es3_uniform_block_introspection() {
        let mut c = GlContext::new_v2(8, 8);
        let vsid = id_of(&c.call("createShader", &json!({ "type": VERTEX_SHADER })));
        c.call("shaderSource", &json!({ "id": vsid, "src": VS_UBO }));
        c.call("compileShader", &json!({ "id": vsid }));
        let fsid = id_of(&c.call("createShader", &json!({ "type": FRAGMENT_SHADER })));
        c.call("shaderSource", &json!({ "id": fsid, "src": FS_ES3_RED }));
        c.call("compileShader", &json!({ "id": fsid }));
        let p = id_of(&c.call("createProgram", &json!({})));
        c.call("attachShader", &json!({ "program": p, "shader": vsid }));
        c.call("attachShader", &json!({ "program": p, "shader": fsid }));
        c.call("linkProgram", &json!({ "id": p }));

        // Block index by name; INVALID_INDEX for an unknown block.
        assert_eq!(
            c.call(
                "getUniformBlockIndex",
                &json!({ "program": p, "name": "Matrices" })
            ),
            json!(0)
        );
        assert_eq!(
            c.call(
                "getUniformBlockIndex",
                &json!({ "program": p, "name": "Nope" })
            ),
            json!(INVALID_INDEX)
        );
        assert_eq!(
            c.call(
                "getActiveUniformBlockName",
                &json!({ "program": p, "index": 0 })
            ),
            json!("Matrices")
        );

        // std140: mat4 (64) then vec3 padded to 16 → 80 bytes.
        assert_eq!(
            c.call(
                "getActiveUniformBlockParameter",
                &json!({ "program": p, "index": 0, "pname": UNIFORM_BLOCK_DATA_SIZE })
            ),
            json!(80)
        );
        assert_eq!(
            c.call(
                "getActiveUniformBlockParameter",
                &json!({ "program": p, "index": 0, "pname": UNIFORM_BLOCK_ACTIVE_UNIFORMS })
            ),
            json!(2)
        );
        assert_eq!(
            c.call(
                "getActiveUniformBlockParameter",
                &json!({ "program": p, "index": 0, "pname": UNIFORM_BLOCK_REFERENCED_BY_VERTEX_SHADER })
            ),
            json!(true)
        );
        assert_eq!(
            c.call(
                "getActiveUniformBlockParameter",
                &json!({ "program": p, "index": 0, "pname": UNIFORM_BLOCK_REFERENCED_BY_FRAGMENT_SHADER })
            ),
            json!(false)
        );

        // uniformBlockBinding round-trips through UNIFORM_BLOCK_BINDING.
        c.call(
            "uniformBlockBinding",
            &json!({ "program": p, "index": 0, "binding": 3 }),
        );
        assert_eq!(
            c.call(
                "getActiveUniformBlockParameter",
                &json!({ "program": p, "index": 0, "pname": UNIFORM_BLOCK_BINDING })
            ),
            json!(3)
        );

        // Block members live after the plain uniforms in the active-uniform
        // index space; an unknown name answers INVALID_INDEX.
        let base = c.programs.get(&p).map(|q| q.uniforms.len()).unwrap_or(0) as u32;
        assert_eq!(
            c.call(
                "getActiveUniformBlockParameter",
                &json!({ "program": p, "index": 0, "pname": UNIFORM_BLOCK_ACTIVE_UNIFORM_INDICES })
            ),
            json!([base, base + 1])
        );
        assert_eq!(
            c.call(
                "getUniformIndices",
                &json!({ "program": p, "names": ["uProj", "uTint", "nope"] })
            ),
            json!([base, base + 1, INVALID_INDEX])
        );

        // Out-of-range block index and a bad pname.
        c.call(
            "getActiveUniformBlockParameter",
            &json!({ "program": p, "index": 9, "pname": UNIFORM_BLOCK_DATA_SIZE }),
        );
        assert_eq!(c.call("getError", &json!({})), json!(INVALID_VALUE));
        c.call(
            "getActiveUniformBlockParameter",
            &json!({ "program": p, "index": 0, "pname": TEXTURE_2D }),
        );
        assert_eq!(c.call("getError", &json!({})), json!(INVALID_ENUM));
        c.call(
            "uniformBlockBinding",
            &json!({ "program": p, "index": 9, "binding": 0 }),
        );
        assert_eq!(c.call("getError", &json!({})), json!(INVALID_VALUE));

        // A WebGL 1.0 context has none of the surface.
        let mut v1 = GlContext::new(8, 8);
        v1.call(
            "getUniformBlockIndex",
            &json!({ "program": 1, "name": "Matrices" }),
        );
        assert_eq!(v1.call("getError", &json!({})), json!(INVALID_OPERATION));
    }

    // ---- KYVELIX-W125A: ES 3.00 draw buffers / transform feedback ----

    #[test]
    fn es3_draw_buffers_and_transform_feedback_objects() {
        let mut c = GlContext::new_v2(8, 8);

        // drawBuffers accepts NONE and the COLOR_ATTACHMENTi range.
        c.call(
            "drawBuffers",
            &json!({ "buffers": [COLOR_ATTACHMENT0, COLOR_ATTACHMENT1, NONE] }),
        );
        assert_eq!(c.call("getError", &json!({})), json!(0));
        assert_eq!(
            c.draw_bufs,
            vec![COLOR_ATTACHMENT0, COLOR_ATTACHMENT1, NONE]
        );
        c.call("drawBuffers", &json!({ "buffers": [0x1234] }));
        assert_eq!(c.call("getError", &json!({})), json!(INVALID_VALUE));
        c.call("drawBuffers", &json!({ "buffers": [] }));
        assert_eq!(c.call("getError", &json!({})), json!(INVALID_VALUE));

        // Transform-feedback object bookkeeping.
        let tf = id_of(&c.call("createTransformFeedback", &json!({})));
        assert!(tf > 0);
        assert_eq!(
            c.call("isTransformFeedback", &json!({ "id": tf })),
            json!(true)
        );
        c.call(
            "bindTransformFeedback",
            &json!({ "target": TRANSFORM_FEEDBACK, "id": tf }),
        );
        assert_eq!(c.call("getError", &json!({})), json!(0));
        c.call("beginTransformFeedback", &json!({ "mode": TRIANGLES }));
        assert_eq!(c.call("getError", &json!({})), json!(0));
        c.call("pauseTransformFeedback", &json!({}));
        c.call("resumeTransformFeedback", &json!({}));
        c.call("endTransformFeedback", &json!({}));
        assert_eq!(c.call("getError", &json!({})), json!(0));

        // Capturing into the default object is illegal.
        c.call(
            "bindTransformFeedback",
            &json!({ "target": TRANSFORM_FEEDBACK, "id": 0 }),
        );
        c.call("beginTransformFeedback", &json!({ "mode": TRIANGLES }));
        assert_eq!(c.call("getError", &json!({})), json!(INVALID_OPERATION));

        c.call("deleteTransformFeedback", &json!({ "id": tf }));
        assert_eq!(
            c.call("isTransformFeedback", &json!({ "id": tf })),
            json!(false)
        );
        assert_eq!(c.bound_tf, 0, "deleting the bound object unbinds it");

        // transformFeedbackVaryings validates its arguments.
        let p = make_program(&mut c, VS_ES3_TRI, FS_ES3_RED);
        c.call(
            "transformFeedbackVaryings",
            &json!({ "program": p, "varyings": ["vColor"], "bufferMode": INTERLEAVED_ATTRIBS }),
        );
        assert_eq!(c.call("getError", &json!({})), json!(0));
        c.call(
            "transformFeedbackVaryings",
            &json!({ "program": p, "varyings": ["vColor"], "bufferMode": 0xDEAD }),
        );
        assert_eq!(c.call("getError", &json!({})), json!(INVALID_ENUM));
        assert_eq!(
            c.call(
                "getTransformFeedbackVarying",
                &json!({ "program": p, "index": 0 })
            ),
            json!(null),
            "nothing is ever captured, so no varying is active"
        );
    }

    // ---- KYVELIX-W125A: ES 3.00 gating on a WebGL 1.0 context ----

    #[test]
    fn es3_ops_reject_on_webgl1() {
        let mut c = GlContext::new(8, 8);
        assert_eq!(c.call("createQuery", &json!({})), json!(null));
        assert_eq!(c.call("getError", &json!({})), json!(INVALID_OPERATION));
        assert_eq!(c.call("fenceSync", &json!({})), json!(null));
        assert_eq!(c.call("getError", &json!({})), json!(INVALID_OPERATION));
        assert_eq!(c.call("createSampler", &json!({})), json!(null));
        assert_eq!(c.call("getError", &json!({})), json!(INVALID_OPERATION));
        assert_eq!(c.call("createTransformFeedback", &json!({})), json!(null));
        assert_eq!(c.call("getError", &json!({})), json!(INVALID_OPERATION));
        assert_eq!(c.call("isQuery", &json!({ "id": 1 })), json!(false));
        assert_eq!(c.call("getError", &json!({})), json!(INVALID_OPERATION));
        assert_eq!(c.call("isSync", &json!({ "id": 1 })), json!(false));
        assert_eq!(c.call("getError", &json!({})), json!(INVALID_OPERATION));
        assert_eq!(c.call("isSampler", &json!({ "id": 1 })), json!(false));
        assert_eq!(c.call("getError", &json!({})), json!(INVALID_OPERATION));
        assert_eq!(
            c.call("isTransformFeedback", &json!({ "id": 1 })),
            json!(false)
        );
        assert_eq!(c.call("getError", &json!({})), json!(INVALID_OPERATION));

        for op in [
            "getIndexedParameter",
            "getInternalformatParameter",
            "beginQuery",
            "endQuery",
            "getQuery",
            "getQueryParameter",
            "deleteQuery",
            "deleteSync",
            "clientWaitSync",
            "waitSync",
            "bindBufferBase",
            "bindBufferRange",
            "drawBuffers",
            "texStorage2D",
            "texStorage3D",
            "bindSampler",
            "samplerParameteri",
            "samplerParameterf",
            "getSamplerParameter",
            "bindTransformFeedback",
            "beginTransformFeedback",
            "pauseTransformFeedback",
            "resumeTransformFeedback",
            "endTransformFeedback",
            "deleteTransformFeedback",
            "transformFeedbackVaryings",
            "getTransformFeedbackVarying",
            "getUniformBlockIndex",
            "getActiveUniformBlockName",
            "getActiveUniformBlockParameter",
            "getUniformIndices",
            "uniformBlockBinding",
        ] {
            c.call(
                op,
                &json!({ "target": 0, "index": 0, "id": 1, "query": 1, "sync": 1,
                                "sampler": 1, "tf": 1, "program": 1, "buffer": 1,
                                "pname": 0, "mode": TRIANGLES, "names": [], "buffers": [NONE],
                                "varyings": [], "binding": 0, "condition": 0, "flags": 0,
                                "timeout": 0, "levels": 1, "internalformat": RGBA8,
                                "width": 4, "height": 4, "unit": 0 }),
            );
            assert_eq!(
                c.call("getError", &json!({})),
                json!(INVALID_OPERATION),
                "{op} must be INVALID_OPERATION on a WebGL 1.0 context"
            );
        }
    }

    /// `getInternalformatParameter` answers the sample counts a format
    /// supports (the software rasterizer never multisamples) and rejects an
    /// unknown pname.
    #[test]
    fn es3_get_internalformat_parameter() {
        let mut c = GlContext::new_v2(8, 8);
        assert_eq!(
            c.call(
                "getInternalformatParameter",
                &json!({ "target": 0x8D41, "internalformat": RGBA8, "pname": SAMPLES })
            ),
            json!([0])
        );
        assert_eq!(c.call("getError", &json!({})), json!(0));
        c.call(
            "getInternalformatParameter",
            &json!({ "target": 0x8D41, "internalformat": RGBA8, "pname": 0xDEAD }),
        );
        assert_eq!(c.call("getError", &json!({})), json!(INVALID_ENUM));
    }

    /// A V2 context answers the ES 3.00 uniform-buffer / transform-feedback /
    /// sync limits; a V1 context answers null for every one of them.
    #[test]
    fn es3_ubo_and_tf_limits() {
        let mut v2 = GlContext::new_v2(8, 8);
        for (pname, want) in [
            (MAX_VERTEX_UNIFORM_BLOCKS, json!(12)),
            (MAX_FRAGMENT_UNIFORM_BLOCKS, json!(12)),
            (MAX_COMBINED_UNIFORM_BLOCKS, json!(24)),
            (MAX_UNIFORM_BUFFER_BINDINGS, json!(MAX_UBO_BINDINGS as u64)),
            (MAX_UNIFORM_BLOCK_SIZE, json!(16384)),
            (UNIFORM_BUFFER_OFFSET_ALIGNMENT, json!(256)),
            (MAX_TRANSFORM_FEEDBACK_SEPARATE_ATTRIBS, json!(4)),
            (MAX_TRANSFORM_FEEDBACK_SEPARATE_COMPONENTS, json!(64)),
            (MAX_TRANSFORM_FEEDBACK_INTERLEAVED_COMPONENTS, json!(64)),
            (MAX_CLIENT_WAIT_TIMEOUT_WEBGL, json!(0)),
            (MAX_SERVER_WAIT_TIMEOUT, json!(0)),
        ] {
            assert_eq!(
                v2.call("getParameter", &json!({ "pname": pname })),
                want,
                "pname {pname:#x}"
            );
        }
        let mut v1 = GlContext::new(8, 8);
        assert_eq!(
            v1.call(
                "getParameter",
                &json!({ "pname": MAX_UNIFORM_BUFFER_BINDINGS })
            ),
            json!(null),
            "a WebGL 1.0 context must not answer ES 3.00 limits"
        );
        assert_eq!(
            v1.call(
                "getParameter",
                &json!({ "pname": MAX_TRANSFORM_FEEDBACK_SEPARATE_ATTRIBS })
            ),
            json!(null)
        );
    }
}
