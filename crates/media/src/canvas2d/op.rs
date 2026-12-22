//! The Canvas 2D operation enum (KYVELIX-W96A).
//!
//! [`CanvasOp`] is the single seam between the JS surface and the
//! rasterizer: every `CanvasRenderingContext2D` method is one variant, so
//! the prelude forwards *all* calls through one host function
//! (`__kyvelix_canvas`) and never touches engine types.
//!
//! Variants that produce a value (`measureText`, `getImageData`,
//! `createLinearGradient`, …) carry their result in [`OpResult`] returned
//! from [`Canvas2d::exec`](super::context::Canvas2d::exec).
//!
//! Owned payloads (`String`, `Vec<u8>`) are used so an op can be built from
//! JSON without borrowing the source document.

/// Result of executing a [`CanvasOp`].
#[derive(Clone, Debug, PartialEq)]
pub enum OpResult {
    /// The op drew something (or was a no-op).
    Unit,
    Bool(bool),
    Num(f64),
    /// A handle to a gradient / pattern / image object owned by the context.
    Handle(u32),
    /// Straight (non-premultiplied) RGBA8 pixels, row-major.
    Pixels {
        width: u32,
        height: u32,
        data: Vec<u8>,
    },
}

impl OpResult {
    pub fn as_bool(&self) -> bool {
        matches!(self, OpResult::Bool(true))
    }

    pub fn as_num(&self) -> Option<f64> {
        match self {
            OpResult::Num(n) => Some(*n),
            _ => None,
        }
    }

    pub fn as_handle(&self) -> Option<u32> {
        match self {
            OpResult::Handle(h) => Some(*h),
            _ => None,
        }
    }

    pub fn is_unit(&self) -> bool {
        matches!(self, OpResult::Unit)
    }
}

/// One Canvas 2D API call.
#[derive(Clone, Debug, PartialEq)]
pub enum CanvasOp {
    // ---------------------------------------------------------------- rects
    FillRect(f64, f64, f64, f64),
    StrokeRect(f64, f64, f64, f64),
    ClearRect(f64, f64, f64, f64),

    // ----------------------------------------------------------- path build
    BeginPath,
    ClosePath,
    MoveTo(f64, f64),
    LineTo(f64, f64),
    QuadraticCurveTo(f64, f64, f64, f64),
    BezierCurveTo(f64, f64, f64, f64, f64, f64),
    Arc(f64, f64, f64, f64, f64, bool),
    Ellipse(f64, f64, f64, f64, f64, f64, f64, bool),
    ArcTo(f64, f64, f64, f64, f64),
    Rect(f64, f64, f64, f64),
    /// `roundRect(x, y, w, h, radii…)` — radii flattened as
    /// `[tl, tr, br, bl]`, each either a scalar or `[rx, ry]`.
    RoundRect(f64, f64, f64, f64, Vec<f64>),

    // --------------------------------------------------------- path painting
    /// `fill(fillRule?)` — `None` means "nonzero".
    Fill(Option<String>),
    Stroke,
    /// `clip(fillRule?)`.
    Clip(Option<String>),
    IsPointInPath(f64, f64, Option<String>),
    IsPointInStroke(f64, f64),

    // -------------------------------------------------------------- transform
    Save,
    Restore,
    SetTransform(f64, f64, f64, f64, f64, f64),
    Transform(f64, f64, f64, f64, f64, f64),
    ResetTransform,
    Scale(f64, f64),
    Rotate(f64),
    Translate(f64, f64),

    // ------------------------------------------------------------------ style
    SetFillStyleStr(String),
    SetStrokeStyleStr(String),
    SetFillStyleGradient(u32),
    SetStrokeStyleGradient(u32),
    SetFillStylePattern(u32),
    SetStrokeStylePattern(u32),

    CreateLinearGradient(f64, f64, f64, f64),
    CreateRadialGradient(f64, f64, f64, f64, f64, f64),
    CreateConicGradient(f64, f64, f64),
    AddColorStop(u32, f64, String),
    /// `createPattern(imageHandle, repetition)`.
    CreatePattern(u32, String),

