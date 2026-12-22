//! Geometry type aliases (euclid-backed) shared by the box tree and the
//! flex/grid/positioned/floats layout engines.

use euclid::{Point2D, Rect as EuclidRect, Size2D, Transform2D, Vector2D, UnknownUnit};

pub type Point = Point2D<f32, UnknownUnit>;
pub type Rect = EuclidRect<f32, UnknownUnit>;
pub type Size = Size2D<f32, UnknownUnit>;
pub type Transform = Transform2D<f32, UnknownUnit, UnknownUnit>;
pub type Vector = Vector2D<f32, UnknownUnit>;
