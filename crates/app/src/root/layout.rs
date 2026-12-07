use crate::{preferences::start_folder, terminal_view::TerminalPane};
use fief_core::protocol::SessionId;
use fief_model::workspace::{
    drop_target::{TabBarDrop, pane_drop_destination},
    floating::FloatingPane,
};
use fief_model::workspace::{
    restore::Restore, restore::session_restore, split::Axis, split::Direction, tabs::PaneId,
    tabs::TabDestination, tabs::TabId, tabs::TabIndex, tabs::TabState, tabs::new_session_id,
};
use gpui::{App, Context, Focusable, Window};
use std::path::PathBuf;

use super::Root;

impl Root {
    pub(crate) fn is_window_visible(&self) -> bool {
        self.window_visible
    }

    pub(crate) fn pane_is_visible(&self, id: PaneId) -> bool {
        self.window_visible
            && self.workspace.pane_visible(id)
            && (self.workspace.is_floating(id)
                || (!self.floating_covers_split_panes()
                    && self.workspace.zoomed().is_none_or(|zoomed| zoomed == id)))
    }

    pub(super) fn floating_covers_split_panes(&self) -> bool {
        self.workspace
            .floating()
            .is_some_and(|floating| floating.is_visible() && floating.is_maximized())
    }

    pub(crate) fn pane_is_focused(&self, id: PaneId) -> bool {
        self.workspace.focused() == Some(id)
    }

    pub(crate) fn is_floating_pane(&self, id: PaneId) -> bool {
        self.workspace.is_floating(id)
    }

    pub(crate) fn is_zoomed_pane(&self, id: PaneId) -> bool {
        self.workspace.zoomed() == Some(id)
    }

    pub(crate) fn floating_pane(&self) -> Option<&FloatingPane> {
        self.workspace.floating()
    }

    pub(crate) fn sidebar_visible(&self) -> bool {
        self.workspace.sidebar_visible
    }

    pub(crate) fn should_render_sidebar(&self) -> bool {
        self.sidebar_visible() && !self.floating_covers_split_panes()
    }

    pub(crate) fn can_drop_on_tab_bar(&self, tab: TabId, drop: TabBarDrop) -> bool {
        drop.destination(&self.workspace)
            .is_some_and(|destination| self.workspace.can_move_tab(tab, destination))
    }

    pub(crate) fn drop_on_tab_bar(
        &mut self,
        tab: TabId,
        drop: TabBarDrop,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(destination) = drop.destination(&self.workspace) {
            self.move_tab(tab, destination, window, cx);
        }
    }

    pub(crate) fn can_drop_on_pane(
        &self,
        tab: TabId,
        pane: PaneId,
        side: Option<Direction>,
    ) -> bool {
        pane_drop_destination(&self.workspace, tab, pane, side)
            .is_some_and(|destination| self.workspace.can_move_tab(tab, destination))
    }

    pub(crate) fn drop_on_pane(
        &mut self,
        tab: TabId,
        pane: PaneId,
        side: Option<Direction>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(destination) = pane_drop_destination(&self.workspace, tab, pane, side) {
            self.move_tab(tab, destination, window, cx);
        }
    }

