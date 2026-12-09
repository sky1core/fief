use super::Root;
use crate::geometry::{
    FLOATING_RADIUS, FLOATING_RESIZE_CORNER, FLOATING_RESIZE_EDGE, FloatingOcclusion, PANE_BORDER,
    TAB_BAR_HEIGHT,
};
use crate::{
    appearance::theme,
    geometry::{divider_position, gpui_bounds, model_edge, model_point, model_size},
};
use crate::{
    theme::{floating_shadow, hsla},
    working_spinner::{Layer, SpinnerOccluder},
};
use fief_model::workspace::{
    DIVIDER_THICKNESS,
    floating::FloatingFrame,
    split::{Axis, Direction, DividerDrag, Node, NodePath, SidebarResize},
    tabs::{PaneId, TabId},
};
use gpui::{
    AnyElement, App, Bounds, ContentMask, Context, CursorStyle, DispatchPhase, DragMoveEvent,
    InteractiveElement, IntoElement, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent,
    ParentElement, Pixels, Point, ResizeEdge, SharedString, Size, Styled, Window, canvas, div,
    prelude::FluentBuilder, px,
};
use std::{cell::Cell, rc::Rc};

struct FloatingDrag {
    start: Point<Pixels>,
    frame: FloatingFrame,
    edge: Option<ResizeEdge>,
}

struct SidebarDrag {
    start_x: Pixels,
    resize: SidebarResize,
}

#[derive(Default)]
pub(super) struct DragState {
    drag: Option<DividerDrag>,
    floating_drag: Option<FloatingDrag>,
    sidebar_drag: Option<SidebarDrag>,
    split_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    floating_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    body_size: Rc<Cell<Size<Pixels>>>,
}

impl Root {
    pub(super) fn move_divider(&mut self, direction: Direction, cx: &mut Context<Self>) {
        let ended_drag =
            self.dragging.drag.take().is_some() | self.dragging.sidebar_drag.take().is_some();
        let moved = self.workspace.focused().is_some_and(|id| {
            self.workspace.move_divider(id, direction, |_, axis| {
                let size = model_size(self.dragging.split_bounds.get()?.size);
                Some(match axis {
                    Axis::Horizontal => size.width,
                    Axis::Vertical => size.height,
                })
            })
        });
        if ended_drag || moved {
            self.save_later(cx);
            cx.notify();
        }
    }

    pub(super) fn clear_divider_measurements(&self) {
        self.dragging.split_bounds.set(None);
    }

    pub(super) fn cancel_divider_drag(&mut self) {
        self.dragging.drag = None;
    }

    pub(super) fn cancel_floating_drag(&mut self) {
        self.dragging.floating_drag = None;
    }

    pub(super) fn floating_area_size(&self) -> fief_model::geometry::Size {
        model_size(self.dragging.body_size.get())
    }

    pub(super) fn terminal_occlusion(&self, floating: bool) -> Option<FloatingOcclusion> {
        (!floating).then(|| FloatingOcclusion::new(self.dragging.floating_bounds.clone()))
    }

    fn start_divider_drag(
        &mut self,
        path: NodePath,
        axis: Axis,
        pointer: Point<Pixels>,
        cx: &mut Context<Self>,
    ) {
        let Some(bounds) = self.dragging.split_bounds.get() else {
            return;
        };
        let (position, extent) = divider_position(axis, pointer - bounds.origin, bounds.size);
        self.dragging.drag = self.workspace.begin_divider_drag(path, position, extent);
        if self.dragging.drag.is_some() {
            cx.stop_propagation();
            cx.notify();
        }
    }

    pub(super) fn on_tab_drag_move(_: &DragMoveEvent<TabId>, _: &mut Window, cx: &mut App) {
        cx.stop_propagation();
    }

