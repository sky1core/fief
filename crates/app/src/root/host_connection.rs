const QUIT_UNCONFIRMED_NOTICE: &str = "Could not confirm that all sessions ended. \
    If you quit the window now, sessions may still be running.";
use crate::theme::hsla;
use crate::{
    appearance::{GlobalAppearance, theme},
    client::{ConnectError, ConnectHost, HostEvent, HostLink},
    icons::{Icon, icon},
    preferences::SettingsGlobal,
    widgets::{action_button, home_dir},
};
use fief_core::protocol::{ClientMessage, PROTOCOL_VERSION, SessionId, SessionInfo};
use fief_model::{
    connection::{HostConnectStatus, IncompatibleHost},
    labels::quit_program_label,
    quit::QuitState,
};
use gpui::{
    AnyElement, ClickEvent, Context, InteractiveElement, IntoElement, ParentElement, PromptLevel,
    Styled, Task, Window, div, prelude::FluentBuilder, px,
};
use std::time::Duration;

use super::Root;

const HOST_BANNER_MIN_HEIGHT: f32 = 38.0;
const HOST_BANNER_MESSAGE_PADDING: f32 = 4.0;
const RECONNECTED_NOTICE: Duration = Duration::from_secs(1);

pub(super) struct HostConnect {
    connect_host: ConnectHost,
    host_connect_status: HostConnectStatus,
    listener: Option<HostEventListener>,
    sent_focused_session: Option<SessionId>,
}

struct HostEventListener {
    events: async_channel::Receiver<HostEvent>,
    task: Task<()>,
}

impl HostConnect {
    pub(super) fn new(connect_host: ConnectHost) -> Self {
        Self {
            connect_host,
            host_connect_status: HostConnectStatus::Idle,
            listener: None,
            sent_focused_session: None,
        }
    }
}

impl Root {
    pub(super) fn sync_focused_session(&mut self) {
        if !self.shared.connected() {
            return;
        }
        let session = self.focused_tab_session();
        if session != self.connection.sent_focused_session.as_ref() {
            self.connection.sent_focused_session = session.cloned();
            self.shared.send(ClientMessage::SetFocusedSession(
                self.connection.sent_focused_session.clone(),
            ));
        }
    }

    pub(super) fn take_host_events(&mut self) -> Option<async_channel::Receiver<HostEvent>> {
        let HostEventListener { events, task } = self.connection.listener.take()?;
        drop(task);
        Some(events)
    }

    pub(super) fn show_disconnect(&mut self, reason: String) {
        self.connection.host_connect_status = HostConnectStatus::Unreachable(reason);
    }

    pub(super) fn connect(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.begin_host_attempt(cx) {
            self.connect_in_background(None, window, cx);
        }
    }

    fn begin_host_attempt(&mut self, cx: &mut Context<Self>) -> bool {
        if self.quit_state() != QuitState::Idle
            || self.shared.connected()
            || !self.connection.host_connect_status.start()
        {
            return false;
        }
        cx.notify();
        true
    }

    fn connect_in_background(
        &self,
        confirmed: Option<IncompatibleHost>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let appearance = cx.global::<GlobalAppearance>().0;
        let connect_host = self.connection.connect_host.clone();
        let connecting = cx.background_executor().spawn(async move {
            let mut replaced_sessions = Vec::new();
            let connected = connect_host(confirmed, appearance, &mut replaced_sessions);
            (connected, replaced_sessions)
        });
        cx.spawn_in(window, async move |this, cx| {
            let (connected, replaced_sessions) = connecting.await;
            let _ = this.update_in(cx, |root, window, cx| {
                let current = cx.global::<GlobalAppearance>().0;
                if current != appearance
                    && let Ok((connection, _)) = &connected
                {
                    connection.send(ClientMessage::SetAppearance(current));
                }
                root.connected(connected, replaced_sessions, window, cx)
            });
        })
        .detach();
    }

