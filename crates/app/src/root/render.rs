use crate::theme::hsla;
use crate::{
    appearance::theme,
    icons::{Icon, icon},
    widgets::action_button,
    working_spinner::finish_window_frame,
};
use fief_model::quit::QuitState;
use gpui::{
    AnyElement, ClickEvent, Context, InteractiveElement, IntoElement, ParentElement, Render,
    Styled, Window, div, prelude::FluentBuilder, px,
};

use super::Root;

impl Render for Root {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = theme(cx);
        let quitting = self.quit_state() != QuitState::Idle;
        self.clear_divider_measurements();
        let main: AnyElement = match self.workspace.zoomed() {
            Some(id) => self.render_pane(self.workspace.pane(id).expect("zoomed pane exists"), cx),
            None => match self.workspace.root() {
                Some(node) => self.render_node(node, cx),
                None => self.render_empty(cx),
            },
        };
        let title_bar = self.render_title_bar(window, cx);
        let banner = self.render_host_banner(cx);
        let notice = self.notice.clone().map(|notice| {
            div()
                .flex()
                .items_center()
                .gap_3()
                .px_3()
                .py_1()
                .bg(hsla(theme.error_surface))
                .text_size(px(13.))
                .text_color(hsla(theme.text))
                .child(icon(Icon::Alert, px(16.), theme.error))
                .child(div().flex_1().min_w_0().child(notice))
                .child(action_button(
                    theme,
                    "dismiss".into(),
                    "Dismiss",
                    cx.listener(|root, _: &ClickEvent, _, cx| {
                        root.notice = None;
                        cx.notify();
                    }),
                ))
        });
        let workspace = div()
            .id("workspace")
            .when(!self.context_menu_open(), |root| {
                root.key_context("Workspace")
            })
            .when(!quitting && self.workspace.focused().is_none(), |root| {
                root.track_focus(&self.focus)
            })
            .size_full()
            .flex()
            .flex_col();
        let workspace = Self::bind_workspace_actions(workspace, cx)
            .on_modifiers_changed(cx.listener(
                |root, event: &gpui::ModifiersChangedEvent, _, cx| {
                    for pane in root.panes.values() {
                        pane.terminal.update(cx, |terminal, cx| {
                            terminal.link_modifiers_changed(event.modifiers.platform, cx);
                        });
                    }
                },
            ))
            .on_mouse_move(cx.listener(Self::on_drag_move))
            .on_drag_move(Self::on_tab_drag_move)
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_row()
                    .when(self.workspace.sidebar_visible, |row| {
                        row.child(self.render_sidebar(cx))
                    })
                    .child(
                        div()
                            .relative()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .overflow_hidden()
                            .child(main)
                            .child(self.render_floating_layer(cx)),
                    ),
            )
            .child(self.render_status_line(quitting, window, cx))
            .children(self.context_menu_overlay(window, cx));
        div()
            .size_full()
            .on_children_prepainted(|_, window, cx| finish_window_frame(window, cx))
            .flex()
            .flex_col()
            .bg(hsla(theme.terminal_background))
            .text_color(hsla(theme.text))
            .font_family(".SystemUIFont")
            .child(title_bar)
            .children(banner)
            .children(notice)
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .child(workspace)
                    .when(quitting, |area| {
                        area.child(
                            div()
                                .id("quit-workspace")
                                .absolute()
                                .inset_0()
                                .track_focus(&self.focus)
                                .occlude(),
                        )
                    }),
            )
    }
}
