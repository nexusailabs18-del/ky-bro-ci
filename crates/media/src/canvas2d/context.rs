//! The Canvas 2D raster context (KYVELIX-W96A).
//!
//! [`Canvas2d`] owns a tiny-skia [`Pixmap`] (premultiplied RGBA8, the
//! rasterizer's native layout — `pixels()` hands it out zero-copy) plus the
//! full HTML drawing state. Every JS entry point is one [`CanvasOp`], so the
//! prelude forwards through a single host function and never touches an
//! engine type.
//!
//! ## Borrow strategy
//!
//! Drawing needs `&mut Pixmap` at the same time as `&HashMap<u32, ImageSource>`
//! (a pattern shader borrows its source pixmap). Rather than an `unsafe`
//! lifetime extension, every draw helper destructures `self` into disjoint
//! field borrows first:
//!
//! ```ignore
//! let Self { pixmap, state, gradients, patterns, images, .. } = self;
//! ```
//!
//! which the borrow checker accepts, and keeps the borrow of the image table
//! exactly as long as the `Paint` lives.
//!
//! ## Known approximations
//!
//! * **Shadows** honour offset and colour; `shadowBlur` is approximated by
//!   a small multi-pass spread (tiny-skia has no blur).
//! * **`filter`** is parsed and stored but not applied.
//! * **Conic gradients** and radial gradients with `r0 != 0` fall back to
//!   "paint nothing" (no tiny-skia shader exists).
//! * **Text** uses the built-in 8x8 bitmap font, not a shaped font.

use std::collections::HashMap;

use tiny_skia::{
    BlendMode, ClipMask, FillRule, LineCap, LineJoin, Paint, Path, Pixmap, PixmapPaint, Rect,
    Stroke, StrokeDash, Transform,
};

use super::color::Rgba;
use super::image::{premultiply_pixel, unpremultiply_pixel, ImageSource};
use super::op::{CanvasOp, OpResult};
use super::paint;
use super::path::{parse_fill_rule, CanvasPath};
use super::state::{
    parse_composite_op, parse_font, parse_spacing, CanvasState, ClipEntry, Direction, Gradient,
    GradientKind, LineCap as Cap, LineJoin as Join, Matrix, PatternDef, Repetition, Style,
    TextAlign, TextBaseline,
};
use super::text::{self, GlyphCache, TextLayout};

/// Largest canvas dimension, in pixels.
pub const MAX_DIM: u32 = 8192;
/// Largest canvas area, in pixels.
pub const MAX_PIXELS: u64 = 4_194_304;
/// Deepest `save()` stack.
pub const MAX_STACK: usize = 65_536;
/// KYVELIX-W553A: largest number of image sources one canvas retains.
pub const MAX_IMAGES: usize = 64;
/// Largest total image-source bytes retained by one canvas (32 MiB).
pub const MAX_IMAGE_BYTES: u64 = 32 * 1024 * 1024;
/// Largest number of live gradient handles per canvas.
pub const MAX_GRADIENTS: usize = 256;
/// Largest number of live pattern handles per canvas.
pub const MAX_PATTERNS: usize = 256;
/// Largest colour-stop list per gradient.
pub const MAX_COLOR_STOPS: usize = 256;
/// Largest line-dash list accepted by `setLineDash`.
pub const MAX_LINE_DASH: usize = 1024;

/// A live Canvas 2D raster context.
#[derive(Debug)]
pub struct Canvas2d {
    pixmap: Pixmap,
    state: CanvasState,
    stack: Vec<CanvasState>,
    path: CanvasPath,
    gradients: HashMap<u32, Gradient>,
    patterns: HashMap<u32, PatternDef>,
    images: HashMap<u32, ImageSource>,
    next_handle: u32,
    glyphs: GlyphCache,
}

impl Canvas2d {
    /// Create a `w` x `h` canvas. Dimensions are clamped to
    /// [`MAX_DIM`] / [`MAX_PIXELS`]; a zero or unallocatable size yields a
    /// 1x1 canvas so the object is always usable.
    pub fn new(w: u32, h: u32) -> Self {
        let (w, h) = clamp_dims(w, h);
        let pixmap = Pixmap::new(w, h).unwrap_or_else(|| Pixmap::new(1, 1).expect("1x1 pixmap"));
        Self {
            pixmap,
            state: CanvasState::default(),
            stack: Vec::new(),
            path: CanvasPath::new(),
            gradients: HashMap::new(),
            patterns: HashMap::new(),
            images: HashMap::new(),
            next_handle: 1,
            glyphs: GlyphCache::new(),
        }
    }

    pub fn width(&self) -> u32 {
        self.pixmap.width()
    }

    pub fn height(&self) -> u32 {
        self.pixmap.height()
    }

    /// Backing-store bytes held by this canvas.
    pub fn pixel_bytes(&self) -> u64 {
        self.pixmap.width() as u64 * self.pixmap.height() as u64 * 4
    }

    /// Total bytes of all retained image sources (bounded by
    /// [`MAX_IMAGES`] / [`MAX_IMAGE_BYTES`]).
    pub fn image_bytes(&self) -> u64 {
        self.images
            .values()
            .map(|img| img.pixmap.data().len() as u64)
            .sum()
    }

    /// Number of gradient / pattern handles retained (for bounds tests).
    pub fn resource_counts(&self) -> (usize, usize, usize) {
        (self.images.len(), self.gradients.len(), self.patterns.len())
    }

    /// Raw premultiplied RGBA8 framebuffer, zero-copy.
    pub fn pixels(&self) -> &[u8] {
        self.pixmap.data()
    }

    /// Straight (non-premultiplied) RGBA8 copy — what `getImageData` and
    /// `toDataURL` need.
    pub fn pixels_straight(&self) -> Vec<u8> {
        let n = self.pixmap.width() as usize * self.pixmap.height() as usize;
        let src = self.pixmap.data();
        let mut out = Vec::with_capacity(n * 4);
        for i in 0..n {
            out.extend_from_slice(&unpremultiply_pixel([
                src[i * 4],
                src[i * 4 + 1],
                src[i * 4 + 2],
                src[i * 4 + 3],
            ]));
        }
        out
    }

    /// The current transform (for callers that need it outside `exec`).
    pub fn matrix(&self) -> Matrix {
        self.state.matrix
    }

    /// Snapshot the framebuffer as an image source (canvas-as-`drawImage`).
    pub fn snapshot(&self) -> ImageSource {
        ImageSource::from_pixmap(self.pixmap.clone())
    }

    /// Register an image from straight RGBA8 and return its handle.
    pub fn add_image(&mut self, width: u32, height: u32, data: &[u8]) -> Option<u32> {
        let img = ImageSource::from_straight_rgba(width, height, data)?;
        Some(self.insert_image(img))
    }

    /// Register an image from *encoded* bytes (PNG/JPEG/GIF/BMP/ICO) and
    /// return its handle (KYVELIX-W115A). Returns `None` when the bytes are
    /// not a decodable image.
    pub fn add_image_from_bytes(&mut self, data: &[u8]) -> Option<u32> {
        let img = ImageSource::from_bytes(data)?;
        Some(self.insert_image(img))
    }

    /// Register an already-decoded image and return its handle.
    /// KYVELIX-W553A: bounded — evicts the oldest image sources when the
    /// count or byte budget is reached.
    pub fn insert_image(&mut self, img: ImageSource) -> u32 {
        let add = img.pixmap.data().len() as u64;
        while !self.images.is_empty()
            && (self.images.len() >= MAX_IMAGES
                || self.image_bytes().saturating_add(add) > MAX_IMAGE_BYTES)
        {
            let Some(oldest) = self.images.keys().min().copied() else {
                break;
            };
            self.images.remove(&oldest);
        }
        let h = self.next_handle;
        self.next_handle = self.next_handle.wrapping_add(1).max(1);
        self.images.insert(h, img);
        h
    }

    pub fn drop_image(&mut self, handle: u32) {
        self.images.remove(&handle);
    }

    pub fn image_count(&self) -> usize {
        self.images.len()
    }

