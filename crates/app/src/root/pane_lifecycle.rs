use super::find::FindSlot;
use crate::geometry::FLOATING_INNER_RADIUS;
use crate::{
    preferences::SettingsGlobal,
    terminal_view::{PaneEvent, TerminalPane},
};
use fief_core::protocol::ClientMessage;
use fief_model::{
    quit::QuitState,
    workspace::tabs::{Pane, PaneId, TabState},
};
use gpui::{App, AppContext, Context, Entity, FocusHandle, Focusable, ScrollHandle, Window, px};

use super::{PaneView, Root};

impl Root {
    pub(crate) fn focused_terminal_handle(&self, cx: &App) -> Option<FocusHandle> {
        self.workspace
            .focused()
            .and_then(|id| self.panes.get(&id))
            .map(|pane| pane.terminal.focus_handle(cx))
    }

    pub(crate) fn workspace_focus_handle(&self) -> FocusHandle {
        self.focus.clone()
    }

    pub(crate) fn pane_terminal(&self, id: PaneId) -> &Entity<TerminalPane> {
        &self.panes[&id].terminal
    }

    pub(crate) fn tab_strip_scroll(&self, id: PaneId) -> ScrollHandle {
        self.panes[&id].tab_scroll.clone()
    }

    pub(crate) fn take_tab_reveal_request(&mut self, id: PaneId) -> bool {
        std::mem::take(
            &mut self
                .panes
                .get_mut(&id)
                .expect("pane has a view")
                .reveal_active_tab,
        )
    }

    pub(crate) fn pane(&self, id: PaneId) -> &Pane {
        self.workspace.pane(id).expect("view has a pane")
    }

    pub(super) fn add_pane_view(
        &mut self,
        id: PaneId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let shared = self.shared.clone();
        let font_size = self.workspace.font_size();
        let tab = self
            .workspace
            .pane(id)
            .expect("view has a pane")
            .active_tab();
        let floating = self.workspace.is_floating(id);
        let session = (tab.state == TabState::Live && self.workspace.pane_visible(id))
            .then(|| tab.session.clone());
        let agent_program = session
            .as_ref()
            .and_then(|session| self.session_info(session))
            .and_then(|info| info.agent_program);
        let occluding_bounds = self.terminal_occlusion(floating);
        let bottom_radius = if floating {
            FLOATING_INNER_RADIUS
        } else {
            px(0.)
        };
        let terminal = cx.new(|cx| {
            let mut terminal = TerminalPane::new(
                shared,
                session,
                font_size,
                occluding_bounds,
                bottom_radius,
                window,
                cx,
            );
            terminal.set_agent_program(agent_program, cx);
            terminal
        });
        let subscription = cx.subscribe_in(
            &terminal,
            window,
            move |root, _terminal, event: &PaneEvent, window, cx| match event {
                PaneEvent::Focused => root.pane_did_focus(id, window, cx),
                PaneEvent::GridMeasured => {
                    root.create_waiting_tabs(id, cx);
                    cx.notify();
                }
                PaneEvent::LinkMenu {
                    target,
                    row_top,
                    row_height,
                } => root.open_link_menu(id, target.clone(), *row_top, *row_height, window, cx),
            },
        );
        self.panes.insert(
            id,
            PaneView {
                terminal,
                tab_scroll: ScrollHandle::new(),
                reveal_active_tab: true,
                find: FindSlot::default(),
                _subscription: subscription,
            },
        );
    }

    pub(super) fn create_waiting_tabs(&mut self, id: PaneId, cx: &App) {
        if self.quit_state() != QuitState::Idle
            || !self.shared.connected()
            || !self.shared.sessions_listed()
        {
            return;
        }
        let Some(size) = self.panes[&id].terminal.read(cx).grid_size() else {
            return;
        };
        let scrollback_lines = cx.global::<SettingsGlobal>().0.scrollback_lines;
        self.workspace.begin_waiting_tabs(id, |session, restore| {
            self.shared.send(ClientMessage::Create {
                session: session.clone(),
                cwd: restore.shell_cwd().to_owned(),
                size,
                scrollback_lines,
                resume: restore.resume.clone(),
            });
        });
    }

    pub(super) fn show_active_tab(&mut self, id: PaneId, window: &Window, cx: &mut Context<Self>) {
        let tab = self
            .workspace
            .pane(id)
            .expect("view has a pane")
            .active_tab();
        let session = (tab.state == TabState::Live && self.workspace.pane_visible(id))
            .then(|| tab.session.clone());
        let agent_program = session
            .as_ref()
            .and_then(|session| self.session_info(session))
            .and_then(|info| info.agent_program);
        let view = self.panes.get_mut(&id).expect("pane has a view");
        view.find.switch_session(&tab.session);
        view.terminal.update(cx, |terminal, cx| {
            terminal.show_session(session, agent_program, window, cx)
        });
    }

    pub(super) fn request_active_tab_reveal(&mut self, id: PaneId) {
        self.panes
            .get_mut(&id)
            .expect("pane has a view")
            .reveal_active_tab = true;
    }

    pub(super) fn remove_pane_view(&mut self, id: PaneId, was_floating: bool) {
        self.panes.remove(&id);
        if was_floating {
            self.cancel_floating_drag();
        } else {
            self.cancel_divider_drag();
            self.pane_focus.remove(id);
        }
    }

    pub(super) fn set_font_size(&mut self, font_size: f32, cx: &mut Context<Self>) {
        if !self.workspace.set_font_size(font_size) {
            return;
        }
        let font_size = self.workspace.font_size();
        for pane in self.panes.values() {
            pane.terminal
                .update(cx, |pane, cx| pane.set_font_size(font_size, cx));
        }
        self.save_later();
    }
}
