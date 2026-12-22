use crate::geom::{Rect, Point, Size};
use smallvec::SmallVec;

#[derive(Debug, Clone)]
pub struct Viewport {
    pub size: ViewportSize,
    pub device_pixel_ratio: f32,
    pub visual_viewport: VisualViewport,
    pub layout_viewport: LayoutViewport,
    pub pinch_zoom: PinchZoom,
    pub orientation: ViewportOrientation,
    pub meta_viewport: MetaViewport,
}

impl Viewport {
    pub fn new(size: ViewportSize, device_pixel_ratio: f32) -> Self {
        let layout_viewport = LayoutViewport::new(size);
        let visual_viewport = VisualViewport::new(size, device_pixel_ratio);
        
        Self {
            size,
            device_pixel_ratio,
            visual_viewport,
            layout_viewport,
            pinch_zoom: PinchZoom::new(),
            orientation: ViewportOrientation::Portrait,
            meta_viewport: MetaViewport::default(),
        }
    }

    pub fn resize(&mut self, size: ViewportSize) {
        self.size = size;
        self.visual_viewport.resize(size);
        self.layout_viewport.resize(size);
    }

    pub fn set_device_pixel_ratio(&mut self, dpr: f32) {
        self.device_pixel_ratio = dpr;
        self.visual_viewport.set_device_pixel_ratio(dpr);
    }

    pub fn set_orientation(&mut self, orientation: ViewportOrientation) {
        self.orientation = orientation;
    }

    pub fn apply_meta_viewport(&mut self, meta: MetaViewport) {
        self.meta_viewport = meta.clone();
        self.layout_viewport.apply_meta(&meta);
    }

    pub fn pinch_zoom_start(&mut self, center: Point, scale: f32) {
        self.pinch_zoom.start(center, scale);
    }

    pub fn pinch_zoom_update(&mut self, center: Point, scale: f32) {
        self.pinch_zoom.update(center, scale);
        self.visual_viewport.scale = self.pinch_zoom.current_scale;
        self.visual_viewport.offset = self.pinch_zoom.current_offset;
    }

    pub fn pinch_zoom_end(&mut self) {
        self.pinch_zoom.end();
    }

    pub fn scroll_visual(&mut self, delta: Point) {
        self.visual_viewport.scroll(delta);
    }

    pub fn scroll_layout(&mut self, delta: Point) {
        self.layout_viewport.scroll(delta);
    }

    pub fn layout_to_visual(&self, point: Point) -> Point {
        self.visual_viewport.layout_to_visual(point)
    }