    SetLineWidth(f64),
    SetLineCap(String),
    SetLineJoin(String),
    SetMiterLimit(f64),
    SetLineDash(Vec<f64>),
    SetLineDashOffset(f64),

    SetGlobalAlpha(f64),
    SetGlobalCompositeOperation(String),
    SetImageSmoothingEnabled(bool),
    SetImageSmoothingQuality(String),

    SetShadowColor(String),
    SetShadowBlur(f64),
    SetShadowOffsetX(f64),
    SetShadowOffsetY(f64),
    SetFilter(String),

    // ------------------------------------------------------------------- text
    SetFont(String),
    SetTextAlign(String),
    SetTextBaseline(String),
    SetDirection(String),
    SetLetterSpacing(String),
    SetWordSpacing(String),
    FillText(String, f64, f64, Option<f64>),
    StrokeText(String, f64, f64, Option<f64>),
    MeasureText(String),

    // ----------------------------------------------------------------- images
    /// `drawImage(img, dx, dy, dw, dh)` / `(img, dx, dy)` /
    /// `(img, sx, sy, sw, sh, dx, dy, dw, dh)`.
    DrawImage {
        image: u32,
        /// Source sub-rect in image pixels, when the 9-arg form was used.
        src: Option<[f64; 4]>,
        dx: f64,
        dy: f64,
        dw: f64,
        dh: f64,
    },
    /// `putImageData` — `data` is straight RGBA8.
    PutImageData {
        width: u32,
        height: u32,
        data: Vec<u8>,
        x: f64,
        y: f64,
        /// Optional dirty rect `[x, y, w, h]` in image-data coordinates.
        dirty: Option<[f64; 4]>,
    },
    GetImageData(f64, f64, f64, f64),

    // ----------------------------------------------------------------- canvas
    /// `width` / `height` setters.
    Resize(u32, u32),
    /// Register an image (straight RGBA8) and return its handle.
    AddImage(u32, u32, Vec<u8>),
    /// Register an image from encoded bytes (PNG/JPEG/GIF/BMP/ICO) and return
    /// its handle (KYVELIX-W115A).
    AddImageBytes(Vec<u8>),
    /// Release an image handle.
    DropImage(u32),
}

