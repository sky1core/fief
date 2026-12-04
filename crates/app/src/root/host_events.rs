use crate::client::HostEvent;
use fief_core::protocol::{ClientMessage, HostMessage, SessionId, SessionInfo};
use fief_model::workspace::{
    sidebar::{SidebarDropSide, SidebarGroup, SidebarGroupKey, SidebarItem},
    tabs::TabState,
    tabs::has_alert_cleared_on_view,
    tabs::new_session_id,
};
use gpui::{Context, Window};
use std::collections::BTreeMap;

use super::Root;

#[derive(Default)]
pub(super) struct HostSessions {
    sessions: BTreeMap<SessionId, SessionInfo>,
}

impl Root {
    pub(crate) fn session_info(&self, session: &SessionId) -> Option<&SessionInfo> {
        self.host_sessions.sessions.get(session)
    }

    pub(crate) fn has_sessions_without_tabs(&self) -> bool {
        self.host_sessions
            .sessions
            .keys()
            .any(|session| self.workspace.find_session(session).is_none())
    }

    pub(crate) fn sidebar_groups(&self) -> Vec<SidebarGroup<'_>> {
        self.workspace.sidebar_groups(&self.host_sessions.sessions)
    }

    pub(crate) fn toggle_sidebar_group(
        &mut self,
        key: &SidebarGroupKey<'static>,
        cx: &mut Context<Self>,
    ) {
        self.workspace.toggle_sidebar_group(key);
        self.save_later();
        cx.notify();
    }

    pub(crate) fn move_sidebar_item(
        &mut self,
        source: SidebarItem<'_>,
        target: SidebarItem<'_>,
        side: SidebarDropSide,
        cx: &mut Context<Self>,
    ) {
        if self
            .workspace
            .move_sidebar_item(&self.host_sessions.sessions, source, target, side)
        {
            self.save_later();
            cx.notify();
        }
    }

    pub(crate) fn focused_tab_session(&self) -> Option<&SessionId> {
        self.workspace.focused_tab().map(|tab| &tab.session)
    }

    pub(crate) fn focused_live_session(&self) -> Option<&SessionInfo> {
        self.workspace
            .focused_tab()
            .filter(|tab| tab.state == TabState::Live)
            .filter(|_| self.shared.sessions_listed())
            .and_then(|tab| self.session_info(&tab.session))
            .filter(|info| info.exit.is_none())
    }

    pub(super) fn next_waiting_session(&self) -> Option<&SessionId> {
        self.workspace
            .next_waiting_session(&self.host_sessions.sessions)
    }

    pub(super) fn end_session(&mut self, session: &SessionId) {
        if self.shared.connected() {
            self.host_sessions.sessions.remove(session);
            self.remove_sidebar_session(session);
            self.shared.send(ClientMessage::Kill {
                session: session.clone(),
            });
        }
    }

    fn remove_sidebar_session(&mut self, session: &SessionId) {
        if self.workspace.remove_sidebar_session(session) {
            self.save_later();
        }
    }

    pub(super) fn handle_host(
        &mut self,
        event: HostEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let message = match event {
            HostEvent::Message(message) => message,
            HostEvent::Disconnected(reason) => {
                let connection = self.shared.disconnect();
                self.take_host_events();
                if self.handle_quit_disconnect(connection.pid, cx) {
                    return;
                }
                self.show_disconnect(reason);
                self.clipboard.disconnected();
                self.find_requests.clear();
                for view in self.panes.values_mut() {
                    view.find.reset_result();
                    view.terminal
                        .update(cx, |terminal, cx| terminal.reset_attachment(cx));
                }
                self.closing.disconnected();
                cx.notify();
                return;
            }
        };
        if self.quit_state().shutdown_started() {
            match message {
                HostMessage::SessionChanged(info) => self.record_restore(&info),
                HostMessage::FinalSessionInfo(info) => self.record_final_restore(&info),
                HostMessage::ShutdownComplete => self.record_shutdown_outcome(Ok(())),
                HostMessage::ShutdownIncomplete(remaining) => {
                    self.record_shutdown_outcome(Err(remaining));
                }
                _ => {}
            }
            return;
        }
        let sessions_changed = matches!(
            message,
            HostMessage::Sessions(_)
                | HostMessage::SessionChanged(_)
                | HostMessage::SessionRemoved(_)
        );
        match message {
            HostMessage::Hello { .. }
            | HostMessage::Identity { .. }
            | HostMessage::ShutdownRefused
            | HostMessage::ShuttingDown
            | HostMessage::ShutdownComplete
            | HostMessage::ShutdownIncomplete(_) => {}
            HostMessage::QuitPrograms(running) => self.quit_programs_checked(running, window, cx),
            HostMessage::FinalSessionInfo(info) => self.record_restore(&info),
            HostMessage::Sessions(list) => {
                self.withdraw_all_notifications(cx);
                self.host_sessions.sessions = list
                    .into_iter()
                    .map(|info| (info.id.clone(), info))
                    .collect();
                self.closing.retain_sessions(&self.host_sessions.sessions);
                self.workspace
                    .reconcile_sessions(&self.host_sessions.sessions, new_session_id);
                let ids: Vec<_> = self
                    .workspace
                    .panes()
                    .into_iter()
                    .map(|pane| pane.id())
                    .collect();
                self.workspace
                    .refresh_session_restores(&self.host_sessions.sessions);
                self.shared.record_session_list();
                for id in ids {
                    self.show_active_tab(id, window, cx);
                    self.create_waiting_tabs(id, cx);
                }
                self.open_pending_notification_session(window, cx);
                self.save_later();
                self.mark_focused_seen(window);
            }
            HostMessage::SessionChanged(mut info) => {
                let previous = self.host_sessions.sessions.get(&info.id);
                if previous.and_then(|previous| previous.agent_program) != info.agent_program
                    && let Some((pane, _)) = self.workspace.find_session(&info.id)
                    && let Some(view) = self.panes.get(&pane)
                    && view.terminal.read(cx).shows_session(&info.id)
                {
                    view.terminal.update(cx, |terminal, cx| {
                        terminal.set_agent_program(info.agent_program, cx);
                    });
                }
                if info.process.is_some()
                    && previous.is_none_or(|previous| previous.process.is_none())
                    && let Some(cwd) = &info.cwd
                {
                    self.record_recent_folder(cwd, cx);
                }
                self.record_restore(&info);
                if self.shared.sessions_listed()
                    && self.viewed_session(window) == Some(&info.id)
                    && has_alert_cleared_on_view(&info)
                {
                    self.shared.send(ClientMessage::MarkSeen {
                        session: info.id.clone(),
                    });
                    info.status = self
                        .host_sessions
                        .sessions
                        .get(&info.id)
                        .and_then(|previous| previous.status.clone());
                }
                self.update_session_notification(&info, window, cx);
                self.host_sessions.sessions.insert(info.id.clone(), *info);
            }
            HostMessage::SessionRemoved(session) => {
                self.withdraw_removed_session_notification(&session, cx);
                self.host_sessions.sessions.remove(&session);
                self.remove_sidebar_session(&session);
                self.closing.session_removed(&session);
                if let Some((pane, tab)) = self.workspace.find_session(&session) {
                    self.close_tab(pane, tab, window, cx);
                }
            }
            HostMessage::CloseRefused { sessions, running } => {
                self.confirm_close(sessions, running, window, cx);
            }
            HostMessage::Bell { session } => {
                self.play_bell_if_viewed(&session, window, cx);
                return;
            }
            HostMessage::Created { session, result } => {
                if let Some(id) = self.workspace.complete_tab_creation(&session, result) {
                    self.show_active_tab(id, window, cx);
                    self.mark_focused_seen(window);
                }
            }
            HostMessage::Frame(frame) => {
                if let Some(view) = self
                    .panes
                    .values()
                    .find(|view| view.terminal.read(cx).attached_to(&frame.session))
                    && let Err(error) = view
                        .terminal
                        .update(cx, |terminal, cx| terminal.apply_frame(frame, cx))
                {
                    self.notice = Some(error);
                    cx.notify();
                }
                return;
            }
            HostMessage::ClipboardPart { text, last, .. } => {
                self.clipboard.receive_part(&text, last, cx);
            }
            HostMessage::FindResult { session, found } => {
                self.apply_find_result(&session, found, cx);
                return;
            }
            HostMessage::Error {
                session: Some(session),
                message,
            } => {
                self.handle_session_error(session, message, window, cx);
            }
            HostMessage::Error {
                session: None,
                message,
            } => self.notice = Some(message),
        }
        if sessions_changed {
            super::notifications::update_dock_badge(&self.host_sessions.sessions, cx);
        }
        cx.notify();
    }
}