    /// Execute one Canvas 2D API call.
    pub fn exec(&mut self, op: CanvasOp) -> OpResult {
        match op {
            // ------------------------------------------------------------ rects
            CanvasOp::FillRect(x, y, w, h) => {
                let (x, y, w, h) = normalize_rect(x, y, w, h);
                if let Some(r) = Rect::from_xywh(x as f32, y as f32, w as f32, h as f32) {
                    self.fill_rect(r);
                }
                OpResult::Unit
            }
            CanvasOp::StrokeRect(x, y, w, h) => {
                let (x, y, w, h) = normalize_rect(x, y, w, h);
                if w > 0.0 && h > 0.0 {
                    let mut p = CanvasPath::new();
                    p.rect(x, y, w, h);
                    if let Some(path) = p.to_skia() {
                        self.stroke_path(&path);
                    }
                }
                OpResult::Unit
            }
            CanvasOp::ClearRect(x, y, w, h) => {
                let (x, y, w, h) = normalize_rect(x, y, w, h);
                self.clear_rect(x, y, w, h);
                OpResult::Unit
            }

            // ------------------------------------------------------- path build
            CanvasOp::BeginPath => {
                self.path.clear();
                OpResult::Unit
            }
            CanvasOp::ClosePath => {
                self.path.close();
                OpResult::Unit
            }
            CanvasOp::MoveTo(x, y) => {
                self.path.move_to(x, y);
                OpResult::Unit
            }
            CanvasOp::LineTo(x, y) => {
                self.path.line_to(x, y);
                OpResult::Unit
            }
            CanvasOp::QuadraticCurveTo(cpx, cpy, x, y) => {
                self.path.quad_to(cpx, cpy, x, y);
                OpResult::Unit
            }
            CanvasOp::BezierCurveTo(a, b, c, d, e, f) => {
                self.path.cubic_to(a, b, c, d, e, f);
                OpResult::Unit
            }
            CanvasOp::Arc(x, y, r, start, end, ccw) => {
                self.path.ellipse(x, y, r, r, 0.0, start, end, ccw);
                OpResult::Unit
            }
            CanvasOp::Ellipse(x, y, rx, ry, rot, start, end, ccw) => {
                self.path.ellipse(x, y, rx, ry, rot, start, end, ccw);
                OpResult::Unit
            }
            CanvasOp::ArcTo(x1, y1, x2, y2, r) => {
                self.path.arc_to(x1, y1, x2, y2, r);
                OpResult::Unit
            }
            CanvasOp::Rect(x, y, w, h) => {
                self.path.rect(x, y, w, h);
                OpResult::Unit
            }
            CanvasOp::RoundRect(x, y, w, h, radii) => {
                self.round_rect(x, y, w, h, &radii);
                OpResult::Unit
            }

            // ----------------------------------------------------- path painting
            CanvasOp::Fill(rule) => {
                let rule = rule
                    .as_deref()
                    .map(parse_fill_rule)
                    .unwrap_or(FillRule::Winding);
                if let Some(path) = self.path.to_skia() {
                    self.fill_path(&path, rule);
                }
                OpResult::Unit
            }
            CanvasOp::Stroke => {
                if let Some(path) = self.path.to_skia() {
                    self.stroke_path(&path);
                }
                OpResult::Unit
            }
            CanvasOp::Clip(rule) => {
                let rule = rule
                    .as_deref()
                    .map(parse_fill_rule)
                    .unwrap_or(FillRule::Winding);
                if !self.path.is_empty() {
                    self.state.clip.push(ClipEntry {
                        path: self.path.clone(),
                        rule,
                    });
                }
                OpResult::Unit
            }
            CanvasOp::IsPointInPath(x, y, rule) => {
                let rule = rule
                    .as_deref()
                    .map(parse_fill_rule)
                    .unwrap_or(FillRule::Winding);
                let inv = self.state.matrix.invert();
                let (ux, uy) = inv.map_point(x, y);
                OpResult::Bool(self.path.contains(ux, uy, rule))
            }
            CanvasOp::IsPointInStroke(x, y) => {
                let inv = self.state.matrix.invert();
                let (ux, uy) = inv.map_point(x, y);
                OpResult::Bool(self.point_in_stroke(ux, uy))
            }

            // -------------------------------------------------------- transform
            CanvasOp::Save => {
                if self.stack.len() < MAX_STACK {
                    self.stack.push(self.state.clone());
                }
                OpResult::Unit
            }
            CanvasOp::Restore => {
                if let Some(s) = self.stack.pop() {
                    self.state = s;
                }
                OpResult::Unit
            }
            CanvasOp::SetTransform(a, b, c, d, e, f) => {
                self.state.matrix = Matrix::new(a, b, c, d, e, f);
                OpResult::Unit
            }
            CanvasOp::Transform(a, b, c, d, e, f) => {
                let m = Matrix::new(a, b, c, d, e, f);
                self.state.matrix = self.state.matrix.then(&m);
                OpResult::Unit
            }
            CanvasOp::ResetTransform => {
                self.state.matrix = Matrix::IDENTITY;
                OpResult::Unit
            }
            CanvasOp::Scale(sx, sy) => {
                let m = Matrix::new(sx, 0.0, 0.0, sy, 0.0, 0.0);
                self.state.matrix = self.state.matrix.then(&m);
                OpResult::Unit
            }
            CanvasOp::Rotate(r) => {
                let (s, c) = r.sin_cos();
                let m = Matrix::new(c, s, -s, c, 0.0, 0.0);
                self.state.matrix = self.state.matrix.then(&m);
                OpResult::Unit
            }
            CanvasOp::Translate(tx, ty) => {
                let m = Matrix::new(1.0, 0.0, 0.0, 1.0, tx, ty);
                self.state.matrix = self.state.matrix.then(&m);
                OpResult::Unit
            }

            // ------------------------------------------------------------- style
            CanvasOp::SetFillStyleStr(s) => {
                if let Some(c) = super::color::parse_css(&s) {
                    self.state.fill = Style::Solid(c);
                }
                OpResult::Unit
            }
            CanvasOp::SetStrokeStyleStr(s) => {
                if let Some(c) = super::color::parse_css(&s) {
                    self.state.stroke = Style::Solid(c);
                }
                OpResult::Unit
            }
            CanvasOp::SetFillStyleGradient(h) => {
                self.state.fill = Style::Gradient(h);
                OpResult::Unit
            }
            CanvasOp::SetStrokeStyleGradient(h) => {
                self.state.stroke = Style::Gradient(h);
                OpResult::Unit
            }
            CanvasOp::SetFillStylePattern(h) => {
                self.state.fill = Style::Pattern(h);
                OpResult::Unit
            }
            CanvasOp::SetStrokeStylePattern(h) => {
                self.state.stroke = Style::Pattern(h);
                OpResult::Unit
            }

            CanvasOp::CreateLinearGradient(x0, y0, x1, y1) => {
                OpResult::Handle(self.new_gradient(Gradient {
                    kind: GradientKind::Linear { x0, y0, x1, y1 },
                    stops: Vec::new(),
                }))
            }
            CanvasOp::CreateRadialGradient(x0, y0, r0, x1, y1, r1) => {
                OpResult::Handle(self.new_gradient(Gradient {
                    kind: GradientKind::Radial {
                        x0,
                        y0,
                        r0,
                        x1,
                        y1,
                        r1,
                    },
                    stops: Vec::new(),
                }))
            }
            CanvasOp::CreateConicGradient(start_angle, x, y) => {
                OpResult::Handle(self.new_gradient(Gradient {
                    kind: GradientKind::Conic { start_angle, x, y },
                    stops: Vec::new(),
                }))
            }
            CanvasOp::AddColorStop(handle, offset, css) => {
                if let Some(c) = super::color::parse_css(&css) {
                    if let Some(g) = self.gradients.get_mut(&handle) {
                        let offset = offset.clamp(0.0, 1.0);
                        if offset.is_finite() && g.stops.len() < MAX_COLOR_STOPS {
                            g.stops.push((offset, c));
                        }
                    }
                }
                OpResult::Unit
            }
            CanvasOp::CreatePattern(image, repetition) => {
                let repetition = match repetition.to_ascii_lowercase().as_str() {
                    "repeat-x" => Repetition::RepeatX,
                    "repeat-y" => Repetition::RepeatY,
                    "no-repeat" => Repetition::NoRepeat,
                    _ => Repetition::Repeat,
                };
                if !self.images.contains_key(&image) {
                    return OpResult::Handle(0);
                }
                while self.patterns.len() >= MAX_PATTERNS {
                    let Some(oldest) = self.patterns.keys().min().copied() else {
                        break;
                    };
                    self.patterns.remove(&oldest);
                }
                let h = self.next_handle;
                self.next_handle = self.next_handle.wrapping_add(1).max(1);
                self.patterns.insert(
                    h,
                    PatternDef {
                        image,
                        repetition,
                        matrix: Matrix::IDENTITY,
                    },
                );
                OpResult::Handle(h)
            }

            CanvasOp::SetLineWidth(w) => {
                if w.is_finite() && w > 0.0 {
                    self.state.line.width = w;
                }
                OpResult::Unit
            }
            CanvasOp::SetLineCap(s) => {
                self.state.line.cap = match s.as_str() {
                    "round" => Cap::Round,
                    "square" => Cap::Square,
                    _ => Cap::Butt,
                };
                OpResult::Unit
            }
            CanvasOp::SetLineJoin(s) => {
                self.state.line.join = match s.as_str() {
                    "round" => Join::Round,
                    "bevel" => Join::Bevel,
                    _ => Join::Miter,
                };
                OpResult::Unit
            }
            CanvasOp::SetMiterLimit(m) => {
                if m.is_finite() && m > 0.0 {
                    self.state.line.miter_limit = m;
                }
                OpResult::Unit
            }
            CanvasOp::SetLineDash(dash) => {
                if dash.iter().all(|v| v.is_finite() && *v >= 0.0) {
                    let mut d: Vec<f64> = if dash.len() % 2 == 1 {
                        let mut v = dash.clone();
                        v.extend_from_slice(&dash);
                        v
                    } else {
                        dash
                    };
                    // A zero-length dash list means "solid".
                    d.retain(|v| *v != 0.0);
                    if d.len() > MAX_LINE_DASH {
                        d.truncate(MAX_LINE_DASH);
                    }
                    self.state.line.dash = d;
                }
                OpResult::Unit
            }
            CanvasOp::SetLineDashOffset(o) => {
                if o.is_finite() {
                    self.state.line.dash_offset = o;
                }
                OpResult::Unit
            }

            CanvasOp::SetGlobalAlpha(a) => {
                if a.is_finite() {
                    self.state.global_alpha = a.clamp(0.0, 1.0);
                }
                OpResult::Unit
            }
            CanvasOp::SetGlobalCompositeOperation(s) => {
                if let Some(m) = parse_composite_op(&s) {
                    self.state.composite = m;
                }
                OpResult::Unit
            }
            CanvasOp::SetImageSmoothingEnabled(on) => {
                self.state.smoothing_enabled = on;
                OpResult::Unit
            }
            CanvasOp::SetImageSmoothingQuality(s) => {
                self.state.smoothing_quality = match s.as_str() {
                    "low" => tiny_skia::FilterQuality::Nearest,
                    "medium" => tiny_skia::FilterQuality::Bilinear,
                    "high" => tiny_skia::FilterQuality::Bicubic,
                    _ => self.state.smoothing_quality,
                };
                OpResult::Unit
            }

            CanvasOp::SetShadowColor(s) => {
                if let Some(c) = super::color::parse_css(&s) {
                    self.state.shadow.color = c;
                }
                OpResult::Unit
            }
            CanvasOp::SetShadowBlur(b) => {
                if b.is_finite() && b >= 0.0 {
                    self.state.shadow.blur = b;
                }
                OpResult::Unit
            }
            CanvasOp::SetShadowOffsetX(x) => {
                if x.is_finite() {
                    self.state.shadow.offset_x = x;
                }
                OpResult::Unit
            }
            CanvasOp::SetShadowOffsetY(y) => {
                if y.is_finite() {
                    self.state.shadow.offset_y = y;
                }
                OpResult::Unit
            }
            CanvasOp::SetFilter(s) => {
                self.state.filter = s;
                OpResult::Unit
            }

            // -------------------------------------------------------------- text
            CanvasOp::SetFont(s) => {
                let (size, family, weight, italic) = parse_font(&s);
                self.state.text.size = size;
                self.state.text.family = family;
                self.state.text.weight = weight;
                self.state.text.italic = italic;
                OpResult::Unit
            }
            CanvasOp::SetTextAlign(s) => {
                self.state.text.align = match s.as_str() {
                    "start" => TextAlign::Start,
                    "end" => TextAlign::End,
                    "left" => TextAlign::Left,
                    "right" => TextAlign::Right,
                    "center" => TextAlign::Center,
                    _ => self.state.text.align,
                };
                OpResult::Unit
            }
            CanvasOp::SetTextBaseline(s) => {
                self.state.text.baseline = match s.as_str() {
                    "top" => TextBaseline::Top,
                    "hanging" => TextBaseline::Hanging,
                    "middle" => TextBaseline::Middle,
                    "alphabetic" => TextBaseline::Alphabetic,
                    "ideographic" => TextBaseline::Ideographic,
                    "bottom" => TextBaseline::Bottom,
                    _ => self.state.text.baseline,
                };
                OpResult::Unit
            }
            CanvasOp::SetDirection(s) => {
                self.state.text.direction = match s.as_str() {
                    "ltr" => Direction::Ltr,
                    "rtl" => Direction::Rtl,
                    _ => Direction::Inherit,
                };
                OpResult::Unit
            }
            CanvasOp::SetLetterSpacing(s) => {
                self.state.text.letter_spacing = parse_spacing(&s);
                OpResult::Unit
            }
            CanvasOp::SetWordSpacing(s) => {
                // The bitmap font has no per-word metrics; stored for parity.
                self.state.text.letter_spacing =
                    self.state.text.letter_spacing.max(parse_spacing(&s));
                OpResult::Unit
            }
            CanvasOp::FillText(text, x, y, max_width) => {
                self.fill_text(&text, x, y, max_width);
                OpResult::Unit
            }
            CanvasOp::StrokeText(text, x, y, max_width) => {
                self.stroke_text(&text, x, y, max_width);
                OpResult::Unit
            }
            CanvasOp::MeasureText(text) => {
                let l = self.layout_text(&text, 0.0);
                OpResult::Num(l.width)
            }

            // ----------------------------------------------------------- images
            CanvasOp::DrawImage {
                image,
                src,
                dx,
                dy,
                dw,
                dh,
            } => {
                self.draw_image(image, src, dx, dy, dw, dh);
                OpResult::Unit
            }
            CanvasOp::PutImageData {
                width,
                height,
                data,
                x,
                y,
                dirty,
            } => {
                self.put_image_data(width, height, &data, x, y, dirty);
                OpResult::Unit
            }
            CanvasOp::GetImageData(x, y, w, h) => {
                let (w, h) = (w.max(0.0) as u32, h.max(0.0) as u32);
                OpResult::Pixels {
                    width: w,
                    height: h,
                    data: self.get_image_data(x, y, w, h),
                }
            }

            // ----------------------------------------------------------- canvas
            CanvasOp::Resize(w, h) => {
                self.resize(w, h);
                OpResult::Unit
            }
            CanvasOp::AddImage(width, height, data) => match self.add_image(width, height, &data) {
                Some(h) => OpResult::Handle(h),
                None => OpResult::Handle(0),
            },
            CanvasOp::AddImageBytes(data) => match self.add_image_from_bytes(&data) {
                Some(h) => OpResult::Handle(h),
                None => OpResult::Handle(0),
            },
            CanvasOp::DropImage(h) => {
                self.drop_image(h);
                OpResult::Unit
            }
        }
    }