    pub(crate) fn floating_pane_drop_listener(
        id: PaneId,
        cx: &Context<Self>,
    ) -> impl Fn(&TabId, &mut Window, &mut App) + 'static {
        cx.listener(move |root, &tab, window, cx| root.drop_on_pane(tab, id, None, window, cx))
    }

    pub(super) fn step_pane_focus(
        &mut self,
        forward: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(id) = self.workspace.focus_step(forward) {
            self.focus_pane(id, window, cx);
        }
    }

    pub(super) fn pane_did_focus(&mut self, id: PaneId, window: &Window, cx: &mut Context<Self>) {
        if self.pane_focus.record(&mut self.workspace, id) {
            self.sync_focused_session();
            self.save_later(cx);
            cx.notify();
        }
        self.mark_focused_seen(window);
    }

    pub(crate) fn focus_pane(&mut self, id: PaneId, window: &mut Window, cx: &mut Context<Self>) {
        let Some(focus) = self
            .panes
            .get(&id)
            .map(|view| view.terminal.focus_handle(cx))
        else {
            return;
        };
        let was_hidden = !self.workspace.pane_visible(id);
        self.pane_focus.record(&mut self.workspace, id);
        self.sync_focused_session();
        if was_hidden {
            self.sync_floating_visibility(id, window, cx);
        }
        window.focus(&focus, cx);
        self.mark_focused_seen(window);
        self.save_later(cx);
        cx.notify();
    }

    pub(super) fn toggle_floating_pane(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.close_context_menu(window, cx);
        let previous_visibility = self
            .workspace
            .floating()
            .map(|floating| floating.is_visible());
        self.workspace
            .toggle_floating(|| start_folder(cx), self.floating_area_size());
        let floating = self.workspace.floating().expect("toggle creates a pane");
        let id = floating.pane().id();
        if !floating.is_visible() {
            self.finish_hiding_floating(id, true, window, cx);
            return;
        }
        match previous_visibility {
            None => self.add_pane_view(id, window, cx),
            Some(false) => self.sync_floating_visibility(id, window, cx),
            Some(true) => {}
        }
        self.focus_pane(id, window, cx);
    }

    pub(crate) fn toggle_floating_pane_visibility(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(floating) = self.workspace.floating().filter(|pane| pane.is_visible()) {
            self.hide_floating_pane(floating.pane().id(), window, cx);
        } else {
            self.toggle_floating_pane(window, cx);
        }
    }

    pub(crate) fn toggle_sidebar(&mut self, cx: &mut Context<Self>) {
        self.workspace.sidebar_visible = !self.workspace.sidebar_visible;
        if !self.workspace.sidebar_visible {
            self.sidebar.read(cx).reset_scroll();
        }
        self.save_later(cx);
        cx.notify();
    }

    pub(crate) fn hide_floating_pane(
        &mut self,
        id: PaneId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let was_focused = self.workspace.focused() == Some(id);
        self.workspace.hide_floating();
        self.finish_hiding_floating(id, was_focused, window, cx);
    }

    fn finish_hiding_floating(
        &mut self,
        id: PaneId,
        restore_focus: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.cancel_floating_drag();
        self.sync_floating_visibility(id, window, cx);
        if restore_focus {
            if let Some(split) = self.workspace.focused() {
                self.focus_pane(split, window, cx);
                return;
            }
            window.focus(&self.focus, cx);
        }
        self.sync_focused_session();
        self.save_later(cx);
        cx.notify();
    }

    fn sync_floating_visibility(&mut self, id: PaneId, window: &Window, cx: &mut Context<Self>) {
        self.panes[&id]
            .terminal
            .update(cx, TerminalPane::invalidate_grid_size);
        self.show_active_tab(id, window, cx);
    }

    pub(crate) fn toggle_zoom(&mut self, id: PaneId, window: &mut Window, cx: &mut Context<Self>) {
        if self.workspace.zoom_needs_focus(id) {
            self.focus_pane(id, window, cx);
        }
        if self.workspace.is_floating(id) {
            self.cancel_floating_drag();
        }
        self.workspace.toggle_zoom(id);
        cx.notify();
    }

    pub(super) fn toggle_focused_pane_zoom(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(id) = self.workspace.focused() {
            self.toggle_zoom(id, window, cx);
        }
    }

    pub(super) fn focus_direction(
        &mut self,
        direction: Direction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(id) = self.workspace.focused()
            && let Some(neighbor) =
                self.workspace
                    .neighbor(id, direction, self.pane_focus.history())
        {
            self.focus_pane(neighbor, window, cx);
        }
    }

    fn folder_for_new_shell(&self, target: Option<PaneId>, cx: &App) -> PathBuf {
        target
            .and_then(|id| self.workspace.pane(id))
            .and_then(|pane| pane.active_tab().restore.as_ref())
            .map_or_else(|| start_folder(cx), |restore| restore.cwd.clone())
    }

    fn open_tab(
        &mut self,
        target: Option<PaneId>,
        session: SessionId,
        restore: Option<Restore>,
        state: TabState,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let id = self.workspace.add_tab(target, session, restore, state);
        if target.is_none() {
            self.add_pane_view(id, window, cx);
        }
        self.finish_tab_selection(id, window, cx);
        self.create_waiting_tabs(id, cx);
    }

    pub(crate) fn new_tab(
        &mut self,
        target: Option<PaneId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if target.is_some_and(|id| self.workspace.pane(id).is_none()) {
            return;
        }
        self.new_tab_in_folder(target, start_folder(cx), window, cx);
    }

    pub(super) fn new_tab_in_folder(
        &mut self,
        target: Option<PaneId>,
        cwd: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_tab(
            target,
            new_session_id(),
            Some(Restore::shell_in(cwd)),
            TabState::Waiting,
            window,
            cx,
        );
    }

    pub(crate) fn split(
        &mut self,
        target: Option<PaneId>,
        axis: Axis,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(target) = target else {
            self.new_tab(None, window, cx);
            return;
        };
        let cwd = self.folder_for_new_shell(Some(target), cx);
        let Some(id) = self.workspace.split(target, axis, cwd) else {
            return;
        };
        self.add_pane_view(id, window, cx);
        self.focus_pane(id, window, cx);
    }

    fn finish_tab_selection(&mut self, id: PaneId, window: &mut Window, cx: &mut Context<Self>) {
        self.show_active_tab(id, window, cx);
        self.request_active_tab_reveal(id);
        self.focus_pane(id, window, cx);
    }

    pub(super) fn move_tab_direction(
        &mut self,
        direction: Direction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(id) = self.workspace.focused()
            && let Some(tab) = self.workspace.focused_tab()
        {
            let destination =
                match self
                    .workspace
                    .neighbor(id, direction, self.pane_focus.history())
                {
                    Some(neighbor) => TabDestination::InPane(neighbor, TabIndex::Last),
                    None => TabDestination::Beside(id, direction),
                };
            self.move_tab(tab.id(), destination, window, cx);
        }
    }

    fn move_tab(
        &mut self,
        tab: TabId,
        destination: TabDestination,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let floating = self.workspace.floating().map(|pane| pane.pane().id());
        let Some((source, target)) = self.workspace.move_tab(tab, destination) else {
            return;
        };
        if source != target {
            if self.workspace.pane(source).is_some() {
                self.show_active_tab(source, window, cx);
                self.request_active_tab_reveal(source);
            } else {
                self.panes[&source].terminal.update(cx, |terminal, cx| {
                    terminal.show_content(crate::terminal_view::Content::Empty, None, window, cx)
                });
                self.remove_pane_view(source, floating == Some(source));
            }
            if let Some(view) = self.panes.get(&target) {
                view.terminal.update(cx, TerminalPane::invalidate_grid_size);
            } else {
                self.add_pane_view(target, window, cx);
            }
        }
        self.finish_tab_selection(target, window, cx);
        self.close_context_menu_if_target_missing(window, cx);
    }

    pub(crate) fn activate_tab(
        &mut self,
        id: PaneId,
        tab: TabId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.workspace.activate_tab(id, tab) {
            self.finish_tab_selection(id, window, cx);
        }
    }

    pub(super) fn step_tab(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(id) = self.workspace.step_focused_tab(forward) {
            self.finish_tab_selection(id, window, cx);
        }
    }

    pub(super) fn select_tab(
        &mut self,
        index: TabIndex,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(id) = self.workspace.select_focused_tab(index) {
            self.finish_tab_selection(id, window, cx);
        }
    }

    pub(super) fn close_tab(
        &mut self,
        id: PaneId,
        tab: TabId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let was_focused = self.workspace.focused() == Some(id);
        let was_floating = self.workspace.is_floating(id);
        let was_active = self
            .workspace
            .pane(id)
            .is_some_and(|pane| pane.active_id() == tab);
        if !self.workspace.close_tab(id, tab) {
            return;
        }
        self.cancel_rename_of_closed_tab(tab, window, cx);
        self.close_context_menu_if_target_missing(window, cx);
        if was_active {
            self.panes[&id]
                .terminal
                .update(cx, |terminal, cx| terminal.reset_attachment(cx));
        }
        if self.workspace.pane(id).is_none() {
            self.remove_pane_view(id, was_floating);
            if was_focused {
                if let Some(next) = self.workspace.focused() {
                    self.focus_pane(next, window, cx);
                    return;
                }
                window.focus(&self.focus, cx);
            }
        } else if was_active {
            self.show_active_tab(id, window, cx);
            self.request_active_tab_reveal(id);
        }
        self.sync_focused_session();
        self.mark_focused_seen(window);
        self.save_later(cx);
        cx.notify();
    }

    pub(crate) fn select_session(
        &mut self,
        session: SessionId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some((id, tab)) = self.workspace.find_session(&session) {
            self.activate_tab(id, tab, window, cx);
        } else if let Some(info) = self.session_info(&session) {
            self.open_tab(
                self.workspace.focused(),
                session,
                session_restore(info),
                TabState::Live,
                window,
                cx,
            );
        }
    }

    pub(crate) fn restart_tab(
        &mut self,
        id: PaneId,
        tab_id: TabId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self
            .workspace
            .restart_failed_tab(id, tab_id, || start_folder(cx))
        {
            self.activate_tab(id, tab_id, window, cx);
            self.create_waiting_tabs(id, cx);
        }
    }
}
