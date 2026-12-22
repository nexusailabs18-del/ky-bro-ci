//! JSON dispatch over many canvases (KYVELIX-W96A).
//!
//! [`CanvasManager`] is the shape the prelude talks to: one host function,
//! `__kyvelix_canvas(id, op, json)`, multiplexed over every live canvas.
//! It mirrors [`crate::gl::GlManager`] exactly — same id-0 protocol, same
//! `{"err": …}` shape for unknown ids — so the prelude owner can copy the
//! WebGL wiring verbatim.
//!
//! ## Wire protocol
//!
//! ```text
//! {"op":"create","w":300,"h":150}          -> {"id":1}          (id may be 0)
//! {"op":"destroy","id":1}                  -> {}                (id may be 0)
//! {"op":"len"}                             -> {"len":3}         (id must be 0)
//! {"op":"fillRect","x":0,"y":0,"w":10,"h":10}  -> {}            (id must exist)
//! {"op":"measureText","text":"Hi"}         -> {"width":24.0}
//! {"op":"getImageData","x":0,"y":0,"w":2,"h":2}
//!                                          -> {"width":2,"height":2,"data":"<b64>"}
//! {"op":"createLinearGradient","x0":0,"y0":0,"x1":10,"y1":0}
//!                                          -> {"handle":4}
//! ```
//!
//! Bulk pixel data crosses as base64 (the same codec the GL host fn uses),
//! so the prelude needs no binary framing.

use std::collections::HashMap;

use serde_json::{json, Value};

use super::context::Canvas2d;
use super::op::{CanvasOp, OpResult};
use crate::gl::b64;

/// Largest number of live canvases a single [`CanvasManager`] will retain.
/// KYVELIX-W553A: canvases are dropped on `destroy` / owner teardown; this
/// hard cap also evicts the oldest canvas when JS leaks handles and never
/// calls `destroy`, so a tab cycle cannot grow the process map forever.
pub const MAX_CANVASES: usize = 128;
/// Largest total backing-store bytes retained across all canvases in one
/// manager (default cap 64 MiB; oldest canvases are evicted first).
pub const MAX_CANVAS_BYTES: u64 = 64 * 1024 * 1024;

/// Owns every live [`Canvas2d`] and routes JSON calls to them.
#[derive(Debug)]
pub struct CanvasManager {
    canvases: HashMap<u32, Canvas2d>,
    /// owner (tab/context generation) for each canvas id; 0 = shared.
    owners: HashMap<u32, u64>,
    next_id: u32,
}

impl Default for CanvasManager {
    fn default() -> Self {
        Self::new()
    }
}

impl CanvasManager {
    pub fn new() -> Self {
        Self {
            canvases: HashMap::new(),
            owners: HashMap::new(),
            next_id: 1,
        }
    }

    /// Create a canvas, returning its id. `0` means "allocation failed".
    pub fn create(&mut self, w: u32, h: u32) -> u32 {
        self.create_for(0, w, h)
    }

    /// Create a canvas owned by `owner` (a tab/context generation).
    pub fn create_for(&mut self, owner: u64, w: u32, h: u32) -> u32 {
        let canvas = Canvas2d::new(w, h);
        let add = canvas.pixel_bytes();
        while !self.canvases.is_empty()
            && (self.canvases.len() >= MAX_CANVASES
                || self.total_pixel_bytes().saturating_add(add) > MAX_CANVAS_BYTES)
        {
            let Some(oldest) = self.canvases.keys().min().copied() else {
                break;
            };
            self.canvases.remove(&oldest);
            self.owners.remove(&oldest);
        }
        let id = self.next_id.max(1);
        self.next_id = self.next_id.wrapping_add(1).max(1);
        self.canvases.insert(id, canvas);
        self.owners.insert(id, owner);
        id
    }

    pub fn destroy(&mut self, id: u32) {
        self.canvases.remove(&id);
        self.owners.remove(&id);
    }

    /// Drop every canvas owned by `owner` (tab/context close).
    pub fn close_owner(&mut self, owner: u64) -> usize {
        let ids: Vec<u32> = self
            .owners
            .iter()
            .filter_map(|(id, o)| (*o == owner).then_some(*id))
            .collect();
        for id in &ids {
            self.canvases.remove(id);
            self.owners.remove(id);
        }
        ids.len()
    }

    /// Drop every canvas and release the map allocation.
    pub fn clear(&mut self) -> usize {
        let n = self.canvases.len();
        self.canvases.clear();
        self.canvases.shrink_to_fit();
        self.owners.clear();
        self.owners.shrink_to_fit();
        n
    }