    // --------------------------------------------------------------- helpers

    fn new_gradient(&mut self, g: Gradient) -> u32 {
        while self.gradients.len() >= MAX_GRADIENTS {
            let Some(oldest) = self.gradients.keys().min().copied() else {
                break;
            };
            self.gradients.remove(&oldest);
        }
        let h = self.next_handle;
        self.next_handle = self.next_handle.wrapping_add(1).max(1);
        self.gradients.insert(h, g);
        h
    }

    /// Resize the backing store. Per spec this also resets the drawing state.
    fn resize(&mut self, w: u32, h: u32) {
        let (w, h) = clamp_dims(w, h);
        if w == self.pixmap.width() && h == self.pixmap.height() {
            return;
        }
        if let Some(p) = Pixmap::new(w, h) {
            self.pixmap = p;
        }
        self.state = CanvasState::default();
        self.stack.clear();
        self.path.clear();
    }

    fn shadow_active(&self) -> bool {
        let s = self.state.shadow;
        s.color.a > 0 && (s.offset_x != 0.0 || s.offset_y != 0.0 || s.blur > 0.0)
    }

    /// `copy` replaces the *whole* canvas, not just the drawn shape, so
    /// everything the shape does not cover has to be cleared first.
    fn clear_if_copy(&mut self) {
        if self.state.composite == BlendMode::Source {
            self.pixmap.fill(tiny_skia::Color::TRANSPARENT);
        }
    }

    fn shadow_matrix(&self) -> Matrix {
        let s = self.state.shadow;
        let m = Matrix::new(1.0, 0.0, 0.0, 1.0, s.offset_x, s.offset_y);
        self.state.matrix.then(&m)
    }

    /// Build the clip mask for the current clip stack. The path has to be
    /// transformed by the CTM first — tiny-skia clips live in device space.
    fn build_clip(state: &CanvasState, w: u32, h: u32) -> Option<ClipMask> {
        if state.clip.is_empty() {
            return None;
        }
        let ts = state.matrix.to_skia();
        let mut mask = ClipMask::new();
        let mut any = false;
        for e in &state.clip {
            let path = e.path.to_skia()?;
            let path = path.transform(ts)?;
            if !any {
                mask.set_path(w, h, &path, e.rule, true)?;
                any = true;
            } else {
                mask.intersect_path(&path, e.rule, true);
            }
        }
        if any {
            Some(mask)
        } else {
            None
        }
    }

    fn stroke(&self) -> Stroke {
        let l = &self.state.line;
        let mut s = Stroke {
            width: l.width.max(0.0) as f32,
            miter_limit: l.miter_limit as f32,
            line_cap: match l.cap {
                Cap::Butt => LineCap::Butt,
                Cap::Round => LineCap::Round,
                Cap::Square => LineCap::Square,
            },
            line_join: match l.join {
                Join::Miter => LineJoin::Miter,
                Join::Round => LineJoin::Round,
                Join::Bevel => LineJoin::Bevel,
            },
            dash: None,
        };
        if !l.dash.is_empty() {
            let d: Vec<f32> = l.dash.iter().map(|v| *v as f32).collect();
            if let Some(sd) = StrokeDash::new(d, l.dash_offset as f32) {
                s.dash = Some(sd);
            }
        }
        s
    }

    // ------------------------------------------------------------ primitives

    fn fill_rect(&mut self, rect: Rect) {
        self.clear_if_copy();
        if self.shadow_active() {
            let m = self.shadow_matrix();
            let c = self.state.shadow.color;
            let Self {
                pixmap,
                state,
                gradients,
                patterns,
                images,
                ..
            } = self;
            let clip = Self::build_clip(state, pixmap.width(), pixmap.height());
            if let Some(p) = paint::make_paint(Style::Solid(c), state, gradients, patterns, images)
            {
                pixmap
                    .as_mut()
                    .fill_rect(rect, &p, m.to_skia(), clip.as_ref());
            }
        }
        let m = self.state.matrix;
        let style = self.state.fill;
        let Self {
            pixmap,
            state,
            gradients,
            patterns,
            images,
            ..
        } = self;
        let clip = Self::build_clip(state, pixmap.width(), pixmap.height());
        if let Some(p) = paint::make_paint(style, state, gradients, patterns, images) {
            pixmap
                .as_mut()
                .fill_rect(rect, &p, m.to_skia(), clip.as_ref());
        }
    }