    fn on_drag_move(
        &mut self,
        event: &MouseMoveEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.dragging.sidebar_drag.is_some() {
            let visible = self.should_render_sidebar();
            let drag = self
                .dragging
                .sidebar_drag
                .as_mut()
                .expect("sidebar drag exists");
            if visible && event.pressed_button == Some(MouseButton::Left) {
                let delta = event.position.x - drag.start_x;
                match self.workspace.resize_sidebar(
                    &mut drag.resize,
                    delta.into(),
                    window.viewport_size().width.into(),
                ) {
                    Some(true) => cx.notify(),
                    Some(false) => {}
                    None => self.on_drag_end(cx),
                }
                cx.stop_propagation();
            } else {
                self.on_drag_end(cx);
            }
            return;
        }
        if let Some(drag) = &self.dragging.floating_drag {
            if event.pressed_button != Some(MouseButton::Left) {
                self.on_drag_end(cx);
                return;
            }
            let frame = drag.frame.dragged(
                self.floating_area_size(),
                model_point(event.position - drag.start),
                drag.edge.map(model_edge),
            );
            if self.workspace.update_floating_frame(frame) {
                cx.notify();
            }
            cx.stop_propagation();
            return;
        }
        let Some(drag) = &mut self.dragging.drag else {
            return;
        };
        if event.pressed_button != Some(MouseButton::Left) {
            self.on_drag_end(cx);
            return;
        }
        let Some(bounds) = self.dragging.split_bounds.get() else {
            self.on_drag_end(cx);
            return;
        };
        let (position, extent) =
            divider_position(drag.axis(), event.position - bounds.origin, bounds.size);
        match self.workspace.drag_divider_to(drag, position, extent) {
            Some(true) => cx.notify(),
            Some(false) => {}
            None => self.on_drag_end(cx),
        }
    }

    fn on_drag_end(&mut self, cx: &mut Context<Self>) {
        let floating = self.dragging.floating_drag.take().is_some();
        let divider = self.dragging.drag.take().is_some();
        let sidebar = self.dragging.sidebar_drag.take().is_some();
        if floating || divider || sidebar {
            self.save_later(cx);
        }
        if divider || sidebar {
            cx.notify();
        }
    }

