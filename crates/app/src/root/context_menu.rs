use super::{Root, RootRegion, render::RootRegionView};
use crate::theme::{hsla, popover_shadow};
use crate::{
    actions::CloseContextMenu,
    appearance::theme,
    icons::{Icon, icon},
    input::{self, clipboard_paste},
    platform,
    widgets::{SessionLabelSizing, badge_mark, home_dir, tab_title},
    working_spinner::{Layer, SpinnerClock, SpinnerOccluder},
};
use fief_model::{
    labels::{badge, tab_label},
    menu::{ClipboardKind, Command, ContextMenuTarget, Item, menu_items},
    terminal_input::{
        ClipboardPaste, LinkMenuAction, LinkTarget, is_secondary_click, link_menu_items,
    },
    workspace::{split::Axis, tabs::PaneId},
};
use gpui::{
    Anchor, App, ClickEvent, ClipboardItem, Context, Entity, InteractiveElement, IntoElement,
    MouseButton, MouseDownEvent, ParentElement, Pixels, Point, StatefulInteractiveElement, Styled,
    Window, anchored, deferred, div, point, prelude::FluentBuilder, px,
};
use std::rc::Rc;

const TAB_LIST_WIDTH: Pixels = px(260.);
const TAB_LIST_ROW_HEIGHT: Pixels = px(26.);

#[derive(Clone)]
struct OpenContextMenu {
    target: MenuTarget,
    position: Point<Pixels>,
    clipboard: ClipboardKind,
    find_field_focused_in: Option<PaneId>,
}

#[derive(Clone)]
enum MenuTarget {
    Context(ContextMenuTarget),
    TabList(PaneId),
    Link {
        pane: PaneId,
        target: Rc<LinkTarget>,
        reports_mouse: bool,
        row_height: Pixels,
    },
}

pub(super) struct ContextMenu {
    context_menu: Option<OpenContextMenu>,
    context_menu_focus: gpui::FocusHandle,
    tab_list: Entity<RootRegionView>,
}

impl ContextMenu {
    pub(super) fn new(cx: &mut Context<Root>) -> Self {
        Self {
            context_menu: None,
            context_menu_focus: cx.focus_handle(),
            tab_list: RootRegionView::new(RootRegion::TabList, cx),
        }
    }
}

impl Root {
    pub(super) fn tab_list_pane(&self) -> Option<PaneId> {
        match self.menu.context_menu.as_ref()?.target {
            MenuTarget::TabList(pane) => Some(pane),
            _ => None,
        }
    }

    pub(crate) fn context_menu_open(&self) -> bool {
        self.menu.context_menu.is_some()
    }

    pub(super) fn pane_menu_controls(&self, pane: PaneId, cx: &App) -> Option<(bool, bool)> {
        let MenuTarget::Context(ContextMenuTarget::Pane(target)) =
            self.menu.context_menu.as_ref()?.target
        else {
            return None;
        };
        if target != pane {
            return None;
        }
        let terminal = self.panes[&pane].terminal.read(cx);
        Some((
            terminal.input_target().is_some(),
            terminal.on_alternate_screen(),
        ))
    }