    fn connected(
        &mut self,
        connected: Result<HostLink, ConnectError>,
        replaced_sessions: Vec<SessionInfo>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.quit_state().shutdown_started() {
            return;
        }
        for info in &replaced_sessions {
            self.record_restore(info, cx);
        }
        match connected {
            Ok((connection, events)) => {
                if matches!(
                    self.connection.host_connect_status,
                    HostConnectStatus::InProgress {
                        after_problem: true
                    }
                ) {
                    self.connection.host_connect_status = HostConnectStatus::Reconnected;
                    cx.spawn(async move |this, cx| {
                        cx.background_executor().timer(RECONNECTED_NOTICE).await;
                        let _ = this.update(cx, |root, cx| {
                            if matches!(
                                root.connection.host_connect_status,
                                HostConnectStatus::Reconnected
                            ) {
                                root.connection.host_connect_status = HostConnectStatus::Idle;
                                cx.notify();
                            }
                        });
                    })
                    .detach();
                } else {
                    self.connection.host_connect_status = HostConnectStatus::Idle;
                }
                connection.send(ClientMessage::SetRefreshRates(
                    cx.global::<SettingsGlobal>().0.refresh_rates(),
                ));
                self.connection.sent_focused_session = self.focused_tab_session().cloned();
                connection.send(ClientMessage::SetFocusedSession(
                    self.connection.sent_focused_session.clone(),
                ));
                self.shared.install(connection);
                let incoming = events.clone();
                let task = cx.spawn_in(window, async move |this, cx| {
                    while let Ok(event) = incoming.recv().await {
                        let ready = incoming.len();
                        let stream_open = this.update_in(cx, |root, window, cx| {
                            for event in std::iter::once(event)
                                .chain((0..ready).map_while(|_| incoming.try_recv().ok()))
                            {
                                let disconnected = matches!(event, HostEvent::Disconnected(_));
                                root.handle_host(event, window, cx);
                                if disconnected {
                                    return false;
                                }
                            }
                            true
                        });
                        if !matches!(stream_open, Ok(true)) {
                            return;
                        }
                    }
                });
                self.connection.listener = Some(HostEventListener { events, task });
            }
            Err(ConnectError::Failed(error)) => {
                self.connection.host_connect_status = HostConnectStatus::Unreachable(format!(
                    "Could not connect to the session host: {error}"
                ));
            }
            Err(ConnectError::Incompatible(host)) => {
                self.connection.host_connect_status = HostConnectStatus::Incompatible(host);
            }
        }
        cx.notify();
    }

    fn end_old_host(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let HostConnectStatus::Incompatible(host) = self.connection.host_connect_status else {
            return;
        };
        let answer = window.prompt(
            PromptLevel::Warning,
            "End the sessions from the other host?",
            Some("Their shells and the programs running in them will stop."),
            &["End Sessions", "Cancel"],
            cx,
        );
        cx.spawn_in(window, async move |this, cx| {
            if answer.await != Ok(0) {
                return;
            }
            let _ = this.update_in(cx, |root, window, cx| {
                if matches!(root.connection.host_connect_status, HostConnectStatus::Incompatible(current) if current == host)
                    && root.begin_host_attempt(cx)
                {
                    root.connect_in_background(Some(host), window, cx);
                }
            });
        })
        .detach();
    }