    pub(super) fn render_sidebar_resize_edge(&self, cx: &Context<Self>) -> impl IntoElement {
        let id = "sidebar-resize-edge";
        let dragging = self.dragging.sidebar_drag.is_some();
        div()
            .id(id)
            .debug_selector(|| id.into())
            .group(id)
            .absolute()
            .right_0()
            .top_0()
            .bottom_0()
            .w(px(DIVIDER_THICKNESS))
            .flex()
            .justify_end()
            .cursor_col_resize()
            .child(
                div()
                    .h_full()
                    .w(px(2.))
                    .bg(hsla(theme(cx).accent))
                    .when(!dragging, |line| {
                        line.opacity(0.).group_hover(id, |style| style.opacity(1.))
                    }),
            )
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|root, event: &MouseDownEvent, _, cx| {
                    root.dragging.sidebar_drag = Some(SidebarDrag {
                        start_x: event.position.x,
                        resize: root.workspace.begin_sidebar_resize(),
                    });
                    cx.stop_propagation();
                    cx.notify();
                }),
            )
    }

    pub(crate) fn start_floating_drag(
        &mut self,
        id: PaneId,
        start: Point<Pixels>,
        edge: Option<ResizeEdge>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.focus_pane(id, window, cx);
        let floating = self.workspace.floating().expect("floating pane exists");
        if !floating.is_maximized() {
            self.dragging.floating_drag = Some(FloatingDrag {
                start,
                frame: floating.frame(),
                edge,
            });
        }
        cx.stop_propagation();
    }

    fn render_floating_resize_zone(id: PaneId, edge: ResizeEdge, cx: &Context<Self>) -> gpui::Div {
        use ResizeEdge::*;
        let hitbox = div().absolute();
        let corner = FLOATING_RESIZE_CORNER;
        let edge_width = FLOATING_RESIZE_EDGE;
        let bind_resize = |hitbox: gpui::Div| {
            hitbox.on_mouse_down(
                MouseButton::Left,
                cx.listener(move |root, event: &MouseDownEvent, window, cx| {
                    root.start_floating_drag(id, event.position, Some(edge), window, cx);
                }),
            )
        };
        let hitbox = match edge {
            Top => hitbox
                .top_0()
                .left(corner)
                .right(corner)
                .h(edge_width)
                .cursor_row_resize(),
            Right => hitbox
                .right_0()
                .top(corner)
                .bottom(corner)
                .w(edge_width)
                .cursor_col_resize(),
            Bottom => hitbox
                .bottom_0()
                .left(corner)
                .right(corner)
                .h(edge_width)
                .cursor_row_resize(),
            Left => hitbox
                .left_0()
                .top(corner)
                .bottom(corner)
                .w(edge_width)
                .cursor_col_resize(),
            TopLeft | TopRight => {
                let on_side = |zone: gpui::Div| match edge {
                    TopLeft => zone.left_0(),
                    _ => zone.right_0(),
                };
                let cursor = match edge {
                    TopLeft => CursorStyle::ResizeUpLeftDownRight,
                    _ => CursorStyle::ResizeUpRightDownLeft,
                };
                return on_side(hitbox.top_0().size(corner))
                    .child(bind_resize(
                        div()
                            .absolute()
                            .top_0()
                            .w_full()
                            .h(edge_width)
                            .cursor(cursor),
                    ))
                    .child(bind_resize(on_side(
                        div()
                            .absolute()
                            .top(edge_width)
                            .bottom_0()
                            .w(edge_width)
                            .cursor(cursor),
                    )));
            }
            BottomLeft => hitbox
                .bottom_0()
                .left_0()
                .size(corner)
                .cursor(CursorStyle::ResizeUpRightDownLeft),
            BottomRight => hitbox
                .bottom_0()
                .right_0()
                .size(corner)
                .cursor(CursorStyle::ResizeUpLeftDownRight),
        };
        bind_resize(hitbox)
    }

    pub(super) fn render_floating_layer(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = theme(cx);
        use ResizeEdge::*;

        let floating = self.workspace.floating();
        let maximized = floating.is_some_and(|floating| floating.is_maximized());
        let visible = floating
            .filter(|floating| floating.is_visible())
            .map(|floating| {
                let id = floating.pane().id();
                let frame = div()
                    .relative()
                    .size_full()
                    .occlude()
                    .on_drop(Self::floating_pane_drop_listener(id, cx))
                    .debug_selector(|| "floating-pane".into())
                    .rounded(FLOATING_RADIUS)
                    .child(self.render_pane(floating.pane(), cx))
                    .when(!maximized, |frame| {
                        frame.shadow(floating_shadow(theme)).children(
                            [
                                Top,
                                Right,
                                Bottom,
                                Left,
                                TopLeft,
                                TopRight,
                                BottomLeft,
                                BottomRight,
                            ]
                            .map(|edge| Self::render_floating_resize_zone(id, edge, cx)),
                        )
                    });
                SpinnerOccluder::new(frame, Layer::Floating, None).into_any_element()
            });
        let hidden = floating
            .filter(|floating| !floating.is_visible())
            .map(|floating| self.panes[&floating.pane().id()].terminal.clone());
        let frame = floating.map(|floating| floating.frame());
        let body_size = self.dragging.body_size.clone();
        let floating_bounds = self.dragging.floating_bounds.clone();
        let drag_move = cx.listener(Self::on_drag_move);
        let drag_end = cx.listener(|root, _: &MouseUpEvent, _, cx| root.on_drag_end(cx));
        canvas(
            move |area, window, cx| {
                body_size.set(area.size);
                let Some(frame) = frame else {
                    floating_bounds.set(None);
                    return None;
                };
                let normal = gpui_bounds(frame.bounds(model_size(area.size))) + area.origin;
                let bounds = Bounds::from_corners(
                    window.pixel_snap_point(normal.origin),
                    window.pixel_snap_point(normal.bottom_right()),
                );
                if let Some(terminal) = hidden {
                    floating_bounds.set(None);
                    let terminal_size = Size {
                        width: (bounds.size.width - PANE_BORDER * 2).max(px(0.0)),
                        height: (bounds.size.height - PANE_BORDER * 2 - px(TAB_BAR_HEIGHT))
                            .max(px(0.0)),
                    };
                    terminal.update(cx, |terminal, cx| {
                        terminal.measure_hidden_grid(terminal_size, window, cx)
                    });
                    return None;
                }
                let bounds = if maximized { area } else { bounds };
                floating_bounds.set(Some(bounds));
                visible.map(|mut pane| {
                    pane.prepaint_as_root(bounds.origin, bounds.size.into(), window, cx);
                    pane
                })
            },
            move |_, pane, window, cx| {
                if let Some(mut pane) = pane {
                    pane.paint(window, cx);
                }
                window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx| {
                    if phase == DispatchPhase::Capture {
                        drag_move(event, window, cx);
                    }
                });
                window.on_mouse_event(move |event: &MouseUpEvent, phase, window, cx| {
                    if phase == DispatchPhase::Capture && event.button == MouseButton::Left {
                        drag_end(event, window, cx);
                    }
                });
            },
        )
        .absolute()
        .top_0()
        .left_0()
        .size_full()
    }

    pub(super) fn render_node(&self, node: &Node, cx: &mut Context<Self>) -> AnyElement {
        if let Node::Pane(pane) = node {
            return self.render_pane(pane, cx);
        };

        let mut pending = vec![(node, NodePath::new())];
        let mut elements = Vec::new();
        while let Some((node, path)) = pending.pop() {
            match node {
                Node::Pane(pane) => elements.push(SplitElement::Pane(
                    div()
                        .size_full()
                        .child(self.render_pane(pane, cx))
                        .into_any_element(),
                )),
                Node::Split(split) => {
                    let mut first = path.clone();
                    first.push(false);
                    let mut second = path.clone();
                    second.push(true);
                    let axis = split.axis();
                    elements.push(SplitElement::Divider {
                        axis,
                        ratio: split.ratio(),
                        element: self.render_divider(axis, path, cx),
                    });
                    pending.push((split.second(), second));
                    pending.push((split.first(), first));
                }
            }
        }
        let split_bounds = self.dragging.split_bounds.clone();
        canvas(
            move |bounds, window, cx| {
                split_bounds.set(Some(bounds));
                let mut pending_bounds = vec![bounds];
                let mut painted = Vec::with_capacity(elements.len());
                for element in elements {
                    let bounds = pending_bounds.pop().expect("split element has bounds");
                    let (mut element, bounds, mask) = match element {
                        SplitElement::Pane(element) => (element, bounds, bounds),
                        SplitElement::Divider {
                            axis,
                            ratio,
                            element,
                        } => {
                            let (first, divider, second) =
                                split_bounds_by_ratio(bounds, axis, ratio);
                            pending_bounds.push(second);
                            pending_bounds.push(first);
                            (element, divider, divider.intersect(&bounds))
                        }
                    };
                    window.with_content_mask(Some(ContentMask { bounds: mask }), |window| {
                        element.prepaint_as_root(bounds.origin, bounds.size.into(), window, cx);
                    });
                    painted.push((element, mask));
                }
                painted
            },
            |_, painted, window, cx| {
                for (mut element, bounds) in painted {
                    window.with_content_mask(Some(ContentMask { bounds }), |window| {
                        element.paint(window, cx);
                    });
                }
            },
        )
        .size_full()
        .into_any_element()
    }

    fn render_divider(&self, axis: Axis, path: NodePath, cx: &mut Context<Self>) -> AnyElement {
        let theme = theme(cx);
        let group = SharedString::from(format!("divider-{path:?}"));
        let dragging = self
            .dragging
            .drag
            .as_ref()
            .is_some_and(|drag| drag.path() == path);
        let divider_line = |thickness| {
            let line = div().flex_shrink_0();
            match axis {
                Axis::Horizontal => line.h_full().w(px(thickness)),
                Axis::Vertical => line.w_full().h(px(thickness)),
            }
        };
        div()
            .id(group.clone())
            .group(group.clone())
            .relative()
            .flex()
            .items_center()
            .justify_center()
            .flex_shrink_0()
            .map(|divider| match axis {
                Axis::Horizontal => divider
                    .w(px(DIVIDER_THICKNESS))
                    .h_full()
                    .cursor_col_resize(),
                Axis::Vertical => divider
                    .h(px(DIVIDER_THICKNESS))
                    .w_full()
                    .cursor_row_resize(),
            })
            .child(divider_line(1.).bg(hsla(theme.border)))
            .child(
                div()
                    .absolute()
                    .inset_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        divider_line(2.)
                            .bg(hsla(theme.accent))
                            .when(!dragging, |line| {
                                line.opacity(0.)
                                    .group_hover(group, |style| style.opacity(1.))
                            }),
                    ),
            )
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |root, event: &MouseDownEvent, _, cx| {
                    root.start_divider_drag(path.clone(), axis, event.position, cx);
                }),
            )
            .into_any_element()
    }
}

enum SplitElement {
    Pane(AnyElement),
    Divider {
        axis: Axis,
        ratio: f32,
        element: AnyElement,
    },
}

fn split_bounds_by_ratio(
    bounds: Bounds<Pixels>,
    axis: Axis,
    ratio: f32,
) -> (Bounds<Pixels>, Bounds<Pixels>, Bounds<Pixels>) {
    let thickness = px(DIVIDER_THICKNESS);
    let mut first = bounds;
    let mut divider = bounds;
    let mut second = bounds;
    match axis {
        Axis::Horizontal => {
            first.size.width *= ratio;
            divider.origin.x += first.size.width;
            divider.size.width = thickness;
            second.origin.x = divider.origin.x + thickness;
            second.size.width = (bounds.size.width - first.size.width - thickness).max(px(0.));
        }
        Axis::Vertical => {
            first.size.height *= ratio;
            divider.origin.y += first.size.height;
            divider.size.height = thickness;
            second.origin.y = divider.origin.y + thickness;
            second.size.height = (bounds.size.height - first.size.height - thickness).max(px(0.));
        }
    }
    (first, divider, second)
}