    fn clear_rect(&mut self, x: f64, y: f64, w: f64, h: f64) {
        if w <= 0.0 || h <= 0.0 {
            return;
        }
        let Some(rect) = Rect::from_xywh(x as f32, y as f32, w as f32, h as f32) else {
            return;
        };
        // clearRect ignores alpha/composite/shadow but honours the CTM+clip.
        let m = self.state.matrix;
        let Self { pixmap, state, .. } = self;
        let clip = Self::build_clip(state, pixmap.width(), pixmap.height());
        let p = Paint {
            shader: tiny_skia::Shader::SolidColor(Rgba::TRANSPARENT.to_color()),
            blend_mode: tiny_skia::BlendMode::Source,
            anti_alias: true,
            force_hq_pipeline: false,
        };
        pixmap
            .as_mut()
            .fill_rect(rect, &p, m.to_skia(), clip.as_ref());
    }

    fn fill_path(&mut self, path: &Path, rule: FillRule) {
        self.clear_if_copy();
        if self.shadow_active() {
            let m = self.shadow_matrix();
            let c = self.state.shadow.color;
            let Self {
                pixmap,
                state,
                gradients,
                patterns,
                images,
                ..
            } = self;
            let clip = Self::build_clip(state, pixmap.width(), pixmap.height());
            if let Some(p) = paint::make_paint(Style::Solid(c), state, gradients, patterns, images)
            {
                pixmap
                    .as_mut()
                    .fill_path(path, &p, rule, m.to_skia(), clip.as_ref());
            }
        }
        let m = self.state.matrix;
        let style = self.state.fill;
        let Self {
            pixmap,
            state,
            gradients,
            patterns,
            images,
            ..
        } = self;
        let clip = Self::build_clip(state, pixmap.width(), pixmap.height());
        if let Some(p) = paint::make_paint(style, state, gradients, patterns, images) {
            pixmap
                .as_mut()
                .fill_path(path, &p, rule, m.to_skia(), clip.as_ref());
        }
    }

    fn stroke_path(&mut self, path: &Path) {
        let stroke = self.stroke();
        self.clear_if_copy();
        if self.shadow_active() {
            let m = self.shadow_matrix();
            let c = self.state.shadow.color;
            let Self {
                pixmap,
                state,
                gradients,
                patterns,
                images,
                ..
            } = self;
            let clip = Self::build_clip(state, pixmap.width(), pixmap.height());
            if let Some(p) = paint::make_paint(Style::Solid(c), state, gradients, patterns, images)
            {
                pixmap
                    .as_mut()
                    .stroke_path(path, &p, &stroke, m.to_skia(), clip.as_ref());
            }
        }
        let m = self.state.matrix;
        let style = self.state.stroke;
        let Self {
            pixmap,
            state,
            gradients,
            patterns,
            images,
            ..
        } = self;
        let clip = Self::build_clip(state, pixmap.width(), pixmap.height());
        if let Some(p) = paint::make_paint(style, state, gradients, patterns, images) {
            pixmap
                .as_mut()
                .stroke_path(path, &p, &stroke, m.to_skia(), clip.as_ref());
        }
    }

    // ------------------------------------------------------------------ text

    /// Lay out `text` with the current text state, starting the pen at `x`.
    fn layout_text(&self, text: &str, x: f64) -> TextLayout {
        let t = &self.state.text;
        text::layout(text, x, t.size, t.letter_spacing)
    }

    /// Full text placement: returns (pen x, baseline y, glyph scale).
    fn text_placement(
        &self,
        text: &str,
        x: f64,
        y: f64,
        max_width: Option<f64>,
    ) -> (f64, f64, f64, f64) {
        let t = &self.state.text;
        let raw = text::layout(text, 0.0, t.size, t.letter_spacing);
        let scale = match max_width {
            Some(mw) if mw > 0.0 && raw.width > mw => mw / raw.width.max(f64::EPSILON),
            _ => 1.0,
        };
        let width = raw.width * scale;
        let ox = text::align_offset(t.align, width);
        let oy = text::baseline_offset(t.baseline, t.size);
        let pen = x + ox;
        let baseline = y + oy;
        let glyph_scale = (t.size / text::GLYPH_CELL) * scale;
        (pen, baseline, glyph_scale, scale)
    }

    fn fill_text(&mut self, text: &str, x: f64, y: f64, max_width: Option<f64>) {
        self.clear_if_copy();
        let (pen, baseline, glyph_scale, _) = self.text_placement(text, x, y, max_width);
        let layout = self.layout_text(text, pen);
        let ctm = self.state.matrix;
        if self.shadow_active() {
            let m = self.shadow_matrix();
            let c = self.state.shadow.color;
            let Self {
                pixmap,
                state,
                gradients,
                patterns,
                images,
                glyphs,
                ..
            } = self;
            let clip = Self::build_clip(state, pixmap.width(), pixmap.height());
            if let Some(p) = paint::make_paint(Style::Solid(c), state, gradients, patterns, images)
            {
                let mut pm = pixmap.as_mut();
                for (ch, px) in &layout.glyphs {
                    let Some(gp) = glyphs.get(*ch) else { continue };
                    let ts = text::glyph_transform(&m, *px, baseline, glyph_scale);
                    pm.fill_path(gp, &p, FillRule::Winding, ts, clip.as_ref());
                }
            }
        }
        let style = self.state.fill;
        let Self {
            pixmap,
            state,
            gradients,
            patterns,
            images,
            glyphs,
            ..
        } = self;
        let clip = Self::build_clip(state, pixmap.width(), pixmap.height());
        if let Some(p) = paint::make_paint(style, state, gradients, patterns, images) {
            let mut pm = pixmap.as_mut();
            for (ch, px) in &layout.glyphs {
                let Some(gp) = glyphs.get(*ch) else { continue };
                let ts = text::glyph_transform(&ctm, *px, baseline, glyph_scale);
                pm.fill_path(gp, &p, FillRule::Winding, ts, clip.as_ref());
            }
        }
    }

    fn stroke_text(&mut self, text: &str, x: f64, y: f64, max_width: Option<f64>) {
        self.clear_if_copy();
        let (pen, baseline, glyph_scale, _) = self.text_placement(text, x, y, max_width);
        let layout = self.layout_text(text, pen);
        let ctm = self.state.matrix;
        let stroke = self.stroke();
        let style = self.state.stroke;
        let Self {
            pixmap,
            state,
            gradients,
            patterns,
            images,
            glyphs,
            ..
        } = self;
        let clip = Self::build_clip(state, pixmap.width(), pixmap.height());
        let Some(p) = paint::make_paint(style, state, gradients, patterns, images) else {
            return;
        };
        let mut pm = pixmap.as_mut();
        for (ch, px) in &layout.glyphs {
            let Some(gp) = glyphs.get(*ch) else { continue };
            // Pre-transform so `lineWidth` is not scaled by the glyph size.
            let ts = text::glyph_transform(&ctm, *px, baseline, glyph_scale);
            let Some(tp) = gp.clone().transform(ts) else {
                continue;
            };
            pm.stroke_path(&tp, &p, &stroke, Transform::identity(), clip.as_ref());
        }
    }

    // ---------------------------------------------------------------- images

    #[allow(clippy::too_many_arguments)]
    fn draw_image(
        &mut self,
        image: u32,
        src: Option<[f64; 4]>,
        dx: f64,
        dy: f64,
        dw: f64,
        dh: f64,
    ) {
        self.clear_if_copy();
        let Self {
            pixmap,
            state,
            gradients,
            patterns,
            images,
            ..
        } = self;
        let Some(img) = images.get(&image) else {
            return;
        };
        if img.is_empty() {
            return;
        }
        let (sx, sy, sw, sh) = match src {
            Some([a, b, c, d]) => (a, b, c, d),
            None => (0.0, 0.0, img.width as f64, img.height as f64),
        };
        if sw <= 0.0 || sh <= 0.0 || dw == 0.0 || dh == 0.0 {
            return;
        }
        // Source rect -> destination rect, then through the CTM.
        let local = Matrix::new(
            dw / sw,
            0.0,
            0.0,
            dh / sh,
            dx - sx * (dw / sw),
            dy - sy * (dh / sh),
        );
        let ts = state.matrix.then(&local).to_skia();
        let clip = Self::build_clip(state, pixmap.width(), pixmap.height());
        let pp = PixmapPaint {
            opacity: state.global_alpha.clamp(0.0, 1.0) as f32,
            blend_mode: state.composite,
            quality: if state.smoothing_enabled {
                state.smoothing_quality
            } else {
                tiny_skia::FilterQuality::Nearest
            },
        };
        let _ = (gradients, patterns);
        pixmap
            .as_mut()
            .draw_pixmap(0, 0, img.pixmap.as_ref(), &pp, ts, clip.as_ref());
    }

    fn get_image_data(&self, x: f64, y: f64, w: u32, h: u32) -> Vec<u8> {
        if w == 0 || h == 0 {
            return Vec::new();
        }
        let cw = self.pixmap.width() as i64;
        let ch = self.pixmap.height() as i64;
        let x0 = x.round() as i64;
        let y0 = y.round() as i64;
        let mut out = vec![0u8; (w as usize) * (h as usize) * 4];
        let src = self.pixmap.data();
        for row in 0..h as i64 {
            let sy = y0 + row;
            if sy < 0 || sy >= ch {
                continue;
            }
            for col in 0..w as i64 {
                let sx = x0 + col;
                if sx < 0 || sx >= cw {
                    continue;
                }
                let si = (sy * cw + sx) as usize * 4;
                let di = ((row * w as i64 + col) as usize) * 4;
                out[di..di + 4].copy_from_slice(&unpremultiply_pixel([
                    src[si],
                    src[si + 1],
                    src[si + 2],
                    src[si + 3],
                ]));
            }
        }
        out
    }

