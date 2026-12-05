use super::icons::{Icon, icon};
use crate::theme::hsla;
use crate::{
    actions::{Copy, Cut, Paste, SelectAll},
    appearance::theme,
};
use fief_core::theme::Theme;
use fief_model::text_editing::{Editing, Position};
use gpui::prelude::FluentBuilder;
use gpui::{
    Action, App, Bounds, ClipboardItem, Context, DispatchPhase, ElementInputHandler,
    EntityInputHandler, EventEmitter, FocusHandle, Focusable, InteractiveElement, IntoElement,
    KeyBinding, MouseButton, MouseDownEvent, MouseMoveEvent, ParentElement, Pixels, Point, Render,
    ShapedLine, Styled, Subscription, TextAlign, TextRun, UTF16Selection, UnderlineStyle, Window,
    canvas, div, fill, point, px, size,
};
use std::ops::Range;

#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = text_field, no_json)]
struct MoveCaret(Position, bool);

#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = text_field, no_json)]
struct DeleteText(bool);

pub(super) fn bind_keys(cx: &mut App) {
    cx.bind_keys(
        [
            ("left", "shift-left", Position::Left),
            ("right", "shift-right", Position::Right),
            ("home", "shift-home", Position::Start),
            ("end", "shift-end", Position::End),
            ("cmd-left", "shift-cmd-left", Position::Start),
            ("cmd-right", "shift-cmd-right", Position::End),
        ]
        .into_iter()
        .flat_map(|(key, shift_key, position)| {
            [
                KeyBinding::new(key, MoveCaret(position, false), Some("TextField")),
                KeyBinding::new(shift_key, MoveCaret(position, true), Some("TextField")),
            ]
        })
        .chain([
            KeyBinding::new("backspace", DeleteText(true), Some("TextField")),
            KeyBinding::new("delete", DeleteText(false), Some("TextField")),
            KeyBinding::new("cmd-x", Cut, Some("TextField")),
        ]),
    );
}

pub(super) enum TextFieldEvent {
    Changed,
    Focused,
}

pub(super) struct TextField {
    editing: Editing,
    placeholder: gpui::SharedString,
    leading_icon: Option<Icon>,
    focus: FocusHandle,
    layout: Option<FieldLayout>,
    scroll: Pixels,
    dragging: bool,
    _subscriptions: [Subscription; 2],
}

struct FieldLayout {
    line: ShapedLine,
    bounds: Bounds<Pixels>,
    origin: Point<Pixels>,
}

impl EventEmitter<TextFieldEvent> for TextField {}

impl Focusable for TextField {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl TextField {
    pub(super) fn new(
        placeholder: &'static str,
        text: &str,
        leading_icon: Option<Icon>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus = cx.focus_handle();
        let subscriptions = [
            cx.on_focus(&focus, window, |_, _, cx| {
                cx.emit(TextFieldEvent::Focused);
                cx.notify();
            }),
            cx.on_blur(&focus, window, |field, _, cx| {
                field.dragging = false;
                field.editing.unmark();
                cx.notify();
            }),
        ];
        let mut field = Self {
            editing: Editing::default(),
            placeholder: placeholder.into(),
            leading_icon,
            focus,
            layout: None,
            scroll: px(0.),
            dragging: false,
            _subscriptions: subscriptions,
        };
        field.replace_text(text, cx);
        field
    }

    pub(super) fn text(&self) -> &str {
        self.editing.text()
    }

    pub(super) fn replace_text(&mut self, text: &str, cx: &mut Context<Self>) {
        let changed = self.editing.replace_all(text);
        Self::edited(changed, cx);
    }

    pub(super) fn set_text(&mut self, text: &str, cx: &mut Context<Self>) {
        if self.editing.replace_all(text) {
            cx.notify();
        }
    }

    pub(super) fn select_all(&mut self, cx: &mut Context<Self>) {
        self.editing.select_all();
        cx.notify();
    }

    fn edited(changed: bool, cx: &mut Context<Self>) {
        if changed {
            cx.emit(TextFieldEvent::Changed);
        }
        cx.notify();
    }