    pub fn get(&self, id: u32) -> Option<&Canvas2d> {
        self.canvases.get(&id)
    }

    pub fn get_mut(&mut self, id: u32) -> Option<&mut Canvas2d> {
        self.canvases.get_mut(&id)
    }

    pub fn len(&self) -> usize {
        self.canvases.len()
    }

    pub fn owner_len(&self, owner: u64) -> usize {
        self.owners.values().filter(|o| **o == owner).count()
    }

    /// Total backing-store bytes across all retained canvases.
    pub fn total_pixel_bytes(&self) -> u64 {
        self.canvases.values().map(Canvas2d::pixel_bytes).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.canvases.is_empty()
    }

    /// Dispatch one JSON request. `id == 0` addresses the manager itself
    /// (`create` / `destroy` / `len`); every other op needs a live canvas.
    pub fn call(&mut self, id: u32, op: &str, args: &Value) -> Value {
        match op {
            "create" => {
                let w = arg_u(args, "w").unwrap_or(300);
                let h = arg_u(args, "h").unwrap_or(150);
                let owner = args.get("owner").and_then(Value::as_u64).unwrap_or(0);
                json!({ "id": self.create_for(owner, w, h) })
            }
            "destroy" => {
                let target = args.get("id").and_then(Value::as_u64).unwrap_or(id as u64) as u32;
                self.destroy(target);
                json!({})
            }
            "len" => json!({ "len": self.len() }),
            "closeOwner" => {
                let owner = args.get("owner").and_then(Value::as_u64).unwrap_or(0);
                json!({ "freed": self.close_owner(owner) })
            }
            "clearAll" => json!({ "freed": self.clear() }),
            "stats" => json!({
                "len": self.len(),
                "bytes": self.total_pixel_bytes(),
                "owners": self.owners.len(),
            }),
            _ => {
                let Some(canvas) = self.canvases.get_mut(&id) else {
                    return json!({ "err": format!("unknown canvas id {id}") });
                };
                let Some(parsed) = parse_op(op, args) else {
                    return json!({ "err": format!("unknown canvas op {op}") });
                };
                result_json(canvas.exec(parsed))
            }
        }
    }
}

/// Turn an [`OpResult`] into the JSON the prelude reads.
fn result_json(r: OpResult) -> Value {
    match r {
        OpResult::Unit => json!({}),
        OpResult::Bool(b) => json!({ "value": b }),
        OpResult::Num(n) => json!({ "value": n }),
        OpResult::Handle(h) => json!({ "handle": h }),
        OpResult::Pixels {
            width,
            height,
            data,
        } => json!({
            "width": width,
            "height": height,
            "data": b64::encode(&data),
        }),
    }
}

// ------------------------------------------------------------ JSON -> CanvasOp

fn arg_f(args: &Value, key: &str) -> Option<f64> {
    args.get(key).and_then(Value::as_f64)
}

fn arg_u(args: &Value, key: &str) -> Option<u32> {
    args.get(key).and_then(Value::as_u64).map(|v| v as u32)
}

fn arg_str(args: &Value, key: &str) -> Option<String> {
    args.get(key).and_then(Value::as_str).map(str::to_string)
}

fn arg_f4(args: &Value, key: &str) -> Option<[f64; 4]> {
    let a = args.get(key)?.as_array()?;
    if a.len() != 4 {
        return None;
    }
    Some([
        a[0].as_f64()?,
        a[1].as_f64()?,
        a[2].as_f64()?,
        a[3].as_f64()?,
    ])
}

fn arg_fvec(args: &Value, key: &str) -> Option<Vec<f64>> {
    let a = args.get(key)?.as_array()?;
    a.iter().map(|v| v.as_f64()).collect()
}

fn arg_opt_f(args: &Value, key: &str) -> Option<Option<f64>> {
    match args.get(key) {
        None | Some(Value::Null) => Some(None),
        Some(v) => v.as_f64().map(Some),
    }
}

fn arg_opt_str(args: &Value, key: &str) -> Option<Option<String>> {
    match args.get(key) {
        None | Some(Value::Null) => Some(None),
        Some(v) => v.as_str().map(|s| Some(s.to_string())),
    }
}

/// `f(a,b,c,d,e,f)` — a Canvas 2D transform matrix.
macro_rules! f6 {
    ($args:expr, $k:literal) => {
        match $args.get($k).and_then(Value::as_array) {
            Some(a) if a.len() == 6 => Some([
                a[0].as_f64()?,
                a[1].as_f64()?,
                a[2].as_f64()?,
                a[3].as_f64()?,
                a[4].as_f64()?,
                a[5].as_f64()?,
            ]),
            _ => None,
        }
    };
}

