#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Point {
    pub x: f32,
    pub y: f32,
}

pub(crate) const fn point(x: f32, y: f32) -> Point {
    Point { x, y }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Size {
    pub width: f32,
    pub height: f32,
}

pub(crate) const fn size(width: f32, height: f32) -> Size {
    Size { width, height }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rect {
    pub origin: Point,
    pub size: Size,
}

impl Rect {
    pub(crate) fn new(origin: Point, size: Size) -> Self {
        Self { origin, size }
    }

    pub(crate) fn left(self) -> f32 {
        self.origin.x
    }

    pub(crate) fn top(self) -> f32 {
        self.origin.y
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResizeEdge {
    Top,
    TopRight,
    Right,
    BottomRight,
    Bottom,
    BottomLeft,
    Left,
    TopLeft,
}

pub(crate) fn pixel_min(left: f32, right: f32) -> f32 {
    if left.total_cmp(&right).is_gt() {
        right
    } else {
        left
    }
}

pub(crate) fn pixel_max(left: f32, right: f32) -> f32 {
    if left.total_cmp(&right).is_gt() {
        left
    } else {
        right
    }
}

pub(crate) fn pixel_clamp(value: f32, min: f32, max: f32) -> f32 {
    assert!(!min.total_cmp(&max).is_gt());
    if value.total_cmp(&min).is_lt() {
        min
    } else if value.total_cmp(&max).is_gt() {
        max
    } else {
        value
    }
}