    fn copy(&self, cx: &mut Context<Self>) -> bool {
        let range = self.editing.selection();
        if range.is_empty() {
            return false;
        }
        cx.write_to_clipboard(ClipboardItem::new_string(self.text()[range].to_owned()));
        true
    }

    fn mouse_index(&self, position: Point<Pixels>) -> Option<usize> {
        let layout = self.layout.as_ref()?;
        if self.text().is_empty() {
            return Some(0);
        }
        let x = position.x - layout.origin.x;
        let index = layout.line.closest_index_for_x(x);
        let previous = self.editing.previous_grapheme(index);
        let next = self.editing.next_grapheme(index);
        [previous, index, next]
            .into_iter()
            .filter(|&index| self.editing.is_grapheme_boundary(index))
            .min_by_key(|&index| (layout.line.x_for_index(index) - x).abs())
    }

    fn mouse_down(&mut self, event: &MouseDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(index) = self.mouse_index(event.position) {
            self.dragging = true;
            self.editing.place_caret(index, event.modifiers.shift);
            cx.notify();
        }
    }

    fn layout(
        &mut self,
        bounds: Bounds<Pixels>,
        window: &mut Window,
        theme: &Theme,
    ) -> FieldLayout {
        let style = window.text_style();
        let empty = self.text().is_empty();
        let display = if empty {
            self.placeholder.clone()
        } else {
            self.text().to_owned().into()
        };
        let run = TextRun {
            len: display.len(),
            font: style.font(),
            color: if empty {
                hsla(theme.text_muted)
            } else {
                hsla(theme.text)
            },
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        let runs = match self.editing.marked() {
            Some(marked) => vec![
                TextRun {
                    len: marked.start,
                    ..run.clone()
                },
                TextRun {
                    len: marked.len(),
                    underline: Some(UnderlineStyle {
                        color: Some(run.color),
                        thickness: px(1.),
                        wavy: false,
                    }),
                    ..run.clone()
                },
                TextRun {
                    len: display.len() - marked.end,
                    ..run
                },
            ],
            None => vec![run],
        };
        let font_size = style.font_size.to_pixels(window.rem_size());
        let line = window
            .text_system()
            .shape_line(display, font_size, &runs, None);
        let caret = line.x_for_index(self.editing.caret());
        let available = (bounds.size.width - px(1.)).max(px(0.));
        let width = if empty { px(0.) } else { line.width };
        self.scroll = self
            .scroll
            .clamp(px(0.), (width - available).max(px(0.)))
            .clamp((caret - available).max(px(0.)), caret);
        let origin = bounds.origin - point(self.scroll, px(0.));
        FieldLayout {
            line,
            bounds,
            origin,
        }
    }
}

impl Render for TextField {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = theme(cx);
        let layout_field = cx.entity();
        let paint_field = cx.entity();
        let focus = self.focus.clone();

