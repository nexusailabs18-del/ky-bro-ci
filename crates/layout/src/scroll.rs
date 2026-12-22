use crate::geom::{Rect, Point, Size};
use smallvec::SmallVec;

#[derive(Debug, Clone)]
pub struct ScrollContainer {
    pub id: ScrollContainerId,
    pub content_size: Size,
    pub viewport_size: Size,
    pub scroll_position: Point,
    pub scroll_state: ScrollState,
    pub horizontal_scrollbar: Option<Scrollbar>,
    pub vertical_scrollbar: Option<Scrollbar>,
    pub scroll_behavior: ScrollBehavior,
    pub overscroll_behavior: OverscrollBehavior,
    pub snap_points: Vec<SnapPoint>,
    pub snap_type: ScrollSnapType,
}

impl ScrollContainer {
    pub fn new(id: ScrollContainerId, viewport_size: Size) -> Self {
        Self {
            id,
            content_size: Size::zero(),
            viewport_size,
            scroll_position: Point::zero(),
            scroll_state: ScrollState::Idle,
            horizontal_scrollbar: None,
            vertical_scrollbar: None,
            scroll_behavior: ScrollBehavior::Auto,
            overscroll_behavior: OverscrollBehavior::Auto,
            snap_points: Vec::new(),
            snap_type: ScrollSnapType::None,
        }
    }

    pub fn set_content_size(&mut self, size: Size) {
        self.content_size = size;
        self.update_scrollbars();
    }

    pub fn set_viewport_size(&mut self, size: Size) {
        self.viewport_size = size;
        self.update_scrollbars();
    }

    pub fn scroll_to(&mut self, position: Point, behavior: ScrollBehavior) {
        let clamped = self.clamp_position(position);
        if clamped != self.scroll_position {
            self.scroll_position = clamped;
            self.scroll_state = ScrollState::Scrolling { behavior };
            self.update_scrollbars();
        }
    }

    pub fn scroll_by(&mut self, delta: Point, behavior: ScrollBehavior) {
        self.scroll_to(self.scroll_position + delta, behavior);
    }

    pub fn scroll_into_view(&mut self, rect: Rect, behavior: ScrollBehavior) {
        let mut target = self.scroll_position;
        
        if rect.x < self.scroll_position.x {
            target.x = rect.x;
        } else if rect.x + rect.width > self.scroll_position.x + self.viewport_size.width {
            target.x = rect.x + rect.width - self.viewport_size.width;
        }
        
        if rect.y < self.scroll_position.y {
            target.y = rect.y;
        } else if rect.y + rect.height > self.scroll_position.y + self.viewport_size.height {
            target.y = rect.y + rect.height - self.viewport_size.height;
        }
        
        self.scroll_to(target, behavior);
    }

    fn clamp_position(&self, position: Point) -> Point {
        let max_x = (self.content_size.width - self.viewport_size.width).max(0.0);
        let max_y = (self.content_size.height - self.viewport_size.height).max(0.0);
        
        Point::new(
            position.x.clamp(0.0, max_x),
            position.y.clamp(0.0, max_y),
        )
    }

    fn update_scrollbars(&mut self) {
        let show_horizontal = self.content_size.width > self.viewport_size.width;
        let show_vertical = self.content_size.height > self.viewport_size.height;
        
        if show_horizontal {
            let thumb_width = (self.viewport_size.width / self.content_size.width * self.viewport_size.width).max(20.0);
            let thumb_x = (self.scroll_position.x / self.content_size.width * self.viewport_size.width).min(self.viewport_size.width - thumb_width);
            self.horizontal_scrollbar = Some(Scrollbar {
                orientation: ScrollbarOrientation::Horizontal,
                track_rect: Rect::new(Point::zero(), Size::new(self.viewport_size.width, 15.0)),
                thumb_rect: Rect::new(Point::new(thumb_x, 0.0), Size::new(thumb_width, 15.0)),
                visible: true,
            });
        } else {
            self.horizontal_scrollbar = None;
        }
        
        if show_vertical {
            let thumb_height = (self.viewport_size.height / self.content_size.height * self.viewport_size.height).max(20.0);
            let thumb_y = (self.scroll_position.y / self.content_size.height * self.viewport_size.height).min(self.viewport_size.height - thumb_height);
            self.vertical_scrollbar = Some(Scrollbar {
                orientation: ScrollbarOrientation::Vertical,
                track_rect: Rect::new(Point::new(self.viewport_size.width - 15.0, 0.0), Size::new(15.0, self.viewport_size.height)),
                thumb_rect: Rect::new(Point::new(self.viewport_size.width - 15.0, thumb_y), Size::new(15.0, thumb_height)),
                visible: true,
            });
        } else {
            self.vertical_scrollbar = None;
        }
    }

    pub fn handle_wheel(&mut self, delta: Point, modifiers: ScrollModifiers) -> bool {
        let mut scroll_delta = delta;
        
        if modifiers.shift && !modifiers.ctrl {
            scroll_delta = Point::new(delta.y, delta.x);
        }
        
        if modifiers.ctrl {
            return false;
        }
        
        self.scroll_by(scroll_delta, ScrollBehavior::Auto);
        true
    }