    #[allow(clippy::too_many_arguments)]
    fn put_image_data(
        &mut self,
        width: u32,
        height: u32,
        data: &[u8],
        x: f64,
        y: f64,
        dirty: Option<[f64; 4]>,
    ) {
        if width == 0 || height == 0 || data.len() < width as usize * height as usize * 4 {
            return;
        }
        // Dirty rect, in image-data coordinates.
        let (rx, ry, rw, rh) = match dirty {
            Some([a, b, c, d]) => (
                a.max(0.0) as u32,
                b.max(0.0) as u32,
                (c.max(0.0) as u32).min(width),
                (d.max(0.0) as u32).min(height),
            ),
            None => (0, 0, width, height),
        };
        if rw == 0 || rh == 0 {
            return;
        }
        let cw = self.pixmap.width() as i64;
        let ch = self.pixmap.height() as i64;
        let ox = x.round() as i64;
        let oy = y.round() as i64;
        let dst = self.pixmap.data_mut();
        for row in 0..rh as i64 {
            let sy = oy + ry as i64 + row;
            if sy < 0 || sy >= ch {
                continue;
            }
            for col in 0..rw as i64 {
                let sx = ox + rx as i64 + col;
                if sx < 0 || sx >= cw {
                    continue;
                }
                let si = ((ry as i64 + row) * width as i64 + rx as i64 + col) as usize * 4;
                let di = (sy * cw + sx) as usize * 4;
                let p = premultiply_pixel(data[si], data[si + 1], data[si + 2], data[si + 3]);
                dst[di..di + 4].copy_from_slice(&p);
            }
        }
    }

    // ------------------------------------------------------------- hit tests

    /// Distance from a point to the stroked outline of the current path.
    fn point_in_stroke(&self, x: f64, y: f64) -> bool {
        let half = self.state.line.width / 2.0;
        let subs = self.path.flatten();
        for sp in &subs {
            for pair in sp.windows(2) {
                if dist_to_segment(x, y, pair[0], pair[1]) <= half {
                    return true;
                }
            }
        }
        false
    }

    /// `roundRect` — four straight edges joined by quarter arcs.
    fn round_rect(&mut self, x: f64, y: f64, w: f64, h: f64, radii: &[f64]) {
        // Flatten [rx, ry] pairs into 4 corner radii.
        let mut corners = [(0.0, 0.0); 4];
        if radii.is_empty() {
            return;
        }
        if radii.len() == 1 {
            let r = radii[0];
            corners = [(r, r); 4];
        } else if radii.len() == 2 {
            let (a, b) = (radii[0], radii[1]);
            corners = [(a, a), (b, b), (a, a), (b, b)];
        } else {
            for (i, slot) in corners.iter_mut().enumerate() {
                let base = i * 2;
                if base + 1 < radii.len() {
                    *slot = (radii[base], radii[base + 1]);
                } else if base < radii.len() {
                    *slot = (radii[base], radii[base]);
                }
            }
        }
        // Clamp so the arcs never overlap.
        let max = (w.abs() / 2.0).min(h.abs() / 2.0);
        for c in corners.iter_mut() {
            c.0 = c.0.abs().min(max).max(0.0);
            c.1 = c.1.abs().min(max).max(0.0);
        }
        let (tl, tr, br, bl) = (corners[0], corners[1], corners[2], corners[3]);
        // Start just past the top-left arc.
        self.path.move_to(x + tl.0, y);
        self.path.line_to(x + w - tr.0, y);
        if tr.0 > 0.0 || tr.1 > 0.0 {
            self.path.ellipse(
                x + w - tr.0,
                y + tr.1,
                tr.0,
                tr.1,
                0.0,
                -std::f64::consts::FRAC_PI_2,
                0.0,
                false,
            );
        }
        self.path.line_to(x + w, y + h - br.1);
        if br.0 > 0.0 || br.1 > 0.0 {
            self.path.ellipse(
                x + w - br.0,
                y + h - br.1,
                br.0,
                br.1,
                0.0,
                0.0,
                std::f64::consts::FRAC_PI_2,
                false,
            );
        }
        self.path.line_to(x + bl.0, y + h);
        if bl.0 > 0.0 || bl.1 > 0.0 {
            self.path.ellipse(
                x + bl.0,
                y + h - bl.1,
                bl.0,
                bl.1,
                0.0,
                std::f64::consts::FRAC_PI_2,
                std::f64::consts::PI,
                false,
            );
        }
        self.path.line_to(x, y + tl.1);
        if tl.0 > 0.0 || tl.1 > 0.0 {
            self.path.ellipse(
                x + tl.0,
                y + tl.1,
                tl.0,
                tl.1,
                0.0,
                std::f64::consts::PI,
                1.5 * std::f64::consts::PI,
                false,
            );
        }
        self.path.close();
    }
}

/// Normalize a possibly-negative width/height rect (Canvas semantics).
fn normalize_rect(x: f64, y: f64, w: f64, h: f64) -> (f64, f64, f64, f64) {
    let (nx, nw) = if w < 0.0 { (x + w, -w) } else { (x, w) };
    let (ny, nh) = if h < 0.0 { (y + h, -h) } else { (y, h) };
    (nx, ny, nw, nh)
}

fn clamp_dims(w: u32, h: u32) -> (u32, u32) {
    let w = w.clamp(1, MAX_DIM);
    let h = h.clamp(1, MAX_DIM);
    if w as u64 * h as u64 > MAX_PIXELS {
        // Scale down preserving aspect ratio.
        let s = (MAX_PIXELS as f64 / (w as f64 * h as f64)).sqrt();
        let nw = ((w as f64 * s).floor() as u32).max(1);
        let nh = ((h as f64 * s).floor() as u32).max(1);
        return (nw.min(MAX_DIM), nh.min(MAX_DIM));
    }
    (w, h)
}

/// Distance from point `p` to segment `a`–`b`.
fn dist_to_segment(px: f64, py: f64, a: (f64, f64), b: (f64, f64)) -> f64 {
    let vx = b.0 - a.0;
    let vy = b.1 - a.1;
    let wx = px - a.0;
    let wy = py - a.1;
    let l2 = vx * vx + vy * vy;
    let t = if l2 <= 0.0 {
        0.0
    } else {
        ((wx * vx + wy * vy) / l2).clamp(0.0, 1.0)
    };
    let cx = a.0 + t * vx;
    let cy = a.1 + t * vy;
    (px - cx).hypot(py - cy)
}