    pub(super) fn observe_context_menu_blur(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::Subscription {
        cx.on_blur(
            &self.menu.context_menu_focus,
            window,
            Self::close_context_menu,
        )
    }

    pub(super) fn context_menu_overlay(
        &self,
        window: &Window,
        cx: &Context<Self>,
    ) -> Option<impl IntoElement> {
        self.menu
            .context_menu
            .clone()
            .map(|menu| self.render_context_menu(menu, window, cx))
    }

    pub(crate) fn open_pane_context_menu(
        &mut self,
        pane: PaneId,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !is_secondary_click(
            input::button(event.button),
            input::modifiers(event.modifiers),
        ) {
            return;
        }
        cx.stop_propagation();
        self.focus_pane(pane, window, cx);
        self.open_context_menu(ContextMenuTarget::Pane(pane), event.position, window, cx);
    }

    pub(crate) fn open_context_menu(
        &mut self,
        target: ContextMenuTarget,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !target.exists(
            &self.workspace,
            self.context_menu_session_id(&target).is_some(),
        ) {
            return;
        }
        let clipboard = match target {
            ContextMenuTarget::Pane(_) => match cx
                .read_from_clipboard()
                .as_ref()
                .and_then(|item| clipboard_paste(item.entries()))
            {
                Some(ClipboardPaste::Paths(_) | ClipboardPaste::Text(_)) => ClipboardKind::Text,
                Some(ClipboardPaste::Image) => ClipboardKind::Image,
                None => ClipboardKind::Empty,
            },
            ContextMenuTarget::Tab(..) | ContextMenuTarget::Session(_) => ClipboardKind::Empty,
        };
        self.open_menu(MenuTarget::Context(target), position, clipboard, window, cx);
    }

    pub(crate) fn open_tab_list(
        &mut self,
        pane: PaneId,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_menu(
            MenuTarget::TabList(pane),
            position,
            ClipboardKind::Empty,
            window,
            cx,
        );
    }

    pub(super) fn open_link_menu(
        &mut self,
        pane: PaneId,
        target: LinkTarget,
        row_top: Point<Pixels>,
        row_height: Pixels,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let reports_mouse = self.panes[&pane]
            .terminal
            .read(cx)
            .link_menu_reports_mouse();
        self.open_menu(
            MenuTarget::Link {
                pane,
                target: Rc::new(target),
                reports_mouse,
                row_height,
            },
            row_top,
            ClipboardKind::Empty,
            window,
            cx,
        );
    }

    fn open_menu(
        &mut self,
        target: MenuTarget,
        position: Point<Pixels>,
        clipboard: ClipboardKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let find_field_focused_in = self
            .panes
            .iter()
            .find(|(_, view)| {
                view.find
                    .visible_focus(cx)
                    .is_some_and(|focus| focus.is_focused(window))
            })
            .map(|(&pane, _)| pane);
        self.menu.context_menu = Some(OpenContextMenu {
            target,
            position,
            clipboard,
            find_field_focused_in,
        });
        window.focus(&self.menu.context_menu_focus, cx);
        cx.notify();
    }

    pub(super) fn close_context_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(menu) = self.menu.context_menu.take() else {
            return;
        };
        if self.menu.context_menu_focus.is_focused(window) {
            if let Some(focus) = menu
                .find_field_focused_in
                .and_then(|pane| self.panes.get(&pane))
                .and_then(|view| view.find.visible_focus(cx))
            {
                window.focus(&focus, cx);
            } else if let Some(pane) = self.workspace.focused() {
                self.focus_pane(pane, window, cx);
            } else {
                window.focus(&self.focus, cx);
            }
        }
        cx.notify();
    }

    pub(super) fn close_context_menu_if_target_missing(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self
            .menu
            .context_menu
            .as_ref()
            .is_some_and(|menu| match &menu.target {
                MenuTarget::Context(target) => !target.exists(
                    &self.workspace,
                    self.context_menu_session_id(target).is_some(),
                ),
                MenuTarget::TabList(pane) | MenuTarget::Link { pane, .. } => {
                    self.workspace.pane(*pane).is_none() || !self.workspace.pane_visible(*pane)
                }
            })
        {
            self.close_context_menu(window, cx);
        }
    }

    fn context_menu_session_id(&self, target: &ContextMenuTarget) -> Option<&str> {
        self.session_info(target.session(&self.workspace)?)?
            .agent_session_id
            .as_deref()
    }

