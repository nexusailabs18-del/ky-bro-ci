//! GLSL ES front-end + tree-walking interpreter (KYVELIX-W88A).
//!
//! The surface real pages use: ES 1.00 shaders (`attribute`/`varying`/
//! `gl_FragColor`) and ES 3.00 shaders (`in`/`out`, `#version 300 es`).
//! [`compile`] parses a source for a stage; [`crate::gl`] drives the
//! resulting [`Shader`] through [`interp::Interp`] one invocation at a time.

pub mod ast;
pub mod builtins;
pub mod interp;
pub mod lexer;
pub mod parser;
pub mod value;

pub use ast::{Shader, Stage};
pub use interp::Interp;
pub use value::Val;

/// Parse `src` as a shader for `stage`.
///
/// There is no separate type-check pass: the interpreter reports
/// undeclared identifiers, arity mismatches and bad swizzles as runtime
/// errors, which `compileShader` surfaces through the shader info log.
pub fn compile(src: &str, stage: Stage) -> Result<Shader, String> {
    parser::Parser::new_for_stage(src, Some(stage))?.parse_shader()
}