        div()
            .id("text-field")
            .key_context("TextField")
            .track_focus(&self.focus)
            .cursor_text()
            .border_1()
            .border_color(hsla(theme.border_strong))
            .focus(|style| style.border_color(hsla(theme.accent)))
            .bg(hsla(theme.terminal_background))
            .rounded(px(6.))
            .px_1()
            .text_size(px(13.))
            .when_some(self.leading_icon, |field, leading_icon| {
                field.pl_7().child(
                    div()
                        .absolute()
                        .left_2()
                        .top_0()
                        .h_full()
                        .flex()
                        .items_center()
                        .child(icon(leading_icon, px(14.), theme.text_muted)),
                )
            })
            .on_action(cx.listener(|field, action: &MoveCaret, _, cx| {
                field.editing.move_caret(action.0, action.1);
                cx.notify();
            }))
            .on_action(cx.listener(|field, action: &DeleteText, _, cx| {
                Self::edited(field.editing.delete(action.0), cx);
            }))
            .on_action(cx.listener(|field, _: &SelectAll, _, cx| field.select_all(cx)))
            .on_action(cx.listener(|field, _: &Copy, _, cx| {
                field.copy(cx);
            }))
            .on_action(cx.listener(|field, _: &Cut, _, cx| {
                if field.copy(cx) {
                    Self::edited(field.editing.delete(false), cx);
                }
            }))
            .on_action(cx.listener(|field, _: &Paste, _, cx| {
                if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
                    Self::edited(field.editing.paste(&text), cx);
                }
            }))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::mouse_down))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|field, _, _, _| field.dragging = false),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|field, _, _, _| field.dragging = false),
            )
            .child(
                div().overflow_hidden().child(
                    canvas(
                        move |bounds, window, cx| {
                            layout_field.update(cx, |field, _| field.layout(bounds, window, theme))
                        },
                        move |bounds, layout, window, cx| {
                            window.handle_input(
                                &focus,
                                ElementInputHandler::new(bounds, paint_field.clone()),
                                cx,
                            );
                            let drag_field = paint_field.clone();
                            window.on_mouse_event(move |event: &MouseMoveEvent, phase, _, cx| {
                                if phase == DispatchPhase::Bubble
                                    && event.pressed_button == Some(MouseButton::Left)
                                    && drag_field.read(cx).dragging
                                {
                                    drag_field.update(cx, |field, cx| {
                                        if let Some(index) = field.mouse_index(event.position) {
                                            field.editing.place_caret(index, true);
                                            cx.notify();
                                        }
                                    });
                                }
                            });

                            let editing = &paint_field.read(cx).editing;
                            let range = editing.selection();
                            let caret = editing.caret();
                            let x_at = |index| layout.origin.x + layout.line.x_for_index(index);
                            let height = bounds.size.height;
                            if !range.is_empty() {
                                let start = x_at(range.start);
                                let end = x_at(range.end);
                                window.paint_quad(fill(
                                    Bounds::new(
                                        point(start.min(end), bounds.top()),
                                        size((end - start).abs(), height),
                                    ),
                                    hsla(theme.selection),
                                ));
                            }
                            let _ = layout.line.paint(
                                layout.origin,
                                height,
                                TextAlign::Left,
                                None,
                                window,
                                cx,
                            );
                            if focus.is_focused(window) {
                                window.paint_quad(fill(
                                    Bounds::new(
                                        point(x_at(caret), bounds.top()),
                                        size(px(1.), height),
                                    ),
                                    hsla(theme.text),
                                ));
                            }
                            paint_field.update(cx, |field, _| field.layout = Some(layout));
                        },
                    )
                    .w_full()
                    .h(px(20.)),
                ),
            )
    }
}

impl EntityInputHandler for TextField {
    fn text_for_range(
        &mut self,
        range: Range<usize>,
        adjusted: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        let range = self.editing.byte_range(range);
        *adjusted = Some(self.editing.to_utf16(range.clone()));
        Some(self.text()[range].to_owned())
    }

    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: self.editing.to_utf16(self.editing.selection()),
            reversed: self.editing.reversed(),
        })
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        self.editing
            .marked()
            .cloned()
            .map(|range| self.editing.to_utf16(range))
    }

    fn unmark_text(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.editing.unmark();
        cx.notify();
    }

    fn replace_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        Self::edited(self.editing.replace_input(range, text), cx);
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        selected: Option<Range<usize>>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        Self::edited(self.editing.mark_input(range, text, selected), cx);
    }

    fn bounds_for_range(
        &mut self,
        _: Range<usize>,
        _: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let layout = self.layout.as_ref()?;
        let x = layout.origin.x + layout.line.x_for_index(self.editing.caret());
        Some(Bounds::new(
            point(
                x.clamp(layout.bounds.left(), layout.bounds.right()),
                layout.bounds.top(),
            ),
            size(px(1.), layout.bounds.size.height),
        ))
    }

    fn character_index_for_point(
        &mut self,
        position: Point<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        let layout = self.layout.as_ref()?;
        if !layout.bounds.contains(&position) {
            return None;
        }
        self.mouse_index(position)
            .map(|index| self.editing.utf16_offset(index))
    }
}
