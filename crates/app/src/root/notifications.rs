use crate::{platform, widgets::home_dir};
use fief_core::protocol::{ClientMessage, SessionId, SessionInfo};
use fief_model::{
    notify::{alert_change, notification_text},
    workspace::{tabs::TabState, tabs::has_alert_cleared_on_view},
};
use gpui::{App, Context, Task, Window};
use std::time::Duration;

use super::Root;
use crate::preferences::SettingsGlobal;

#[derive(Default)]
pub(super) struct Notifications {
    deferred_notification_posts: Vec<SessionId>,
    post_timer: Option<Task<()>>,
    pending_notification_session: Option<SessionId>,
}

impl Root {
    pub(super) fn play_bell_if_viewed(&self, session: &SessionId, window: &Window, cx: &App) {
        if cx.global::<SettingsGlobal>().0.audible_bell
            && self.viewed_session(window) == Some(session)
        {
            window.play_system_bell();
        }
    }

    pub(super) fn open_notification_session(
        &mut self,
        session: SessionId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.shared.sessions_listed() || self.workspace.find_session(&session).is_some() {
            self.notifications.pending_notification_session = None;
            self.select_session(session, window, cx);
        } else {
            self.notifications.pending_notification_session = Some(session);
        }
    }

    pub(super) fn open_pending_notification_session(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(session) = self.notifications.pending_notification_session.take() {
            self.select_session(session, window, cx);
        }
    }

    pub(super) fn withdraw_all_notifications(&mut self, cx: &App) {
        self.notifications.deferred_notification_posts.clear();
        self.notifications.post_timer = None;
        platform::get(cx).withdraw_all_notifications();
    }

    pub(super) fn withdraw_removed_session_notification(&mut self, session: &SessionId, cx: &App) {
        self.cancel_notification_post(session);
        platform::get(cx).withdraw_notification(session);
    }

    pub(super) fn update_session_notification(
        &mut self,
        info: &SessionInfo,
        window: &Window,
        cx: &Context<Self>,
    ) {
        let change = alert_change(
            self.session_info(&info.id),
            info,
            self.viewed_session(window),
        );
        if change.withdraw || change.post {
            self.cancel_notification_post(&info.id);
        }
        if change.withdraw
            && (!change.post || platform::get(cx).notification_post_delay().is_some())
        {
            platform::get(cx).withdraw_notification(&info.id);
        }
        if change.post {
            if let Some(delay) = platform::get(cx).notification_post_delay() {
                self.defer_notification_post(info.id.clone(), delay, window, cx);
            } else {
                self.post_session_notification(info, cx);
            }
        }
    }

    fn post_session_notification(&self, info: &SessionInfo, cx: &App) {
        let (cwd, name) = match self
            .workspace
            .tabs()
            .find(|(_, tab)| tab.session == info.id)
        {
            Some((_, tab)) => (
                tab.restore.as_ref().map(|restore| restore.cwd.as_path()),
                tab.name.as_deref(),
            ),
            None => (info.cwd.as_deref(), None),
        };
        if let Some((title, body)) = notification_text(info, cwd, name, home_dir(cx)) {
            platform::get(cx).post_notification(&info.id, &title, &body);
        }
    }

    fn cancel_notification_post(&mut self, session: &SessionId) {
        self.notifications
            .deferred_notification_posts
            .retain(|pending| pending != session);
        if self.notifications.deferred_notification_posts.is_empty() {
            self.notifications.post_timer = None;
        }
    }

    fn defer_notification_post(
        &mut self,
        session: SessionId,
        mut delay: Duration,
        window: &Window,
        cx: &Context<Self>,
    ) {
        self.notifications.deferred_notification_posts.push(session);
        if self.notifications.post_timer.is_some() {
            return;
        }
        self.notifications.post_timer = Some(cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor().timer(delay).await;
                let next_delay = this.update_in(cx, |root, window, cx| {
                    if let Some(delay) = platform::get(cx).notification_post_delay() {
                        return Some(delay);
                    }
                    if let Some(task) = root.notifications.post_timer.take() {
                        task.detach();
                    }
                    for session in
                        std::mem::take(&mut root.notifications.deferred_notification_posts)
                    {
                        if let Some(info) = root.session_info(&session)
                            && alert_change(None, info, root.viewed_session(window)).post
                        {
                            root.post_session_notification(info, cx);
                        }
                    }
                    None
                });
                match next_delay {
                    Ok(Some(remaining)) => delay = remaining,
                    _ => break,
                }
            }
        }));
    }

    pub(super) fn viewed_session(&self, window: &Window) -> Option<&SessionId> {
        if window.is_window_active()
            && let Some(tab) = self.workspace.focused_tab()
            && tab.state == TabState::Live
        {
            Some(&tab.session)
        } else {
            None
        }
    }

    pub(super) fn mark_focused_seen(&self, window: &Window) {
        if self.shared.sessions_listed()
            && let Some(session) = self.viewed_session(window)
            && self
                .session_info(session)
                .is_some_and(has_alert_cleared_on_view)
        {
            self.shared.send(ClientMessage::MarkSeen {
                session: session.clone(),
            });
        }
    }

    pub(super) fn jump_to_next_waiting_session(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(session) = self.next_waiting_session() {
            self.select_session(session.clone(), window, cx);
        }
    }
}