fn parse_op(op: &str, a: &Value) -> Option<CanvasOp> {
    let n = |k: &str| arg_f(a, k);
    let s = |k: &str| arg_str(a, k);
    let u = |k: &str| arg_u(a, k);
    Some(match op {
        // ---------------------------------------------------------------- rects
        "fillRect" => CanvasOp::FillRect(n("x")?, n("y")?, n("w")?, n("h")?),
        "strokeRect" => CanvasOp::StrokeRect(n("x")?, n("y")?, n("w")?, n("h")?),
        "clearRect" => CanvasOp::ClearRect(n("x")?, n("y")?, n("w")?, n("h")?),

        // ----------------------------------------------------------- path build
        "beginPath" => CanvasOp::BeginPath,
        "closePath" => CanvasOp::ClosePath,
        "moveTo" => CanvasOp::MoveTo(n("x")?, n("y")?),
        "lineTo" => CanvasOp::LineTo(n("x")?, n("y")?),
        "quadraticCurveTo" => CanvasOp::QuadraticCurveTo(n("cpx")?, n("cpy")?, n("x")?, n("y")?),
        "bezierCurveTo" => CanvasOp::BezierCurveTo(
            n("cp1x")?,
            n("cp1y")?,
            n("cp2x")?,
            n("cp2y")?,
            n("x")?,
            n("y")?,
        ),
        "arc" => CanvasOp::Arc(
            n("x")?,
            n("y")?,
            n("r")?,
            n("start")?,
            n("end")?,
            a.get("ccw").and_then(Value::as_bool).unwrap_or(false),
        ),
        "ellipse" => CanvasOp::Ellipse(
            n("x")?,
            n("y")?,
            n("rx")?,
            n("ry")?,
            n("rotation")?,
            n("start")?,
            n("end")?,
            a.get("ccw").and_then(Value::as_bool).unwrap_or(false),
        ),
        "arcTo" => CanvasOp::ArcTo(n("x1")?, n("y1")?, n("x2")?, n("y2")?, n("r")?),
        "rect" => CanvasOp::Rect(n("x")?, n("y")?, n("w")?, n("h")?),
        "roundRect" => {
            CanvasOp::RoundRect(n("x")?, n("y")?, n("w")?, n("h")?, arg_fvec(a, "radii")?)
        }

        // --------------------------------------------------------- path painting
        "fill" => CanvasOp::Fill(arg_opt_str(a, "rule")?),
        "stroke" => CanvasOp::Stroke,
        "clip" => CanvasOp::Clip(arg_opt_str(a, "rule")?),
        "isPointInPath" => CanvasOp::IsPointInPath(n("x")?, n("y")?, arg_opt_str(a, "rule")?),
        "isPointInStroke" => CanvasOp::IsPointInStroke(n("x")?, n("y")?),

        // ------------------------------------------------------------ transform
        "save" => CanvasOp::Save,
        "restore" => CanvasOp::Restore,
        "setTransform" => {
            let m = f6!(a, "m")?;
            CanvasOp::SetTransform(m[0], m[1], m[2], m[3], m[4], m[5])
        }
        "transform" => {
            let m = f6!(a, "m")?;
            CanvasOp::Transform(m[0], m[1], m[2], m[3], m[4], m[5])
        }
        "resetTransform" => CanvasOp::ResetTransform,
        "scale" => CanvasOp::Scale(n("x")?, n("y")?),
        "rotate" => CanvasOp::Rotate(n("r")?),
        "translate" => CanvasOp::Translate(n("x")?, n("y")?),

        // --------------------------------------------------------------- styles
        "setFillStyle" => match a.get("gradient").and_then(Value::as_u64) {
            Some(h) => CanvasOp::SetFillStyleGradient(h as u32),
            None => match a.get("pattern").and_then(Value::as_u64) {
                Some(h) => CanvasOp::SetFillStylePattern(h as u32),
                None => CanvasOp::SetFillStyleStr(s("color")?),
            },
        },
        "setStrokeStyle" => match a.get("gradient").and_then(Value::as_u64) {
            Some(h) => CanvasOp::SetStrokeStyleGradient(h as u32),
            None => match a.get("pattern").and_then(Value::as_u64) {
                Some(h) => CanvasOp::SetStrokeStylePattern(h as u32),
                None => CanvasOp::SetStrokeStyleStr(s("color")?),
            },
        },
        "createLinearGradient" => {
            CanvasOp::CreateLinearGradient(n("x0")?, n("y0")?, n("x1")?, n("y1")?)
        }
        "createRadialGradient" => CanvasOp::CreateRadialGradient(
            n("x0")?,
            n("y0")?,
            n("r0")?,
            n("x1")?,
            n("y1")?,
            n("r1")?,
        ),
        "createConicGradient" => CanvasOp::CreateConicGradient(n("angle")?, n("x")?, n("y")?),
        "addColorStop" => CanvasOp::AddColorStop(u("handle")?, n("offset")?, s("color")?),
        "createPattern" => CanvasOp::CreatePattern(u("image")?, s("repetition")?),

        "setLineWidth" => CanvasOp::SetLineWidth(n("w")?),
        "setLineCap" => CanvasOp::SetLineCap(s("cap")?),
        "setLineJoin" => CanvasOp::SetLineJoin(s("join")?),
        "setMiterLimit" => CanvasOp::SetMiterLimit(n("m")?),
        "setLineDash" => CanvasOp::SetLineDash(arg_fvec(a, "dash")?),
        "setLineDashOffset" => CanvasOp::SetLineDashOffset(n("offset")?),

        "setGlobalAlpha" => CanvasOp::SetGlobalAlpha(n("alpha")?),
        "setGlobalCompositeOperation" => CanvasOp::SetGlobalCompositeOperation(s("op")?),
        "setImageSmoothingEnabled" => {
            CanvasOp::SetImageSmoothingEnabled(a.get("on").and_then(Value::as_bool).unwrap_or(true))
        }
        "setImageSmoothingQuality" => CanvasOp::SetImageSmoothingQuality(s("q")?),

        "setShadowColor" => CanvasOp::SetShadowColor(s("color")?),
        "setShadowBlur" => CanvasOp::SetShadowBlur(n("blur")?),
        "setShadowOffsetX" => CanvasOp::SetShadowOffsetX(n("x")?),
        "setShadowOffsetY" => CanvasOp::SetShadowOffsetY(n("y")?),
        "setFilter" => CanvasOp::SetFilter(s("filter")?),

        // ----------------------------------------------------------------- text
        "setFont" => CanvasOp::SetFont(s("font")?),
        "setTextAlign" => CanvasOp::SetTextAlign(s("align")?),
        "setTextBaseline" => CanvasOp::SetTextBaseline(s("baseline")?),
        "setDirection" => CanvasOp::SetDirection(s("dir")?),
        "setLetterSpacing" => CanvasOp::SetLetterSpacing(s("spacing")?),
        "setWordSpacing" => CanvasOp::SetWordSpacing(s("spacing")?),
        "fillText" => CanvasOp::FillText(s("text")?, n("x")?, n("y")?, arg_opt_f(a, "maxWidth")?),
        "strokeText" => {
            CanvasOp::StrokeText(s("text")?, n("x")?, n("y")?, arg_opt_f(a, "maxWidth")?)
        }
        "measureText" => CanvasOp::MeasureText(s("text")?),

        // -------------------------------------------------------------- images
        "drawImage" => CanvasOp::DrawImage {
            image: u("image")?,
            src: arg_f4(a, "src"),
            dx: n("dx")?,
            dy: n("dy")?,
            dw: n("dw")?,
            dh: n("dh")?,
        },
        "putImageData" => CanvasOp::PutImageData {
            width: u("width")?,
            height: u("height")?,
            data: b64::decode(&s("data")?),
            x: n("x")?,
            y: n("y")?,
            dirty: arg_f4(a, "dirty"),
        },
        "getImageData" => CanvasOp::GetImageData(n("x")?, n("y")?, n("w")?, n("h")?),

        // -------------------------------------------------------------- canvas
        "resize" => CanvasOp::Resize(u("w")?, u("h")?),
        "addImage" => CanvasOp::AddImage(u("w")?, u("h")?, b64::decode(&s("data")?)),
        "addImageBytes" => CanvasOp::AddImageBytes(b64::decode(&s("data")?)),
        "dropImage" => CanvasOp::DropImage(u("image")?),

        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mgr() -> CanvasManager {
        CanvasManager::new()
    }

    #[test]
    fn create_and_len() {
        let mut m = mgr();
        assert!(m.is_empty());
        let r = m.call(0, "create", &json!({"w": 8, "h": 8}));
        let id = r["id"].as_u64().expect("id") as u32;
        assert_eq!(id, 1);
        assert_eq!(m.len(), 1);
        assert_eq!(m.call(0, "len", &json!({}))["len"], 1);
        m.call(0, "destroy", &json!({"id": id}));
        assert!(m.is_empty());
    }

    #[test]
    fn unknown_canvas_is_an_error() {
        let mut m = mgr();
        let r = m.call(42, "fillRect", &json!({"x":0,"y":0,"w":1,"h":1}));
        assert!(r.get("err").is_some(), "expected err, got {r}");
    }

    #[test]
    fn unknown_op_is_an_error() {
        let mut m = mgr();
        let id = m.call(0, "create", &json!({"w": 4, "h": 4}))["id"]
            .as_u64()
            .unwrap() as u32;
        let r = m.call(id, "bogusOp", &json!({}));
        assert!(r.get("err").is_some(), "expected err, got {r}");
    }

    #[test]
    fn fill_rect_through_json() {
        let mut m = mgr();
        let id = m.call(0, "create", &json!({"w": 4, "h": 4}))["id"]
            .as_u64()
            .unwrap() as u32;
        m.call(id, "setFillStyle", &json!({"color": "#ff0000"}));
        m.call(id, "fillRect", &json!({"x": 1, "y": 1, "w": 2, "h": 2}));
        let px = m.get(id).unwrap().pixels();
        // (1,1) is red, (0,0) is transparent.
        assert_eq!(&px[20..24], &[255, 0, 0, 255]);
        assert_eq!(&px[0..4], &[0, 0, 0, 0]);
    }

    #[test]
    fn measure_text_through_json() {
        let mut m = mgr();
        let id = m.call(0, "create", &json!({"w": 100, "h": 20}))["id"]
            .as_u64()
            .unwrap() as u32;
        m.call(id, "setFont", &json!({"font": "16px sans-serif"}));
        let r = m.call(id, "measureText", &json!({"text": "Hi"}));
        assert_eq!(r["value"], 32.0);
    }

    #[test]
    fn get_image_data_through_json_is_base64() {
        let mut m = mgr();
        let id = m.call(0, "create", &json!({"w": 2, "h": 1}))["id"]
            .as_u64()
            .unwrap() as u32;
        m.call(id, "setFillStyle", &json!({"color": "white"}));
        m.call(id, "fillRect", &json!({"x": 0, "y": 0, "w": 2, "h": 1}));
        let r = m.call(id, "getImageData", &json!({"x": 0, "y": 0, "w": 2, "h": 1}));
        assert_eq!(r["width"], 2);
        assert_eq!(r["height"], 1);
        let data = b64::decode(r["data"].as_str().unwrap());
        assert_eq!(data, vec![255, 255, 255, 255, 255, 255, 255, 255]);
    }

    #[test]
    fn add_and_draw_image() {
        let mut m = mgr();
        let id = m.call(0, "create", &json!({"w": 4, "h": 4}))["id"]
            .as_u64()
            .unwrap() as u32;
        let img = b64::encode(&[
            255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 0, 255,
        ]);
        let h = m.call(id, "addImage", &json!({"w": 2, "h": 2, "data": img}))["handle"]
            .as_u64()
            .unwrap() as u32;
        assert!(h > 0);
        m.call(
            id,
            "drawImage",
            &json!({"image": h, "dx": 0, "dy": 0, "dw": 2, "dh": 2}),
        );
        let px = m.get(id).unwrap().pixels();
        assert_eq!(&px[0..4], &[255, 0, 0, 255]);
        m.call(id, "dropImage", &json!({"image": h}));
        assert_eq!(m.get(id).unwrap().image_count(), 0);
    }

    #[test]
    fn gradient_handle_roundtrip() {
        let mut m = mgr();
        let id = m.call(0, "create", &json!({"w": 10, "h": 10}))["id"]
            .as_u64()
            .unwrap() as u32;
        let h = m.call(
            id,
            "createLinearGradient",
            &json!({"x0": 0, "y0": 0, "x1": 10, "y1": 0}),
        )["handle"]
            .as_u64()
            .unwrap() as u32;
        m.call(
            id,
            "addColorStop",
            &json!({"handle": h, "offset": 0.0, "color": "red"}),
        );
        m.call(
            id,
            "addColorStop",
            &json!({"handle": h, "offset": 1.0, "color": "blue"}),
        );
        m.call(id, "setFillStyle", &json!({"gradient": h}));
        m.call(id, "fillRect", &json!({"x": 0, "y": 0, "w": 10, "h": 10}));
        let px = m.get(id).unwrap().pixels();
        // Left edge is red-dominant, right edge blue-dominant.
        assert!(px[0] > px[36], "left should be redder than right");
        assert!(px[38] > px[2], "right should be bluer than left");
    }
}
