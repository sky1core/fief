use super::Root;
use crate::widgets::home_dir;
use fief_core::protocol::SessionInfo;
use fief_core::protocol::{ClientMessage, RunningProgram, SessionId};
use fief_model::close::PendingCloses;
use fief_model::{
    close::CloseOrigin,
    labels::folder_label,
    workspace::{tabs::PaneId, tabs::TabId, tabs::TabState},
};
use gpui::{Context, PromptLevel, Window};
use std::collections::BTreeMap;
use std::collections::HashSet;

#[derive(Default)]
pub(super) struct CloseRequests(PendingCloses);

impl CloseRequests {
    pub(super) fn contains(&self, session: &SessionId) -> bool {
        self.0.contains(session)
    }

    pub(super) fn disconnected(&mut self) {
        self.0.disconnected();
    }

    pub(super) fn retain_sessions(&mut self, sessions: &BTreeMap<SessionId, SessionInfo>) {
        self.0
            .retain_requests_for(|session| sessions.contains_key(session));
    }

    pub(super) fn session_removed(&mut self, session: &SessionId) {
        self.0.session_removed(session);
    }
}

impl Root {
    pub(super) fn handle_session_error(
        &mut self,
        session: SessionId,
        message: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let showing = self.workspace.find_session(&session);
        if let Some(CloseOrigin::Tab(requested)) = self.closing.0.take_request(&session)
            && let Some((pane, tab)) = showing
            && requested == tab
        {
            self.close_tab(pane, tab, window, cx);
        } else if showing.is_some() || self.closing.0.contains(&session) {
            self.notice = Some(message);
        }
    }

    pub(crate) fn request_close_tab(
        &mut self,
        pane: PaneId,
        id: TabId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.request_close_tabs(pane, [id], window, cx);
    }

    pub(super) fn request_close_pane_tabs(
        &mut self,
        pane: PaneId,
        keep: Option<TabId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(view) = self.workspace.pane(pane) {
            let tabs: Vec<_> = view
                .tabs()
                .iter()
                .map(|tab| tab.id())
                .filter(|&id| Some(id) != keep)
                .collect();
            self.request_close_tabs(pane, tabs, window, cx);
        }
    }

    fn request_close_tabs(
        &mut self,
        pane: PaneId,
        tabs: impl IntoIterator<Item = TabId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(view) = self.workspace.pane(pane) else {
            return;
        };
        let connected = self.shared.connected();
        let tabs: Vec<_> = tabs
            .into_iter()
            .filter_map(|id| view.tabs().iter().find(|tab| tab.id() == id))
            .map(|tab| {
                let has_shell =
                    connected && matches!(tab.state, TabState::Live | TabState::Creating);
                (tab.id(), tab.session.clone(), has_shell)
            })
            .collect();
        if tabs
            .iter()
            .any(|(_, session, _)| self.closing.0.contains(session))
        {
            return;
        }
        let mut sessions = Vec::new();
        for (id, session, has_shell) in tabs {
            if !has_shell {
                self.close_tab(pane, id, window, cx);
            } else if self.closing.0.request(&session, CloseOrigin::Tab(id)) {
                sessions.push(session);
            }
        }
        if !sessions.is_empty() {
            self.shared.send(ClientMessage::Close { sessions });
        }
    }

    pub(super) fn confirm_close(
        &mut self,
        sessions: Vec<SessionId>,
        running: Vec<RunningProgram>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let pending_panes: Vec<_> = sessions
            .iter()
            .filter(|session| self.closing.contains(session))
            .filter_map(|session| self.workspace.find_session(session))
            .filter_map(|(pane, tab)| (self.pane(pane).active_id() == tab).then_some(pane))
            .collect();
        let confirmed = self.closing.0.begin_confirmations(sessions, |session| {
            self.workspace.find_session(session).map(|(_, tab)| tab)
        });
        for pane in pending_panes {
            if !self.closing.contains(&self.pane(pane).active_tab().session) {
                self.show_active_tab(pane, window, cx);
            }
        }
        let (title, detail, button) = match confirmed.as_slice() {
            [] => return,
            [(session, origin)]
                if let Some(running) =
                    running.iter().find(|running| running.session == *session) =>
            {
                let program = &running.program;
                let (title, detail) = match origin {
                    CloseOrigin::Tab(_) => (
                        format!("{program} is running in this tab."),
                        "Closing the tab ends it.".into(),
                    ),
                    CloseOrigin::Session => {
                        let cwd = self
                            .session_info(session)
                            .and_then(|info| info.cwd.as_deref());
                        let title = match cwd {
                            Some(cwd) => {
                                format!("End the session in {}?", folder_label(cwd, home_dir(cx)))
                            }
                            None => "End this session?".into(),
                        };
                        (
                            title,
                            format!("{program} is still running and will be stopped."),
                        )
                    }
                };
                (title, detail, "End Session")
            }
            _ => {
                let mut seen = HashSet::new();
                let programs = running
                    .iter()
                    .map(|running| running.program.as_str())
                    .filter(|&program| seen.insert(program))
                    .collect::<Vec<_>>()
                    .join(", ");
                (
                    format!("Close {} tabs?", confirmed.len()),
                    format!("Still running: {programs}. Closing the tabs ends these programs."),
                    "Close Tabs",
                )
            }
        };
        let answer = window.prompt(
            PromptLevel::Warning,
            &title,
            Some(&detail),
            &[button, "Cancel"],
            cx,
        );
        cx.spawn_in(window, async move |this, cx| {
            let choice = answer.await;
            let _ = this.update_in(cx, |root, window, cx| {
                for (session, origin) in confirmed {
                    if !root.closing.0.finish_confirmation(&session, origin) {
                        continue;
                    }
                    if choice != Ok(0) {
                        if let CloseOrigin::Tab(tab) = origin
                            && let Some((pane, current_tab)) = root.workspace.find_session(&session)
                            && current_tab == tab
                            && root.pane(pane).active_id() == tab
                        {
                            root.show_active_tab(pane, window, cx);
                        }
                        continue;
                    }
                    match origin {
                        CloseOrigin::Tab(tab) => {
                            if let Some((pane, current_tab)) = root.workspace.find_session(&session)
                                && current_tab == tab
                            {
                                root.end_session(&session, cx);
                                root.close_tab(pane, tab, window, cx);
                            }
                        }
                        CloseOrigin::Session => {
                            root.end_session(&session, cx);
                            cx.notify();
                        }
                    }
                }
            });
        })
        .detach();
    }

    pub(crate) fn request_close_session(
        &mut self,
        session: SessionId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some((pane, tab)) = self.workspace.find_session(&session) {
            self.request_close_tab(pane, tab, window, cx);
        } else if self.shared.connected() && self.closing.0.request(&session, CloseOrigin::Session)
        {
            self.shared.send(ClientMessage::Close {
                sessions: vec![session],
            });
        }
    }
}