    fn run_menu_command(
        &mut self,
        target: &ContextMenuTarget,
        command: Command,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if command == Command::CopySessionId {
            if let Some(id) = self.context_menu_session_id(target) {
                cx.write_to_clipboard(ClipboardItem::new_string(id.to_owned()));
            }
            return;
        }
        let Some(pane) = target.pane() else {
            return;
        };
        match command {
            Command::CopySessionId => unreachable!(),
            Command::Copy => self.panes[&pane].terminal.update(cx, |pane, _| pane.copy()),
            Command::Paste => self.paste_into_pane(pane, cx),
            Command::SelectAll => self.panes[&pane]
                .terminal
                .update(cx, |pane, _| pane.select_all()),
            Command::Find => self.open_find(pane, window, cx),
            Command::ClearBuffer => self.panes[&pane]
                .terminal
                .update(cx, |pane, _| pane.clear_above_cursor()),
            Command::NewTab => self.new_tab(Some(pane), window, cx),
            Command::SplitRight => self.split(Some(pane), Axis::Horizontal, window, cx),
            Command::SplitDown => self.split(Some(pane), Axis::Vertical, window, cx),
            Command::RenameTab => {
                if let ContextMenuTarget::Tab(_, tab) = target {
                    self.start_tab_rename(*tab, window, cx);
                }
            }
            Command::CloseTab => {
                let tab = match target {
                    ContextMenuTarget::Pane(_) => self
                        .workspace
                        .pane(pane)
                        .expect("menu target exists")
                        .active_id(),
                    ContextMenuTarget::Tab(_, tab) => *tab,
                    ContextMenuTarget::Session(_) => unreachable!(),
                };
                self.request_close_tab(pane, tab, window, cx);
            }
            Command::CloseOtherTabs => {
                if let ContextMenuTarget::Tab(_, tab) = target {
                    self.request_close_pane_tabs(pane, Some(*tab), window, cx);
                }
            }
            Command::ClosePane => self.request_close_pane_tabs(pane, None, window, cx),
        }
    }

    pub(super) fn render_tab_list(&self, pane: PaneId, cx: &Context<Self>) -> impl IntoElement {
        let theme = theme(cx);
        let pane = self.pane(pane);
        let id = pane.id();
        div()
            .w_full()
            .flex()
            .flex_col()
            .on_children_prepainted(|_, window, cx| SpinnerClock::finish_frame(window, cx))
            .children(pane.tabs().iter().map(|tab| {
                let tab_id = tab.id();
                let active = pane.active_id() == tab_id;
                let cwd = tab.restore.as_ref().map(|restore| restore.cwd.as_path());
                let label = tab_label(cwd, tab.name.as_deref(), home_dir(cx));
                let info = self.session_info(&tab.session);
                let program = info.and_then(|info| info.process.clone());
                let agent = info.and_then(|info| info.agent_program);
                let mark = info.and_then(|info| {
                    badge_mark(&badge(info), px(14.), theme, RootRegion::TabList, false)
                });
                div()
                    .id(("tab-list-item", tab_id.0))
                    .debug_selector(|| format!("tab-list-item-{}", tab_id.0))
                    .h(TAB_LIST_ROW_HEIGHT)
                    .flex_shrink_0()
                    .px(px(10.))
                    .gap_2()
                    .flex()
                    .items_center()
                    .rounded(px(6.))
                    .when(active, |row| row.bg(hsla(theme.selected)))
                    .hover(|style| style.bg(hsla(theme.selected)))
                    .child(
                        div()
                            .size(px(14.))
                            .flex_shrink_0()
                            .when_some(mark, |slot, mark| {
                                slot.debug_selector(|| format!("tab-list-status-{}", tab_id.0))
                                    .child(mark)
                            }),
                    )
                    .child(
                        tab_title(
                            label,
                            program,
                            agent,
                            theme.text_secondary,
                            px(13.),
                            SessionLabelSizing::ShareSpace,
                            || format!("tab-list-agent-{}", tab_id.0),
                        )
                        .min_w_0()
                        .flex_1(),
                    )
                    .when(active, |row| {
                        row.child(
                            div()
                                .debug_selector(|| format!("tab-list-active-{}", tab_id.0))
                                .child(icon(Icon::Check, px(14.), theme.accent)),
                        )
                    })
                    .on_click(cx.listener(move |root, _: &ClickEvent, window, cx| {
                        cx.stop_propagation();
                        root.close_context_menu(window, cx);
                        root.activate_tab(id, tab_id, window, cx);
                    }))
            }))
    }

