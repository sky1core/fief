use fief_model::geometry as model;
use gpui::{Bounds, Pixels, Point, ResizeEdge, Size, point, px, size};
use std::{cell::Cell, rc::Rc};

pub(crate) fn model_point(value: Point<Pixels>) -> model::Point {
    model::Point {
        x: value.x.into(),
        y: value.y.into(),
    }
}

pub(crate) fn model_size(value: Size<Pixels>) -> model::Size {
    model::Size {
        width: value.width.into(),
        height: value.height.into(),
    }
}

pub(crate) fn model_rect(value: Bounds<Pixels>) -> model::Rect {
    model::Rect {
        origin: model_point(value.origin),
        size: model_size(value.size),
    }
}

pub(crate) fn gpui_bounds(value: model::Rect) -> Bounds<Pixels> {
    Bounds::new(
        point(px(value.origin.x), px(value.origin.y)),
        size(px(value.size.width), px(value.size.height)),
    )
}

pub(crate) fn model_edge(edge: ResizeEdge) -> model::ResizeEdge {
    match edge {
        ResizeEdge::Top => model::ResizeEdge::Top,
        ResizeEdge::TopRight => model::ResizeEdge::TopRight,
        ResizeEdge::Right => model::ResizeEdge::Right,
        ResizeEdge::BottomRight => model::ResizeEdge::BottomRight,
        ResizeEdge::Bottom => model::ResizeEdge::Bottom,
        ResizeEdge::BottomLeft => model::ResizeEdge::BottomLeft,
        ResizeEdge::Left => model::ResizeEdge::Left,
        ResizeEdge::TopLeft => model::ResizeEdge::TopLeft,
    }
}

pub(crate) fn window_frame(
    display: String,
    origin: Point<Pixels>,
    extent: Size<Pixels>,
    fullscreen: bool,
) -> fief_model::workspace::WindowFrame {
    let origin = model_point(origin);
    let extent = model_size(extent);
    fief_model::workspace::WindowFrame {
        display,
        x: origin.x,
        y: origin.y,
        width: extent.width,
        height: extent.height,
        fullscreen,
    }
}

pub(crate) fn restore_window_bounds(
    frame: &fief_model::workspace::WindowFrame,
    display_size: Size<Pixels>,
) -> Option<Bounds<Pixels>> {
    let display_size = model_size(display_size);
    frame
        .fits_display(display_size.width, display_size.height)
        .then(|| {
            gpui_bounds(model::Rect {
                origin: model::Point {
                    x: frame.x,
                    y: frame.y,
                },
                size: model::Size {
                    width: frame.width,
                    height: frame.height,
                },
            })
        })
}

pub(crate) fn terminal_view_point(
    local: Point<Pixels>,
    cell_size: Size<Pixels>,
    cols: u16,
    rows: u16,
    for_link: bool,
) -> Option<fief_core::protocol::ViewPoint> {
    let local = model_point(local);
    let cell_size = model_size(cell_size);
    let x = local.x / cell_size.width;
    let y = local.y / cell_size.height;
    if for_link {
        fief_model::terminal_input::link_view_point(x, y, cols, rows)
    } else {
        fief_model::terminal_input::view_point(x, y, cols, rows)
    }
}

pub(crate) fn divider_position(
    axis: fief_model::workspace::split::Axis,
    local: Point<Pixels>,
    extent: Size<Pixels>,
) -> (f32, f32) {
    use fief_model::workspace::split::Axis;
    let local = model_point(local);
    let extent = model_size(extent);
    match axis {
        Axis::Horizontal => (local.x, extent.width),
        Axis::Vertical => (local.y, extent.height),
    }
}

pub(crate) struct FloatingOcclusion(Rc<Cell<Option<Bounds<Pixels>>>>);

impl FloatingOcclusion {
    pub(crate) fn new(bounds: Rc<Cell<Option<Bounds<Pixels>>>>) -> Self {
        Self(bounds)
    }

    pub(crate) fn covers(&self, position: Point<Pixels>) -> bool {
        self.0
            .get()
            .is_some_and(|bounds| bounds.contains(&position))
    }
}

use fief_model::workspace::PANE_BORDER_WIDTH;
pub(crate) const PANE_BORDER: Pixels = px(PANE_BORDER_WIDTH);
pub(crate) const TAB_BAR_HEIGHT: f32 = 34.0;
pub(crate) const FLOATING_RESIZE_EDGE: Pixels = px(6.);
pub(crate) const FLOATING_RESIZE_CORNER: Pixels = px(12.);
pub(crate) const FLOATING_RADIUS: Pixels = px(10.);
pub(crate) const FLOATING_INNER_RADIUS: Pixels = px(9.);
