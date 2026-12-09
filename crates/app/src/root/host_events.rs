use crate::client::HostEvent;
use fief_core::protocol::{ClientMessage, HostMessage, SessionId, SessionInfo};
use fief_model::workspace::{
    sidebar::{SidebarDropSide, SidebarGroup, SidebarGroupKey, SidebarItem},
    tabs::TabState,
    tabs::has_alert_cleared_on_view,
    tabs::new_session_id,
};
use fief_model::{
    keep_awake::KeepAwake,
    labels::{badge, program_title},
    notify::{badge_count, has_dock_badge, notification_fields_changed},
};
use gpui::{App, Context, Window};
use std::collections::BTreeMap;

use super::Root;

pub(super) struct HostSessions {
    sessions: BTreeMap<SessionId, SessionInfo>,
    dock_count: usize,
    keep_awake: KeepAwake,
}

impl HostSessions {
    pub(super) fn new(keep_awake_enabled: bool) -> Self {
        Self {
            sessions: BTreeMap::new(),
            dock_count: 0,
            keep_awake: KeepAwake::new(keep_awake_enabled),
        }
    }

    pub(super) fn set_keep_awake_enabled(&mut self, enabled: bool, cx: &App) {
        apply_keep_awake(self.keep_awake.set_enabled(enabled), cx);
    }

    pub(super) fn clear_working_sessions(&mut self, cx: &App) {
        apply_keep_awake(self.keep_awake.replace_sessions([]), cx);
    }

    fn update_reported_status(&mut self, info: &SessionInfo, cx: &App) {
        apply_keep_awake(self.keep_awake.update_session(&info.id, info.working), cx);
    }

    fn remove_working_session(&mut self, session: &SessionId, cx: &App) {
        apply_keep_awake(self.keep_awake.remove_session(session), cx);
    }

    fn update_dock(&mut self, count: usize, cx: &App) {
        if self.dock_count != count {
            self.dock_count = count;
            crate::platform::get(cx).set_badge_count(count);
        }
    }

    fn replace(&mut self, list: Vec<SessionInfo>, cx: &App) {
        self.sessions = list
            .into_iter()
            .map(|info| (info.id.clone(), info))
            .collect();
        self.update_dock(badge_count(&self.sessions), cx);
        apply_keep_awake(self.keep_awake.replace_sessions(self.sessions.values()), cx);
    }

    fn insert(&mut self, info: SessionInfo, cx: &App) {
        let added = has_dock_badge(&info);
        let old = self.sessions.insert(info.id.clone(), info);
        let removed = old.as_ref().is_some_and(has_dock_badge);
        self.update_dock(
            self.dock_count + usize::from(added) - usize::from(removed),
            cx,
        );
    }

    fn remove(&mut self, session: &SessionId, cx: &App) {
        self.remove_working_session(session, cx);
        if self
            .sessions
            .remove(session)
            .as_ref()
            .is_some_and(has_dock_badge)
        {
            self.update_dock(self.dock_count - 1, cx);
        }
    }
}