    pub(super) fn render_host_banner(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let theme = theme(cx);
        let quit_window_button = || {
            action_button(
                theme,
                "quit-window".into(),
                "Quit Window Anyway",
                cx.listener(|root, _: &ClickEvent, _, cx| root.finish_quit(cx)),
            )
            .debug_selector(|| "quit-window".into())
            .into_any_element()
        };
        let (message, buttons, problem) =
            match (&self.connection.host_connect_status, self.quit_state()) {
                (_, QuitState::WaitingForChoice(_)) => (
                    QUIT_UNCONFIRMED_NOTICE.into(),
                    vec![
                        action_button(
                            theme,
                            "keep-waiting".into(),
                            "Keep Waiting",
                            cx.listener(|root, _: &ClickEvent, window, cx| {
                                root.keep_waiting_to_quit(window, cx);
                            }),
                        )
                        .debug_selector(|| "keep-waiting".into())
                        .into_any_element(),
                        quit_window_button(),
                    ],
                    true,
                ),
                (_, QuitState::ShutdownIncomplete) => {
                    let Some(remaining) = self.remaining_shutdown_programs() else {
                        unreachable!("incomplete shutdown without a host report");
                    };
                    let count = remaining.len();
                    let programs = if count == 1 { "program" } else { "programs" };
                    let names = remaining
                        .iter()
                        .map(|entry| quit_program_label(entry, home_dir(cx)))
                        .collect::<Vec<_>>()
                        .join(", ");
                    (
                        format!(
                            "Could not end {count} {programs}: {names}. They are still running."
                        ),
                        vec![quit_window_button()],
                        true,
                    )
                }
                (_, QuitState::SaveFailed) => (
                    format!("Could not save the layout: {}", self.quit_save_error()),
                    vec![
                        action_button(
                            theme,
                            "retry-layout-save".into(),
                            "Retry",
                            cx.listener(|root, _: &ClickEvent, _, cx| {
                                root.respond_to_quit_save_failure(true, cx);
                            }),
                        )
                        .debug_selector(|| "retry-layout-save".into())
                        .into_any_element(),
                        action_button(
                            theme,
                            "quit-without-saving".into(),
                            "Quit Without Saving",
                            cx.listener(|root, _: &ClickEvent, _, cx| {
                                root.respond_to_quit_save_failure(false, cx);
                            }),
                        )
                        .debug_selector(|| "quit-without-saving".into())
                        .into_any_element(),
                    ],
                    true,
                ),
                (status, QuitState::Idle) => match status {
                    HostConnectStatus::Idle
                    | HostConnectStatus::InProgress {
                        after_problem: false,
                    } => return None,
                    HostConnectStatus::InProgress {
                        after_problem: true,
                    } => ("Connecting to the session host…".into(), vec![], false),
                    HostConnectStatus::Reconnected => {
                        ("Connected to the session host.".into(), vec![], false)
                    }
                    HostConnectStatus::Unreachable(error) => (
                        error.clone(),
                        vec![
                            action_button(
                                theme,
                                "reconnect".into(),
                                "Reconnect",
                                cx.listener(|root, _: &ClickEvent, window, cx| {
                                    root.connect(window, cx)
                                }),
                            )
                            .into_any_element(),
                        ],
                        true,
                    ),
                    HostConnectStatus::Incompatible(host) => (
                        match host {
                            IncompatibleHost::Version { version, .. } => format!(
                                "A host from another version of Fief is running \
                         (protocol {version}; this app uses {PROTOCOL_VERSION})."
                            ),
                            IncompatibleHost::Build { .. } => {
                                "A host from another build of Fief is running.".into()
                            }
                        },
                        vec![
                            action_button(
                                theme,
                                "end-old-host".into(),
                                "End Old Sessions…",
                                cx.listener(|root, _: &ClickEvent, window, cx| {
                                    root.end_old_host(window, cx)
                                }),
                            )
                            .into_any_element(),
                        ],
                        true,
                    ),
                },
                _ => return None,
            };
        Some(
            div()
                .flex()
                .items_start()
                .gap_3()
                .px_3()
                .py_1()
                .min_h(px(HOST_BANNER_MIN_HEIGHT))
                .flex_shrink_0()
                .bg(hsla(if problem {
                    theme.error_surface
                } else {
                    theme.notice_surface
                }))
                .text_size(px(13.))
                .text_color(hsla(theme.text))
                .when(problem, |banner| {
                    banner.child(div().pt(px(HOST_BANNER_MESSAGE_PADDING)).child(icon(
                        Icon::Alert,
                        px(16.),
                        theme.error,
                    )))
                })
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .py(px(HOST_BANNER_MESSAGE_PADDING))
                        .child(message),
                )
                .children(buttons)
                .into_any_element(),
        )
    }
}
