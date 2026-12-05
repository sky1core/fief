use crate::{
    client::{self, HostChannel, HostEvent},
    widgets::home_dir,
    workspace_saver,
};
use fief_core::protocol::{ClientMessage, HostMessage, QuitProgram, SessionId, SessionInfo};
use fief_model::{
    labels::quit_program_label,
    quit::{QuitPhase, QuitState},
    workspace::tabs::TabState,
};
use gpui::{Context, PromptLevel, Task, WeakFocusHandle, Window};
use std::{
    cell::Cell,
    collections::HashSet,
    future::poll_fn,
    io,
    pin::pin,
    rc::Rc,
    task::Poll,
    time::{Duration, Instant},
};

use super::Root;

const QUIT_PROGRAM_LIST_LIMIT: usize = 6;
const HOST_EXIT_CHECK_INTERVAL: Duration = Duration::from_millis(100);
const SYSTEM_QUIT_SAVE_BUDGET: Duration = Duration::from_millis(50);

#[derive(Default)]
pub(super) struct QuitFlow {
    phase: Rc<Cell<QuitState>>,
    quit_programs: Option<Vec<QuitProgram>>,
    shutdown_written: Option<async_channel::Receiver<io::Result<()>>>,
    shutdown_outcome: Option<Result<(), Vec<QuitProgram>>>,
    final_sessions: HashSet<SessionId>,
    focus_before_quit: Option<WeakFocusHandle>,
    shutdown_timer: Option<Task<()>>,
    host_exit_watch: Option<Task<()>>,
    save_error: Option<io::Error>,
}

impl QuitFlow {
    pub(super) fn channel(&self) -> HostChannel {
        let phase = self.phase.clone();
        HostChannel::new(Box::new(move |message| {
            phase.get().permits_message(message)
        }))
    }
}

impl Root {
    pub(super) fn quit_state(&self) -> QuitState {
        self.quit.phase.get()
    }

    pub(super) fn remaining_shutdown_programs(&self) -> Option<&[QuitProgram]> {
        self.quit
            .shutdown_outcome
            .as_ref()?
            .as_ref()
            .err()
            .map(Vec::as_slice)
    }

    pub(super) fn record_final_restore(&mut self, info: &SessionInfo, cx: &mut Context<Self>) {
        self.quit.final_sessions.insert(info.id.clone());
        self.record_restore(info, cx);
    }

    pub(super) fn record_shutdown_outcome(&mut self, outcome: Result<(), Vec<QuitProgram>>) {
        self.quit.shutdown_outcome = Some(outcome);
    }

    pub(super) fn handle_quit_disconnect(
        &mut self,
        pid: libc::pid_t,
        cx: &mut Context<Self>,
    ) -> bool {
        let quit = self.quit_state();
        let next = quit.host_disconnected(
            pid,
            self.quit.shutdown_outcome.as_ref(),
            client::host_has_exited(pid),
        );
        if next == quit {
            return false;
        }
        self.quit.shutdown_timer.take();
        if next == QuitState::Saving {
            self.finish_quit(cx);
        } else {
            self.quit.phase.set(next);
            if next == QuitState::ShutdownIncomplete {
                let saved = self.request_layout_save();
                cx.background_executor()
                    .spawn(Self::log_layout_save(saved))
                    .detach();
            }
            cx.notify();
        }
        true
    }

