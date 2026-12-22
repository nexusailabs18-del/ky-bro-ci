//! Software GL pipeline (KYVELIX-W88A).
//!
//! [`context`] is the state machine + rasterizer behind the prelude's
//! `WebGLRenderingContext`; [`texture`] is the RGBA8 texture object the
//! GLSL interpreter samples through; [`b64`] moves bulk pixel data across
//! the JS boundary.

pub mod b64;
pub mod context;
pub mod texture;

pub use context::{
    GlContext, GlManager, GlVersion, MAX_BUFFERS, MAX_BUFFER_BYTES, MAX_CONTEXT_BYTES,
    MAX_CONTEXTS, MAX_OBJECTS, MAX_RESOURCE_BYTES, MAX_TEXTURES,
};