    pub fn handle_keyboard(&mut self, key: ScrollKey, _modifiers: ScrollModifiers) -> bool {
        let page_step = self.viewport_size.height * 0.9;
        let line_step = 40.0;
        
        let delta = match key {
            ScrollKey::Up => Point::new(0.0, -line_step),
            ScrollKey::Down => Point::new(0.0, line_step),
            ScrollKey::Left => Point::new(-line_step, 0.0),
            ScrollKey::Right => Point::new(line_step, 0.0),
            ScrollKey::PageUp => Point::new(0.0, -page_step),
            ScrollKey::PageDown => Point::new(0.0, page_step),
            ScrollKey::Home => Point::new(0.0, -self.content_size.height),
            ScrollKey::End => Point::new(0.0, self.content_size.height),
        };
        
        self.scroll_by(delta, ScrollBehavior::Auto);
        true
    }

    pub fn update_animation(&mut self, _dt: f32) {
        if let ScrollState::Scrolling { behavior } = &self.scroll_state {
            if matches!(behavior, ScrollBehavior::Smooth) {
                self.scroll_state = ScrollState::Idle;
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ScrollContainerId(pub u64);

#[derive(Debug, Clone, PartialEq)]
pub enum ScrollState {
    Idle,
    Scrolling { behavior: ScrollBehavior },
    Dragging { start_position: Point, start_scroll: Point },
    Momentum { velocity: Point },
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ScrollBehavior {
    Auto,
    Smooth,
    Instant,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum OverscrollBehavior {
    Auto,
    Contain,
    None,
}

#[derive(Debug, Clone)]
pub struct Scrollbar {
    pub orientation: ScrollbarOrientation,
    pub track_rect: Rect,
    pub thumb_rect: Rect,
    pub visible: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ScrollbarOrientation {
    Horizontal,
    Vertical,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScrollModifiers {
    pub shift: bool,
    pub ctrl: bool,
    pub alt: bool,
    pub meta: bool,
}

impl Default for ScrollModifiers {
    fn default() -> Self {
        Self { shift: false, ctrl: false, alt: false, meta: false }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ScrollKey {
    Up,
    Down,
    Left,
    Right,
    PageUp,
    PageDown,
    Home,
    End,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SnapPoint {
    pub position: Point,
    pub element_id: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ScrollSnapType {
    None,
    X,
    Y,
    Both,
    Mandatory,
    Proximity,
}

#[derive(Debug, Clone)]
pub struct ScrollAnimation {
    pub start_position: Point,
    pub target_position: Point,
    pub start_time: f64,
    pub duration: f32,
    pub easing: EasingFunction,
}

impl ScrollAnimation {
    pub fn new(start: Point, target: Point, duration: f32, easing: EasingFunction) -> Self {
        Self {
            start_position: start,
            target_position: target,
            start_time: 0.0,
            duration,
            easing,
        }
    }

    pub fn progress(&self, current_time: f64) -> f32 {
        let elapsed = current_time - self.start_time;
        (elapsed / self.duration as f64).min(1.0) as f32
    }

    pub fn current_position(&self, current_time: f64) -> Point {
        let t = self.easing.apply(self.progress(current_time));
        Point::new(
            self.start_position.x + (self.target_position.x - self.start_position.x) * t,
            self.start_position.y + (self.target_position.y - self.start_position.y) * t,
        )
    }

    pub fn is_finished(&self, current_time: f64) -> bool {
        self.progress(current_time) >= 1.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum EasingFunction {
    Linear,
    EaseIn,
    EaseOut,
    EaseInOut,
    CubicBezier(f32, f32, f32, f32),
}

impl EasingFunction {
    pub fn apply(&self, t: f32) -> f32 {
        match self {
            EasingFunction::Linear => t,
            EasingFunction::EaseIn => t * t,
            EasingFunction::EaseOut => 1.0 - (1.0 - t) * (1.0 - t),
            EasingFunction::EaseInOut => {
                if t < 0.5 {
                    2.0 * t * t
                } else {
                    1.0 - 2.0 * (1.0 - t) * (1.0 - t)
                }
            }
            EasingFunction::CubicBezier(x1, y1, x2, y2) => {
                cubic_bezier(t, *x1, *y1, *x2, *y2)
            }
        }
    }
}

fn cubic_bezier(t: f32, x1: f32, y1: f32, x2: f32, y2: f32) -> f32 {
    let u = 1.0 - t;
    let tt = t * t;
    let uu = u * u;
    let _uuu = uu * u;
    let ttt = tt * t;
    
    let x = 3.0 * uu * t * x1 + 3.0 * u * tt * x2 + ttt;
    let y = 3.0 * uu * t * y1 + 3.0 * u * tt * y2 + ttt;
    
    if (x - t).abs() < 0.001 {
        y
    } else {
        t
    }
}