    pub(crate) fn request_quit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let current = self.quit_state();
        let next = current.requested(self.shared.connected(), cx.background_executor().now());
        if next == current {
            return;
        }
        self.quit.phase.set(next);
        if let QuitState::InProgress(QuitPhase::CheckingPrograms, deadline) = next {
            self.close_context_menu(window, cx);
            self.quit.focus_before_quit = window.focused(cx).map(|focus| focus.downgrade());
            window.focus(&self.focus, cx);
            self.start_quit_timer(deadline, cx);
            self.shared.send(ClientMessage::CheckQuit);
        } else {
            self.finish_quit(cx);
        }
    }

    pub(super) fn quit_programs_checked(
        &mut self,
        running: Vec<QuitProgram>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.quit_state().phase() == Some(QuitPhase::CheckingPrograms) {
            self.quit.quit_programs = Some(running);
            self.advance_quit_after_program_check(window, cx);
        }
    }

    fn advance_quit_after_program_check(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let now = cx.background_executor().now();
        let current = self.expire_quit(now, cx);
        let Some(running) = &self.quit.quit_programs else {
            return;
        };
        let next = current.programs_checked(!running.is_empty(), now);
        match next {
            QuitState::Confirming => {
                let running = self.quit.quit_programs.take().expect("programs checked");
                self.quit.shutdown_timer.take();
                self.quit.phase.set(next);
                self.prompt_to_quit(&running, window, cx);
                cx.notify();
            }
            QuitState::InProgress(QuitPhase::StoppingHost, deadline) => {
                self.quit.quit_programs.take();
                self.quit.phase.set(next);
                self.start_host_shutdown(deadline, cx);
            }
            _ => {}
        }
    }

    fn prompt_to_quit(&self, running: &[QuitProgram], window: &mut Window, cx: &mut Context<Self>) {
        let title = match running.len() {
            1 => "1 program is still running. Quit Fief?".into(),
            count => format!("{count} programs are still running. Quit Fief?"),
        };
        let mut lines = vec!["Quitting ends all sessions.".to_owned()];
        lines.extend(
            running
                .iter()
                .take(QUIT_PROGRAM_LIST_LIMIT)
                .map(|entry| quit_program_label(entry, home_dir(cx))),
        );
        if running.len() > QUIT_PROGRAM_LIST_LIMIT {
            lines.push(format!(
                "and {} more",
                running.len() - QUIT_PROGRAM_LIST_LIMIT
            ));
        }
        let answer = window.prompt(
            PromptLevel::Warning,
            &title,
            Some(&lines.join("\n")),
            &["Quit", "Cancel"],
            cx,
        );
        cx.spawn_in(window, async move |this, cx| {
            let approved = answer.await == Ok(0);
            let _ = this.update_in(cx, |root, window, cx| {
                root.respond_to_quit_confirmation(approved, window, cx);
            });
        })
        .detach();
    }

    fn respond_to_quit_confirmation(
        &mut self,
        approved: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let current = self.quit_state();
        let next = current.confirmation_finished(
            approved,
            self.shared.connected(),
            cx.background_executor().now(),
        );
        if next == current {
            return;
        }
        self.quit.phase.set(next);
        match next {
            QuitState::Idle => {
                let focus_before_quit = self
                    .quit
                    .focus_before_quit
                    .take()
                    .and_then(|focus| focus.upgrade());
                if let Some(focus) = focus_before_quit {
                    window.focus(&focus, cx);
                } else if let Some(pane) = self.workspace.focused() {
                    self.focus_pane(pane, window, cx);
                } else {
                    window.focus(&self.focus, cx);
                }
                let panes: Vec<_> = self.panes.keys().copied().collect();
                for id in panes {
                    self.create_waiting_tabs(id, cx);
                }
            }
            QuitState::InProgress(QuitPhase::StoppingHost, deadline) => {
                self.start_host_shutdown(deadline, cx);
            }
            QuitState::Saving => self.finish_quit(cx),
            _ => {}
        }
        cx.notify();
    }

    fn start_host_shutdown(&mut self, deadline: Instant, cx: &mut Context<Self>) {
        self.quit.shutdown_written = self.shared.request_host_shutdown();
        self.start_quit_timer(deadline, cx);
    }

    fn expire_quit(&mut self, now: Instant, cx: &mut Context<Self>) -> QuitState {
        let current = self.quit_state();
        let next = current.expired(now);
        if next != current {
            self.quit.phase.set(next);
            cx.notify();
        }
        next
    }

    fn start_quit_timer(&mut self, deadline: Instant, cx: &mut Context<Self>) {
        self.quit.shutdown_timer = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(deadline.saturating_duration_since(cx.background_executor().now()))
                .await;
            let _ = this.update(cx, |root, cx| {
                root.expire_quit(cx.background_executor().now(), cx);
            });
        }));
        cx.notify();
    }

    pub(super) fn keep_waiting_to_quit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let next = self
            .quit_state()
            .keep_waiting(cx.background_executor().now());
        let QuitState::InProgress(phase, deadline) = next else {
            return;
        };
        self.quit.phase.set(next);
        self.start_quit_timer(deadline, cx);
        match phase {
            QuitPhase::CheckingPrograms => self.advance_quit_after_program_check(window, cx),
            QuitPhase::WatchingHost(pid) if self.quit.host_exit_watch.is_none() => {
                self.quit.host_exit_watch = Some(cx.spawn(async move |this, cx| {
                    while !client::host_has_exited(pid) {
                        cx.background_executor()
                            .timer(HOST_EXIT_CHECK_INTERVAL)
                            .await;
                    }
                    let _ = this.update(cx, |root, cx| root.finish_quit(cx));
                }));
            }
            _ => {}
        }
    }

    pub(super) fn finish_quit(&mut self, cx: &mut Context<Self>) {
        self.quit.shutdown_timer.take();
        self.quit.host_exit_watch.take();
        self.quit.phase.set(QuitState::Saving);
        self.quit.save_error = None;
        let saved = self.request_layout_save();
        cx.spawn(async move |this, cx| {
            let result = Self::wait_for_layout_save(saved).await;
            let _ = this.update(cx, |root, cx| {
                let state = root.quit_state();
                let next = state.save_finished(result.is_ok());
                if next != state {
                    root.quit.phase.set(next);
                    root.quit.save_error = result.err();
                    cx.notify();
                    if next == QuitState::Exiting {
                        cx.quit();
                    }
                }
            });
        })
        .detach();
        cx.notify();
    }

    pub(super) fn quit_save_error(&self) -> &io::Error {
        self.quit
            .save_error
            .as_ref()
            .expect("save failure has an error")
    }

    pub(super) fn respond_to_quit_save_failure(&mut self, retry: bool, cx: &mut Context<Self>) {
        let state = self.quit_state();
        let next = state.save_failure_choice(retry);
        if next == state {
            return;
        }
        self.quit.phase.set(next);
        match next {
            QuitState::Saving => self.finish_quit(cx),
            QuitState::Exiting => {
                cx.notify();
                cx.quit();
            }
            _ => unreachable!("invalid save failure decision"),
        }
    }

    pub(super) fn system_quit(&mut self, cx: &Context<Self>) -> impl Future<Output = ()> + use<> {
        self.host_sessions.clear_working_sessions(cx);
        let state = self.quit_state();
        let written = if state.shutdown_started() {
            self.quit.shutdown_written.take()
        } else {
            self.shared.request_host_shutdown()
        };
        self.quit.phase.set(QuitState::Exiting);
        self.persistence.save_timer = None;
        let saver = (state != QuitState::Exiting).then(|| self.persistence.saver.clone());
        let events = self.take_host_events();
        let mut workspace =
            (saver.is_some() && self.persistence.saving_layout).then(|| self.workspace.clone());
        let mut pending: HashSet<_> = workspace
            .as_ref()
            .into_iter()
            .flat_map(|workspace| workspace.tabs())
            .filter(|(_, tab)| matches!(tab.state, TabState::Creating | TabState::Live))
            .map(|(_, tab)| &tab.session)
            .filter(|session| !self.quit.final_sessions.contains(*session))
            .cloned()
            .collect();
        let clock = cx.background_executor().clone();
        let deadline = clock.now() + (gpui::SHUTDOWN_TIMEOUT - SYSTEM_QUIT_SAVE_BUDGET);
        async move {
            if let Some(saver) = saver {
                if let (Some(events), Some(workspace)) = (events, workspace.as_mut()) {
                    let mut timer =
                        pin!(clock.timer(deadline.saturating_duration_since(clock.now())));
                    while !pending.is_empty() {
                        let mut receive = pin!(events.recv());
                        let event = poll_fn(|cx| {
                            if timer.as_mut().poll(cx).is_ready() {
                                Poll::Ready(None)
                            } else {
                                receive.as_mut().poll(cx).map(Result::ok)
                            }
                        })
                        .await;
                        match event {
                            Some(HostEvent::Message(HostMessage::FinalSessionInfo(info))) => {
                                if pending.remove(&info.id) {
                                    workspace.update_session_restore(&info);
                                }
                            }
                            None
                            | Some(
                                HostEvent::Disconnected(_)
                                | HostEvent::Message(
                                    HostMessage::ShutdownComplete
                                    | HostMessage::ShutdownIncomplete(_),
                                ),
                            ) => break,
                            _ => {}
                        }
                    }
                }
                Self::log_layout_save(workspace_saver::save_now(&saver, workspace)).await;
            }
            if let Some(written) = written {
                match written.recv().await {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => {
                        eprintln!("Fief: could not request host shutdown: {error}")
                    }
                    Err(_) => {
                        eprintln!("Fief: the host connection closed before sending shutdown")
                    }
                }
            }
        }
    }
}
