//! Canvas 2D raster backend (KYVELIX-W96A).
//!
//! A real, dependency-light Canvas 2D implementation that mirrors how
//! [`crate::gl`] landed real WebGL: the rasterizer is the workspace's
//! vendored tiny-skia, and the JS surface reaches it through one host
//! function carrying a [`CanvasOp`].
//!
//! ```text
//!  prelude.js  ──__kyvelix_canvas(id, op, json)──▶  CanvasManager
//!                                                     │  CanvasOp
//!                                                     ▼
//!                                                  Canvas2d ──▶ tiny-skia Pixmap
//!                                                     │
//!                                                     └─ pixels() (zero-copy, premultiplied)
//! ```
//!
//! ## Module map
//!
//! | module      | owns |
//! |-------------|------|
//! | [`color`]   | straight RGBA + the CSS colour parser |
//! | [`font`]    | the 8x8 bitmap glyph table |
//! | [`path`]    | the `CanvasPath` segment model + hit testing |
//! | [`state`]   | everything `save()`/`restore()` round-trips |
//! | [`image`]   | `drawImage` / `createPattern` sources |
//! | [`paint`]   | `Style` → tiny-skia `Paint` |
//! | [`text`]    | glyph cache, layout, baselines |
//! | [`op`]      | the [`CanvasOp`] seam enum |
//! | [`context`] | [`Canvas2d`] — the raster context itself |
//! | [`manager`] | [`CanvasManager`] — JSON dispatch over many canvases |
//!
//! ## What is *not* here
//!
//! * No PNG/JPEG codec (`toDataURL` needs one) — the prelude pulls
//!   [`Canvas2d::pixels_straight`] and encodes in JS.
//! * No shaped text (no `rustybuzz`): the built-in 8x8 bitmap font is used.
//! * No blur, no CSS `filter` application, no conic gradients.

pub mod color;
pub mod context;
pub mod font;
pub mod image;
pub mod manager;
pub mod op;
pub mod paint;
pub mod path;
pub mod state;
pub mod text;

pub use color::{parse_css, Rgba};
pub use context::{
    Canvas2d, MAX_COLOR_STOPS, MAX_DIM, MAX_GRADIENTS, MAX_IMAGES, MAX_IMAGE_BYTES,
    MAX_LINE_DASH, MAX_PATTERNS, MAX_PIXELS,
};
pub use image::ImageSource;
pub use manager::{CanvasManager, MAX_CANVASES, MAX_CANVAS_BYTES};
pub use op::{CanvasOp, OpResult};
pub use path::{CanvasPath, PathSeg};
pub use state::{Matrix, Style};