    fn render_context_menu(
        &self,
        menu: OpenContextMenu,
        window: &Window,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let theme = theme(cx);
        let viewport = window.viewport_size();
        let link_menu = matches!(menu.target, MenuTarget::Link { .. });
        let menu_min_width = px(180.);
        let anchor = anchored().position(menu.position);
        let anchor = match menu.target {
            MenuTarget::Link { row_height, .. } => {
                let left_space = menu.position.x;
                let right_space = viewport.width - left_space;
                let side = if right_space < menu_min_width && left_space >= menu_min_width {
                    Anchor::TopRight
                } else {
                    Anchor::TopLeft
                };
                anchor.anchor(side).offset(point(px(0.), row_height))
            }
            _ => anchor.snap_to_window(),
        };
        let reporting_pane = match menu.target {
            MenuTarget::Link {
                pane,
                reports_mouse: true,
                ..
            } => Some(pane),
            _ => None,
        };
        let panel = div()
            .id("context-menu")
            .debug_selector(|| "context-menu".into())
            .track_focus(&self.menu.context_menu_focus)
            .key_context("ContextMenu")
            .min_w(menu_min_width)
            .p_1()
            .flex()
            .flex_col()
            .rounded(px(8.))
            .shadow(popover_shadow(theme))
            .border_1()
            .border_color(hsla(theme.border_strong))
            .bg(hsla(theme.raised))
            .text_size(px(13.))
            .on_action(cx.listener(|root, _: &CloseContextMenu, window, cx| {
                root.close_context_menu(window, cx);
            }))
            .on_key_down(|_, _, cx| cx.stop_propagation())
            .on_mouse_down_out(
                cx.listener(move |root, event: &MouseDownEvent, window, cx| {
                    if root.menu.context_menu.is_some() {
                        root.close_context_menu(window, cx);
                        let forwarded = reporting_pane.is_some_and(|pane| {
                            root.forward_link_menu_press(pane, event, window, cx)
                        });
                        if forwarded
                            || !(link_menu
                                && event.button == MouseButton::Left
                                && event.click_count > 1)
                        {
                            cx.stop_propagation();
                        }
                    }
                }),
            )
            .map(|panel| match menu.target {
                MenuTarget::Context(target) => {
                    panel.children(self.context_menu_items(target, menu.clipboard, cx))
                }
                MenuTarget::TabList(pane) => panel
                    .max_h(viewport.height - px(16.))
                    .overflow_y_scroll()
                    .child(SpinnerClock::cache_views(window, cx)(
                        self.menu.tab_list.clone(),
                        div()
                            .w(TAB_LIST_WIDTH)
                            .h(TAB_LIST_ROW_HEIGHT * self.pane(pane).tabs().len() as f32)
                            .flex_shrink_0()
                            .style()
                            .clone(),
                    )),
                MenuTarget::Link { pane, target, .. } => panel
                    .occlude()
                    .capture_any_mouse_down(cx.listener(
                        move |root, event: &MouseDownEvent, window, cx| {
                            if event.button == MouseButton::Left
                                && event.click_count > 1
                                && root.context_menu_open()
                            {
                                root.close_context_menu(window, cx);
                                root.forward_link_menu_press(pane, event, window, cx);
                                cx.stop_propagation();
                            }
                        },
                    ))
                    .children(link_menu_items(&target).iter().map(|&(command, label)| {
                        let target = target.clone();
                        menu_row(label, true, theme).on_click(cx.listener(
                            move |root, _: &ClickEvent, window, cx| {
                                if root.context_menu_open() {
                                    cx.stop_propagation();
                                    root.close_context_menu(window, cx);
                                    run_link_command(&target, command, cx);
                                }
                            },
                        ))
                    })),
            });
        deferred(
            div()
                .absolute()
                .size_full()
                .when(!link_menu, |overlay| overlay.occlude())
                .child(anchor.child(SpinnerOccluder::new(panel, Layer::Menu, None))),
        )
        .with_priority(1)
    }