fn apply_keep_awake(transition: Option<bool>, cx: &App) {
    if let Some(active) = transition {
        crate::platform::get(cx).set_keep_awake(active);
    }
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
        self.save_later(cx);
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
            self.save_later(cx);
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

    pub(super) fn end_session(&mut self, session: &SessionId, cx: &mut Context<Self>) {
        if self.shared.connected() {
            self.host_sessions.remove(session, cx);
            self.remove_sidebar_session(session, cx);
            self.shared.send(ClientMessage::Kill {
                session: session.clone(),
            });
        }
    }

    fn remove_sidebar_session(&mut self, session: &SessionId, cx: &mut Context<Self>) {
        if self.workspace.remove_sidebar_session(session) {
            self.save_later(cx);
        }
    }

    fn session_display_changed(&self, info: &SessionInfo) -> bool {
        let Some(previous) = self.session_info(&info.id) else {
            return true;
        };
        if previous == info {
            return false;
        }
        previous.cwd != info.cwd
            || previous.git != info.git
            || previous.agent_place != info.agent_place
            || previous.agent_program != info.agent_program
            || previous.agent_session_id.is_some() != info.agent_session_id.is_some()
            || previous.process != info.process
            || previous.shell != info.shell
            || previous.exit != info.exit
            || (previous.status != info.status && badge(previous) != badge(info))
            || ((previous.title != info.title || previous.status != info.status)
                && program_title(previous) != program_title(info))
            || (self
                .focused_live_session()
                .is_some_and(|focused| focused.id == info.id)
                && super::status_line::agent_display_changed(
                    previous.agent.as_ref(),
                    info.agent.as_ref(),
                ))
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
                self.host_sessions.clear_working_sessions(cx);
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
                HostMessage::SessionChanged(info) => {
                    self.host_sessions.update_reported_status(&info, cx);
                    self.record_restore(&info, cx);
                }
                HostMessage::FinalSessionInfo(info) => self.record_final_restore(&info, cx),
                HostMessage::SessionRemoved(session) => {
                    self.host_sessions.remove_working_session(&session, cx);
                }
                HostMessage::ShutdownComplete => {
                    self.host_sessions.clear_working_sessions(cx);
                    self.record_shutdown_outcome(Ok(()));
                }
                HostMessage::ShutdownIncomplete(remaining) => {
                    self.record_shutdown_outcome(Err(remaining));
                }
                _ => {}
            }
            return;
        }
        match message {
            HostMessage::Hello { .. }
            | HostMessage::Identity { .. }
            | HostMessage::ShutdownRefused
            | HostMessage::ShuttingDown
            | HostMessage::ShutdownComplete
            | HostMessage::ShutdownIncomplete(_) => {}
            HostMessage::QuitPrograms(running) => self.quit_programs_checked(running, window, cx),
            HostMessage::FinalSessionInfo(info) => {
                if self.record_restore(&info, cx) {
                    cx.notify();
                }
                return;
            }
            HostMessage::Sessions(list) => {
                self.withdraw_all_notifications(cx);
                self.host_sessions.replace(list, cx);
                self.closing.retain_sessions(&self.host_sessions.sessions);
                self.workspace
                    .reconcile_sessions(&self.host_sessions.sessions, new_session_id);
                self.sync_focused_session();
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
                self.save_later(cx);
                self.mark_focused_seen(window);
            }
            HostMessage::SessionChanged(mut info) => {
                self.host_sessions.update_reported_status(&info, cx);
                let previous = self.host_sessions.sessions.get(&info.id);
                if previous.and_then(|previous| previous.agent_program) != info.agent_program
                    && let Some(pane) = self.shown_sessions.get(&info.id)
                    && let Some(view) = self.panes.get(pane)
                {
                    view.terminal.update(cx, |terminal, cx| {
                        terminal.set_agent_program(info.agent_program, cx);
                    });
                }
                let restore_changed = previous.is_none_or(|previous| {
                    previous.cwd != info.cwd || previous.resume != info.resume
                });
                if info.process.is_some()
                    && previous.is_none_or(|previous| previous.process.is_none())
                    && let Some(cwd) = &info.cwd
                {
                    self.record_recent_folder(cwd, cx);
                }
                let folder_changed = restore_changed && self.record_restore(&info, cx);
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
                let display_changed = folder_changed || self.session_display_changed(&info);
                if notification_fields_changed(self.session_info(&info.id), &info) {
                    self.update_session_notification(&info, window, cx);
                }
                self.host_sessions.insert(*info, cx);
                if display_changed {
                    self.close_context_menu_if_target_missing(window, cx);
                    cx.notify();
                }
                return;
            }
            HostMessage::SessionRemoved(session) => {
                self.withdraw_removed_session_notification(&session, cx);
                self.shared.forget_session(&session);
                self.host_sessions.remove(&session, cx);
                self.remove_sidebar_session(&session, cx);
                self.closing.session_removed(&session);
                if let Some((pane, tab)) = self.workspace.find_session(&session) {
                    self.close_tab(pane, tab, window, cx);
                } else {
                    self.close_context_menu_if_target_missing(window, cx);
                }
            }
            HostMessage::CloseRefused { sessions, running } => {
                self.confirm_close(sessions, running, window, cx);
            }
            HostMessage::Bell { session } => {
                self.play_bell_if_viewed(&session, window, cx);
                return;
            }
            HostMessage::FramesAttached { session, request } => {
                if let Some(&id) = self.shown_sessions.get(&session) {
                    self.panes[&id].terminal.update(cx, |terminal, _| {
                        terminal.frames_attached(&session, request);
                    });
                }
                return;
            }
            HostMessage::FramesPaused { session, request } => {
                if let Some(&id) = self.shown_sessions.get(&session) {
                    self.panes[&id].terminal.update(cx, |terminal, _| {
                        terminal.frames_paused(&session, request);
                    });
                }
                return;
            }
            HostMessage::Created { session, result } => {
                if let Some(id) = self.workspace.complete_tab_creation(&session, result) {
                    self.show_active_tab(id, window, cx);
                    self.mark_focused_seen(window);
                }
            }
            HostMessage::Frame(frame) => {
                let Some(&id) = self.shown_sessions.get(&frame.session) else {
                    return;
                };
                let view = &self.panes[&id];
                if !view.terminal.read(cx).accepts_frame(&frame) {
                    return;
                }
                let menu = self.pane_menu_controls(id, cx);
                match view.terminal.update(cx, |terminal, cx| {
                    terminal.apply_frame(
                        frame,
                        |session| self.session_path_syntax(session),
                        window,
                        cx,
                    )
                }) {
                    Err(error) => {
                        self.notice = Some(error);
                        cx.notify();
                    }
                    Ok(()) if menu.is_some() && menu != self.pane_menu_controls(id, cx) => {
                        cx.notify();
                    }
                    Ok(()) => {}
                }
                return;
            }
            HostMessage::ClipboardPart { text, last, .. } => {
                self.clipboard.receive_part(&text, last, cx);
                return;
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
        cx.notify();
    }
}