impl CanvasOp {
    /// Short method name, for logs and the JSON dispatch layer.
    pub fn name(&self) -> &'static str {
        match self {
            CanvasOp::FillRect(..) => "fillRect",
            CanvasOp::StrokeRect(..) => "strokeRect",
            CanvasOp::ClearRect(..) => "clearRect",
            CanvasOp::BeginPath => "beginPath",
            CanvasOp::ClosePath => "closePath",
            CanvasOp::MoveTo(..) => "moveTo",
            CanvasOp::LineTo(..) => "lineTo",
            CanvasOp::QuadraticCurveTo(..) => "quadraticCurveTo",
            CanvasOp::BezierCurveTo(..) => "bezierCurveTo",
            CanvasOp::Arc(..) => "arc",
            CanvasOp::Ellipse(..) => "ellipse",
            CanvasOp::ArcTo(..) => "arcTo",
            CanvasOp::Rect(..) => "rect",
            CanvasOp::RoundRect(..) => "roundRect",
            CanvasOp::Fill(_) => "fill",
            CanvasOp::Stroke => "stroke",
            CanvasOp::Clip(_) => "clip",
            CanvasOp::IsPointInPath(..) => "isPointInPath",
            CanvasOp::IsPointInStroke(..) => "isPointInStroke",
            CanvasOp::Save => "save",
            CanvasOp::Restore => "restore",
            CanvasOp::SetTransform(..) => "setTransform",
            CanvasOp::Transform(..) => "transform",
            CanvasOp::ResetTransform => "resetTransform",
            CanvasOp::Scale(..) => "scale",
            CanvasOp::Rotate(_) => "rotate",
            CanvasOp::Translate(..) => "translate",
            CanvasOp::SetFillStyleStr(_) => "fillStyle=",
            CanvasOp::SetStrokeStyleStr(_) => "strokeStyle=",
            CanvasOp::SetFillStyleGradient(_) => "fillStyle=gradient",
            CanvasOp::SetStrokeStyleGradient(_) => "strokeStyle=gradient",
            CanvasOp::SetFillStylePattern(_) => "fillStyle=pattern",
            CanvasOp::SetStrokeStylePattern(_) => "strokeStyle=pattern",
            CanvasOp::CreateLinearGradient(..) => "createLinearGradient",
            CanvasOp::CreateRadialGradient(..) => "createRadialGradient",
            CanvasOp::CreateConicGradient(..) => "createConicGradient",
            CanvasOp::AddColorStop(..) => "addColorStop",
            CanvasOp::CreatePattern(..) => "createPattern",
            CanvasOp::SetLineWidth(_) => "lineWidth=",
            CanvasOp::SetLineCap(_) => "lineCap=",
            CanvasOp::SetLineJoin(_) => "lineJoin=",
            CanvasOp::SetMiterLimit(_) => "miterLimit=",
            CanvasOp::SetLineDash(_) => "lineDashOffset=",
            CanvasOp::SetLineDashOffset(_) => "setLineDash",
            CanvasOp::SetGlobalAlpha(_) => "globalAlpha=",
            CanvasOp::SetGlobalCompositeOperation(_) => "globalCompositeOperation=",
            CanvasOp::SetImageSmoothingEnabled(_) => "imageSmoothingEnabled=",
            CanvasOp::SetImageSmoothingQuality(_) => "imageSmoothingQuality=",
            CanvasOp::SetShadowColor(_) => "shadowColor=",
            CanvasOp::SetShadowBlur(_) => "shadowBlur=",
            CanvasOp::SetShadowOffsetX(_) => "shadowOffsetX=",
            CanvasOp::SetShadowOffsetY(_) => "shadowOffsetY=",
            CanvasOp::SetFilter(_) => "filter=",
            CanvasOp::SetFont(_) => "font=",
            CanvasOp::SetTextAlign(_) => "textAlign=",
            CanvasOp::SetTextBaseline(_) => "textBaseline=",
            CanvasOp::SetDirection(_) => "direction=",
            CanvasOp::SetLetterSpacing(_) => "letterSpacing=",
            CanvasOp::SetWordSpacing(_) => "wordSpacing=",
            CanvasOp::FillText(..) => "fillText",
            CanvasOp::StrokeText(..) => "strokeText",
            CanvasOp::MeasureText(_) => "measureText",
            CanvasOp::DrawImage { .. } => "drawImage",
            CanvasOp::PutImageData { .. } => "putImageData",
            CanvasOp::GetImageData(..) => "getImageData",
            CanvasOp::Resize(..) => "resize",
            CanvasOp::AddImage(..) => "addImage",
            CanvasOp::AddImageBytes(..) => "addImageBytes",
            CanvasOp::DropImage(_) => "dropImage",
        }
    }

    /// True when the op only reads state and can never touch the framebuffer.
    pub fn is_query(&self) -> bool {
        matches!(
            self,
            CanvasOp::IsPointInPath(..)
                | CanvasOp::IsPointInStroke(..)
                | CanvasOp::MeasureText(_)
                | CanvasOp::GetImageData(..)
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_stable() {
        assert_eq!(CanvasOp::FillRect(0.0, 0.0, 1.0, 1.0).name(), "fillRect");
        assert_eq!(CanvasOp::BeginPath.name(), "beginPath");
        assert_eq!(
            CanvasOp::DrawImage {
                image: 1,
                src: None,
                dx: 0.0,
                dy: 0.0,
                dw: 1.0,
                dh: 1.0
            }
            .name(),
            "drawImage"
        );
    }

    #[test]
    fn queries_flagged() {
        assert!(CanvasOp::MeasureText("x".into()).is_query());
        assert!(CanvasOp::GetImageData(0.0, 0.0, 1.0, 1.0).is_query());
        assert!(!CanvasOp::FillRect(0.0, 0.0, 1.0, 1.0).is_query());
    }

    #[test]
    fn op_result_accessors() {
        assert!(OpResult::Bool(true).as_bool());
        assert_eq!(OpResult::Num(2.5).as_num(), Some(2.5));
        assert_eq!(OpResult::Handle(7).as_handle(), Some(7));
        assert!(OpResult::Unit.is_unit());
        assert!(OpResult::Num(1.0).as_handle().is_none());
    }
}