    fn forward_link_menu_press(
        &self,
        pane: PaneId,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        self.panes.get(&pane).is_some_and(|view| {
            view.terminal.update(cx, |terminal, cx| {
                terminal.forward_link_menu_press(event, window, cx)
            })
        })
    }

    fn context_menu_items(
        &self,
        target: ContextMenuTarget,
        clipboard: ClipboardKind,
        cx: &Context<Self>,
    ) -> impl Iterator<Item = gpui::AnyElement> {
        let theme = theme(cx);
        let pane = target.pane();
        let terminal = pane
            .and_then(|pane| self.panes.get(&pane))
            .map(|view| view.terminal.read(cx));
        let has_session_id = self.context_menu_session_id(&target).is_some();
        let has_foreground_program = terminal
            .and_then(|terminal| terminal.input_target())
            .and_then(|session| self.session_info(session))
            .is_some_and(|info| info.process.is_some());
        let items = menu_items(
            target.kind(&self.workspace, has_session_id),
            terminal.is_some_and(|terminal| terminal.input_target().is_some()),
            clipboard.can_paste(has_foreground_program),
            terminal.is_some_and(|terminal| terminal.on_alternate_screen()),
            pane.and_then(|pane| self.workspace.pane(pane))
                .map_or(0, |pane| pane.tabs().len()),
        );
        items.into_iter().map(move |item| match item {
            Item::Separator => div()
                .h(px(1.))
                .my_1()
                .bg(hsla(theme.border))
                .into_any_element(),
            Item::Command {
                label,
                command,
                enabled,
            } => menu_row(label, enabled, theme)
                .when(enabled, |row| {
                    let target = target.clone();
                    row.on_click(cx.listener(move |root, _: &ClickEvent, window, cx| {
                        if root.context_menu_open() {
                            cx.stop_propagation();
                            root.close_context_menu(window, cx);
                            root.run_menu_command(&target, command, window, cx);
                        }
                    }))
                })
                .into_any_element(),
        })
    }
}

fn menu_row(
    label: &'static str,
    enabled: bool,
    theme: &fief_core::theme::Theme,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(label)
        .debug_selector(|| format!("context-menu-{label}"))
        .h(px(26.))
        .flex_shrink_0()
        .px(px(10.))
        .flex()
        .items_center()
        .rounded(px(6.))
        .text_color(hsla(if enabled {
            theme.text
        } else {
            theme.text_muted
        }))
        .child(label)
        .when(enabled, |row| {
            row.hover(|style| {
                style
                    .bg(hsla(theme.accent))
                    .text_color(hsla(theme.on_accent))
            })
        })
}

fn run_link_command(target: &LinkTarget, command: LinkMenuAction, cx: &mut App) {
    match (target, command) {
        (LinkTarget::Url(url), LinkMenuAction::Open) => cx.open_url(url),
        (LinkTarget::Path(path), LinkMenuAction::Open) => {
            platform::open_resolved_path(path.clone(), cx)
        }
        (LinkTarget::Path(path), LinkMenuAction::Reveal) => platform::reveal_path(path.clone(), cx),
        (LinkTarget::Url(url), LinkMenuAction::Copy) => {
            cx.write_to_clipboard(ClipboardItem::new_string(url.clone()))
        }
        (LinkTarget::Path(path), LinkMenuAction::Copy) => cx.write_to_clipboard(
            ClipboardItem::new_string(path.to_string_lossy().into_owned()),
        ),
        (LinkTarget::Url(_), LinkMenuAction::Reveal) => {}
    }
}
