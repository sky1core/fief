use crate::theme::hsla;
use crate::{
    appearance::theme,
    icons::{Icon, icon},
    widgets::action_button,
    working_spinner::SpinnerClock,
};
use fief_model::quit::QuitState;
use gpui::{
    AppContext, ClickEvent, Context, Entity, InteractiveElement, IntoElement, ParentElement,
    Render, Styled, Subscription, WeakEntity, Window, canvas, div, prelude::FluentBuilder, px,
};

use super::{Root, RootRegion};

pub(super) struct RootRegionView {
    root: WeakEntity<Root>,
    region: RootRegion,
    tabs: crate::pane_view::TabButtons,
    _subscription: Subscription,
}

impl RootRegionView {
    pub(super) fn new(region: RootRegion, cx: &mut Context<Root>) -> Entity<Self> {
        let root = cx.entity();
        cx.new(|cx| Self {
            root: root.downgrade(),
            region,
            tabs: Default::default(),
            _subscription: cx.observe(&root, |view: &mut Self, root, cx| {
                if !root.read(cx).is_window_visible() {
                    return;
                }
                if let RootRegion::TabBar(id) | RootRegion::PaneControls(id) = view.region
                    && (!root.read(cx).panes.contains_key(&id)
                        || !root.read(cx).pane_is_visible(id))
                {
                    return;
                }
                if let RootRegion::TabBar(id) = view.region {
                    view.tabs.sync(&root, id, cx);
                }
                cx.notify();
            }),
        })
    }

    pub(super) fn animated_tabs(&self) -> bool {
        self.tabs.animated()
    }
}

impl Render for RootRegionView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        SpinnerClock::clear_view(cx.entity_id(), window, cx);
        self.root.upgrade().map_or_else(
            || div().into_any_element(),
            |root| {
                root.update(cx, |root, cx| match self.region {
                    RootRegion::Sidebar => unreachable!("sidebar rows own their views"),
                    RootRegion::TabBar(id) => {
                        self.tabs.initialize(root, id, cx);
                        root.render_tab_bar(root.pane(id), self.tabs.clone(), cx)
                            .into_any_element()
                    }
                    RootRegion::PaneControls(id) => {
                        root.render_pane_controls(id, cx).into_any_element()
                    }
                    RootRegion::TabList => root.tab_list_pane().map_or_else(
                        || div().into_any_element(),
                        |id| root.render_tab_list(id, cx).into_any_element(),
                    ),
                    RootRegion::StatusLine => {
                        root.render_status_line(window, cx).into_any_element()
                    }
                })
            },
        )
    }
}

impl Render for Root {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.sync_terminal_visibility(window, cx);
        SpinnerClock::begin_frame(window, cx);
        let render_sidebar = self.should_render_sidebar();
        SpinnerClock::retain_views(window, cx, |region, _| match region {
            RootRegion::Sidebar => render_sidebar,
            RootRegion::TabBar(id) | RootRegion::PaneControls(id) => {
                self.panes.contains_key(&id) && self.pane_is_visible(id)
            }
            RootRegion::TabList => self.tab_list_pane().is_some(),
            RootRegion::StatusLine => false,
        });
        let theme = theme(cx);
        let quitting = self.quit_state() != QuitState::Idle;
        self.clear_divider_measurements();
        let main = (!self.floating_covers_split_panes()).then(|| match self.workspace.zoomed() {
            Some(id) => self.render_pane(self.workspace.pane(id).expect("zoomed pane exists"), cx),
            None => match self.workspace.root() {
                Some(node) => self.render_node(node, cx),
                None => self.render_empty(cx),
            },
        });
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
            .on_drag_move(Self::on_tab_drag_move)
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_row()
                    .overflow_hidden()
                    .when(render_sidebar, |row| {
                        let width = self
                            .workspace
                            .sidebar_width(window.viewport_size().width.into());
                        row.child(
                            div()
                                .relative()
                                .w(px(width))
                                .h_full()
                                .flex_shrink_0()
                                .child(self.sidebar.clone())
                                .child(self.render_sidebar_resize_edge(cx)),
                        )
                    })
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .overflow_hidden()
                            .children(main),
                    )
                    .child(self.render_floating_layer(cx)),
            )
            .child(
                self.status_line.clone().cached(
                    div()
                        .w_full()
                        .h(px(super::status_line::STATUS_LINE_HEIGHT))
                        .flex_shrink_0()
                        .style()
                        .clone(),
                ),
            )
            .children(self.context_menu_overlay(window, cx));
        div()
            .size_full()
            .on_children_prepainted(|_, window, cx| SpinnerClock::finish_frame(window, cx))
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
            .child(
                canvas(
                    |_, _, _| (),
                    |_, (), window, cx| SpinnerClock::finish_native_frame(window, cx),
                )
                .absolute()
                .size_0(),
            )
    }
}
