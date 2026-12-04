use super::Root;
use crate::geometry::{
    FLOATING_RADIUS, FLOATING_RESIZE_CORNER, FLOATING_RESIZE_EDGE, FloatingOcclusion, PANE_BORDER,
    TAB_BAR_HEIGHT,
};
use crate::theme::{floating_shadow, hsla};
use crate::{
    appearance::theme,
    geometry::{divider_position, gpui_bounds, model_edge, model_point, model_size},
};
use fief_model::workspace::{
    DIVIDER_THICKNESS, floating::FloatingFrame, split::Axis, split::Direction, split::Node,
    split::NodePath, tabs::PaneId, tabs::TabId,
};
use gpui::{
    AnyElement, App, Bounds, ContentMask, Context, CursorStyle, DispatchPhase, DragMoveEvent,
    InteractiveElement, IntoElement, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent,
    ParentElement, Pixels, Point, ResizeEdge, SharedString, Size, Styled, Window, canvas, div,
    prelude::FluentBuilder, px,
};
use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    rc::Rc,
};

struct DividerDrag {
    path: NodePath,
    axis: Axis,
}

struct FloatingDrag {
    start: Point<Pixels>,
    frame: FloatingFrame,
    edge: Option<ResizeEdge>,
}

#[derive(Default)]
pub(super) struct DragState {
    drag: Option<DividerDrag>,
    floating_drag: Option<FloatingDrag>,
    split_bounds: Rc<RefCell<HashMap<NodePath, Bounds<Pixels>>>>,
    floating_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    workspace_size: Rc<Cell<Size<Pixels>>>,
}

impl Root {
    pub(super) fn move_divider(&mut self, direction: Direction, cx: &mut Context<Self>) {
        if let Some(id) = self.workspace.focused()
            && self.workspace.move_divider(id, direction, |path, axis| {
                let bounds = self.dragging.split_bounds.borrow();
                let size = crate::geometry::model_size(bounds.get(path)?.size);
                Some(match axis {
                    Axis::Horizontal => size.width,
                    Axis::Vertical => size.height,
                })
            })
        {
            self.save_later();
            cx.notify();
        }
    }

    pub(super) fn clear_divider_measurements(&self) {
        self.dragging.split_bounds.borrow_mut().clear();
    }

    pub(super) fn cancel_divider_drag(&mut self) {
        self.dragging.drag = None;
    }

    pub(super) fn cancel_floating_drag(&mut self) {
        self.dragging.floating_drag = None;
    }

    pub(super) fn floating_area_size(&self) -> fief_model::geometry::Size {
        model_size(self.dragging.workspace_size.get())
    }

    pub(super) fn terminal_occlusion(&self, floating: bool) -> Option<FloatingOcclusion> {
        (!floating).then(|| FloatingOcclusion::new(self.dragging.floating_bounds.clone()))
    }

    fn start_divider_drag(&mut self, path: NodePath, axis: Axis, cx: &mut Context<Self>) {
        self.dragging.drag = Some(DividerDrag { path, axis });
        cx.stop_propagation();
        cx.notify();
    }

    pub(super) fn on_tab_drag_move(_: &DragMoveEvent<TabId>, _: &mut Window, cx: &mut App) {
        cx.stop_propagation();
    }

    pub(super) fn on_drag_move(
        &mut self,
        event: &MouseMoveEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(drag) = &self.dragging.drag else {
            return;
        };
        if event.pressed_button != Some(MouseButton::Left) {
            self.dragging.drag = None;
            cx.notify();
            return;
        }
        let Some(bounds) = self.dragging.split_bounds.borrow().get(&drag.path).copied() else {
            return;
        };
        let (position, extent) =
            divider_position(drag.axis, event.position - bounds.origin, bounds.size);
        if self.workspace.move_divider_to(&drag.path, position, extent) {
            cx.notify();
        }
    }

    fn on_drag_end(&mut self, cx: &mut Context<Self>) {
        let floating = self.dragging.floating_drag.take().is_some();
        let divider = self.dragging.drag.take().is_some();
        if floating || divider {
            self.save_later();
            cx.notify();
        }
    }

    fn on_floating_drag_move(
        &mut self,
        event: &MouseMoveEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(drag) = &self.dragging.floating_drag else {
            return;
        };
        if event.pressed_button != Some(MouseButton::Left) {
            self.on_drag_end(cx);
            return;
        }
        let frame = drag.frame.dragged(
            model_size(self.dragging.workspace_size.get()),
            model_point(event.position - drag.start),
            drag.edge.map(model_edge),
        );
        if self.workspace.update_floating_frame(frame) {
            cx.notify();
        }
        cx.stop_propagation();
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
                div()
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
                    })
                    .into_any_element()
            });
        let hidden = floating
            .filter(|floating| !floating.is_visible())
            .map(|floating| self.panes[&floating.pane().id()].terminal.clone());
        let frame = floating.map(|floating| floating.frame());
        let workspace_size = self.dragging.workspace_size.clone();
        let floating_bounds = self.dragging.floating_bounds.clone();
        let drag_move = cx.listener(Self::on_floating_drag_move);
        let drag_end = cx.listener(|root, _: &MouseUpEvent, _, cx| root.on_drag_end(cx));
        canvas(
            move |area, window, cx| {
                workspace_size.set(area.size);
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
                    window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx| {
                        if phase == DispatchPhase::Capture {
                            drag_move(event, window, cx);
                        }
                    });
                }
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
                        element: self.render_divider(axis, path.clone(), cx),
                        path,
                    });
                    pending.push((split.second(), second));
                    pending.push((split.first(), first));
                }
            }
        }
        let split_bounds = self.dragging.split_bounds.clone();
        canvas(
            move |bounds, window, cx| {
                let mut pending_bounds = vec![bounds];
                let mut painted = Vec::with_capacity(elements.len());
                for element in elements {
                    let bounds = pending_bounds.pop().expect("split element has bounds");
                    let (mut element, bounds, mask) = match element {
                        SplitElement::Pane(element) => (element, bounds, bounds),
                        SplitElement::Divider {
                            axis,
                            ratio,
                            path,
                            element,
                        } => {
                            split_bounds.borrow_mut().insert(path, bounds);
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
            .is_some_and(|drag| drag.path == *path);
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
                cx.listener(move |root, _, _, cx| {
                    root.start_divider_drag(path.clone(), axis, cx);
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
        path: NodePath,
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