/// Tint an image's alpha silhouette with a solid colour (used for shadows).
#[allow(dead_code)]
fn tinted(img: &ImageSource, color: Rgba) -> Option<Pixmap> {
    let mut out = Pixmap::new(img.width, img.height)?;
    let src = img.pixmap.data();
    let dst = out.data_mut();
    for i in 0..(img.width as usize * img.height as usize) {
        let a = src[i * 4 + 3];
        let p = premultiply_pixel(color.r, color.g, color.b, a);
        dst[i * 4..i * 4 + 4].copy_from_slice(&p);
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Read one pixel as straight RGBA.
    fn px(c: &Canvas2d, x: u32, y: u32) -> [u8; 4] {
        let i = (y * c.width() + x) as usize * 4;
        let s = c.pixels();
        unpremultiply_pixel([s[i], s[i + 1], s[i + 2], s[i + 3]])
    }

    fn red_canvas(w: u32, h: u32) -> Canvas2d {
        let mut c = Canvas2d::new(w, h);
        c.exec(CanvasOp::SetFillStyleStr("#ff0000".into()));
        c
    }

    // ---------------------------------------------------- required test #1
    #[test]
    fn fill_rect_writes_exact_pixels() {
        let mut c = red_canvas(8, 8);
        c.exec(CanvasOp::FillRect(2.0, 3.0, 3.0, 2.0));
        // Inside the rect: opaque red.
        for y in 3..5 {
            for x in 2..5 {
                assert_eq!(px(&c, x, y), [255, 0, 0, 255], "({x},{y}) should be red");
            }
        }
        // Outside: untouched (transparent black).
        assert_eq!(px(&c, 0, 0), [0, 0, 0, 0]);
        assert_eq!(px(&c, 5, 3), [0, 0, 0, 0]);
        assert_eq!(px(&c, 2, 5), [0, 0, 0, 0]);
    }

    #[test]
    fn fill_rect_normalizes_negative_size() {
        let mut c = red_canvas(8, 8);
        c.exec(CanvasOp::FillRect(4.0, 4.0, -2.0, -2.0));
        assert_eq!(px(&c, 2, 2), [255, 0, 0, 255]);
        assert_eq!(px(&c, 3, 3), [255, 0, 0, 255]);
        assert_eq!(px(&c, 4, 4), [0, 0, 0, 0]);
    }

    #[test]
    fn clear_rect_erases_to_transparent() {
        let mut c = red_canvas(8, 8);
        c.exec(CanvasOp::FillRect(0.0, 0.0, 8.0, 8.0));
        assert_eq!(px(&c, 4, 4), [255, 0, 0, 255]);
        c.exec(CanvasOp::ClearRect(2.0, 2.0, 3.0, 3.0));
        assert_eq!(px(&c, 3, 3), [0, 0, 0, 0]);
        assert_eq!(px(&c, 1, 1), [255, 0, 0, 255]);
    }

    // ---------------------------------------------------- required test #2
    #[test]
    fn linear_gradient_interpolates() {
        let mut c = Canvas2d::new(16, 4);
        let g = match c.exec(CanvasOp::CreateLinearGradient(0.0, 0.0, 16.0, 0.0)) {
            OpResult::Handle(h) => h,
            r => panic!("expected a handle, got {r:?}"),
        };
        c.exec(CanvasOp::AddColorStop(g, 0.0, "#ff0000".into()));
        c.exec(CanvasOp::AddColorStop(g, 1.0, "#0000ff".into()));
        c.exec(CanvasOp::SetFillStyleGradient(g));
        c.exec(CanvasOp::FillRect(0.0, 0.0, 16.0, 4.0));

        let left = px(&c, 1, 2);
        let right = px(&c, 14, 2);
        assert!(
            left[0] > 200 && left[2] < 60,
            "left edge should be red, got {left:?}"
        );
        assert!(
            right[2] > 200 && right[0] < 60,
            "right edge should be blue, got {right:?}"
        );

        // Monotonic: red falls and blue rises left -> right.
        let mut prev_r = 300i32;
        let mut prev_b = -1i32;
        for x in 0..16u32 {
            let p = px(&c, x, 2);
            assert!(p[0] as i32 <= prev_r, "red must not increase at x={x}");
            assert!(p[2] as i32 >= prev_b, "blue must not decrease at x={x}");
            prev_r = p[0] as i32;
            prev_b = p[2] as i32;
        }
    }

    #[test]
    fn radial_gradient_falls_off_from_centre() {
        let mut c = Canvas2d::new(32, 32);
        let g = match c.exec(CanvasOp::CreateRadialGradient(
            16.0, 16.0, 0.0, 16.0, 16.0, 16.0,
        )) {
            OpResult::Handle(h) => h,
            r => panic!("expected a handle, got {r:?}"),
        };
        c.exec(CanvasOp::AddColorStop(g, 0.0, "#ffffff".into()));
        c.exec(CanvasOp::AddColorStop(g, 1.0, "#000000".into()));
        c.exec(CanvasOp::SetFillStyleGradient(g));
        c.exec(CanvasOp::FillRect(0.0, 0.0, 32.0, 32.0));
        let centre = px(&c, 16, 16);
        let edge = px(&c, 1, 1);
        assert!(
            centre[0] > 230,
            "centre should be near-white, got {centre:?}"
        );
        assert!(edge[0] < 30, "corner should be near-black, got {edge:?}");
    }

    #[test]
    fn global_alpha_blends() {
        let mut c = Canvas2d::new(4, 4);
        c.exec(CanvasOp::SetFillStyleStr("#ff0000".into()));
        c.exec(CanvasOp::FillRect(0.0, 0.0, 4.0, 4.0));
        c.exec(CanvasOp::SetGlobalAlpha(0.5));
        c.exec(CanvasOp::SetFillStyleStr("#0000ff".into()));
        c.exec(CanvasOp::FillRect(0.0, 0.0, 4.0, 4.0));
        let p = px(&c, 1, 1);
        // 50% blue over opaque red.
        assert!(p[0] > 100 && p[0] < 160, "red should be halved, got {p:?}");
        assert!(p[2] > 100 && p[2] < 160, "blue should be half, got {p:?}");
    }

    // ---------------------------------------------------- required test #3
    #[test]
    fn get_image_data_roundtrips() {
        let mut c = Canvas2d::new(4, 4);
        c.exec(CanvasOp::SetFillStyleStr("#3366cc".into()));
        c.exec(CanvasOp::FillRect(0.0, 0.0, 4.0, 4.0));

        let got = match c.exec(CanvasOp::GetImageData(0.0, 0.0, 4.0, 4.0)) {
            OpResult::Pixels {
                width,
                height,
                data,
            } => {
                assert_eq!((width, height), (4, 4));
                assert_eq!(data.len(), 4 * 4 * 4);
                data
            }
            r => panic!("expected pixels, got {r:?}"),
        };
        // Straight RGBA, exact for opaque colours.
        assert!(got.chunks(4).all(|p| p == [0x33, 0x66, 0xcc, 0xff]));

        // Mutate and write it back.
        let mut back = got.clone();
        for p in back.chunks_mut(4) {
            p[0] = 0x11;
            p[1] = 0x22;
            p[2] = 0x33;
        }
        c.exec(CanvasOp::PutImageData {
            width: 4,
            height: 4,
            data: back.clone(),
            x: 0.0,
            y: 0.0,
            dirty: None,
        });
        let again = match c.exec(CanvasOp::GetImageData(0.0, 0.0, 4.0, 4.0)) {
            OpResult::Pixels { data, .. } => data,
            r => panic!("expected pixels, got {r:?}"),
        };
        assert_eq!(again, back, "putImageData -> getImageData must round-trip");
    }

    #[test]
    fn get_image_data_out_of_bounds_is_transparent() {
        let mut c = red_canvas(4, 4);
        c.exec(CanvasOp::FillRect(0.0, 0.0, 4.0, 4.0));
        // Ask for a 6x2 region: only the left 4x2 exist.
        let d = match c.exec(CanvasOp::GetImageData(0.0, 0.0, 6.0, 2.0)) {
            OpResult::Pixels {
                width,
                height,
                data,
            } => {
                assert_eq!((width, height), (6, 2));
                data
            }
            r => panic!("expected pixels, got {r:?}"),
        };
        assert_eq!(&d[0..4], &[255, 0, 0, 255]);
        assert_eq!(
            &d[16..20],
            &[0, 0, 0, 0],
            "past the right edge is transparent"
        );
    }

    /// KYVELIX-W147A: `putImageData` writes premultiplied storage, so a
    /// fully transparent pixel must land as transparent black — and
    /// `getImageData` (straight-alpha output) must hand it back the same
    /// way, never leaking the stale colour bytes from the input.
    #[test]
    fn put_get_image_data_zero_alpha_is_transparent_black() {
        let mut c = Canvas2d::new(4, 4);
        let mut data = vec![0u8; 4 * 4 * 4];
        for p in data.chunks_mut(4) {
            p.copy_from_slice(&[200, 100, 50, 0]); // coloured but transparent
        }
        c.exec(CanvasOp::PutImageData {
            width: 4,
            height: 4,
            data,
            x: 0.0,
            y: 0.0,
            dirty: None,
        });
        // Raw framebuffer: premultiplied storage invariant a == 0 ⇒ rgb == 0.
        assert!(
            c.pixels().chunks(4).all(|p| p == [0, 0, 0, 0]),
            "premultiplied storage must zero the colour at a == 0"
        );
        let got = match c.exec(CanvasOp::GetImageData(0.0, 0.0, 4.0, 4.0)) {
            OpResult::Pixels { data, .. } => data,
            r => panic!("expected pixels, got {r:?}"),
        };
        assert!(
            got.chunks(4).all(|p| p == [0, 0, 0, 0]),
            "getImageData must return transparent black, got {got:?}"
        );
        // The toDataURL path (pixels_straight) agrees.
        assert!(c.pixels_straight().chunks(4).all(|p| p == [0, 0, 0, 0]));
    }

    /// Half-alpha put/get round-trips exactly (the quantisation step is
    /// symmetric for 128/255), and opaque stays exact.
    #[test]
    fn put_get_image_data_half_alpha_roundtrips() {
        let mut c = Canvas2d::new(2, 1);
        let data: Vec<u8> = vec![255, 255, 255, 128, 10, 20, 30, 255];
        c.exec(CanvasOp::PutImageData {
            width: 2,
            height: 1,
            data,
            x: 0.0,
            y: 0.0,
            dirty: None,
        });
        let got = match c.exec(CanvasOp::GetImageData(0.0, 0.0, 2.0, 1.0)) {
            OpResult::Pixels { data, .. } => data,
            r => panic!("expected pixels, got {r:?}"),
        };
        assert_eq!(&got[0..4], &[255, 255, 255, 128]);
        assert_eq!(&got[4..8], &[10, 20, 30, 255]);
    }

    // ---------------------------------------------------- required test #4
    #[test]
    fn path_fill_triangle_covers_expected_pixels() {
        let mut c = Canvas2d::new(12, 12);
        c.exec(CanvasOp::SetFillStyleStr("#00ff00".into()));
        c.exec(CanvasOp::BeginPath);
        c.exec(CanvasOp::MoveTo(0.0, 0.0));
        c.exec(CanvasOp::LineTo(10.0, 0.0));
        c.exec(CanvasOp::LineTo(0.0, 10.0));
        c.exec(CanvasOp::ClosePath);
        c.exec(CanvasOp::Fill(None));

        // Well inside the hypotenuse (which runs (10,0) -> (0,10)). Pixel (8,1)
        // straddles that edge, so it is anti-aliased — stay clear of it.
        assert_eq!(px(&c, 1, 1), [0, 255, 0, 255]);
        assert_eq!(px(&c, 2, 2), [0, 255, 0, 255]);
        assert_eq!(px(&c, 6, 1), [0, 255, 0, 255]);
        // Outside the triangle.
        assert_eq!(px(&c, 9, 9), [0, 0, 0, 0]);
        assert_eq!(px(&c, 11, 11), [0, 0, 0, 0]);
        // Outside the canvas entirely.
        assert_eq!(px(&c, 0, 11), [0, 0, 0, 0]);
    }

    #[test]
    fn path_fill_evenodd_leaves_a_hole() {
        let mut c = Canvas2d::new(20, 20);
        c.exec(CanvasOp::SetFillStyleStr("#ff0000".into()));
        c.exec(CanvasOp::BeginPath);
        c.exec(CanvasOp::Rect(0.0, 0.0, 20.0, 20.0));
        c.exec(CanvasOp::MoveTo(5.0, 5.0));
        c.exec(CanvasOp::LineTo(15.0, 5.0));
        c.exec(CanvasOp::LineTo(15.0, 15.0));
        c.exec(CanvasOp::LineTo(5.0, 15.0));
        c.exec(CanvasOp::ClosePath);
        c.exec(CanvasOp::Fill(Some("evenodd".into())));
        assert_eq!(px(&c, 2, 2), [255, 0, 0, 255], "ring is filled");
        assert_eq!(px(&c, 10, 10), [0, 0, 0, 0], "hole is empty");
    }

    #[test]
    fn stroke_path_draws_an_outline() {
        let mut c = Canvas2d::new(20, 20);
        c.exec(CanvasOp::SetStrokeStyleStr("#ffffff".into()));
        c.exec(CanvasOp::SetLineWidth(2.0));
        c.exec(CanvasOp::BeginPath);
        c.exec(CanvasOp::MoveTo(2.0, 10.0));
        c.exec(CanvasOp::LineTo(18.0, 10.0));
        c.exec(CanvasOp::Stroke);
        assert_eq!(px(&c, 10, 10), [255, 255, 255, 255], "on the line");
        assert_eq!(px(&c, 10, 2), [0, 0, 0, 0], "far from the line");
    }

    #[test]
    fn arc_fills_a_disc() {
        let mut c = Canvas2d::new(24, 24);
        c.exec(CanvasOp::SetFillStyleStr("#ffffff".into()));
        c.exec(CanvasOp::BeginPath);
        c.exec(CanvasOp::Arc(
            12.0,
            12.0,
            8.0,
            0.0,
            std::f64::consts::TAU,
            false,
        ));
        c.exec(CanvasOp::Fill(None));
        assert_eq!(px(&c, 12, 12), [255, 255, 255, 255], "centre is filled");
        assert_eq!(px(&c, 1, 1), [0, 0, 0, 0], "corner is empty");
    }

    // ---------------------------------------------------- required test #5
    #[test]
    fn put_image_data_writes_pixels() {
        let mut c = Canvas2d::new(4, 4);
        // A 3x1 strip: red, green, blue.
        let data: Vec<u8> = vec![255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255];
        c.exec(CanvasOp::PutImageData {
            width: 3,
            height: 1,
            data,
            x: 1.0,
            y: 0.0,
            dirty: None,
        });
        assert_eq!(px(&c, 1, 0), [255, 0, 0, 255]);
        assert_eq!(px(&c, 2, 0), [0, 255, 0, 255]);
        assert_eq!(px(&c, 3, 0), [0, 0, 255, 255]);
        assert_eq!(px(&c, 0, 0), [0, 0, 0, 0], "untouched column stays clear");
    }

    #[test]
    fn put_image_data_dirty_rect_only_touches_that_rect() {
        let mut c = Canvas2d::new(4, 4);
        // Paint the whole canvas white, then rewrite only the top-left 2x2.
        let white = vec![255u8; 4 * 4 * 4];
        c.exec(CanvasOp::PutImageData {
            width: 4,
            height: 4,
            data: white,
            x: 0.0,
            y: 0.0,
            dirty: None,
        });
        c.exec(CanvasOp::PutImageData {
            width: 4,
            height: 4,
            data: vec![0u8; 4 * 4 * 4],
            x: 0.0,
            y: 0.0,
            dirty: Some([0.0, 0.0, 2.0, 2.0]),
        });
        assert_eq!(px(&c, 0, 0), [0, 0, 0, 0]);
        assert_eq!(px(&c, 1, 1), [0, 0, 0, 0]);
        assert_eq!(px(&c, 2, 2), [255, 255, 255, 255], "outside the dirty rect");
    }

    // ------------------------------------------------------------- behaviour
    #[test]
    fn save_restore_round_trips_state() {
        let mut c = red_canvas(8, 8);
        c.exec(CanvasOp::Save);
        c.exec(CanvasOp::SetFillStyleStr("#0000ff".into()));
        c.exec(CanvasOp::SetGlobalAlpha(0.25));
        c.exec(CanvasOp::Translate(4.0, 4.0));
        assert_eq!(px(&c, 4, 4), [0, 0, 0, 0], "nothing drawn yet");
        c.exec(CanvasOp::Restore);
        c.exec(CanvasOp::FillRect(0.0, 0.0, 8.0, 8.0));
        // Fill style and alpha are back to the pre-save values.
        assert_eq!(px(&c, 0, 0), [255, 0, 0, 255]);
    }

    #[test]
    fn restore_without_save_is_a_noop() {
        let mut c = red_canvas(4, 4);
        c.exec(CanvasOp::SetFillStyleStr("#00ff00".into()));
        c.exec(CanvasOp::Restore);
        c.exec(CanvasOp::FillRect(0.0, 0.0, 4.0, 4.0));
        assert_eq!(
            px(&c, 0, 0),
            [0, 255, 0, 255],
            "state survives a stray restore"
        );
    }

    #[test]
    fn transform_moves_the_rect() {
        let mut c = red_canvas(8, 8);
        c.exec(CanvasOp::Translate(2.0, 3.0));
        c.exec(CanvasOp::FillRect(0.0, 0.0, 2.0, 2.0));
        assert_eq!(px(&c, 2, 3), [255, 0, 0, 255]);
        assert_eq!(px(&c, 0, 0), [0, 0, 0, 0]);
    }

    #[test]
    fn set_transform_replaces_the_matrix() {
        let mut c = red_canvas(8, 8);
        c.exec(CanvasOp::Translate(5.0, 5.0));
        c.exec(CanvasOp::SetTransform(1.0, 0.0, 0.0, 1.0, 1.0, 1.0));
        c.exec(CanvasOp::FillRect(0.0, 0.0, 1.0, 1.0));
        assert_eq!(px(&c, 1, 1), [255, 0, 0, 255]);
        assert_eq!(px(&c, 5, 5), [0, 0, 0, 0]);
    }

    #[test]
    fn clip_restricts_painting() {
        let mut c = red_canvas(8, 8);
        c.exec(CanvasOp::BeginPath);
        c.exec(CanvasOp::Rect(2.0, 2.0, 3.0, 3.0));
        c.exec(CanvasOp::Clip(None));
        c.exec(CanvasOp::FillRect(0.0, 0.0, 8.0, 8.0));
        assert_eq!(px(&c, 3, 3), [255, 0, 0, 255], "inside the clip");
        assert_eq!(px(&c, 0, 0), [0, 0, 0, 0], "outside the clip");
    }

    #[test]
    fn clip_is_undone_by_restore() {
        let mut c = red_canvas(8, 8);
        c.exec(CanvasOp::Save);
        c.exec(CanvasOp::BeginPath);
        c.exec(CanvasOp::Rect(0.0, 0.0, 2.0, 2.0));
        c.exec(CanvasOp::Clip(None));
        c.exec(CanvasOp::Restore);
        c.exec(CanvasOp::FillRect(0.0, 0.0, 8.0, 8.0));
        assert_eq!(
            px(&c, 7, 7),
            [255, 0, 0, 255],
            "clip did not survive restore"
        );
    }

    #[test]
    fn composite_op_copy_replaces() {
        let mut c = Canvas2d::new(4, 4);
        c.exec(CanvasOp::SetFillStyleStr("#ff0000".into()));
        c.exec(CanvasOp::FillRect(0.0, 0.0, 4.0, 4.0));
        c.exec(CanvasOp::SetGlobalCompositeOperation("copy".into()));
        c.exec(CanvasOp::SetFillStyleStr("#0000ff".into()));
        c.exec(CanvasOp::FillRect(1.0, 1.0, 2.0, 2.0));
        assert_eq!(px(&c, 1, 1), [0, 0, 255, 255]);
        assert_eq!(
            px(&c, 0, 0),
            [0, 0, 0, 0],
            "copy erases what it does not cover"
        );
    }

    #[test]
    fn is_point_in_path_respects_the_transform() {
        let mut c = Canvas2d::new(20, 20);
        c.exec(CanvasOp::BeginPath);
        c.exec(CanvasOp::Rect(0.0, 0.0, 4.0, 4.0));
        // Untransformed: (2,2) is inside.
        assert!(matches!(
            c.exec(CanvasOp::IsPointInPath(2.0, 2.0, None)),
            OpResult::Bool(true)
        ));
        // After translating by (10,0), device (12,2) maps to user (2,2).
        c.exec(CanvasOp::Translate(10.0, 0.0));
        assert!(matches!(
            c.exec(CanvasOp::IsPointInPath(12.0, 2.0, None)),
            OpResult::Bool(true)
        ));
        assert!(matches!(
            c.exec(CanvasOp::IsPointInPath(2.0, 2.0, None)),
            OpResult::Bool(false)
        ));
    }

    #[test]
    fn is_point_in_stroke_finds_the_outline() {
        let mut c = Canvas2d::new(20, 20);
        c.exec(CanvasOp::SetLineWidth(4.0));
        c.exec(CanvasOp::BeginPath);
        c.exec(CanvasOp::MoveTo(2.0, 10.0));
        c.exec(CanvasOp::LineTo(18.0, 10.0));
        assert!(matches!(
            c.exec(CanvasOp::IsPointInStroke(10.0, 10.0)),
            OpResult::Bool(true)
        ));
        assert!(matches!(
            c.exec(CanvasOp::IsPointInStroke(10.0, 11.0)),
            OpResult::Bool(true)
        ));
        assert!(matches!(
            c.exec(CanvasOp::IsPointInStroke(10.0, 16.0)),
            OpResult::Bool(false)
        ));
    }

    #[test]
    fn fill_text_draws_ink() {
        let mut c = Canvas2d::new(80, 24);
        c.exec(CanvasOp::SetFont("16px sans-serif".into()));
        c.exec(CanvasOp::SetFillStyleStr("#ffffff".into()));
        c.exec(CanvasOp::FillText("Hi".into(), 4.0, 16.0, None));
        // Somewhere in the glyph box there must be a white pixel.
        let mut ink = 0;
        for y in 0..24u32 {
            for x in 0..80u32 {
                if px(&c, x, y) == [255, 255, 255, 255] {
                    ink += 1;
                }
            }
        }
        assert!(ink > 10, "expected glyph ink, found {ink} pixels");
    }

    #[test]
    fn measure_text_matches_the_advance() {
        let mut c = Canvas2d::new(10, 10);
        c.exec(CanvasOp::SetFont("10px sans-serif".into()));
        assert_eq!(
            c.exec(CanvasOp::MeasureText("abc".into())).as_num(),
            Some(30.0)
        );
        c.exec(CanvasOp::SetLetterSpacing("2px".into()));
        assert_eq!(
            c.exec(CanvasOp::MeasureText("abc".into())).as_num(),
            Some(36.0)
        );
    }

    #[test]
    fn draw_image_blits_source_pixels() {
        let mut c = Canvas2d::new(8, 8);
        // 2x2: red, green / blue, white.
        let data: Vec<u8> = vec![
            255, 0, 0, 255, 0, 255, 0, 255, //
            0, 0, 255, 255, 255, 255, 255, 255,
        ];
        let img = match c.exec(CanvasOp::AddImage(2, 2, data)) {
            OpResult::Handle(h) => h,
            r => panic!("expected a handle, got {r:?}"),
        };
        c.exec(CanvasOp::DrawImage {
            image: img,
            src: None,
            dx: 0.0,
            dy: 0.0,
            dw: 4.0,
            dh: 4.0,
        });
        assert_eq!(px(&c, 0, 0), [255, 0, 0, 255]);
        assert_eq!(px(&c, 3, 0), [0, 255, 0, 255]);
        assert_eq!(px(&c, 0, 3), [0, 0, 255, 255]);
        assert_eq!(px(&c, 3, 3), [255, 255, 255, 255]);
    }

    #[test]
    fn draw_image_source_subrect() {
        let mut c = Canvas2d::new(8, 8);
        // Nearest-neighbour so the 1x1 sub-rect replicates exactly.
        c.exec(CanvasOp::SetImageSmoothingEnabled(false));
        // 2x2: red, green / blue, white — draw only the green pixel.
        let data: Vec<u8> = vec![
            255, 0, 0, 255, 0, 255, 0, 255, //
            0, 0, 255, 255, 255, 255, 255, 255,
        ];
        let img = match c.exec(CanvasOp::AddImage(2, 2, data)) {
            OpResult::Handle(h) => h,
            r => panic!("expected a handle, got {r:?}"),
        };
        c.exec(CanvasOp::DrawImage {
            image: img,
            src: Some([1.0, 0.0, 1.0, 1.0]),
            dx: 0.0,
            dy: 0.0,
            dw: 2.0,
            dh: 2.0,
        });
        assert_eq!(px(&c, 0, 0), [0, 255, 0, 255]);
        assert_eq!(px(&c, 1, 1), [0, 255, 0, 255]);
    }

    #[test]
    fn draw_image_from_encoded_bytes() {
        let mut c = Canvas2d::new(8, 8);
        // A real PNG: red, green / blue, white@50% (KYVELIX-W115A).
        let img = match c.exec(CanvasOp::AddImageBytes(
            crate::image::vectors::PNG_2X2_RGBA.to_vec(),
        )) {
            OpResult::Handle(h) => h,
            r => panic!("expected a handle, got {r:?}"),
        };
        assert_ne!(img, 0, "decoding a real PNG must produce a handle");
        c.exec(CanvasOp::DrawImage {
            image: img,
            src: None,
            dx: 0.0,
            dy: 0.0,
            dw: 2.0,
            dh: 2.0,
        });
        assert_eq!(px(&c, 0, 0), [255, 0, 0, 255]);
        assert_eq!(px(&c, 1, 0), [0, 255, 0, 255]);
        assert_eq!(px(&c, 0, 1), [0, 0, 255, 255]);
        // 50% white over transparent black stays 50% white.
        assert_eq!(px(&c, 1, 1), [255, 255, 255, 128]);
    }

    #[test]
    fn add_image_bytes_rejects_undecodable_data() {
        let mut c = Canvas2d::new(8, 8);
        let h = match c.exec(CanvasOp::AddImageBytes(b"not an image".to_vec())) {
            OpResult::Handle(h) => h,
            r => panic!("expected a handle, got {r:?}"),
        };
        assert_eq!(h, 0, "garbage must yield handle 0");
    }

    #[test]
    fn pattern_tiles() {
        let mut c = Canvas2d::new(8, 8);
        let data: Vec<u8> = vec![255, 0, 0, 255, 0, 0, 255, 255];
        let img = match c.exec(CanvasOp::AddImage(2, 1, data)) {
            OpResult::Handle(h) => h,
            r => panic!("expected a handle, got {r:?}"),
        };
        let pat = match c.exec(CanvasOp::CreatePattern(img, "repeat".into())) {
            OpResult::Handle(h) => h,
            r => panic!("expected a handle, got {r:?}"),
        };
        c.exec(CanvasOp::SetFillStylePattern(pat));
        c.exec(CanvasOp::FillRect(0.0, 0.0, 8.0, 8.0));
        assert_eq!(px(&c, 0, 0), [255, 0, 0, 255]);
        assert_eq!(px(&c, 1, 0), [0, 0, 255, 255]);
        assert_eq!(px(&c, 2, 0), [255, 0, 0, 255], "pattern repeats");
        assert_eq!(px(&c, 3, 0), [0, 0, 255, 255]);
    }

    #[test]
    fn resize_clears_and_resets_state() {
        let mut c = red_canvas(8, 8);
        c.exec(CanvasOp::FillRect(0.0, 0.0, 8.0, 8.0));
        c.exec(CanvasOp::Resize(4, 4));
        assert_eq!((c.width(), c.height()), (4, 4));
        assert_eq!(px(&c, 0, 0), [0, 0, 0, 0], "resize clears the bitmap");
        // State is back to the default (black fill).
        c.exec(CanvasOp::FillRect(0.0, 0.0, 4.0, 4.0));
        assert_eq!(px(&c, 0, 0), [0, 0, 0, 255]);
    }

    #[test]
    fn dims_are_clamped() {
        let c = Canvas2d::new(100_000, 100_000);
        assert!(c.width() <= MAX_DIM);
        assert!(c.height() <= MAX_DIM);
        assert!(c.width() as u64 * c.height() as u64 <= MAX_PIXELS);
        let z = Canvas2d::new(0, 0);
        assert_eq!((z.width(), z.height()), (1, 1));
    }

    #[test]
    fn pixels_are_premultiplied_and_zero_copy() {
        let mut c = Canvas2d::new(2, 1);
        c.exec(CanvasOp::SetFillStyleStr("rgba(255,255,255,0.5)".into()));
        c.exec(CanvasOp::FillRect(0.0, 0.0, 2.0, 1.0));
        // Premultiplied: rgb == a for a 50% white.
        let p = c.pixels();
        assert_eq!(p.len(), 8);
        assert_eq!(p[0], p[3]);
        assert_eq!(p[1], p[3]);
        assert_eq!(p[2], p[3]);
        assert!(p[3] > 120 && p[3] < 135, "alpha ~128, got {}", p[3]);
        // The straight form recovers the original colour.
        assert_eq!(
            c.pixels_straight(),
            vec![255, 255, 255, 128, 255, 255, 255, 128]
        );
    }

    #[test]
    fn shadow_offset_is_honoured() {
        let mut c = Canvas2d::new(16, 16);
        c.exec(CanvasOp::SetShadowColor("rgba(0,0,0,1)".into()));
        c.exec(CanvasOp::SetShadowOffsetX(4.0));
        c.exec(CanvasOp::SetShadowOffsetY(4.0));
        c.exec(CanvasOp::SetFillStyleStr("#ff0000".into()));
        c.exec(CanvasOp::FillRect(0.0, 0.0, 4.0, 4.0));
        assert_eq!(px(&c, 5, 5), [0, 0, 0, 255], "shadow lands at +4,+4");
        assert_eq!(px(&c, 0, 0), [255, 0, 0, 255], "shape is still drawn");
    }

    #[test]
    fn unknown_ops_are_inert() {
        let mut c = Canvas2d::new(4, 4);
        // Bad colour strings leave the previous style alone.
        c.exec(CanvasOp::SetFillStyleStr("#ff0000".into()));
        c.exec(CanvasOp::SetFillStyleStr("not-a-color".into()));
        c.exec(CanvasOp::FillRect(0.0, 0.0, 4.0, 4.0));
        assert_eq!(px(&c, 0, 0), [255, 0, 0, 255]);
        // A bogus composite op is ignored, not fatal.
        c.exec(CanvasOp::SetGlobalCompositeOperation("bogus".into()));
        assert_eq!(c.state.composite, BlendMode::SourceOver);
    }

    #[test]
    fn snapshot_can_be_drawn_back() {
        let mut a = red_canvas(4, 4);
        a.exec(CanvasOp::FillRect(0.0, 0.0, 4.0, 4.0));
        let snap = a.snapshot();
        let mut b = Canvas2d::new(4, 4);
        let h = b.insert_image(snap);
        b.exec(CanvasOp::DrawImage {
            image: h,
            src: None,
            dx: 0.0,
            dy: 0.0,
            dw: 4.0,
            dh: 4.0,
        });
        assert_eq!(px(&b, 0, 0), [255, 0, 0, 255]);
    }
}
