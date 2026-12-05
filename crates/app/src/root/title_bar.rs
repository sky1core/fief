use crate::{
    actions::{DecreaseFont, IncreaseFont},
    appearance::theme,
    icons::Icon,
    platform,
    theme::hsla,
    widgets::{IconButtonStyle, home_dir, icon_button},
};
use fief_model::labels::{git_head_label, tab_folder_label};
use fief_model::workspace::ICON_BUTTON_SIZE;
use gpui::{
    Context, DispatchPhase, FontWeight, InteractiveElement, MouseButton, MouseMoveEvent,
    MouseUpEvent, ParentElement, Pixels, StatefulInteractiveElement, Styled, Window,
    WindowControlArea, canvas, div, prelude::FluentBuilder, px,
};

use super::Root;

const TRAFFIC_LIGHT_INSET: Pixels = px(84.);
const FONT_BUTTON_RIGHT_INSET: Pixels = px(8.);
const FONT_BUTTON_GAP: Pixels = px(4.);
const TITLE_LABEL_GAP: Pixels = px(8.);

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
        let label = |id: &'static str, text: String| {
            div()
                .debug_selector(|| id.into())
                .min_w_0()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis_middle()
                .child(text.replace('\n', " "))
        };
        let drag = cx.listener(|root, _: &MouseMoveEvent, window, cx| {
            if std::mem::take(&mut root.title_bar.title_bar_pressed) {
                platform::get(cx).start_window_move(window);
            }
        });
        let release = cx.listener(|root, _: &MouseUpEvent, _, _| {
            root.title_bar.title_bar_pressed = false;
        });
        let font_buttons_inset =
            px(2. * ICON_BUTTON_SIZE) + FONT_BUTTON_GAP + FONT_BUTTON_RIGHT_INSET + TITLE_LABEL_GAP;
        div()
            .id("title-bar")
            .debug_selector(|| "title-bar".into())
            .window_control_area(WindowControlArea::Drag)
            .relative()
            .w_full()
            .h(px(38.))
            .flex()
            .flex_shrink_0()
            .items_center()
            .justify_center()
            .gap(TITLE_LABEL_GAP)
            .px(if window.is_fullscreen() {
                font_buttons_inset
            } else {
                TRAFFIC_LIGHT_INSET.max(font_buttons_inset)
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
            .on_click(|event, window, cx| {
                if event.click_count() == 2 {
                    platform::get(cx).titlebar_double_click(window);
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
                label("title-bar-folder", folder)
                    .text_size(px(13.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(hsla(theme.text)),
            )
            .when_some(branch, |bar, branch| {
                bar.child(
                    label("title-bar-branch", branch)
                        .text_size(px(12.))
                        .text_color(hsla(theme.text_muted)),
                )
            })
            .child(
                div()
                    .absolute()
                    .right(FONT_BUTTON_RIGHT_INSET)
                    .top_0()
                    .bottom_0()
                    .flex()
                    .items_center()
                    .gap(FONT_BUTTON_GAP)
                    .child(
                        icon_button(
                            theme,
                            "title-bar-smaller-text".into(),
                            Icon::Minus,
                            IconButtonStyle::Chrome,
                            Some("Smaller Text"),
                            |_, window, cx| window.dispatch_action(Box::new(DecreaseFont), cx),
                        )
                        .occlude(),
                    )
                    .child(
                        icon_button(
                            theme,
                            "title-bar-bigger-text".into(),
                            Icon::Plus,
                            IconButtonStyle::Chrome,
                            Some("Bigger Text"),
                            |_, window, cx| window.dispatch_action(Box::new(IncreaseFont), cx),
                        )
                        .occlude(),
                    ),
            )
    }
}