    pub fn visual_to_layout(&self, point: Point) -> Point {
        self.visual_viewport.visual_to_layout(point)
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ViewportSize {
    pub width: f32,
    pub height: f32,
}

impl ViewportSize {
    pub fn new(width: f32, height: f32) -> Self {
        Self { width, height }
    }

    pub fn width(&self) -> f32 {
        self.width
    }

    pub fn height(&self) -> f32 {
        self.height
    }

    pub fn area(&self) -> f32 {
        self.width * self.height
    }
}

impl From<Size> for ViewportSize {
    fn from(size: Size) -> Self {
        Self::new(size.width, size.height)
    }
}

impl From<ViewportSize> for Size {
    fn from(size: ViewportSize) -> Self {
        Size::new(size.width, size.height)
    }
}

#[derive(Debug, Clone)]
pub struct VisualViewport {
    pub size: ViewportSize,
    pub offset: Point,
    pub scale: f32,
    pub device_pixel_ratio: f32,
    pub page_zoom: f32,
    pub pinch_zoom: f32,
}

impl VisualViewport {
    pub fn new(size: ViewportSize, device_pixel_ratio: f32) -> Self {
        Self {
            size,
            offset: Point::zero(),
            scale: 1.0,
            device_pixel_ratio,
            page_zoom: 1.0,
            pinch_zoom: 1.0,
        }
    }

    pub fn resize(&mut self, size: ViewportSize) {
        self.size = size;
    }

    pub fn set_device_pixel_ratio(&mut self, dpr: f32) {
        self.device_pixel_ratio = dpr;
    }

    pub fn scroll(&mut self, delta: Point) {
        self.offset += delta;
        self.clamp_offset();
    }

    pub fn set_scale(&mut self, scale: f32) {
        self.scale = scale.clamp(0.1, 10.0);
        self.clamp_offset();
    }

    fn clamp_offset(&mut self) {
        let max_x = (self.layout_width() - self.size.width).max(0.0);
        let max_y = (self.layout_height() - self.size.height).max(0.0);
        
        self.offset.x = self.offset.x.clamp(0.0, max_x);
        self.offset.y = self.offset.y.clamp(0.0, max_y);
    }

    fn layout_width(&self) -> f32 {
        self.size.width * self.scale * self.page_zoom
    }

    fn layout_height(&self) -> f32 {
        self.size.height * self.scale * self.page_zoom
    }

    pub fn layout_to_visual(&self, point: Point) -> Point {
        (point - self.offset) / (self.scale * self.page_zoom)
    }

    pub fn visual_to_layout(&self, point: Point) -> Point {
        point * (self.scale * self.page_zoom) + self.offset
    }

    pub fn visible_rect(&self) -> Rect {
        Rect::new(self.offset, Size::new(self.size.width, self.size.height))
    }
}

#[derive(Debug, Clone)]
pub struct LayoutViewport {
    pub size: ViewportSize,
    pub initial_scale: f32,
    pub minimum_scale: f32,
    pub maximum_scale: f32,
    pub user_scalable: bool,
    pub width: ViewportWidth,
    pub height: ViewportHeight,
}

impl LayoutViewport {
    pub fn new(size: ViewportSize) -> Self {
        Self {
            size,
            initial_scale: 1.0,
            minimum_scale: 0.1,
            maximum_scale: 10.0,
            user_scalable: true,
            width: ViewportWidth::DeviceWidth,
            height: ViewportHeight::DeviceHeight,
        }
    }

    pub fn resize(&mut self, size: ViewportSize) {
        self.size = size;
    }

    pub fn apply_meta(&mut self, meta: &MetaViewport) {
        if let Some(width) = meta.width {
            self.width = width;
        }
        if let Some(height) = meta.height {
            self.height = height;
        }
        if let Some(initial_scale) = meta.initial_scale {
            self.initial_scale = initial_scale.clamp(self.minimum_scale, self.maximum_scale);
        }
        if let Some(minimum_scale) = meta.minimum_scale {
            self.minimum_scale = minimum_scale.clamp(0.1, self.maximum_scale);
        }
        if let Some(maximum_scale) = meta.maximum_scale {
            self.maximum_scale = maximum_scale.clamp(self.minimum_scale, 10.0);
        }
        if let Some(user_scalable) = meta.user_scalable {
            self.user_scalable = user_scalable;
        }
    }

    pub fn scroll(&mut self, _delta: Point) {
    }

    pub fn effective_width(&self) -> f32 {
        match self.width {
            ViewportWidth::DeviceWidth => self.size.width,
            ViewportWidth::Length(l) => l,
            ViewportWidth::Auto => self.size.width,
        }
    }

    pub fn effective_height(&self) -> f32 {
        match self.height {
            ViewportHeight::DeviceHeight => self.size.height,
            ViewportHeight::Length(l) => l,
            ViewportHeight::Auto => self.size.height,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ViewportWidth {
    DeviceWidth,
    Length(f32),
    Auto,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ViewportHeight {
    DeviceHeight,
    Length(f32),
    Auto,
}

#[derive(Debug, Clone)]
pub struct PinchZoom {
    pub active: bool,
    pub start_center: Point,
    pub start_scale: f32,
    pub current_scale: f32,
    pub current_offset: Point,
    pub velocity: Point,
}

impl PinchZoom {
    pub fn new() -> Self {
        Self {
            active: false,
            start_center: Point::zero(),
            start_scale: 1.0,
            current_scale: 1.0,
            current_offset: Point::zero(),
            velocity: Point::zero(),
        }
    }

    pub fn start(&mut self, center: Point, scale: f32) {
        self.active = true;
        self.start_center = center;
        self.start_scale = scale;
        self.current_scale = scale;
    }

    pub fn update(&mut self, center: Point, scale: f32) {
        if !self.active {
            return;
        }
        
        let scale_delta = scale / self.start_scale;
        self.current_scale = (self.start_scale * scale_delta).clamp(0.1, 10.0);
        
        let offset_delta = center - self.start_center;
        self.current_offset = offset_delta * scale_delta;
    }

    pub fn end(&mut self) {
        self.active = false;
        self.velocity = Point::zero();
    }
}

impl Default for PinchZoom {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ViewportOrientation {
    Portrait,
    Landscape,
    PortraitPrimary,
    PortraitSecondary,
    LandscapePrimary,
    LandscapeSecondary,
}

#[derive(Debug, Clone, Default)]
pub struct MetaViewport {
    pub width: Option<ViewportWidth>,
    pub height: Option<ViewportHeight>,
    pub initial_scale: Option<f32>,
    pub minimum_scale: Option<f32>,
    pub maximum_scale: Option<f32>,
    pub user_scalable: Option<bool>,
    pub interactive_widget: Option<InteractiveWidget>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum InteractiveWidget {
    ResizesVisual,
    ResizesContent,
    OverlaysContent,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ViewportUnits {
    Vw,
    Vh,
    Vmin,
    Vmax,
    Svw,
    Svh,
    Lvw,
    Lvh,
    Dvw,
    Dvh,
}

impl ViewportUnits {
    pub fn resolve(&self, viewport: &Viewport) -> f32 {
        match self {
            ViewportUnits::Vw => viewport.size.width / 100.0,
            ViewportUnits::Vh => viewport.size.height / 100.0,
            ViewportUnits::Vmin => viewport.size.width.min(viewport.size.height) / 100.0,
            ViewportUnits::Vmax => viewport.size.width.max(viewport.size.height) / 100.0,
            ViewportUnits::SvW => viewport.visual_viewport.size.width / 100.0,
            ViewportUnits::SvH => viewport.visual_viewport.size.height / 100.0,
            ViewportUnits::LvW => viewport.layout_viewport.effective_width() / 100.0,
            ViewportUnits::LvH => viewport.layout_viewport.effective_height() / 100.0,
            ViewportUnits::DvW => viewport.visual_viewport.size.width / 100.0,
            ViewportUnits::DvH => viewport.visual_viewport.size.height / 100.0,
        }
    }
}