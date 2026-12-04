const TRAFFIC_LIGHT_INSET: Pixels = px(84.);
use crate::theme::hsla;
use crate::{appearance::theme, widgets::home_dir};
use fief_model::labels::{git_head_label, tab_folder_label};
use gpui::{
    Context, DispatchPhase, FontWeight, InteractiveElement, MouseButton, MouseMoveEvent,
    MouseUpEvent, ParentElement, Pixels, StatefulInteractiveElement, Styled, Window,
    WindowControlArea, canvas, div, prelude::FluentBuilder, px,
};

use super::Root;

#[derive(Default)]
pub(super) struct TitleBar {
    title_bar_pressed: bool,
}

impl Root {
    pub(super) fn render_title_bar(
        &self,
        window: &Window,
        cx: &Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let theme = theme(cx);
        let (folder, branch) = match self.workspace.focused_tab() {
            Some(tab) => (
                tab_folder_label(
                    tab.restore.as_ref().map(|restore| restore.cwd.as_path()),
                    home_dir(cx),
                ),
                self.session_info(&tab.session)
                    .and_then(|info| info.git.as_ref().map(|git| &git.head))
                    .map(git_head_label),
            ),
            None => ("Fief".into(), None),
        };
        let label = |text: String| {
            div()
                .min_w_0()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis_middle()
                .child(text.replace('\n', " "))
        };
        let drag = cx.listener(|root, _: &MouseMoveEvent, window, _| {
            if std::mem::take(&mut root.title_bar.title_bar_pressed) {
                window.start_window_move();
            }
        });
        let release = cx.listener(|root, _: &MouseUpEvent, _, _| {
            root.title_bar.title_bar_pressed = false;
        });
        div()
            .id("title-bar")
            .window_control_area(WindowControlArea::Drag)
            .w_full()
            .h(px(38.))
            .flex()
            .flex_shrink_0()
            .items_center()
            .justify_center()
            .gap_2()
            .px(if window.is_fullscreen() {
                px(8.)
            } else {
                TRAFFIC_LIGHT_INSET
            })
            .border_b_1()
            .border_color(hsla(theme.border))
            .bg(hsla(theme.chrome))
            .on_mouse_down_out(
                cx.listener(|root, _, _, _| root.title_bar.title_bar_pressed = false),
            )
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|root, _, _, _| {
                    root.title_bar.title_bar_pressed = true;
                }),
            )
            .on_click(|event, window, _| {
                if event.click_count() == 2 {
                    window.titlebar_double_click();
                }
            })
            .child(
                canvas(
                    |_, _, _| (),
                    move |_, (), window, _| {
                        window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx| {
                            if phase == DispatchPhase::Capture
                                && event.pressed_button == Some(MouseButton::Left)
                            {
                                drag(event, window, cx);
                            }
                        });
                        window.on_mouse_event(move |event: &MouseUpEvent, phase, window, cx| {
                            if phase == DispatchPhase::Capture && event.button == MouseButton::Left
                            {
                                release(event, window, cx);
                            }
                        });
                    },
                )
                .absolute(),
            )
            .child(
                label(folder)
                    .text_size(px(13.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(hsla(theme.text)),
            )
            .when_some(branch, |bar, branch| {
                bar.child(
                    label(branch)
                        .text_size(px(12.))
                        .text_color(hsla(theme.text_muted)),
                )
            })
    }
}
