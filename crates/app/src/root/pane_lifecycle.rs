use super::find::FindSlot;
use super::render::RootRegionView;
use crate::geometry::FLOATING_INNER_RADIUS;
use crate::{
    preferences::SettingsGlobal,
    terminal_view::{Content, PaneEvent, TerminalPane},
};
use fief_core::protocol::ClientMessage;
use fief_model::{
    quit::QuitState,
    workspace::tabs::{Pane, PaneId, Tab},
};
use gpui::{App, AppContext, Context, Entity, FocusHandle, Focusable, ScrollHandle, Window, px};

use super::{PaneView, Root, RootRegion};

impl Root {
    pub(super) fn sync_terminal_visibility(&self, window: &Window, cx: &mut Context<Self>) {
        for (&id, pane) in &self.panes {
            let visible = self.pane_is_visible(id);
            pane.terminal.update(cx, |terminal, cx| {
                if visible
                    && !terminal.is_visible()
                    && self.closing.contains(&self.pane(id).active_tab().session)
                {
                    return;
                }
                terminal.set_visible(visible, window, cx);
            });
        }
    }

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

    pub(crate) fn pane_tab_bar(&self, id: PaneId, cx: &App) -> impl gpui::IntoElement {
        use gpui::{IntoElement, Styled};
        let view = self.panes[&id].tab_bar.clone();
        if view.read(cx).animated_tabs() {
            return view.into_any_element();
        }
        view.cached(
            gpui::div()
                .w_full()
                .h(px(crate::geometry::TAB_BAR_HEIGHT))
                .flex_shrink_0()
                .style()
                .clone(),
        )
        .into_any_element()
    }

    pub(crate) fn pane_controls(&self, id: PaneId) -> Option<impl gpui::IntoElement> {
        use gpui::Styled;
        let view = self.panes[&id].controls.clone()?;
        let size = crate::pane_view::pane_controls_size();
        Some(
            view.cached(
                gpui::div()
                    .w(size.width)
                    .h(size.height)
                    .flex_shrink_0()
                    .style()
                    .clone(),
            ),
        )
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
        let content = self.tab_content(tab);
        let session = content.session().cloned();
        let visible = self.pane_is_visible(id);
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
                content,
                font_size,
                occluding_bounds,
                bottom_radius,
                window,
                cx,
            );
            terminal.set_visible(visible, window, cx);
            terminal.set_agent_program(agent_program, cx);
            terminal
        });
        let subscription = cx.subscribe_in(
            &terminal,
            window,
            move |root, _terminal, event: &PaneEvent, window, cx| match event {
                PaneEvent::Focused => root.pane_did_focus(id, window, cx),
                PaneEvent::GridMeasured => root.create_waiting_tabs(id, cx),
                PaneEvent::LinkMenu {
                    target,
                    row_top,
                    row_height,
                } => root.open_link_menu(id, target.clone(), *row_top, *row_height, window, cx),
            },
        );
        if let Some(session) = &session {
            self.shown_sessions.insert(session.clone(), id);
        }
        self.panes.insert(
            id,
            PaneView {
                terminal,
                shown_session: session,
                tab_bar: RootRegionView::new(RootRegion::TabBar(id), cx),
                controls: (!floating)
                    .then(|| RootRegionView::new(RootRegion::PaneControls(id), cx)),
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
        let content = self.tab_content(tab);
        let session = content.session().cloned();
        let visible = self.pane_is_visible(id);
        let agent_program = session
            .as_ref()
            .and_then(|session| self.session_info(session))
            .and_then(|info| info.agent_program);
        let view = self.panes.get_mut(&id).expect("pane has a view");
        if view.shown_session != session {
            if let Some(previous) = &view.shown_session
                && self.shown_sessions.get(previous) == Some(&id)
            {
                self.shown_sessions.remove(previous);
            }
            if let Some(session) = &session {
                self.shown_sessions.insert(session.clone(), id);
            }
            view.shown_session = session.clone();
        }
        view.find.switch_session(&tab.session);
        view.terminal.update(cx, |terminal, cx| {
            terminal.set_visible(visible, window, cx);
            terminal.show_content(content, agent_program, window, cx);
        });
    }

    fn tab_content(&self, tab: &Tab) -> Content {
        if self.closing.contains(&tab.session) {
            Content::Empty
        } else {
            Content::for_tab(tab)
        }
    }

    pub(super) fn request_active_tab_reveal(&mut self, id: PaneId) {
        self.panes
            .get_mut(&id)
            .expect("pane has a view")
            .reveal_active_tab = true;
    }

    pub(super) fn remove_pane_view(&mut self, id: PaneId, was_floating: bool) {
        if let Some(view) = self.panes.remove(&id)
            && let Some(session) = &view.shown_session
            && self.shown_sessions.get(session) == Some(&id)
        {
            self.shown_sessions.remove(session);
        }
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
        self.save_later(cx);
    }
}
