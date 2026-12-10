use crate::{appearance::theme, theme::hsla};
use fief_model::scrollbar::Scrollbar;
use gpui::{
    App, Bounds, DispatchPhase, Hitbox, HitboxBehavior, InteractiveElement, IntoElement,
    MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, ParentElement, Pixels, ScrollHandle,
    Styled, Window, canvas, div, fill, point, px, size,
};
use std::{cell::Cell, rc::Rc};

pub(crate) const SCROLLBAR_WIDTH: Pixels = px(12.);
const THUMB_WIDTH: Pixels = px(6.);
const THUMB_INSET: Pixels = px(3.);
const MIN_THUMB_LENGTH: f32 = 24.;

/// The scrolled area a scrollbar follows, and where its thumb was grabbed while it is dragged.
pub(crate) struct ScrollbarState {
    handle: ScrollHandle,
    grab: Rc<Cell<Option<f32>>>,
}

impl ScrollbarState {
    pub(crate) fn new(handle: ScrollHandle) -> Self {
        Self {
            handle,
            grab: Rc::default(),
        }
    }

    pub(crate) fn handle(&self) -> &ScrollHandle {
        &self.handle
    }
}

/// A vertical scrollbar on the right edge of its parent. Place it after the scrolled element,
/// in a `relative` parent of the same height.
pub(crate) fn vertical_scrollbar(
    state: &ScrollbarState,
    selector: &'static str,
) -> impl IntoElement {
    let handle = state.handle.clone();
    let grab = state.grab.clone();
    div()
        .debug_selector(move || selector.to_owned())
        .absolute()
        .top_0()
        .right_0()
        .bottom_0()
        .w(SCROLLBAR_WIDTH)
        .child(
            canvas(
                {
                    let handle = handle.clone();
                    move |bounds, window, _| {
                        let area = handle.bounds();
                        let bar = Scrollbar::new(
                            f32::from(area.size.height),
                            f32::from(handle.max_offset().y),
                            MIN_THUMB_LENGTH,
                        )?;
                        let track = Bounds::new(
                            point(bounds.left(), area.top()),
                            size(bounds.size.width, area.size.height),
                        );
                        let hitbox =
                            window.insert_hitbox(track, HitboxBehavior::BlockMouseExceptScroll);
                        Some((bar, track, hitbox))
                    }
                },
                move |_, prepaint, window, cx| {
                    if let Some((bar, track, hitbox)) = prepaint {
                        paint(bar, track, hitbox, handle, grab, window, cx);
                    }
                },
            )
            .size_full(),
        )
}

fn paint(
    bar: Scrollbar,
    track: Bounds<Pixels>,
    hitbox: Hitbox,
    handle: ScrollHandle,
    grab: Rc<Cell<Option<f32>>>,
    window: &mut Window,
    cx: &mut App,
) {
    let thumb = bar.thumb(offset(&handle));
    window.paint_quad(
        fill(
            Bounds::new(
                point(
                    track.right() - THUMB_INSET - THUMB_WIDTH,
                    track.top() + px(thumb.top),
                ),
                size(THUMB_WIDTH, px(thumb.length)),
            ),
            hsla(theme(cx).text_muted).opacity(0.5),
        )
        .corner_radii(THUMB_WIDTH / 2.),
    );
    let view = window.current_view();
    let along_track = move |position: Pixels| f32::from(position - track.top());
    window.on_mouse_event({
        let handle = handle.clone();
        let grab = grab.clone();
        move |event: &MouseDownEvent, phase, window, cx| {
            if phase != DispatchPhase::Bubble
                || event.button != MouseButton::Left
                || !hitbox.is_hovered(window)
            {
                return;
            }
            cx.stop_propagation();
            let position = along_track(event.position.y);
            let current = offset(&handle);
            let thumb = bar.thumb(current);
            if (thumb.top..thumb.top + thumb.length).contains(&position) {
                grab.set(Some(position - thumb.top));
            } else if set_offset(&handle, bar.offset_after_track_press(current, position)) {
                cx.notify(view);
            }
        }
    });
    window.on_mouse_event({
        let grab = grab.clone();
        move |event: &MouseMoveEvent, phase, _, cx| {
            let Some(grabbed) = grab.get() else {
                return;
            };
            if phase != DispatchPhase::Bubble {
                return;
            }
            if event.pressed_button != Some(MouseButton::Left) {
                grab.set(None);
                return;
            }
            cx.stop_propagation();
            if set_offset(
                &handle,
                bar.offset_for_thumb_top(along_track(event.position.y) - grabbed),
            ) {
                cx.notify(view);
            }
        }
    });
    window.on_mouse_event(move |event: &MouseUpEvent, phase, _, _| {
        if phase == DispatchPhase::Bubble && event.button == MouseButton::Left {
            grab.set(None);
        }
    });
}

fn offset(handle: &ScrollHandle) -> f32 {
    -f32::from(handle.offset().y)
}

/// Returns whether the offset changed.
fn set_offset(handle: &ScrollHandle, offset: f32) -> bool {
    let current = handle.offset();
    let next = point(current.x, px(-offset));
    handle.set_offset(next);
    next != current
}
